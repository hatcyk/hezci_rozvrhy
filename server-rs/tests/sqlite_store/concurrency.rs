//! Lost updates, torn reads, the busy timeout.
use crate::support::*;
use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::store::*;
use rusqlite::Connection;
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// One read-modify-write with a precondition; returns the number of lost races.
async fn increment_with_retry(s: &dyn Store, path: &str) -> usize {
    let mut lost = 0;
    loop {
        let doc = s.get_doc(path).await.expect("get_doc must not fail").expect("the counter exists");
        let n = doc.data["n"].as_i64().unwrap();
        let pre = Precondition { path: path.into(), version: Some(doc.version) };
        match s.commit(vec![Write::Set { path: path.into(), data: json!({ "n": n + 1 }), merge: false }], vec![pre]).await {
            Ok(true) => return lost,
            Ok(false) => lost += 1,
            Err(e) => panic!("commit failed with {e:?}; only Ok(false) is allowed"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_modify_write_on_one_handle_loses_no_update() {
    for fx in [Fx::file(), Fx::memory()] {
        let s = Arc::new(fx);
        s.set("system/counter", json!({ "n": 0 })).await.unwrap();
        let tasks: Vec<_> = (0..16)
            .map(|_| {
                let s = s.clone();
                tokio::spawn(async move {
                    let mut lost = 0;
                    for _ in 0..25 {
                        lost += increment_with_retry(&*s, "system/counter").await;
                    }
                    lost
                })
            })
            .collect();
        let mut lost = 0;
        for t in tasks {
            lost += t.await.unwrap();
        }
        assert_eq!(s.get("system/counter").await.unwrap().unwrap(), json!({ "n": 400 }));
        eprintln!("INFO one handle: {lost} lost races for 400 increments");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_modify_write_on_several_handles_of_one_file_loses_no_update() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let seed = SqliteStore::open(&path).unwrap();
    seed.set("system/counter", json!({ "n": 0 })).await.unwrap();
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let h = Arc::new(SqliteStore::open(&path).unwrap());
            // two tasks per handle: contention inside a handle and between handles
            (0..2)
                .map(|_| {
                    let h = h.clone();
                    tokio::spawn(async move {
                        let mut lost = 0;
                        for _ in 0..25 {
                            lost += increment_with_retry(&*h, "system/counter").await;
                        }
                        lost
                    })
                })
                .collect::<Vec<_>>()
        })
        .flatten()
        .collect();
    let mut lost = 0;
    for t in tasks {
        lost += t.await.unwrap();
    }
    assert_eq!(seed.get("system/counter").await.unwrap().unwrap(), json!({ "n": 400 }));
    eprintln!("INFO eight handles: {lost} lost races for 400 increments");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unconditional_increments_on_several_handles_lose_nothing_and_never_fail() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let seed = SqliteStore::open(&path).unwrap();
    seed.set("c/a", json!({ "n": 0, "tags": [] })).await.unwrap();
    let tasks: Vec<_> = (0..8)
        .map(|h| {
            let store = SqliteStore::open(&path).unwrap();
            tokio::spawn(async move {
                for i in 0..40 {
                    store.update("c/a", json!({ "n": increment(1), "tags": array_union(vec![json!(format!("{h}-{i}"))]) })).await.unwrap();
                }
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap();
    }
    let doc = seed.get("c/a").await.unwrap().unwrap();
    assert_eq!(doc["n"], 320);
    assert_eq!(doc["tags"].as_array().unwrap().len(), 320);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_on_several_handles_have_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let store = SqliteStore::open(&path).unwrap();
            tokio::spawn(async move { store.create("c/one", json!({ "i": i })).await.unwrap() })
        })
        .collect();
    let mut wins = 0;
    for t in tasks {
        wins += t.await.unwrap() as usize;
    }
    assert_eq!(wins, 1);
}

#[test]
fn opening_one_new_file_from_many_threads_at_once_works() {
    for round in 0..5 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let (path, barrier) = (path.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                    rt.block_on(async {
                        let s = SqliteStore::open(&path).map_err(|e| format!("open: {e}"))?;
                        s.set(&format!("c/t{i}"), json!({ "i": i })).await.map_err(|e| format!("set: {e}"))?;
                        Ok::<_, String>(())
                    })
                })
            })
            .collect();
        let results: Vec<Result<(), String>> = threads.into_iter().map(|t| t.join().expect("a thread panicked")).collect();
        assert!(results.iter().all(|r| r.is_ok()), "round {round}: {results:?}");
        let s = SqliteStore::open(&path).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert_eq!(rt.block_on(s.count("c", Query::new())).unwrap(), 8);
    }
}

/// Set in the child processes of the test below: `<database>|<start, ms since the epoch>|<n>`.
const CHILD: &str = "SQLITE_STORE_TEST_CHILD";

fn epoch_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
}

/// Does nothing in a normal run. In a child process of
/// `opening_one_new_file_from_several_processes_at_once_works` it waits for the common start,
/// opens the database and writes one document; a failure fails the child.
#[tokio::test]
async fn child_process_opens_the_database() {
    let Ok(spec) = std::env::var(CHILD) else { return };
    let mut parts = spec.split('|');
    let (path, start, n) = (parts.next().unwrap(), parts.next().unwrap().parse::<u128>().unwrap(), parts.next().unwrap());
    while epoch_ms() < start {
        std::thread::sleep(Duration::from_millis(1));
    }
    let s = SqliteStore::open(std::path::Path::new(path)).unwrap_or_else(|e| panic!("open in process {n}: {e:?}"));
    s.set(&format!("c/p{n}"), json!({ "n": n })).await.unwrap_or_else(|e| panic!("set in process {n}: {e:?}"));
}

/// The server and the job binaries may start at the same moment on one new file.
#[test]
fn opening_one_new_file_from_several_processes_at_once_works() {
    let exe = std::env::current_exe().unwrap();
    for round in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let start = epoch_ms() + 700;
        let children: Vec<_> = (0..8)
            .map(|n| {
                std::process::Command::new(&exe)
                    .args(["--exact", "concurrency::child_process_opens_the_database", "--test-threads", "1"])
                    .env(CHILD, format!("{}|{start}|{n}", path.display()))
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for child in children {
            let out = child.wait_with_output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success() && text.contains("1 passed"), "round {round}: a child failed:\n{text}");
        }
        assert!(epoch_ms() > start, "round {round}: the children started late");
        let s = SqliteStore::open(&path).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert_eq!(rt.block_on(s.count("c", Query::new())).unwrap(), 8, "round {round}");
        let versions: std::collections::BTreeSet<String> = rt.block_on(s.list("c", Query::new())).unwrap().into_iter().map(|d| d.version).collect();
        assert_eq!(versions.len(), 8, "round {round}: versions are unique across processes");
    }
}

// ------------------------------------------------------------------ atomic commits seen by readers

/// Writer commits `a = v`, `b = 100 - v` in one commit. Returns (list reads, list torn, get_many reads, get_many torn).
async fn torn_run(writer: Arc<dyn Store>, readers: Vec<Arc<dyn Store>>, commits: i64) -> (usize, usize, usize, usize) {
    writer
        .batch(vec![
            Write::Set { path: "inv/a".into(), data: json!({ "x": 0 }), merge: false },
            Write::Set { path: "inv/b".into(), data: json!({ "x": 100 }), merge: false },
        ])
        .await
        .unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let counts: Arc<[AtomicUsize; 4]> = Arc::new(Default::default());
    let mut tasks = Vec::new();
    for r in readers {
        let (done, counts) = (done.clone(), counts.clone());
        tasks.push(tokio::spawn(async move {
            let paths = vec!["inv/a".to_string(), "inv/b".to_string()];
            while !done.load(Ordering::Relaxed) {
                let docs = r.list("inv", Query::new().order("x", Dir::Asc)).await.unwrap();
                counts[0].fetch_add(1, Ordering::Relaxed);
                let sum: i64 = docs.iter().map(|d| d.data["x"].as_i64().unwrap()).sum();
                if docs.len() != 2 || sum != 100 || docs[0].version != docs[1].version {
                    counts[1].fetch_add(1, Ordering::Relaxed);
                }
                let many = r.get_many(&paths).await.unwrap();
                counts[2].fetch_add(1, Ordering::Relaxed);
                let sum: i64 = many.iter().flatten().map(|d| d.data["x"].as_i64().unwrap()).sum();
                if many.iter().any(|d| d.is_none()) || sum != 100 || many[0].as_ref().unwrap().version != many[1].as_ref().unwrap().version {
                    counts[3].fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }
    for v in 1..=commits {
        writer
            .batch(vec![
                Write::Set { path: "inv/a".into(), data: json!({ "x": v % 101 }), merge: false },
                Write::Set { path: "inv/b".into(), data: json!({ "x": 100 - v % 101 }), merge: false },
            ])
            .await
            .unwrap();
        if v % 4 == 0 {
            tokio::task::yield_now().await;
        }
    }
    done.store(true, Ordering::Relaxed);
    for t in tasks {
        t.await.unwrap();
    }
    let c = |i: usize| counts[i].load(Ordering::Relaxed);
    (c(0), c(1), c(2), c(3))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_never_see_half_a_commit_in_list() {
    let mem = Arc::new(MemoryStore::new());
    let (reads, torn, many_reads, many_torn) = torn_run(mem.clone(), vec![mem.clone(), mem.clone()], 500).await;
    eprintln!("INFO MemoryStore:            list {torn}/{reads} torn, get_many {many_torn}/{many_reads} torn");
    assert_eq!(torn, 0, "MemoryStore list saw half a commit");

    let one = Arc::new(Fx::file());
    let (reads, torn, many_reads, many_torn) = torn_run(one.clone(), vec![one.clone(), one.clone()], 500).await;
    eprintln!("INFO SqliteStore one handle: list {torn}/{reads} torn, get_many {many_torn}/{many_reads} torn");
    assert!(reads > 0 && torn == 0, "one handle: {torn} of {reads} list reads saw half a commit");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let writer: Arc<dyn Store> = Arc::new(SqliteStore::open(&path).unwrap());
    let readers: Vec<Arc<dyn Store>> = (0..3).map(|_| Arc::new(SqliteStore::open(&path).unwrap()) as Arc<dyn Store>).collect();
    let (reads, torn, many_reads, many_torn) = torn_run(writer, readers, 500).await;
    eprintln!("INFO SqliteStore 1+3 handles: list {torn}/{reads} torn, get_many {many_torn}/{many_reads} torn");
    assert!(reads > 0 && torn == 0, "several handles: {torn} of {reads} list reads saw half a commit");
}

/// `get_many` of `MemoryStore` is one `get_doc` per path (the trait default): it may observe two
/// commits. This test only records that, for the report. (`SqliteStore` overrides it with one
/// snapshot, asserted by `get_many_on_sqlite_is_one_snapshot`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_many_between_commits_is_not_a_snapshot_information() {
    let mem = Arc::new(MemoryStore::new());
    let (_, _, reads, torn) = torn_run(mem.clone(), vec![mem.clone(), mem.clone()], 800).await;
    eprintln!("INFO get_many on MemoryStore observed two different commits in {torn} of {reads} reads");
    let fx = Arc::new(Fx::file());
    let (_, _, reads, torn) = torn_run(fx.clone(), vec![fx.clone(), fx.clone()], 800).await;
    eprintln!("INFO get_many on SqliteStore observed two different commits in {torn} of {reads} reads");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_many_on_sqlite_is_one_snapshot() {
    let one = Arc::new(Fx::file());
    let (_, _, reads, torn) = torn_run(one.clone(), vec![one.clone(), one.clone()], 500).await;
    assert!(reads > 0 && torn == 0, "one handle: {torn} of {reads} get_many saw two commits");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let writer: Arc<dyn Store> = Arc::new(SqliteStore::open(&path).unwrap());
    let readers: Vec<Arc<dyn Store>> = (0..3).map(|_| Arc::new(SqliteStore::open(&path).unwrap()) as Arc<dyn Store>).collect();
    let (_, _, reads, torn) = torn_run(writer, readers, 500).await;
    assert!(reads > 0 && torn == 0, "several handles: {torn} of {reads} get_many saw two commits");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_whose_future_is_dropped_still_completes_as_a_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let s = SqliteStore::open(&path).unwrap();
    let holder = hold_write_lock(&path, Duration::from_millis(400));
    let writes = vec![
        Write::Set { path: "c/a".into(), data: json!({ "n": 1 }), merge: false },
        Write::Set { path: "c/b".into(), data: json!({ "n": 2 }), merge: false },
    ];
    // the caller gives up while the commit waits for the lock: its future is dropped
    let gave_up = tokio::time::timeout(Duration::from_millis(50), s.commit(writes, vec![])).await;
    assert!(gave_up.is_err());
    holder.join().unwrap();
    // the work on the blocking pool goes on: both documents appear, never one alone
    let t = Instant::now();
    loop {
        let n = s.count("c", Query::new()).await.unwrap();
        assert_ne!(n, 1, "half of the commit is visible");
        if n == 2 {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "the commit of the dropped future never happened");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    s.set("c/a", json!({ "n": 3 })).await.unwrap();
    assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "n": 3 }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_commit_is_never_seen_half_applied_by_readers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let w = Arc::new(SqliteStore::open(&path).unwrap());
    let r = Arc::new(SqliteStore::open(&path).unwrap());
    w.set("inv/exists", json!({})).await.unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let reader = {
        let (r, done) = (r.clone(), done.clone());
        tokio::spawn(async move {
            let mut reads = 0;
            while !done.load(Ordering::Relaxed) {
                for p in ["inv/ghost1", "inv/ghost2"] {
                    assert!(r.get_doc(p).await.unwrap().is_none(), "{p} of a failed commit became visible");
                }
                assert_eq!(r.count("inv", Query::new()).await.unwrap(), 1);
                reads += 1;
            }
            reads
        })
    };
    for _ in 0..300 {
        let res = w
            .commit(
                vec![
                    Write::Set { path: "inv/ghost1".into(), data: json!({ "a": 1 }), merge: false },
                    Write::Set { path: "inv/ghost2".into(), data: json!({ "a": 1 }), merge: false },
                    Write::Create { path: "inv/exists".into(), data: json!({}) },
                ],
                vec![],
            )
            .await;
        assert!(matches!(res, Err(AppError::Conflict(_))));
    }
    done.store(true, Ordering::Relaxed);
    assert!(reader.await.unwrap() > 0);
}

// ------------------------------------------------------------------ busy timeout

fn hold_write_lock(path: &std::path::Path, hold: Duration) -> std::thread::JoinHandle<()> {
    let raw = Connection::open(path).unwrap();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap(); // the lock is taken before this function returns
    std::thread::spawn(move || {
        std::thread::sleep(hold);
        raw.execute_batch("ROLLBACK").unwrap();
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_short_foreign_write_transaction_only_delays_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let s = SqliteStore::open(&path).unwrap();
    s.set("c/before", json!({ "n": 1 })).await.unwrap();
    let holder = hold_write_lock(&path, Duration::from_millis(300));
    // WAL: reading is not blocked by the writer
    let t = Instant::now();
    assert_eq!(s.get("c/before").await.unwrap().unwrap(), json!({ "n": 1 }));
    assert_eq!(s.count("c", Query::new()).await.unwrap(), 1);
    assert!(t.elapsed() < Duration::from_millis(250), "reads waited {:?} for a foreign writer", t.elapsed());
    let t = Instant::now();
    let ok = s.commit(vec![Write::Set { path: "c/after".into(), data: json!({ "n": 2 }), merge: false }], vec![]).await;
    let waited = t.elapsed();
    assert!(matches!(ok, Ok(true)), "commit during a 300 ms foreign write transaction: {}", kind(&ok));
    assert!(waited >= Duration::from_millis(150), "the commit cannot have waited for the lock: {waited:?}");
    holder.join().unwrap();
    assert_eq!(s.get("c/after").await.unwrap().unwrap(), json!({ "n": 2 }));
    eprintln!("INFO commit waited {waited:?} for a foreign write lock of 300 ms");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_foreign_write_transaction_longer_than_the_timeout_is_an_error_not_a_hang() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let s = SqliteStore::open(&path).unwrap();
    s.set("c/before", json!({ "n": 1 })).await.unwrap();
    let holder = hold_write_lock(&path, Duration::from_millis(5800));
    let t = Instant::now();
    let r = tokio::time::timeout(Duration::from_secs(8), s.commit(vec![Write::Set { path: "c/after".into(), data: json!({}), merge: false }], vec![]))
        .await
        .expect("the commit hangs beyond 8 s");
    let waited = t.elapsed();
    eprintln!("INFO commit gave up after {waited:?} with {}", kind(&r));
    assert!(matches!(r, Err(AppError::Store(_))), "expected Err(Store) after the busy timeout, got {}", kind(&r));
    assert!(waited >= Duration::from_millis(4000) && waited < Duration::from_millis(5800), "the busy timeout of 5000 ms gave {waited:?}");
    assert!(s.get_doc("c/after").await.unwrap().is_none());
    holder.join().unwrap();
    // the handle is still usable
    s.set("c/after", json!({ "n": 3 })).await.unwrap();
    assert_eq!(s.get("c/after").await.unwrap().unwrap(), json!({ "n": 3 }));
}

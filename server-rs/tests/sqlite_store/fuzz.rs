//! Differential fuzz: the same random operations against `MemoryStore` and `SqliteStore`.
use crate::support::*;
use chrono::{TimeZone, Utc};
use lepsi_rozvrh_server::error::AppResult;
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::store::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const PATHS: &[&str] = &["c/a", "c/b", "c/c", "d/a", "d/b", "c/a/sub/x", "c/a/sub/y"];
const COLLS: &[&str] = &["c", "d", "c/a/sub"];
const DATA_KEYS: &[&str] = &["n", "m", "s", "arr", "t", "u"];
const UPDATE_KEYS: &[&str] = &["n", "m", "m.k", "m.k.j", "s", "arr", "t", "a.b", "u.k", "u"];
const FIELDS: &[&str] = &["n", "m.k", "s", "arr", "t", "u"];
const ORDER_FIELDS: &[&str] = &["n", "s", "m.k", "t"];
const OPS: &[Op] = &[Op::Eq, Op::Ne, Op::Lt, Op::Le, Op::Gt, Op::Ge, Op::ArrayContains, Op::In];

fn scalar(r: &mut Rng) -> Value {
    match r.below(12) {
        0 => Value::Null,
        1 => json!(true),
        2 => json!(false),
        3..=5 => json!(r.below(7) as i64 - 2),
        6 => json!(*r.pick(&[0.5, 1.5, 2.0, -0.0, 2.5, 1e300, 1e-300])),
        7 => json!(*r.pick(&["x", "y", "a", "", "é"])),
        8 => json!({ "$timestamp": *r.pick(&["2026-01-01T00:00:00Z", "2026-01-01T00:00:00.000Z", "2026-06-01T12:00:00Z"]) }),
        9 => r.pick(&[json!(i64::MAX), json!(i64::MIN), json!(u64::MAX), json!(9223372036854775808u64)]).clone(),
        10 => json!("k"),
        _ => Value::Array((0..r.below(3)).map(|_| simple(r)).collect()),
    }
}

fn simple(r: &mut Rng) -> Value {
    match r.below(5) {
        0 => json!(r.below(4) as i64),
        1 => json!(*r.pick(&["x", "y"])),
        2 => json!(r.below(3) as f64),
        3 => Value::Null,
        _ => json!(r.chance(50)),
    }
}

fn sentinel(r: &mut Rng) -> Value {
    match r.below(9) {
        0 => increment(r.below(7) as i64 - 3),
        1 => increment(i64::MAX),
        2 => increment(i64::MIN),
        3 => json!({ "$increment": 1.5 }),
        4 => array_union((0..1 + r.below(2)).map(|_| simple(r)).collect()),
        5 => array_remove((0..1 + r.below(2)).map(|_| simple(r)).collect()),
        6 => delete_field(),
        7 => server_timestamp(),
        _ => increment(1),
    }
}

/// A chain of maps and arrays `MAX_DEPTH - 3` to `MAX_DEPTH + 1` deep around a scalar or a
/// sentinel: written as a field, or below a dotted path, it lands on either side of the depth limit.
fn deep(r: &mut Rng) -> Value {
    let levels = MAX_DEPTH - 3 + r.below(5);
    let leaf = if r.chance(30) { sentinel(r) } else { simple(r) };
    (0..levels).fold(leaf, |v, _| if r.chance(50) { json!([v]) } else { json!({ *r.pick(&["k", "j"]): v }) })
}

fn value(r: &mut Rng, depth: usize) -> Value {
    if depth == 0 && r.chance(6) {
        return deep(r);
    }
    if r.chance(22) {
        return sentinel(r);
    }
    if depth < 2 && r.chance(30) {
        let mut m = serde_json::Map::new();
        for _ in 0..r.below(4) {
            m.insert(r.pick(&["k", "j", "m"]).to_string(), value(r, depth + 1));
        }
        return Value::Object(m);
    }
    scalar(r)
}

fn data(r: &mut Rng) -> Value {
    let mut m = serde_json::Map::new();
    for _ in 0..r.below(5) {
        m.insert(r.pick(DATA_KEYS).to_string(), value(r, 0));
    }
    Value::Object(m)
}

fn fields(r: &mut Rng) -> Value {
    let mut m = serde_json::Map::new();
    for _ in 0..1 + r.below(3) {
        m.insert(r.pick(UPDATE_KEYS).to_string(), value(r, 0));
    }
    Value::Object(m)
}

fn write(r: &mut Rng) -> Write {
    let path = r.pick(PATHS).to_string();
    match r.below(10) {
        0..=2 => Write::Set { path, data: data(r), merge: false },
        3 | 4 => Write::Set { path, data: data(r), merge: true },
        5 | 6 => Write::Update { path, fields: fields(r) },
        7 => Write::Create { path, data: data(r) },
        _ => Write::Delete { path },
    }
}

fn query(r: &mut Rng) -> Query {
    let mut q = Query::new();
    for _ in 0..r.below(3) {
        let op = *r.pick(OPS);
        let v = match op {
            Op::In => Value::Array((0..1 + r.below(3)).map(|_| simple(r)).collect()),
            Op::ArrayContains => simple(r),
            _ if r.chance(15) => Value::Null,
            _ => scalar(r),
        };
        q = q.filter(r.pick(FIELDS), op, v);
    }
    let orders = r.below(3);
    for _ in 0..orders {
        let dir = if r.chance(50) { Dir::Asc } else { Dir::Desc };
        q = q.order(r.pick(ORDER_FIELDS), dir);
    }
    if r.chance(25) {
        q = q.limit(1 + r.below(4));
    }
    if orders > 0 && r.chance(25) {
        q = q.start_after((0..1 + r.below(orders)).map(|_| scalar(r)).collect());
    }
    if r.chance(15) {
        let picked: Vec<&str> = (0..1 + r.below(3)).map(|_| *r.pick(&["n", "m.k", "m", "s", "arr", "u.k"])).collect();
        q = q.select(&picked);
    }
    q
}

fn write_path_of(w: &Write) -> String {
    match w {
        Write::Set { path, .. } | Write::Update { path, .. } | Write::Create { path, .. } | Write::Delete { path } => path.clone(),
    }
}

type Snapshot = BTreeMap<String, (Value, String)>;

async fn snapshot(s: &dyn Store) -> Snapshot {
    let mut out = BTreeMap::new();
    for c in COLLS {
        for d in s.list(c, Query::new()).await.unwrap() {
            out.insert(d.path, (d.data, d.version));
        }
    }
    out
}

fn plain(docs: Vec<Doc>) -> Vec<(String, String, Value)> {
    docs.into_iter().map(|d| (d.path, d.id, d.data)).collect()
}

fn num(v: &str) -> i64 {
    v.parse().unwrap()
}

/// What the contract promises about versions after one commit.
fn check_versions(label: &str, before: &Snapshot, after: &Snapshot, written: &BTreeSet<String>, outcome: &str, nonempty: bool) -> Result<(), String> {
    let changed = outcome == "ok true" && nonempty;
    if !changed {
        return if before == after { Ok(()) } else { Err(format!("{label}: a commit that stored nothing ({outcome}) changed the store")) };
    }
    let max_before = before.values().map(|(_, v)| num(v)).max().unwrap_or(0);
    let mut shared = BTreeSet::new();
    for (p, (d, v)) in after {
        if written.contains(p) {
            shared.insert(v.clone());
            if num(v) <= max_before {
                return Err(format!("{label}: written {p} has version {v}, not above the previous maximum {max_before}"));
            }
        } else if before.get(p) != Some(&(d.clone(), v.clone())) {
            return Err(format!("{label}: untouched {p} changed"));
        }
    }
    if shared.len() > 1 {
        return Err(format!("{label}: writes of one commit have several versions {shared:?}"));
    }
    for p in before.keys() {
        if !written.contains(p) && !after.contains_key(p) {
            return Err(format!("{label}: untouched {p} vanished"));
        }
    }
    Ok(())
}

static STATS: [std::sync::atomic::AtomicUsize; 8] = [const { std::sync::atomic::AtomicUsize::new(0) }; 8];
const STAT_NAMES: [&str; 8] = [
    "ok true",
    "ok false",
    "Conflict",
    "NotFound",
    "non-empty list",
    "ordered/limited non-empty list",
    "BadRequest (too deep)",
    "commit leaving a document near the depth limit",
];

fn stat(i: usize) {
    STATS[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

async fn run_seed(seed: u64, ops: usize, on_file: bool) -> Result<(), String> {
    let mut r = Rng::new(seed);
    let mem = MemoryStore::new();
    let dir = tempfile::tempdir().unwrap();
    let sql = if on_file { SqliteStore::open(&dir.path().join("db.sqlite")).unwrap() } else { SqliteStore::open_in_memory().unwrap() };
    let clock = |h: u32| Some(Utc.with_ymd_and_hms(2026, 3, 1, h, 0, 0).unwrap());
    *mem.now.lock().unwrap() = clock(10);
    sql.set_now(clock(10));
    for i in 0..ops {
        let mut desc = String::new();
        let step: Result<(), String> = async {
            match r.below(100) {
                0..=5 => {
                    let h = r.below(24) as u32;
                    *mem.now.lock().unwrap() = clock(h);
                    sql.set_now(clock(h));
                    desc = format!("clock {h}");
                }
                6..=13 => {
                    let coll = *r.pick(&["c", "d", "c/a/sub"]);
                    let d = data(&mut r);
                    desc = format!("add {coll} {d}");
                    let (a, b) = (mem.add(coll, d.clone()).await, sql.add(coll, d).await);
                    if kind_list(&a) != kind_list(&b) {
                        return Err(format!("add: {} vs {}", kind_list(&a), kind_list(&b)));
                    }
                    if let (Ok(pa), Ok(pb)) = (a, b) {
                        let (da, db) = (mem.get_doc(&pa).await.unwrap().unwrap(), sql.get_doc(&pb).await.unwrap().unwrap());
                        if da.data != db.data || da.id.len() != db.id.len() || !pb.starts_with(&format!("{coll}/")) {
                            return Err(format!("add: {da:?} vs {db:?}"));
                        }
                        // the generated ids differ: remove both so the stores stay equal
                        mem.delete(&pa).await.unwrap();
                        sql.delete(&pb).await.unwrap();
                    }
                }
                _ => {
                    let mut writes = Vec::new();
                    for _ in 0..*r.pick(&[0, 1, 1, 1, 1, 2, 2, 3, 4]) {
                        writes.push(write(&mut r));
                    }
                    let mut pre = Vec::new();
                    if r.chance(35) {
                        for _ in 0..1 + r.below(2) {
                            let path = r.pick(PATHS).to_string();
                            let version = match r.below(4) {
                                0 | 1 => mem.get_doc(&path).await.unwrap().map(|d| d.version),
                                2 => Some(r.pick(&["0", "1", "999999", "abc"]).to_string()),
                                _ => None,
                            };
                            pre.push(Precondition { path, version });
                        }
                    }
                    desc = format!("commit {writes:?} pre {pre:?}");
                    let written: BTreeSet<String> = writes.iter().map(|w| write_path_of(w)).collect();
                    let (mb, sb) = (snapshot(&mem).await, snapshot(&sql).await);
                    let (a, b) = (mem.commit(writes.clone(), pre.clone()).await, sql.commit(writes.clone(), pre).await);
                    let (ka, kb) = (kind(&a), kind(&b));
                    match ka.as_str() {
                        "ok true" => stat(0),
                        "ok false" => stat(1),
                        "Conflict" => stat(2),
                        "NotFound" => stat(3),
                        "BadRequest" => stat(6),
                        _ => {}
                    }
                    if ka != kb {
                        return Err(format!("outcome: memory {ka}, sqlite {kb}"));
                    }
                    let (ma, sa) = (snapshot(&mem).await, snapshot(&sql).await);
                    if ka == "ok true" && written.iter().any(|p| ma.get(p).is_some_and(|(d, _)| nests_deeper_than(d, MAX_DEPTH - 3))) {
                        stat(7);
                    }
                    check_versions("memory", &mb, &ma, &written, &ka, !writes.is_empty())?;
                    check_versions("sqlite", &sb, &sa, &written, &kb, !writes.is_empty())?;
                }
            }
            // the whole store
            let (ma, sa) = (snapshot(&mem).await, snapshot(&sql).await);
            let strip = |s: &Snapshot| s.iter().map(|(p, (d, _))| (p.clone(), d.clone())).collect::<Vec<_>>();
            if strip(&ma) != strip(&sa) {
                return Err(format!("documents differ\n memory: {:?}\n sqlite: {:?}", strip(&ma), strip(&sa)));
            }
            // queries
            for _ in 0..3 {
                let coll = *r.pick(COLLS);
                let q = query(&mut r);
                let (a, b) = (mem.list(coll, q.clone()).await, sql.list(coll, q.clone()).await);
                let (ka, kb) = (kind_list(&a), kind_list(&b));
                if ka != kb {
                    return Err(format!("list {coll} {q:?}: memory {ka}, sqlite {kb}"));
                }
                let (a, b) = (plain(a.unwrap()), plain(b.unwrap()));
                if !a.is_empty() {
                    stat(4);
                    if !q.order_by.is_empty() || q.limit.is_some() {
                        stat(5);
                    }
                }
                if a != b {
                    return Err(format!("list {coll} {q:?}:\n memory {a:?}\n sqlite {b:?}"));
                }
                let (ca, cb) = (mem.count(coll, q.clone()).await.unwrap(), sql.count(coll, q.clone()).await.unwrap());
                if ca != cb || ca != a.len() {
                    return Err(format!("count {coll} {q:?}: memory {ca}, sqlite {cb}, list {}", a.len()));
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = step {
            return Err(format!("seed {seed} (on_file {on_file}) op {i}: {e}\n  op: {desc}"));
        }
    }
    Ok(())
}

fn kind_list<T>(r: &AppResult<T>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("{e:?}").split('(').next().unwrap_or("").to_string(),
    }
}

async fn run_range(range: std::ops::Range<u64>) {
    let mut failures = Vec::new();
    for seed in range {
        if let Err(e) = run_seed(seed, 60, seed % 10 == 0).await {
            failures.push(e);
        }
    }
    assert!(failures.is_empty(), "{} sequences differ; first ones:\n{}", failures.len(), failures.iter().take(3).cloned().collect::<Vec<_>>().join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn differential_fuzz_seeds_0_to_100() {
    run_range(0..100).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn differential_fuzz_seeds_100_to_200() {
    run_range(100..200).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn differential_fuzz_seeds_200_to_300() {
    run_range(200..300).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn differential_fuzz_seeds_300_to_400() {
    run_range(300..400).await;
}

/// The generator must reach every outcome, or the fuzz proves little.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fuzz_generator_reaches_every_outcome() {
    for seed in 1000..1030 {
        run_seed(seed, 60, false).await.unwrap();
    }
    for (i, name) in STAT_NAMES.iter().enumerate() {
        let n = STATS[i].load(std::sync::atomic::Ordering::Relaxed);
        eprintln!("fuzz coverage: {name}: {n}");
        assert!(n >= 20, "the generator hardly produces {name} ({n})");
    }
}

//! Files, modes, reopening, damaged and odd files.
use crate::support::*;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::store::*;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;

fn db(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dir.path().join("db.sqlite")
}

/// Open and use the file: any of the steps may fail, none may panic.
async fn open_and_use(path: &Path) -> AppResult<()> {
    let s = SqliteStore::open(path)?;
    s.get_doc("users/a").await?;
    s.list("users", Query::new()).await?;
    s.count("users", Query::new()).await?;
    s.set("users/new", json!({ "n": 1 })).await?;
    s.get_doc("users/new").await?;
    Ok(())
}

fn is_store_err(r: &AppResult<()>) -> bool {
    matches!(r, Err(AppError::Store(_)))
}

fn version(d: &Doc) -> i64 {
    d.version.parse().unwrap()
}

// ------------------------------------------------------------------ reopening and sharing

#[tokio::test]
async fn reopen_after_drop_keeps_everything_and_versions_keep_growing() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let mut seen = Vec::new();
    {
        let s = SqliteStore::open(&path).unwrap();
        for i in 0..20 {
            s.set(&format!("users/u{i}"), json!({ "i": i, "nested": { "t": [1, 2.5, "x"] } })).await.unwrap();
        }
        s.update("users/u3", json!({ "i": increment(100) })).await.unwrap();
        s.delete("users/u4").await.unwrap();
        s.set("system/last", json!({ "v": 1 })).await.unwrap();
        s.delete("system/last").await.unwrap(); // the highest version is deleted: the counter must not go back
        for c in ["users"] {
            seen.extend(s.list(c, Query::new()).await.unwrap());
        }
    }
    let max_seen = seen.iter().map(version).max().unwrap();
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.list("users", Query::new()).await.unwrap(), seen);
    assert!(s.get_doc("system/last").await.unwrap().is_none());
    s.set("users/after", json!({})).await.unwrap();
    let after = s.get_doc("users/after").await.unwrap().unwrap();
    assert!(version(&after) > max_seen, "new version {} must exceed {max_seen}", after.version);
    // the deleted document's version (22) is also never reused
    assert!(version(&after) > 22, "{}", after.version);
}

#[tokio::test]
async fn data_written_through_one_handle_is_seen_through_another() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let (a, b) = (SqliteStore::open(&path).unwrap(), SqliteStore::open(&path).unwrap());
    for i in 0..30 {
        let (w, r) = if i % 2 == 0 { (&a, &b) } else { (&b, &a) };
        w.set(&format!("c/d{i}"), json!({ "i": i })).await.unwrap();
        assert_eq!(r.get(&format!("c/d{i}")).await.unwrap().unwrap(), json!({ "i": i }));
        assert_eq!(r.count("c", Query::new()).await.unwrap(), i + 1);
    }
    a.delete("c/d0").await.unwrap();
    assert!(b.get_doc("c/d0").await.unwrap().is_none());
    // versions are unique across handles
    let mut versions: Vec<i64> = b.list("c", Query::new()).await.unwrap().iter().map(version).collect();
    versions.sort();
    versions.dedup();
    assert_eq!(versions.len(), 29);
}

#[tokio::test]
async fn two_in_memory_stores_are_independent() {
    let (a, b) = (SqliteStore::open_in_memory().unwrap(), SqliteStore::open_in_memory().unwrap());
    a.set("c/x", json!({})).await.unwrap();
    assert!(b.get_doc("c/x").await.unwrap().is_none());
    assert!(a.path().is_none());
}

#[tokio::test]
async fn store_path_is_the_opened_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    assert_eq!(SqliteStore::open(&path).unwrap().path(), Some(path.as_path()));
}

#[tokio::test]
async fn database_uses_wal_and_the_documented_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let s = SqliteStore::open(&path).unwrap();
    s.set("users/a", json!({})).await.unwrap();
    let raw = Connection::open(&path).unwrap();
    let mode: String = raw.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
    assert_eq!(mode, "wal");
    let schema: i64 = raw.query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| r.get(0)).unwrap();
    assert_eq!(schema, 1);
    let version: i64 = raw.query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| r.get(0)).unwrap();
    assert_eq!(version, 1);
    let (collection, v): (String, i64) = raw.query_row("SELECT collection, version FROM docs WHERE path = 'users/a'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((collection.as_str(), v), ("users", 1));
    let index: i64 = raw.query_row("SELECT count(*) FROM sqlite_master WHERE type='index' AND name='docs_by_collection'", [], |r| r.get(0)).unwrap();
    assert_eq!(index, 1);
}

#[tokio::test]
async fn opening_twice_does_not_reset_the_counter() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let s = SqliteStore::open(&path).unwrap();
    for i in 0..5 {
        s.set(&format!("c/{i}"), json!({})).await.unwrap();
    }
    let again = SqliteStore::open(&path).unwrap();
    again.set("c/new", json!({})).await.unwrap();
    assert_eq!(again.get_doc("c/new").await.unwrap().unwrap().version, "6");
}

// ------------------------------------------------------------------ modes

#[cfg(unix)]
mod modes {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    fn database_files(dir: &Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("db.sqlite")).collect()
    }

    #[tokio::test]
    async fn no_database_file_is_readable_by_group_or_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        let s = SqliteStore::open(&path).unwrap();
        let other = SqliteStore::open(&path).unwrap();
        for i in 0..200 {
            s.set(&format!("users/u{i}"), json!({ "token": "secret-push-token", "i": i })).await.unwrap();
        }
        other.set("users/more", json!({ "token": "t" })).await.unwrap();
        let files = database_files(dir.path());
        assert!(files.iter().any(|p| p.ends_with("db.sqlite")), "{files:?}");
        for f in &files {
            assert_eq!(mode(f) & 0o077, 0, "{f:?} has mode {:o} while the store is open (files: {files:?})", mode(f));
        }
        drop((s, other));
        for f in database_files(dir.path()) {
            assert_eq!(mode(&f) & 0o077, 0, "{f:?} has mode {:o} after close", mode(&f));
        }
        // reopening and writing again creates -wal/-shm anew
        let s = SqliteStore::open(&path).unwrap();
        s.set("users/again", json!({})).await.unwrap();
        for f in database_files(dir.path()) {
            assert_eq!(mode(&f) & 0o077, 0, "{f:?} has mode {:o} after reopen", mode(&f));
        }
    }

    #[tokio::test]
    async fn new_file_has_mode_0600_even_with_a_permissive_umask_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        let s = SqliteStore::open(&path).unwrap();
        s.set("users/a", json!({})).await.unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[tokio::test]
    async fn opening_an_existing_database_does_not_change_its_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        {
            let s = SqliteStore::open(&path).unwrap();
            s.set("users/a", json!({})).await.unwrap();
        }
        for m in [0o644, 0o640, 0o660, 0o600] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(m)).unwrap();
            let s = SqliteStore::open(&path).unwrap();
            s.set("users/b", json!({})).await.unwrap();
            drop(s);
            assert_eq!(mode(&path), m, "mode {m:o} was changed");
        }
    }

    #[tokio::test]
    async fn opening_an_existing_empty_file_keeps_its_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let s = SqliteStore::open(&path).unwrap();
        s.set("users/a", json!({})).await.unwrap();
        assert_eq!(mode(&path), 0o640);
        assert!(s.get_doc("users/a").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn read_only_database_gives_a_store_error_and_no_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        {
            let s = SqliteStore::open(&path).unwrap();
            s.set("users/a", json!({})).await.unwrap();
        }
        for f in database_files(dir.path()) {
            if !f.ends_with("db.sqlite") {
                std::fs::remove_file(f).ok();
            }
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            eprintln!("skipped: this user can write to a 0400 file (root?)");
            return;
        }
        // the directory is writable, so SQLite could still create -wal; the file itself is not
        let r = open_and_use(&path).await;
        assert!(is_store_err(&r), "a read-only database must give Err(Store), got {}", kind(&r));
    }
}

// ------------------------------------------------------------------ files that cannot be opened

#[tokio::test]
async fn path_in_a_missing_directory_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let r = SqliteStore::open(&dir.path().join("no/such/dir/db.sqlite")).map(|_| ());
    assert!(is_store_err(&r), "{}", kind(&r));
    assert!(!dir.path().join("no").exists(), "open must not create the directory (STORAGE.md: the caller does)");
}

#[tokio::test]
async fn a_directory_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let r = open_and_use(dir.path()).await;
    assert!(is_store_err(&r), "{}", kind(&r));
    let sub = dir.path().join("sub.sqlite");
    std::fs::create_dir(&sub).unwrap();
    let r = open_and_use(&sub).await;
    assert!(is_store_err(&r), "{}", kind(&r));
}

#[tokio::test]
async fn garbage_bytes_are_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let garbage: Vec<u8> = (0..8192u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    std::fs::write(&path, &garbage).unwrap();
    let r = open_and_use(&path).await;
    assert!(is_store_err(&r), "{}", kind(&r));
    assert_eq!(std::fs::read(&path).unwrap(), garbage, "a file that is not a database must be left untouched");
}

#[tokio::test]
async fn text_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    std::fs::write(&path, "this is not a database, it is a note of the operator\n".repeat(100)).unwrap();
    let r = open_and_use(&path).await;
    assert!(is_store_err(&r), "{}", kind(&r));
}

#[tokio::test]
async fn sqlite_header_followed_by_garbage_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let mut bytes = b"SQLite format 3\0".to_vec();
    bytes.extend((0..4080u32).map(|i| (i * 7 + 3) as u8));
    std::fs::write(&path, &bytes).unwrap();
    let r = open_and_use(&path).await;
    assert!(is_store_err(&r), "{}", kind(&r));
}

#[tokio::test]
async fn truncated_database_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    {
        let s = SqliteStore::open(&path).unwrap();
        let big = "x".repeat(2000);
        for chunk in 0..10 {
            let writes: Vec<Write> = (0..40)
                .map(|i| Write::Set { path: format!("users/u{chunk}_{i}"), data: json!({ "pad": big, "i": i }), merge: false })
                .collect();
            s.batch(writes).await.unwrap();
        }
    }
    let full = std::fs::read(&path).unwrap();
    assert!(full.len() > 100_000, "{}", full.len());
    let _ = std::fs::remove_file(dir.path().join("db.sqlite-wal"));
    let _ = std::fs::remove_file(dir.path().join("db.sqlite-shm"));
    for cut in [full.len() / 2, 4096 + 100, 4096 * 3, 100, 20] {
        std::fs::write(&path, &full[..cut]).unwrap();
        let r = open_and_use(&path).await;
        assert!(is_store_err(&r), "database cut at {cut} of {} bytes: {}", full.len(), kind(&r));
    }
}

// ------------------------------------------------------------------ rows the store did not write

fn raw_insert(path: &Path, row_path: &str, data: &str) {
    let raw = Connection::open(path).unwrap();
    let collection = row_path.rsplit_once('/').map(|x| x.0).unwrap_or("");
    raw.execute("INSERT INTO docs (path, collection, data, version) VALUES (?1, ?2, ?3, 1)", rusqlite::params![row_path, collection, data]).unwrap();
}

#[tokio::test]
async fn row_with_invalid_json_is_a_store_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let s = SqliteStore::open(&path).unwrap();
    s.set("users/ok", json!({ "n": 1 })).await.unwrap();
    s.set("other/ok", json!({ "n": 1 })).await.unwrap();
    for (i, bad) in ["{not json", "", "{\"a\":", "{\"a\":1}}", "\u{0}"].iter().enumerate() {
        raw_insert(&path, &format!("users/bad{i}"), bad);
        let r = s.get_doc(&format!("users/bad{i}")).await.map(|_| ());
        assert!(is_store_err(&r), "get_doc of {bad:?}: {}", kind(&r));
    }
    let r = s.list("users", Query::new()).await.map(|_| ());
    assert!(is_store_err(&r), "list: {}", kind(&r));
    let r = s.count("users", Query::new()).await.map(|_| ());
    assert!(is_store_err(&r), "count: {}", kind(&r));
    // other documents and collections stay usable
    assert!(s.get_doc("users/ok").await.unwrap().is_some());
    assert_eq!(s.list("other", Query::new()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_commit_touching_a_row_with_invalid_json_fails_whole_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let s = SqliteStore::open(&path).unwrap();
    raw_insert(&path, "users/bad", "{oops");
    let r = s.commit(vec![Write::Set { path: "users/fine".into(), data: json!({}), merge: false }, Write::Update { path: "users/bad".into(), fields: json!({ "a": 1 }) }], vec![]).await;
    assert!(matches!(r, Err(AppError::Store(_))), "{}", kind(&r));
    assert!(s.get_doc("users/fine").await.unwrap().is_none(), "the first write of a failed commit must be rolled back");
    // a commit that does not touch the bad row is fine
    s.set("users/fine", json!({})).await.unwrap();
}

/// The contract does not say what happens to `set` / `delete` of a corrupt row (a `set` replaces
/// the document without reading it). Information only: the outcome is printed.
#[tokio::test]
async fn set_and_delete_of_a_row_with_invalid_json_do_not_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let s = SqliteStore::open(&path).unwrap();
    raw_insert(&path, "users/bad", "{oops");
    let set = s.set("users/bad", json!({ "fixed": true })).await;
    eprintln!("INFO set over a corrupt row: {}", kind(&set));
    let del = s.delete("users/bad").await;
    eprintln!("INFO delete of a corrupt row: {}", kind(&del));
    let after = s.get_doc("users/bad").await;
    eprintln!("INFO get after: {}", kind(&after.map(|d| d.is_some())));
}

#[tokio::test]
async fn row_whose_json_is_not_an_object_is_a_store_error() {
    // Every document is an object (`MemoryStore` cannot hold anything else); a row holding
    // an array, a string, a number or null is damage and must not be served as a document.
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let s = SqliteStore::open(&path).unwrap();
    for (i, text) in ["[1,2]", "\"str\"", "5", "null", "true"].iter().enumerate() {
        raw_insert(&path, &format!("users/odd{i}"), text);
        let r = s.get_doc(&format!("users/odd{i}")).await.map(|d| format!("{:?}", d.map(|d| d.data)));
        assert!(matches!(r, Err(AppError::Store(_))), "data {text}: get_doc gave {r:?}");
    }
    let r = s.list("users", Query::new()).await.map(|d| d.len());
    assert!(matches!(r, Err(AppError::Store(_))), "list gave {r:?}");
}

#[tokio::test]
async fn update_of_a_row_whose_json_is_not_an_object_is_not_a_silent_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let s = SqliteStore::open(&path).unwrap();
    raw_insert(&path, "users/odd", "[1,2]");
    let r = s.update("users/odd", json!({ "n": 1 })).await;
    assert!(matches!(r, Err(AppError::Store(_))), "update of a non-object row gave {}", kind(&r));
}

#[tokio::test]
async fn a_damaged_row_can_be_replaced_or_deleted_but_not_merged_updated_or_created() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let s = SqliteStore::open(&path).unwrap();
    for (i, bad) in ["{oops", "[1,2]", "null", "\"str\""].iter().enumerate() {
        let p = format!("users/bad{i}");
        raw_insert(&path, &p, bad);
        // the writes that build on the stored document fail loudly and write nothing
        for w in [
            Write::Set { path: p.clone(), data: json!({ "n": 1 }), merge: true },
            Write::Update { path: p.clone(), fields: json!({ "n": 1 }) },
            Write::Create { path: p.clone(), data: json!({ "n": 1 }) },
        ] {
            let r = s.commit(vec![Write::Set { path: "users/other".into(), data: json!({}), merge: false }, w.clone()], vec![]).await;
            assert!(matches!(r, Err(AppError::Store(_))), "{bad}: {w:?} gave {}", kind(&r));
            assert!(s.get_doc("users/other").await.unwrap().is_none());
        }
        assert!(matches!(s.get_doc(&p).await, Err(AppError::Store(_))), "{bad}: still damaged");
        // a replacing set repairs it, also under a precondition on its version
        let pre = Precondition { path: p.clone(), version: Some("1".into()) };
        assert!(s.commit(vec![Write::Set { path: p.clone(), data: json!({ "fixed": i }), merge: false }], vec![pre]).await.unwrap());
        assert_eq!(s.get(&p).await.unwrap().unwrap(), json!({ "fixed": i }));
    }
    raw_insert(&path, "users/gone", "{oops");
    assert!(matches!(s.list("users", Query::new()).await, Err(AppError::Store(_))));
    s.delete("users/gone").await.unwrap();
    assert!(s.get_doc("users/gone").await.unwrap().is_none());
    assert_eq!(s.list("users", Query::new()).await.unwrap().len(), 4, "the collection reads again");
    // a set followed by an update in one commit never reads the damaged row
    raw_insert(&path, "users/again", "[]");
    s.batch(vec![
        Write::Set { path: "users/again".into(), data: json!({ "a": 1 }), merge: false },
        Write::Update { path: "users/again".into(), fields: json!({ "b": 2 }) },
    ])
    .await
    .unwrap();
    assert_eq!(s.get("users/again").await.unwrap().unwrap(), json!({ "a": 1, "b": 2 }));
}

#[tokio::test]
async fn rows_with_odd_column_types_are_store_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    let s = SqliteStore::open(&path).unwrap();
    {
        let raw = Connection::open(&path).unwrap();
        raw.execute("INSERT INTO docs (path, collection, data, version) VALUES ('c/textver', 'c', '{}', 'abc')", []).unwrap();
        raw.execute("INSERT INTO docs (path, collection, data, version) VALUES ('c/intdata', 'c', 5, 1)", []).unwrap();
        raw.execute("INSERT INTO docs (path, collection, data, version) VALUES ('c/blobdata', 'c', x'7b7d', 1)", []).unwrap();
    }
    // (an integer in `data` is converted to text by the column affinity: that is the "not an object" case)
    for p in ["c/textver", "c/blobdata"] {
        let r = s.get_doc(p).await.map(|d| format!("{d:?}"));
        assert!(matches!(r, Err(AppError::Store(_))), "{p}: {r:?}");
    }
}

// ------------------------------------------------------------------ schema

/// The contract does not say what a database of a newer `meta.schema` means. Writing into a
/// layout the code does not know can corrupt it, so the safe answer is a refusal.
#[tokio::test]
async fn database_of_a_newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    {
        let s = SqliteStore::open(&path).unwrap();
        s.set("users/a", json!({ "n": 1 })).await.unwrap();
    }
    Connection::open(&path).unwrap().execute("UPDATE meta SET value = 999 WHERE key = 'schema'", []).unwrap();
    let r = SqliteStore::open(&path).map(|_| ());
    eprintln!("INFO opening a database with meta.schema = 999: {}", kind(&r));
    let schema: i64 = Connection::open(&path).unwrap().query_row("SELECT value FROM meta WHERE key='schema'", [], |r| r.get(0)).unwrap();
    assert_eq!(schema, 999, "open must not rewrite the schema number");
    assert!(is_store_err(&r), "a database with a newer schema (999) was opened without complaint");
}

#[tokio::test]
async fn database_with_a_missing_meta_version_row_continues_above_existing_versions() {
    // A restored or hand-edited database: the counter row is gone but documents have versions.
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    {
        let s = SqliteStore::open(&path).unwrap();
        for i in 0..5 {
            s.set(&format!("c/{i}"), json!({})).await.unwrap();
        }
    }
    Connection::open(&path).unwrap().execute("DELETE FROM meta WHERE key = 'version'", []).unwrap();
    let s = SqliteStore::open(&path).unwrap();
    let old = s.get_doc("c/4").await.unwrap().unwrap();
    s.set("c/new", json!({})).await.unwrap();
    let new = s.get_doc("c/new").await.unwrap().unwrap();
    assert!(version(&new) > version(&old), "a new commit got version {} but an existing document has {}", new.version, old.version);
}

/// A database left by a future build in rollback-journal mode: its bytes, and the absence of
/// `-wal`, show that a refused `open` wrote nothing, not even the journal mode.
fn future_database(path: &Path, meta: &str) {
    let raw = Connection::open(path).unwrap();
    raw.execute_batch(&format!(
        "PRAGMA journal_mode = DELETE;
         CREATE TABLE docs (path TEXT PRIMARY KEY, collection TEXT NOT NULL, data TEXT NOT NULL, version INTEGER NOT NULL) WITHOUT ROWID;
         INSERT INTO docs VALUES ('users/a', 'users', '{{}}', 1);
         {meta}"
    ))
    .unwrap();
}

#[tokio::test]
async fn a_newer_schema_is_refused_at_once_and_nothing_is_written() {
    for (label, meta) in [
        ("schema 2", "CREATE TABLE meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) WITHOUT ROWID; INSERT INTO meta VALUES ('schema', 2), ('version', 1);"),
        ("other meta layout", "CREATE TABLE meta (name TEXT, info TEXT); INSERT INTO meta VALUES ('schema', 'v3');"),
        ("schema not a number", "CREATE TABLE meta (key TEXT PRIMARY KEY, value) WITHOUT ROWID; INSERT INTO meta VALUES ('schema', '2.0');"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        future_database(&path, meta);
        let before = std::fs::read(&path).unwrap();
        let t = std::time::Instant::now();
        let r = SqliteStore::open(&path).map(|_| ());
        assert!(is_store_err(&r), "{label}: {}", kind(&r));
        assert!(t.elapsed() < std::time::Duration::from_secs(1), "{label}: a refusal is not retried ({:?})", t.elapsed());
        if label == "schema 2" {
            let Err(AppError::Store(m)) = &r else { unreachable!() };
            assert!(m.contains("schema 2"), "{m}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), before, "{label}: the file was changed");
        assert!(!dir.path().join("db.sqlite-wal").exists(), "{label}: switched to WAL");
    }
}

#[tokio::test]
async fn an_older_or_missing_schema_number_opens() {
    for (label, change) in [("schema 0", "UPDATE meta SET value = 0 WHERE key = 'schema'"), ("no schema row", "DELETE FROM meta WHERE key = 'schema'")] {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        {
            let s = SqliteStore::open(&path).unwrap();
            s.set("users/a", json!({ "n": 1 })).await.unwrap();
        }
        Connection::open(&path).unwrap().execute(change, []).unwrap();
        let s = SqliteStore::open(&path).unwrap_or_else(|e| panic!("{label}: {e:?}"));
        assert_eq!(s.get("users/a").await.unwrap().unwrap(), json!({ "n": 1 }), "{label}");
        s.set("users/b", json!({})).await.unwrap();
        let schema: i64 = Connection::open(&path).unwrap().query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| r.get(0)).unwrap();
        assert_eq!(schema, if label == "schema 0" { 0 } else { 1 }, "{label}: an existing number is kept, a missing one written");
    }
}

#[tokio::test]
async fn the_counter_is_repaired_at_open_and_never_lowered() {
    // (counter as left by an operator, version of the next commit)
    for (label, counter, next) in [
        ("lower than a document", "2", 6),
        ("not a number", "'abc'", 6),
        ("higher (deleted documents)", "50", 51),
        ("as it should be", "5", 6),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        {
            let s = SqliteStore::open(&path).unwrap();
            for i in 0..5 {
                s.set(&format!("c/{i}"), json!({})).await.unwrap();
            }
        }
        Connection::open(&path).unwrap().execute(&format!("UPDATE meta SET value = {counter} WHERE key = 'version'"), []).unwrap();
        let s = SqliteStore::open(&path).unwrap();
        s.set("c/new", json!({})).await.unwrap();
        assert_eq!(version(&s.get_doc("c/new").await.unwrap().unwrap()), next, "{label}");
    }
    // a row with a version that is not a number is left out of the repair
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    drop(SqliteStore::open(&path).unwrap());
    Connection::open(&path).unwrap().execute_batch("INSERT INTO docs VALUES ('c/x', 'c', '{}', 'zzz'); INSERT INTO docs VALUES ('c/y', 'c', '{}', 7); DELETE FROM meta WHERE key = 'version';").unwrap();
    let s = SqliteStore::open(&path).unwrap();
    s.set("c/new", json!({})).await.unwrap();
    assert_eq!(version(&s.get_doc("c/new").await.unwrap().unwrap()), 8);
}

#[tokio::test]
async fn opening_a_healthy_database_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = db(&dir);
    {
        let s = SqliteStore::open(&path).unwrap();
        s.set("c/a", json!({})).await.unwrap();
    }
    // the last connection checkpointed and removed the WAL
    assert!(!dir.path().join("db.sqlite-wal").exists());
    let before = std::fs::read(&path).unwrap();
    let s = SqliteStore::open(&path).unwrap();
    s.get_doc("c/a").await.unwrap();
    let wal = std::fs::metadata(dir.path().join("db.sqlite-wal")).map(|m| m.len()).unwrap_or(0);
    assert_eq!(wal, 0, "open wrote to the WAL");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_is_followed_and_a_missing_target_is_created_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("disk")).unwrap();
    let target = dir.path().join("disk/real.sqlite");
    let link = dir.path().join("db.sqlite");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let via_link = SqliteStore::open(&link).unwrap();
    via_link.set("users/a", json!({ "token": "t" })).await.unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link stays a link");
    assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);
    // SQLite resolves the link: -wal and -shm sit next to the real file, where every
    // connection (through the link or not) looks for them
    assert!(dir.path().join("disk/real.sqlite-wal").exists());
    assert!(!dir.path().join("db.sqlite-wal").exists());
    let direct = SqliteStore::open(&target).unwrap();
    assert_eq!(direct.get("users/a").await.unwrap().unwrap(), json!({ "token": "t" }));
    direct.set("users/b", json!({})).await.unwrap();
    via_link.set("users/c", json!({})).await.unwrap();
    let versions: Vec<i64> = via_link.list("users", Query::new()).await.unwrap().iter().map(version).collect();
    assert_eq!(versions, vec![1, 2, 3]);
}

#[tokio::test]
async fn the_error_is_a_store_error_with_a_message() {
    let dir = tempfile::tempdir().unwrap();
    let r = SqliteStore::open(&dir.path().join("x/y")).map(|_| ());
    match r {
        Err(AppError::Store(m)) => assert!(!m.is_empty()),
        other => panic!("{}", kind(&other)),
    }
    let _: Value = json!(null);
}

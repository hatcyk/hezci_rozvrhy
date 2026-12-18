//! Document store in a local SQLite file: the store of the server in production
//! (see STORAGE.md). It answers exactly like `MemoryStore`: both filter, order and apply
//! writes with the shared code of `store.rs` (`QueryRun`, `stage_writes`).
use crate::error::{AppError, AppResult};
use crate::store::{collection_of, id_of, stage_writes, Doc, Precondition, Query, QueryRun, Store, Write};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, ErrorCode, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// `meta.schema` of the tables below. A database of a higher schema is refused by `open`.
const SCHEMA_VERSION: i64 = 1;

/// How long a statement (and `open` as a whole) waits for another connection's lock.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Tables of STORAGE.md.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS docs (
        path       TEXT PRIMARY KEY,
        collection TEXT NOT NULL,
        data       TEXT NOT NULL,
        version    INTEGER NOT NULL
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS docs_by_collection ON docs (collection);
    CREATE TABLE IF NOT EXISTS meta (
        key   TEXT PRIMARY KEY,
        value INTEGER NOT NULL
    ) WITHOUT ROWID;
";

/// A store kept in one SQLite database (file or memory). Cheap to share: `Arc<SqliteStore>`.
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    path: Option<PathBuf>,
    now: Arc<Mutex<Option<DateTime<Utc>>>>,
}

impl SqliteStore {
    /// Opens the database file, creating it (and its tables) when it does not exist.
    /// The parent directory must exist. Several processes may open one file at the same moment.
    /// A database of a newer schema than this build knows is refused (`AppError::Store`).
    pub fn open(path: &Path) -> AppResult<Self> {
        create_private_file(path)?;
        let mut conn = Connection::open(path).map_err(store_err)?;
        init(&mut conn, true)?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)), path: Some(path.to_path_buf()), now: Arc::new(Mutex::new(None)) })
    }

    /// A private database in memory, for tests.
    pub fn open_in_memory() -> AppResult<Self> {
        let mut conn = Connection::open_in_memory().map_err(store_err)?;
        init(&mut conn, false)?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)), path: None, now: Arc::new(Mutex::new(None)) })
    }

    /// True when the database holds no document at all, in any collection (a damaged row
    /// counts as a document).
    pub async fn is_empty(&self) -> AppResult<bool> {
        blocking(Arc::clone(&self.conn), |conn| {
            conn.query_row("SELECT NOT EXISTS (SELECT 1 FROM docs)", [], |r| r.get::<_, bool>(0)).map_err(store_err)
        })
        .await
    }

    /// The file this store was opened on (`None` for a database in memory).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Time used for `server_timestamp()`; `None` = the real clock (as `MemoryStore::now`).
    pub fn set_now(&self, now: Option<DateTime<Utc>>) {
        *lock(&self.now) = now;
    }
}

/// Lock that survives a panic of another holder: every change is one transaction, so the
/// database stays consistent.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn store_err(e: impl std::fmt::Display) -> AppError {
    AppError::Store(e.to_string())
}

/// On Unix the file holds push tokens: a missing file is created with mode 0600 before SQLite
/// sees it. A symlink is followed (SQLite follows it too and keeps `-wal`/`-shm` next to the
/// real file), so a dangling one gets a private target. An existing file is left as it is.
#[cfg(unix)]
fn create_private_file(path: &Path) -> AppResult<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let cannot = |e: std::io::Error| AppError::Store(format!("cannot create the database {}: {e}", path.display()));
    match std::fs::metadata(path) {
        Ok(_) => Ok(()),
        // without O_EXCL, so the target of a dangling symlink is created; a file created by
        // another process in between is opened as it is
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(path).map(|_| ()).map_err(cannot)
        }
        Err(e) => Err(cannot(e)),
    }
}

#[cfg(not(unix))]
fn create_private_file(_path: &Path) -> AppResult<()> {
    Ok(())
}

/// Why one attempt of `init` failed.
enum InitError {
    /// SQLite failed; retried while it is a lock held by another connection.
    Sql(rusqlite::Error),
    /// The database must not be used (a newer schema).
    Refused(AppError),
}

impl From<rusqlite::Error> for InitError {
    fn from(e: rusqlite::Error) -> Self {
        InitError::Sql(e)
    }
}

/// Another connection holds a lock SQLite did not wait for (or not long enough).
fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
}

/// Pragmas, tables and `meta` rows. Several processes may open one new file at the same moment;
/// SQLite does not use the busy handler for every lock conflict of the first steps (switching to
/// WAL answers SQLITE_BUSY at once), so a busy attempt is repeated after a short random pause,
/// within the `BUSY_TIMEOUT` budget. Every attempt is idempotent.
fn init(conn: &mut Connection, wal: bool) -> AppResult<()> {
    // `trusted_schema`: SQLite's advice for applications: views and triggers of the file may
    // not call functions with side effects (the schema here has none).
    conn.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA synchronous = NORMAL;").map_err(store_err)?;
    let deadline = Instant::now() + BUSY_TIMEOUT;
    let mut attempt: u32 = 0;
    loop {
        // the busy handler of this attempt waits at most for what is left of the budget
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        conn.busy_timeout(left).map_err(store_err)?;
        match init_once(conn, wal) {
            Ok(()) => break,
            Err(InitError::Sql(e)) if is_busy(&e) && Instant::now() < deadline => {
                let cap_ms = 1u64 << attempt.min(6);
                std::thread::sleep(Duration::from_millis(1 + (uuid::Uuid::new_v4().as_u128() % u128::from(cap_ms)) as u64));
                attempt += 1;
            }
            Err(InitError::Sql(e)) => return Err(store_err(e)),
            Err(InitError::Refused(e)) => return Err(e),
        }
    }
    conn.busy_timeout(BUSY_TIMEOUT).map_err(store_err)
}

/// One attempt of `init`. The schema is checked before anything is written (also before the
/// journal mode), then everything else is one `BEGIN IMMEDIATE` transaction.
fn init_once(conn: &mut Connection, wal: bool) -> Result<(), InitError> {
    check_schema(conn)?;
    if wal {
        // Returns the mode now in force; WAL is not available in memory, so only file stores ask.
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            tracing::warn!("SQLite keeps journal mode {mode} instead of WAL: readers and writers block each other");
        }
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_schema(&tx)?;
    tx.execute_batch(SCHEMA)?;
    tx.execute("INSERT OR IGNORE INTO meta (key, value) VALUES ('schema', ?1)", params![SCHEMA_VERSION])?;
    // The counter never stays below a stored version (a lost or hand-edited `meta` row), or a
    // new commit could repeat the version of an existing document and a stale precondition
    // would hold. No write when the counter is fine.
    tx.execute(
        "INSERT INTO meta (key, value) \
         VALUES ('version', (SELECT coalesce(max(version), 0) FROM docs WHERE typeof(version) = 'integer')) \
         ON CONFLICT (key) DO UPDATE SET value = excluded.value \
         WHERE typeof(meta.value) <> 'integer' OR meta.value < excluded.value",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

/// Refuses a database whose `meta.schema` is higher than `SCHEMA_VERSION` (its layout is
/// unknown to this build; writing into it could corrupt it). A missing table or row is a new
/// database.
fn check_schema(conn: &Connection) -> Result<(), InitError> {
    let has_meta: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
        [],
        |r| r.get(0),
    )?;
    if !has_meta {
        return Ok(());
    }
    let schema: Option<rusqlite::types::Value> =
        conn.query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| r.get(0)).optional()?;
    match schema {
        None => Ok(()),
        Some(rusqlite::types::Value::Integer(v)) if v <= SCHEMA_VERSION => Ok(()),
        Some(rusqlite::types::Value::Integer(v)) => Err(InitError::Refused(AppError::Store(format!(
            "the database has schema {v}, this build knows schema {SCHEMA_VERSION} and older: not opened"
        )))),
        Some(other) => Err(InitError::Refused(AppError::Store(format!(
            "the database has a schema of type {:?} in meta: not opened",
            other.data_type()
        )))),
    }
}

/// Runs database work on the blocking pool with the connection locked.
///
/// The work runs to its end even when the calling future is dropped (`spawn_blocking` cannot
/// be cancelled): a commit is then applied or not, as a whole, and its answer is lost.
async fn blocking<T, F>(conn: Arc<Mutex<Connection>>, f: F) -> AppResult<T>
where
    F: FnOnce(&mut Connection) -> AppResult<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let mut conn = lock(&conn);
        // Every transaction is a rusqlite `Transaction`, rolled back when it is dropped, also
        // while a panic unwinds. Should one still be open (its ROLLBACK failed), it is ended
        // here, or every later commit would fail ("cannot start a transaction within a
        // transaction").
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        f(&mut conn)
    })
    .await
    .map_err(store_err)?
}

/// The stored JSON of a document. Every document is an object (`MemoryStore` can hold nothing
/// else); a row holding anything else, or no JSON, is damage and an error.
fn parse_data(path: &str, text: &str) -> AppResult<Value> {
    match serde_json::from_str::<Value>(text) {
        Ok(data @ Value::Object(_)) => Ok(data),
        Ok(_) => Err(AppError::Store(format!("document {path} is not a JSON object"))),
        Err(e) => Err(AppError::Store(format!("document {path} is not valid JSON: {e}"))),
    }
}

const SELECT_ROW: &str = "SELECT data, version FROM docs WHERE path = ?1";

/// Data and version of a row, `None` when the document is missing.
fn read_row(conn: &Connection, path: &str) -> AppResult<Option<(Value, i64)>> {
    let row: Option<(String, i64)> = conn
        .prepare_cached(SELECT_ROW)
        .and_then(|mut stmt| {
            stmt.query_row(params![path], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).optional()
        })
        .map_err(store_err)?;
    match row {
        Some((text, version)) => Ok(Some((parse_data(path, &text)?, version))),
        None => Ok(None),
    }
}

/// The documents of a collection as stored, in the order of `list`, before any query.
const SELECT_COLLECTION: &str = "SELECT path, data, version FROM docs WHERE collection = ?1";

/// Calls `each` with every row of the collection, its data parsed; stops at the first error.
fn for_each_row(conn: &Connection, collection: &str, mut each: impl FnMut(String, Value, i64)) -> AppResult<()> {
    let mut stmt = conn.prepare_cached(SELECT_COLLECTION).map_err(store_err)?;
    let rows = stmt
        .query_map(params![collection], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
        .map_err(store_err)?;
    for row in rows {
        let (path, text, version) = row.map_err(store_err)?;
        let data = parse_data(&path, &text)?;
        each(path, data, version);
    }
    Ok(())
}

/// The commit: preconditions, staging, one new version for every row written.
fn commit_blocking(
    conn: &mut Connection,
    now: &Mutex<Option<DateTime<Utc>>>,
    writes: Vec<Write>,
    preconditions: Vec<Precondition>,
) -> AppResult<bool> {
    // Dropped (rolled back) on every early return.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(store_err)?;
    for p in &preconditions {
        let current: Option<i64> = tx
            .query_row("SELECT version FROM docs WHERE path = ?1", params![p.path], |r| r.get::<_, i64>(0))
            .optional()
            .map_err(store_err)?;
        if current.map(|v| v.to_string()) != p.version {
            return Ok(false);
        }
    }
    let at = (*lock(now)).unwrap_or_else(Utc::now);
    let pending = stage_writes(writes, at, |path| read_row(&tx, path).map(|row| row.map(|(data, _)| data)))?;
    if pending.is_empty() {
        tx.commit().map_err(store_err)?;
        return Ok(true);
    }
    tx.execute("UPDATE meta SET value = value + 1 WHERE key = 'version'", []).map_err(store_err)?;
    let version: i64 = tx
        .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| r.get::<_, i64>(0))
        .map_err(store_err)?;
    for (path, next) in pending {
        match next {
            Some(data) => {
                let text = serde_json::to_string(&data).map_err(store_err)?;
                let collection = collection_of(&path).to_string();
                tx.execute(
                    "INSERT INTO docs (path, collection, data, version) VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(path) DO UPDATE SET data = excluded.data, version = excluded.version",
                    params![path, collection, text, version],
                )
                .map_err(store_err)?;
            }
            None => {
                tx.execute("DELETE FROM docs WHERE path = ?1", params![path]).map_err(store_err)?;
            }
        }
    }
    tx.commit().map_err(store_err)?;
    Ok(true)
}

#[async_trait]
impl Store for SqliteStore {
    async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
        let path = path.to_string();
        blocking(Arc::clone(&self.conn), move |conn| {
            let Some((data, version)) = read_row(conn, &path)? else {
                return Ok(None);
            };
            let id = id_of(&path).to_string();
            Ok(Some(Doc { path, id, data, version: version.to_string() }))
        })
        .await
    }

    async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
        let collection = collection.to_string();
        blocking(Arc::clone(&self.conn), move |conn| {
            let run = QueryRun::new(&query);
            let mut docs = Vec::new();
            for_each_row(conn, &collection, |path, data, version| {
                if run.accepts(&data) {
                    let id = id_of(&path).to_string();
                    docs.push(Doc { path, id, data, version: version.to_string() });
                }
            })?;
            Ok(run.finish(docs))
        })
        .await
    }

    async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
        // Not `SELECT COUNT(*)`, also without filters: it would count a damaged row that makes
        // `list` fail. (5000 user documents: `list` 11 ms, `COUNT(*)` 0.2 ms.)
        Ok(self.list(collection, query).await?.len())
    }

    /// One read transaction: the documents are one snapshot (never half of a commit of another
    /// handle or process), read in one trip to the blocking pool. Order and `None`s as `get_doc`.
    async fn get_many(&self, paths: &[String]) -> AppResult<Vec<Option<Doc>>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let paths = paths.to_vec();
        blocking(Arc::clone(&self.conn), move |conn| {
            // deferred: the snapshot is taken by the first read and kept to the end
            let tx = conn.transaction().map_err(store_err)?;
            let mut out = Vec::with_capacity(paths.len());
            for path in paths {
                out.push(read_row(&tx, &path)?.map(|(data, version)| {
                    let id = id_of(&path).to_string();
                    Doc { path, id, data, version: version.to_string() }
                }));
            }
            tx.commit().map_err(store_err)?;
            Ok(out)
        })
        .await
    }

    async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
        let now = Arc::clone(&self.now);
        blocking(Arc::clone(&self.conn), move |conn| commit_blocking(conn, &now, writes, preconditions)).await
    }

    async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
        let path = format!("{collection}/{}", uuid::Uuid::new_v4().simple());
        self.commit(vec![Write::Create { path: path.clone(), data }], vec![]).await?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{array_remove, array_union, delete_field, increment, server_timestamp, ts, Dir, MemoryStore, Op};
    use serde_json::json;

    fn ids(docs: &[Doc]) -> Vec<&str> {
        docs.iter().map(|d| d.id.as_str()).collect()
    }

    fn w_set(path: &str, data: Value) -> Write {
        Write::Set { path: path.into(), data, merge: false }
    }
    fn w_merge(path: &str, data: Value) -> Write {
        Write::Set { path: path.into(), data, merge: true }
    }
    fn w_update(path: &str, fields: Value) -> Write {
        Write::Update { path: path.into(), fields }
    }
    fn w_create(path: &str, data: Value) -> Write {
        Write::Create { path: path.into(), data }
    }
    fn w_delete(path: &str) -> Write {
        Write::Delete { path: path.into() }
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    // ---- the unit tests of store.rs, against SQLite in memory

    #[tokio::test]
    async fn set_get_update_query() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("users/a", json!({ "n": 1, "tags": ["x"], "nested": { "k": 1 } })).await.unwrap();
        s.set("users/b", json!({ "n": 5 })).await.unwrap();
        s.update("users/a", json!({ "n": increment(2), "tags": array_union(vec![json!("y")]), "nested.k": delete_field() })).await.unwrap();
        assert_eq!(s.get("users/a").await.unwrap().unwrap(), json!({ "n": 3, "tags": ["x", "y"], "nested": {} }));
        let big = s.list("users", Query::new().filter("n", Op::Gt, json!(3)).order("n", Dir::Desc)).await.unwrap();
        assert_eq!(ids(&big), vec!["b"]);
        assert!(!s.create("users/a", json!({})).await.unwrap());
        assert!(s.update("users/missing", json!({ "n": 1 })).await.is_err());
    }

    #[tokio::test]
    async fn commit_with_precondition() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("system/x", json!({ "v": 1 })).await.unwrap();
        let doc = s.get_doc("system/x").await.unwrap().unwrap();
        s.set("system/x", json!({ "v": 2 })).await.unwrap();
        let stale = Precondition { path: "system/x".into(), version: Some(doc.version) };
        let ok = s.commit(vec![w_set("system/x", json!({ "v": 3 }))], vec![stale]).await.unwrap();
        assert!(!ok);
        assert_eq!(s.get("system/x").await.unwrap().unwrap(), json!({ "v": 2 }));
    }

    #[tokio::test]
    async fn update_with_map_value_holding_a_transform_replaces_the_map_first() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("c/a", json!({ "m": { "k": 5, "j": 1 } })).await.unwrap();
        s.update("c/a", json!({ "m": { "k": increment(1) } })).await.unwrap();
        assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "m": { "k": 1 } }));
    }

    #[tokio::test]
    async fn increment_keeps_doubles_and_saturates_integers() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("c/a", json!({ "d": 1.5, "i": i64::MAX })).await.unwrap();
        s.update("c/a", json!({ "d": increment(1), "i": increment(1), "new": { "$increment": 2.0 } })).await.unwrap();
        let d = s.get("c/a").await.unwrap().unwrap();
        assert_eq!(d["d"].as_f64(), Some(2.5));
        assert_eq!(d["i"], json!(i64::MAX));
        assert!(d["new"].is_f64(), "a double operand on a missing field stays a double: {d}");
        s.set("c/b", json!({ "d": 1.5 })).await.unwrap();
        s.update("c/b", json!({ "d": { "$increment": 0.5 } })).await.unwrap();
        assert!(s.get("c/b").await.unwrap().unwrap()["d"].is_f64(), "2.0 stays a double");
    }

    #[tokio::test]
    async fn array_transforms_compare_numbers_by_value() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("c/a", json!({ "t": [1, 2.5] })).await.unwrap();
        s.update("c/a", json!({ "t": array_union(vec![json!(1.0), json!(3)]) })).await.unwrap();
        assert_eq!(s.get("c/a").await.unwrap().unwrap()["t"], json!([1, 2.5, 3]));
        s.update("c/a", json!({ "t": array_remove(vec![json!(3.0)]) })).await.unwrap();
        assert_eq!(s.get("c/a").await.unwrap().unwrap()["t"], json!([1, 2.5]));
    }

    #[tokio::test]
    async fn in_and_array_contains_compare_numbers_by_value() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("c/a", json!({ "n": 2, "t": [1.0] })).await.unwrap();
        assert_eq!(ids(&s.list("c", Query::new().filter("n", Op::In, json!([2.0]))).await.unwrap()), vec!["a"]);
        assert_eq!(ids(&s.list("c", Query::new().filter("t", Op::ArrayContains, json!(1))).await.unwrap()), vec!["a"]);
    }

    #[tokio::test]
    async fn equality_compares_timestamps_by_instant() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("c/a", json!({ "t": { "$timestamp": "2026-01-01T00:00:00Z" } })).await.unwrap();
        let q = Query::new().filter("t", Op::Eq, json!({ "$timestamp": "2026-01-01T00:00:00.000Z" }));
        assert_eq!(ids(&s.list("c", q).await.unwrap()), vec!["a"]);
    }

    #[tokio::test]
    async fn inequality_filter_orders_by_its_field_before_limit() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("c/a", json!({ "n": 9 })).await.unwrap();
        s.set("c/b", json!({ "n": 1 })).await.unwrap();
        s.set("c/c", json!({ "n": 5 })).await.unwrap();
        let got = s.list("c", Query::new().filter("n", Op::Gt, json!(0)).limit(2)).await.unwrap();
        assert_eq!(ids(&got), vec!["b", "c"]);
        s.set("c/d", json!({ "g": 1, "n": 2 })).await.unwrap();
        s.set("c/e", json!({ "g": 1, "n": 3 })).await.unwrap();
        let got = s.list("c", Query::new().filter("n", Op::Ne, json!(0)).order("g", Dir::Desc)).await.unwrap();
        assert_eq!(ids(&got), vec!["e", "d"]);
    }

    #[tokio::test]
    async fn ne_null_means_exists_and_not_null() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("c/a", json!({ "x": null })).await.unwrap();
        s.set("c/b", json!({ "x": 0 })).await.unwrap();
        s.set("c/c", json!({})).await.unwrap();
        assert_eq!(ids(&s.list("c", Query::new().filter("x", Op::Ne, Value::Null)).await.unwrap()), vec!["b"]);
        assert_eq!(ids(&s.list("c", Query::new().filter("x", Op::Eq, Value::Null)).await.unwrap()), vec!["a"]);
    }

    #[tokio::test]
    async fn writes_of_one_commit_share_a_version() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.batch(vec![w_set("c/a", json!({})), w_set("c/b", json!({}))]).await.unwrap();
        let a = s.get_doc("c/a").await.unwrap().unwrap().version;
        assert_eq!(a, s.get_doc("c/b").await.unwrap().unwrap().version);
        s.set("c/a", json!({ "x": 1 })).await.unwrap();
        assert_ne!(a, s.get_doc("c/a").await.unwrap().unwrap().version);
    }

    // ---- differential test against MemoryStore

    #[derive(Clone, Copy)]
    enum Pre {
        /// Must still have the version it has now (read from the reference store).
        Current(&'static str),
        /// Must not exist.
        Missing(&'static str),
        /// Must have this version (usually a stale one).
        Version(&'static str, &'static str),
    }

    #[derive(Clone)]
    enum Step {
        Now(DateTime<Utc>),
        Commit(Vec<Write>, Vec<Pre>),
    }

    fn script() -> Vec<Step> {
        use Step::{Commit, Now};
        vec![
            Now(at("2026-03-01T10:00:00.123Z")),
            Commit(vec![w_set("users/a", json!({"n": 1, "tags": ["x"], "nested": {"k": 1}})), w_set("users/b", json!({"n": 5, "tags": []})), w_set("users/c", json!({"n": 3, "name": "c"}))], vec![]),
            Commit(vec![w_create("users/d", json!({"n": 2}))], vec![]),
            Commit(vec![w_create("users/a", json!({"n": 9}))], vec![]),
            Commit(vec![w_create("users/e", json!({"n": 7})), w_create("users/a", json!({}))], vec![]),
            Commit(vec![w_update("users/a", json!({"n": increment(4), "tags": array_union(vec![json!("y")]), "nested.k": delete_field()}))], vec![]),
            Commit(vec![w_update("users/missing", json!({"n": 1}))], vec![]),
            Commit(vec![w_merge("users/b", json!({"nested": {"deep": {"x": 1}}}))], vec![]),
            Commit(vec![w_merge("users/b", json!({"nested": {"deep": {"y": 2, "z": null}}}))], vec![]),
            Commit(vec![w_update("users/c", json!({"nested.deep.k": 1, "tags": array_remove(vec![json!("q")])}))], vec![]),
            Commit(vec![w_merge("users/c", json!({"n": server_timestamp(), "at": server_timestamp()}))], vec![]),
            Now(at("2026-03-02T11:30:00Z")),
            Commit(vec![w_update("users/d", json!({"at": server_timestamp(), "n": increment(-1)}))], vec![]),
            Commit(vec![w_delete("users/b")], vec![]),
            Commit(vec![w_delete("users/nonexistent")], vec![]),
            Commit(vec![w_set("users/a", json!({"n": 2, "tags": ["x", "y", "x"]}))], vec![Pre::Current("users/a")]),
            Commit(vec![w_set("users/a", json!({"n": 100}))], vec![Pre::Version("users/a", "0")]),
            Commit(vec![w_set("users/f", json!({"n": 1}))], vec![Pre::Missing("users/f")]),
            Commit(vec![w_set("users/f", json!({"n": 2}))], vec![Pre::Missing("users/f")]),
            Commit(vec![w_set("users/g", json!({"n": 1})), w_update("users/g", json!({"n": increment(1)})), w_merge("users/g", json!({"extra": {"a": 1}}))], vec![]),
            Commit(vec![w_set("users/h", json!({"n": 3})), w_merge("users/h", json!({"tags": array_union(vec![json!("a")])}))], vec![]),
            Commit(vec![w_set("system/x", json!({"v": 1})), w_set("users/a/tokens/t1", json!({"token": "abc", "n": 1}))], vec![]),
            Commit(vec![w_set("users/a/tokens/t2", json!({"n": 2}))], vec![]),
            Commit(vec![w_delete("users/a/tokens/t1")], vec![]),
            Commit(vec![w_set("timetables/Class_1A", json!({"data": [{"a": 1}], "n": 1.5}))], vec![]),
            Commit(vec![w_update("timetables/Class_1A", json!({"n": {"$increment": 0.5}}))], vec![]),
            Commit(vec![w_update("users/c", json!({"n": increment(i64::MAX)}))], vec![]),
            Commit(vec![], vec![]),
            Commit(vec![w_set("users/e", json!({}))], vec![]),
            Commit(vec![w_create("users/e", json!({"n": 1}))], vec![]),
            Commit(vec![w_merge("users/c", json!({"tags": array_union(vec![json!(1), json!(2.0), json!("x")])}))], vec![]),
            Commit(vec![w_set("aggregates/changes_Actual", json!({"items": [{"id": 1}], "n": 2}))], vec![]),
            Commit(vec![w_update("aggregates/changes_Actual", json!({"items": array_remove(vec![json!({"id": 1})])}))], vec![]),
            Commit(vec![w_delete("users/a")], vec![Pre::Current("users/a")]),
            Commit(vec![w_set("users/a", json!({"n": 1}))], vec![Pre::Current("users/a")]),
            Commit(vec![w_set("timetables/Class_1B", json!({"data": []}))], vec![Pre::Version("timetables/Class_1A", "1")]),
            Now(at("2026-03-03T08:00:00Z")),
            Commit(vec![w_set("users/k", json!({"at": server_timestamp(), "nested": {"at": server_timestamp()}}))], vec![]),
            Commit(vec![w_update("users/k", json!({"at": server_timestamp()})), w_update("users/zzz", json!({"n": 1}))], vec![]),
            Commit(vec![w_create("users/c", json!({}))], vec![]),
            Commit(vec![w_set("users/c", json!({"n": 1}))], vec![Pre::Current("users/c"), Pre::Missing("users/q")]),
            Commit(vec![w_set("users/q", json!({}))], vec![Pre::Current("users/c"), Pre::Version("users/c", "bogus")]),
            Commit(vec![w_delete("users/c"), w_set("users/c", json!({"x": 1}))], vec![]),
            Commit(vec![w_update("users/d", json!({"n": delete_field()}))], vec![]),
            Commit(vec![w_set("users/d", json!({"arr": [{"b": 1, "a": 2}]}))], vec![]),
            Commit(vec![w_update("users/d", json!({"arr": array_union(vec![json!({"a": 2, "b": 1})])}))], vec![]),
            Commit(vec![w_update("users/d", json!({"arr": array_remove(vec![json!({"a": 2, "b": 1.0})])}))], vec![]),
            Commit(vec![w_set("users/g", json!({})), w_delete("users/g")], vec![]),
        ]
    }

    const PATHS: &[&str] = &[
        "users/a", "users/b", "users/c", "users/d", "users/e", "users/f", "users/g", "users/h", "users/k", "users/q",
        "users/zzz", "users/missing", "users/nonexistent", "users/a/tokens/t1", "users/a/tokens/t2", "system/x",
        "timetables/Class_1A", "timetables/Class_1B", "aggregates/changes_Actual",
    ];

    fn queries() -> Vec<(&'static str, Query)> {
        vec![
            ("users", Query::new()),
            ("users", Query::new().filter("n", Op::Eq, json!(3))),
            ("users", Query::new().filter("n", Op::Ne, json!(3))),
            ("users", Query::new().filter("n", Op::Lt, json!(5))),
            ("users", Query::new().filter("n", Op::Le, json!(5))),
            ("users", Query::new().filter("n", Op::Gt, json!(1))),
            ("users", Query::new().filter("n", Op::Ge, json!(1))),
            ("users", Query::new().filter("tags", Op::ArrayContains, json!("x"))),
            ("users", Query::new().filter("n", Op::In, json!([1, 3, "s", 2.0]))),
            ("users", Query::new().filter("nested.deep.y", Op::Eq, json!(2))),
            ("users", Query::new().order("n", Dir::Asc)),
            ("users", Query::new().order("n", Dir::Desc).limit(2)),
            ("users", Query::new().order("n", Dir::Asc).start_after(vec![json!(2)])),
            ("users", Query::new().order("n", Dir::Desc).start_after(vec![json!(3)]).limit(3)),
            ("users", Query::new().filter("n", Op::Gt, json!(0)).limit(2)),
            ("users", Query::new().select(&["n", "nested.deep"])),
            ("users/a/tokens", Query::new()),
            ("timetables", Query::new().order("n", Dir::Desc)),
            ("aggregates", Query::new()),
            ("system", Query::new()),
            ("", Query::new()),
        ]
    }

    fn outcome(r: &AppResult<bool>) -> String {
        match r {
            Ok(b) => format!("ok {b}"),
            Err(AppError::Conflict(_)) => "conflict".into(),
            Err(AppError::NotFound(_)) => "not found".into(),
            Err(e) => format!("other: {e}"),
        }
    }

    #[tokio::test]
    async fn same_answers_as_memory_store() {
        let mem = MemoryStore::new();
        let sql = SqliteStore::open_in_memory().unwrap();
        let mut outcomes = Vec::new();
        let steps = script();
        assert!(steps.len() >= 40);
        for (i, step) in steps.into_iter().enumerate() {
            match step {
                Step::Now(t) => {
                    *mem.now.lock().unwrap() = Some(t);
                    sql.set_now(Some(t));
                }
                Step::Commit(writes, pres) => {
                    let mut preconditions = Vec::new();
                    for p in pres {
                        preconditions.push(match p {
                            Pre::Current(path) => Precondition { path: path.into(), version: mem.get_doc(path).await.unwrap().map(|d| d.version) },
                            Pre::Missing(path) => Precondition { path: path.into(), version: None },
                            Pre::Version(path, v) => Precondition { path: path.into(), version: Some(v.into()) },
                        });
                    }
                    let a = mem.commit(writes.clone(), preconditions.clone()).await;
                    let b = sql.commit(writes, preconditions).await;
                    assert_eq!(outcome(&a), outcome(&b), "step {i}");
                    outcomes.push(outcome(&a));
                }
            }
            for p in PATHS {
                assert_eq!(mem.get_doc(p).await.unwrap(), sql.get_doc(p).await.unwrap(), "step {i}: {p}");
            }
        }
        for kind in ["ok true", "ok false", "conflict", "not found"] {
            assert!(outcomes.iter().any(|o| o == kind), "the script never gives {kind}");
        }
        for (collection, query) in queries() {
            let a = mem.list(collection, query.clone()).await.unwrap();
            let b = sql.list(collection, query.clone()).await.unwrap();
            assert_eq!(a, b, "list of {collection:?} with {query:?}");
            assert_eq!(mem.count(collection, query.clone()).await.unwrap(), sql.count(collection, query).await.unwrap());
        }
        assert!(!mem.dump().is_empty());
    }

    // ---- persistence, sharing, atomicity

    #[tokio::test]
    async fn documents_and_versions_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let before = {
            let s = SqliteStore::open(&path).unwrap();
            assert_eq!(s.path(), Some(path.as_path()));
            s.set("users/a", json!({ "n": 1 })).await.unwrap();
            s.get_doc("users/a").await.unwrap().unwrap()
        };
        let s = SqliteStore::open(&path).unwrap();
        assert_eq!(s.get_doc("users/a").await.unwrap(), Some(before.clone()));
        s.set("users/b", json!({})).await.unwrap();
        let b = s.get_doc("users/b").await.unwrap().unwrap();
        assert!(b.version.parse::<i64>().unwrap() > before.version.parse::<i64>().unwrap());
    }

    #[tokio::test]
    async fn two_stores_on_one_file_share_data_and_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let a = SqliteStore::open(&path).unwrap();
        let b = SqliteStore::open(&path).unwrap();
        a.set("system/x", json!({ "v": 1 })).await.unwrap();
        let seen = b.get_doc("system/x").await.unwrap().unwrap();
        assert_eq!(seen.data, json!({ "v": 1 }));
        a.set("system/x", json!({ "v": 2 })).await.unwrap();
        let stale = Precondition { path: "system/x".into(), version: Some(seen.version) };
        assert!(!b.commit(vec![w_set("system/x", json!({ "v": 3 }))], vec![stale]).await.unwrap());
        assert_eq!(b.get("system/x").await.unwrap().unwrap(), json!({ "v": 2 }));
        let mut versions = Vec::new();
        for i in 0..6 {
            let s = if i % 2 == 0 { &a } else { &b };
            s.set("system/y", json!({ "i": i })).await.unwrap();
            versions.push(a.get_doc("system/y").await.unwrap().unwrap().version.parse::<i64>().unwrap());
        }
        assert!(versions.windows(2).all(|w| w[0] < w[1]), "{versions:?}");
    }

    #[tokio::test]
    async fn failed_writes_leave_nothing_and_keep_the_counter() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("system/x", json!({ "v": 1 })).await.unwrap();
        let failed = s.commit(vec![w_set("users/a", json!({})), w_create("system/x", json!({}))], vec![]).await;
        assert!(matches!(failed, Err(AppError::Conflict(_))));
        assert_eq!(s.get_doc("users/a").await.unwrap(), None);
        let failed = s.commit(vec![w_set("users/b", json!({}))], vec![Precondition { path: "system/x".into(), version: Some("99".into()) }]).await;
        assert!(!failed.unwrap());
        assert_eq!(s.get_doc("users/b").await.unwrap(), None);
        assert_eq!(s.get_doc("system/x").await.unwrap().unwrap().version, "1");
        s.set("system/y", json!({})).await.unwrap();
        assert_eq!(s.get_doc("system/y").await.unwrap().unwrap().version, "2");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_read_modify_write_loses_no_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let seed = SqliteStore::open(&path).unwrap();
        seed.set("system/counter", json!({ "n": 0 })).await.unwrap();
        let mut tasks = Vec::new();
        for _ in 0..16 {
            // one connection per task: the writers really contend on the file
            let store = SqliteStore::open(&path).unwrap();
            tasks.push(tokio::spawn(async move {
                for _ in 0..25 {
                    loop {
                        let doc = store.get_doc("system/counter").await.unwrap().unwrap();
                        let n = doc.data["n"].as_i64().unwrap();
                        let precondition = Precondition { path: "system/counter".into(), version: Some(doc.version) };
                        let written = store
                            .commit(vec![w_set("system/counter", json!({ "n": n + 1 }))], vec![precondition])
                            .await
                            .unwrap();
                        if written {
                            break;
                        }
                    }
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(seed.get("system/counter").await.unwrap().unwrap(), json!({ "n": 400 }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn new_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let s = SqliteStore::open(&path).unwrap();
        s.set("users/a", json!({})).await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // ---- failures in production

    #[tokio::test]
    async fn is_empty_sees_every_collection() {
        let s = SqliteStore::open_in_memory().unwrap();
        assert!(s.is_empty().await.unwrap());
        s.set("whatever/x", json!({})).await.unwrap();
        assert!(!s.is_empty().await.unwrap());
        s.delete("whatever/x").await.unwrap();
        assert!(s.is_empty().await.unwrap());
        s.set("a/b/c/d", json!({ "n": 1 })).await.unwrap();
        assert!(!s.is_empty().await.unwrap(), "a subcollection document counts");
    }

    #[tokio::test]
    async fn a_full_disk_rolls_the_commit_back_and_the_store_stays_usable() {
        let dir = tempfile::tempdir().unwrap();
        let s = SqliteStore::open(&dir.path().join("db.sqlite")).unwrap();
        s.set("c/small", json!({ "n": 1 })).await.unwrap();
        let pages: i64 = lock(&s.conn).query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
        // the file may not grow any more: SQLITE_FULL as on a full disk
        lock(&s.conn).query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(())).unwrap();
        let big = "x".repeat(200_000);
        let r = s.commit(vec![w_set("c/first", json!({ "n": 2 })), w_set("c/big", json!({ "pad": big }))], vec![]).await;
        match &r {
            Err(AppError::Store(m)) => assert!(m.contains("full"), "{m}"),
            other => panic!("expected a store error, got {other:?}"),
        }
        assert!(lock(&s.conn).is_autocommit(), "the transaction was left open");
        assert_eq!(s.get_doc("c/first").await.unwrap(), None, "half of the failed commit is visible");
        assert_eq!(s.get_doc("c/small").await.unwrap().unwrap().version, "1");
        // small writes still fit, the counter continues without a gap
        s.update("c/small", json!({ "n": 3 })).await.unwrap();
        assert_eq!(s.get_doc("c/small").await.unwrap().unwrap().version, "2");
        lock(&s.conn).query_row("PRAGMA max_page_count = 1073741823", [], |_| Ok(())).unwrap();
        s.set("c/big", json!({ "pad": "x".repeat(200_000) })).await.unwrap();
        assert_eq!(s.count("c", Query::new()).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn a_panic_inside_a_transaction_rolls_it_back_and_the_store_stays_usable() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.set("c/a", json!({ "n": 1 })).await.unwrap();
        let r: AppResult<()> = blocking(Arc::clone(&s.conn), |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(store_err)?;
            tx.execute("UPDATE docs SET data = '{\"n\":99}' WHERE path = 'c/a'", []).map_err(store_err)?;
            panic!("a bug in the middle of a commit");
        })
        .await;
        assert!(matches!(r, Err(AppError::Store(_))), "{r:?}");
        assert!(s.conn.is_poisoned(), "the panic happened while the connection was locked");
        assert!(lock(&s.conn).is_autocommit());
        assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "n": 1 }));
        s.update("c/a", json!({ "n": increment(1) })).await.unwrap();
        assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "n": 2 }));
    }

    #[tokio::test]
    async fn a_transaction_left_open_is_rolled_back_by_the_next_call() {
        let s = SqliteStore::open_in_memory().unwrap();
        blocking(Arc::clone(&s.conn), |conn| {
            conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO docs VALUES ('c/ghost', 'c', '{}', 1);").map_err(store_err)
        })
        .await
        .unwrap();
        assert!(!lock(&s.conn).is_autocommit());
        assert_eq!(s.get_doc("c/ghost").await.unwrap(), None);
        s.set("c/a", json!({})).await.unwrap();
        assert_eq!(s.count("c", Query::new()).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn connection_does_not_trust_the_schema_of_the_file() {
        let s = SqliteStore::open_in_memory().unwrap();
        let trusted: i64 = lock(&s.conn).query_row("PRAGMA trusted_schema", [], |r| r.get(0)).unwrap();
        assert_eq!(trusted, 0);
        let dir = tempfile::tempdir().unwrap();
        let f = SqliteStore::open(&dir.path().join("db.sqlite")).unwrap();
        let (trusted, sync): (i64, i64) = lock(&f.conn)
            .query_row("SELECT * FROM pragma_trusted_schema, pragma_synchronous", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((trusted, sync), (0, 1), "trusted_schema off, synchronous NORMAL");
    }

    #[tokio::test]
    async fn get_many_keeps_order_gaps_and_repeats_like_the_default() {
        let s = SqliteStore::open_in_memory().unwrap();
        let m = MemoryStore::new();
        for st in [&s as &dyn Store, &m as &dyn Store] {
            st.set("c/a", json!({ "x": 1 })).await.unwrap();
            st.set("c/b", json!({ "x": 2 })).await.unwrap();
        }
        let paths: Vec<String> = ["c/b", "c/none", "c/a", "c/b", "", "c"].iter().map(|p| p.to_string()).collect();
        assert_eq!(s.get_many(&paths).await.unwrap(), m.get_many(&paths).await.unwrap());
        assert!(s.get_many(&[]).await.unwrap().is_empty());
        {
            let raw = lock(&s.conn);
            raw.execute("INSERT INTO docs VALUES ('c/bad', 'c', '[1]', 7)", []).unwrap();
        }
        let r = s.get_many(&["c/a".to_string(), "c/bad".to_string()]).await;
        assert!(matches!(r, Err(AppError::Store(_))), "{r:?}");
    }

    #[tokio::test]
    async fn invalid_json_row_is_a_store_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let s = SqliteStore::open(&path).unwrap();
        s.set("users/ok", json!({})).await.unwrap();
        {
            let raw = Connection::open(&path).unwrap();
            raw.execute("INSERT INTO docs (path, collection, data, version) VALUES ('users/bad', 'users', '{not json', 1)", []).unwrap();
        }
        assert!(matches!(s.get_doc("users/bad").await, Err(AppError::Store(_))));
        assert!(matches!(s.list("users", Query::new()).await, Err(AppError::Store(_))));
        assert!(s.get_doc("users/ok").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn add_creates_a_document_with_a_generated_id() {
        let s = SqliteStore::open_in_memory().unwrap();
        let path = s.add("tokens", json!({ "token": "t" })).await.unwrap();
        assert!(path.starts_with("tokens/"));
        let doc = s.get_doc(&path).await.unwrap().unwrap();
        assert_eq!(doc.id, path.trim_start_matches("tokens/"));
        assert_eq!(doc.data, json!({ "token": "t" }));
        assert_eq!(s.count("tokens", Query::new()).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn server_timestamp_uses_set_now() {
        let s = SqliteStore::open_in_memory().unwrap();
        let t = at("2026-05-06T07:08:09.010Z");
        s.set_now(Some(t));
        s.set("c/a", json!({ "at": server_timestamp() })).await.unwrap();
        assert_eq!(s.get("c/a").await.unwrap().unwrap()["at"], ts(t));
    }
}

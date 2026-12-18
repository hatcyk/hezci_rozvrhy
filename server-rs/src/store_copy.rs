//! Copies documents from one store to another: the one-off move of the data from Firestore
//! into the SQLite file (`src/bin/import_firestore.rs`, see STORAGE.md), the checks every
//! imported document passes, and the comparison of `import_firestore --check`.
use crate::bootstrap::DEV_MARKER_PATH;
use crate::error::{AppError, AppResult};
use crate::store::{Query, Store, Write, as_ts, is_delete, is_timestamp, transform_of};
use chrono::{DateTime, Utc};
use serde_json::{Number, Value};
use std::collections::BTreeMap;

/// Every collection the server keeps documents in. Found by reading the code (`store.get`,
/// `list`, `count`, `add`, `Write` paths) and `tools/compare/build-seed.js`; none of them has
/// sub-collections (no document path with more than two segments is written anywhere).
pub const COLLECTIONS: &[&str] = &[
    "users",
    "userMigrations",
    "system",
    "metadata",
    "definitions",
    "timetables",
    "aggregates",
    "changes",
    "runs",
    "audit",
    "lesson_notifications_sent",
];

/// Writes per commit (`Store::batch`), below Firestore's limit of 500 per batch.
pub const BATCH_WRITES: usize = 200;

/// What `copy_collections` did, per collection in the order given.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CopyReport {
    pub collections: Vec<CollectionCopy>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionCopy {
    pub collection: String,
    /// Documents read from the source.
    pub read: usize,
    /// Documents written to the target (0 in a dry run).
    pub written: usize,
}

/// Copies every document of `collections` from `from` to `to`, replacing documents that
/// already exist there. Nothing is ever written to or deleted from `from`. With `dry_run`
/// the documents are only read and counted. Every document of a collection passes
/// `check_document` (and is not the mark of the fake backend) before any of it is written.
pub async fn copy_collections(from: &dyn Store, to: &dyn Store, collections: &[String], dry_run: bool) -> AppResult<CopyReport> {
    let mut report = CopyReport::default();
    for collection in collections {
        // A query without a limit returns every document of the collection (`runQuery` of
        // Firestore streams all results; `MemoryStore` returns all). Only `from` is read.
        let docs = from.list(collection, Query::new()).await.map_err(|e| in_collection(collection, e))?;
        for doc in &docs {
            if doc.path == DEV_MARKER_PATH {
                return Err(AppError::Store(format!("{DEV_MARKER_PATH}: the source holds the mark of the fake backend's database")));
            }
            check_document(&doc.data).map_err(|reason| AppError::Store(format!("{}: {reason}", doc.path)))?;
        }
        let read = docs.len();
        let mut written = 0;
        if !dry_run {
            // Documents are moved, not cloned: `data` goes into the write unchanged.
            let mut docs = docs.into_iter();
            loop {
                let batch: Vec<Write> = docs
                    .by_ref()
                    .take(BATCH_WRITES)
                    .map(|doc| Write::Set { path: doc.path, data: doc.data, merge: false })
                    .collect();
                if batch.is_empty() {
                    break;
                }
                let count = batch.len();
                to.batch(batch).await.map_err(|e| in_collection(collection, e))?;
                written += count;
            }
            let in_target = to.count(collection, Query::new()).await.map_err(|e| in_collection(collection, e))?;
            if in_target < read {
                return Err(AppError::Store(format!(
                    "{collection}: the target holds {in_target} documents after the copy, {read} were read"
                )));
            }
        }
        report.collections.push(CollectionCopy { collection: collection.clone(), read, written });
    }
    Ok(report)
}

/// Names the collection in an error of the copy (it becomes a store error).
fn in_collection(collection: &str, error: AppError) -> AppError {
    AppError::Store(format!("{collection}: {error}"))
}

// ---------------------------------------------------------------- what may be imported

/// Checks that `data` is stored exactly as it is: the stores read a single-key object such as
/// `{"$delete": true}` or `{"$increment": 1}` in a field (not in an array) as a write operation
/// (`store::stage_writes`), and `{"$timestamp": "<text>"}` anywhere as a timestamp, so such an
/// object must be a write operation nobody meant, or a timestamp that parses. The error names
/// the field (`a.b[2].c`) and the reason, never a value.
pub fn check_document(data: &Value) -> Result<(), String> {
    let Some(fields) = data.as_object() else {
        return Err("the document is not a JSON object".into());
    };
    if is_timestamp(data) {
        return Err("the document itself has the form of a timestamp".into());
    }
    for (key, value) in fields {
        check_value(value, key, true)?;
    }
    Ok(())
}

/// `in_field`: the value is a field of a map (where the stores apply write operations), not
/// an element of an array (stored as it is).
fn check_value(value: &Value, at: &str, in_field: bool) -> Result<(), String> {
    if in_field && (transform_of(value).is_some() || is_delete(value)) {
        let key = value.as_object().and_then(|m| m.keys().next()).map_or("", String::as_str);
        return Err(format!("field {at}: an object with the single key {key} would be read as a write operation"));
    }
    if is_timestamp(value) {
        return match as_ts(value) {
            Some(_) => Ok(()),
            None => Err(format!("field {at}: a $timestamp that is not an RFC 3339 time")),
        };
    }
    match value {
        Value::Object(map) => map.iter().try_for_each(|(key, child)| check_value(child, &format!("{at}.{key}"), in_field)),
        Value::Array(items) => {
            items.iter().enumerate().try_for_each(|(i, child)| check_value(child, &format!("{at}[{i}]"), false))
        }
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------- import_firestore --check

/// The comparison of one collection: paths only in the source (Firestore), only in the
/// target (the database), different (with the field paths that differ), and how many are equal.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CollectionCheck {
    pub collection: String,
    pub only_in_source: Vec<String>,
    pub only_in_target: Vec<String>,
    pub different: Vec<(String, Vec<String>)>,
    pub equal: usize,
}

impl CollectionCheck {
    pub fn is_equal(&self) -> bool {
        self.only_in_source.is_empty() && self.only_in_target.is_empty() && self.different.is_empty()
    }
}

/// Compares every document of `collections` in both stores, which are only read. Documents
/// are equal by meaning, see `diff_fields`.
pub async fn check_collections(source: &dyn Store, target: &dyn Store, collections: &[String]) -> AppResult<Vec<CollectionCheck>> {
    let mut checks = Vec::new();
    for collection in collections {
        let source_docs = source.list(collection, Query::new()).await.map_err(|e| in_collection(collection, e))?;
        let target_docs = target.list(collection, Query::new()).await.map_err(|e| in_collection(collection, e))?;
        let mut target_docs: BTreeMap<String, Value> = target_docs.into_iter().map(|d| (d.path, d.data)).collect();
        let mut check = CollectionCheck { collection: collection.clone(), ..CollectionCheck::default() };
        for doc in source_docs {
            match target_docs.remove(&doc.path) {
                None => check.only_in_source.push(doc.path),
                Some(stored) => {
                    let fields = diff_fields(&doc.data, &stored);
                    if fields.is_empty() {
                        check.equal += 1;
                    } else {
                        check.different.push((doc.path, fields));
                    }
                }
            }
        }
        check.only_in_target = target_docs.into_keys().collect();
        check.only_in_source.sort();
        check.different.sort();
        checks.push(check);
    }
    Ok(checks)
}

/// The field paths (`a.b[2].c`; `(document)` for the whole) where two documents differ, empty
/// when they are equal by meaning: numbers by value (the integer 2 equals the double 2.0, as
/// the Admin SDK cannot tell them apart), timestamps by their instant rounded to the
/// millisecond (what `toDate()` of the export keeps), maps by keys whatever their order,
/// arrays element by element in order, everything else exactly.
pub fn diff_fields(a: &Value, b: &Value) -> Vec<String> {
    let mut out = Vec::new();
    diff_at(a, b, "", &mut out);
    out
}

fn diff_at(a: &Value, b: &Value, at: &str, out: &mut Vec<String>) {
    let name = || if at.is_empty() { "(document)".to_string() } else { at.to_string() };
    let child = |key: &str| if at.is_empty() { key.to_string() } else { format!("{at}.{key}") };
    match (millis_of(a), millis_of(b)) {
        (Some(x), Some(y)) => {
            if x != y {
                out.push(name());
            }
            return;
        }
        (Some(_), None) | (None, Some(_)) => {
            out.push(name());
            return;
        }
        (None, None) => {}
    }
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if !numbers_equal(x, y) {
                out.push(name());
            }
        }
        (Value::Object(x), Value::Object(y)) => {
            let keys: std::collections::BTreeSet<&String> = x.keys().chain(y.keys()).collect();
            for key in keys {
                match (x.get(key), y.get(key)) {
                    (Some(p), Some(q)) => diff_at(p, q, &child(key), out),
                    _ => out.push(child(key)),
                }
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (p, q)) in x.iter().zip(y).enumerate() {
                diff_at(p, q, &format!("{at}[{i}]"), out);
            }
        }
        _ => {
            if a != b {
                out.push(name());
            }
        }
    }
}

/// The instant of a timestamp (`{"$timestamp": "<RFC 3339>"}`) in milliseconds, rounded to
/// the nearest one like `Timestamp.toDate()` of the Admin SDK (`Math.round(nanos / 1e6)`).
fn millis_of(value: &Value) -> Option<i64> {
    if !is_timestamp(value) {
        return None;
    }
    let at: DateTime<Utc> = as_ts(value)?;
    Some(at.timestamp() * 1000 + (i64::from(at.timestamp_subsec_nanos()) + 500_000) / 1_000_000)
}

/// Equal by value whatever the representation: integers exactly, an integer and a double
/// only when the double is that integer exactly, doubles by value (0.0 equals -0.0).
fn numbers_equal(x: &Number, y: &Number) -> bool {
    let exact = |n: &Number| n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from));
    let same = |i: i128, f: Option<f64>| f.is_some_and(|f| f.fract() == 0.0 && f as i128 == i);
    match (exact(x), exact(y)) {
        (Some(i), Some(j)) => i == j,
        (Some(i), None) => same(i, y.as_f64()),
        (None, Some(j)) => same(j, x.as_f64()),
        (None, None) => x.as_f64() == y.as_f64(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{MemoryStore, Precondition};
    use async_trait::async_trait;
    use serde_json::{Value, json};

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Every document of the store, as `(path, data)`, sorted.
    fn dump(store: &MemoryStore) -> Vec<(String, Value)> {
        let mut docs = store.dump();
        docs.sort_by(|a, b| a.0.cmp(&b.0));
        docs
    }

    fn sample_users() -> Value {
        json!({
            "tokens": ["fcm-1", "fcm-2"],
            "preferences": { "changes": { "substitution": true }, "empty": {} },
            "watchedTimetables": [{ "type": "Class", "id": "4A", "schedule": "Actual" }],
            "createdAt": { "$timestamp": "2025-09-01T07:00:00.000Z" },
            "notificationsEnabled": null,
            "score": 1.5,
            "count": 42,
            "nested": [[1, 2], { "deep": [null, "x"] }]
        })
    }

    async fn seeded_source() -> MemoryStore {
        let source = MemoryStore::new();
        source.set("users/anon-1", sample_users()).await.unwrap();
        source.set("users/anon-2", json!({ "tokens": [] })).await.unwrap();
        source.set("system/health", json!({ "isHealthy": true, "at": { "$timestamp": "2026-12-01T10:00:00.123Z" } })).await.unwrap();
        source.set("timetables/Class_4A_Actual", json!({ "data": [{ "hour": 1, "subject": "M" }] })).await.unwrap();
        source
    }

    /// A store that is only read: any write is a test failure.
    struct ReadOnly(MemoryStore);

    #[async_trait]
    impl Store for ReadOnly {
        async fn get_doc(&self, path: &str) -> AppResult<Option<crate::store::Doc>> {
            self.0.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<crate::store::Doc>> {
            self.0.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.0.count(collection, query).await
        }
        async fn commit(&self, _: Vec<Write>, _: Vec<Precondition>) -> AppResult<bool> {
            panic!("the source was written")
        }
        async fn add(&self, _: &str, _: Value) -> AppResult<String> {
            panic!("the source was written")
        }
    }

    /// A target whose `count` answers less than what it holds (a store that lost documents).
    struct Forgetful(MemoryStore, usize);

    #[async_trait]
    impl Store for Forgetful {
        async fn get_doc(&self, path: &str) -> AppResult<Option<crate::store::Doc>> {
            self.0.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<crate::store::Doc>> {
            self.0.list(collection, query).await
        }
        async fn count(&self, _: &str, _: Query) -> AppResult<usize> {
            Ok(self.1)
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
            self.0.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.0.add(collection, data).await
        }
    }

    #[tokio::test]
    async fn every_document_arrives_unchanged() {
        let source = seeded_source().await;
        let target = MemoryStore::new();
        let report = copy_collections(&source, &target, &names(&["users", "system", "timetables"]), false).await.unwrap();
        assert_eq!(
            report.collections,
            vec![
                CollectionCopy { collection: "users".into(), read: 2, written: 2 },
                CollectionCopy { collection: "system".into(), read: 1, written: 1 },
                CollectionCopy { collection: "timetables".into(), read: 1, written: 1 },
            ]
        );
        assert_eq!(dump(&target), dump(&source));
        let user = target.get("users/anon-1").await.unwrap().unwrap();
        assert_eq!(user, sample_users());
        assert_eq!(user["createdAt"], json!({ "$timestamp": "2025-09-01T07:00:00.000Z" }));
    }

    #[tokio::test]
    async fn existing_target_documents_are_replaced_not_merged_and_extra_ones_stay() {
        let source = seeded_source().await;
        let target = MemoryStore::new();
        target.set("users/anon-1", json!({ "tokens": ["old"], "onlyInTarget": 1 })).await.unwrap();
        target.set("users/anon-9", json!({ "tokens": ["extra"] })).await.unwrap();
        copy_collections(&source, &target, &names(&["users"]), false).await.unwrap();
        assert_eq!(target.get("users/anon-1").await.unwrap().unwrap(), sample_users());
        assert_eq!(target.get("users/anon-9").await.unwrap().unwrap(), json!({ "tokens": ["extra"] }));
        assert_eq!(target.count("users", Query::new()).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn more_than_two_batches_are_all_written() {
        let source = MemoryStore::new();
        for i in 0..450 {
            source.set(&format!("runs/run-{i:03}"), json!({ "n": i, "at": { "$timestamp": "2026-12-01T10:00:00.000Z" } })).await.unwrap();
        }
        let target = MemoryStore::new();
        let report = copy_collections(&source, &target, &names(&["runs"]), false).await.unwrap();
        assert_eq!(report.collections, vec![CollectionCopy { collection: "runs".into(), read: 450, written: 450 }]);
        assert_eq!(target.count("runs", Query::new()).await.unwrap(), 450);
        assert_eq!(dump(&target), dump(&source));
    }

    #[tokio::test]
    async fn dry_run_reads_and_counts_but_writes_nothing() {
        let source = seeded_source().await;
        let target = MemoryStore::new();
        let report = copy_collections(&source, &target, &names(&["users", "system"]), true).await.unwrap();
        assert_eq!(
            report.collections,
            vec![
                CollectionCopy { collection: "users".into(), read: 2, written: 0 },
                CollectionCopy { collection: "system".into(), read: 1, written: 0 },
            ]
        );
        assert!(target.dump().is_empty());
    }

    #[tokio::test]
    async fn empty_and_unknown_collections_are_not_errors() {
        let source = seeded_source().await;
        let target = MemoryStore::new();
        let report = copy_collections(&source, &target, &names(&["runs", "no_such_collection"]), false).await.unwrap();
        assert_eq!(
            report.collections,
            vec![
                CollectionCopy { collection: "runs".into(), read: 0, written: 0 },
                CollectionCopy { collection: "no_such_collection".into(), read: 0, written: 0 },
            ]
        );
        assert!(target.dump().is_empty());
        let none = copy_collections(&source, &target, &[], false).await.unwrap();
        assert!(none.collections.is_empty());
    }

    #[tokio::test]
    async fn the_source_is_never_written() {
        let source = ReadOnly(MemoryStore::new());
        source.0.set("users/anon-1", sample_users()).await.unwrap();
        let before = dump(&source.0);
        let target = MemoryStore::new();
        let all: Vec<String> = COLLECTIONS.iter().map(|s| s.to_string()).collect();
        copy_collections(&source, &target, &all, false).await.unwrap();
        copy_collections(&source, &target, &names(&["users"]), true).await.unwrap();
        assert_eq!(dump(&source.0), before);
    }

    #[tokio::test]
    async fn a_target_that_loses_documents_is_an_error_naming_the_collection() {
        let source = seeded_source().await;
        let target = Forgetful(MemoryStore::new(), 1);
        let error = copy_collections(&source, &target, &names(&["users"]), false).await.unwrap_err();
        let message = error.to_string();
        assert!(matches!(error, AppError::Store(_)), "{message}");
        assert!(message.contains("users") && message.contains("read"), "{message}");
    }

    #[tokio::test]
    async fn a_target_with_enough_documents_passes_the_check() {
        let source = seeded_source().await;
        let target = Forgetful(MemoryStore::new(), 2);
        copy_collections(&source, &target, &names(&["users"]), false).await.unwrap();
    }

    #[tokio::test]
    async fn the_mark_of_the_fake_backend_in_the_source_is_never_copied() {
        let source = seeded_source().await;
        source.set(DEV_MARKER_PATH, json!({ "fake": true })).await.unwrap();
        let target = MemoryStore::new();
        for dry_run in [true, false] {
            let error = copy_collections(&source, &target, &names(&["system"]), dry_run).await.unwrap_err().to_string();
            assert!(error.contains(DEV_MARKER_PATH) && error.contains("fake backend"), "{error}");
        }
        assert!(target.dump().is_empty(), "nothing of the collection was written");
    }

    /// A source that lists its documents as given (a `MemoryStore` would apply write
    /// operations in the data when it stores them).
    struct Listed(Vec<(&'static str, Value)>);

    #[async_trait]
    impl Store for Listed {
        async fn get_doc(&self, _: &str) -> AppResult<Option<crate::store::Doc>> {
            unreachable!()
        }
        async fn list(&self, collection: &str, _: Query) -> AppResult<Vec<crate::store::Doc>> {
            let docs = self.0.iter().filter(|(path, _)| path.rsplit_once('/').map(|(c, _)| c) == Some(collection));
            Ok(docs
                .map(|(path, data)| crate::store::Doc {
                    path: path.to_string(),
                    id: path.rsplit('/').next().unwrap_or_default().to_string(),
                    data: data.clone(),
                    version: "1".into(),
                })
                .collect())
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            Ok(self.list(collection, query).await?.len())
        }
        async fn commit(&self, _: Vec<Write>, _: Vec<Precondition>) -> AppResult<bool> {
            panic!("the source was written")
        }
        async fn add(&self, _: &str, _: Value) -> AppResult<String> {
            panic!("the source was written")
        }
    }

    #[tokio::test]
    async fn a_document_the_store_would_change_stops_its_collection_before_anything_of_it_is_written() {
        let source = Listed(vec![
            ("system/health", json!({ "ok": true })),
            ("users/anon-1", json!({ "tokens": ["a"] })),
            ("users/anon-3", json!({ "tokens": ["secret-token"], "prefs": { "x": { "$delete": true } } })),
        ]);
        let target = MemoryStore::new();
        let error = copy_collections(&source, &target, &names(&["system", "users"]), false).await.unwrap_err().to_string();
        assert!(error.contains("users/anon-3") && error.contains("prefs.x") && error.contains("$delete"), "{error}");
        assert!(!error.contains("secret-token"), "{error}");
        assert_eq!(target.count("system", Query::new()).await.unwrap(), 1, "the collection before it was copied");
        assert_eq!(target.count("users", Query::new()).await.unwrap(), 0, "nothing of users");
    }

    #[test]
    fn check_document_refuses_what_the_store_would_not_keep_as_it_is() {
        for (data, field) in [
            (json!({ "a": { "$delete": true } }), "field a: "),
            (json!({ "a": { "b": { "$serverTimestamp": true } } }), "field a.b: "),
            (json!({ "n": { "$increment": 1 } }), "field n: "),
            (json!({ "t": { "$arrayUnion": ["secret"] } }), "field t: "),
            (json!({ "t": { "$arrayRemove": [] } }), "field t: "),
            (json!({ "at": { "$timestamp": "secret-not-a-time" } }), "field at: "),
            (json!({ "list": [1, { "at": { "$timestamp": "2026-13-45" } }] }), "field list[1].at: "),
            (json!({ "$timestamp": "2026-01-01T00:00:00Z" }), "the document itself"),
            (json!([1, 2]), "not a JSON object"),
        ] {
            let error = check_document(&data).unwrap_err();
            assert!(error.starts_with(field) || error.contains(field), "{data}: {error}");
            assert!(!error.contains("secret") && !error.contains("2026-13"), "{error}");
        }
    }

    #[test]
    fn check_document_accepts_plain_data_and_valid_timestamps() {
        for data in [
            json!({}),
            sample_users(),
            json!({ "at": { "$timestamp": "2026-12-17T10:00:00.123456789Z" }, "deep": [[{ "$timestamp": "1970-01-01T00:00:00Z" }]] }),
            // only single-key objects are special, and in arrays the stores apply no write operations
            json!({ "m": { "$delete": true, "other": 1 }, "n": { "$timestamp": 5 }, "list": [{ "$delete": true }, { "$increment": 1 }] }),
            json!({ "n": { "$increment": "not a number" }, "t": { "$arrayUnion": "not an array" }, "$delete": true }),
        ] {
            assert_eq!(check_document(&data), Ok(()), "{data}");
        }
    }

    fn diff(a: Value, b: Value) -> Vec<String> {
        let forward = diff_fields(&a, &b);
        assert_eq!(forward, diff_fields(&b, &a), "symmetric");
        forward
    }

    #[test]
    fn numbers_are_equal_by_value() {
        assert!(diff(json!({ "n": 2 }), json!({ "n": 2.0 })).is_empty());
        assert!(diff(json!({ "n": 0 }), json!({ "n": -0.0 })).is_empty());
        assert!(diff(json!({ "n": 1.5 }), json!({ "n": 1.5 })).is_empty());
        assert!(diff(json!({ "n": u64::MAX }), json!({ "n": u64::MAX })).is_empty());
        assert_eq!(diff(json!({ "n": 2 }), json!({ "n": 2.5 })), vec!["n"]);
        assert_eq!(diff(json!({ "n": 2 }), json!({ "n": 3 })), vec!["n"]);
        // an int64 the SDK rounds through a JS number is a difference
        assert_eq!(diff(json!({ "n": 9_007_199_254_740_993_i64 }), json!({ "n": 9_007_199_254_740_992.0 })), vec!["n"]);
        assert_eq!(diff(json!({ "n": 9_007_199_254_740_993_i64 }), json!({ "n": 9_007_199_254_740_992_i64 })), vec!["n"]);
        assert_eq!(diff(json!({ "n": 1 }), json!({ "n": 1e300 })), vec!["n"]);
        assert_eq!(diff(json!({ "n": 1 }), json!({ "n": "1" })), vec!["n"]);
        assert_eq!(diff(json!({ "n": 0 }), json!({ "n": null })), vec!["n"]);
    }

    #[test]
    fn timestamps_are_equal_by_their_instant_rounded_to_the_millisecond() {
        let t = |s: &str| json!({ "at": { "$timestamp": s } });
        assert!(diff(t("2026-12-17T10:00:00Z"), t("2026-12-17T10:00:00.000Z")).is_empty());
        assert!(diff(t("2026-12-17T11:00:00+01:00"), t("2026-12-17T10:00:00.000Z")).is_empty());
        assert!(diff(t("2026-12-17T10:00:00.123456789Z"), t("2026-12-17T10:00:00.123Z")).is_empty());
        // Math.round of toDate(): half a millisecond and more goes up, into the next second too
        assert!(diff(t("2026-12-17T10:00:00.1235Z"), t("2026-12-17T10:00:00.124Z")).is_empty());
        assert!(diff(t("2026-12-17T10:00:00.9996Z"), t("2026-12-17T10:00:01.000Z")).is_empty());
        assert_eq!(diff(t("2026-12-17T10:00:00.1234Z"), t("2026-12-17T10:00:00.124Z")), vec!["at"]);
        assert_eq!(diff(t("2026-12-17T10:00:00.123Z"), t("2026-12-17T10:00:00.124Z")), vec!["at"]);
        // a timestamp is not the same as its text, nor a map that is not one
        assert_eq!(diff(t("2026-12-17T10:00:00Z"), json!({ "at": "2026-12-17T10:00:00Z" })), vec!["at"]);
        assert_eq!(diff(t("2026-12-17T10:00:00Z"), json!({ "at": { "$timestamp": "2026-12-17T10:00:00Z", "x": 1 } })), vec!["at"]);
        // what does not parse is compared exactly
        assert!(diff(t("garbage"), t("garbage")).is_empty());
        assert_eq!(diff(t("garbage"), t("garbage2")), vec!["at.$timestamp"]);
    }

    #[test]
    fn maps_by_keys_arrays_in_order_and_the_paths_of_the_differences() {
        assert!(diff(sample_users(), sample_users()).is_empty());
        let a = json!({ "a": { "b": [1, { "c": "x" }, 3] }, "same": true, "gone": 1, "list": [1, 2] });
        let b = json!({ "same": true, "a": { "b": [1, { "c": "y" }, 3] }, "extra": 2, "list": [2, 1] });
        assert_eq!(diff(a, b), vec!["a.b[1].c", "extra", "gone", "list[0]", "list[1]"]);
        assert_eq!(diff(json!({ "l": [1, 2] }), json!({ "l": [1, 2, 3] })), vec!["l"]);
        assert_eq!(diff(json!({ "m": {} }), json!({ "m": [] })), vec!["m"]);
        assert_eq!(diff(json!({ "m": { "k": null } }), json!({ "m": {} })), vec!["m.k"]);
        assert_eq!(diff(json!({}), json!([])), vec!["(document)"]);
        assert!(diff(json!({}), json!({})).is_empty());
    }

    #[tokio::test]
    async fn check_collections_sorts_every_document_into_one_category_and_reads_only() {
        let source = ReadOnly(MemoryStore::new());
        let target = ReadOnly(MemoryStore::new());
        source.0.set("users/same", json!({ "n": 2, "at": { "$timestamp": "2026-01-01T00:00:00.000400Z" } })).await.unwrap();
        target.0.set("users/same", json!({ "n": 2.0, "at": { "$timestamp": "2026-01-01T00:00:00.000Z" } })).await.unwrap();
        source.0.set("users/changed", json!({ "tokens": ["a"], "p": { "x": 1 } })).await.unwrap();
        target.0.set("users/changed", json!({ "tokens": ["b"], "p": { "x": 1 } })).await.unwrap();
        source.0.set("users/only-firestore", json!({})).await.unwrap();
        target.0.set("users/only-database", json!({})).await.unwrap();
        target.0.set("runs/r1", json!({})).await.unwrap();
        let (before_source, before_target) = (dump(&source.0), dump(&target.0));
        let checks = check_collections(&source, &target, &names(&["users", "runs", "audit"])).await.unwrap();
        assert_eq!(
            checks,
            vec![
                CollectionCheck {
                    collection: "users".into(),
                    only_in_source: vec!["users/only-firestore".into()],
                    only_in_target: vec!["users/only-database".into()],
                    different: vec![("users/changed".into(), vec!["tokens[0]".into()])],
                    equal: 1,
                },
                CollectionCheck { collection: "runs".into(), only_in_target: vec!["runs/r1".into()], ..CollectionCheck::default() },
                CollectionCheck { collection: "audit".into(), ..CollectionCheck::default() },
            ]
        );
        assert!(!checks[0].is_equal() && !checks[1].is_equal() && checks[2].is_equal());
        assert_eq!((dump(&source.0), dump(&target.0)), (before_source, before_target));
    }

    #[test]
    fn collections_are_unique_and_have_no_sub_collections() {
        let mut seen = std::collections::HashSet::new();
        for collection in COLLECTIONS {
            assert!(seen.insert(*collection), "{collection}");
            assert!(!collection.contains('/'), "{collection}");
        }
        assert_eq!(COLLECTIONS.len(), 11);
    }
}

//! Copies documents from one store to another: the one-off move of the data from Firestore
//! into the SQLite file (`src/bin/import_firestore.rs`, see STORAGE.md).
use crate::error::{AppError, AppResult};
use crate::store::{Query, Store, Write};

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
const BATCH_WRITES: usize = 200;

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
/// the documents are only read and counted.
pub async fn copy_collections(from: &dyn Store, to: &dyn Store, collections: &[String], dry_run: bool) -> AppResult<CopyReport> {
    let mut report = CopyReport::default();
    for collection in collections {
        // A query without a limit returns every document of the collection (`runQuery` of
        // Firestore streams all results; `MemoryStore` returns all). Only `from` is read.
        let docs = from.list(collection, Query::new()).await.map_err(|e| in_collection(collection, e))?;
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

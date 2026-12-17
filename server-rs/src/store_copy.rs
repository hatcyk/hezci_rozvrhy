//! Copies documents from one store to another: the one-off move of the data from Firestore
//! into the SQLite file (`src/bin/import_firestore.rs`, see STORAGE.md).
use crate::error::{AppError, AppResult};
use crate::store::Store;

/// Every collection the server keeps documents in.
pub const COLLECTIONS: &[&str] = &[];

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
    let _ = (from, to, collections, dry_run);
    Err(AppError::Store("copy_collections is not implemented yet".into()))
}

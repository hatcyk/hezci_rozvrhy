//! Document store in a local SQLite file: the store of the server in production
//! (see STORAGE.md). It answers exactly like `MemoryStore`: both filter, order and apply
//! writes with the shared code of `store.rs` (`QueryRun`, `stage_writes`).
use crate::error::{AppError, AppResult};
use crate::store::{Doc, Precondition, Query, Store, Write};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// A store kept in one SQLite database (file or memory). Cheap to share: `Arc<SqliteStore>`.
pub struct SqliteStore {
    path: Option<PathBuf>,
}

impl SqliteStore {
    /// Opens the database file, creating it (and its tables) when it does not exist.
    /// The parent directory must exist.
    pub fn open(path: &Path) -> AppResult<Self> {
        let _ = path;
        Err(AppError::Store("SqliteStore is not implemented yet".into()))
    }

    /// A private database in memory, for tests.
    pub fn open_in_memory() -> AppResult<Self> {
        Err(AppError::Store("SqliteStore is not implemented yet".into()))
    }

    /// The file this store was opened on (`None` for a database in memory).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Time used for `server_timestamp()`; `None` = the real clock (as `MemoryStore::now`).
    pub fn set_now(&self, now: Option<DateTime<Utc>>) {
        let _ = now;
    }
}

#[async_trait]
impl Store for SqliteStore {
    async fn get_doc(&self, _path: &str) -> AppResult<Option<Doc>> {
        Err(AppError::Store("SqliteStore is not implemented yet".into()))
    }

    async fn list(&self, _collection: &str, _query: Query) -> AppResult<Vec<Doc>> {
        Err(AppError::Store("SqliteStore is not implemented yet".into()))
    }

    async fn count(&self, _collection: &str, _query: Query) -> AppResult<usize> {
        Err(AppError::Store("SqliteStore is not implemented yet".into()))
    }

    async fn commit(&self, _writes: Vec<Write>, _preconditions: Vec<Precondition>) -> AppResult<bool> {
        Err(AppError::Store("SqliteStore is not implemented yet".into()))
    }

    async fn add(&self, _collection: &str, _data: Value) -> AppResult<String> {
        Err(AppError::Store("SqliteStore is not implemented yet".into()))
    }
}

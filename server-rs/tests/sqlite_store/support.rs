//! Shared helpers: a `SqliteStore` fixture that implements `Store`, the tiny random generator.
#![allow(dead_code)]
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::store::*;
use serde_json::Value;
use std::path::PathBuf;
use tempfile::TempDir;

/// A `SqliteStore` plus the temp directory it lives in (`None` for a database in memory).
pub struct Fx {
    pub store: SqliteStore,
    pub dir: Option<TempDir>,
}

impl Fx {
    pub fn file() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("db.sqlite")).unwrap();
        Fx { store, dir: Some(dir) }
    }
    pub fn memory() -> Fx {
        Fx { store: SqliteStore::open_in_memory().unwrap(), dir: None }
    }
    pub fn set_clock(&self, at: Option<DateTime<Utc>>) {
        self.store.set_now(at);
    }
    pub fn db_path(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.path().join("db.sqlite"))
    }
    /// All documents sorted by path. A file is read raw; a database in memory can only be
    /// asked through `list`, so the collections the tests use are tried.
    pub async fn dump(&self) -> Vec<(String, Value)> {
        if let Some(path) = self.db_path() {
            let raw = rusqlite::Connection::open(path).unwrap();
            let mut stmt = raw.prepare("SELECT path, data FROM docs ORDER BY path").unwrap();
            return stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap()
                .map(|r| {
                    let (p, d) = r.unwrap();
                    (p, serde_json::from_str(&d).unwrap())
                })
                .collect();
        }
        let mut out = Vec::new();
        for c in ["a", "b", "c", "a/1/x", "users", "system"] {
            for d in self.store.list(c, Query::new()).await.unwrap() {
                out.push((d.path, d.data));
            }
        }
        out.sort_by(|x, y| x.0.cmp(&y.0));
        out
    }
}

#[async_trait]
impl Store for Fx {
    async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
        self.store.get_doc(path).await
    }
    async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
        self.store.list(collection, query).await
    }
    async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
        self.store.count(collection, query).await
    }
    // SqliteStore overrides it (one snapshot): the fixture must not fall back to the default
    async fn get_many(&self, paths: &[String]) -> AppResult<Vec<Option<Doc>>> {
        self.store.get_many(paths).await
    }
    async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
        self.store.commit(writes, preconditions).await
    }
    async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
        self.store.add(collection, data).await
    }
}

/// `Ok(true)`, `Ok(false)` or the variant of the error.
pub fn kind<T: std::fmt::Debug>(r: &AppResult<T>) -> String {
    match r {
        Ok(v) => format!("ok {v:?}"),
        Err(AppError::Conflict(_)) => "Conflict".into(),
        Err(AppError::NotFound(_)) => "NotFound".into(),
        Err(AppError::Store(_)) => "Store".into(),
        Err(AppError::BadRequest(_)) => "BadRequest".into(),
        Err(e) => format!("other: {e}"),
    }
}

/// xorshift64*.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..4 {
            r.next();
        }
        r
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 11) % n as u64) as usize
    }
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    pub fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

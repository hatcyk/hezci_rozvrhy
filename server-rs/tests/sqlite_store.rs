//! `SqliteStore` must answer exactly like `MemoryStore` (STORAGE.md, "The store").
//!
//! * `contract_file` / `contract_memory`: the whole contract suite of `memory_store.rs`
//!   (`common/contract_body.rs`) against a database file and a database in memory.
//! * `fuzz`: differential fuzz against `MemoryStore`.
//! * `durability`: files, modes, reopening, damaged files.
//! * `concurrency`: lost updates, torn reads, busy timeout.
//! * `content`: odd paths, big and deep documents, number extremes.
//! * `sql_safety`: SQL in paths and values.
#[path = "sqlite_store/support.rs"]
mod support;
#[path = "sqlite_store/fuzz.rs"]
mod fuzz;
#[path = "sqlite_store/durability.rs"]
mod durability;
#[path = "sqlite_store/concurrency.rs"]
mod concurrency;
#[path = "sqlite_store/content.rs"]
mod content;
#[path = "sqlite_store/sql_safety.rs"]
mod sql_safety;

mod contract_file {
    use crate::support::Fx as S;

    fn fresh() -> S {
        S::file()
    }
    fn set_clock(s: &S, at: chrono::DateTime<chrono::Utc>) {
        s.set_clock(Some(at));
    }
    async fn dump(s: &S) -> Vec<(String, serde_json::Value)> {
        s.dump().await
    }
    include!("common/contract_body.rs");
}

mod contract_memory {
    use crate::support::Fx as S;

    fn fresh() -> S {
        S::memory()
    }
    fn set_clock(s: &S, at: chrono::DateTime<chrono::Utc>) {
        s.set_clock(Some(at));
    }
    async fn dump(s: &S) -> Vec<(String, serde_json::Value)> {
        s.dump().await
    }
    include!("common/contract_body.rs");
}

# Porting the Node backend to Rust

`server-rs/` is a Rust port of `index.js`, `backend/`, `routes/` and `scripts/`.
The Node sources stay in the repository as the reference: behaviour, JSON shapes,
status codes, header values, log texts and Firestore document shapes must stay the same,
so the existing frontend (`public/`) works against either server.

## Layout

| Node | Rust |
| --- | --- |
| `backend/<name>.js` | `src/<name>.rs` (dashes become underscores) |
| `routes/<name>.js` | `src/routes/<name>.rs` |
| `routes/index.js` | `src/routes/mod.rs` |
| `index.js` | `src/bin/server.rs` |
| `scripts/<name>.js` | `src/bin/<name>.rs` |
| `backend/firebase-admin-init.js` | replaced by the ports below |

## Ports (never talk to the network directly)

- `store::Store` instead of `admin.firestore()`: `get`, `set`, `set_merge`, `update`, `create`,
  `delete`, `list(collection, Query)`, `count`, `add`, `batch`, `commit(writes, preconditions)`.
  Documents are `serde_json::Value`. Firestore `FieldValue`/`Timestamp` become the helpers
  `store::server_timestamp()`, `increment`, `array_union`, `array_remove`, `delete_field`, `ts`, `as_ts`.
  `runTransaction` becomes: `get_doc` (gives `version`), decide, `commit` with a `Precondition`;
  on `Ok(false)` read again and retry (at most 5 times).
- `ports::TokenVerifier` instead of `admin.auth().verifyIdToken`.
- `ports::Messaging` instead of `admin.messaging().send`.
- `ports::HttpFetch` instead of axios (Bakaláři, GitHub API).
- `ports::Clock` instead of `new Date()` / `Date.now()`.
- `config::Config` instead of `process.env`.
- `state::AppState` carries all of them; functions take what they need
  (`&dyn Store`, `&dyn Clock`, ...) or `&AppState`.

## Rules

- Exported JS functions keep their names in snake_case (`detectChanges` -> `detect_changes`),
  exported constants in SCREAMING_SNAKE_CASE. Keep the same split into functions.
- Data that the Node code passes around as plain objects becomes a `struct` with
  `#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]` and `#[serde(rename_all = "camelCase")]`
  when its shape is fixed, otherwise `serde_json::Value`. JSON field names never change.
- Errors: `error::AppError` / `AppResult`. No `unwrap`/`expect`/`panic!` on data from outside
  (HTTP, Firestore, environment). No `unsafe`.
- Time zone: `chrono_tz::Europe::Prague`.
- Route modules export `pub fn router() -> axum::Router<AppState>`.
- Logging: `tracing::{info, warn, error}` with the same message text as the `console.*` call.
- Comments and identifiers in English; user-facing Czech texts copied exactly.
- Tests never use the network (only 127.0.0.1 mock servers), never read `.env` or any
  service-account file, and never touch production.
- Do not edit `Cargo.toml`, `src/lib.rs`, `src/routes/mod.rs` or files of other modules.
  If a dependency or a function of another module is missing, say so in your report.

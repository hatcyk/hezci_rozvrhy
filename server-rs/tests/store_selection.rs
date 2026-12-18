//! Which store the process opens (STORAGE.md, "Configuration"): `bootstrap::store_kind`, the fake
//! backend's database and its mark `system/devBackend`, what the real server does with a
//! marked database, and whether the mark can be reached through the HTTP API.
mod api_common;
#[path = "common/mod.rs"]
mod common;
mod sqlite_common;

use api_common::{Req, World, config};
use lepsi_rozvrh_server::bootstrap::{
    DATABASE_PATH_VAR, DEFAULT_DATABASE_PATH, DEV_BACKEND_VAR, DEV_DATABASE_PATH_VAR, DEV_MARKER_PATH, DEV_SEED_VAR,
    STORE_VAR, StoreKind, development_state, open_sqlite, refuse_dev_database, state_from_env, store_kind,
};
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::store::Store;
use serde_json::json;
use std::path::PathBuf;

fn cfg(pairs: &[(&str, &str)]) -> Config {
    config(pairs)
}

fn is_config_error<T>(result: &Result<T, AppError>) -> bool {
    matches!(result, Err(AppError::Config(_)))
}

/// `Err` text of a result whose Ok side has no Debug.
fn error_text<T>(result: Result<T, AppError>) -> String {
    match result {
        Err(e) => e.to_string(),
        Ok(_) => panic!("expected an error"),
    }
}

fn service_account() -> String {
    json!({ "type": "service_account", "project_id": "demo-project", "client_email": "x@demo-project.iam.gserviceaccount.com", "private_key": common::KEY_PEM })
        .to_string()
}

// ------------------------------------------------------------------------------------------
// store_kind: the whole table
// ------------------------------------------------------------------------------------------

/// An environment and the store it asks for (`Err`: a configuration error).
type StoreCase<'a> = (Vec<(&'a str, &'a str)>, Result<StoreKind, ()>);

#[test]
fn store_kind_follows_the_table_of_storage_md() {
    let default = StoreKind::Sqlite(PathBuf::from(DEFAULT_DATABASE_PATH));
    let sqlite = |p: &str| StoreKind::Sqlite(PathBuf::from(p));
    let fake = (DEV_BACKEND_VAR, "1");
    let table: Vec<StoreCase> = vec![
        // the real server
        (vec![], Ok(default.clone())),
        (vec![(STORE_VAR, "")], Ok(default.clone())),
        (vec![(STORE_VAR, "sqlite")], Ok(default.clone())),
        (vec![(STORE_VAR, "firestore")], Ok(StoreKind::Firestore)),
        (vec![(STORE_VAR, "sqlite"), (DATABASE_PATH_VAR, "/data/a.db")], Ok(sqlite("/data/a.db"))),
        (vec![(DATABASE_PATH_VAR, "/data/a.db")], Ok(sqlite("/data/a.db"))),
        (vec![(DATABASE_PATH_VAR, "")], Ok(default.clone())),
        (vec![(STORE_VAR, ""), (DATABASE_PATH_VAR, "rel/x.db")], Ok(sqlite("rel/x.db"))),
        (vec![(STORE_VAR, "firestore"), (DATABASE_PATH_VAR, "/data/a.db")], Ok(StoreKind::Firestore)),
        (vec![(STORE_VAR, "garbage")], Err(())),
        (vec![(STORE_VAR, "Firestore")], Err(())),
        (vec![(STORE_VAR, "SQLite")], Err(())),
        (vec![(STORE_VAR, " sqlite")], Err(())),
        (vec![(STORE_VAR, "sqlite\n")], Err(())),
        (vec![(STORE_VAR, "memory")], Err(())),
        (vec![(STORE_VAR, "garbage"), (DATABASE_PATH_VAR, "/data/a.db")], Err(())),
        // the fake backend: STORE and DATABASE_PATH are not read, only DEV_DATABASE_PATH
        (vec![fake], Ok(StoreKind::Memory)),
        (vec![fake, (DEV_DATABASE_PATH_VAR, "")], Ok(StoreKind::Memory)),
        (vec![fake, (DEV_DATABASE_PATH_VAR, "/tmp/dev.db")], Ok(sqlite("/tmp/dev.db"))),
        (vec![fake, (DATABASE_PATH_VAR, "/data/real.db")], Ok(StoreKind::Memory)),
        (vec![fake, (DATABASE_PATH_VAR, "/data/real.db"), (DEV_DATABASE_PATH_VAR, "/tmp/dev.db")], Ok(sqlite("/tmp/dev.db"))),
        (vec![fake, (STORE_VAR, "firestore")], Ok(StoreKind::Memory)),
        (vec![fake, (STORE_VAR, "garbage")], Ok(StoreKind::Memory)),
        (vec![fake, (STORE_VAR, "sqlite"), (DATABASE_PATH_VAR, "/data/real.db")], Ok(StoreKind::Memory)),
        // the real server never reads the fake backend's variable; only the exact flag is a fake backend
        (vec![(DEV_DATABASE_PATH_VAR, "/tmp/dev.db")], Ok(default.clone())),
        (vec![(DEV_BACKEND_VAR, "true")], Ok(default.clone())),
        (vec![(DEV_BACKEND_VAR, "0"), (DEV_DATABASE_PATH_VAR, "/tmp/dev.db")], Ok(default.clone())),
        (vec![(DEV_BACKEND_VAR, " 1")], Ok(default.clone())),
    ];
    for (pairs, expected) in table {
        let got = store_kind(&cfg(&pairs));
        match expected {
            Ok(kind) => assert_eq!(got.unwrap_or_else(|e| panic!("{pairs:?}: {e}")), kind, "{pairs:?}"),
            Err(()) => {
                let e = got.expect_err(&format!("{pairs:?} must be refused"));
                assert!(matches!(e, AppError::Config(_)) && e.to_string().contains("STORE must be sqlite or firestore"), "{pairs:?}: {e}");
            }
        }
    }
}

// ------------------------------------------------------------------------------------------
// development_state with DEV_DATABASE_PATH
// ------------------------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn the_dev_database_is_created_private_marked_and_seeded_once() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("one").join("two");
    let db = nested.join("dev.db");
    let seed = dir.path().join("seed.json");
    std::fs::write(&seed, r#"{"users/u1":{"n":1},"definitions/current":{"classes":[]}}"#).unwrap();
    let env = [(DEV_BACKEND_VAR, "1"), (DEV_DATABASE_PATH_VAR, db.to_str().unwrap()), (DEV_SEED_VAR, seed.to_str().unwrap())];

    let state = development_state(cfg(&env)).await.unwrap();
    assert_eq!(sqlite_common::mode_of(&nested), 0o700, "the directory");
    assert_eq!(sqlite_common::mode_of(&dir.path().join("one")), 0o700, "every directory made on the way");
    assert_eq!(sqlite_common::mode_of(&db), 0o600, "the database file");
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", db.display()));
        if side.exists() {
            assert_eq!(sqlite_common::mode_of(&side), 0o600, "{suffix} holds the same documents");
        }
    }
    assert_eq!(state.store.get(DEV_MARKER_PATH).await.unwrap(), Some(json!({ "fake": true })));
    assert_eq!(state.store.get("users/u1").await.unwrap(), Some(json!({ "n": 1 })));
    state.store.set("users/u1", json!({ "n": 2 })).await.unwrap();
    state.store.delete("definitions/current").await.unwrap();
    drop(state);

    // a second start: the data is as it was left, the seed is not loaded again
    let state = development_state(cfg(&env)).await.unwrap();
    assert_eq!(state.store.get("users/u1").await.unwrap(), Some(json!({ "n": 2 })));
    assert_eq!(state.store.get("definitions/current").await.unwrap(), None, "a deleted seed document stays deleted");
    assert_eq!(sqlite_common::mode_of(&db), 0o600);
    // and the fake sign-in works on it
    assert_eq!(state.verifier.verify_id_token("valid:anon-x").await.unwrap().uid, "anon-x");
}

#[tokio::test]
async fn a_database_with_documents_and_no_mark_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("real.db");
    let real = open_sqlite(&db).unwrap();
    real.set("users/anon-real", json!({ "tokens": ["secret-token"] })).await.unwrap();
    real.set("timetables/Class_1A_Actual", json!({ "data": [] })).await.unwrap();
    let before = sqlite_common::dump_store(real.as_ref()).await;
    drop(real);
    let seed = dir.path().join("seed.json");
    std::fs::write(&seed, r#"{"users/seeded":{"n":1}}"#).unwrap();

    let env = [(DEV_BACKEND_VAR, "1"), (DEV_DATABASE_PATH_VAR, db.to_str().unwrap()), (DEV_SEED_VAR, seed.to_str().unwrap())];
    let error = error_text(development_state(cfg(&env)).await);
    assert!(error.contains(DEV_DATABASE_PATH_VAR) && error.contains("not created by the fake backend"), "{error}");
    assert!(!error.contains("secret-token"), "{error}");

    let real = open_sqlite(&db).unwrap();
    assert_eq!(sqlite_common::dump_store(real.as_ref()).await, before, "no mark, no seed, nothing else written");
    assert_eq!(real.get(DEV_MARKER_PATH).await.unwrap(), None);
}

#[tokio::test]
async fn an_empty_existing_database_is_taken_over_and_marked() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("empty.db");
    drop(open_sqlite(&db).unwrap()); // exists, has the tables, holds nothing
    let env = [(DEV_BACKEND_VAR, "1"), (DEV_DATABASE_PATH_VAR, db.to_str().unwrap())];
    let state = development_state(cfg(&env)).await.unwrap();
    assert_eq!(state.store.get(DEV_MARKER_PATH).await.unwrap(), Some(json!({ "fake": true })));
    drop(state);
    // and the real server now refuses it
    let real = open_sqlite(&db).unwrap();
    assert!(refuse_dev_database(real.as_ref()).await.is_err());
}

#[tokio::test]
async fn a_database_that_holds_any_document_is_not_empty_for_the_fake_backend() {
    // "Empty" means no document at all, also in a collection the server does not write: a file
    // somebody put anything into is not taken over (marked) by the fake backend.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("odd.db");
    let odd = open_sqlite(&db).unwrap();
    odd.set("notes/n1", json!({ "text": "mine" })).await.unwrap();
    drop(odd);
    let env = [(DEV_BACKEND_VAR, "1"), (DEV_DATABASE_PATH_VAR, db.to_str().unwrap())];
    assert!(is_config_error(&development_state(cfg(&env)).await.map(|_| ())));
    let odd = open_sqlite(&db).unwrap();
    assert_eq!(odd.get("notes/n1").await.unwrap(), Some(json!({ "text": "mine" })), "nothing is changed");
    assert_eq!(odd.get(DEV_MARKER_PATH).await.unwrap(), None, "and it is not marked");
}

#[tokio::test]
async fn a_failed_seed_does_not_leave_a_database_that_is_never_seeded() {
    // First start with a broken seed: the start fails. The next start with a fixed seed must
    // load it (the database held nothing but the mark and "seeds once" means "into a database
    // that was never seeded").
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dev.db");
    let seed = dir.path().join("seed.json");
    std::fs::write(&seed, "not json").unwrap();
    let env = [(DEV_BACKEND_VAR, "1"), (DEV_DATABASE_PATH_VAR, db.to_str().unwrap()), (DEV_SEED_VAR, seed.to_str().unwrap())];
    assert!(is_config_error(&development_state(cfg(&env)).await.map(|_| ())));
    std::fs::write(&seed, r#"{"users/u1":{"n":1}}"#).unwrap();
    let state = development_state(cfg(&env)).await.unwrap();
    assert_eq!(state.store.get("users/u1").await.unwrap(), Some(json!({ "n": 1 })), "the fixed seed is loaded");
}

#[tokio::test]
async fn database_path_alone_never_makes_the_fake_backend_use_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.db");
    let state = development_state(cfg(&[(DEV_BACKEND_VAR, "1"), (DATABASE_PATH_VAR, real.to_str().unwrap()), (STORE_VAR, "sqlite")]))
        .await
        .unwrap();
    assert!(!real.exists(), "the fake backend did not open (or create) DATABASE_PATH");
    state.store.set("users/x", json!({})).await.unwrap();
    assert!(!real.exists());
    // and an existing real database is not touched, whatever the variables say
    let open = open_sqlite(&real).unwrap();
    open.set("users/anon-1", json!({ "tokens": ["t"] })).await.unwrap();
    drop(open);
    let _ = development_state(cfg(&[(DEV_BACKEND_VAR, "1"), (DATABASE_PATH_VAR, real.to_str().unwrap())])).await.unwrap();
    let open = open_sqlite(&real).unwrap();
    assert_eq!(open.get(DEV_MARKER_PATH).await.unwrap(), None);
    assert_eq!(open.get("users/x").await.unwrap(), None);
}

#[tokio::test]
async fn the_fake_backend_is_refused_in_production_even_with_a_dev_database() {
    let dir = tempfile::tempdir().unwrap();
    for production in [("NODE_ENV", "production"), ("VERCEL", "1")] {
        let db = dir.path().join(format!("{}.db", production.0));
        let env = [(DEV_BACKEND_VAR, "1"), (DEV_DATABASE_PATH_VAR, db.to_str().unwrap()), production];
        let result = development_state(cfg(&env)).await;
        assert!(is_config_error(&result.map(|_| ())), "{production:?}");
        assert!(!db.exists(), "{production:?}: the refusal came before any file was created");
        // the same through the entry point of the server
        let result = state_from_env(cfg(&env)).await;
        assert!(is_config_error(&result.map(|_| ())), "{production:?} via state_from_env");
        assert!(!db.exists(), "{production:?}: via state_from_env");
    }
}

#[tokio::test]
async fn refuse_dev_database_looks_only_at_the_mark() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_sqlite(&dir.path().join("a.db")).unwrap();
    assert!(refuse_dev_database(store.as_ref()).await.is_ok(), "an empty database");
    store.set("users/anon-1", json!({})).await.unwrap();
    assert!(refuse_dev_database(store.as_ref()).await.is_ok(), "a real one");
    store.set(DEV_MARKER_PATH, json!({ "fake": true })).await.unwrap();
    let error = error_text(refuse_dev_database(store.as_ref()).await);
    assert!(error.contains(DATABASE_PATH_VAR) && error.contains("fake backend"), "{error}");
    // whatever the mark holds: it is the document that counts
    store.set(DEV_MARKER_PATH, json!({})).await.unwrap();
    assert!(refuse_dev_database(store.as_ref()).await.is_err());
}

// ------------------------------------------------------------------------------------------
// state_from_env
// ------------------------------------------------------------------------------------------

#[tokio::test]
async fn state_from_env_with_a_garbage_store_is_a_config_error_and_opens_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("x.db");
    let account = service_account();
    for value in ["garbage", "Firestore", "SQLITE", " sqlite"] {
        let env = [(STORE_VAR, value), (DATABASE_PATH_VAR, db.to_str().unwrap()), ("FIREBASE_SERVICE_ACCOUNT", account.as_str())];
        let error = error_text(state_from_env(cfg(&env)).await);
        assert!(error.contains("STORE must be sqlite or firestore"), "{value:?}: {error}");
        assert!(!db.exists(), "{value:?}: the file was created");
    }
}

#[tokio::test]
async fn state_from_env_without_credentials_fails_before_creating_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("data");
    let db = sub.join("x.db");
    let error = error_text(state_from_env(cfg(&[(DATABASE_PATH_VAR, db.to_str().unwrap())])).await);
    assert!(error.to_lowercase().contains("firebase") || error.contains("credentials"), "{error}");
    assert!(!sub.exists() && !db.exists(), "no directory and no database for a server that cannot start anyway");
}

#[cfg(unix)]
#[tokio::test]
async fn state_from_env_opens_sqlite_by_default_creating_a_private_file() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("data");
    let db = sub.join("x.db");
    let account = service_account();
    for store in [None, Some("sqlite"), Some("")] {
        let mut env = vec![(DATABASE_PATH_VAR, db.to_str().unwrap()), ("FIREBASE_SERVICE_ACCOUNT", account.as_str())];
        if let Some(store) = store {
            env.push((STORE_VAR, store));
        }
        let state = state_from_env(cfg(&env)).await.unwrap_or_else(|e| panic!("{store:?}: {e}"));
        state.store.set("users/anon-1", json!({ "tokens": ["t"] })).await.unwrap();
        assert_eq!(sqlite_common::mode_of(&sub), 0o700);
        assert_eq!(sqlite_common::mode_of(&db), 0o600);
        drop(state);
    }
    // the documents were written to that file by the first start and read back by the others
    let again = open_sqlite(&db).unwrap();
    assert_eq!(again.get("users/anon-1").await.unwrap(), Some(json!({ "tokens": ["t"] })));
}

#[tokio::test]
async fn state_from_env_refuses_a_database_of_the_fake_backend_and_does_not_change_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dev.db");
    let dev = development_state(cfg(&[(DEV_BACKEND_VAR, "1"), (DEV_DATABASE_PATH_VAR, db.to_str().unwrap())])).await.unwrap();
    dev.store.set("users/anon-dev", json!({ "tokens": ["valid"] })).await.unwrap();
    drop(dev);
    let account = service_account();
    let env = [(DATABASE_PATH_VAR, db.to_str().unwrap()), ("FIREBASE_SERVICE_ACCOUNT", account.as_str())];
    let error = error_text(state_from_env(cfg(&env)).await);
    assert!(error.contains(DATABASE_PATH_VAR) && error.contains("fake backend"), "{error}");
    let after = open_sqlite(&db).unwrap();
    assert_eq!(after.get("users/anon-dev").await.unwrap(), Some(json!({ "tokens": ["valid"] })));
    assert_eq!(after.get(DEV_MARKER_PATH).await.unwrap(), Some(json!({ "fake": true })));
}

#[tokio::test]
async fn state_from_env_with_store_firestore_builds_the_remote_store_and_never_opens_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("never.db");
    let account = service_account();
    let env = [(STORE_VAR, "firestore"), (DATABASE_PATH_VAR, db.to_str().unwrap()), ("FIREBASE_SERVICE_ACCOUNT", account.as_str())];
    let state = state_from_env(cfg(&env)).await.expect("the Firestore store needs only the service account");
    assert!(!db.exists(), "STORE=firestore must not create DATABASE_PATH");
    drop(state);
    // without credentials it is the same configuration error as for SQLite
    let error = error_text(state_from_env(cfg(&[(STORE_VAR, "firestore")])).await);
    assert!(error.to_lowercase().contains("firebase"), "{error}");
}

// ------------------------------------------------------------------------------------------
// the mark is not reachable through the API
// ------------------------------------------------------------------------------------------

#[tokio::test]
async fn the_dev_mark_cannot_be_read_or_changed_through_any_http_route() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dev.db");
    let mut state = development_state(cfg(&[
        (DEV_BACKEND_VAR, "1"),
        (DEV_DATABASE_PATH_VAR, db.to_str().unwrap()),
        ("CRON_SECRET", "test-secret"),
        ("ADMIN_SECRET", "admin-test-secret-0123456789"),
        ("DEBUG", "true"),
        ("NODE_ENV", "test"),
    ]))
    .await
    .unwrap();
    // far in the future, so that the cleanup job prunes everything it may prune
    state.clock = std::sync::Arc::new(lepsi_rozvrh_server::ports::FixedClock::new(api_common::evening() + chrono::TimeDelta::days(3650)));
    let mut ts = lepsi_rozvrh_server::state::TestState::new(cfg(&[]), api_common::evening());
    ts.state = state.clone();
    let app = World::from_state(ts, None);

    let me = format!("Bearer valid:{}", api_common::uid(1));
    let mut requests: Vec<Req> = Vec::new();
    // reads that could name a document by path, with every kind of credential
    for path in [
        "/api/data/definitions",
        "/api/data/aggregates/devBackend",
        "/api/data/aggregates/..%2Fsystem%2FdevBackend",
        "/api/data/timetables/Class/x%2F..%2F..%2Fsystem%2FdevBackend/Actual",
        "/api/data/timetables/system/devBackend/Actual",
        "/api/data/last-update",
        "/api/groups/devBackend",
        "/api/groups/..%2Fsystem%2FdevBackend",
        "/api/ical/system/devBackend.ics",
        "/api/status",
        "/api/admin/health",
        "/api/admin/runs?job=devBackend",
        "/api/admin/changes",
        "/api/admin/audit",
        "/api/admin/stats",
        "/api/debug/users",
        "/api/debug/pending-changes",
        "/api/cron/cleanup",
    ] {
        requests.push(Req::get(path).auth(&me).local());
        requests.push(Req::get(path).bearer("admin-test-secret-0123456789").local());
        requests.push(Req::get(path).bearer("test-secret").local());
    }
    // writes whose path comes from the request: the user id, in every spelling
    for evil in [
        "system/devBackend",
        "../system/devBackend",
        "system%2FdevBackend",
        "anon-00000001-0000-4000-8000-000000000001/../../system/devBackend",
        "devBackend",
    ] {
        for path in [format!("/api/favorites/{evil}"), format!("/api/fcm/preferences/{evil}")] {
            requests.push(Req::get(&path).auth(&me));
        }
        requests.push(Req::post(&format!("/api/favorites/{evil}")).auth(&me).json(&json!({ "favoriteTimetables": [] })));
        for route in ["subscribe", "unsubscribe", "update-preferences", "update-global-preferences"] {
            requests.push(
                Req::post(&format!("/api/fcm/{route}"))
                    .auth(&me)
                    .json(&json!({ "userId": evil, "token": "t", "watchedTimetables": [], "notificationTypes": {} })),
            );
        }
        requests.push(Req::post("/api/auth").auth(&me).json(&json!({ "userId": evil })));
    }
    requests.push(Req::post("/api/debug/simulate-change").local().json(&json!({ "timetable": { "type": "system", "id": "devBackend", "scheduleType": "x" } })));
    requests.push(Req::new("DELETE", "/api/debug/clear-changes").local().json(&json!({})));
    requests.push(Req::new("DELETE", "/api/debug/clear-lesson-notifications?date=2026-12-17").local().json(&json!({})));
    requests.push(Req::post("/api/debug/test-lesson-reminder").local().json(&json!({ "time": "08:00", "dryRun": false })));
    requests.push(Req::post("/api/admin/prefetch/dispatch").bearer("admin-test-secret-0123456789").json(&json!({})));
    requests.push(Req::get("/api/cron/process-notifications").bearer("test-secret"));
    requests.push(Req::get("/api/cron/lesson-reminders").bearer("test-secret"));
    requests.push(Req::post("/api/fcm/process-changes").bearer("test-secret"));

    let mut bodies = String::new();
    for (n, req) in requests.into_iter().enumerate() {
        let reply = app.send(req).await;
        bodies.push_str(&reply.text());
        assert_eq!(
            state.store.get(DEV_MARKER_PATH).await.unwrap(),
            Some(json!({ "fake": true })),
            "request #{n} ({}) changed the mark of the dev database",
            reply.code()
        );
    }
    assert!(refuse_dev_database(state.store.as_ref()).await.is_err());
    assert!(!bodies.contains("devBackend\":") && !bodies.contains("\"fake\":true"), "an answer shows the mark: {bodies}");
    drop(app);
    drop(state);
    let reopened = open_sqlite(&db).unwrap();
    assert!(refuse_dev_database(reopened.as_ref()).await.is_err(), "the real server still refuses this file");
}

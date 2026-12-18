//! Builds the application state shared by the server and the job binaries:
//! the real services from the environment (what backend/firebase-admin-init.js
//! did), or in-memory stand-ins for local development and benchmarks.
use crate::config::Config;
use crate::custom_token::FirebaseCustomTokens;
use crate::error::{AppError, AppResult};
use crate::fcm_sender::FcmSender;
use crate::firestore_rest::FirestoreRest;
use crate::google_auth::{GoogleAuth, load_service_account};
use crate::http_client::ReqwestHttp;
use crate::id_token::FirebaseIdTokens;
use crate::ports::{
    AccessTokens, Clock, FakeCustomTokens, FakeHttp, FakeMessaging, HttpFetch, SystemClock, TokenVerifier,
    VerifiedToken,
};
use crate::rate_limit::{AttemptLimiter, AttemptLimiterOptions};
use crate::routes::new_users::{WINDOW_MS as NEW_USERS_WINDOW_MS, new_users_limit};
use crate::sqlite_store::SqliteStore;
use crate::state::AppState;
use crate::store::{MemoryStore, Store, Write};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::info;

/// `DEV_FAKE_BACKEND=1`: no Firebase and no network, everything in memory.
pub const DEV_BACKEND_VAR: &str = "DEV_FAKE_BACKEND";
/// With the fake backend: a JSON file `{ "collection/doc": { ...fields } }` loaded into the store.
pub const DEV_SEED_VAR: &str = "DEV_SEED_FILE";
/// Prefix of the ID tokens the fake backend accepts: `valid:<uid>` (as the Node tests do).
pub const DEV_TOKEN_PREFIX: &str = "valid:";
/// The SQLite file of the server (`STORE=sqlite`, the default); empty counts as unset.
pub const DATABASE_PATH_VAR: &str = "DATABASE_PATH";
/// `sqlite` (default) or `firestore`: which store the server keeps its documents in.
pub const STORE_VAR: &str = "STORE";
/// Relative to the working directory, when `DATABASE_PATH` is not set.
pub const DEFAULT_DATABASE_PATH: &str = "data/lepsi-rozvrh.db";
/// The SQLite file of the fake backend. A name of its own: the fake backend accepts made-up
/// tokens, so it must never open the file the real server is configured with.
pub const DEV_DATABASE_PATH_VAR: &str = "DEV_DATABASE_PATH";
/// Written into a database the fake backend created. The fake backend opens no other
/// database that holds documents, and the real server refuses one that has it.
pub const DEV_MARKER_PATH: &str = "system/devBackend";

/// The document store the environment asks for, see `store_kind`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreKind {
    Sqlite(PathBuf),
    Firestore,
    Memory,
}

/// Which store to build. With the fake backend: SQLite when `DEV_DATABASE_PATH` is set, else
/// memory (`STORE` and `DATABASE_PATH` are ignored there). Otherwise `STORE` unset, empty or
/// `sqlite` is SQLite at `DATABASE_PATH` (or the default file), `firestore` is Firestore,
/// anything else is an error. Values are compared as given: no trimming, no case folding.
pub fn store_kind(config: &Config) -> AppResult<StoreKind> {
    if is_dev_backend(config) {
        return Ok(match config.var(DEV_DATABASE_PATH_VAR).filter(|path| !path.is_empty()) {
            Some(path) => StoreKind::Sqlite(PathBuf::from(path)),
            None => StoreKind::Memory,
        });
    }
    let database_path = config.var(DATABASE_PATH_VAR).filter(|path| !path.is_empty());
    match config.var(STORE_VAR) {
        None | Some("") | Some("sqlite") => {
            Ok(StoreKind::Sqlite(PathBuf::from(database_path.unwrap_or(DEFAULT_DATABASE_PATH))))
        }
        Some("firestore") => Ok(StoreKind::Firestore),
        Some(_) => Err(AppError::Config("STORE must be sqlite or firestore".into())),
    }
}

/// Opens the SQLite store at `path`, creating its parent directory first when it is missing
/// (mode 0700 on Unix).
pub fn open_sqlite(path: &Path) -> AppResult<Arc<SqliteStore>> {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty() && !parent.exists()) {
        create_private_dir(parent).map_err(|e| {
            AppError::Store(format!("cannot create the directory {}: {}", parent.display(), e.kind()))
        })?;
    }
    let store = Arc::new(SqliteStore::open(path)?);
    info!("SQLite store: {}", path.display());
    Ok(store)
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// What every binary does first: read `.env` (as `require('dotenv').config()` did),
/// start logging, and read the configuration from the environment.
///
/// Only `.env` of the working directory, with the rules of Node's dotenv (`crate::dotenv`): the
/// file on the server is the one the Node server read. A variable of the process environment
/// wins over the file, and the file never changes the process environment: every reader goes
/// through `Config`. A file that cannot be read the way Node read it ends the process, since
/// starting on half of the settings would look like a working server.
pub fn init() -> Config {
    let env = match crate::dotenv::environment_with_file(std::path::Path::new(".env")) {
        Ok(env) => env,
        Err(reason) => {
            eprintln!("Cannot read the settings: {reason}");
            std::process::exit(1);
        }
    };
    init_logging_at(env.get("RUST_LOG").map(String::as_str));
    Config::from_map(env)
}

/// Log lines on stdout; `RUST_LOG` sets the level (default `info`). Safe to call twice.
pub fn init_logging() {
    init_logging_at(std::env::var("RUST_LOG").ok().as_deref());
}

fn init_logging_at(level: Option<&str>) {
    let filter = level
        .and_then(|level| tracing_subscriber::EnvFilter::try_new(level).ok())
        .unwrap_or_else(|| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_target(false).try_init();
}

/// `lepsi-rozvrh-server 0.1.0 (commit)`: the commit is `BUILD_COMMIT` of the build's
/// environment (the release workflow sets it), `unknown` for a local build.
pub fn version_line() -> String {
    format!("{} {} ({})", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"), option_env!("BUILD_COMMIT").unwrap_or("unknown"))
}

pub fn is_dev_backend(config: &Config) -> bool {
    config.var(DEV_BACKEND_VAR) == Some("1")
}

fn is_production(config: &Config) -> bool {
    config.node_env == "production" || config.vercel
}

/// Limit on new users per client address, see `routes::new_users`.
pub fn new_users_limiter(config: &Config) -> Arc<AttemptLimiter> {
    Arc::new(AttemptLimiter::new(AttemptLimiterOptions {
        max: new_users_limit(config),
        window_ms: NEW_USERS_WINDOW_MS,
        lock_ms: NEW_USERS_WINDOW_MS,
        ..Default::default()
    }))
}

/// The state for this environment: the fake backend when `DEV_FAKE_BACKEND=1`, else the real one.
pub async fn state_from_env(config: Config) -> AppResult<AppState> {
    if is_dev_backend(&config) {
        return development_state(config).await;
    }
    let local = matches!(store_kind(&config)?, StoreKind::Sqlite(_));
    let state = production_state(config)?;
    if local {
        refuse_dev_database(state.store.as_ref()).await?;
    }
    Ok(state)
}

/// The real server does not run on a database of the fake backend: its users and tokens are
/// made up, and whoever knows a user id there can sign in as that user with `valid:<uid>`.
pub async fn refuse_dev_database(store: &dyn Store) -> AppResult<()> {
    if store.get(DEV_MARKER_PATH).await?.is_some() {
        return Err(AppError::Config(format!(
            "{DATABASE_PATH_VAR}: this database was created by the fake backend ({DEV_BACKEND_VAR}); use another file"
        )));
    }
    Ok(())
}

/// The fake backend runs only on a database of its own: an empty one, which it marks, or one
/// it marked before. A database with documents and no mark may be the real one.
/// An empty database gets the mark and the seed in one commit: a start that fails leaves it
/// empty, so the next start seeds it.
async fn claim_dev_database(store: &SqliteStore, seed: Vec<Write>) -> AppResult<()> {
    // no document at all, in any collection: a file with anything in it is somebody's
    if store.is_empty().await? {
        let mut writes = seed;
        // last: a seed cannot replace the mark
        writes.push(Write::Set { path: DEV_MARKER_PATH.to_string(), data: json!({ "fake": true }), merge: false });
        return store.batch(writes).await;
    }
    if store.get(DEV_MARKER_PATH).await?.is_none() {
        return Err(AppError::Config(format!(
            "{DEV_DATABASE_PATH_VAR}: this database holds documents and was not created by the fake backend"
        )));
    }
    Ok(())
}

/// The store from `STORE` / `DATABASE_PATH` (SQLite by default, Firestore with `STORE=firestore`),
/// and Firebase Auth and FCM of the service account in the environment.
pub fn production_state(config: Config) -> AppResult<AppState> {
    let kind = store_kind(&config)?;
    let http: Arc<dyn HttpFetch> = Arc::new(ReqwestHttp::new()?);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let account = load_service_account(&config)?;
    let project_id = account.project_id.clone();
    let custom_tokens = Arc::new(FirebaseCustomTokens::new(account.clone(), clock.clone()));
    let tokens: Arc<dyn AccessTokens> = Arc::new(GoogleAuth::new(account, http.clone(), clock.clone()));
    let store: Arc<dyn Store> = match kind {
        StoreKind::Sqlite(path) => open_sqlite(&path)?,
        StoreKind::Firestore => Arc::new(FirestoreRest::new(http.clone(), tokens.clone())),
        StoreKind::Memory => return Err(AppError::Config("the memory store is only for the fake backend".into())),
    };
    let new_users = new_users_limiter(&config);
    Ok(AppState {
        config: Arc::new(config),
        store,
        verifier: Arc::new(FirebaseIdTokens::new(project_id, http.clone(), clock.clone())),
        messaging: Arc::new(FcmSender::new(http.clone(), tokens)),
        http,
        clock,
        custom_tokens,
        new_users,
    })
}

/// `auth_time` of a dev token without `#<auth_time>`, as the Node test fake answers.
const DEV_AUTH_TIME: i64 = 1_762_000_000;

/// Accepts `valid:<uid>` and `valid:<uid>#<auth_time>` (seconds, the sign-in time of the
/// session) like `verifyIdToken` of the Node fake (test/helpers/fake-firestore.js), and
/// nothing else. Only ever built by `development_state`.
struct DevVerifier;

#[async_trait]
impl TokenVerifier for DevVerifier {
    async fn verify_id_token(&self, token: &str) -> AppResult<VerifiedToken> {
        let Some(rest) = token.strip_prefix(DEV_TOKEN_PREFIX) else {
            return Err(AppError::Unauthorized("invalid token".into()));
        };
        // `token.slice(6).split('#')`: the uid, then the auth time (a third part is ignored)
        let mut parts = rest.split('#');
        let uid = parts.next().unwrap_or_default();
        if uid.is_empty() {
            return Err(AppError::Unauthorized("invalid token".into()));
        }
        let auth_time = match parts.next().filter(|text| !text.is_empty()) {
            None => Some(DEV_AUTH_TIME),
            // `Number(authTime)`: NaN or a fraction never equals a stored integer time
            Some(text) => crate::js_compat::js_number(text)
                .filter(|n| n.is_finite() && n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15)
                .map(|n| n as i64),
        };
        Ok(VerifiedToken {
            uid: uid.to_string(),
            auth_time,
            sign_in_provider: Some("anonymous".into()),
            claims: json!({ "uid": uid, "sub": uid, "auth_time": auth_time }),
        })
    }
}

/// The documents of `DEV_SEED_FILE` as writes. Read before the store is touched: a broken
/// seed changes nothing.
fn read_seed(path: Option<&str>) -> AppResult<Vec<Write>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let text = std::fs::read_to_string(path)
        .map_err(|e| AppError::Config(format!("{DEV_SEED_VAR}: cannot read the file: {}", e.kind())))?;
    let docs: Value =
        serde_json::from_str(&text).map_err(|_| AppError::Config(format!("{DEV_SEED_VAR}: not valid JSON")))?;
    let Value::Object(docs) = docs else {
        return Err(AppError::Config(format!("{DEV_SEED_VAR}: not a JSON object")));
    };
    Ok(docs.into_iter().map(|(path, data)| Write::Set { path, data, merge: false }).collect())
}

/// The fake backend's store (optionally seeded from `DEV_SEED_FILE`), tokens `valid:<uid>`,
/// push messages and outgoing HTTP swallowed. Refused in production. The store is SQLite
/// (`DEV_DATABASE_PATH` set) or memory; the seed is loaded into SQLite only when it held no document.
pub async fn development_state(config: Config) -> AppResult<AppState> {
    if is_production(&config) {
        return Err(AppError::Config(format!("{DEV_BACKEND_VAR} is not allowed in production")));
    }
    let kind = store_kind(&config)?;
    let seed = read_seed(config.var(DEV_SEED_VAR).filter(|p| !p.is_empty()))?;
    let store: Arc<dyn Store> = match kind {
        StoreKind::Sqlite(path) => {
            let store = open_sqlite(&path)?;
            claim_dev_database(store.as_ref(), seed).await?;
            store
        }
        StoreKind::Memory => {
            let store = Arc::new(MemoryStore::new());
            store.batch(seed).await?;
            store
        }
        StoreKind::Firestore => return Err(AppError::Config("the fake backend has no Firestore store".into())),
    };
    let new_users = new_users_limiter(&config);
    Ok(AppState {
        config: Arc::new(config),
        store,
        verifier: Arc::new(DevVerifier),
        messaging: Arc::new(FakeMessaging::new()),
        http: Arc::new(FakeHttp::new()),
        clock: Arc::new(SystemClock),
        custom_tokens: Arc::new(FakeCustomTokens::new()),
        new_users,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(pairs: &[(&str, &str)]) -> Config {
        Config::from_map(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>())
    }

    #[tokio::test]
    async fn fake_backend_is_refused_in_production() {
        for env in [("NODE_ENV", "production"), ("VERCEL", "1")] {
            let result = development_state(config(&[(DEV_BACKEND_VAR, "1"), env])).await;
            assert!(matches!(result, Err(AppError::Config(_))), "{env:?}");
        }
    }

    #[tokio::test]
    async fn fake_backend_loads_the_seed_and_accepts_only_dev_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed.json");
        std::fs::write(&seed, r#"{"definitions/classGroups":{"4A":["1.sk","2.sk"]}}"#).unwrap();
        let state =
            development_state(config(&[(DEV_BACKEND_VAR, "1"), (DEV_SEED_VAR, seed.to_str().unwrap())])).await.unwrap();
        assert_eq!(state.store.get("definitions/classGroups").await.unwrap(), Some(json!({"4A": ["1.sk", "2.sk"]})));
        assert_eq!(state.verifier.verify_id_token("valid:anon-1").await.unwrap().uid, "anon-1");
        // the session time of the Node fake: `#<auth_time>`, else 1762000000
        let plain = state.verifier.verify_id_token("valid:anon-1").await.unwrap();
        assert_eq!(plain.auth_time, Some(1_762_000_000));
        let timed = state.verifier.verify_id_token("valid:anon-2#1790000000").await.unwrap();
        assert_eq!((timed.uid.as_str(), timed.auth_time), ("anon-2", Some(1_790_000_000)));
        let third = state.verifier.verify_id_token("valid:anon-3#5#6").await.unwrap();
        assert_eq!((third.uid.as_str(), third.auth_time), ("anon-3", Some(5)));
        assert_eq!(state.verifier.verify_id_token("valid:anon-4#").await.unwrap().auth_time, Some(1_762_000_000));
        assert_eq!(state.verifier.verify_id_token("valid:anon-5#x").await.unwrap().auth_time, None);
        for bad in ["", "valid:", "anon-1", "Valid:anon-1"] {
            assert!(state.verifier.verify_id_token(bad).await.is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_broken_seed_is_a_configuration_error_without_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed.json");
        std::fs::write(&seed, "tajne-neni-json").unwrap();
        let error = development_state(config(&[(DEV_BACKEND_VAR, "1"), (DEV_SEED_VAR, seed.to_str().unwrap())]))
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(DEV_SEED_VAR) && !error.contains("tajne"), "{error}");
    }

    #[test]
    fn only_the_exact_flag_switches_the_fake_backend_on() {
        assert!(is_dev_backend(&config(&[(DEV_BACKEND_VAR, "1")])));
        for value in ["", "0", "true", " 1"] {
            assert!(!is_dev_backend(&config(&[(DEV_BACKEND_VAR, value)])), "{value:?}");
        }
        assert!(!is_dev_backend(&config(&[])));
    }

    fn sqlite_default() -> StoreKind {
        StoreKind::Sqlite(PathBuf::from(DEFAULT_DATABASE_PATH))
    }

    #[test]
    fn store_kind_without_the_fake_backend_follows_store() {
        let cases: Vec<(Vec<(&str, &str)>, StoreKind)> = vec![
            (vec![], sqlite_default()),
            (vec![(STORE_VAR, "")], sqlite_default()),
            (vec![(STORE_VAR, "sqlite")], sqlite_default()),
            (vec![(STORE_VAR, "firestore")], StoreKind::Firestore),
            (vec![(STORE_VAR, "sqlite"), (DATABASE_PATH_VAR, "/var/lib/x.db")], StoreKind::Sqlite("/var/lib/x.db".into())),
            (vec![(DATABASE_PATH_VAR, "/var/lib/x.db")], StoreKind::Sqlite("/var/lib/x.db".into())),
            (vec![(DATABASE_PATH_VAR, "")], sqlite_default()),
            (vec![(STORE_VAR, "firestore"), (DATABASE_PATH_VAR, "/var/lib/x.db")], StoreKind::Firestore),
        ];
        for (pairs, expected) in cases {
            assert_eq!(store_kind(&config(&pairs)).unwrap(), expected, "{pairs:?}");
        }
    }

    #[test]
    fn store_kind_compares_store_as_given() {
        for value in ["Firestore", " sqlite", "sqlite ", "SQLITE", "garbage", "memory"] {
            let result = store_kind(&config(&[(STORE_VAR, value)]));
            assert!(matches!(result, Err(AppError::Config(_))), "{value:?}");
        }
        assert!(matches!(store_kind(&config(&[(STORE_VAR, " firestore")])), Err(AppError::Config(_))));
        let message = store_kind(&config(&[(STORE_VAR, "garbage")])).err().unwrap().to_string();
        assert!(message.contains("STORE must be sqlite or firestore"), "{message}");
    }

    #[test]
    fn store_kind_with_the_fake_backend_ignores_store_and_the_real_database_path() {
        let fake = [(DEV_BACKEND_VAR, "1")];
        assert_eq!(store_kind(&config(&fake)).unwrap(), StoreKind::Memory);
        assert_eq!(store_kind(&config(&[fake[0], (DEV_DATABASE_PATH_VAR, "")])).unwrap(), StoreKind::Memory);
        assert_eq!(
            store_kind(&config(&[fake[0], (DEV_DATABASE_PATH_VAR, "/tmp/dev.db")])).unwrap(),
            StoreKind::Sqlite("/tmp/dev.db".into())
        );
        // the file of the real server is never the fake backend's
        assert_eq!(store_kind(&config(&[fake[0], (DATABASE_PATH_VAR, "/var/lib/real.db")])).unwrap(), StoreKind::Memory);
        assert_eq!(
            store_kind(&config(&[fake[0], (DATABASE_PATH_VAR, "/var/lib/real.db"), (DEV_DATABASE_PATH_VAR, "/tmp/dev.db")]))
                .unwrap(),
            StoreKind::Sqlite("/tmp/dev.db".into())
        );
        assert_eq!(store_kind(&config(&[fake[0], (STORE_VAR, "firestore")])).unwrap(), StoreKind::Memory);
        assert_eq!(store_kind(&config(&[fake[0], (STORE_VAR, "garbage")])).unwrap(), StoreKind::Memory);
        // and the real server never reads the fake backend's variable
        assert_eq!(store_kind(&config(&[(DEV_DATABASE_PATH_VAR, "/tmp/dev.db")])).unwrap(), sqlite_default());
    }

    #[tokio::test]
    async fn fake_backend_marks_and_seeds_a_new_database_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sub").join("dev.db");
        let seed = dir.path().join("seed.json");
        std::fs::write(&seed, r#"{"users/u1":{"n":1}}"#).unwrap();
        let env = [(DEV_BACKEND_VAR, "1"), (DEV_DATABASE_PATH_VAR, db.to_str().unwrap()), (DEV_SEED_VAR, seed.to_str().unwrap())];

        let state = development_state(config(&env)).await.unwrap();
        assert_eq!(state.store.get("users/u1").await.unwrap(), Some(json!({ "n": 1 })));
        assert_eq!(state.store.get(DEV_MARKER_PATH).await.unwrap(), Some(json!({ "fake": true })));
        state.store.set("users/u1", json!({ "n": 2 })).await.unwrap();
        drop(state);

        // a second start keeps the data: the seed is not loaded over it
        let state = development_state(config(&env)).await.unwrap();
        assert_eq!(state.store.get("users/u1").await.unwrap(), Some(json!({ "n": 2 })));
    }

    #[tokio::test]
    async fn fake_backend_refuses_a_database_it_did_not_create() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("real.db");
        let real = open_sqlite(&db).unwrap();
        real.set("users/anon-1", json!({ "tokens": ["t"] })).await.unwrap();
        drop(real);

        let env = [(DEV_BACKEND_VAR, "1"), (DEV_DATABASE_PATH_VAR, db.to_str().unwrap())];
        let error = match development_state(config(&env)).await {
            Err(error) => error.to_string(),
            Ok(_) => panic!("the fake backend opened a database with real documents"),
        };
        assert!(error.contains(DEV_DATABASE_PATH_VAR) && error.contains("not created by the fake backend"), "{error}");
        // nothing was written to it
        let real = open_sqlite(&db).unwrap();
        assert_eq!(real.get(DEV_MARKER_PATH).await.unwrap(), None);
        assert_eq!(real.get("users/anon-1").await.unwrap(), Some(json!({ "tokens": ["t"] })));
    }

    #[tokio::test]
    async fn real_server_refuses_a_database_of_the_fake_backend() {
        let store = MemoryStore::new();
        store.set("users/anon-1", json!({})).await.unwrap();
        assert!(refuse_dev_database(&store).await.is_ok());
        store.set(DEV_MARKER_PATH, json!({ "fake": true })).await.unwrap();
        let error = refuse_dev_database(&store).await.unwrap_err().to_string();
        assert!(error.contains(DATABASE_PATH_VAR) && error.contains("fake backend"), "{error}");
    }
}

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
use crate::state::AppState;
use crate::store::{MemoryStore, Store};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;

/// `DEV_FAKE_BACKEND=1`: no Firebase and no network, everything in memory.
pub const DEV_BACKEND_VAR: &str = "DEV_FAKE_BACKEND";
/// With the fake backend: a JSON file `{ "collection/doc": { ...fields } }` loaded into the store.
pub const DEV_SEED_VAR: &str = "DEV_SEED_FILE";
/// Prefix of the ID tokens the fake backend accepts: `valid:<uid>` (as the Node tests do).
pub const DEV_TOKEN_PREFIX: &str = "valid:";

/// What every binary does first: read `.env` (as `require('dotenv').config()` did),
/// start logging, and read the configuration from the environment.
pub fn init() -> Config {
    // Only `.env` of the working directory, as Node's dotenv: `dotenvy::dotenv()` would also
    // walk up the parent directories and could pick up the file of another checkout.
    let _ = dotenvy::from_path(".env");
    init_logging();
    Config::from_env()
}

/// Log lines on stdout; `RUST_LOG` sets the level (default `info`). Safe to call twice.
pub fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_target(false).try_init();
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
    if is_dev_backend(&config) { development_state(config).await } else { production_state(config) }
}

/// Firestore, FCM and Firebase Auth of the service account in the environment.
pub fn production_state(config: Config) -> AppResult<AppState> {
    let http: Arc<dyn HttpFetch> = Arc::new(ReqwestHttp::new()?);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let account = load_service_account(&config)?;
    let project_id = account.project_id.clone();
    let custom_tokens = Arc::new(FirebaseCustomTokens::new(account.clone(), clock.clone()));
    let tokens: Arc<dyn AccessTokens> = Arc::new(GoogleAuth::new(account, http.clone(), clock.clone()));
    let new_users = new_users_limiter(&config);
    Ok(AppState {
        config: Arc::new(config),
        store: Arc::new(FirestoreRest::new(http.clone(), tokens.clone())),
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

/// In-memory store (optionally seeded from `DEV_SEED_FILE`), tokens `valid:<uid>`,
/// push messages and outgoing HTTP swallowed. Refused in production.
pub async fn development_state(config: Config) -> AppResult<AppState> {
    if is_production(&config) {
        return Err(AppError::Config(format!("{DEV_BACKEND_VAR} is not allowed in production")));
    }
    let store = Arc::new(MemoryStore::new());
    if let Some(path) = config.var(DEV_SEED_VAR).filter(|p| !p.is_empty()) {
        let text = std::fs::read_to_string(path)
            .map_err(|e| AppError::Config(format!("{DEV_SEED_VAR}: cannot read the file: {}", e.kind())))?;
        let docs: Value =
            serde_json::from_str(&text).map_err(|_| AppError::Config(format!("{DEV_SEED_VAR}: not valid JSON")))?;
        let docs = docs.as_object().ok_or_else(|| AppError::Config(format!("{DEV_SEED_VAR}: not a JSON object")))?;
        for (doc_path, data) in docs {
            store.set(doc_path, data.clone()).await?;
        }
    }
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
}

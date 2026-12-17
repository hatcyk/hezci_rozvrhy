//! Shared state of the HTTP server and of the jobs.
use crate::config::Config;
use crate::ports::{
    Clock, CustomTokens, FakeCustomTokens, FakeHttp, FakeMessaging, FakeVerifier, FixedClock, HttpFetch, Messaging,
    TokenVerifier,
};
use crate::rate_limit::{AttemptLimiter, AttemptLimiterOptions};
use crate::routes::new_users::{WINDOW_MS as NEW_USERS_WINDOW_MS, new_users_limit};
use crate::store::{MemoryStore, Store};
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub store: Arc<dyn Store>,
    pub verifier: Arc<dyn TokenVerifier>,
    pub messaging: Arc<dyn Messaging>,
    pub http: Arc<dyn HttpFetch>,
    pub clock: Arc<dyn Clock>,
    /// Signs the Firebase custom tokens of `/api/auth`.
    pub custom_tokens: Arc<dyn CustomTokens>,
    /// New users per client address (routes/new-users.js), see `routes::new_users::admit_new_user`.
    pub new_users: Arc<AttemptLimiter>,
}

/// State wired to fakes, with handles to them for assertions.
pub struct TestState {
    pub state: AppState,
    pub store: Arc<MemoryStore>,
    pub verifier: Arc<FakeVerifier>,
    pub messaging: Arc<FakeMessaging>,
    pub http: Arc<FakeHttp>,
    pub clock: Arc<FixedClock>,
    pub custom_tokens: Arc<FakeCustomTokens>,
}

impl TestState {
    pub fn new(config: Config, now: chrono::DateTime<chrono::Utc>) -> Self {
        let store = Arc::new(MemoryStore::new());
        *store.now.lock().unwrap() = Some(now);
        let verifier = Arc::new(FakeVerifier::new());
        let messaging = Arc::new(FakeMessaging::new());
        let http = Arc::new(FakeHttp::new());
        let clock = Arc::new(FixedClock::new(now));
        let custom_tokens = Arc::new(FakeCustomTokens::new());
        let new_users = Arc::new(AttemptLimiter::new(AttemptLimiterOptions {
            max: new_users_limit(&config),
            window_ms: NEW_USERS_WINDOW_MS,
            lock_ms: NEW_USERS_WINDOW_MS,
            ..Default::default()
        }));
        let state = AppState {
            config: Arc::new(config),
            store: store.clone(),
            verifier: verifier.clone(),
            messaging: messaging.clone(),
            http: http.clone(),
            clock: clock.clone(),
            custom_tokens: custom_tokens.clone(),
            new_users,
        };
        Self { state, store, verifier, messaging, http, clock, custom_tokens }
    }
}

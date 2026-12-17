//! Shared state of the HTTP server and of the jobs.
use crate::config::Config;
use crate::ports::{
    Clock, CustomTokens, FakeCustomTokens, FakeHttp, FakeMessaging, FakeVerifier, FixedClock, HttpFetch, Messaging,
    TokenVerifier,
};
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
        let state = AppState {
            config: Arc::new(config),
            store: store.clone(),
            verifier: verifier.clone(),
            messaging: messaging.clone(),
            http: http.clone(),
            clock: clock.clone(),
            custom_tokens: custom_tokens.clone(),
        };
        Self { state, store, verifier, messaging, http, clock, custom_tokens }
    }
}

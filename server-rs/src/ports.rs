//! Ports to the outside world. Production code gets real implementations
//! (`firebase.rs`, `http_client.rs`), tests get the fakes from this file.
//! Business modules must depend on these traits only, never on the network.
use crate::error::{AppError, AppResult};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;

/// Source of the current time (tests pin it).
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

pub struct FixedClock(pub Mutex<DateTime<Utc>>);
impl FixedClock {
    pub fn new(at: DateTime<Utc>) -> Self {
        Self(Mutex::new(at))
    }
    pub fn set(&self, at: DateTime<Utc>) {
        *self.0.lock().unwrap() = at;
    }
}
impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap()
    }
}

/// Response of an outgoing HTTP request (Bakaláři pages, GitHub API).
/// `Debug` hides the session cookies and prints the size of the body only.
#[derive(Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: String,
}

/// `Debug` hides credentials (Authorization, Cookie) and the body, which can be a login
/// form with the Bakaláři password.
#[derive(Clone, Default)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout_ms: Option<u64>,
}

/// A header value as `Debug` may print it.
fn shown_header<'a>(name: &str, value: &'a str) -> &'a str {
    const SECRET: [&str; 4] = ["authorization", "proxy-authorization", "cookie", "set-cookie"];
    if SECRET.iter().any(|secret| name.eq_ignore_ascii_case(secret)) { "<redacted>" } else { value }
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut headers: Vec<(&str, &str)> =
            self.headers.iter().map(|(name, value)| (name.as_str(), shown_header(name, value))).collect();
        headers.sort_unstable();
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &headers)
            .field("body", &format_args!("<{} bytes>", self.body.len()))
            .finish()
    }
}

impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Vec<(&str, &str)> =
            self.headers.iter().map(|(name, value)| (name.as_str(), shown_header(name, value))).collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &headers)
            .field("body", &self.body.as_ref().map(|body| format!("<{} bytes>", body.len())))
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self { method: "GET".into(), url: url.into(), ..Default::default() }
    }
    pub fn post(url: impl Into<String>, body: impl Into<String>) -> Self {
        Self { method: "POST".into(), url: url.into(), body: Some(body.into()), ..Default::default() }
    }
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

/// Outgoing HTTP. A network failure (timeout, DNS) is `AppError::Upstream`;
/// a non-2xx status is a normal `HttpResponse`.
#[async_trait]
pub trait HttpFetch: Send + Sync {
    async fn send(&self, request: HttpRequest) -> AppResult<HttpResponse>;
}

/// Test double: answers by exact URL, records every request.
#[derive(Default)]
pub struct FakeHttp {
    pub routes: Mutex<HashMap<String, Result<HttpResponse, String>>>,
    pub requests: Mutex<Vec<HttpRequest>>,
}
impl FakeHttp {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn respond(&self, url: &str, status: u16, body: &str) {
        self.routes.lock().unwrap().insert(
            url.to_string(),
            Ok(HttpResponse { status, headers: HashMap::new(), body: body.to_string() }),
        );
    }
    pub fn fail(&self, url: &str, message: &str) {
        self.routes.lock().unwrap().insert(url.to_string(), Err(message.to_string()));
    }
}
#[async_trait]
impl HttpFetch for FakeHttp {
    async fn send(&self, request: HttpRequest) -> AppResult<HttpResponse> {
        self.requests.lock().unwrap().push(request.clone());
        match self.routes.lock().unwrap().get(&request.url) {
            Some(Ok(r)) => Ok(r.clone()),
            Some(Err(m)) => Err(AppError::Upstream(m.clone())),
            None => Ok(HttpResponse { status: 404, headers: HashMap::new(), body: String::new() }),
        }
    }
}

/// Verified Firebase ID token.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedToken {
    pub uid: String,
    /// `auth_time` claim (seconds since the epoch).
    pub auth_time: Option<i64>,
    /// `firebase.sign_in_provider` claim, e.g. "anonymous".
    pub sign_in_provider: Option<String>,
    /// All claims of the token.
    pub claims: Value,
}

#[async_trait]
pub trait TokenVerifier: Send + Sync {
    /// `Err(AppError::Unauthorized)` for a missing, malformed, expired or forged token.
    async fn verify_id_token(&self, token: &str) -> AppResult<VerifiedToken>;
}

/// Test double: a fixed table token -> uid.
#[derive(Default)]
pub struct FakeVerifier {
    pub tokens: Mutex<HashMap<String, VerifiedToken>>,
}
impl FakeVerifier {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn allow(&self, token: &str, uid: &str) {
        self.tokens.lock().unwrap().insert(
            token.to_string(),
            VerifiedToken { uid: uid.to_string(), auth_time: None, sign_in_provider: Some("anonymous".into()), claims: Value::Null },
        );
    }
    pub fn allow_token(&self, token: &str, verified: VerifiedToken) {
        self.tokens.lock().unwrap().insert(token.to_string(), verified);
    }
}
#[async_trait]
impl TokenVerifier for FakeVerifier {
    async fn verify_id_token(&self, token: &str) -> AppResult<VerifiedToken> {
        self.tokens.lock().unwrap().get(token).cloned().ok_or_else(|| AppError::Unauthorized("invalid token".into()))
    }
}

/// Outcome of sending one FCM message.
#[derive(Debug, Clone, PartialEq)]
pub enum SendOutcome {
    /// Message id returned by FCM.
    Sent(String),
    /// The registration token is no longer valid (FCM `UNREGISTERED` /
    /// `messaging/registration-token-not-registered`, or an invalid token argument):
    /// the caller removes the token from the user.
    InvalidToken(String),
    /// Any other failure, with the FCM error code and message.
    Failed { code: String, message: String },
}

#[async_trait]
pub trait Messaging: Send + Sync {
    /// `message` is the FCM HTTP v1 `message` object (token, notification, data, webpush, ...).
    async fn send(&self, message: Value) -> SendOutcome;

    /// Dry run of `send` (`getMessaging().send(message, true)`, FCM `validate_only`): FCM
    /// checks the message and its token without delivering anything. `Sent` = accepted.
    /// The default accepts every message, for a `Messaging` that cannot validate.
    async fn dry_run(&self, message: Value) -> SendOutcome {
        let _ = message;
        SendOutcome::Sent(String::new())
    }
}

/// Test double: records messages; tokens listed in `invalid` / `failing` get that outcome.
/// Dry runs are recorded in `dry_runs` (never in `sent`) and get the same outcomes.
#[derive(Default)]
pub struct FakeMessaging {
    pub sent: Mutex<Vec<Value>>,
    pub invalid: Mutex<Vec<String>>,
    pub failing: Mutex<Vec<String>>,
    pub dry_runs: Mutex<Vec<Value>>,
}
impl FakeMessaging {
    pub fn new() -> Self {
        Self::default()
    }
}
#[async_trait]
impl Messaging for FakeMessaging {
    async fn send(&self, message: Value) -> SendOutcome {
        let token = message.get("token").and_then(Value::as_str).unwrap_or_default().to_string();
        if self.invalid.lock().unwrap().contains(&token) {
            return SendOutcome::InvalidToken("messaging/registration-token-not-registered".into());
        }
        if self.failing.lock().unwrap().contains(&token) {
            return SendOutcome::Failed { code: "messaging/internal-error".into(), message: "fake failure".into() };
        }
        let mut sent = self.sent.lock().unwrap();
        sent.push(message);
        SendOutcome::Sent(format!("fake-message-{}", sent.len()))
    }

    async fn dry_run(&self, message: Value) -> SendOutcome {
        let token = message.get("token").and_then(Value::as_str).unwrap_or_default().to_string();
        self.dry_runs.lock().unwrap().push(message);
        if self.invalid.lock().unwrap().contains(&token) {
            return SendOutcome::InvalidToken("messaging/registration-token-not-registered".into());
        }
        if self.failing.lock().unwrap().contains(&token) {
            return SendOutcome::Failed { code: "messaging/internal-error".into(), message: "fake failure".into() };
        }
        SendOutcome::Sent(String::new())
    }
}

/// Firebase custom tokens (`admin.auth().createCustomToken(uid)` of
/// `backend/firebase-admin-init.js`): `/api/auth` hands one to the browser, which signs
/// in with it. Production: `custom_token::FirebaseCustomTokens`.
#[async_trait]
pub trait CustomTokens: Send + Sync {
    /// A signed custom token for `uid`; an error for an invalid uid or an unusable key.
    async fn create_custom_token(&self, uid: &str) -> AppResult<String>;
}

/// Test double: `custom-token-for-<uid>`. Records the uids it signed for;
/// after `set_failing(true)` every call fails (as a broken service account key would).
#[derive(Default)]
pub struct FakeCustomTokens {
    pub issued: Mutex<Vec<String>>,
    pub failing: Mutex<bool>,
}
impl FakeCustomTokens {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn set_failing(&self, failing: bool) {
        *self.failing.lock().unwrap() = failing;
    }
}
#[async_trait]
impl CustomTokens for FakeCustomTokens {
    async fn create_custom_token(&self, uid: &str) -> AppResult<String> {
        if *self.failing.lock().unwrap() {
            return Err(AppError::Config("fake custom token failure".into()));
        }
        self.issued.lock().unwrap().push(uid.to_string());
        Ok(format!("custom-token-for-{uid}"))
    }
}

/// OAuth2 access tokens of the service account (Firestore, FCM).
#[async_trait]
pub trait AccessTokens: Send + Sync {
    /// A valid access token for the given scopes (cached until shortly before it expires).
    async fn access_token(&self, scopes: &[&str]) -> AppResult<String>;
    /// Firebase / Google Cloud project id of the service account.
    fn project_id(&self) -> String;
}

/// Test double: always the same token.
pub struct FakeAccessTokens {
    pub token: String,
    pub project: String,
}
#[async_trait]
impl AccessTokens for FakeAccessTokens {
    async fn access_token(&self, _scopes: &[&str]) -> AppResult<String> {
        Ok(self.token.clone())
    }
    fn project_id(&self) -> String {
        self.project.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_of_http_messages_hides_credentials_and_bodies() {
        let mut request = HttpRequest::post("https://example.test/login", "username=u&password=pass-word");
        request.headers.push(("Authorization".into(), "Bearer ghp_t0ken".into()));
        request.headers.push(("cookie".into(), "session=c00kie".into()));
        request.headers.push(("Accept".into(), "application/json".into()));
        let response = HttpResponse {
            status: 200,
            headers: [("set-cookie".to_string(), "session=c00kie".to_string())].into_iter().collect(),
            body: "{\"token\":\"ghp_t0ken\"}".into(),
        };
        let debug = format!("{request:?} {response:#?}");
        for secret in ["pass-word", "ghp_t0ken", "c00kie"] {
            assert!(!debug.contains(secret), "{secret}: {debug}");
        }
        assert!(debug.contains("https://example.test/login") && debug.contains("application/json"), "{debug}");
        assert!(debug.contains("<29 bytes>") && debug.contains("<21 bytes>"), "{debug}");
    }
}

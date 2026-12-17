//! Port of `backend/firebase-admin-init.js` credential handling: the service account
//! is read from `FIREBASE_SERVICE_ACCOUNT` (JSON text) or `FIREBASE_SERVICE_ACCOUNT_PATH`
//! (file), and turned into OAuth2 access tokens with the JWT bearer flow.
//! The Node code got these from firebase-admin; here `GoogleAuth` implements `AccessTokens`.
use crate::config::Config;
use crate::error::{AppError, AppResult};
use crate::ports::{AccessTokens, Clock, HttpFetch, HttpRequest};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::info;

pub const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
/// Lifetime of the signed assertion (and of the token Google issues for it).
const ASSERTION_LIFETIME_SECS: i64 = 3600;
/// A cached token is not reused during this many seconds before it expires.
const REFRESH_MARGIN_SECS: i64 = 60;

fn default_token_uri() -> String {
    DEFAULT_TOKEN_URI.to_string()
}

/// Fields of a Google service account JSON key file that the server uses.
#[derive(Clone, Deserialize)]
pub struct ServiceAccount {
    pub project_id: String,
    pub client_email: String,
    pub private_key: String,
    #[serde(default = "default_token_uri")]
    pub token_uri: String,
}

// The private key must never end up in logs or panic messages.
impl fmt::Debug for ServiceAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceAccount")
            .field("project_id", &self.project_id)
            .field("client_email", &self.client_email)
            .field("private_key", &"<redacted>")
            .field("token_uri", &self.token_uri)
            .finish()
    }
}

/// Parses the service account JSON. Serde errors name the missing field but never echo values.
pub fn parse_service_account(json: &str) -> AppResult<ServiceAccount> {
    serde_json::from_str(json).map_err(|e| AppError::Config(format!("invalid service account JSON: {e}")))
}

/// Same order as the Node server: `FIREBASE_SERVICE_ACCOUNT` (JSON) first,
/// then `FIREBASE_SERVICE_ACCOUNT_PATH` (file), otherwise a configuration error.
pub fn load_service_account(config: &Config) -> AppResult<ServiceAccount> {
    if let Some(json) = &config.firebase_service_account {
        info!("Loading Firebase from FIREBASE_SERVICE_ACCOUNT env var");
        return parse_service_account(json);
    }
    if let Some(path) = &config.firebase_service_account_path {
        info!("Loading Firebase from file path");
        let json = std::fs::read_to_string(path)
            .map_err(|e| AppError::Config(format!("cannot read service account file {path}: {e}")))?;
        return parse_service_account(&json);
    }
    Err(AppError::Config(
        "Firebase credentials not found!\n\
         For local: Add FIREBASE_SERVICE_ACCOUNT_PATH=./firebase-service-account.json\n\
         For Vercel: Add FIREBASE_SERVICE_ACCOUNT={...json...}"
            .to_string(),
    ))
}

#[derive(Serialize)]
struct AssertionClaims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: i64,
}

#[derive(Clone)]
struct CachedToken {
    token: String,
    expires_at: DateTime<Utc>,
}

/// Access tokens for the service account, cached per scope set.
pub struct GoogleAuth {
    account: ServiceAccount,
    http: Arc<dyn HttpFetch>,
    clock: Arc<dyn Clock>,
    /// Key: normalized (sorted, space-joined) scope string.
    cache: Mutex<HashMap<String, CachedToken>>,
}

impl GoogleAuth {
    pub fn new(account: ServiceAccount, http: Arc<dyn HttpFetch>, clock: Arc<dyn Clock>) -> Self {
        Self { account, http, clock, cache: Mutex::new(HashMap::new()) }
    }

    /// Signs the JWT assertion (RS256) for the given normalized scope string.
    fn sign_assertion(&self, scope: &str, now: DateTime<Utc>) -> AppResult<String> {
        let iat = now.timestamp();
        let claims = AssertionClaims {
            iss: &self.account.client_email,
            scope,
            aud: &self.account.token_uri,
            iat,
            exp: iat + ASSERTION_LIFETIME_SECS,
        };
        let key = EncodingKey::from_rsa_pem(self.account.private_key.as_bytes())
            .map_err(|_| AppError::Config("invalid service account private key".to_string()))?;
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
            .map_err(|_| AppError::Config("cannot sign service account assertion".to_string()))
    }

    /// Exchanges a fresh assertion for an access token at `token_uri`.
    async fn fetch_token(&self, scope: &str, now: DateTime<Utc>) -> AppResult<CachedToken> {
        let assertion = self.sign_assertion(scope, now)?;
        let body = format!(
            "grant_type={}&assertion={}",
            urlencoding::encode(GRANT_TYPE),
            urlencoding::encode(&assertion)
        );
        let request = HttpRequest::post(self.account.token_uri.clone(), body)
            .header("Content-Type", "application/x-www-form-urlencoded");
        let response = self.http.send(request).await?;
        // The message carries the status only: the body and the assertion stay out of it.
        if response.status != 200 {
            return Err(AppError::Upstream(format!(
                "Google OAuth token request failed with status {}",
                response.status
            )));
        }
        let parsed: TokenResponse = serde_json::from_str(&response.body)
            .map_err(|_| AppError::Upstream("invalid Google OAuth token response".to_string()))?;
        Ok(CachedToken {
            token: parsed.access_token,
            expires_at: now + TimeDelta::seconds(parsed.expires_in),
        })
    }
}

/// Sorted, de-duplicated, space-joined scopes (the cache key and the JWT `scope` claim).
fn normalize_scopes(scopes: &[&str]) -> String {
    let mut sorted: Vec<&str> = scopes.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    sorted.sort_unstable();
    sorted.dedup();
    sorted.join(" ")
}

#[async_trait]
impl AccessTokens for GoogleAuth {
    async fn access_token(&self, scopes: &[&str]) -> AppResult<String> {
        let scope = normalize_scopes(scopes);
        if scope.is_empty() {
            return Err(AppError::Config("no OAuth scope requested".to_string()));
        }
        let now = self.clock.now();
        // Held across the request on purpose: concurrent callers wait for one token fetch.
        let mut cache = self.cache.lock().await;
        let usable_until = now + TimeDelta::seconds(REFRESH_MARGIN_SECS);
        if let Some(cached) = cache.get(&scope).filter(|c| usable_until < c.expires_at) {
            return Ok(cached.token.clone());
        }
        let fresh = self.fetch_token(&scope, now).await?;
        let token = fresh.token.clone();
        cache.insert(scope, fresh);
        Ok(token)
    }

    fn project_id(&self) -> String {
        self.account.project_id.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{FakeHttp, FixedClock};
    use base64::Engine;
    use chrono::TimeZone;
    use std::io::Write;

    /// Throw-away 2048-bit RSA key, generated for these tests only. Used nowhere else.
    const TEST_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQDH2fvSfxzYynyu
QwHb635iIM9fpsH5KPbYaaK8Hi8jyH/BZpbd3K8rbM24hVFdGqZrtgVweJtjsDDM
1LyRVIVR1Wp2+NmQjI/nWk156IDMAMZJ2EsKlrQ48r6p99a/At1AGC71FfuN4khW
uoDA8Bn23Q2Iqy0PMuyjeG5uIYddNvankG8TvaZTk26H8BoDDSe828QmtbBD6xO8
dXkiRPfXSiovaIkXGshXmgsLqYKOs2MLO5qwOqbciqntv5Pdxv8lMgnY7TUGiO63
+w8jX6YlRdye7Aj6j2Pq68Y5uJZv874tXfeozO2D3mq4cBvbkl7ahxV2pPH3YtRn
nHmqPXv7AgMBAAECggEAFWAFtJZe3fsOSc8l6EEwQ8uRkn/x+DW+7RejTa6GyTN9
IpDX6wPbAnCBMk6kDKq4iQWvYD+uEwP5vDa2sm6RUdbbK71i+7hk/dAlQDgzal5c
1vIY2JmUzhB8fw5gfA6Q3nWXtCP1Q1Aj/460Da7AgCxVcbwpNhpyv+s2GHZilYAG
ZfZF3dVPXtWRtR9fR5kJ/PBq0A3DkOhGqHji1fCA6ZjgFtx92C6yzv6hLoNvdDmn
au6jrvyk8R1N+5LpYJs8qMQO6r+FSPMrzpD7tOGgARh7325392XrC+eLuxo2GIVG
PYwnMZJ0+md+1XuDaOESp8yn1RDBKpe4NEY4cltDzQKBgQD1nYc03xm/PJhSHZ3w
Lt5wj1xV5AvaM+D4d9lCA6nEj++L7Pu8Afsk/7pz4zblGyHN6j1YcNoZ7P4E3D/Y
gUMzCSG62CgW6olQT4BvYJDFK2ycBaAsfcxjkR/ySaYlzpexUpseMbNeXzPfuSJ1
+EfrhRG61VUUDpArryF++HCCBwKBgQDQTR7WGGcDaD6HYX99l8OAohQ61rO2Aiq8
hW9WQsTN2pTTxgv+DU5sQuAmbZROwlxUFI4v7V+j3K1GBk8RerIrnTvMqd5VslxR
9Y1nk7gl69MeKWrakydiPF/dQ4IihRQAVYPXJ/g/11BX8MXvyzSN7Sir63K8m2tB
PHRzuaUpbQKBgQDqPqWfWBMvHrRKxHJHifudMCyowchH/2hUr8ClQ+caTwfv1EE1
SlJiM/533cAR+rFfuEFvYpmvViXhLsk5S/Zx6wifMN3zFRWGYXwlPNx1HvgDSR48
sHFImDT2lyT9M63acOT9g/sESxmnCeMCzZqR1SRWonT0nvsCnpD8jiaG6wKBgQCn
bJVQeCS0dGFt50vV4tnc1ml0MYYY0P0Qsh+fMeOFoh7laNXSyVczZT1NJd6Cv23+
ltcCZsTsrD8JfaCn5/q1W5fpFNAECWxy4+9YRT9KG5aBM8ETFhwdtXFIIy7CGDzP
V+y0TwgWKDYHuRsfdjEzsl9yb7i1KCa5NKJVMe4ysQKBgQDDqjy/GLNcOjmiaeWd
xQY4uqx/WMTyG5WuohOvVVqXl2CeS32e+ymutvo4VTDZQ1hUVFvTzHzcuIvSr4JZ
OfSwBKkcjEBvnulEbFJbH53yH1Q74WjzlNdnb6blTzxjR/gJvZo1Q/e4FTLl9a93
TdKqmpdK+YZxcD3/GCa1wNvo2w==
-----END PRIVATE KEY-----
"#;

    const TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
    const SCOPE: &str = "https://www.googleapis.com/auth/datastore";

    fn account_json(project: &str) -> String {
        serde_json::json!({
            "type": "service_account",
            "project_id": project,
            "client_email": "dummy@example-project.iam.gserviceaccount.com",
            "private_key": TEST_KEY,
            "token_uri": TOKEN_URI,
        })
        .to_string()
    }

    fn account() -> ServiceAccount {
        parse_service_account(&account_json("example-project")).expect("test account parses")
    }

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + secs, 0).single().expect("valid timestamp")
    }

    fn token_body(token: &str, expires_in: i64) -> String {
        serde_json::json!({ "access_token": token, "expires_in": expires_in, "token_type": "Bearer" }).to_string()
    }

    fn setup() -> (Arc<FakeHttp>, Arc<FixedClock>, GoogleAuth) {
        let http = Arc::new(FakeHttp::new());
        let clock = Arc::new(FixedClock::new(at(0)));
        let auth = GoogleAuth::new(account(), http.clone(), clock.clone());
        (http, clock, auth)
    }

    /// Decodes the claims of the JWT sent in the form body.
    fn assertion_claims(body: &str) -> serde_json::Value {
        let jwt = body.split("assertion=").nth(1).expect("assertion field");
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3, "JWT has three parts");
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(parts[1])
            .expect("payload is base64url");
        serde_json::from_slice(&payload).expect("payload is JSON")
    }

    #[tokio::test]
    async fn fetches_token_and_caches_it() {
        let (http, _clock, auth) = setup();
        http.respond(TOKEN_URI, 200, &token_body("token-1", 3600));

        let first = auth.access_token(&[SCOPE]).await.expect("token");
        assert_eq!(first, "token-1");
        let second = auth.access_token(&[SCOPE]).await.expect("cached token");
        assert_eq!(second, "token-1");
        assert_eq!(http.requests.lock().unwrap().len(), 1, "second call is served from the cache");

        let requests = http.requests.lock().unwrap();
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert!(request.headers.contains(&("Content-Type".to_string(), "application/x-www-form-urlencoded".to_string())));
        let body = request.body.as_deref().expect("form body");
        assert!(body.starts_with("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion="));
        let claims = assertion_claims(body);
        assert_eq!(claims["iss"], "dummy@example-project.iam.gserviceaccount.com");
        assert_eq!(claims["scope"], SCOPE);
        assert_eq!(claims["aud"], TOKEN_URI);
        assert_eq!(claims["iat"], at(0).timestamp());
        assert_eq!(claims["exp"], at(0).timestamp() + 3600);
    }

    #[tokio::test]
    async fn refetches_after_expiry() {
        let (http, clock, auth) = setup();
        http.respond(TOKEN_URI, 200, &token_body("token-1", 3600));
        assert_eq!(auth.access_token(&[SCOPE]).await.expect("token"), "token-1");

        // Inside the 60 s margin before expiry the cached token is no longer reused.
        http.respond(TOKEN_URI, 200, &token_body("token-2", 3600));
        clock.set(at(3600 - 60));
        assert_eq!(auth.access_token(&[SCOPE]).await.expect("token"), "token-2");
        assert_eq!(http.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn cache_is_per_scope_set() {
        let (http, _clock, auth) = setup();
        http.respond(TOKEN_URI, 200, &token_body("token-1", 3600));
        auth.access_token(&[SCOPE]).await.expect("token");
        auth.access_token(&["https://www.googleapis.com/auth/cloud-platform"]).await.expect("token");
        assert_eq!(http.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn error_status_maps_to_upstream_without_assertion() {
        let (http, _clock, auth) = setup();
        http.respond(TOKEN_URI, 401, r#"{"error":"invalid_grant"}"#);
        let err = auth.access_token(&[SCOPE]).await.expect_err("401 is an error");
        match err {
            AppError::Upstream(message) => {
                assert!(message.contains("401"), "status in message: {message}");
                assert!(!message.contains("eyJ"), "no JWT in message");
            }
            other => panic!("expected Upstream, got {other:?}"),
        }
    }

    #[test]
    fn parse_rejects_missing_fields() {
        let without_key = serde_json::json!({
            "project_id": "p",
            "client_email": "a@b.c",
        })
        .to_string();
        assert!(matches!(parse_service_account(&without_key), Err(AppError::Config(_))));

        let without_project = serde_json::json!({
            "client_email": "a@b.c",
            "private_key": TEST_KEY,
        })
        .to_string();
        assert!(matches!(parse_service_account(&without_project), Err(AppError::Config(_))));

        assert!(matches!(parse_service_account("not json"), Err(AppError::Config(_))));
    }

    #[test]
    fn token_uri_defaults_to_google() {
        let json = serde_json::json!({
            "project_id": "p",
            "client_email": "a@b.c",
            "private_key": TEST_KEY,
        })
        .to_string();
        let parsed = parse_service_account(&json).expect("parses without token_uri");
        assert_eq!(parsed.token_uri, DEFAULT_TOKEN_URI);
    }

    #[test]
    fn load_prefers_env_json_over_path() {
        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        write!(file, "{}", account_json("from-file")).expect("write");
        let config = Config {
            firebase_service_account: Some(account_json("from-env")),
            firebase_service_account_path: Some(file.path().to_string_lossy().into_owned()),
            ..Default::default()
        };
        let loaded = load_service_account(&config).expect("loads");
        assert_eq!(loaded.project_id, "from-env");
    }

    #[test]
    fn load_reads_path_when_env_is_missing() {
        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        write!(file, "{}", account_json("from-file")).expect("write");
        let config = Config {
            firebase_service_account_path: Some(file.path().to_string_lossy().into_owned()),
            ..Default::default()
        };
        assert_eq!(load_service_account(&config).expect("loads").project_id, "from-file");
    }

    #[test]
    fn load_without_credentials_is_config_error() {
        let err = load_service_account(&Config::default()).expect_err("no credentials");
        match err {
            AppError::Config(message) => assert!(message.starts_with("Firebase credentials not found!")),
            other => panic!("expected Config, got {other:?}"),
        }
    }

    #[test]
    fn debug_hides_private_key() {
        let debug = format!("{:?}", account());
        assert!(!debug.contains("BEGIN PRIVATE KEY"));
        assert!(debug.contains("<redacted>"));
    }
}

//! Port of routes/admin.js (contract S5): the API behind the admin page, mounted under
//! `/api/admin` by the caller.
//!
//! - `GET  /health`              system/health, data age, last run of each job
//! - `GET  /runs?job=&limit=`    newest runs (max 100)
//! - `GET  /runs/intervals?days=` prefetch runs + gaps between them (chart)
//! - `GET  /changes?limit=`      detected changes and their delivery
//! - `GET  /stats`               aggregated counts only (no personal data)
//! - `GET  /audit?limit=`        the audit trail
//! - `POST /prefetch/dispatch`   start prefetch.yml on GitHub (max 1x per 10 min)
//!
//! Every request needs `Authorization: Bearer <ADMIN_SECRET>` (constant-time comparison).
//! Without a configured secret, or with one shorter than [`MIN_SECRET_LENGTH`] in production,
//! the API answers 503. Wrong secrets are rate limited per client (per /64 for IPv6); a
//! failure burst and a lock-out leave one audit record, every allowed view or action leaves one.
//!
//! The Node router runs its two `router.use` middlewares for every request that reaches it,
//! unknown paths and wrong methods included, so the 401/429 answers come before the 404 page.
//! `router()` has no state value to build a `from_fn_with_state` layer with, so the checks are
//! the extractor [`AdminAuth`], which every handler and both fallbacks take first. The response
//! headers (`Cache-Control: no-store`, `X-Robots-Tag`) are a stateless layer on the outside.
use crate::admin::{self, AttemptLimiter};
use crate::auth_middleware::{bearer_token_js, error_response, is_production_env, safe_equal};
use crate::error::{AppError, AppResult, app_error_message};
use crate::rate_limit::socket_ip;
pub use crate::rate_limit::{client_ip, rate_limit_key};
use crate::routes::express::{express_json, not_found};
use crate::state::AppState;
use axum::Router;
use axum::extract::{Extension, FromRequestParts, OriginalUri, RawQuery, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header, request::Parts};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// `openssl rand -base64 32` gives 44 characters; anything this short is guessable.
pub const MIN_SECRET_LENGTH: usize = 16;

/// Days of the `/stats` aggregates (`getStats` default in backend/admin.js).
const STATS_DAYS: i64 = 7;
/// Audit target of the GitHub dispatch.
const DISPATCH_TARGET: &str = "prefetch.yml";

const X_ROBOTS_TAG: HeaderName = HeaderName::from_static("x-robots-tag");
const MSG_NOT_CONFIGURED: &str = "Admin API není nastavené (chybí ADMIN_SECRET).";
const MSG_LOCKED: &str = "Příliš mnoho chybných pokusů, zkuste to později.";
const MSG_INVALID: &str = "Neplatné nebo chybějící admin tajemství.";
const MSG_INTERNAL: &str = "Interní chyba";

pub fn router() -> Router<AppState> {
    router_with_limiter(Arc::new(AttemptLimiter::default()))
}

/// The router with its own limiter (the JS `deps.limiter`); tests use small limits.
fn router_with_limiter(limiter: Arc<AttemptLimiter>) -> Router<AppState> {
    Router::new()
        .route("/health", get(get_health))
        // Express (non-strict routing) also matches a trailing slash
        .route("/health/", get(get_health))
        .route("/runs", get(get_runs))
        .route("/runs/", get(get_runs))
        .route("/runs/intervals", get(get_intervals))
        .route("/runs/intervals/", get(get_intervals))
        .route("/changes", get(get_changes))
        .route("/changes/", get(get_changes))
        .route("/stats", get(get_stats))
        .route("/stats/", get(get_stats))
        .route("/audit", get(get_audit))
        .route("/audit/", get(get_audit))
        .route("/prefetch/dispatch", post(post_prefetch_dispatch))
        .route("/prefetch/dispatch/", post(post_prefetch_dispatch))
        // The guard runs for unknown paths and other methods too (Express router.use),
        // and only then the 404 page of Express.
        .method_not_allowed_fallback(unmatched)
        .fallback(unmatched)
        .layer(Extension(limiter))
        .layer(middleware::from_fn(admin_headers))
        // the app-wide body parser runs before the router (a no-op inside the app): a malformed
        // body is Express' 400 page, without the checks, the admin headers or an audit record
        .layer(middleware::from_fn(express_json))
}

/// The client of an admin request that passed the checks.
#[derive(Debug, Clone)]
struct AdminAuth {
    /// `clientIp(req)`: the address used for the limiter and the audit hash.
    ip: String,
}

impl FromRequestParts<AppState> for AdminAuth {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        // Fails closed: without the limiter nothing is answered.
        let Some(limiter) = parts.extensions.get::<Arc<AttemptLimiter>>().cloned() else {
            tracing::error!("Admin API limiter is missing");
            return Err(error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": MSG_INTERNAL})));
        };
        let config = &state.config;

        // 1. The API is closed without a secret, and in production with a short one.
        let secret = match config.var("ADMIN_SECRET").filter(|s| !s.is_empty()) {
            Some(secret) => secret,
            None => {
                tracing::error!("❌ ADMIN_SECRET not set - admin API is closed");
                return Err(error_response(StatusCode::SERVICE_UNAVAILABLE, json!({"error": MSG_NOT_CONFIGURED})));
            }
        };
        // JS `secret.length` counts UTF-16 code units.
        if is_production_env(config) && secret.encode_utf16().count() < MIN_SECRET_LENGTH {
            tracing::error!("❌ ADMIN_SECRET too short - admin API is closed");
            let message = format!("ADMIN_SECRET je kratší než {MIN_SECRET_LENGTH} znaků.");
            return Err(error_response(StatusCode::SERVICE_UNAVAILABLE, json!({"error": message})));
        }

        // 2. The limiter: a /64 for IPv6, the full address for the audit hash.
        let socket = socket_ip(&parts.extensions);
        let ip = client_ip(&parts.headers, socket.as_deref(), config);
        let key = rate_limit_key(&ip);
        let now = state.clock.now().timestamp_millis();

        // 3. The secret from the Authorization header only, compared in constant time. A locked
        // address is refused whatever it sends. The lock check and the count (or the reset) are
        // one step of the limiter: parallel guesses cannot all pass the check before one counts.
        if !safe_equal(bearer_token_js(&parts.headers).as_deref().unwrap_or(""), secret) {
            let failure = match limiter.fail_unless_locked(&key, now) {
                Ok(failure) => failure,
                Err(status) => return Err(locked_response(status.retry_after_sec)),
            };
            // One record per burst (first failure, lock-out), not one per guess.
            if failure.first || failure.locked_now {
                let action = if failure.locked_now { "auth_locked" } else { "auth_failed" };
                let target = format!("{} {}", parts.method, parts.uri.path());
                let details = json!({"failures": failure.failures});
                audit(state, &ip, action, Some(&target), Some(details)).await;
            }
            if failure.locked {
                return Err(locked_response(failure.retry_after_sec));
            }
            return Err(error_response(StatusCode::UNAUTHORIZED, json!({"error": MSG_INVALID})));
        }

        if let Err(status) = limiter.reset_unless_locked(&key, now) {
            return Err(locked_response(status.retry_after_sec));
        }
        Ok(AdminAuth { ip })
    }
}

/// Unknown paths and other methods: the checks, then Express' 404 page.
async fn unmatched(_auth: AdminAuth, method: Method, OriginalUri(uri): OriginalUri) -> Response {
    not_found(method, OriginalUri(uri)).await
}

/// `Cache-Control: no-store` and `X-Robots-Tag` on every admin answer, errors included.
async fn admin_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_ROBOTS_TAG, HeaderValue::from_static("noindex, nofollow"));
    response
}

fn locked_response(retry_after_sec: i64) -> Response {
    let response = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        json!({"error": MSG_LOCKED, "retryAfterSec": retry_after_sec}),
    );
    with_retry_after(response, retry_after_sec)
}

fn with_retry_after(mut response: Response, seconds: i64) -> Response {
    if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// `audit(req, action, target, details)`: the hashed client address and the secret go to
/// `admin::write_audit`, which keeps only the hash.
async fn audit(state: &AppState, ip: &str, action: &str, target: Option<&str>, details: Option<Value>) {
    let secret = state.config.var("ADMIN_SECRET").filter(|s| !s.is_empty());
    admin::write_audit(state, action, target, details, Some(ip), secret).await;
}

/// Wraps a read endpoint: audit it (only when it succeeded), answer JSON; errors become 4xx/500.
async fn view(state: &AppState, ip: &str, action: &str, result: AppResult<(Value, Option<Value>)>) -> Response {
    match result {
        Ok((body, details)) => {
            audit(state, ip, action, None, details).await;
            error_response(StatusCode::OK, body)
        }
        Err(error) => {
            let (status, message) = error_answer(&error);
            if status.is_server_error() {
                tracing::error!("Admin {action} error: {message}");
                error_response(status, json!({"error": MSG_INTERNAL}))
            } else {
                error_response(status, json!({"error": message}))
            }
        }
    }
}

/// The status of an error (`error.status || 500`) and its bare message (shown only below 500).
fn error_answer(error: &AppError) -> (StatusCode, String) {
    let status = match error {
        AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
        AppError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
        AppError::Forbidden(_) => StatusCode::FORBIDDEN,
        AppError::NotFound(_) => StatusCode::NOT_FOUND,
        AppError::Conflict(_) => StatusCode::CONFLICT,
        AppError::TooManyRequests(_) => StatusCode::TOO_MANY_REQUESTS,
        AppError::Upstream(_) | AppError::Store(_) | AppError::Config(_) | AppError::Other(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    (status, app_error_message(error))
}

/// A field of a response body, `null` when absent (the JS `body.field`).
fn field(body: &Value, name: &str) -> Value {
    body.get(name).cloned().unwrap_or(Value::Null)
}

/// `field` for the object of a dispatch outcome.
fn map_field(body: &Map<String, Value>, name: &str) -> Value {
    body.get(name).cloned().unwrap_or(Value::Null)
}

async fn get_health(auth: AdminAuth, State(state): State<AppState>) -> Response {
    let result = admin::get_health_overview(&state).await.map(|body| (body, None));
    view(&state, &auth.ip, "view_health", result).await
}

async fn get_runs(auth: AdminAuth, State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    // `typeof job === 'string' && job !== ''`: a repeated `job` (an array in Express) is no job.
    let job = single_value(query.as_deref(), "job").filter(|j| !j.is_empty());
    let limit = joined_value(query.as_deref(), "limit");
    let result = admin::list_runs(&state, job.as_deref(), limit.as_deref()).await.map(|body| {
        let details = json!({"job": job, "limit": field(&body, "limit")});
        (body, Some(details))
    });
    view(&state, &auth.ip, "view_runs", result).await
}

async fn get_intervals(auth: AdminAuth, State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let days = joined_value(query.as_deref(), "days");
    let result = admin::get_prefetch_intervals(&state, days.as_deref()).await.map(|body| {
        let details = json!({"days": field(&body, "days")});
        (body, Some(details))
    });
    view(&state, &auth.ip, "view_intervals", result).await
}

async fn get_changes(auth: AdminAuth, State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let limit = joined_value(query.as_deref(), "limit");
    let result = admin::list_changes(&state, limit.as_deref()).await.map(|body| {
        let details = json!({"limit": field(&body, "limit")});
        (body, Some(details))
    });
    view(&state, &auth.ip, "view_changes", result).await
}

async fn get_stats(auth: AdminAuth, State(state): State<AppState>) -> Response {
    let result = admin::get_stats(&state, STATS_DAYS).await.map(|body| (body, None));
    view(&state, &auth.ip, "view_stats", result).await
}

async fn get_audit(auth: AdminAuth, State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let limit = joined_value(query.as_deref(), "limit");
    let result = admin::list_audit(&state, limit.as_deref()).await.map(|body| {
        let details = json!({"limit": field(&body, "limit")});
        (body, Some(details))
    });
    view(&state, &auth.ip, "view_audit", result).await
}

async fn post_prefetch_dispatch(auth: AdminAuth, State(state): State<AppState>) -> Response {
    match admin::dispatch_prefetch(&state).await {
        Ok(outcome) => match serde_json::to_value(&outcome) {
            Ok(Value::Object(body)) => dispatch_answer(&state, &auth.ip, body).await,
            _ => error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": MSG_INTERNAL})),
        },
        Err(error) => {
            tracing::error!("Admin dispatch error: {}", error_answer(&error).1);
            audit(&state, &auth.ip, "prefetch_dispatch", Some(DISPATCH_TARGET), Some(json!({"result": "error"}))).await;
            error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": MSG_INTERNAL}))
        }
    }
}

/// The answer of a `DispatchOutcome` (serialized): `httpStatus` is the status of the answer and
/// is left out of the body; the audit record gets the fields of the JS `details`.
async fn dispatch_answer(state: &AppState, ip: &str, mut body: Map<String, Value>) -> Response {
    let status = body
        .remove("httpStatus")
        .and_then(|v| v.as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .and_then(|n| StatusCode::from_u16(n).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    // `outcome.retryAfterSec` when truthy (not 0)
    let retry_after = body.get("retryAfterSec").and_then(Value::as_i64).filter(|n| *n != 0);

    let mut details = json!({
        "result": map_field(&body, "result"),
        "githubStatus": map_field(&body, "githubStatus"),
        "workflowRunId": map_field(&body, "workflowRunId"),
    });
    if let Some(seconds) = retry_after {
        details["retryAfterSec"] = json!(seconds);
    }
    if let Some(missing) = body.get("missing") {
        details["missing"] = missing.clone();
    }
    audit(state, ip, "prefetch_dispatch", Some(DISPATCH_TARGET), Some(details)).await;

    let response = error_response(status, Value::Object(body));
    match retry_after {
        Some(seconds) => with_retry_after(response, seconds),
        None => response,
    }
}

/// The values of a query parameter as Express' parser gives them: each occurrence, in order.
fn query_values(query: Option<&str>, name: &str) -> Vec<String> {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(key, _)| key.as_ref() == name)
        .map(|(_, value)| value.into_owned())
        .collect()
}

/// A parameter given once (Express gives an array when it is repeated).
fn single_value(query: Option<&str>, name: &str) -> Option<String> {
    let mut values = query_values(query, name);
    if values.len() == 1 { values.pop() } else { None }
}

/// A parameter as JS coerces it: one value as is, a repeated one as `String(array)` (joined by ",").
fn joined_value(query: Option<&str>, name: &str) -> Option<String> {
    let values = query_values(query, name);
    if values.is_empty() { None } else { Some(values.join(",")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::rate_limit::AttemptLimiterOptions;
    use crate::state::TestState;
    use crate::store::{Query, Store};
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    const SECRET: &str = "admin-test-secret-0123456789";
    /// Wednesday 10:00 in Prague.
    const NOW: (i32, u32, u32, u32) = (2026, 11, 4, 9);

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(NOW.0, NOW.1, NOW.2, NOW.3, 0, 0).single().expect("valid date")
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        now() + chrono::Duration::seconds(seconds)
    }

    fn iso_ago(seconds: i64) -> String {
        at(-seconds).to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    /// Limits of the JS test: 3 failures, 60 s window and lock.
    fn small_limiter() -> AttemptLimiter {
        AttemptLimiter::new(AttemptLimiterOptions { max: 3, window_ms: 60_000, lock_ms: 60_000, max_entries: 10_000 })
    }

    fn setup(env: &[(&str, &str)]) -> TestState {
        let vars: HashMap<String, String> = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        TestState::new(Config::from_map(vars), now())
    }

    fn build_app(t: &TestState, limiter: AttemptLimiter) -> Router {
        router_with_limiter(Arc::new(limiter)).with_state(t.state.clone())
    }

    struct Reply {
        status: StatusCode,
        headers: axum::http::HeaderMap,
        body: Vec<u8>,
    }

    impl Reply {
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).expect("JSON body")
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }

        fn header(&self, name: &str) -> Option<String> {
            self.headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
        }
    }

    /// Sends a request from 127.0.0.1.
    async fn send(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut request = builder.body(Body::from(body.to_string())).expect("request");
        request.extensions_mut().insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4000))));
        let response = app.clone().oneshot(request).await.expect("router is infallible");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.expect("body").to_bytes().to_vec();
        Reply { status, headers, body }
    }

    async fn get(app: &Router, uri: &str, auth: Option<&str>) -> Reply {
        match auth {
            Some(value) => send(app, "GET", uri, &[("authorization", value)], "").await,
            None => send(app, "GET", uri, &[], "").await,
        }
    }

    /// `Authorization: Bearer <SECRET>`
    const RIGHT: &str = "Bearer admin-test-secret-0123456789";

    async fn audit_records(t: &TestState) -> Vec<Value> {
        let docs = t.store.list("audit", Query::new()).await.expect("audit list");
        docs.into_iter().map(|d| d.data).collect()
    }

    fn actions(records: &[Value]) -> Vec<String> {
        let mut out: Vec<String> = records.iter().filter_map(|r| r["action"].as_str().map(str::to_string)).collect();
        out.sort();
        out
    }

    const PRODUCTION: (&str, &str) = ("NODE_ENV", "production");

    #[tokio::test]
    async fn closed_without_secret_even_outside_production() {
        let t = setup(&[]);
        let app = build_app(&t, small_limiter());
        let r = get(&app, "/health", Some(RIGHT)).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(r.json()["error"].as_str().unwrap_or_default().contains("ADMIN_SECRET"));
        assert_eq!(r.header("cache-control").as_deref(), Some("no-store"));
        assert_eq!(r.header("x-robots-tag").as_deref(), Some("noindex, nofollow"));
    }

    #[tokio::test]
    async fn empty_secret_counts_as_missing() {
        let t = setup(&[("ADMIN_SECRET", "")]);
        let app = build_app(&t, small_limiter());
        assert_eq!(get(&app, "/health", Some("Bearer ")).await.status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn short_secret_is_closed_in_production() {
        let t = setup(&[("ADMIN_SECRET", "short"), PRODUCTION]);
        let app = build_app(&t, small_limiter());
        let r = get(&app, "/health", Some("Bearer short")).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(r.json()["error"], "ADMIN_SECRET je kratší než 16 znaků.");
    }

    #[tokio::test]
    async fn short_secret_is_accepted_outside_production() {
        let t = setup(&[("ADMIN_SECRET", "short")]);
        let app = build_app(&t, small_limiter());
        assert_eq!(get(&app, "/health", Some("Bearer short")).await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn minimum_length_is_counted_in_utf16_units() {
        // 15 characters (one unit each) are too short, 8 emoji (two units each) are long enough.
        let short = "ě".repeat(MIN_SECRET_LENGTH - 1);
        let t = setup(&[("ADMIN_SECRET", &short), PRODUCTION]);
        let app = build_app(&t, small_limiter());
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::SERVICE_UNAVAILABLE);

        // Non-ASCII cannot be sent in a header, so the length rule is checked with a wrong bearer.
        let long = "😀".repeat(MIN_SECRET_LENGTH / 2);
        let t = setup(&[("ADMIN_SECRET", &long), PRODUCTION]);
        let app = build_app(&t, small_limiter());
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn secret_of_minimum_length_minus_one_disables_the_api() {
        let secret = "s".repeat(MIN_SECRET_LENGTH - 1);
        let t = setup(&[("ADMIN_SECRET", &secret), PRODUCTION]);
        let app = build_app(&t, small_limiter());
        let bearer = format!("Bearer {secret}");
        let r = get(&app, "/health", Some(&bearer)).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!r.text().contains(&secret));
    }

    #[tokio::test]
    async fn wrong_secret_401_then_locked_429_with_retry_after() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        assert_eq!(get(&app, "/health", None).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::UNAUTHORIZED);
        let locked = get(&app, "/health", Some("Bearer wrong-again")).await;
        assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(locked.header("retry-after").and_then(|v| v.parse::<i64>().ok()).is_some_and(|n| n > 0));
        assert_eq!(locked.json()["retryAfterSec"], 60);
        // Locked: even the right secret waits, so guessing cannot continue.
        assert_eq!(get(&app, "/health", Some(RIGHT)).await.status, StatusCode::TOO_MANY_REQUESTS);

        // One record per burst, not one per guess; none holds the address or the secret.
        let records = audit_records(&t).await;
        assert_eq!(actions(&records), ["auth_failed", "auth_locked"]);
        for record in &records {
            let hash = record["ipHash"].as_str().unwrap_or_default();
            assert_eq!(hash.len(), 16);
            assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
            let text = record.to_string();
            assert!(!text.contains("127.0.0.1"));
            assert!(!text.contains(SECRET));
        }
        let locked_record = records.iter().find(|r| r["action"] == "auth_locked").expect("lock record");
        assert_eq!(locked_record["details"]["failures"], 3);
        assert_eq!(locked_record["target"], "GET /health");
    }

    #[tokio::test]
    async fn locked_key_refuses_the_right_secret_until_the_lock_ends() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        for _ in 0..3 {
            get(&app, "/health", Some("Bearer wrong")).await;
        }
        t.clock.set(at(59));
        let still = get(&app, "/health", Some(RIGHT)).await;
        assert_eq!(still.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(still.header("retry-after").as_deref(), Some("1"));
        t.clock.set(at(60));
        assert_eq!(get(&app, "/health", Some(RIGHT)).await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn right_secret_resets_the_failures() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/health", Some(RIGHT)).await.status, StatusCode::OK);
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn default_limiter_locks_after_five_failures() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = router().with_state(t.state.clone());
        for _ in 0..4 {
            assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn bodies_that_do_not_parse_are_refused_before_the_checks() {
        let t = setup(&[("ADMIN_SECRET", SECRET), ("GITHUB_DISPATCH_TOKEN", "ghp_x"), ("GITHUB_REPO", "a/b")]);
        let app = build_app(&t, small_limiter());
        let right = format!("Bearer {SECRET}");
        let big = format!("{{\"a\":\"{}\"}}", "x".repeat(60 * 1024));
        for (auth, body, status) in [
            (right.as_str(), "{", StatusCode::BAD_REQUEST),
            ("Bearer wrong", "{", StatusCode::BAD_REQUEST),
            (right.as_str(), big.as_str(), StatusCode::PAYLOAD_TOO_LARGE),
            ("Bearer wrong", big.as_str(), StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let headers = [("authorization", auth), ("content-type", "application/json")];
            let reply = send(&app, "POST", "/prefetch/dispatch", &headers, body).await;
            assert_eq!(reply.status, status, "{auth}");
            assert!(reply.text().contains("<!DOCTYPE html>"), "{}", reply.text());
            assert_eq!(reply.header("cache-control"), None, "Express sends the page before the admin router");
        }
        assert!(audit_records(&t).await.is_empty(), "nothing audited, nothing counted");
        assert!(t.http.requests.lock().unwrap().is_empty(), "no dispatch");
        // and no guess was counted: three wrong secrets are still three 401/429 answers as usual
        assert_eq!(get(&app, "/health", Some("Bearer wrong")).await.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_table_full_of_locked_addresses_refuses_new_addresses() {
        // room for two addresses, both locked: a third address cannot be counted, so its guesses
        // are refused (429, Retry-After) instead of being compared uncounted; the locks stay
        let t = setup(&[("ADMIN_SECRET", SECRET), ("TRUST_PROXY", "1")]);
        let limiter = AttemptLimiter::new(AttemptLimiterOptions { max: 1, window_ms: 60_000, lock_ms: 60_000, max_entries: 2 });
        let app = build_app(&t, limiter);
        let from = |ip: &'static str, auth: &str| {
            let (app, auth) = (app.clone(), auth.to_string());
            async move { send(&app, "GET", "/health", &[("authorization", auth.as_str()), ("x-real-ip", ip)], "").await }
        };
        assert_eq!(from("203.0.113.1", "Bearer wrong").await.status, StatusCode::TOO_MANY_REQUESTS, "max 1: locked at once");
        assert_eq!(from("203.0.113.2", "Bearer wrong").await.status, StatusCode::TOO_MANY_REQUESTS);
        for _ in 0..5 {
            let refused = from("203.0.113.3", "Bearer wrong").await;
            assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(refused.header("retry-after").as_deref(), Some("60"));
        }
        let right = format!("Bearer {SECRET}");
        assert_eq!(from("203.0.113.4", &right).await.status, StatusCode::TOO_MANY_REQUESTS, "fail closed for every unknown address");
        assert_eq!(from("203.0.113.1", &right).await.status, StatusCode::TOO_MANY_REQUESTS, "the locks were not lifted");
        // the uncounted refusals wrote no audit record: only the two lock-outs
        assert_eq!(actions(&audit_records(&t).await), ["auth_locked", "auth_locked"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_guesses_get_no_more_tries_than_the_limit() {
        // max 3: of 16 parallel wrong guesses exactly 3 are compared (401), the others see the lock
        for _ in 0..30 {
            let t = setup(&[("ADMIN_SECRET", SECRET)]);
            let app = build_app(&t, small_limiter());
            let tasks: Vec<_> = (0..16)
                .map(|_| {
                    let app = app.clone();
                    tokio::spawn(async move { get(&app, "/health", Some("Bearer wrong")).await.status })
                })
                .collect();
            let mut unauthorized = 0;
            for task in tasks {
                match task.await.expect("task") {
                    StatusCode::UNAUTHORIZED => unauthorized += 1,
                    StatusCode::TOO_MANY_REQUESTS => {}
                    other => panic!("{other}"),
                }
            }
            assert_eq!(unauthorized, 2, "the third guess locks and answers 429 itself");
            // the right secret does not lift the lock
            assert_eq!(get(&app, "/health", Some(&format!("Bearer {SECRET}"))).await.status, StatusCode::TOO_MANY_REQUESTS);
        }
    }

    #[tokio::test]
    async fn ipv6_failures_are_counted_per_slash_64() {
        let t = setup(&[("ADMIN_SECRET", SECRET), ("TRUST_PROXY", "1")]);
        let app = build_app(&t, small_limiter());
        let wrong = |ip: &'static str| {
            let app = app.clone();
            async move { send(&app, "GET", "/health", &[("authorization", "Bearer wrong"), ("x-real-ip", ip)], "").await }
        };
        assert_eq!(wrong("2001:db8:5:6::1").await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(wrong("2001:db8:5:6::2").await.status, StatusCode::UNAUTHORIZED, "another address of the same /64");
        assert_eq!(wrong("2001:db8:5:6:ffff::3").await.status, StatusCode::TOO_MANY_REQUESTS, "the /64 is locked");
        assert_eq!(wrong("2001:db8:5:7::1").await.status, StatusCode::UNAUTHORIZED, "another /64 has its own limit");

        let records = audit_records(&t).await;
        assert_eq!(actions(&records), ["auth_failed", "auth_failed", "auth_locked"]);
    }

    #[tokio::test]
    async fn secret_in_query_or_body_is_not_accepted() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        let by_query = get(&app, &format!("/health?secret={SECRET}&authorization=Bearer%20{SECRET}"), None).await;
        assert_eq!(by_query.status, StatusCode::UNAUTHORIZED);
        let body = format!(r#"{{"secret":"{SECRET}","adminSecret":"{SECRET}"}}"#);
        let by_body = send(&app, "POST", "/prefetch/dispatch", &[("content-type", "application/json")], &body).await;
        assert_eq!(by_body.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn bearer_scheme_is_case_insensitive() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        let lower = format!("bearer {SECRET}");
        assert_eq!(get(&app, "/health", Some(&lower)).await.status, StatusCode::OK);
        let basic = format!("Basic {SECRET}");
        assert_eq!(get(&app, "/health", Some(&basic)).await.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn unknown_paths_and_methods_are_guarded_before_the_404_page() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        let anonymous = get(&app, "/nope", None).await;
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
        assert_eq!(anonymous.header("cache-control").as_deref(), Some("no-store"));

        let found = get(&app, "/nope", Some(RIGHT)).await;
        assert_eq!(found.status, StatusCode::NOT_FOUND);
        assert!(found.text().contains("Cannot GET /nope"));
        assert_eq!(found.header("cache-control").as_deref(), Some("no-store"));

        let wrong_method = send(&app, "PUT", "/health", &[], "").await;
        assert_eq!(wrong_method.status, StatusCode::UNAUTHORIZED);
        let wrong_method = send(&app, "PUT", "/health", &[("authorization", RIGHT)], "").await;
        assert_eq!(wrong_method.status, StatusCode::NOT_FOUND);
        assert!(wrong_method.text().contains("Cannot PUT /health"));
        assert_eq!(wrong_method.header("x-robots-tag").as_deref(), Some("noindex, nofollow"));
    }

    #[tokio::test]
    async fn trailing_slash_variants_are_routed() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        for uri in ["/health/", "/stats/", "/audit/", "/changes/", "/runs/", "/runs/intervals/"] {
            assert_eq!(get(&app, uri, Some(RIGHT)).await.status, StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn health_answers_no_store_and_is_audited() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        let r = get(&app, "/health", Some(RIGHT)).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.header("cache-control").as_deref(), Some("no-store"));
        assert_eq!(r.header("x-robots-tag").as_deref(), Some("noindex, nofollow"));
        let body = r.json();
        for key in ["now", "status", "health", "lastRuns", "indexMissing"] {
            assert!(body.get(key).is_some(), "{key}");
        }
        let records = audit_records(&t).await;
        assert_eq!(actions(&records), ["view_health"]);
        assert_eq!(records[0]["details"], Value::Null);
    }

    #[tokio::test]
    async fn runs_filter_by_job_and_clamp_the_limit() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        for (id, job, ago) in [("p1", "prefetch", 600), ("n1", "notify", 300), ("p2", "prefetch", 1500)] {
            let data = json!({"job": job, "trigger": "schedule", "startedAt": iso_ago(ago), "finishedAt": iso_ago(ago - 60), "status": "ok", "counts": {}, "error": null});
            t.store.set(&format!("runs/{id}"), data).await.expect("seed run");
        }
        let app = build_app(&t, small_limiter());

        let prefetch = get(&app, "/runs?job=prefetch", Some(RIGHT)).await;
        assert_eq!(prefetch.status, StatusCode::OK);
        let ids: Vec<String> = prefetch.json()["runs"].as_array().into_iter().flatten().filter_map(|r| r["id"].as_str().map(str::to_string)).collect();
        assert_eq!(ids, ["p1", "p2"]);

        let all = get(&app, "/runs?limit=2", Some(RIGHT)).await.json();
        assert_eq!(all["limit"], 2);
        assert_eq!(all["runs"].as_array().map(Vec::len), Some(2));
        assert_eq!(get(&app, "/runs?limit=5000", Some(RIGHT)).await.json()["limit"], 100);
        assert_eq!(get(&app, "/runs?job=hack", Some(RIGHT)).await.status, StatusCode::BAD_REQUEST);

        let records = audit_records(&t).await;
        let details: Vec<Value> = records.iter().filter(|r| r["action"] == "view_runs").map(|r| r["details"].clone()).collect();
        assert!(details.contains(&json!({"job": "prefetch", "limit": 100})), "{details:?}");
    }

    #[tokio::test]
    async fn intervals_clamp_the_days() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        assert_eq!(get(&app, "/runs/intervals?days=7", Some(RIGHT)).await.json()["days"], 7);
        assert_eq!(get(&app, "/runs/intervals?days=99", Some(RIGHT)).await.json()["days"], 14);
    }

    #[tokio::test]
    async fn changes_stats_and_audit_listing() {
        let t = setup(&[("ADMIN_SECRET", SECRET), ("NODE_ENV", "test")]);
        let users = json!({"tokens": ["fcm-secret-token-a"], "notificationsEnabled": true, "watchedTypes": ["Class"]});
        t.store.set("users/anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f", users).await.expect("seed user");
        let app = build_app(&t, small_limiter());

        assert_eq!(get(&app, "/changes?limit=10", Some(RIGHT)).await.status, StatusCode::OK);
        t.clock.set(at(1));
        let stats = get(&app, "/stats", Some(RIGHT)).await;
        assert_eq!(stats.status, StatusCode::OK);
        assert!(!stats.text().contains("fcm-secret-token-a"));
        assert!(!stats.text().contains("anon-0b7f"));

        // The view is recorded after it was answered, so it is not in its own list.
        t.clock.set(at(2));
        let listing = get(&app, "/audit?limit=2", Some(RIGHT)).await;
        assert_eq!(listing.status, StatusCode::OK);
        let items: Vec<String> = listing.json()["items"].as_array().into_iter().flatten().filter_map(|i| i["action"].as_str().map(str::to_string)).collect();
        assert_eq!(items, ["view_stats", "view_changes"]);
        assert_eq!(actions(&audit_records(&t).await), ["view_audit", "view_changes", "view_stats"]);
    }

    #[tokio::test]
    async fn dispatch_without_configuration_answers_503_with_the_missing_variables() {
        let t = setup(&[("ADMIN_SECRET", SECRET)]);
        let app = build_app(&t, small_limiter());
        let r = send(&app, "POST", "/prefetch/dispatch", &[("authorization", RIGHT)], "").await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(r.json()["missing"], json!(["GITHUB_DISPATCH_TOKEN", "GITHUB_REPO"]));
        assert!(t.http.requests.lock().expect("lock").is_empty());
        let records = audit_records(&t).await;
        assert_eq!(records[0]["details"]["result"], "not_configured");
    }

    #[tokio::test]
    async fn dispatch_calls_github_at_most_once_per_ten_minutes() {
        const URL: &str = "https://api.github.com/repos/example/timetable/actions/workflows/prefetch.yml/dispatches";
        let t = setup(&[
            ("ADMIN_SECRET", SECRET),
            ("GITHUB_DISPATCH_TOKEN", "github_pat_synthetic"),
            ("GITHUB_REPO", "example/timetable"),
        ]);
        t.http.respond(URL, 200, r#"{"workflow_run_id":42,"html_url":"https://github.example/run/42"}"#);
        let app = build_app(&t, small_limiter());
        let post = |app: Router| async move {
            send(&app, "POST", "/prefetch/dispatch", &[("authorization", RIGHT)], "").await
        };

        let ok = post(app.clone()).await;
        assert_eq!(ok.status, StatusCode::OK);
        assert_eq!(ok.json()["result"], "ok");
        assert_eq!(ok.json()["workflowRunId"], 42);
        assert!(!ok.text().contains("github_pat"), "the token is never echoed");
        {
            let requests = t.http.requests.lock().expect("lock");
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url, URL);
            let authorization = requests[0].headers.iter().find(|(name, _)| name == "Authorization").map(|(_, value)| value.as_str());
            assert_eq!(authorization, Some("Bearer github_pat_synthetic"));
        }

        t.clock.set(at(9 * 60));
        let limited = post(app.clone()).await;
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.header("retry-after").as_deref(), Some("60"));
        assert_eq!(t.http.requests.lock().expect("lock").len(), 1, "GitHub not called again");

        t.clock.set(at(11 * 60));
        t.http.respond(URL, 422, r#"{"message":"Workflow does not have workflow_dispatch trigger"}"#);
        let failed = post(app.clone()).await;
        assert_eq!(failed.status, StatusCode::BAD_GATEWAY);
        assert_eq!(failed.json()["githubStatus"], 422);

        // The failed attempt gave the slot back; an older API answers 204 without a body.
        t.clock.set(at(11 * 60 + 1));
        t.http.respond(URL, 204, "");
        let retry = post(app.clone()).await;
        assert_eq!(retry.status, StatusCode::OK);

        let mut records = audit_records(&t).await;
        records.retain(|r| r["action"] == "prefetch_dispatch");
        records.sort_by(|a, b| a["at"].as_str().cmp(&b["at"].as_str()));
        let results: Vec<&str> = records.iter().filter_map(|r| r["details"]["result"].as_str()).collect();
        assert_eq!(results, ["ok", "rate_limited", "github_error", "ok"]);
    }
}

//! Port of routes/status.js: `GET /status[?strict=1]`, the freshness of the timetable data
//! (contract S4). Mounted under `/api` by the caller.
//!
//! The app always gets 200 and reads `isHealthy` for its "data may be old" banner. Monitors
//! (check-status.yml, cron-job.org) pass `?strict=1` and get 503 when the data is stale.
//!
//! The status itself is `cron::get_status`. A process-wide cache of 30 s (outside Vercel, in
//! production only) lives in an `Extension` created by [`router`]: concurrent requests share
//! one read, a failed read is not kept.
use crate::auth_middleware::{error_response, is_production_env};
use crate::cron;
use crate::error::AppError;
use crate::routes::csp_report::not_found;
use crate::state::AppState;
use axum::Router;
use axum::extract::{Extension, RawQuery, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use chrono::{DateTime, Duration, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, PoisonError};

/// The CDN may keep the answer for 30 s; browsers always ask again (the app fetches with
/// `cache: 'no-store'`).
const CACHE_CONTROL: &str = "public, max-age=0, s-maxage=30";

/// How long a self-hosted server keeps the status (see [`cached_status`]).
const PROCESS_CACHE: Duration = Duration::seconds(30);

type SharedStatus = Shared<BoxFuture<'static, Result<Value, String>>>;

/// The process cache of routes/status.js (`cached = { at, promise }`).
#[derive(Default)]
pub struct StatusCache {
    entry: Option<CacheEntry>,
    /// Gives every entry an identity, so that a failure clears only the entry it belongs to.
    last_id: u64,
}

#[derive(Clone)]
struct CacheEntry {
    id: u64,
    at: DateTime<Utc>,
    status: SharedStatus,
}

pub fn router() -> Router<AppState> {
    let cache: Arc<Mutex<StatusCache>> = Arc::new(Mutex::new(StatusCache::default()));
    Router::new()
        .route("/status", get(status_route))
        // Express (non-strict routing) also matches a trailing slash
        .route("/status/", get(status_route))
        // Express has no route for other methods: they end in its 404 page.
        .method_not_allowed_fallback(not_found)
        .layer(Extension(cache))
}

async fn status_route(
    State(state): State<AppState>,
    Extension(cache): Extension<Arc<Mutex<StatusCache>>>,
    RawQuery(query): RawQuery,
) -> Response {
    let strict = is_strict(query.as_deref());
    match cached_status(&state, &cache).await {
        Ok(status) => {
            let healthy = status.get("isHealthy").and_then(Value::as_bool).unwrap_or(false);
            let code = if !healthy && strict { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::OK };
            let mut response = error_response(code, status);
            response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL));
            response
        }
        Err(message) => {
            tracing::error!("Status error: {message}");
            // Firestore unreachable says nothing about the data: never cached.
            let code = if strict { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::INTERNAL_SERVER_ERROR };
            let mut response =
                error_response(code, json!({ "isHealthy": false, "error": "Failed to get status" }));
            response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
    }
}

/// `['1', 'true', 'yes'].includes(String(req.query.strict || '').toLowerCase())`. Express
/// parses the query with qs, where a repeated `strict` is an array that `String()` joins
/// with commas.
fn is_strict(query: Option<&str>) -> bool {
    let value = url::form_urlencoded::parse(query.unwrap_or("").as_bytes())
        .filter(|(key, _)| key == "strict")
        .map(|(_, value)| value.into_owned())
        .collect::<Vec<_>>()
        .join(",");
    matches!(value.to_lowercase().as_str(), "1" | "true" | "yes")
}

/// `cachedStatus()` of routes/status.js. Vercel's CDN keeps the answer itself, and outside
/// production nothing is kept: every request reads. Elsewhere in production the status is
/// kept for [`PROCESS_CACHE`]: concurrent requests share one read, and a failed read is
/// shared by those waiting for it and then dropped.
async fn cached_status(state: &AppState, cache: &Mutex<StatusCache>) -> Result<Value, String> {
    let on_vercel = state.config.var("VERCEL").is_some_and(|v| !v.is_empty());
    if !is_production_env(&state.config) || on_vercel {
        return cron::get_status(state).await.map_err(|e| error_message(&e));
    }

    let now = state.clock.now();
    let entry = {
        let mut slot = lock(cache);
        let fresh = slot.entry.as_ref().filter(|entry| now - entry.at < PROCESS_CACHE).cloned();
        match fresh {
            Some(entry) => entry,
            None => {
                slot.last_id += 1;
                let worker = state.clone();
                let status = async move { cron::get_status(&worker).await.map_err(|e| error_message(&e)) }
                    .boxed()
                    .shared();
                let entry = CacheEntry { id: slot.last_id, at: now, status };
                slot.entry = Some(entry.clone());
                entry
            }
        }
    };

    let result = entry.status.clone().await;
    if result.is_err() {
        let mut slot = lock(cache);
        if slot.entry.as_ref().is_some_and(|current| current.id == entry.id) {
            slot.entry = None;
        }
    }
    result
}

/// The cache is only plain data: a panic of another holder cannot leave it inconsistent.
fn lock(cache: &Mutex<StatusCache>) -> std::sync::MutexGuard<'_, StatusCache> {
    cache.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The text of `error.message` in Node (what `console.error` prints).
fn error_message(error: &AppError) -> String {
    match error {
        AppError::NotFound(m)
        | AppError::BadRequest(m)
        | AppError::Unauthorized(m)
        | AppError::Forbidden(m)
        | AppError::Conflict(m)
        | AppError::TooManyRequests(m)
        | AppError::Upstream(m)
        | AppError::Store(m)
        | AppError::Config(m) => m.clone(),
        AppError::Other(e) => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::TestState;
    use crate::store::{Doc, MemoryStore, Precondition, Query, Store, Write};
    use axum::body::Body;
    use axum::http::{HeaderMap, Method, Request};
    use chrono::{SecondsFormat, TimeZone};
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tower::ServiceExt;

    const CACHED: &str = "public, max-age=0, s-maxage=30";

    /// A store that counts the reads of `get_doc` and can be made to fail like an outage.
    struct ScriptedStore {
        inner: Arc<MemoryStore>,
        reads: AtomicUsize,
        outage: AtomicBool,
    }

    #[async_trait::async_trait]
    impl Store for ScriptedStore {
        async fn get_doc(&self, path: &str) -> crate::error::AppResult<Option<Doc>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.outage.load(Ordering::SeqCst) {
                return Err(AppError::Store("synthetic Firestore outage".into()));
            }
            self.inner.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> crate::error::AppResult<Vec<Doc>> {
            self.inner.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> crate::error::AppResult<usize> {
            self.inner.count(collection, query).await
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> crate::error::AppResult<bool> {
            self.inner.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> crate::error::AppResult<String> {
            self.inner.add(collection, data).await
        }
    }

    fn config(vars: &[(&str, &str)]) -> Config {
        Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 17, 10, 0, 0).unwrap()
    }

    /// The state with the store replaced by a [`ScriptedStore`] (the handle is returned too).
    fn scripted(vars: &[(&str, &str)]) -> (TestState, AppState, Arc<ScriptedStore>) {
        let ts = TestState::new(config(vars), now());
        let store = Arc::new(ScriptedStore {
            inner: ts.store.clone(),
            reads: AtomicUsize::new(0),
            outage: AtomicBool::new(false),
        });
        let mut state = ts.state.clone();
        state.store = store.clone();
        (ts, state, store)
    }

    fn app(state: &AppState) -> Router {
        router().with_state(state.clone())
    }

    async fn seed_health(store: &MemoryStore, last_success: DateTime<Utc>, last_status: &str) {
        let data = json!({
            "lastSuccessAt": last_success.to_rfc3339_opts(SecondsFormat::Millis, true),
            "lastStatus": last_status,
        });
        store.set("system/health", data).await.expect("seed");
    }

    async fn call(router: &Router, method: Method, uri: &str) -> (StatusCode, HeaderMap, Value) {
        let request = Request::builder().method(method).uri(uri).body(Body::empty()).expect("request");
        let response = router.clone().oneshot(request).await.expect("router is infallible");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.expect("body").to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
        (status, headers, body)
    }

    async fn get(router: &Router, uri: &str) -> (StatusCode, HeaderMap, Value) {
        call(router, Method::GET, uri).await
    }

    #[tokio::test]
    async fn stale_data_is_200_for_the_app_and_503_for_monitors() {
        let (ts, state, _) = scripted(&[]);
        seed_health(&ts.store, now() - Duration::hours(13), "network").await;
        let app = app(&state);

        let (status, _, body) = get(&app, "/status").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["isHealthy"], false);
        assert!(body["dataAgeMin"].as_i64().expect("age") >= 13 * 60);
        assert_eq!(get(&app, "/status?strict=1").await.0, StatusCode::SERVICE_UNAVAILABLE);

        seed_health(&ts.store, now() - Duration::minutes(5), "ok").await;
        let (status, _, body) = get(&app, "/status?strict=1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["isHealthy"], true);
    }

    #[tokio::test]
    async fn strict_accepts_1_true_and_yes_in_any_case() {
        let (ts, state, _) = scripted(&[]);
        seed_health(&ts.store, now() - Duration::hours(13), "network").await;
        let app = app(&state);
        for uri in ["/status?strict=1", "/status?strict=TRUE", "/status?strict=Yes", "/status?x=1&strict=true"] {
            assert_eq!(get(&app, uri).await.0, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        }
        for uri in ["/status", "/status?strict=0", "/status?strict", "/status?strict=no", "/status?strict=1&strict=0"] {
            assert_eq!(get(&app, uri).await.0, StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn cache_control_is_30s_for_the_cdn_and_errors_are_not_cached() {
        let (ts, state, store) = scripted(&[]);
        seed_health(&ts.store, now() - Duration::minutes(5), "ok").await;
        let app = app(&state);
        let (_, headers, _) = get(&app, "/status").await;
        assert_eq!(headers[header::CACHE_CONTROL], CACHED);
        let (_, headers, _) = get(&app, "/status?strict=1").await;
        assert_eq!(headers[header::CACHE_CONTROL], CACHED);

        seed_health(&ts.store, now() - Duration::hours(13), "network").await;
        let (status, headers, _) = get(&app, "/status?strict=1").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers[header::CACHE_CONTROL], CACHED, "a stale answer is as true 30 s later");

        // Firestore unreachable: not a fact worth keeping for anyone.
        store.outage.store(true, Ordering::SeqCst);
        for (uri, code) in [("/status", StatusCode::INTERNAL_SERVER_ERROR), ("/status?strict=1", StatusCode::SERVICE_UNAVAILABLE)] {
            let (status, headers, body) = get(&app, uri).await;
            assert_eq!(status, code, "{uri}");
            assert_eq!(headers[header::CACHE_CONTROL], "no-store", "{uri}");
            assert_eq!(body, json!({ "isHealthy": false, "error": "Failed to get status" }), "{uri}");
        }
    }

    #[tokio::test]
    async fn production_keeps_the_status_for_30_seconds_and_errors_not() {
        let (ts, state, store) = scripted(&[("NODE_ENV", "production")]);
        seed_health(&ts.store, now() - Duration::minutes(5), "ok").await;
        let app = app(&state);

        for _ in 0..5 {
            assert_eq!(get(&app, "/status").await.0, StatusCode::OK);
        }
        assert_eq!(store.reads.load(Ordering::SeqCst), 2, "one get_status (health + legacy) for five requests");

        // the HTTP code still follows ?strict=1, from the same cached status
        seed_health(&ts.store, now() - Duration::hours(13), "network").await;
        assert_eq!(get(&app, "/status?strict=1").await.0, StatusCode::OK, "the cached answer (at most 30 s old)");
        assert_eq!(store.reads.load(Ordering::SeqCst), 2);

        // 31 s later it is read again
        ts.clock.set(now() + Duration::seconds(31));
        let (_, _, body) = get(&app, "/status").await;
        assert_eq!(body["isHealthy"], false);
        assert_eq!(store.reads.load(Ordering::SeqCst), 4);

        // an error is never kept
        ts.clock.set(now() + Duration::seconds(90));
        store.outage.store(true, Ordering::SeqCst);
        assert_eq!(get(&app, "/status").await.0, StatusCode::INTERNAL_SERVER_ERROR);
        store.outage.store(false, Ordering::SeqCst);
        assert_eq!(get(&app, "/status").await.0, StatusCode::OK, "read again after the failure");
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_read() {
        let (ts, state, store) = scripted(&[("NODE_ENV", "production")]);
        seed_health(&ts.store, now() - Duration::minutes(5), "ok").await;
        let app = app(&state);
        let answers = futures::future::join_all((0..4).map(|_| get(&app, "/status"))).await;
        assert!(answers.iter().all(|(status, _, _)| *status == StatusCode::OK));
        assert_eq!(store.reads.load(Ordering::SeqCst), 2, "one get_status for concurrent requests");
    }

    #[tokio::test]
    async fn vercel_and_development_read_on_every_request() {
        for vars in [&[("NODE_ENV", "production"), ("VERCEL", "1")][..], &[("NODE_ENV", "development")][..]] {
            let (ts, state, store) = scripted(vars);
            seed_health(&ts.store, now() - Duration::minutes(5), "ok").await;
            let app = app(&state);
            for _ in 0..2 {
                assert_eq!(get(&app, "/status").await.0, StatusCode::OK);
            }
            assert_eq!(store.reads.load(Ordering::SeqCst), 4, "{vars:?}");
        }
    }

    #[tokio::test]
    async fn trailing_slash_is_the_same_route() {
        let (ts, state, _) = scripted(&[]);
        seed_health(&ts.store, now() - Duration::minutes(5), "ok").await;
        let (status, _, body) = get(&app(&state), "/status/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["isHealthy"], true);
    }

    #[tokio::test]
    async fn other_methods_get_the_express_404() {
        let (_ts, state, _) = scripted(&[]);
        let (status, _, body) = call(&app(&state), Method::PUT, "/status").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.to_string().contains("Cannot PUT /status"), "{body}");
    }
}

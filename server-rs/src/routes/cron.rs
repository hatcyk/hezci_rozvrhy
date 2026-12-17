//! Port of routes/cron.js: the endpoints an external scheduler calls (GitHub Actions,
//! cron-job.org) with `Authorization: Bearer <CRON_SECRET>`. Mounted under `/api/cron`.
//!
//! Every job is recorded in `runs` with trigger `http` (contract S4):
//! - `GET /prefetch`: a prefetch in the background; 200 at once, 409 when one already runs,
//!   501 on Vercel (no `waitUntil` here, so a serverless function would freeze the run).
//! - `GET /lesson-reminders`: 200 with the result within the budget (`REMINDER_HTTP_BUDGET_MS`,
//!   25 s), otherwise 202 while the job keeps running in its task.
//! - `GET /process-notifications`: pending change notifications, answered when done.
//! - `GET /cleanup`: prunes old notifications, changes, runs and audit records.
//!
//! The guard is the `CronAuth` extractor, the first parameter of every handler.

use crate::admin::{AUDIT_KEEP_DAYS, cleanup_old_audit};
use crate::auth_middleware::{CronAuth, error_response};
use crate::cron::{
    CleanupOutcome, PrefetchOutcome, cleanup_old_runs, failed_cleanup, run_job, trigger_manual_prefetch,
};
use crate::error::{AppError, AppResult};
use crate::fcm;
use crate::lesson_reminder::send_lesson_reminders;
use crate::notification_tracker::cleanup_old_notifications;
use crate::routes::csp_report::not_found;
use crate::schedule_calculator::int_from_env;
use crate::state::AppState;
use crate::timezone_manager::{DEFAULT_PATTERN, format_prague_time};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;
use tokio::task::JoinError;
use tracing::{error, info, warn};

const KEEP_NOTIFICATION_DAYS: i64 = 7;
const KEEP_CHANGE_DAYS: i64 = 2;
const KEEP_RUN_DAYS: i64 = 30;

/// cron-job.org gives up after 30 s and disables a job after more than 25 failures, so the
/// reminder route answers by this budget even if sending is still in progress (it keeps
/// running; the claims stop any double send). Overridden by `REMINDER_HTTP_BUDGET_MS`.
const DEFAULT_REMINDER_BUDGET_MS: i64 = 25_000;

const SERVERLESS_PREFETCH_ERROR: &str = "Prefetch cannot run inside a serverless function; start the prefetch.yml workflow (workflow_dispatch) instead";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/prefetch", get(prefetch))
        // Express (non-strict routing) also matches a trailing slash
        .route("/prefetch/", get(prefetch))
        .route("/lesson-reminders", get(lesson_reminders))
        .route("/lesson-reminders/", get(lesson_reminders))
        .route("/process-notifications", get(process_notifications))
        .route("/process-notifications/", get(process_notifications))
        .route("/cleanup", get(cleanup))
        .route("/cleanup/", get(cleanup))
        // Express has no route for other methods: they end in its 404 page.
        .method_not_allowed_fallback(not_found)
}

/// Result of [`run_with_budget`].
#[derive(Debug)]
pub enum Budget<T> {
    /// The job finished within the budget.
    Finished(T),
    /// Still running; the job goes on in its own task.
    Pending,
}

/// Runs the job (`make_job()`) in the background and waits at most `budget` for it
/// (`withBudget` of routes/cron.js). Giving up does not cancel the job: dropping the join
/// handle only detaches it. `Err` only when the job panicked or was cancelled.
///
/// The job is driven by `Handle::block_on` on a blocking thread, not by `tokio::spawn`: the
/// reminder future does not pass the `Send` check of `tokio::spawn` (a higher-ranked closure
/// in `lesson_reminder::map_with_concurrency`), and `block_on` does not need `Send`.
pub async fn run_with_budget<T, F, Fut>(make_job: F, budget: Duration) -> Result<Budget<T>, JoinError>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T>,
    T: Send + 'static,
{
    let runtime = tokio::runtime::Handle::current();
    let mut task = tokio::task::spawn_blocking(move || runtime.block_on(make_job()));
    match tokio::time::timeout(budget, &mut task).await {
        Ok(joined) => joined.map(Budget::Finished),
        Err(_elapsed) => Ok(Budget::Pending),
    }
}

/// `{ ...body, timestamp, pragueTime }`: the real UTC instant (ISO with milliseconds, as
/// `toISOString`) and the Prague wall-clock time, both of the clock's now.
fn with_times(mut body: Value, now: DateTime<Utc>) -> Value {
    if let Value::Object(map) = &mut body {
        map.insert("timestamp".into(), json!(now.to_rfc3339_opts(SecondsFormat::Millis, true)));
        map.insert("pragueTime".into(), json!(format_prague_time(now, DEFAULT_PATTERN)));
    }
    body
}

/// Copies the fields of `counts` into `body` (the JS object spread).
fn merge_counts(body: &mut Value, counts: &Value) {
    if let (Some(target), Some(source)) = (body.as_object_mut(), counts.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
}

/// `error.message` of the Node error: the text without the variant prefix.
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

/// JS truthiness of a JSON value.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `result.key || 0`
fn or_zero(result: &Value, key: &str) -> Value {
    match result.get(key) {
        Some(value) if is_truthy(value) => value.clone(),
        _ => json!(0),
    }
}

/// `counts` of the reminders run: `sent`, `users`, `skipped`, `failed` and `reason` when set.
fn reminder_counts(result: &Value) -> Value {
    let mut counts = json!({
        "sent": or_zero(result, "sent"),
        "users": or_zero(result, "users"),
        "skipped": or_zero(result, "skipped"),
        "failed": or_zero(result, "failed"),
    });
    if let Some(reason) = result.get("reason").filter(|r| is_truthy(r)) {
        counts["reason"] = reason.clone();
    }
    counts
}

/// The `cleanup` outcome of the audit helper (`{deleted, errors, error?}` as JSON).
fn audit_outcome(audit: &Value) -> CleanupOutcome {
    CleanupOutcome {
        deleted: audit["deleted"].as_u64().map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX)),
        errors: audit["errors"].as_u64().map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX)),
        error: audit["error"].as_str().map(str::to_string),
    }
}

/// GET /prefetch
async fn prefetch(_: CronAuth, State(state): State<AppState>) -> Response {
    info!("⏰ Cron: Prefetch triggered");
    let now = state.clock.now();

    // `process.env.VERCEL && !waitUntil`: the variable is truthy (non-empty) and there is no waitUntil.
    if state.config.var("VERCEL").is_some_and(|v| !v.is_empty()) {
        return error_response(
            StatusCode::NOT_IMPLEMENTED,
            with_times(json!({ "error": SERVERLESS_PREFETCH_ERROR }), now),
        );
    }
    match start_prefetch(&state).await {
        PrefetchStart::Started => error_response(
            StatusCode::OK,
            with_times(json!({ "success": true, "message": "Prefetch started" }), now),
        ),
        // It used to answer "Prefetch started" although the run was skipped.
        PrefetchStart::AlreadyRunning => error_response(
            StatusCode::CONFLICT,
            with_times(
                json!({ "success": false, "skipped": true, "message": "Prefetch already running" }),
                now,
            ),
        ),
    }
}

enum PrefetchStart {
    Started,
    AlreadyRunning,
}

/// Starts `triggerManualPrefetch({ trigger: 'http' })` without waiting for it.
///
/// `trigger_manual_prefetch` takes the process-wide running flag before its first await,
/// so one poll of the future tells whether this run got the flag: `Ready(None)` means
/// another run holds it, `Pending` means this one does and keeps going in its own task.
/// (A plain `is_prefetch_running()` check before spawning would leave a gap.)
async fn start_prefetch(state: &AppState) -> PrefetchStart {
    let owned = state.clone();
    let mut run: Pin<Box<dyn Future<Output = AppResult<Option<PrefetchOutcome>>> + Send>> =
        Box::pin(async move { trigger_manual_prefetch(&owned, "http").await });
    let first = poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx))).await;
    match first {
        Poll::Ready(Ok(None)) => PrefetchStart::AlreadyRunning,
        // Finished during the first poll (nothing to wait for).
        Poll::Ready(Ok(Some(_))) => PrefetchStart::Started,
        Poll::Ready(Err(e)) => {
            error!("Cron prefetch error: {}", error_message(&e));
            PrefetchStart::Started
        }
        Poll::Pending => {
            tokio::spawn(async move {
                if let Err(e) = run.await {
                    error!("Cron prefetch error: {}", error_message(&e));
                }
            });
            PrefetchStart::Started
        }
    }
}

/// The reminder job: `runJob('reminders', ...)` with the reminder result and its counts.
async fn reminders_job(state: AppState) -> AppResult<Value> {
    let st = &state;
    let outcome = run_job(st, "reminders", "http", || async move {
        let result = send_lesson_reminders(st).await?;
        let counts = reminder_counts(&result);
        Ok(json!({ "result": result, "counts": counts }))
    })
    .await;
    if let Err(e) = &outcome {
        error!("Cron lesson reminders error: {}", error_message(e));
    }
    outcome
}

/// GET /lesson-reminders: 200 with the result when done within the budget, otherwise 202.
async fn lesson_reminders(_: CronAuth, State(state): State<AppState>) -> Response {
    let budget_ms = int_from_env(&state.config, "REMINDER_HTTP_BUDGET_MS", DEFAULT_REMINDER_BUDGET_MS);
    let budget = Duration::from_millis(u64::try_from(budget_ms).unwrap_or(0));

    let now = state.clock.now();
    let job_state = state.clone();
    let outcome = run_with_budget(move || reminders_job(job_state), budget).await;
    match outcome {
        Ok(Budget::Finished(Ok(outcome))) => error_response(
            StatusCode::OK,
            with_times(json!({ "success": true, "result": outcome["result"].clone() }), now),
        ),
        Ok(Budget::Finished(Err(e))) => {
            error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": error_message(&e) }))
        }
        Ok(Budget::Pending) => {
            warn!("⏳ Lesson reminders still running after {budget_ms} ms - answering early");
            error_response(StatusCode::ACCEPTED, with_times(json!({ "success": true, "pending": true }), now))
        }
        Err(join_error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": join_error.to_string() })),
    }
}

/// GET /process-notifications: sends the notifications of the pending changes.
async fn process_notifications(_: CronAuth, State(state): State<AppState>) -> Response {
    info!("⏰ Cron: Process notifications triggered");
    let st = &state;
    let outcome = run_job(st, "notify", "http", || async move {
        let r = fcm::process_pending_changes(st.store.as_ref(), st.messaging.as_ref(), st.clock.as_ref()).await?;
        Ok(json!({
            "result": { "processedCount": r.processed_count, "sentCount": r.sent_count },
            "counts": { "processed": r.processed_count, "sent": r.sent_count },
        }))
    })
    .await;
    let now = state.clock.now();
    match outcome {
        Ok(outcome) => {
            let processed = outcome["result"]["processedCount"].as_u64().unwrap_or(0);
            let sent = outcome["result"]["sentCount"].as_u64().unwrap_or(0);
            info!("✅ Notifications processed: {processed} changes, {sent} sent");
            error_response(
                StatusCode::OK,
                with_times(
                    json!({ "success": true, "processedCount": processed, "sentCount": sent }),
                    now,
                ),
            )
        }
        Err(e) => {
            error!("Cron process-notifications error: {}", error_message(&e));
            error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": error_message(&e) }))
        }
    }
}

/// GET /cleanup: prunes old records. The helpers log and report their own errors, so a
/// failed step only marks the run as 'error' (`failedCleanup`); the response stays 200.
async fn cleanup(_: CronAuth, State(state): State<AppState>) -> Response {
    info!("⏰ Cron: Cleanup triggered");
    let st = &state;
    let outcome = run_job(st, "cleanup", "http", || async move {
        let notifications =
            cleanup_old_notifications(st.store.as_ref(), st.clock.as_ref(), KEEP_NOTIFICATION_DAYS).await;
        let changes = fcm::cleanup_old_changes(st.store.as_ref(), st.clock.as_ref(), KEEP_CHANGE_DAYS).await;
        let runs = cleanup_old_runs(st, KEEP_RUN_DAYS).await;
        let audit = cleanup_old_audit(st, AUDIT_KEEP_DAYS).await;

        let results = [
            CleanupOutcome {
                deleted: notifications.deleted,
                errors: notifications.errors,
                error: notifications.error.clone(),
            },
            CleanupOutcome {
                deleted: changes.deleted,
                errors: changes.errors,
                error: changes.error.clone(),
            },
            runs.clone(),
            audit_outcome(&audit),
        ];
        let mut outcome = failed_cleanup(&results);
        outcome["counts"] = json!({
            "notificationsDeleted": notifications.deleted,
            "changesDeleted": changes.deleted,
            "runsDeleted": runs.deleted,
            "auditDeleted": audit["deleted"].as_u64().unwrap_or(0),
        });
        Ok(outcome)
    })
    .await;
    let now = state.clock.now();
    match outcome {
        Ok(outcome) => {
            let mut body = json!({ "success": true });
            merge_counts(&mut body, &outcome["counts"]);
            error_response(StatusCode::OK, with_times(body, now))
        }
        Err(e) => {
            error!("Cron cleanup error: {}", error_message(&e));
            error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": error_message(&e) }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::cron::is_prefetch_running;
    use crate::error::AppResult;
    use crate::ports::{HttpFetch, HttpRequest as PortRequest, HttpResponse};
    use crate::state::TestState;
    use crate::store::{Doc, MemoryStore, Precondition, Query, Store, Write};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use chrono::TimeZone;
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tower::ServiceExt;

    const SECRET: &str = "tajemstvi-planovace";

    /// The process-wide prefetch flag is shared by the tests that start a prefetch.
    static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 17, 10, 0, 0).unwrap()
    }

    /// Test state with `CRON_SECRET` and the given variables.
    fn build(vars: &[(&str, &str)]) -> TestState {
        let mut raw: HashMap<String, String> = HashMap::new();
        raw.insert("CRON_SECRET".into(), SECRET.into());
        raw.extend(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        TestState::new(Config::from_map(raw), now())
    }

    fn app(state: &AppState) -> Router {
        router().with_state(state.clone())
    }

    /// Sends one request; `secret` goes into `Authorization: Bearer`.
    async fn call(app: &Router, method: &str, uri: &str, secret: Option<&str>) -> (StatusCode, String) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(secret) = secret {
            request = request.header("authorization", format!("Bearer {secret}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).expect("valid request"))
            .await
            .expect("router is infallible");
        let status = response.status();
        let bytes = response.into_body().collect().await.expect("body").to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn call_json(app: &Router, uri: &str) -> (StatusCode, Value) {
        let (status, text) = call(app, "GET", uri, Some(SECRET)).await;
        (status, serde_json::from_str(&text).expect("JSON body"))
    }

    /// Data of the first `runs` document of `job` (polls: the jobs run in their own tasks).
    async fn wait_for_run(store: &MemoryStore, job: &str) -> Value {
        for _ in 0..3000 {
            let found = store
                .dump()
                .into_iter()
                .find(|(path, data)| path.starts_with("runs/") && data["job"] == job);
            if let Some((_, data)) = found {
                return data;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no {job} run was recorded");
    }

    async fn wait_until_idle() {
        for _ in 0..400 {
            if !is_prefetch_running() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the prefetch is still running");
    }

    fn run_count(store: &MemoryStore, job: &str) -> usize {
        store
            .dump()
            .iter()
            .filter(|(path, data)| path.starts_with("runs/") && data["job"] == job)
            .count()
    }

    /// Store whose `list` always fails (an outage of the queries; writes still work).
    struct ListOutage(Arc<MemoryStore>);

    #[async_trait]
    impl Store for ListOutage {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            self.0.get_doc(path).await
        }
        async fn list(&self, _collection: &str, _query: Query) -> AppResult<Vec<Doc>> {
            Err(AppError::Store("synthetic Firestore outage".into()))
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.0.count(collection, query).await
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
            self.0.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.0.add(collection, data).await
        }
    }

    /// Store whose `list` takes 300 ms (a slow Firestore); everything else is the memory store.
    struct SlowList(Arc<MemoryStore>);

    #[async_trait]
    impl Store for SlowList {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            self.0.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
            tokio::time::sleep(Duration::from_millis(300)).await;
            self.0.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.0.count(collection, query).await
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
            self.0.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.0.add(collection, data).await
        }
    }

    /// HTTP that holds every request until the gate opens, then fails it (a slow Bakaláři).
    struct Gate(tokio::sync::watch::Receiver<bool>);

    #[async_trait]
    impl HttpFetch for Gate {
        async fn send(&self, _request: PortRequest) -> AppResult<HttpResponse> {
            let mut gate = self.0.clone();
            let _ = gate.wait_for(|open| *open).await;
            // A rejected login: the run ends without retries.
            Ok(HttpResponse { status: 401, headers: HashMap::new(), body: String::new() })
        }
    }

    const CREDENTIALS: [(&str, &str); 2] = [("BAKALARI_USERNAME", "syntheticky-uzivatel"), ("BAKALARI_PASSWORD", "x")];

    #[tokio::test]
    async fn every_route_needs_the_cron_secret_and_runs_nothing_without_it() {
        let _lock = TEST_LOCK.lock().await;
        let ts = build(&[]);
        let app = app(&ts.state);
        for path in ["/prefetch", "/lesson-reminders", "/process-notifications", "/cleanup"] {
            let (status, text) = call(&app, "GET", path, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(text, r#"{"error":"Unauthorized"}"#, "{path}");
            let (status, _) = call(&app, "GET", &format!("{path}?x=1"), Some("spatne")).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
        assert!(ts.store.dump().is_empty(), "no run recorded without the secret");
        assert!(!is_prefetch_running());
    }

    #[tokio::test]
    async fn other_methods_get_the_express_404_page() {
        let ts = build(&[]);
        let app = app(&ts.state);
        let (status, text) = call(&app, "POST", "/prefetch", Some(SECRET)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(text.contains("Cannot POST /prefetch"), "{text}");
    }

    #[tokio::test]
    async fn trailing_slash_variants_are_served() {
        let ts = build(&[]);
        let app = app(&ts.state);
        let (status, body) = call_json(&app, "/cleanup/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], json!(true));
    }

    #[tokio::test]
    async fn prefetch_answers_at_once_and_the_run_is_recorded_over_http() {
        let _lock = TEST_LOCK.lock().await;
        // No credentials: the run ends at once with 'login_failed', without network.
        let ts = build(&[]);
        let app = app(&ts.state);
        let (status, body) = call_json(&app, "/prefetch").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], json!(true));
        assert_eq!(body["message"], json!("Prefetch started"));
        // The real UTC instant, and the Prague wall-clock time separately (Prague = UTC+1 in December).
        assert_eq!(body["timestamp"], json!("2026-12-17T10:00:00.000Z"));
        assert_eq!(body["pragueTime"], json!("2026-12-17 11:00:00"));

        let run = wait_for_run(&ts.store, "prefetch").await;
        assert_eq!(run["trigger"], json!("http"));
        assert_eq!(run["status"], json!("login_failed"));
        wait_until_idle().await;
    }

    #[tokio::test]
    async fn prefetch_while_running_answers_409_and_starts_nothing() {
        let _lock = TEST_LOCK.lock().await;
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
        let mut ts = build(&CREDENTIALS);
        ts.state.http = Arc::new(Gate(gate_rx));
        let app = app(&ts.state);

        let (status, body) = call_json(&app, "/prefetch").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["message"], json!("Prefetch started"));
        assert!(is_prefetch_running(), "the first run holds the flag while it waits");

        let (status, body) = call_json(&app, "/prefetch").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["success"], json!(false));
        assert_eq!(body["skipped"], json!(true));
        assert_eq!(body["message"], json!("Prefetch already running"));
        assert_eq!(body["pragueTime"], json!("2026-12-17 11:00:00"));

        gate_tx.send_replace(true);
        let run = wait_for_run(&ts.store, "prefetch").await;
        assert_eq!(run["trigger"], json!("http"));
        wait_until_idle().await;
        assert_eq!(run_count(&ts.store, "prefetch"), 1, "the refused call recorded nothing");
    }

    #[tokio::test]
    async fn prefetch_on_vercel_without_waituntil_is_refused() {
        let _lock = TEST_LOCK.lock().await;
        let ts = build(&[("VERCEL", "1")]);
        let app = app(&ts.state);
        let (status, body) = call_json(&app, "/prefetch").await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert!(body["error"].as_str().is_some_and(|e| e.contains("prefetch.yml")), "{body}");
        assert_eq!(body["timestamp"], json!("2026-12-17T10:00:00.000Z"));
        assert!(!is_prefetch_running());
        assert_eq!(run_count(&ts.store, "prefetch"), 0, "nothing started");
    }

    #[tokio::test]
    async fn lesson_reminders_answer_with_the_result_within_the_budget() {
        let ts = build(&[]);
        let app = app(&ts.state);
        let (status, body) = call_json(&app, "/lesson-reminders").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], json!(true));
        assert!(body["result"].is_object(), "{body}");
        assert_eq!(body["result"]["sent"], json!(0), "{body}");

        let run = wait_for_run(&ts.store, "reminders").await;
        assert_eq!(run["trigger"], json!("http"));
        assert_eq!(run["status"], json!("ok"));
        assert_eq!(run["counts"]["sent"], json!(0));
    }

    #[tokio::test]
    async fn lesson_reminders_answer_202_when_the_budget_is_used_up_and_the_job_goes_on() {
        // 07:55 Prague: the lesson at 8:00 is in its reminder window, so the slow store is read.
        // The 20 ms budget runs out long before the 300 ms read ends.
        let mut ts = build(&[("REMINDER_HTTP_BUDGET_MS", "20")]);
        ts.clock.set(Utc.with_ymd_and_hms(2026, 12, 17, 6, 55, 0).unwrap());
        ts.state.store = Arc::new(SlowList(ts.store.clone()));
        let app = app(&ts.state);
        let (status, body) = call_json(&app, "/lesson-reminders").await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["success"], json!(true));
        assert_eq!(body["pending"], json!(true));
        assert_eq!(body["timestamp"], json!("2026-12-17T06:55:00.000Z"));
        assert!(body.get("result").is_none());

        // The job was not cancelled: it still records its run.
        let run = wait_for_run(&ts.store, "reminders").await;
        assert_eq!(run["trigger"], json!("http"));
    }

    #[tokio::test]
    async fn lesson_reminders_fail_with_500_when_the_job_fails() {
        // 07:55 Prague: the lesson at 8:00 is inside its reminder window, so the users are read.
        let mut ts = build(&[]);
        ts.clock.set(Utc.with_ymd_and_hms(2026, 12, 17, 6, 55, 0).unwrap());
        ts.state.store = Arc::new(ListOutage(ts.store.clone()));
        let app = app(&ts.state);
        let (status, body) = call_json(&app, "/lesson-reminders").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body["error"].is_string(), "{body}");
        let run = wait_for_run(&ts.store, "reminders").await;
        assert_eq!(run["status"], json!("error"));
    }

    #[tokio::test]
    async fn process_notifications_reports_the_counts_and_records_the_run() {
        let ts = build(&[]);
        let app = app(&ts.state);
        let (status, body) = call_json(&app, "/process-notifications").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], json!(true));
        assert_eq!(body["processedCount"], json!(0));
        assert_eq!(body["sentCount"], json!(0));
        assert_eq!(body["timestamp"], json!("2026-12-17T10:00:00.000Z"));
        assert_eq!(body["pragueTime"], json!("2026-12-17 11:00:00"));

        let run = wait_for_run(&ts.store, "notify").await;
        assert_eq!(run["trigger"], json!("http"));
        assert_eq!(run["status"], json!("ok"));
    }

    #[tokio::test]
    async fn cleanup_deletes_old_runs_and_records_its_own_run() {
        let ts = build(&[]);
        ts.store
            .add("runs", json!({ "job": "notify", "startedAt": "2020-01-01T00:00:00.000Z" }))
            .await
            .expect("seed");
        let app = app(&ts.state);
        let (status, body) = call_json(&app, "/cleanup").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], json!(true));
        assert_eq!(body["runsDeleted"], json!(1));
        assert_eq!(body["notificationsDeleted"], json!(0));
        assert_eq!(body["changesDeleted"], json!(0));
        assert_eq!(body["auditDeleted"], json!(0));
        assert!(body.get("status").is_none(), "the outcome is not in the response: {body}");

        assert_eq!(run_count(&ts.store, "notify"), 0, "the old run is gone");
        let run = wait_for_run(&ts.store, "cleanup").await;
        assert_eq!(run["trigger"], json!("http"));
        assert_eq!(run["status"], json!("ok"));
    }

    #[tokio::test]
    async fn a_failed_cleanup_step_marks_the_run_as_error_and_still_answers_200() {
        let mut ts = build(&[]);
        ts.state.store = Arc::new(ListOutage(ts.store.clone()));
        let app = app(&ts.state);
        let (status, body) = call_json(&app, "/cleanup").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["runsDeleted"], json!(0));
        let run = wait_for_run(&ts.store, "cleanup").await;
        assert_eq!(run["status"], json!("error"));
        assert!(run["error"].as_str().is_some_and(|e| !e.is_empty()), "{run}");
    }

    #[tokio::test]
    async fn run_with_budget_returns_the_result_of_a_job_that_finishes_in_time() {
        let outcome = run_with_budget(|| async { 5 }, Duration::from_secs(5)).await.expect("no panic");
        assert!(matches!(outcome, Budget::Finished(5)));
    }

    #[tokio::test]
    async fn run_with_budget_gives_up_on_a_slow_job_but_lets_it_finish() {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = done.clone();
        let outcome = run_with_budget(
            move || async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                7
            },
            Duration::from_millis(20),
        )
        .await
        .expect("no panic");
        assert!(matches!(outcome, Budget::Pending));
        assert!(!done.load(std::sync::atomic::Ordering::SeqCst));

        // The detached job still completes.
        for _ in 0..200 {
            if done.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the job was cancelled");
    }

    #[tokio::test]
    async fn run_with_budget_reports_a_panicking_job_as_an_error() {
        let outcome = run_with_budget(|| async { panic!("boom") }, Duration::from_secs(5)).await;
        assert!(outcome.is_err());
    }
}

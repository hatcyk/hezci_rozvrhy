//! Job runner bookkeeping (contract S4) and the in-process prefetch runner.
//! Port of `backend/cron.js`.
//!
//! Scheduling lives outside (GitHub Actions / cron-job.org / host crontab).
//! Every job - prefetch, notify, reminders, cleanup - records one `runs/{auto}`
//! document, and prefetch also maintains `system/health`, which /api/status
//! turns into "how old is the data".
//!
//! Bookkeeping is best effort: a store failure while logging must never fail
//! the job itself.

use crate::error::{AppError, AppResult, app_error_message, thrown_error_text};
use crate::fcm;
use crate::js_compat::js_slice;
use crate::prefetch::{self, PrefetchOptions, RunStatus};
use crate::state::AppState;
use crate::store::{self, Op, Precondition, Query, Write};
use crate::timezone_manager::get_prague_time_info;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::future::Future;
use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{error, info};

const RUNS_COLLECTION: &str = "runs";
const HEALTH_PATH: &str = "system/health";
const LEGACY_STATUS_PATH: &str = "system/prefetchStatus";

/// Statuses a run document can have. 'partial': the prefetch ran, but too many
/// timetables were not refreshed (see runStatus in prefetch.js). Like every
/// status but 'ok' it leaves lastSuccessAt where it was.
pub const RUN_STATUSES: [&str; 7] = [
    "ok",
    "partial",
    "guard_no_definitions",
    "guard_no_lessons",
    "login_failed",
    "network",
    "error",
];

/// /api/status: data counts as fresh when the last successful prefetch is
/// younger than this. School day 6-18 h Prague time is when changes matter.
pub const MAX_AGE_SCHOOL_HOURS_MIN: i64 = 120;
pub const MAX_AGE_OTHERWISE_MIN: i64 = 12 * 60;

const MAX_ERROR_LENGTH: usize = 500;
/// Read-modify-write attempts on `system/health`.
const HEALTH_ATTEMPTS: usize = store::CONTENTION_ATTEMPTS;
/// Rows deleted per batch by the cleanup (Firestore batch limit).
const CLEANUP_CHUNK: usize = 500;
const NETWORK_MARKERS: [&str; 8] = [
    "timeout",
    "econnrefused",
    "econnreset",
    "enotfound",
    "etimedout",
    "eai_again",
    "socket hang up",
    "network",
];
const TRIGGERS: [&str; 5] = ["schedule", "dispatch", "manual", "cron", "http"];

/// `prefetchCounts` and `triggerManualPrefetch` share this flag: `true` while an
/// in-process prefetch runs. It is process-wide, like the module variable in JS.
static IS_RUNNING: AtomicBool = AtomicBool::new(false);

// ───────────────────────────────────────────────────────────────────────────
// Small JavaScript-compatible helpers
// ───────────────────────────────────────────────────────────────────────────

/// JavaScript truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `obj.key` for an optional object (`undefined` when missing).
fn field<'a>(obj: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    obj.and_then(|o| o.get(key))
}

/// `a || b || ... || null`: the first truthy candidate, otherwise null.
fn pick(candidates: &[Option<&Value>]) -> Value {
    candidates
        .iter()
        .flatten()
        .find(|v| truthy(v))
        .map_or(Value::Null, |v| (*v).clone())
}

/// `Number(value) || 0` (NaN becomes 0).
fn js_number(value: Option<&Value>) -> f64 {
    let number = match value {
        None | Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => {
            let text = s.trim();
            if text.is_empty() {
                0.0
            } else {
                text.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Some(_) => f64::NAN,
    };
    if number.is_nan() { 0.0 } else { number }
}

/// A count as JSON: an integer when it is whole.
fn number_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

/// `String(value || '')` of an optional JSON value.
fn js_text(value: Option<&Value>) -> String {
    match value {
        Some(v) if truthy(v) => match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        },
        _ => String::new(),
    }
}

/// ISO 8601 with milliseconds and `Z`, like JavaScript `toISOString()`.
fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A stored instant: a `{"$timestamp"}` value or an ISO string (`Date.parse`).
fn parse_instant(value: &Value) -> Option<DateTime<Utc>> {
    store::as_ts(value).or_else(|| {
        value
            .as_str()
            .and_then(crate::js_date::parse)
            .and_then(DateTime::from_timestamp_millis)
    })
}

fn parse_status(text: &str) -> Option<RunStatus> {
    match text {
        "ok" => Some(RunStatus::Ok),
        "partial" => Some(RunStatus::Partial),
        "guard_no_definitions" => Some(RunStatus::GuardNoDefinitions),
        "guard_no_lessons" => Some(RunStatus::GuardNoLessons),
        "login_failed" => Some(RunStatus::LoginFailed),
        "network" => Some(RunStatus::Network),
        "error" => Some(RunStatus::Error),
        _ => None,
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Classification
// ───────────────────────────────────────────────────────────────────────────

/// Where the run came from: `RUN_TRIGGER`, else GitHub's `GITHUB_EVENT_NAME`,
/// else `cron` on a server and `manual` in a terminal (`isTTY`).
pub fn get_trigger(env: &dyn Fn(&str) -> Option<String>, is_tty: bool) -> &'static str {
    if let Some(known) = env("RUN_TRIGGER").and_then(|t| TRIGGERS.iter().copied().find(|k| *k == t))
    {
        return known;
    }

    match env("GITHUB_EVENT_NAME") {
        Some(event) if event == "schedule" => "schedule",
        Some(event) if event == "workflow_dispatch" || event == "repository_dispatch" => "dispatch",
        Some(event) if !event.is_empty() => "manual",
        _ => {
            if is_tty {
                "manual"
            } else {
                "cron"
            }
        }
    }
}

/// Status of a failed prefetch, from the error message.
pub fn classify_error(message: &str) -> RunStatus {
    let lower = message.to_ascii_lowercase();
    if lower.contains("login failed") {
        return RunStatus::LoginFailed;
    }
    if NETWORK_MARKERS.iter().any(|marker| lower.contains(marker)) {
        return RunStatus::Network;
    }
    RunStatus::Error
}

/// Status of a prefetch result (the JSON shape of `prefetchAllData`). New results
/// carry `status`; older ones only `success` + an error text, so fall back to those.
pub fn classify_prefetch_result(result: &Value) -> RunStatus {
    if !result.is_object() {
        return RunStatus::Error;
    }
    if let Some(status) = result
        .get("status")
        .and_then(Value::as_str)
        .and_then(parse_status)
    {
        return status;
    }
    if result.get("success") == Some(&Value::Bool(true)) {
        return RunStatus::Ok;
    }
    let message = js_text(result.get("error")).to_lowercase();
    if message.contains("definitions") {
        return RunStatus::GuardNoDefinitions;
    }
    if message.contains("lessons") {
        return RunStatus::GuardNoLessons;
    }
    if result.get("success").is_none() && js_number(result.get("definitionsCount")) > 0.0 {
        return RunStatus::Ok;
    }
    RunStatus::Error
}

/// Numeric counters of a prefetch result (requests, successCount, writes, ...),
/// from `stats` when present, otherwise from the result itself.
pub fn prefetch_counts(result: &Value) -> Map<String, Value> {
    let source = match result.get("stats") {
        Some(stats @ Value::Object(_)) => stats,
        _ => result,
    };
    let mut counts = Map::new();
    if let Value::Object(entries) = source {
        for (key, value) in entries {
            if key == "duration" || key == "durationMs" {
                continue;
            }
            if value.is_number() {
                counts.insert(key.clone(), value.clone());
            }
        }
    }
    counts
}

/// Text of a job error value (`error.message` or the string itself); None when falsy.
fn error_text(value: &Value) -> Option<String> {
    if !truthy(value) {
        return None;
    }
    Some(match value {
        Value::String(s) => s.clone(),
        Value::Object(map) => match map.get("message") {
            Some(message) if truthy(message) => js_text(Some(message)),
            _ => value.to_string(),
        },
        other => js_text(Some(other)),
    })
}

/// `text.slice(0, 500)` (UTF-16 units, a cut pair stored as U+FFFD); None when empty.
fn truncate_error(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| js_slice(text, MAX_ERROR_LENGTH))
}

// ───────────────────────────────────────────────────────────────────────────
// runs/{auto} and system/health
// ───────────────────────────────────────────────────────────────────────────

/// Input of `buildRunDoc` / `recordRun`.
#[derive(Debug, Clone)]
pub struct RunInput {
    pub job: String,
    /// `None` or empty: `get_trigger` of the environment (`RUN_TRIGGER`, ...).
    pub trigger: Option<String>,
    pub started_at: DateTime<Utc>,
    /// `None`: the clock's now.
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    pub counts: Map<String, Value>,
    pub error: Option<String>,
}

/// The `runs/{auto}` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunDoc {
    pub job: String,
    pub trigger: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: i64,
    pub status: RunStatus,
    pub counts: Map<String, Value>,
    pub error: Option<String>,
}

/// Result of a cleanup helper (`{deleted, errors, error?}`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CleanupOutcome {
    pub deleted: usize,
    pub errors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Outcome of `runPrefetchJob`: the stored run, the prefetch result (JSON, as
/// `prefetchAllData` returns it) and the error text when the prefetch threw.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefetchOutcome {
    pub run: RunDoc,
    pub result: Option<Value>,
    pub error: Option<String>,
}

fn trigger_or(trigger: Option<String>, env: &dyn Fn(&str) -> Option<String>) -> String {
    trigger
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| get_trigger(env, std::io::stdout().is_terminal()).to_string())
}

/// Build the `runs/{auto}` document. `now` is the end when `finished_at` is None.
pub fn build_run_doc(input: RunInput, now: DateTime<Utc>) -> RunDoc {
    let finished = input.finished_at.unwrap_or(now);
    RunDoc {
        job: input.job,
        trigger: trigger_or(input.trigger, &|_: &str| None),
        started_at: iso(input.started_at),
        finished_at: iso(finished),
        duration_ms: (finished - input.started_at).num_milliseconds(),
        status: input.status,
        counts: input.counts,
        error: input.error.as_deref().and_then(truncate_error),
    }
}

/// Next `system/health` from the previous one and a finished prefetch run.
/// lastSuccessAt moves ONLY on a real success: the old code stamped lastSuccess
/// on every run that did not throw, guard exits included.
pub fn next_health(previous: Option<&Value>, run: &RunDoc, now: DateTime<Utc>) -> Value {
    let ok = run.status == RunStatus::Ok;
    let failures = js_number(field(previous, "consecutiveFailures"));
    json!({
        "lastRunAt": run.finished_at,
        "lastSuccessAt": if ok {
            Value::String(run.finished_at.clone())
        } else {
            pick(&[field(previous, "lastSuccessAt")])
        },
        "lastStatus": run.status.as_str(),
        "consecutiveFailures": if ok { json!(0) } else { number_value(failures + 1.0) },
        "lastError": if ok { Value::Null } else { run.error.clone().map_or(Value::Null, Value::String) },
        "updatedAt": iso(now),
    })
}

/// Store one finished run. Never fails: a store error is logged and the run
/// document is returned anyway.
pub async fn record_run(state: &AppState, mut input: RunInput) -> RunDoc {
    let now = state.clock.now();
    input.trigger = Some(trigger_or(input.trigger.take(), &|key: &str| {
        state.config.raw.get(key).cloned()
    }));
    let run = build_run_doc(input, now);
    if let Err(e) = write_run(state, &run, now).await {
        error!(
            "❌ Failed to record {} run: {}",
            run.job,
            app_error_message(&e)
        );
    }
    run
}

async fn write_run(state: &AppState, run: &RunDoc, now: DateTime<Utc>) -> AppResult<()> {
    let data = serde_json::to_value(run).map_err(|e| AppError::Other(e.into()))?;
    state.store.add(RUNS_COLLECTION, data).await?;
    if run.job == "prefetch" {
        update_health(state, run, now).await?;
    }
    Ok(())
}

/// The read-modify-write of `system/health` (a transaction in Node). Retried while other
/// runs win the race; when every attempt lost, the error is returned (and logged by
/// `record_run`), never a silent success.
async fn update_health(state: &AppState, run: &RunDoc, now: DateTime<Utc>) -> AppResult<()> {
    for attempt in 0..HEALTH_ATTEMPTS {
        if attempt > 0 {
            store::contention_backoff(attempt).await;
        }
        let current = state.store.get_doc(HEALTH_PATH).await?;
        let next = next_health(current.as_ref().map(|d| &d.data), run, now);
        let precondition = Precondition {
            path: HEALTH_PATH.to_string(),
            version: current.as_ref().map(|d| d.version.clone()),
        };
        let write = Write::Set {
            path: HEALTH_PATH.to_string(),
            data: next,
            merge: false,
        };
        if state.store.commit(vec![write], vec![precondition]).await? {
            return Ok(());
        }
    }
    Err(AppError::Store(format!(
        "{HEALTH_PATH} changed during {HEALTH_ATTEMPTS} attempts, the health update is lost"
    )))
}

/// Run a job and record it: 'ok' when `job` resolves (or the status it reports,
/// for jobs that swallow their own errors), 'error' when it fails. `job` returns
/// `{ counts, status?, error?, ... }`; the whole value is passed through. The
/// error is returned after recording.
pub async fn run_job<F, Fut>(
    state: &AppState,
    name: &str,
    trigger: &str,
    job: F,
) -> AppResult<Value>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = AppResult<Value>>,
{
    let started_at = state.clock.now();
    let trigger = (!trigger.is_empty()).then(|| trigger.to_string());
    match job().await {
        Ok(outcome) => {
            let outcome = if truthy(&outcome) { outcome } else { json!({}) };
            let counts = match outcome.get("counts") {
                Some(Value::Object(map)) => map.clone(),
                _ => Map::new(),
            };
            record_run(
                state,
                RunInput {
                    job: name.to_string(),
                    trigger,
                    started_at,
                    finished_at: None,
                    status: outcome_status(&outcome),
                    counts,
                    error: outcome.get("error").and_then(error_text),
                },
            )
            .await;
            Ok(outcome)
        }
        Err(e) => {
            record_run(
                state,
                RunInput {
                    job: name.to_string(),
                    trigger,
                    started_at,
                    finished_at: None,
                    status: RunStatus::Error,
                    counts: Map::new(),
                    error: Some(thrown_error_text(&e)),
                },
            )
            .await;
            Err(e)
        }
    }
}

/// `outcome.status || 'ok'`; an unknown status is recorded as 'error'.
fn outcome_status(outcome: &Value) -> RunStatus {
    match outcome.get("status") {
        None => RunStatus::Ok,
        Some(status) if !truthy(status) => RunStatus::Ok,
        Some(Value::String(text)) => parse_status(text).unwrap_or(RunStatus::Error),
        Some(_) => RunStatus::Error,
    }
}

/// `{ status: 'error', error }` when a cleanup helper reported a failure, otherwise
/// `{}`: merge it into the outcome of `run_job`.
pub fn failed_cleanup(results: &[CleanupOutcome]) -> Value {
    let errors: Vec<String> = results
        .iter()
        .filter(|r| r.error.as_deref().is_some_and(|e| !e.is_empty()) || r.errors > 0)
        .map(|r| match r.error.as_deref() {
            Some(text) if !text.is_empty() => text.to_string(),
            _ => format!("{} deletions failed", r.errors),
        })
        .collect();
    if errors.is_empty() {
        json!({})
    } else {
        json!({ "status": "error", "error": errors.join("; ") })
    }
}

/// Delete runs older than `days_to_keep` (TTL policies need billing enabled, so
/// the nightly cleanup does it). Never fails: a failure is in the outcome.
pub async fn cleanup_old_runs(state: &AppState, days_to_keep: i64) -> CleanupOutcome {
    match cleanup_runs_inner(state, days_to_keep).await {
        Ok(outcome) => outcome,
        Err(e) => {
            let message = app_error_message(&e);
            error!("❌ [CLEANUP RUNS ERROR] {message}");
            CleanupOutcome {
                deleted: 0,
                errors: 1,
                error: Some(message),
            }
        }
    }
}

async fn cleanup_runs_inner(state: &AppState, days_to_keep: i64) -> AppResult<CleanupOutcome> {
    let cutoff = TimeDelta::try_days(days_to_keep)
        .and_then(|delta| state.clock.now().checked_sub_signed(delta))
        .ok_or_else(|| {
            AppError::BadRequest(format!("days to keep out of range: {days_to_keep}"))
        })?;
    let cutoff_iso = iso(cutoff);
    let query = Query::new().filter("startedAt", Op::Lt, json!(cutoff_iso));
    let snapshot = state.store.list(RUNS_COLLECTION, query).await?;
    if snapshot.is_empty() {
        return Ok(CleanupOutcome::default());
    }

    let mut deleted = 0;
    let mut errors = 0;
    for chunk in snapshot.chunks(CLEANUP_CHUNK) {
        let writes = chunk
            .iter()
            .map(|doc| Write::Delete {
                path: doc.path.clone(),
            })
            .collect();
        match state.store.batch(writes).await {
            Ok(()) => deleted += chunk.len(),
            Err(e) => {
                errors += chunk.len();
                error!("   Error deleting runs batch: {}", app_error_message(&e));
            }
        }
    }
    info!("🧹 [CLEANUP RUNS] {deleted} deleted, {errors} errors (before {cutoff_iso})");
    Ok(CleanupOutcome {
        deleted,
        errors,
        error: None,
    })
}

// ───────────────────────────────────────────────────────────────────────────
// /api/status
// ───────────────────────────────────────────────────────────────────────────

/// Age limit that applies at `now`: strict on school days 6-18 h Prague time,
/// relaxed at night and at weekends when prefetch may run hourly.
pub fn max_data_age_minutes(now: DateTime<Utc>) -> i64 {
    let info = get_prague_time_info(now);
    let school_hours = info.day_index >= 0 && (6..18).contains(&info.hour);
    if school_hours {
        MAX_AGE_SCHOOL_HOURS_MIN
    } else {
        MAX_AGE_OTHERWISE_MIN
    }
}

/// Public status from `system/health` (or, until the first new run, from the
/// legacy `system/prefetchStatus` document).
pub fn compute_status(health: Option<&Value>, now: DateTime<Utc>, legacy: Option<&Value>) -> Value {
    let legacy_healthy = legacy.filter(|l| field(Some(l), "isHealthy").is_some_and(truthy));
    let last_success_at = pick(&[
        field(health, "lastSuccessAt"),
        field(legacy_healthy, "lastSuccess"),
    ]);
    let last_success_ms = parse_instant(&last_success_at).map(|at| at.timestamp_millis());
    let data_age_min =
        last_success_ms.map(|ms| (now.timestamp_millis() - ms).div_euclid(60_000).max(0));
    let max_age_min = max_data_age_minutes(now);
    let is_healthy = data_age_min.is_some_and(|age| age < max_age_min);

    // `h.lastError !== undefined ? h.lastError : legacy.error || null`
    let last_error_raw = match field(health, "lastError") {
        Some(value) => value.clone(),
        None => legacy.map_or(Value::Null, |l| pick(&[l.get("error")])),
    };
    let last_error = pick(&[Some(&last_error_raw)]);

    let error = if is_healthy {
        Value::Null
    } else if truthy(&last_error) {
        last_error.clone()
    } else {
        Value::String(match data_age_min {
            None => "No successful prefetch recorded".to_string(),
            Some(age) => format!("Data is {age} min old"),
        })
    };

    json!({
        "isHealthy": is_healthy,
        "lastSuccessAt": last_success_ms
            .and_then(DateTime::from_timestamp_millis)
            .map_or(Value::Null, |at| Value::String(iso(at))),
        "dataAgeMin": data_age_min.map_or(Value::Null, |age| json!(age)),
        "maxAgeMin": max_age_min,
        "lastRunAt": pick(&[field(health, "lastRunAt"), field(legacy, "lastRun")]),
        "lastStatus": pick(&[field(health, "lastStatus")]),
        "consecutiveFailures": number_value(js_number(field(health, "consecutiveFailures"))),
        "lastError": last_error,
        "error": error,
        "prefetchInProgress": is_prefetch_running(),
    })
}

/// `/api/status` JSON: reads `system/health` and the legacy `system/prefetchStatus`.
pub async fn get_status(state: &AppState) -> AppResult<Value> {
    let health = state.store.get(HEALTH_PATH).await?;
    let legacy = state.store.get(LEGACY_STATUS_PATH).await?;
    Ok(compute_status(
        health.as_ref(),
        state.clock.now(),
        legacy.as_ref(),
    ))
}

// ───────────────────────────────────────────────────────────────────────────
// Prefetch run (shared by scripts/run-prefetch and the cron route)
// ───────────────────────────────────────────────────────────────────────────

/// Run one prefetch (`run` gives the `prefetchAllData` JSON, or its error) and record it.
async fn run_prefetch_with<F, Fut>(state: &AppState, trigger: &str, run: F) -> PrefetchOutcome
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = AppResult<Value>>,
{
    let started_at = state.clock.now();
    let mut result = None;
    let mut error = None;
    let status = match run().await {
        Ok(value) => {
            let status = classify_prefetch_result(&value);
            result = Some(value);
            status
        }
        Err(e) => {
            // `String((error && error.message) || error)` and `truncateError(error)`: an empty
            // message is "Error" in both.
            let message = thrown_error_text(&e);
            let status = classify_error(&message);
            error = Some(message);
            status
        }
    };

    let counts = result.as_ref().map_or_else(Map::new, prefetch_counts);
    let run_error = error.clone().or_else(|| {
        if status == RunStatus::Ok {
            None
        } else {
            result
                .as_ref()
                .and_then(|r| r.get("error"))
                .and_then(error_text)
        }
    });
    let run = record_run(
        state,
        RunInput {
            job: "prefetch".to_string(),
            trigger: (!trigger.is_empty()).then(|| trigger.to_string()),
            started_at,
            finished_at: None,
            status,
            counts,
            error: run_error,
        },
    )
    .await;
    PrefetchOutcome { run, result, error }
}

/// Run one prefetch now and record it.
pub async fn run_prefetch_job(state: &AppState, trigger: &str) -> PrefetchOutcome {
    let run = || async {
        let result = prefetch::prefetch_all_data(state, PrefetchOptions::default()).await;
        serde_json::to_value(result).map_err(|e| AppError::Other(e.into()))
    };
    run_prefetch_with(state, trigger, run).await
}

/// Is an in-process prefetch (HTTP cron route) running right now?
pub fn is_prefetch_running() -> bool {
    IS_RUNNING.load(Ordering::SeqCst)
}

/// Clears the flag when the run ends, also when it is dropped early.
struct RunningGuard;

impl RunningGuard {
    fn acquire() -> Option<Self> {
        IS_RUNNING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| RunningGuard)
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        IS_RUNNING.store(false, Ordering::SeqCst);
    }
}

async fn manual_prefetch_with<F, Fut>(
    state: &AppState,
    trigger: &str,
    run: F,
) -> AppResult<Option<PrefetchOutcome>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = AppResult<Value>>,
{
    let Some(_guard) = RunningGuard::acquire() else {
        info!("⏭️  Prefetch already running, skipping this run");
        return Ok(None);
    };
    let outcome = run_prefetch_with(state, trigger, run).await;
    if matches!(outcome.run.status, RunStatus::Ok | RunStatus::Partial) {
        // Same as the GitHub workflow: send the new change notifications now
        // (a partial run still stored the changes of what it did download).
        fcm::process_pending_changes(
            state.store.as_ref(),
            state.messaging.as_ref(),
            state.clock.as_ref(),
        )
        .await?;
    }
    Ok(Some(outcome))
}

/// In-process prefetch (HTTP cron route). Returns None when one is already
/// running in this process; across processes the GitHub `concurrency` group
/// serializes. An empty trigger means 'http'.
pub async fn trigger_manual_prefetch(
    state: &AppState,
    trigger: &str,
) -> AppResult<Option<PrefetchOutcome>> {
    let trigger = if trigger.is_empty() { "http" } else { trigger };
    let run = || async {
        let result = prefetch::prefetch_all_data(state, PrefetchOptions::default()).await;
        serde_json::to_value(result).map_err(|e| AppError::Other(e.into()))
    };
    manual_prefetch_with(state, trigger, run).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::TestState;
    use crate::store::{Doc, MemoryStore, Store};
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Arc;

    /// Tests that touch the process-wide prefetch flag (or read it) run one at a time, also
    /// against those of `routes::cron`.
    pub(crate) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("valid instant")
            .with_timezone(&Utc)
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    fn run_at(status: RunStatus, finished: &str, error: Option<&str>) -> RunDoc {
        RunDoc {
            job: "prefetch".to_string(),
            trigger: "cron".to_string(),
            started_at: finished.to_string(),
            finished_at: finished.to_string(),
            duration_ms: 0,
            status,
            counts: Map::new(),
            error: error.map(str::to_string),
        }
    }

    fn input(job: &str, status: RunStatus) -> RunInput {
        RunInput {
            job: job.to_string(),
            trigger: Some("cron".to_string()),
            started_at: at("2026-11-04T08:00:00Z"),
            finished_at: None,
            status,
            counts: Map::new(),
            error: None,
        }
    }

    fn test_state(now: &str) -> TestState {
        TestState::new(Config::default(), at(now))
    }

    /// Store whose every write fails (the bookkeeping must not fail the job).
    struct FailingStore;

    #[async_trait]
    impl Store for FailingStore {
        async fn get_doc(&self, _path: &str) -> AppResult<Option<Doc>> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn list(&self, _collection: &str, _query: Query) -> AppResult<Vec<Doc>> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn count(&self, _collection: &str, _query: Query) -> AppResult<usize> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn commit(
            &self,
            _writes: Vec<Write>,
            _preconditions: Vec<Precondition>,
        ) -> AppResult<bool> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn add(&self, _collection: &str, _data: Value) -> AppResult<String> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
    }

    /// Store whose every compare-and-set loses (another writer always got there first).
    struct AlwaysLosesStore {
        inner: MemoryStore,
        commits: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Store for AlwaysLosesStore {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            self.inner.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
            self.inner.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.inner.count(collection, query).await
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
            if preconditions.is_empty() {
                return self.inner.commit(writes, preconditions).await;
            }
            self.commits.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.inner.add(collection, data).await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_health_update_that_loses_every_race_is_an_error_not_a_silent_success() {
        let mut ts = test_state("2026-11-04T09:00:00Z");
        let store = Arc::new(AlwaysLosesStore { inner: MemoryStore::new(), commits: Default::default() });
        ts.state.store = store.clone();
        let run = build_run_doc(input("prefetch", RunStatus::Ok), at("2026-11-04T09:00:00Z"));
        let result = update_health(&ts.state, &run, at("2026-11-04T09:00:00Z")).await;
        let message = app_error_message(&result.expect_err("the lost update is an error"));
        assert!(message.contains("the health update is lost"), "{message}");
        assert_eq!(store.commits.load(Ordering::SeqCst), HEALTH_ATTEMPTS);
        // record_run still stores the run itself and only logs the lost health update
        let recorded = record_run(&ts.state, input("prefetch", RunStatus::Ok)).await;
        assert_eq!(recorded.status, RunStatus::Ok);
        assert_eq!(docs_in(&store.inner, "runs/").len(), 1);
        assert!(store.inner.get("system/health").await.unwrap().is_none());
    }

    fn docs_in(store: &MemoryStore, prefix: &str) -> Vec<Value> {
        store
            .dump()
            .into_iter()
            .filter(|(path, _)| path.starts_with(prefix))
            .map(|(_, data)| data)
            .collect()
    }

    #[test]
    fn run_statuses_are_unique_and_complete() {
        let mut seen = RUN_STATUSES.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 7);
        for status in RUN_STATUSES {
            assert_eq!(parse_status(status).map(RunStatus::as_str), Some(status));
        }
    }

    #[test]
    fn get_trigger_from_github_event_run_tty() {
        assert_eq!(
            get_trigger(&env(&[("GITHUB_EVENT_NAME", "schedule")]), false),
            "schedule"
        );
        assert_eq!(
            get_trigger(&env(&[("GITHUB_EVENT_NAME", "workflow_dispatch")]), false),
            "dispatch"
        );
        assert_eq!(
            get_trigger(&env(&[("GITHUB_EVENT_NAME", "push")]), false),
            "manual"
        );
        assert_eq!(
            get_trigger(
                &env(&[("RUN_TRIGGER", "cron"), ("GITHUB_EVENT_NAME", "schedule")]),
                false
            ),
            "cron"
        );
        assert_eq!(get_trigger(&env(&[]), true), "manual");
        assert_eq!(get_trigger(&env(&[]), false), "cron");
    }

    #[test]
    fn classify_prefetch_result_new_and_old_shapes() {
        assert_eq!(
            classify_prefetch_result(&json!({ "success": true, "status": "ok" })),
            RunStatus::Ok
        );
        assert_eq!(
            classify_prefetch_result(&json!({ "success": false, "status": "guard_no_lessons" })),
            RunStatus::GuardNoLessons
        );
        assert_eq!(
            classify_prefetch_result(&json!({ "success": true })),
            RunStatus::Ok
        );
        assert_eq!(
            classify_prefetch_result(
                &json!({ "success": false, "error": "No definitions fetched - check cookie validity" })
            ),
            RunStatus::GuardNoDefinitions
        );
        assert_eq!(
            classify_prefetch_result(
                &json!({ "success": false, "error": "No lessons parsed from Bakaláři - timetable not published" })
            ),
            RunStatus::GuardNoLessons
        );
        assert_eq!(
            classify_prefetch_result(&json!({ "success": false, "status": "nonsense" })),
            RunStatus::Error
        );
        assert_eq!(classify_prefetch_result(&Value::Null), RunStatus::Error);
    }

    #[test]
    fn classify_error_by_message() {
        assert_eq!(
            classify_error("Bakalari login failed after 3 attempts: 500"),
            RunStatus::LoginFailed
        );
        assert_eq!(
            classify_error("connect ETIMEDOUT 1.2.3.4:443"),
            RunStatus::Network
        );
        assert_eq!(
            classify_error("Cannot read properties of undefined"),
            RunStatus::Error
        );
    }

    #[test]
    fn prefetch_counts_from_stats_or_result() {
        let flat = prefetch_counts(
            &json!({ "success": true, "totalRequests": 5, "successCount": 4, "duration": 9, "error": "x" }),
        );
        assert_eq!(
            flat,
            json!({ "totalRequests": 5, "successCount": 4 })
                .as_object()
                .cloned()
                .unwrap_or_default()
        );
        let nested = prefetch_counts(&json!({ "stats": { "writes": 3 }, "totalRequests": 9 }));
        assert_eq!(
            nested,
            json!({ "writes": 3 })
                .as_object()
                .cloned()
                .unwrap_or_default()
        );
    }

    #[test]
    fn partial_run_is_valid_and_keeps_last_success() {
        assert_eq!(
            classify_prefetch_result(
                &json!({ "success": false, "status": "partial", "error": "7 of 9 timetables not refreshed" })
            ),
            RunStatus::Partial
        );
        let doc = build_run_doc(
            input("prefetch", RunStatus::Partial),
            at("2026-11-04T08:00:00Z"),
        );
        assert_eq!(doc.status, RunStatus::Partial);

        let ok = run_at(RunStatus::Ok, "2026-11-04T08:00:00.000Z", None);
        let first = next_health(None, &ok, at("2026-11-04T08:00:00Z"));
        let partial_run = run_at(
            RunStatus::Partial,
            "2026-11-04T08:15:00.000Z",
            Some("7 of 9 timetables not refreshed"),
        );
        let partial = next_health(Some(&first), &partial_run, at("2026-11-04T08:15:00Z"));
        assert_eq!(partial["lastSuccessAt"], "2026-11-04T08:00:00.000Z");
        assert_eq!(partial["lastStatus"], "partial");
        assert_eq!(partial["consecutiveFailures"], 1);
        assert_eq!(partial["lastError"], "7 of 9 timetables not refreshed");

        // Wednesday 9:20 Prague: 80 min old, still healthy; 11:01 stale, with the reason.
        let soon = compute_status(Some(&partial), at("2026-11-04T09:20:00Z"), None);
        assert_eq!(soon["isHealthy"], true);
        assert_eq!(soon["lastStatus"], "partial");
        let late = compute_status(Some(&partial), at("2026-11-04T10:01:00Z"), None);
        assert_eq!(late["isHealthy"], false);
        assert_eq!(late["error"], "7 of 9 timetables not refreshed");
    }

    #[test]
    fn last_success_moves_only_on_real_success() {
        let ok_run = run_at(RunStatus::Ok, "2026-11-04T08:00:00.000Z", None);
        let ok = next_health(None, &ok_run, at("2026-11-04T08:00:00Z"));
        assert_eq!(ok["lastSuccessAt"], "2026-11-04T08:00:00.000Z");
        assert_eq!(ok["consecutiveFailures"], 0);

        let guard_run = run_at(
            RunStatus::GuardNoDefinitions,
            "2026-11-04T08:15:00.000Z",
            Some("No definitions"),
        );
        let guard = next_health(Some(&ok), &guard_run, at("2026-11-04T08:15:00Z"));
        assert_eq!(
            guard["lastSuccessAt"], "2026-11-04T08:00:00.000Z",
            "a guard exit is not a success"
        );
        assert_eq!(guard["lastRunAt"], "2026-11-04T08:15:00.000Z");
        assert_eq!(guard["lastStatus"], "guard_no_definitions");
        assert_eq!(guard["consecutiveFailures"], 1);
        assert_eq!(guard["lastError"], "No definitions");

        let network_run = run_at(
            RunStatus::Network,
            "2026-11-04T08:30:00.000Z",
            Some("ETIMEDOUT"),
        );
        let again = next_health(Some(&guard), &network_run, at("2026-11-04T08:30:00Z"));
        assert_eq!(again["consecutiveFailures"], 2);

        let ok_again = run_at(RunStatus::Ok, "2026-11-04T08:45:00.000Z", None);
        assert_eq!(
            next_health(Some(&again), &ok_again, at("2026-11-04T08:45:00Z"))["consecutiveFailures"],
            0
        );
    }

    #[test]
    fn build_run_doc_truncates_and_measures() {
        let mut run = input("notify", RunStatus::Ok);
        run.finished_at = Some(at("2026-11-04T08:00:01.500Z"));
        run.error = Some("x".repeat(600));
        let doc = build_run_doc(run, at("2026-11-04T09:00:00Z"));
        assert_eq!(doc.duration_ms, 1500);
        assert_eq!(doc.error.map(|e| e.len()), Some(MAX_ERROR_LENGTH));
        assert_eq!(doc.finished_at, "2026-11-04T08:00:01.500Z");
    }

    #[tokio::test]
    async fn run_prefetch_job_guards_and_errors_update_health_once() {
        let _lock = TEST_LOCK.lock().await;
        let ts = test_state("2026-11-04T08:00:00Z");
        let state = &ts.state;

        let first = run_prefetch_with(state, "schedule", || async {
            Ok(json!({ "success": true, "status": "ok", "totalRequests": 3, "successCount": 3 }))
        })
        .await;
        assert_eq!(first.run.status, RunStatus::Ok);
        let success_at = ts
            .store
            .get(HEALTH_PATH)
            .await
            .expect("read")
            .expect("health written")["lastSuccessAt"]
            .clone();
        assert!(success_at.is_string());

        // Old-shape guard result: no `status` field.
        let guarded = run_prefetch_with(state, "dispatch", || async {
            Ok(json!({ "success": false, "definitionsCount": 0, "error": "No definitions fetched - check cookie validity" }))
        })
        .await;
        assert_eq!(guarded.run.status, RunStatus::GuardNoDefinitions);
        let health = ts
            .store
            .get(HEALTH_PATH)
            .await
            .expect("read")
            .expect("health");
        assert_eq!(health["lastSuccessAt"], success_at);
        assert_eq!(health["consecutiveFailures"], 1);

        let failed = run_prefetch_with(state, "schedule", || async {
            Err(AppError::Upstream(
                "Bakalari login failed after 3 attempts: 401".to_string(),
            ))
        })
        .await;
        assert_eq!(failed.run.status, RunStatus::LoginFailed);
        assert!(
            failed
                .run
                .error
                .as_deref()
                .is_some_and(|e| e.contains("login failed"))
        );
        assert_eq!(
            failed.error.as_deref(),
            Some("Bakalari login failed after 3 attempts: 401")
        );
        assert_eq!(
            ts.store
                .get(HEALTH_PATH)
                .await
                .expect("read")
                .expect("health")["consecutiveFailures"],
            2
        );

        let runs = docs_in(&ts.store, "runs/");
        let statuses: Vec<&Value> = runs.iter().map(|r| &r["status"]).collect();
        assert_eq!(statuses.len(), 3);
        assert!(
            statuses.contains(&&json!("ok")) && statuses.contains(&&json!("guard_no_definitions"))
        );
        assert!(statuses.contains(&&json!("login_failed")));
        for run in &runs {
            assert!(run["durationMs"].is_number());
            let started = parse_millis(run["startedAt"].as_str());
            let finished = parse_millis(run["finishedAt"].as_str());
            assert!(finished >= started);
        }
        let triggers: Vec<&str> = runs.iter().filter_map(|r| r["trigger"].as_str()).collect();
        assert!(triggers.contains(&"schedule") && triggers.contains(&"dispatch"));
    }

    /// `Date.parse` of a stored ISO string, as millis (test helper).
    fn parse_millis(text: Option<&str>) -> i64 {
        text.and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map_or(0, |d| d.timestamp_millis())
    }

    #[tokio::test]
    async fn record_run_never_fails_the_job() {
        let _lock = TEST_LOCK.lock().await;
        let mut ts = test_state("2026-11-04T08:00:00Z");
        ts.state.store = Arc::new(FailingStore);
        let run = record_run(&ts.state, input("notify", RunStatus::Ok)).await;
        assert_eq!(run.job, "notify");
        assert_eq!(run.status, RunStatus::Ok);
    }

    #[tokio::test]
    async fn cleanup_deletes_only_old_runs_and_reports_helper_failures() {
        let _lock = TEST_LOCK.lock().await;
        let ts = test_state("2026-11-04T10:00:00Z");
        ts.store
            .set("runs/a", json!({ "startedAt": "2026-10-01T10:00:00.000Z" }))
            .await
            .expect("seed");
        ts.store
            .set("runs/b", json!({ "startedAt": "2026-10-10T10:00:00.000Z" }))
            .await
            .expect("seed");
        ts.store
            .set("runs/c", json!({ "startedAt": "2026-11-04T09:00:00.000Z" }))
            .await
            .expect("seed");

        let outcome = cleanup_old_runs(&ts.state, 30).await;
        assert_eq!(
            outcome,
            CleanupOutcome {
                deleted: 1,
                errors: 0,
                error: None
            }
        );
        let mut left: Vec<String> = ts
            .store
            .dump()
            .into_iter()
            .map(|(p, _)| p)
            .filter(|p| p.starts_with("runs/"))
            .collect();
        left.sort();
        assert_eq!(left, vec!["runs/b".to_string(), "runs/c".to_string()]);

        assert_eq!(
            failed_cleanup(&[CleanupOutcome {
                deleted: 1,
                errors: 0,
                error: None
            }]),
            json!({})
        );
        let failed = failed_cleanup(&[CleanupOutcome {
            deleted: 0,
            errors: 1,
            error: Some("index missing".to_string()),
        }]);
        assert_eq!(failed["status"], "error");
        assert_eq!(
            failed_cleanup(&[CleanupOutcome {
                deleted: 0,
                errors: 2,
                error: None
            }])["error"],
            "2 deletions failed"
        );
    }

    #[test]
    fn max_data_age_follows_prague_school_hours() {
        // Wednesday 2026-11-04, CET (UTC+1).
        assert_eq!(max_data_age_minutes(at("2026-11-04T09:00:00Z")), 120); // 10:00
        assert_eq!(max_data_age_minutes(at("2026-11-04T04:30:00Z")), 720); // 5:30
        assert_eq!(max_data_age_minutes(at("2026-11-04T17:00:00Z")), 720); // 18:00
        assert_eq!(max_data_age_minutes(at("2026-11-07T09:00:00Z")), 720); // Saturday
    }

    #[test]
    fn compute_status_fresh_stale_never_and_legacy() {
        let now = at("2026-11-04T09:00:00Z");
        let at_ago = |minutes: i64| iso(now - TimeDelta::minutes(minutes));

        let fresh = compute_status(
            Some(&json!({ "lastSuccessAt": at_ago(60), "lastStatus": "ok" })),
            now,
            None,
        );
        assert_eq!(fresh["isHealthy"], true);
        assert_eq!(fresh["dataAgeMin"], 60);
        assert_eq!(fresh["lastSuccessAt"], at_ago(60));

        let stale = compute_status(
            Some(
                &json!({ "lastSuccessAt": at_ago(130), "lastStatus": "network", "lastError": "ETIMEDOUT", "consecutiveFailures": 5 }),
            ),
            now,
            None,
        );
        assert_eq!(stale["isHealthy"], false);
        assert_eq!(stale["consecutiveFailures"], 5);
        assert_eq!(stale["lastError"], "ETIMEDOUT");
        assert_eq!(stale["error"], "ETIMEDOUT");

        // The same 130 min on a Saturday morning is fine.
        let saturday = at("2026-11-07T09:00:00Z");
        let old = iso(saturday - TimeDelta::minutes(130));
        assert_eq!(
            compute_status(Some(&json!({ "lastSuccessAt": old })), saturday, None)["isHealthy"],
            true
        );

        let never = compute_status(None, now, None);
        assert_eq!(never["isHealthy"], false);
        assert_eq!(never["dataAgeMin"], Value::Null);
        assert_eq!(never["error"], "No successful prefetch recorded");

        // Until the first S4 run only the legacy system/prefetchStatus exists.
        let legacy = compute_status(
            None,
            now,
            Some(&json!({ "isHealthy": true, "lastSuccess": at_ago(30), "lastRun": at_ago(30) })),
        );
        assert_eq!(legacy["isHealthy"], true);
        assert_eq!(legacy["dataAgeMin"], 30);
    }

    #[tokio::test]
    async fn get_status_reads_health_document() {
        let _lock = TEST_LOCK.lock().await;
        let ts = test_state("2026-11-04T09:00:00Z");
        ts.store
            .set(
                HEALTH_PATH,
                json!({ "lastSuccessAt": "2026-11-04T08:55:00.000Z", "lastStatus": "ok" }),
            )
            .await
            .expect("seed");
        let status = get_status(&ts.state).await.expect("status");
        assert_eq!(status["isHealthy"], true);
        assert_eq!(status["dataAgeMin"], 5);
        assert_eq!(status["prefetchInProgress"], false);
    }

    #[tokio::test]
    async fn manual_prefetch_skips_while_running_and_releases_the_flag() {
        let _lock = TEST_LOCK.lock().await;
        let ts = test_state("2026-11-04T08:00:00Z");
        let state = &ts.state;
        let (release, wait) = tokio::sync::oneshot::channel::<()>();

        let first = manual_prefetch_with(state, "http", || async move {
            // Hold the flag until the second call has been answered.
            let _ = wait.await;
            Ok(json!({ "success": true, "status": "ok" }))
        });
        let second = async {
            assert!(is_prefetch_running());
            let skipped = manual_prefetch_with(state, "http", || async {
                Ok(json!({ "success": true, "status": "ok" }))
            })
            .await
            .expect("skip is not an error");
            assert!(skipped.is_none());
            let _ = release.send(());
        };
        let (first, ()) = tokio::join!(first, second);
        let outcome = first.expect("first run").expect("first run is not skipped");
        assert_eq!(outcome.run.status, RunStatus::Ok);
        assert_eq!(outcome.run.trigger, "http");
        assert!(!is_prefetch_running());
    }

    #[tokio::test]
    async fn parallel_manual_prefetches_take_the_flag_once() {
        let _lock = TEST_LOCK.lock().await;
        let barrier = std::sync::Barrier::new(16);
        let guards: Vec<Option<RunningGuard>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        RunningGuard::acquire()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("thread")).collect()
        });
        assert_eq!(guards.iter().filter(|g| g.is_some()).count(), 1);
        drop(guards);
        assert!(!is_prefetch_running());
    }

    #[tokio::test]
    async fn manual_prefetch_records_each_status_and_sends_pending_changes_only_on_ok_or_partial() {
        let _lock = TEST_LOCK.lock().await;
        let ts = test_state("2026-11-09T06:00:00Z");
        let state = &ts.state;
        let tt = json!({ "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual" });
        ts.store
            .set(
                "users/watcher",
                json!({
                    "tokens": ["t-watch"],
                    "watchedKeys": ["Class_ZL_Actual"],
                    "preferences": { "watchedTimetables": [{ "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual", "groupFilters": ["all"] }] },
                }),
            )
            .await
            .expect("seed user");
        ts.store
            .set(
                "system/migrations",
                json!({ "watchIndexV1": true, "watchIndexV2": true }),
            )
            .await
            .expect("seed migrations");

        let cases = [
            ("ok", true),
            ("partial", true),
            ("guard_no_definitions", false),
            ("guard_no_lessons", false),
            ("login_failed", false),
            ("network", false),
            ("error", false),
        ];
        for (status, sends) in cases {
            ts.store
                .set(
                    "changes/c-http",
                    json!({
                        "timetable": tt,
                        "weekStart": "2026-11-09",
                        "timestamp": "2026-11-09T07:00:00.000Z",
                        "sent": false,
                        "changes": [{ "type": "lesson_removed", "day": 0, "dayName": "Po", "hour": 2,
                            "lesson": { "subject": "Fyzika", "teacher": "K. Malá", "room": "B1", "group": "" } }],
                    }),
                )
                .await
                .expect("seed change");
            let reported = status.to_string();
            let outcome = manual_prefetch_with(state, "http", move || async move {
                Ok(json!({ "success": reported == "ok", "status": reported, "totalRequests": 8, "errorCount": 0 }))
            })
            .await
            .expect("run")
            .expect("not skipped");
            assert_eq!(outcome.run.status.as_str(), status);
            assert_eq!(outcome.run.trigger, "http");
            let change = ts
                .store
                .get("changes/c-http")
                .await
                .expect("read")
                .expect("change");
            assert_eq!(change["sent"], sends, "{status}");
            assert_eq!(
                change.get("sentToDevices") == Some(&json!(1)),
                sends,
                "{status}"
            );
            assert!(!is_prefetch_running());
        }
        assert_eq!(ts.messaging.sent.lock().map(|s| s.len()).unwrap_or(0), 2);
    }
}

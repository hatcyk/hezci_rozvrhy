//! Port of `backend/admin.js`: the data behind the admin page. Read-only overviews of
//! the operational records (system/health, runs, changes), aggregated statistics, the
//! audit trail and the "run prefetch now" GitHub dispatch.
//!
//! Everything works through `AppState` (store, clock, config, http) and returns JSON
//! that matches the Node responses. No function returns anything that identifies a user:
//! statistics are counts only.

use crate::config::Config;
use crate::cron;
use crate::error::{AppError, AppResult};
use crate::js_compat::is_js_whitespace;
use crate::ports::HttpRequest;
use crate::state::AppState;
use crate::store::{self, Dir, Doc, Op, Precondition, Query, Write};
use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::LazyLock;
use tracing::error;

pub use crate::rate_limit::AttemptLimiter;

pub const JOBS: [&str; 4] = ["prefetch", "notify", "reminders", "cleanup"];
const TIMETABLE_TYPES: [&str; 3] = ["Class", "Teacher", "Room"];

pub const RUNS_MAX_LIMIT: usize = 100;
const CHANGES_MAX_LIMIT: i64 = 100;
const AUDIT_MAX_LIMIT: i64 = 200;
const INTERVAL_MAX_DAYS: i64 = 14;
const INTERVAL_MAX_RUNS: usize = 3000;
// Without the composite index (job, startedAt) we read the newest runs of all
// jobs and filter in memory. Reminders run every minute, so this many docs
// cover roughly half a school day - enough to keep the page usable until the
// index is deployed, and it is reported as `indexMissing`.
const FALLBACK_SCAN: usize = 500;

const RUNS_COLLECTION: &str = "runs";
const CHANGES_COLLECTION: &str = "changes";
const USERS_COLLECTION: &str = "users";
const AUDIT_COLLECTION: &str = "audit";
pub const AUDIT_KEEP_DAYS: i64 = 90;
/// Rows deleted per batch by the audit cleanup (Firestore batch limit).
const CLEANUP_CHUNK: usize = 500;
const DISPATCH_PATH: &str = "system/adminDispatch";
// One manual prefetch per 10 minutes: a run takes a few minutes and downloads
// ~220 pages from the school's Bakaláři server; repeated clicks must not
// multiply that load.
pub const DISPATCH_MIN_INTERVAL_MS: i64 = 10 * 60 * 1000;
const GITHUB_API: &str = "https://api.github.com";
pub const GITHUB_API_VERSION: &str = "2026-03-10";
const GITHUB_TIMEOUT_MS: u64 = 10_000;
/// Read-modify-write attempts on the dispatch slot (the Firestore transaction limit).
const DISPATCH_ATTEMPTS: usize = 5;
const DAY_MS: i64 = 24 * 3600 * 1000;

static REPO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]{1,39}/[A-Za-z0-9._-]{1,100}$").expect("valid regex"));
static WORKFLOW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,100}\.ya?ml$").expect("valid regex"));

// ───────────────────────────────────────────────────────────────────────────
// JavaScript-compatible helpers
// ───────────────────────────────────────────────────────────────────────────

/// JavaScript truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `value || null`.
fn truthy_or_null(value: Option<&Value>) -> Value {
    value.filter(|v| truthy(v)).cloned().unwrap_or(Value::Null)
}

/// `value ?? null`.
fn nullish_or_null(value: Option<&Value>) -> Value {
    match value {
        Some(v) if !v.is_null() => v.clone(),
        _ => Value::Null,
    }
}

/// `String(value)` for a JSON value.
fn js_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => (f as i64).to_string(),
            Some(f) => f.to_string(),
            None => n.to_string(),
        },
        Value::String(s) => s.clone(),
        // Array.prototype.join: null elements become empty strings.
        Value::Array(items) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { js_to_string(item) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `String(value || '')` of an optional JSON value.
fn text_or_empty(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map_or_else(String::new, js_to_string)
}

/// `String.prototype.slice(0, n)`, which counts UTF-16 code units. A surrogate pair cut
/// in half is left out (Rust strings cannot hold a lone surrogate).
fn js_slice(text: &str, max_units: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in text.chars() {
        let width = c.len_utf16();
        if units + width > max_units {
            break;
        }
        units += width;
        out.push(c);
    }
    out
}

/// `parseInt(text, 10)`; `None` for NaN and for values that are not finite.
fn js_parse_int(text: Option<&str>) -> Option<f64> {
    let text = text?.trim_start_matches(is_js_whitespace);
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    if end == 0 {
        return None;
    }
    let value: f64 = digits[..end].parse().ok()?;
    value.is_finite().then_some(sign * value)
}

/// `clampInt(value, fallback, min, max)` of backend/admin.js.
fn clamp_int(value: Option<&str>, fallback: i64, min: i64, max: i64) -> i64 {
    match js_parse_int(value) {
        Some(n) => n.clamp(min as f64, max as f64) as i64,
        None => fallback,
    }
}

/// `Math.round` (ties towards +Infinity).
fn js_round(x: f64) -> f64 {
    let floor = x.floor();
    if x - floor >= 0.5 { floor + 1.0 } else { floor }
}

fn round1(x: f64) -> f64 {
    js_round(x * 10.0) / 10.0
}

/// A JS number as JSON: an integer when it is whole (`30`, not `30.0`).
fn js_number(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9.0e15 {
        json!(x as i64)
    } else {
        serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
    }
}

/// `new Date(x).toISOString()`.
fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `Date.parse(text)` in milliseconds.
fn parse_ms(text: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(text).ok().map(|d| d.timestamp_millis())
}

/// `new Date(now.getTime() - days * 24 * 3600 * 1000)`.
fn days_before(now: DateTime<Utc>, days: i64) -> AppResult<DateTime<Utc>> {
    days.checked_mul(DAY_MS)
        .and_then(|ms| now.timestamp_millis().checked_sub(ms))
        .and_then(DateTime::from_timestamp_millis)
        .ok_or_else(|| AppError::Other(anyhow::anyhow!("Invalid time value")))
}

/// The text of an error as JS `error.message` gives it (without the Rust variant prefix).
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

/// Firestore error that means "this query needs a composite index" (`isMissingIndex`).
/// The REST API reports it as `FAILED_PRECONDITION` with "requires an index" in the message.
pub fn is_missing_index(error: &AppError) -> bool {
    let message = error_message(error).to_ascii_lowercase();
    message.contains("failed_precondition") || message.contains("requires an index")
}

/// A document as the admin API shows it: `{ id, ...data }` (data wins over the id).
fn doc_object(doc: &Doc) -> Value {
    let mut out = Map::new();
    out.insert("id".to_string(), Value::String(doc.id.clone()));
    if let Some(data) = doc.data.as_object() {
        for (key, value) in data {
            out.insert(key.clone(), value.clone());
        }
    }
    Value::Object(out)
}

// ───────────────────────────────────────────────────────────────────────────
// runs
// ───────────────────────────────────────────────────────────────────────────

/// Result of `query_runs`.
#[derive(Debug, Clone, PartialEq)]
pub struct RunsPage {
    pub runs: Vec<Value>,
    pub index_missing: bool,
    pub truncated: bool,
}

/// Newest runs, optionally of one job and since a time.
/// Uses the composite index runs(job ASC, startedAt DESC) from
/// firestore.indexes.json; until it exists, falls back to scanning the newest
/// runs and says so (`index_missing`).
pub async fn query_runs(
    state: &AppState,
    job: Option<&str>,
    limit: usize,
    since: Option<&str>,
) -> AppResult<RunsPage> {
    let store = &state.store;
    let base = || {
        let query = Query::new();
        match since {
            Some(since) => query.filter("startedAt", Op::Ge, json!(since)),
            None => query,
        }
    };
    let Some(job) = job.filter(|j| !j.is_empty()) else {
        let docs = store.list(RUNS_COLLECTION, base().order("startedAt", Dir::Desc).limit(limit)).await?;
        return Ok(RunsPage {
            truncated: docs.len() >= limit,
            runs: docs.iter().map(doc_object).collect(),
            index_missing: false,
        });
    };

    let indexed = base()
        .filter("job", Op::Eq, json!(job))
        .order("startedAt", Dir::Desc)
        .limit(limit);
    match store.list(RUNS_COLLECTION, indexed).await {
        Ok(docs) => Ok(RunsPage {
            truncated: docs.len() >= limit,
            runs: docs.iter().map(doc_object).collect(),
            index_missing: false,
        }),
        Err(error) if is_missing_index(&error) => {
            let scan = FALLBACK_SCAN.max(limit);
            let docs = store.list(RUNS_COLLECTION, base().order("startedAt", Dir::Desc).limit(scan)).await?;
            let runs: Vec<Value> = docs
                .iter()
                .map(doc_object)
                .filter(|r| r.get("job").and_then(Value::as_str) == Some(job))
                .take(limit)
                .collect();
            Ok(RunsPage {
                truncated: docs.len() >= scan || runs.len() >= limit,
                runs,
                index_missing: true,
            })
        }
        Err(error) => Err(error),
    }
}

/// The last run of every job (`null` when a job never ran), and whether an index is missing.
async fn get_last_runs(state: &AppState) -> AppResult<(Value, bool)> {
    let mut last = Map::new();
    let mut index_missing = false;
    for job in JOBS {
        let page = query_runs(state, Some(job), 1, None).await?;
        index_missing |= page.index_missing;
        last.insert(job.to_string(), page.runs.into_iter().next().unwrap_or(Value::Null));
    }
    Ok((Value::Object(last), index_missing))
}

/// GET /api/admin/health: public status (S4) + the raw health document + the
/// last run of every job.
pub async fn get_health_overview(state: &AppState) -> AppResult<Value> {
    let now = state.clock.now();
    let status = cron::get_status(state).await?;
    let health = state.store.get("system/health").await?;
    let (last_runs, index_missing) = get_last_runs(state).await?;
    Ok(json!({
        "now": iso(now),
        "status": status,
        "health": health.unwrap_or(Value::Null),
        "lastRuns": last_runs,
        "indexMissing": index_missing,
    }))
}

/// GET /api/admin/runs?job=&limit=. `job` and `limit` are the raw query values.
pub async fn list_runs(state: &AppState, job: Option<&str>, limit: Option<&str>) -> AppResult<Value> {
    if job.is_some_and(|j| !JOBS.contains(&j)) {
        return Err(AppError::BadRequest(format!("Unknown job (allowed: {})", JOBS.join(", "))));
    }
    let n = clamp_int(limit, RUNS_MAX_LIMIT as i64, 1, RUNS_MAX_LIMIT as i64);
    let page = query_runs(state, job, n as usize, None).await?;
    Ok(json!({
        "job": job,
        "limit": n,
        "runs": page.runs,
        "indexMissing": page.index_missing,
    }))
}

#[derive(Debug, Clone)]
struct Gap {
    from: String,
    to: String,
    minutes: f64,
}

/// `quantile` of backend/admin.js: linear interpolation between the closest ranks.
fn quantile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let pos = (sorted.len() - 1) as f64 * q;
    let lo = pos.floor();
    let hi = pos.ceil();
    let lo_value = *sorted.get(lo as usize)?;
    let hi_value = *sorted.get(hi as usize)?;
    Some(lo_value + (hi_value - lo_value) * (pos - lo))
}

fn round1_value(x: Option<f64>) -> Value {
    x.map_or(Value::Null, |x| js_number(round1(x)))
}

/// Gaps between consecutive runs (minutes), for the "how regular is the
/// scheduler" chart: GitHub's own cron is best effort, cron-job.org dispatch
/// should give ~15 min on school days. `runs` are objects with `startedAt`,
/// ascending. Runs whose `startedAt` does not parse are skipped.
pub fn interval_stats(runs: &[Value]) -> Value {
    let mut gaps: Vec<Gap> = Vec::new();
    for pair in runs.windows(2) {
        let [previous, next] = pair else { continue };
        let from = previous.get("startedAt").and_then(Value::as_str);
        let to = next.get("startedAt").and_then(Value::as_str);
        if let (Some(from), Some(to)) = (from, to)
            && let (Some(a), Some(b)) = (parse_ms(from), parse_ms(to))
        {
            gaps.push(Gap { from: from.to_string(), to: to.to_string(), minutes: (b - a) as f64 / 60000.0 });
        }
    }
    let mut sorted: Vec<f64> = gaps.iter().map(|g| g.minutes).collect();
    sorted.sort_by(f64::total_cmp);
    let mut longest: Option<&Gap> = None;
    for gap in &gaps {
        if longest.is_none_or(|best| gap.minutes > best.minutes) {
            longest = Some(gap);
        }
    }
    json!({
        "count": gaps.len(),
        "medianMin": round1_value(quantile(&sorted, 0.5)),
        "p95Min": round1_value(quantile(&sorted, 0.95)),
        "maxMin": round1_value(sorted.last().copied()),
        "longestGap": longest.map_or(Value::Null, |g| {
            json!({"from": g.from, "to": g.to, "minutes": js_number(round1(g.minutes))})
        }),
    })
}

/// GET /api/admin/runs/intervals?days=7: prefetch runs of the last N days,
/// reduced to the fields the chart needs, plus gap statistics.
pub async fn get_prefetch_intervals(state: &AppState, days: Option<&str>) -> AppResult<Value> {
    let d = clamp_int(days, 7, 1, INTERVAL_MAX_DAYS);
    let now = state.clock.now();
    let since = iso(days_before(now, d)?);
    let page = query_runs(state, Some("prefetch"), INTERVAL_MAX_RUNS, Some(&since)).await?;
    let mut points: Vec<Value> = page
        .runs
        .iter()
        .map(|r| {
            json!({
                "startedAt": r.get("startedAt").cloned().unwrap_or(Value::Null),
                "trigger": truthy_or_null(r.get("trigger")),
                "status": truthy_or_null(r.get("status")),
                "durationMs": nullish_or_null(r.get("durationMs")),
            })
        })
        .collect();
    points.sort_by(|a, b| {
        let a = a.get("startedAt").and_then(Value::as_str);
        let b = b.get("startedAt").and_then(Value::as_str);
        a.cmp(&b)
    });
    let stats = interval_stats(&points);
    Ok(json!({
        "days": d,
        "since": since,
        "now": iso(now),
        "runs": points,
        "stats": stats,
        "indexMissing": page.index_missing,
        "truncated": page.truncated,
    }))
}

// ───────────────────────────────────────────────────────────────────────────
// changes
// ───────────────────────────────────────────────────────────────────────────

/// Delivery state of a change document.
fn delivery_state(data: &Value) -> &'static str {
    if !data.get("sent").is_some_and(truthy) {
        return "pending";
    }
    // `sentToUsers === undefined` is a missing field; a stored null is "no watchers".
    match data.get("sentToUsers") {
        None => "sending",
        Some(users) if truthy(users) => "sent",
        Some(_) => "no_watchers",
    }
}

/// Key of a change in the type summary: `c.type || 'unknown'`.
fn change_type_key(change: &Value) -> String {
    change
        .get("type")
        .filter(|t| truthy(t))
        .map_or_else(|| "unknown".to_string(), js_to_string)
}

fn change_item(doc: &Doc) -> Value {
    let data = &doc.data;
    let changes: Vec<Value> = data.get("changes").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut types: BTreeMap<String, usize> = BTreeMap::new();
    for change in &changes {
        *types.entry(change_type_key(change)).or_insert(0) += 1;
    }
    let preview: Vec<Value> = changes
        .iter()
        .take(3)
        .map(|c| {
            json!({
                "day": nullish_or_null(c.get("day")),
                "hour": nullish_or_null(c.get("hour")),
                "type": truthy_or_null(c.get("type")),
                "description": js_slice(&text_or_empty(c.get("description")), 200),
            })
        })
        .collect();
    json!({
        "id": doc.id,
        "timetable": truthy_or_null(data.get("timetable")),
        "weekStart": nullish_or_null(data.get("weekStart")),
        "timestamp": truthy_or_null(data.get("timestamp")),
        "changeCount": changes.len(),
        "types": types,
        "preview": preview,
        "sent": data.get("sent").is_some_and(truthy),
        "sentAt": truthy_or_null(data.get("sentAt")),
        "sentToUsers": nullish_or_null(data.get("sentToUsers")),
        "sentToDevices": nullish_or_null(data.get("sentToDevices")),
        "delivery": delivery_state(data),
    })
}

/// GET /api/admin/changes: detected change documents with their delivery
/// state. Timetable data only (public on Bakaláři), no user data.
pub async fn list_changes(state: &AppState, limit: Option<&str>) -> AppResult<Value> {
    let n = clamp_int(limit, 50, 1, CHANGES_MAX_LIMIT);
    let query = Query::new().order("timestamp", Dir::Desc).limit(n as usize);
    let docs = state.store.list(CHANGES_COLLECTION, query).await?;
    let items: Vec<Value> = docs.iter().map(change_item).collect();
    Ok(json!({"limit": n, "items": items}))
}

// ───────────────────────────────────────────────────────────────────────────
// stats (aggregated counts only)
// ───────────────────────────────────────────────────────────────────────────

/// Record one statistic. A failure (e.g. missing index) makes only that value null
/// and is listed in `problems`.
fn stat<T: Into<Value>>(result: AppResult<T>, problems: &mut Vec<Value>, label: &str) -> Value {
    match result {
        Ok(value) => value.into(),
        Err(error) => {
            problems.push(json!({
                "stat": label,
                "indexMissing": is_missing_index(&error),
                "error": js_slice(&error_message(&error), 300),
            }));
            Value::Null
        }
    }
}

/// `{ runs, total }` of a job since `since`: the number of its runs and the sum of `field`.
/// Non-numeric values add nothing, as in a Firestore `sum()`.
async fn job_totals(state: &AppState, job: &str, field: &str, since: &str) -> AppResult<Value> {
    let query = Query::new()
        .filter("job", Op::Eq, json!(job))
        .filter("startedAt", Op::Ge, json!(since))
        .order("startedAt", Dir::Desc)
        .select(&[field]);
    let docs = state.store.list(RUNS_COLLECTION, query).await?;
    let total: f64 = docs
        .iter()
        .filter_map(|doc| store::field(&doc.data, field))
        .filter_map(Value::as_f64)
        .sum();
    Ok(json!({"runs": docs.len(), "total": js_number(total)}))
}

/// GET /api/admin/stats. Every number is a count; nothing but counts leaves the server.
pub async fn get_stats(state: &AppState, days: i64) -> AppResult<Value> {
    let now = state.clock.now();
    let since = iso(days_before(now, days)?);
    let mut problems = Vec::new();

    let mut watching = Map::new();
    for ty in TIMETABLE_TYPES {
        let query = Query::new().filter("watchedTypes", Op::ArrayContains, json!(ty));
        let count = state.store.count(USERS_COLLECTION, query).await;
        watching.insert(ty.to_string(), stat(count, &mut problems, &format!("watching_{ty}")));
    }
    // Browsers (anonymous identities) that turned push notifications on.
    let push_query = Query::new().filter("notificationsEnabled", Op::Eq, json!(true));
    let push = state.store.count(USERS_COLLECTION, push_query).await;
    let push_enabled = stat(push, &mut problems, "pushEnabled");
    let reminders_query = Query::new().filter("hasReminders", Op::Eq, json!(true));
    let reminders_users = state.store.count(USERS_COLLECTION, reminders_query).await;
    let with_reminders = stat(reminders_users, &mut problems, "withReminders");

    let notify = job_totals(state, "notify", "counts.sent", &since).await;
    let change_notifications = stat(notify, &mut problems, "notify");
    let reminders = job_totals(state, "reminders", "counts.sent", &since).await;
    let reminder_totals = stat(reminders, &mut problems, "reminders");
    let prefetch = job_totals(state, "prefetch", "counts.changesDetected", &since).await;
    let prefetch_totals = stat(prefetch, &mut problems, "prefetch");

    Ok(json!({
        "generatedAt": iso(now),
        "days": days,
        "since": since,
        "users": {
            "pushEnabled": push_enabled,
            "withReminders": with_reminders,
            // Users watching at least one timetable of the type (watchedTypes index, fcm.js).
            "watchingByType": watching,
        },
        "lastDays": {
            "changeNotifications": change_notifications,
            "reminders": reminder_totals,
            "prefetch": prefetch_totals,
        },
        "problems": problems,
    }))
}

// ───────────────────────────────────────────────────────────────────────────
// audit
// ───────────────────────────────────────────────────────────────────────────

/// HMAC-SHA256 (RFC 2104) with the SHA-256 block size of 64 bytes.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        block[..digest.len()].copy_from_slice(digest.as_slice());
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let ipad: Vec<u8> = block.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = block.iter().map(|b| b ^ 0x5c).collect();
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(message);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(inner_digest.as_slice());
    let mut out = [0u8; 32];
    out.copy_from_slice(outer.finalize().as_slice());
    out
}

/// Keyed hash of the client IP: lets the audit tell "same address as before"
/// apart without storing the address. A plain SHA-256 of an IPv4 address can
/// be reversed by trying all 2^32 of them, the HMAC key (derived from
/// ADMIN_SECRET) prevents that. First 16 hex characters of
/// HMAC-SHA256(key = "audit-ip:" + secret, message = ip); `None` without ip or secret.
pub fn hash_ip(ip: Option<&str>, secret: Option<&str>) -> Option<String> {
    let ip = ip.filter(|s| !s.is_empty())?;
    let secret = secret.filter(|s| !s.is_empty())?;
    let key = format!("audit-ip:{secret}");
    let digest = hmac_sha256(key.as_bytes(), ip.as_bytes());
    Some(hex::encode(digest)[..16].to_string())
}

/// Append one audit record and return it. Never fails: the admin action itself already
/// happened or was refused, and losing a log line must not change the answer.
pub async fn write_audit(
    state: &AppState,
    action: &str,
    target: Option<&str>,
    details: Option<Value>,
    ip: Option<&str>,
    secret: Option<&str>,
) -> Value {
    let mut record = Map::new();
    record.insert("at".to_string(), Value::String(iso(state.clock.now())));
    record.insert("action".to_string(), Value::String(action.to_string()));
    record.insert(
        "target".to_string(),
        target.map_or(Value::Null, |t| Value::String(js_slice(t, 200))),
    );
    record.insert("details".to_string(), truthy_or_null(details.as_ref()));
    if let Some(ip_hash) = hash_ip(ip, secret) {
        record.insert("ipHash".to_string(), Value::String(ip_hash));
    }
    let record = Value::Object(record);
    if let Err(error) = state.store.add(AUDIT_COLLECTION, record.clone()).await {
        error!("⚠️  Failed to write audit record: {}", error_message(&error));
    }
    record
}

/// GET /api/admin/audit?limit=: the newest audit records first.
pub async fn list_audit(state: &AppState, limit: Option<&str>) -> AppResult<Value> {
    let n = clamp_int(limit, 50, 1, AUDIT_MAX_LIMIT);
    let query = Query::new().order("at", Dir::Desc).limit(n as usize);
    let docs = state.store.list(AUDIT_COLLECTION, query).await?;
    let items: Vec<Value> = docs.iter().map(doc_object).collect();
    Ok(json!({"limit": n, "items": items}))
}

async fn delete_audit_older_than(state: &AppState, days_to_keep: i64) -> AppResult<usize> {
    let cutoff = iso(days_before(state.clock.now(), days_to_keep)?);
    let query = Query::new().filter("at", Op::Lt, json!(cutoff));
    let docs = state.store.list(AUDIT_COLLECTION, query).await?;
    let mut deleted = 0;
    for chunk in docs.chunks(CLEANUP_CHUNK) {
        let writes = chunk.iter().map(|doc| Write::Delete { path: doc.path.clone() }).collect();
        state.store.batch(writes).await?;
        deleted += chunk.len();
    }
    Ok(deleted)
}

/// Delete audit records older than `days_to_keep` (run by the nightly cleanup).
/// Never fails: the outcome is `{deleted, errors}`, with the error text on failure.
pub async fn cleanup_old_audit(state: &AppState, days_to_keep: i64) -> Value {
    match delete_audit_older_than(state, days_to_keep).await {
        Ok(deleted) => json!({"deleted": deleted, "errors": 0}),
        Err(error) => {
            let message = error_message(&error);
            error!("❌ [CLEANUP AUDIT ERROR] {message}");
            json!({"deleted": 0, "errors": 1, "error": message})
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// prefetch dispatch (GitHub Actions workflow_dispatch)
// ───────────────────────────────────────────────────────────────────────────

/// GitHub dispatch settings from the environment. `missing` names the variables that
/// are not usable; the token is never printed (see the `Debug` impl).
#[derive(Clone, PartialEq)]
pub struct DispatchConfig {
    pub token: String,
    pub repo: String,
    pub git_ref: String,
    pub workflow: String,
    pub missing: Vec<&'static str>,
}

impl fmt::Debug for DispatchConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DispatchConfig")
            .field("token", &"<redacted>")
            .field("repo", &self.repo)
            .field("git_ref", &self.git_ref)
            .field("workflow", &self.workflow)
            .field("missing", &self.missing)
            .finish()
    }
}

/// `env.X || fallback` for the environment values of the dispatch.
fn env_or(config: &Config, name: &str, fallback: &str) -> String {
    config
        .var(name)
        .filter(|v| !v.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

pub fn dispatch_config(config: &Config) -> DispatchConfig {
    let token = env_or(config, "GITHUB_DISPATCH_TOKEN", "");
    let repo = env_or(config, "GITHUB_REPO", "");
    let git_ref = env_or(config, "GITHUB_DISPATCH_REF", "main");
    let workflow = env_or(config, "GITHUB_DISPATCH_WORKFLOW", "prefetch.yml");
    let mut missing = Vec::new();
    if token.is_empty() {
        missing.push("GITHUB_DISPATCH_TOKEN");
    }
    if !REPO_RE.is_match(&repo) {
        missing.push("GITHUB_REPO");
    }
    if !WORKFLOW_RE.is_match(&workflow) {
        missing.push("GITHUB_DISPATCH_WORKFLOW");
    }
    DispatchConfig { token, repo, git_ref, workflow, missing }
}

/// Outcome of `claim_dispatch_slot`.
enum Claim {
    Claimed { previous: Value },
    Busy { previous: Value, retry_after_sec: i64 },
}

/// Claim the dispatch slot: at most one dispatch per DISPATCH_MIN_INTERVAL_MS,
/// kept in Firestore because serverless instances share no memory.
async fn claim_dispatch_slot(state: &AppState, now: DateTime<Utc>) -> AppResult<Claim> {
    for _ in 0..DISPATCH_ATTEMPTS {
        let doc = state.store.get_doc(DISPATCH_PATH).await?;
        let previous = doc
            .as_ref()
            .map_or(Value::Null, |d| truthy_or_null(d.data.get("lastDispatchAt")));
        if let Some(last) = previous.as_str().and_then(parse_ms) {
            let elapsed = now.timestamp_millis() - last;
            if elapsed < DISPATCH_MIN_INTERVAL_MS {
                let retry_after_sec = ((DISPATCH_MIN_INTERVAL_MS - elapsed) as f64 / 1000.0).ceil() as i64;
                return Ok(Claim::Busy { previous, retry_after_sec });
            }
        }
        let write = Write::Set {
            path: DISPATCH_PATH.to_string(),
            data: json!({"lastDispatchAt": iso(now)}),
            merge: true,
        };
        let precondition = Precondition {
            path: DISPATCH_PATH.to_string(),
            version: doc.map(|d| d.version),
        };
        if state.store.commit(vec![write], vec![precondition]).await? {
            return Ok(Claim::Claimed { previous });
        }
    }
    Err(AppError::Store("the dispatch slot changed too often, try again".to_string()))
}

/// Give the slot back after a dispatch that started no run.
async fn release_dispatch_slot(state: &AppState, previous: &Value) {
    let value = truthy_or_null(Some(previous));
    if let Err(error) = state
        .store
        .set_merge(DISPATCH_PATH, json!({"lastDispatchAt": value}))
        .await
    {
        error!("⚠️  Failed to release the dispatch slot: {}", error_message(&error));
    }
}

/// Replace the token in a text that may end up in a response (never echo it).
fn scrub(text: &str, token: &str) -> String {
    if token.is_empty() { text.to_string() } else { text.replace(token, "[redacted]") }
}

/// Result of `dispatch_prefetch`; serializes to the JSON of the Node admin route
/// (`result` tells the variant, `httpStatus` the HTTP status of the answer).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "result", rename_all_fields = "camelCase")]
pub enum DispatchOutcome {
    #[serde(rename = "not_configured")]
    NotConfigured { http_status: u16, missing: Vec<String> },
    #[serde(rename = "rate_limited")]
    RateLimited { http_status: u16, retry_after_sec: i64, last_dispatch_at: Value },
    #[serde(rename = "ok")]
    Dispatched {
        http_status: u16,
        github_status: u16,
        #[serde(rename = "ref")]
        git_ref: String,
        workflow_run_id: Value,
        html_url: Option<String>,
    },
    #[serde(rename = "github_error")]
    GithubError { http_status: u16, github_status: Option<u16>, message: String },
}

/// Start prefetch.yml now via the GitHub REST API
/// (POST /repos/{owner}/{repo}/actions/workflows/{workflow_id}/dispatches,
/// body { ref }). API version 2026-03-10 answers 200 with workflow_run_id,
/// run_url and html_url; older versions answer 204 without a body - both are
/// success. The token needs the fine-grained permission "Actions: write".
pub async fn dispatch_prefetch(state: &AppState) -> AppResult<DispatchOutcome> {
    let config = dispatch_config(&state.config);
    if !config.missing.is_empty() {
        return Ok(DispatchOutcome::NotConfigured {
            http_status: 503,
            missing: config.missing.iter().map(|m| m.to_string()).collect(),
        });
    }

    let previous = match claim_dispatch_slot(state, state.clock.now()).await? {
        Claim::Busy { previous, retry_after_sec } => {
            return Ok(DispatchOutcome::RateLimited {
                http_status: 429,
                retry_after_sec,
                last_dispatch_at: previous,
            });
        }
        Claim::Claimed { previous } => previous,
    };

    // The repo and workflow names were checked by dispatch_config, so they need no escaping.
    let url = format!(
        "{GITHUB_API}/repos/{}/actions/workflows/{}/dispatches",
        config.repo, config.workflow
    );
    let request = HttpRequest::post(url, json!({"ref": config.git_ref}).to_string())
        .header("Authorization", &format!("Bearer {}", config.token))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
        .header("User-Agent", "lepsi-rozvrh-admin")
        .header("Content-Type", "application/json");
    let request = HttpRequest { timeout_ms: Some(GITHUB_TIMEOUT_MS), ..request };

    let response = match state.http.send(request).await {
        Ok(response) => response,
        Err(error) => {
            release_dispatch_slot(state, &previous).await;
            return Ok(DispatchOutcome::GithubError {
                http_status: 502,
                github_status: None,
                message: js_slice(&scrub(&error_message(&error), &config.token), 300),
            });
        }
    };
    // An unparsable body is reported as its own text (first 300 units), as in the Node code.
    let body: Option<Value> = if response.body.is_empty() {
        None
    } else {
        Some(
            serde_json::from_str(&response.body)
                .unwrap_or_else(|_| json!({"message": js_slice(&response.body, 300)})),
        )
    };

    if response.status == 200 || response.status == 204 {
        let field = |name: &str| body.as_ref().and_then(|b| b.get(name));
        return Ok(DispatchOutcome::Dispatched {
            http_status: 200,
            github_status: response.status,
            git_ref: config.git_ref,
            workflow_run_id: truthy_or_null(field("workflow_run_id")),
            html_url: field("html_url").and_then(Value::as_str).map(str::to_string),
        });
    }

    // No run was started, so the slot is given back for a corrected retry.
    release_dispatch_slot(state, &previous).await;
    let message = body
        .as_ref()
        .and_then(|b| b.get("message"))
        .filter(|m| truthy(m))
        .map_or_else(String::new, js_to_string);
    Ok(DispatchOutcome::GithubError {
        http_status: 502,
        github_status: Some(response.status),
        message: js_slice(&scrub(&message, &config.token), 300),
    })
}

// ───────────────────────────────────────────────────────────────────────────
// tests (port of test/admin.test.js and test/health.test.js; the cases about
// AttemptLimiter, clientIp and the HTTP routes are left out)
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AppResult;
    use crate::state::TestState;
    use crate::store::{MemoryStore, Store};
    use async_trait::async_trait;
    use chrono::{TimeDelta, TimeZone};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    const SECRET: &str = "admin-test-secret-0123456789";
    const USER_A: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
    const USER_B: &str = "anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70";
    const DISPATCH_URL: &str = "https://api.github.com/repos/hatcyk/hezci_rozvrhy/actions/workflows/prefetch.yml/dispatches";

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 4, 9, 0, 0).unwrap()
    }

    /// The ISO time `minutes` before the test's "now" (negative: after it).
    fn ago(minutes: i64) -> String {
        iso(now() - TimeDelta::minutes(minutes))
    }

    fn config(extra: &[(&str, &str)]) -> Config {
        let mut raw: HashMap<String, String> = HashMap::new();
        raw.insert("ADMIN_SECRET".into(), SECRET.into());
        raw.insert("GITHUB_DISPATCH_TOKEN".into(), "github_pat_synthetic".into());
        raw.insert("GITHUB_REPO".into(), "hatcyk/hezci_rozvrhy".into());
        for (k, v) in extra {
            raw.insert(k.to_string(), v.to_string());
        }
        Config::from_map(raw)
    }

    fn test_state(extra: &[(&str, &str)]) -> TestState {
        TestState::new(config(extra), now())
    }

    fn run(job: &str, minutes_ago: i64, extra: Value) -> Value {
        let mut doc = json!({
            "job": job,
            "trigger": "schedule",
            "startedAt": ago(minutes_ago),
            "finishedAt": ago(minutes_ago - 1),
            "durationMs": 60000,
            "status": "ok",
            "counts": {},
            "error": null,
        });
        if let (Some(target), Some(extra)) = (doc.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                target.insert(key.clone(), value.clone());
            }
        }
        doc
    }

    /// The fixture of test/admin.test.js.
    async fn seed(t: &TestState) {
        let store = &t.state.store;
        let user_a = format!("users/{USER_A}");
        let user_b = format!("users/{USER_B}");
        let docs = vec![
            ("system/health", json!({"lastRunAt": ago(10), "lastSuccessAt": ago(10), "lastStatus": "ok", "consecutiveFailures": 0, "lastError": null, "updatedAt": ago(10)})),
            ("runs/p1", run("prefetch", 10, json!({"counts": {"changesDetected": 3}}))),
            ("runs/p2", run("prefetch", 25, json!({"counts": {"changesDetected": 1}}))),
            ("runs/p3", run("prefetch", 70, json!({"trigger": "dispatch", "counts": {"changesDetected": 0}}))),
            ("runs/p-old", run("prefetch", 60 * 24 * 9, json!({}))),
            ("runs/n1", run("notify", 5, json!({"counts": {"processed": 2, "sent": 4}}))),
            ("runs/n2", run("notify", 60 * 24 * 2, json!({"counts": {"processed": 1, "sent": 2}}))),
            ("runs/n-old", run("notify", 60 * 24 * 8, json!({"counts": {"processed": 1, "sent": 100}}))),
            ("runs/r1", run("reminders", 2, json!({"counts": {"sent": 7, "users": 7}}))),
            ("runs/c1", run("cleanup", 600, json!({"status": "error", "error": "synthetic"}))),
            (user_a.as_str(), json!({"tokens": ["fcm-secret-token-a"], "notificationsEnabled": true, "hasReminders": true, "watchedKeys": ["Class_ZL_Actual"], "watchedTypes": ["Class"]})),
            (user_b.as_str(), json!({"tokens": [], "notificationsEnabled": false, "hasReminders": false, "watchedKeys": ["Teacher_T1_Actual", "Class_ZL_Next"], "watchedTypes": ["Class", "Teacher"]})),
            ("changes/Class_ZL_Actual_1", json!({
                "timetable": {"type": "Class", "id": "ZL", "name": "2.A", "scheduleType": "Actual"}, "weekStart": "2026-11-02",
                "changes": [{"type": "substitution", "day": 2, "hour": 3, "description": "Suplování: Matematika"}, {"type": "room_change", "day": 2, "hour": 4, "description": "Změna učebny"}],
                "timestamp": ago(9), "sent": true, "sentAt": ago(5), "sentToUsers": 1, "sentToDevices": 1,
            })),
            ("changes/Class_ZL_Next_2", json!({
                "timetable": {"type": "Class", "id": "ZL", "name": "2.A", "scheduleType": "Next"}, "weekStart": "2026-11-09",
                "changes": [{"type": "lesson_removed", "day": 0, "hour": 1, "description": "Odpadla hodina"}], "timestamp": ago(8), "sent": false,
            })),
            ("changes/Class_ZK_Actual_3", json!({
                "timetable": {"type": "Class", "id": "ZK", "name": "1.A", "scheduleType": "Actual"}, "weekStart": "2026-11-02",
                "changes": [], "timestamp": ago(30), "sent": true, "sentAt": ago(25), "sentToUsers": 0, "sentToDevices": 0,
            })),
        ];
        for (path, data) in docs {
            store.set(path, data).await.unwrap();
        }
    }

    /// The store of the Node tests' `_failQuery`: queries on `runs` that filter by job and
    /// need the composite index fail with FAILED_PRECONDITION. Also records which collections
    /// were listed (documents read, as opposed to counts), and can fail every `add`.
    struct Faulty {
        inner: Arc<MemoryStore>,
        missing_index: bool,
        failing_add: bool,
        listed: Mutex<Vec<String>>,
    }

    impl Faulty {
        fn new(inner: Arc<MemoryStore>, missing_index: bool, failing_add: bool) -> Self {
            Self { inner, missing_index, failing_add, listed: Mutex::new(Vec::new()) }
        }
    }

    #[async_trait]
    impl Store for Faulty {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            self.inner.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
            self.listed.lock().unwrap().push(collection.to_string());
            let needs_index = self.missing_index
                && collection == "runs"
                && query.filters.iter().any(|(field, _, _)| field == "job")
                && !query.order_by.is_empty();
            if needs_index {
                return Err(AppError::Store(
                    "9 FAILED_PRECONDITION: The query requires an index. You can create it here: https://console.firebase.google.com/...".into(),
                ));
            }
            self.inner.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.inner.count(collection, query).await
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
            self.inner.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            if self.failing_add {
                return Err(AppError::Store("UNAVAILABLE".into()));
            }
            self.inner.add(collection, data).await
        }
    }

    /// The application state with another store, everything else as in `t`.
    fn with_store(t: &TestState, store: Arc<dyn Store>) -> AppState {
        AppState { store, ..t.state.clone() }
    }

    fn ids(value: &Value) -> Vec<String> {
        value
            .as_array()
            .map(|items| items.iter().filter_map(|i| i.get("id").and_then(Value::as_str).map(str::to_string)).collect())
            .unwrap_or_default()
    }

    fn strs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn audit_docs(t: &TestState) -> Vec<Value> {
        t.store
            .dump()
            .into_iter()
            .filter(|(path, _)| path.starts_with("audit/"))
            .map(|(_, data)| data)
            .collect()
    }

    #[tokio::test]
    async fn health_reports_data_age_and_last_run_of_each_job() {
        let t = test_state(&[]);
        seed(&t).await;
        let body = get_health_overview(&t.state).await.unwrap();
        assert_eq!(body["status"]["isHealthy"], json!(true));
        assert_eq!(body["status"]["dataAgeMin"], json!(10));
        assert_eq!(body["health"]["lastStatus"], json!("ok"));
        assert_eq!(body["lastRuns"]["prefetch"]["id"], json!("p1"));
        assert_eq!(body["lastRuns"]["notify"]["id"], json!("n1"));
        assert_eq!(body["lastRuns"]["reminders"]["id"], json!("r1"));
        assert_eq!(body["lastRuns"]["cleanup"]["status"], json!("error"));
        assert_eq!(body["indexMissing"], json!(false));
        assert_eq!(body["now"], json!(iso(now())));
    }

    #[tokio::test]
    async fn runs_filter_by_job_cap_the_limit_and_reject_unknown_jobs() {
        let t = test_state(&[]);
        seed(&t).await;
        let prefetch = list_runs(&t.state, Some("prefetch"), None).await.unwrap();
        assert_eq!(ids(&prefetch["runs"]), strs(&["p1", "p2", "p3", "p-old"]));
        let all = list_runs(&t.state, None, Some("3")).await.unwrap();
        assert_eq!(ids(&all["runs"]), strs(&["r1", "n1", "p1"]));
        assert_eq!(list_runs(&t.state, None, Some("5000")).await.unwrap()["limit"], json!(100));
        match list_runs(&t.state, Some("hack"), None).await {
            Err(AppError::BadRequest(message)) => {
                assert_eq!(message, "Unknown job (allowed: prefetch, notify, reminders, cleanup)")
            }
            other => panic!("expected a bad request, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn runs_without_the_composite_index_fall_back_and_say_so() {
        let t = test_state(&[]);
        seed(&t).await;
        let state = with_store(&t, Arc::new(Faulty::new(t.store.clone(), true, false)));

        let body = list_runs(&state, Some("notify"), None).await.unwrap();
        assert_eq!(body["indexMissing"], json!(true));
        assert_eq!(ids(&body["runs"]), strs(&["n1", "n2", "n-old"]));

        let health = get_health_overview(&state).await.unwrap();
        assert_eq!(health["indexMissing"], json!(true));
        assert_eq!(health["lastRuns"]["prefetch"]["id"], json!("p1"));

        let stats = get_stats(&state, 7).await.unwrap();
        assert_eq!(stats["lastDays"]["changeNotifications"], Value::Null);
        assert!(stats["problems"].as_array().unwrap().iter().any(|p| p["indexMissing"] == json!(true) && p["stat"] == json!("notify")));
        assert_eq!(stats["users"]["pushEnabled"], json!(1), "other statistics still work");
    }

    #[tokio::test]
    async fn prefetch_intervals_of_seven_days_are_ascending_with_gap_statistics() {
        let t = test_state(&[]);
        seed(&t).await;
        let body = get_prefetch_intervals(&t.state, Some("7")).await.unwrap();
        assert_eq!(body["days"], json!(7));
        let starts: Vec<&str> = body["runs"].as_array().unwrap().iter().map(|r| r["startedAt"].as_str().unwrap()).collect();
        assert_eq!(starts, vec![ago(70), ago(25), ago(10)]);
        let mut keys: Vec<&str> = body["runs"][0].as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["durationMs", "startedAt", "status", "trigger"]);
        assert_eq!(body["stats"]["count"], json!(2));
        assert_eq!(body["stats"]["medianMin"], json!(30));
        assert_eq!(body["stats"]["maxMin"], json!(45));
        assert_eq!(body["stats"]["p95Min"], json!(43.5));
        assert_eq!(body["stats"]["longestGap"], json!({"from": ago(70), "to": ago(25), "minutes": 45}));
        assert_eq!(get_prefetch_intervals(&t.state, Some("99")).await.unwrap()["days"], json!(14));
    }

    #[test]
    fn interval_stats_of_nothing_one_run_and_many() {
        assert_eq!(
            interval_stats(&[]),
            json!({"count": 0, "medianMin": null, "p95Min": null, "maxMin": null, "longestGap": null})
        );
        assert_eq!(interval_stats(&[json!({"startedAt": ago(1)})])["count"], json!(0));
        let runs: Vec<Value> = (0..21)
            .map(|i| json!({"startedAt": ago(300 - i * 15 - if i == 20 { 60 } else { 0 })}))
            .collect();
        let stats = interval_stats(&runs);
        assert_eq!(stats["medianMin"], json!(15));
        assert_eq!(stats["maxMin"], json!(75));
    }

    #[tokio::test]
    async fn changes_newest_first_with_delivery_state_and_type_summary() {
        let t = test_state(&[]);
        seed(&t).await;
        let body = list_changes(&t.state, Some("10")).await.unwrap();
        let summary: Vec<(String, String)> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["id"].as_str().unwrap().to_string(), i["delivery"].as_str().unwrap().to_string()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("Class_ZL_Next_2".to_string(), "pending".to_string()),
                ("Class_ZL_Actual_1".to_string(), "sent".to_string()),
                ("Class_ZK_Actual_3".to_string(), "no_watchers".to_string()),
            ]
        );
        let sent = &body["items"][1];
        assert_eq!(sent["types"], json!({"substitution": 1, "room_change": 1}));
        assert_eq!(sent["changeCount"], json!(2));
        assert_eq!(sent["sentToDevices"], json!(1));
        assert_eq!(sent["preview"][0]["description"], json!("Suplování: Matematika"));
    }

    #[tokio::test]
    async fn stats_hold_counts_only_and_read_no_user_documents() {
        let t = test_state(&[]);
        seed(&t).await;
        let probe = Arc::new(Faulty::new(t.store.clone(), false, false));
        let state = with_store(&t, probe.clone());
        let body = get_stats(&state, 7).await.unwrap();
        assert_eq!(body["users"]["pushEnabled"], json!(1));
        assert_eq!(body["users"]["withReminders"], json!(1));
        assert_eq!(body["users"]["watchingByType"], json!({"Class": 2, "Teacher": 1, "Room": 0}));
        assert_eq!(body["lastDays"]["changeNotifications"], json!({"runs": 2, "total": 6}), "the 8-day-old run is outside");
        assert_eq!(body["lastDays"]["reminders"], json!({"runs": 1, "total": 7}));
        assert_eq!(body["lastDays"]["prefetch"], json!({"runs": 3, "total": 4}));
        assert_eq!(body["problems"], json!([]));
        let text = body.to_string();
        for secret in [USER_A, USER_B, "fcm-secret-token-a"] {
            assert!(!text.contains(secret), "{secret}");
        }
        assert!(!probe.listed.lock().unwrap().iter().any(|c| c == USERS_COLLECTION));
    }

    #[tokio::test]
    async fn dispatch_without_configuration_answers_not_configured() {
        let t = test_state(&[]);
        let mut raw = config(&[]);
        raw.raw.remove("GITHUB_DISPATCH_TOKEN");
        let state = AppState { config: Arc::new(raw), ..t.state.clone() };
        let outcome = dispatch_prefetch(&state).await.unwrap();
        assert_eq!(
            serde_json::to_value(&outcome).unwrap(),
            json!({"result": "not_configured", "httpStatus": 503, "missing": ["GITHUB_DISPATCH_TOKEN"]})
        );
        assert!(t.http.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dispatch_calls_github_at_most_once_per_ten_minutes_and_gives_a_failed_slot_back() {
        let t = test_state(&[]);
        let start = now() + TimeDelta::hours(1);
        t.clock.set(start);
        t.http.respond(DISPATCH_URL, 200, r#"{"workflow_run_id":42,"run_url":"https://api.github.com/x","html_url":"https://github.com/hatcyk/hezci_rozvrhy/actions/runs/42"}"#);

        let ok = dispatch_prefetch(&t.state).await.unwrap();
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            json!({"result": "ok", "httpStatus": 200, "githubStatus": 200, "ref": "main", "workflowRunId": 42,
                "htmlUrl": "https://github.com/hatcyk/hezci_rozvrhy/actions/runs/42"})
        );
        {
            let requests = t.http.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            assert_eq!(request.url, DISPATCH_URL);
            assert_eq!(request.method, "POST");
            let header = |name: &str| request.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
            assert_eq!(header("Authorization").as_deref(), Some("Bearer github_pat_synthetic"));
            assert_eq!(header("Accept").as_deref(), Some("application/vnd.github+json"));
            assert_eq!(header("X-GitHub-Api-Version").as_deref(), Some(GITHUB_API_VERSION));
            assert_eq!(serde_json::from_str::<Value>(request.body.as_deref().unwrap()).unwrap(), json!({"ref": "main"}));
            assert_eq!(request.timeout_ms, Some(GITHUB_TIMEOUT_MS));
        }
        assert!(!serde_json::to_string(&ok).unwrap().contains("github_pat"), "token never echoed");

        // 9 minutes later: limited, GitHub not called again
        t.clock.set(start + TimeDelta::minutes(9));
        let limited = dispatch_prefetch(&t.state).await.unwrap();
        assert_eq!(
            serde_json::to_value(&limited).unwrap(),
            json!({"result": "rate_limited", "httpStatus": 429, "retryAfterSec": 60, "lastDispatchAt": iso(start)})
        );
        assert_eq!(t.http.requests.lock().unwrap().len(), 1);

        // 61 s later: GitHub refuses, the slot is given back
        t.clock.set(start + TimeDelta::minutes(10) + TimeDelta::seconds(1));
        t.http.respond(DISPATCH_URL, 422, r#"{"message":"Workflow does not have workflow_dispatch trigger"}"#);
        let failed = dispatch_prefetch(&t.state).await.unwrap();
        assert_eq!(
            serde_json::to_value(&failed).unwrap(),
            json!({"result": "github_error", "httpStatus": 502, "githubStatus": 422,
                "message": "Workflow does not have workflow_dispatch trigger"})
        );

        // older API versions answer 204 without a body; the slot was given back
        t.http.respond(DISPATCH_URL, 204, "");
        let retry = dispatch_prefetch(&t.state).await.unwrap();
        assert_eq!(
            serde_json::to_value(&retry).unwrap(),
            json!({"result": "ok", "httpStatus": 200, "githubStatus": 204, "ref": "main", "workflowRunId": null, "htmlUrl": null})
        );
        assert_eq!(t.http.requests.lock().unwrap().len(), 3);

        // a network failure is a 502 without a GitHub status
        t.clock.set(start + TimeDelta::minutes(22));
        t.http.fail(DISPATCH_URL, "ECONNRESET (synthetic)");
        let network = dispatch_prefetch(&t.state).await.unwrap();
        assert_eq!(
            serde_json::to_value(&network).unwrap(),
            json!({"result": "github_error", "httpStatus": 502, "githubStatus": null, "message": "ECONNRESET (synthetic)"})
        );
        assert_eq!(t.http.requests.lock().unwrap().len(), 4);
    }

    #[test]
    fn dispatch_config_takes_custom_ref_and_workflow_and_rejects_bad_repos() {
        let c = dispatch_config(&config(&[
            ("GITHUB_REPO", "a/b"),
            ("GITHUB_DISPATCH_REF", "dev"),
            ("GITHUB_DISPATCH_WORKFLOW", "x.yml"),
        ]));
        assert_eq!((c.git_ref.as_str(), c.workflow.as_str()), ("dev", "x.yml"));
        assert!(c.missing.is_empty());
        let bad = dispatch_config(&config(&[("GITHUB_REPO", "a/../../b")]));
        assert_eq!(bad.missing, vec!["GITHUB_REPO"]);
        let debug = format!("{c:?}");
        assert!(!debug.contains("github_pat"), "the token stays out of debug output");
    }

    #[tokio::test]
    async fn audit_records_every_write_and_lists_the_newest_first() {
        let t = test_state(&[]);
        let state = &t.state;
        for (i, action) in ["view_stats", "view_changes", "view_audit"].iter().enumerate() {
            t.clock.set(now() + TimeDelta::seconds(i as i64));
            write_audit(state, action, None, Some(json!({"limit": 2})), Some("203.0.113.5"), Some(SECRET)).await;
        }
        let body = list_audit(state, Some("2")).await.unwrap();
        let actions: Vec<&str> = body["items"].as_array().unwrap().iter().map(|i| i["action"].as_str().unwrap()).collect();
        assert_eq!(actions, vec!["view_audit", "view_changes"]);
        let records = audit_docs(&t);
        assert_eq!(records.len(), 3);
        for record in &records {
            let hash = record["ipHash"].as_str().unwrap();
            assert_eq!(hash.len(), 16);
            assert!(!record.to_string().contains("203.0.113.5"));
            assert!(!record.to_string().contains(SECRET));
        }
    }

    #[tokio::test]
    async fn audit_write_never_fails_the_caller() {
        let t = test_state(&[]);
        let state = with_store(&t, Arc::new(Faulty::new(t.store.clone(), false, true)));
        let record = write_audit(&state, "view_health", Some("x"), None, None, None).await;
        assert_eq!(record["action"], json!("view_health"));
        assert_eq!(record["details"], Value::Null);
        assert!(record.get("ipHash").is_none());
        assert!(audit_docs(&t).is_empty());
    }

    #[tokio::test]
    async fn cleanup_deletes_only_audit_records_older_than_the_limit() {
        let t = test_state(&[]);
        t.store.set("audit/old", json!({"at": "2026-07-01T00:00:00.000Z", "action": "view_health"})).await.unwrap();
        t.store.set("audit/new", json!({"at": "2026-10-30T00:00:00.000Z", "action": "view_health"})).await.unwrap();
        let result = cleanup_old_audit(&t.state, AUDIT_KEEP_DAYS).await;
        assert_eq!(result, json!({"deleted": 1, "errors": 0}));
        let paths: Vec<String> = t.store.dump().into_iter().map(|(p, _)| p).filter(|p| p.starts_with("audit/")).collect();
        assert_eq!(paths, strs(&["audit/new"]));
    }

    #[test]
    fn hash_ip_is_stable_per_secret_and_matches_hmac_sha256() {
        assert_eq!(hash_ip(Some("203.0.113.5"), Some("a")), hash_ip(Some("203.0.113.5"), Some("a")));
        assert_ne!(hash_ip(Some("203.0.113.5"), Some("a")), hash_ip(Some("203.0.113.5"), Some("b")));
        assert_eq!(hash_ip(None, Some("a")), None);
        assert_eq!(hash_ip(Some("203.0.113.5"), None), None);
        assert_eq!(hash_ip(Some(""), Some("a")), None);
        // Known answers, computed as `printf 203.0.113.5 | openssl dgst -sha256 -hmac 'audit-ip:<secret>'`
        // (the same HMAC Node's crypto.createHmac gives).
        assert_eq!(hash_ip(Some("203.0.113.5"), Some(SECRET)).as_deref(), Some("0f6fb81841a31faa"));
        let long_secret = "x".repeat(100);
        assert_eq!(hash_ip(Some("203.0.113.5"), Some(&long_secret)).as_deref(), Some("be4bc29c02c3c462"));
    }

    #[test]
    fn missing_index_is_recognised_from_the_firestore_message() {
        assert!(is_missing_index(&AppError::Store("9 FAILED_PRECONDITION: The query requires an index.".into())));
        assert!(is_missing_index(&AppError::Store("the query requires an index".into())));
        assert!(!is_missing_index(&AppError::Store("UNAVAILABLE".into())));
    }

    #[test]
    fn js_integer_parsing_and_clamping() {
        assert_eq!(clamp_int(Some("5000"), 100, 1, 100), 100);
        assert_eq!(clamp_int(Some(" 12abc"), 100, 1, 100), 12);
        assert_eq!(clamp_int(Some("-3"), 7, 1, 14), 1);
        assert_eq!(clamp_int(Some("abc"), 7, 1, 14), 7);
        assert_eq!(clamp_int(None, 7, 1, 14), 7);
        assert_eq!(clamp_int(Some(&"9".repeat(400)), 7, 1, 14), 7, "Infinity is not finite");
    }
}

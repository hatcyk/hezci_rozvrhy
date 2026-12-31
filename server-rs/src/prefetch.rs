//! Port of `backend/prefetch.js`: downloads the definitions (classes, teachers, rooms)
//! and every timetable of Bakaláři, and stores them with the detected changes and the
//! aggregates in the document store.
//!
//! The module state of the Node code (session cookie, re-login, ...) lives in a
//! [`Session`], one per run, so runs do not see each other's state.
//! Errors are [`PrefetchError`]: the JS `Error` with its `code`, `response` and `cause`,
//! which `classify_error` and `is_retryable` look at.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Datelike, SecondsFormat, Timelike, Utc};
use futures::future::join_all;
use regex::Regex;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{error, info, warn};
use url::Url;

use crate::aggregates::{
    TimetableSnapshot, build_changes_aggregate, build_free_rooms_aggregate, same_aggregate_content,
    stable_stringify,
};
use crate::bakalari_parser::{
    ChangeInfo, DayOff, Lesson, MISSING_INDEX, REMOVED_LESSON_INFO, TimetablePage, add_days_iso,
    add_removed_lessons_from_permanent, day_off_indexes, lenient, monday_of, parse_timetable_page,
    removed_from_permanent, removed_lesson_date, standardize_group_name,
};
use crate::change_detector::{
    BaselineSource, Change, DetectOptions, Snapshot, detect_timetable_changes,
    select_comparison_baseline,
};
use crate::collate::locale_compare;
use crate::config::{Config, js_string_to_number};
use crate::error::{AppError, AppResult};
use crate::js_compat::{is_js_whitespace, js_length, js_trim};
use crate::ports::{Clock, HttpFetch, HttpRequest};
use crate::state::AppState;
use crate::store::{Doc, Op, Query, Store, Write};
use crate::timezone_manager::{format_prague_time, get_prague_time};

/// Bakaláři is the school's production server shared with every pupil and teacher.
pub const BAKALARI_BASE_URL: &str = "https://mot-spsd.bakalari.cz";
/// Parallel requests without `PREFETCH_CONCURRENCY` (see `concurrent_requests`).
pub const DEFAULT_CONCURRENCY: usize = 3;
/// Same value as `DEFAULT_CONCURRENCY`; a run uses `concurrent_requests(config)`.
pub const CONCURRENT_REQUESTS: usize = DEFAULT_CONCURRENCY;
/// Attempts per page / login, network errors only.
pub const MAX_RETRIES: u32 = 3;
/// Base retry delay outside Vercel (`default_retry_delay_ms`).
pub const DEFAULT_RETRY_DELAY_MS: u64 = 1000;
/// Base retry delay on Vercel (`default_retry_delay_ms`).
pub const VERCEL_RETRY_DELAY_MS: u64 = 2000;
pub const MAX_RETRY_DELAY_MS: u64 = 30_000;
/// Timeout of one Bakaláři request (slow responses).
pub const REQUEST_TIMEOUT_MS: u64 = 60_000;
/// Redirects followed by a GET (axios default `maxRedirects`).
pub const MAX_REDIRECTS: u32 = 5;
pub const SCHEDULE_TYPES: [&str; 3] = ["Actual", "Permanent", "Next"];
pub const AGGREGATE_COLLECTION: &str = "aggregates";
/// `{ date: 'YYYY-MM-DD' (Prague) of the last daily re-check of the permanent
/// schedules, checkedAt, pending: [docKey] that failed and are retried }`.
pub const PERMANENT_REFRESH_DOC: [&str; 2] = ["system", "permanentRefresh"];
/// Browser-like by default; `BAKALARI_USER_AGENT` replaces it.
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
/// A run in which more than this share of the timetables was not refreshed is 'partial'.
pub const PARTIAL_FAILURE_RATIO: f64 = 0.1;
/// An empty page of a later week replaces a snapshot of a week that is over only this
/// many hours after Monday 0:00 (Prague): the new week may not be published yet.
pub const EMPTY_WEEK_GRACE_HOURS: u32 = 6;
/// More such pages of one schedule type in one run than max(`EMPTY_WEEK_MASS_MIN`,
/// `EMPTY_WEEK_MASS_PERCENT` % of its tasks) are a glitch of Bakaláři: all are kept.
pub const EMPTY_WEEK_MASS_MIN: usize = 5;
pub const EMPTY_WEEK_MASS_PERCENT: usize = 15;

/// Code of a rejected login (JS `BakalariLoginError.code`).
const LOGIN_CODE: &str = "BAKALARI_LOGIN_FAILED";
const NETWORK_CODES: [&str; 12] = [
    "ECONNRESET",
    "ETIMEDOUT",
    "ECONNABORTED",
    "ECONNREFUSED",
    "ENOTFOUND",
    "EAI_AGAIN",
    "ENETUNREACH",
    "EHOSTUNREACH",
    "EPIPE",
    "ERR_NETWORK",
    "ERR_SOCKET_CONNECTION_TIMEOUT",
    "ERR_BAD_RESPONSE",
];
/// Rows of `getAll` per request in the preload.
const GET_ALL_CHUNK: usize = 50;

/// Status of a run (S4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    #[default]
    Ok,
    Partial,
    GuardNoDefinitions,
    GuardNoLessons,
    LoginFailed,
    Network,
    Error,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Ok => "ok",
            RunStatus::Partial => "partial",
            RunStatus::GuardNoDefinitions => "guard_no_definitions",
            RunStatus::GuardNoLessons => "guard_no_lessons",
            RunStatus::LoginFailed => "login_failed",
            RunStatus::Network => "network",
            RunStatus::Error => "error",
        }
    }
}

/// Error of the prefetch: the JS `Error` with `code`, the HTTP answer (`status`,
/// `retry_after`) and `cause`.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct PrefetchError {
    pub message: String,
    /// Node-style code: `BAKALARI_LOGIN_FAILED`, `ECONNRESET`, `ERR_BAD_RESPONSE`, ...
    pub code: Option<String>,
    /// Status of the HTTP answer that failed (`error.response.status` in JS).
    pub status: Option<u16>,
    /// `Retry-After` header of that answer.
    pub retry_after: Option<String>,
    /// The wrapped error (JS `cause`).
    pub cause: Option<Box<PrefetchError>>,
}

impl PrefetchError {
    pub fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            status: None,
            retry_after: None,
            cause: None,
        }
    }

    fn login(message: impl Into<String>) -> Self {
        Self {
            code: Some(LOGIN_CODE.to_string()),
            ..Self::other(message)
        }
    }
}

/// Answer of a request after the redirects were followed (axios `response`).
#[derive(Debug, Clone, PartialEq)]
pub struct PageResponse {
    pub status: u16,
    /// Lower-cased names; several `set-cookie` values are joined with "\n".
    pub headers: HashMap<String, String>,
    pub data: String,
    /// URL of the last request (axios `request.res.responseUrl`).
    pub final_url: String,
}

/// Axios config of a request: timeout and headers (User-Agent from the config).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestConfig {
    pub timeout_ms: u64,
    pub headers: Vec<(String, String)>,
}

/// Result of `assess_login_response`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginVerdict {
    pub ok: bool,
    pub reason: Option<String>,
}

/// A class, teacher or room of the definitions (`{ id, name }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entity {
    pub id: String,
    pub name: String,
}

/// Result of `fetch_definitions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Definitions {
    pub classes: Vec<Entity>,
    pub teachers: Vec<Entity>,
    pub rooms: Vec<Entity>,
}

/// Counters of a run (`stats` in JS).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunStats {
    pub total_requests: usize,
    pub success_count: usize,
    pub error_count: usize,
    pub timetables_written: usize,
    pub writes_skipped: usize,
    pub change_docs: usize,
    pub changes_detected: usize,
    pub comparisons_skipped: usize,
    pub empty_guarded: usize,
    /// Empty pages stored in place of a non-empty snapshot, not compared (`empty_page_reason`).
    pub empty_accepted: usize,
    pub aggregates_written: usize,
}

/// Outcome of `prefetch_all_data`. It never fails: the outcome is in `status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefetchResult {
    pub success: bool,
    pub status: RunStatus,
    #[serde(flatten)]
    pub stats: RunStats,
    /// Milliseconds.
    pub duration: u64,
    pub definitions_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregates_error: Option<String>,
}

/// Options of a run (`prefetchAllData(options)`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrefetchOptions {
    /// "now" of the run: the year of "D.M." dates, the September check and the Prague
    /// date of the daily permanent re-check; default `Clock::now()` at the start. The
    /// documents are stamped with `Clock::now()` when they are written, as in the JS.
    pub now: Option<DateTime<Utc>>,
    /// Base retry delay (tests use 0); default from `default_retry_delay_ms`.
    pub retry_delay_ms: Option<u64>,
}

/// Snapshot of a timetable as read from the store (`snapshotFromDoc`) or as written by
/// this run. The JS keeps the stored values as they are: it compares and copies them as
/// they are and reads their fields only where it looks into the lessons. So does this:
/// `raw` is what is compared and copied, `snap` the same lessons read field by field.
#[derive(Debug, Clone, PartialEq)]
struct StoredSnapshot {
    /// `data` as stored.
    raw: Vec<Value>,
    /// The lessons of `raw` read leniently (an element that is not an object is a
    /// lesson without fields, as the JS reads it), and the week as text.
    snap: Snapshot,
    /// An element of `data` is `null`: the JS throws (TypeError) where it reads the
    /// fields of the lessons, so does the task here.
    has_null: bool,
    /// `weekStart` as stored (null when missing).
    week_start_raw: Value,
    /// `daysOff` when it is an array; `None` when the document has none (saved before
    /// days off were stored).
    days_off: Option<Vec<Value>>,
    /// `lastUpdate` as stored (null when missing); part of the change document ID.
    last_update: Value,
}

/// A stored lesson that is not an object: the JS reads all its fields as `undefined`.
fn fieldless_lesson() -> Lesson {
    Lesson {
        day: MISSING_INDEX,
        day_name: String::new(),
        date: None,
        hour: MISSING_INDEX,
        subject: String::new(),
        teacher: String::new(),
        room: None,
        group: None,
        theme: None,
        kind: String::new(),
        changed: false,
        change_info: None,
    }
}

impl StoredSnapshot {
    fn new(raw: Vec<Value>, week_start_raw: Value, days_off: Option<Vec<Value>>, last_update: Value) -> Self {
        let lessons = raw
            .iter()
            .map(|item| lenient::lesson_of(item).unwrap_or_else(fieldless_lesson))
            .collect();
        Self {
            has_null: raw.iter().any(Value::is_null),
            snap: Snapshot {
                lessons,
                week_start: week_start_raw.as_str().map(str::to_string),
            },
            raw,
            week_start_raw,
            days_off,
            last_update,
        }
    }

    /// Days off as `dayOffIndexes` / the reminders read them.
    fn typed_days_off(&self) -> Option<Vec<DayOff>> {
        self.days_off
            .as_ref()
            .map(|items| items.iter().filter_map(lenient::day_off_of).collect())
    }
}

/// The TypeError the JS throws where it reads a field of a `null` stored lesson.
fn null_lesson_error(property: &str) -> PrefetchError {
    PrefetchError::other(format!("Cannot read properties of null (reading '{property}')"))
}

/// Session of one run: the cookie of Bakaláři, its generation and the state of the
/// one re-login of the run (the module-level variables of the JS code).
pub struct Session<'a> {
    config: &'a Config,
    http: &'a dyn HttpFetch,
    /// Base of the retry backoff.
    pub retry_delay_ms: u64,
    state: Mutex<SessionState>,
    /// Serialises the re-login (JS shares one promise between the requests in flight).
    renewal: tokio::sync::Mutex<()>,
    empty_page_logged: AtomicBool,
}

#[derive(Debug, Default)]
struct SessionState {
    cookie: Option<String>,
    /// Bumped with every successful login.
    generation: u64,
    renewal_started: bool,
    /// Set when the re-login failed: nothing else may log in or download in this run.
    lost: Option<PrefetchError>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<'a> Session<'a> {
    pub fn new(config: &'a Config, http: &'a dyn HttpFetch, retry_delay_ms: u64) -> Self {
        Self {
            config,
            http,
            retry_delay_ms,
            state: Mutex::new(SessionState::default()),
            renewal: tokio::sync::Mutex::new(()),
            empty_page_logged: AtomicBool::new(false),
        }
    }

    fn cached_cookie(&self) -> Option<String> {
        lock(&self.state).cookie.clone()
    }

    fn generation(&self) -> u64 {
        lock(&self.state).generation
    }

    fn store_cookie(&self, cookie: String) {
        let mut state = lock(&self.state);
        state.cookie = Some(cookie);
        state.generation += 1;
    }

    fn drop_cookie(&self) {
        lock(&self.state).cookie = None;
    }

    fn lost(&self) -> Option<PrefetchError> {
        lock(&self.state).lost.clone()
    }

    fn set_lost(&self, error: PrefetchError) {
        lock(&self.state).lost = Some(error);
    }

    /// Returns the previous value of the flag (`renewal_started` in JS).
    fn start_renewal(&self) -> bool {
        std::mem::replace(&mut lock(&self.state).renewal_started, true)
    }
}

/// Default base retry delay: 2 s on Vercel, 1 s elsewhere.
pub fn default_retry_delay_ms(config: &Config) -> u64 {
    if config.vercel {
        VERCEL_RETRY_DELAY_MS
    } else {
        DEFAULT_RETRY_DELAY_MS
    }
}

/// Parallel requests: `parseInt(PREFETCH_CONCURRENCY, 10)` when it is a positive
/// number, else 3. (A negative value makes the JS loop forever; it is 3 here.)
pub fn concurrent_requests(config: &Config) -> usize {
    config
        .prefetch_concurrency
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_CONCURRENCY)
}

/// Axios-like request config: timeout, User-Agent (`BAKALARI_USER_AGENT`), the browser
/// headers and `Connection: close`, then the extra headers.
pub fn request_config(config: &Config, extra_headers: &[(&str, &str)]) -> RequestConfig {
    let user_agent = config
        .bakalari_user_agent
        .clone()
        .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string());
    let mut headers: Vec<(String, String)> = vec![
        ("User-Agent".to_string(), user_agent),
        (
            "Accept".to_string(),
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
        ),
        ("Accept-Language".to_string(), "cs,en;q=0.9".to_string()),
        ("Connection".to_string(), "close".to_string()),
    ];
    headers.extend(
        extra_headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string())),
    );
    RequestConfig {
        timeout_ms: REQUEST_TIMEOUT_MS,
        headers,
    }
}

/// `Set-Cookie` values → `(name, value)` in order. Splits at the FIRST "=" only (session
/// cookies are often base64 with "=" padding). A repeated name keeps its first position.
pub fn parse_set_cookies(set_cookie: Option<&str>) -> Vec<(String, String)> {
    let mut cookies: Vec<(String, String)> = Vec::new();
    for header in set_cookie.unwrap_or("").split('\n') {
        let name_value = header.split(';').next().unwrap_or("");
        let Some(eq) = name_value.find('=') else {
            continue;
        };
        if eq == 0 {
            continue;
        }
        let name = js_trim(&name_value[..eq]).to_string();
        let value = js_trim(&name_value[eq + 1..]).to_string();
        set_cookie_value(&mut cookies, name, value);
    }
    cookies
}

fn set_cookie_value(cookies: &mut Vec<(String, String)>, name: String, value: String) {
    match cookies.iter_mut().find(|(existing, _)| *existing == name) {
        Some(entry) => entry.1 = value,
        None => cookies.push((name, value)),
    }
}

/// `name=value; name=value` of the cookies, in order.
fn cookie_header(cookies: &[(String, String)]) -> String {
    cookies
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

static LOGIN_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^/login(?:/|$)").expect("static regex"));
static LOGIN_LOCATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)/login(?:[/?#]|$)").expect("static regex"));

/// Path of a URL (relative to the Bakaláři base); "" when it cannot be read.
fn url_path(url: &str) -> String {
    Url::parse(BAKALARI_BASE_URL)
        .and_then(|base| base.join(url))
        .map(|resolved| resolved.path().to_string())
        .unwrap_or_default()
}

static PASSWORD_INPUT: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(r#"input[type="password"], input[name="password"]"#).expect("static selector")
});
static CSRF_INPUT: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(r#"input[name="__RequestVerificationToken"]"#).expect("static selector")
});
static CLASS_OPTIONS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("#selectedClass option").expect("static selector"));
static TEACHER_OPTIONS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("#selectedTeacher option").expect("static selector"));
static ROOM_OPTIONS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("#selectedRoom option").expect("static selector"));

/// True when an HTML page contains a password field, i.e. it is (again) the login form.
pub fn looks_like_login_page(html: &str) -> bool {
    if html.is_empty() {
        return false;
    }
    Html::parse_document(html)
        .select(&PASSWORD_INPUT)
        .next()
        .is_some()
}

/// Decide whether the POST /login answer means "logged in" (see the JS for the reasons).
/// `None` (no answer) is a rejection.
pub fn assess_login_response(response: Option<&PageResponse>) -> LoginVerdict {
    let status = response.map_or(0, |r| r.status);
    let location = response
        .and_then(|r| r.headers.get("location"))
        .cloned()
        .unwrap_or_default();
    if (300..400).contains(&status) && LOGIN_LOCATION.is_match(&location) {
        return LoginVerdict {
            ok: false,
            reason: Some(format!("redirected back to {location}")),
        };
    }
    let data = response.map_or("", |r| r.data.as_str());
    if looks_like_login_page(data) {
        return LoginVerdict {
            ok: false,
            reason: Some("login form returned again (wrong username or password?)".to_string()),
        };
    }
    let set_cookie = response
        .and_then(|r| r.headers.get("set-cookie"))
        .map(String::as_str);
    if parse_set_cookies(set_cookie).is_empty() {
        return LoginVerdict {
            ok: false,
            reason: Some("no session cookie in the response".to_string()),
        };
    }
    LoginVerdict {
        ok: true,
        reason: None,
    }
}

/// Code of a transport failure: a known code named in the message, else a timeout or a
/// generic network error.
fn network_code(message: &str) -> &'static str {
    NETWORK_CODES
        .iter()
        .copied()
        .find(|code| message.contains(code))
        .unwrap_or(if message.contains("timeout") {
            "ECONNABORTED"
        } else {
            "ERR_NETWORK"
        })
}

fn transport_error(error: AppError) -> PrefetchError {
    match error {
        AppError::Upstream(message) => PrefetchError {
            code: Some(network_code(&message).to_string()),
            ..PrefetchError::other(message)
        },
        other => PrefetchError::other(other.to_string()),
    }
}

fn store_error(error: AppError) -> PrefetchError {
    match error {
        AppError::Store(message) => PrefetchError::other(message),
        other => PrefetchError::other(other.to_string()),
    }
}

/// "The answer has a status outside 2xx" (axios: `Request failed with status code N`).
fn http_error(page: &PageResponse) -> PrefetchError {
    PrefetchError {
        message: format!("Request failed with status code {}", page.status),
        code: Some(
            if page.status >= 500 {
                "ERR_BAD_RESPONSE"
            } else {
                "ERR_BAD_REQUEST"
            }
            .to_string(),
        ),
        status: Some(page.status),
        retry_after: page.headers.get("retry-after").cloned(),
        cause: None,
    }
}

/// Network trouble or an overloaded server may pass; a 4xx answer will not.
fn is_retryable(error: &PrefetchError) -> bool {
    if error.code.as_deref() == Some(LOGIN_CODE) {
        return false;
    }
    match error.status {
        None => true,
        Some(status) => status == 429 || status >= 500,
    }
}

/// Exponential backoff (base, 2×base, …), honouring Retry-After up to 30 s.
fn retry_delay(session: &Session<'_>, error: &PrefetchError, attempt: u32) -> u64 {
    let base = session
        .retry_delay_ms
        .saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1)));
    // JS `Number(header)`: "" is 0, " 5 " is 5, "0x10" is 16, an HTTP date is NaN.
    let retry_after = error
        .retry_after
        .as_deref()
        .map(js_string_to_number)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0);
    let wanted = match retry_after {
        Some(seconds) => (base as f64).max(seconds * 1000.0),
        None => base as f64,
    };
    wanted.min(MAX_RETRY_DELAY_MS as f64) as u64
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// One request with redirects followed (`max_redirects` times at most, like axios
/// `maxRedirects`; 0 = the 3xx answer is returned as it is). The cookies are not
/// changed by the redirects; `Cookie` is dropped when the host changes.
async fn send(
    session: &Session<'_>,
    method: &str,
    url: &str,
    config: &RequestConfig,
    body: Option<String>,
    max_redirects: u32,
) -> Result<PageResponse, PrefetchError> {
    let mut url = url.to_string();
    let mut headers = config.headers.clone();
    let mut redirects = 0u32;
    loop {
        let request = HttpRequest {
            method: method.to_string(),
            url: url.clone(),
            headers: headers.clone(),
            body: body.clone(),
            timeout_ms: Some(config.timeout_ms),
        };
        let reply = session.http.send(request).await.map_err(transport_error)?;
        let page = PageResponse {
            status: reply.status,
            headers: reply.headers,
            data: reply.body,
            final_url: url.clone(),
        };
        let is_redirect = matches!(page.status, 301 | 302 | 303 | 307 | 308);
        let location = page.headers.get("location").cloned();
        match location {
            Some(location) if is_redirect && max_redirects > 0 => {
                if redirects >= max_redirects {
                    return Err(PrefetchError::other("Maximum number of redirects exceeded"));
                }
                let current =
                    Url::parse(&url).map_err(|_| PrefetchError::other("Invalid request URL"))?;
                let next = current.join(&location).map_err(|_| {
                    PrefetchError::other(format!("Invalid redirect location {location}"))
                })?;
                if next.host_str() != current.host_str() {
                    headers.retain(|(name, _)| !name.eq_ignore_ascii_case("cookie"));
                }
                url = next.to_string();
                redirects += 1;
            }
            _ => return Ok(page),
        }
    }
}

/// GET that accepts only 2xx (following up to `MAX_REDIRECTS` redirects).
async fn fetch_once(
    session: &Session<'_>,
    url: &str,
    options: &RequestConfig,
) -> Result<PageResponse, PrefetchError> {
    let page = send(session, "GET", url, options, None, MAX_REDIRECTS).await?;
    if (200..300).contains(&page.status) {
        Ok(page)
    } else {
        Err(http_error(&page))
    }
}

/// GET with retries on network errors, 429 and 5xx (not on other 4xx).
pub async fn fetch_with_retry(
    session: &Session<'_>,
    url: &str,
    options: &RequestConfig,
    retries: u32,
) -> Result<PageResponse, PrefetchError> {
    let mut attempt = 1u32;
    loop {
        match fetch_once(session, url, options).await {
            Ok(page) => return Ok(page),
            Err(error) => {
                if attempt >= retries || !is_retryable(&error) {
                    return Err(error);
                }
                let delay = retry_delay(session, &error, attempt);
                warn!(
                    "Retry {}/{} for {} in {} ms: {}",
                    attempt,
                    retries.saturating_sub(1),
                    url,
                    delay,
                    error.message
                );
                sleep_ms(delay).await;
            }
        }
        attempt += 1;
    }
}

/// The page is the login form: the server redirected to /login, or it returned the
/// form without the class picker.
fn is_login_page_response(response: &PageResponse) -> bool {
    let path = url_path(&response.final_url);
    let has_picker = response.data.contains("selectedClass");
    LOGIN_PATH.is_match(&path) || (!has_picker && looks_like_login_page(&response.data))
}

fn assert_not_login_page(
    session: &Session<'_>,
    response: &PageResponse,
    what: &str,
) -> Result<(), PrefetchError> {
    if is_login_page_response(response) {
        session.drop_cookie();
        return Err(PrefetchError::login(format!(
            "Bakalari returned the login page for {what} - session not accepted"
        )));
    }
    Ok(())
}

/// The re-login of the run failed: every further download fails here, without
/// touching the server. The error keeps its kind (rejected login / network).
fn assert_session_not_lost(session: &Session<'_>, what: &str) -> Result<(), PrefetchError> {
    let Some(lost) = session.lost() else {
        return Ok(());
    };
    let message = format!(
        "Bakalari session lost and the re-login failed ({}) - {what} not downloaded",
        lost.message
    );
    if lost.code.as_deref() == Some(LOGIN_CODE) {
        return Err(PrefetchError::login(message));
    }
    Err(PrefetchError {
        message,
        code: lost.code.clone(),
        status: None,
        retry_after: None,
        cause: Some(Box::new(lost)),
    })
}

/// Percent-encoding of `application/x-www-form-urlencoded` (URLSearchParams).
fn form_urlencode(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(name, value)| format!("{}={}", form_encode(name), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn form_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'*' | b'-' | b'.' | b'_' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => {
                out.push(char::from(byte))
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Value of the anti-forgery token of the login form ("" when there is none).
fn csrf_token(html: &str) -> String {
    Html::parse_document(html)
        .select(&CSRF_INPUT)
        .next()
        .and_then(|input| input.value().attr("value"))
        .unwrap_or("")
        .to_string()
}

/// Login to Bakaláři and return the cookie string of the run (cached for the run).
/// Rejected credentials are not retried; network errors are, `retries` times.
pub async fn login_to_bakalari(
    session: &Session<'_>,
    retries: u32,
) -> Result<String, PrefetchError> {
    if let Some(cookie) = session.cached_cookie() {
        return Ok(cookie);
    }
    let (Some(username), Some(password)) = (
        session.config.bakalari_username.clone(),
        session.config.bakalari_password.clone(),
    ) else {
        return Err(PrefetchError::login(
            "BAKALARI_USERNAME and BAKALARI_PASSWORD must be set in environment",
        ));
    };

    for attempt in 1..=retries {
        info!("🔐 Logging in to Bakalari... (attempt {attempt}/{retries})");
        let error = match login_attempt(session, &username, &password).await {
            Ok(cookie) => return Ok(cookie),
            Err(error) => error,
        };
        if error.code.as_deref() == Some(LOGIN_CODE) {
            error!("❌ {}", error.message);
            return Err(error);
        }
        let is_last_attempt = attempt == retries;
        let shown = if error.code.as_deref() == Some("ECONNRESET") {
            "Connection reset by server".to_string()
        } else {
            error.message.clone()
        };
        error!("❌ Login attempt {attempt}/{retries} failed: {shown}");
        if is_last_attempt {
            return Err(PrefetchError {
                message: format!(
                    "Bakalari login failed after {retries} attempts: {}",
                    error.message
                ),
                code: error.code.clone(),
                status: None,
                retry_after: None,
                cause: Some(Box::new(error)),
            });
        }
        let delay = retry_delay(session, &error, attempt);
        info!("⏳ Waiting {delay}ms before retry...");
        sleep_ms(delay).await;
    }
    Err(PrefetchError::other(format!(
        "Bakalari login failed after {retries} attempts"
    )))
}

/// One login: GET the form (CSRF token and cookies), POST the credentials, check the answer.
async fn login_attempt(
    session: &Session<'_>,
    username: &str,
    password: &str,
) -> Result<String, PrefetchError> {
    let login_url = format!("{BAKALARI_BASE_URL}/login");
    let page = send(
        session,
        "GET",
        &login_url,
        &request_config(session.config, &[]),
        None,
        0,
    )
    .await?;
    if page.status >= 400 {
        return Err(http_error(&page));
    }
    let mut cookies = parse_set_cookies(page.headers.get("set-cookie").map(String::as_str));
    let token = csrf_token(&page.data);

    let body = form_urlencode(&[
        ("username", username),
        ("password", password),
        ("__RequestVerificationToken", token.as_str()),
    ]);
    let cookie = cookie_header(&cookies);
    let config = request_config(
        session.config,
        &[
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Cookie", cookie.as_str()),
        ],
    );
    let answer = send(session, "POST", &login_url, &config, Some(body), 0).await?;
    if answer.status >= 400 {
        return Err(http_error(&answer));
    }
    let verdict = assess_login_response(Some(&answer));
    if !verdict.ok {
        let reason = verdict.reason.unwrap_or_default();
        return Err(PrefetchError::login(format!(
            "Bakalari login rejected: {reason}"
        )));
    }

    for (name, value) in parse_set_cookies(answer.headers.get("set-cookie").map(String::as_str)) {
        set_cookie_value(&mut cookies, name, value);
    }
    let cookie = cookie_header(&cookies);
    info!("✅ Login successful");
    session.store_cookie(cookie.clone());
    Ok(cookie)
}

/// Re-login after the session expired mid-run. ONCE per run, shared by the requests
/// in flight. Returns true when there is a newer session to retry with.
async fn renew_session(session: &Session<'_>, used_generation: u64) -> bool {
    if session.generation() != used_generation {
        return true;
    }
    let _renewal = session.renewal.lock().await;
    if session.generation() == used_generation && !session.start_renewal() {
        warn!("⚠️  Bakaláři returned the login page mid-run - logging in again (once)");
        session.drop_cookie();
        // A single attempt: the school account must not collect failed logins.
        if let Err(error) = login_to_bakalari(session, 1).await {
            error!(
                "❌ Re-login failed: {} - giving up on the rest of this run",
                error.message
            );
            session.set_lost(error);
        }
    }
    session.generation() != used_generation
}

/// Entities of the `<option>` elements of one select. As cheerio's `attr('value')`,
/// an option without a `value` attribute has its (untrimmed) text as its value; the
/// name is the trimmed text. Both must be non-empty. For teachers a blank value is
/// replaced by the name (`(!value || !value.trim()) && text`).
fn entities(document: &Html, options: &Selector, name_as_id: bool) -> Vec<Entity> {
    document
        .select(options)
        .filter_map(|option| {
            let content: String = option.text().collect();
            let name = js_trim(&content).to_string();
            let mut id = option
                .value()
                .attr("value")
                .map_or_else(|| content.clone(), str::to_string);
            if name_as_id && js_trim(&id).is_empty() && !name.is_empty() {
                id = name.clone();
            }
            (!id.is_empty() && !name.is_empty()).then_some(Entity { id, name })
        })
        .collect()
}

/// Classes, teachers and rooms of the definitions page.
fn definitions_of(html: &str) -> Definitions {
    let document = Html::parse_document(html);
    Definitions {
        classes: entities(&document, &CLASS_OPTIONS, false),
        teachers: entities(&document, &TEACHER_OPTIONS, true),
        rooms: entities(&document, &ROOM_OPTIONS, false),
    }
}

/// Fetch definitions (classes, teachers, rooms) from Bakaláři.
pub async fn fetch_definitions(session: &Session<'_>) -> Result<Definitions, PrefetchError> {
    let result = fetch_definitions_inner(session).await;
    if let Err(error) = &result {
        error!("Failed to fetch definitions: {}", error.message);
    }
    result
}

async fn fetch_definitions_inner(session: &Session<'_>) -> Result<Definitions, PrefetchError> {
    let cookie = login_to_bakalari(session, MAX_RETRIES).await?;
    let url = format!("{BAKALARI_BASE_URL}/Timetable/Public/Actual/Class/ZL");
    let config = request_config(session.config, &[("Cookie", cookie.as_str())]);
    let response = fetch_with_retry(session, &url, &config, MAX_RETRIES).await?;
    assert_not_login_page(session, &response, "definitions")?;
    Ok(definitions_of(&response.data))
}

/// Download the HTML of one timetable page, logging in again once if the session expired.
pub async fn fetch_timetable_html(
    session: &Session<'_>,
    kind: &str,
    id: &str,
    schedule_type: &str,
    date: Option<&str>,
) -> Result<String, PrefetchError> {
    let mut url = format!("{BAKALARI_BASE_URL}/Timetable/Public/{schedule_type}/{kind}/{id}");
    if let Some(date) = date {
        url.push_str(&format!("?date={date}"));
    }
    let what = format!("{kind}/{id}/{schedule_type}");
    let mut attempt = 1u32;
    loop {
        assert_session_not_lost(session, &what)?;
        let cookie = login_to_bakalari(session, MAX_RETRIES).await?;
        let generation = session.generation();
        let config = request_config(session.config, &[("Cookie", cookie.as_str())]);
        let response = fetch_with_retry(session, &url, &config, MAX_RETRIES).await?;
        // HTTP 200 with the login form: the session is not accepted.
        if !is_login_page_response(&response) {
            return Ok(response.data);
        }
        if attempt > 1 || !renew_session(session, generation).await {
            assert_session_not_lost(session, &what)?;
            return Err(PrefetchError::login(format!(
                "Bakalari returned the login page for {what} - session not accepted"
            )));
        }
        attempt += 1;
    }
}

static BODY: LazyLock<Selector> = LazyLock::new(|| Selector::parse("body").expect("static selector"));
static TITLE: LazyLock<Selector> = LazyLock::new(|| Selector::parse("title").expect("static selector"));

/// Diagnostic line logged once per run for a page without lessons.
fn empty_page_diagnostic(label: &str, html: &str, page: &TimetablePage) -> String {
    let document = Html::parse_document(html);
    let count = |selector: &str| -> usize {
        Selector::parse(selector).map_or(0, |parsed| document.select(&parsed).count())
    };
    // cheerio's `.text()` of a selection is the text of all its elements.
    let text_of = |selector: &Selector| -> String {
        document.select(selector).flat_map(|element| element.text()).collect()
    };
    // `.replace(/\s+/g, ' ').trim()`, then `.slice(0, 160)` (UTF-16 units).
    let mut text = String::new();
    for part in text_of(&BODY).split(is_js_whitespace) {
        if !part.is_empty() {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(part);
        }
    }
    let mut units = 0;
    let shown: String = text
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 160
        })
        .collect();
    let format = match page.format {
        crate::bakalari_parser::PageFormat::Embedded => "embedded",
        crate::bakalari_parser::PageFormat::Legacy => "legacy",
    };
    format!(
        "⚠️  0 lessons parsed for {label}: {} bytes, format={format}, allDaysOff={}, \
         .bk-timetable-row={}, .day-item-hover={}, [data-detail]={}, title=\"{}\", text=\"{}\"",
        js_length(html),
        page.all_days_off,
        count(".bk-timetable-row"),
        count(".day-item-hover"),
        count("[data-detail]"),
        js_trim(&text_of(&TITLE)),
        shown,
    )
}

/// Download and parse one timetable page.
pub async fn fetch_timetable_page(
    session: &Session<'_>,
    kind: &str,
    id: &str,
    schedule_type: &str,
    now: DateTime<Utc>,
) -> Result<TimetablePage, PrefetchError> {
    let result = fetch_and_parse(session, kind, id, schedule_type, now).await;
    if let Err(error) = &result {
        error!(
            "Failed to fetch timetable {kind}/{id}/{schedule_type}: {}",
            error.message
        );
    }
    result
}

async fn fetch_and_parse(
    session: &Session<'_>,
    kind: &str,
    id: &str,
    schedule_type: &str,
    now: DateTime<Utc>,
) -> Result<TimetablePage, PrefetchError> {
    let html = fetch_timetable_html(session, kind, id, schedule_type, None).await?;
    let mut page = parse_timetable_page(&html, now);
    if schedule_type == "Permanent" {
        // The permanent schedule is not a particular week (and has no holidays).
        page.week_start = None;
        page.days_off = Vec::new();
        for lesson in &mut page.lessons {
            lesson.date = None;
        }
    }
    if page.lessons.is_empty() && !session.empty_page_logged.swap(true, Ordering::Relaxed) {
        let label = format!("{kind}/{id}/{schedule_type}");
        warn!("{}", empty_page_diagnostic(&label, &html, &page));
    }
    Ok(page)
}

/// Snapshot from its document (`snapshotFromDoc`): None when missing or when its `data`
/// is not an array. The lessons are kept as stored (see `StoredSnapshot`).
fn snapshot_from_doc(doc: Option<&Doc>) -> Option<StoredSnapshot> {
    let data = &doc?.data;
    let lessons = data.get("data")?.as_array()?.clone();
    let field = |key: &str| data.get(key).cloned().unwrap_or(Value::Null);
    Some(StoredSnapshot::new(
        lessons,
        field("weekStart"),
        data.get("daysOff").and_then(Value::as_array).cloned(),
        field("lastUpdate"),
    ))
}

/// SHA-1 digest. Only for the change document IDs, which the Node code derives with
/// SHA-1, so that a change stored by either server is recognised by the other.
fn sha1(data: &[u8]) -> [u8; 20] {
    use sha1::Digest;
    sha1::Sha1::digest(data).into()
}

/// Deterministic ID of a change document: the timetable + a hash of the baseline
/// snapshot's version (its lastUpdate and week) and of what changed. Two overlapping
/// runs find the same changes and get the same ID, so the second `create` fails.
fn change_doc_id(
    doc_key: &str,
    baseline: &StoredSnapshot,
    week_start: Option<&str>,
    changes: &[Change],
) -> String {
    let fingerprint: Vec<Value> = changes
        .iter()
        .map(|change| {
            let lesson = &change.lesson;
            let detail = change
                .change
                .as_ref()
                .map(|detail| json!([detail.old_value, detail.new_value]));
            json!([
                change.kind,
                change.day,
                change.hour,
                [
                    lesson.group.clone().unwrap_or_default(),
                    lesson.subject,
                    lesson.teacher,
                    lesson.room.clone().unwrap_or_default(),
                ],
                detail,
            ])
        })
        .collect();
    let text = Value::Array(vec![
        baseline.last_update.clone(),
        baseline.week_start_raw.clone(),
        json!(week_start),
        Value::Array(fingerprint),
    ])
    .to_string();
    let digest = hex::encode(sha1(text.as_bytes()));
    format!("{doc_key}_{}", &digest[..20])
}

/// Already-exists failure of a `create` (Firestore code 6).
fn is_already_exists(error: &AppError) -> bool {
    matches!(error, AppError::Conflict(_)) || error.to_string().contains("ALREADY_EXISTS")
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn to_json<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// Stable JSON text of a value (sorted keys), for "same content" comparisons.
fn stable<T: Serialize>(value: &T) -> String {
    stable_stringify(&to_json(value))
}

/// The copy of a stored permanent lesson that marks it cancelled this week: the JS
/// `{ ...permLesson, date, type: 'removed', changed: true, changeInfo }`, every other
/// field kept as stored.
fn removed_copy(raw: &Value, typed: &Lesson, week_start: Option<&str>) -> Value {
    let mut copy = raw.as_object().cloned().unwrap_or_default();
    copy.insert("date".to_string(), json!(removed_lesson_date(week_start, typed.day)));
    copy.insert("type".to_string(), json!("removed"));
    copy.insert("changed".to_string(), json!(true));
    copy.insert(
        "changeInfo".to_string(),
        to_json(&ChangeInfo {
            raw: REMOVED_LESSON_INFO.to_string(),
            description: REMOVED_LESSON_INFO.to_string(),
        }),
    );
    Value::Object(copy)
}

/// Status of a run, from the counters and the last error. Every timetable failed →
/// the class of the error; otherwise 'partial' when more than 10 % were not refreshed.
pub fn run_status(stats: &RunStats, last_error: Option<&PrefetchError>) -> RunStatus {
    if stats.total_requests > 0 && stats.error_count == stats.total_requests {
        return classify_error(last_error);
    }
    let not_refreshed = (stats.error_count + stats.empty_guarded) as f64;
    if not_refreshed > stats.total_requests as f64 * PARTIAL_FAILURE_RATIO {
        RunStatus::Partial
    } else {
        RunStatus::Ok
    }
}

/// Map an error to the S4 run status: 'login_failed', 'network' or 'error'.
pub fn classify_error(error: Option<&PrefetchError>) -> RunStatus {
    let Some(error) = error else {
        return RunStatus::Error;
    };
    if error.code.as_deref() == Some(LOGIN_CODE) {
        return RunStatus::LoginFailed;
    }
    let cause = error.cause.as_deref().unwrap_or(error);
    let is_network_code =
        |code: Option<&str>| code.is_some_and(|code| NETWORK_CODES.contains(&code));
    if is_network_code(error.code.as_deref()) || is_network_code(cause.code.as_deref()) {
        return RunStatus::Network;
    }
    match cause.status.or(error.status) {
        Some(status) if status >= 500 || status == 429 => RunStatus::Network,
        _ => RunStatus::Error,
    }
}

/// Why an empty page may replace a non-empty snapshot (`empty_page_reason`).
///
/// An empty page is far more often a glitch than a week without lessons, so it does not
/// replace a non-empty snapshot (the guard in `process_task_inner`). Without exceptions a
/// teacher or room with a really empty week kept showing its last non-empty one until a
/// week of holidays came (21.-27. 12. 2026: 13 Actual timetables all week). Never for an
/// Actual whose stored Next of that week has lessons.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EmptyVerdict {
    /// Every stored lesson falls on a day the page marks as a day off.
    DaysOff,
    /// The stored week is over and the page is about a later week; decided after the
    /// last task, when many pages do it in one run they are all kept (on 21. 12. 2026
    /// ~102 of 147 Next pages came back empty for 2.5 hours).
    WeekEnded {
        stored_week: String,
        target_week: String,
    },
}

/// Most `WeekEnded` pages of one schedule type a run accepts: max(5, 15 % of its tasks
/// of that type).
fn empty_week_limit(task_count: usize) -> usize {
    EMPTY_WEEK_MASS_MIN.max(task_count * EMPTY_WEEK_MASS_PERCENT / 100)
}

/// Why the empty `page` may replace the non-empty snapshot `previous`, or None (kept).
/// `kind`: Class, Teacher or Room; `previous_next`: the stored Next of the entity
/// (Actual); `run_monday`: Monday of the week of the run (Prague); `grace_over`: at least
/// `EMPTY_WEEK_GRACE_HOURS` after its Monday 0:00.
fn empty_page_reason(
    kind: &str,
    schedule: &str,
    page: &TimetablePage,
    previous: &StoredSnapshot,
    previous_next: Option<&StoredSnapshot>,
    run_monday: &str,
    grace_over: bool,
) -> Option<EmptyVerdict> {
    if schedule != "Actual" && schedule != "Next" {
        return None;
    }
    // The Actual of a class is never accepted: its page gets the cancelled
    // lessons of the permanent schedule. Stored empty while the class has no
    // permanent schedule yet, a later empty page would be stored with them and
    // be the baseline of the week: the lessons coming back would be reported
    // as taking place after all.
    if kind == "Class" && schedule == "Actual" {
        return None;
    }
    // A page without dates is about the week of the run (Next: the week after).
    let target_week = match page.week_start.as_deref().filter(|week| !week.is_empty()) {
        Some(week) => Some(week.to_string()),
        None if schedule == "Next" => add_days_iso(run_monday, 7),
        None => Some(run_monday.to_string()),
    };
    // The stored Next of that week has lessons: they exist, the empty page is
    // suspect, and the stored snapshot stays the baseline of the week. Stored
    // empty, the Actual would only have this Next to be compared with in the
    // next run (every lesson cancelled, or the changes of the week reported a
    // second time), which `next_may_be_baseline` does not allow: the rest of the
    // week would go unreported.
    if schedule == "Actual"
        && previous_next
            .is_some_and(|next| next.snap.week_start == target_week && !next.raw.is_empty())
    {
        return None;
    }
    let stored_week = previous
        .snap
        .week_start
        .as_deref()
        .filter(|week| monday_of(week).is_some());
    // The page went back a week: the stored snapshot of the later week stays.
    // Replaced by an empty one of the earlier week, the page of its own week
    // would be compared with the Next again instead of with it.
    if stored_week
        .zip(target_week.as_deref())
        .is_some_and(|(stored, target)| stored > target)
    {
        return None;
    }
    let off_days = day_off_indexes(&page.days_off);
    if !off_days.is_empty()
        && previous
            .snap
            .lessons
            .iter()
            .all(|lesson| off_days.contains(&lesson.day))
    {
        return Some(EmptyVerdict::DaysOff);
    }
    let (Some(stored_week), Some(target_week)) = (stored_week, target_week) else {
        return None;
    };
    if !grace_over || stored_week >= target_week.as_str() {
        return None;
    }
    Some(EmptyVerdict::WeekEnded {
        stored_week: stored_week.to_string(),
        target_week,
    })
}

/// Whether the stored Next may be the baseline of an Actual page of `week_start`
/// (`select_comparison_baseline` turns to it when `previous` has no lessons). Not:
///  - for an empty page (`empty_page`: no lessons, not every day off): the rule of the
///    guard, an empty page reports nothing, holds where the guard has no snapshot to
///    keep. Compared with the Next, every lesson would be reported as cancelled (also
///    for a class, whose page gets the cancelled lessons of the permanent schedule);
///  - when `previous` is a snapshot without lessons that is not of an earlier week: of
///    that week, without a week (it may be of that week), or of a later one (the page
///    went back a week). That week's Actual was compared with the Next already, or an
///    empty page was stored without it, and the Next may have become a snapshot of that
///    week with lessons only since then. Compared with it again, the changes of the
///    week would be reported a second time, or every lesson as cancelled.
fn next_may_be_baseline(
    previous: Option<&StoredSnapshot>,
    week_start: Option<&str>,
    empty_page: bool,
) -> bool {
    if empty_page {
        return false;
    }
    let Some(previous) = previous.filter(|p| p.raw.is_empty()) else {
        return true;
    };
    let week = previous.snap.week_start.as_deref().unwrap_or("");
    !week.is_empty() && week_start.is_some_and(|page_week| week < page_week)
}

/// Group names of the classes of one run, by class ID (`classGroups`).
#[derive(Default)]
struct GroupStage {
    /// Timetable pages downloaded here, by document key (reused by the tasks).
    prefetched: HashMap<String, TimetablePage>,
    class_groups: BTreeMap<String, Vec<String>>,
    group_errors: Vec<PrefetchError>,
}

/// Download the Actual and Next timetable of one class (in this order).
async fn fetch_class_pages(
    session: &Session<'_>,
    class_id: &str,
    now: DateTime<Utc>,
) -> Result<(TimetablePage, TimetablePage), PrefetchError> {
    let actual = fetch_timetable_page(session, "Class", class_id, "Actual", now).await?;
    let next = fetch_timetable_page(session, "Class", class_id, "Next", now).await?;
    Ok((actual, next))
}

async fn extract_class_groups(
    session: &Session<'_>,
    classes: &[Entity],
    now: DateTime<Utc>,
    concurrency: usize,
) -> GroupStage {
    let mut stage = GroupStage::default();
    for chunk in classes.chunks(concurrency) {
        let results = join_all(
            chunk
                .iter()
                .map(|class| fetch_class_pages(session, &class.id, now)),
        )
        .await;
        for (class, result) in chunk.iter().zip(results) {
            match result {
                Ok((actual, next)) => {
                    // A JS Set (first-seen order), then `sort((a, b) => a.localeCompare(b))`.
                    let mut groups: Vec<String> = Vec::new();
                    let mut seen: HashSet<String> = HashSet::new();
                    for lesson in actual.lessons.iter().chain(next.lessons.iter()) {
                        if let Some(group) = lesson.group.as_deref().filter(|g| !g.is_empty()) {
                            let standardized = standardize_group_name(Some(group));
                            if !standardized.is_empty() && seen.insert(standardized.clone()) {
                                groups.push(standardized);
                            }
                        }
                    }
                    groups.sort_by(|a, b| locale_compare(a, b));
                    stage
                        .prefetched
                        .insert(format!("Class_{}_Actual", class.id), actual);
                    stage
                        .prefetched
                        .insert(format!("Class_{}_Next", class.id), next);
                    if !groups.is_empty() {
                        info!("   {}: {}", class.name, groups.join(", "));
                        stage.class_groups.insert(class.id.clone(), groups);
                    }
                }
                Err(error) => {
                    error!(
                        "   Failed to extract groups for {}: {}",
                        class.name, error.message
                    );
                    stage.group_errors.push(error);
                }
            }
        }
    }
    stage
}

/// Permanent schedules: re-checked once a day (outside September) and retried while failing.
struct PermanentPlan {
    is_september: bool,
    /// Prague date of the run ("yyyy-MM-dd").
    today: String,
    daily_due: bool,
    pending: BTreeSet<String>,
    /// Permanent documents that already hold lessons.
    existing: HashSet<String>,
    refresh_state: Value,
}

const PERMANENT_REFRESH_PATH: &str = "system/permanentRefresh";

async fn load_permanent_plan(
    store: &dyn Store,
    now: DateTime<Utc>,
) -> Result<PermanentPlan, PrefetchError> {
    let today = format_prague_time(now, "yyyy-MM-dd");
    let mut plan = PermanentPlan {
        is_september: get_prague_time(now).month() == 9,
        today: today.clone(),
        daily_due: false,
        pending: BTreeSet::new(),
        existing: HashSet::new(),
        refresh_state: json!({}),
    };
    if plan.is_september {
        return Ok(plan);
    }
    let refresh_state = store
        .get(PERMANENT_REFRESH_PATH)
        .await
        .map_err(store_error)?
        .filter(|state| !state.is_null())
        .unwrap_or_else(|| json!({}));
    plan.daily_due = refresh_state.get("date").and_then(Value::as_str) != Some(today.as_str());
    plan.pending = refresh_state
        .get("pending")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let permanent = store
        .list(
            "timetables",
            Query::new()
                .filter("scheduleType", Op::Eq, json!("Permanent"))
                .select(&["lessonCount"]),
        )
        .await
        .map_err(store_error)?;
    // Only a permanent schedule that actually has lessons counts as cached.
    for doc in permanent {
        if doc
            .data
            .get("lessonCount")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            > 0.0
        {
            plan.existing.insert(doc.id);
        }
    }
    info!(
        "📦 Found {} existing permanent schedules in cache",
        plan.existing.len()
    );
    plan.refresh_state = refresh_state;
    Ok(plan)
}

/// One timetable to download.
#[derive(Debug, Clone)]
struct Task {
    kind: &'static str,
    entity: Entity,
    schedule: &'static str,
}

fn build_tasks(definitions: &Definitions, plan: &PermanentPlan) -> (Vec<Task>, usize) {
    let groups: [(&'static str, &Vec<Entity>); 3] = [
        ("Class", &definitions.classes),
        ("Teacher", &definitions.teachers),
        ("Room", &definitions.rooms),
    ];
    let mut tasks = Vec::new();
    let mut skipped = 0;
    for (kind, entities) in groups {
        for entity in entities {
            for schedule in SCHEDULE_TYPES {
                if schedule == "Permanent" && !plan.is_september && !plan.daily_due {
                    let doc_key = format!("{kind}_{}_Permanent", entity.id);
                    if plan.existing.contains(&doc_key) && !plan.pending.contains(&doc_key) {
                        skipped += 1;
                        continue;
                    }
                }
                tasks.push(Task {
                    kind,
                    entity: entity.clone(),
                    schedule,
                });
            }
        }
    }
    (tasks, skipped)
}

/// Load the snapshots the tasks compare against, in chunks of `GET_ALL_CHUNK`.
async fn preload_snapshots(
    store: &dyn Store,
    tasks: &[Task],
) -> Result<HashMap<String, StoredSnapshot>, PrefetchError> {
    let mut wanted: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut want = |key: String| {
        if seen.insert(key.clone()) {
            wanted.push(key);
        }
    };
    for task in tasks {
        want(format!(
            "{}_{}_{}",
            task.kind, task.entity.id, task.schedule
        ));
        if task.schedule == "Actual" {
            want(format!("{}_{}_Next", task.kind, task.entity.id));
            if task.kind == "Class" {
                want(format!("{}_{}_Permanent", task.kind, task.entity.id));
            }
        }
    }
    let mut previous = HashMap::new();
    for chunk in wanted.chunks(GET_ALL_CHUNK) {
        let paths: Vec<String> = chunk
            .iter()
            .map(|key| format!("timetables/{key}"))
            .collect();
        let docs = store.get_many(&paths).await.map_err(store_error)?;
        for (key, doc) in chunk.iter().zip(docs) {
            if let Some(snapshot) = snapshot_from_doc(doc.as_ref()) {
                previous.insert(key.clone(), snapshot);
            }
        }
    }
    info!(
        "📦 Preloaded {} existing snapshots from Firestore",
        wanted.len()
    );
    Ok(previous)
}

/// Shared by the tasks of a run; the Mutex is never held across an await.
#[derive(Default)]
struct Shared {
    stats: RunStats,
    /// Snapshots as they are after the writes of this run.
    latest: HashMap<String, StoredSnapshot>,
    /// Lesson numbers of the Bakaláři hour raster (for free rooms).
    raster: Vec<i64>,
    last_task_error: Option<PrefetchError>,
    failed_permanent: Vec<String>,
    /// Empty pages of a week that ended, decided after the last task, by document key.
    ended_week_pages: HashMap<String, EmptyPage>,
}

struct TaskCtx<'a> {
    session: &'a Session<'a>,
    store: &'a dyn Store,
    /// Stamps the documents when they are written (`new Date()` in the JS).
    clock: &'a dyn Clock,
    /// "now" of the run, for the year of the "D.M." dates of the pages.
    now: DateTime<Utc>,
    total_expected: usize,
    /// Pages downloaded for the group step, by document key.
    prefetched: HashMap<String, TimetablePage>,
    /// Snapshots before this run (read-only).
    previous: HashMap<String, StoredSnapshot>,
    /// Monday of the week of the run, Prague time ("yyyy-MM-dd").
    run_monday: String,
    /// At least `EMPTY_WEEK_GRACE_HOURS` after Monday 0:00 of that week (Prague).
    empty_week_grace_over: bool,
    shared: &'a Mutex<Shared>,
}

struct ChangeWrite {
    path: String,
    data: Value,
    count: usize,
    vs_next: bool,
}

/// The timetable of a task: its document key, the stored snapshot and the start of
/// its log lines.
struct Slot<'b> {
    doc_key: &'b str,
    previous: Option<&'b StoredSnapshot>,
    progress: &'b str,
    label: &'b str,
}

/// A page without lessons that `empty_page_reason` lets replace the stored snapshot.
struct EmptyPage {
    task: Task,
    doc_key: String,
    page: TimetablePage,
    previous: StoredSnapshot,
    verdict: EmptyVerdict,
    progress: String,
    label: String,
}

/// Week, days off and lessons of a page as they are stored.
struct Prepared {
    week_start: Option<String>,
    days_off: Vec<DayOff>,
    /// The lessons to store, read as lessons (what the change detector and the
    /// aggregates look at) ...
    timetable_data: Vec<Lesson>,
    /// ... and as values (what is written and compared, `timetableData`).
    timetable_values: Vec<Value>,
    /// The stored permanent schedule whose cancelled lessons were added.
    permanent: Option<StoredSnapshot>,
    /// The page itself (before the cancelled lessons were added) has no lessons and not
    /// every day is a day off (`next_may_be_baseline`).
    empty_page: bool,
}

/// One timetable task of a batch: counters, logs and the writes. Never fails.
async fn process_task(ctx: &TaskCtx<'_>, task: &Task) {
    let progress = {
        let mut shared = lock(ctx.shared);
        shared.stats.total_requests += 1;
        format!("[{}/{}]", shared.stats.total_requests, ctx.total_expected)
    };
    let label = format!("{}/{}/{}", task.kind, task.entity.name, task.schedule);
    if let Err(error) = process_task_inner(ctx, task, &progress, &label).await {
        task_failed(ctx, task, &progress, &label, error);
    }
}

fn task_failed(ctx: &TaskCtx<'_>, task: &Task, progress: &str, label: &str, error: PrefetchError) {
    {
        let mut shared = lock(ctx.shared);
        shared.stats.error_count += 1;
        if task.schedule == "Permanent" {
            shared
                .failed_permanent
                .push(format!("{}_{}_Permanent", task.kind, task.entity.id));
        }
        shared.last_task_error = Some(error.clone());
    }
    error!("{progress} ❌ {label}: {}", error.message);
}

async fn process_task_inner(
    ctx: &TaskCtx<'_>,
    task: &Task,
    progress: &str,
    label: &str,
) -> Result<(), PrefetchError> {
    let doc_key = format!("{}_{}_{}", task.kind, task.entity.id, task.schedule);
    let page = match ctx.prefetched.get(&doc_key) {
        Some(page) => page.clone(),
        None => {
            fetch_timetable_page(
                ctx.session,
                task.kind,
                &task.entity.id,
                task.schedule,
                ctx.now,
            )
            .await?
        }
    };
    {
        let mut shared = lock(ctx.shared);
        if shared.raster.is_empty() && !page.hours.is_empty() {
            shared.raster = page.hours.clone();
        }
    }

    let previous = ctx.previous.get(&doc_key);
    // An empty page must not replace a non-empty snapshot, unless every day is a day off
    // or the page explains the empty week otherwise (`empty_page_reason`).
    if let Some(stored) =
        previous.filter(|p| page.lessons.is_empty() && !p.raw.is_empty() && !page.all_days_off)
    {
        let previous_next = if task.schedule == "Actual" {
            ctx.previous
                .get(&format!("{}_{}_Next", task.kind, task.entity.id))
        } else {
            None
        };
        let verdict = empty_page_reason(
            task.kind,
            task.schedule,
            &page,
            stored,
            previous_next,
            &ctx.run_monday,
            ctx.empty_week_grace_over,
        );
        match verdict {
            None => keep_snapshot(ctx, stored, progress, label, ""),
            Some(verdict) => {
                let entry = EmptyPage {
                    task: task.clone(),
                    doc_key,
                    page,
                    previous: stored.clone(),
                    verdict,
                    progress: progress.to_string(),
                    label: label.to_string(),
                };
                if entry.verdict == EmptyVerdict::DaysOff {
                    accept_empty_page(ctx, &entry).await?;
                } else {
                    // decided after the last task
                    lock(ctx.shared)
                        .ended_week_pages
                        .insert(entry.doc_key.clone(), entry);
                }
            }
        }
        return Ok(());
    }

    let prepared = prepare_page(ctx, task, &page)?;
    let slot = Slot {
        doc_key: &doc_key,
        previous,
        progress,
        label,
    };
    store_page(ctx, task, &slot, prepared, true).await
}

/// Week, days off and lessons of a page as they are stored.
fn prepare_page(
    ctx: &TaskCtx<'_>,
    task: &Task,
    page: &TimetablePage,
) -> Result<Prepared, PrefetchError> {
    let is_permanent = task.schedule == "Permanent";
    let week_start: Option<String> = if is_permanent {
        None
    } else {
        page.week_start.clone().filter(|week| !week.is_empty())
    };
    let days_off: Vec<DayOff> = if is_permanent {
        Vec::new()
    } else {
        page.days_off.clone()
    };
    let mut timetable_data: Vec<Lesson> = page.lessons.clone();
    let mut timetable_values: Vec<Value> = timetable_data.iter().map(to_json).collect();

    // Actual schedule of a class: add the cancelled lessons of the permanent schedule.
    let mut permanent: Option<StoredSnapshot> = None;
    if task.schedule == "Actual" && task.kind == "Class" {
        let key = format!("Class_{}_Permanent", task.entity.id);
        let stored = lock(ctx.shared)
            .latest
            .get(&key)
            .filter(|p| !p.raw.is_empty())
            .cloned();
        if let Some(stored) = stored {
            if stored.has_null {
                return Err(null_lesson_error("type"));
            }
            let lessons = &stored.snap.lessons;
            let copied = removed_from_permanent(&timetable_data, lessons, &days_off);
            timetable_data = add_removed_lessons_from_permanent(
                &timetable_data,
                lessons,
                week_start.as_deref(),
                &days_off,
            );
            // The copies keep every stored field of the permanent lesson as it is.
            let kept = timetable_data.len() - copied.len();
            timetable_values = timetable_data[..kept]
                .iter()
                .map(to_json)
                .chain(copied.iter().map(|&position| {
                    removed_copy(&stored.raw[position], &lessons[position], week_start.as_deref())
                }))
                .collect();
            permanent = Some(stored);
        }
    }
    Ok(Prepared {
        week_start,
        days_off,
        timetable_data,
        timetable_values,
        permanent,
        empty_page: page.lessons.is_empty() && !page.all_days_off,
    })
}

/// Compare a prepared page with the snapshot of the same week (unless `compare` is
/// false), store the snapshot when its content changed, count and log it.
async fn store_page(
    ctx: &TaskCtx<'_>,
    task: &Task,
    slot: &Slot<'_>,
    prepared: Prepared,
    compare: bool,
) -> Result<(), PrefetchError> {
    let Slot {
        doc_key,
        previous,
        progress,
        label,
    } = *slot;
    let Prepared {
        week_start,
        days_off,
        timetable_data,
        timetable_values,
        permanent,
        empty_page,
    } = prepared;

    let mut note = String::new();
    let mut change_write: Option<ChangeWrite> = None;
    if !compare {
        note = ", not compared: empty page accepted".to_string();
    } else {
        let previous_next = if task.schedule == "Actual"
            && next_may_be_baseline(previous, week_start.as_deref(), empty_page)
        {
            ctx.previous
                .get(&format!("{}_{}_Next", task.kind, task.entity.id))
        } else {
            None
        };
        let baseline = select_comparison_baseline(
            task.schedule,
            week_start.as_deref(),
            previous.map(|p| &p.snap),
            previous_next.map(|p| &p.snap),
        );
        let base_stored: Option<&StoredSnapshot> = match (baseline.baseline, baseline.source) {
            (Some(_), Some(BaselineSource::Same)) => previous,
            (Some(_), Some(BaselineSource::PreviousNext)) => previous_next,
            _ => None,
        };

        if let Some(base) = base_stored {
            if base.has_null {
                return Err(null_lesson_error("day"));
            }
            let metadata = json!({
                "type": task.kind,
                "id": task.entity.id,
                "name": task.entity.name,
                "scheduleType": task.schedule,
            });
            // The old Next snapshot never got the cancelled lessons; add them the same way.
            let base_lessons = match (&permanent, baseline.source) {
                (Some(permanent), Some(BaselineSource::PreviousNext)) => {
                    let base_days_off = base.typed_days_off();
                    add_removed_lessons_from_permanent(
                        &base.snap.lessons,
                        &permanent.snap.lessons,
                        week_start.as_deref(),
                        base_days_off.as_deref().unwrap_or(days_off.as_slice()),
                    )
                }
                _ => base.snap.lessons.clone(),
            };
            let changes = detect_timetable_changes(
                &base_lessons,
                &timetable_data,
                &metadata,
                &DetectOptions {
                    old_week_start: Some(base.snap.week_start.clone()),
                    new_week_start: Some(week_start.clone()),
                },
                ctx.clock.now(),
            );
            if !changes.is_empty() {
                let count = changes.len();
                let path = format!(
                    "changes/{}",
                    change_doc_id(doc_key, base, week_start.as_deref(), &changes)
                );
                change_write = Some(ChangeWrite {
                    path,
                    data: json!({
                        "timetable": metadata,
                        "weekStart": week_start,
                        "changes": changes,
                        "timestamp": iso(ctx.clock.now()),
                        "sent": false,
                    }),
                    count,
                    vs_next: baseline.source == Some(BaselineSource::PreviousNext),
                });
            }
        } else if previous.is_some_and(|p| !p.raw.is_empty()) {
            // e.g. the first run after the change of the format, or a new Next week.
            lock(ctx.shared).stats.comparisons_skipped += 1;
            note = format!(", not compared: {}", baseline.reason);
        }
    }

    // Write only if the content differs (lessons, week or days off), compared as stored.
    let days_off_values: Vec<Value> = days_off.iter().map(to_json).collect();
    let is_identical = previous.is_some_and(|p| {
        p.week_start_raw == json!(week_start)
            && stable(&p.days_off.as_deref().unwrap_or(&[])) == stable(&days_off_values)
            && stable(&p.raw) == stable(&timetable_values)
    });
    let snapshot_path = format!("timetables/{doc_key}");
    let snapshot_doc = if is_identical {
        None
    } else {
        Some(json!({
            "type": task.kind,
            "id": task.entity.id,
            "name": task.entity.name,
            "scheduleType": task.schedule,
            "weekStart": week_start,
            "daysOff": days_off_values,
            "data": timetable_values,
            "lessonCount": timetable_values.len(),
            "lastUpdate": iso(ctx.clock.now()),
        }))
    };

    // The change document and its snapshot go in ONE batch. An existing change
    // document (another overlapping run stored it) is not stored twice.
    if let Some(change) = change_write {
        let mut writes = vec![Write::Create {
            path: change.path.clone(),
            data: change.data,
        }];
        if let Some(doc) = &snapshot_doc {
            writes.push(Write::Set {
                path: snapshot_path.clone(),
                data: doc.clone(),
                merge: false,
            });
        }
        match ctx.store.batch(writes).await {
            Ok(()) => {
                {
                    let mut shared = lock(ctx.shared);
                    shared.stats.change_docs += 1;
                    shared.stats.changes_detected += change.count;
                }
                let vs = if change.vs_next {
                    " (vs. last run's Next of the same week)"
                } else {
                    ""
                };
                info!(
                    "{progress} 🔔 {} changes detected for {}{vs}",
                    change.count, task.entity.name
                );
            }
            Err(error) if is_already_exists(&error) => {
                info!("{progress} ⏭️  {label}: changes already recorded by another run");
                if let Some(doc) = &snapshot_doc {
                    ctx.store
                        .set(&snapshot_path, doc.clone())
                        .await
                        .map_err(store_error)?;
                }
            }
            Err(error) => return Err(store_error(error)),
        }
    } else if let Some(doc) = &snapshot_doc {
        ctx.store
            .set(&snapshot_path, doc.clone())
            .await
            .map_err(store_error)?;
    }

    if snapshot_doc.is_some() {
        {
            let mut shared = lock(ctx.shared);
            let written = StoredSnapshot {
                raw: timetable_values,
                snap: Snapshot {
                    lessons: timetable_data,
                    week_start: week_start.clone(),
                },
                has_null: false,
                week_start_raw: json!(week_start),
                days_off: Some(days_off_values),
                last_update: Value::Null,
            };
            shared.latest.insert(doc_key.to_string(), written);
            shared.stats.timetables_written += 1;
            shared.stats.success_count += 1;
        }
        info!("{progress} ✅ {label} (Updated{note})");
    } else {
        {
            let mut shared = lock(ctx.shared);
            shared.stats.writes_skipped += 1;
            shared.stats.success_count += 1;
        }
        info!("{progress} ⏭️  {label} (No changes, skipped write{note})");
    }
    Ok(())
}

/// The guard: the empty page does not replace the stored snapshot.
fn keep_snapshot(
    ctx: &TaskCtx<'_>,
    previous: &StoredSnapshot,
    progress: &str,
    label: &str,
    why: &str,
) {
    {
        let mut shared = lock(ctx.shared);
        shared.stats.empty_guarded += 1;
        shared.stats.success_count += 1;
    }
    let kept = previous.raw.len();
    warn!(
        "{progress} 🛡️  {label}: empty page, keeping the previous snapshot ({kept} lessons), no changes reported{why}"
    );
}

/// Store an empty page that its verdict explains, without comparing it: against the
/// snapshot it replaces (days off of the same week) it would report every lesson as
/// cancelled. Only when the stored snapshot gets no lessons: such a snapshot is no
/// comparison baseline, and for the rest of its week neither is the stored Next
/// (`next_may_be_baseline`; `empty_page_reason` does not accept the page while the Next
/// of that week has lessons), so the lessons that come back later are not reported
/// either. The Actual of a class, whose page gets the permanent schedule's lessons as
/// cancelled ones (a baseline: lessons coming back would be reported as taking place
/// after all), is not accepted at all (`empty_page_reason`); the check below is a second
/// safeguard.
async fn accept_empty_page(ctx: &TaskCtx<'_>, entry: &EmptyPage) -> Result<(), PrefetchError> {
    let why = match &entry.verdict {
        EmptyVerdict::DaysOff => "days off".to_string(),
        EmptyVerdict::WeekEnded {
            stored_week,
            target_week,
        } => format!("week {stored_week} ended, now {target_week}"),
    };
    let prepared = prepare_page(ctx, &entry.task, &entry.page)?;
    if !prepared.timetable_data.is_empty() {
        let why = format!(
            " ({why}, but the permanent schedule would fill the week with cancelled lessons)"
        );
        keep_snapshot(ctx, &entry.previous, &entry.progress, &entry.label, &why);
        return Ok(());
    }
    warn!(
        "{} 📭 {}: empty page accepted ({why}), replacing the previous snapshot ({} lessons), no changes reported",
        entry.progress,
        entry.label,
        entry.previous.raw.len()
    );
    let slot = Slot {
        doc_key: &entry.doc_key,
        previous: Some(&entry.previous),
        progress: &entry.progress,
        label: &entry.label,
    };
    store_page(ctx, &entry.task, &slot, prepared, false).await?;
    lock(ctx.shared).stats.empty_accepted += 1;
    Ok(())
}

/// The `WeekEnded` empty pages, once every page of the run is known: stored (not
/// compared) when few pages of their schedule type are empty after the end of their
/// week, all kept when many are (a glitch of Bakaláři). Before the aggregates, which
/// are built from the stored snapshots.
async fn settle_ended_week_pages(ctx: &TaskCtx<'_>, tasks: &[Task]) {
    let mut ended = std::mem::take(&mut lock(ctx.shared).ended_week_pages);
    for schedule in ["Actual", "Next"] {
        let of_type: Vec<&Task> = tasks
            .iter()
            .filter(|task| task.schedule == schedule)
            .collect();
        let entries: Vec<EmptyPage> = of_type
            .iter()
            .filter_map(|task| {
                ended.remove(&format!("{}_{}_{schedule}", task.kind, task.entity.id))
            })
            .collect();
        if entries.is_empty() {
            continue;
        }
        let limit = empty_week_limit(of_type.len());
        let too_many = entries.len() > limit;
        if too_many {
            warn!(
                "⚠️  {} {schedule} timetables came back empty after their week ended (limit {limit}) - keeping the previous snapshots, no changes reported",
                entries.len()
            );
        }
        for entry in &entries {
            let result = if too_many {
                keep_snapshot(ctx, &entry.previous, &entry.progress, &entry.label, "");
                Ok(())
            } else {
                accept_empty_page(ctx, entry).await
            };
            if let Err(error) = result {
                task_failed(ctx, &entry.task, &entry.progress, &entry.label, error);
            }
        }
    }
}

/// Snapshots of one kind of entities, as the aggregates read them.
fn snapshots_of(
    latest: &HashMap<String, StoredSnapshot>,
    kind: &str,
    entities: &[Entity],
    schedule: &str,
) -> Vec<TimetableSnapshot> {
    entities
        .iter()
        .filter_map(|entity| {
            latest
                .get(&format!("{kind}_{}_{schedule}", entity.id))
                .map(|snap| TimetableSnapshot {
                    id: entity.id.clone(),
                    name: entity.name.clone(),
                    week_start: snap.snap.week_start.clone(),
                    lessons: snap.snap.lessons.clone(),
                })
        })
        .collect()
}

/// The four aggregate documents: `(id, content)` in the order of the Node code.
fn aggregate_docs(
    definitions: &Definitions,
    latest: &HashMap<String, StoredSnapshot>,
    raster: &[i64],
    generated_at: &str,
) -> Vec<(String, Value)> {
    let changes_actual = build_changes_aggregate(
        &snapshots_of(latest, "Class", &definitions.classes, "Actual"),
        generated_at,
    );
    let changes_next = build_changes_aggregate(
        &snapshots_of(latest, "Class", &definitions.classes, "Next"),
        generated_at,
    );
    let free_actual = build_free_rooms_aggregate(
        &snapshots_of(latest, "Room", &definitions.rooms, "Actual"),
        generated_at,
        raster,
    );
    let free_next = build_free_rooms_aggregate(
        &snapshots_of(latest, "Room", &definitions.rooms, "Next"),
        generated_at,
        raster,
    );
    vec![
        ("changes_Actual".to_string(), to_json(&changes_actual)),
        ("changes_Next".to_string(), to_json(&changes_next)),
        ("freeRooms_Actual".to_string(), to_json(&free_actual)),
        ("freeRooms_Next".to_string(), to_json(&free_next)),
    ]
}

/// Write the aggregates whose content changed (ignoring `generatedAt`).
/// Returns the number of documents written.
async fn write_aggregates(store: &dyn Store, aggregates: &[(String, Value)]) -> AppResult<usize> {
    let paths: Vec<String> = aggregates
        .iter()
        .map(|(id, _)| format!("{AGGREGATE_COLLECTION}/{id}"))
        .collect();
    let existing = store.get_many(&paths).await?;
    let mut written = 0;
    for ((path, (_, value)), doc) in paths.iter().zip(aggregates).zip(existing) {
        let current = doc.map(|doc| doc.data);
        if same_aggregate_content(current.as_ref(), Some(value)) {
            continue;
        }
        store.set(path, value.clone()).await?;
        written += 1;
    }
    Ok(written)
}

/// Finished run before the outcome is assembled.
#[derive(Default)]
struct Finished {
    status: RunStatus,
    error: Option<String>,
    aggregates_error: Option<String>,
    /// Overrides `totalRequests` (JS `extra`).
    total_requests: Option<usize>,
    definitions_count: usize,
}

impl Finished {
    fn stopped(status: RunStatus, error: impl Into<String>) -> Self {
        Self {
            status,
            error: Some(error.into()),
            ..Self::default()
        }
    }
}

fn elapsed_ms(state: &AppState, start: DateTime<Utc>) -> u64 {
    u64::try_from((state.clock.now() - start).num_milliseconds()).unwrap_or(0)
}

/// Save the state of the daily re-check of the permanent schedules.
async fn save_permanent_refresh(
    store: &dyn Store,
    clock: &dyn Clock,
    plan: &PermanentPlan,
    pending: Vec<String>,
) -> Result<(), PrefetchError> {
    let before: Vec<String> = plan.pending.iter().cloned().collect();
    if !plan.daily_due && pending == before {
        return Ok(());
    }
    let checked_at = if plan.daily_due {
        json!(iso(clock.now()))
    } else {
        match plan.refresh_state.get("checkedAt").and_then(Value::as_str) {
            Some(checked) if !checked.is_empty() => json!(checked),
            _ => Value::Null,
        }
    };
    store
        .set(
            PERMANENT_REFRESH_PATH,
            json!({ "date": plan.today, "checkedAt": checked_at, "pending": pending }),
        )
        .await
        .map_err(store_error)
}

/// Download, compare and store everything. Errors are returned, `prefetch_all_data`
/// turns them into the status.
async fn run_prefetch(
    state: &AppState,
    session: &Session<'_>,
    shared: &Mutex<Shared>,
    now: DateTime<Utc>,
    start: DateTime<Utc>,
) -> Result<Finished, PrefetchError> {
    let config = state.config.as_ref();
    let store = state.store.as_ref();
    let concurrency = concurrent_requests(config);

    info!("\n📋 Fetching definitions...");
    let definitions = match fetch_definitions(session).await {
        Ok(definitions) => definitions,
        Err(error) => {
            let status = classify_error(Some(&error));
            error!(
                "❌ Prefetch stopped ({}): {}",
                status.as_str(),
                error.message
            );
            return Ok(Finished::stopped(status, error.message));
        }
    };

    // Only save definitions if we got valid data (not empty).
    let total_entities_fetched =
        definitions.classes.len() + definitions.teachers.len() + definitions.rooms.len();
    if total_entities_fetched == 0 {
        info!("⚠️  WARNING: Fetched 0 definitions - cookie may be expired or API failed");
        info!("⚠️  Keeping existing definitions in Firebase to prevent data loss");
        info!("⚠️  Skipping prefetch to avoid overwriting valid data\n");
        return Ok(Finished::stopped(
            RunStatus::GuardNoDefinitions,
            "No definitions fetched - check cookie validity",
        ));
    }

    info!("\n📦 Extracting groups for each class...");
    let groups = extract_class_groups(session, &definitions.classes, now, concurrency).await;

    // Guard: not a single lesson parsed (actual or next week) → keep what we have.
    let lessons_seen: usize = groups
        .prefetched
        .values()
        .map(|page| page.lessons.len())
        .sum();
    if !definitions.classes.is_empty() && lessons_seen == 0 {
        if let Some(first) = groups
            .group_errors
            .first()
            .filter(|_| groups.group_errors.len() == definitions.classes.len())
        {
            // Every download failed: an outage, not an empty timetable.
            let status = classify_error(Some(first));
            info!(
                "⚠️  All class timetables failed to download ({}) - keeping existing data\n",
                status.as_str()
            );
            return Ok(Finished {
                status,
                error: Some(first.message.clone()),
                total_requests: Some(groups.group_errors.len()),
                ..Finished::default()
            });
        }
        info!("⚠️  WARNING: 0 lessons parsed across all class timetables");
        info!("⚠️  Keeping existing timetables and definitions in Firebase\n");
        return Ok(Finished {
            status: RunStatus::GuardNoLessons,
            error: Some(
                "No lessons parsed from Bakaláři - timetable not published or page markup changed"
                    .to_string(),
            ),
            total_requests: Some(groups.prefetched.len()),
            ..Finished::default()
        });
    }

    let total_groups: usize = groups.class_groups.values().map(Vec::len).sum();
    store
        .set(
            "definitions/current",
            json!({
                "classes": definitions.classes,
                "teachers": definitions.teachers,
                "rooms": definitions.rooms,
                "classGroups": groups.class_groups,
                "lastUpdate": iso(state.clock.now()),
            }),
        )
        .await
        .map_err(store_error)?;
    info!(
        "✅ Definitions saved: {} classes, {} teachers, {} rooms, {} groups",
        definitions.classes.len(),
        definitions.teachers.len(),
        definitions.rooms.len(),
        total_groups
    );

    let total_entities = total_entities_fetched;
    let total_possible = total_entities * SCHEDULE_TYPES.len();
    info!("\n📊 Total entities: {total_entities}");
    info!(
        "📊 Maximum possible requests: {total_possible} ({} schedule types per entity)",
        SCHEDULE_TYPES.len()
    );
    info!("📊 Parallel requests: {concurrency}");

    let plan = load_permanent_plan(store, now).await?;
    let (mut tasks, skipped_permanent) = build_tasks(&definitions, &plan);
    if skipped_permanent > 0 {
        info!(
            "⏭️  Skipping {skipped_permanent} permanent schedules (not September, checked today)"
        );
    }
    if plan.daily_due {
        info!("🔄 First run of the day: re-checking the permanent schedules");
    }
    // Permanent first: the class Actual task adds the cancelled lessons from the
    // permanent schedule and must see THIS run's copy.
    tasks.sort_by_key(|task| task.schedule != "Permanent");
    let permanent_count = tasks
        .iter()
        .filter(|task| task.schedule == "Permanent")
        .count();

    let previous = preload_snapshots(store, &tasks).await?;
    let latest = previous.clone();
    let total_expected = tasks.len();
    info!("\n📚 Processing {total_expected} timetables with {concurrency} parallel requests...");
    info!(
        "⏱️  Estimated time: ~{} minutes\n",
        (total_expected as f64 / concurrency as f64 * 0.5 / 60.0).ceil() as u64
    );

    *lock(shared) = Shared {
        latest,
        ..Shared::default()
    };
    // Empty pages (`empty_page_reason`): the week of the run in Prague time.
    let prague = get_prague_time(now);
    let hours_into_week = prague.weekday().num_days_from_monday() * 24 + prague.hour();
    let ctx = TaskCtx {
        session,
        store,
        clock: state.clock.as_ref(),
        now,
        total_expected,
        prefetched: groups.prefetched,
        previous,
        run_monday: monday_of(&format_prague_time(now, "yyyy-MM-dd")).unwrap_or_default(),
        empty_week_grace_over: hours_into_week >= EMPTY_WEEK_GRACE_HOURS,
        shared,
    };
    // The permanent tasks finish before the first Actual/Next batch starts.
    let (permanent_part, rest) = tasks.split_at(permanent_count);
    for part in [permanent_part, rest] {
        for chunk in part.chunks(concurrency) {
            join_all(chunk.iter().map(|task| process_task(&ctx, task))).await;
        }
    }
    settle_ended_week_pages(&ctx, &tasks).await;

    // Remember today's re-check and what is left to retry.
    let failed_permanent: Vec<String> = {
        let mut failed: Vec<String> = lock(shared).failed_permanent.clone();
        failed.sort();
        failed.dedup();
        failed
    };
    if !plan.is_september {
        save_permanent_refresh(store, state.clock.as_ref(), &plan, failed_permanent).await?;
    }

    // Step 4: aggregates from the snapshots in memory, no extra Bakaláři request.
    let (latest, raster) = {
        let guard = lock(shared);
        (guard.latest.clone(), guard.raster.clone())
    };
    let generated_at = iso(state.clock.now());
    let mut aggregates_error = None;
    let mut aggregates_written = 0;
    let aggregates = aggregate_docs(&definitions, &latest, &raster, &generated_at);
    match write_aggregates(store, &aggregates).await {
        Ok(written) => {
            aggregates_written = written;
            info!("📊 Aggregates: {written} of 4 updated");
        }
        Err(error) => {
            // The timetables themselves are saved; a failed summary must not hide that.
            let message = store_error(error).message;
            error!("❌ Failed to write aggregates: {message}");
            aggregates_error = Some(message);
        }
    }

    let (stats, last_task_error) = {
        let mut guard = lock(shared);
        guard.stats.aggregates_written = aggregates_written;
        (guard.stats.clone(), guard.last_task_error.clone())
    };
    let status = run_status(&stats, last_task_error.as_ref());
    let not_refreshed = stats.error_count + stats.empty_guarded;
    let run_error = if status == RunStatus::Partial {
        let last = last_task_error
            .as_ref()
            .map(|error| format!("; last error: {}", error.message))
            .unwrap_or_default();
        Some(format!(
            "{not_refreshed} of {} timetables not refreshed ({} errors, {} empty pages kept){last}",
            stats.total_requests, stats.error_count, stats.empty_guarded
        ))
    } else {
        last_task_error.as_ref().map(|error| error.message.clone())
    };

    // Step 5: metadata.
    store
        .set(
            "metadata/lastPrefetch",
            json!({
                "timestamp": iso(state.clock.now()),
                "status": status.as_str(),
                "totalRequests": stats.total_requests,
                "successCount": stats.success_count,
                "errorCount": stats.error_count,
                "duration": elapsed_ms(state, start),
            }),
        )
        .await
        .map_err(store_error)?;

    let duration_minutes = format!("{:.2}", elapsed_ms(state, start) as f64 / 1000.0 / 60.0);
    let rule = "=".repeat(60);
    info!("\n{rule}");
    let icon = match status {
        RunStatus::Ok => "✅",
        RunStatus::Partial => "⚠️ ",
        _ => "❌",
    };
    info!(
        "{icon} Prefetch finished ({}) in {duration_minutes} minutes",
        status.as_str()
    );
    info!(
        "📊 Success: {}/{}",
        stats.success_count, stats.total_requests
    );
    info!("❌ Errors: {}/{}", stats.error_count, stats.total_requests);
    info!("{rule}\n");

    Ok(Finished {
        status,
        error: if status == RunStatus::Ok {
            None
        } else {
            run_error
        },
        aggregates_error,
        total_requests: None,
        definitions_count: total_entities_fetched,
    })
}

/// Run a prefetch: download the definitions and every timetable, store the timetables,
/// changes, definitions and aggregates. Never fails: the outcome is in `status`.
pub async fn prefetch_all_data(state: &AppState, options: PrefetchOptions) -> PrefetchResult {
    info!("\n🚀 Starting prefetch of all timetable data...");
    let start = state.clock.now();
    let now = options.now.unwrap_or(start);
    let retry_delay_ms = options
        .retry_delay_ms
        .unwrap_or_else(|| default_retry_delay_ms(state.config.as_ref()));
    let session = Session::new(state.config.as_ref(), state.http.as_ref(), retry_delay_ms);
    let shared = Mutex::new(Shared::default());

    let outcome = match run_prefetch(state, &session, &shared, now, start).await {
        Ok(finished) => finished,
        Err(error) => {
            let status = classify_error(Some(&error));
            error!(
                "\n❌ Prefetch failed ({}): {}",
                status.as_str(),
                error.message
            );
            Finished::stopped(status, error.message)
        }
    };
    let mut stats = lock(&shared).stats.clone();
    if let Some(total) = outcome.total_requests {
        stats.total_requests = total;
    }
    PrefetchResult {
        success: outcome.status == RunStatus::Ok,
        status: outcome.status,
        stats,
        duration: elapsed_ms(state, start),
        definitions_count: outcome.definitions_count,
        error: outcome.error,
        aggregates_error: outcome.aggregates_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::HttpResponse;
    use crate::state::TestState;
    use crate::store::MemoryStore;
    use async_trait::async_trait;
    use chrono::{NaiveDate, TimeZone};
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    const LOGIN_FORM: &str = r#"<form method="post"><input name="__RequestVerificationToken" value="tok"><input name="username"><input type="password" name="password"></form>"#;
    const BEGIN: [&str; 4] = ["", "08:00:00", "08:50:00", "09:45:00"];
    const HOURS: [(&str, &str, &str); 3] = [
        ("1", "8:00", "8:45"),
        ("2", "8:50", "9:35"),
        ("3", "9:45", "10:30"),
    ];
    const ABBR: [&str; 5] = ["po", "út", "st", "čt", "pá"];

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 9, 5, 0, 0)
            .single()
            .expect("valid date")
    }
    const W45: &str = "2026-11-02";
    const W46: &str = "2026-11-09";
    const W47: &str = "2026-11-16";

    const DEFINITIONS_PAGE: &str = r#"<html><body>
<select id="selectedClass"><option value="">-</option><option value="C1">1.A</option></select>
<select id="selectedTeacher"><option value="T1">Cvičná Jana</option></select>
<select id="selectedRoom"><option value="R1">A101</option><option value="R2">A102</option></select>
</body></html>"#;

    fn test_config(extra: &[(&str, &str)]) -> Config {
        let mut raw: HashMap<String, String> = HashMap::new();
        raw.insert("BAKALARI_USERNAME".into(), "syntheticky-uzivatel".into());
        raw.insert("BAKALARI_PASSWORD".into(), "syntheticke-heslo".into());
        for (key, value) in extra {
            raw.insert(key.to_string(), value.to_string());
        }
        Config::from_map(raw)
    }

    fn add_days(iso: &str, days: i64) -> String {
        let date = NaiveDate::parse_from_str(iso, "%Y-%m-%d").expect("iso date");
        (date + chrono::TimeDelta::days(days))
            .format("%Y-%m-%d")
            .to_string()
    }

    /// "D.M." as on the Bakaláři page.
    fn dm(iso: &str) -> String {
        let date = NaiveDate::parse_from_str(iso, "%Y-%m-%d").expect("iso date");
        format!("{}.{}.", date.format("%-d"), date.format("%-m"))
    }

    #[derive(Clone, Debug)]
    struct TestLesson {
        day: usize,
        hour: usize,
        subject: String,
        teacher: String,
        room: String,
        group: String,
        kind: String,
        changeinfo: String,
    }

    fn lesson(day: usize, hour: usize, subject: &str, teacher: &str, room: &str) -> TestLesson {
        TestLesson {
            day,
            hour,
            subject: subject.into(),
            teacher: teacher.into(),
            room: room.into(),
            group: String::new(),
            kind: "atom".into(),
            changeinfo: String::new(),
        }
    }

    /// Modification of one slot (JS `withMods`): only the given fields change.
    struct Mod {
        day: usize,
        hour: usize,
        subject: Option<&'static str>,
        teacher: Option<&'static str>,
        room: Option<&'static str>,
    }

    fn with_mods(lessons: Vec<TestLesson>, mods: &[Mod]) -> Vec<TestLesson> {
        lessons
            .into_iter()
            .map(|mut l| {
                if let Some(m) = mods.iter().find(|m| m.day == l.day && m.hour == l.hour) {
                    if let Some(s) = m.subject {
                        l.subject = s.into();
                    }
                    if let Some(t) = m.teacher {
                        l.teacher = t.into();
                    }
                    if let Some(r) = m.room {
                        l.room = r.into();
                    }
                    l.changeinfo = "Změna (syntetická)".into();
                }
                l
            })
            .collect()
    }

    fn perm() -> Vec<TestLesson> {
        vec![
            lesson(0, 1, "Matematika", "Ing. Jana Cvičná", "A101"),
            lesson(0, 2, "Český jazyk", "Mgr. Hana Náčrtová", "A102"),
            lesson(1, 1, "Angličtina", "Lee Sample", "A101"),
        ]
    }

    fn a45() -> Vec<TestLesson> {
        with_mods(
            perm(),
            &[Mod {
                day: 0,
                hour: 2,
                subject: None,
                teacher: Some("Mgr. Karel Smyšlený"),
                room: None,
            }],
        )
    }

    fn n46_old() -> Vec<TestLesson> {
        with_mods(
            perm(),
            &[Mod {
                day: 1,
                hour: 1,
                subject: None,
                teacher: None,
                room: Some("A105"),
            }],
        )
    }

    fn a46() -> Vec<TestLesson> {
        with_mods(
            perm(),
            &[
                Mod {
                    day: 1,
                    hour: 1,
                    subject: None,
                    teacher: None,
                    room: Some("A105"),
                },
                Mod {
                    day: 0,
                    hour: 1,
                    subject: None,
                    teacher: Some("Ing. Radim Příkladovič Ph.D."),
                    room: None,
                },
            ],
        )
    }

    fn n47() -> Vec<TestLesson> {
        perm()
    }

    /// Embedded-JSON timetable page of one week (`None` = permanent: no dates).
    fn page_html(week: Option<&str>, lessons: &[TestLesson], day_off: &[usize]) -> String {
        let days: Vec<Value> = (0..5)
            .map(|day| {
                let date = week
                    .map(|w| dm(&add_days(w, day as i64)))
                    .unwrap_or_default();
                let hours: Vec<Value> = (1..=3)
                    .filter_map(|hour| {
                        let atoms: Vec<Value> = lessons
                            .iter()
                            .filter(|l| l.day == day && l.hour == hour)
                            .map(|l| {
                                let tooltip = json!({
                                    "type": l.kind,
                                    "subjecttext": l.subject,
                                    "teacher": l.teacher,
                                    "room": l.room,
                                    "group": l.group,
                                    "changeinfo": l.changeinfo,
                                });
                                json!({
                                    "Room": l.room,
                                    "GroupsNames": l.group,
                                    "TeacherFullname": l.teacher,
                                    "TooltipDetails": tooltip.to_string(),
                                })
                            })
                            .collect();
                        (!atoms.is_empty()).then(|| json!({ "Begin": BEGIN[hour], "Atoms": atoms }))
                    })
                    .collect();
                json!({
                    "DayAbbrev": ABBR[day],
                    "Date": date,
                    "DayOff": day_off.contains(&day),
                    "Hours": hours,
                })
            })
            .collect();
        let hours: Vec<Value> = HOURS
            .iter()
            .map(|(caption, begin, end)| json!({ "Caption": caption, "BeginTime": begin, "EndTime": end }))
            .collect();
        let data = json!({ "Days": days, "Hours": hours });
        format!("<html><body><script>const timetableData = {data};</script></body></html>")
    }

    /// Lessons as the parser reads them from the page (what the store holds).
    fn parsed(week: Option<&str>, lessons: &[TestLesson]) -> Vec<Lesson> {
        parse_timetable_page(&page_html(week, lessons, &[]), now()).lessons
    }

    /// Stored timetable document exactly as an earlier run would have written it.
    fn stored_doc(
        kind: &str,
        id: &str,
        schedule: &str,
        lessons: &[TestLesson],
        week: Option<&str>,
        with_week: bool,
        permanent: Option<&[Lesson]>,
    ) -> Value {
        let mut data = parsed(week, lessons);
        if schedule == "Permanent" {
            for lesson in &mut data {
                lesson.date = None;
            }
        }
        if let Some(permanent) = permanent {
            data = add_removed_lessons_from_permanent(&data, permanent, week, &[]);
        }
        let mut doc = json!({
            "type": kind,
            "id": id,
            "name": id,
            "scheduleType": schedule,
            "data": data,
            "lessonCount": data.len(),
            "lastUpdate": "x",
        });
        if with_week {
            doc["weekStart"] = if schedule == "Permanent" {
                Value::Null
            } else {
                json!(week)
            };
        }
        doc
    }

    fn initial_docs(with_week: bool) -> Vec<(String, Value)> {
        let permanent = parsed(None, &perm());
        vec![
            (
                "timetables/Class_C1_Permanent".into(),
                stored_doc("Class", "C1", "Permanent", &perm(), None, true, None),
            ),
            (
                "timetables/Teacher_T1_Permanent".into(),
                stored_doc("Teacher", "T1", "Permanent", &perm(), None, true, None),
            ),
            (
                "timetables/Room_R1_Permanent".into(),
                stored_doc("Room", "R1", "Permanent", &perm(), None, true, None),
            ),
            (
                "timetables/Room_R2_Permanent".into(),
                stored_doc("Room", "R2", "Permanent", &perm()[..1], None, true, None),
            ),
            (
                "timetables/Class_C1_Actual".into(),
                stored_doc(
                    "Class",
                    "C1",
                    "Actual",
                    &a45(),
                    Some(W45),
                    with_week,
                    Some(&permanent),
                ),
            ),
            (
                "timetables/Class_C1_Next".into(),
                stored_doc(
                    "Class",
                    "C1",
                    "Next",
                    &n46_old(),
                    Some(W46),
                    with_week,
                    None,
                ),
            ),
            (
                "system/permanentRefresh".into(),
                json!({ "date": "2026-11-09", "checkedAt": "2026-11-09T00:05:00.000Z", "pending": [] }),
            ),
        ]
    }

    /// Body of a Bakaláři page: fixed, or the login form until the second login.
    #[derive(Clone)]
    enum Body {
        Html(String),
        FormUntilSecondLogin(String),
    }

    fn default_pages() -> HashMap<String, Body> {
        let html = |s: String| Body::Html(s);
        HashMap::from([
            (
                "Actual/Class/C1".to_string(),
                html(page_html(Some(W46), &a46(), &[])),
            ),
            (
                "Next/Class/C1".to_string(),
                html(page_html(Some(W47), &n47(), &[])),
            ),
            (
                "Actual/Teacher/T1".to_string(),
                html(page_html(Some(W46), &a46()[..1], &[])),
            ),
            (
                "Next/Teacher/T1".to_string(),
                html(page_html(Some(W47), &n47()[..1], &[])),
            ),
            (
                "Actual/Room/R1".to_string(),
                html(page_html(
                    Some(W46),
                    &[a46()[0].clone(), a46()[2].clone()],
                    &[],
                )),
            ),
            (
                "Next/Room/R1".to_string(),
                html(page_html(Some(W47), &n47()[..1], &[])),
            ),
            (
                "Actual/Room/R2".to_string(),
                html(page_html(Some(W46), &[], &[])),
            ),
            (
                "Next/Room/R2".to_string(),
                html(page_html(Some(W47), &[], &[])),
            ),
            (
                "Permanent/Class/C1".to_string(),
                html(page_html(None, &perm(), &[])),
            ),
            (
                "Permanent/Teacher/T1".to_string(),
                html(page_html(None, &perm(), &[])),
            ),
            (
                "Permanent/Room/R1".to_string(),
                html(page_html(None, &perm(), &[])),
            ),
            (
                "Permanent/Room/R2".to_string(),
                html(page_html(None, &perm()[..1], &[])),
            ),
        ])
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Mode {
        Ok,
        WrongPassword,
        RedirectLogin,
        NoCookie,
        Network,
    }

    #[derive(Clone, Copy)]
    enum Failure {
        Status(u16),
        Net(&'static str),
    }

    #[derive(Debug, Clone)]
    struct Call {
        method: String,
        url: String,
        user_agent: Option<String>,
        cookie: Option<String>,
    }

    /// Fake Bakaláři: answers by method and path, counts the logins, keeps the calls.
    struct FakeBakalari {
        pages: HashMap<String, Body>,
        definitions: String,
        login: Mode,
        relogin: Mode,
        /// Path → (remaining failures, failure).
        failures: Mutex<HashMap<String, (usize, Failure)>>,
        logins: Mutex<usize>,
        calls: Mutex<Vec<Call>>,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }

    impl FakeBakalari {
        fn new(pages: HashMap<String, Body>, login: Mode, relogin: Mode) -> Self {
            Self {
                pages,
                definitions: DEFINITIONS_PAGE.to_string(),
                login,
                relogin,
                failures: Mutex::new(HashMap::new()),
                logins: Mutex::new(0),
                calls: Mutex::new(Vec::new()),
                in_flight: AtomicUsize::new(0),
                max_in_flight: AtomicUsize::new(0),
            }
        }

        fn fail(self, path: &str, remaining: usize, failure: Failure) -> Self {
            lock(&self.failures).insert(path.to_string(), (remaining, failure));
            self
        }

        fn calls_matching(&self, method: &str, url_ends: &str) -> usize {
            lock(&self.calls)
                .iter()
                .filter(|c| c.method == method && c.url.ends_with(url_ends))
                .count()
        }

        fn posts(&self) -> usize {
            lock(&self.calls)
                .iter()
                .filter(|c| c.method == "POST")
                .count()
        }

        fn logins_on_get(&self) -> usize {
            lock(&self.calls)
                .iter()
                .filter(|c| c.method == "GET" && c.url.ends_with("/login"))
                .count()
        }

        fn clear_calls(&self) {
            lock(&self.calls).clear();
        }

        fn respond(&self, request: &HttpRequest) -> AppResult<HttpResponse> {
            let path = Url::parse(&request.url)
                .map(|u| u.path().to_string())
                .unwrap_or_default();
            let header = |name: &str| {
                request
                    .headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.clone())
            };
            lock(&self.calls).push(Call {
                method: request.method.clone(),
                url: request.url.clone(),
                user_agent: header("User-Agent"),
                cookie: header("Cookie"),
            });
            let injected = if request.method == "GET" {
                lock(&self.failures)
                    .get_mut(&path)
                    .filter(|(remaining, _)| *remaining > 0)
                    .map(|entry| {
                        entry.0 -= 1;
                        entry.1
                    })
            } else {
                None
            };
            if let Some(failure) = injected {
                return match failure {
                    Failure::Status(status) => Ok(reply(status, &[], "")),
                    Failure::Net(code) => Err(AppError::Upstream(format!("{code} (synthetic)"))),
                };
            }
            let logins = *lock(&self.logins);
            if path == "/login" {
                if request.method == "GET" {
                    let mode = if logins > 0 { self.relogin } else { self.login };
                    if mode == Mode::Network {
                        return Err(AppError::Upstream("ECONNRESET (synthetic)".into()));
                    }
                    return Ok(reply(200, &[("set-cookie", "pre=1; path=/")], LOGIN_FORM));
                }
                *lock(&self.logins) += 1;
                let mode = if logins + 1 > 1 {
                    self.relogin
                } else {
                    self.login
                };
                return match mode {
                    Mode::Ok => Ok(reply(
                        302,
                        &[
                            ("location", "/dashboard"),
                            ("set-cookie", "BakaAuth=c2Vzc2lvbg==; path=/; HttpOnly"),
                        ],
                        "",
                    )),
                    Mode::WrongPassword => Ok(reply(
                        200,
                        &[],
                        &format!("<p>Neplatné přihlašovací údaje</p>{LOGIN_FORM}"),
                    )),
                    Mode::RedirectLogin => Ok(reply(302, &[("location", "/login?error=1")], "")),
                    Mode::NoCookie => Ok(reply(302, &[("location", "/dashboard")], "")),
                    Mode::Network => Err(AppError::Upstream("ECONNRESET (synthetic)".into())),
                };
            }
            if path == "/Timetable/Public/Actual/Class/ZL" {
                return Ok(reply(200, &[], &self.definitions));
            }
            let key = path.strip_prefix("/Timetable/Public/").unwrap_or_default();
            match self.pages.get(key) {
                Some(Body::Html(html)) => Ok(reply(200, &[], html)),
                Some(Body::FormUntilSecondLogin(html)) => {
                    Ok(reply(200, &[], if logins >= 2 { html } else { LOGIN_FORM }))
                }
                None => Ok(reply(404, &[], "")),
            }
        }
    }

    fn reply(status: u16, headers: &[(&str, &str)], body: &str) -> HttpResponse {
        HttpResponse {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.to_string(),
        }
    }

    #[async_trait]
    impl HttpFetch for FakeBakalari {
        async fn send(&self, request: HttpRequest) -> AppResult<HttpResponse> {
            let flying = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(flying, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(1)).await;
            let result = self.respond(&request);
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            result
        }
    }

    /// Store wrapper for fault injection: failing reads by prefix, one failing batch,
    /// and the paths of all writes (JS `db.writes`).
    struct Flaky {
        inner: Arc<MemoryStore>,
        get_many_fails: Mutex<Option<(String, String)>>,
        batch_fails_once_for: Mutex<Option<String>>,
        writes: Mutex<Vec<String>>,
    }

    impl Flaky {
        fn new(inner: Arc<MemoryStore>) -> Self {
            Self {
                inner,
                get_many_fails: Mutex::new(None),
                batch_fails_once_for: Mutex::new(None),
                writes: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Store for Flaky {
        async fn get_doc(&self, path: &str) -> AppResult<Option<crate::store::Doc>> {
            self.inner.get_doc(path).await
        }
        async fn get_many(&self, paths: &[String]) -> AppResult<Vec<Option<crate::store::Doc>>> {
            let failing = lock(&self.get_many_fails).clone();
            if let Some((_, message)) =
                failing.filter(|(prefix, _)| paths.iter().any(|p| p.starts_with(prefix.as_str())))
            {
                return Err(AppError::Store(message));
            }
            self.inner.get_many(paths).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<crate::store::Doc>> {
            self.inner.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.inner.count(collection, query).await
        }
        async fn commit(
            &self,
            writes: Vec<Write>,
            preconditions: Vec<crate::store::Precondition>,
        ) -> AppResult<bool> {
            let paths: Vec<String> = writes
                .iter()
                .map(|w| match w {
                    Write::Set { path, .. }
                    | Write::Update { path, .. }
                    | Write::Create { path, .. }
                    | Write::Delete { path } => path.clone(),
                })
                .collect();
            let target = lock(&self.batch_fails_once_for).clone();
            if let Some(target) = target {
                let touches = writes
                    .iter()
                    .any(|w| matches!(w, Write::Set { path, .. } if *path == target));
                if touches {
                    *lock(&self.batch_fails_once_for) = None;
                    return Err(AppError::Store("DEADLINE_EXCEEDED (synthetic)".into()));
                }
            }
            lock(&self.writes).extend(paths);
            self.inner.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.inner.add(collection, data).await
        }
    }

    struct Env {
        state: AppState,
        store: Arc<MemoryStore>,
        flaky: Arc<Flaky>,
        bak: Arc<FakeBakalari>,
    }

    async fn env(bak: FakeBakalari, config: Config, docs: Vec<(String, Value)>) -> Env {
        let ts = TestState::new(config, now());
        let store = Arc::new(MemoryStore::new());
        for (path, data) in docs {
            store.set(&path, data).await.expect("seed");
        }
        let flaky = Arc::new(Flaky::new(store.clone()));
        let bak = Arc::new(bak);
        let mut state = ts.state;
        state.store = flaky.clone();
        state.http = bak.clone();
        Env {
            state,
            store,
            flaky,
            bak,
        }
    }

    fn opts() -> PrefetchOptions {
        PrefetchOptions {
            now: Some(now()),
            retry_delay_ms: Some(0),
        }
    }

    async fn run(env: &Env) -> PrefetchResult {
        prefetch_all_data(&env.state, opts()).await
    }

    fn change_paths(env: &Env) -> Vec<String> {
        env.store
            .dump()
            .into_iter()
            .map(|(p, _)| p)
            .filter(|p| p.starts_with("changes/"))
            .collect()
    }

    async fn doc(env: &Env, path: &str) -> Value {
        env.store
            .get(path)
            .await
            .expect("read")
            .unwrap_or(Value::Null)
    }

    fn written(env: &Env) -> Vec<String> {
        lock(&env.flaky.writes).clone()
    }

    fn clear_writes(env: &Env) {
        lock(&env.flaky.writes).clear();
    }

    #[test]
    fn login_verdicts_follow_the_js_rules() {
        let page = |status: u16, headers: &[(&str, &str)], data: &str| PageResponse {
            status,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            data: data.to_string(),
            final_url: String::new(),
        };
        assert!(
            assess_login_response(Some(&page(
                302,
                &[("location", "/dashboard"), ("set-cookie", "a=b")],
                ""
            )))
            .ok
        );
        assert!(
            !assess_login_response(Some(&page(
                302,
                &[("location", "/login?ReturnUrl=%2F"), ("set-cookie", "a=b")],
                ""
            )))
            .ok
        );
        assert!(
            !assess_login_response(Some(&page(
                302,
                &[
                    ("location", "https://mot-spsd.bakalari.cz/Login"),
                    ("set-cookie", "a=b")
                ],
                ""
            )))
            .ok
        );
        let form = assess_login_response(Some(&page(200, &[("set-cookie", "a=b")], LOGIN_FORM)));
        assert!(form.reason.unwrap_or_default().contains("login form"));
        let no_cookie = assess_login_response(Some(&page(302, &[("location", "/dashboard")], "")));
        assert!(
            no_cookie
                .reason
                .unwrap_or_default()
                .contains("no session cookie")
        );
        assert!(
            assess_login_response(Some(&page(
                200,
                &[("set-cookie", "a=b")],
                "<h1>Rozvrh</h1>"
            )))
            .ok
        );
        assert!(!assess_login_response(None).ok);
    }

    #[test]
    fn parse_set_cookies_keeps_base64_padding_and_ignores_attributes() {
        assert_eq!(
            parse_set_cookies(Some(
                "BakaAuth=YWJj==; path=/; HttpOnly\nx=1\nbad\n=nojmeno"
            )),
            vec![
                ("BakaAuth".to_string(), "YWJj==".to_string()),
                ("x".to_string(), "1".to_string())
            ]
        );
        assert!(parse_set_cookies(None).is_empty());
    }

    #[test]
    fn sha1_matches_the_standard_vectors() {
        assert_eq!(
            hex::encode(sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex::encode(sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
    }

    #[test]
    fn classify_error_maps_like_the_js() {
        let e =
            |code: Option<&str>, status: Option<u16>, cause: Option<PrefetchError>| PrefetchError {
                code: code.map(str::to_string),
                status,
                cause: cause.map(Box::new),
                ..PrefetchError::other("x")
            };
        assert_eq!(
            classify_error(Some(&e(Some(LOGIN_CODE), None, None))),
            RunStatus::LoginFailed
        );
        assert_eq!(
            classify_error(Some(&e(Some("ECONNRESET"), None, None))),
            RunStatus::Network
        );
        assert_eq!(
            classify_error(Some(&e(None, None, Some(e(Some("ENOTFOUND"), None, None))))),
            RunStatus::Network
        );
        assert_eq!(
            classify_error(Some(&e(None, Some(502), None))),
            RunStatus::Network
        );
        assert_eq!(
            classify_error(Some(&e(None, Some(429), None))),
            RunStatus::Network
        );
        assert_eq!(
            classify_error(Some(&e(None, Some(404), None))),
            RunStatus::Error
        );
        assert_eq!(
            classify_error(Some(&PrefetchError::other("bug"))),
            RunStatus::Error
        );
        assert_eq!(classify_error(None), RunStatus::Error);
    }

    #[test]
    fn run_status_tolerates_ten_percent_of_failed_pages() {
        let stats = |total, errors, empty| RunStats {
            total_requests: total,
            error_count: errors,
            empty_guarded: empty,
            ..RunStats::default()
        };
        assert_eq!(run_status(&stats(220, 0, 0), None), RunStatus::Ok);
        assert_eq!(run_status(&stats(220, 3, 2), None), RunStatus::Ok);
        assert_eq!(
            run_status(&stats(220, 22, 0), None),
            RunStatus::Ok,
            "exactly 10 %"
        );
        assert_eq!(run_status(&stats(220, 20, 3), None), RunStatus::Partial);
        assert_eq!(run_status(&stats(9, 7, 0), None), RunStatus::Partial);
        assert_eq!(
            run_status(&stats(7, 0, 4), None),
            RunStatus::Partial,
            "kept snapshots are not fresh data"
        );
        let net = PrefetchError {
            status: Some(503),
            ..PrefetchError::other("x")
        };
        assert_eq!(run_status(&stats(9, 9, 0), Some(&net)), RunStatus::Network);
        assert_eq!(run_status(&stats(0, 0, 0), None), RunStatus::Ok);
    }

    #[test]
    fn request_config_uses_the_user_agent_of_the_config() {
        let default = request_config(&test_config(&[]), &[]);
        assert!(
            default
                .headers
                .iter()
                .any(|(n, v)| n == "User-Agent" && v.starts_with("Mozilla/5.0"))
        );
        assert_eq!(default.timeout_ms, 60_000);
        let custom = request_config(
            &test_config(&[(
                "BAKALARI_USER_AGENT",
                "LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)",
            )]),
            &[],
        );
        assert!(custom.headers.iter().any(|(n, v)| n == "User-Agent"
            && v == "LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)"));
    }

    #[tokio::test]
    async fn rejected_login_is_login_failed_without_retry_and_without_writes() {
        for mode in [Mode::WrongPassword, Mode::RedirectLogin, Mode::NoCookie] {
            let env = env(
                FakeBakalari::new(default_pages(), mode, mode),
                test_config(&[]),
                initial_docs(true),
            )
            .await;
            clear_writes(&env);
            let result = run(&env).await;
            assert_eq!(result.status, RunStatus::LoginFailed, "{mode:?}");
            assert!(!result.success);
            assert!(result.error.unwrap_or_default().contains("login rejected"));
            assert_eq!(env.bak.posts(), 1, "wrong credentials are not retried");
            assert!(written(&env).is_empty());
        }
    }

    #[tokio::test]
    async fn definitions_page_showing_the_login_form_is_login_failed() {
        let mut bak = FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok);
        bak.definitions = LOGIN_FORM.to_string();
        let env = env(bak, test_config(&[]), initial_docs(true)).await;
        clear_writes(&env);
        assert_eq!(run(&env).await.status, RunStatus::LoginFailed);
        assert!(written(&env).is_empty());
    }

    #[tokio::test]
    async fn unreachable_login_is_retried_three_times_then_network() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Network, Mode::Network),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Network);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("login failed after 3 attempts")
        );
        assert_eq!(env.bak.logins_on_get(), 3);
    }

    #[tokio::test]
    async fn missing_credentials_are_login_failed() {
        let config = Config::from_map(HashMap::from([(
            "BAKALARI_USERNAME".to_string(),
            "u".to_string(),
        )]));
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            config,
            vec![],
        )
        .await;
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::LoginFailed);
        assert!(result.error.unwrap_or_default().contains("must be set"));
    }

    #[tokio::test]
    async fn zero_definitions_keep_the_old_data() {
        let mut bak = FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok);
        bak.definitions =
            "<html><body><h1>Rozvrh</h1><select id=\"selectedClass\"></select></body></html>"
                .into();
        let env = env(bak, test_config(&[]), initial_docs(true)).await;
        clear_writes(&env);
        assert_eq!(run(&env).await.status, RunStatus::GuardNoDefinitions);
        assert!(written(&env).is_empty());
    }

    #[tokio::test]
    async fn zero_lessons_in_all_classes_keep_the_old_data() {
        let mut pages = default_pages();
        pages.insert(
            "Actual/Class/C1".into(),
            Body::Html(page_html(Some(W46), &[], &[])),
        );
        pages.insert(
            "Next/Class/C1".into(),
            Body::Html(page_html(Some(W47), &[], &[])),
        );
        let env = env(
            FakeBakalari::new(pages, Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        clear_writes(&env);
        assert_eq!(run(&env).await.status, RunStatus::GuardNoLessons);
        assert!(written(&env).is_empty());
    }

    #[tokio::test]
    async fn all_class_downloads_failing_is_a_network_status() {
        let bak = FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok).fail(
            "/Timetable/Public/Actual/Class/C1",
            99,
            Failure::Net("ETIMEDOUT"),
        );
        let env = env(bak, test_config(&[]), initial_docs(true)).await;
        clear_writes(&env);
        assert_eq!(run(&env).await.status, RunStatus::Network);
        assert!(written(&env).is_empty());
    }

    #[tokio::test]
    async fn monday_run_stores_snapshots_and_reports_only_the_new_substitution() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Ok);
        assert!(result.success);
        assert_eq!(result.stats.error_count, 0);
        assert_eq!(result.definitions_count, 4);

        let docs = change_paths(&env);
        assert_eq!(docs.len(), 1, "{docs:?}");
        assert!(docs[0].starts_with("changes/Class_C1_Actual_"));
        let change = doc(&env, &docs[0]).await;
        assert_eq!(change["weekStart"], json!(W46));
        assert_eq!(change["sent"], json!(false));
        let kinds: Vec<String> = change["changes"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|c| {
                        format!(
                            "{} {}-{}",
                            c["type"].as_str().unwrap_or(""),
                            c["day"],
                            c["hour"]
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(kinds, vec!["substitution 0-1".to_string()]);
        assert_eq!(result.stats.changes_detected, 1);
        // the session cookie of the login is sent with the timetable requests
        let cookies: HashSet<String> = lock(&env.bak.calls)
            .iter()
            .filter(|c| c.url.contains("/Timetable/Public/") && c.url.contains("/Class/C1"))
            .filter_map(|c| c.cookie.clone())
            .collect();
        assert!(
            cookies.iter().all(|c| c.contains("BakaAuth=c2Vzc2lvbg==")),
            "{cookies:?}"
        );

        let actual = doc(&env, "timetables/Class_C1_Actual").await;
        assert_eq!(actual["weekStart"], json!(W46));
        assert_eq!(
            doc(&env, "timetables/Class_C1_Next").await["weekStart"],
            json!(W47)
        );
        assert_eq!(
            doc(&env, "timetables/Class_C1_Permanent").await["weekStart"],
            Value::Null
        );

        let changes = doc(&env, "aggregates/changes_Actual").await;
        assert_eq!(changes["weekStart"], json!(W46));
        let day0: Vec<String> = changes["days"][0]["items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|i| {
                        format!(
                            "{} {} {}",
                            i["hour"],
                            i["kind"].as_str().unwrap_or(""),
                            i["teacher"].as_str().unwrap_or("")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            day0.contains(&"1 changed Ing. Radim Příkladovič Ph.D.".to_string()),
            "{day0:?}"
        );
        assert!(
            day0.contains(&"1 removed Ing. Jana Cvičná".to_string()),
            "{day0:?}"
        );
        assert_eq!(
            doc(&env, "aggregates/changes_Next").await["weekStart"],
            json!(W47)
        );
        let free = doc(&env, "aggregates/freeRooms_Actual").await;
        assert_eq!(
            free["rooms"],
            json!([{ "id": "R1", "name": "A101" }, { "id": "R2", "name": "A102" }])
        );
        assert_eq!(free["free"]["0-1"], json!(["R2"]));
        assert_eq!(free["free"]["0-2"], json!(["R1", "R2"]));
        assert_eq!(
            free.get("free").and_then(Value::as_object).map(|m| m.len()),
            Some(15)
        );
        assert_eq!(result.stats.aggregates_written, 4);

        assert_eq!(DEFAULT_CONCURRENCY, 3);
        assert_eq!(CONCURRENT_REQUESTS, 3);
        assert!(env.bak.max_in_flight.load(Ordering::SeqCst) <= 3);
        assert_eq!(
            env.bak.calls_matching("GET", "/Actual/Class/C1"),
            1,
            "reused from the group step"
        );
    }

    #[tokio::test]
    async fn second_run_with_the_same_pages_writes_only_definitions_and_metadata() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        run(&env).await;
        clear_writes(&env);
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Ok);
        assert_eq!(result.stats.timetables_written, 0);
        assert_eq!(result.stats.change_docs, 0);
        assert_eq!(result.stats.aggregates_written, 0);
        let mut paths = written(&env);
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "definitions/current".to_string(),
                "metadata/lastPrefetch".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn first_run_after_the_deploy_compares_nothing() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(false),
        )
        .await;
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Ok);
        assert!(change_paths(&env).is_empty());
        assert!(result.stats.comparisons_skipped >= 2);
        assert_eq!(
            doc(&env, "timetables/Class_C1_Actual").await["weekStart"],
            json!(W46)
        );
    }

    #[tokio::test]
    async fn empty_page_keeps_the_previous_snapshot_and_a_holiday_week_replaces_it() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        run(&env).await;
        let mut pages = default_pages();
        pages.insert(
            "Actual/Class/C1".into(),
            Body::Html(page_html(Some(W47), &[], &[])),
        );
        pages.insert(
            "Next/Class/C1".into(),
            Body::Html(page_html(Some("2026-11-23"), &n47(), &[])),
        );
        pages.insert(
            "Actual/Room/R1".into(),
            Body::Html(page_html(Some(W47), &n47()[..1], &[])),
        );
        pages.insert(
            "Next/Room/R1".into(),
            Body::Html(page_html(Some("2026-11-23"), &[], &[0, 1, 2, 3, 4])),
        );
        let bak = FakeBakalari::new(pages, Mode::Ok, Mode::Ok);
        let env2 = Env {
            bak: Arc::new(bak),
            ..env_clone_handles(&env)
        };
        let before = doc(&env2, "timetables/Class_C1_Actual").await;
        let mut state = env2.state.clone();
        state.http = env2.bak.clone();
        let result = prefetch_all_data(
            &state,
            PrefetchOptions {
                now: Some(
                    Utc.with_ymd_and_hms(2026, 11, 16, 5, 0, 0)
                        .single()
                        .expect("date"),
                ),
                retry_delay_ms: Some(0),
            },
        )
        .await;

        assert_eq!(result.status, RunStatus::Ok);
        assert_eq!(result.stats.empty_guarded, 1);
        assert_eq!(
            doc(&env2, "timetables/Class_C1_Actual").await,
            before,
            "kept as it was"
        );
        let room = doc(&env2, "timetables/Room_R1_Next").await;
        assert_eq!(
            room["lessonCount"],
            json!(0),
            "holiday week replaces the non-empty snapshot"
        );
        assert_eq!(room["weekStart"], json!("2026-11-23"));
        assert_eq!(
            change_paths(&env2)
                .iter()
                .filter(|p| p.contains("Class_C1_Actual"))
                .count(),
            1
        );
        assert_eq!(
            doc(&env2, "aggregates/changes_Actual").await["weekStart"],
            json!(W46)
        );
    }

    /// Environment sharing the stores of `env` (for a second run with other pages).
    fn env_clone_handles(env: &Env) -> Env {
        Env {
            state: env.state.clone(),
            store: env.store.clone(),
            flaky: env.flaky.clone(),
            bak: env.bak.clone(),
        }
    }

    #[tokio::test]
    async fn transient_errors_are_retried_and_a_404_is_not() {
        let mut pages = default_pages();
        pages.remove("Next/Room/R2");
        let bak = FakeBakalari::new(pages, Mode::Ok, Mode::Ok)
            .fail(
                "/Timetable/Public/Actual/Teacher/T1",
                1,
                Failure::Status(503),
            )
            .fail(
                "/Timetable/Public/Next/Teacher/T1",
                2,
                Failure::Net("ECONNRESET"),
            );
        let env = env(bak, test_config(&[]), initial_docs(true)).await;
        let result = run(&env).await;
        assert_eq!(
            result.status,
            RunStatus::Partial,
            "1 of 8 pages (the 404) is over the 10 % limit"
        );
        assert_eq!(env.bak.calls_matching("GET", "/Actual/Teacher/T1"), 2);
        assert_eq!(env.bak.calls_matching("GET", "/Next/Teacher/T1"), 3);
        assert_eq!(
            env.bak.calls_matching("GET", "/Next/Room/R2"),
            1,
            "404 is not retried"
        );
        assert_eq!(result.stats.error_count, 1);
        assert!(doc(&env, "timetables/Teacher_T1_Next").await.is_object());
    }

    #[tokio::test]
    async fn user_agent_of_the_config_is_sent_on_every_bakalari_request() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[(
                "BAKALARI_USER_AGENT",
                "LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)",
            )]),
            initial_docs(true),
        )
        .await;
        run(&env).await;
        let agents: HashSet<String> = lock(&env.bak.calls)
            .iter()
            .filter(|c| c.method == "GET")
            .filter_map(|c| c.user_agent.clone())
            .collect();
        assert_eq!(
            agents,
            HashSet::from(["LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)".to_string()])
        );
    }

    #[tokio::test]
    async fn unexpected_store_failure_is_error_and_does_not_throw() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        *lock(&env.flaky.get_many_fails) =
            Some((String::new(), "Firestore unavailable (synthetic)".into()));
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Error);
        assert!(!result.success);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("Firestore unavailable")
        );
    }

    #[tokio::test]
    async fn aggregate_write_failure_does_not_change_a_successful_run() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        *lock(&env.flaky.get_many_fails) = Some((
            "aggregates/".into(),
            "aggregates read failed (synthetic)".into(),
        ));
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Ok);
        assert!(
            result
                .aggregates_error
                .unwrap_or_default()
                .contains("synthetic")
        );
        assert!(
            env.store
                .dump()
                .iter()
                .any(|(p, _)| p == "timetables/Class_C1_Actual")
        );
    }

    #[tokio::test]
    async fn september_downloads_permanent_schedules_and_stores_the_groups() {
        let mut grouped = perm();
        grouped.push(TestLesson {
            group: "sk1 - 1. skupina".into(),
            ..lesson(2, 3, "Programování", "Ing. Jana Cvičná", "A102")
        });
        let mut pages = default_pages();
        pages.insert(
            "Actual/Class/C1".into(),
            Body::Html(page_html(Some("2026-09-07"), &grouped, &[])),
        );
        pages.insert(
            "Next/Class/C1".into(),
            Body::Html(page_html(Some("2026-09-14"), &grouped, &[])),
        );
        pages.insert(
            "Permanent/Class/C1".into(),
            Body::Html(page_html(Some("2026-09-07"), &grouped, &[])),
        );
        pages.insert(
            "Permanent/Room/R2".into(),
            Body::Html(page_html(None, &[], &[])),
        );
        let env = env(
            FakeBakalari::new(pages, Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        let mut sept = opts();
        sept.now = Some(
            Utc.with_ymd_and_hms(2026, 9, 8, 5, 0, 0)
                .single()
                .expect("date"),
        );
        let result = prefetch_all_data(&env.state, sept).await;
        assert_eq!(result.status, RunStatus::Ok);
        let permanent = doc(&env, "timetables/Class_C1_Permanent").await;
        assert_eq!(permanent["weekStart"], Value::Null);
        assert!(
            permanent["data"]
                .as_array()
                .is_some_and(|items| items.iter().all(|l| l["date"].is_null()))
        );
        assert_eq!(
            doc(&env, "definitions/current").await["classGroups"],
            json!({ "C1": ["1.sk"] })
        );
        assert_eq!(
            doc(&env, "timetables/Class_C1_Actual").await["weekStart"],
            json!("2026-09-07")
        );
    }

    #[tokio::test]
    async fn in_september_the_permanent_schedule_is_used_by_the_actual_one_of_the_same_run() {
        let mut new_perm = perm();
        new_perm[0] = lesson(0, 1, "Fyzika", "Mgr. Petr Novák", "A101");
        let mut pages = default_pages();
        pages.insert(
            "Actual/Class/C1".into(),
            Body::Html(page_html(Some("2026-09-07"), &new_perm, &[])),
        );
        pages.insert(
            "Next/Class/C1".into(),
            Body::Html(page_html(Some("2026-09-14"), &new_perm, &[])),
        );
        pages.insert(
            "Permanent/Class/C1".into(),
            Body::Html(page_html(None, &new_perm, &[])),
        );
        // holds last year's permanent schedule (Matematika)
        let env = env(
            FakeBakalari::new(pages, Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        let mut sept = opts();
        sept.now = Some(
            Utc.with_ymd_and_hms(2026, 9, 8, 5, 0, 0)
                .single()
                .expect("date"),
        );
        let result = prefetch_all_data(&env.state, sept).await;
        assert_eq!(result.status, RunStatus::Ok);
        let actual = doc(&env, "timetables/Class_C1_Actual").await;
        assert!(
            actual["data"]
                .as_array()
                .is_some_and(|items| items.iter().all(|l| l["type"] != json!("removed"))),
            "no 'Hodina odpadla' from last year's permanent schedule"
        );
    }

    #[tokio::test]
    async fn day_off_is_stored_and_produces_no_phantom_removals() {
        let tuesday_only: Vec<TestLesson> = a46().into_iter().filter(|l| l.day != 0).collect();
        let mut store_docs = initial_docs(true);
        let next: Vec<TestLesson> = n46_old().into_iter().filter(|l| l.day != 0).collect();
        store_docs.retain(|(p, _)| p != "timetables/Class_C1_Next");
        store_docs.push((
            "timetables/Class_C1_Next".into(),
            stored_doc("Class", "C1", "Next", &next, Some(W46), true, None),
        ));
        let mut pages = default_pages();
        pages.insert(
            "Actual/Class/C1".into(),
            Body::Html(page_html(Some(W46), &tuesday_only, &[0])),
        );
        let env = env(
            FakeBakalari::new(pages, Mode::Ok, Mode::Ok),
            test_config(&[]),
            store_docs,
        )
        .await;
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Ok);
        let actual = doc(&env, "timetables/Class_C1_Actual").await;
        assert_eq!(
            actual["daysOff"],
            json!([{ "day": 0, "date": W46, "name": "" }])
        );
        assert!(
            actual["data"]
                .as_array()
                .is_some_and(|items| items.iter().all(|l| l["day"] != json!(0)))
        );
        assert!(
            change_paths(&env)
                .iter()
                .all(|p| !p.contains("Class_C1_Actual"))
        );
        assert_eq!(
            doc(&env, "aggregates/changes_Actual").await["days"][0]["items"],
            json!([])
        );
        assert_eq!(
            doc(&env, "timetables/Class_C1_Next").await["daysOff"],
            json!([])
        );
    }

    #[tokio::test]
    async fn changed_permanent_schedule_is_fetched_again_on_the_first_run_of_the_day() {
        let new_perm = {
            let mut p = perm();
            p[0] = lesson(0, 1, "Fyzika", "Mgr. Petr Novák", "A101");
            p
        };
        let mut store_docs = initial_docs(true);
        store_docs.retain(|(p, _)| p != "system/permanentRefresh");
        store_docs.push((
            "system/permanentRefresh".into(),
            json!({ "date": "2026-11-08", "checkedAt": "2026-11-08T00:05:00.000Z", "pending": [] }),
        ));
        store_docs.retain(|(p, _)| p != "timetables/Class_C1_Next");
        store_docs.push((
            "timetables/Class_C1_Next".into(),
            stored_doc("Class", "C1", "Next", &perm(), Some(W46), true, None),
        ));
        let mut pages = default_pages();
        pages.insert(
            "Actual/Class/C1".into(),
            Body::Html(page_html(Some(W46), &new_perm, &[])),
        );
        pages.insert(
            "Next/Class/C1".into(),
            Body::Html(page_html(Some(W47), &new_perm, &[])),
        );
        pages.insert(
            "Permanent/Class/C1".into(),
            Body::Html(page_html(None, &new_perm, &[])),
        );
        let env = env(
            FakeBakalari::new(pages, Mode::Ok, Mode::Ok),
            test_config(&[]),
            store_docs,
        )
        .await;
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Ok);
        let mut permanent_calls: Vec<String> = lock(&env.bak.calls)
            .iter()
            .filter(|c| c.url.contains("/Timetable/Public/Permanent/"))
            .map(|c| c.url.split("/Public/").nth(1).unwrap_or("").to_string())
            .collect();
        permanent_calls.sort();
        assert_eq!(
            permanent_calls,
            vec![
                "Permanent/Class/C1",
                "Permanent/Room/R1",
                "Permanent/Room/R2",
                "Permanent/Teacher/T1"
            ]
        );
        assert_eq!(
            doc(&env, "timetables/Class_C1_Permanent").await["data"][0]["subject"],
            json!("Fyzika")
        );
        assert!(
            doc(&env, "timetables/Class_C1_Actual").await["data"]
                .as_array()
                .is_some_and(|items| items.iter().all(|l| l["type"] != json!("removed")))
        );
        assert_eq!(
            doc(&env, "system/permanentRefresh").await["date"],
            json!("2026-11-09")
        );
        assert_eq!(
            doc(&env, "system/permanentRefresh").await["pending"],
            json!([])
        );

        // Later the same day nothing permanent is downloaded again.
        env.bak.clear_calls();
        assert_eq!(run(&env).await.status, RunStatus::Ok);
        assert_eq!(
            env.bak
                .calls_matching("GET", "/Timetable/Public/Permanent/Class/C1"),
            0
        );
    }

    #[tokio::test]
    async fn permanent_schedule_that_failed_is_retried_on_the_next_run_only() {
        let mut store_docs = initial_docs(true);
        store_docs.retain(|(p, _)| p != "system/permanentRefresh");
        store_docs.push((
            "system/permanentRefresh".into(),
            json!({ "date": "2026-11-08", "pending": [] }),
        ));
        let bak = FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok).fail(
            "/Timetable/Public/Permanent/Teacher/T1",
            3,
            Failure::Status(503),
        );
        let env = env(bak, test_config(&[]), store_docs).await;
        run(&env).await;
        assert_eq!(
            doc(&env, "system/permanentRefresh").await["pending"],
            json!(["Teacher_T1_Permanent"])
        );
        assert_eq!(
            doc(&env, "system/permanentRefresh").await["date"],
            json!("2026-11-09")
        );

        env.bak.clear_calls();
        let mut second = opts();
        second.now = Some(
            Utc.with_ymd_and_hms(2026, 11, 9, 5, 15, 0)
                .single()
                .expect("date"),
        );
        let result = prefetch_all_data(&env.state, second).await;
        assert_eq!(
            env.bak
                .calls_matching("GET", "/Timetable/Public/Permanent/Teacher/T1"),
            1
        );
        assert_eq!(
            env.bak
                .calls_matching("GET", "/Timetable/Public/Permanent/Class/C1"),
            0
        );
        assert_eq!(result.stats.error_count, 0);
        assert_eq!(
            doc(&env, "system/permanentRefresh").await["pending"],
            json!([])
        );
    }

    #[tokio::test]
    async fn unavailable_teacher_and_room_pages_are_partial_and_the_class_changes_are_kept() {
        let keys = [
            "Actual/Teacher/T1",
            "Next/Teacher/T1",
            "Actual/Room/R1",
            "Next/Room/R1",
            "Actual/Room/R2",
            "Next/Room/R2",
        ];
        let mut bak = FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok);
        for key in keys {
            bak = bak.fail(
                &format!("/Timetable/Public/{key}"),
                99,
                Failure::Status(503),
            );
        }
        let env = env(bak, test_config(&[]), initial_docs(true)).await;
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Partial);
        assert!(!result.success);
        assert_eq!(result.stats.error_count, 6);
        assert_eq!(result.stats.success_count, 2);
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("6 of 8 timetables not refreshed")
        );
        assert_eq!(
            doc(&env, "metadata/lastPrefetch").await["status"],
            json!("partial")
        );
        assert_eq!(change_paths(&env).len(), 1);
    }

    #[tokio::test]
    async fn expired_session_mid_run_is_renewed_once_and_the_page_is_downloaded_again() {
        let mut pages = default_pages();
        for key in [
            "Actual/Teacher/T1",
            "Next/Teacher/T1",
            "Actual/Room/R1",
            "Next/Room/R1",
        ] {
            let html = match &pages[key] {
                Body::Html(html) => html.clone(),
                Body::FormUntilSecondLogin(html) => html.clone(),
            };
            pages.insert(key.to_string(), Body::FormUntilSecondLogin(html));
        }
        let env = env(
            FakeBakalari::new(pages, Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Ok);
        assert_eq!(result.stats.error_count, 0);
        assert_eq!(result.stats.empty_guarded, 0);
        assert_eq!(env.bak.posts(), 2, "exactly one re-login");
        assert!(doc(&env, "timetables/Room_R1_Actual").await.is_object());
    }

    #[tokio::test]
    async fn login_form_after_the_relogin_leaves_partial_without_empty_page_noise() {
        let mut pages = default_pages();
        for key in [
            "Actual/Teacher/T1",
            "Next/Teacher/T1",
            "Actual/Room/R1",
            "Next/Room/R1",
            "Actual/Room/R2",
            "Next/Room/R2",
        ] {
            pages.insert(key.to_string(), Body::Html(LOGIN_FORM.to_string()));
        }
        let mut docs = initial_docs(true);
        docs.push((
            "timetables/Room_R1_Actual".into(),
            stored_doc("Room", "R1", "Actual", &a45()[..1], Some(W45), true, None),
        ));
        let env = env(
            FakeBakalari::new(pages, Mode::Ok, Mode::Ok),
            test_config(&[]),
            docs,
        )
        .await;
        let result = run(&env).await;
        assert_eq!(result.status, RunStatus::Partial);
        assert_eq!(result.stats.error_count, 6);
        assert_eq!(result.stats.empty_guarded, 0);
        assert!(result.error.unwrap_or_default().contains("login page"));
        assert_eq!(env.bak.posts(), 2, "one re-login per run, not one per page");
        assert_eq!(
            doc(&env, "timetables/Room_R1_Actual").await["weekStart"],
            json!(W45)
        );
    }

    #[tokio::test]
    async fn failed_relogin_stops_the_rest_of_the_run() {
        let keys = [
            "Actual/Teacher/T1",
            "Next/Teacher/T1",
            "Actual/Room/R1",
            "Next/Room/R1",
            "Actual/Room/R2",
            "Next/Room/R2",
        ];
        for (relogin, posts, logins_on_get, error) in [
            (Mode::WrongPassword, 2, 2, "login rejected"),
            (Mode::Network, 1, 2, "ECONNRESET"),
        ] {
            let mut pages = default_pages();
            for key in keys {
                pages.insert(key.to_string(), Body::Html(LOGIN_FORM.to_string()));
            }
            let env = env(
                FakeBakalari::new(pages, Mode::Ok, relogin),
                test_config(&[]),
                initial_docs(true),
            )
            .await;
            let result = run(&env).await;
            assert_eq!(env.bak.posts(), posts, "{relogin:?}");
            assert_eq!(env.bak.logins_on_get(), logins_on_get, "{relogin:?}");
            assert_eq!(result.status, RunStatus::Partial);
            assert_eq!(result.stats.error_count, 6);
            assert_eq!(result.stats.success_count, 2);
            let message = result.error.unwrap_or_default();
            assert!(message.contains("session lost"), "{message}");
            assert!(message.contains(error), "{message}");
            assert_eq!(
                change_paths(&env).len(),
                1,
                "what was downloaded is processed as usual"
            );

            // The lost session is not carried over: the next run is a normal one.
            let next_env = Env {
                bak: Arc::new(FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok)),
                ..env_clone_handles(&env)
            };
            let mut state = next_env.state.clone();
            state.http = next_env.bak.clone();
            assert_eq!(
                prefetch_all_data(&state, opts()).await.status,
                RunStatus::Ok
            );
        }
    }

    #[tokio::test]
    async fn failed_relogin_right_after_the_first_login_is_login_failed_or_network() {
        for (relogin, expected) in [
            (Mode::WrongPassword, RunStatus::LoginFailed),
            (Mode::Network, RunStatus::Network),
        ] {
            let pages: HashMap<String, Body> = default_pages()
                .into_keys()
                .map(|k| (k, Body::Html(LOGIN_FORM.to_string())))
                .collect();
            let env = env(
                FakeBakalari::new(pages, Mode::Ok, relogin),
                test_config(&[]),
                initial_docs(true),
            )
            .await;
            clear_writes(&env);
            let result = run(&env).await;
            assert_eq!(result.status, expected, "{relogin:?}");
            assert!(env.bak.posts() <= 2);
            assert_eq!(env.bak.logins_on_get(), 2);
            assert!(written(&env).is_empty());
        }
    }

    #[tokio::test]
    async fn change_document_is_written_once_and_atomically_with_its_snapshot() {
        let mut docs = initial_docs(true);
        docs.retain(|(p, _)| p != "timetables/Class_C1_Actual");
        let permanent = parsed(None, &perm());
        docs.push((
            "timetables/Class_C1_Actual".into(),
            stored_doc(
                "Class",
                "C1",
                "Actual",
                &n46_old(),
                Some(W46),
                true,
                Some(&permanent),
            ),
        ));
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            docs,
        )
        .await;
        let before = doc(&env, "timetables/Class_C1_Actual").await;
        *lock(&env.flaky.batch_fails_once_for) = Some("timetables/Class_C1_Actual".into());
        let first = run(&env).await;
        assert_eq!(first.stats.error_count, 1);
        assert!(
            change_paths(&env).is_empty(),
            "no change document without its snapshot"
        );
        assert_eq!(doc(&env, "timetables/Class_C1_Actual").await, before);

        let second = run(&env).await;
        assert_eq!(second.stats.error_count, 0);
        let changes = change_paths(&env);
        assert_eq!(changes.len(), 1);
        assert_eq!(
            doc(&env, &changes[0]).await["changes"][0]["type"],
            json!("substitution")
        );
        assert_ne!(doc(&env, "timetables/Class_C1_Actual").await, before);
    }

    #[tokio::test]
    async fn a_change_that_returns_and_happens_again_gets_a_new_document() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        let with_sub = default_pages();
        let mut without = default_pages();
        without.insert(
            "Actual/Class/C1".into(),
            Body::Html(page_html(Some(W46), &n46_old(), &[])),
        );
        for pages in [with_sub, without, default_pages()] {
            let bak = Arc::new(FakeBakalari::new(pages, Mode::Ok, Mode::Ok));
            let mut state = env.state.clone();
            state.http = bak;
            assert_eq!(
                prefetch_all_data(&state, opts()).await.status,
                RunStatus::Ok
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let mut kinds = Vec::new();
        for path in change_paths(&env) {
            let types: Vec<String> = doc(&env, &path).await["changes"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(|c| c["type"].as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            kinds.push(types.join("+"));
        }
        kinds.sort();
        assert_eq!(kinds, vec!["substitution", "substitution", "substitution"]);
    }

    #[tokio::test]
    async fn the_run_future_is_send_so_the_scheduler_can_spawn_it() {
        fn assert_send<T: Send>(_: T) {}
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        assert_send(prefetch_all_data(&env.state, opts()));
    }

    #[tokio::test]
    async fn lessons_fetched_with_the_permanent_schedule_show_the_cancelled_ones() {
        let env = env(
            FakeBakalari::new(default_pages(), Mode::Ok, Mode::Ok),
            test_config(&[]),
            initial_docs(true),
        )
        .await;
        run(&env).await;
        let actual = doc(&env, "timetables/Class_C1_Actual").await;
        let removed: Vec<String> = actual["data"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|l| l["type"] == json!("removed"))
                    .map(|l| l["subject"].as_str().unwrap_or("").to_string())
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(removed, vec!["Matematika".to_string()]);
    }

    // ---------------------------------------------------------------- empty weeks

    const W48: &str = "2026-11-23";
    // Week 47, Prague time (CET = UTC+1)
    const MON47_0010: &str = "2026-11-15T23:10:00Z";
    const MON47_0020: &str = "2026-11-15T23:20:00Z";
    const MON47_0300: &str = "2026-11-16T02:00:00Z";
    const MON47_0310: &str = "2026-11-16T02:10:00Z";
    const MON47_0559: &str = "2026-11-16T04:59:00Z";
    const MON47_0600: &str = "2026-11-16T05:00:00Z";
    const TUE47: &str = "2026-11-17T09:00:00Z";
    const TUE47_1010: &str = "2026-11-17T09:10:00Z";

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("rfc3339")
            .with_timezone(&Utc)
    }

    async fn run_at(env: &Env, now: &str) -> PrefetchResult {
        prefetch_all_data(
            &env.state,
            PrefetchOptions {
                now: Some(at(now)),
                retry_delay_ms: Some(0),
            },
        )
        .await
    }

    /// One of several runs on the same store: the fake serves `pages` for this run only.
    async fn run_on(env: &Env, pages: HashMap<String, Body>, now: &str) -> PrefetchResult {
        let mut state = env.state.clone();
        state.http = Arc::new(FakeBakalari::new(pages, Mode::Ok, Mode::Ok));
        prefetch_all_data(
            &state,
            PrefetchOptions {
                now: Some(at(now)),
                retry_delay_ms: Some(0),
            },
        )
        .await
    }

    /// What the change documents `paths` report: "type:day-hour" per change.
    async fn reported(env: &Env, paths: &[String]) -> Vec<Vec<String>> {
        let mut all = Vec::new();
        for path in paths {
            let changes = doc(env, path).await["changes"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            all.push(
                changes
                    .iter()
                    .map(|c| {
                        format!(
                            "{}:{}-{}",
                            c["type"].as_str().unwrap_or(""),
                            c["day"],
                            c["hour"]
                        )
                    })
                    .collect(),
            );
        }
        all
    }

    /// A counter of the result as it is serialized (`emptyAccepted`, ...); 0 when absent.
    fn counter(result: &PrefetchResult, key: &str) -> u64 {
        to_json(result)
            .get(key)
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    fn put(docs: &mut Vec<(String, Value)>, path: &str, value: Value) {
        docs.retain(|(p, _)| p != path);
        docs.push((path.to_string(), value));
    }

    fn html(text: String) -> Body {
        Body::Html(text)
    }

    /// Pages one week after `default_pages()`: Actual = week 47, Next = week 48.
    fn week47_pages(extra: Vec<(&str, Body)>) -> HashMap<String, Body> {
        let n = n47();
        let mut pages = default_pages();
        for (key, body) in [
            ("Actual/Class/C1", html(page_html(Some(W47), &n, &[]))),
            ("Next/Class/C1", html(page_html(Some(W48), &n, &[]))),
            (
                "Actual/Teacher/T1",
                html(page_html(Some(W47), &n[..1], &[])),
            ),
            ("Next/Teacher/T1", html(page_html(Some(W48), &n[..1], &[]))),
            ("Actual/Room/R1", html(page_html(Some(W47), &n[..1], &[]))),
            ("Next/Room/R1", html(page_html(Some(W48), &n[..1], &[]))),
            ("Actual/Room/R2", html(page_html(Some(W47), &n[1..2], &[]))),
            ("Next/Room/R2", html(page_html(Some(W48), &n[1..2], &[]))),
        ]
        .into_iter()
        .chain(extra)
        {
            pages.insert(key.to_string(), body);
        }
        pages
    }

    fn room(lessons: &[TestLesson], schedule: &str, week: &str) -> Value {
        stored_doc("Room", "R1", schedule, lessons, Some(week), true, None)
    }

    /// `initial_docs` during week 47: room A101 still holds week 46, its Next of week 47 was empty.
    fn week47_docs() -> Vec<(String, Value)> {
        let a = a46();
        let mut docs = initial_docs(true);
        put(
            &mut docs,
            "timetables/Room_R1_Actual",
            room(&[a[0].clone(), a[2].clone()], "Actual", W46),
        );
        put(&mut docs, "timetables/Room_R1_Next", room(&[], "Next", W47));
        docs
    }

    async fn week47_env(extra: Vec<(&str, Body)>, docs: Vec<(String, Value)>) -> Env {
        env(
            FakeBakalari::new(week47_pages(extra), Mode::Ok, Mode::Ok),
            test_config(&[]),
            docs,
        )
        .await
    }

    fn empty_page(week: &str, day_off: &[usize]) -> Body {
        html(page_html(Some(week), &[], day_off))
    }

    /// Lines the run logged (tracing, current thread).
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Logs {
        fn capture(&self) -> tracing::subscriber::DefaultGuard {
            crate::test_log::reliable_scoped_capture();
            let sink = self.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || sink.clone())
                .finish();
            tracing::subscriber::set_default(subscriber)
        }

        /// The warnings that contain `text`.
        fn warnings(&self, text: &str) -> Vec<String> {
            self.lines(text)
                .into_iter()
                .filter(|line| line.contains(" WARN "))
                .collect()
        }

        /// The lines (any level) that contain `text`.
        fn lines(&self, text: &str) -> Vec<String> {
            String::from_utf8_lossy(&lock(&self.0))
                .lines()
                .filter(|line| line.contains(text))
                .map(str::to_string)
                .collect()
        }
    }

    #[tokio::test]
    async fn empty_week_1_an_empty_page_of_the_same_week_without_days_off_is_kept() {
        let n = n47();
        let mut docs = week47_docs();
        put(
            &mut docs,
            "timetables/Room_R1_Actual",
            room(&[n[0].clone(), n[2].clone()], "Actual", W47),
        );
        let env = week47_env(vec![("Actual/Room/R1", empty_page(W47, &[]))], docs).await;
        let before = doc(&env, "timetables/Room_R1_Actual").await;
        let result = run_at(&env, TUE47).await;
        assert_eq!(result.stats.empty_guarded, 1);
        assert_eq!(counter(&result, "emptyAccepted"), 0);
        assert_eq!(doc(&env, "timetables/Room_R1_Actual").await, before);
        assert!(change_paths(&env).is_empty());
    }

    #[tokio::test]
    async fn empty_week_2_actual_after_the_stored_week_ended_is_stored_empty_and_nothing_is_reported()
     {
        let logs = Logs::default();
        let _guard = logs.capture();
        let env = week47_env(
            vec![("Actual/Room/R1", empty_page(W47, &[]))],
            week47_docs(),
        )
        .await;
        let result = run_at(&env, MON47_0600).await;

        assert_eq!(result.status, RunStatus::Ok);
        assert_eq!(to_json(&result)["emptyAccepted"], json!(1));
        assert_eq!(result.stats.empty_guarded, 0);
        let stored = doc(&env, "timetables/Room_R1_Actual").await;
        assert_eq!(stored["data"], json!([]));
        assert_eq!(stored["lessonCount"], json!(0));
        assert_eq!(stored["weekStart"], json!(W47));
        assert_eq!(stored["daysOff"], json!([]));
        assert!(
            change_paths(&env).is_empty(),
            "nothing is reported (no baseline either: week 46 is over, the Next of week 47 has no lessons)"
        );
        // free rooms: A101 counts as free in week 47, its lessons of week 46 are gone
        let free = doc(&env, "aggregates/freeRooms_Actual").await;
        assert_eq!(free["weekStart"], json!(W47));
        assert_eq!(
            free["rooms"],
            json!([{ "id": "R1", "name": "A101" }, { "id": "R2", "name": "A102" }])
        );
        assert_eq!(free["free"]["0-1"], json!(["R1", "R2"]));
        assert_eq!(free["free"]["1-1"], json!(["R1", "R2"]));
        let lines = logs.warnings("Room/A101/Actual");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains(
                "empty page accepted (week 2026-11-09 ended, now 2026-11-16), replacing the previous snapshot (2 lessons), no changes reported"
            ),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn empty_week_3_the_same_before_six_on_monday_is_kept() {
        let env = week47_env(
            vec![("Actual/Room/R1", empty_page(W47, &[]))],
            week47_docs(),
        )
        .await;
        let before = doc(&env, "timetables/Room_R1_Actual").await;
        let result = run_at(&env, MON47_0559).await;
        assert_eq!(result.stats.empty_guarded, 1);
        assert_eq!(counter(&result, "emptyAccepted"), 0);
        assert_eq!(doc(&env, "timetables/Room_R1_Actual").await, before);
    }

    #[tokio::test]
    async fn empty_week_4_a_stored_next_of_that_week_with_lessons_holds_the_snapshot_until_the_next_moves_on()
     {
        let mut docs = week47_docs();
        put(
            &mut docs,
            "timetables/Room_R1_Next",
            room(&n47()[..1], "Next", W47),
        );
        // its Next page: week 48 with a lesson
        let pages = || week47_pages(vec![("Actual/Room/R1", empty_page(W47, &[]))]);
        let env = week47_env(Vec::new(), docs).await;
        let before = doc(&env, "timetables/Room_R1_Actual").await;
        // Tuesday 10:00
        let result = run_on(&env, pages(), TUE47).await;
        assert_eq!(result.stats.empty_guarded, 1);
        assert_eq!(counter(&result, "emptyAccepted"), 0);
        assert_eq!(doc(&env, "timetables/Room_R1_Actual").await, before);
        assert!(change_paths(&env).is_empty(), "kept: nothing is reported");
        assert_eq!(
            doc(&env, "timetables/Room_R1_Next").await["weekStart"],
            json!(W48),
            "the Next moved on to week 48 in this run"
        );
        // 10:10: the stored Next is of week 48, nothing holds the empty week back any more
        let result = run_on(&env, pages(), TUE47_1010).await;
        assert_eq!(counter(&result, "emptyAccepted"), 1);
        assert_eq!(result.stats.empty_guarded, 0);
        let stored = doc(&env, "timetables/Room_R1_Actual").await;
        assert_eq!(
            (&stored["weekStart"], &stored["lessonCount"]),
            (&json!(W47), &json!(0))
        );
        assert!(
            change_paths(&env).is_empty(),
            "nothing is reported (not compared, and no Next of week 47 is stored any more)"
        );
    }

    #[tokio::test]
    async fn empty_week_5_next_after_the_week_flip_is_stored_empty_also_without_a_week() {
        let logs = Logs::default();
        let _guard = logs.capture();
        // since Monday the Next pages of week 48 came back empty, the stored ones are still week 47
        let n = n47();
        let mut docs = week47_docs();
        put(
            &mut docs,
            "timetables/Room_R1_Next",
            room(&n[..1], "Next", W47),
        );
        put(
            &mut docs,
            "timetables/Room_R2_Next",
            stored_doc("Room", "R2", "Next", &n[1..2], Some(W47), true, None),
        );
        let env = week47_env(
            vec![
                ("Next/Room/R1", empty_page(W48, &[])),
                // no week on the page
                (
                    "Next/Room/R2",
                    html("<html><body><h1>Rozvrh</h1></body></html>".to_string()),
                ),
            ],
            docs,
        )
        .await;
        let result = run_at(&env, TUE47).await;

        assert_eq!(to_json(&result)["emptyAccepted"], json!(2));
        assert_eq!(result.stats.empty_guarded, 0);
        let r1 = doc(&env, "timetables/Room_R1_Next").await;
        assert_eq!(
            (&r1["weekStart"], &r1["lessonCount"]),
            (&json!(W48), &json!(0))
        );
        let r2 = doc(&env, "timetables/Room_R2_Next").await;
        assert_eq!(
            (&r2["weekStart"], &r2["lessonCount"]),
            (&Value::Null, &json!(0)),
            "stored as the page is"
        );
        assert!(
            change_paths(&env).is_empty(),
            "nothing is reported (a Next is compared only with the same week)"
        );
        assert_eq!(
            doc(&env, "aggregates/freeRooms_Next").await["weekStart"],
            json!(W48),
            "the Next board is not stuck on week 47"
        );
        let lines = logs.warnings("Room/A102/Next");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("week 2026-11-16 ended, now 2026-11-23")),
            "{lines:?}"
        );
    }

    /// One class, one teacher, eight rooms; the `schedule` pages of the first `empty`
    /// rooms come back empty after their stored week.
    async fn many_rooms_env(empty: usize, schedule: &str) -> Env {
        let n = n47();
        let a = a46();
        let (page_week, stored_week) = if schedule == "Actual" {
            (W47, W46)
        } else {
            (W48, W47)
        };
        let mut definitions = String::from(
            "<html><body><select id=\"selectedClass\"><option value=\"C1\">1.A</option></select>\
             <select id=\"selectedTeacher\"><option value=\"T1\">Cvičná Jana</option></select>\
             <select id=\"selectedRoom\">",
        );
        let mut extra: Vec<(String, Body)> = Vec::new();
        let mut docs = initial_docs(true);
        for i in 1..=8 {
            let id = format!("R{i}");
            definitions.push_str(&format!("<option value=\"{id}\">B{i}</option>"));
            put(
                &mut docs,
                &format!("timetables/Room_{id}_Permanent"),
                stored_doc("Room", &id, "Permanent", &perm()[..1], None, true, None),
            );
            extra.push((
                format!("Permanent/Room/{id}"),
                html(page_html(None, &perm()[..1], &[])),
            ));
            extra.push((
                format!("Actual/Room/{id}"),
                html(page_html(Some(W47), &n[..1], &[])),
            ));
            extra.push((
                format!("Next/Room/{id}"),
                html(page_html(Some(W48), &n[..1], &[])),
            ));
            if i <= empty {
                put(
                    &mut docs,
                    &format!("timetables/Room_{id}_{schedule}"),
                    stored_doc(
                        "Room",
                        &id,
                        schedule,
                        &a[..1],
                        Some(stored_week),
                        true,
                        None,
                    ),
                );
                extra.push((format!("{schedule}/Room/{id}"), empty_page(page_week, &[])));
            }
        }
        definitions.push_str("</select></body></html>");
        let mut pages = week47_pages(Vec::new());
        pages.extend(extra);
        let mut bak = FakeBakalari::new(pages, Mode::Ok, Mode::Ok);
        bak.definitions = definitions;
        env(bak, test_config(&[]), docs).await
    }

    #[tokio::test]
    async fn empty_week_6_too_many_empty_pages_at_once_are_all_kept_with_one_warning() {
        // 10 Actual timetables (1 class, 1 teacher, 8 rooms): the limit is max(5, 1) = 5
        {
            let logs = Logs::default();
            let _guard = logs.capture();
            let env = many_rooms_env(6, "Actual").await;
            let before = doc(&env, "timetables/Room_R1_Actual").await;
            let result = run_at(&env, TUE47).await;
            assert_eq!(result.stats.empty_guarded, 6);
            assert_eq!(counter(&result, "emptyAccepted"), 0);
            assert_eq!(
                result.status,
                RunStatus::Partial,
                "kept snapshots count as not refreshed, as before"
            );
            assert_eq!(doc(&env, "timetables/Room_R1_Actual").await, before);
            let mass = logs.warnings("came back empty after their week ended");
            assert_eq!(mass.len(), 1, "{mass:?}");
            assert!(
                mass[0].contains(
                    "6 Actual timetables came back empty after their week ended (limit 5)"
                ),
                "{mass:?}"
            );
        }
        // exactly at the limit: accepted
        let env = many_rooms_env(5, "Actual").await;
        let result = run_at(&env, TUE47).await;
        assert_eq!(to_json(&result)["emptyAccepted"], json!(5));
        assert_eq!(result.stats.empty_guarded, 0);
        assert_eq!(result.status, RunStatus::Ok);
        assert_eq!(
            doc(&env, "timetables/Room_R5_Actual").await["lessonCount"],
            json!(0)
        );
    }

    #[tokio::test]
    async fn empty_week_7_days_off_covering_every_stored_lesson_store_the_empty_page() {
        // Monday of week 47 was declared a day off after the snapshot with its lesson was stored
        let mut docs = week47_docs();
        put(
            &mut docs,
            "timetables/Room_R1_Actual",
            room(&n47()[..1], "Actual", W47),
        );
        let env = week47_env(vec![("Actual/Room/R1", empty_page(W47, &[0]))], docs).await;
        let result = run_at(&env, MON47_0559).await;
        assert_eq!(to_json(&result)["emptyAccepted"], json!(1));
        assert_eq!(result.stats.empty_guarded, 0);
        let stored = doc(&env, "timetables/Room_R1_Actual").await;
        assert_eq!(stored["data"], json!([]));
        assert_eq!(stored["weekStart"], json!(W47));
        assert_eq!(
            stored["daysOff"],
            json!([{ "day": 0, "date": W47, "name": "" }])
        );
        assert!(
            change_paths(&env).is_empty(),
            "compared, the Monday lesson would be reported as cancelled"
        );
    }

    #[tokio::test]
    async fn empty_week_8_days_off_that_do_not_cover_the_stored_lessons_keep_the_snapshot() {
        let n = n47();
        let mut docs = week47_docs();
        put(
            &mut docs,
            "timetables/Room_R1_Actual",
            room(&[n[0].clone(), n[2].clone()], "Actual", W47),
        );
        let env = week47_env(vec![("Actual/Room/R1", empty_page(W47, &[0]))], docs).await;
        let before = doc(&env, "timetables/Room_R1_Actual").await;
        let result = run_at(&env, TUE47).await;
        assert_eq!(result.stats.empty_guarded, 1);
        assert_eq!(counter(&result, "emptyAccepted"), 0);
        assert_eq!(doc(&env, "timetables/Room_R1_Actual").await, before);
        assert!(change_paths(&env).is_empty());
    }

    #[tokio::test]
    async fn empty_week_9_permanent_and_a_snapshot_without_week_start_are_kept() {
        let mut docs = week47_docs();
        put(
            &mut docs,
            "timetables/Room_R1_Actual",
            stored_doc("Room", "R1", "Actual", &a46()[..1], Some(W46), false, None),
        );
        // the permanent schedules are re-checked in the first run of the day (stored: 2026-11-09)
        let env = week47_env(
            vec![
                ("Actual/Room/R1", empty_page(W47, &[])),
                ("Permanent/Room/R1", html(page_html(None, &[], &[]))),
            ],
            docs,
        )
        .await;
        let actual = doc(&env, "timetables/Room_R1_Actual").await;
        let permanent = doc(&env, "timetables/Room_R1_Permanent").await;
        let result = run_at(&env, TUE47).await;
        assert_eq!(result.stats.empty_guarded, 2);
        assert_eq!(counter(&result, "emptyAccepted"), 0);
        assert_eq!(doc(&env, "timetables/Room_R1_Actual").await, actual);
        assert_eq!(doc(&env, "timetables/Room_R1_Permanent").await, permanent);
    }

    #[tokio::test]
    async fn empty_week_10_lessons_after_an_accepted_empty_week_are_not_compared_with_a_next_of_that_week()
     {
        let n = n47();
        let env = week47_env(Vec::new(), week47_docs()).await;
        // Monday 6:00: the empty week is accepted; Bakaláři still shows week 47 as the Next
        let first = run_on(
            &env,
            week47_pages(vec![
                ("Actual/Room/R1", empty_page(W47, &[])),
                ("Next/Room/R1", html(page_html(Some(W47), &n[..1], &[]))),
            ]),
            MON47_0600,
        )
        .await;
        assert_eq!(counter(&first, "emptyAccepted"), 1);
        let next = doc(&env, "timetables/Room_R1_Next").await;
        assert_eq!(
            (&next["weekStart"], &next["lessonCount"]),
            (&json!(W47), &json!(1))
        );
        let lessons = html(page_html(Some(W47), &[n[0].clone(), n[2].clone()], &[]));
        let result = run_on(&env, week47_pages(vec![("Actual/Room/R1", lessons)]), TUE47).await;
        assert_eq!(counter(&result, "emptyAccepted"), 0);
        let stored = doc(&env, "timetables/Room_R1_Actual").await;
        assert_eq!(
            (&stored["weekStart"], &stored["lessonCount"]),
            (&json!(W47), &json!(2))
        );
        assert!(
            change_paths(&env).is_empty(),
            "neither the empty snapshot nor the Next of week 47 is a baseline: the Tuesday lesson is not reported as added"
        );
    }

    #[tokio::test]
    async fn empty_week_11_the_actual_of_a_class_with_a_permanent_schedule_is_not_accepted() {
        let logs = Logs::default();
        let _guard = logs.capture();
        let permanent = parsed(None, &perm());
        let mut docs = initial_docs(true);
        put(
            &mut docs,
            "timetables/Class_C1_Actual",
            stored_doc(
                "Class",
                "C1",
                "Actual",
                &a46(),
                Some(W46),
                true,
                Some(&permanent),
            ),
        );
        let env = week47_env(vec![("Actual/Class/C1", empty_page(W47, &[]))], docs).await;
        let before = doc(&env, "timetables/Class_C1_Actual").await;
        let result = run_at(&env, TUE47).await;
        assert_eq!(result.stats.empty_guarded, 1);
        assert_eq!(counter(&result, "emptyAccepted"), 0);
        assert_eq!(doc(&env, "timetables/Class_C1_Actual").await, before);
        assert!(change_paths(&env).is_empty());
        let lines = logs.warnings("Class/1.A/Actual");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].ends_with("no changes reported"), "{lines:?}");
    }

    #[tokio::test]
    async fn empty_week_12_days_off_at_night_with_a_next_of_that_week_with_lessons_keep_the_snapshot_in_both_runs()
     {
        let n = n47();
        let mut docs = week47_docs();
        // Monday only
        put(
            &mut docs,
            "timetables/Room_R1_Actual",
            room(&a46()[..1], "Actual", W46),
        );
        put(
            &mut docs,
            "timetables/Room_R1_Next",
            room(&[n[0].clone(), n[2].clone()], "Next", W47),
        );
        let env = week47_env(Vec::new(), docs).await;
        let before = doc(&env, "timetables/Room_R1_Actual").await;
        // the Next of week 48 is not published yet (kept as well)
        let pages = || {
            week47_pages(vec![
                ("Actual/Room/R1", empty_page(W47, &[0])),
                ("Next/Room/R1", empty_page(W48, &[])),
            ])
        };
        let mut runs = Vec::new();
        for now in [MON47_0010, MON47_0020] {
            let logs = Logs::default();
            let _guard = logs.capture();
            let result = run_on(&env, pages(), now).await;
            let kept = logs
                .warnings("Room/A101/Actual: empty page, keeping the previous snapshot")
                .len();
            runs.push((result, kept));
        }
        assert!(
            change_paths(&env).is_empty(),
            "stored empty, the next run would have compared the page with this Next: both lessons cancelled"
        );
        assert_eq!(doc(&env, "timetables/Room_R1_Actual").await, before);
        for (result, kept) in runs {
            assert_eq!(counter(&result, "emptyAccepted"), 0);
            assert_eq!(
                result.stats.empty_guarded, 2,
                "the Actual and the unpublished Next of room A101"
            );
            assert_eq!(kept, 1);
        }
    }

    #[tokio::test]
    async fn empty_week_13_after_a_reported_change_days_off_then_lessons_report_only_the_new_lesson()
     {
        let n = n47();
        let thursday = lesson(3, 1, "Fyzika", "Mgr. Hana Náčrtová", "A101");
        let mut docs = week47_docs();
        put(
            &mut docs,
            "timetables/Room_R1_Next",
            room(&[n[0].clone(), n[2].clone()], "Next", W47),
        );
        let env = week47_env(Vec::new(), docs).await;
        let pages_with = |actual: Body| {
            week47_pages(vec![
                ("Actual/Room/R1", actual),
                ("Next/Room/R1", empty_page(W48, &[])),
            ])
        };
        // Monday 0:10: the Tuesday lesson of the Next of week 47 is gone
        run_on(
            &env,
            pages_with(html(page_html(Some(W47), &n[..1], &[]))),
            MON47_0010,
        )
        .await;
        let first = change_paths(&env);
        assert_eq!(
            reported(&env, &first).await,
            vec![vec!["lesson_removed:1-1".to_string()]]
        );
        // 3:00: no lessons, Monday is a day off
        run_on(&env, pages_with(empty_page(W47, &[0])), MON47_0300).await;
        // 3:10: the Monday lesson is back, a Thursday lesson is new
        run_on(
            &env,
            pages_with(html(page_html(Some(W47), &[n[0].clone(), thursday], &[]))),
            MON47_0310,
        )
        .await;
        let added: Vec<String> = change_paths(&env)
            .into_iter()
            .filter(|path| !first.contains(path))
            .collect();
        assert_eq!(
            reported(&env, &added).await,
            vec![vec!["lesson_added:3-1".to_string()]],
            "the cancelled Tuesday lesson is not reported again"
        );
        assert_eq!(
            doc(&env, "timetables/Room_R1_Actual").await["lessonCount"],
            json!(2)
        );
    }

    #[tokio::test]
    async fn empty_week_14_the_same_empty_page_again_after_the_acceptance_reports_nothing_and_skips_the_write()
     {
        let mut days_off = week47_docs();
        put(
            &mut days_off,
            "timetables/Room_R1_Actual",
            room(&n47()[..1], "Actual", W47),
        );
        let cases = [
            (
                "days off",
                days_off,
                [0usize].as_slice(),
                [MON47_0300, MON47_0310],
            ),
            (
                "week ended",
                week47_docs(),
                [].as_slice(),
                [MON47_0600, TUE47],
            ),
        ];
        for (name, docs, day_off, runs) in cases {
            let env = week47_env(Vec::new(), docs).await;
            let pages = || week47_pages(vec![("Actual/Room/R1", empty_page(W47, day_off))]);
            assert_eq!(
                counter(&run_on(&env, pages(), runs[0]).await, "emptyAccepted"),
                1,
                "{name}"
            );
            let accepted = doc(&env, "timetables/Room_R1_Actual").await;
            let logs = Logs::default();
            let result = {
                let _guard = logs.capture();
                run_on(&env, pages(), runs[1]).await
            };
            assert_eq!(
                counter(&result, "emptyAccepted"),
                0,
                "{name}: an empty snapshot is not replaced again"
            );
            assert_eq!(result.stats.empty_guarded, 0, "{name}");
            assert_eq!(
                doc(&env, "timetables/Room_R1_Actual").await,
                accepted,
                "{name}: not written again"
            );
            assert_eq!(
                logs.lines("⏭️  Room/A101/Actual (No changes, skipped write)")
                    .len(),
                1,
                "{name}"
            );
            assert!(change_paths(&env).is_empty(), "{name}");
        }
    }

    #[tokio::test]
    async fn empty_week_15_the_mass_limit_applies_to_next_as_well() {
        // 10 Next timetables (1 class, 1 teacher, 8 rooms): the limit is max(5, 1) = 5
        {
            let logs = Logs::default();
            let _guard = logs.capture();
            let env = many_rooms_env(6, "Next").await;
            let before = doc(&env, "timetables/Room_R1_Next").await;
            let result = run_at(&env, TUE47).await;
            assert_eq!(result.stats.empty_guarded, 6);
            assert_eq!(counter(&result, "emptyAccepted"), 0);
            assert_eq!(result.status, RunStatus::Partial);
            assert_eq!(doc(&env, "timetables/Room_R1_Next").await, before);
            let mass = logs.warnings("came back empty after their week ended");
            assert_eq!(mass.len(), 1, "{mass:?}");
            assert!(
                mass[0]
                    .contains("6 Next timetables came back empty after their week ended (limit 5)"),
                "{mass:?}"
            );
        }
        // exactly at the limit: accepted
        let env = many_rooms_env(5, "Next").await;
        let result = run_at(&env, TUE47).await;
        assert_eq!(counter(&result, "emptyAccepted"), 5);
        assert_eq!(result.stats.empty_guarded, 0);
        assert_eq!(result.status, RunStatus::Ok);
        let next = doc(&env, "timetables/Room_R5_Next").await;
        assert_eq!(
            (&next["weekStart"], &next["lessonCount"]),
            (&json!(W48), &json!(0))
        );
    }

    #[tokio::test]
    async fn empty_week_16_a_next_of_that_week_with_lessons_stored_after_the_acceptance_is_no_baseline()
     {
        let n = n47();
        // Monday 3:00, days off; Bakaláři still shows week 47 as the Next. 3:10: the same empty page.
        {
            let mut docs = week47_docs();
            put(
                &mut docs,
                "timetables/Room_R1_Actual",
                room(&n[..1], "Actual", W47),
            );
            let env = week47_env(Vec::new(), docs).await;
            let pages = || {
                week47_pages(vec![
                    ("Actual/Room/R1", empty_page(W47, &[0])),
                    ("Next/Room/R1", html(page_html(Some(W47), &n[..1], &[]))),
                ])
            };
            assert_eq!(
                counter(&run_on(&env, pages(), MON47_0300).await, "emptyAccepted"),
                1
            );
            let next = doc(&env, "timetables/Room_R1_Next").await;
            assert_eq!(
                (&next["weekStart"], &next["lessonCount"]),
                (&json!(W47), &json!(1))
            );
            let accepted = doc(&env, "timetables/Room_R1_Actual").await;
            run_on(&env, pages(), MON47_0310).await;
            assert!(
                change_paths(&env).is_empty(),
                "compared with this Next, the Monday lesson would be reported as cancelled"
            );
            assert_eq!(doc(&env, "timetables/Room_R1_Actual").await, accepted);
        }
        // Monday 6:00: a page without dates is accepted (stored without a week), the Next of
        // week 47 gets a lesson; Tuesday: the page of week 47 with two lessons
        {
            let env = week47_env(Vec::new(), week47_docs()).await;
            let undated = html("<html><body><h1>Rozvrh</h1></body></html>".to_string());
            let first = run_on(
                &env,
                week47_pages(vec![
                    ("Actual/Room/R1", undated),
                    ("Next/Room/R1", html(page_html(Some(W47), &n[..1], &[]))),
                ]),
                MON47_0600,
            )
            .await;
            assert_eq!(counter(&first, "emptyAccepted"), 1);
            assert_eq!(
                doc(&env, "timetables/Room_R1_Actual").await["weekStart"],
                Value::Null
            );
            let lessons = html(page_html(Some(W47), &[n[0].clone(), n[2].clone()], &[]));
            run_on(&env, week47_pages(vec![("Actual/Room/R1", lessons)]), TUE47).await;
            let stored = doc(&env, "timetables/Room_R1_Actual").await;
            assert_eq!(
                (&stored["weekStart"], &stored["lessonCount"]),
                (&json!(W47), &json!(2))
            );
            assert!(
                change_paths(&env).is_empty(),
                "compared with the Next of week 47, the Tuesday lesson would be reported as added"
            );
        }
    }

    // ------------------------------------- an empty page is never compared with the Next

    const TUE46: &str = "2026-11-10T09:00:00Z";

    /// Days off of a whole week as the prefetch stores them.
    fn whole_week_off(week: &str) -> Value {
        Value::Array(
            (0..5)
                .map(|day| json!({ "day": day, "date": add_days(week, day), "name": "" }))
                .collect(),
        )
    }

    /// The change documents of one timetable.
    fn change_paths_of(env: &Env, doc_key: &str) -> Vec<String> {
        let prefix = format!("changes/{doc_key}_");
        change_paths(env)
            .into_iter()
            .filter(|path| path.starts_with(&prefix))
            .collect()
    }

    #[tokio::test]
    async fn empty_week_17_an_accepted_empty_week_then_an_empty_page_of_the_next_week_reports_nothing()
     {
        let n = n47();
        let mut docs = initial_docs(true);
        put(
            &mut docs,
            "timetables/Room_R1_Actual",
            room(&a45()[..1], "Actual", W45),
        );
        put(&mut docs, "timetables/Room_R1_Next", room(&[], "Next", W46));
        let env = week47_env(Vec::new(), docs).await;
        // Tuesday of week 46: the Actual is really empty, the Next of week 47 has two lessons
        let mut pages = default_pages();
        pages.insert("Actual/Room/R1".into(), empty_page(W46, &[]));
        pages.insert(
            "Next/Room/R1".into(),
            html(page_html(Some(W47), &[n[0].clone(), n[2].clone()], &[])),
        );
        assert_eq!(
            counter(&run_on(&env, pages, TUE46).await, "emptyAccepted"),
            1
        );
        // Monday 0:10: the Actual page of week 47 comes back empty, the Next of week 48 is not
        // published yet
        let pages_with = |actual: Body| {
            week47_pages(vec![
                ("Actual/Room/R1", actual),
                ("Next/Room/R1", empty_page(W48, &[])),
            ])
        };
        run_on(&env, pages_with(empty_page(W47, &[])), MON47_0010).await;
        assert!(
            change_paths_of(&env, "Room_R1_Actual").is_empty(),
            "compared with the Next of week 47, both lessons would be reported as cancelled"
        );
        let stored = doc(&env, "timetables/Room_R1_Actual").await;
        assert_eq!(
            (&stored["weekStart"], &stored["lessonCount"]),
            (&json!(W47), &json!(0))
        );
        // 3:00: only the Monday lesson
        run_on(
            &env,
            pages_with(html(page_html(Some(W47), &n[..1], &[]))),
            MON47_0300,
        )
        .await;
        assert!(
            change_paths_of(&env, "Room_R1_Actual").is_empty(),
            "the stored snapshot of week 47 has no lessons and the Next is no baseline: the Tuesday lesson is not reported"
        );
        let stored = doc(&env, "timetables/Room_R1_Actual").await;
        assert_eq!(
            (&stored["weekStart"], &stored["lessonCount"]),
            (&json!(W47), &json!(1))
        );
    }

    /// A whole school week off (week 46) stored for room A101, its Next of week 47 with two
    /// lessons.
    fn after_holidays_docs() -> Vec<(String, Value)> {
        let n = n47();
        let mut docs = initial_docs(true);
        let mut actual = room(&[], "Actual", W46);
        actual["daysOff"] = whole_week_off(W46);
        put(&mut docs, "timetables/Room_R1_Actual", actual);
        put(
            &mut docs,
            "timetables/Room_R1_Next",
            room(&[n[0].clone(), n[2].clone()], "Next", W47),
        );
        docs
    }

    #[tokio::test]
    async fn empty_week_18_after_a_week_off_an_empty_page_is_not_compared_with_the_next() {
        let env = week47_env(Vec::new(), after_holidays_docs()).await;
        let pages = week47_pages(vec![
            ("Actual/Room/R1", empty_page(W47, &[])),
            ("Next/Room/R1", empty_page(W48, &[])),
        ]);
        run_on(&env, pages, MON47_0010).await;
        assert!(
            change_paths(&env).is_empty(),
            "compared with the Next of week 47, both lessons would be reported as cancelled"
        );
        let stored = doc(&env, "timetables/Room_R1_Actual").await;
        assert_eq!(
            (&stored["weekStart"], &stored["lessonCount"]),
            (&json!(W47), &json!(0))
        );
    }

    #[tokio::test]
    async fn empty_week_19_after_a_week_off_a_page_with_lessons_is_compared_with_the_next_as_before()
     {
        let n = n47();
        let env = week47_env(Vec::new(), after_holidays_docs()).await;
        let mut substituted = n[2].clone();
        substituted.teacher = "Mgr. Karel Smyšlený".into();
        substituted.changeinfo = "Změna (syntetická)".into();
        let pages = week47_pages(vec![
            (
                "Actual/Room/R1",
                html(page_html(Some(W47), &[n[0].clone(), substituted], &[])),
            ),
            ("Next/Room/R1", empty_page(W48, &[])),
        ]);
        let logs = Logs::default();
        {
            let _guard = logs.capture();
            run_on(&env, pages, MON47_0010).await;
        }
        assert_eq!(
            reported(&env, &change_paths(&env)).await,
            vec![vec!["substitution:1-1".to_string()]]
        );
        assert_eq!(
            logs.lines("🔔 1 changes detected for A101 (vs. last run's Next of the same week)")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn empty_week_20_a_class_after_a_week_off_with_an_empty_page_reports_nothing_in_that_run()
    {
        let n = n47();
        let mut docs = initial_docs(true);
        let mut actual = stored_doc("Class", "C1", "Actual", &[], Some(W46), true, None);
        actual["daysOff"] = whole_week_off(W46);
        put(&mut docs, "timetables/Class_C1_Actual", actual);
        put(
            &mut docs,
            "timetables/Class_C1_Next",
            stored_doc("Class", "C1", "Next", &n, Some(W47), true, None),
        );
        let env = week47_env(Vec::new(), docs).await;
        // the Next of week 48 has lessons (with no lesson in any class page the run stops
        // before the timetables)
        let pages = week47_pages(vec![
            ("Actual/Class/C1", empty_page(W47, &[])),
            ("Next/Class/C1", html(page_html(Some(W48), &n, &[]))),
        ]);
        run_on(&env, pages, MON47_0010).await;
        assert!(
            change_paths(&env).is_empty(),
            "compared with the Next of week 47, every lesson would be reported as cancelled"
        );
        // stored as before: the lessons of the permanent schedule as cancelled ones
        let stored = doc(&env, "timetables/Class_C1_Actual").await;
        assert_eq!(stored["weekStart"], json!(W47));
        let kinds: Vec<String> = stored["data"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|l| {
                format!(
                    "{}:{}-{}",
                    l["type"].as_str().unwrap_or(""),
                    l["day"],
                    l["hour"]
                )
            })
            .collect();
        assert_eq!(kinds, ["removed:0-1", "removed:0-2", "removed:1-1"]);
    }

    #[tokio::test]
    async fn empty_week_21_the_actual_of_a_class_is_never_accepted_also_without_a_permanent_schedule()
     {
        let logs = Logs::default();
        let _guard = logs.capture();
        let mut docs = initial_docs(true);
        docs.retain(|(path, _)| path != "timetables/Class_C1_Permanent");
        put(
            &mut docs,
            "timetables/Class_C1_Actual",
            stored_doc("Class", "C1", "Actual", &a46(), Some(W46), true, None),
        );
        let env = week47_env(
            vec![
                ("Permanent/Class/C1", html(page_html(None, &[], &[]))),
                ("Actual/Class/C1", empty_page(W47, &[])),
            ],
            docs,
        )
        .await;
        let before = doc(&env, "timetables/Class_C1_Actual").await;
        let result = run_at(&env, TUE47).await;
        assert_eq!(result.stats.empty_guarded, 1);
        assert_eq!(counter(&result, "emptyAccepted"), 0);
        assert_eq!(doc(&env, "timetables/Class_C1_Actual").await, before);
        assert!(change_paths(&env).is_empty());
        let lines = logs.warnings("Class/1.A/Actual");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].ends_with("no changes reported"), "{lines:?}");
    }

    #[tokio::test]
    async fn empty_week_22_a_page_gone_back_a_week_is_not_compared_with_the_next_of_that_week() {
        let n = n47();
        let mut docs = after_holidays_docs();
        put(
            &mut docs,
            "timetables/Room_R1_Actual",
            room(&[], "Actual", W48),
        );
        let env = week47_env(Vec::new(), docs).await;
        let mut substituted = n[2].clone();
        substituted.teacher = "Mgr. Karel Smyšlený".into();
        substituted.changeinfo = "Změna (syntetická)".into();
        let pages = week47_pages(vec![
            (
                "Actual/Room/R1",
                html(page_html(Some(W47), &[n[0].clone(), substituted], &[])),
            ),
            ("Next/Room/R1", empty_page(W48, &[])),
        ]);
        run_on(&env, pages, MON47_0010).await;
        assert!(
            change_paths(&env).is_empty(),
            "the stored empty snapshot is of a later week: the Next of week 47 is no baseline"
        );
        let stored = doc(&env, "timetables/Room_R1_Actual").await;
        assert_eq!(
            (&stored["weekStart"], &stored["lessonCount"]),
            (&json!(W47), &json!(2))
        );
    }

    #[tokio::test]
    async fn empty_week_23_a_page_gone_back_a_week_with_days_off_does_not_replace_the_later_week()
     {
        let n = n47();
        let mut docs = initial_docs(true);
        // Monday only
        put(
            &mut docs,
            "timetables/Room_R1_Actual",
            room(&n[..1], "Actual", W47),
        );
        put(
            &mut docs,
            "timetables/Room_R1_Next",
            room(&[n[0].clone(), n[2].clone()], "Next", W47),
        );
        let env = week47_env(Vec::new(), docs).await;
        let before = doc(&env, "timetables/Room_R1_Actual").await;
        // Tuesday of week 46: the page shows week 46 again, without lessons, Monday off
        let mut pages = default_pages();
        pages.insert("Actual/Room/R1".into(), empty_page(W46, &[0]));
        pages.insert(
            "Next/Room/R1".into(),
            html(page_html(Some(W47), &[n[0].clone(), n[2].clone()], &[])),
        );
        let first = run_on(&env, pages, TUE46).await;
        assert_eq!(counter(&first, "emptyAccepted"), 0);
        assert_eq!(doc(&env, "timetables/Room_R1_Actual").await, before);
        // Monday of week 47, 8:00: the page of the stored week, unchanged
        let pages = week47_pages(vec![
            ("Actual/Room/R1", html(page_html(Some(W47), &n[..1], &[]))),
            ("Next/Room/R1", empty_page(W48, &[])),
        ]);
        run_on(&env, pages, "2026-11-16T07:00:00Z").await;
        assert!(
            change_paths_of(&env, "Room_R1_Actual").is_empty(),
            "stored empty for week 46, the page of week 47 would have been compared with the Next: the Tuesday lesson cancelled"
        );
    }
}

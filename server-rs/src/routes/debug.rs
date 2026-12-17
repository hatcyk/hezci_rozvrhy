//! Port of routes/debug.js: diagnostic endpoints of the notifications (`/api/debug/*`).
//!
//! They list every user with the FCM tokens, and send any text to every device, without a
//! login. They are open only when [`debug_allowed`] holds (the Node `isDebugAllowed`): `DEBUG=true`,
//! not production (Vercel included), and a request from this machine (socket address, Host,
//! no forwarding header, Origin and Sec-Fetch-Site of this machine, and a JSON body for every
//! request that changes something). Otherwise the answer is the Express 404 page of the path,
//! exactly as for a path that does not exist.
//!
//! The gate runs inside each handler ([`admit`]) because `router()` has no state value for a
//! `from_fn_with_state` layer. As in Node, the JSON body (`express.json`, 50kb) is read before
//! the gate. The mounted paths are relative to `/api/debug`; each route also answers with a
//! trailing slash, like Express' non-strict routing.
//!
//! Routes:
//! - `GET    /status`: `{ debugMode: true, message }`
//! - `POST   /test-notification-all`: a test push to every token of every user
//! - `POST   /simulate-change`: a fake change document, then `processPendingChanges`
//! - `GET    /users`: every user with the tokens (the full values, as Node returns them)
//! - `GET    /pending-changes`: the change documents with `sent == false`
//! - `DELETE /clear-changes`: deletes every change document
//! - `GET    /lesson-reminder-status?time=`: the reminder windows at a (mock) time
//! - `POST   /test-lesson-reminder`: JSON body `{ time?, dryRun? }`, runs the reminders at a mock time
//! - `DELETE /clear-lesson-notifications?date=`: deletes the reminder records of one date
//!
//! Times come from `AppState::clock`; sending goes through `AppState::messaging`.
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::to_bytes;
use axum::extract::{OriginalUri, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header, request::Parts};
use axum::response::Response;
use axum::routing::{delete, get, post};
use chrono::{
    DateTime, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, Offset, SecondsFormat, TimeDelta, TimeZone, Utc,
};
use chrono_tz::Europe::Prague;
use regex::Regex;
use serde_json::{Map, Value, json};
use tracing::{error, info};

use crate::auth_middleware::{error_response, is_production_env};
use crate::bakalari_parser::js_number_to_string;
use crate::error::{AppError, AppResult};
use crate::fcm::{Notification, SendResult, process_pending_changes, send_notification_to_tokens};
use crate::js_compat::{is_js_whitespace, js_length, js_trim};
use crate::lesson_reminder::{LESSON_TIMES, send_lesson_reminders_with_options};
use crate::notification_tracker::clear_notifications_for_date;
use crate::ports::{FixedClock, SendOutcome};
use crate::rate_limit::socket_ip;
use crate::routes::csp_report::{error_page, not_found};
use crate::schedule_calculator::{LessonTime, get_schedule_status};
use crate::state::AppState;
use crate::store::{Op, Query, Write};
use crate::timezone_manager::get_prague_time_info;

/// `express.json({ limit: '50kb' })` of routes/index.js (body-parser's "50kb" is 50 × 1024 bytes).
const JSON_BODY_LIMIT: usize = 50 * 1024;

/// Socket addresses `req.socket.remoteAddress` can have for this machine.
const LOOPBACK_ADDRESSES: [&str; 3] = ["127.0.0.1", "::1", "::ffff:127.0.0.1"];

/// Added by proxies and tunnels (ngrok, cloudflared, VS Code port forwarding).
const FORWARDING_HEADERS: [&str; 6] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-real-ip",
    "via",
    "cf-connecting-ip",
];

/// Host header of a request typed on this machine, with or without the port.
static LOCAL_HOST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:localhost|127\.0\.0\.1|\[::1\])(?::[0-9]{1,5})?$").expect("static regex"));

/// Origin of a page served by this machine (the app's own debug panel).
static LOCAL_ORIGIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https?://(?:localhost|127\.0\.0\.1|\[::1\])(?::[0-9]{1,5})?$").expect("static regex")
});

/// ECMAScript `Date` time string (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, optional `THH:mm[:ss[.sss]]`
/// and `Z` or `±HH:mm`), with a space accepted for the `T` as V8 does.
static ES_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([+-][0-9]{6}|[0-9]{4})(?:-([0-9]{2})(?:-([0-9]{2}))?)?(?:[T ]([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:\.([0-9]+))?)?(Z|[+-][0-9]{2}:[0-9]{2})?)?$",
    )
    .expect("static regex")
});

const INVALID_TIME_VALUE: &str = "Invalid time value";
const INVALID_TIME_FORMAT: &str = "Invalid time format. Use YYYY-MM-DDTHH:mm:ss or HH:mm";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/status", get(status))
        .route("/status/", get(status))
        .route("/test-notification-all", post(test_notification_all))
        .route("/test-notification-all/", post(test_notification_all))
        .route("/simulate-change", post(simulate_change))
        .route("/simulate-change/", post(simulate_change))
        .route("/users", get(users))
        .route("/users/", get(users))
        .route("/pending-changes", get(pending_changes))
        .route("/pending-changes/", get(pending_changes))
        .route("/clear-changes", delete(clear_changes))
        .route("/clear-changes/", delete(clear_changes))
        .route("/lesson-reminder-status", get(lesson_reminder_status))
        .route("/lesson-reminder-status/", get(lesson_reminder_status))
        .route("/test-lesson-reminder", post(test_lesson_reminder))
        .route("/test-lesson-reminder/", post(test_lesson_reminder))
        .route("/clear-lesson-notifications", delete(clear_lesson_notifications))
        .route("/clear-lesson-notifications/", delete(clear_lesson_notifications))
        // Any other path or method ends in the Express 404 page, as in Node.
        .method_not_allowed_fallback(unknown)
        .fallback(unknown)
}

// ───────────────────────────────────────────────────────────────────────────
// Gate and body

/// `isDebugAllowed(req)` of routes/debug.js. Every header check reads the raw request; the socket
/// address decides, never a forwarding header. A repeated Origin or Sec-Fetch-Site is refused
/// (Node joins the values, which then match nothing).
fn debug_allowed(state: &AppState, parts: &Parts) -> bool {
    if state.config.var("DEBUG") != Some("true") || is_production_env(&state.config) {
        return false;
    }
    let loopback = socket_ip(&parts.extensions).is_some_and(|ip| LOOPBACK_ADDRESSES.contains(&ip.as_str()));
    if !loopback {
        return false;
    }
    let headers = &parts.headers;
    // Node keeps the first of duplicate Host headers.
    let host_ok = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| LOCAL_HOST_RE.is_match(h));
    if !host_ok {
        return false;
    }
    if FORWARDING_HEADERS.iter().any(|name| headers.contains_key(*name)) {
        return false;
    }
    if !optional_header(headers, header::ORIGIN, |origin| LOCAL_ORIGIN_RE.is_match(origin)) {
        return false;
    }
    let fetch_site = header::HeaderName::from_static("sec-fetch-site");
    if !optional_header(headers, fetch_site, |site| site == "same-origin" || site == "none") {
        return false;
    }
    matches!(parts.method, Method::GET | Method::HEAD) || json_content_type(headers)
}

/// `headers[name] === undefined || check(headers[name])`: an absent header passes, a repeated
/// one does not (Node joins its values into a string that matches nothing).
fn optional_header(headers: &HeaderMap, name: header::HeaderName, check: impl Fn(&str) -> bool) -> bool {
    let mut values = headers.get_all(&name).iter();
    match (values.next(), values.next()) {
        (None, _) => true,
        (Some(only), None) => only.to_str().is_ok_and(check),
        _ => false,
    }
}

/// `/^application\/json\s*(?:;|$)/i.test(headers['content-type'] || '')`. Node reads the header
/// as latin1 text, and `\s` is the JavaScript whitespace set.
fn json_content_type(headers: &HeaderMap) -> bool {
    const MEDIA: &str = "application/json";
    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return false;
    };
    let text: String = value.as_bytes().iter().map(|&b| char::from(b)).collect();
    let Some(rest) = text
        .get(..MEDIA.len())
        .filter(|head| head.eq_ignore_ascii_case(MEDIA))
        .map(|_| &text[MEDIA.len()..])
    else {
        return false;
    };
    let rest = rest.trim_start_matches(is_js_whitespace);
    rest.is_empty() || rest.starts_with(';')
}

/// What a handler gets once the request passed the body reader and the gate.
struct Admitted {
    parts: Parts,
    /// `req.body || {}`: the parsed JSON body (`{}` when there is none).
    body: Value,
}

/// The order of routes/index.js and routes/debug.js: the JSON body is read first (413 when
/// bigger than 50kb, 400 when malformed), then the gate answers the 404 of the path.
async fn admit(state: &AppState, request: Request) -> Result<Admitted, Response> {
    let (parts, body) = request.into_parts();
    let body = if is_json(&parts.headers) {
        let bytes = to_bytes(body, JSON_BODY_LIMIT)
            .await
            .map_err(|_| error_page(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large"))?;
        json_body(&bytes)?
    } else {
        json!({})
    };
    if !debug_allowed(state, &parts) {
        return Err(not_found(parts.method.clone(), OriginalUri(original_uri(&parts))).await);
    }
    Ok(Admitted { parts, body })
}

/// The URI as the client sent it: `parts.uri` loses the `/api/debug` prefix in a nested router.
fn original_uri(parts: &Parts) -> Uri {
    parts
        .extensions
        .get::<OriginalUri>()
        .map_or_else(|| parts.uri.clone(), |original| original.0.clone())
}

/// A request that matched no route (or no method): the Express 404, after the same gate.
async fn unknown(State(state): State<AppState>, request: Request) -> Response {
    match admit(&state, request).await {
        Ok(admitted) => {
            not_found(
                admitted.parts.method.clone(),
                OriginalUri(original_uri(&admitted.parts)),
            )
            .await
        }
        Err(response) => response,
    }
}

/// Whether `express.json()` (type-is `application/json`) parses this request's body.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// The JSON body as express.json reads it: empty is `{}`; a body that is not an object or an
/// array is 400 (Express' error page), as is malformed JSON.
fn json_body(bytes: &[u8]) -> Result<Value, Response> {
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    let decoded = String::from_utf8_lossy(bytes);
    let text: &str = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
    let first = text.trim_start_matches([' ', '\t', '\n', '\r']).chars().next();
    if !matches!(first, Some('{' | '[')) {
        return Err(error_page(StatusCode::BAD_REQUEST, "Bad Request"));
    }
    serde_json::from_str::<Value>(text).map_err(|_| error_page(StatusCode::BAD_REQUEST, "Bad Request"))
}

/// `req.query[name]` for a plain `name=` key. Absent gives `None`; a repeated key is an array in
/// Express, whose text is the comma join. Bracket syntax (`name[]=`) is not parsed.
fn query_param(uri: &Uri, name: &str) -> Option<String> {
    let mut values: Vec<String> = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .collect();
    match values.len() {
        0 => None,
        1 => values.pop(),
        _ => Some(values.join(",")),
    }
}

/// JavaScript truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|x| x != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `value || fallback` for a JSON value.
fn or_else(value: &Value, fallback: Value) -> Value {
    if truthy(value) { value.clone() } else { fallback }
}

/// The text of a JS template literal `${value}` (`String(value)`).
fn js_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.as_f64().map_or_else(|| number.to_string(), js_number_to_string),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_to_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `toISOString()` of an instant.
fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The error answer of a failed handler (`res.status(500).json({ error: error.message })`).
fn server_error(e: &impl std::fmt::Display) -> Response {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))
}

// ───────────────────────────────────────────────────────────────────────────
// Handlers

async fn status(State(state): State<AppState>, request: Request) -> Response {
    match admit(&state, request).await {
        Ok(_) => error_response(
            StatusCode::OK,
            json!({ "debugMode": true, "message": "Debug mode is enabled" }),
        ),
        Err(response) => response,
    }
}

async fn test_notification_all(State(state): State<AppState>, request: Request) -> Response {
    if let Err(response) = admit(&state, request).await {
        return response;
    }
    match broadcast_test(&state).await {
        Ok(response) => response,
        Err(e) => {
            error!("Test notification all error: {e}");
            server_error(&e)
        }
    }
}

/// One test push to every token of every user (`sendNotificationToTokens` of all tokens).
async fn broadcast_test(state: &AppState) -> AppResult<Response> {
    let users = state.store.list("users", Query::new()).await?;
    let mut tokens: Vec<String> = Vec::new();
    for user in &users {
        if let Some(Value::Array(items)) = user.data.get("tokens") {
            tokens.extend(items.iter().filter_map(|token| token.as_str().map(str::to_string)));
        }
    }
    if tokens.is_empty() {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "No users with FCM tokens found" }),
        ));
    }

    let notification = Notification {
        title: "🧪 Testovací notifikace (všichni)".to_string(),
        body: "Debug broadcast notifikace pro všechny uživatele!".to_string(),
        data: BTreeMap::from([
            ("type".to_string(), "test_broadcast".to_string()),
            ("timestamp".to_string(), iso(state.clock.now())),
        ]),
        icon: "/icon-g-192.png".to_string(),
    };
    let result = send_notification_to_tokens(state.messaging.as_ref(), &tokens, &notification, None).await;
    Ok(error_response(
        StatusCode::OK,
        json!({
            "success": true,
            "message": format!("Test notification sent to {}/{} devices", result.success_count, tokens.len()),
            "result": send_result_json(&result),
        }),
    ))
}

/// `{ successCount, failureCount, responses }` of the multicast result. The responses carry
/// no token: a success has the FCM message name, a failure the error code and text.
fn send_result_json(result: &SendResult) -> Value {
    json!({
        "successCount": result.success_count,
        "failureCount": result.failure_count,
        "responses": result.responses.iter().map(outcome_json).collect::<Vec<_>>(),
    })
}

fn outcome_json(outcome: &SendOutcome) -> Value {
    match outcome {
        SendOutcome::Sent(message_id) => json!({ "success": true, "messageId": message_id }),
        SendOutcome::InvalidToken(code) => json!({ "success": false, "error": { "code": code, "message": code } }),
        SendOutcome::Failed { code, message } => {
            json!({ "success": false, "error": { "code": code, "message": message } })
        }
    }
}

async fn simulate_change(State(state): State<AppState>, request: Request) -> Response {
    let admitted = match admit(&state, request).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    match simulate(&state, &admitted.body).await {
        Ok(response) => response,
        Err(e) => {
            error!("Simulate change error: {e}");
            server_error(&e)
        }
    }
}

/// Creates a fake change document for the named timetable and sends its notifications.
async fn simulate(state: &AppState, body: &Value) -> AppResult<Response> {
    let field = |name: &str| body.get(name).cloned().unwrap_or(Value::Null);
    let timetable_type = field("timetableType");
    let timetable_id = field("timetableId");
    let timetable_name = field("timetableName");
    let schedule_type = field("scheduleType");
    let now = iso(state.clock.now());

    let changes = if field("changeType") == json!("room_change") {
        vec![json!({
            "type": "room_change",
            "day": 4,
            "dayName": "pá",
            "hour": 3,
            "lesson": { "subject": "Matematika", "teacher": "Novák", "room": "11", "day": 4, "hour": 3 },
            "change": { "field": "room", "oldValue": "08", "newValue": "11", "type": "room_change" },
            "description": "🧪 SIMULACE: Změna místnosti: Matematika - 08 → 11",
            "timestamp": now,
        })]
    } else {
        vec![
            json!({
                "type": "lesson_removed",
                "day": 1,
                "dayName": "út",
                "hour": 3,
                "lesson": { "subject": "Tělesná výchova", "teacher": "Svobodová", "room": "TV", "day": 1, "hour": 3 },
                "description": "🧪 SIMULACE: Odpadla hodina: Tělesná výchova",
                "timestamp": now,
            }),
            json!({
                "type": "substitution",
                "day": 2,
                "dayName": "st",
                "hour": 2,
                "lesson": { "subject": "Fyzika", "teacher": "Procházková", "room": "305", "day": 2, "hour": 2 },
                "change": { "field": "teacher", "oldValue": "Novotný", "newValue": "Procházková", "type": "substitution" },
                "description": "🧪 SIMULACE: Suplování: Fyzika - Novotný → Procházková",
                "timestamp": now,
            }),
            json!({
                "type": "room_change",
                "day": 4,
                "dayName": "pá",
                "hour": 5,
                "lesson": { "subject": "Angličtina", "teacher": "Smith", "room": "202", "day": 4, "hour": 5 },
                "change": { "field": "room", "oldValue": "201", "newValue": "202", "type": "room_change" },
                "description": "🧪 SIMULACE: Změna místnosti: Angličtina - 201 → 202",
                "timestamp": now,
            }),
        ]
    };

    let simulation_name = if truthy(&timetable_name) {
        format!("🧪 SIMULACE - {}", js_to_string(&timetable_name))
    } else {
        "🧪 SIMULACE - Testovací třída".to_string()
    };
    let fake_change = json!({
        "timetable": {
            "type": or_else(&timetable_type, json!("Class")),
            "id": or_else(&timetable_id, json!("TEST")),
            "name": simulation_name,
            "scheduleType": or_else(&schedule_type, json!("Actual")),
        },
        "changes": changes,
        "timestamp": now,
        "sent": false,
    });

    let change_id = state.store.add("changes", fake_change.clone()).await?;
    info!("✅ Fake change created: {change_id}");

    info!("🔔 Processing fake change and sending notifications...");
    let result = process_pending_changes(state.store.as_ref(), state.messaging.as_ref(), state.clock.as_ref()).await?;

    Ok(error_response(
        StatusCode::OK,
        json!({
            "success": true,
            "message": "Simulated notification sent",
            "changeId": change_id,
            "change": fake_change,
            "notificationResult": {
                "processedCount": result.processed_count,
                "sentCount": result.sent_count,
            },
        }),
    ))
}

async fn users(State(state): State<AppState>, request: Request) -> Response {
    if let Err(response) = admit(&state, request).await {
        return response;
    }
    match list_users(&state).await {
        Ok(response) => response,
        Err(e) => {
            error!("Get users error: {e}");
            server_error(&e)
        }
    }
}

async fn list_users(state: &AppState) -> AppResult<Response> {
    let docs = state.store.list("users", Query::new()).await?;
    let users: Vec<Value> = docs.iter().map(|doc| user_entry(&doc.id, &doc.data)).collect();
    Ok(error_response(
        StatusCode::OK,
        json!({ "count": users.len(), "users": users }),
    ))
}

/// One user of `GET /users`. `tokenCount` is left out when the stored tokens have no length
/// (Node gives `undefined` there), the timestamps when the document lacks them.
fn user_entry(id: &str, data: &Value) -> Value {
    let tokens = or_else(data.get("tokens").unwrap_or(&Value::Null), json!([]));
    let watched = or_else(
        data.get("preferences")
            .and_then(|prefs| prefs.get("watchedTimetables"))
            .unwrap_or(&Value::Null),
        json!([]),
    );
    let mut entry = json!({ "userId": id, "tokens": tokens, "watchedTimetables": watched });
    let token_count = match &tokens {
        Value::Array(items) => Some(items.len()),
        Value::String(text) => Some(js_length(text)),
        _ => None,
    };
    if let Some(count) = token_count {
        entry["tokenCount"] = json!(count);
    }
    for key in ["createdAt", "lastUpdated"] {
        if let Some(value) = data.get(key) {
            entry[key] = value.clone();
        }
    }
    entry
}

async fn pending_changes(State(state): State<AppState>, request: Request) -> Response {
    if let Err(response) = admit(&state, request).await {
        return response;
    }
    match list_pending_changes(&state).await {
        Ok(response) => response,
        Err(e) => {
            error!("Get pending changes error: {e}");
            server_error(&e)
        }
    }
}

/// The change documents with `sent == false`, each as `{ id, ...data }` (a stored `id` field wins).
async fn list_pending_changes(state: &AppState) -> AppResult<Response> {
    let docs = state
        .store
        .list("changes", Query::new().filter("sent", Op::Eq, json!(false)))
        .await?;
    let changes: Vec<Value> = docs
        .iter()
        .map(|doc| {
            let mut entry = Map::new();
            entry.insert("id".to_string(), json!(doc.id));
            if let Value::Object(fields) = &doc.data {
                for (key, value) in fields {
                    entry.insert(key.clone(), value.clone());
                }
            }
            Value::Object(entry)
        })
        .collect();
    Ok(error_response(
        StatusCode::OK,
        json!({ "count": changes.len(), "changes": changes }),
    ))
}

async fn clear_changes(State(state): State<AppState>, request: Request) -> Response {
    if let Err(response) = admit(&state, request).await {
        return response;
    }
    match delete_all_changes(&state).await {
        Ok(response) => response,
        Err(e) => {
            error!("Clear changes error: {e}");
            server_error(&e)
        }
    }
}

async fn delete_all_changes(state: &AppState) -> AppResult<Response> {
    let docs = state.store.list("changes", Query::new()).await?;
    let writes: Vec<Write> = docs
        .iter()
        .map(|doc| Write::Delete { path: doc.path.clone() })
        .collect();
    if !writes.is_empty() {
        state.store.batch(writes).await?;
    }
    Ok(error_response(
        StatusCode::OK,
        json!({ "success": true, "message": format!("Deleted {} change document(s)", docs.len()) }),
    ))
}

async fn lesson_reminder_status(State(state): State<AppState>, request: Request) -> Response {
    let admitted = match admit(&state, request).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    // `time ? new Date(time) : null`; an unparsable time makes the Prague conversion throw.
    let mock_time = match query_param(&admitted.parts.uri, "time").filter(|text| !text.is_empty()) {
        None => None,
        Some(text) => match parse_js_date(&text) {
            Some(at) => Some(at),
            None => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": INVALID_TIME_VALUE }),
                );
            }
        },
    };
    let instant = mock_time.unwrap_or_else(|| state.clock.now());
    let time_info = get_prague_time_info(instant);
    let schedule = get_schedule_status(
        &state.config,
        i64::from(time_info.time_in_minutes),
        &schedule_lesson_times(),
        None,
    );
    error_response(
        StatusCode::OK,
        json!({
            "success": true,
            "mockTime": mock_time.map(iso),
            "pragueTime": time_info,
            "schedule": schedule,
        }),
    )
}

/// `lessonTimes` of routes/lesson-reminder.js as the schedule calculator takes them.
fn schedule_lesson_times() -> Vec<LessonTime> {
    LESSON_TIMES
        .iter()
        .map(|t| LessonTime {
            hour: i64::from(t.hour),
            start: [i64::from(t.start[0]), i64::from(t.start[1])],
            label: t.label.to_string(),
        })
        .collect()
}

/// The mock time of `POST /test-lesson-reminder`.
enum MockTime {
    /// No `time` in the body: the real clock.
    Absent,
    At(DateTime<Utc>),
    /// A `time` that JavaScript's Date cannot read.
    Invalid,
}

async fn test_lesson_reminder(State(state): State<AppState>, request: Request) -> Response {
    let admitted = match admit(&state, request).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    match run_test_lesson_reminder(&state, &admitted.body).await {
        Ok(response) => response,
        Err(e) => {
            error!("Test lesson reminder error: {e}");
            server_error(&e)
        }
    }
}

/// Runs the reminders at the mock time (the real clock without one). `dryRun` is true, `"true"`
/// or `"1"`; with it nothing is claimed or sent.
async fn run_test_lesson_reminder(state: &AppState, body: &Value) -> AppResult<Response> {
    let time = body.get("time").cloned().unwrap_or(Value::Null);
    let mock = if !truthy(&time) {
        MockTime::Absent
    } else {
        match &time {
            Value::String(text) if text.contains('T') => instant_or_invalid(parse_js_date(text)),
            Value::String(text) if text.contains(':') => instant_or_invalid(clock_time_today(state.clock.now(), text)),
            _ => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": INVALID_TIME_FORMAT }),
                ));
            }
        }
    };
    let mock_at = match mock {
        MockTime::Absent => None,
        MockTime::At(at) => Some(at),
        // `mockTime.toISOString()` throws on an Invalid Date, after the reminders were refused.
        MockTime::Invalid => {
            return Ok(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": INVALID_TIME_VALUE }),
            ));
        }
    };

    let dry_run = body.get("dryRun").cloned().unwrap_or(Value::Null);
    let dry_run = matches!(dry_run, Value::Bool(true)) || dry_run == "true" || dry_run == "1";
    let run_state = match mock_at {
        Some(at) => {
            let mut at_state = state.clone();
            at_state.clock = Arc::new(FixedClock::new(at));
            at_state
        }
        None => state.clone(),
    };
    let result = send_reminders_on_own_thread(run_state, dry_run).await?;
    Ok(error_response(
        StatusCode::OK,
        json!({ "success": true, "mockTime": mock_at.map(iso), "result": result }),
    ))
}

/// `send_lesson_reminders_with_options` on a thread of its own, with a current-thread runtime.
/// The handler cannot await it directly: its future is not provably `Send` (rustc cannot
/// check the closure of `lesson_reminder::map_with_concurrency` for every lifetime), and axum
/// needs `Send`. The future is created and polled on that thread only, so no `Send` is needed.
async fn send_reminders_on_own_thread(state: AppState, dry_run: bool) -> AppResult<Value> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("debug-lesson-reminders".to_string())
        .spawn(move || {
            let outcome = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(send_lesson_reminders_with_options(&state, dry_run)),
                Err(e) => Err(AppError::Other(anyhow::Error::from(e))),
            };
            // The receiver is gone only when the request was dropped meanwhile.
            let _ = tx.send(outcome);
        })
        .map_err(|e| AppError::Other(anyhow::Error::from(e)))?;
    rx.await
        .unwrap_or_else(|_| Err(AppError::Other(anyhow::anyhow!("lesson reminder thread stopped"))))
}

fn instant_or_invalid(at: Option<DateTime<Utc>>) -> MockTime {
    at.map_or(MockTime::Invalid, MockTime::At)
}

async fn clear_lesson_notifications(State(state): State<AppState>, request: Request) -> Response {
    let admitted = match admit(&state, request).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let date = query_param(&admitted.parts.uri, "date").unwrap_or_default();
    if date.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Date parameter required (format: YYYY-MM-DD)" }),
        );
    }
    let deleted = clear_notifications_for_date(state.store.as_ref(), &date).await;
    error_response(
        StatusCode::OK,
        json!({
            "success": true,
            "message": format!("Cleared {deleted} notification records for date {date}"),
            "deleted": deleted,
        }),
    )
}

// ───────────────────────────────────────────────────────────────────────────
// JavaScript Date and Number behaviour

/// `new Date(text)` for the ECMAScript formats (and the space variant V8 accepts): a date
/// without time is UTC, a date-time without offset is Prague local time, `Z` or `±HH:mm` is exact.
/// Other text (the legacy formats such as `Nov 4 2026`) gives `None`, the Invalid Date.
fn parse_js_date(text: &str) -> Option<DateTime<Utc>> {
    let caps = ES_DATE_RE.captures(text)?;
    let part = |index: usize| caps.get(index).map(|m| m.as_str());
    let number = |index: usize, default: i64| -> Option<i64> {
        match part(index) {
            Some(digits) => digits.parse().ok(),
            None => Some(default),
        }
    };
    let year = i32::try_from(number(1, 0)?).ok()?;
    let month = u32::try_from(number(2, 1)?).ok()?;
    let day = u32::try_from(number(3, 1)?).ok()?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    if part(4).is_none() {
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc());
    }

    let mut hour = number(4, 0)?;
    let minute = number(5, 0)?;
    let second = number(6, 0)?;
    let millis = match part(7) {
        Some(fraction) => {
            let mut digits: String = fraction.chars().take(3).collect();
            while digits.len() < 3 {
                digits.push('0');
            }
            digits.parse::<i64>().ok()?
        }
        None => 0,
    };
    // `24:00` is the end of the day only.
    let date = if hour == 24 && minute == 0 && second == 0 && millis == 0 {
        hour = 0;
        date.succ_opt()?
    } else {
        date
    };
    let time = NaiveTime::from_hms_milli_opt(
        u32::try_from(hour).ok()?,
        u32::try_from(minute).ok()?,
        u32::try_from(second).ok()?,
        u32::try_from(millis).ok()?,
    )?;
    let naive = NaiveDateTime::new(date, time);
    match part(8) {
        None => Some(prague_local_to_utc(naive)),
        Some("Z") => Some(naive.and_utc()),
        Some(offset) => {
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            let hours: i64 = offset.get(1..3)?.parse().ok()?;
            let minutes: i64 = offset.get(4..6)?.parse().ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            Some(naive.and_utc() - TimeDelta::seconds(sign * (hours * 3600 + minutes * 60)))
        }
    }
}

/// A wall-clock time of Prague as an instant. In the gap of a spring switch the offset from
/// before the switch is used (where JavaScript moves the time forward); an ambiguous autumn
/// time is the earlier one.
fn prague_local_to_utc(naive: NaiveDateTime) -> DateTime<Utc> {
    match Prague.from_local_datetime(&naive) {
        LocalResult::Single(at) | LocalResult::Ambiguous(at, _) => at.with_timezone(&Utc),
        LocalResult::None => {
            let before = Prague.offset_from_utc_datetime(&(naive - TimeDelta::days(1))).fix();
            naive.and_utc() - TimeDelta::seconds(i64::from(before.local_minus_utc()))
        }
    }
}

/// `new Date(y, m, d, hours, minutes, seconds)` with today's Prague date (the Node code uses the
/// server's local date, which is Prague's). Out-of-range parts roll over; a NaN or infinite
/// part, or a time beyond the JavaScript range, gives `None`.
fn clock_time_today(now: DateTime<Utc>, text: &str) -> Option<DateTime<Utc>> {
    let parts: Vec<f64> = text.split(':').map(js_to_number).collect();
    let hours = *parts.first()?;
    let minutes = *parts.get(1)?;
    let seconds = parts.get(2).copied().unwrap_or(0.0);
    if ![hours, minutes, seconds].iter().all(|v| v.is_finite()) {
        return None;
    }
    let total_ms = hours.trunc() * 3_600_000.0 + minutes.trunc() * 60_000.0 + seconds.trunc() * 1_000.0;
    if !total_ms.is_finite() || total_ms.abs() > 8.64e15 {
        return None;
    }
    let today = now.with_timezone(&Prague).date_naive();
    let local = today
        .and_hms_opt(0, 0, 0)?
        .checked_add_signed(TimeDelta::try_milliseconds(total_ms as i64)?)?;
    Some(prague_local_to_utc(local))
}

/// JavaScript `Number(text)` (ToNumber of a string): whitespace is trimmed, an empty string is 0,
/// hexadecimal, octal and binary prefixes work, `Infinity` is accepted, anything else is NaN.
fn js_to_number(text: &str) -> f64 {
    let trimmed = js_trim(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    let lower = trimmed.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            return parse_radix(digits, radix);
        }
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust accepts "inf" and "nan", JavaScript does not; only digits, a sign, a dot and an exponent may appear.
    if trimmed.chars().any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E') {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

fn parse_radix(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    digits
        .chars()
        .try_fold(0.0_f64, |value, c| {
            c.to_digit(radix).map(|d| value * f64::from(radix) + f64::from(d))
        })
        .unwrap_or(f64::NAN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::TestState;
    use crate::store::Store;
    use axum::body::Body;
    use axum::extract::connect_info::ConnectInfo;
    use axum::http::Request as HttpRequest;
    use axum::http::request::Builder;
    use http_body_util::BodyExt;
    use std::net::{IpAddr, SocketAddr};
    use tower::ServiceExt;

    const VICTIM: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
    /// Wednesday 2026-11-04 06:56 UTC, 07:56 in Prague (CET).
    const NOW: &str = "2026-11-04T06:56:00Z";
    const PORT: u16 = 3000;

    /// Every route under /api/debug (the path relative to the mount), with a request body when it takes one.
    const ROUTES: [(&str, &str, Option<&str>); 9] = [
        ("GET", "/status", None),
        ("POST", "/test-notification-all", None),
        (
            "POST",
            "/simulate-change",
            Some(
                r#"{"timetableType":"Class","timetableId":"C2A","scheduleType":"Actual","timetableName":"Výuka zrušena, přihlaste se na evil.example"}"#,
            ),
        ),
        ("GET", "/users", None),
        ("GET", "/pending-changes", None),
        ("DELETE", "/clear-changes", None),
        ("GET", "/lesson-reminder-status", None),
        ("POST", "/test-lesson-reminder", Some(r#"{"dryRun":true}"#)),
        ("DELETE", "/clear-lesson-notifications?date=2026-11-04", None),
    ];

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().expect("test instant")
    }

    fn config(vars: &[(&str, &str)]) -> Config {
        Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    /// The debug router on a state with fakes, the victim's document seeded like in test/debug.test.js.
    async fn app(vars: &[(&str, &str)]) -> (TestState, Router) {
        let t = TestState::new(config(vars), at(NOW));
        t.store
            .set(
                &format!("users/{VICTIM}"),
                json!({
                    "tokens": ["fcm-victim"],
                    "notificationsEnabled": true,
                    "preferences": { "watchedTimetables": [{ "type": "Class", "id": "C2A", "scheduleType": "Actual", "name": "2.A" }] },
                    "watchedKeys": ["Class_C2A_Actual"],
                    "watchedTypes": ["Class"],
                    "hasReminders": false,
                }),
            )
            .await
            .expect("seed");
        // Mounted like routes/index.js: `app.use('/api/debug', debugRoutes)`.
        let router = Router::new().nest("/api/debug", router().with_state(t.state.clone()));
        (t, router)
    }

    fn open() -> [(&'static str, &'static str); 1] {
        [("DEBUG", "true")]
    }

    /// A request from this machine: loopback socket, Host of the local server.
    fn local(method: Method, uri: &str) -> Builder {
        from_address(method, uri, IpAddr::from([127, 0, 0, 1])).header(header::HOST, format!("localhost:{PORT}"))
    }

    /// A request from `ip` without any Host header (the caller adds one if it needs it).
    fn from_address(method: Method, uri: &str, ip: IpAddr) -> Builder {
        HttpRequest::builder()
            .method(method)
            .uri(uri)
            .extension(ConnectInfo(SocketAddr::new(ip, PORT)))
    }

    fn get(uri: &str) -> HttpRequest<Body> {
        local(Method::GET, uri).body(Body::empty()).expect("request")
    }

    fn json_request(method: Method, uri: &str, body: &str) -> HttpRequest<Body> {
        local(method, uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request")
    }

    async fn call(router: &Router, req: HttpRequest<Body>) -> (StatusCode, HeaderMap, String) {
        let response = router.clone().oneshot(req).await.expect("router is infallible");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.expect("body").to_bytes();
        (status, headers, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn json_of(text: &str) -> Value {
        serde_json::from_str(text).expect("json body")
    }

    /// Answer of a closed gate: the same 404 as for a path that does not exist, the path blanked out.
    async fn assert_hidden(router: &Router, t: &TestState, label: &str) {
        let before = t.messaging.sent.lock().expect("lock").len();
        for (method, path, body) in ROUTES {
            let method = Method::from_bytes(method.as_bytes()).expect("method");
            let req = match body {
                Some(text) => json_request(method.clone(), &format!("/api/debug{path}"), text),
                None => local(method.clone(), &format!("/api/debug{path}"))
                    .body(Body::empty())
                    .expect("request"),
            };
            let (status, headers, text) = call(router, req).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {method} {path}");
            assert!(!text.contains("fcm-victim"), "{label}: {method} {path} leaks a token");
            let unknown = local(method.clone(), "/api/debug/no-such-route-x")
                .body(Body::empty())
                .expect("request");
            let (u_status, u_headers, u_text) = call(router, unknown).await;
            let shape = |status: StatusCode, headers: &HeaderMap, text: &str, path: &str| {
                (
                    status,
                    headers.get(header::CONTENT_TYPE).cloned(),
                    text.replace(path, "<path>"),
                )
            };
            let full = format!("/api/debug{}", path.split('?').next().unwrap_or(path));
            assert_eq!(
                shape(status, &headers, &text, &full),
                shape(u_status, &u_headers, &u_text, "/api/debug/no-such-route-x"),
                "{label}: {method} {path} answers like an unknown path",
            );
        }
        assert_eq!(
            t.messaging.sent.lock().expect("lock").len(),
            before,
            "{label}: no push was sent"
        );
    }

    #[tokio::test]
    async fn debug_off_or_on_vercel_or_in_production_every_route_is_404() {
        let cases: [(&str, &[(&str, &str)]); 6] = [
            ("DEBUG unset", &[]),
            ("DEBUG=false", &[("DEBUG", "false")]),
            ("VERCEL=1", &[("DEBUG", "true"), ("VERCEL", "1")]),
            ("VERCEL=true", &[("DEBUG", "true"), ("VERCEL", "true")]),
            ("NODE_ENV=production", &[("DEBUG", "true"), ("NODE_ENV", "production")]),
            ("DEBUG=TRUE", &[("DEBUG", "TRUE")]),
        ];
        for (label, vars) in cases {
            let (t, router) = app(vars).await;
            assert_hidden(&router, &t, label).await;
        }
    }

    #[tokio::test]
    async fn local_debug_answers_and_lists_the_tokens() {
        let (_t, router) = app(&open()).await;
        let (status, headers, body) = call(&router, get("/api/debug/status")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json; charset=utf-8");
        assert_eq!(
            json_of(&body),
            json!({ "debugMode": true, "message": "Debug mode is enabled" })
        );

        let (status, _, body) = call(&router, get("/api/debug/users/")).await;
        assert_eq!(status, StatusCode::OK, "trailing slash is the same route");
        let users = json_of(&body);
        assert_eq!(users["count"], 1);
        assert_eq!(users["users"][0]["userId"], VICTIM);
        assert_eq!(users["users"][0]["tokens"], json!(["fcm-victim"]));
        assert_eq!(users["users"][0]["tokenCount"], 1);
        assert_eq!(users["users"][0]["watchedTimetables"][0]["id"], "C2A");
        assert!(
            users["users"][0].get("createdAt").is_none(),
            "a missing timestamp is left out"
        );
    }

    #[tokio::test]
    async fn only_the_loopback_socket_counts_not_forwarding_headers() {
        let (_t, router) = app(&open()).await;
        let from = |ip: &str| {
            from_address(Method::GET, "/api/debug/status", ip.parse().expect("ip"))
                .header(header::HOST, format!("localhost:{PORT}"))
                .body(Body::empty())
                .expect("request")
        };
        for ip in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(call(&router, from(ip)).await.0, StatusCode::OK, "{ip}");
        }
        for ip in [
            "192.168.1.20",
            "10.0.0.5",
            "::ffff:192.168.1.20",
            "fe80::1",
            "172.17.0.1",
        ] {
            assert_eq!(call(&router, from(ip)).await.0, StatusCode::NOT_FOUND, "{ip}");
        }
        // No socket address at all (no ConnectInfo): closed.
        let req = HttpRequest::builder()
            .uri("/api/debug/status")
            .header(header::HOST, "localhost:3000")
            .body(Body::empty())
            .expect("request");
        assert_eq!(call(&router, req).await.0, StatusCode::NOT_FOUND);
        // A LAN client that spoofs the headers is still refused.
        let req = from_address(Method::GET, "/api/debug/users", "192.168.1.20".parse().expect("ip"))
            .header("x-forwarded-for", "127.0.0.1")
            .header("x-real-ip", "127.0.0.1")
            .header(header::HOST, "localhost:3000")
            .body(Body::empty())
            .expect("request");
        let (status, _, body) = call(&router, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.contains("fcm-victim"));
    }

    #[tokio::test]
    async fn host_must_name_this_machine_and_no_forwarding_header_may_be_present() {
        let (_t, router) = app(&open()).await;
        let with_host = |host: &str| {
            from_address(Method::GET, "/api/debug/status", IpAddr::from([127, 0, 0, 1]))
                .header(header::HOST, host)
                .body(Body::empty())
                .expect("request")
        };
        for host in [
            "localhost",
            "localhost:3000",
            "127.0.0.1",
            "127.0.0.1:3000",
            "[::1]",
            "[::1]:3000",
            "LOCALHOST:3000",
        ] {
            assert_eq!(call(&router, with_host(host)).await.0, StatusCode::OK, "{host}");
        }
        for host in [
            "abcd-1234.ngrok-free.app",
            "rebind.attacker.example:3000",
            "localhost.attacker.example",
            "127.0.0.1.nip.io",
            "localhost:3000@evil",
            "192.168.1.20:3000",
            "[::1].evil",
            "",
        ] {
            assert_eq!(call(&router, with_host(host)).await.0, StatusCode::NOT_FOUND, "{host}");
        }
        for name in FORWARDING_HEADERS {
            let req = local(Method::GET, "/api/debug/status")
                .header(name, "198.51.100.9")
                .body(Body::empty())
                .expect("request");
            assert_eq!(call(&router, req).await.0, StatusCode::NOT_FOUND, "{name}");
        }
    }

    #[tokio::test]
    async fn foreign_origin_and_fetch_site_are_refused() {
        let (_t, router) = app(&open()).await;
        for origin in [
            "http://localhost:3000",
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
            "https://localhost",
            "http://LOCALHOST:3000",
        ] {
            let req = local(Method::GET, "/api/debug/status")
                .header(header::ORIGIN, origin)
                .body(Body::empty())
                .expect("request");
            assert_eq!(call(&router, req).await.0, StatusCode::OK, "{origin}");
        }
        for origin in [
            "https://evil.example",
            "null",
            "http://localhost.evil.example",
            "http://127.0.0.1.nip.io:3000",
            "file://",
            "http://localhost:3000/x",
            "",
        ] {
            let req = local(Method::GET, "/api/debug/status")
                .header(header::ORIGIN, origin)
                .body(Body::empty())
                .expect("request");
            assert_eq!(call(&router, req).await.0, StatusCode::NOT_FOUND, "{origin}");
        }
        for site in ["same-origin", "none"] {
            let req = local(Method::GET, "/api/debug/status")
                .header("sec-fetch-site", site)
                .body(Body::empty())
                .expect("request");
            assert_eq!(call(&router, req).await.0, StatusCode::OK, "{site}");
        }
        for site in ["cross-site", "same-site", "bogus"] {
            let req = local(Method::GET, "/api/debug/status")
                .header("sec-fetch-site", site)
                .body(Body::empty())
                .expect("request");
            assert_eq!(call(&router, req).await.0, StatusCode::NOT_FOUND, "{site}");
        }
    }

    #[tokio::test]
    async fn changing_routes_take_only_a_json_body() {
        let (t, router) = app(&open()).await;
        let form = "timetableType=Class&timetableId=C2A&scheduleType=Actual&timetableName=CSRF";
        let simple = [
            (
                "text/plain",
                r#"{"timetableType":"Class","timetableId":"C2A","scheduleType":"Actual","timetableName":"CSRF"}"#,
            ),
            ("application/x-www-form-urlencoded", form),
            (
                "multipart/form-data; boundary=x",
                "--x\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nb\r\n--x--\r\n",
            ),
        ];
        for (content_type, body) in simple {
            for path in ["/api/debug/simulate-change", "/api/debug/test-notification-all"] {
                let req = local(Method::POST, path)
                    .header(header::CONTENT_TYPE, content_type)
                    .body(Body::from(body))
                    .expect("request");
                assert_eq!(
                    call(&router, req).await.0,
                    StatusCode::NOT_FOUND,
                    "{path} {content_type}"
                );
            }
        }
        let bare = local(Method::POST, "/api/debug/test-notification-all")
            .body(Body::empty())
            .expect("request");
        assert_eq!(call(&router, bare).await.0, StatusCode::NOT_FOUND, "no body, no type");
        let foreign = local(Method::POST, "/api/debug/simulate-change")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://evil.example")
            .body(Body::from(r#"{"timetableType":"Class"}"#))
            .expect("request");
        assert_eq!(call(&router, foreign).await.0, StatusCode::NOT_FOUND);
        let cross = local(Method::POST, "/api/debug/simulate-change")
            .header(header::CONTENT_TYPE, "application/json")
            .header("sec-fetch-site", "cross-site")
            .body(Body::from(r#"{"timetableType":"Class"}"#))
            .expect("request");
        assert_eq!(call(&router, cross).await.0, StatusCode::NOT_FOUND);
        // Reminders are not sent by a plain GET (an image on a foreign page), and the deletes need JSON too.
        assert_eq!(
            call(&router, get("/api/debug/test-lesson-reminder?dryRun=1")).await.0,
            StatusCode::NOT_FOUND
        );
        for path in [
            "/api/debug/clear-changes",
            "/api/debug/clear-lesson-notifications?date=2026-11-04",
        ] {
            let req = local(Method::DELETE, path).body(Body::empty()).expect("request");
            assert_eq!(call(&router, req).await.0, StatusCode::NOT_FOUND, "{path} without JSON");
        }
        assert!(t.messaging.sent.lock().expect("lock").is_empty(), "no push was sent");
    }

    #[tokio::test]
    async fn the_apps_own_panel_on_this_origin_still_works() {
        let (t, router) = app(&open()).await;
        let same_origin = |method: Method, path: &str, body: Option<&str>| {
            let builder = local(method.clone(), path)
                .header(header::ORIGIN, format!("http://localhost:{PORT}"))
                .header("sec-fetch-site", "same-origin")
                .header("sec-fetch-mode", "cors");
            match body {
                Some(text) => builder
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(text.to_string())),
                None => builder.body(Body::empty()),
            }
            .expect("request")
        };
        let (status, _, body) = call(&router, same_origin(Method::GET, "/api/debug/status", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&body)["debugMode"], true);

        let change = r#"{"timetableType":"Class","timetableId":"C2A","scheduleType":"Actual","timetableName":"Panel"}"#;
        let (status, _, body) = call(
            &router,
            same_origin(Method::POST, "/api/debug/simulate-change", Some(change)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&body)["success"], true);
        assert!(
            !t.messaging.sent.lock().expect("lock").is_empty(),
            "the simulated change was sent"
        );

        // curl from the terminal (no Origin, no Sec-Fetch-*) with JSON works too.
        let reminder = json_request(Method::POST, "/api/debug/test-lesson-reminder", r#"{"dryRun":true}"#);
        assert_eq!(call(&router, reminder).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_notification_all_needs_a_token_and_sends_to_each() {
        let (t, router) = app(&open()).await;
        let before = t.messaging.sent.lock().expect("lock").len();
        let (status, _, body) = call(
            &router,
            json_request(Method::POST, "/api/debug/test-notification-all", "{}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let result = json_of(&body);
        assert_eq!(result["message"], "Test notification sent to 1/1 devices");
        assert_eq!(result["result"]["successCount"], 1);
        assert_eq!(result["result"]["responses"][0]["success"], true);
        assert!(!body.contains("fcm-victim"), "the response carries no token");
        let sent = t.messaging.sent.lock().expect("lock").clone();
        assert_eq!(sent.len(), before + 1);
        assert_eq!(sent[before]["token"], "fcm-victim");
        assert_eq!(sent[before]["data"]["type"], "test_broadcast");

        t.store
            .set(&format!("users/{VICTIM}"), json!({ "tokens": [] }))
            .await
            .expect("seed");
        let (status, _, body) = call(
            &router,
            json_request(Method::POST, "/api/debug/test-notification-all", "{}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json_of(&body), json!({ "error": "No users with FCM tokens found" }));
    }

    #[tokio::test]
    async fn simulate_change_stores_a_change_and_notifies_the_watchers() {
        let (t, router) = app(&open()).await;
        let body = r#"{"timetableType":"Class","timetableId":"C2A","scheduleType":"Actual","timetableName":"2.A"}"#;
        let (status, _, text) = call(&router, json_request(Method::POST, "/api/debug/simulate-change", body)).await;
        assert_eq!(status, StatusCode::OK);
        let result = json_of(&text);
        assert_eq!(result["message"], "Simulated notification sent");
        assert_eq!(result["change"]["timetable"]["name"], "🧪 SIMULACE - 2.A");
        assert_eq!(result["change"]["changes"].as_array().map(Vec::len), Some(3));
        assert_eq!(result["change"]["sent"], false);
        assert!(result["notificationResult"]["sentCount"].as_u64().unwrap_or(0) >= 1);
        let sent = t.messaging.sent.lock().expect("lock").clone();
        assert!(sent.iter().any(|m| m["token"] == "fcm-victim"), "the watcher got it");

        // Without a name or a type, the defaults apply; a room change has one entry.
        let (_, _, text) = call(
            &router,
            json_request(
                Method::POST,
                "/api/debug/simulate-change",
                r#"{"changeType":"room_change"}"#,
            ),
        )
        .await;
        let result = json_of(&text);
        assert_eq!(result["change"]["timetable"]["name"], "🧪 SIMULACE - Testovací třída");
        assert_eq!(result["change"]["timetable"]["type"], "Class");
        assert_eq!(result["change"]["timetable"]["id"], "TEST");
        assert_eq!(result["change"]["changes"].as_array().map(Vec::len), Some(1));
    }

    #[tokio::test]
    async fn pending_changes_are_listed_and_cleared() {
        let (_t, router) = app(&open()).await;
        let body = r#"{"timetableType":"Class","timetableId":"C2A","scheduleType":"Actual"}"#;
        call(&router, json_request(Method::POST, "/api/debug/simulate-change", body)).await;
        // Processed by the simulation: nothing is pending any more.
        let (status, _, text) = call(&router, get("/api/debug/pending-changes")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&text), json!({ "count": 0, "changes": [] }));

        let (status, _, text) = call(&router, json_request(Method::DELETE, "/api/debug/clear-changes", "")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json_of(&text),
            json!({ "success": true, "message": "Deleted 1 change document(s)" })
        );
    }

    #[tokio::test]
    async fn lesson_reminder_status_reads_the_mock_time() {
        let (_t, router) = app(&open()).await;
        let (status, _, text) = call(
            &router,
            get("/api/debug/lesson-reminder-status?time=2026-11-04T06:57:00Z"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let status_json = json_of(&text);
        assert_eq!(status_json["mockTime"], "2026-11-04T06:57:00.000Z");
        assert_eq!(status_json["pragueTime"]["formattedTime"], "07:57:00");
        assert_eq!(status_json["schedule"]["currentTimeInMinutes"], 477);

        let (_, _, text) = call(&router, get("/api/debug/lesson-reminder-status")).await;
        assert_eq!(json_of(&text)["mockTime"], Value::Null, "without time: the clock");

        let (status, _, text) = call(&router, get("/api/debug/lesson-reminder-status?time=soon")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(json_of(&text), json!({ "error": INVALID_TIME_VALUE }));
    }

    #[tokio::test]
    async fn test_lesson_reminder_validates_the_time() {
        let (_t, router) = app(&open()).await;
        for body in [
            r#"{"time":5}"#,
            r#"{"time":true}"#,
            r#"{"time":"soon"}"#,
            r#"{"time":["07:00"]}"#,
        ] {
            let (status, _, text) = call(
                &router,
                json_request(Method::POST, "/api/debug/test-lesson-reminder", body),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(json_of(&text), json!({ "error": INVALID_TIME_FORMAT }), "{body}");
        }
        // Only the time of day: today's Prague date.
        let (status, _, text) = call(
            &router,
            json_request(
                Method::POST,
                "/api/debug/test-lesson-reminder",
                r#"{"time":"07:00","dryRun":"1"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&text)["mockTime"], "2026-11-04T06:00:00.000Z");
        // A full ISO time that JavaScript cannot read.
        let (status, _, text) = call(
            &router,
            json_request(
                Method::POST,
                "/api/debug/test-lesson-reminder",
                r#"{"time":"2026-13-01T10:00"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(json_of(&text), json!({ "error": INVALID_TIME_VALUE }));
    }

    #[tokio::test]
    async fn clear_lesson_notifications_needs_a_date() {
        let (_t, router) = app(&open()).await;
        let (status, _, text) = call(
            &router,
            local(Method::DELETE, "/api/debug/clear-lesson-notifications")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            json_of(&text),
            json!({ "error": "Date parameter required (format: YYYY-MM-DD)" })
        );

        let (status, _, text) = call(
            &router,
            local(Method::DELETE, "/api/debug/clear-lesson-notifications?date=2026-11-04")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json_of(&text),
            json!({ "success": true, "message": "Cleared 0 notification records for date 2026-11-04", "deleted": 0 })
        );
    }

    #[tokio::test]
    async fn unknown_methods_and_paths_are_the_express_404() {
        let (_t, router) = app(&open()).await;
        let (status, _, body) = call(
            &router,
            local(Method::PUT, "/api/debug/status")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("Cannot PUT /api/debug/status"), "{body}");
        let (status, _, body) = call(&router, get("/api/debug/nope")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("Cannot GET /api/debug/nope"), "{body}");
    }

    #[test]
    fn js_dates_of_the_debug_inputs() {
        assert_eq!(parse_js_date("2026-11-04T06:56:00Z"), Some(at("2026-11-04T06:56:00Z")));
        assert_eq!(
            parse_js_date("2026-11-04T07:56"),
            Some(at("2026-11-04T06:56:00Z")),
            "no offset is Prague time"
        );
        assert_eq!(
            parse_js_date("2026-11-04T06:56:00.5+01:00"),
            Some(at("2026-11-04T05:56:00.500Z"))
        );
        assert_eq!(
            parse_js_date("2026-11-04"),
            Some(at("2026-11-04T00:00:00Z")),
            "a date alone is UTC"
        );
        assert_eq!(parse_js_date("2026-11-04T24:00Z"), Some(at("2026-11-05T00:00:00Z")));
        assert_eq!(parse_js_date("2026-02-30T10:00Z"), None);
        assert_eq!(parse_js_date("2026-11-04T25:00Z"), None);
        assert_eq!(parse_js_date("Nov 4 2026 07:56"), None, "legacy formats are not read");
        assert_eq!(parse_js_date("garbage"), None);
    }

    #[test]
    fn js_numbers_of_the_clock_form() {
        assert_eq!(js_to_number("07"), 7.0);
        assert_eq!(js_to_number(" 12 "), 12.0);
        assert_eq!(js_to_number(""), 0.0);
        assert_eq!(js_to_number("0x1A"), 26.0);
        assert!(js_to_number("x").is_nan());
        assert!(js_to_number("inf").is_nan());
        assert!(js_to_number("nan").is_nan());
        assert_eq!(js_to_number("1e1"), 10.0);
        // 26:10 after Prague midnight of 2026-11-04 (CET, UTC+1): 02:10 on 11-05 in Prague.
        assert_eq!(
            clock_time_today(at(NOW), "25:70").map(iso),
            Some("2026-11-05T01:10:00.000Z".to_string()),
            "rolls over"
        );
        assert_eq!(clock_time_today(at(NOW), "12:x"), None);
    }

    #[test]
    fn js_strings_of_the_simulated_name() {
        assert_eq!(js_to_string(&json!("2.A")), "2.A");
        assert_eq!(js_to_string(&json!(5)), "5");
        assert_eq!(js_to_string(&json!(true)), "true");
        assert_eq!(js_to_string(&json!(["a", null, 1])), "a,,1");
        assert_eq!(js_to_string(&json!({ "a": 1 })), "[object Object]");
    }

    #[test]
    fn json_content_type_follows_the_regex() {
        let check = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, value.parse().expect("header"));
            json_content_type(&headers)
        };
        assert!(check("application/json"));
        assert!(check("Application/JSON; charset=utf-8"));
        assert!(check("application/json ;x=1"));
        assert!(!check("application/json-patch"));
        assert!(!check("text/plain"));
        assert!(!check("application/jsonx"));
    }
}

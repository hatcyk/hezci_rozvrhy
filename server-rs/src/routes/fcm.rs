//! Port of routes/fcm.js: push notification subscriptions and preferences (`/api/fcm/*`).
//!
//! The guards of the Node routes run inside the handlers here, because `from_fn_with_state`
//! needs the state when the router is built and `router()` has none:
//! - `requireUser`: the [`AuthUser`] extractor verifies the token (401); the userId the request
//!   names (path or body) is checked with `check_claimed_user_id` (400 / 403). The user id of
//!   every write is the verified uid, never the body's.
//! - `limitWrites`: `limit_writes` on the per-router limiter (429), after the guard as in Node.
//! - `verifyCronRequest` for `process-changes`: the [`CronAuth`] extractor, before the handler.

use crate::auth_middleware::{
    AuthUser, CronAuth, MAX_GUARD_BODY_BYTES, check_claimed_user_id, error_response,
    is_legacy_user_id,
};
use crate::error::{AppError, AppResult};
use crate::fcm::{derive_watch_index, process_pending_changes};
use crate::rate_limit::{AttemptLimiter, AttemptLimiterOptions, socket_ip};
use crate::routes::new_users::admit_new_user;
use crate::routes::validation::{is_plain_object, validate_fcm_token, validate_watched_timetables};
use crate::ports::SendOutcome;
use crate::state::AppState;
use crate::store::{Doc, Op, Query, Write, array_remove};
use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Extension, OriginalUri, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use serde_json::{Value, json};
use std::sync::Arc;
use tracing::{error, info, warn};

/// Every write is a read and a write of the user's document. Per uid, not per IP (the whole
/// school shares one). 60, not fewer: every switch in the notification settings saves at once.
const WRITE_WINDOW_MS: i64 = 10 * 60 * 1000;
const MAX_WRITES: u32 = 60;

/// `/api/fcm` routes. The write limiter is created here, once per router (per process).
pub fn router() -> Router<AppState> {
    let writes = Arc::new(AttemptLimiter::new(AttemptLimiterOptions {
        max: MAX_WRITES,
        window_ms: WRITE_WINDOW_MS,
        lock_ms: WRITE_WINDOW_MS,
        ..Default::default()
    }));
    let mut app = Router::new();
    app = route_both(app, "/subscribe", post(subscribe));
    app = route_both(app, "/unsubscribe", post(unsubscribe));
    app = route_both(app, "/update-preferences", post(update_preferences));
    app = route_both(
        app,
        "/update-global-preferences",
        post(update_global_preferences),
    );
    app = route_both(app, "/preferences/{userId}", get(get_preferences));
    app = route_both(app, "/process-changes", post(process_changes));
    // Express answers other methods on these paths with its 404 page, not 405.
    app.layer(Extension(writes))
        .method_not_allowed_fallback(not_found)
}

/// Registers `path` and, as Express does (non-strict routing), `path/` too.
fn route_both(
    router: Router<AppState>,
    path: &str,
    method: MethodRouter<AppState>,
) -> Router<AppState> {
    router
        .route(path, method.clone())
        .route(&format!("{path}/"), method)
}

/// JSON response with the Express `res.json()` content type.
fn json_reply(status: StatusCode, body: Value) -> Response {
    error_response(status, body)
}

/// `{ error }` with 400, the answer of every rejected field.
fn fail(message: &str) -> Response {
    json_reply(StatusCode::BAD_REQUEST, json!({ "error": message }))
}

/// Express' default error page (finalhandler), for the errors of `express.json()`.
fn express_error_page(status: StatusCode, message: &str) -> Response {
    let escaped = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;");
    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>{escaped}</pre>\n</body>\n</html>\n"
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        html,
    )
        .into_response()
}

/// Express' 404 for a method this path has no route for.
async fn not_found(method: Method, OriginalUri(uri): OriginalUri) -> Response {
    express_error_page(StatusCode::NOT_FOUND, &format!("Cannot {method} {uri}"))
}

/// Whether `express.json()` (type-is `application/json`) parses this request's body.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// `req.body` as `express.json({ limit: '50kb' })` leaves it. `None` (undefined in Express 5)
/// when the body is not JSON; an empty JSON body is `{}`, as body-parser gives. A body that
/// does not parse is Express' 400 page.
fn parse_body(headers: &HeaderMap, bytes: &[u8]) -> Result<Option<Value>, Response> {
    if !is_json(headers) {
        return Ok(None);
    }
    if bytes.is_empty() {
        return Ok(Some(json!({})));
    }
    let decoded = String::from_utf8_lossy(bytes);
    let text = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
    let first = text
        .trim_start_matches([' ', '\t', '\n', '\r'])
        .chars()
        .next();
    if !matches!(first, Some('{' | '[')) {
        return Err(express_error_page(StatusCode::BAD_REQUEST, "Bad Request"));
    }
    serde_json::from_str::<Value>(text)
        .map(Some)
        .map_err(|_| express_error_page(StatusCode::BAD_REQUEST, "Bad Request"))
}

/// `limitWrites`: counts one write of the signed-in user; answers 429 once the user has used up
/// the window. The key is the uid (as the JS keys by `req.uid`), so one network never shares it.
fn limit_writes(writes: &AttemptLimiter, state: &AppState, uid: &str) -> Result<(), Response> {
    let now_ms = state.clock.now().timestamp_millis();
    let status = writes.status(uid, now_ms);
    if status.locked {
        let mut response = json_reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({
                "error": "Příliš mnoho změn nastavení upozornění, zkuste to později.",
                "retryAfterSec": status.retry_after_sec,
            }),
        );
        if let Ok(value) = HeaderValue::from_str(&status.retry_after_sec.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return Err(response);
    }
    writes.fail(uid, now_ms); // counts one write
    Ok(())
}

/// What the handlers of the user routes get after the guards.
struct Call {
    user: AuthUser,
    headers: HeaderMap,
    /// Socket address of the connection (for the new-user limit).
    peer: Option<String>,
    /// `req.body`; `None` when Express would leave it undefined.
    body: Option<Value>,
}

impl Call {
    /// The guards of a user route, in the order of the Node route: the token (in the extractor),
    /// the body's `userId`, then (writes only) the write limit. Then the handler runs.
    async fn read(
        state: &AppState,
        user: AuthUser,
        request: Request,
        writes: Option<&AttemptLimiter>,
    ) -> Result<Self, Response> {
        let (parts, body) = request.into_parts();
        let bytes = to_bytes(body, MAX_GUARD_BODY_BYTES)
            .await
            .map_err(|_| express_error_page(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large"))?;
        let body = parse_body(&parts.headers, &bytes)?;
        // requireUser: the userId the body names must be the signed-in one (400 bad format, 403 other user).
        check_claimed_user_id(&user.uid, body.as_ref().and_then(|b| b.get("userId")))?;
        if let Some(writes) = writes {
            limit_writes(writes, state, &user.uid)?;
        }
        let peer = socket_ip(&parts.extensions);
        Ok(Self {
            user,
            headers: parts.headers,
            peer,
            body,
        })
    }

    /// `req.body`; destructuring it when Express left it undefined throws in Node (500).
    fn body(&self) -> AppResult<&Value> {
        self.body.as_ref().ok_or_else(|| {
            AppError::Other(anyhow::anyhow!(
                "Cannot destructure property of 'req.body' as it is undefined."
            ))
        })
    }
}

/// `admitNewUser`, called right before a write that creates `users/{uid}` (`exists` = false).
/// Answers 429 when this address has created too many users lately.
fn admit_if_new(state: &AppState, call: &Call, exists: bool) -> Result<(), Response> {
    if exists {
        return Ok(());
    }
    admit_new_user(state, &call.headers, call.peer.as_deref())
}

/// The catch block of a handler: logs the error and answers 500 with the handler's text.
fn or_internal(result: AppResult<Response>, label: &str, message: &str) -> Response {
    match result {
        Ok(response) => response,
        Err(error) => {
            error!("{label} {error}");
            json_reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": message }),
            )
        }
    }
}

/// JavaScript truthiness of an optional JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(_) => true,
    }
}

/// `value || fallback`.
fn js_or(value: Option<&Value>, fallback: Value) -> Value {
    match value {
        Some(v) if truthy(Some(v)) => v.clone(),
        _ => fallback,
    }
}

/// `value ?? fallback`.
fn nullish(value: Option<&Value>, fallback: Value) -> Value {
    match value {
        None | Some(Value::Null) => fallback,
        Some(v) => v.clone(),
    }
}

/// The tokens stored in a user document (`data.tokens || []`; a non-array counts as none).
fn stored_tokens(data: &Value) -> Vec<Value> {
    match js_or(data.get("tokens"), json!([])) {
        Value::Array(list) => list,
        _ => Vec::new(),
    }
}

fn user_path(uid: &str) -> String {
    format!("users/{uid}")
}

/// `new Date().toISOString()` as the stored `lastUpdated`/`createdAt` strings.
fn iso_now(state: &AppState) -> String {
    state
        .clock
        .now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// Users other than `uid` whose stored tokens hold `token`, limited to the legacy (`anonymous-…`)
/// documents: the token is taken only from 1.x documents, never from another `anon-<uuid>` user
/// (whoever knew a victim's token would otherwise switch off the victim's notifications).
/// Best effort: a failed lookup leaves the token where it is.
async fn other_holders(state: &AppState, uid: &str, token: &Value) -> Vec<Doc> {
    let query = Query::new().filter("tokens", Op::ArrayContains, token.clone());
    match state.store.list("users", query).await {
        Ok(docs) => docs
            .into_iter()
            .filter(|doc| doc.id != uid && is_legacy_user_id(&doc.id))
            .collect(),
        Err(error) => {
            error!("FCM subscribe: lookup of other holders of the token failed: {error}");
            Vec::new()
        }
    }
}

// Subscribe user device to FCM notifications
async fn subscribe(
    State(state): State<AppState>,
    Extension(writes): Extension<Arc<AttemptLimiter>>,
    user: AuthUser,
    request: Request,
) -> Response {
    let call = match Call::read(&state, user, request, Some(writes.as_ref())).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    let result = subscribe_inner(&state, &call).await;
    or_internal(result, "FCM subscribe error:", "Failed to save token")
}

/// What FCM answers for a token that is malformed, of another project or no longer
/// registered (with a valid message, as the dry run sends).
const REJECTED_TOKEN_ERRORS: [&str; 3] = [
    "messaging/invalid-argument",
    "messaging/invalid-registration-token",
    "messaging/registration-token-not-registered",
];

/// `isTokenAccepted`: asks FCM whether the token can receive messages, without delivering
/// anything (dry run). Any other failure (FCM unreachable, quota) accepts the token: an
/// outage at Google must not keep users from turning notifications on; a dead token is
/// pruned at the next send. The warning never contains the token.
async fn is_token_accepted(state: &AppState, token: &Value) -> bool {
    let token_text = token.as_str().unwrap_or_default();
    let (code, message) = match state.messaging.dry_run(json!({ "token": token, "data": {} })).await {
        SendOutcome::Sent(_) => return true,
        SendOutcome::InvalidToken(code) => (code, String::new()),
        SendOutcome::Failed { code, message } => (code, message),
    };
    if REJECTED_TOKEN_ERRORS.contains(&code.as_str()) {
        return false;
    }
    let reason = if !code.is_empty() {
        code
    } else if !message.is_empty() {
        message
    } else {
        "unknown error".to_string()
    };
    let reason = if token_text.is_empty() { reason } else { reason.replace(token_text, "<token>") };
    warn!("⚠️ FCM token check unavailable ({reason}) - token accepted");
    true
}

async fn subscribe_inner(state: &AppState, call: &Call) -> AppResult<Response> {
    let body = call.body()?;
    let token = match (truthy(body.get("userId")), body.get("token")) {
        (true, Some(token)) if truthy(Some(token)) => token,
        _ => return Ok(fail("userId and token are required")),
    };
    if let Some(error) = validate_fcm_token(token) {
        return Ok(fail(&error));
    }

    // The user is the signed-in one; the body's userId was checked to be that same uid above.
    let uid = call.user.uid.as_str();
    let path = user_path(uid);
    let existing = state.store.get_doc(&path).await?;
    if let Err(refused) = admit_if_new(state, call, existing.is_some()) {
        return Ok(refused);
    }

    if !is_token_accepted(state, token).await {
        return Ok(fail("FCM rejected the token"));
    }

    let others = other_holders(state, uid, token).await;
    let now = iso_now(state);
    // Taking the token from the 1.x documents and storing it here in one batch.
    let mut writes: Vec<Write> = others
        .iter()
        .map(|doc| Write::Update {
            path: doc.path.clone(),
            fields: json!({ "tokens": array_remove(vec![token.clone()]) }),
        })
        .collect();
    let old_tokens = existing.as_ref().map(|doc| stored_tokens(&doc.data));
    match &existing {
        Some(_) => writes.push(Write::Update {
            path,
            fields: json!({
                "tokens": [token.clone()],
                "notificationsEnabled": true,
                "lastUpdated": now,
            }),
        }),
        None => writes.push(Write::Set {
            path,
            data: json!({
                "tokens": [token.clone()],
                "notificationsEnabled": true,
                "preferences": { "watchedTimetables": [] },
                "watchedKeys": [],
                "hasReminders": false,
                "watchedTypes": [],
                "createdAt": now,
                "lastUpdated": now,
            }),
            merge: false,
        }),
    }
    state.store.batch(writes).await?;

    match &old_tokens {
        Some(old) => {
            info!("✅ Updated FCM token for user {uid}");
            info!("   Old tokens count: {} → New: 1", old.len());
        }
        None => info!("✅ Created new user {uid} with FCM token"),
    }
    if !others.is_empty() {
        info!(
            "   Token removed from {} legacy user document(s)",
            others.len()
        );
    }

    Ok(json_reply(
        StatusCode::OK,
        json!({ "success": true, "message": "Token saved successfully" }),
    ))
}

// Turn notifications off for a user.
// `token` is optional: without it every token of the user is removed, which is
// what the app needs when the browser session never loaded its own token.
// notificationsEnabled records the choice, so nothing re-enables it silently.
async fn unsubscribe(
    State(state): State<AppState>,
    Extension(writes): Extension<Arc<AttemptLimiter>>,
    user: AuthUser,
    request: Request,
) -> Response {
    let call = match Call::read(&state, user, request, Some(writes.as_ref())).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    let result = unsubscribe_inner(&state, &call).await;
    or_internal(result, "FCM unsubscribe error:", "Failed to remove token")
}

async fn unsubscribe_inner(state: &AppState, call: &Call) -> AppResult<Response> {
    let body = call.body()?;
    if !truthy(body.get("userId")) {
        return Ok(fail("userId is required"));
    }
    let token = body.get("token").filter(|t| !t.is_null());
    if let Some(error) = token.and_then(validate_fcm_token) {
        return Ok(fail(&error));
    }

    let uid = call.user.uid.as_str();
    let path = user_path(uid);
    let Some(doc) = state.store.get_doc(&path).await? else {
        // Nothing stored for this user - the requested state already holds.
        return Ok(json_reply(
            StatusCode::OK,
            json!({ "success": true, "message": "No subscription to remove" }),
        ));
    };

    let tokens = stored_tokens(&doc.data);
    let remaining: Vec<Value> = match token {
        Some(token) => tokens.iter().filter(|t| *t != token).cloned().collect(),
        None => Vec::new(),
    };
    let remaining_count = remaining.len();
    let now = iso_now(state);
    state
        .store
        .update(
            &path,
            json!({ "tokens": remaining, "notificationsEnabled": false, "lastUpdated": now }),
        )
        .await?;

    info!(
        "🔕 Notifications disabled for user {uid} (tokens {} → {remaining_count})",
        tokens.len()
    );
    Ok(json_reply(
        StatusCode::OK,
        json!({ "success": true, "message": "Notifications disabled", "tokens": remaining_count }),
    ))
}

// Update user notification preferences
async fn update_preferences(
    State(state): State<AppState>,
    Extension(writes): Extension<Arc<AttemptLimiter>>,
    user: AuthUser,
    request: Request,
) -> Response {
    let call = match Call::read(&state, user, request, Some(writes.as_ref())).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    let result = update_preferences_inner(&state, &call).await;
    or_internal(
        result,
        "FCM update preferences error:",
        "Failed to update preferences",
    )
}

async fn update_preferences_inner(state: &AppState, call: &Call) -> AppResult<Response> {
    let body = call.body()?;
    if !truthy(body.get("userId")) {
        return Ok(fail("userId is required"));
    }
    let watched = body
        .get("watchedTimetables")
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(error) = validate_watched_timetables(&watched) {
        return Ok(fail(&error));
    }

    let uid = call.user.uid.as_str();
    let path = user_path(uid);
    let existing = state.store.get_doc(&path).await?;
    // Denormalized index fields for efficient watcher/reminder queries.
    let index = derive_watch_index(&watched);
    if let Err(refused) = admit_if_new(state, call, existing.is_some()) {
        return Ok(refused);
    }

    let now = iso_now(state);
    match existing {
        Some(_) => {
            state
                .store
                .update(
                    &path,
                    json!({
                        "preferences.watchedTimetables": watched,
                        "watchedKeys": index.watched_keys,
                        "hasReminders": index.has_reminders,
                        "watchedTypes": index.watched_types,
                        "lastUpdated": now,
                    }),
                )
                .await?;
        }
        None => {
            state
                .store
                .set(
                    &path,
                    json!({
                        "tokens": [],
                        "preferences": { "watchedTimetables": watched },
                        "watchedKeys": index.watched_keys,
                        "hasReminders": index.has_reminders,
                        "watchedTypes": index.watched_types,
                        "createdAt": now,
                        "lastUpdated": now,
                    }),
                )
                .await?;
        }
    }

    Ok(json_reply(
        StatusCode::OK,
        json!({ "success": true, "message": "Preferences updated successfully" }),
    ))
}

// Update global notification preferences (systemStatus)
async fn update_global_preferences(
    State(state): State<AppState>,
    Extension(writes): Extension<Arc<AttemptLimiter>>,
    user: AuthUser,
    request: Request,
) -> Response {
    let call = match Call::read(&state, user, request, Some(writes.as_ref())).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    let result = update_global_preferences_inner(&state, &call).await;
    or_internal(
        result,
        "FCM update global preferences error:",
        "Failed to update global preferences",
    )
}

async fn update_global_preferences_inner(state: &AppState, call: &Call) -> AppResult<Response> {
    let body = call.body()?;
    if !truthy(body.get("userId")) {
        return Ok(fail("userId is required"));
    }
    let Some(types) = body.get("notificationTypes").filter(|v| is_plain_object(v)) else {
        return Ok(fail("notificationTypes must be an object"));
    };
    let system_status = matches!(types.get("systemStatus"), Some(Value::Bool(true)));

    let path = user_path(&call.user.uid);
    let existing = state.store.get_doc(&path).await?;
    if let Err(refused) = admit_if_new(state, call, existing.is_some()) {
        return Ok(refused);
    }

    let now = iso_now(state);
    match existing {
        // Update existing user
        Some(_) => {
            state
                .store
                .update(&path, json!({ "preferences.notificationTypes.systemStatus": system_status, "lastUpdated": now }))
                .await?;
        }
        // Create new user
        None => {
            state
                .store
                .set(
                    &path,
                    json!({
                        "tokens": [],
                        "preferences": {
                            "watchedTimetables": [],
                            "notificationTypes": { "systemStatus": system_status },
                        },
                        "createdAt": now,
                        "lastUpdated": now,
                    }),
                )
                .await?;
        }
    }

    Ok(json_reply(
        StatusCode::OK,
        json!({ "success": true, "message": "Global preferences updated successfully" }),
    ))
}

/// `length > 0` of `tokens || []` (a string counts its characters, anything else but an array is 0).
fn has_entries(value: &Value) -> bool {
    match value {
        Value::Array(list) => !list.is_empty(),
        Value::String(text) => !text.is_empty(),
        _ => false,
    }
}

/// The answer of `GET /preferences/{userId}` for a stored user document.
fn preferences_of(data: &Value) -> Value {
    let prefs = js_or(data.get("preferences"), json!({}));
    let notif_types = js_or(prefs.get("notificationTypes"), json!({}));
    let has_tokens = has_entries(&js_or(data.get("tokens"), json!([])));
    json!({
        "watchedTimetables": js_or(prefs.get("watchedTimetables"), json!([])),
        "hasTokens": has_tokens,
        // Explicit user choice; older docs predate the flag, so fall back
        // to "enabled if a token is stored".
        "notificationsEnabled": nullish(data.get("notificationsEnabled"), json!(has_tokens)),
        "notificationTypes": {
            "systemStatus": nullish(notif_types.get("systemStatus"), json!(false)),
        },
    })
}

// Get user notification preferences
async fn get_preferences(
    State(state): State<AppState>,
    user: AuthUser,
    Path(user_id): Path<String>,
) -> Response {
    // requireUser for the path: 400 for a bad format, 403 for another user.
    if let Err(response) = check_claimed_user_id(&user.uid, Some(&Value::String(user_id.clone()))) {
        return response;
    }
    match state.store.get_doc(&user_path(&user_id)).await {
        Ok(Some(doc)) => json_reply(StatusCode::OK, preferences_of(&doc.data)),
        Ok(None) => json_reply(
            StatusCode::OK,
            json!({
                "watchedTimetables": [],
                "hasTokens": false,
                "notificationsEnabled": false,
                "notificationTypes": { "systemStatus": false },
            }),
        ),
        Err(error) => {
            error!("FCM get preferences error: {error}");
            json_reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Failed to get preferences" }),
            )
        }
    }
}

// Manually trigger notification processing. Sends pushes to every watcher, so
// it is a scheduler endpoint (CRON_SECRET), not a public one.
async fn process_changes(_cron: CronAuth, State(state): State<AppState>) -> Response {
    info!("Manual notification processing triggered via API");
    let store = state.store.clone();
    let messaging = state.messaging.clone();
    let clock = state.clock.clone();
    // Runs in the background, as the Node call is not awaited.
    tokio::spawn(async move {
        if let Err(error) =
            process_pending_changes(store.as_ref(), messaging.as_ref(), clock.as_ref()).await
        {
            error!("Process changes error: {error}");
        }
    });
    json_reply(
        StatusCode::OK,
        json!({ "message": "Processing started in background", "status": "running" }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ports::{Messaging, VerifiedToken};
    use crate::state::TestState;
    use crate::store::Store;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request as HttpRequest;
    use chrono::{DateTime, TimeZone, Utc};
    use http_body_util::BodyExt;
    use std::net::{IpAddr, SocketAddr};
    use tower::ServiceExt;

    const A: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
    const B: &str = "anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70";
    const C: &str = "anon-2d9f8e3a-0c3f-4e5d-9b4a-3c4d5e6f7081";
    const D: &str = "anon-4f1b0a5c-2e5b-4a7f-9d6c-5e6f708192a3";
    const E: &str = "anon-5a2c1b6d-3f6c-4b8a-ae7d-6f708192a3b4";
    const LEGACY: &str = "anonymous-1733211111111";
    const OTHER_TOKEN_OWNER: &str = "anon-3e0a9f4b-1d4a-4f6e-8c5b-4d5e6f708192";

    fn test_state(vars: &[(&str, &str)]) -> TestState {
        let config = Config::from_map(
            vars.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        );
        let now: DateTime<Utc> = Utc.with_ymd_and_hms(2026, 12, 17, 8, 0, 0).unwrap();
        TestState::new(config, now)
    }

    fn app(t: &TestState) -> Router {
        router().with_state(t.state.clone())
    }

    /// Verifier entry for `uid`; returns the bearer token to send.
    fn sign_in(t: &TestState, uid: &str) -> String {
        let token = format!("tok-{uid}");
        t.verifier.allow_token(
            &token,
            VerifiedToken {
                uid: uid.to_string(),
                auth_time: None,
                sign_in_provider: Some("anonymous".into()),
                claims: Value::Null,
            },
        );
        token
    }

    fn new_uid(n: u32) -> String {
        format!("anon-{n:08}-0000-4000-8000-{n:012}")
    }

    struct Reply {
        status: StatusCode,
        headers: HeaderMap,
        /// The JSON body, or the text of a non-JSON body as a string.
        body: Value,
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> Reply {
        call_from(app, method, uri, token, body, None, &[]).await
    }

    /// `peer`: the socket address of the connection; `headers`: extra request headers.
    async fn call_from(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
        peer: Option<&str>,
        headers: &[(&str, &str)],
    ) -> Reply {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut request = match body {
            Some(json) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json.to_string())),
            None => builder.body(Body::empty()),
        }
        .expect("test request");
        if let Some(ip) = peer {
            let ip: IpAddr = ip.parse().expect("test peer address");
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::new(ip, 443)));
        }
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("router is infallible");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        Reply {
            status,
            headers,
            body,
        }
    }

    async fn doc(t: &TestState, path: &str) -> Option<Value> {
        t.store.get_doc(path).await.expect("store").map(|d| d.data)
    }

    // ---- /subscribe ----

    #[tokio::test]
    async fn subscribe_needs_a_token_and_the_own_user() {
        let t = test_state(&[]);
        let (a, b) = (sign_in(&t, A), sign_in(&t, B));
        let app = app(&t);
        let r = call(
            &app,
            "POST",
            "/subscribe",
            None,
            Some(json!({"userId": A, "token": "fcm-a"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            r.body,
            json!({"error": "Missing Authorization: Bearer <Firebase ID token>"})
        );

        let r = call(
            &app,
            "POST",
            "/subscribe",
            Some(&b),
            Some(json!({"userId": A, "token": "fcm-a"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_eq!(
            r.body,
            json!({"error": "userId does not match the signed-in user"})
        );
        assert_eq!(doc(&t, &format!("users/{B}")).await, None);
        assert_eq!(doc(&t, &format!("users/{A}")).await, None);

        let r = call(
            &app,
            "POST",
            "/subscribe",
            Some(&a),
            Some(json!({"userId": A, "token": "fcm-a"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(
            r.body,
            json!({"success": true, "message": "Token saved successfully"})
        );
        let stored = doc(&t, &format!("users/{A}")).await.expect("created");
        assert_eq!(stored["tokens"], json!(["fcm-a"]));
        assert_eq!(stored["notificationsEnabled"], json!(true));
        assert_eq!(stored["preferences"], json!({"watchedTimetables": []}));
        assert_eq!(stored["watchedKeys"], json!([]));
        assert_eq!(stored["hasReminders"], json!(false));
        assert_eq!(stored["watchedTypes"], json!([]));
        assert_eq!(stored["createdAt"], stored["lastUpdated"]);
        assert!(
            stored["createdAt"]
                .as_str()
                .is_some_and(|s| s.ends_with('Z') && s.contains("T08:00:00.000"))
        );
    }

    #[tokio::test]
    async fn subscribe_validates_the_body() {
        let t = test_state(&[]);
        let a = sign_in(&t, A);
        let app = app(&t);
        let r = call(
            &app,
            "POST",
            "/subscribe",
            Some(&a),
            Some(json!({"userId": A, "token": 42})),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.body["error"], "token must be a non-empty string");
        let long = "x".repeat(5000);
        let r = call(
            &app,
            "POST",
            "/subscribe",
            Some(&a),
            Some(json!({"userId": A, "token": long})),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.body["error"], "token must be a non-empty string");
        for body in [
            json!({"userId": A}),
            json!({"userId": A, "token": ""}),
            json!({"token": "fcm-a"}),
            json!({"userId": "", "token": "fcm-a"}),
        ] {
            let r = call(&app, "POST", "/subscribe", Some(&a), Some(body.clone())).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(
                r.body,
                json!({"error": "userId and token are required"}),
                "{body}"
            );
        }
        assert_eq!(doc(&t, &format!("users/{A}")).await, None, "nothing stored");
    }

    #[tokio::test]
    async fn subscribe_without_a_body_is_a_500_as_in_node() {
        // No JSON content type: Express leaves req.body undefined and the destructuring throws.
        let t = test_state(&[]);
        let a = sign_in(&t, A);
        let r = call(&app(&t), "POST", "/subscribe", Some(&a), None).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(r.body, json!({"error": "Failed to save token"}));
    }

    #[tokio::test]
    async fn malformed_json_body_is_express_400_page() {
        let t = test_state(&[]);
        let a = sign_in(&t, A);
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/subscribe")
            .header(header::AUTHORIZATION, format!("Bearer {a}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{nope"))
            .expect("request");
        let response = app(&t).oneshot(request).await.expect("infallible");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.headers()[header::CONTENT_SECURITY_POLICY],
            "default-src 'none'"
        );
    }

    #[tokio::test]
    async fn subscribe_updates_an_existing_user_and_keeps_its_preferences() {
        let t = test_state(&[]);
        let a = sign_in(&t, A);
        t.store
            .set(
                &format!("users/{A}"),
                json!({"tokens": ["fcm-old"], "notificationsEnabled": false, "preferences": {"watchedTimetables": [{"type": "Class", "id": "ZL"}]}, "watchedKeys": ["Class_ZL_Actual"]}),
            )
            .await
            .expect("seed");
        let r = call(
            &app(&t),
            "POST",
            "/subscribe",
            Some(&a),
            Some(json!({"userId": A, "token": "fcm-new"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK);
        let stored = doc(&t, &format!("users/{A}")).await.expect("exists");
        assert_eq!(stored["tokens"], json!(["fcm-new"]));
        assert_eq!(stored["notificationsEnabled"], json!(true));
        assert_eq!(stored["preferences"]["watchedTimetables"][0]["id"], "ZL");
        assert_eq!(stored["watchedKeys"], json!(["Class_ZL_Actual"]));
    }

    #[tokio::test]
    async fn token_of_a_legacy_document_moves_but_another_anon_user_is_never_touched() {
        let t = test_state(&[]);
        let c = sign_in(&t, C);
        t.store
            .set(&format!("users/{LEGACY}"), json!({"tokens": ["fcm-shared", "fcm-orphan-own"], "notificationsEnabled": true, "hasReminders": true}))
            .await
            .expect("seed");
        t.store
            .set(&format!("users/{OTHER_TOKEN_OWNER}"), json!({"tokens": ["fcm-shared"], "notificationsEnabled": true, "lastUpdated": "2026-11-01T00:00:00.000Z"}))
            .await
            .expect("seed");
        let other_before = doc(&t, &format!("users/{OTHER_TOKEN_OWNER}")).await;

        let r = call(
            &app(&t),
            "POST",
            "/subscribe",
            Some(&c),
            Some(json!({"userId": C, "token": "fcm-shared"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(
            doc(&t, &format!("users/{C}")).await.expect("created")["tokens"],
            json!(["fcm-shared"])
        );
        assert_eq!(
            doc(&t, &format!("users/{LEGACY}")).await.expect("kept")["tokens"],
            json!(["fcm-orphan-own"]),
            "only the shared token goes"
        );
        assert_eq!(
            doc(&t, &format!("users/{OTHER_TOKEN_OWNER}")).await,
            other_before,
            "knowing a token must not switch off another user"
        );
    }

    // ---- /unsubscribe ----

    #[tokio::test]
    async fn unsubscribe_removes_one_token_or_all_of_them() {
        let t = test_state(&[]);
        let (a, b) = (sign_in(&t, A), sign_in(&t, B));
        let app = app(&t);
        t.store
            .set(
                &format!("users/{A}"),
                json!({"tokens": ["fcm-1", "fcm-2"], "notificationsEnabled": true}),
            )
            .await
            .expect("seed");

        let r = call(
            &app,
            "POST",
            "/unsubscribe",
            Some(&b),
            Some(json!({"userId": A})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);

        let r = call(
            &app,
            "POST",
            "/unsubscribe",
            Some(&a),
            Some(json!({"userId": A, "token": "fcm-1"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(
            r.body,
            json!({"success": true, "message": "Notifications disabled", "tokens": 1})
        );
        let stored = doc(&t, &format!("users/{A}")).await.expect("exists");
        assert_eq!(stored["tokens"], json!(["fcm-2"]));
        assert_eq!(stored["notificationsEnabled"], json!(false));

        let r = call(
            &app,
            "POST",
            "/unsubscribe",
            Some(&a),
            Some(json!({"userId": A})),
        )
        .await;
        assert_eq!(
            r.body,
            json!({"success": true, "message": "Notifications disabled", "tokens": 0})
        );
        assert_eq!(
            doc(&t, &format!("users/{A}")).await.expect("exists")["tokens"],
            json!([])
        );
    }

    #[tokio::test]
    async fn unsubscribe_without_a_document_and_with_bad_input() {
        let t = test_state(&[]);
        let a = sign_in(&t, A);
        let app = app(&t);
        let r = call(
            &app,
            "POST",
            "/unsubscribe",
            Some(&a),
            Some(json!({"userId": A})),
        )
        .await;
        assert_eq!(
            r.body,
            json!({"success": true, "message": "No subscription to remove"})
        );
        assert_eq!(
            doc(&t, &format!("users/{A}")).await,
            None,
            "nothing created"
        );

        let r = call(&app, "POST", "/unsubscribe", Some(&a), Some(json!({}))).await;
        assert_eq!(r.body, json!({"error": "userId is required"}));
        let r = call(
            &app,
            "POST",
            "/unsubscribe",
            Some(&a),
            Some(json!({"userId": A, "token": 42})),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.body["error"], "token must be a non-empty string");
        let r = call(&app, "POST", "/unsubscribe", Some(&a), None).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(r.body, json!({"error": "Failed to remove token"}));
    }

    // ---- /update-preferences ----

    #[tokio::test]
    async fn update_preferences_validates_and_stores_the_index() {
        let t = test_state(&[]);
        let a = sign_in(&t, A);
        let app = app(&t);
        let bad = [
            json!("x"),
            json!([{"type": "Hacker", "id": "ZL", "scheduleType": "Actual"}]),
            json!([{"type": "Class", "id": "ZL", "scheduleType": "Tomorrow"}]),
            json!([{"type": "Class", "id": "", "scheduleType": "Actual"}]),
            json!([{"type": "Class", "id": "ZL", "scheduleType": "Actual", "groupFilters": "all"}]),
            Value::Array((0..201).map(|i| json!({"type": "Class", "id": format!("C{i}"), "scheduleType": "Actual"})).collect()),
        ];
        for watched in bad {
            let r = call(
                &app,
                "POST",
                "/update-preferences",
                Some(&a),
                Some(json!({"userId": A, "watchedTimetables": watched})),
            )
            .await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{watched}");
        }
        let r = call(
            &app,
            "POST",
            "/update-preferences",
            Some(&a),
            Some(json!({"userId": A})),
        )
        .await;
        assert_eq!(
            r.body,
            json!({"error": "watchedTimetables must be an array"})
        );
        let r = call(
            &app,
            "POST",
            "/update-preferences",
            Some(&a),
            Some(json!({"watchedTimetables": []})),
        )
        .await;
        assert_eq!(r.body, json!({"error": "userId is required"}));
        assert_eq!(doc(&t, &format!("users/{A}")).await, None, "nothing stored");

        let watched = json!([{
            "type": "Class", "id": "ZL", "name": "ZL", "scheduleType": "Actual", "groupFilters": [],
            "notificationTypes": {"reminders": {"next_lesson_room": true}},
        }]);
        let r = call(
            &app,
            "POST",
            "/update-preferences",
            Some(&a),
            Some(json!({"userId": A, "watchedTimetables": watched.clone()})),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(
            r.body,
            json!({"success": true, "message": "Preferences updated successfully"})
        );
        let stored = doc(&t, &format!("users/{A}")).await.expect("created");
        assert_eq!(stored["preferences"]["watchedTimetables"], watched);
        assert_eq!(stored["tokens"], json!([]));
        assert_eq!(stored["watchedKeys"], json!(["Class_ZL_Actual"]));
        assert_eq!(stored["hasReminders"], json!(true));
        assert_eq!(
            stored["watchedTypes"],
            json!(["Class"]),
            "index for the admin statistics (count per type)"
        );

        let r = call(
            &app,
            "POST",
            "/update-preferences",
            Some(&a),
            Some(json!({"userId": A, "watchedTimetables": []})),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK);
        let stored = doc(&t, &format!("users/{A}")).await.expect("exists");
        assert_eq!(stored["preferences"]["watchedTimetables"], json!([]));
        assert_eq!(stored["watchedKeys"], json!([]));
        assert_eq!(stored["hasReminders"], json!(false));
    }

    // ---- /update-global-preferences ----

    #[tokio::test]
    async fn global_preferences_check_the_owner_and_the_shape() {
        let t = test_state(&[]);
        let (a, b) = (sign_in(&t, A), sign_in(&t, B));
        let app = app(&t);
        let r = call(
            &app,
            "POST",
            "/update-global-preferences",
            Some(&a),
            Some(json!({"userId": A, "notificationTypes": []})),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            r.body,
            json!({"error": "notificationTypes must be an object"})
        );
        let r = call(
            &app,
            "POST",
            "/update-global-preferences",
            Some(&b),
            Some(json!({"userId": A, "notificationTypes": {"systemStatus": true}})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_eq!(doc(&t, &format!("users/{A}")).await, None);

        let r = call(
            &app,
            "POST",
            "/update-global-preferences",
            Some(&a),
            Some(json!({"userId": A, "notificationTypes": {"systemStatus": true}})),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(
            r.body,
            json!({"success": true, "message": "Global preferences updated successfully"})
        );
        let stored = doc(&t, &format!("users/{A}")).await.expect("created");
        assert_eq!(stored["tokens"], json!([]));
        assert_eq!(
            stored["preferences"],
            json!({"watchedTimetables": [], "notificationTypes": {"systemStatus": true}})
        );
        assert!(
            stored.get("watchedKeys").is_none(),
            "as in Node, no index for a new document here"
        );

        // only a literal true switches it on
        call(
            &app,
            "POST",
            "/update-global-preferences",
            Some(&a),
            Some(json!({"userId": A, "notificationTypes": {"systemStatus": "yes"}})),
        )
        .await;
        assert_eq!(
            doc(&t, &format!("users/{A}")).await.expect("exists")["preferences"]["notificationTypes"]
                ["systemStatus"],
            json!(false)
        );
    }

    // ---- GET /preferences/{userId} ----

    #[tokio::test]
    async fn preferences_are_read_only_for_the_owner() {
        let t = test_state(&[]);
        let (a, b) = (sign_in(&t, A), sign_in(&t, B));
        let app = app(&t);
        t.store
            .set(
                &format!("users/{A}"),
                json!({"tokens": ["fcm-1"], "preferences": {"watchedTimetables": [{"type": "Class", "id": "ZL", "scheduleType": "Actual"}]}}),
            )
            .await
            .expect("seed");
        let r = call(&app, "GET", &format!("/preferences/{A}"), None, None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
        let r = call(&app, "GET", &format!("/preferences/{A}"), Some(&b), None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        let r = call(&app, "GET", "/preferences/anon-nope", Some(&a), None).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);

        let r = call(&app, "GET", &format!("/preferences/{A}"), Some(&a), None).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(
            r.body,
            json!({
                "watchedTimetables": [{"type": "Class", "id": "ZL", "scheduleType": "Actual"}],
                "hasTokens": true,
                // no flag stored: enabled because a token is stored
                "notificationsEnabled": true,
                "notificationTypes": {"systemStatus": false},
            })
        );
        // a user without a document gets the defaults, nothing is created
        let r = call(&app, "GET", &format!("/preferences/{B}"), Some(&b), None).await;
        assert_eq!(
            r.body,
            json!({"watchedTimetables": [], "hasTokens": false, "notificationsEnabled": false, "notificationTypes": {"systemStatus": false}})
        );
        assert_eq!(doc(&t, &format!("users/{B}")).await, None);
    }

    #[tokio::test]
    async fn preferences_respect_an_explicit_flag() {
        let t = test_state(&[]);
        let a = sign_in(&t, A);
        t.store
            .set(&format!("users/{A}"), json!({"tokens": ["fcm-1"], "notificationsEnabled": false, "preferences": {"notificationTypes": {"systemStatus": true}}}))
            .await
            .expect("seed");
        let r = call(
            &app(&t),
            "GET",
            &format!("/preferences/{A}"),
            Some(&a),
            None,
        )
        .await;
        assert_eq!(r.body["notificationsEnabled"], json!(false));
        assert_eq!(r.body["hasTokens"], json!(true));
        assert_eq!(r.body["notificationTypes"]["systemStatus"], json!(true));
    }

    // ---- /process-changes ----

    #[tokio::test]
    async fn process_changes_needs_the_cron_secret() {
        let t = test_state(&[("CRON_SECRET", "test-secret")]);
        let app = app(&t);
        let r = call(&app, "POST", "/process-changes", None, Some(json!({}))).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
        assert_eq!(r.body, json!({"error": "Unauthorized"}));
        let wrong = call_from(
            &app,
            "POST",
            "/process-changes",
            Some("nope"),
            Some(json!({})),
            None,
            &[],
        )
        .await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
        let ok = call_from(
            &app,
            "POST",
            "/process-changes",
            Some("test-secret"),
            Some(json!({})),
            None,
            &[],
        )
        .await;
        assert_eq!(ok.status, StatusCode::OK);
        assert_eq!(
            ok.body,
            json!({"message": "Processing started in background", "status": "running"})
        );
    }

    // ---- other methods ----

    #[tokio::test]
    async fn other_methods_get_express_404_page() {
        let t = test_state(&[]);
        let r = call(&app(&t), "GET", "/subscribe", None, None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert!(
            r.body
                .as_str()
                .is_some_and(|page| page.contains("Cannot GET /subscribe"))
        );
        assert_eq!(r.headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    }

    // ---- writes per signed-in user ----

    #[tokio::test]
    async fn writes_are_limited_per_user_and_reads_are_not() {
        let t = test_state(&[]);
        let (d, e) = (sign_in(&t, D), sign_in(&t, E));
        let app = app(&t);
        for i in 0..60 {
            let r = call(
                &app,
                "POST",
                "/update-global-preferences",
                Some(&d),
                Some(json!({"userId": D, "notificationTypes": {"systemStatus": i % 2 == 0}})),
            )
            .await;
            assert_eq!(r.status, StatusCode::OK, "write {}", i + 1);
        }
        let limited = call(
            &app,
            "POST",
            "/update-global-preferences",
            Some(&d),
            Some(json!({"userId": D, "notificationTypes": {"systemStatus": true}})),
        )
        .await;
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        let retry: i64 = limited.headers[header::RETRY_AFTER]
            .to_str()
            .expect("ascii")
            .parse()
            .expect("number");
        assert!(retry > 0 && retry <= 600, "Retry-After {retry}");
        assert_eq!(limited.body["retryAfterSec"], json!(retry));
        assert_eq!(
            limited.body["error"],
            "Příliš mnoho změn nastavení upozornění, zkuste to později."
        );
        for (uri, body) in [
            ("/subscribe", json!({"userId": D, "token": "fcm-d"})),
            ("/unsubscribe", json!({"userId": D})),
            (
                "/update-preferences",
                json!({"userId": D, "watchedTimetables": []}),
            ),
        ] {
            let r = call(&app, "POST", uri, Some(&d), Some(body)).await;
            assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{uri}");
        }
        assert_eq!(
            doc(&t, &format!("users/{D}")).await.expect("exists")["tokens"],
            json!([]),
            "the refused subscribe stored nothing"
        );
        let read = call(&app, "GET", &format!("/preferences/{D}"), Some(&d), None).await;
        assert_eq!(read.status, StatusCode::OK, "reading is not limited");
        let other = call(
            &app,
            "POST",
            "/update-global-preferences",
            Some(&e),
            Some(json!({"userId": E, "notificationTypes": {"systemStatus": true}})),
        )
        .await;
        assert_eq!(other.status, StatusCode::OK, "another user");
    }

    // ---- new users per client address ----

    /// The three user routes of the rotation that can create `users/{uid}`.
    fn create_request(i: usize, uid: &str) -> (&'static str, Value) {
        match i % 3 {
            0 => (
                "/subscribe",
                json!({"userId": uid, "token": format!("fcm-{uid}")}),
            ),
            1 => (
                "/update-preferences",
                json!({"userId": uid, "watchedTimetables": []}),
            ),
            _ => (
                "/update-global-preferences",
                json!({"userId": uid, "notificationTypes": {"systemStatus": true}}),
            ),
        }
    }

    async fn create_from(t: &TestState, app: &Router, ip: &str, n: u32, i: usize) -> Reply {
        let uid = new_uid(n);
        let token = sign_in(t, &uid);
        let (uri, body) = create_request(i, &uid);
        call_from(
            app,
            "POST",
            uri,
            Some(&token),
            Some(body),
            None,
            &[("x-real-ip", ip)],
        )
        .await
    }

    #[tokio::test]
    async fn sixty_new_users_per_address_then_429_and_existing_users_keep_writing() {
        let t = test_state(&[("TRUST_PROXY", "1")]);
        let app = app(&t);
        let ip = "198.51.100.20";
        for i in 0..60usize {
            let r = create_from(&t, &app, ip, 1000 + i as u32, i).await;
            assert_eq!(r.status, StatusCode::OK, "new user {}", i + 1);
            assert!(
                doc(&t, &format!("users/{}", new_uid(1000 + i as u32)))
                    .await
                    .is_some()
            );
        }
        for i in 0..3usize {
            let uid = new_uid(2000 + i as u32);
            let r = create_from(&t, &app, ip, 2000 + i as u32, i).await;
            assert_eq!(
                r.status,
                StatusCode::TOO_MANY_REQUESTS,
                "{}",
                create_request(i, &uid).0
            );
            let retry: i64 = r.headers[header::RETRY_AFTER]
                .to_str()
                .expect("ascii")
                .parse()
                .expect("number");
            assert!(retry > 0 && retry <= 600, "Retry-After {retry}");
            assert_eq!(
                r.body,
                json!({"error": "Příliš mnoho nových uživatelů z této sítě, zkuste to později.", "retryAfterSec": retry})
            );
            assert_eq!(
                doc(&t, &format!("users/{uid}")).await,
                None,
                "nothing created"
            );
        }

        // Existing users of the same network keep writing.
        let existing = new_uid(1000);
        let token = sign_in(&t, &existing);
        for i in 0..3 {
            let (uri, body) = create_request(i, &existing);
            let r = call_from(
                &app,
                "POST",
                uri,
                Some(&token),
                Some(body),
                None,
                &[("x-real-ip", ip)],
            )
            .await;
            assert_eq!(r.status, StatusCode::OK, "existing user: {uri}");
        }
        // Reads and writes that create nothing are not limited.
        let fresh = new_uid(2100);
        let fresh_token = sign_in(&t, &fresh);
        let hdr = [("x-real-ip", ip)];
        let read = call_from(
            &app,
            "GET",
            &format!("/preferences/{fresh}"),
            Some(&fresh_token),
            None,
            None,
            &hdr,
        )
        .await;
        assert_eq!(read.status, StatusCode::OK);
        let unsub = call_from(
            &app,
            "POST",
            "/unsubscribe",
            Some(&fresh_token),
            Some(json!({"userId": fresh})),
            None,
            &hdr,
        )
        .await;
        assert_eq!(unsub.status, StatusCode::OK);
        assert_eq!(doc(&t, &format!("users/{fresh}")).await, None);
        // Another network is not affected.
        let other = create_from(&t, &app, "203.0.113.20", 2200, 0).await;
        assert_eq!(other.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn ipv6_is_counted_per_slash_64() {
        let t = test_state(&[("TRUST_PROXY", "1")]);
        let app = app(&t);
        for i in 0..60usize {
            let r = create_from(&t, &app, "2001:db8:aa:bb::1", 3000 + i as u32, i).await;
            assert_eq!(r.status, StatusCode::OK);
        }
        assert_eq!(
            create_from(&t, &app, "2001:db8:aa:bb:ffff:1:2:3", 3100, 0)
                .await
                .status,
            StatusCode::TOO_MANY_REQUESTS,
            "same /64"
        );
        assert_eq!(
            create_from(&t, &app, "2001:db8:aa:cc::1", 3101, 0)
                .await
                .status,
            StatusCode::OK,
            "other /64"
        );
    }

    #[tokio::test]
    async fn behind_cloudflare_each_visitor_has_a_limit_and_a_forged_header_does_not_help() {
        let t = test_state(&[("TRUST_PROXY", "cloudflare")]);
        let app = app(&t);
        // nginx on the same machine reports the Cloudflare node in X-Real-IP
        let edge = "162.158.10.1";
        for i in 0..60u32 {
            let uid = new_uid(4000 + i);
            let token = sign_in(&t, &uid);
            let (uri, body) = create_request(0, &uid);
            let r = call_from(
                &app,
                "POST",
                uri,
                Some(&token),
                Some(body),
                Some("127.0.0.1"),
                &[("x-real-ip", edge), ("cf-connecting-ip", "198.51.100.40")],
            )
            .await;
            assert_eq!(r.status, StatusCode::OK, "new user {}", i + 1);
        }
        let uid = new_uid(4100);
        let token = sign_in(&t, &uid);
        let (uri, body) = create_request(0, &uid);
        let forwarded = format!("198.51.100.40, {edge}");
        let headers = [
            ("x-real-ip", edge),
            ("cf-connecting-ip", "198.51.100.40"),
            ("x-forwarded-for", forwarded.as_str()),
        ];
        let r = call_from(
            &app,
            "POST",
            uri,
            Some(&token),
            Some(body),
            Some("127.0.0.1"),
            &headers,
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::TOO_MANY_REQUESTS,
            "the visitor reached the limit"
        );
        let uid = new_uid(4101);
        let token = sign_in(&t, &uid);
        let (uri, body) = create_request(0, &uid);
        let r = call_from(
            &app,
            "POST",
            uri,
            Some(&token),
            Some(body),
            Some("127.0.0.1"),
            &[("x-real-ip", edge), ("cf-connecting-ip", "198.51.100.41")],
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "another visitor behind the same Cloudflare node"
        );

        // Straight to the server's address: a new forged CF-Connecting-IP per request does not help.
        for i in 0..60u32 {
            let uid = new_uid(4200 + i);
            let token = sign_in(&t, &uid);
            let (uri, body) = create_request(0, &uid);
            let forged = format!("198.51.100.{}", 100 + i % 100);
            let r = call_from(
                &app,
                "POST",
                uri,
                Some(&token),
                Some(body),
                Some("203.0.113.50"),
                &[("cf-connecting-ip", forged.as_str())],
            )
            .await;
            assert_eq!(r.status, StatusCode::OK);
        }
        let uid = new_uid(4300);
        let token = sign_in(&t, &uid);
        let (uri, body) = create_request(0, &uid);
        let r = call_from(
            &app,
            "POST",
            uri,
            Some(&token),
            Some(body),
            Some("203.0.113.50"),
            &[("cf-connecting-ip", "198.51.100.7")],
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::TOO_MANY_REQUESTS,
            "counted as 203.0.113.50"
        );
    }

    /// The checks of a body userId that is not the signed-in user's, and a missing token.
    #[tokio::test]
    async fn the_body_user_is_checked_before_anything_is_written() {
        let t = test_state(&[]);
        let a = sign_in(&t, A);
        let r = call(
            &app(&t),
            "POST",
            "/update-preferences",
            Some(&a),
            Some(json!({"userId": "anon-nope", "watchedTimetables": []})),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.body, json!({"error": "Invalid userId format"}));
        assert_eq!(doc(&t, &format!("users/{A}")).await, None);
    }

    // ---- the FCM dry run of /subscribe (test/routes.test.js) ----

    /// `Messaging` whose dry run answers `outcome`; records the dry-run messages.
    struct DryRunAnswers {
        outcome: std::sync::Mutex<SendOutcome>,
        checked: std::sync::Mutex<Vec<Value>>,
    }

    #[async_trait::async_trait]
    impl Messaging for DryRunAnswers {
        async fn send(&self, _message: Value) -> SendOutcome {
            panic!("a subscription never delivers a message")
        }
        async fn dry_run(&self, message: Value) -> SendOutcome {
            self.checked.lock().unwrap().push(message);
            self.outcome.lock().unwrap().clone()
        }
    }

    fn with_dry_run(t: &mut TestState, outcome: SendOutcome) -> Arc<DryRunAnswers> {
        let messaging = Arc::new(DryRunAnswers { outcome: std::sync::Mutex::new(outcome), checked: Default::default() });
        t.state.messaging = messaging.clone();
        messaging
    }

    /// Log lines written while the guard lives.
    #[derive(Clone, Default)]
    struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Logs {
        fn capture(&self) -> tracing::subscriber::DefaultGuard {
            let sink = self.clone();
            let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(move || sink.clone()).finish();
            tracing::subscriber::set_default(subscriber)
        }
        fn lines(&self) -> Vec<String> {
            String::from_utf8_lossy(&self.0.lock().unwrap()).lines().map(str::to_string).collect()
        }
    }

    #[tokio::test]
    async fn subscribe_checks_the_token_with_an_fcm_dry_run_and_stores_nothing_it_rejects() {
        let t = test_state(&[]);
        let c = sign_in(&t, C);
        let r = call(&app(&t), "POST", "/subscribe", Some(&c), Some(json!({"userId": C, "token": "fcm-c"}))).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(*t.messaging.dry_runs.lock().unwrap(), vec![json!({"token": "fcm-c", "data": {}})], "dry run");
        assert!(t.messaging.sent.lock().unwrap().is_empty(), "nothing is delivered");

        let mut t = t;
        for code in REJECTED_TOKEN_ERRORS {
            let outcome = if code == "messaging/invalid-argument" {
                SendOutcome::Failed { code: code.to_string(), message: format!("synthetic {code}") }
            } else {
                SendOutcome::InvalidToken(code.to_string())
            };
            with_dry_run(&mut t, outcome);
            let r = call(&app(&t), "POST", "/subscribe", Some(&c), Some(json!({"userId": C, "token": "x".repeat(4096)}))).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{code}");
            assert_eq!(r.body, json!({"error": "FCM rejected the token"}));
            assert_eq!(doc(&t, &format!("users/{C}")).await.unwrap()["tokens"], json!(["fcm-c"]), "{code}: the stored token stays");
        }
    }

    #[tokio::test]
    async fn subscribe_accepts_the_token_when_fcm_cannot_check_it_and_logs_no_token() {
        let mut t = test_state(&[]);
        let c = sign_in(&t, C);
        let logs = Logs::default();
        let _guard = logs.capture();
        let failures = [
            SendOutcome::Failed { code: "messaging/internal-error".into(), message: "synthetic".into() },
            SendOutcome::Failed { code: "messaging/server-unavailable".into(), message: "synthetic".into() },
            SendOutcome::Failed { code: String::new(), message: "getaddrinfo ENOTFOUND fcm.googleapis.com for fcm-c2".into() },
            SendOutcome::Failed { code: String::new(), message: String::new() },
        ];
        for failure in failures {
            with_dry_run(&mut t, failure.clone());
            let r = call(&app(&t), "POST", "/subscribe", Some(&c), Some(json!({"userId": C, "token": "fcm-c2"}))).await;
            assert_eq!(r.status, StatusCode::OK, "{failure:?}");
            assert_eq!(doc(&t, &format!("users/{C}")).await.unwrap()["tokens"], json!(["fcm-c2"]));
        }
        let warnings: Vec<String> = logs.lines().into_iter().filter(|l| l.contains("FCM token check unavailable")).collect();
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(warnings[0].contains("(messaging/internal-error) - token accepted"), "{}", warnings[0]);
        assert!(warnings[2].contains("(getaddrinfo ENOTFOUND fcm.googleapis.com for <token>)"), "{}", warnings[2]);
        assert!(warnings[3].contains("(unknown error)"), "{}", warnings[3]);
        assert!(logs.lines().iter().all(|l| !l.contains("fcm-c2")), "the log does not contain the token");
    }

    #[tokio::test]
    async fn a_refused_new_user_costs_no_fcm_call() {
        let t = test_state(&[("NEW_USERS_PER_IP_LIMIT", "1")]);
        let first = new_uid(1);
        let second = new_uid(2);
        for (uid, status) in [(&first, StatusCode::OK), (&second, StatusCode::TOO_MANY_REQUESTS)] {
            let token = sign_in(&t, uid);
            let r = call_from(&app(&t), "POST", "/subscribe", Some(&token), Some(json!({"userId": uid, "token": "fcm-new"})), Some("203.0.113.9"), &[]).await;
            assert_eq!(r.status, status, "{uid}");
        }
        assert_eq!(t.messaging.dry_runs.lock().unwrap().len(), 1, "only the admitted user was checked");
    }

    // Not ported from test/routes.test.js:
    // - "subscribe: když dotaz na ostatní držitele tokenu selže ...": MemoryStore cannot fail a
    //   query (tests/api_users.rs covers it with a store that fails the lookup).
}

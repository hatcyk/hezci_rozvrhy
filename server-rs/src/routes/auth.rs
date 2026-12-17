//! Port of routes/auth.js (contract S1): `POST /api/auth`, mounted under `/api` by the caller.
//!
//! - `anon-<uuid>` + ID token of that uid      → a new custom token for it
//! - `anonymous-<ms>` + ID token of that uid   → one-time move of users/{legacy}
//!   to a new ID (see [`migrate_legacy_user`])
//! - anything else: no ID, unknown format, or an ID the caller cannot prove
//!   → a fresh, empty `anon-<uuid>`
//!
//! The user id always comes from the verified token or from a new id; the
//! requested id is only compared with the token's uid, never trusted.
//! Custom tokens come from the [`CustomTokens`](crate::ports::CustomTokens) port.
use crate::auth_middleware::{authenticate, is_legacy_user_id, is_valid_user_id, new_user_id};
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use crate::store::{Precondition, Write};
use axum::body::{Body, to_bytes};
use axum::extract::{OriginalUri, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

/// userMigrations/{legacyId} = { migratedTo, migratedAt, authTime, moved }: which new ID a
/// legacy one became. Server-only (the deny-all rule in firestore.rules).
const MIGRATIONS_COLLECTION: &str = "userMigrations";
/// Attempts of one migration in all (`runTransaction` in Node); losing all is an error answer.
const MIGRATION_ATTEMPTS: usize = crate::store::CONTENTION_ATTEMPTS;
/// `express.json({ limit: '50kb' })` of routes/index.js, which reads the body before the route.
const JSON_BODY_LIMIT: usize = 50 * 1024;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/auth", post(post_auth))
        // Express (non-strict routing) also matches a trailing slash
        .route("/auth/", post(post_auth))
        // Express answers other methods on this path with its 404 page, not 405.
        .method_not_allowed_fallback(not_found)
}

/// Result of [`migrate_legacy_user`].
#[derive(Debug, Clone, PartialEq)]
struct MigrationOutcome {
    user_id: String,
    moved: bool,
    repeated: bool,
}

/// Move users/{legacyId} to users/{newId} in one transaction (copy + delete +
/// migration record), so a crash cannot leave the settings in both places or in neither.
///
/// The transaction is `get_doc` of every document it depends on (the record and the legacy
/// settings), then one `commit` with a precondition on each of them: if a concurrent request
/// changed either in between, nothing is written and the attempt starts again from the reads.
///
/// Repeatable: when the response of the first call is lost, the browser still holds the
/// legacy ID and asks again. The recorded ID is handed out again, but only to the very
/// Firebase session that did the migration (same `auth_time`). Another session of the
/// legacy uid gets a fresh empty identity.
///
/// Device tokens are NOT moved: the owner's browser registers its token again.
async fn migrate_legacy_user(
    state: &AppState,
    legacy_id: &str,
    new_id: &str,
    auth_time: Option<i64>,
) -> AppResult<MigrationOutcome> {
    let store = state.store.as_ref();
    let legacy_path = format!("users/{legacy_id}");
    let new_path = format!("users/{new_id}");
    let record_path = format!("{MIGRATIONS_COLLECTION}/{legacy_id}");

    // One attempt = the body of runTransaction: read, decide, commit.
    for attempt in 0..MIGRATION_ATTEMPTS {
        if attempt > 0 {
            crate::store::contention_backoff(attempt).await;
        }
        let record = store.get_doc(&record_path).await?;
        let legacy = store.get_doc(&legacy_path).await?;

        if let Some(record) = record {
            let repeated_id = record
                .data
                .get("migratedTo")
                .and_then(Value::as_str)
                .filter(|id| is_valid_user_id(id))
                .filter(|_| auth_time.is_some() && record.data.get("authTime").and_then(Value::as_i64) == auth_time)
                .map(str::to_string);
            return Ok(match repeated_id {
                Some(user_id) => MigrationOutcome { user_id, moved: false, repeated: true },
                None => MigrationOutcome { user_id: new_id.to_string(), moved: false, repeated: false },
            });
        }

        let moved = legacy.is_some();
        let now = state.clock.now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        let mut writes = Vec::new();
        if let Some(legacy_doc) = &legacy {
            writes.push(Write::Create {
                path: new_path.clone(),
                data: migrated_settings(&legacy_doc.data, legacy_id, &now),
            });
            writes.push(Write::Delete { path: legacy_path.clone() });
        }
        writes.push(Write::Create {
            path: record_path.clone(),
            data: json!({
                "migratedTo": new_id,
                "migratedAt": now,
                "authTime": auth_time,
                "moved": moved,
            }),
        });
        // `None` = must still not exist.
        let preconditions = vec![
            Precondition { path: record_path.clone(), version: None },
            Precondition { path: legacy_path.clone(), version: legacy.as_ref().map(|d| d.version.clone()) },
        ];
        if store.commit(writes, preconditions).await? {
            return Ok(MigrationOutcome { user_id: new_id.to_string(), moved, repeated: false });
        }
    }
    Err(AppError::Store(format!("migration of {legacy_id} lost the race {MIGRATION_ATTEMPTS} times")))
}

/// The document written under the new ID: the old settings without device tokens.
fn migrated_settings(legacy: &Value, legacy_id: &str, now: &str) -> Value {
    let mut settings = legacy.as_object().cloned().unwrap_or_default();
    let tokens = settings.remove("tokens");
    // 1.x had no such flag: "has a token" meant "notifications on".
    let notifications = settings
        .get("notificationsEnabled")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!(matches!(&tokens, Some(Value::Array(list)) if !list.is_empty())));
    settings.insert("tokens".to_string(), json!([]));
    settings.insert("notificationsEnabled".to_string(), notifications);
    settings.insert("migratedFrom".to_string(), json!(legacy_id));
    settings.insert("migratedAt".to_string(), json!(now));
    settings.insert("lastUpdated".to_string(), json!(now));
    Value::Object(settings)
}

/// Whether `express.json()` (type-is `application/json`) parses this request's body.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// `req.body.userId` if it is a string, as the app-wide `express.json({ limit: '50kb' })`
/// leaves it. Only `application/json` bodies are read, and an empty one names no user. Like
/// body-parser, the bytes are decoded as UTF-8 with replacement characters and without a
/// byte order mark, and strict mode accepts only an object or an array. A body over the limit
/// (413) or one that does not parse (400) never reaches the route in Node: the answer is
/// Express' default error page.
async fn requested_user_id(headers: &HeaderMap, body: Body) -> Result<Option<String>, Response> {
    if !is_json(headers) {
        return Ok(None);
    }
    let bytes = to_bytes(body, JSON_BODY_LIMIT)
        .await
        .map_err(|_| express_error_page(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large"))?;
    let decoded = String::from_utf8_lossy(&bytes);
    let text = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
    if text.is_empty() {
        return Ok(None);
    }
    let first = text.trim_start_matches([' ', '\t', '\n', '\r']).chars().next();
    if !matches!(first, Some('{' | '[')) {
        return Err(express_error_page(StatusCode::BAD_REQUEST, "Bad Request"));
    }
    match serde_json::from_str::<Value>(text) {
        Ok(parsed) => Ok(parsed.get("userId").and_then(Value::as_str).map(str::to_string)),
        Err(_) => Err(express_error_page(StatusCode::BAD_REQUEST, "Bad Request")),
    }
}

async fn post_auth(State(state): State<AppState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let requested = match requested_user_id(&parts.headers, body).await {
        Ok(requested) => requested,
        Err(response) => return response,
    };
    match issue_identity(&state, &parts.headers, requested).await {
        Ok(response_body) => json_response(StatusCode::OK, response_body),
        Err(e) => {
            tracing::error!("Auth error: {e}");
            json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "Failed to generate auth token" }))
        }
    }
}

/// The response body `{ token, userId [, migratedFrom] }`.
async fn issue_identity(state: &AppState, headers: &HeaderMap, requested: Option<String>) -> AppResult<Value> {
    let known_format = requested.as_deref().is_some_and(|id| is_valid_user_id(id) || is_legacy_user_id(id));
    // An invalid or expired token is not an error here: the caller just proves nothing.
    let session = if known_format { authenticate(state, headers).await.ok() } else { None };
    // The caller owns the requested id only if its verified token is for exactly that uid.
    // From here on the id is the token's uid, never the text of the request.
    let owned = session.filter(|session| requested.as_deref() == Some(session.uid.as_str()));

    let mut migrated_from = None;
    let user_id = match owned {
        Some(session) if is_valid_user_id(&session.uid) => session.uid,
        Some(session) if is_legacy_user_id(&session.uid) => {
            let legacy = session.uid;
            let result = migrate_legacy_user(state, &legacy, &new_user_id(), session.token.auth_time).await?;
            let how = if result.repeated {
                "repeated request"
            } else if result.moved {
                "settings moved"
            } else {
                "no stored settings"
            };
            tracing::info!("🔁 Legacy user {legacy} → {} ({how})", result.user_id);
            migrated_from = Some(legacy);
            result.user_id
        }
        _ => new_user_id(),
    };

    let token = state.custom_tokens.create_custom_token(&user_id).await?;
    Ok(match migrated_from {
        Some(legacy) => json!({ "token": token, "userId": user_id, "migratedFrom": legacy }),
        None => json!({ "token": token, "userId": user_id }),
    })
}

/// JSON response with the Express `res.json()` content type.
fn json_response(status: StatusCode, body: Value) -> Response {
    let mut res = (status, Json(body)).into_response();
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    res
}

/// Express' 404 for a method this path has no route for.
async fn not_found(method: Method, OriginalUri(uri): OriginalUri) -> Response {
    express_error_page(StatusCode::NOT_FOUND, &format!("Cannot {method} {uri}"))
}

/// Error page of Express' default handler (finalhandler, production form).
fn express_error_page(status: StatusCode, message: &str) -> Response {
    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>{}</pre>\n</body>\n</html>\n",
        escape_html(message)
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

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ports::VerifiedToken;
    use crate::state::TestState;
    use crate::store::{Doc, MemoryStore, Query, Store};
    use async_trait::async_trait;
    use axum::http::Request as HttpRequest;
    use chrono::{DateTime, TimeZone, Utc};
    use http_body_util::BodyExt;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    const LEGACY: &str = "anonymous-1733212345678";
    const A: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
    const B: &str = "anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70";
    const FAILED: &str = r#"{"error":"Failed to generate auth token"}"#;

    fn test_state() -> TestState {
        let now: DateTime<Utc> = Utc.with_ymd_and_hms(2026, 12, 17, 8, 0, 0).unwrap();
        TestState::new(Config::default(), now)
    }

    /// Registers `uid` as the signed-in session behind a token and returns the header value.
    fn session(t: &TestState, uid: &str, auth_time: Option<i64>) -> String {
        let token = format!("tok-{uid}-{}", auth_time.unwrap_or(0));
        t.verifier.allow_token(
            &token,
            VerifiedToken {
                uid: uid.to_string(),
                auth_time,
                sign_in_provider: Some("anonymous".into()),
                claims: Value::Null,
            },
        );
        format!("Bearer {token}")
    }

    /// Any request to the auth router: (status, content type, body text).
    async fn send(
        state: &AppState,
        method: &str,
        uri: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
        authorization: Option<&str>,
    ) -> (StatusCode, Option<String>, String) {
        let app = router().with_state(state.clone());
        let mut req = HttpRequest::builder().method(method).uri(uri);
        if let Some(value) = content_type {
            req = req.header(header::CONTENT_TYPE, value);
        }
        if let Some(value) = authorization {
            req = req.header(header::AUTHORIZATION, value);
        }
        let res = app.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
        let status = res.status();
        let ct = res.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(String::from);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, ct, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// POST /auth with a JSON body and an optional Authorization header.
    async fn post_json(state: &AppState, body: &str, authorization: Option<&str>) -> (StatusCode, Value) {
        let (status, _, text) =
            send(state, "POST", "/auth", Some("application/json"), body.as_bytes().to_vec(), authorization).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn express_page(message: &str) -> String {
        format!("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>{message}</pre>\n</body>\n</html>\n")
    }

    fn assert_custom_token(token: &Value, uid: &str) {
        assert_eq!(token.as_str(), Some(format!("custom-token-for-{uid}").as_str()));
    }

    fn assert_fresh_id(body: &Value) -> String {
        let user_id = body["userId"].as_str().expect("userId").to_string();
        assert!(is_valid_user_id(&user_id), "fresh id {user_id}");
        assert_custom_token(&body["token"], &user_id);
        assert!(body.get("migratedFrom").is_none());
        user_id
    }

    async fn users_with_migrated_from(t: &TestState, legacy: &str) -> usize {
        t.store.dump().iter().filter(|(path, data)| path.starts_with("users/") && data["migratedFrom"] == legacy).count()
    }

    #[tokio::test]
    async fn without_body_a_new_identity_and_its_token() {
        let t = test_state();
        let (status, body) = post_json(&t.state, "{}", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_fresh_id(&body);
        assert_eq!(body.as_object().unwrap().len(), 2, "only token and userId");
    }

    #[tokio::test]
    async fn content_type_and_body_follow_express_json() {
        let t = test_state();
        let auth = session(&t, A, Some(1762500000));
        let own = format!(r#"{{"userId":"{A}"}}"#);
        // Not a JSON content type: the body is not read, as Express does.
        let (_, _, text) = send(&t.state, "POST", "/auth", Some("text/plain"), own.clone().into_bytes(), Some(&auth)).await;
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(body["userId"], A);
        // Media type case and parameters do not matter.
        let (_, _, text) = send(&t.state, "POST", "/auth", Some("Application/JSON; charset=utf-8"), own.clone().into_bytes(), Some(&auth)).await;
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["userId"], A);
        // An empty body names no user.
        assert_eq!(post_json(&t.state, "", None).await.0, StatusCode::OK);
        // iconv-lite drops a byte order mark before JSON.parse.
        let (status, body) = post_json(&t.state, &format!("\u{FEFF}{own}"), Some(&auth)).await;
        assert_eq!((status, body["userId"].as_str()), (StatusCode::OK, Some(A)));
        // Invalid UTF-8 becomes U+FFFD, it is not a parse error.
        let mut lossy = br#"{"userId":"anon-"#.to_vec();
        lossy.extend_from_slice(&[0xff, b'"', b'}']);
        let (status, _, text) = send(&t.state, "POST", "/auth", Some("application/json"), lossy, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_fresh_id(&serde_json::from_str(&text).unwrap());
    }

    #[tokio::test]
    async fn unparsable_json_is_the_express_400_page() {
        // routes/auth.js never runs: body-parser fails and Express answers with its error page.
        let t = test_state();
        for raw in ["{not json", "\"text\"", "5", "null", "true", "  ", "\t\r\n", "{\"userId\":", "\u{FEFF}  x"] {
            let (status, ct, text) = send(&t.state, "POST", "/auth", Some("application/json"), raw.as_bytes().to_vec(), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{raw:?}");
            assert_eq!(ct.as_deref(), Some("text/html; charset=utf-8"), "{raw:?}");
            assert_eq!(text, express_page("Bad Request"), "{raw:?}");
        }
        assert!(t.custom_tokens.issued.lock().unwrap().is_empty(), "no token for a rejected body");
    }

    #[tokio::test]
    async fn json_body_over_50kb_is_the_express_413_page() {
        let t = test_state();
        let auth = session(&t, A, Some(1762500000));
        let with_pad = |total: usize| {
            let head = format!(r#"{{"userId":"{A}","pad":""#);
            format!("{head}{}\"}}", "x".repeat(total - head.len() - 2))
        };
        let exact = with_pad(JSON_BODY_LIMIT);
        assert_eq!(exact.len(), 51_200);
        let (status, body) = post_json(&t.state, &exact, Some(&auth)).await;
        assert_eq!((status, body["userId"].as_str()), (StatusCode::OK, Some(A)), "50 kb is still accepted");

        let (status, ct, text) = send(&t.state, "POST", "/auth", Some("application/json"), with_pad(JSON_BODY_LIMIT + 1).into_bytes(), Some(&auth)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(ct.as_deref(), Some("text/html; charset=utf-8"));
        assert_eq!(text, express_page("Payload Too Large"));

        // A body Express does not parse is not read, whatever its size.
        let (status, _, _) = send(&t.state, "POST", "/auth", Some("text/plain"), vec![b'x'; 200 * 1024], None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn other_methods_are_the_express_404_page() {
        let t = test_state();
        for (method, uri) in [("GET", "/auth"), ("PUT", "/auth/"), ("DELETE", "/auth?a=1&b=2")] {
            let (status, ct, text) = send(&t.state, method, uri, None, Vec::new(), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
            assert_eq!(ct.as_deref(), Some("text/html; charset=utf-8"));
            let shown = uri.replace('&', "&amp;");
            assert_eq!(text, express_page(&format!("Cannot {method} {shown}")));
        }
    }

    #[tokio::test]
    async fn own_anon_id_with_its_token_gets_a_token_for_it() {
        let t = test_state();
        let auth = session(&t, A, Some(1762500000));
        let (status, body) = post_json(&t.state, &format!(r#"{{"userId":"{A}"}}"#), Some(&auth)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["userId"], A);
        assert_custom_token(&body["token"], A);
        assert!(body.get("migratedFrom").is_none());
        // trailing slash, as Express' non-strict routing
        let (_, _, text) = send(&t.state, "POST", "/auth/", Some("application/json"), format!(r#"{{"userId":"{A}"}}"#).into_bytes(), Some(&auth)).await;
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["userId"], A);
    }

    #[tokio::test]
    async fn knowing_a_foreign_anon_id_is_not_enough() {
        let t = test_state();
        let b_auth = session(&t, B, None);
        let forged = "Bearer forged".to_string();
        for auth in [None, Some(b_auth.as_str()), Some(forged.as_str()), Some("Basic x")] {
            let (status, body) = post_json(&t.state, &format!(r#"{{"userId":"{A}"}}"#), auth).await;
            assert_eq!(status, StatusCode::OK);
            let user_id = assert_fresh_id(&body);
            assert_ne!(user_id, A);
        }
        // The custom token port was never asked to sign for the requested id.
        assert!(!t.custom_tokens.issued.lock().unwrap().iter().any(|uid| uid == A));
    }

    #[tokio::test]
    async fn arbitrary_user_ids_in_the_body_are_never_signed() {
        let t = test_state();
        // A verified token for a non-anon uid does not help either.
        let admin = session(&t, "admin", Some(1762500000));
        for body in [r#"{"userId":"admin"}"#, r#"{"userId":"anon-x"}"#, r#"{"userId":"users/../x"}"#, r#"{"userId":42}"#, r#"{"userId":{"a":1}}"#, r#"[{"userId":"admin"}]"#] {
            for auth in [None, Some(admin.as_str())] {
                let (status, response) = post_json(&t.state, body, auth).await;
                assert_eq!(status, StatusCode::OK);
                assert_fresh_id(&response);
            }
        }
        assert!(t.custom_tokens.issued.lock().unwrap().iter().all(|uid| is_valid_user_id(uid)));
    }

    #[tokio::test]
    async fn guessed_legacy_id_without_its_owner_moves_nothing() {
        let t = test_state();
        t.store.set(&format!("users/{LEGACY}"), json!({ "tokens": ["fcm-1"], "preferences": { "watchedTimetables": [] } })).await.unwrap();
        let a_auth = session(&t, A, None);
        // A session of a neighbouring legacy id (guessable timestamps) proves nothing either.
        let neighbour = session(&t, "anonymous-1733212345679", Some(1762500000));
        let body_text = format!(r#"{{"userId":"{LEGACY}"}}"#);
        for auth in [None, Some(a_auth.as_str()), Some(neighbour.as_str()), Some("Bearer forged")] {
            let (status, body) = post_json(&t.state, &body_text, auth).await;
            assert_eq!(status, StatusCode::OK);
            let user_id = assert_fresh_id(&body);
            assert!(t.store.get(&format!("users/{user_id}")).await.unwrap().is_none(), "new identity is empty");
        }
        // The owner's session is the only one that may migrate; here it is not presented.
        assert_eq!(t.store.get(&format!("users/{LEGACY}")).await.unwrap().unwrap()["tokens"], json!(["fcm-1"]));
        assert!(t.store.get(&format!("userMigrations/{LEGACY}")).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn legacy_id_with_its_session_moves_settings_but_not_device_tokens() {
        let t = test_state();
        t.store.set(&format!("users/{LEGACY}"), json!({
            "tokens": ["fcm-1"],
            "preferences": { "watchedTimetables": [{ "type": "Class", "id": "ZL", "scheduleType": "Actual" }] },
        })).await.unwrap();
        let auth = session(&t, LEGACY, Some(1762500000));
        let (status, body) = post_json(&t.state, &format!(r#"{{"userId":"{LEGACY}"}}"#), Some(&auth)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["migratedFrom"], LEGACY);
        let new_id = body["userId"].as_str().unwrap().to_string();
        assert!(is_valid_user_id(&new_id));
        assert_custom_token(&body["token"], &new_id);

        assert!(t.store.get(&format!("users/{LEGACY}")).await.unwrap().is_none(), "old document deleted");
        let moved = t.store.get(&format!("users/{new_id}")).await.unwrap().unwrap();
        assert_eq!(moved["preferences"]["watchedTimetables"][0]["id"], "ZL");
        assert_eq!(moved["migratedFrom"], LEGACY);
        assert_eq!(moved["tokens"], json!([]));
        assert_eq!(moved["notificationsEnabled"], true);
        assert_eq!(moved["migratedAt"], "2026-12-17T08:00:00.000Z");
        let record = t.store.get(&format!("userMigrations/{LEGACY}")).await.unwrap().unwrap();
        assert_eq!(record["migratedTo"], new_id.as_str());
        assert_eq!(record["moved"], true);
        assert_eq!(record["authTime"], 1762500000);
    }

    #[tokio::test]
    async fn explicit_notifications_flag_is_kept_and_none_defaults_to_off() {
        let t = test_state();
        t.store.set(&format!("users/{LEGACY}"), json!({ "tokens": [], "notificationsEnabled": false })).await.unwrap();
        let auth = session(&t, LEGACY, Some(1762500000));
        let (_, body) = post_json(&t.state, &format!(r#"{{"userId":"{LEGACY}"}}"#), Some(&auth)).await;
        let moved = t.store.get(&format!("users/{}", body["userId"].as_str().unwrap())).await.unwrap().unwrap();
        assert_eq!(moved["notificationsEnabled"], false);
    }

    #[tokio::test]
    async fn repeated_request_of_the_same_session_gets_the_same_id() {
        let t = test_state();
        let old = "anonymous-1733299999001";
        t.store.set(&format!("users/{old}"), json!({
            "tokens": ["fcm-9"],
            "preferences": { "watchedTimetables": [{ "type": "Class", "id": "ZK", "scheduleType": "Actual" }] },
        })).await.unwrap();
        let auth = session(&t, old, Some(1762500000));
        let body_text = format!(r#"{{"userId":"{old}"}}"#);

        let (_, first) = post_json(&t.state, &body_text, Some(&auth)).await;
        // The response got lost: the browser still has the old ID and asks again.
        let (_, again) = post_json(&t.state, &body_text, Some(&auth)).await;
        let (_, third) = post_json(&t.state, &body_text, Some(&auth)).await;

        assert_eq!(again["userId"], first["userId"]);
        assert_eq!(third["userId"], first["userId"]);
        assert_eq!(again["migratedFrom"], old);
        assert_custom_token(&again["token"], first["userId"].as_str().unwrap());
        let new_id = first["userId"].as_str().unwrap();
        let moved = t.store.get(&format!("users/{new_id}")).await.unwrap().unwrap();
        assert_eq!(moved["preferences"]["watchedTimetables"][0]["id"], "ZK");
        assert_eq!(users_with_migrated_from(&t, old).await, 1);
    }

    #[tokio::test]
    async fn failing_token_signature_after_migration_keeps_the_settings_for_the_retry() {
        let t = test_state();
        let old = "anonymous-1733299999002";
        t.store.set(&format!("users/{old}"), json!({
            "tokens": [],
            "preferences": { "watchedTimetables": [{ "type": "Room", "id": "R7", "scheduleType": "Actual" }] },
        })).await.unwrap();
        let auth = session(&t, old, Some(1762500000));
        let body_text = format!(r#"{{"userId":"{old}"}}"#);

        // The migration commits, then the custom token cannot be signed: Node's 500 body.
        t.custom_tokens.set_failing(true);
        let (status, ct, text) = send(&t.state, "POST", "/auth", Some("application/json"), body_text.clone().into_bytes(), Some(&auth)).await;
        assert_eq!((status, text.as_str()), (StatusCode::INTERNAL_SERVER_ERROR, FAILED));
        assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));
        t.custom_tokens.set_failing(false);

        let (status, body) = post_json(&t.state, &body_text, Some(&auth)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["migratedFrom"], old);
        let moved = t.store.get(&format!("users/{}", body["userId"].as_str().unwrap())).await.unwrap().unwrap();
        assert_eq!(moved["preferences"]["watchedTimetables"][0]["id"], "R7");
        assert_eq!(moved["notificationsEnabled"], false, "no token before, so notifications stay off");
        assert_eq!(users_with_migrated_from(&t, old).await, 1);
    }

    #[tokio::test]
    async fn another_session_of_a_migrated_legacy_id_gets_a_fresh_identity() {
        let t = test_state();
        let old = "anonymous-1733299999003";
        t.store.set(&format!("users/{old}"), json!({ "tokens": ["fcm-3"], "preferences": { "watchedTimetables": [] } })).await.unwrap();
        let owner_auth = session(&t, old, Some(1762500100));
        let body_text = format!(r#"{{"userId":"{old}"}}"#);
        let (_, owner) = post_json(&t.state, &body_text, Some(&owner_auth)).await;
        let owner_id = owner["userId"].as_str().unwrap().to_string();

        // Another Firebase session of the same legacy uid, signed in at another time.
        let other_auth = session(&t, old, Some(1762400000));
        let (_, other) = post_json(&t.state, &body_text, Some(&other_auth)).await;
        assert_ne!(other["userId"], owner_id.as_str());
        let other_id = other["userId"].as_str().unwrap().to_string();
        assert!(is_valid_user_id(&other_id));
        assert_custom_token(&other["token"], &other_id);
        assert_eq!(other["migratedFrom"], old, "the caller did prove the legacy uid");
        assert!(t.store.get(&format!("users/{other_id}")).await.unwrap().is_none(), "new identity is empty");
        let record = t.store.get(&format!("userMigrations/{old}")).await.unwrap().unwrap();
        assert_eq!(record["migratedTo"], owner_id.as_str(), "the migration record is not overwritten");
        // Without a proof of the legacy identity nothing is handed out either.
        for auth in [None, Some("Bearer forged")] {
            let (_, body) = post_json(&t.state, &body_text, auth).await;
            assert_ne!(body["userId"], owner_id.as_str());
            assert!(body.get("migratedFrom").is_none());
        }
        assert!(!t.custom_tokens.issued.lock().unwrap()[1..].contains(&owner_id), "owner's id signed only for the owner");
    }

    #[tokio::test]
    async fn legacy_user_without_stored_settings_gets_the_same_id_on_repeat() {
        let t = test_state();
        let old = "anonymous-1733299999004";
        let auth = session(&t, old, Some(1762500000));
        let body_text = format!(r#"{{"userId":"{old}"}}"#);
        let (_, first) = post_json(&t.state, &body_text, Some(&auth)).await;
        let (_, again) = post_json(&t.state, &body_text, Some(&auth)).await;
        assert_eq!(first["migratedFrom"], old);
        assert_eq!(again["userId"], first["userId"]);
        assert!(t.store.get(&format!("users/{}", first["userId"].as_str().unwrap())).await.unwrap().is_none(), "nothing is created");
    }

    #[tokio::test]
    async fn legacy_id_from_session_without_auth_time_is_not_recognised_on_repeat() {
        // The Node code compares authTime with ===; a missing auth_time never matches.
        let t = test_state();
        let old = "anonymous-1733299999005";
        let auth = session(&t, old, None);
        let body_text = format!(r#"{{"userId":"{old}"}}"#);
        let (_, first) = post_json(&t.state, &body_text, Some(&auth)).await;
        let (_, again) = post_json(&t.state, &body_text, Some(&auth)).await;
        assert_eq!(first["migratedFrom"], old);
        assert_ne!(again["userId"], first["userId"]);
    }

    // ------------------------------------------------- concurrent requests

    /// Store in which a concurrent request writes between the route's reads and its commit:
    /// before each commit of the route, the next queued batch (or else `every_time`) is
    /// written first, without preconditions.
    struct InterferingStore {
        inner: Arc<MemoryStore>,
        queued: Mutex<VecDeque<Vec<Write>>>,
        every_time: Option<Vec<Write>>,
        commits: AtomicUsize,
    }

    impl InterferingStore {
        fn install(t: &TestState, queued: Vec<Vec<Write>>, every_time: Option<Vec<Write>>) -> (AppState, Arc<Self>) {
            let store = Arc::new(Self {
                inner: t.store.clone(),
                queued: Mutex::new(queued.into()),
                every_time,
                commits: AtomicUsize::new(0),
            });
            let mut state = t.state.clone();
            state.store = store.clone();
            (state, store)
        }
    }

    #[async_trait]
    impl Store for InterferingStore {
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
            self.commits.fetch_add(1, Ordering::SeqCst);
            let concurrent = self.queued.lock().unwrap().pop_front().or_else(|| self.every_time.clone());
            if let Some(batch) = concurrent {
                self.inner.commit(batch, Vec::new()).await?;
            }
            self.inner.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.inner.add(collection, data).await
        }
    }

    #[tokio::test]
    async fn concurrent_migration_of_another_session_wins_and_is_not_repeated() {
        // Two sessions of one legacy uid race; the other one commits first. The precondition
        // on the record makes this commit fail; the re-read sees the record of the other
        // session, so this one gets a fresh empty identity and nothing is moved twice.
        let t = test_state();
        let winner = "anon-2d9f8e3a-0c3f-4e5d-9b4a-3c4d5e6f7081";
        t.store.set(&format!("users/{LEGACY}"), json!({ "tokens": [], "preferences": { "watchedTimetables": [] } })).await.unwrap();
        let competitor = vec![
            Write::Create { path: format!("users/{winner}"), data: json!({ "migratedFrom": LEGACY, "tokens": [] }) },
            Write::Delete { path: format!("users/{LEGACY}") },
            Write::Create {
                path: format!("userMigrations/{LEGACY}"),
                data: json!({ "migratedTo": winner, "migratedAt": "x", "authTime": 1762400000, "moved": true }),
            },
        ];
        let (state, store) = InterferingStore::install(&t, vec![competitor], None);
        let auth = session(&t, LEGACY, Some(1762500000));

        let (status, body) = post_json(&state, &format!(r#"{{"userId":"{LEGACY}"}}"#), Some(&auth)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["migratedFrom"], LEGACY);
        let user_id = body["userId"].as_str().unwrap();
        assert_ne!(user_id, winner, "another session's id is never handed out");
        assert!(t.store.get(&format!("users/{user_id}")).await.unwrap().is_none(), "fresh and empty");
        assert_eq!(store.commits.load(Ordering::SeqCst), 1, "the second attempt only reads");
        assert_eq!(users_with_migrated_from(&t, LEGACY).await, 1);
        assert_eq!(t.store.get(&format!("userMigrations/{LEGACY}")).await.unwrap().unwrap()["migratedTo"], winner);
    }

    #[tokio::test]
    async fn legacy_settings_changed_or_created_meanwhile_are_read_again() {
        // A 1.x tab of the owner still writes users/{legacy}. The precondition on the legacy
        // document makes the commit fail, and the retry moves the latest settings.
        for existed in [true, false] {
            let t = test_state();
            let legacy_path = format!("users/{LEGACY}");
            if existed {
                t.store.set(&legacy_path, json!({ "tokens": [], "preferences": { "theme": "old" } })).await.unwrap();
            }
            let meanwhile = vec![Write::Set { path: legacy_path.clone(), data: json!({ "preferences": { "theme": "new" } }), merge: true }];
            let (state, store) = InterferingStore::install(&t, vec![meanwhile], None);
            let auth = session(&t, LEGACY, Some(1762500000));

            let (status, body) = post_json(&state, &format!(r#"{{"userId":"{LEGACY}"}}"#), Some(&auth)).await;
            assert_eq!(status, StatusCode::OK, "existed={existed}");
            let moved = t.store.get(&format!("users/{}", body["userId"].as_str().unwrap())).await.unwrap();
            assert_eq!(moved.expect("settings moved")["preferences"]["theme"], "new", "existed={existed}");
            assert!(t.store.get(&legacy_path).await.unwrap().is_none(), "existed={existed}");
            assert_eq!(store.commits.load(Ordering::SeqCst), 2, "existed={existed}");
            let record = t.store.get(&format!("userMigrations/{LEGACY}")).await.unwrap().unwrap();
            assert_eq!(record["moved"], true, "existed={existed}");
        }
    }

    #[tokio::test]
    async fn migration_gives_up_after_five_lost_races_and_writes_nothing() {
        let t = test_state();
        let legacy_path = format!("users/{LEGACY}");
        t.store.set(&legacy_path, json!({ "tokens": ["fcm-1"], "n": 0 })).await.unwrap();
        let always = vec![Write::Set { path: legacy_path.clone(), data: json!({ "touched": true }), merge: true }];
        let (state, store) = InterferingStore::install(&t, Vec::new(), Some(always));
        let auth = session(&t, LEGACY, Some(1762500000));

        let (status, _, text) = send(&state, "POST", "/auth", Some("application/json"), format!(r#"{{"userId":"{LEGACY}"}}"#).into_bytes(), Some(&auth)).await;
        assert_eq!((status, text.as_str()), (StatusCode::INTERNAL_SERVER_ERROR, FAILED));
        assert_eq!(store.commits.load(Ordering::SeqCst), MIGRATION_ATTEMPTS);
        assert_eq!(t.store.get(&legacy_path).await.unwrap().unwrap()["tokens"], json!(["fcm-1"]), "legacy settings untouched");
        assert!(t.store.get(&format!("userMigrations/{LEGACY}")).await.unwrap().is_none());
        assert_eq!(users_with_migrated_from(&t, LEGACY).await, 0);
        assert!(t.custom_tokens.issued.lock().unwrap().is_empty());
    }
}

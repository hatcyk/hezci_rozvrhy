//! Port of routes/favorites.js: the favorite timetables of a user, stored in
//! `preferences.favoriteTimetables` of `users/{uid}`. Mounted under `/api` by the caller.
//!
//! - `GET  /favorites/{userId}`: `{ favoriteTimetables: [...] }` (`[]` for a user without a document)
//! - `POST /favorites/{userId}`: `{ favoriteTimetables: [...] }` in the body, saves the whole list
//!
//! Both need the ID token of that user (`requireUser`, contract S1). The user id always comes
//! from the verified token; the path and a body `userId` are only compared with it.
//!
//! The guard is `auth_middleware::require_user`, but it is a `from_fn_with_state` layer and
//! [`router`] has no state to build one with, so [`guard`] runs the same checks inside the
//! handlers with the same helpers. The order is the Express one: body (`express.json`),
//! guard, handler.
use crate::auth_middleware::{AuthUser, authenticate, check_claimed_user_id, error_response};
use crate::error::AppResult;
use crate::rate_limit::socket_ip;
use crate::routes::csp_report::{error_page, not_found};
use crate::routes::new_users::admit_new_user;
use crate::routes::validation::validate_favorites;
use crate::state::AppState;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde_json::{Value, json};

/// `express.json({ limit: '50kb' })` of routes/index.js (body-parser's "50kb" is 50 × 1024 bytes).
const JSON_BODY_LIMIT: usize = 50 * 1024;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/favorites/{userId}", get(get_favorites).post(post_favorites))
        // Express (non-strict routing) also matches a trailing slash
        .route("/favorites/{userId}/", get(get_favorites).post(post_favorites))
        // Express has no route for other methods: they end in its 404 page.
        .method_not_allowed_fallback(not_found)
}

async fn get_favorites(State(state): State<AppState>, Path(user_id): Path<String>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    if let Err(response) = request_body(&parts.headers, &bytes) {
        return response;
    }
    let user = match guard(&state, &user_id, &parts.headers, &bytes).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    match read_favorites(&state, &user.uid).await {
        Ok(list) => error_response(StatusCode::OK, json!({ "favoriteTimetables": list })),
        Err(e) => {
            tracing::error!("Favorites GET error: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "Failed to get favorites" }))
        }
    }
}

async fn post_favorites(State(state): State<AppState>, Path(user_id): Path<String>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let parsed = match request_body(&parts.headers, &bytes) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let user = match guard(&state, &user_id, &parts.headers, &bytes).await {
        Ok(user) => user,
        Err(response) => return response,
    };

    // `req.body.favoriteTimetables`: a body that is not an object names no list.
    let favorites = parsed.get("favoriteTimetables").cloned().unwrap_or(Value::Null);
    if let Some(error) = validate_favorites(&favorites) {
        return error_response(StatusCode::BAD_REQUEST, json!({ "error": error }));
    }

    let socket = socket_ip(&parts.extensions);
    match write_favorites(&state, &user.uid, &parts.headers, socket.as_deref(), favorites).await {
        Ok(response) => response,
        Err(e) => {
            tracing::error!("Favorites POST error: {e}");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "Failed to save favorites" }))
        }
    }
}

/// The `requireUser` checks (see `auth_middleware::require_user`): the token; the userId of the
/// path, which must be a valid id equal to the signed-in uid; a body `userId` must be absent,
/// empty or that same uid (a stricter rule than Node, as in the middleware).
async fn guard(state: &AppState, user_id: &str, headers: &HeaderMap, bytes: &[u8]) -> Result<AuthUser, Response> {
    let user = authenticate(state, headers).await?;
    check_claimed_user_id(&user.uid, Some(&Value::String(user_id.to_string())))?;
    let body_claim = serde_json::from_slice::<Value>(bytes).ok().and_then(|parsed| parsed.get("userId").cloned());
    match body_claim {
        None | Some(Value::Null) => {}
        Some(Value::String(id)) if id.is_empty() || id == user.uid => {}
        Some(_) => {
            return Err(error_response(
                StatusCode::FORBIDDEN,
                json!({ "error": "userId does not match the signed-in user" }),
            ));
        }
    }
    Ok(user)
}

/// The whole body, read as `express.json({ limit: '50kb' })` would (413 when bigger).
async fn read_body(body: Body) -> Result<Bytes, Response> {
    to_bytes(body, JSON_BODY_LIMIT).await.map_err(|_| error_page(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large"))
}

/// `req.body || {}`: the JSON body of an `application/json` request as express.json parses it
/// (an empty body is `{}`; a body that is not an object or array is 400, Express' error page).
/// Any other Content-Type leaves `req.body` undefined, so the handler sees `{}`.
fn request_body(headers: &HeaderMap, bytes: &[u8]) -> Result<Value, Response> {
    if !is_json(headers) || bytes.is_empty() {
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

/// Whether `express.json()` (type-is `application/json`) parses this request's body.
fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// `prefs.favoriteTimetables || []` of the stored document, as the stored value (not checked).
async fn read_favorites(state: &AppState, uid: &str) -> AppResult<Value> {
    let Some(doc) = state.store.get_doc(&format!("users/{uid}")).await? else {
        return Ok(json!([]));
    };
    // `userDoc.data().preferences || {}`, then `prefs.favoriteTimetables || []`: a falsy value
    // (or a non-object preferences) gives the empty list.
    let stored = doc
        .data
        .get("preferences")
        .filter(|prefs| truthy(prefs))
        .and_then(|prefs| prefs.get("favoriteTimetables"))
        .filter(|list| truthy(list))
        .cloned();
    Ok(stored.unwrap_or_else(|| json!([])))
}

/// Creates or updates `users/{uid}` with the list. A new user document needs a free admission
/// (`admitNewUser`): when refused, the 429 answer is returned and nothing is written.
async fn write_favorites(
    state: &AppState,
    uid: &str,
    headers: &HeaderMap,
    socket: Option<&str>,
    favorites: Value,
) -> AppResult<Response> {
    let store = state.store.as_ref();
    let path = format!("users/{uid}");
    let now = state.clock.now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();

    if store.get_doc(&path).await?.is_some() {
        store
            .update(&path, json!({ "preferences.favoriteTimetables": favorites, "lastUpdated": now }))
            .await?;
    } else {
        if let Err(refused) = admit_new_user(state, headers, socket) {
            return Ok(refused);
        }
        store
            .set(
                &path,
                json!({
                    "tokens": [],
                    "preferences": { "favoriteTimetables": favorites },
                    "createdAt": now,
                    "lastUpdated": now,
                }),
            )
            .await?;
    }
    Ok(error_response(StatusCode::OK, json!({ "success": true })))
}

/// JavaScript truthiness of a stored JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::TestState;
    use crate::store::Store;
    use axum::http::{Request as HttpRequest, Method};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const A: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
    const B: &str = "anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70";
    const NEW: &str = "anon-2d9f8e3a-0c3f-4e5d-9b4a-3c4d5e6f7081";
    const LIMIT_MESSAGE: &str = "Příliš mnoho nových uživatelů z této sítě, zkuste to později.";

    fn config(vars: &[(&str, &str)]) -> Config {
        Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    /// The router with fakes; tokens `token-a` (A), `token-b` (B) and `token-n` (NEW) are valid.
    fn app(vars: &[(&str, &str)]) -> (TestState, Router) {
        let t = TestState::new(config(vars), chrono::Utc::now());
        t.verifier.allow("token-a", A);
        t.verifier.allow("token-b", B);
        t.verifier.allow("token-n", NEW);
        let router = router().with_state(t.state.clone());
        (t, router)
    }

    fn request(method: Method, uri: &str, token: Option<&str>, json_body: Option<&str>) -> HttpRequest<Body> {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match json_body {
            Some(text) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(text.to_string())
            }
            None => Body::empty(),
        };
        builder.body(body).expect("request")
    }

    fn get(uri: &str, token: Option<&str>) -> HttpRequest<Body> {
        request(Method::GET, uri, token, None)
    }

    fn post(uri: &str, token: Option<&str>, body: &str) -> HttpRequest<Body> {
        request(Method::POST, uri, token, Some(body))
    }

    fn with_header(mut req: HttpRequest<Body>, name: &'static str, value: &str) -> HttpRequest<Body> {
        req.headers_mut().insert(name, value.parse().expect("header value"));
        req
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

    async fn doc(t: &TestState, uid: &str) -> Option<Value> {
        t.store.get_doc(&format!("users/{uid}")).await.expect("store").map(|d| d.data)
    }

    /// A v4-shaped id for the n-th new user (like `newUid` in test/routes.test.js).
    fn numbered_uid(n: u64) -> String {
        format!("anon-{n:08x}-0000-4000-8000-{n:012x}")
    }

    #[tokio::test]
    async fn get_needs_a_token_of_that_user() {
        let (_t, app) = app(&[]);
        let (status, headers, body) = call(&app, get(&format!("/favorites/{A}"), None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json; charset=utf-8");
        assert_eq!(body, r#"{"error":"Missing Authorization: Bearer <Firebase ID token>"}"#);

        let (status, _, body) = call(&app, get(&format!("/favorites/{A}"), Some("forged"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, r#"{"error":"Invalid or expired ID token"}"#);

        let (status, _, body) = call(&app, get(&format!("/favorites/{A}"), Some("token-b"))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "another user's token");
        assert_eq!(body, r#"{"error":"userId does not match the signed-in user"}"#);

        let (status, _, body) = call(&app, get("/favorites/not-a-user-id", Some("token-a"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, r#"{"error":"Invalid userId format"}"#);
    }

    #[tokio::test]
    async fn get_of_a_user_without_document_is_empty_and_creates_nothing() {
        let (t, app) = app(&[]);
        let (status, _, body) = call(&app, get(&format!("/favorites/{NEW}"), Some("token-n"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&body), json!({ "favoriteTimetables": [] }));
        assert!(doc(&t, NEW).await.is_none(), "reading creates no document");
    }

    #[tokio::test]
    async fn get_returns_the_stored_list() {
        let (t, app) = app(&[]);
        let list = json!([{ "type": "Room", "id": "A102" }, { "type": "Class", "id": "ZL" }]);
        t.store.set(&format!("users/{A}"), json!({ "preferences": { "favoriteTimetables": list } })).await.expect("seed");
        let (status, _, body) = call(&app, get(&format!("/favorites/{A}"), Some("token-a"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&body), json!({ "favoriteTimetables": list }));
    }

    #[tokio::test]
    async fn get_treats_falsy_or_missing_preferences_as_empty() {
        let (t, app) = app(&[]);
        let cases = [
            json!({}),
            json!({ "preferences": null }),
            json!({ "preferences": 0 }),
            json!({ "preferences": "text" }),
            json!({ "preferences": { "favoriteTimetables": null } }),
            json!({ "preferences": { "favoriteTimetables": false } }),
            json!({ "preferences": { "notificationsEnabled": true } }),
        ];
        for data in cases {
            t.store.set(&format!("users/{A}"), data.clone()).await.expect("seed");
            let (status, _, body) = call(&app, get(&format!("/favorites/{A}"), Some("token-a"))).await;
            assert_eq!(status, StatusCode::OK, "{data}");
            assert_eq!(json_of(&body), json!({ "favoriteTimetables": [] }), "{data}");
        }
    }

    #[tokio::test]
    async fn trailing_slash_is_the_same_route() {
        let (t, app) = app(&[]);
        t.store.set(&format!("users/{A}"), json!({ "preferences": { "favoriteTimetables": [] } })).await.expect("seed");
        let (status, _, body) = call(&app, get(&format!("/favorites/{A}/"), Some("token-a"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&body), json!({ "favoriteTimetables": [] }));
    }

    #[tokio::test]
    async fn other_methods_get_the_express_404() {
        let (_t, app) = app(&[]);
        let (status, _, body) = call(&app, request(Method::PUT, &format!("/favorites/{A}"), None, None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("Cannot PUT /favorites/"), "{body}");
    }

    #[tokio::test]
    async fn post_rejects_invalid_lists_with_400() {
        let (t, app) = app(&[]);
        let cases = [
            (r#"{"favoriteTimetables":"x"}"#, "favoriteTimetables must be an array"),
            (r#"{}"#, "favoriteTimetables must be an array"),
            (r#"[{"type":"Room","id":"A102"}]"#, "favoriteTimetables must be an array"),
            (r#"{"favoriteTimetables":[{"type":"Hacker","id":"1"}]}"#, "Invalid favoriteTimetables item format"),
            (r#"{"favoriteTimetables":[{"type":"Room"}]}"#, "Invalid favoriteTimetables item format"),
            (r#"{"favoriteTimetables":["Room"]}"#, "Invalid favoriteTimetables item format"),
        ];
        for (body, message) in cases {
            let (status, _, text) = call(&app, post(&format!("/favorites/{A}"), Some("token-a"), body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(json_of(&text), json!({ "error": message }), "{body}");
        }
        let too_many: Vec<Value> = (0..51).map(|i| json!({ "type": "Class", "id": format!("C{i}") })).collect();
        let body = json!({ "favoriteTimetables": too_many }).to_string();
        let (status, _, text) = call(&app, post(&format!("/favorites/{A}"), Some("token-a"), &body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json_of(&text), json!({ "error": "Too many favorites (max 50)" }));
        assert!(doc(&t, A).await.is_none(), "nothing stored");
    }

    #[tokio::test]
    async fn post_without_json_content_type_has_no_list() {
        let (_t, app) = app(&[]);
        let req = HttpRequest::builder()
            .method(Method::POST)
            .uri(format!("/favorites/{A}"))
            .header(header::AUTHORIZATION, "Bearer token-a")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(r#"{"favoriteTimetables":[]}"#))
            .expect("request");
        let (status, _, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, r#"{"error":"favoriteTimetables must be an array"}"#);
    }

    #[tokio::test]
    async fn post_with_malformed_json_is_the_express_400_page() {
        let (_t, app) = app(&[]);
        for body in [r#"{"favoriteTimetables":"#, "true", ""] {
            let req = request(Method::POST, &format!("/favorites/{A}"), Some("token-a"), Some(body));
            let (status, headers, text) = call(&app, req).await;
            if body.is_empty() {
                // an empty JSON body is `{}`: the list is missing
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert_eq!(text, r#"{"error":"favoriteTimetables must be an array"}"#);
            } else {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
                assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
                assert!(text.contains("<pre>Bad Request</pre>"), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn post_over_the_50_kb_limit_is_413() {
        let (t, app) = app(&[]);
        let big = format!(r#"{{"favoriteTimetables":[{{"type":"Class","id":"{}"}}]}}"#, "x".repeat(60 * 1024));
        let (status, headers, text) = call(&app, post(&format!("/favorites/{A}"), Some("token-a"), &big)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert!(text.contains("Payload Too Large"));
        assert!(doc(&t, A).await.is_none());
    }

    #[tokio::test]
    async fn post_checks_the_owner_before_writing() {
        let (t, app) = app(&[]);
        let body = r#"{"favoriteTimetables":[{"type":"Room","id":"A102"}]}"#;
        let (status, _, text) = call(&app, post(&format!("/favorites/{B}"), Some("token-a"), body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(text, r#"{"error":"userId does not match the signed-in user"}"#);

        let (status, _, _) = call(&app, post(&format!("/favorites/{A}"), None, body)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(doc(&t, A).await.is_none());
        assert!(doc(&t, B).await.is_none());
    }

    #[tokio::test]
    async fn post_refuses_a_body_user_id_of_someone_else() {
        let (t, app) = app(&[]);
        let other = format!(r#"{{"userId":"{B}","favoriteTimetables":[]}}"#);
        let (status, _, text) = call(&app, post(&format!("/favorites/{A}"), Some("token-a"), &other)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(text, r#"{"error":"userId does not match the signed-in user"}"#);
        assert!(doc(&t, A).await.is_none());

        let own = format!(r#"{{"userId":"{A}","favoriteTimetables":[]}}"#);
        let (status, _, _) = call(&app, post(&format!("/favorites/{A}"), Some("token-a"), &own)).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn post_creates_the_document_of_a_new_user() {
        let (t, app) = app(&[]);
        let body = r#"{"favoriteTimetables":[{"type":"Room","id":"A102"}]}"#;
        let (status, _, text) = call(&app, post(&format!("/favorites/{NEW}"), Some("token-n"), body)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(text, r#"{"success":true}"#);

        let stored = doc(&t, NEW).await.expect("document created");
        assert_eq!(stored["tokens"], json!([]));
        assert_eq!(stored["preferences"], json!({ "favoriteTimetables": [{ "type": "Room", "id": "A102" }] }));
        assert_eq!(stored["createdAt"], stored["lastUpdated"]);
        let stamp = stored["createdAt"].as_str().expect("timestamp");
        assert!(stamp.ends_with('Z') && stamp.len() == 24, "ISO 8601 with milliseconds: {stamp}");
    }

    #[tokio::test]
    async fn post_updates_only_the_list_of_an_existing_user() {
        let (t, app) = app(&[]);
        let old_stamp = "2026-01-01T00:00:00.000Z";
        let seeded = json!({
            "tokens": ["device-token"],
            "preferences": { "notificationsEnabled": true, "favoriteTimetables": [{ "type": "Class", "id": "1.A" }] },
            "createdAt": old_stamp,
            "lastUpdated": old_stamp,
        });
        t.store.set(&format!("users/{A}"), seeded).await.expect("seed");

        let body = r#"{"favoriteTimetables":[{"type":"Teacher","id":"NOV"}]}"#;
        let (status, _, _) = call(&app, post(&format!("/favorites/{A}"), Some("token-a"), body)).await;
        assert_eq!(status, StatusCode::OK);

        let stored = doc(&t, A).await.expect("document");
        assert_eq!(stored["tokens"], json!(["device-token"]));
        assert_eq!(stored["createdAt"], json!(old_stamp));
        assert_ne!(stored["lastUpdated"], json!(old_stamp));
        assert_eq!(stored["preferences"]["notificationsEnabled"], json!(true), "other preferences kept");
        assert_eq!(stored["preferences"]["favoriteTimetables"], json!([{ "type": "Teacher", "id": "NOV" }]));
    }

    #[tokio::test]
    async fn saved_list_is_read_back() {
        let (_t, app) = app(&[]);
        let body = r#"{"favoriteTimetables":[{"type":"Room","id":"A102"}]}"#;
        let (status, _, _) = call(&app, post(&format!("/favorites/{NEW}"), Some("token-n"), body)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, text) = call(&app, get(&format!("/favorites/{NEW}"), Some("token-n"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&text), json!({ "favoriteTimetables": [{ "type": "Room", "id": "A102" }] }));
    }

    #[tokio::test]
    async fn new_users_are_limited_per_address_and_only_when_a_document_is_created() {
        let (t, app) = app(&[("TRUST_PROXY", "1")]);
        let ip = "198.51.100.20";
        let body = r#"{"favoriteTimetables":[{"type":"Class","id":"ZL"}]}"#;
        for n in 0..60 {
            let uid = numbered_uid(1000 + n);
            t.verifier.allow(&format!("token-{n}"), &uid);
            let req = with_header(post(&format!("/favorites/{uid}"), Some(&format!("token-{n}")), body), "x-real-ip", ip);
            let (status, _, _) = call(&app, req).await;
            assert_eq!(status, StatusCode::OK, "new user {}", n + 1);
            assert!(doc(&t, &uid).await.is_some());
        }

        let refused_uid = numbered_uid(2000);
        t.verifier.allow("token-refused", &refused_uid);
        let req = with_header(post(&format!("/favorites/{refused_uid}"), Some("token-refused"), body), "x-real-ip", ip);
        let (status, headers, text) = call(&app, req).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let retry: i64 = headers[header::RETRY_AFTER].to_str().expect("ascii").parse().expect("number");
        assert!(retry > 0 && retry <= 600, "Retry-After {retry}");
        let answer = json_of(&text);
        assert_eq!(answer["error"], LIMIT_MESSAGE);
        assert_eq!(answer["retryAfterSec"], json!(retry));
        assert!(doc(&t, &refused_uid).await.is_none(), "nothing created");

        // an existing user of the same network keeps writing
        let (status, _, _) = call(&app, with_header(post(&format!("/favorites/{}", numbered_uid(1000)), Some("token-0"), body), "x-real-ip", ip)).await;
        assert_eq!(status, StatusCode::OK);

        // reading creates nothing, so it is not limited
        let reader = numbered_uid(2100);
        t.verifier.allow("token-reader", &reader);
        let req = with_header(get(&format!("/favorites/{reader}"), Some("token-reader")), "x-real-ip", ip);
        let (status, _, _) = call(&app, req).await;
        assert_eq!(status, StatusCode::OK);

        // another network is not affected
        let other = numbered_uid(2200);
        t.verifier.allow("token-other", &other);
        let req = with_header(post(&format!("/favorites/{other}"), Some("token-other"), body), "x-real-ip", "203.0.113.20");
        let (status, _, _) = call(&app, req).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn refused_new_user_leaves_the_request_without_a_write() {
        let (t, app) = app(&[("NEW_USERS_PER_IP_LIMIT", "1"), ("TRUST_PROXY", "1")]);
        let body = r#"{"favoriteTimetables":[]}"#;
        let first = with_header(post(&format!("/favorites/{NEW}"), Some("token-n"), body), "x-real-ip", "192.0.2.1");
        assert_eq!(call(&app, first).await.0, StatusCode::OK);
        let second = with_header(post(&format!("/favorites/{B}"), Some("token-b"), body), "x-real-ip", "192.0.2.1");
        let (status, _, _) = call(&app, second).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(doc(&t, B).await.is_none());
    }
}

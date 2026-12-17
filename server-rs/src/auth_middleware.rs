//! Port of `backend/auth-middleware.js` (contract S1).
//!
//! Users are anonymous: `/api/auth` hands out an `anon-<uuid v4>` identity and a
//! Firebase custom token for it. Every request that reads or writes a user's data
//! must prove it owns that identity with a Firebase ID token.
//!
//! Provided pieces:
//! - [`AuthUser`]: extractor (`FromRequestParts<AppState>`) that verifies the bearer
//!   token and yields the uid. Used alone it checks only the token; a request that
//!   names a userId (path or JSON body) must go through [`require_user`] as well.
//! - [`require_user`]: `axum::middleware::from_fn_with_state` guard (the Express
//!   `requireUser`): token, then the userId of the path (or, without one, of the JSON
//!   body) must be a valid id equal to the signed-in uid. Stricter than Node: a body
//!   userId next to a path userId must be the signed-in uid too. The verified user is
//!   stored in the request extensions, so handlers can take `AuthUser` without
//!   verifying again.
//! - [`verify_cron_request`]: `from_fn_with_state` guard for the scheduler endpoints.
//!
//! JSON error bodies are written by [`error_response`] with the same texts as Node.

use crate::config::Config;
use crate::ports::VerifiedToken;
use crate::state::AppState;
use axum::body::{Body, to_bytes};
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::HashMap;
use subtle::ConstantTimeEq;

/// Largest body the guard reads to look for a `userId`: the `express.json({ limit: '50kb' })`
/// of routes/index.js (body-parser's "50kb" is 50 × 1024 bytes). A bigger body never
/// reached a Node handler, and a body the guard cannot check is not handed on.
pub const MAX_GUARD_BODY_BYTES: usize = 50 * 1024;

/// A request whose Firebase ID token was verified.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthUser {
    pub uid: String,
    pub token: VerifiedToken,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        // Already verified by `require_user` on this request.
        if let Some(user) = parts.extensions.get::<AuthUser>() {
            return Ok(user.clone());
        }
        authenticate(state, &parts.headers).await
    }
}

/// JSON response with the Express `res.json()` content type.
pub fn error_response(status: StatusCode, body: Value) -> Response {
    let bytes = serde_json::to_vec(&body).unwrap_or_default();
    (
        status,
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"))],
        bytes,
    )
        .into_response()
}

/// Format of an identity handed out now: `anon-<uuid v4>`.
pub fn is_valid_user_id(value: &str) -> bool {
    let Some(uuid) = value.strip_prefix("anon-") else {
        return false;
    };
    let b = uuid.as_bytes();
    // xxxxxxxx-xxxx-4xxx-[89ab]xxx-xxxxxxxxxxxx (lowercase hex)
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            14 => c == b'4',
            19 => matches!(c, b'8' | b'9' | b'a' | b'b'),
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
        })
}

/// Format handed out before S1 (`anonymous-` + milliseconds); only `/api/auth` accepts it.
pub fn is_legacy_user_id(value: &str) -> bool {
    value
        .strip_prefix("anonymous-")
        .is_some_and(|digits| (10..=16).contains(&digits.len()) && digits.bytes().all(|c| c.is_ascii_digit()))
}

/// A new identity: `anon-<uuid v4>`.
pub fn new_user_id() -> String {
    format!("anon-{}", uuid::Uuid::new_v4())
}

/// Constant-time comparison of two secrets (no timing hint about the matching prefix).
pub fn safe_equal(a: &str, b: &str) -> bool {
    let (left, right) = (a.as_bytes(), b.as_bytes());
    if left.len() != right.len() {
        return false;
    }
    bool::from(left.ct_eq(right))
}

/// Token from `Authorization: Bearer <token>` (scheme case-insensitive), `None` otherwise.
/// Same as the Node regex `^Bearer\s+(\S+)\s*$`i, as UTF-8 text: a token that is no valid
/// UTF-8 is `None` here; [`bearer_token_js`] gives the string Node compares.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    bearer_bytes(headers).and_then(|token| std::str::from_utf8(token).ok())
}

/// The token as Node sees it: the header bytes are a latin1 string there (`U+00A0` is
/// white space for `\s`, so `Bearer\u00a0<token>` is accepted), and the token is
/// compared or verified as that string.
pub fn bearer_token_js(headers: &HeaderMap) -> Option<std::borrow::Cow<'_, str>> {
    let token = bearer_bytes(headers)?;
    Some(match std::str::from_utf8(token) {
        Ok(text) if text.is_ascii() => std::borrow::Cow::Borrowed(text),
        _ => std::borrow::Cow::Owned(token.iter().map(|&b| char::from(b)).collect()),
    })
}

/// `\s` of a JS regex on a latin1 string: TAB, LF, VT, FF, CR, space and NBSP.
fn is_js_space_byte(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | b' ' | 0xa0)
}

/// `^Bearer\s+(\S+)\s*$`i on the raw header bytes.
fn bearer_bytes(headers: &HeaderMap) -> Option<&[u8]> {
    let header = headers.get(header::AUTHORIZATION)?.as_bytes();
    let (scheme, rest) = header.split_at_checked(6)?;
    if !scheme.eq_ignore_ascii_case(b"bearer") || !rest.first().copied().is_some_and(is_js_space_byte) {
        return None;
    }
    let start = rest.iter().position(|&b| !is_js_space_byte(b))?;
    let rest = &rest[start..];
    let end = rest.iter().position(|&b| is_js_space_byte(b)).unwrap_or(rest.len());
    let (token, tail) = rest.split_at(end);
    tail.iter().all(|&b| is_js_space_byte(b)).then_some(token)
}

/// Verifies the bearer token. Every failure (missing, malformed, forged, expired, or a
/// verifier outage) is a 401, as in the Node middleware.
pub async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<AuthUser, Response> {
    let Some(token) = bearer_token_js(headers) else {
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            json!({"error": "Missing Authorization: Bearer <Firebase ID token>"}),
        ));
    };
    match state.verifier.verify_id_token(&token).await {
        Ok(verified) => Ok(AuthUser { uid: verified.uid.clone(), token: verified }),
        Err(_) => Err(error_response(StatusCode::UNAUTHORIZED, json!({"error": "Invalid or expired ID token"}))),
    }
}

/// Checks the userId the request is about against the signed-in uid.
/// `claimed` is `None`/`null`/`""` when the request names no user (the handler reports
/// that itself). Anything else must be a valid id (400) equal to `uid` (403).
pub fn check_claimed_user_id(uid: &str, claimed: Option<&Value>) -> Result<(), Response> {
    let claimed = match claimed {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::String(s)) if s.is_empty() => return Ok(()),
        Some(value) => value,
    };
    let Some(id) = claimed.as_str().filter(|id| is_valid_user_id(id)) else {
        return Err(error_response(StatusCode::BAD_REQUEST, json!({"error": "Invalid userId format"})));
    };
    if id != uid {
        return Err(mismatch_response());
    }
    Ok(())
}

/// 403 for a userId that is not the signed-in user's.
fn mismatch_response() -> Response {
    error_response(StatusCode::FORBIDDEN, json!({"error": "userId does not match the signed-in user"}))
}

/// A body `userId` next to a path `userId` (already checked): absent, `null` or `""` names
/// no user; anything else must be exactly `uid`, otherwise 403 (whatever its format).
fn check_body_user_id_beside_path(uid: &str, body_claim: Option<&Value>) -> Result<(), Response> {
    match body_claim {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(id)) if id.is_empty() || id == uid => Ok(()),
        Some(_) => Err(mismatch_response()),
    }
}

/// The Express `requireUser` guard, for `route_layer(from_fn_with_state(state, require_user))`.
/// The userId comes from the path parameter `userId` if the route has one, otherwise from
/// the JSON body (`req.body.userId`). The body is buffered and handed on unchanged.
///
/// Deliberately stricter than Node: when the path names the user, Node never looks at the
/// body, so a handler reading `req.params.userId` and `req.body.userId` could get two
/// different ids. Here a body userId beside a path userId must be the signed-in uid as well
/// (403 with the mismatch body otherwise).
pub async fn require_user(
    State(state): State<AppState>,
    path: Option<Path<HashMap<String, String>>>,
    request: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = request.into_parts();
    let user = match authenticate(&state, &parts.headers).await {
        Ok(user) => user,
        Err(response) => return response,
    };

    // The body is read whatever its Content-Type says, and also when the path names the user.
    // A handler may accept more media types than this guard would recognise (axum's `Json`
    // takes any `application/*+json`), and a userId the guard did not see would not be checked
    // against the token.
    let bytes = match to_bytes(body, MAX_GUARD_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return error_response(StatusCode::PAYLOAD_TOO_LARGE, json!({"error": "Payload too large"})),
    };
    // A body that is not valid JSON names no user; the handler rejects it itself.
    let body_claim = serde_json::from_slice::<Value>(&bytes).ok().and_then(|parsed| parsed.get("userId").cloned());

    let checked = match path.and_then(|Path(params)| params.get("userId").cloned()) {
        // The path decides the status like in Node (400 bad format, 403 other user) ...
        Some(path_id) => check_claimed_user_id(&user.uid, Some(&Value::String(path_id)))
            // ... and, unlike Node, a body userId beside it must not name anybody else.
            .and_then(|()| check_body_user_id_beside_path(&user.uid, body_claim.as_ref())),
        None => check_claimed_user_id(&user.uid, body_claim.as_ref()),
    };
    if let Err(response) = checked {
        return response;
    }

    parts.extensions.insert(user);
    next.run(Request::from_parts(parts, Body::from(bytes))).await
}

/// Express `isProductionEnv`: `VERCEL` is `1`/`true`, or `NODE_ENV` is `production`,
/// compared exactly (untrimmed raw values, like `===` in Node).
pub fn is_production_env(config: &Config) -> bool {
    matches!(config.var("VERCEL"), Some("1") | Some("true")) || config.var("NODE_ENV") == Some("production")
}

/// The check of the scheduler endpoints (`/api/cron/*`, `/api/fcm/process-changes`):
/// `Authorization: Bearer <CRON_SECRET>`. Fails closed in production when `CRON_SECRET`
/// is missing. `Err` is the response to send.
pub fn check_cron_request(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(secret) = state.config.var("CRON_SECRET").filter(|s| !s.is_empty()) else {
        if is_production_env(&state.config) {
            tracing::error!("❌ CRON_SECRET not set in production - refusing cron request");
            return Err(error_response(StatusCode::SERVICE_UNAVAILABLE, json!({"error": "Cron not configured"})));
        }
        // U+26A0 U+FE0F is the emoji of the Node warning text.
        tracing::warn!("\u{26A0}\u{FE0F}  CRON_SECRET not set - cron endpoint is unprotected (dev only)");
        return Ok(());
    };

    if safe_equal(bearer_token_js(headers).as_deref().unwrap_or(""), secret) {
        return Ok(());
    }
    tracing::error!("❌ Unauthorized cron request attempt");
    Err(error_response(StatusCode::UNAUTHORIZED, json!({"error": "Unauthorized"})))
}

/// `check_cron_request` as a guard for `from_fn_with_state`.
pub async fn verify_cron_request(State(state): State<AppState>, request: Request, next: Next) -> Response {
    match check_cron_request(&state, request.headers()) {
        Ok(()) => next.run(request).await,
        Err(response) => response,
    }
}

/// `check_cron_request` as an extractor: a handler that takes `CronAuth` only runs for
/// the scheduler. Route modules use it because `router()` has no state value to build
/// the `from_fn_with_state` layer with.
#[derive(Debug, Clone, Copy)]
pub struct CronAuth;

impl FromRequestParts<AppState> for CronAuth {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        check_cron_request(state, &parts.headers).map(|()| CronAuth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TestState;
    use axum::Router;
    use axum::http::Request as HttpRequest;
    use axum::middleware::from_fn_with_state;
    use axum::routing::{get, post};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const A: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
    const B: &str = "anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70";
    const LEGACY: &str = "anonymous-1733212345678";

    fn config(vars: &[(&str, &str)]) -> Config {
        Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    fn test_state(vars: &[(&str, &str)]) -> TestState {
        TestState::new(config(vars), chrono::Utc::now())
    }

    async fn whoami(user: AuthUser) -> Response {
        axum::Json(json!({"uid": user.uid})).into_response()
    }

    async fn ok() -> &'static str {
        "ok"
    }

    /// `/probe/{userId}` and `/probe` behind `require_user`, `/me` with the extractor
    /// only, `/cron` behind `verify_cron_request`.
    fn guarded(state: &TestState) -> Router {
        let probes = Router::new()
            .route("/probe/{userId}", get(whoami))
            .route("/probe", post(whoami))
            .route_layer(from_fn_with_state(state.state.clone(), require_user));
        let cron = Router::new()
            .route("/cron", get(ok))
            .route_layer(from_fn_with_state(state.state.clone(), verify_cron_request));
        let me = Router::new().route("/me", get(whoami));
        probes.merge(cron).merge(me).with_state(state.state.clone())
    }

    async fn send(router: Router, request: HttpRequest<Body>) -> (StatusCode, Option<String>, String) {
        let response = router.oneshot(request).await.expect("router is infallible");
        let status = response.status();
        let content_type = response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(String::from);
        let bytes = response.into_body().collect().await.expect("body").to_bytes();
        (status, content_type, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn get_req(uri: &str, auth: Option<&str>) -> HttpRequest<Body> {
        let mut b = HttpRequest::builder().uri(uri);
        if let Some(a) = auth {
            b = b.header(header::AUTHORIZATION, a);
        }
        b.body(Body::empty()).expect("request")
    }

    fn post_json(uri: &str, body: &str, auth: Option<&str>) -> HttpRequest<Body> {
        let mut b = HttpRequest::builder().method("POST").uri(uri).header(header::CONTENT_TYPE, "application/json");
        if let Some(a) = auth {
            b = b.header(header::AUTHORIZATION, a);
        }
        b.body(Body::from(body.to_string())).expect("request")
    }

    fn bearer(token: &str) -> String {
        format!("Bearer {token}")
    }

    fn with_verifier(state: &TestState) {
        state.verifier.allow("token-a", A);
        state.verifier.allow("token-b", B);
    }

    #[test]
    fn user_id_formats() {
        assert!(is_valid_user_id(A));
        assert!(is_valid_user_id(&new_user_id()));
        assert!(!is_valid_user_id("anon-not-a-uuid"));
        assert!(!is_valid_user_id("anon-0b7f6c1e-8a1d-1c3b-9f2e-1a2b3c4d5e6f"), "UUID v1 is not v4");
        assert!(!is_valid_user_id("anon-0B7F6C1E-8A1D-4C3B-9F2E-1A2B3C4D5E6F"), "uppercase is not accepted");
        assert!(!is_valid_user_id(LEGACY));
        assert!(!is_valid_user_id("admin"));
        assert!(is_legacy_user_id(LEGACY));
        assert!(!is_legacy_user_id("anonymous-abc"));
        assert!(!is_legacy_user_id("anonymous-123456789"), "9 digits is too short");
        assert_ne!(new_user_id(), new_user_id());
    }

    #[test]
    fn safe_equal_compares_secrets() {
        assert!(safe_equal("abc", "abc"));
        assert!(!safe_equal("abc", "abd"));
        assert!(!safe_equal("abc", "abcd"));
        assert!(!safe_equal("", "abc"));
    }

    #[test]
    fn bearer_token_parsing() {
        let parse = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::AUTHORIZATION, HeaderValue::from_str(v).expect("header"));
            bearer_token(&h).map(String::from)
        };
        assert_eq!(parse("Bearer abc").as_deref(), Some("abc"));
        assert_eq!(parse("bearer   abc  ").as_deref(), Some("abc"));
        assert_eq!(parse("BEARER abc").as_deref(), Some("abc"));
        assert_eq!(parse("Bearer a b"), None);
        assert_eq!(parse("Bearer"), None);
        assert_eq!(parse("Bearer "), None);
        assert_eq!(parse("Basic abc"), None);
        assert_eq!(parse("Bearerabc"), None);
        assert_eq!(bearer_token(&HeaderMap::new()), None);
    }

    #[test]
    fn bearer_token_of_the_raw_bytes_like_node() {
        let parse = |v: &[u8]| {
            let mut h = HeaderMap::new();
            h.insert(header::AUTHORIZATION, HeaderValue::from_bytes(v).expect("header"));
            (bearer_token(&h).map(String::from), bearer_token_js(&h).map(|t| t.into_owned()))
        };
        // U+00A0 (one latin1 byte) is white space for the JS regex
        assert_eq!(parse(b"Bearer\xa0abc"), (Some("abc".into()), Some("abc".into())));
        assert_eq!(parse(b"Bearer \xa0abc\xa0 \xa0"), (Some("abc".into()), Some("abc".into())));
        assert_eq!(parse(b"Bearer abc\xa0def"), (None, None));
        // other bytes above 0x7f belong to the token: latin1 characters for Node
        assert_eq!(parse(b"Bearer \xc3\xa9"), (Some("\u{e9}".into()), Some("\u{c3}\u{a9}".into())));
        assert_eq!(parse(b"Bearer a\xff"), (None, Some("a\u{ff}".into())));
        // "\u{c3}\u{a0}": the second byte is NBSP, so the token is "\u{c3}"
        assert_eq!(parse(b"Bearer \xc3\xa0"), (None, Some("\u{c3}".into())));
        assert_eq!(parse(b"Bearer\x85abc"), (None, None));
    }

    #[test]
    fn production_detection() {
        assert!(is_production_env(&config(&[("NODE_ENV", "production")])));
        assert!(is_production_env(&config(&[("VERCEL", "1")])));
        assert!(is_production_env(&config(&[("VERCEL", "true")])));
        assert!(!is_production_env(&config(&[("VERCEL", "0")])));
        assert!(!is_production_env(&config(&[("NODE_ENV", "development")])));
        assert!(!is_production_env(&config(&[])));
        // Node compares with ===, untrimmed
        assert!(!is_production_env(&config(&[("NODE_ENV", " production ")])));
        assert!(!is_production_env(&config(&[("VERCEL", " 1")])));
    }

    #[tokio::test]
    async fn require_user_without_or_with_bad_token_is_401() {
        let state = test_state(&[]);
        with_verifier(&state);
        let app = guarded(&state);
        let (status, ct, body) = send(app.clone(), get_req(&format!("/probe/{A}"), None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));
        assert_eq!(body, r#"{"error":"Missing Authorization: Bearer <Firebase ID token>"}"#);

        let (status, _, body) = send(app.clone(), get_req(&format!("/probe/{A}"), Some("Bearer forged"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, r#"{"error":"Invalid or expired ID token"}"#);

        let (status, _, _) = send(app, get_req(&format!("/probe/{A}"), Some(&format!("Basic {A}")))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn require_user_checks_path_userid() {
        let state = test_state(&[]);
        with_verifier(&state);
        let app = guarded(&state);
        let (status, _, body) = send(app.clone(), get_req(&format!("/probe/{B}"), Some(&bearer("token-a")))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, r#"{"error":"userId does not match the signed-in user"}"#);

        let (status, _, body) = send(app.clone(), get_req(&format!("/probe/{A}"), Some(&bearer("token-a")))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, format!(r#"{{"uid":"{A}"}}"#));

        let (status, _, body) = send(app, get_req(&format!("/probe/{LEGACY}"), Some(&bearer("token-a")))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, r#"{"error":"Invalid userId format"}"#);
    }

    #[tokio::test]
    async fn require_user_checks_body_userid() {
        let state = test_state(&[]);
        with_verifier(&state);
        let app = guarded(&state);
        let other = format!(r#"{{"userId":"{B}"}}"#);
        let (status, _, _) = send(app.clone(), post_json("/probe", &other, Some(&bearer("token-a")))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let own = format!(r#"{{"userId":"{A}"}}"#);
        let (status, _, body) = send(app.clone(), post_json("/probe", &own, Some(&bearer("token-a")))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, format!(r#"{{"uid":"{A}"}}"#));

        let (status, _, body) = send(app.clone(), post_json("/probe", r#"{"userId":"x"}"#, Some(&bearer("token-a")))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, r#"{"error":"Invalid userId format"}"#);

        // Not naming a user is left to the handler.
        let (status, _, _) = send(app.clone(), post_json("/probe", "{}", Some(&bearer("token-a")))).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = send(app, post_json("/probe", r#"{"userId":""}"#, Some(&bearer("token-a")))).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn require_user_passes_body_through_to_handler() {
        let state = test_state(&[]);
        with_verifier(&state);
        let app = Router::new()
            .route("/echo", post(|user: AuthUser, body: String| async move { format!("{}|{body}", user.uid) }))
            .route_layer(from_fn_with_state(state.state.clone(), require_user))
            .with_state(state.state.clone());
        let raw = format!(r#"{{"userId":"{A}","x":1}}"#);
        let (status, _, body) = send(app, post_json("/echo", &raw, Some(&bearer("token-a")))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, format!("{A}|{raw}"));
    }

    #[tokio::test]
    async fn auth_user_extractor_verifies_token() {
        let state = test_state(&[]);
        with_verifier(&state);
        let app = guarded(&state);
        let (status, _, body) = send(app.clone(), get_req("/me", Some(&bearer("token-b")))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, format!(r#"{{"uid":"{B}"}}"#));
        let (status, _, _) = send(app, get_req("/me", None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn auth_user_carries_verified_token() {
        let state = test_state(&[]);
        state.verifier.allow_token(
            "token-c",
            VerifiedToken { uid: A.into(), auth_time: Some(42), sign_in_provider: Some("anonymous".into()), claims: json!({}) },
        );
        let user = authenticate(&state.state, &{
            let mut h = HeaderMap::new();
            h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer token-c"));
            h
        })
        .await
        .expect("authenticated");
        assert_eq!(user.uid, A);
        assert_eq!(user.token.auth_time, Some(42));
    }

    #[tokio::test]
    async fn cron_fails_closed_in_production_without_secret() {
        let state = test_state(&[("NODE_ENV", "production")]);
        let (status, _, body) = send(guarded(&state), get_req("/cron", Some("Bearer anything"))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, r#"{"error":"Cron not configured"}"#);
    }

    #[tokio::test]
    async fn cron_open_in_development_without_secret() {
        let state = test_state(&[("NODE_ENV", "development")]);
        let (status, _, body) = send(guarded(&state), get_req("/cron", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "ok");
    }

    #[tokio::test]
    async fn cron_checks_secret() {
        let state = test_state(&[("CRON_SECRET", "s3cret")]);
        let app = guarded(&state);
        let (status, _, body) = send(app.clone(), get_req("/cron", Some("Bearer wrong"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, r#"{"error":"Unauthorized"}"#);
        let (status, _, _) = send(app.clone(), get_req("/cron", None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, body) = send(app, get_req("/cron", Some("Bearer s3cret"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "ok");
    }

    #[tokio::test]
    async fn cron_auth_extractor_applies_the_same_check_as_the_guard() {
        async fn job(_: CronAuth) -> &'static str {
            "ran"
        }
        let state = TestState::new(config(&[("CRON_SECRET", "tajemstvi-planovace")]), chrono::Utc::now());
        let app = Router::new().route("/job", post(job)).with_state(state.state.clone());
        for (header, expected) in [
            (Some("Bearer tajemstvi-planovace"), StatusCode::OK),
            (Some("Bearer spatne"), StatusCode::UNAUTHORIZED),
            (None, StatusCode::UNAUTHORIZED),
        ] {
            let mut request = HttpRequest::builder().method("POST").uri("/job");
            if let Some(value) = header {
                request = request.header("authorization", value);
            }
            let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), expected, "{header:?}");
        }
        // Production without a secret: closed.
        let state = TestState::new(config(&[("NODE_ENV", "production")]), chrono::Utc::now());
        let app = Router::new().route("/job", post(job)).with_state(state.state.clone());
        let request = HttpRequest::builder().method("POST").uri("/job").body(Body::empty()).unwrap();
        assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}

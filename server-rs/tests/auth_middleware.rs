//! Behaviour of `auth_middleware` against `backend/auth-middleware.js`
//! (spec: `test/auth.test.js`, `test/routes.test.js`).

use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use lepsi_rozvrh_server::auth_middleware::*;
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::state::TestState;
use serde_json::{Value, json};
use tower::ServiceExt;

const A: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
const B: &str = "anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70";
const LEGACY: &str = "anonymous-1733212345678";

const MISSING: &str = r#"{"error":"Missing Authorization: Bearer <Firebase ID token>"}"#;
const INVALID_TOKEN: &str = r#"{"error":"Invalid or expired ID token"}"#;
const BAD_FORMAT: &str = r#"{"error":"Invalid userId format"}"#;
const MISMATCH: &str = r#"{"error":"userId does not match the signed-in user"}"#;

fn state_with(vars: &[(&str, &str)]) -> TestState {
    let config = Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
    let state = TestState::new(config, chrono::Utc::now());
    state.verifier.allow("token-a", A);
    state.verifier.allow("token-b", B);
    state.verifier.allow("token-legacy", LEGACY);
    state
}

/// Echoes what the handler saw: the uid and the raw body.
async fn echo(user: AuthUser, body: String) -> Response {
    format!("{}|{body}", user.uid).into_response()
}

/// Handler with the axum `Json` extractor, as the real routes use it.
async fn json_handler(user: AuthUser, Json(body): Json<Value>) -> Response {
    Json(json!({"uid": user.uid, "body": body})).into_response()
}

async fn ok() -> &'static str {
    "ok"
}

fn app(state: &TestState) -> Router {
    let guarded = Router::new()
        .route("/probe/{userId}", get(echo).post(echo).put(echo))
        .route("/probe", post(echo).get(echo))
        .route("/json", post(json_handler))
        .route_layer(from_fn_with_state(state.state.clone(), require_user));
    let cron = Router::new()
        .route("/cron", get(ok).post(ok))
        .route_layer(from_fn_with_state(state.state.clone(), verify_cron_request));
    let me = Router::new().route("/me", get(echo));
    guarded.merge(cron).merge(me).with_state(state.state.clone())
}

async fn send(router: &Router, request: HttpRequest<Body>) -> (StatusCode, Option<String>, String) {
    let response = router.clone().oneshot(request).await.expect("router is infallible");
    let status = response.status();
    let ct = response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(String::from);
    let bytes = response.into_body().collect().await.expect("body").to_bytes();
    (status, ct, String::from_utf8_lossy(&bytes).into_owned())
}

fn req(method: &str, uri: &str, auth: Option<&str>, content_type: Option<&str>, body: Vec<u8>) -> HttpRequest<Body> {
    let mut b = HttpRequest::builder().method(method).uri(uri);
    if let Some(a) = auth {
        b = b.header(header::AUTHORIZATION, a);
    }
    if let Some(c) = content_type {
        b = b.header(header::CONTENT_TYPE, c);
    }
    b.body(Body::from(body)).expect("request")
}

fn get_req(uri: &str, auth: Option<&str>) -> HttpRequest<Body> {
    req("GET", uri, auth, None, Vec::new())
}

fn post_json(uri: &str, body: &str, auth: Option<&str>) -> HttpRequest<Body> {
    req("POST", uri, auth, Some("application/json"), body.as_bytes().to_vec())
}

const TOKEN_A: &str = "Bearer token-a";

// ---------------------------------------------------------------- id formats

#[test]
fn user_id_format_matches_node_regex() {
    assert!(is_valid_user_id(A));
    assert!(is_valid_user_id(&new_user_id()));
    for bad in [
        "anon-not-a-uuid",
        "anon-0b7f6c1e-8a1d-1c3b-9f2e-1a2b3c4d5e6f", // v1
        "anon-0b7f6c1e-8a1d-4c3b-cf2e-1a2b3c4d5e6f", // variant c
        "anon-0b7f6c1e-8a1d-4c3b-7f2e-1a2b3c4d5e6f", // variant 7
        "anon-0B7F6C1E-8A1D-4C3B-9F2E-1A2B3C4D5E6F", // uppercase
        "anon-0b7f6c1e8a1d4c3b9f2e1a2b3c4d5e6f",     // no dashes
        "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6",  // short
        "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6ff", // long
        "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6g", // non hex
        "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f\n", // JS `$` without /m: no trailing newline
        " anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f",
        "Anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f",
        "0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f",
        LEGACY,
        "admin",
        "",
    ] {
        assert!(!is_valid_user_id(bad), "{bad:?} must be invalid");
    }
    for good in ["anon-00000000-0000-4000-8000-000000000000", "anon-ffffffff-ffff-4fff-bfff-ffffffffffff", "anon-00000000-0000-4000-9000-000000000000", "anon-00000000-0000-4000-a000-000000000000"] {
        assert!(is_valid_user_id(good), "{good}");
    }
}

#[test]
fn legacy_id_format() {
    assert!(is_legacy_user_id(LEGACY));
    assert!(is_legacy_user_id("anonymous-1234567890"));
    assert!(is_legacy_user_id("anonymous-1234567890123456"));
    for bad in ["anonymous-abc", "anonymous-123456789", "anonymous-12345678901234567", "anonymous-", "anonymous-123456789a", "anonymous-1234567890\n", "Anonymous-1733212345678", A, ""] {
        assert!(!is_legacy_user_id(bad), "{bad:?}");
    }
    // `\d` in JS is ASCII only
    assert!(!is_legacy_user_id("anonymous-１２３４５６７８９０"));
}

#[test]
fn new_user_id_is_valid_and_unique() {
    let a = new_user_id();
    assert!(is_valid_user_id(&a));
    assert_ne!(a, new_user_id());
}

#[test]
fn safe_equal_like_node() {
    assert!(safe_equal("abc", "abc"));
    assert!(!safe_equal("abc", "abd"));
    assert!(!safe_equal("abc", "abcd"));
    assert!(!safe_equal("abcd", "abc"));
    assert!(!safe_equal("", "abc"));
    assert!(safe_equal("", ""));
    assert!(safe_equal("š", "š"));
    assert!(!safe_equal("š", "s"));
}

#[test]
fn production_detection_like_node() {
    let cfg = |v: &[(&str, &str)]| Config::from_map(v.iter().map(|(k, x)| (k.to_string(), x.to_string())).collect());
    assert!(is_production_env(&cfg(&[("NODE_ENV", "production")])));
    assert!(is_production_env(&cfg(&[("VERCEL", "1")])));
    assert!(is_production_env(&cfg(&[("VERCEL", "true")])));
    assert!(!is_production_env(&cfg(&[("VERCEL", "0")])));
    assert!(!is_production_env(&cfg(&[("VERCEL", "TRUE")])));
    assert!(!is_production_env(&cfg(&[("NODE_ENV", "Production")])));
    assert!(!is_production_env(&cfg(&[("NODE_ENV", "development")])));
    assert!(!is_production_env(&cfg(&[])));
    // `===` in Node: the values are compared as set, never trimmed
    for (name, value) in [("NODE_ENV", " production "), ("NODE_ENV", "production\n"), ("VERCEL", " 1"), ("VERCEL", "true ")] {
        assert!(!is_production_env(&cfg(&[(name, value)])), "{name}={value:?}");
    }
}

// ------------------------------------------------------------ bearer parsing

#[test]
fn bearer_token_like_node_regex() {
    use axum::http::{HeaderMap, HeaderValue};
    let parse = |v: &str| {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(v).expect("header"));
        bearer_token(&h).map(String::from)
    };
    assert_eq!(parse("Bearer abc").as_deref(), Some("abc"));
    assert_eq!(parse("bearer abc").as_deref(), Some("abc"));
    assert_eq!(parse("BEARER abc").as_deref(), Some("abc"));
    assert_eq!(parse("Bearer    abc").as_deref(), Some("abc"));
    assert_eq!(parse("Bearer abc   ").as_deref(), Some("abc"));
    assert_eq!(parse("Bearer\tabc").as_deref(), Some("abc"));
    assert_eq!(parse("Bearer a.b-c_d~+/=").as_deref(), Some("a.b-c_d~+/="));
    for none in ["Bearer a b", "Bearer", "Bearer ", "Bearer   ", "Basic abc", "Bearerabc", "Bearer: abc", "Token abc", " Bearer abc", "", "abc"] {
        assert_eq!(parse(none), None, "{none:?}");
    }
    assert_eq!(bearer_token(&HeaderMap::new()), None);
}

// ------------------------------------------------------------- requireUser

#[tokio::test]
async fn missing_authorization_is_401_with_exact_body() {
    let state = state_with(&[]);
    let app = app(&state);
    let (status, ct, body) = send(&app, get_req(&format!("/probe/{A}"), None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));
    assert_eq!(body, MISSING);
}

#[tokio::test]
async fn malformed_authorization_headers_are_401_missing() {
    let state = state_with(&[]);
    let app = app(&state);
    for h in ["Basic token-a", "Bearer", "Bearer ", "token-a", "Bearer token-a extra", "Bearertoken-a", "Token token-a", ""] {
        let (status, _, body) = send(&app, get_req(&format!("/probe/{A}"), Some(h))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{h:?}");
        assert_eq!(body, MISSING, "{h:?}");
    }
}

#[tokio::test]
async fn invalid_token_is_401_invalid() {
    let state = state_with(&[]);
    let app = app(&state);
    for h in ["Bearer forged", "Bearer TOKEN-A", "Bearer token-a1", &format!("Basic valid:{A}")] {
        let (status, ct, body) = send(&app, get_req(&format!("/probe/{A}"), Some(h))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{h:?}");
        if h.starts_with("Bearer") {
            assert_eq!(body, INVALID_TOKEN, "{h:?}");
            assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));
        }
    }
}

#[tokio::test]
async fn authorization_scheme_is_case_insensitive_and_whitespace_tolerant() {
    let state = state_with(&[]);
    let app = app(&state);
    for h in ["bearer token-a", "BEARER token-a", "Bearer   token-a  ", "Bearer\ttoken-a"] {
        let (status, _, body) = send(&app, get_req(&format!("/probe/{A}"), Some(h))).await;
        assert_eq!(status, StatusCode::OK, "{h:?}");
        assert_eq!(body, format!("{A}|"));
    }
}

#[tokio::test]
async fn token_is_checked_before_the_user_id() {
    let state = state_with(&[]);
    let app = app(&state);
    // a bad id with no token is 401, not 400
    let (status, _, body) = send(&app, get_req("/probe/not-an-id", None)).await;
    assert_eq!((status, body.as_str()), (StatusCode::UNAUTHORIZED, MISSING));
    let (status, _, body) = send(&app, get_req("/probe/not-an-id", Some("Bearer forged"))).await;
    assert_eq!((status, body.as_str()), (StatusCode::UNAUTHORIZED, INVALID_TOKEN));
    let (status, _, body) = send(&app, post_json("/probe", r#"{"userId":"x"}"#, None)).await;
    assert_eq!((status, body.as_str()), (StatusCode::UNAUTHORIZED, MISSING));
}

#[tokio::test]
async fn path_user_id_own_passes_other_403_invalid_400() {
    let state = state_with(&[]);
    let app = app(&state);
    let (status, _, body) = send(&app, get_req(&format!("/probe/{A}"), Some(TOKEN_A))).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, format!("{A}|").as_str()));

    let (status, ct, body) = send(&app, get_req(&format!("/probe/{B}"), Some(TOKEN_A))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, MISMATCH);
    assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));

    for bad in ["x", "anon-x", LEGACY, &A.to_uppercase(), &format!("{A}0"), "%20", &format!("{A}%0A")] {
        let (status, _, body) = send(&app, get_req(&format!("/probe/{bad}"), Some(TOKEN_A))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(body, BAD_FORMAT, "{bad}");
    }
}

#[tokio::test]
async fn legacy_id_is_rejected_with_400_even_when_it_is_the_token_uid() {
    let state = state_with(&[]);
    let app = app(&state);
    let (status, _, body) = send(&app, get_req(&format!("/probe/{LEGACY}"), Some("Bearer token-legacy"))).await;
    assert_eq!((status, body.as_str()), (StatusCode::BAD_REQUEST, BAD_FORMAT));
    let (status, _, body) = send(&app, post_json("/probe", &format!(r#"{{"userId":"{LEGACY}"}}"#), Some("Bearer token-legacy"))).await;
    assert_eq!((status, body.as_str()), (StatusCode::BAD_REQUEST, BAD_FORMAT));
}

#[tokio::test]
async fn path_user_id_is_percent_decoded() {
    let state = state_with(&[]);
    let app = app(&state);
    let encoded = A.replace('-', "%2D");
    let (status, _, _) = send(&app, get_req(&format!("/probe/{encoded}"), Some(TOKEN_A))).await;
    assert_eq!(status, StatusCode::OK);
    let encoded = B.replace('-', "%2D");
    let (status, _, body) = send(&app, get_req(&format!("/probe/{encoded}"), Some(TOKEN_A))).await;
    assert_eq!((status, body.as_str()), (StatusCode::FORBIDDEN, MISMATCH));
}

#[tokio::test]
async fn body_user_id_own_passes_other_403_invalid_400() {
    let state = state_with(&[]);
    let app = app(&state);
    let (status, _, body) = send(&app, post_json("/probe", &format!(r#"{{"userId":"{B}"}}"#), Some(TOKEN_A))).await;
    assert_eq!((status, body.as_str()), (StatusCode::FORBIDDEN, MISMATCH));
    let raw = format!(r#"{{"userId":"{A}","x":1}}"#);
    let (status, _, body) = send(&app, post_json("/probe", &raw, Some(TOKEN_A))).await;
    assert_eq!((status, body), (StatusCode::OK, format!("{A}|{raw}")));
    let (status, _, body) = send(&app, post_json("/probe", r#"{"userId":"x"}"#, Some(TOKEN_A))).await;
    assert_eq!((status, body.as_str()), (StatusCode::BAD_REQUEST, BAD_FORMAT));
}

#[tokio::test]
async fn non_string_body_user_ids_are_400_like_js() {
    let state = state_with(&[]);
    let app = app(&state);
    // JS: claimed is anything but undefined/null/'' -> isValidUserId false -> 400
    for v in ["0", "1", "false", "true", "[]", "{}", "[\"a\"]", "{\"a\":1}", "1.5"] {
        let (status, _, body) = send(&app, post_json("/probe", &format!(r#"{{"userId":{v}}}"#), Some(TOKEN_A))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "userId={v}");
        assert_eq!(body, BAD_FORMAT, "userId={v}");
    }
}

#[tokio::test]
async fn absent_null_or_empty_user_id_is_left_to_the_handler() {
    let state = state_with(&[]);
    let app = app(&state);
    for raw in ["{}", r#"{"userId":null}"#, r#"{"userId":""}"#, r#"{"other":"x"}"#, r#"{"UserId":"x"}"#, r#"{"userid":"x"}"#] {
        let (status, _, body) = send(&app, post_json("/probe", raw, Some(TOKEN_A))).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        assert_eq!(body, format!("{A}|{raw}"), "{raw}");
    }
    // no body at all, GET without path id
    let (status, _, body) = send(&app, get_req("/probe", Some(TOKEN_A))).await;
    assert_eq!((status, body), (StatusCode::OK, format!("{A}|")));
}

#[tokio::test]
async fn non_object_json_bodies_name_no_user() {
    let state = state_with(&[]);
    let app = app(&state);
    for raw in ["[]", r#"[{"userId":"anon-x"}]"#, r#""str""#, "5", "null", "true"] {
        let (status, _, body) = send(&app, post_json("/probe", raw, Some(TOKEN_A))).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        assert_eq!(body, format!("{A}|{raw}"), "{raw}");
    }
}

#[tokio::test]
async fn unparsable_body_is_passed_on_unchanged() {
    let state = state_with(&[]);
    let app = app(&state);
    for raw in ["not json", "{\"userId\":", "", "\u{feff}{}", "{\"userId\":\"x\"} trailing"] {
        let (status, _, body) = send(&app, post_json("/probe", raw, Some(TOKEN_A))).await;
        assert_eq!(status, StatusCode::OK, "{raw:?}");
        assert_eq!(body, format!("{A}|{raw}"), "{raw:?}");
    }
}

#[tokio::test]
async fn path_and_body_user_ids_must_both_be_the_signed_in_user() {
    // Deliberately stricter than Node, where req.params.userId !== undefined means the body is
    // never consulted: a handler reading both ids could then see two different users. Here a
    // body userId beside a path userId must be the token's uid as well (403 otherwise).
    let state = state_with(&[]);
    let app = app(&state);
    let put = |path: &str, body: &str| req("PUT", path, Some(TOKEN_A), Some("application/json"), body.as_bytes().to_vec());
    let own_path = format!("/probe/{A}");

    // own path, other user's body: 403 (Node let it through)
    let (status, _, body) = send(&app, put(&own_path, &format!(r#"{{"userId":"{B}"}}"#))).await;
    assert_eq!((status, body.as_str()), (StatusCode::FORBIDDEN, MISMATCH));
    // ... whatever the body userId is, if it is not exactly the signed-in uid
    for claim in [r#""x""#, &format!(r#""{LEGACY}""#), &format!(r#""{}""#, A.to_uppercase()), "42", "true", "[]", "{}", &format!(r#"["{A}"]"#)] {
        let (status, _, body) = send(&app, put(&own_path, &format!(r#"{{"userId":{claim}}}"#))).await;
        assert_eq!((status, body.as_str()), (StatusCode::FORBIDDEN, MISMATCH), "body userId {claim}");
    }
    // own path with own, absent, null or empty body userId passes, body unchanged
    for raw in [format!(r#"{{"userId":"{A}","x":1}}"#), r#"{"x":1}"#.to_string(), r#"{"userId":null}"#.to_string(), r#"{"userId":""}"#.to_string(), String::new(), "not json".to_string()] {
        let (status, _, body) = send(&app, put(&own_path, &raw)).await;
        assert_eq!((status, body), (StatusCode::OK, format!("{A}|{raw}")), "{raw:?}");
    }
    // the path still decides first: other user's path with own body is 403 ...
    let (status, _, body) = send(&app, put(&format!("/probe/{B}"), &format!(r#"{{"userId":"{A}"}}"#))).await;
    assert_eq!((status, body.as_str()), (StatusCode::FORBIDDEN, MISMATCH));
    // ... and an invalid path id is 400 whatever the body says
    let (status, _, body) = send(&app, put("/probe/zzz", &format!(r#"{{"userId":"{B}"}}"#))).await;
    assert_eq!((status, body.as_str()), (StatusCode::BAD_REQUEST, BAD_FORMAT));
}

#[tokio::test]
async fn security_path_route_rejects_a_foreign_body_id_for_every_content_type() {
    let state = state_with(&[]);
    let app = app(&state);
    let raw = format!(r#"{{"userId":"{B}","favorites":[]}}"#);
    for ct in CONTENT_TYPES {
        for method in ["POST", "PUT"] {
            let (status, _, body) = send(&app, req(method, &format!("/probe/{A}"), Some(TOKEN_A), *ct, raw.clone().into_bytes())).await;
            assert_eq!((status, body.as_str()), (StatusCode::FORBIDDEN, MISMATCH), "{method} content-type {ct:?}");
        }
    }
}

#[tokio::test]
async fn body_is_handed_on_byte_for_byte() {
    let state = state_with(&[]);
    let app = app(&state);
    let raw = format!("{{ \"userId\" :\t\"{A}\",\n \"list\":[1,2,3], \"s\":\"čšž \\u00e9\" }}");
    let (status, _, body) = send(&app, post_json("/probe", &raw, Some(TOKEN_A))).await;
    assert_eq!((status, body), (StatusCode::OK, format!("{A}|{raw}")));
}

#[tokio::test]
async fn json_extractor_handler_sees_the_same_body() {
    let state = state_with(&[]);
    let app = app(&state);
    let raw = format!(r#"{{"userId":"{A}","n":[1,2]}}"#);
    let (status, _, body) = send(&app, post_json("/json", &raw, Some(TOKEN_A))).await;
    assert_eq!(status, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v, json!({"uid": A, "body": {"userId": A, "n": [1, 2]}}));
}

#[tokio::test]
async fn auth_user_extractor_alone_verifies_the_token() {
    let state = state_with(&[]);
    let app = app(&state);
    let (status, _, body) = send(&app, get_req("/me", Some("Bearer token-b"))).await;
    assert_eq!((status, body), (StatusCode::OK, format!("{B}|")));
    let (status, _, body) = send(&app, get_req("/me", None)).await;
    assert_eq!((status, body.as_str()), (StatusCode::UNAUTHORIZED, MISSING));
    let (status, _, body) = send(&app, get_req("/me", Some("Bearer nope"))).await;
    assert_eq!((status, body.as_str()), (StatusCode::UNAUTHORIZED, INVALID_TOKEN));
}

#[tokio::test]
async fn verified_uid_comes_from_the_token_not_the_request() {
    let state = state_with(&[]);
    let app = app(&state);
    let (status, _, body) = send(&app, post_json("/probe", &format!(r#"{{"userId":"{B}"}}"#), Some("Bearer token-b"))).await;
    assert_eq!((status, body), (StatusCode::OK, format!("{B}|{{\"userId\":\"{B}\"}}")));
}

#[tokio::test]
async fn token_for_a_non_anon_uid_cannot_name_any_user() {
    // Firebase uid "admin": never equals a valid id, so a named valid id is 403
    let state = state_with(&[]);
    state.verifier.allow("token-admin", "admin");
    let app = app(&state);
    let (status, _, body) = send(&app, get_req(&format!("/probe/{A}"), Some("Bearer token-admin"))).await;
    assert_eq!((status, body.as_str()), (StatusCode::FORBIDDEN, MISMATCH));
}

// ------------------------------------------------------- body size limits

#[tokio::test]
async fn body_over_the_guard_limit_is_413() {
    let state = state_with(&[]);
    let app = app(&state);
    let big = format!(r#"{{"userId":"{A}","pad":"{}"}}"#, "x".repeat(MAX_GUARD_BODY_BYTES + 10));
    let (status, ct, body) = send(&app, post_json("/probe", &big, Some(TOKEN_A))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));
    assert_eq!(body, r#"{"error":"Payload too large"}"#);
}

#[tokio::test]
async fn body_over_the_node_json_limit_of_50kb_is_413() {
    // routes/index.js: express.json({ limit: '50kb' }); anything bigger never reaches a handler.
    let state = state_with(&[]);
    let app = app(&state);
    let big = format!(r#"{{"userId":"{A}","pad":"{}"}}"#, "x".repeat(60 * 1024));
    let (status, _, _) = send(&app, post_json("/probe", &big, Some(TOKEN_A))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "Node rejects bodies over 50 kB");
}

#[tokio::test]
async fn body_just_under_the_limit_passes() {
    let state = state_with(&[]);
    let app = app(&state);
    let pad = "x".repeat(40 * 1024);
    let raw = format!(r#"{{"userId":"{A}","pad":"{pad}"}}"#);
    let (status, _, body) = send(&app, post_json("/probe", &raw, Some(TOKEN_A))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.len(), A.len() + 1 + raw.len());
}

#[tokio::test]
async fn limit_is_exactly_50_times_1024_bytes_like_body_parser() {
    assert_eq!(MAX_GUARD_BODY_BYTES, 51_200);
    let state = state_with(&[]);
    let app = app(&state);
    let with_size = |total: usize| {
        let head = format!(r#"{{"userId":"{A}","pad":""#);
        format!("{head}{}\"}}", "x".repeat(total - head.len() - 2))
    };
    let exact = with_size(MAX_GUARD_BODY_BYTES);
    assert_eq!(exact.len(), MAX_GUARD_BODY_BYTES);
    let (status, _, body) = send(&app, post_json("/probe", &exact, Some(TOKEN_A))).await;
    assert_eq!((status, body.len()), (StatusCode::OK, A.len() + 1 + exact.len()));
    let (status, _, _) = send(&app, post_json("/probe", &with_size(MAX_GUARD_BODY_BYTES + 1), Some(TOKEN_A))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn path_requests_read_the_body_too_so_big_ones_are_413() {
    // The body is checked beside a path userId as well, and a body the guard cannot read
    // is not handed on unchecked.
    let state = state_with(&[]);
    let app = app(&state);
    let big = "x".repeat(MAX_GUARD_BODY_BYTES + 10);
    let (status, ct, body) = send(&app, req("POST", &format!("/probe/{A}"), Some(TOKEN_A), Some("text/plain"), big.into_bytes())).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));
    assert_eq!(body, r#"{"error":"Payload too large"}"#);
    // the token is still checked first
    let (status, _, body) = send(&app, req("POST", &format!("/probe/{A}"), None, Some("text/plain"), vec![b'x'; MAX_GUARD_BODY_BYTES + 10])).await;
    assert_eq!((status, body.as_str()), (StatusCode::UNAUTHORIZED, MISSING));
}

// -------------------------------------------------------------- SECURITY

const CONTENT_TYPES: &[Option<&str>] = &[
    Some("application/json"),
    Some("application/json; charset=utf-8"),
    Some("application/vnd.api+json"),
    Some("application/JSON"),
    Some("application/ld+json"),
    Some("application/merge-patch+json; charset=UTF-8"),
    Some("text/plain"),
    Some("text/plain; charset=utf-8"),
    Some("application/x-www-form-urlencoded"),
    Some("application/octet-stream"),
    Some("multipart/form-data; boundary=x"),
    Some(""),
    None,
];

#[tokio::test]
async fn security_other_users_body_id_is_403_for_every_content_type() {
    let state = state_with(&[]);
    let app = app(&state);
    let raw = format!(r#"{{"userId":"{B}","settings":{{"x":1}}}}"#);
    for ct in CONTENT_TYPES {
        for uri in ["/probe", "/json"] {
            let (status, _, body) = send(&app, req("POST", uri, Some(TOKEN_A), *ct, raw.clone().into_bytes())).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri} content-type {ct:?}");
            assert_eq!(body, MISMATCH, "{uri} content-type {ct:?}");
        }
    }
}

#[tokio::test]
async fn security_invalid_body_id_is_400_for_every_content_type() {
    let state = state_with(&[]);
    let app = app(&state);
    let raw = r#"{"userId":"admin"}"#;
    for ct in CONTENT_TYPES {
        let (status, _, body) = send(&app, req("POST", "/json", Some(TOKEN_A), *ct, raw.as_bytes().to_vec())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "content-type {ct:?}");
        assert_eq!(body, BAD_FORMAT);
    }
}

#[tokio::test]
async fn security_json_handler_never_sees_a_foreign_body_user_id() {
    let state = state_with(&[]);
    let app = app(&state);
    let bodies = [
        format!(r#"{{"userId":"{B}"}}"#),
        format!(r#"{{"userId":"{A}","userId":"{B}"}}"#),
        format!(r#"{{"userId":"{B}","userId":"{A}"}}"#),
        format!(r#"{{"user\u0049d":"{B}"}}"#),
        format!(r#"{{ "userId" : "{B}" }}"#),
        format!("\n\t {{\"userId\":\"{B}\"}} \n"),
        r#"{"userId":"anon-0B7F6C1E-8A1D-4C3B-9F2E-1A2B3C4D5E6F"}"#.to_string(),
        format!(r#"{{"userId":"{A}\u0000"}}"#),
        format!(r#"{{"userId":["{A}"]}}"#),
        format!(r#"{{"userId":"{B}","nested":{{"userId":"{A}"}}}}"#),
    ];
    for ct in CONTENT_TYPES {
        for raw in &bodies {
            let (status, _, resp) = send(&app, req("POST", "/json", Some(TOKEN_A), *ct, raw.clone().into_bytes())).await;
            if status == StatusCode::OK {
                let v: Value = serde_json::from_str(&resp).unwrap();
                assert_eq!(v["uid"], A);
                let seen = &v["body"]["userId"];
                assert!(seen.is_null() || seen == &json!(A), "handler saw userId {seen} (ct {ct:?}, body {raw})");
            } else {
                assert!(status.is_client_error(), "ct {ct:?} body {raw}: {status}");
            }
        }
    }
}

#[tokio::test]
async fn security_own_id_passes_and_handler_sees_it_for_json_media_types() {
    let state = state_with(&[]);
    let app = app(&state);
    let raw = format!(r#"{{"userId":"{A}"}}"#);
    for ct in ["application/json", "application/json; charset=utf-8", "application/vnd.api+json"] {
        let (status, _, resp) = send(&app, req("POST", "/json", Some(TOKEN_A), Some(ct), raw.clone().into_bytes())).await;
        assert_eq!(status, StatusCode::OK, "{ct}");
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["body"]["userId"], A);
    }
}

#[tokio::test]
async fn security_chunked_and_content_length_mismatch_still_checked() {
    // body supplied as a stream of small frames
    let state = state_with(&[]);
    let app = app(&state);
    let raw = format!(r#"{{"userId":"{B}"}}"#);
    let chunks: Vec<Result<Vec<u8>, std::io::Error>> = raw.as_bytes().chunks(3).map(|c| Ok(c.to_vec())).collect();
    let stream = futures_stream(chunks);
    let request = HttpRequest::builder()
        .method("POST")
        .uri("/json")
        .header(header::AUTHORIZATION, TOKEN_A)
        .header(header::CONTENT_TYPE, "application/json")
        .body(stream)
        .unwrap();
    let (status, _, body) = send(&app, request).await;
    assert_eq!((status, body.as_str()), (StatusCode::FORBIDDEN, MISMATCH));
}

fn futures_stream(chunks: Vec<Result<Vec<u8>, std::io::Error>>) -> Body {
    use axum::body::Bytes;
    Body::from_stream(futures::stream::iter(chunks.into_iter().map(|c| c.map(Bytes::from))))
}

// ------------------------------------------------------------------- cron

fn cron_get(auth: Option<&str>) -> HttpRequest<Body> {
    get_req("/cron", auth)
}

#[tokio::test]
async fn cron_production_without_secret_is_503_whatever_the_header() {
    for vars in [
        vec![("NODE_ENV", "production")],
        vec![("VERCEL", "1")],
        vec![("VERCEL", "true")],
        vec![("NODE_ENV", "production"), ("CRON_SECRET", "")],
    ] {
        let state = state_with(&vars);
        let app = app(&state);
        for h in [None, Some("Bearer anything"), Some("Bearer ")] {
            let (status, ct, body) = send(&app, cron_get(h)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{vars:?} {h:?}");
            assert_eq!(body, r#"{"error":"Cron not configured"}"#);
            assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));
        }
    }
}

#[tokio::test]
async fn cron_development_without_secret_is_open() {
    for vars in [vec![("NODE_ENV", "development")], vec![], vec![("VERCEL", "0")], vec![("CRON_SECRET", "")]] {
        let state = state_with(&vars);
        let app = app(&state);
        for h in [None, Some("Bearer whatever"), Some("garbage")] {
            let (status, _, body) = send(&app, cron_get(h)).await;
            assert_eq!((status, body.as_str()), (StatusCode::OK, "ok"), "{vars:?} {h:?}");
        }
    }
}

#[tokio::test]
async fn cron_with_secret_requires_exact_bearer_in_every_environment() {
    for env in [vec![], vec![("NODE_ENV", "production")], vec![("VERCEL", "1")], vec![("NODE_ENV", "development")]] {
        let mut vars = env.clone();
        vars.push(("CRON_SECRET", "s3cret"));
        let state = state_with(&vars);
        let app = app(&state);
        for h in [Some("Bearer s3cret"), Some("bearer s3cret"), Some("Bearer   s3cret  ")] {
            let (status, _, body) = send(&app, cron_get(h)).await;
            assert_eq!((status, body.as_str()), (StatusCode::OK, "ok"), "{env:?} {h:?}");
        }
        for h in [
            None,
            Some("Bearer wrong"),
            Some("Bearer s3cre"),
            Some("Bearer s3crets"),
            Some("Bearer S3CRET"),
            Some("Bearer "),
            Some("Bearer s3cret extra"),
            Some("s3cret"),
            Some("Basic s3cret"),
            Some("Token s3cret"),
        ] {
            let (status, ct, body) = send(&app, cron_get(h)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{env:?} {h:?}");
            assert_eq!(body, r#"{"error":"Unauthorized"}"#);
            assert_eq!(ct.as_deref(), Some("application/json; charset=utf-8"));
        }
    }
}

#[tokio::test]
async fn cron_secret_is_only_accepted_as_bearer_header() {
    // The Node guard has no query-string or other header form.
    let state = state_with(&[("CRON_SECRET", "s3cret")]);
    let app = app(&state);
    for uri in ["/cron?secret=s3cret", "/cron?key=s3cret", "/cron?token=s3cret", "/cron?CRON_SECRET=s3cret"] {
        let (status, _, _) = send(&app, get_req(uri, None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }
    let request = HttpRequest::builder().uri("/cron").header("x-cron-secret", "s3cret").header("x-api-key", "s3cret").body(Body::empty()).unwrap();
    let (status, _, _) = send(&app, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // POST works the same
    let (status, _, _) = send(&app, req("POST", "/cron", Some("Bearer s3cret"), None, Vec::new())).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn cron_is_not_opened_by_a_valid_user_token() {
    let state = state_with(&[("CRON_SECRET", "s3cret")]);
    let app = app(&state);
    let (status, _, _) = send(&app, cron_get(Some(TOKEN_A))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cron_secret_with_non_ascii_characters() {
    let state = state_with(&[("CRON_SECRET", "tajné")]);
    let app = app(&state);
    // header values must be visible ASCII for to_str(); the non-ASCII secret is unreachable, not bypassable
    let (status, _, _) = send(&app, cron_get(Some("Bearer tajne"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(&app, cron_get(None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}


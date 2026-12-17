//! fcm_sender: FCM HTTP v1 `messages:send` and error mapping to firebase-admin style codes.
mod common;

use async_trait::async_trait;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::fcm_sender::{FCM_BASE_URL, FCM_SCOPE, FcmSender, map_fcm_error};
use lepsi_rozvrh_server::ports::{AccessTokens, FakeAccessTokens, FakeHttp, Messaging, SendOutcome};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const PROJECT: &str = "demo-project";
const TOKEN: &str = "ya29.test-access-token";
const FCM_ERROR: &str = "type.googleapis.com/google.firebase.fcm.v1.FcmError";
const DEAD: [&str; 2] = [
    "messaging/registration-token-not-registered",
    "messaging/invalid-registration-token",
];

fn url() -> String {
    format!("{FCM_BASE_URL}/projects/{PROJECT}/messages:send")
}

fn sender(http: Arc<FakeHttp>) -> FcmSender {
    FcmSender::new(http, Arc::new(FakeAccessTokens { token: TOKEN.into(), project: PROJECT.into() }))
}

fn err_body(status: &str, message: &str, details: Value) -> String {
    json!({ "error": { "code": 400, "message": message, "status": status, "details": details } }).to_string()
}

fn fcm_detail(code: &str) -> Value {
    json!([{ "@type": FCM_ERROR, "errorCode": code }])
}

fn is_dead(o: &SendOutcome) -> bool {
    matches!(o, SendOutcome::InvalidToken(_))
}

#[tokio::test]
async fn success_request_shape() {
    let http = Arc::new(FakeHttp::new());
    http.respond(&url(), 200, r#"{"name":"projects/demo-project/messages/0:123%abc"}"#);
    let message = json!({
        "token": "abc",
        "data": { "title": "Změna rozvrhu", "emoji": "\u{1F4DA}" },
        "webpush": { "headers": { "Urgency": "high" } }
    });
    let out = sender(http.clone()).send(message.clone()).await;
    assert_eq!(out, SendOutcome::Sent("projects/demo-project/messages/0:123%abc".into()));
    let reqs = http.requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.url, url());
    let header = |n: &str| r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.clone());
    assert_eq!(header("authorization").as_deref(), Some("Bearer ya29.test-access-token"));
    assert!(header("content-type").unwrap().starts_with("application/json"));
    let body: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
    assert_eq!(body, json!({ "message": message }), "body is exactly {{\"message\": ...}}");
}

#[tokio::test]
async fn base_url_override_and_trailing_slash() {
    let http = Arc::new(FakeHttp::new());
    http.respond("http://127.0.0.1:1/v1/projects/demo-project/messages:send", 200, r#"{"name":"n"}"#);
    let s = FcmSender::with_base_url(
        http.clone(),
        Arc::new(FakeAccessTokens { token: TOKEN.into(), project: PROJECT.into() }),
        "http://127.0.0.1:1/v1///",
    );
    assert_eq!(s.send(json!({"token":"a"})).await, SendOutcome::Sent("n".into()));
}

#[tokio::test]
async fn success_with_odd_bodies_does_not_panic() {
    for body in ["", "not json", "[]", "null", r#"{"name":5}"#, r#"{}"#] {
        let http = Arc::new(FakeHttp::new());
        http.respond(&url(), 200, body);
        let out = sender(http).send(json!({"token":"a"})).await;
        assert!(matches!(out, SendOutcome::Sent(_)), "body {body:?} -> {out:?}");
    }
}

struct RecordingTokens {
    scopes: Mutex<Vec<Vec<String>>>,
}
#[async_trait]
impl AccessTokens for RecordingTokens {
    async fn access_token(&self, scopes: &[&str]) -> AppResult<String> {
        self.scopes.lock().unwrap().push(scopes.iter().map(|s| s.to_string()).collect());
        Ok(TOKEN.into())
    }
    fn project_id(&self) -> String {
        PROJECT.into()
    }
}

#[tokio::test]
async fn requests_the_messaging_scope() {
    let http = Arc::new(FakeHttp::new());
    http.respond(&url(), 200, r#"{"name":"n"}"#);
    let tokens = Arc::new(RecordingTokens { scopes: Mutex::new(vec![]) });
    FcmSender::new(http, tokens.clone()).send(json!({"token":"a"})).await;
    let scopes = tokens.scopes.lock().unwrap();
    assert_eq!(scopes.len(), 1);
    assert!(
        scopes[0].iter().any(|s| s == "https://www.googleapis.com/auth/firebase.messaging"
            || s == "https://www.googleapis.com/auth/cloud-platform"),
        "{scopes:?}"
    );
    assert_eq!(FCM_SCOPE, "https://www.googleapis.com/auth/firebase.messaging");
}

struct FailingTokens;
#[async_trait]
impl AccessTokens for FailingTokens {
    async fn access_token(&self, _s: &[&str]) -> AppResult<String> {
        Err(AppError::Upstream("token endpoint down".into()))
    }
    fn project_id(&self) -> String {
        PROJECT.into()
    }
}

#[tokio::test]
async fn token_source_failure_is_failed_not_dead_token_and_sends_nothing() {
    let http = Arc::new(FakeHttp::new());
    match FcmSender::new(http.clone(), Arc::new(FailingTokens)).send(json!({"token":"a"})).await {
        SendOutcome::Failed { code, message } => {
            assert!(code.starts_with("app/") || code.starts_with("messaging/"), "{code}");
            assert!(!DEAD.contains(&code.as_str()));
            assert!(!message.is_empty());
        }
        other => panic!("{other:?}"),
    }
    assert!(http.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn transport_error_is_failed_not_dead_token() {
    let http = Arc::new(FakeHttp::new());
    http.fail(&url(), "connection reset by peer");
    match sender(http).send(json!({"token":"a"})).await {
        SendOutcome::Failed { code, message } => {
            assert_eq!(code, "messaging/unknown-error");
            assert!(message.contains("connection reset"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn dead_token_codes() {
    // The documented FCM v1 errorCode for a dead token.
    let o = map_fcm_error(404, &err_body("NOT_FOUND", "Requested entity was not found.", fcm_detail("UNREGISTERED")));
    assert_eq!(o, SendOutcome::InvalidToken("messaging/registration-token-not-registered".into()));
    // Same, with the detail not first in the list (other detail types may precede it).
    let details = json!([
        { "@type": "type.googleapis.com/google.rpc.BadRequest", "fieldViolations": [] },
        { "@type": FCM_ERROR, "errorCode": "UNREGISTERED" }
    ]);
    assert!(is_dead(&map_fcm_error(404, &err_body("NOT_FOUND", "x", details))));
    // UNREGISTERED with an unusual HTTP status.
    assert!(is_dead(&map_fcm_error(410, &err_body("NOT_FOUND", "x", fcm_detail("UNREGISTERED")))));
    // Invalid registration token (400 INVALID_ARGUMENT naming the token).
    let o = map_fcm_error(
        400,
        &err_body("INVALID_ARGUMENT", "The registration token is not a valid FCM registration token", fcm_detail("INVALID_ARGUMENT")),
    );
    assert_eq!(o, SendOutcome::InvalidToken("messaging/invalid-registration-token".into()));
}

#[test]
fn bad_payload_must_not_prune_tokens() {
    // backend/fcm.js: invalid-argument alone is NOT a dead token (one bad payload wiped all tokens).
    for msg in [
        "Invalid JSON payload received. Unknown name \"foo\" at 'message': Cannot find field.",
        "Invalid value at 'message.data' (type.googleapis.com/google.protobuf.Struct)",
        "Android message is too big",
        "Request contains an invalid argument.",
    ] {
        let o = map_fcm_error(400, &err_body("INVALID_ARGUMENT", msg, fcm_detail("INVALID_ARGUMENT")));
        match o {
            SendOutcome::Failed { code, message } => {
                assert_eq!(code, "messaging/invalid-argument");
                assert_eq!(message, msg);
            }
            other => panic!("{msg} -> {other:?}"),
        }
    }
    // Without the FcmError detail, only the status name.
    let o = map_fcm_error(400, &json!({"error":{"status":"INVALID_ARGUMENT","message":"bad"}}).to_string());
    assert!(matches!(o, SendOutcome::Failed { ref code, .. } if code == "messaging/invalid-argument"), "{o:?}");
}

#[test]
fn not_found_without_unregistered_detail_is_not_a_dead_token() {
    // A wrong project id or URL also answers 404 NOT_FOUND "Requested entity was not found.",
    // but without the FcmError/UNREGISTERED detail. Treating it as a dead token would prune every user's token.
    let wrong_project = json!({"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}).to_string();
    let o = map_fcm_error(404, &wrong_project);
    assert!(!is_dead(&o), "404 NOT_FOUND without UNREGISTERED detail pruned tokens: {o:?}");
    for body in ["", "<html><body>404 Not Found</body></html>", "Not Found"] {
        let o = map_fcm_error(404, body);
        assert!(!is_dead(&o), "404 with body {body:?} pruned tokens: {o:?}");
    }
}

#[test]
fn other_error_codes_map_to_firebase_admin_codes() {
    let cases: Vec<(u16, &str, &str, &str)> = vec![
        (403, "PERMISSION_DENIED", "SENDER_ID_MISMATCH", "messaging/mismatched-credential"),
        (429, "RESOURCE_EXHAUSTED", "QUOTA_EXCEEDED", "messaging/message-rate-exceeded"),
        (503, "UNAVAILABLE", "UNAVAILABLE", "messaging/server-unavailable"),
        (500, "INTERNAL", "INTERNAL", "messaging/internal-error"),
        (401, "UNAUTHENTICATED", "THIRD_PARTY_AUTH_ERROR", "messaging/third-party-auth-error"),
        (500, "INTERNAL", "UNSPECIFIED_ERROR", "messaging/unknown-error"),
    ];
    for (status, st, fcm, expected) in cases {
        let o = map_fcm_error(status, &err_body(st, "m", fcm_detail(fcm)));
        match o {
            SendOutcome::Failed { code, message } => {
                assert_eq!(code, expected, "{fcm}");
                assert_eq!(message, "m");
            }
            other => panic!("{fcm} -> {other:?}"),
        }
    }
}

#[test]
fn fcm_error_code_wins_over_status_name() {
    // Status says INTERNAL but the FCM errorCode says UNREGISTERED.
    assert!(is_dead(&map_fcm_error(500, &err_body("INTERNAL", "x", fcm_detail("UNREGISTERED")))));
    // Status says NOT_FOUND but errorCode says QUOTA_EXCEEDED.
    let o = map_fcm_error(404, &err_body("NOT_FOUND", "x", fcm_detail("QUOTA_EXCEEDED")));
    assert!(matches!(o, SendOutcome::Failed { ref code, .. } if code == "messaging/message-rate-exceeded"), "{o:?}");
}

#[test]
fn status_only_errors_fall_back_to_http_status() {
    let no_code = |s: u16| map_fcm_error(s, &json!({"error":{"message":"boom"}}).to_string());
    for (s, code) in [(429, "messaging/message-rate-exceeded"), (503, "messaging/server-unavailable"), (500, "messaging/internal-error")] {
        assert!(matches!(no_code(s), SendOutcome::Failed { code: ref c, .. } if c == code), "{s}");
    }
    for s in [400u16, 401, 403, 418, 502, 504] {
        assert!(matches!(no_code(s), SendOutcome::Failed { .. }), "{s}");
        assert!(!is_dead(&no_code(s)), "{s}");
    }
}

#[test]
fn unauthenticated_and_permission_errors_are_not_dead_tokens() {
    for (s, st) in [(401, "UNAUTHENTICATED"), (403, "PERMISSION_DENIED")] {
        let o = map_fcm_error(s, &json!({"error":{"code":s,"message":"denied","status":st}}).to_string());
        assert!(matches!(o, SendOutcome::Failed { .. }), "{o:?}");
    }
}

#[test]
fn non_json_and_malformed_bodies_never_panic_or_prune() {
    let big = "x".repeat(200_000);
    let bodies: Vec<String> = vec![
        "".into(),
        "<html><body>Bad Gateway</body></html>".into(),
        "plain".into(),
        "null".into(),
        "[]".into(),
        "\"error\"".into(),
        r#"{"error":"string"}"#.into(),
        r#"{"error":{"details":"nope","status":5,"message":7}}"#.into(),
        r#"{"error":{"details":[1,null,"x",{"@type":5}],"status":"INTERNAL"}}"#.into(),
        r#"{"error":null}"#.into(),
        "\u{0}\u{1}\u{fffd}".into(),
        big.clone(),
    ];
    for status in [400u16, 401, 403, 404, 429, 500, 502, 503, 504, 302] {
        for body in &bodies {
            let o = map_fcm_error(status, body);
            if status != 404 && status != 410 {
                assert!(matches!(o, SendOutcome::Failed { .. }), "status {status} body {:.30?} -> {o:?}", body);
            }
            if let SendOutcome::Failed { code, message } = &o {
                assert!(code.starts_with("messaging/") || code.starts_with("app/"), "{code}");
                assert!(message.chars().count() <= 5000, "message of {} chars would flood logs", message.chars().count());
            }
        }
    }
    // Non-JSON text is surfaced for diagnosis.
    match map_fcm_error(502, "Bad Gateway from proxy") {
        SendOutcome::Failed { message, .. } => assert!(message.contains("Bad Gateway")),
        other => panic!("{other:?}"),
    }
    // Empty body still gives a non-empty message.
    match map_fcm_error(500, "") {
        SendOutcome::Failed { message, .. } => assert!(!message.is_empty()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn invalid_token_payload_is_one_of_the_two_dead_codes() {
    for status in [400u16, 404, 410] {
        for fcm in ["UNREGISTERED", "INVALID_ARGUMENT"] {
            let o = map_fcm_error(status, &err_body("X", "The registration token is not a valid FCM registration token", fcm_detail(fcm)));
            if let SendOutcome::InvalidToken(c) = o {
                assert!(DEAD.contains(&c.as_str()), "{c}");
            }
        }
    }
}

#[tokio::test]
async fn http_error_goes_through_mapping_in_send() {
    let http = Arc::new(FakeHttp::new());
    http.respond(&url(), 404, &err_body("NOT_FOUND", "gone", fcm_detail("UNREGISTERED")));
    assert!(is_dead(&sender(http).send(json!({"token":"dead"})).await));
    let http = Arc::new(FakeHttp::new());
    http.respond(&url(), 503, "<html>maintenance</html>");
    assert!(matches!(sender(http).send(json!({"token":"t"})).await, SendOutcome::Failed { .. }));
}

#[tokio::test]
async fn redirect_or_unexpected_2xx_family_is_not_sent_for_3xx() {
    let http = Arc::new(FakeHttp::new());
    http.respond(&url(), 302, "");
    let o = sender(http).send(json!({"token":"t"})).await;
    assert!(matches!(o, SendOutcome::Failed { .. }), "{o:?}");
}

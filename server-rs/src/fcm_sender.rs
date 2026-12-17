//! FCM HTTP v1 sender: the `Messaging` port implemented over `messages:send`.
//! Replaces `admin.messaging().send(...)` of `backend/fcm.js`. Error codes follow
//! the firebase-admin `messaging/*` names so that the callers (dead-token pruning)
//! see the same codes as with the Node SDK.
use crate::ports::{AccessTokens, HttpFetch, HttpRequest, Messaging, SendOutcome};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

/// Production base URL of the FCM HTTP v1 API.
pub const FCM_BASE_URL: &str = "https://fcm.googleapis.com/v1";
/// OAuth2 scope needed to send FCM messages.
pub const FCM_SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";
/// `@type` of the detail entry that carries the FCM-specific error code.
const FCM_ERROR_TYPE: &str = "type.googleapis.com/google.firebase.fcm.v1.FcmError";

const NOT_REGISTERED: &str = "messaging/registration-token-not-registered";
const INVALID_REGISTRATION_TOKEN: &str = "messaging/invalid-registration-token";
const INVALID_ARGUMENT: &str = "messaging/invalid-argument";
const MISMATCHED_CREDENTIAL: &str = "messaging/mismatched-credential";
const RATE_EXCEEDED: &str = "messaging/message-rate-exceeded";
const SERVER_UNAVAILABLE: &str = "messaging/server-unavailable";
const INTERNAL_ERROR: &str = "messaging/internal-error";
const THIRD_PARTY_AUTH_ERROR: &str = "messaging/third-party-auth-error";
const UNKNOWN_ERROR: &str = "messaging/unknown-error";
const INVALID_CREDENTIAL: &str = "app/invalid-credential";
/// FCM's wording (lower-cased) of the INVALID_ARGUMENT error for a malformed registration token.
const INVALID_TOKEN_MESSAGE: &str = "not a valid fcm registration token";
/// Longest error message kept from a response (a proxy may answer with a whole HTML page).
const MAX_MESSAGE_CHARS: usize = 5000;

/// Sends FCM messages through the HTTP v1 API with a service-account access token.
pub struct FcmSender {
    http: Arc<dyn HttpFetch>,
    tokens: Arc<dyn AccessTokens>,
    base_url: String,
}

impl FcmSender {
    /// Sender for the production FCM endpoint.
    pub fn new(http: Arc<dyn HttpFetch>, tokens: Arc<dyn AccessTokens>) -> Self {
        Self::with_base_url(http, tokens, FCM_BASE_URL)
    }

    /// Sender for another base URL (mock servers in tests). A trailing slash is removed.
    pub fn with_base_url(
        http: Arc<dyn HttpFetch>,
        tokens: Arc<dyn AccessTokens>,
        base_url: impl Into<String>,
    ) -> Self {
        Self { http, tokens, base_url: base_url.into().trim_end_matches('/').to_string() }
    }
}

#[async_trait]
impl Messaging for FcmSender {
    async fn send(&self, message: Value) -> SendOutcome {
        self.post(json!({ "message": message })).await
    }

    async fn dry_run(&self, message: Value) -> SendOutcome {
        self.post(json!({ "validate_only": true, "message": message })).await
    }
}

impl FcmSender {
    /// POST `body` to `messages:send` and map the answer.
    async fn post(&self, body: Value) -> SendOutcome {
        let token = match self.tokens.access_token(&[FCM_SCOPE]).await {
            Ok(token) => token,
            Err(error) => {
                return SendOutcome::Failed {
                    code: INVALID_CREDENTIAL.into(),
                    message: error.to_string(),
                };
            }
        };
        let url = format!(
            "{}/projects/{}/messages:send",
            self.base_url,
            self.tokens.project_id()
        );
        let request = HttpRequest::post(url, body.to_string())
            .header("Authorization", &format!("Bearer {token}"))
            .header("Content-Type", "application/json");

        match self.http.send(request).await {
            Err(error) => SendOutcome::Failed { code: UNKNOWN_ERROR.into(), message: error.to_string() },
            Ok(response) if (200..300).contains(&response.status) => {
                let name = serde_json::from_str::<Value>(&response.body)
                    .ok()
                    .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_default();
                SendOutcome::Sent(name)
            }
            Ok(response) => map_fcm_error(response.status, &response.body),
        }
    }
}

/// Maps a non-2xx FCM response to a `SendOutcome` (see the module docs for the codes).
/// `body` is the Google error JSON; a non-JSON body is used as the message, shortened to
/// `MAX_MESSAGE_CHARS`.
///
/// Only FCM's own `errorCode` `UNREGISTERED` (sent with HTTP 404 `NOT_FOUND`) marks a dead
/// token. A bare 404 / `NOT_FOUND` is never one: a wrong project id or URL answers the same
/// way, and treating it as dead would make the caller delete every user's token.
/// The `errorCode` wins over the gRPC status name; the HTTP status is used only when
/// neither is a known code.
pub fn map_fcm_error(status: u16, body: &str) -> SendOutcome {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let error = parsed.as_ref().and_then(|v| v.get("error"));
    let json_message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty());
    let message = match json_message {
        Some(message) => truncate_chars(message, MAX_MESSAGE_CHARS),
        None if body.trim().is_empty() => format!("HTTP {status}"),
        None => truncate_chars(body.trim(), MAX_MESSAGE_CHARS),
    };

    let fcm_code = error.and_then(fcm_error_code);
    if fcm_code == Some("UNREGISTERED") {
        return SendOutcome::InvalidToken(NOT_REGISTERED.into());
    }
    let status_name = error.and_then(|e| e.get("status")).and_then(Value::as_str);
    let code = fcm_code
        .and_then(|code| code_outcome(code, &message))
        .or_else(|| status_name.and_then(|code| code_outcome(code, &message)));
    match code {
        Some(Outcome::DeadToken(code)) => SendOutcome::InvalidToken(code.into()),
        Some(Outcome::Failed(code)) => SendOutcome::Failed { code: code.into(), message },
        None => {
            let code = match status {
                429 => RATE_EXCEEDED,
                503 => SERVER_UNAVAILABLE,
                500 => INTERNAL_ERROR,
                _ => UNKNOWN_ERROR,
            };
            SendOutcome::Failed { code: code.into(), message }
        }
    }
}

enum Outcome {
    DeadToken(&'static str),
    Failed(&'static str),
}

/// firebase-admin code for a known FCM `errorCode` / status name; `None` for an unknown one.
/// `UNREGISTERED` is handled by the caller (it counts only as FCM's `errorCode`).
fn code_outcome(code: &str, message: &str) -> Option<Outcome> {
    Some(match code {
        // FCM also answers INVALID_ARGUMENT for a malformed *message*; only its exact
        // wording for a malformed token marks the token as dead.
        "INVALID_ARGUMENT" if message.to_lowercase().contains(INVALID_TOKEN_MESSAGE) => {
            Outcome::DeadToken(INVALID_REGISTRATION_TOKEN)
        }
        "INVALID_ARGUMENT" => Outcome::Failed(INVALID_ARGUMENT),
        "SENDER_ID_MISMATCH" => Outcome::Failed(MISMATCHED_CREDENTIAL),
        "QUOTA_EXCEEDED" => Outcome::Failed(RATE_EXCEEDED),
        "UNAVAILABLE" => Outcome::Failed(SERVER_UNAVAILABLE),
        "INTERNAL" => Outcome::Failed(INTERNAL_ERROR),
        "THIRD_PARTY_AUTH_ERROR" | "APNS_AUTH_ERROR" => Outcome::Failed(THIRD_PARTY_AUTH_ERROR),
        "UNSPECIFIED_ERROR" => Outcome::Failed(UNKNOWN_ERROR),
        _ => return None,
    })
}

/// At most `max` characters of `text` (cut on a character boundary).
fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => text[..cut].to_string(),
        None => text.to_string(),
    }
}

/// `errorCode` of the `FcmError` entry in `error.details`.
fn fcm_error_code(error: &Value) -> Option<&str> {
    error.get("details")?.as_array()?.iter().find_map(|detail| {
        if detail.get("@type")?.as_str()? == FCM_ERROR_TYPE {
            detail.get("errorCode")?.as_str()
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{AppError, AppResult};
    use crate::ports::{FakeAccessTokens, FakeHttp};

    const PROJECT: &str = "demo-project";
    const TOKEN: &str = "ya29.test-token";

    fn url() -> String {
        format!("{FCM_BASE_URL}/projects/{PROJECT}/messages:send")
    }

    fn sender(http: Arc<FakeHttp>) -> FcmSender {
        let tokens = Arc::new(FakeAccessTokens { token: TOKEN.into(), project: PROJECT.into() });
        FcmSender::new(http, tokens)
    }

    fn fcm_error(status: &str, message: &str, fcm_code: &str) -> String {
        json!({
            "error": {
                "code": 400,
                "message": message,
                "status": status,
                "details": [{ "@type": FCM_ERROR_TYPE, "errorCode": fcm_code }]
            }
        })
        .to_string()
    }

    #[tokio::test]
    async fn success_posts_message_with_bearer_token() {
        let http = Arc::new(FakeHttp::new());
        http.respond(&url(), 200, r#"{"name":"projects/demo-project/messages/42"}"#);
        let outcome = sender(http.clone())
            .send(json!({ "token": "abc", "data": { "title": "Hi" } }))
            .await;
        assert_eq!(outcome, SendOutcome::Sent("projects/demo-project/messages/42".into()));

        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, url());
        assert!(request.headers.contains(&("Authorization".into(), format!("Bearer {TOKEN}"))));
        assert!(request.headers.contains(&("Content-Type".into(), "application/json".into())));
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap_or_default()).unwrap();
        assert_eq!(body, json!({ "message": { "token": "abc", "data": { "title": "Hi" } } }));
    }

    #[tokio::test]
    async fn dry_run_posts_validate_only_and_maps_a_rejected_token() {
        let http = Arc::new(FakeHttp::new());
        http.respond(&url(), 200, r#"{"name":"projects/demo-project/messages/fake_message_id"}"#);
        let outcome = sender(http.clone()).dry_run(json!({ "token": "abc", "data": {} })).await;
        assert!(matches!(outcome, SendOutcome::Sent(_)));
        let body: Value = serde_json::from_str(http.requests.lock().unwrap()[0].body.as_deref().unwrap_or_default()).unwrap();
        assert_eq!(body, json!({ "validate_only": true, "message": { "token": "abc", "data": {} } }));

        http.respond(&url(), 400, &fcm_error("INVALID_ARGUMENT", "The registration token is not a valid FCM registration token", "INVALID_ARGUMENT"));
        assert_eq!(
            sender(http.clone()).dry_run(json!({ "token": "bad", "data": {} })).await,
            SendOutcome::InvalidToken(INVALID_REGISTRATION_TOKEN.into())
        );
    }

    #[tokio::test]
    async fn custom_base_url_is_used_without_trailing_slash() {
        let http = Arc::new(FakeHttp::new());
        let tokens = Arc::new(FakeAccessTokens { token: TOKEN.into(), project: PROJECT.into() });
        let sender = FcmSender::with_base_url(http.clone(), tokens, "http://127.0.0.1:1/v1/");
        http.respond("http://127.0.0.1:1/v1/projects/demo-project/messages:send", 200, "{}");
        assert_eq!(sender.send(json!({ "token": "abc" })).await, SendOutcome::Sent(String::new()));
    }

    struct FailingTokens;
    #[async_trait]
    impl AccessTokens for FailingTokens {
        async fn access_token(&self, _scopes: &[&str]) -> AppResult<String> {
            Err(AppError::Config("no key".into()))
        }
        fn project_id(&self) -> String {
            PROJECT.into()
        }
    }

    #[tokio::test]
    async fn token_failure_is_invalid_credential_and_sends_nothing() {
        let http = Arc::new(FakeHttp::new());
        let sender = FcmSender::new(http.clone(), Arc::new(FailingTokens));
        match sender.send(json!({ "token": "abc" })).await {
            SendOutcome::Failed { code, .. } => assert_eq!(code, "app/invalid-credential"),
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert!(http.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn transport_failure_is_unknown_error_with_message() {
        let http = Arc::new(FakeHttp::new());
        http.fail(&url(), "connection reset");
        match sender(http).send(json!({ "token": "abc" })).await {
            SendOutcome::Failed { code, message } => {
                assert_eq!(code, "messaging/unknown-error");
                assert!(message.contains("connection reset"), "message: {message}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn error_responses_map_to_firebase_codes() {
        let token_msg = "The registration token is not a valid FCM registration token";
        let cases: Vec<(u16, String, SendOutcome)> = vec![
            (
                404,
                fcm_error("NOT_FOUND", "Requested entity was not found.", "UNREGISTERED"),
                SendOutcome::InvalidToken(NOT_REGISTERED.into()),
            ),
            // A bare 404 (wrong project id or URL) is not a dead token.
            (404, String::new(), SendOutcome::Failed { code: UNKNOWN_ERROR.into(), message: "HTTP 404".into() }),
            (
                404,
                json!({ "error": { "status": "NOT_FOUND", "message": "Requested entity was not found." } }).to_string(),
                SendOutcome::Failed { code: UNKNOWN_ERROR.into(), message: "Requested entity was not found.".into() },
            ),
            (
                400,
                fcm_error("INVALID_ARGUMENT", token_msg, "INVALID_ARGUMENT"),
                SendOutcome::InvalidToken(INVALID_REGISTRATION_TOKEN.into()),
            ),
            (
                400,
                fcm_error("INVALID_ARGUMENT", "Invalid JSON payload received.", "INVALID_ARGUMENT"),
                SendOutcome::Failed {
                    code: INVALID_ARGUMENT.into(),
                    message: "Invalid JSON payload received.".into(),
                },
            ),
            (
                403,
                fcm_error("PERMISSION_DENIED", "Sender ID mismatch", "SENDER_ID_MISMATCH"),
                SendOutcome::Failed { code: MISMATCHED_CREDENTIAL.into(), message: "Sender ID mismatch".into() },
            ),
            (
                429,
                fcm_error("RESOURCE_EXHAUSTED", "Quota exceeded", "QUOTA_EXCEEDED"),
                SendOutcome::Failed { code: RATE_EXCEEDED.into(), message: "Quota exceeded".into() },
            ),
            (429, String::new(), SendOutcome::Failed { code: RATE_EXCEEDED.into(), message: "HTTP 429".into() }),
            (
                503,
                fcm_error("UNAVAILABLE", "FCM is down", "UNAVAILABLE"),
                SendOutcome::Failed { code: SERVER_UNAVAILABLE.into(), message: "FCM is down".into() },
            ),
            (503, String::new(), SendOutcome::Failed { code: SERVER_UNAVAILABLE.into(), message: "HTTP 503".into() }),
            (
                500,
                fcm_error("INTERNAL", "Internal error", "INTERNAL"),
                SendOutcome::Failed { code: INTERNAL_ERROR.into(), message: "Internal error".into() },
            ),
            (
                401,
                fcm_error("THIRD_PARTY_AUTH_ERROR", "APNs auth failed", "THIRD_PARTY_AUTH_ERROR"),
                SendOutcome::Failed { code: THIRD_PARTY_AUTH_ERROR.into(), message: "APNs auth failed".into() },
            ),
            (
                401,
                json!({ "error": { "status": "UNAUTHENTICATED", "message": "Bad token" } }).to_string(),
                SendOutcome::Failed { code: UNKNOWN_ERROR.into(), message: "Bad token".into() },
            ),
            (
                500,
                "plain text failure".into(),
                SendOutcome::Failed { code: INTERNAL_ERROR.into(), message: "plain text failure".into() },
            ),
        ];
        for (status, body, expected) in cases {
            assert_eq!(map_fcm_error(status, &body), expected, "status {status}, body {body}");
        }
    }

    #[test]
    fn only_fcm_wording_of_a_bad_token_marks_it_dead() {
        let other_wording = "Invalid registration token field in message.apns";
        assert_eq!(
            map_fcm_error(400, &fcm_error("INVALID_ARGUMENT", other_wording, "INVALID_ARGUMENT")),
            SendOutcome::Failed { code: INVALID_ARGUMENT.into(), message: other_wording.into() }
        );
    }

    #[test]
    fn unknown_fcm_code_falls_back_to_status_name_then_http_status() {
        assert_eq!(
            map_fcm_error(500, &fcm_error("UNAVAILABLE", "m", "SOMETHING_NEW")),
            SendOutcome::Failed { code: SERVER_UNAVAILABLE.into(), message: "m".into() }
        );
        assert_eq!(
            map_fcm_error(429, &fcm_error("SOMETHING_ELSE", "m", "SOMETHING_NEW")),
            SendOutcome::Failed { code: RATE_EXCEEDED.into(), message: "m".into() }
        );
        // UNREGISTERED as a status name (not FCM's errorCode) is not a dead token.
        let o = map_fcm_error(404, &json!({ "error": { "status": "UNREGISTERED", "message": "m" } }).to_string());
        assert_eq!(o, SendOutcome::Failed { code: UNKNOWN_ERROR.into(), message: "m".into() });
    }

    #[test]
    fn messages_are_capped_on_a_character_boundary() {
        let long = "ž".repeat(MAX_MESSAGE_CHARS + 10);
        for body in [long.clone(), json!({ "error": { "status": "INTERNAL", "message": long } }).to_string()] {
            match map_fcm_error(500, &body) {
                SendOutcome::Failed { message, .. } => {
                    assert_eq!(message.chars().count(), MAX_MESSAGE_CHARS);
                    assert!(message.chars().all(|c| c == 'ž'));
                }
                other => panic!("unexpected outcome: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn http_error_response_is_mapped_through_send() {
        let http = Arc::new(FakeHttp::new());
        http.respond(&url(), 404, &fcm_error("NOT_FOUND", "gone", "UNREGISTERED"));
        assert_eq!(
            sender(http).send(json!({ "token": "dead" })).await,
            SendOutcome::InvalidToken(NOT_REGISTERED.into())
        );
    }
}

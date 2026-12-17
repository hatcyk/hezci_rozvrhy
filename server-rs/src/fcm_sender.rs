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
        let body = json!({ "message": message }).to_string();
        let request = HttpRequest::post(url, body)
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
/// `body` is the Google error JSON; a non-JSON body is used as the message as it is.
pub fn map_fcm_error(status: u16, body: &str) -> SendOutcome {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let error = parsed.as_ref().and_then(|v| v.get("error"));
    let status_name = error
        .and_then(|e| e.get("status"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let trimmed = body.trim();
            if trimmed.is_empty() { format!("HTTP {status}") } else { trimmed.to_string() }
        });
    // FCM's own errorCode wins over the generic gRPC-style status name.
    let fcm_code = error.and_then(fcm_error_code);
    let code = fcm_code.as_deref().or(status_name.as_deref());

    let failed = |code: &str| SendOutcome::Failed { code: code.to_string(), message: message.clone() };

    if status == 404 || code == Some("UNREGISTERED") {
        return SendOutcome::InvalidToken(NOT_REGISTERED.into());
    }
    match code {
        Some("INVALID_ARGUMENT") if message.to_lowercase().contains("registration token") => {
            SendOutcome::InvalidToken(INVALID_REGISTRATION_TOKEN.into())
        }
        Some("INVALID_ARGUMENT") => failed(INVALID_ARGUMENT),
        Some("SENDER_ID_MISMATCH") => failed(MISMATCHED_CREDENTIAL),
        Some("QUOTA_EXCEEDED") => failed(RATE_EXCEEDED),
        Some("UNAVAILABLE") => failed(SERVER_UNAVAILABLE),
        Some("INTERNAL") => failed(INTERNAL_ERROR),
        Some("THIRD_PARTY_AUTH_ERROR") => failed(THIRD_PARTY_AUTH_ERROR),
        // Unknown or missing code: fall back to the HTTP status.
        _ => match status {
            429 => failed(RATE_EXCEEDED),
            503 => failed(SERVER_UNAVAILABLE),
            500 => failed(INTERNAL_ERROR),
            _ => failed(UNKNOWN_ERROR),
        },
    }
}

/// `errorCode` of the `FcmError` entry in `error.details`.
fn fcm_error_code(error: &Value) -> Option<String> {
    error.get("details")?.as_array()?.iter().find_map(|detail| {
        if detail.get("@type")?.as_str()? == FCM_ERROR_TYPE {
            detail.get("errorCode")?.as_str().map(str::to_owned)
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
            (404, String::new(), SendOutcome::InvalidToken(NOT_REGISTERED.into())),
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

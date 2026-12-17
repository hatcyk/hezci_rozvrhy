//! Port of routes/csp-report.js: `POST /api/csp-report`, violation reports of the
//! Report-Only CSP (backend/security-headers.js, directive report-uri).
//!
//! Reports only go to the server log (Vercel -> Logs), one short line each, so it is
//! visible what the policy would block before it is enforced. Nothing is stored.
//! A per-process cap keeps a flood of fake reports from filling the log.
use crate::state::AppState;
use axum::{
    body::{to_bytes, Body},
    extract::{OriginalUri, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use url::Url;

/// Reports accepted per minute; the rest is answered with 204 but not logged.
pub const MAX_REPORTS_PER_MINUTE: usize = 60;
/// Express `limit: '10kb'` of the route's own JSON parser (csp-report, reports+json).
const CSP_BODY_LIMIT: usize = 10 * 1024;
/// Express `limit: '50kb'` of the app-wide JSON parser, which handles `application/json`
/// before the route sees the request.
const JSON_BODY_LIMIT: usize = 50 * 1024;
/// Reports taken from one request.
const MAX_REPORTS_PER_REQUEST: usize = 5;
const WINDOW_MS: i64 = 60_000;

/// Fixed one-minute window that counts the requests which reached the handler.
#[derive(Default)]
pub struct ReportLimiter {
    /// (window start in ms, requests counted in the window)
    window: Mutex<(i64, usize)>,
}

impl ReportLimiter {
    /// Counts one request; true while the current window is within the cap.
    pub fn admit(&self, now: i64) -> bool {
        let mut window = self.window.lock().unwrap_or_else(|e| e.into_inner());
        if now - window.0 > WINDOW_MS {
            *window = (now, 0);
        }
        window.1 += 1;
        window.1 <= MAX_REPORTS_PER_MINUTE
    }
}

pub fn router() -> Router<AppState> {
    let limiter = Arc::new(ReportLimiter::default());
    Router::new()
        .route(
            "/api/csp-report",
            post(move |State(state): State<AppState>, req: Request| {
                let limiter = limiter.clone();
                async move { post_report(state, limiter, req).await }
            }),
        )
        // Express answers other methods on this path with its 404 page, not 405.
        .method_not_allowed_fallback(not_found)
}

async fn post_report(state: AppState, limiter: Arc<ReportLimiter>, req: Request) -> Response {
    let now = state.clock.now().timestamp_millis();
    let (parts, body) = req.into_parts();
    let parsed = match parse_body(&media_type(&parts.headers), body).await {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    if limiter.admit(now) {
        for line in parsed.as_ref().map(report_lines).unwrap_or_default() {
            tracing::warn!("{}", line);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn not_found(method: Method, OriginalUri(uri): OriginalUri) -> Response {
    error_page(StatusCode::NOT_FOUND, &format!("Cannot {} {}", method, uri))
}

/// Media type of the Content-Type header without parameters, lower-cased.
fn media_type(headers: &HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Body limit for the media types Express parses; `None` for the others, which are not read.
fn body_limit(media_type: &str) -> Option<usize> {
    match media_type {
        "application/json" => Some(JSON_BODY_LIMIT),
        "application/csp-report" | "application/reports+json" => Some(CSP_BODY_LIMIT),
        _ => None,
    }
}

/// Mirrors body-parser's json parser in strict mode: an empty body means no report,
/// an object or array is parsed, anything else is a 400 (Express' default error page).
async fn parse_body(media_type: &str, body: Body) -> Result<Option<Value>, Response> {
    let Some(limit) = body_limit(media_type) else {
        return Ok(None);
    };
    let bytes = to_bytes(body, limit)
        .await
        .map_err(|_| error_page(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large"))?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let first = bytes.iter().find(|b| !b.is_ascii_whitespace());
    if !matches!(first, Some(&b'{') | Some(&b'[')) {
        return Err(error_page(StatusCode::BAD_REQUEST, "Bad Request"));
    }
    serde_json::from_slice::<Value>(&bytes)
        .map(Some)
        .map_err(|_| error_page(StatusCode::BAD_REQUEST, "Bad Request"))
}

/// Log lines for the reports of one request (at most five). A single report is the
/// `csp-report` member of the body; the Reporting API sends an array of `{ body }` items.
pub fn report_lines(body: &Value) -> Vec<String> {
    let reports: Vec<Option<&Value>> = match body {
        Value::Array(items) => items.iter().map(|r| field(r, "body")).collect(),
        _ => vec![field(body, "csp-report")],
    };
    reports
        .into_iter()
        .flatten()
        .filter(|r| is_truthy(r))
        .take(MAX_REPORTS_PER_REQUEST)
        .map(report_line)
        .collect()
}

fn report_line(report: &Value) -> String {
    let directive = first_truthy(&[
        field(report, "violated-directive"),
        field(report, "effective-directive"),
        field(report, "effectiveDirective"),
    ])
    .map(to_js_string)
    .unwrap_or_default();
    let blocked = first_truthy(&[field(report, "blocked-uri"), field(report, "blockedURL")]);
    let page = first_truthy(&[field(report, "document-uri"), field(report, "documentURL")]);

    let blocked_short = short(blocked);
    let blocked_text = if blocked_short.is_empty() {
        blocked.map(to_js_string).unwrap_or_default()
    } else {
        blocked_short
    };
    format!(
        "\u{1F6E1}\u{FE0F}  CSP report: {} blocked={} page={}",
        js_slice(&directive, 60),
        blocked_text,
        short(page)
    )
}

/// Origin and path of a URL (no query string, so no tokens in the log); other strings
/// are cut to 100 characters. Non-strings give an empty text.
fn short(value: Option<&Value>) -> String {
    let Some(Value::String(text)) = value else {
        return String::new();
    };
    match Url::parse(text) {
        Ok(url) => format!("{}{}", url.origin().ascii_serialization(), url.path()),
        Err(_) => js_slice(text, 100),
    }
}

/// Property of a JSON object; anything else has no properties.
fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map.get(key),
        _ => None,
    }
}

/// JavaScript truthiness of a JSON value.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// First truthy value of the candidates (the JS `a || b || c` chain).
fn first_truthy<'a>(candidates: &[Option<&'a Value>]) -> Option<&'a Value> {
    candidates.iter().flatten().copied().find(|v| is_truthy(v))
}

/// JavaScript `String(value)` for the JSON values that can appear in a report.
fn to_js_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => to_js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `String.prototype.slice(0, n)`, which counts UTF-16 code units.
fn js_slice(text: &str, n: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// Error page of Express' default handler (production form).
fn error_page(status: StatusCode, message: &str) -> Response {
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
    use crate::state::TestState;
    use axum::http::Request as HttpRequest;
    use chrono::{TimeZone, Utc};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn test_state() -> TestState {
        TestState::new(Config::default(), Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap())
    }

    async fn send(app: &Router, method: &str, content_type: Option<&str>, body: &str) -> (StatusCode, String) {
        let mut builder = HttpRequest::builder().method(method).uri("/api/csp-report");
        if let Some(ct) = content_type {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        let request = builder.body(Body::from(body.to_string())).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn csp_report() -> String {
        serde_json::json!({
            "csp-report": {
                "document-uri": "https://spsd-rozvrhy.vercel.app/?type=Teacher&id=UXYZ",
                "violated-directive": "script-src-elem",
                "blocked-uri": "https://evil.example/x.js?token=1"
            }
        })
        .to_string()
    }

    #[test]
    fn csp_report_line_has_no_query_strings() {
        let lines = report_lines(&serde_json::from_str(&csp_report()).unwrap());
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("script-src-elem blocked=https://evil.example/x.js page=https://spsd-rozvrhy.vercel.app/"), "{}", lines[0]);
        assert!(!lines[0].contains("UXYZ") && !lines[0].contains("token"));
    }

    #[test]
    fn reporting_api_array_uses_body_and_effective_directive() {
        let body = serde_json::json!([{
            "type": "csp-violation",
            "body": { "effectiveDirective": "connect-src", "blockedURL": "https://x.example/a", "documentURL": "https://spsd-rozvrhy.vercel.app/" }
        }]);
        let lines = report_lines(&body);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("connect-src blocked=https://x.example/a"), "{}", lines[0]);
    }

    #[test]
    fn at_most_five_reports_per_request() {
        let items: Vec<Value> = (0..8).map(|i| serde_json::json!({ "body": { "violated-directive": format!("d{i}") } })).collect();
        assert_eq!(report_lines(&Value::Array(items)).len(), 5);
    }

    #[test]
    fn non_url_values_are_cut_and_non_strings_are_empty() {
        let long = "x".repeat(150);
        let body = serde_json::json!({ "csp-report": { "blocked-uri": long, "document-uri": 42 } });
        let line = &report_lines(&body)[0];
        assert!(line.ends_with(&format!("blocked={} page=", "x".repeat(100))), "{line}");
        assert!(line.contains("CSP report:  blocked"), "{line}");
    }

    #[test]
    fn limiter_caps_one_window_and_resets_after_a_minute() {
        let limiter = ReportLimiter::default();
        for _ in 0..MAX_REPORTS_PER_MINUTE {
            assert!(limiter.admit(1_000));
        }
        assert!(!limiter.admit(1_000));
        assert!(limiter.admit(61_001), "next window admits again");
    }

    #[tokio::test]
    async fn router_answers_204_for_csp_and_reporting_api_types() {
        let t = test_state();
        let app = router().with_state(t.state.clone());
        assert_eq!(send(&app, "POST", Some("application/csp-report"), &csp_report()).await.0, StatusCode::NO_CONTENT);
        let reporting = r#"[{"type":"csp-violation","body":{"effectiveDirective":"connect-src"}}]"#;
        assert_eq!(send(&app, "POST", Some("application/reports+json"), reporting).await.0, StatusCode::NO_CONTENT);
        assert_eq!(send(&app, "POST", Some("application/json; charset=utf-8"), &csp_report()).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn router_keeps_answering_204_over_the_cap_and_after_the_window() {
        let t = test_state();
        let app = router().with_state(t.state.clone());
        for _ in 0..MAX_REPORTS_PER_MINUTE + 5 {
            assert_eq!(send(&app, "POST", Some("application/csp-report"), &csp_report()).await.0, StatusCode::NO_CONTENT);
        }
        t.clock.set(Utc.with_ymd_and_hms(2026, 12, 17, 12, 2, 0).unwrap());
        assert_eq!(send(&app, "POST", Some("application/csp-report"), &csp_report()).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn router_limits_body_size_per_content_type() {
        let t = test_state();
        let app = router().with_state(t.state.clone());
        let big = "x".repeat(20_000);
        let (status, body) = send(&app, "POST", Some("application/csp-report"), &big).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(body.contains("<pre>Payload Too Large</pre>"), "{body}");
        // application/json has the app-wide 50kb limit, so 20kb is still accepted
        assert_eq!(send(&app, "POST", Some("application/json"), &format!("[{}]", "0,".repeat(10_000) + "0")).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn router_rejects_malformed_json_with_400() {
        let t = test_state();
        let app = router().with_state(t.state.clone());
        let (status, body) = send(&app, "POST", Some("application/csp-report"), "{not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("<pre>Bad Request</pre>"), "{body}");
        assert_eq!(send(&app, "POST", Some("application/csp-report"), "\"text\"").await.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn router_ignores_other_content_types_and_empty_bodies() {
        let t = test_state();
        let app = router().with_state(t.state.clone());
        assert_eq!(send(&app, "POST", Some("text/plain"), "not json at all").await.0, StatusCode::NO_CONTENT);
        assert_eq!(send(&app, "POST", None, "").await.0, StatusCode::NO_CONTENT);
        assert_eq!(send(&app, "POST", Some("application/csp-report"), "").await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn router_answers_other_methods_with_express_404() {
        let t = test_state();
        let app = router().with_state(t.state.clone());
        let (status, body) = send(&app, "GET", None, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("<pre>Cannot GET /api/csp-report</pre>"), "{body}");
    }
}

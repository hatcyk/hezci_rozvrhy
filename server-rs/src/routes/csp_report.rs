//! Port of routes/csp-report.js: `POST /api/csp-report`, violation reports of the
//! Report-Only CSP (backend/security-headers.js, directive report-uri).
//!
//! Reports only go to the server log (Vercel -> Logs), one short line each, so it is
//! visible what the policy would block before it is enforced. Nothing is stored.
//! A per-process cap keeps a flood of fake reports from filling the log.
//!
//! Unlike the Node route, every logged value is length-limited and has its control
//! and line-separator characters escaped, so a forged report cannot add log lines
//! or terminal escape sequences (see PORTING.md, "Known differences").
use crate::bakalari_parser::js_number_to_string;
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
use std::fmt::Write as _;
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
/// Logged length of the directive (`String(directive).slice(0, 60)`), in UTF-16 units.
const MAX_DIRECTIVE_UNITS: usize = 60;
/// Logged length of the blocked and page values, in UTF-16 units. Node cuts only
/// non-URL strings; here every value is cut (URLs and the non-string fallback too).
const MAX_VALUE_UNITS: usize = 100;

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
        if now.saturating_sub(window.0) > WINDOW_MS {
            *window = (now, 0);
        }
        window.1 = window.1.saturating_add(1);
        window.1 <= MAX_REPORTS_PER_MINUTE
    }
}

pub fn router() -> Router<AppState> {
    let limiter = Arc::new(ReportLimiter::default());
    let handler = post(move |State(state): State<AppState>, req: Request| {
        let limiter = limiter.clone();
        async move { post_report(state, limiter, req).await }
    });
    Router::new()
        .route("/api/csp-report", handler.clone())
        // Express (non-strict routing) also matches one trailing slash
        .route("/api/csp-report/", handler)
        // Express answers other methods on this path with its 404 page, not 405.
        // (Set after the routes: it applies to the routes that exist at this point.)
        .method_not_allowed_fallback(not_found)
}

async fn post_report(state: AppState, limiter: Arc<ReportLimiter>, req: Request) -> Response {
    let now = state.clock.now().timestamp_millis();
    let (parts, body) = req.into_parts();
    let parsed = match parse_body(&parts.headers, body).await {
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

/// Express' final 404 page for a request no route answers: `Cannot GET /path`
/// (the path of the original URL, without the query string). Shared with the
/// other small routers, which answer unsupported methods the same way.
pub(crate) async fn not_found(method: Method, OriginalUri(uri): OriginalUri) -> Response {
    error_page(StatusCode::NOT_FOUND, &format!("Cannot {} {}", method, uri.path()))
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

/// `charset` parameter of the Content-Type header, lower-cased; None when absent or empty.
fn charset(headers: &HeaderMap) -> Option<String> {
    let content_type = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        let value = value.trim();
        let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
        (!value.is_empty()).then(|| value.to_ascii_lowercase())
    })
}

/// True when the body is sent without a content coding (no Content-Encoding, or
/// `identity`). body-parser inflates gzip/deflate/br; this port does not decode
/// bodies and answers 415 for every coding, as body-parser does for unknown ones.
fn is_identity_encoding(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::CONTENT_ENCODING).iter();
    match (values.next(), values.next()) {
        (None, _) => true,
        (Some(value), None) => value.as_bytes().is_empty() || value.as_bytes().eq_ignore_ascii_case(b"identity"),
        _ => false,
    }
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
/// Checked in body-parser's order: charset (415), content coding (415), size (413),
/// then the UTF-8 text (a leading BOM is dropped, invalid bytes become U+FFFD).
async fn parse_body(headers: &HeaderMap, body: Body) -> Result<Option<Value>, Response> {
    let Some(limit) = body_limit(&media_type(headers)) else {
        return Ok(None);
    };
    // body-parser decodes utf-* charsets with iconv; only UTF-8 is supported here
    // (browsers send no charset with reports).
    if charset(headers).is_some_and(|c| c != "utf-8") || !is_identity_encoding(headers) {
        return Err(error_page(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported Media Type"));
    }
    let bytes = to_bytes(body, limit)
        .await
        .map_err(|_| error_page(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large"))?;
    let decoded = String::from_utf8_lossy(&bytes);
    let text = decoded.strip_prefix('\u{FEFF}').unwrap_or(&decoded);
    if text.is_empty() {
        return Ok(None);
    }
    // strict mode looks at the first non-whitespace character (JSON whitespace only)
    let first = text.bytes().find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    if !matches!(first, Some(b'{') | Some(b'[')) {
        return Err(error_page(StatusCode::BAD_REQUEST, "Bad Request"));
    }
    serde_json::from_str::<Value>(text)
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

/// One log line: `String(directive).slice(0, 60)`, `short(blocked) || blocked` and
/// `short(page)` of the Node route, each cut and then escaped by `escape_for_log`.
fn report_line(report: &Value) -> String {
    let directive = first_truthy(&[
        field(report, "violated-directive"),
        field(report, "effective-directive"),
        field(report, "effectiveDirective"),
    ])
    .map(|value| js_string_prefix(value, MAX_DIRECTIVE_UNITS))
    .unwrap_or_default();
    let blocked = first_truthy(&[field(report, "blocked-uri"), field(report, "blockedURL")]);
    let page = first_truthy(&[field(report, "document-uri"), field(report, "documentURL")]);

    let blocked_short = short(blocked);
    let blocked_text = if blocked_short.is_empty() {
        // `|| blocked`: String() of a non-string value (Node logs it uncut)
        blocked.map(|value| js_string_prefix(value, MAX_VALUE_UNITS)).unwrap_or_default()
    } else {
        blocked_short
    };
    format!(
        "\u{1F6E1}\u{FE0F}  CSP report: {} blocked={} page={}",
        escape_for_log(&directive),
        escape_for_log(&blocked_text),
        escape_for_log(&short(page))
    )
}

/// Origin and path of a URL (no query string, so no tokens in the log); other strings
/// are cut to 100 UTF-16 units, and so is the URL text. Non-strings give an empty text.
fn short(value: Option<&Value>) -> String {
    let Some(Value::String(text)) = value else {
        return String::new();
    };
    match Url::parse(text) {
        Ok(url) => js_slice(&format!("{}{}", url.origin().ascii_serialization(), url.path()), MAX_VALUE_UNITS),
        Err(_) => js_slice(text, MAX_VALUE_UNITS),
    }
}

/// Makes a value safe for a one-line log entry: control characters (C0, DEL, C1
/// including U+0085), the line and paragraph separators U+2028/U+2029 and the
/// bidirectional formatting characters are written as `\n`, `\r`, `\t` or `\uXXXX`,
/// and a backslash as `\\`, so an escape in the log is never ambiguous.
fn escape_for_log(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control()
                || matches!(c, '\u{2028}' | '\u{2029}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') =>
            {
                // all of these are in the BMP, so four hex digits suffice
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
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

/// `String(value).slice(0, limit)` for the JSON values that can appear in a report.
/// Builds at most `limit` UTF-16 units, so a large array or many objects in a
/// report never turn into a large string first.
fn js_string_prefix(value: &Value, limit: usize) -> String {
    let mut out = Utf16Prefix::new(limit);
    write_js_string(value, &mut out);
    out.text
}

fn write_js_string(value: &Value, out: &mut Utf16Prefix) {
    match value {
        Value::String(s) => out.push_str(s),
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.as_f64().map_or_else(|| n.to_string(), js_number_to_string)),
        // Array.prototype.join: null elements are empty, nested arrays are joined too
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if out.is_full() {
                    return;
                }
                if index > 0 {
                    out.push_str(",");
                }
                if !item.is_null() {
                    write_js_string(item, out);
                }
            }
        }
        Value::Object(_) => out.push_str("[object Object]"),
    }
}

/// `String.prototype.slice(0, n)`, which counts UTF-16 code units.
fn js_slice(text: &str, n: usize) -> String {
    let mut out = Utf16Prefix::new(n);
    out.push_str(text);
    out.text
}

/// The first `limit` UTF-16 code units of the text pushed into it. A surrogate pair
/// cut in half becomes U+FFFD (how the lone surrogate of the JS slice is logged).
struct Utf16Prefix {
    text: String,
    units: usize,
    limit: usize,
}

impl Utf16Prefix {
    fn new(limit: usize) -> Self {
        Self { text: String::new(), units: 0, limit }
    }

    fn is_full(&self) -> bool {
        self.units >= self.limit
    }

    fn push_str(&mut self, s: &str) {
        for c in s.chars() {
            if self.is_full() {
                return;
            }
            let width = c.len_utf16();
            if self.units + width > self.limit {
                self.text.push('\u{FFFD}');
                self.units = self.limit;
                return;
            }
            self.text.push(c);
            self.units += width;
        }
    }
}

/// Error page of Express' default handler (production form).
pub(crate) fn error_page(status: StatusCode, message: &str) -> Response {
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
        // the page names the path without the query string, as finalhandler does
        let request = HttpRequest::builder().method("PUT").uri("/api/csp-report/?token=secret").body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let page = String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(page.contains("<pre>Cannot PUT /api/csp-report/</pre>"), "{page}");
    }

    #[test]
    fn control_characters_and_separators_are_escaped_after_cutting() {
        let body = serde_json::json!({ "csp-report": {
            "violated-directive": format!("{}\nX", "d".repeat(59)),
            "blocked-uri": "a\r\n\u{1b}[2J\u{0}\u{7f}\u{85}\u{2028}\u{2029}\u{202e}\\b",
            "document-uri": "p\tq"
        }});
        let line = &report_lines(&body)[0];
        // the cut keeps 60 units ("d" x 59 + "\n"); the newline is escaped afterwards
        assert!(line.contains(&format!("report: {}\\n blocked=", "d".repeat(59))), "{line}");
        assert!(line.contains(r"blocked=a\r\n\u001b[2J\u0000\u007f\u0085\u2028\u2029\u202e\\b page=p\tq"), "{line}");
        assert!(!line.chars().any(|c| c.is_control()), "{line:?}");
    }

    #[test]
    fn non_string_blocked_fallback_is_cut_too() {
        let items: Vec<Value> = (0..5000).map(|_| serde_json::json!({})).collect();
        let directive = vec!["x"; 100];
        let body = serde_json::json!({ "csp-report": { "blocked-uri": items, "violated-directive": directive } });
        let line = &report_lines(&body)[0];
        let blocked = line.split("blocked=").nth(1).and_then(|rest| rest.strip_suffix(" page=")).unwrap();
        assert_eq!(blocked.encode_utf16().count(), MAX_VALUE_UNITS);
        assert!(blocked.starts_with("[object Object],[object Object]"), "{blocked}");
        // String(["x", ...]).slice(0, 60) ends with the separator after the 30th "x"
        assert!(line.contains(&format!("report: {} blocked", "x,".repeat(30))), "{line}");
    }

    #[test]
    fn long_url_values_are_cut() {
        let url = format!("https://example.com/{}?q=1", "p".repeat(300));
        let line = &report_lines(&serde_json::json!({ "csp-report": { "document-uri": url } }))[0];
        let page = line.split("page=").nth(1).unwrap();
        assert_eq!(page.len(), MAX_VALUE_UNITS);
        assert!(page.starts_with("https://example.com/ppp"), "{page}");
    }

    #[test]
    fn js_string_prefix_matches_string_slice() {
        assert_eq!(js_string_prefix(&serde_json::json!([null, 1, [2, 3]]), 100), ",1,2,3");
        assert_eq!(js_string_prefix(&serde_json::json!(1e21), 100), "1e+21");
        assert_eq!(js_string_prefix(&serde_json::json!(1.0), 100), "1");
        assert_eq!(js_string_prefix(&serde_json::json!("😀😀"), 3), "😀\u{fffd}");
        assert_eq!(js_string_prefix(&serde_json::json!("abc"), 0), "");
    }

    #[tokio::test]
    async fn router_accepts_trailing_slash_bom_and_rejects_unsupported_codings() {
        let t = test_state();
        let app = router().with_state(t.state.clone());
        let request = |uri: &str, headers: &[(&str, &str)], body: Vec<u8>| {
            let mut builder = HttpRequest::builder().method("POST").uri(uri);
            for (name, value) in headers {
                builder = builder.header(*name, *value);
            }
            builder.body(Body::from(body)).unwrap()
        };
        let ct = ("content-type", "application/csp-report");
        let app_ref = &app;
        let status = |req: HttpRequest<Body>| {
            let app = app_ref.clone();
            async move { app.oneshot(req).await.unwrap().status() }
        };
        assert_eq!(status(request("/api/csp-report/", &[ct], csp_report().into_bytes())).await, StatusCode::NO_CONTENT);
        let mut bom = b"\xef\xbb\xbf".to_vec();
        bom.extend(csp_report().into_bytes());
        assert_eq!(status(request("/api/csp-report", &[ct], bom)).await, StatusCode::NO_CONTENT);
        assert_eq!(status(request("/api/csp-report", &[ct], b"\xef\xbb\xbf".to_vec())).await, StatusCode::NO_CONTENT);
        assert_eq!(status(request("/api/csp-report", &[ct], b"{\"a\":\"\xff\"}".to_vec())).await, StatusCode::NO_CONTENT);
        assert_eq!(status(request("/api/csp-report", &[ct], b"\x0c{}".to_vec())).await, StatusCode::BAD_REQUEST);
        for headers in [
            vec![("content-type", "application/csp-report; charset=iso-8859-1")],
            vec![("content-type", "application/json; charset=utf-16")],
            vec![ct, ("content-encoding", "gzip")],
            vec![ct, ("content-encoding", "foo")],
        ] {
            assert_eq!(status(request("/api/csp-report", &headers, csp_report().into_bytes())).await, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{headers:?}");
        }
        for headers in [
            vec![("content-type", "application/csp-report; charset=\"UTF-8\"")],
            vec![ct, ("content-encoding", "Identity")],
            vec![ct, ("content-encoding", "")],
            // not parsed at all, so neither charset nor coding matter
            vec![("content-type", "text/plain; charset=latin1"), ("content-encoding", "gzip")],
        ] {
            assert_eq!(status(request("/api/csp-report", &headers, csp_report().into_bytes())).await, StatusCode::NO_CONTENT, "{headers:?}");
        }
    }

    #[test]
    fn limiter_survives_extreme_clock_values() {
        let limiter = ReportLimiter::default();
        assert!(limiter.admit(i64::MIN));
        assert!(limiter.admit(i64::MAX));
    }
}

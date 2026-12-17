//! Production implementation of `ports::HttpFetch` (the Node backend uses axios,
//! see `backend/prefetch.js`).
//!
//! Choices, matching what the Node code relies on:
//! - rustls TLS, gzip decoding, default timeout 30 s (`HttpRequest::timeout_ms` overrides it).
//! - No cookie store. The Node code sets the `Cookie` header and parses `Set-Cookie` itself.
//! - Redirects are NOT followed. The Node login flow uses `maxRedirects: 0` and reads the
//!   `location` and `set-cookie` of the 3xx answer (the session cookie is often sent with
//!   the redirect); following it would replace those with the final response's headers.
//!   Callers that need axios' default (follow up to 5 redirects) must follow `location`
//!   themselves.
//! - A non-2xx status is a normal `HttpResponse`, never an error.
//! - The body is read up to `MAX_BODY_BYTES` (after gzip decoding); a bigger body is an
//!   `Upstream` error, so a broken or hostile server (or a gzip bomb) cannot exhaust memory.
//! - Error texts name the method and host only: paths, query strings and user info may
//!   carry secrets.

use crate::error::{AppError, AppResult};
use crate::ports::{HttpFetch, HttpRequest, HttpResponse};
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::Method;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::error::Error as _;
use std::time::Duration;

/// Timeout of a request that has no `timeout_ms`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest accepted response body, in bytes after decoding.
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Outgoing HTTP over reqwest. Cheap to clone (the inner client is shared).
#[derive(Clone)]
pub struct ReqwestHttp {
    client: reqwest::Client,
    max_body_bytes: usize,
}

impl ReqwestHttp {
    pub fn new() -> AppResult<Self> {
        let client = reqwest::Client::builder()
            .gzip(true)
            .redirect(Policy::none())
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .map_err(|e| AppError::Config(format!("HTTP client: {}", e.without_url())))?;
        Ok(Self { client, max_body_bytes: MAX_BODY_BYTES })
    }

    /// Another body size limit (tests use a small one).
    pub fn with_max_body_bytes(mut self, limit: usize) -> Self {
        self.max_body_bytes = limit;
        self
    }
}

fn parse_method(name: &str) -> AppResult<Method> {
    match name.to_ascii_uppercase().as_str() {
        "GET" => Ok(Method::GET),
        "POST" => Ok(Method::POST),
        "PUT" => Ok(Method::PUT),
        "PATCH" => Ok(Method::PATCH),
        "DELETE" => Ok(Method::DELETE),
        "HEAD" => Ok(Method::HEAD),
        other => Err(AppError::BadRequest(format!("unsupported HTTP method {other}"))),
    }
}

fn build_headers(pairs: &[(String, String)]) -> AppResult<HeaderMap> {
    let mut map = HeaderMap::with_capacity(pairs.len());
    for (name, value) in pairs {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| AppError::BadRequest(format!("invalid header name {name:?}")))?;
        let value = HeaderValue::from_str(value)
            .map_err(|_| AppError::BadRequest(format!("invalid value of header {name}")))?;
        map.append(name, value);
    }
    Ok(map)
}

/// Host of the URL only (no path or query: they may carry secrets).
fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "unknown host".to_string())
}

/// Response headers with lower-cased names. Repeated `set-cookie` headers are joined
/// with "\n"; other repeated headers with ", " (RFC 9110).
fn collect_headers(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for (name, value) in headers {
        let value = String::from_utf8_lossy(value.as_bytes());
        match out.entry(name.as_str().to_string()) {
            Entry::Occupied(mut entry) => {
                let separator = if name.as_str() == "set-cookie" { "\n" } else { ", " };
                let joined = entry.get_mut();
                joined.push_str(separator);
                joined.push_str(&value);
            }
            Entry::Vacant(entry) => {
                entry.insert(value.into_owned());
            }
        }
    }
    out
}

/// Maps a transport failure to `AppError::Upstream`, with a message in the spirit of
/// axios error codes: a timeout says "timeout", other failures say what they are.
fn transport_error(method: &Method, host: &str, timeout: Duration, err: reqwest::Error) -> AppError {
    if err.is_builder() {
        return AppError::BadRequest(format!("invalid request to {host}: {}", err.without_url()));
    }
    // Source chain (e.g. "Connection refused (os error 111)") without the URL.
    let mut detail = String::new();
    let mut source = err.source();
    while let Some(cause) = source {
        if !detail.is_empty() {
            detail.push_str(": ");
        }
        detail.push_str(&cause.to_string());
        source = cause.source();
    }
    if err.is_timeout() {
        return AppError::Upstream(format!(
            "timeout after {} ms: {method} {host}",
            timeout.as_millis()
        ));
    }
    let kind = if err.is_connect() { "connection error" } else { "network error" };
    if detail.is_empty() {
        AppError::Upstream(format!("{kind}: {method} {host}"))
    } else {
        AppError::Upstream(format!("{kind} ({detail}): {method} {host}"))
    }
}

#[async_trait]
impl HttpFetch for ReqwestHttp {
    async fn send(&self, request: HttpRequest) -> AppResult<HttpResponse> {
        let method = parse_method(&request.method)?;
        let host = host_of(&request.url);
        let headers = build_headers(&request.headers)?;
        let timeout = request.timeout_ms.map_or(DEFAULT_TIMEOUT, Duration::from_millis);

        let mut builder = self
            .client
            .request(method.clone(), &request.url)
            .headers(headers)
            .timeout(timeout);
        if let Some(body) = request.body {
            builder = builder.body(body);
        }

        let mut response = builder
            .send()
            .await
            .map_err(|e| transport_error(&method, &host, timeout, e))?;
        let status = response.status().as_u16();
        let headers = collect_headers(response.headers());
        // The timeout covers the body too, so a body cut short is an Upstream error as well.
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| transport_error(&method, &host, timeout, e))?
        {
            // `bytes.len() <= max_body_bytes` holds, so the subtraction cannot underflow.
            if chunk.len() > self.max_body_bytes - bytes.len() {
                return Err(AppError::Upstream(format!(
                    "response body larger than {} bytes: {method} {host}",
                    self.max_body_bytes
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        // Same as reqwest's `text()` without its `charset` feature: lossy UTF-8.
        let body = String::from_utf8_lossy(&bytes).into_owned();
        Ok(HttpResponse { status, headers, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::HttpRequest;
    use wiremock::matchers::{body_string, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client() -> ReqwestHttp {
        ReqwestHttp::new().expect("client builds")
    }

    #[tokio::test]
    async fn get_sends_header_and_returns_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rozvrh"))
            .and(header("user-agent", "test-agent"))
            .respond_with(ResponseTemplate::new(200).set_body_string("hello"))
            .expect(1)
            .mount(&server)
            .await;

        let url = format!("{}/rozvrh", server.uri());
        let response = client()
            .send(HttpRequest::get(url).header("User-Agent", "test-agent"))
            .await
            .expect("request succeeds");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "hello");
    }

    #[tokio::test]
    async fn post_sends_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/login"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .and(body_string("username=a&password=b"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .expect(1)
            .mount(&server)
            .await;

        let url = format!("{}/login", server.uri());
        let request = HttpRequest::post(url, "username=a&password=b")
            .header("Content-Type", "application/x-www-form-urlencoded");
        let response = client().send(request).await.expect("request succeeds");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "ok");
    }

    #[tokio::test]
    async fn non_2xx_is_a_normal_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not here"))
            .mount(&server)
            .await;

        let url = format!("{}/missing", server.uri());
        let response = client().send(HttpRequest::get(url)).await.expect("404 is not an error");
        assert_eq!(response.status, 404);
        assert_eq!(response.body, "not here");
    }

    #[tokio::test]
    async fn set_cookie_headers_are_joined_with_newline() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cookies"))
            .respond_with(
                ResponseTemplate::new(200)
                    .append_header("Set-Cookie", "a=1; Path=/")
                    .append_header("Set-Cookie", "b=two==; HttpOnly"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/cookies", server.uri());
        let response = client().send(HttpRequest::get(url)).await.expect("request succeeds");
        assert_eq!(
            response.headers.get("set-cookie").map(String::as_str),
            Some("a=1; Path=/\nb=two==; HttpOnly")
        );
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/login"))
            .respond_with(
                ResponseTemplate::new(302)
                    .append_header("Location", "/login")
                    .append_header("Set-Cookie", "session=s1"),
            )
            .expect(1)
            .mount(&server)
            .await;
        // The target must never be requested.
        Mock::given(method("GET"))
            .and(path("/login"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let url = format!("{}/login", server.uri());
        let response = client()
            .send(HttpRequest::post(url, "x=1"))
            .await
            .expect("3xx is a normal response");
        assert_eq!(response.status, 302);
        assert_eq!(response.headers.get("location").map(String::as_str), Some("/login"));
        assert_eq!(response.headers.get("set-cookie").map(String::as_str), Some("session=s1"));
    }

    #[tokio::test]
    async fn timeout_is_an_upstream_error_mentioning_timeout() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/slow"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
            .mount(&server)
            .await;

        let url = format!("{}/slow", server.uri());
        let mut request = HttpRequest::get(url);
        request.timeout_ms = Some(100);
        match client().send(request).await {
            Err(AppError::Upstream(message)) => {
                assert!(message.contains("timeout"), "message: {message}");
            }
            other => panic!("expected Upstream timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn connection_refused_is_an_upstream_error() {
        // Bind to get a free port on 127.0.0.1, then close it so nothing listens there.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind")
            .local_addr()
            .expect("addr")
            .port();
        let url = format!("http://127.0.0.1:{port}/nothing");
        match client().send(HttpRequest::get(url)).await {
            Err(AppError::Upstream(message)) => {
                assert!(!message.contains("timeout"), "message: {message}");
                assert!(message.contains("127.0.0.1"), "message: {message}");
            }
            other => panic!("expected Upstream connection error, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_method_is_rejected() {
        assert!(matches!(parse_method("TRACE"), Err(AppError::BadRequest(_))));
        assert_eq!(parse_method("patch").expect("patch"), Method::PATCH);
    }
}

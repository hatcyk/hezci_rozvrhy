//! http_client: reqwest implementation of HttpFetch against a wiremock server on 127.0.0.1.
mod common;

use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::http_client::ReqwestHttp;
use lepsi_rozvrh_server::ports::{HttpFetch, HttpRequest};
use std::time::{Duration, Instant};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client() -> ReqwestHttp {
    ReqwestHttp::new().expect("client")
}

fn req(m: &str, url: String) -> HttpRequest {
    HttpRequest { method: m.into(), url, ..Default::default() }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// A gzip stream holding `data` in one stored deflate block.
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    out.push(1);
    let len = data.len() as u16;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

async fn closed_port_url(path_and_query: &str) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}{path_and_query}")
}

#[tokio::test]
async fn methods_headers_and_body_are_sent() {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any()).respond_with(ResponseTemplate::new(200).set_body_string("ok")).mount(&server).await;
    let base = server.uri();
    for m in ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "post"] {
        let mut r = req(m, format!("{base}/m"));
        r.headers = vec![("X-Test".into(), "a b".into()), ("Cookie".into(), "sid=abc==; other=1".into())];
        if !matches!(m, "GET" | "HEAD") {
            r.body = Some(format!("body for {m}"));
        }
        let resp = client().send(r).await.unwrap_or_else(|e| panic!("{m}: {e:?}"));
        assert_eq!(resp.status, 200, "{m}");
    }
    let got = server.received_requests().await.unwrap();
    assert_eq!(got.len(), 7);
    let methods: Vec<String> = got.iter().map(|r| r.method.to_string()).collect();
    assert_eq!(methods, ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "POST"]);
    for r in &got {
        assert_eq!(r.headers.get("x-test").unwrap().to_str().unwrap(), "a b");
        assert_eq!(r.headers.get("cookie").unwrap().to_str().unwrap(), "sid=abc==; other=1");
    }
    assert_eq!(String::from_utf8_lossy(&got[1].body), "body for POST");
    assert_eq!(String::from_utf8_lossy(&got[2].body), "body for PUT");
    assert_eq!(String::from_utf8_lossy(&got[4].body), "body for DELETE");
    assert!(got[0].body.is_empty());
}

#[tokio::test]
async fn response_headers_are_lowercased_and_repeated_ones_joined() {
    let server = MockServer::start().await;
    Mock::given(path("/h"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Custom-Header", "Value")
                .append_header("Set-Cookie", "a=1; Path=/; HttpOnly")
                .append_header("Set-Cookie", "b=Zm9v==; Path=/")
                .append_header("Vary", "Accept")
                .append_header("Vary", "Cookie")
                .set_body_string("x"),
        )
        .mount(&server)
        .await;
    let resp = client().send(req("GET", format!("{}/h", server.uri()))).await.unwrap();
    assert_eq!(resp.headers.get("x-custom-header").map(String::as_str), Some("Value"));
    assert!(resp.headers.keys().all(|k| k == &k.to_lowercase()), "{:?}", resp.headers.keys());
    let cookies = resp.headers.get("set-cookie").expect("set-cookie");
    assert_eq!(cookies, "a=1; Path=/; HttpOnly\nb=Zm9v==; Path=/", "joined with newline, order kept");
    let vary = resp.headers.get("vary").unwrap();
    assert!(vary.contains("Accept") && vary.contains("Cookie"), "{vary}");
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let server = MockServer::start().await;
    for (i, status) in [301u16, 302, 303, 307, 308].into_iter().enumerate() {
        Mock::given(path(format!("/r{i}")))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("Location", "/target")
                    .insert_header("Set-Cookie", "sess=1; Path=/"),
            )
            .mount(&server)
            .await;
    }
    Mock::given(path("/target")).respond_with(ResponseTemplate::new(200).set_body_string("final")).mount(&server).await;
    for (i, status) in [301u16, 302, 303, 307, 308].into_iter().enumerate() {
        for m in ["GET", "POST"] {
            let mut r = req(m, format!("{}/r{i}", server.uri()));
            if m == "POST" {
                r.body = Some("a=b".into());
            }
            let resp = client().send(r).await.expect("3xx is a response, not an error");
            assert_eq!(resp.status, status, "{m}");
            assert_eq!(resp.headers.get("location").map(String::as_str), Some("/target"));
            assert_eq!(resp.headers.get("set-cookie").map(String::as_str), Some("sess=1; Path=/"));
        }
    }
    let hits = server.received_requests().await.unwrap().iter().filter(|r| r.url.path() == "/target").count();
    assert_eq!(hits, 0, "no redirect was followed");
}

#[tokio::test]
async fn cookies_are_not_stored_between_requests() {
    let server = MockServer::start().await;
    Mock::given(path("/set")).respond_with(ResponseTemplate::new(200).insert_header("Set-Cookie", "sid=1; Path=/")).mount(&server).await;
    Mock::given(path("/use")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
    let c = client();
    c.send(req("GET", format!("{}/set", server.uri()))).await.unwrap();
    c.send(req("GET", format!("{}/use", server.uri()))).await.unwrap();
    let got = server.received_requests().await.unwrap();
    assert!(got[1].headers.get("cookie").is_none(), "the caller manages the Cookie header");
}

#[tokio::test]
async fn error_statuses_are_normal_responses() {
    let server = MockServer::start().await;
    for status in [400u16, 401, 403, 404, 429, 500, 502, 503] {
        Mock::given(path(format!("/s{status}"))).respond_with(ResponseTemplate::new(status).set_body_string(format!("body {status}"))).mount(&server).await;
    }
    for status in [400u16, 401, 403, 404, 429, 500, 502, 503] {
        let resp = client().send(req("GET", format!("{}/s{status}", server.uri()))).await.expect("no error for non-2xx");
        assert_eq!(resp.status, status);
        assert_eq!(resp.body, format!("body {status}"));
    }
}

#[tokio::test]
async fn bodies_unicode_empty_gzip_and_invalid_utf8() {
    let server = MockServer::start().await;
    Mock::given(path("/cz")).respond_with(ResponseTemplate::new(200).set_body_string("Příliš žluťoučký kůň ěščřžýáíé")).mount(&server).await;
    Mock::given(path("/empty")).respond_with(ResponseTemplate::new(204)).mount(&server).await;
    Mock::given(method("HEAD")).and(path("/head")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
    Mock::given(path("/gz"))
        .respond_with(ResponseTemplate::new(200).insert_header("Content-Encoding", "gzip").set_body_bytes(gzip_stored("rozvrh \u{1F4DA}".as_bytes())))
        .mount(&server)
        .await;
    Mock::given(path("/bad")).respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'a', 0xE8, 0xFF, b'z'])).mount(&server).await;
    let c = client();
    let u = |p: &str| format!("{}{p}", server.uri());
    assert_eq!(c.send(req("GET", u("/cz"))).await.unwrap().body, "Příliš žluťoučký kůň ěščřžýáíé");
    let r = c.send(req("GET", u("/empty"))).await.unwrap();
    assert_eq!((r.status, r.body.as_str()), (204, ""));
    assert_eq!(c.send(req("HEAD", u("/head"))).await.unwrap().body, "");
    assert_eq!(c.send(req("GET", u("/gz"))).await.unwrap().body, "rozvrh \u{1F4DA}");
    let r = c.send(req("GET", u("/bad"))).await.expect("invalid UTF-8 must not fail the request");
    assert!(r.body.starts_with('a') && r.body.ends_with('z'));
}

#[tokio::test]
async fn timeout_is_reported_as_timeout_without_url_path() {
    let server = MockServer::start().await;
    Mock::given(path("/slow/secret-path")).respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3))).mount(&server).await;
    let mut r = req("GET", format!("{}/slow/secret-path?token=SECRETQ&k=v", server.uri()));
    r.timeout_ms = Some(300);
    let started = Instant::now();
    let err = client().send(r).await.expect_err("times out");
    assert!(started.elapsed() < Duration::from_secs(2), "timeout_ms honoured: {:?}", started.elapsed());
    let text = format!("{err} | {err:?}");
    assert!(matches!(err, AppError::Upstream(_)), "{text}");
    assert!(text.to_lowercase().contains("timeout") || text.to_lowercase().contains("timed out"), "{text}");
    assert!(!text.to_lowercase().contains("connect"), "a timeout is not a connection error: {text}");
    for secret in ["secret-path", "SECRETQ", "token=", "/slow"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

#[tokio::test]
async fn connection_error_is_reported_as_connection_error_without_url_path() {
    let url = closed_port_url("/login/secret-path?password=SECRETQ").await;
    let err = client().send(req("POST", url)).await.expect_err("refused");
    let text = format!("{err} | {err:?}");
    assert!(matches!(err, AppError::Upstream(_)), "{text}");
    let lower = text.to_lowercase();
    assert!(lower.contains("connect") || lower.contains("refused"), "{text}");
    assert!(!lower.contains("timeout") && !lower.contains("timed out"), "{text}");
    for secret in ["secret-path", "SECRETQ", "password=", "/login"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

#[tokio::test]
async fn userinfo_in_url_is_not_leaked() {
    let url = closed_port_url("/x").await.replace("http://", "http://admin:HUNTER2@");
    let err = client().send(req("GET", url)).await.expect_err("refused");
    let text = format!("{err} | {err:?}");
    assert!(!text.contains("HUNTER2"), "{text}");
}

#[tokio::test]
async fn invalid_requests_fail_cleanly_without_leaking() {
    let c = client();
    for (what, r) in [
        ("bad method", req("FROB", "http://127.0.0.1:1/x?s=SECRETQ".into())),
        ("empty method", req("", "http://127.0.0.1:1/x?s=SECRETQ".into())),
        ("bad url", req("GET", "not a url ?s=SECRETQ".into())),
        ("empty url", req("GET", String::new())),
        ("unsupported scheme", req("GET", "ftp://127.0.0.1/x?s=SECRETQ".into())),
        ("bad header name", HttpRequest { headers: vec![("bad name".into(), "v".into())], ..req("GET", "http://127.0.0.1:1/?s=SECRETQ".into()) }),
        ("bad header value", HttpRequest { headers: vec![("X".into(), "line\nbreak SECRETV".into())], ..req("GET", "http://127.0.0.1:1/".into()) }),
    ] {
        let err = c.send(r).await.expect_err(what);
        let text = format!("{err} | {err:?}");
        assert!(!text.contains("SECRETQ"), "{what}: {text}");
        assert!(!text.contains("SECRETV"), "{what}: header value leaked: {text}");
    }
}

#[tokio::test]
async fn oversized_bodies_are_upstream_errors_including_gzip_bombs() {
    let server = MockServer::start().await;
    let limit = 1024;
    Mock::given(path("/fits")).respond_with(ResponseTemplate::new(200).set_body_string("a".repeat(limit))).mount(&server).await;
    Mock::given(path("/big/secret-path")).respond_with(ResponseTemplate::new(200).set_body_string("a".repeat(limit + 1))).mount(&server).await;
    // Small on the wire, too big once decoded.
    let decoded = "b".repeat(4 * limit);
    let wire = gzip_stored(decoded.as_bytes());
    Mock::given(path("/gz"))
        .respond_with(ResponseTemplate::new(200).insert_header("Content-Encoding", "gzip").set_body_bytes(wire))
        .mount(&server)
        .await;
    let c = client().with_max_body_bytes(limit);
    let u = |p: &str| format!("{}{p}", server.uri());
    assert_eq!(c.send(req("GET", u("/fits"))).await.expect("exactly the limit").body.len(), limit);
    for p in ["/big/secret-path?token=SECRETQ", "/gz"] {
        let err = c.send(req("GET", u(p))).await.expect_err("over the limit");
        let text = format!("{err} | {err:?}");
        assert!(matches!(err, AppError::Upstream(_)), "{text}");
        assert!(text.contains("larger than"), "{text}");
        assert!(!text.contains("secret-path") && !text.contains("SECRETQ"), "{text}");
    }
    // The default limit is generous enough for any real page.
    const { assert!(lepsi_rozvrh_server::http_client::MAX_BODY_BYTES >= 8 * 1024 * 1024) };
}

#[tokio::test]
async fn usable_as_trait_object_and_concurrently() {
    let server = MockServer::start().await;
    Mock::given(path("/c")).respond_with(ResponseTemplate::new(200).set_body_string("ok").set_delay(Duration::from_millis(100))).mount(&server).await;
    let http: std::sync::Arc<dyn HttpFetch> = std::sync::Arc::new(client());
    let started = Instant::now();
    let mut handles = vec![];
    for _ in 0..10 {
        let h = http.clone();
        let url = format!("{}/c", server.uri());
        handles.push(tokio::spawn(async move { h.send(HttpRequest::get(url)).await }));
    }
    for h in handles {
        assert_eq!(h.await.unwrap().unwrap().body, "ok");
    }
    assert!(started.elapsed() < Duration::from_millis(900), "requests run concurrently");
}

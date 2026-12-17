//! The application as a whole: body parsing in front of every route, CORS, security headers,
//! 404 pages and the static files (cache rules of `vercel.json`, which the Node test also reads).
mod api_common;

use api_common::*;
use serde_json::{Value, json};
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// Every POST route of the API that reads a body: (path, needs the caller's token).
fn post_routes() -> Vec<(String, bool)> {
    vec![
        ("/api/auth".into(), false),
        ("/api/fcm/subscribe".into(), true),
        ("/api/fcm/unsubscribe".into(), true),
        ("/api/fcm/update-preferences".into(), true),
        ("/api/fcm/update-global-preferences".into(), true),
        (format!("/api/favorites/{A}"), true),
    ]
}

// --------------------------------------------------------------------------------------------
// body parsing (express.json({ limit: '50kb' }) sits in front of everything)
// --------------------------------------------------------------------------------------------

const BAD_REQUEST: &str = "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>Bad Request</pre>\n</body>\n</html>\n";

fn too_large() -> String {
    express_page("Payload Too Large")
}

#[tokio::test]
async fn malformed_json_is_a_400_page_on_every_post_route_even_with_a_valid_token() {
    let w = World::new(&[]);
    let token = w.login(A);
    for (path, _) in post_routes() {
        for body in ["{", "{\"a\":", "not json", "{'a':1}", "{\"a\":1,}", "5", "null", "\"str\"", "true", "{} x"] {
            let before = w.dump();
            let reply = w.send(Req::post(&path).auth(&token).json_text(body)).await;
            assert_eq!(reply.code(), 400, "{path} {body:?}: {}", reply.text());
            assert_eq!(reply.text(), BAD_REQUEST, "{path} {body:?}");
            assert_eq!(reply.header("content-type"), Some("text/html; charset=utf-8"));
            assert_eq!(w.dump(), before, "{path} {body:?}");
        }
    }
}

/// Node reads the body before any route code runs, so garbage JSON is a 400 for a caller
/// without a token as well. fcm and favorites in Rust authenticate first (a 401).
#[tokio::test]
async fn malformed_json_without_a_token_is_a_400_page_like_node() {
    let w = World::new(&[]);
    let mut wrong = Vec::new();
    for (path, _) in post_routes() {
        for req in [Req::post(&path).json_text("{"), Req::post(&path).bearer("garbage").json_text("{")] {
            let reply = w.send(req).await;
            if reply.code() != 400 || reply.text() != BAD_REQUEST {
                wrong.push(format!("POST {path}: Node 400 Bad Request page, Rust {}", reply.code()));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_body_over_50_kb_is_a_413_page_even_without_a_token_like_node() {
    let w = World::new(&[]);
    let token = w.login(A);
    let big = |n: usize| format!("{{\"pad\":\"{}\"}}", "x".repeat(n - "{\"pad\":\"\"}".len()));
    let mut wrong = Vec::new();
    for (path, _) in post_routes() {
        for with_token in [true, false] {
            let mut req = Req::post(&path).json_text(&big(51_201));
            if with_token {
                req = req.auth(&token);
            }
            let before = w.dump();
            let reply = w.send(req).await;
            if reply.code() != 413 || reply.text() != too_large() {
                wrong.push(format!("POST {path} token={with_token}: Node 413 page, Rust {}", reply.code()));
            }
            assert_eq!(w.dump(), before);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_body_of_exactly_51200_bytes_still_gets_to_the_route() {
    let w = World::new(&[]);
    let token = w.login(A);
    let body = format!("{{\"pad\":\"{}\"}}", "x".repeat(51_200 - "{\"pad\":\"\"}".len()));
    assert_eq!(body.len(), 51_200);
    let reply = w.send(Req::post("/api/auth").json_text(&body)).await;
    assert_eq!(reply.code(), 200, "{}", reply.text());
    let reply = w.send(Req::post("/api/fcm/subscribe").auth(&token).json_text(&body)).await;
    assert_eq!(reply.code(), 400, "past the parser, the route's own validation: {}", reply.text());
    assert_ne!(reply.text(), too_large());
}

/// Node runs `express.json` for every request, so GET routes and the scheduler answer a broken JSON
/// body with 400 before they look at the secret; the Rust cron routes and process-changes never read it.
#[tokio::test]
async fn malformed_json_in_front_of_get_and_cron_routes_is_a_400_like_node() {
    let w = World::new(&[]);
    let mut wrong = Vec::new();
    for (method, path) in [
        ("GET", "/api/status".to_string()),
        ("GET", "/api/cron/cleanup".to_string()),
        ("GET", "/api/cron/prefetch".to_string()),
        ("POST", "/api/fcm/process-changes".to_string()),
        ("GET", format!("/api/fcm/preferences/{A}")),
        ("GET", format!("/api/favorites/{A}")),
        ("GET", "/nope".to_string()),
    ] {
        let before = w.dump();
        let reply = w.send(Req::new(method, &path).bearer(SECRET).json_text("{")).await;
        if reply.code() != 400 || reply.text() != BAD_REQUEST {
            wrong.push(format!("{method} {path}: Node 400 Bad Request page, Rust {}", reply.code()));
        }
        if w.dump() != before || w.pushes() != 0 {
            wrong.push(format!("{method} {path}: Node runs nothing, Rust ran the route with the broken body"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_413_body_in_front_of_get_and_cron_routes_is_a_413_like_node() {
    let w = World::new(&[]);
    let big = format!("{{\"pad\":\"{}\"}}", "x".repeat(60_000));
    let mut wrong = Vec::new();
    for (method, path) in [("GET", "/api/status"), ("GET", "/api/cron/cleanup"), ("POST", "/api/fcm/process-changes")] {
        let reply = w.send(Req::new(method, path).bearer(SECRET).json_text(&big)).await;
        if reply.code() != 413 || reply.text() != too_large() {
            wrong.push(format!("{method} {path}: Node 413 page, Rust {}", reply.code()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What Node accepts as a body (probe5): BOM, case of the type, charset, +json, whitespace, an empty body.
#[tokio::test]
async fn content_type_and_body_variants_follow_express_json() {
    let w = World::new(&[]);
    let cases: Vec<(&str, Vec<u8>, u16)> = vec![
        ("application/json", b"\xEF\xBB\xBF{}".to_vec(), 200),
        ("APPLICATION/JSON", b"{}".to_vec(), 200),
        ("application/json; charset=utf-8", b"{}".to_vec(), 200),
        ("application/json; charset=latin1", b"{}".to_vec(), 415),
        ("application/vnd.api+json", b"{\"a\":".to_vec(), 200),
        ("application/json", b"{} ".to_vec(), 200),
        ("application/json", b"   ".to_vec(), 400),
        ("application/json", b" \n{}".to_vec(), 200),
        ("application/json", Vec::new(), 200),
        ("application/json", b"[]".to_vec(), 200),
        ("application/json, text/plain", b"{}".to_vec(), 200),
        ("application/json; charset=utf-16le", b"{}".to_vec(), 400),
    ];
    let mut wrong = Vec::new();
    for (content_type, body, status) in cases {
        let reply = w.send(Req::post("/api/auth").h("content-type", content_type).raw(&body)).await;
        if reply.code() != status {
            wrong.push(format!("{content_type} {body:?}: Node {status}, Rust {}", reply.code()));
        }
    }
    let reply = w.send(Req::post("/api/auth").h("content-type", "application/json").h("content-encoding", "gzip").raw(b"{}")).await;
    if reply.code() != 400 {
        wrong.push(format!("gzip without gzip data: Node 400, Rust {}", reply.code()));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // other types are not parsed: the route sees an empty body
    for content_type in ["text/plain", "application/x-www-form-urlencoded"] {
        let reply = w.send(Req::post("/api/auth").h("content-type", content_type).raw(b"{")).await;
        assert_eq!(reply.code(), 200, "{content_type}: {}", reply.text());
    }
}

// --------------------------------------------------------------------------------------------
// CORS
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn cors_headers_on_every_kind_of_response() {
    let w = World::new(&[]);
    let token = w.login(A);
    let origin = "http://localhost:3000";
    let requests: Vec<(&str, Req)> = vec![
        ("status", Req::get("/api/status")),
        ("401", Req::post("/api/fcm/subscribe").json(&json!({}))),
        ("400", Req::post("/api/auth").json_text("{")),
        ("404", Req::get("/api/nope")),
        ("403", Req::get(&format!("/api/fcm/preferences/{B}")).auth(&token)),
        ("cron 401", Req::get("/api/cron/cleanup")),
    ];
    for (name, req) in requests {
        let reply = w.send(req.h("origin", origin)).await;
        assert_eq!(reply.header("access-control-allow-origin"), Some(origin), "{name}");
        assert!(reply.header("vary").unwrap_or_default().to_lowercase().contains("origin"), "{name}");
        assert_eq!(reply.header("access-control-allow-credentials"), None, "{name}");
    }
    for foreign in ["https://evil.example", "null", "http://localhost:3001", "http://localhost:3000/", "HTTP://LOCALHOST:3000", "http://localhost"] {
        let reply = w.send(Req::get("/api/status").h("origin", foreign)).await;
        assert_eq!(reply.code(), 200, "{foreign}: still served");
        assert_eq!(reply.header("access-control-allow-origin"), None, "{foreign}");
        assert!(reply.header("vary").unwrap_or_default().to_lowercase().contains("origin"));
    }
    let reply = w.send(Req::get("/api/status")).await;
    assert_eq!(reply.header("access-control-allow-origin"), None);
    assert!(reply.header("vary").unwrap_or_default().to_lowercase().contains("origin"));
}

#[tokio::test]
async fn preflights_are_204_for_every_origin_and_path() {
    let w = World::new(&[]);
    for path in ["/api/fcm/subscribe", "/api/auth", "/api/status", "/api/nope", "/", "/api/cron/cleanup", "/api/debug/users"] {
        for origin in [Some("http://localhost:3000"), Some("https://evil.example"), None] {
            let mut req = Req::options(path).h("access-control-request-method", "POST").h("access-control-request-headers", "authorization,content-type");
            if let Some(o) = origin {
                req = req.h("origin", o);
            }
            let reply = w.send(req).await;
            assert_eq!(reply.code(), 204, "{path} {origin:?}");
            assert!(reply.text().is_empty());
            assert_eq!(reply.header("access-control-allow-methods"), Some("GET,HEAD,PUT,PATCH,POST,DELETE"));
            assert_eq!(reply.header("access-control-allow-headers"), Some("Content-Type,Authorization"), "the list of the app, not the browser's request");
            assert_eq!(
                reply.header("access-control-allow-origin"),
                origin.filter(|o| o.contains("localhost")),
                "{path} {origin:?}"
            );
            assert!(reply.header("vary").unwrap_or_default().to_lowercase().contains("origin"));
        }
    }
    // a preflight runs nothing: no auth, no store access
    let before = w.dump();
    let reply = w.send(Req::options("/api/cron/cleanup").h("origin", "http://localhost:3000")).await;
    assert_eq!(reply.code(), 204);
    assert_eq!(w.dump(), before);
}

#[tokio::test]
async fn cors_origins_come_from_the_environment() {
    let w = World::new(&[]);
    // default list: the two dev origins; a configured list replaces it (checked on the real config parser)
    use lepsi_rozvrh_server::routes::parse_cors_origins;
    assert_eq!(parse_cors_origins(None), vec!["http://localhost:3000", "http://127.0.0.1:3000"]);
    assert_eq!(parse_cors_origins(Some(" https://a.example/ , https://b.example ,, ")), vec!["https://a.example", "https://b.example"]);
    assert_eq!(parse_cors_origins(Some("")), vec!["http://localhost:3000", "http://127.0.0.1:3000"]);
    let _ = w;
}

// --------------------------------------------------------------------------------------------
// security headers
// --------------------------------------------------------------------------------------------

fn static_world(vars: &[(&str, &str)]) -> World {
    let mut all = NODE_TEST_ENV.to_vec();
    all.extend_from_slice(vars);
    World::bare(&all, evening(), Some(root().join("public")))
}

fn assert_security_headers(reply: &Reply, label: &str) {
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"), "{label}");
    assert_eq!(reply.header("referrer-policy"), Some("strict-origin-when-cross-origin"), "{label}");
    assert!(reply.header("permissions-policy").unwrap_or_default().contains("camera=()"), "{label}");
    assert!(reply.header("content-security-policy-report-only").is_some() || reply.header("content-security-policy").is_some(), "{label}");
    assert_eq!(reply.header("x-powered-by"), None, "{label}");
    assert_eq!(reply.header("server"), None, "{label}");
    assert_eq!(reply.header("strict-transport-security"), None, "{label}: only on production HTTPS");
}

#[tokio::test]
async fn security_headers_are_on_every_kind_of_response() {
    let w = static_world(&[]);
    let token = w.login(A);
    let requests: Vec<(&str, Req)> = vec![
        ("json", Req::get("/api/status")),
        ("401", Req::post("/api/fcm/subscribe").json(&json!({}))),
        ("403", Req::get(&format!("/api/fcm/preferences/{B}")).auth(&token)),
        ("400 page", Req::post("/api/auth").json_text("{")),
        ("413 page", Req::post("/api/auth").json_text(&format!("{{\"p\":\"{}\"}}", "x".repeat(60_000)))),
        ("404 page", Req::get("/api/nope")),
        ("preflight", Req::options("/api/auth").h("origin", "http://localhost:3000")),
        ("503", Req::get("/api/cron/cleanup")),
        ("index", Req::get("/")),
        ("css", Req::get("/css/app.css")),
        ("png", Req::get("/favicon.png")),
        ("missing static", Req::get("/missing.js")),
        ("admin", Req::get("/admin")),
        ("admin.html", Req::get("/admin.html")),
        ("HEAD", Req::new("HEAD", "/api/status")),
    ];
    for (name, req) in requests {
        let reply = w.send(req).await;
        assert_security_headers(&reply, name);
    }
    // a 429 from a limiter
    let limited = World::new(&[]);
    let mut last = None;
    for _ in 0..70 {
        let token = limited.login(A);
        let reply = limited.send(Req::post("/api/fcm/unsubscribe").auth(&token).json(&json!({ "userId": A }))).await;
        if reply.code() == 429 {
            last = Some(reply);
            break;
        }
    }
    let reply = last.expect("the write limit was reached");
    assert_security_headers(&reply, "429");
}

#[tokio::test]
async fn admin_pages_are_not_cached_and_have_the_strict_policy() {
    let w = static_world(&[]);
    let mut wrong = Vec::new();
    for path in ["/admin", "/admin/", "/admin.html", "/admin/x"] {
        let reply = w.send(Req::get(path)).await;
        assert_eq!(reply.code(), if path == "/admin/x" { 404 } else { 200 }, "{path}");
        assert!(reply.header("content-security-policy").unwrap_or_default().contains("default-src 'none'"), "{path}");
        assert_eq!(reply.header("x-robots-tag"), Some("noindex, nofollow"));
        if reply.header("cache-control") != Some("no-cache") {
            wrong.push(format!("{path}: Node no-cache, Rust {:?}", reply.header("cache-control")));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let normal = w.send(Req::get("/")).await;
    assert!(normal.header("content-security-policy").is_none(), "the app's policy is report-only");
    assert!(normal.header("x-robots-tag").is_none());
}

#[tokio::test]
async fn hsts_only_on_a_production_https_server() {
    for (vars, forwarded, want) in [
        (vec![("NODE_ENV", "production"), ("CRON_SECRET", SECRET)], Some("https"), true),
        (vec![("NODE_ENV", "production"), ("CRON_SECRET", SECRET)], Some("http"), false),
        (vec![("NODE_ENV", "production"), ("CRON_SECRET", SECRET)], None, false),
        (vec![("NODE_ENV", "test")], Some("https"), false),
        (vec![("NODE_ENV", "production"), ("CRON_SECRET", SECRET), ("VERCEL", "1")], Some("https"), false),
    ] {
        let w = World::bare(&vars, evening(), None);
        let mut req = Req::get("/api/status");
        if let Some(proto) = forwarded {
            req = req.h("x-forwarded-proto", proto);
        }
        let reply = w.send(req).await;
        assert_eq!(reply.header("strict-transport-security").is_some(), want, "{vars:?} {forwarded:?}");
    }
}

// --------------------------------------------------------------------------------------------
// 404 pages
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn unknown_paths_methods_and_removed_routes_are_the_express_404_page() {
    let w = World::new(&[]);
    let token = w.login(A);
    for (method, path) in [
        ("GET", "/api"),
        ("GET", "/api/"),
        ("GET", "/api/nope"),
        ("GET", "/api/prefetch/status"),
        ("POST", "/api/prefetch/trigger"),
        ("GET", "/api/prefetch/trigger"),
        ("PUT", "/api/auth"),
        ("GET", "/api/auth"),
        ("DELETE", "/api/fcm/subscribe"),
        ("GET", "/api/fcm/subscribe"),
        ("POST", &format!("/api/fcm/preferences/{A}")),
        ("PUT", "/api/status"),
        ("PATCH", &format!("/api/favorites/{A}")),
        ("DELETE", &format!("/api/favorites/{A}")),
        ("GET", "/api/debug/users"),
        ("GET", "/api/cron/nope"),
        ("GET", "/api/fcm"),
        ("GET", "/api/fcm/preferences"),
        ("GET", "/api/fcm/preferences/"),
        ("GET", "/api/favorites"),
        ("GET", "/api/%"),
        ("GET", "/.env"),
        ("GET", "/api/..%2f..%2fCargo.toml"),
    ] {
        let reply = w.send(Req::new(method, path).auth(&token)).await;
        assert_eq!(reply.code(), 404, "{method} {path}: {}", reply.text());
        assert_eq!(reply.header("content-type"), Some("text/html; charset=utf-8"), "{method} {path}");
        assert!(reply.text().starts_with("<!DOCTYPE html>"), "{method} {path}");
    }
}

// --------------------------------------------------------------------------------------------
// static files: the cache rules of vercel.json (test/cache-headers.test.js, on the Rust server)
// --------------------------------------------------------------------------------------------

/// Cache-Control vercel.json gives the path, or None for the CDN default.
fn vercel_cache_control(vercel: &Value, pathname: &str, query: &[(&str, &str)]) -> Option<String> {
    for rule in vercel["headers"].as_array().unwrap() {
        let source = rule["source"].as_str().unwrap();
        if !regex::Regex::new(&format!("^{source}$")).unwrap().is_match(pathname) {
            continue;
        }
        if let Some(has) = rule.get("has") {
            let all = has.as_array().unwrap().iter().all(|h| query.iter().any(|(k, _)| h["key"] == *k));
            if !all {
                continue;
            }
        }
        if let Some(header) = rule["headers"].as_array().unwrap().iter().find(|h| h["key"] == "Cache-Control") {
            return header["value"].as_str().map(str::to_string);
        }
    }
    None
}

#[tokio::test]
async fn static_files_are_cached_like_vercel_json_says() {
    let vercel: Value = serde_json::from_str(&std::fs::read_to_string(root().join("vercel.json")).unwrap()).unwrap();
    let html = std::fs::read_to_string(root().join("public/index.html")).unwrap();
    let hash = |prefix: &str| -> String {
        let at = html.find(prefix).expect(prefix) + prefix.len();
        html[at..].chars().take_while(|c| c.is_ascii_hexdigit()).collect()
    };
    let js = hash("js/app.js?v=");
    let css = hash("css/app.css?v=");
    let w = static_world(&[]);
    let paths = [
        format!("/js/app.js?v={js}"),
        format!("/css/app.css?v={css}"),
        "/js/app.js".to_string(),
        "/css/app.css".to_string(),
        "/js/app.js.map".to_string(),
        "/firebase-messaging-sw.js".to_string(),
        "/manifest.webmanifest".to_string(),
        "/icon-g-192.png".to_string(),
        "/icon-g-512.png".to_string(),
        "/icon-g-maskable-512.png".to_string(),
        "/favicon.png".to_string(),
        "/".to_string(),
        "/index.html".to_string(),
        "/icons.svg".to_string(),
    ];
    for p in paths {
        let (pathname, query) = p.split_once('?').unwrap_or((&p, ""));
        let pairs: Vec<(&str, &str)> = query.split('&').filter(|s| !s.is_empty()).map(|kv| kv.split_once('=').unwrap_or((kv, ""))).collect();
        let reply = w.send(Req::get(&p)).await;
        if pathname == "/js/app.js.map" && reply.code() == 404 {
            continue; // not shipped in the repository
        }
        assert_eq!(reply.code(), 200, "{p}");
        let got = reply.header("cache-control");
        match vercel_cache_control(&vercel, pathname, &pairs) {
            Some(want) => assert_eq!(got, Some(want.as_str()), "{p}: the same as on Vercel"),
            None => {
                let got = got.unwrap_or_default();
                assert!(got.contains("max-age=0"), "{p}: revalidated ({got})");
                assert!(!got.contains("immutable"), "{p}");
            }
        }
    }
}

#[tokio::test]
async fn static_serving_does_not_leave_the_public_directory() {
    let w = static_world(&[]);
    for path in [
        "/../Cargo.toml",
        "/..%2fCargo.toml",
        "/%2e%2e/Cargo.toml",
        "/js/../../Cargo.toml",
        "/js/%2e%2e/%2e%2e/Cargo.toml",
        "/..%5cCargo.toml",
        "/.env",
        "/%00",
        "/js/app.js%00.png",
    ] {
        let reply = w.send(Req::get(path)).await;
        assert!(reply.code() == 404 || reply.code() == 400 || reply.code() == 403, "{path}: {}", reply.code());
        assert!(!reply.text().contains("[package]"), "{path} served a file outside public/");
        assert!(!reply.text().contains("FIREBASE") || reply.code() != 200, "{path}");
    }
}

#[tokio::test]
async fn static_files_answer_get_and_head_only_and_the_api_wins_over_files() {
    let w = static_world(&[]);
    let get = w.send(Req::get("/index.html")).await;
    assert_eq!(get.code(), 200);
    assert!(get.header("content-type").unwrap_or_default().starts_with("text/html"));
    let head = w.send(Req::new("HEAD", "/index.html")).await;
    assert_eq!(head.code(), 200);
    assert!(head.text().is_empty());
    let post = w.send(Req::post("/index.html").json(&json!({}))).await;
    assert_eq!(post.code(), 404);
    // /api is never answered by a file, and the 404 page keeps its security headers
    let api = w.send(Req::get("/api/status")).await;
    assert_eq!(api.header("content-type"), Some("application/json; charset=utf-8"));
}

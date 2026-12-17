//! HTTP routes (routes/*.js). `routes/index.js` is ported in this file.
pub mod admin;
pub mod auth;
pub mod cron;
pub mod csp_report;
pub mod debug;
pub mod favorites;
pub mod fcm;
pub mod groups;
pub mod ical;
pub mod new_users;
pub mod status;
pub mod validation;

use crate::config::Config;
use crate::js_compat::js_trim;
use crate::routes::csp_report::{error_page, not_found};
use crate::security_headers::{CspPolicy, build_app_csp, inline_script_hashes, security_headers};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::{Extension, Router};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::Service;
use tower_http::services::ServeDir;

/// Foreign browser origins allowed when `CORS_ORIGINS` is not set.
pub const DEFAULT_CORS_ORIGINS: [&str; 2] = ["http://localhost:3000", "http://127.0.0.1:3000"];

/// The arguments of the JS `createApp({ corsOrigins, staticDir })`.
#[derive(Debug, Clone)]
pub struct AppOptions {
    pub cors_origins: Vec<String>,
    /// Directory of the frontend (`public/`); `None` serves the API only.
    pub static_dir: Option<PathBuf>,
}

impl AppOptions {
    /// `CORS_ORIGINS` from the environment and `STATIC_DIR` (default `public` in the working directory).
    pub fn from_config(config: &Config) -> Self {
        let static_dir = match config.var("STATIC_DIR") {
            Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
            _ => {
                let public = PathBuf::from("public");
                public.is_dir().then_some(public)
            }
        };
        Self {
            cors_origins: parse_cors_origins(config.var("CORS_ORIGINS")),
            static_dir,
        }
    }
}

/// JS `parseCorsOrigins(value)`.
pub fn parse_cors_origins(value: Option<&str>) -> Vec<String> {
    match value {
        Some(list) if !js_trim(list).is_empty() => list
            .split(',')
            .map(|origin| js_trim(origin).trim_end_matches('/'))
            .filter(|origin| !origin.is_empty())
            .map(str::to_string)
            .collect(),
        _ => DEFAULT_CORS_ORIGINS.iter().map(|origin| origin.to_string()).collect(),
    }
}

/// JS `listenHost(env)`.
pub fn listen_host(config: &Config) -> String {
    let host = js_trim(config.var("HOST").unwrap_or_default());
    if !host.is_empty() {
        return host.to_string();
    }
    // `env.VERCEL` is truthy: set and not the empty string.
    if config.var("VERCEL").is_some_and(|value| !value.is_empty()) {
        "0.0.0.0".to_string()
    } else {
        "127.0.0.1".to_string()
    }
}

/// Cache-Control values of backend/static-cache (the JS `IMMUTABLE` and `ICONS`).
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const ICONS: &str = "public, max-age=3600, stale-while-revalidate=86400";
/// express.static's default for every other file.
const DEFAULT_CACHE: &str = "public, max-age=0";

/// JS `staticCacheHeaders`: the Cache-Control of a file of `public/`, given its path
/// relative to that directory. `None` keeps the express.static default.
fn static_cache_control(relative: &str, versioned: bool) -> Option<&'static str> {
    match relative {
        // long-lived only with the content hash (?v=…)
        "css/app.css" | "js/app.js" => versioned.then_some(IMMUTABLE),
        "firebase-messaging-sw.js" | "js/app.js.map" => Some("no-cache"),
        _ if relative.ends_with(".webmanifest") => Some("no-cache"),
        _ if relative.ends_with(".png") || relative.ends_with(".ico") => Some(ICONS),
        _ => None,
    }
}

/// `req.query.v !== undefined`: the query string has a `v` key, with or without a value.
fn has_version_query(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        query.split('&').any(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            urlencoding::decode(key).is_ok_and(|key| key == "v")
        })
    })
}

/// Static files of `public/` (express.static) as a service.
#[derive(Clone)]
struct StaticFiles(ServeDir);

/// Serves the frontend like express.static, with the Cache-Control rules of JS
/// `staticCacheHeaders`, and `/admin` as admin.html. Unknown files and dot-paths fall
/// through to the API routes and then the 404 page, as in Express.
async fn serve_static(State(mut files): State<StaticFiles>, request: Request, next: Next) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return next.run(request).await;
    }
    let decoded = match urlencoding::decode(request.uri().path()) {
        Ok(path) => path.into_owned(),
        // express.static answers a malformed escape with 400
        Err(_) => return error_page(StatusCode::BAD_REQUEST, "Bad Request"),
    };
    // express.static ignores dot-files and answers `..` with 403; both fall through
    // to the 404 page. Such paths never reach the disk.
    if decoded.split('/').any(|segment| segment.starts_with('.')) {
        return next.run(request).await;
    }
    let admin = decoded == "/admin" || decoded == "/admin/";
    let relative = decoded.trim_start_matches('/');
    let versioned = has_version_query(request.uri().query());

    let (parts, body) = request.into_parts();
    let mut probe = Request::from_parts(parts.clone(), Body::empty());
    if admin {
        *probe.uri_mut() = Uri::from_static("/admin.html");
    }
    let served = match files.0.call(probe).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    if served.status() == StatusCode::NOT_FOUND {
        return next.run(Request::from_parts(parts, body)).await;
    }
    let mut response = served.map(Body::new);
    // ServeDir answers a directory without the trailing slash with 307, express.static with 301.
    if response.status() == StatusCode::TEMPORARY_REDIRECT {
        *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
    }
    // Redirects carry no Cache-Control in express.static. /admin keeps the no-cache of the
    // security headers (express' sendFile does not overwrite a value already set).
    if !response.status().is_redirection() && !response.headers().contains_key(header::CACHE_CONTROL) {
        let value = if admin {
            "no-cache"
        } else {
            static_cache_control(relative, versioned).unwrap_or(DEFAULT_CACHE)
        };
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
    }
    response
}

/// Adds `Origin` to the Vary header, as the `vary` package does (no duplicate).
fn add_vary_origin(headers: &mut HeaderMap) {
    let existing: Vec<String> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_string))
        .collect();
    let listed = existing.iter().any(|value| {
        value
            .split(',')
            .map(str::trim)
            .any(|field| field.eq_ignore_ascii_case("origin") || field == "*")
    });
    if listed {
        return;
    }
    let joined = if existing.is_empty() {
        "Origin".to_string()
    } else {
        format!("{}, Origin", existing.join(", "))
    };
    if let Ok(value) = HeaderValue::from_str(&joined) {
        headers.insert(header::VARY, value);
    }
}

/// The `cors({ origin: corsOrigins, allowedHeaders: ['Content-Type', 'Authorization'] })`
/// package: an allowed `Origin` is reflected in Access-Control-Allow-Origin, any other
/// origin is served without it. Every response varies on Origin. A preflight (OPTIONS) is
/// answered here with 204 and an empty body, whatever the origin.
async fn cors(State(allowed): State<Arc<Vec<String>>>, request: Request, next: Next) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .filter(|value| value.to_str().is_ok_and(|origin| allowed.iter().any(|a| a == origin)))
        .cloned();
    let mut response = if request.method() == Method::OPTIONS {
        let mut preflight = Response::new(Body::empty());
        *preflight.status_mut() = StatusCode::NO_CONTENT;
        let headers = preflight.headers_mut();
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET,HEAD,PUT,PATCH,POST,DELETE"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Content-Type,Authorization"),
        );
        preflight
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    if let Some(origin) = origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    add_vary_origin(headers);
    response
}

/// The report-only CSP of the app: built from the inline scripts of `static_dir/index.html`,
/// or without script hashes when no static directory is served (as the plain middleware).
fn csp_policy(static_dir: Option<&Path>) -> CspPolicy {
    let hashes = static_dir
        .and_then(|dir| std::fs::read_to_string(dir.join("index.html")).ok())
        .map(|html| inline_script_hashes(&html))
        .unwrap_or_default();
    CspPolicy(build_app_csp(&hashes))
}

/// JS `createApp(options)`: middleware, static files and all API routes.
///
/// Layers, outermost first (the order of the Express app): security headers (every
/// response), CORS (also preflights and 404s), static files and `/admin`, then the API
/// routers, then the 404 page. The router has its state applied.
pub fn create_app(state: AppState, options: AppOptions) -> Router {
    let AppOptions { cors_origins, static_dir } = options;

    // Routers with their own fallback are nested, so their 404 handling stays under their prefix.
    let api = Router::new()
        .nest("/api", groups::router())
        .nest("/api", auth::router())
        .nest("/api", status::router())
        .nest("/api/fcm", fcm::router())
        .nest("/api/debug", debug::router())
        .nest("/api/cron", cron::router())
        .nest("/api", favorites::router())
        .nest("/api/admin", admin::router())
        .nest(
            "/api",
            ical::router().method_not_allowed_fallback(not_found),
        )
        // the CSP report path is spelled out in the router (merged at the root)
        .merge(csp_report::router());

    let mut app = api.fallback(not_found);
    if let Some(dir) = &static_dir {
        app = app.layer(middleware::from_fn_with_state(
            StaticFiles(ServeDir::new(dir)),
            serve_static,
        ));
    }
    app.layer(middleware::from_fn_with_state(Arc::new(cors_origins), cors))
        .layer(middleware::from_fn_with_state(state.clone(), security_headers))
        .layer(Extension(csp_policy(static_dir.as_deref())))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_headers::{ADMIN_CSP, HSTS};
    use crate::state::TestState;
    use chrono::{TimeZone, Utc};
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::fs;
    use tower::ServiceExt;

    const ORIGIN_OK: &str = "http://localhost:3000";
    const ORIGIN_EVIL: &str = "https://evil.example";

    fn config(vars: &[(&str, &str)]) -> Config {
        Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>())
    }

    fn test_state(vars: &[(&str, &str)]) -> TestState {
        TestState::new(config(vars), Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap())
    }

    /// Fixture of `public/`: index.html with an inline script, admin.html, bundles,
    /// the service worker, a source map, a manifest, an icon and a dot-file. A file
    /// `secret.txt` sits next to the directory, to prove `..` cannot reach it.
    struct Site {
        _base: tempfile::TempDir,
        dir: PathBuf,
    }

    fn site() -> Site {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("public");
        fs::create_dir_all(dir.join("css")).unwrap();
        fs::create_dir_all(dir.join("js")).unwrap();
        fs::write(dir.join("index.html"), "<!DOCTYPE html><script>var a = 1;</script><p>home</p>").unwrap();
        fs::write(dir.join("admin.html"), "<p>admin page</p>").unwrap();
        fs::write(dir.join("css/app.css"), "body{}").unwrap();
        fs::write(dir.join("js/app.js"), "console.log(1)").unwrap();
        fs::write(dir.join("js/app.js.map"), "{}").unwrap();
        fs::write(dir.join("firebase-messaging-sw.js"), "self.x = 1").unwrap();
        fs::write(dir.join("manifest.webmanifest"), "{}").unwrap();
        fs::write(dir.join("icon-g-192.png"), [0x89, b'P', b'N', b'G']).unwrap();
        fs::write(dir.join("favicon.ico"), [0u8, 1, 2]).unwrap();
        fs::write(dir.join("plain.txt"), "plain").unwrap();
        fs::write(dir.join(".hidden"), "dot-file").unwrap();
        fs::write(base.path().join("secret.txt"), "outside").unwrap();
        Site { _base: base, dir }
    }

    fn app(state: TestState, static_dir: Option<&Path>) -> Router {
        create_app(
            state.state,
            AppOptions {
                cors_origins: parse_cors_origins(None),
                static_dir: static_dir.map(Path::to_path_buf),
            },
        )
    }

    struct Reply {
        status: StatusCode,
        headers: HeaderMap,
        body: String,
    }

    impl Reply {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).and_then(|v| v.to_str().ok())
        }
    }

    async fn send(app: &Router, request: axum::http::Request<Body>) -> Reply {
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        Reply { status, headers, body: String::from_utf8_lossy(&bytes).into_owned() }
    }

    async fn get(app: &Router, uri: &str) -> Reply {
        send(app, axum::http::Request::get(uri).body(Body::empty()).unwrap()).await
    }

    async fn get_with_origin(app: &Router, uri: &str, origin: &str) -> Reply {
        let request = axum::http::Request::get(uri).header(header::ORIGIN, origin).body(Body::empty()).unwrap();
        send(app, request).await
    }

    async fn request(app: &Router, method: &str, uri: &str) -> Reply {
        send(app, axum::http::Request::builder().method(method).uri(uri).body(Body::empty()).unwrap()).await
    }

    /// The whole 404 page of the route modules (`error_page`).
    fn express_404(method: &str, path: &str) -> String {
        format!(
            "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>Cannot {method} {path}</pre>\n</body>\n</html>\n"
        )
    }

    #[test]
    fn parse_cors_origins_like_js() {
        assert_eq!(
            parse_cors_origins(Some("https://a.cz, https://b.cz/ ,")),
            vec!["https://a.cz".to_string(), "https://b.cz".to_string()]
        );
        let defaults = vec!["http://localhost:3000".to_string(), "http://127.0.0.1:3000".to_string()];
        assert_eq!(parse_cors_origins(Some("")), defaults);
        assert_eq!(parse_cors_origins(Some("  \t ")), defaults);
        assert_eq!(parse_cors_origins(None), defaults);
        assert_eq!(parse_cors_origins(Some("https://a.cz//")), vec!["https://a.cz".to_string()]);
    }

    #[test]
    fn listen_host_like_js() {
        assert_eq!(listen_host(&config(&[])), "127.0.0.1");
        assert_eq!(listen_host(&config(&[("HOST", "")])), "127.0.0.1");
        assert_eq!(listen_host(&config(&[("HOST", " 0.0.0.0 ")])), "0.0.0.0");
        assert_eq!(listen_host(&config(&[("VERCEL", "1")])), "0.0.0.0");
        assert_eq!(listen_host(&config(&[("VERCEL", "")])), "127.0.0.1");
        assert_eq!(listen_host(&config(&[("HOST", "10.0.0.5"), ("VERCEL", "1")])), "10.0.0.5");
    }

    #[test]
    fn app_options_from_config() {
        let options = AppOptions::from_config(&config(&[("STATIC_DIR", "/srv/public"), ("CORS_ORIGINS", "https://a.cz")]));
        assert_eq!(options.static_dir, Some(PathBuf::from("/srv/public")));
        assert_eq!(options.cors_origins, vec!["https://a.cz".to_string()]);
        let empty = AppOptions::from_config(&config(&[("STATIC_DIR", "")]));
        assert_eq!(empty.cors_origins, parse_cors_origins(None));
    }

    #[tokio::test]
    async fn cache_control_follows_the_file_class() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        let immutable = IMMUTABLE;
        let cases: [(&str, &str, &str); 12] = [
            ("/css/app.css", "", DEFAULT_CACHE),
            ("/css/app.css", "?v=abc123", immutable),
            ("/js/app.js", "", DEFAULT_CACHE),
            ("/js/app.js", "?v=abc123", immutable),
            ("/js/app.js.map", "", "no-cache"),
            ("/js/app.js.map", "?v=1", "no-cache"),
            ("/firebase-messaging-sw.js", "", "no-cache"),
            ("/firebase-messaging-sw.js", "?v=1", "no-cache"),
            ("/manifest.webmanifest", "", "no-cache"),
            ("/icon-g-192.png", "", ICONS),
            ("/favicon.ico", "?v=1", ICONS),
            ("/index.html", "?v=1", DEFAULT_CACHE),
        ];
        for (path, query, expected) in cases {
            let reply = get(&app, &format!("{path}{query}")).await;
            assert_eq!(reply.status, StatusCode::OK, "{path}{query}");
            assert_eq!(reply.header("cache-control"), Some(expected), "{path}{query}");
        }
        // `/` is index.html
        let root = get(&app, "/").await;
        assert_eq!(root.status, StatusCode::OK);
        assert!(root.body.contains("home"));
        assert_eq!(root.header("cache-control"), Some(DEFAULT_CACHE));
    }

    #[tokio::test]
    async fn static_files_are_served_with_content_type() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        let css = get(&app, "/css/app.css").await;
        assert_eq!(css.header("content-type"), Some("text/css"));
        assert_eq!(css.body, "body{}");
        assert!(css.header("etag").is_some());
        assert!(css.header("last-modified").is_some());
        // express.static redirects a directory without the trailing slash with 301
        let dir = get(&app, "/css").await;
        assert_eq!(dir.status, StatusCode::MOVED_PERMANENTLY);
        assert_eq!(dir.header("location"), Some("/css/"));
    }

    #[tokio::test]
    async fn dot_files_and_traversal_fall_through_to_404() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        let hidden = get(&app, "/.hidden").await;
        assert_eq!(hidden.status, StatusCode::NOT_FOUND);
        assert_eq!(hidden.body, express_404("GET", "/.hidden"));
        assert!(!hidden.body.contains("dot-file"));
        for uri in ["/..%2Fsecret.txt", "/%2e%2e/secret.txt", "/css/../../secret.txt", "/%2E%2E%2Fsecret.txt"] {
            let reply = get(&app, uri).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
            assert!(!reply.body.contains("outside"), "{uri}");
        }
    }

    #[tokio::test]
    async fn admin_page_is_served_with_admin_headers() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        for uri in ["/admin", "/admin/", "/admin/?tab=1"] {
            let reply = get(&app, uri).await;
            assert_eq!(reply.status, StatusCode::OK, "{uri}");
            assert_eq!(reply.body, "<p>admin page</p>", "{uri}");
            assert_eq!(reply.header("content-security-policy"), Some(ADMIN_CSP), "{uri}");
            assert_eq!(reply.header("x-robots-tag"), Some("noindex, nofollow"), "{uri}");
            assert_eq!(reply.header("cache-control"), Some("no-cache"), "{uri}");
        }
        let head = request(&app, "HEAD", "/admin").await;
        assert_eq!(head.status, StatusCode::OK);
        // other methods are not the page
        let post = request(&app, "POST", "/admin").await;
        assert_eq!(post.status, StatusCode::NOT_FOUND);
        assert_eq!(post.body, express_404("POST", "/admin"));
    }

    /// Whatever spelling of the path reaches the admin page, it carries the admin headers.
    #[tokio::test]
    async fn admin_page_under_another_spelling_still_has_the_admin_headers() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        for uri in ["/%61dmin", "/%61dmin/", "/%61dmin.html", "/admin%2Ehtml", "/admin.html", "//admin.html"] {
            let reply = get(&app, uri).await;
            if reply.status == StatusCode::OK {
                assert_eq!(reply.body, "<p>admin page</p>", "{uri}");
            }
            assert_eq!(reply.header("content-security-policy"), Some(ADMIN_CSP), "{uri}");
            assert_eq!(reply.header("x-robots-tag"), Some("noindex, nofollow"), "{uri}");
        }
    }

    #[tokio::test]
    async fn without_static_dir_there_is_no_admin_page() {
        let app = app(test_state(&[]), None);
        let reply = get(&app, "/admin").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(reply.body, express_404("GET", "/admin"));
    }

    #[tokio::test]
    async fn unknown_path_gets_the_express_404_page() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        let reply = get(&app, "/nope/deeper").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(reply.header("content-type"), Some("text/html; charset=utf-8"));
        assert!(reply.body.contains("<pre>Cannot GET /nope/deeper</pre>"), "{}", reply.body);
        let api = get(&app, "/api/nope").await;
        assert_eq!(api.status, StatusCode::NOT_FOUND);
        assert!(api.body.contains("<pre>Cannot GET /api/nope</pre>"), "{}", api.body);
        // the query string is not part of the message
        let query = get(&app, "/nope?x=1").await;
        assert!(query.body.contains("<pre>Cannot GET /nope</pre>"), "{}", query.body);
    }

    #[tokio::test]
    async fn security_headers_on_api_static_and_404() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        for uri in ["/api/status", "/css/app.css", "/nope"] {
            let reply = get(&app, uri).await;
            assert_eq!(reply.header("x-content-type-options"), Some("nosniff"), "{uri}");
            assert_eq!(reply.header("x-frame-options"), Some("DENY"), "{uri}");
            assert_eq!(reply.header("referrer-policy"), Some("strict-origin-when-cross-origin"), "{uri}");
            assert!(reply.header("permissions-policy").is_some_and(|v| v.contains("camera=()")), "{uri}");
            let csp = reply.header("content-security-policy-report-only").unwrap_or_default();
            assert!(csp.starts_with("default-src 'self'"), "{uri}: {csp}");
            // the inline script of index.html is allowed by its hash
            assert!(csp.contains("'sha256-"), "{uri}: {csp}");
        }
        // no HSTS outside production
        assert_eq!(get(&app, "/api/status").await.header("strict-transport-security"), None);
        assert!(!HSTS.is_empty());
    }

    #[tokio::test]
    async fn security_headers_without_static_dir_use_the_plain_policy() {
        let app = app(test_state(&[]), None);
        let reply = get(&app, "/api/status").await;
        assert_eq!(
            reply.header("content-security-policy-report-only"),
            Some(build_app_csp(&[]).as_str())
        );
    }

    #[tokio::test]
    async fn cors_reflects_allowed_origin_only() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));

        let allowed = get_with_origin(&app, "/api/status", ORIGIN_OK).await;
        assert_eq!(allowed.status, StatusCode::OK);
        assert_eq!(allowed.header("access-control-allow-origin"), Some(ORIGIN_OK));
        assert!(allowed.header("vary").is_some_and(|v| v.contains("Origin")));

        let foreign = get_with_origin(&app, "/api/status", ORIGIN_EVIL).await;
        assert_eq!(foreign.status, StatusCode::OK, "a foreign origin is still served");
        assert_eq!(foreign.header("access-control-allow-origin"), None);
        assert!(foreign.header("vary").is_some_and(|v| v.contains("Origin")));

        let none = get(&app, "/api/status").await;
        assert_eq!(none.header("access-control-allow-origin"), None);
        assert!(none.header("vary").is_some_and(|v| v.contains("Origin")));

        // static files and 404s carry the CORS headers too
        let css = get_with_origin(&app, "/css/app.css", ORIGIN_OK).await;
        assert_eq!(css.header("access-control-allow-origin"), Some(ORIGIN_OK));
        let missing = get_with_origin(&app, "/nope", ORIGIN_OK).await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
        assert_eq!(missing.header("access-control-allow-origin"), Some(ORIGIN_OK));
    }

    #[tokio::test]
    async fn cors_preflight_is_answered_with_204() {
        let app = app(test_state(&[]), None);
        let preflight = |origin: &str| {
            axum::http::Request::builder()
                .method("OPTIONS")
                .uri("/api/fcm/subscribe")
                .header(header::ORIGIN, origin.to_string())
                .header("access-control-request-method", "POST")
                .body(Body::empty())
                .unwrap()
        };
        let ok = send(&app, preflight(ORIGIN_OK)).await;
        assert_eq!(ok.status, StatusCode::NO_CONTENT);
        assert_eq!(ok.header("access-control-allow-origin"), Some(ORIGIN_OK));
        assert_eq!(ok.header("access-control-allow-methods"), Some("GET,HEAD,PUT,PATCH,POST,DELETE"));
        assert_eq!(ok.header("access-control-allow-headers"), Some("Content-Type,Authorization"));
        assert_eq!(ok.header("content-length"), Some("0"));
        assert!(ok.body.is_empty());
        assert_eq!(ok.header("access-control-max-age"), None);

        let foreign = send(&app, preflight(ORIGIN_EVIL)).await;
        assert_eq!(foreign.status, StatusCode::NO_CONTENT);
        assert_eq!(foreign.header("access-control-allow-origin"), None);
        assert_eq!(foreign.header("access-control-allow-methods"), Some("GET,HEAD,PUT,PATCH,POST,DELETE"));
        assert!(foreign.header("vary").is_some_and(|v| v.contains("Origin")));
    }

    #[tokio::test]
    async fn cors_uses_configured_origins() {
        let state = test_state(&[]);
        let app = create_app(
            state.state,
            AppOptions { cors_origins: vec![ORIGIN_EVIL.to_string()], static_dir: None },
        );
        let reply = get_with_origin(&app, "/api/status", ORIGIN_EVIL).await;
        assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN_EVIL));
        let default = get_with_origin(&app, "/api/status", ORIGIN_OK).await;
        assert_eq!(default.header("access-control-allow-origin"), None);
    }

    #[tokio::test]
    async fn every_mounted_router_is_reached() {
        // CRON_SECRET set: without it the cron routes are open outside production
        let app = app(test_state(&[("CRON_SECRET", "s3cret")]), None);

        // groups, status
        let groups = get(&app, "/api/groups/x").await;
        assert!(!groups.body.starts_with("<!DOCTYPE"), "groups: {}", groups.body);
        assert_eq!(get(&app, "/api/status").await.status, StatusCode::OK);
        // auth: POST only, other methods get the router's own 404 page
        let auth = request(&app, "PUT", "/api/auth").await;
        assert_eq!(auth.status, StatusCode::NOT_FOUND);
        assert_eq!(auth.body, express_404("PUT", "/api/auth"));
        // favorites and fcm need a user
        assert_eq!(get(&app, "/api/favorites/someone").await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&app, "/api/fcm/preferences/someone").await.status, StatusCode::UNAUTHORIZED);
        // debug is off by default
        assert_eq!(get(&app, "/api/debug/status").await.status, StatusCode::NOT_FOUND);
        // admin without ADMIN_SECRET is closed
        assert_eq!(get(&app, "/api/admin/health").await.status, StatusCode::SERVICE_UNAVAILABLE);
        // cron needs the secret
        assert_eq!(get(&app, "/api/cron/prefetch").await.status, StatusCode::UNAUTHORIZED);
        // csp report: POST only
        let report = send(
            &app,
            axum::http::Request::post("/api/csp-report")
                .header(header::CONTENT_TYPE, "application/csp-report")
                .body(Body::from(r#"{"csp-report":{"document-uri":"https://x.example/"}}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(report.status, StatusCode::NO_CONTENT);
        let report_get = get(&app, "/api/csp-report").await;
        assert_eq!(report_get.body, express_404("GET", "/api/csp-report"));
        // ical: GET answered by its handler (not the generic 404 page), other methods get the 404 page
        let ical_get = get(&app, "/api/ical/class/4A.ics").await;
        assert_ne!(ical_get.body, express_404("GET", "/api/ical/class/4A.ics"));
        let ical = request(&app, "PUT", "/api/ical/class/4A.ics").await;
        assert_eq!(ical.status, StatusCode::NOT_FOUND);
        assert_eq!(ical.body, express_404("PUT", "/api/ical/class/4A.ics"));
    }

    #[tokio::test]
    async fn api_routes_win_over_static_fallthrough() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        // a dot-free API path that does not exist on disk reaches the routers
        assert_eq!(get(&app, "/api/status").await.status, StatusCode::OK);
        let method = request(&app, "POST", "/api/status").await;
        assert_eq!(method.status, StatusCode::NOT_FOUND);
        assert_eq!(method.body, express_404("POST", "/api/status"));
    }
}

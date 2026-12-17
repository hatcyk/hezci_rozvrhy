//! HTTP routes (routes/*.js). `routes/index.js` is ported in this file.
pub mod admin;
pub mod auth;
pub mod cron;
pub mod csp_report;
pub mod data;
pub mod debug;
pub mod express;
pub mod favorites;
pub mod fcm;
pub mod groups;
pub mod ical;
pub mod mime_types;
pub mod new_users;
pub mod static_files;
pub mod status;
pub mod validation;

use crate::config::Config;
use crate::js_compat::js_trim;
use crate::routes::express::{express_json, express_send, not_found, without_allow};
use crate::routes::static_files::StaticSite;
use crate::security_headers::{CspPolicy, build_app_csp, inline_script_hashes, security_headers};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::{Extension, Router};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::Layer;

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

/// `app.use(path, router)` of Express: `nest`, plus `<path>/`. axum's `nest` routes `<path>`
/// and `<path>/<rest>` but never `<path>/` (a catch-all does not match an empty rest), where
/// Express runs the router with the path `/`: its checks (the admin secret), then its 404.
/// That request reaches a copy of the nested router (same layers, so the same limiter) as
/// `<path>`; `OriginalUri` keeps the path the client asked for (404 page, audit target).
pub fn mount(app: Router<AppState>, path: &'static str, router: Router<AppState>) -> Router<AppState> {
    let inner = Router::new().nest(path, router.clone()).fallback(not_found);
    let with_slash = format!("{path}/");
    app.nest(path, router).route(
        &with_slash,
        axum::routing::any(move |State(state): State<AppState>, mut request: Request| {
            let inner = inner.clone();
            async move {
                if request.extensions().get::<axum::extract::OriginalUri>().is_none() {
                    let asked = axum::extract::OriginalUri(request.uri().clone());
                    request.extensions_mut().insert(asked);
                }
                let mut target = String::from(path);
                if let Some(query) = request.uri().query() {
                    target.push('?');
                    target.push_str(query);
                }
                if let Ok(uri) = target.parse() {
                    *request.uri_mut() = uri;
                }
                match tower::ServiceExt::oneshot(inner.with_state(state), request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                }
            }
        }),
    )
}

/// JS `createApp(options)`: middleware, static files and all API routes.
///
/// Layers, outermost first (the order of the Express app): security headers (every
/// response), CORS (also preflights and 404s), `express.json` (every request), the admin page
/// and the static files, then the API routers (each answer of a handler with Express' ETag),
/// then the 404 page. The router has its state applied.
pub fn create_app(state: AppState, options: AppOptions) -> Router {
    let AppOptions { cors_origins, static_dir } = options;

    // Routers with their own fallback are nested, so their 404 handling stays under their prefix.
    let api = Router::new()
        .nest("/api", groups::router())
        .nest("/api", auth::router())
        .nest("/api", status::router());
    let api = mount(api, "/api/fcm", fcm::router());
    let api = mount(api, "/api/debug", debug::router());
    let api = mount(api, "/api/cron", cron::router());
    let api = api.nest("/api", favorites::router());
    let api = mount(api, "/api/admin", admin::router());
    let api = mount(api, "/api/data", data::router());
    let api = api
        .nest("/api", ical::router())
        // the CSP report path is spelled out in the router (merged at the root)
        .merge(csp_report::router())
        // `res.json`: the weak ETag of every answer, and 304 when the client has it
        .layer(middleware::from_fn(express_send));

    let mut app = api.fallback(not_found);
    if let Some(dir) = &static_dir {
        app = app.layer(middleware::from_fn_with_state(Arc::new(StaticSite::new(dir)), static_files::serve));
    }
    let app = app
        .layer(middleware::from_fn(express_json))
        .layer(middleware::from_fn_with_state(Arc::new(cors_origins), cors))
        .layer(middleware::from_fn_with_state(state.clone(), security_headers))
        .layer(Extension(csp_policy(static_dir.as_deref())))
        .with_state(state);
    // axum adds `Allow` to the answer of a method fallback inside the router; Express never sends
    // one, so it comes off outside the router.
    Router::new().fallback_service(middleware::from_fn(without_allow).layer(app))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::static_files::{DEFAULT_CACHE, ICONS, IMMUTABLE};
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
        // mime-types' contentType, as express.static sends it
        assert_eq!(css.header("content-type"), Some("text/css; charset=utf-8"));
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
    /// (`/%61dmin` is not the admin route of Express, which matches the raw path: it looks for a
    /// file `admin` and ends in the 404 page, whose own policy is stricter still.)
    #[tokio::test]
    async fn admin_page_under_another_spelling_still_has_the_admin_headers() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        for uri in ["/%61dmin", "/%61dmin/", "/%61dmin.html", "/admin%2Ehtml", "/admin.html", "//admin.html", "/ADMIN"] {
            let reply = get(&app, uri).await;
            if reply.status == StatusCode::OK {
                assert_eq!(reply.body, "<p>admin page</p>", "{uri}");
                assert_eq!(reply.header("content-security-policy"), Some(ADMIN_CSP), "{uri}");
                assert_eq!(reply.header("cache-control"), Some("no-cache"), "{uri}");
            } else {
                assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
                assert_eq!(reply.header("content-security-policy"), Some("default-src 'none'"), "{uri}");
            }
            assert_eq!(reply.header("x-robots-tag"), Some("noindex, nofollow"), "{uri}");
        }
        assert_eq!(get(&app, "/%61dmin").await.status, StatusCode::NOT_FOUND, "no file `admin`");
        assert_eq!(get(&app, "/admin.html").await.status, StatusCode::OK);
        assert_eq!(get(&app, "/ADMIN").await.status, StatusCode::OK, "Express routes ignore the case");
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

    async fn get_with(app: &Router, uri: &str, headers: &[(&str, &str)]) -> Reply {
        let mut builder = axum::http::Request::get(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        send(app, builder.body(Body::empty()).unwrap()).await
    }

    #[tokio::test]
    async fn static_files_follow_send_for_conditional_and_range_requests() {
        let site = site();
        let app = app(test_state(&[]), Some(&site.dir));
        let full = get(&app, "/js/app.js").await;
        assert_eq!(full.header("content-type"), Some("text/javascript; charset=utf-8"));
        assert_eq!(full.header("accept-ranges"), Some("bytes"));
        let etag = full.header("etag").unwrap().to_string();
        assert!(etag.starts_with("W/\"e-"), "{etag}");
        let modified = full.header("last-modified").unwrap().to_string();
        assert!(modified.ends_with(" GMT"), "{modified}");

        // 304 keeps the cache headers, drops the content ones
        let fresh = get_with(&app, "/js/app.js?v=1", &[("if-none-match", &etag)]).await;
        assert_eq!(fresh.status, StatusCode::NOT_MODIFIED);
        assert_eq!(fresh.header("cache-control"), Some(IMMUTABLE));
        assert_eq!(fresh.header("accept-ranges"), Some("bytes"));
        assert_eq!(fresh.header("etag"), Some(etag.as_str()));
        assert_eq!(fresh.header("content-type"), None);
        assert!(fresh.body.is_empty());
        let since = get_with(&app, "/js/app.js", &[("if-modified-since", &modified)]).await;
        assert_eq!(since.status, StatusCode::NOT_MODIFIED);
        let no_cache = get_with(&app, "/js/app.js", &[("if-none-match", &etag), ("cache-control", "no-cache")]).await;
        assert_eq!(no_cache.status, StatusCode::OK);

        // If-Match with another tag: the 412 page, with the headers of the file
        let failed = get_with(&app, "/js/app.js", &[("if-match", "\"other\"")]).await;
        assert_eq!(failed.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(failed.header("content-type"), Some("text/html; charset=utf-8"));
        assert!(failed.body.contains("<pre>Precondition Failed</pre>"), "{}", failed.body);
        assert_eq!(failed.header("etag"), Some(etag.as_str()));
        assert_eq!(get_with(&app, "/js/app.js", &[("if-match", &etag)]).await.status, StatusCode::OK);

        // one range: 206; two (not combinable) or another unit: the whole file
        let part = get_with(&app, "/js/app.js", &[("range", "bytes=0-6")]).await;
        assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.body, "console");
        assert_eq!(part.header("content-range"), Some("bytes 0-6/14"));
        assert_eq!(part.header("content-length"), Some("7"));
        for range in ["bytes=0-1,5-6", "items=0-5", "bytes=x-y,"] {
            let whole = get_with(&app, "/js/app.js", &[("range", range)]).await;
            let expected = if range == "bytes=x-y," { StatusCode::RANGE_NOT_SATISFIABLE } else { StatusCode::OK };
            assert_eq!(whole.status, expected, "{range}");
        }
        assert_eq!(get_with(&app, "/js/app.js", &[("range", "bytes=0-1,2-3")]).await.body, "cons", "adjacent ranges combine");
        // If-Range with another validator: the whole file
        let stale = get_with(&app, "/js/app.js", &[("range", "bytes=0-6"), ("if-range", "\"old\"")]).await;
        assert_eq!(stale.status, StatusCode::OK);
        assert_eq!(stale.body, "console.log(1)");
        let unsatisfiable = get_with(&app, "/js/app.js", &[("range", "bytes=100-200")]).await;
        assert_eq!(unsatisfiable.status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(unsatisfiable.header("content-range"), Some("bytes */14"));
        assert!(unsatisfiable.body.contains("<pre>Range Not Satisfiable</pre>"), "{}", unsatisfiable.body);
    }

    #[tokio::test]
    async fn static_paths_are_resolved_like_send() {
        let site = site();
        fs::create_dir_all(site.dir.join("docs")).unwrap();
        let app = app(test_state(&[]), Some(&site.dir));
        for uri in ["/js/./app.js", "/css/../js/app.js", "/js//app.js", "/%6As/app.js"] {
            let reply = get(&app, uri).await;
            assert_eq!(reply.status, StatusCode::OK, "{uri}");
            assert_eq!(reply.body, "console.log(1)", "{uri}");
        }
        // a directory without the trailing slash: the redirect page of serve-static (query kept)
        let dir = get(&app, "/docs?x=1").await;
        assert_eq!(dir.status, StatusCode::MOVED_PERMANENTLY);
        assert_eq!(dir.header("location"), Some("/docs/?x=1"));
        assert_eq!(dir.header("content-type"), Some("text/html; charset=UTF-8"));
        assert!(dir.body.contains("<title>Redirecting</title>") && dir.body.contains("Redirecting to /docs/?x=1"), "{}", dir.body);
        let root = get(&app, "/.").await;
        assert_eq!(root.status, StatusCode::MOVED_PERMANENTLY);
        assert_eq!(root.header("location"), Some("/./"));
        assert!(get(&app, "/./").await.body.contains("home"));
        // a directory without index.html, a dot segment that leaves the root, a malformed or
        // non-UTF-8 escape, a very long name: no file, so the API routes and the 404 page
        let long = format!("/{}", "x".repeat(1200));
        for uri in ["/docs/", "/css/../../secret.txt", "/%ZZ", "/%C0%AE", long.as_str(), "/index.html%00"] {
            let reply = get(&app, uri).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
            assert!(reply.body.contains("Cannot GET"), "{uri}: {}", reply.body);
        }
        // the 404 page names the path as encodeurl writes it
        assert!(get(&app, "/%ZZ").await.body.contains("<pre>Cannot GET /%25ZZ</pre>"));
        // a long id under /api reaches its route (public/ has no `api`): its JSON, not a page
        let groups = get(&app, &format!("/api/groups/{}", "x".repeat(1200))).await;
        assert_eq!(groups.body, r#"{"error":"Definitions not found in cache"}"#);
    }

    #[tokio::test]
    async fn a_public_api_directory_is_still_looked_up() {
        let site = site();
        fs::create_dir_all(site.dir.join("api")).unwrap();
        fs::write(site.dir.join("api/info.txt"), "static api").unwrap();
        let app = app(test_state(&[]), Some(&site.dir));
        assert_eq!(get(&app, "/api/info.txt").await.body, "static api");
        assert_eq!(get(&app, "/api/status").await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn json_answers_carry_the_express_etag_and_answer_304() {
        let app = app(test_state(&[]), None);
        let first = get(&app, "/api/status").await;
        assert_eq!(first.status, StatusCode::OK);
        let etag = first.header("etag").expect("ETag of res.json").to_string();
        assert_eq!(etag, crate::routes::express::etag_of(first.body.as_bytes()));
        let again = get_with(&app, "/api/status", &[("if-none-match", &etag)]).await;
        assert_eq!(again.status, StatusCode::NOT_MODIFIED);
        assert_eq!(again.header("content-type"), None);
        assert_eq!(again.header("content-length"), None);
        assert!(again.body.is_empty());
        // HEAD: the ETag of the body that is not sent
        let head = request(&app, "HEAD", "/api/status").await;
        assert_eq!(head.header("etag"), Some(etag.as_str()));
        // every status gets one, but no 304 for an error
        let unauthorized = get_with(&app, "/api/favorites/x", &[("if-none-match", "*")]).await;
        assert_eq!(unauthorized.status, StatusCode::UNAUTHORIZED);
        assert!(unauthorized.header("etag").is_some());
        // pages of the final handler have none
        assert_eq!(get(&app, "/api/nope").await.header("etag"), None);
    }

    #[tokio::test]
    async fn mount_points_with_and_without_the_slash_answer_like_express() {
        let state = test_state(&[("ADMIN_SECRET", "s3cret-s3cret-s3cret-s3cret-s3cret-s3cret-1234")]);
        let app = app(state, None);
        for mount in ["/api/fcm", "/api/debug", "/api/cron"] {
            for uri in [mount.to_string(), format!("{mount}/"), format!("{mount}/?x=1")] {
                let reply = get(&app, &uri).await;
                assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
                let path = uri.split('?').next().unwrap();
                assert!(reply.body.contains(&format!("<pre>Cannot GET {path}</pre>")), "{uri}: {}", reply.body);
            }
        }
        // the admin router runs its checks for both spellings: 401 without the secret ...
        for uri in ["/api/admin", "/api/admin/", "/api/admin/?x=1"] {
            let reply = get(&app, uri).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(reply.header("cache-control"), Some("no-store"), "{uri}");
            assert_eq!(reply.header("x-robots-tag"), Some("noindex, nofollow"), "{uri}");
        }
        // ... and its 404 page with it
        let auth = [("authorization", "Bearer s3cret-s3cret-s3cret-s3cret-s3cret-s3cret-1234")];
        let reply = get_with(&app, "/api/admin/", &auth).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert!(reply.body.contains("<pre>Cannot GET /api/admin/</pre>"), "{}", reply.body);
        assert_eq!(reply.header("cache-control"), Some("no-store"));
        // a POST to the mount point is parsed first like every request (400 before 401)
        let bad = send(
            &app,
            axum::http::Request::post("/api/admin/").header("content-type", "application/json").body(Body::from("{")).unwrap(),
        )
        .await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST);
        // one limiter for both spellings: wrong secrets at `/api/admin/` lock `/api/admin/health`
        let wrong = [("authorization", "Bearer wrong"), ("x-real-ip", "203.0.113.9")];
        for _ in 0..5 {
            get_with(&app, "/api/admin/", &wrong).await;
        }
        let right = [auth[0], ("x-real-ip", "203.0.113.9")];
        assert_eq!(get_with(&app, "/api/admin/health", &right).await.status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn no_answer_carries_an_allow_header() {
        let app = app(test_state(&[]), None);
        for (method, uri) in [("POST", "/api/status"), ("PUT", "/api/auth"), ("DELETE", "/api/groups/C2"), ("POST", "/api/ical/Class/C2.ics")] {
            let reply = request(&app, method, uri).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{method} {uri}");
            assert_eq!(reply.header("allow"), None, "{method} {uri}");
        }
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

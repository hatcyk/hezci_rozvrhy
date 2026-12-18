//! Port of backend/security-headers.js: security headers of every response,
//! the report-only CSP of the app (sha256 hashes of the inline scripts of
//! index.html), the enforced CSP of /admin and HSTS on a self-hosted HTTPS server.
//!
//! The Node version computes the hashes once at start-up. Here the policy is
//! built once by [`csp_policy_for`] from a base directory (the repository root,
//! which contains `public/index.html`) and handed to the middleware as a request
//! extension, see [`security_headers`].
use crate::config::Config;
use crate::state::AppState;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use base64::prelude::{BASE64_STANDARD, Engine as _};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Index page of the app, relative to the base directory.
pub const INDEX_HTML_PATH: &str = "public/index.html";

/// Firebase compat SDK of index.html and the service worker. A path that ends in
/// "/" allows exactly the files below it, not the whole of gstatic.
pub const FIREBASE_SDK_BASE: &str = "https://www.gstatic.com/firebasejs/9.22.0/";
pub const CSP_REPORT_PATH: &str = "/api/csp-report";

/// Only features a timetable app could plausibly be abused for.
pub const PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=(), payment=(), usb=(), browsing-topics=()";

/// Enforced policy of the admin page: own files only, no inline code.
pub const ADMIN_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// Headers added for /admin, /admin.html and /admin/*.
pub const ADMIN_HEADERS: [(&str, &str); 3] = [
    ("Content-Security-Policy", ADMIN_CSP),
    ("X-Robots-Tag", "noindex, nofollow"),
    ("Cache-Control", "no-cache"),
];

/// Strict-Transport-Security of a self-hosted server (two years, like Vercel).
pub const HSTS: &str = "max-age=63072000";

/// The app's Content-Security-Policy-Report-Only value, as built for the current
/// index.html. Stored as a request extension (see [`security_headers`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CspPolicy(pub String);

/// sha256 source expressions of the inline scripts (`<script>` without `src`) of
/// an HTML document, in order, without duplicates. The hash is taken over the
/// exact text between the tags, which is what browsers hash.
/// Example: `["'sha256-…='"]`.
pub fn inline_script_hashes(html: &str) -> Vec<String> {
    let re = match Regex::new(r"(?i)<script\b([^>]*)>([\s\S]*?)</script\s*>") {
        Ok(re) => re,
        Err(_) => return Vec::new(),
    };
    let src_attr = match Regex::new(r"(?i)\bsrc\s*=") {
        Ok(re) => re,
        Err(_) => return Vec::new(),
    };
    let mut hashes: Vec<String> = Vec::new();
    for caps in re.captures_iter(html) {
        let attrs = caps.get(1).map_or("", |m| m.as_str());
        if src_attr.is_match(attrs) {
            continue;
        }
        let body = caps.get(2).map_or("", |m| m.as_str());
        let digest = BASE64_STANDARD.encode(Sha256::digest(body.as_bytes()));
        let source = format!("'sha256-{digest}'");
        if !hashes.contains(&source) {
            hashes.push(source);
        }
    }
    hashes
}

/// Reads index.html from `base_dir` and returns its inline script hashes.
/// A missing or unreadable file gives no hashes (as in Node).
pub fn read_script_hashes(base_dir: &Path) -> Vec<String> {
    match std::fs::read_to_string(base_dir.join(INDEX_HTML_PATH)) {
        Ok(html) => inline_script_hashes(&html),
        Err(_) => Vec::new(),
    }
}

/// Builds the policy of the app for `base_dir` (hashes of its index.html).
pub fn csp_policy_for(base_dir: &Path) -> CspPolicy {
    CspPolicy(build_app_csp(&read_script_hashes(base_dir)))
}

/// Joins a directive name and its source list: `"name a b c"`.
fn directive<S: AsRef<str>>(name: &str, values: impl IntoIterator<Item = S>) -> String {
    let mut out = name.to_string();
    for value in values {
        out.push(' ');
        out.push_str(value.as_ref());
    }
    out
}

/// CSP of the app (index.html and everything it loads).
pub fn build_app_csp(script_hashes: &[String]) -> String {
    let directives = vec![
        directive("default-src", ["'self'"]),
        // Firebase compat SDK (gstatic, with SRI in index.html), Vercel Analytics /
        // Speed Insights from /_vercel/* ('self'), and the inline scripts.
        directive(
            "script-src",
            ["'self'"]
                .into_iter()
                .map(String::from)
                .chain(script_hashes.iter().cloned())
                .chain(std::iter::once(FIREBASE_SDK_BASE.to_string())),
        ),
        // style="" attributes in index.html and the rendered markup need 'unsafe-inline'.
        directive("style-src", ["'self'", "'unsafe-inline'"]),
        directive("font-src", ["'self'"]),
        directive("img-src", ["'self'", "data:"]),
        // the data (definitions, timetables, aggregates) comes from /api/data ('self'), not from Firestore
        directive(
            "connect-src",
            [
                "'self'",
                // Firebase Auth: sign-in with the custom token, refresh of the ID token
                "https://identitytoolkit.googleapis.com",
                "https://securetoken.googleapis.com",
                // Firebase Messaging: the installation and the FCM registration of getToken()
                "https://fcmregistrations.googleapis.com",
                "https://firebaseinstallations.googleapis.com",
                // the service worker caches the Firebase SDK files with fetch()
                FIREBASE_SDK_BASE,
                "https://api.sunrisesunset.io",
                "https://vitals.vercel-insights.com",
            ],
        ),
        // Firebase Auth's helper iframe (only used by popup/redirect sign-in).
        directive("frame-src", ["https://barat-bakalari.firebaseapp.com"]),
        directive("worker-src", ["'self'"]),
        directive("manifest-src", ["'self'"]),
        directive("object-src", ["'none'"]),
        directive("base-uri", ["'self'"]),
        directive("form-action", ["'self'"]),
        directive("frame-ancestors", ["'none'"]),
        directive("report-uri", [CSP_REPORT_PATH]),
    ];
    directives.join("; ")
}

/// Headers sent with every response (the app CSP is report-only for now).
pub fn base_headers(app_csp: &str) -> Vec<(&'static str, String)> {
    vec![
        ("X-Content-Type-Options", "nosniff".to_string()),
        // Other sites see only our origin, never the full URL with the timetable query.
        ("Referrer-Policy", "strict-origin-when-cross-origin".to_string()),
        ("Permissions-Policy", PERMISSIONS_POLICY.to_string()),
        // Nothing of the app is meant to be embedded in another site (clickjacking).
        ("X-Frame-Options", "DENY".to_string()),
        ("Content-Security-Policy-Report-Only", app_csp.to_string()),
    ]
}

/// True for /admin, /admin.html and /admin/*.
pub fn is_admin_path(path: &str) -> bool {
    path == "/admin" || path == "/admin/" || path == "/admin.html" || path.starts_with("/admin/")
}

/// `is_admin_path` for the path of a request as it arrives. The static file service
/// percent-decodes the path, ignores repeated slashes, and on a case-insensitive disk
/// also the case, so `/%61dmin.html`, `//admin.html` or `/ADMIN.html` reach the admin
/// page too: the decision about its headers has to be made on the same normalized path.
pub fn is_admin_request_path(raw_path: &str) -> bool {
    let decoded = match urlencoding::decode(raw_path) {
        Ok(decoded) => decoded.into_owned(),
        Err(_) => raw_path.to_string(),
    };
    let mut normalized = String::with_capacity(decoded.len() + 1);
    for segment in decoded.split('/').filter(|segment| !segment.is_empty()) {
        normalized.push('/');
        normalized.push_str(&segment.to_lowercase());
    }
    if normalized.is_empty() || decoded.ends_with('/') {
        normalized.push('/');
    }
    is_admin_path(&normalized)
}

/// Whether HSTS is sent: production only, not on Vercel (it adds its own), and
/// only when the first hop of `X-Forwarded-Proto` is https. The Node version
/// also looks at the TLS socket; this server runs behind a proxy and cannot.
/// `NODE_ENV` must be exactly `production` (Node: `env.NODE_ENV !== 'production'`,
/// no trimming; `config.node_env` is the untrimmed value).
pub fn wants_hsts(headers: &HeaderMap, config: &Config) -> bool {
    if config.node_env != "production" || config.vercel {
        return false;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|first| first.trim().eq_ignore_ascii_case("https"))
}

/// The "headers" entries of vercel.json for the managed rules (tools/csp-hashes.js
/// in Node writes them, the test compares them).
pub fn vercel_header_rules(script_hashes: &[String]) -> Value {
    let to_list = |pairs: Vec<(String, String)>| -> Value {
        Value::Array(pairs.into_iter().map(|(key, value)| json!({ "key": key, "value": value })).collect())
    };
    let admin: Vec<(String, String)> = ADMIN_HEADERS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let app: Vec<(String, String)> = base_headers(&build_app_csp(script_hashes))
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    json!([
        { "source": "/(.*)", "headers": to_list(app) },
        { "source": "/admin", "headers": to_list(admin.clone()) },
        { "source": "/admin.html", "headers": to_list(admin.clone()) },
        { "source": "/admin/(.*)", "headers": to_list(admin) },
    ])
}

/// Sets `name: value` unless the handler already set that header (in Express
/// the handler runs after the middleware and may overwrite it).
fn set_if_absent(headers: &mut HeaderMap, name: &str, value: &str) {
    let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) else {
        return;
    };
    if !headers.contains_key(&name) {
        headers.insert(name, value);
    }
}

/// axum middleware: `from_fn_with_state(state, security_headers)`.
///
/// The app policy is read from the request extension [`CspPolicy`]; add it with
/// `.layer(Extension(csp_policy_for(base_dir)))` placed OUTSIDE the middleware
/// (a later `.layer` call wraps the earlier ones). Without it the policy is built
/// with no inline script hashes, which blocks the inline scripts of index.html
/// once the policy is enforced.
pub async fn security_headers(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let admin = is_admin_request_path(request.uri().path());
    let hsts = wants_hsts(request.headers(), &state.config);
    let csp = request
        .extensions()
        .get::<CspPolicy>()
        .cloned()
        .unwrap_or_else(|| CspPolicy(build_app_csp(&[])));
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in base_headers(&csp.0) {
        set_if_absent(headers, name, &value);
    }
    if admin {
        for (name, value) in ADMIN_HEADERS {
            set_if_absent(headers, name, value);
        }
    }
    if hsts {
        set_if_absent(headers, "Strict-Transport-Security", HSTS);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TestState;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::middleware::from_fn_with_state;
    use axum::routing::get;
    use axum::{Extension, Router};
    use std::collections::HashMap;
    use tower::ServiceExt;

    fn repo_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    fn index_html() -> String {
        std::fs::read_to_string(repo_root().join(INDEX_HTML_PATH)).unwrap_or_default()
    }

    fn config(pairs: &[(&str, &str)]) -> Config {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from_map(map)
    }

    /// The directive `name` of a CSP as a vector of its tokens (name first).
    fn directive_of(csp: &str, name: &str) -> Vec<String> {
        csp.split("; ")
            .find(|d| d.split(' ').next() == Some(name))
            .map(|d| d.split(' ').map(String::from).collect())
            .unwrap_or_default()
    }

    #[test]
    fn inline_hash_matches_spec_example() {
        let html = r#"<script>alert('Hello, world.');</script><script src="/a.js"></script><script type="module" src="x"></script>"#;
        assert_eq!(inline_script_hashes(html), vec!["'sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng='".to_string()]);
    }

    #[test]
    fn inline_hash_keeps_whitespace_and_dedupes() {
        assert_ne!(inline_script_hashes("<script> a </script>"), inline_script_hashes("<script>a</script>"));
        assert_eq!(inline_script_hashes("<script>a</script><script>a</script>").len(), 1);
    }

    #[test]
    fn missing_index_gives_no_hashes() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(read_script_hashes(dir.path()).is_empty());
    }

    #[test]
    fn app_csp_covers_inline_scripts_and_real_sources_of_index_html() {
        let html = index_html();
        let hashes = inline_script_hashes(&html);
        assert!(!hashes.is_empty());
        let csp = build_app_csp(&hashes);
        for h in &hashes {
            assert!(csp.contains(h.as_str()), "{h}");
        }
        for src in [
            "https://identitytoolkit.googleapis.com",
            "https://securetoken.googleapis.com",
            "https://fcmregistrations.googleapis.com",
            "https://firebaseinstallations.googleapis.com",
            "https://api.sunrisesunset.io",
            "https://vitals.vercel-insights.com",
        ] {
            assert!(directive_of(&csp, "connect-src").iter().any(|v| v == src), "{src}");
        }
        // the data comes from /api/data on this origin: the browser talks to Firestore no more
        assert!(!csp.contains("firestore.googleapis.com"), "{csp}");
        assert!(!html.contains("firebase-firestore"), "index.html loads no Firestore SDK");
        assert!(directive_of(&csp, "object-src").iter().any(|v| v == "'none'"));
        assert!(directive_of(&csp, "frame-ancestors").iter().any(|v| v == "'none'"));
        assert!(!directive_of(&csp, "script-src").iter().any(|v| v == "'unsafe-inline'"));
        assert!(!csp.contains("cdn.jsdelivr.net"));
        assert!(!csp.contains("vercel-scripts.com"));
    }

    #[test]
    fn gstatic_is_allowed_only_under_the_sdk_path() {
        let html = index_html();
        let csp = build_app_csp(&inline_script_hashes(&html));
        assert!(FIREBASE_SDK_BASE.starts_with("https://www.gstatic.com/firebasejs/"));
        for token in csp.split(' ').filter(|t| t.contains("gstatic.com")) {
            assert_eq!(token.trim_end_matches(';'), FIREBASE_SDK_BASE);
        }
        assert!(directive_of(&csp, "script-src").iter().any(|v| v == FIREBASE_SDK_BASE));
        for segment in html.split("src=\"https://www.gstatic.com/").skip(1) {
            let url = format!("https://www.gstatic.com/{}", segment.split('"').next().unwrap_or_default());
            assert!(url.starts_with(FIREBASE_SDK_BASE), "{url}");
        }
    }

    #[test]
    fn admin_paths() {
        for p in ["/admin", "/admin/", "/admin.html", "/admin/admin.js"] {
            assert!(is_admin_path(p), "{p}");
        }
        for p in ["/administrator", "/api/admin", "/", "/index.html"] {
            assert!(!is_admin_path(p), "{p}");
        }
    }

    #[test]
    fn hsts_only_in_production_over_https_and_not_on_vercel() {
        let https = {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-proto", HeaderValue::from_static("https, http"));
            h
        };
        let plain = HeaderMap::new();
        let prod = config(&[("NODE_ENV", "production")]);
        assert!(wants_hsts(&https, &prod));
        assert!(!wants_hsts(&plain, &prod), "plain HTTP");
        assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "production"), ("VERCEL", "1")])));
        assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "development")])));
        assert!(!wants_hsts(&https, &config(&[])));
        assert!(!wants_hsts(&https, &config(&[("NODE_ENV", " production ")])), "not trimmed, as in Node");
        assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "production"), ("VERCEL", " ")])), "a truthy VERCEL");
        let mut http = HeaderMap::new();
        http.insert("x-forwarded-proto", HeaderValue::from_static("http"));
        assert!(!wants_hsts(&http, &prod));
    }

    #[test]
    fn vercel_rules_are_in_vercel_json() {
        let vercel: Value = match std::fs::read_to_string(repo_root().join("vercel.json")) {
            Ok(text) => serde_json::from_str(&text).unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        let listed = vercel["headers"].as_array().cloned().unwrap_or_default();
        let rules = vercel_header_rules(&inline_script_hashes(&index_html()));
        for rule in rules.as_array().cloned().unwrap_or_default() {
            assert!(listed.contains(&rule), "rule missing in vercel.json: {rule}");
        }
    }

    fn app(config: Config, policy: CspPolicy) -> Router {
        let test = TestState::new(config, chrono::Utc::now());
        Router::new()
            .route("/", get(|| async { "ok" }))
            .route("/admin", get(|| async { "admin" }))
            .route("/admin/admin.js", get(|| async { "js" }))
            .layer(from_fn_with_state(test.state.clone(), security_headers))
            .layer(Extension(policy))
            .with_state(test.state)
    }

    async fn headers_of(app: Router, uri: &str, forwarded_proto: Option<&str>) -> HeaderMap {
        let mut builder = HttpRequest::builder().uri(uri);
        if let Some(proto) = forwarded_proto {
            builder = builder.header("x-forwarded-proto", proto);
        }
        let request = builder.body(Body::empty()).expect("request");
        app.oneshot(request).await.expect("response").headers().clone()
    }

    #[tokio::test]
    async fn middleware_sets_base_headers_on_every_response() {
        let policy = csp_policy_for(&repo_root());
        let headers = headers_of(app(config(&[]), policy.clone()), "/", None).await;
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["referrer-policy"], "strict-origin-when-cross-origin");
        assert_eq!(headers["permissions-policy"], PERMISSIONS_POLICY);
        assert_eq!(headers["x-frame-options"], "DENY");
        assert_eq!(headers["content-security-policy-report-only"], policy.0.as_str());
        assert!(headers.get("content-security-policy").is_none(), "app policy is report-only");
        assert!(headers.get("x-robots-tag").is_none());
        assert!(headers.get("strict-transport-security").is_none());
    }

    #[tokio::test]
    async fn middleware_admin_pages_get_enforced_csp_and_noindex() {
        let policy = csp_policy_for(&repo_root());
        for uri in ["/admin", "/admin/admin.js"] {
            let headers = headers_of(app(config(&[]), policy.clone()), uri, None).await;
            assert_eq!(headers["content-security-policy"], ADMIN_CSP, "{uri}");
            assert_eq!(headers["x-robots-tag"], "noindex, nofollow", "{uri}");
            assert_eq!(headers["cache-control"], "no-cache", "{uri}");
            assert!(headers.get("content-security-policy-report-only").is_some(), "{uri}");
        }
    }

    #[tokio::test]
    async fn middleware_sends_hsts_only_behind_https_in_production() {
        let policy = CspPolicy(build_app_csp(&[]));
        let prod = config(&[("NODE_ENV", "production")]);
        let secure = headers_of(app(prod.clone(), policy.clone()), "/", Some("https")).await;
        assert_eq!(secure["strict-transport-security"], HSTS);
        let plain = headers_of(app(prod, policy.clone()), "/", None).await;
        assert!(plain.get("strict-transport-security").is_none());
        let dev = headers_of(app(config(&[]), policy), "/", Some("https")).await;
        assert!(dev.get("strict-transport-security").is_none());
    }

    #[test]
    fn admin_headers_follow_the_path_the_file_service_will_serve() {
        for path in [
            "/admin",
            "/admin/",
            "/admin.html",
            "/admin/x.js",
            "/%61dmin",
            "/%61dmin.html",
            "/admin%2Ehtml",
            "//admin.html",
            "/admin//x.js",
            "/ADMIN.html",
            "/Admin/",
            "/%41DMIN",
        ] {
            assert!(is_admin_request_path(path), "{path}");
        }
        for path in ["/", "/index.html", "/administrator", "/api/admin-ish", "/x/admin.html", "/%2561dmin", "/admin%ZZ"] {
            assert!(!is_admin_request_path(path), "{path}");
        }
    }
}

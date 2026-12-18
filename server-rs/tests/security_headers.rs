//! Port of test/security-headers.test.js (and the header parts of
//! test/cache-headers.test.js that concern this module). Expected strings were
//! produced by running backend/security-headers.js.
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use axum::{Extension, Router};
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::security_headers::*;
use lepsi_rozvrh_server::state::TestState;
use std::collections::HashMap;
use std::path::Path;
use tower::ServiceExt;

const CSP_NO_HASHES: &str = "default-src 'self'; script-src 'self' https://www.gstatic.com/firebasejs/9.22.0/; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data:; connect-src 'self' https://identitytoolkit.googleapis.com https://securetoken.googleapis.com https://fcmregistrations.googleapis.com https://firebaseinstallations.googleapis.com https://www.gstatic.com/firebasejs/9.22.0/ https://api.sunrisesunset.io https://vitals.vercel-insights.com; frame-src https://barat-bakalari.firebaseapp.com; worker-src 'self'; manifest-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'; report-uri /api/csp-report";

const CSP_TWO_HASHES: &str = "default-src 'self'; script-src 'self' 'sha256-AAA=' 'sha256-BBB=' https://www.gstatic.com/firebasejs/9.22.0/; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data:; connect-src 'self' https://identitytoolkit.googleapis.com https://securetoken.googleapis.com https://fcmregistrations.googleapis.com https://firebaseinstallations.googleapis.com https://www.gstatic.com/firebasejs/9.22.0/ https://api.sunrisesunset.io https://vitals.vercel-insights.com; frame-src https://barat-bakalari.firebaseapp.com; worker-src 'self'; manifest-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'; report-uri /api/csp-report";

const INDEX_HASHES: [&str; 5] = [
    "'sha256-kD3cz6pNOhgrENGX9NF5FKbHe/6tGWmZNGVszMDPEKM='",
    "'sha256-+X5PicY23xM2OX+LAzJwcQyDR+pqREVxEb1FVnaIx0Q='",
    "'sha256-TcIZrF5NG7nbFnnTuPUU969YZcCRZApjnaaU/bQYiDU='",
    "'sha256-9uEhvVIKsWCJNsLxhnY5odnJXiy34eDiO9uykwW3dnU='",
    "'sha256-1FMHbFbzbWNI2bQ6RuvysLY8Tppxx1uDyR6nIgfPHSI='",
];

const ADMIN_CSP_JS: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn index_html() -> String {
    std::fs::read_to_string(repo_root().join("public/index.html")).expect("public/index.html")
}

fn config(pairs: &[(&str, &str)]) -> Config {
    let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Config::from_map(map)
}

fn s(v: &str) -> String {
    v.to_string()
}

// ---------------------------------------------------------------- constants

#[test]
fn constants_match_node() {
    assert_eq!(FIREBASE_SDK_BASE, "https://www.gstatic.com/firebasejs/9.22.0/");
    assert_eq!(CSP_REPORT_PATH, "/api/csp-report");
    assert_eq!(PERMISSIONS_POLICY, "camera=(), microphone=(), geolocation=(), payment=(), usb=(), browsing-topics=()");
    assert_eq!(ADMIN_CSP, ADMIN_CSP_JS);
    assert_eq!(HSTS, "max-age=63072000");
    assert_eq!(
        ADMIN_HEADERS,
        [("Content-Security-Policy", ADMIN_CSP_JS), ("X-Robots-Tag", "noindex, nofollow"), ("Cache-Control", "no-cache")]
    );
}

// ------------------------------------------------------------- CSP building

#[test]
fn app_csp_without_hashes_is_byte_identical_to_node() {
    assert_eq!(build_app_csp(&[]), CSP_NO_HASHES);
}

#[test]
fn app_csp_with_hashes_is_byte_identical_to_node() {
    assert_eq!(build_app_csp(&[s("'sha256-AAA='"), s("'sha256-BBB='")]), CSP_TWO_HASHES);
}

#[test]
fn app_csp_for_real_index_html_is_byte_identical_to_node() {
    let hashes = inline_script_hashes(&index_html());
    assert_eq!(hashes, INDEX_HASHES.iter().map(|h| h.to_string()).collect::<Vec<_>>());
    let expected = CSP_NO_HASHES.replace("'self' https://www.gstatic.com/firebasejs/9.22.0/; style-src", &format!("'self' {} https://www.gstatic.com/firebasejs/9.22.0/; style-src", INDEX_HASHES.join(" ")));
    assert_eq!(build_app_csp(&hashes), expected);
}

#[test]
fn csp_policy_for_reads_public_index_html_of_base_dir() {
    let policy = csp_policy_for(&repo_root());
    assert_eq!(policy.0, build_app_csp(&inline_script_hashes(&index_html())));
}

#[test]
fn csp_policy_for_missing_index_has_no_hashes() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert_eq!(csp_policy_for(dir.path()).0, CSP_NO_HASHES);
    assert!(read_script_hashes(dir.path()).is_empty());
}

#[test]
fn csp_policy_for_reads_the_given_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("public")).expect("mkdir");
    std::fs::write(dir.path().join("public/index.html"), "<script>alert('Hello, world.');</script>").expect("write");
    let policy = csp_policy_for(dir.path());
    assert!(policy.0.contains("'sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng='"));
    assert_eq!(read_script_hashes(dir.path()).len(), 1);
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
    let directive = |name: &str| -> Vec<&str> {
        csp.split("; ").find(|d| d.split(' ').next() == Some(name)).map(|d| d.split(' ').collect()).unwrap_or_default()
    };
    for src in [
        "https://identitytoolkit.googleapis.com", "https://securetoken.googleapis.com", "https://fcmregistrations.googleapis.com",
        "https://firebaseinstallations.googleapis.com", "https://api.sunrisesunset.io", "https://vitals.vercel-insights.com",
    ] {
        assert!(directive("connect-src").contains(&src), "{src}");
    }
    // the data comes from /api/data on this origin: the browser talks to Firestore no more
    assert!(!csp.contains("firestore.googleapis.com"), "{csp}");
    assert!(directive("object-src").contains(&"'none'"));
    assert!(directive("frame-ancestors").contains(&"'none'"));
    assert!(!directive("script-src").contains(&"'unsafe-inline'"));
    assert!(!csp.contains("cdn.jsdelivr.net"));
    assert!(!csp.contains("vercel-scripts.com"));
}

#[test]
fn gstatic_is_allowed_only_under_the_sdk_path() {
    let html = index_html();
    let csp = build_app_csp(&inline_script_hashes(&html));
    for token in csp.split(' ').filter(|t| t.contains("gstatic.com")) {
        assert_eq!(token.trim_end_matches(';'), FIREBASE_SDK_BASE);
    }
    for segment in html.split("src=\"https://www.gstatic.com/").skip(1) {
        let url = format!("https://www.gstatic.com/{}", segment.split('"').next().unwrap_or_default());
        assert!(url.starts_with(FIREBASE_SDK_BASE), "{url}");
    }
}

// ------------------------------------------------------------ inline hashes

#[test]
fn inline_hash_spec_example_and_src_scripts_are_skipped() {
    let html = r#"<script>alert('Hello, world.');</script><script src="/a.js"></script><script type="module" src="x"></script>"#;
    assert_eq!(inline_script_hashes(html), vec![s("'sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng='")]);
}

#[test]
fn inline_hash_edge_cases_like_node() {
    // whitespace is part of the hashed text
    assert_ne!(inline_script_hashes("<script> a </script>"), inline_script_hashes("<script>a</script>"));
    // duplicates removed, order kept
    assert_eq!(inline_script_hashes("<script>a</script><script>a</script>").len(), 1);
    let two = inline_script_hashes("<script>a</script><script>b</script><script>a</script>");
    assert_eq!(two.len(), 2);
    assert_eq!(two[0], inline_script_hashes("<script>a</script>")[0]);
    // case-insensitive tags, whitespace in the closing tag, attributes without src
    assert_eq!(inline_script_hashes("<SCRIPT type=\"module\">a</SCRIPT >"), inline_script_hashes("<script>a</script>"));
    // SRC attribute in any case / spacing is detected
    assert!(inline_script_hashes("<script SRC = \"x\"></script>").is_empty());
    // empty inline script is hashed (empty text)
    assert_eq!(inline_script_hashes("<script></script>"), vec![s("'sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU='")]);
    // "src" only inside the script body does not matter
    assert_eq!(inline_script_hashes("<script>var src=1;</script>").len(), 1);
    // data-src is not src= with a word boundary... \bsrc matches after '-' (Node regex does too)
    assert!(inline_script_hashes("<script data-src=\"x\">a</script>").is_empty());
    assert!(inline_script_hashes("").is_empty());
    assert!(inline_script_hashes("no scripts here").is_empty());
    // non-ASCII text is hashed as UTF-8 bytes
    assert_eq!(inline_script_hashes("<script>Lepší Rozvrh</script>").len(), 1);
}

#[test]
fn inline_hash_of_utf8_text_matches_node() {
    // node: sha256 base64 of "Lepší Rozvrh" (UTF-8)
    assert_eq!(inline_script_hashes("<script>Lepší Rozvrh</script>"), vec![s("'sha256-yazCDcJ5RwTZ+k0e2xd9zOADbQNo9CgybLL3O7NUuNM='")]);
}

// ---------------------------------------------------------------- helpers

#[test]
fn base_headers_are_the_five_node_headers_in_order() {
    let got = base_headers("CSP");
    assert_eq!(
        got,
        vec![
            ("X-Content-Type-Options", s("nosniff")),
            ("Referrer-Policy", s("strict-origin-when-cross-origin")),
            ("Permissions-Policy", s(PERMISSIONS_POLICY)),
            ("X-Frame-Options", s("DENY")),
            ("Content-Security-Policy-Report-Only", s("CSP")),
        ]
    );
}

#[test]
fn admin_path_detection_matches_node() {
    for p in ["/admin", "/admin/", "/admin.html", "/admin/admin.js", "/admin/a/b/c", "/admin/x.css"] {
        assert!(is_admin_path(p), "{p}");
    }
    for p in ["/administrator", "/admin.htm", "/admin.html/", "/admin.htmlx", "/api/admin", "/", "/index.html", "/Admin", "/ADMIN/", "/adm", "", "admin", "/x/admin/", "/admin2/"] {
        assert!(!is_admin_path(p), "{p}");
    }
}

#[test]
fn wants_hsts_matrix() {
    let hdr = |v: Option<&str>| {
        let mut h = HeaderMap::new();
        if let Some(v) = v {
            h.insert("x-forwarded-proto", HeaderValue::from_str(v).expect("header"));
        }
        h
    };
    let prod = config(&[("NODE_ENV", "production")]);
    for v in ["https", "HTTPS", "Https", " https ", "https, http", "https,http", "https,"] {
        assert!(wants_hsts(&hdr(Some(v)), &prod), "{v:?}");
    }
    for v in ["http", "http, https", "http,https", "", "ftp", "httpss", "wss"] {
        assert!(!wants_hsts(&hdr(Some(v)), &prod), "{v:?}");
    }
    assert!(!wants_hsts(&hdr(None), &prod));
    let https = hdr(Some("https"));
    assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "production"), ("VERCEL", "1")])));
    assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "production"), ("VERCEL", "yes")])));
    assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "development")])));
    assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "test")])));
    assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "Production")])));
    assert!(!wants_hsts(&https, &config(&[])));
    // VERCEL set to the empty string is falsy in Node
    assert!(wants_hsts(&https, &config(&[("NODE_ENV", "production"), ("VERCEL", "")])));
}

#[test]
fn node_env_must_equal_production_exactly() {
    // Node compares env.NODE_ENV !== 'production' without trimming.
    let https = {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        h
    };
    assert!(!wants_hsts(&https, &config(&[("NODE_ENV", " production ")])));
    assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "production\n")])));
    assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "production ")])));
    assert!(wants_hsts(&https, &config(&[("NODE_ENV", "production")])));
    // `env.VERCEL` is truthy for any non-empty string, whitespace included
    assert!(!wants_hsts(&https, &config(&[("NODE_ENV", "production"), ("VERCEL", " ")])));
}

#[test]
fn vercel_rules_shape_and_content() {
    let hashes: Vec<String> = INDEX_HASHES.iter().map(|h| h.to_string()).collect();
    let rules = vercel_header_rules(&hashes);
    let arr = rules.as_array().expect("array");
    assert_eq!(arr.len(), 4);
    let sources: Vec<&str> = arr.iter().map(|r| r["source"].as_str().unwrap_or("")).collect();
    assert_eq!(sources, ["/(.*)", "/admin", "/admin.html", "/admin/(.*)"]);
    let keys = |r: &serde_json::Value| -> Vec<String> {
        r["headers"].as_array().expect("headers").iter().map(|h| h["key"].as_str().unwrap_or("").to_string()).collect()
    };
    assert_eq!(
        keys(&arr[0]),
        ["X-Content-Type-Options", "Referrer-Policy", "Permissions-Policy", "X-Frame-Options", "Content-Security-Policy-Report-Only"]
    );
    for r in &arr[1..] {
        assert_eq!(keys(r), ["Content-Security-Policy", "X-Robots-Tag", "Cache-Control"]);
        assert_eq!(r["headers"][0]["value"], ADMIN_CSP_JS);
        assert_eq!(r["headers"][1]["value"], "noindex, nofollow");
        assert_eq!(r["headers"][2]["value"], "no-cache");
    }
    assert_eq!(arr[0]["headers"][4]["value"], build_app_csp(&hashes));
}

#[test]
fn vercel_json_has_the_managed_rules() {
    let text = std::fs::read_to_string(repo_root().join("vercel.json")).expect("vercel.json");
    let vercel: serde_json::Value = serde_json::from_str(&text).expect("json");
    let listed = vercel["headers"].as_array().cloned().unwrap_or_default();
    let rules = vercel_header_rules(&inline_script_hashes(&index_html()));
    for rule in rules.as_array().cloned().unwrap_or_default() {
        assert!(listed.contains(&rule), "rule missing in vercel.json: {rule}");
    }
}

// -------------------------------------------------------------- middleware

fn app_with(config: Config, policy: Option<CspPolicy>) -> Router {
    let test = TestState::new(config, chrono::Utc::now());
    let mut router = Router::new()
        .route("/", get(|| async { "ok" }))
        .route("/api/x", get(|| async { "api" }))
        .route("/index.html", get(|| async { "idx" }))
        .route("/admin", get(|| async { "admin" }))
        .route("/admin/", get(|| async { "admin slash" }))
        .route("/admin.html", get(|| async { "admin html" }))
        .route("/admin/admin.js", get(|| async { "js" }))
        .route("/administrator", get(|| async { "no" }))
        .route("/api/admin", get(|| async { "no" }))
        .route(
            "/custom",
            get(|| async {
                (
                    [
                        ("x-frame-options", "SAMEORIGIN"),
                        ("referrer-policy", "no-referrer"),
                        ("x-content-type-options", "custom"),
                        ("permissions-policy", "camera=(self)"),
                        ("content-security-policy-report-only", "default-src 'none'"),
                        ("strict-transport-security", "max-age=1"),
                    ],
                    "c",
                )
            }),
        )
        .route(
            "/admin/custom",
            get(|| async {
                (
                    [
                        ("content-security-policy", "default-src 'self'"),
                        ("cache-control", "max-age=3600"),
                        ("x-robots-tag", "all"),
                    ],
                    "ac",
                )
            }),
        )
        .layer(from_fn_with_state(test.state.clone(), security_headers));
    if let Some(policy) = policy {
        router = router.layer(Extension(policy));
    }
    router.with_state(test.state)
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
}

async fn ask(app: Router, uri: &str, proto: Option<&str>) -> Resp {
    let mut builder = Request::builder().uri(uri);
    if let Some(p) = proto {
        builder = builder.header("x-forwarded-proto", p);
    }
    let response = app.oneshot(builder.body(Body::empty()).expect("request")).await.expect("response");
    Resp { status: response.status(), headers: response.headers().clone() }
}

fn val<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

fn real_policy() -> CspPolicy {
    csp_policy_for(&repo_root())
}

fn assert_base(h: &HeaderMap, policy: &CspPolicy, what: &str) {
    assert_eq!(val(h, "x-content-type-options"), Some("nosniff"), "{what}");
    assert_eq!(val(h, "referrer-policy"), Some("strict-origin-when-cross-origin"), "{what}");
    assert_eq!(val(h, "x-frame-options"), Some("DENY"), "{what}");
    assert_eq!(val(h, "permissions-policy"), Some(PERMISSIONS_POLICY), "{what}");
    assert_eq!(val(h, "content-security-policy-report-only"), Some(policy.0.as_str()), "{what}");
}

#[tokio::test]
async fn base_headers_on_api_static_and_unknown_paths() {
    let policy = real_policy();
    for uri in ["/", "/api/x", "/index.html", "/administrator", "/api/admin", "/does-not-exist", "/?type=Teacher&id=UX"] {
        let r = ask(app_with(config(&[]), Some(policy.clone())), uri, None).await;
        assert_base(&r.headers, &policy, uri);
        assert!(r.headers.get("content-security-policy").is_none(), "{uri}: app policy is report-only");
        assert!(r.headers.get("x-robots-tag").is_none(), "{uri}");
        assert!(r.headers.get("strict-transport-security").is_none(), "{uri}");
        assert!(r.headers.get("cache-control").is_none(), "{uri}: middleware must not add Cache-Control outside /admin");
    }
}

#[tokio::test]
async fn base_headers_also_on_404() {
    let policy = real_policy();
    let r = ask(app_with(config(&[]), Some(policy.clone())), "/nope", None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_base(&r.headers, &policy, "404");
}

#[tokio::test]
async fn app_policy_equals_node_policy_for_index_html() {
    let policy = real_policy();
    let r = ask(app_with(config(&[]), Some(policy)), "/", None).await;
    assert_eq!(val(&r.headers, "content-security-policy-report-only"), Some(build_app_csp(&inline_script_hashes(&index_html())).as_str()));
}

#[tokio::test]
async fn admin_pages_get_enforced_csp_noindex_and_no_cache() {
    let policy = real_policy();
    for uri in ["/admin", "/admin/", "/admin.html", "/admin/admin.js", "/admin?x=1", "/admin.html?v=2"] {
        let r = ask(app_with(config(&[]), Some(policy.clone())), uri, None).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
        assert_eq!(val(&r.headers, "content-security-policy"), Some(ADMIN_CSP_JS), "{uri}");
        assert_eq!(val(&r.headers, "x-robots-tag"), Some("noindex, nofollow"), "{uri}");
        assert_eq!(val(&r.headers, "cache-control"), Some("no-cache"), "{uri}");
        // base headers (including the report-only app policy) are still present
        assert_base(&r.headers, &policy, uri);
    }
}

#[tokio::test]
async fn admin_headers_only_on_admin_paths() {
    let policy = real_policy();
    for uri in ["/administrator", "/api/admin", "/", "/index.html"] {
        let r = ask(app_with(config(&[]), Some(policy.clone())), uri, None).await;
        assert!(r.headers.get("content-security-policy").is_none(), "{uri}");
        assert!(r.headers.get("x-robots-tag").is_none(), "{uri}");
        assert!(r.headers.get("cache-control").is_none(), "{uri}");
    }
}

#[tokio::test]
async fn single_value_per_header_name() {
    let policy = real_policy();
    for uri in ["/", "/admin"] {
        let r = ask(app_with(config(&[("NODE_ENV", "production")]), Some(policy.clone())), uri, Some("https")).await;
        for name in [
            "x-content-type-options", "referrer-policy", "permissions-policy", "x-frame-options",
            "content-security-policy-report-only", "content-security-policy", "x-robots-tag", "cache-control", "strict-transport-security",
        ] {
            assert!(r.headers.get_all(name).iter().count() <= 1, "{uri} {name}");
        }
    }
}

#[tokio::test]
async fn without_policy_extension_the_csp_has_no_hashes() {
    let r = ask(app_with(config(&[]), None), "/", None).await;
    assert_eq!(val(&r.headers, "content-security-policy-report-only"), Some(CSP_NO_HASHES));
}

#[tokio::test]
async fn handler_set_headers_are_not_overwritten() {
    // Express: the middleware sets headers first, a handler's res.set / res.setHeader wins.
    let policy = real_policy();
    let r = ask(app_with(config(&[("NODE_ENV", "production")]), Some(policy.clone())), "/custom", Some("https")).await;
    assert_eq!(val(&r.headers, "x-frame-options"), Some("SAMEORIGIN"));
    assert_eq!(val(&r.headers, "referrer-policy"), Some("no-referrer"));
    assert_eq!(val(&r.headers, "x-content-type-options"), Some("custom"));
    assert_eq!(val(&r.headers, "permissions-policy"), Some("camera=(self)"));
    assert_eq!(val(&r.headers, "content-security-policy-report-only"), Some("default-src 'none'"));
    assert_eq!(val(&r.headers, "strict-transport-security"), Some("max-age=1"));
    for name in ["x-frame-options", "referrer-policy", "x-content-type-options", "permissions-policy", "content-security-policy-report-only", "strict-transport-security"] {
        assert_eq!(r.headers.get_all(name).iter().count(), 1, "{name}");
    }
}

#[tokio::test]
async fn handler_set_admin_headers_are_not_overwritten() {
    let policy = real_policy();
    let r = ask(app_with(config(&[]), Some(policy.clone())), "/admin/custom", None).await;
    assert_eq!(val(&r.headers, "content-security-policy"), Some("default-src 'self'"));
    assert_eq!(val(&r.headers, "cache-control"), Some("max-age=3600"));
    assert_eq!(val(&r.headers, "x-robots-tag"), Some("all"));
    assert_base(&r.headers, &policy, "admin custom");
    for name in ["content-security-policy", "cache-control", "x-robots-tag"] {
        assert_eq!(r.headers.get_all(name).iter().count(), 1, "{name}");
    }
}

#[tokio::test]
async fn hsts_matrix_through_the_middleware() {
    let policy = real_policy();
    let prod = config(&[("NODE_ENV", "production")]);
    let run = |cfg: Config, proto: Option<&'static str>| {
        let policy = policy.clone();
        async move { ask(app_with(cfg, Some(policy)), "/", proto).await.headers.get("strict-transport-security").and_then(|v| v.to_str().ok().map(String::from)) }
    };
    assert_eq!(run(prod.clone(), Some("https")).await.as_deref(), Some(HSTS));
    assert_eq!(run(prod.clone(), Some("https, http")).await.as_deref(), Some(HSTS), "first hop decides");
    assert_eq!(run(prod.clone(), Some("HTTPS")).await.as_deref(), Some(HSTS));
    assert_eq!(run(prod.clone(), None).await, None, "plain HTTP");
    assert_eq!(run(prod.clone(), Some("http")).await, None);
    assert_eq!(run(prod.clone(), Some("http, https")).await, None);
    assert_eq!(run(config(&[("NODE_ENV", "production"), ("VERCEL", "1")]), Some("https")).await, None, "Vercel adds its own");
    assert_eq!(run(config(&[("NODE_ENV", "development")]), Some("https")).await, None);
    assert_eq!(run(config(&[]), Some("https")).await, None);
}

#[tokio::test]
async fn hsts_is_also_sent_on_admin_and_404_in_production() {
    let policy = real_policy();
    let prod = config(&[("NODE_ENV", "production")]);
    for uri in ["/admin", "/nope", "/api/x"] {
        let r = ask(app_with(prod.clone(), Some(policy.clone())), uri, Some("https")).await;
        assert_eq!(val(&r.headers, "strict-transport-security"), Some(HSTS), "{uri}");
    }
}

//! google_auth: service-account JWT bearer flow and token cache.
mod common;

use common::*;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::google_auth::{DEFAULT_TOKEN_URI, GoogleAuth, load_service_account, parse_service_account};
use lepsi_rozvrh_server::ports::{AccessTokens, FixedClock};
use serde_json::{Value, json};
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

const TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const SCOPE_A: &str = "https://www.googleapis.com/auth/datastore";
const SCOPE_B: &str = "https://www.googleapis.com/auth/firebase.messaging";
const EMAIL: &str = "dummy@example-project.iam.gserviceaccount.com";

fn account_json_with(project: &str, key: &str, token_uri: Option<&str>) -> String {
    let mut v = json!({
        "type": "service_account",
        "project_id": project,
        "client_email": EMAIL,
        "private_key": key,
    });
    if let Some(u) = token_uri {
        v["token_uri"] = json!(u);
    }
    v.to_string()
}

fn account_json(project: &str) -> String {
    account_json_with(project, KEY_PEM, Some(TOKEN_URI))
}

fn token_body(token: &str, expires_in: i64) -> String {
    json!({ "access_token": token, "expires_in": expires_in, "token_type": "Bearer" }).to_string()
}

fn setup() -> (Arc<ScriptedHttp>, Arc<FixedClock>, GoogleAuth) {
    let http = Arc::new(ScriptedHttp::new(200, &[], &token_body("token-1", 3600)));
    let clock = Arc::new(FixedClock::new(at(0)));
    let account = parse_service_account(&account_json("example-project")).expect("account parses");
    let auth = GoogleAuth::new(account, http.clone(), clock.clone());
    (http, clock, auth)
}

fn form(body: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(body.as_bytes()).into_owned().collect()
}

fn assertion_of(http: &ScriptedHttp, index: usize) -> String {
    let requests = http.requests.lock().unwrap();
    let fields = form(requests[index].body.as_deref().expect("body"));
    fields.into_iter().find(|(k, _)| k == "assertion").expect("assertion field").1
}

#[tokio::test]
async fn assertion_header_claims_and_signature() {
    let (http, _clock, auth) = setup();
    assert_eq!(auth.access_token(&[SCOPE_A]).await.expect("token"), "token-1");
    let jwt = assertion_of(&http, 0);

    let header = decode_header(&jwt).expect("header");
    assert_eq!(header.alg, Algorithm::RS256);
    assert_eq!(jwt_part(&jwt, 0)["alg"], "RS256");

    let claims = jwt_part(&jwt, 1);
    assert_eq!(claims["iss"], EMAIL);
    assert_eq!(claims["scope"], SCOPE_A);
    assert_eq!(claims["aud"], TOKEN_URI);
    let iat = claims["iat"].as_i64().expect("iat");
    let exp = claims["exp"].as_i64().expect("exp");
    assert_eq!(iat, at(0).timestamp());
    assert_eq!(exp - iat, 3600);
    // Google refuses a `sub` that differs from iss; none is fine, but if present it must be the email.
    if let Some(sub) = claims.get("sub") {
        assert_eq!(sub, EMAIL);
    }

    // The signature verifies against the public half of the key.
    let key = DecodingKey::from_rsa_components(KEY_N, "AQAB").expect("key");
    let mut validation = Validation::new(Algorithm::RS256);
    validation.validate_exp = false;
    validation.set_audience(&[TOKEN_URI]);
    validation.required_spec_claims.clear();
    decode::<Value>(&jwt, &key, &validation).expect("signature verifies");
    // And not against another key.
    let other = DecodingKey::from_rsa_components(OTHER_KEY_N, "AQAB").expect("key");
    assert!(decode::<Value>(&jwt, &other, &validation).is_err());
}

#[tokio::test]
async fn request_is_a_form_post_to_token_uri() {
    let (http, _clock, auth) = setup();
    auth.access_token(&[SCOPE_A]).await.expect("token");
    let requests = http.requests.lock().unwrap();
    let r = &requests[0];
    assert_eq!(r.method, "POST");
    assert_eq!(r.url, TOKEN_URI);
    assert!(
        r.headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.starts_with("application/x-www-form-urlencoded")),
        "headers: {:?}",
        r.headers
    );
    let fields = form(r.body.as_deref().expect("body"));
    assert_eq!(fields.len(), 2, "only grant_type and assertion: {fields:?}");
    let get = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    assert_eq!(get("grant_type").as_deref(), Some("urn:ietf:params:oauth:grant-type:jwt-bearer"));
    assert_eq!(get("assertion").expect("assertion").split('.').count(), 3);
    assert!(r.timeout_ms.is_none() || r.timeout_ms.unwrap() >= 1000);
}

#[tokio::test]
async fn custom_token_uri_is_used_for_post_and_audience() {
    let uri = "http://127.0.0.1:9/oauth/token";
    let http = Arc::new(ScriptedHttp::new(200, &[], &token_body("t", 3600)));
    let account = parse_service_account(&account_json_with("p", KEY_PEM, Some(uri))).unwrap();
    let auth = GoogleAuth::new(account, http.clone(), Arc::new(FixedClock::new(at(0))));
    auth.access_token(&[SCOPE_A]).await.expect("token");
    assert_eq!(http.requests.lock().unwrap()[0].url, uri);
    assert_eq!(jwt_part(&assertion_of(&http, 0), 1)["aud"], uri);
}

#[tokio::test]
async fn token_is_cached_until_shortly_before_expiry() {
    let (http, clock, auth) = setup();
    auth.access_token(&[SCOPE_A]).await.expect("token");
    clock.set(at(3000));
    assert_eq!(auth.access_token(&[SCOPE_A]).await.unwrap(), "token-1");
    assert_eq!(http.count(), 1, "still valid at 3000 s");

    http.set_body(200, &[], &token_body("token-2", 3600));
    clock.set(at(3599));
    assert_eq!(auth.access_token(&[SCOPE_A]).await.unwrap(), "token-2", "refreshed before expiry");
    assert_eq!(http.count(), 2);

    // An already expired token is of course not served.
    http.set_body(200, &[], &token_body("token-3", 3600));
    clock.set(at(3599 + 4000));
    assert_eq!(auth.access_token(&[SCOPE_A]).await.unwrap(), "token-3");
}

#[tokio::test]
async fn short_lived_token_is_not_reused() {
    let (http, _clock, auth) = setup();
    http.set_body(200, &[], &token_body("short", 20));
    auth.access_token(&[SCOPE_A]).await.expect("token");
    auth.access_token(&[SCOPE_A]).await.expect("token");
    assert_eq!(http.count(), 2, "a token that lives 20 s must not be served from the cache");
}

#[tokio::test]
async fn cache_is_per_scope_set_and_order_independent() {
    let (http, _clock, auth) = setup();
    auth.access_token(&[SCOPE_A]).await.unwrap();
    auth.access_token(&[SCOPE_B]).await.unwrap();
    assert_eq!(http.count(), 2, "different scopes, different tokens");
    auth.access_token(&[SCOPE_A, SCOPE_B]).await.unwrap();
    assert_eq!(http.count(), 3, "a union is a new scope set");
    auth.access_token(&[SCOPE_B, SCOPE_A]).await.unwrap();
    auth.access_token(&[SCOPE_A, SCOPE_B, SCOPE_A]).await.unwrap();
    assert_eq!(http.count(), 3, "order and duplicates do not matter");
    let claims = jwt_part(&assertion_of(&http, 2), 1);
    let scopes: Vec<&str> = claims["scope"].as_str().unwrap().split(' ').collect();
    assert_eq!(scopes.len(), 2);
    assert!(scopes.contains(&SCOPE_A) && scopes.contains(&SCOPE_B));
}

#[tokio::test]
async fn empty_scope_list_is_an_error_without_request() {
    let (http, _clock, auth) = setup();
    assert!(auth.access_token(&[]).await.is_err());
    assert_eq!(http.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_callers_share_one_request() {
    let (http, _clock, auth) = setup();
    http.set_delay(Duration::from_millis(150));
    let auth = Arc::new(auth);
    let mut handles = Vec::new();
    for _ in 0..25 {
        let auth = auth.clone();
        handles.push(tokio::spawn(async move { auth.access_token(&[SCOPE_A]).await }));
    }
    for h in handles {
        assert_eq!(h.await.unwrap().expect("token"), "token-1");
    }
    assert_eq!(http.count(), 1, "one token request for all concurrent callers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_request_for_one_scope_does_not_block_cached_tokens() {
    let (http, _clock, auth) = setup();
    let auth = Arc::new(auth);
    auth.access_token(&[SCOPE_A]).await.expect("primed");
    http.set_delay(Duration::from_secs(3));
    let slow = {
        let auth = auth.clone();
        tokio::spawn(async move { auth.access_token(&[SCOPE_B]).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let cached = tokio::time::timeout(Duration::from_secs(1), auth.access_token(&[SCOPE_A])).await;
    assert!(cached.is_ok(), "a cached token waited behind another scope's token request");
    assert_eq!(cached.unwrap().expect("token"), "token-1");
    slow.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_callers_share_a_failed_request() {
    let (http, _clock, auth) = setup();
    http.set_body(500, &[], "oops");
    http.set_delay(Duration::from_millis(300));
    let auth = Arc::new(auth);
    let mut handles = Vec::new();
    for _ in 0..10 {
        let auth = auth.clone();
        handles.push(tokio::spawn(async move { auth.access_token(&[SCOPE_A]).await }));
    }
    for h in handles {
        assert!(matches!(h.await.unwrap(), Err(AppError::Upstream(_))));
    }
    assert_eq!(http.count(), 1, "waiters use the outcome of the request they waited for");
}

#[tokio::test]
async fn failed_request_is_not_cached() {
    let (http, _clock, auth) = setup();
    http.set_body(500, &[], "oops");
    assert!(auth.access_token(&[SCOPE_A]).await.is_err());
    http.set_body(200, &[], &token_body("ok", 3600));
    assert_eq!(auth.access_token(&[SCOPE_A]).await.unwrap(), "ok");
    assert_eq!(http.count(), 2);
}

#[tokio::test]
async fn errors_never_leak_assertion_key_or_body() {
    let (http, _clock, auth) = setup();
    http.set_body(400, &[], r#"{"error":"invalid_grant","error_description":"SECRET_BODY_TEXT"}"#);
    let err = auth.access_token(&[SCOPE_A]).await.expect_err("400");
    let assertion = assertion_of(&http, 0);
    let text = format!("{err} | {err:?}");
    assert!(matches!(err, AppError::Upstream(_)), "400 from Google is an upstream error: {text}");
    assert!(text.contains("400"), "status in message: {text}");
    assert!(!text.contains(&assertion), "assertion leaked");
    assert!(!text.contains("eyJ"), "JWT material leaked");
    assert!(!text.contains("PRIVATE KEY"));
    assert!(!text.contains("SECRET_BODY_TEXT"), "response body leaked");

    // 200 with a broken body.
    http.set_body(200, &[], "SECRET_BODY_TEXT not json");
    let err = auth.access_token(&[SCOPE_A]).await.expect_err("bad body");
    let text = format!("{err} | {err:?}");
    assert!(matches!(err, AppError::Upstream(_)), "{text}");
    assert!(!text.contains("SECRET_BODY_TEXT"));

    // 200 without access_token.
    http.set_body(200, &[], r#"{"expires_in":3600}"#);
    assert!(auth.access_token(&[SCOPE_A]).await.is_err());
}

#[tokio::test]
async fn invalid_private_key_error_does_not_echo_key() {
    let bad = "-----BEGIN PRIVATE KEY-----\nSECRETKEYMATERIAL1234\n-----END PRIVATE KEY-----\n";
    let account = parse_service_account(&account_json_with("p", bad, None)).expect("parses; key checked on use");
    let http = Arc::new(ScriptedHttp::new(200, &[], &token_body("t", 3600)));
    let auth = GoogleAuth::new(account, http.clone(), Arc::new(FixedClock::new(at(0))));
    let err = auth.access_token(&[SCOPE_A]).await.expect_err("bad key");
    let text = format!("{err} | {err:?}");
    assert!(!text.contains("SECRETKEYMATERIAL1234"), "{text}");
    assert_eq!(http.count(), 0, "nothing is sent with an unusable key");
}

#[test]
fn token_uri_defaults_and_project_id() {
    let parsed = parse_service_account(&account_json_with("my-project", KEY_PEM, None)).expect("parses");
    assert_eq!(parsed.token_uri, DEFAULT_TOKEN_URI);
    assert_eq!(DEFAULT_TOKEN_URI, TOKEN_URI);
    let auth = GoogleAuth::new(
        parsed,
        Arc::new(ScriptedHttp::new(200, &[], "{}")),
        Arc::new(FixedClock::new(at(0))),
    );
    assert_eq!(auth.project_id(), "my-project");
}

#[test]
fn parse_errors_are_config_errors_and_do_not_echo_secrets() {
    for bad in ["", "not json", "[]", "null", r#"{"project_id":"p","client_email":"a@b.c"}"#, r#"{"client_email":"a@b.c","private_key":"k"}"#] {
        assert!(matches!(parse_service_account(bad), Err(AppError::Config(_))), "input: {bad}");
    }
    // A JSON string holding just the key (a mis-set variable): serde echoes the value in its type error.
    let just_key = serde_json::to_string(KEY_PEM).unwrap();
    let err = parse_service_account(&just_key).expect_err("not an object");
    let text = format!("{err} | {err:?}");
    assert!(!text.contains("MIIE"), "key material leaked in: {text}");
}

#[test]
fn debug_of_account_redacts_key() {
    let account = parse_service_account(&account_json("p")).unwrap();
    for text in [format!("{account:?}"), format!("{account:#?}")] {
        assert!(!text.contains("PRIVATE KEY"));
        assert!(!text.contains("MIIE"));
        assert!(!text.contains(KEY_PEM.lines().nth(2).unwrap()));
        assert!(text.contains(EMAIL), "non-secret fields stay visible");
    }
}

#[test]
fn load_order_env_json_then_path_then_error() {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    write!(file, "{}", account_json("from-file")).unwrap();
    let path = file.path().to_string_lossy().into_owned();

    let both = Config {
        firebase_service_account: Some(account_json("from-env")),
        firebase_service_account_path: Some(path.clone()),
        ..Default::default()
    };
    assert_eq!(load_service_account(&both).unwrap().project_id, "from-env");

    let only_path = Config { firebase_service_account_path: Some(path.clone()), ..Default::default() };
    assert_eq!(load_service_account(&only_path).unwrap().project_id, "from-file");

    // A broken env value is an error; it must not silently fall back to the file.
    let broken_env = Config {
        firebase_service_account: Some("{broken".into()),
        firebase_service_account_path: Some(path),
        ..Default::default()
    };
    assert!(matches!(load_service_account(&broken_env), Err(AppError::Config(_))));

    match load_service_account(&Config::default()) {
        Err(AppError::Config(m)) => {
            assert!(m.starts_with("Firebase credentials not found!"));
            assert!(m.contains("FIREBASE_SERVICE_ACCOUNT_PATH=./firebase-service-account.json"));
            assert!(m.contains("FIREBASE_SERVICE_ACCOUNT={...json...}"));
        }
        other => panic!("expected Config error, got {other:?}"),
    }
}

#[test]
fn load_from_missing_or_invalid_file_is_config_error() {
    let missing = Config {
        firebase_service_account_path: Some("/nonexistent-dir-xyz/sa.json".into()),
        ..Default::default()
    };
    match load_service_account(&missing) {
        Err(AppError::Config(m)) => assert!(m.contains("/nonexistent-dir-xyz/sa.json"), "names the file: {m}"),
        other => panic!("expected Config error, got {other:?}"),
    }
    let mut file = tempfile::NamedTempFile::new().unwrap();
    write!(file, "{{\"project_id\": \"p\"").unwrap();
    let invalid = Config {
        firebase_service_account_path: Some(file.path().to_string_lossy().into_owned()),
        ..Default::default()
    };
    assert!(matches!(load_service_account(&invalid), Err(AppError::Config(_))));
}

//! id_token: Firebase ID token verification, key cache and abuse resistance.
mod common;

use common::*;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::id_token::FirebaseIdTokens;
use lepsi_rozvrh_server::ports::{FixedClock, TokenVerifier};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const PROJECT: &str = "test-project";
const KID: &str = "kid-1";
const KEYS_URL: &str = "http://127.0.0.1:1/jwk";

fn now() -> i64 {
    at(0).timestamp()
}

fn claims() -> Value {
    json!({
        "iss": format!("https://securetoken.google.com/{PROJECT}"),
        "aud": PROJECT,
        "sub": "user-123",
        "iat": now() - 10,
        "auth_time": now() - 10,
        "exp": now() + 3000,
        "firebase": { "sign_in_provider": "anonymous", "identities": {} }
    })
}

fn claims_with(f: impl FnOnce(&mut Value)) -> Value {
    let mut c = claims();
    f(&mut c);
    c
}

fn sign_with(pem: &str, kid: Option<&str>, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = kid.map(str::to_string);
    encode(&header, claims, &EncodingKey::from_rsa_pem(pem.as_bytes()).expect("pem")).expect("sign")
}

fn sign(claims: &Value) -> String {
    sign_with(KEY_PEM, Some(KID), claims)
}

fn keys_body() -> String {
    jwk_set(&[(KID, KEY_N)])
}

struct Env {
    http: Arc<ScriptedHttp>,
    clock: Arc<FixedClock>,
    verifier: Arc<FirebaseIdTokens>,
}

fn env_with(headers: &[(&str, &str)]) -> Env {
    let http = Arc::new(ScriptedHttp::new(200, headers, &keys_body()));
    let clock = Arc::new(FixedClock::new(at(0)));
    let verifier = Arc::new(
        FirebaseIdTokens::new(PROJECT.to_string(), http.clone(), clock.clone()).with_keys_url(KEYS_URL),
    );
    Env { http, clock, verifier }
}

fn env() -> Env {
    env_with(&[("cache-control", "public, max-age=19000, must-revalidate, no-transform")])
}

async fn rejects(env: &Env, token: &str, what: &str) {
    match env.verifier.verify_id_token(token).await {
        Err(AppError::Unauthorized(m)) => {
            assert!(!m.contains(token) || token.len() < 8, "{what}: error echoes the token");
        }
        Err(other) => panic!("{what}: expected Unauthorized, got {other:?}"),
        Ok(v) => panic!("{what}: token accepted: {v:?}"),
    }
}

#[tokio::test]
async fn valid_token_is_accepted_and_mapped() {
    let e = env();
    let v = e.verifier.verify_id_token(&sign(&claims())).await.expect("valid");
    assert_eq!(v.uid, "user-123");
    assert_eq!(v.auth_time, Some(now() - 10));
    assert_eq!(v.sign_in_provider.as_deref(), Some("anonymous"));
    assert_eq!(v.claims["aud"], PROJECT);
    // Key download request.
    let reqs = e.http.requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].url, KEYS_URL);
    assert!(reqs[0].timeout_ms.is_some(), "key download needs a timeout");
}

#[tokio::test]
async fn boundary_claims_are_accepted() {
    let e = env();
    let sub128 = "u".repeat(128);
    for (what, c) in [
        ("sub of 128 chars", claims_with(|c| c["sub"] = json!(sub128))),
        ("iat == now", claims_with(|c| c["iat"] = json!(now()))),
        ("auth_time == now", claims_with(|c| c["auth_time"] = json!(now()))),
        ("exp == now + 1", claims_with(|c| c["exp"] = json!(now() + 1))),
        ("no firebase claim", claims_with(|c| { c.as_object_mut().unwrap().remove("firebase"); })),
    ] {
        let v = e.verifier.verify_id_token(&sign(&c)).await.unwrap_or_else(|err| panic!("{what}: {err:?}"));
        if what == "no firebase claim" {
            assert_eq!(v.sign_in_provider, None);
        }
    }
}

#[tokio::test]
async fn claim_rejections() {
    let e = env();
    let sub129 = "u".repeat(129);
    let cases: Vec<(&str, Value)> = vec![
        ("wrong aud", claims_with(|c| c["aud"] = json!("other-project"))),
        ("aud missing", claims_with(|c| { c.as_object_mut().unwrap().remove("aud"); })),
        ("aud number", claims_with(|c| c["aud"] = json!(1))),
        ("wrong iss", claims_with(|c| c["iss"] = json!("https://securetoken.google.com/other"))),
        ("iss accounts.google.com", claims_with(|c| c["iss"] = json!("https://accounts.google.com"))),
        ("iss trailing slash", claims_with(|c| c["iss"] = json!(format!("https://securetoken.google.com/{PROJECT}/")))),
        ("iss missing", claims_with(|c| { c.as_object_mut().unwrap().remove("iss"); })),
        ("expired", claims_with(|c| c["exp"] = json!(now() - 1))),
        ("expired long ago", claims_with(|c| c["exp"] = json!(now() - 100_000))),
        ("exp missing", claims_with(|c| { c.as_object_mut().unwrap().remove("exp"); })),
        ("exp string", claims_with(|c| c["exp"] = json!("9999999999"))),
        ("iat in the future", claims_with(|c| c["iat"] = json!(now() + 3600))),
        ("auth_time in the future", claims_with(|c| c["auth_time"] = json!(now() + 3600))),
        ("empty sub", claims_with(|c| c["sub"] = json!(""))),
        ("sub too long", claims_with(|c| c["sub"] = json!(sub129))),
        ("sub missing", claims_with(|c| { c.as_object_mut().unwrap().remove("sub"); })),
        ("sub number", claims_with(|c| c["sub"] = json!(123))),
        ("sub null", claims_with(|c| c["sub"] = Value::Null)),
    ];
    for (what, c) in cases {
        rejects(&e, &sign(&c), what).await;
    }
}

#[tokio::test]
async fn time_follows_the_injected_clock() {
    let e = env();
    let token = sign(&claims());
    assert!(e.verifier.verify_id_token(&token).await.is_ok());
    e.clock.set(at(3001));
    rejects(&e, &token, "after exp").await;
    // A token issued "later" is not yet valid at an earlier clock.
    e.clock.set(at(-100));
    rejects(&e, &token, "iat in the future for the clock").await;
}

#[tokio::test]
async fn algorithm_and_signature_attacks() {
    let e = env();
    let c = claims();
    let h = |alg: &str| b64(json!({ "alg": alg, "typ": "JWT", "kid": KID }).to_string().as_bytes());
    let payload = b64(c.to_string().as_bytes());

    rejects(&e, &format!("{}.{payload}.", h("none")), "alg none").await;
    rejects(&e, &format!("{}.{payload}.AAAA", h("none")), "alg none with signature").await;
    rejects(&e, &format!("{}.{payload}.AAAA", h("None")), "alg None").await;
    rejects(&e, &format!("{}.{payload}.{}", h("RS384"), b64(&[1u8; 256])), "alg RS384").await;
    rejects(&e, &format!("{}.{payload}.{}", h("PS256"), b64(&[1u8; 256])), "alg PS256").await;

    // HS256 using the public modulus as the HMAC secret.
    let mut hs = Header::new(Algorithm::HS256);
    hs.kid = Some(KID.into());
    let forged = encode(&hs, &c, &EncodingKey::from_secret(KEY_N.as_bytes()).unwrap()).unwrap();
    rejects(&e, &forged, "HS256 key confusion").await;

    // Signed by another key but claiming the known kid.
    rejects(&e, &sign_with(OTHER_KEY_PEM, Some(KID), &c), "foreign signature").await;

    // Tampered payload with the original signature.
    let good = sign(&c);
    let parts: Vec<&str> = good.split('.').collect();
    let evil = claims_with(|c| c["sub"] = json!("admin"));
    let tampered = format!("{}.{}.{}", parts[0], b64(evil.to_string().as_bytes()), parts[2]);
    rejects(&e, &tampered, "tampered payload").await;
    // Tampered header (kid swapped to itself but alg changed) keeps signature of other header.
    let mut sig = parts[2].to_string();
    let last = sig.pop().unwrap();
    sig.push(if last == 'A' { 'B' } else { 'A' });
    rejects(&e, &format!("{}.{}.{sig}", parts[0], parts[1]), "flipped signature bit").await;
    rejects(&e, &format!("{}.{}.", parts[0], parts[1]), "empty signature").await;
    rejects(&e, &format!("{}.{}.{}", parts[0], parts[1], &parts[2][..parts[2].len() / 2]), "truncated signature").await;
}

#[tokio::test]
async fn kid_problems() {
    let e = env();
    let c = claims();
    rejects(&e, &sign_with(KEY_PEM, None, &c), "missing kid").await;
    rejects(&e, &sign_with(KEY_PEM, Some("not-a-published-kid"), &c), "unknown kid").await;
    rejects(&e, &sign_with(KEY_PEM, Some(""), &c), "empty kid").await;
}

#[tokio::test]
async fn garbage_strings_are_unauthorized_and_cause_no_download() {
    let e = env();
    let mut inputs: Vec<String> = vec![
        "", " ", "abc", "a.b", "a.b.c", "a.b.c.d", "....", ".", "..", "Bearer x.y.z", "null", "{}", "[]",
        "eyJhbGciOiJSUzI1NiJ9", "eyJhbGciOiJSUzI1NiJ9.", "eyJhbGciOiJSUzI1NiJ9..", "eyJhbGciOiJSUzI1NiJ9.e30.",
        "\u{0}.\u{0}.\u{0}", "čeština.žluťoučký.kůň", "%%%.%%%.%%%", "eyJ.eyJ.eyJ",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    inputs.push("A".repeat(1_000_000));
    inputs.push(format!("{0}.{0}.{0}", "A".repeat(100_000)));
    for input in &inputs {
        rejects(&e, input, &format!("garbage {:.20?}", input)).await;
    }
    assert_eq!(e.http.count(), 0, "unparseable tokens must not make a key download");
    // alg none / HS256 / missing kid are rejected before any download too.
    let none = format!("{}.{}.", b64(br#"{"alg":"none","kid":"kid-1"}"#), b64(claims().to_string().as_bytes()));
    rejects(&e, &none, "alg none").await;
    rejects(&e, &sign_with(KEY_PEM, None, &claims()), "no kid").await;
    assert_eq!(e.http.count(), 0);
}

#[tokio::test]
async fn keys_are_cached_for_max_age_only() {
    let e = env_with(&[("cache-control", "public, max-age=300, must-revalidate")]);
    let t = sign(&claims_with(|c| c["exp"] = json!(now() + 100_000)));
    e.verifier.verify_id_token(&t).await.expect("ok");
    e.clock.set(at(299));
    e.verifier.verify_id_token(&t).await.expect("ok");
    assert_eq!(e.http.count(), 1, "cached within max-age");
    e.clock.set(at(301));
    e.verifier.verify_id_token(&t).await.expect("ok");
    assert_eq!(e.http.count(), 2, "refetched after max-age");
}

#[tokio::test]
async fn max_age_header_name_and_default() {
    // Header name in another case.
    let e = env_with(&[("Cache-Control", "max-age=60")]);
    let t = sign(&claims_with(|c| c["exp"] = json!(now() + 10_000_000)));
    e.verifier.verify_id_token(&t).await.unwrap();
    e.clock.set(at(61));
    e.verifier.verify_id_token(&t).await.unwrap();
    assert_eq!(e.http.count(), 2);

    // No header: some finite default, not forever and not "every request".
    let e = env_with(&[]);
    e.verifier.verify_id_token(&t).await.unwrap();
    e.clock.set(at(30));
    e.verifier.verify_id_token(&t).await.unwrap();
    assert_eq!(e.http.count(), 1, "no max-age: still cached after 30 s");
    e.clock.set(at(30 * 3600));
    e.verifier.verify_id_token(&t).await.unwrap();
    assert_eq!(e.http.count(), 2, "no max-age: not cached for 30 hours");
}

#[tokio::test]
async fn key_download_failures_are_errors_and_recoverable() {
    let e = env();
    let t = sign(&claims());
    for (status, body) in [(500, "oops".to_string()), (200, "not json".to_string()), (200, r#"{"keys":[{"n":"x"}]}"#.to_string()), (200, "{}".to_string())] {
        e.http.set_body(status, &[], &body);
        assert!(e.verifier.verify_id_token(&t).await.is_err(), "{status} {body}");
    }
    e.http.set_body(200, &[("cache-control", "max-age=19000")], &keys_body());
    e.clock.set(at(120));
    assert!(e.verifier.verify_id_token(&t).await.is_ok(), "recovers once keys are served again");
    // Transport failure.
    let e2 = env();
    *e2.http.response.lock().unwrap() = Err("connection refused".into());
    assert!(e2.verifier.verify_id_token(&t).await.is_err());
}

#[tokio::test]
async fn key_rotation_is_picked_up_after_the_refetch_interval() {
    let e = env();
    e.verifier.verify_id_token(&sign(&claims())).await.expect("primed");
    // Google publishes a new key; the cache (max-age 19000) is still fresh.
    e.http.set_body(200, &[("cache-control", "max-age=19000")], &jwk_set(&[(KID, KEY_N), ("kid-2", OTHER_KEY_N)]));
    e.clock.set(at(120));
    let t2 = sign_with(KEY_PEM, Some(KID), &claims());
    e.verifier.verify_id_token(&t2).await.expect("known kid");
    // A token with the new kid is signed by the other key.
    let t3 = sign_with(OTHER_KEY_PEM, Some("kid-2"), &claims_with(|c| { c["iat"] = json!(at(100).timestamp()); c["auth_time"] = json!(at(100).timestamp()); c["exp"] = json!(at(5000).timestamp()); }));
    e.verifier.verify_id_token(&t3).await.expect("new key found after refetch");
}

fn random_kid(i: usize) -> String {
    format!("unknown-{i}-{:x}", i.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

#[tokio::test]
async fn abuse_unknown_kids_do_not_cause_a_download_each() {
    let e = env();
    e.verifier.verify_id_token(&sign(&claims())).await.expect("primed");
    assert_eq!(e.http.count(), 1);
    for i in 0..50 {
        let token = sign_with(KEY_PEM, Some(&random_kid(i)), &claims());
        rejects(&e, &token, "unknown kid").await;
    }
    let downloads = e.http.count();
    assert!(downloads <= 2, "{} downloads for 50 unknown kids (at most 1 refetch per 60 s allowed)", downloads);
}

#[tokio::test]
async fn abuse_unknown_kids_without_priming() {
    let e = env();
    for i in 0..50 {
        let token = sign_with(KEY_PEM, Some(&random_kid(i)), &claims());
        rejects(&e, &token, "unknown kid").await;
    }
    assert!(e.http.count() <= 1, "{} downloads for 50 unknown kids on a cold cache", e.http.count());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abuse_concurrent_unknown_kids() {
    let e = env();
    e.verifier.verify_id_token(&sign(&claims())).await.expect("primed");
    e.http.set_delay(Duration::from_millis(50));
    let mut handles = vec![];
    for i in 0..40 {
        let v = e.verifier.clone();
        let token = sign_with(KEY_PEM, Some(&random_kid(i)), &claims());
        handles.push(tokio::spawn(async move { v.verify_id_token(&token).await }));
    }
    for h in handles {
        assert!(matches!(h.await.unwrap(), Err(AppError::Unauthorized(_))));
    }
    assert!(e.http.count() <= 2, "{} downloads for 40 concurrent unknown kids", e.http.count());
}

#[tokio::test]
async fn abuse_refetch_is_allowed_again_after_the_interval() {
    let e = env();
    e.verifier.verify_id_token(&sign(&claims())).await.unwrap();
    rejects(&e, &sign_with(KEY_PEM, Some("x1"), &claims()), "unknown").await;
    let before = e.http.count();
    e.clock.set(at(300));
    let later = sign_with(KEY_PEM, Some("x2"), &claims_with(|c| { c["exp"] = json!(at(5000).timestamp()); }));
    rejects(&e, &later, "unknown later").await;
    assert!(e.http.count() <= before + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_key_download_does_not_block_cached_keys() {
    let e = env();
    e.verifier.verify_id_token(&sign(&claims())).await.expect("primed");
    // Make the next download slow, then trigger it with an unknown kid.
    e.http.set_delay(Duration::from_secs(3));
    e.clock.set(at(120));
    let slow = {
        let v = e.verifier.clone();
        let token = sign_with(KEY_PEM, Some("unknown-slow"), &claims_with(|c| c["exp"] = json!(at(5000).timestamp())));
        tokio::spawn(async move { v.verify_id_token(&token).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let good = sign(&claims_with(|c| c["exp"] = json!(at(5000).timestamp())));
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(1), e.verifier.verify_id_token(&good)).await;
    assert!(result.is_ok(), "verification of a cached key waited {:?} behind a slow key download", started.elapsed());
    assert!(result.unwrap().is_ok());
    slow.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_callers_share_a_failed_download() {
    let e = env();
    e.http.set_body(503, &[], "down");
    e.http.set_delay(Duration::from_millis(300));
    // Signed once up front: all callers must be waiting before the download ends.
    let token = sign(&claims());
    let mut handles = vec![];
    for _ in 0..20 {
        let v = e.verifier.clone();
        let token = token.clone();
        handles.push(tokio::spawn(async move { v.verify_id_token(&token).await }));
    }
    for h in handles {
        assert!(matches!(h.await.unwrap(), Err(AppError::Upstream(_))));
    }
    assert_eq!(e.http.count(), 1, "waiters use the outcome of the download they waited for");
    // A later call tries again and recovers.
    e.http.set_body(200, &[], &keys_body());
    e.http.set_delay(Duration::ZERO);
    e.verifier.verify_id_token(&token).await.expect("recovered");
    assert_eq!(e.http.count(), 2);
}

#[tokio::test]
async fn expired_cache_is_refreshed_even_for_known_kid() {
    let e = env_with(&[("cache-control", "max-age=300")]);
    let t = sign(&claims());
    e.verifier.verify_id_token(&t).await.expect("primed");
    // The new set no longer holds kid-1: after expiry the old key must not be used.
    e.http.set_body(200, &[("cache-control", "max-age=300")], &jwk_set(&[("kid-2", OTHER_KEY_N)]));
    e.clock.set(at(300));
    rejects(&e, &t, "key removed from the set").await;
    assert_eq!(e.http.count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cold_start_downloads_keys_once() {
    let e = env();
    e.http.set_delay(Duration::from_millis(100));
    let mut handles = vec![];
    for _ in 0..20 {
        let v = e.verifier.clone();
        let token = sign(&claims());
        handles.push(tokio::spawn(async move { v.verify_id_token(&token).await }));
    }
    for h in handles {
        h.await.unwrap().expect("valid");
    }
    assert_eq!(e.http.count(), 1, "one download on a cold cache");
}

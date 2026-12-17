//! Firebase ID token verification (port of firebase-admin `verifyIdToken`).
//! Public keys come from Google's securetoken JWK set and are cached until the
//! `max-age` of the response; all time checks use the injected `Clock`.
//!
//! Key downloads:
//! - a fresh cache that holds the token's `kid` answers at once and never waits for a download;
//! - an empty or expired cache is downloaded again;
//! - an unknown `kid` refetches the key set (key rotation), but only when the last download
//!   attempt is at least `UNKNOWN_KID_REFETCH_SECS` old, so forged `kid`s cannot make the
//!   server hammer Google;
//! - concurrent callers that need a download share one: they wait for it and use its outcome
//!   (keys or error) instead of downloading again.
use crate::error::{AppError, AppResult};
use crate::ports::{Clock, HttpFetch, HttpRequest, TokenVerifier, VerifiedToken};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// JWK set with the keys that sign Firebase ID tokens.
pub const GOOGLE_JWK_URL: &str =
    "https://www.googleapis.com/service_accounts/v1/jwk/securetoken@system.gserviceaccount.com";
/// Cache lifetime when the response carries no usable `max-age`.
const DEFAULT_MAX_AGE_SECS: u64 = 3600;
/// Bounds of the cache lifetime: `max-age=0` must not mean "download for every token",
/// and an absurdly large value must not keep keys (or overflow the expiry) forever.
const MIN_MAX_AGE_SECS: u64 = 60;
const MAX_MAX_AGE_SECS: u64 = 24 * 3600;
/// An unknown `kid` refetches the keys only when the last download attempt is this old.
const UNKNOWN_KID_REFETCH_SECS: i64 = 60;
/// Longest accepted subject (uid), in UTF-16 code units like JavaScript's `length`.
const MAX_SUBJECT_UNITS: usize = 128;
/// Timeout of the key download, in milliseconds.
const KEYS_TIMEOUT_MS: u64 = 10_000;

#[derive(Deserialize)]
struct JwkSet {
    #[serde(default)]
    keys: Vec<JwkEntry>,
}

#[derive(Deserialize)]
struct JwkEntry {
    kid: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Debug, Clone)]
struct RsaKey {
    n: String,
    e: String,
}

struct DownloadedKeys {
    keys: HashMap<String, RsaKey>,
    expires_at: DateTime<Utc>,
}

#[derive(Default)]
struct KeyCache {
    keys: HashMap<String, RsaKey>,
    /// `None` until the first successful download.
    expires_at: Option<DateTime<Utc>>,
    /// Clock time of the last download attempt, successful or not.
    last_attempt: Option<DateTime<Utc>>,
    /// Number of finished download attempts: tells a waiting caller that a download ended.
    attempts: u64,
    /// Error of the last attempt if it failed (handed to the callers that waited for it).
    last_error: Option<String>,
}

enum Lookup {
    Found(RsaKey),
    Unknown,
    Download,
}

impl KeyCache {
    fn lookup(&self, kid: &str, now: DateTime<Utc>) -> Lookup {
        if !self.expires_at.is_some_and(|expires_at| now < expires_at) {
            return Lookup::Download;
        }
        if let Some(key) = self.keys.get(kid) {
            return Lookup::Found(key.clone());
        }
        let refetched_recently = self.last_attempt.is_some_and(|at| {
            at.checked_add_signed(TimeDelta::seconds(UNKNOWN_KID_REFETCH_SECS))
                .is_none_or(|allowed_from| now < allowed_from)
        });
        if refetched_recently { Lookup::Unknown } else { Lookup::Download }
    }
}

pub struct FirebaseIdTokens {
    project_id: String,
    http: Arc<dyn HttpFetch>,
    clock: Arc<dyn Clock>,
    keys_url: String,
    /// Never held across an await.
    cache: Mutex<KeyCache>,
    /// Held for the duration of a key download (one download at a time).
    download: tokio::sync::Mutex<()>,
}

impl FirebaseIdTokens {
    pub fn new(project_id: String, http: Arc<dyn HttpFetch>, clock: Arc<dyn Clock>) -> Self {
        Self {
            project_id,
            http,
            clock,
            keys_url: GOOGLE_JWK_URL.to_string(),
            cache: Mutex::new(KeyCache::default()),
            download: tokio::sync::Mutex::new(()),
        }
    }

    /// Reads the public keys from another URL (tests point it at 127.0.0.1 or a fake).
    pub fn with_keys_url(mut self, url: impl Into<String>) -> Self {
        self.keys_url = url.into();
        self
    }

    fn cache(&self) -> MutexGuard<'_, KeyCache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Public key for `kid` (see the module docs for when the key set is downloaded).
    async fn key_for(&self, kid: &str) -> AppResult<RsaKey> {
        let now = self.clock.now();
        let attempts_seen = {
            let cache = self.cache();
            match cache.lookup(kid, now) {
                Lookup::Found(key) => return Ok(key),
                Lookup::Unknown => return Err(unauthorized("unknown key id")),
                Lookup::Download => cache.attempts,
            }
        };

        // Callers with a cached key never get here, so they never wait for a download.
        let _downloading = self.download.lock().await;
        {
            let cache = self.cache();
            if cache.attempts != attempts_seen {
                // A download ended while this caller waited: use its outcome, do not repeat it.
                return match cache.lookup(kid, now) {
                    Lookup::Found(key) => Ok(key),
                    Lookup::Unknown => Err(unauthorized("unknown key id")),
                    Lookup::Download => Err(match &cache.last_error {
                        Some(message) => AppError::Upstream(message.clone()),
                        None => unauthorized("unknown key id"),
                    }),
                };
            }
        }

        let downloaded = self.download_keys(now).await;
        let mut cache = self.cache();
        cache.attempts += 1;
        cache.last_attempt = Some(now);
        match downloaded {
            Ok(fresh) => {
                cache.keys = fresh.keys;
                cache.expires_at = Some(fresh.expires_at);
                cache.last_error = None;
                cache.keys.get(kid).cloned().ok_or_else(|| unauthorized("unknown key id"))
            }
            // A failed download keeps the keys that are still valid.
            Err(error) => {
                cache.last_error = Some(match &error {
                    AppError::Upstream(message) => message.clone(),
                    other => other.to_string(),
                });
                Err(error)
            }
        }
    }

    async fn download_keys(&self, now: DateTime<Utc>) -> AppResult<DownloadedKeys> {
        let request = HttpRequest {
            timeout_ms: Some(KEYS_TIMEOUT_MS),
            ..HttpRequest::get(self.keys_url.clone())
        };
        let response = self.http.send(request).await?;
        if !(200..300).contains(&response.status) {
            return Err(AppError::Upstream(format!(
                "public keys answered with HTTP {}",
                response.status
            )));
        }
        let set: JwkSet = serde_json::from_str(&response.body)
            .map_err(|_| AppError::Upstream("public keys are not a JWK set".into()))?;
        let keys: HashMap<String, RsaKey> = set
            .keys
            .into_iter()
            .filter_map(|entry| Some((entry.kid?, RsaKey { n: entry.n?, e: entry.e? })))
            .collect();
        if keys.is_empty() {
            return Err(AppError::Upstream("public keys contain no usable key".into()));
        }
        let lifetime = max_age(&response.headers).clamp(MIN_MAX_AGE_SECS, MAX_MAX_AGE_SECS);
        let expires_at = i64::try_from(lifetime)
            .ok()
            .and_then(TimeDelta::try_seconds)
            .and_then(|lifetime| now.checked_add_signed(lifetime))
            .unwrap_or(now);
        Ok(DownloadedKeys { keys, expires_at })
    }
}

/// `max-age` (seconds) from the `Cache-Control` header; the header name is matched
/// case-insensitively.
fn max_age(headers: &HashMap<String, String>) -> u64 {
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
        .flat_map(|(_, value)| value.split(','))
        .find_map(|directive| {
            let (name, value) = directive.trim().split_once('=')?;
            if name.trim().eq_ignore_ascii_case("max-age") {
                value.trim().trim_matches('"').parse::<u64>().ok()
            } else {
                None
            }
        })
        .unwrap_or(DEFAULT_MAX_AGE_SECS)
}

fn unauthorized(reason: &str) -> AppError {
    AppError::Unauthorized(reason.to_string())
}

#[async_trait]
impl TokenVerifier for FirebaseIdTokens {
    async fn verify_id_token(&self, token: &str) -> AppResult<VerifiedToken> {
        let header = decode_header(token).map_err(|_| unauthorized("malformed token"))?;
        if header.alg != Algorithm::RS256 {
            return Err(unauthorized("unsupported algorithm"));
        }
        // An empty kid can never match: reject it before it can cause a download.
        let kid = header.kid.filter(|kid| !kid.is_empty()).ok_or_else(|| unauthorized("missing key id"))?;
        let key = self.key_for(&kid).await?;
        let decoding_key = DecodingKey::from_rsa_components(&key.n, &key.e)
            .map_err(|_| AppError::Upstream("public key is invalid".into()))?;

        // Signature only: the claims are checked below against the injected clock.
        let mut validation = Validation::new(Algorithm::RS256);
        validation.validate_exp = false;
        validation.validate_nbf = false;
        validation.validate_aud = false;
        validation.required_spec_claims.clear();
        let claims = decode::<Value>(token, &decoding_key, &validation)
            .map_err(|err| match err.kind() {
                ErrorKind::InvalidSignature => unauthorized("invalid signature"),
                _ => unauthorized("malformed token"),
            })?
            .claims;
        self.check_claims(claims, self.clock.now().timestamp())
    }
}

impl FirebaseIdTokens {
    /// Claim checks of firebase-admin (and of the `jsonwebtoken` package it uses for
    /// `exp` / `nbf`), plus Google's documented `iat` / `auth_time` checks, with zero
    /// leeway; `now` is seconds since the epoch.
    fn check_claims(&self, claims: Value, now: i64) -> AppResult<VerifiedToken> {
        if claims.get("aud").and_then(Value::as_str) != Some(self.project_id.as_str()) {
            return Err(unauthorized("wrong audience"));
        }
        let issuer = format!("https://securetoken.google.com/{}", self.project_id);
        if claims.get("iss").and_then(Value::as_str) != Some(issuer.as_str()) {
            return Err(unauthorized("wrong issuer"));
        }
        let uid = match claims.get("sub").and_then(Value::as_str) {
            Some(sub) if !sub.is_empty() && sub.encode_utf16().count() <= MAX_SUBJECT_UNITS => sub.to_string(),
            _ => return Err(unauthorized("invalid subject")),
        };
        let exp = claims
            .get("exp")
            .and_then(Value::as_i64)
            .ok_or_else(|| unauthorized("missing expiry"))?;
        if exp <= now {
            return Err(unauthorized("token expired"));
        }
        if let Some(nbf) = claims.get("nbf") {
            match nbf.as_i64() {
                Some(nbf) if nbf <= now => {}
                Some(_) => return Err(unauthorized("token not yet valid")),
                None => return Err(unauthorized("invalid not-before")),
            }
        }
        let iat = claims
            .get("iat")
            .and_then(Value::as_i64)
            .ok_or_else(|| unauthorized("missing issue time"))?;
        if iat > now {
            return Err(unauthorized("issued in the future"));
        }
        let auth_time = claims
            .get("auth_time")
            .and_then(Value::as_i64)
            .ok_or_else(|| unauthorized("missing auth time"))?;
        if auth_time > now {
            return Err(unauthorized("auth time in the future"));
        }
        let sign_in_provider = claims
            .get("firebase")
            .and_then(|firebase| firebase.get("sign_in_provider"))
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok(VerifiedToken { uid, auth_time: Some(auth_time), sign_in_provider, claims })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{FakeHttp, FixedClock, HttpResponse};
    use chrono::{TimeDelta, TimeZone};
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::json;

    const PROJECT: &str = "test-project";
    const KEY_ID: &str = "test-key-1";
    /// Modulus of `PRIVATE_KEY_PEM`, base64url without padding; exponent is `AQAB`.
    const KEY_MODULUS: &str = "yK12akq2hagoR38xvplKlDF3TXorWrrz21lWRhGaJi4uh2utxiX4l_KL-1BtH2XEcxNkNqYv-08rFzTOfN2L3_AUH0NYxjoNoAMIGqMJaMaA8pRrmvIDU3OLjXLOPErv4W1cd27IqToVTjolBi0H8yCukV_BVwKnsYwslF33-_p9tgwyhjssKHpXSw_UEMLeWUEVspE1rsPmjZ32vQSbh25HSSRhWJUOQTmH5tO341ppwDFxIxfIruUV4vOLJDK-3_PHFleq_E47w8lzSxBvvnSFIMGD71Gxxlhnr3zya1ErBl2oD1lWMyGYyOc4hffUqfO9t5y0Q2hz-cBGoW4_5Q";
    // TEST-ONLY KEY, NOT A SECRET: generated with openssl for these tests only. It belongs to
    // no account (Google, Firebase or any other) and grants access to nothing.
    /// RSA 2048 key; its public part is served as the JWK set.
    const PRIVATE_KEY_PEM: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQDIrXZqSraFqChH
fzG+mUqUMXdNeitauvPbWVZGEZomLi6Ha63GJfiX8ov7UG0fZcRzE2Q2pi/7TysX
NM583Yvf8BQfQ1jGOg2gAwgaowloxoDylGua8gNTc4uNcs48Su/hbVx3bsipOhVO
OiUGLQfzIK6RX8FXAqexjCyUXff7+n22DDKGOywoeldLD9QQwt5ZQRWykTWuw+aN
nfa9BJuHbkdJJGFYlQ5BOYfm07fjWmnAMXEjF8iu5RXi84skMr7f88cWV6r8TjvD
yXNLEG++dIUgwYPvUbHGWGevfPJrUSsGXagPWVYzIZjI5ziF99Sp8723nLRDaHP5
wEahbj/lAgMBAAECggEAXD9Qxb+ec4Y/Lc6MYV855zFt9BGKyGRUIKrKe98viwmD
ngCjmwhtY/u82UO5RcuUKInrcSunttBHsJ03pjJ5T/GebliZAFZDWSDLouL7Oky1
jc0oQcuqN7xPlDAIGbMg3fFVphko6JGopZMY3ePpWZvWY0EvMP4pc/ZJr9IaYpuL
U6Z84yOvBEF1vUthouAacCl7I/tsN6YuiUd1aOwtrsesCh1UZhT1x7iPElT0MJZT
Cm4u4jyuvhsE2L/43at0S+qKoILatpDuI6R6upuYq8E88h6jsipcCBUJaKhiakRA
59mn63Z+XthDgn4EiUJc0FBfWYDmXPI/lLHLXwDr6QKBgQD+bA7j9qWjH6PjX9Pa
d+gOFmUKz3bdkRSmjA8IuAhqNPn4E6iSfYeT+T1peuqbD2+bp4UlcTLHjPMtJJ+C
K/G2gg7SlnqTIse5cHsQN5MxIUWK9zrw8to0sQsUFKCLfwNxYDgTGd3AxHB9xRIy
4hdeCIUrFQhGUYJC6fdNn6bMRwKBgQDJ7BM56i5fYSzXAxGzJkH7Ee5IzjX+bDdl
zuU52WVNqX4gL01908AIBB6p3DtzSWa4ijmiYmCV+Hp9/3+L1iRLP6K4RraA4rBc
y4Iz1kT6tNMg827mu2zhwnDikmYoHrS5QdpUJXlTI6+sxvEoURFxdVGvBKyqd2ix
qC/lRMWkcwKBgFaRN+PS+XruehoUcgYkxF1+uzSZcK1k/uzIPRlPXPWePuts7O+j
LK1pob6xJwBJmUUSE9iwkoGZcOiMTIXDJARgbmCy+NP1gpWTMxxKfJe75WiqRHDV
gO9qygU0G4g7WFWMUqgVJgHAFTKGCnIrwZ2qMn19M4qRk0vnRdEwoFVjAoGAOksV
IdshmBeNwmT4byfUVI9Qo2Qk4laLh7C7LIA+ZrVP3CrLzE+dWLMXxyH1Z8sBBLWi
/eY4zBL4CfgA8nXX9IFikKCZf4vyLlfyNtTdBSO+7/xXP/VL8cEYpdBt/ZcfxXvl
c/V9mSrsRI0KggElcAPWmRhYYL4oU2GisiWwiVECgYBlQ16QH72EBqyVVRtPkgBK
asBJNUtliB26vxvWNfNXSYtlf1/NfwqaQ3OPPAefyFjKJl2najHVINAT6oj/iK/O
Xnhgx4Nx21ZMLZP29jq1NmazPI/OtFlEGVoZH18OJqFRNJJlRHPUGZK1K3zZmlEk
VWM0U1CZmPgn1USG1fNJkA==
-----END PRIVATE KEY-----
"#;
    // TEST-ONLY KEY, NOT A SECRET: generated with openssl for these tests only. It belongs to
    // no account (Google, Firebase or any other) and grants access to nothing.
    /// Second key: tokens signed with it must fail verification.
    const OTHER_PRIVATE_KEY_PEM: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDiBn/bEnnSqTI7
7mchGIVZotx7v4x9a6R1Q48VyliRL4bb60ADSqzu9WmkjjnswxwEQngWZ5gVL9s0
uxp58MhoXvUyzQvmQ6OkkFjyu3hYOPEUK1dn/dFMvBmGwzbbbcg42TvgtF3VpVq3
sfeK4JqsNcWcT6zoUO7d0R0HS7TYX0NGdJ0PEyRpL7F6tktpKqZ1mAS2Pxy3MEsV
ICF8ZwDeyr0/bxMyGht/Zm7zCJKiAXF3sGBNgeVqNpMHgqtE88+Y6xJ6yeAxlSbM
5RpENejD/5mKzj0YRHLoEBxxcFXdYsofaEWiRhntVKAxnZ8qBc3OJMqyciF1d0Ys
443JmGxLAgMBAAECggEAXofMWoHYLIhyB4m2XSulve702taqedwWvKqEQd9Oem5P
r1OtApNtT0WZqOaJCGIzqf5ovioWe6n3uo6UTLKtBqXMVDJYyzW3z8BFS0On2fH6
te5IkKghrL+wx2GG5G/+QPRt7BVTd2LAVbqbZtx4JBUbMDxMex86P9BRHTeHC8TG
ZQd3YgIRXlgMrrMVzpaS9UrJTRYYKwJ1YXORWmd+Ppyg9R2r/kTEA/2L/hEr8k8o
w9Q2qdpZhT15Vd/OhwO6bU85b26IDVcUiaQhhJZ//DCPgdww41wpcXmGbUI4AlBi
2adx9ZsSQRGHGVNp0vlMnFzEpj9ZtrIX5xwZPlDlnQKBgQD9CAIvszJR7qt2F+1H
sOQHfPsQmQS8RuDwzOCdZuuCz/8YK5DGAtigN+c5fowR+ktjH3veJWLCjvxcB6G9
gtIwYUmQhCmBjZJFgSuUULV/ZXbmVNkh024XM89CY02xpo7sTDhC7GhZ2zh+HKI1
38N6ujyzXDIUDRer8HdZjJtLfQKBgQDkrWCd8LRDVSFFhs+kHaDL7MvCXeSvo7Sz
PYDMap3JcEWTXMKE6BRHYB7rhklZI3QbWH/gUMmAHk0qJjs2jfris65aMWSYTlOR
Zp3+HFXNeMYX822RvU1NgZzytH2D9qP/lCZ5O3tDWs74eEAUunPd6axMJ0tSPLT2
gce8WSzRZwKBgCwJjsfaejGERlchRuypPqaG+/Mhjo9uDowaPCVo2ihEJvN/8Yxk
xmrsD9QT0DD4zNINkrNQ8mVGGWmy8lVXRVmiNPlv5wFjMEfkeT8w5MWtVQo1Tizy
7UAghjvZqJX4lPtPMKOFHYw1+RkJxrl1nkHn09SrgRO4S5xjF4KAVC7JAoGAVU88
6Q8AINJkbCyjz+ThtNHtHeCrTL70zZ1XLGtl291Ph28mfjCaSBpazqC1QlTQntcA
Na3Nzkb/oIbMtkh3XRWNKMaecZde47J1pHPrqpCwzgSZTrJhYVXGOGEPJijf+5vI
UpfXH0SES/uIZHM+gH4JMgvCtLZDCGdYHTLjXmcCgYEA1VSiLtGcKDzusqoSmHa6
/GKMCpGQ+eUHlWNOWOeTCW3eelWMXgtJ4ZkQvSAOdWKnqrk1CNZmFe8HKjo35PVn
I62lYUHDiz/XvI1/ihUtWPppy3qFkkju6527kMyupzKJjPRSTYOz4C+Nng01rm8a
hbQXqkU61zlN2qDAaxM9IaQ=
-----END PRIVATE KEY-----
"#;

    struct Setup {
        http: Arc<FakeHttp>,
        clock: Arc<FixedClock>,
        verifier: FirebaseIdTokens,
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()
    }

    fn setup(cache_control: Option<&str>) -> Setup {
        let http = Arc::new(FakeHttp::new());
        let mut headers = HashMap::new();
        if let Some(value) = cache_control {
            headers.insert("Cache-Control".to_string(), value.to_string());
        }
        let body = json!({"keys": [{
            "kid": KEY_ID, "kty": "RSA", "alg": "RS256", "use": "sig",
            "n": KEY_MODULUS, "e": "AQAB"
        }]})
        .to_string();
        http.routes
            .lock()
            .unwrap()
            .insert(GOOGLE_JWK_URL.to_string(), Ok(HttpResponse { status: 200, headers, body }));
        let clock = Arc::new(FixedClock::new(now()));
        let verifier = FirebaseIdTokens::new(PROJECT.to_string(), http.clone(), clock.clone());
        Setup { http, clock, verifier }
    }

    fn claims(at: DateTime<Utc>) -> Value {
        let t = at.timestamp();
        json!({
            "aud": PROJECT,
            "iss": format!("https://securetoken.google.com/{PROJECT}"),
            "sub": "user-1",
            "iat": t - 10,
            "exp": t + 3600,
            "auth_time": t - 10,
            "firebase": {"sign_in_provider": "anonymous"}
        })
    }

    fn sign(pem: &str, kid: &str, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.to_string());
        let key = EncodingKey::from_rsa_pem(pem.as_bytes()).expect("test key");
        encode(&header, claims, &key).expect("sign test token")
    }

    fn token(claims: &Value) -> String {
        sign(PRIVATE_KEY_PEM, KEY_ID, claims)
    }

    fn with_claim(name: &str, value: Value) -> Value {
        let mut c = claims(now());
        c[name] = value;
        c
    }

    fn assert_unauthorized<T: std::fmt::Debug>(result: AppResult<T>) {
        assert!(matches!(result, Err(AppError::Unauthorized(_))), "expected Unauthorized, got {result:?}");
    }

    fn key_requests(setup: &Setup) -> usize {
        setup.http.requests.lock().unwrap().len()
    }

    #[tokio::test]
    async fn accepts_valid_token() {
        let s = setup(None);
        let verified = s.verifier.verify_id_token(&token(&claims(now()))).await.expect("valid token");
        assert_eq!(verified.uid, "user-1");
        assert_eq!(verified.auth_time, Some(now().timestamp() - 10));
        assert_eq!(verified.sign_in_provider.as_deref(), Some("anonymous"));
        assert_eq!(verified.claims, claims(now()));
    }

    #[tokio::test]
    async fn rejects_expired_token() {
        let s = setup(None);
        let t = token(&claims(now())); // exp = now + 3600
        s.clock.set(now() + TimeDelta::seconds(3599));
        assert!(s.verifier.verify_id_token(&t).await.is_ok());
        s.clock.set(now() + TimeDelta::seconds(3600));
        assert_unauthorized(s.verifier.verify_id_token(&t).await);
    }

    #[tokio::test]
    async fn rejects_wrong_audience() {
        let s = setup(None);
        let t = token(&with_claim("aud", json!("other-project")));
        assert_unauthorized(s.verifier.verify_id_token(&t).await);
    }

    #[tokio::test]
    async fn rejects_wrong_issuer() {
        let s = setup(None);
        let t = token(&with_claim("iss", json!("https://securetoken.google.com/other-project")));
        assert_unauthorized(s.verifier.verify_id_token(&t).await);
    }

    #[tokio::test]
    async fn rejects_unknown_kid_after_one_refetch() {
        let s = setup(None);
        s.verifier.verify_id_token(&token(&claims(now()))).await.expect("valid token");
        assert_eq!(key_requests(&s), 1);
        // The key set was downloaded just now: an unknown kid does not download it again.
        let t = sign(PRIVATE_KEY_PEM, "unknown-kid", &claims(now()));
        assert_unauthorized(s.verifier.verify_id_token(&t).await);
        assert_eq!(key_requests(&s), 1);
        // Once the key set is a minute old, an unknown kid refetches it once.
        s.clock.set(now() + TimeDelta::seconds(UNKNOWN_KID_REFETCH_SECS));
        assert_unauthorized(s.verifier.verify_id_token(&t).await);
        assert_eq!(key_requests(&s), 2);
        assert_unauthorized(s.verifier.verify_id_token(&t).await);
        assert_eq!(key_requests(&s), 2);
    }

    #[tokio::test]
    async fn failed_unknown_kid_refetch_keeps_cached_keys_and_counts_as_attempt() {
        let s = setup(None);
        let good = token(&claims(now()));
        s.verifier.verify_id_token(&good).await.expect("primed");
        s.http.fail(GOOGLE_JWK_URL, "connection reset");
        s.clock.set(now() + TimeDelta::seconds(120));
        let unknown = sign(PRIVATE_KEY_PEM, "unknown-kid", &claims(now()));
        assert!(s.verifier.verify_id_token(&unknown).await.is_err());
        assert_eq!(key_requests(&s), 2);
        // The failed attempt neither wiped the keys nor allows another refetch right away.
        s.verifier.verify_id_token(&good).await.expect("cached key still works");
        assert_unauthorized(s.verifier.verify_id_token(&unknown).await);
        assert_eq!(key_requests(&s), 2);
    }

    #[tokio::test]
    async fn empty_kid_is_rejected_without_download() {
        let s = setup(None);
        assert_unauthorized(s.verifier.verify_id_token(&sign(PRIVATE_KEY_PEM, "", &claims(now()))).await);
        assert_eq!(key_requests(&s), 0);
    }

    #[tokio::test]
    async fn max_age_is_clamped() {
        // max-age=0 would mean one download per token.
        let s = setup(Some("max-age=0"));
        let t = token(&claims(now()));
        s.verifier.verify_id_token(&t).await.expect("first");
        s.verifier.verify_id_token(&t).await.expect("second");
        assert_eq!(key_requests(&s), 1);
        s.clock.set(now() + TimeDelta::seconds(MIN_MAX_AGE_SECS as i64));
        s.verifier.verify_id_token(&t).await.expect("refreshed");
        assert_eq!(key_requests(&s), 2);

        // A max-age that does not fit the clock used to expire the cache at once.
        let s = setup(Some("max-age=18446744073709551615"));
        let t = token(&with_claim("exp", json!(now().timestamp() + 10 * 24 * 3600)));
        s.verifier.verify_id_token(&t).await.expect("first");
        s.clock.set(now() + TimeDelta::seconds(MAX_MAX_AGE_SECS as i64 - 1));
        s.verifier.verify_id_token(&t).await.expect("cached");
        assert_eq!(key_requests(&s), 1);
        s.clock.set(now() + TimeDelta::seconds(MAX_MAX_AGE_SECS as i64));
        s.verifier.verify_id_token(&t).await.expect("refreshed after the cap");
        assert_eq!(key_requests(&s), 2);
    }

    #[tokio::test]
    async fn key_set_without_usable_key_is_an_error_and_keeps_old_keys() {
        let s = setup(None);
        // (exp beyond the default one-hour cache so that only the key download can fail)
        let good = token(&with_claim("exp", json!(now().timestamp() + 7200)));
        s.verifier.verify_id_token(&good).await.expect("primed");
        s.http.respond(GOOGLE_JWK_URL, 200, r#"{"keys":[{"n":"x"}]}"#);
        s.clock.set(now() + TimeDelta::seconds(120));
        let unknown = sign(PRIVATE_KEY_PEM, "unknown-kid", &claims(now()));
        let result = s.verifier.verify_id_token(&unknown).await;
        assert!(matches!(result, Err(AppError::Upstream(_))), "got {result:?}");
        assert_eq!(key_requests(&s), 2);
        s.verifier.verify_id_token(&good).await.expect("old keys kept");
        // Once the old keys expire, the useless set is not cached either.
        s.clock.set(now() + TimeDelta::seconds(3600));
        let result = s.verifier.verify_id_token(&good).await;
        assert!(matches!(result, Err(AppError::Upstream(_))), "got {result:?}");
    }

    #[tokio::test]
    async fn not_before_claim_is_checked() {
        let s = setup(None);
        let t = now().timestamp();
        s.verifier.verify_id_token(&token(&with_claim("nbf", json!(t)))).await.expect("nbf == now");
        assert_unauthorized(s.verifier.verify_id_token(&token(&with_claim("nbf", json!(t + 1)))).await);
        assert_unauthorized(s.verifier.verify_id_token(&token(&with_claim("nbf", json!("0")))).await);
    }

    #[tokio::test]
    async fn subject_length_counts_utf16_units_like_javascript() {
        let s = setup(None);
        // U+1F4DA is two UTF-16 units: 64 of them is the limit of 128.
        let at_limit = "\u{1F4DA}".repeat(64);
        s.verifier.verify_id_token(&token(&with_claim("sub", json!(at_limit)))).await.expect("128 units");
        let over = "\u{1F4DA}".repeat(65);
        assert_unauthorized(s.verifier.verify_id_token(&token(&with_claim("sub", json!(over)))).await);
    }

    #[tokio::test]
    async fn rejects_token_signed_by_other_key() {
        let s = setup(None);
        let t = sign(OTHER_PRIVATE_KEY_PEM, KEY_ID, &claims(now()));
        assert_unauthorized(s.verifier.verify_id_token(&t).await);
    }

    #[tokio::test]
    async fn rejects_tampered_payload() {
        let s = setup(None);
        let original = token(&claims(now()));
        let forged = token(&with_claim("sub", json!("attacker")));
        let a: Vec<&str> = original.split('.').collect();
        let b: Vec<&str> = forged.split('.').collect();
        // Header and signature of the genuine token, payload of the forged one.
        let tampered = format!("{}.{}.{}", a[0], b[1], a[2]);
        assert_unauthorized(s.verifier.verify_id_token(&tampered).await);
    }

    #[tokio::test]
    async fn rejects_hs256_and_malformed_tokens() {
        let s = setup(None);
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some(KEY_ID.to_string());
        let key = EncodingKey::from_secret(b"secret");
        let key = key.expect("hmac test key");
        let hs = encode(&header, &claims(now()), &key).expect("sign");
        assert_unauthorized(s.verifier.verify_id_token(&hs).await);
        assert_unauthorized(s.verifier.verify_id_token("not-a-jwt").await);
    }

    #[tokio::test]
    async fn rejects_empty_or_too_long_subject() {
        let s = setup(None);
        assert_unauthorized(s.verifier.verify_id_token(&token(&with_claim("sub", json!("")))).await);
        let long = "a".repeat(MAX_SUBJECT_UNITS + 1);
        assert_unauthorized(s.verifier.verify_id_token(&token(&with_claim("sub", json!(long)))).await);
    }

    #[tokio::test]
    async fn rejects_times_in_the_future() {
        let s = setup(None);
        let future = now().timestamp() + 10;
        assert_unauthorized(s.verifier.verify_id_token(&token(&with_claim("iat", json!(future)))).await);
        assert_unauthorized(s.verifier.verify_id_token(&token(&with_claim("auth_time", json!(future)))).await);
    }

    #[tokio::test]
    async fn caches_keys_until_max_age() {
        let s = setup(Some("public, MAX-AGE=60"));
        let t = token(&claims(now()));
        s.verifier.verify_id_token(&t).await.expect("first verification");
        s.verifier.verify_id_token(&t).await.expect("second verification");
        assert_eq!(key_requests(&s), 1);
        s.clock.set(now() + TimeDelta::seconds(59));
        s.verifier.verify_id_token(&t).await.expect("still cached");
        assert_eq!(key_requests(&s), 1);
        s.clock.set(now() + TimeDelta::seconds(60));
        s.verifier.verify_id_token(&t).await.expect("refreshed");
        assert_eq!(key_requests(&s), 2);
    }

    #[tokio::test]
    async fn default_cache_lifetime_is_one_hour() {
        let s = setup(None);
        let t = token(&with_claim("exp", json!(now().timestamp() + 7200)));
        s.verifier.verify_id_token(&t).await.expect("first verification");
        s.clock.set(now() + TimeDelta::seconds(3599));
        s.verifier.verify_id_token(&t).await.expect("still cached");
        assert_eq!(key_requests(&s), 1);
        s.clock.set(now() + TimeDelta::seconds(3600));
        s.verifier.verify_id_token(&t).await.expect("refreshed");
        assert_eq!(key_requests(&s), 2);
    }

    #[tokio::test]
    async fn key_download_failure_is_upstream() {
        let s = setup(None);
        s.http.fail(GOOGLE_JWK_URL, "connection reset");
        let result = s.verifier.verify_id_token(&token(&claims(now()))).await;
        assert!(matches!(result, Err(AppError::Upstream(_))), "got {result:?}");
    }
}

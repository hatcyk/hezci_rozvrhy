//! Shared helpers of the infrastructure integration tests.
#![allow(dead_code)]

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, TimeZone, Utc};
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::ports::{HttpFetch, HttpRequest, HttpResponse};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

// TEST-ONLY KEYS, NOT SECRETS: generated with `openssl genrsa 2048` for these tests only.
// They belong to no account (Google, Firebase or any other) and grant access to nothing.
pub const KEY_PEM: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQCkv+ntFtsohOvd
vD+/K3l7SbVzWU8yqd/iWfsoRHmrVXj+gLhjA4kw1v2PWbfWjgx0UdD4BjpzswSy
bpbabHYV674oyZIw9edPfs5zFuD2O4+W/O3mF5WwN1yPt8n0yF+M3wXBfJyag/B0
S5lQ14t+Fip6BHt7fkgXdJ45IY9HG013CSAgtuxAxVU6w7T3CbmH4C6XbqKxG6b3
SbOuyXr/NKwsIJzw/h5LlhPiI4REGNa87i4GqHEInaCH5tdYjNkZGb1g99aVrirb
NZU3PNmoITUfk6VjduExl6qPOIVQAjmDurZdaAB+ZILmDhR5ohHIDktg18VQwKz2
ojTQFfOBAgMBAAECggEAMwovvx9vGyD+762D9EZUNvFRcSBwjEobjcUBrep05TMw
LmyTcz1jsclROal6blKIojq8qjJHxpNl95+SRa4HcWgc/Abirx9nn3WyIO6sGCzA
oe7PBxM0cSjdmLrAKwEutPZdEqH35FjO1ECdiXGViiT02ONtnAc172pWIG34tPbN
PeCbSXKHkg1nqhylia7v8FilrmszUlLnEDrbuWQRs1L0oJEekSZiJokzKCshwrRK
TZoDHNMJsuvkFguLy9rXVpZipYeng+RCyaYwertCGmgQF6S7n1h1kthf8mOWW51x
rvWPkow5Y0Rnevu1uTMc3tP0r8MuP0R8VMEzJ/65vwKBgQDe8twuvFCzVUoarRa7
QAW57f4sNhg46269buKvmj+H41jYkkmPfu0WEZQhA/qyA/YCtI/E3XyHHRDfZTnc
/jPxrtKakoPGCMrGSHMUoGHedV2UH/RETlcENDulax7KvbaRpCWSRHVcQKocp6ed
09hjay50GvrO2sQmDaAJIzENfwKBgQC9LFbW5pRrljP2OhOJ6oDfg8j7EpqvoVJj
x0hleQN7wBDPDIZ83wmbr5kPpHcCLZnFoO+aZ/Eeh8BJM+DoofgUYOglSP5BSd6m
VbvwGFFyseBWvlZNZ9yKUTBVbGEVnBnsZXiM6w+nqH6eXCq6MYALriVNRk5dbIOv
L38vxut+/wKBgDpAE902IJOqbhEoNi84XAanMuiUPaHpiWZ/KUUeNQkpElaLaiLO
090XPK+fnYmTVVyBlqql/9pBct4bUZH27NVxit8N9tXwCCLkXQT/nnKEEa4Y5zZN
jZiwmQDwSvxHswK8c4CS2GMBFjEkcLvg1MGtCFcXkX4oVGVo2+5nPnK7AoGADnPn
wo1lQ377Q1GWko/e/rSj00LNnKN3lvXvuwju0jKPVjI/yCSGKGXXDNHk4b64I9gy
1hog2tNGRpF3Gm7ddDkfI1IbUsOhBhZAwIwrFNcwK5BpKYrI16xyQ+R+2lbNyDjM
Z//Bd26xFco23XjQrpPEd83qSMr0mJrJXc4VyeMCgYBPGutDhEET3j79DFEltOvH
e2rzb+cSfV87dWwucC8tX5qzUZthimJQHumc4UCVss4LTbXASRySPWMfhwMWVtq6
uRuuOSljs5R5cAcC3CXTn9mZ9qNvzrtuW2mIkQG6c0QR1uvB8Q2CVtfP1I4CVnKu
nt9Z3YNPc+8wRNnJ4XIlsQ==
-----END PRIVATE KEY-----
"#;
pub const KEY_N: &str = "pL_p7RbbKITr3bw_vyt5e0m1c1lPMqnf4ln7KER5q1V4_oC4YwOJMNb9j1m31o4MdFHQ-AY6c7MEsm6W2mx2Feu-KMmSMPXnT37Ocxbg9juPlvzt5heVsDdcj7fJ9MhfjN8FwXycmoPwdEuZUNeLfhYqegR7e35IF3SeOSGPRxtNdwkgILbsQMVVOsO09wm5h-Aul26isRum90mzrsl6_zSsLCCc8P4eS5YT4iOERBjWvO4uBqhxCJ2gh-bXWIzZGRm9YPfWla4q2zWVNzzZqCE1H5OlY3bhMZeqjziFUAI5g7q2XWgAfmSC5g4UeaIRyA5LYNfFUMCs9qI00BXzgQ";
pub const OTHER_KEY_PEM: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCy86VMz733gmgx
7E7oKjY722R7rTzQgGy/7jtNl2D1MwrtNdYEHzcFHCHujnraVZPQfu/XOXdQo66J
8+qetUBf2eyV3jVZ7YSm6TnFNAHnTbOXqGc5RrB+C631pG9763Q9IHb0BmR2BJNq
jRukTr1o8+ZpvVi1OVXy/1vIT7KbmpLFWIvDU/sJM4RbqKmE5zExno+WEZ2ekrJd
hX7caU0x6lnLrMhxFBSiARvUutPEVMeH18ZRFm4+qaBi5iEz+455yAO9/ntS7QHn
6LX3cHgLYd2hL5GFDaQWR40T0J6oisbfvz78vCQx9mVeh30+UiN2gXiGJF8GyH5+
Cldjouf5AgMBAAECggEARXM2m21iefzz6DAgXY0IWEmooTEWEYtN6V0RSecum2rQ
WkhTA22D4mlNJ/LG7hZZVAj3lw0356VmtyZhT2/jiG+gmHdROFHscgTAxW6OMJEg
2oJicUGkfH6W6GcFV1AFYDXJxKH4ei8DcU5LRITEkMdbjH0OQOL8Ht8I5WA83pND
oIKdGPuxmHiBLbkWb+odZvOmymjApLfP5m5THwT9EDrzlF9/PHT/XdiNsOvPqPEO
1I+eWXwyYNbG5YBVsYgnaHojlokFf8OGinQjDfRPcu4OYH+ijXYjUG0o1xP1bsYG
KmhLIhAztFucNfwdMOpiIygyfuHNrmBp+RoM9yXp2wKBgQDocjlU3Fwkb+rA52nT
F0ZIo+EpWFiL/4kgQ8sBGYVVOC3RDxuxjd2t/WWk4D/MlT51k/8s/Nsq5ojZxt8t
A+Dk4CW13pN+wr08C07HJzhQ4QXowyyuTGul5RYGmn0KHCrtrYPpx4R7FIhKhVP/
anDb6yXi6SagnjoJjlJtuC6FiwKBgQDFFb9skr7niBZJIYnBXfd+uU0JGS0dD3wa
302z0oU8QoG7Gp0uddz9W+IHzoPekZ880I74BSjrvM6uyFyJAZ7DGUIzxvveLIWl
HsmTZsdvbNqh4+d9bVtSxK6lgdapn0wTgkZO8ufGx/l4XK7Scw2kBt93KmW5sjd7
IuYn80zhCwKBgDYSJA3+eJytQBGBg1dsSZgqLv1cJLTkS3Sq8HUgB6kMOXQxLIL/
+jo4AMX6uDyR1wao16oSY7U2DU2DenTROyZikcMdtHe/Ox/VjYy8Ldh6j9JWXHVr
J3ter+H3W/DXHpFNVKs0EzhCTXXwT9rRWtF9gMGo9KhWRi/k4H3PY1sDAoGAFnhU
StywR1WMtOnN+u3rudcGoXLtYdLSI34yLb5i0mwCvoJaSWHGwFwpeRpijo2ryhM9
Oanc8IOmTOcrJbO5liTbF2woazxIQHsyIEwnkNyoUKzbR8GgF9+0ycnz34L5+X9w
5K9tHYzPNJnclMHpXDosYDnFP1bCXJeuBgAHU+ECgYEApMLTu12heFnF49fFezCS
FJZHUh2dC9oey4HuTR6AUjy5S08mX5f7ipt0xM0Q27pLsvLWC3UiCZsKCc7sum58
nyhAoON3C9v7A5upFoxYDSQ5yH3eCiR2NUn6+bzTY38Nb52R5WWuYhQAQvjWKoBH
5FHtT8caKO7aQOPi3ylMa00=
-----END PRIVATE KEY-----
"#;
pub const OTHER_KEY_N: &str = "svOlTM-994JoMexO6Co2O9tke6080IBsv-47TZdg9TMK7TXWBB83BRwh7o562lWT0H7v1zl3UKOuifPqnrVAX9nsld41We2Epuk5xTQB502zl6hnOUawfgut9aRve-t0PSB29AZkdgSTao0bpE69aPPmab1YtTlV8v9byE-ym5qSxViLw1P7CTOEW6iphOcxMZ6PlhGdnpKyXYV-3GlNMepZy6zIcRQUogEb1LrTxFTHh9fGURZuPqmgYuYhM_uOecgDvf57Uu0B5-i193B4C2HdoS-RhQ2kFkeNE9CeqIrG378-_LwkMfZlXod9PlIjdoF4hiRfBsh-fgpXY6Ln-Q";

/// 2027-01-15 08:00:00 UTC plus `secs`.
pub fn at(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + secs, 0).single().expect("valid timestamp")
}

pub fn b64(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

pub fn b64_decode(s: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(s).expect("base64url")
}

/// Decoded JSON of segment `index` (0 header, 1 payload) of a JWT.
pub fn jwt_part(jwt: &str, index: usize) -> Value {
    let part = jwt.split('.').nth(index).expect("jwt segment");
    serde_json::from_slice(&b64_decode(part)).expect("segment is JSON")
}

/// Scripted `HttpFetch`: answers every request with `respond`, records requests,
/// optionally sleeps before answering.
pub struct ScriptedHttp {
    pub requests: Mutex<Vec<HttpRequest>>,
    pub response: Mutex<Result<HttpResponse, String>>,
    pub delay: Mutex<Duration>,
    /// When set, `send` waits until this notify fires.
    pub gate: Option<std::sync::Arc<tokio::sync::Notify>>,
}

impl ScriptedHttp {
    pub fn new(status: u16, headers: &[(&str, &str)], body: &str) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            response: Mutex::new(Ok(HttpResponse {
                status,
                headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>(),
                body: body.to_string(),
            })),
            delay: Mutex::new(Duration::ZERO),
            gate: None,
        }
    }
    pub fn set_body(&self, status: u16, headers: &[(&str, &str)], body: &str) {
        *self.response.lock().unwrap() = Ok(HttpResponse {
            status,
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            body: body.to_string(),
        });
    }
    pub fn set_delay(&self, d: Duration) {
        *self.delay.lock().unwrap() = d;
    }
    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

#[async_trait]
impl HttpFetch for ScriptedHttp {
    async fn send(&self, request: HttpRequest) -> AppResult<HttpResponse> {
        self.requests.lock().unwrap().push(request);
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        let delay = *self.delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        match self.response.lock().unwrap().clone() {
            Ok(r) => Ok(r),
            Err(m) => Err(AppError::Upstream(m)),
        }
    }
}

pub fn jwk_set(entries: &[(&str, &str)]) -> String {
    let keys: Vec<Value> = entries
        .iter()
        .map(|(kid, n)| json!({ "kid": kid, "n": n, "e": "AQAB", "kty": "RSA", "alg": "RS256", "use": "sig" }))
        .collect();
    json!({ "keys": keys }).to_string()
}

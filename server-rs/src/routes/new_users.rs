//! Port of routes/new-users.js: the limit on new users per client address.
//!
//! `/api/auth` gives every visitor an identity, so that everybody can read the timetables:
//! the whole school reaches the app from one public IP, and a limit there let one pupil's
//! script lock every new visitor out of the app. What costs is a `users/{uid}` document,
//! so the write that creates one is counted per client address (IPv6: per /64); writes of
//! an existing user never are. The limiter lives in `AppState::new_users`, per process.

use crate::config::Config;
use crate::rate_limit::{client_ip, rate_limit_key};
use crate::state::AppState;
use axum::Json;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// Limit when NEW_USERS_PER_IP_LIMIT is not a positive integer.
pub const DEFAULT_LIMIT: u32 = 60;
/// The window and the lock of the limiter: 10 minutes.
pub const WINDOW_MS: i64 = 10 * 60 * 1000;

/// `newUsersLimit`: NEW_USERS_PER_IP_LIMIT, new users documents per client address and window.
/// Read the way JavaScript's `Number()` reads it (surrounding whitespace is allowed, `0x`
/// hex, `1e2` ...); anything that is not a positive integer gives [`DEFAULT_LIMIT`].
pub fn new_users_limit(config: &Config) -> u32 {
    match js_number(config.var("NEW_USERS_PER_IP_LIMIT")) {
        Some(value) if value.is_finite() && value.fract() == 0.0 && value >= 1.0 => {
            // larger values are not reachable in practice: clamp instead of wrapping
            value.min(f64::from(u32::MAX)) as u32
        }
        _ => DEFAULT_LIMIT,
    }
}

/// JavaScript `Number(text)` for an optional string; None for NaN (absent or not numeric).
fn js_number(text: Option<&str>) -> Option<f64> {
    crate::js_compat::js_number(text?)
}

/// `admitNewUser(req, res)`: call right before the write that creates `users/{uid}`.
///
/// When this address created too many users lately, answers 429 (`Retry-After`, the Czech
/// text and `retryAfterSec` as in Node) and returns `Err`; otherwise counts one more new user
/// of this address and returns `Ok(())`. `socket_ip` is the connection's address
/// (see `rate_limit::socket_ip`).
pub fn admit_new_user(state: &AppState, headers: &HeaderMap, socket_ip: Option<&str>) -> Result<(), Response> {
    let key = rate_limit_key(&client_ip(headers, socket_ip, &state.config));
    let now_ms = state.clock.now().timestamp_millis();
    // check and count in one step: parallel creations of one address cannot all pass the check
    if let Err(status) = state.new_users.fail_unless_locked(&key, now_ms) {
        let mut res = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": "Příliš mnoho nových uživatelů z této sítě, zkuste to později.",
                "retryAfterSec": status.retry_after_sec,
            })),
        )
            .into_response();
        res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
        if let Ok(retry_after) = HeaderValue::from_str(&status.retry_after_sec.to_string()) {
            res.headers_mut().insert(header::RETRY_AFTER, retry_after);
        }
        return Err(res);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TestState;
    use chrono::{DateTime, Utc};

    fn config(vars: &[(&str, &str)]) -> Config {
        Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(secs, 0).expect("valid test timestamp")
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                header::HeaderName::from_bytes(name.as_bytes()).expect("test header name"),
                HeaderValue::from_str(value).expect("test header value"),
            );
        }
        map
    }

    #[test]
    fn limit_defaults_to_60() {
        assert_eq!(new_users_limit(&config(&[])), 60);
        for bad in ["", "   ", "0", "-5", "2.5", "abc", "NaN", "Infinity", "1e400", "0x", "-0x10"] {
            assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", bad)])), 60, "{bad:?}");
        }
    }

    #[test]
    fn limit_reads_the_number_like_js_number() {
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "200")])), 200);
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", " 200 ")])), 200, "Number() trims");
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "1e2")])), 100);
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "5.0")])), 5);
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "0x10")])), 16);
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "+7")])), 7);
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "1e20")])), u32::MAX);
        // beyond u64: still a number (Number('0x1fffffffffffffffff') = 5.9e20), so the limit saturates
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "0x1fffffffffffffffff")])), u32::MAX);
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "99999999999999999999999")])), u32::MAX);
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "0B101")])), 5);
        assert_eq!(new_users_limit(&config(&[("NEW_USERS_PER_IP_LIMIT", "0o17")])), 15);
        // NaN in JS: an empty literal, U+0085 (no JS white space), Rust-only words
        for nan in ["0x", "\u{85}5", "infinity", "+inf", "NaN", "0x1g"] {
            assert_eq!(js_number(Some(nan)), None, "{nan:?}");
        }
        assert_eq!(js_number(Some("-Infinity")), Some(f64::NEG_INFINITY));
        assert_eq!(js_number(Some("\u{a0}\u{feff}7\u{2028}")), Some(7.0));
    }

    #[tokio::test]
    async fn sixty_new_users_then_429() {
        let t = TestState::new(config(&[]), at(1_700_000_000));
        let state = &t.state;
        let h = headers(&[]);
        for i in 0..60 {
            assert!(admit_new_user(state, &h, Some("198.51.100.20")).is_ok(), "new user {}", i + 1);
        }
        let refused = admit_new_user(state, &h, Some("198.51.100.20")).expect_err("61st new user");
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry: i64 = refused.headers()[header::RETRY_AFTER].to_str().expect("ascii").parse().expect("number");
        assert!(retry > 0 && retry <= 600, "Retry-After {retry}");
        assert_eq!(refused.headers()[header::CONTENT_TYPE], "application/json; charset=utf-8");
        let bytes = axum::body::to_bytes(refused.into_body(), usize::MAX).await.expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["error"], "Příliš mnoho nových uživatelů z této sítě, zkuste to později.");
        assert_eq!(body["retryAfterSec"], retry);
        // another network is not affected
        assert!(admit_new_user(state, &h, Some("203.0.113.20")).is_ok());
    }

    #[test]
    fn same_64_counts_together_and_window_passes() {
        let t = TestState::new(config(&[("NEW_USERS_PER_IP_LIMIT", "2")]), at(1_700_000_000));
        let h = headers(&[]);
        assert!(admit_new_user(&t.state, &h, Some("2001:db8:aa:bb::1")).is_ok());
        assert!(admit_new_user(&t.state, &h, Some("2001:db8:aa:bb:ffff:1:2:3")).is_ok());
        assert!(admit_new_user(&t.state, &h, Some("2001:db8:aa:bb::9")).is_err(), "same /64");
        assert!(admit_new_user(&t.state, &h, Some("2001:db8:aa:cc::1")).is_ok(), "other /64");
        // after the 10 minute lock the network may create users again
        t.clock.set(at(1_700_000_000 + 600 + 1));
        assert!(admit_new_user(&t.state, &h, Some("2001:db8:aa:bb::1")).is_ok());
    }

    #[test]
    fn address_comes_from_the_proxy_only_when_trusted() {
        let t = TestState::new(config(&[("NEW_USERS_PER_IP_LIMIT", "1")]), at(1_700_000_000));
        let spoofed = headers(&[("x-real-ip", "203.0.113.5"), ("x-forwarded-for", "203.0.113.5")]);
        // no TRUST_PROXY: the forged header is ignored, the socket counts
        assert!(admit_new_user(&t.state, &spoofed, Some("198.51.100.9")).is_ok());
        assert!(admit_new_user(&t.state, &headers(&[("x-real-ip", "203.0.113.6")]), Some("198.51.100.9")).is_err());
        // a second state with TRUST_PROXY=1: the header decides
        let trusted = TestState::new(config(&[("NEW_USERS_PER_IP_LIMIT", "1"), ("TRUST_PROXY", "1")]), at(1_700_000_000));
        assert!(admit_new_user(&trusted.state, &spoofed, Some("127.0.0.1")).is_ok());
        assert!(admit_new_user(&trusted.state, &spoofed, Some("127.0.0.1")).is_err());
        assert!(admit_new_user(&trusted.state, &headers(&[("x-real-ip", "203.0.113.6")]), Some("127.0.0.1")).is_ok());
    }

    #[test]
    fn spoofed_cloudflare_visitor_from_a_direct_peer_shares_the_peer_limit() {
        let t = TestState::new(config(&[("NEW_USERS_PER_IP_LIMIT", "1"), ("TRUST_PROXY", "cloudflare")]), at(1_700_000_000));
        assert!(admit_new_user(&t.state, &headers(&[("cf-connecting-ip", "198.51.100.1")]), Some("203.0.113.50")).is_ok());
        assert!(admit_new_user(&t.state, &headers(&[("cf-connecting-ip", "198.51.100.2")]), Some("203.0.113.50")).is_err());
    }

    #[test]
    fn unknown_peer_has_one_shared_key() {
        let t = TestState::new(config(&[("NEW_USERS_PER_IP_LIMIT", "1")]), at(1_700_000_000));
        assert!(admit_new_user(&t.state, &headers(&[]), None).is_ok());
        assert!(admit_new_user(&t.state, &headers(&[]), None).is_err());
    }

    #[tokio::test]
    async fn a_table_full_of_locked_addresses_refuses_unknown_addresses() {
        // limit 1, room for two addresses: both are used up (locked), a third address cannot be
        // counted, so it is refused with 429 instead of being let through uncounted
        let t = TestState::new(config(&[]), at(1_700_000_000));
        let mut state = t.state.clone();
        state.new_users = std::sync::Arc::new(crate::rate_limit::AttemptLimiter::new(crate::rate_limit::AttemptLimiterOptions {
            max: 1,
            window_ms: WINDOW_MS,
            lock_ms: WINDOW_MS,
            max_entries: 2,
        }));
        let h = headers(&[]);
        assert!(admit_new_user(&state, &h, Some("198.51.100.1")).is_ok());
        assert!(admit_new_user(&state, &h, Some("198.51.100.2")).is_ok());
        for ip in ["198.51.100.3", "198.51.100.3", "198.51.100.4"] {
            let refused = admit_new_user(&state, &h, Some(ip)).expect_err("no slot for a new address");
            assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS, "{ip}");
            assert_eq!(refused.headers()[header::RETRY_AFTER], "600", "{ip}");
        }
        assert!(admit_new_user(&state, &h, Some("198.51.100.1")).is_err(), "the used-up address stays locked");
    }
}

//! Configuration from the environment (same variable names as the Node server).
//!
//! Every typed field reads its variable the way the Node code reads `process.env.X`:
//! values are never trimmed unless the JS trims them, and "set" means what the JS
//! test means (`if (x)` is set and not the empty string).
use std::collections::HashMap;

use crate::js_compat::{is_js_whitespace, js_trim};

/// `DEFAULT_CORS_ORIGINS` of routes/index.js.
pub const DEFAULT_CORS_ORIGINS: [&str; 2] = ["http://localhost:3000", "http://127.0.0.1:3000"];

/// `Debug` is written by hand: it never prints a secret (see the impl below).
#[derive(Clone, Default)]
pub struct Config {
    /// index.js: `process.env.PORT || 3000`, given to `app.listen` (a numeric string
    /// is read like JS `Number()`); 3000 when unset, empty or not a port number.
    pub port: u16,
    /// Listen address (routes/index.js `listenHost`): `HOST` trimmed (JS trim) when it
    /// is not blank, else 0.0.0.0 on Vercel and 127.0.0.1 elsewhere.
    pub host: String,
    /// `DEBUG` is exactly `true`.
    pub debug: bool,
    /// `NODE_ENV` exactly as set (not trimmed), "" when unset.
    pub node_env: String,
    /// `VERCEL` is set to a non-empty value (JavaScript truthiness).
    pub vercel: bool,
    /// routes/index.js `parseCorsOrigins`: the default list when unset or blank, else
    /// the comma-separated entries, each trimmed and without trailing slashes.
    pub cors_origins: Vec<String>,
    /// `ADMIN_SECRET` as set; None when unset or empty (the JS `if (!secret)`).
    pub admin_secret: Option<String>,
    /// `CRON_SECRET` as set; None when unset or empty.
    pub cron_secret: Option<String>,
    /// `BAKALARI_USERNAME` as set (never trimmed); None when unset or empty.
    pub bakalari_username: Option<String>,
    /// `BAKALARI_PASSWORD` as set (never trimmed: spaces are part of a password).
    pub bakalari_password: Option<String>,
    /// `BAKALARI_USER_AGENT` as set; None when unset or empty (`|| DEFAULT_USER_AGENT`).
    pub bakalari_user_agent: Option<String>,
    /// `parseInt(PREFETCH_CONCURRENCY, 10)` when it is a positive number; None
    /// otherwise (`|| DEFAULT_CONCURRENCY`).
    pub prefetch_concurrency: Option<usize>,
    /// `FIREBASE_SERVICE_ACCOUNT` as set; None when unset or empty.
    pub firebase_service_account: Option<String>,
    /// `FIREBASE_SERVICE_ACCOUNT_PATH` as set; None when unset or empty.
    pub firebase_service_account_path: Option<String>,
    pub run_scheduler: bool,
    pub run_reminders: bool,
    /// Every variable as read, for flags that modules look up themselves
    /// (LESSON_REMINDER_ENABLED, LESSON_REMINDER_DEBUG, ...).
    pub raw: HashMap<String, String>,
}

/// `Some("<redacted>")` / `None` in the `Debug` output.
fn redacted(value: &Option<String>) -> Option<&'static str> {
    value.as_ref().map(|_| "<redacted>")
}

impl std::fmt::Debug for Config {
    /// Secrets (admin and cron secret, Bakaláři login, the service account) are only
    /// marked as set; of `raw`, every variable, only the names are printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<&str> = self.raw.keys().map(String::as_str).collect();
        names.sort_unstable();
        f.debug_struct("Config")
            .field("port", &self.port)
            .field("host", &self.host)
            .field("debug", &self.debug)
            .field("node_env", &self.node_env)
            .field("vercel", &self.vercel)
            .field("cors_origins", &self.cors_origins)
            .field("admin_secret", &redacted(&self.admin_secret))
            .field("cron_secret", &redacted(&self.cron_secret))
            .field("bakalari_username", &redacted(&self.bakalari_username))
            .field("bakalari_password", &redacted(&self.bakalari_password))
            .field("bakalari_user_agent", &self.bakalari_user_agent)
            .field("prefetch_concurrency", &self.prefetch_concurrency)
            .field("firebase_service_account", &redacted(&self.firebase_service_account))
            .field("firebase_service_account_path", &self.firebase_service_account_path)
            .field("run_scheduler", &self.run_scheduler)
            .field("run_reminders", &self.run_reminders)
            .field("raw", &names)
            .finish()
    }
}

impl Config {
    pub fn from_env() -> Self {
        Self::from_map(std::env::vars().collect())
    }

    pub fn from_map(raw: HashMap<String, String>) -> Self {
        // `process.env.X` exactly as set.
        let exact = |k: &str| raw.get(k).map(String::as_str);
        // `process.env.X` where the JS only tests truthiness (`if (!x)`, `x || fallback`):
        // the value as set, never trimmed; None when unset or empty.
        let set = |k: &str| exact(k).filter(|v| !v.is_empty()).map(str::to_string);
        // `process.env.X` is truthy: set and not the empty string.
        let js_truthy = |k: &str| exact(k).is_some_and(|v| !v.is_empty());
        Self {
            port: listen_port(exact("PORT")),
            host: listen_host(exact("HOST"), js_truthy("VERCEL")),
            // index.js / routes/debug.js: process.env.DEBUG === 'true'
            debug: exact("DEBUG") == Some("true"),
            node_env: exact("NODE_ENV").unwrap_or_default().to_string(),
            vercel: js_truthy("VERCEL"),
            cors_origins: parse_cors_origins(exact("CORS_ORIGINS")),
            admin_secret: set("ADMIN_SECRET"),
            cron_secret: set("CRON_SECRET"),
            bakalari_username: set("BAKALARI_USERNAME"),
            bakalari_password: set("BAKALARI_PASSWORD"),
            bakalari_user_agent: set("BAKALARI_USER_AGENT"),
            prefetch_concurrency: exact("PREFETCH_CONCURRENCY")
                .and_then(js_parse_int)
                .filter(|n| *n > 0)
                .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
            firebase_service_account: set("FIREBASE_SERVICE_ACCOUNT"),
            firebase_service_account_path: set("FIREBASE_SERVICE_ACCOUNT_PATH"),
            // backend/scheduler.js: env.RUN_SCHEDULER === '1' && !env.VERCEL, env.RUN_REMINDERS !== '0'
            run_scheduler: exact("RUN_SCHEDULER") == Some("1") && !js_truthy("VERCEL"),
            run_reminders: exact("RUN_REMINDERS") != Some("0"),
            raw,
        }
    }

    pub fn var(&self, name: &str) -> Option<&str> {
        self.raw.get(name).map(String::as_str)
    }
}

/// `app.listen(process.env.PORT || 3000)`: Node reads a string port with `Number()`
/// and accepts an integer 0-65535. Anything else (a pipe name, an out-of-range
/// number, which Node rejects at start) falls back to 3000 here.
fn listen_port(value: Option<&str>) -> u16 {
    const DEFAULT_PORT: u16 = 3000;
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return DEFAULT_PORT;
    };
    let number = js_string_to_number(value);
    if js_trim(value).is_empty() || number.fract() != 0.0 || !(0.0..=65535.0).contains(&number) {
        return DEFAULT_PORT;
    }
    number as u16
}

/// routes/index.js `listenHost`.
fn listen_host(host: Option<&str>, vercel: bool) -> String {
    match host.map(js_trim).filter(|h| !h.is_empty()) {
        Some(host) => host.to_string(),
        None if vercel => "0.0.0.0".to_string(),
        None => "127.0.0.1".to_string(),
    }
}

/// routes/index.js `parseCorsOrigins`.
fn parse_cors_origins(value: Option<&str>) -> Vec<String> {
    match value.filter(|v| !js_trim(v).is_empty()) {
        None => DEFAULT_CORS_ORIGINS.iter().map(|o| o.to_string()).collect(),
        Some(value) => value
            .split(',')
            .map(|entry| js_trim(entry).trim_end_matches('/'))
            .filter(|entry| !entry.is_empty())
            .map(str::to_string)
            .collect(),
    }
}

/// `parseInt(value, 10)`: leading JS whitespace, an optional sign, then the decimal
/// digits up to the first other character. None for NaN (no digits). Saturates
/// instead of losing precision for absurdly long numbers.
fn js_parse_int(value: &str) -> Option<i64> {
    let text = value.trim_start_matches(is_js_whitespace);
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let digits: &str = &digits[..digits.bytes().take_while(u8::is_ascii_digit).count()];
    if digits.is_empty() {
        return None;
    }
    let magnitude = digits.bytes().fold(0i64, |acc, d| {
        acc.saturating_mul(10).saturating_add(i64::from(d - b'0'))
    });
    Some(if negative { -magnitude } else { magnitude })
}

/// JS `Number(string)` (StringToNumber): JS-trimmed; "" is 0; decimal literals with
/// an optional sign and exponent, `Infinity`, and unsigned 0x / 0o / 0b integers.
pub(crate) fn js_string_to_number(value: &str) -> f64 {
    let text = js_trim(value);
    if text.is_empty() {
        return 0.0;
    }
    let radix_literal = |prefix: [&str; 2], radix: u32| {
        prefix
            .iter()
            .find_map(|p| text.strip_prefix(p))
            .map(|digits| {
                if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                    f64::NAN
                } else {
                    digits.chars().fold(0.0, |acc, c| acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0)))
                }
            })
    };
    if let Some(n) = radix_literal(["0x", "0X"], 16)
        .or_else(|| radix_literal(["0o", "0O"], 8))
        .or_else(|| radix_literal(["0b", "0B"], 2))
    {
        return n;
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let negative = text.starts_with('-');
    let magnitude = if unsigned == "Infinity" {
        f64::INFINITY
    } else if is_decimal_literal(unsigned) {
        unsigned.parse::<f64>().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    };
    if negative { -magnitude } else { magnitude }
}

/// StrUnsignedDecimalLiteral: `digits[.digits]`, `digits.` or `.digits`, optional exponent.
fn is_decimal_literal(text: &str) -> bool {
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = all_digits(int) && all_digits(frac) && !(int.is_empty() && frac.is_empty());
    let exponent_ok = exponent.is_none_or(|e| {
        let digits = e.strip_prefix(['+', '-']).unwrap_or(e);
        !digits.is_empty() && all_digits(digits)
    });
    mantissa_ok && exponent_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(vars: &[(&str, &str)]) -> Config {
        Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    #[test]
    fn node_compared_flags_are_not_trimmed() {
        assert_eq!(config(&[("NODE_ENV", " production ")]).node_env, " production ");
        assert_eq!(config(&[("NODE_ENV", "production")]).node_env, "production");
        assert_eq!(config(&[]).node_env, "");
        assert!(config(&[("DEBUG", "true")]).debug);
        for v in ["1", " true", "TRUE", ""] {
            assert!(!config(&[("DEBUG", v)]).debug, "{v:?}");
        }
        assert!(config(&[("RUN_SCHEDULER", "1")]).run_scheduler);
        assert!(!config(&[("RUN_SCHEDULER", " 1")]).run_scheduler);
        assert!(config(&[("RUN_REMINDERS", " 0")]).run_reminders);
        assert!(!config(&[("RUN_REMINDERS", "0")]).run_reminders);
    }

    #[test]
    fn vercel_is_set_like_a_truthy_js_string() {
        for v in ["1", "0", " ", "false"] {
            assert!(config(&[("VERCEL", v)]).vercel, "{v:?}");
            assert!(!config(&[("VERCEL", v), ("RUN_SCHEDULER", "1")]).run_scheduler, "{v:?}");
        }
        assert!(!config(&[("VERCEL", "")]).vercel);
        assert!(!config(&[]).vercel);
    }

    #[test]
    fn raw_keeps_every_value_as_read() {
        let c = config(&[("NODE_ENV", " production "), ("CRON_SECRET", " s ")]);
        assert_eq!(c.var("NODE_ENV"), Some(" production "));
        assert_eq!(c.var("CRON_SECRET"), Some(" s "));
    }

    #[test]
    fn secrets_and_credentials_are_never_trimmed() {
        let c = config(&[
            ("BAKALARI_USERNAME", " user "),
            ("BAKALARI_PASSWORD", "  pad pw  "),
            ("BAKALARI_USER_AGENT", " Bot/1 "),
            ("ADMIN_SECRET", " a "),
            ("CRON_SECRET", "\tc\n"),
            ("FIREBASE_SERVICE_ACCOUNT", " {} "),
            ("FIREBASE_SERVICE_ACCOUNT_PATH", " sa.json"),
        ]);
        assert_eq!(c.bakalari_username.as_deref(), Some(" user "));
        assert_eq!(c.bakalari_password.as_deref(), Some("  pad pw  "));
        assert_eq!(c.bakalari_user_agent.as_deref(), Some(" Bot/1 "));
        assert_eq!(c.admin_secret.as_deref(), Some(" a "));
        assert_eq!(c.cron_secret.as_deref(), Some("\tc\n"));
        assert_eq!(c.firebase_service_account.as_deref(), Some(" {} "));
        assert_eq!(c.firebase_service_account_path.as_deref(), Some(" sa.json"));
        // `if (!x)`: only unset and "" are missing; whitespace is a (truthy) value
        assert_eq!(config(&[("BAKALARI_PASSWORD", "")]).bakalari_password, None);
        assert_eq!(config(&[("BAKALARI_PASSWORD", " ")]).bakalari_password.as_deref(), Some(" "));
        assert_eq!(config(&[]).cron_secret, None);
    }

    #[test]
    fn prefetch_concurrency_is_parse_int() {
        let cases = [
            ("2", Some(2)), (" 5 ", Some(5)), ("4.9", Some(4)), ("7x", Some(7)), ("2e1", Some(2)), ("+4", Some(4)),
            ("\u{FEFF}6", Some(6)), ("0", None), ("abc", None), ("", None), ("-2", None), ("0x10", None),
            ("\u{0085}6", None), ("99999999999999999999999", Some(i64::MAX as usize)),
        ];
        for (value, expected) in cases {
            assert_eq!(config(&[("PREFETCH_CONCURRENCY", value)]).prefetch_concurrency, expected, "{value:?}");
        }
        assert_eq!(config(&[]).prefetch_concurrency, None);
    }

    #[test]
    fn port_is_read_like_node_listen() {
        let cases = [
            (None, 3000), (Some(""), 3000), (Some("8080"), 8080), (Some(" 8080 "), 8080), (Some("0x1F90"), 8080),
            (Some("1e3"), 1000), (Some("+80"), 80), (Some("0"), 0), (Some("65535"), 65535), (Some("65536"), 3000),
            (Some("80.5"), 3000), (Some("abc"), 3000), (Some(" "), 3000), (Some("-1"), 3000),
        ];
        for (value, expected) in cases {
            let c = match value {
                Some(v) => config(&[("PORT", v)]),
                None => config(&[]),
            };
            assert_eq!(c.port, expected, "{value:?}");
        }
    }

    #[test]
    fn host_follows_listen_host() {
        assert_eq!(config(&[]).host, "127.0.0.1");
        assert_eq!(config(&[("HOST", " 0.0.0.0 ")]).host, "0.0.0.0");
        assert_eq!(config(&[("HOST", "\u{FEFF}::")]).host, "::");
        assert_eq!(config(&[("HOST", "  ")]).host, "127.0.0.1");
        assert_eq!(config(&[("VERCEL", "1")]).host, "0.0.0.0");
        assert_eq!(config(&[("VERCEL", "1"), ("HOST", "10.0.0.1")]).host, "10.0.0.1");
    }

    #[test]
    fn cors_origins_follow_parse_cors_origins() {
        let defaults: Vec<String> = DEFAULT_CORS_ORIGINS.iter().map(|o| o.to_string()).collect();
        assert_eq!(config(&[]).cors_origins, defaults);
        assert_eq!(config(&[("CORS_ORIGINS", " \u{FEFF} ")]).cors_origins, defaults);
        assert_eq!(
            config(&[("CORS_ORIGINS", " https://a.example/ ,,https://b.example// , ")]).cors_origins,
            vec!["https://a.example", "https://b.example"]
        );
        assert!(config(&[("CORS_ORIGINS", ",/,")]).cors_origins.is_empty());
    }

    #[test]
    fn debug_prints_no_secret() {
        let raw: HashMap<String, String> = [
            ("ADMIN_SECRET", "admin-s3cret"),
            ("CRON_SECRET", "cron-s3cret"),
            ("BAKALARI_USERNAME", "user-name"),
            ("BAKALARI_PASSWORD", "pass-word"),
            ("FIREBASE_SERVICE_ACCOUNT", r#"{"private_key":"-----BEGIN PRIVATE KEY-----"}"#),
            ("GITHUB_DISPATCH_TOKEN", "ghp_t0ken"),
            ("SOME_OTHER_KEY", "other-value"),
            ("PORT", "8080"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let debug = format!("{:?} {:#?}", Config::from_map(raw.clone()), Config::from_map(raw));
        for secret in ["admin-s3cret", "cron-s3cret", "user-name", "pass-word", "PRIVATE KEY", "ghp_t0ken", "other-value"] {
            assert!(!debug.contains(secret), "{secret}: {debug}");
        }
        assert!(debug.contains("port: 8080") && debug.contains("GITHUB_DISPATCH_TOKEN") && debug.contains("<redacted>"), "{debug}");
        assert!(format!("{:?}", Config::default()).contains("admin_secret: None"));
    }
}

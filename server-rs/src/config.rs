//! Configuration from the environment (same variable names as the Node server).
use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub port: u16,
    /// Listen address; 127.0.0.1 unless HOST is set.
    pub host: String,
    /// `DEBUG` is exactly `true`.
    pub debug: bool,
    /// `NODE_ENV` exactly as set (not trimmed), "" when unset.
    pub node_env: String,
    /// `VERCEL` is set to a non-empty value (JavaScript truthiness).
    pub vercel: bool,
    pub cors_origins: Vec<String>,
    pub admin_secret: Option<String>,
    pub cron_secret: Option<String>,
    pub bakalari_username: Option<String>,
    pub bakalari_password: Option<String>,
    pub bakalari_user_agent: Option<String>,
    pub prefetch_concurrency: Option<usize>,
    pub firebase_service_account: Option<String>,
    pub firebase_service_account_path: Option<String>,
    pub run_scheduler: bool,
    pub run_reminders: bool,
    /// Every variable as read, for flags that modules look up themselves
    /// (LESSON_REMINDER_ENABLED, LESSON_REMINDER_DEBUG, ...).
    pub raw: HashMap<String, String>,
}

impl Config {
    pub fn from_env() -> Self {
        Self::from_map(std::env::vars().collect())
    }

    pub fn from_map(raw: HashMap<String, String>) -> Self {
        let get = |k: &str| raw.get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        // Flags that Node compares with `===` or tests for truthiness: the value exactly as
        // set, never trimmed (`NODE_ENV=" production "` is not production in Node either).
        let exact = |k: &str| raw.get(k).map(String::as_str);
        // `process.env.X` is truthy: set and not the empty string.
        let js_truthy = |k: &str| exact(k).is_some_and(|v| !v.is_empty());
        Self {
            port: get("PORT").and_then(|p| p.parse().ok()).unwrap_or(3000),
            host: get("HOST").unwrap_or_else(|| "127.0.0.1".to_string()),
            // index.js / routes/debug.js: process.env.DEBUG === 'true'
            debug: exact("DEBUG") == Some("true"),
            node_env: exact("NODE_ENV").unwrap_or_default().to_string(),
            vercel: js_truthy("VERCEL"),
            cors_origins: get("CORS_ORIGINS").map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default(),
            admin_secret: get("ADMIN_SECRET"),
            cron_secret: get("CRON_SECRET"),
            bakalari_username: get("BAKALARI_USERNAME"),
            bakalari_password: get("BAKALARI_PASSWORD"),
            bakalari_user_agent: get("BAKALARI_USER_AGENT"),
            prefetch_concurrency: get("PREFETCH_CONCURRENCY").and_then(|v| v.parse().ok()),
            firebase_service_account: get("FIREBASE_SERVICE_ACCOUNT"),
            firebase_service_account_path: get("FIREBASE_SERVICE_ACCOUNT_PATH"),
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
}

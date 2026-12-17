//! Configuration from the environment (same variable names as the Node server).
use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub port: u16,
    /// Listen address; 127.0.0.1 unless HOST is set.
    pub host: String,
    pub debug: bool,
    pub node_env: String,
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
        let truthy = |k: &str| matches!(get(k).as_deref(), Some("1") | Some("true"));
        Self {
            port: get("PORT").and_then(|p| p.parse().ok()).unwrap_or(3000),
            host: get("HOST").unwrap_or_else(|| "127.0.0.1".to_string()),
            debug: truthy("DEBUG"),
            node_env: get("NODE_ENV").unwrap_or_default(),
            vercel: get("VERCEL").is_some(),
            cors_origins: get("CORS_ORIGINS").map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default(),
            admin_secret: get("ADMIN_SECRET"),
            cron_secret: get("CRON_SECRET"),
            bakalari_username: get("BAKALARI_USERNAME"),
            bakalari_password: get("BAKALARI_PASSWORD"),
            bakalari_user_agent: get("BAKALARI_USER_AGENT"),
            prefetch_concurrency: get("PREFETCH_CONCURRENCY").and_then(|v| v.parse().ok()),
            firebase_service_account: get("FIREBASE_SERVICE_ACCOUNT"),
            firebase_service_account_path: get("FIREBASE_SERVICE_ACCOUNT_PATH"),
            run_scheduler: get("RUN_SCHEDULER").as_deref() == Some("1") && get("VERCEL").is_none(),
            run_reminders: get("RUN_REMINDERS").as_deref() != Some("0"),
            raw,
        }
    }

    pub fn var(&self, name: &str) -> Option<&str> {
        self.raw.get(name).map(String::as_str)
    }
}

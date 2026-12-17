//! HTTP routes (routes/*.js). `routes/index.js` is ported in this file.
pub mod admin;
pub mod auth;
pub mod cron;
pub mod csp_report;
pub mod debug;
pub mod favorites;
pub mod fcm;
pub mod groups;
pub mod ical;
pub mod new_users;
pub mod status;
pub mod validation;

use crate::config::Config;
use crate::state::AppState;
use std::path::PathBuf;

/// Foreign browser origins allowed when `CORS_ORIGINS` is not set.
pub const DEFAULT_CORS_ORIGINS: [&str; 2] = ["http://localhost:3000", "http://127.0.0.1:3000"];

/// The arguments of the JS `createApp({ corsOrigins, staticDir })`.
#[derive(Debug, Clone)]
pub struct AppOptions {
    pub cors_origins: Vec<String>,
    /// Directory of the frontend (`public/`); `None` serves the API only.
    pub static_dir: Option<PathBuf>,
}

impl AppOptions {
    /// `CORS_ORIGINS` from the environment and `STATIC_DIR` (default `public` in the working directory).
    pub fn from_config(_config: &Config) -> Self {
        unimplemented!("routes/index.js is not ported yet")
    }
}

/// JS `parseCorsOrigins(value)`.
pub fn parse_cors_origins(_value: Option<&str>) -> Vec<String> {
    unimplemented!("routes/index.js is not ported yet")
}

/// JS `listenHost(env)`.
pub fn listen_host(_config: &Config) -> String {
    unimplemented!("routes/index.js is not ported yet")
}

/// JS `createApp(options)`: middleware, static files and all API routes.
pub fn create_app(_state: AppState, _options: AppOptions) -> axum::Router {
    unimplemented!("routes/index.js is not ported yet")
}

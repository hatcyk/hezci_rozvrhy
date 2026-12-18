//! Lepší Rozvrh server: Rust port of the Node backend (index.js, backend/, routes/, scripts/).
//! See PORTING.md for the conventions.

pub mod config;
pub mod dotenv;
pub mod error;
pub mod ports;
pub mod state;
pub mod test_log;
pub mod store;
pub mod sqlite_store;
pub mod store_copy;
pub mod firestore_export;

pub mod admin;
pub mod aggregates;
pub mod auth_middleware;
pub mod bakalari_parser;
pub mod bootstrap;
pub mod change_detector;
pub mod cloudflare_ips;
pub mod collate;
pub mod cron;
pub mod custom_token;
pub mod fcm;
pub mod ical;
pub mod js_compat;
pub mod js_date;
pub mod lesson_reminder;
pub mod lesson_times;
pub mod notification_tracker;
pub mod prefetch;
pub mod rate_limit;
pub mod schedule_calculator;
pub mod scheduler;
pub mod security_headers;
pub mod timezone_manager;
pub mod firestore_rest;
pub mod google_auth;
pub mod fcm_sender;
pub mod id_token;
pub mod http_client;
pub mod routes;

//! Shared helpers of the `api_*` tests: the whole application (`create_app`) on a `TestState`,
//! requests through `tower::ServiceExt::oneshot`, store snapshots and the Node reference values.
//!
//! The expected values come from `test/routes.test.js`, `test/auth.test.js`, `test/debug.test.js`,
//! `test/health.test.js` and from running the real Node app (routes/index.js `createApp`) with the
//! test fakes of `test/helpers/fake-firestore.js` for the same requests.
#![allow(dead_code)]

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use chrono::{DateTime, TimeZone, Utc};
use http_body_util::BodyExt;
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::ports::VerifiedToken;
use lepsi_rozvrh_server::routes::{AppOptions, create_app, parse_cors_origins};
use lepsi_rozvrh_server::state::{AppState, TestState};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::OnceLock;
use tower::ServiceExt;

pub const A: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";
pub const B: &str = "anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70";
pub const C: &str = "anon-2d9f8e3a-0c3f-4e5d-9b4a-3c4d5e6f7081";
pub const LEGACY: &str = "anonymous-1733212345678";
pub const SECRET: &str = "test-secret";
/// `auth_time` of the Node fake verifier for `valid:<uid>`.
pub const DEFAULT_AUTH_TIME: i64 = 1_762_000_000;

/// `anon-<n>-0000-4000-8000-<n>`: a valid user id per number.
pub fn uid(n: u32) -> String {
    format!("anon-{n:08}-0000-4000-8000-{n:012}")
}

/// Thursday 2026-12-17 20:00 UTC (21:00 in Prague: outside the school day, status limit 720 min).
pub fn evening() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 17, 20, 0, 0).unwrap()
}

/// Thursday 2026-12-17 12:00 UTC.
pub fn noon() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap()
}

pub fn config(vars: &[(&str, &str)]) -> Config {
    Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>())
}

/// What `test/routes.test.js` runs with: a cron secret and NODE_ENV=test.
pub const NODE_TEST_ENV: [(&str, &str); 2] = [("CRON_SECRET", SECRET), ("NODE_ENV", "test")];

pub struct World {
    pub ts: TestState,
    pub app: Router,
}

impl World {
    /// The application with `NODE_TEST_ENV` plus these variables (later entries win).
    pub fn new(extra: &[(&str, &str)]) -> Self {
        Self::at(extra, evening())
    }

    pub fn at(extra: &[(&str, &str)], now: DateTime<Utc>) -> Self {
        let mut vars: Vec<(&str, &str)> = NODE_TEST_ENV.to_vec();
        vars.extend_from_slice(extra);
        Self::bare(&vars, now, None)
    }

    /// Exactly these variables, no defaults.
    pub fn bare(vars: &[(&str, &str)], now: DateTime<Utc>, static_dir: Option<PathBuf>) -> Self {
        let ts = TestState::new(config(vars), now);
        Self::from_state(ts, static_dir)
    }

    pub fn from_state(ts: TestState, static_dir: Option<PathBuf>) -> Self {
        let app = create_app(ts.state.clone(), AppOptions { cors_origins: parse_cors_origins(None), static_dir });
        Self { ts, app }
    }

    pub fn state(&self) -> AppState {
        self.ts.state.clone()
    }

    pub async fn send(&self, req: Req) -> Reply {
        let response = self.app.clone().oneshot(req.build()).await.expect("the app never fails");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.expect("body").to_bytes().to_vec();
        Reply { status, headers, body }
    }

    /// `Authorization` value for a verified session of `uid` (the Node fake: `valid:<uid>`).
    pub fn login(&self, uid: &str) -> String {
        self.login_at(uid, DEFAULT_AUTH_TIME)
    }

    pub fn login_at(&self, uid: &str, auth_time: i64) -> String {
        let token = format!("valid:{uid}#{auth_time}");
        self.ts.verifier.allow_token(
            &token,
            VerifiedToken {
                uid: uid.to_string(),
                auth_time: Some(auth_time),
                sign_in_provider: Some("anonymous".into()),
                claims: Value::Null,
            },
        );
        format!("Bearer {token}")
    }

    pub fn dump(&self) -> BTreeMap<String, Value> {
        self.ts.store.dump().into_iter().collect()
    }

    pub fn doc(&self, path: &str) -> Option<Value> {
        self.dump().remove(path)
    }

    /// Seeds a document (no write rules, like `db._store.set` of the Node fake).
    pub fn seed(&self, path: &str, data: Value) {
        use lepsi_rozvrh_server::store::Store;
        let store = self.ts.store.clone();
        futures::executor::block_on(async move { store.set(path, data).await.expect("seed") });
    }

    pub fn pushes(&self) -> usize {
        self.ts.messaging.sent.lock().unwrap().len()
    }

    pub fn issued_tokens(&self) -> Vec<String> {
        self.ts.custom_tokens.issued.lock().unwrap().clone()
    }

    /// Documents of one collection as `(id, data)`.
    pub fn collection(&self, name: &str) -> Vec<(String, Value)> {
        let prefix = format!("{name}/");
        self.dump()
            .into_iter()
            .filter_map(|(path, data)| path.strip_prefix(&prefix).filter(|rest| !rest.contains('/')).map(|id| (id.to_string(), data)))
            .collect()
    }
}

/// Seeds `system/migrations` so that the watch-index migration (a process-wide, once only
/// action) writes nothing whichever test of this binary runs it first.
pub fn seed_migrations(world: &World) {
    world.seed("system/migrations", json!({ "watchIndexV1": true, "watchIndexV2": true }));
}

pub struct Req {
    method: Method,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    peer: Option<SocketAddr>,
}

impl Req {
    pub fn new(method: &str, path: &str) -> Self {
        Self {
            method: method.parse().expect("method"),
            path: path.to_string(),
            headers: Vec::new(),
            body: Vec::new(),
            peer: Some("198.51.100.7:40000".parse().unwrap()),
        }
    }
    pub fn get(path: &str) -> Self {
        Self::new("GET", path)
    }
    pub fn post(path: &str) -> Self {
        Self::new("POST", path)
    }
    pub fn delete(path: &str) -> Self {
        Self::new("DELETE", path)
    }
    pub fn options(path: &str) -> Self {
        Self::new("OPTIONS", path)
    }
    /// Adds a header (a repeated name is sent twice).
    pub fn h(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
    /// `Authorization` as given (`Bearer ...`).
    pub fn auth(self, value: &str) -> Self {
        self.h("authorization", value)
    }
    pub fn bearer(self, token: &str) -> Self {
        let value = format!("Bearer {token}");
        self.h("authorization", &value)
    }
    /// A JSON body with `Content-Type: application/json`.
    pub fn json(self, body: &Value) -> Self {
        let text = body.to_string();
        self.h("content-type", "application/json").raw(text.as_bytes())
    }
    /// `application/json` with the body bytes as given.
    pub fn json_text(self, body: &str) -> Self {
        self.h("content-type", "application/json").raw(body.as_bytes())
    }
    pub fn raw(mut self, body: &[u8]) -> Self {
        self.body = body.to_vec();
        self
    }
    pub fn peer(mut self, addr: &str) -> Self {
        self.peer = Some(addr.parse().expect("socket address"));
        self
    }
    pub fn no_peer(mut self) -> Self {
        self.peer = None;
        self
    }
    /// Loopback socket + the Host of a request typed on this machine.
    pub fn local(self) -> Self {
        self.peer("127.0.0.1:50000").h("host", "localhost:3000")
    }

    fn build(self) -> Request<Body> {
        let mut builder = Request::builder().method(self.method).uri(&self.path);
        for (name, value) in &self.headers {
            builder = builder.header(
                HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                HeaderValue::from_str(value).expect("header value"),
            );
        }
        let mut request = builder.body(Body::from(self.body)).expect("request");
        if let Some(peer) = self.peer {
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        request
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.text()))
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
    pub fn code(&self) -> u16 {
        self.status.as_u16()
    }
}

/// The 404 / error page of Express' default handler (production form).
pub fn express_page(message: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>{message}</pre>\n</body>\n</html>\n"
    )
}

pub fn express_404(method: &str, path: &str) -> String {
    express_page(&format!("Cannot {method} {path}"))
}

/// Replaces every ISO timestamp string by `<ts>` (the fakes of the Node run were not clocked).
pub fn mask_ts(value: &Value) -> Value {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^\d{4}-\d\d-\d\dT[\d:.]+Z$").unwrap());
    match value {
        Value::String(s) if re.is_match(s) => json!("<ts>"),
        Value::Array(items) => Value::Array(items.iter().map(mask_ts).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), mask_ts(v))).collect()),
        other => other.clone(),
    }
}

pub fn mask_dump(dump: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    dump.iter().map(|(k, v)| (k.clone(), mask_ts(v))).collect()
}

/// Polls until `cond` holds (at most ~4 s).
pub async fn wait_for(mut cond: impl FnMut() -> bool) {
    for _ in 0..400 {
        if cond() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("timeout waiting for a condition");
}

/// A watched-timetables list that exercises every field the index is derived from.
pub fn watched_list() -> Value {
    json!([
        { "type": "Class", "id": "ZL", "name": "ZL", "scheduleType": "Actual", "groupFilters": ["a"],
          "notificationTypes": { "reminders": { "next_lesson_room": true } } },
        { "type": "Teacher", "id": "T1", "scheduleType": "Next" },
        { "type": "Class", "id": "ZL", "scheduleType": "Permanent" },
        { "type": "Room", "id": "R1", "scheduleType": "Actual", "notificationTypes": { "reminders": { "x": false } } }
    ])
}

/// A victim document with every kind of data a refused request must not reach.
pub fn victim_doc() -> Value {
    json!({
        "tokens": ["victim-token-1", "victim-token-2"],
        "notificationsEnabled": true,
        "preferences": {
            "watchedTimetables": [{ "type": "Class", "id": "VICTIM-CLASS", "scheduleType": "Actual", "name": "secret name" }],
            "favoriteTimetables": [{ "type": "Room", "id": "VICTIM-ROOM" }],
            "notificationTypes": { "systemStatus": true }
        },
        "watchedKeys": ["Class_VICTIM-CLASS_Actual"],
        "watchedTypes": ["Class"],
        "hasReminders": false,
        "createdAt": "2026-01-01T00:00:00.000Z",
        "lastUpdated": "2026-01-02T00:00:00.000Z"
    })
}

/// Strings that only exist in `victim_doc()`.
pub const VICTIM_MARKERS: [&str; 5] = ["victim-token-1", "victim-token-2", "VICTIM-CLASS", "VICTIM-ROOM", "secret name"];

pub fn assert_no_victim_data(text: &str, label: &str) {
    for marker in VICTIM_MARKERS {
        assert!(!text.contains(marker), "{label}: the answer leaks {marker}: {text}");
    }
}

/// Tests that start a prefetch (or read `prefetchInProgress`) share the process-wide running flag.
pub static PREFETCH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A pending change for the watcher of `Class_ZL_Actual`, as in test/health.test.js.
pub fn seed_watcher_and_change(world: &World) {
    let tt = json!({ "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual" });
    world.seed(
        "users/watcher",
        json!({
            "tokens": ["t-watch"],
            "watchedKeys": ["Class_ZL_Actual"],
            "preferences": { "watchedTimetables": [{ "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual", "groupFilters": ["all"] }] }
        }),
    );
    seed_migrations(world);
    world.seed(
        "changes/c-http",
        json!({
            "timetable": tt, "weekStart": "2026-11-09", "timestamp": "2026-11-09T07:00:00.000Z", "sent": false,
            "changes": [{ "type": "lesson_removed", "day": 0, "dayName": "Po", "hour": 2,
                          "lesson": { "subject": "Fyzika", "teacher": "K. Malá", "room": "B1", "group": "" } }]
        }),
    );
    world.seed("runs/old", json!({ "job": "notify", "startedAt": "2020-01-01T00:00:00.000Z" }));
}

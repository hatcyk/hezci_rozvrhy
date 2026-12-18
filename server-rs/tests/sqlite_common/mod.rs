//! Shared helpers of `sqlite_app.rs` and `import_firestore.rs`: the application wired to a
//! `MemoryStore` or to a file-backed `SqliteStore` (everything else is the same set of fakes),
//! a fake Bakalari site, the timetable fixtures of `tests/prefetch.rs`, the full content of a
//! store, and the normalisation of what is random (user ids, run and audit document ids).
#![allow(dead_code)]

use super::api_common::{Reply, Req, World, config};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use lepsi_rozvrh_server::bakalari_parser::{add_removed_lessons_from_permanent, parse_timetable_page};
use lepsi_rozvrh_server::bootstrap::new_users_limiter;
use lepsi_rozvrh_server::error::AppResult;
use lepsi_rozvrh_server::ports::{HttpFetch, HttpRequest, HttpResponse};
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::state::{AppState, TestState};
use lepsi_rozvrh_server::store::{MemoryStore, Query, Store};
use lepsi_rozvrh_server::store_copy::COLLECTIONS;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const MON: &str = "2026-11-09T05:00:00Z";
pub const W45: &str = "2026-11-02";
pub const W46: &str = "2026-11-09";
pub const W47: &str = "2026-11-16";

pub fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).expect("rfc3339").with_timezone(&Utc)
}

// ---------------------------------------------------------------- the fake Bakalari / GitHub

const LOGIN_FORM: &str = r#"<form method="post"><input name="__RequestVerificationToken" value="tok"><input name="username"><input type="password" name="password"></form>"#;
const DEFINITIONS_PAGE: &str = r#"<html><body>
<select id="selectedClass"><option value="">-</option><option value="C1">1.A</option></select>
<select id="selectedTeacher"><option value="T1">Cvičná Jana</option></select>
<select id="selectedRoom"><option value="R1">A101</option><option value="R2">A102</option></select>
</body></html>"#;
const BEGIN: [&str; 4] = ["", "08:00:00", "08:50:00", "09:45:00"];
const ABBR: [&str; 5] = ["po", "út", "st", "čt", "pá"];

pub struct Site {
    pub pages: Mutex<HashMap<String, String>>,
    /// (method, url) of every request.
    pub calls: Mutex<Vec<(String, String)>>,
}

impl Site {
    pub fn new(pages: HashMap<String, String>) -> Arc<Self> {
        Arc::new(Self { pages: Mutex::new(pages), calls: Mutex::new(Vec::new()) })
    }
    pub fn set_pages(&self, pages: HashMap<String, String>) {
        *self.pages.lock().unwrap() = pages;
    }
    pub fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

fn resp(status: u16, headers: &[(&str, &str)], body: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        body: body.to_string(),
    }
}

#[async_trait]
impl HttpFetch for Site {
    async fn send(&self, request: HttpRequest) -> AppResult<HttpResponse> {
        self.calls.lock().unwrap().push((request.method.clone(), request.url.clone()));
        let url = url::Url::parse(&request.url).expect("url");
        let path = url.path().to_string();
        if url.host_str() == Some("api.github.com") {
            return Ok(resp(204, &[], ""));
        }
        if request.method == "POST" {
            return Ok(if path == "/login" {
                resp(302, &[("location", "/dashboard"), ("set-cookie", "BakaAuth=c2Vzc2lvbg==; path=/; HttpOnly")], "")
            } else {
                resp(404, &[], "")
            });
        }
        if path == "/login" {
            return Ok(resp(200, &[("set-cookie", "pre=1; path=/")], LOGIN_FORM));
        }
        if path == "/Timetable/Public/Actual/Class/ZL" {
            return Ok(resp(200, &[], DEFINITIONS_PAGE));
        }
        let key = path.strip_prefix("/Timetable/Public/").unwrap_or("");
        Ok(match self.pages.lock().unwrap().get(key) {
            Some(html) => resp(200, &[], html),
            None => resp(404, &[], ""),
        })
    }
}

// ---------------------------------------------------------------- timetable fixtures

#[derive(Clone, Debug)]
pub struct L {
    day: usize,
    hour: usize,
    subject: String,
    teacher: String,
    room: String,
    group: String,
    info: String,
    kind: String,
}

pub fn l(day: usize, hour: usize, subject: &str, teacher: &str, room: &str) -> L {
    L {
        day,
        hour,
        subject: subject.into(),
        teacher: teacher.into(),
        room: room.into(),
        group: String::new(),
        info: String::new(),
        kind: "atom".into(),
    }
}

fn js(s: &str) -> String {
    serde_json::to_string(s).expect("string")
}

fn add_days(iso: &str, n: i64) -> String {
    let d = chrono::NaiveDate::parse_from_str(iso, "%Y-%m-%d").expect("date");
    (d + chrono::TimeDelta::days(n)).format("%Y-%m-%d").to_string()
}

fn dm(iso: &str) -> String {
    let d = chrono::NaiveDate::parse_from_str(iso, "%Y-%m-%d").expect("date");
    format!("{}.{}.", d.format("%-d"), d.format("%-m"))
}

/// Embedded-JSON page of one week (the format of Bakalari's public timetable).
pub fn page(week: Option<&str>, lessons: &[L], day_off: &[usize]) -> String {
    let days: Vec<String> = (0..5)
        .map(|day| {
            let date = week.map(|w| dm(&add_days(w, day as i64))).unwrap_or_default();
            let hours: Vec<String> = (1..=3)
                .filter_map(|hour| {
                    let atoms: Vec<String> = lessons
                        .iter()
                        .filter(|x| x.day == day && x.hour == hour)
                        .map(|x| {
                            let tooltip = format!(
                                r#"{{"type":{},"subjecttext":{},"teacher":{},"room":{},"group":{},"changeinfo":{}}}"#,
                                js(&x.kind),
                                js(&x.subject),
                                js(&x.teacher),
                                js(&x.room),
                                js(&x.group),
                                js(&x.info)
                            );
                            format!(
                                r#"{{"Room":{},"GroupsNames":{},"TeacherFullname":{},"TooltipDetails":{}}}"#,
                                js(&x.room),
                                js(&x.group),
                                js(&x.teacher),
                                js(&tooltip)
                            )
                        })
                        .collect();
                    (!atoms.is_empty()).then(|| format!(r#"{{"Begin":"{}","Atoms":[{}]}}"#, BEGIN[hour], atoms.join(",")))
                })
                .collect();
            format!(
                r#"{{"DayAbbrev":"{}","Date":"{}","DayOff":{},"Hours":[{}]}}"#,
                ABBR[day],
                date,
                day_off.contains(&day),
                hours.join(",")
            )
        })
        .collect();
    let hours = r#"[{"Caption":"1","BeginTime":"8:00","EndTime":"8:45"},{"Caption":"2","BeginTime":"8:50","EndTime":"9:35"},{"Caption":"3","BeginTime":"9:45","EndTime":"10:30"}]"#;
    format!(
        r#"<html><body><script>const timetableData = {{"Days":[{}],"Hours":{}}};</script></body></html>"#,
        days.join(","),
        hours
    )
}

pub fn perm() -> Vec<L> {
    vec![
        l(0, 1, "Matematika", "Ing. Jana Cvičná", "A101"),
        l(0, 2, "Český jazyk", "Mgr. Hana Náčrtová", "A102"),
        l(1, 1, "Angličtina", "Lee Sample", "A101"),
    ]
}

type Mod<'a> = (usize, usize, Option<&'a str>, Option<&'a str>, Option<&'a str>);

pub fn with_mods(mods: &[Mod<'_>]) -> Vec<L> {
    perm()
        .into_iter()
        .map(|x| match mods.iter().find(|m| m.0 == x.day && m.1 == x.hour) {
            Some((_, _, subject, teacher, room)) => {
                let mut y = x;
                if let Some(s) = subject {
                    y.subject = (*s).into();
                }
                if let Some(t) = teacher {
                    y.teacher = (*t).into();
                }
                if let Some(r) = room {
                    y.room = (*r).into();
                }
                y.info = "Změna (syntetická)".into();
                y
            }
            None => x,
        })
        .collect()
}

pub fn a45() -> Vec<L> {
    with_mods(&[(0, 2, None, Some("Mgr. Karel Smyšlený"), None)])
}
pub fn n46_old() -> Vec<L> {
    with_mods(&[(1, 1, None, None, Some("A105"))])
}
pub fn a46() -> Vec<L> {
    with_mods(&[(1, 1, None, None, Some("A105")), (0, 1, None, Some("Ing. Radim Příkladovič Ph.D."), None)])
}
pub fn n47() -> Vec<L> {
    with_mods(&[])
}

fn stored_doc(kind: &str, id: &str, schedule: &str, lessons: &[L], week: Option<&str>, permanent: Option<&Value>) -> Value {
    let parsed = parse_timetable_page(&page(week, lessons, &[]), at(MON));
    let mut data = parsed.lessons;
    if schedule == "Permanent" {
        for x in &mut data {
            x.date = None;
        }
    }
    if let Some(p) = permanent {
        let permanent: Vec<lepsi_rozvrh_server::bakalari_parser::Lesson> = serde_json::from_value(p.clone()).expect("permanent lessons");
        data = add_removed_lessons_from_permanent(&data, &permanent, week, &[]);
    }
    let data = serde_json::to_value(&data).expect("lessons");
    let count = data.as_array().map_or(0, Vec::len);
    let mut doc = json!({"type": kind, "id": id, "name": id, "scheduleType": schedule, "data": data, "lessonCount": count, "lastUpdate": "x"});
    doc["weekStart"] = if schedule == "Permanent" { Value::Null } else { json!(week) };
    doc
}

/// The snapshots the Monday prefetch finds in the store (last week's Actual, old Next).
pub fn initial_store() -> Vec<(String, Value)> {
    let perm_doc = stored_doc("Class", "C1", "Permanent", &perm(), None, None);
    let perm_data = perm_doc["data"].clone();
    vec![
        ("timetables/Class_C1_Permanent".into(), perm_doc),
        ("timetables/Teacher_T1_Permanent".into(), stored_doc("Teacher", "T1", "Permanent", &perm(), None, None)),
        ("timetables/Room_R1_Permanent".into(), stored_doc("Room", "R1", "Permanent", &perm(), None, None)),
        ("timetables/Room_R2_Permanent".into(), stored_doc("Room", "R2", "Permanent", &perm()[..1], None, None)),
        ("timetables/Class_C1_Actual".into(), stored_doc("Class", "C1", "Actual", &a45(), Some(W45), Some(&perm_data))),
        ("timetables/Class_C1_Next".into(), stored_doc("Class", "C1", "Next", &n46_old(), Some(W46), None)),
        ("system/permanentRefresh".into(), json!({"date": "2026-11-09", "checkedAt": "2026-11-09T00:05:00.000Z", "pending": []})),
        ("system/migrations".into(), json!({ "watchIndexV1": true, "watchIndexV2": true })),
    ]
}

pub fn default_pages() -> HashMap<String, String> {
    let a = a46();
    let n = n47();
    let p = perm();
    HashMap::from([
        ("Actual/Class/C1".to_string(), page(Some(W46), &a, &[])),
        ("Next/Class/C1".to_string(), page(Some(W47), &n, &[])),
        ("Actual/Teacher/T1".to_string(), page(Some(W46), &a[..1], &[])),
        ("Next/Teacher/T1".to_string(), page(Some(W47), &n[..1], &[])),
        ("Actual/Room/R1".to_string(), page(Some(W46), &[a[0].clone(), a[2].clone()], &[])),
        ("Next/Room/R1".to_string(), page(Some(W47), &n[..1], &[])),
        ("Actual/Room/R2".to_string(), page(Some(W46), &[], &[])),
        ("Next/Room/R2".to_string(), page(Some(W47), &[], &[])),
        ("Permanent/Class/C1".to_string(), page(None, &p, &[])),
        ("Permanent/Teacher/T1".to_string(), page(None, &p, &[])),
        ("Permanent/Room/R1".to_string(), page(None, &p, &[])),
        ("Permanent/Room/R2".to_string(), page(None, &p[..1], &[])),
    ])
}

/// The pages of the second run: the class, a room and next week changed again.
pub fn changed_pages() -> HashMap<String, String> {
    let mut pages = default_pages();
    let mut a = a46();
    a[1].subject = "Fyzika".into();
    a[1].info = "Změna 2".into();
    let n = with_mods(&[(0, 1, Some("Dějepis"), None, Some("B7"))]);
    pages.insert("Actual/Class/C1".into(), page(Some(W46), &a, &[]));
    pages.insert("Actual/Room/R2".into(), page(Some(W46), &[l(2, 1, "Fyzika", "Ing. Jana Cvičná", "A102")], &[]));
    pages.insert("Next/Class/C1".into(), page(Some(W47), &n, &[]));
    pages.insert("Next/Room/R1".into(), page(Some(W47), &n[..2], &[]));
    pages
}

// ---------------------------------------------------------------- the application on either store

pub const CRON_SECRET: &str = "test-secret";
pub const ADMIN_SECRET: &str = "admin-test-secret-0123456789";

/// The variables every rig runs with.
pub fn base_vars() -> Vec<(&'static str, &'static str)> {
    vec![
        ("CRON_SECRET", CRON_SECRET),
        ("NODE_ENV", "test"),
        ("BAKALARI_USERNAME", "syntheticky-uzivatel"),
        ("BAKALARI_PASSWORD", "syntheticke-heslo"),
        ("ADMIN_SECRET", ADMIN_SECRET),
        ("GITHUB_DISPATCH_TOKEN", "github_pat_synthetic"),
        ("GITHUB_REPO", "owner/repo"),
        ("NEW_USERS_PER_IP_LIMIT", "3"),
        ("DEBUG", "true"),
    ]
}

pub struct Rig {
    pub world: World,
    pub sql: Option<Arc<SqliteStore>>,
    pub path: Option<PathBuf>,
    pub site: Arc<Site>,
    vars: Vec<(String, String)>,
}

impl Rig {
    pub fn memory(vars: &[(&str, &str)], now: DateTime<Utc>, site: Arc<Site>) -> Self {
        let mut ts = TestState::new(config(vars), now);
        ts.state.http = site.clone();
        ts.http = Arc::new(lepsi_rozvrh_server::ports::FakeHttp::new());
        Self { world: World::from_state(ts, None), sql: None, path: None, site, vars: owned(vars) }
    }

    /// Same fakes, the store is a SQLite file.
    pub fn sqlite(path: &Path, vars: &[(&str, &str)], now: DateTime<Utc>, site: Arc<Site>) -> Self {
        let store = Arc::new(SqliteStore::open(path).expect("open the database"));
        store.set_now(Some(now));
        let mut ts = TestState::new(config(vars), now);
        ts.state.http = site.clone();
        ts.http = Arc::new(lepsi_rozvrh_server::ports::FakeHttp::new());
        ts.state.store = store.clone();
        Self { world: World::from_state(ts, None), sql: Some(store), path: Some(path.to_path_buf()), site, vars: owned(vars) }
    }

    /// The state of a SQLite rig with its own store handle on the same file (a "job" process).
    pub fn job_state(&self) -> AppState {
        let path = self.path.as_ref().expect("a sqlite rig");
        let store = Arc::new(SqliteStore::open(path).expect("open the database again"));
        let now = *self.world.ts.clock.0.lock().unwrap();
        store.set_now(Some(now));
        let mut state = self.world.ts.state.clone();
        state.store = store;
        state.new_users = new_users_limiter(&state.config);
        state
    }

    /// A process restart: everything in memory goes (the router, the limiters, the store
    /// handle); the file and the fakes of the outside world (sign-in, FCM, Bakalari, clock) stay.
    pub fn restart(&mut self) {
        let path = self.path.clone().expect("only a sqlite rig restarts");
        let old = &self.world.ts;
        let now = *old.clock.0.lock().unwrap();
        let cfg = old.state.config.clone();
        let (verifier, messaging, http, clock, custom_tokens) =
            (old.verifier.clone(), old.messaging.clone(), old.http.clone(), old.clock.clone(), old.custom_tokens.clone());
        self.sql = None;
        // drop the old world completely before the file is opened again
        let placeholder = World::from_state(TestState::new(config(&[]), now), None);
        drop(std::mem::replace(&mut self.world, placeholder));
        let store = Arc::new(SqliteStore::open(&path).expect("reopen the database"));
        store.set_now(Some(now));
        let state = AppState {
            config: cfg.clone(),
            store: store.clone(),
            verifier: verifier.clone(),
            messaging: messaging.clone(),
            http: self.site.clone(),
            clock: clock.clone(),
            custom_tokens: custom_tokens.clone(),
            new_users: new_users_limiter(&cfg),
        };
        let ts = TestState { state, store: Arc::new(MemoryStore::new()), verifier, messaging, http, clock, custom_tokens };
        self.world = World::from_state(ts, None);
        self.sql = Some(store);
    }

    pub fn vars(&self) -> &[(String, String)] {
        &self.vars
    }

    pub fn store(&self) -> Arc<dyn Store> {
        self.world.ts.state.store.clone()
    }

    pub fn state(&self) -> AppState {
        self.world.ts.state.clone()
    }

    pub async fn seed(&self, path: &str, data: Value) {
        self.store().set(path, data).await.expect("seed");
    }

    pub fn set_time(&self, now: DateTime<Utc>) {
        self.world.ts.clock.set(now);
        *self.world.ts.store.now.lock().unwrap() = Some(now);
        if let Some(sql) = &self.sql {
            sql.set_now(Some(now));
        }
    }

    pub fn login(&self, uid: &str) -> String {
        self.world.login(uid)
    }

    pub fn login_at(&self, uid: &str, auth_time: i64) -> String {
        self.world.login_at(uid, auth_time)
    }

    pub async fn send(&self, req: Req) -> Reply {
        self.world.send(req).await
    }

    /// Every document of every collection the server keeps.
    pub async fn dump(&self) -> BTreeMap<String, Value> {
        match &self.sql {
            None => self.world.dump(),
            Some(_) => dump_store(self.world.ts.state.store.as_ref()).await,
        }
    }

    pub fn pushes(&self) -> Vec<Value> {
        self.world.ts.messaging.sent.lock().unwrap().clone()
    }
}

fn owned(vars: &[(&str, &str)]) -> Vec<(String, String)> {
    vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// `list` of every collection in `COLLECTIONS`.
pub async fn dump_store(store: &dyn Store) -> BTreeMap<String, Value> {
    let mut all = BTreeMap::new();
    for collection in COLLECTIONS {
        for doc in store.list(collection, Query::new()).await.expect("list") {
            all.insert(doc.path, doc.data);
        }
    }
    all
}

/// Waits (at most ~10 s) until `n` prefetch runs are recorded and the flag is clear.
pub async fn await_prefetch(rig: &Rig, n: usize) {
    for _ in 0..1000 {
        let runs = rig.store().list("runs", Query::new()).await.expect("runs");
        let done = runs.iter().filter(|d| d.data["job"] == "prefetch").count();
        if done >= n && !lepsi_rozvrh_server::cron::is_prefetch_running() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the prefetch did not finish");
}

// ---------------------------------------------------------------- normalisation

/// Replaces every id of `ids` by its marker, in the text.
pub fn replace_ids(text: &str, ids: &[String]) -> String {
    let mut out = text.to_string();
    for (n, id) in ids.iter().enumerate() {
        out = out.replace(id.as_str(), &format!("<ID{n}>"));
    }
    out
}

fn mask_duration(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if key == "durationMs" {
                    *v = json!(0);
                } else {
                    mask_duration(v);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_duration),
        _ => {}
    }
}

/// A store dump with the random ids replaced: `ids` (the user ids of this side, by number),
/// `runs/*` and `audit/*` (ids from `add`) numbered in the order of their content, `durationMs` 0.
pub fn normalise_dump(dump: &BTreeMap<String, Value>, ids: &[String]) -> BTreeMap<String, Value> {
    let mut plain = BTreeMap::new();
    let mut random: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();
    for (path, data) in dump {
        let mut data = serde_json::from_str::<Value>(&replace_ids(&data.to_string(), ids)).unwrap();
        mask_duration(&mut data);
        let path = replace_ids(path, ids);
        let collection = path.split_once('/').map(|(c, _)| c.to_string()).unwrap_or_default();
        if collection == "runs" || collection == "audit" {
            random.entry(collection).or_default().push((path, data));
        } else {
            plain.insert(path, data);
        }
    }
    for (collection, mut docs) in random {
        docs.sort_by_key(|(_, data)| data.to_string());
        for (n, (_, data)) in docs.into_iter().enumerate() {
            plain.insert(format!("{collection}/#{n:03}"), data);
        }
    }
    plain
}

/// Unix permission bits of a path.
#[cfg(unix)]
pub fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

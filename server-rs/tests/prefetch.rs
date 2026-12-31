//! `prefetch` against the behaviour of the Node original (`backend/prefetch.js`).
//!
//! Two kinds of checks:
//!
//! * "golden" tests: the same fake Bakaláři pages, the same stored snapshots and the same
//!   pinned clock were run through the JS `prefetchAllData` (axios stubbed, in-memory
//!   Firestore, no network, synthetic credentials). The GOLDEN table at the end of this file
//!   holds what Node did: the returned result, a SHA-256 of every document that exists in
//!   the store afterwards (canonical JSON, sorted keys, so field names, types, null vs
//!   missing and values all count; change document ids are SHA-1 based and part of the
//!   path), the requests it sent (URLs, headers, form body, timeout), the retry delays and
//!   the log lines. A mismatch prints the Rust document so it can be compared by hand.
//! * behaviour tests derived from reading the JS: login, retries, session expiry, secrets,
//!   concurrency, two overlapping runs, partial failures.
//!
//! The GOLDEN table was produced once by running `backend/prefetch.js` itself (axios, `setTimeout` and `Date` stubbed,
//! the in-memory Firestore of `test/prefetch.test.js`, synthetic credentials, TZ=UTC) on the same scenarios as the tests
//! below; scenario names match the test names.
//! The counter `emptyAccepted` (empty pages stored in place of a snapshot, 0 in every scenario here) was added to
//! the results by hand when both servers got it: none of these scenarios accepts an empty page.
//!
//! Everything runs on a paused tokio clock (no real waiting) against fakes (`HttpFetch`,
//! `MemoryStore`); nothing touches the network or a credentials file.
#![allow(clippy::too_many_arguments)]

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use lepsi_rozvrh_server::bakalari_parser::{add_removed_lessons_from_permanent, parse_timetable_page};
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::ports::{Clock, FixedClock, HttpFetch, HttpRequest, HttpResponse};
use lepsi_rozvrh_server::prefetch::{
    self, PrefetchError, PrefetchOptions, PrefetchResult, RunStats, RunStatus, prefetch_all_data,
};
use lepsi_rozvrh_server::state::{AppState, TestState};
use lepsi_rozvrh_server::store::{Doc, MemoryStore, Precondition, Query, Store, Write};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::Write as IoWrite;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tokio::time::Instant;

const USER: &str = "syntheticky-uzivatel";
const PASSWORD: &str = "syntheticke-heslo";
const W45: &str = "2026-11-02";
const W46: &str = "2026-11-09";
const W47: &str = "2026-11-16";
const W48: &str = "2026-11-23";
const MON: &str = "2026-11-09T05:00:00Z";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).expect("rfc3339").with_timezone(&Utc)
}

// ---------------------------------------------------------------- pages of the fake Bakaláři

const LOGIN_FORM: &str = r#"<form method="post"><input name="__RequestVerificationToken" value="tok"><input name="username"><input type="password" name="password"></form>"#;
const DEFINITIONS_PAGE: &str = r#"<html><body>
<select id="selectedClass"><option value="">-</option><option value="C1">1.A</option></select>
<select id="selectedTeacher"><option value="T1">Cvičná Jana</option></select>
<select id="selectedRoom"><option value="R1">A101</option><option value="R2">A102</option></select>
</body></html>"#;
const NOCLASS_PAGE: &str = r#"<html><body>
<select id="selectedClass"></select>
<select id="selectedTeacher"><option value="T1">Cvičná Jana</option><option value="">Bez Id</option></select>
<select id="selectedRoom"><option value="R1">A101</option><option value="R2">A102</option></select>
</body></html>"#;
const BEGIN: [&str; 4] = ["", "08:00:00", "08:50:00", "09:45:00"];
const ABBR: [&str; 5] = ["po", "út", "st", "čt", "pá"];

#[derive(Clone, Debug)]
struct L {
    day: usize,
    hour: usize,
    subject: String,
    teacher: String,
    room: String,
    group: String,
    info: String,
    kind: String,
}

fn l(day: usize, hour: usize, subject: &str, teacher: &str, room: &str) -> L {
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
impl L {
    fn kind(mut self, k: &str) -> L {
        self.kind = k.into();
        self
    }
    fn group(mut self, g: &str) -> L {
        self.group = g.into();
        self
    }
    fn info(mut self, i: &str) -> L {
        self.info = i.into();
        self
    }
    fn teacher(mut self, t: &str) -> L {
        self.teacher = t.into();
        self
    }
    fn room(mut self, r: &str) -> L {
        self.room = r.into();
        self
    }
    fn subject(mut self, s: &str) -> L {
        self.subject = s.into();
        self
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

/// Embedded-JSON page of one week, key order exactly as `JSON.stringify` of the JS test helper.
fn page(week: Option<&str>, lessons: &[L], day_off: &[usize]) -> String {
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

fn perm() -> Vec<L> {
    vec![
        l(0, 1, "Matematika", "Ing. Jana Cvičná", "A101"),
        l(0, 2, "Český jazyk", "Mgr. Hana Náčrtová", "A102"),
        l(1, 1, "Angličtina", "Lee Sample", "A101"),
    ]
}
/// (day, hour, subject, teacher, room) of a changed slot.
type Mod<'a> = (usize, usize, Option<&'a str>, Option<&'a str>, Option<&'a str>);

/// `withMods` of the JS test: the lesson of the slot changes and gets a change info.
fn with_mods(mods: &[Mod<'_>]) -> Vec<L> {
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
fn a45() -> Vec<L> {
    with_mods(&[(0, 2, None, Some("Mgr. Karel Smyšlený"), None)])
}
fn n46_old() -> Vec<L> {
    with_mods(&[(1, 1, None, None, Some("A105"))])
}
fn a46() -> Vec<L> {
    with_mods(&[(1, 1, None, None, Some("A105")), (0, 1, None, Some("Ing. Radim Příkladovič Ph.D."), None)])
}
fn n47() -> Vec<L> {
    with_mods(&[])
}
fn new_perm() -> Vec<L> {
    let mut v = perm();
    v[0] = l(0, 1, "Fyzika", "Mgr. Petr Novák", "A101");
    v
}

fn stored_doc(kind: &str, id: &str, schedule: &str, lessons: &[L], week: Option<&str>, with_week: bool, permanent: Option<&Value>) -> Value {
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
    if with_week {
        doc["weekStart"] = if schedule == "Permanent" { Value::Null } else { json!(week) };
    }
    doc
}

type Docs = Vec<(String, Value)>;

fn initial_store(with_week: bool) -> Docs {
    let perm_doc = stored_doc("Class", "C1", "Permanent", &perm(), None, true, None);
    let perm_data = perm_doc["data"].clone();
    vec![
        ("timetables/Class_C1_Permanent".into(), perm_doc),
        ("timetables/Teacher_T1_Permanent".into(), stored_doc("Teacher", "T1", "Permanent", &perm(), None, true, None)),
        ("timetables/Room_R1_Permanent".into(), stored_doc("Room", "R1", "Permanent", &perm(), None, true, None)),
        ("timetables/Room_R2_Permanent".into(), stored_doc("Room", "R2", "Permanent", &perm()[..1], None, true, None)),
        ("timetables/Class_C1_Actual".into(), stored_doc("Class", "C1", "Actual", &a45(), Some(W45), with_week, Some(&perm_data))),
        ("timetables/Class_C1_Next".into(), stored_doc("Class", "C1", "Next", &n46_old(), Some(W46), with_week, None)),
        ("system/permanentRefresh".into(), json!({"date": "2026-11-09", "checkedAt": "2026-11-09T00:05:00.000Z", "pending": []})),
    ]
}
fn put(docs: &mut Docs, path: &str, doc: Value) {
    docs.retain(|(p, _)| p != path);
    docs.push((path.to_string(), doc));
}
fn get<'a>(docs: &'a Docs, path: &str) -> &'a Value {
    &docs.iter().find(|(p, _)| p == path).expect("seed doc").1
}

type Pages = HashMap<String, Body>;
fn body(s: String) -> Body {
    Body::Html(s)
}
fn default_pages() -> Pages {
    let a = a46();
    let n = n47();
    let p = perm();
    HashMap::from([
        ("Actual/Class/C1".to_string(), body(page(Some(W46), &a, &[]))),
        ("Next/Class/C1".to_string(), body(page(Some(W47), &n, &[]))),
        ("Actual/Teacher/T1".to_string(), body(page(Some(W46), &a[..1], &[]))),
        ("Next/Teacher/T1".to_string(), body(page(Some(W47), &n[..1], &[]))),
        ("Actual/Room/R1".to_string(), body(page(Some(W46), &[a[0].clone(), a[2].clone()], &[]))),
        ("Next/Room/R1".to_string(), body(page(Some(W47), &n[..1], &[]))),
        ("Actual/Room/R2".to_string(), body(page(Some(W46), &[], &[]))),
        ("Next/Room/R2".to_string(), body(page(Some(W47), &[], &[]))),
        ("Permanent/Class/C1".to_string(), body(page(None, &p, &[]))),
        ("Permanent/Teacher/T1".to_string(), body(page(None, &p, &[]))),
        ("Permanent/Room/R1".to_string(), body(page(None, &p, &[]))),
        ("Permanent/Room/R2".to_string(), body(page(None, &p[..1], &[]))),
    ])
}
fn set_page(p: &mut Pages, key: &str, html: String) {
    p.insert(key.to_string(), Body::Html(html));
}
const NON_CLASS: [&str; 8] = [
    "Actual/Teacher/T1",
    "Next/Teacher/T1",
    "Actual/Room/R1",
    "Next/Room/R1",
    "Actual/Room/R2",
    "Next/Room/R2",
    "Permanent/Teacher/T1",
    "Permanent/Room/R1",
];
const SIX: [&str; 6] = ["Actual/Teacher/T1", "Next/Teacher/T1", "Actual/Room/R1", "Next/Room/R1", "Actual/Room/R2", "Next/Room/R2"];
fn tp(key: &str) -> String {
    format!("/Timetable/Public/{key}")
}

// ---------------------------------------------------------------- fake Bakaláři

#[derive(Clone)]
enum Body {
    Html(String),
    /// The login form until this many logins (POST /login) happened.
    FormUntilLogins(String, usize),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Ok,
    Wrong,
    RedirectLogin,
    NoCookie,
    Network,
}

#[derive(Clone)]
enum Fail {
    Status(u16, Option<&'static str>),
    Net(&'static str),
}

#[derive(Clone, Debug)]
struct Call {
    method: String,
    url: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    timeout_ms: Option<u64>,
    at: Instant,
}
impl Call {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn resp(status: u16, headers: &[(&str, &str)], body: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        body: body.to_string(),
    }
}

type Hook = Box<dyn Fn(&Call, &Site) -> Option<AppResult<HttpResponse>> + Send + Sync>;

struct Site {
    pages: Pages,
    definitions: String,
    login: Mode,
    relogin: Mode,
    login_get: Option<HttpResponse>,
    login_post: Option<HttpResponse>,
    session_cookie: String,
    failures: Mutex<HashMap<String, (usize, Fail)>>,
    logins: AtomicUsize,
    calls: Mutex<Vec<Call>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    latency_ms: u64,
    hook: Option<Hook>,
}

impl Site {
    fn new(pages: Pages) -> Self {
        Self {
            pages,
            definitions: DEFINITIONS_PAGE.to_string(),
            login: Mode::Ok,
            relogin: Mode::Ok,
            login_get: None,
            login_post: None,
            session_cookie: "c2Vzc2lvbg==".to_string(),
            failures: Mutex::new(HashMap::new()),
            logins: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            latency_ms: 0,
            hook: None,
        }
    }
    fn login(mut self, m: Mode) -> Self {
        self.login = m;
        self.relogin = m;
        self
    }
    fn relogin(mut self, m: Mode) -> Self {
        self.relogin = m;
        self
    }
    fn definitions(mut self, d: &str) -> Self {
        self.definitions = d.to_string();
        self
    }
    fn fail(self, path: &str, remaining: usize, f: Fail) -> Self {
        lock(&self.failures).insert(path.to_string(), (remaining, f));
        self
    }
    fn fail_keys(self, keys: &[&str], remaining: usize, f: Fail) -> Self {
        for k in keys {
            lock(&self.failures).insert(tp(k), (remaining, f.clone()));
        }
        self
    }
    fn login_get(mut self, r: HttpResponse) -> Self {
        self.login_get = Some(r);
        self
    }
    fn login_post(mut self, r: HttpResponse) -> Self {
        self.login_post = Some(r);
        self
    }
    fn latency(mut self, ms: u64) -> Self {
        self.latency_ms = ms;
        self
    }
    fn hook(mut self, h: Hook) -> Self {
        self.hook = Some(h);
        self
    }
    fn arc(self) -> Arc<Self> {
        Arc::new(self)
    }
    fn calls(&self) -> Vec<Call> {
        lock(&self.calls).clone()
    }
    fn count(&self, method: &str, ends_with: &str) -> usize {
        lock(&self.calls).iter().filter(|c| c.method == method && c.path.ends_with(ends_with)).count()
    }
    fn posts(&self) -> usize {
        self.count("POST", "/login")
    }
    fn login_pages(&self) -> usize {
        self.count("GET", "/login")
    }
    fn logins_done(&self) -> usize {
        self.logins.load(Ordering::SeqCst)
    }

    fn respond(&self, call: &Call) -> AppResult<HttpResponse> {
        if let Some(h) = &self.hook
            && let Some(r) = h(call, self)
        {
            return r;
        }
        let path = call.path.as_str();
        if call.method == "POST" {
            if path != "/login" {
                return Ok(resp(404, &[], ""));
            }
            let n = self.logins.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some(r) = &self.login_post {
                return Ok(r.clone());
            }
            let mode = if n > 1 { self.relogin } else { self.login };
            let cookie = format!("BakaAuth={}; path=/; HttpOnly", self.session_cookie);
            return Ok(match mode {
                Mode::Ok => resp(302, &[("location", "/dashboard"), ("set-cookie", &cookie)], ""),
                Mode::Wrong => resp(200, &[], &format!("<p>Neplatné přihlašovací údaje</p>{LOGIN_FORM}")),
                Mode::RedirectLogin => resp(302, &[("location", "/login?error=1")], ""),
                Mode::NoCookie | Mode::Network => resp(302, &[("location", "/dashboard")], ""),
            });
        }
        if let Some((remaining, f)) = lock(&self.failures).get_mut(path)
            && *remaining > 0
        {
            *remaining -= 1;
            return match f {
                Fail::Status(status, retry_after) => {
                    let mut headers = Vec::new();
                    if let Some(r) = retry_after {
                        headers.push(("retry-after", *r));
                    }
                    Ok(resp(*status, &headers, ""))
                }
                Fail::Net(code) => Err(AppError::Upstream(format!("{code} (synthetic)"))),
            };
        }
        if path == "/login" {
            let mode = if self.logins_done() > 0 { self.relogin } else { self.login };
            if mode == Mode::Network {
                return Err(AppError::Upstream("ECONNRESET (synthetic)".into()));
            }
            if let Some(r) = &self.login_get {
                return Ok(r.clone());
            }
            return Ok(resp(200, &[("set-cookie", "pre=1; path=/")], LOGIN_FORM));
        }
        if path == "/Timetable/Public/Actual/Class/ZL" {
            return Ok(resp(200, &[], &self.definitions));
        }
        let key = path.strip_prefix("/Timetable/Public/").unwrap_or("");
        Ok(match self.pages.get(key) {
            Some(Body::Html(h)) => resp(200, &[], h),
            Some(Body::FormUntilLogins(h, n)) => resp(200, &[], if self.logins_done() >= *n { h } else { LOGIN_FORM }),
            None => resp(404, &[], ""),
        })
    }
}

#[async_trait]
impl HttpFetch for Site {
    async fn send(&self, request: HttpRequest) -> AppResult<HttpResponse> {
        let call = Call {
            method: request.method.clone(),
            path: url::Url::parse(&request.url).map(|u| u.path().to_string()).unwrap_or_default(),
            url: request.url.clone(),
            headers: request.headers.clone(),
            body: request.body.clone(),
            timeout_ms: request.timeout_ms,
            at: Instant::now(),
        };
        lock(&self.calls).push(call.clone());
        let flying = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(flying, Ordering::SeqCst);
        if self.latency_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.latency_ms)).await;
        }
        let result = self.respond(&call);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

// ---------------------------------------------------------------- store with fault injection

struct Spy {
    inner: Arc<MemoryStore>,
    /// (kind, path) of every successful write, in order.
    writes: Mutex<Vec<(String, String)>>,
    /// The next commit that sets this path fails.
    fail_set_once: Mutex<Option<String>>,
    /// The first N reads of `timetables/` documents wait here for each other.
    barrier: Mutex<Option<(Arc<tokio::sync::Barrier>, usize)>>,
    /// A change document that was created is immediately "sent" (the FCM sender picks it up).
    mark_sent: bool,
    /// Reads of documents under this prefix fail with this message.
    fail_get_many: Mutex<Option<(String, String)>>,
    /// Attempts to create a change document: "stored" / "already exists".
    attempts: Mutex<Vec<String>>,
}

fn write_path(w: &Write) -> (&'static str, &str) {
    match w {
        Write::Set { path, .. } => ("set", path),
        Write::Update { path, .. } => ("update", path),
        Write::Create { path, .. } => ("create", path),
        Write::Delete { path } => ("delete", path),
    }
}

#[async_trait]
impl Store for Spy {
    async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
        self.inner.get_doc(path).await
    }
    async fn get_many(&self, paths: &[String]) -> AppResult<Vec<Option<Doc>>> {
        let failing = lock(&self.fail_get_many).clone();
        if let Some((_, message)) = failing.filter(|(prefix, _)| paths.iter().any(|p| p.starts_with(prefix.as_str()))) {
            return Err(AppError::Store(message));
        }
        let docs = self.inner.get_many(paths).await?;
        if paths.iter().any(|p| p.starts_with("timetables/")) {
            let wait = {
                let mut guard = lock(&self.barrier);
                match guard.as_mut() {
                    Some((b, left)) if *left > 0 => {
                        *left -= 1;
                        Some(b.clone())
                    }
                    _ => None,
                }
            };
            if let Some(b) = wait {
                b.wait().await;
            }
        }
        Ok(docs)
    }
    async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
        self.inner.list(collection, query).await
    }
    async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
        self.inner.count(collection, query).await
    }
    async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
        let target = lock(&self.fail_set_once).clone();
        if let Some(target) = target
            && writes.iter().any(|w| matches!(w, Write::Set { path, .. } if *path == target))
        {
            *lock(&self.fail_set_once) = None;
            return Err(AppError::Store("DEADLINE_EXCEEDED (synthetic)".into()));
        }
        let list: Vec<(String, String)> = writes.iter().map(|w| {
            let (k, p) = write_path(w);
            (k.to_string(), p.to_string())
        }).collect();
        let change_path = list.iter().find(|(k, p)| k == "create" && p.starts_with("changes/")).map(|(_, p)| p.clone());
        let result = self.inner.commit(writes, preconditions).await;
        match &result {
            Ok(_) => {
                lock(&self.writes).extend(list);
                if let Some(p) = change_path {
                    lock(&self.attempts).push("stored".into());
                    if self.mark_sent {
                        self.inner
                            .update(&p, json!({"sent": true, "sentAt": "2026-11-09T05:01:00.000Z"}))
                            .await
                            .expect("mark sent");
                    }
                }
            }
            Err(AppError::Conflict(_)) if change_path.is_some() => lock(&self.attempts).push("already exists".into()),
            Err(_) => {}
        }
        result
    }
    async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
        self.inner.add(collection, data).await
    }
}

// ---------------------------------------------------------------- harness

struct Env {
    ts: TestState,
    spy: Arc<Spy>,
}

fn cfg(extra: &[(&str, &str)]) -> Config {
    let mut raw: HashMap<String, String> = HashMap::new();
    raw.insert("BAKALARI_USERNAME".into(), USER.into());
    raw.insert("BAKALARI_PASSWORD".into(), PASSWORD.into());
    for (k, v) in extra {
        raw.insert((*k).into(), (*v).into());
    }
    Config::from_map(raw)
}

async fn env_with(config: Config, docs: Docs, mark_sent: bool) -> Env {
    let mut ts = TestState::new(config, at(MON));
    for (path, doc) in docs {
        ts.store.set(&path, doc).await.expect("seed");
    }
    let spy = Arc::new(Spy {
        inner: ts.store.clone(),
        writes: Mutex::new(Vec::new()),
        fail_set_once: Mutex::new(None),
        barrier: Mutex::new(None),
        mark_sent,
        fail_get_many: Mutex::new(None),
        attempts: Mutex::new(Vec::new()),
    });
    ts.state.store = spy.clone();
    Env { ts, spy }
}
async fn env(docs: Docs) -> Env {
    env_with(cfg(&[]), docs, false).await
}

impl Env {
    fn state_for(&self, site: &Arc<Site>) -> AppState {
        let mut state = self.ts.state.clone();
        state.http = site.clone();
        state
    }
    /// One run at `now` (the clock and the `now` option). `retry`: `None` = the real delays.
    async fn run(&self, site: &Arc<Site>, now: &str, retry: Option<u64>) -> PrefetchResult {
        self.ts.clock.set(at(now));
        prefetch_all_data(&self.state_for(site), PrefetchOptions { now: Some(at(now)), retry_delay_ms: retry }).await
    }
    fn docs(&self) -> BTreeMap<String, Value> {
        self.ts.store.dump().into_iter().collect()
    }
    fn doc(&self, path: &str) -> Value {
        self.docs().remove(path).unwrap_or(Value::Null)
    }
    fn change_paths(&self) -> Vec<String> {
        self.docs().into_keys().filter(|p| p.starts_with("changes/")).collect()
    }
    fn writes(&self) -> Vec<(String, String)> {
        lock(&self.spy.writes).clone()
    }
    fn written_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.writes().into_iter().map(|(_, p)| p).collect();
        v.sort();
        v
    }
    fn clear_writes(&self) {
        lock(&self.spy.writes).clear();
    }
}

// ---------------------------------------------------------------- log capture

thread_local! {
    static LOG: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}
struct ThreadWriter;
impl IoWrite for ThreadWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        LOG.with(|l| l.borrow_mut().extend_from_slice(buf));
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
/// The log of the current test thread (the tests run on a current-thread runtime).
struct LogBuf;
impl LogBuf {
    fn text(&self) -> String {
        LOG.with(|l| String::from_utf8_lossy(&l.borrow()).to_string())
    }
    fn clear(&self) {
        LOG.with(|l| l.borrow_mut().clear());
    }
}
/// Installs (once) a global subscriber that writes every event into a thread-local buffer,
/// so tests running in parallel do not see each other's lines.
fn capture_logs() -> LogBuf {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let subscriber = tracing_subscriber::fmt().with_max_level(tracing::Level::TRACE).with_ansi(false).with_writer(|| ThreadWriter).finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
    let buf = LogBuf;
    buf.clear();
    buf
}

// ---------------------------------------------------------------- comparison helpers

fn canon(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys.iter().map(|k| format!("{}:{}", serde_json::to_string(k).unwrap_or_default(), canon(&m[*k]))).collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canon).collect::<Vec<_>>().join(",")),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}
fn hash(v: &Value) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(canon(v).as_bytes()))[..12].to_string()
}

/// Differences of two JSON values, as "pointer: expected != actual" (at most `limit`).
fn diff(pointer: &str, expected: &Value, actual: &Value, out: &mut Vec<String>) {
    if out.len() >= 12 {
        return;
    }
    match (expected, actual) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in a {
                match b.get(k) {
                    Some(w) => diff(&format!("{pointer}/{k}"), v, w, out),
                    None => out.push(format!("{pointer}/{k}: expected {v}, missing in Rust")),
                }
            }
            for (k, w) in b {
                if !a.contains_key(k) {
                    out.push(format!("{pointer}/{k}: not in Node, Rust has {w}"));
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (i, (v, w)) in a.iter().zip(b).enumerate() {
                diff(&format!("{pointer}/{i}"), v, w, out);
            }
        }
        _ => {
            if expected != actual {
                out.push(format!("{pointer}: Node {expected} != Rust {actual}"));
            }
        }
    }
}

fn golden() -> &'static Value {
    static G: OnceLock<Value> = OnceLock::new();
    G.get_or_init(|| serde_json::from_str(GOLDEN).expect("golden JSON"))
}
fn grun(name: &str, idx: usize) -> &'static Value {
    let run = &golden()[name][idx];
    assert!(!run.is_null(), "no golden run {name}[{idx}]");
    run
}

fn result_json(r: &PrefetchResult) -> Value {
    serde_json::to_value(r).expect("result")
}

/// Gaps between consecutive requests of the same URL (= the retry delays), in ms, sorted.
fn retry_gaps(site: &Site) -> Vec<u64> {
    let mut by_url: BTreeMap<(String, String), Vec<Instant>> = BTreeMap::new();
    for c in site.calls().into_iter().filter(|c| c.method == "GET") {
        by_url.entry((c.method.clone(), c.url.clone())).or_default().push(c.at);
    }
    let mut gaps: Vec<u64> = by_url
        .values()
        .flat_map(|times| times.windows(2).map(|w| (w[1] - w[0]).as_millis() as u64).collect::<Vec<_>>())
        .collect();
    gaps.sort();
    gaps
}

fn call_json(c: &Call) -> Value {
    let headers: Map<String, Value> = c.headers.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    json!([c.method, c.url, headers, c.body, c.timeout_ms])
}

/// Compare one finished run with the Node run `name[idx]`; every difference is collected.
fn check(name: &str, idx: usize, env: &Env, site: &Site, result: &PrefetchResult, what: &[&str]) {
    let g = grun(name, idx);
    let mut problems: Vec<String> = Vec::new();
    if what.contains(&"result") {
        let mut d = Vec::new();
        diff("result", &g["result"], &result_json(result), &mut d);
        problems.extend(d);
    }
    if what.contains(&"store") {
        let expected = g["hashes"].as_object().expect("hashes");
        let actual = env.docs();
        for (path, h) in expected {
            match actual.get(path) {
                None => problems.push(format!("document {path} written by Node, missing in Rust")),
                Some(doc) if hash(doc).as_str() != h.as_str().unwrap_or("") => {
                    let text = doc.to_string();
                    problems.push(format!("document {path} differs from Node (hash {} != {h}); Rust wrote: {}", hash(doc), &text[..text.len().min(1800)]));
                }
                _ => {}
            }
        }
        for path in actual.keys() {
            if !expected.contains_key(path) {
                problems.push(format!("document {path} written by Rust, not by Node"));
            }
        }
    }
    if what.contains(&"delays") {
        let expected: Vec<u64> = g["delays"].as_array().expect("delays").iter().filter_map(Value::as_u64).collect();
        let actual = retry_gaps(site);
        let expected_nonzero: Vec<u64> = expected.iter().copied().filter(|d| *d > 0).collect();
        if actual != expected_nonzero {
            problems.push(format!("retry delays: Node {expected_nonzero:?} != Rust {actual:?}"));
        }
    }
    if what.contains(&"calls") {
        let expected = g["calls"].as_array().expect("golden calls");
        let headers = &golden()["__headers"];
        let as_node = |c: &Value| -> Value {
            let h = &headers[c[2].as_u64().unwrap_or(0) as usize];
            json!([c[0], c[1], h, c[3], c[4]])
        };
        let node: Vec<Value> = expected.iter().map(as_node).collect();
        let rust: Vec<Value> = site.calls().iter().map(call_json).collect();
        if node.len() != rust.len() {
            problems.push(format!("requests: Node sent {}, Rust {}", node.len(), rust.len()));
        }
        // login, credentials, definitions: in this order; the pages: in any order
        let ordered = 3.min(node.len()).min(rust.len());
        for i in 0..ordered {
            let mut d = Vec::new();
            diff(&format!("request[{i}]"), &node[i], &rust[i], &mut d);
            problems.extend(d);
        }
        let mut n_rest: Vec<String> = node.iter().skip(ordered).map(canon).collect();
        let mut r_rest: Vec<String> = rust.iter().skip(ordered).map(canon).collect();
        n_rest.sort();
        r_rest.sort();
        if n_rest != r_rest {
            let only_node: Vec<&String> = n_rest.iter().filter(|x| !r_rest.contains(x)).collect();
            let only_rust: Vec<&String> = r_rest.iter().filter(|x| !n_rest.contains(x)).collect();
            problems.push(format!("requests differ.\n  only Node: {only_node:?}\n  only Rust: {only_rust:?}"));
        }
    }
    assert!(problems.is_empty(), "{name}[{idx}] differs from the Node run:\n{}", problems.join("\n"));
}
const ALL: [&str; 3] = ["result", "store", "calls"];

// ================================================================ golden: data written

#[tokio::test(start_paused = true)]
async fn golden_monday_run_writes_what_node_writes() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("monday", 0, &e, &site, &r, &ALL);
    // The page of a class is downloaded once (reused by the group step); one login for the whole run.
    assert_eq!(site.count("GET", "/Actual/Class/C1"), 1);
    assert_eq!(site.posts(), 1);
    assert_eq!(r.status, RunStatus::Ok);
    assert_eq!(e.change_paths().len(), 1);
    assert!(e.change_paths()[0].starts_with("changes/Class_C1_Actual_"));
}

#[tokio::test(start_paused = true)]
async fn golden_first_run_on_an_empty_store() {
    let e = env(vec![]).await;
    let site = Site::new(default_pages()).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("first_run_ever", 0, &e, &site, &r, &["result", "store"]);
    assert!(e.change_paths().is_empty(), "nothing to compare with, nothing to report");
}

#[tokio::test(start_paused = true)]
async fn golden_snapshots_without_week_start_are_overwritten_without_changes() {
    let e = env(initial_store(false)).await;
    let site = Site::new(default_pages()).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("no_week_store", 0, &e, &site, &r, &["result", "store"]);
    assert!(e.change_paths().is_empty());
    assert_eq!(r.stats.comparisons_skipped, 2);
}

#[tokio::test(start_paused = true)]
async fn golden_second_run_with_the_same_pages_writes_only_definitions_and_metadata() {
    let e = env(initial_store(true)).await;
    let first = Site::new(default_pages()).arc();
    let r1 = e.run(&first, MON, Some(0)).await;
    check("monday_twice", 0, &e, &first, &r1, &["result", "store"]);
    let docs_before = e.docs();
    e.clear_writes();
    let second = Site::new(default_pages()).arc();
    let r2 = e.run(&second, "2026-11-09T05:15:00Z", Some(0)).await;
    check("monday_twice", 1, &e, &second, &r2, &["result", "store"]);
    assert_eq!(e.written_paths(), vec!["definitions/current".to_string(), "metadata/lastPrefetch".to_string()]);
    assert_eq!(r2.stats.timetables_written, 0);
    assert_eq!(r2.stats.change_docs, 0);
    assert_eq!(r2.stats.aggregates_written, 0);
    // everything but the two stamped documents is byte for byte the same
    let after = e.docs();
    for (path, doc) in &docs_before {
        if path != "definitions/current" && path != "metadata/lastPrefetch" {
            assert_eq!(after.get(path), Some(doc), "{path} changed in an unchanged run");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn golden_one_changed_lesson_makes_exactly_one_change_document() {
    let e = env(initial_store(true)).await;
    let first = Site::new(default_pages()).arc();
    let r1 = e.run(&first, MON, Some(0)).await;
    check("one_change", 0, &e, &first, &r1, &["result", "store"]);
    let mut pages = default_pages();
    let a = a46();
    set_page(&mut pages, "Actual/Class/C1", page(Some(W46), &[a[0].clone(), a[1].clone(), a[2].clone().room("A110").info("Změna místnosti (syntetická)")], &[]));
    let second = Site::new(pages).arc();
    e.clear_writes();
    let r2 = e.run(&second, "2026-11-09T05:15:00Z", Some(0)).await;
    check("one_change", 1, &e, &second, &r2, &["result", "store"]);
    assert_eq!(r2.stats.change_docs, 1);
    assert_eq!(e.change_paths().len(), 2, "one from the first run, one from the second");
    let creates: Vec<_> = e.writes().into_iter().filter(|(k, p)| k == "create" && p.starts_with("changes/")).collect();
    assert_eq!(creates.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn golden_week_rollover_on_monday_does_not_flood_changes() {
    let e = env(initial_store(true)).await;
    let first = Site::new(default_pages()).arc();
    let r1 = e.run(&first, MON, Some(0)).await;
    check("rollover", 0, &e, &first, &r1, &["result", "store"]);
    let n = n47();
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some(W47), &n, &[]));
    set_page(&mut pages, "Next/Class/C1", page(Some(W48), &n, &[]));
    set_page(&mut pages, "Actual/Teacher/T1", page(Some(W47), &n[..1], &[]));
    set_page(&mut pages, "Next/Teacher/T1", page(Some(W48), &n[..1], &[]));
    set_page(&mut pages, "Actual/Room/R1", page(Some(W47), &n[..1], &[]));
    set_page(&mut pages, "Next/Room/R1", page(Some(W48), &n[..1], &[]));
    set_page(&mut pages, "Actual/Room/R2", page(Some(W47), &[], &[]));
    set_page(&mut pages, "Next/Room/R2", page(Some(W48), &[], &[]));
    let second = Site::new(pages).arc();
    let before = e.change_paths();
    let r2 = e.run(&second, "2026-11-16T05:00:00Z", Some(0)).await;
    check("rollover", 1, &e, &second, &r2, &["result", "store"]);
    assert_eq!(e.change_paths(), before, "the new week must not produce a single change document");
    assert_eq!(r2.stats.changes_detected, 0);
}

#[tokio::test(start_paused = true)]
async fn golden_empty_page_keeps_the_snapshot_and_a_holiday_week_replaces_it() {
    let e = env(initial_store(true)).await;
    let first = Site::new(default_pages()).arc();
    let r1 = e.run(&first, MON, Some(0)).await;
    check("empty_guard", 0, &e, &first, &r1, &["result", "store"]);
    let before = e.doc("timetables/Class_C1_Actual");
    let n = n47();
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some(W47), &[], &[]));
    set_page(&mut pages, "Next/Class/C1", page(Some(W48), &n, &[]));
    set_page(&mut pages, "Actual/Room/R1", page(Some(W47), &n[..1], &[]));
    set_page(&mut pages, "Next/Room/R1", page(Some(W48), &[], &[0, 1, 2, 3, 4]));
    let second = Site::new(pages).arc();
    let r2 = e.run(&second, "2026-11-16T05:00:00Z", Some(0)).await;
    check("empty_guard", 1, &e, &second, &r2, &["result", "store"]);
    assert_eq!(r2.stats.empty_guarded, 1);
    assert_eq!(e.doc("timetables/Class_C1_Actual"), before, "kept as it was");
    assert_eq!(e.doc("timetables/Room_R1_Next")["lessonCount"], json!(0));
}

fn grouped_lessons() -> Vec<L> {
    let mut v = perm();
    v.push(l(2, 3, "Programování", "Ing. Jana Cvičná", "A102").group("sk1 - 1. skupina"));
    v.push(l(2, 2, "Seminář", "Lee Sample", "A101").group("sem"));
    v.push(l(3, 1, "TV", "Lee Sample", "A101").group("TVDi"));
    v.push(l(3, 2, "Aj", "Lee Sample", "A101").group("ak2"));
    v.push(l(3, 3, "Aj", "Lee Sample", "A101").group("10. sk"));
    v
}

#[tokio::test(start_paused = true)]
async fn golden_september_downloads_permanent_schedules_and_stores_the_groups() {
    let e = env(initial_store(true)).await;
    let grouped = grouped_lessons();
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some("2026-09-07"), &grouped, &[]));
    set_page(&mut pages, "Next/Class/C1", page(Some("2026-09-14"), &grouped, &[]));
    set_page(&mut pages, "Permanent/Class/C1", page(Some("2026-09-07"), &grouped, &[]));
    set_page(&mut pages, "Permanent/Teacher/T1", page(None, &perm(), &[]));
    set_page(&mut pages, "Permanent/Room/R1", page(None, &perm(), &[]));
    set_page(&mut pages, "Permanent/Room/R2", page(None, &[], &[]));
    let site = Site::new(pages).arc();
    let r = e.run(&site, "2026-09-08T05:00:00Z", Some(0)).await;
    check("september", 0, &e, &site, &r, &["result", "store"]);
}

#[tokio::test(start_paused = true)]
async fn september_class_groups_are_sorted_like_js_localecompare() {
    // Node: ["1.sk","10.sk","2.ak","sem","TVDi"] (locale order: case-insensitive first), not the byte order
    // (uppercase before lowercase): the group selector of the app lists them in this order.
    let e = env(initial_store(true)).await;
    let grouped = grouped_lessons();
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some("2026-09-07"), &grouped, &[]));
    set_page(&mut pages, "Next/Class/C1", page(Some("2026-09-14"), &grouped, &[]));
    let site = Site::new(pages).arc();
    e.run(&site, "2026-09-08T05:00:00Z", Some(0)).await;
    assert_eq!(e.doc("definitions/current")["classGroups"], json!({"C1": ["1.sk", "10.sk", "2.ak", "sem", "TVDi"]}));
}

#[tokio::test(start_paused = true)]
async fn golden_september_permanent_is_processed_before_the_actual_of_the_same_run() {
    let e = env(initial_store(true)).await;
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some("2026-09-07"), &new_perm(), &[]));
    set_page(&mut pages, "Next/Class/C1", page(Some("2026-09-14"), &new_perm(), &[]));
    set_page(&mut pages, "Permanent/Class/C1", page(None, &new_perm(), &[]));
    let site = Site::new(pages).arc();
    let r = e.run(&site, "2026-09-08T05:00:00Z", Some(0)).await;
    check("september_order", 0, &e, &site, &r, &["result", "store"]);
    let removed: Vec<Value> = e.doc("timetables/Class_C1_Actual")["data"].as_array().cloned().unwrap_or_default().into_iter().filter(|x| x["type"] == "removed").collect();
    assert!(removed.is_empty(), "no phantom cancellation from last run's permanent schedule: {removed:?}");
}

fn cancelled_monday_store() -> Docs {
    let mut store = initial_store(true);
    let cancelled: Vec<L> = n46_old().into_iter().filter(|x| !(x.day == 0 && x.hour == 1)).collect();
    let perm_data = get(&store, "timetables/Class_C1_Permanent")["data"].clone();
    put(&mut store, "timetables/Class_C1_Actual", stored_doc("Class", "C1", "Actual", &cancelled, Some(W46), true, Some(&perm_data)));
    store
}

async fn restored_or_replaced(name: &str, expected_type: &str, changed: L) {
    let e = env(cancelled_monday_store()).await;
    let cancelled: Vec<L> = n46_old().into_iter().filter(|x| !(x.day == 0 && x.hour == 1)).collect();
    let mut lessons = vec![changed.info("Suplování (syntetické)")];
    lessons.extend(cancelled);
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some(W46), &lessons, &[]));
    let first = Site::new(pages.clone()).arc();
    let r1 = e.run(&first, MON, Some(0)).await;
    check(name, 0, &e, &first, &r1, &["result", "store"]);
    let docs: Vec<String> = e.change_paths().into_iter().filter(|p| p.contains("Class_C1_Actual")).collect();
    assert_eq!(docs.len(), 1, "{docs:?}");
    let types: Vec<Value> = e.doc(&docs[0])["changes"].as_array().expect("changes").iter().map(|c| c["type"].clone()).collect();
    assert_eq!(types, vec![json!(expected_type)], "must not be reported as lesson_added");
    // the next run sees the same page: nothing new
    let second = Site::new(pages).arc();
    let r2 = e.run(&second, "2026-11-09T05:15:00Z", Some(0)).await;
    check(name, 1, &e, &second, &r2, &["result", "store"]);
    assert_eq!(r2.stats.change_docs, 0);
}

#[tokio::test(start_paused = true)]
async fn golden_cancelled_lesson_that_gets_a_substitute_is_lesson_restored() {
    restored_or_replaced("restored", "lesson_restored", perm()[0].clone().teacher("Ing. Radim Příkladovič Ph.D.")).await;
}

#[tokio::test(start_paused = true)]
async fn golden_cancelled_lesson_replaced_by_another_subject_is_lesson_replaced() {
    restored_or_replaced("replaced", "lesson_replaced", perm()[0].clone().subject("Fyzika").teacher("Mgr. Petr Novák")).await;
}

#[tokio::test(start_paused = true)]
async fn golden_change_that_returns_and_happens_again_gets_a_new_document() {
    let e = env(initial_store(true)).await;
    let with_sub = default_pages();
    let mut without = default_pages();
    set_page(&mut without, "Actual/Class/C1", page(Some(W46), &n46_old(), &[]));
    for (i, (now, pages)) in [("2026-11-09T05:00:00Z", &with_sub), ("2026-11-09T05:15:00Z", &without), ("2026-11-09T05:30:00Z", &with_sub)].into_iter().enumerate() {
        let site = Site::new(pages.clone()).arc();
        let r = e.run(&site, now, Some(0)).await;
        check("flip", i, &e, &site, &r, &["result", "store"]);
    }
    let kinds: Vec<String> = e
        .change_paths()
        .iter()
        .map(|p| e.doc(p)["changes"].as_array().map(|a| a.iter().map(|c| c["type"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>().join("+")).unwrap_or_default())
        .collect();
    assert_eq!(kinds, vec!["substitution"; 3]);
}

// ================================================================ golden: partial failures

#[tokio::test(start_paused = true)]
async fn golden_teacher_and_room_pages_down_is_partial_and_old_data_is_kept() {
    let mut store = initial_store(true);
    put(&mut store, "timetables/Room_R1_Actual", stored_doc("Room", "R1", "Actual", &a45()[..1], Some(W45), true, None));
    let e = env(store).await;
    let before = e.doc("timetables/Room_R1_Actual");
    let site = Site::new(default_pages()).fail_keys(&SIX, 99, Fail::Status(503, None)).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("partial_503", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(r.status, RunStatus::Partial);
    assert!(!r.success);
    assert_eq!((r.stats.total_requests, r.stats.success_count, r.stats.error_count), (8, 2, 6));
    assert!(r.error.as_deref().unwrap_or("").contains("6 of 8 timetables not refreshed"));
    assert_eq!(e.doc("timetables/Room_R1_Actual"), before, "the old snapshot of a failed page stays");
    assert!(e.doc("timetables/Teacher_T1_Actual").is_null());
    assert_eq!(e.doc("metadata/lastPrefetch")["status"], json!("partial"));
    assert_eq!(e.change_paths().len(), 1, "what did download is processed as usual");
}

#[tokio::test(start_paused = true)]
async fn golden_one_failing_page_in_eight_is_partial_and_retries_are_counted() {
    let e = env(initial_store(true)).await;
    let mut pages = default_pages();
    pages.remove("Next/Room/R2");
    let site = Site::new(pages)
        .fail(&tp("Actual/Teacher/T1"), 1, Fail::Status(503, None))
        .fail(&tp("Next/Teacher/T1"), 2, Fail::Net("ECONNRESET"))
        .arc();
    let r = e.run(&site, MON, None).await;
    check("partial_one_404", 0, &e, &site, &r, &["result", "store", "delays", "calls"]);
    assert_eq!(site.count("GET", "/Actual/Teacher/T1"), 2);
    assert_eq!(site.count("GET", "/Next/Teacher/T1"), 3);
    assert_eq!(site.count("GET", "/Next/Room/R2"), 1, "a 404 is not retried");
    assert_eq!(r.stats.error_count, 1);
    assert!(!e.doc("timetables/Teacher_T1_Next").is_null());
}

#[tokio::test(start_paused = true)]
async fn golden_every_download_fails_with_503() {
    let e = env(initial_store(true)).await;
    let keys: Vec<String> = default_pages().keys().cloned().collect();
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let site = Site::new(default_pages()).fail_keys(&key_refs, 999, Fail::Status(503, None)).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("all_fail", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(r.status, RunStatus::Network);
}

#[tokio::test(start_paused = true)]
async fn golden_only_class_pages_download_the_rest_resets() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).fail_keys(&NON_CLASS, 999, Fail::Net("ECONNRESET")).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("all_fail_but_classes", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(r.status, RunStatus::Partial);
}

#[tokio::test(start_paused = true)]
async fn golden_all_class_downloads_time_out_is_network() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).fail(&tp("Actual/Class/C1"), 999, Fail::Net("ETIMEDOUT")).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("classes_fail", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(r.status, RunStatus::Network);
}

#[tokio::test(start_paused = true)]
async fn golden_class_next_page_404_stops_the_run_with_error() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).fail(&tp("Next/Class/C1"), 999, Fail::Status(404, None)).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("class_next_fails", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(site.count("GET", "/Actual/Class/C1"), 1);
}

#[tokio::test(start_paused = true)]
async fn golden_definitions_down_is_network_with_two_backoffs() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).fail("/Timetable/Public/Actual/Class/ZL", 999, Fail::Status(502, None)).arc();
    let r = e.run(&site, MON, None).await;
    check("definitions_fail", 0, &e, &site, &r, &["result", "store", "delays"]);
    assert_eq!(site.count("GET", "/Class/ZL"), 3);
    assert_eq!(e.writes(), vec![], "nothing is written when the definitions fail");
}

#[tokio::test(start_paused = true)]
async fn golden_definitions_404_is_error_without_retry() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).fail("/Timetable/Public/Actual/Class/ZL", 999, Fail::Status(404, None)).arc();
    let r = e.run(&site, MON, None).await;
    check("definitions_404", 0, &e, &site, &r, &["result", "store", "delays"]);
    assert_eq!(site.count("GET", "/Class/ZL"), 1);
}

#[tokio::test(start_paused = true)]
async fn golden_definitions_page_that_is_the_login_form() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).definitions(LOGIN_FORM).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("definitions_login_form", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(e.writes(), vec![]);
}

#[tokio::test(start_paused = true)]
async fn golden_zero_definitions_keep_everything() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).definitions(r#"<html><body><h1>Rozvrh</h1><select id="selectedClass"></select></body></html>"#).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("definitions_empty", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(e.writes(), vec![]);
}

#[tokio::test(start_paused = true)]
async fn golden_zero_lessons_in_every_class_keep_everything() {
    let e = env(initial_store(true)).await;
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some(W46), &[], &[]));
    set_page(&mut pages, "Next/Class/C1", page(Some(W47), &[], &[]));
    let site = Site::new(pages).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("zero_lessons", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(e.writes(), vec![]);
}

#[tokio::test(start_paused = true)]
async fn golden_without_classes_everything_else_still_runs() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).definitions(NOCLASS_PAGE).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("noclass_ok", 0, &e, &site, &r, &["result", "store"]);
    assert!(site.calls().iter().any(|c| c.path.ends_with("/Actual/Teacher/Bez%20Id") || c.path.contains("Bez")), "an option without value uses its name as the id");
}

#[tokio::test(start_paused = true)]
async fn golden_when_every_task_fails_the_status_is_the_kind_of_outage() {
    for (status, name, expected) in [(503u16, "noclass_503", RunStatus::Network), (404, "noclass_404", RunStatus::Error)] {
        let e = env(initial_store(true)).await;
        let mut keys: Vec<&str> = NON_CLASS.to_vec();
        keys.push("Permanent/Room/R2");
        let site = Site::new(default_pages()).definitions(NOCLASS_PAGE).fail_keys(&keys, 999, Fail::Status(status, None)).arc();
        let r = e.run(&site, MON, Some(0)).await;
        check(name, 0, &e, &site, &r, &["result", "store"]);
        assert_eq!(r.status, expected);
        assert_eq!(r.stats.error_count, r.stats.total_requests);
    }
}

// ================================================================ golden: login and session

async fn login_case(name: &str, site: Site, config: Config, retry: Option<u64>, what: &[&str]) -> (Env, Arc<Site>, PrefetchResult) {
    let e = env_with(config, initial_store(true), false).await;
    let site = site.arc();
    let r = e.run(&site, MON, retry).await;
    check(name, 0, &e, &site, &r, what);
    (e, site, r)
}

#[tokio::test(start_paused = true)]
async fn golden_rejected_login_is_login_failed_without_retry_and_without_writes() {
    for (name, mode) in [("login_wrong_password", Mode::Wrong), ("login_redirect_login", Mode::RedirectLogin), ("login_no_cookie", Mode::NoCookie)] {
        let (e, site, r) = login_case(name, Site::new(default_pages()).login(mode), cfg(&[]), Some(0), &ALL).await;
        assert_eq!(r.status, RunStatus::LoginFailed, "{name}");
        assert_eq!(site.posts(), 1, "{name}: wrong credentials are not retried (the account could be locked)");
        assert_eq!(site.login_pages(), 1);
        assert_eq!(e.writes(), vec![], "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn golden_unreachable_login_is_retried_three_times_with_backoff() {
    let (_e, site, r) = login_case("login_network", Site::new(default_pages()).login(Mode::Network), cfg(&[]), None, &["result", "store", "delays", "calls"]).await;
    assert_eq!(r.status, RunStatus::Network);
    assert_eq!(site.login_pages(), 3);
    assert_eq!(retry_gaps(&site), vec![1000, 2000]);
}

#[tokio::test(start_paused = true)]
async fn golden_login_cookies_are_merged_and_attributes_are_stripped() {
    let get = resp(
        200,
        &[("set-cookie", "a=1; Path=/; HttpOnly\nb=x==; Secure; SameSite=Lax\nbad\n=nope\na2=v=w")],
        r#"<form><input name="__RequestVerificationToken" value="tok+/=&amp;x"><input name="__RequestVerificationToken" value="second"></form>"#,
    );
    let post = resp(302, &[("location", "/dashboard"), ("set-cookie", "a=2; Path=/\nc=3; Expires=Wed, 21 Oct 2026 07:28:00 GMT\nb= spaced ; Path=/")], "");
    let (_e, site, _r) = login_case("login_cookies", Site::new(default_pages()).login_get(get).login_post(post), cfg(&[]), Some(0), &ALL).await;
    let calls = site.calls();
    assert_eq!(calls[1].header("Cookie"), Some("a=1; b=x==; a2=v=w"), "cookies of the login page go with the credentials");
    assert_eq!(calls[2].header("Cookie"), Some("a=2; b=spaced; a2=v=w; c=3"), "later values replace earlier ones, order of first appearance");
    assert!(calls.iter().skip(2).all(|c| c.header("Cookie") == Some("a=2; b=spaced; a2=v=w; c=3")));
}

#[tokio::test(start_paused = true)]
async fn golden_login_page_that_redirects_is_not_followed() {
    let get = resp(302, &[("location", "/somewhere"), ("set-cookie", "pre=1")], LOGIN_FORM);
    let (_e, site, r) = login_case("login_get_redirect", Site::new(default_pages()).login_get(get), cfg(&[]), Some(0), &ALL).await;
    assert_eq!(r.status, RunStatus::Ok);
    assert_eq!(site.count("GET", "/somewhere"), 0);
    assert_eq!(site.login_pages(), 1);
}

#[tokio::test(start_paused = true)]
async fn golden_login_page_without_a_token_posts_an_empty_token() {
    let get = resp(200, &[], "<html>no form</html>");
    let (_e, site, r) = login_case("login_no_token", Site::new(default_pages()).login_get(get), cfg(&[]), Some(0), &ALL).await;
    assert_eq!(r.status, RunStatus::Ok);
    assert!(site.calls()[1].body.as_deref().unwrap_or("").ends_with("&__RequestVerificationToken="));
    assert_eq!(site.calls()[1].header("Cookie"), Some(""));
}

#[tokio::test(start_paused = true)]
async fn golden_login_answer_200_with_a_cookie_is_accepted() {
    let post = resp(200, &[("set-cookie", "BakaAuth=zz")], "<h1>Rozvrh</h1>");
    let (_e, _site, r) = login_case("login_post_200_ok", Site::new(default_pages()).login_post(post), cfg(&[]), Some(0), &ALL).await;
    assert_eq!(r.status, RunStatus::Ok);
}

#[tokio::test(start_paused = true)]
async fn golden_login_server_error_is_retried_and_is_a_network_outage() {
    let (_e, site, r) = login_case("login_post_500", Site::new(default_pages()).login_post(resp(500, &[], "")), cfg(&[]), Some(0), &ALL).await;
    assert_eq!(r.status, RunStatus::Network);
    assert_eq!(site.posts(), 3);
}

#[tokio::test(start_paused = true)]
async fn golden_login_429_honours_retry_after() {
    let (_e, site, r) = login_case("login_post_429", Site::new(default_pages()).login_post(resp(429, &[("retry-after", "7")], "")), cfg(&[]), None, &["result", "store", "delays", "calls"]).await;
    assert_eq!(r.status, RunStatus::Network);
    assert_eq!(retry_gaps(&site), vec![7000, 7000]);
}

#[tokio::test(start_paused = true)]
async fn golden_login_page_403_is_retried_but_is_not_an_outage() {
    let (_e, site, r) = login_case("login_get_403", Site::new(default_pages()).fail("/login", 99, Fail::Status(403, None)), cfg(&[]), Some(0), &ALL).await;
    assert_eq!(r.status, RunStatus::Error);
    assert_eq!(site.login_pages(), 3, "the login retries every non-login error, 4xx included");
}

#[tokio::test(start_paused = true)]
async fn golden_special_characters_in_the_form_body() {
    let pw = "p@ss w0rd!~é&=+*'()#%/ ř";
    let (_e, site, _r) = login_case(
        "password_special",
        Site::new(default_pages()),
        cfg(&[("BAKALARI_PASSWORD", pw), ("BAKALARI_USERNAME", "Ž user@x.cz")]),
        Some(0),
        &ALL,
    )
    .await;
    assert_eq!(
        site.calls()[1].body.as_deref(),
        Some("username=%C5%BD+user%40x.cz&password=p%40ss+w0rd%21%7E%C3%A9%26%3D%2B*%27%28%29%23%25%2F+%C5%99&__RequestVerificationToken=tok")
    );
}

#[tokio::test(start_paused = true)]
async fn golden_password_with_leading_and_trailing_spaces_is_sent_as_it_is() {
    // Node reads process.env.BAKALARI_PASSWORD untouched; Config trims every value.
    let (_e, site, _r) = login_case("password_spaces", Site::new(default_pages()), cfg(&[("BAKALARI_PASSWORD", "  pad pw  ")]), Some(0), &ALL).await;
    assert_eq!(
        site.calls()[1].body.as_deref(),
        Some("username=syntheticky-uzivatel&password=++pad+pw++&__RequestVerificationToken=tok")
    );
}

#[tokio::test(start_paused = true)]
async fn golden_user_agent_of_the_config_is_sent_everywhere() {
    let ua = "LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)";
    let (_e, site, _r) = login_case("ua_custom", Site::new(default_pages()), cfg(&[("BAKALARI_USER_AGENT", ua)]), Some(0), &ALL).await;
    assert!(site.calls().iter().all(|c| c.header("User-Agent") == Some(ua)));
}

#[tokio::test(start_paused = true)]
async fn golden_missing_or_empty_credentials_are_login_failed_without_a_request() {
    let (e, site, r) = login_case("missing_credentials", Site::new(default_pages()), cfg(&[("BAKALARI_PASSWORD", "")]), Some(0), &["result", "store"]).await;
    assert_eq!(r.status, RunStatus::LoginFailed);
    assert!(site.calls().is_empty(), "no request without credentials");
    assert_eq!(e.writes(), vec![]);
    // JS `!password` is false for "   ": a blank password is a password, and it is sent as it is.
    let (_e, site, _r) = login_case("password_spaces", Site::new(default_pages()), cfg(&[("BAKALARI_PASSWORD", "   ")]), Some(0), &[]).await;
    assert_eq!(site.calls()[1].body.as_deref(), Some("username=syntheticky-uzivatel&password=+++&__RequestVerificationToken=tok"));
}

#[tokio::test(start_paused = true)]
async fn golden_session_expires_mid_run_one_relogin_then_ok() {
    let e = env(initial_store(true)).await;
    let mut pages = default_pages();
    for k in ["Actual/Teacher/T1", "Next/Teacher/T1", "Actual/Room/R1", "Next/Room/R1"] {
        let html = match &pages[k] {
            Body::Html(h) => h.clone(),
            Body::FormUntilLogins(h, _) => h.clone(),
        };
        pages.insert(k.to_string(), Body::FormUntilLogins(html, 2));
    }
    let site = Site::new(pages).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("expiry_ok", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(site.posts(), 2, "exactly one re-login");
    assert_eq!(site.login_pages(), 2);
    assert_eq!(r.status, RunStatus::Ok);
    assert_eq!(r.stats.empty_guarded, 0);
}

#[tokio::test(start_paused = true)]
async fn golden_login_form_after_the_relogin_is_partial_and_the_server_is_not_hit_per_page() {
    let e = env(initial_store(true)).await;
    let mut pages = default_pages();
    for k in SIX {
        set_page(&mut pages, k, LOGIN_FORM.to_string());
    }
    let site = Site::new(pages).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("expiry_still_form", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(site.posts(), 2, "one re-login per run, not one per page");
    assert_eq!(r.stats.empty_guarded, 0);
}

#[tokio::test(start_paused = true)]
async fn golden_failed_relogin_stops_the_rest_of_the_run() {
    for (relogin, name, posts, login_pages, text) in [
        (Mode::Wrong, "expiry_relogin_wrong_password", 2usize, 2usize, "login rejected"),
        (Mode::Network, "expiry_relogin_network", 1, 2, "ECONNRESET"),
    ] {
        let e = env(initial_store(true)).await;
        let mut pages = default_pages();
        for k in SIX {
            set_page(&mut pages, k, LOGIN_FORM.to_string());
        }
        let site = Site::new(pages).relogin(relogin).arc();
        let r = e.run(&site, MON, Some(0)).await;
        check(name, 0, &e, &site, &r, &["result", "store"]);
        assert_eq!(site.posts(), posts, "{name}");
        assert_eq!(site.login_pages(), login_pages, "{name}");
        let form_requests = site.calls().iter().filter(|c| SIX.iter().any(|k| c.path == tp(k))).count();
        assert!((1..=3).contains(&form_requests), "{name}: {form_requests} requests behind the lost session");
        assert!(r.error.as_deref().unwrap_or("").contains("session lost"));
        assert!(r.error.as_deref().unwrap_or("").contains(text));
        // the lost session is not carried over: the next run is a normal one
        let healthy = Site::new(default_pages()).arc();
        let next = e.run(&healthy, "2026-11-09T05:15:00Z", Some(0)).await;
        assert_eq!(next.status, RunStatus::Ok, "{name}");
        assert_eq!(next.stats.error_count, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn golden_session_lost_right_after_the_login() {
    for (relogin, name) in [(Mode::Wrong, "expiry_at_once_wrong_password"), (Mode::Network, "expiry_at_once_network")] {
        let e = env(initial_store(true)).await;
        let pages: Pages = default_pages().keys().map(|k| (k.clone(), Body::Html(LOGIN_FORM.to_string()))).collect();
        let site = Site::new(pages).relogin(relogin).arc();
        let r = e.run(&site, MON, Some(0)).await;
        check(name, 0, &e, &site, &r, &["result", "store"]);
        assert!(site.posts() <= 2);
        assert_eq!(site.login_pages(), 2);
        assert_eq!(e.writes(), vec![]);
    }
}

// ================================================================ golden: retry delays

#[tokio::test(start_paused = true)]
async fn golden_retry_after_and_backoff_delays() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages())
        .fail("/Timetable/Public/Actual/Class/ZL", 1, Fail::Status(429, Some("5")))
        .fail(&tp("Actual/Teacher/T1"), 2, Fail::Status(429, Some("120")))
        .fail(&tp("Next/Teacher/T1"), 2, Fail::Status(503, Some("0")))
        .fail(&tp("Actual/Room/R1"), 2, Fail::Status(503, Some("Wed, 21 Oct 2026 07:28:00 GMT")))
        .fail(&tp("Next/Room/R1"), 2, Fail::Status(503, Some("1.5")))
        .fail(&tp("Actual/Room/R2"), 1, Fail::Status(503, Some("-3")))
        .fail(&tp("Next/Room/R2"), 1, Fail::Status(503, Some(" 3 ")))
        .arc();
    let r = e.run(&site, MON, None).await;
    check("delay_429", 0, &e, &site, &r, &["result", "store", "delays"]);
    // sorted: [1000,1000,1000,1500,2000,2000,2000,3000,5000,30000,30000]
}

#[tokio::test(start_paused = true)]
async fn golden_login_is_not_repeated_for_every_page() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).arc();
    e.run(&site, MON, Some(0)).await;
    assert_eq!(site.posts(), 1);
    assert_eq!(site.login_pages(), 1);
}

#[tokio::test(start_paused = true)]
async fn vercel_doubles_the_base_retry_delay() {
    // backend/prefetch.js: DEFAULT_RETRY_DELAY_MS = process.env.VERCEL ? 2000 : 1000
    let e = env_with(cfg(&[("VERCEL", "1")]), initial_store(true), false).await;
    let site = Site::new(default_pages()).fail("/Timetable/Public/Actual/Class/ZL", 2, Fail::Status(503, None)).arc();
    let r = e.run(&site, MON, None).await;
    assert_eq!(r.status, RunStatus::Ok);
    assert_eq!(retry_gaps(&site), vec![2000, 4000]);
}

#[tokio::test(start_paused = true)]
async fn timeouts_and_connection_errors_are_retried_three_times_and_are_network_outages() {
    for message in ["timeout of 60000ms exceeded", "connect ECONNREFUSED 127.0.0.1:443", "getaddrinfo ENOTFOUND mot-spsd.bakalari.cz", "read ETIMEDOUT", "getaddrinfo EAI_AGAIN x", "socket hang up ECONNRESET"] {
        // on the login page
        let e = env(initial_store(true)).await;
        let site = Site::new(default_pages()).fail("/login", 99, Fail::Net(Box::leak(message.to_string().into_boxed_str()))).arc();
        let r = e.run(&site, MON, None).await;
        assert_eq!(r.status, RunStatus::Network, "{message}");
        assert_eq!(site.login_pages(), 3, "{message}");
        assert_eq!(retry_gaps(&site), vec![1000, 2000], "{message}");
        assert!(r.error.as_deref().unwrap_or("").starts_with("Bakalari login failed after 3 attempts: "), "{message}: {:?}", r.error);
        // on the definitions page
        let e = env(initial_store(true)).await;
        let site = Site::new(default_pages()).fail("/Timetable/Public/Actual/Class/ZL", 99, Fail::Net(Box::leak(message.to_string().into_boxed_str()))).arc();
        let r = e.run(&site, MON, None).await;
        assert_eq!(r.status, RunStatus::Network, "{message}");
        assert_eq!(site.count("GET", "/Class/ZL"), 3, "{message}");
        assert_eq!(retry_gaps(&site), vec![1000, 2000], "{message}");
        assert_eq!(e.writes(), vec![]);
    }
}

#[tokio::test(start_paused = true)]
async fn every_request_carries_the_60_second_timeout_and_the_node_headers() {
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).arc();
    e.run(&site, MON, Some(0)).await;
    let calls = site.calls();
    assert!(calls.len() > 8);
    for c in &calls {
        assert_eq!(c.timeout_ms, Some(60_000), "{} {}", c.method, c.url);
        assert!(c.header("User-Agent").unwrap_or("").starts_with("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"));
        assert_eq!(c.header("Accept"), Some("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"));
        assert_eq!(c.header("Accept-Language"), Some("cs,en;q=0.9"));
        assert_eq!(c.header("Connection"), Some("close"));
    }
    assert_eq!((calls[0].method.as_str(), calls[0].url.as_str()), ("GET", "https://mot-spsd.bakalari.cz/login"));
    assert_eq!((calls[1].method.as_str(), calls[1].url.as_str()), ("POST", "https://mot-spsd.bakalari.cz/login"));
    assert_eq!(calls[1].header("Content-Type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(calls[1].header("Cookie"), Some("pre=1"));
    assert_eq!(calls[0].header("Cookie"), None);
    assert_eq!(calls[2].url, "https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL");
    assert!(calls.iter().skip(2).all(|c| c.method == "GET" && c.header("Cookie") == Some("pre=1; BakaAuth=c2Vzc2lvbg==")));
}

// ================================================================ redirects

#[tokio::test(start_paused = true)]
async fn same_host_redirects_keep_the_cookie_and_other_hosts_never_get_it() {
    let hook: Hook = Box::new(|call, _site| {
        if call.url.starts_with("https://other.example") {
            return Some(Ok(resp(200, &[], "<html>other</html>")));
        }
        if call.url.contains("hop=1") {
            return Some(Ok(resp(301, &[("location", "https://other.example/stolen")], "")));
        }
        if call.path == "/Timetable/Public/Actual/Teacher/T1" && call.method == "GET" {
            return Some(Ok(resp(302, &[("location", "/Timetable/Public/Actual/Teacher/T1?hop=1")], "")));
        }
        None
    });
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).hook(hook).arc();
    e.run(&site, MON, Some(0)).await;
    let calls = site.calls();
    let hop = calls.iter().find(|c| c.url.ends_with("hop=1")).expect("redirect followed");
    assert_eq!(hop.header("Cookie"), Some("pre=1; BakaAuth=c2Vzc2lvbg=="), "same host: cookie kept");
    let other = calls.iter().find(|c| c.url.starts_with("https://other.example")).expect("second redirect followed");
    assert_eq!(other.header("Cookie"), None, "the session cookie must not go to another host");
    assert_eq!(other.header("Authorization"), None);
}

#[tokio::test(start_paused = true)]
async fn redirect_to_the_login_page_is_an_expired_session_and_gives_up_after_one_relogin() {
    let hook: Hook = Box::new(|call, _site| {
        if call.method == "GET" && call.path == "/Timetable/Public/Actual/Teacher/T1" {
            return Some(Ok(resp(302, &[("location", "/login?ReturnUrl=%2F")], "")));
        }
        None
    });
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).hook(hook).arc();
    let r = e.run(&site, MON, Some(0)).await;
    assert_eq!(site.posts(), 2, "one re-login, not more");
    assert_eq!(r.stats.error_count, 1);
    assert_eq!(r.status, RunStatus::Partial, "1 of 8");
    assert!(r.error.as_deref().unwrap_or("").contains("Bakalari returned the login page for Teacher/T1/Actual - session not accepted"), "{:?}", r.error);
    assert!(e.doc("timetables/Teacher_T1_Actual").is_null());
}

#[tokio::test(start_paused = true)]
async fn redirect_loops_are_cut_after_five_hops() {
    let hook: Hook = Box::new(|call, _site| {
        if call.method == "GET" && call.path == "/Timetable/Public/Actual/Room/R2" {
            return Some(Ok(resp(302, &[("location", "/Timetable/Public/Actual/Room/R2")], "")));
        }
        None
    });
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).hook(hook).arc();
    let r = e.run(&site, MON, Some(0)).await;
    assert_eq!(r.stats.error_count, 1);
    // axios: "Maximum number of redirects exceeded" (retryable like any error without response): 3 attempts of 6 requests
    assert_eq!(site.count("GET", "/Actual/Room/R2"), 18);
}

#[tokio::test(start_paused = true)]
async fn golden_every_kind_of_change_in_one_document() {
    let base = {
        let mut v = perm();
        v.push(l(2, 2, "Programování", "Ing. Jana Cvičná", "A102").group("sk1 - 1. skupina"));
        v.push(l(3, 1, "Dějepis", "Mgr. Hana Náčrtová", "A101"));
        v
    };
    let mut store = initial_store(true);
    let perm_data = get(&store, "timetables/Class_C1_Permanent")["data"].clone();
    put(&mut store, "timetables/Class_C1_Actual", stored_doc("Class", "C1", "Actual", &base, Some(W46), true, Some(&perm_data)));
    let e = env(store).await;
    let p = perm();
    let now_lessons = vec![
        p[0].clone().subject("Fyzika").info("Změna předmětu (syntetická)"),
        p[2].clone().room("A110").info("Změna místnosti (syntetická)"),
        l(2, 1, "Chemie", "Lee Sample", "A103"),
        l(2, 2, "Programování", "Mgr. Petr Novák", "A102").group("sk1 - 1. skupina").info("Suplování (syntetické)"),
        l(3, 1, "Dějepis", "Mgr. Hana Náčrtová", "A101").kind("absent").info("Absence (syntetická)"),
    ];
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some(W46), &now_lessons, &[]));
    let site = Site::new(pages).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("many_changes", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(r.stats.changes_detected, 6);
}

#[tokio::test(start_paused = true)]
async fn golden_options_without_a_value_attribute_use_their_text_as_the_id() {
    // cheerio: `$(option).attr('value')` is the option's text when there is no value attribute.
    let definitions = r#"<html><body>
<select id="selectedClass"><option>NoValue Class</option><option value="C1">1.A</option></select>
<select id="selectedTeacher"><option value="T1">Cvičná Jana</option><option>NoAttr Jana</option><option value="  ">Blank Value</option><option value=" T9 ">Padded Id</option></select>
<select id="selectedRoom"><option value="R1">A101</option><option value="R2">  A102  </option></select>
</body></html>"#;
    let e = env(initial_store(true)).await;
    let site = Site::new(default_pages()).definitions(definitions).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("teacher_no_value", 0, &e, &site, &r, &["result", "store"]);
}

// ================================================================ golden: permanent schedules

#[tokio::test(start_paused = true)]
async fn golden_changed_permanent_schedule_is_downloaded_again_on_the_first_run_of_the_day() {
    let mut store = initial_store(true);
    put(&mut store, "system/permanentRefresh", json!({"date": "2026-11-08", "checkedAt": "2026-11-08T00:05:00.000Z", "pending": []}));
    put(&mut store, "timetables/Class_C1_Next", stored_doc("Class", "C1", "Next", &perm(), Some(W46), true, None));
    let e = env(store).await;
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some(W46), &new_perm(), &[]));
    set_page(&mut pages, "Next/Class/C1", page(Some(W47), &new_perm(), &[]));
    set_page(&mut pages, "Permanent/Class/C1", page(None, &new_perm(), &[]));
    let permanent_calls = |s: &Site| s.calls().iter().filter(|c| c.path.contains("/Public/Permanent/")).count();
    for (i, (now, expected_permanent)) in [("2026-11-09T05:00:00Z", 4usize), ("2026-11-09T12:00:00Z", 0), ("2026-11-09T23:10:00Z", 4)].into_iter().enumerate() {
        let site = Site::new(pages.clone()).arc();
        let r = e.run(&site, now, Some(0)).await;
        check("perm_changed", i, &e, &site, &r, &ALL);
        assert_eq!(permanent_calls(&site), expected_permanent, "run {i}");
    }
    assert_eq!(e.doc("system/permanentRefresh")["date"], json!("2026-11-10"), "23:10 UTC is the next day in Prague");
}

#[tokio::test(start_paused = true)]
async fn golden_failed_permanent_schedule_is_retried_in_the_next_run_only() {
    let mut store = initial_store(true);
    put(&mut store, "system/permanentRefresh", json!({"date": "2026-11-08", "pending": []}));
    let e = env(store).await;
    let first = Site::new(default_pages()).fail(&tp("Permanent/Teacher/T1"), 3, Fail::Status(503, None)).arc();
    let r1 = e.run(&first, MON, Some(0)).await;
    check("perm_retry", 0, &e, &first, &r1, &ALL);
    assert_eq!(e.doc("system/permanentRefresh")["pending"], json!(["Teacher_T1_Permanent"]));
    assert_eq!(e.doc("system/permanentRefresh")["checkedAt"], json!("2026-11-09T05:00:00.000Z"));
    let second = Site::new(default_pages()).arc();
    let r2 = e.run(&second, "2026-11-09T05:15:00Z", Some(0)).await;
    check("perm_retry", 1, &e, &second, &r2, &ALL);
    let permanent: Vec<String> = second.calls().iter().filter(|c| c.path.contains("/Permanent/")).map(|c| c.path.clone()).collect();
    assert_eq!(permanent, vec![tp("Permanent/Teacher/T1")]);
    assert_eq!(e.doc("system/permanentRefresh")["pending"], json!([]));
}

// ================================================================ stored snapshots of an odd shape

fn strip_lessons(doc: &Value, keep: Option<&[&str]>, drop: &[&str]) -> Value {
    let mut out = doc.clone();
    if let Some(items) = out["data"].as_array_mut() {
        for item in items {
            if let Some(map) = item.as_object_mut() {
                if let Some(keep) = keep {
                    map.retain(|k, _| keep.contains(&k.as_str()));
                }
                for d in drop {
                    map.remove(*d);
                }
            }
        }
    }
    out
}

/// What the JS run does for the legacy snapshots: `(change document ids, types)`.
fn node_changes(name: &str) -> Vec<String> {
    let mut v: Vec<String> = grun(name, 0)["hashes"].as_object().expect("hashes").keys().filter(|p| p.starts_with("changes/")).cloned().collect();
    v.sort();
    v
}

#[tokio::test(start_paused = true)]
async fn legacy_snapshot_with_only_the_old_fields_still_gets_its_substitution_reported() {
    // Stored lessons from an older version: day, hour, subject, teacher, room only.
    // JS keeps the raw array and compares by those fields -> the real substitution is reported (1 change).
    // The missing fields must not make the snapshot unreadable (and the substitution silently lost).
    let mut store = initial_store(true);
    for key in ["timetables/Class_C1_Actual", "timetables/Class_C1_Next"] {
        let doc = strip_lessons(get(&store, key), Some(&["day", "hour", "subject", "teacher", "room"]), &[]);
        put(&mut store, key, doc);
    }
    let e = env(store).await;
    let site = Site::new(default_pages()).arc();
    let r = e.run(&site, MON, Some(0)).await;
    assert_eq!(node_changes("legacy_shape").len(), 1, "Node reports the substitution");
    assert_eq!(e.change_paths(), node_changes("legacy_shape").iter().map(|p| p.to_string()).collect::<Vec<_>>(), "change documents (ids included) as in Node");
    check("legacy_shape", 0, &e, &site, &r, &["result", "store"]);
}

#[tokio::test(start_paused = true)]
async fn legacy_snapshot_without_day_name_is_still_compared() {
    let mut store = initial_store(true);
    for key in ["timetables/Class_C1_Actual", "timetables/Class_C1_Next"] {
        let doc = strip_lessons(get(&store, key), None, &["dayName"]);
        put(&mut store, key, doc);
    }
    let e = env(store).await;
    let site = Site::new(default_pages()).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("legacy_shape_nodayname", 0, &e, &site, &r, &["result", "store"]);
}

#[tokio::test(start_paused = true)]
async fn legacy_snapshot_that_does_not_parse_still_protects_against_an_empty_page() {
    // Node: an old-shaped (but non-empty) snapshot is `previous`, so an empty page does not replace it; it must
    // not count as "absent", or the glitch would overwrite the stored lessons with an empty list.
    let mut store = initial_store(true);
    let doc = strip_lessons(&stored_doc("Room", "R1", "Actual", &a45()[..1], Some(W46), true, None), None, &["dayName"]);
    put(&mut store, "timetables/Room_R1_Actual", doc);
    let e = env(store).await;
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Room/R1", page(Some(W46), &[], &[]));
    let site = Site::new(pages).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("legacy_shape_empty_page", 0, &e, &site, &r, &["result", "store"]);
    assert_eq!(e.doc("timetables/Room_R1_Actual")["lessonCount"], json!(1), "the old lesson must survive an empty page");
}

#[tokio::test(start_paused = true)]
async fn golden_snapshot_without_last_update_gets_another_change_id() {
    let mut store = initial_store(true);
    let perm_data = get(&store, "timetables/Class_C1_Permanent")["data"].clone();
    let mut doc = stored_doc("Class", "C1", "Actual", &n46_old(), Some(W46), true, Some(&perm_data));
    doc.as_object_mut().expect("doc").remove("lastUpdate");
    put(&mut store, "timetables/Class_C1_Actual", doc);
    let e = env(store).await;
    let site = Site::new(default_pages()).arc();
    let r = e.run(&site, MON, Some(0)).await;
    check("legacy_no_lastupdate", 0, &e, &site, &r, &["result", "store"]);
}

#[tokio::test(start_paused = true)]
async fn unreadable_permanent_snapshot_must_not_make_the_cancelled_lessons_vanish() {
    // The stored permanent schedule of the class has an older shape. Node keeps the raw lessons and re-adds the
    // cancelled ones to this week's page: the snapshot keeps its struck-through lesson. Treating the permanent
    // schedule as absent would make the cancelled lesson silently disappear from the stored timetable and from
    // the changes board until the permanent schedule is re-downloaded.
    let mut store = cancelled_monday_store();
    let perm = get(&store, "timetables/Class_C1_Permanent").clone();
    put(&mut store, "timetables/Class_C1_Permanent", strip_lessons(&perm, None, &["dayName"]));
    let e = env(store).await;
    let cancelled: Vec<L> = n46_old().into_iter().filter(|x| !(x.day == 0 && x.hour == 1)).collect();
    let mut pages = default_pages();
    set_page(&mut pages, "Actual/Class/C1", page(Some(W46), &cancelled, &[]));
    let site = Site::new(pages).arc();
    let r = e.run(&site, MON, Some(0)).await;
    let types: Vec<String> = e
        .change_paths()
        .iter()
        .flat_map(|p| e.doc(p)["changes"].as_array().cloned().unwrap_or_default())
        .map(|c| c["type"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(types.is_empty(), "false notifications: {types:?}");
    check("perm_unreadable", 0, &e, &site, &r, &["result", "store"]);
}

// ================================================================ the run result and its pure parts

#[test]
fn run_status_boundaries_are_those_of_the_js() {
    let stats = |total, errors, empty| RunStats { total_requests: total, error_count: errors, empty_guarded: empty, ..RunStats::default() };
    let net = PrefetchError { message: "x".into(), code: None, status: Some(503), retry_after: None, cause: None };
    assert_eq!(prefetch::run_status(&stats(220, 0, 0), None), RunStatus::Ok);
    assert_eq!(prefetch::run_status(&stats(220, 3, 2), None), RunStatus::Ok);
    assert_eq!(prefetch::run_status(&stats(220, 22, 0), None), RunStatus::Ok, "exactly 10 %");
    assert_eq!(prefetch::run_status(&stats(220, 20, 3), None), RunStatus::Partial);
    assert_eq!(prefetch::run_status(&stats(9, 7, 0), None), RunStatus::Partial);
    assert_eq!(prefetch::run_status(&stats(7, 0, 4), None), RunStatus::Partial, "kept snapshots are not fresh data");
    assert_eq!(prefetch::run_status(&stats(9, 9, 0), Some(&net)), RunStatus::Network);
    assert_eq!(prefetch::run_status(&stats(9, 9, 0), None), RunStatus::Error);
    assert_eq!(prefetch::run_status(&stats(0, 0, 0), None), RunStatus::Ok);
    assert_eq!(prefetch::run_status(&stats(10, 1, 0), None), RunStatus::Ok, "1 of 10 is exactly 10 %");
    assert_eq!(prefetch::run_status(&stats(10, 1, 1), None), RunStatus::Partial);
}

#[test]
fn classify_error_follows_the_js() {
    let e = |code: Option<&str>, status: Option<u16>, cause: Option<PrefetchError>| PrefetchError {
        message: "x".into(),
        code: code.map(String::from),
        status,
        retry_after: None,
        cause: cause.map(Box::new),
    };
    assert_eq!(prefetch::classify_error(Some(&e(Some("BAKALARI_LOGIN_FAILED"), None, None))), RunStatus::LoginFailed);
    assert_eq!(prefetch::classify_error(Some(&e(Some("ECONNRESET"), None, None))), RunStatus::Network);
    assert_eq!(prefetch::classify_error(Some(&e(None, None, Some(e(Some("ENOTFOUND"), None, None))))), RunStatus::Network);
    assert_eq!(prefetch::classify_error(Some(&e(None, Some(502), None))), RunStatus::Network);
    assert_eq!(prefetch::classify_error(Some(&e(None, Some(429), None))), RunStatus::Network);
    assert_eq!(prefetch::classify_error(Some(&e(None, Some(404), None))), RunStatus::Error);
    assert_eq!(prefetch::classify_error(Some(&e(Some("ERR_BAD_REQUEST"), Some(403), None))), RunStatus::Error);
    assert_eq!(prefetch::classify_error(None), RunStatus::Error);
}

#[test]
fn concurrency_setting_is_parsed_like_parse_int_or_default() {
    // JS: parseInt(process.env.PREFETCH_CONCURRENCY, 10) || 3
    let mut wrong = Vec::new();
    for (value, expected) in [("2", 2usize), (" 5 ", 5), ("4.9", 4), ("3abc", 3), ("7x", 7), ("0", 3), ("abc", 3), ("", 3), ("12", 12), ("2e1", 2), ("+4", 4)] {
        let got = prefetch::concurrent_requests(&cfg(&[("PREFETCH_CONCURRENCY", value)]));
        if got != expected {
            wrong.push(format!("PREFETCH_CONCURRENCY={value:?}: Node {expected}, Rust {got}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("; "));
    assert_eq!(prefetch::concurrent_requests(&cfg(&[])), 3);
}

// ================================================================ concurrency and overlapping runs

fn school(classes: usize, teachers: usize, rooms: usize) -> (String, Pages) {
    let mut definitions = String::from("<html><body><select id=\"selectedClass\">");
    for i in 1..=classes {
        definitions.push_str(&format!("<option value=\"C{i}\">{i}.A</option>"));
    }
    definitions.push_str("</select><select id=\"selectedTeacher\">");
    for i in 1..=teachers {
        definitions.push_str(&format!("<option value=\"T{i}\">Učitel {i}</option>"));
    }
    definitions.push_str("</select><select id=\"selectedRoom\">");
    for i in 1..=rooms {
        definitions.push_str(&format!("<option value=\"R{i}\">A{i:03}</option>"));
    }
    definitions.push_str("</select></body></html>");
    let mut pages = Pages::new();
    let mut ids: Vec<(&str, String)> = Vec::new();
    ids.extend((1..=classes).map(|i| ("Class", format!("C{i}"))));
    ids.extend((1..=teachers).map(|i| ("Teacher", format!("T{i}"))));
    ids.extend((1..=rooms).map(|i| ("Room", format!("R{i}"))));
    for (kind, id) in ids {
        let lessons = vec![l(0, 1, "Matematika", "Ing. Jana Cvičná", "A101"), l(1, 2, "Fyzika", &format!("Učitel {id}"), "A102")];
        pages.insert(format!("Actual/{kind}/{id}"), Body::Html(page(Some(W46), &lessons, &[])));
        pages.insert(format!("Next/{kind}/{id}"), Body::Html(page(Some(W47), &lessons, &[])));
        pages.insert(format!("Permanent/{kind}/{id}"), Body::Html(page(None, &lessons, &[])));
    }
    (definitions, pages)
}

#[tokio::test(start_paused = true)]
async fn never_more_than_three_requests_in_flight_and_three_are_used() {
    let (definitions, pages) = school(7, 5, 6);
    let e = env(vec![]).await;
    let site = Site::new(pages).definitions(&definitions).latency(5).arc();
    let r = e.run(&site, MON, Some(0)).await;
    assert_eq!(r.status, RunStatus::Ok);
    assert_eq!(r.stats.total_requests, 18 * 3);
    let max = site.max_in_flight.load(Ordering::SeqCst);
    assert!(max <= 3, "{max} requests in flight");
    assert_eq!(max, 3, "the default is 3 parallel requests");
    assert_eq!(site.posts(), 1);
}

#[tokio::test(start_paused = true)]
async fn prefetch_concurrency_setting_limits_the_requests_in_flight() {
    for n in [1usize, 2, 5] {
        let (definitions, pages) = school(7, 5, 6);
        let e = env_with(cfg(&[("PREFETCH_CONCURRENCY", &n.to_string())]), vec![], false).await;
        let site = Site::new(pages).definitions(&definitions).latency(5).arc();
        let r = e.run(&site, MON, Some(0)).await;
        assert_eq!(r.status, RunStatus::Ok);
        let max = site.max_in_flight.load(Ordering::SeqCst);
        assert_eq!(max, n, "PREFETCH_CONCURRENCY={n}");
    }
}

#[tokio::test(start_paused = true)]
async fn failed_class_pages_are_downloaded_again_by_the_task_step() {
    // C2: the Next page fails in the group step; JS stores a class's pages only when both downloaded,
    // so the task step fetches C2 Actual a second time.
    let (definitions, pages) = school(2, 1, 1);
    let e = env(vec![]).await;
    let site = Site::new(pages).definitions(&definitions).fail(&tp("Next/Class/C2"), 3, Fail::Status(404, None)).arc();
    let r = e.run(&site, MON, Some(0)).await;
    assert_eq!(site.count("GET", "/Actual/Class/C1"), 1);
    assert_eq!(site.count("GET", "/Actual/Class/C2"), 2);
    assert_eq!(site.count("GET", "/Next/Class/C2"), 2, "failed in the group step, fetched again (now ok) by the task");
    assert_eq!(r.status, RunStatus::Ok);
    assert_eq!(e.doc("definitions/current")["classGroups"], json!({}));
}

#[tokio::test(start_paused = true)]
async fn two_overlapping_runs_store_the_same_change_once() {
    let e = env_with(cfg(&[]), initial_store(true), true).await;
    *lock(&e.spy.barrier) = Some((Arc::new(tokio::sync::Barrier::new(2)), 2));
    let a_site = Site::new(default_pages()).latency(1).arc();
    let b_site = Site::new(default_pages()).latency(1).arc();
    let (a, b) = tokio::join!(e.run(&a_site, MON, Some(0)), e.run(&b_site, MON, Some(0)));
    assert_eq!(a.status, RunStatus::Ok, "{:?}", a.error);
    assert_eq!(b.status, RunStatus::Ok, "{:?}", b.error);
    assert_eq!(a.stats.error_count + b.stats.error_count, 0);
    let mut attempts = lock(&e.spy.attempts).clone();
    attempts.sort();
    assert_eq!(attempts, vec!["already exists".to_string(), "stored".to_string()], "both runs tried, the second was refused");
    assert_eq!(e.change_paths().len(), 1, "{:?}", e.change_paths());
    assert_eq!(a.stats.change_docs + b.stats.change_docs, 1, "only the run that created the document counts it");
    let doc = e.doc(&e.change_paths()[0]);
    assert_eq!(doc["sent"], json!(true), "create(), not set(): the sender's flag survives");
    assert_eq!(doc["sentAt"], json!("2026-11-09T05:01:00.000Z"));
    assert_eq!(e.doc("timetables/Class_C1_Actual")["weekStart"], json!(W46), "the refused run still stored its snapshot");
    // the same path as a single run would have written (the id is deterministic)
    let alone = env(initial_store(true)).await;
    alone.run(&Site::new(default_pages()).arc(), MON, Some(0)).await;
    assert_eq!(alone.change_paths(), e.change_paths());
}

#[tokio::test(start_paused = true)]
async fn change_and_snapshot_are_written_atomically() {
    let mut store = initial_store(true);
    let perm_data = get(&store, "timetables/Class_C1_Permanent")["data"].clone();
    put(&mut store, "timetables/Class_C1_Actual", stored_doc("Class", "C1", "Actual", &n46_old(), Some(W46), true, Some(&perm_data)));
    let e = env(store).await;
    *lock(&e.spy.fail_set_once) = Some("timetables/Class_C1_Actual".to_string());
    let before = e.doc("timetables/Class_C1_Actual");
    let first = Site::new(default_pages()).arc();
    let r1 = e.run(&first, MON, Some(0)).await;
    assert_eq!(r1.stats.error_count, 1);
    assert!(e.change_paths().is_empty(), "no change document without its snapshot");
    assert_eq!(e.doc("timetables/Class_C1_Actual"), before);
    let second = Site::new(default_pages()).arc();
    let r2 = e.run(&second, "2026-11-09T05:15:00Z", Some(0)).await;
    assert_eq!(r2.stats.error_count, 0);
    assert_eq!(e.change_paths().len(), 1);
    let types: Vec<Value> = e.doc(&e.change_paths()[0])["changes"].as_array().expect("changes").iter().map(|c| c["type"].clone()).collect();
    assert_eq!(types, vec![json!("substitution")]);
    assert_ne!(e.doc("timetables/Class_C1_Actual"), before);
}

#[tokio::test(start_paused = true)]
async fn unexpected_store_failure_is_error_and_does_not_panic() {
    let e = env(initial_store(true)).await;
    *lock(&e.spy.fail_get_many) = Some(("timetables/".into(), "Firestore unavailable (synthetic)".into()));
    let site = Site::new(default_pages()).arc();
    let r = e.run(&site, MON, Some(0)).await;
    assert_eq!(r.status, RunStatus::Error);
    assert!(!r.success);
    assert!(r.error.as_deref().unwrap_or("").contains("Firestore unavailable"));
}

#[tokio::test(start_paused = true)]
async fn aggregate_failure_is_reported_but_the_run_stays_ok() {
    let e = env(initial_store(true)).await;
    *lock(&e.spy.fail_get_many) = Some(("aggregates/".into(), "aggregates read failed (synthetic)".into()));
    let site = Site::new(default_pages()).arc();
    let r = e.run(&site, MON, Some(0)).await;
    assert_eq!(r.status, RunStatus::Ok);
    assert!(r.aggregates_error.as_deref().unwrap_or("").contains("synthetic"));
    assert!(!e.doc("timetables/Class_C1_Actual").is_null());
    assert_eq!(e.doc("metadata/lastPrefetch")["status"], json!("ok"));
}

// ================================================================ time stamps

#[tokio::test(start_paused = true)]
async fn documents_are_stamped_when_they_are_written_not_when_the_run_started() {
    // JS: lastUpdate / timestamp / generatedAt / checkedAt = new Date() at the moment of the write. A real run takes
    // minutes, so one `now` of the start of the run would stamp the documents minutes too early.
    let clock = Arc::new(FixedClock::new(at(MON)));
    let tick = clock.clone();
    let hook: Hook = Box::new(move |_call, _site| {
        tick.set(tick.now() + chrono::TimeDelta::minutes(1));
        None
    });
    let mut store = initial_store(true);
    put(&mut store, "system/permanentRefresh", json!({"date": "2026-11-08", "pending": []}));
    let e = env(store).await;
    let site = Site::new(default_pages()).hook(hook).arc();
    let mut state = e.state_for(&site);
    state.clock = clock.clone();
    let r = prefetch_all_data(&state, PrefetchOptions { now: None, retry_delay_ms: Some(0) }).await;
    assert_eq!(r.status, RunStatus::Ok);
    let started = "2026-11-09T05:00:00.000Z";
    let last_update = |p: &str| e.doc(p)["lastUpdate"].as_str().unwrap_or("").to_string();
    assert!(last_update("timetables/Room_R2_Next").as_str() > started, "lastUpdate of the last timetable written: {}", last_update("timetables/Room_R2_Next"));
    assert!(last_update("definitions/current").as_str() > started, "definitions are saved after the group step");
    let change = e.doc(&e.change_paths()[0]);
    assert!(change["timestamp"].as_str().unwrap_or("") > started, "{}", change["timestamp"]);
    assert!(e.doc("aggregates/changes_Actual")["generatedAt"].as_str().unwrap_or("") > started);
    assert!(e.doc("system/permanentRefresh")["checkedAt"].as_str().unwrap_or("") > started);
    assert_eq!(e.doc("metadata/lastPrefetch")["timestamp"].as_str().unwrap_or(""), clock.now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
}

// ================================================================ secrets

#[tokio::test(start_paused = true)]
async fn password_cookie_and_form_body_never_leak() {
    const PW: &str = "PW-s3cret-Zp4!";
    const COOKIE: &str = "SESS-cookie-Xy9==";
    let logs = capture_logs();
    let forbidden = [PW, "PW-s3cret-Zp4%21", "PW-s3cret", "SESS-cookie", "BakaAuth", "password=", "__RequestVerificationToken=", "c2Vzc2lvbg"];
    let mut cases: Vec<(&str, Site, Option<u64>)> = vec![
        ("ok", Site::new(default_pages()), Some(0)),
        ("wrong password", Site::new(default_pages()).login(Mode::Wrong), Some(0)),
        ("login 500", Site::new(default_pages()).login_post(resp(500, &[], "")), None),
        ("login network", Site::new(default_pages()).login(Mode::Network), None),
        ("redirect back to login", Site::new(default_pages()).login(Mode::RedirectLogin), Some(0)),
        ("no cookie", Site::new(default_pages()).login(Mode::NoCookie), Some(0)),
    ];
    let mut expired = default_pages();
    for k in SIX {
        set_page(&mut expired, k, LOGIN_FORM.to_string());
    }
    cases.push(("session lost", Site::new(expired.clone()).relogin(Mode::Wrong), Some(0)));
    cases.push(("login form after relogin", Site::new(expired), Some(0)));
    cases.push(("partial 503", Site::new(default_pages()).fail_keys(&SIX, 99, Fail::Status(503, None)), Some(0)));
    cases.push(("definitions 404", Site::new(default_pages()).fail("/Timetable/Public/Actual/Class/ZL", 9, Fail::Status(404, None)), Some(0)));
    cases.push(("definitions login form", Site::new(default_pages()).definitions(LOGIN_FORM), Some(0)));
    for (name, mut site, retry) in cases {
        site.session_cookie = COOKIE.to_string();
        let e = env_with(cfg(&[("BAKALARI_PASSWORD", PW)]), initial_store(true), false).await;
        logs.clear();
        let site = site.arc();
        let r = e.run(&site, MON, retry).await;
        let mut haystack = serde_json::to_string(&r).expect("result");
        haystack.push_str(&serde_json::to_string(&e.docs()).expect("docs"));
        haystack.push_str(&logs.text());
        haystack.push_str(&format!("{r:?}"));
        for secret in forbidden {
            assert!(!haystack.contains(secret), "{name}: {secret:?} leaked into the result, the stored documents or the log");
        }
        // the secret does go where it belongs: the form body and the Cookie header
        if name == "ok" {
            assert!(site.calls()[1].body.as_deref().unwrap_or("").contains("password=PW-s3cret-Zp4%21"));
            assert!(site.calls()[2].header("Cookie").unwrap_or("").contains(COOKIE));
        }
    }
}

// ================================================================ log lines

#[tokio::test(start_paused = true)]
async fn log_lines_of_node_appear_in_the_rust_log() {
    // Same message texts as the console.* calls (PORTING.md): every line Node printed must be in the Rust log.
    for (name, retry, setup) in [("monday", Some(0u64), 0), ("partial_one_404", None, 1), ("login_network", None, 2), ("expiry_ok", Some(0), 3), ("empty_guard", Some(0), 4), ("perm_retry", Some(0), 5)] {
        let logs = capture_logs();
        let e = env(initial_store(true)).await;
        let mut runs: Vec<(Site, &str)> = Vec::new();
        match setup {
            0 => runs.push((Site::new(default_pages()), MON)),
            1 => {
                let mut pages = default_pages();
                pages.remove("Next/Room/R2");
                runs.push((Site::new(pages).fail(&tp("Actual/Teacher/T1"), 1, Fail::Status(503, None)).fail(&tp("Next/Teacher/T1"), 2, Fail::Net("ECONNRESET")), MON));
            }
            2 => runs.push((Site::new(default_pages()).login(Mode::Network), MON)),
            3 => {
                let mut pages = default_pages();
                for k in ["Actual/Teacher/T1", "Next/Teacher/T1", "Actual/Room/R1", "Next/Room/R1"] {
                    let html = match &pages[k] {
                        Body::Html(h) | Body::FormUntilLogins(h, _) => h.clone(),
                    };
                    pages.insert(k.to_string(), Body::FormUntilLogins(html, 2));
                }
                runs.push((Site::new(pages), MON));
            }
            4 => {
                runs.push((Site::new(default_pages()), MON));
                let n = n47();
                let mut pages = default_pages();
                set_page(&mut pages, "Actual/Class/C1", page(Some(W47), &[], &[]));
                set_page(&mut pages, "Next/Class/C1", page(Some(W48), &n, &[]));
                set_page(&mut pages, "Actual/Room/R1", page(Some(W47), &n[..1], &[]));
                set_page(&mut pages, "Next/Room/R1", page(Some(W48), &[], &[0, 1, 2, 3, 4]));
                runs.push((Site::new(pages), "2026-11-16T05:00:00Z"));
            }
            _ => {
                e.ts.store.set("system/permanentRefresh", json!({"date": "2026-11-08", "pending": []})).await.expect("seed");
                runs.push((Site::new(default_pages()).fail(&tp("Permanent/Teacher/T1"), 3, Fail::Status(503, None)), MON));
                runs.push((Site::new(default_pages()), "2026-11-09T05:15:00Z"));
            }
        }
        let last = runs.len() - 1;
        for (i, (site, now)) in runs.into_iter().enumerate() {
            if i == last {
                logs.clear();
            }
            e.run(&site.arc(), now, retry).await;
        }
        let text = logs.text();
        let node_lines: Vec<&str> = golden()[name][golden()[name].as_array().map_or(0, Vec::len) - 1]["logs"].as_array().expect("golden logs").iter().filter_map(Value::as_str).collect();
        let mut missing: Vec<String> = Vec::new();
        for entry in node_lines {
            for line in entry.split('\n').map(str::trim).filter(|x| !x.is_empty()) {
                if !text.contains(line) {
                    missing.push(line.to_string());
                }
            }
        }
        assert!(missing.is_empty(), "{name}: lines Node logged and Rust did not:\n{}\n--- Rust log ---\n{text}", missing.join("\n"));
    }
}

// ================================================================ pure helpers of the module

#[test]
fn parse_set_cookies_follows_the_js() {
    let got = prefetch::parse_set_cookies(Some("BakaAuth=YWJj==; path=/; HttpOnly\nx=1\nbad\n=nojmeno\nx=2\n y = z "));
    assert_eq!(got, vec![("BakaAuth".to_string(), "YWJj==".to_string()), ("x".to_string(), "2".to_string()), ("y".to_string(), "z".to_string())]);
    assert!(prefetch::parse_set_cookies(None).is_empty());
}

#[test]
fn request_config_matches_the_js_defaults() {
    let c = prefetch::request_config(&cfg(&[]), &[("Cookie", "a=b")]);
    assert_eq!(c.timeout_ms, 60_000);
    let names: Vec<&str> = c.headers.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, vec!["User-Agent", "Accept", "Accept-Language", "Connection", "Cookie"]);
    assert!(c.headers[0].1.starts_with("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36"));
}

// ================================================================ the Node run
// @@GOLDEN-BEGIN@@ (generated from the Node run; see the header of this file)
const GOLDEN: &str = r####"{"monday":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]],"logs":["\n🚀 Starting prefetch of all timetable data...","\n📋 Fetching definitions...","🔐 Logging in to Bakalari... (attempt 1/3)","✅ Login successful","\n📦 Extracting groups for each class...","✅ Definitions saved: 1 classes, 1 teachers, 2 rooms, 0 groups","\n📊 Total entities: 4","📊 Maximum possible requests: 12 (3 schedule types per entity)","📊 Parallel requests: 3","📦 Found 4 existing permanent schedules in cache","⏭️  Skipping 4 permanent schedules (not September, checked today)","📦 Preloaded 9 existing snapshots from Firestore","\n📚 Processing 8 timetables with 3 parallel requests...","⏱️  Estimated time: ~1 minutes\n","   📍 Added 1 removed lessons from permanent schedule","[2/8] ✅ Class/1.A/Next (Updated, not compared: week_changed)","[1/8] 🔔 1 changes detected for 1.A (vs. last run's Next of the same week)","[1/8] ✅ Class/1.A/Actual (Updated)","[3/8] ✅ Teacher/Cvičná Jana/Actual (Updated)","[4/8] ✅ Teacher/Cvičná Jana/Next (Updated)","[5/8] ✅ Room/A101/Actual (Updated)","[6/8] ✅ Room/A101/Next (Updated)","⚠️  0 lessons parsed for Room/R2/Actual: 547 bytes, format=embedded, allDaysOff=false, .bk-timetable-row=0, .day-item-hover=0, [data-detail]=0, title=\"\", text=\"const timetableData = {\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"9.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbbrev\":\"út\",\"Date\":\"10.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbb\"","[7/8] ✅ Room/A102/Actual (Updated)","[8/8] ✅ Room/A102/Next (Updated)","📊 Aggregates: 4 of 4 updated","\n============================================================","✅ Prefetch finished (ok) in 0.00 minutes","📊 Success: 8/8","❌ Errors: 0/8","============================================================\n"]}],"monday_twice":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3},{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":0,"writesSkipped":8,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"d806bd0418c6","metadata/lastPrefetch":"1d54028cb523","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"one_change":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3},{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":1,"writesSkipped":7,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":1,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"e6eec26fef43","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","changes/Class_C1_Actual_68ea40b140ecfc64c9a4":"8c494dd5f6ba","definitions/current":"d806bd0418c6","metadata/lastPrefetch":"1d54028cb523","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"ba7d0a701bc6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"rollover":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3},{"result":{"success":true,"status":"ok","totalRequests":12,"successCount":12,"errorCount":0,"timetablesWritten":8,"writesSkipped":4,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":3,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"351abaca4e7c","aggregates/changes_Next":"f0b91d9ba01b","aggregates/freeRooms_Actual":"0d427003aaad","aggregates/freeRooms_Next":"c951f0bfa802","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"5633043f1f78","metadata/lastPrefetch":"168ba975242f","system/permanentRefresh":"dc4ec320d454","timetables/Class_C1_Actual":"4c1fa08e1d1c","timetables/Class_C1_Next":"f0ef027c245c","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"5c4121083d84","timetables/Room_R1_Next":"cdd9e811d345","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"5325696bef7b","timetables/Room_R2_Next":"7b9a3da68f9f","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"5d99dc3ec11b","timetables/Teacher_T1_Next":"7b26aa953f86","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"empty_guard":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"logs":["\n🚀 Starting prefetch of all timetable data...","\n📋 Fetching definitions...","🔐 Logging in to Bakalari... (attempt 1/3)","✅ Login successful","\n📦 Extracting groups for each class...","✅ Definitions saved: 1 classes, 1 teachers, 2 rooms, 0 groups","\n📊 Total entities: 4","📊 Maximum possible requests: 12 (3 schedule types per entity)","📊 Parallel requests: 3","📦 Found 4 existing permanent schedules in cache","⏭️  Skipping 4 permanent schedules (not September, checked today)","📦 Preloaded 9 existing snapshots from Firestore","\n📚 Processing 8 timetables with 3 parallel requests...","⏱️  Estimated time: ~1 minutes\n","   📍 Added 1 removed lessons from permanent schedule","[2/8] ✅ Class/1.A/Next (Updated, not compared: week_changed)","[1/8] 🔔 1 changes detected for 1.A (vs. last run's Next of the same week)","[1/8] ✅ Class/1.A/Actual (Updated)","[3/8] ✅ Teacher/Cvičná Jana/Actual (Updated)","[4/8] ✅ Teacher/Cvičná Jana/Next (Updated)","[5/8] ✅ Room/A101/Actual (Updated)","[6/8] ✅ Room/A101/Next (Updated)","⚠️  0 lessons parsed for Room/R2/Actual: 547 bytes, format=embedded, allDaysOff=false, .bk-timetable-row=0, .day-item-hover=0, [data-detail]=0, title=\"\", text=\"const timetableData = {\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"9.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbbrev\":\"út\",\"Date\":\"10.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbb\"","[7/8] ✅ Room/A102/Actual (Updated)","[8/8] ✅ Room/A102/Next (Updated)","📊 Aggregates: 4 of 4 updated","\n============================================================","✅ Prefetch finished (ok) in 0.00 minutes","📊 Success: 8/8","❌ Errors: 0/8","============================================================\n"]},{"result":{"success":true,"status":"ok","totalRequests":12,"successCount":12,"errorCount":0,"timetablesWritten":3,"writesSkipped":8,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":2,"emptyGuarded":1,"emptyAccepted":0,"aggregatesWritten":3,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"f0b91d9ba01b","aggregates/freeRooms_Actual":"90ff1839d02a","aggregates/freeRooms_Next":"4562246792a0","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"5633043f1f78","metadata/lastPrefetch":"168ba975242f","system/permanentRefresh":"dc4ec320d454","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"f0ef027c245c","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"5c4121083d84","timetables/Room_R1_Next":"307b08d04f04","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"logs":["\n🚀 Starting prefetch of all timetable data...","\n📋 Fetching definitions...","🔐 Logging in to Bakalari... (attempt 1/3)","✅ Login successful","\n📦 Extracting groups for each class...","⚠️  0 lessons parsed for Class/C1/Actual: 548 bytes, format=embedded, allDaysOff=false, .bk-timetable-row=0, .day-item-hover=0, [data-detail]=0, title=\"\", text=\"const timetableData = {\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"16.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbbrev\":\"út\",\"Date\":\"17.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAb\"","✅ Definitions saved: 1 classes, 1 teachers, 2 rooms, 0 groups","\n📊 Total entities: 4","📊 Maximum possible requests: 12 (3 schedule types per entity)","📊 Parallel requests: 3","📦 Found 4 existing permanent schedules in cache","🔄 First run of the day: re-checking the permanent schedules","📦 Preloaded 12 existing snapshots from Firestore","\n📚 Processing 12 timetables with 3 parallel requests...","⏱️  Estimated time: ~1 minutes\n","[1/12] ⏭️  Class/1.A/Permanent (No changes, skipped write)","[2/12] ⏭️  Teacher/Cvičná Jana/Permanent (No changes, skipped write)","[3/12] ⏭️  Room/A101/Permanent (No changes, skipped write)","[4/12] ⏭️  Room/A102/Permanent (No changes, skipped write)","[5/12] 🛡️  Class/1.A/Actual: empty page, keeping the previous snapshot (4 lessons), no changes reported","[6/12] ✅ Class/1.A/Next (Updated, not compared: week_changed)","[7/12] ⏭️  Teacher/Cvičná Jana/Actual (No changes, skipped write)","[8/12] ⏭️  Teacher/Cvičná Jana/Next (No changes, skipped write)","[9/12] ✅ Room/A101/Actual (Updated)","[10/12] ✅ Room/A101/Next (Updated, not compared: week_changed)","[11/12] ⏭️  Room/A102/Actual (No changes, skipped write)","[12/12] ⏭️  Room/A102/Next (No changes, skipped write)","📊 Aggregates: 3 of 4 updated","\n============================================================","✅ Prefetch finished (ok) in 0.00 minutes","📊 Success: 12/12","❌ Errors: 0/12","============================================================\n"]}],"september":[{"result":{"success":true,"status":"ok","totalRequests":12,"successCount":12,"errorCount":0,"timetablesWritten":9,"writesSkipped":2,"changeDocs":1,"changesDetected":5,"comparisonsSkipped":2,"emptyGuarded":1,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"27baa40d1ada","aggregates/changes_Next":"7c865049c4f7","aggregates/freeRooms_Actual":"aa92e61a812d","aggregates/freeRooms_Next":"893390fe4be4","changes/Class_C1_Permanent_86fcad2022766586ee38":"a98f48f26d38","definitions/current":"60f44c6c3d8e","metadata/lastPrefetch":"40ba879a4314","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e260a6d92e3b","timetables/Class_C1_Next":"3310e795c0cf","timetables/Class_C1_Permanent":"b0a7e617e928","timetables/Room_R1_Actual":"dc45ca70f02c","timetables/Room_R1_Next":"5a8e37f9f92f","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0f27de6643b5","timetables/Room_R2_Next":"e5d75b1d7998","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"718af3907b06","timetables/Teacher_T1_Next":"dbe1e6d2d287","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"first_run_ever":[{"result":{"success":true,"status":"ok","totalRequests":12,"successCount":12,"errorCount":0,"timetablesWritten":12,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"cf59190a7e16","system/permanentRefresh":"a618bd9b1d97","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"f1a93174fd18","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"0810ebc02b88","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"052293b771ec","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"ec58417f551c"},"delays":[],"maxInFlight":3}],"no_week_store":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":2,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"restored":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"247d2e0f3480","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_9f59d367a3a6561cad32":"a2735d052267","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"f5ee098a72e9","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3},{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":0,"writesSkipped":8,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"247d2e0f3480","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_9f59d367a3a6561cad32":"a2735d052267","definitions/current":"d806bd0418c6","metadata/lastPrefetch":"1d54028cb523","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"f5ee098a72e9","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"replaced":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"b250e9e29f54","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_4b39748c79a7312dce17":"03691ba021a0","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"1efb85d6cc40","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3},{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":0,"writesSkipped":8,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"b250e9e29f54","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_4b39748c79a7312dce17":"03691ba021a0","definitions/current":"d806bd0418c6","metadata/lastPrefetch":"1d54028cb523","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"1efb85d6cc40","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"partial_503":[{"result":{"success":false,"status":"partial","totalRequests":8,"successCount":2,"errorCount":6,"timetablesWritten":2,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"6 of 8 timetables not refreshed (6 errors, 0 empty pages kept); last error: Request failed with status code 503"},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"e800bfc35d2c","aggregates/freeRooms_Next":"9155b60f5b80","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"2962d082c565","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"3e3240b3d375","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[0,0,0,0,0,0,0,0,0,0,0,0],"maxInFlight":3}],"partial_one_404":[{"result":{"success":false,"status":"partial","totalRequests":8,"successCount":7,"errorCount":1,"timetablesWritten":7,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"1 of 8 timetables not refreshed (1 errors, 0 empty pages kept); last error: Request failed with status code 404"},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"d41d339e27d5","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"416d35904655","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[1000,1000,2000],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]],"logs":["\n🚀 Starting prefetch of all timetable data...","\n📋 Fetching definitions...","🔐 Logging in to Bakalari... (attempt 1/3)","✅ Login successful","\n📦 Extracting groups for each class...","✅ Definitions saved: 1 classes, 1 teachers, 2 rooms, 0 groups","\n📊 Total entities: 4","📊 Maximum possible requests: 12 (3 schedule types per entity)","📊 Parallel requests: 3","📦 Found 4 existing permanent schedules in cache","⏭️  Skipping 4 permanent schedules (not September, checked today)","📦 Preloaded 9 existing snapshots from Firestore","\n📚 Processing 8 timetables with 3 parallel requests...","⏱️  Estimated time: ~1 minutes\n","   📍 Added 1 removed lessons from permanent schedule","[2/8] ✅ Class/1.A/Next (Updated, not compared: week_changed)","[1/8] 🔔 1 changes detected for 1.A (vs. last run's Next of the same week)","[1/8] ✅ Class/1.A/Actual (Updated)","Retry 1/2 for https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1 in 1000 ms: Request failed with status code 503","[3/8] ✅ Teacher/Cvičná Jana/Actual (Updated)","Retry 1/2 for https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1 in 1000 ms: ECONNRESET (synthetic)","[5/8] ✅ Room/A101/Actual (Updated)","[6/8] ✅ Room/A101/Next (Updated)","Retry 2/2 for https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1 in 2000 ms: ECONNRESET (synthetic)","[4/8] ✅ Teacher/Cvičná Jana/Next (Updated)","⚠️  0 lessons parsed for Room/R2/Actual: 547 bytes, format=embedded, allDaysOff=false, .bk-timetable-row=0, .day-item-hover=0, [data-detail]=0, title=\"\", text=\"const timetableData = {\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"9.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbbrev\":\"út\",\"Date\":\"10.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbb\"","[7/8] ✅ Room/A102/Actual (Updated)","Failed to fetch timetable Room/R2/Next: Request failed with status code 404","[8/8] ❌ Room/A102/Next: Request failed with status code 404","📊 Aggregates: 4 of 4 updated","\n============================================================","⚠️  Prefetch finished (partial) in 0.00 minutes","📊 Success: 7/8","❌ Errors: 1/8","============================================================\n"]}],"all_fail":[{"result":{"success":false,"status":"network","totalRequests":1,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Request failed with status code 503"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[0,0],"maxInFlight":1}],"all_fail_but_classes":[{"result":{"success":false,"status":"partial","totalRequests":8,"successCount":2,"errorCount":6,"timetablesWritten":2,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"6 of 8 timetables not refreshed (6 errors, 0 empty pages kept); last error: ECONNRESET (synthetic)"},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"9155b60f5b80","aggregates/freeRooms_Next":"9155b60f5b80","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"2962d082c565","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[0,0,0,0,0,0,0,0,0,0,0,0],"maxInFlight":3}],"classes_fail":[{"result":{"success":false,"status":"network","totalRequests":1,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"ETIMEDOUT (synthetic)"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[0,0],"maxInFlight":1}],"class_next_fails":[{"result":{"success":false,"status":"error","totalRequests":1,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Request failed with status code 404"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1}],"definitions_fail":[{"result":{"success":false,"status":"network","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Request failed with status code 502"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[1000,2000],"maxInFlight":1}],"definitions_404":[{"result":{"success":false,"status":"error","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Request failed with status code 404"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1}],"definitions_login_form":[{"result":{"success":false,"status":"login_failed","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari returned the login page for definitions - session not accepted"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1}],"definitions_empty":[{"result":{"success":false,"status":"guard_no_definitions","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"No definitions fetched - check cookie validity"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1}],"zero_lessons":[{"result":{"success":false,"status":"guard_no_lessons","totalRequests":2,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"No lessons parsed from Bakaláři - timetable not published or page markup changed"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1}],"login_wrong_password":[{"result":{"success":false,"status":"login_failed","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari login rejected: login form returned again (wrong username or password?)"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000]]}],"login_redirect_login":[{"result":{"success":false,"status":"login_failed","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari login rejected: redirected back to /login?error=1"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000]]}],"login_no_cookie":[{"result":{"success":false,"status":"login_failed","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari login rejected: no session cookie in the response"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000]]}],"login_network":[{"result":{"success":false,"status":"network","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari login failed after 3 attempts: ECONNRESET (synthetic)"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[1000,2000],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000]],"logs":["\n🚀 Starting prefetch of all timetable data...","\n📋 Fetching definitions...","🔐 Logging in to Bakalari... (attempt 1/3)","❌ Login attempt 1/3 failed: Connection reset by server","⏳ Waiting 1000ms before retry...","🔐 Logging in to Bakalari... (attempt 2/3)","❌ Login attempt 2/3 failed: Connection reset by server","⏳ Waiting 2000ms before retry...","🔐 Logging in to Bakalari... (attempt 3/3)","❌ Login attempt 3/3 failed: Connection reset by server","Failed to fetch definitions: Bakalari login failed after 3 attempts: ECONNRESET (synthetic)","❌ Prefetch stopped (network): Bakalari login failed after 3 attempts: ECONNRESET (synthetic)"]}],"expiry_ok":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]],"logs":["\n🚀 Starting prefetch of all timetable data...","\n📋 Fetching definitions...","🔐 Logging in to Bakalari... (attempt 1/3)","✅ Login successful","\n📦 Extracting groups for each class...","✅ Definitions saved: 1 classes, 1 teachers, 2 rooms, 0 groups","\n📊 Total entities: 4","📊 Maximum possible requests: 12 (3 schedule types per entity)","📊 Parallel requests: 3","📦 Found 4 existing permanent schedules in cache","⏭️  Skipping 4 permanent schedules (not September, checked today)","📦 Preloaded 9 existing snapshots from Firestore","\n📚 Processing 8 timetables with 3 parallel requests...","⏱️  Estimated time: ~1 minutes\n","   📍 Added 1 removed lessons from permanent schedule","[2/8] ✅ Class/1.A/Next (Updated, not compared: week_changed)","[1/8] 🔔 1 changes detected for 1.A (vs. last run's Next of the same week)","[1/8] ✅ Class/1.A/Actual (Updated)","⚠️  Bakaláři returned the login page mid-run - logging in again (once)","🔐 Logging in to Bakalari... (attempt 1/1)","✅ Login successful","[3/8] ✅ Teacher/Cvičná Jana/Actual (Updated)","[4/8] ✅ Teacher/Cvičná Jana/Next (Updated)","[5/8] ✅ Room/A101/Actual (Updated)","[6/8] ✅ Room/A101/Next (Updated)","⚠️  0 lessons parsed for Room/R2/Actual: 547 bytes, format=embedded, allDaysOff=false, .bk-timetable-row=0, .day-item-hover=0, [data-detail]=0, title=\"\", text=\"const timetableData = {\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"9.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbbrev\":\"út\",\"Date\":\"10.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbb\"","[7/8] ✅ Room/A102/Actual (Updated)","[8/8] ✅ Room/A102/Next (Updated)","📊 Aggregates: 4 of 4 updated","\n============================================================","✅ Prefetch finished (ok) in 0.00 minutes","📊 Success: 8/8","❌ Errors: 0/8","============================================================\n"]}],"expiry_still_form":[{"result":{"success":false,"status":"partial","totalRequests":8,"successCount":2,"errorCount":6,"timetablesWritten":2,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"6 of 8 timetables not refreshed (6 errors, 0 empty pages kept); last error: Bakalari returned the login page for Room/R2/Next - session not accepted"},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"9155b60f5b80","aggregates/freeRooms_Next":"9155b60f5b80","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"2962d082c565","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]]}],"expiry_relogin_wrong_password":[{"result":{"success":false,"status":"partial","totalRequests":8,"successCount":2,"errorCount":6,"timetablesWritten":2,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"6 of 8 timetables not refreshed (6 errors, 0 empty pages kept); last error: Bakalari session lost and the re-login failed (Bakalari login rejected: login form returned again (wrong username or password?)) - Room/R2/Next not downloaded"},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"9155b60f5b80","aggregates/freeRooms_Next":"9155b60f5b80","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"2962d082c565","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000]]}],"expiry_at_once_wrong_password":[{"result":{"success":false,"status":"login_failed","totalRequests":1,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari session lost and the re-login failed (Bakalari login rejected: login form returned again (wrong username or password?)) - Class/C1/Actual not downloaded"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000]]}],"expiry_relogin_network":[{"result":{"success":false,"status":"partial","totalRequests":8,"successCount":2,"errorCount":6,"timetablesWritten":2,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"6 of 8 timetables not refreshed (6 errors, 0 empty pages kept); last error: Bakalari session lost and the re-login failed (Bakalari login failed after 1 attempts: ECONNRESET (synthetic)) - Room/R2/Next not downloaded"},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"9155b60f5b80","aggregates/freeRooms_Next":"9155b60f5b80","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"2962d082c565","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000]]}],"expiry_at_once_network":[{"result":{"success":false,"status":"network","totalRequests":1,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari session lost and the re-login failed (Bakalari login failed after 1 attempts: ECONNRESET (synthetic)) - Class/C1/Actual not downloaded"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000]]}],"delay_login_net":[{"result":{"success":false,"status":"network","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari login failed after 3 attempts: ECONNRESET (synthetic)"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[1000,2000],"maxInFlight":1}],"delay_429":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[1000,1000,1000,1500,2000,2000,2000,3000,5000,30000,30000],"maxInFlight":3}],"delay_vercel":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[1000,2000],"maxInFlight":3}],"login_cookies":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",3,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok%2B%2F%3D%26x",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",4,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",4,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",4,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",4,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",4,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",4,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",4,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",4,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",4,null,60000]]}],"login_get_redirect":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]]}],"login_no_token":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",5,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",6,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",6,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",6,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",6,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",6,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",6,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",6,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",6,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",6,null,60000]]}],"login_post_200_ok":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",7,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",7,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",7,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",7,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",7,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",7,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",7,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",7,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",7,null,60000]]}],"login_post_500":[{"result":{"success":false,"status":"network","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari login failed after 3 attempts: Request failed with status code 500"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[0,0],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000]]}],"login_post_429":[{"result":{"success":false,"status":"network","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari login failed after 3 attempts: Request failed with status code 429"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[7000,7000],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000]]}],"login_get_403":[{"result":{"success":false,"status":"error","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"Bakalari login failed after 3 attempts: Request failed with status code 403"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[0,0],"maxInFlight":1,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["GET","https://mot-spsd.bakalari.cz/login",0,null,60000]]}],"password_special":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=%C5%BD+user%40x.cz&password=p%40ss+w0rd%21%7E%C3%A9%26%3D%2B*%27%28%29%23%25%2F+%C5%99&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]]}],"password_spaces":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=++pad+pw++&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]]}],"ua_custom":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",8,null,60000],["POST","https://mot-spsd.bakalari.cz/login",9,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",10,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",10,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",10,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",10,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",10,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",10,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",10,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",10,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",10,null,60000]]}],"legacy_shape":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"legacy_shape_nodayname":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"legacy_shape_empty_page":[{"result":{"success":false,"status":"partial","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":7,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":1,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"1 of 8 timetables not refreshed (0 errors, 1 empty pages kept)"},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"46276e25a8e4","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"98379a487c7d","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"7998dd24700f","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"legacy_no_lastupdate":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_c3f732836ee01f04d073":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"missing_credentials":[{"result":{"success":false,"status":"login_failed","totalRequests":0,"successCount":0,"errorCount":0,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":0,"error":"BAKALARI_USERNAME and BAKALARI_PASSWORD must be set in environment"},"hashes":{"system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":0,"calls":[]}],"flip":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3},{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":1,"writesSkipped":7,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":1,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"e27a82544dcb","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_006aa254c5f5230c2332":"ccbcac619016","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"d806bd0418c6","metadata/lastPrefetch":"1d54028cb523","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"af2eca0ef248","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3},{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":1,"writesSkipped":7,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":1,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"03c3e8945200","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_006aa254c5f5230c2332":"ccbcac619016","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","changes/Class_C1_Actual_c40cc688ffc6199f6d86":"692d2bd43653","definitions/current":"a0be13f9aa70","metadata/lastPrefetch":"de31f4bb7117","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"50f3fd28c193","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"perm_changed":[{"result":{"success":true,"status":"ok","totalRequests":12,"successCount":12,"errorCount":0,"timetablesWritten":9,"writesSkipped":3,"changeDocs":2,"changesDetected":2,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"73bbbb0fefc4","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_4b39748c79a7312dce17":"ad12e8e4d862","changes/Class_C1_Permanent_95f0064a8cdfed9fdc84":"9556e2b03913","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"cf59190a7e16","system/permanentRefresh":"a618bd9b1d97","timetables/Class_C1_Actual":"b01667884067","timetables/Class_C1_Next":"b948e2cb7684","timetables/Class_C1_Permanent":"0a3ea78f8a4e","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]]},{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":0,"writesSkipped":8,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"73bbbb0fefc4","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_4b39748c79a7312dce17":"ad12e8e4d862","changes/Class_C1_Permanent_95f0064a8cdfed9fdc84":"9556e2b03913","definitions/current":"1f921423cdf2","metadata/lastPrefetch":"2f57984b0e9a","system/permanentRefresh":"a618bd9b1d97","timetables/Class_C1_Actual":"b01667884067","timetables/Class_C1_Next":"b948e2cb7684","timetables/Class_C1_Permanent":"0a3ea78f8a4e","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]]},{"result":{"success":true,"status":"ok","totalRequests":12,"successCount":12,"errorCount":0,"timetablesWritten":0,"writesSkipped":12,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"73bbbb0fefc4","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_4b39748c79a7312dce17":"ad12e8e4d862","changes/Class_C1_Permanent_95f0064a8cdfed9fdc84":"9556e2b03913","definitions/current":"a82353fe47e9","metadata/lastPrefetch":"d9cf6d2119c0","system/permanentRefresh":"e8c1a45fa8ff","timetables/Class_C1_Actual":"b01667884067","timetables/Class_C1_Next":"b948e2cb7684","timetables/Class_C1_Permanent":"0a3ea78f8a4e","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]]}],"perm_retry":[{"result":{"success":true,"status":"ok","totalRequests":12,"successCount":11,"errorCount":1,"timetablesWritten":8,"writesSkipped":3,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"353e818b5e79","system/permanentRefresh":"172d753c1a87","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[0,0],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]],"logs":["\n🚀 Starting prefetch of all timetable data...","\n📋 Fetching definitions...","🔐 Logging in to Bakalari... (attempt 1/3)","✅ Login successful","\n📦 Extracting groups for each class...","✅ Definitions saved: 1 classes, 1 teachers, 2 rooms, 0 groups","\n📊 Total entities: 4","📊 Maximum possible requests: 12 (3 schedule types per entity)","📊 Parallel requests: 3","📦 Found 4 existing permanent schedules in cache","🔄 First run of the day: re-checking the permanent schedules","📦 Preloaded 12 existing snapshots from Firestore","\n📚 Processing 12 timetables with 3 parallel requests...","⏱️  Estimated time: ~1 minutes\n","[1/12] ⏭️  Class/1.A/Permanent (No changes, skipped write)","Retry 1/2 for https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Teacher/T1 in 0 ms: Request failed with status code 503","[3/12] ⏭️  Room/A101/Permanent (No changes, skipped write)","Retry 2/2 for https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Teacher/T1 in 0 ms: Request failed with status code 503","Failed to fetch timetable Teacher/T1/Permanent: Request failed with status code 503","[2/12] ❌ Teacher/Cvičná Jana/Permanent: Request failed with status code 503","[4/12] ⏭️  Room/A102/Permanent (No changes, skipped write)","   📍 Added 1 removed lessons from permanent schedule","[6/12] ✅ Class/1.A/Next (Updated, not compared: week_changed)","[5/12] 🔔 1 changes detected for 1.A (vs. last run's Next of the same week)","[5/12] ✅ Class/1.A/Actual (Updated)","[7/12] ✅ Teacher/Cvičná Jana/Actual (Updated)","[8/12] ✅ Teacher/Cvičná Jana/Next (Updated)","[9/12] ✅ Room/A101/Actual (Updated)","[10/12] ✅ Room/A101/Next (Updated)","⚠️  0 lessons parsed for Room/R2/Actual: 547 bytes, format=embedded, allDaysOff=false, .bk-timetable-row=0, .day-item-hover=0, [data-detail]=0, title=\"\", text=\"const timetableData = {\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"9.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbbrev\":\"út\",\"Date\":\"10.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbb\"","[11/12] ✅ Room/A102/Actual (Updated)","[12/12] ✅ Room/A102/Next (Updated)","📊 Aggregates: 4 of 4 updated","\n============================================================","✅ Prefetch finished (ok) in 0.00 minutes","📊 Success: 11/12","❌ Errors: 1/12","============================================================\n"]},{"result":{"success":true,"status":"ok","totalRequests":9,"successCount":9,"errorCount":0,"timetablesWritten":0,"writesSkipped":9,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":0,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"d806bd0418c6","metadata/lastPrefetch":"f992e6860dfe","system/permanentRefresh":"a618bd9b1d97","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3,"calls":[["GET","https://mot-spsd.bakalari.cz/login",0,null,60000],["POST","https://mot-spsd.bakalari.cz/login",1,"username=syntheticky-uzivatel&password=syntheticke-heslo&__RequestVerificationToken=tok",60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/ZL",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Class/C1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Permanent/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Teacher/T1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R1",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Actual/Room/R2",2,null,60000],["GET","https://mot-spsd.bakalari.cz/Timetable/Public/Next/Room/R2",2,null,60000]],"logs":["\n🚀 Starting prefetch of all timetable data...","\n📋 Fetching definitions...","🔐 Logging in to Bakalari... (attempt 1/3)","✅ Login successful","\n📦 Extracting groups for each class...","✅ Definitions saved: 1 classes, 1 teachers, 2 rooms, 0 groups","\n📊 Total entities: 4","📊 Maximum possible requests: 12 (3 schedule types per entity)","📊 Parallel requests: 3","📦 Found 4 existing permanent schedules in cache","⏭️  Skipping 3 permanent schedules (not September, checked today)","📦 Preloaded 10 existing snapshots from Firestore","\n📚 Processing 9 timetables with 3 parallel requests...","⏱️  Estimated time: ~1 minutes\n","[1/9] ⏭️  Teacher/Cvičná Jana/Permanent (No changes, skipped write)","   📍 Added 1 removed lessons from permanent schedule","[2/9] ⏭️  Class/1.A/Actual (No changes, skipped write)","[3/9] ⏭️  Class/1.A/Next (No changes, skipped write)","[4/9] ⏭️  Teacher/Cvičná Jana/Actual (No changes, skipped write)","[5/9] ⏭️  Teacher/Cvičná Jana/Next (No changes, skipped write)","[6/9] ⏭️  Room/A101/Actual (No changes, skipped write)","[7/9] ⏭️  Room/A101/Next (No changes, skipped write)","⚠️  0 lessons parsed for Room/R2/Actual: 547 bytes, format=embedded, allDaysOff=false, .bk-timetable-row=0, .day-item-hover=0, [data-detail]=0, title=\"\", text=\"const timetableData = {\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"9.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbbrev\":\"út\",\"Date\":\"10.11.\",\"DayOff\":false,\"Hours\":[]},{\"DayAbb\"","[8/9] ⏭️  Room/A102/Actual (No changes, skipped write)","[9/9] ⏭️  Room/A102/Next (No changes, skipped write)","📊 Aggregates: 0 of 4 updated","\n============================================================","✅ Prefetch finished (ok) in 0.00 minutes","📊 Success: 9/9","❌ Errors: 0/9","============================================================\n"]}],"september_order":[{"result":{"success":true,"status":"ok","totalRequests":12,"successCount":12,"errorCount":0,"timetablesWritten":9,"writesSkipped":3,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":2,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"27baa40d1ada","aggregates/changes_Next":"7c865049c4f7","aggregates/freeRooms_Actual":"aa92e61a812d","aggregates/freeRooms_Next":"893390fe4be4","changes/Class_C1_Permanent_95f0064a8cdfed9fdc84":"128e5b491873","definitions/current":"0ff9a343ee1d","metadata/lastPrefetch":"40ba879a4314","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"d2aac86665f0","timetables/Class_C1_Next":"23ffe2829937","timetables/Class_C1_Permanent":"457b9dd5d610","timetables/Room_R1_Actual":"dc45ca70f02c","timetables/Room_R1_Next":"5a8e37f9f92f","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0f27de6643b5","timetables/Room_R2_Next":"e5d75b1d7998","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"718af3907b06","timetables/Teacher_T1_Next":"dbe1e6d2d287","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"noclass_ok":[{"result":{"success":false,"status":"partial","totalRequests":9,"successCount":6,"errorCount":3,"timetablesWritten":6,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"3 of 9 timetables not refreshed (3 errors, 0 empty pages kept); last error: Request failed with status code 404"},"hashes":{"aggregates/changes_Actual":"ae76f604de63","aggregates/changes_Next":"ae76f604de63","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","definitions/current":"fb74e8f2c8c2","metadata/lastPrefetch":"117ae5a31302","system/permanentRefresh":"ba532b1b9a86","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"noclass_503":[{"result":{"success":false,"status":"network","totalRequests":9,"successCount":0,"errorCount":9,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"Request failed with status code 503"},"hashes":{"aggregates/changes_Actual":"ae76f604de63","aggregates/changes_Next":"ae76f604de63","aggregates/freeRooms_Actual":"1ea131edd9be","aggregates/freeRooms_Next":"1ea131edd9be","definitions/current":"fb74e8f2c8c2","metadata/lastPrefetch":"0ab0b8f8522c","system/permanentRefresh":"ba532b1b9a86","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[0,0,0,0,0,0,0,0,0,0,0,0],"maxInFlight":3}],"noclass_404":[{"result":{"success":false,"status":"error","totalRequests":9,"successCount":0,"errorCount":9,"timetablesWritten":0,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":0,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4,"error":"Request failed with status code 404"},"hashes":{"aggregates/changes_Actual":"ae76f604de63","aggregates/changes_Next":"ae76f604de63","aggregates/freeRooms_Actual":"1ea131edd9be","aggregates/freeRooms_Next":"1ea131edd9be","definitions/current":"fb74e8f2c8c2","metadata/lastPrefetch":"e5cf01e10fa8","system/permanentRefresh":"ba532b1b9a86","timetables/Class_C1_Actual":"e78a9147ff81","timetables/Class_C1_Next":"92e03a297310","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"many_changes":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":6,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"f5021681d8c3","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_a98cddc3b83a0c90c17d":"ca0d7c69f8c1","definitions/current":"8a12125b66dd","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"e04b922a2114","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"teacher_no_value":[{"result":{"success":false,"status":"partial","totalRequests":20,"successCount":8,"errorCount":12,"timetablesWritten":8,"writesSkipped":0,"changeDocs":1,"changesDetected":1,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":8,"error":"12 of 20 timetables not refreshed (12 errors, 0 empty pages kept); last error: Request failed with status code 404"},"hashes":{"aggregates/changes_Actual":"c1ba576c8f01","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","changes/Class_C1_Actual_478f3c0533ac15d53c36":"3a2b0db371f6","definitions/current":"e8c7ef98abb3","metadata/lastPrefetch":"0224ca96adcc","system/permanentRefresh":"0d5bca456e22","timetables/Class_C1_Actual":"826f015f4dd6","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"44f1f5a8a53d","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"perm_unreadable":[{"result":{"success":true,"status":"ok","totalRequests":8,"successCount":8,"errorCount":0,"timetablesWritten":8,"writesSkipped":0,"changeDocs":0,"changesDetected":0,"comparisonsSkipped":1,"emptyGuarded":0,"emptyAccepted":0,"aggregatesWritten":4,"duration":0,"definitionsCount":4},"hashes":{"aggregates/changes_Actual":"db56eb548788","aggregates/changes_Next":"021e3a7edc0f","aggregates/freeRooms_Actual":"3d9fc3e3f674","aggregates/freeRooms_Next":"b41fa57c2753","definitions/current":"2c18123ed2b0","metadata/lastPrefetch":"7bedb0607c09","system/permanentRefresh":"1ec0d6f0ff44","timetables/Class_C1_Actual":"33ce414b7dcf","timetables/Class_C1_Next":"d364985441cd","timetables/Class_C1_Permanent":"5171b8359d82","timetables/Room_R1_Actual":"1c068c798fd1","timetables/Room_R1_Next":"ed29510d6ec3","timetables/Room_R1_Permanent":"60a10e2ab27b","timetables/Room_R2_Actual":"0532ba9b90c3","timetables/Room_R2_Next":"33d81cf93b47","timetables/Room_R2_Permanent":"b1ce79ea76dc","timetables/Teacher_T1_Actual":"2323cf23719c","timetables/Teacher_T1_Next":"e04eb9e272ad","timetables/Teacher_T1_Permanent":"915880c482e5"},"delays":[],"maxInFlight":3}],"__headers":[{"User-Agent":"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close"},{"User-Agent":"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close","Content-Type":"application/x-www-form-urlencoded","Cookie":"pre=1"},{"User-Agent":"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close","Cookie":"pre=1; BakaAuth=c2Vzc2lvbg=="},{"User-Agent":"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close","Content-Type":"application/x-www-form-urlencoded","Cookie":"a=1; b=x==; a2=v=w"},{"User-Agent":"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close","Cookie":"a=2; b=spaced; a2=v=w; c=3"},{"User-Agent":"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close","Content-Type":"application/x-www-form-urlencoded","Cookie":""},{"User-Agent":"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close","Cookie":"BakaAuth=c2Vzc2lvbg=="},{"User-Agent":"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close","Cookie":"pre=1; BakaAuth=zz"},{"User-Agent":"LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close"},{"User-Agent":"LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close","Content-Type":"application/x-www-form-urlencoded","Cookie":"pre=1"},{"User-Agent":"LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)","Accept":"text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8","Accept-Language":"cs,en;q=0.9","Connection":"close","Cookie":"pre=1; BakaAuth=c2Vzc2lvbg=="}]}"####;
// @@GOLDEN-END@@

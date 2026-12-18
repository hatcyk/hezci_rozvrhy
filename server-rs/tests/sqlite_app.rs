//! The whole application on SQLite. Two `AppState`s that differ only in the store (`MemoryStore`
//! and a file-backed `SqliteStore`; same fixed clock, fake sign-in, fake FCM, fake Bakalari/GitHub)
//! are driven through `routes::create_app` with the same requests; every answer (status, body,
//! the relevant headers) and at the end the full content of both stores must be equal.
//!
//! What is normalised (random in each run): the ids of users the server makes up
//! (`/api/auth` without an id, legacy migration) are replaced by `<IDn>` in bodies and documents;
//! `runs/*` and `audit/*` documents (ids from `add`) are numbered by their content; `durationMs`
//! is 0. Everything else, `version` aside, is compared as it is.
mod api_common;
mod sqlite_common;

use api_common::*;
use lepsi_rozvrh_server::store::Query;
use serde_json::{Value, json};
use sqlite_common::*;
use std::collections::BTreeMap;
use std::path::Path;

const HEADERS: [&str; 8] =
    ["content-type", "cache-control", "retry-after", "x-robots-tag", "vary", "content-disposition", "location", "www-authenticate"];

/// The two applications and the user ids that differ between them.
struct Duo {
    mem: Rig,
    sql: Rig,
    /// (id on the memory side, id on the SQLite side), the n-th is `<IDn>`.
    ids: Vec<(String, String)>,
    /// Prefetch runs started so far on each side.
    prefetches: usize,
    restarts: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Bg {
    No,
    Prefetch,
    Changes,
}

fn watch(id: &str, kind: &str, schedule: &str, types: Value) -> Value {
    json!({ "type": kind, "id": id, "name": id, "scheduleType": schedule, "groupFilters": [], "notificationTypes": types })
}

impl Duo {
    async fn new(dir: &Path, restarts: bool, extra: &[(&str, &str)]) -> Duo {
        let mut vars = base_vars();
        vars.extend_from_slice(extra);
        let t0 = at("2026-11-09T04:00:00Z");
        let mem = Rig::memory(&vars, t0, Site::new(default_pages()));
        let sql = Rig::sqlite(&dir.join("app.db"), &vars, t0, Site::new(default_pages()));
        let duo = Duo { mem, sql, ids: Vec::new(), prefetches: 0, restarts };
        for rig in [&duo.mem, &duo.sql] {
            for (path, data) in initial_store() {
                rig.seed(&path, data).await;
            }
        }
        duo
    }

    fn mem_ids(&self) -> Vec<String> {
        self.ids.iter().map(|p| p.0.clone()).collect()
    }
    fn sql_ids(&self) -> Vec<String> {
        self.ids.iter().map(|p| p.1.clone()).collect()
    }
    /// The id number `n` as the given rig knows it.
    fn id_for(&self, rig: &Rig, n: usize) -> String {
        if rig.sql.is_some() { self.ids[n].1.clone() } else { self.ids[n].0.clone() }
    }

    fn set_time(&self, text: &str) {
        let t = at(text);
        self.mem.set_time(t);
        self.sql.set_time(t);
    }

    fn restart(&mut self) {
        if self.restarts {
            self.sql.restart();
        }
    }

    /// The same request to both sides; one after the other, with the background work of the
    /// route (`bg`) finished before the next side starts.
    async fn both(&mut self, label: &str, mk: impl Fn(&Rig, &Duo) -> Req, bg: Bg) -> (Reply, Reply) {
        let a = self.mem.send(mk(&self.mem, self)).await;
        self.settle(&self.mem, bg).await;
        let b = self.sql.send(mk(&self.sql, self)).await;
        self.settle(&self.sql, bg).await;
        if bg == Bg::Prefetch && a.code() == 200 {
            self.prefetches += 1;
        }
        self.compare(label, &a, &b);
        (a, b)
    }

    async fn settle(&self, rig: &Rig, bg: Bg) {
        match bg {
            Bg::No => {}
            Bg::Prefetch => await_prefetch(rig, self.prefetches + 1).await,
            Bg::Changes => {
                for _ in 0..500 {
                    let pending = rig.store().list("changes", Query::new()).await.unwrap();
                    if pending.iter().all(|d| d.data["sent"] == json!(true)) {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                panic!("the changes were not sent");
            }
        }
    }

    fn compare(&mut self, label: &str, a: &Reply, b: &Reply) {
        // a new id the server made up: remember the pair
        let (ja, jb) = (serde_json::from_slice::<Value>(&a.body).ok(), serde_json::from_slice::<Value>(&b.body).ok());
        if let (Some(ia), Some(ib)) = (
            ja.as_ref().and_then(|v| v["userId"].as_str()).map(str::to_string),
            jb.as_ref().and_then(|v| v["userId"].as_str()).map(str::to_string),
        ) && ia != ib
            && !self.ids.iter().any(|p| p.0 == ia)
        {
            self.ids.push((ia, ib));
        }
        assert_eq!(a.code(), b.code(), "{label}: status\nmemory: {}\nsqlite: {}", a.text(), b.text());
        let (ta, tb) = (replace_ids(&a.text(), &self.mem_ids()), replace_ids(&b.text(), &self.sql_ids()));
        match (serde_json::from_str::<Value>(&ta), serde_json::from_str::<Value>(&tb)) {
            (Ok(mut va), Ok(mut vb)) => {
                mask_durations(&mut va);
                mask_durations(&mut vb);
                assert_eq!(va, vb, "{label}: body");
            }
            _ => assert_eq!(ta, tb, "{label}: body"),
        }
        for name in HEADERS {
            let (ha, hb) = (a.header(name).map(|h| replace_ids(h, &self.mem_ids())), b.header(name).map(|h| replace_ids(h, &self.sql_ids())));
            assert_eq!(ha, hb, "{label}: header {name}");
        }
        if a.text() == b.text() {
            assert_eq!(a.header("etag"), b.header("etag"), "{label}: etag");
        }
    }

    async fn compare_stores(&self, label: &str) -> BTreeMap<String, Value> {
        let a = normalise_dump(&self.mem.dump().await, &self.mem_ids());
        let b = normalise_dump(&self.sql.dump().await, &self.sql_ids());
        assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>(), "{label}: documents");
        for (path, data) in &a {
            assert_eq!(data, &b[path], "{label}: {path}");
        }
        let (pa, pb) = (self.mem.pushes(), self.sql.pushes());
        assert_eq!(pa, pb, "{label}: pushes");
        assert_eq!(self.mem.site.calls(), self.sql.site.calls(), "{label}: outgoing HTTP");
        assert_eq!(self.mem.world.ts.custom_tokens.issued.lock().unwrap().len(), self.sql.world.ts.custom_tokens.issued.lock().unwrap().len(), "{label}: custom tokens");
        a
    }
}

/// `durationMs` is 0 and the ids of `runs`/`audit` documents (32 hex digits from `add`) are `<rid>`.
fn mask_durations(value: &mut Value) {
    match value {
        Value::String(text) if text.len() == 32 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => {
            *value = json!("<rid>");
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if k == "durationMs" {
                    *v = json!(0);
                } else {
                    mask_durations(v);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_durations),
        _ => {}
    }
}

fn post_as(rig: &Rig, who: &str, path: &str, body: Value) -> Req {
    Req::post(path).auth(&rig.login(who)).json(&body)
}

fn get_as(rig: &Rig, who: &str, path: &str) -> Req {
    Req::get(path).auth(&rig.login(who))
}

fn cron(path: &str) -> Req {
    Req::get(path).bearer(CRON_SECRET)
}

fn admin(path: &str) -> Req {
    Req::get(path).bearer(ADMIN_SECRET)
}

// ------------------------------------------------------------------------------------------
// phase 1: sign-in, subscriptions, favorites, preferences, the per-address limit
// ------------------------------------------------------------------------------------------

async fn phase_users(d: &mut Duo) {
    let (u1, u2, u3, u4, u5) = (uid(1), uid(2), uid(3), uid(4), uid(5));
    let changes = json!({ "changes": { "substitution": true } });

    // a pending change for the legacy "watcher" document, sent by /api/fcm/process-changes
    for rig in [&d.mem, &d.sql] {
        rig.seed(
            "users/watcher",
            json!({ "tokens": ["t-watch"], "watchedKeys": ["Class_ZL_Actual"],
                    "preferences": { "watchedTimetables": [{ "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual", "groupFilters": ["all"] }] } }),
        )
        .await;
        rig.seed(
            "changes/c-http",
            json!({ "timetable": { "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual" }, "weekStart": "2026-11-09",
                    "timestamp": "2026-11-09T03:00:00.000Z", "sent": false,
                    "changes": [{ "type": "lesson_removed", "day": 0, "dayName": "Po", "hour": 2,
                                  "lesson": { "subject": "Fyzika", "teacher": "K. Malá", "room": "B1", "group": "" } }] }),
        )
        .await;
        rig.seed("users/anonymous-1733212345678", json!({ "tokens": ["old-device"], "createdAt": "c0",
            "preferences": { "watchedTimetables": [{ "type": "Class", "id": "C1", "scheduleType": "Actual" }], "favoriteTimetables": [{ "type": "Room", "id": "R" }] },
            "watchedKeys": ["Class_C1_Actual"], "extra": 5 })).await;
    }

    // sign-in: a new identity, a returning user, bad proofs
    let (a, _) = d.both("auth new identity", |_, _| Req::post("/api/auth").json(&json!({})), Bg::No).await;
    assert_eq!(a.code(), 200);
    assert_eq!(d.ids.len(), 1, "the made-up ids differ between the two runs");
    d.both("auth returning", |r, _| Req::post("/api/auth").auth(&r.login(&u1)).json(&json!({ "userId": u1 })), Bg::No).await;
    d.both("auth somebody else's id", |r, _| Req::post("/api/auth").auth(&r.login(&u2)).json(&json!({ "userId": u1 })), Bg::No).await;
    d.both("auth bad token", |_, _| Req::post("/api/auth").auth("Bearer forged").json(&json!({ "userId": u1 })), Bg::No).await;

    // user 1: the full life of a subscription
    d.both("prefs of nobody", |r, _| get_as(r, &u1, &format!("/api/fcm/preferences/{u1}")), Bg::No).await;
    d.both("favorites of nobody", |r, _| get_as(r, &u1, &format!("/api/favorites/{u1}")), Bg::No).await;
    d.both("unsubscribe nothing", |r, _| post_as(r, &u1, "/api/fcm/unsubscribe", json!({ "userId": u1 })), Bg::No).await;
    d.both("subscribe", |r, _| post_as(r, &u1, "/api/fcm/subscribe", json!({ "userId": u1, "token": "tok-1" })), Bg::No).await;
    d.both("subscribe 2", |r, _| post_as(r, &u1, "/api/fcm/subscribe", json!({ "userId": u1, "token": "tok-2" })), Bg::No).await;
    let watched = json!([watch("C1", "Class", "Actual", json!({ "changes": { "substitution": true }, "reminders": { "next_lesson_room": true } })),
                         watch("T1", "Teacher", "Next", changes.clone())]);
    d.both("update-preferences", |r, _| post_as(r, &u1, "/api/fcm/update-preferences", json!({ "userId": u1, "watchedTimetables": watched })), Bg::No).await;
    d.both("global preferences", |r, _| post_as(r, &u1, "/api/fcm/update-global-preferences", json!({ "userId": u1, "notificationTypes": { "systemStatus": true } })), Bg::No).await;
    d.both("favorites write", |r, _| post_as(r, &u1, &format!("/api/favorites/{u1}"), json!({ "favoriteTimetables": [{ "type": "Class", "id": "C1" }, { "type": "Room", "id": "R1", "extra": [1, 2.5, null] }] })), Bg::No).await;
    d.both("favorites read", |r, _| get_as(r, &u1, &format!("/api/favorites/{u1}")), Bg::No).await;
    d.both("prefs read", |r, _| get_as(r, &u1, &format!("/api/fcm/preferences/{u1}")), Bg::No).await;
    d.both("unsubscribe a token", |r, _| post_as(r, &u1, "/api/fcm/unsubscribe", json!({ "userId": u1, "token": "tok-2" })), Bg::No).await;
    d.both("unsubscribe unknown token", |r, _| post_as(r, &u1, "/api/fcm/unsubscribe", json!({ "userId": u1, "token": "nope" })), Bg::No).await;
    d.both("subscribe again", |r, _| post_as(r, &u1, "/api/fcm/subscribe", json!({ "userId": u1, "token": "tok-1" })), Bg::No).await;

    // errors and refusals
    d.both("foreign favorites", |r, _| get_as(r, &u2, &format!("/api/favorites/{u1}")), Bg::No).await;
    d.both("foreign subscribe", |r, _| post_as(r, &u2, "/api/fcm/subscribe", json!({ "userId": u1, "token": "x" })), Bg::No).await;
    d.both("no token", |_, _| Req::get(&format!("/api/favorites/{u1}")), Bg::No).await;
    d.both("bad subscribe body", |r, _| post_as(r, &u1, "/api/fcm/subscribe", json!({ "userId": u1 })), Bg::No).await;
    d.both("watch list not an array", |r, _| post_as(r, &u1, "/api/fcm/update-preferences", json!({ "userId": u1, "watchedTimetables": "x" })), Bg::No).await;

    // the per-address limit of new users (NEW_USERS_PER_IP_LIMIT=3): users 2, 3, 4 are new
    d.both("new user 2", |r, _| post_as(r, &u2, "/api/fcm/subscribe", json!({ "userId": u2, "token": "tok-u2" })), Bg::No).await;
    d.both("watch by 2", |r, _| post_as(r, &u2, "/api/fcm/update-preferences", json!({ "userId": u2, "watchedTimetables": [watch("C1", "Class", "Actual", json!({}))] })), Bg::No).await;
    d.both("new user 3", |r, _| post_as(r, &u3, &format!("/api/favorites/{u3}"), json!({ "favoriteTimetables": [] })), Bg::No).await;
    d.both("new user 4", |r, _| post_as(r, &u4, "/api/fcm/subscribe", json!({ "userId": u4, "token": "tok-u4" })), Bg::No).await;
    let (limited, _) = d.both("new user 5 over the limit", |r, _| post_as(r, &u5, "/api/fcm/subscribe", json!({ "userId": u5, "token": "tok-u5" })), Bg::No).await;
    assert_eq!(limited.code(), 429, "{}", limited.text());
    d.both("existing user is not limited", |r, _| post_as(r, &u2, "/api/fcm/subscribe", json!({ "userId": u2, "token": "tok-u2b" })), Bg::No).await;
    d.both("another address", |r, _| post_as(r, &u5, "/api/fcm/subscribe", json!({ "userId": u5, "token": "tok-u5" })).peer("203.0.113.9:4000"), Bg::No).await;

    // legacy id migration: settings move to a new id, the device tokens stay behind
    let legacy = "anonymous-1733212345678";
    let (m, _) = d
        .both("legacy migration", |r, _| Req::post("/api/auth").auth(&r.login_at(legacy, 1_762_500_000)).json(&json!({ "userId": legacy })).peer("203.0.113.10:4000"), Bg::No)
        .await;
    assert_eq!(m.json()["migratedFrom"], json!(legacy));
    let n = d.ids.len() - 1;
    d.both("legacy again", |r, _| Req::post("/api/auth").auth(&r.login_at(legacy, 1_762_500_000)).json(&json!({ "userId": legacy })).peer("203.0.113.10:4000"), Bg::No).await;
    d.both("migrated favorites", |r, dd| { let id = dd.id_for(r, n); get_as(r, &id, &format!("/api/favorites/{id}")) }, Bg::No).await;
    d.both("migrated subscribe", |r, dd| { let id = dd.id_for(r, n); post_as(r, &id, "/api/fcm/subscribe", json!({ "userId": id, "token": "new-device" })).peer("203.0.113.10:4000") }, Bg::No).await;

    // the stored changes go out through /api/fcm/process-changes
    d.both("process-changes without the secret", |r, _| Req::post("/api/fcm/process-changes").auth(&r.login(&u1)), Bg::No).await;
    let (pc, _) = d.both("process-changes", |_, _| Req::post("/api/fcm/process-changes").bearer(CRON_SECRET), Bg::Changes).await;
    assert_eq!(pc.code(), 200, "{}", pc.text());
    d.compare_stores("after the users phase").await;
}

// ------------------------------------------------------------------------------------------
// phase 2: the first prefetch on the stored snapshots, the read API, status, iCal
// ------------------------------------------------------------------------------------------

async fn reads(d: &mut Duo, label: &str) {
    let u1 = uid(1);
    let get = |path: String, u: String| move |r: &Rig, _: &Duo| get_as(r, &u, &path);
    for path in [
        "/api/data/definitions",
        "/api/data/timetables/Class/C1/Actual",
        "/api/data/timetables/Class/C1/Next",
        "/api/data/timetables/Class/C1/Permanent",
        "/api/data/timetables/Teacher/T1/Actual",
        "/api/data/timetables/Room/R1/Next",
        "/api/data/timetables/Room/R2/Permanent",
        "/api/data/timetables/Room/NOPE/Actual",
        "/api/data/timetables/Class/C1/actual",
        "/api/data/timetables/Pupil/C1/Actual",
        "/api/data/aggregates/changes_Actual",
        "/api/data/aggregates/changes_Next",
        "/api/data/aggregates/freeRooms_Actual",
        "/api/data/aggregates/freeRooms_Next",
        "/api/data/aggregates/other",
        "/api/data/last-update",
        "/api/groups/C1",
        "/api/groups/NOPE",
    ] {
        let (a, _) = d.both(&format!("{label}: GET {path}"), get(path.to_string(), u1.clone()), Bg::No).await;
        // the interesting reads really answer with data (the rest are the error answers)
        let ok = path.starts_with("/api/groups/") || !(path.contains("NOPE") || path.ends_with("/actual") || path.contains("Pupil") || path.ends_with("/other"));
        assert_eq!(a.code() == 200, ok, "{label}: {path}: {} {}", a.code(), a.text());
    }
    d.both(&format!("{label}: data without a token"), |_, _| Req::get("/api/data/last-update"), Bg::No).await;
    d.both(&format!("{label}: data with a bad token"), |_, _| Req::get("/api/data/definitions").bearer("forged"), Bg::No).await;
    for path in [
        "/api/ical/Class/C1.ics?schedule=Actual",
        "/api/ical/Class/C1.ics?schedule=Actual,Next",
        "/api/ical/Teacher/T1.ics",
        "/api/ical/Room/R1.ics?schedule=Permanent",
        "/api/ical/Class/NOPE.ics",
    ] {
        let (a, _) = d.both(&format!("{label}: GET {path}"), |_, _| Req::get(path), Bg::No).await;
        assert_eq!(a.code() == 200, !path.contains("NOPE"), "{label}: {path}: {} {}", a.code(), a.text());
        if a.code() == 200 {
            assert!(a.text().starts_with("BEGIN:VCALENDAR"), "{}", a.text());
        }
    }
    d.both(&format!("{label}: status"), |_, _| Req::get("/api/status"), Bg::No).await;
    d.both(&format!("{label}: status strict"), |_, _| Req::get("/api/status?strict=1"), Bg::No).await;
    // a repeated read is a 304
    let (first, second) = d.both(&format!("{label}: etag"), |r, _| get_as(r, &u1, "/api/data/aggregates/changes_Actual"), Bg::No).await;
    for (rig, reply) in [(&d.mem, &first), (&d.sql, &second)] {
        if let Some(etag) = reply.header("etag") {
            let again = rig.send(get_as(rig, &u1, "/api/data/aggregates/changes_Actual").h("if-none-match", etag)).await;
            assert_eq!(again.code(), 304, "{label}: {}", again.text());
        }
    }
}

async fn phase_first_prefetch(d: &mut Duo) {
    d.set_time(MON);
    d.both("cron prefetch without the secret", |_, _| Req::get("/api/cron/prefetch"), Bg::No).await;
    let (first, _) = d.both("cron prefetch 1", |_, _| cron("/api/cron/prefetch"), Bg::Prefetch).await;
    assert_eq!(first.code(), 200, "{}", first.text());
    let dump = d.compare_stores("after prefetch 1").await;
    // the run wrote what the read API serves
    for path in ["definitions/current", "metadata/lastPrefetch", "aggregates/changes_Actual", "system/health", "timetables/Class_C1_Actual"] {
        assert!(dump.contains_key(path), "{path} missing after the prefetch: {:?}", dump.keys().collect::<Vec<_>>());
    }
    assert!(dump.keys().any(|p| p.starts_with("changes/") && p != "changes/c-http"), "the prefetch found changes against the snapshots");
    reads(d, "after prefetch 1").await;
    d.both("process-changes after the run", |_, _| Req::post("/api/fcm/process-changes").bearer(CRON_SECRET), Bg::Changes).await;
    d.compare_stores("after process-changes").await;
}

async fn phase_second_prefetch(d: &mut Duo) {
    d.set_time("2026-11-09T05:15:00Z");
    d.mem.site.set_pages(changed_pages());
    d.sql.site.set_pages(changed_pages());
    d.both("cron prefetch 2", |_, _| cron("/api/cron/prefetch/"), Bg::Prefetch).await;
    let dump = d.compare_stores("after prefetch 2").await;
    let changed = dump["aggregates/changes_Actual"].to_string();
    assert!(changed.contains("Fyzika"), "the second run's changes are in the aggregate: {changed}");
    reads(d, "after prefetch 2").await;
    d.set_time("2026-11-09T05:16:00Z");
    d.both("process-notifications", |_, _| cron("/api/cron/process-notifications"), Bg::No).await;
    d.compare_stores("after the notification job").await;
}

async fn phase_reminders_admin_cleanup(d: &mut Duo) {
    // the reminder job: 07:56 in Prague, the first lesson is at 08:00
    d.set_time("2026-11-09T06:56:00Z");
    let before = d.mem.pushes().len();
    let (r, _) = d.both("lesson reminders", |_, _| cron("/api/cron/lesson-reminders"), Bg::No).await;
    assert_eq!(r.code(), 200, "{}", r.text());
    let dump = d.compare_stores("after the reminders").await;
    assert!(d.mem.pushes().len() > before, "a reminder was pushed: {} {}", r.text(), d.mem.dump().await[&format!("users/{}", uid(1))]);
    assert!(dump.keys().any(|p| p.starts_with("lesson_notifications_sent/")), "the claim is stored");
    // distinct instants: records of one instant have no defined order in the admin lists
    d.set_time("2026-11-09T06:57:00Z");
    d.both("lesson reminders again", |_, _| cron("/api/cron/lesson-reminders"), Bg::No).await;
    d.compare_stores("after the second reminder run").await;

    // the admin API
    for (i, path) in ["/api/admin/health", "/api/admin/stats", "/api/admin/runs", "/api/admin/runs?job=prefetch&limit=5", "/api/admin/runs/intervals", "/api/admin/changes", "/api/admin/audit"].into_iter().enumerate() {
        // every admin read is audited: one instant each, so that the list has a defined order
        d.set_time(&format!("2026-11-09T07:00:{:02}Z", i + 1));
        d.both(&format!("admin {path}"), |_, _| admin(path), Bg::No).await;
    }
    d.set_time("2026-11-09T07:00:15Z");
    d.both("admin without the secret", |_, _| Req::get("/api/admin/health"), Bg::No).await;
    d.set_time("2026-11-09T07:00:20Z");
    let (dispatch, _) = d.both("admin dispatch", |_, _| Req::post("/api/admin/prefetch/dispatch").bearer(ADMIN_SECRET).json(&json!({})), Bg::No).await;
    assert_eq!(dispatch.code(), 200, "{}", dispatch.text());
    d.set_time("2026-11-09T07:00:30Z");
    d.both("admin dispatch again (slot)", |_, _| Req::post("/api/admin/prefetch/dispatch").bearer(ADMIN_SECRET).json(&json!({})), Bg::No).await;
    d.set_time("2026-11-09T07:00:40Z");
    let (audit, _) = d.both("admin audit after the dispatch", |_, _| admin("/api/admin/audit"), Bg::No).await;
    assert!(audit.text().contains("dispatch"), "the dispatch is audited: {}", audit.text());
    let dump = d.compare_stores("after the admin calls").await;
    assert!(dump.keys().any(|p| p.starts_with("audit/")));
    assert!(dump.contains_key("system/adminDispatch"), "the dispatch slot is stored");

    // the debug API (local requests only)
    let (st, _) = d.both("debug status", |_, _| Req::get("/api/debug/status").local(), Bg::No).await;
    assert_eq!(st.code(), 200, "{}", st.text());
    let pushes = d.mem.pushes().len();
    let (tn, _) = d.both("debug test notification", |_, _| Req::post("/api/debug/test-notification-all").local().json(&json!({})), Bg::No).await;
    assert_eq!(tn.code(), 200, "{}", tn.text());
    assert!(d.mem.pushes().len() > pushes, "the test notification went to the stored tokens");
    d.both("debug users", |_, _| Req::get("/api/debug/users").local(), Bg::No).await;
    d.both("debug refused from outside", |_, _| Req::get("/api/debug/users"), Bg::No).await;

    // the cleanup job, a month and a half later
    d.set_time("2026-12-27T05:00:00Z");
    let (c, _) = d.both("cleanup", |_, _| cron("/api/cron/cleanup"), Bg::No).await;
    assert_eq!(c.code(), 200, "{}", c.text());
    let dump = d.compare_stores("after the cleanup").await;
    assert!(!dump.contains_key("runs/old"), "the old run is pruned");
}

async fn whole_flow(restarts: bool) {
    let _lock = PREFETCH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let mut d = Duo::new(dir.path(), restarts, &[]).await;
    phase_users(&mut d).await;
    d.restart();
    phase_first_prefetch(&mut d).await;
    d.restart();
    phase_second_prefetch(&mut d).await;
    d.restart();
    phase_reminders_admin_cleanup(&mut d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_application_answers_the_same_on_memory_and_on_sqlite() {
    whole_flow(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_application_survives_a_restart_between_the_phases() {
    // the new-user limiter is in memory and starts again after a restart, so every phase
    // creates its users from an address of its own; everything else must be as if nothing happened
    whole_flow(true).await;
}

// ------------------------------------------------------------------------------------------
// what is kept in the file and what in memory
// ------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_keeps_the_documents_and_forgets_the_limiters() {
    let dir = tempfile::tempdir().unwrap();
    let vars = base_vars();
    let mut rig = Rig::sqlite(&dir.path().join("a.db"), &vars, at(MON), Site::new(default_pages()));
    let user = |n: u32| uid(n);

    // before: the favorites, a token and the dispatch slot are written; the address is used up
    for n in 1..=3 {
        let u = user(n);
        let r = rig.send(post_as(&rig, &u, "/api/fcm/subscribe", json!({ "userId": u, "token": format!("tok-{n}") }))).await;
        assert_eq!(r.code(), 200, "{}", r.text());
    }
    let over = rig.send(post_as(&rig, &user(4), "/api/fcm/subscribe", json!({ "userId": user(4), "token": "tok-4" }))).await;
    assert_eq!(over.code(), 429, "{}", over.text());
    let fav = rig.send(post_as(&rig, &user(1), &format!("/api/favorites/{}", user(1)), json!({ "favoriteTimetables": [{ "type": "Class", "id": "C1" }] }))).await;
    assert_eq!(fav.code(), 200);
    let sent = rig.send(Req::post("/api/admin/prefetch/dispatch").bearer(ADMIN_SECRET).json(&json!({}))).await;
    assert_eq!(sent.code(), 200, "{}", sent.text());

    // an admin lockout (wrong secrets) is a limiter in memory too
    let mut locked = false;
    for _ in 0..60 {
        let r = rig.send(Req::get("/api/admin/health").bearer("wrong-wrong-wrong-wrong")).await;
        if r.code() == 429 {
            locked = true;
            break;
        }
    }
    assert!(locked, "too many wrong admin secrets lock the address");
    assert_eq!(rig.send(admin("/api/admin/health")).await.code(), 429, "locked even with the right secret");
    let slot_before = rig.dump().await;

    rig.restart();

    // kept: every document
    assert_eq!(rig.dump().await, slot_before, "the file holds every document across the restart");
    let favorites = rig.send(get_as(&rig, &user(1), &format!("/api/favorites/{}", user(1)))).await;
    assert_eq!(favorites.json(), json!({ "favoriteTimetables": [{ "type": "Class", "id": "C1" }] }));
    let prefs = rig.send(get_as(&rig, &user(2), &format!("/api/fcm/preferences/{}", user(2)))).await;
    assert_eq!(prefs.json()["hasTokens"], json!(true));
    // kept in the store: the dispatch slot (once per ten minutes)
    let again = rig.send(Req::post("/api/admin/prefetch/dispatch").bearer(ADMIN_SECRET).json(&json!({}))).await;
    assert_eq!(again.code(), 429, "the dispatch slot lives in the store: {}", again.text());
    // in memory: the admin lockout and the new-user counter start again
    let health = rig.send(admin("/api/admin/health")).await;
    assert_eq!(health.code(), 200, "the admin lockout is in memory and is gone after a restart: {}", health.text());
    let fresh = rig.send(post_as(&rig, &user(4), "/api/fcm/subscribe", json!({ "userId": user(4), "token": "tok-4" }))).await;
    assert_eq!(fresh.code(), 200, "the new-user counter is in memory and is gone after a restart: {}", fresh.text());
}

// ------------------------------------------------------------------------------------------
// two handles on one file: the server and a job
// ------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_on_a_second_handle_runs_while_the_server_reads_and_writes() {
    use lepsi_rozvrh_server::cron;
    use lepsi_rozvrh_server::prefetch::RunStatus;
    let _lock = PREFETCH_LOCK.lock().await;
    wait_idle().await;
    let dir = tempfile::tempdir().unwrap();
    let mut vars = base_vars();
    vars.push(("NEW_USERS_PER_IP_LIMIT", "10000"));
    let rig = Rig::sqlite(&dir.path().join("shared.db"), &vars, at(MON), Site::new(default_pages()));
    for (path, data) in initial_store() {
        rig.seed(&path, data).await;
    }
    // a watcher whose class changes in the run, so that the job also sends pushes
    let watcher = uid(900);
    let r = rig.send(post_as(&rig, &watcher, "/api/fcm/subscribe", json!({ "userId": watcher, "token": "tok-watcher" }))).await;
    assert_eq!(r.code(), 200);
    let r = rig.send(post_as(&rig, &watcher, "/api/fcm/update-preferences", json!({ "userId": watcher, "watchedTimetables": [watch("C1", "Class", "Actual", json!({}))] }))).await;
    assert_eq!(r.code(), 200);

    let job_state = rig.job_state();
    let job = tokio::spawn(async move { cron::trigger_manual_prefetch(&job_state, "cron").await });

    // meanwhile the HTTP app: 8 clients write and read until the job is done
    let rig = std::sync::Arc::new(rig);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut clients = Vec::new();
    for c in 0..8u32 {
        let (rig, stop) = (rig.clone(), stop.clone());
        clients.push(tokio::spawn(async move {
            let u = uid(100 + c);
            let mut writes = 0u32;
            let mut bad = Vec::new();
            let mut round = 0u32;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) || round < 5 {
                round += 1;
                let replies = [
                    rig.send(post_as(&rig, &u, "/api/fcm/subscribe", json!({ "userId": u, "token": format!("tok-{c}-{round}") }))).await,
                    rig.send(post_as(&rig, &u, &format!("/api/favorites/{u}"), json!({ "favoriteTimetables": [{ "type": "Class", "id": format!("C{round}") }] }))).await,
                ];
                for r in replies {
                    if r.code() != 200 {
                        bad.push(format!("{} {}", r.code(), r.text()));
                    } else {
                        writes += 1;
                    }
                }
                for path in ["/api/data/last-update", "/api/status", &format!("/api/fcm/preferences/{u}")] {
                    let r = rig.send(get_as(&rig, &u, path)).await;
                    if r.code() != 200 {
                        bad.push(format!("GET {path}: {} {}", r.code(), r.text()));
                    }
                }
                let r = rig.send(get_as(&rig, &u, "/api/data/definitions")).await;
                if r.code() != 200 && r.code() != 404 {
                    bad.push(format!("definitions: {} {}", r.code(), r.text()));
                }
                tokio::task::yield_now().await;
            }
            (c, round, writes, bad)
        }));
    }
    let outcome = job.await.expect("the job task").expect("the job ran").expect("not skipped");
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(outcome.run.status, RunStatus::Ok, "{:?}", outcome.run);

    let mut last_round = Vec::new();
    for client in clients {
        let (c, round, writes, bad) = client.await.expect("client");
        assert!(bad.is_empty(), "client {c} saw errors while the job ran: {bad:?}");
        assert_eq!(writes, round * 2, "client {c}");
        last_round.push((c, round));
    }

    // no write is lost: the last token and the last favorites of every client are in the file
    let dump = rig.dump().await;
    for (c, round) in last_round {
        let u = uid(100 + c);
        let doc = &dump[&format!("users/{u}")];
        // a subscription replaces the token list: the last write wins
        assert_eq!(doc["tokens"], json!([format!("tok-{c}-{round}")]), "client {c}");
        assert_eq!(doc["preferences"]["favoriteTimetables"], json!([{ "type": "Class", "id": format!("C{round}") }]), "client {c}");
    }
    // the job's records are all there and agree with each other
    let runs: Vec<&Value> = dump.iter().filter(|(p, _)| p.starts_with("runs/")).map(|(_, v)| v).collect();
    assert_eq!(runs.iter().filter(|r| r["job"] == "prefetch").count(), 1, "{runs:?}");
    assert_eq!(runs[0]["status"], json!("ok"));
    let health = &dump["system/health"];
    assert_eq!((&health["lastStatus"], &health["consecutiveFailures"]), (&json!("ok"), &json!(0)), "{health}");
    assert!(dump.contains_key("metadata/lastPrefetch") && dump.contains_key("aggregates/changes_Actual"));
    // the server's handle sees what the job's handle wrote, through the API
    let r = rig.send(get_as(&rig, &watcher, "/api/data/aggregates/changes_Actual")).await;
    assert_eq!(r.code(), 200, "{}", r.text());
    let r = rig.send(get_as(&rig, &watcher, "/api/data/last-update")).await;
    assert_ne!(r.json()["timestamp"], Value::Null);
    let status = rig.send(Req::get("/api/status")).await;
    assert_eq!(status.json()["isHealthy"], json!(true), "{}", status.text());
    // the watcher got the job's push (the job sends the pending changes after the run)
    assert!(rig.pushes().iter().any(|m| m["token"] == "tok-watcher"), "{:?}", rig.pushes());

    // and the documents the job wrote are those of the same run on the memory store
    let reference = Rig::memory(&vars, at(MON), Site::new(default_pages()));
    for (path, data) in initial_store() {
        reference.seed(&path, data).await;
    }
    reference.seed(&format!("users/{watcher}"), dump[&format!("users/{watcher}")].clone()).await;
    cron::trigger_manual_prefetch(&reference.state(), "cron").await.unwrap().unwrap();
    let want = reference.dump().await;
    for prefix in ["timetables/", "aggregates/", "definitions/", "metadata/", "changes/"] {
        let a: BTreeMap<_, _> = want.iter().filter(|(p, _)| p.starts_with(prefix)).collect();
        let b: BTreeMap<_, _> = dump.iter().filter(|(p, _)| p.starts_with(prefix)).collect();
        assert_eq!(a, b, "{prefix}");
    }
}

async fn wait_idle() {
    for _ in 0..500 {
        if !lepsi_rozvrh_server::cron::is_prefetch_running() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

// ------------------------------------------------------------------------------------------
// races between two handles on one file
// ------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dispatch_slot_is_claimed_once_across_two_handles() {
    use lepsi_rozvrh_server::admin::{DispatchOutcome, dispatch_prefetch};
    let dir = tempfile::tempdir().unwrap();
    let rig = Rig::sqlite(&dir.path().join("slot.db"), &base_vars(), at(MON), Site::new(default_pages()));
    let states = [rig.state(), rig.job_state(), rig.job_state()];
    let mut tasks = Vec::new();
    for n in 0..9 {
        let state = states[n % 3].clone();
        tasks.push(tokio::spawn(async move { dispatch_prefetch(&state).await }));
    }
    let mut dispatched = 0;
    let mut limited = 0;
    for task in tasks {
        match task.await.unwrap().expect("no store error") {
            DispatchOutcome::Dispatched { .. } => dispatched += 1,
            DispatchOutcome::RateLimited { .. } => limited += 1,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!((dispatched, limited), (1, 8), "one claim of the ten-minute slot over three handles");
    let github = rig.site.calls().into_iter().filter(|(_, u)| u.contains("api.github.com")).count();
    assert_eq!(github, 1, "GitHub is called once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pending_change_is_sent_once_when_two_handles_process_it_at_the_same_time() {
    use lepsi_rozvrh_server::fcm::process_pending_changes;
    let dir = tempfile::tempdir().unwrap();
    let rig = Rig::sqlite(&dir.path().join("changes.db"), &base_vars(), at(MON), Site::new(default_pages()));
    for (path, data) in initial_store() {
        rig.seed(&path, data).await;
    }
    rig.seed(
        "users/watcher",
        json!({ "tokens": ["t-watch"], "watchedKeys": ["Class_ZL_Actual"],
                "preferences": { "watchedTimetables": [{ "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual", "groupFilters": ["all"] }] } }),
    )
    .await;
    rig.seed(
        "changes/c-race",
        json!({ "timetable": { "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual" }, "weekStart": "2026-11-09",
                "timestamp": "2026-11-09T03:00:00.000Z", "sent": false,
                "changes": [{ "type": "lesson_removed", "day": 0, "dayName": "Po", "hour": 2,
                              "lesson": { "subject": "Fyzika", "teacher": "K. Malá", "room": "B1", "group": "" } }] }),
    )
    .await;
    let states = [rig.state(), rig.job_state(), rig.job_state()];
    let mut tasks = Vec::new();
    for n in 0..6 {
        let state = states[n % 3].clone();
        tasks.push(tokio::spawn(async move {
            process_pending_changes(state.store.as_ref(), state.messaging.as_ref(), state.clock.as_ref()).await
        }));
    }
    for task in tasks {
        task.await.unwrap().expect("no store error");
    }
    let to_watcher = rig.pushes().iter().filter(|m| m["token"] == "t-watch").count();
    assert_eq!(to_watcher, 1, "the device got the change once, however many handles processed it: {:?}", rig.pushes());
    assert_eq!(rig.dump().await["changes/c-race"]["sent"], json!(true));
}

#[tokio::test]
async fn opening_a_file_that_is_not_a_database_or_not_a_file_fails_cleanly_and_changes_nothing() {
    use lepsi_rozvrh_server::bootstrap::{DATABASE_PATH_VAR, open_sqlite};
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.db");
    std::fs::write(&junk, b"this is not a SQLite database, it is somebody's notes\n".repeat(50)).unwrap();
    let before = std::fs::read(&junk).unwrap();
    assert!(open_sqlite(&junk).is_err(), "a text file is not a database");
    assert_eq!(std::fs::read(&junk).unwrap(), before, "the file is untouched");
    // a directory, a path below a file
    assert!(open_sqlite(dir.path()).is_err());
    assert!(open_sqlite(&junk.join("inner.db")).is_err());
    let _ = DATABASE_PATH_VAR;
}

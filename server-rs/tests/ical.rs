//! iCal export (`src/ical.rs`, `src/routes/ical.rs`) against the Node behaviour
//! (`backend/ical.js`, `routes/ical.js`, `test/ical.test.js`).
//!
//! Every expected calendar text, status code, header and error body below was produced by
//! running the Node originals on the same input: `backend/ical.js` directly for the module
//! cases (`m_*`), `routes/ical.js` behind Express 5 (an in-memory Firestore stand-in, no
//! network beyond a loopback socket) for the route cases (`r_*`) and the conditional-request
//! probes. Calendar bodies are compared line by line, byte for byte (CRLF, 75-octet folding).
//!
//! Deliberate differences from Node (PORTING.md) are not tested here. Two more are accepted
//! by the port itself and therefore not asserted either: the weak ETag is built from SHA-256
//! instead of SHA-1 (only its shape is checked), and JSON error bodies carry no ETag.
//!
//! Cases whose input a stored document of the Node writer can never contain (a `daysOff`
//! entry without `name`, a lesson without `hour`, ...) are kept because Node serves them
//! with 200; they are named `r_shape_*`.

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::Router;
use chrono::{DateTime, NaiveDate, Utc};
use http_body_util::BodyExt;
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::ical::{self, Schedule, ScheduleSource, TimetableRef, TimetableSnapshot};
use lepsi_rozvrh_server::routes;
use lepsi_rozvrh_server::state::{AppState, TestState};
use lepsi_rozvrh_server::store::{Doc, Precondition, Query, Store, Write};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn utc(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value).expect("rfc3339 test input").with_timezone(&Utc)
}

fn schedule_of(key: &str) -> Schedule {
    match key {
        "permanent" => Schedule::Permanent,
        "actual" => Schedule::Actual,
        "next" => Schedule::Next,
        other => panic!("unknown schedule key {other}"),
    }
}

const CALENDAR_HEAD: [&str; 5] = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//Lepsi Rozvrh//iCal export//CS", "CALSCALE:GREGORIAN", "METHOD:PUBLISH"];

/// The full calendar text of a title (the escaped text after `NAME:`) and the lines after the VTIMEZONE.
fn expected_text(title: &str, body: &[&str]) -> String {
    let mut lines: Vec<String> = CALENDAR_HEAD.iter().map(|l| (*l).to_string()).collect();
    lines.push(format!("NAME:{title}"));
    lines.push(format!("X-WR-CALNAME:{title}"));
    lines.push("X-WR-TIMEZONE:Europe/Prague".to_string());
    lines.push("REFRESH-INTERVAL;VALUE=DURATION:PT1H".to_string());
    lines.push("X-PUBLISHED-TTL:PT1H".to_string());
    lines.extend(ical::VTIMEZONE.iter().map(|l| (*l).to_string()));
    lines.extend(body.iter().map(|l| (*l).to_string()));
    lines.join("\r\n") + "\r\n"
}

/// Compares two calendar texts and reports the first differing physical line.
fn assert_ics(actual: &str, expected: &str, label: &str) {
    if actual == expected {
        return;
    }
    let a: Vec<&str> = actual.split("\r\n").collect();
    let e: Vec<&str> = expected.split("\r\n").collect();
    for i in 0..a.len().max(e.len()) {
        if a.get(i) != e.get(i) {
            panic!(
                "{label}: calendar differs from Node at line {} (actual {} lines, expected {} lines)\n  actual:   {:?}\n  expected: {:?}",
                i + 1,
                a.len(),
                e.len(),
                a.get(i),
                e.get(i)
            );
        }
    }
    panic!("{label}: calendars differ only in line ends");
}

// ---------------------------------------------------------------------------
// module cases
// ---------------------------------------------------------------------------

struct ModuleCase {
    kind: &'static str,
    id: &'static str,
    name: Option<&'static str>,
    sources: &'static [(&'static str, &'static str)],
    groups: &'static [&'static str],
    now: &'static str,
    semester_end: Option<&'static str>,
    title: &'static str,
    body: &'static [&'static str],
}

fn module_case(c: &ModuleCase) {
    let snapshots: Vec<TimetableSnapshot> = c
        .sources
        .iter()
        .map(|(_, json)| serde_json::from_str(json).unwrap_or_else(|e| panic!("stored snapshot is not deserializable: {e}")))
        .collect();
    let sources: Vec<ScheduleSource<'_>> = c
        .sources
        .iter()
        .zip(&snapshots)
        .map(|((schedule, _), snapshot)| ScheduleSource { schedule: schedule_of(schedule), snapshot })
        .collect();
    let timetable = TimetableRef { kind: c.kind, id: c.id, name: c.name };
    let groups: Vec<String> = c.groups.iter().map(|g| (*g).to_string()).collect();
    let actual = ical::build_calendar(&timetable, &sources, &groups, utc(c.now), c.semester_end);
    assert_ics(&actual, &expected_text(c.title, c.body), "build_calendar");
}

// ---------------------------------------------------------------------------
// route cases
// ---------------------------------------------------------------------------

enum Expect {
    /// 200 text/calendar with this calendar.
    Ics { title: &'static str, body: &'static [&'static str] },
    /// A JSON body, compared byte for byte.
    Text(&'static str),
    /// Express' own HTML error page (404/400 without a route): only the status is compared.
    Any,
}

struct RouteCase {
    docs: &'static [(&'static str, &'static str)],
    env: &'static [(&'static str, &'static str)],
    now: &'static str,
    uri: &'static str,
    status: u16,
    ctype: Option<&'static str>,
    disposition: Option<&'static str>,
    cache_control: Option<&'static str>,
    body: Expect,
}

fn app(state: &AppState) -> Router {
    Router::new().nest("/api", routes::ical::router()).with_state(state.clone())
}

async fn seeded_state(docs: &[(&str, &str)], env: &[(&str, &str)], now: &str) -> TestState {
    let raw: HashMap<String, String> = env.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
    let t = TestState::new(Config::from_map(raw), utc(now));
    for (path, json) in docs {
        let data: Value = serde_json::from_str(json).expect("test document is JSON");
        t.store.set(path, data).await.expect("seed document");
    }
    t
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8(self.body.clone()).expect("response body is UTF-8")
    }
    fn header(&self, name: header::HeaderName) -> Option<String> {
        self.headers.get(name).map(|v| v.to_str().expect("ascii header").to_string())
    }
}

async fn call(state: &AppState, method: Method, uri: &str, headers: &[(&str, &str)]) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = app(state).oneshot(builder.body(Body::empty()).expect("request")).await.expect("infallible router");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.expect("body").to_bytes().to_vec();
    Reply { status, headers, body }
}

async fn get(state: &AppState, uri: &str) -> Reply {
    call(state, Method::GET, uri, &[]).await
}

async fn route_case(c: &RouteCase) {
    let t = seeded_state(c.docs, c.env, c.now).await;
    let reply = get(&t.state, c.uri).await;
    assert_eq!(reply.status.as_u16(), c.status, "status of {}", c.uri);
    match &c.body {
        Expect::Any => return,
        Expect::Ics { title, body } => {
            assert_ics(&reply.text(), &expected_text(title, body), c.uri);
            // Express' weak ETag: W/"<byte length in hex>-<27 base64 characters>"
            let etag = reply.header(header::ETAG).expect("ETag header");
            let prefix = format!("W/\"{:x}-", reply.body.len());
            assert!(etag.starts_with(&prefix) && etag.ends_with('"') && etag.len() == prefix.len() + 27 + 1, "ETag shape {etag}");
        }
        Expect::Text(text) => assert_eq!(reply.text(), *text, "body of {}", c.uri),
    }
    assert_eq!(reply.header(header::CONTENT_TYPE).as_deref(), c.ctype, "content-type of {}", c.uri);
    assert_eq!(reply.header(header::CONTENT_DISPOSITION).as_deref(), c.disposition, "content-disposition of {}", c.uri);
    assert_eq!(reply.header(header::CACHE_CONTROL).as_deref(), c.cache_control, "cache-control of {}", c.uri);
}

// ---------------------------------------------------------------------------
// module: pure helpers against matrices computed by Node
// ---------------------------------------------------------------------------

#[test]
fn fold_line_matches_node() {
    let mut bad = Vec::new();
    for (input, expected) in FOLD_CASES {
        let actual = ical::fold_line(input);
        if actual != *expected {
            bad.push(format!("fold_line({input:?}) = {actual:?}, Node {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn fold_line_never_exceeds_75_octets_and_unfolds_to_the_input() {
    for (input, _) in FOLD_CASES {
        let folded = ical::fold_line(input);
        let physical: Vec<&str> = folded.split("\r\n").collect();
        for part in &physical {
            assert!(part.len() <= 75, "{part:?} is longer than 75 octets");
        }
        let unfolded: String = physical.iter().enumerate().map(|(i, p)| if i == 0 { *p } else { &p[1..] }).collect();
        assert_eq!(&unfolded, input);
    }
    assert_eq!(ical::fold_line("SHORT:x"), "SHORT:x");
}

#[test]
fn escape_text_matches_node() {
    let mut bad = Vec::new();
    for (input, expected) in ESCAPE_CASES {
        let actual = ical::escape_text(input);
        if actual != *expected {
            bad.push(format!("escape_text({input:?}) = {actual:?}, Node {expected:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert_eq!(ical::escape_text("a\\b;c,d\ne\r\nf"), "a\\\\b\\;c\\,d\\ne\\nf");
}

#[test]
fn semester_end_matches_node() {
    let mut bad = Vec::new();
    for (now, env, expected) in SEMESTER_CASES {
        let actual = ical::semester_end(utc(now), *env).to_string();
        if actual != *expected {
            bad.push(format!("semester_end({now}, {env:?}) = {actual}, Node {expected}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn semester_end_of_the_node_unit_test() {
    let end = |now: &str, env: Option<&str>| ical::semester_end(utc(now), env).to_string();
    assert_eq!(end("2026-11-04T09:00:00Z", None), "2027-01-31");
    assert_eq!(end("2027-01-15T09:00:00Z", None), "2027-01-31");
    assert_eq!(end("2027-02-01T09:00:00Z", None), "2027-06-30");
    assert_eq!(end("2027-07-10T09:00:00Z", None), "2028-01-31");
    // 31 January 23:30 UTC is already 1 February in Prague
    assert_eq!(end("2027-01-31T23:30:00Z", None), "2027-06-30");
    assert_eq!(end("2026-11-04T09:00:00Z", Some("2027-01-29")), "2027-01-29");
    assert_eq!(end("2026-11-04T09:00:00Z", Some("2026-06-30")), "2027-01-31");
    assert_eq!(end("2026-11-04T09:00:00Z", Some("leden")), "2027-01-31");
}

#[test]
fn until_utc_matches_node() {
    let mut bad = Vec::new();
    for (day, expected) in UNTIL_CASES {
        let date = NaiveDate::parse_from_str(day, "%Y-%m-%d").expect("date");
        let actual = ical::until_utc(date);
        if actual != *expected {
            bad.push(format!("until_utc({day}) = {actual}, Node {expected}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert_eq!(ical::until_utc(NaiveDate::from_ymd_opt(2027, 1, 31).unwrap()), "20270131T225959Z");
    assert_eq!(ical::until_utc(NaiveDate::from_ymd_opt(2027, 6, 30).unwrap()), "20270630T215959Z");
}

#[test]
fn parse_schedule_param_matches_node() {
    let mut bad = Vec::new();
    for (input, ok, err) in SCHEDULE_CASES {
        let actual = ical::parse_schedule_param(*input);
        let shown = match &actual {
            Ok(list) => format!("Ok({})", list.iter().map(|s| s.key()).collect::<Vec<_>>().join(",")),
            Err(e) => format!("Err({e})"),
        };
        let expected = match (ok, err) {
            (Some(list), None) => format!("Ok({list})"),
            (None, Some(e)) => format!("Err({e})"),
            _ => unreachable!(),
        };
        if shown != expected {
            bad.push(format!("parse_schedule_param({input:?}) = {shown}, Node {expected}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn is_ical_enabled_matches_node() {
    let mut bad = Vec::new();
    for (input, expected) in ENABLED_CASES {
        let actual = ical::is_ical_enabled(*input);
        if actual != *expected {
            bad.push(format!("is_ical_enabled({input:?}) = {actual}, Node {expected}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn schedule_doc_names_and_constants() {
    assert_eq!(ical::TZID, "Europe/Prague");
    assert_eq!(Schedule::Permanent.doc_name(), "Permanent");
    assert_eq!(Schedule::Actual.doc_name(), "Actual");
    assert_eq!(Schedule::Next.doc_name(), "Next");
    assert_eq!(ical::VTIMEZONE.len(), 17);
    assert_eq!(ical::VTIMEZONE[0], "BEGIN:VTIMEZONE");
    assert_eq!(ical::VTIMEZONE[16], "END:VTIMEZONE");
}

// ---------------------------------------------------------------------------
// module: structure of the generated file (port of the validator in test/ical.test.js)
// ---------------------------------------------------------------------------

fn full_week_snapshot(week_start: &str) -> TimetableSnapshot {
    serde_json::from_str(week_json(week_start)).expect("snapshot")
}

#[test]
fn generated_file_is_a_valid_calendar() {
    let a = full_week_snapshot("2026-11-02");
    let sources = [ScheduleSource { schedule: Schedule::Actual, snapshot: &a }];
    let tt = TimetableRef { kind: "Class", id: "SYN", name: Some("SYN.A") };
    let text = ical::build_calendar(&tt, &sources, &[], utc("2026-11-04T09:00:00Z"), None);

    assert!(text.ends_with("\r\n"));
    assert!(!text.replace("\r\n", "").contains(['\r', '\n']), "only CRLF line ends");
    let physical: Vec<&str> = text.split("\r\n").collect();
    for line in &physical {
        assert!(line.len() <= 75, "{line:?}");
    }
    let mut lines: Vec<String> = Vec::new();
    for line in &physical[..physical.len() - 1] {
        if let Some(rest) = line.strip_prefix(' ') {
            lines.last_mut().expect("continuation after a line").push_str(rest);
        } else {
            lines.push((*line).to_string());
        }
    }
    let begins = lines.iter().filter(|l| l.starts_with("BEGIN:")).count();
    let ends = lines.iter().filter(|l| l.starts_with("END:")).count();
    assert_eq!(begins, ends);
    assert_eq!(lines.first().map(String::as_str), Some("BEGIN:VCALENDAR"));
    assert_eq!(lines.last().map(String::as_str), Some("END:VCALENDAR"));
    let uids: Vec<&String> = lines.iter().filter(|l| l.starts_with("UID:")).collect();
    let mut unique = uids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(uids.len(), unique.len(), "UIDs are unique");
    assert_eq!(uids.len(), 8, "7 lessons + 1 day off");
    for uid in uids {
        assert!(uid.ends_with("@lepsi-rozvrh") && uid[4..].chars().all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c)), "{uid}");
    }
    for line in lines.iter().filter(|l| l.starts_with("DTSTAMP:")) {
        assert_eq!(line, "DTSTAMP:20261104T081500Z");
    }
    // DTEND after DTSTART in every event
    let mut start = String::new();
    for line in &lines {
        if let Some(v) = line.strip_prefix("DTSTART;TZID=Europe/Prague:") {
            start = v.to_string();
        }
        if let Some(v) = line.strip_prefix("DTEND;TZID=Europe/Prague:") {
            assert!(v > start.as_str(), "{v} after {start}");
        }
    }
}

#[test]
fn same_data_gives_the_same_bytes_and_uids_survive_updates() {
    let build = |snapshot: &TimetableSnapshot| {
        let sources = [ScheduleSource { schedule: Schedule::Actual, snapshot }];
        let tt = TimetableRef { kind: "Class", id: "SYN", name: Some("SYN.A") };
        ical::build_calendar(&tt, &sources, &[], utc("2026-11-04T09:00:00Z"), None)
    };
    let a = full_week_snapshot("2026-11-02");
    let b = full_week_snapshot("2026-11-02");
    assert_eq!(build(&a), build(&b));
    let mut c = a.clone();
    c.last_update = Some("2026-11-04T08:30:00.000Z".to_string());
    c.data[0].teacher = "Mgr. Jina".to_string();
    c.data[0].changed = true;
    let uids = |text: &str| -> Vec<String> {
        let mut v: Vec<String> = text.split("\r\n").filter(|l| l.starts_with("UID:")).map(str::to_string).collect();
        v.sort();
        v
    };
    assert_eq!(uids(&build(&a)), uids(&build(&c)));
    assert_ne!(build(&a), build(&c));
}

/// UTC instant of a local DTSTART by the VTIMEZONE rules of the file (last Sunday of March 02:00
/// -> +2, last Sunday of October 03:00 -> +1), computed without chrono-tz.
fn utc_from_vtimezone(local: &str) -> DateTime<Utc> {
    use chrono::{Datelike, NaiveDateTime, TimeDelta};
    let naive = NaiveDateTime::parse_from_str(local, "%Y%m%dT%H%M%S").expect("local time");
    let year = naive.year();
    let last_sunday = |month: u32| {
        let last = NaiveDate::from_ymd_opt(year, month + 1, 1).unwrap().pred_opt().unwrap();
        last - TimeDelta::days(i64::from(last.weekday().num_days_from_sunday()))
    };
    let summer_start = last_sunday(3).and_hms_opt(2, 0, 0).unwrap();
    let summer_end = last_sunday(10).and_hms_opt(3, 0, 0).unwrap();
    let offset = if naive >= summer_start && naive < summer_end { 2 } else { 1 };
    (naive - TimeDelta::hours(offset)).and_utc()
}

#[test]
fn vtimezone_agrees_with_the_zone_database_over_both_dst_changes() {
    use chrono::TimeZone;
    for (a_start, b_start, now) in [("2026-10-19", "2026-10-26", "2026-10-20T09:00:00Z"), ("2027-03-22", "2027-03-29", "2027-03-24T09:00:00Z")] {
        let a = full_week_snapshot(a_start);
        let b = full_week_snapshot(b_start);
        let sources = [ScheduleSource { schedule: Schedule::Actual, snapshot: &a }, ScheduleSource { schedule: Schedule::Next, snapshot: &b }];
        let tt = TimetableRef { kind: "Class", id: "SYN", name: Some("SYN.A") };
        let text = ical::build_calendar(&tt, &sources, &[], utc(now), None);
        let mut checked = 0;
        for line in text.split("\r\n") {
            if let Some(local) = line.strip_prefix("DTSTART;TZID=Europe/Prague:") {
                let naive = chrono::NaiveDateTime::parse_from_str(local, "%Y%m%dT%H%M%S").unwrap();
                let via_db = chrono_tz::Europe::Prague.from_local_datetime(&naive).earliest().unwrap().with_timezone(&Utc);
                assert_eq!(utc_from_vtimezone(local), via_db, "{local}");
                checked += 1;
            }
        }
        assert!(checked >= 12, "{checked}");
    }
}

// ---------------------------------------------------------------------------
// route: conditional requests, methods, failures
// ---------------------------------------------------------------------------

fn base_docs() -> [(&'static str, &'static str); 3] {
    [("timetables/Class_SYN_Actual", D_BASE_ACTUAL), ("timetables/Class_SYN_Next", D_BASE_NEXT), ("timetables/Class_SYN_Permanent", D_BASE_PERMANENT)]
}

async fn base_state() -> TestState {
    seeded_state(&base_docs(), &[], "2026-11-04T09:00:00Z").await
}

const URI: &str = "/api/ical/Class/SYN.ics";

#[tokio::test]
async fn etag_headers_of_a_200() {
    let t = base_state().await;
    let r = get(&t.state, URI).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header(header::CONTENT_TYPE).as_deref(), Some("text/calendar; charset=utf-8"));
    assert_eq!(r.header(header::CONTENT_DISPOSITION).as_deref(), Some("inline; filename=\"rozvrh-Class-SYN.ics\""));
    assert_eq!(r.header(header::CACHE_CONTROL).as_deref(), Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"));
    assert_eq!(routes::ical::CACHE_CONTROL, "public, max-age=900, s-maxage=900, stale-while-revalidate=3600");
    let etag = r.header(header::ETAG).expect("etag");
    assert!(etag.starts_with(&format!("W/\"{:x}-", r.body.len())), "{etag}");
    // stable for the same data, different for different data
    let again = get(&t.state, URI).await;
    assert_eq!(again.header(header::ETAG).as_deref(), Some(etag.as_str()));
    let other = get(&t.state, "/api/ical/Class/SYN.ics?schedule=next").await;
    assert_ne!(other.header(header::ETAG), Some(etag));
}

/// (name, request headers, expected status) probed against Express 5 on the same document.
async fn conditional(headers_for: impl Fn(&str) -> Vec<(String, String)>, expected: u16, label: &str) {
    let t = base_state().await;
    let first = get(&t.state, URI).await;
    let etag = first.header(header::ETAG).expect("etag");
    let owned = headers_for(&etag);
    let borrowed: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let r = call(&t.state, Method::GET, URI, &borrowed).await;
    assert_eq!(r.status.as_u16(), expected, "{label}");
    if expected == 304 {
        assert!(r.body.is_empty(), "{label}: 304 has no body");
        assert_eq!(r.header(header::ETAG).as_deref(), Some(etag.as_str()), "{label}");
        assert_eq!(r.header(header::CACHE_CONTROL).as_deref(), Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"), "{label}");
        assert_eq!(r.header(header::CONTENT_DISPOSITION).as_deref(), Some("inline; filename=\"rozvrh-Class-SYN.ics\""), "{label}");
        assert!(r.headers.get(header::CONTENT_TYPE).is_none(), "{label}: Express drops Content-Type from a 304");
    } else {
        assert_eq!(r.body, first.body, "{label}");
    }
}

fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect()
}

#[tokio::test]
async fn if_none_match_exact_etag_is_304() {
    conditional(|e| h(&[("if-none-match", e)]), 304, "exact").await;
}

#[tokio::test]
async fn not_modified_carries_no_content_length() {
    // Express drops Content-Type, Content-Length and Transfer-Encoding from a 304.
    let t = base_state().await;
    let etag = get(&t.state, URI).await.header(header::ETAG).expect("etag");
    let r = call(&t.state, Method::GET, URI, &[("if-none-match", &etag)]).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert_eq!(r.header(header::CONTENT_LENGTH), None);
}

#[tokio::test]
async fn if_none_match_strong_form_of_the_tag_is_304() {
    conditional(|e| h(&[("if-none-match", &e[2..])]), 304, "strong form").await;
}

#[tokio::test]
async fn if_none_match_list_is_304() {
    conditional(|e| h(&[("if-none-match", &format!("\"x\", {e}"))]), 304, "list").await;
    conditional(|e| h(&[("if-none-match", &format!("\"x\",{e}"))]), 304, "list without space").await;
}

#[tokio::test]
async fn if_none_match_star_is_304() {
    conditional(|_| h(&[("if-none-match", "*")]), 304, "star").await;
}

#[tokio::test]
async fn if_none_match_other_tag_is_200() {
    conditional(|_| h(&[("if-none-match", "W/\"nope\"")]), 200, "other").await;
}

#[tokio::test]
async fn if_none_match_empty_is_200() {
    conditional(|_| h(&[("if-none-match", "")]), 200, "empty").await;
}

#[tokio::test]
async fn no_cache_request_is_never_304() {
    conditional(|e| h(&[("if-none-match", e), ("cache-control", "no-cache")]), 200, "no-cache").await;
    conditional(|e| h(&[("if-none-match", e), ("cache-control", "max-age=0, no-cache")]), 200, "max-age=0, no-cache").await;
}

#[tokio::test]
async fn other_cache_control_request_values_do_not_disable_304() {
    conditional(|e| h(&[("if-none-match", e), ("cache-control", "max-age=0")]), 304, "max-age=0").await;
    conditional(|e| h(&[("if-none-match", e), ("cache-control", "No-Cache")]), 304, "No-Cache (case sensitive in Express)").await;
    conditional(|e| h(&[("if-none-match", e), ("cache-control", "no-cache-x")]), 304, "no-cache-x").await;
}

#[tokio::test]
async fn if_modified_since_alone_is_200() {
    conditional(|_| h(&[("if-modified-since", "Wed, 21 Oct 2037 07:28:00 GMT")]), 200, "ims").await;
    conditional(|_| h(&[("if-none-match", "W/\"nope\""), ("if-modified-since", "Wed, 21 Oct 2037 07:28:00 GMT")]), 200, "inm + ims").await;
}

#[tokio::test]
async fn head_request_has_the_get_headers_and_no_body() {
    let t = base_state().await;
    let get_reply = get(&t.state, URI).await;
    let head = call(&t.state, Method::HEAD, URI, &[]).await;
    assert_eq!(head.status, StatusCode::OK);
    assert!(head.body.is_empty());
    for name in [header::CONTENT_TYPE, header::CONTENT_DISPOSITION, header::CACHE_CONTROL, header::ETAG] {
        assert_eq!(head.header(name.clone()), get_reply.header(name.clone()), "{name}");
    }
    let etag = get_reply.header(header::ETAG).unwrap();
    let head_304 = call(&t.state, Method::HEAD, URI, &[("if-none-match", &etag)]).await;
    assert_eq!(head_304.status, StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn post_is_not_found_like_in_express() {
    let t = base_state().await;
    let r = call(&t.state, Method::POST, URI, &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "Express answers 404 (Cannot POST), not 405");
}

#[tokio::test]
async fn conditional_headers_do_not_turn_errors_into_304() {
    let t = base_state().await;
    for uri in ["/api/ical/Hacker/SYN.ics", "/api/ical/Class/NOPE.ics", "/api/ical/Class/SYN.ics?schedule=x"] {
        let r = call(&t.state, Method::GET, uri, &[("if-none-match", "*")]).await;
        assert_ne!(r.status, StatusCode::NOT_MODIFIED, "{uri}");
    }
}

#[tokio::test]
async fn changed_data_changes_the_etag_and_the_body() {
    let t = base_state().await;
    let before = get(&t.state, URI).await;
    let mut doc: Value = serde_json::from_str(D_BASE_ACTUAL).unwrap();
    doc["data"][0]["subject"] = Value::String("Zeměpis".to_string());
    doc["lastUpdate"] = Value::String("2026-11-04T08:45:00.000Z".to_string());
    t.store.set("timetables/Class_SYN_Actual", doc).await.unwrap();
    let after = get(&t.state, URI).await;
    assert_ne!(before.header(header::ETAG), after.header(header::ETAG));
    assert!(after.text().contains("SUMMARY:Zeměpis"));
    let stale = call(&t.state, Method::GET, URI, &[("if-none-match", &before.header(header::ETAG).unwrap())]).await;
    assert_eq!(stale.status, StatusCode::OK);
}

#[tokio::test]
async fn dtstamp_comes_from_the_state_clock_when_last_update_is_unusable() {
    let t = seeded_state(&[("timetables/Class_SYN_Actual", D_BASE_ACTUAL_NO_STAMP)], &[], "2026-12-24T13:14:15.678Z").await;
    let r = get(&t.state, "/api/ical/Class/SYN.ics?schedule=actual").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.text().contains("DTSTAMP:20261224T131415Z\r\n"));
}

struct FailingStore;

#[async_trait]
impl Store for FailingStore {
    async fn get_doc(&self, _path: &str) -> AppResult<Option<Doc>> {
        Err(AppError::Store("boom".into()))
    }
    async fn list(&self, _collection: &str, _query: Query) -> AppResult<Vec<Doc>> {
        Err(AppError::Store("boom".into()))
    }
    async fn count(&self, _collection: &str, _query: Query) -> AppResult<usize> {
        Err(AppError::Store("boom".into()))
    }
    async fn commit(&self, _writes: Vec<Write>, _preconditions: Vec<Precondition>) -> AppResult<bool> {
        Err(AppError::Store("boom".into()))
    }
    async fn add(&self, _collection: &str, _data: Value) -> AppResult<String> {
        Err(AppError::Store("boom".into()))
    }
}

#[tokio::test]
async fn store_failure_is_500_with_the_node_body() {
    let t = base_state().await;
    let state = AppState { store: Arc::new(FailingStore), ..t.state.clone() };
    let r = get(&state, URI).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(r.text(), r#"{"error":"Failed to build calendar"}"#);
    assert_eq!(r.header(header::CONTENT_TYPE).as_deref(), Some("application/json; charset=utf-8"));
}

#[tokio::test]
async fn disabled_export_does_not_read_the_store() {
    let t = base_state().await;
    let mut raw = HashMap::new();
    raw.insert("ICAL_ENABLED".to_string(), "false".to_string());
    let state = AppState { store: Arc::new(FailingStore), config: Arc::new(Config::from_map(raw)), ..t.state.clone() };
    let r = get(&state, URI).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.text(), r#"{"error":"iCal export je vypnutý"}"#);
}

#[tokio::test]
async fn invalid_input_does_not_read_the_store() {
    let t = base_state().await;
    let state = AppState { store: Arc::new(FailingStore), ..t.state.clone() };
    for (uri, message) in [
        ("/api/ical/Hacker/SYN.ics", "Invalid timetable type or id"),
        ("/api/ical/Class/SYN.ics?schedule=x", "schedule must be permanent, actual, next or actual,next"),
        ("/api/ical/Class/SYN.ics?schedule=permanent,next", "permanent cannot be combined with actual/next"),
        ("/api/ical/Class/SYN.ics?group=%3C", "Invalid group"),
    ] {
        let r = get(&state, uri).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(r.text(), format!("{{\"error\":\"{message}\"}}"), "{uri}");
    }
}

#[tokio::test]
async fn store_failure_in_one_of_several_documents_is_500() {
    // a store that reads fine for the first document and fails for the second
    struct HalfFailing(Arc<dyn Store>);
    #[async_trait]
    impl Store for HalfFailing {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            if path.ends_with("_Next") {
                return Err(AppError::Store("boom".into()));
            }
            self.0.get_doc(path).await
        }
        async fn list(&self, c: &str, q: Query) -> AppResult<Vec<Doc>> {
            self.0.list(c, q).await
        }
        async fn count(&self, c: &str, q: Query) -> AppResult<usize> {
            self.0.count(c, q).await
        }
        async fn commit(&self, w: Vec<Write>, p: Vec<Precondition>) -> AppResult<bool> {
            self.0.commit(w, p).await
        }
        async fn add(&self, c: &str, d: Value) -> AppResult<String> {
            self.0.add(c, d).await
        }
    }
    let t = base_state().await;
    let state = AppState { store: Arc::new(HalfFailing(t.state.store.clone())), ..t.state.clone() };
    let r = get(&state, URI).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(r.text(), r#"{"error":"Failed to build calendar"}"#);
    let only_actual = get(&state, "/api/ical/Class/SYN.ics?schedule=actual").await;
    assert_eq!(only_actual.status, StatusCode::OK);
}

#[tokio::test]
async fn the_test_port_of_the_node_route_test() {
    // test/ical.test.js: GET /api/ical: permanent, group, input errors, missing timetable, switch-off
    let t = base_state().await;
    let perm = get(&t.state, "/api/ical/Class/SYN.ics?schedule=permanent&group=2.sk").await;
    assert_eq!(perm.status, StatusCode::OK);
    let text = perm.text();
    assert!(text.contains("RRULE:FREQ=WEEKLY;UNTIL="));
    assert!(!text.contains("(1.sk)"));
    assert_eq!(get(&t.state, "/api/ical/Hacker/SYN.ics").await.status, StatusCode::BAD_REQUEST);
    assert_eq!(get(&t.state, "/api/ical/Class/SYN.ics?schedule=permanent,next").await.status, StatusCode::BAD_REQUEST);
    assert_eq!(get(&t.state, "/api/ical/Class/SYN.ics?group=%3Cscript%3E").await.status, StatusCode::BAD_REQUEST);
    assert_eq!(get(&t.state, "/api/ical/Class/NOPE.ics").await.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&t.state, "/api/ical/Class/SYN").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn both_weeks_contain_the_dates_of_this_and_next_week() {
    let t = base_state().await;
    let text = get(&t.state, URI).await.text();
    assert!(text.contains("DTSTART;TZID=Europe/Prague:20261102T080000"));
    assert!(text.contains("DTSTART;TZID=Europe/Prague:20261109T080000"));
}

// ---- generated from the Node implementation (backend/ical.js, routes/ical.js on Express 5) ----

const D1: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D2: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-10-19","data":[{"day":0,"dayName":"po","date":"2026-10-19","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-10-19","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-10-19","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-10-20","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-10-20","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-10-22","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-10-23","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-10-21","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D3: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-10-26","data":[{"day":0,"dayName":"po","date":"2026-10-26","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-10-26","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-10-26","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-10-27","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-10-27","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-10-29","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-10-30","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-10-28","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D4: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2027-03-22","data":[{"day":0,"dayName":"po","date":"2027-03-22","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-03-22","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-03-22","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-03-23","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2027-03-23","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2027-03-25","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2027-03-26","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2027-03-24","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D5: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2027-03-29","data":[{"day":0,"dayName":"po","date":"2027-03-29","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-03-29","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-03-29","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-03-30","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2027-03-30","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2027-04-01","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2027-04-02","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2027-03-31","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D6: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-09","data":[{"day":0,"dayName":"po","date":"2026-11-09","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-12","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-13","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-11","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D7: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Permanent","weekStart":null,"data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Fyzika","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"x","description":"x"}},{"day":4,"dayName":"pá","date":null,"hour":6,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U106","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D8: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Permanent","weekStart":null,"data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Ok","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":2,"subject":"Odpadá","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"removed","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":null,"hour":3,"subject":"Absence","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"absent","changed":false,"changeInfo":null},{"day":5,"dayName":"","date":null,"hour":3,"subject":"Sobota","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":-1,"dayName":"","date":null,"hour":3,"subject":"Neznámý den","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":null,"hour":13,"subject":"Hodina 13","teacher":"Ing. Synt. Učitelka","room":"U113","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":null,"hour":-1,"subject":"Hodina -1","teacher":"Ing. Synt. Učitelka","room":"U99","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":null,"hour":0,"subject":"Nultá","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":null,"hour":12,"subject":"Dvanáctá","teacher":"Ing. Synt. Učitelka","room":"U112","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D9: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Permanent","weekStart":null,"data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"A","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"r","description":"d"}},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"B","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"C","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"D","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1. sk","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D10: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Permanent","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Fyzika","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"x","description":"x"}},{"day":4,"dayName":"pá","date":null,"hour":6,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U106","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[{"day":0,"date":"2026-11-02","name":"volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D11: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Celá","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"G1","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"G2","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":3,"subject":"Celá třída","teacher":"Ing. Synt. Učitelka","room":"U103","group":"celá třída","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":1,"subject":"Pop","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1. skupina","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":2,"subject":"Pop2","teacher":"Ing. Synt. Učitelka","room":"U102","group":"Skupina 2","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Kód","teacher":"Ing. Synt. Učitelka","room":"U103","group":"sk1 - 1. skupina","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":4,"subject":"Kód2","teacher":"Ing. Synt. Učitelka","room":"U104","group":"sk2","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":1,"subject":"Tv","teacher":"Ing. Synt. Učitelka","room":"U101","group":"TVk1","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":2,"subject":"Tv2","teacher":"Ing. Synt. Učitelka","room":"U102","group":"TVDi","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":3,"subject":"Ak","teacher":"Ing. Synt. Učitelka","room":"U103","group":"ak2","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":4,"subject":"Žluťoučký","teacher":"Ing. Synt. Učitelka","room":"U104","group":"Žluťoučká skupina","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-11-05","hour":1,"subject":"Prázdná","teacher":"Ing. Synt. Učitelka","room":"U101","group":"","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D12: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[],"daysOff":[{"day":0,"date":"2026-11-02","name":"státní svátek"},{"day":1,"date":"2026-11-03","name":""},{"day":2,"date":"2026-11-04","name":"Čárky, středníky; zpětné \\ lomítko"},{"day":3,"date":null,"name":"bez data"},{"day":4,"name":"bez klíče date"},{"day":4,"date":"2026-11-06","name":"x"},{"day":4,"date":"2026-11-06","name":"x"},{"day":4,"date":"2026-12-31","name":"Silvestr"},{"day":4,"date":"2028-02-28","name":"přestupný rok"},{"day":4,"date":"2026-11-30","name":"konec měsíce"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D13: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[{"day":0,"date":"2026-11-02","name":"volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D14: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-09","data":[],"daysOff":[{"day":0,"date":"2026-11-09","name":"volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D15: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Změněná","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"raw text","description":"popis"}},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Jen raw","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"jen raw","description":""}},{"day":0,"dayName":"po","date":null,"hour":3,"subject":"Prázdná změna","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"","description":""}},{"day":0,"dayName":"po","date":null,"hour":4,"subject":"Bez info","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":5,"subject":"Zrušená","teacher":"Ing. Synt. Učitelka","room":"U105","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":0,"dayName":"po","date":null,"hour":6,"subject":"Absence","teacher":"Ing. Synt. Učitelka","room":"U106","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Absence","description":"Jan (omluven)"}},{"day":0,"dayName":"po","date":null,"hour":7,"subject":"Zrušená bez info","teacher":"Ing. Synt. Učitelka","room":"U107","group":null,"theme":null,"type":"removed","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":1,"subject":"Změněná","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"r","description":"d"}},{"day":1,"dayName":"út","date":null,"hour":1,"subject":"Zrušená","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"r","description":"d"}},{"day":1,"dayName":"út","date":null,"hour":1,"subject":"Zrušená znovu","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"removed","changed":true,"changeInfo":null},{"day":2,"dayName":"st","date":null,"hour":1,"subject":"Normální typ","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":null,"hour":2,"subject":"Cizí typ","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"exam","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D16: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Bez místnosti","teacher":"Ing. Synt. Učitelka","room":null,"group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Prázdná místnost","teacher":"Ing. Synt. Učitelka","room":"","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":3,"subject":"Bez učitele","teacher":"","room":"U103","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":4,"subject":"","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":5,"subject":"","teacher":"","room":null,"group":"1.sk","theme":"jen téma","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":6,"subject":"Vše prázdné","teacher":"","room":null,"group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":7,"subject":"Mezery","teacher":" ","room":" ","group":null,"theme":" ","type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D17: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D18: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-09","data":[],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D19: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Permanent","weekStart":null,"data":[],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D20: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"a","teacher":"Ing. Synt. Učitelka","room":"U101","group":"Žluťoučká","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"b","teacher":"Ing. Synt. Učitelka","room":"U102","group":"Čj/Aj","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":3,"subject":"c","teacher":"Ing. Synt. Učitelka","room":"U103","group":"ß-Ł-ø-Đ","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":4,"subject":"d","teacher":"Ing. Synt. Učitelka","room":"U104","group":"  ","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":5,"subject":"e","teacher":"Ing. Synt. Učitelka","room":"U105","group":"a  b   c","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":6,"subject":"f","teacher":"Ing. Synt. Učitelka","room":"U106","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":7,"subject":"g","teacher":"Ing. Synt. Učitelka","room":"U107","group":"é","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":8,"subject":"h","teacher":"Ing. Synt. Učitelka","room":"U108","group":"́","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":1,"subject":"i","teacher":"Ing. Synt. Učitelka","room":"U101","group":"日本語","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":2,"subject":"j","teacher":"Ing. Synt. Učitelka","room":"U102","group":"😀","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"k","teacher":"Ing. Synt. Učitelka","room":"U103","group":"ÀÁÂÃÄÅÇÈÉÊËÌÍÎÏÑÒÓÔÕÖÙÚÛÜÝ","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":4,"subject":"l","teacher":"Ing. Synt. Učitelka","room":"U104","group":"ĀĂĄĆĈĊČĎĒĔĖĘĚĜĞĠĢĤĨĪĬĮİĴĶĹĻĽŃŅŇŌŎŐŔŖŘŚŜŞŠŢŤŨŪŬŮŰŲŴŶŸŹŻŽ","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D21: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"A","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"B","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"C","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"X1","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"removed","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"X2","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"absent","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"G","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a b","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D22: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"G","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"H","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"I","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a  b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"J","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a/b","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D23: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P0","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a_b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P1","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a-b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P2","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P3","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a.b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P4","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a,b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P5","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a(b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P6","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a+b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P7","teacher":"Ing. Synt. Učitelka","room":"U101","group":"_x","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P8","teacher":"Ing. Synt. Učitelka","room":"U101","group":".x","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P9","teacher":"Ing. Synt. Učitelka","room":"U101","group":"-x","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"P10","teacher":"Ing. Synt. Učitelka","room":"U101","group":" x","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D24: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"A","teacher":"Ing. Synt. Učitelka","room":"U101","group":"h1","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":11,"subject":"B","teacher":"Ing. Synt. Učitelka","room":"U111","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"C","teacher":"Ing. Synt. Učitelka","room":"U101","group":"-","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D25: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"a","teacher":"Ing. Synt. Učitelka","room":"U101","group":"ǎǐǒǔ","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D26: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"a","teacher":"Ing. Synt. Učitelka","room":"U101","group":"ếḃṡ","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D27: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"a","teacher":"Ing. Synt. Učitelka","room":"U101","group":"ǅǆ","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D28: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"a","teacher":"Ing. Synt. Učitelka","room":"U101","group":"Œæđłħ","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D29: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":2,"subject":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","teacher":"Ing. Synt. Učitelka","room":"U102","group":"g1","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":3,"subject":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","teacher":"Ing. Synt. Učitelka","room":"U103","group":"g2","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":5,"subject":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","teacher":"Ing. Synt. Učitelka","room":"U105","group":"g4","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":6,"subject":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","teacher":"Ing. Synt. Učitelka","room":"U106","group":"g5","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":7,"subject":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","teacher":"Ing. Synt. Učitelka","room":"U107","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":8,"subject":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","teacher":"Ing. Synt. Učitelka","room":"U108","group":"g7","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-11-05","hour":9,"subject":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","teacher":"Ing. Synt. Učitelka","room":"U109","group":"g8","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":10,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U110","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":11,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U111","group":"g10","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":12,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U112","group":"g11","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":1,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-11-05","hour":2,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U102","group":"g13","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":3,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U103","group":"g14","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":4,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":5,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U105","group":"g16","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":6,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U106","group":"g17","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-11-05","hour":7,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U107","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":8,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U108","group":"g19","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":9,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U109","group":"g20","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":10,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U110","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":11,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U111","group":"g22","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-11-05","hour":12,"subject":"žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž","teacher":"Ing. Synt. Učitelka","room":"U112","group":"g23","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":1,"subject":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","teacher":"Ing. Synt. Učitelka","room":"U102","group":"g25","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","teacher":"Ing. Synt. Učitelka","room":"U103","group":"g26","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":4,"subject":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-11-05","hour":5,"subject":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","teacher":"Ing. Synt. Učitelka","room":"U105","group":"g28","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":6,"subject":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","teacher":"Ing. Synt. Učitelka","room":"U106","group":"g29","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":7,"subject":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","teacher":"Ing. Synt. Učitelka","room":"U107","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":8,"subject":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","teacher":"Ing. Synt. Učitelka","room":"U108","group":"g31","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":9,"subject":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","teacher":"Ing. Synt. Učitelka","room":"U109","group":"g32","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-11-05","hour":10,"subject":"€€€€€€€€€€€€€€€€€€€€","teacher":"Ing. Synt. Učitelka","room":"U110","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":11,"subject":"€€€€€€€€€€€€€€€€€€€€€","teacher":"Ing. Synt. Učitelka","room":"U111","group":"g34","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":12,"subject":"€€€€€€€€€€€€€€€€€€€€€€","teacher":"Ing. Synt. Učitelka","room":"U112","group":"g35","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":1,"subject":"€€€€€€€€€€€€€€€€€€€€€€€","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":2,"subject":"€€€€€€€€€€€€€€€€€€€€€€€€","teacher":"Ing. Synt. Učitelka","room":"U102","group":"g37","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-11-05","hour":3,"subject":"€€€€€€€€€€€€€€€€€€€€€€€€€","teacher":"Ing. Synt. Učitelka","room":"U103","group":"g38","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":4,"subject":"€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":5,"subject":"€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€","teacher":"Ing. Synt. Učitelka","room":"U105","group":"g40","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":6,"subject":"€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€","teacher":"Ing. Synt. Učitelka","room":"U106","group":"g41","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D30: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět","teacher":"Prof. ŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠ","room":"Učebna č. řřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřř","group":null,"theme":"Téma, ěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěě; konec\nnový řádek\r\nwindows\rmac","type":"atom","changed":true,"changeInfo":{"raw":"x","description":"Změna ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,ž,"}}],"daysOff":[{"day":0,"date":"2026-11-03","name":"Volno ůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůů"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D31: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"a\\b;c,d\ne\r\nf\rg","teacher":"Ing. A, B; C\\D","room":"R\\;,\n","group":"g,1;2\\3","theme":"t\r\n\r\nu","type":"atom","changed":true,"changeInfo":{"raw":"r;,\\","description":"d;,\\\n"}},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"\\\\","teacher":",,,,","room":";;;;","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":3,"subject":"\n","teacher":"\r\n","room":"\r","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[{"day":0,"date":"2026-11-03","name":"a\\b;c,d\ne"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D32: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-17","hour":1,"subject":"S datem","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Bez data týden","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":null,"hour":2,"subject":"Středa bez data","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"","hour":2,"subject":"Pátek prázdné datum","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":-1,"dayName":"","date":null,"hour":3,"subject":"Den -1","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":5,"dayName":"","date":null,"hour":3,"subject":"Den 5","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":6,"dayName":"","date":null,"hour":3,"subject":"Den 6","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":13,"subject":"Hodina 13","teacher":"Ing. Synt. Učitelka","room":"U113","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":-1,"subject":"Hodina -1","teacher":"Ing. Synt. Učitelka","room":"U99","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":0,"subject":"Hodina 0","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":12,"subject":"Hodina 12","teacher":"Ing. Synt. Učitelka","room":"U112","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-12-31","hour":4,"subject":"Přes měsíc","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2028-02-29","hour":5,"subject":"Přestupný","teacher":"Ing. Synt. Učitelka","room":"U105","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D33: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":null,"data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S datem","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Bez data","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D34: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S datem","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Bez data","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D35: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-12-28","data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"a","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":null,"hour":1,"subject":"b","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":null,"hour":1,"subject":"c","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D36: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"not-a-date","data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Bez data","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"S datem","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D37: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D38: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00Z"}"###;
const D39: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T09:15:00+01:00"}"###;
const D40: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-03T22:15:00-10:00"}"###;
const D41: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04"}"###;
const D42: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[]}"###;
const D43: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":null}"###;
const D44: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"not a date"}"###;
const D45: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":""}"###;
const D46: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.123456Z"}"###;
const D47: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15Z"}"###;
const D48: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11"}"###;
const D49: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"Wed, 04 Nov 2026 08:15:00 GMT"}"###;
const D50: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:60Z"}"###;
const D51: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"0001-01-01T00:00:00Z"}"###;
const D52: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"9999-12-31T23:59:59.999Z"}"###;
const D53: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-09","data":[{"day":0,"dayName":"po","date":"2026-11-09","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-12","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-13","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-11","name":"ředitelské volno"}],"lastUpdate":"2026-11-03T07:00:00.000Z"}"###;
const D54: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S0","teacher":"Ing. Synt. Učitelka","room":"U101","group":"b","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S1","teacher":"Ing. Synt. Učitelka","room":"U101","group":"B","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S2","teacher":"Ing. Synt. Učitelka","room":"U101","group":"a","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S3","teacher":"Ing. Synt. Učitelka","room":"U101","group":"A","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S4","teacher":"Ing. Synt. Učitelka","room":"U101","group":"č","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S5","teacher":"Ing. Synt. Učitelka","room":"U101","group":"c","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S6","teacher":"Ing. Synt. Učitelka","room":"U101","group":"Č","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S7","teacher":"Ing. Synt. Učitelka","room":"U101","group":"ca","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S8","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S9","teacher":"Ing. Synt. Učitelka","room":"U101","group":"10.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S10","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S11","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S12","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1 sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S13","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S14","teacher":"Ing. Synt. Učitelka","room":"U101","group":"","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S15","teacher":"Ing. Synt. Učitelka","room":"U101","group":"á","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S16","teacher":"Ing. Synt. Učitelka","room":"U101","group":"z","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S17","teacher":"Ing. Synt. Učitelka","room":"U101","group":"ž","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S18","teacher":"Ing. Synt. Učitelka","room":"U101","group":"Z","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S19","teacher":"Ing. Synt. Učitelka","room":"U101","group":"ab","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S20","teacher":"Ing. Synt. Učitelka","room":"U101","group":"é","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S21","teacher":"Ing. Synt. Učitelka","room":"U101","group":"e","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S22","teacher":"Ing. Synt. Učitelka","room":"U101","group":"E","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"S23","teacher":"Ing. Synt. Učitelka","room":"U101","group":"ě","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D55: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":4,"dayName":"pá","date":"2026-11-06","hour":2,"subject":"pá2","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":5,"subject":"po5","teacher":"Ing. Synt. Učitelka","room":"U105","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-11-04","hour":1,"subject":"st1","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"po1","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":1,"subject":"pá1","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"po1b","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":0,"subject":"po0","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":12,"subject":"út12","teacher":"Ing. Synt. Učitelka","room":"U112","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":2,"subject":"út2","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D56: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"první","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"druhá","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"třetí","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D57: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"z","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"y","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"x","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D58: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"M","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D59: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Next","weekStart":"2026-11-09","data":[{"day":0,"dayName":"po","date":"2026-11-09","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-12","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-13","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D60: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Permanent","weekStart":null,"data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":null,"hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":null,"hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[],"lastUpdate":"2026-09-01T05:00:00.000Z"}"###;
const D61: &str = r###"{"type":"Teacher","id":"AB","name":"Příklad Ab","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D62: &str = r###"{"type":"Room","id":"U101","name":"U101","scheduleType":"Actual","weekStart":"2026-11-09","data":[{"day":0,"dayName":"po","date":"2026-11-09","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-12","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-13","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-11","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D63: &str = r###"{"type":"Class","id":"SYN","name":"Jiné jméno","scheduleType":"Next","weekStart":"2026-11-09","data":[{"day":0,"dayName":"po","date":"2026-11-09","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-12","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-13","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-11","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D64: &str = r###"{"type":"Class","id":"SYN","name":"Z Actual","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D65: &str = r###"{"type":"Class","id":"SYN","name":"Z Next","scheduleType":"Actual","weekStart":"2026-11-09","data":[{"day":0,"dayName":"po","date":"2026-11-09","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-09","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-10","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-12","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-13","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-11","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D66: &str = r###"{"type":"Class","id":"SYN","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D67: &str = r###"{"type":"Class","id":"SYN","name":"","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D68: &str = r###"{"type":"Class","id":"SYN","name":null,"scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D69: &str = r###"{"type":"Class","id":"SYN","name":5,"scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D70: &str = r###"{"type":"Class","id":"SYN","name":0,"scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D71: &str = r###"{"type":"Class","id":"SYN","name":"A, B; C\\D","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D72: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}]}"###;
const D73: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D74: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D75: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"r","description":"d"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D76: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D77: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"description":"jen popis"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D78: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"jen raw"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D79: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"raw","description":null}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D80: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":null,"description":"d"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D81: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":5,"description":7}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D82: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Změna","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"r","description":"d","extra":[1,2],"nested":{"a":1}}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D83: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","hour":1,"subject":"Mat","teacher":"X","room":"U1","group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D84: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D85: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D86: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D87: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D88: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","type":"atom","changed":false}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D89: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D90: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D91: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D92: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D93: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D94: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Ok","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D95: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D96: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"dayName":"po","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D97: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":null,"date":"2026-11-02","hour":1,"subject":null,"teacher":null,"room":"U101","group":null,"theme":null,"type":null,"changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D98: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":null,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D99: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":12,"group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D100: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":5,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D101: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":7,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D102: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":3,"teacher":1,"room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D103: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":0,"teacher":0,"room":0,"group":0,"theme":0,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D104: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":true,"group":true,"theme":false,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D105: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":5,"changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D106: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null,"color":"#fff","id":12,"nested":{"a":[1,2]},"nothing":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D107: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z","lessonCount":1,"foo":"bar","nested":{"a":1}}"###;
const D108: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":null,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"x","teacher":"Ing. Synt. Učitelka","room":"U102","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D109: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D110: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":null,"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D111: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D112: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":0,"date":"2026-11-02"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D113: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":0,"date":"2026-11-02","name":null}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D114: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":0,"date":"2026-11-02","name":5}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D115: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":0,"name":"volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D116: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":0,"date":null,"name":"volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D117: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":0,"date":"2026-11-02","name":"volno","extra":1}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D118: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":null,"hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":null,"hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D119: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":null,"data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D120: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":null,"data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":null,"hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":null,"hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D121: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"","data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":null,"hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":null,"hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D122: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":null,"hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":null,"hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D123: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D124: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":null,"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D125: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[],"daysOff":[{"day":2,"date":"2026-11-04","name":"ředitelské volno"}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D126: &str = r###"{}"###;
const D127: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.123Z"}"###;
const D128: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":{"$timestamp":"2026-11-04T08:15:00.000Z"}}"###;
const D129: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":null}"###;
const D130: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":1793780100000}"###;
const D131: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"garbage"}"###;
const D132: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04"}"###;
const D133: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Permanent","weekStart":null,"data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Fyzika","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"x","description":"x"}},{"day":4,"dayName":"pá","date":null,"hour":6,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U106","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[]}"###;
const D134: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Permanent","data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":3,"subject":"Fyzika","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"x","description":"x"}},{"day":4,"dayName":"pá","date":null,"hour":6,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U106","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null}],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D135: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Permanent","weekStart":null,"data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Databázové systémy","teacher":"Ing. Synt. Učitelka","room":"U102","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Fyzika","teacher":"Mgr. Zástup","room":"U103","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování; za Ing. Synt. Učitelku, učebna změněna","description":"Suplování; za Ing. Synt. Učitelku, učebna změněna"}},{"day":1,"dayName":"út","date":"2026-11-03","hour":3,"subject":"Chemie","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"čt","date":"2026-11-05","hour":4,"subject":"Český jazyk a literatura","teacher":"Ing. Synt. Učitelka","room":"U104","group":null,"theme":"Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů","type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Tělesná výchova","teacher":"Ing. Synt. Učitelka","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Exkurze","description":"Exkurze"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D136: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Programování","teacher":"Ing. Synt. Učitelka","room":"U102","group":"1.sk","theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D137: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":4,"dayName":"pá","date":"2026-11-06","hour":0,"subject":"Jan Příkladný","teacher":"","room":"U100","group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Absence","description":"jan příkladný (nemoc)"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D138: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":null,"data":[{"day":-1,"dayName":"","date":null,"hour":3,"subject":"Legacy","teacher":"Ing. Synt. Učitelka","room":"U103","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D139: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":null,"data":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Legacy","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":2,"subject":"Legacy 2","teacher":"Ing. Synt. Učitelka","room":null,"group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D140: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Žluťoučký kůň","teacher":"Mgr. Řehoř Šťastný","room":"Učebna č. 5","group":"Žluťoučká","theme":"Úpěl ďábelské ódy","type":"atom","changed":true,"changeInfo":{"raw":"Čekání","description":"Přesun do učebny č. 9"}}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D141: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 0","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 1","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 2","teacher":"Ing. Synt. Učitelka","room":"U101","group":"3.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 3","teacher":"Ing. Synt. Učitelka","room":"U101","group":"4.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 4","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 5","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 6","teacher":"Ing. Synt. Učitelka","room":"U101","group":"3.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 7","teacher":"Ing. Synt. Učitelka","room":"U101","group":"4.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 8","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 9","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 10","teacher":"Ing. Synt. Učitelka","room":"U101","group":"3.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 11","teacher":"Ing. Synt. Učitelka","room":"U101","group":"4.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 12","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 13","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 14","teacher":"Ing. Synt. Učitelka","room":"U101","group":"3.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 15","teacher":"Ing. Synt. Učitelka","room":"U101","group":"4.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 16","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 17","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 18","teacher":"Ing. Synt. Učitelka","room":"U101","group":"3.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 19","teacher":"Ing. Synt. Učitelka","room":"U101","group":"4.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 20","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 21","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 22","teacher":"Ing. Synt. Učitelka","room":"U101","group":"3.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 23","teacher":"Ing. Synt. Učitelka","room":"U101","group":"4.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 24","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 25","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 26","teacher":"Ing. Synt. Učitelka","room":"U101","group":"3.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 27","teacher":"Ing. Synt. Učitelka","room":"U101","group":"4.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 28","teacher":"Ing. Synt. Učitelka","room":"U101","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Předmět 29","teacher":"Ing. Synt. Učitelka","room":"U101","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;
const D142: &str = r###"{"type":"Class","id":"SYN","name":"SYN.A","scheduleType":"Actual","weekStart":"2026-11-02","data":[null,{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Matematika","teacher":"Ing. Synt. Učitelka","room":"U101","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}],"daysOff":[],"lastUpdate":"2026-11-04T08:15:00.000Z"}"###;

const B1: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B2: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_19-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261019T080000",
    "DTEND;TZID=Europe/Prague:20261019T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_19-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261019T085000",
    "DTEND;TZID=Europe/Prague:20261019T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_19-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261019T085000",
    "DTEND;TZID=Europe/Prague:20261019T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_20-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261020T094500",
    "DTEND;TZID=Europe/Prague:20261020T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_20-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261020T094500",
    "DTEND;TZID=Europe/Prague:20261020T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_22-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261022T105000",
    "DTEND;TZID=Europe/Prague:20261022T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_23-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261023T071000",
    "DTEND;TZID=Europe/Prague:20261023T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_10_21@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261021",
    "DTEND;VALUE=DATE:20261022",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_26-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261026T080000",
    "DTEND;TZID=Europe/Prague:20261026T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_26-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261026T085000",
    "DTEND;TZID=Europe/Prague:20261026T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_26-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261026T085000",
    "DTEND;TZID=Europe/Prague:20261026T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_27-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261027T094500",
    "DTEND;TZID=Europe/Prague:20261027T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_27-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261027T094500",
    "DTEND;TZID=Europe/Prague:20261027T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_29-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261029T105000",
    "DTEND;TZID=Europe/Prague:20261029T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_10_30-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261030T071000",
    "DTEND;TZID=Europe/Prague:20261030T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_10_28@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261028",
    "DTEND;VALUE=DATE:20261029",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B3: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_22-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270322T080000",
    "DTEND;TZID=Europe/Prague:20270322T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_22-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270322T085000",
    "DTEND;TZID=Europe/Prague:20270322T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_22-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270322T085000",
    "DTEND;TZID=Europe/Prague:20270322T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_23-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270323T094500",
    "DTEND;TZID=Europe/Prague:20270323T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_23-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270323T094500",
    "DTEND;TZID=Europe/Prague:20270323T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_25-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270325T105000",
    "DTEND;TZID=Europe/Prague:20270325T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_26-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270326T071000",
    "DTEND;TZID=Europe/Prague:20270326T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2027_03_24@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20270324",
    "DTEND;VALUE=DATE:20270325",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_29-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270329T080000",
    "DTEND;TZID=Europe/Prague:20270329T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_29-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270329T085000",
    "DTEND;TZID=Europe/Prague:20270329T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_29-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270329T085000",
    "DTEND;TZID=Europe/Prague:20270329T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_30-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270330T094500",
    "DTEND;TZID=Europe/Prague:20270330T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_03_30-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270330T094500",
    "DTEND;TZID=Europe/Prague:20270330T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_04_01-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270401T105000",
    "DTEND;TZID=Europe/Prague:20270401T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_04_02-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270402T071000",
    "DTEND;TZID=Europe/Prague:20270402T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2027_03_31@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20270331",
    "DTEND;VALUE=DATE:20270401",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B4: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_11@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261111",
    "DTEND;VALUE=DATE:20261112",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B5: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_11@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261111",
    "DTEND;VALUE=DATE:20261112",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B6: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T123500",
    "DTEND;TZID=Europe/Prague:20261106T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B7: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Teacher_Pri.X_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Pri.X_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Pri.X_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T123500",
    "DTEND;TZID=Europe/Prague:20261106T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B8: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270129T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270129T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T123500",
    "DTEND;TZID=Europe/Prague:20261106T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270129T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B9: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20261104T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20261104T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B10: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T123500",
    "DTEND;TZID=Europe/Prague:20261106T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B11: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=99991231T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=99991231T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T123500",
    "DTEND;TZID=Europe/Prague:20261106T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=99991231T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B12: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20261102T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B13: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270125T080000",
    "DTEND;TZID=Europe/Prague:20270125T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270126T094500",
    "DTEND;TZID=Europe/Prague:20270126T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270129T123500",
    "DTEND;TZID=Europe/Prague:20270129T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B14: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270201T080000",
    "DTEND;TZID=Europe/Prague:20270201T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270202T094500",
    "DTEND;TZID=Europe/Prague:20270202T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270205T123500",
    "DTEND;TZID=Europe/Prague:20270205T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B15: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261228T080000",
    "DTEND;TZID=Europe/Prague:20261228T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261229T094500",
    "DTEND;TZID=Europe/Prague:20261229T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270101T123500",
    "DTEND;TZID=Europe/Prague:20270101T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B16: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270628T080000",
    "DTEND;TZID=Europe/Prague:20270628T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270629T094500",
    "DTEND;TZID=Europe/Prague:20270629T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B17: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270628T080000",
    "DTEND;TZID=Europe/Prague:20270628T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270629T094500",
    "DTEND;TZID=Europe/Prague:20270629T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270702T123500",
    "DTEND;TZID=Europe/Prague:20270702T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B18: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270830T080000",
    "DTEND;TZID=Europe/Prague:20270830T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270831T094500",
    "DTEND;TZID=Europe/Prague:20270831T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270903T123500",
    "DTEND;TZID=Europe/Prague:20270903T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B19: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20271227T080000",
    "DTEND;TZID=Europe/Prague:20271227T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20271228T094500",
    "DTEND;TZID=Europe/Prague:20271228T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20271231T123500",
    "DTEND;TZID=Europe/Prague:20271231T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B20: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20280228T080000",
    "DTEND;TZID=Europe/Prague:20280228T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20280630T215959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20280229T094500",
    "DTEND;TZID=Europe/Prague:20280229T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20280630T215959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20280303T123500",
    "DTEND;TZID=Europe/Prague:20280303T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20280630T215959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B21: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270322T080000",
    "DTEND;TZID=Europe/Prague:20270322T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270323T094500",
    "DTEND;TZID=Europe/Prague:20270323T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270326T123500",
    "DTEND;TZID=Europe/Prague:20270326T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B22: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261019T080000",
    "DTEND;TZID=Europe/Prague:20261019T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261020T094500",
    "DTEND;TZID=Europe/Prague:20261020T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261023T123500",
    "DTEND;TZID=Europe/Prague:20261023T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B23: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B24: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Ok",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d3-h0-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T071000",
    "DTEND;TZID=Europe/Prague:20261105T075500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Nultá",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d3-h12-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T174000",
    "DTEND;TZID=Europe/Prague:20261105T182500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Dvanáctá",
    "LOCATION:U112",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B25: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:A",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:B",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-1._sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:D (1. sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1. sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:C (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B26: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Celá",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:G1 (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-cela_trida-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Celá třída (celá třída)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: celá třída",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h1-1._skupina-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T080000",
    "DTEND;TZID=Europe/Prague:20261103T084500",
    "SUMMARY:Pop (1. skupina)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1. skupina",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-sk1_1._skupina-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Kód (sk1 - 1. skupina)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: sk1 - 1. skupina",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T080000",
    "DTEND;TZID=Europe/Prague:20261105T084500",
    "SUMMARY:Prázdná",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B27: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Celá",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:G1 (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:G2 (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-cela_trida-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Celá třída (celá třída)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: celá třída",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h1-1._skupina-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T080000",
    "DTEND;TZID=Europe/Prague:20261103T084500",
    "SUMMARY:Pop (1. skupina)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1. skupina",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h2-Skupina_2-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T085000",
    "DTEND;TZID=Europe/Prague:20261103T093500",
    "SUMMARY:Pop2 (Skupina 2)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Skupina 2",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-sk1_1._skupina-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Kód (sk1 - 1. skupina)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: sk1 - 1. skupina",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h4-sk2-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T105000",
    "DTEND;TZID=Europe/Prague:20261103T113500",
    "SUMMARY:Kód2 (sk2)",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: sk2",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T080000",
    "DTEND;TZID=Europe/Prague:20261105T084500",
    "SUMMARY:Prázdná",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B28: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Celá",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:G1 (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:G2 (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-cela_trida-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Celá třída (celá třída)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: celá třída",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h1-1._skupina-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T080000",
    "DTEND;TZID=Europe/Prague:20261103T084500",
    "SUMMARY:Pop (1. skupina)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1. skupina",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h2-Skupina_2-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T085000",
    "DTEND;TZID=Europe/Prague:20261103T093500",
    "SUMMARY:Pop2 (Skupina 2)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Skupina 2",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-sk1_1._skupina-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Kód (sk1 - 1. skupina)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: sk1 - 1. skupina",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h4-sk2-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T105000",
    "DTEND;TZID=Europe/Prague:20261103T113500",
    "SUMMARY:Kód2 (sk2)",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: sk2",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h1-TVk1-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T080000",
    "DTEND;TZID=Europe/Prague:20261104T084500",
    "SUMMARY:Tv (TVk1)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: TVk1",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h2-TVDi-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T085000",
    "DTEND;TZID=Europe/Prague:20261104T093500",
    "SUMMARY:Tv2 (TVDi)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: TVDi",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h3-ak2-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T094500",
    "DTEND;TZID=Europe/Prague:20261104T103000",
    "SUMMARY:Ak (ak2)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ak2",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h4-Zlutoucka_skupina-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T105000",
    "DTEND;TZID=Europe/Prague:20261104T113500",
    "SUMMARY:Žluťoučký (Žluťoučká skupina)",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Žluťoučká skup",
    " ina",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T080000",
    "DTEND;TZID=Europe/Prague:20261105T084500",
    "SUMMARY:Prázdná",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B29: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Celá",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:G2 (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-cela_trida-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Celá třída (celá třída)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: celá třída",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h2-Skupina_2-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T085000",
    "DTEND;TZID=Europe/Prague:20261103T093500",
    "SUMMARY:Pop2 (Skupina 2)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Skupina 2",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h4-sk2-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T105000",
    "DTEND;TZID=Europe/Prague:20261103T113500",
    "SUMMARY:Kód2 (sk2)",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: sk2",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T080000",
    "DTEND;TZID=Europe/Prague:20261105T084500",
    "SUMMARY:Prázdná",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B30: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Celá",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-cela_trida-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Celá třída (celá třída)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: celá třída",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h1-TVk1-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T080000",
    "DTEND;TZID=Europe/Prague:20261104T084500",
    "SUMMARY:Tv (TVk1)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: TVk1",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T080000",
    "DTEND;TZID=Europe/Prague:20261105T084500",
    "SUMMARY:Prázdná",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B31: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Celá",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-cela_trida-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Celá třída (celá třída)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: celá třída",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T080000",
    "DTEND;TZID=Europe/Prague:20261105T084500",
    "SUMMARY:Prázdná",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B32: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Celá",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-cela_trida-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Celá třída (celá třída)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: celá třída",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h4-Zlutoucka_skupina-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T105000",
    "DTEND;TZID=Europe/Prague:20261104T113500",
    "SUMMARY:Žluťoučký (Žluťoučká skupina)",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Žluťoučká skup",
    " ina",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T080000",
    "DTEND;TZID=Europe/Prague:20261105T084500",
    "SUMMARY:Prázdná",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B33: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Celá",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-cela_trida-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Celá třída (celá třída)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: celá třída",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h3-ak2-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T094500",
    "DTEND;TZID=Europe/Prague:20261104T103000",
    "SUMMARY:Ak (ak2)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ak2",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T080000",
    "DTEND;TZID=Europe/Prague:20261105T084500",
    "SUMMARY:Prázdná",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B34: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_02@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261102",
    "DTEND;VALUE=DATE:20261103",
    "SUMMARY:Volno: státní svátek",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_03@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261103",
    "DTEND;VALUE=DATE:20261104",
    "SUMMARY:Volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: Čárky\\, středníky\\; zpětné \\\\ lomítko",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_06@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261106",
    "DTEND;VALUE=DATE:20261107",
    "SUMMARY:Volno: x",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_06-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261106",
    "DTEND;VALUE=DATE:20261107",
    "SUMMARY:Volno: x",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_12_31@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261231",
    "DTEND;VALUE=DATE:20270101",
    "SUMMARY:Volno: Silvestr",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2028_02_28@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20280228",
    "DTEND;VALUE=DATE:20280229",
    "SUMMARY:Volno: přestupný rok",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_30@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261130",
    "DTEND;VALUE=DATE:20261201",
    "SUMMARY:Volno: konec měsíce",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B35: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Mat",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_02@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261102",
    "DTEND;VALUE=DATE:20261103",
    "SUMMARY:Volno: volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_09@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261109",
    "DTEND;VALUE=DATE:20261110",
    "SUMMARY:Volno: volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B36: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: Změněná",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: popis",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Změna: Jen raw",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: jen raw",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Změna: Prázdná změna",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T105000",
    "DTEND;TZID=Europe/Prague:20261102T113500",
    "SUMMARY:Změna: Bez info",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h5-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T114000",
    "DTEND;TZID=Europe/Prague:20261102T122500",
    "SUMMARY:Odpadá: Zrušená",
    "LOCATION:U105",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h6-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T123500",
    "DTEND;TZID=Europe/Prague:20261102T132000",
    "SUMMARY:Odpadá: Absence",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Jan (omluven)",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h7-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T132500",
    "DTEND;TZID=Europe/Prague:20261102T141000",
    "SUMMARY:Odpadá: Zrušená bez info",
    "LOCATION:U107",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h1-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T080000",
    "DTEND;TZID=Europe/Prague:20261103T084500",
    "SUMMARY:Změna: Změněná (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk\\nZměna: d",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h1-1.sk-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T080000",
    "DTEND;TZID=Europe/Prague:20261103T084500",
    "SUMMARY:Odpadá: Zrušená (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk\\nZměna: d",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h1-1.sk-x-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T080000",
    "DTEND;TZID=Europe/Prague:20261103T084500",
    "SUMMARY:Odpadá: Zrušená znovu (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T080000",
    "DTEND;TZID=Europe/Prague:20261104T084500",
    "SUMMARY:Normální typ",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T085000",
    "DTEND;TZID=Europe/Prague:20261104T093500",
    "SUMMARY:Cizí typ",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B37: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Bez místnosti",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Prázdná místnost",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:Bez učitele",
    "LOCATION:U103",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T105000",
    "DTEND;TZID=Europe/Prague:20261102T113500",
    "SUMMARY:Hodina",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h5-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T114000",
    "DTEND;TZID=Europe/Prague:20261102T122500",
    "SUMMARY:Hodina (1.sk)",
    "DESCRIPTION:Skupina: 1.sk\\nTéma: jen téma",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h6-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T123500",
    "DTEND;TZID=Europe/Prague:20261102T132000",
    "SUMMARY:Vše prázdné",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h7-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T132500",
    "DTEND;TZID=Europe/Prague:20261102T141000",
    "SUMMARY:Mezery",
    "LOCATION: ",
    "DESCRIPTION:Vyučující:  \\nTéma:  ",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B38: &[&str] = &[
    "END:VCALENDAR",
];
const B39: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_02-h1-Zlutoucka-a@lepsi-rozvr",
    " h",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:a (Žluťoučká)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Žluťoučká",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_02-h2-Cj_Aj-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:b (Čj/Aj)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Čj/Aj",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_02-h3-_-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:c (ß-Ł-ø-Đ)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ß-Ł-ø-Đ",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_02-h4-_-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T105000",
    "DTEND;TZID=Europe/Prague:20261102T113500",
    "SUMMARY:d (  )",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina:   ",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_02-h5-a_b_c-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T114000",
    "DTEND;TZID=Europe/Prague:20261102T122500",
    "SUMMARY:e (a  b   c)",
    "LOCATION:U105",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a  b   c",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_02-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T123500",
    "DTEND;TZID=Europe/Prague:20261102T132000",
    "SUMMARY:f (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_02-h7-e-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T132500",
    "DTEND;TZID=Europe/Prague:20261102T141000",
    "SUMMARY:g (é)",
    "LOCATION:U107",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: é",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_02-h8-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T142000",
    "DTEND;TZID=Europe/Prague:20261102T150500",
    "SUMMARY:h (́)",
    "LOCATION:U108",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ́",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_03-h1-_-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T080000",
    "DTEND;TZID=Europe/Prague:20261103T084500",
    "SUMMARY:i (日本語)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 日本語",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_03-h2-_-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T085000",
    "DTEND;TZID=Europe/Prague:20261103T093500",
    "SUMMARY:j (😀)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 😀",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_03-h3-AAAAAACEEEEIIIINOOOOOUU",
    " UUY-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:k (ÀÁÂÃÄÅÇÈÉÊËÌÍÎÏÑÒÓÔÕÖÙÚÛÜÝ)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ÀÁÂÃÄÅÇÈÉ",
    " ÊËÌÍÎÏÑÒÓÔÕÖÙÚÛÜÝ",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_Prilis_zlutoucky.kun_upel-2026_11_03-h4-AAACCCCDEEEEEGGGGHIIIII",
    " JKLLLNNNOOORRRSSSSTTUUUUUUWYYZZZ-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T105000",
    "DTEND;TZID=Europe/Prague:20261103T113500",
    "SUMMARY:l (ĀĂĄĆĈĊČĎĒĔĖĘĚĜĞĠĢĤĨĪĬĮİĴĶĹĻĽŃŅŇŌ",
    " ŎŐŔŖŘŚŜŞŠŢŤŨŪŬŮŰŲŴŶŸŹŻŽ)",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ĀĂĄĆĈĊČĎĒ",
    " ĔĖĘĚĜĞĠĢĤĨĪĬĮİĴĶĹĻĽŃŅŇŌŎŐŔŖŘŚŜŞŠŢŤŨŪŬ",
    " ŮŰŲŴŶŸŹŻŽ",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B40: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:A",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:B",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:C",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Odpadá: X1",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-x-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Odpadá: X2",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:G (a b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B41: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:I (a  b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a  b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:G (a b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:H (a b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a-3@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:J (a/b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a/b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B42: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-_x-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P10 ( x)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina:  x",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-_x-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P7 (_x)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: _x",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-_x-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P9 (-x)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: -x",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-.x-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P8 (.x)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: .x",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P2 (a b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P0 (a_b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a_b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P1 (a-b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a-b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a-3@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P4 (a\\,b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a\\,b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a.b-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P3 (a.b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a.b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a-4@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P5 (a(b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a(b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a_b-a-5@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:P6 (a+b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a+b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B43: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-_-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:C (-)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: -",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-h1-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:A (h1)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: h1",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h11-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T165000",
    "DTEND;TZID=Europe/Prague:20261102T173500",
    "SUMMARY:B",
    "LOCATION:U111",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B44: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-aiou-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:a (ǎǐǒǔ)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ǎǐǒǔ",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B45: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-ebs-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:a (ếḃṡ)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ếḃṡ",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B46: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-_-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:a (ǅǆ)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ǅǆ",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B47: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-_-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:a (Œæđłħ)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Œæđłħ",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B48: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-g25-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀 (g",
    " 25)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g25",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T105000",
    "DTEND;TZID=Europe/Prague:20261102T113500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žžž",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h5-g40-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T114000",
    "DTEND;TZID=Europe/Prague:20261102T122500",
    "SUMMARY:€€€€€€€€€€€€€€€€€€€€€€",
    " €€€€€€€€€€€€€€€€€€€€€€€€",
    " €€€ (g40)",
    "LOCATION:U105",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g40",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h6-g5-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T123500",
    "DTEND;TZID=Europe/Prague:20261102T132000",
    "SUMMARY:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    " aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (g5)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g5",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h7-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T132500",
    "DTEND;TZID=Europe/Prague:20261102T141000",
    "SUMMARY:😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀",
    "LOCATION:U107",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h9-g20-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T151000",
    "DTEND;TZID=Europe/Prague:20261102T155500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž (g20)",
    "LOCATION:U109",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g20",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h11-g10-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T165000",
    "DTEND;TZID=Europe/Prague:20261102T173500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž (g10",
    " )",
    "LOCATION:U111",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g10",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h12-g35-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T174000",
    "DTEND;TZID=Europe/Prague:20261102T182500",
    "SUMMARY:€€€€€€€€€€€€€€€€€€€€€€ ",
    " (g35)",
    "LOCATION:U112",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g35",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T080000",
    "DTEND;TZID=Europe/Prague:20261103T084500",
    "SUMMARY:€€€€€€€€€€€€€€€€€€€€€€",
    " €",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h2-g1-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T085000",
    "DTEND;TZID=Europe/Prague:20261103T093500",
    "SUMMARY:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (g1)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g1",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-g26-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀 (g26)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g26",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h5-g16-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T114000",
    "DTEND;TZID=Europe/Prague:20261103T122500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žžžž (g16)",
    "LOCATION:U105",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g16",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h6-g41-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T123500",
    "DTEND;TZID=Europe/Prague:20261103T132000",
    "SUMMARY:€€€€€€€€€€€€€€€€€€€€€€",
    " €€€€€€€€€€€€€€€€€€€€€€€€",
    " €€€€ (g41)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g41",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h7-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T132500",
    "DTEND;TZID=Europe/Prague:20261103T141000",
    "SUMMARY:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    " aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "LOCATION:U107",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h8-g31-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T142000",
    "DTEND;TZID=Europe/Prague:20261103T150500",
    "SUMMARY:😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀😀 (g31)",
    "LOCATION:U108",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g31",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h10-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T160000",
    "DTEND;TZID=Europe/Prague:20261103T164500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    "LOCATION:U110",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h12-g11-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T174000",
    "DTEND;TZID=Europe/Prague:20261103T182500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž (g",
    " 11)",
    "LOCATION:U112",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g11",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T080000",
    "DTEND;TZID=Europe/Prague:20261104T084500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h2-g37-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T085000",
    "DTEND;TZID=Europe/Prague:20261104T093500",
    "SUMMARY:€€€€€€€€€€€€€€€€€€€€€€",
    " €€ (g37)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g37",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h3-g2-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T094500",
    "DTEND;TZID=Europe/Prague:20261104T103000",
    "SUMMARY:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ",
    " (g2)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g2",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T105000",
    "DTEND;TZID=Europe/Prague:20261104T113500",
    "SUMMARY:😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀😀",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h6-g17-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T123500",
    "DTEND;TZID=Europe/Prague:20261104T132000",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žžžžž (g17)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g17",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h8-g7-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T142000",
    "DTEND;TZID=Europe/Prague:20261104T150500",
    "SUMMARY:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    " aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (g7)",
    "LOCATION:U108",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g7",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h9-g32-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T151000",
    "DTEND;TZID=Europe/Prague:20261104T155500",
    "SUMMARY:😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀😀😀 (g32)",
    "LOCATION:U109",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g32",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h11-g22-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T165000",
    "DTEND;TZID=Europe/Prague:20261104T173500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž (",
    " g22)",
    "LOCATION:U111",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g22",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h2-g13-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T085000",
    "DTEND;TZID=Europe/Prague:20261105T093500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " ž (g13)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g13",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h3-g38-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T094500",
    "DTEND;TZID=Europe/Prague:20261105T103000",
    "SUMMARY:€€€€€€€€€€€€€€€€€€€€€€",
    " €€€ (g38)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g38",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h5-g28-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T114000",
    "DTEND;TZID=Europe/Prague:20261105T122500",
    "SUMMARY:😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀😀😀 (g28)",
    "LOCATION:U105",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g28",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h7-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T132500",
    "DTEND;TZID=Europe/Prague:20261105T141000",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    "LOCATION:U107",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h9-g8-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T151000",
    "DTEND;TZID=Europe/Prague:20261105T155500",
    "SUMMARY:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    " aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa ",
    " (g8)",
    "LOCATION:U109",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g8",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h10-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T160000",
    "DTEND;TZID=Europe/Prague:20261105T164500",
    "SUMMARY:€€€€€€€€€€€€€€€€€€€€",
    "LOCATION:U110",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h12-g23-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T174000",
    "DTEND;TZID=Europe/Prague:20261105T182500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    "  (g23)",
    "LOCATION:U112",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g23",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T080000",
    "DTEND;TZID=Europe/Prague:20261106T084500",
    "SUMMARY:😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h3-g14-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T094500",
    "DTEND;TZID=Europe/Prague:20261106T103000",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žž (g14)",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g14",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T105000",
    "DTEND;TZID=Europe/Prague:20261106T113500",
    "SUMMARY:€€€€€€€€€€€€€€€€€€€€€€",
    " €€€€€€€€€€€€€€€€€€€€€€€€",
    " €€",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h5-g4-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T114000",
    "DTEND;TZID=Europe/Prague:20261106T122500",
    "SUMMARY:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    " a (g4)",
    "LOCATION:U105",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g4",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h6-g29-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T123500",
    "DTEND;TZID=Europe/Prague:20261106T132000",
    "SUMMARY:😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀",
    " 😀😀😀😀 (g29)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g29",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h8-g19-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T142000",
    "DTEND;TZID=Europe/Prague:20261106T150500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    " žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž (g19)",
    "LOCATION:U108",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g19",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h10-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T160000",
    "DTEND;TZID=Europe/Prague:20261106T164500",
    "SUMMARY:žžžžžžžžžžžžžžžžžžžžžžžžžžžžžž",
    "LOCATION:U110",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h11-g34-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T165000",
    "DTEND;TZID=Europe/Prague:20261106T173500",
    "SUMMARY:€€€€€€€€€€€€€€€€€€€€€ (g3",
    " 4)",
    "LOCATION:U111",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: g34",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B49: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: Předmět",
    "LOCATION:Učebna č. řřřřřřřřřřřřřřřřřřřřřřřřřřř",
    " řřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřř",
    " řřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřřř",
    "DESCRIPTION:Vyučující: Prof. ŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠ",
    " ŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠ",
    " ŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠŠ\\nTéma: Téma\\, ěěěěěě",
    " ěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěě",
    " ěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěěě",
    " ěěěěěěěěěě\\; konec\\nnový řádek\\nwindows\\nmac\\nZměna: Změna ",
    " ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž",
    " \\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,",
    " ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž\\,ž",
    " \\,ž\\,ž\\,ž\\,ž\\,",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_03@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261103",
    "DTEND;VALUE=DATE:20261104",
    "SUMMARY:Volno: Volno ůůůůůůůůůůůůůůůůůůůůůůůůůůů",
    " ůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůů",
    " ůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůůů",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B50: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-g_1_2_3-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: a\\\\b\\;c\\,d\\ne\\nf\\ng (g\\,1\\;2\\\\3)",
    "LOCATION:R\\\\\\;\\,\\n",
    "DESCRIPTION:Vyučující: Ing. A\\, B\\; C\\\\D\\nSkupina: g\\,1\\;2\\\\3\\nTéma: t\\",
    " n\\nu\\nZměna: d\\;\\,\\\\\\n",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:\\\\\\\\",
    "LOCATION:\\;\\;\\;\\;",
    "DESCRIPTION:Vyučující: \\,\\,\\,\\,",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T094500",
    "DTEND;TZID=Europe/Prague:20261102T103000",
    "SUMMARY:\\n",
    "LOCATION:\\n",
    "DESCRIPTION:Vyučující: \\n",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_03@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261103",
    "DTEND;VALUE=DATE:20261104",
    "SUMMARY:Volno: a\\\\b\\;c\\,d\\ne",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B51: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_01-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261101T094500",
    "DTEND;TZID=Europe/Prague:20261101T103000",
    "SUMMARY:Den -1",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h0-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T071000",
    "DTEND;TZID=Europe/Prague:20261102T075500",
    "SUMMARY:Hodina 0",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_17-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261117T080000",
    "DTEND;TZID=Europe/Prague:20261117T084500",
    "SUMMARY:S datem",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Bez data týden",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h12-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T174000",
    "DTEND;TZID=Europe/Prague:20261102T182500",
    "SUMMARY:Hodina 12",
    "LOCATION:U112",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_12_31-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261231T105000",
    "DTEND;TZID=Europe/Prague:20261231T113500",
    "SUMMARY:Přes měsíc",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2028_02_29-h5-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20280229T114000",
    "DTEND;TZID=Europe/Prague:20280229T122500",
    "SUMMARY:Přestupný",
    "LOCATION:U105",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T085000",
    "DTEND;TZID=Europe/Prague:20261104T093500",
    "SUMMARY:Středa bez data",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T085000",
    "DTEND;TZID=Europe/Prague:20261106T093500",
    "SUMMARY:Pátek prázdné datum",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_07-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261107T094500",
    "DTEND;TZID=Europe/Prague:20261107T103000",
    "SUMMARY:Den 5",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_08-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261108T094500",
    "DTEND;TZID=Europe/Prague:20261108T103000",
    "SUMMARY:Den 6",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B52: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S datem",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B53: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_12_28-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261228T080000",
    "DTEND;TZID=Europe/Prague:20261228T084500",
    "SUMMARY:a",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_12_31-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261231T080000",
    "DTEND;TZID=Europe/Prague:20261231T084500",
    "SUMMARY:b",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2027_01_01-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20270101T080000",
    "DTEND;TZID=Europe/Prague:20270101T084500",
    "SUMMARY:c",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B54: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:S datem",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B55: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Mat",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B56: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T000000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Mat",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B57: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261105T102030Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Mat",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B58: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261101T000000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Mat",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B59: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:00010101T000000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Mat",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B60: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:99991231T235959Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Mat",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B61: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261103T070000Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261103T070000Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261103T070000Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261103T070000Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261103T070000Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261103T070000Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261103T070000Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_11@lepsi-rozvrh",
    "DTSTAMP:20261103T070000Z",
    "DTSTART;VALUE=DATE:20261111",
    "DTEND;VALUE=DATE:20261112",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B62: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S13",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S14",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1_sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S12 (1 sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1 sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S8 (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-10.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S9 (10.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 10.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S11 (1sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S10 (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S2 (a)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: a",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-A-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S3 (A)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: A",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-a-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S15 (á)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: á",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-ab-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S19 (ab)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ab",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-b-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S0 (b)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: b",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-B-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S1 (B)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: B",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-c-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S5 (c)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: c",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-c-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S4 (č)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: č",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-C-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S6 (Č)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Č",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-ca-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S7 (ca)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ca",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-e-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S21 (e)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: e",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-E-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S22 (E)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: E",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-e-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S20 (é)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: é",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-e-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S23 (ě)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ě",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-z-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S16 (z)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: z",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-Z-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S18 (Z)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: Z",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-z-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:S17 (ž)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: ž",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B63: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h0-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T071000",
    "DTEND;TZID=Europe/Prague:20261102T075500",
    "SUMMARY:po0",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:po1",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:po1b (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h5-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T114000",
    "DTEND;TZID=Europe/Prague:20261102T122500",
    "SUMMARY:po5",
    "LOCATION:U105",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T085000",
    "DTEND;TZID=Europe/Prague:20261103T093500",
    "SUMMARY:út2",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h12-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T174000",
    "DTEND;TZID=Europe/Prague:20261103T182500",
    "SUMMARY:út12",
    "LOCATION:U112",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_04-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261104T080000",
    "DTEND;TZID=Europe/Prague:20261104T084500",
    "SUMMARY:st1",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T080000",
    "DTEND;TZID=Europe/Prague:20261106T084500",
    "SUMMARY:pá1",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T085000",
    "DTEND;TZID=Europe/Prague:20261106T093500",
    "SUMMARY:pá2",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B64: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:první (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:druhá (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:třetí (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B65: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:x",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:y (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:z (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B66: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Room_U101-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:M",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B67: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B68: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B69: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d3-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B70: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B71: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B72: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B73: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d3-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B74: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Teacher_AB-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_AB-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_AB-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_AB-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_AB-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_AB-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_AB-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Teacher_AB-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B75: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Room_U101-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Room_U101-2026_11_09-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Room_U101-2026_11_09-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Room_U101-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Room_U101-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Room_U101-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Room_U101-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Room_U101-volno-2026_11_11@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261111",
    "DTEND;VALUE=DATE:20261112",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B76: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_X.ics-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_X.ics-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_X.ics-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_X.ics-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_X.ics-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_X.ics-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_X.ics-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_X.ics-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B77: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_A.B-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A.B-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A.B-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A.B-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A.B-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A.B-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A.B-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A.B-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B78: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_A-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_A-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B79: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_1_2-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_1_2-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_1_2-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_1_2-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_1_2-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_1_2-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_1_2-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_1_2-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B80: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-",
    " 2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-",
    " 2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-",
    " 2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-",
    " 2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-",
    " 2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-",
    " 2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-",
    " 2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-",
    " volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B81: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T080000",
    "DTEND;TZID=Europe/Prague:20261109T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_09-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261109T085000",
    "DTEND;TZID=Europe/Prague:20261109T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_10-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261110T094500",
    "DTEND;TZID=Europe/Prague:20261110T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_12-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261112T105000",
    "DTEND;TZID=Europe/Prague:20261112T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_13-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261113T071000",
    "DTEND;TZID=Europe/Prague:20261113T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_11@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261111",
    "DTEND;VALUE=DATE:20261112",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B82: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270129T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270129T225959Z",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270129T225959Z",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270129T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d3-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270129T225959Z",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B83: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270201T080000",
    "DTEND;TZID=Europe/Prague:20270201T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270201T085000",
    "DTEND;TZID=Europe/Prague:20270201T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270201T085000",
    "DTEND;TZID=Europe/Prague:20270201T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270202T094500",
    "DTEND;TZID=Europe/Prague:20270202T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d3-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270204T105000",
    "DTEND;TZID=Europe/Prague:20270204T113500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270630T215959Z",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B84: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270809T080000",
    "DTEND;TZID=Europe/Prague:20270809T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270809T085000",
    "DTEND;TZID=Europe/Prague:20270809T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270809T085000",
    "DTEND;TZID=Europe/Prague:20270809T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270810T094500",
    "DTEND;TZID=Europe/Prague:20270810T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d3-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20260901T050000Z",
    "DTSTART;TZID=Europe/Prague:20270812T105000",
    "DTEND;TZID=Europe/Prague:20270812T113500",
    "RRULE:FREQ=WEEKLY;UNTIL=20280131T225959Z",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B85: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B86: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: Změna",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B87: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: Změna",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: d",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B88: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: Změna",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: jen popis",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B89: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: Změna",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: jen raw",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B90: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: Změna",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: raw",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B91: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: Změna",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: 7",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B92: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Mat",
    "LOCATION:U1",
    "DESCRIPTION:Vyučující: X",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B93: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B94: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B95: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Hodina",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B96: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B97: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Ok",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B98: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Hodina",
    "LOCATION:U101",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B99: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:12",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B100: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-5-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika (5)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 5",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B101: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: 7",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B102: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:3",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: 1",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B103: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Hodina",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B104: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-true-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika (true)",
    "LOCATION:true",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: true",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B105: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:x",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B106: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B107: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_02@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261102",
    "DTEND;VALUE=DATE:20261103",
    "SUMMARY:Volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B108: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_02@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261102",
    "DTEND;VALUE=DATE:20261103",
    "SUMMARY:Volno: 5",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B109: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Změna: Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup\\nZměna: Suplování\\; za Ing. Synt.",
    "  Učitelku\\, učebna změněna",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_03-h3-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "SUMMARY:Odpadá: Chemie",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Hodina odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_05-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Tělesná výchova",
    "LOCATION:U100",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nZměna: Exkurze",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_02@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261102",
    "DTEND;VALUE=DATE:20261103",
    "SUMMARY:Volno: volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B110: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-volno-2026_11_04@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;VALUE=DATE:20261104",
    "DTEND;VALUE=DATE:20261105",
    "SUMMARY:Volno: ředitelské volno",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B111: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B112: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T000000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B113: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d4-h6-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T090000Z",
    "DTSTART;TZID=Europe/Prague:20261106T123500",
    "DTEND;TZID=Europe/Prague:20261106T132000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Tělesná výchova (1.sk)",
    "LOCATION:U106",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B114: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h1-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Matematika",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d0-h2-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Databázové systémy (2.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d1-h3-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261103T094500",
    "DTEND;TZID=Europe/Prague:20261103T103000",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Fyzika",
    "LOCATION:U103",
    "DESCRIPTION:Vyučující: Mgr. Zástup",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN_P-d3-h4-all-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261105T105000",
    "DTEND;TZID=Europe/Prague:20261105T113500",
    "RRULE:FREQ=WEEKLY;UNTIL=20270131T225959Z",
    "SUMMARY:Český jazyk a literatura",
    "LOCATION:U104",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nTéma: Žluťoučký kůň ",
    " úpěl ďábelské ódy – velmi dlouhé téma hodiny\\, aby se řádek mu",
    " sel zalomit podle oktetů",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B115: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h2-1.sk-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T085000",
    "DTEND;TZID=Europe/Prague:20261102T093500",
    "SUMMARY:Odpadá: Programování (1.sk)",
    "LOCATION:U102",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk\\nZměna: Hodi",
    " na odpadla",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B116: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_06-h0-all-x@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261106T071000",
    "DTEND;TZID=Europe/Prague:20261106T075500",
    "SUMMARY:Odpadá: Jan Příkladný",
    "LOCATION:U100",
    "DESCRIPTION:Změna: jan příkladný (nemoc)",
    "STATUS:CANCELLED",
    "TRANSP:TRANSPARENT",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B117: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-Zlutoucka-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Změna: Žluťoučký kůň (Žluťoučká)",
    "LOCATION:Učebna č. 5",
    "DESCRIPTION:Vyučující: Mgr. Řehoř Šťastný\\nSkupina: Žluťoučká\\n",
    " Téma: Úpěl ďábelské ódy\\nZměna: Přesun do učebny č. 9",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];
const B118: &[&str] = &[
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 0 (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 4 (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 8 (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a-3@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 12 (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a-4@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 16 (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a-5@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 20 (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a-6@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 24 (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-1.sk-a-7@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 28 (1.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 1.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 1 (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 5 (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 9 (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a-3@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 13 (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a-4@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 17 (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a-5@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 21 (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a-6@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 25 (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-2.sk-a-7@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 29 (2.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 2.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-3.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 2 (3.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 3.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-3.sk-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 6 (3.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 3.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-3.sk-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 10 (3.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 3.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-3.sk-a-3@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 14 (3.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 3.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-3.sk-a-4@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 18 (3.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 3.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-3.sk-a-5@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 22 (3.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 3.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-3.sk-a-6@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 26 (3.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 3.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-4.sk-a@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 3 (4.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 4.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-4.sk-a-1@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 7 (4.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 4.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-4.sk-a-2@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 11 (4.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 4.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-4.sk-a-3@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 15 (4.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 4.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-4.sk-a-4@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 19 (4.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 4.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-4.sk-a-5@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 23 (4.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 4.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "BEGIN:VEVENT",
    "UID:Class_SYN-2026_11_02-h1-4.sk-a-6@lepsi-rozvrh",
    "DTSTAMP:20261104T081500Z",
    "DTSTART;TZID=Europe/Prague:20261102T080000",
    "DTEND;TZID=Europe/Prague:20261102T084500",
    "SUMMARY:Předmět 27 (4.sk)",
    "LOCATION:U101",
    "DESCRIPTION:Vyučující: Ing. Synt. Učitelka\\nSkupina: 4.sk",
    "STATUS:CONFIRMED",
    "TRANSP:OPAQUE",
    "END:VEVENT",
    "END:VCALENDAR",
];

const FOLD_CASES: &[(&str, &str)] = &[
    ("SHORT:x", "SHORT:x"),
    ("", ""),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n A"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAž", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n ž"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAž", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAž"),
    ("žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž", "žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžž\r\n žžž"),
    ("žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžA", "žžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžžA"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n A"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
    ("😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀", "😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀\r\n 😀😀"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA😀", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n 😀"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA😀", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA😀"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA😀", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n 😀"),
    ("€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€", "€€€€€€€€€€€€€€€€€€€€€€€€€\r\n €€€€€"),
    ("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA€", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\r\n €"),
    ("DESCRIPTION:Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký kůň úpěl ďábelské ódy. ", "DESCRIPTION:Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký ků\r\n ň úpěl ďábelské ódy. Žluťoučký kůň úpěl ďábelské ódy. \r\n Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký kůň úpěl ď\r\n ábelské ódy. Žluťoučký kůň úpěl ďábelské ódy. Žluťoučký\r\n  kůň úpěl ďábelské ódy. Žluťoučký kůň úpěl ďábelské ód\r\n y. "),
    ("x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́", "x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́\r\n x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x́x\r\n ́"),
    ("ééééééééééééééééééééééééééééééééééééé", "ééééééééééééééééééééééééééééééééééééé"),
    ("éééééééééééééééééééééééééééééééééééééé", "ééééééééééééééééééééééééééééééééééééé\r\n é"),
    ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaébbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n ébbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\r\n bbbbbbbb"),
    ("􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿", "􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿􏿿\r\n 􏿿"),
    ("tab\there xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx", "tab\there xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\r\n xxxxxxxxxxxxxx"),
    ("with spaces                                                                                                     ", "with spaces                                                                \r\n                                      "),
    ("ends with space                                                             ", "ends with space                                                            \r\n  "),
];

const ESCAPE_CASES: &[(&str, &str)] = &[
    ("a\\b;c,d\ne\r\nf", "a\\\\b\\;c\\,d\\ne\\nf"),
    ("", ""),
    ("plain", "plain"),
    (";;;", "\\;\\;\\;"),
    (",,,", "\\,\\,\\,"),
    ("\\\\", "\\\\\\\\"),
    ("\n\n", "\\n\\n"),
    ("\r\r", "\\n\\n"),
    ("\r\n\r\n", "\\n\\n"),
    ("\n\r", "\\n\\n"),
    ("a\r\n\nb", "a\\n\\nb"),
    ("Čárka, středník; zpětné \\ lomítko\nnový řádek", "Čárka\\, středník\\; zpětné \\\\ lomítko\\nnový řádek"),
    (";\\,", "\\;\\\\\\,"),
    ("\u{2028}", "\u{2028}"),
    ("\u{b}\u{c}", "\u{b}\u{c}"),
    (":", ":"),
    ("\"quoted\"", "\"quoted\""),
];

const SEMESTER_CASES: &[(&str, Option<&str>, &str)] = &[
    ("2026-11-04T09:00:00Z", None, "2027-01-31"),
    ("2026-11-04T09:00:00Z", Some("2027-01-29"), "2027-01-29"),
    ("2026-11-04T09:00:00Z", Some("2026-06-30"), "2027-01-31"),
    ("2026-11-04T09:00:00Z", Some("leden"), "2027-01-31"),
    ("2026-11-04T09:00:00Z", Some(""), "2027-01-31"),
    ("2026-11-04T09:00:00Z", Some(" 2027-01-29 "), "2027-01-29"),
    ("2026-11-04T09:00:00Z", Some("2027-1-29"), "2027-01-31"),
    ("2026-11-04T09:00:00Z", Some("2027-01-29\u{a0}"), "2027-01-29"),
    ("2026-11-04T09:00:00Z", Some("\u{feff}2027-01-29"), "2027-01-29"),
    ("2026-11-04T09:00:00Z", Some("2027-01-29"), "2027-01-31"),
    ("2026-11-04T09:00:00Z", Some("2026-11-04"), "2026-11-04"),
    ("2026-11-04T09:00:00Z", Some("2026-11-03"), "2027-01-31"),
    ("2026-11-04T09:00:00Z", Some("2027-06-30"), "2027-06-30"),
    ("2026-11-04T09:00:00Z", Some("20270129"), "2027-01-31"),
    ("2026-11-04T09:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2027-01-31"),
    ("2026-11-04T09:00:00Z", Some("2027-01-29\n"), "2027-01-29"),
    ("2026-11-04T09:00:00Z", Some("+2027-01-29"), "2027-01-31"),
    ("2027-01-15T09:00:00Z", None, "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some("2027-01-29"), "2027-01-29"),
    ("2027-01-15T09:00:00Z", Some("2026-06-30"), "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some("leden"), "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some(""), "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some(" 2027-01-29 "), "2027-01-29"),
    ("2027-01-15T09:00:00Z", Some("2027-1-29"), "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some("2027-01-29\u{a0}"), "2027-01-29"),
    ("2027-01-15T09:00:00Z", Some("\u{feff}2027-01-29"), "2027-01-29"),
    ("2027-01-15T09:00:00Z", Some("2027-01-29"), "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some("2026-11-04"), "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some("2026-11-03"), "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some("2027-06-30"), "2027-06-30"),
    ("2027-01-15T09:00:00Z", Some("20270129"), "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2027-01-31"),
    ("2027-01-15T09:00:00Z", Some("2027-01-29\n"), "2027-01-29"),
    ("2027-01-15T09:00:00Z", Some("+2027-01-29"), "2027-01-31"),
    ("2027-02-01T09:00:00Z", None, "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("2026-06-30"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("leden"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some(""), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some(" 2027-01-29 "), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("2027-1-29"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("2027-01-29\u{a0}"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("\u{feff}2027-01-29"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("2026-11-04"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("2026-11-03"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("2027-06-30"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("20270129"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("2027-01-29\n"), "2027-06-30"),
    ("2027-02-01T09:00:00Z", Some("+2027-01-29"), "2027-06-30"),
    ("2027-07-10T09:00:00Z", None, "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("2026-06-30"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("leden"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some(""), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some(" 2027-01-29 "), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("2027-1-29"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("2027-01-29\u{a0}"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("\u{feff}2027-01-29"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("2026-11-04"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("2026-11-03"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("2027-06-30"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("20270129"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("2027-01-29\n"), "2028-01-31"),
    ("2027-07-10T09:00:00Z", Some("+2027-01-29"), "2028-01-31"),
    ("2027-01-31T23:30:00Z", None, "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("2026-06-30"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("leden"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some(""), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some(" 2027-01-29 "), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("2027-1-29"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("2027-01-29\u{a0}"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("\u{feff}2027-01-29"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("2026-11-04"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("2026-11-03"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("2027-06-30"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("20270129"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("٢٠٢٧-٠١-٢٩"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("2027-01-29\n"), "2027-06-30"),
    ("2027-01-31T23:30:00Z", Some("+2027-01-29"), "2027-06-30"),
    ("2027-01-31T22:59:59Z", None, "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("2027-01-29"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("2026-06-30"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("leden"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some(""), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some(" 2027-01-29 "), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("2027-1-29"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("2027-01-29\u{a0}"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("\u{feff}2027-01-29"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("2027-01-29"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("2026-11-04"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("2026-11-03"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("2027-06-30"), "2027-06-30"),
    ("2027-01-31T22:59:59Z", Some("20270129"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("٢٠٢٧-٠١-٢٩"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("2027-01-29\n"), "2027-01-31"),
    ("2027-01-31T22:59:59Z", Some("+2027-01-29"), "2027-01-31"),
    ("2027-01-31T23:00:00Z", None, "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("2026-06-30"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("leden"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some(""), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some(" 2027-01-29 "), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("2027-1-29"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("2027-01-29\u{a0}"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("\u{feff}2027-01-29"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("2026-11-04"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("2026-11-03"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("2027-06-30"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("20270129"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("2027-01-29\n"), "2027-06-30"),
    ("2027-01-31T23:00:00Z", Some("+2027-01-29"), "2027-06-30"),
    ("2026-12-31T23:30:00Z", None, "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some("2027-01-29"), "2027-01-29"),
    ("2026-12-31T23:30:00Z", Some("2026-06-30"), "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some("leden"), "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some(""), "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some(" 2027-01-29 "), "2027-01-29"),
    ("2026-12-31T23:30:00Z", Some("2027-1-29"), "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some("2027-01-29\u{a0}"), "2027-01-29"),
    ("2026-12-31T23:30:00Z", Some("\u{feff}2027-01-29"), "2027-01-29"),
    ("2026-12-31T23:30:00Z", Some("2027-01-29"), "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some("2026-11-04"), "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some("2026-11-03"), "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some("2027-06-30"), "2027-06-30"),
    ("2026-12-31T23:30:00Z", Some("20270129"), "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some("٢٠٢٧-٠١-٢٩"), "2027-01-31"),
    ("2026-12-31T23:30:00Z", Some("2027-01-29\n"), "2027-01-29"),
    ("2026-12-31T23:30:00Z", Some("+2027-01-29"), "2027-01-31"),
    ("2027-06-30T21:59:59Z", None, "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("2026-06-30"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("leden"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some(""), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some(" 2027-01-29 "), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("2027-1-29"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("2027-01-29\u{a0}"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("\u{feff}2027-01-29"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("2026-11-04"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("2026-11-03"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("2027-06-30"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("20270129"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("٢٠٢٧-٠١-٢٩"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("2027-01-29\n"), "2027-06-30"),
    ("2027-06-30T21:59:59Z", Some("+2027-01-29"), "2027-06-30"),
    ("2027-06-30T22:00:00Z", None, "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("2026-06-30"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("leden"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some(""), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some(" 2027-01-29 "), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("2027-1-29"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("2027-01-29\u{a0}"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("\u{feff}2027-01-29"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("2026-11-04"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("2026-11-03"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("2027-06-30"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("20270129"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("2027-01-29\n"), "2028-01-31"),
    ("2027-06-30T22:00:00Z", Some("+2027-01-29"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", None, "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("2026-06-30"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("leden"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some(""), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some(" 2027-01-29 "), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("2027-1-29"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("2027-01-29\u{a0}"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("\u{feff}2027-01-29"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("2026-11-04"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("2026-11-03"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("2027-06-30"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("20270129"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("٢٠٢٧-٠١-٢٩"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("2027-01-29\n"), "2028-01-31"),
    ("2027-08-31T21:59:59Z", Some("+2027-01-29"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", None, "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("2026-06-30"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("leden"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some(""), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some(" 2027-01-29 "), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("2027-1-29"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("2027-01-29\u{a0}"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("\u{feff}2027-01-29"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("2026-11-04"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("2026-11-03"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("2027-06-30"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("20270129"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("2027-01-29\n"), "2028-01-31"),
    ("2027-08-31T22:00:00Z", Some("+2027-01-29"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", None, "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("2026-06-30"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("leden"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some(""), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some(" 2027-01-29 "), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("2027-1-29"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("2027-01-29\u{a0}"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("\u{feff}2027-01-29"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("2026-11-04"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("2026-11-03"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("2027-06-30"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("20270129"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("2027-01-29\n"), "2028-01-31"),
    ("2027-09-01T00:00:00Z", Some("+2027-01-29"), "2028-01-31"),
    ("2028-02-29T12:00:00Z", None, "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("2027-01-29"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("2026-06-30"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("leden"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some(""), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some(" 2027-01-29 "), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("2027-1-29"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("2027-01-29\u{a0}"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("\u{feff}2027-01-29"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("2027-01-29"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("2026-11-04"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("2026-11-03"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("2027-06-30"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("20270129"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("2027-01-29\n"), "2028-06-30"),
    ("2028-02-29T12:00:00Z", Some("+2027-01-29"), "2028-06-30"),
    ("2027-03-28T00:59:59Z", None, "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("2026-06-30"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("leden"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some(""), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some(" 2027-01-29 "), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("2027-1-29"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("2027-01-29\u{a0}"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("\u{feff}2027-01-29"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("2027-01-29"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("2026-11-04"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("2026-11-03"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("2027-06-30"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("20270129"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("٢٠٢٧-٠١-٢٩"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("2027-01-29\n"), "2027-06-30"),
    ("2027-03-28T00:59:59Z", Some("+2027-01-29"), "2027-06-30"),
    ("2027-10-31T01:00:00Z", None, "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("2026-06-30"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("leden"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some(""), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some(" 2027-01-29 "), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("2027-1-29"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("2027-01-29\u{a0}"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("\u{feff}2027-01-29"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("2026-11-04"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("2026-11-03"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("2027-06-30"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("20270129"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("2027-01-29\n"), "2028-01-31"),
    ("2027-10-31T01:00:00Z", Some("+2027-01-29"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", None, "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("2026-06-30"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("leden"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some(""), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some(" 2027-01-29 "), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("2027-1-29"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("2027-01-29\u{a0}"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("\u{feff}2027-01-29"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("2026-11-04"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("2026-11-03"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("2027-06-30"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("20270129"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("٢٠٢٧-٠١-٢٩"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("2027-01-29\n"), "2028-01-31"),
    ("2027-12-31T23:00:00Z", Some("+2027-01-29"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", None, "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("2026-06-30"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("leden"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some(""), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some(" 2027-01-29 "), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("2027-1-29"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("2027-01-29\u{a0}"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("\u{feff}2027-01-29"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("2027-01-29"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("2026-11-04"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("2026-11-03"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("2027-06-30"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("20270129"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("٢٠٢٧-٠١-٢٩"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("2027-01-29\n"), "2028-01-31"),
    ("2027-12-31T22:59:59Z", Some("+2027-01-29"), "2028-01-31"),
];

const UNTIL_CASES: &[(&str, &str)] = &[
    ("2027-01-31", "20270131T225959Z"),
    ("2027-06-30", "20270630T215959Z"),
    ("2026-03-28", "20260328T225959Z"),
    ("2026-03-29", "20260329T215959Z"),
    ("2026-03-30", "20260330T215959Z"),
    ("2026-10-24", "20261024T215959Z"),
    ("2026-10-25", "20261025T225959Z"),
    ("2026-10-26", "20261026T225959Z"),
    ("2028-02-29", "20280229T225959Z"),
    ("2026-12-31", "20261231T225959Z"),
    ("1970-01-01", "19700101T225959Z"),
    ("9999-12-31", "99991231T225959Z"),
    ("2026-07-15", "20260715T215959Z"),
];

const SCHEDULE_CASES: &[(Option<&str>, Option<&str>, Option<&str>)] = &[
    (None, Some("actual,next"), None),
    (None, Some("actual,next"), None),
    (Some(""), Some("actual,next"), None),
    (Some("actual"), Some("actual"), None),
    (Some(" Actual "), Some("actual"), None),
    (Some("ACTUAL,NEXT"), Some("actual,next"), None),
    (Some("next,actual"), Some("next,actual"), None),
    (Some("actual,,next"), Some("actual,next"), None),
    (Some(","), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some(" "), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some(" , "), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("permanent"), Some("permanent"), None),
    (Some("Permanent"), Some("permanent"), None),
    (Some("permanent,permanent"), Some("permanent"), None),
    (Some("permanent,actual"), None, Some("permanent cannot be combined with actual/next")),
    (Some("actual,permanent"), None, Some("permanent cannot be combined with actual/next")),
    (Some("x"), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("actual;next"), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("actual next"), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("actual,actual"), Some("actual"), None),
    (Some("actual,next,permanent"), None, Some("permanent cannot be combined with actual/next")),
    (Some("actual,next,actual"), Some("actual,next"), None),
    (Some("\u{feff}next"), Some("next"), None),
    (Some("next\u{feff}"), Some("next"), None),
    (Some("next"), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("\u{a0}next"), Some("next"), None),
    (Some(" next "), Some("next"), None),
    (Some("NEXT,\tactual"), Some("next,actual"), None),
    (Some("tomorrow"), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("null"), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("undefined"), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("0"), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("actual,"), Some("actual"), None),
    (Some(",actual"), Some("actual"), None),
    (Some("ACTUAL"), Some("actual"), None),
    (Some("aCtUaL"), Some("actual"), None),
    (Some("ǸEXT"), None, Some("schedule must be permanent, actual, next or actual,next")),
    (Some("Kext"), None, Some("schedule must be permanent, actual, next or actual,next")),
];

const ENABLED_CASES: &[(Option<&str>, bool)] = &[
    (None, true),
    (Some(""), true),
    (Some("true"), true),
    (Some("false"), false),
    (Some("FALSE"), false),
    (Some("False"), false),
    (Some(" false "), false),
    (Some("0"), false),
    (Some(" 0"), false),
    (Some("off"), false),
    (Some("OFF"), false),
    (Some(" Off\t"), false),
    (Some("no"), false),
    (Some("NO"), false),
    (Some("yes"), true),
    (Some("1"), true),
    (Some("on"), true),
    (Some("disabled"), true),
    (Some("n"), true),
    (Some("f"), true),
    (Some("\u{feff}false"), false),
    (Some("false\u{feff}"), false),
    (Some("false"), true),
    (Some("\u{a0}false"), false),
    (Some("falsé"), true),
    (Some("İ"), true),
    (Some("nO"), false),
    (Some("oFf"), false),
];

const D_BASE_ACTUAL: &str = D1;
const D_BASE_NEXT: &str = D59;
const D_BASE_PERMANENT: &str = D60;
const D_BASE_ACTUAL_NO_STAMP: &str = D72;
fn week_json(week_start: &str) -> &'static str {
    match week_start {
        "2026-11-02" => D1,
        "2026-10-19" => D2,
        "2026-10-26" => D3,
        "2027-03-22" => D4,
        "2027-03-29" => D5,
        other => panic!("no snapshot for {other}"),
    }
}

#[test]
fn m_actual_week_full() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D1)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B1,
    });
}

#[test]
fn m_actual_and_next_over_october_dst() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D2), ("next", D3)],
        groups: &[],
        now: "2026-10-20T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden + příští týden)",
        body: B2,
    });
}

#[test]
fn m_actual_and_next_over_march_dst() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D4), ("next", D5)],
        groups: &[],
        now: "2027-03-24T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden + příští týden)",
        body: B3,
    });
}

#[test]
fn m_next_then_actual_keeps_source_order_in_label() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("next", D6), ("actual", D1)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (příští týden + tento týden)",
        body: B4,
    });
}

#[test]
fn m_next_only() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("next", D6)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (příští týden)",
        body: B5,
    });
}

#[test]
fn m_permanent_default_semester_end() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_permanent_permanent_label_with_diacritics_title() {
    module_case(&ModuleCase {
        kind: "Teacher",
        id: "Pří.X",
        name: Some("Příliš žluťoučký, kůň; úpěl"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh Příliš žluťoučký\\, kůň\\; úpěl (stálý)",
        body: B7,
    });
}

#[test]
fn m_permanent_semester_end_env_valid_future() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some("2027-01-29"),
        title: "Rozvrh SYN.A (stálý)",
        body: B8,
    });
}

#[test]
fn m_permanent_semester_end_env_equal_to_today() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some("2026-11-04"),
        title: "Rozvrh SYN.A (stálý)",
        body: B9,
    });
}

#[test]
fn m_permanent_semester_end_env_past_ignored() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some("2026-11-03"),
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_permanent_semester_end_env_malformed_word() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some("leden"),
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_permanent_semester_end_env_malformed_short_month() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some("2027-1-5"),
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_permanent_semester_end_env_empty() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some(""),
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_permanent_semester_end_env_padded() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some(" 2027-01-29 "),
        title: "Rozvrh SYN.A (stálý)",
        body: B8,
    });
}

#[test]
fn m_permanent_semester_end_env_summer_dst_end() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some("2027-06-30"),
        title: "Rozvrh SYN.A (stálý)",
        body: B10,
    });
}

#[test]
fn m_permanent_semester_end_env_far_future() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some("9999-12-31"),
        title: "Rozvrh SYN.A (stálý)",
        body: B11,
    });
}

#[test]
fn m_permanent_semester_end_env_with_time_suffix() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: Some("2027-01-29T10:00"),
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_permanent_semester_end_env_today_is_monday_skips_later_days() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-02T09:00:00Z",
        semester_end: Some("2026-11-02"),
        title: "Rozvrh SYN.A (stálý)",
        body: B12,
    });
}

#[test]
fn m_permanent_now_jan31_235959_prague() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-01-31T22:59:59Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B13,
    });
}

#[test]
fn m_permanent_now_feb01_000000_prague() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-01-31T23:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B14,
    });
}

#[test]
fn m_permanent_now_jan01_prague_utc_dec31() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-12-31T23:30:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B15,
    });
}

#[test]
fn m_permanent_now_jan01_noon() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-01-01T12:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B15,
    });
}

#[test]
fn m_permanent_now_jun30_235959_prague() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-06-30T21:59:59Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B16,
    });
}

#[test]
fn m_permanent_now_jul01_000000_prague() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-06-30T22:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B17,
    });
}

#[test]
fn m_permanent_now_aug31_235959_prague() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-08-31T21:59:59Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B18,
    });
}

#[test]
fn m_permanent_now_sep01_000000_prague() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-08-31T22:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B18,
    });
}

#[test]
fn m_permanent_now_sep01_noon() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-09-01T10:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B18,
    });
}

#[test]
fn m_permanent_now_dec31_utc_is_jan01_prague() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-12-31T23:30:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B19,
    });
}

#[test]
fn m_permanent_now_feb29_leap_year() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2028-02-29T12:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B20,
    });
}

#[test]
fn m_permanent_now_sunday() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-08T12:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_permanent_now_monday_after_midnight_prague() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-01T23:30:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_permanent_now_march_dst_switch_night() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2027-03-28T00:30:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B21,
    });
}

#[test]
fn m_permanent_now_october_dst_switch_night() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-10-25T00:30:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B22,
    });
}

#[test]
fn m_permanent_now_milliseconds_in_now() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &[],
        now: "2026-11-04T09:00:00.789Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_permanent_group_filter_keeps_whole_class() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D7)],
        groups: &["2.sk"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B23,
    });
}

#[test]
fn m_permanent_ignores_cancelled_bad_hours_and_weekend_days() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D8)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B24,
    });
}

#[test]
fn m_permanent_duplicate_slots_get_counters_and_changed_is_dropped() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D9)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B25,
    });
}

#[test]
fn m_permanent_days_off_and_week_start_ignored() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D10)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B6,
    });
}

#[test]
fn m_group_filter_one() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["1.sk"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B26,
    });
}

#[test]
fn m_group_filter_two_reversed() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["2.sk", "1.sk"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B27,
    });
}

#[test]
fn m_group_filter_all() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["all"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B28,
    });
}

#[test]
fn m_group_filter_all_with_others() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["1.sk", "all"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B28,
    });
}

#[test]
fn m_group_filter_spelled_differently() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["1. sk"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B26,
    });
}

#[test]
fn m_group_filter_code_form() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["sk2"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B29,
    });
}

#[test]
fn m_group_filter_tvk() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["TVk1"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B30,
    });
}

#[test]
fn m_group_filter_unknown_group() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["xyz"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B31,
    });
}

#[test]
fn m_group_filter_czech_group() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["Žluťoučká skupina"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B32,
    });
}

#[test]
fn m_group_filter_upper_case_filter() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["1.SK"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B26,
    });
}

#[test]
fn m_group_filter_ak() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D11)],
        groups: &["2.ak"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B33,
    });
}

#[test]
fn m_days_off_variants() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D12)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B34,
    });
}

#[test]
fn m_days_off_with_dated_lessons_share_uid_counter_space() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D13), ("next", D14)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden + příští týden)",
        body: B35,
    });
}

#[test]
fn m_changed_and_removed_variants() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D15)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B36,
    });
}

#[test]
fn m_missing_room_teacher_subject() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D16)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B37,
    });
}

#[test]
fn m_empty_timetable() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D17)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B38,
    });
}

#[test]
fn m_empty_timetable_actual_and_next() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D17), ("next", D18)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden + příští týden)",
        body: B38,
    });
}

#[test]
fn m_empty_permanent() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("permanent", D19)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (stálý)",
        body: B38,
    });
}

#[test]
fn m_name_missing_uses_id() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: None,
        sources: &[("actual", D17)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN (tento týden)",
        body: B38,
    });
}

#[test]
fn m_name_empty_uses_id() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some(""),
        sources: &[("actual", D17)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN (tento týden)",
        body: B38,
    });
}

#[test]
fn m_name_with_specials() {
    module_case(&ModuleCase {
        kind: "Room",
        id: "R1",
        name: Some("A,B;C\\D\nE"),
        sources: &[("actual", D17)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh A\\,B\\;C\\\\D\\nE (tento týden)",
        body: B38,
    });
}

#[test]
fn m_no_sources() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A ()",
        body: B38,
    });
}

#[test]
fn m_uid_slug_diacritics_and_symbols() {
    module_case(&ModuleCase {
        kind: "Teacher",
        id: "Příliš-žluťoučký.kůň_úpěl",
        name: Some("T"),
        sources: &[("actual", D20)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh T (tento týden)",
        body: B39,
    });
}

#[test]
fn m_uid_counters_for_identical_slots() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D21)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B40,
    });
}

#[test]
fn m_uid_counters_for_groups_that_slug_alike() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D22)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B41,
    });
}

#[test]
fn m_sort_punctuation_groups_like_icu() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D23)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B42,
    });
}

#[test]
fn m_uid_key_collision_between_group_and_hour_text() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D24)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B43,
    });
}

#[test]
fn m_uid_slug_latin_extended_b_letters() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D25)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B44,
    });
}

#[test]
fn m_uid_slug_latin_extended_additional_letters() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D26)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B45,
    });
}

#[test]
fn m_uid_slug_digraph_letters() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D27)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B46,
    });
}

#[test]
fn m_uid_slug_ligature_and_stroke_letters_have_no_decomposition() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D28)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B47,
    });
}

#[test]
fn m_folding_multibyte_boundaries() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D29)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B48,
    });
}

#[test]
fn m_folding_long_text_fields() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D30)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B49,
    });
}

#[test]
fn m_escaping_all_fields() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D31)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B50,
    });
}

#[test]
fn m_date_resolution() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D32)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B51,
    });
}

#[test]
fn m_date_resolution_without_week_start() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D33)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B52,
    });
}

#[test]
fn m_date_resolution_empty_week_start() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D34)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B52,
    });
}

#[test]
fn m_date_resolution_week_start_across_year() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D35)],
        groups: &[],
        now: "2026-12-29T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B53,
    });
}

#[test]
fn m_date_resolution_garbage_week_start_skips_dateless() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D36)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B54,
    });
}

#[test]
fn m_last_update_iso_millis() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D37)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B55,
    });
}

#[test]
fn m_last_update_iso_no_millis() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D38)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B55,
    });
}

#[test]
fn m_last_update_iso_offset() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D39)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B55,
    });
}

#[test]
fn m_last_update_iso_negative_offset() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D40)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B55,
    });
}

#[test]
fn m_last_update_date_only() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D41)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B56,
    });
}

#[test]
fn m_last_update_missing() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D42)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B57,
    });
}

#[test]
fn m_last_update_null() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D43)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B57,
    });
}

#[test]
fn m_last_update_garbage() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D44)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B57,
    });
}

#[test]
fn m_last_update_empty() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D45)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B57,
    });
}

#[test]
fn m_last_update_iso_microseconds() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D46)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B55,
    });
}

#[test]
fn m_last_update_iso_without_seconds() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D47)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B55,
    });
}

#[test]
fn m_last_update_year_month() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D48)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B58,
    });
}

#[test]
fn m_last_update_rfc2822() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D49)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B55,
    });
}

#[test]
fn m_last_update_leap_second_like() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D50)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B57,
    });
}

#[test]
fn m_last_update_year_1() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D51)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B59,
    });
}

#[test]
fn m_last_update_far_future() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D52)],
        groups: &[],
        now: "2026-11-05T10:20:30.456Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B60,
    });
}

#[test]
fn m_last_update_per_source_differs() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D1), ("next", D53)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden + příští týden)",
        body: B61,
    });
}

#[test]
fn m_sort_by_group_same_slot() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D54)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B62,
    });
}

#[test]
fn m_sort_by_day_hour_unordered_input() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D55)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B63,
    });
}

#[test]
fn m_sort_is_stable_for_equal_keys() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D56)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B64,
    });
}

#[test]
fn m_sort_dated_week_with_filter_and_group_null_first() {
    module_case(&ModuleCase {
        kind: "Class",
        id: "SYN",
        name: Some("SYN.A"),
        sources: &[("actual", D57)],
        groups: &["1.sk", "2.sk"],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh SYN.A (tento týden)",
        body: B65,
    });
}

#[test]
fn m_kinds_teacher_and_room() {
    module_case(&ModuleCase {
        kind: "Room",
        id: "U101",
        name: Some("U101"),
        sources: &[("actual", D58)],
        groups: &[],
        now: "2026-11-04T09:00:00Z",
        semester_end: None,
        title: "Rozvrh U101 (tento týden)",
        body: B66,
    });
}

#[tokio::test]
async fn r_default_both_weeks() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_trailing_slash() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics/",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_actual() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_next() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=next",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (příští týden)", body: B68 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_permanent() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B69 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_upper_case() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=ACTUAL,Next",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_reversed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=next,actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (příští týden + tento týden)", body: B70 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_spaces() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=%20actual%20,%20next",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_plus_is_space() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual,+next",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_duplicates() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual,actual,next",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_repeated_param() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual&schedule=next",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_repeated_param_with_permanent() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent&schedule=next",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"permanent cannot be combined with actual/next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_schedule_repeated_param_three() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=next&schedule=actual&schedule=next",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (příští týden + tento týden)", body: B70 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_empty_value_is_default() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_comma_only() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=,",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"schedule must be permanent, actual, next or actual,next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_schedule_trailing_comma() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual,",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_only_spaces() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=%20",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"schedule must be permanent, actual, next or actual,next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_schedule_unknown() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=tomorrow",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"schedule must be permanent, actual, next or actual,next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_schedule_unknown_among_known() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual,tomorrow",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"schedule must be permanent, actual, next or actual,next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_schedule_permanent_with_actual() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent,actual",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"permanent cannot be combined with actual/next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_schedule_permanent_twice_is_one() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent,permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B69 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_bracket_key_is_other_param() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule[]=next",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_percent_comma() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual%2Cnext",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_bad_percent() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=%zz",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"schedule must be permanent, actual, next or actual,next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_schedule_bom_is_trimmed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=%EF%BB%BFnext",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (příští týden)", body: B68 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_nel_is_not_trimmed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=%C2%85next",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"schedule must be permanent, actual, next or actual,next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_schedule_nbsp_is_trimmed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=%C2%A0next%C2%A0",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (příští týden)", body: B68 },
    })
    .await;
}

#[tokio::test]
async fn r_schedule_unicode() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=t%C3%BDden",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"schedule must be permanent, actual, next or actual,next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_query_ignores_unknown_params() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?foo=bar&schedule=next&x",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (příští týden)", body: B68 },
    })
    .await;
}

#[tokio::test]
async fn r_group_single() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B71 },
    })
    .await;
}

#[tokio::test]
async fn r_group_comma_list() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk,2.sk",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_spaces_trimmed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%201.sk%20,%202.sk%20",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_nbsp_trimmed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%C2%A01.sk%C2%A0",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B71 },
    })
    .await;
}

#[tokio::test]
async fn r_group_bom_trimmed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%EF%BB%BF1.sk",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B71 },
    })
    .await;
}

#[tokio::test]
async fn r_group_empty_value() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_only_commas() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=,,,",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_only_space() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%20",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_trailing_comma() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk,",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B71 },
    })
    .await;
}

#[tokio::test]
async fn r_group_repeated_is_ignored() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk&group=2.sk",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_repeated_invalid_is_ignored() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%3Cscript%3E&group=1.sk",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_all() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=all",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_ten_is_ok() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk,2.sk,3.sk,4.sk,5.sk,6.sk,7.sk,8.sk,9.sk,10.sk",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_eleven_is_too_many() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk,2.sk,3.sk,4.sk,5.sk,6.sk,7.sk,8.sk,9.sk,10.sk,11.sk",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_eleven_with_empty_entries_counts_only_real() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk,,2.sk,,3.sk,,4.sk,,5.sk,,6.sk,,7.sk,,8.sk,,9.sk,,10.sk",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_group_eleven_duplicates_still_too_many() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk,1.sk,1.sk,1.sk,1.sk,1.sk,1.sk,1.sk,1.sk,1.sk,1.sk,",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_40_chars_ok() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B72 },
    })
    .await;
}

#[tokio::test]
async fn r_group_41_chars_invalid() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_40_czech_letters_ok() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B72 },
    })
    .await;
}

#[tokio::test]
async fn r_group_41_czech_letters_invalid() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE%C5%BE",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_40_astral_letters_is_invalid_or_ok() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80%F0%9D%90%80",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B72 },
    })
    .await;
}

#[tokio::test]
async fn r_group_czech() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%C5%BDlu%C5%A5ou%C4%8Dk%C3%A1%20skupina",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B72 },
    })
    .await;
}

#[tokio::test]
async fn r_group_inner_spaces_and_symbols() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=a%20b_c-d.e",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B72 },
    })
    .await;
}

#[tokio::test]
async fn r_group_forbidden_char_semicolon() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=a%3Bb",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_forbidden_char_slash() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=a%2Fb",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_forbidden_char_quote() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=a%22b",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_forbidden_one_of_many() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk%2C%3Cb%3E%2C2.sk",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_script() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%3Cscript%3E",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_newline_inside() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=a%0Ab",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_newline_edges_trimmed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%0A1.sk%0D%0A",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B71 },
    })
    .await;
}

#[tokio::test]
async fn r_group_plus_is_space() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=a+b",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B72 },
    })
    .await;
}

#[tokio::test]
async fn r_group_other_digit_number_letters() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%D9%A3x%C2%B2",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B72 },
    })
    .await;
}

#[tokio::test]
async fn r_group_with_schedule_permanent() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent&group=2.sk",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B73 },
    })
    .await;
}

#[tokio::test]
async fn r_group_invalid_utf8() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%FF",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_schedule_invalid_utf8() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=%FFnext",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"schedule must be permanent, actual, next or actual,next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_semicolon_is_not_a_separator() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=1.sk;2.sk",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_bad_percent() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?group=%zz",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid group\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_group_valid_but_schedule_invalid_reports_schedule_first() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=x&group=%3C",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"schedule must be permanent, actual, next or actual,next\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_unknown_kind() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Hacker/SYN.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_kind_lower_case() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/class/SYN.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_kind_teacher_missing_doc() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Teacher/SYN.ics",
        status: 404,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Timetable not found\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_kind_teacher() {
    route_case(&RouteCase {
        docs: &[("timetables/Teacher_AB_Actual", D61)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Teacher/AB.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Teacher-AB.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh Příklad Ab (tento týden)", body: B74 },
    })
    .await;
}

#[tokio::test]
async fn r_kind_room_and_next() {
    route_case(&RouteCase {
        docs: &[("timetables/Room_U101_Next", D62)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Room/U101.ics?schedule=next",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Room-U101.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh U101 (příští týden)", body: B75 },
    })
    .await;
}

#[tokio::test]
async fn r_missing_ics_extension() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN",
        status: 404,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_missing_ics_with_query() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN?schedule=next",
        status: 404,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_wrong_extension() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ical",
        status: 404,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_empty_id_before_ics() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/.ics",
        status: 404,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_double_extension() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics.ics",
        status: 404,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Timetable not found\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_double_extension_existing() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_X.ics_Actual", D1)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/X.ics.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-X.ics.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B76 },
    })
    .await;
}

#[tokio::test]
async fn r_id_with_dot_ok() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_A.B_Actual", D1)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/A.B.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-A.B.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B77 },
    })
    .await;
}

#[tokio::test]
async fn r_id_starting_with_dot() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/.A.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_id_starting_with_dash_ok() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_-A_Actual", D1)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/-A.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class--A.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B78 },
    })
    .await;
}

#[tokio::test]
async fn r_id_underscore_digits_ok() {
    route_case(&RouteCase {
        docs: &[("timetables/Class__1_2_Actual", D1)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/_1_2.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-_1_2.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B79 },
    })
    .await;
}

#[tokio::test]
async fn r_id_64_chars_ok() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa_Actual", D1)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B80 },
    })
    .await;
}

#[tokio::test]
async fn r_id_65_chars() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_id_percent_encoded_czech() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/%C4%8D.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_id_percent_encoded_plain_letter() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/S%59N.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_id_percent_encoded_dot() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_A.B_Actual", D1)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/A%2EB.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-A.B.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B77 },
    })
    .await;
}

#[tokio::test]
async fn r_id_percent_encoded_slash() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/A%2FB.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_id_percent_encoded_space() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/A%20B.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_id_percent_encoded_dot_ics() {
    route_case(&RouteCase {
        docs: &[],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN%2Eics",
        status: 404,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_id_percent_encoded_nul() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/A%00B.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_id_percent_encoded_newline() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN%0A.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_id_malformed_percent() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/%E0%A4%A.ics",
        status: 400,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_id_malformed_percent_lone() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/%.ics",
        status: 400,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_id_with_plus() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/A+B.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_id_path_traversal() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/..%2F..%2Fx.ics",
        status: 400,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Invalid timetable type or id\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_extra_path_segment() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics/extra",
        status: 404,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_missing_id_segment() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class.ics",
        status: 404,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_double_slash_in_path() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical//Class/SYN.ics",
        status: 404,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_not_found_no_documents() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/NOPE.ics",
        status: 404,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Timetable not found\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_not_found_permanent_only_requested() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 404,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Timetable not found\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_only_next_exists_for_default() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Next", D63)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh Jiné jméno (příští týden)", body: B5 },
    })
    .await;
}

#[tokio::test]
async fn r_only_actual_exists_for_default() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_title_comes_from_first_existing_doc() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D64), ("timetables/Class_SYN_Next", D65)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh Z Actual (tento týden + příští týden)", body: B81 },
    })
    .await;
}

#[tokio::test]
async fn r_title_when_first_doc_has_no_name_ignores_second() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D66), ("timetables/Class_SYN_Next", D65)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN (tento týden + příští týden)", body: B81 },
    })
    .await;
}

#[tokio::test]
async fn r_title_when_name_is_empty_string() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D67)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_title_when_name_is_null() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D68)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_title_when_name_is_number() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D69)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh 5 (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_title_when_name_is_zero() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D70)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_title_with_specials() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D71)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh A\\, B\\; C\\\\D (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_disabled_false() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "false")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 404,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"iCal export je vypnutý\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_disabled_zero() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "0")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 404,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"iCal export je vypnutý\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_disabled_off_padded_upper() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", " OFF ")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 404,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"iCal export je vypnutý\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_disabled_no() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "no")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 404,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"iCal export je vypnutý\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_disabled_precedes_validation() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "false")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Hacker/SYN.ics?schedule=x&group=%3C",
        status: 404,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"iCal export je vypnutý\"}"),
    })
    .await;
}

#[tokio::test]
async fn r_disabled_without_ics_is_plain_404() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "false")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN",
        status: 404,
        ctype: Some("text/html; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Any,
    })
    .await;
}

#[tokio::test]
async fn r_enabled_true() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "true")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_enabled_one() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "1")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_enabled_yes_unknown_word() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "yes")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_enabled_empty() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_enabled_falsey_looking_but_not_listed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("ICAL_ENABLED", "disabled")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden + příští týden)", body: B67 },
    })
    .await;
}

#[tokio::test]
async fn r_permanent_semester_end_env() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("SEMESTER_END", "2027-01-29")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B82 },
    })
    .await;
}

#[tokio::test]
async fn r_permanent_semester_end_env_malformed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("SEMESTER_END", "leden")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B69 },
    })
    .await;
}

#[tokio::test]
async fn r_permanent_semester_end_env_padded() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[("SEMESTER_END", "  2027-01-29\t")],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B82 },
    })
    .await;
}

#[tokio::test]
async fn r_permanent_in_february() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2027-02-01T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B83 },
    })
    .await;
}

#[tokio::test]
async fn r_permanent_in_august() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D1), ("timetables/Class_SYN_Next", D59), ("timetables/Class_SYN_Permanent", D60)],
        env: &[],
        now: "2027-08-15T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B84 },
    })
    .await;
}

#[tokio::test]
async fn r_dtstamp_falls_back_to_clock() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D72)],
        env: &[],
        now: "2026-11-04T09:00:00.987Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B85 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_null() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D73)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B86 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_key_missing() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D74)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B86 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_full() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D75)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B87 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_empty_object() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D76)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B86 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_without_raw() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D77)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B88 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_without_description() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D78)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B89 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_null_description() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D79)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B90 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_null_raw() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D80)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B87 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_numbers() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D81)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B91 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_change_info_extra_keys() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D82)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B87 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_minimal_keys_of_old_writer() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D83)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B92 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_date_key() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D84)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_room_key() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D85)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B94 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_group_key() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D86)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_theme_key() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D87)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_optional_keys_at_all() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D88)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B94 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_day_name() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D89)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_type() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D90)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_changed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D91)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_subject() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D92)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B95 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_teacher() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D93)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B96 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_hour_is_skipped() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D94)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B97 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_day_with_date() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D95)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_without_day_without_date_uses_nothing() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D96)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B38 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_null_strings() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D97)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B98 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_null_changed() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D98)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_numbers_for_strings_room() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D99)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B99 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_numbers_for_strings_group() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D100)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B100 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_numbers_for_strings_theme() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D101)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B101 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_numbers_for_strings_teacher_subject() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D102)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B102 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_number_zero_for_strings() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D103)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B103 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_booleans_for_strings() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D104)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B104 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_type_number() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D105)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_extra_lesson_keys() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D106)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_extra_document_keys() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D107)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_hour_null() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D108)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B105 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_days_off_missing() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D109)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B106 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_days_off_null() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D110)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B106 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_days_off_empty() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D111)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B106 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_days_off_entry_without_name() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D112)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B107 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_days_off_entry_null_name() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D113)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B107 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_days_off_entry_numeric_name() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D114)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B108 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_days_off_entry_without_date() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D115)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B106 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_days_off_entry_null_date() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D116)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B106 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_days_off_entry_extra_keys() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D117)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B109 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_week_start_missing() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D118)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B110 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_week_start_null_with_dates() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D119)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_week_start_null_without_dates() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D120)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B110 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_week_start_empty_string() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D121)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B110 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_week_start_from_dates_only() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D122)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B1 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_data_missing() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D123)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B110 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_data_null() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D124)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B110 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_data_empty() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D125)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B110 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_document_empty_object() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D126)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN (tento týden)", body: B38 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_document_empty_next_and_actual() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D126), ("timetables/Class_SYN_Next", D126)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN (tento týden + příští týden)", body: B38 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_last_update_iso() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D127)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B93 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_last_update_firestore_timestamp() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D128)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B111 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_last_update_missing() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D72)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B85 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_last_update_null() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D129)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B111 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_last_update_number() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D130)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B111 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_last_update_garbage_string() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D131)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B111 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_last_update_date_only() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D132)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B112 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_last_update_in_permanent_missing() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Permanent", D133)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B113 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_permanent_week_start_missing_and_days_off_missing() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Permanent", D134)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B6 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_permanent_lessons_with_dates_set() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Permanent", D135)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=permanent",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (stálý)", body: B114 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_writer_removed_copy_from_permanent() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D136)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B115 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_writer_absent_lesson() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D137)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B116 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_writer_legacy_lesson_day_minus_one() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D138)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B38 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_writer_legacy_page_week_start_null() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D139)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B38 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_writer_unicode_everywhere() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D140)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B117 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_many_lessons_same_slot() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D141)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 200,
        ctype: Some("text/calendar; charset=utf-8"),
        disposition: Some("inline; filename=\"rozvrh-Class-SYN.ics\""),
        cache_control: Some("public, max-age=900, s-maxage=900, stale-while-revalidate=3600"),
        body: Expect::Ics { title: "Rozvrh SYN.A (tento týden)", body: B118 },
    })
    .await;
}

#[tokio::test]
async fn r_shape_lesson_null_element_in_data() {
    route_case(&RouteCase {
        docs: &[("timetables/Class_SYN_Actual", D142)],
        env: &[],
        now: "2026-11-04T09:00:00Z",
        uri: "/api/ical/Class/SYN.ics?schedule=actual",
        status: 500,
        ctype: Some("application/json; charset=utf-8"),
        disposition: None,
        cache_control: None,
        body: Expect::Text("{\"error\":\"Failed to build calendar\"}"),
    })
    .await;
}

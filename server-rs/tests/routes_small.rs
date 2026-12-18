//! Behaviour tests for the ports of `routes/validation.js`, `routes/groups.js` and
//! `routes/csp-report.js`. The expected values of the validation table and of the CSP
//! table were produced by running the Node originals (validation.js directly,
//! csp-report.js behind `express.json({ limit: '50kb' })` as mounted in routes/index.js).
//! Deliberate differences from Node are listed in PORTING.md ("Known differences from
//! the Node server"); their cases expect the Rust behaviour.

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Duration, TimeZone, Utc};
use http_body_util::BodyExt;
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::routes::validation::*;
use lepsi_rozvrh_server::routes::{csp_report, groups};
use lepsi_rozvrh_server::state::{AppState, TestState};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap()
}

fn test_state() -> TestState {
    TestState::new(Config::default(), t0())
}

// ---------------------------------------------------------------------------
// validation
// ---------------------------------------------------------------------------

fn run_validator(kind: &str, input: &Value) -> Option<String> {
    match kind {
        "fcm" => validate_fcm_token(input),
        "watched" => validate_watched_timetables(input),
        "fav" => validate_favorites(input),
        other => panic!("unknown validator {other}"),
    }
}

/// (validator, JSON input, expected result of the JS validator)
const VALIDATION_TABLE: &[(&str, &str, Option<&str>)] = &[
    ("fcm", r##""abc""##, None),
    ("fcm", r##""""##, Some("token must be a non-empty string")),
    ("fcm", r##"" ""##, Some("token must be a non-empty string")),
    ("fcm", r##""\t\n\r""##, Some("token must be a non-empty string")),
    ("fcm", r##""\u00a0""##, Some("token must be a non-empty string")),
    ("fcm", r##""\ufeff""##, Some("token must be a non-empty string")),
    ("fcm", r##""\u0085""##, None),
    ("fcm", r##""\u200b""##, None),
    ("fcm", r##""\u180e""##, None),
    ("fcm", r##""\u2028""##, Some("token must be a non-empty string")),
    ("fcm", r##""\u3000""##, Some("token must be a non-empty string")),
    ("fcm", r##""\u1680""##, Some("token must be a non-empty string")),
    ("fcm", r##""\u202f""##, Some("token must be a non-empty string")),
    ("fcm", r##""\u000b""##, Some("token must be a non-empty string")),
    ("fcm", r##""\u000c""##, Some("token must be a non-empty string")),
    ("fcm", r##""\u2000""##, Some("token must be a non-empty string")),
    ("fcm", r##"" a ""##, None),
    ("fcm", r##"null"##, Some("token must be a non-empty string")),
    ("fcm", r##"1"##, Some("token must be a non-empty string")),
    ("fcm", r##"0"##, Some("token must be a non-empty string")),
    ("fcm", r##"true"##, Some("token must be a non-empty string")),
    ("fcm", r##"false"##, Some("token must be a non-empty string")),
    ("fcm", r##"[]"##, Some("token must be a non-empty string")),
    ("fcm", r##"["a"]"##, Some("token must be a non-empty string")),
    ("fcm", r##"{}"##, Some("token must be a non-empty string")),
    ("fcm", r##"{"a":1}"##, Some("token must be a non-empty string")),
    ("fcm", r##"1.5"##, Some("token must be a non-empty string")),
    ("watched", r##"null"##, Some("watchedTimetables must be an array")),
    ("watched", r##"1"##, Some("watchedTimetables must be an array")),
    ("watched", r##""x""##, Some("watchedTimetables must be an array")),
    ("watched", r##"{}"##, Some("watchedTimetables must be an array")),
    ("watched", r##"{"length":0}"##, Some("watchedTimetables must be an array")),
    ("watched", r##"true"##, Some("watchedTimetables must be an array")),
    ("watched", r##"[]"##, None),
    ("watched", r##"[null]"##, Some("Invalid watchedTimetables item")),
    ("watched", r##"[1]"##, Some("Invalid watchedTimetables item")),
    ("watched", r##"["x"]"##, Some("Invalid watchedTimetables item")),
    ("watched", r##"[[]]"##, Some("Invalid watchedTimetables item")),
    ("watched", r##"[[1]]"##, Some("Invalid watchedTimetables item")),
    ("watched", r##"[true]"##, Some("Invalid watchedTimetables item")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual"}]"##, None),
    ("watched", r##"[{"id":"a","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item type")),
    ("watched", r##"[{"type":"Student","id":"a","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item type")),
    ("watched", r##"[{"type":"class","id":"a","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item type")),
    ("watched", r##"[{"type":["Class"],"id":"a","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item type")),
    ("watched", r##"[{"type":null,"id":"a","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item type")),
    ("watched", r##"[{"type":"Room","id":"a","scheduleType":"Next"}]"##, None),
    ("watched", r##"[{"type":"Teacher","id":"a","scheduleType":"Permanent"}]"##, None),
    ("watched", r##"[{"type":"Class","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item id")),
    ("watched", r##"[{"type":"Class","id":null,"scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item id")),
    ("watched", r##"[{"type":"Class","id":5,"scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item id")),
    ("watched", r##"[{"type":"Class","id":["a"],"scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item id")),
    ("watched", r##"[{"type":"Class","id":{},"scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item id")),
    ("watched", r##"[{"type":"Class","id":"  ","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item id")),
    ("watched", r##"[{"type":"Class","id":" ﻿","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item id")),
    ("watched", r##"[{"type":"Class","id":"","scheduleType":"Actual"}]"##, None),
    ("watched", r##"[{"type":"Class","id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","scheduleType":"Actual"}]"##, None),
    ("watched", r##"[{"type":"Class","id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item id")),
    ("watched", r##"[{"type":"Class","id":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","scheduleType":"Actual"}]"##, None),
    ("watched", r##"[{"type":"Class","id":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item id")),
    ("watched", r##"[{"type":"Class","id":"a","scheduleType":"actual"}]"##, Some("Invalid watchedTimetables item scheduleType")),
    ("watched", r##"[{"type":"Class","id":"a","scheduleType":null}]"##, Some("Invalid watchedTimetables item scheduleType")),
    ("watched", r##"[{"type":"Class","id":"a"}]"##, Some("Invalid watchedTimetables item scheduleType")),
    ("watched", r##"[{"type":"Class","id":"a","scheduleType":"Actual","name":null}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":""}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]"##, Some("Invalid watchedTimetables item name")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀"}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀"}]"##, Some("Invalid watchedTimetables item name")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":5}]"##, Some("Invalid watchedTimetables item name")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":0}]"##, Some("Invalid watchedTimetables item name")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":false}]"##, Some("Invalid watchedTimetables item name")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":[]}]"##, Some("Invalid watchedTimetables item name")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","name":{}}]"##, Some("Invalid watchedTimetables item name")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":null}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":[]}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":["a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a"]}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":["a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a","a"]}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":["😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀"]}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":["😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀"]}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":[""]}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":[" "]}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":["a","a"]}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":[1]}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":[null]}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":[["a"]]}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":"a"}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":{}}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","groupFilters":0}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","notificationTypes":null}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","notificationTypes":{}}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","notificationTypes":{"changes":true,"x":{"a":1}}}]"##, None),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","notificationTypes":[]}]"##, Some("Invalid watchedTimetables item notificationTypes")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","notificationTypes":"x"}]"##, Some("Invalid watchedTimetables item notificationTypes")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","notificationTypes":0}]"##, Some("Invalid watchedTimetables item notificationTypes")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","notificationTypes":false}]"##, Some("Invalid watchedTimetables item notificationTypes")),
    ("watched", r##"[{"type":"Class","id":"3.A","scheduleType":"Actual","extra":1}]"##, None),
    ("watched", r##"[{"type":"Class","id":"a","scheduleType":"Actual"},null]"##, Some("Invalid watchedTimetables item")),
    ("watched", r##"[null,{"type":"Class","id":"a","scheduleType":"Actual"}]"##, Some("Invalid watchedTimetables item")),
    ("watched", r##"[{"type":"Class","id":"a","scheduleType":"Actual"},{"type":"Bad"}]"##, Some("Invalid watchedTimetables item type")),
    ("watched", r##"[{"type":"Bad","id":5},{"type":"Class","id":"a","scheduleType":"X"}]"##, Some("Invalid watchedTimetables item type")),
    ("watched", r##"[{"type":"Class","id":"a","scheduleType":"Actual","name":5,"groupFilters":5,"notificationTypes":5}]"##, Some("Invalid watchedTimetables item name")),
    ("watched", r##"[{"type":"Class","id":"a","scheduleType":"Actual","groupFilters":5,"notificationTypes":5}]"##, Some("Invalid watchedTimetables item groupFilters")),
    ("fav", r##"null"##, Some("favoriteTimetables must be an array")),
    ("fav", r##"1"##, Some("favoriteTimetables must be an array")),
    ("fav", r##""x""##, Some("favoriteTimetables must be an array")),
    ("fav", r##"{}"##, Some("favoriteTimetables must be an array")),
    ("fav", r##"true"##, Some("favoriteTimetables must be an array")),
    ("fav", r##"[]"##, None),
    ("fav", r##"[null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null]"##, Some("Too many favorites (max 50)")),
    ("fav", r##"[null]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[1]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[[]]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"["x"]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"Class","id":"a"}]"##, None),
    ("fav", r##"[{"type":"Class","id":"a","scheduleType":"bogus","name":5}]"##, None),
    ("fav", r##"[{"type":"Teacher","id":"a"}]"##, None),
    ("fav", r##"[{"type":"Room","id":"a"}]"##, None),
    ("fav", r##"[{"type":"X","id":"a"}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"id":"a"}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"Class"}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"Class","id":""}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"Class","id":" "}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"Class","id":5}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"Class","id":null}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"Class","id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]"##, None),
    ("fav", r##"[{"type":"Class","id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"Class","id":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀"}]"##, None),
    ("fav", r##"[{"type":"Class","id":"😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀"}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":["Class"],"id":"a"}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":null,"id":"a"}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"class","id":"a"}]"##, Some("Invalid favoriteTimetables item format")),
    ("fav", r##"[{"type":"Class","id":"a"},{"type":"Class","id":"a"}]"##, None),
];

fn check_table(kind: &str) {
    let mut failures = Vec::new();
    let mut count = 0;
    for (k, json_text, expected) in VALIDATION_TABLE.iter().filter(|(k, _, _)| *k == kind) {
        count += 1;
        let input: Value = serde_json::from_str(json_text).unwrap_or_else(|e| panic!("bad table JSON {json_text}: {e}"));
        let actual = run_validator(k, &input);
        if actual.as_deref() != *expected {
            failures.push(format!("{json_text}\n    JS:   {expected:?}\n    Rust: {actual:?}"));
        }
    }
    assert!(count > 10, "table for {kind} is too small");
    assert!(failures.is_empty(), "{} mismatches:\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn fcm_token_table_matches_js() {
    check_table("fcm");
}

#[test]
fn watched_timetables_table_matches_js() {
    check_table("watched");
}

#[test]
fn favorites_table_matches_js() {
    check_table("fav");
}

#[test]
fn constants_and_exports_match_js() {
    assert_eq!(TIMETABLE_TYPES, ["Class", "Teacher", "Room"]);
    assert_eq!(SCHEDULE_TYPES, ["Actual", "Next", "Permanent"]);
    assert_eq!(MAX_WATCHED, 200);
    assert_eq!(MAX_FAVORITES, 50);
    assert_eq!(MAX_ID_LENGTH, 64);
    assert_eq!(MAX_NAME_LENGTH, 200);
    assert_eq!(MAX_GROUP_FILTERS, 30);
    assert_eq!(MAX_FCM_TOKEN_LENGTH, 4096);
}

#[test]
fn is_plain_object_matches_js() {
    assert!(is_plain_object(&json!({})));
    assert!(is_plain_object(&json!({"a": 1})));
    for v in [json!(null), json!([]), json!([1]), json!("x"), json!(0), json!(1.5), json!(true), json!(false)] {
        assert!(!is_plain_object(&v), "{v}");
    }
}

#[test]
fn fcm_token_length_limits_in_utf16_units() {
    let ok = |s: String| validate_fcm_token(&Value::String(s)).is_none();
    assert!(ok("a".repeat(4095)));
    assert!(ok("a".repeat(4096)));
    assert!(!ok("a".repeat(4097)));
    // 😀 is two UTF-16 code units, so 2048 of them are exactly 4096
    assert!(ok("😀".repeat(2047)));
    assert!(ok("😀".repeat(2048)));
    assert!(!ok("😀".repeat(2049)));
    assert!(!ok(" ".repeat(5000)));
    assert!(!ok(format!("{}a", " ".repeat(4096))), "length counts the whitespace");
    assert!(ok(format!(" {} ", "a".repeat(4094))));
    assert!(!ok(format!(" {} ", "a".repeat(4095))));
    assert_eq!(validate_fcm_token(&json!("")).as_deref(), Some("token must be a non-empty string"));
}

#[test]
fn fcm_token_js_whitespace_is_not_unicode_whitespace() {
    // String.prototype.trim: FEFF is trimmed, U+0085 and U+200B and U+180E are not
    for (s, valid) in [
        ("\u{feff}", false),
        ("\u{a0}", false),
        ("\u{2028}\u{2029}", false),
        ("\u{3000}\u{1680}\u{202f}\u{205f}\u{2000}\u{200a}", false),
        ("\u{0b}\u{0c}", false),
        ("\u{85}", true),
        ("\u{200b}", true),
        ("\u{180e}", true),
        ("\u{0}", true),
    ] {
        assert_eq!(validate_fcm_token(&json!(s)).is_none(), valid, "{s:?}");
    }
}

fn watched_item(extra: Value) -> Value {
    let mut item = json!({ "type": "Class", "id": "3.A", "scheduleType": "Actual" });
    for (k, v) in extra.as_object().unwrap() {
        item[k] = v.clone();
    }
    json!([item])
}

#[test]
fn watched_limits_at_n_and_n_plus_one() {
    let list = |n: usize| Value::Array((0..n).map(|i| json!({"type": "Class", "id": format!("id{i}"), "scheduleType": "Actual"})).collect());
    assert_eq!(validate_watched_timetables(&list(199)), None);
    assert_eq!(validate_watched_timetables(&list(200)), None);
    assert_eq!(validate_watched_timetables(&list(201)).as_deref(), Some("Too many watched timetables (max 200)"));
    // the count is checked before the items
    assert_eq!(validate_watched_timetables(&Value::Array(vec![json!(5); 201])).as_deref(), Some("Too many watched timetables (max 200)"));
    assert_eq!(validate_watched_timetables(&Value::Array(vec![json!(5); 200])).as_deref(), Some("Invalid watchedTimetables item"));
    // duplicates are not rejected
    assert_eq!(validate_watched_timetables(&Value::Array(vec![watched_item(json!({}))[0].clone(); 200])), None);
    assert_eq!(validate_watched_timetables(&json!([])), None);
}

#[test]
fn watched_field_limits_at_n_and_n_plus_one() {
    let a = |n: usize| "a".repeat(n);
    let e = |n: usize| "😀".repeat(n);
    let id = |s: String| validate_watched_timetables(&watched_item(json!({"id": s})));
    assert_eq!(id(a(64)), None);
    assert_eq!(id(a(65)).as_deref(), Some("Invalid watchedTimetables item id"));
    assert_eq!(id(e(32)), None);
    assert_eq!(id(e(33)).as_deref(), Some("Invalid watchedTimetables item id"));
    let name = |s: String| validate_watched_timetables(&watched_item(json!({"name": s})));
    assert_eq!(name(a(200)), None);
    assert_eq!(name(a(201)).as_deref(), Some("Invalid watchedTimetables item name"));
    assert_eq!(name(e(100)), None);
    assert_eq!(name(e(101)).as_deref(), Some("Invalid watchedTimetables item name"));
    assert_eq!(name(String::new()), None, "an empty name is allowed");
    assert_eq!(name("   ".into()), None, "a blank name is allowed");
    let gf = |v: Value| validate_watched_timetables(&watched_item(json!({"groupFilters": v})));
    assert_eq!(gf(json!(vec!["a"; 30])), None);
    assert_eq!(gf(json!(vec!["a"; 31])).as_deref(), Some("Invalid watchedTimetables item groupFilters"));
    assert_eq!(gf(json!([a(64)])), None);
    assert_eq!(gf(json!([a(65)])).as_deref(), Some("Invalid watchedTimetables item groupFilters"));
    assert_eq!(gf(json!([e(32)])), None);
    assert_eq!(gf(json!([e(33)])).as_deref(), Some("Invalid watchedTimetables item groupFilters"));
    assert_eq!(gf(json!(["", " ", "a", "a"])), None, "group filters may be blank and repeated");
}

#[test]
fn watched_error_priority_follows_js_order() {
    // type, id, scheduleType, name, groupFilters, notificationTypes, in that order
    let all_bad = json!([{ "type": "x", "id": 1, "scheduleType": "y", "name": 1, "groupFilters": 1, "notificationTypes": 1 }]);
    assert_eq!(validate_watched_timetables(&all_bad).as_deref(), Some("Invalid watchedTimetables item type"));
    let no_type_err = json!([{ "type": "Room", "id": 1, "scheduleType": "y", "name": 1, "groupFilters": 1, "notificationTypes": 1 }]);
    assert_eq!(validate_watched_timetables(&no_type_err).as_deref(), Some("Invalid watchedTimetables item id"));
    let st = json!([{ "type": "Room", "id": "a", "scheduleType": "y", "name": 1, "groupFilters": 1, "notificationTypes": 1 }]);
    assert_eq!(validate_watched_timetables(&st).as_deref(), Some("Invalid watchedTimetables item scheduleType"));
    let nm = json!([{ "type": "Room", "id": "a", "scheduleType": "Next", "name": 1, "groupFilters": 1, "notificationTypes": 1 }]);
    assert_eq!(validate_watched_timetables(&nm).as_deref(), Some("Invalid watchedTimetables item name"));
    let gf = json!([{ "type": "Room", "id": "a", "scheduleType": "Next", "groupFilters": 1, "notificationTypes": 1 }]);
    assert_eq!(validate_watched_timetables(&gf).as_deref(), Some("Invalid watchedTimetables item groupFilters"));
    let nt = json!([{ "type": "Room", "id": "a", "scheduleType": "Next", "notificationTypes": 1 }]);
    assert_eq!(validate_watched_timetables(&nt).as_deref(), Some("Invalid watchedTimetables item notificationTypes"));
    // the first invalid item decides
    let items = json!([{ "type": "Room", "id": "a", "scheduleType": "Next" }, null, { "type": "bad" }]);
    assert_eq!(validate_watched_timetables(&items).as_deref(), Some("Invalid watchedTimetables item"));
}

#[test]
fn favorites_limits_and_wrong_types() {
    let list = |n: usize| Value::Array((0..n).map(|i| json!({"type": "Room", "id": format!("r{i}")})).collect());
    assert_eq!(validate_favorites(&list(49)), None);
    assert_eq!(validate_favorites(&list(50)), None);
    assert_eq!(validate_favorites(&list(51)).as_deref(), Some("Too many favorites (max 50)"));
    assert_eq!(validate_favorites(&Value::Array(vec![Value::Null; 51])).as_deref(), Some("Too many favorites (max 50)"));
    assert_eq!(validate_favorites(&Value::Array(vec![Value::Null; 50])).as_deref(), Some("Invalid favoriteTimetables item format"));
    assert_eq!(validate_favorites(&Value::Array(vec![json!({"type": "Room", "id": "r"}); 50])), None, "duplicates are fine");
    for bad in [json!(null), json!(1), json!("x"), json!({}), json!(true), json!({"0": {"type": "Room", "id": "r"}})] {
        assert_eq!(validate_favorites(&bad).as_deref(), Some("favoriteTimetables must be an array"), "{bad}");
        assert_eq!(validate_watched_timetables(&bad).as_deref(), Some("watchedTimetables must be an array"), "{bad}");
    }
    let id = |s: String| validate_favorites(&json!([{"type": "Class", "id": s}]));
    assert_eq!(id("a".repeat(64)), None);
    assert!(id("a".repeat(65)).is_some());
    assert_eq!(id("😀".repeat(32)), None);
    assert!(id("😀".repeat(33)).is_some());
    assert!(id("\u{feff} ".into()).is_some());
}

// ---------------------------------------------------------------------------
// groups
// ---------------------------------------------------------------------------

use async_trait::async_trait;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::store::{Doc, Precondition, Query, Store, Write};

const JSON_CT: &str = "application/json; charset=utf-8";

async fn request(app: &Router, method: &str, uri: &str, ct: Option<&str>, body: Vec<u8>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    let res = app.clone().oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, bytes)
}

fn groups_app(state: &AppState) -> Router {
    groups::router().with_state(state.clone())
}

async fn get_groups(state: &AppState, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    request(&groups_app(state), "GET", uri, None, vec![]).await
}

fn json_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|e| panic!("not JSON ({e}): {}", String::from_utf8_lossy(bytes)))
}

struct FailingStore(&'static str);

#[async_trait]
impl Store for FailingStore {
    async fn get_doc(&self, _path: &str) -> AppResult<Option<Doc>> {
        Err(AppError::Store(self.0.into()))
    }
    async fn list(&self, _collection: &str, _query: Query) -> AppResult<Vec<Doc>> {
        Err(AppError::Store(self.0.into()))
    }
    async fn count(&self, _collection: &str, _query: Query) -> AppResult<usize> {
        Err(AppError::Store(self.0.into()))
    }
    async fn commit(&self, _writes: Vec<Write>, _preconditions: Vec<Precondition>) -> AppResult<bool> {
        Err(AppError::Store(self.0.into()))
    }
    async fn add(&self, _collection: &str, _data: Value) -> AppResult<String> {
        Err(AppError::Store(self.0.into()))
    }
}

async fn with_definitions(data: Value) -> TestState {
    let t = test_state();
    t.store.set("definitions/current", data).await.unwrap();
    t
}

#[tokio::test]
async fn groups_returns_list_with_json_content_type() {
    let t = with_definitions(json!({ "classGroups": { "4A": ["1.sk", "2.sk", "TVk1"], "4B": [] } })).await;
    let (status, headers, body) = get_groups(&t.state, "/groups/4A").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), JSON_CT);
    assert_eq!(json_of(&body), json!({ "groups": ["1.sk", "2.sk", "TVk1"] }));
    assert_eq!(String::from_utf8(body).unwrap(), r#"{"groups":["1.sk","2.sk","TVk1"]}"#);
    let (_, _, body) = get_groups(&t.state, "/groups/4B").await;
    assert_eq!(json_of(&body), json!({ "groups": [] }));
}

#[tokio::test]
async fn groups_unknown_class_and_falsy_values_give_empty_list() {
    let t = with_definitions(json!({ "classGroups": { "N": null, "Z": 0, "E": "", "F": false } })).await;
    for class in ["4C", "N", "Z", "E", "F"] {
        let (status, _, body) = get_groups(&t.state, &format!("/groups/{class}")).await;
        assert_eq!(status, StatusCode::OK, "{class}");
        assert_eq!(json_of(&body), json!({ "groups": [] }), "{class}");
    }
    for data in [json!({}), json!({ "classGroups": null }), json!({ "classGroups": 0 }), json!({ "classGroups": "" }), json!({ "classGroups": false })] {
        let t = with_definitions(data.clone()).await;
        let (status, _, body) = get_groups(&t.state, "/groups/4A").await;
        assert_eq!((status, json_of(&body)), (StatusCode::OK, json!({ "groups": [] })), "{data}");
    }
}

#[tokio::test]
async fn groups_returns_truthy_non_array_values_unchanged() {
    // JS: `classGroups[classId] || []` passes any truthy value through
    let t = with_definitions(json!({ "classGroups": { "S": "x", "N": 5, "O": { "a": 1 }, "T": true } })).await;
    for (class, expected) in [("S", json!("x")), ("N", json!(5)), ("O", json!({"a": 1})), ("T", json!(true))] {
        let (_, _, body) = get_groups(&t.state, &format!("/groups/{class}")).await;
        assert_eq!(json_of(&body), json!({ "groups": expected }), "{class}");
    }
}

#[tokio::test]
async fn groups_missing_definitions_give_404_json() {
    let t = test_state();
    let (status, headers, body) = get_groups(&t.state, "/groups/4A").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), JSON_CT);
    assert_eq!(json_of(&body), json!({ "error": "Definitions not found in cache" }));
}

#[tokio::test]
async fn groups_store_failure_gives_500_with_message() {
    let mut t = test_state();
    t.state.store = Arc::new(FailingStore("kaboom"));
    let (status, headers, body) = get_groups(&t.state, "/groups/4A").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), JSON_CT);
    assert_eq!(json_of(&body), json!({ "error": "kaboom" }));
}

#[tokio::test]
async fn groups_class_id_is_percent_decoded() {
    let t = with_definitions(json!({ "classGroups": {
        "1 A": ["space"], "ě/š": ["unicode"], "a/b": ["slash"], "4A?x": ["q"], "a+b": ["plus"], "100%": ["pct"], "3.A": ["dot"], "": ["empty"]
    } })).await;
    for (uri, expected) in [
        ("/groups/1%20A", json!(["space"])),
        ("/groups/%C4%9B%2F%C5%A1", json!(["unicode"])),
        ("/groups/a%2Fb", json!(["slash"])),
        ("/groups/4A%3Fx", json!(["q"])),
        ("/groups/a+b", json!(["plus"])),
        ("/groups/a%2Bb", json!(["plus"])),
        ("/groups/100%25", json!(["pct"])),
        ("/groups/3.A", json!(["dot"])),
        ("/groups/3.A?ignored=1", json!(["dot"])),
        ("/groups/3.A/", json!(["dot"])),
        ("/groups/nope%20here", json!([])),
    ] {
        let (status, _, body) = get_groups(&t.state, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(json_of(&body), json!({ "groups": expected }), "{uri}");
    }
}

#[tokio::test]
async fn groups_malformed_percent_encoding_is_400() {
    // Express: "Failed to decode param" -> 400
    let t = with_definitions(json!({ "classGroups": {} })).await;
    for uri in ["/groups/%", "/groups/%E0%A4%A", "/groups/%ZZ", "/groups/%C0%80"] {
        assert_eq!(get_groups(&t.state, uri).await.0, StatusCode::BAD_REQUEST, "{uri}");
    }
}

#[tokio::test]
async fn groups_other_paths_and_methods_are_404() {
    let t = with_definitions(json!({ "classGroups": { "4A": ["1.sk"] } })).await;
    for uri in ["/groups", "/groups/", "/groups/4A/extra", "/group/4A", "/"] {
        assert_eq!(get_groups(&t.state, uri).await.0, StatusCode::NOT_FOUND, "{uri}");
    }
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let (status, _, _) = request(&groups_app(&t.state), method, "/groups/4A", None, vec![]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
    }
    let (status, _, body) = request(&groups_app(&t.state), "HEAD", "/groups/4A", None, vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

#[tokio::test]
async fn groups_object_prototype_names_are_ordinary_keys() {
    // Node looks these up on Object.prototype ({ groups: {} } and {}); the port treats
    // them like any other class id (PORTING.md, known differences).
    let t = with_definitions(json!({ "classGroups": { "4A": ["1.sk"], "valueOf": ["v"] } })).await;
    for (class, expected) in [("__proto__", json!([])), ("constructor", json!([])), ("toString", json!([])), ("valueOf", json!(["v"]))] {
        let (status, headers, body) = get_groups(&t.state, &format!("/groups/{class}")).await;
        assert_eq!((status, json_of(&body)), (StatusCode::OK, json!({ "groups": expected })), "{class}");
        assert!(headers.get(header::ETAG).is_none(), "no ETag (PORTING.md)");
    }
    // a non-object classGroups has no class entries
    let t = with_definitions(json!({ "classGroups": ["x", "y"] })).await;
    assert_eq!(json_of(&get_groups(&t.state, "/groups/1").await.2), json!({ "groups": [] }));
}

#[tokio::test]
async fn groups_other_methods_get_the_express_404_page() {
    let t = with_definitions(json!({ "classGroups": { "4A": ["1.sk"] } })).await;
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let res = request(&groups_app(&t.state), method, "/groups/4A?x=1", Some("application/json"), b"{}".to_vec()).await;
        assert_error_page(&res, StatusCode::NOT_FOUND, &format!("Cannot {method} /groups/4A"));
    }
    let res = get_groups(&t.state, "/groups/%E0%A4%A").await;
    assert_error_page(&res, StatusCode::BAD_REQUEST, "Bad Request");
}

#[tokio::test]
async fn groups_reads_live_data_on_every_request() {
    let t = with_definitions(json!({ "classGroups": { "4A": ["1.sk"] } })).await;
    assert_eq!(json_of(&get_groups(&t.state, "/groups/4A").await.2), json!({ "groups": ["1.sk"] }));
    t.store.set("definitions/current", json!({ "classGroups": { "4A": ["2.sk"] } })).await.unwrap();
    assert_eq!(json_of(&get_groups(&t.state, "/groups/4A").await.2), json!({ "groups": ["2.sk"] }));
}

// ---------------------------------------------------------------------------
// CSP report
// ---------------------------------------------------------------------------

use tracing_subscriber::layer::SubscriberExt;

/// Collects (level, message) of every tracing event on the current thread.
#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<(tracing::Level, String)>>>);

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogCapture {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0.lock().unwrap().push((*event.metadata().level(), visitor.0));
    }
}

impl LogCapture {
    /// Installs the capture for the current thread (tokio::test runs on one thread).
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        lepsi_rozvrh_server::test_log::reliable_scoped_capture();
        tracing::subscriber::set_default(tracing_subscriber::registry().with(self.clone()))
    }
    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().filter(|(_, m)| m.contains("CSP report")).map(|(_, m)| m.clone()).collect()
    }
}

const CSP: &str = "application/csp-report";
const CSP_PATH: &str = "/api/csp-report";

fn csp_app(t: &TestState) -> Router {
    csp_report::router().with_state(t.state.clone())
}

async fn post_csp(app: &Router, ct: Option<&str>, body: &[u8]) -> StatusCode {
    request(app, "POST", CSP_PATH, ct, body.to_vec()).await.0
}

fn one_report(directive: &str) -> Vec<u8> {
    json!({ "csp-report": { "violated-directive": directive } }).to_string().into_bytes()
}

struct Case {
    name: &'static str,
    ct: Option<&'static str>,
    enc: Option<&'static str>,
    body: &'static [u8],
    status: u16,
    lines: &'static [&'static str],
}

fn padded(n: usize) -> Vec<u8> {
    let head = r#"{"csp-report":{"violated-directive":"a"},"p":""#;
    let tail = r#""}"#;
    let mut s = String::from(head);
    s.push_str(&"x".repeat(n - head.len() - tail.len()));
    s.push_str(tail);
    assert_eq!(s.len(), n);
    s.into_bytes()
}

fn special_body(name: &str) -> Option<Vec<u8>> {
    Some(match name {
        "size_csp_10240" | "size_reports_10240" => padded(10240),
        "size_csp_10241" | "size_reports_10241" | "size_json_10241" => padded(10241),
        "size_json_51200" => padded(51200),
        "size_json_51201" => padded(51201),
        "size_text_huge" => vec![b'x'; 100_000],
        "size_csp_huge_invalid" => vec![b'x'; 20_000],
        "deep_nesting_ok" => format!("{}{}", "[".repeat(100), "]".repeat(100)).into_bytes(),
        _ => return None,
    })
}

/// Runs one table case against a fresh router; returns a description of every mismatch.
async fn run_case(c: &Case) -> Vec<String> {
    let capture = LogCapture::default();
    let _guard = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    let body = special_body(c.name).unwrap_or_else(|| c.body.to_vec());
    let mut b = Request::builder().method("POST").uri(CSP_PATH);
    if let Some(ct) = c.ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    if let Some(enc) = c.enc {
        b = b.header(header::CONTENT_ENCODING, enc);
    }
    let res = app.clone().oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let mut problems = Vec::new();
    if res.status().as_u16() != c.status {
        problems.push(format!("{}: status JS {} Rust {}", c.name, c.status, res.status().as_u16()));
    }
    let lines = capture.lines();
    if lines != c.lines {
        problems.push(format!("{}: log lines\n    JS:   {:?}\n    Rust: {:?}", c.name, c.lines, lines));
    }
    problems
}

async fn run_named(name: &str) {
    run_many(&[name]).await;
}

async fn run_many(names: &[&str]) {
    let mut problems = Vec::new();
    for name in names {
        let c = CSP_TABLE.iter().find(|c| c.name == *name).unwrap_or_else(|| panic!("no case {name}"));
        problems.extend(run_case(c).await);
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[tokio::test]
async fn csp_table_matches_js() {
    let mut problems = Vec::new();
    for c in CSP_TABLE.iter().filter(|c| !SEPARATE.contains(&c.name)) {
        problems.extend(run_case(c).await);
    }
    assert!(problems.is_empty(), "{} mismatches:\n{}", problems.len(), problems.join("\n"));
}

/// Cases whose divergence is reported by a test of their own (see below).
const SEPARATE: &[&str] = &[
    "json_bom", "invalid_utf8", "directive_float", "directive_float_raw", "directive_exp", "directive_exp_small",
    "directive_big_int", "encoding_unknown", "charset_latin1", "directive_exp_mid",
];

#[tokio::test]
async fn csp_utf8_bom_before_json_is_accepted() {
    run_named("json_bom").await;
}

#[tokio::test]
async fn csp_invalid_utf8_in_body_is_replaced_not_rejected() {
    run_named("invalid_utf8").await;
}

#[tokio::test]
async fn csp_numbers_are_formatted_like_js_string() {
    run_many(&["directive_float", "directive_float_raw", "directive_exp", "directive_exp_small", "directive_exp_mid", "directive_big_int"]).await;
}

#[tokio::test]
async fn csp_unsupported_charset_is_415() {
    run_named("charset_latin1").await;
}

#[tokio::test]
async fn csp_bodies_that_no_browser_sends_are_rejected_without_logging() {
    // Node accepts these (lone surrogate escapes, 1e400 = Infinity, 200 levels of nesting);
    // the port answers 400 (PORTING.md, known differences).
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    for (body, expected) in [
        (br#"{"csp-report":{"violated-directive":"a\ud800b"}}"#.to_vec(), 400),
        (br#"{"csp-report":{"violated-directive":"a\udc00b"}}"#.to_vec(), 400),
        (br#"{"csp-report":{"violated-directive":1e400}}"#.to_vec(), 400),
        (deep.into_bytes(), 400),
    ] {
        assert_eq!(post_csp(&app, Some(CSP), &body).await.as_u16(), expected);
    }
    // body-parser decodes utf-16 and inflates gzip: UTF-8 bytes read as UTF-16, or a body that
    // is not gzip data, do not parse (400 in Node too)
    assert_eq!(post_csp(&app, Some("application/csp-report; charset=utf-16"), &one_report("d")).await.as_u16(), 400);
    let gzip = request_with(&app, &[(header::CONTENT_TYPE, CSP), (header::CONTENT_ENCODING, "gzip")], one_report("d")).await;
    assert_error_page(&gzip, StatusCode::BAD_REQUEST, "Bad Request");
    assert!(capture.lines().is_empty(), "{:?}", capture.lines());
}

#[tokio::test]
async fn csp_utf16_and_gzip_reports_are_decoded_like_body_parser() {
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    let utf16: Vec<u8> = String::from_utf8(one_report("u16")).unwrap().encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(post_csp(&app, Some("application/csp-report; charset=utf-16le"), &utf16).await.as_u16(), 204);
    // zlib.gzipSync(JSON.stringify({ "csp-report": { "violated-directive": "gz" } }))
    let gzip: Vec<u8> = vec![
        31, 139, 8, 0, 0, 0, 0, 0, 0, 19, 171, 86, 74, 46, 46, 208, 45, 74, 45, 200, 47, 42, 81, 178, 170, 86, 42, 203, 204, 207, 73, 44, 73,
        77, 209, 77, 201, 44, 74, 77, 46, 201, 44, 75, 85, 178, 82, 74, 175, 82, 170, 173, 5, 0, 77, 140, 18, 151, 42, 0, 0, 0,
    ];
    let inflated = request_with(&app, &[(header::CONTENT_TYPE, CSP), (header::CONTENT_ENCODING, "gzip")], gzip).await;
    assert_eq!(inflated.0, StatusCode::NO_CONTENT);
    let lines = capture.lines();
    assert!(lines.iter().any(|l| l.contains("CSP report: u16 ")), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("CSP report: gz ")), "{lines:?}");
}

async fn request_with(app: &Router, headers: &[(header::HeaderName, &str)], body: Vec<u8>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut b = Request::builder().method("POST").uri(CSP_PATH);
    for (name, value) in headers {
        b = b.header(name, *value);
    }
    let res = app.clone().oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    (status, headers, res.into_body().collect().await.unwrap().to_bytes().to_vec())
}

#[tokio::test]
async fn csp_unknown_content_encoding_is_415() {
    run_named("encoding_unknown").await;
}

#[test]
fn csp_table_has_every_separate_case() {
    for name in SEPARATE {
        assert!(CSP_TABLE.iter().any(|c| c.name == *name), "{name}");
    }
    assert!(CSP_TABLE.len() > 100);
}

// --- status codes, headers and bodies of the error responses ---

fn assert_error_page(res: &(StatusCode, HeaderMap, Vec<u8>), status: StatusCode, message: &str) {
    assert_eq!(res.0, status);
    assert_eq!(res.1.get(header::CONTENT_TYPE).unwrap(), "text/html; charset=utf-8");
    assert_eq!(res.1.get(header::CONTENT_SECURITY_POLICY).unwrap(), "default-src 'none'");
    assert_eq!(res.1.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
    let html = String::from_utf8(res.2.clone()).unwrap();
    assert_eq!(html, format!("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>{message}</pre>\n</body>\n</html>\n"));
    assert_eq!(res.1.get(header::CONTENT_LENGTH).map(|v| v.to_str().unwrap().parse::<usize>().unwrap()), Some(html.len()));
}

#[tokio::test]
async fn csp_204_has_no_body_and_no_content_type() {
    let t = test_state();
    let (status, headers, body) = request(&csp_app(&t), "POST", CSP_PATH, Some(CSP), one_report("img-src")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    assert!(headers.get(header::CONTENT_TYPE).is_none());
}

#[tokio::test]
async fn csp_error_pages_for_400_and_413() {
    let t = test_state();
    let app = csp_app(&t);
    let bad = request(&app, "POST", CSP_PATH, Some(CSP), b"{bad".to_vec()).await;
    assert_error_page(&bad, StatusCode::BAD_REQUEST, "Bad Request");
    let big = request(&app, "POST", CSP_PATH, Some(CSP), vec![b'x'; 20_000]).await;
    assert_error_page(&big, StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large");
    let big_json = request(&app, "POST", CSP_PATH, Some("application/json"), padded(51201)).await;
    assert_error_page(&big_json, StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large");
    let bad_json = request(&app, "POST", CSP_PATH, Some("application/json"), b"{bad".to_vec()).await;
    assert_error_page(&bad_json, StatusCode::BAD_REQUEST, "Bad Request");
}

#[tokio::test]
async fn csp_body_size_boundaries_per_content_type() {
    let t = test_state();
    let app = csp_app(&t);
    for (ct, n, expected) in [
        (CSP, 10240, 204),
        (CSP, 10241, 413),
        ("application/reports+json", 10240, 204),
        ("application/reports+json", 10241, 413),
        ("application/json", 10241, 204),
        ("application/json", 51200, 204),
        ("application/json", 51201, 413),
        ("application/json; charset=utf-8", 51201, 413),
        ("text/plain", 100_000, 204),
        ("application/x-www-form-urlencoded", 100_000, 204),
    ] {
        assert_eq!(post_csp(&app, Some(ct), &padded(n)).await.as_u16(), expected, "{ct} {n}");
    }
    assert_eq!(post_csp(&app, None, &padded(100_000)).await.as_u16(), 204, "no content type");
}

#[tokio::test]
async fn csp_content_type_is_case_insensitive_and_ignores_parameters() {
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    for ct in ["Application/CSP-Report", "application/csp-report; charset=utf-8", "APPLICATION/JSON", "application/reports+json;x=y", " application/json "] {
        assert_eq!(post_csp(&app, Some(ct), &one_report("d")).await, StatusCode::NO_CONTENT, "{ct}");
    }
    assert_eq!(capture.lines().len(), 5);
}

#[tokio::test]
async fn csp_other_content_types_are_not_parsed() {
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    for ct in ["text/plain", "application/xml", "application/csp-report+json", "application/vnd.api+json", "multipart/form-data", "text/json"] {
        assert_eq!(post_csp(&app, Some(ct), b"{not json").await, StatusCode::NO_CONTENT, "{ct}");
        assert_eq!(post_csp(&app, Some(ct), &one_report("d")).await, StatusCode::NO_CONTENT, "{ct}");
    }
    assert!(capture.lines().is_empty(), "{:?}", capture.lines());
}

#[tokio::test]
async fn csp_route_methods_and_paths() {
    let t = test_state();
    let app = csp_app(&t);
    for method in ["GET", "PUT", "DELETE", "PATCH"] {
        let res = request(&app, method, CSP_PATH, None, vec![]).await;
        assert_error_page_cannot(&res, method, CSP_PATH);
    }
    let head = request(&app, "HEAD", CSP_PATH, None, vec![]).await;
    assert_eq!(head.0, StatusCode::NOT_FOUND);
    assert!(head.2.is_empty());
    for path in ["/api/csp-reports", "/csp-report", "/api/csp-report//", "/api/csp-report/x", "/api"] {
        let res = request(&app, "POST", path, Some(CSP), one_report("d")).await;
        assert_eq!(res.0, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn csp_route_accepts_trailing_slash_like_express() {
    let t = test_state();
    let res = request(&csp_app(&t), "POST", "/api/csp-report/", Some(CSP), one_report("d")).await;
    assert_eq!(res.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn csp_route_ignores_query_string() {
    let t = test_state();
    let res = request(&csp_app(&t), "POST", "/api/csp-report?x=1&token=abc", Some(CSP), one_report("d")).await;
    assert_eq!(res.0, StatusCode::NO_CONTENT);
}

fn assert_error_page_cannot(res: &(StatusCode, HeaderMap, Vec<u8>), method: &str, path: &str) {
    assert_error_page(res, StatusCode::NOT_FOUND, &format!("Cannot {method} {path}"));
}

// --- rate limit ---

async fn burst(app: &Router, n: usize, ct: Option<&str>, body: &[u8]) {
    for _ in 0..n {
        assert_eq!(post_csp(app, ct, body).await, StatusCode::NO_CONTENT);
    }
}

#[tokio::test]
async fn csp_61st_report_in_a_minute_is_not_logged_but_answered() {
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    burst(&app, 60, Some(CSP), &one_report("d")).await;
    assert_eq!(capture.lines().len(), 60);
    assert_eq!(post_csp(&app, Some(CSP), &one_report("61st")).await, StatusCode::NO_CONTENT);
    assert_eq!(capture.lines().len(), 60);
    assert!(capture.lines().iter().all(|l| !l.contains("61st")));
    assert_eq!(csp_report::MAX_REPORTS_PER_MINUTE, 60);
}

#[tokio::test]
async fn csp_window_resets_only_after_more_than_60_seconds() {
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    burst(&app, 61, Some(CSP), &one_report("d")).await;
    assert_eq!(capture.lines().len(), 60);
    t.clock.set(t0() + Duration::milliseconds(60_000));
    burst(&app, 1, Some(CSP), &one_report("edge")).await;
    assert_eq!(capture.lines().len(), 60, "exactly 60 s later the window is still the same");
    t.clock.set(t0() + Duration::milliseconds(60_001));
    burst(&app, 1, Some(CSP), &one_report("next")).await;
    assert_eq!(capture.lines().len(), 61, "a new window starts after more than 60 s");
    burst(&app, 59, Some(CSP), &one_report("next")).await;
    assert_eq!(capture.lines().len(), 120);
    burst(&app, 1, Some(CSP), &one_report("over")).await;
    assert_eq!(capture.lines().len(), 120);
    // the new window started at +60_001 ms, so +120_001 ms is still inside it
    t.clock.set(t0() + Duration::milliseconds(120_001));
    burst(&app, 1, Some(CSP), &one_report("still")).await;
    assert_eq!(capture.lines().len(), 120);
    t.clock.set(t0() + Duration::milliseconds(120_002));
    burst(&app, 1, Some(CSP), &one_report("reset")).await;
    assert_eq!(capture.lines().len(), 121);
}

#[tokio::test]
async fn csp_cap_counts_requests_not_reports() {
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    let five = serde_json::to_vec(&Value::Array((0..5).map(|i| json!({"body": {"violated-directive": format!("d{i}")}})).collect::<Vec<_>>())).unwrap();
    burst(&app, 60, Some("application/reports+json"), &five).await;
    assert_eq!(capture.lines().len(), 300);
    burst(&app, 1, Some("application/reports+json"), &five).await;
    assert_eq!(capture.lines().len(), 300);
}

#[tokio::test]
async fn csp_cap_counts_requests_that_log_nothing() {
    // In JS the counter is incremented for every request that reaches the handler,
    // also for other content types, empty bodies and empty reports.
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    burst(&app, 20, Some("text/plain"), b"hello").await;
    burst(&app, 20, None, b"").await;
    burst(&app, 20, Some(CSP), b"[]").await;
    burst(&app, 1, Some(CSP), &one_report("hidden")).await;
    assert!(capture.lines().is_empty(), "{:?}", capture.lines());
}

#[tokio::test]
async fn csp_rejected_bodies_do_not_count_against_the_cap() {
    // body-parser answers 400/413 before the handler runs, so nothing is counted
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    for _ in 0..100 {
        assert_eq!(post_csp(&app, Some(CSP), b"{bad").await, StatusCode::BAD_REQUEST);
    }
    for _ in 0..5 {
        assert_eq!(post_csp(&app, Some(CSP), &vec![b'x'; 20_000]).await, StatusCode::PAYLOAD_TOO_LARGE);
    }
    burst(&app, 1, Some(CSP), &one_report("counted")).await;
    assert_eq!(capture.lines().len(), 1);
}

#[tokio::test]
async fn csp_each_router_has_its_own_counter() {
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    burst(&csp_app(&t), 70, Some(CSP), &one_report("a")).await;
    assert_eq!(capture.lines().len(), 60);
    burst(&csp_app(&t), 3, Some(CSP), &one_report("b")).await;
    assert_eq!(capture.lines().len(), 63);
}

#[tokio::test]
async fn csp_log_lines_are_warnings() {
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    burst(&csp_app(&t), 1, Some(CSP), &one_report("img-src")).await;
    let events = capture.0.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, tracing::Level::WARN);
    assert_eq!(events[0].1, "\u{1f6e1}\u{fe0f}  CSP report: img-src blocked= page=");
}

#[tokio::test]
async fn csp_node_test_scenario() {
    // port of test/security-headers.test.js: '/api/csp-report: 204, one line without query, cap per minute'
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    let report = json!({ "csp-report": { "document-uri": "https://spsd-rozvrhy.vercel.app/?type=Teacher&id=UXYZ", "violated-directive": "script-src-elem", "blocked-uri": "https://evil.example/x.js?token=1" } });
    let send = |body: Value, ct: &'static str| {
        let app = app.clone();
        async move { post_csp(&app, Some(ct), body.to_string().as_bytes()).await }
    };
    assert_eq!(send(report.clone(), CSP).await, StatusCode::NO_CONTENT);
    let lines = capture.lines();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0], "\u{1f6e1}\u{fe0f}  CSP report: script-src-elem blocked=https://evil.example/x.js page=https://spsd-rozvrhy.vercel.app/");
    let reporting = json!([{ "type": "csp-violation", "body": { "effectiveDirective": "connect-src", "blockedURL": "https://x.example/a", "documentURL": "https://spsd-rozvrhy.vercel.app/" } }]);
    assert_eq!(send(reporting, "application/reports+json").await, StatusCode::NO_CONTENT);
    assert!(capture.lines()[1].contains("connect-src blocked=https://x.example/a"));
    for _ in 0..csp_report::MAX_REPORTS_PER_MINUTE + 5 {
        send(report.clone(), CSP).await;
    }
    assert_eq!(capture.lines().len(), csp_report::MAX_REPORTS_PER_MINUTE, "capped");
    t.clock.set(t0() + Duration::milliseconds(61_000));
    send(report.clone(), CSP).await;
    assert_eq!(capture.lines().len(), csp_report::MAX_REPORTS_PER_MINUTE + 1, "next minute logs again");
    assert_eq!(send(Value::String("x".repeat(20000)), CSP).await, StatusCode::PAYLOAD_TOO_LARGE);
}

// --- report_lines directly ---

#[test]
fn report_lines_max_five_per_request_and_skips_falsy_before_counting() {
    let body = json!([null, {"body": null}, {"body": 0}, {"body": ""}, {"body": {"violated-directive": "a"}}, {"body": {"violated-directive": "b"}},
        {"body": {"violated-directive": "c"}}, {"body": {"violated-directive": "d"}}, {"body": {"violated-directive": "e"}}, {"body": {"violated-directive": "f"}}]);
    let lines = csp_report::report_lines(&body);
    assert_eq!(lines.len(), 5);
    assert!(lines[4].contains("CSP report: e "));
    assert!(csp_report::report_lines(&json!([])).is_empty());
    assert!(csp_report::report_lines(&json!({})).is_empty());
    assert!(csp_report::report_lines(&json!({"csp-report": null})).is_empty());
    assert_eq!(csp_report::report_lines(&json!({"csp-report": {}})), vec!["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page=".to_string()]);
}

#[test]
fn report_lines_truncate_in_utf16_units() {
    let d = |n: usize| json!({"csp-report": {"violated-directive": "x".repeat(n)}});
    assert!(csp_report::report_lines(&d(60))[0].contains(&format!("report: {} blocked", "x".repeat(60))));
    assert!(csp_report::report_lines(&d(61))[0].contains(&format!("report: {} blocked", "x".repeat(60))));
    // 60 UTF-16 units = 30 emoji; one unit more cuts a surrogate pair in half (U+FFFD when logged)
    let cut = json!({"csp-report": {"violated-directive": format!("a{}", "😀".repeat(30))}});
    assert!(csp_report::report_lines(&cut)[0].contains(&format!("report: a{}\u{fffd} blocked", "😀".repeat(29))));
    let blocked = json!({"csp-report": {"blocked-uri": "y".repeat(101)}});
    assert!(csp_report::report_lines(&blocked)[0].contains(&format!("blocked={} page=", "y".repeat(100))));
}

/// A log line must stay one line of printable text, otherwise a report can forge entries.
fn has_raw_control(line: &str) -> Option<char> {
    line.chars().find(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

#[test]
fn report_lines_cannot_forge_log_lines_through_plain_strings() {
    let fields = ["violated-directive", "effective-directive", "effectiveDirective", "blocked-uri", "blockedURL", "document-uri", "documentURL"];
    for field in fields {
        for payload in ["a\nFAKE LINE", "a\rFAKE", "a\r\nFAKE", "\u{1b}[2J", "\u{1b}]0;title\u{7}", "tab\there", "nul\u{0}x", "bell\u{7}", "del\u{7f}", "nel\u{85}x", "ls\u{2028}x", "ps\u{2029}x"] {
            let body = json!({"csp-report": { field: payload }});
            for line in csp_report::report_lines(&body) {
                assert!(has_raw_control(&line).is_none(), "{field}={payload:?} produced a line with a raw control character: {line:?}");
            }
        }
    }
}

#[test]
fn report_lines_cannot_forge_log_lines_through_reporting_api_items() {
    let body = json!([{"body": {"violated-directive": "x\nCSP report: forged blocked=evil page=", "blocked-uri": "y\r\u{1b}[31m", "document-uri": "z\n"}}]);
    let lines = csp_report::report_lines(&body);
    assert_eq!(lines.len(), 1);
    for line in lines {
        assert!(has_raw_control(&line).is_none(), "{line:?}");
    }
}

#[tokio::test]
async fn csp_logged_events_cannot_forge_log_lines() {
    let capture = LogCapture::default();
    let _g = capture.install();
    let t = test_state();
    let app = csp_app(&t);
    let body = json!({"csp-report": {
        "violated-directive": "script-src\n\u{1f6e1}\u{fe0f}  CSP report: forged blocked=evil page=\rx",
        "blocked-uri": "not a url\n\u{1b}[31mred",
        "document-uri": "also not a url\r\n"
    }});
    assert_eq!(post_csp(&app, Some(CSP), body.to_string().as_bytes()).await, StatusCode::NO_CONTENT);
    let events = capture.0.lock().unwrap().clone();
    assert_eq!(events.len(), 1, "exactly one event for one report");
    for (_, message) in events {
        assert!(has_raw_control(&message).is_none(), "{message:?}");
    }
}

#[test]
fn report_lines_url_values_have_no_query_or_credentials() {
    let r = |blocked: &str| csp_report::report_lines(&json!({"csp-report": {"blocked-uri": blocked}}))[0].clone();
    assert!(r("https://user:pw@example.com/a/b?c=d#frag").ends_with("blocked=https://example.com/a/b page="));
    assert!(r("https://example.com").ends_with("blocked=https://example.com/ page="));
    assert!(r("https://example.com:443/x").ends_with("blocked=https://example.com/x page="));
    assert!(r("wss://h.example:8443/sock?t=1").ends_with("blocked=wss://h.example:8443/sock page="));
    assert!(r("http://[::1]:3000/x").ends_with("blocked=http://[::1]:3000/x page="));
    assert!(r("/relative?secret=1").ends_with("blocked=/relative?secret=1 page="), "non-URLs are only cut, as in JS");
}

const CSP_TABLE: &[Case] = &[
    Case { name: "basic", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"document-uri\":\"https://spsd-rozvrhy.vercel.app/?type=Teacher&id=UXYZ\",\"violated-directive\":\"script-src-elem\",\"blocked-uri\":\"https://evil.example/x.js?token=1\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: script-src-elem blocked=https://evil.example/x.js page=https://spsd-rozvrhy.vercel.app/"] },
    Case { name: "reporting_api", ct: Some("application/reports+json"), enc: None, body: b"[{\"type\":\"csp-violation\",\"body\":{\"effectiveDirective\":\"connect-src\",\"blockedURL\":\"https://x.example/a?q=1#h\",\"documentURL\":\"https://spsd-rozvrhy.vercel.app/\"}}]", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: connect-src blocked=https://x.example/a page=https://spsd-rozvrhy.vercel.app/"] },
    Case { name: "json_ct", ct: Some("application/json"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"img-src\",\"blocked-uri\":\"data\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: img-src blocked=data page="] },
    Case { name: "json_ct_charset", ct: Some("application/json; charset=utf-8"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"img-src\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: img-src blocked= page="] },
    Case { name: "upper_ct", ct: Some("Application/CSP-Report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"img-src\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: img-src blocked= page="] },
    Case { name: "plain_ct", ct: Some("text/plain"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"img-src\"}}", status: 204, lines: &[] },
    Case { name: "no_ct", ct: None, enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"img-src\"}}", status: 204, lines: &[] },
    Case { name: "form_ct", ct: Some("application/x-www-form-urlencoded"), enc: None, body: b"a=1", status: 204, lines: &[] },
    Case { name: "effective_fallback", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"effective-directive\":\"font-src\",\"blocked-uri\":\"inline\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: font-src blocked=inline page="] },
    Case { name: "both_directives", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"a\",\"effective-directive\":\"b\",\"effectiveDirective\":\"c\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a blocked= page="] },
    Case { name: "directive_empty_first", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"\",\"effective-directive\":\"b\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: b blocked= page="] },
    Case { name: "directive_camel_only", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"effectiveDirective\":\"c\",\"blockedURL\":\"https://h.example/p\",\"documentURL\":\"https://d.example/q?x\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: c blocked=https://h.example/p page=https://d.example/q"] },
    Case { name: "both_blocked", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"https://one.example/a\",\"blockedURL\":\"https://two.example/b\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://one.example/a page="] },
    Case { name: "empty_report", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "csp_report_null", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":null}", status: 204, lines: &[] },
    Case { name: "csp_report_false", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":false}", status: 204, lines: &[] },
    Case { name: "csp_report_zero", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":0}", status: 204, lines: &[] },
    Case { name: "csp_report_empty_string", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":\"\"}", status: 204, lines: &[] },
    Case { name: "csp_report_string", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":\"str\"}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "csp_report_number", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":5}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "csp_report_true", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":true}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "csp_report_array", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":[\"x\"]}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "csp_report_array_obj", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":[{\"violated-directive\":\"a\"}]}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "no_key", ct: Some("application/csp-report"), enc: None, body: b"{\"other\":1}", status: 204, lines: &[] },
    Case { name: "empty_object", ct: Some("application/csp-report"), enc: None, body: b"{}", status: 204, lines: &[] },
    Case { name: "empty_array", ct: Some("application/csp-report"), enc: None, body: b"[]", status: 204, lines: &[] },
    Case { name: "array_of_non_objects", ct: Some("application/csp-report"), enc: None, body: b"[null,1,\"x\",true,false,0,\"\",[],{\"body\":{\"violated-directive\":\"ok\"}}]", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: ok blocked= page="] },
    Case { name: "array_body_string", ct: Some("application/reports+json"), enc: None, body: b"[{\"body\":\"str\"}]", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "array_body_array", ct: Some("application/reports+json"), enc: None, body: b"[{\"body\":[\"a\"]}]", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "array_body_number", ct: Some("application/reports+json"), enc: None, body: b"[{\"body\":7}]", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "array_nested_array", ct: Some("application/csp-report"), enc: None, body: b"[[{\"body\":{\"violated-directive\":\"x\"}}]]", status: 204, lines: &[] },
    Case { name: "array_no_body", ct: Some("application/reports+json"), enc: None, body: b"[{\"type\":\"x\"},{\"csp-report\":{\"violated-directive\":\"nope\"}}]", status: 204, lines: &[] },
    Case { name: "array_object_report_in_array", ct: Some("application/csp-report"), enc: None, body: b"[{\"csp-report\":{\"violated-directive\":\"nope\"}}]", status: 204, lines: &[] },
    Case { name: "five_limit", ct: Some("application/reports+json"), enc: None, body: b"[{\"body\":{\"violated-directive\":\"d0\"}},{\"body\":{\"violated-directive\":\"d1\"}},{\"body\":{\"violated-directive\":\"d2\"}},{\"body\":{\"violated-directive\":\"d3\"}},{\"body\":{\"violated-directive\":\"d4\"}},{\"body\":{\"violated-directive\":\"d5\"}},{\"body\":{\"violated-directive\":\"d6\"}},{\"body\":{\"violated-directive\":\"d7\"}}]", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: d0 blocked= page=", "\u{1f6e1}\u{fe0f}  CSP report: d1 blocked= page=", "\u{1f6e1}\u{fe0f}  CSP report: d2 blocked= page=", "\u{1f6e1}\u{fe0f}  CSP report: d3 blocked= page=", "\u{1f6e1}\u{fe0f}  CSP report: d4 blocked= page="] },
    Case { name: "five_limit_with_falsy", ct: Some("application/reports+json"), enc: None, body: b"[null,{\"body\":null},{\"body\":{\"violated-directive\":\"a\"}},0,{\"body\":{\"violated-directive\":\"b\"}},{\"body\":{\"violated-directive\":\"c\"}},{\"body\":{\"violated-directive\":\"d\"}},{\"body\":{\"violated-directive\":\"e\"}},{\"body\":{\"violated-directive\":\"f\"}},{\"body\":{\"violated-directive\":\"g\"}}]", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a blocked= page=", "\u{1f6e1}\u{fe0f}  CSP report: b blocked= page=", "\u{1f6e1}\u{fe0f}  CSP report: c blocked= page=", "\u{1f6e1}\u{fe0f}  CSP report: d blocked= page=", "\u{1f6e1}\u{fe0f}  CSP report: e blocked= page="] },
    Case { name: "directive_60", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx blocked= page="] },
    Case { name: "directive_61", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx blocked= page="] },
    Case { name: "directive_emoji_cut", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: \u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600} blocked= page="] },
    Case { name: "directive_emoji_boundary", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"a\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{fffd} blocked= page="] },
    Case { name: "blocked_100", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy page="] },
    Case { name: "blocked_101", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy page="] },
    Case { name: "blocked_emoji_cut", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\xf0\x9f\x98\x80\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600} page="] },
    Case { name: "page_long", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"document-uri\":\"zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page=zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"] },
    Case { name: "blocked_inline", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"inline\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=inline page="] },
    Case { name: "blocked_eval", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"eval\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=eval page="] },
    Case { name: "blocked_data", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"data:text/html;base64,AAAA\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=nulltext/html;base64,AAAA page="] },
    Case { name: "blocked_about", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"about:blank\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=nullblank page="] },
    Case { name: "blocked_blob", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"blob:https://x.example/1234-5678?x=1\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://x.examplehttps://x.example/1234-5678 page="] },
    Case { name: "blocked_js", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"javascript:alert(1)\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=nullalert(1) page="] },
    Case { name: "blocked_file", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"file:///etc/passwd\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=null/etc/passwd page="] },
    Case { name: "blocked_wss", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"wss://h.example:8443/sock?t=1\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=wss://h.example:8443/sock page="] },
    Case { name: "blocked_default_port", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"http://EXAMPLE.com:80/A B/c?d#e\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=http://example.com/A%20B/c page="] },
    Case { name: "blocked_https_default_port", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"https://example.com:443\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://example.com/ page="] },
    Case { name: "blocked_creds", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"https://user:pw@example.com/a/b?c=d\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://example.com/a/b page="] },
    Case { name: "blocked_idn", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"https://h\xc3\xa1\xc4\x8dek.cz/\xc5\xbe?q=1\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://xn--hek-ela4t.cz/%C5%BE page="] },
    Case { name: "blocked_ipv6", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"http://[::1]:3000/x\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=http://[::1]:3000/x page="] },
    Case { name: "blocked_relative", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"/relative/path?x=1\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=/relative/path?x=1 page="] },
    Case { name: "blocked_protocol_relative", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"//x.example/a?b\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=//x.example/a?b page="] },
    Case { name: "blocked_dotdot", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"https://x.example/a/../b/./c\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://x.example/b/c page="] },
    Case { name: "blocked_spaces", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"  https://x.example/a?q  \"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://x.example/a page="] },
    Case { name: "blocked_tab_in_url", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"https://x.exa\\tmple/a\\nb\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://x.example/ab page="] },
    Case { name: "blocked_number", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":5}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=5 page="] },
    Case { name: "blocked_true", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":true}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=true page="] },
    Case { name: "blocked_false_fallback", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":false,\"blockedURL\":\"https://h.example/z\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://h.example/z page="] },
    Case { name: "blocked_array", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":[\"a\",\"b\"]}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=a,b page="] },
    Case { name: "blocked_array_url", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":[\"https://a.example/p?q\"]}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://a.example/p?q page="] },
    Case { name: "blocked_array_nested_null", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":[null,1,[2,3]]}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=,1,2,3 page="] },
    Case { name: "blocked_object", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":{\"a\":1}}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=[object Object] page="] },
    Case { name: "page_number", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"document-uri\":42}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "page_object", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"document-uri\":{}}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "directive_number", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":12}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: 12 blocked= page="] },
    Case { name: "directive_float", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":1}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: 1 blocked= page="] },
    Case { name: "directive_float_raw", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":1.0}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: 1 blocked= page="] },
    Case { name: "directive_float2", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":1.5}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: 1.5 blocked= page="] },
    Case { name: "directive_exp", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":1e21}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: 1e+21 blocked= page="] },
    Case { name: "directive_exp_small", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":1e-7}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: 1e-7 blocked= page="] },
    Case { name: "directive_exp_mid", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":1e5}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: 100000 blocked= page="] },
    Case { name: "directive_big_int", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":12345678901234567890}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: 12345678901234567000 blocked= page="] },
    Case { name: "directive_neg", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":-5}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: -5 blocked= page="] },
    Case { name: "directive_neg_zero", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":-0,\"effective-directive\":\"fallback\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: fallback blocked= page="] },
    Case { name: "directive_zero", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":0,\"effective-directive\":\"fallback\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: fallback blocked= page="] },
    Case { name: "directive_true", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":true}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: true blocked= page="] },
    Case { name: "directive_array", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":[\"a\",\"b\"]}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a,b blocked= page="] },
    Case { name: "directive_array_empty", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":[]}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page="] },
    Case { name: "directive_object", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":{\"x\":1}}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: [object Object] blocked= page="] },
    // Node logs these values raw; the port escapes them (one report = one log line).
    Case { name: "control_newline", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"a\\nFAKE LOG LINE\",\"blocked-uri\":\"x\\ry\",\"document-uri\":\"p\\u001b[31mq\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a\\nFAKE LOG LINE blocked=x\\ry page=p\\u001b[31mq"] },
    Case { name: "control_directive_esc", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"\\u001b[2J\\u0000\\u0007\x7f\xe2\x80\xa8\xc2\x85\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: \\u001b[2J\\u0000\\u0007\\u007f\\u2028\\u0085 blocked= page="] },
    Case { name: "control_blocked_plain", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"no url\\nline2\\r\\nline3\\u001b[0m\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=no url\\nline2\\r\\nline3\\u001b[0m page="] },
    Case { name: "control_page_plain", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"document-uri\":\"not a url\\nline2\\b\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked= page=not a url\\nline2\\u0008"] },
    Case { name: "control_url_encoded", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"blocked-uri\":\"https://x.example/a\\nb\\u001bc?q\\n\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report:  blocked=https://x.example/ab%1Bc page="] },
    Case { name: "invalid_json", ct: Some("application/csp-report"), enc: None, body: b"{not json", status: 400, lines: &[] },
    Case { name: "json_string", ct: Some("application/csp-report"), enc: None, body: b"\"text\"", status: 400, lines: &[] },
    Case { name: "json_number", ct: Some("application/csp-report"), enc: None, body: b"5", status: 400, lines: &[] },
    Case { name: "json_null", ct: Some("application/csp-report"), enc: None, body: b"null", status: 400, lines: &[] },
    Case { name: "json_true", ct: Some("application/csp-report"), enc: None, body: b"true", status: 400, lines: &[] },
    Case { name: "json_trailing", ct: Some("application/csp-report"), enc: None, body: b"{\"a\":1} x", status: 400, lines: &[] },
    Case { name: "json_ws_prefix", ct: Some("application/csp-report"), enc: None, body: b"  \x0a\x09\x0d{\"csp-report\":{\"violated-directive\":\"ws\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: ws blocked= page="] },
    Case { name: "json_ff_prefix", ct: Some("application/csp-report"), enc: None, body: b"\x0c{\"csp-report\":{\"violated-directive\":\"ff\"}}", status: 400, lines: &[] },
    Case { name: "json_bom", ct: Some("application/csp-report"), enc: None, body: b"\xef\xbb\xbf{\"csp-report\":{\"violated-directive\":\"bom\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: bom blocked= page="] },
    Case { name: "json_ws_only", ct: Some("application/csp-report"), enc: None, body: b"   \x0a", status: 400, lines: &[] },
    Case { name: "empty_body", ct: Some("application/csp-report"), enc: None, body: b"", status: 204, lines: &[] },
    Case { name: "empty_body_json", ct: Some("application/json"), enc: None, body: b"", status: 204, lines: &[] },
    Case { name: "invalid_json_in_json_ct", ct: Some("application/json"), enc: None, body: b"{bad", status: 400, lines: &[] },
    Case { name: "invalid_json_in_plain", ct: Some("text/plain"), enc: None, body: b"{bad", status: 204, lines: &[] },
    Case { name: "dup_keys", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"first\",\"violated-directive\":\"second\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: second blocked= page="] },
    Case { name: "escaped_unicode", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"\\u0073cript-src \\ud83d\\ude00\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: script-src \u{1f600} blocked= page="] },
    Case { name: "invalid_utf8", ct: Some("application/csp-report"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"a\xffb\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a\u{fffd}b blocked= page="] },
    Case { name: "deep_nesting_ok", ct: Some("application/csp-report"), enc: None, body: b"", status: 204, lines: &[] },
    Case { name: "charset_utf8_upper", ct: Some("application/csp-report; charset=UTF-8"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"x\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: x blocked= page="] },
    Case { name: "charset_latin1", ct: Some("application/csp-report; charset=iso-8859-1"), enc: None, body: b"{\"csp-report\":{\"violated-directive\":\"x\"}}", status: 415, lines: &[] },
    Case { name: "encoding_unknown", ct: Some("application/csp-report"), enc: Some("foo"), body: b"{\"csp-report\":{\"violated-directive\":\"x\"}}", status: 415, lines: &[] },
    Case { name: "encoding_identity", ct: Some("application/csp-report"), enc: Some("identity"), body: b"{\"csp-report\":{\"violated-directive\":\"x\"}}", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: x blocked= page="] },
    Case { name: "plain_ct_not_read_even_invalid", ct: Some("text/plain"), enc: None, body: b"\x00\x01", status: 204, lines: &[] },
    Case { name: "size_csp_10240", ct: Some("application/csp-report"), enc: None, body: b"", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a blocked= page="] },
    Case { name: "size_csp_10241", ct: Some("application/csp-report"), enc: None, body: b"", status: 413, lines: &[] },
    Case { name: "size_reports_10240", ct: Some("application/reports+json"), enc: None, body: b"", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a blocked= page="] },
    Case { name: "size_reports_10241", ct: Some("application/reports+json"), enc: None, body: b"", status: 413, lines: &[] },
    Case { name: "size_json_10241", ct: Some("application/json"), enc: None, body: b"", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a blocked= page="] },
    Case { name: "size_json_51200", ct: Some("application/json"), enc: None, body: b"", status: 204, lines: &["\u{1f6e1}\u{fe0f}  CSP report: a blocked= page="] },
    Case { name: "size_json_51201", ct: Some("application/json"), enc: None, body: b"", status: 413, lines: &[] },
    Case { name: "size_text_huge", ct: Some("text/plain"), enc: None, body: b"", status: 204, lines: &[] },
    Case { name: "size_csp_huge_invalid", ct: Some("application/csp-report"), enc: None, body: b"", status: 413, lines: &[] },
];

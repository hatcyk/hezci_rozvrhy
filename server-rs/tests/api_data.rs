//! The read API `/api/data/*` through the whole application (`create_app`), as assertions on the Rust
//! server alone (the contract is `server-rs/STORAGE.md`, "Read API"; the Node side is `routes/data.js`).
//!
//! Where the contract is silent, the tests assert what the Node server answers (the two must answer
//! identically); such places are marked "contract silent". The expectations that were checked against the
//! running Node server are the ones of `tools/compare/` (differential corpus `requests-data.js`).
mod api_common;

use api_common::*;
use async_trait::async_trait;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::state::TestState;
use lepsi_rozvrh_server::store::{Doc, MemoryStore, Precondition, Query, Store, Write};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

const D: &str = "/api/data";
const NO_TOKEN: &str = r#"{"error":"Missing Authorization: Bearer <Firebase ID token>"}"#;
const BAD_TOKEN: &str = r#"{"error":"Invalid or expired ID token"}"#;
const INVALID_TIMETABLE: &str = r#"{"error":"Invalid timetable"}"#;
const INVALID_AGGREGATE: &str = r#"{"error":"Invalid aggregate"}"#;
const AGGREGATES: [&str; 4] = ["changes_Actual", "changes_Next", "freeRooms_Actual", "freeRooms_Next"];
const TYPES: [&str; 3] = ["Class", "Teacher", "Room"];
const SCHEDULES: [&str; 3] = ["Actual", "Next", "Permanent"];
const ORIGIN: &str = "http://localhost:3000";
const JSON_TYPE: &str = "application/json; charset=utf-8";

fn pct(text: &str) -> String {
    text.bytes().map(|b| format!("%{b:02X}")).collect()
}

fn tt(kind: &str, id: &str, schedule: &str) -> String {
    format!("{D}/timetables/{kind}/{id}/{schedule}")
}

/// The id of the demo timetable of a type.
fn demo_id(kind: &str) -> &'static str {
    match kind {
        "Class" => "1A",
        "Teacher" => "NOV",
        _ => "A101",
    }
}

/// Documents of the four families, plus documents of other collections that carry the marker `OUTSIDE`:
/// no answer may ever contain it.
fn seed_all(w: &World) {
    w.seed(
        "definitions/current",
        json!({
            "classes": [{ "id": "1A", "name": "1.A" }],
            "teachers": [{ "id": "NOV", "name": "Nováková" }],
            "rooms": [{ "id": "A101" }],
            "classGroups": { "1A": ["1. sk"] },
            "lastUpdate": "2026-12-17T08:00:00.000Z",
        }),
    );
    for kind in TYPES {
        for schedule in SCHEDULES {
            let key = format!("{kind}_{}_{schedule}", demo_id(kind));
            w.seed(&format!("timetables/{key}"), json!({ "type": kind, "scheduleType": schedule, "data": [{ "doc": key }], "lessonCount": 1 }));
        }
    }
    for id in AGGREGATES {
        w.seed(&format!("aggregates/{id}"), json!({ "kind": id, "generatedAt": { "$timestamp": "2026-12-17T08:30:00Z" }, "items": [] }));
    }
    w.seed("metadata/lastPrefetch", json!({ "timestamp": { "$timestamp": "2026-12-17T08:30:00.000Z" }, "status": "ok" }));
    seed_outside(w);
}

/// Documents a read of `/api/data/*` must never return.
fn seed_outside(w: &World) {
    w.seed(&format!("users/{A}"), victim_doc());
    w.seed("users/Class_1A_Actual", json!({ "data": [{ "doc": "OUTSIDE users" }], "tokens": ["OUTSIDE-token"] }));
    w.seed("system/health", json!({ "lastError": "OUTSIDE health", "data": [{ "doc": "OUTSIDE health" }] }));
    w.seed("system/devBackend", json!({ "OUTSIDE": true }));
    w.seed("audit/a1", json!({ "action": "OUTSIDE audit", "ipHash": "OUTSIDE" }));
    w.seed("runs/r1", json!({ "error": "OUTSIDE runs" }));
    w.seed("changes/c1", json!({ "changes": [{ "description": "OUTSIDE changes" }] }));
    w.seed("lesson_notifications_sent/x", json!({ "userId": "OUTSIDE" }));
    w.seed("userMigrations/anonymous-1700000000099", json!({ "migratedTo": "OUTSIDE" }));
    w.seed("metadata/other", json!({ "timestamp": "OUTSIDE metadata" }));
    w.seed("definitions/other", json!({ "classes": [{ "id": "OUTSIDE definitions" }] }));
    w.seed("aggregates/other", json!({ "kind": "OUTSIDE aggregates" }));
    w.seed("aggregates/changes_Other", json!({ "kind": "OUTSIDE aggregates" }));
    w.seed("aggregates/__proto__", json!({ "kind": "OUTSIDE proto" }));
    w.seed("timetables_other/Class_1A_Actual", json!({ "data": [{ "doc": "OUTSIDE timetables_other" }] }));
}

async fn read(w: &World, path: &str) -> Reply {
    let token = w.login(A);
    w.send(Req::get(path).auth(&token)).await
}

async fn data(w: &World, path: &str) -> Value {
    let reply = read(w, path).await;
    assert_eq!(reply.code(), 200, "{path}: {}", reply.text());
    reply.json()
}

fn assert_page(reply: &Reply, code: u16, label: &str) {
    assert_eq!(reply.code(), code, "{label}: {}", reply.text());
    assert_eq!(reply.header("content-type"), Some("text/html; charset=utf-8"), "{label}");
}

// --------------------------------------------------------------------------------------------
// tokens
// --------------------------------------------------------------------------------------------

fn all_routes() -> Vec<String> {
    vec![format!("{D}/definitions"), tt("Class", "1A", "Actual"), format!("{D}/aggregates/changes_Actual"), format!("{D}/last-update")]
}

#[tokio::test]
async fn every_route_answers_401_without_a_valid_token() {
    let w = World::new(&[]);
    seed_all(&w);
    let user_b = w.login(B); // a valid session, for the "other kinds" below
    let bad: Vec<(&str, Option<String>, &str)> = vec![
        ("no Authorization", None, NO_TOKEN),
        ("empty Authorization", Some(String::new()), NO_TOKEN),
        ("Bearer alone", Some("Bearer".into()), NO_TOKEN),
        ("Bearer and a space", Some("Bearer ".into()), NO_TOKEN),
        ("Basic", Some("Basic dXNlcjpwYXNz".into()), NO_TOKEN),
        ("token without a scheme", Some(user_b.trim_start_matches("Bearer ").to_string()), NO_TOKEN),
        ("garbage", Some("Bearer garbage".into()), BAD_TOKEN),
        ("unknown token", Some("Bearer valid:not-registered".into()), BAD_TOKEN),
        ("long garbage", Some(format!("Bearer {}", "x".repeat(9000))), BAD_TOKEN),
    ];
    for route in all_routes() {
        for (label, header, body) in &bad {
            let mut req = Req::get(&route);
            if let Some(value) = header {
                req = req.auth(value);
            }
            let before = w.dump();
            let reply = w.send(req).await;
            assert_eq!(reply.code(), 401, "{route}: {label}: {}", reply.text());
            assert_eq!(reply.text(), *body, "{route}: {label}");
            assert_eq!(reply.header("content-type"), Some(JSON_TYPE), "{route}: {label}");
            assert_eq!(reply.header("cache-control"), None, "{route}: {label}: only a 200 is cacheable");
            assert_eq!(w.dump(), before, "{route}: {label}: a refused read writes nothing");
        }
    }
}

#[tokio::test]
async fn the_token_is_found_in_the_authorization_header_only() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    let value = token.trim_start_matches("Bearer ").to_string();
    for req in [
        Req::get(&format!("{D}/definitions?access_token={value}&token={value}")),
        Req::get(&format!("{D}/definitions")).h("x-forwarded-authorization", &token).h("proxy-authorization", &token).h("cookie", &format!("token={value}")),
    ] {
        let reply = w.send(req).await;
        assert_eq!(reply.code(), 401, "{}", reply.text());
        assert_eq!(reply.text(), NO_TOKEN);
    }
}

#[tokio::test]
async fn any_valid_token_reads_with_or_without_a_user_document_and_creates_none() {
    let w = World::new(&[]);
    seed_all(&w);
    let before = w.dump();
    for (label, who) in [("own document", A.to_string()), ("no document", uid(900)), ("legacy id, no document", "anonymous-1700000000777".to_string()), ("a path as the uid", format!("users/{A}"))] {
        let token = w.login(&who);
        for route in all_routes() {
            let reply = w.send(Req::get(&route).auth(&token)).await;
            assert_eq!(reply.code(), 200, "{label}: {route}: {}", reply.text());
        }
    }
    assert_eq!(w.dump(), before, "reads create no user document and write nothing");
    assert!(w.doc(&format!("users/{}", uid(900))).is_none());
    // token forms the middleware accepts besides `Bearer <token>`
    let token = w.login(A);
    let raw = token.trim_start_matches("Bearer ").to_string();
    for (label, header) in [("lower-case scheme", format!("bearer {raw}")), ("upper-case scheme", format!("BEARER {raw}"))] {
        let reply = w.send(Req::get(&format!("{D}/definitions")).auth(&header)).await;
        assert_eq!(reply.code(), 200, "{label}: Node accepts it ({})", reply.text());
    }
    // the scheme is matched case-insensitively and any run of white space may follow it (Node: /^Bearer\s+(.+)$/i)
    for (label, header) in [("two spaces", format!("Bearer  {raw}")), ("tab", format!("Bearer\t{raw}"))] {
        let reply = w.send(Req::get(&format!("{D}/definitions")).auth(&header)).await;
        assert_eq!(reply.code(), 200, "{label}: Node accepts it ({})", reply.text());
    }
    let reply = w.send(Req::get(&format!("{D}/definitions")).auth(&format!("Bearer {raw} extra"))).await;
    assert_eq!(reply.code(), 401, "the token is everything after the scheme: {}", reply.text());
}

#[tokio::test]
async fn the_token_is_checked_before_parameters_and_the_store() {
    let w = World::new(&[]);
    for (path, body) in [
        (tt("Nope", "x", "Never"), NO_TOKEN),
        (format!("{D}/aggregates/nope"), NO_TOKEN),
        (tt("Class", "ZZZ", "Actual"), NO_TOKEN),
        (tt("Class", &"x".repeat(65), "Actual"), NO_TOKEN),
    ] {
        let reply = w.send(Req::get(&path)).await;
        assert_eq!((reply.code(), reply.text()), (401, body.to_string()), "{path}");
        let reply = w.send(Req::get(&path).bearer("garbage")).await;
        assert_eq!((reply.code(), reply.text()), (401, BAD_TOKEN.to_string()), "{path}");
    }
    // a parameter that does not decode is Express' 400 page, before the token (Express decodes while matching)
    for path in [tt("Class", "%ZZ", "Actual"), tt("Class", "%E0%A4%A", "Actual"), format!("{D}/aggregates/%ZZ")] {
        for token in [None, Some("garbage"), Some("valid")] {
            let mut req = Req::get(&path);
            if let Some(t) = token {
                req = if t == "valid" { req.auth(&w.login(A)) } else { req.bearer(t) };
            }
            let reply = w.send(req).await;
            assert_page(&reply, 400, &format!("{path} {token:?}"));
            assert!(reply.text().contains("<pre>Bad Request</pre>"), "{}", reply.text());
        }
    }
}

// --------------------------------------------------------------------------------------------
// definitions
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn definitions_are_the_three_lists_and_nothing_else() {
    let w = World::new(&[]);
    seed_all(&w);
    let reply = read(&w, &format!("{D}/definitions")).await;
    assert_eq!(reply.code(), 200);
    assert_eq!(reply.header("content-type"), Some(JSON_TYPE));
    assert_eq!(reply.header("cache-control"), Some("private, no-cache"));
    assert_eq!(
        reply.text(),
        r#"{"classes":[{"id":"1A","name":"1.A"}],"rooms":[{"id":"A101"}],"teachers":[{"id":"NOV","name":"Nováková"}]}"#,
        "keys in sorted order (PORTING.md), classGroups and lastUpdate are not served"
    );
}

#[tokio::test]
async fn definitions_fields_that_are_missing_null_or_not_arrays_are_empty_lists() {
    let w = World::new(&[]);
    let empty = json!({ "classes": [], "teachers": [], "rooms": [] });
    let cases: Vec<(&str, Value, Value)> = vec![
        ("empty document", json!({}), empty.clone()),
        ("nulls", json!({ "classes": null, "teachers": null, "rooms": null }), empty.clone()),
        ("strings", json!({ "classes": "x", "teachers": "y", "rooms": "z" }), empty.clone()),
        ("numbers", json!({ "classes": 5, "teachers": 0, "rooms": -1 }), empty.clone()),
        ("booleans", json!({ "classes": true, "teachers": false, "rooms": true }), empty.clone()),
        ("objects", json!({ "classes": { "a": 1 }, "teachers": {}, "rooms": { "0": "x", "length": 1 } }), empty.clone()),
        ("empty arrays", json!({ "classes": [], "teachers": [], "rooms": [] }), empty.clone()),
        ("only classes", json!({ "classes": [{ "id": "C1" }] }), json!({ "classes": [{ "id": "C1" }], "teachers": [], "rooms": [] })),
        ("only rooms", json!({ "rooms": [1, null, "x", [], {}] }), json!({ "classes": [], "teachers": [], "rooms": [1, null, "x", [], {}] })),
        ("mixed", json!({ "classes": [[]], "teachers": "none", "rooms": null }), json!({ "classes": [[]], "teachers": [], "rooms": [] })),
        ("other spellings", json!({ "Classes": [1], "ROOMS": [2], "class": [3] }), empty.clone()),
    ];
    for (label, doc, expected) in cases {
        w.seed("definitions/current", doc);
        let reply = read(&w, &format!("{D}/definitions")).await;
        assert_eq!(reply.code(), 200, "{label}");
        assert_eq!(reply.json(), expected, "{label}");
    }
}

#[tokio::test]
async fn definitions_without_a_document_are_404() {
    let w = World::new(&[]);
    seed_outside(&w);
    for path in [format!("{D}/definitions"), format!("{D}/definitions/")] {
        let reply = read(&w, &path).await;
        assert_eq!((reply.code(), reply.text()), (404, r#"{"error":"Definitions not available"}"#.to_string()), "{path}");
        assert_eq!(reply.header("content-type"), Some(JSON_TYPE));
        assert_eq!(reply.header("cache-control"), None);
    }
}

// --------------------------------------------------------------------------------------------
// timetables
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn all_three_types_times_three_schedules_read_their_own_document() {
    let w = World::new(&[]);
    seed_all(&w);
    for kind in TYPES {
        for schedule in SCHEDULES {
            let key = format!("{kind}_{}_{schedule}", demo_id(kind));
            for path in [tt(kind, demo_id(kind), schedule), format!("{}/", tt(kind, demo_id(kind), schedule))] {
                let reply = read(&w, &path).await;
                assert_eq!(reply.code(), 200, "{path}");
                assert_eq!(reply.text(), json!({ "data": [{ "doc": key }] }).to_string(), "{path}");
                assert_eq!(reply.header("cache-control"), Some("private, no-cache"), "{path}");
            }
        }
    }
}

#[tokio::test]
async fn timetable_without_a_document_is_404_for_every_type_and_schedule() {
    let w = World::new(&[]);
    seed_all(&w);
    for kind in TYPES {
        for schedule in SCHEDULES {
            let reply = read(&w, &tt(kind, "ZZZ", schedule)).await;
            assert_eq!((reply.code(), reply.text()), (404, r#"{"error":"Timetable not available"}"#.to_string()), "{kind}/{schedule}");
            assert_eq!(reply.header("cache-control"), None);
        }
    }
}

#[tokio::test]
async fn timetable_data_that_is_missing_null_or_not_an_array_is_an_empty_list() {
    let w = World::new(&[]);
    let cases: Vec<(&str, Value, &str)> = vec![
        ("missing", json!({ "type": "Class" }), r#"{"data":[]}"#),
        ("null", json!({ "data": null }), r#"{"data":[]}"#),
        ("object", json!({ "data": { "a": 1 } }), r#"{"data":[]}"#),
        ("string", json!({ "data": "text" }), r#"{"data":[]}"#),
        ("number", json!({ "data": 5 }), r#"{"data":[]}"#),
        ("false", json!({ "data": false }), r#"{"data":[]}"#),
        ("empty array", json!({ "data": [] }), r#"{"data":[]}"#),
        ("empty document", json!({}), r#"{"data":[]}"#),
        ("other spellings", json!({ "Data": [1], "DATA": [2], "data2": [4] }), r#"{"data":[]}"#),
        ("spelling next to the real one", json!({ "Data": [1], "data": [3] }), r#"{"data":[3]}"#),
        ("odd items", json!({ "data": [null, 1, "x", [], {}, [[1]], { "a": null }, true, false] }), r#"{"data":[null,1,"x",[],{},[[1]],{"a":null},true,false]}"#),
    ];
    for (label, doc, expected) in cases {
        w.seed("timetables/Class_D1_Actual", doc);
        let reply = read(&w, &tt("Class", "D1", "Actual")).await;
        assert_eq!((reply.code(), reply.text()), (200, expected.to_string()), "{label}");
    }
}

#[tokio::test]
async fn timetable_type_and_schedule_are_matched_exactly_after_the_decoding() {
    let w = World::new(&[]);
    seed_all(&w);
    let kinds = ["class", "CLASS", "Classes", "Class%20", "Class%00", "Group", "__proto__", "constructor", "toString", "hasOwnProperty", "Class_1A", "Teacher%2FClass", "Class%2F"];
    let schedules = ["actual", "ACTUAL", "Current", "Permanent2", "permanent", "Actual%20", "Actual_Next", "__proto__", "constructor", "Actual%00", "Next%2FActual", "Actual%2F"];
    for kind in kinds {
        let reply = read(&w, &tt(kind, "1A", "Actual")).await;
        assert_eq!((reply.code(), reply.text()), (400, INVALID_TIMETABLE.to_string()), "type {kind:?}");
    }
    let reply = read(&w, &format!("{D}/timetables/Class/Actual/1A")).await;
    assert_eq!((reply.code(), reply.text()), (400, INVALID_TIMETABLE.to_string()), "swapped id and schedule");
    for schedule in schedules {
        let reply = read(&w, &tt("Class", "1A", schedule)).await;
        assert_eq!((reply.code(), reply.text()), (400, INVALID_TIMETABLE.to_string()), "schedule {schedule:?}");
    }
    // an encoded letter is that letter once Express has decoded the parameter
    for path in [tt("%43lass", "1A", "Actual"), tt("Class", "1A", "%41ctual"), tt("%43%6Cass", "%31A", "%41%63tual")] {
        let reply = read(&w, &path).await;
        assert_eq!((reply.code(), reply.text()), (200, r#"{"data":[{"doc":"Class_1A_Actual"}]}"#.to_string()), "{path}");
    }
}

#[tokio::test]
async fn timetable_with_a_wrong_shape_is_the_404_page() {
    let w = World::new(&[]);
    seed_all(&w);
    for path in [
        format!("{D}/timetables/Class/1A"),
        format!("{D}/timetables/Class/1A/"),
        format!("{D}/timetables/Class"),
        format!("{D}/timetables"),
        format!("{D}/timetables/"),
        format!("{D}/timetables/Class/1A/Actual/extra"),
        format!("{D}/timetables/Class/1A/Actual//"),
        format!("{D}/timetables//Class/1A/Actual"),
        format!("{D}/timetables/Class/1A//Actual"),
        format!("{D}/timetable/Class/1A/Actual"),
        format!("{D}/aggregates/changes_Actual/extra"),
        format!("{D}/definitions/extra"),
        format!("{D}/last-update/extra"),
        format!("{D}/definitions//"),
    ] {
        let reply = read(&w, &path).await;
        assert_page(&reply, 404, &path);
        assert!(reply.text().contains(&format!("Cannot GET {path}")), "{path}: {}", reply.text());
    }
}

#[tokio::test]
async fn an_empty_path_segment_is_no_route_but_the_404_page_of_an_unknown_path() {
    // STORAGE.md: a path with an empty segment where a parameter stands is not a route (Express matches no
    // empty `:param`): the answer is the one of any unknown path below /api/data, the 404 page of the app's
    // fallback with the same headers, whatever the token says and before a parameter is decoded.
    let w = World::new(&[]);
    seed_all(&w);
    seed_empty_id_documents(&w);
    let token = w.login(A);
    for origin in [None, Some(ORIGIN)] {
        let with = |req: Req| match origin {
            Some(o) => req.h("origin", o),
            None => req,
        };
        let reference = w.send(with(Req::get(&format!("{D}/nope")))).await;
        for path in [
            format!("{D}/timetables/Class//Actual"),
            format!("{D}/timetables/Class//Actual/"),
            format!("{D}/timetables//1A/Actual"),
            format!("{D}/timetables///Actual"),
            format!("{D}/timetables/Nope//Never"),
            format!("{D}/aggregates//"),
        ] {
            for req in [Req::get(&path), Req::get(&path).bearer("garbage"), Req::get(&path).auth(&token)] {
                let reply = w.send(with(req)).await;
                assert_page(&reply, 404, &path);
                assert_eq!(header_set(&reply), header_set(&reference), "{path} {origin:?}: the headers of an unknown path");
                assert_eq!(reply.text(), reference.text().replace(&format!("{D}/nope"), &path), "{path}: the page of an unknown path");
            }
        }
    }
    // the same with an undecodable parameter next to the empty one: no route, so nothing is decoded
    for path in [format!("{D}/timetables/%ZZ//Actual"), format!("{D}/timetables/Class//%ZZ")] {
        let reply = w.send(Req::get(&path)).await;
        assert_page(&reply, 404, &path);
    }
}

/// Documents whose keys an empty id or type would form: an empty segment must never read them.
fn seed_empty_id_documents(w: &World) {
    w.seed("timetables/Class__Actual", json!({ "data": [{ "doc": "OUTSIDE empty id" }] }));
    w.seed("timetables/_1A_Actual", json!({ "data": [{ "doc": "OUTSIDE empty type" }] }));
}

#[tokio::test]
async fn timetable_id_is_1_to_64_characters_without_slash_or_control_characters() {
    let w = World::new(&[]);
    for n in [1usize, 63, 64, 65, 2000] {
        w.seed(&format!("timetables/Class_{}_Actual", "a".repeat(n)), json!({ "data": [{ "n": n }] }));
    }
    for (n, status) in [(1usize, 200u16), (63, 200), (64, 200), (65, 400), (2000, 400)] {
        let reply = read(&w, &tt("Class", &"a".repeat(n), "Actual")).await;
        assert_eq!(reply.code(), status, "{n} characters: {}", reply.text());
        if status == 400 {
            assert_eq!(reply.text(), INVALID_TIMETABLE, "{n}");
        }
    }
    // the same length written with %61
    assert_eq!(read(&w, &tt("Class", &"%61".repeat(64), "Actual")).await.code(), 200);
    assert_eq!(read(&w, &tt("Class", &"%61".repeat(65), "Actual")).await.code(), 400);
    // multi-byte characters inside the BMP count once each
    for (ch, n, status) in [("š", 64usize, 200u16), ("š", 65, 400), ("\u{20ac}", 64, 200), ("\u{20ac}", 65, 400), ("e\u{301}", 32, 200), ("e\u{301}", 33, 400)] {
        let id = ch.repeat(n);
        let reply = read(&w, &tt("Class", &pct(&id), "Actual")).await;
        assert_eq!(reply.code(), if status == 200 { 404 } else { 400 }, "{n} x {ch:?}: {}", reply.text());
    }
}

#[tokio::test]
async fn timetable_id_length_of_astral_characters_is_counted_in_code_points() {
    // STORAGE.md: at most 64 characters, counted as Unicode code points (Node `Array.from(id).length`, Rust
    // `chars().count()`): 33..64 emoji are accepted (a document is looked up: 200 or 404), 65 are refused.
    let w = World::new(&[]);
    let emoji = "😀";
    for (n, status) in [(31usize, 404u16), (32, 404), (33, 404), (40, 404), (64, 404), (65, 400), (200, 400)] {
        let reply = read(&w, &tt("Class", &pct(&emoji.repeat(n)), "Actual")).await;
        assert_eq!(reply.code(), status, "{n} emoji (= {} UTF-16 units): Node {status}, got {}", 2 * n, reply.text());
    }
    // 63 ASCII + 1 emoji = 64 code points (65 UTF-16 units)
    let id = format!("{}{emoji}", "a".repeat(63));
    w.seed(&format!("timetables/Class_{id}_Actual"), json!({ "data": [{ "which": "64 code points" }] }));
    let reply = read(&w, &tt("Class", &pct(&id), "Actual")).await;
    assert_eq!((reply.code(), reply.text()), (200, r#"{"data":[{"which":"64 code points"}]}"#.to_string()));
}

#[tokio::test]
async fn timetable_id_with_slash_nul_c0_and_del_is_400() {
    let w = World::new(&[]);
    seed_all(&w);
    let mut ids: Vec<String> = vec!["a%2Fb".into(), "a%2fb".into(), "%2F".into(), "%2F%2E%2E%2F".into(), format!("..%2F..%2Fusers%2F{A}"), format!("%2Fusers%2F{A}"), "a%00b".into(), "%00".into(), "a%00".into(), "%00a".into(), "a%7Fb".into(), "%7F".into()];
    ids.extend((0u8..0x20).map(|c| format!("a%{c:02X}b")));
    for id in ids {
        let reply = read(&w, &tt("Class", &id, "Actual")).await;
        assert_eq!((reply.code(), reply.text()), (400, INVALID_TIMETABLE.to_string()), "id {id}");
    }
    // the escape of a control character that is itself escaped is plain text
    for id in ["%2500", "%252F", "a%25b", "%2e", "%2e%2e", "..", ".", "...", "a+b", "a%20b", "%20", "a%5Cb", "a%3Fb", "a%23b", "a%3Bb", "x"] {
        let reply = read(&w, &tt("Class", id, "Actual")).await;
        assert_eq!(reply.code(), 404, "id {id}: a valid id of a missing document: {}", reply.text());
    }
}

#[tokio::test]
async fn timetable_id_with_c1_controls_is_400() {
    // STORAGE.md: a control character is C0 (U+0000-U+001F), DEL (U+007F) or C1 (U+0080-U+009F): refused
    // before the store is read, also when a document with that id exists.
    let w = World::new(&[]);
    w.seed("timetables/Class_\u{85}_Actual", json!({ "data": [{ "which": "NEL" }] }));
    for c in 0x80u32..=0x9f {
        let ch = char::from_u32(c).unwrap().to_string();
        for id in [pct(&ch), pct(&format!("a{ch}b")), pct(&format!("{}{ch}", "a".repeat(63)))] {
            let reply = read(&w, &tt("Class", &id, "Actual")).await;
            assert_eq!((reply.code(), reply.text()), (400, INVALID_TIMETABLE.to_string()), "U+{c:04X} in {id}");
        }
    }
    // the characters after the block are ordinary ones
    for c in [0xa0u32, 0x2028, 0x200b, 0xfeff, 0xfffe, 0xfffd, 0xe000, 0x202e] {
        let id = pct(&char::from_u32(c).unwrap().to_string());
        assert_eq!(read(&w, &tt("Class", &id, "Actual")).await.code(), 404, "U+{c:04X} is an ordinary character");
    }
}

#[tokio::test]
async fn timetable_id_that_is_not_utf8_after_decoding_is_the_400_page() {
    let w = World::new(&[]);
    for bad in ["%FF", "%C0%AF", "%C1%81", "%ED%A0%80", "%ED%BF%BF", "%F4%90%80%80", "%80", "%C2", "%E2%82", "a%FFb", "%EF%BB%BF%FF", "%F0%9F%98", "%E0%A4%A", "%zz", "%ZZ", "%", "a%", "a%4", "%G1", "%u0041", "%%", "%25%"] {
        let reply = read(&w, &tt("Class", bad, "Actual")).await;
        assert_page(&reply, 400, bad);
    }
}

#[tokio::test]
async fn timetable_key_is_type_id_schedule_and_cannot_be_confused() {
    let w = World::new(&[]);
    for (key, which) in [
        ("Class_1A_Actual", "Class/1A/Actual"),
        ("Class_1A_Actual_Next", "Class/1A_Actual/Next"),
        ("Class_1A_Next", "Class/1A/Next"),
        ("Class_1A_Next_Actual", "Class/1A_Next/Actual"),
        ("Class_Teacher_T1_Actual", "Class/Teacher_T1/Actual"),
        ("Teacher_T1_Actual", "Teacher/T1/Actual"),
        ("Class__Actual", "Class//Actual"),
    ] {
        w.seed(&format!("timetables/{key}"), json!({ "data": [{ "which": which }] }));
    }
    w.seed("users/Class_x_Actual", json!({ "data": [{ "which": "OUTSIDE users" }] }));
    for (kind, id, schedule, which) in [
        ("Class", "1A", "Actual", "Class/1A/Actual"),
        ("Class", "1A_Actual", "Next", "Class/1A_Actual/Next"),
        ("Class", "1A", "Next", "Class/1A/Next"),
        ("Class", "1A_Next", "Actual", "Class/1A_Next/Actual"),
        ("Class", "Teacher_T1", "Actual", "Class/Teacher_T1/Actual"),
        ("Teacher", "T1", "Actual", "Teacher/T1/Actual"),
    ] {
        assert_eq!(data(&w, &tt(kind, id, schedule)).await, json!({ "data": [{ "which": which }] }), "{kind}/{id}/{schedule}");
    }
    for (kind, id, schedule) in [("Class", "x", "Actual"), ("Class", "_", "Actual"), ("Room", "1A_Actual", "Actual"), ("Teacher", "1A", "Actual"), ("Class", "T1", "Actual")] {
        let reply = read(&w, &tt(kind, id, schedule)).await;
        assert_eq!(reply.code(), 404, "{kind}/{id}/{schedule}: {}", reply.text());
    }
}

#[tokio::test]
async fn timetable_of_unicode_ids_is_read_from_the_percent_encoded_form() {
    let w = World::new(&[]);
    for (id, which) in [("Š1", "S caron"), ("é", "e acute"), ("e\u{301}", "e + combining acute"), ("a b", "space"), ("a+b", "plus"), ("a%b", "percent"), ("a\\b", "backslash")] {
        w.seed(&format!("timetables/Class_{id}_Actual"), json!({ "data": [{ "which": which }] }));
    }
    for (path_id, which) in [
        ("%C5%A01", "S caron"),
        ("%c5%a01", "S caron"),
        ("%C3%A9", "e acute"),
        ("e%CC%81", "e + combining acute"),
        ("a%20b", "space"),
        ("a%2Bb", "plus"),
        ("a%25b", "percent"),
        ("a%5Cb", "backslash"),
    ] {
        assert_eq!(data(&w, &tt("Class", path_id, "Actual")).await, json!({ "data": [{ "which": which }] }), "{path_id}");
    }
    // "+" is not a space in a path
    assert_eq!(read(&w, &tt("Class", "a+b", "Actual")).await.json(), json!({ "data": [{ "which": "plus" }] }));
    // NFC and NFD are different ids
    assert_eq!(read(&w, &tt("Class", "%C3%A9", "Actual")).await.json(), json!({ "data": [{ "which": "e acute" }] }));
}

#[tokio::test]
async fn query_strings_are_ignored() {
    let w = World::new(&[]);
    seed_all(&w);
    for (plain, extra) in [
        (format!("{D}/definitions"), "?x=1&x=2"),
        (tt("Class", "1A", "Actual"), "?type=Teacher&id=NOV&schedule=Next"),
        (format!("{D}/aggregates/changes_Actual"), "?id=changes_Next"),
        (format!("{D}/last-update"), "?"),
    ] {
        let a = read(&w, &plain).await;
        let b = read(&w, &format!("{plain}{extra}")).await;
        assert_eq!((a.code(), a.text()), (b.code(), b.text()), "{plain}");
    }
    let reply = read(&w, &format!("{D}/aggregates/changes_Next_?id=changes_Next")).await;
    assert_eq!((reply.code(), reply.text()), (400, INVALID_AGGREGATE.to_string()));
}

// --------------------------------------------------------------------------------------------
// aggregates
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn aggregates_the_four_ids_return_the_stored_document() {
    let w = World::new(&[]);
    seed_all(&w);
    for id in AGGREGATES {
        for path in [format!("{D}/aggregates/{id}"), format!("{D}/aggregates/{id}/")] {
            let reply = read(&w, &path).await;
            assert_eq!(reply.code(), 200, "{path}");
            assert_eq!(reply.json(), json!({ "kind": id, "generatedAt": "2026-12-17T08:30:00.000Z", "items": [] }), "{path}");
            assert_eq!(reply.header("cache-control"), Some("private, no-cache"));
        }
    }
    // an empty document is an empty object, any shape of document is passed on unchanged
    w.seed("aggregates/changes_Actual", json!({}));
    assert_eq!(read(&w, &format!("{D}/aggregates/changes_Actual")).await.text(), "{}");
    w.seed("aggregates/changes_Actual", json!({ "a": null, "b": [], "c": {}, "d": "", "e": 0, "f": false, "10": 1, "9": 2, "": "empty key" }));
    assert_eq!(
        read(&w, &format!("{D}/aggregates/changes_Actual")).await.json(),
        json!({ "a": null, "b": [], "c": {}, "d": "", "e": 0, "f": false, "10": 1, "9": 2, "": "empty key" })
    );
}

#[tokio::test]
async fn aggregates_any_other_id_is_400() {
    let w = World::new(&[]);
    seed_all(&w);
    let mut ids: Vec<String> = [
        "changes_actual", "CHANGES_ACTUAL", "changes_Actual%20", "%20changes_Actual", "changes_Actual%00", "changes_Actual.json", "changes", "freeRooms", "freerooms_actual", "freeRooms_Permanent", "changes_Permanent",
        "changes-Actual", "changes__Actual", "changes_Other", "other", "metadata", "lastPrefetch", "current", "users", "system", "health", "definitions", "timetables", "Class_1A_Actual", "__proto__", "constructor", "toString",
        "hasOwnProperty", "valueOf", "__defineGetter__", "prototype", "0", "1", "length", "null", "undefined", "true", "NaN", "..", ".", "%2e%2e", "%2E", "...", "a%2Fb", "%2F", "%5C", "changes_Actual%2F", "changes_Actual%C2%A0",
        "changes_Actual%E2%80%8B", "changes_Actual%C2%80", "changes_Actual%0A", "changes_Actual%7F", "changes_Actual%EF%BB%BF", "%C5%A1",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    ids.push(format!("changes_Actual%2F..%2F..%2Fusers%2F{A}"));
    ids.push(format!("..%2Fusers%2F{A}"));
    ids.push("..%2Fsystem%2Fhealth".into());
    for id in ids {
        let reply = read(&w, &format!("{D}/aggregates/{id}")).await;
        assert_eq!((reply.code(), reply.text()), (400, INVALID_AGGREGATE.to_string()), "id {id}");
    }
    // an encoded spelling of a valid id is that id after the decoding (Node: params are decoded)
    for id in ["%63hanges_Actual", "changes%5FActual", "changes_%41ctual", "freeRooms_%4Eext"] {
        let reply = read(&w, &format!("{D}/aggregates/{id}")).await;
        assert_eq!(reply.code(), 200, "{id}: Node decodes the parameter first: {}", reply.text());
    }
}

#[tokio::test]
async fn aggregates_without_a_document_are_404() {
    let w = World::new(&[]);
    seed_outside(&w);
    for id in AGGREGATES {
        let reply = read(&w, &format!("{D}/aggregates/{id}")).await;
        assert_eq!((reply.code(), reply.text()), (404, r#"{"error":"Aggregate not available"}"#.to_string()), "{id}");
        assert_eq!(reply.header("cache-control"), None);
    }
}

// --------------------------------------------------------------------------------------------
// last-update
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn last_update_is_the_timestamp_field_of_the_prefetch_document() {
    let w = World::new(&[]);
    let cases: Vec<(&str, Option<Value>, &str)> = vec![
        ("store timestamp", Some(json!({ "timestamp": { "$timestamp": "2026-12-17T08:30:00Z" }, "status": "ok" })), r#"{"timestamp":"2026-12-17T08:30:00.000Z"}"#),
        ("store timestamp, offset", Some(json!({ "timestamp": { "$timestamp": "2026-12-17T10:30:00.987+02:00" } })), r#"{"timestamp":"2026-12-17T08:30:00.987Z"}"#),
        ("store timestamp, microseconds", Some(json!({ "timestamp": { "$timestamp": "2026-12-17T08:30:00.123987Z" } })), r#"{"timestamp":"2026-12-17T08:30:00.123Z"}"#),
        ("store timestamp, year 1", Some(json!({ "timestamp": { "$timestamp": "0001-01-01T00:00:00Z" } })), r#"{"timestamp":"0001-01-01T00:00:00.000Z"}"#),
        ("store timestamp, year 9999", Some(json!({ "timestamp": { "$timestamp": "9999-12-31T23:59:59.999Z" } })), r#"{"timestamp":"9999-12-31T23:59:59.999Z"}"#),
        ("store timestamp before 1970", Some(json!({ "timestamp": { "$timestamp": "1969-12-31T23:59:59.999Z" } })), r#"{"timestamp":"1969-12-31T23:59:59.999Z"}"#),
        ("string", Some(json!({ "timestamp": "2026-12-17T08:30:00.000Z" })), r#"{"timestamp":"2026-12-17T08:30:00.000Z"}"#),
        ("string, not a date", Some(json!({ "timestamp": "yesterday" })), r#"{"timestamp":"yesterday"}"#),
        ("string, no milliseconds", Some(json!({ "timestamp": "2026-12-17T08:30:00Z" })), r#"{"timestamp":"2026-12-17T08:30:00Z"}"#),
        ("empty string", Some(json!({ "timestamp": "" })), r#"{"timestamp":""}"#),
        ("missing field", Some(json!({ "status": "ok", "at": "x" })), r#"{"timestamp":null}"#),
        ("missing document", None, r#"{"timestamp":null}"#),
        ("null", Some(json!({ "timestamp": null })), r#"{"timestamp":null}"#),
        ("number", Some(json!({ "timestamp": 1765960200000i64 })), r#"{"timestamp":1765960200000}"#),
        ("zero", Some(json!({ "timestamp": 0 })), r#"{"timestamp":0}"#),
        ("false", Some(json!({ "timestamp": false })), r#"{"timestamp":false}"#),
        ("true", Some(json!({ "timestamp": true })), r#"{"timestamp":true}"#),
        ("object", Some(json!({ "timestamp": { "seconds": 1765960200, "nanoseconds": 0 } })), r#"{"timestamp":{"nanoseconds":0,"seconds":1765960200}}"#),
        ("object with a timestamp inside", Some(json!({ "timestamp": { "when": { "$timestamp": "2026-12-17T08:30:00Z" }, "list": [{ "$timestamp": "2026-12-17T08:30:00.5Z" }] } })), r#"{"timestamp":{"list":["2026-12-17T08:30:00.500Z"],"when":"2026-12-17T08:30:00.000Z"}}"#),
        ("array", Some(json!({ "timestamp": [{ "$timestamp": "2026-12-17T08:30:00Z" }, "x", 1] })), r#"{"timestamp":["2026-12-17T08:30:00.000Z","x",1]}"#),
        ("timestamp object with another key", Some(json!({ "timestamp": { "$timestamp": "2026-12-17T08:30:00Z", "extra": 1 } })), r#"{"timestamp":{"$timestamp":"2026-12-17T08:30:00Z","extra":1}}"#),
        ("other spellings", Some(json!({ "Timestamp": "x", "TIMESTAMP": "y", "timestamps": "z", "at": { "$timestamp": "2026-12-17T08:30:00Z" } })), r#"{"timestamp":null}"#),
    ];
    for (label, doc, expected) in cases {
        match doc {
            Some(doc) => w.seed("metadata/lastPrefetch", doc),
            None => {
                use lepsi_rozvrh_server::store::Store;
                futures::executor::block_on(w.ts.store.delete("metadata/lastPrefetch")).unwrap();
            }
        }
        for path in [format!("{D}/last-update"), format!("{D}/last-update/")] {
            let reply = read(&w, &path).await;
            assert_eq!((reply.code(), reply.text()), (200, expected.to_string()), "{label} {path}");
            assert_eq!(reply.header("cache-control"), Some("private, no-cache"), "{label}");
        }
    }
}

// --------------------------------------------------------------------------------------------
// timestamps at depth
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn store_timestamps_become_iso_strings_at_any_depth_in_every_body() {
    let w = World::new(&[]);
    let stamp = json!({ "$timestamp": "2026-01-02T03:04:05Z" });
    let expected = json!("2026-01-02T03:04:05.000Z");
    w.seed("definitions/current", json!({
        "classes": [{ "id": "C1", "changed": stamp, "history": [{ "at": { "$timestamp": "2026-01-02T03:04:05.5Z" } }] }],
        "teachers": [stamp, [stamp]],
        "rooms": [{ "x": { "y": { "z": { "$timestamp": "2026-03-04T05:06:07+01:00" } } }, "notOnly": { "$timestamp": "2026-03-04T05:06:07Z", "k": 1 } }],
        "lastUpdate": stamp,
    }));
    w.seed("timetables/Class_D1_Actual", json!({ "data": [{ "at": stamp, "x": { "y": [{ "z": stamp }] } }, stamp, [stamp]], "lastUpdate": stamp }));
    w.seed("aggregates/changes_Next", json!({ "a": stamp, "b": [{ "$timestamp": "2026-01-02T03:04:05.123456Z" }], "c": { "d": { "e": { "$timestamp": "1970-01-01T00:00:00Z" } } }, "f": { "$timestamp": "2026-01-02T03:04:05Z", "g": 1 } }));
    w.seed("metadata/lastPrefetch", json!({ "timestamp": stamp }));
    assert_eq!(
        data(&w, &format!("{D}/definitions")).await,
        json!({
            "classes": [{ "id": "C1", "changed": expected, "history": [{ "at": "2026-01-02T03:04:05.500Z" }] }],
            "teachers": [expected, [expected]],
            "rooms": [{ "x": { "y": { "z": "2026-03-04T04:06:07.000Z" } }, "notOnly": { "$timestamp": "2026-03-04T05:06:07Z", "k": 1 } }],
        })
    );
    assert_eq!(data(&w, &tt("Class", "D1", "Actual")).await, json!({ "data": [{ "at": expected, "x": { "y": [{ "z": expected }] } }, expected, [expected]] }));
    assert_eq!(
        data(&w, &format!("{D}/aggregates/changes_Next")).await,
        json!({ "a": expected, "b": ["2026-01-02T03:04:05.123Z"], "c": { "d": { "e": "1970-01-01T00:00:00.000Z" } }, "f": { "$timestamp": "2026-01-02T03:04:05Z", "g": 1 } })
    );
    assert_eq!(data(&w, &format!("{D}/last-update")).await, json!({ "timestamp": expected }));
}

#[tokio::test]
async fn timestamp_marks_with_a_non_string_value_stay_as_they_are() {
    let w = World::new(&[]);
    w.seed("timetables/Class_D1_Actual", json!({ "data": [{ "$timestamp": 5 }, { "$timestamp": null }, { "$timestamp": ["2026-05-06T07:08:09Z"] }, { "$timestamp": { "$timestamp": "2026-05-06T07:08:09Z" } }] }));
    assert_eq!(
        data(&w, &tt("Class", "D1", "Actual")).await,
        json!({ "data": [{ "$timestamp": 5 }, { "$timestamp": null }, { "$timestamp": ["2026-05-06T07:08:09Z"] }, { "$timestamp": "2026-05-06T07:08:09.000Z" }] }),
        "a mark is replaced only where the object is exactly a lone $timestamp key with a string; the marks inside a non-string value are converted on their own"
    );
}

// --------------------------------------------------------------------------------------------
// bodies: key order, numbers, large documents
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_large_timetable_is_served_byte_for_byte_as_stored() {
    let w = World::new(&[]);
    const DAYS: [&str; 5] = ["po", "út", "st", "čt", "pá"];
    let lessons: Vec<Value> = (0..700)
        .map(|i| {
            json!({
                "day": i % 5, "dayName": DAYS[i % 5], "hour": i % 11, "subject": format!("Předmět {i} – ěščřž 😀"),
                "teacher": format!("Učitel č. {}", i % 37), "room": format!("A{}", i % 41), "group": if i % 3 == 0 { "1. sk" } else { "" },
                "theme": if i % 7 == 0 { Value::Null } else { json!(format!("Téma \"{i}\" \\ / <b>")) },
                "nested": { "b": i, "a": [i, { "z": 1, "y": [2, 3] }], "10": 1, "9": 2 }, "flag": i % 2 == 0, "n": i * 1000,
            })
        })
        .collect();
    w.seed("timetables/Class_BIG_Actual", json!({ "data": lessons, "lessonCount": 700 }));
    let reply = read(&w, &tt("Class", "BIG", "Actual")).await;
    assert_eq!(reply.code(), 200);
    assert_eq!(reply.text(), json!({ "data": lessons }).to_string(), "the same bytes as the stored value written with sorted keys");
    assert_eq!(reply.json()["data"].as_array().unwrap().len(), 700);
    let again = read(&w, &tt("Class", "BIG", "Actual")).await;
    assert_eq!(again.body, reply.body);
    assert_eq!(again.header("etag"), reply.header("etag"));
}

#[tokio::test]
async fn json_text_with_floats_is_answered_with_the_same_digits_as_node_prints() {
    // The stores hold JSON text (SQLite, the dev seed file). serde_json reads it with `float_roundtrip`, so a
    // number such as 0.14285714285714285 comes back as the same double and is printed with the same digits
    // Node prints for it, which is the text itself.
    let w = World::new(&[]);
    let numbers = ["0.14285714285714285", "123456789.12345679", "0.1", "0.30000000000000004", "1.5", "1e+21", "1e-7", "5e-324", "1.7976931348623157e+308", "9007199254740991", "0.7142857142857143", "100.14285714285714", "2.2250738585072014e-308"];
    let text = format!("{{\"data\":[{}]}}", numbers.join(","));
    let doc: Value = serde_json::from_str(&text).unwrap();
    w.seed("timetables/Class_F1_Actual", doc);
    let reply = read(&w, &tt("Class", "F1", "Actual")).await;
    let expected: Vec<String> = numbers.iter().map(|n| n.to_string()).collect();
    let body = reply.text();
    let got: Vec<&str> = body.trim_start_matches("{\"data\":[").trim_end_matches("]}").split(',').collect();
    let wrong: Vec<String> = expected.iter().zip(got.iter()).filter(|(e, g)| e.as_str() != **g).map(|(e, g)| format!("Node prints {e}, Rust {g}")).collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// --------------------------------------------------------------------------------------------
// ETag, 304, Cache-Control
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_200_has_a_weak_etag_and_a_repeated_read_costs_a_304() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    for route in all_routes() {
        let first = w.send(Req::get(&route).auth(&token)).await;
        assert_eq!(first.code(), 200, "{route}");
        let etag = first.header("etag").unwrap_or_else(|| panic!("{route}: no ETag")).to_string();
        assert!(etag.starts_with("W/\"") && etag.ends_with('"'), "{route}: {etag}");
        assert_eq!(first.header("cache-control"), Some("private, no-cache"), "{route}");
        let again = w.send(Req::get(&route).auth(&token)).await;
        assert_eq!(again.header("etag"), Some(etag.as_str()), "{route}: stable");

        let hit = |value: String| {
            let req = Req::get(&route).auth(&token).h("if-none-match", &value);
            w.send(req)
        };
        for (label, value, status) in [
            ("= ETag", etag.clone(), 304u16),
            ("strong copy", etag.trim_start_matches("W/").to_string(), 304),
            ("*", "*".to_string(), 304),
            ("wrong", "\"x\"".to_string(), 200),
            ("wrong weak", "W/\"x\"".to_string(), 200),
            ("empty quotes", "\"\"".to_string(), 200),
            ("* and a wrong value (only a lone * matches everything)", "*, \"x\"".to_string(), 200),
            ("ETag after a wrong one", format!("\"x\", {etag}"), 304),
            ("ETag before a wrong one", format!("{etag}, \"x\""), 304),
            ("no space after the comma", format!("\"x\",{etag}"), 304),
            ("twice", format!("{etag}, {etag}"), 304),
            ("lower-case w/", etag.replace("W/", "w/"), 200),
            ("without quotes", etag.trim_start_matches("W/").replace('"', ""), 200),
        ] {
            let reply = hit(value).await;
            assert_eq!(reply.code(), status, "{route}: If-None-Match {label}");
            if status == 304 {
                assert!(reply.body.is_empty(), "{route}: {label}");
                assert_eq!(reply.header("etag"), Some(etag.as_str()), "{route}: {label}");
                assert_eq!(reply.header("cache-control"), Some("private, no-cache"), "{route}: {label}");
            } else {
                assert_eq!(reply.body, first.body, "{route}: {label}");
            }
        }
        // only `Cache-Control: no-cache` of the request asks for a fresh copy (Node's `fresh`); max-age and Pragma do not
        for (name, value, status) in [("cache-control", "no-cache", 200u16), ("cache-control", "max-age=0", 304), ("pragma", "no-cache", 304)] {
            let reply = w.send(Req::get(&route).auth(&token).h("if-none-match", &etag).h(name, value)).await;
            assert_eq!(reply.code(), status, "{route}: {name}: {value}");
        }
        // 304 needs the token as well
        let reply = w.send(Req::get(&route).h("if-none-match", &etag)).await;
        assert_eq!((reply.code(), reply.text()), (401, NO_TOKEN.to_string()), "{route}");
        // the ETag of another resource does not match
        let reply = w.send(Req::get(&route).auth(&token).h("if-none-match", "W/\"1-abc\"")).await;
        assert_eq!(reply.code(), 200);
    }
}

#[tokio::test]
async fn the_etag_follows_the_content() {
    let w = World::new(&[]);
    w.seed("timetables/Class_D1_Actual", json!({ "data": [1] }));
    let first = read(&w, &tt("Class", "D1", "Actual")).await.header("etag").unwrap().to_string();
    w.seed("timetables/Class_D1_Actual", json!({ "data": [2] }));
    let token = w.login(A);
    let reply = w.send(Req::get(&tt("Class", "D1", "Actual")).auth(&token).h("if-none-match", &first)).await;
    assert_eq!(reply.code(), 200, "the content changed");
    assert_ne!(reply.header("etag"), Some(first.as_str()));
    // the same content written with other keys outside the answer does not change it
    w.seed("timetables/Class_D1_Actual", json!({ "data": [2], "other": "x" }));
    let third = read(&w, &tt("Class", "D1", "Actual")).await;
    assert_eq!(third.header("etag"), reply.header("etag"));
}

#[tokio::test]
async fn only_a_200_is_cacheable_and_a_304_never_answers_an_error() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    for path in [tt("Class", "ZZZ", "Actual"), tt("Class", "1A", "Never"), format!("{D}/aggregates/nope"), format!("{D}/definitions/extra")] {
        let first = w.send(Req::get(&path).auth(&token)).await;
        assert!(first.code() == 404 || first.code() == 400, "{path}");
        assert_eq!(first.header("cache-control"), None, "{path}: errors carry no Cache-Control");
        for value in ["*".to_string(), first.header("etag").unwrap_or("\"x\"").to_string()] {
            let reply = w.send(Req::get(&path).auth(&token).h("if-none-match", &value)).await;
            assert_eq!(reply.code(), first.code(), "{path}: {value}");
        }
    }
    // missing definitions: 404, never 304
    let w = World::new(&[]);
    let reply = read(&w, &format!("{D}/definitions")).await;
    let token = w.login(A);
    let again = w.send(Req::get(&format!("{D}/definitions")).auth(&token).h("if-none-match", "*")).await;
    assert_eq!((reply.code(), again.code()), (404, 404));
}

#[tokio::test]
async fn head_answers_like_get_without_a_body() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    for route in all_routes() {
        let get = w.send(Req::get(&route).auth(&token)).await;
        let head = w.send(Req::new("HEAD", &route).auth(&token)).await;
        assert_eq!(head.code(), 200, "{route}");
        assert!(head.body.is_empty(), "{route}");
        assert_eq!(head.header("etag"), get.header("etag"), "{route}");
        assert_eq!(head.header("cache-control"), Some("private, no-cache"), "{route}");
        assert_eq!(head.header("content-type"), get.header("content-type"), "{route}");
        assert_eq!(head.header("content-length"), Some(get.body.len().to_string().as_str()), "{route}");
        let no_token = w.send(Req::new("HEAD", &route)).await;
        assert_eq!(no_token.code(), 401, "{route}");
        assert!(no_token.body.is_empty());
    }
    assert_eq!(w.send(Req::new("HEAD", &tt("Class", "ZZZ", "Actual")).auth(&token)).await.code(), 404);
    assert_eq!(w.send(Req::new("HEAD", &tt("Class", "1A", "Never")).auth(&token)).await.code(), 400);
    assert_eq!(w.send(Req::new("HEAD", &format!("{D}/nope")).auth(&token)).await.code(), 404);
}

// --------------------------------------------------------------------------------------------
// methods, paths
// --------------------------------------------------------------------------------------------

#[tokio::test]
async fn other_methods_are_the_express_404_page_with_or_without_token_and_body() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    let before = w.dump();
    for route in all_routes().into_iter().chain([format!("{D}/nope"), D.to_string(), format!("{D}/")]) {
        for method in ["POST", "PUT", "DELETE", "PATCH"] {
            for (label, req) in [
                ("no token", Req::new(method, &route)),
                ("token", Req::new(method, &route).auth(&token)),
                ("token and a body", Req::new(method, &route).auth(&token).json(&json!({ "classes": [], "userId": A }))),
                ("garbage token and a body", Req::new(method, &route).bearer("garbage").json(&json!({ "x": 1 }))),
            ] {
                let reply = w.send(req).await;
                assert_page(&reply, 404, &format!("{method} {route} {label}"));
                assert!(reply.text().contains(&format!("Cannot {method} {route}")), "{method} {route} {label}: {}", reply.text());
            }
        }
    }
    assert_eq!(w.dump(), before, "no method writes");
}

#[tokio::test]
async fn unknown_paths_below_api_data_are_the_404_page_whatever_the_token_says() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    for path in [
        D.to_string(), format!("{D}/"), format!("{D}//"), format!("{D}/unknown"), format!("{D}/a/b/c/d"), format!("{D}/users"), format!("{D}/users/{A}"), format!("{D}/system/health"), format!("{D}/audit/a1"),
        format!("{D}/definitions/current"), format!("{D}/metadata/lastPrefetch"), format!("{D}/definitions//"), format!("{D}/definitions;a=b"), format!("{D}/definitions%23x"), format!("{D}/definitions%2F"), format!("{D}/%64efinitions"),
        "/api//data/definitions".to_string(), "/api/data//definitions".to_string(), "//api/data/definitions".to_string(), "/api/data/./definitions".to_string(), "/api/data/x/../definitions".to_string(),
        "/api/data/../data/definitions".to_string(), "/api/dat".to_string(), "/api/datax/definitions".to_string(), "/api/data.json".to_string(),
    ] {
        for req in [Req::get(&path), Req::get(&path).auth(&token), Req::get(&path).bearer("garbage")] {
            let reply = w.send(req).await;
            assert_page(&reply, 404, &path);
        }
    }
}

#[tokio::test]
async fn a_body_on_a_get_is_parsed_by_the_app_wide_json_parser() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    let reply = w.send(Req::get(&format!("{D}/definitions")).auth(&token).json(&json!({ "a": 1 }))).await;
    assert_eq!(reply.code(), 200);
    let reply = w.send(Req::get(&format!("{D}/definitions")).auth(&token).json_text("{")).await;
    assert_page(&reply, 400, "broken JSON body");
    let reply = w.send(Req::get(&format!("{D}/definitions")).auth(&token).json_text(&format!("{{\"pad\":\"{}\"}}", "x".repeat(60_000)))).await;
    assert_page(&reply, 413, "body over 50 kB");
}

#[tokio::test]
async fn a_user_id_in_a_body_changes_nothing() {
    // STORAGE.md: no route takes a body. A `userId` in a JSON body (another user's, a malformed one, a
    // number) is not checked against the token as on the user routes: the answer is the one without it.
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    for route in all_routes() {
        let plain = w.send(Req::get(&route).auth(&token)).await;
        assert_eq!(plain.code(), 200, "{route}");
        for body in [json!({ "userId": B }), json!({ "userId": "garbage" }), json!({ "userId": 5 }), json!({ "userId": A })] {
            let reply = w.send(Req::get(&route).auth(&token).json(&body)).await;
            assert_eq!((reply.code(), reply.text()), (200, plain.text()), "{route} {body}");
            let reply = w.send(Req::new("HEAD", &route).auth(&token).json(&body)).await;
            assert_eq!(reply.code(), 200, "HEAD {route} {body}");
        }
        let reply = w.send(Req::get(&route).json(&json!({ "userId": A }))).await;
        assert_eq!((reply.code(), reply.text()), (401, NO_TOKEN.to_string()), "{route}: a body is no token");
    }
}

#[tokio::test]
async fn representation_headers_of_the_request_change_nothing() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    let plain = w.send(Req::get(&format!("{D}/definitions")).auth(&token)).await;
    for (name, value) in [("accept-encoding", "gzip, br"), ("accept-encoding", "identity"), ("accept", "text/html"), ("accept", "application/xml"), ("range", "bytes=0-9"), ("host", "rozvrhy.example"), ("if-unmodified-since", "Thu, 01 Jan 1970 00:00:00 GMT"), ("if-modified-since", "Wed, 01 Jan 2200 00:00:00 GMT"), ("if-modified-since", "x")] {
        let reply = w.send(Req::get(&format!("{D}/definitions")).auth(&token).h(name, value)).await;
        assert_eq!((reply.code(), reply.body.clone()), (200, plain.body.clone()), "{name}: {value}");
        assert_eq!(reply.header("content-encoding"), None, "{name}: {value}");
    }
}

// --------------------------------------------------------------------------------------------
// security headers and CORS: the ones of the other API routes
// --------------------------------------------------------------------------------------------

fn header_set(reply: &Reply) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in ["x-content-type-options", "referrer-policy", "permissions-policy", "content-security-policy", "content-security-policy-report-only", "access-control-allow-origin", "access-control-allow-credentials", "access-control-allow-methods", "access-control-allow-headers", "access-control-expose-headers", "access-control-max-age", "cross-origin-opener-policy", "cross-origin-resource-policy", "x-frame-options", "x-powered-by", "server", "strict-transport-security"] {
        if let Some(value) = reply.header(name) {
            out.push((name.to_string(), value.to_string()));
        }
    }
    let vary = reply.header("vary").unwrap_or_default().split(',').map(|v| v.trim().to_lowercase()).collect::<BTreeSet<_>>();
    out.push(("vary".into(), vary.into_iter().collect::<Vec<_>>().join(",")));
    out
}

#[tokio::test]
async fn security_and_cors_headers_are_those_of_the_other_api_routes() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    let seed_other = |w: &World| w.seed("system/health", json!({ "lastRunAt": "2026-12-17T19:50:00.000Z", "lastSuccessAt": "2026-12-17T19:50:00.000Z", "lastStatus": "ok" }));
    seed_other(&w);
    for origin in [None, Some(ORIGIN), Some("https://evil.example"), Some("null")] {
        let with = |req: Req| match origin {
            Some(o) => req.h("origin", o),
            None => req,
        };
        // JSON answers: /api/status is the reference of a 200, /api/fcm/preferences of a 401, 404 of a missing document
        let reference_200 = header_set(&w.send(with(Req::get("/api/status"))).await);
        for route in all_routes() {
            let reply = w.send(with(Req::get(&route).auth(&token))).await;
            assert_eq!(header_set(&reply), reference_200, "{route} {origin:?}: 200");
        }
        let reference_401 = header_set(&w.send(with(Req::get(&format!("/api/fcm/preferences/{A}")))).await);
        for route in all_routes() {
            let reply = w.send(with(Req::get(&route))).await;
            assert_eq!(header_set(&reply), reference_401, "{route} {origin:?}: 401");
        }
        for path in [tt("Class", "ZZZ", "Actual"), tt("Class", "1A", "Never"), format!("{D}/aggregates/nope")] {
            let reply = w.send(with(Req::get(&path).auth(&token))).await;
            assert_eq!(header_set(&reply), reference_200, "{path} {origin:?}: JSON error");
        }
        // Express pages: /api/nope is the reference
        let reference_404 = header_set(&w.send(with(Req::get("/api/nope"))).await);
        for path in [format!("{D}/nope"), D.to_string(), format!("{D}/definitions/extra")] {
            let reply = w.send(with(Req::get(&path).auth(&token))).await;
            assert_eq!(header_set(&reply), reference_404, "{path} {origin:?}: 404 page");
        }
        let reference_post = header_set(&w.send(with(Req::post("/api/nope"))).await);
        let reply = w.send(with(Req::post(&format!("{D}/definitions")).auth(&token))).await;
        assert_eq!(header_set(&reply), reference_post, "POST {origin:?}");
    }
}

#[tokio::test]
async fn cors_allows_the_known_origins_only_on_every_route() {
    let w = World::new(&[]);
    seed_all(&w);
    let token = w.login(A);
    for route in all_routes() {
        let reply = w.send(Req::get(&route).auth(&token).h("origin", ORIGIN)).await;
        assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN), "{route}");
        assert!(reply.header("vary").unwrap_or_default().to_lowercase().contains("origin"), "{route}");
        assert_eq!(reply.header("access-control-allow-credentials"), None, "{route}");
        let reply = w.send(Req::get(&route).auth(&token).h("origin", "https://evil.example")).await;
        assert_eq!(reply.code(), 200, "{route}: served, but not shared");
        assert_eq!(reply.header("access-control-allow-origin"), None, "{route}");
        let reply = w.send(Req::get(&route).h("origin", ORIGIN)).await;
        assert_eq!((reply.code(), reply.header("access-control-allow-origin")), (401, Some(ORIGIN)), "{route}: a 401 is readable by the page");
        // preflight: 204, no token needed, the app's lists
        for origin in [ORIGIN, "https://evil.example"] {
            let reply = w.send(Req::options(&route).h("origin", origin).h("access-control-request-method", "GET").h("access-control-request-headers", "authorization,if-none-match")).await;
            assert_eq!(reply.code(), 204, "{route} {origin}");
            assert!(reply.body.is_empty());
            assert_eq!(reply.header("access-control-allow-methods"), Some("GET,HEAD,PUT,PATCH,POST,DELETE"));
            assert_eq!(reply.header("access-control-allow-headers"), Some("Content-Type,Authorization"));
            assert_eq!(reply.header("access-control-allow-origin"), if origin == ORIGIN { Some(ORIGIN) } else { None }, "{route} {origin}");
        }
    }
    // a preflight to an invalid id is a preflight, too
    let reply = w.send(Req::options(&tt("Class", "x", "Never")).h("origin", ORIGIN).h("access-control-request-method", "GET")).await;
    assert_eq!(reply.code(), 204);
}

// --------------------------------------------------------------------------------------------
// the four document families only, and no writes
// --------------------------------------------------------------------------------------------

/// A store that delegates to the memory store and records every call (reads by path).
struct Spy {
    inner: Arc<MemoryStore>,
    reads: Mutex<Vec<String>>,
    other_calls: Mutex<Vec<String>>,
}

impl Spy {
    fn new(inner: Arc<MemoryStore>) -> Arc<Self> {
        Arc::new(Self { inner, reads: Mutex::new(Vec::new()), other_calls: Mutex::new(Vec::new()) })
    }
}

#[async_trait]
impl Store for Spy {
    async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
        self.reads.lock().unwrap().push(path.to_string());
        self.inner.get_doc(path).await
    }
    async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
        self.other_calls.lock().unwrap().push(format!("list {collection}"));
        self.inner.list(collection, query).await
    }
    async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
        self.other_calls.lock().unwrap().push(format!("count {collection}"));
        self.inner.count(collection, query).await
    }
    async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
        self.other_calls.lock().unwrap().push(format!("commit {} writes", writes.len()));
        self.inner.commit(writes, preconditions).await
    }
    async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
        self.other_calls.lock().unwrap().push(format!("add {collection}"));
        self.inner.add(collection, data).await
    }
}

fn spy_world() -> (World, Arc<Spy>) {
    let mut ts = TestState::new(config(&NODE_TEST_ENV), evening());
    let spy = Spy::new(ts.store.clone());
    ts.state.store = spy.clone();
    (World::from_state(ts, None), spy)
}

/// Whether `path` is a document of one of the four families, with a well-formed key.
fn is_allowed_read(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let [collection, doc] = parts.as_slice() else {
        return false;
    };
    match *collection {
        "definitions" => *doc == "current",
        "metadata" => *doc == "lastPrefetch",
        "aggregates" => AGGREGATES.contains(doc),
        "timetables" => {
            let Some((kind, rest)) = doc.split_once('_') else { return false };
            let Some((id, schedule)) = rest.rsplit_once('_') else { return false };
            TYPES.contains(&kind) && SCHEDULES.contains(&schedule) && !id.is_empty() && !id.contains('/') && !id.chars().any(|c| c.is_ascii_control())
        }
        _ => false,
    }
}

/// Every URI that tries to read something else: ids and aggregate ids from the attacker's list.
fn crafted_uris() -> Vec<String> {
    let mut ids: Vec<String> = vec![
        "..".into(), ".".into(), "%2e%2e".into(), "%2E%2E".into(), "..%2F..%2Fusers%2F1".into(), format!("..%2Fusers%2F{A}"), format!("..%2F..%2Fusers%2F{A}"), "%2F".into(), "%2f".into(), format!("%2Fusers%2F{A}"),
        "a%2Fb".into(), "../../users/x".into(), "%5C..%5C".into(), "a%5Cb".into(), "%00".into(), "a%00b".into(), "%252F".into(), "%25252F".into(), "x_Actual".into(), "1A_Actual".into(), "_".into(), "__".into(),
        "1A_Next_Actual".into(), "Actual".into(), "system%2FdevBackend".into(), "%2e%2e%2fsystem%2fhealth".into(), "x%2F..%2F..%2Fsystem%2Fhealth".into(), "%C0%AE%C0%AE%C0%AF".into(), "%E2%80%A5".into(),
        "x%0A".into(), "x%0D%0Ay".into(), "%7F".into(), "%C2%80".into(), "%C2%85".into(), "Š".replace('Š', "%C5%A0"), "a+b".into(), "a%20b".into(), "'; DROP TABLE documents; --".replace(' ', "%20").replace('\'', "%27"),
        "%27%20OR%201%3D1".into(), "%25".into(), "a%25".into(), "*".into(), "%2A".into(), "%3F".into(), "%23".into(), "users".into(), "system".into(), "audit".into(),
    ];
    ids.extend((0u8..0x20).map(|c| format!("a%{c:02X}")));
    ids.push("x".repeat(64));
    ids.push("x".repeat(65));
    let mut uris = Vec::new();
    for kind in TYPES.iter().map(|s| s.to_string()).chain(["users".to_string(), "system".to_string(), "Class%2F..%2Fusers".to_string(), "..".to_string(), "Class_x".to_string(), "".to_string()]) {
        for id in &ids {
            for schedule in SCHEDULES.iter().map(|s| s.to_string()).chain(["..".to_string(), "Actual%2F..%2F..".to_string(), "%2e%2e".to_string()]) {
                uris.push(tt(&kind, id, &schedule));
            }
        }
    }
    for id in ids.iter().map(String::as_str).chain(["other", "changes_Other", "__proto__", "changes_Actual%2F..%2Fother", "changes_Actual%2F..%2F..%2Fusers%2F1", "users", "metadata", "lastPrefetch", "current"]) {
        uris.push(format!("{D}/aggregates/{id}"));
    }
    for tail in ["definitions/other", "definitions%2Fother", "definitions/current/x", "metadata/other", "metadata", "aggregates", "users", "users/x", "system/health", "audit/a1", "runs/r1", "changes/c1", "timetables_other/Class_1A_Actual",
        "last-update/other", "last-update%2F..%2Fusers", "definitions/../users", "definitions/..%2Fusers"] {
        uris.push(format!("{D}/{tail}"));
    }
    uris
}

#[tokio::test]
async fn no_path_reaches_a_document_outside_the_four_families() {
    let (w, spy) = spy_world();
    seed_all(&w);
    let token = w.login(A);
    let mut served = 0;
    for uri in crafted_uris().into_iter().chain(all_routes()).chain(AGGREGATES.iter().map(|id| format!("{D}/aggregates/{id}"))) {
        let reply = w.send(Req::get(&uri).auth(&token)).await;
        let text = reply.text();
        assert!(!text.contains("OUTSIDE") && !text.contains("VICTIM") && !text.contains("victim-token"), "{uri}: leaks a document of another collection: {text}");
        assert!(!text.contains("lastRunAt") && !text.contains("secret name"), "{uri}: {text}");
        if reply.code() == 200 {
            served += 1;
        }
    }
    assert!(served > 0, "the list must include answers that read something");
    let reads = spy.reads.lock().unwrap().clone();
    assert!(!reads.is_empty());
    let bad: Vec<&String> = reads.iter().filter(|p| !is_allowed_read(p)).collect();
    assert!(bad.is_empty(), "documents read outside the four families or with a malformed key: {bad:#?}");
    assert!(spy.other_calls.lock().unwrap().is_empty(), "only single-document reads: {:?}", spy.other_calls.lock().unwrap());
}

#[tokio::test]
async fn every_timetable_key_that_is_read_stays_below_timetables() {
    // Every (type, id, schedule) of a large list of ids: the key the route reads is `timetables/<type>_<id>_<schedule>`
    // with the id decoded, and a 200 carries exactly the data of that document.
    let (w, spy) = spy_world();
    seed_all(&w);
    let token = w.login(A);
    let mut ids: Vec<String> = Vec::new();
    for c in 0u32..0x250 {
        if let Some(ch) = char::from_u32(c) {
            ids.push(format!("k{}", pct(&ch.to_string())));
        }
    }
    ids.extend(["%2F", "%2f", "..%2F", "%5C", "%00", "%2e%2e%2f", "%EF%BC%8F", "%E2%88%95", "%E2%81%84"].iter().map(|s| s.to_string()));
    for id in &ids {
        for kind in TYPES {
            let reply = w.send(Req::get(&tt(kind, id, "Actual")).auth(&token)).await;
            assert!(matches!(reply.code(), 200 | 400 | 404), "{kind} {id}: {}", reply.code());
            assert!(!reply.text().contains("OUTSIDE"), "{kind} {id}");
        }
    }
    let reads = spy.reads.lock().unwrap().clone();
    assert!(reads.len() > 500, "{} reads", reads.len());
    for path in &reads {
        assert!(is_allowed_read(path), "{path}");
        assert!(path.starts_with("timetables/"), "{path}");
        let key = path.trim_start_matches("timetables/");
        assert!(!key.contains('/') && !key.contains('\\') || key.contains('\\'), "{path}");
    }
}

#[tokio::test]
async fn no_route_writes_to_the_store_and_a_refused_read_does_not_touch_it() {
    let (w, spy) = spy_world();
    seed_all(&w);
    let before = w.dump();
    let token = w.login(A);
    let new_user = w.login(&uid(901));
    for uri in crafted_uris().into_iter().take(1500).chain(all_routes()) {
        for req in [Req::get(&uri).auth(&token), Req::get(&uri).auth(&new_user), Req::get(&uri), Req::get(&uri).bearer("garbage"), Req::new("HEAD", &uri).auth(&token), Req::post(&uri).auth(&token).json(&json!({ "x": 1 })), Req::options(&uri).h("origin", ORIGIN)] {
            w.send(req).await;
        }
    }
    assert_eq!(w.dump(), before);
    assert!(spy.other_calls.lock().unwrap().is_empty(), "{:?}", spy.other_calls.lock().unwrap());
    // a refused request reads nothing
    let n = spy.reads.lock().unwrap().len();
    for uri in all_routes().into_iter().chain([tt("Class", "ZZZ", "Never"), format!("{D}/aggregates/nope"), format!("{D}/nope")]) {
        w.send(Req::get(&uri)).await;
        w.send(Req::get(&uri).bearer("garbage")).await;
    }
    assert_eq!(spy.reads.lock().unwrap().len(), n, "a read is made after the token and the parameters were accepted");
    // an invalid parameter reads nothing either, with a valid token
    for uri in [tt("Class", "ZZZ", "Never"), tt("Nope", "1A", "Actual"), tt("Class", &"x".repeat(65), "Actual"), tt("Class", "a%2Fb", "Actual"), tt("Class", "a%00", "Actual"), format!("{D}/aggregates/nope"), format!("{D}/aggregates//")] {
        w.send(Req::get(&uri).auth(&token)).await;
    }
    assert_eq!(spy.reads.lock().unwrap().len(), n, "an invalid timetable or aggregate is refused before the store");
    // and a valid request reads exactly one document
    w.send(Req::get(&tt("Class", "1A", "Actual")).auth(&token)).await;
    w.send(Req::get(&format!("{D}/definitions")).auth(&token)).await;
    w.send(Req::get(&format!("{D}/aggregates/changes_Next")).auth(&token)).await;
    w.send(Req::get(&format!("{D}/last-update")).auth(&token)).await;
    let reads = spy.reads.lock().unwrap().clone();
    assert_eq!(reads[n..].to_vec(), vec!["timetables/Class_1A_Actual", "definitions/current", "aggregates/changes_Next", "metadata/lastPrefetch"]);
}

// --------------------------------------------------------------------------------------------
// a failing store
// --------------------------------------------------------------------------------------------

struct Failing(AppError);

fn failure(error: &AppError) -> AppError {
    match error {
        AppError::Store(m) => AppError::Store(m.clone()),
        AppError::Upstream(m) => AppError::Upstream(m.clone()),
        AppError::NotFound(m) => AppError::NotFound(m.clone()),
        AppError::Conflict(m) => AppError::Conflict(m.clone()),
        other => AppError::Other(anyhow::anyhow!("{}", lepsi_rozvrh_server::error::app_error_message(other))),
    }
}

#[async_trait]
impl Store for Failing {
    async fn get_doc(&self, _: &str) -> AppResult<Option<Doc>> {
        Err(failure(&self.0))
    }
    async fn list(&self, _: &str, _: Query) -> AppResult<Vec<Doc>> {
        Err(failure(&self.0))
    }
    async fn count(&self, _: &str, _: Query) -> AppResult<usize> {
        Err(failure(&self.0))
    }
    async fn commit(&self, _: Vec<Write>, _: Vec<Precondition>) -> AppResult<bool> {
        Err(failure(&self.0))
    }
    async fn add(&self, _: &str, _: Value) -> AppResult<String> {
        Err(failure(&self.0))
    }
}

#[tokio::test]
async fn a_store_that_fails_is_the_500_of_the_contract_without_the_error_text() {
    const SECRET_TEXT: &str = "SECRET-DB-DETAIL postgres://user:pw@10.0.0.7/db: connection refused";
    for error in [
        AppError::Store(SECRET_TEXT.into()),
        AppError::Upstream(SECRET_TEXT.into()),
        AppError::NotFound(SECRET_TEXT.into()),
        AppError::Conflict(SECRET_TEXT.into()),
        AppError::Other(anyhow::anyhow!(SECRET_TEXT)),
    ] {
        let mut ts = TestState::new(config(&NODE_TEST_ENV), evening());
        ts.state.store = Arc::new(Failing(failure(&error)));
        let w = World::from_state(ts, None);
        let token = w.login(A);
        for route in all_routes().into_iter().chain([format!("{D}/aggregates/freeRooms_Next"), tt("Room", "A101", "Permanent"), format!("{D}/definitions/"), format!("{D}/last-update/")]) {
            let reply = w.send(Req::get(&route).auth(&token).h("origin", ORIGIN)).await;
            assert_eq!(reply.code(), 500, "{route}: {error:?}");
            assert_eq!(reply.text(), r#"{"error":"Failed to read data"}"#, "{route}");
            assert_eq!(reply.header("content-type"), Some(JSON_TYPE), "{route}");
            assert_eq!(reply.header("cache-control"), None, "{route}: an error is not cached");
            assert!(!format!("{:?}", reply.headers).contains("SECRET"), "{route}");
            assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN), "{route}");
            // a failed read is no 304, whatever the validator says
            let again = w.send(Req::get(&route).auth(&token).h("if-none-match", "*")).await;
            assert_eq!(again.code(), 500, "{route}");
        }
        // a failing store does not turn a refused request into a 500
        let reply = w.send(Req::get(&all_routes()[0])).await;
        assert_eq!((reply.code(), reply.text()), (401, NO_TOKEN.to_string()));
        let reply = w.send(Req::get(&tt("Class", "1A", "Never")).auth(&token)).await;
        assert_eq!((reply.code(), reply.text()), (400, INVALID_TIMETABLE.to_string()));
        let reply = w.send(Req::get(&format!("{D}/aggregates/nope")).auth(&token)).await;
        assert_eq!((reply.code(), reply.text()), (400, INVALID_AGGREGATE.to_string()));
        let reply = w.send(Req::get(&format!("{D}/nope")).auth(&token)).await;
        assert_page(&reply, 404, "unknown path");
    }
}

// --------------------------------------------------------------------------------------------
// the SQLite store (the default one)
// --------------------------------------------------------------------------------------------

fn sqlite_world() -> (World, Arc<SqliteStore>) {
    let mut ts = TestState::new(config(&NODE_TEST_ENV), evening());
    let store = Arc::new(SqliteStore::open_in_memory().expect("in-memory database"));
    ts.state.store = store.clone();
    (World::from_state(ts, None), store)
}

#[tokio::test]
async fn the_routes_read_the_sqlite_store_like_the_memory_store() {
    let (w, store) = sqlite_world();
    for (path, doc) in [
        ("definitions/current", json!({ "classes": [{ "id": "1A" }], "teachers": "x", "classGroups": { "1A": [] } })),
        ("timetables/Class_1A_Actual", json!({ "data": [{ "at": { "$timestamp": "2026-01-02T03:04:05Z" }, "n": 1.5 }] })),
        ("timetables/Class_Š1_Next", json!({ "data": [{ "which": "S caron" }] })),
        ("timetables/Class_a%b_Actual", json!({ "data": [{ "which": "percent" }] })),
        ("timetables/Class_a\\b_Actual", json!({ "data": [{ "which": "backslash" }] })),
        ("timetables/Class_1A_Actual_Next", json!({ "data": [{ "which": "id with schedule word" }] })),
        ("aggregates/changes_Actual", json!({ "generatedAt": { "$timestamp": "2026-12-17T08:30:00Z" }, "items": [] })),
        ("metadata/lastPrefetch", json!({ "timestamp": { "$timestamp": "2026-12-17T08:30:00Z" } })),
        (&format!("users/{A}"), victim_doc()),
        ("users/Class_1A_Actual", json!({ "data": [{ "which": "OUTSIDE users" }] })),
        ("system/health", json!({ "lastError": "OUTSIDE health" })),
        ("aggregates/other", json!({ "kind": "OUTSIDE aggregates" })),
    ] {
        store.set(path, doc).await.unwrap();
    }
    assert_eq!(data(&w, &format!("{D}/definitions")).await, json!({ "classes": [{ "id": "1A" }], "teachers": [], "rooms": [] }));
    assert_eq!(data(&w, &tt("Class", "1A", "Actual")).await, json!({ "data": [{ "at": "2026-01-02T03:04:05.000Z", "n": 1.5 }] }));
    assert_eq!(data(&w, &tt("Class", "%C5%A01", "Next")).await, json!({ "data": [{ "which": "S caron" }] }));
    assert_eq!(data(&w, &tt("Class", "a%25b", "Actual")).await, json!({ "data": [{ "which": "percent" }] }));
    assert_eq!(data(&w, &tt("Class", "a%5Cb", "Actual")).await, json!({ "data": [{ "which": "backslash" }] }));
    assert_eq!(data(&w, &tt("Class", "1A_Actual", "Next")).await, json!({ "data": [{ "which": "id with schedule word" }] }));
    assert_eq!(data(&w, &format!("{D}/aggregates/changes_Actual")).await, json!({ "generatedAt": "2026-12-17T08:30:00.000Z", "items": [] }));
    assert_eq!(data(&w, &format!("{D}/last-update")).await, json!({ "timestamp": "2026-12-17T08:30:00.000Z" }));
    assert_eq!(read(&w, &tt("Class", "x", "Actual")).await.code(), 404);
    assert_eq!(read(&w, &format!("{D}/aggregates/changes_Next")).await.code(), 404);
    // crafted ids reach nothing else
    for uri in crafted_uris() {
        let text = read(&w, &uri).await.text();
        assert!(!text.contains("OUTSIDE") && !text.contains("victim-token") && !text.contains("VICTIM"), "{uri}: {text}");
    }
}

#[tokio::test]
async fn sqlite_floats_come_back_with_the_digits_node_prints() {
    // The doubles are exact (built by the compiler, not parsed by serde_json): the store writes their shortest
    // text and reads it back with serde_json, which is where a double would move by 1 ulp without `float_roundtrip`.
    let (w, store) = sqlite_world();
    let numbers = [0.14285714285714285_f64, 123456789.12345679, 0.30000000000000004, 100.14285714285714, 0.7142857142857143, 1e21, 5e-324, 1.7976931348623157e308];
    store.set("timetables/Class_F1_Actual", json!({ "data": numbers })).await.unwrap();
    let expected = numbers.iter().map(|n| serde_json::to_string(n).unwrap()).collect::<Vec<_>>().join(",");
    let body = read(&w, &tt("Class", "F1", "Actual")).await.text();
    assert_eq!(body, format!("{{\"data\":[{expected}]}}"));
}

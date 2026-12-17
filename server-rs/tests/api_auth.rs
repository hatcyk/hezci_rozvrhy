//! `POST /api/auth` on the whole application: which user id comes back for every combination of
//! requested id and proof, compared with `routes/auth.js` (and test/auth.test.js). Whatever the
//! request, a custom token must never be issued for an id the caller does not own.
mod api_common;

use api_common::*;
use lepsi_rozvrh_server::auth_middleware::is_valid_user_id;
use serde_json::{Value, json};

fn legacy_doc() -> Value {
    json!({
        "tokens": ["fcm-1"],
        "createdAt": "c0",
        "preferences": {
            "watchedTimetables": [{ "type": "Class", "id": "ZL", "scheduleType": "Actual" }],
            "favoriteTimetables": [{ "type": "Room", "id": "R" }]
        },
        "watchedKeys": ["Class_ZL_Actual"],
        "extra": 5
    })
}

fn world() -> World {
    let w = World::new(&[]);
    w.seed(&format!("users/{LEGACY}"), legacy_doc());
    w
}

async fn auth(w: &World, body: Value, authorization: Option<&str>) -> Reply {
    let mut req = Req::post("/api/auth").json(&body);
    if let Some(value) = authorization {
        req = req.auth(value);
    }
    w.send(req).await
}

fn user_id_of(reply: &Reply) -> String {
    assert_eq!(reply.code(), 200, "{}", reply.text());
    let body = reply.json();
    let id = body["userId"].as_str().expect("userId").to_string();
    assert_eq!(body["token"], json!(format!("custom-token-for-{id}")), "the token is signed for the answered id");
    id
}

fn assert_fresh(reply: &Reply, refused: &[&str], label: &str) -> String {
    let id = user_id_of(reply);
    assert!(is_valid_user_id(&id), "{label}: {id}");
    assert!(!refused.contains(&id.as_str()), "{label}: answered with {id}");
    assert!(reply.json().get("migratedFrom").is_none(), "{label}: {}", reply.text());
    assert_eq!(reply.json().as_object().unwrap().len(), 2, "{label}");
    id
}

#[tokio::test]
async fn without_an_id_a_new_anonymous_identity_is_issued_and_nothing_is_stored() {
    let w = World::new(&[]);
    let mut seen = std::collections::BTreeSet::new();
    for body in [json!({}), json!([]), json!({ "userId": null }), json!({ "other": 1 })] {
        let id = assert_fresh(&auth(&w, body.clone(), None).await, &[], &body.to_string());
        assert!(seen.insert(id));
    }
    // no body at all / an empty JSON body / a body of another type
    for req in [
        Req::post("/api/auth"),
        Req::post("/api/auth").h("content-type", "application/json"),
        Req::post("/api/auth").h("content-type", "text/plain").raw(b"{\"userId\":\"x\"}"),
        Req::post("/api/auth").h("content-type", "application/x-www-form-urlencoded").raw(b"userId=x"),
        Req::post("/api/auth/").json(&json!({})),
        Req::post("/api/auth").h("content-type", "application/json; charset=utf-8").raw(b"{}"),
        Req::post("/api/auth").h("content-type", "APPLICATION/JSON").raw(b"\xEF\xBB\xBF{}"),
    ] {
        let reply = w.send(req).await;
        let id = assert_fresh(&reply, &[], "no id");
        assert!(seen.insert(id));
    }
    assert!(w.dump().is_empty(), "issuing an identity writes nothing");
    assert_eq!(w.issued_tokens().len(), seen.len());
    assert_eq!(reply_content_type(&w).await, "application/json; charset=utf-8");
}

async fn reply_content_type(w: &World) -> String {
    w.send(Req::post("/api/auth").json(&json!({}))).await.header("content-type").unwrap().to_string()
}

#[tokio::test]
async fn an_owned_id_gets_a_token_for_that_id() {
    let w = World::new(&[]);
    let a = w.login(A);
    let reply = auth(&w, json!({ "userId": A }), Some(&a)).await;
    assert_eq!(reply.json(), json!({ "token": format!("custom-token-for-{A}"), "userId": A }));
    assert_eq!(w.issued_tokens(), vec![A.to_string()]);
    assert!(w.dump().is_empty());
    // a lower-case scheme and extra spaces are the same header for Node
    for header in [a.replace("Bearer", "bearer"), a.replace("Bearer ", "Bearer   ")] {
        assert_eq!(auth(&w, json!({ "userId": A }), Some(&header)).await.json()["userId"], A, "{header}");
    }
}

#[tokio::test]
async fn knowing_an_id_is_not_enough_to_get_a_token_for_it() {
    let w = World::new(&[]);
    w.seed(&format!("users/{B}"), victim_doc());
    let before = w.dump();
    let bob = w.login(B);
    let admin = w.login("admin");
    let legacy = w.login(LEGACY);
    let headers: Vec<Option<String>> = vec![
        None,
        Some(bob.clone()),
        Some("Bearer forged".into()),
        Some("Basic x".into()),
        Some("Bearer".into()),
        Some(admin.clone()),
        Some(legacy.clone()),
        Some(format!("{bob}, {bob}")),
    ];
    for header in &headers {
        for requested in [A, B] {
            if header.as_deref() == Some(bob.as_str()) && requested == B {
                continue; // that one is Bob asking for his own id
            }
            let reply = auth(&w, json!({ "userId": requested }), header.as_deref()).await;
            assert_fresh(&reply, &[A, B, LEGACY], &format!("{requested} with {header:?}"));
        }
    }
    // a token whose uid is A but whose body names B (and the other way round)
    let alice = w.login(A);
    assert_fresh(&auth(&w, json!({ "userId": B }), Some(&alice)).await, &[A, B], "A's token, B requested");
    assert_fresh(&auth(&w, json!({ "userId": A }), Some(&bob)).await, &[A, B], "B's token, A requested");
    // a list does not name an id, nor does a differently-cased one
    assert_fresh(&auth(&w, json!({ "userId": [A] }), Some(&alice)).await, &[A], "list");
    assert_fresh(&auth(&w, json!({ "userId": A.to_uppercase() }), Some(&alice)).await, &[A], "upper case");
    assert_fresh(&auth(&w, json!({ "userId": format!("{A} ") }), Some(&alice)).await, &[A], "trailing space");
    let issued = w.issued_tokens();
    assert!(!issued.iter().any(|id| id == B || id == LEGACY || id == "admin"), "{issued:?}");
    assert_eq!(w.dump(), before, "no request touched the store");
}

#[tokio::test]
async fn an_arbitrary_uid_from_the_body_is_never_signed() {
    // test/auth.test.js: before 2.0 the endpoint signed a token for ANY uid (even "admin")
    let w = World::new(&[]);
    let admin = w.login("admin");
    let alice = w.login(A);
    for requested in [json!("admin"), json!("anon-x"), json!("users/../x"), json!(42), json!({ "a": 1 }), json!(true), json!(""), json!("root")] {
        for header in [None, Some(admin.as_str()), Some(alice.as_str())] {
            let reply = auth(&w, json!({ "userId": requested }), header).await;
            let id = assert_fresh(&reply, &["admin", "root", "anon-x"], &format!("{requested} with {header:?}"));
            assert_ne!(id, A);
        }
    }
    assert!(w.dump().is_empty());
}

#[tokio::test]
async fn a_guessed_legacy_id_migrates_nothing_without_its_session() {
    let w = world();
    let before = w.dump();
    let a = w.login(A);
    for header in [None, Some(a.as_str()), Some("Bearer forged"), Some("Basic x")] {
        let reply = auth(&w, json!({ "userId": LEGACY }), header).await;
        assert_fresh(&reply, &[LEGACY], &format!("legacy with {header:?}"));
    }
    assert_eq!(w.dump(), before, "the old document stayed, no record, no new document");
    assert_eq!(w.doc(&format!("users/{LEGACY}")), Some(legacy_doc()));
}

fn replace_ids(dump: std::collections::BTreeMap<String, Value>, id: &str, placeholder: &str) -> std::collections::BTreeMap<String, Value> {
    dump.into_iter()
        .map(|(path, data)| {
            let data = serde_json::from_str(&data.to_string().replace(id, placeholder)).unwrap();
            (path.replace(id, placeholder), data)
        })
        .collect()
}

/// test/auth.test.js and a run of the Node app: the legacy settings move to a new id, the device
/// tokens stay behind, a repeated request of the same session gets the same id.
#[tokio::test]
async fn a_legacy_session_moves_its_settings_once() {
    let w = world();
    let session = w.login_at(LEGACY, 1_762_500_000);
    let first = auth(&w, json!({ "userId": LEGACY }), Some(&session)).await;
    assert_eq!(first.code(), 200, "{}", first.text());
    let body = first.json();
    let new_id = body["userId"].as_str().unwrap().to_string();
    assert!(is_valid_user_id(&new_id));
    assert_eq!(body, json!({ "token": format!("custom-token-for-{new_id}"), "userId": new_id, "migratedFrom": LEGACY }));

    let expected: std::collections::BTreeMap<String, Value> = serde_json::from_str(
        r##"{
"users/NEW":{"createdAt":"c0","preferences":{"watchedTimetables":[{"type":"Class","id":"ZL","scheduleType":"Actual"}],"favoriteTimetables":[{"type":"Room","id":"R"}]},"watchedKeys":["Class_ZL_Actual"],"extra":5,"tokens":[],"notificationsEnabled":true,"migratedFrom":"anonymous-1733212345678","migratedAt":"<ts>","lastUpdated":"<ts>"},
"userMigrations/anonymous-1733212345678":{"migratedTo":"NEW","migratedAt":"<ts>","authTime":1762500000,"moved":true}
}"##,
    )
    .unwrap();
    let actual = replace_ids(mask_dump(&w.dump()), &new_id, "NEW");
    assert_eq!(actual, expected, "the documents the Node app leaves behind");
    assert_eq!(w.doc(&format!("users/{LEGACY}")), None, "the old document is deleted");
    assert_eq!(w.doc(&format!("users/{new_id}")).unwrap()["migratedAt"], "2026-12-17T20:00:00.000Z");

    // the response got lost: the same session asks again and again
    for _ in 0..2 {
        let again = auth(&w, json!({ "userId": LEGACY }), Some(&session)).await;
        assert_eq!(again.json(), body, "the same id for the same session");
    }
    assert_eq!(w.collection("users").len(), 1, "no orphaned settings");

    // another session of the legacy uid gets a new empty identity; the record stays
    let other = w.login_at(LEGACY, 1_762_400_000);
    let theirs = auth(&w, json!({ "userId": LEGACY }), Some(&other)).await;
    let their_id = user_id_of(&theirs);
    assert_ne!(their_id, new_id);
    assert_eq!(theirs.json()["migratedFrom"], LEGACY, "Node answers migratedFrom here too");
    assert!(w.doc(&format!("users/{their_id}")).is_none(), "the new identity is empty");
    let record = w.doc(&format!("userMigrations/{LEGACY}")).unwrap();
    assert_eq!(record["migratedTo"], json!(new_id), "the record is not overwritten");
    assert_eq!(w.collection("users").len(), 1);
    // and without the session nothing of it is handed out
    let stranger = auth(&w, json!({ "userId": LEGACY }), None).await;
    assert_fresh(&stranger, &[new_id.as_str(), LEGACY], "stranger");
}

#[tokio::test]
async fn a_legacy_user_without_settings_gets_a_record_and_the_same_id_again() {
    let w = World::new(&[]);
    let old = "anonymous-1733299999999";
    let session = w.login(old); // auth_time 1762000000, the default of the Node fake
    let first = auth(&w, json!({ "userId": old }), Some(&session)).await;
    let id = user_id_of(&first);
    assert_eq!(first.json()["migratedFrom"], old);
    let again = auth(&w, json!({ "userId": old }), Some(&session)).await;
    assert_eq!(again.json()["userId"], json!(id));
    let dump = mask_dump(&w.dump());
    assert_eq!(dump.len(), 1, "nothing is created for the new id: {dump:?}");
    assert_eq!(
        dump[&format!("userMigrations/{old}")],
        json!({ "migratedTo": id, "migratedAt": "<ts>", "authTime": 1_762_000_000, "moved": false })
    );
}

#[tokio::test]
async fn the_notifications_flag_of_a_migrated_user() {
    let w = World::new(&[]);
    let cases = [
        ("anonymous-1733200000001", json!({ "tokens": ["t"] }), json!(true)),
        ("anonymous-1733200000002", json!({ "tokens": [] }), json!(false)),
        ("anonymous-1733200000003", json!({}), json!(false)),
        ("anonymous-1733200000004", json!({ "tokens": ["t"], "notificationsEnabled": false }), json!(false)),
        ("anonymous-1733200000005", json!({ "tokens": [], "notificationsEnabled": true }), json!(true)),
        ("anonymous-1733200000006", json!({ "tokens": "abc" }), json!(false)),
    ];
    for (legacy, doc, flag) in cases {
        w.seed(&format!("users/{legacy}"), doc);
        let reply = auth(&w, json!({ "userId": legacy }), Some(&w.login(legacy))).await;
        let id = user_id_of(&reply);
        let moved = w.doc(&format!("users/{id}")).unwrap();
        assert_eq!(moved["notificationsEnabled"], flag, "{legacy}");
        assert_eq!(moved["tokens"], json!([]), "{legacy}: device tokens are not moved");
        assert_eq!(moved["migratedFrom"], legacy);
    }
}

#[tokio::test]
async fn a_failing_signature_is_500_and_the_migration_is_not_lost() {
    // test/auth.test.js: the migration committed, the signature failed; the next try gets the same id
    let w = World::new(&[]);
    let old = "anonymous-1733299999002";
    w.seed(&format!("users/{old}"), json!({ "tokens": [], "preferences": { "watchedTimetables": [{ "type": "Room", "id": "R7", "scheduleType": "Actual" }] } }));
    let session = w.login(old);
    w.ts.custom_tokens.set_failing(true);
    let failed = auth(&w, json!({ "userId": old }), Some(&session)).await;
    assert_eq!(failed.code(), 500);
    assert_eq!(failed.json(), json!({ "error": "Failed to generate auth token" }));
    w.ts.custom_tokens.set_failing(false);
    let again = auth(&w, json!({ "userId": old }), Some(&session)).await;
    let id = user_id_of(&again);
    assert_eq!(again.json()["migratedFrom"], old);
    let moved = w.doc(&format!("users/{id}")).unwrap();
    assert_eq!(moved["preferences"]["watchedTimetables"][0]["id"], "R7");
    assert_eq!(moved["notificationsEnabled"], json!(false), "no token before -> still off");
    // a failure for an ordinary identity changes nothing
    let before = w.dump();
    w.ts.custom_tokens.set_failing(true);
    let a = w.login(A);
    assert_eq!(auth(&w, json!({ "userId": A }), Some(&a)).await.code(), 500);
    assert_eq!(auth(&w, json!({}), None).await.code(), 500);
    assert_eq!(w.dump(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_sessions_racing_for_one_legacy_user_move_it_only_once() {
    let w = world();
    let first = w.login_at(LEGACY, 1_762_500_000);
    let second = w.login_at(LEGACY, 1_762_500_001);
    let (one, two) = tokio::join!(
        auth(&w, json!({ "userId": LEGACY }), Some(&first)),
        auth(&w, json!({ "userId": LEGACY }), Some(&second))
    );
    let (one, two) = (user_id_of(&one), user_id_of(&two));
    assert_ne!(one, two, "two sessions, two identities");
    let users = w.collection("users");
    assert_eq!(users.len(), 1, "the settings exist once: {users:?}");
    assert_eq!(users[0].1["migratedFrom"], LEGACY);
    assert!([one, two].contains(&users[0].0));
    assert_eq!(w.collection("userMigrations").len(), 1);
}

#[tokio::test]
async fn the_endpoint_is_never_rate_limited() {
    // the whole school shares one address: 300 identities from one IP, every one of them stores nothing
    let w = World::new(&[("TRUST_PROXY", "1")]);
    let mut ids = std::collections::BTreeSet::new();
    for _ in 0..300 {
        let reply = w.send(Req::post("/api/auth").h("x-real-ip", "198.51.100.7").json(&json!({}))).await;
        assert_eq!(reply.code(), 200);
        ids.insert(user_id_of(&reply));
    }
    assert_eq!(ids.len(), 300);
    assert_eq!(auth(&w, json!({ "userId": A }), None).await.code(), 200);
    assert!(w.dump().is_empty());
}

#[tokio::test]
async fn other_methods_and_bad_bodies_answer_like_express() {
    let w = World::new(&[]);
    for method in ["GET", "PUT", "DELETE", "PATCH"] {
        let reply = w.send(Req::new(method, "/api/auth")).await;
        assert_eq!(reply.code(), 404, "{method}");
        assert_eq!(reply.text(), express_404(method, "/api/auth"));
    }
    let bad = [
        ("{\"userId\":", 400, "Bad Request"),
        ("5", 400, "Bad Request"),
        ("\"x\"", 400, "Bad Request"),
        ("null", 400, "Bad Request"),
        ("true", 400, "Bad Request"),
        ("{'a':1}", 400, "Bad Request"),
        ("{\"a\":1}x", 400, "Bad Request"),
    ];
    for (body, status, message) in bad {
        let reply = w.send(Req::post("/api/auth").json_text(body)).await;
        assert_eq!(reply.code(), status, "{body}");
        assert_eq!(reply.text(), express_page(message), "{body}");
        assert_eq!(reply.header("content-type"), Some("text/html; charset=utf-8"));
    }
    let big = json!({ "userId": A, "pad": "x".repeat(60 * 1024) });
    let reply = w.send(Req::post("/api/auth").json(&big)).await;
    assert_eq!(reply.code(), 413);
    assert_eq!(reply.text(), express_page("Payload Too Large"));
    // exactly 50 kB (51200 bytes) still passes
    let pad = "x".repeat(51_200 - "{\"pad\":\"\"}".len());
    let exact = format!("{{\"pad\":\"{pad}\"}}");
    assert_eq!(exact.len(), 51_200);
    assert_eq!(w.send(Req::post("/api/auth").json_text(&exact)).await.code(), 200);
    assert_eq!(w.send(Req::post("/api/auth").json_text(&format!("{exact} "))).await.code(), 413);
    assert!(w.dump().is_empty());
    assert!(w.issued_tokens().len() == 1, "only the exact-size request got a token");
}

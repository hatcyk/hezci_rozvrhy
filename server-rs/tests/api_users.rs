//! The user routes of the whole application (`create_app`): `/api/fcm/{subscribe, unsubscribe,
//! update-preferences, update-global-preferences, preferences/{userId}}` and `/api/favorites/{userId}`.
//!
//! First the access control, route by route: whatever is refused must write nothing and read nothing of
//! another user. Then the behaviour against the Node server (store content, texts, limits).
mod api_common;

use api_common::*;
use serde_json::{Value, json};

// --------------------------------------------------------------------------------------------
// the routes that take a user id
// --------------------------------------------------------------------------------------------

/// Routes by name; `body` routes take the id in the JSON body, `path` routes in the path.
const ROUTES: [&str; 7] = [
    "subscribe",
    "unsubscribe",
    "update-preferences",
    "update-global-preferences",
    "get-preferences",
    "get-favorites",
    "post-favorites",
];

fn in_path(route: &str) -> bool {
    matches!(route, "get-preferences" | "get-favorites" | "post-favorites")
}

/// A request of `route`. `path_id` is used by the path routes, `body_id` (when given) is the body's
/// `userId` of the body routes and of the favorites POST.
fn request(route: &str, path_id: &str, body_id: Option<Value>) -> Req {
    let with_id = |mut body: Value| {
        if let Some(id) = &body_id {
            body["userId"] = id.clone();
        }
        body
    };
    match route {
        "subscribe" => Req::post("/api/fcm/subscribe").json(&with_id(json!({ "token": "attacker-token" }))),
        "unsubscribe" => Req::post("/api/fcm/unsubscribe").json(&with_id(json!({}))),
        "update-preferences" => {
            Req::post("/api/fcm/update-preferences").json(&with_id(json!({ "watchedTimetables": [] })))
        }
        "update-global-preferences" => Req::post("/api/fcm/update-global-preferences")
            .json(&with_id(json!({ "notificationTypes": { "systemStatus": false } }))),
        "get-preferences" => Req::get(&format!("/api/fcm/preferences/{path_id}")),
        "get-favorites" => Req::get(&format!("/api/favorites/{path_id}")),
        "post-favorites" => Req::post(&format!("/api/favorites/{path_id}"))
            .json(&with_id(json!({ "favoriteTimetables": [{ "type": "Class", "id": "ATTACK" }] }))),
        other => panic!("unknown route {other}"),
    }
}

/// Alice (A) is the caller; the victim B, a third user and a legacy 1.x document exist.
fn world() -> World {
    let w = World::new(&[]);
    w.seed(&format!("users/{B}"), victim_doc());
    w.seed(&format!("users/{C}"), json!({ "tokens": ["c-token"], "notificationsEnabled": true }));
    w.seed(
        &format!("users/{LEGACY}"),
        json!({ "tokens": ["victim-token-1"], "preferences": { "watchedTimetables": [] } }),
    );
    seed_migrations(&w);
    w
}

/// Sends the request and proves that nothing was written, nothing sent and nothing of B leaked.
async fn refused(w: &World, req: Req, status: u16, label: &str) -> Reply {
    let before = w.dump();
    let reply = w.send(req).await;
    assert_eq!(reply.code(), status, "{label}: {}", reply.text());
    assert_eq!(w.dump(), before, "{label}: the store changed");
    assert_eq!(w.pushes(), 0, "{label}: a push was sent");
    assert!(w.issued_tokens().is_empty(), "{label}: a custom token was issued");
    assert_no_victim_data(&reply.text(), label);
    reply
}

#[tokio::test]
async fn no_token_is_401_on_every_user_route() {
    let w = world();
    for route in ROUTES {
        for target in [A, B] {
            let label = format!("{route} -> {target}");
            let reply = refused(&w, request(route, target, Some(json!(target))), 401, &label).await;
            assert_eq!(reply.json(), json!({ "error": "Missing Authorization: Bearer <Firebase ID token>" }), "{label}");
        }
        // without any body userId on the favorites POST and without a body at all on the readers
        refused(&w, request(route, B, None), 401, route).await;
    }
}

#[tokio::test]
async fn a_malformed_authorization_header_is_401_on_every_user_route() {
    let w = world();
    let good = w.login(A);
    let token = good.trim_start_matches("Bearer ").to_string();
    // the scheme must be Bearer and the token a single word
    let headers = [
        format!("Basic {token}"),
        format!("Token {token}"),
        "Bearer".to_string(),
        "Bearer ".to_string(),
        format!("Bearer {token} extra"),
        format!("Bearer{token}"),
        token.clone(),
    ];
    for route in ROUTES {
        for header in &headers {
            let label = format!("{route}: {header:?}");
            let reply = refused(&w, request(route, A, Some(json!(A))).auth(header), 401, &label).await;
            assert_eq!(reply.json()["error"], "Missing Authorization: Bearer <Firebase ID token>", "{label}");
        }
        // two Authorization headers: Node keeps the first one (duplicates of `authorization` are dropped)
        let two = request(route, A, Some(json!(A))).auth("Bearer garbage").auth(&good);
        refused(&w, two, 401, &format!("{route}: garbage first, valid second")).await;
    }
}

#[tokio::test]
async fn a_garbage_token_is_401_on_every_user_route() {
    let w = world();
    // `valid:<B>` is what the Node fake accepts; no such token was registered here
    for route in ROUTES {
        for token in ["garbage", "forged", &format!("valid:{B}"), "null", "undefined", "Bearer"] {
            for target in [A, B] {
                let label = format!("{route}: token {token:?} for {target}");
                let reply =
                    refused(&w, request(route, target, Some(json!(target))).bearer(token), 401, &label).await;
                assert_eq!(reply.json(), json!({ "error": "Invalid or expired ID token" }), "{label}");
            }
        }
        // the scheme is case-insensitive: a lower-case scheme with a garbage token is still a garbage token
        refused(&w, request(route, A, Some(json!(A))).auth("bearer garbage"), 401, route).await;
    }
}

#[tokio::test]
async fn another_users_id_in_path_or_body_is_403_on_every_user_route() {
    let w = world();
    let alice = w.login(A);
    for route in ROUTES {
        let label = format!("{route} (B everywhere)");
        let reply = refused(&w, request(route, B, Some(json!(B))).auth(&alice), 403, &label).await;
        assert_eq!(reply.json(), json!({ "error": "userId does not match the signed-in user" }), "{label}");
        // with no body id the path routes still name B in the path
        if in_path(route) {
            refused(&w, request(route, B, None).auth(&alice), 403, &format!("{route} (B in the path)")).await;
        } else {
            refused(&w, request(route, A, Some(json!(B))).auth(&alice), 403, &format!("{route} (B in the body)")).await;
        }
    }
}

/// Alice's token, Alice in the path, Bob only in the body (and the other way round): neither
/// writes. Node ignores a body id beside a path id; the port refuses it (a handler could
/// otherwise read the other one), which is the stricter answer the task asks for.
#[tokio::test]
async fn path_and_body_must_both_name_the_caller_on_favorites() {
    let w = world();
    let alice = w.login(A);
    let route = "post-favorites";
    let label = "favorites A path / B body";
    let reply = refused(&w, request(route, A, Some(json!(B))).auth(&alice), 403, label).await;
    assert_eq!(reply.json()["error"], "userId does not match the signed-in user");
    refused(&w, request(route, B, Some(json!(A))).auth(&alice), 403, "favorites B path / A body").await;
    refused(&w, request(route, B, Some(json!(B))).auth(&alice), 403, "favorites B path / B body").await;
    // whatever the type of a body id is
    for odd in [json!(7), json!(true), json!(["x"]), json!({ "a": 1 }), json!("zzz"), json!(LEGACY)] {
        refused(&w, request(route, A, Some(odd.clone())).auth(&alice), 403, &format!("favorites body id {odd}")).await;
    }
    // an empty or null body id names nobody
    for nobody in [json!(""), json!(null)] {
        let reply = w.send(request(route, A, Some(nobody)).auth(&alice)).await;
        assert_eq!(reply.code(), 200, "{}", reply.text());
    }
    assert_eq!(w.doc(&format!("users/{B}")), Some(victim_doc()), "the victim is untouched");
}

#[tokio::test]
async fn legacy_and_malformed_ids_are_400_and_touch_nothing() {
    let w = world();
    let alice = w.login(A);
    let legacy_session = w.login(LEGACY);
    let long = "a".repeat(10_000);
    let bad = [
        LEGACY,
        "x",
        "admin",
        "anon-",
        "anon-x",
        "users/../x",
        "ANON-0B7F6C1E-8A1D-4C3B-9F2E-1A2B3C4D5E6F",
        "anon-0b7f6c1e-8a1d-1c3b-9f2e-1a2b3c4d5e6f", // uuid v1
        "anon-0b7f6c1e-8a1d-4c3b-7f2e-1a2b3c4d5e6f", // bad variant
        "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f0",
        "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6",
        " anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f",
        "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f ",
        "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f\n",
        "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6\u{0430}", // Cyrillic a at the end
        &long,
    ];
    for route in ROUTES {
        for id in bad {
            let label = format!("{route}: id {:?}", id.chars().take(30).collect::<String>());
            // path routes: the id is put in the path percent-encoded; body routes: in the body
            let encoded = urlencoding::encode(id).into_owned();
            let reply = refused(&w, request(route, &encoded, Some(json!(id))).auth(&alice), 400, &label).await;
            assert_eq!(reply.json(), json!({ "error": "Invalid userId format" }), "{label}");
            // the legacy session of that very id gets nowhere either (only /api/auth migrates)
            if id == LEGACY {
                let reply =
                    refused(&w, request(route, &encoded, Some(json!(id))).auth(&legacy_session), 400, &label).await;
                assert_eq!(reply.json(), json!({ "error": "Invalid userId format" }), "{label} (legacy session)");
            }
        }
        // a body id of another JSON type (the readers have no body)
        if in_path(route) {
            continue;
        }
        for odd in [json!(5), json!(0), json!(false), json!(true), json!(["x"]), json!({ "a": 1 }), json!(1.5)] {
            let label = format!("{route}: body id {odd}");
            let reply = refused(&w, request(route, A, Some(odd)).auth(&alice), 400, &label).await;
            assert_eq!(reply.json(), json!({ "error": "Invalid userId format" }), "{label}");
        }
    }
}

#[tokio::test]
async fn a_valid_token_of_a_non_user_uid_is_refused_everywhere() {
    // Firebase accepts any uid; only anon-<uuid v4> ids are users.
    let w = world();
    let admin = w.login("admin");
    for route in ROUTES {
        refused(&w, request(route, "admin", Some(json!("admin"))).auth(&admin), 400, route).await;
        refused(&w, request(route, B, Some(json!(B))).auth(&admin), 403, route).await;
    }
}

#[tokio::test]
async fn path_tricks_do_not_reach_another_users_data() {
    let w = world();
    let alice = w.login(A);
    // dot segments and encoded slashes leave the route (404) or the id format (400)
    for (path, status) in [
        (format!("/api/favorites/{A}/../{B}"), 404),
        (format!("/api/favorites/{A}%2F..%2F{B}"), 400),
        (format!("/api/favorites/{B}%2F"), 400),
        (format!("/api/favorites/{B}%00"), 400),
        (format!("/api/fcm/preferences/{A}/../{B}"), 404),
        (format!("/api/fcm/preferences/{A}%2F..%2F{B}"), 400),
        ("/api/favorites/".to_string(), 404),
        ("/api/fcm/preferences/".to_string(), 404),
        ("/api/favorites".to_string(), 404),
    ] {
        refused(&w, Req::get(&path).auth(&alice), status, &path).await;
    }
    // B spelled with percent escapes is still B
    let escaped_b: String = B.bytes().map(|b| format!("%{b:02x}")).collect();
    for path in [
        format!("/api/favorites/{escaped_b}"),
        format!("/api/favorites/{B}/"),
        format!("/api/fcm/preferences/{escaped_b}"),
        format!("/api/fcm/preferences/{B}/"),
    ] {
        refused(&w, Req::get(&path).auth(&alice), 403, &path).await;
    }
    // ... and A spelled that way is A
    let escaped_a: String = A.bytes().map(|b| format!("%{b:02x}")).collect();
    let reply = w.send(Req::get(&format!("/api/favorites/{escaped_a}")).auth(&alice)).await;
    assert_eq!(reply.code(), 200);
    // trailing slash and POST on the favorites path of B
    let reply = refused(
        &w,
        Req::post(&format!("/api/favorites/{B}/")).auth(&alice).json(&json!({ "favoriteTimetables": [] })),
        403,
        "POST with slash",
    )
    .await;
    assert_eq!(reply.json()["error"], "userId does not match the signed-in user");
}

#[tokio::test]
async fn other_ways_to_name_a_user_are_ignored() {
    // A's token, B named in a query string, a cookie and the usual proxy / user headers: the caller is A.
    let w = world();
    let alice = w.login(A);
    let victim_before = w.doc(&format!("users/{B}"));
    for route in ROUTES {
        let mut req = request(route, A, if in_path(route) { None } else { Some(json!(A)) }).auth(&alice);
        for (name, value) in [
            ("x-user-id", B),
            ("x-uid", B),
            ("x-forwarded-user", B),
            ("x-forwarded-for", "127.0.0.1"),
            ("cookie", &format!("userId={B}; uid={B}")),
            ("x-http-method-override", "GET"),
        ] {
            req = req.h(name, value);
        }
        let reply = w.send(req).await;
        assert_eq!(reply.code(), 200, "{route}: {}", reply.text());
        assert_no_victim_data(&reply.text(), route);
    }
    // a query string never names the user
    let reply = w.send(Req::get(&format!("/api/favorites/{A}?userId={B}")).auth(&alice)).await;
    assert_eq!(reply.code(), 200);
    assert_no_victim_data(&reply.text(), "query");
    assert_eq!(w.doc(&format!("users/{B}")), victim_before, "the victim is untouched");
    // the documents written belong to A only
    let written: Vec<String> = w.dump().into_keys().filter(|p| p.starts_with("users/")).collect();
    for path in written {
        assert!(
            [format!("users/{A}"), format!("users/{B}"), format!("users/{C}"), format!("users/{LEGACY}")].contains(&path),
            "unexpected document {path}"
        );
    }
}

#[tokio::test]
async fn a_forged_content_type_does_not_move_the_user_to_the_body() {
    // The body of a non-JSON request is not parsed (Node: req.body undefined). A body routes then
    // fails with 500 in Node; whatever the port answers, nothing may be written.
    let w = world();
    let alice = w.login(A);
    for content_type in ["text/plain", "application/x-www-form-urlencoded", "application/vnd.api+json", "text/json", "application/jsonx"] {
        for route in ["subscribe", "unsubscribe", "update-preferences", "update-global-preferences", "post-favorites"] {
            let req = request(route, A, Some(json!(B))).auth(&alice);
            // `json()` set the JSON type; send the same bytes with the other type instead
            let body = json!({ "userId": B, "token": "attacker-token", "watchedTimetables": [], "notificationTypes": {}, "favoriteTimetables": [] });
            let path = if route == "post-favorites" { format!("/api/favorites/{A}") } else { format!("/api/fcm/{route}") };
            drop(req);
            let before = w.dump();
            let reply = w
                .send(Req::post(&path).auth(&alice).h("content-type", content_type).raw(body.to_string().as_bytes()))
                .await;
            assert!(reply.code() >= 400, "{route} {content_type}: {}", reply.text());
            assert_eq!(w.dump(), before, "{route} {content_type}");
            assert_no_victim_data(&reply.text(), route);
        }
    }
}

#[tokio::test]
async fn head_and_options_do_not_open_the_user_routes() {
    let w = world();
    let alice = w.login(A);
    for path in [format!("/api/favorites/{B}"), format!("/api/fcm/preferences/{B}")] {
        let reply = refused(&w, Req::new("HEAD", &path), 401, &path).await;
        assert!(reply.body.is_empty());
        refused(&w, Req::new("HEAD", &path).auth(&alice), 403, &path).await;
    }
    // other methods have no route: the 404 page, whoever asks
    for (method, path) in [
        ("PUT", format!("/api/favorites/{B}")),
        ("DELETE", format!("/api/favorites/{B}")),
        ("PATCH", format!("/api/favorites/{B}")),
        ("POST", format!("/api/fcm/preferences/{B}")),
        ("GET", "/api/fcm/subscribe".to_string()),
        ("PUT", "/api/fcm/unsubscribe".to_string()),
        ("DELETE", "/api/fcm/update-preferences".to_string()),
        ("GET", "/api/fcm/update-global-preferences".to_string()),
    ] {
        let reply = refused(&w, Req::new(method, &path).auth(&alice).json(&json!({ "userId": B })), 404, &path).await;
        assert_eq!(reply.text(), express_404(method, &path), "{method} {path}");
    }
    // a preflight is answered by CORS and never reaches the handler
    for path in [format!("/api/favorites/{B}"), "/api/fcm/subscribe".to_string()] {
        let reply = refused(&w, Req::options(&path).h("origin", "http://localhost:3000"), 204, &path).await;
        assert!(reply.body.is_empty());
    }
}

#[tokio::test]
async fn the_caller_can_use_every_route_on_their_own_id() {
    // the positive control of the matrix above
    let w = world();
    let alice = w.login(A);
    for route in ROUTES {
        let reply = w.send(request(route, A, Some(json!(A))).auth(&alice)).await;
        assert_eq!(reply.code(), 200, "{route}: {}", reply.text());
        assert_no_victim_data(&reply.text(), route);
    }
    assert_eq!(w.doc(&format!("users/{B}")), Some(victim_doc()));
    assert_eq!(w.doc(&format!("users/{C}")), Some(json!({ "tokens": ["c-token"], "notificationsEnabled": true })));
}

#[tokio::test]
async fn subscribing_never_takes_a_token_from_another_anon_user() {
    // routes.test.js: only orphaned 1.x documents lose the token; another anon-<uuid> document is never written
    let w = World::new(&[]);
    let other = "anon-3e0a9f4b-1d4a-4f6e-8c5b-4d5e6f708192";
    let orphan = "anonymous-1733211111111";
    w.seed(&format!("users/{orphan}"), json!({ "tokens": ["fcm-shared", "fcm-orphan-own"], "notificationsEnabled": true, "hasReminders": true }));
    w.seed(&format!("users/{other}"), json!({ "tokens": ["fcm-shared"], "notificationsEnabled": true, "lastUpdated": "2026-11-01T00:00:00.000Z" }));
    let other_before = w.doc(&format!("users/{other}"));
    let alice = w.login(C);
    let reply = w.send(Req::post("/api/fcm/subscribe").auth(&alice).json(&json!({ "userId": C, "token": "fcm-shared" }))).await;
    assert_eq!(reply.code(), 200, "{}", reply.text());
    assert_eq!(w.doc(&format!("users/{C}")).unwrap()["tokens"], json!(["fcm-shared"]));
    assert_eq!(w.doc(&format!("users/{orphan}")).unwrap()["tokens"], json!(["fcm-orphan-own"]), "only the shared token goes");
    assert_eq!(w.doc(&format!("users/{other}")), other_before, "another anon-<uuid> document is never written");
}

// --------------------------------------------------------------------------------------------
// behaviour: the store content of the Node server
// --------------------------------------------------------------------------------------------

async fn post_as(w: &World, who: &str, path: &str, body: Value) -> Reply {
    let auth = w.login(who);
    w.send(Req::post(path).auth(&auth).json(&body)).await
}

async fn get_as(w: &World, who: &str, path: &str) -> Reply {
    let auth = w.login(who);
    w.send(Req::get(path).auth(&auth)).await
}

fn json_map(text: &str) -> std::collections::BTreeMap<String, Value> {
    serde_json::from_str(text).expect("expected dump")
}

/// The sequence of requests and the answers of the Node server (routes.test.js app, NODE_ENV=production),
/// with the users documents it leaves behind (timestamps masked).
#[tokio::test]
async fn the_lifecycle_answers_and_stores_what_node_does() {
    let w = World::new(&[]);
    let u1 = uid(1);
    let p = |n: u32| format!("/api/fcm/preferences/{}", uid(n));
    let f = |n: u32| format!("/api/favorites/{}", uid(n));

    let check = |reply: &Reply, status: u16, body: Value, label: &str| {
        assert_eq!(reply.code(), status, "{label}: {}", reply.text());
        assert_eq!(reply.json(), body, "{label}");
    };
    let defaults = json!({ "watchedTimetables": [], "hasTokens": false, "notificationsEnabled": false, "notificationTypes": { "systemStatus": false } });
    check(&get_as(&w, &u1, &p(1)).await, 200, defaults.clone(), "preferences of a user without a document");
    check(&get_as(&w, &u1, &f(1)).await, 200, json!({ "favoriteTimetables": [] }), "favorites without a document");
    check(
        &post_as(&w, &u1, "/api/fcm/unsubscribe", json!({ "userId": u1 })).await,
        200,
        json!({ "success": true, "message": "No subscription to remove" }),
        "unsubscribe without a document",
    );
    assert!(w.doc(&format!("users/{u1}")).is_none(), "unsubscribe creates nothing");
    let saved = json!({ "success": true, "message": "Token saved successfully" });
    check(&post_as(&w, &u1, "/api/fcm/subscribe", json!({ "userId": u1, "token": "tok-1" })).await, 200, saved.clone(), "subscribe");
    check(
        &get_as(&w, &u1, &p(1)).await,
        200,
        json!({ "watchedTimetables": [], "hasTokens": true, "notificationsEnabled": true, "notificationTypes": { "systemStatus": false } }),
        "preferences after subscribe",
    );
    check(&post_as(&w, &u1, "/api/fcm/subscribe", json!({ "userId": u1, "token": "tok-2" })).await, 200, saved.clone(), "subscribe again");
    check(
        &post_as(&w, &u1, "/api/fcm/update-preferences", json!({ "userId": u1, "watchedTimetables": watched_list() })).await,
        200,
        json!({ "success": true, "message": "Preferences updated successfully" }),
        "update-preferences",
    );
    check(
        &post_as(&w, &u1, "/api/fcm/update-global-preferences", json!({ "userId": u1, "notificationTypes": { "systemStatus": true } })).await,
        200,
        json!({ "success": true, "message": "Global preferences updated successfully" }),
        "update-global-preferences",
    );
    check(
        &get_as(&w, &u1, &p(1)).await,
        200,
        json!({ "watchedTimetables": watched_list(), "hasTokens": true, "notificationsEnabled": true, "notificationTypes": { "systemStatus": true } }),
        "preferences after the updates",
    );
    check(
        &post_as(&w, &u1, &f(1), json!({ "favoriteTimetables": [{ "type": "Class", "id": "ZL", "extra": 1 }] })).await,
        200,
        json!({ "success": true }),
        "favorites",
    );
    check(&get_as(&w, &u1, &f(1)).await, 200, json!({ "favoriteTimetables": [{ "type": "Class", "id": "ZL", "extra": 1 }] }), "favorites back");
    let off = |left: u32| json!({ "success": true, "message": "Notifications disabled", "tokens": left });
    check(&post_as(&w, &u1, "/api/fcm/unsubscribe", json!({ "userId": u1, "token": "other" })).await, 200, off(1), "unsubscribe an unknown token");
    check(&post_as(&w, &u1, "/api/fcm/unsubscribe", json!({ "userId": u1, "token": "tok-2" })).await, 200, off(0), "unsubscribe the last token");
    check(
        &get_as(&w, &u1, &p(1)).await,
        200,
        json!({ "watchedTimetables": watched_list(), "hasTokens": false, "notificationsEnabled": false, "notificationTypes": { "systemStatus": true } }),
        "preferences after the last token went",
    );
    check(&post_as(&w, &u1, "/api/fcm/subscribe", json!({ "userId": u1, "token": "tok-3" })).await, 200, saved.clone(), "subscribe after unsubscribe");
    check(&post_as(&w, &u1, "/api/fcm/unsubscribe", json!({ "userId": u1 })).await, 200, off(0), "unsubscribe without a token");

    // new users created by each kind of write
    let (u2, u3, u4, u5) = (uid(2), uid(3), uid(4), uid(5));
    post_as(&w, &u2, "/api/fcm/update-global-preferences", json!({ "userId": u2, "notificationTypes": { "systemStatus": "yes" } })).await;
    check(&get_as(&w, &u2, &p(2)).await, 200, defaults.clone(), "systemStatus must be exactly true");
    post_as(&w, &u3, "/api/fcm/update-preferences", json!({ "userId": u3, "watchedTimetables": watched_list() })).await;
    post_as(&w, &u4, &f(4), json!({ "favoriteTimetables": [] })).await;
    check(&get_as(&w, &u4, &f(4)).await, 200, json!({ "favoriteTimetables": [] }), "empty favorites");
    post_as(&w, &u5, "/api/fcm/subscribe", json!({ "userId": u5, "token": "tok-5" })).await;
    post_as(&w, &u4, "/api/fcm/update-preferences", json!({ "userId": u4, "watchedTimetables": [] })).await;
    post_as(&w, &u5, "/api/fcm/update-global-preferences", json!({ "userId": u5, "notificationTypes": {} })).await;
    post_as(&w, &u5, &f(5), json!({ "favoriteTimetables": [{ "type": "Room", "id": "R" }] })).await;

    // a legacy and an anon document holding the token that user 6 subscribes with
    w.seed("users/anonymous-1733211111111", json!({ "tokens": ["shared", "own"], "notificationsEnabled": true }));
    w.seed(&format!("users/{}", uid(9)), json!({ "tokens": ["shared"], "notificationsEnabled": true }));
    let u6 = uid(6);
    check(&post_as(&w, &u6, "/api/fcm/subscribe", json!({ "userId": u6, "token": "shared" })).await, 200, saved, "subscribe with a shared token");

    let expected = json_map(
        r##"{
"users/anon-00000001-0000-4000-8000-000000000001":{"tokens":[],"notificationsEnabled":false,"preferences":{"watchedTimetables":[{"type":"Class","id":"ZL","name":"ZL","scheduleType":"Actual","groupFilters":["a"],"notificationTypes":{"reminders":{"next_lesson_room":true}}},{"type":"Teacher","id":"T1","scheduleType":"Next"},{"type":"Class","id":"ZL","scheduleType":"Permanent"},{"type":"Room","id":"R1","scheduleType":"Actual","notificationTypes":{"reminders":{"x":false}}}],"notificationTypes":{"systemStatus":true},"favoriteTimetables":[{"type":"Class","id":"ZL","extra":1}]},"watchedKeys":["Class_ZL_Actual","Teacher_T1_Next","Class_ZL_Permanent","Room_R1_Actual"],"hasReminders":true,"watchedTypes":["Class","Room","Teacher"],"createdAt":"<ts>","lastUpdated":"<ts>"},
"users/anon-00000002-0000-4000-8000-000000000002":{"tokens":[],"preferences":{"watchedTimetables":[],"notificationTypes":{"systemStatus":false}},"createdAt":"<ts>","lastUpdated":"<ts>"},
"users/anon-00000003-0000-4000-8000-000000000003":{"tokens":[],"preferences":{"watchedTimetables":[{"type":"Class","id":"ZL","name":"ZL","scheduleType":"Actual","groupFilters":["a"],"notificationTypes":{"reminders":{"next_lesson_room":true}}},{"type":"Teacher","id":"T1","scheduleType":"Next"},{"type":"Class","id":"ZL","scheduleType":"Permanent"},{"type":"Room","id":"R1","scheduleType":"Actual","notificationTypes":{"reminders":{"x":false}}}]},"watchedKeys":["Class_ZL_Actual","Teacher_T1_Next","Class_ZL_Permanent","Room_R1_Actual"],"hasReminders":true,"watchedTypes":["Class","Room","Teacher"],"createdAt":"<ts>","lastUpdated":"<ts>"},
"users/anon-00000004-0000-4000-8000-000000000004":{"tokens":[],"preferences":{"favoriteTimetables":[],"watchedTimetables":[]},"createdAt":"<ts>","lastUpdated":"<ts>","watchedKeys":[],"hasReminders":false,"watchedTypes":[]},
"users/anon-00000005-0000-4000-8000-000000000005":{"tokens":["tok-5"],"notificationsEnabled":true,"preferences":{"watchedTimetables":[],"notificationTypes":{"systemStatus":false},"favoriteTimetables":[{"type":"Room","id":"R"}]},"watchedKeys":[],"hasReminders":false,"watchedTypes":[],"createdAt":"<ts>","lastUpdated":"<ts>"},
"users/anonymous-1733211111111":{"tokens":["own"],"notificationsEnabled":true},
"users/anon-00000009-0000-4000-8000-000000000009":{"tokens":["shared"],"notificationsEnabled":true},
"users/anon-00000006-0000-4000-8000-000000000006":{"tokens":["shared"],"notificationsEnabled":true,"preferences":{"watchedTimetables":[]},"watchedKeys":[],"hasReminders":false,"watchedTypes":[],"createdAt":"<ts>","lastUpdated":"<ts>"}
}"##,
    );
    let actual: std::collections::BTreeMap<String, Value> = mask_dump(&w.dump())
        .into_iter()
        .filter(|(path, _)| path.starts_with("users/"))
        .collect();
    assert_eq!(actual, expected, "the users collection after the same requests as the Node run");
    // nothing but users: no stray documents
    assert!(w.dump().keys().all(|p| p.starts_with("users/")), "{:?}", w.dump().keys().collect::<Vec<_>>());
    // timestamps are the ISO strings of `new Date().toISOString()`
    let doc = w.doc(&format!("users/{u1}")).unwrap();
    assert_eq!(doc["lastUpdated"], "2026-12-17T20:00:00.000Z");
    assert_eq!(doc["createdAt"], "2026-12-17T20:00:00.000Z");
}

/// Texts and statuses of every validation error (from the Node run), always as the signed-in user.
#[tokio::test]
async fn validation_errors_have_the_texts_of_node() {
    let w = World::new(&[]);
    let a = A;
    let long = "x".repeat(4097);
    let cases: Vec<(&str, Value, &str)> = vec![
        ("/api/fcm/subscribe", json!({}), "userId and token are required"),
        ("/api/fcm/subscribe", json!({ "userId": a }), "userId and token are required"),
        ("/api/fcm/subscribe", json!({ "userId": a, "token": "" }), "userId and token are required"),
        ("/api/fcm/subscribe", json!({ "userId": a, "token": " " }), "token must be a non-empty string"),
        ("/api/fcm/subscribe", json!({ "userId": a, "token": 42 }), "token must be a non-empty string"),
        ("/api/fcm/subscribe", json!({ "userId": a, "token": long }), "token must be a non-empty string"),
        ("/api/fcm/subscribe", json!({ "token": "x" }), "userId and token are required"),
        ("/api/fcm/subscribe", json!({ "userId": null, "token": "x" }), "userId and token are required"),
        ("/api/fcm/subscribe", json!({ "userId": 5, "token": "x" }), "Invalid userId format"),
        ("/api/fcm/subscribe", json!({ "userId": false, "token": "x" }), "Invalid userId format"),
        ("/api/fcm/subscribe", json!({ "userId": 0, "token": "x" }), "Invalid userId format"),
        ("/api/fcm/subscribe", json!({ "userId": ["x"], "token": "x" }), "Invalid userId format"),
        ("/api/fcm/unsubscribe", json!({}), "userId is required"),
        ("/api/fcm/unsubscribe", json!({ "userId": "" }), "userId is required"),
        ("/api/fcm/unsubscribe", json!({ "userId": a, "token": "" }), "token must be a non-empty string"),
        ("/api/fcm/unsubscribe", json!({ "userId": a, "token": 5 }), "token must be a non-empty string"),
        ("/api/fcm/update-preferences", json!({}), "userId is required"),
        ("/api/fcm/update-preferences", json!({ "userId": a }), "watchedTimetables must be an array"),
        ("/api/fcm/update-preferences", json!({ "userId": a, "watchedTimetables": {} }), "watchedTimetables must be an array"),
        ("/api/fcm/update-preferences", json!({ "userId": a, "watchedTimetables": "x" }), "watchedTimetables must be an array"),
        (
            "/api/fcm/update-preferences",
            json!({ "userId": a, "watchedTimetables": [{ "type": "X", "id": "a", "scheduleType": "Actual" }] }),
            "Invalid watchedTimetables item type",
        ),
        (
            "/api/fcm/update-preferences",
            json!({ "userId": a, "watchedTimetables": [{ "type": "Class", "id": "ZL", "scheduleType": "Tomorrow" }] }),
            "Invalid watchedTimetables item scheduleType",
        ),
        (
            "/api/fcm/update-preferences",
            json!({ "userId": a, "watchedTimetables": [{ "type": "Class", "id": "", "scheduleType": "Actual" }] }),
            "Invalid watchedTimetables item id",
        ),
        (
            "/api/fcm/update-preferences",
            json!({ "userId": a, "watchedTimetables": [{ "type": "Class", "id": "a", "scheduleType": "Actual", "name": 5 }] }),
            "Invalid watchedTimetables item name",
        ),
        (
            "/api/fcm/update-preferences",
            json!({ "userId": a, "watchedTimetables": [{ "type": "Class", "id": "ZL", "scheduleType": "Actual", "groupFilters": "all" }] }),
            "Invalid watchedTimetables item groupFilters",
        ),
        (
            "/api/fcm/update-preferences",
            json!({ "userId": a, "watchedTimetables": [{ "type": "Class", "id": "a", "scheduleType": "Actual", "notificationTypes": [] }] }),
            "Invalid watchedTimetables item notificationTypes",
        ),
        (
            "/api/fcm/update-preferences",
            json!({ "userId": a, "watchedTimetables": [1] }),
            "Invalid watchedTimetables item",
        ),
        (
            "/api/fcm/update-preferences",
            json!({ "userId": a, "watchedTimetables": (0..201).map(|i| json!({ "type": "Class", "id": format!("C{i}"), "scheduleType": "Actual" })).collect::<Vec<_>>() }),
            "Too many watched timetables (max 200)",
        ),
        ("/api/fcm/update-global-preferences", json!({}), "userId is required"),
        ("/api/fcm/update-global-preferences", json!({ "userId": a }), "notificationTypes must be an object"),
        ("/api/fcm/update-global-preferences", json!({ "userId": a, "notificationTypes": null }), "notificationTypes must be an object"),
        ("/api/fcm/update-global-preferences", json!({ "userId": a, "notificationTypes": [] }), "notificationTypes must be an object"),
        ("/api/fcm/update-global-preferences", json!({ "userId": a, "notificationTypes": "x" }), "notificationTypes must be an object"),
    ];
    let favorites = format!("/api/favorites/{a}");
    let fav_cases: Vec<(Value, &str)> = vec![
        (json!({}), "favoriteTimetables must be an array"),
        (json!({ "favoriteTimetables": {} }), "favoriteTimetables must be an array"),
        (json!({ "favoriteTimetables": "x" }), "favoriteTimetables must be an array"),
        (json!({ "favoriteTimetables": [1] }), "Invalid favoriteTimetables item format"),
        (json!({ "favoriteTimetables": [{ "type": "Hacker", "id": "1" }] }), "Invalid favoriteTimetables item format"),
        (json!({ "favoriteTimetables": [{ "type": "Class", "id": "" }] }), "Invalid favoriteTimetables item format"),
        (json!({ "favoriteTimetables": [{ "type": "Class", "id": "x".repeat(65) }] }), "Invalid favoriteTimetables item format"),
        (
            json!({ "favoriteTimetables": (0..51).map(|i| json!({ "type": "Class", "id": format!("C{i}") })).collect::<Vec<_>>() }),
            "Too many favorites (max 50)",
        ),
    ];
    // writes are limited per user (60): use a fresh user per group to stay below it
    let mut sent = 0;
    for (path, body, expected) in cases {
        let who = uid(100 + sent / 40);
        let mut body = body;
        if body.get("userId") == Some(&json!(a)) {
            body["userId"] = json!(who);
        }
        let reply = post_as(&w, &who, path, body.clone()).await;
        sent += 1;
        assert_eq!(reply.code(), 400, "{path} {body}: {}", reply.text());
        assert_eq!(reply.json(), json!({ "error": expected }), "{path} {body}");
    }
    for (body, expected) in fav_cases {
        let reply = post_as(&w, a, &favorites, body.clone()).await;
        assert_eq!(reply.code(), 400, "{body}");
        assert_eq!(reply.json(), json!({ "error": expected }), "{body}");
    }
    assert!(w.dump().is_empty(), "no validation error stores anything: {:?}", w.dump().keys().collect::<Vec<_>>());
}

#[tokio::test]
async fn token_limits_and_the_single_token_rule() {
    let w = World::new(&[]);
    let who = uid(20);
    // 4096 characters are fine, 4097 are not (MAX_FCM_TOKEN_LENGTH)
    let max = "x".repeat(4096);
    assert_eq!(post_as(&w, &who, "/api/fcm/subscribe", json!({ "userId": who, "token": max })).await.code(), 200);
    assert_eq!(w.doc(&format!("users/{who}")).unwrap()["tokens"], json!([max.clone()]));
    assert_eq!(post_as(&w, &who, "/api/fcm/subscribe", json!({ "userId": who, "token": "y".repeat(4097) })).await.code(), 400);
    assert_eq!(w.doc(&format!("users/{who}")).unwrap()["tokens"], json!([max]), "the stored token stays");
    // four thousand astral characters are 8000 UTF-16 units: too long, as in JS
    let wide = "\u{1F600}".repeat(2049);
    assert_eq!(post_as(&w, &who, "/api/fcm/subscribe", json!({ "userId": who, "token": wide })).await.code(), 400);
    // every subscribe replaces the list: one token per user, not a growing list
    for n in 0..5 {
        assert_eq!(post_as(&w, &who, "/api/fcm/subscribe", json!({ "userId": who, "token": format!("t{n}") })).await.code(), 200);
        assert_eq!(w.doc(&format!("users/{who}")).unwrap()["tokens"], json!([format!("t{n}")]));
    }
    // unsubscribing the last token leaves an empty list and notificationsEnabled=false
    let reply = post_as(&w, &who, "/api/fcm/unsubscribe", json!({ "userId": who, "token": "t4" })).await;
    assert_eq!(reply.json(), json!({ "success": true, "message": "Notifications disabled", "tokens": 0 }));
    let doc = w.doc(&format!("users/{who}")).unwrap();
    assert_eq!(doc["tokens"], json!([]));
    assert_eq!(doc["notificationsEnabled"], json!(false));
}

/// routes.test.js "subscribe: token se nanečisto ověří u FCM": the Node route asks FCM for a dry run
/// of the token and answers 400 (storing nothing new) when FCM rejects it. The port's `Messaging` has
/// no dry run, so any token passes the format check (documented in routes/fcm.rs, not in PORTING.md).
#[tokio::test]
async fn subscribe_rejects_a_token_that_fcm_refuses() {
    let w = World::new(&[]);
    let who = uid(21);
    assert_eq!(post_as(&w, &who, "/api/fcm/subscribe", json!({ "userId": who, "token": "fcm-c" })).await.code(), 200);
    assert_eq!(w.pushes(), 0, "a dry run delivers nothing");
    w.ts.messaging.invalid.lock().unwrap().push("rejected-token".to_string());
    let before = w.dump();
    let reply = post_as(&w, &who, "/api/fcm/subscribe", json!({ "userId": who, "token": "rejected-token" })).await;
    assert_eq!(reply.code(), 400, "Node: FCM rejected the token -> {}", reply.text());
    assert_eq!(reply.json(), json!({ "error": "FCM rejected the token" }));
    assert_eq!(w.dump(), before, "the stored token stays");
}

#[tokio::test]
async fn subscribe_survives_a_failing_holder_lookup_and_stores_the_token() {
    // routes.test.js: when the query for the other holders of the token fails the token is stored anyway
    use async_trait::async_trait;
    use lepsi_rozvrh_server::error::{AppError, AppResult};
    use lepsi_rozvrh_server::state::TestState;
    use lepsi_rozvrh_server::store::{Doc, Precondition, Query, Store, Write};
    use std::sync::Arc;

    struct NoListStore(Arc<dyn Store>);
    #[async_trait]
    impl Store for NoListStore {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            self.0.get_doc(path).await
        }
        async fn list(&self, _collection: &str, _query: Query) -> AppResult<Vec<Doc>> {
            Err(AppError::Store("9 FAILED_PRECONDITION: index disabled (synthetic)".into()))
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.0.count(collection, query).await
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
            self.0.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.0.add(collection, data).await
        }
    }

    let mut ts = TestState::new(config(&NODE_TEST_ENV), evening());
    ts.state.store = Arc::new(NoListStore(ts.store.clone()));
    let w = World::from_state(ts, None);
    let who = uid(22);
    let reply = post_as(&w, &who, "/api/fcm/subscribe", json!({ "userId": who, "token": "fcm-c3" })).await;
    assert_eq!(reply.code(), 200, "{}", reply.text());
    assert_eq!(w.doc(&format!("users/{who}")).unwrap()["tokens"], json!(["fcm-c3"]));
}

#[tokio::test]
async fn a_store_failure_is_the_500_of_the_route() {
    use async_trait::async_trait;
    use lepsi_rozvrh_server::error::{AppError, AppResult};
    use lepsi_rozvrh_server::state::TestState;
    use lepsi_rozvrh_server::store::{Doc, Precondition, Query, Store, Write};
    use std::sync::Arc;

    struct Down;
    #[async_trait]
    impl Store for Down {
        async fn get_doc(&self, _: &str) -> AppResult<Option<Doc>> {
            Err(AppError::Store("UNAVAILABLE".into()))
        }
        async fn list(&self, _: &str, _: Query) -> AppResult<Vec<Doc>> {
            Err(AppError::Store("UNAVAILABLE".into()))
        }
        async fn count(&self, _: &str, _: Query) -> AppResult<usize> {
            Err(AppError::Store("UNAVAILABLE".into()))
        }
        async fn commit(&self, _: Vec<Write>, _: Vec<Precondition>) -> AppResult<bool> {
            Err(AppError::Store("UNAVAILABLE".into()))
        }
        async fn add(&self, _: &str, _: Value) -> AppResult<String> {
            Err(AppError::Store("UNAVAILABLE".into()))
        }
    }
    let mut ts = TestState::new(config(&NODE_TEST_ENV), evening());
    ts.state.store = Arc::new(Down);
    let w = World::from_state(ts, None);
    let who = uid(23);
    let expect: Vec<(String, Value, &str)> = vec![
        ("/api/fcm/subscribe".into(), json!({ "userId": who, "token": "t" }), "Failed to save token"),
        ("/api/fcm/unsubscribe".into(), json!({ "userId": who }), "Failed to remove token"),
        ("/api/fcm/update-preferences".into(), json!({ "userId": who, "watchedTimetables": [] }), "Failed to update preferences"),
        ("/api/fcm/update-global-preferences".into(), json!({ "userId": who, "notificationTypes": {} }), "Failed to update global preferences"),
        (format!("/api/favorites/{who}"), json!({ "favoriteTimetables": [] }), "Failed to save favorites"),
    ];
    for (path, body, message) in expect {
        let reply = post_as(&w, &who, &path, body).await;
        assert_eq!(reply.code(), 500, "{path}");
        assert_eq!(reply.json(), json!({ "error": message }), "{path}");
    }
    let reply = get_as(&w, &who, &format!("/api/fcm/preferences/{who}")).await;
    assert_eq!((reply.code(), reply.json()), (500, json!({ "error": "Failed to get preferences" })));
    let reply = get_as(&w, &who, &format!("/api/favorites/{who}")).await;
    assert_eq!((reply.code(), reply.json()), (500, json!({ "error": "Failed to get favorites" })));
}

#[tokio::test]
async fn preferences_follow_the_fallbacks_of_node() {
    // `notificationsEnabled ?? hasTokens`, `systemStatus ?? false`, `preferences || {}` on old documents
    let w = World::new(&[]);
    let (u1, u2, u3, u4) = (uid(31), uid(32), uid(33), uid(34));
    w.seed(&format!("users/{u1}"), json!({ "tokens": ["t"] }));
    w.seed(&format!("users/{u2}"), json!({ "tokens": [], "notificationsEnabled": true, "preferences": { "notificationTypes": { "systemStatus": true }, "watchedTimetables": [] } }));
    w.seed(&format!("users/{u3}"), json!({ "tokens": ["t"], "notificationsEnabled": false, "preferences": null }));
    w.seed(&format!("users/{u4}"), json!({}));
    let read = |u: String| {
        let w = &w;
        async move { get_as(w, &u, &format!("/api/fcm/preferences/{u}")).await.json() }
    };
    assert_eq!(
        read(u1.clone()).await,
        json!({ "watchedTimetables": [], "hasTokens": true, "notificationsEnabled": true, "notificationTypes": { "systemStatus": false } })
    );
    assert_eq!(
        read(u2).await,
        json!({ "watchedTimetables": [], "hasTokens": false, "notificationsEnabled": true, "notificationTypes": { "systemStatus": true } })
    );
    assert_eq!(
        read(u3).await,
        json!({ "watchedTimetables": [], "hasTokens": true, "notificationsEnabled": false, "notificationTypes": { "systemStatus": false } })
    );
    assert_eq!(
        read(u4).await,
        json!({ "watchedTimetables": [], "hasTokens": false, "notificationsEnabled": false, "notificationTypes": { "systemStatus": false } })
    );
    // favorites of a document without preferences / with a null list
    let u5 = uid(35);
    w.seed(&format!("users/{u5}"), json!({ "preferences": { "favoriteTimetables": null } }));
    assert_eq!(get_as(&w, &u5, &format!("/api/favorites/{u5}")).await.json(), json!({ "favoriteTimetables": [] }));
    assert_eq!(get_as(&w, &u1, &format!("/api/favorites/{u1}")).await.json(), json!({ "favoriteTimetables": [] }));
}

#[tokio::test]
async fn favorites_round_trip_and_limits() {
    let w = World::new(&[]);
    let who = uid(40);
    let path = format!("/api/favorites/{who}");
    // 50 entries with 64-character ids are the largest list
    let kinds = ["Class", "Teacher", "Room"];
    let fifty: Vec<Value> = (0..50).map(|i| json!({ "type": kinds[i % 3], "id": format!("{:0>64}", i) })).collect();
    assert_eq!(post_as(&w, &who, &path, json!({ "favoriteTimetables": fifty })).await.json(), json!({ "success": true }));
    assert_eq!(get_as(&w, &who, &path).await.json(), json!({ "favoriteTimetables": fifty }));
    let mut fifty_one = fifty.clone();
    fifty_one.push(json!({ "type": "Class", "id": "one more" }));
    assert_eq!(post_as(&w, &who, &path, json!({ "favoriteTimetables": fifty_one })).await.code(), 400);
    assert_eq!(get_as(&w, &who, &path).await.json(), json!({ "favoriteTimetables": fifty }), "the list stays");
    // the list is replaced as a whole, and an empty one clears it
    assert_eq!(post_as(&w, &who, &path, json!({ "favoriteTimetables": [{ "type": "Room", "id": "A102" }] })).await.code(), 200);
    assert_eq!(get_as(&w, &who, &path).await.json(), json!({ "favoriteTimetables": [{ "type": "Room", "id": "A102" }] }));
    assert_eq!(post_as(&w, &who, &path, json!({ "favoriteTimetables": [] })).await.code(), 200);
    assert_eq!(get_as(&w, &who, &path).await.json(), json!({ "favoriteTimetables": [] }));
    // a favorites write keeps the other fields of an existing document
    let doc = w.doc(&format!("users/{who}")).unwrap();
    assert_eq!(doc["tokens"], json!([]));
}

#[tokio::test]
async fn the_write_limit_is_per_user_and_counts_every_attempt_after_the_guard() {
    // routes.test.js: 60 writes per 10 minutes and uid, then 429 + Retry-After; reads and others unaffected
    let w = World::new(&[]);
    let (d, e) = (uid(50), uid(51));
    let a_d = w.login(&d);
    for i in 0..60 {
        let reply = w
            .send(Req::post("/api/fcm/update-global-preferences").auth(&a_d).json(&json!({ "userId": d, "notificationTypes": { "systemStatus": i % 2 == 0 } })))
            .await;
        assert_eq!(reply.code(), 200, "write {}", i + 1);
    }
    let limited = w
        .send(Req::post("/api/fcm/update-global-preferences").auth(&a_d).json(&json!({ "userId": d, "notificationTypes": { "systemStatus": true } })))
        .await;
    assert_eq!(limited.code(), 429);
    let retry: u64 = limited.header("retry-after").expect("Retry-After").parse().expect("seconds");
    assert!((1..=600).contains(&retry), "Retry-After {retry}");
    let body = limited.json();
    assert_eq!(body["error"], "Příliš mnoho změn nastavení upozornění, zkuste to později.");
    assert_eq!(body["retryAfterSec"], json!(retry));
    assert_eq!(body.as_object().unwrap().len(), 2);
    assert_eq!(limited.header("content-type"), Some("application/json; charset=utf-8"));
    let before = w.dump();
    for (path, body) in [
        ("/api/fcm/subscribe", json!({ "userId": d, "token": "fcm-d" })),
        ("/api/fcm/unsubscribe", json!({ "userId": d })),
        ("/api/fcm/update-preferences", json!({ "userId": d, "watchedTimetables": [] })),
        ("/api/fcm/update-global-preferences", json!({ "userId": d, "notificationTypes": {} })),
    ] {
        assert_eq!(w.send(Req::post(path).auth(&a_d).json(&body)).await.code(), 429, "{path}");
    }
    assert_eq!(w.dump(), before, "the refused writes stored nothing");
    assert_eq!(w.doc(&format!("users/{d}")).unwrap()["tokens"], json!([]), "the refused subscribe stored nothing");
    // reading is not limited, nor is the favorites route (it has no write limiter in Node)
    assert_eq!(get_as(&w, &d, &format!("/api/fcm/preferences/{d}")).await.code(), 200);
    assert_eq!(post_as(&w, &d, &format!("/api/favorites/{d}"), json!({ "favoriteTimetables": [] })).await.code(), 200);
    // another user, and a request of D that fails the guard, are not counted against D or limited
    assert_eq!(post_as(&w, &e, "/api/fcm/update-global-preferences", json!({ "userId": e, "notificationTypes": { "systemStatus": true } })).await.code(), 200);
    // the window is over after ten minutes
    w.ts.clock.set(evening() + chrono::Duration::seconds(601));
    assert_eq!(
        w.send(Req::post("/api/fcm/update-global-preferences").auth(&a_d).json(&json!({ "userId": d, "notificationTypes": {} }))).await.code(),
        200,
        "the lock ends after the window"
    );
}

#[tokio::test]
async fn the_write_limit_counts_validation_errors_but_not_refused_requests() {
    let w = World::new(&[]);
    let who = uid(52);
    let auth = w.login(&who);
    // 401 and 403 never reach the limiter, whatever their number
    for _ in 0..70 {
        assert_eq!(w.send(Req::post("/api/fcm/unsubscribe").json(&json!({ "userId": who }))).await.code(), 401);
        assert_eq!(w.send(Req::post("/api/fcm/unsubscribe").auth(&auth).json(&json!({ "userId": B }))).await.code(), 403);
        assert_eq!(w.send(Req::post("/api/fcm/unsubscribe").auth(&auth).json_text("{")).await.code(), 400);
    }
    // 400 validation errors are writes in Node (limitWrites runs before the handler)
    for i in 0..60 {
        let reply = w.send(Req::post("/api/fcm/unsubscribe").auth(&auth).json(&json!({}))).await;
        assert_eq!(reply.code(), 400, "attempt {}", i + 1);
    }
    let reply = w.send(Req::post("/api/fcm/unsubscribe").auth(&auth).json(&json!({}))).await;
    assert_eq!(reply.code(), 429, "the 61st attempt");
    // all four write routes share the one limiter
    assert_eq!(w.send(Req::post("/api/fcm/subscribe").auth(&auth).json(&json!({ "userId": who, "token": "t" }))).await.code(), 429);
}

#[tokio::test]
async fn the_new_user_limit_is_per_client_address_and_shared_by_favorites_and_fcm() {
    // routes.test.js: 60 new users documents per address and 10 minutes, whichever route creates them
    let w = World::new(&[("TRUST_PROXY", "1")]);
    let create = |n: u32, i: usize| -> (String, Value) {
        let who = uid(n);
        match i % 4 {
            0 => (format!("/api/favorites/{who}"), json!({ "favoriteTimetables": [{ "type": "Class", "id": "ZL" }] })),
            1 => ("/api/fcm/update-preferences".into(), json!({ "userId": who, "watchedTimetables": [] })),
            2 => ("/api/fcm/update-global-preferences".into(), json!({ "userId": who, "notificationTypes": { "systemStatus": true } })),
            _ => ("/api/fcm/subscribe".into(), json!({ "userId": who, "token": format!("fcm-{who}") })),
        }
    };
    let from = |ip: &'static str, n: u32, i: usize| {
        let w = &w;
        let (path, body) = create(n, i);
        let auth = w.login(&uid(n));
        async move { w.send(Req::post(&path).auth(&auth).h("x-real-ip", ip).json(&body)).await }
    };
    let ip = "198.51.100.20";
    for i in 0..60 {
        assert_eq!(from(ip, 1000 + i as u32, i).await.code(), 200, "new user {}", i + 1);
        assert!(w.doc(&format!("users/{}", uid(1000 + i as u32))).is_some());
    }
    for i in 0..4 {
        let n = 2000 + i as u32;
        let before = w.dump();
        let reply = from(ip, n, i).await;
        assert_eq!(reply.code(), 429, "{i}");
        let retry: u64 = reply.header("retry-after").unwrap().parse().unwrap();
        assert!((1..=600).contains(&retry));
        let body = reply.json();
        assert_eq!(body["error"], "Příliš mnoho nových uživatelů z této sítě, zkuste to později.");
        assert_eq!(body["retryAfterSec"], json!(retry));
        assert_eq!(w.dump(), before, "nothing is created");
        assert!(w.doc(&format!("users/{}", uid(n))).is_none());
    }
    assert_eq!(w.pushes(), 0);
    // an existing user of that network keeps writing
    for i in 0..4 {
        assert_eq!(from(ip, 1000, i).await.code(), 200, "existing user, route {i}");
    }
    // reading and writes that create nothing are not limited
    let fresh = uid(2100);
    let auth = w.login(&fresh);
    let hdr = |req: Req| req.auth(&auth).h("x-real-ip", ip);
    assert_eq!(w.send(hdr(Req::get(&format!("/api/fcm/preferences/{fresh}")))).await.code(), 200);
    assert_eq!(w.send(hdr(Req::get(&format!("/api/favorites/{fresh}")))).await.code(), 200);
    assert_eq!(w.send(hdr(Req::post("/api/fcm/unsubscribe")).json(&json!({ "userId": fresh }))).await.code(), 200);
    assert!(w.doc(&format!("users/{fresh}")).is_none());
    // another network is not affected
    assert_eq!(from("203.0.113.20", 2200, 0).await.code(), 200);
}

#[tokio::test]
async fn the_new_user_limit_counts_an_ipv6_network_by_its_64_bit_prefix() {
    let w = World::new(&[("TRUST_PROXY", "1")]);
    let create = |n: u32, ip: &'static str| {
        let w = &w;
        let who = uid(n);
        let auth = w.login(&who);
        async move {
            w.send(Req::post("/api/fcm/update-preferences").auth(&auth).h("x-real-ip", ip).json(&json!({ "userId": who, "watchedTimetables": [] })))
                .await
                .code()
        }
    };
    for i in 0..60 {
        assert_eq!(create(3000 + i, "2001:db8:aa:bb::1").await, 200);
    }
    assert_eq!(create(3100, "2001:db8:aa:bb:ffff:1:2:3").await, 429, "same /64");
    assert_eq!(create(3101, "2001:db8:aa:cc::1").await, 200, "other /64");
}

#[tokio::test]
async fn behind_cloudflare_every_visitor_has_a_limit_and_a_forged_header_off_cloudflare_does_not_help() {
    let w = World::new(&[("TRUST_PROXY", "cloudflare")]);
    let via = |n: u32, visitor: String, edge: &'static str| {
        let w = &w;
        let who = uid(n);
        let auth = w.login(&who);
        async move {
            w.send(
                Req::post("/api/fcm/update-preferences")
                    .auth(&auth)
                    .peer("127.0.0.1:50000") // nginx on this machine
                    .h("x-real-ip", edge)
                    .h("cf-connecting-ip", &visitor)
                    .h("x-forwarded-for", &format!("{visitor}, {edge}"))
                    .json(&json!({ "userId": who, "watchedTimetables": [] })),
            )
            .await
            .code()
        }
    };
    // 162.158.10.1 is a Cloudflare address
    let edge = "162.158.10.1";
    for i in 0..60 {
        assert_eq!(via(4000 + i, "198.51.100.40".into(), edge).await, 200, "new user {}", i + 1);
    }
    assert_eq!(via(4100, "198.51.100.40".into(), edge).await, 429, "the visitor reached the limit");
    assert_eq!(via(4101, "198.51.100.41".into(), edge).await, 200, "another visitor behind the same node");
    // straight to the server (not a Cloudflare address): the forged CF-Connecting-IP is ignored
    let direct = "203.0.113.50";
    for i in 0..60 {
        assert_eq!(via(4200 + i, format!("198.51.100.{}", 100 + (i % 100)), direct).await, 200);
    }
    assert_eq!(via(4300, "198.51.100.230".into(), direct).await, 429, "counted as 203.0.113.50");
}

#[tokio::test]
async fn new_users_per_ip_limit_comes_from_the_environment() {
    let w = World::new(&[("NEW_USERS_PER_IP_LIMIT", "3")]);
    let create = |n: u32| {
        let w = &w;
        let who = uid(n);
        let auth = w.login(&who);
        async move { w.send(Req::post(&format!("/api/favorites/{who}")).auth(&auth).json(&json!({ "favoriteTimetables": [] }))).await.code() }
    };
    for n in 0..3 {
        assert_eq!(create(5000 + n).await, 200);
    }
    assert_eq!(create(5100).await, 429);
    // a bad value gives the default of 60
    for bad in ["", "0", "-5", "2.5", "abc"] {
        let w = World::new(&[("NEW_USERS_PER_IP_LIMIT", bad)]);
        for n in 0..60 {
            let who = uid(6000 + n);
            let auth = w.login(&who);
            let code = w.send(Req::post(&format!("/api/favorites/{who}")).auth(&auth).json(&json!({ "favoriteTimetables": [] }))).await.code();
            assert_eq!(code, 200, "{bad:?} #{n}");
        }
        let who = uid(6100);
        let auth = w.login(&who);
        let code = w.send(Req::post(&format!("/api/favorites/{who}")).auth(&auth).json(&json!({ "favoriteTimetables": [] }))).await.code();
        assert_eq!(code, 429, "{bad:?}");
    }
}

#[tokio::test]
async fn the_node_test_flow_of_routes_test_js() {
    // the first tests of routes.test.js in their order, on one store
    let w = World::new(&[]);
    let (a, b) = (A, B);
    let sub = |who: &str, token: Value| json!({ "userId": who, "token": token });
    assert_eq!(w.send(Req::post("/api/fcm/subscribe").json(&sub(a, json!("fcm-a")))).await.code(), 401);
    let alice = w.login(a);
    assert_eq!(w.send(Req::post("/api/fcm/subscribe").auth(&alice).json(&sub(b, json!("fcm-a")))).await.code(), 403);
    assert!(w.doc(&format!("users/{b}")).is_none());
    assert_eq!(w.send(Req::post("/api/fcm/subscribe").auth(&alice).json(&sub(a, json!("fcm-a")))).await.code(), 200);
    assert_eq!(w.doc(&format!("users/{a}")).unwrap()["tokens"], json!(["fcm-a"]));
    assert_eq!(w.send(Req::post("/api/fcm/subscribe").auth(&alice).json(&sub(a, json!(42)))).await.code(), 400);
    assert_eq!(w.send(Req::post("/api/fcm/subscribe").auth(&alice).json(&sub(a, json!("x".repeat(5000))))).await.code(), 400);

    let bad = vec![
        json!("x"),
        json!([{ "type": "Hacker", "id": "ZL", "scheduleType": "Actual" }]),
        json!([{ "type": "Class", "id": "ZL", "scheduleType": "Tomorrow" }]),
        json!([{ "type": "Class", "id": "", "scheduleType": "Actual" }]),
        json!([{ "type": "Class", "id": "ZL", "scheduleType": "Actual", "groupFilters": "all" }]),
        Value::Array((0..201).map(|i| json!({ "type": "Class", "id": format!("C{i}"), "scheduleType": "Actual" })).collect()),
    ];
    for watched in bad {
        let reply = w.send(Req::post("/api/fcm/update-preferences").auth(&alice).json(&json!({ "userId": a, "watchedTimetables": watched }))).await;
        assert_eq!(reply.code(), 400, "{watched}");
    }
    let watched = json!([{ "type": "Class", "id": "ZL", "name": "ZL", "scheduleType": "Actual", "groupFilters": [],
        "notificationTypes": { "reminders": { "next_lesson_room": true } } }]);
    assert_eq!(w.send(Req::post("/api/fcm/update-preferences").auth(&alice).json(&json!({ "userId": a, "watchedTimetables": watched }))).await.code(), 200);
    let doc = w.doc(&format!("users/{a}")).unwrap();
    assert_eq!(doc["watchedKeys"], json!(["Class_ZL_Actual"]));
    assert_eq!(doc["hasReminders"], json!(true));
    assert_eq!(doc["watchedTypes"], json!(["Class"]), "index for the admin statistics");

    let prefs = format!("/api/fcm/preferences/{a}");
    assert_eq!(w.send(Req::get(&prefs)).await.code(), 401);
    assert_eq!(w.send(Req::get(&prefs).auth(&w.login(b))).await.code(), 403);
    let reply = w.send(Req::get(&prefs).auth(&alice)).await;
    assert_eq!(reply.json()["watchedTimetables"][0]["id"], "ZL");
    assert_eq!(w.send(Req::post("/api/fcm/unsubscribe").auth(&w.login(b)).json(&json!({ "userId": a }))).await.code(), 403);
    assert_eq!(w.send(Req::post("/api/fcm/unsubscribe").auth(&alice).json(&json!({ "userId": a }))).await.code(), 200);
    assert_eq!(w.doc(&format!("users/{a}")).unwrap()["tokens"], json!([]));
    assert_eq!(w.send(Req::post("/api/fcm/update-global-preferences").auth(&alice).json(&json!({ "userId": a, "notificationTypes": [] }))).await.code(), 400);
    assert_eq!(
        w.send(Req::post("/api/fcm/update-global-preferences").auth(&w.login(b)).json(&json!({ "userId": a, "notificationTypes": { "systemStatus": true } }))).await.code(),
        403
    );

    let fav = format!("/api/favorites/{a}");
    assert_eq!(w.send(Req::get(&fav)).await.code(), 401);
    assert_eq!(w.send(Req::post(&format!("/api/favorites/{b}")).auth(&alice).json(&json!({ "favoriteTimetables": [] }))).await.code(), 403);
    assert_eq!(w.send(Req::post(&fav).auth(&alice).json(&json!({ "favoriteTimetables": "x" }))).await.code(), 400);
    assert_eq!(w.send(Req::post(&fav).auth(&alice).json(&json!({ "favoriteTimetables": [{ "type": "Hacker", "id": "1" }] }))).await.code(), 400);
    let too_many: Vec<Value> = (0..51).map(|i| json!({ "type": "Class", "id": format!("C{i}") })).collect();
    assert_eq!(w.send(Req::post(&fav).auth(&alice).json(&json!({ "favoriteTimetables": too_many }))).await.code(), 400);
    let big = json!({ "favoriteTimetables": [{ "type": "Class", "id": "x".repeat(60 * 1024) }] });
    assert_eq!(w.send(Req::post(&fav).auth(&alice).json(&big)).await.code(), 413);
    assert_eq!(w.send(Req::post(&fav).auth(&alice).json(&json!({ "favoriteTimetables": [{ "type": "Room", "id": "A102" }] }))).await.code(), 200);
    let reply = w.send(Req::get(&fav).auth(&alice)).await;
    assert_eq!(reply.json()["favoriteTimetables"], json!([{ "type": "Room", "id": "A102" }]));
}

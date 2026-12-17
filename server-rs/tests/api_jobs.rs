//! The scheduler endpoints (`/api/cron/*`, `/api/fcm/process-changes`), `/api/status` and the
//! debug API on the whole application. The cron routes must run NOTHING before the secret is
//! checked; the debug API must be closed (the Express 404 page) unless every condition holds.
mod api_common;

use api_common::*;
use serde_json::{Value, json};

// --------------------------------------------------------------------------------------------
// scheduler endpoints: access control
// --------------------------------------------------------------------------------------------

const CRON_ROUTES: [(&str, &str); 5] = [
    ("GET", "/api/cron/prefetch"),
    ("GET", "/api/cron/lesson-reminders"),
    ("GET", "/api/cron/process-notifications"),
    ("GET", "/api/cron/cleanup"),
    ("POST", "/api/fcm/process-changes"),
];

fn cron_world(extra: &[(&str, &str)]) -> World {
    let w = World::new(extra);
    seed_watcher_and_change(&w);
    w
}

/// Sends the request and proves that nothing ran: the store is as before, no push, no custom token.
async fn nothing_runs(w: &World, req: Req, status: u16, label: &str) -> Reply {
    let before = w.dump();
    let reply = w.send(req).await;
    assert_eq!(reply.code(), status, "{label}: {}", reply.text());
    // give a wrongly started background job the chance to show itself
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    assert_eq!(w.dump(), before, "{label}: the store changed (a job ran)");
    assert_eq!(w.pushes(), 0, "{label}: a push was sent");
    reply
}

#[tokio::test]
async fn every_scheduler_route_refuses_a_missing_or_wrong_secret() {
    let w = cron_world(&[]);
    let user = w.login(A);
    let headers: Vec<(&str, String)> = vec![
        ("no header", String::new()),
        ("wrong", "Bearer wrong".into()),
        ("empty token", "Bearer ".into()),
        ("bare scheme", "Bearer".into()),
        ("basic", format!("Basic {SECRET}")),
        ("no scheme", SECRET.to_string()),
        ("prefix", "Bearer test-secre".into()),
        ("longer", "Bearer test-secret1".into()),
        ("upper case secret", "Bearer TEST-SECRET".into()),
        ("two words", format!("Bearer {SECRET} extra")),
        ("secret first", format!("{SECRET} Bearer")),
        ("a user's ID token", user.clone()),
        ("token of the victim uid", format!("Bearer valid:{B}")),
        ("null", "Bearer null".into()),
    ];
    for (method, path) in CRON_ROUTES {
        for (name, header) in &headers {
            let mut req = Req::new(method, path);
            if !header.is_empty() {
                req = req.auth(header);
            }
            let reply = nothing_runs(&w, req, 401, &format!("{method} {path}: {name}")).await;
            assert_eq!(reply.json(), json!({ "error": "Unauthorized" }), "{method} {path}: {name}");
            assert_eq!(reply.header("content-type"), Some("application/json; charset=utf-8"));
        }
        // the secret anywhere but the Authorization header does not count
        let sneaky = [
            Req::new(method, &format!("{path}?secret={SECRET}")),
            Req::new(method, &format!("{path}?CRON_SECRET={SECRET}&token={SECRET}")),
            Req::new(method, path).h("x-cron-secret", SECRET),
            Req::new(method, path).h("x-api-key", SECRET),
            Req::new(method, path).h("cookie", &format!("secret={SECRET}")),
            Req::new(method, path).h("proxy-authorization", &format!("Bearer {SECRET}")),
            Req::new(method, path).json(&json!({ "secret": SECRET, "CRON_SECRET": SECRET })),
            // forwarded from a trusted machine does not make a request the scheduler
            Req::new(method, path).local().h("x-forwarded-for", "127.0.0.1"),
            Req::new(method, path).local(),
        ];
        for (i, req) in sneaky.into_iter().enumerate() {
            nothing_runs(&w, req, 401, &format!("{method} {path}: sneaky {i}")).await;
        }
        // two Authorization headers: Node keeps the first, a wrong one first is refused
        let two = Req::new(method, path).auth("Bearer wrong").auth(&format!("Bearer {SECRET}"));
        nothing_runs(&w, two, 401, &format!("{method} {path}: wrong then right")).await;
    }
}

#[tokio::test]
async fn scheduler_routes_have_no_other_methods() {
    let w = cron_world(&[]);
    let secret = format!("Bearer {SECRET}");
    for (method, path) in [
        ("POST", "/api/cron/cleanup"),
        ("POST", "/api/cron/prefetch"),
        ("PUT", "/api/cron/lesson-reminders"),
        ("DELETE", "/api/cron/process-notifications"),
        ("GET", "/api/fcm/process-changes"),
        ("PUT", "/api/fcm/process-changes"),
        ("GET", "/api/cron/nope"),
        ("GET", "/api/cron"),
        ("GET", "/api/prefetch/status"),
        ("POST", "/api/prefetch/trigger"),
    ] {
        let reply = nothing_runs(&w, Req::new(method, path).auth(&secret), 404, &format!("{method} {path}")).await;
        assert_eq!(reply.text(), express_404(method, path));
    }
}

#[tokio::test]
async fn in_production_without_a_secret_the_scheduler_is_closed_with_503() {
    for env in [
        vec![("NODE_ENV", "production")],
        vec![("VERCEL", "1")],
        vec![("VERCEL", "true")],
        vec![("NODE_ENV", "production"), ("CRON_SECRET", "")],
    ] {
        let w = World::bare(&env, evening(), None);
        seed_watcher_and_change(&w);
        let user = w.login(A);
        for (method, path) in CRON_ROUTES {
            for header in [None, Some("Bearer anything"), Some(user.as_str()), Some("Bearer ")] {
                let mut req = Req::new(method, path);
                if let Some(h) = header {
                    req = req.auth(h);
                }
                let reply = nothing_runs(&w, req, 503, &format!("{env:?} {method} {path} {header:?}")).await;
                assert_eq!(reply.json(), json!({ "error": "Cron not configured" }));
            }
        }
    }
}

#[tokio::test]
async fn without_a_secret_outside_production_the_scheduler_is_open_like_in_node() {
    // dev only: Node warns and lets the request through
    for env in [vec![("NODE_ENV", "development")], vec![], vec![("NODE_ENV", "test"), ("CRON_SECRET", "")]] {
        let w = World::bare(&env, evening(), None);
        w.seed("runs/old", json!({ "job": "notify", "startedAt": "2020-01-01T00:00:00.000Z" }));
        let reply = w.send(Req::get("/api/cron/cleanup")).await;
        assert_eq!(reply.code(), 200, "{env:?}: {}", reply.text());
        assert!(w.doc("runs/old").is_none());
    }
}

#[tokio::test]
async fn the_secret_is_accepted_in_every_spelling_node_accepts() {
    let w = cron_world(&[]);
    for header in [
        format!("Bearer {SECRET}"),
        format!("bearer {SECRET}"),
        format!("BEARER   {SECRET}"),
        format!("Bearer\t{SECRET}"),
        format!("Bearer {SECRET}  "),
    ] {
        let reply = w.send(Req::get("/api/cron/cleanup").auth(&header)).await;
        assert_eq!(reply.code(), 200, "{header:?}: {}", reply.text());
    }
}

#[tokio::test]
async fn a_production_server_with_a_secret_still_checks_it() {
    let w = World::bare(&[("NODE_ENV", "production"), ("CRON_SECRET", SECRET)], evening(), None);
    seed_watcher_and_change(&w);
    nothing_runs(&w, Req::get("/api/cron/cleanup"), 401, "no header").await;
    nothing_runs(&w, Req::get("/api/cron/cleanup").bearer("nope"), 401, "wrong").await;
    let ok = w.send(Req::get("/api/cron/cleanup").bearer(SECRET)).await;
    assert_eq!(ok.code(), 200);
}

// --------------------------------------------------------------------------------------------
// scheduler endpoints: behaviour
// --------------------------------------------------------------------------------------------

fn mask_run(doc: &Value) -> Value {
    let mut doc = mask_ts(doc);
    if doc.get("durationMs").is_some() {
        doc["durationMs"] = json!(0);
    }
    doc
}

fn assert_times(body: &Value, now: &str) {
    assert_eq!(body["timestamp"], json!(now), "the real UTC instant, not Prague wall-clock time labelled Z");
    let prague = body["pragueTime"].as_str().expect("pragueTime");
    let re = regex::Regex::new(r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}$").unwrap();
    assert!(re.is_match(prague), "{prague}");
    assert_eq!(prague, "2026-12-17 21:00:00");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_changes_answers_at_once_and_sends_in_the_background() {
    let w = cron_world(&[]);
    let reply = w.send(Req::post("/api/fcm/process-changes").bearer(SECRET)).await;
    assert_eq!(reply.code(), 200);
    assert_eq!(reply.json(), json!({ "message": "Processing started in background", "status": "running" }));
    wait_for(|| w.doc("changes/c-http").is_some_and(|d| d["sent"] == json!(true) && d.get("sentToUsers").is_some())).await;
    let change = w.doc("changes/c-http").unwrap();
    assert_eq!(change["sentToUsers"], json!(1));
    assert_eq!(change["sentToDevices"], json!(1));
    assert!(change["sentAt"].is_string());
    assert_eq!(w.pushes(), 1);
    // an empty body and a JSON body are the same request
    let again = w.send(Req::post("/api/fcm/process-changes").bearer(SECRET).json(&json!({}))).await;
    assert_eq!(again.code(), 200);
    // it is no job of the `runs` collection (the HTTP trigger of Node records nothing)
    assert!(w.collection("runs").iter().all(|(id, _)| id == "old"), "{:?}", w.collection("runs"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_notifications_answers_when_done_and_records_the_run() {
    let w = cron_world(&[]);
    for path in ["/api/cron/process-notifications", "/api/cron/process-notifications/"] {
        let reply = w.send(Req::get(path).bearer(SECRET)).await;
        assert_eq!(reply.code(), 200, "{path}: {}", reply.text());
        let body = reply.json();
        assert_eq!(body["success"], json!(true));
        assert_eq!(body["processedCount"], json!(if path.ends_with('/') { 0 } else { 1 }));
        assert_eq!(body["sentCount"], json!(if path.ends_with('/') { 0 } else { 1 }));
        assert_times(&body, "2026-12-17T20:00:00.000Z");
        assert_eq!(body.as_object().unwrap().len(), 5);
    }
    let change = mask_ts(&w.doc("changes/c-http").unwrap());
    assert_eq!(change["sent"], json!(true));
    assert_eq!(change["sentAt"], json!("<ts>"));
    assert_eq!(w.pushes(), 1, "sent once, not twice");
    let runs: Vec<Value> = w.collection("runs").into_iter().filter(|(id, _)| id != "old").map(|(_, d)| mask_run(&d)).collect();
    let expected = json!({ "job": "notify", "trigger": "http", "startedAt": "<ts>", "finishedAt": "<ts>", "durationMs": 0,
        "status": "ok", "counts": { "processed": 1, "sent": 1 }, "error": null });
    assert_eq!(runs.len(), 2, "one record per call");
    assert!(runs.contains(&expected), "the run document of the Node app: {runs:?}");
    let mut empty = expected.clone();
    empty["counts"] = json!({ "processed": 0, "sent": 0 });
    assert!(runs.contains(&empty), "the second call found nothing: {runs:?}");
    assert_eq!(w.doc("system/health"), None, "only the prefetch job feeds the health document");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_deletes_old_runs_and_records_itself() {
    let w = cron_world(&[]);
    let reply = w.send(Req::get("/api/cron/cleanup").bearer(SECRET)).await;
    assert_eq!(reply.code(), 200, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["notificationsDeleted"], json!(0));
    assert_eq!(body["changesDeleted"], json!(0));
    assert_eq!(body["runsDeleted"], json!(1));
    assert_eq!(body["auditDeleted"], json!(0));
    assert_times(&body, "2026-12-17T20:00:00.000Z");
    assert_eq!(body.as_object().unwrap().len(), 7);
    assert!(w.doc("runs/old").is_none(), "the old run is gone");
    let runs: Vec<Value> = w.collection("runs").into_iter().map(|(_, d)| mask_run(&d)).collect();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0],
        json!({ "job": "cleanup", "trigger": "http", "startedAt": "<ts>", "finishedAt": "<ts>", "durationMs": 0, "status": "ok",
                "counts": { "notificationsDeleted": 0, "changesDeleted": 0, "runsDeleted": 1, "auditDeleted": 0 }, "error": null })
    );
    // the pending change was not touched by a cleanup
    assert_eq!(w.doc("changes/c-http").unwrap()["sent"], json!(false));
    assert_eq!(w.pushes(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lesson_reminders_answer_200_with_the_result_inside_the_budget() {
    let w = cron_world(&[]);
    let reply = w.send(Req::get("/api/cron/lesson-reminders").bearer(SECRET)).await;
    assert_eq!(reply.code(), 200, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["success"], json!(true));
    assert!(body["result"].is_object(), "{body}");
    assert_times(&body, "2026-12-17T20:00:00.000Z");
    let runs: Vec<Value> = w.collection("runs").into_iter().filter(|(id, _)| id != "old").map(|(_, d)| mask_run(&d)).collect();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["job"], "reminders");
    assert_eq!(runs[0]["trigger"], "http");
    assert_eq!(runs[0]["status"], "ok");
    for key in ["sent", "users", "skipped", "failed"] {
        assert!(runs[0]["counts"][key].is_number(), "counts.{key}: {}", runs[0]);
    }
}

/// A store whose every call takes `delay` while `slow` is set.
mod slow {
    use async_trait::async_trait;
    use lepsi_rozvrh_server::error::AppResult;
    use lepsi_rozvrh_server::store::{Doc, Precondition, Query, Store, Write};
    use serde_json::Value;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    pub struct SlowStore {
        pub inner: Arc<dyn Store>,
        pub slow: Arc<AtomicBool>,
        pub delay: Duration,
    }
    impl SlowStore {
        async fn wait(&self) {
            if self.slow.load(Ordering::SeqCst) {
                tokio::time::sleep(self.delay).await;
            }
        }
    }
    #[async_trait]
    impl Store for SlowStore {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            self.wait().await;
            self.inner.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
            self.wait().await;
            self.inner.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.wait().await;
            self.inner.count(collection, query).await
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
            self.wait().await;
            self.inner.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.wait().await;
            self.inner.add(collection, data).await
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lesson_reminders_over_the_budget_answer_202_and_finish_in_the_background() {
    use lepsi_rozvrh_server::state::TestState;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut ts = TestState::new(config(&[("CRON_SECRET", SECRET), ("NODE_ENV", "test"), ("REMINDER_HTTP_BUDGET_MS", "30")]), evening());
    let slow_flag = Arc::new(AtomicBool::new(false));
    ts.state.store = Arc::new(slow::SlowStore { inner: ts.store.clone(), slow: slow_flag.clone(), delay: std::time::Duration::from_millis(200) });
    let w = World::from_state(ts, None);
    slow_flag.store(true, Ordering::SeqCst);
    let reply = w.send(Req::get("/api/cron/lesson-reminders").bearer(SECRET)).await;
    assert_eq!(reply.code(), 202, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["pending"], json!(true));
    assert_times(&body, "2026-12-17T20:00:00.000Z");
    assert!(body.get("result").is_none());
    // the job goes on and records itself
    wait_for(|| w.collection("runs").iter().any(|(_, d)| d["job"] == "reminders")).await;
    let run = w.collection("runs").into_iter().map(|(_, d)| d).find(|d| d["job"] == "reminders").unwrap();
    assert_eq!(run["trigger"], "http");
    assert_eq!(run["status"], "ok");
    slow_flag.store(false, Ordering::SeqCst);
}

/// An `HttpFetch` that holds every request until released.
mod gate {
    use async_trait::async_trait;
    use lepsi_rozvrh_server::error::AppResult;
    use lepsi_rozvrh_server::ports::{FakeHttp, HttpFetch, HttpRequest, HttpResponse};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    pub struct GateHttp {
        pub inner: FakeHttp,
        pub gate: Arc<Semaphore>,
        pub entered: AtomicUsize,
    }
    #[async_trait]
    impl HttpFetch for GateHttp {
        async fn send(&self, request: HttpRequest) -> AppResult<HttpResponse> {
            self.entered.fetch_add(1, Ordering::SeqCst);
            let permit = self.gate.acquire().await.expect("semaphore");
            permit.forget();
            self.inner.send(request).await
        }
    }
}

fn prefetch_runs(w: &World) -> Vec<Value> {
    w.collection("runs").into_iter().map(|(_, d)| d).filter(|d| d["job"] == "prefetch").collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prefetch_starts_in_the_background_and_a_second_call_gets_409() {
    use lepsi_rozvrh_server::state::TestState;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    let _lock = PREFETCH_LOCK.lock().await;
    wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;

    let mut ts = TestState::new(
        config(&[("CRON_SECRET", SECRET), ("NODE_ENV", "test"), ("BAKALARI_USERNAME", "user"), ("BAKALARI_PASSWORD", "pass")]),
        evening(),
    );
    let held = Arc::new(gate::GateHttp { inner: lepsi_rozvrh_server::ports::FakeHttp::new(), gate: Arc::new(tokio::sync::Semaphore::new(0)), entered: Default::default() });
    ts.state.http = held.clone();
    let w = World::from_state(ts, None);

    let first = w.send(Req::get("/api/cron/prefetch").bearer(SECRET)).await;
    assert_eq!(first.code(), 200, "{}", first.text());
    let body = first.json();
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["message"], json!("Prefetch started"));
    assert_times(&body, "2026-12-17T20:00:00.000Z");
    assert_eq!(body.as_object().unwrap().len(), 4);
    wait_for(|| held.entered.load(Ordering::SeqCst) > 0).await;
    assert!(lepsi_rozvrh_server::cron::is_prefetch_running(), "the run holds the flag while it waits for Bakaláři");

    // the second call during the run: 409, nothing new started
    let entered = held.entered.load(Ordering::SeqCst);
    let before = w.dump();
    let second = w.send(Req::get("/api/cron/prefetch").bearer(SECRET)).await;
    assert_eq!(second.code(), 409, "used to answer \"Prefetch started\" although the run was skipped: {}", second.text());
    let skipped = second.json();
    assert_eq!(skipped["success"], json!(false));
    assert_eq!(skipped["skipped"], json!(true));
    assert_eq!(skipped["message"], json!("Prefetch already running"));
    assert_times(&skipped, "2026-12-17T20:00:00.000Z");
    assert_eq!(w.dump(), before);
    assert_eq!(held.entered.load(Ordering::SeqCst), entered, "no second run");
    // while it runs /api/status says so
    let status = w.send(Req::get("/api/status")).await;
    assert_eq!(status.json()["prefetchInProgress"], json!(true));

    held.gate.add_permits(10_000);
    wait_for(|| prefetch_runs(&w).len() == 1).await;
    wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;
    let run = &prefetch_runs(&w)[0];
    assert_eq!(run["trigger"], json!("http"));
    assert!(run["status"].is_string());
    assert!(w.doc("system/health").is_some(), "the health document is written by the run");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_on_vercel_without_waituntil_is_501_and_starts_nothing() {
    let _lock = PREFETCH_LOCK.lock().await;
    wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;
    for vercel in ["1", "true", "anything"] {
        let w = cron_world(&[("VERCEL", vercel)]);
        let before = w.dump();
        let reply = w.send(Req::get("/api/cron/prefetch").bearer(SECRET)).await;
        assert_eq!(reply.code(), 501, "VERCEL={vercel}: {}", reply.text());
        let body = reply.json();
        assert!(body["error"].as_str().unwrap().contains("prefetch.yml"), "{body}");
        assert_times(&body, "2026-12-17T20:00:00.000Z");
        assert_eq!(w.dump(), before, "nothing started");
        assert!(!lepsi_rozvrh_server::cron::is_prefetch_running());
        assert_eq!(w.send(Req::get("/api/cron/prefetch")).await.code(), 401, "still behind the secret");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_with_nothing_to_download_still_answers_200_and_records_the_failure() {
    let _lock = PREFETCH_LOCK.lock().await;
    wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;
    let w = cron_world(&[]);
    for path in ["/api/cron/prefetch", "/api/cron/prefetch/"] {
        let reply = w.send(Req::get(path).bearer(SECRET)).await;
        assert_eq!(reply.code(), 200, "{path}: {}", reply.text());
        assert_eq!(reply.json()["message"], "Prefetch started");
        let wanted = if path.ends_with('/') { 2 } else { 1 };
        wait_for(|| prefetch_runs(&w).len() == wanted).await;
        wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;
    }
    for run in prefetch_runs(&w) {
        assert_eq!(run["trigger"], "http");
        assert_ne!(run["status"], json!("ok"), "FakeHttp answers 404 to everything: {run}");
    }
}

// --------------------------------------------------------------------------------------------
// /api/status
// --------------------------------------------------------------------------------------------

fn health(now: chrono::DateTime<chrono::Utc>, minutes_ago: i64, status: &str, error: Option<&str>, failures: i64) -> Value {
    let at = (now - chrono::Duration::minutes(minutes_ago)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    json!({ "lastSuccessAt": at, "lastStatus": status, "lastError": error, "lastRunAt": at, "consecutiveFailures": failures })
}

#[tokio::test]
async fn status_bodies_codes_and_cache_control() {
    let _lock = PREFETCH_LOCK.lock().await;
    wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;
    let w = World::new(&[]);
    let now = evening();
    let cached = "public, max-age=0, s-maxage=30";

    // nothing recorded yet
    let reply = w.send(Req::get("/api/status")).await;
    assert_eq!(reply.code(), 200);
    assert_eq!(reply.header("cache-control"), Some(cached));
    assert_eq!(reply.header("content-type"), Some("application/json; charset=utf-8"));
    assert_eq!(
        reply.json(),
        json!({ "isHealthy": false, "lastSuccessAt": null, "dataAgeMin": null, "maxAgeMin": 720, "lastRunAt": null, "lastStatus": null,
                "consecutiveFailures": 0, "lastError": null, "error": "No successful prefetch recorded", "prefetchInProgress": false })
    );
    assert_eq!(w.send(Req::get("/api/status?strict=1")).await.code(), 503);

    // fresh data
    w.seed("system/health", health(now, 60, "ok", None, 0));
    let reply = w.send(Req::get("/api/status")).await;
    let at = (now - chrono::Duration::minutes(60)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    assert_eq!(
        reply.json(),
        json!({ "isHealthy": true, "lastSuccessAt": at, "dataAgeMin": 60, "maxAgeMin": 720, "lastRunAt": at, "lastStatus": "ok",
                "consecutiveFailures": 0, "lastError": null, "error": null, "prefetchInProgress": false })
    );
    assert_eq!(w.send(Req::get("/api/status?strict=1")).await.code(), 200);

    // stale data: 200 for the app, 503 for the monitors that ask for strict
    w.seed("system/health", health(now, 40 * 60, "network", Some("ETIMEDOUT"), 5));
    let stale = w.send(Req::get("/api/status")).await;
    assert_eq!(stale.code(), 200);
    let body = stale.json();
    assert_eq!(body["isHealthy"], json!(false));
    assert_eq!(body["dataAgeMin"], json!(2400));
    assert_eq!(body["lastError"], json!("ETIMEDOUT"));
    assert_eq!(body["error"], json!("ETIMEDOUT"));
    assert_eq!(body["consecutiveFailures"], json!(5));
    for (query, code) in [
        ("?strict=1", 503),
        ("?strict=true", 503),
        ("?strict=TRUE", 503),
        ("?strict=yes", 503),
        ("?strict=YES", 503),
        ("?strict=0", 200),
        ("?strict=", 200),
        ("?strict=no", 200),
        ("?strict=1&strict=0", 200),
        ("?other=1", 200),
        ("?strict", 200),
    ] {
        let reply = w.send(Req::get(&format!("/api/status{query}"))).await;
        assert_eq!(reply.code(), code, "{query}");
        assert_eq!(reply.header("cache-control"), Some(cached), "a stale answer is as true 30 s later: {query}");
    }
    // trailing slash and HEAD
    assert_eq!(w.send(Req::get("/api/status/")).await.code(), 200);
    let head = w.send(Req::new("HEAD", "/api/status")).await;
    assert_eq!(head.code(), 200);
    assert_eq!(head.header("content-type"), Some("application/json; charset=utf-8"));
    // the legacy document of the first deployments
    w.seed("system/health", Value::Null);
    w.ts.store.dump();
    let w2 = World::new(&[]);
    let legacy_at = (now - chrono::Duration::minutes(30)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    w2.seed("system/prefetchStatus", json!({ "isHealthy": true, "lastSuccess": legacy_at, "lastRun": legacy_at }));
    let reply = w2.send(Req::get("/api/status")).await;
    assert_eq!(
        reply.json(),
        json!({ "isHealthy": true, "lastSuccessAt": legacy_at, "dataAgeMin": 30, "maxAgeMin": 720, "lastRunAt": legacy_at, "lastStatus": null,
                "consecutiveFailures": 0, "lastError": null, "error": null, "prefetchInProgress": false })
    );
    // other methods
    for method in ["POST", "PUT", "DELETE"] {
        let reply = w.send(Req::new(method, "/api/status")).await;
        assert_eq!(reply.code(), 404);
        assert_eq!(reply.text(), express_404(method, "/api/status"));
    }
}

#[tokio::test]
async fn the_school_day_limit_is_120_minutes_and_12_hours_otherwise() {
    let _lock = PREFETCH_LOCK.lock().await;
    wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;
    // Wednesday 2026-11-04 (CET): 10:00 school day, 5:30 early, Saturday
    for (instant, limit) in [
        ("2026-11-04T09:00:00Z", 120),
        ("2026-11-04T04:30:00Z", 720),
        ("2026-11-04T17:00:00Z", 720),
        ("2026-11-07T09:00:00Z", 720),
    ] {
        let now = chrono::DateTime::parse_from_rfc3339(instant).unwrap().with_timezone(&chrono::Utc);
        let w = World::at(&[], now);
        w.seed("system/health", health(now, 130, "ok", None, 0));
        let body = w.send(Req::get("/api/status")).await.json();
        assert_eq!(body["maxAgeMin"], json!(limit), "{instant}");
        assert_eq!(body["isHealthy"], json!(130 <= limit), "{instant}");
    }
}

/// Counts every read of the store.
mod counting {
    use async_trait::async_trait;
    use lepsi_rozvrh_server::error::{AppError, AppResult};
    use lepsi_rozvrh_server::store::{Doc, Precondition, Query, Store, Write};
    use serde_json::Value;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    pub struct CountingStore {
        pub inner: Arc<dyn Store>,
        pub reads: Arc<AtomicUsize>,
        pub down: Arc<AtomicBool>,
    }
    impl CountingStore {
        fn read(&self) -> AppResult<()> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.down.load(Ordering::SeqCst) {
                return Err(AppError::Store("synthetic Firestore outage".into()));
            }
            Ok(())
        }
    }
    #[async_trait]
    impl Store for CountingStore {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            self.read()?;
            self.inner.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
            self.read()?;
            self.inner.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.read()?;
            self.inner.count(collection, query).await
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
            self.inner.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.inner.add(collection, data).await
        }
    }
}

fn counting_world(vars: &[(&str, &str)]) -> (World, std::sync::Arc<std::sync::atomic::AtomicUsize>, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use lepsi_rozvrh_server::state::TestState;
    use std::sync::Arc;
    let mut ts = TestState::new(config(vars), evening());
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    ts.state.store = Arc::new(counting::CountingStore { inner: ts.store.clone(), reads: reads.clone(), down: down.clone() });
    (World::from_state(ts, None), reads, down)
}

#[tokio::test]
async fn a_failing_store_is_500_or_503_and_never_cached() {
    use std::sync::atomic::Ordering;
    let _lock = PREFETCH_LOCK.lock().await;
    wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;
    let (w, _reads, down) = counting_world(&[("NODE_ENV", "test")]);
    down.store(true, Ordering::SeqCst);
    let plain = w.send(Req::get("/api/status")).await;
    assert_eq!(plain.code(), 500);
    assert_eq!(plain.json(), json!({ "isHealthy": false, "error": "Failed to get status" }));
    assert_eq!(plain.header("cache-control"), Some("no-store"));
    let strict = w.send(Req::get("/api/status?strict=1")).await;
    assert_eq!(strict.code(), 503);
    assert_eq!(strict.header("cache-control"), Some("no-store"));
    assert_eq!(strict.json(), json!({ "isHealthy": false, "error": "Failed to get status" }));
}

#[tokio::test]
async fn a_production_server_keeps_the_status_for_30_seconds_and_never_an_error() {
    use std::sync::atomic::Ordering;
    let _lock = PREFETCH_LOCK.lock().await;
    wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;
    let now = evening();
    let (w, reads, down) = counting_world(&[("NODE_ENV", "production"), ("CRON_SECRET", SECRET)]);
    w.seed("system/health", health(now, 5, "ok", None, 0));
    reads.store(0, Ordering::SeqCst);
    for _ in 0..5 {
        assert_eq!(w.send(Req::get("/api/status")).await.code(), 200);
    }
    let one_status = reads.load(Ordering::SeqCst);
    assert!(one_status > 0, "the status reads the store");
    // Node: 2 reads (health + legacy document) for five requests
    assert_eq!(one_status, 2, "one getStatus for five requests");
    // the HTTP code still follows ?strict=1 from the same cached answer
    w.seed("system/health", health(now, 13 * 60, "network", None, 1));
    assert_eq!(w.send(Req::get("/api/status?strict=1")).await.code(), 200, "the cached answer (at most 30 s old)");
    assert_eq!(reads.load(Ordering::SeqCst), one_status);
    // 31 s later it is read again
    w.ts.clock.set(now + chrono::Duration::seconds(31));
    let stale = w.send(Req::get("/api/status?strict=1")).await;
    assert_eq!(stale.code(), 503);
    assert_eq!(reads.load(Ordering::SeqCst), one_status * 2);
    // an error is never kept: the next request reads again
    w.ts.clock.set(now + chrono::Duration::seconds(100));
    down.store(true, Ordering::SeqCst);
    assert_eq!(w.send(Req::get("/api/status")).await.code(), 500);
    down.store(false, Ordering::SeqCst);
    assert_eq!(w.send(Req::get("/api/status")).await.code(), 200, "read again after the failure");
}

#[tokio::test]
async fn on_vercel_and_outside_production_every_status_request_reads() {
    use std::sync::atomic::Ordering;
    let _lock = PREFETCH_LOCK.lock().await;
    wait_for(|| !lepsi_rozvrh_server::cron::is_prefetch_running()).await;
    for vars in [vec![("NODE_ENV", "test")], vec![("VERCEL", "1")]] {
        let (w, reads, _down) = counting_world(&vars);
        w.send(Req::get("/api/status")).await;
        let one = reads.load(Ordering::SeqCst);
        w.send(Req::get("/api/status")).await;
        w.send(Req::get("/api/status")).await;
        assert_eq!(reads.load(Ordering::SeqCst), one * 3, "{vars:?}");
    }
}

// --------------------------------------------------------------------------------------------
// debug API
// --------------------------------------------------------------------------------------------

fn debug_world(extra: &[(&str, &str)]) -> World {
    let w = World::bare(&[("NODE_ENV", "test"), ("DEBUG", "true")], noon(), None);
    let _ = extra;
    seed_debug(&w);
    w
}

fn seed_debug(w: &World) {
    w.seed(
        &format!("users/{A}"),
        json!({ "tokens": ["fcm-victim"], "notificationsEnabled": true, "createdAt": "c", "lastUpdated": "l",
                "preferences": { "watchedTimetables": [{ "type": "Class", "id": "C2A", "scheduleType": "Actual", "name": "2.A" }] },
                "watchedKeys": ["Class_C2A_Actual"], "watchedTypes": ["Class"], "hasReminders": false }),
    );
    w.seed("users/anon-2", json!({ "tokens": [] }));
    w.seed("changes/c1", json!({ "sent": false, "timetable": { "type": "Class", "id": "X" }, "changes": [] }));
    w.seed("changes/c2", json!({ "sent": true, "timetable": { "type": "Class", "id": "X" }, "changes": [] }));
    w.seed("notifications/n1", json!({}));
    seed_migrations(w);
}

/// Every endpoint of the debug API: (method, path, whether it needs a JSON body).
const DEBUG_ROUTES: [(&str, &str); 9] = [
    ("GET", "/api/debug/status"),
    ("GET", "/api/debug/users"),
    ("GET", "/api/debug/pending-changes"),
    ("POST", "/api/debug/test-notification-all"),
    ("POST", "/api/debug/simulate-change"),
    ("DELETE", "/api/debug/clear-changes"),
    ("GET", "/api/debug/lesson-reminder-status"),
    ("POST", "/api/debug/test-lesson-reminder"),
    ("DELETE", "/api/debug/clear-lesson-notifications?date=2026-11-04"),
];

/// A debug request as the developer's browser/curl would send it, before the condition under test is spoiled.
fn debug_req(method: &str, path: &str) -> Req {
    let req = Req::new(method, path).local();
    if method == "GET" { req } else { req.json(&json!({ "timetableType": "Class", "timetableId": "C2A" })) }
}

async fn assert_closed(w: &World, req: Req, method: &str, path: &str, label: &str) {
    let before = w.dump();
    let reply = w.send(req).await;
    assert_eq!(reply.code(), 404, "{label}: {method} {path}: {}", reply.text());
    let text = reply.text();
    let route_path = path.split('?').next().unwrap();
    assert_eq!(text, express_404(method, route_path), "{label}: {method} {path} answers like a path that does not exist");
    assert!(!text.contains("fcm-victim") && !text.to_lowercase().contains("debug mode"), "{label}: {text}");
    assert_eq!(w.dump(), before, "{label}: {method} {path} changed the store");
    assert_eq!(w.pushes(), 0, "{label}: {method} {path} sent a push");
}

#[tokio::test]
async fn debug_is_closed_unless_debug_is_exactly_true() {
    for value in [None, Some("false"), Some("TRUE"), Some("True"), Some("1"), Some(" true"), Some("true "), Some("yes"), Some("")] {
        let vars: Vec<(&str, &str)> = match value {
            Some(v) => vec![("NODE_ENV", "test"), ("DEBUG", v)],
            None => vec![("NODE_ENV", "test")],
        };
        let w = World::bare(&vars, noon(), None);
        seed_debug(&w);
        for (method, path) in DEBUG_ROUTES {
            assert_closed(&w, debug_req(method, path), method, path, &format!("DEBUG={value:?}")).await;
        }
    }
}

#[tokio::test]
async fn debug_is_closed_in_production_and_on_vercel() {
    for env in [
        vec![("NODE_ENV", "production")],
        vec![("VERCEL", "1")],
        vec![("VERCEL", "true")],
        vec![("NODE_ENV", "production"), ("VERCEL", "1")],
    ] {
        let mut vars = vec![("DEBUG", "true")];
        vars.extend(env.iter().copied());
        let w = World::bare(&vars, noon(), None);
        seed_debug(&w);
        for (method, path) in DEBUG_ROUTES {
            assert_closed(&w, debug_req(method, path), method, path, &format!("{env:?}")).await;
        }
    }
    // an environment that is not production is open: NODE_ENV=development, or VERCEL=0 which is no Vercel value
    for env in [vec![("NODE_ENV", "development")], vec![("NODE_ENV", "test")], vec![]] {
        let mut vars = vec![("DEBUG", "true")];
        vars.extend(env.iter().copied());
        let w = World::bare(&vars, noon(), None);
        assert_eq!(w.send(Req::get("/api/debug/status").local()).await.code(), 200, "{env:?}");
    }
}

#[tokio::test]
async fn debug_only_answers_requests_from_a_loopback_socket() {
    let w = debug_world(&[]);
    for addr in ["127.0.0.1:50000", "[::1]:50000", "[::ffff:127.0.0.1]:50000"] {
        let reply = w.send(Req::get("/api/debug/status").h("host", "localhost:3000").peer(addr)).await;
        assert_eq!(reply.code(), 200, "{addr}");
    }
    for addr in ["192.168.1.20:50000", "10.0.0.5:50000", "[::ffff:192.168.1.20]:50000", "[fe80::1]:50000", "172.17.0.1:50000", "203.0.113.9:50000", "0.0.0.0:50000", "[::]:50000"] {
        for (method, path) in DEBUG_ROUTES {
            let mut req = Req::new(method, path).h("host", "localhost:3000").peer(addr);
            if method != "GET" {
                req = req.json(&json!({}));
            }
            assert_closed(&w, req, method, path, addr).await;
        }
    }
    // no socket address at all (Node: `remoteAddress` undefined) is closed too
    for (method, path) in DEBUG_ROUTES {
        let mut req = Req::new(method, path).h("host", "localhost:3000").no_peer();
        if method != "GET" {
            req = req.json(&json!({}));
        }
        assert_closed(&w, req, method, path, "no peer").await;
    }
    // a forged forwarding header cannot open it for a foreign socket
    let forged = Req::get("/api/debug/users").h("host", "localhost:3000").peer("192.168.1.20:50000").h("x-forwarded-for", "127.0.0.1").h("x-real-ip", "127.0.0.1");
    assert_closed(&w, forged, "GET", "/api/debug/users", "forged x-forwarded-for").await;
}

#[tokio::test]
async fn debug_only_answers_a_host_of_this_machine() {
    let w = debug_world(&[]);
    for host in ["localhost", "localhost:3000", "127.0.0.1", "127.0.0.1:3000", "[::1]", "[::1]:3000", "LOCALHOST:3000", "localhost:80"] {
        let reply = w.send(Req::get("/api/debug/status").peer("127.0.0.1:50000").h("host", host)).await;
        assert_eq!(reply.code(), 200, "{host}");
    }
    for host in [
        "abcd-1234.ngrok-free.app",
        "rebind.attacker.example:3000",
        "localhost.attacker.example",
        "127.0.0.1.nip.io",
        "localhost:3000@evil",
        "192.168.1.20:3000",
        "[::1].evil",
        "",
        "localhost:",
        "localhost:123456",
        "localhost:3000:1",
        "evil.example",
        "rozvrhy.baratslab.eu",
    ] {
        let req = Req::get("/api/debug/users").peer("127.0.0.1:50000").h("host", host);
        assert_closed(&w, req, "GET", "/api/debug/users", &format!("Host {host:?}")).await;
    }
    // no Host header at all
    assert_closed(&w, Req::get("/api/debug/users").peer("127.0.0.1:50000"), "GET", "/api/debug/users", "no Host").await;
}

#[tokio::test]
async fn debug_is_closed_behind_a_tunnel_or_proxy() {
    let w = debug_world(&[]);
    for header in ["forwarded", "x-forwarded-for", "x-forwarded-host", "x-real-ip", "via", "cf-connecting-ip", "X-Forwarded-For", "Via"] {
        for value in ["198.51.100.9", "", "127.0.0.1"] {
            for (method, path) in DEBUG_ROUTES {
                let mut req = Req::new(method, path).local().h(header, value);
                if method != "GET" {
                    req = req.json(&json!({}));
                }
                assert_closed(&w, req, method, path, &format!("{header}: {value:?}")).await;
            }
        }
    }
    // a tunnel that rewrites Host to localhost still shows its headers
    let tunnel = Req::get("/api/debug/users").local().h("x-forwarded-host", "abcd-1234.ngrok-free.app").h("x-forwarded-for", "198.51.100.9");
    assert_closed(&w, tunnel, "GET", "/api/debug/users", "tunnel").await;
}

#[tokio::test]
async fn debug_is_closed_for_a_foreign_origin_or_fetch_site() {
    let w = debug_world(&[]);
    for origin in ["http://localhost:3000", "http://127.0.0.1:3000", "http://[::1]:3000", "https://localhost", "http://LOCALHOST:3000", "http://localhost"] {
        let reply = w.send(Req::get("/api/debug/status").local().h("origin", origin)).await;
        assert_eq!(reply.code(), 200, "{origin}");
    }
    for origin in [
        "https://evil.example",
        "null",
        "http://localhost.evil.example",
        "http://127.0.0.1.nip.io:3000",
        "file://",
        "http://localhost:3000/x",
        "",
        "ftp://localhost",
        "http://localhost:3000?x",
    ] {
        for (method, path) in DEBUG_ROUTES {
            let mut req = Req::new(method, path).local().h("origin", origin);
            if method != "GET" {
                req = req.json(&json!({}));
            }
            assert_closed(&w, req, method, path, &format!("Origin {origin:?}")).await;
        }
    }
    // two Origin headers: Node joins them with ", ", which matches nothing
    let two = Req::get("/api/debug/users").local().h("origin", "http://localhost:3000").h("origin", "http://localhost:3000");
    assert_closed(&w, two, "GET", "/api/debug/users", "two Origin headers").await;
    for site in ["same-origin", "none"] {
        assert_eq!(w.send(Req::get("/api/debug/status").local().h("sec-fetch-site", site)).await.code(), 200, "{site}");
    }
    for site in ["cross-site", "same-site", "bogus", "", "Same-Origin"] {
        let req = Req::get("/api/debug/users").local().h("sec-fetch-site", site);
        assert_closed(&w, req, "GET", "/api/debug/users", &format!("Sec-Fetch-Site {site:?}")).await;
    }
    // a foreign page's JSON POST is closed as well (it would need a preflight, the gate does not rely on it)
    let post = Req::post("/api/debug/simulate-change").local().h("origin", "https://evil.example").json(&json!({}));
    assert_closed(&w, post, "POST", "/api/debug/simulate-change", "foreign JSON POST").await;
}

#[tokio::test]
async fn debug_changes_need_a_json_body_a_foreign_page_cannot_send() {
    let w = debug_world(&[]);
    let change = r#"{"timetableType":"Class","timetableId":"C2A","scheduleType":"Actual","timetableName":"CSRF"}"#;
    // "simple" requests a foreign page can send without a preflight
    let simple = [
        ("text/plain", change),
        ("application/x-www-form-urlencoded", "timetableType=Class&timetableId=C2A"),
        ("multipart/form-data; boundary=x", "--x\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nb\r\n--x--\r\n"),
        ("application/jsonx", change),
        ("application/vnd.api+json", change),
        ("text/json", change),
    ];
    for (content_type, body) in simple {
        for path in ["/api/debug/simulate-change", "/api/debug/test-notification-all", "/api/debug/test-lesson-reminder"] {
            let req = Req::post(path).local().h("content-type", content_type).raw(body.as_bytes());
            assert_closed(&w, req, "POST", path, content_type).await;
        }
    }
    assert_closed(&w, Req::post("/api/debug/test-notification-all").local(), "POST", "/api/debug/test-notification-all", "no body, no type").await;
    for path in ["/api/debug/clear-changes", "/api/debug/clear-lesson-notifications?date=2026-11-04"] {
        assert_closed(&w, Req::delete(path).local(), "DELETE", path, "DELETE without JSON").await;
    }
    // sending reminders by a plain GET (an <img> on a foreign page) does not exist
    assert_closed(&w, Req::get("/api/debug/test-lesson-reminder?dryRun=1").local(), "GET", "/api/debug/test-lesson-reminder?dryRun=1", "GET reminder").await;
    // JSON types that are accepted
    for content_type in ["application/json", "application/json; charset=utf-8", "APPLICATION/JSON", "application/json ;x=1"] {
        let req = Req::post("/api/debug/test-lesson-reminder").local().h("content-type", content_type).raw(br#"{"dryRun":true}"#);
        assert_eq!(w.send(req).await.code(), 200, "{content_type}");
    }
}

#[tokio::test]
async fn unknown_debug_paths_and_methods_are_the_same_404_open_or_closed() {
    let open = debug_world(&[]);
    let closed = World::bare(&[("NODE_ENV", "test")], noon(), None);
    for (method, path) in [
        ("GET", "/api/debug/nope"),
        ("GET", "/api/debug"),
        ("GET", "/api/debug/"),
        ("PUT", "/api/debug/status"),
        ("POST", "/api/debug/status"),
        ("GET", "/api/debug/test-notification-all"),
        ("DELETE", "/api/debug/users"),
    ] {
        let mut a = Req::new(method, path).local();
        let mut b = Req::new(method, path).local();
        if method != "GET" {
            a = a.json(&json!({}));
            b = b.json(&json!({}));
        }
        let (ra, rb) = (open.send(a).await, closed.send(b).await);
        assert_eq!(ra.code(), 404, "{method} {path}");
        assert_eq!(rb.code(), 404, "{method} {path}");
        assert_eq!(ra.text(), express_404(method, path));
        assert_eq!(ra.text(), rb.text(), "open and closed answer alike for {method} {path}");
    }
}

#[tokio::test]
async fn debug_endpoints_answer_like_node_when_open() {
    let w = debug_world(&[]);
    let get = |path: &str| {
        let req = Req::get(path).local();
        async move { req }
    };
    // status, with and without a trailing slash, and HEAD
    for path in ["/api/debug/status", "/api/debug/status/"] {
        let reply = w.send(get(path).await).await;
        assert_eq!(reply.code(), 200);
        assert_eq!(reply.json(), json!({ "debugMode": true, "message": "Debug mode is enabled" }));
        assert_eq!(reply.header("content-type"), Some("application/json; charset=utf-8"));
    }
    let head = w.send(Req::new("HEAD", "/api/debug/status").local()).await;
    assert_eq!(head.code(), 200);

    // the users with their tokens (this is why the gate matters)
    let users = w.send(get("/api/debug/users").await).await;
    assert_eq!(
        users.json(),
        json!({ "count": 2, "users": [
            { "userId": A, "tokenCount": 1, "tokens": ["fcm-victim"],
              "watchedTimetables": [{ "type": "Class", "id": "C2A", "scheduleType": "Actual", "name": "2.A" }],
              "createdAt": "c", "lastUpdated": "l" },
            { "userId": "anon-2", "tokenCount": 0, "tokens": [], "watchedTimetables": [] }
        ] })
    );
    let pending = w.send(get("/api/debug/pending-changes").await).await;
    assert_eq!(pending.json(), json!({ "count": 1, "changes": [{ "id": "c1", "sent": false, "timetable": { "type": "Class", "id": "X" }, "changes": [] }] }));

    // a push to every token
    let all = w.send(debug_req("POST", "/api/debug/test-notification-all")).await;
    assert_eq!(all.code(), 200, "{}", all.text());
    let body = all.json();
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["message"], json!("Test notification sent to 1/1 devices"));
    assert_eq!(body["result"]["successCount"], json!(1));
    assert_eq!(body["result"]["failureCount"], json!(0));
    assert_eq!(w.pushes(), 1);
    let sent = w.ts.messaging.sent.lock().unwrap()[0].to_string();
    assert!(sent.contains("fcm-victim") && sent.contains("Testovací notifikace (všichni)") && sent.contains("test_broadcast"), "{sent}");

    // the simulated change: stored, processed, sent to the watcher
    w.ts.messaging.sent.lock().unwrap().clear();
    let sim = w
        .send(Req::post("/api/debug/simulate-change").local().json(&json!({ "timetableType": "Class", "timetableId": "C2A", "scheduleType": "Actual", "timetableName": "T" })))
        .await;
    assert_eq!(sim.code(), 200, "{}", sim.text());
    let body = sim.json();
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["message"], json!("Simulated notification sent"));
    assert_eq!(body["notificationResult"], json!({ "processedCount": 2, "sentCount": 1 }));
    let change_id = body["changeId"].as_str().expect("changeId").to_string();
    let bare_id = change_id.rsplit('/').next().unwrap().to_string();
    let change = &body["change"];
    assert_eq!(change["timetable"], json!({ "type": "Class", "id": "C2A", "name": "🧪 SIMULACE - T", "scheduleType": "Actual" }));
    assert_eq!(change["sent"], json!(false));
    assert_eq!(change["timestamp"], json!("2026-12-17T12:00:00.000Z"));
    let kinds: Vec<&str> = change["changes"].as_array().unwrap().iter().map(|c| c["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["lesson_removed", "substitution", "room_change"]);
    assert_eq!(change["changes"][0]["description"], json!("🧪 SIMULACE: Odpadla hodina: Tělesná výchova"));
    assert_eq!(change["changes"][1]["change"], json!({ "field": "teacher", "oldValue": "Novotný", "newValue": "Procházková", "type": "substitution" }));
    assert_eq!(w.pushes(), 1);
    let stored = w.doc(&format!("changes/{bare_id}")).expect("the fake change is stored");
    assert_eq!(stored["sent"], json!(true), "processed right away");
    assert_eq!(w.send(get("/api/debug/pending-changes").await).await.json(), json!({ "count": 0, "changes": [] }));

    // defaults, and a single room change
    let sim = w.send(Req::post("/api/debug/simulate-change").local().json(&json!({ "changeType": "room_change" }))).await.json();
    assert_eq!(sim["change"]["timetable"], json!({ "type": "Class", "id": "TEST", "name": "🧪 SIMULACE - Testovací třída", "scheduleType": "Actual" }));
    assert_eq!(sim["change"]["changes"].as_array().unwrap().len(), 1);
    assert_eq!(sim["change"]["changes"][0]["description"], json!("🧪 SIMULACE: Změna místnosti: Matematika - 08 → 11"));
    assert_eq!(sim["notificationResult"], json!({ "processedCount": 1, "sentCount": 0 }));
    let sim = w.send(Req::post("/api/debug/simulate-change").local().json(&json!({}))).await.json();
    assert_eq!(sim["change"]["changes"].as_array().unwrap().len(), 3);

    // reminder status and test run with a mock time
    let status = w.send(get("/api/debug/lesson-reminder-status?time=2026-11-04T09:00:00Z").await).await;
    let expected: Value = serde_json::from_str(include_str!("api_common/lesson_status_t0900.json")).unwrap();
    assert_eq!(without_time(status.json()), without_time(expected), "lesson-reminder-status at 10:00");
    let status = w.send(get("/api/debug/lesson-reminder-status?time=2026-11-04T06:55:00Z").await).await;
    let expected: Value = serde_json::from_str(include_str!("api_common/lesson_status_t0755.json")).unwrap();
    assert_eq!(without_time(status.json()), without_time(expected), "lesson-reminder-status at 07:55");
    let status = w.send(get("/api/debug/lesson-reminder-status?time=2026-11-07T09:00:00Z").await).await;
    let expected: Value = serde_json::from_str(include_str!("api_common/lesson_status_weekend.json")).unwrap();
    assert_eq!(without_time(status.json()), without_time(expected), "lesson-reminder-status on Saturday");
    let now = w.send(get("/api/debug/lesson-reminder-status").await).await.json();
    assert_eq!(now["mockTime"], Value::Null);
    assert_eq!(now["pragueTime"]["formatted"], json!("2026-12-17 13:00:00"));

    let dry = w
        .send(Req::post("/api/debug/test-lesson-reminder").local().json(&json!({ "time": "2026-11-04T09:00:00Z", "dryRun": true })))
        .await;
    assert_eq!(dry.json(), json!({ "success": true, "mockTime": "2026-11-04T09:00:00.000Z", "result": { "sent": 0, "reason": "no_lessons_in_window" } }));
    for bad in [json!({ "time": 5 }), json!({ "time": "abc" }), json!({ "time": true })] {
        let reply = w.send(Req::post("/api/debug/test-lesson-reminder").local().json(&bad)).await;
        assert_eq!(reply.code(), 400, "{bad}");
        assert_eq!(reply.json(), json!({ "error": "Invalid time format. Use YYYY-MM-DDTHH:mm:ss or HH:mm" }));
    }

    // clearing
    let reply = w.send(Req::delete("/api/debug/clear-lesson-notifications").local().json(&json!({}))).await;
    assert_eq!(reply.code(), 400);
    assert_eq!(reply.json(), json!({ "error": "Date parameter required (format: YYYY-MM-DD)" }));
    let reply = w.send(Req::delete("/api/debug/clear-lesson-notifications?date=2026-11-04").local().json(&json!({}))).await;
    assert_eq!(reply.json(), json!({ "success": true, "message": "Cleared 0 notification records for date 2026-11-04", "deleted": 0 }));
    let count = w.collection("changes").len();
    assert!(count >= 5, "{count}");
    let reply = w.send(Req::delete("/api/debug/clear-changes").local().json(&json!({}))).await;
    assert_eq!(reply.json(), json!({ "success": true, "message": format!("Deleted {count} change document(s)") }));
    assert!(w.collection("changes").is_empty());
    assert_eq!(w.send(get("/api/debug/pending-changes").await).await.json(), json!({ "count": 0, "changes": [] }));
}

#[tokio::test]
async fn test_notification_all_without_tokens_is_400() {
    let w = World::bare(&[("NODE_ENV", "test"), ("DEBUG", "true")], noon(), None);
    w.seed("users/anon-2", json!({ "tokens": [] }));
    let reply = w.send(debug_req("POST", "/api/debug/test-notification-all")).await;
    assert_eq!(reply.code(), 400);
    assert_eq!(reply.json(), json!({ "error": "No users with FCM tokens found" }));
    assert_eq!(w.pushes(), 0);
}

/// Node answers with `changeRef.id`, the bare document id; Rust passes on the path returned by `Store::add`.
#[tokio::test]
async fn simulate_change_answers_with_the_bare_document_id() {
    let w = debug_world(&[]);
    let body = w.send(Req::post("/api/debug/simulate-change").local().json(&json!({}))).await.json();
    let id = body["changeId"].as_str().expect("changeId");
    assert!(!id.contains('/'), "changeId is {id:?}, Node sends only the id");
    assert!(w.doc(&format!("changes/{id}")).is_some());
}

fn without_time(mut v: Value) -> Value {
    v["pragueTime"].as_object_mut().unwrap().remove("time");
    v
}

/// Node: `pragueTime.time` is `Date.prototype.toISOString()` (UTC, milliseconds, `Z`); Rust prints the Prague offset.
#[tokio::test]
async fn lesson_reminder_status_prints_the_instant_as_a_js_iso_string() {
    let w = debug_world(&[]);
    let body = w.send(Req::get("/api/debug/lesson-reminder-status?time=2026-11-04T09:00:00Z").local()).await.json();
    assert_eq!(body["pragueTime"]["time"], json!("2026-11-04T09:00:00.000Z"));
}

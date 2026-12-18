//! The import pipeline of STORAGE.md ("Moving the data"): `FirestoreRest` (against a fake
//! Firestore that speaks the REST API, no network at all) -> `store_copy::copy_collections` ->
//! `SqliteStore`; and the application running on what was imported.
#![recursion_limit = "512"]
mod api_common;
mod sqlite_common;

use api_common::*;
use async_trait::async_trait;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::firestore_rest::{FirestoreRest, to_fields};
use lepsi_rozvrh_server::ports::{FakeAccessTokens, HttpFetch, HttpRequest, HttpResponse};
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::store::{MemoryStore, Query, Store};
use lepsi_rozvrh_server::store_copy::{COLLECTIONS, copy_collections};
use serde_json::{Value, json};
use sqlite_common::*;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

const PROJECT: &str = "demo-project";
const BASE: &str = "https://fs.test/v1";

/// A Firestore that answers `runQuery` from its collections and records every request.
/// Anything that is not a read is remembered in `writes`.
struct FakeFirestore {
    /// collection -> (document id, REST `fields`)
    collections: Mutex<BTreeMap<String, Vec<(String, Value)>>>,
    requests: Mutex<Vec<(String, String)>>,
    /// collection -> an HTTP failure for its query
    http_failures: Mutex<HashMap<String, u16>>,
    /// collection -> after this many documents the stream carries an error entry
    stream_failures: Mutex<HashMap<String, usize>>,
}

impl FakeFirestore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            collections: Mutex::new(BTreeMap::new()),
            requests: Mutex::new(Vec::new()),
            http_failures: Mutex::new(HashMap::new()),
            stream_failures: Mutex::new(HashMap::new()),
        })
    }
    fn put_fields(&self, path: &str, fields: Value) {
        let (collection, id) = path.rsplit_once('/').expect("path");
        self.collections.lock().unwrap().entry(collection.to_string()).or_default().push((id.to_string(), fields));
    }
    /// A document given as the plain JSON of the Rust stores.
    fn put(&self, path: &str, data: &Value) {
        self.put_fields(path, to_fields(data));
    }
    fn requests(&self) -> Vec<(String, String)> {
        self.requests.lock().unwrap().clone()
    }
    /// Requests that are not a `runQuery` / `runAggregationQuery` (or a plain GET).
    fn writes(&self) -> Vec<(String, String)> {
        self.requests().into_iter().filter(|(m, u)| !(m == "GET" || (m == "POST" && (u.ends_with(":runQuery") || u.ends_with(":runAggregationQuery"))))).collect()
    }
    fn queries(&self) -> Vec<String> {
        self.requests().into_iter().filter(|(_, u)| u.ends_with(":runQuery")).map(|(_, u)| u).collect()
    }
    fn store(self: &Arc<Self>) -> FirestoreRest {
        let tokens = Arc::new(FakeAccessTokens { token: "tok".into(), project: PROJECT.into() });
        FirestoreRest::with_base_url(self.clone(), tokens, BASE)
    }
}

fn reply(status: u16, body: &Value) -> AppResult<HttpResponse> {
    Ok(HttpResponse { status, headers: HashMap::new(), body: body.to_string() })
}

#[async_trait]
impl HttpFetch for FakeFirestore {
    async fn send(&self, request: HttpRequest) -> AppResult<HttpResponse> {
        self.requests.lock().unwrap().push((request.method.clone(), request.url.clone()));
        if request.method != "POST" || !request.url.ends_with(":runQuery") {
            return reply(404, &json!({ "error": { "code": 404, "status": "NOT_FOUND", "message": "fake" } }));
        }
        let body: Value = serde_json::from_str(request.body.as_deref().expect("a query body")).expect("JSON");
        let collection = body["structuredQuery"]["from"][0]["collectionId"].as_str().expect("collectionId").to_string();
        assert!(body["structuredQuery"].get("limit").is_none(), "the import asks for every document, not a page: {body}");
        if let Some(status) = self.http_failures.lock().unwrap().get(&collection) {
            return reply(*status, &json!({ "error": { "code": status, "status": "INTERNAL", "message": format!("failure of {collection}") } }));
        }
        let docs = self.collections.lock().unwrap().get(&collection).cloned().unwrap_or_default();
        let fail_after = self.stream_failures.lock().unwrap().get(&collection).copied();
        let mut rows: Vec<Value> = Vec::new();
        for (n, (id, fields)) in docs.iter().enumerate() {
            if fail_after == Some(n) {
                rows.push(json!({ "error": { "code": 14, "status": "UNAVAILABLE", "message": "stream broke" } }));
                break;
            }
            rows.push(json!({ "document": {
                "name": format!("projects/{PROJECT}/databases/(default)/documents/{collection}/{id}"),
                "fields": fields, "createTime": "2026-01-01T00:00:00Z", "updateTime": "2026-01-02T00:00:00Z" },
                "readTime": "2026-12-17T00:00:00Z" }));
        }
        if rows.is_empty() {
            rows.push(json!({ "readTime": "2026-12-17T00:00:00Z" }));
        }
        reply(200, &Value::Array(rows))
    }
}

fn all_collections() -> Vec<String> {
    COLLECTIONS.iter().map(|c| c.to_string()).collect()
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn fresh_sqlite(dir: &std::path::Path) -> Arc<SqliteStore> {
    Arc::new(SqliteStore::open(&dir.join("imported.db")).expect("open"))
}

/// What `FirestoreRest::list` returns for every collection, as path -> data.
async fn read_all(source: &dyn Store) -> BTreeMap<String, Value> {
    dump_store(source).await
}

// ------------------------------------------------------------------------------------------
// every value type
// ------------------------------------------------------------------------------------------

fn typed_user_fields() -> Value {
    let huge = "ž".repeat(60_000);
    json!({
        "string": { "stringValue": "Žluťoučký kůň úpěl ďábelské ódy" },
        "empty": { "stringValue": "" },
        "emoji": { "stringValue": "😀 \u{1F9D1}\u{200D}\u{1F3EB} 日本語 עברית" },
        "control": { "stringValue": "a\u{0}b\nc\td\"e\\f'g" },
        "sql": { "stringValue": "x'); DROP TABLE docs;--" },
        "huge": { "stringValue": huge },
        "int": { "integerValue": "42" },
        "negative": { "integerValue": "-7" },
        "zero": { "integerValue": "0" },
        "i64max": { "integerValue": "9223372036854775807" },
        "i64min": { "integerValue": "-9223372036854775808" },
        "beyondF64": { "integerValue": "9007199254740993" },
        "double": { "doubleValue": 2.5 },
        "wholeDouble": { "doubleValue": 2.0 },
        "tiny": { "doubleValue": 1e-300 },
        "large": { "doubleValue": 1.7976931348623157e308 },
        "negativeZero": { "doubleValue": -0.0 },
        "third": { "doubleValue": 0.1 },
        "yes": { "booleanValue": true },
        "no": { "booleanValue": false },
        "nothing": { "nullValue": null },
        "stamp": { "timestampValue": "2026-12-17T10:00:00Z" },
        "stampMillis": { "timestampValue": "2026-12-17T10:00:00.123Z" },
        "stampNanos": { "timestampValue": "2026-12-17T10:00:00.123456789Z" },
        "array": { "arrayValue": { "values": [
            { "integerValue": "1" }, { "stringValue": "x" }, { "nullValue": null }, { "doubleValue": 1.5 },
            { "booleanValue": false }, { "timestampValue": "2026-01-01T00:00:00Z" },
            { "arrayValue": { "values": [ { "arrayValue": {} }, { "mapValue": {} } ] } },
            { "mapValue": { "fields": { "k": { "arrayValue": { "values": [ { "integerValue": "9" } ] } } } } }
        ] } },
        "emptyArray": { "arrayValue": {} },
        "emptyArrayValues": { "arrayValue": { "values": [] } },
        "emptyMap": { "mapValue": {} },
        "emptyMapFields": { "mapValue": { "fields": {} } },
        "nested": { "mapValue": { "fields": {
            "level1": { "mapValue": { "fields": { "level2": { "mapValue": { "fields": { "level3": { "stringValue": "deep" } } } } } } },
            "list": { "arrayValue": { "values": [ { "mapValue": { "fields": { "type": { "stringValue": "Class" }, "id": { "stringValue": "4A" } } } } ] } }
        } } },
        "key with space": { "stringValue": "1" },
        "key.with.dots": { "stringValue": "2" },
        "key\"quote": { "stringValue": "3" },
        "$dollar": { "stringValue": "4" },
        "klíč-č": { "stringValue": "5" },
        "$timestamp": { "stringValue": "user data that looks like the encoding of a timestamp" },
        "mapNamedTimestamp": { "mapValue": { "fields": { "$timestamp": { "integerValue": "5" } } } }
    })
}

#[tokio::test]
async fn every_firestore_value_type_arrives_in_sqlite_equal_to_what_the_rest_store_returned() {
    let fake = FakeFirestore::new();
    fake.put_fields("users/types", typed_user_fields());
    fake.put_fields("users/žluťoučký-id_1.x", json!({ "tokens": { "arrayValue": { "values": [ { "stringValue": "t" } ] } } }));
    fake.put_fields("users/empty-document", json!({}));
    let source = fake.store();
    let dir = tempfile::tempdir().unwrap();
    let target = fresh_sqlite(dir.path());

    let read = source.list("users", Query::new()).await.unwrap();
    assert_eq!(read.len(), 3);
    let report = copy_collections(&source, target.as_ref(), &all_collections(), false).await.unwrap();
    assert_eq!(report.collections[0].collection, "users");
    assert_eq!((report.collections[0].read, report.collections[0].written), (3, 3));

    for doc in &read {
        let stored = target.get_doc(&doc.path).await.unwrap().unwrap_or_else(|| panic!("{} is missing", doc.path));
        assert_eq!(stored.data, doc.data, "{}", doc.path);
        assert_eq!(stored.id, doc.id);
    }
    // the same bytes as through a memory store
    let memory = MemoryStore::new();
    copy_collections(&source, &memory, &all_collections(), false).await.unwrap();
    assert_eq!(read_all(target.as_ref()).await, memory.dump().into_iter().collect::<BTreeMap<_, _>>());

    // and the types are what Firestore said, not what a JSON round trip makes of them
    let data = target.get("users/types").await.unwrap().unwrap();
    assert_eq!(data["int"].as_i64(), Some(42));
    assert!(data["int"].is_i64(), "an integer stays an integer");
    assert_eq!(data["i64max"].as_i64(), Some(i64::MAX));
    assert_eq!(data["i64min"].as_i64(), Some(i64::MIN));
    assert_eq!(data["beyondF64"].as_i64(), Some(9_007_199_254_740_993), "no trip through f64");
    assert!(data["wholeDouble"].is_f64(), "2.0 stays a double: {}", data["wholeDouble"]);
    assert_eq!(data["wholeDouble"].as_f64(), Some(2.0));
    assert_eq!(data["tiny"].as_f64(), Some(1e-300));
    assert_eq!(data["large"].as_f64(), Some(1.797_693_134_862_315_7e308));
    assert_eq!(data["third"].as_f64(), Some(0.1));
    assert_eq!(data["nothing"], Value::Null);
    assert!(data.as_object().unwrap().contains_key("nothing"), "null is a value, not a missing field");
    assert_eq!(data["control"], json!("a\u{0}b\nc\td\"e\\f'g"));
    assert_eq!(data["huge"].as_str().unwrap().chars().count(), 60_000);
    assert_eq!(data["sql"], json!("x'); DROP TABLE docs;--"));
    assert_eq!(data["emptyMap"], json!({}));
    assert_eq!(data["emptyArray"], json!([]));
    assert!(data["stamp"].get("$timestamp").is_some(), "a timestamp is stored as {{\"$timestamp\": ...}}: {}", data["stamp"]);
    assert_eq!(data["key.with.dots"], json!("2"));
    assert_eq!(data["klíč-č"], json!("5"));
    assert_eq!(target.count("users", Query::new()).await.unwrap(), 3);
    assert!(target.get("users/žluťoučký-id_1.x").await.unwrap().is_some());
    assert_eq!(target.get("users/empty-document").await.unwrap(), Some(json!({})));
}

#[tokio::test]
async fn a_second_import_of_the_same_data_changes_nothing_and_an_import_replaces_documents_of_the_same_path() {
    let fake = FakeFirestore::new();
    fake.put_fields("users/types", typed_user_fields());
    fake.put("users/anon-1", &json!({ "tokens": ["a"], "n": 1 }));
    let source = fake.store();
    let dir = tempfile::tempdir().unwrap();
    let target = fresh_sqlite(dir.path());
    target.set("users/anon-1", json!({ "tokens": ["old"], "onlyHere": true })).await.unwrap();
    target.set("users/extra", json!({ "keep": true })).await.unwrap();

    copy_collections(&source, target.as_ref(), &all_collections(), false).await.unwrap();
    let first = read_all(target.as_ref()).await;
    assert_eq!(first["users/anon-1"], json!({ "tokens": ["a"], "n": 1 }), "replaced, not merged");
    assert_eq!(first["users/extra"], json!({ "keep": true }), "documents of other paths stay");
    copy_collections(&source, target.as_ref(), &all_collections(), false).await.unwrap();
    assert_eq!(read_all(target.as_ref()).await, first, "the same import twice");
}

// ------------------------------------------------------------------------------------------
// size
// ------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_large_collection_arrives_whole() {
    let fake = FakeFirestore::new();
    for i in 0..1_700 {
        fake.put(&format!("users/anon-{i:05}"), &json!({ "tokens": [format!("tok-{i}")], "n": i, "createdAt": { "$timestamp": "2026-09-01T07:00:00.000Z" } }));
    }
    for i in 0..450 {
        fake.put(&format!("runs/run-{i:04}"), &json!({ "job": "prefetch", "n": i }));
    }
    let source = fake.store();
    let dir = tempfile::tempdir().unwrap();
    let target = fresh_sqlite(dir.path());
    let report = copy_collections(&source, target.as_ref(), &all_collections(), false).await.unwrap();
    let users = report.collections.iter().find(|c| c.collection == "users").unwrap();
    assert_eq!((users.read, users.written), (1_700, 1_700));
    let runs = report.collections.iter().find(|c| c.collection == "runs").unwrap();
    assert_eq!((runs.read, runs.written), (450, 450));
    assert_eq!(target.count("users", Query::new()).await.unwrap(), 1_700);
    assert_eq!(target.count("runs", Query::new()).await.unwrap(), 450);
    for i in [0, 1, 199, 200, 201, 999, 1_699] {
        assert_eq!(
            target.get(&format!("users/anon-{i:05}")).await.unwrap(),
            Some(json!({ "tokens": [format!("tok-{i}")], "n": i, "createdAt": { "$timestamp": "2026-09-01T07:00:00.000Z" } })),
            "{i}"
        );
    }
    // FirestoreRest does not page: one query per collection returns them all
    assert_eq!(fake.queries().len(), COLLECTIONS.len(), "{:?}", fake.queries());
}

// ------------------------------------------------------------------------------------------
// Firestore is only read
// ------------------------------------------------------------------------------------------

#[tokio::test]
async fn the_import_sends_only_reads_to_firestore() {
    let fake = FakeFirestore::new();
    for (path, data) in initial_store() {
        fake.put(&path, &data);
    }
    fake.put("users/anon-1", &json!({ "tokens": ["a"] }));
    fake.put("notes/not-a-server-collection", &json!({ "x": 1 }));
    let source = fake.store();
    let dir = tempfile::tempdir().unwrap();
    let target = fresh_sqlite(dir.path());
    let before = fake.collections.lock().unwrap().clone();

    copy_collections(&source, target.as_ref(), &all_collections(), true).await.unwrap();
    assert_eq!(target.count("users", Query::new()).await.unwrap(), 0, "a dry run writes nothing");
    assert_eq!(dump_store(target.as_ref()).await.len(), 0);
    copy_collections(&source, target.as_ref(), &all_collections(), false).await.unwrap();

    assert!(fake.writes().is_empty(), "requests that are not reads: {:?}", fake.writes());
    let requests = fake.requests();
    assert!(!requests.is_empty());
    for (method, url) in &requests {
        assert!(method == "POST" && url.ends_with(":runQuery") && url.starts_with(BASE), "{method} {url}");
        assert!(!url.contains(":commit") && !url.contains(":batchWrite") && !url.contains("beginTransaction"), "{url}");
    }
    assert_eq!(*fake.collections.lock().unwrap(), before, "Firestore holds what it held");
    // only the collections of the server are read
    let wanted: Vec<String> = COLLECTIONS.iter().map(|_| format!("{BASE}/projects/{PROJECT}/databases/(default)/documents:runQuery")).collect();
    assert_eq!(fake.queries(), [wanted.clone(), wanted].concat(), "one query per collection, in the dry run and in the real one");
    assert!(target.get("notes/not-a-server-collection").await.unwrap().is_none());
}

#[tokio::test]
async fn only_the_named_collections_are_copied() {
    let fake = FakeFirestore::new();
    fake.put("users/anon-1", &json!({ "tokens": ["a"] }));
    fake.put("system/health", &json!({ "lastStatus": "ok" }));
    fake.put("timetables/Class_C1_Actual", &json!({ "data": [] }));
    let source = fake.store();
    let dir = tempfile::tempdir().unwrap();
    let target = fresh_sqlite(dir.path());
    let report = copy_collections(&source, target.as_ref(), &names(&["users", "system"]), false).await.unwrap();
    assert_eq!(report.collections.len(), 2);
    assert!(target.get("users/anon-1").await.unwrap().is_some() && target.get("system/health").await.unwrap().is_some());
    assert!(target.get("timetables/Class_C1_Actual").await.unwrap().is_none());
    assert_eq!(fake.queries().len(), 2);
}

// ------------------------------------------------------------------------------------------
// a failure in the middle
// ------------------------------------------------------------------------------------------

async fn failing_import(fake: &Arc<FakeFirestore>, dir: &std::path::Path) -> (Arc<SqliteStore>, AppError) {
    let source = fake.store();
    let target = fresh_sqlite(dir);
    let error = copy_collections(&source, target.as_ref(), &all_collections(), false).await.expect_err("the import must fail");
    (target, error)
}

fn seeded_source() -> Arc<FakeFirestore> {
    let fake = FakeFirestore::new();
    fake.put("users/anon-1", &json!({ "tokens": ["a"] }));
    fake.put("users/anon-2", &json!({ "tokens": ["b"] }));
    fake.put("userMigrations/anonymous-1", &json!({ "to": "anon-1" }));
    fake.put("system/health", &json!({ "lastStatus": "ok" }));
    fake.put("timetables/Class_C1_Actual", &json!({ "data": [1] }));
    fake
}

#[tokio::test]
async fn a_failing_collection_stops_the_import_names_the_collection_and_leaves_the_earlier_ones_in_the_target() {
    // COLLECTIONS order: users, userMigrations, system, ...; the third fails
    for status in [500u16, 403, 503, 429] {
        let fake = seeded_source();
        fake.http_failures.lock().unwrap().insert("system".into(), status);
        let dir = tempfile::tempdir().unwrap();
        let (target, error) = failing_import(&fake, dir.path()).await;
        let text = error.to_string();
        assert!(matches!(error, AppError::Store(_)), "{status}: {text}");
        assert!(text.contains("system"), "{status}: the error names the collection: {text}");
        // what is in the target: every earlier collection whole, nothing of the failing one or after
        assert_eq!(target.count("users", Query::new()).await.unwrap(), 2, "{status}");
        assert_eq!(target.count("userMigrations", Query::new()).await.unwrap(), 1, "{status}");
        assert_eq!(target.count("system", Query::new()).await.unwrap(), 0, "{status}");
        assert_eq!(target.count("timetables", Query::new()).await.unwrap(), 0, "{status}: collections after the failure are not read");
        assert!(fake.writes().is_empty());
        // the next requests after the failing one were not sent
        assert_eq!(fake.queries().len(), 3, "{status}: users, userMigrations, system");
    }
}

#[tokio::test]
async fn a_stream_that_breaks_half_way_writes_nothing_of_its_collection() {
    let fake = seeded_source();
    for i in 0..10 {
        fake.put(&format!("timetables/Class_X{i}_Actual"), &json!({ "data": [i] }));
    }
    fake.stream_failures.lock().unwrap().insert("timetables".into(), 4);
    let dir = tempfile::tempdir().unwrap();
    let (target, error) = failing_import(&fake, dir.path()).await;
    assert!(error.to_string().contains("timetables") && error.to_string().contains("stream broke"), "{error}");
    assert_eq!(target.count("timetables", Query::new()).await.unwrap(), 0, "a collection is written only after it was read completely");
    assert_eq!(target.count("users", Query::new()).await.unwrap(), 2);
}

#[tokio::test]
async fn running_the_import_again_after_a_failure_gives_the_same_database_as_a_clean_run() {
    let fake = seeded_source();
    fake.http_failures.lock().unwrap().insert("timetables".into(), 500);
    let dir = tempfile::tempdir().unwrap();
    let (target, _) = failing_import(&fake, dir.path()).await;
    fake.http_failures.lock().unwrap().clear();
    copy_collections(&fake.store(), target.as_ref(), &all_collections(), false).await.expect("the retry");
    let clean_dir = tempfile::tempdir().unwrap();
    let clean = fresh_sqlite(clean_dir.path());
    copy_collections(&fake.store(), clean.as_ref(), &all_collections(), false).await.unwrap();
    assert_eq!(dump_store(target.as_ref()).await, dump_store(clean.as_ref()).await);
}

// ------------------------------------------------------------------------------------------
// the application on imported data
// ------------------------------------------------------------------------------------------

fn normalised(dump: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    normalise_dump(dump, &[])
}

fn masked(reply: &Reply) -> Value {
    fn mask(v: &mut Value) {
        match v {
            Value::String(t) if t.len() == 32 && t.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => *v = json!("<rid>"),
            Value::Object(m) => m.iter_mut().for_each(|(k, x)| if k == "durationMs" { *x = json!(0) } else { mask(x) }),
            Value::Array(a) => a.iter_mut().for_each(mask),
            _ => {}
        }
    }
    let mut value = serde_json::from_slice(&reply.body).unwrap_or_else(|_| json!(reply.text()));
    mask(&mut value);
    value
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_application_works_on_imported_users_and_snapshots_and_detects_changes_against_them() {
    let _lock = PREFETCH_LOCK.lock().await;
    let vars = base_vars();
    let (u1, u2) = (uid(1), uid(2));

    // 1. a "production" history on the memory store: users, subscriptions, favorites, a first prefetch
    let origin = Rig::memory(&vars, at("2026-11-09T04:00:00Z"), Site::new(default_pages()));
    for (path, data) in initial_store() {
        origin.seed(&path, data).await;
    }
    let watched = json!([{ "type": "Class", "id": "C1", "name": "1.A", "scheduleType": "Actual", "groupFilters": [],
                           "notificationTypes": { "changes": { "substitution": true, "subject_change": true }, "reminders": { "next_lesson_room": true } } }]);
    for u in [&u1, &u2] {
        let r = origin.send(Req::post("/api/fcm/subscribe").auth(&origin.login(u)).json(&json!({ "userId": u, "token": format!("tok-{u}") }))).await;
        assert_eq!(r.code(), 200, "{}", r.text());
        let r = origin.send(Req::post("/api/fcm/update-preferences").auth(&origin.login(u)).json(&json!({ "userId": u, "watchedTimetables": watched }))).await;
        assert_eq!(r.code(), 200);
    }
    let r = origin
        .send(Req::post(&format!("/api/favorites/{u1}")).auth(&origin.login(&u1)).json(&json!({ "favoriteTimetables": [{ "type": "Room", "id": "R1", "x": 1.5 }] })))
        .await;
    assert_eq!(r.code(), 200);
    origin.set_time(at(MON));
    let r = origin.send(Req::get("/api/cron/prefetch").bearer(CRON_SECRET)).await;
    assert_eq!(r.code(), 200, "{}", r.text());
    await_prefetch(&origin, 1).await;
    let before_import = origin.dump().await;
    assert!(before_import.keys().any(|p| p.starts_with("changes/")), "the first run already found changes against the stored week");
    let pushes_before = origin.pushes().len();

    // 2. that content is "in Firestore" (REST encoding), and is imported through FirestoreRest
    let fake = FakeFirestore::new();
    for (path, data) in &before_import {
        fake.put(path, data);
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("imported.db");
    {
        let target = Arc::new(SqliteStore::open(&db).unwrap());
        copy_collections(&fake.store(), target.as_ref(), &all_collections(), false).await.unwrap();
        assert_eq!(dump_store(target.as_ref()).await, before_import, "every document arrived as the server wrote it");
    }
    assert!(fake.writes().is_empty());

    // 3. the application on the imported file (a fresh process)
    let imported = Rig::sqlite(&db, &vars, at(MON), Site::new(default_pages()));
    let same = |a: &Reply, b: &Reply, label: &str| {
        assert_eq!(a.code(), b.code(), "{label}: {} / {}", a.text(), b.text());
        assert_eq!(masked(a), masked(b), "{label}");
    };
    for (label, path) in [
        ("favorites", format!("/api/favorites/{u1}")),
        ("preferences", format!("/api/fcm/preferences/{u1}")),
        ("preferences 2", format!("/api/fcm/preferences/{u2}")),
        ("timetable", "/api/data/timetables/Class/C1/Actual".to_string()),
        ("aggregate", "/api/data/aggregates/changes_Actual".to_string()),
        ("definitions", "/api/data/definitions".to_string()),
        ("last update", "/api/data/last-update".to_string()),
        ("status", "/api/status".to_string()),
    ] {
        let a = origin.send(Req::get(&path).auth(&origin.login(&u1))).await;
        let b = imported.send(Req::get(&path).auth(&imported.login(&u1))).await;
        assert_eq!(b.code(), if label == "preferences 2" { 403 } else { 200 }, "{label}: {}", b.text());
        same(&a, &b, label);
    }
    let fav = imported.send(Req::get(&format!("/api/favorites/{u1}")).auth(&imported.login(&u1))).await;
    assert_eq!(fav.json(), json!({ "favoriteTimetables": [{ "type": "Room", "id": "R1", "x": 1.5 }] }));
    let prefs = imported.send(Req::get(&format!("/api/fcm/preferences/{u2}")).auth(&imported.login(&u2))).await;
    assert_eq!(prefs.json()["hasTokens"], json!(true));
    assert_eq!(prefs.json()["watchedTimetables"], watched);
    // signing in again with the user's token gives a token for the same id
    let auth = imported.send(Req::post("/api/auth").auth(&imported.login(&u1)).json(&json!({ "userId": u1 }))).await;
    assert_eq!(auth.json(), json!({ "token": format!("custom-token-for-{u1}"), "userId": u1 }));
    // writing as an imported user updates the imported document in place
    let a = origin.send(Req::post("/api/fcm/subscribe").auth(&origin.login(&u1)).json(&json!({ "userId": u1, "token": "tok-new" }))).await;
    let b = imported.send(Req::post("/api/fcm/subscribe").auth(&imported.login(&u1)).json(&json!({ "userId": u1, "token": "tok-new" }))).await;
    same(&a, &b, "subscribe after the import");

    // 4. the second prefetch, on the imported snapshots and on the original ones
    for rig in [&origin, &imported] {
        rig.set_time(at("2026-11-09T05:15:00Z"));
        rig.site.set_pages(changed_pages());
    }
    let a = origin.send(Req::get("/api/cron/prefetch").bearer(CRON_SECRET)).await;
    await_prefetch(&origin, 2).await;
    let b = imported.send(Req::get("/api/cron/prefetch").bearer(CRON_SECRET)).await;
    await_prefetch(&imported, 2).await;
    same(&a, &b, "prefetch 2");
    let (da, db_) = (normalised(&origin.dump().await), normalised(&imported.dump().await));
    assert_eq!(da.keys().collect::<Vec<_>>(), db_.keys().collect::<Vec<_>>());
    for (path, data) in &da {
        assert_eq!(data, &db_[path], "{path}");
    }
    let aggregate = db_["aggregates/changes_Actual"].to_string();
    assert!(aggregate.contains("Fyzika"), "the run on imported snapshots detected the new change: {aggregate}");
    let new_changes = db_.keys().filter(|p| p.starts_with("changes/") && !before_import.contains_key(*p)).count();
    assert!(new_changes > 0, "change documents of the second run");
    // the users of the imported file got the notifications of the second run, as on the original
    let sent_origin: Vec<Value> = origin.pushes().into_iter().skip(pushes_before).collect();
    let od = origin.dump().await;
    let chg: Vec<_> = od.iter().filter(|(p, _)| p.starts_with("changes/")).map(|(p, v)| (p.clone(), v["sent"].clone(), v["timetable"].clone(), v["changes"].to_string())).collect();
    assert!(!sent_origin.is_empty(), "pushes before {pushes_before}, now {}; changes {chg:#?}", origin.pushes().len());
    assert_eq!(imported.pushes(), sent_origin, "the same pushes to the same tokens");
}

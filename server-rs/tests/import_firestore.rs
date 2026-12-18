//! The import pipeline of STORAGE.md ("Moving the data"): `FirestoreRest` (against a fake
//! Firestore that speaks the REST API, no network at all) -> `store_copy::copy_collections` ->
//! `SqliteStore`; the import of the export file of scripts/export-firestore.js (the committed
//! sample, and the binary run end to end on temporary files); `--check`; and the application
//! running on what was imported.
#![recursion_limit = "512"]
mod api_common;
mod sqlite_common;

use api_common::*;
use async_trait::async_trait;
use lepsi_rozvrh_server::bootstrap::{DEV_MARKER_PATH, refuse_dev_database};
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::firestore_export::{import_file, validate_file};
use lepsi_rozvrh_server::firestore_rest::{FirestoreRest, to_fields};
use lepsi_rozvrh_server::ports::{FakeAccessTokens, HttpFetch, HttpRequest, HttpResponse};
use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::store::{MemoryStore, Query, Store, as_ts};
use lepsi_rozvrh_server::store_copy::{COLLECTIONS, CollectionCheck, check_collections, copy_collections};
use serde_json::{Value, json};
use sqlite_common::*;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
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

// ------------------------------------------------------------------------------------------
// the export file of scripts/export-firestore.js
// ------------------------------------------------------------------------------------------

/// Written by test/export-firestore.test.js from a fixed database (and checked byte for byte there).
const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../test/fixtures/firestore-export-sample.jsonl");

/// Every document of the sample export, as the import must store it.
fn fixture_docs() -> BTreeMap<String, Value> {
    let ts = |s: &str| json!({ "$timestamp": s });
    BTreeMap::from([
        (
            "users/anon-1".to_string(),
            json!({
                "tokens": ["fcm-token-sample-1", "fcm-token-sample-2"],
                "notificationsEnabled": true,
                "preferences": { "changes": { "substitution": true, "cancellation": false }, "empty": {} },
                "watchedTimetables": [{ "type": "Class", "id": "4A", "scheduleType": "Actual", "groupFilters": [] }],
                "createdAt": ts("2025-09-01T07:00:00.123Z"),
                "roundsUp": ts("2025-09-01T07:00:01.000Z"),
                "history": [ts("2026-01-01T00:00:00.000Z"), { "at": ts("2026-02-03T04:05:06.007Z"), "list": [[ts("1970-01-01T00:00:00.000Z")]] }],
                "score": 1.5,
                "wholeDouble": 2,
                "count": 42,
                "negative": -7,
                "largest": 9_007_199_254_740_991_i64,
                "tiny": 1e-300,
                "notANumber": null,
                "infinite": null,
                "nothing": null,
                "emptyArray": [],
                "key.with.dots": "dots",
                "key with space": "space",
                "$dollar": "dollar",
                "notATimestamp": { "$timestamp": "2026-01-01T00:00:00Z", "other": 1 },
                "numberStamp": { "$timestamp": 5 }
            }),
        ),
        (
            "users/anon 2 ž%\"'".to_string(),
            json!({ "text": "Žluťoučký kůň úpěl ďábelské ódy 😀", "escapes": "quote \" backslash \\ newline \n tab \t control \u{1}", "tokens": [] }),
        ),
        ("users/empty".to_string(), json!({})),
        ("userMigrations/anonymous-1700000000000".to_string(), json!({ "to": "anon-1", "at": ts("2026-11-20T18:00:00.000Z") })),
        ("system/health".to_string(), json!({ "isHealthy": true, "at": ts("2026-12-01T10:00:00.123Z") })),
        ("metadata/lastPrefetch".to_string(), json!({ "timestamp": "2026-12-17T08:30:00.000Z", "status": "ok" })),
        ("definitions/current".to_string(), json!({ "classes": [{ "id": "4A", "name": "4.A" }], "teachers": [], "rooms": [] })),
        ("timetables/Class_4A_Actual".to_string(), json!({ "data": [{ "day": 0, "hour": 1, "subject": "M", "room": "R1" }] })),
        ("aggregates/changes_Actual".to_string(), json!({ "generatedAt": "2026-12-17T08:30:00.000Z", "items": [] })),
        (
            "changes/Class_4A_Actual_1".to_string(),
            json!({ "sent": false, "createdAt": ts("2026-12-17T08:30:00.000Z"), "changes": [{ "type": "substitution" }] }),
        ),
        ("runs/prefetch-1".to_string(), json!({ "job": "prefetch", "ok": true, "durationMs": 1234 })),
    ])
}

async fn import_fixture(dir: &Path) -> Arc<SqliteStore> {
    let target = fresh_sqlite(dir);
    let summary = validate_file(Path::new(FIXTURE), &all_collections()).expect("the sample export is valid");
    assert_eq!((summary.documents, summary.exported_at.as_str(), summary.holds_dev_marker), (11, "2026-12-18T09:30:00.000Z", false));
    let report = import_file(Path::new(FIXTURE), target.as_ref(), &all_collections()).await.expect("import");
    let users = &report.collections[0];
    assert_eq!((users.collection.as_str(), users.read, users.written), ("users", 3, 3));
    target
}

#[tokio::test]
async fn the_committed_sample_export_arrives_value_for_value() {
    let dir = tempfile::tempdir().unwrap();
    let target = import_fixture(dir.path()).await;
    assert_eq!(dump_store(target.as_ref()).await, fixture_docs());

    let user = target.get("users/anon-1").await.unwrap().unwrap();
    // the timestamp markers are timestamps to the store
    for (field, instant) in [
        ("/createdAt", "2025-09-01T07:00:00.123Z"),
        ("/roundsUp", "2025-09-01T07:00:01Z"),
        ("/history/0", "2026-01-01T00:00:00Z"),
        ("/history/1/at", "2026-02-03T04:05:06.007Z"),
        ("/history/1/list/0/0", "1970-01-01T00:00:00Z"),
    ] {
        assert_eq!(as_ts(user.pointer(field).unwrap()), Some(at(instant)), "{field}");
    }
    assert_eq!(as_ts(&user["notATimestamp"]), Some(at("2026-01-01T00:00:00Z")), "as_ts reads the key; the stores need the single key");
    assert_eq!(as_ts(&user["numberStamp"]), None);
    assert!(user["count"].is_i64() && user["wholeDouble"].is_i64() && user["score"].is_f64());
    for path in ["system/health", "userMigrations/anonymous-1700000000000", "changes/Class_4A_Actual_1"] {
        let data = target.get(path).await.unwrap().unwrap();
        let stamp = data.get("at").or_else(|| data.get("createdAt")).unwrap();
        assert!(as_ts(stamp).is_some(), "{path}");
    }
    // and the database is the real server's: no mark of the fake backend
    assert_eq!(target.get(DEV_MARKER_PATH).await.unwrap(), None);
    assert!(refuse_dev_database(target.as_ref()).await.is_ok());
    // an import of the same file again changes nothing
    import_file(Path::new(FIXTURE), target.as_ref(), &all_collections()).await.unwrap();
    assert_eq!(dump_store(target.as_ref()).await, fixture_docs());
}

#[tokio::test]
async fn only_the_named_collections_of_the_file_are_imported() {
    let dir = tempfile::tempdir().unwrap();
    let target = fresh_sqlite(dir.path());
    let report = import_file(Path::new(FIXTURE), target.as_ref(), &names(&["system", "users"])).await.unwrap();
    assert_eq!(report.collections.iter().map(|c| (c.collection.as_str(), c.written)).collect::<Vec<_>>(), vec![("system", 1), ("users", 3)]);
    let paths: Vec<String> = dump_store(target.as_ref()).await.into_keys().collect();
    assert_eq!(paths.len(), 4);
    assert!(paths.iter().all(|p| p.starts_with("users/") || p.starts_with("system/")), "{paths:?}");
}

// ---- the binary, end to end: temporary files, no environment, no network

const BIN: &str = env!("CARGO_BIN_EXE_import_firestore");

/// Runs `import_firestore` in `dir` (no `.env` there) with an empty environment besides
/// `DATABASE_PATH` and `extra`: (exit code, stdout, stderr).
fn run_bin(dir: &Path, db: &Path, args: &[&str], extra: &[(&str, &str)]) -> (i32, String, String) {
    let output = std::process::Command::new(BIN)
        .args(args)
        .env_clear()
        .env("DATABASE_PATH", db)
        .envs(extra.iter().copied())
        .current_dir(dir)
        .output()
        .expect("run import_firestore");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (output.status.code().expect("exit code"), text(&output.stdout), text(&output.stderr))
}

/// Nothing of the documents in what the binary printed.
fn assert_no_content(out: &str) {
    for secret in ["fcm-token", "Žluťoučký", "4.A", "substitution", "prefetch-1\"", "dots", "1e-300"] {
        assert!(!out.contains(secret), "{secret} in: {out}");
    }
}

#[tokio::test]
async fn the_binary_imports_the_file_and_refuses_what_it_must() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("data").join("server.db");

    // a dry run checks and counts, and does not create the database
    let (code, out, err) = run_bin(dir.path(), &db, &["--from-file", FIXTURE, "--dry-run"], &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("Export of 2026-12-18T09:30:00.000Z: 11 documents") && out.contains("users: read 3, written 0"), "{out}");
    assert!(out.contains("Total: read 11, written 0 (dry run, nothing written)"), "{out}");
    assert!(!db.exists());

    // the import
    let (code, out, err) = run_bin(dir.path(), &db, &["--from-file", FIXTURE], &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("users: read 3, written 3") && out.contains("Total: read 11, written 11"), "{out}");
    assert_no_content(&(out + &err));
    #[cfg(unix)]
    assert_eq!(mode_of(&db), 0o600);
    let store = SqliteStore::open(&db).unwrap();
    assert_eq!(dump_store(&store).await, fixture_docs());

    // again: the database holds users -> 2, nothing written; with --force -> 0, the same content
    let before = raw_dump(&db);
    let (code, _, err) = run_bin(dir.path(), &db, &["--from-file", FIXTURE], &[]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("already has users"), "{err}");
    assert_eq!(raw_dump(&db), before);
    let (code, out, err) = run_bin(dir.path(), &db, &["--from-file", FIXTURE, "--force"], &[]);
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(dump_store(&store).await, fixture_docs());

    // a database of the fake backend -> 2, also with --force, and it is left as it was
    let marked = dir.path().join("dev.db");
    let dev = SqliteStore::open(&marked).unwrap();
    dev.set(DEV_MARKER_PATH, json!({ "fake": true })).await.unwrap();
    let before = raw_dump(&marked);
    for args in [&["--from-file", FIXTURE][..], &["--from-file", FIXTURE, "--force"]] {
        let (code, out, err) = run_bin(dir.path(), &marked, args, &[]);
        assert_eq!(code, 2, "{out}{err}");
        assert!(err.contains("fake backend"), "{err}");
        assert_eq!(raw_dump(&marked), before);
    }

    // DEV_FAKE_BACKEND=1 -> 2
    let (code, _, err) = run_bin(dir.path(), &db, &["--from-file", FIXTURE, "--force"], &[("DEV_FAKE_BACKEND", "1")]);
    assert_eq!(code, 2, "{err}");
    // usage
    assert_eq!(run_bin(dir.path(), &db, &["--from-file"], &[]).0, 2);
    assert_eq!(run_bin(dir.path(), &db, &["--check", "--force"], &[]).0, 2);
    let (code, out, _) = run_bin(dir.path(), &db, &["--help"], &[]);
    assert_eq!(code, 0);
    assert!(out.contains("--from-file") && out.contains("--check"));
}

#[test]
fn the_binary_writes_nothing_of_a_bad_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("server.db");
    let text = std::fs::read_to_string(FIXTURE).unwrap();
    let lines: Vec<&str> = text.lines().collect();

    let truncated = dir.path().join("truncated.jsonl");
    std::fs::write(&truncated, lines[..lines.len() - 1].join("\n") + "\n").unwrap();
    let marked = dir.path().join("marked.jsonl");
    let with_mark = text
        .replace(r#"{"path":"system/health""#, r#"{"path":"system/devBackend","data":{"fake":true}}
{"path":"system/health""#)
        .replace(r#""documents":11"#, r#""documents":12"#)
        .replace(r#""system":1"#, r#""system":2"#);
    std::fs::write(&marked, with_mark).unwrap();
    let foreign = dir.path().join("foreign.jsonl");
    std::fs::write(&foreign, text.replace(r#"{"path":"runs/prefetch-1""#, r#"{"path":"notes/prefetch-1""#)).unwrap();

    for (file, code, said) in [
        (&truncated, 1, "line 13: the file ends without its footer: it is truncated"),
        (&marked, 2, "system/devBackend"),
        (&foreign, 1, "line 12: collection notes is not one this server keeps"),
    ] {
        for extra in [&[][..], &["--dry-run"], &["--force"]] {
            let mut args = vec!["--from-file", file.to_str().unwrap()];
            args.extend_from_slice(extra);
            let (got, out, err) = run_bin(dir.path(), &db, &args, &[]);
            assert_eq!(got, code, "{file:?} {extra:?}: {out}{err}");
            assert!(err.contains(said), "{err}");
            assert_no_content(&(out + &err));
            assert!(!db.exists(), "the database is not even created");
        }
    }
}

#[test]
fn the_binary_check_needs_an_existing_database_and_creates_none() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("data").join("missing.db");
    let (code, out, err) = run_bin(dir.path(), &db, &["--check"], &[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(err.contains("does not create one"), "{err}");
    assert!(!db.exists() && !db.parent().unwrap().exists());
}

/// The rows of the database file as SQLite holds them (documents with their versions, and `meta`).
fn raw_dump(db: &Path) -> Vec<(String, String, String, i64)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut rows = Vec::new();
    let mut stmt = conn.prepare("SELECT path, collection, data, version FROM docs ORDER BY path").unwrap();
    rows.extend(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(Result::unwrap));
    let mut stmt = conn.prepare("SELECT key, '', '', value FROM meta ORDER BY key").unwrap();
    rows.extend(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(Result::unwrap));
    rows
}

// ------------------------------------------------------------------------------------------
// --check: the REST reader against the database of an import of the SDK's export
// ------------------------------------------------------------------------------------------

/// The sample database of the export as Firestore holds it, in the REST encoding: full
/// nanosecond timestamps, whole doubles, NaN and infinities, int64 as strings.
fn rest_sample(fake: &FakeFirestore) {
    let rest_ts = |s: &str| json!({ "timestampValue": s });
    let mut user = to_fields(&fixture_docs()["users/anon-1"]);
    let fields = user.as_object_mut().unwrap();
    fields.insert("createdAt".into(), rest_ts("2025-09-01T07:00:00.123456789Z"));
    fields.insert("roundsUp".into(), rest_ts("2025-09-01T07:00:00.999600Z"));
    fields.insert(
        "history".into(),
        json!({ "arrayValue": { "values": [
            rest_ts("2026-01-01T00:00:00Z"),
            { "mapValue": { "fields": {
                "at": rest_ts("2026-02-03T04:05:06.007000001Z"),
                "list": { "arrayValue": { "values": [{ "arrayValue": { "values": [rest_ts("1970-01-01T00:00:00Z")] } }] } }
            } } }
        ] } }),
    );
    fields.insert("score".into(), json!({ "doubleValue": 1.5 }));
    fields.insert("wholeDouble".into(), json!({ "doubleValue": 2.0 }));
    fields.insert("notANumber".into(), json!({ "doubleValue": "NaN" }));
    fields.insert("infinite".into(), json!({ "doubleValue": "-Infinity" }));
    fake.put_fields("users/anon-1", user);
    for (path, data) in fixture_docs() {
        if path != "users/anon-1" {
            fake.put(&path, &data);
        }
    }
    // a whole double where the SDK wrote an integer, and a timestamp with more precision
    let mut health = to_fields(&fixture_docs()["system/health"]);
    health["at"] = rest_ts("2026-12-01T10:00:00.123000999Z");
    fake.collections.lock().unwrap().get_mut("system").unwrap()[0].1 = health;
    let runs = &mut fake.collections.lock().unwrap();
    runs.get_mut("runs").unwrap()[0].1["durationMs"] = json!({ "doubleValue": 1234.0 });
}

#[tokio::test]
async fn check_finds_the_rest_reader_and_the_sdk_export_equal_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("imported.db");
    drop(import_fixture(dir.path()).await);
    let fake = FakeFirestore::new();
    rest_sample(&fake);
    let before = raw_dump(&db_path);

    let target = SqliteStore::open(&db_path).unwrap();
    let checks = check_collections(&fake.store(), &target, &all_collections()).await.unwrap();
    assert_eq!(checks.iter().map(|c| c.collection.as_str()).collect::<Vec<_>>(), COLLECTIONS.to_vec());
    for check in &checks {
        assert!(check.is_equal(), "{check:?}");
    }
    assert_eq!(checks.iter().map(|c| c.equal).sum::<usize>(), 11);

    // only reads were sent to Firestore, and the database holds exactly what it held
    assert!(fake.writes().is_empty(), "{:?}", fake.writes());
    assert!(fake.requests().iter().all(|(m, u)| m == "POST" && u.ends_with(":runQuery")), "{:?}", fake.requests());
    assert_eq!(fake.queries().len(), COLLECTIONS.len());
    drop(target);
    assert_eq!(raw_dump(&db_path), before);
}

#[tokio::test]
async fn check_names_the_documents_and_fields_that_differ() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("imported.db");
    drop(import_fixture(dir.path()).await);
    let fake = FakeFirestore::new();
    rest_sample(&fake);
    {
        let mut collections = fake.collections.lock().unwrap();
        let users = collections.get_mut("users").unwrap();
        let anon1 = users.iter_mut().find(|(id, _)| id == "anon-1").unwrap();
        // an int64 beyond 2^53 that the SDK rounds; a timestamp a millisecond later; a token
        anon1.1["largest"] = json!({ "integerValue": "9007199254740993" });
        anon1.1["createdAt"] = json!({ "timestampValue": "2025-09-01T07:00:00.124Z" });
        anon1.1["tokens"]["arrayValue"]["values"][1] = json!({ "stringValue": "fcm-token-rotated" });
        users.retain(|(id, _)| id != "empty");
        users.push(("anon-new".into(), json!({ "tokens": { "arrayValue": { "values": [{ "stringValue": "fcm-token-new" }] } } })));
    }
    let before = raw_dump(&db_path);
    let target = SqliteStore::open(&db_path).unwrap();
    let checks = check_collections(&fake.store(), &target, &all_collections()).await.unwrap();
    assert_eq!(
        checks[0],
        CollectionCheck {
            collection: "users".into(),
            only_in_source: vec!["users/anon-new".into()],
            only_in_target: vec!["users/empty".into()],
            different: vec![("users/anon-1".into(), vec!["createdAt".into(), "largest".into(), "tokens[1]".into()])],
            equal: 1,
        }
    );
    assert!(checks[1..].iter().all(CollectionCheck::is_equal));
    assert!(!format!("{checks:?}").contains("fcm-token"), "names only");
    // --only
    let only = check_collections(&fake.store(), &target, &names(&["runs"])).await.unwrap();
    assert!(only.len() == 1 && only[0].is_equal());
    drop(target);
    assert_eq!(raw_dump(&db_path), before);
    assert!(fake.writes().is_empty());
}

#[tokio::test]
async fn the_direct_import_never_copies_the_mark_of_the_fake_backend() {
    let fake = seeded_source();
    fake.put(DEV_MARKER_PATH, &json!({ "fake": true }));
    let dir = tempfile::tempdir().unwrap();
    let (target, error) = failing_import(&fake, dir.path()).await;
    assert!(error.to_string().contains(DEV_MARKER_PATH), "{error}");
    assert_eq!(target.get(DEV_MARKER_PATH).await.unwrap(), None);
    assert!(refuse_dev_database(target.as_ref()).await.is_ok());
}

#[test]
fn the_fixture_path_is_the_one_the_node_test_writes() {
    assert!(PathBuf::from(FIXTURE).ends_with("test/fixtures/firestore-export-sample.jsonl"));
    assert!(Path::new(FIXTURE).is_file());
}

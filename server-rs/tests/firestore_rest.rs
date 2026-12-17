//! Request and response shapes of the Firestore REST store, checked against the
//! documented Cloud Firestore REST API v1 (no network, `FakeHttp` only).
use async_trait::async_trait;
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::firestore_rest::{from_fields, from_firestore_value, to_fields, to_firestore_value, FirestoreRest};
use lepsi_rozvrh_server::ports::{AccessTokens, FakeAccessTokens, FakeHttp};
use lepsi_rozvrh_server::store::{
    array_remove, array_union, as_ts, delete_field, increment, server_timestamp, ts, Dir, Op, Precondition, Query, Store, Write,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const BASE: &str = "https://fs.test/v1";
const PROJECT: &str = "demo-project";

fn root() -> String {
    format!("{BASE}/projects/{PROJECT}/databases/(default)/documents")
}
fn name(path: &str) -> String {
    format!("projects/{PROJECT}/databases/(default)/documents/{path}")
}
fn commit_url() -> String {
    format!("{}:commit", root())
}
fn setup() -> (Arc<FakeHttp>, FirestoreRest) {
    let fake = Arc::new(FakeHttp::new());
    let tokens = Arc::new(FakeAccessTokens { token: "tok-123".into(), project: PROJECT.into() });
    let store = FirestoreRest::with_base_url(fake.clone(), tokens, BASE);
    (fake, store)
}
fn last_body(fake: &FakeHttp) -> Value {
    let requests = fake.requests.lock().unwrap();
    let req = requests.last().expect("a request was sent");
    serde_json::from_str(req.body.as_deref().expect("body")).expect("JSON body")
}
fn request_count(fake: &FakeHttp) -> usize {
    fake.requests.lock().unwrap().len()
}
fn last_url(fake: &FakeHttp) -> String {
    fake.requests.lock().unwrap().last().expect("request").url.clone()
}
/// The `writes` array of the last commit.
fn writes(fake: &FakeHttp) -> Vec<Value> {
    last_body(fake)["writes"].as_array().expect("writes").clone()
}
/// Field paths of an `updateMask`, sorted; `None` when there is no mask.
fn mask(write: &Value) -> Option<Vec<String>> {
    let m = write.get("updateMask")?;
    let mut v: Vec<String> = m
        .get("fieldPaths")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|s| s.as_str().expect("path").to_string()).collect())
        .unwrap_or_default();
    v.sort();
    Some(v)
}
fn sorted_transforms(write: &Value) -> Vec<Value> {
    let mut t = write.get("updateTransforms").and_then(Value::as_array).cloned().unwrap_or_default();
    t.sort_by_key(|x| x["fieldPath"].as_str().unwrap_or_default().to_string());
    t
}
async fn commit_ok(store: &FirestoreRest, fake: &FakeHttp, w: Write) -> Value {
    fake.respond(&commit_url(), 200, "{}");
    store.commit(vec![w], vec![]).await.expect("commit");
    writes(fake).remove(0)
}
fn set_merge(path: &str, data: Value) -> Write {
    Write::Set { path: path.into(), data, merge: true }
}
fn set_replace(path: &str, data: Value) -> Write {
    Write::Set { path: path.into(), data, merge: false }
}

// ------------------------------------------------------------ value encoding

#[test]
fn every_value_type_encodes_to_rest_shape() {
    assert_eq!(to_firestore_value(&json!(null)), json!({ "nullValue": null }));
    assert_eq!(to_firestore_value(&json!(true)), json!({ "booleanValue": true }));
    assert_eq!(to_firestore_value(&json!(false)), json!({ "booleanValue": false }));
    assert_eq!(to_firestore_value(&json!(42)), json!({ "integerValue": "42" }));
    assert_eq!(to_firestore_value(&json!(-7)), json!({ "integerValue": "-7" }));
    assert_eq!(to_firestore_value(&json!(0)), json!({ "integerValue": "0" }));
    assert_eq!(to_firestore_value(&json!(i64::MAX)), json!({ "integerValue": "9223372036854775807" }));
    assert_eq!(to_firestore_value(&json!(i64::MIN)), json!({ "integerValue": "-9223372036854775808" }));
    assert_eq!(to_firestore_value(&json!(2.5)), json!({ "doubleValue": 2.5 }));
    assert_eq!(to_firestore_value(&json!(2.0)), json!({ "doubleValue": 2.0 }));
    assert_eq!(to_firestore_value(&json!("")), json!({ "stringValue": "" }));
    assert_eq!(to_firestore_value(&json!("čeština \"q\" \n")), json!({ "stringValue": "čeština \"q\" \n" }));
    assert_eq!(to_firestore_value(&json!([])), json!({ "arrayValue": { "values": [] } }));
    assert_eq!(to_firestore_value(&json!({})), json!({ "mapValue": { "fields": {} } }));
    assert_eq!(
        to_firestore_value(&json!({ "$timestamp": "2026-12-17T10:00:00.000Z" })),
        json!({ "timestampValue": "2026-12-17T10:00:00.000Z" })
    );
    assert_eq!(
        to_firestore_value(&json!([1, [2], { "a": [] }])),
        json!({ "arrayValue": { "values": [
            { "integerValue": "1" },
            { "arrayValue": { "values": [{ "integerValue": "2" }] } },
            { "mapValue": { "fields": { "a": { "arrayValue": { "values": [] } } } } }
        ] } })
    );
}

#[test]
fn integer_that_is_a_float_stays_a_double() {
    // 3.0 must not silently become an integer (and the other way round).
    let v = to_firestore_value(&json!(3.0));
    assert!(v.get("doubleValue").is_some(), "{v}");
    assert!(v.get("integerValue").is_none());
}

#[test]
fn values_round_trip() {
    let doc = json!({
        "a": null, "b": true, "c": 42, "d": -7, "e": 2.5, "f": "s", "z": 0,
        "big": i64::MAX, "small": i64::MIN,
        "g": [1, "x", { "h": false }, [], {}, [[null]]],
        "i": { "$timestamp": "2026-12-17T10:00:00.000Z" },
        "j": {}, "k": [], "l-m": { "n": { "o": "deep" } },
        "a.b": 1, "with space": { "`tick`": [ { "$timestamp": "2026-01-01T00:00:00Z" } ] },
        "$weird": "name"
    });
    let fields = to_fields(&doc);
    // field names inside `fields` are raw map keys, never backtick-quoted
    assert!(fields.get("l-m").is_some());
    assert!(fields.get("a.b").is_some());
    assert!(fields.get("with space").is_some());
    assert_eq!(from_fields(&fields), doc);
}

#[test]
fn rest_responses_decode() {
    // integers arrive as strings; empty map / array arrive without `fields` / `values`
    let fields = json!({
        "i": { "integerValue": "12" },
        "neg": { "integerValue": "-12" },
        "d": { "doubleValue": 1.5 },
        "dwhole": { "doubleValue": 2.0 },
        "m": { "mapValue": {} },
        "a": { "arrayValue": {} },
        "n": { "nullValue": null },
        "t": { "timestampValue": "2026-01-01T00:00:00.123456789Z" },
        "s": { "stringValue": "x" },
        "nested": { "mapValue": { "fields": { "arr": { "arrayValue": { "values": [ { "integerValue": "1" }, { "mapValue": {} } ] } } } } }
    });
    let data = from_fields(&fields);
    assert_eq!(data["i"], json!(12));
    assert_eq!(data["neg"], json!(-12));
    assert_eq!(data["d"], json!(1.5));
    assert_eq!(data["dwhole"].as_f64(), Some(2.0));
    assert_eq!(data["m"], json!({}));
    assert_eq!(data["a"], json!([]));
    assert_eq!(data["n"], Value::Null);
    assert_eq!(data["t"], json!({ "$timestamp": "2026-01-01T00:00:00.123456789Z" }));
    assert!(as_ts(&data["t"]).is_some());
    assert_eq!(data["nested"], json!({ "arr": [1, {}] }));
    assert_eq!(from_firestore_value(&json!({ "stringValue": "z" })), json!("z"));
}

#[test]
fn store_ts_helper_round_trips() {
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-17T10:00:00.250Z").unwrap().with_timezone(&chrono::Utc);
    let v = to_firestore_value(&ts(at));
    assert_eq!(v, json!({ "timestampValue": "2026-12-17T10:00:00.250Z" }));
    assert_eq!(as_ts(&from_firestore_value(&v)), Some(at));
}

// ------------------------------------------------------------ names and URLs

#[tokio::test]
async fn get_doc_url_and_headers() {
    let (fake, store) = setup();
    let url = format!("{}/timetables/Class_1A_actual", root());
    fake.respond(
        &url,
        200,
        &json!({ "name": name("timetables/Class_1A_actual"), "fields": { "n": { "integerValue": "3" } },
                 "updateTime": "2026-01-02T00:00:00.123456Z" })
        .to_string(),
    );
    let doc = store.get_doc("timetables/Class_1A_actual").await.unwrap().unwrap();
    assert_eq!(doc.path, "timetables/Class_1A_actual");
    assert_eq!(doc.id, "Class_1A_actual");
    assert_eq!(doc.version, "2026-01-02T00:00:00.123456Z");
    assert_eq!(doc.data, json!({ "n": 3 }));
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].url, url);
    assert!(requests[0].headers.iter().any(|(k, v)| k == "Authorization" && v == "Bearer tok-123"));
    assert!(requests[0].body.is_none());
}

#[tokio::test]
async fn nested_document_path_and_base_url_trailing_slash() {
    let fake = Arc::new(FakeHttp::new());
    let tokens = Arc::new(FakeAccessTokens { token: "t".into(), project: PROJECT.into() });
    let store = FirestoreRest::with_base_url(fake.clone(), tokens, format!("{BASE}/"));
    let url = format!("{}/users/u1/tokens/t1", root());
    fake.respond(&url, 200, &json!({ "name": name("users/u1/tokens/t1"), "fields": {}, "updateTime": "x" }).to_string());
    let doc = store.get_doc("users/u1/tokens/t1").await.unwrap().unwrap();
    assert_eq!(doc.path, "users/u1/tokens/t1");
    assert_eq!(doc.id, "t1");
    assert_eq!(last_url(&fake), url);
}

#[tokio::test]
async fn ids_are_percent_encoded_in_urls_but_raw_in_names() {
    let (fake, store) = setup();
    let url = format!("{}/users/a%20b%23c%3Fd%25e%C4%9B", root());
    fake.respond(&url, 404, "{}");
    assert!(store.get_doc("users/a b#c?d%eě").await.unwrap().is_none());
    assert_eq!(last_url(&fake), url);

    fake.respond(&commit_url(), 200, "{}");
    store.set("users/a b#c?d%eě", json!({ "x": 1 })).await.unwrap();
    assert_eq!(writes(&fake)[0]["update"]["name"], json!(name("users/a b#c?d%eě")));
    store.delete("users/a b#c?d%eě").await.unwrap();
    assert_eq!(writes(&fake)[0], json!({ "delete": name("users/a b#c?d%eě") }));
}

#[tokio::test]
async fn percent_encoded_nested_collection_parent_in_query_url() {
    let (fake, store) = setup();
    let url = format!("{}/users/a%20b/tokens:runQuery", root());
    // the collection id is the last segment and is NOT part of the URL; the parent is
    let parent_url = format!("{}/users/a%20b:runQuery", root());
    fake.respond(&parent_url, 200, r#"[{"readTime":"2026-12-17T00:00:00Z"}]"#);
    let docs = store.list("users/a b/tokens", Query::new()).await.unwrap();
    assert!(docs.is_empty());
    assert_eq!(last_url(&fake), parent_url);
    assert_ne!(last_url(&fake), url);
    assert_eq!(last_body(&fake)["structuredQuery"]["from"], json!([{ "collectionId": "tokens" }]));
}

#[tokio::test]
async fn top_level_and_deeply_nested_query_parents() {
    let (fake, store) = setup();
    let top = format!("{}:runQuery", root());
    fake.respond(&top, 200, "[]");
    store.list("users", Query::new()).await.unwrap();
    assert_eq!(last_url(&fake), top);
    assert_eq!(last_body(&fake)["structuredQuery"]["from"], json!([{ "collectionId": "users" }]));

    let deep = format!("{}/a/b/c/d:runQuery", root());
    fake.respond(&deep, 200, "[]");
    store.list("a/b/c/d/e", Query::new()).await.unwrap();
    assert_eq!(last_url(&fake), deep);
    assert_eq!(last_body(&fake)["structuredQuery"]["from"], json!([{ "collectionId": "e" }]));
}

#[tokio::test]
async fn doc_from_name_with_nested_path() {
    let (fake, store) = setup();
    let url = format!("{}:runQuery", root());
    fake.respond(
        &url,
        200,
        &json!([{ "document": { "name": name("a/b/c/d"), "fields": {}, "updateTime": "u" } }]).to_string(),
    );
    let docs = store.list("users", Query::new()).await.unwrap();
    assert_eq!((docs[0].path.as_str(), docs[0].id.as_str(), docs[0].version.as_str()), ("a/b/c/d", "d", "u"));
}

// ------------------------------------------------------------ runQuery bodies

async fn query_body(q: Query) -> Value {
    let (fake, store) = setup();
    fake.respond(&format!("{}:runQuery", root()), 200, "[]");
    store.list("users", q).await.unwrap();
    last_body(&fake)["structuredQuery"].clone()
}

#[tokio::test]
async fn empty_query_has_only_from() {
    assert_eq!(query_body(Query::new()).await, json!({ "from": [{ "collectionId": "users" }] }));
}

#[tokio::test]
async fn each_op_maps_to_rest_enum() {
    let cases = [
        (Op::Eq, "EQUAL"),
        (Op::Ne, "NOT_EQUAL"),
        (Op::Lt, "LESS_THAN"),
        (Op::Le, "LESS_THAN_OR_EQUAL"),
        (Op::Gt, "GREATER_THAN"),
        (Op::Ge, "GREATER_THAN_OR_EQUAL"),
        (Op::ArrayContains, "ARRAY_CONTAINS"),
        (Op::In, "IN"),
    ];
    for (op, rest) in cases {
        let sq = query_body(Query::new().filter("f", op, json!(1))).await;
        assert_eq!(
            sq["where"],
            json!({ "fieldFilter": { "field": { "fieldPath": "f" }, "op": rest, "value": { "integerValue": "1" } } }),
            "{rest}"
        );
    }
}

#[tokio::test]
async fn in_filter_value_is_an_array_value() {
    let sq = query_body(Query::new().filter("room", Op::In, json!(["a", "b"]))).await;
    assert_eq!(
        sq["where"]["fieldFilter"]["value"],
        json!({ "arrayValue": { "values": [{ "stringValue": "a" }, { "stringValue": "b" }] } })
    );
}

#[tokio::test]
async fn timestamp_and_nested_field_filters() {
    let sq = query_body(
        Query::new().filter("meta.seenAt", Op::Lt, json!({ "$timestamp": "2026-01-01T00:00:00Z" })).filter("a-b.c", Op::Eq, json!("x")),
    )
    .await;
    assert_eq!(
        sq["where"],
        json!({ "compositeFilter": { "op": "AND", "filters": [
            { "fieldFilter": { "field": { "fieldPath": "meta.seenAt" }, "op": "LESS_THAN",
                               "value": { "timestampValue": "2026-01-01T00:00:00Z" } } },
            { "fieldFilter": { "field": { "fieldPath": "`a-b`.c" }, "op": "EQUAL", "value": { "stringValue": "x" } } }
        ] } })
    );
}

#[tokio::test]
async fn three_filters_make_one_flat_composite_and() {
    let sq = query_body(Query::new().filter("a", Op::Eq, json!(1)).filter("b", Op::Gt, json!(2)).filter("c", Op::Le, json!(3))).await;
    assert_eq!(sq["where"]["compositeFilter"]["op"], json!("AND"));
    assert_eq!(sq["where"]["compositeFilter"]["filters"].as_array().unwrap().len(), 3);
    assert!(sq["where"].get("fieldFilter").is_none());
}

#[tokio::test]
async fn order_limit_cursor_select() {
    let sq = query_body(
        Query::new()
            .order("created", Dir::Desc)
            .order("name", Dir::Asc)
            .limit(25)
            .start_after(vec![json!({ "$timestamp": "2026-12-01T00:00:00Z" }), json!("n")])
            .select(&["name", "meta.x"]),
    )
    .await;
    assert_eq!(
        sq,
        json!({
            "from": [{ "collectionId": "users" }],
            "orderBy": [
                { "field": { "fieldPath": "created" }, "direction": "DESCENDING" },
                { "field": { "fieldPath": "name" }, "direction": "ASCENDING" }
            ],
            "startAt": { "values": [{ "timestampValue": "2026-12-01T00:00:00Z" }, { "stringValue": "n" }], "before": false },
            "limit": 25,
            "select": { "fields": [{ "fieldPath": "name" }, { "fieldPath": "meta.x" }] }
        })
    );
}

#[tokio::test]
async fn limit_is_a_json_number() {
    let sq = query_body(Query::new().limit(1)).await;
    assert!(sq["limit"].is_number());
}

#[tokio::test]
async fn empty_select_must_not_mean_all_fields() {
    // In REST an empty `select.fields` returns ALL fields; "no fields" is `__name__`.
    let sq = query_body(Query::new().select(&[])).await;
    let fields = sq["select"]["fields"].as_array().expect("select.fields");
    assert!(!fields.is_empty(), "empty select would return whole documents: {sq}");
    assert_eq!(fields[0], json!({ "fieldPath": "__name__" }));
}

// ------------------------------------------------------------ runQuery responses

#[tokio::test]
async fn run_query_skips_entries_without_document() {
    let (fake, store) = setup();
    fake.respond(
        &format!("{}:runQuery", root()),
        200,
        &json!([
            { "readTime": "2026-12-17T00:00:00Z" },
            { "document": { "name": name("users/a"), "fields": { "n": { "integerValue": "1" } }, "updateTime": "u1" }, "readTime": "r" },
            { "readTime": "2026-12-17T00:00:01Z", "skippedResults": 1 },
            { "document": { "name": name("users/b"), "updateTime": "u2" }, "readTime": "r" }
        ])
        .to_string(),
    );
    let docs = store.list("users", Query::new()).await.unwrap();
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0].data, json!({ "n": 1 }));
    assert_eq!(docs[1].id, "b");
    assert_eq!(docs[1].data, json!({}), "document without fields is an empty object");
}

#[tokio::test]
async fn run_query_empty_results() {
    let (fake, store) = setup();
    let url = format!("{}:runQuery", root());
    fake.respond(&url, 200, r#"[{"readTime":"2026-12-17T00:00:00Z"}]"#);
    assert!(store.list("users", Query::new()).await.unwrap().is_empty());
    fake.respond(&url, 200, "[]");
    assert!(store.list("users", Query::new()).await.unwrap().is_empty());
}

#[tokio::test]
async fn run_query_errors() {
    let (fake, store) = setup();
    let url = format!("{}:runQuery", root());
    fake.respond(&url, 400, r#"{"error":{"code":400,"message":"The query requires an index.","status":"FAILED_PRECONDITION"}}"#);
    let err = store.list("users", Query::new()).await.unwrap_err();
    assert!(matches!(&err, AppError::Store(m) if m.contains("requires an index")), "{err:?}");
    fake.respond(&url, 200, "not json");
    assert!(store.list("users", Query::new()).await.is_err());
    fake.respond(&url, 200, r#"{"unexpected":true}"#);
    assert!(store.list("users", Query::new()).await.is_err());
    fake.fail(&url, "timeout");
    assert!(matches!(store.list("users", Query::new()).await, Err(AppError::Upstream(_))));
}

// ------------------------------------------------------------ count

#[tokio::test]
async fn count_request_and_response() {
    let (fake, store) = setup();
    let url = format!("{}/users/u1:runAggregationQuery", root());
    fake.respond(&url, 200, r#"[{"result":{"aggregateFields":{"count":{"integerValue":"7"}},"readTime":"r"},"readTime":"r"}]"#);
    let n = store
        .count("users/u1/tokens", Query::new().filter("active", Op::Eq, json!(true)).limit(100).select(&["x"]))
        .await
        .unwrap();
    assert_eq!(n, 7);
    let body = last_body(&fake);
    assert_eq!(body["aggregations"], json!([{ "alias": "count", "count": {} }]));
    let sq = &body["structuredQuery"];
    assert_eq!(sq["from"], json!([{ "collectionId": "tokens" }]));
    assert!(sq.get("where").is_some());
    assert!(sq.get("select").is_none(), "select must not be sent with an aggregation");
    assert_eq!(last_url(&fake), url);
}

#[tokio::test]
async fn count_zero_and_bad_responses() {
    let (fake, store) = setup();
    let url = format!("{}:runAggregationQuery", root());
    fake.respond(&url, 200, r#"[{"result":{"aggregateFields":{"count":{"integerValue":"0"}}}}]"#);
    assert_eq!(store.count("users", Query::new()).await.unwrap(), 0);
    fake.respond(&url, 200, r#"[{"readTime":"r"}]"#);
    assert!(store.count("users", Query::new()).await.is_err());
    fake.respond(&url, 200, "[]");
    assert!(store.count("users", Query::new()).await.is_err());
    fake.respond(&url, 500, r#"{"error":{"code":500,"message":"boom","status":"INTERNAL"}}"#);
    assert!(matches!(store.count("users", Query::new()).await, Err(AppError::Store(_))));
}

// ------------------------------------------------------------ commit: Set / Update / Create / Delete

#[tokio::test]
async fn set_replace_has_no_mask() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, set_replace("users/abc", json!({ "a": 1, "b": { "c": [1, 2.5] }, "d": {} }))).await;
    assert_eq!(
        w,
        json!({ "update": { "name": name("users/abc"), "fields": {
            "a": { "integerValue": "1" },
            "b": { "mapValue": { "fields": { "c": { "arrayValue": { "values": [{ "integerValue": "1" }, { "doubleValue": 2.5 }] } } } } },
            "d": { "mapValue": { "fields": {} } }
        } } })
    );
    assert!(w.get("currentDocument").is_none());
}

#[tokio::test]
async fn set_replace_with_transform_still_replaces() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, set_replace("users/abc", json!({ "a": 1, "n": increment(1), "t": server_timestamp() }))).await;
    assert!(mask(&w).is_none(), "a mask would turn a replace into a merge");
    assert_eq!(w["update"]["fields"], json!({ "a": { "integerValue": "1" } }));
    assert_eq!(
        sorted_transforms(&w),
        vec![
            json!({ "fieldPath": "n", "increment": { "integerValue": "1" } }),
            json!({ "fieldPath": "t", "setToServerValue": "REQUEST_TIME" })
        ]
    );
}

#[tokio::test]
async fn set_merge_masks_leaf_paths() {
    // Node `set(data, {merge: true})` masks the leaf paths of the data, so a nested map is
    // merged (masking `nested` would drop its other fields).
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, set_merge("users/abc", json!({ "name": "x", "nested": { "k": 1 }, "a-b": 2, "a.b": 3 }))).await;
    // keys of a document are literal names: a dot inside a key is part of the name
    assert_eq!(mask(&w).unwrap(), vec!["`a-b`", "`a.b`", "name", "nested.k"]);
    assert_eq!(w["update"]["fields"]["a.b"], json!({ "integerValue": "3" }));
    assert_eq!(w["update"]["fields"]["nested"], json!({ "mapValue": { "fields": { "k": { "integerValue": "1" } } } }));
    assert!(w.get("updateTransforms").is_none());
    assert!(w.get("currentDocument").is_none());
}

#[tokio::test]
async fn set_merge_deep_mask_with_nested_sentinels_and_empty_map() {
    // Same data as memory_store::set_merge_deep_scenario_matches_rest_encoding.
    let (fake, store) = setup();
    let data = json!({
        "a": { "b": { "c": 1, "d": {} }, "e": increment(2), "f": delete_field(), "t": { "$timestamp": "2026-01-01T00:00:00Z" } },
        "g": [{ "x": 1 }],
        "only": { "n": server_timestamp() }
    });
    let w = commit_ok(&store, &fake, set_merge("users/abc", data)).await;
    // an empty map is a leaf; a timestamp is a value; a delete has no value; transforms stay out
    assert_eq!(mask(&w).unwrap(), vec!["a.b.c", "a.b.d", "a.f", "a.t", "g"]);
    assert_eq!(
        sorted_transforms(&w),
        vec![
            json!({ "fieldPath": "a.e", "increment": { "integerValue": "2" } }),
            json!({ "fieldPath": "only.n", "setToServerValue": "REQUEST_TIME" })
        ]
    );
    // `only` held nothing but a transform, so it is not sent as a (replacing) empty map
    assert_eq!(
        w["update"]["fields"],
        json!({
            "a": { "mapValue": { "fields": {
                "b": { "mapValue": { "fields": { "c": { "integerValue": "1" }, "d": { "mapValue": { "fields": {} } } } } },
                "t": { "timestampValue": "2026-01-01T00:00:00Z" }
            } } },
            "g": { "arrayValue": { "values": [{ "mapValue": { "fields": { "x": { "integerValue": "1" } } } }] } }
        })
    );
}

#[tokio::test]
async fn set_merge_nested_delete_is_a_leaf_mask_entry() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, set_merge("users/abc", json!({ "n": { "x": delete_field() } }))).await;
    assert_eq!(mask(&w).unwrap(), vec!["n.x"]);
    assert_eq!(w["update"]["fields"], json!({}));
}

#[tokio::test]
async fn set_merge_quotes_nested_segments() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, set_merge("users/abc", json!({ "a-b": { "c d": 1, "ok": increment(1) } }))).await;
    assert_eq!(mask(&w).unwrap(), vec!["`a-b`.`c d`"]);
    assert_eq!(sorted_transforms(&w)[0]["fieldPath"], json!("`a-b`.ok"));
}

#[tokio::test]
async fn set_merge_with_only_sentinels_keeps_other_fields() {
    // Without an `updateMask` the write would replace the whole document.
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, set_merge("users/abc", json!({ "n": increment(1), "t": server_timestamp() }))).await;
    assert_eq!(mask(&w), Some(vec![]), "an update mask (empty) must be present: {w}");
    assert_eq!(sorted_transforms(&w).len(), 2);
}

#[tokio::test]
async fn set_merge_delete_field_is_a_mask_entry_without_value() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, set_merge("users/abc", json!({ "gone": delete_field(), "keep": 1 }))).await;
    assert_eq!(mask(&w).unwrap(), vec!["gone", "keep"]);
    assert_eq!(w["update"]["fields"], json!({ "keep": { "integerValue": "1" } }));
}

#[tokio::test]
async fn merge_of_nested_transform_does_not_mask_the_parent() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, set_merge("users/abc", json!({ "stats": { "seen": server_timestamp(), "hits": increment(2) }, "x": 1 }))).await;
    assert_eq!(mask(&w).unwrap(), vec!["x"], "masking `stats` would wipe the map before the transforms run");
    assert_eq!(
        sorted_transforms(&w),
        vec![
            json!({ "fieldPath": "stats.hits", "increment": { "integerValue": "2" } }),
            json!({ "fieldPath": "stats.seen", "setToServerValue": "REQUEST_TIME" })
        ]
    );
}

#[tokio::test]
async fn update_uses_dotted_paths_and_requires_existence() {
    let (fake, store) = setup();
    let w = commit_ok(
        &store,
        &fake,
        Write::Update { path: "users/abc".into(), fields: json!({ "a.b.c": 1, "plain": "v", "m": { "k": 2 }, "gone.x": delete_field(), "a-b.c d": 5 }) },
    )
    .await;
    assert_eq!(mask(&w).unwrap(), vec!["`a-b`.`c d`", "a.b.c", "gone.x", "m", "plain"]);
    assert_eq!(w["currentDocument"], json!({ "exists": true }));
    assert_eq!(
        w["update"]["fields"],
        json!({
            "a": { "mapValue": { "fields": { "b": { "mapValue": { "fields": { "c": { "integerValue": "1" } } } } } } },
            "plain": { "stringValue": "v" },
            "m": { "mapValue": { "fields": { "k": { "integerValue": "2" } } } },
            "a-b": { "mapValue": { "fields": { "c d": { "integerValue": "5" } } } }
        })
    );
}

#[tokio::test]
async fn update_with_only_transforms_has_empty_mask_and_exists_precondition() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, Write::Update { path: "users/abc".into(), fields: json!({ "meta.n": increment(-3) }) }).await;
    assert_eq!(mask(&w), Some(vec![]));
    assert_eq!(w["currentDocument"], json!({ "exists": true }));
    assert_eq!(sorted_transforms(&w), vec![json!({ "fieldPath": "meta.n", "increment": { "integerValue": "-3" } })]);
    assert_eq!(w["update"]["fields"], json!({}));
}

#[tokio::test]
async fn create_has_exists_false_and_no_mask() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, Write::Create { path: "users/abc".into(), data: json!({ "a": 1 }) }).await;
    assert_eq!(w["currentDocument"], json!({ "exists": false }));
    assert!(mask(&w).is_none());
}

#[tokio::test]
async fn delete_write_is_the_document_name() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, Write::Delete { path: "users/u1/tokens/t".into() }).await;
    assert_eq!(w, json!({ "delete": name("users/u1/tokens/t") }));
}

#[tokio::test]
async fn each_sentinel_becomes_a_field_transform() {
    let (fake, store) = setup();
    let w = commit_ok(
        &store,
        &fake,
        set_replace(
            "users/abc",
            json!({
                "ts": server_timestamp(),
                "inc": increment(5),
                "union": array_union(vec![json!("a"), json!(2), json!({ "$timestamp": "2026-01-01T00:00:00Z" })]),
                "rem": array_remove(vec![json!("b")]),
                "plain": 1
            }),
        ),
    )
    .await;
    assert_eq!(
        sorted_transforms(&w),
        vec![
            json!({ "fieldPath": "inc", "increment": { "integerValue": "5" } }),
            json!({ "fieldPath": "rem", "removeAllFromArray": { "values": [{ "stringValue": "b" }] } }),
            json!({ "fieldPath": "ts", "setToServerValue": "REQUEST_TIME" }),
            json!({ "fieldPath": "union", "appendMissingElements": { "values": [
                { "stringValue": "a" }, { "integerValue": "2" }, { "timestampValue": "2026-01-01T00:00:00Z" } ] } }),
        ]
    );
    assert_eq!(w["update"]["fields"], json!({ "plain": { "integerValue": "1" } }));
    assert!(w.get("updateTransforms").unwrap().is_array(), "camelCase `updateTransforms`");
}

#[tokio::test]
async fn transform_field_path_is_quoted_when_needed() {
    let (fake, store) = setup();
    let w = commit_ok(&store, &fake, set_replace("users/abc", json!({ "a-b": { "c": increment(1) }, "1x": server_timestamp() }))).await;
    let paths: Vec<String> = sorted_transforms(&w).iter().map(|t| t["fieldPath"].as_str().unwrap().to_string()).collect();
    assert_eq!(paths, vec!["`1x`", "`a-b`.c"]);
}

#[tokio::test]
async fn multiple_writes_keep_their_order() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 200, "{}");
    store
        .batch(vec![
            Write::Delete { path: "a/1".into() },
            set_replace("a/2", json!({ "x": 1 })),
            Write::Create { path: "a/3".into(), data: json!({}) },
        ])
        .await
        .unwrap();
    let w = writes(&fake);
    assert_eq!(w.len(), 3);
    assert!(w[0].get("delete").is_some());
    assert_eq!(w[1]["update"]["name"], json!(name("a/2")));
    assert_eq!(w[2]["currentDocument"], json!({ "exists": false }));
}

#[tokio::test]
async fn empty_commit_sends_nothing() {
    let (fake, store) = setup();
    assert!(store.commit(vec![], vec![]).await.unwrap());
    assert_eq!(request_count(&fake), 0);
}

// ------------------------------------------------------------ preconditions

#[tokio::test]
async fn precondition_on_written_path_goes_on_that_write() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 200, "{}");
    let ok = store
        .commit(
            vec![set_replace("users/abc", json!({ "a": 2 })), Write::Delete { path: "users/del".into() }],
            vec![
                Precondition { path: "users/abc".into(), version: Some("2026-12-01T10:00:00.500000Z".into()) },
                Precondition { path: "users/del".into(), version: Some("2026-12-02T10:00:00Z".into()) },
            ],
        )
        .await
        .unwrap();
    assert!(ok);
    let w = writes(&fake);
    assert_eq!(w.len(), 2, "no extra verify writes");
    assert_eq!(w[0]["currentDocument"], json!({ "updateTime": "2026-12-01T10:00:00.500000Z" }));
    assert_eq!(w[1], json!({ "delete": name("users/del"), "currentDocument": { "updateTime": "2026-12-02T10:00:00Z" } }));
}

#[tokio::test]
async fn precondition_on_unwritten_path_becomes_verify() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 200, "{}");
    store
        .commit(
            vec![set_replace("users/abc", json!({ "a": 2 }))],
            vec![
                Precondition { path: "users/other".into(), version: None },
                Precondition { path: "users/third".into(), version: Some("2026-12-01T10:00:00Z".into()) },
            ],
        )
        .await
        .unwrap();
    let w = writes(&fake);
    assert_eq!(w.len(), 3);
    assert_eq!(w[1], json!({ "verify": name("users/other"), "currentDocument": { "exists": false } }));
    assert_eq!(w[2], json!({ "verify": name("users/third"), "currentDocument": { "updateTime": "2026-12-01T10:00:00Z" } }));
}

#[tokio::test]
async fn precondition_only_commit_sends_verify_writes() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 200, "{}");
    assert!(store.commit(vec![], vec![Precondition { path: "users/a".into(), version: None }]).await.unwrap());
    assert_eq!(writes(&fake), vec![json!({ "verify": name("users/a"), "currentDocument": { "exists": false } })]);
}

#[tokio::test]
async fn precondition_on_update_write_keeps_a_valid_condition() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 200, "{}");
    store
        .commit(
            vec![Write::Update { path: "users/abc".into(), fields: json!({ "a": 1 }) }],
            vec![Precondition { path: "users/abc".into(), version: Some("v1".into()) }],
        )
        .await
        .unwrap();
    // exactly one currentDocument; updateTime implies existence
    assert_eq!(writes(&fake)[0]["currentDocument"], json!({ "updateTime": "v1" }));
    assert_eq!(mask(&writes(&fake)[0]).unwrap(), vec!["a"]);
}

// ------------------------------------------------------------ error mapping

fn err_body(code: u16, status: &str, message: &str) -> String {
    json!({ "error": { "code": code, "message": message, "status": status } }).to_string()
}

#[tokio::test]
async fn stale_update_time_is_ok_false() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 400, &err_body(400, "FAILED_PRECONDITION", "the stored version does not match the required base version"));
    let ok = store
        .commit(vec![set_replace("users/abc", json!({}))], vec![Precondition { path: "users/abc".into(), version: Some("old".into()) }])
        .await
        .unwrap();
    assert!(!ok);
}

#[tokio::test]
async fn aborted_with_preconditions_is_ok_false() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 409, &err_body(409, "ABORTED", "too much contention on these documents"));
    let ok = store
        .commit(vec![set_replace("users/abc", json!({}))], vec![Precondition { path: "users/abc".into(), version: Some("v".into()) }])
        .await
        .unwrap();
    assert!(!ok);
}

#[tokio::test]
async fn must_not_exist_precondition_failing_with_already_exists_is_ok_false() {
    // Firestore answers a failed `exists: false` condition with 409 ALREADY_EXISTS.
    let (fake, store) = setup();
    fake.respond(&commit_url(), 409, &err_body(409, "ALREADY_EXISTS", "Document already exists"));
    let on_write = store
        .commit(vec![set_replace("users/abc", json!({}))], vec![Precondition { path: "users/abc".into(), version: None }])
        .await;
    assert!(matches!(on_write, Ok(false)), "{on_write:?}");
    let on_verify = store.commit(vec![], vec![Precondition { path: "users/abc".into(), version: None }]).await;
    assert!(matches!(on_verify, Ok(false)), "{on_verify:?}");
}

#[tokio::test]
async fn deleted_document_with_version_precondition_is_ok_false() {
    // The document the caller read is gone: the read-modify-write must retry, not fail.
    let (fake, store) = setup();
    fake.respond(&commit_url(), 404, &err_body(404, "NOT_FOUND", "No document to update"));
    let ok = store
        .commit(vec![set_replace("users/abc", json!({}))], vec![Precondition { path: "users/abc".into(), version: Some("v".into()) }])
        .await;
    assert!(matches!(ok, Ok(false)), "{ok:?}");
}

#[tokio::test]
async fn create_conflict_variants() {
    let (fake, store) = setup();
    let w = || vec![Write::Create { path: "users/abc".into(), data: json!({}) }];
    fake.respond(&commit_url(), 409, &err_body(409, "ALREADY_EXISTS", "exists"));
    assert!(matches!(store.commit(w(), vec![]).await, Err(AppError::Conflict(m)) if m == "exists"));
    // status field missing: HTTP 409 alone is enough
    fake.respond(&commit_url(), 409, "{}");
    assert!(matches!(store.commit(w(), vec![]).await, Err(AppError::Conflict(_))));
    assert!(!store.create("users/abc", json!({})).await.unwrap());
}

#[tokio::test]
async fn update_missing_document_is_not_found() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 404, &err_body(404, "NOT_FOUND", "no document to update"));
    assert!(matches!(store.update("users/x", json!({ "a": 1 })).await, Err(AppError::NotFound(_))));
}

#[tokio::test]
async fn already_exists_on_a_plain_set_is_a_store_error() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 409, &err_body(409, "ALREADY_EXISTS", "x"));
    assert!(matches!(store.set("users/x", json!({})).await, Err(AppError::Store(_))));
}

#[tokio::test]
async fn aborted_without_preconditions_is_an_error_not_false() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 409, &err_body(409, "ABORTED", "contention"));
    assert!(store.commit(vec![set_replace("users/x", json!({}))], vec![]).await.is_err());
}

#[tokio::test]
async fn permission_denied_and_server_errors_are_store_errors() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 403, &err_body(403, "PERMISSION_DENIED", "Missing or insufficient permissions."));
    let e = store.set("users/x", json!({})).await.unwrap_err();
    assert!(matches!(&e, AppError::Store(m) if m.contains("403") && m.contains("Missing or insufficient")), "{e:?}");
    fake.respond(&commit_url(), 500, "<html>oops</html>");
    let e = store.set("users/x", json!({})).await.unwrap_err();
    assert!(matches!(&e, AppError::Store(m) if m.contains("500")), "{e:?}");
    let url = format!("{}/users/x", root());
    fake.respond(&url, 403, &err_body(403, "PERMISSION_DENIED", "denied"));
    assert!(matches!(store.get_doc("users/x").await, Err(AppError::Store(_))));
    fake.respond(&url, 500, "");
    assert!(store.get_doc("users/x").await.is_err());
    fake.respond(&url, 200, "garbage");
    assert!(store.get_doc("users/x").await.is_err());
}

#[tokio::test]
async fn transport_errors_propagate_from_every_call() {
    let (fake, store) = setup();
    fake.fail(&commit_url(), "connection reset");
    fake.fail(&format!("{}/users/x", root()), "dns");
    assert!(matches!(store.set("users/x", json!({})).await, Err(AppError::Upstream(_))));
    assert!(matches!(store.get_doc("users/x").await, Err(AppError::Upstream(_))));
    assert!(matches!(store.commit(vec![set_replace("a/b", json!({}))], vec![Precondition { path: "a/b".into(), version: None }]).await, Err(AppError::Upstream(_))));
}

// ------------------------------------------------------------ add, auth, timeouts

#[tokio::test]
async fn add_generates_distinct_ids_in_nested_collections() {
    let (fake, store) = setup();
    fake.respond(&commit_url(), 200, "{}");
    let a = store.add("users/u1/tokens", json!({ "a": 1 })).await.unwrap();
    let b = store.add("users/u1/tokens", json!({ "a": 1 })).await.unwrap();
    assert_ne!(a, b);
    let (col, id) = a.rsplit_once('/').unwrap();
    assert_eq!(col, "users/u1/tokens");
    assert_eq!(id.len(), 20);
    assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
}

struct RecordingTokens(Mutex<Vec<Vec<String>>>);
#[async_trait]
impl AccessTokens for RecordingTokens {
    async fn access_token(&self, scopes: &[&str]) -> AppResult<String> {
        self.0.lock().unwrap().push(scopes.iter().map(|s| s.to_string()).collect());
        Ok("rec-token".into())
    }
    fn project_id(&self) -> String {
        PROJECT.into()
    }
}

#[tokio::test]
async fn bearer_token_scope_content_type_and_timeout() {
    let fake = Arc::new(FakeHttp::new());
    let tokens = Arc::new(RecordingTokens(Mutex::new(vec![])));
    let store = FirestoreRest::with_base_url(fake.clone(), tokens.clone(), BASE);
    fake.respond(&commit_url(), 200, "{}");
    fake.respond(&format!("{}:runQuery", root()), 200, "[]");
    fake.respond(&format!("{}:runAggregationQuery", root()), 200, r#"[{"result":{"aggregateFields":{"count":{"integerValue":"1"}}}}]"#);
    store.set("a/b", json!({})).await.unwrap();
    store.list("a", Query::new()).await.unwrap();
    store.count("a", Query::new()).await.unwrap();
    let _ = store.get_doc("a/b").await;
    let scopes = tokens.0.lock().unwrap().clone();
    assert_eq!(scopes.len(), 4, "a token per request");
    for s in &scopes {
        assert_eq!(s, &vec!["https://www.googleapis.com/auth/datastore".to_string()]);
    }
    let requests = fake.requests.lock().unwrap();
    for r in requests.iter() {
        assert!(r.headers.iter().any(|(k, v)| k == "Authorization" && v == "Bearer rec-token"), "{}", r.url);
        assert!(r.timeout_ms.is_some_and(|t| t > 0));
        if r.method == "POST" {
            assert!(r.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.starts_with("application/json")));
        }
    }
}

#[tokio::test]
async fn token_failure_is_returned_and_nothing_is_sent() {
    struct Failing;
    #[async_trait]
    impl AccessTokens for Failing {
        async fn access_token(&self, _: &[&str]) -> AppResult<String> {
            Err(AppError::Upstream("token endpoint down".into()))
        }
        fn project_id(&self) -> String {
            PROJECT.into()
        }
    }
    let fake = Arc::new(FakeHttp::new());
    let store = FirestoreRest::with_base_url(fake.clone(), Arc::new(Failing), BASE);
    assert!(matches!(store.get_doc("a/b").await, Err(AppError::Upstream(_))));
    assert_eq!(request_count(&fake), 0);
}

#[tokio::test]
async fn production_base_url_is_used_by_default() {
    let fake = Arc::new(FakeHttp::new());
    let tokens = Arc::new(FakeAccessTokens { token: "t".into(), project: PROJECT.into() });
    let store = FirestoreRest::new(fake.clone(), tokens);
    let _ = store.get_doc("a/b").await;
    assert_eq!(
        last_url(&fake),
        format!("https://firestore.googleapis.com/v1/projects/{PROJECT}/databases/(default)/documents/a/b")
    );
}

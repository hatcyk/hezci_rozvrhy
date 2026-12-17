//! Firestore store over the Cloud Firestore REST API v1 (database `(default)`).
//!
//! Replaces `firebase-admin` (`admin.firestore()`): every call is an HTTPS request
//! sent through `ports::HttpFetch`, authorized with a service-account access token
//! from `ports::AccessTokens`. The sentinels of `store` become field transforms and
//! a `Precondition` becomes a `currentDocument` condition.
use crate::error::{AppError, AppResult};
use crate::ports::{AccessTokens, HttpFetch, HttpRequest, HttpResponse};
use crate::store::{Dir, Doc, Op, Precondition, Query, Store, Write};
use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::sync::Arc;

const DEFAULT_BASE_URL: &str = "https://firestore.googleapis.com/v1";
const SCOPE: &str = "https://www.googleapis.com/auth/datastore";
const DATABASE: &str = "(default)";
const REQUEST_TIMEOUT_MS: u64 = 30_000;
const ID_LENGTH: usize = 20;

/// Firestore over REST. Build it with the production HTTP client and the service-account tokens.
pub struct FirestoreRest {
    http: Arc<dyn HttpFetch>,
    tokens: Arc<dyn AccessTokens>,
    base_url: String,
}

impl FirestoreRest {
    /// Store against the production endpoint `https://firestore.googleapis.com/v1`.
    pub fn new(http: Arc<dyn HttpFetch>, tokens: Arc<dyn AccessTokens>) -> Self {
        Self::with_base_url(http, tokens, DEFAULT_BASE_URL)
    }

    /// Store against another endpoint (tests pass a fake base URL).
    pub fn with_base_url(http: Arc<dyn HttpFetch>, tokens: Arc<dyn AccessTokens>, base_url: impl Into<String>) -> Self {
        Self { http, tokens, base_url: base_url.into().trim_end_matches('/').to_string() }
    }

    /// `{base}/projects/{project}/databases/(default)/documents`
    fn documents_url(&self) -> String {
        format!("{}/{}/documents", self.base_url, self.database_name())
    }

    /// `projects/{project}/databases/(default)`, the prefix of every document name.
    fn database_name(&self) -> String {
        format!("projects/{}/databases/{DATABASE}", self.tokens.project_id())
    }

    fn doc_name(&self, path: &str) -> String {
        format!("{}/documents/{path}", self.database_name())
    }

    /// `.../documents[/parent]:verb`; the parent of a nested collection is the document above it.
    fn query_url(&self, collection: &str, verb: &str) -> String {
        match split_collection(collection).0 {
            Some(parent) => format!("{}/{}:{verb}", self.documents_url(), encode_path(parent)),
            None => format!("{}:{verb}", self.documents_url()),
        }
    }

    async fn send(&self, method: &str, url: String, body: Option<Value>) -> AppResult<HttpResponse> {
        let token = self.tokens.access_token(&[SCOPE]).await?;
        let mut request = HttpRequest { method: method.to_string(), url, timeout_ms: Some(REQUEST_TIMEOUT_MS), ..Default::default() }
            .header("Authorization", &format!("Bearer {token}"));
        if let Some(body) = body {
            request = request.header("Content-Type", "application/json");
            request.body = Some(body.to_string());
        }
        self.http.send(request).await
    }
}

#[async_trait]
impl Store for FirestoreRest {
    async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
        let url = format!("{}/{}", self.documents_url(), encode_path(path));
        let resp = self.send("GET", url, None).await?;
        if resp.status == 404 {
            return Ok(None);
        }
        doc_from_json(&read_json(&resp)?).map(Some)
    }

    async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
        let url = self.query_url(collection, "runQuery");
        let body = json!({ "structuredQuery": structured_query(collection, &query, true) });
        let rows = read_json(&self.send("POST", url, Some(body)).await?)?;
        let rows = rows.as_array().ok_or_else(|| AppError::Store("runQuery: response is not an array".into()))?;
        rows.iter().filter_map(|row| row.get("document")).map(doc_from_json).collect()
    }

    async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
        let url = self.query_url(collection, "runAggregationQuery");
        let body = json!({
            "structuredQuery": structured_query(collection, &query, false),
            "aggregations": [{ "alias": "count", "count": {} }],
        });
        let rows = read_json(&self.send("POST", url, Some(body)).await?)?;
        rows.as_array()
            .and_then(|rows| rows.first())
            .and_then(|row| row.pointer("/result/aggregateFields/count/integerValue"))
            .and_then(Value::as_str)
            .and_then(|n| n.parse::<usize>().ok())
            .ok_or_else(|| AppError::Store("runAggregationQuery: no count in response".into()))
    }

    async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
        if writes.is_empty() && preconditions.is_empty() {
            return Ok(true);
        }
        let has_create = writes.iter().any(|w| matches!(w, Write::Create { .. }));
        let has_update = writes.iter().any(|w| matches!(w, Write::Update { .. }));
        let mut encoded: Vec<(&str, Map<String, Value>)> = writes.iter().map(|w| (write_path(w), self.write_json(w))).collect();

        // A precondition goes on the write of the same document; otherwise it gets its own `verify` write.
        let mut verifies = Vec::new();
        for p in &preconditions {
            let condition = match &p.version {
                Some(update_time) => json!({ "updateTime": update_time }),
                None => json!({ "exists": false }),
            };
            match encoded.iter_mut().find(|(path, _)| *path == p.path.as_str()) {
                Some((_, write)) => {
                    write.insert("currentDocument".into(), condition);
                }
                None => verifies.push(json!({ "verify": self.doc_name(&p.path), "currentDocument": condition })),
            }
        }
        let mut all: Vec<Value> = encoded.into_iter().map(|(_, write)| Value::Object(write)).collect();
        all.extend(verifies);

        let url = format!("{}:commit", self.documents_url());
        let resp = self.send("POST", url, Some(json!({ "writes": all }))).await?;
        if (200..300).contains(&resp.status) {
            return Ok(true);
        }
        let (status, message) = api_error_parts(&resp);
        if !preconditions.is_empty() && matches!(status.as_str(), "FAILED_PRECONDITION" | "ABORTED") {
            return Ok(false);
        }
        if has_create && (status == "ALREADY_EXISTS" || resp.status == 409) {
            return Err(AppError::Conflict(message));
        }
        if has_update && (status == "NOT_FOUND" || resp.status == 404) {
            return Err(AppError::NotFound(message));
        }
        Err(AppError::Store(format!("Firestore HTTP {} {status}: {message}", resp.status)))
    }

    async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
        let path = format!("{collection}/{}", random_id());
        self.commit(vec![Write::Create { path: path.clone(), data }], vec![]).await?;
        Ok(path)
    }
}

impl FirestoreRest {
    /// One entry of `writes` of a commit request.
    fn write_json(&self, write: &Write) -> Map<String, Value> {
        match write {
            Write::Set { path, data, merge } => self.update_write(path, encode_entries(entries(data, false)), *merge),
            Write::Create { path, data } => {
                let mut w = self.update_write(path, encode_entries(entries(data, false)), false);
                w.insert("currentDocument".into(), json!({ "exists": false }));
                w
            }
            Write::Update { path, fields } => {
                let mut w = self.update_write(path, encode_entries(entries(fields, true)), true);
                w.insert("currentDocument".into(), json!({ "exists": true }));
                w
            }
            Write::Delete { path } => {
                let mut w = Map::new();
                w.insert("delete".into(), self.doc_name(path).into());
                w
            }
        }
    }

    fn update_write(&self, path: &str, encoded: Encoded, with_mask: bool) -> Map<String, Value> {
        let mut w = Map::new();
        let fields = to_fields(&Value::Object(encoded.fields));
        w.insert("update".into(), json!({ "name": self.doc_name(path), "fields": fields }));
        if with_mask {
            w.insert("updateMask".into(), json!({ "fieldPaths": encoded.mask }));
        }
        if !encoded.transforms.is_empty() {
            w.insert("updateTransforms".into(), Value::Array(encoded.transforms));
        }
        w
    }
}

// ---------------------------------------------------------------- requests

/// Path of the document a write targets.
fn write_path(write: &Write) -> &str {
    match write {
        Write::Set { path, .. } | Write::Update { path, .. } | Write::Create { path, .. } | Write::Delete { path } => path,
    }
}

/// `StructuredQuery` of a collection query. `select` is left out for counts.
fn structured_query(collection: &str, query: &Query, with_select: bool) -> Value {
    let (_, collection_id) = split_collection(collection);
    let mut sq = Map::new();
    sq.insert("from".into(), json!([{ "collectionId": collection_id }]));

    let mut filters: Vec<Value> = query
        .filters
        .iter()
        .map(|(field, op, value)| {
            json!({ "fieldFilter": {
                "field": { "fieldPath": field_path_of(field) },
                "op": op_name(*op),
                "value": to_firestore_value(value),
            } })
        })
        .collect();
    if !filters.is_empty() {
        let filter = if filters.len() == 1 {
            filters.remove(0)
        } else {
            json!({ "compositeFilter": { "op": "AND", "filters": filters } })
        };
        sq.insert("where".into(), filter);
    }

    if !query.order_by.is_empty() {
        let order: Vec<Value> = query
            .order_by
            .iter()
            .map(|(field, dir)| {
                let direction = if *dir == Dir::Desc { "DESCENDING" } else { "ASCENDING" };
                json!({ "field": { "fieldPath": field_path_of(field) }, "direction": direction })
            })
            .collect();
        sq.insert("orderBy".into(), Value::Array(order));
    }
    // `before: false` starts just after the cursor values (start_after semantics).
    if let Some(cursor) = &query.start_after {
        sq.insert("startAt".into(), json!({ "values": to_values(cursor), "before": false }));
    }
    if let Some(n) = query.limit {
        sq.insert("limit".into(), json!(n));
    }
    if let Some(fields) = query.select.as_ref().filter(|_| with_select) {
        let paths: Vec<Value> = fields.iter().map(|f| json!({ "fieldPath": field_path_of(f) })).collect();
        sq.insert("select".into(), json!({ "fields": paths }));
    }
    Value::Object(sq)
}

fn op_name(op: Op) -> &'static str {
    match op {
        Op::Eq => "EQUAL",
        Op::Ne => "NOT_EQUAL",
        Op::Lt => "LESS_THAN",
        Op::Le => "LESS_THAN_OR_EQUAL",
        Op::Gt => "GREATER_THAN",
        Op::Ge => "GREATER_THAN_OR_EQUAL",
        Op::ArrayContains => "ARRAY_CONTAINS",
        Op::In => "IN",
    }
}

/// ("users/abc", "tokens") for "users/abc/tokens"; (None, "users") for "users".
fn split_collection(collection: &str) -> (Option<&str>, &str) {
    match collection.rsplit_once('/') {
        Some((parent, id)) => (Some(parent), id),
        None => (None, collection),
    }
}

/// Percent-encodes each segment of a slash path.
fn encode_path(path: &str) -> String {
    path.split('/').map(|s| urlencoding::encode(s).into_owned()).collect::<Vec<_>>().join("/")
}

fn random_id() -> String {
    uuid::Uuid::new_v4().simple().to_string().chars().take(ID_LENGTH).collect()
}

/// A document of a REST response (`{name, fields, updateTime}`).
fn doc_from_json(doc: &Value) -> AppResult<Doc> {
    let name = doc
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::Store("Firestore document without name".into()))?;
    let (_, path) = name
        .split_once("/documents/")
        .ok_or_else(|| AppError::Store(format!("unexpected document name: {name}")))?;
    Ok(Doc {
        path: path.to_string(),
        id: path.rsplit('/').next().unwrap_or(path).to_string(),
        data: from_fields(doc.get("fields").unwrap_or(&Value::Null)),
        version: doc.get("updateTime").and_then(Value::as_str).unwrap_or_default().to_string(),
    })
}

/// Body of a successful response, or the store error of a failed one.
fn read_json(resp: &HttpResponse) -> AppResult<Value> {
    if !(200..300).contains(&resp.status) {
        let (status, message) = api_error_parts(resp);
        return Err(AppError::Store(format!("Firestore HTTP {} {status}: {message}", resp.status)));
    }
    serde_json::from_str(&resp.body).map_err(|e| AppError::Store(format!("invalid Firestore response: {e}")))
}

/// `(error.status, error.message)` of a failed call; the raw body as message if it has no error object.
fn api_error_parts(resp: &HttpResponse) -> (String, String) {
    let parsed: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
    let error = parsed.get("error");
    let status = error.and_then(|e| e.get("status")).and_then(Value::as_str).unwrap_or_default().to_string();
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| resp.body.clone(), str::to_string);
    (status, message)
}

// ---------------------------------------------------------------- write encoding

/// Encoded fields of one write: plain values, field transforms and the update mask.
#[derive(Default)]
struct Encoded {
    fields: Map<String, Value>,
    transforms: Vec<Value>,
    mask: Vec<String>,
}

/// `(field path segments, value)` per key of a document or update.
/// Keys of an update are dotted field paths; keys of a document are literal names.
fn entries(data: &Value, dotted: bool) -> Vec<(Vec<String>, &Value)> {
    data.as_object()
        .map(|map| {
            map.iter()
                .map(|(key, value)| {
                    let segments: Vec<String> = if dotted { key.split('.').map(str::to_string).collect() } else { vec![key.clone()] };
                    (segments, value)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Splits sentinels off the data. Transform-only entries stay out of the mask,
/// so they do not delete the field before the transform runs. A delete is a mask
/// entry without a field.
fn encode_entries(entries: Vec<(Vec<String>, &Value)>) -> Encoded {
    let mut encoded = Encoded::default();
    for (segments, value) in entries {
        if !transform_only(value) {
            encoded.mask.push(field_path(&segments));
        }
        let mut path = segments.clone();
        if let Some(plain) = strip(value, &mut path, &mut encoded.transforms) {
            insert_plain(&mut encoded.fields, &segments, plain);
        }
    }
    encoded
}

/// Value without its sentinels; the transforms are pushed with their full field path.
/// `None` when nothing is left to write (a transform or a delete).
fn strip(value: &Value, segments: &mut Vec<String>, transforms: &mut Vec<Value>) -> Option<Value> {
    if is_delete(value) {
        return None;
    }
    if let Some(transform) = transform_of(&field_path(segments), value) {
        transforms.push(transform);
        return None;
    }
    match value {
        Value::Object(map) if !map.contains_key("$timestamp") => {
            let mut plain = Map::new();
            for (key, child) in map {
                segments.push(key.clone());
                if let Some(v) = strip(child, segments, transforms) {
                    plain.insert(key.clone(), v);
                }
                segments.pop();
            }
            Some(Value::Object(plain))
        }
        other => Some(other.clone()),
    }
}

/// Puts a plain value at a (nested) field path of the fields being built.
fn insert_plain(root: &mut Map<String, Value>, segments: &[String], value: Value) {
    let Some((last, parents)) = segments.split_last() else {
        return;
    };
    let mut cur = root;
    for seg in parents {
        let entry = cur.entry(seg.clone()).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        let Some(next) = entry.as_object_mut() else {
            return;
        };
        cur = next;
    }
    cur.insert(last.clone(), value);
}

/// True if the value only holds sentinels (so its write needs no mask entry).
fn transform_only(value: &Value) -> bool {
    if is_delete(value) {
        return false;
    }
    if transform_of("", value).is_some() {
        return true;
    }
    match value {
        Value::Object(map) => !map.is_empty() && map.values().all(transform_only),
        _ => false,
    }
}

fn is_delete(value: &Value) -> bool {
    value.as_object().is_some_and(|m| m.contains_key("$delete"))
}

/// `FieldTransform` for a sentinel object (`store::server_timestamp`, `increment`, `array_union`, `array_remove`).
fn transform_of(path: &str, value: &Value) -> Option<Value> {
    let obj = value.as_object()?;
    let (kind, body) = if obj.contains_key("$serverTimestamp") {
        Some(("setToServerValue", json!("REQUEST_TIME")))
    } else if let Some(by) = obj.get("$increment") {
        Some(("increment", to_firestore_value(by)))
    } else if let Some(items) = obj.get("$arrayUnion").and_then(Value::as_array) {
        Some(("appendMissingElements", json!({ "values": to_values(items) })))
    } else {
        obj.get("$arrayRemove")
            .and_then(Value::as_array)
            .map(|items| ("removeAllFromArray", json!({ "values": to_values(items) })))
    }?;
    let mut out = Map::new();
    out.insert("fieldPath".into(), path.into());
    out.insert(kind.into(), body);
    Some(Value::Object(out))
}

/// Field path as Firestore expects it: segments outside `[A-Za-z0-9_]` (or starting
/// with a digit) are wrapped in backticks, with `\` and `` ` `` escaped.
pub fn field_path(segments: &[String]) -> String {
    segments
        .iter()
        .map(|s| {
            if is_plain_segment(s) {
                s.clone()
            } else {
                format!("`{}`", s.replace('\\', "\\\\").replace('`', "\\`"))
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn field_path_of(dotted: &str) -> String {
    let segments: Vec<String> = dotted.split('.').map(str::to_string).collect();
    field_path(&segments)
}

fn is_plain_segment(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// ---------------------------------------------------------------- value conversion

fn to_values(items: &[Value]) -> Vec<Value> {
    items.iter().map(to_firestore_value).collect()
}

/// Plain JSON value to a Firestore `Value`. `{"$timestamp": ...}` becomes a timestamp,
/// integers are sent as strings (`integerValue`), other numbers as `doubleValue`.
pub fn to_firestore_value(value: &Value) -> Value {
    match value {
        Value::Null => json!({ "nullValue": null }),
        Value::Bool(b) => json!({ "booleanValue": b }),
        Value::Number(n) => match n.as_i64() {
            Some(i) => json!({ "integerValue": i.to_string() }),
            None => json!({ "doubleValue": n }),
        },
        Value::String(s) => json!({ "stringValue": s }),
        Value::Array(items) => json!({ "arrayValue": { "values": to_values(items) } }),
        Value::Object(map) => match map.get("$timestamp").and_then(Value::as_str) {
            Some(raw) => json!({ "timestampValue": raw }),
            None => json!({ "mapValue": { "fields": to_fields(value) } }),
        },
    }
}

/// Firestore `Value` to plain JSON. Timestamps become `{"$timestamp": ...}`.
pub fn from_firestore_value(value: &Value) -> Value {
    let Some((kind, inner)) = value.as_object().and_then(|o| o.iter().next()) else {
        return Value::Null;
    };
    match kind.as_str() {
        "nullValue" => Value::Null,
        "booleanValue" => inner.clone(),
        "integerValue" => match inner {
            Value::String(s) => s.parse::<i64>().map_or(Value::Null, Value::from),
            Value::Number(n) => Value::Number(n.clone()),
            _ => Value::Null,
        },
        "doubleValue" => match inner {
            Value::Number(n) => Value::Number(n.clone()),
            _ => Value::Null,
        },
        "stringValue" => inner.clone(),
        "timestampValue" => json!({ "$timestamp": inner }),
        "arrayValue" => {
            let items = inner.get("values").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
            Value::Array(items.iter().map(from_firestore_value).collect())
        }
        "mapValue" => from_fields(inner.get("fields").unwrap_or(&Value::Null)),
        // bytes, references and geo points keep their REST form
        "bytesValue" | "referenceValue" | "geoPointValue" => inner.clone(),
        _ => Value::Null,
    }
}

/// Plain document data to the `fields` map of a Firestore document.
pub fn to_fields(data: &Value) -> Value {
    let mut out = Map::new();
    if let Some(map) = data.as_object() {
        for (key, value) in map {
            out.insert(key.clone(), to_firestore_value(value));
        }
    }
    Value::Object(out)
}

/// `fields` map of a Firestore document to plain document data.
pub fn from_fields(fields: &Value) -> Value {
    let mut out = Map::new();
    if let Some(map) = fields.as_object() {
        for (key, value) in map {
            out.insert(key.clone(), from_firestore_value(value));
        }
    }
    Value::Object(out)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{FakeAccessTokens, FakeHttp};
    use crate::store::{array_union, delete_field, increment, server_timestamp};

    const BASE: &str = "https://fs.test/v1";
    const PROJECT: &str = "demo-project";

    /// `.../documents` of the test project.
    fn root() -> String {
        format!("{BASE}/projects/{PROJECT}/databases/(default)/documents")
    }

    fn doc_name(path: &str) -> String {
        format!("projects/{PROJECT}/databases/(default)/documents/{path}")
    }

    fn setup() -> (Arc<FakeHttp>, FirestoreRest) {
        let fake = Arc::new(FakeHttp::new());
        let tokens = Arc::new(FakeAccessTokens { token: "tok-123".into(), project: PROJECT.into() });
        let store = FirestoreRest::with_base_url(fake.clone(), tokens, BASE);
        (fake, store)
    }

    /// Checks the last request (method, URL, bearer token) and returns its JSON body.
    fn sent(fake: &FakeHttp, method: &str, url: &str) -> Value {
        let requests = fake.requests.lock().unwrap();
        let req = requests.last().expect("a request was sent");
        assert_eq!(req.method, method);
        assert_eq!(req.url, url);
        assert!(req.headers.iter().any(|(k, v)| k == "Authorization" && v == "Bearer tok-123"));
        req.body.as_deref().map_or(Value::Null, |b| serde_json::from_str(b).expect("JSON body"))
    }

    #[test]
    fn value_round_trip() {
        let doc = json!({
            "a": null, "b": true, "c": 42, "d": -7, "e": 2.5, "f": "s",
            "g": [1, "x", { "h": false }],
            "i": { "$timestamp": "2026-12-17T10:00:00.000Z" },
            "j": {}, "k": [], "l-m": { "n": { "o": "deep" } }
        });
        let fields = to_fields(&doc);
        assert_eq!(fields["c"], json!({ "integerValue": "42" }));
        assert_eq!(fields["e"], json!({ "doubleValue": 2.5 }));
        assert_eq!(fields["i"], json!({ "timestampValue": "2026-12-17T10:00:00.000Z" }));
        assert_eq!(from_fields(&fields), doc);
    }

    #[test]
    fn field_paths_are_quoted_when_needed() {
        assert_eq!(field_path(&["a".into(), "b_1".into()]), "a.b_1");
        assert_eq!(field_path(&["a-b".into(), "c`d".into(), "1st".into()]), "`a-b`.`c\\`d`.`1st`");
    }

    #[tokio::test]
    async fn get_doc_found_and_missing() {
        let (fake, store) = setup();
        let url = format!("{}/users/abc", root());
        fake.respond(
            &url,
            200,
            &json!({
                "name": doc_name("users/abc"),
                "fields": { "n": { "integerValue": "3" }, "when": { "timestampValue": "2026-01-01T00:00:00Z" } },
                "createTime": "2026-01-01T00:00:00Z",
                "updateTime": "2026-01-02T00:00:00.123456Z"
            })
            .to_string(),
        );
        let doc = store.get_doc("users/abc").await.expect("get").expect("found");
        assert_eq!(doc.id, "abc");
        assert_eq!(doc.path, "users/abc");
        assert_eq!(doc.version, "2026-01-02T00:00:00.123456Z");
        assert_eq!(doc.data, json!({ "n": 3, "when": { "$timestamp": "2026-01-01T00:00:00Z" } }));
        assert_eq!(sent(&fake, "GET", &url), Value::Null);

        let missing = format!("{}/users/nobody", root());
        fake.respond(&missing, 404, r#"{"error":{"code":404,"status":"NOT_FOUND"}}"#);
        assert!(store.get_doc("users/nobody").await.expect("get").is_none());
    }

    #[tokio::test]
    async fn list_with_filter_order_and_limit() {
        let (fake, store) = setup();
        let url = format!("{}/users/abc:runQuery", root());
        fake.respond(
            &url,
            200,
            &json!([
                { "document": {
                    "name": doc_name("users/abc/tokens/t1"),
                    "fields": { "active": { "booleanValue": true }, "created": { "timestampValue": "2026-12-01T10:00:00Z" } },
                    "updateTime": "2026-12-01T10:00:00.5Z"
                  },
                  "readTime": "2026-12-17T00:00:00Z" },
                { "readTime": "2026-12-17T00:00:00Z" }
            ])
            .to_string(),
        );
        let query = Query::new().filter("active", Op::Eq, json!(true)).order("created", Dir::Desc).limit(5);
        let docs = store.list("users/abc/tokens", query).await.expect("list");
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].id, "t1");
        assert_eq!(docs[0].data, json!({ "active": true, "created": { "$timestamp": "2026-12-01T10:00:00Z" } }));

        let body = sent(&fake, "POST", &url);
        assert_eq!(
            body,
            json!({ "structuredQuery": {
                "from": [{ "collectionId": "tokens" }],
                "where": { "fieldFilter": { "field": { "fieldPath": "active" }, "op": "EQUAL", "value": { "booleanValue": true } } },
                "orderBy": [{ "field": { "fieldPath": "created" }, "direction": "DESCENDING" }],
                "limit": 5
            } })
        );
    }

    #[tokio::test]
    async fn count_uses_aggregation_query() {
        let (fake, store) = setup();
        let url = format!("{}:runAggregationQuery", root());
        fake.respond(&url, 200, r#"[{"result":{"aggregateFields":{"count":{"integerValue":"2"}}}}]"#);
        let n = store.count("users", Query::new().filter("n", Op::Gt, json!(1))).await.expect("count");
        assert_eq!(n, 2);
        let body = sent(&fake, "POST", &url);
        assert_eq!(body["aggregations"], json!([{ "alias": "count", "count": {} }]));
        assert_eq!(body["structuredQuery"]["from"], json!([{ "collectionId": "users" }]));
    }

    #[tokio::test]
    async fn set_merge_sends_top_level_mask_and_transforms() {
        let (fake, store) = setup();
        let url = format!("{}:commit", root());
        fake.respond(&url, 200, "{}");
        store
            .set_merge(
                "users/abc",
                json!({ "name": "x", "nested": { "k": 1 }, "gone": delete_field(), "count": increment(1) }),
            )
            .await
            .expect("merge");
        assert_eq!(
            sent(&fake, "POST", &url),
            json!({ "writes": [{
                "update": {
                    "name": doc_name("users/abc"),
                    "fields": { "name": { "stringValue": "x" }, "nested": { "mapValue": { "fields": { "k": { "integerValue": "1" } } } } }
                },
                "updateMask": { "fieldPaths": ["gone", "name", "nested"] },
                "updateTransforms": [{ "fieldPath": "count", "increment": { "integerValue": "1" } }]
            }] })
        );
    }

    #[tokio::test]
    async fn update_with_increment_and_server_time() {
        let (fake, store) = setup();
        let url = format!("{}:commit", root());
        fake.respond(&url, 200, "{}");
        store
            .update(
                "users/abc",
                json!({
                    "count": increment(2),
                    "meta.seen": server_timestamp(),
                    "tags": array_union(vec![json!("y")]),
                    "a-b": 1
                }),
            )
            .await
            .expect("update");
        assert_eq!(
            sent(&fake, "POST", &url),
            json!({ "writes": [{
                "update": { "name": doc_name("users/abc"), "fields": { "a-b": { "integerValue": "1" } } },
                "updateMask": { "fieldPaths": ["`a-b`"] },
                "updateTransforms": [
                    { "fieldPath": "count", "increment": { "integerValue": "2" } },
                    { "fieldPath": "meta.seen", "setToServerValue": "REQUEST_TIME" },
                    { "fieldPath": "tags", "appendMissingElements": { "values": [{ "stringValue": "y" }] } }
                ],
                "currentDocument": { "exists": true }
            }] })
        );
    }

    #[tokio::test]
    async fn create_on_existing_document_is_conflict() {
        let (fake, store) = setup();
        let url = format!("{}:commit", root());
        fake.respond(&url, 409, r#"{"error":{"code":409,"message":"Document already exists","status":"ALREADY_EXISTS"}}"#);
        let err = store
            .commit(vec![Write::Create { path: "users/abc".into(), data: json!({ "a": 1 }) }], vec![])
            .await;
        assert!(matches!(err, Err(AppError::Conflict(_))));
        assert_eq!(
            sent(&fake, "POST", &url)["writes"][0]["currentDocument"],
            json!({ "exists": false })
        );
        // the Store-level create reports it as Ok(false)
        assert!(!store.create("users/abc", json!({})).await.expect("create"));
    }

    #[tokio::test]
    async fn precondition_failure_is_ok_false() {
        let (fake, store) = setup();
        let url = format!("{}:commit", root());
        fake.respond(&url, 400, r#"{"error":{"code":400,"message":"precondition failed","status":"FAILED_PRECONDITION"}}"#);
        let ok = store
            .commit(
                vec![Write::Set { path: "users/abc".into(), data: json!({ "a": 2 }), merge: false }],
                vec![
                    Precondition { path: "users/abc".into(), version: Some("2026-12-01T10:00:00.500000Z".into()) },
                    Precondition { path: "users/other".into(), version: None },
                ],
            )
            .await
            .expect("commit");
        assert!(!ok);
        assert_eq!(
            sent(&fake, "POST", &url),
            json!({ "writes": [
                {
                    "update": { "name": doc_name("users/abc"), "fields": { "a": { "integerValue": "2" } } },
                    "currentDocument": { "updateTime": "2026-12-01T10:00:00.500000Z" }
                },
                { "verify": doc_name("users/other"), "currentDocument": { "exists": false } }
            ] })
        );
    }

    #[tokio::test]
    async fn update_of_missing_document_is_not_found() {
        let (fake, store) = setup();
        let url = format!("{}:commit", root());
        fake.respond(&url, 404, r#"{"error":{"code":404,"message":"No document","status":"NOT_FOUND"}}"#);
        let err = store.update("users/missing", json!({ "a": 1 })).await;
        assert!(matches!(err, Err(AppError::NotFound(_))));
    }

    #[tokio::test]
    async fn add_creates_document_with_generated_id() {
        let (fake, store) = setup();
        let url = format!("{}:commit", root());
        fake.respond(&url, 200, "{}");
        let path = store.add("users", json!({ "a": 1 })).await.expect("add");
        let (collection, id) = path.split_once('/').expect("collection/id");
        assert_eq!(collection, "users");
        assert_eq!(id.len(), ID_LENGTH);
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_eq!(
            sent(&fake, "POST", &url)["writes"][0],
            json!({
                "update": { "name": doc_name(&path), "fields": { "a": { "integerValue": "1" } } },
                "currentDocument": { "exists": false }
            })
        );
    }
}

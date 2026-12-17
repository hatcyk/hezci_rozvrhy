//! Firestore store over the Cloud Firestore REST API v1 (database `(default)`).
//!
//! Replaces `firebase-admin` (`admin.firestore()`): every call is an HTTPS request
//! sent through `ports::HttpFetch`, authorized with a service-account access token
//! from `ports::AccessTokens`. The sentinels of `store` become field transforms and
//! a `Precondition` becomes a `currentDocument` condition. Writes are encoded from the
//! same `store::WritePlan` the memory store applies, so both stores agree on what a
//! write does (deep merge, transforms, deletes).
use crate::error::{AppError, AppResult};
use crate::ports::{AccessTokens, HttpFetch, HttpRequest, HttpResponse};
use crate::store::{is_timestamp, Dir, Doc, Op, Precondition, Query, Store, Transform, Write, WritePlan};
use async_trait::async_trait;
use serde_json::{json, Map, Number, Value};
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
        let mut docs = Vec::new();
        for row in rows {
            stream_error(row)?;
            if let Some(doc) = row.get("document") {
                docs.push(doc_from_json(doc)?);
            }
        }
        Ok(docs)
    }

    async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
        let url = self.query_url(collection, "runAggregationQuery");
        let body = json!({
            "structuredQuery": structured_query(collection, &query, false),
            "aggregations": [{ "alias": "count", "count": {} }],
        });
        let rows = read_json(&self.send("POST", url, Some(body)).await?)?;
        let rows = rows.as_array().map(Vec::as_slice).unwrap_or_default();
        for row in rows {
            stream_error(row)?;
        }
        rows.first()
            .and_then(|row| row.pointer("/result/aggregateFields/count/integerValue"))
            .and_then(|n| match n {
                Value::String(s) => s.parse::<usize>().ok(),
                other => other.as_u64().and_then(|n| usize::try_from(n).ok()),
            })
            .ok_or_else(|| AppError::Store("runAggregationQuery: no count in response".into()))
    }

    async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
        if writes.is_empty() && preconditions.is_empty() {
            return Ok(true);
        }
        if let Some(p) = preconditions.iter().find(|p| p.version.as_deref() == Some("")) {
            // e.g. a document read with `select` that came back without `updateTime`
            return Err(AppError::Store(format!("precondition on {} has no version", p.path)));
        }
        let mut encoded: Vec<(&str, Map<String, Value>)> = writes.iter().map(|w| (write_path(w), self.write_json(w))).collect();

        // A precondition goes on the first write of its document, which sees the document as
        // it was before the commit; a document the commit does not write gets a `verify` write.
        // A precondition that contradicts the write's own condition (an `Update` of a document
        // that must not exist, a `Create` with a version) is checked by a `verify` placed first.
        let mut leading = Vec::new();
        let mut verifies = Vec::new();
        for p in &preconditions {
            let condition = match &p.version {
                Some(update_time) => json!({ "updateTime": update_time }),
                None => json!({ "exists": false }),
            };
            let verify = json!({ "verify": self.doc_name(&p.path), "currentDocument": condition });
            let Some((_, write)) = encoded.iter_mut().find(|(path, _)| *path == p.path.as_str()) else {
                verifies.push(verify);
                continue;
            };
            match write.get("currentDocument") {
                None => {
                    write.insert("currentDocument".into(), condition);
                }
                Some(own) if *own == condition => {}
                // `updateTime` implies that the document exists
                Some(own) if *own == json!({ "exists": true }) && p.version.is_some() => {
                    write.insert("currentDocument".into(), condition);
                }
                Some(_) => leading.push(verify),
            }
        }
        // TODO(emulator): verify that a commit may hold a `verify` and a write of the same
        // document, and that each write's condition is checked against the result of the
        // writes before it in the same commit (the memory store does both).
        let mut all = leading;
        all.extend(encoded.into_iter().map(|(_, write)| Value::Object(write)));
        all.extend(verifies);

        let url = format!("{}:commit", self.documents_url());
        let resp = self.send("POST", url, Some(json!({ "writes": all }))).await?;
        if (200..300).contains(&resp.status) {
            return Ok(true);
        }
        self.commit_failure(&resp, &writes, &preconditions)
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
            Write::Set { path, data, merge } => self.update_write(path, WritePlan::set(data, *merge)),
            Write::Create { path, data } => {
                let mut w = self.update_write(path, WritePlan::set(data, false));
                w.insert("currentDocument".into(), json!({ "exists": false }));
                w
            }
            Write::Update { path, fields } => {
                let mut w = self.update_write(path, WritePlan::update(fields));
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

    /// `update` write: fields, the mask (absent = replace the document; a masked path
    /// without a value is deleted) and the transforms.
    fn update_write(&self, path: &str, plan: WritePlan) -> Map<String, Value> {
        let mut w = Map::new();
        let fields = to_fields(&Value::Object(plan.fields));
        w.insert("update".into(), json!({ "name": self.doc_name(path), "fields": fields }));
        if let Some(mask) = &plan.mask {
            let paths: Vec<String> = mask.iter().map(|p| field_path(p)).collect();
            w.insert("updateMask".into(), json!({ "fieldPaths": paths }));
        }
        if !plan.transforms.is_empty() {
            let transforms = plan.transforms.iter().map(|(p, t)| transform_json(&field_path(p), t)).collect();
            w.insert("updateTransforms".into(), Value::Array(transforms));
        }
        w
    }

    /// Error of a failed commit, mapped to what the memory store reports for the same case:
    /// a failed precondition is `Ok(false)`, a `Create` of an existing document is
    /// `Conflict`, an `Update` of a missing one is `NotFound`.
    fn commit_failure(&self, resp: &HttpResponse, writes: &[Write], preconditions: &[Precondition]) -> AppResult<bool> {
        let (status, message) = api_error_parts(resp);
        let is = |code: &str, http: u16| status == code || (status.is_empty() && resp.status == http);
        if !preconditions.is_empty() && matches!(status.as_str(), "FAILED_PRECONDITION" | "ABORTED") {
            return Ok(false);
        }
        // TODO(emulator): check the statuses of failed conditions: `exists: false` ->
        // ALREADY_EXISTS (409), `exists: true` or `updateTime` on a missing document ->
        // NOT_FOUND (404), stale `updateTime` -> FAILED_PRECONDITION (400), and that the
        // message names the document (`blame` uses it when the commit is ambiguous).
        if is("ALREADY_EXISTS", 409) {
            let guarded: Vec<&str> = preconditions.iter().filter(|p| p.version.is_none()).map(|p| p.path.as_str()).collect();
            let plain: Vec<&str> = writes
                .iter()
                .filter_map(|w| match w {
                    Write::Create { path, .. } if !guarded.contains(&path.as_str()) => Some(path.as_str()),
                    _ => None,
                })
                .collect();
            match self.blame(&message, &guarded, &plain) {
                Some(true) => return Ok(false),
                Some(false) => return Err(AppError::Conflict(message)),
                None => {}
            }
        }
        if is("NOT_FOUND", 404) {
            let guarded: Vec<&str> = preconditions.iter().filter(|p| p.version.is_some()).map(|p| p.path.as_str()).collect();
            let plain: Vec<&str> = writes
                .iter()
                .filter_map(|w| match w {
                    Write::Update { path, .. } if !guarded.contains(&path.as_str()) => Some(path.as_str()),
                    _ => None,
                })
                .collect();
            match self.blame(&message, &guarded, &plain) {
                Some(true) => return Ok(false),
                Some(false) => return Err(AppError::NotFound(message)),
                None => {}
            }
        }
        Err(AppError::Store(format!("Firestore HTTP {} {status}: {message}", resp.status)))
    }

    /// Who caused a failed existence check: a precondition (`Some(true)`, the caller re-reads
    /// and retries) or a plain write (`Some(false)`); `None` when neither can have. When both
    /// can, the document named in the message decides, otherwise the precondition is blamed.
    fn blame(&self, message: &str, guarded: &[&str], plain: &[&str]) -> Option<bool> {
        let named = |paths: &[&str]| paths.iter().any(|p| names_document(message, &self.doc_name(p)));
        match (guarded.is_empty(), plain.is_empty()) {
            (true, true) => None,
            (false, true) => Some(true),
            (true, false) => Some(false),
            (false, false) => Some(!(named(plain) && !named(guarded))),
        }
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

    let mut filters: Vec<Value> = query.filters.iter().map(|(field, op, value)| filter_json(field, *op, value)).collect();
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
    // `before: false` starts just after the cursor values (start_after semantics); Firestore
    // matches them against the ordering it completes itself (inequality fields, `__name__`).
    if let Some(cursor) = &query.start_after {
        sq.insert("startAt".into(), json!({ "values": to_values(cursor), "before": false }));
    }
    if let Some(n) = query.limit {
        sq.insert("limit".into(), json!(n));
    }
    if let Some(fields) = query.select.as_ref().filter(|_| with_select) {
        // An empty `fields` list would return whole documents; `__name__` alone returns none of the fields.
        let paths: Vec<Value> = if fields.is_empty() {
            vec![json!({ "fieldPath": "__name__" })]
        } else {
            fields.iter().map(|f| json!({ "fieldPath": field_path_of(f) })).collect()
        };
        sq.insert("select".into(), json!({ "fields": paths }));
    }
    Value::Object(sq)
}

/// One filter. Null takes the unary `IS_NULL` / `IS_NOT_NULL` filters, as the SDKs send it
/// (`NOT_EQUAL` must not be given null).
fn filter_json(field: &str, op: Op, value: &Value) -> Value {
    let field = json!({ "fieldPath": field_path_of(field) });
    match (op, value) {
        (Op::Eq, Value::Null) => json!({ "unaryFilter": { "field": field, "op": "IS_NULL" } }),
        (Op::Ne, Value::Null) => json!({ "unaryFilter": { "field": field, "op": "IS_NOT_NULL" } }),
        _ => json!({ "fieldFilter": { "field": field, "op": op_name(op), "value": to_firestore_value(value) } }),
    }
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
        // TODO(emulator): check that query results with a `select` projection still carry
        // `updateTime`. Without it the version is empty and `commit` refuses it as a precondition.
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

/// An `{"error": ...}` entry of a streamed (`runQuery`, `runAggregationQuery`) response.
fn stream_error(row: &Value) -> AppResult<()> {
    match row.get("error") {
        Some(error) => {
            let (status, message) = error_parts(error);
            Err(AppError::Store(format!("Firestore {status}: {}", message.unwrap_or_default())))
        }
        None => Ok(()),
    }
}

/// `(error.status, error.message)` of a failed call; the raw body as message if it has no error object.
/// A streamed call reports its error as the first entry of an array.
fn api_error_parts(resp: &HttpResponse) -> (String, String) {
    let parsed: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
    let error = parsed.get("error").or_else(|| parsed.get(0).and_then(|row| row.get("error")));
    let (status, message) = error.map(error_parts).unwrap_or_default();
    (status, message.unwrap_or_else(|| resp.body.clone()))
}

fn error_parts(error: &Value) -> (String, Option<String>) {
    let status = error.get("status").and_then(Value::as_str).unwrap_or_default().to_string();
    (status, error.get("message").and_then(Value::as_str).map(str::to_string))
}

/// True if `message` names the document `name` (not just a document whose name starts with it).
fn names_document(message: &str, name: &str) -> bool {
    message.match_indices(name).any(|(at, _)| {
        message[at + name.len()..].chars().next().is_none_or(|c| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')'))
    })
}

// ---------------------------------------------------------------- write encoding

/// `FieldTransform` of a sentinel.
fn transform_json(path: &str, transform: &Transform) -> Value {
    let (kind, body) = match transform {
        Transform::ServerTimestamp => ("setToServerValue", json!("REQUEST_TIME")),
        Transform::Increment(by) => ("increment", to_firestore_value(by)),
        Transform::ArrayUnion(items) => ("appendMissingElements", json!({ "values": to_values(items) })),
        Transform::ArrayRemove(items) => ("removeAllFromArray", json!({ "values": to_values(items) })),
    };
    let mut out = Map::new();
    out.insert("fieldPath".into(), path.into());
    out.insert(kind.into(), body);
    Value::Object(out)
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
/// integers are sent as strings (`integerValue`), other numbers as `doubleValue`
/// (a JSON value never holds NaN or an infinity).
pub fn to_firestore_value(value: &Value) -> Value {
    match value {
        Value::Null => json!({ "nullValue": null }),
        Value::Bool(b) => json!({ "booleanValue": b }),
        Value::Number(n) => match n.as_i64() {
            Some(i) => json!({ "integerValue": i.to_string() }),
            // f64 (or an integer beyond i64, which Firestore can only hold as a double)
            None => json!({ "doubleValue": n.as_f64().and_then(Number::from_f64).map_or(Value::Null, Value::Number) }),
        },
        Value::String(s) => json!({ "stringValue": s }),
        Value::Array(items) => json!({ "arrayValue": { "values": to_values(items) } }),
        Value::Object(map) => match map.get("$timestamp").and_then(Value::as_str).filter(|_| is_timestamp(value)) {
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
        // Stays a double even when the JSON number is whole (`2`). NaN and the infinities
        // arrive as the strings "NaN" / "Infinity" / "-Infinity"; JSON cannot hold them, so
        // they read back as null.
        "doubleValue" => {
            let number = match inner {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.parse::<f64>().ok(),
                _ => None,
            };
            number.and_then(Number::from_f64).map_or(Value::Null, Value::Number)
        }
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
    fn doubles_stay_doubles_and_non_finite_read_as_null() {
        assert!(from_firestore_value(&json!({ "doubleValue": 2 })).is_f64(), "a whole double must not turn into an integer");
        assert_eq!(from_firestore_value(&json!({ "doubleValue": "1.5" })).as_f64(), Some(1.5));
        for raw in ["NaN", "Infinity", "-Infinity"] {
            assert_eq!(from_firestore_value(&json!({ "doubleValue": raw })), Value::Null, "{raw}");
        }
        assert_eq!(to_firestore_value(&json!(u64::MAX)), json!({ "doubleValue": u64::MAX as f64 }));
        // only a single-key `$timestamp` object is a timestamp
        let map = json!({ "$timestamp": "2026-01-01T00:00:00Z", "x": 1 });
        assert!(to_firestore_value(&map).get("mapValue").is_some());
    }

    #[test]
    fn field_paths_are_quoted_when_needed() {
        assert_eq!(field_path(&["a".into(), "b_1".into()]), "a.b_1");
        assert_eq!(field_path(&["a-b".into(), "c`d".into(), "1st".into()]), "`a-b`.`c\\`d`.`1st`");
    }

    #[test]
    fn null_filters_are_unary() {
        let sq = structured_query("c", &Query::new().filter("a", Op::Eq, Value::Null).filter("b", Op::Ne, Value::Null), true);
        assert_eq!(
            sq["where"]["compositeFilter"]["filters"],
            json!([
                { "unaryFilter": { "field": { "fieldPath": "a" }, "op": "IS_NULL" } },
                { "unaryFilter": { "field": { "fieldPath": "b" }, "op": "IS_NOT_NULL" } }
            ])
        );
    }

    #[test]
    fn document_names_in_error_messages() {
        let name = doc_name("users/abc");
        assert!(names_document(&format!("No document to update: {name}"), &name));
        assert!(names_document(&format!("Document \"{name}\" already exists"), &name));
        assert!(!names_document(&format!("No document to update: {name}d"), &name));
        assert!(!names_document("something else", &name));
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
    async fn streamed_error_entries_are_errors() {
        let (fake, store) = setup();
        let url = format!("{}:runQuery", root());
        fake.respond(
            &url,
            200,
            r#"[{"document":{"name":"projects/demo-project/databases/(default)/documents/c/a","updateTime":"u"}},
                {"error":{"code":500,"message":"stream broke","status":"INTERNAL"}}]"#,
        );
        let err = store.list("c", Query::new()).await.unwrap_err();
        assert!(matches!(&err, AppError::Store(m) if m.contains("stream broke")), "{err:?}");
        let agg = format!("{}:runAggregationQuery", root());
        fake.respond(&agg, 400, r#"[{"error":{"code":400,"message":"needs an index","status":"FAILED_PRECONDITION"}}]"#);
        let err = store.count("c", Query::new()).await.unwrap_err();
        assert!(matches!(&err, AppError::Store(m) if m.contains("needs an index") && m.contains("FAILED_PRECONDITION")), "{err:?}");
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
    async fn set_merge_sends_leaf_mask_and_transforms() {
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
                "updateMask": { "fieldPaths": ["gone", "name", "nested.k"] },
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
    async fn aborted_create_is_not_a_conflict() {
        let (fake, store) = setup();
        fake.respond(&format!("{}:commit", root()), 409, r#"{"error":{"code":409,"message":"contention","status":"ABORTED"}}"#);
        assert!(matches!(store.create("users/abc", json!({})).await, Err(AppError::Store(_))));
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
    async fn contradicting_precondition_is_verified_first() {
        let (fake, store) = setup();
        let url = format!("{}:commit", root());
        fake.respond(&url, 200, "{}");
        store
            .commit(
                vec![
                    Write::Update { path: "c/u".into(), fields: json!({ "a": 1 }) },
                    Write::Create { path: "c/n".into(), data: json!({}) },
                ],
                vec![
                    Precondition { path: "c/u".into(), version: None },
                    Precondition { path: "c/n".into(), version: Some("v".into()) },
                ],
            )
            .await
            .expect("commit");
        let writes = sent(&fake, "POST", &url)["writes"].clone();
        assert_eq!(writes[0], json!({ "verify": doc_name("c/u"), "currentDocument": { "exists": false } }));
        assert_eq!(writes[1], json!({ "verify": doc_name("c/n"), "currentDocument": { "updateTime": "v" } }));
        assert_eq!(writes[2]["currentDocument"], json!({ "exists": true }), "the update keeps its own condition");
        assert_eq!(writes[3]["currentDocument"], json!({ "exists": false }), "the create keeps its own condition");
    }

    #[tokio::test]
    async fn existence_failures_are_blamed_on_the_named_document() {
        let (fake, store) = setup();
        let url = format!("{}:commit", root());
        // the migration in routes/auth: a plain Create and a Create guarded by a precondition
        let writes = || {
            vec![
                Write::Create { path: "users/new".into(), data: json!({}) },
                Write::Create { path: "migrations/old".into(), data: json!({}) },
            ]
        };
        let pre = || vec![Precondition { path: "migrations/old".into(), version: None }];
        let body = |path: &str| {
            json!({ "error": { "code": 409, "status": "ALREADY_EXISTS", "message": format!("Document already exists: {}", doc_name(path)) } })
                .to_string()
        };
        fake.respond(&url, 409, &body("users/new"));
        assert!(matches!(store.commit(writes(), pre()).await, Err(AppError::Conflict(_))));
        fake.respond(&url, 409, &body("migrations/old"));
        assert!(matches!(store.commit(writes(), pre()).await, Ok(false)));
        fake.respond(&url, 409, r#"{"error":{"code":409,"status":"ALREADY_EXISTS","message":"exists"}}"#);
        assert!(matches!(store.commit(writes(), pre()).await, Ok(false)), "unknown: the caller re-reads and retries");

        // an Update of a missing document next to a version precondition on another one
        let writes = || vec![Write::Update { path: "c/u".into(), fields: json!({ "a": 1 }) }, Write::Delete { path: "c/v".into() }];
        let pre = || vec![Precondition { path: "c/v".into(), version: Some("t".into()) }];
        let missing = format!(r#"{{"error":{{"code":404,"status":"NOT_FOUND","message":"No document to update: {}"}}}}"#, doc_name("c/u"));
        fake.respond(&url, 404, &missing);
        assert!(matches!(store.commit(writes(), pre()).await, Err(AppError::NotFound(_))));
        fake.respond(&url, 404, r#"{"error":{"code":404,"status":"NOT_FOUND","message":"gone"}}"#);
        assert!(matches!(store.commit(writes(), pre()).await, Ok(false)));
    }

    #[tokio::test]
    async fn precondition_without_version_is_refused() {
        let (fake, store) = setup();
        let r = store.commit(vec![], vec![Precondition { path: "c/a".into(), version: Some(String::new()) }]).await;
        assert!(matches!(r, Err(AppError::Store(_))), "{r:?}");
        assert!(fake.requests.lock().unwrap().is_empty());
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

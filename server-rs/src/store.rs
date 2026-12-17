//! Document store port (Firestore in production, memory in tests).
//!
//! Documents are `serde_json::Value` objects addressed by a slash path
//! ("users/abc", "timetables/Class_1A_actual"). Collections are paths with an
//! odd number of segments ("users", "users/abc/tokens").
//!
//! Firestore-specific values are written as sentinel objects built by the
//! helpers below (`ts`, `server_timestamp`, `increment`, `array_union`,
//! `array_remove`, `delete_field`). Timestamps read back are always
//! `{"$timestamp": "<RFC 3339>"}`; use `as_ts` to read them.
use crate::error::{AppError, AppResult};
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Mutex;

pub fn ts(at: DateTime<Utc>) -> Value {
    json!({ "$timestamp": at.to_rfc3339_opts(SecondsFormat::Millis, true) })
}
pub fn as_ts(value: &Value) -> Option<DateTime<Utc>> {
    let raw = value.get("$timestamp")?.as_str()?;
    DateTime::parse_from_rfc3339(raw).ok().map(|d| d.with_timezone(&Utc))
}
pub fn server_timestamp() -> Value {
    json!({ "$serverTimestamp": true })
}
pub fn increment(by: i64) -> Value {
    json!({ "$increment": by })
}
pub fn array_union(items: Vec<Value>) -> Value {
    json!({ "$arrayUnion": items })
}
pub fn array_remove(items: Vec<Value>) -> Value {
    json!({ "$arrayRemove": items })
}
pub fn delete_field() -> Value {
    json!({ "$delete": true })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    ArrayContains,
    In,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Dir {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub filters: Vec<(String, Op, Value)>,
    pub order_by: Vec<(String, Dir)>,
    pub limit: Option<usize>,
    /// Cursor: values of the `order_by` fields of the last document already read.
    pub start_after: Option<Vec<Value>>,
    /// Only these fields are returned (None = whole documents).
    pub select: Option<Vec<String>>,
}

impl Query {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn filter(mut self, field: &str, op: Op, value: Value) -> Self {
        self.filters.push((field.to_string(), op, value));
        self
    }
    pub fn order(mut self, field: &str, dir: Dir) -> Self {
        self.order_by.push((field.to_string(), dir));
        self
    }
    pub fn limit(mut self, n: usize) -> Self {
        self.limit = Some(n);
        self
    }
    pub fn start_after(mut self, values: Vec<Value>) -> Self {
        self.start_after = Some(values);
        self
    }
    pub fn select(mut self, fields: &[&str]) -> Self {
        self.select = Some(fields.iter().map(|f| f.to_string()).collect());
        self
    }
}

/// A stored document: full path, id (last path segment), data and a version
/// that changes with every write (Firestore `updateTime`).
#[derive(Debug, Clone, PartialEq)]
pub struct Doc {
    pub path: String,
    pub id: String,
    pub data: Value,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Write {
    /// Replace the document, or merge the given top-level fields into it.
    Set { path: String, data: Value, merge: bool },
    /// Change the given fields (dotted paths allowed); fails if the document is missing.
    Update { path: String, fields: Value },
    /// Create the document; fails with `AppError::Conflict` if it exists.
    Create { path: String, data: Value },
    Delete { path: String },
}

/// Condition for `commit`: the document must still have this version
/// (`None` = must not exist). Use with `get_doc` for read-modify-write
/// (what the Node code did in `runTransaction`); on `Ok(false)` read again and retry.
#[derive(Debug, Clone, PartialEq)]
pub struct Precondition {
    pub path: String,
    pub version: Option<String>,
}

#[async_trait]
pub trait Store: Send + Sync {
    async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>>;
    /// Documents of a collection matching the query.
    async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>>;
    async fn count(&self, collection: &str, query: Query) -> AppResult<usize>;
    /// Apply all writes atomically if every precondition holds. `Ok(false)` = a
    /// precondition failed and nothing was written.
    async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool>;
    /// New document with a generated id; returns its path.
    async fn add(&self, collection: &str, data: Value) -> AppResult<String>;

    async fn get(&self, path: &str) -> AppResult<Option<Value>> {
        Ok(self.get_doc(path).await?.map(|d| d.data))
    }
    async fn get_many(&self, paths: &[String]) -> AppResult<Vec<Option<Doc>>> {
        let mut out = Vec::with_capacity(paths.len());
        for p in paths {
            out.push(self.get_doc(p).await?);
        }
        Ok(out)
    }
    async fn set(&self, path: &str, data: Value) -> AppResult<()> {
        self.commit(vec![Write::Set { path: path.to_string(), data, merge: false }], vec![]).await.map(|_| ())
    }
    async fn set_merge(&self, path: &str, data: Value) -> AppResult<()> {
        self.commit(vec![Write::Set { path: path.to_string(), data, merge: true }], vec![]).await.map(|_| ())
    }
    async fn update(&self, path: &str, fields: Value) -> AppResult<()> {
        self.commit(vec![Write::Update { path: path.to_string(), fields }], vec![]).await.map(|_| ())
    }
    /// `Ok(false)` if the document already exists.
    async fn create(&self, path: &str, data: Value) -> AppResult<bool> {
        match self.commit(vec![Write::Create { path: path.to_string(), data }], vec![]).await {
            Ok(_) => Ok(true),
            Err(AppError::Conflict(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }
    async fn delete(&self, path: &str) -> AppResult<()> {
        self.commit(vec![Write::Delete { path: path.to_string() }], vec![]).await.map(|_| ())
    }
    /// Batch without preconditions (Firestore `batch()`).
    async fn batch(&self, writes: Vec<Write>) -> AppResult<()> {
        self.commit(writes, vec![]).await.map(|_| ())
    }
}

// ---------------------------------------------------------------- memory store

/// In-memory store for tests and local runs without Firebase.
#[derive(Default)]
pub struct MemoryStore {
    docs: Mutex<BTreeMap<String, (Value, u64)>>,
    counter: Mutex<u64>,
    /// Time used for `server_timestamp()`; None = the real clock.
    pub now: Mutex<Option<DateTime<Utc>>>,
}

fn collection_of(path: &str) -> &str {
    path.rsplit_once('/').map(|(c, _)| c).unwrap_or("")
}
fn id_of(path: &str) -> &str {
    path.rsplit_once('/').map(|(_, i)| i).unwrap_or(path)
}

/// Field by dotted path.
pub fn field<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(data, |v, key| v.get(key))
}

fn set_field(data: &mut Value, path: &str, value: Option<Value>) {
    let mut cur = data;
    let parts: Vec<&str> = path.split('.').collect();
    for key in &parts[..parts.len() - 1] {
        if !cur.get(*key).map(Value::is_object).unwrap_or(false) {
            cur[*key] = Value::Object(Map::new());
        }
        cur = cur.get_mut(*key).unwrap();
    }
    let last = parts[parts.len() - 1];
    if let Some(obj) = cur.as_object_mut() {
        match value {
            Some(v) => {
                obj.insert(last.to_string(), v);
            }
            None => {
                obj.remove(last);
            }
        }
    }
}

/// Order of values of different types follows Firestore: null < bool < number < timestamp < string < array < object.
pub fn compare(a: &Value, b: &Value) -> Ordering {
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Number(_) => 2,
            Value::Object(_) if v.get("$timestamp").is_some() => 3,
            Value::String(_) => 4,
            Value::Array(_) => 5,
            Value::Object(_) => 6,
        }
    }
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Number(x), Value::Number(y)) => x.as_f64().partial_cmp(&y.as_f64()).unwrap_or(Ordering::Equal),
        (Value::String(x), Value::String(y)) => x.cmp(y),
        _ if rank(a) == 3 && rank(b) == 3 => as_ts(a).cmp(&as_ts(b)),
        _ => rank(a).cmp(&rank(b)),
    }
}

fn matches(data: &Value, filters: &[(String, Op, Value)]) -> bool {
    filters.iter().all(|(name, op, want)| {
        let got = field(data, name);
        match op {
            Op::Eq => got == Some(want),
            Op::Ne => got.is_some() && got != Some(want),
            Op::ArrayContains => got.and_then(Value::as_array).map(|a| a.contains(want)).unwrap_or(false),
            Op::In => want.as_array().map(|a| got.map(|g| a.contains(g)).unwrap_or(false)).unwrap_or(false),
            Op::Lt | Op::Le | Op::Gt | Op::Ge => match got {
                None | Some(Value::Null) => false,
                Some(g) => {
                    let o = compare(g, want);
                    match op {
                        Op::Lt => o == Ordering::Less,
                        Op::Le => o != Ordering::Greater,
                        Op::Gt => o == Ordering::Greater,
                        _ => o != Ordering::Less,
                    }
                }
            },
        }
    })
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// All documents (path, data), for assertions in tests.
    pub fn dump(&self) -> Vec<(String, Value)> {
        self.docs.lock().unwrap().iter().map(|(k, (v, _))| (k.clone(), v.clone())).collect()
    }

    fn resolve(&self, old: Option<&Value>, new: Value) -> Value {
        // top-level and nested sentinels
        match new {
            Value::Object(map) => {
                if map.contains_key("$serverTimestamp") {
                    return ts(self.now.lock().unwrap().unwrap_or_else(Utc::now));
                }
                if let Some(by) = map.get("$increment") {
                    let base = old.and_then(Value::as_f64).unwrap_or(0.0);
                    let sum = base + by.as_f64().unwrap_or(0.0);
                    return if sum.fract() == 0.0 { json!(sum as i64) } else { json!(sum) };
                }
                if let Some(items) = map.get("$arrayUnion").and_then(Value::as_array) {
                    let mut arr = old.and_then(Value::as_array).cloned().unwrap_or_default();
                    for i in items {
                        if !arr.contains(i) {
                            arr.push(i.clone());
                        }
                    }
                    return Value::Array(arr);
                }
                if let Some(items) = map.get("$arrayRemove").and_then(Value::as_array) {
                    let arr = old.and_then(Value::as_array).cloned().unwrap_or_default();
                    return Value::Array(arr.into_iter().filter(|x| !items.contains(x)).collect());
                }
                if map.contains_key("$timestamp") {
                    return Value::Object(map);
                }
                let mut out = Map::new();
                for (k, v) in map {
                    if v.get("$delete").is_some() {
                        continue;
                    }
                    let prev = old.and_then(|o| o.get(&k));
                    out.insert(k, self.resolve(prev, v));
                }
                Value::Object(out)
            }
            other => other,
        }
    }
}

#[async_trait]
impl Store for MemoryStore {
    async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
        Ok(self.docs.lock().unwrap().get(path).map(|(data, v)| Doc {
            path: path.to_string(),
            id: id_of(path).to_string(),
            data: data.clone(),
            version: v.to_string(),
        }))
    }

    async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
        let docs = self.docs.lock().unwrap();
        let mut out: Vec<Doc> = docs
            .iter()
            .filter(|(path, (data, _))| collection_of(path) == collection && matches(data, &query.filters))
            // Firestore leaves out documents that lack an ordered field
            .filter(|(_, (data, _))| query.order_by.iter().all(|(f, _)| field(data, f).is_some()))
            .map(|(path, (data, v))| Doc { path: path.clone(), id: id_of(path).to_string(), data: data.clone(), version: v.to_string() })
            .collect();
        let null = Value::Null;
        let key_cmp = |a: &Doc, b: &Doc| {
            for (f, dir) in &query.order_by {
                let o = compare(field(&a.data, f).unwrap_or(&null), field(&b.data, f).unwrap_or(&null));
                let o = if *dir == Dir::Desc { o.reverse() } else { o };
                if o != Ordering::Equal {
                    return o;
                }
            }
            a.id.cmp(&b.id)
        };
        out.sort_by(key_cmp);
        if let Some(cursor) = &query.start_after {
            out.retain(|d| {
                for (i, (f, dir)) in query.order_by.iter().enumerate() {
                    let Some(c) = cursor.get(i) else { break };
                    let o = compare(field(&d.data, f).unwrap_or(&null), c);
                    let o = if *dir == Dir::Desc { o.reverse() } else { o };
                    if o != Ordering::Equal {
                        return o == Ordering::Greater;
                    }
                }
                false
            });
        }
        if let Some(n) = query.limit {
            out.truncate(n);
        }
        if let Some(fields) = &query.select {
            for d in &mut out {
                let mut picked = Value::Object(Map::new());
                for f in fields {
                    if let Some(v) = field(&d.data, f) {
                        set_field(&mut picked, f, Some(v.clone()));
                    }
                }
                d.data = picked;
            }
        }
        Ok(out)
    }

    async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
        Ok(self.list(collection, query).await?.len())
    }

    async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
        let mut docs = self.docs.lock().unwrap();
        for p in &preconditions {
            let current = docs.get(&p.path).map(|(_, v)| v.to_string());
            if current != p.version {
                return Ok(false);
            }
        }
        // validate first, so a failing write leaves nothing behind
        for w in &writes {
            match w {
                Write::Update { path, .. } if !docs.contains_key(path) => {
                    return Err(AppError::NotFound(format!("no document to update: {path}")));
                }
                Write::Create { path, .. } if docs.contains_key(path) => {
                    return Err(AppError::Conflict(format!("document already exists: {path}")));
                }
                _ => {}
            }
        }
        let mut counter = self.counter.lock().unwrap();
        for w in writes {
            *counter += 1;
            let version = *counter;
            match w {
                Write::Set { path, data, merge } => {
                    let old = docs.get(&path).map(|(d, _)| d.clone());
                    let mut next = if merge { old.clone().unwrap_or_else(|| json!({})) } else { json!({}) };
                    let resolved = self.resolve(if merge { old.as_ref() } else { None }, data.clone());
                    if let (Some(target), Some(src)) = (next.as_object_mut(), resolved.as_object()) {
                        for (k, v) in src {
                            target.insert(k.clone(), v.clone());
                        }
                    }
                    if merge {
                        if let Some(src) = data.as_object() {
                            for (k, v) in src {
                                if v.get("$delete").is_some() {
                                    next.as_object_mut().unwrap().remove(k);
                                }
                            }
                        }
                    }
                    docs.insert(path, (next, version));
                }
                Write::Create { path, data } => {
                    let resolved = self.resolve(None, data);
                    docs.insert(path, (resolved, version));
                }
                Write::Update { path, fields } => {
                    let (mut next, _) = docs.get(&path).cloned().unwrap();
                    if let Some(src) = fields.as_object() {
                        for (k, v) in src {
                            if v.get("$delete").is_some() {
                                set_field(&mut next, k, None);
                            } else {
                                let prev = field(&next, k).cloned();
                                let resolved = self.resolve(prev.as_ref(), v.clone());
                                set_field(&mut next, k, Some(resolved));
                            }
                        }
                    }
                    docs.insert(path, (next, version));
                }
                Write::Delete { path } => {
                    docs.remove(&path);
                }
            }
        }
        Ok(true)
    }

    async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
        let path = format!("{collection}/{}", uuid::Uuid::new_v4().simple());
        self.commit(vec![Write::Create { path: path.clone(), data }], vec![]).await?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn set_get_update_query() {
        let s = MemoryStore::new();
        s.set("users/a", json!({ "n": 1, "tags": ["x"], "nested": { "k": 1 } })).await.unwrap();
        s.set("users/b", json!({ "n": 5 })).await.unwrap();
        s.update("users/a", json!({ "n": increment(2), "tags": array_union(vec![json!("y")]), "nested.k": delete_field() })).await.unwrap();
        assert_eq!(s.get("users/a").await.unwrap().unwrap(), json!({ "n": 3, "tags": ["x", "y"], "nested": {} }));
        let big = s.list("users", Query::new().filter("n", Op::Gt, json!(3)).order("n", Dir::Desc)).await.unwrap();
        assert_eq!(big.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), vec!["b"]);
        assert!(!s.create("users/a", json!({})).await.unwrap());
        assert!(s.update("users/missing", json!({ "n": 1 })).await.is_err());
    }

    #[tokio::test]
    async fn commit_with_precondition() {
        let s = MemoryStore::new();
        s.set("system/x", json!({ "v": 1 })).await.unwrap();
        let doc = s.get_doc("system/x").await.unwrap().unwrap();
        s.set("system/x", json!({ "v": 2 })).await.unwrap();
        let stale = Precondition { path: "system/x".into(), version: Some(doc.version) };
        let ok = s.commit(vec![Write::Set { path: "system/x".into(), data: json!({ "v": 3 }), merge: false }], vec![stale]).await.unwrap();
        assert!(!ok);
        assert_eq!(s.get("system/x").await.unwrap().unwrap(), json!({ "v": 2 }));
    }
}

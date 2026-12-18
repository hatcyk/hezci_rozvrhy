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
use serde_json::{json, Map, Number, Value};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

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
    /// Firestore `!=`: the field exists, is not null and differs from the value.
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
    /// Replace the document, or merge the given fields into it (`merge`: nested maps are
    /// merged deeply, like Firestore `set(data, {merge: true})`).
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

/// Attempts of one read-modify-write (`get_doc`, then `commit` with a `Precondition`) before
/// it gives up with an error. A failed precondition means another writer committed in
/// between, so with N writers on one document a writer loses at most N - 1 times. Node's
/// `runTransaction` (5 attempts) rarely aborts because Firestore locks the documents a
/// transaction read; the optimistic version needs a bound that covers real contention.
pub const CONTENTION_ATTEMPTS: usize = 50;

/// Wait before attempt `attempt + 1` of a lost read-modify-write: a random 0 to
/// min(2^attempt, 25) ms, so writers that collided do not collide again in lock-step.
pub async fn contention_backoff(attempt: usize) {
    let cap_ms = 1u64 << attempt.min(5);
    let cap_ms = cap_ms.min(25);
    let jitter = (uuid::Uuid::new_v4().as_u128() % u128::from(cap_ms + 1)) as u64;
    tokio::time::sleep(std::time::Duration::from_millis(jitter)).await;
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

// ---------------------------------------------------------------- sentinels and write plans

/// A field transform: every sentinel except `delete_field()`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Transform {
    ServerTimestamp,
    Increment(Value),
    ArrayUnion(Vec<Value>),
    ArrayRemove(Vec<Value>),
}

/// The entry of a single-key object (the shape of every sentinel and of a timestamp).
fn sole_entry(value: &Value) -> Option<(&str, &Value)> {
    let map = value.as_object().filter(|m| m.len() == 1)?;
    map.iter().next().map(|(k, v)| (k.as_str(), v))
}

/// The transform a sentinel stands for (`server_timestamp`, `increment`, `array_union`, `array_remove`).
pub(crate) fn transform_of(value: &Value) -> Option<Transform> {
    match sole_entry(value)? {
        ("$serverTimestamp", _) => Some(Transform::ServerTimestamp),
        ("$increment", by) if by.is_number() => Some(Transform::Increment(by.clone())),
        ("$arrayUnion", Value::Array(items)) => Some(Transform::ArrayUnion(items.clone())),
        ("$arrayRemove", Value::Array(items)) => Some(Transform::ArrayRemove(items.clone())),
        _ => None,
    }
}

/// `delete_field()`.
pub(crate) fn is_delete(value: &Value) -> bool {
    matches!(sole_entry(value), Some(("$delete", _)))
}

/// `{"$timestamp": "<RFC 3339>"}`: a plain value, never a map to merge into.
pub(crate) fn is_timestamp(value: &Value) -> bool {
    matches!(sole_entry(value), Some(("$timestamp", Value::String(_))))
}

/// A write broken down the way Firestore applies it (and the way the Node SDK encodes it):
/// the plain `fields`, the field `mask` (`None` = the write replaces the whole document;
/// a masked path missing from `fields` is deleted) and the `transforms` that run afterwards,
/// each on the result of the update.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct WritePlan {
    pub fields: Map<String, Value>,
    pub mask: Option<Vec<Vec<String>>>,
    pub transforms: Vec<(Vec<String>, Transform)>,
}

impl WritePlan {
    /// `Set` / `Create` data; keys are literal field names. With `merge` the mask lists the
    /// leaf paths of the data, as Node's `set(data, {merge: true})` does: nested maps are
    /// merged, an empty map is a leaf, `delete_field()` is a leaf without a value and
    /// transforms stay out of the mask (so they do not wipe the field before they run).
    pub(crate) fn set(data: &Value, merge: bool) -> Self {
        let mut plan = WritePlan::default();
        let mut mask = Vec::new();
        if let Some(map) = data.as_object() {
            for (key, value) in map {
                let mut path = vec![key.clone()];
                if merge {
                    leaf_paths(value, &mut path, &mut mask);
                }
                plan.put(path, value);
            }
        }
        plan.mask = merge.then_some(mask);
        plan
    }

    /// `Update` fields; keys are dotted field paths and every value (a map too) replaces
    /// the field. Like Node's `update`, every key is in the mask unless its value is itself
    /// a transform; sentinels nested in a map value become transforms at their full path.
    pub(crate) fn update(fields: &Value) -> Self {
        let mut plan = WritePlan::default();
        let mut mask = Vec::new();
        if let Some(map) = fields.as_object() {
            for (key, value) in map {
                let path: Vec<String> = key.split('.').map(str::to_string).collect();
                if transform_of(value).is_none() {
                    mask.push(path.clone());
                }
                plan.put(path, value);
            }
        }
        plan.mask = Some(mask);
        plan
    }

    /// Adds the value at `path`: its plain part to `fields`, its sentinels to `transforms`.
    fn put(&mut self, mut path: Vec<String>, value: &Value) {
        if let Some(plain) = strip(value, &mut path, &mut self.transforms) {
            insert_at(&mut self.fields, &path, plain);
        }
    }
}

/// Field paths a merge of `value` at `path` touches.
fn leaf_paths(value: &Value, path: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
    if transform_of(value).is_some() {
        return;
    }
    match value.as_object() {
        Some(map) if !map.is_empty() && !is_delete(value) && !is_timestamp(value) => {
            for (key, child) in map {
                path.push(key.clone());
                leaf_paths(child, path, out);
                path.pop();
            }
        }
        _ => out.push(path.clone()),
    }
}

/// The value without its sentinels; the transforms are pushed with their full path.
/// `None` when nothing is left to write: a sentinel, or a map that held only sentinels
/// (Node leaves such a map out as well; a map that was empty in the data stays).
fn strip(value: &Value, path: &mut Vec<String>, transforms: &mut Vec<(Vec<String>, Transform)>) -> Option<Value> {
    if is_delete(value) {
        return None;
    }
    if let Some(transform) = transform_of(value) {
        transforms.push((path.clone(), transform));
        return None;
    }
    match value {
        Value::Object(map) if !map.is_empty() && !is_timestamp(value) => {
            let mut plain = Map::new();
            for (key, child) in map {
                path.push(key.clone());
                if let Some(v) = strip(child, path, transforms) {
                    plain.insert(key.clone(), v);
                }
                path.pop();
            }
            (!plain.is_empty()).then_some(Value::Object(plain))
        }
        other => Some(other.clone()),
    }
}

/// Value at a field path (segments).
fn get_in<'a>(map: &'a Map<String, Value>, path: &[String]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    rest.iter().try_fold(map.get(first)?, |v, key| v.as_object()?.get(key))
}

/// Puts a value at a field path; missing parents (or parents that are not maps) become maps.
fn insert_at(root: &mut Map<String, Value>, path: &[String], value: Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cur = root;
    for key in parents {
        let entry = cur.entry(key.clone()).or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        let Some(next) = entry.as_object_mut() else {
            return;
        };
        cur = next;
    }
    cur.insert(last.clone(), value);
}

/// Removes the field at a path; a missing field (or parent) is fine.
fn remove_at(root: &mut Map<String, Value>, path: &[String]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cur = root;
    for key in parents {
        match cur.get_mut(key).and_then(Value::as_object_mut) {
            Some(next) => cur = next,
            None => return,
        }
    }
    cur.remove(last);
}

/// The document after a write: the update first, then the transforms on its result.
fn apply_plan(old: Option<&Value>, plan: WritePlan, now: DateTime<Utc>) -> Value {
    let WritePlan { fields, mask, transforms } = plan;
    let mut doc = match mask {
        None => fields,
        Some(mask) => {
            let mut doc = old.and_then(Value::as_object).cloned().unwrap_or_default();
            for path in &mask {
                match get_in(&fields, path) {
                    Some(v) => insert_at(&mut doc, path, v.clone()),
                    None => remove_at(&mut doc, path),
                }
            }
            doc
        }
    };
    for (path, transform) in &transforms {
        let next = apply_transform(get_in(&doc, path), transform, now);
        insert_at(&mut doc, path, next);
    }
    Value::Object(doc)
}

/// Firestore `FieldTransform` semantics.
fn apply_transform(current: Option<&Value>, transform: &Transform, now: DateTime<Utc>) -> Value {
    match transform {
        Transform::ServerTimestamp => ts(now),
        // Not a number (or missing): the field becomes the operand. Integers add with
        // saturation; if either side is a double the sum is a double.
        Transform::Increment(by) => match current {
            Some(Value::Number(old)) => match (old.as_i64(), by.as_i64()) {
                (Some(a), Some(b)) => Value::from(a.saturating_add(b)),
                _ => {
                    let sum = old.as_f64().unwrap_or(0.0) + by.as_f64().unwrap_or(0.0);
                    Number::from_f64(sum).map_or(Value::Null, Value::Number)
                }
            },
            _ => by.clone(),
        },
        // Not an array (or missing): starts from an empty array. Equal numbers of different
        // types (1 and 1.0) are the same element.
        Transform::ArrayUnion(items) => {
            let mut arr = current.and_then(Value::as_array).cloned().unwrap_or_default();
            for item in items {
                if !arr.iter().any(|x| values_equal(x, item)) {
                    arr.push(item.clone());
                }
            }
            Value::Array(arr)
        }
        Transform::ArrayRemove(items) => {
            let arr = current.and_then(Value::as_array).cloned().unwrap_or_default();
            Value::Array(arr.into_iter().filter(|x| !items.iter().any(|i| values_equal(x, i))).collect())
        }
    }
}

// ---------------------------------------------------------------- values and queries

/// Field by dotted path.
pub fn field<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(data, |v, key| v.get(key))
}

/// Firestore type order: null < bool < number < timestamp < string < array < map.
fn type_rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Number(_) => 2,
        Value::Object(_) if is_timestamp(v) => 3,
        Value::String(_) => 4,
        Value::Array(_) => 5,
        Value::Object(_) => 6,
    }
}

/// Order of values as Firestore sorts them: by type (null < bool < number < timestamp <
/// string < array < map), numbers by value whatever their representation, timestamps by
/// instant, strings by UTF-8 bytes, arrays element by element, maps by sorted keys and values.
pub fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Number(x), Value::Number(y)) => compare_numbers(x, y),
        (Value::String(x), Value::String(y)) => x.cmp(y),
        (Value::Array(x), Value::Array(y)) => {
            x.iter().zip(y).map(|(p, q)| compare(p, q)).find(|o| o.is_ne()).unwrap_or_else(|| x.len().cmp(&y.len()))
        }
        _ => match (type_rank(a), type_rank(b)) {
            (3, 3) => match (as_ts(a), as_ts(b)) {
                (Some(x), Some(y)) => x.cmp(&y),
                _ => a["$timestamp"].as_str().cmp(&b["$timestamp"].as_str()),
            },
            (6, 6) => compare_maps(a, b),
            (x, y) => x.cmp(&y),
        },
    }
}

fn compare_numbers(x: &Number, y: &Number) -> Ordering {
    let exact = |n: &Number| n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from));
    match (exact(x), exact(y)) {
        (Some(a), Some(b)) => a.cmp(&b),
        // JSON numbers are finite, so this only says Equal for 0.0 and -0.0 (as Firestore)
        _ => x.as_f64().unwrap_or(0.0).partial_cmp(&y.as_f64().unwrap_or(0.0)).unwrap_or(Ordering::Equal),
    }
}

fn sorted_entries(v: &Value) -> Vec<(&String, &Value)> {
    let mut entries: Vec<(&String, &Value)> = v.as_object().map(|m| m.iter().collect()).unwrap_or_default();
    entries.sort_by(|p, q| p.0.cmp(q.0));
    entries
}

fn compare_maps(a: &Value, b: &Value) -> Ordering {
    let (x, y) = (sorted_entries(a), sorted_entries(b));
    x.iter()
        .zip(&y)
        .map(|((ka, va), (kb, vb))| ka.cmp(kb).then_with(|| compare(va, vb)))
        .find(|o| o.is_ne())
        .unwrap_or_else(|| x.len().cmp(&y.len()))
}

/// Firestore equality: 1 == 1.0, timestamps by instant, maps and arrays deeply.
fn values_equal(a: &Value, b: &Value) -> bool {
    compare(a, b) == Ordering::Equal
}

/// Firestore filter semantics: `Eq`/`In`/`ArrayContains` compare by value, `Ne` needs the
/// field to exist and not be null, inequalities only match values of the operand's type.
fn matches(data: &Value, filters: &[(String, Op, Value)]) -> bool {
    filters.iter().all(|(name, op, want)| {
        let got = field(data, name);
        match op {
            Op::Eq => got.is_some_and(|g| values_equal(g, want)),
            Op::Ne => got.is_some_and(|g| !g.is_null() && !values_equal(g, want)),
            Op::ArrayContains => got.and_then(Value::as_array).is_some_and(|a| a.iter().any(|x| values_equal(x, want))),
            Op::In => match (got, want.as_array()) {
                (Some(g), Some(list)) => list.iter().any(|x| values_equal(g, x)),
                _ => false,
            },
            Op::Lt | Op::Le | Op::Gt | Op::Ge => match got {
                Some(g) if !g.is_null() && !want.is_null() && type_rank(g) == type_rank(want) => {
                    let o = compare(g, want);
                    match op {
                        Op::Lt => o.is_lt(),
                        Op::Le => o.is_le(),
                        Op::Gt => o.is_gt(),
                        _ => o.is_ge(),
                    }
                }
                _ => false,
            },
        }
    })
}

/// The ordering Firestore applies: the explicit `order_by`, then the fields of inequality
/// filters (`!=`, `<`, ...) that are not ordered yet, in field path order, with the
/// direction of the last explicit order (ascending without one). The document name comes
/// last in that same direction (see `name_direction`).
fn normalized_order(query: &Query) -> Vec<(String, Dir)> {
    let mut order = query.order_by.clone();
    let last = name_direction(&order);
    let mut inequality: Vec<&String> = query
        .filters
        .iter()
        .filter(|(_, op, _)| matches!(op, Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge))
        .map(|(f, _, _)| f)
        .collect();
    inequality.sort_by(|a, b| a.split('.').cmp(b.split('.')));
    inequality.dedup();
    for f in inequality {
        if !order.iter().any(|(o, _)| o == f) {
            order.push((f.clone(), last));
        }
    }
    order
}

/// Direction of the implicit `__name__` order: that of the last order, ascending without one.
fn name_direction(order: &[(String, Dir)]) -> Dir {
    order.last().map_or(Dir::Asc, |(_, d)| *d)
}

fn directed(o: Ordering, dir: Dir) -> Ordering {
    if dir == Dir::Desc { o.reverse() } else { o }
}

// ---------------------------------------------------------------- shared by the stores

/// One query over documents held in memory: which documents it accepts and how the accepted
/// ones are ordered, cut and projected. Every store that filters outside the database
/// (`MemoryStore`, `SqliteStore`) answers through it, so they answer alike.
pub(crate) struct QueryRun<'q> {
    query: &'q Query,
    order: Vec<(String, Dir)>,
}

impl<'q> QueryRun<'q> {
    pub(crate) fn new(query: &'q Query) -> Self {
        Self { query, order: normalized_order(query) }
    }

    /// The filters hold and every ordered field exists (Firestore leaves out documents that
    /// lack an ordered field).
    pub(crate) fn accepts(&self, data: &Value) -> bool {
        matches(data, &self.query.filters) && self.order.iter().all(|(f, _)| field(data, f).is_some())
    }

    /// Orders the accepted documents and applies the cursor, the limit and the projection.
    pub(crate) fn finish(&self, mut out: Vec<Doc>) -> Vec<Doc> {
        let order = &self.order;
        let null = Value::Null;
        let name_dir = name_direction(order);
        out.sort_by(|a, b| {
            order
                .iter()
                .map(|(f, dir)| directed(compare(field(&a.data, f).unwrap_or(&null), field(&b.data, f).unwrap_or(&null)), *dir))
                .find(|o| o.is_ne())
                .unwrap_or_else(|| directed(a.id.cmp(&b.id), name_dir))
        });
        if let Some(cursor) = &self.query.start_after {
            // A cursor shorter than the ordering is a prefix: everything equal to it is skipped too.
            out.retain(|d| {
                order
                    .iter()
                    .zip(cursor)
                    .map(|((f, dir), c)| directed(compare(field(&d.data, f).unwrap_or(&null), c), *dir))
                    .find(|o| o.is_ne())
                    .is_some_and(Ordering::is_gt)
            });
        }
        if let Some(n) = self.query.limit {
            out.truncate(n);
        }
        if let Some(fields) = &self.query.select {
            for d in &mut out {
                let mut picked = Map::new();
                for f in fields {
                    if let Some(v) = field(&d.data, f) {
                        let path: Vec<String> = f.split('.').map(str::to_string).collect();
                        insert_at(&mut picked, &path, v.clone());
                    }
                }
                d.data = Value::Object(picked);
            }
        }
        out
    }
}

/// How deep maps and arrays may nest in a stored document, the document's own map not counted:
/// `{"a": {"b": [1]}}` nests 2 deep. Every store that writes through `stage_writes` refuses a
/// deeper document, so the stores stay alike and `SqliteStore` can read back everything it
/// stored (serde_json parses at most 127 nested maps and arrays). Firestore allows 20.
pub const MAX_DEPTH: usize = 100;

/// Whether maps and arrays nest more than `limit` deep in `value`, `value` itself counted when
/// it is one (`[[1]]` nests 2 deep, `1` nests 0 deep). Descends at most `limit + 1` levels.
pub fn nests_deeper_than(value: &Value, limit: usize) -> bool {
    match value {
        Value::Array(items) => limit == 0 || items.iter().any(|v| nests_deeper_than(v, limit - 1)),
        Value::Object(map) => limit == 0 || map.values().any(|v| nests_deeper_than(v, limit - 1)),
        _ => false,
    }
}

/// The outcome of the writes of one commit, applied in order: path -> new data, or `None` for
/// a deleted document. Like Firestore, each write sees the result of the earlier writes of
/// the commit; `read` gives the stored data of a path no earlier write touched. A replacing
/// `Set` and a `Delete` do not depend on the stored document and never call `read`, so a
/// document that cannot be read (a damaged row of a SQLite file) can still be replaced or
/// deleted. An error means nothing may be stored: `Conflict` for a `Create` of an existing
/// document, `NotFound` for an `Update` of a missing one, `BadRequest` for a write whose
/// document would nest deeper than `MAX_DEPTH` (after its sentinels are resolved), or an
/// error of `read`.
pub(crate) fn stage_writes(
    writes: Vec<Write>,
    now: DateTime<Utc>,
    mut read: impl FnMut(&str) -> AppResult<Option<Value>>,
) -> AppResult<BTreeMap<String, Option<Value>>> {
    let mut pending: BTreeMap<String, Option<Value>> = BTreeMap::new();
    for w in writes {
        let path = write_path(&w).to_string();
        let current = match pending.get(&path) {
            // (`apply_plan` of a replacing set never looks at the old document)
            _ if matches!(w, Write::Set { merge: false, .. } | Write::Delete { .. }) => None,
            Some(staged) => staged.clone(),
            None => read(&path)?,
        };
        let next = match w {
            Write::Set { data, merge, .. } => Some(apply_plan(current.as_ref(), WritePlan::set(&data, merge), now)),
            Write::Create { data, .. } => {
                if current.is_some() {
                    return Err(AppError::Conflict(format!("document already exists: {path}")));
                }
                Some(apply_plan(None, WritePlan::set(&data, false), now))
            }
            Write::Update { fields, .. } => {
                let Some(current) = current else {
                    return Err(AppError::NotFound(format!("no document to update: {path}")));
                };
                Some(apply_plan(Some(&current), WritePlan::update(&fields), now))
            }
            Write::Delete { .. } => None,
        };
        if next.as_ref().is_some_and(|doc| nests_deeper_than(doc, MAX_DEPTH + 1)) {
            // the path only: the data may hold anything (push tokens)
            return Err(AppError::BadRequest(format!("document {path} nests deeper than {MAX_DEPTH} levels")));
        }
        pending.insert(path, next);
    }
    Ok(pending)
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

/// Lock that survives a panic of another holder (the data stays consistent: every
/// change is made in one step under the lock).
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn collection_of(path: &str) -> &str {
    path.rsplit_once('/').map(|(c, _)| c).unwrap_or("")
}
pub(crate) fn id_of(path: &str) -> &str {
    path.rsplit_once('/').map(|(_, i)| i).unwrap_or(path)
}
pub(crate) fn write_path(write: &Write) -> &str {
    match write {
        Write::Set { path, .. } | Write::Update { path, .. } | Write::Create { path, .. } | Write::Delete { path } => path,
    }
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// All documents (path, data), for assertions in tests.
    pub fn dump(&self) -> Vec<(String, Value)> {
        lock(&self.docs).iter().map(|(k, (v, _))| (k.clone(), v.clone())).collect()
    }
}

#[async_trait]
impl Store for MemoryStore {
    async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
        Ok(lock(&self.docs).get(path).map(|(data, v)| Doc {
            path: path.to_string(),
            id: id_of(path).to_string(),
            data: data.clone(),
            version: v.to_string(),
        }))
    }

    async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
        let run = QueryRun::new(&query);
        let out: Vec<Doc> = lock(&self.docs)
            .iter()
            .filter(|(path, (data, _))| collection_of(path) == collection && run.accepts(data))
            .map(|(path, (data, v))| Doc { path: path.clone(), id: id_of(path).to_string(), data: data.clone(), version: v.to_string() })
            .collect();
        Ok(run.finish(out))
    }

    async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
        Ok(self.list(collection, query).await?.len())
    }

    async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
        let mut docs = lock(&self.docs);
        for p in &preconditions {
            let current = docs.get(&p.path).map(|(_, v)| v.to_string());
            if current != p.version {
                return Ok(false);
            }
        }
        let now = lock(&self.now).unwrap_or_else(Utc::now);
        // Nothing is stored unless every write succeeds.
        let pending = stage_writes(writes, now, |path| Ok(docs.get(path).map(|(d, _)| d.clone())))?;
        if pending.is_empty() {
            return Ok(true);
        }
        // One version per commit, as Firestore gives every write of a commit its commit time.
        // (Firestore keeps `updateTime` when a write changes nothing; here the version moves
        // anyway, which can only cost a precondition an extra retry.)
        let version = {
            let mut counter = lock(&self.counter);
            *counter += 1;
            *counter
        };
        for (path, next) in pending {
            match next {
                Some(data) => {
                    docs.insert(path, (data, version));
                }
                None => {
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

    fn ids(docs: &[Doc]) -> Vec<&str> {
        docs.iter().map(|d| d.id.as_str()).collect()
    }

    fn segments(paths: &[&str]) -> Vec<Vec<String>> {
        paths.iter().map(|p| p.split('.').map(str::to_string).collect()).collect()
    }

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

    #[test]
    fn merge_plan_masks_leaf_paths() {
        let plan = WritePlan::set(
            &json!({ "a": { "b": 1, "c": {}, "d": delete_field(), "e": increment(1), "t": ts(Utc::now()) }, "only": { "n": increment(1) } }),
            true,
        );
        assert_eq!(plan.mask, Some(segments(&["a.b", "a.c", "a.d", "a.t"])));
        assert_eq!(plan.transforms.iter().map(|(p, _)| p.join(".")).collect::<Vec<_>>(), vec!["a.e", "only.n"]);
        // a map that held only sentinels is left out of the fields, an empty one stays
        assert_eq!(plan.fields.keys().collect::<Vec<_>>(), vec!["a"]);
        assert_eq!(plan.fields["a"]["c"], json!({}));
        assert_eq!(WritePlan::set(&json!({ "a": { "b": 1 } }), false).mask, None);
    }

    #[test]
    fn update_plan_masks_keys_unless_they_are_transforms() {
        let plan = WritePlan::update(&json!({ "a.b": 1, "m": { "k": increment(1) }, "n": increment(1), "x": delete_field() }));
        assert_eq!(plan.mask, Some(segments(&["a.b", "m", "x"])));
        assert_eq!(plan.transforms.iter().map(|(p, _)| p.join(".")).collect::<Vec<_>>(), vec!["m.k", "n"]);
        assert_eq!(Value::Object(plan.fields), json!({ "a": { "b": 1 } }));
    }

    #[test]
    fn sentinels_are_single_key_objects_only() {
        assert!(transform_of(&json!({ "$increment": 1, "other": 2 })).is_none());
        assert!(!is_delete(&json!({ "$delete": true, "x": 1 })));
        assert!(!is_timestamp(&json!({ "$timestamp": 5 })));
        let plan = WritePlan::set(&json!({ "m": { "$delete": true, "x": 1 } }), false);
        assert_eq!(plan.fields["m"], json!({ "$delete": true, "x": 1 }));
    }

    #[tokio::test]
    async fn update_with_map_value_holding_a_transform_replaces_the_map_first() {
        // Node: mask `m`, transform `m.k` runs on the replaced (empty) map.
        let s = MemoryStore::new();
        s.set("c/a", json!({ "m": { "k": 5, "j": 1 } })).await.unwrap();
        s.update("c/a", json!({ "m": { "k": increment(1) } })).await.unwrap();
        assert_eq!(s.get("c/a").await.unwrap().unwrap(), json!({ "m": { "k": 1 } }));
    }

    #[tokio::test]
    async fn increment_keeps_doubles_and_saturates_integers() {
        let s = MemoryStore::new();
        s.set("c/a", json!({ "d": 1.5, "i": i64::MAX })).await.unwrap();
        s.update("c/a", json!({ "d": increment(1), "i": increment(1), "new": { "$increment": 2.0 } })).await.unwrap();
        let d = s.get("c/a").await.unwrap().unwrap();
        assert_eq!(d["d"].as_f64(), Some(2.5));
        assert_eq!(d["i"], json!(i64::MAX));
        assert!(d["new"].is_f64(), "a double operand on a missing field stays a double: {d}");
        s.set("c/b", json!({ "d": 1.5 })).await.unwrap();
        s.update("c/b", json!({ "d": { "$increment": 0.5 } })).await.unwrap();
        assert!(s.get("c/b").await.unwrap().unwrap()["d"].is_f64(), "2.0 stays a double");
    }

    #[tokio::test]
    async fn array_transforms_compare_numbers_by_value() {
        let s = MemoryStore::new();
        s.set("c/a", json!({ "t": [1, 2.5] })).await.unwrap();
        s.update("c/a", json!({ "t": array_union(vec![json!(1.0), json!(3)]) })).await.unwrap();
        assert_eq!(s.get("c/a").await.unwrap().unwrap()["t"], json!([1, 2.5, 3]));
        s.update("c/a", json!({ "t": array_remove(vec![json!(3.0)]) })).await.unwrap();
        assert_eq!(s.get("c/a").await.unwrap().unwrap()["t"], json!([1, 2.5]));
    }

    #[tokio::test]
    async fn in_and_array_contains_compare_numbers_by_value() {
        let s = MemoryStore::new();
        s.set("c/a", json!({ "n": 2, "t": [1.0] })).await.unwrap();
        assert_eq!(ids(&s.list("c", Query::new().filter("n", Op::In, json!([2.0]))).await.unwrap()), vec!["a"]);
        assert_eq!(ids(&s.list("c", Query::new().filter("t", Op::ArrayContains, json!(1))).await.unwrap()), vec!["a"]);
    }

    #[tokio::test]
    async fn equality_compares_timestamps_by_instant() {
        let s = MemoryStore::new();
        s.set("c/a", json!({ "t": { "$timestamp": "2026-01-01T00:00:00Z" } })).await.unwrap();
        let q = Query::new().filter("t", Op::Eq, json!({ "$timestamp": "2026-01-01T00:00:00.000Z" }));
        assert_eq!(ids(&s.list("c", q).await.unwrap()), vec!["a"]);
    }

    #[tokio::test]
    async fn inequality_filter_orders_by_its_field_before_limit() {
        // Firestore: `WHERE n > 0 LIMIT 2` is `ORDER BY n, __name__`.
        let s = MemoryStore::new();
        s.set("c/a", json!({ "n": 9 })).await.unwrap();
        s.set("c/b", json!({ "n": 1 })).await.unwrap();
        s.set("c/c", json!({ "n": 5 })).await.unwrap();
        let got = s.list("c", Query::new().filter("n", Op::Gt, json!(0)).limit(2)).await.unwrap();
        assert_eq!(ids(&got), vec!["b", "c"]);
        // with an explicit order the inequality field follows in the same direction
        s.set("c/d", json!({ "g": 1, "n": 2 })).await.unwrap();
        s.set("c/e", json!({ "g": 1, "n": 3 })).await.unwrap();
        let got = s.list("c", Query::new().filter("n", Op::Ne, json!(0)).order("g", Dir::Desc)).await.unwrap();
        assert_eq!(ids(&got), vec!["e", "d"]);
    }

    #[tokio::test]
    async fn ne_null_means_exists_and_not_null() {
        let s = MemoryStore::new();
        s.set("c/a", json!({ "x": null })).await.unwrap();
        s.set("c/b", json!({ "x": 0 })).await.unwrap();
        s.set("c/c", json!({})).await.unwrap();
        assert_eq!(ids(&s.list("c", Query::new().filter("x", Op::Ne, Value::Null)).await.unwrap()), vec!["b"]);
        assert_eq!(ids(&s.list("c", Query::new().filter("x", Op::Eq, Value::Null)).await.unwrap()), vec!["a"]);
    }

    #[test]
    fn nesting_counts_maps_and_arrays_alike() {
        assert!(!nests_deeper_than(&json!(1), 0));
        assert!(nests_deeper_than(&json!({}), 0));
        assert!(nests_deeper_than(&json!([]), 0));
        assert!(!nests_deeper_than(&json!({ "a": [1] }), 2));
        assert!(nests_deeper_than(&json!({ "a": [1] }), 1));
        assert!(!nests_deeper_than(&json!([{ "a": [] }]), 3));
        assert!(nests_deeper_than(&json!([{ "a": [] }]), 2));
        // the deepest branch counts, wherever it is
        assert!(nests_deeper_than(&json!({ "a": 1, "b": [[], [[{}]]] }), 4));
        assert!(!nests_deeper_than(&json!({ "a": 1, "b": [[], [[{}]]] }), 5));
    }

    fn stage(writes: Vec<Write>, read: impl FnMut(&str) -> AppResult<Option<Value>>) -> AppResult<BTreeMap<String, Option<Value>>> {
        stage_writes(writes, Utc::now(), read)
    }

    #[test]
    fn replacing_set_and_delete_never_read_the_stored_document() {
        let unreadable = |_: &str| -> AppResult<Option<Value>> { Err(AppError::Store("damaged".into())) };
        let set = Write::Set { path: "c/a".into(), data: json!({ "v": 1 }), merge: false };
        assert_eq!(stage(vec![set], unreadable).unwrap()["c/a"], Some(json!({ "v": 1 })));
        assert_eq!(stage(vec![Write::Delete { path: "c/a".into() }], unreadable).unwrap()["c/a"], None);
        // a write after them in the same commit sees their result, not the stored document
        let set_then_update = vec![
            Write::Set { path: "c/a".into(), data: json!({ "v": 1 }), merge: false },
            Write::Update { path: "c/a".into(), fields: json!({ "w": 2 }) },
        ];
        assert_eq!(stage(set_then_update, unreadable).unwrap()["c/a"], Some(json!({ "v": 1, "w": 2 })));
        for w in [
            Write::Set { path: "c/a".into(), data: json!({}), merge: true },
            Write::Update { path: "c/a".into(), fields: json!({ "v": 1 }) },
            Write::Create { path: "c/a".into(), data: json!({}) },
        ] {
            assert!(matches!(stage(vec![w.clone()], unreadable), Err(AppError::Store(_))), "{w:?}");
        }
    }

    fn nested(levels: usize) -> Value {
        (0..levels).fold(json!(1), |v, _| json!({ "k": v }))
    }

    #[test]
    fn a_document_deeper_than_the_limit_is_a_bad_request_naming_the_path_only() {
        let none = |_: &str| -> AppResult<Option<Value>> { Ok(None) };
        let fits = Write::Set { path: "c/a".into(), data: nested(MAX_DEPTH + 1), merge: false };
        assert!(stage(vec![fits], none).is_ok(), "the document's map and {MAX_DEPTH} nested maps");
        let deep = Write::Set { path: "c/a".into(), data: json!({ "secret": "token-xyz", "d": nested(MAX_DEPTH + 1) }), merge: false };
        match stage(vec![deep], none) {
            Err(AppError::BadRequest(message)) => {
                assert!(message.contains("c/a") && !message.contains("token-xyz") && !message.contains("secret"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn writes_of_one_commit_share_a_version() {
        let s = MemoryStore::new();
        s.batch(vec![
            Write::Set { path: "c/a".into(), data: json!({}), merge: false },
            Write::Set { path: "c/b".into(), data: json!({}), merge: false },
        ])
        .await
        .unwrap();
        let a = s.get_doc("c/a").await.unwrap().unwrap().version;
        assert_eq!(a, s.get_doc("c/b").await.unwrap().unwrap().version);
        s.set("c/a", json!({ "x": 1 })).await.unwrap();
        assert_ne!(a, s.get_doc("c/a").await.unwrap().unwrap().version);
    }
}

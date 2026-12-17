//! Push notifications about timetable changes (port of `backend/fcm.js`).
//!
//! Builds the notification of each change document, filters the changes by
//! the user's preferences and groups, sends them to every device token, prunes
//! tokens FCM reports as dead, claims pending change documents atomically and
//! keeps the denormalized watch index of the user documents up to date.
//!
//! Changes are handled as `serde_json::Value` until they are described (the
//! documents may come from an older or newer prefetch), see `parse_change`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Days, SecondsFormat, Utc};
use chrono_tz::Europe::Prague;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{error, info, warn};

use crate::bakalari_parser::matches_group_filters;
use crate::change_detector::{
    create_change_summary, create_detailed_change_summary, fit_fcm_data_payload, is_describable_change,
    Change, DETAILED_BODY_MAX_BYTES, FCM_SAFE_DATA_BYTES,
};
use crate::error::{AppError, AppResult};
use crate::ports::{Clock, Messaging, SendOutcome};
use crate::store::{array_remove, Doc, Op, Precondition, Query, Store, Write};

/// FCM error codes that mean a token is permanently dead and should be pruned.
/// `messaging/invalid-argument` is NOT here: FCM returns it for a malformed
/// message too, so one bad payload must not wipe the tokens of every recipient.
/// Kept for reference; the `Messaging` port reports dead tokens as
/// `SendOutcome::InvalidToken`, which is what `find_dead_tokens` checks.
pub const DEAD_TOKEN_ERRORS: [&str; 2] = [
    "messaging/registration-token-not-registered",
    "messaging/invalid-registration-token",
];

/// A change found on Friday evening still matters on Monday morning; after
/// three days it is old news. (FCM's default is to keep an undelivered message
/// for four weeks.)
pub const CHANGE_TTL_SECONDS: i64 = 3 * 24 * 3600;

const DEFAULT_ICON: &str = "/icon-g-192.png";
const SCHEDULE_TYPE_LABELS: [(&str, &str); 3] = [("Actual", "AKTUÁLNÍ"), ("Next", "PŘÍŠTÍ"), ("Permanent", "STÁLÝ")];

/// Detector change types that no switch of its own covers (see the JS comments).
const PREFERENCE_KEYS_BY_CHANGE_TYPE: [(&str, &[&str]); 3] = [
    ("type_change", &["lesson_removed"]),
    ("lesson_restored", &["lesson_removed"]),
    ("lesson_replaced", &["substitution", "lesson_removed", "subject_change"]),
];

/// Switches the app turns on for a newly watched timetable; used for a switch
/// that was never stored.
const DEFAULT_ENABLED_CHANGES: [&str; 3] = ["lesson_removed", "substitution", "room_change"];

/// Attempts of the claim transaction (the Firestore `runTransaction` default).
const CLAIM_ATTEMPTS: usize = 5;

/// Firestore batch limit used by the backfill and the cleanup.
const BATCH_SIZE: usize = 450;
const DELETE_BATCH_SIZE: usize = 500;

/// Set once the watch index is known to be backfilled (one check per process).
static WATCH_INDEX_MIGRATED: AtomicBool = AtomicBool::new(false);

/// The notification of one change document for one user (`{ title, body, data, icon }`).
/// Every data value is a string, as FCM requires.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub title: String,
    pub body: String,
    pub data: BTreeMap<String, String>,
    pub icon: String,
}

/// Outcome of sending one notification to a list of tokens. `responses` has one
/// entry per token, in the same order (empty when there were no tokens).
#[derive(Debug, Clone, PartialEq)]
pub struct SendResult {
    pub success_count: usize,
    pub failure_count: usize,
    pub responses: Vec<SendOutcome>,
}

/// A user watching a timetable, as needed for the dispatch.
#[derive(Debug, Clone, PartialEq)]
pub struct WatchingUser {
    pub user_id: String,
    pub tokens: Vec<String>,
    /// `notificationTypes` of the watched timetable (None when absent or null).
    pub notification_types: Option<Value>,
    /// `[]` or `["all"]` = every group, otherwise normalized group names.
    pub group_filters: Vec<String>,
}

/// Denormalized index fields of a user document (see `derive_watch_index`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchIndex {
    pub watched_keys: Vec<String>,
    pub has_reminders: bool,
    pub watched_types: Vec<String>,
}

/// Result of `process_pending_changes` (`{ processedCount, sentCount }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingResult {
    pub processed_count: usize,
    pub sent_count: usize,
}

/// Result of `cleanup_old_changes` (`{ deleted, errors }`, plus `error` when the whole run failed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupResult {
    pub deleted: usize,
    pub errors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ───────────────────────────────────────────────────────────────────────────
// JS helpers
// ───────────────────────────────────────────────────────────────────────────

/// JS truthiness of an optional JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// JS `String(value)` of an optional JSON value (`undefined` and `null` included).
fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => i.to_string(),
            None => n.as_f64().map(|f| f.to_string()).unwrap_or_default(),
        },
        Some(other) => other.to_string(),
    }
}

/// ISO 8601 with milliseconds and `Z`, like JS `Date.prototype.toISOString`.
fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Sets `key` to `default` when it is missing or null.
fn fill(map: &mut serde_json::Map<String, Value>, key: &str, default: Value) {
    if map.get(key).is_none_or(Value::is_null) {
        map.insert(key.to_string(), default);
    }
}

/// `timetable && timetable.name` as the JS log texts print it.
fn timetable_name(timetable: &Value) -> String {
    if truthy(Some(timetable)) {
        js_string(timetable.get("name"))
    } else {
        js_string(Some(timetable))
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Changes
// ───────────────────────────────────────────────────────────────────────────

/// Parses a stored change into the `Change` type of the change detector.
/// Fields that older (or newer) prefetch documents may lack get the empty value
/// the text code can cope with: a missing `lesson` or `change` object, empty
/// texts, a missing `timetable`. A change without `type`, `day` or `hour` is not
/// a change (None).
pub fn parse_change(value: &Value) -> Option<Change> {
    let mut obj = value.as_object()?.clone();
    fill(&mut obj, "dayName", json!(""));
    fill(&mut obj, "description", json!(""));
    fill(&mut obj, "timestamp", json!(""));
    fill(&mut obj, "timetable", Value::Null);

    let mut lesson = match obj.get("lesson") {
        Some(l) if l.is_object() => l.clone(),
        _ => json!({}),
    };
    if let Some(fields) = lesson.as_object_mut() {
        fill(fields, "day", json!(0));
        fill(fields, "dayName", json!(""));
        fill(fields, "hour", json!(0));
        fill(fields, "subject", json!(""));
        fill(fields, "teacher", json!(""));
        fill(fields, "type", json!("normal"));
        fill(fields, "changed", json!(false));
    }
    obj.insert("lesson".to_string(), lesson);

    if let Some(fields) = obj.get_mut("change").and_then(Value::as_object_mut) {
        fill(fields, "field", json!(""));
        fill(fields, "type", json!(""));
    }
    serde_json::from_value(Value::Object(obj)).ok()
}

fn is_describable_value(value: &Value) -> bool {
    parse_change(value).is_some_and(|change| is_describable_change(&change))
}

/// The changes of a stored document that this version can put into words.
/// A newer prefetch may write a type this sender does not know yet; those are
/// dropped and logged, the rest of the document is sent as usual.
pub fn describable_changes(changes: &Value, doc_id: &str) -> Vec<Value> {
    let list: &[Value] = changes.as_array().map_or(&[], Vec::as_slice);
    let known: Vec<Value> = list.iter().filter(|c| is_describable_value(c)).cloned().collect();
    if known.len() < list.len() {
        let mut unknown: Vec<String> = Vec::new();
        for change in list.iter().filter(|c| !is_describable_value(c)) {
            let name = if truthy(change.get("type")) {
                js_string(change.get("type"))
            } else {
                "no type".to_string()
            };
            if !unknown.contains(&name) {
                unknown.push(name);
            }
        }
        warn!(
            "⚠️  {doc_id}: dropping {} change(s) of unknown type ({}) - written by a newer prefetch than this sender?",
            list.len() - known.len(),
            unknown.join(", ")
        );
    }
    known
}

/// Switches that let a change through (any one of them is enough).
/// A cancelled lesson that takes place with a substitute (`lesson_restored` with
/// `change.substitute`) is also a substitution.
pub fn preference_keys_for_change(change_type: &str, change: Option<&Value>) -> Vec<String> {
    let mut keys: Vec<String> = match PREFERENCE_KEYS_BY_CHANGE_TYPE.iter().find(|(t, _)| *t == change_type) {
        Some((_, keys)) => keys.iter().map(|k| k.to_string()).collect(),
        None => vec![change_type.to_string()],
    };
    if change_type == "lesson_restored"
        && truthy(change.and_then(|c| c.get("change")).and_then(|d| d.get("substitute")))
    {
        keys.push("substitution".to_string());
    }
    keys
}

/// The main switch of a change type.
pub fn preference_key_for_change(change_type: &str) -> String {
    preference_keys_for_change(change_type, None).swap_remove(0)
}

/// Keeps the changes that at least one of their switches enables. Without stored
/// switches for a key, the app's defaults apply.
pub fn filter_changes_by_preferences(changes: &[Value], notification_types: Option<&Value>) -> Vec<Value> {
    let prefs = notification_types
        .and_then(|n| n.get("changes"))
        .filter(|v| truthy(Some(v)));

    changes
        .iter()
        .filter(|change| {
            let Some(change_type) = change.get("type").and_then(Value::as_str) else {
                return false;
            };
            preference_keys_for_change(change_type, Some(change)).iter().any(|key| match prefs.and_then(|p| p.get(key.as_str())) {
                None => DEFAULT_ENABLED_CHANGES.contains(&key.as_str()),
                Some(enabled) => truthy(Some(enabled)),
            })
        })
        .cloned()
        .collect()
}

/// Keeps the changes of the user's groups. Changes without lesson info, and
/// whole-class lessons, always pass.
pub fn filter_changes_by_group(changes: &[Value], group_filters: &[String]) -> Vec<Value> {
    if group_filters.is_empty() || group_filters.iter().any(|f| f.as_str() == "all") {
        return changes.to_vec();
    }

    changes
        .iter()
        .filter(|change| {
            let change_type = js_string(change.get("type"));
            let Some(lesson) = change.get("lesson").filter(|l| truthy(Some(l))) else {
                info!("[FILTER CHANGE] ✅ PASS (no lesson info): {change_type}");
                return true;
            };
            let group = lesson.get("group").and_then(Value::as_str);
            let passes = matches_group_filters(group, group_filters);
            let subject = if truthy(lesson.get("subject")) {
                js_string(lesson.get("subject"))
            } else {
                change_type
            };
            let group_text = if truthy(lesson.get("group")) { js_string(lesson.get("group")) } else { String::new() };
            let verdict = if passes { "✅ PASS" } else { "❌ FAIL" };
            info!("[FILTER CHANGE] {verdict}: {subject}, group: \"{group_text}\"");
            passes
        })
        .cloned()
        .collect()
}

/// Notification of the changes of one timetable for one user. FCM data values
/// are strings; `timetableType` / `timetableId` / `scheduleType` are what the
/// service worker builds the notification tag from.
pub fn build_change_notification(timetable: &Value, changes: &[Change], clock: &dyn Clock) -> Notification {
    let summary = create_change_summary(changes);
    let detailed = create_detailed_change_summary(changes, DETAILED_BODY_MAX_BYTES);

    let schedule_type = timetable.get("scheduleType");
    let label = match schedule_type.and_then(Value::as_str).and_then(|s| SCHEDULE_TYPE_LABELS.iter().find(|(k, _)| *k == s)) {
        Some((_, label)) => label.to_string(),
        None if truthy(schedule_type) => js_string(schedule_type),
        None => String::new(),
    };
    let day = changes.first().map(|c| c.day.to_string()).unwrap_or_default();

    let data = BTreeMap::from([
        ("type".to_string(), "timetable_change".to_string()),
        ("timetableType".to_string(), js_string(timetable.get("type"))),
        ("timetableId".to_string(), js_string(timetable.get("id"))),
        ("scheduleType".to_string(), js_string(schedule_type)),
        ("changeCount".to_string(), changes.len().to_string()),
        ("day".to_string(), day),
        ("timestamp".to_string(), iso(clock.now())),
        ("detailedBody".to_string(), detailed),
    ]);

    Notification {
        title: format!("{} {label}: Změny v rozvrhu", js_string(timetable.get("name"))),
        body: summary,
        data,
        icon: DEFAULT_ICON.to_string(),
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Sending
// ───────────────────────────────────────────────────────────────────────────

/// Web Push headers: how long the push service keeps the message for an offline
/// device (TTL, seconds) and that it is delivered right away (Urgency).
fn webpush_options(ttl_seconds: Option<i64>) -> Option<Value> {
    ttl_seconds.map(|ttl| json!({ "headers": { "TTL": ttl.max(0).to_string(), "Urgency": "high" } }))
}

/// Sends the notification to each token (one FCM message per token, the
/// `Messaging` port has no multicast). `ttl_seconds` is the lifetime of an
/// undelivered message; without it the FCM defaults apply.
pub async fn send_notification_to_tokens(
    messaging: &dyn Messaging,
    tokens: &[String],
    notification: &Notification,
    ttl_seconds: Option<i64>,
) -> SendResult {
    if tokens.is_empty() {
        info!("⚠️  No tokens to send notification to");
        return SendResult { success_count: 0, failure_count: 0, responses: Vec::new() };
    }

    // FCM refuses a payload over 4096 B; title, body and ids are capped as a whole.
    let icon = if notification.icon.is_empty() { DEFAULT_ICON } else { notification.icon.as_str() };
    let mut fields = BTreeMap::new();
    fields.insert("title".to_string(), notification.title.clone());
    fields.insert("body".to_string(), notification.body.clone());
    fields.insert("icon".to_string(), icon.to_string());
    for (key, value) in &notification.data {
        fields.insert(key.clone(), value.clone());
    }
    let data = fit_fcm_data_payload(&fields, FCM_SAFE_DATA_BYTES);
    let webpush = webpush_options(ttl_seconds);

    let mut responses = Vec::with_capacity(tokens.len());
    for token in tokens {
        let mut message = json!({ "token": token, "data": data });
        if let Some(options) = &webpush {
            message["webpush"] = options.clone();
        }
        responses.push(messaging.send(message).await);
    }

    let success_count = responses.iter().filter(|r| matches!(r, SendOutcome::Sent(_))).count();
    let failure_count = responses.len() - success_count;
    info!("✅ Sent notification to {success_count}/{} devices", tokens.len());
    if failure_count > 0 {
        warn!("⚠️  Failed to send to {failure_count} devices");
    }
    SendResult { success_count, failure_count, responses }
}

/// Tokens of a send that FCM reported as permanently invalid (same order as the tokens).
pub fn find_dead_tokens(tokens: &[String], result: &SendResult) -> Vec<String> {
    result
        .responses
        .iter()
        .enumerate()
        .filter_map(|(idx, outcome)| match outcome {
            SendOutcome::InvalidToken(_) => tokens.get(idx).filter(|t| !t.is_empty()).cloned(),
            _ => None,
        })
        .collect()
}

/// Removes the tokens FCM reported as dead from the user document. Returns the
/// number of tokens pruned; a failure is logged and counts as none.
pub async fn prune_invalid_tokens(store: &dyn Store, user_id: &str, tokens: &[String], result: &SendResult) -> usize {
    let dead = find_dead_tokens(tokens, result);
    if dead.is_empty() {
        return 0;
    }
    let items: Vec<Value> = dead.iter().map(|t| json!(t)).collect();
    match store.update(&format!("users/{user_id}"), json!({ "tokens": array_remove(items) })).await {
        Ok(()) => {
            info!("🧽 [TOKENS] Pruned {} dead token(s) for user {user_id}", dead.len());
            dead.len()
        }
        Err(e) => {
            error!("[TOKENS] Failed to prune invalid tokens for {user_id}: {e}");
            0
        }
    }
}

/// What a notification says, without the time it is sent: two user documents
/// that would send exactly this to one device send it once.
pub fn notification_key(notification: &Notification) -> String {
    let data: BTreeMap<&String, &String> = notification.data.iter().filter(|(k, _)| k.as_str() != "timestamp").collect();
    serde_json::to_string(&json!([notification.title, notification.body, data])).unwrap_or_default()
}

/// The tokens that have not received this message yet, each once, now recorded
/// in `sent`. The key is token + message, so a different message to the same
/// device still goes.
pub fn take_unsent_tokens(tokens: &[String], sent: &mut HashSet<String>, message_key: &str) -> Vec<String> {
    let mut fresh = Vec::new();
    for token in tokens {
        if !sent.insert(format!("{message_key}\n{token}")) {
            continue;
        }
        fresh.push(token.clone());
    }
    fresh
}

// ───────────────────────────────────────────────────────────────────────────
// Watch index
// ───────────────────────────────────────────────────────────────────────────

/// Index fields derived from a `watchedTimetables` array:
/// `watchedKeys` (for `array-contains` queries), `hasReminders` and
/// `watchedTypes` (for the admin statistics).
pub fn derive_watch_index(watched_timetables: &Value) -> WatchIndex {
    let list: &[Value] = watched_timetables.as_array().map_or(&[], Vec::as_slice);
    let valid: Vec<&Value> = list
        .iter()
        .filter(|t| truthy(t.get("type")) && truthy(t.get("id")) && truthy(t.get("scheduleType")))
        .collect();

    let watched_keys = valid
        .iter()
        .map(|t| format!("{}_{}_{}", js_string(t.get("type")), js_string(t.get("id")), js_string(t.get("scheduleType"))))
        .collect();
    let watched_types: BTreeSet<String> = valid.iter().map(|t| js_string(t.get("type"))).collect();
    let has_reminders = list.iter().any(|t| {
        let reminders = t.get("notificationTypes").and_then(|n| n.get("reminders"));
        ["next_lesson_room", "next_lesson_teacher", "next_lesson_subject"]
            .iter()
            .any(|key| truthy(reminders.and_then(|r| r.get(*key))))
    });

    WatchIndex {
        watched_keys,
        has_reminders,
        watched_types: watched_types.into_iter().collect(),
    }
}

/// `sameList` of the JS code: `a` must be an array with the same strings.
fn same_list(a: Option<&Value>, b: &[String]) -> bool {
    a.and_then(Value::as_array)
        .is_some_and(|a| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.as_str() == Some(y.as_str())))
}

/// One-time backfill of the index fields onto the user documents, tracked by
/// the `system/migrations` flag. Errors are logged and the flag stays unset, so
/// the next run retries.
async fn run_watch_index_migration(store: &dyn Store, clock: &dyn Clock) -> AppResult<()> {
    const FLAG_PATH: &str = "system/migrations";
    let flag = store.get_doc(FLAG_PATH).await?;
    if truthy(flag.as_ref().and_then(|d| d.data.get("watchIndexV2"))) {
        return Ok(());
    }

    info!("🔧 [MIGRATION] Backfilling watch index on user docs...");
    let users = store.list("users", Query::new()).await?;
    let mut writes = Vec::new();
    for user in &users {
        let watched = user
            .data
            .get("preferences")
            .and_then(|p| p.get("watchedTimetables"))
            .unwrap_or(&Value::Null);
        let index = derive_watch_index(watched);
        let stored_keys = user.data.get("watchedKeys").filter(|v| truthy(Some(v)));
        let empty = json!([]);
        if same_list(Some(stored_keys.unwrap_or(&empty)), &index.watched_keys)
            && user.data.get("hasReminders").and_then(Value::as_bool) == Some(index.has_reminders)
            && same_list(user.data.get("watchedTypes"), &index.watched_types)
        {
            continue;
        }
        writes.push(Write::Update {
            path: user.path.clone(),
            fields: json!({
                "watchedKeys": index.watched_keys,
                "hasReminders": index.has_reminders,
                "watchedTypes": index.watched_types,
            }),
        });
    }
    let updated = writes.len();
    for chunk in writes.chunks(BATCH_SIZE) {
        store.batch(chunk.to_vec()).await?;
    }

    store
        .set_merge(
            FLAG_PATH,
            json!({ "watchIndexV1": true, "watchIndexV2": true, "watchIndexAt": iso(clock.now()) }),
        )
        .await?;
    info!("✅ [MIGRATION] Watch index backfilled ({updated} user docs updated)");
    Ok(())
}

async fn ensure_watch_index_migrated_with(store: &dyn Store, clock: &dyn Clock, migrated: &AtomicBool) {
    if migrated.load(Ordering::Relaxed) {
        return;
    }
    match run_watch_index_migration(store, clock).await {
        Ok(()) => migrated.store(true, Ordering::Relaxed),
        // Queries may miss un-migrated docs until this succeeds; log loudly, do not crash.
        Err(e) => error!("[MIGRATION] Watch index backfill failed: {e}"),
    }
}

/// Makes sure every user document carries the index fields (see `derive_watch_index`).
/// Costs one read per process once it is done.
pub async fn ensure_watch_index_migrated(store: &dyn Store, clock: &dyn Clock) {
    ensure_watch_index_migrated_with(store, clock, &WATCH_INDEX_MIGRATED).await;
}

/// Users watching the timetable, with their tokens and preferences.
pub async fn get_users_watching_timetable(
    store: &dyn Store,
    clock: &dyn Clock,
    timetable: &Value,
) -> AppResult<Vec<WatchingUser>> {
    let result = async {
        ensure_watch_index_migrated(store, clock).await;

        // Indexed query first; a full scan when the query fails.
        let watch_key = format!(
            "{}_{}_{}",
            js_string(timetable.get("type")),
            js_string(timetable.get("id")),
            js_string(timetable.get("scheduleType"))
        );
        let users = match store
            .list("users", Query::new().filter("watchedKeys", Op::ArrayContains, json!(watch_key)))
            .await
        {
            Ok(users) => users,
            Err(e) => {
                warn!("watchedKeys query failed, falling back to full scan: {e}");
                store.list("users", Query::new()).await?
            }
        };

        let mut watching = Vec::new();
        for user in &users {
            let Some(watched_list) = user
                .data
                .get("preferences")
                .and_then(|p| p.get("watchedTimetables"))
                .filter(|v| truthy(Some(v)))
                .and_then(Value::as_array)
            else {
                continue;
            };
            let Some(watched) = watched_list.iter().find(|w| {
                w.get("type") == timetable.get("type")
                    && w.get("id") == timetable.get("id")
                    && w.get("scheduleType") == timetable.get("scheduleType")
            }) else {
                continue;
            };
            let tokens: Vec<String> = user
                .data
                .get("tokens")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(|t| t.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            if tokens.is_empty() {
                continue;
            }

            // Backwards compatibility: groupFilter (one group) becomes groupFilters.
            let group_filters: Vec<String> = match watched.get("groupFilters").filter(|v| truthy(Some(v))) {
                Some(filters) => filters
                    .as_array()
                    .map(|list| list.iter().map(|f| js_string(Some(f))).collect())
                    .unwrap_or_default(),
                None if truthy(watched.get("groupFilter")) => vec![js_string(watched.get("groupFilter"))],
                None => vec!["all".to_string()],
            };
            let notification_types = watched.get("notificationTypes").filter(|v| truthy(Some(v))).cloned();

            watching.push(WatchingUser {
                user_id: user.id.clone(),
                tokens,
                notification_types,
                group_filters,
            });
        }
        Ok(watching)
    }
    .await;
    if let Err(e) = &result {
        error!("Failed to get users watching timetable: {e}");
    }
    result
}

// ───────────────────────────────────────────────────────────────────────────
// Processing
// ───────────────────────────────────────────────────────────────────────────

/// Claims a change document: `sent` false → true, in a transaction. Returns its
/// data when this run won the claim; None when it was already sent or vanished.
async fn try_claim_change(store: &dyn Store, clock: &dyn Clock, doc: &Doc) -> AppResult<Option<Value>> {
    for _ in 0..CLAIM_ATTEMPTS {
        let fresh = match store.get_doc(&doc.path).await? {
            Some(fresh) => fresh,
            None => return Ok(None),
        };
        if truthy(fresh.data.get("sent")) {
            return Ok(None);
        }
        let writes = vec![Write::Update {
            path: doc.path.clone(),
            fields: json!({ "sent": true, "sentAt": iso(clock.now()) }),
        }];
        let preconditions = vec![Precondition { path: doc.path.clone(), version: Some(fresh.version.clone()) }];
        if store.commit(writes, preconditions).await? {
            return Ok(Some(fresh.data));
        }
    }
    Err(AppError::Store(format!("claim of {} kept conflicting", doc.id)))
}

/// What one run of `process_pending_changes` sends for one change document.
struct ChangeDispatch<'a> {
    store: &'a dyn Store,
    messaging: &'a dyn Messaging,
    clock: &'a dyn Clock,
    doc_id: &'a str,
    timetable: &'a Value,
    changes: &'a [Value],
}

/// Sends the change document to one user. Returns the number of devices that got it.
async fn send_to_user(ctx: &ChangeDispatch<'_>, user: &WatchingUser, sent: &mut HashSet<String>) -> AppResult<usize> {
    let filtered = filter_changes_by_preferences(ctx.changes, user.notification_types.as_ref());
    let filtered = filter_changes_by_group(&filtered, &user.group_filters);
    if filtered.is_empty() {
        info!("⏭️  No relevant changes for user {}", user.user_id);
        return Ok(0);
    }

    let typed: Vec<Change> = filtered.iter().filter_map(parse_change).collect();
    let notification = build_change_notification(ctx.timetable, &typed, ctx.clock);
    // Last line of defence: never a notification without a text.
    if notification.body.is_empty() {
        warn!("⚠️  {}: empty notification text for user {}, not sent", ctx.doc_id, user.user_id);
        return Ok(0);
    }

    let tokens = take_unsent_tokens(&user.tokens, sent, &notification_key(&notification));
    if tokens.is_empty() {
        info!("⏭️  Devices of user {} already got this notification", user.user_id);
        return Ok(0);
    }

    let result = send_notification_to_tokens(ctx.messaging, &tokens, &notification, Some(CHANGE_TTL_SECONDS)).await;
    let delivered = result.success_count;
    prune_invalid_tokens(ctx.store, &user.user_id, &tokens, &result).await;
    Ok(delivered)
}

async fn process_pending_inner(store: &dyn Store, messaging: &dyn Messaging, clock: &dyn Clock) -> AppResult<PendingResult> {
    let pending = store.list("changes", Query::new().filter("sent", Op::Eq, json!(false))).await?;
    if pending.is_empty() {
        info!("✅ No pending changes to process");
        return Ok(PendingResult::default());
    }
    info!("📊 Found {} pending change documents", pending.len());

    let mut processed_count = 0;
    let mut sent_count = 0;
    for doc in &pending {
        // Whoever flips sent:false -> true wins; the rest skip.
        let change_data = match try_claim_change(store, clock, doc).await {
            Ok(Some(data)) => data,
            Ok(None) => continue,
            Err(e) => {
                error!("Failed to claim change {}: {e}", doc.id);
                continue;
            }
        };

        let timetable = change_data.get("timetable").cloned().unwrap_or(Value::Null);
        let changes = describable_changes(change_data.get("changes").unwrap_or(&Value::Null), &doc.id);
        let watching = if changes.is_empty() {
            Vec::new()
        } else {
            get_users_watching_timetable(store, clock, &timetable).await?
        };

        if watching.is_empty() {
            let reason = if changes.is_empty() { "no change to describe" } else { "no users watching" };
            info!("⏭️  Skipping {} - {reason}", timetable_name(&timetable));
            // Recorded, so the admin shows "no watchers" instead of a delivery that never finishes.
            store.update(&doc.path, json!({ "sentToUsers": 0, "sentToDevices": 0 })).await?;
            processed_count += 1;
            continue;
        }

        let ctx = ChangeDispatch {
            store,
            messaging,
            clock,
            doc_id: &doc.id,
            timetable: &timetable,
            changes: &changes,
        };
        let mut total_sent = 0;
        let mut sent_messages = HashSet::new();
        for user in &watching {
            match send_to_user(&ctx, user, &mut sent_messages).await {
                Ok(delivered) => total_sent += delivered,
                Err(e) => error!("Failed to send to user {}: {e}", user.user_id),
            }
        }

        // Record delivery stats (already marked sent during the claim).
        store
            .update(&doc.path, json!({ "sentToUsers": watching.len(), "sentToDevices": total_sent }))
            .await?;
        info!("✅ Sent notifications for {} to {total_sent} devices", timetable_name(&timetable));
        processed_count += 1;
        sent_count += total_sent;
    }

    info!("\n✅ Processed {processed_count} change documents, sent {sent_count} notifications");
    Ok(PendingResult { processed_count, sent_count })
}

/// Sends the notifications of all pending change documents (`sent == false`).
/// Safe to run concurrently: each document is claimed once.
pub async fn process_pending_changes(store: &dyn Store, messaging: &dyn Messaging, clock: &dyn Clock) -> AppResult<PendingResult> {
    info!("\n🔔 Processing pending notification changes...");
    let result = process_pending_inner(store, messaging, clock).await;
    if let Err(e) = &result {
        error!("❌ Failed to process pending changes: {e}");
    }
    result
}

/// Start of the period to keep: `days_to_keep` local (Prague) calendar days ago, as ISO text.
fn cutoff_iso(now: DateTime<Utc>, days_to_keep: i64) -> String {
    let local = now.with_timezone(&Prague);
    let days = Days::new(days_to_keep.unsigned_abs());
    let cutoff = if days_to_keep >= 0 { local.checked_sub_days(days) } else { local.checked_add_days(days) };
    cutoff.map_or_else(|| iso(now), |c| iso(c.with_timezone(&Utc)))
}

async fn cleanup_old_changes_inner(store: &dyn Store, clock: &dyn Clock, days_to_keep: i64) -> AppResult<CleanupResult> {
    let cutoff = cutoff_iso(clock.now(), days_to_keep);
    info!("\n🧹 [CLEANUP CHANGES] Starting cleanup of changes older than {days_to_keep} days (before {cutoff})");

    // Filtered on a single field only (no composite index needed); `sent` is checked below.
    let snapshot = store.list("changes", Query::new().filter("sentAt", Op::Lt, json!(cutoff))).await?;
    let stale: Vec<Doc> = snapshot.into_iter().filter(|d| d.data.get("sent") == Some(&json!(true))).collect();
    if stale.is_empty() {
        info!("   No old changes to clean up");
        return Ok(CleanupResult { deleted: 0, errors: 0, error: None });
    }
    info!("   Found {} old changes to delete", stale.len());

    let mut deleted = 0;
    let mut errors = 0;
    for (index, chunk) in stale.chunks(DELETE_BATCH_SIZE).enumerate() {
        let writes: Vec<Write> = chunk.iter().map(|d| Write::Delete { path: d.path.clone() }).collect();
        match store.batch(writes).await {
            Ok(()) => {
                deleted += chunk.len();
                info!("   Deleted batch {}: {} changes", index + 1, chunk.len());
            }
            Err(e) => {
                errors += chunk.len();
                error!("   Error deleting batch {}: {e}", index + 1);
            }
        }
    }
    info!("✅ [CLEANUP CHANGES] Completed: {deleted} deleted, {errors} errors\n");
    Ok(CleanupResult { deleted, errors, error: None })
}

/// Deletes the sent change documents older than `days_to_keep` days (the job uses 2).
pub async fn cleanup_old_changes(store: &dyn Store, clock: &dyn Clock, days_to_keep: i64) -> CleanupResult {
    match cleanup_old_changes_inner(store, clock, days_to_keep).await {
        Ok(result) => result,
        Err(e) => {
            error!("❌ [CLEANUP CHANGES ERROR] Failed to cleanup old changes: {e}");
            CleanupResult { deleted: 0, errors: 1, error: Some(e.to_string()) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{FakeMessaging, FixedClock};
    use crate::store::MemoryStore;
    use chrono::TimeZone;

    const TT_CLASS: &str = "Class_ZL_Actual";

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 9, 7, 0, 0).unwrap()
    }

    fn clock() -> FixedClock {
        FixedClock::new(now())
    }

    fn timetable() -> Value {
        json!({ "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual" })
    }

    fn lesson(subject: &str, teacher: &str, group: &str) -> Value {
        json!({ "subject": subject, "teacher": teacher, "room": "A102", "group": group, "date": "2026-11-09" })
    }

    /// A stored change of the timetable (`type`, hour, lesson, `change` detail).
    fn change(kind: &str, hour: i64, lesson: Value, detail: Option<Value>) -> Value {
        let mut value = json!({
            "type": kind, "day": 0, "dayName": "Po", "hour": hour,
            "lesson": lesson, "timetable": timetable(), "description": format!("{kind} {hour}"),
        });
        if let Some(detail) = detail {
            value["change"] = detail;
        }
        value
    }

    fn default_changes() -> Value {
        json!({ "lesson_removed": true, "substitution": true, "room_change": true, "lesson_added": false, "subject_change": false })
    }

    /// Watching user: one timetable with its notification switches and groups.
    fn user(tokens: &[&str], group_filters: &[&str], changes: Value) -> Value {
        json!({
            "tokens": tokens,
            "watchedKeys": [TT_CLASS],
            "preferences": { "watchedTimetables": [{
                "type": "Class", "id": "ZL", "scheduleType": "Actual",
                "groupFilters": group_filters,
                "notificationTypes": { "changes": changes },
            }] },
        })
    }

    fn main_changes() -> Vec<Value> {
        vec![
            change("substitution", 1, lesson("Angličtina", "J. Ukázková", "1.sk"),
                Some(json!({ "field": "teacher", "oldValue": "A. První", "newValue": "C. Třetí", "type": "substitution" }))),
            change("room_change", 2, lesson("Matematika", "J. Ukázková", ""),
                Some(json!({ "field": "room", "oldValue": "A102", "newValue": "B5", "type": "room_change" }))),
            change("lesson_added", 3, lesson("Fyzika", "J. Ukázková", ""), None),
        ]
    }

    fn change_doc(changes: Vec<Value>, timestamp: &str) -> Value {
        json!({ "timetable": timetable(), "weekStart": "2026-11-09", "changes": changes, "timestamp": timestamp, "sent": false })
    }

    /// Store with the migration flag already set, so no backfill runs.
    async fn store_with(docs: &[(&str, Value)]) -> MemoryStore {
        let store = MemoryStore::new();
        store.set("system/migrations", json!({ "watchIndexV1": true, "watchIndexV2": true })).await.unwrap();
        for (path, data) in docs {
            store.set(path, data.clone()).await.unwrap();
        }
        store
    }

    /// Sent messages addressed to one token.
    fn sent_to(messaging: &FakeMessaging, token: &str) -> Vec<Value> {
        messaging
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["token"] == json!(token))
            .cloned()
            .collect()
    }

    fn parsed(changes: &[Value]) -> Vec<Change> {
        changes.iter().filter_map(parse_change).collect()
    }

    // ─── payload (fcm-payload.test.js) ───────────────────────────────────

    #[tokio::test]
    async fn payload_fits_the_fcm_limit_and_keeps_ids() {
        let many: Vec<Value> = (0..200)
            .map(|i| change("substitution", i % 10, lesson(&format!("Předmět s dlouhým názvem číslo {i}"), "Ing. Synt. Vzorová", ""),
                Some(json!({ "field": "teacher", "oldValue": "Ing. Synt. Vzorová", "newValue": "Mgr. Zástupová", "type": "substitution" }))))
            .collect();
        let tt = json!({ "type": "Class", "id": "ZL", "name": "Třída s velmi dlouhým názvem ".repeat(10), "scheduleType": "Actual" });
        let mut n = build_change_notification(&tt, &parsed(&many), &clock());
        n.body = "Dlouhé shrnutí změn ✏️ ".repeat(200);

        let messaging = FakeMessaging::new();
        send_notification_to_tokens(&messaging, &["tok".to_string()], &n, None).await;
        let message = messaging.sent.lock().unwrap().last().cloned().unwrap();
        let data = message["data"].as_object().unwrap();
        assert!(serde_json::to_string(data).unwrap().len() <= FCM_SAFE_DATA_BYTES);
        for value in data.values() {
            assert!(value.is_string());
        }
        assert_eq!(data["timetableId"], "ZL", "ids are never cut");
        assert!(data["title"].as_str().unwrap().starts_with("Třída s velmi dlouhým názvem"));
    }

    #[tokio::test]
    async fn small_message_passes_unchanged() {
        let n = build_change_notification(
            &json!({ "type": "Class", "id": "ZL", "name": "2.A", "scheduleType": "Next" }),
            &parsed(&main_changes()[..1]),
            &clock(),
        );
        let messaging = FakeMessaging::new();
        send_notification_to_tokens(&messaging, &["tok".to_string()], &n, None).await;
        let data = messaging.sent.lock().unwrap()[0]["data"].clone();
        assert_eq!(data["body"], json!(n.body));
        assert_eq!(data["detailedBody"], json!(n.data["detailedBody"]));
    }

    #[tokio::test]
    async fn watch_index_is_derived_and_backfilled() {
        assert_eq!(
            derive_watch_index(&json!([
                { "type": "Room", "id": "1", "scheduleType": "Actual" },
                { "type": "Class", "id": "ZL", "scheduleType": "Next" },
                { "type": "Room", "id": "2", "scheduleType": "Next" },
                { "type": "Teacher" },
            ])).watched_types,
            vec!["Class".to_string(), "Room".to_string()]
        );
        assert_eq!(
            derive_watch_index(&Value::Null),
            WatchIndex { watched_keys: vec![], has_reminders: false, watched_types: vec![] }
        );

        let store = MemoryStore::new();
        store.set("system/migrations", json!({ "watchIndexV1": true })).await.unwrap();
        store.set("users/anon-0b7f", json!({
            "tokens": ["t"],
            "watchedKeys": ["Class_ZL_Actual"],
            "hasReminders": false,
            "preferences": { "watchedTimetables": [
                { "type": "Class", "id": "ZL", "scheduleType": "Actual" },
                { "type": "Room", "id": "17", "scheduleType": "Next" },
                { "type": "Class", "id": "ZK", "scheduleType": "Actual" },
            ] },
        })).await.unwrap();
        let migrated = AtomicBool::new(false);
        ensure_watch_index_migrated_with(&store, &clock(), &migrated).await;
        assert!(migrated.load(Ordering::Relaxed));

        let user = store.get("users/anon-0b7f").await.unwrap().unwrap();
        assert_eq!(user["watchedTypes"], json!(["Class", "Room"]));
        assert_eq!(user["watchedKeys"], json!(["Class_ZL_Actual", "Room_17_Next", "Class_ZK_Actual"]));
        assert_eq!(store.get("system/migrations").await.unwrap().unwrap()["watchIndexV2"], json!(true));
    }

    // ─── preferences (notifications.test.js, change-matrix.test.js) ─────

    fn prefs(changes: Value) -> Value {
        json!({ "changes": changes })
    }

    fn change_of(kind: &str, extra: Value) -> Value {
        let mut value = json!({
            "type": kind, "day": 0, "dayName": "Po", "hour": 3,
            "lesson": { "subject": "Matematika", "teacher": "J. Ukázková", "room": "A102" },
            "change": { "newValue": "removed" },
        });
        for (key, v) in extra.as_object().unwrap() {
            value[key] = v.clone();
        }
        value
    }

    #[test]
    fn cancelled_lesson_is_gated_by_the_cancellation_switch() {
        assert_eq!(preference_key_for_change("type_change"), "lesson_removed");
        assert_eq!(preference_key_for_change("substitution"), "substitution");
        let cancelled = change_of("type_change", json!({}));
        let defaults = prefs(default_changes());
        let all_off = prefs(json!({ "lesson_removed": false, "substitution": false, "room_change": false, "lesson_added": false, "subject_change": false }));
        assert_eq!(filter_changes_by_preferences(std::slice::from_ref(&cancelled), Some(&defaults)), vec![cancelled.clone()]);
        assert!(filter_changes_by_preferences(std::slice::from_ref(&cancelled), Some(&all_off)).is_empty());
        // never stored: the important ones still pass
        assert_eq!(filter_changes_by_preferences(std::slice::from_ref(&cancelled), Some(&prefs(json!({})))), vec![cancelled.clone()]);
        assert!(filter_changes_by_preferences(&[change_of("lesson_added", json!({}))], Some(&prefs(json!({})))).is_empty());
    }

    #[test]
    fn other_change_types_keep_their_own_switches() {
        let sub = change_of("substitution", json!({}));
        let room = change_of("room_change", json!({}));
        let added = change_of("lesson_added", json!({}));
        let all = [sub.clone(), room.clone(), added.clone()];
        let defaults = prefs(default_changes());
        assert_eq!(filter_changes_by_preferences(&all, Some(&defaults)), vec![sub.clone(), room.clone()]);
        let with_added = prefs(json!({ "lesson_removed": true, "substitution": true, "room_change": true, "lesson_added": true }));
        assert_eq!(filter_changes_by_preferences(&all, Some(&with_added)), all.to_vec());
        // no preferences at all: the app's defaults
        let subject = change_of("subject_change", json!({}));
        let four = [sub.clone(), room.clone(), added.clone(), subject.clone()];
        assert_eq!(filter_changes_by_preferences(&four, None), vec![sub.clone(), room.clone()]);
        assert_eq!(filter_changes_by_preferences(&[sub.clone(), added.clone()], None), vec![sub.clone()]);
        let reminders_only = json!({ "reminders": { "next_lesson_room": true } });
        assert_eq!(filter_changes_by_preferences(&[change_of("type_change", json!({})), added], Some(&reminders_only)),
            vec![change_of("type_change", json!({}))]);
    }

    #[test]
    fn lesson_replaced_reaches_users_through_any_of_its_three_switches() {
        let replaced = change_of("lesson_replaced", json!({
            "lesson": { "subject": "Fyzika", "teacher": "P. Novák", "room": "A102" },
            "change": { "field": "lesson", "oldValue": "Matematika", "newValue": "Fyzika" },
        }));
        let list = std::slice::from_ref(&replaced);
        assert_eq!(filter_changes_by_preferences(list, Some(&prefs(default_changes()))), vec![replaced.clone()]);
        for key in ["lesson_removed", "substitution", "subject_change"] {
            let only = json!({ "lesson_removed": false, "substitution": false, "room_change": false, "lesson_added": false, "subject_change": false, key: true });
            assert_eq!(filter_changes_by_preferences(list, Some(&prefs(only))), vec![replaced.clone()], "{key}");
        }
        let silent = json!({ "lesson_removed": false, "substitution": false, "subject_change": false, "room_change": true, "lesson_added": true });
        assert!(filter_changes_by_preferences(list, Some(&prefs(silent))).is_empty());
        assert_eq!(filter_changes_by_preferences(list, Some(&prefs(json!({})))), vec![replaced.clone()]);
        assert!(filter_changes_by_preferences(&[change_of("subject_change", json!({}))], Some(&prefs(default_changes()))).is_empty());
    }

    #[test]
    fn called_off_cancellation_keys() {
        assert_eq!(preference_key_for_change("lesson_restored"), "lesson_removed");
        let restored = change_of("lesson_restored", json!({}));
        let with_substitute = change_of("lesson_restored", json!({ "change": { "field": "type", "oldValue": "removed", "newValue": "normal", "substitute": "K. Malá" } }));
        assert_eq!(preference_keys_for_change("lesson_restored", Some(&with_substitute)), vec!["lesson_removed", "substitution"]);
        assert_eq!(preference_keys_for_change("lesson_restored", Some(&restored)), vec!["lesson_removed"]);
        let off = prefs(json!({ "lesson_removed": false, "substitution": true }));
        assert_eq!(filter_changes_by_preferences(std::slice::from_ref(&with_substitute), Some(&off)), vec![with_substitute.clone()]);
        assert!(filter_changes_by_preferences(&[restored], Some(&prefs(json!({ "lesson_removed": false })))).is_empty());
    }

    // ─── tokens and messages ─────────────────────────────────────────────

    #[test]
    fn only_invalid_token_outcomes_are_dead() {
        let tokens: Vec<String> = ["ok", "gone", "bad-payload", "malformed"].iter().map(|s| s.to_string()).collect();
        let result = SendResult {
            success_count: 1,
            failure_count: 3,
            responses: vec![
                SendOutcome::Sent("m".into()),
                SendOutcome::InvalidToken("messaging/registration-token-not-registered".into()),
                SendOutcome::Failed { code: "messaging/invalid-argument".into(), message: "bad".into() },
                SendOutcome::InvalidToken("messaging/invalid-registration-token".into()),
            ],
        };
        assert_eq!(find_dead_tokens(&tokens, &result), vec!["gone".to_string(), "malformed".to_string()]);
        let all_invalid = SendResult {
            success_count: 0,
            failure_count: 4,
            responses: tokens.iter().map(|_| SendOutcome::Failed { code: "messaging/invalid-argument".into(), message: String::new() }).collect(),
        };
        assert!(find_dead_tokens(&tokens, &all_invalid).is_empty());
        let empty = SendResult { success_count: 0, failure_count: 0, responses: vec![] };
        assert!(find_dead_tokens(&tokens, &empty).is_empty());
        assert!(!DEAD_TOKEN_ERRORS.contains(&"messaging/invalid-argument"));
    }

    #[test]
    fn change_notification_carries_type_id_and_schedule() {
        let mut change_value = change_of("substitution", json!({ "day": 3 }));
        change_value["day"] = json!(3);
        let n = build_change_notification(
            &json!({ "type": "Class", "id": "ZL", "name": "ZL", "scheduleType": "Next" }),
            &parsed(&[change_value]),
            &clock(),
        );
        assert_eq!(n.title, "ZL PŘÍŠTÍ: Změny v rozvrhu");
        assert_eq!(n.data["type"], "timetable_change");
        assert_eq!(n.data["timetableType"], "Class");
        assert_eq!(n.data["timetableId"], "ZL");
        assert_eq!(n.data["scheduleType"], "Next");
        assert_eq!(n.data["day"], "3");
        assert_eq!(n.data["changeCount"], "1");
        assert_eq!(n.data["timestamp"], "2026-11-09T07:00:00.000Z");
        assert_eq!(n.icon, DEFAULT_ICON);

        let numeric = build_change_notification(
            &json!({ "type": "Room", "id": 17, "name": "17", "scheduleType": "Permanent" }),
            &parsed(&[change_of("room_change", json!({}))]),
            &clock(),
        );
        assert_eq!(numeric.data["timetableId"], "17");
        assert_eq!(numeric.title, "17 STÁLÝ: Změny v rozvrhu");
    }

    #[test]
    fn notification_key_ignores_the_send_time() {
        let mut a = build_change_notification(&timetable(), &parsed(&main_changes()[..1]), &clock());
        let mut b = a.clone();
        b.data.insert("timestamp".to_string(), "2030-01-01T00:00:00.000Z".to_string());
        assert_eq!(notification_key(&a), notification_key(&b));
        a.body.push('!');
        assert_ne!(notification_key(&a), notification_key(&b));
        let tokens = vec!["t".to_string(), "t".to_string()];
        let mut sent = HashSet::new();
        assert_eq!(take_unsent_tokens(&tokens, &mut sent, "k"), vec!["t".to_string()]);
        assert!(take_unsent_tokens(&tokens, &mut sent, "k").is_empty());
        assert_eq!(take_unsent_tokens(&tokens, &mut sent, "other").len(), 1);
    }

    #[test]
    fn unknown_change_types_are_dropped_and_bare_changes_survive() {
        let list = json!([
            change_of("substitution", json!({})),
            change_of("lesson_moved", json!({})),
            { "hour": 5 },
            null,
        ]);
        let kept = describable_changes(&list, "c1");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["type"], "substitution");
        let bare = json!([{ "type": "substitution", "day": 0, "hour": 3 }]);
        assert_eq!(describable_changes(&bare, "c2").len(), 1);
        assert!(describable_changes(&json!({}), "c3").is_empty());
    }

    // ─── processing (fcm-send.test.js) ───────────────────────────────────

    #[tokio::test]
    async fn change_is_sent_to_watchers_and_the_document_is_recorded() {
        let store = store_with(&[
            ("users/u1", user(&["t1a", "t1b"], &["all"], default_changes())),
            ("users/u2", user(&["t2"], &["all"], default_changes())),
            ("changes/c1", change_doc(main_changes(), "2026-11-09T07:00:00.000Z")),
        ]).await;
        let messaging = FakeMessaging::new();
        let result = process_pending_changes(&store, &messaging, &clock()).await.unwrap();
        assert_eq!(result, PendingResult { processed_count: 1, sent_count: 3 });
        assert_eq!(messaging.sent.lock().unwrap().len(), 3, "one message per device");
        let first = sent_to(&messaging, "t1a");
        assert_eq!(first[0]["data"]["title"], "1.A AKTUÁLNÍ: Změny v rozvrhu");
        assert_eq!(first[0]["data"]["type"], "timetable_change");

        let doc = store.get("changes/c1").await.unwrap().unwrap();
        assert_eq!(doc["sent"], true);
        assert_eq!(doc["sentAt"], "2026-11-09T07:00:00.000Z");
        assert_eq!(doc["sentToUsers"], 2);
        assert_eq!(doc["sentToDevices"], 3);

        let again = process_pending_changes(&store, &messaging, &clock()).await.unwrap();
        assert_eq!(again, PendingResult::default());
        assert_eq!(messaging.sent.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn already_claimed_document_is_skipped() {
        let store = store_with(&[
            ("users/u1", user(&["t1"], &["all"], default_changes())),
            ("changes/c1", change_doc(main_changes(), "2026-11-09T07:00:00.000Z")),
        ]).await;
        let doc = Doc { path: "changes/c1".into(), id: "c1".into(), data: Value::Null, version: String::new() };
        store.update("changes/c1", json!({ "sent": true })).await.unwrap();
        assert!(try_claim_change(&store, &clock(), &doc).await.unwrap().is_none());
        let messaging = FakeMessaging::new();
        assert_eq!(process_pending_changes(&store, &messaging, &clock()).await.unwrap(), PendingResult::default());
        assert!(messaging.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn group_and_preference_filters_give_each_user_their_own_changes() {
        let off = json!({ "lesson_removed": false, "substitution": false, "room_change": false, "lesson_added": false, "subject_change": false });
        let store = store_with(&[
            ("users/defaults", user(&["t-defaults"], &["all"], default_changes())),
            ("users/group2", user(&["t-group2"], &["2.sk"], default_changes())),
            ("users/group1", user(&["t-group1"], &["1.sk"], json!({ "lesson_removed": true, "substitution": true, "room_change": false, "lesson_added": false, "subject_change": false }))),
            ("users/added", user(&["t-added"], &["all"], json!({ "lesson_removed": false, "substitution": false, "room_change": false, "lesson_added": true, "subject_change": false }))),
            ("users/off", user(&["t-off"], &["all"], off)),
            ("users/other", { let mut u = user(&["t-other"], &["all"], default_changes()); u["preferences"]["watchedTimetables"][0]["id"] = json!("XX"); u }),
            ("users/next", { let mut u = user(&["t-next"], &["all"], default_changes()); u["preferences"]["watchedTimetables"][0]["scheduleType"] = json!("Next"); u }),
            ("users/legacy-filter", { let mut u = user(&["t-legacy"], &["all"], default_changes()); u["preferences"]["watchedTimetables"][0] = json!({ "type": "Class", "id": "ZL", "scheduleType": "Actual", "groupFilter": "2.sk" }); u }),
            ("users/no-token", user(&[], &["all"], default_changes())),
            ("changes/c1", change_doc(main_changes(), "2026-11-09T07:00:00.000Z")),
        ]).await;
        let messaging = FakeMessaging::new();
        process_pending_changes(&store, &messaging, &clock()).await.unwrap();

        let body = |token: &str| sent_to(&messaging, token).first().map(|m| format!("{}: {}", m["data"]["changeCount"].as_str().unwrap(), m["data"]["body"].as_str().unwrap()));
        assert_eq!(body("t-defaults").as_deref(), Some("2: Po 1.h: Angličtina - supluje C. Třetí; Po 2.h: Matematika - učebna B5"));
        assert_eq!(body("t-group2").as_deref(), Some("1: Po 2.h: Matematika - učebna B5"));
        assert_eq!(body("t-group1").as_deref(), Some("1: Po 1.h: Angličtina - supluje C. Třetí"));
        assert_eq!(body("t-added").as_deref(), Some("1: Po 3.h: Přidána Fyzika"));
        assert_eq!(body("t-legacy").as_deref(), Some("1: Po 2.h: Matematika - učebna B5"), "old single groupFilter is honoured");
        assert_eq!(body("t-off"), None);
        assert_eq!(body("t-other"), None, "watches another class");
        assert_eq!(body("t-next"), None, "watches the next week of this class");
        assert_eq!(messaging.sent.lock().unwrap().len(), 5, "one message per device");

        let doc = store.get("changes/c1").await.unwrap().unwrap();
        assert_eq!(doc["sentToUsers"], 6, "watchers with a token");
        assert_eq!(doc["sentToDevices"], 5);
    }

    #[tokio::test]
    async fn dead_tokens_are_pruned_and_only_those() {
        let store = store_with(&[
            ("users/u1", user(&["dead", "alive", "bad-message"], &["all"], default_changes())),
            ("users/u2", user(&["t2"], &["all"], default_changes())),
            ("changes/c1", change_doc(main_changes(), "2026-11-09T07:00:00.000Z")),
        ]).await;
        let messaging = FakeMessaging::new();
        messaging.invalid.lock().unwrap().push("dead".into());
        messaging.failing.lock().unwrap().push("bad-message".into());
        let result = process_pending_changes(&store, &messaging, &clock()).await.unwrap();
        assert_eq!(result.sent_count, 2, "only delivered devices count");
        assert_eq!(store.get("users/u1").await.unwrap().unwrap()["tokens"], json!(["alive", "bad-message"]));
        assert_eq!(store.get("users/u2").await.unwrap().unwrap()["tokens"], json!(["t2"]));
        assert_eq!(store.get("changes/c1").await.unwrap().unwrap()["sentToDevices"], 2);
    }

    #[tokio::test]
    async fn device_under_two_user_documents_gets_the_change_once() {
        let store = store_with(&[
            ("users/anon-new", user(&["shared", "own-new"], &["all"], default_changes())),
            ("users/anonymous-1733211111111", user(&["shared"], &["all"], default_changes())),
            ("users/anon-third", user(&["own-third", "shared", "own-third"], &["all"], default_changes())),
            ("changes/c1", change_doc(main_changes(), "2026-11-09T07:00:00.000Z")),
        ]).await;
        let messaging = FakeMessaging::new();
        let result = process_pending_changes(&store, &messaging, &clock()).await.unwrap();
        assert_eq!(sent_to(&messaging, "shared").len(), 1, "once, not three times");
        let tokens: Vec<Value> = messaging.sent.lock().unwrap().iter().map(|m| m["token"].clone()).collect();
        assert_eq!(tokens, vec![json!("shared"), json!("own-new"), json!("own-third")]);
        assert_eq!(result.sent_count, 3);
        assert_eq!(store.get("changes/c1").await.unwrap().unwrap()["sentToDevices"], 3);
        assert_eq!(store.get("users/anonymous-1733211111111").await.unwrap().unwrap()["tokens"], json!(["shared"]));
    }

    #[tokio::test]
    async fn same_token_with_other_preferences_gets_both_messages_in_any_order() {
        let only_substitution = json!({ "lesson_removed": true, "substitution": true, "room_change": false, "lesson_added": false, "subject_change": false });
        let only_room = json!({ "lesson_removed": true, "substitution": false, "room_change": true, "lesson_added": false, "subject_change": false });
        for order in [["attacker", "victim"], ["victim", "attacker"]] {
            let mut docs: Vec<(String, Value)> = vec![
                ("users/attacker".into(), user(&["victim-device"], &["all"], only_substitution.clone())),
                ("users/victim".into(), user(&["victim-device"], &["all"], only_room.clone())),
                ("changes/c1".into(), change_doc(main_changes(), "2026-11-09T07:00:00.000Z")),
            ];
            docs.sort_by_key(|(p, _)| order.iter().position(|o| p.contains(o)).unwrap_or(9));
            let refs: Vec<(&str, Value)> = docs.iter().map(|(p, v)| (p.as_str(), v.clone())).collect();
            let store = store_with(&refs).await;
            let messaging = FakeMessaging::new();
            process_pending_changes(&store, &messaging, &clock()).await.unwrap();
            let bodies: Vec<String> = sent_to(&messaging, "victim-device").iter().map(|m| m["data"]["body"].as_str().unwrap().to_string()).collect();
            assert_eq!(bodies.len(), 2, "order {order:?}");
            assert!(bodies.iter().any(|b| b.contains("B5")), "the room change arrives: {bodies:?}");
        }
    }

    #[tokio::test]
    async fn dead_token_is_pruned_where_it_was_sent_and_a_failure_is_not_a_dead_token() {
        let store = store_with(&[
            ("users/u1", user(&["shared", "dead"], &["all"], default_changes())),
            ("users/u2", user(&["shared", "dead"], &["all"], default_changes())),
            ("changes/c1", change_doc(main_changes(), "2026-11-09T07:00:00.000Z")),
            ("changes/c2", change_doc(main_changes(), "2026-11-09T08:00:00.000Z")),
        ]).await;
        let messaging = FakeMessaging::new();
        messaging.invalid.lock().unwrap().push("dead".into());
        process_pending_changes(&store, &messaging, &clock()).await.unwrap();
        assert_eq!(sent_to(&messaging, "shared").len(), 2, "one per change document");
        assert_eq!(store.get("users/u1").await.unwrap().unwrap()["tokens"], json!(["shared"]));
    }

    #[tokio::test]
    async fn change_nobody_watches_is_recorded_with_zero_watchers() {
        let mut other = user(&["t1"], &["all"], default_changes());
        other["preferences"]["watchedTimetables"][0]["id"] = json!("XX");
        let store = store_with(&[
            ("users/u1", other),
            ("changes/c1", change_doc(main_changes(), "2026-11-09T07:00:00.000Z")),
        ]).await;
        let messaging = FakeMessaging::new();
        let result = process_pending_changes(&store, &messaging, &clock()).await.unwrap();
        assert_eq!(result, PendingResult { processed_count: 1, sent_count: 0 });
        let doc = store.get("changes/c1").await.unwrap().unwrap();
        assert_eq!(doc["sent"], true);
        assert_eq!(doc["sentToUsers"], 0);
        assert_eq!(doc["sentToDevices"], 0);
    }

    #[tokio::test]
    async fn ttl_and_urgency_of_change_messages() {
        let store = store_with(&[
            ("users/u1", user(&["t1"], &["all"], default_changes())),
            ("changes/c1", change_doc(main_changes(), "2026-11-09T07:00:00.000Z")),
        ]).await;
        let messaging = FakeMessaging::new();
        process_pending_changes(&store, &messaging, &clock()).await.unwrap();
        let sent = messaging.sent.lock().unwrap();
        assert_eq!(sent[0]["webpush"], json!({ "headers": { "TTL": (3 * 24 * 3600).to_string(), "Urgency": "high" } }));
    }

    #[tokio::test]
    async fn cleanup_deletes_only_sent_documents_older_than_the_limit() {
        let old = (now() - chrono::Duration::days(5)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let fresh = (now() - chrono::Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let store = store_with(&[
            ("changes/old-sent", change_doc(main_changes(), &old)),
            ("changes/old-unsent", change_doc(main_changes(), &old)),
            ("changes/fresh-sent", change_doc(main_changes(), &fresh)),
            ("changes/pending", change_doc(main_changes(), &old)),
        ]).await;
        store.update("changes/old-sent", json!({ "sent": true, "sentAt": old })).await.unwrap();
        store.update("changes/old-unsent", json!({ "sent": false, "sentAt": old })).await.unwrap();
        store.update("changes/fresh-sent", json!({ "sent": true, "sentAt": fresh })).await.unwrap();
        store.update("changes/pending", json!({ "sent": false })).await.unwrap();

        assert_eq!(cleanup_old_changes(&store, &clock(), 2).await, CleanupResult { deleted: 1, errors: 0, error: None });
        let mut left: Vec<String> = store.dump().into_iter().map(|(p, _)| p).filter(|p| p.starts_with("changes/")).collect();
        left.sort();
        assert_eq!(left, vec!["changes/fresh-sent", "changes/old-unsent", "changes/pending"]);
        assert_eq!(cleanup_old_changes(&store, &clock(), 2).await, CleanupResult { deleted: 0, errors: 0, error: None });
    }

    /// Store whose writes always fail (for the failure branches).
    struct FailingWrites(MemoryStore);

    #[async_trait::async_trait]
    impl Store for FailingWrites {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            self.0.get_doc(path).await
        }
        async fn list(&self, collection: &str, query: Query) -> AppResult<Vec<Doc>> {
            self.0.list(collection, query).await
        }
        async fn count(&self, collection: &str, query: Query) -> AppResult<usize> {
            self.0.count(collection, query).await
        }
        async fn commit(&self, _writes: Vec<Write>, _preconditions: Vec<Precondition>) -> AppResult<bool> {
            Err(AppError::Store("write refused".into()))
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.0.add(collection, data).await
        }
    }

    #[tokio::test]
    async fn refused_writes_are_counted_or_skipped_not_panicked() {
        let inner = MemoryStore::new();
        let old = (now() - chrono::Duration::days(5)).to_rfc3339_opts(SecondsFormat::Millis, true);
        inner.set("changes/old", change_doc(main_changes(), &old)).await.unwrap();
        inner.update("changes/old", json!({ "sent": true, "sentAt": old })).await.unwrap();
        let store = FailingWrites(inner);
        let result = cleanup_old_changes(&store, &clock(), 2).await;
        assert_eq!(result, CleanupResult { deleted: 0, errors: 1, error: None }, "a refused batch is counted");

        // a refused claim is logged and the document skipped, as in the JS transaction catch
        let pending = MemoryStore::new();
        pending.set("system/migrations", json!({ "watchIndexV2": true })).await.unwrap();
        pending.set("changes/c1", change_doc(main_changes(), "2026-11-09T07:00:00.000Z")).await.unwrap();
        let store = FailingWrites(pending);
        let outcome = process_pending_changes(&store, &FakeMessaging::new(), &clock()).await.unwrap();
        assert_eq!(outcome, PendingResult::default());
    }

    #[tokio::test]
    async fn prune_failure_counts_as_nothing_pruned() {
        let store = FailingWrites(MemoryStore::new());
        let result = SendResult { success_count: 0, failure_count: 1, responses: vec![SendOutcome::InvalidToken("x".into())] };
        assert_eq!(prune_invalid_tokens(&store, "u1", &["t".to_string()], &result).await, 0);
    }

    #[test]
    fn cutoff_is_local_calendar_days_back() {
        assert_eq!(cutoff_iso(now(), 2), "2026-11-07T07:00:00.000Z");
        // winter/summer time shift does not change the local time of day
        let summer = Utc.with_ymd_and_hms(2026, 7, 10, 10, 0, 0).unwrap();
        assert_eq!(cutoff_iso(summer, 1), "2026-07-09T10:00:00.000Z");
    }
}

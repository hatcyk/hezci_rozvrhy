//! Port of `backend/notification-tracker.js`: Firestore-based deduplication of
//! lesson reminders (collection `lesson_notifications_sent`).
use crate::error::{AppError, AppResult};
use crate::js_compat::js_slice;
use crate::ports::Clock;
use crate::store::{Op, Query, Store, Write};
use chrono::{DateTime, Days, SecondsFormat, Utc};
use chrono_tz::Europe::Prague;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{error, info};

pub const COLLECTION_NAME: &str = "lesson_notifications_sent";

/// Firestore batch limit used by the cleanup.
const CLEANUP_BATCH_SIZE: usize = 500;
/// Maximum length of a stored error text.
const ERROR_MAX_CHARS: usize = 500;

/// Document id of one reminder: `${userId}_${date}_${lessonHour}`.
pub fn reminder_doc_id(user_id: &str, date: &str, lesson_hour: i64) -> String {
    format!("{user_id}_{date}_{lesson_hour}")
}

/// Same format as JS `Date.prototype.toISOString()` (UTC, milliseconds, `Z`).
/// The `sentAt` strings are compared as text by the cleanup query, so they stay strings.
fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn reminder_path(user_id: &str, date: &str, lesson_hour: i64) -> String {
    format!("{COLLECTION_NAME}/{}", reminder_doc_id(user_id, date, lesson_hour))
}

/// Equivalent of the JS `isAlreadyExists`: the document is already there
/// (`AppError::Conflict`, or an error text carrying the ALREADY_EXISTS code).
pub fn is_already_exists(error: &AppError) -> bool {
    if matches!(error, AppError::Conflict(_)) {
        return true;
    }
    let text = error.to_string();
    text.contains("ALREADY_EXISTS") || text.contains("already-exists")
}

/// Claim the right to send one reminder (user, date, lesson hour).
///
/// `store.create` fails when the document exists, so of several runs that reach
/// the same reminder exactly one wins. Delivery is at-most-once: `sentAt` is set
/// at claim time so the nightly cleanup also removes claims that never finished.
///
/// `details` (a JSON object, anything else is ignored) is merged over the base
/// fields, as the JS spread `...details` does.
///
/// Returns `true` if this run owns the reminder and must send it.
pub async fn claim_reminder(
    store: &dyn Store,
    clock: &dyn Clock,
    user_id: &str,
    date: &str,
    lesson_hour: i64,
    details: Value,
) -> bool {
    let path = reminder_path(user_id, date, lesson_hour);
    let mut data = json!({
        "userId": user_id,
        "date": date,
        "lessonHour": lesson_hour,
        "status": "sending",
        "sentAt": iso(clock.now()),
    });
    if let (Some(base), Some(extra)) = (data.as_object_mut(), details.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    match store.create(&path, data).await {
        Ok(created) => created,
        Err(e) => {
            // Store unavailable: skip rather than risk one duplicate per poll.
            if !is_already_exists(&e) {
                error!("[CLAIM ERROR] Failed to claim reminder {}: {e}", reminder_doc_id(user_id, date, lesson_hour));
            }
            false
        }
    }
}

/// How a claimed reminder ended. `status` defaults to `"sent"`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReminderOutcome {
    pub status: Option<String>,
    pub success_count: Option<i64>,
    pub error: Option<String>,
}

/// Record how a claimed reminder ended. Bookkeeping only: failures are logged, not returned.
pub async fn finish_reminder(
    store: &dyn Store,
    clock: &dyn Clock,
    user_id: &str,
    date: &str,
    lesson_hour: i64,
    outcome: &ReminderOutcome,
) {
    let path = reminder_path(user_id, date, lesson_hour);
    let status = outcome.status.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "sent".to_string());
    let mut fields = json!({ "status": status, "finishedAt": iso(clock.now()) });
    if let Some(count) = outcome.success_count {
        fields["successCount"] = json!(count);
    }
    if let Some(text) = outcome.error.as_deref().filter(|e| !e.is_empty()) {
        fields["error"] = json!(js_slice(text, ERROR_MAX_CHARS));
    }
    if let Err(e) = store.update(&path, fields).await {
        error!("[RECORD ERROR] Failed to finish reminder {}: {e}", reminder_doc_id(user_id, date, lesson_hour));
    }
}

/// Result of `cleanup_old_notifications`. `error` is set only when the whole cleanup failed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupResult {
    pub deleted: usize,
    pub errors: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Delete reminder records whose `sentAt` is older than `days_to_keep` days (Prague calendar days).
/// Never fails: errors are logged and reported in the result.
pub async fn cleanup_old_notifications(store: &dyn Store, clock: &dyn Clock, days_to_keep: i64) -> CleanupResult {
    match delete_older_than(store, clock, days_to_keep).await {
        Ok(result) => result,
        Err(e) => {
            error!("❌ [CLEANUP ERROR] Failed to cleanup old notifications: {e}");
            CleanupResult { deleted: 0, errors: 1, error: Some(e.to_string()) }
        }
    }
}

async fn delete_older_than(store: &dyn Store, clock: &dyn Clock, days_to_keep: i64) -> AppResult<CleanupResult> {
    let now = clock.now().with_timezone(&Prague);
    let days = Days::new(days_to_keep.unsigned_abs());
    // JS `setDate(getDate() - daysToKeep)`: calendar days in local time.
    let cutoff = if days_to_keep >= 0 { now.checked_sub_days(days) } else { now.checked_add_days(days) };
    let cutoff = cutoff.ok_or_else(|| AppError::Other(anyhow::anyhow!("cutoff date out of range")))?;
    let cutoff_iso = iso(cutoff.with_timezone(&Utc));

    info!("🧹 [CLEANUP] Starting cleanup of notifications older than {days_to_keep} days (before {cutoff_iso})");

    let docs = store.list(COLLECTION_NAME, Query::new().filter("sentAt", Op::Lt, json!(cutoff_iso))).await?;
    if docs.is_empty() {
        info!("   No old notifications to clean up");
        return Ok(CleanupResult { deleted: 0, errors: 0, error: None });
    }
    info!("   Found {} old notifications to delete", docs.len());

    let mut deleted = 0;
    let mut errors = 0;
    for (index, chunk) in docs.chunks(CLEANUP_BATCH_SIZE).enumerate() {
        let writes: Vec<Write> = chunk.iter().map(|doc| Write::Delete { path: doc.path.clone() }).collect();
        match store.batch(writes).await {
            Ok(()) => {
                deleted += chunk.len();
                info!("   Deleted batch {}: {} records", index + 1, chunk.len());
            }
            Err(e) => {
                errors += chunk.len();
                error!("   Error deleting batch {}: {e}", index + 1);
            }
        }
    }

    info!("✅ [CLEANUP] Completed: {deleted} deleted, {errors} errors");
    Ok(CleanupResult { deleted, errors, error: None })
}

/// Delete all reminder records of one date (debugging). Returns the number deleted;
/// failures are logged and give 0.
pub async fn clear_notifications_for_date(store: &dyn Store, date: &str) -> usize {
    match clear_date(store, date).await {
        Ok(count) => count,
        Err(e) => {
            error!("Failed to clear notifications for date {date}: {e}");
            0
        }
    }
}

async fn clear_date(store: &dyn Store, date: &str) -> AppResult<usize> {
    let docs = store.list(COLLECTION_NAME, Query::new().filter("date", Op::Eq, json!(date))).await?;
    if docs.is_empty() {
        return Ok(0);
    }
    let writes: Vec<Write> = docs.iter().map(|doc| Write::Delete { path: doc.path.clone() }).collect();
    store.batch(writes).await?;
    info!("🗑️ Cleared {} notification records for date {date}", docs.len());
    Ok(docs.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::FixedClock;
    use crate::store::MemoryStore;
    use chrono::TimeZone;
    use futures::future::join_all;

    const USER: &str = "u-claim";
    const DATE: &str = "2026-11-04";
    const HOUR: i64 = 3;

    fn doc_path() -> String {
        format!("{COLLECTION_NAME}/u-claim_2026-11-04_3")
    }

    fn at(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, day, hour, 0, 0).unwrap()
    }

    #[tokio::test]
    async fn claim_is_won_by_exactly_one_run() {
        let store = MemoryStore::new();
        let clock = FixedClock::new(Utc.with_ymd_and_hms(2026, 11, 4, 6, 56, 0).unwrap());
        let results = join_all((0..5).map(|_| claim_reminder(&store, &clock, USER, DATE, HOUR, json!({})))).await;
        assert_eq!(results.iter().filter(|won| **won).count(), 1);

        let doc = store.get(&doc_path()).await.unwrap().unwrap();
        assert_eq!(doc["status"], "sending");
        assert_eq!(doc["sentAt"], "2026-11-04T06:56:00.000Z");
        assert!(doc.get("sentAt").is_some(), "sentAt is needed by the nightly cleanup");
    }

    #[tokio::test]
    async fn claim_merges_details_over_base_fields() {
        let store = MemoryStore::new();
        let clock = FixedClock::new(at(1, 8));
        assert!(claim_reminder(&store, &clock, USER, DATE, HOUR, json!({ "subject": "Fyzika" })).await);
        let doc = store.get(&doc_path()).await.unwrap().unwrap();
        assert_eq!(doc["subject"], "Fyzika");
        assert_eq!(doc["lessonHour"], 3);
        assert_eq!(doc["userId"], USER);
    }

    #[test]
    fn reminder_doc_id_format() {
        assert_eq!(reminder_doc_id("u-claim", "2026-11-04", 3), "u-claim_2026-11-04_3");
    }

    #[test]
    fn is_already_exists_recognises_code_and_conflict() {
        assert!(is_already_exists(&AppError::Conflict("exists".into())));
        assert!(is_already_exists(&AppError::Store("6 ALREADY_EXISTS: Document already exists".into())));
        assert!(!is_already_exists(&AppError::Store("14 UNAVAILABLE".into())));
    }

    #[tokio::test]
    async fn claim_is_refused_when_store_fails() {
        // A store error other than "already exists" also yields false (and is logged).
        struct BrokenStore;
        #[async_trait::async_trait]
        impl Store for BrokenStore {
            async fn get_doc(&self, _: &str) -> AppResult<Option<crate::store::Doc>> {
                Err(AppError::Store("14 UNAVAILABLE".into()))
            }
            async fn list(&self, _: &str, _: Query) -> AppResult<Vec<crate::store::Doc>> {
                Err(AppError::Store("14 UNAVAILABLE".into()))
            }
            async fn count(&self, _: &str, _: Query) -> AppResult<usize> {
                Err(AppError::Store("14 UNAVAILABLE".into()))
            }
            async fn commit(&self, _: Vec<Write>, _: Vec<crate::store::Precondition>) -> AppResult<bool> {
                Err(AppError::Store("14 UNAVAILABLE".into()))
            }
            async fn add(&self, _: &str, _: Value) -> AppResult<String> {
                Err(AppError::Store("14 UNAVAILABLE".into()))
            }
        }
        let clock = FixedClock::new(at(1, 8));
        assert!(!claim_reminder(&BrokenStore, &clock, USER, DATE, HOUR, json!({})).await);
    }

    #[tokio::test]
    async fn finish_records_outcome() {
        let store = MemoryStore::new();
        let clock = FixedClock::new(at(1, 8));
        assert!(claim_reminder(&store, &clock, USER, DATE, HOUR, json!({})).await);

        let failed = ReminderOutcome { status: Some("failed".into()), error: Some("boom".into()), ..Default::default() };
        finish_reminder(&store, &clock, USER, DATE, HOUR, &failed).await;
        let doc = store.get(&doc_path()).await.unwrap().unwrap();
        assert_eq!(doc["status"], "failed");
        assert_eq!(doc["error"], "boom");
        assert_eq!(doc["finishedAt"], "2026-12-01T08:00:00.000Z");
        assert!(doc.get("successCount").is_none());

        let sent = ReminderOutcome { success_count: Some(2), ..Default::default() };
        finish_reminder(&store, &clock, USER, DATE, HOUR, &sent).await;
        let doc = store.get(&doc_path()).await.unwrap().unwrap();
        assert_eq!(doc["status"], "sent");
        assert_eq!(doc["successCount"], 2);
    }

    #[tokio::test]
    async fn finish_on_missing_document_creates_nothing() {
        let store = MemoryStore::new();
        let clock = FixedClock::new(at(1, 8));
        finish_reminder(&store, &clock, USER, DATE, HOUR, &ReminderOutcome::default()).await;
        assert!(store.get(&doc_path()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn cleanup_removes_only_records_older_than_cutoff() {
        let store = MemoryStore::new();
        store.set(&format!("{COLLECTION_NAME}/old"), json!({ "sentAt": "2026-12-01T00:00:00.000Z" })).await.unwrap();
        store.set(&format!("{COLLECTION_NAME}/recent"), json!({ "sentAt": "2026-12-16T00:00:00.000Z" })).await.unwrap();
        let clock = FixedClock::new(Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap());

        // cutoff = 2026-12-10 13:00 Prague = 12:00Z
        let result = cleanup_old_notifications(&store, &clock, 7).await;
        assert_eq!(result, CleanupResult { deleted: 1, errors: 0, error: None });
        assert!(store.get(&format!("{COLLECTION_NAME}/old")).await.unwrap().is_none());
        assert!(store.get(&format!("{COLLECTION_NAME}/recent")).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn cleanup_deletes_in_batches_of_500() {
        let store = MemoryStore::new();
        let writes: Vec<Write> = (0..501)
            .map(|i| Write::Set { path: format!("{COLLECTION_NAME}/n{i}"), data: json!({ "sentAt": "2026-11-01T00:00:00.000Z" }), merge: false })
            .collect();
        store.batch(writes).await.unwrap();
        let clock = FixedClock::new(Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap());
        assert_eq!(cleanup_old_notifications(&store, &clock, 7).await, CleanupResult { deleted: 501, errors: 0, error: None });
        assert_eq!(store.count(COLLECTION_NAME, Query::new()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn clear_deletes_only_the_given_date() {
        let store = MemoryStore::new();
        store.set(&format!("{COLLECTION_NAME}/a"), json!({ "date": "2026-11-04" })).await.unwrap();
        store.set(&format!("{COLLECTION_NAME}/b"), json!({ "date": "2026-11-04" })).await.unwrap();
        store.set(&format!("{COLLECTION_NAME}/c"), json!({ "date": "2026-11-05" })).await.unwrap();
        assert_eq!(clear_notifications_for_date(&store, "2026-11-04").await, 2);
        assert_eq!(clear_notifications_for_date(&store, "2026-11-04").await, 0);
        assert!(store.get(&format!("{COLLECTION_NAME}/c")).await.unwrap().is_some());
    }
}

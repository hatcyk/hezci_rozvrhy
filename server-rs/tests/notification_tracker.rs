//! Tests of `notification_tracker` (port of `backend/notification-tracker.js`).
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use lepsi_rozvrh_server::error::{AppError, AppResult};
use lepsi_rozvrh_server::notification_tracker::*;
use lepsi_rozvrh_server::ports::FixedClock;
use lepsi_rozvrh_server::store::{Doc, MemoryStore, Precondition, Query, Store, Write};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const USER: &str = "u-claim";
const DATE: &str = "2026-11-04";

fn path(user: &str, date: &str, hour: i64) -> String {
    format!("lesson_notifications_sent/{user}_{date}_{hour}")
}

fn clock_at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> FixedClock {
    FixedClock::new(Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap())
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

fn set_of(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

async fn put(store: &MemoryStore, id: &str, data: Value) {
    store.set(&format!("{COLLECTION_NAME}/{id}"), data).await.unwrap();
}

async fn exists(store: &MemoryStore, id: &str) -> bool {
    store.get(&format!("{COLLECTION_NAME}/{id}")).await.unwrap().is_some()
}

// ------------------------------------------------------------------ ids

#[test]
fn collection_name_is_unchanged() {
    assert_eq!(COLLECTION_NAME, "lesson_notifications_sent");
}

#[test]
fn doc_id_format() {
    assert_eq!(reminder_doc_id("u-claim", "2026-11-04", 3), "u-claim_2026-11-04_3");
    assert_eq!(reminder_doc_id("abc", "2026-01-01", 0), "abc_2026-01-01_0");
    assert_eq!(reminder_doc_id("abc", "2026-01-01", 12), "abc_2026-01-01_12");
    assert_eq!(reminder_doc_id("a_b", "d", -1), "a_b_d_-1");
}

#[test]
fn already_exists_detection() {
    assert!(is_already_exists(&AppError::Conflict("x".into())));
    assert!(is_already_exists(&AppError::Store("6 ALREADY_EXISTS: Document already exists".into())));
    assert!(is_already_exists(&AppError::Store("already-exists".into())));
    assert!(is_already_exists(&AppError::Upstream("code ALREADY_EXISTS".into())));
    assert!(!is_already_exists(&AppError::Store("14 UNAVAILABLE".into())));
    assert!(!is_already_exists(&AppError::NotFound("x".into())));
    assert!(!is_already_exists(&AppError::Store(String::new())));
}

// ------------------------------------------------------------------ claim

#[tokio::test]
async fn claim_stores_exact_fields_and_types() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!({})).await);
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(keys(&doc), set_of(&["userId", "date", "lessonHour", "status", "sentAt"]));
    assert_eq!(doc["userId"], json!("u-claim"));
    assert_eq!(doc["date"], json!("2026-11-04"));
    assert!(doc["lessonHour"].is_i64() || doc["lessonHour"].is_u64(), "lessonHour is a number");
    assert_eq!(doc["lessonHour"], json!(3));
    assert_eq!(doc["status"], json!("sending"));
    // sentAt is an ISO string (not a Firestore timestamp), as JS toISOString().
    assert_eq!(doc["sentAt"], json!("2026-11-04T06:56:00.000Z"));
}

#[tokio::test]
async fn claim_sent_at_keeps_milliseconds() {
    let store = MemoryStore::new();
    let clock = FixedClock::new(Utc.timestamp_millis_opt(1_793_775_360_007).unwrap());
    assert!(claim_reminder(&store, &clock, USER, DATE, 1, json!({})).await);
    let doc = store.get(&path(USER, DATE, 1)).await.unwrap().unwrap();
    let s = doc["sentAt"].as_str().unwrap();
    assert!(s.ends_with(".007Z"), "{s}");
    assert_eq!(s.len(), 24);
}

#[tokio::test]
async fn claim_second_time_is_false_and_keeps_first_document() {
    let store = MemoryStore::new();
    let c1 = clock_at(2026, 11, 4, 6, 56);
    let c2 = clock_at(2026, 11, 4, 6, 57);
    assert!(claim_reminder(&store, &c1, USER, DATE, 3, json!({ "subject": "A" })).await);
    assert!(!claim_reminder(&store, &c2, USER, DATE, 3, json!({ "subject": "B" })).await);
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["subject"], "A");
    assert_eq!(doc["sentAt"], "2026-11-04T06:56:00.000Z");
}

#[tokio::test]
async fn claims_for_other_user_date_or_hour_are_independent() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!({})).await);
    assert!(claim_reminder(&store, &clock, USER, DATE, 4, json!({})).await);
    assert!(claim_reminder(&store, &clock, USER, "2026-11-05", 3, json!({})).await);
    assert!(claim_reminder(&store, &clock, "other", DATE, 3, json!({})).await);
    assert_eq!(store.count(COLLECTION_NAME, Query::new()).await.unwrap(), 4);
}

#[tokio::test]
async fn claim_details_are_merged_and_may_override_like_js_spread() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    let details = json!({ "subject": "Fyzika", "room": "A1", "status": "custom", "nested": { "a": [1, 2] } });
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, details).await);
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["subject"], "Fyzika");
    assert_eq!(doc["room"], "A1");
    assert_eq!(doc["nested"], json!({ "a": [1, 2] }));
    // `...details` comes last in the JS object literal, so it wins.
    assert_eq!(doc["status"], "custom");
    assert_eq!(doc["userId"], USER);
}

#[tokio::test]
async fn claim_ignores_non_object_details() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!("text")).await);
    assert!(claim_reminder(&store, &clock, USER, DATE, 4, Value::Null).await);
    assert!(claim_reminder(&store, &clock, USER, DATE, 5, json!([1, 2])).await);
    for h in 3..=5 {
        let doc = store.get(&path(USER, DATE, h)).await.unwrap().unwrap();
        assert_eq!(keys(&doc), set_of(&["userId", "date", "lessonHour", "status", "sentAt"]));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claim_is_atomic_under_concurrency() {
    for round in 0..20 {
        let store = Arc::new(MemoryStore::new());
        let clock = Arc::new(clock_at(2026, 11, 4, 6, 56));
        let mut tasks = Vec::new();
        for i in 0..64 {
            let (s, c) = (store.clone(), clock.clone());
            tasks.push(tokio::spawn(async move {
                claim_reminder(&*s, &*c, USER, DATE, 3, json!({ "runner": i })).await
            }));
        }
        let mut wins = 0;
        for t in tasks {
            if t.await.unwrap() {
                wins += 1;
            }
        }
        assert_eq!(wins, 1, "round {round}");
        assert_eq!(store.count(COLLECTION_NAME, Query::new()).await.unwrap(), 1);
    }
}

#[tokio::test]
async fn claim_with_tokio_join_exactly_one_true() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    let d = json!({});
    let (a, b, c, d4, e) = tokio::join!(
        claim_reminder(&store, &clock, USER, DATE, 3, d.clone()),
        claim_reminder(&store, &clock, USER, DATE, 3, d.clone()),
        claim_reminder(&store, &clock, USER, DATE, 3, d.clone()),
        claim_reminder(&store, &clock, USER, DATE, 3, d.clone()),
        claim_reminder(&store, &clock, USER, DATE, 3, d.clone()),
    );
    assert_eq!([a, b, c, d4, e].iter().filter(|x| **x).count(), 1);
}

#[tokio::test]
async fn claim_after_finish_is_false_and_does_not_reset_status() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!({})).await);
    finish_reminder(&store, &clock, USER, DATE, 3, &ReminderOutcome { success_count: Some(1), ..Default::default() }).await;
    assert!(!claim_reminder(&store, &clock, USER, DATE, 3, json!({})).await);
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["status"], "sent");
    assert_eq!(doc["successCount"], 1);
}

/// Store whose every call fails with a given error.
struct FailingStore(&'static str);
#[async_trait]
impl Store for FailingStore {
    async fn get_doc(&self, _: &str) -> AppResult<Option<Doc>> {
        Err(AppError::Store(self.0.into()))
    }
    async fn list(&self, _: &str, _: Query) -> AppResult<Vec<Doc>> {
        Err(AppError::Store(self.0.into()))
    }
    async fn count(&self, _: &str, _: Query) -> AppResult<usize> {
        Err(AppError::Store(self.0.into()))
    }
    async fn commit(&self, _: Vec<Write>, _: Vec<Precondition>) -> AppResult<bool> {
        Err(AppError::Store(self.0.into()))
    }
    async fn add(&self, _: &str, _: Value) -> AppResult<String> {
        Err(AppError::Store(self.0.into()))
    }
}

#[tokio::test]
async fn claim_is_false_for_any_store_error() {
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(!claim_reminder(&FailingStore("14 UNAVAILABLE"), &clock, USER, DATE, 3, json!({})).await);
    assert!(!claim_reminder(&FailingStore("6 ALREADY_EXISTS: x"), &clock, USER, DATE, 3, json!({})).await);
}

// ------------------------------------------------------------------ finish

#[tokio::test]
async fn finish_default_status_is_sent_with_finished_at() {
    let store = MemoryStore::new();
    let c1 = clock_at(2026, 11, 4, 6, 56);
    let c2 = clock_at(2026, 11, 4, 6, 57);
    assert!(claim_reminder(&store, &c1, USER, DATE, 3, json!({})).await);
    finish_reminder(&store, &c2, USER, DATE, 3, &ReminderOutcome::default()).await;
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(keys(&doc), set_of(&["userId", "date", "lessonHour", "status", "sentAt", "finishedAt"]));
    assert_eq!(doc["status"], "sent");
    assert_eq!(doc["sentAt"], "2026-11-04T06:56:00.000Z", "claim time is kept");
    assert_eq!(doc["finishedAt"], "2026-11-04T06:57:00.000Z");
}

#[tokio::test]
async fn finish_records_status_success_count_and_error() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!({ "subject": "Fyzika" })).await);
    let outcome = ReminderOutcome { status: Some("failed".into()), success_count: Some(0), error: Some("boom".into()) };
    finish_reminder(&store, &clock, USER, DATE, 3, &outcome).await;
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["status"], "failed");
    assert_eq!(doc["successCount"], json!(0), "successCount 0 is written (JS: !== undefined)");
    assert!(doc["successCount"].is_i64() || doc["successCount"].is_u64());
    assert_eq!(doc["error"], "boom");
    assert_eq!(doc["subject"], "Fyzika", "other fields are preserved");
}

#[tokio::test]
async fn finish_empty_status_and_empty_error_follow_js_falsy() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!({})).await);
    let outcome = ReminderOutcome { status: Some(String::new()), success_count: None, error: Some(String::new()) };
    finish_reminder(&store, &clock, USER, DATE, 3, &outcome).await;
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["status"], "sent");
    assert!(doc.get("error").is_none());
    assert!(doc.get("successCount").is_none());
}

#[tokio::test]
async fn finish_truncates_error_to_500_chars() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!({})).await);
    let long = "x".repeat(900);
    finish_reminder(&store, &clock, USER, DATE, 3, &ReminderOutcome { error: Some(long), ..Default::default() }).await;
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["error"].as_str().unwrap().chars().count(), 500);

    // exactly 500 stays untouched, 501 loses one
    finish_reminder(&store, &clock, USER, DATE, 3, &ReminderOutcome { error: Some("y".repeat(500)), ..Default::default() }).await;
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["error"], json!("y".repeat(500)));
    finish_reminder(&store, &clock, USER, DATE, 3, &ReminderOutcome { error: Some("z".repeat(501)), ..Default::default() }).await;
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["error"], json!("z".repeat(500)));
}

#[tokio::test]
async fn finish_truncation_never_splits_czech_characters() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!({})).await);
    let long = "ž".repeat(700);
    finish_reminder(&store, &clock, USER, DATE, 3, &ReminderOutcome { error: Some(long), ..Default::default() }).await;
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["error"], json!("ž".repeat(500)));
}

#[tokio::test]
async fn finish_on_missing_document_creates_nothing_and_does_not_panic() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    finish_reminder(&store, &clock, USER, DATE, 3, &ReminderOutcome::default()).await;
    assert_eq!(store.dump().len(), 0);
}

#[tokio::test]
async fn finish_with_failing_store_does_not_panic() {
    let clock = clock_at(2026, 11, 4, 6, 56);
    finish_reminder(&FailingStore("14 UNAVAILABLE"), &clock, USER, DATE, 3, &ReminderOutcome::default()).await;
}

#[tokio::test]
async fn finish_twice_overwrites_status_but_keeps_earlier_error() {
    // JS `update` only touches the given fields.
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!({})).await);
    finish_reminder(&store, &clock, USER, DATE, 3, &ReminderOutcome { status: Some("failed".into()), error: Some("e".into()), ..Default::default() }).await;
    finish_reminder(&store, &clock, USER, DATE, 3, &ReminderOutcome { success_count: Some(4), ..Default::default() }).await;
    let doc = store.get(&path(USER, DATE, 3)).await.unwrap().unwrap();
    assert_eq!(doc["status"], "sent");
    assert_eq!(doc["successCount"], 4);
    assert_eq!(doc["error"], "e");
}

// ------------------------------------------------------------------ cleanup

#[tokio::test]
async fn cleanup_empty_collection() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 12, 17, 12, 0);
    let r = cleanup_old_notifications(&store, &clock, 7).await;
    assert_eq!(r, CleanupResult { deleted: 0, errors: 0, error: None });
}

#[tokio::test]
async fn cleanup_cutoff_is_exclusive_at_exactly_n_days() {
    // now 2026-12-17T12:00Z, 7 days -> cutoff 2026-12-10T12:00:00.000Z (no DST change in between).
    let store = MemoryStore::new();
    put(&store, "before", json!({ "sentAt": "2026-12-10T11:59:59.999Z" })).await;
    put(&store, "exact", json!({ "sentAt": "2026-12-10T12:00:00.000Z" })).await;
    put(&store, "after", json!({ "sentAt": "2026-12-10T12:00:00.001Z" })).await;
    let clock = clock_at(2026, 12, 17, 12, 0);
    let r = cleanup_old_notifications(&store, &clock, 7).await;
    assert_eq!(r, CleanupResult { deleted: 1, errors: 0, error: None });
    assert!(!exists(&store, "before").await);
    assert!(exists(&store, "exact").await, "strictly older only (< cutoff)");
    assert!(exists(&store, "after").await);
}

#[tokio::test]
async fn cleanup_cutoff_across_spring_dst_uses_calendar_days() {
    // Prague 2026-03-30 12:00 CEST = 10:00Z. 7 calendar days back = 2026-03-23 12:00 CET = 11:00Z
    // (not 10:00Z, which 7*24h would give). DST started 2026-03-29.
    let store = MemoryStore::new();
    put(&store, "before", json!({ "sentAt": "2026-03-23T10:59:59.999Z" })).await;
    put(&store, "exact", json!({ "sentAt": "2026-03-23T11:00:00.000Z" })).await;
    let clock = clock_at(2026, 3, 30, 10, 0);
    let r = cleanup_old_notifications(&store, &clock, 7).await;
    assert_eq!(r.deleted, 1);
    assert!(!exists(&store, "before").await);
    assert!(exists(&store, "exact").await);
}

#[tokio::test]
async fn cleanup_cutoff_across_autumn_dst_uses_calendar_days() {
    // Prague 2026-11-02 12:00 CET = 11:00Z. 10 calendar days back = 2026-10-23 12:00 CEST = 10:00Z
    // (7*24h-style arithmetic would give 11:00Z). DST ended 2026-10-25.
    let store = MemoryStore::new();
    put(&store, "before", json!({ "sentAt": "2026-10-23T09:59:59.999Z" })).await;
    put(&store, "exact", json!({ "sentAt": "2026-10-23T10:00:00.000Z" })).await;
    put(&store, "later", json!({ "sentAt": "2026-10-23T10:30:00.000Z" })).await;
    let clock = clock_at(2026, 11, 2, 11, 0);
    let r = cleanup_old_notifications(&store, &clock, 10).await;
    assert_eq!(r.deleted, 1);
    assert!(exists(&store, "exact").await);
    assert!(exists(&store, "later").await);
}

#[tokio::test]
async fn cleanup_zero_days_deletes_everything_before_now() {
    let store = MemoryStore::new();
    put(&store, "past", json!({ "sentAt": "2026-12-17T11:59:59.999Z" })).await;
    put(&store, "now", json!({ "sentAt": "2026-12-17T12:00:00.000Z" })).await;
    put(&store, "future", json!({ "sentAt": "2026-12-17T12:00:00.001Z" })).await;
    let clock = clock_at(2026, 12, 17, 12, 0);
    let r = cleanup_old_notifications(&store, &clock, 0).await;
    assert_eq!(r.deleted, 1);
    assert!(exists(&store, "now").await);
    assert!(exists(&store, "future").await);
}

#[tokio::test]
async fn cleanup_ignores_records_without_sent_at_or_with_other_types() {
    let store = MemoryStore::new();
    put(&store, "nosent", json!({ "date": "2020-01-01" })).await;
    put(&store, "num", json!({ "sentAt": 5 })).await;
    put(&store, "old", json!({ "sentAt": "2020-01-01T00:00:00.000Z" })).await;
    let clock = clock_at(2026, 12, 17, 12, 0);
    let r = cleanup_old_notifications(&store, &clock, 7).await;
    assert_eq!(r.deleted, 1);
    assert!(exists(&store, "nosent").await);
    assert!(exists(&store, "num").await, "a numeric sentAt is not comparable to the ISO string cutoff");
}

#[tokio::test]
async fn cleanup_only_touches_its_own_collection() {
    let store = MemoryStore::new();
    put(&store, "old", json!({ "sentAt": "2020-01-01T00:00:00.000Z" })).await;
    store.set("other/old", json!({ "sentAt": "2020-01-01T00:00:00.000Z" })).await.unwrap();
    let clock = clock_at(2026, 12, 17, 12, 0);
    cleanup_old_notifications(&store, &clock, 7).await;
    assert!(store.get("other/old").await.unwrap().is_some());
}

#[tokio::test]
async fn cleanup_removes_claims_that_never_finished() {
    let store = MemoryStore::new();
    let c0 = clock_at(2026, 11, 4, 6, 56);
    assert!(claim_reminder(&store, &c0, USER, DATE, 3, json!({})).await);
    let clock = clock_at(2026, 12, 17, 12, 0);
    assert_eq!(cleanup_old_notifications(&store, &clock, 7).await.deleted, 1);
    // after cleanup the same reminder can be claimed again
    assert!(claim_reminder(&store, &clock, USER, DATE, 3, json!({})).await);
}

/// MemoryStore whose `commit` fails for the n-th call (1-based) that is made after `list`.
struct FailNthCommit {
    inner: MemoryStore,
    calls: AtomicUsize,
    fail_on: usize,
}
#[async_trait]
impl Store for FailNthCommit {
    async fn get_doc(&self, p: &str) -> AppResult<Option<Doc>> {
        self.inner.get_doc(p).await
    }
    async fn list(&self, c: &str, q: Query) -> AppResult<Vec<Doc>> {
        self.inner.list(c, q).await
    }
    async fn count(&self, c: &str, q: Query) -> AppResult<usize> {
        self.inner.count(c, q).await
    }
    async fn commit(&self, w: Vec<Write>, p: Vec<Precondition>) -> AppResult<bool> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if n == self.fail_on {
            return Err(AppError::Store("14 UNAVAILABLE".into()));
        }
        self.inner.commit(w, p).await
    }
    async fn add(&self, c: &str, d: Value) -> AppResult<String> {
        self.inner.add(c, d).await
    }
}

async fn seed_old(store: &impl Store, n: usize) {
    for chunk in (0..n).collect::<Vec<_>>().chunks(100) {
        let writes = chunk
            .iter()
            .map(|i| Write::Set { path: format!("{COLLECTION_NAME}/n{i:05}"), data: json!({ "sentAt": "2020-01-01T00:00:00.000Z" }), merge: false })
            .collect();
        store.batch(writes).await.unwrap();
    }
}

#[tokio::test]
async fn cleanup_batches_of_500_exact_multiples() {
    for (n, expected) in [(500usize, 500usize), (1000, 1000), (1200, 1200)] {
        let store = FailNthCommit { inner: MemoryStore::new(), calls: AtomicUsize::new(0), fail_on: usize::MAX };
        seed_old(&store, n).await;
        let before = store.calls.load(Ordering::SeqCst);
        let clock = clock_at(2026, 12, 17, 12, 0);
        let r = cleanup_old_notifications(&store, &clock, 7).await;
        assert_eq!(r, CleanupResult { deleted: expected, errors: 0, error: None });
        let batches = store.calls.load(Ordering::SeqCst) - before;
        assert_eq!(batches, n.div_ceil(500), "number of batch commits for {n} docs");
    }
}

#[tokio::test]
async fn cleanup_failed_second_batch_counts_errors_and_continues() {
    let store = FailNthCommit { inner: MemoryStore::new(), calls: AtomicUsize::new(0), fail_on: usize::MAX };
    seed_old(&store, 1100).await;
    let seeded = store.calls.load(Ordering::SeqCst);
    let store = FailNthCommit { inner: store.inner, calls: AtomicUsize::new(0), fail_on: 2 };
    let _ = seeded;
    let clock = clock_at(2026, 12, 17, 12, 0);
    let r = cleanup_old_notifications(&store, &clock, 7).await;
    // batches: 500 ok, 500 fail, 100 ok
    assert_eq!(r, CleanupResult { deleted: 600, errors: 500, error: None });
    assert_eq!(store.inner.count(COLLECTION_NAME, Query::new()).await.unwrap(), 500);
}

#[tokio::test]
async fn cleanup_query_failure_reports_error_field() {
    let clock = clock_at(2026, 12, 17, 12, 0);
    let r = cleanup_old_notifications(&FailingStore("14 UNAVAILABLE"), &clock, 7).await;
    assert_eq!(r.deleted, 0);
    assert_eq!(r.errors, 1);
    assert!(r.error.unwrap().contains("14 UNAVAILABLE"));
}

#[test]
fn cleanup_result_json_shape_matches_js() {
    let ok = serde_json::to_value(CleanupResult { deleted: 2, errors: 0, error: None }).unwrap();
    assert_eq!(ok, json!({ "deleted": 2, "errors": 0 }));
    let bad = serde_json::to_value(CleanupResult { deleted: 0, errors: 1, error: Some("x".into()) }).unwrap();
    assert_eq!(bad, json!({ "deleted": 0, "errors": 1, "error": "x" }));
}

// ------------------------------------------------------------------ clear by date

#[tokio::test]
async fn clear_only_touches_the_given_date() {
    let store = MemoryStore::new();
    let clock = clock_at(2026, 11, 4, 6, 56);
    for h in 1..=3 {
        assert!(claim_reminder(&store, &clock, USER, "2026-11-04", h, json!({})).await);
    }
    assert!(claim_reminder(&store, &clock, "other", "2026-11-04", 1, json!({})).await);
    assert!(claim_reminder(&store, &clock, USER, "2026-11-05", 1, json!({})).await);
    assert!(claim_reminder(&store, &clock, USER, "2026-11-03", 1, json!({})).await);
    assert_eq!(clear_notifications_for_date(&store, "2026-11-04").await, 4);
    assert_eq!(store.count(COLLECTION_NAME, Query::new()).await.unwrap(), 2);
    assert!(exists(&store, "u-claim_2026-11-05_1").await);
    assert!(exists(&store, "u-claim_2026-11-03_1").await);
    // cleared reminders can be claimed again
    assert!(claim_reminder(&store, &clock, USER, "2026-11-04", 1, json!({})).await);
}

#[tokio::test]
async fn clear_unknown_date_returns_zero_and_exact_match_only() {
    let store = MemoryStore::new();
    put(&store, "a", json!({ "date": "2026-11-04" })).await;
    put(&store, "b", json!({ "date": "2026-11-04 " })).await;
    put(&store, "c", json!({ "date": 20261104 })).await;
    put(&store, "d", json!({ "other": "2026-11-04" })).await;
    assert_eq!(clear_notifications_for_date(&store, "2026-11-09").await, 0);
    assert_eq!(clear_notifications_for_date(&store, "2026-11-04").await, 1);
    assert_eq!(store.count(COLLECTION_NAME, Query::new()).await.unwrap(), 3);
}

#[tokio::test]
async fn clear_does_not_touch_other_collections() {
    let store = MemoryStore::new();
    put(&store, "a", json!({ "date": "2026-11-04" })).await;
    store.set("other/a", json!({ "date": "2026-11-04" })).await.unwrap();
    assert_eq!(clear_notifications_for_date(&store, "2026-11-04").await, 1);
    assert!(store.get("other/a").await.unwrap().is_some());
}

#[tokio::test]
async fn clear_with_failing_store_returns_zero() {
    assert_eq!(clear_notifications_for_date(&FailingStore("14 UNAVAILABLE"), "2026-11-04").await, 0);
}

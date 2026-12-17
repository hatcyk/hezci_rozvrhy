//! Standalone notification run (GitHub Actions, host crontab, or by hand).
//! Processes pending change notifications from Firestore and sends FCM
//! notifications; the run is recorded in `runs` (contract S4).
//! Port of `scripts/process-notifications.js`.
//!
//! Exit code: 0 when the run finished, 1 when it failed (also when the
//! service account cannot be loaded, as `initializeFirebaseAdmin()` failing did).

use lepsi_rozvrh_server::bootstrap;
use lepsi_rozvrh_server::cron::{get_trigger, run_job};
use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::fcm;
use lepsi_rozvrh_server::state::AppState;
use serde_json::json;
use std::io::IsTerminal;
use std::time::Instant;

const EXIT_OK: i32 = 0;
const EXIT_FAILED: i32 = 1;

#[tokio::main]
async fn main() {
    std::process::exit(run().await)
}

async fn run() -> i32 {
    let config = bootstrap::init();
    println!("🔔 Starting notification processing...\n");

    let state = match bootstrap::state_from_env(config).await {
        Ok(state) => state,
        Err(e) => return report_failure(&e),
    };
    let trigger = get_trigger(&|key: &str| std::env::var(key).ok(), std::io::stdout().is_terminal());
    run_with(&state, trigger).await
}

/// The whole run: `runJob('notify', ...)` around `processPendingChanges()`, then the summary line.
/// Returns the process exit code.
pub async fn run_with(state: &AppState, trigger: &str) -> i32 {
    let started = Instant::now();
    let outcome = run_job(state, "notify", trigger, || async move {
        let r = fcm::process_pending_changes(state.store.as_ref(), state.messaging.as_ref(), state.clock.as_ref()).await?;
        Ok(json!({
            "processedCount": r.processed_count,
            "sentCount": r.sent_count,
            "counts": { "processed": r.processed_count, "sent": r.sent_count },
        }))
    })
    .await;

    match outcome {
        Ok(result) => {
            let processed = result.get("processedCount").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let sent = result.get("sentCount").and_then(serde_json::Value::as_u64).unwrap_or(0);
            println!(
                "✅ Change documents processed: {processed}, notifications sent: {sent} ({:.2} s)",
                started.elapsed().as_secs_f64()
            );
            EXIT_OK
        }
        Err(e) => report_failure(&e),
    }
}

/// `console.error('❌ Notification processing failed:', error.message)`; the exit code of a failed run.
fn report_failure(error: &AppError) -> i32 {
    eprintln!("❌ Notification processing failed: {}", error_message(error));
    EXIT_FAILED
}

/// `error.message` of the JS error: the text without the variant prefix that `Display` adds.
fn error_message(error: &AppError) -> String {
    match error {
        AppError::NotFound(m)
        | AppError::BadRequest(m)
        | AppError::Unauthorized(m)
        | AppError::Forbidden(m)
        | AppError::Conflict(m)
        | AppError::TooManyRequests(m)
        | AppError::Upstream(m)
        | AppError::Store(m)
        | AppError::Config(m) => m.clone(),
        AppError::Other(e) => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::{DateTime, TimeZone, Utc};
    use lepsi_rozvrh_server::config::Config;
    use lepsi_rozvrh_server::error::AppResult;
    use lepsi_rozvrh_server::state::TestState;
    use lepsi_rozvrh_server::store::{Doc, Precondition, Query, Store, Write};
    use serde_json::Value;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 9, 7, 0, 0).unwrap()
    }

    fn test_state() -> TestState {
        TestState::new(Config::default(), now())
    }

    fn timetable() -> Value {
        json!({ "type": "Class", "id": "ZL", "name": "1.A", "scheduleType": "Actual" })
    }

    /// One pending change document: a substitution for the class watched by `u1`.
    fn pending_change() -> Value {
        let change = json!({
            "type": "substitution", "day": 0, "dayName": "Po", "hour": 1,
            "lesson": { "subject": "Angličtina", "teacher": "J. Ukázková", "room": "A102", "group": "1.sk", "date": "2026-11-09" },
            "timetable": timetable(), "description": "substitution 1",
            "change": { "field": "teacher", "oldValue": "A. První", "newValue": "C. Třetí", "type": "substitution" },
        });
        json!({ "timetable": timetable(), "weekStart": "2026-11-09", "changes": [change],
            "timestamp": "2026-11-09T07:00:00.000Z", "sent": false })
    }

    /// A user watching the class with every change switch on, on one device token.
    fn watching_user() -> Value {
        json!({
            "tokens": ["t1"],
            "watchedKeys": ["Class_ZL_Actual"],
            "preferences": { "watchedTimetables": [{
                "type": "Class", "id": "ZL", "scheduleType": "Actual",
                "groupFilters": ["all"],
                "notificationTypes": { "changes": { "lesson_removed": true, "substitution": true, "room_change": true,
                    "lesson_added": false, "subject_change": false } },
            }] },
        })
    }

    /// Store wired with the watch-index migration flag set (no backfill during the run).
    async fn seed(ts: &TestState, docs: &[(&str, Value)]) {
        ts.store.set("system/migrations", json!({ "watchIndexV1": true, "watchIndexV2": true })).await.expect("seed");
        for (path, data) in docs {
            ts.store.set(path, data.clone()).await.expect("seed");
        }
    }

    fn run_records(ts: &TestState) -> Vec<Value> {
        ts.store.dump().into_iter().filter(|(path, _)| path.starts_with("runs/")).map(|(_, data)| data).collect()
    }

    /// Store whose reads fail (the pending-change query cannot run).
    struct FailingStore;

    #[async_trait]
    impl Store for FailingStore {
        async fn get_doc(&self, _path: &str) -> AppResult<Option<Doc>> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn list(&self, _collection: &str, _query: Query) -> AppResult<Vec<Doc>> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn count(&self, _collection: &str, _query: Query) -> AppResult<usize> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn commit(&self, _writes: Vec<Write>, _preconditions: Vec<Precondition>) -> AppResult<bool> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn add(&self, _collection: &str, _data: Value) -> AppResult<String> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
    }

    #[tokio::test]
    async fn nothing_pending_exits_0_and_records_the_run() {
        let ts = test_state();
        seed(&ts, &[]).await;
        assert_eq!(run_with(&ts.state, "cron").await, EXIT_OK);

        let runs = run_records(&ts);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["job"], "notify");
        assert_eq!(runs[0]["trigger"], "cron");
        assert_eq!(runs[0]["status"], "ok");
        assert_eq!(runs[0]["counts"], json!({ "processed": 0, "sent": 0 }));
        assert!(ts.messaging.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pending_change_is_sent_once_and_marked() {
        let ts = test_state();
        seed(&ts, &[("users/u1", watching_user()), ("changes/c1", pending_change())]).await;
        assert_eq!(run_with(&ts.state, "manual").await, EXIT_OK);

        assert_eq!(ts.messaging.sent.lock().unwrap().len(), 1, "one device, one message");
        let change = ts.store.get("changes/c1").await.expect("read").expect("change exists");
        assert_eq!(change["sent"], true);
        assert_eq!(change["sentToUsers"], 1);
        assert_eq!(change["sentToDevices"], 1);

        let runs = run_records(&ts);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["trigger"], "manual");
        assert_eq!(runs[0]["status"], "ok");
        assert_eq!(runs[0]["counts"], json!({ "processed": 1, "sent": 1 }));

        // A second run finds nothing pending and sends nothing more.
        assert_eq!(run_with(&ts.state, "manual").await, EXIT_OK);
        assert_eq!(ts.messaging.sent.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn failing_store_exits_1() {
        let mut ts = test_state();
        ts.state.store = std::sync::Arc::new(FailingStore);
        assert_eq!(run_with(&ts.state, "cron").await, EXIT_FAILED);
        assert!(ts.messaging.sent.lock().unwrap().is_empty());
    }

    #[test]
    fn error_message_drops_the_variant_prefix() {
        assert_eq!(error_message(&AppError::Store("UNAVAILABLE".into())), "UNAVAILABLE");
        assert_eq!(error_message(&AppError::Config("no key".into())), "no key");
    }
}

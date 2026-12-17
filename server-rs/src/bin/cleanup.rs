//! Standalone cleanup run (GitHub Actions, host crontab, or by hand).
//! Prunes the deduplication records of already delivered reminders, the
//! processed change documents, job runs older than 30 days and admin audit
//! records older than 90 days. Meant to run once a day; the run is recorded
//! in `runs` (contract S4).
//! Port of `scripts/cleanup.js`.
//!
//! Exit code: 0 when the run finished (also when a cleanup step failed: the run is
//! then recorded as failed, as `failedCleanup` decides), 1 when the state could not
//! be built or the run itself threw.

use lepsi_rozvrh_server::admin::{self, AUDIT_KEEP_DAYS};
use lepsi_rozvrh_server::bootstrap;
use lepsi_rozvrh_server::cron::{CleanupOutcome, cleanup_old_runs, failed_cleanup, get_trigger, run_job};
use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::fcm;
use lepsi_rozvrh_server::notification_tracker;
use lepsi_rozvrh_server::state::AppState;
use serde_json::{Value, json};
use std::io::IsTerminal;

const EXIT_OK: i32 = 0;
const EXIT_FAILED: i32 = 1;

const KEEP_NOTIFICATION_DAYS: i64 = 7;
const KEEP_CHANGE_DAYS: i64 = 2;
const KEEP_RUN_DAYS: i64 = 30;

#[tokio::main]
async fn main() {
    std::process::exit(run().await)
}

async fn run() -> i32 {
    let config = bootstrap::init();
    let state = match bootstrap::state_from_env(config).await {
        Ok(state) => state,
        Err(e) => return report_failure(&e),
    };
    let trigger = get_trigger(&|key: &str| std::env::var(key).ok(), std::io::stdout().is_terminal());
    run_with(&state, trigger).await
}

/// The whole run: `runJob('cleanup', ...)` around the four cleanup steps, then the summary line.
/// Returns the process exit code.
pub async fn run_with(state: &AppState, trigger: &str) -> i32 {
    let outcome = run_job(state, "cleanup", trigger, || async move {
        let notifications = notification_tracker::cleanup_old_notifications(
            state.store.as_ref(),
            state.clock.as_ref(),
            KEEP_NOTIFICATION_DAYS,
        )
        .await;
        let changes = fcm::cleanup_old_changes(state.store.as_ref(), state.clock.as_ref(), KEEP_CHANGE_DAYS).await;
        let runs = cleanup_old_runs(state, KEEP_RUN_DAYS).await;
        // Admin audit trail (S5): 90 days are enough to review access.
        let audit = admin::cleanup_old_audit(state, AUDIT_KEEP_DAYS).await;

        let counts = json!({
            "notificationsDeleted": notifications.deleted,
            "changesDeleted": changes.deleted,
            "runsDeleted": runs.deleted,
            "auditDeleted": audit.get("deleted").and_then(Value::as_u64).unwrap_or(0),
        });
        // The cleanup helpers log and return their errors instead of throwing.
        let results = [
            CleanupOutcome { deleted: notifications.deleted, errors: notifications.errors, error: notifications.error },
            CleanupOutcome { deleted: changes.deleted, errors: changes.errors, error: changes.error },
            runs,
            audit_outcome(&audit),
        ];
        let mut outcome = json!({ "counts": counts });
        if let (Some(map), Value::Object(extra)) = (outcome.as_object_mut(), failed_cleanup(&results)) {
            map.extend(extra);
        }
        Ok(outcome)
    })
    .await;

    match outcome {
        Ok(result) => {
            println!(
                "✅ Cleanup: removed {} notification records, {} change documents and {} runs",
                counted(&result, "notificationsDeleted"),
                counted(&result, "changesDeleted"),
                counted(&result, "runsDeleted"),
            );
            EXIT_OK
        }
        Err(e) => report_failure(&e),
    }
}

/// `{deleted, errors, error?}` of `cleanupOldAudit` as a cleanup outcome.
fn audit_outcome(audit: &Value) -> CleanupOutcome {
    CleanupOutcome {
        deleted: audit.get("deleted").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(0),
        errors: audit.get("errors").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(0),
        error: audit.get("error").and_then(Value::as_str).map(str::to_string),
    }
}

/// A count of the outcome's `counts` object.
fn counted(result: &Value, key: &str) -> u64 {
    result.get("counts").and_then(|counts| counts.get(key)).and_then(Value::as_u64).unwrap_or(0)
}

/// `console.error('❌ Cleanup failed:', error.message)`; the exit code of a run that threw.
fn report_failure(error: &AppError) -> i32 {
    eprintln!("❌ Cleanup failed: {}", error_message(error));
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
    use lepsi_rozvrh_server::store::{Doc, MemoryStore, Precondition, Query, Store, Write};
    use std::sync::Arc;

    /// Prague 13:00 on 17 December (CET, UTC+1): the cutoffs below are 12:00 UTC on the
    /// day boundaries (7, 2 days, 30 days and 90 days back).
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap()
    }

    fn test_state() -> TestState {
        TestState::new(Config::default(), now())
    }

    /// Paths of the documents under `prefix`, sorted.
    fn paths(ts: &TestState, prefix: &str) -> Vec<String> {
        let mut found: Vec<String> =
            ts.store.dump().into_iter().map(|(path, _)| path).filter(|path| path.starts_with(prefix)).collect();
        found.sort();
        found
    }

    /// The `runs` documents written by the cleanup job.
    fn cleanup_runs(ts: &TestState) -> Vec<Value> {
        ts.store
            .dump()
            .into_iter()
            .filter(|(path, _)| path.starts_with("runs/"))
            .map(|(_, data)| data)
            .filter(|data| data["job"] == "cleanup")
            .collect()
    }

    /// Store whose listings and counts fail (the cleanup queries cannot run). Single
    /// documents and writes still work, so the run itself can be recorded.
    struct ListFailingStore(Arc<MemoryStore>);

    #[async_trait]
    impl Store for ListFailingStore {
        async fn get_doc(&self, path: &str) -> AppResult<Option<Doc>> {
            self.0.get_doc(path).await
        }
        async fn list(&self, _collection: &str, _query: Query) -> AppResult<Vec<Doc>> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn count(&self, _collection: &str, _query: Query) -> AppResult<usize> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn commit(&self, writes: Vec<Write>, preconditions: Vec<Precondition>) -> AppResult<bool> {
            self.0.commit(writes, preconditions).await
        }
        async fn add(&self, collection: &str, data: Value) -> AppResult<String> {
            self.0.add(collection, data).await
        }
    }

    #[tokio::test]
    async fn deletes_exactly_the_old_documents_in_every_collection() {
        let ts = test_state();
        let seeds = [
            // Notifications: 7 days (Prague calendar days), cutoff 2026-12-10T12:00Z.
            ("lesson_notifications_sent/n_old", json!({ "sentAt": "2026-12-10T11:59:59.999Z" })),
            ("lesson_notifications_sent/n_edge", json!({ "sentAt": "2026-12-10T12:00:00.000Z" })),
            ("lesson_notifications_sent/n_new", json!({ "sentAt": "2026-12-10T12:00:00.001Z" })),
            // Changes: 2 days, cutoff 2026-12-15T12:00Z; only the sent ones are removed.
            ("changes/c_old_sent", json!({ "sentAt": "2026-12-15T11:59:59.999Z", "sent": true })),
            ("changes/c_old_unsent", json!({ "sentAt": "2026-12-14T00:00:00.000Z", "sent": false })),
            ("changes/c_edge_sent", json!({ "sentAt": "2026-12-15T12:00:00.000Z", "sent": true })),
            // Runs: 30 days, cutoff 2026-11-17T12:00Z.
            ("runs/r_old", json!({ "job": "prefetch", "startedAt": "2026-11-17T11:59:59.999Z" })),
            ("runs/r_edge", json!({ "job": "prefetch", "startedAt": "2026-11-17T12:00:00.000Z" })),
            // Audit: 90 days, cutoff 2026-09-18T12:00Z.
            ("audit/a_old", json!({ "at": "2026-09-18T11:59:59.999Z" })),
            ("audit/a_edge", json!({ "at": "2026-09-18T12:00:00.000Z" })),
        ];
        for (path, data) in seeds {
            ts.store.set(path, data).await.expect("seed");
        }

        assert_eq!(run_with(&ts.state, "cron").await, EXIT_OK);

        assert_eq!(paths(&ts, "lesson_notifications_sent/"), ["lesson_notifications_sent/n_edge", "lesson_notifications_sent/n_new"]);
        assert_eq!(paths(&ts, "changes/"), ["changes/c_edge_sent", "changes/c_old_unsent"]);
        assert_eq!(paths(&ts, "audit/"), ["audit/a_edge"]);
        let runs = paths(&ts, "runs/");
        assert!(runs.contains(&"runs/r_edge".to_string()));
        assert!(!runs.contains(&"runs/r_old".to_string()));

        let records = cleanup_runs(&ts);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["trigger"], "cron");
        assert_eq!(records[0]["status"], "ok");
        assert_eq!(
            records[0]["counts"],
            json!({ "notificationsDeleted": 1, "changesDeleted": 1, "runsDeleted": 1, "auditDeleted": 1 })
        );
        assert!(records[0]["error"].is_null());
    }

    #[tokio::test]
    async fn nothing_to_delete_exits_0_with_zero_counts() {
        let ts = test_state();
        ts.store.set("lesson_notifications_sent/n_new", json!({ "sentAt": "2026-12-17T11:00:00.000Z" })).await.expect("seed");
        ts.store.set("changes/c_new", json!({ "sentAt": "2026-12-17T11:00:00.000Z", "sent": true })).await.expect("seed");

        assert_eq!(run_with(&ts.state, "manual").await, EXIT_OK);

        assert_eq!(paths(&ts, "lesson_notifications_sent/"), ["lesson_notifications_sent/n_new"]);
        assert_eq!(paths(&ts, "changes/"), ["changes/c_new"]);
        let records = cleanup_runs(&ts);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["trigger"], "manual");
        assert_eq!(records[0]["status"], "ok");
        assert_eq!(
            records[0]["counts"],
            json!({ "notificationsDeleted": 0, "changesDeleted": 0, "runsDeleted": 0, "auditDeleted": 0 })
        );
    }

    #[tokio::test]
    async fn failing_store_exits_0_and_records_a_failed_run() {
        // As in the JS, the cleanup helpers swallow their errors, so the script still
        // exits 0; the run document is the one that says the cleanup failed.
        let mut ts = test_state();
        ts.store.set("lesson_notifications_sent/n_old", json!({ "sentAt": "2026-12-01T00:00:00.000Z" })).await.expect("seed");
        ts.state.store = Arc::new(ListFailingStore(ts.store.clone()));

        assert_eq!(run_with(&ts.state, "cron").await, EXIT_OK);

        assert_eq!(paths(&ts, "lesson_notifications_sent/"), ["lesson_notifications_sent/n_old"]);
        let records = cleanup_runs(&ts);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["status"], "error");
        assert!(records[0]["error"].as_str().unwrap_or_default().contains("UNAVAILABLE"));
        assert_eq!(
            records[0]["counts"],
            json!({ "notificationsDeleted": 0, "changesDeleted": 0, "runsDeleted": 0, "auditDeleted": 0 })
        );
    }

    #[test]
    fn report_failure_exits_1() {
        assert_eq!(report_failure(&AppError::Config("no key".into())), EXIT_FAILED);
    }

    #[test]
    fn error_message_drops_the_variant_prefix() {
        assert_eq!(error_message(&AppError::Store("UNAVAILABLE".into())), "UNAVAILABLE");
        assert_eq!(error_message(&AppError::Config("no key".into())), "no key");
    }

    #[test]
    fn audit_outcome_reads_the_helper_result() {
        assert_eq!(audit_outcome(&json!({ "deleted": 3, "errors": 0 })), CleanupOutcome { deleted: 3, errors: 0, error: None });
        assert_eq!(
            audit_outcome(&json!({ "deleted": 0, "errors": 1, "error": "boom" })),
            CleanupOutcome { deleted: 0, errors: 1, error: Some("boom".to_string()) }
        );
    }
}

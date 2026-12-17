//! Standalone lesson-reminder run. Port of `scripts/send-lesson-reminders.js`.
//!
//! Sends the "next lesson" reminders that are due right now. Meant to be called
//! every minute during school hours, either by GitHub Actions or by cron on a
//! self-hosted server (see DEPLOYMENT.md). Recorded in `runs` (contract S4).
//!
//! Recording: every run that gets past the state construction is recorded by
//! `run_job`, including the runs that had nothing to do (weekend, disabled, no
//! lesson in a window). A failure to build the state happens before the job
//! starts in Node too, so that run is not recorded.
//!
//! Exit codes: 0 when the run finished, 1 when the state could not be built or
//! the run failed.

use std::io::IsTerminal;

use lepsi_rozvrh_server::bootstrap;
use lepsi_rozvrh_server::cron::{get_trigger, run_job};
use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::lesson_reminder::send_lesson_reminders;
use lepsi_rozvrh_server::state::AppState;
use serde_json::{Value, json};

/// Name of the job in the `runs` collection.
const JOB_NAME: &str = "reminders";

#[tokio::main]
async fn main() {
    std::process::exit(run().await)
}

/// The production entry point: the environment decides the state and the trigger.
async fn run() -> i32 {
    let config = bootstrap::init();
    // What `runJob` used when the script did not pass a trigger: RUN_TRIGGER,
    // GITHUB_EVENT_NAME, else `manual` in a terminal and `cron` otherwise.
    let trigger = get_trigger(
        &|key: &str| config.raw.get(key).cloned(),
        std::io::stdout().is_terminal(),
    );
    let state = match bootstrap::state_from_env(config).await {
        Ok(state) => state,
        Err(e) => {
            eprintln!("❌ Lesson reminders failed: {}", message_of(&e));
            return 1;
        }
    };
    run_with(&state, trigger).await
}

/// One reminder run recorded as the `reminders` job. Prints the summary line on
/// success, the failure on stderr otherwise, and returns the process exit code.
pub async fn run_with(state: &AppState, trigger: &str) -> i32 {
    let outcome = run_job(state, JOB_NAME, trigger, || async {
        let result = send_lesson_reminders(state).await?;
        Ok(json!({ "result": result, "counts": counts_of(&result) }))
    })
    .await;
    match outcome {
        Ok(outcome) => {
            println!("{}", summary_line(&outcome["result"]));
            0
        }
        Err(e) => {
            eprintln!("❌ Lesson reminders failed: {}", message_of(&e));
            1
        }
    }
}

/// The text of an error as Node's `error.message` gives it (no variant prefix).
fn message_of(error: &AppError) -> String {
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

/// `r.sent || 0` and friends: a missing counter is 0.
fn count(result: &Value, key: &str) -> i64 {
    result.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// `r.reason` when it is a non-empty text.
fn reason_of(result: &Value) -> Option<&str> {
    result
        .get("reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
}

/// The `counts` of the run record: sent, users, skipped, failed and the reason when there is one.
fn counts_of(result: &Value) -> Value {
    let mut counts = json!({
        "sent": count(result, "sent"),
        "users": count(result, "users"),
        "skipped": count(result, "skipped"),
        "failed": count(result, "failed"),
    });
    if let Some(reason) = reason_of(result) {
        counts["reason"] = json!(reason);
    }
    counts
}

/// The stdout line: `✅ Lesson reminders: sent N`, then ` (reason)`, then `, skipped N` when non-zero.
fn summary_line(result: &Value) -> String {
    let mut line = format!("✅ Lesson reminders: sent {}", count(result, "sent"));
    if let Some(reason) = reason_of(result) {
        line.push_str(&format!(" ({reason})"));
    }
    let skipped = count(result, "skipped");
    if skipped != 0 {
        line.push_str(&format!(", skipped {skipped}"));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use lepsi_rozvrh_server::config::Config;
    use lepsi_rozvrh_server::error::AppResult;
    use lepsi_rozvrh_server::state::TestState;
    use lepsi_rozvrh_server::store::{Doc, Precondition, Query, Store, Write};
    use std::collections::HashMap;
    use std::sync::Arc;

    /// Wednesday 2026-11-04 07:56 Prague: hour 1 (8:00) is in its window.
    const WED_IN_WINDOW: &str = "2026-11-04T06:56:00Z";
    /// Wednesday 2026-11-04 08:00 Prague: no window open.
    const WED_OUTSIDE_WINDOW: &str = "2026-11-04T07:00:00Z";
    /// Saturday 2026-11-07 12:00 Prague.
    const SATURDAY: &str = "2026-11-07T11:00:00Z";
    const USER: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";

    fn at(text: &str) -> chrono::DateTime<chrono::Utc> {
        text.parse().expect("valid RFC 3339 instant")
    }

    fn config(pairs: &[(&str, &str)]) -> Config {
        Config::from_map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
        )
    }

    /// State at `now` with one user who has a reminder for Wednesday's hour 1.
    async fn state_with_user(now: &str, vars: &[(&str, &str)]) -> TestState {
        let ts = TestState::new(config(vars), at(now));
        ts.store
            .set("system/migrations", json!({ "watchIndexV2": true }))
            .await
            .expect("seed migrations");
        ts.store
            .set(
                &format!("users/{USER}"),
                json!({
                    "tokens": ["fcm-1"],
                    "hasReminders": true,
                    "watchedKeys": ["Class_ZL_Actual"],
                    "preferences": { "watchedTimetables": [{
                        "type": "Class", "id": "ZL", "scheduleType": "Actual", "groupFilters": [],
                        "notificationTypes": { "reminders": { "next_lesson_room": true } },
                    }] },
                }),
            )
            .await
            .expect("seed user");
        ts.store
            .set(
                "timetables/Class_ZL_Actual",
                json!({ "data": [
                    { "day": 2, "hour": 1, "subject": "Matematika", "teacher": "J. Novák", "room": "A102",
                      "group": "", "date": "2026-11-04" },
                ] }),
            )
            .await
            .expect("seed timetable");
        ts
    }

    /// The `runs` documents written so far.
    fn runs(ts: &TestState) -> Vec<Value> {
        ts.store
            .dump()
            .into_iter()
            .filter(|(path, _)| path.starts_with("runs/"))
            .map(|(_, data)| data)
            .collect()
    }

    #[tokio::test]
    async fn sends_the_due_reminder_and_records_the_run() {
        let ts = state_with_user(WED_IN_WINDOW, &[]).await;
        assert_eq!(run_with(&ts.state, "cron").await, 0);
        assert_eq!(ts.messaging.sent.lock().expect("messages").len(), 1);
        let records = runs(&ts);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["job"], "reminders");
        assert_eq!(records[0]["trigger"], "cron");
        assert_eq!(records[0]["status"], "ok");
        assert_eq!(records[0]["counts"]["sent"], 1);
        assert!(records[0]["counts"].get("reason").is_none());
    }

    #[tokio::test]
    async fn outside_a_window_on_a_school_day_it_succeeds_and_records_the_reason() {
        let ts = state_with_user(WED_OUTSIDE_WINDOW, &[]).await;
        assert_eq!(run_with(&ts.state, "manual").await, 0);
        assert!(ts.messaging.sent.lock().expect("messages").is_empty());
        let records = runs(&ts);
        assert_eq!(
            records.len(),
            1,
            "a run that had nothing to do is still recorded"
        );
        assert_eq!(records[0]["trigger"], "manual");
        assert_eq!(records[0]["status"], "ok");
        assert_eq!(records[0]["counts"]["reason"], "no_lessons_in_window");
    }

    #[tokio::test]
    async fn weekend_succeeds_and_is_recorded() {
        let ts = state_with_user(SATURDAY, &[]).await;
        assert_eq!(run_with(&ts.state, "cron").await, 0);
        assert!(ts.messaging.sent.lock().expect("messages").is_empty());
        let records = runs(&ts);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["counts"]["reason"], "weekend");
    }

    #[tokio::test]
    async fn disabled_reminders_succeed_and_are_recorded() {
        let ts = state_with_user(WED_IN_WINDOW, &[("LESSON_REMINDER_ENABLED", "false")]).await;
        assert_eq!(run_with(&ts.state, "cron").await, 0);
        assert!(ts.messaging.sent.lock().expect("messages").is_empty());
        let records = runs(&ts);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["counts"]["reason"], "disabled");
    }

    #[tokio::test]
    async fn a_failing_store_exits_with_1() {
        let mut ts = state_with_user(WED_IN_WINDOW, &[]).await;
        ts.state.store = Arc::new(FailingStore);
        assert_eq!(run_with(&ts.state, "cron").await, 1);
    }

    #[test]
    fn summary_line_matches_the_js_wording() {
        assert_eq!(
            summary_line(&json!({ "sent": 1, "users": 1, "skipped": 0, "failed": 0 })),
            "✅ Lesson reminders: sent 1"
        );
        assert_eq!(
            summary_line(&json!({ "sent": 0, "reason": "weekend" })),
            "✅ Lesson reminders: sent 0 (weekend)"
        );
        assert_eq!(
            summary_line(&json!({ "sent": 0, "users": 0, "skipped": 2, "failed": 0 })),
            "✅ Lesson reminders: sent 0, skipped 2"
        );
        assert_eq!(summary_line(&json!({})), "✅ Lesson reminders: sent 0");
    }

    #[test]
    fn counts_carry_the_reason_only_when_there_is_one() {
        assert_eq!(
            counts_of(&json!({ "sent": 2, "users": 1, "skipped": 0, "failed": 0, "lessons": [1] })),
            json!({ "sent": 2, "users": 1, "skipped": 0, "failed": 0 })
        );
        assert_eq!(
            counts_of(&json!({ "sent": 0, "reason": "disabled" })),
            json!({ "sent": 0, "users": 0, "skipped": 0, "failed": 0, "reason": "disabled" })
        );
    }

    /// Store whose every read and write fails.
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
        async fn commit(
            &self,
            _writes: Vec<Write>,
            _preconditions: Vec<Precondition>,
        ) -> AppResult<bool> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
        async fn add(&self, _collection: &str, _data: Value) -> AppResult<String> {
            Err(AppError::Store("UNAVAILABLE".to_string()))
        }
    }
}

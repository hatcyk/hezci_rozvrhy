//! Standalone prefetch run (GitHub Actions, host crontab, or by hand).
//! Port of `scripts/run-prefetch.js`.
//!
//! Records the run in `runs` and updates `system/health` (contract S4);
//! lastSuccessAt moves only when the prefetch really succeeded.
//!
//! Exit code: 0 for success and for the expected "Bakaláři unavailable" outcomes
//! (guard exits, login/network failures, a partial download) - those are reported through
//! /api/status?strict=1 instead of a failure e-mail every 15 minutes;
//! 1 for unexpected errors (bugs).

use lepsi_rozvrh_server::bootstrap;
use lepsi_rozvrh_server::config::Config;
use lepsi_rozvrh_server::cron::{PrefetchOutcome, get_trigger, run_prefetch_job};
use lepsi_rozvrh_server::error::AppError;
use lepsi_rozvrh_server::prefetch::RunStatus;
use lepsi_rozvrh_server::state::AppState;
use serde_json::Value;
use std::io::{IsTerminal, Write};

/// Statuses that mean "Bakaláři unavailable or returned no data", not a script error.
const EXPECTED_FAILURES: [RunStatus; 5] = [
    RunStatus::Partial,
    RunStatus::GuardNoDefinitions,
    RunStatus::GuardNoLessons,
    RunStatus::LoginFailed,
    RunStatus::Network,
];

/// Process exit code of a run status: 0 for `ok` and the expected failures, 1 otherwise.
pub fn exit_code(status: RunStatus) -> i32 {
    if status == RunStatus::Ok || EXPECTED_FAILURES.contains(&status) {
        0
    } else {
        1
    }
}

/// Message of an error without the category prefix that `Display` adds (JS `error.message`).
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

/// `result[key] ?? '?'` as JavaScript prints it.
fn count_text(result: &Value, key: &str) -> String {
    match result.get(key) {
        None | Some(Value::Null) => "?".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.as_f64().map_or_else(|| n.to_string(), |f| format!("{f}")),
        Some(other) => other.to_string(),
    }
}

/// Prints the report of a finished run and returns the exit code.
fn write_report(out: &mut dyn Write, err: &mut dyn Write, outcome: &PrefetchOutcome) -> i32 {
    let run = &outcome.run;
    let _ = writeln!(out, "\n{}", "=".repeat(60));
    let _ = writeln!(
        out,
        "Prefetch status: {} (trigger {}, {:.1} s)",
        run.status.as_str(),
        run.trigger,
        run.duration_ms as f64 / 1000.0
    );
    if let Some(result) = &outcome.result {
        let _ = writeln!(
            out,
            "📊 Requests: {}, ok {}, errors {}",
            count_text(result, "totalRequests"),
            count_text(result, "successCount"),
            count_text(result, "errorCount")
        );
        let _ = writeln!(
            out,
            "📚 Definitions: {}",
            count_text(result, "definitionsCount")
        );
    }
    if let Some(text) = run.error.as_deref().filter(|t| !t.is_empty()) {
        let _ = writeln!(out, "⚠️  {text}");
    }
    // The JS prints `error.stack`; the port keeps only the message of the error.
    if let Some(text) = outcome.error.as_deref().filter(|t| !t.is_empty()) {
        let _ = writeln!(err, "{text}");
    }
    let _ = writeln!(out, "{}\n", "=".repeat(60));

    if run.status != RunStatus::Ok && EXPECTED_FAILURES.contains(&run.status) {
        let _ = writeln!(
            out,
            "⚠️  Bakaláři unavailable or returned no data — not a script error"
        );
    }
    exit_code(run.status)
}

/// Runs one prefetch with the given trigger, records it and reports it. Returns the exit code.
pub async fn run_with(
    state: &AppState,
    trigger: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let outcome = run_prefetch_job(state, trigger).await;
    write_report(out, err, &outcome)
}

async fn run() -> i32 {
    let config: Config = bootstrap::init();
    // RUN_TRIGGER, GITHUB_EVENT_NAME, else cron on a server and manual in a terminal.
    let trigger = get_trigger(
        &|key| config.var(key).map(str::to_string),
        std::io::stdout().is_terminal(),
    );
    println!("🚀 Starting prefetch...\n");

    let state = match bootstrap::state_from_env(config).await {
        Ok(state) => state,
        Err(error) => {
            eprintln!("❌ Firebase Admin init failed: {}", error_message(&error));
            return 1;
        }
    };
    run_with(
        &state,
        trigger,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
    .await
}

#[tokio::main]
async fn main() {
    std::process::exit(run().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lepsi_rozvrh_server::state::TestState;
    use lepsi_rozvrh_server::store::Store;
    use serde_json::json;

    const ALL_STATUSES: [RunStatus; 7] = [
        RunStatus::Ok,
        RunStatus::Partial,
        RunStatus::GuardNoDefinitions,
        RunStatus::GuardNoLessons,
        RunStatus::LoginFailed,
        RunStatus::Network,
        RunStatus::Error,
    ];

    /// Outcome as the fake prefetch of the JS test preload reports it (`FAKE_RUN_STATUS`).
    fn outcome(status: RunStatus) -> PrefetchOutcome {
        let text = (status != RunStatus::Ok).then(|| format!("{} (synthetic)", status.as_str()));
        PrefetchOutcome {
            run: lepsi_rozvrh_server::cron::RunDoc {
                job: "prefetch".to_string(),
                trigger: "manual".to_string(),
                started_at: "2026-12-17T10:00:00.000Z".to_string(),
                finished_at: "2026-12-17T10:00:01.200Z".to_string(),
                duration_ms: 1200,
                status,
                counts: serde_json::Map::new(),
                error: text.clone(),
            },
            result: Some(json!({
                "success": status == RunStatus::Ok,
                "status": status.as_str(),
                "totalRequests": 8,
                "successCount": 2,
                "errorCount": 6,
                "definitionsCount": 4,
            })),
            error: None,
        }
    }

    fn report(outcome: &PrefetchOutcome) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = write_report(&mut out, &mut err, outcome);
        (
            code,
            String::from_utf8(out).expect("utf-8"),
            String::from_utf8(err).expect("utf-8"),
        )
    }

    #[test]
    fn exit_codes_follow_the_js_table() {
        let expected = [
            (RunStatus::Ok, 0),
            (RunStatus::Partial, 0),
            (RunStatus::GuardNoDefinitions, 0),
            (RunStatus::GuardNoLessons, 0),
            (RunStatus::LoginFailed, 0),
            (RunStatus::Network, 0),
            (RunStatus::Error, 1),
        ];
        for (status, code) in expected {
            assert_eq!(exit_code(status), code, "{}", status.as_str());
        }
    }

    #[test]
    fn report_states_the_status_and_the_expected_failure_note() {
        for status in ALL_STATUSES {
            let (code, text, _) = report(&outcome(status));
            assert_eq!(code, exit_code(status), "{}", status.as_str());
            assert!(
                text.contains(&format!("Prefetch status: {} ", status.as_str())),
                "{text}"
            );
            assert!(text.contains("(trigger manual, 1.2 s)"), "{text}");
            assert!(text.contains("📊 Requests: 8, ok 2, errors 6"), "{text}");
            assert!(text.contains("📚 Definitions: 4"), "{text}");
            assert_eq!(
                text.contains("not a script error"),
                code == 0 && status != RunStatus::Ok,
                "{}",
                status.as_str()
            );
        }
    }

    #[test]
    fn report_prints_the_run_error_and_the_separator_lines() {
        let (_, text, _) = report(&outcome(RunStatus::Network));
        assert!(text.contains("⚠️  network (synthetic)\n"), "{text}");
        assert!(
            text.starts_with(&format!("\n{}\n", "=".repeat(60))),
            "{text}"
        );
        let separator = format!("{}\n\n", "=".repeat(60));
        assert!(
            text.contains(&format!("{separator}⚠️  Bakaláři unavailable")),
            "{text}"
        );
    }

    #[test]
    fn thrown_error_goes_to_stderr_and_exits_1() {
        let mut thrown = outcome(RunStatus::Error);
        thrown.result = None;
        thrown.error = Some("unexpected (synthetic)".to_string());
        let (code, text, err) = report(&thrown);
        assert_eq!(code, 1);
        assert_eq!(err, "unexpected (synthetic)\n");
        assert!(!text.contains("Requests:"), "{text}");
    }

    #[test]
    fn count_text_prints_missing_values_as_question_marks() {
        let result = json!({ "successCount": 3, "errorCount": null, "definitionsCount": 1.5 });
        assert_eq!(count_text(&result, "totalRequests"), "?");
        assert_eq!(count_text(&result, "errorCount"), "?");
        assert_eq!(count_text(&result, "successCount"), "3");
        assert_eq!(count_text(&result, "definitionsCount"), "1.5");
    }

    #[test]
    fn error_message_drops_the_category_prefix() {
        assert_eq!(
            error_message(&AppError::Config("FIREBASE missing".to_string())),
            "FIREBASE missing"
        );
    }

    #[tokio::test]
    async fn run_with_without_credentials_is_login_failed_and_exits_0() {
        let ts = TestState::new(Config::default(), chrono::Utc::now());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_with(&ts.state, "manual", &mut out, &mut err).await;
        let text = String::from_utf8(out).expect("utf-8");
        assert!(
            text.contains("Prefetch status: login_failed (trigger manual,"),
            "{text}"
        );
        assert!(text.contains("not a script error"), "{text}");
        assert_eq!(code, 0);
        assert!(ts.store.get("system/health").await.expect("read").is_some());
    }
}

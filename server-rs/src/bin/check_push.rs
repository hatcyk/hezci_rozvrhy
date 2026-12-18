//! Checks that this server can send push notifications, without sending any.
//!
//! For up to `--limit` users with a stored device token (default 20, one token each) FCM gets
//! the notification of a timetable change, built and sent by the code of the real job, but
//! with `validate_only`: FCM checks the sender's credentials, the message and the token and
//! delivers nothing. Nothing is written either: a token FCM no longer knows stays stored.
//! Meant for the rehearsal before a deployment moves to this server (`deploy/hestia`), on a
//! copy of the data.
//!
//! Exit code: 0 when FCM accepted at least one message and refused none for another reason
//! than a token it no longer knows; 3 when nothing was accepted because there was nothing to
//! check (no stored token, or only tokens FCM no longer knows); 1 on a failure (credentials,
//! a refused message, the store); 2 on a usage error.

use async_trait::async_trait;
use chrono::Datelike;
use lepsi_rozvrh_server::bootstrap;
use lepsi_rozvrh_server::error::app_error_message;
use lepsi_rozvrh_server::fcm::{self, CHANGE_TTL_SECONDS};
use lepsi_rozvrh_server::ports::{Messaging, SendOutcome};
use lepsi_rozvrh_server::state::AppState;
use lepsi_rozvrh_server::store::Query;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const EXIT_OK: i32 = 0;
const EXIT_FAILED: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_NOTHING_CHECKED: i32 = 3;

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 500;

const USAGE: &str = "Usage: check_push [--limit N]\n\
  Asks FCM to validate (never deliver) one change notification for one stored device token\n\
  of each of up to N users (default 20, at most 500). Writes nothing.";

/// `send` as a dry run: the job's own code builds and "sends" the message, FCM only checks it.
struct ValidateOnly<'a>(&'a dyn Messaging);

#[async_trait]
impl Messaging for ValidateOnly<'_> {
    async fn send(&self, message: Value) -> SendOutcome {
        self.0.dry_run(message).await
    }

    async fn dry_run(&self, message: Value) -> SendOutcome {
        self.0.dry_run(message).await
    }
}

/// `--limit N` or nothing; `Err` is the message of a usage error, `Ok(None)` asks for the usage.
fn parse_args(args: &[String]) -> Result<Option<usize>, String> {
    match args {
        [] => Ok(Some(DEFAULT_LIMIT)),
        [flag] if flag == "--help" || flag == "-h" => Ok(None),
        [flag, value] if flag == "--limit" => match value.parse::<usize>() {
            Ok(limit) if (1..=MAX_LIMIT).contains(&limit) => Ok(Some(limit)),
            _ => Err(format!("--limit takes a number from 1 to {MAX_LIMIT}")),
        },
        _ => Err("unknown arguments".to_string()),
    }
}

/// The first stored token of each of the first `limit` users that have one, in the order of
/// the user ids.
async fn tokens_to_check(state: &AppState, limit: usize) -> Result<Vec<String>, String> {
    let users = state.store.list("users", Query::default()).await.map_err(|e| app_error_message(&e))?;
    let mut users: Vec<_> = users.into_iter().collect();
    users.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(users
        .iter()
        .filter_map(|user| {
            user.data.get("tokens")?.as_array()?.iter().find_map(|t| t.as_str().filter(|t| !t.is_empty()).map(str::to_string))
        })
        .take(limit)
        .collect())
}

/// The notification the real job would send for one substitution: the same builder, so the
/// same fields, sizes and Web Push headers reach FCM.
fn sample_notification(state: &AppState) -> fcm::Notification {
    let today = state.clock.now().date_naive();
    let timetable = json!({ "type": "Class", "id": "ZKOUSKA", "name": "Zkouška", "scheduleType": "Actual" });
    let change = json!({
        "type": "substitution", "day": today.weekday().num_days_from_monday(), "dayName": "Po", "hour": 1,
        "lesson": { "subject": "Zkouška odesílání", "teacher": "Nikdo", "room": "000", "group": "", "date": today.to_string() },
        "timetable": timetable, "description": "zkouška",
        "change": { "field": "teacher", "oldValue": "Nikdo", "newValue": "Nikdo jiný", "type": "substitution" },
    });
    let changes: Vec<_> = fcm::parse_change(&change).into_iter().collect();
    fcm::build_change_notification(&timetable, &changes, state.clock.as_ref())
}

/// What FCM answered, counted; codes only, never a token.
#[derive(Debug, Default, PartialEq)]
struct Report {
    accepted: usize,
    unknown_tokens: usize,
    failures: BTreeMap<String, usize>,
}

impl Report {
    fn exit_code(&self) -> i32 {
        if !self.failures.is_empty() {
            EXIT_FAILED
        } else if self.accepted == 0 {
            EXIT_NOTHING_CHECKED
        } else {
            EXIT_OK
        }
    }

    fn lines(&self, checked: usize) -> Vec<String> {
        let mut lines = vec![
            format!("Validate-only check of {checked} device tokens: nothing was delivered, nothing was written."),
            format!("Accepted by FCM: {}", self.accepted),
            format!("Tokens FCM no longer knows (the real job would remove them): {}", self.unknown_tokens),
        ];
        for (code, count) in &self.failures {
            lines.push(format!("Refused, {code}: {count}"));
        }
        lines.push(
            match self.exit_code() {
                EXIT_OK => "OK: this server can send push notifications.",
                EXIT_NOTHING_CHECKED => "Nothing was accepted: no stored token that FCM still knows. Not a proof either way.",
                _ => "FAILED: FCM refused messages for another reason than an old token (codes above).",
            }
            .to_string(),
        );
        lines
    }
}

/// Validates the sample notification for `tokens` and counts the answers.
async fn check(state: &AppState, tokens: &[String]) -> Report {
    let notification = sample_notification(state);
    let validating = ValidateOnly(state.messaging.as_ref());
    let result = fcm::send_notification_to_tokens(&validating, tokens, &notification, Some(CHANGE_TTL_SECONDS)).await;
    let mut report = Report::default();
    for outcome in result.responses {
        match outcome {
            SendOutcome::Sent(_) => report.accepted += 1,
            SendOutcome::InvalidToken(_) => report.unknown_tokens += 1,
            SendOutcome::Failed { code, .. } => *report.failures.entry(code).or_default() += 1,
        }
    }
    report
}

/// The whole check against a given state; returns the exit code.
async fn run_with(state: &AppState, limit: usize, out: &mut dyn std::io::Write) -> i32 {
    let tokens = match tokens_to_check(state, limit).await {
        Ok(tokens) => tokens,
        Err(message) => {
            eprintln!("check_push failed: {message}");
            return EXIT_FAILED;
        }
    };
    let report = check(state, &tokens).await;
    for line in report.lines(tokens.len()) {
        let _ = writeln!(out, "{line}");
    }
    report.exit_code()
}

async fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let limit = match parse_args(&args) {
        Ok(Some(limit)) => limit,
        Ok(None) => {
            println!("{USAGE}");
            return EXIT_OK;
        }
        Err(message) => {
            eprintln!("check_push: {message}\n{USAGE}");
            return EXIT_USAGE;
        }
    };
    let config = bootstrap::init();
    let state = match bootstrap::state_from_env(config).await {
        Ok(state) => state,
        Err(e) => {
            eprintln!("check_push failed: {}", app_error_message(&e));
            return EXIT_FAILED;
        }
    };
    run_with(&state, limit, &mut std::io::stdout()).await
}

#[tokio::main]
async fn main() {
    std::process::exit(run().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use lepsi_rozvrh_server::config::Config;
    use lepsi_rozvrh_server::state::TestState;
    use lepsi_rozvrh_server::store::Store;

    fn test_state() -> TestState {
        TestState::new(Config::default(), Utc.with_ymd_and_hms(2026, 12, 18, 7, 0, 0).unwrap())
    }

    async fn seed(ts: &TestState, users: &[(&str, Value)]) {
        for (id, data) in users {
            ts.store.set(&format!("users/{id}"), data.clone()).await.expect("seed");
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    async fn run_to_text(ts: &TestState, limit: usize) -> (i32, String) {
        let mut out = Vec::new();
        let code = run_with(&ts.state, limit, &mut out).await;
        (code, String::from_utf8(out).unwrap())
    }

    #[test]
    fn arguments() {
        assert_eq!(parse_args(&[]), Ok(Some(DEFAULT_LIMIT)));
        assert_eq!(parse_args(&args(&["--limit", "3"])), Ok(Some(3)));
        assert_eq!(parse_args(&args(&["--help"])), Ok(None));
        for bad in [&["--limit"][..], &["--limit", "0"], &["--limit", "501"], &["--limit", "x"], &["--force"], &["--limit", "3", "x"]] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn accepted_tokens_are_validated_only_and_nothing_is_written() {
        let ts = test_state();
        seed(
            &ts,
            &[
                ("anon-b", json!({ "tokens": ["tok-BRAVO-1", "tok-BRAVO-2"] })),
                ("anon-a", json!({ "tokens": ["tok-ALPHA"] })),
                ("anon-c", json!({ "tokens": [] })),
                ("anon-d", json!({ "preferences": {} })),
                ("anon-e", json!({ "tokens": ["", 7, "tok-ECHO"] })),
            ],
        )
        .await;
        let before = ts.store.dump();

        let (code, text) = run_to_text(&ts, 20).await;

        assert_eq!(code, EXIT_OK, "{text}");
        assert!(text.contains("Accepted by FCM: 3") && text.contains("OK: this server can send"), "{text}");
        assert!(ts.messaging.sent.lock().unwrap().is_empty(), "nothing may be really sent");
        let dry_runs = ts.messaging.dry_runs.lock().unwrap().clone();
        let tokens: Vec<_> = dry_runs.iter().map(|m| m["token"].as_str().unwrap().to_string()).collect();
        assert_eq!(tokens, ["tok-ALPHA", "tok-BRAVO-1", "tok-ECHO"], "one token per user, in the order of the ids");
        // the message of the real job: string data with the notification fields and the Web Push headers
        let message = &dry_runs[0];
        assert_eq!(message["data"]["type"], "timetable_change");
        assert!(message["data"]["title"].as_str().unwrap().contains("Změny v rozvrhu"));
        assert_eq!(message["webpush"]["headers"]["Urgency"], "high");
        assert_eq!(ts.store.dump(), before, "the store is only read");
        assert!(!text.contains("tok-"), "no token in the output: {text}");
    }

    #[tokio::test]
    async fn the_limit_bounds_the_users() {
        let ts = test_state();
        seed(&ts, &[("u1", json!({ "tokens": ["t1"] })), ("u2", json!({ "tokens": ["t2"] })), ("u3", json!({ "tokens": ["t3"] }))]).await;
        let (code, text) = run_to_text(&ts, 2).await;
        assert_eq!(code, EXIT_OK);
        assert!(text.contains("check of 2 device tokens"), "{text}");
        assert_eq!(ts.messaging.dry_runs.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn old_tokens_are_counted_but_not_removed_and_do_not_fail_the_check() {
        let ts = test_state();
        seed(&ts, &[("u1", json!({ "tokens": ["old"] })), ("u2", json!({ "tokens": ["good"] }))]).await;
        ts.messaging.invalid.lock().unwrap().push("old".to_string());
        let (code, text) = run_to_text(&ts, 20).await;
        assert_eq!(code, EXIT_OK, "{text}");
        assert!(text.contains("Accepted by FCM: 1") && text.contains("no longer knows (the real job would remove them): 1"), "{text}");
        assert_eq!(ts.store.get("users/u1").await.unwrap().unwrap()["tokens"], json!(["old"]), "the old token stays");
    }

    #[tokio::test]
    async fn another_refusal_fails_the_check_with_its_code() {
        let ts = test_state();
        seed(&ts, &[("u1", json!({ "tokens": ["bad"] })), ("u2", json!({ "tokens": ["good"] }))]).await;
        ts.messaging.failing.lock().unwrap().push("bad".to_string());
        let (code, text) = run_to_text(&ts, 20).await;
        assert_eq!(code, EXIT_FAILED);
        assert!(text.contains("Refused, messaging/internal-error: 1") && text.contains("FAILED"), "{text}");
        assert!(!text.contains("fake failure"), "codes only: FCM's message could quote a token");
    }

    #[tokio::test]
    async fn nothing_to_check_is_its_own_exit_code() {
        let empty = test_state();
        let (code, text) = run_to_text(&empty, 20).await;
        assert_eq!(code, EXIT_NOTHING_CHECKED);
        assert!(text.contains("check of 0 device tokens") && text.contains("Not a proof either way"), "{text}");

        let only_old = test_state();
        seed(&only_old, &[("u1", json!({ "tokens": ["old"] }))]).await;
        only_old.messaging.invalid.lock().unwrap().push("old".to_string());
        assert_eq!(run_to_text(&only_old, 20).await.0, EXIT_NOTHING_CHECKED);
    }
}

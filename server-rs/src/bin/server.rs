//! The server process. Port of `index.js`: the HTTP app, the listener and the
//! built-in scheduler (RUN_SCHEDULER=1, never on Vercel).
//!
//! Start-up: `.env` and logging (`bootstrap::init`), the state from the environment,
//! the router, the TCP listener (`listen_host` and `PORT`), the start lines, then the
//! schedulers, then `axum::serve` until Ctrl-C or SIGTERM. On shutdown the listener
//! stops accepting, both schedulers are stopped and the process exits with 0.
//!
//! Node runs the scheduler's scripts as child processes (with `RUN_TRIGGER=cron`); here
//! the same work runs in-process behind the `Job` trait, one `Job` per script.

use std::future::Future;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;

use async_trait::async_trait;
use lepsi_rozvrh_server::bootstrap;
use lepsi_rozvrh_server::cron::{run_job, run_prefetch_job};
use lepsi_rozvrh_server::fcm;
use lepsi_rozvrh_server::lesson_reminder::send_lesson_reminders;
use lepsi_rozvrh_server::prefetch::RunStatus;
use lepsi_rozvrh_server::routes::{AppOptions, create_app, listen_host};
use lepsi_rozvrh_server::scheduler::{
    Job, ReminderScheduler, Scheduler, are_reminders_enabled, is_scheduler_enabled,
};
use lepsi_rozvrh_server::state::AppState;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tracing::{error, info, warn};

/// Trigger the scheduler gives its children (`RUN_TRIGGER: 'cron'` in index.js / scheduler.js).
const SCHEDULER_TRIGGER: &str = "cron";

/// `scripts/run-prefetch.js` in-process: one prefetch recorded as the `prefetch` run.
/// The script exits 1 only for `error` (an unexpected failure); the Bakaláři outcomes
/// (guards, login, network, partial) exit 0, so they are `Ok` here and the notifications
/// still run after a partial download, as in Node.
pub struct PrefetchJob {
    pub state: AppState,
}

#[async_trait]
impl Job for PrefetchJob {
    async fn run(&self) -> Result<(), String> {
        let outcome = run_prefetch_job(&self.state, SCHEDULER_TRIGGER).await;
        if outcome.run.status != RunStatus::Error {
            return Ok(());
        }
        Err(outcome
            .error
            .or(outcome.run.error)
            .unwrap_or_else(|| RunStatus::Error.as_str().to_string()))
    }
}

/// `scripts/process-notifications.js` in-process: the pending change notifications,
/// recorded as the `notify` run.
pub struct NotificationsJob {
    pub state: AppState,
}

#[async_trait]
impl Job for NotificationsJob {
    async fn run(&self) -> Result<(), String> {
        let state = &self.state;
        run_job(state, "notify", SCHEDULER_TRIGGER, || async move {
            let result = fcm::process_pending_changes(
                state.store.as_ref(),
                state.messaging.as_ref(),
                state.clock.as_ref(),
            )
            .await?;
            Ok(json!({
                "processedCount": result.processed_count,
                "sentCount": result.sent_count,
                "counts": { "processed": result.processed_count, "sent": result.sent_count },
            }))
        })
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

/// `scripts/send-lesson-reminders.js` in-process: one reminder run, recorded as the
/// `reminders` run (also when there was nothing to send).
pub struct RemindersJob {
    pub state: AppState,
}

#[async_trait]
impl Job for RemindersJob {
    async fn run(&self) -> Result<(), String> {
        let state = &self.state;
        run_job(state, "reminders", SCHEDULER_TRIGGER, || async move {
            let result = send_lesson_reminders(state).await?;
            Ok(json!({ "result": result, "counts": reminder_counts(&result) }))
        })
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

/// The `counts` of a reminder run record: sent, users, skipped, failed, and the reason when there is one.
fn reminder_counts(result: &Value) -> Value {
    let count = |key: &str| result.get(key).and_then(Value::as_i64).unwrap_or(0);
    let mut counts = json!({
        "sent": count("sent"),
        "users": count("users"),
        "skipped": count("skipped"),
        "failed": count("failed"),
    });
    if let Some(reason) = result.get("reason").and_then(Value::as_str).filter(|r| !r.is_empty()) {
        counts["reason"] = json!(reason);
    }
    counts
}

/// The schedulers that this configuration runs: the prefetch scheduler only with
/// RUN_SCHEDULER=1 (not on Vercel), the reminders with it unless RUN_REMINDERS=0.
pub fn build_schedulers(state: &AppState) -> (Option<Arc<Scheduler>>, Option<Arc<ReminderScheduler>>) {
    if !is_scheduler_enabled(&state.config) {
        return (None, None);
    }
    let scheduler = Arc::new(Scheduler::new(
        Arc::new(PrefetchJob { state: state.clone() }),
        Arc::new(NotificationsJob { state: state.clone() }),
        state.clock.clone(),
    ));
    let reminders = are_reminders_enabled(&state.config).then(|| {
        Arc::new(ReminderScheduler::new(
            Arc::new(RemindersJob { state: state.clone() }),
            state.clock.clone(),
        ))
    });
    (Some(scheduler), reminders)
}

/// Arms the schedulers and logs their start, as `startScheduler()` does.
fn start_schedulers(scheduler: &Option<Arc<Scheduler>>, reminders: &Option<Arc<ReminderScheduler>>) {
    if let Some(scheduler) = scheduler {
        info!("[plánovač] zapnut (RUN_SCHEDULER=1)");
        // The task only runs the timer loop; `stop` ends it, so the handle is not needed.
        drop(scheduler.clone().start());
    }
    if let Some(reminders) = reminders {
        info!("[plánovač] připomínky před hodinou zapnuty (každou minutu Po–Pá 7–17 h)");
        drop(reminders.clone().start());
    }
}

/// Stops both schedulers; a running job is ended and waited for, as Node waits for its child.
async fn stop_schedulers(scheduler: &Option<Arc<Scheduler>>, reminders: &Option<Arc<ReminderScheduler>>) {
    let stop_scheduler = async {
        if let Some(scheduler) = scheduler {
            scheduler.stop().await;
        }
    };
    let stop_reminders = async {
        if let Some(reminders) = reminders {
            reminders.stop().await;
        }
    };
    tokio::join!(stop_scheduler, stop_reminders);
}

/// Resolves on Ctrl-C, on SIGTERM, or when `trigger` resolves (production passes a
/// future that never resolves; the tests drive shutdown through it).
async fn shutdown_signal(trigger: impl Future<Output = ()>) {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!("cannot listen for Ctrl-C: {e}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(e) => {
                warn!("cannot listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
        () = trigger => {}
    }
}

/// The address of the interface the default route uses (`getLocalIP` in index.js
/// returns the first non-internal IPv4 address). A UDP socket connected to a public
/// address sends nothing; only the local address the OS picks for it is read.
fn local_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

/// The start lines of `app.listen`: the local URL, the LAN URL when listening on all
/// interfaces, and the debug notice.
fn print_start_lines(host: &str, port: u16, debug: bool) {
    println!("\n🚀 Server started:");
    println!("   http://localhost:{port}");
    if host == "0.0.0.0" || host == "::" {
        match local_ip() {
            Some(ip) => println!("   http://{ip}:{port}"),
            None => println!("   http://IP not found:{port}"),
        }
    }
    if debug {
        println!("\n🔧 DEBUG MODE ENABLED");
    }
}

#[tokio::main]
async fn main() {
    std::process::exit(run().await)
}

async fn run() -> i32 {
    let config = bootstrap::init();
    let host = listen_host(&config);
    let port = config.port;
    let debug = config.debug;

    let state = match bootstrap::state_from_env(config).await {
        Ok(state) => state,
        Err(e) => {
            eprintln!("❌ Server start failed: {e}");
            return 1;
        }
    };
    let app = create_app(state.clone(), AppOptions::from_config(&state.config));

    let listener = match TcpListener::bind((host.as_str(), port)).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("❌ Cannot listen on {host}:{port}: {e}");
            return 1;
        }
    };
    // Port 0 asks the OS for a free port; print the one that is used.
    let port = listener.local_addr().map_or(port, |addr| addr.port());
    print_start_lines(&host, port, debug);

    let (scheduler, reminders) = build_schedulers(&state);
    start_schedulers(&scheduler, &reminders);

    let served = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal(std::future::pending::<()>()))
        .await;

    stop_schedulers(&scheduler, &reminders).await;
    match served {
        Ok(()) => 0,
        Err(e) => {
            error!("server stopped with an error: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use lepsi_rozvrh_server::config::Config;
    use lepsi_rozvrh_server::state::TestState;
    use std::collections::HashMap;
    use std::time::Duration;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().expect("valid RFC 3339 instant")
    }

    fn state_with(vars: &[(&str, &str)], now: &str) -> TestState {
        let config = Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>());
        TestState::new(config, at(now))
    }

    /// Thursday 2026-12-17 09:00 Prague.
    const SCHOOL_DAY: &str = "2026-12-17T08:00:00Z";
    /// Saturday 2026-12-19 12:00 Prague.
    const SATURDAY: &str = "2026-12-19T11:00:00Z";

    /// Runs recorded in `runs/`.
    fn runs(ts: &TestState) -> Vec<Value> {
        ts.store
            .dump()
            .into_iter()
            .filter(|(path, _)| path.starts_with("runs/"))
            .map(|(_, data)| data)
            .collect()
    }

    #[test]
    fn schedulers_are_built_only_when_enabled() {
        let enabled = state_with(&[("RUN_SCHEDULER", "1")], SCHOOL_DAY);
        let (scheduler, reminders) = build_schedulers(&enabled.state);
        assert!(scheduler.is_some());
        assert!(reminders.is_some(), "reminders run with the scheduler by default");

        let no_reminders = state_with(&[("RUN_SCHEDULER", "1"), ("RUN_REMINDERS", "0")], SCHOOL_DAY);
        let (scheduler, reminders) = build_schedulers(&no_reminders.state);
        assert!(scheduler.is_some());
        assert!(reminders.is_none());

        for vars in [
            vec![],
            vec![("RUN_SCHEDULER", "0")],
            vec![("RUN_SCHEDULER", "true")],
            vec![("RUN_SCHEDULER", "1"), ("VERCEL", "1")],
        ] {
            let ts = state_with(&vars, SCHOOL_DAY);
            let (scheduler, reminders) = build_schedulers(&ts.state);
            assert!(scheduler.is_none() && reminders.is_none(), "{vars:?}");
        }
    }

    #[tokio::test]
    async fn notifications_job_with_nothing_pending_is_ok_and_recorded() {
        let ts = state_with(&[], SCHOOL_DAY);
        let job = NotificationsJob { state: ts.state.clone() };
        assert_eq!(job.run().await, Ok(()));

        let records = runs(&ts);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["job"], "notify");
        assert_eq!(records[0]["trigger"], "cron");
        assert_eq!(records[0]["status"], "ok");
        assert_eq!(records[0]["counts"], json!({ "processed": 0, "sent": 0 }));
    }

    #[tokio::test]
    async fn reminders_job_on_a_weekend_is_ok_and_recorded() {
        let ts = state_with(&[], SATURDAY);
        let job = RemindersJob { state: ts.state.clone() };
        assert_eq!(job.run().await, Ok(()));

        let records = runs(&ts);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["job"], "reminders");
        assert_eq!(records[0]["status"], "ok");
        assert_eq!(records[0]["counts"]["reason"], "weekend");
    }

    #[tokio::test]
    async fn prefetch_job_without_credentials_ends_like_the_script() {
        // run-prefetch.js exits 0 for login_failed: the notifications still run after it.
        let ts = state_with(&[], SCHOOL_DAY);
        let job = PrefetchJob { state: ts.state.clone() };
        assert_eq!(job.run().await, Ok(()));

        let records = runs(&ts);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["job"], "prefetch");
        assert_eq!(records[0]["trigger"], "cron");
        assert_eq!(records[0]["status"], "login_failed");
    }

    #[test]
    fn reminder_counts_carry_the_reason_only_when_there_is_one() {
        assert_eq!(
            reminder_counts(&json!({ "sent": 2, "users": 1, "skipped": 0, "failed": 0, "lessons": [1] })),
            json!({ "sent": 2, "users": 1, "skipped": 0, "failed": 0 })
        );
        assert_eq!(
            reminder_counts(&json!({ "sent": 0, "reason": "disabled" })),
            json!({ "sent": 0, "users": 0, "skipped": 0, "failed": 0, "reason": "disabled" })
        );
    }

    #[tokio::test]
    async fn shutdown_resolves_when_its_trigger_fires() {
        let (fire, trigger) = tokio::sync::oneshot::channel::<()>();
        let shutdown = shutdown_signal(async {
            let _ = trigger.await;
        });
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = fire.send(());
        });
        tokio::time::timeout(Duration::from_secs(5), shutdown)
            .await
            .expect("shutdown must resolve once its trigger fires");
    }

    #[tokio::test]
    async fn shutdown_waits_while_the_trigger_is_pending() {
        let shutdown = shutdown_signal(std::future::pending::<()>());
        let waited = tokio::time::timeout(Duration::from_millis(100), shutdown).await;
        assert!(waited.is_err(), "no signal and no trigger: keep serving");
    }

    #[tokio::test]
    async fn stopping_without_schedulers_returns_at_once() {
        let (scheduler, reminders) = (None, None);
        tokio::time::timeout(Duration::from_secs(5), stop_schedulers(&scheduler, &reminders))
            .await
            .expect("nothing to wait for");
    }

    #[tokio::test]
    async fn stopping_the_schedulers_ends_their_timers() {
        let ts = state_with(&[("RUN_SCHEDULER", "1")], SCHOOL_DAY);
        let (scheduler, reminders) = build_schedulers(&ts.state);
        start_schedulers(&scheduler, &reminders);
        tokio::time::timeout(Duration::from_secs(5), stop_schedulers(&scheduler, &reminders))
            .await
            .expect("stop must not wait for the next slot");
        assert!(scheduler.as_ref().is_some_and(|s| !s.is_running()));
        assert!(reminders.as_ref().is_some_and(|r| !r.is_running()));
    }
}

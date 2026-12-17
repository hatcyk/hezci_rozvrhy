//! Port of `backend/scheduler.js`: the built-in scheduler (RUN_SCHEDULER=1).
//!
//! The Node version spawns `scripts/run-prefetch.js` and `scripts/process-notifications.js`
//! as child processes; here the work is behind the `Job` trait, so the scheduling logic
//! runs in-process. Times are Europe/Prague wall-clock times (`timezone_manager`), the
//! timetable is the same as `deploy/hestia/crontab.hestia`.

use crate::config::Config;
use crate::error::AppResult;
use crate::ports::Clock;
use crate::timezone_manager::{format_prague_time, get_prague_time, get_prague_utc_offset_hours};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Timelike, Utc};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

/// Name of the prefetch script in the log lines (`run-prefetch.js`).
pub const PREFETCH_SCRIPT: &str = "run-prefetch.js";
/// Name of the notifications script in the log lines (`process-notifications.js`).
pub const NOTIFICATIONS_SCRIPT: &str = "process-notifications.js";
/// Name of the reminder script in the log lines (`send-lesson-reminders.js`).
pub const REMINDER_SCRIPT: &str = "send-lesson-reminders.js";

/// Limit of one prefetch / notifications run.
pub const PREFETCH_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Limit of one reminder run.
pub const REMINDER_TIMEOUT: Duration = Duration::from_secs(50);

/// A unit of scheduled work (the Node child process of one script).
#[async_trait]
pub trait Job: Send + Sync {
    /// `Err` carries the failure text that is logged.
    async fn run(&self) -> Result<(), String>;
}

/// Next minute boundary strictly after the instant.
fn next_minute(instant: DateTime<Utc>) -> DateTime<Utc> {
    let at_secs = (instant.timestamp().div_euclid(60) + 1) * 60;
    DateTime::<Utc>::from_timestamp(at_secs, 0).unwrap_or(instant)
}

/// Time left until `at`, zero if it has already passed.
fn until(at: DateTime<Utc>, now: DateTime<Utc>) -> Duration {
    (at - now).to_std().unwrap_or(Duration::ZERO)
}

/// Does the crontab fire at this instant? Weekdays 6:00-17:59 every 15 minutes;
/// otherwise at :07 of every hour (weekends and nights).
pub fn is_due(instant: DateTime<Utc>) -> bool {
    let local = get_prague_time(instant);
    let (hour, minute) = (local.hour(), local.minute());
    let school_day = local.weekday().number_from_monday() <= 5;
    if school_day && (6..=17).contains(&hour) {
        return minute % 15 == 0;
    }
    minute == 7
}

/// The second pass through a repeated wall-clock hour after the autumn switch
/// (02:xx CET after 02:xx CEST): cron runs such a job once, so it is skipped.
fn is_repeated_hour(instant: DateTime<Utc>) -> bool {
    let earlier = instant - ChronoDuration::minutes(60);
    let same_wall_clock = format_prague_time(earlier, "yyyy-MM-dd HH:mm") == format_prague_time(instant, "yyyy-MM-dd HH:mm");
    same_wall_clock && get_prague_utc_offset_hours(earlier) != get_prague_utc_offset_hours(instant)
}

/// The first run time strictly after `from`, in whole minutes.
/// Walks minute by minute, so the spring gap is skipped and the autumn repeat is
/// handled by `is_repeated_hour`; the longest gap is about one hour.
pub fn next_run(from: DateTime<Utc>) -> AppResult<DateTime<Utc>> {
    const MAX_MINUTES: i64 = 8 * 24 * 60; // a week is always enough
    let mut at = next_minute(from);
    for _ in 0..MAX_MINUTES {
        if is_due(at) && !is_repeated_hour(at) {
            return Ok(at);
        }
        at += ChronoDuration::minutes(1);
    }
    Err(anyhow::anyhow!("nextRun: no run found within a week").into())
}

/// Which timer loop of a scheduler is armed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Armed {
    active: bool,
    /// Counts the loops ever armed, so a loop that missed a stop + start sees it is stale.
    generation: u64,
}

/// The one timer loop a scheduler may have.
///
/// Deliberate improvement over Node: there a second `start()` arms a second timer and
/// every slot runs twice. Here a second `start()` while a loop is armed does nothing;
/// after `stop()` a new `start()` arms a fresh loop, and the old one (still sleeping)
/// ends at its next wake-up because its generation is no longer the armed one.
struct TimerSlot {
    state: watch::Sender<Armed>,
}

impl TimerSlot {
    fn new() -> Self {
        Self { state: watch::channel(Armed::default()).0 }
    }

    /// Arms a new loop and returns its generation; None when one is armed already.
    fn arm(&self) -> Option<u64> {
        let mut armed = None;
        self.state.send_if_modified(|state| {
            if state.active {
                return false;
            }
            state.active = true;
            state.generation += 1;
            armed = Some(state.generation);
            true
        });
        armed
    }

    fn disarm(&self) {
        self.state.send_if_modified(|state| std::mem::replace(&mut state.active, false));
    }

    fn is_armed(&self, generation: u64) -> bool {
        let state = *self.state.borrow();
        state.active && state.generation == generation
    }

    /// Resolves once the loop of `generation` is no longer the armed one.
    async fn disarmed(&self, generation: u64) {
        let mut state = self.state.subscribe();
        // The sender lives as long as `self`, so the wait cannot fail.
        let _ = state.wait_for(|s| !s.active || s.generation != generation).await;
    }
}

/// A task that has nothing to do: what a second `start()` returns.
fn finished_task() -> JoinHandle<()> {
    tokio::spawn(async {})
}

/// Enabled by RUN_SCHEDULER=1, never on Vercel (its functions do not live long enough).
/// `Config::run_scheduler` already applies both rules.
pub fn is_scheduler_enabled(config: &Config) -> bool {
    config.run_scheduler
}

/// Lesson reminders are due every minute on weekdays 7:00-17:59 Prague time
/// (deploy/hestia/crontab.hestia: "* 7-17 * * 1-5").
pub fn is_reminder_due(instant: DateTime<Utc>) -> bool {
    let local = get_prague_time(instant);
    local.weekday().number_from_monday() <= 5 && (7..=17).contains(&local.hour())
}

/// Reminders run with the scheduler unless RUN_REMINDERS=0 (e.g. an external cron sends them).
pub fn are_reminders_enabled(config: &Config) -> bool {
    is_scheduler_enabled(config) && config.run_reminders
}

/// The built-in scheduler: one cycle at a time (prefetch, then notifications only after
/// a successful prefetch), each job limited by `timeout`, all lines logged with `[plánovač]`.
pub struct Scheduler {
    prefetch: Arc<dyn Job>,
    notifications: Arc<dyn Job>,
    clock: Arc<dyn Clock>,
    timeout: Duration,
    /// Held while a cycle runs; `try_lock` is the running guard, `stop` waits on it.
    run_lock: Mutex<()>,
    /// true: the running job is dropped.
    stop_tx: watch::Sender<bool>,
    /// Set by `stop_within`: no cycle and no further job of a cycle starts.
    draining: AtomicBool,
    timer: TimerSlot,
}

impl Scheduler {
    pub fn new(prefetch: Arc<dyn Job>, notifications: Arc<dyn Job>, clock: Arc<dyn Clock>) -> Self {
        Self {
            prefetch,
            notifications,
            clock,
            timeout: PREFETCH_TIMEOUT,
            run_lock: Mutex::new(()),
            stop_tx: watch::channel(false).0,
            draining: AtomicBool::new(false),
            timer: TimerSlot::new(),
        }
    }

    /// Overrides the per-job limit (the default is `PREFETCH_TIMEOUT`).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Arms the timer loop and returns its task. Call `stop` to end it.
    /// A second call while the loop is armed is a no-op and returns a finished task
    /// (deliberate: Node would arm a second timer and run every slot twice).
    pub fn start(self: Arc<Self>) -> JoinHandle<()> {
        let Some(generation) = self.timer.arm() else {
            return finished_task();
        };
        self.stop_tx.send_replace(false);
        self.draining.store(false, Ordering::SeqCst);
        tokio::spawn(self.timer_loop(generation))
    }

    /// Cancels the timer, ends a running cycle (its job is dropped) and waits until it is gone.
    pub async fn stop(&self) {
        self.stop_within(Duration::ZERO).await;
    }

    /// Shutdown: cancels the timer, starts no further cycle or job, gives a running job up to
    /// `grace` to finish, then drops it (at its next await: a Firestore write is one request,
    /// sent whole or not at all) and waits until it is gone. Node sends SIGTERM to the child,
    /// which has no handler and dies at once, then SIGKILL; the grace only lets a job that is
    /// about to end write its results (timetables, the run record) instead of losing them.
    pub async fn stop_within(&self, grace: Duration) {
        self.timer.disarm();
        self.draining.store(true, Ordering::SeqCst);
        if timeout(grace, self.run_lock.lock()).await.is_err() {
            info!("[plánovač] zastavuji, ukončuji běžící sběr");
        }
        self.stop_tx.send_replace(true);
        let _finished = self.run_lock.lock().await;
    }

    /// True while a cycle is running.
    pub fn is_running(&self) -> bool {
        self.run_lock.try_lock().is_err()
    }

    /// Runs one cycle: prefetch, then notifications if the prefetch succeeded.
    /// A cycle that finds another one running only logs and returns.
    pub async fn run_cycle(&self) {
        let Ok(_guard) = self.run_lock.try_lock() else {
            info!("[plánovač] předchozí běh ještě neskončil, přeskakuji");
            return;
        };
        if self.is_stopped() {
            return;
        }
        info!("[plánovač] spouštím sběr z Bakalářů");
        let prefetched = self.run_job(PREFETCH_SCRIPT, self.prefetch.as_ref()).await;
        if prefetched && !self.is_stopped() {
            self.run_job(NOTIFICATIONS_SCRIPT, self.notifications.as_ref()).await;
        } else if !prefetched {
            warn!("[plánovač] sběr nebyl úspěšný, notifikace se nespouštějí");
        }
    }

    fn is_stopped(&self) -> bool {
        *self.stop_tx.borrow() || self.draining.load(Ordering::SeqCst)
    }

    /// Runs one job under the timeout and the stop signal; true only on success.
    async fn run_job(&self, name: &str, job: &dyn Job) -> bool {
        let mut stop = self.stop_tx.subscribe();
        tokio::select! {
            outcome = timeout(self.timeout, job.run()) => match outcome {
                Ok(Ok(())) => {
                    info!("[plánovač] {name} skončil (kód 0)");
                    true
                }
                Ok(Err(error)) => {
                    warn!("[plánovač] {name} skončil (kód 1): {error}");
                    false
                }
                Err(_) => {
                    warn!("[plánovač] {name} běží déle než {} min, ukončuji", self.timeout.as_secs() / 60);
                    false
                }
            },
            _ = stop.wait_for(|stopped| *stopped) => {
                warn!("[plánovač] {name} skončil (zastaven)");
                false
            }
        }
    }

    async fn timer_loop(self: Arc<Self>, generation: u64) {
        loop {
            let at = match next_run(self.clock.now()) {
                Ok(at) => at,
                Err(error) => {
                    warn!("[plánovač] chyba běhu: {error}");
                    return;
                }
            };
            info!("[plánovač] další běh v {} (pražský čas)", format_prague_time(at, "yyyy-MM-dd HH:mm"));
            // A timer that fires before its slot (clock granularity) only waits again;
            // running there would start the same slot twice.
            loop {
                tokio::select! {
                    _ = sleep(until(at, self.clock.now())) => {}
                    _ = self.timer.disarmed(generation) => return,
                }
                if self.clock.now() >= at {
                    break;
                }
            }
            if !self.timer.is_armed(generation) {
                return;
            }
            // Detached, as in Node: the next slot is armed while this cycle runs.
            let scheduler = Arc::clone(&self);
            tokio::spawn(async move { scheduler.run_cycle().await });
        }
    }
}

/// Minute tick for `send-lesson-reminders`, next to the prefetch scheduler.
/// One run at a time; only failures and timeouts are logged (a line per minute would flood the log).
/// A reminder is claimed in Firestore before it is sent, so an external cron running as well
/// does not send it twice.
pub struct ReminderScheduler {
    job: Arc<dyn Job>,
    clock: Arc<dyn Clock>,
    timeout: Duration,
    run_lock: Mutex<()>,
    stop_tx: watch::Sender<bool>,
    /// Set by `stop_within`: no further run starts.
    draining: AtomicBool,
    timer: TimerSlot,
}

impl ReminderScheduler {
    pub fn new(job: Arc<dyn Job>, clock: Arc<dyn Clock>) -> Self {
        Self {
            job,
            clock,
            timeout: REMINDER_TIMEOUT,
            run_lock: Mutex::new(()),
            stop_tx: watch::channel(false).0,
            draining: AtomicBool::new(false),
            timer: TimerSlot::new(),
        }
    }

    /// Overrides the run limit (the default is `REMINDER_TIMEOUT`).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Arms the minute tick and returns its task. Call `stop` to end it.
    /// A second call while the tick is armed is a no-op and returns a finished task
    /// (deliberate: Node would arm a second interval and run every minute twice).
    pub fn start(self: Arc<Self>) -> JoinHandle<()> {
        let Some(generation) = self.timer.arm() else {
            return finished_task();
        };
        self.stop_tx.send_replace(false);
        self.draining.store(false, Ordering::SeqCst);
        tokio::spawn(self.tick_loop(generation))
    }

    /// Ends the tick and a running reminder run (its job is dropped) and waits until it is gone.
    pub async fn stop(&self) {
        self.stop_within(Duration::ZERO).await;
    }

    /// Shutdown: ends the tick, starts no further run, gives a running one up to `grace` to
    /// finish (a reminder is claimed before it is sent, so a run cut between the claim and the
    /// send loses that reminder), then drops it and waits until it is gone.
    pub async fn stop_within(&self, grace: Duration) {
        self.timer.disarm();
        self.draining.store(true, Ordering::SeqCst);
        let _ = timeout(grace, self.run_lock.lock()).await;
        self.stop_tx.send_replace(true);
        let _finished = self.run_lock.lock().await;
    }

    /// True while a reminder run is in progress.
    pub fn is_running(&self) -> bool {
        self.run_lock.try_lock().is_err()
    }

    /// One reminder run; skipped while the previous one is still running.
    pub async fn run_once(&self) {
        let Ok(_guard) = self.run_lock.try_lock() else {
            return; // previous minute still running
        };
        if self.draining.load(Ordering::SeqCst) || *self.stop_tx.borrow() {
            return;
        }
        let mut stop = self.stop_tx.subscribe();
        tokio::select! {
            outcome = timeout(self.timeout, self.job.run()) => match outcome {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!("[plánovač] {REMINDER_SCRIPT} selhal: {error}"),
                Err(_) => warn!("[plánovač] {REMINDER_SCRIPT} běží déle než {} s, ukončuji", self.timeout.as_secs()),
            },
            _ = stop.wait_for(|stopped| *stopped) => {}
        }
    }

    async fn tick_loop(self: Arc<Self>, generation: u64) {
        loop {
            let at = next_minute(self.clock.now());
            loop {
                tokio::select! {
                    _ = sleep(until(at, self.clock.now())) => {}
                    _ = self.timer.disarmed(generation) => return,
                }
                if self.clock.now() >= at {
                    break;
                }
            }
            if !self.timer.is_armed(generation) {
                return;
            }
            if is_reminder_due(at) {
                let scheduler = Arc::clone(&self);
                tokio::spawn(async move { scheduler.run_once().await });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;
    use tokio::sync::Notify;

    fn at(iso: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(iso).unwrap().with_timezone(&Utc)
    }

    fn config(pairs: &[(&str, &str)]) -> Config {
        Config::from_map(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>())
    }

    /// Clock that starts at `base` and moves with real time (tokio's pause is not enabled here).
    struct ShiftedClock {
        base: DateTime<Utc>,
        origin: Instant,
    }
    impl ShiftedClock {
        fn new(base: DateTime<Utc>) -> Arc<Self> {
            Arc::new(Self { base, origin: Instant::now() })
        }
    }
    impl Clock for ShiftedClock {
        fn now(&self) -> DateTime<Utc> {
            self.base + ChronoDuration::from_std(self.origin.elapsed()).unwrap()
        }
    }

    /// Fake job: counts runs, then succeeds, fails, hangs or waits for a gate.
    #[derive(Default)]
    struct FakeJob {
        calls: AtomicUsize,
        /// runs that got to their end (not dropped)
        finished: AtomicUsize,
        fail: Option<String>,
        hang: bool,
        gate: Option<Arc<Notify>>,
    }
    #[async_trait]
    impl Job for FakeJob {
        async fn run(&self) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            if self.hang {
                std::future::pending::<()>().await;
            }
            self.finished.fetch_add(1, Ordering::SeqCst);
            match &self.fail {
                Some(message) => Err(message.clone()),
                None => Ok(()),
            }
        }
    }

    fn calls(job: &FakeJob) -> usize {
        job.calls.load(Ordering::SeqCst)
    }

    async fn eventually(mut condition: impl FnMut() -> bool) {
        for _ in 0..300 {
            if condition() {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached in time");
    }

    fn scheduler_with(prefetch: Arc<FakeJob>, notifications: Arc<FakeJob>, base: DateTime<Utc>) -> Scheduler {
        Scheduler::new(prefetch, notifications, ShiftedClock::new(base))
    }

    #[test]
    fn is_due_school_day_every_15_minutes() {
        // Thu 3. 12. 2026: 6:00 CET = 5:00 UTC
        assert!(is_due(at("2026-12-03T05:00:00Z")));
        assert!(is_due(at("2026-12-03T05:15:00Z")));
        assert!(!is_due(at("2026-12-03T05:07:00Z")));
        assert!(is_due(at("2026-12-03T16:45:00Z"))); // 17:45 CET
        assert!(!is_due(at("2026-12-03T16:59:00Z"))); // 17:59 CET
    }

    #[test]
    fn is_due_outside_school_hours_at_07() {
        assert!(is_due(at("2026-12-03T04:07:00Z"))); // 5:07 CET
        assert!(!is_due(at("2026-12-03T04:00:00Z")));
        assert!(is_due(at("2026-12-05T09:07:00Z"))); // Saturday 10:07 CET
        assert!(!is_due(at("2026-12-05T09:15:00Z")));
    }

    #[test]
    fn next_run_after_1759_is_1807() {
        // Čtvrtek 3. 12. 2026, 17:59 CET = 16:59 UTC
        assert_eq!(next_run(at("2026-12-03T16:59:00Z")).unwrap(), at("2026-12-03T17:07:00Z"));
    }

    #[test]
    fn next_run_school_day_every_15_minutes_between_6_and_1759() {
        // 6:00 CET = 5:00 UTC; after 6:00 comes 6:15, before 6:00 the 6:00 run
        assert_eq!(next_run(at("2026-12-03T04:50:00Z")).unwrap(), at("2026-12-03T05:00:00Z"));
        assert_eq!(next_run(at("2026-12-03T05:00:00Z")).unwrap(), at("2026-12-03T05:15:00Z"));
        assert_eq!(next_run(at("2026-12-03T15:45:00Z")).unwrap(), at("2026-12-03T16:00:00Z"));
    }

    #[test]
    fn next_run_rounds_a_started_second_up_to_the_next_minute() {
        assert_eq!(next_run(at("2026-12-03T05:00:30Z")).unwrap(), at("2026-12-03T05:15:00Z"));
    }

    #[test]
    fn next_run_at_night_and_morning_only_at_07_past() {
        // 5:07 CET -> 6:00 (first run of the 15-minute timetable)
        assert_eq!(next_run(at("2026-12-03T04:07:00Z")).unwrap(), at("2026-12-03T05:00:00Z"));
        // 23:07 CET -> 0:07 CET of the next day
        assert_eq!(next_run(at("2026-12-03T22:07:00Z")).unwrap(), at("2026-12-03T23:07:00Z"));
    }

    #[test]
    fn next_run_friday_night_goes_to_saturday_07() {
        // Friday 4. 12. 2026, 23:30 CET = 22:30 UTC -> Saturday 0:07 CET
        assert_eq!(next_run(at("2026-12-04T22:30:00Z")).unwrap(), at("2026-12-04T23:07:00Z"));
    }

    #[test]
    fn next_run_weekend_runs_every_hour_at_07() {
        // Saturday 5. 12. 2026, 10:07 CET = 9:07 UTC -> 11:07 CET
        assert_eq!(next_run(at("2026-12-05T09:07:00Z")).unwrap(), at("2026-12-05T10:07:00Z"));
        // Saturday 6:00 CET: no run at :00, the next one is 7 minutes past
        assert_eq!(next_run(at("2026-12-05T05:00:00Z")).unwrap(), at("2026-12-05T05:07:00Z"));
    }

    #[test]
    fn next_run_skips_the_spring_gap() {
        // 28. 3. 2027, 2:00 -> 3:00 CEST: 1:59 CET = 0:59 UTC; the 2:07 run does not exist,
        // the next is 3:07 CEST = 1:07 UTC
        assert_eq!(next_run(at("2027-03-28T00:59:00Z")).unwrap(), at("2027-03-28T01:07:00Z"));
    }

    #[test]
    fn next_run_runs_the_autumn_repeated_hour_once() {
        // 31. 10. 2027, 3:00 CEST -> 2:00 CET: the first 2:07 (CEST) runs, the repeated one does not
        assert_eq!(next_run(at("2027-10-31T00:00:00Z")).unwrap(), at("2027-10-31T00:07:00Z"));
        assert_eq!(next_run(at("2027-10-31T00:07:00Z")).unwrap(), at("2027-10-31T02:07:00Z"));
        assert_eq!(next_run(at("2027-10-31T00:30:00Z")).unwrap(), at("2027-10-31T02:07:00Z"));
    }

    #[test]
    fn next_run_is_strictly_later_than_input() {
        let from = at("2026-12-03T16:07:00Z");
        assert!(next_run(from).unwrap() > from);
    }

    #[test]
    fn scheduler_enabled_only_with_run_scheduler_1_and_not_on_vercel() {
        assert!(is_scheduler_enabled(&config(&[("RUN_SCHEDULER", "1")])));
        assert!(!is_scheduler_enabled(&config(&[])));
        assert!(!is_scheduler_enabled(&config(&[("RUN_SCHEDULER", "0")])));
        assert!(!is_scheduler_enabled(&config(&[("RUN_SCHEDULER", "true")])));
        assert!(!is_scheduler_enabled(&config(&[("RUN_SCHEDULER", "1"), ("VERCEL", "1")])));
        assert!(!is_scheduler_enabled(&config(&[("RUN_SCHEDULER", "1"), ("VERCEL", "true")])));
    }

    #[test]
    fn reminder_due_weekdays_0700_to_1759_prague() {
        assert!(is_reminder_due(at("2026-12-17T06:00:00Z"))); // Thu 7:00 CET
        assert!(is_reminder_due(at("2026-12-17T16:59:00Z"))); // Thu 17:59 CET
        assert!(!is_reminder_due(at("2026-12-17T05:59:00Z"))); // Thu 6:59 CET
        assert!(!is_reminder_due(at("2026-12-17T17:00:00Z"))); // Thu 18:00 CET
        assert!(!is_reminder_due(at("2026-12-19T09:00:00Z"))); // Saturday
        assert!(is_reminder_due(at("2026-06-17T05:00:00Z"))); // summer time: 7:00 CEST
    }

    #[test]
    fn reminders_enabled_with_scheduler_unless_run_reminders_0() {
        assert!(are_reminders_enabled(&config(&[("RUN_SCHEDULER", "1")])));
        assert!(!are_reminders_enabled(&config(&[("RUN_SCHEDULER", "1"), ("RUN_REMINDERS", "0")])));
        assert!(!are_reminders_enabled(&config(&[])));
        assert!(!are_reminders_enabled(&config(&[("RUN_SCHEDULER", "1"), ("VERCEL", "1")])));
    }

    #[tokio::test]
    async fn notifications_run_only_after_a_successful_prefetch() {
        let prefetch = Arc::new(FakeJob::default());
        let notifications = Arc::new(FakeJob::default());
        let s = scheduler_with(prefetch.clone(), notifications.clone(), at("2026-12-03T16:59:00Z"));
        s.run_cycle().await;
        assert_eq!((calls(&prefetch), calls(&notifications)), (1, 1));

        let failing = Arc::new(FakeJob { fail: Some("boom".into()), ..Default::default() });
        let after_failure = Arc::new(FakeJob::default());
        let s = scheduler_with(failing.clone(), after_failure.clone(), at("2026-12-03T16:59:00Z"));
        s.run_cycle().await;
        assert_eq!(calls(&failing), 1);
        assert_eq!(calls(&after_failure), 0, "after a failed prefetch no notifications");
    }

    #[tokio::test]
    async fn running_guard_skips_an_overlapping_cycle() {
        let gate = Arc::new(Notify::new());
        let prefetch = Arc::new(FakeJob { gate: Some(gate.clone()), ..Default::default() });
        let notifications = Arc::new(FakeJob::default());
        let s = Arc::new(scheduler_with(prefetch.clone(), notifications.clone(), at("2026-12-03T16:59:00Z")));

        let first = tokio::spawn({
            let s = s.clone();
            async move { s.run_cycle().await }
        });
        eventually(|| prefetch.calls.load(Ordering::SeqCst) == 1).await;
        assert!(s.is_running());

        s.run_cycle().await; // returns at once, the prefetch is not started again
        assert_eq!(calls(&prefetch), 1);

        gate.notify_one();
        first.await.unwrap();
        assert!(!s.is_running());
        assert_eq!(calls(&notifications), 1);
    }

    #[tokio::test]
    async fn hung_job_is_cut_off_by_the_timeout() {
        let prefetch = Arc::new(FakeJob { hang: true, ..Default::default() });
        let notifications = Arc::new(FakeJob::default());
        let s = scheduler_with(prefetch.clone(), notifications.clone(), at("2026-12-03T16:59:00Z"))
            .with_timeout(Duration::from_millis(50));
        tokio::time::timeout(Duration::from_secs(5), s.run_cycle()).await.expect("cycle must end after the timeout");
        assert_eq!(calls(&prefetch), 1);
        assert_eq!(calls(&notifications), 0);
        assert!(!s.is_running());
    }

    #[tokio::test]
    async fn stop_ends_a_running_cycle_and_waits_for_it() {
        let gate = Arc::new(Notify::new());
        let prefetch = Arc::new(FakeJob { gate: Some(gate), ..Default::default() });
        let notifications = Arc::new(FakeJob::default());
        let s = Arc::new(scheduler_with(prefetch.clone(), notifications.clone(), at("2026-12-03T16:59:00Z")));

        let cycle = tokio::spawn({
            let s = s.clone();
            async move { s.run_cycle().await }
        });
        eventually(|| prefetch.calls.load(Ordering::SeqCst) == 1).await;

        tokio::time::timeout(Duration::from_secs(5), s.stop()).await.expect("stop must end the cycle");
        cycle.await.unwrap();
        assert!(!s.is_running());
        assert_eq!(calls(&notifications), 0, "nothing after stop");
    }

    #[tokio::test]
    async fn shutdown_lets_a_job_finish_within_the_grace_and_starts_nothing_after_it() {
        let gate = Arc::new(Notify::new());
        let prefetch = Arc::new(FakeJob { gate: Some(gate.clone()), ..Default::default() });
        let notifications = Arc::new(FakeJob::default());
        let s = Arc::new(scheduler_with(prefetch.clone(), notifications.clone(), at("2026-12-03T16:59:00Z")));
        let cycle = tokio::spawn({
            let s = s.clone();
            async move { s.run_cycle().await }
        });
        eventually(|| calls(&prefetch) == 1).await;
        let stopping = tokio::spawn({
            let s = s.clone();
            async move { s.stop_within(Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!stopping.is_finished(), "waits for the running job");
        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(5), stopping).await.expect("stop ends").unwrap();
        cycle.await.unwrap();
        assert_eq!(prefetch.finished.load(Ordering::SeqCst), 1, "the job wrote its results");
        assert_eq!(calls(&notifications), 0, "no further job during shutdown");
        s.run_cycle().await;
        assert_eq!(calls(&prefetch), 1, "no cycle after stop");
    }

    #[tokio::test]
    async fn shutdown_drops_a_job_that_outlives_the_grace() {
        let prefetch = Arc::new(FakeJob { hang: true, ..Default::default() });
        let notifications = Arc::new(FakeJob::default());
        let s = Arc::new(scheduler_with(prefetch.clone(), notifications.clone(), at("2026-12-03T16:59:00Z")));
        let cycle = tokio::spawn({
            let s = s.clone();
            async move { s.run_cycle().await }
        });
        eventually(|| calls(&prefetch) == 1).await;
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(5), s.stop_within(Duration::from_millis(100))).await.expect("stop ends");
        assert!(started.elapsed() >= Duration::from_millis(100), "the grace was given");
        cycle.await.unwrap();
        assert!(!s.is_running());
        assert_eq!(prefetch.finished.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reminder_shutdown_waits_for_the_run_within_the_grace() {
        let gate = Arc::new(Notify::new());
        let job = Arc::new(FakeJob { gate: Some(gate.clone()), ..Default::default() });
        let r = Arc::new(ReminderScheduler::new(job.clone(), ShiftedClock::new(at("2026-12-03T08:00:00Z"))));
        let run = tokio::spawn({
            let r = r.clone();
            async move { r.run_once().await }
        });
        eventually(|| calls(&job) == 1).await;
        let stopping = tokio::spawn({
            let r = r.clone();
            async move { r.stop_within(Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        gate.notify_one();
        tokio::time::timeout(Duration::from_secs(5), stopping).await.expect("stop ends").unwrap();
        run.await.unwrap();
        assert_eq!(job.finished.load(Ordering::SeqCst), 1);
        r.run_once().await;
        assert_eq!(calls(&job), 1, "no run after stop");
        // and a hung run is dropped after the grace
        let hung = Arc::new(FakeJob { hang: true, ..Default::default() });
        let r = Arc::new(ReminderScheduler::new(hung.clone(), ShiftedClock::new(at("2026-12-03T08:00:00Z"))));
        let run = tokio::spawn({
            let r = r.clone();
            async move { r.run_once().await }
        });
        eventually(|| calls(&hung) == 1).await;
        tokio::time::timeout(Duration::from_secs(5), r.stop_within(Duration::from_millis(50))).await.expect("stop ends");
        run.await.unwrap();
    }

    #[tokio::test]
    async fn nothing_runs_after_stop() {
        let prefetch = Arc::new(FakeJob::default());
        let notifications = Arc::new(FakeJob::default());
        let s = Arc::new(scheduler_with(prefetch.clone(), notifications.clone(), at("2026-12-03T16:59:00Z")));
        let handle = s.clone().start();
        s.stop().await;
        handle.await.unwrap();
        s.run_cycle().await;
        assert_eq!(calls(&prefetch), 0);
        assert_eq!(calls(&notifications), 0);
    }

    #[tokio::test]
    async fn timer_runs_the_cycle_at_the_slot() {
        // 10:14:59.9 CET (Thu): the next slot is 10:15:00, a tenth of a second away
        let prefetch = Arc::new(FakeJob::default());
        let notifications = Arc::new(FakeJob::default());
        let s = Arc::new(scheduler_with(prefetch.clone(), notifications.clone(), at("2026-12-03T09:14:59.900Z")));
        let handle = s.clone().start();
        eventually(|| calls(&notifications) == 1).await;
        assert_eq!(calls(&prefetch), 1);
        s.stop().await;
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn stop_without_a_running_cycle_returns_at_once() {
        let s = Arc::new(scheduler_with(Arc::new(FakeJob::default()), Arc::new(FakeJob::default()), at("2026-12-03T16:59:00Z")));
        let handle = s.clone().start();
        tokio::time::timeout(Duration::from_secs(5), s.stop()).await.expect("stop must not wait for the 18:07 slot");
        handle.await.unwrap();
    }

    fn reminder_scheduler(job: Arc<FakeJob>, base: DateTime<Utc>) -> ReminderScheduler {
        ReminderScheduler::new(job, ShiftedClock::new(base))
    }

    #[tokio::test]
    async fn reminder_tick_runs_the_job_in_school_hours() {
        // Thu 17. 12. 2026, 9:00:59.9 CET: the next minute boundary is 9:01:00
        let job = Arc::new(FakeJob::default());
        let s = Arc::new(reminder_scheduler(job.clone(), at("2026-12-17T08:00:59.900Z")));
        let handle = s.clone().start();
        eventually(|| calls(&job) == 1).await;
        s.stop().await;
        handle.await.unwrap();
        assert!(!s.is_running());
    }

    #[tokio::test]
    async fn reminders_do_not_run_outside_school_hours() {
        // Saturday 19. 12. 2026, 9:00:59.9 CET
        let job = Arc::new(FakeJob::default());
        let s = Arc::new(reminder_scheduler(job.clone(), at("2026-12-19T08:00:59.900Z")));
        let handle = s.clone().start();
        sleep(Duration::from_millis(300)).await;
        s.stop().await;
        handle.await.unwrap();
        assert_eq!(calls(&job), 0);
    }

    #[tokio::test]
    async fn reminder_run_is_skipped_while_the_previous_one_runs() {
        let gate = Arc::new(Notify::new());
        let job = Arc::new(FakeJob { gate: Some(gate.clone()), ..Default::default() });
        let s = Arc::new(reminder_scheduler(job.clone(), at("2026-12-17T08:00:59.900Z")));
        let first = tokio::spawn({
            let s = s.clone();
            async move { s.run_once().await }
        });
        eventually(|| calls(&job) == 1).await;
        s.run_once().await;
        assert_eq!(calls(&job), 1, "previous minute still running");
        gate.notify_one();
        first.await.unwrap();
    }

    #[tokio::test]
    async fn reminder_run_is_cut_off_by_the_timeout_and_failures_do_not_panic() {
        let hung = Arc::new(FakeJob { hang: true, ..Default::default() });
        let s = reminder_scheduler(hung.clone(), at("2026-12-17T08:00:59.900Z")).with_timeout(Duration::from_millis(50));
        tokio::time::timeout(Duration::from_secs(5), s.run_once()).await.expect("run must end after the timeout");
        assert!(!s.is_running());

        let failing = Arc::new(FakeJob { fail: Some("boom".into()), ..Default::default() });
        let s = reminder_scheduler(failing.clone(), at("2026-12-17T08:00:59.900Z"));
        s.run_once().await;
        assert_eq!(calls(&failing), 1);
    }
}

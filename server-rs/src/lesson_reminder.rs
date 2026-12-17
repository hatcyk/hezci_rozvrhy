//! Port of `backend/lesson-reminder.js`: "next lesson" push reminders.
//!
//! Sends a reminder a few minutes before a lesson starts to every user who has
//! lesson reminders switched on, from the timetable of today (Prague time).
//! Each reminder is claimed once through the notification tracker, so parallel
//! or repeated runs of the same window never send it twice.
//!
//! The current time always comes from `AppState::clock`. Lessons are kept as
//! `serde_json::Value` (the stored snapshots may lack fields that the typed
//! `Lesson` requires), and the JS checks (`===`, truthiness) are mirrored on them.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, SecondsFormat, Utc};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde_json::{json, Map, Value};
use tokio::sync::OnceCell;
use tracing::{error, info, warn};

use crate::bakalari_parser::{js_number_to_string, matches_group_filters};
use crate::error::{AppError, AppResult};
use crate::fcm::{
    ensure_watch_index_migrated, notification_key, prune_invalid_tokens, send_notification_to_tokens,
    take_unsent_tokens, Notification,
};
use crate::notification_tracker::{claim_reminder, finish_reminder, ReminderOutcome};
use crate::ports::Clock;
use crate::schedule_calculator::{
    calculate_notification_windows, find_lessons_to_notify, get_notification_config, int_from_env,
    LessonTime as ScheduleLessonTime, LessonWindow,
};
use crate::state::AppState;
use crate::store::{Doc, Op, Query, Store};
use crate::timezone_manager::{get_prague_time_info, is_weekend};

// Re-exported like the JS module exports `lessonTimes` and `getPragueTime`.
pub use crate::lesson_times::LESSON_TIMES;
pub use crate::timezone_manager::get_prague_time;

/// Subject name -> abbreviation (from `/public/js/constants.js`, key ones).
const SUBJECT_ABBREVIATIONS: &[(&str, &str)] = &[
    ("Informační a komunikační technologie", "IKT"),
    ("Programové vybavení", "PV"),
    ("Databázové systémy", "DBS"),
    ("Programování", "PRG"),
    ("Hardware", "HW"),
    ("Operační systémy", "OS"),
    ("Kybernetická bezpečnost", "KBS"),
    ("Datové sítě", "DTS"),
    ("Počítačové sítě a síťová zařízení", "PSZ"),
    ("Grafická tvorba", "GTV"),
    ("CAD systémy", "CAD"),
    ("Webové aplikace", "WA"),
    ("Mobilní aplikace", "MA"),
    ("Telekomunikace a sítě", "TKS"),
    ("Elektrická měření", "EM"),
    ("Elektronika", "ELN"),
    ("Elektrotechnika", "ELT"),
    ("Základy elektrotechniky", "ZEL"),
    ("Automatizace", "AUT"),
    ("Mikroprocesorová technika", "MPT"),
    ("Digitální technika", "DT"),
    ("Číslicová technika", "ČT"),
    ("Tělesná výchova", "TV"),
    ("Matematika", "MAT"),
    ("Anglický jazyk", "AJ"),
    ("Německý jazyk", "NJ"),
    ("Český jazyk a literatura", "ČJ"),
    ("Občanská nauka", "OBN"),
    ("Základy práva", "ZP"),
    ("Dějepis", "DEJ"),
    ("Fyzika", "FYZ"),
    ("Chemie", "CHE"),
    ("Biologie", "BIO"),
    ("Biologie, ekologie a chemie", "BECH"),
    ("Ekologie a chemie", "ECH"),
    ("Ekologie", "EKOL"),
    ("Zeměpis", "ZEM"),
    ("Virtualizace", "VIR"),
    ("Webdesign", "WD"),
    ("Třídnická hodina", "TH"),
    ("Ekonomika", "EKO"),
    ("Ekonomika a finance", "EF"),
    ("Ekonomika dopravy", "ED"),
    ("Účetnictví", "ÚČE"),
    ("Účetnictví na počítači", "ÚNP"),
    ("Daně", "DAN"),
    ("Obchodní psychologie", "OP"),
    ("Praxe", "PRX"),
    ("Učební praxe", "UP"),
    ("Technické kreslení", "TK"),
    ("Technická dokumentace", "TD"),
    ("Technologie", "TCH"),
    ("Strojnictví", "STR"),
    ("Konstruování", "KON"),
    ("Logistika", "LOG"),
    ("Logistika a zasilatelství", "LZ"),
    ("Doprava a přeprava", "DP"),
    ("Dopravní zeměpis", "DZ"),
    ("Dopravní telematika", "DTel"),
    ("Dějiny dopravy", "DD"),
    ("Moderní trendy v dopravě", "MTD"),
    ("Městská a regionální hromadná doprava", "MRHD"),
    ("Zabezpečovací systémy", "ZS"),
    ("Úvod do automatizace", "ÚA"),
    ("Bezpečnost v digitálním prostředí", "BDP"),
    ("Konverzace v anglickém jazyce", "Konv. AJ"),
    ("Seminář z matematiky", "Sem. MAT"),
    ("Seminář z fyziky", "Sem. FYZ"),
    ("Seminář k profilové maturitě", "Sem. PM"),
    ("Seminář k maturitní zkoušce", "Sem. MZ"),
    ("Projektování", "PRJ"),
    ("Maturitní projekt", "MP"),
    ("Sociální a profesní komunikace", "SPK"),
];

/// Capital letters of the Czech alphabet that the abbreviation regex accepts.
const CZECH_CAPITALS: &str = "ÁČĎÉĚÍŇÓŘŠŤÚŮÝŽ";

/// Default for `LESSON_REMINDER_CONCURRENCY`.
const DEFAULT_CONCURRENCY: i64 = 10;

/// A user with at least one lesson reminder switched on and at least one device token.
#[derive(Debug, Clone, PartialEq)]
pub struct ReminderUser {
    pub user_id: String,
    pub tokens: Vec<String>,
    /// Entries of `preferences.watchedTimetables`, as stored.
    pub watched_timetables: Vec<Value>,
}

/// Lessons of one timetable snapshot (`timetables/{Type}_{id}_Actual`).
#[derive(Debug, Clone)]
struct TimetableSnapshot {
    lessons: Vec<Value>,
    days_off: Value,
}

impl TimetableSnapshot {
    fn empty() -> Self {
        Self { lessons: Vec::new(), days_off: json!([]) }
    }
}

/// Snapshots read during one run, shared by the users processed in parallel: a
/// timetable watched by many users is read from Firestore once.
#[derive(Debug, Default)]
pub struct TimetableCache {
    entries: Mutex<HashMap<String, Arc<OnceCell<TimetableSnapshot>>>>,
}

impl TimetableCache {
    async fn snapshot(&self, store: &dyn Store, doc_key: &str, watched: &Value) -> TimetableSnapshot {
        let cell = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            entries.entry(doc_key.to_string()).or_default().clone()
        };
        cell.get_or_init(|| load_timetable_snapshot(store, doc_key, watched)).await.clone()
    }
}

/// A lesson of one user in one hour slot, with the watched timetable it came from.
#[derive(Debug, Clone)]
struct SlotLesson {
    lesson: Value,
    source: Value,
}

/// A reminder ready to be claimed and sent to the user's devices.
#[derive(Debug, Clone)]
struct Reminder {
    user_id: String,
    tokens: Vec<String>,
    lesson: Value,
    /// `{type}_{id}` of the watched timetable the lesson came from.
    watch_key: String,
    notification: Notification,
    /// Token + message dedup key of this hour: `{watch_key}|{hour}|{notification_key}`.
    message_key: String,
}

#[derive(Debug, Default)]
struct Counters {
    sent: AtomicUsize,
    users: AtomicUsize,
    skipped: AtomicUsize,
    failed: AtomicUsize,
}

/// Everything one run of the reminders shares between its steps.
struct RunContext<'a> {
    state: &'a AppState,
    dry_run: bool,
    /// Prague date `YYYY-MM-DD` and time `HH:mm:ss` of the run.
    date: &'a str,
    formatted_time: &'a str,
    /// 0 = Monday ... 4 = Friday.
    day_index: i64,
    cache: TimetableCache,
    counters: Counters,
}

// ───────────────────────────────────────────────────────────────────────────
// JS helpers
// ───────────────────────────────────────────────────────────────────────────

/// JS truthiness of an optional JSON value.
fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// JS `String(value)` of a JSON value.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), js_number_to_string),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// JS template literal of an optional value (`undefined` prints as "undefined").
fn js_text(value: Option<&Value>) -> String {
    value.map_or_else(|| "undefined".to_string(), js_string)
}

/// `value || fallback` for a text field.
fn js_or(value: Option<&Value>, fallback: &str) -> String {
    if js_truthy(value) {
        value.map_or_else(|| fallback.to_string(), js_string)
    } else {
        fallback.to_string()
    }
}

/// `value === n` for a number field.
fn js_num_eq(value: Option<&Value>, n: i64) -> bool {
    value.and_then(Value::as_f64) == Some(n as f64)
}

/// ISO 8601 with milliseconds and `Z`, like JS `Date.prototype.toISOString`.
fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The watched timetable as `{type}_{id}` (the first two parts of its document key).
fn watch_key(watched: &Value) -> String {
    format!("{}_{}", js_text(watched.get("type")), js_text(watched.get("id")))
}

// ───────────────────────────────────────────────────────────────────────────
// Pure helpers
// ───────────────────────────────────────────────────────────────────────────

/// Run `worker` over `items` with at most `limit` in flight; results keep the
/// order of `items`. Users used to be processed one by one; with tens of users
/// the HTTP run took longer than cron-job.org's 30 s timeout.
pub async fn map_with_concurrency<'a, T, R, F, Fut>(items: &'a [T], limit: usize, worker: F) -> Vec<R>
where
    F: Fn(&'a T, usize) -> Fut,
    Fut: Future<Output = R>,
{
    // A hand-written pool instead of `stream::iter(..).map(..).buffered(..)`: with the
    // stream combinators rustc cannot prove the future `Send` (the closure is "not general
    // enough"), and the job has to run under `tokio::spawn`.
    let limit = limit.max(1);
    let mut results: Vec<Option<R>> = Vec::with_capacity(items.len());
    results.resize_with(items.len(), || None);
    let mut in_flight = FuturesUnordered::new();
    let mut next = 0;
    loop {
        while next < items.len() && in_flight.len() < limit {
            let index = next;
            let work = worker(&items[index], index);
            in_flight.push(async move { (index, work.await) });
            next += 1;
        }
        match in_flight.next().await {
            Some((index, value)) => results[index] = Some(value),
            None => break,
        }
    }
    results.into_iter().flatten().collect()
}

/// Is `day_index` (on `today_date`, `YYYY-MM-DD`) a day off in a snapshot's `daysOff`
/// (`{day, date, name}` entries written by prefetch)? An entry with a date only
/// counts on that date, so last week's holiday in a not-yet-switched "Actual"
/// snapshot does not silence this week's lessons.
pub fn is_day_off(days_off: &Value, day_index: i64, today_date: Option<&str>) -> bool {
    let Some(entries) = days_off.as_array() else {
        return false;
    };
    entries.iter().any(|entry| {
        js_truthy(Some(entry))
            && js_num_eq(entry.get("day"), day_index)
            && (!js_truthy(entry.get("date"))
                || today_date.is_none_or(str::is_empty)
                || entry.get("date").and_then(Value::as_str) == today_date)
    })
}

/// Lifetime of an undelivered reminder: until two minutes into the lesson, at least a minute.
pub fn reminder_ttl_seconds(minutes_until_lesson: Option<i64>) -> i64 {
    let minutes = minutes_until_lesson.unwrap_or(0);
    minutes.saturating_add(2).saturating_mul(60).max(60)
}

/// Czech plural form of "minute" for the count (`minut`, `minuta`, `minuty`).
fn czech_minute_plural(minutes: i64) -> &'static str {
    match minutes {
        1 => "minuta",
        2..=4 => "minuty",
        _ => "minut",
    }
}

/// Subject abbreviation: a table entry, else the capital letters of a long name,
/// else the first 18 characters and `...`.
fn abbreviate_subject(subject: &str) -> String {
    if subject.is_empty() {
        return String::new();
    }
    if let Some((_, abbreviation)) = SUBJECT_ABBREVIATIONS.iter().find(|(name, _)| *name == subject) {
        return (*abbreviation).to_string();
    }
    // JS string lengths and substrings count UTF-16 code units.
    let units: Vec<u16> = subject.encode_utf16().collect();
    if units.len() > 20 {
        let capitals: String = subject
            .chars()
            .filter(|c| c.is_ascii_uppercase() || CZECH_CAPITALS.contains(*c))
            .collect();
        if capitals.chars().count() > 1 {
            return capitals;
        }
        return format!("{}...", String::from_utf16_lossy(&units[..18]));
    }
    subject.to_string()
}

/// Title and body of the reminder, and its data payload.
fn format_lesson_notification(clock: &dyn Clock, lesson: &Value, start_time: &str, minutes_until_lesson: i64) -> Notification {
    let subject = if js_truthy(lesson.get("subject")) {
        lesson.get("subject").map(js_string).unwrap_or_default()
    } else {
        String::new()
    };
    let subject_abbr = abbreviate_subject(&subject);
    let room = js_or(lesson.get("room"), "?");
    let teacher = js_or(lesson.get("teacher"), "?");

    let time_text = if minutes_until_lesson <= 0 {
        "Právě začíná".to_string()
    } else {
        format!("Za {minutes_until_lesson} {}", czech_minute_plural(minutes_until_lesson))
    };

    let title = format!("{time_text}: {subject_abbr}");
    let body = format!("{room} • {subject_abbr} • {teacher}");

    // Raw values as the JS payload had them: a missing or null field is left out.
    let mut data = std::collections::BTreeMap::new();
    data.insert("type".to_string(), "lesson_reminder".to_string());
    for key in ["subject", "teacher"] {
        if let Some(value) = lesson.get(key).filter(|v| !v.is_null()) {
            data.insert(key.to_string(), js_string(value));
        }
    }
    data.insert("room".to_string(), room);
    data.insert("startTime".to_string(), start_time.to_string());
    data.insert("minutesUntilLesson".to_string(), minutes_until_lesson.to_string());
    data.insert("timestamp".to_string(), iso(clock.now()));

    Notification { title, body, data, icon: String::new() }
}

/// Lessons of the given hour slot (`lesson.hour === hour`).
fn find_lessons_in_slot(lessons: Vec<Value>, hour: i64) -> Vec<Value> {
    lessons.into_iter().filter(|lesson| js_num_eq(lesson.get("hour"), hour)).collect()
}

/// `watchedTimetable.type === 'Class'`.
fn is_class_timetable(watched: &Value) -> bool {
    watched.get("type").and_then(Value::as_str) == Some("Class")
}

/// Group filters of a watched timetable: `groupFilters`, else the older single `groupFilter`.
fn group_filters_of(watched: &Value) -> Vec<String> {
    let filters = watched.get("groupFilters");
    if js_truthy(filters) {
        filters
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    } else if js_truthy(watched.get("groupFilter")) {
        watched.get("groupFilter").map(|f| vec![js_string(f)]).unwrap_or_default()
    } else {
        Vec::new()
    }
}

/// Is at least one lesson reminder switched on for this watched timetable?
fn has_reminders_enabled(watched: &Value) -> bool {
    let reminders = watched.get("notificationTypes").and_then(|n| n.get("reminders"));
    ["next_lesson_room", "next_lesson_teacher", "next_lesson_subject"]
        .iter()
        .any(|key| js_truthy(reminders.and_then(|r| r.get(key))))
}

// ───────────────────────────────────────────────────────────────────────────
// Store access
// ───────────────────────────────────────────────────────────────────────────

/// Users with reminders on and a device token. Indexed query first, a full scan
/// when it fails; the flags are checked again here either way.
async fn get_users_with_lesson_reminders(state: &AppState) -> AppResult<Vec<ReminderUser>> {
    let store = state.store.as_ref();
    let clock = state.clock.as_ref();
    let result: AppResult<Vec<ReminderUser>> = async {
        ensure_watch_index_migrated(store, clock).await;

        let docs = match store.list("users", Query::new().filter("hasReminders", Op::Eq, json!(true))).await {
            Ok(docs) => docs,
            Err(e) => {
                warn!("hasReminders query failed, falling back to full scan: {e}");
                store.list("users", Query::new()).await?
            }
        };
        Ok(docs.iter().filter_map(reminder_user).collect())
    }
    .await;
    if let Err(e) = &result {
        error!("❌ [ERROR] Failed to get users with lesson reminders: {e}");
    }
    result
}

/// The user document as a `ReminderUser`, or `None` when it has no reminder to send.
fn reminder_user(doc: &Doc) -> Option<ReminderUser> {
    let watched_timetables: Vec<Value> = doc
        .data
        .get("preferences")
        .and_then(|p| p.get("watchedTimetables"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !watched_timetables.iter().any(has_reminders_enabled) {
        return None;
    }
    let tokens: Vec<String> = doc
        .data
        .get("tokens")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|t| t.as_str().map(str::to_string))
        .collect();
    if tokens.is_empty() {
        return None;
    }
    Some(ReminderUser { user_id: doc.id.clone(), tokens, watched_timetables })
}

/// Reads `timetables/{doc_key}`; a missing or unreadable snapshot has no lessons.
async fn load_timetable_snapshot(store: &dyn Store, doc_key: &str, watched: &Value) -> TimetableSnapshot {
    match store.get_doc(&format!("timetables/{doc_key}")).await {
        Ok(None) => TimetableSnapshot::empty(),
        Ok(Some(doc)) => TimetableSnapshot {
            lessons: doc.data.get("data").and_then(Value::as_array).cloned().unwrap_or_default(),
            days_off: doc.data.get("daysOff").cloned().unwrap_or_else(|| json!([])),
        },
        Err(e) => {
            error!(
                "❌ Failed to get timetable for {}/{}: {e}",
                js_text(watched.get("type")),
                js_text(watched.get("id"))
            );
            TimetableSnapshot::empty()
        }
    }
}

/// Today's lessons of a watched timetable ([] on a day off).
pub async fn get_todays_timetable_for_user(
    store: &dyn Store,
    watched: &Value,
    today_index: i64,
    cache: Option<&TimetableCache>,
    today_date: Option<&str>,
) -> Vec<Value> {
    // Document key: Type_Id_Actual (use Actual for current schedule).
    let doc_key = format!("{}_Actual", watch_key(watched));
    let snapshot = match cache {
        Some(cache) => cache.snapshot(store, &doc_key, watched).await,
        None => load_timetable_snapshot(store, &doc_key, watched).await,
    };
    // Holidays / "ředitelské volno": no reminders, whatever lessons the snapshot still holds.
    if is_day_off(&snapshot.days_off, today_index, today_date) {
        return Vec::new();
    }
    snapshot
        .lessons
        .into_iter()
        .filter(|lesson| js_num_eq(lesson.get("day"), today_index))
        .collect()
}

/// Lessons of one user in one hour slot, across the watched timetables that have
/// reminders switched on (a room watched only for its changes used to remind about
/// other classes' lessons in it), after removing cancelled lessons, other groups and
/// girls' PE. Class timetables come first: the caller sends the first lesson found,
/// and the user's own class is the one the reminder should be about.
async fn find_user_lessons_in_slot(
    store: &dyn Store,
    user: &ReminderUser,
    day_index: i64,
    hour: i64,
    cache: &TimetableCache,
    today_date: &str,
) -> AppResult<Vec<SlotLesson>> {
    let with_reminders: Vec<&Value> = user.watched_timetables.iter().filter(|t| has_reminders_enabled(t)).collect();
    let ordered: Vec<&Value> = with_reminders
        .iter()
        .filter(|t| is_class_timetable(t))
        .chain(with_reminders.iter().filter(|t| !is_class_timetable(t)))
        .copied()
        .collect();

    let mut found = Vec::new();
    for watched in ordered {
        let todays = get_todays_timetable_for_user(store, watched, day_index, Some(cache), Some(today_date)).await;
        // Lessons carry their date since S2. When the stored "Actual" week is not this week
        // yet (prefetch late on a Monday morning), day index 0 would otherwise remind about
        // last Monday's lessons. Lessons without a date keep the day-index behaviour.
        let lessons_in_slot = find_lessons_in_slot(todays, hour).into_iter().filter(|lesson| {
            // `!todayDate || lesson.date == null || lesson.date === todayDate`
            let date = lesson.get("date");
            today_date.is_empty() || date.is_none_or(Value::is_null) || date.and_then(Value::as_str) == Some(today_date)
        });

        // Removed lessons and lessons without a subject are dropped.
        let mut valid = Vec::new();
        for lesson in lessons_in_slot {
            if lesson.get("type").and_then(Value::as_str) == Some("removed") {
                continue;
            }
            let subject = lesson.get("subject");
            if !js_truthy(subject) {
                continue;
            }
            let Some(text) = subject.and_then(Value::as_str) else {
                // Node: `lesson.subject.trim is not a function` fails the whole user.
                return Err(AppError::Other(anyhow::anyhow!("lesson.subject.trim is not a function")));
            };
            if text.trim().is_empty() {
                continue;
            }
            valid.push(lesson);
        }

        // Whole-class lessons always pass; group lessons must match the user's group filters.
        // Girls' PE is filtered out as well.
        let group_filters = group_filters_of(watched);
        for lesson in valid {
            let group = lesson.get("group").and_then(Value::as_str);
            if !matches_group_filters(group, &group_filters) {
                continue;
            }
            let subject = lesson.get("subject").and_then(Value::as_str).unwrap_or_default();
            if subject.to_lowercase().contains("dívčí tělocvik") {
                continue;
            }
            found.push(SlotLesson { lesson, source: (*watched).clone() });
        }
    }
    Ok(found)
}

// ───────────────────────────────────────────────────────────────────────────
// Sending
// ───────────────────────────────────────────────────────────────────────────

/// The reminder of this user for the hour (the first lesson found), if any.
async fn find_reminder(ctx: &RunContext<'_>, window: &LessonWindow, user: &ReminderUser) -> Option<Reminder> {
    let lessons = match find_user_lessons_in_slot(
        ctx.state.store.as_ref(),
        user,
        ctx.day_index,
        window.hour,
        &ctx.cache,
        ctx.date,
    )
    .await
    {
        Ok(lessons) => lessons,
        Err(e) => {
            error!("❌ [ERROR] Failed to send reminder to user {}: {e}", user.user_id);
            return None;
        }
    };
    // Send the notification for the first lesson (if several, they are usually the same subject).
    let first = lessons.into_iter().next()?;
    let notification = format_lesson_notification(
        ctx.state.clock.as_ref(),
        &first.lesson,
        &window.lesson_start_formatted,
        window.minutes_until_lesson,
    );
    let watch_key = watch_key(&first.source);
    let message_key = format!("{watch_key}|{}|{}", window.hour, notification_key(&notification));
    Some(Reminder {
        user_id: user.user_id.clone(),
        tokens: user.tokens.clone(),
        lesson: first.lesson,
        watch_key,
        notification,
        message_key,
    })
}

/// Claims the reminder, sends it and records the outcome. Counts into the run's counters.
async fn deliver(ctx: &RunContext<'_>, window: &LessonWindow, reminder: &Reminder) {
    let counters = &ctx.counters;
    if ctx.dry_run {
        info!("🔍 [DRY RUN] Would send to user {}: {}", reminder.user_id, reminder.notification.title);
        counters.sent.fetch_add(1, Ordering::Relaxed);
        counters.users.fetch_add(1, Ordering::Relaxed);
        return;
    }

    let state = ctx.state;
    let store = state.store.as_ref();
    let clock = state.clock.as_ref();

    // Claim first (atomic create), send only if this run won it. The timetable lookup
    // came before, from the in-run cache, so users without a lesson cost no write.
    let mut lesson_details = Map::new();
    if let Some(subject) = reminder.lesson.get("subject") {
        lesson_details.insert("subject".to_string(), subject.clone());
    }
    for key in ["room", "teacher"] {
        if let Some(value) = reminder.lesson.get(key) {
            lesson_details.insert(key.to_string(), value.clone());
        }
    }
    let details = json!({
        "lessonStartTime": window.lesson_start_formatted,
        "timetableId": format!("{}_Actual", reminder.watch_key),
        "lessonDetails": lesson_details,
        "cronExecutionTime": iso(clock.now()),
        "pragueTime": ctx.formatted_time,
    });
    let claimed = claim_reminder(store, clock, &reminder.user_id, ctx.date, window.hour, details).await;
    if !claimed {
        counters.skipped.fetch_add(1, Ordering::Relaxed);
        return;
    }

    // "Za 5 minut" is worthless once the lesson has begun: a phone that was offline must
    // not get it hours later.
    let ttl = reminder_ttl_seconds(Some(window.minutes_until_lesson));
    let result = send_notification_to_tokens(
        state.messaging.as_ref(),
        &reminder.tokens,
        &reminder.notification,
        Some(ttl),
    )
    .await;
    let success = result.success_count;
    counters.sent.fetch_add(success, Ordering::Relaxed);
    counters.users.fetch_add(1, Ordering::Relaxed);
    info!(
        "📨 [SEND] User {}: {} ({}/{})",
        reminder.user_id,
        reminder.notification.title,
        success,
        reminder.tokens.len()
    );

    // Drop any tokens FCM reported as permanently invalid, then record the outcome.
    prune_invalid_tokens(store, &reminder.user_id, &reminder.tokens, &result).await;
    let outcome = ReminderOutcome {
        status: Some(if success > 0 { "sent" } else { "failed" }.to_string()),
        success_count: i64::try_from(success).ok(),
        error: None,
    };
    finish_reminder(store, clock, &reminder.user_id, ctx.date, window.hour, &outcome).await;
}

/// The schedule of `schedule_calculator` built from the bell schedule table.
fn schedule_lesson_times() -> Vec<ScheduleLessonTime> {
    LESSON_TIMES
        .iter()
        .map(|t| ScheduleLessonTime {
            hour: i64::from(t.hour),
            start: [i64::from(t.start[0]), i64::from(t.start[1])],
            label: t.label.to_string(),
        })
        .collect()
}

/// Main entry point: sends the reminders of the lesson windows that are open now.
pub async fn send_lesson_reminders(state: &AppState) -> AppResult<Value> {
    send_lesson_reminders_with_options(state, false).await
}

/// `sendLessonReminders({ dryRun })`: with `dry_run` nothing is claimed or sent.
pub async fn send_lesson_reminders_with_options(state: &AppState, dry_run: bool) -> AppResult<Value> {
    let result = run(state, dry_run).await;
    if let Err(e) = &result {
        error!("❌ [ERROR] Failed to send lesson reminders: {e}");
    }
    result
}

async fn run(state: &AppState, dry_run: bool) -> AppResult<Value> {
    // The flag used to be read into the config and then ignored.
    let notification_config = get_notification_config(&state.config);
    if !notification_config.enabled {
        info!("⏭️  Lesson reminders disabled (LESSON_REMINDER_ENABLED)");
        return Ok(json!({ "sent": 0, "reason": "disabled" }));
    }

    // 1. Prague time and basic conditions.
    let clock = state.clock.as_ref();
    let started = clock.now();
    let time_info = get_prague_time_info(started);

    info!("\n⏰ [INIT] Starting lesson reminder check");
    info!(
        "   Prague time: {} (UTC+{}, DST: {})",
        time_info.formatted, time_info.utc_offset, time_info.is_dst
    );
    info!("   Day index: {} (0 = Monday, -1 = weekend)", time_info.day_index);

    if is_weekend(started) {
        info!("⏭️  Weekend - no lessons");
        return Ok(json!({ "sent": 0, "reason": "weekend" }));
    }

    // 2. Notification windows of all lessons.
    let lesson_times = schedule_lesson_times();
    let windows = calculate_notification_windows(
        &state.config,
        i64::from(time_info.time_in_minutes),
        &lesson_times,
        Some(&notification_config),
    );
    let lessons_to_notify = find_lessons_to_notify(&windows);

    info!("\n📅 [SCHEDULE] Calculated {} lesson windows", windows.len());
    info!("   Lessons in notification window: {}", lessons_to_notify.len());

    if lessons_to_notify.is_empty() {
        // Log the next upcoming lesson for debugging.
        if let Some(next) = windows.iter().find(|w| w.minutes_until_lesson > 0) {
            info!(
                "   Next lesson: Hour {} at {} (in {} min)",
                next.hour, next.lesson_start_formatted, next.minutes_until_lesson
            );
            info!("   Notification window: {} - {}", next.window_start_formatted, next.window_end_formatted);
        }
        return Ok(json!({ "sent": 0, "reason": "no_lessons_in_window" }));
    }

    // 3. Users with lesson reminders enabled.
    let users = get_users_with_lesson_reminders(state).await?;
    if users.is_empty() {
        info!("\n⏭️  No users with lesson reminders enabled");
        return Ok(json!({ "sent": 0, "reason": "no_users" }));
    }
    info!("\n👥 [USERS] Found {} users with lesson reminders enabled", users.len());

    // 4. For each lesson window, send the reminders to the users.
    let concurrency = usize::try_from(int_from_env(&state.config, "LESSON_REMINDER_CONCURRENCY", DEFAULT_CONCURRENCY).max(1))
        .unwrap_or(1);
    let ctx = RunContext {
        state,
        dry_run,
        date: &time_info.formatted_date,
        formatted_time: &time_info.formatted_time,
        day_index: i64::from(time_info.day_index),
        cache: TimetableCache::default(),
        counters: Counters::default(),
    };

    for window in &lessons_to_notify {
        info!("\n📚 [LESSON] Processing hour {} ({})", window.hour, window.label);

        // Every user's reminder first, then the device tokens in the order of the users:
        // a device whose token is in two user documents gets the same reminder once, from
        // the same document in every run of the window; its claim then stops the repeats.
        let ctx_ref = &ctx;
        let found = map_with_concurrency(&users, concurrency, move |user, _| find_reminder(ctx_ref, window, user)).await;

        let mut sent_messages = HashSet::new();
        let recipients: Vec<Reminder> = found
            .into_iter()
            .flatten()
            .filter_map(|mut reminder| {
                let fresh = take_unsent_tokens(&reminder.tokens, &mut sent_messages, &reminder.message_key);
                if fresh.is_empty() {
                    return None;
                }
                reminder.tokens = fresh;
                Some(reminder)
            })
            .collect();

        map_with_concurrency(&recipients, concurrency, move |reminder, _| deliver(ctx_ref, window, reminder)).await;
    }

    // 5. Summary.
    let duration_ms = (clock.now() - started).num_milliseconds();
    let hours: Vec<i64> = lessons_to_notify.iter().map(|w| w.hour).collect();
    let counters = &ctx.counters;
    let sent = counters.sent.load(Ordering::Relaxed);
    let users_count = counters.users.load(Ordering::Relaxed);
    let skipped = counters.skipped.load(Ordering::Relaxed);
    let failed = counters.failed.load(Ordering::Relaxed);
    let hours_text = hours.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
    info!(
        "\n✅ [DONE] sent {sent}, users {users_count}, skipped {skipped}, failed {failed}, hours {hours_text}, {duration_ms}ms\n"
    );

    Ok(json!({
        "sent": sent,
        "users": users_count,
        "skipped": skipped,
        "failed": failed,
        "lessons": hours,
        "durationMs": duration_ms,
        "dryRun": dry_run,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::TestState;
    use std::time::Duration;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().expect("valid RFC 3339 instant")
    }

    /// Test state with the watch-index migration already marked as done.
    async fn new_state(now: &str, vars: &[(&str, &str)]) -> TestState {
        let config = Config::from_map(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect());
        let ts = TestState::new(config, at(now));
        seed(&ts, "system/migrations", json!({ "watchIndexV2": true })).await;
        ts
    }

    async fn seed(ts: &TestState, path: &str, value: Value) {
        ts.store.set(path, value).await.expect("seed document");
    }

    async fn doc(ts: &TestState, path: &str) -> Option<Value> {
        ts.store.get(path).await.expect("read document")
    }

    fn sent(ts: &TestState) -> Vec<Value> {
        ts.messaging.sent.lock().expect("messages").clone()
    }

    fn sent_to(ts: &TestState, token: &str) -> Vec<Value> {
        sent(ts).into_iter().filter(|m| m["token"] == token).collect()
    }

    fn reminders_on() -> Value {
        json!({ "reminders": { "next_lesson_room": true } })
    }

    fn watching(id: &str, tokens: &[&str], group_filters: Value, reminders: Value) -> Value {
        json!({
            "tokens": tokens,
            "hasReminders": true,
            "watchedKeys": [format!("Class_{id}_Actual")],
            "preferences": { "watchedTimetables": [{
                "type": "Class", "id": id, "scheduleType": "Actual",
                "groupFilters": group_filters, "notificationTypes": reminders,
            }] },
        })
    }

    const USER: &str = "anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f";

    /// Wednesday 2026-11-04 07:56 Prague: hour 1 (8:00) is in its window.
    const WED_0756: &str = "2026-11-04T06:56:00Z";

    async fn seed_zl_timetable(ts: &TestState) {
        seed(ts, "users/anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f", json!({
            "tokens": ["fcm-1"],
            "hasReminders": true,
            "watchedKeys": ["Class_ZL_Actual"],
            "preferences": { "watchedTimetables": [{
                "type": "Class", "id": "ZL", "scheduleType": "Actual", "groupFilters": [],
                "notificationTypes": { "reminders": { "next_lesson_room": true } },
            }] },
        }))
        .await;
        seed(ts, "timetables/Class_ZL_Actual", json!({ "data": [
            { "day": 2, "hour": 1, "subject": "Matematika", "teacher": "J. Novák", "room": "A102", "group": "" },
            { "day": 2, "hour": 2, "subject": "Fyzika", "teacher": "K. Malá", "room": "B1", "group": "", "type": "removed" },
            // Snapshot of the previous week still stored as Actual (S2 date)
            { "day": 2, "hour": 3, "subject": "Chemie", "teacher": "L. Nová", "room": "C3", "group": "", "date": "2026-10-28" },
            { "day": 2, "hour": 4, "subject": "Dějepis", "teacher": "M. Dlouhá", "room": "D4", "group": "", "date": "2026-11-04" },
        ] }))
        .await;
    }

    #[tokio::test]
    async fn disabled_flag_returns_before_reading_anything() {
        let ts = new_state(WED_0756, &[("LESSON_REMINDER_ENABLED", "false")]).await;
        seed_zl_timetable(&ts).await;
        let before = ts.store.dump();
        let result = send_lesson_reminders(&ts.state).await.expect("run");
        assert_eq!(result, json!({ "sent": 0, "reason": "disabled" }));
        assert_eq!(ts.store.dump(), before, "nothing written");
        assert!(sent(&ts).is_empty());
    }

    #[tokio::test]
    async fn weekend_and_empty_windows_return_their_reason() {
        let ts = new_state("2026-11-07T10:00:00Z", &[]).await;
        seed_zl_timetable(&ts).await;
        assert_eq!(send_lesson_reminders(&ts.state).await.expect("run")["reason"], "weekend");

        ts.clock.set(at("2026-11-04T07:00:00Z")); // 8:00 Prague, no window open
        let result = send_lesson_reminders(&ts.state).await.expect("run");
        assert_eq!(result, json!({ "sent": 0, "reason": "no_lessons_in_window" }));
        assert!(sent(&ts).is_empty());
    }

    #[tokio::test]
    async fn two_parallel_runs_send_the_reminder_once() {
        let ts = new_state(WED_0756, &[]).await;
        seed_zl_timetable(&ts).await;

        let (a, b) = tokio::join!(send_lesson_reminders(&ts.state), send_lesson_reminders(&ts.state));
        let (a, b) = (a.expect("run a"), b.expect("run b"));
        assert_eq!(sent(&ts).len(), 1, "FCM called once");
        assert_eq!(a["sent"].as_u64().unwrap_or(0) + b["sent"].as_u64().unwrap_or(0), 1);
        assert_eq!(a["skipped"].as_u64().unwrap_or(0) + b["skipped"].as_u64().unwrap_or(0), 1);
        let message = &sent(&ts)[0];
        assert!(message["data"]["title"].as_str().is_some_and(|t| t.contains("Za 4 minuty: MAT")));
        // Undelivered after the lesson has started -> dropped by the push service.
        assert_eq!(message["webpush"], json!({ "headers": { "TTL": "360", "Urgency": "high" } }));

        let record = doc(&ts, &format!("lesson_notifications_sent/{USER}_2026-11-04_1")).await.expect("claim");
        assert_eq!(record["status"], "sent");
        assert_eq!(record["timetableId"], "Class_ZL_Actual");

        // A minute later, still in the window: nothing new.
        ts.clock.set(at("2026-11-04T06:57:00Z"));
        let later = send_lesson_reminders(&ts.state).await.expect("run");
        assert_eq!(later["sent"], 0);
        assert_eq!(later["skipped"], 1);
        assert_eq!(sent(&ts).len(), 1);

        // Hour 2 is cancelled -> no reminder, no claim.
        ts.clock.set(at("2026-11-04T07:46:00Z"));
        assert_eq!(send_lesson_reminders(&ts.state).await.expect("run")["sent"], 0);
        assert!(doc(&ts, &format!("lesson_notifications_sent/{USER}_2026-11-04_2")).await.is_none());

        // Hour 3 belongs to last week's snapshot -> no reminder.
        ts.clock.set(at("2026-11-04T08:40:00Z"));
        assert_eq!(send_lesson_reminders(&ts.state).await.expect("run")["sent"], 0);

        // Hour 4 is dated today -> reminder.
        ts.clock.set(at("2026-11-04T09:45:00Z"));
        assert_eq!(send_lesson_reminders(&ts.state).await.expect("run")["sent"], 1);
        assert!(sent(&ts)[1]["data"]["title"].as_str().is_some_and(|t| t.contains("DEJ")));
    }

    #[tokio::test]
    async fn dry_run_reports_without_claiming_or_sending() {
        let ts = new_state(WED_0756, &[]).await;
        seed_zl_timetable(&ts).await;
        let result = send_lesson_reminders_with_options(&ts.state, true).await.expect("run");
        assert_eq!(result["sent"], 1);
        assert_eq!(result["dryRun"], true);
        assert!(sent(&ts).is_empty());
        assert!(doc(&ts, &format!("lesson_notifications_sent/{USER}_2026-11-04_1")).await.is_none());
    }

    #[tokio::test]
    async fn one_device_under_two_user_documents_gets_the_reminder_once() {
        let ts = new_state("2026-11-18T06:56:00Z", &[]).await;
        let day = "2026-11-18"; // Wednesday
        let lesson = |subject: &str| json!({ "day": 2, "hour": 1, "subject": subject, "teacher": "J. Novák", "room": "A102", "group": "", "date": day });
        seed(&ts, "timetables/Class_DUP_Actual", json!({ "weekStart": "2026-11-16", "data": [lesson("Matematika")] })).await;
        seed(&ts, "timetables/Class_FREE_Actual", json!({ "weekStart": "2026-11-16", "data": [
            { "day": 2, "hour": 2, "subject": "Fyzika", "teacher": "K. Malá", "room": "B1", "group": "", "date": day },
        ] })).await;
        let no_lesson = "anon-3e0a9f4b-1d4a-4f6e-8c5b-4d5e6f708192";
        let legacy = "anonymous-1733211111111";
        let new = "anon-4f1b0a5c-2e5b-4a7f-9d6c-5e6f708192a3";
        seed(&ts, &format!("users/{no_lesson}"), watching("FREE", &["fcm-dup"], json!([]), reminders_on())).await;
        seed(&ts, &format!("users/{legacy}"), watching("DUP", &["fcm-dup"], json!([]), reminders_on())).await;
        seed(&ts, &format!("users/{new}"), watching("DUP", &["fcm-dup", "fcm-new-own"], json!([]), reminders_on())).await;

        // Hour 1 (8:00), 7:56 and 7:57: three documents hold the device's token.
        send_lesson_reminders(&ts.state).await.expect("run 1");
        ts.clock.set(at("2026-11-18T06:57:00Z"));
        send_lesson_reminders(&ts.state).await.expect("run 2");

        assert_eq!(sent_to(&ts, "fcm-dup").len(), 1, "one reminder, not one per document or per run");
        // Ids are processed in order: the document with the lower id (`anon-4f1b…`) is first.
        assert!(doc(&ts, &format!("lesson_notifications_sent/{new}_{day}_1")).await.is_some(), "claimed by the first document");
        assert!(doc(&ts, &format!("lesson_notifications_sent/{legacy}_{day}_1")).await.is_none());
        assert!(doc(&ts, &format!("lesson_notifications_sent/{no_lesson}_{day}_1")).await.is_none(), "no lesson reserves nothing");
        assert_eq!(sent_to(&ts, "fcm-new-own").len(), 1, "the other device of the document still gets its reminder");
    }

    #[tokio::test]
    async fn same_token_in_two_documents_with_other_reminders_gets_both() {
        let ts = new_state("2026-11-18T06:56:00Z", &[]).await;
        let day = "2026-11-18";
        seed(&ts, "timetables/Class_VIC_Actual", json!({ "weekStart": "2026-11-16", "data": [
            { "day": 2, "hour": 1, "subject": "Matematika", "teacher": "J. Novák", "room": "A102", "group": "", "date": day },
        ] })).await;
        seed(&ts, "timetables/Class_ATT_Actual", json!({ "weekStart": "2026-11-16", "data": [
            { "day": 2, "hour": 1, "subject": "Tělesná výchova", "teacher": "P. Rychlý", "room": "TV1", "group": "", "date": day },
        ] })).await;
        seed(&ts, "users/anon-5a2c1b6d-3f6c-4b8a-ae7d-6f708192a3b4", watching("ATT", &["victim-phone"], json!([]), reminders_on())).await;
        seed(&ts, "users/anon-6b3d2c7e-4a7d-4c9b-bf8e-708192a3b4c5", watching("VIC", &["victim-phone"], json!([]), reminders_on())).await;

        send_lesson_reminders(&ts.state).await.expect("run 1");
        ts.clock.set(at("2026-11-18T06:57:00Z"));
        send_lesson_reminders(&ts.state).await.expect("run 2");

        let mut subjects: Vec<String> = sent_to(&ts, "victim-phone")
            .iter()
            .filter_map(|m| m["data"]["subject"].as_str().map(str::to_string))
            .collect();
        subjects.sort();
        assert_eq!(subjects, vec!["Matematika".to_string(), "Tělesná výchova".to_string()]);
    }

    #[tokio::test]
    async fn user_without_device_token_is_not_read_or_claimed() {
        let ts = new_state("2026-11-18T06:56:00Z", &[]).await;
        seed(&ts, "timetables/Class_TL_Actual", json!({ "weekStart": "2026-11-16", "data": [
            { "day": 2, "hour": 1, "subject": "Matematika", "teacher": "J. Novák", "room": "A102", "group": "", "date": "2026-11-18" },
        ] })).await;
        seed(&ts, "users/anon-7c4e3d8f-5b8e-4dac-80f9-8192a3b4c5d6", json!({
            "tokens": [], "hasReminders": true, "watchedKeys": ["Class_TL_Actual"],
            "preferences": { "watchedTimetables": [{ "type": "Class", "id": "TL", "scheduleType": "Actual", "groupFilters": [],
                "notificationTypes": { "reminders": { "next_lesson_room": true } } }] },
        })).await;
        let before = ts.store.dump();
        let result = send_lesson_reminders(&ts.state).await.expect("run");
        assert_eq!(result, json!({ "sent": 0, "reason": "no_users" }));
        assert_eq!(ts.store.dump(), before, "no claim, no write");
        assert!(sent(&ts).is_empty());
    }

    #[tokio::test]
    async fn map_with_concurrency_keeps_the_limit_and_the_order() {
        let in_flight = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let (in_flight_ref, peak_ref) = (&in_flight, &peak);
        let out = map_with_concurrency(&[5u64, 1, 3, 2, 4], 2, move |&x, _| {
            let (in_flight, peak) = (in_flight_ref, peak_ref);
            async move {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(x * 3)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                x * 10
            }
        })
        .await;
        assert_eq!(out, vec![50, 10, 30, 20, 40]);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        let empty: Vec<u64> = map_with_concurrency(&[] as &[u64], 3, |&x, _| async move { x }).await;
        assert!(empty.is_empty());
    }

    #[test]
    fn reminder_ttl_lasts_until_two_minutes_into_the_lesson() {
        assert_eq!(reminder_ttl_seconds(Some(5)), 420);
        assert_eq!(reminder_ttl_seconds(Some(1)), 180);
        assert_eq!(reminder_ttl_seconds(Some(-3)), 60);
        assert_eq!(reminder_ttl_seconds(None), 120);
    }

    #[test]
    fn day_off_counts_only_on_its_own_date() {
        let off = json!([{ "day": 3, "date": "2026-11-05", "name": "ředitelské volno" }]);
        assert!(is_day_off(&off, 3, Some("2026-11-05")));
        assert!(!is_day_off(&off, 3, Some("2026-11-12")), "last week's holiday in a stale snapshot");
        assert!(!is_day_off(&off, 2, Some("2026-11-04")));
        assert!(is_day_off(&json!([{ "day": 3, "date": null }]), 3, Some("2026-11-12")));
        assert!(!is_day_off(&Value::Null, 3, Some("2026-11-05")));
    }

    #[tokio::test]
    async fn day_off_skips_reminders_even_if_the_snapshot_has_lessons() {
        let ts = new_state("2026-11-05T06:56:00Z", &[]).await;
        seed(&ts, "users/anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f", watching("ZL", &["fcm-1"], json!([]), reminders_on())).await;
        seed(&ts, "timetables/Class_ZL_Actual", json!({
            "weekStart": "2026-11-02",
            "daysOff": [{ "day": 3, "date": "2026-11-05", "name": "ředitelské volno" }],
            "data": [
                { "day": 3, "hour": 1, "subject": "Matematika", "teacher": "J. Ukázková", "room": "A102", "group": "", "date": "2026-11-05" },
                { "day": 4, "hour": 1, "subject": "Fyzika", "teacher": "K. Vzorová", "room": "B1", "group": "", "date": "2026-11-06" },
            ],
        })).await;

        // Thursday 5. 11. 07:56 Prague: hour 1 is in its window, but the day is off.
        let thursday = send_lesson_reminders(&ts.state).await.expect("thursday");
        assert_eq!(thursday["sent"], 0);
        assert!(doc(&ts, &format!("lesson_notifications_sent/{USER}_2026-11-05_1")).await.is_none());

        // Friday is a normal day.
        ts.clock.set(at("2026-11-06T06:56:00Z"));
        let friday = send_lesson_reminders(&ts.state).await.expect("friday");
        assert_eq!(friday["sent"], 1);
        assert_eq!(sent(&ts).len(), 1);
    }

    #[tokio::test]
    async fn only_timetables_with_reminders_on_and_matching_groups_are_used() {
        let ts = new_state("2026-11-13T07:46:00Z", &[]).await;
        let other = "anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70";
        let day = "2026-11-13"; // Friday
        // A room watched for its changes only (listed first) and the own class with reminders.
        seed(&ts, &format!("users/{other}"), json!({
            "tokens": ["fcm-2"],
            "hasReminders": true,
            "watchedKeys": ["Room_A104_Actual", "Class_ZZ_Actual"],
            "preferences": { "watchedTimetables": [
                { "type": "Room", "id": "A104", "scheduleType": "Actual", "groupFilters": [],
                  "notificationTypes": { "changes": { "room_change": true }, "reminders": { "next_lesson_room": false } } },
                { "type": "Class", "id": "ZZ", "scheduleType": "Actual", "groupFilters": ["2.sk"],
                  "notificationTypes": { "reminders": { "next_lesson_room": true } } },
            ] },
        })).await;
        seed(&ts, "timetables/Room_A104_Actual", json!({ "weekStart": "2026-11-09", "data": [
            { "day": 4, "hour": 2, "subject": "Chemie", "teacher": "L. Nová", "room": "A104", "group": "", "date": day },
            { "day": 4, "hour": 3, "subject": "Chemie", "teacher": "L. Nová", "room": "A104", "group": "", "date": day },
        ] })).await;
        seed(&ts, "timetables/Class_ZZ_Actual", json!({ "weekStart": "2026-11-09", "data": [
            { "day": 4, "hour": 3, "subject": "Dějepis", "teacher": "M. Dlouhá", "room": "D4", "group": "", "date": day },
            { "day": 4, "hour": 4, "subject": "Angličtina", "teacher": "A. První", "room": "E1", "group": "1.sk", "date": day },
            { "day": 4, "hour": 4, "subject": "Němčina", "teacher": "B. Druhá", "room": "E2", "group": "2.sk", "date": day },
        ] })).await;

        // 2nd hour (8:50): the class is free, another class has Chemie in the watched room.
        send_lesson_reminders(&ts.state).await.expect("hour 2");
        assert!(sent_to(&ts, "fcm-2").is_empty(), "no \"Za 4 minuty: CHE\" from the room timetable");
        assert!(doc(&ts, &format!("lesson_notifications_sent/{other}_{day}_2")).await.is_none());

        // 3rd hour (9:45): both have a lesson -> the reminder is about the class.
        ts.clock.set(at("2026-11-13T08:40:00Z"));
        send_lesson_reminders(&ts.state).await.expect("hour 3");
        assert_eq!(sent_to(&ts, "fcm-2").len(), 1);
        assert_eq!(sent_to(&ts, "fcm-2")[0]["data"]["subject"], "Dějepis");
        let claim = doc(&ts, &format!("lesson_notifications_sent/{other}_{day}_3")).await.expect("claim");
        assert_eq!(claim["timetableId"], "Class_ZZ_Actual");

        // 4th hour (10:50): divided lesson -> only the user's group.
        ts.clock.set(at("2026-11-13T09:45:00Z"));
        send_lesson_reminders(&ts.state).await.expect("hour 4");
        assert_eq!(sent_to(&ts, "fcm-2").len(), 2);
        assert_eq!(sent_to(&ts, "fcm-2")[1]["data"]["subject"], "Němčina");
    }

    #[tokio::test]
    async fn class_beats_room_and_teacher_even_when_listed_after_them() {
        let ts = new_state("2026-11-12T06:56:00Z", &[]).await;
        let third = "anon-2d9f8e3a-0c3f-4e5d-9b4a-3c4d5e6f7081";
        let day = "2026-11-12"; // Thursday
        let watch = |kind: &str, id: &str| json!({ "type": kind, "id": id, "scheduleType": "Actual", "groupFilters": [],
            "notificationTypes": reminders_on() });
        seed(&ts, &format!("users/{third}"), json!({
            "tokens": ["fcm-3"],
            "hasReminders": true,
            "watchedKeys": ["Room_B7_Actual", "Teacher_T9_Actual", "Class_ZY_Actual"],
            "preferences": { "watchedTimetables": [watch("Room", "B7"), watch("Teacher", "T9"), watch("Class", "ZY")] },
        })).await;
        let lesson = |hour: i64, subject: &str, room: &str| json!({ "day": 3, "hour": hour, "subject": subject, "teacher": "X. Někdo", "room": room, "group": "", "date": day });
        seed(&ts, "timetables/Room_B7_Actual", json!({ "weekStart": "2026-11-09", "data": [lesson(1, "Chemie", "B7"), lesson(2, "Chemie", "B7")] })).await;
        seed(&ts, "timetables/Teacher_T9_Actual", json!({ "weekStart": "2026-11-09", "data": [lesson(1, "Zeměpis", "C1")] })).await;
        seed(&ts, "timetables/Class_ZY_Actual", json!({ "weekStart": "2026-11-09", "data": [lesson(1, "Dějepis", "D4")] })).await;

        // 1st hour: all three have a lesson -> one reminder, about the class.
        send_lesson_reminders(&ts.state).await.expect("hour 1");
        assert_eq!(sent_to(&ts, "fcm-3").len(), 1);
        assert_eq!(sent_to(&ts, "fcm-3")[0]["data"]["subject"], "Dějepis");
        assert_eq!(sent_to(&ts, "fcm-3")[0]["data"]["room"], "D4");
        let claim = doc(&ts, &format!("lesson_notifications_sent/{third}_{day}_1")).await.expect("claim");
        assert_eq!(claim["timetableId"], "Class_ZY_Actual");

        // 2nd hour: the class is free -> the room's lesson (reminders are on for it).
        ts.clock.set(at("2026-11-12T07:46:00Z"));
        send_lesson_reminders(&ts.state).await.expect("hour 2");
        assert_eq!(sent_to(&ts, "fcm-3").len(), 2);
        assert_eq!(sent_to(&ts, "fcm-3")[1]["data"]["subject"], "Chemie");
    }

    #[test]
    fn notification_text_matches_the_js_wording() {
        let clock = crate::ports::FixedClock::new(at("2026-11-04T06:56:00Z"));
        let lesson = json!({ "subject": "Matematika", "teacher": "J. Novák", "room": "A102" });
        let n = format_lesson_notification(&clock, &lesson, "08:00", 4);
        assert_eq!(n.title, "Za 4 minuty: MAT");
        assert_eq!(n.body, "A102 • MAT • J. Novák");
        assert_eq!(n.data["type"], "lesson_reminder");
        assert_eq!(n.data["minutesUntilLesson"], "4");
        let now = format_lesson_notification(&clock, &lesson, "08:00", 0);
        assert_eq!(now.title, "Právě začíná: MAT");
        let unknown = format_lesson_notification(&clock, &json!({ "subject": "Matematika" }), "08:00", 1);
        assert_eq!(unknown.body, "? • MAT • ?");
        assert_eq!(unknown.title, "Za 1 minuta: MAT");
    }

    #[test]
    fn czech_plural_and_subject_abbreviations() {
        assert_eq!(czech_minute_plural(0), "minut");
        assert_eq!(czech_minute_plural(1), "minuta");
        assert_eq!(czech_minute_plural(3), "minuty");
        assert_eq!(czech_minute_plural(5), "minut");
        assert_eq!(abbreviate_subject("Účetnictví na počítači"), "ÚNP");
        assert_eq!(abbreviate_subject("Hromadná Doprava Osob Praha"), "HDOP");
        assert_eq!(abbreviate_subject("Ekonomická a právní analýza procesů"), "Ekonomická a právn...");
        assert_eq!(abbreviate_subject("Fyzika"), "FYZ");
        assert_eq!(abbreviate_subject("Hudební výchova"), "Hudební výchova");
        assert_eq!(abbreviate_subject(""), "");
    }

    /// The server runs this job with `tokio::spawn` (scheduler, /api/cron): it must be `Send`.
    #[test]
    fn the_job_future_can_be_spawned() {
        fn assert_send<T: Send>(_: T) {}
        let state = TestState::new(Config::from_map(Default::default()), Utc::now());
        assert_send(send_lesson_reminders(&state.state));
        assert_send(send_lesson_reminders_with_options(&state.state, true));
    }
}

//! Change detector: compares timetable snapshots and detects the changes that
//! are reported to the users (port of `backend/change-detector.js`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bakalari_parser::{monday_of, standardize_group_name, Lesson};

const DAY_LABELS: [&str; 7] = ["Po", "Út", "St", "Čt", "Pá", "So", "Ne"];

/// FCM: "Maximum payload for both message types is 4096 bytes". A 512 B margin is
/// kept under the documented limit for the serialized `data` object.
pub const FCM_MAX_PAYLOAD_BYTES: usize = 4096;
pub const FCM_SAFE_DATA_BYTES: usize = FCM_MAX_PAYLOAD_BYTES - 512;
/// Default budget of the expandable text; title, body and ids fit into the rest.
pub const DETAILED_BODY_MAX_BYTES: usize = 2500;

const ELLIPSIS: &str = "…";
const MAX_PER_DAY: usize = 2;
const MAX_TOTAL: usize = 3;

/// Detail of one change of a lesson (the JS `change` object). The `type` key is
/// `kind` here. `cancelled` and `substitute` are only present where the JS sets them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeDetail {
    pub field: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub substitute: Option<String>,
}

/// One detected change, as stored in the notification documents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    #[serde(rename = "type")]
    pub kind: String,
    /// Timetable metadata (`type`, `id`, `name`, `scheduleType`) as given by the caller.
    pub timetable: Value,
    pub lesson: Lesson,
    pub day: i64,
    pub day_name: String,
    pub hour: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<ChangeDetail>,
    pub description: String,
    pub timestamp: String,
}

/// A stored timetable snapshot with its week (`weekStart`, 'YYYY-MM-DD' Monday).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub lessons: Vec<Lesson>,
    pub week_start: Option<String>,
}

/// Where the baseline of a comparison came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BaselineSource {
    Same,
    PreviousNext,
}

/// Result of `select_comparison_baseline`. `reason` is the JS reason string.
#[derive(Debug, Clone, PartialEq)]
pub struct Baseline<'a> {
    pub baseline: Option<&'a Snapshot>,
    pub source: Option<BaselineSource>,
    pub reason: &'static str,
}

/// Options of `detect_timetable_changes`. `None` = not given (inferred from the
/// lesson dates); `Some(None)` = explicit `null` (JS `oldWeekStart: null`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DetectOptions {
    pub old_week_start: Option<Option<String>>,
    pub new_week_start: Option<Option<String>>,
}

/// Normalize a group name for slot matching: lowercased, so that special groups
/// (TVk1 / tvk1) match regardless of case.
fn standardize_slot_group(group: Option<&str>) -> String {
    standardize_group_name(group).to_lowercase()
}

/// Slot key of a lesson: day, hour and normalized group. Lessons are matched
/// between the old and new snapshot by slot, not by content.
fn create_lesson_key(lesson: &Lesson) -> String {
    format!(
        "{}-{}-{}",
        lesson.day,
        lesson.hour,
        standardize_slot_group(lesson.group.as_deref())
    )
}

/// Trim + lowercase for comparison (the JS null-safe `norm`; callers pass "" for null).
fn norm(value: &str) -> String {
    value.trim().to_lowercase()
}

/// The lesson type with the JS default `type || 'normal'`.
fn lesson_type(lesson: &Lesson) -> &str {
    if lesson.kind.is_empty() {
        "normal"
    } else {
        &lesson.kind
    }
}

/// Taking place: neither cancelled ("removed") nor an absence of the class.
fn takes_place(lesson: &Lesson) -> bool {
    lesson.kind != "removed" && lesson.kind != "absent"
}

fn ptr(lesson: &Lesson) -> *const Lesson {
    lesson as *const Lesson
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Monday of the first dated lesson, or None (permanent schedule, old snapshots).
pub fn infer_week_start(lessons: &[Lesson]) -> Option<String> {
    lessons
        .iter()
        .find_map(|lesson| lesson.date.as_deref().and_then(monday_of))
}

fn has_lessons(snapshot: Option<&Snapshot>) -> bool {
    snapshot.is_some_and(|s| !s.lessons.is_empty())
}

fn has_week(snapshot: &Snapshot) -> bool {
    snapshot
        .week_start
        .as_deref()
        .is_some_and(|w| !w.is_empty())
}

/// Choose which previous snapshot a freshly downloaded one may be compared with
/// (S2: snapshots of different weeks are never compared).
pub fn select_comparison_baseline<'a>(
    schedule_type: &str,
    new_week_start: Option<&str>,
    previous: Option<&'a Snapshot>,
    previous_next: Option<&'a Snapshot>,
) -> Baseline<'a> {
    let none = |reason| Baseline {
        baseline: None,
        source: None,
        reason,
    };

    if schedule_type == "Permanent" {
        return if has_lessons(previous) {
            Baseline {
                baseline: previous,
                source: Some(BaselineSource::Same),
                reason: "permanent",
            }
        } else {
            none("no_previous")
        };
    }
    let Some(new_week) = new_week_start.filter(|w| !w.is_empty()) else {
        return none("unknown_week");
    };
    let same_week =
        |s: &Snapshot| has_lessons(Some(s)) && s.week_start.as_deref() == Some(new_week);
    if previous.is_some_and(same_week) {
        return Baseline {
            baseline: previous,
            source: Some(BaselineSource::Same),
            reason: "same_week",
        };
    }
    if schedule_type == "Actual" && previous_next.is_some_and(same_week) {
        return Baseline {
            baseline: previous_next,
            source: Some(BaselineSource::PreviousNext),
            reason: "next_became_actual",
        };
    }
    if let Some(prev) = previous.filter(|_| has_lessons(previous)) {
        if !has_week(prev) {
            return none("previous_without_week");
        }
        return none("week_changed");
    }
    none("no_previous")
}

/// Pair the lessons of one slot between the old and new snapshot, from the most
/// to the least certain match. Result of `pair_slot_lessons`.
struct SlotPairs<'a> {
    pairs: Vec<(&'a Lesson, &'a Lesson)>,
    removed: Vec<&'a Lesson>,
    added: Vec<&'a Lesson>,
}

fn pair_slot_lessons<'a>(old_list: &[&'a Lesson], new_list: &[&'a Lesson]) -> SlotPairs<'a> {
    let mut old_used = vec![false; old_list.len()];
    let mut new_used = vec![false; new_list.len()];
    let mut pairs = Vec::new();

    let same_subject = |a: &Lesson, b: &Lesson| norm(&a.subject) == norm(&b.subject);
    let same_teacher = |a: &Lesson, b: &Lesson| {
        let t = norm(&a.teacher);
        !t.is_empty() && t == norm(&b.teacher)
    };
    let same_lesson = |a: &Lesson, b: &Lesson| same_subject(a, b) && same_teacher(a, b);
    // "Live" = taking place (normal or absent), as opposed to a cancelled ("removed") entry.
    let live = |l: &Lesson| l.kind != "removed";
    let same_state = |a: &Lesson, b: &Lesson| live(a) == live(b);
    type Matcher<'m> = &'m dyn Fn(&Lesson, &Lesson) -> bool;
    let passes: [Matcher; 8] = [
        &|a, b| same_lesson(a, b) && lesson_type(a) == lesson_type(b),
        &|a, b| same_state(a, b) && same_lesson(a, b),
        &|a, b| same_state(a, b) && same_subject(a, b),
        &|a, b| same_state(a, b) && same_teacher(a, b),
        &|a, b| same_state(a, b),
        &|a, b| same_lesson(a, b),
        &|a, b| same_subject(a, b),
        &|_, _| true,
    ];

    for matches in passes {
        for (oi, old) in old_list.iter().enumerate() {
            if old_used[oi] {
                continue;
            }
            let found = new_list
                .iter()
                .enumerate()
                .find(|(ni, candidate)| !new_used[*ni] && matches(old, candidate));
            if let Some((ni, new)) = found {
                old_used[oi] = true;
                new_used[ni] = true;
                pairs.push((*old, *new));
            }
        }
    }

    SlotPairs {
        pairs,
        removed: old_list
            .iter()
            .enumerate()
            .filter(|(i, _)| !old_used[*i])
            .map(|(_, l)| *l)
            .collect(),
        added: new_list
            .iter()
            .enumerate()
            .filter(|(i, _)| !new_used[*i])
            .map(|(_, l)| *l)
            .collect(),
    }
}

/// The lesson is back in another room than the cancelled one had.
fn room_change_after_cancellation(cancelled: &Lesson, lesson: &Lesson) -> Option<ChangeDetail> {
    let old_room = cancelled.room.as_deref().unwrap_or("");
    if norm(old_room).is_empty() || norm(old_room) == norm(lesson.room.as_deref().unwrap_or("")) {
        return None;
    }
    Some(ChangeDetail {
        field: "room".into(),
        old_value: cancelled.room.clone(),
        new_value: lesson.room.clone(),
        kind: "room_change".into(),
        cancelled: None,
        substitute: None,
    })
}

/// Compare two lessons of the SAME slot and detect what changed.
fn detect_lesson_changes(old_lesson: &Lesson, new_lesson: &Lesson) -> Vec<ChangeDetail> {
    let mut changes = Vec::new();
    let old_type = lesson_type(old_lesson);
    let new_type = lesson_type(new_lesson);
    let gone = |t: &str| t == "removed" || t == "absent";

    // Headline change: the lesson became cancelled or absent. Reported alone.
    if old_type != new_type && gone(new_type) {
        changes.push(type_detail(old_type, new_type, "type_change"));
        return changes;
    }
    // Already cancelled/absent and staying that way.
    if gone(new_type) {
        return changes;
    }
    // The cancellation (or absence) was called off. Reported alone, like the cancellation.
    if gone(old_type) {
        changes.push(type_detail(old_type, new_type, "lesson_restored"));
        if let Some(moved) = room_change_after_cancellation(old_lesson, new_lesson) {
            changes.push(moved);
        }
        return changes;
    }
    // Active lesson: a changed subject is a swapped lesson, not also a teacher change.
    if norm(&old_lesson.subject) != norm(&new_lesson.subject) {
        let replaced = norm(&old_lesson.teacher) != norm(&new_lesson.teacher);
        changes.push(if replaced {
            ChangeDetail {
                field: "lesson".into(),
                old_value: Some(old_lesson.subject.clone()),
                new_value: Some(new_lesson.subject.clone()),
                kind: "lesson_replaced".into(),
                cancelled: None,
                substitute: None,
            }
        } else {
            ChangeDetail {
                field: "subject".into(),
                old_value: Some(old_lesson.subject.clone()),
                new_value: Some(new_lesson.subject.clone()),
                kind: "subject_change".into(),
                cancelled: None,
                substitute: None,
            }
        });
    } else if norm(&old_lesson.teacher) != norm(&new_lesson.teacher) {
        changes.push(ChangeDetail {
            field: "teacher".into(),
            old_value: Some(old_lesson.teacher.clone()),
            new_value: Some(new_lesson.teacher.clone()),
            kind: "substitution".into(),
            cancelled: None,
            substitute: None,
        });
    }

    // A room change is useful alongside a substitution.
    if norm(lesson_room(old_lesson)) != norm(lesson_room(new_lesson)) {
        changes.push(ChangeDetail {
            field: "room".into(),
            old_value: old_lesson.room.clone(),
            new_value: new_lesson.room.clone(),
            kind: "room_change".into(),
            cancelled: None,
            substitute: None,
        });
    }

    changes
}

fn lesson_room(lesson: &Lesson) -> &str {
    lesson.room.as_deref().unwrap_or("")
}

/// `field: type`, with the given kind and the lesson types as values.
fn type_detail(old_type: &str, new_type: &str, kind: &str) -> ChangeDetail {
    ChangeDetail {
        field: "type".into(),
        old_value: Some(old_type.into()),
        new_value: Some(new_type.into()),
        kind: kind.into(),
        cancelled: None,
        substitute: None,
    }
}

/// The cancelled lesson a newly appeared lesson stands in for, or None.
fn cancelled_predecessor<'a>(
    lesson: &Lesson,
    old_at_hour: &[&'a Lesson],
    revived: &HashSet<*const Lesson>,
    by_group: bool,
) -> Option<&'a Lesson> {
    if !takes_place(lesson) {
        return None;
    }
    let group = standardize_slot_group(lesson.group.as_deref());
    let concerned: Vec<&'a Lesson> = old_at_hour
        .iter()
        .copied()
        .filter(|old| {
            if !by_group {
                return true;
            }
            let old_group = standardize_slot_group(old.group.as_deref());
            old_group == group || old_group.is_empty() || group.is_empty()
        })
        .collect();
    if concerned.is_empty()
        || concerned
            .iter()
            .any(|old| old.kind != "removed" || revived.contains(&ptr(old)))
    {
        return None;
    }
    let subject = norm(&lesson.subject);
    concerned
        .iter()
        .copied()
        .find(|old| norm(&old.subject) == subject)
        .or_else(|| concerned.first().copied())
}

/// Changes of a lesson that appeared where a cancelled one was.
fn changes_after_cancellation(cancelled: &Lesson, lesson: &Lesson) -> Vec<ChangeDetail> {
    let mut changes = Vec::new();
    if norm(&cancelled.subject) == norm(&lesson.subject) {
        let substitute = !norm(&cancelled.teacher).is_empty()
            && !norm(&lesson.teacher).is_empty()
            && norm(&cancelled.teacher) != norm(&lesson.teacher);
        changes.push(ChangeDetail {
            field: "type".into(),
            old_value: Some("removed".into()),
            new_value: Some(lesson_type(lesson).into()),
            kind: "lesson_restored".into(),
            cancelled: None,
            substitute: substitute.then(|| lesson.teacher.clone()),
        });
    } else {
        changes.push(ChangeDetail {
            field: "lesson".into(),
            old_value: Some(cancelled.subject.clone()),
            new_value: Some(lesson.subject.clone()),
            kind: "lesson_replaced".into(),
            cancelled: Some(true),
            substitute: None,
        });
    }
    if let Some(moved) = room_change_after_cancellation(cancelled, lesson) {
        changes.push(moved);
    }
    changes
}

/// Slots of a snapshot in first-seen order, with their lessons.
fn slots(lessons: &[Lesson]) -> (Vec<String>, HashMap<String, Vec<&Lesson>>) {
    let mut keys = Vec::new();
    let mut map: HashMap<String, Vec<&Lesson>> = HashMap::new();
    for lesson in lessons {
        let key = create_lesson_key(lesson);
        match map.get_mut(&key) {
            Some(list) => list.push(lesson),
            None => {
                keys.push(key.clone());
                map.insert(key, vec![lesson]);
            }
        }
    }
    (keys, map)
}

/// Text of a detected change for the change list (the `description` field).
fn describe_lesson_change(change: &ChangeDetail, old: &Lesson, new: &Lesson) -> String {
    match change.kind.as_str() {
        "substitution" => format!(
            "Suplování: {} - {} → {}",
            new.subject, old.teacher, new.teacher
        ),
        "room_change" => format!(
            "Změna místnosti: {} - {} → {}",
            new.subject,
            or_str(lesson_room(old), "žádná"),
            or_str(lesson_room(new), "žádná")
        ),
        "subject_change" => format!("Změna předmětu: {} → {}", old.subject, new.subject),
        "lesson_replaced" => {
            if change.cancelled == Some(true) {
                format!(
                    "Místo odpadlé hodiny {}: {} ({})",
                    old.subject, new.subject, new.teacher
                )
            } else {
                // Neutral wording: the permanent schedule is compared the same way.
                format!(
                    "Změna hodiny: {} → {} ({})",
                    old.subject, new.subject, new.teacher
                )
            }
        }
        "lesson_restored" => match &change.substitute {
            Some(sub) if !sub.is_empty() => {
                format!("Hodina se koná: {} (supluje {})", new.subject, new.teacher)
            }
            _ => format!("Hodina se koná: {} ({})", new.subject, new.teacher),
        },
        "type_change" => {
            if new.kind == "absent" {
                format!("Absence: {} ({})", new.subject, new.teacher)
            } else {
                format!("Odpadla hodina: {} ({})", new.subject, new.teacher)
            }
        }
        _ => String::new(),
    }
}

/// `value` when it is not empty, otherwise `fallback` (JS `value || fallback`).
fn or_str(value: &str, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

/// `Option` variant of the JS `||`: a missing or empty value falls back.
fn opt_or<'a>(value: Option<&'a str>, fallback: &'a str) -> &'a str {
    value.filter(|v| !v.is_empty()).unwrap_or(fallback)
}

/// Chronological order (day, hour, group) so summaries read like the timetable.
fn compare_changes(a: &Change, b: &Change) -> Ordering {
    a.day.cmp(&b.day).then(a.hour.cmp(&b.hour)).then_with(|| {
        standardize_slot_group(Some(a.lesson.group.as_deref().unwrap_or(""))).cmp(
            &standardize_slot_group(Some(b.lesson.group.as_deref().unwrap_or(""))),
        )
    })
}

/// Lessons of one hour (day + hour), in the given order.
fn at_hour(lessons: &[Lesson], day: i64, hour: i64) -> Vec<&Lesson> {
    lessons
        .iter()
        .filter(|l| l.day == day && l.hour == hour)
        .collect()
}

/// Compare two timetable snapshots and detect all changes, in chronological order.
///
/// Snapshots of different weeks are not compared (the caller picks a baseline with
/// `select_comparison_baseline`; this is a second safety net). The `now` argument is
/// the timestamp of the changes (`ports::Clock`).
pub fn detect_timetable_changes(
    old_data: &[Lesson],
    new_data: &[Lesson],
    metadata: &Value,
    options: &DetectOptions,
    now: DateTime<Utc>,
) -> Vec<Change> {
    let old_week = match &options.old_week_start {
        Some(explicit) => explicit.clone(),
        None => infer_week_start(old_data),
    };
    let new_week = match &options.new_week_start {
        Some(explicit) => explicit.clone(),
        None => infer_week_start(new_data),
    };
    let weeks_differ = match (
        old_week.as_deref().filter(|w| !w.is_empty()),
        new_week.as_deref().filter(|w| !w.is_empty()),
    ) {
        (Some(o), Some(n)) => o != n,
        _ => false,
    };
    if weeks_differ {
        return Vec::new();
    }

    let timestamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let make =
        |kind: &str, lesson: &Lesson, description: String, change: Option<ChangeDetail>| Change {
            kind: kind.to_string(),
            timetable: metadata.clone(),
            lesson: lesson.clone(),
            day: lesson.day,
            day_name: lesson.day_name.clone(),
            hour: lesson.hour,
            change,
            description,
            timestamp: timestamp.clone(),
        };

    let (old_keys, old_slots) = slots(old_data);
    let (new_keys, new_slots) = slots(new_data);
    let mut keys = old_keys;
    for key in new_keys {
        if !old_slots.contains_key(&key) {
            keys.push(key);
        }
    }

    // Pair every slot first: whether an "added" lesson stands in for a cancelled
    // one depends on the whole hour.
    let empty: Vec<&Lesson> = Vec::new();
    let paired: Vec<SlotPairs> = keys
        .iter()
        .map(|key| {
            let old = old_slots.get(key).unwrap_or(&empty);
            let new = new_slots.get(key).unwrap_or(&empty);
            pair_slot_lessons(old, new)
        })
        .collect();

    // A metadata without a type (or a Class) matches lessons by group.
    let by_group = match metadata.get("type") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty() || s == "Class",
        Some(other) => !js_truthy(other),
    };

    let mut revived: HashSet<*const Lesson> = HashSet::new();
    for sp in &paired {
        for (old, new) in &sp.pairs {
            if old.kind == "removed" && takes_place(new) {
                revived.insert(ptr(old));
            }
        }
    }

    let mut changes = Vec::new();
    for sp in &paired {
        // A lesson that was already cancelled and has now disappeared is not news.
        for lesson in &sp.removed {
            if lesson.kind == "removed" {
                continue;
            }
            changes.push(make(
                "lesson_removed",
                lesson,
                format!("Odpadla hodina: {} ({})", lesson.subject, lesson.teacher),
                None,
            ));
        }
        // A cancelled lesson appearing is not a new lesson.
        for lesson in &sp.added {
            if lesson.kind == "removed" {
                continue;
            }
            let hour_lessons = at_hour(old_data, lesson.day, lesson.hour);
            match cancelled_predecessor(lesson, &hour_lessons, &revived, by_group) {
                None => changes.push(make(
                    "lesson_added",
                    lesson,
                    format!("Přidána hodina: {} ({})", lesson.subject, lesson.teacher),
                    None,
                )),
                Some(cancelled) => {
                    for detail in changes_after_cancellation(cancelled, lesson) {
                        let description = describe_lesson_change(&detail, cancelled, lesson);
                        let kind = detail.kind.clone();
                        changes.push(make(&kind, lesson, description, Some(detail)));
                    }
                }
            }
        }
        for (old, new) in &sp.pairs {
            for detail in detect_lesson_changes(old, new) {
                let description = describe_lesson_change(&detail, old, new);
                let kind = detail.kind.clone();
                changes.push(make(&kind, new, description, Some(detail)));
            }
        }
    }

    changes.sort_by(compare_changes);
    changes
}

// ───────────────────────────────────────────────────────────────────────────
// Notification texts
// ───────────────────────────────────────────────────────────────────────────

fn day_label_of(change: &Change) -> String {
    if !change.day_name.is_empty() {
        return change.day_name.clone();
    }
    usize::try_from(change.day)
        .ok()
        .and_then(|d| DAY_LABELS.get(d))
        .map_or_else(|| change.day.to_string(), |s| (*s).to_string())
}

/// "1 další změna", "3 další změny", "5 dalších změn" (Czech plural).
fn more_changes_text(count: usize) -> String {
    match count {
        1 => "1 další změna".to_string(),
        2..=4 => format!("{count} další změny"),
        _ => format!("{count} dalších změn"),
    }
}

/// "Fyzika (P. Novák)"; without the brackets when the teacher is not known.
fn with_teacher(subject: &str, teacher: &str) -> String {
    if teacher.is_empty() {
        subject.to_string()
    } else {
        format!("{subject} ({teacher})")
    }
}

fn replaced_text(change: &ChangeDetail, lesson: &Lesson) -> String {
    let replacement = with_teacher(
        opt_or(change.new_value.as_deref(), &lesson.subject),
        &lesson.teacher,
    );
    let original = change.old_value.as_deref().unwrap_or("");
    // A lesson put where a cancelled one was: say so, the reader was told "odpadla".
    if change.cancelled == Some(true) {
        return format!("{replacement} místo odpadlé hodiny {original}")
            .trim()
            .to_string();
    }
    format!("{original} → {replacement}")
}

fn restored_text(change: &ChangeDetail, lesson: &Lesson) -> String {
    match change.substitute.as_deref().filter(|s| !s.is_empty()) {
        Some(sub) => format!(
            "{} se koná, supluje {sub} (zrušení odvoláno)",
            lesson.subject
        ),
        None => format!("{} se koná (zrušení odvoláno)", lesson.subject),
    }
}

/// One-line text of a change for the notification body (without the time prefix).
fn short_change_text(change: &Change) -> String {
    let lesson = &change.lesson;
    let subject = lesson.subject.as_str();
    let detail = change.change.as_ref();
    let new_value = detail.and_then(|d| d.new_value.as_deref());
    match change.kind.as_str() {
        "lesson_removed" => format!("{subject} odpadla"),
        "type_change" => {
            if new_value == Some("absent") {
                format!("{subject} - absence")
            } else {
                format!("{subject} odpadla")
            }
        }
        "substitution" => format!(
            "{subject} - supluje {}",
            opt_or(new_value, opt_or(Some(&lesson.teacher), "?"))
        ),
        "room_change" => format!(
            "{subject} - učebna {}",
            opt_or(new_value, opt_or(lesson.room.as_deref(), "žádná"))
        ),
        "lesson_added" => format!("Přidána {subject}"),
        "subject_change" => format!("Změna na {}", opt_or(new_value, subject)),
        "lesson_replaced" => match detail {
            Some(d) => replaced_text(d, lesson),
            None => String::new(),
        },
        "lesson_restored" => match detail {
            Some(d) => restored_text(d, lesson),
            None => String::new(),
        },
        _ => String::new(),
    }
}

/// Detailed line (old → new values) for the expandable notification.
fn detailed_change_text(change: &Change) -> String {
    let lesson = &change.lesson;
    let subject = lesson.subject.as_str();
    let detail = change.change.as_ref();
    let old_value = detail.and_then(|d| d.old_value.as_deref());
    let new_value = detail.and_then(|d| d.new_value.as_deref());
    match change.kind.as_str() {
        "type_change" => {
            if new_value == Some("absent") {
                format!("{subject} - absence")
            } else {
                format!("{subject} odpadla")
            }
        }
        "lesson_removed" => format!("{subject} odpadla"),
        "substitution" => format!(
            "{subject} - {} → {}",
            old_value.unwrap_or(""),
            opt_or(new_value, &lesson.teacher)
        ),
        "room_change" => format!(
            "{subject} - učebna {} → {}",
            opt_or(old_value, "žádná"),
            opt_or(new_value, opt_or(lesson.room.as_deref(), "žádná"))
        ),
        "lesson_added" => format!("Přidána {subject} ({})", lesson.teacher),
        "subject_change" => format!(
            "{} → {}",
            old_value.unwrap_or(""),
            opt_or(new_value, subject)
        ),
        "lesson_replaced" => match detail {
            Some(d) => replaced_text(d, lesson),
            None => String::new(),
        },
        "lesson_restored" => match detail {
            Some(d) => restored_text(d, lesson),
            None => String::new(),
        },
        _ => String::new(),
    }
}

/// Can this change be put into words? False for a type this version does not know.
pub fn is_describable_change(change: &Change) -> bool {
    !short_change_text(change).is_empty()
}

/// Changes of one day, in chronological order.
struct DayGroup<'a> {
    label: String,
    date: Option<&'a str>,
    changes: Vec<&'a Change>,
}

/// Changes grouped by day in chronological order.
fn group_by_day(changes: &[Change]) -> Vec<DayGroup<'_>> {
    let mut sorted: Vec<&Change> = changes.iter().collect();
    sorted.sort_by(|a, b| compare_changes(a, b));

    let mut groups: Vec<DayGroup<'_>> = Vec::new();
    let mut index: HashMap<i64, usize> = HashMap::new();
    for change in sorted {
        let position = match index.get(&change.day) {
            Some(&position) => position,
            None => {
                groups.push(DayGroup {
                    label: day_label_of(change),
                    date: change.lesson.date.as_deref(),
                    changes: Vec::new(),
                });
                index.insert(change.day, groups.len() - 1);
                groups.len() - 1
            }
        };
        groups[position].changes.push(change);
    }
    groups
}

/// Summary for the notification body: at most 2 changes per day and 3 in total,
/// the rest is summarized as "a N další(ch) změn(y)".
pub fn create_change_summary(changes: &[Change]) -> String {
    let mut shown: Vec<String> = Vec::new();
    let mut describable = 0usize;

    for group in group_by_day(changes) {
        let mut shown_today = 0usize;
        for change in &group.changes {
            let text = short_change_text(change);
            if text.is_empty() {
                continue;
            }
            describable += 1;
            if shown_today < MAX_PER_DAY && shown.len() < MAX_TOTAL {
                shown.push(format!("{} {}.h: {}", group.label, change.hour, text));
                shown_today += 1;
            }
        }
    }

    let hidden = describable - shown.len();
    let joined = shown.join("; ");
    if hidden > 0 {
        format!("{joined}; a {}", more_changes_text(hidden))
    } else {
        joined
    }
}

/// "Po 9. 11." from the day label and a 'YYYY-MM-DD' date, or the label alone.
fn day_header(group: &DayGroup<'_>) -> String {
    match group.date.and_then(parse_ymd) {
        Some((month, day)) => format!("{} {}. {}.", group.label, day, month),
        None => group.label.clone(),
    }
}

/// (month, day) of a 'YYYY-MM-DD' string (ASCII digits only).
fn parse_ymd(text: &str) -> Option<(u32, u32)> {
    let b = text.as_bytes();
    let well_formed = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    if !well_formed {
        return None;
    }
    let month = text.get(5..7)?.parse().ok()?;
    let day = text.get(8..10)?.parse().ok()?;
    Some((month, day))
}

/// UTF-8 byte length (the JS `utf8Bytes`).
fn utf8_len(text: &str) -> usize {
    text.len()
}

/// Cut `text` so that `measure(result) <= max_bytes`, on a code-point boundary,
/// preferably at a line break, ending with "…".
fn truncate_with(text: &str, max_bytes: usize, measure: impl Fn(&str) -> usize) -> String {
    if measure(text) <= max_bytes {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        // longest prefix that still fits together with the ellipsis
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + ELLIPSIS;
        if measure(&candidate) <= max_bytes {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        return if measure(ELLIPSIS) <= max_bytes {
            ELLIPSIS.to_string()
        } else {
            String::new()
        };
    }
    let mut prefix: String = chars[..lo].iter().collect();
    if let Some(break_at) = prefix.rfind('\n') {
        // Positions are compared in UTF-16 units, as the JS code does.
        let units = prefix.encode_utf16().count();
        let before_break = prefix[..break_at].encode_utf16().count();
        if before_break * 2 > units {
            prefix.truncate(break_at + 1);
        }
    }
    prefix.push_str(ELLIPSIS);
    prefix
}

/// Truncate `text` to at most `max_bytes` UTF-8 bytes.
pub fn truncate_to_bytes(text: &str, max_bytes: usize) -> String {
    truncate_with(text, max_bytes, utf8_len)
}

/// Detailed text for the expandable notification, limited to `max_bytes` (UTF-8).
/// Whole lines are kept; the rest is summarized as "… a N dalších změn".
pub fn create_detailed_change_summary(changes: &[Change], max_bytes: usize) -> String {
    struct DetailedDay {
        header: String,
        lines: Vec<String>,
    }

    let days: Vec<DetailedDay> = group_by_day(changes)
        .iter()
        .map(|group| DetailedDay {
            header: format!("{}:", day_header(group)),
            lines: group
                .changes
                .iter()
                .filter_map(|change| {
                    let text = detailed_change_text(change);
                    (!text.is_empty()).then(|| format!("  {}.h: {}", change.hour, text))
                })
                .collect(),
        })
        .filter(|day| !day.lines.is_empty())
        .collect();

    let full = days
        .iter()
        .map(|day| format!("{}\n{}", day.header, day.lines.join("\n")))
        .collect::<Vec<_>>()
        .join("\n\n");
    if utf8_len(&full) <= max_bytes {
        return full;
    }

    let total: usize = days.iter().map(|day| day.lines.len()).sum();
    let footer_for = |hidden: usize| format!("\n\n{ELLIPSIS} a {}", more_changes_text(hidden));
    // the longest possible footer; may be negative for a tiny limit
    let budget = max_bytes as i64 - utf8_len(&footer_for(total)) as i64;
    let mut parts: Vec<String> = Vec::new();
    let mut used: i64 = 0;
    let mut shown = 0usize;
    'outer: for day in &days {
        for (i, line) in day.lines.iter().enumerate() {
            let head = if i == 0 {
                let separator = if parts.is_empty() { "" } else { "\n\n" };
                format!("{separator}{}\n", day.header)
            } else {
                "\n".to_string()
            };
            let piece = head + line;
            let len = utf8_len(&piece) as i64;
            if used + len > budget {
                break 'outer;
            }
            used += len;
            parts.push(piece);
            shown += 1;
        }
    }

    let text = parts.concat() + &footer_for(total - shown);
    // Safety net for absurdly small budgets or a single gigantic line.
    truncate_to_bytes(&text, max_bytes)
}

/// Shorten the string values of an FCM data payload (`detailedBody` first, then
/// `body`) until its JSON serialization fits into `max_bytes`.
pub fn fit_fcm_data_payload(
    data: &BTreeMap<String, String>,
    max_bytes: usize,
) -> BTreeMap<String, String> {
    let json_size =
        |map: &BTreeMap<String, String>| serde_json::to_string(map).map_or(usize::MAX, |s| s.len());
    // JSON string literal without its two quotes
    let json_string_len =
        |s: &str| serde_json::to_string(s).map_or(usize::MAX, |j| j.len().saturating_sub(2));

    if json_size(data) <= max_bytes {
        return data.clone();
    }

    let mut fitted = data.clone();
    for field in ["detailedBody", "body"] {
        let Some(value) = fitted.get(field).filter(|v| !v.is_empty()).cloned() else {
            continue;
        };
        let mut with_empty = fitted.clone();
        with_empty.insert(field.to_string(), String::new());
        let available = max_bytes.saturating_sub(json_size(&with_empty));
        let cut = truncate_with(&value, available, json_string_len);
        fitted.insert(field.to_string(), cut);
        if json_size(&fitted) <= max_bytes {
            return fitted;
        }
    }
    fitted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bakalari_parser::add_removed_lessons_from_permanent;
    use serde_json::json;

    const W: &str = "2026-11-09";

    fn meta() -> Value {
        json!({"type": "Class", "id": "XX", "name": "9.Z", "scheduleType": "Actual"})
    }

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(0, 0).unwrap()
    }

    /// Test lesson with the defaults of the JS helper `L`.
    fn l(day: i64, hour: i64, subject: &str, teacher: &str) -> Lesson {
        Lesson {
            day,
            day_name: DAY_LABELS[day as usize].to_string(),
            date: None,
            hour,
            subject: subject.into(),
            teacher: teacher.into(),
            room: Some("A210".into()),
            group: None,
            theme: None,
            kind: "normal".into(),
            changed: false,
            change_info: None,
        }
    }

    impl Lesson {
        fn with_kind(mut self, kind: &str) -> Self {
            self.kind = kind.into();
            self
        }
        fn with_room(mut self, room: Option<&str>) -> Self {
            self.room = room.map(Into::into);
            self
        }
        fn with_group(mut self, group: Option<&str>) -> Self {
            self.group = group.map(Into::into);
            self
        }
        fn with_date(mut self, date: Option<&str>) -> Self {
            self.date = date.map(Into::into);
            self
        }
        fn with_changed(mut self) -> Self {
            self.changed = true;
            self
        }
    }

    fn detect(old: &[Lesson], new: &[Lesson]) -> Vec<Change> {
        detect_timetable_changes(old, new, &meta(), &DetectOptions::default(), now())
    }

    fn detect_week(kind: &str, old: &[Lesson], new: &[Lesson]) -> Vec<Change> {
        let timetable = json!({"type": kind, "id": "X1", "name": "X1", "scheduleType": "Actual"});
        let options = DetectOptions {
            old_week_start: Some(Some(W.into())),
            new_week_start: Some(Some(W.into())),
        };
        detect_timetable_changes(old, new, &timetable, &options, now())
    }

    fn types(changes: &[Change]) -> Vec<String> {
        let mut t: Vec<String> = changes.iter().map(|c| c.kind.clone()).collect();
        t.sort();
        t
    }

    fn ts(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn bytes(s: &str) -> usize {
        s.len()
    }

    fn detail(field: &str, old: Option<&str>, new: Option<&str>, kind: &str) -> ChangeDetail {
        ChangeDetail {
            field: field.into(),
            old_value: old.map(Into::into),
            new_value: new.map(Into::into),
            kind: kind.into(),
            cancelled: None,
            substitute: None,
        }
    }

    /// Change object for the text tests (the JS `ch`/`mk` helpers).
    fn change(kind: &str, day: i64, hour: i64, lesson: Lesson, d: Option<ChangeDetail>) -> Change {
        Change {
            kind: kind.into(),
            timetable: meta(),
            day,
            day_name: DAY_LABELS[day as usize].into(),
            hour,
            description: String::new(),
            timestamp: String::new(),
            change: d,
            lesson,
        }
    }

    fn ch(day: i64, hour: i64) -> Change {
        let lesson = l(day, hour, &format!("M{hour}"), "");
        change("lesson_removed", day, hour, lesson, None)
    }

    // ─── párování hodin ve slotu ────────────────────────────────────────────

    #[test]
    fn same_snapshots_have_no_change() {
        let week = vec![l(0, 1, "Matematika", "Novák"), l(0, 2, "Fyzika", "Svoboda")];
        assert!(detect(&week, &week.clone()).is_empty());
    }

    #[test]
    fn other_teacher_same_subject_is_substitution() {
        let c = detect(
            &[l(0, 1, "Matematika", "Novák")],
            &[l(0, 1, "Matematika", "Dvořák")],
        );
        assert_eq!(types(&c), ts(&["substitution"]));
        assert!(c[0].description.contains("Novák → Dvořák"));
        assert_eq!(c[0].timetable, meta());
        assert_eq!(
            c[0].change.as_ref().unwrap().old_value.as_deref(),
            Some("Novák")
        );
    }

    #[test]
    fn substitution_and_room_change() {
        let c = detect(
            &[l(0, 1, "Matematika", "Novák")],
            &[l(0, 1, "Matematika", "Dvořák").with_room(Some("B105"))],
        );
        assert_eq!(types(&c), ts(&["room_change", "substitution"]));
        let room = c.iter().find(|x| x.kind == "room_change").unwrap();
        assert!(room.description.contains("A210 → B105"));
    }

    #[test]
    fn other_subject_same_teacher_is_subject_change() {
        let c = detect(
            &[l(0, 1, "Matematika", "Novák")],
            &[l(0, 1, "Fyzika", "Novák")],
        );
        assert_eq!(types(&c), ts(&["subject_change"]));
        assert!(c[0].description.contains("Matematika → Fyzika"));
    }

    #[test]
    fn other_subject_and_teacher_is_one_lesson_replaced() {
        let before = vec![l(0, 1, "Matematika", "Cvičná")];
        let after = vec![
            l(0, 1, "Fyzika", "Novák").with_changed(),
            l(0, 1, "Matematika", "Cvičná")
                .with_kind("removed")
                .with_changed(),
        ];
        let c = detect(&before, &after);
        assert_eq!(types(&c), ts(&["lesson_replaced"]));
        assert_eq!(
            c[0].description,
            "Změna hodiny: Matematika → Fyzika (Novák)"
        );
        assert_eq!(
            c[0].change,
            Some(detail(
                "lesson",
                Some("Matematika"),
                Some("Fyzika"),
                "lesson_replaced"
            ))
        );
        assert_eq!(c[0].lesson.subject, "Fyzika");

        let mut moved_new = after[0].clone();
        moved_new.room = Some("B105".into());
        let moved = detect(&before, &[moved_new, after[1].clone()]);
        assert_eq!(types(&moved), ts(&["lesson_replaced", "room_change"]));
    }

    #[test]
    fn cancellation_called_off_is_lesson_restored() {
        let cancelled_copy = l(0, 1, "Matematika", "Cvičná")
            .with_kind("removed")
            .with_changed();
        let cancelled_atom = l(0, 1, "Matematika", "")
            .with_kind("removed")
            .with_room(None);
        for cancelled in [cancelled_copy, cancelled_atom] {
            let c = detect(&[cancelled], &[l(0, 1, "Matematika", "Cvičná")]);
            assert_eq!(types(&c), ts(&["lesson_restored"]));
            assert_eq!(c[0].description, "Hodina se koná: Matematika (Cvičná)");
            assert_eq!(
                c[0].change.as_ref().unwrap().old_value.as_deref(),
                Some("removed")
            );
        }
        // absence called off
        let c = detect(
            &[l(1, 2, "Exkurze", "").with_kind("absent")],
            &[l(1, 2, "Fyzika", "Svoboda")],
        );
        assert_eq!(types(&c), ts(&["lesson_restored"]));
        // cancelled -> absent is still "not taking place"
        let c = detect(
            &[l(0, 1, "Matematika", "").with_kind("removed")],
            &[l(0, 1, "Matematika", "Cvičná").with_kind("absent")],
        );
        assert_eq!(types(&c), ts(&["type_change"]));
    }

    #[test]
    fn cancelled_lesson_is_only_type_change() {
        let c = detect(
            &[l(2, 3, "Fyzika", "Svoboda")],
            &[l(2, 3, "Fyzika", "").with_kind("removed").with_room(None)],
        );
        assert_eq!(types(&c), ts(&["type_change"]));
        assert!(c[0].description.starts_with("Odpadla hodina: Fyzika"));
    }

    #[test]
    fn absence_is_type_change_and_standing_cancellation_is_not_repeated() {
        let absent = detect(
            &[l(3, 1, "Exkurze", "")],
            &[l(3, 1, "Exkurze", "").with_kind("absent")],
        );
        assert_eq!(types(&absent), ts(&["type_change"]));
        assert!(absent[0].description.starts_with("Absence: Exkurze"));

        let still = vec![l(2, 3, "Fyzika", "Svoboda").with_kind("removed")];
        let same = vec![l(2, 3, "Fyzika", "Svoboda")
            .with_kind("removed")
            .with_room(Some("X"))];
        assert!(detect(&still, &same).is_empty());
    }

    #[test]
    fn vanished_slot_is_removed_new_slot_is_added() {
        assert_eq!(
            types(&detect(&[l(1, 5, "Chemie", "Malá")], &[])),
            ts(&["lesson_removed"])
        );
        assert_eq!(
            types(&detect(&[], &[l(1, 6, "Chemie", "Malá")])),
            ts(&["lesson_added"])
        );
        assert!(detect(&[l(1, 5, "Chemie", "Malá").with_kind("removed")], &[]).is_empty());
        assert!(detect(&[], &[l(1, 6, "Chemie", "Malá").with_kind("removed")]).is_empty());
    }

    #[test]
    fn group_spellings_map_to_one_slot_and_case_is_ignored() {
        let c = detect(
            &[l(0, 1, "Matematika ", "NOVÁK").with_group(Some("1. sk"))],
            &[l(0, 1, "matematika", "Novák").with_group(Some("1.sk"))],
        );
        assert!(c.is_empty());
        let c = detect(
            &[l(0, 1, "M", "N").with_group(Some("sk1 - 1. skupina"))],
            &[l(0, 1, "M", "N").with_group(Some("skupina 1"))],
        );
        assert!(c.is_empty());
    }

    #[test]
    fn both_groups_of_a_divided_lesson_are_checked() {
        let old = vec![
            l(0, 1, "Programování", "Novák").with_group(Some("1.sk")),
            l(0, 1, "Programování", "Malá").with_group(Some("2.sk")),
        ];
        let new = vec![
            l(0, 1, "Programování", "Novák").with_group(Some("1.sk")),
            l(0, 1, "Programování", "Černý").with_group(Some("2.sk")),
        ];
        let c = detect(&old, &new);
        assert_eq!(types(&c), ts(&["substitution"]));
        assert_eq!(c[0].lesson.group.as_deref(), Some("2.sk"));
    }

    #[test]
    fn second_lesson_in_a_slot_is_compared() {
        let old = vec![
            l(0, 1, "Programování", "Novák").with_group(Some("TVk1")),
            l(0, 1, "Tělesná výchova", "Malá").with_group(Some("TVk1")),
        ];
        let new = vec![
            l(0, 1, "Programování", "Novák").with_group(Some("TVk1")),
            l(0, 1, "Tělesná výchova", "Černý").with_group(Some("TVk1")),
        ];
        let c = detect(&old, &new);
        assert_eq!(types(&c), ts(&["substitution"]));
        assert!(c[0].description.contains("Tělesná výchova - Malá → Černý"));
    }

    #[test]
    fn reversed_order_in_a_slot_is_no_change() {
        let a = l(0, 1, "Programování", "Novák").with_group(Some("TVk1"));
        let b = l(0, 1, "Tělesná výchova", "Malá")
            .with_group(Some("TVk1"))
            .with_room(Some("TV"));
        assert!(detect(&[a.clone(), b.clone()], &[b, a]).is_empty());
    }

    #[test]
    fn one_cancelled_by_abbreviation_other_unchanged() {
        let old = vec![
            l(1, 2, "Modelování", "Vzorová Věra"),
            l(1, 2, "Programování", "Novák"),
        ];
        let new = vec![
            l(1, 2, "MOD", "V. Vzorová").with_kind("removed"),
            l(1, 2, "Programování", "Novák"),
        ];
        let c = detect(&old, &new);
        assert_eq!(types(&c), ts(&["type_change"]));
        assert_eq!(c[0].lesson.subject, "MOD");
    }

    #[test]
    fn same_teacher_different_subject_in_double_slot_pairs_by_teacher() {
        let old = vec![
            l(0, 3, "Matematika", "Novák").with_group(Some("1.sk")),
            l(0, 3, "Fyzika", "Malá").with_group(Some("1.sk")),
        ];
        let new = vec![
            l(0, 3, "Fyzika", "Malá").with_group(Some("1.sk")),
            l(0, 3, "Seminář", "Novák").with_group(Some("1.sk")),
        ];
        let c = detect(&old, &new);
        assert_eq!(types(&c), ts(&["subject_change"]));
        assert!(c[0].description.contains("Matematika → Seminář"));
    }

    #[test]
    fn substitution_next_to_struck_copy_is_only_substitution() {
        let old = vec![l(0, 1, "Matematika", "Cvičná")];
        let new = vec![
            l(0, 1, "Matematika", "Příkladovič"),
            l(0, 1, "Matematika", "Cvičná").with_kind("removed"),
        ];
        let c = detect(&old, &new);
        assert_eq!(types(&c), ts(&["substitution"]));
        assert!(c[0].description.contains("Cvičná → Příkladovič"));
        let back = detect(&new, &old);
        assert_eq!(types(&back), ts(&["substitution"]));
        assert!(back[0].description.contains("Příkladovič → Cvičná"));
    }

    #[test]
    fn full_day_absence_next_to_struck_copy_is_type_change() {
        let old = vec![l(3, 1, "Matematika", "Cvičná")];
        let new = vec![
            l(3, 1, "Exkurze", "").with_kind("absent"),
            l(3, 1, "Matematika", "Cvičná").with_kind("removed"),
        ];
        let c = detect(&old, &new);
        assert_eq!(types(&c), ts(&["type_change"]));
        assert_eq!(
            c[0].change.as_ref().unwrap().new_value.as_deref(),
            Some("absent")
        );
    }

    #[test]
    fn second_lesson_added_in_slot() {
        let old = vec![l(0, 1, "Matematika", "Novák")];
        let new = vec![l(0, 1, "Matematika", "Novák"), l(0, 1, "Fyzika", "Malá")];
        let c = detect(&old, &new);
        assert_eq!(types(&c), ts(&["lesson_added"]));
        assert_eq!(c[0].lesson.subject, "Fyzika");
    }

    #[test]
    fn changes_are_sorted_by_day_and_hour() {
        let old = vec![l(4, 1, "A", "x"), l(0, 5, "B", "x"), l(0, 2, "C", "x")];
        let new = vec![l(4, 1, "A", "y"), l(0, 5, "B", "y"), l(0, 2, "C", "y")];
        let c = detect(&old, &new);
        let order: Vec<String> = c.iter().map(|x| format!("{}-{}", x.day, x.hour)).collect();
        assert_eq!(order, ts(&["0-2", "0-5", "4-1"]));
    }

    // ─── týden snímku (S2) ──────────────────────────────────────────────────

    #[test]
    fn week_transition_is_not_compared() {
        let week45 = vec![l(0, 1, "Matematika", "Dvořák").with_date(Some("2026-11-02"))];
        let week46 = vec![l(0, 1, "Matematika", "Novák").with_date(Some("2026-11-09"))];
        assert!(detect(&week45, &week46).is_empty());
    }

    #[test]
    fn explicit_week_starts_win_over_lesson_dates() {
        let old = vec![l(0, 1, "M", "A")];
        let new = vec![l(0, 1, "M", "B")];
        let opts = |o: Option<&str>, n: Option<&str>| DetectOptions {
            old_week_start: Some(o.map(Into::into)),
            new_week_start: Some(n.map(Into::into)),
        };
        assert!(detect_timetable_changes(
            &old,
            &new,
            &meta(),
            &opts(Some("2026-11-02"), Some("2026-11-09")),
            now()
        )
        .is_empty());
        assert_eq!(
            detect_timetable_changes(
                &old,
                &new,
                &meta(),
                &opts(Some("2026-11-09"), Some("2026-11-09")),
                now()
            )
            .len(),
            1
        );
        // unknown week on one side: compared (the caller decides with select_comparison_baseline)
        assert_eq!(
            detect_timetable_changes(&old, &new, &meta(), &opts(None, Some("2026-11-09")), now())
                .len(),
            1
        );
    }

    #[test]
    fn infer_week_start_uses_first_dated_lesson() {
        let lessons = vec![
            l(0, 1, "M", "A"),
            l(3, 1, "M", "A").with_date(Some("2026-11-12")),
        ];
        assert_eq!(infer_week_start(&lessons).as_deref(), Some("2026-11-09"));
        assert_eq!(infer_week_start(&[l(0, 1, "M", "A")]), None);
        assert_eq!(infer_week_start(&[]), None);
    }

    fn snap(week: Option<&str>, n: usize) -> Snapshot {
        Snapshot {
            lessons: (0..n).map(|i| l(0, i as i64, "M", "A")).collect(),
            week_start: week.map(Into::into),
        }
    }

    #[test]
    fn select_comparison_baseline_rules() {
        let same = snap(Some("2026-11-09"), 1);
        let r = select_comparison_baseline("Actual", Some("2026-11-09"), Some(&same), None);
        assert_eq!(r.source, Some(BaselineSource::Same));

        let old_next = snap(Some("2026-11-09"), 1);
        let prev = snap(Some("2026-11-02"), 1);
        let r =
            select_comparison_baseline("Actual", Some("2026-11-09"), Some(&prev), Some(&old_next));
        assert_eq!(r.source, Some(BaselineSource::PreviousNext));
        assert_eq!(r.baseline, Some(&old_next));

        // a Next week never uses the previous Next of another week
        let prev = snap(Some("2026-11-09"), 1);
        let next16 = snap(Some("2026-11-16"), 1);
        let r = select_comparison_baseline("Next", Some("2026-11-16"), Some(&prev), Some(&next16));
        assert_eq!(r.baseline, None);
        assert_eq!(r.reason, "week_changed");
        let r = select_comparison_baseline("Next", Some("2026-11-16"), Some(&next16), None);
        assert_eq!(r.source, Some(BaselineSource::Same));

        // first run after the deploy: snapshots without a week, nothing is reported
        let no_week = snap(None, 1);
        let no_week_next = snap(None, 1);
        let r = select_comparison_baseline(
            "Actual",
            Some("2026-11-09"),
            Some(&no_week),
            Some(&no_week_next),
        );
        assert_eq!(r.baseline, None);
        assert_eq!(r.reason, "previous_without_week");

        assert_eq!(
            select_comparison_baseline("Actual", None, Some(&no_week), None).reason,
            "unknown_week"
        );
        assert_eq!(
            select_comparison_baseline("Actual", Some("2026-11-09"), None, None).reason,
            "no_previous"
        );
        let empty = snap(Some("2026-11-09"), 0);
        assert_eq!(
            select_comparison_baseline("Actual", Some("2026-11-09"), Some(&empty), None).baseline,
            None
        );

        // permanent schedule has no week and is compared with its previous version
        let permanent = snap(None, 1);
        assert_eq!(
            select_comparison_baseline("Permanent", None, Some(&permanent), None).source,
            Some(BaselineSource::Same)
        );
        assert_eq!(
            select_comparison_baseline("Permanent", None, None, None).baseline,
            None
        );
    }

    #[test]
    fn week_transition_scenario_actual_and_next() {
        // Same data as rz_feat/exp/week_transition.js
        let subjects = ["MAT", "CJL", "ANJ", "PRG", "SIT", "DBS"];
        let mut permanent = Vec::new();
        for d in 0..5i64 {
            for h in 1..=6i64 {
                let s = subjects[((d + h) % subjects.len() as i64) as usize];
                permanent.push(
                    l(d, h, s, &format!("Ucitel-{s}")).with_room(Some(&format!("U{}", 100 + h))),
                );
            }
        }
        type Patch = Box<dyn Fn(&mut Lesson)>;
        let week = |start: &str, patches: &[(i64, i64, Patch)]| -> Vec<Lesson> {
            permanent
                .iter()
                .map(|base| {
                    let mut lesson = base.clone();
                    lesson.date = add_days(start, base.day);
                    if let Some((_, _, patch)) = patches
                        .iter()
                        .find(|(d, h, _)| *d == base.day && *h == base.hour)
                    {
                        patch(&mut lesson);
                        lesson.changed = true;
                    }
                    lesson
                })
                .collect()
        };
        let a45 = week(
            "2026-11-02",
            &[
                (
                    2,
                    3,
                    Box::new(|x: &mut Lesson| x.teacher = "Ucitel-SUPL".into()),
                ),
                (3, 5, Box::new(|x: &mut Lesson| x.kind = "removed".into())),
                (
                    4,
                    2,
                    Box::new(|x: &mut Lesson| x.room = Some("U999".into())),
                ),
            ],
        );
        let n46old = week(
            "2026-11-09",
            &[(
                1,
                4,
                Box::new(|x: &mut Lesson| x.room = Some("U555".into())),
            )],
        );
        let a46 = week(
            "2026-11-09",
            &[
                (
                    1,
                    4,
                    Box::new(|x: &mut Lesson| x.room = Some("U555".into())),
                ),
                (
                    0,
                    1,
                    Box::new(|x: &mut Lesson| x.teacher = "Ucitel-NOVY".into()),
                ),
            ],
        );
        let n47 = week("2026-11-16", &[]);

        // without weeks the comparison of different weeks reports 5 (the old behaviour)
        let strip = |lessons: &[Lesson]| -> Vec<Lesson> {
            lessons
                .iter()
                .cloned()
                .map(|mut x| {
                    x.date = None;
                    x
                })
                .collect()
        };
        assert_eq!(detect(&strip(&a45), &strip(&a46)).len(), 5);

        let prev = Snapshot {
            lessons: a45.clone(),
            week_start: Some("2026-11-02".into()),
        };
        let prev_next = Snapshot {
            lessons: n46old.clone(),
            week_start: Some("2026-11-09".into()),
        };
        let actual =
            select_comparison_baseline("Actual", Some("2026-11-09"), Some(&prev), Some(&prev_next));
        let base = actual.baseline.expect("baseline");
        let changes = detect(&base.lessons, &a46);
        let got: Vec<String> = changes
            .iter()
            .map(|c| format!("{} {}-{}", c.kind, c.day, c.hour))
            .collect();
        assert_eq!(got, ts(&["substitution 0-1"]));
        assert!(changes[0].description.contains("Ucitel-CJL → Ucitel-NOVY"));

        let prev_n = Snapshot {
            lessons: n46old.clone(),
            week_start: Some("2026-11-09".into()),
        };
        let next = select_comparison_baseline("Next", Some("2026-11-16"), Some(&prev_n), None);
        assert_eq!(next.baseline, None);
        assert!(detect_timetable_changes(
            &n46old,
            &n47,
            &json!({"type": "Class", "scheduleType": "Next"}),
            &DetectOptions::default(),
            now()
        )
        .is_empty());
    }

    fn add_days(iso: &str, days: i64) -> Option<String> {
        crate::bakalari_parser::add_days_iso(iso, days)
    }

    // ─── texty notifikací ───────────────────────────────────────────────────

    #[test]
    fn summary_reports_exact_hidden_count() {
        let changes = vec![ch(0, 1), ch(0, 2), ch(0, 3), ch(0, 4), ch(0, 5), ch(1, 1)];
        assert_eq!(
            create_change_summary(&changes),
            "Po 1.h: M1 odpadla; Po 2.h: M2 odpadla; Út 1.h: M1 odpadla; a 3 další změny"
        );
    }

    #[test]
    fn summary_czech_plurals_and_counts() {
        assert_eq!(
            create_change_summary(&[ch(0, 1), ch(1, 1), ch(2, 1)]),
            "Po 1.h: M1 odpadla; Út 1.h: M1 odpadla; St 1.h: M1 odpadla"
        );
        assert!(
            create_change_summary(&[ch(0, 1), ch(1, 1), ch(2, 1), ch(3, 1)])
                .ends_with("; a 1 další změna")
        );
        let seven: Vec<Change> = (1..=7).map(|h| ch(0, h)).collect();
        assert!(create_change_summary(&seven).ends_with("; a 5 dalších změn"));

        let many: Vec<Change> = (0..23).map(|i| ch(i % 5, 1 + i / 5)).collect();
        let s = create_change_summary(&many);
        let shown = s.split("; ").filter(|p| p.contains(".h:")).count();
        let hidden: usize = s
            .rsplit("a ")
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(shown + hidden, 23);
    }

    #[test]
    fn summary_all_change_types_and_unknown_type() {
        let lesson = Lesson {
            teacher: "J. Nová".into(),
            room: Some("B2".into()),
            ..l(0, 2, "Fyzika", "")
        };
        let mk = |kind: &str, d: Option<ChangeDetail>| change(kind, 0, 2, lesson.clone(), d);
        let one = |c: Change| create_change_summary(&[c]);
        assert_eq!(
            one(mk(
                "substitution",
                Some(detail("teacher", None, Some("P. Malý"), "substitution"))
            )),
            "Po 2.h: Fyzika - supluje P. Malý"
        );
        assert_eq!(
            one(mk(
                "room_change",
                Some(detail("room", None, Some("C3"), "room_change"))
            )),
            "Po 2.h: Fyzika - učebna C3"
        );
        assert_eq!(one(mk("lesson_added", None)), "Po 2.h: Přidána Fyzika");
        assert_eq!(
            one(mk(
                "subject_change",
                Some(detail("subject", None, Some("Chemie"), "subject_change"))
            )),
            "Po 2.h: Změna na Chemie"
        );
        assert_eq!(
            one(mk(
                "type_change",
                Some(detail("type", None, Some("absent"), "type_change"))
            )),
            "Po 2.h: Fyzika - absence"
        );
        assert_eq!(
            one(mk(
                "type_change",
                Some(detail("type", None, Some("removed"), "type_change"))
            )),
            "Po 2.h: Fyzika odpadla"
        );
        assert_eq!(create_change_summary(&[mk("unknown_type", None)]), "");
        assert!(!is_describable_change(&mk("unknown_type", None)));
    }

    #[test]
    fn detailed_text_with_dates_and_old_to_new_values() {
        let lesson = |date: Option<&str>| Lesson {
            teacher: "J. Nová".into(),
            room: Some("B2".into()),
            ..l(0, 1, "Fyzika", "").with_date(date)
        };
        let mut room = change(
            "room_change",
            1,
            3,
            lesson(Some("2026-11-10")),
            Some(detail("room", Some("A1"), Some("B2"), "room_change")),
        );
        room.day_name = "Út".into();
        let mut subst = change(
            "substitution",
            0,
            1,
            lesson(Some("2026-11-09")),
            Some(detail(
                "teacher",
                Some("P. Malý"),
                Some("J. Nová"),
                "substitution",
            )),
        );
        subst.day_name = "Po".into();
        let mut added = change("lesson_added", 0, 7, lesson(Some("2026-11-09")), None);
        added.day_name = "Po".into();
        let mut subj = change(
            "subject_change",
            1,
            4,
            lesson(Some("2026-11-10")),
            Some(detail(
                "subject",
                Some("Chemie"),
                Some("Fyzika"),
                "subject_change",
            )),
        );
        subj.day_name = "Út".into();
        let mut removed = change("lesson_removed", 2, 1, lesson(None), None);
        removed.day_name = "St".into();

        let text = create_detailed_change_summary(
            &[room, subst, added, subj, removed],
            DETAILED_BODY_MAX_BYTES,
        );
        assert_eq!(
            text,
            [
                "Po 9. 11.:",
                "  1.h: Fyzika - P. Malý → J. Nová",
                "  7.h: Přidána Fyzika (J. Nová)",
                "",
                "Út 10. 11.:",
                "  3.h: Fyzika - učebna A1 → B2",
                "  4.h: Chemie → Fyzika",
                "",
                "St:",
                "  1.h: Fyzika odpadla",
            ]
            .join("\n")
        );
    }

    #[test]
    fn detailed_text_is_cut_to_whole_lines() {
        let many: Vec<Change> = (0..200)
            .map(|i| {
                let lesson = l(i % 5, i, &format!("Předmět s dlouhým názvem číslo {i}"), "");
                change("lesson_removed", i % 5, i, lesson, None)
            })
            .collect();
        let text = create_detailed_change_summary(&many, DETAILED_BODY_MAX_BYTES);
        assert!(
            bytes(&text) <= DETAILED_BODY_MAX_BYTES,
            "{} B",
            bytes(&text)
        );
        let shown = text
            .lines()
            .filter(|line| line.starts_with("  ") && line.contains(".h: "))
            .count();
        let hidden_part = text.rsplit("… a ").next().unwrap();
        let hidden: usize = hidden_part.split(' ').next().unwrap().parse().unwrap();
        assert_eq!(shown + hidden, 200);

        let small = create_detailed_change_summary(&many, 300);
        assert!(bytes(&small) <= 300);
        assert!(small.contains("\n\n… a "), "{small}");
        assert!(
            small.ends_with("dalších změn")
                || small.ends_with("další změna")
                || small.ends_with("další změny"),
            "{small}"
        );
        assert!(bytes(&create_detailed_change_summary(&many, 10)) <= 10);
    }

    #[test]
    fn fcm_data_message_fits_with_200_changes() {
        assert_eq!(FCM_MAX_PAYLOAD_BYTES, 4096);
        let many: Vec<Change> = (0..200)
            .map(|i| {
                let lesson = l(i % 5, i, &format!("Žluťoučký kůň {i}"), "");
                change("lesson_removed", i % 5, i, lesson, None)
            })
            .collect();
        let mut data = BTreeMap::new();
        data.insert("type".to_string(), "timetable_change".to_string());
        data.insert(
            "title".to_string(),
            "4.A AKTUÁLNÍ: Změny v rozvrhu".to_string(),
        );
        data.insert("body".to_string(), create_change_summary(&many));
        data.insert(
            "detailedBody".to_string(),
            create_detailed_change_summary(&many, DETAILED_BODY_MAX_BYTES),
        );
        assert!(serde_json::to_string(&data).unwrap().len() <= FCM_SAFE_DATA_BYTES);

        let mut huge = data.clone();
        huge.insert(
            "detailedBody".into(),
            create_detailed_change_summary(&many, 50_000),
        );
        assert!(serde_json::to_string(&huge).unwrap().len() > FCM_MAX_PAYLOAD_BYTES);
        let fitted = fit_fcm_data_payload(&huge, FCM_SAFE_DATA_BYTES);
        assert!(serde_json::to_string(&fitted).unwrap().len() <= FCM_SAFE_DATA_BYTES);
        assert_eq!(fitted["title"], data["title"]);
        assert!(fitted["detailedBody"].ends_with('…'));
        assert!(huge["detailedBody"]
            .starts_with(&fitted["detailedBody"][..fitted["detailedBody"].len() - ELLIPSIS.len()]));

        // a small payload is unchanged
        assert_eq!(fit_fcm_data_payload(&data, FCM_SAFE_DATA_BYTES), data);
        // when shortening detailedBody is not enough, body is shortened too
        let mut long = BTreeMap::new();
        long.insert("title".to_string(), "t".to_string());
        long.insert("body".to_string(), "š".repeat(5000));
        long.insert("detailedBody".to_string(), "x".repeat(5000));
        let cut = fit_fcm_data_payload(&long, 1000);
        assert!(serde_json::to_string(&cut).unwrap().len() <= 1000);
    }

    #[test]
    fn truncate_to_bytes_respects_code_points_and_line_breaks() {
        let text = "Řádek jedna\nŘádek dva 😀 a ještě dál";
        for max in 0..bytes(text) + 2 {
            let out = truncate_to_bytes(text, max);
            assert!(
                bytes(&out) <= max || (max == 0 && out.is_empty()),
                "max {max}"
            );
            assert!(!out.contains('\u{FFFD}'));
        }
        assert_eq!(truncate_to_bytes(text, 1000), text);
        assert_eq!(truncate_to_bytes(text, 25), "Řádek jedna\n…");
        assert_eq!(truncate_to_bytes(text, 30), "Řádek jedna\nŘádek dva …");
    }

    // ─── matice přechodů jedné hodiny (bez filtru předvoleb) ────────────────

    const PERMANENT_SUBJECT: &str = "Matematika";

    /// Lesson of the matrix (day 0, hour 3, room U15, group '').
    fn ml(subject: &str, teacher: &str) -> Lesson {
        Lesson {
            hour: 3,
            date: Some(W.into()),
            room: Some("U15".into()),
            group: Some(String::new()),
            ..l(0, 3, subject, teacher)
        }
    }

    fn class_snapshot(page: &[Lesson]) -> Vec<Lesson> {
        let permanent = vec![ml(PERMANENT_SUBJECT, "Mgr. A").with_date(None)];
        add_removed_lessons_from_permanent(page, &permanent, Some(W), &[])
    }

    /// Class states of one hour; (name, page). The name is the JS state name.
    fn class_states() -> Vec<(&'static str, Vec<Lesson>)> {
        vec![
            ("běžná", vec![ml("Matematika", "Mgr. A")]),
            ("odpadlá", vec![]),
            ("suplovaná", vec![ml("Matematika", "Mgr. B").with_changed()]),
            ("jiný předmět", vec![ml("Fyzika", "Mgr. C").with_changed()]),
            (
                "jiná učebna",
                vec![Lesson {
                    room: Some("U20".into()),
                    ..ml("Matematika", "Mgr. A").with_changed()
                }],
            ),
            (
                "jiný předmět, stejný vyučující",
                vec![ml("Fyzika", "Mgr. A").with_changed()],
            ),
        ]
    }

    const CLASS_TRANSITIONS: [(&str, &str); 30] = [
        ("běžná", "odpadlá"),
        ("běžná", "suplovaná"),
        ("běžná", "jiný předmět"),
        ("běžná", "jiná učebna"),
        ("běžná", "jiný předmět, stejný vyučující"),
        ("odpadlá", "běžná"),
        ("odpadlá", "suplovaná"),
        ("odpadlá", "jiný předmět"),
        ("odpadlá", "jiná učebna"),
        ("odpadlá", "jiný předmět, stejný vyučující"),
        ("suplovaná", "běžná"),
        ("suplovaná", "odpadlá"),
        ("suplovaná", "jiný předmět"),
        ("suplovaná", "jiná učebna"),
        ("suplovaná", "jiný předmět, stejný vyučující"),
        ("jiný předmět", "běžná"),
        ("jiný předmět", "odpadlá"),
        ("jiný předmět", "suplovaná"),
        ("jiný předmět", "jiná učebna"),
        ("jiný předmět", "jiný předmět, stejný vyučující"),
        ("jiná učebna", "běžná"),
        ("jiná učebna", "odpadlá"),
        ("jiná učebna", "suplovaná"),
        ("jiná učebna", "jiný předmět"),
        ("jiná učebna", "jiný předmět, stejný vyučující"),
        ("jiný předmět, stejný vyučující", "běžná"),
        ("jiný předmět, stejný vyučující", "odpadlá"),
        ("jiný předmět, stejný vyučující", "suplovaná"),
        ("jiný předmět, stejný vyučující", "jiný předmět"),
        ("jiný předmět, stejný vyučující", "jiná učebna"),
    ];

    #[test]
    fn class_matrix_covers_every_transition() {
        let names: Vec<&str> = class_states().iter().map(|(n, _)| *n).collect();
        let mut wanted = Vec::new();
        for from in &names {
            for to in &names {
                if from != to {
                    wanted.push(format!("{from} → {to}"));
                }
            }
        }
        let mut have: Vec<String> = CLASS_TRANSITIONS
            .iter()
            .map(|(f, t)| format!("{f} → {t}"))
            .collect();
        wanted.sort();
        have.sort();
        assert_eq!(have, wanted);
    }

    #[test]
    fn class_transitions_report_once_per_lesson_and_are_idempotent() {
        let states = class_states();
        let page = |name: &str| {
            states
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, p)| p.clone())
                .unwrap()
        };
        for (from, to) in CLASS_TRANSITIONS {
            let before = class_snapshot(&page(from));
            let after = class_snapshot(&page(to));
            let changes = detect_week("Class", &before, &after);
            // at most one message about the lesson itself plus one about its room
            assert!(
                changes.iter().filter(|c| c.kind != "room_change").count() <= 1,
                "{from} → {to}"
            );
            assert!(
                changes.iter().filter(|c| c.kind == "room_change").count() <= 1,
                "{from} → {to}"
            );
            // another run over the same state reports nothing
            assert!(
                detect_week("Class", &after, &class_snapshot(&page(to))).is_empty(),
                "{from} → {to}"
            );
        }
    }

    #[test]
    fn class_cancellation_called_off_then_substituted_types() {
        let states = class_states();
        let page = |name: &str| {
            states
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, p)| p.clone())
                .unwrap()
        };
        let cancelled = class_snapshot(&page("odpadlá"));
        let kinds = |to: &str| {
            types(&detect_week(
                "Class",
                &cancelled,
                &class_snapshot(&page(to)),
            ))
        };
        assert_eq!(kinds("běžná"), ts(&["lesson_restored"]));
        assert_eq!(kinds("suplovaná"), ts(&["lesson_restored"]));
        assert_eq!(kinds("jiný předmět"), ts(&["lesson_replaced"]));
        assert_eq!(
            kinds("jiná učebna"),
            ts(&["lesson_restored", "room_change"])
        );
    }

    #[test]
    fn class_whole_class_cancelled_then_group_lessons_each_get_one() {
        let before = class_snapshot(&[]);
        let after = class_snapshot(&[
            ml("Fyzika", "Mgr. C")
                .with_group(Some("1.sk"))
                .with_room(Some("U20")),
            ml("Chemie", "Mgr. D").with_group(Some("2.sk")),
        ]);
        let changes = detect_week("Class", &before, &after);
        let mut got: Vec<String> = changes
            .iter()
            .map(|c| format!("{} {}", c.kind, c.lesson.group.clone().unwrap_or_default()))
            .collect();
        got.sort();
        assert_eq!(
            got,
            ts(&[
                "lesson_replaced 1.sk",
                "lesson_replaced 2.sk",
                "room_change 1.sk"
            ])
        );
        let group2: Vec<Change> = changes
            .into_iter()
            .filter(|c| c.lesson.group.as_deref() == Some("2.sk"))
            .collect();
        assert_eq!(
            create_change_summary(&group2),
            "Po 3.h: Chemie (Mgr. D) místo odpadlé hodiny Matematika"
        );
    }

    #[test]
    fn class_added_lesson_stays_added_unless_it_replaces_a_cancelled_one() {
        let extra = ml("Seminář", "Mgr. E").with_group(Some("")).clone();
        let extra = Lesson { hour: 8, ..extra };
        let base = class_snapshot(&[ml("Matematika", "Mgr. A")]);
        let added = detect_week(
            "Class",
            &base,
            &class_snapshot(&[ml("Matematika", "Mgr. A"), extra.clone()]),
        );
        assert_eq!(types(&added), ts(&["lesson_added"]));
        let removed = detect_week(
            "Class",
            &class_snapshot(&[ml("Matematika", "Mgr. A"), extra.clone()]),
            &base,
        );
        assert_eq!(types(&removed), ts(&["lesson_removed"]));

        let second = detect_week(
            "Class",
            &base,
            &class_snapshot(&[
                ml("Matematika", "Mgr. A"),
                ml("Fyzika", "Mgr. C").with_group(Some("1.sk")),
            ]),
        );
        assert_eq!(types(&second), ts(&["lesson_added"]));

        let both = detect_week(
            "Class",
            &class_snapshot(&[]),
            &class_snapshot(&[
                ml("Matematika", "Mgr. A"),
                ml("Fyzika", "Mgr. C").with_group(Some("1.sk")),
            ]),
        );
        assert_eq!(types(&both), ts(&["lesson_added", "lesson_restored"]));

        let absent = detect_week(
            "Class",
            &class_snapshot(&[]),
            &class_snapshot(&[ml("Exkurze", "")
                .with_kind("absent")
                .with_group(Some("1.sk"))]),
        );
        assert_eq!(types(&absent), ts(&["lesson_added"]));
    }

    /// Teacher/room states: the lesson of the class (group 2.A) as seen from a teacher or a room.
    fn view_states() -> Vec<(&'static str, Vec<Lesson>)> {
        let atom = ml("MAT", "A. Učitel")
            .with_kind("removed")
            .with_room(None)
            .with_group(Some("2.A"))
            .with_changed();
        let own = ml("Matematika", "Mgr. A").with_group(Some("2.A"));
        let other = ml("Fyzika", "Mgr. A").with_group(Some("3.B"));
        vec![
            ("běžná", vec![own.clone()]),
            ("odpadlá (přeškrtnutá)", vec![atom.clone()]),
            (
                "odpadlá (přeškrtnutá, bez třídy)",
                vec![Lesson {
                    group: None,
                    ..atom.clone()
                }],
            ),
            ("odpadlá (zmizela)", vec![]),
            ("jiná třída místo zrušené", vec![other.clone()]),
            ("jiná třída vedle zrušené", vec![atom, other]),
            (
                "jiná učebna",
                vec![Lesson {
                    room: Some("U20".into()),
                    ..own
                }],
            ),
        ]
    }

    const VIEW_TRANSITIONS: [(&str, &str); 12] = [
        ("běžná", "odpadlá (přeškrtnutá)"),
        ("běžná", "odpadlá (přeškrtnutá, bez třídy)"),
        ("běžná", "odpadlá (zmizela)"),
        ("běžná", "jiná učebna"),
        ("odpadlá (přeškrtnutá)", "běžná"),
        ("odpadlá (přeškrtnutá)", "jiná učebna"),
        ("odpadlá (přeškrtnutá)", "jiná třída místo zrušené"),
        ("odpadlá (přeškrtnutá)", "jiná třída vedle zrušené"),
        ("odpadlá (přeškrtnutá, bez třídy)", "běžná"),
        ("jiná třída vedle zrušené", "odpadlá (přeškrtnutá)"),
        ("jiná třída místo zrušené", "odpadlá (zmizela)"),
        ("odpadlá (zmizela)", "běžná"),
    ];

    #[test]
    fn teacher_and_room_transitions_report_once_and_are_idempotent() {
        let states = view_states();
        let page = |name: &str| {
            states
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, p)| p.clone())
                .unwrap()
        };
        for kind in ["Teacher", "Room"] {
            for (from, to) in VIEW_TRANSITIONS {
                let changes = detect_week(kind, &page(from), &page(to));
                assert!(
                    changes.iter().filter(|c| c.kind != "room_change").count() <= 1,
                    "{kind} {from} → {to}"
                );
                assert!(
                    changes.iter().filter(|c| c.kind == "room_change").count() <= 1,
                    "{kind} {from} → {to}"
                );
                assert!(
                    detect_week(kind, &page(to), &page(to)).is_empty(),
                    "{kind} {from} → {to}"
                );
            }
        }
    }

    #[test]
    fn room_moved_after_cancellation_is_reported_with_restore() {
        // the cancelled entry knew its room (U15); the lesson is back in U20
        let cancelled: Vec<Lesson> = states_page("odpadlá (přeškrtnutá)")
            .into_iter()
            .map(|l| Lesson {
                room: Some("U15".into()),
                ..l
            })
            .collect();
        let changes = detect_week("Teacher", &cancelled, &states_page("jiná učebna"));
        assert_eq!(types(&changes), ts(&["lesson_restored", "room_change"]));
        assert_eq!(
            create_change_summary(&changes),
            "Po 3.h: Matematika se koná (zrušení odvoláno); Po 3.h: Matematika - učebna U20"
        );
    }

    fn states_page(name: &str) -> Vec<Lesson> {
        view_states()
            .into_iter()
            .find(|(n, _)| *n == name)
            .map(|(_, p)| p)
            .unwrap()
    }

    // ─── check of the detailed summary and small helpers ────────────────────

    #[test]
    fn parse_ymd_accepts_only_iso_dates() {
        assert_eq!(parse_ymd("2026-11-09"), Some((11, 9)));
        assert_eq!(parse_ymd("2026-1-09"), None);
        assert_eq!(parse_ymd(""), None);
    }

    #[test]
    fn change_serializes_with_js_keys() {
        let c = change(
            "substitution",
            0,
            1,
            l(0, 1, "M", "A"),
            Some(detail("teacher", Some("A"), Some("B"), "substitution")),
        );
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["type"], "substitution");
        assert_eq!(v["dayName"], "Po");
        assert_eq!(
            v["change"],
            json!({"field": "teacher", "oldValue": "A", "newValue": "B", "type": "substitution"})
        );
        let no_change =
            serde_json::to_value(change("lesson_added", 0, 1, l(0, 1, "M", "A"), None)).unwrap();
        assert!(no_change.get("change").is_none());
        let restored = ChangeDetail {
            substitute: Some("B".into()),
            ..detail("type", Some("removed"), Some("normal"), "lesson_restored")
        };
        let v = serde_json::to_value(&restored).unwrap();
        assert_eq!(v["substitute"], "B");
        assert!(v.get("cancelled").is_none());
    }
}

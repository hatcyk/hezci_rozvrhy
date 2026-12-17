//! Change detector: compares timetable snapshots and detects the changes that
//! are reported to the users (port of `backend/change-detector.js`).

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::fmt::Write as _;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::bakalari_parser::{
    js_number_to_string, monday_of, standardize_group_name, ChangeInfo, Lesson,
};
use crate::collate::locale_compare;
use crate::js_compat::js_trim;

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
///
/// Reading one is lenient (`Change::from_stored`): documents written by an older
/// prefetch or by hand may lack `lesson`, `change`, `day` or `hour`, or carry them
/// with another JSON type, and the Node sender still puts them into words.
#[derive(Debug, Clone, PartialEq, Serialize)]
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
    /// Set only for a change read from a document whose `day` or `hour` is not a
    /// whole number (missing, null, text, a fraction): the texts use the stored values,
    /// and `day` / `hour` above are then 0. Never set by `detect_timetable_changes`.
    #[serde(skip)]
    pub stored_position: Option<StoredPosition>,
}

/// `day` and `hour` of a stored change that are not both whole numbers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StoredPosition {
    /// `day` as stored; None when it is missing or null.
    pub day: Option<Value>,
    /// `hour` as stored; None when it is missing or null.
    pub hour: Option<Value>,
}

impl<'de> Deserialize<'de> for Change {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Change::from_stored(&value)
            .ok_or_else(|| serde::de::Error::custom("a stored change must be a JSON object"))
    }
}

impl Change {
    /// Reads one entry of the `changes` array of a stored change document the way the
    /// Node sender reads it: only `type` decides whether it can be put into words
    /// (`is_describable_change`); every other field may be missing or of another type
    /// and is then read as JS reads it (`change.lesson || {}`, `change.change?.newValue`,
    /// `String(value)`). None only for an entry that is not a JSON object.
    pub fn from_stored(value: &Value) -> Option<Change> {
        let entry = value.as_object()?;
        let field = |key: &str| entry.get(key).filter(|v| !v.is_null());
        let (day, hour) = (field("day"), field("hour"));
        let (whole_day, whole_hour) = (day.and_then(whole_number), hour.and_then(whole_number));
        let stored_position = (whole_day.is_none() || whole_hour.is_none()).then(|| StoredPosition {
            day: day.cloned(),
            hour: hour.cloned(),
        });
        Some(Change {
            kind: field("type").and_then(Value::as_str).unwrap_or_default().to_string(),
            timetable: field("timetable").cloned().unwrap_or(Value::Null),
            lesson: field("lesson").map_or_else(|| normalized_lesson(&Value::Null), stored_lesson),
            day: whole_day.unwrap_or(0),
            day_name: truthy_text(field("dayName")),
            hour: whole_hour.unwrap_or(0),
            change: field("change").and_then(stored_detail),
            description: truthy_text(field("description")),
            timestamp: truthy_text(field("timestamp")),
            stored_position,
        })
    }

    /// The `day` data field of a notification: JS `String(day != null ? day : '')`.
    pub fn day_data(&self) -> String {
        match self.day_position() {
            Position::Whole(day) => day.to_string(),
            Position::Missing => String::new(),
            Position::Other(value) => js_text(value),
        }
    }

    fn day_position(&self) -> Position<'_> {
        match &self.stored_position {
            None => Position::Whole(self.day),
            Some(stored) => Position::of(stored.day.as_ref()),
        }
    }

    fn hour_position(&self) -> Position<'_> {
        match &self.stored_position {
            None => Position::Whole(self.hour),
            Some(stored) => Position::of(stored.hour.as_ref()),
        }
    }
}

/// A JSON number without a fractional part, as an integer.
fn whole_number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9.0e18)
            .map(|f| f as i64)
    })
}

/// JS truthiness of an optional JSON value (`undefined` = None).
fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// JS `String(value)` of a JSON value, except that null is "" and an object is ""
/// (JS writes "null" and "[object Object]", nothing a notification should say).
fn js_text(value: &Value) -> String {
    match value {
        Value::Null | Value::Object(_) => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), js_number_to_string),
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(js_text).collect::<Vec<_>>().join(","),
    }
}

/// `value || ''` written out: the text of a truthy value, "" otherwise.
fn truthy_text(value: Option<&Value>) -> String {
    match value {
        Some(v) if js_truthy(Some(v)) => js_text(v),
        _ => String::new(),
    }
}

/// `value || null` written out: the text of a truthy value.
fn truthy_opt_text(value: Option<&Value>) -> Option<String> {
    value.filter(|v| js_truthy(Some(v))).map(js_text)
}

/// The lesson of a stored change: as stored when it reads as a `Lesson`, otherwise
/// field by field (a lesson that is not an object reads like `{}`).
fn stored_lesson(value: &Value) -> Lesson {
    if !value.is_object() {
        return normalized_lesson(&Value::Null);
    }
    Lesson::deserialize(value).unwrap_or_else(|_| normalized_lesson(value))
}

/// A lesson read field by field: missing or unreadable fields get their empty value.
fn normalized_lesson(value: &Value) -> Lesson {
    let field = |key: &str| value.get(key).filter(|v| !v.is_null());
    Lesson {
        day: field("day").and_then(whole_number).unwrap_or(0),
        day_name: truthy_text(field("dayName")),
        date: truthy_opt_text(field("date")),
        hour: field("hour").and_then(whole_number).unwrap_or(0),
        subject: truthy_text(field("subject")),
        teacher: truthy_text(field("teacher")),
        room: truthy_opt_text(field("room")),
        group: truthy_opt_text(field("group")),
        theme: truthy_opt_text(field("theme")),
        kind: field("type").and_then(Value::as_str).unwrap_or("normal").to_string(),
        changed: js_truthy(field("changed")),
        change_info: field("changeInfo").and_then(|info| ChangeInfo::deserialize(info).ok()),
    }
}

/// The `change` object of a stored change: None when it is not an object
/// (JS `change.change?.newValue` is then undefined).
fn stored_detail(value: &Value) -> Option<ChangeDetail> {
    let detail = value.as_object()?;
    ChangeDetail::deserialize(value).ok().or_else(|| {
        let field = |key: &str| detail.get(key).filter(|v| !v.is_null());
        Some(ChangeDetail {
            field: truthy_text(field("field")),
            old_value: truthy_opt_text(field("oldValue")),
            new_value: truthy_opt_text(field("newValue")),
            kind: truthy_text(field("type")),
            cancelled: field("cancelled").map(|v| js_truthy(Some(v))),
            substitute: truthy_opt_text(field("substitute")),
        })
    })
}

/// `day` or `hour` of a change as the notification texts see it.
#[derive(Debug, Clone, Copy)]
enum Position<'a> {
    Whole(i64),
    /// Missing or null in the stored document.
    Missing,
    /// Anything else a stored document had: text, a fraction, a boolean, ...
    Other(&'a Value),
}

impl<'a> Position<'a> {
    fn of(value: Option<&'a Value>) -> Self {
        match value {
            None => Position::Missing,
            Some(v) => whole_number(v).map_or(Position::Other(v), Position::Whole),
        }
    }

    /// Number the changes are ordered by: JS `(value ?? 99) - ...`. What JS cannot turn
    /// into a number (NaN, which would make the JS comparator inconsistent) goes last too.
    fn order(self) -> f64 {
        let number = match self {
            Position::Whole(n) => n as f64,
            Position::Missing => 99.0,
            Position::Other(v) => js_to_number(v).unwrap_or(99.0),
        };
        if number == 0.0 { 0.0 } else { number } // -0 orders like 0
    }
}

/// JS `Number(value)` for the values a stored day or hour may have; None for NaN.
fn js_to_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) => {
            let text = js_trim(s);
            match text {
                "" => Some(0.0),
                "Infinity" | "+Infinity" => Some(f64::INFINITY),
                "-Infinity" => Some(f64::NEG_INFINITY),
                _ if text.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-')) => {
                    text.parse().ok()
                }
                _ => None,
            }
        }
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// A stored change of a timetable snapshot with its week (`weekStart`, 'YYYY-MM-DD' Monday).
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

/// Trim + lowercase for comparison (the JS null-safe `norm`; callers pass "" for null).
/// The trim is JavaScript's (U+FEFF is whitespace, U+0085 is not).
fn norm(value: &str) -> String {
    js_trim(value).to_lowercase()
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

/// A lesson with the normalized values the detector compares, computed once per run
/// (the JS code normalizes them again on every comparison).
struct Prepared<'a> {
    lesson: &'a Lesson,
    subject: String,
    teacher: String,
    room: String,
    /// `standardize_slot_group` of the group.
    group: String,
}

/// `groups` remembers the standardized group of every group text seen in the run
/// (a timetable has a handful of groups, each on many lessons).
fn prepare<'a>(lessons: &'a [Lesson], groups: &mut HashMap<Option<&'a str>, String>) -> Vec<Prepared<'a>> {
    lessons
        .iter()
        .map(|lesson| Prepared {
            lesson,
            subject: norm(&lesson.subject),
            teacher: norm(&lesson.teacher),
            room: norm(lesson_room(lesson)),
            group: groups
                .entry(lesson.group.as_deref())
                .or_insert_with_key(|group| standardize_slot_group(*group))
                .clone(),
        })
        .collect()
}

fn same_subject(a: &Prepared, b: &Prepared) -> bool {
    a.subject == b.subject
}

fn same_teacher(a: &Prepared, b: &Prepared) -> bool {
    !a.teacher.is_empty() && a.teacher == b.teacher
}

fn same_lesson(a: &Prepared, b: &Prepared) -> bool {
    same_subject(a, b) && same_teacher(a, b)
}

/// "Live" = taking place (normal or absent), as opposed to a cancelled ("removed") entry.
fn same_state(a: &Prepared, b: &Prepared) -> bool {
    (a.lesson.kind != "removed") == (b.lesson.kind != "removed")
}

/// The pairing passes, from the most to the least certain match.
const PAIRING_PASSES: usize = 8;

fn pass_matches(pass: usize, a: &Prepared, b: &Prepared) -> bool {
    match pass {
        0 => same_lesson(a, b) && lesson_type(a.lesson) == lesson_type(b.lesson),
        1 => same_state(a, b) && same_lesson(a, b),
        2 => same_state(a, b) && same_subject(a, b),
        3 => same_state(a, b) && same_teacher(a, b),
        4 => same_state(a, b),
        5 => same_lesson(a, b),
        6 => same_subject(a, b),
        _ => true,
    }
}

/// The lessons of every slot paired between the old and new snapshot (indices into
/// the prepared old / new lessons), all slots in one set of vectors.
#[derive(Default)]
struct Pairing {
    pairs: Vec<(usize, usize)>,
    removed: Vec<usize>,
    added: Vec<usize>,
    /// Per slot, the end of its entries in `pairs`, `removed` and `added`.
    ends: Vec<(usize, usize, usize)>,
    // scratch of `pair_slot_lessons`
    old_used: Vec<bool>,
    new_used: Vec<bool>,
}

impl Pairing {
    /// `(pairs, removed, added)` of every slot, in slot order.
    fn slots(&self) -> impl Iterator<Item = (&[(usize, usize)], &[usize], &[usize])> + '_ {
        let mut start = (0, 0, 0);
        self.ends.iter().map(move |&end| {
            let slot = (
                &self.pairs[start.0..end.0],
                &self.removed[start.1..end.1],
                &self.added[start.2..end.2],
            );
            start = end;
            slot
        })
    }
}

/// Pair the lessons of one slot between the old and new snapshot, from the most
/// to the least certain match, and append the result as the next slot of `pairing`.
fn pair_slot_lessons(old_list: &[usize], new_list: &[usize], olds: &[Prepared], news: &[Prepared], pairing: &mut Pairing) {
    match (old_list, new_list) {
        // The last pass pairs anything: one lesson on each side is always one pair.
        ([old], [new]) => pairing.pairs.push((*old, *new)),
        (old, []) => pairing.removed.extend_from_slice(old),
        ([], new) => pairing.added.extend_from_slice(new),
        _ => {
            let Pairing { pairs, removed, added, old_used, new_used, .. } = pairing;
            old_used.clear();
            old_used.resize(old_list.len(), false);
            new_used.clear();
            new_used.resize(new_list.len(), false);
            for pass in 0..PAIRING_PASSES {
                for (oi, &old) in old_list.iter().enumerate() {
                    if old_used[oi] {
                        continue;
                    }
                    let found = new_list
                        .iter()
                        .enumerate()
                        .find(|&(ni, &new)| !new_used[ni] && pass_matches(pass, &olds[old], &news[new]));
                    if let Some((ni, &new)) = found {
                        old_used[oi] = true;
                        new_used[ni] = true;
                        pairs.push((old, new));
                    }
                }
            }
            removed.extend(old_list.iter().zip(old_used.iter()).filter(|(_, used)| !**used).map(|(&i, _)| i));
            added.extend(new_list.iter().zip(new_used.iter()).filter(|(_, used)| !**used).map(|(&i, _)| i));
        }
    }
    pairing.ends.push((pairing.pairs.len(), pairing.removed.len(), pairing.added.len()));
}

/// The lesson is back in another room than the cancelled one had.
fn room_change_after_cancellation(cancelled: &Prepared, lesson: &Prepared) -> Option<ChangeDetail> {
    if cancelled.room.is_empty() || cancelled.room == lesson.room {
        return None;
    }
    Some(ChangeDetail {
        field: "room".into(),
        old_value: cancelled.lesson.room.clone(),
        new_value: lesson.lesson.room.clone(),
        kind: "room_change".into(),
        cancelled: None,
        substitute: None,
    })
}

/// Compare two lessons of the SAME slot and detect what changed.
fn detect_lesson_changes(old: &Prepared, new: &Prepared) -> Vec<ChangeDetail> {
    let mut changes = Vec::new();
    let (old_lesson, new_lesson) = (old.lesson, new.lesson);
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
        if let Some(moved) = room_change_after_cancellation(old, new) {
            changes.push(moved);
        }
        return changes;
    }
    // Active lesson: a changed subject is a swapped lesson, not also a teacher change.
    if old.subject != new.subject {
        let replaced = old.teacher != new.teacher;
        let (field, kind) = if replaced { ("lesson", "lesson_replaced") } else { ("subject", "subject_change") };
        changes.push(ChangeDetail {
            field: field.into(),
            old_value: Some(old_lesson.subject.clone()),
            new_value: Some(new_lesson.subject.clone()),
            kind: kind.into(),
            cancelled: None,
            substitute: None,
        });
    } else if old.teacher != new.teacher {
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
    if old.room != new.room {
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

/// The cancelled lesson (index into `olds`) a newly appeared lesson stands in for, or None.
fn cancelled_predecessor(
    lesson: &Prepared,
    old_at_hour: &[usize],
    olds: &[Prepared],
    revived: &[bool],
    by_group: bool,
) -> Option<usize> {
    if !takes_place(lesson.lesson) {
        return None;
    }
    let concerned: Vec<usize> = old_at_hour
        .iter()
        .copied()
        .filter(|&old| {
            let old_group = &olds[old].group;
            !by_group || *old_group == lesson.group || old_group.is_empty() || lesson.group.is_empty()
        })
        .collect();
    if concerned.is_empty()
        || concerned
            .iter()
            .any(|&old| olds[old].lesson.kind != "removed" || revived[old])
    {
        return None;
    }
    concerned
        .iter()
        .copied()
        .find(|&old| olds[old].subject == lesson.subject)
        .or_else(|| concerned.first().copied())
}

/// Changes of a lesson that appeared where a cancelled one was.
fn changes_after_cancellation(cancelled: &Prepared, lesson: &Prepared) -> Vec<ChangeDetail> {
    let mut changes = Vec::new();
    if cancelled.subject == lesson.subject {
        let substitute = !cancelled.teacher.is_empty()
            && !lesson.teacher.is_empty()
            && cancelled.teacher != lesson.teacher;
        changes.push(ChangeDetail {
            field: "type".into(),
            old_value: Some("removed".into()),
            new_value: Some(lesson_type(lesson.lesson).into()),
            kind: "lesson_restored".into(),
            cancelled: None,
            substitute: substitute.then(|| lesson.lesson.teacher.clone()),
        });
    } else {
        changes.push(ChangeDetail {
            field: "lesson".into(),
            old_value: Some(cancelled.lesson.subject.clone()),
            new_value: Some(lesson.lesson.subject.clone()),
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

/// Slot of a lesson: day, hour and normalized group. Lessons are matched between
/// the old and new snapshot by slot, not by content.
type SlotKey<'a> = (i64, i64, &'a str);

/// Lessons of both snapshots by slot. The slots are numbered in first-seen order,
/// old snapshot first; slot `s` has the old lessons `old[old_start[s]..old_start[s + 1]]`
/// (in snapshot order), the new ones likewise.
struct SlotTable {
    slots: usize,
    old: Vec<usize>,
    old_start: Vec<usize>,
    new: Vec<usize>,
    new_start: Vec<usize>,
}

impl SlotTable {
    fn new<'p>(olds: &'p [Prepared<'_>], news: &'p [Prepared<'_>]) -> Self {
        let mut ids: HashMap<SlotKey<'p>, usize> = HashMap::with_capacity(olds.len() + news.len());
        let mut slot_of = |prepared: &'p Prepared<'_>| -> usize {
            let next = ids.len();
            *ids.entry((prepared.lesson.day, prepared.lesson.hour, prepared.group.as_str())).or_insert(next)
        };
        let old_slot: Vec<usize> = olds.iter().map(&mut slot_of).collect();
        let new_slot: Vec<usize> = news.iter().map(&mut slot_of).collect();
        let slots = ids.len();
        let (old, old_start) = bucket(&old_slot, slots);
        let (new, new_start) = bucket(&new_slot, slots);
        Self { slots, old, old_start, new, new_start }
    }

    fn old_of(&self, slot: usize) -> &[usize] {
        &self.old[self.old_start[slot]..self.old_start[slot + 1]]
    }

    fn new_of(&self, slot: usize) -> &[usize] {
        &self.new[self.new_start[slot]..self.new_start[slot + 1]]
    }
}

/// The positions `0..slot_of.len()` grouped by slot, in order within a slot,
/// with the start of every slot (a counting sort).
fn bucket(slot_of: &[usize], slots: usize) -> (Vec<usize>, Vec<usize>) {
    let mut start = vec![0usize; slots + 1];
    for &slot in slot_of {
        start[slot + 1] += 1;
    }
    for slot in 0..slots {
        start[slot + 1] += start[slot];
    }
    let mut next = start[..slots].to_vec();
    let mut members = vec![0usize; slot_of.len()];
    for (position, &slot) in slot_of.iter().enumerate() {
        members[next[slot]] = position;
        next[slot] += 1;
    }
    (members, start)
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
fn or_str<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.is_empty() {
        fallback
    } else {
        value
    }
}

/// `Option` variant of the JS `||`: a missing or empty value falls back.
fn opt_or<'a>(value: Option<&'a str>, fallback: &'a str) -> &'a str {
    value.filter(|v| !v.is_empty()).unwrap_or(fallback)
}

/// Chronological order (day, hour, group) so summaries read like the timetable:
/// the positions of `changes` in that order. Stable, like `Array.prototype.sort`.
/// The group is only standardized for changes of the same day and hour, as the
/// short-circuit of the JS comparator does, and at most once per change.
fn chronological_order(changes: &[Change]) -> Vec<usize> {
    let mut groups: Vec<Option<String>> = Vec::new();
    let mut order: Vec<usize> = (0..changes.len()).collect();
    order.sort_by(|&a, &b| {
        let (first, second) = (&changes[a], &changes[b]);
        first
            .day_position()
            .order()
            .total_cmp(&second.day_position().order())
            .then_with(|| first.hour_position().order().total_cmp(&second.hour_position().order()))
            .then_with(|| {
                // the same group text standardizes to the same group
                if first.lesson.group == second.lesson.group {
                    return Ordering::Equal;
                }
                if groups.is_empty() {
                    groups.resize(changes.len(), None);
                }
                for i in [a, b] {
                    if groups[i].is_none() {
                        groups[i] = Some(standardize_slot_group(changes[i].lesson.group.as_deref()));
                    }
                }
                let (first, second) = (groups[a].as_deref().unwrap_or(""), groups[b].as_deref().unwrap_or(""));
                if first == second { Ordering::Equal } else { locale_compare(first, second) }
            })
    });
    order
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
            stored_position: None,
        };

    let mut groups = HashMap::new();
    let olds = prepare(old_data, &mut groups);
    let news = prepare(new_data, &mut groups);
    let table = SlotTable::new(&olds, &news);

    // Pair every slot first: whether an "added" lesson stands in for a cancelled
    // one depends on the whole hour.
    let mut pairing = Pairing::default();
    for slot in 0..table.slots {
        pair_slot_lessons(table.old_of(slot), table.new_of(slot), &olds, &news, &mut pairing);
    }

    // A metadata without a type (or a Class) matches lessons by group.
    let by_group = match metadata.get("type") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty() || s == "Class",
        Some(other) => !js_truthy(Some(other)),
    };

    let mut revived = vec![false; olds.len()];
    for &(old, new) in &pairing.pairs {
        if olds[old].lesson.kind == "removed" && takes_place(news[new].lesson) {
            revived[old] = true;
        }
    }

    // Old lessons by (day, hour), in snapshot order within an hour; built for the first added lesson.
    let mut by_hour: Option<Vec<usize>> = None;
    let mut changes = Vec::new();
    for (pairs, removed, added) in pairing.slots() {
        // A lesson that was already cancelled and has now disappeared is not news.
        for &old in removed {
            let lesson = olds[old].lesson;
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
        for &new in added {
            let added = &news[new];
            if added.lesson.kind == "removed" {
                continue;
            }
            let by_hour = by_hour.get_or_insert_with(|| {
                let mut index: Vec<usize> = (0..olds.len()).collect();
                index.sort_by_key(|&old| (olds[old].lesson.day, olds[old].lesson.hour));
                index
            });
            let hour = (added.lesson.day, added.lesson.hour);
            let first = by_hour.partition_point(|&old| (olds[old].lesson.day, olds[old].lesson.hour) < hour);
            let end = by_hour.partition_point(|&old| (olds[old].lesson.day, olds[old].lesson.hour) <= hour);
            let hour_lessons = &by_hour[first..end];
            match cancelled_predecessor(added, hour_lessons, &olds, &revived, by_group) {
                None => changes.push(make(
                    "lesson_added",
                    added.lesson,
                    format!("Přidána hodina: {} ({})", added.lesson.subject, added.lesson.teacher),
                    None,
                )),
                Some(cancelled) => {
                    let cancelled = &olds[cancelled];
                    for detail in changes_after_cancellation(cancelled, added) {
                        let description = describe_lesson_change(&detail, cancelled.lesson, added.lesson);
                        let kind = detail.kind.clone();
                        changes.push(make(&kind, added.lesson, description, Some(detail)));
                    }
                }
            }
        }
        for &(old, new) in pairs {
            let (old, new) = (&olds[old], &news[new]);
            for detail in detect_lesson_changes(old, new) {
                let description = describe_lesson_change(&detail, old.lesson, new.lesson);
                let kind = detail.kind.clone();
                changes.push(make(&kind, new.lesson, description, Some(detail)));
            }
        }
    }

    let order = chronological_order(&changes);
    let mut unsorted: Vec<Option<Change>> = changes.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| unsorted[i].take()).collect()
}

// ───────────────────────────────────────────────────────────────────────────
// Notification texts
// ───────────────────────────────────────────────────────────────────────────

/// JS `dayLabelOf`: the stored day name, else the label of the day index, else the day as text.
fn day_label_of(change: &Change) -> Cow<'_, str> {
    if !change.day_name.is_empty() {
        return Cow::Borrowed(&change.day_name);
    }
    let label_at = |index: &str| index.parse::<usize>().ok().filter(|i| i.to_string() == index).and_then(|i| DAY_LABELS.get(i));
    match change.day_position() {
        Position::Whole(day) => usize::try_from(day)
            .ok()
            .and_then(|i| DAY_LABELS.get(i))
            .map_or_else(|| Cow::Owned(day.to_string()), |label| Cow::Borrowed(*label)),
        Position::Missing => Cow::Borrowed(""),
        // `DAY_LABELS["1"]` is "Út" in JS as well
        Position::Other(Value::String(text)) => match label_at(text) {
            Some(label) => Cow::Borrowed(*label),
            None => Cow::Borrowed(text.as_str()),
        },
        Position::Other(value) => Cow::Owned(js_text(value)),
    }
}

/// Key of the day groups: JS `change.day ?? dayLabelOf(change)` as a `Map` key
/// (the number 1 and the text "1" are different keys).
#[derive(Debug, PartialEq)]
enum DayKey<'a> {
    Number(f64),
    Text(Cow<'a, str>),
}

fn day_key(change: &Change) -> DayKey<'_> {
    match change.day_position() {
        Position::Whole(day) => DayKey::Number(day as f64),
        Position::Missing => DayKey::Text(day_label_of(change)),
        Position::Other(Value::Number(n)) => DayKey::Number(n.as_f64().unwrap_or_default()),
        Position::Other(Value::String(text)) => DayKey::Text(Cow::Borrowed(text.as_str())),
        Position::Other(value) => DayKey::Text(Cow::Owned(js_text(value))),
    }
}

/// `${change.hour}` of the texts. A missing (or null) hour is written "?": Node
/// prints the words "undefined" / "null" there.
fn push_hour(out: &mut String, change: &Change) {
    match change.hour_position() {
        Position::Whole(hour) => {
            let _ = write!(out, "{hour}");
        }
        Position::Missing => out.push('?'),
        Position::Other(value) => out.push_str(&js_text(value)),
    }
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
fn push_with_teacher(out: &mut String, subject: &str, teacher: &str) {
    out.push_str(subject);
    if !teacher.is_empty() {
        out.push_str(" (");
        out.push_str(teacher);
        out.push(')');
    }
}

/// `lesson_replaced`; a change without its `change` object is worded from the lesson alone.
fn push_replaced_text(out: &mut String, detail: Option<&ChangeDetail>, lesson: &Lesson) {
    let replacement = opt_or(detail.and_then(|d| d.new_value.as_deref()), &lesson.subject);
    let original = detail.and_then(|d| d.old_value.as_deref()).unwrap_or("");
    // A lesson put where a cancelled one was: say so, the reader was told "odpadla".
    if detail.is_some_and(|d| d.cancelled == Some(true)) {
        let mut text = String::new();
        push_with_teacher(&mut text, replacement, &lesson.teacher);
        text.push_str(" místo odpadlé hodiny ");
        text.push_str(original);
        out.push_str(js_trim(&text));
        return;
    }
    out.push_str(original);
    out.push_str(" → ");
    push_with_teacher(out, replacement, &lesson.teacher);
}

fn push_restored_text(out: &mut String, detail: Option<&ChangeDetail>, lesson: &Lesson) {
    out.push_str(&lesson.subject);
    match detail.and_then(|d| d.substitute.as_deref()).filter(|s| !s.is_empty()) {
        Some(sub) => {
            out.push_str(" se koná, supluje ");
            out.push_str(sub);
            out.push_str(" (zrušení odvoláno)");
        }
        None => out.push_str(" se koná (zrušení odvoláno)"),
    }
}

/// Appends the one-line text of a change for the notification body (without the
/// time prefix). False, and nothing appended, for a type this version does not know.
/// Documents written by an older prefetch may lack `lesson` or `change`.
fn push_short_change_text(out: &mut String, change: &Change) -> bool {
    let lesson = &change.lesson;
    let subject = lesson.subject.as_str();
    let detail = change.change.as_ref();
    let new_value = detail.and_then(|d| d.new_value.as_deref());
    let parts: [&str; 3] = match change.kind.as_str() {
        "lesson_removed" => [subject, " odpadla", ""],
        "type_change" if new_value == Some("absent") => [subject, " - absence", ""],
        "type_change" => [subject, " odpadla", ""],
        "substitution" => [subject, " - supluje ", opt_or(new_value, opt_or(Some(&lesson.teacher), "?"))],
        "room_change" => [subject, " - učebna ", opt_or(new_value, opt_or(lesson.room.as_deref(), "žádná"))],
        "lesson_added" => ["Přidána ", subject, ""],
        "subject_change" => ["Změna na ", opt_or(new_value, subject), ""],
        "lesson_replaced" => {
            push_replaced_text(out, detail, lesson);
            return true;
        }
        "lesson_restored" => {
            push_restored_text(out, detail, lesson);
            return true;
        }
        _ => return false,
    };
    parts.iter().for_each(|part| out.push_str(part));
    true
}

/// Appends the detailed line (old → new values) for the expandable notification.
/// False, and nothing appended, for a type this version does not know. A value a
/// stored document lacks is written as empty text (Node writes "undefined").
fn push_detailed_change_text(out: &mut String, change: &Change) -> bool {
    let lesson = &change.lesson;
    let subject = lesson.subject.as_str();
    let detail = change.change.as_ref();
    let old_value = detail.and_then(|d| d.old_value.as_deref());
    let new_value = detail.and_then(|d| d.new_value.as_deref());
    let parts: [&str; 5] = match change.kind.as_str() {
        "type_change" if new_value == Some("absent") => [subject, " - absence", "", "", ""],
        "type_change" | "lesson_removed" => [subject, " odpadla", "", "", ""],
        "substitution" => [subject, " - ", old_value.unwrap_or(""), " → ", opt_or(new_value, &lesson.teacher)],
        "room_change" => [
            subject,
            " - učebna ",
            opt_or(old_value, "žádná"),
            " → ",
            opt_or(new_value, opt_or(lesson.room.as_deref(), "žádná")),
        ],
        "lesson_added" => ["Přidána ", subject, " (", &lesson.teacher, ")"],
        "subject_change" => [old_value.unwrap_or(""), " → ", opt_or(new_value, subject), "", ""],
        "lesson_replaced" => {
            push_replaced_text(out, detail, lesson);
            return true;
        }
        "lesson_restored" => {
            push_restored_text(out, detail, lesson);
            return true;
        }
        _ => return false,
    };
    parts.iter().for_each(|part| out.push_str(part));
    true
}

/// Can this change be put into words? False for a type this version does not know.
pub fn is_describable_change(change: &Change) -> bool {
    push_short_change_text(&mut String::new(), change)
}

/// Changes of one day, in chronological order.
struct DayGroup<'a> {
    label: Cow<'a, str>,
    date: Option<&'a str>,
    /// The day key (JS `change.day ?? dayLabelOf(change)`).
    key: DayKey<'a>,
    /// Positions of its changes in `DayGroups::changes`.
    changes: Range<usize>,
}

/// Changes grouped by day; the days in the order of their first change.
struct DayGroups<'a> {
    days: Vec<DayGroup<'a>>,
    /// All changes in chronological order, the changes of one day next to each other.
    changes: Vec<(usize, &'a Change)>,
}

impl<'a> DayGroups<'a> {
    fn changes_of(&self, day: &DayGroup<'a>) -> impl Iterator<Item = &'a Change> + '_ {
        self.changes[day.changes.clone()].iter().map(|(_, change)| *change)
    }
}

/// Changes grouped by day in chronological order.
fn group_by_day(changes: &[Change]) -> DayGroups<'_> {
    let order = chronological_order(changes);
    let mut days: Vec<DayGroup<'_>> = Vec::new();
    let mut placed: Vec<(usize, &Change)> = Vec::with_capacity(order.len());
    for index in order {
        let change = &changes[index];
        let key = day_key(change);
        let day = match days.iter().position(|day| day.key == key) {
            Some(day) => day,
            None => {
                days.push(DayGroup {
                    label: day_label_of(change),
                    date: change.lesson.date.as_deref(),
                    key,
                    changes: 0..0,
                });
                days.len() - 1
            }
        };
        days[day].changes.end += 1;
        placed.push((day, change));
    }
    // Stable, and already sorted unless the changes of a day are not next to each other.
    placed.sort_by_key(|(day, _)| *day);
    let mut start = 0;
    for day in &mut days {
        let count = day.changes.end;
        day.changes = start..start + count;
        start += count;
    }
    DayGroups { days, changes: placed }
}

/// Summary for the notification body: at most 2 changes per day and 3 in total,
/// the rest is summarized as "a N další(ch) změn(y)".
pub fn create_change_summary(changes: &[Change]) -> String {
    let grouped = group_by_day(changes);
    let mut out = String::with_capacity(160);
    let mut shown = 0usize;
    let mut describable = 0usize;

    for day in &grouped.days {
        let mut shown_today = 0usize;
        for change in grouped.changes_of(day) {
            if shown_today < MAX_PER_DAY && shown < MAX_TOTAL {
                let start = out.len();
                if shown > 0 {
                    out.push_str("; ");
                }
                out.push_str(&day.label);
                out.push(' ');
                push_hour(&mut out, change);
                out.push_str(".h: ");
                if !push_short_change_text(&mut out, change) {
                    out.truncate(start);
                    continue;
                }
                shown += 1;
                shown_today += 1;
                describable += 1;
            } else if is_describable_change(change) {
                describable += 1;
            }
        }
    }

    let hidden = describable - shown;
    if hidden > 0 {
        out.push_str("; a ");
        out.push_str(&more_changes_text(hidden));
    }
    out
}

/// "Po 9. 11." from the day label and a 'YYYY-MM-DD' date, or the label alone.
fn push_day_header(out: &mut String, day: &DayGroup<'_>) {
    out.push_str(&day.label);
    if let Some((month, date)) = day.date.and_then(parse_ymd) {
        let _ = write!(out, " {date}. {month}.");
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
    // Byte offsets of the code point boundaries: the prefix of `n` code points is `text[..ends[n]]`.
    let ends: Vec<usize> = text
        .char_indices()
        .map(|(at, _)| at)
        .chain(std::iter::once(text.len()))
        .collect();
    let chars = ends.len() - 1;
    let mut candidate = String::with_capacity(text.len() + ELLIPSIS.len());
    let mut fits = |count: usize| {
        candidate.clear();
        candidate.push_str(&text[..ends[count]]);
        candidate.push_str(ELLIPSIS);
        measure(&candidate) <= max_bytes
    };
    let mut lo = 0usize;
    let mut hi = chars;
    while lo < hi {
        // longest prefix that still fits together with the ellipsis
        let mid = (lo + hi).div_ceil(2);
        if fits(mid) {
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
    let mut prefix = text[..ends[lo]].to_string();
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
    let grouped = group_by_day(changes);
    // The whole text; the parts are kept as byte ranges of it for the cut below.
    let mut full = String::with_capacity(256);
    let mut headers: Vec<(Range<usize>, Range<usize>)> = Vec::new(); // (header, its lines)
    let mut lines: Vec<Range<usize>> = Vec::new();
    for day in &grouped.days {
        let day_start = full.len();
        if !headers.is_empty() {
            full.push_str("\n\n");
        }
        let header_start = full.len();
        push_day_header(&mut full, day);
        full.push(':');
        let header = header_start..full.len();
        let first_line = lines.len();
        for change in grouped.changes_of(day) {
            let line_mark = full.len();
            full.push('\n');
            let line_start = full.len();
            full.push_str("  ");
            push_hour(&mut full, change);
            full.push_str(".h: ");
            if push_detailed_change_text(&mut full, change) {
                lines.push(line_start..full.len());
            } else {
                full.truncate(line_mark);
            }
        }
        if lines.len() == first_line {
            // a day without a describable change is left out
            full.truncate(day_start);
        } else {
            headers.push((header, first_line..lines.len()));
        }
    }
    if utf8_len(&full) <= max_bytes {
        return full;
    }

    let total = lines.len();
    let footer_for = |hidden: usize| format!("\n\n{ELLIPSIS} a {}", more_changes_text(hidden));
    // the longest possible footer; may be negative for a tiny limit
    let budget = max_bytes as i64 - utf8_len(&footer_for(total)) as i64;
    let mut text = String::new();
    let mut used: i64 = 0;
    let mut shown = 0usize;
    'outer: for (header, day_lines) in &headers {
        let header = &full[header.clone()];
        for (i, line) in lines[day_lines.clone()].iter().enumerate() {
            let line = &full[line.clone()];
            let head_len = if i == 0 {
                let separator = if shown == 0 { 0 } else { 2 };
                separator + header.len() + 1
            } else {
                1
            };
            let len = (head_len + line.len()) as i64;
            if used + len > budget {
                break 'outer;
            }
            if i == 0 {
                if shown > 0 {
                    text.push_str("\n\n");
                }
                text.push_str(header);
            }
            text.push('\n');
            text.push_str(line);
            used += len;
            shown += 1;
        }
    }

    text.push_str(&footer_for(total - shown));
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
            stored_position: None,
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

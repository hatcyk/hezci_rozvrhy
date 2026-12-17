//! Aggregates (S3): port of `backend/aggregates.js`.
//!
//! Small summary documents computed by prefetch from the timetables it already
//! holds in memory, so the client reads one document instead of 16 class or
//! 28 room timetables:
//!   aggregates/changes_Actual|Next    - all changed / cancelled / absent lessons of all classes
//!   aggregates/freeRooms_Actual|Next  - for every day x hour the rooms without a lesson
//!
//! Output documents keep the Node field names (camelCase) and field order.
//! Timestamps are passed in as strings (`generated_at`), the caller formats `Clock::now()`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bakalari_parser::{Lesson, add_days_iso};
use crate::collate::compare_czech_numeric;

/// Working week, Monday = 0 .. Friday = 4.
const WEEK_DAYS: [i64; 5] = [0, 1, 2, 3, 4];

/// A class or room timetable as seen by the aggregates (`{ id, name, weekStart, lessons }` in Node).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimetableSnapshot {
    pub id: String,
    /// Display name; an empty name falls back to `id` where the output needs a name.
    #[serde(default)]
    pub name: String,
    /// Monday of the week the timetable describes ('YYYY-MM-DD'), when known.
    #[serde(default)]
    pub week_start: Option<String>,
    #[serde(default)]
    pub lessons: Vec<Lesson>,
}

/// Kind of a changed entry; serialized as "changed", "removed" or "absent".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Changed,
    Removed,
    Absent,
}

/// One entry of `aggregates/changes_*`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeItem {
    pub class_id: String,
    pub class_name: String,
    pub hour: i64,
    pub group: Option<String>,
    pub subject: String,
    pub teacher: String,
    pub room: Option<String>,
    pub kind: ChangeKind,
    pub description: String,
}

/// One working day of `aggregates/changes_*`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeDay {
    pub day: i64,
    pub date: Option<String>,
    pub items: Vec<ChangeItem>,
}

/// Document `aggregates/changes_{Actual|Next}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangesAggregate {
    pub week_start: Option<String>,
    pub generated_at: String,
    pub days: Vec<ChangeDay>,
}

/// A room listed in `aggregates/freeRooms_*`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomRef {
    pub id: String,
    pub name: String,
}

/// Document `aggregates/freeRooms_{Actual|Next}`.
///
/// `free` is keyed by "day-hour" (for example "0-3"). It is a `BTreeMap`: Firestore
/// does not keep map key order, so the stored document is the same either way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FreeRoomsAggregate {
    pub week_start: Option<String>,
    pub generated_at: String,
    pub rooms: Vec<RoomRef>,
    pub free: BTreeMap<String, Vec<String>>,
}

/// Week of a snapshot; an empty string counts as unknown (JS `weekStart || null`).
fn week_of(snap: &TimetableSnapshot) -> Option<&str> {
    snap.week_start.as_deref().filter(|week| !week.is_empty())
}

/// Non-empty string as an owned value (JS `value || null`).
fn non_empty(value: Option<&str>) -> Option<String> {
    value.filter(|text| !text.is_empty()).map(str::to_string)
}

/// The week the aggregate describes: the most common `weekStart` of the snapshots.
/// A snapshot from another week (e.g. its download failed and an old one is kept)
/// would put another week's lessons on the board, so such snapshots are left out.
/// On a tie a known week wins; among known weeks of equal count the first one seen wins.
pub fn dominant_week_start(snapshots: &[TimetableSnapshot]) -> Option<String> {
    // (week, count) in first-seen order, like the insertion order of the JS Map
    let mut counts: Vec<(Option<&str>, usize)> = Vec::new();
    for snap in snapshots {
        let week = week_of(snap);
        match counts.iter_mut().find(|(known, _)| *known == week) {
            Some(entry) => entry.1 += 1,
            None => counts.push((week, 1)),
        }
    }

    let mut best: Option<&str> = None;
    let mut best_count: Option<usize> = None;
    for (week, count) in counts {
        let better = best_count.is_none_or(|current| count > current)
            || (Some(count) == best_count && best.is_none() && week.is_some());
        if better {
            best = week;
            best_count = Some(count);
        }
    }
    best.map(str::to_string)
}

/// Name in the output: the display name, or the id when the name is empty
/// (JS `String(snap.name || snap.id)`).
fn display_name(snap: &TimetableSnapshot) -> &str {
    if snap.name.is_empty() { &snap.id } else { &snap.name }
}

/// Rank of every name in the order of `Intl.Collator('cs', { numeric: true })`
/// (`collate::compare_czech_numeric`). Names the collator finds equal ("01" and "1")
/// share a rank, so a stable sort by rank gives exactly the order of a stable sort
/// with the collator, but the collator runs once per pair of distinct names instead
/// of once per comparison of the items carrying them.
struct NameRanks<'a> {
    ranks: HashMap<&'a str, u32>,
}

impl<'a> NameRanks<'a> {
    fn new(names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut distinct: Vec<&'a str> = names.into_iter().collect();
        distinct.sort_unstable();
        distinct.dedup();
        distinct.sort_by(|a, b| compare_czech_numeric(a, b));
        let mut ranks = HashMap::with_capacity(distinct.len());
        let mut rank = 0u32;
        for (i, name) in distinct.iter().enumerate() {
            if i > 0 && compare_czech_numeric(distinct[i - 1], name) != Ordering::Equal {
                rank += 1;
            }
            ranks.insert(*name, rank);
        }
        Self { ranks }
    }

    fn rank(&self, name: &str) -> u32 {
        self.ranks.get(name).copied().unwrap_or(0)
    }
}

/// Sort key of a change item: the JS `byName(className) || hour || byName(group)`.
type ItemKey = (u32, i64, u32);

/// `aggregates/changes_{Actual|Next}`.
/// Lessons that are changed, removed or absent of every snapshot of the dominant week,
/// grouped by working day and sorted by class name, hour and group.
pub fn build_changes_aggregate(
    class_snapshots: &[TimetableSnapshot],
    generated_at: &str,
) -> ChangesAggregate {
    let week_start = dominant_week_start(class_snapshots);

    // (day index, snapshot, lesson) of every entry, in input order
    let mut entries: Vec<(usize, &TimetableSnapshot, &Lesson)> = Vec::new();
    for snap in class_snapshots {
        if week_of(snap) != week_start.as_deref() {
            continue;
        }
        for lesson in &snap.lessons {
            let relevant = lesson.changed || lesson.kind == "removed" || lesson.kind == "absent";
            // weekend or unknown day index: no bucket
            match usize::try_from(lesson.day) {
                Ok(day) if relevant && day < WEEK_DAYS.len() => entries.push((day, snap, lesson)),
                _ => {}
            }
        }
    }

    let classes = NameRanks::new(entries.iter().map(|(_, snap, _)| display_name(snap)));
    let groups = NameRanks::new(
        entries.iter().map(|(_, _, lesson)| lesson.group.as_deref().unwrap_or("")),
    );
    // (rank of the class name, hour, rank of the group) of each item, per day
    let mut keyed: Vec<Vec<(ItemKey, ChangeItem)>> = vec![Vec::new(); WEEK_DAYS.len()];
    for (day, snap, lesson) in entries {
        let class_name = display_name(snap);
        let group = lesson.group.as_deref().unwrap_or("");
        let key = (classes.rank(class_name), lesson.hour, groups.rank(group));
        keyed[day].push((
            key,
            ChangeItem {
                class_id: snap.id.clone(),
                class_name: class_name.to_string(),
                hour: lesson.hour,
                group: non_empty(lesson.group.as_deref()),
                subject: lesson.subject.clone(),
                teacher: lesson.teacher.clone(),
                room: non_empty(lesson.room.as_deref()),
                kind: change_kind(lesson),
                description: lesson
                    .change_info
                    .as_ref()
                    .map(|info| info.description.clone())
                    .unwrap_or_default(),
            },
        ));
    }

    let days = WEEK_DAYS
        .iter()
        .zip(keyed)
        .map(|(&day, mut items)| {
            // stable, like Array.prototype.sort
            items.sort_by_key(|(key, _)| *key);
            ChangeDay {
                day,
                date: week_start.as_deref().and_then(|week| add_days_iso(week, day)),
                items: items.into_iter().map(|(_, item)| item).collect(),
            }
        })
        .collect();

    ChangesAggregate {
        week_start,
        generated_at: generated_at.to_string(),
        days,
    }
}

fn change_kind(lesson: &Lesson) -> ChangeKind {
    match lesson.kind.as_str() {
        "removed" => ChangeKind::Removed,
        "absent" => ChangeKind::Absent,
        _ => ChangeKind::Changed,
    }
}

/// `aggregates/freeRooms_{Actual|Next}`.
///
/// A room is free in (day, hour) when its timetable has no lesson there that is not
/// `removed` (a cancelled lesson frees the room). Rooms without a timetable for the
/// dominant week are left out of `rooms` and `free` entirely: "we don't know" must
/// not look like "free". `hours` is the lesson-number raster; when empty it is
/// inferred from the lessons seen.
pub fn build_free_rooms_aggregate(
    room_snapshots: &[TimetableSnapshot],
    generated_at: &str,
    hours: &[i64],
) -> FreeRoomsAggregate {
    let week_start = dominant_week_start(room_snapshots);
    let mut known: Vec<&TimetableSnapshot> = room_snapshots
        .iter()
        .filter(|snap| week_of(snap) == week_start.as_deref())
        .collect();
    // JS sorts by `String(snap.name || '')`, not by the displayed fallback
    let names = NameRanks::new(known.iter().map(|snap| snap.name.as_str()));
    known.sort_by_key(|snap| names.rank(&snap.name));

    let hour_list: Vec<i64> = if hours.is_empty() {
        infer_hours(&known)
    } else {
        hours.to_vec()
    };

    // Busy slots of every room as a bit per (day, position of the hour in the raster).
    // A lesson outside the working week or the raster can never make a slot busy.
    let mut position: HashMap<i64, usize> = HashMap::with_capacity(hour_list.len());
    for (index, &hour) in hour_list.iter().enumerate() {
        position.entry(hour).or_insert(index);
    }
    let width = hour_list.len();
    let busy_of = |snap: &TimetableSnapshot| -> Vec<bool> {
        let mut busy = vec![false; WEEK_DAYS.len() * width];
        for lesson in snap.lessons.iter().filter(|lesson| lesson.kind != "removed") {
            let day = usize::try_from(lesson.day).ok().filter(|&day| day < WEEK_DAYS.len());
            if let (Some(day), Some(&at)) = (day, position.get(&lesson.hour)) {
                busy[day * width + at] = true;
            }
        }
        busy
    };
    // A later snapshot with the same id replaces the earlier one (as with a JS Map).
    let mut last_with_id: HashMap<&str, usize> = HashMap::with_capacity(known.len());
    for (index, snap) in known.iter().enumerate() {
        last_with_id.insert(snap.id.as_str(), index);
    }
    let busy: Vec<Vec<bool>> = known.iter().map(|snap| busy_of(snap)).collect();
    let busy_by_room: Vec<&[bool]> = known
        .iter()
        .map(|snap| busy[last_with_id[snap.id.as_str()]].as_slice())
        .collect();

    let mut free = BTreeMap::new();
    for (day_index, day) in WEEK_DAYS.iter().enumerate() {
        for &hour in &hour_list {
            let slot = day_index * width + position[&hour];
            let free_rooms: Vec<String> = known
                .iter()
                .zip(&busy_by_room)
                .filter(|(_, busy)| !busy[slot])
                .map(|(snap, _)| snap.id.clone())
                .collect();
            free.insert(format!("{day}-{hour}"), free_rooms);
        }
    }

    FreeRoomsAggregate {
        week_start,
        generated_at: generated_at.to_string(),
        rooms: known
            .iter()
            .map(|snap| RoomRef {
                id: snap.id.clone(),
                name: display_name(snap).to_string(),
            })
            .collect(),
        free,
    }
}

/// Fallback raster (pre-2026 pages have none): every hour between the first and last lesson seen.
fn infer_hours(snapshots: &[&TimetableSnapshot]) -> Vec<i64> {
    let seen = snapshots
        .iter()
        .flat_map(|snap| snap.lessons.iter().map(|lesson| lesson.hour));
    let (Some(min), Some(max)) = (seen.clone().min(), seen.max()) else {
        return Vec::new();
    };
    (min..=max).collect()
}

/// Order of `Object.keys(...).sort()`: UTF-16 code units. It equals the UTF-8 byte
/// order except between U+E000..U+FFFF and the characters above U+FFFF.
fn cmp_utf16(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.cmp(b)
    } else {
        a.encode_utf16().cmp(b.encode_utf16())
    }
}

/// JSON with sorted object keys (Firestore does not promise to keep map key order).
pub fn stable_stringify(value: &Value) -> String {
    let mut out = Vec::with_capacity(256);
    write_stable(&mut out, value);
    // Only JSON text written by serde_json and ASCII punctuation: always UTF-8.
    String::from_utf8(out).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

fn write_stable(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_stable(out, item);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let mut members: Vec<(&String, &Value)> = map.iter().collect();
            members.sort_by(|(a, _), (b, _)| cmp_utf16(a, b));
            out.push(b'{');
            for (i, (key, member)) in members.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_json(out, key);
                out.push(b':');
                write_stable(out, member);
            }
            out.push(b'}');
        }
        scalar => write_json(out, scalar),
    }
}

/// A string or scalar as JSON text (the escaping of `JSON.stringify`).
fn write_json<T: Serialize + ?Sized>(out: &mut Vec<u8>, value: &T) {
    // Writing a string or scalar into a Vec cannot fail.
    let _ = serde_json::to_writer(&mut *out, value);
}

/// Same content apart from `generatedAt`, so no write is needed.
/// A missing or null document never matches.
pub fn same_aggregate_content(a: Option<&Value>, b: Option<&Value>) -> bool {
    let (Some(a), Some(b)) = (a.filter(|v| !v.is_null()), b.filter(|v| !v.is_null())) else {
        return false;
    };
    match (a.as_object(), b.as_object()) {
        (Some(a), Some(b)) => stable_stringify_without_generated_at(a) == stable_stringify_without_generated_at(b),
        _ => stable_stringify(a) == stable_stringify(b),
    }
}

/// `stable_stringify` of an object without its top-level `generatedAt`.
fn stable_stringify_without_generated_at(map: &serde_json::Map<String, Value>) -> String {
    let mut out = Vec::with_capacity(256);
    let mut members: Vec<(&String, &Value)> = map.iter().filter(|(key, _)| key.as_str() != "generatedAt").collect();
    members.sort_by(|(a, _), (b, _)| cmp_utf16(a, b));
    out.push(b'{');
    for (i, (key, member)) in members.into_iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_json(&mut out, key);
        out.push(b':');
        write_stable(&mut out, member);
    }
    out.push(b'}');
    String::from_utf8(out).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bakalari_parser::{ChangeInfo, DAY_NAMES};
    use serde_json::json;

    const GEN: &str = "2026-11-09T06:00:00.000Z";
    const WEEK: &str = "2026-11-09";

    fn lesson(day: i64, hour: i64) -> Lesson {
        Lesson {
            day,
            day_name: DAY_NAMES.get(day as usize).copied().unwrap_or("").to_string(),
            date: None,
            hour,
            subject: "Matematika".to_string(),
            teacher: "Ing. Jana Cvičná".to_string(),
            room: Some("A101".to_string()),
            group: None,
            theme: None,
            kind: "atom".to_string(),
            changed: false,
            change_info: None,
        }
    }

    fn with_change(mut l: Lesson, description: &str) -> Lesson {
        l.changed = true;
        l.change_info = Some(ChangeInfo {
            raw: description.to_string(),
            description: description.to_string(),
        });
        l
    }

    fn snap(id: &str, name: &str, week: Option<&str>, lessons: Vec<Lesson>) -> TimetableSnapshot {
        TimetableSnapshot {
            id: id.to_string(),
            name: name.to_string(),
            week_start: week.map(str::to_string),
            lessons,
        }
    }

    #[test]
    fn changes_exact_shape_kinds_and_ordering() {
        let classes = vec![
            snap(
                "C10",
                "10.A",
                Some(WEEK),
                vec![Lesson {
                    teacher: "Mgr. Hana Náčrtová".to_string(),
                    ..with_change(lesson(0, 2), "Suplování")
                }],
            ),
            snap(
                "C2",
                "2.A",
                Some(WEEK),
                vec![
                    Lesson {
                        kind: "removed".to_string(),
                        subject: "Fyzika".to_string(),
                        group: Some("1.sk".to_string()),
                        ..with_change(lesson(0, 3), "Hodina odpadla")
                    },
                    Lesson {
                        kind: "absent".to_string(),
                        subject: "Exkurze".to_string(),
                        teacher: String::new(),
                        room: None,
                        ..with_change(lesson(0, 1), "exkurze (celý den)")
                    },
                    lesson(0, 1), // unchanged: not in the aggregate
                    with_change(lesson(4, 6), "Přesun z 7.9."),
                    with_change(lesson(5, 1), "sobota"), // outside the working week: ignored
                ],
            ),
        ];
        let agg = build_changes_aggregate(&classes, GEN);

        let top = serde_json::to_string(&agg).unwrap();
        assert!(top.starts_with(r#"{"weekStart":"2026-11-09","generatedAt":"#), "{top}");
        assert_eq!(agg.week_start.as_deref(), Some(WEEK));
        assert_eq!(agg.generated_at, GEN);
        let dates: Vec<(i64, Option<&str>)> = agg
            .days
            .iter()
            .map(|d| (d.day, d.date.as_deref()))
            .collect();
        assert_eq!(
            dates,
            vec![
                (0, Some("2026-11-09")),
                (1, Some("2026-11-10")),
                (2, Some("2026-11-11")),
                (3, Some("2026-11-12")),
                (4, Some("2026-11-13")),
            ]
        );

        // 2.A before 10.A (natural order), inside a class by hour
        let monday: Vec<String> = agg.days[0]
            .items
            .iter()
            .map(|i| format!("{}/{}/{}", i.class_name, i.hour, serde_json::to_value(i.kind).unwrap().as_str().unwrap_or("")))
            .collect();
        assert_eq!(monday, vec!["2.A/1/absent", "2.A/3/removed", "10.A/2/changed"]);
        assert_eq!(
            serde_json::to_value(&agg.days[0].items[1]).unwrap(),
            json!({
                "classId": "C2", "className": "2.A", "hour": 3, "group": "1.sk",
                "subject": "Fyzika", "teacher": "Ing. Jana Cvičná", "room": "A101",
                "kind": "removed", "description": "Hodina odpadla"
            })
        );
        assert_eq!(agg.days[0].items[0].room, None);
        assert_eq!(agg.days[4].items.len(), 1);
        assert!(agg.days[1..4].iter().all(|d| d.items.is_empty()));
    }

    #[test]
    fn changes_leave_out_snapshots_of_another_week() {
        let agg = build_changes_aggregate(
            &[
                snap("A", "1.A", Some(WEEK), vec![with_change(lesson(0, 1), "x")]),
                snap("B", "1.B", Some(WEEK), vec![with_change(lesson(0, 1), "x")]),
                snap("C", "1.C", Some("2026-11-02"), vec![with_change(lesson(0, 1), "stará")]),
            ],
            GEN,
        );
        let ids: Vec<&str> = agg.days[0].items.iter().map(|i| i.class_id.as_str()).collect();
        assert_eq!(ids, vec!["A", "B"]);

        // no snapshots: empty week with unknown dates
        let empty = build_changes_aggregate(&[], GEN);
        assert_eq!(empty.week_start, None);
        assert!(empty.days.iter().all(|d| d.date.is_none() && d.items.is_empty()));
    }

    #[test]
    fn dominant_week_start_most_common_prefers_known_on_tie() {
        let weeks = |list: &[Option<&str>]| -> Vec<TimetableSnapshot> {
            list.iter().map(|w| snap("x", "x", *w, vec![])).collect()
        };
        assert_eq!(
            dominant_week_start(&weeks(&[Some("a"), Some("b"), Some("b")])),
            Some("b".to_string())
        );
        assert_eq!(
            dominant_week_start(&weeks(&[None, Some("a")])),
            Some("a".to_string())
        );
        assert_eq!(dominant_week_start(&weeks(&[None, None, Some("a")])), None);
        assert_eq!(dominant_week_start(&weeks(&[])), None);
    }

    #[test]
    fn free_rooms_free_means_no_lesson_except_removed() {
        let rooms = vec![
            snap("R104", "A104", Some(WEEK), vec![
                lesson(0, 1),
                Lesson { kind: "removed".to_string(), ..lesson(0, 2) },
                Lesson { kind: "absent".to_string(), ..lesson(1, 1) },
            ]),
            snap("R20", "A20", Some(WEEK), vec![lesson(0, 2)]),
            snap("TV", "Tělocvična", Some(WEEK), vec![]),
            snap("OLD", "A999", Some("2026-11-02"), vec![]), // other week: unknown
        ];
        let agg = build_free_rooms_aggregate(&rooms, GEN, &[0, 1, 2]);

        let top = serde_json::to_string(&agg).unwrap();
        assert!(top.starts_with(r#"{"weekStart":"2026-11-09","generatedAt":"#), "{top}");
        assert_eq!(agg.week_start.as_deref(), Some(WEEK));
        assert_eq!(
            agg.rooms,
            vec![
                RoomRef { id: "R20".into(), name: "A20".into() },
                RoomRef { id: "R104".into(), name: "A104".into() },
                RoomRef { id: "TV".into(), name: "Tělocvična".into() },
            ]
        );
        assert_eq!(agg.free.len(), 5 * 3, "every day x hour of the raster");
        assert_eq!(agg.free["0-1"], vec!["R20", "TV"], "A104 has a lesson");
        assert_eq!(agg.free["0-2"], vec!["R104", "TV"], "cancelled lesson frees A104");
        assert_eq!(agg.free["1-1"], vec!["R20", "TV"], "only removed frees a room, absence does not");
        assert_eq!(agg.free["4-0"], vec!["R20", "R104", "TV"]);
        assert!(!top.contains("OLD"));
    }

    #[test]
    fn free_rooms_infer_hours_without_raster() {
        let agg = build_free_rooms_aggregate(
            &[snap("R", "R", Some(WEEK), vec![lesson(0, 2), lesson(3, 5)])],
            GEN,
            &[],
        );
        let day0: Vec<&str> = agg
            .free
            .keys()
            .filter(|k| k.starts_with("0-"))
            .map(String::as_str)
            .collect();
        assert_eq!(day0, vec!["0-2", "0-3", "0-4", "0-5"]);

        let none = build_free_rooms_aggregate(&[], GEN, &[]);
        assert!(none.free.is_empty());
        assert!(none.rooms.is_empty());
    }

    #[test]
    fn aggregate_size_for_a_whole_school_is_far_below_one_mib() {
        let mut seed: u64 = 42;
        let mut rnd = move || {
            seed = (seed * 1_103_515_245 + 12_345) % 2_147_483_648;
            seed as f64 / 2_147_483_648.0
        };
        let classes: Vec<TimetableSnapshot> = (0..16)
            .map(|c| {
                let name = format!("{}.{}", 1 + c % 4, ['A', 'B', 'C', 'D'][c / 4]);
                let lessons = (0..35)
                    .map(|i| {
                        let base = lesson(i as i64 % 5, 1 + i as i64 / 5);
                        if rnd() < 0.1 {
                            let mut l = with_change(
                                base,
                                "Suplování: Ing. Jana Cvičná za Mgr. Hana Náčrtová, učebna A104",
                            );
                            l.kind = if rnd() < 0.4 { "removed" } else { "atom" }.to_string();
                            l
                        } else {
                            base
                        }
                    })
                    .collect();
                snap(&format!("C{c}"), &name, Some(WEEK), lessons)
            })
            .collect();
        let rooms: Vec<TimetableSnapshot> = (0..28)
            .map(|r| {
                let lessons = (0..25)
                    .map(|_| lesson((rnd() * 5.0) as i64, (rnd() * 13.0) as i64))
                    .collect();
                snap(&format!("R{r}"), &format!("U{}", 100 + r), Some(WEEK), lessons)
            })
            .collect();

        let changes = serde_json::to_vec(&build_changes_aggregate(&classes, GEN)).unwrap();
        let hours: Vec<i64> = (0..13).collect();
        let free = serde_json::to_vec(&build_free_rooms_aggregate(&rooms, GEN, &hours)).unwrap();
        const ONE_MIB: usize = 1024 * 1024;
        assert!(changes.len() < 20 * 1024, "changes {} B", changes.len());
        assert!(free.len() < 30 * 1024, "freeRooms {} B", free.len());

        // worst case: every lesson of every class changed, still one document
        let worst: Vec<TimetableSnapshot> = classes
            .iter()
            .map(|c| TimetableSnapshot {
                lessons: c
                    .lessons
                    .iter()
                    .map(|l| with_change(l.clone(), &"x".repeat(200)))
                    .collect(),
                ..c.clone()
            })
            .collect();
        let worst_len = serde_json::to_vec(&build_changes_aggregate(&worst, GEN)).unwrap().len();
        assert!(worst_len < ONE_MIB / 4, "worst {worst_len} B");
    }

    #[test]
    fn same_aggregate_content_ignores_generated_at_and_key_order() {
        let a = build_free_rooms_aggregate(
            &[snap("R", "R", Some(WEEK), vec![lesson(0, 1)])],
            GEN,
            &[1],
        );
        let a_value = serde_json::to_value(&a).unwrap();
        let mut b_value = a_value.clone();
        b_value["generatedAt"] = json!("2030-01-01T00:00:00.000Z");
        assert!(same_aggregate_content(Some(&a_value), Some(&b_value)));

        let mut other_week = a_value.clone();
        other_week["weekStart"] = json!("2026-11-16");
        assert!(!same_aggregate_content(Some(&a_value), Some(&other_week)));
        assert!(!same_aggregate_content(None, Some(&a_value)));
        assert!(!same_aggregate_content(Some(&Value::Null), Some(&a_value)));
    }

    #[test]
    fn stable_stringify_sorts_keys_and_writes_null_for_missing() {
        assert_eq!(
            stable_stringify(&json!({"b": 1, "a": [null, {"d": 2, "c": 3}]})),
            r#"{"a":[null,{"c":3,"d":2}],"b":1}"#
        );
    }

    #[test]
    fn names_are_ranked_like_the_czech_numeric_collator() {
        // node: [...].sort(new Intl.Collator('cs', { numeric: true }).compare)
        let names = ["10.A", "2.A", "Čermák", "Cibulka", "chata", "hala", "i", "01", "1", ""];
        let ranks = NameRanks::new(names.iter().copied());
        let mut sorted = names.to_vec();
        sorted.sort_by_key(|name| ranks.rank(name));
        assert_eq!(
            sorted,
            ["", "01", "1", "2.A", "10.A", "Cibulka", "Čermák", "hala", "chata", "i"]
        );
        // equal for the collator: one rank, so the stable sort keeps the input order
        assert_eq!(ranks.rank("01"), ranks.rank("1"));
    }
}

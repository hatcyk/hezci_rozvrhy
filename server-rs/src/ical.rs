//! iCalendar (RFC 5545) export of one timetable, for subscribing in Google
//! Calendar / Apple Calendar / Outlook. Port of `backend/ical.js`.
//!
//! - permanent schedule: one weekly recurring event per lesson (RRULE) until
//!   the end of the school half-year;
//! - current / next week: single events on their real dates, cancelled lessons
//!   with STATUS:CANCELLED, days off as all-day events;
//! - times in Europe/Prague with an embedded VTIMEZONE, lines folded at 75
//!   octets, CRLF line ends, UIDs stable between downloads.
//!
//! Time is never read from the system: functions that need "now" take it as a
//! `DateTime<Utc>`. Environment values (`SEMESTER_END`, `ICAL_ENABLED`) are
//! passed in as `Option<&str>` (the caller reads them from `Config::var`).

use std::cmp::Ordering;
use std::collections::HashMap;

use chrono::{DateTime, Datelike, LocalResult, NaiveDate, TimeDelta, TimeZone, Utc};
use chrono_tz::Europe::Prague;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::bakalari_parser::{
    DayOff, Lesson, add_days_iso, js_number_to_string, lenient, matches_group_filters, monday_of,
};
use crate::collate::locale_compare;
use crate::js_compat::{is_js_whitespace, js_trim};
use crate::lesson_times::{LessonTime, lesson_time_by_hour};

pub const TZID: &str = "Europe/Prague";
const PRODID: &str = "-//Lepsi Rozvrh//iCal export//CS";
const UID_DOMAIN: &str = "lepsi-rozvrh";

// Europe/Prague: CET/CEST, change on the last Sunday of March / October
// (EU directive 2000/84/EC; the same rule since 1996).
pub const VTIMEZONE: &[&str] = &[
    "BEGIN:VTIMEZONE",
    "TZID:Europe/Prague",
    "BEGIN:DAYLIGHT",
    "TZOFFSETFROM:+0100",
    "TZOFFSETTO:+0200",
    "TZNAME:CEST",
    "DTSTART:19700329T020000",
    "RRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU",
    "END:DAYLIGHT",
    "BEGIN:STANDARD",
    "TZOFFSETFROM:+0200",
    "TZOFFSETTO:+0100",
    "TZNAME:CET",
    "DTSTART:19701025T030000",
    "RRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU",
    "END:STANDARD",
    "END:VTIMEZONE",
];

/// Schedule key → document name used in the `X-WR-CALNAME`-independent parts of the export.
pub const SCHEDULE_DOC: &[(&str, &str)] = &[
    ("permanent", "Permanent"),
    ("actual", "Actual"),
    ("next", "Next"),
];

/// Which schedule of the timetable an event source represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    Permanent,
    Actual,
    Next,
}

impl Schedule {
    /// Query-string key: "permanent", "actual" or "next".
    pub fn key(self) -> &'static str {
        match self {
            Schedule::Permanent => "permanent",
            Schedule::Actual => "actual",
            Schedule::Next => "next",
        }
    }

    /// Name from `SCHEDULE_DOC`.
    pub fn doc_name(self) -> &'static str {
        SCHEDULE_DOC
            .iter()
            .find(|(key, _)| *key == self.key())
            .map_or("", |(_, doc)| doc)
    }

    /// Czech label used in the calendar name.
    fn label(self) -> &'static str {
        match self {
            Schedule::Permanent => "stálý",
            Schedule::Actual => "tento týden",
            Schedule::Next => "příští týden",
        }
    }

    fn from_key(value: &str) -> Option<Self> {
        match value {
            "permanent" => Some(Schedule::Permanent),
            "actual" => Some(Schedule::Actual),
            "next" => Some(Schedule::Next),
            _ => None,
        }
    }
}

/// Stored timetable document (`timetables/{type}_{id}_{Schedule}`), only the fields the export reads.
///
/// Read as tolerantly as `backend/ical.js` reads it: `data` / `daysOff` that are not
/// arrays are empty, lessons and days off are read field by field (see
/// `bakalari_parser::lenient`), `weekStart` is its JS truthy text. A lesson that is
/// `null` makes the document unreadable: the JS throws a TypeError on it (500).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimetableSnapshot {
    #[serde(default, deserialize_with = "stored_lessons")]
    pub data: Vec<Lesson>,
    #[serde(default, deserialize_with = "truthy_text")]
    pub week_start: Option<String>,
    #[serde(default, deserialize_with = "stored_days_off")]
    pub days_off: Vec<DayOff>,
    /// `String(lastUpdate)` as `Date.parse` reads it (None when missing, null, an
    /// object or an array: never a date).
    #[serde(default, deserialize_with = "last_update_text")]
    pub last_update: Option<String>,
}

/// `Array.isArray(data) ? data : []`: objects are lessons, other primitives have no
/// day, hour or date and never make an event; `null` is an error (the JS throws).
fn stored_lessons<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Lesson>, D::Error> {
    let Value::Array(items) = Value::deserialize(deserializer)? else {
        return Ok(Vec::new());
    };
    let mut lessons = Vec::new();
    for item in &items {
        if item.is_null() {
            return Err(serde::de::Error::custom("a stored lesson is null"));
        }
        if let Some(mut lesson) = lenient::lesson_of(item) {
            clear_falsy_texts(&mut lesson, item);
            lessons.push(lesson);
        }
    }
    Ok(lessons)
}

/// The export reads every text of a lesson by truthiness (`lesson.group && ...`,
/// `lesson.subject || 'Hodina'`), so a stored `0` or `false` is no text here, although
/// `String(0)` is "0" for the other readers of the same document.
fn clear_falsy_texts(lesson: &mut Lesson, stored: &Value) {
    let falsy = |object: &Value, key: &str| object.get(key).is_some_and(|v| !lenient::is_truthy(v));
    for (key, text) in [
        ("date", &mut lesson.date),
        ("room", &mut lesson.room),
        ("group", &mut lesson.group),
        ("theme", &mut lesson.theme),
    ] {
        if falsy(stored, key) {
            *text = None;
        }
    }
    for (key, text) in [
        ("dayName", &mut lesson.day_name),
        ("subject", &mut lesson.subject),
        ("teacher", &mut lesson.teacher),
        ("type", &mut lesson.kind),
    ] {
        if falsy(stored, key) {
            text.clear();
        }
    }
    if let (Some(info), Some(stored_info)) = (lesson.change_info.as_mut(), stored.get("changeInfo")) {
        for (key, text) in [("raw", &mut info.raw), ("description", &mut info.description)] {
            if falsy(stored_info, key) {
                text.clear();
            }
        }
    }
}

/// `daysOff` as the export reads it: `off.date` and `off.name` by truthiness.
fn stored_days_off<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<DayOff>, D::Error> {
    let Value::Array(items) = Value::deserialize(deserializer)? else {
        return Ok(Vec::new());
    };
    Ok(items
        .iter()
        .filter_map(|item| {
            let mut off = lenient::day_off_of(item)?;
            off.date = item.get("date").and_then(lenient::truthy_text_of);
            off.name = item.get("name").and_then(lenient::truthy_text_of).unwrap_or_default();
            Some(off)
        })
        .collect())
}

/// A text read by truthiness (`snapshot.weekStart && ...`).
fn truthy_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(lenient::truthy_text_of(&Value::deserialize(deserializer)?))
}

/// `String(lastUpdate)` of a string, number or boolean (what `Date.parse` converts).
fn last_update_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => Some(text),
        Value::Number(n) => Some(n.as_f64().map_or_else(|| n.to_string(), js_number_to_string)),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    })
}

/// One source of events: a schedule and its stored snapshot.
#[derive(Debug, Clone, Copy)]
pub struct ScheduleSource<'a> {
    pub schedule: Schedule,
    pub snapshot: &'a TimetableSnapshot,
}

/// The timetable the calendar is built for.
#[derive(Debug, Clone, Copy)]
pub struct TimetableRef<'a> {
    /// Timetable type, e.g. "Class" or "Teacher".
    pub kind: &'a str,
    pub id: &'a str,
    pub name: Option<&'a str>,
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

/// RFC 5545 3.3.11: backslash, semicolon, comma and newlines in TEXT values.
pub fn escape_text(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace("\r\n", "\\n")
        .replace(['\r', '\n'], "\\n")
}

/// RFC 5545 3.1: lines SHOULD NOT be longer than 75 octets (not characters).
/// A continuation line starts with one space (counted in its 75 octets).
/// A UTF-8 character is never split.
pub fn fold_line(line: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut bytes = 0usize;
    for ch in line.chars() {
        let size = ch.len_utf8();
        let limit = if parts.is_empty() { 75 } else { 74 };
        if bytes + size > limit {
            parts.push(std::mem::take(&mut current));
            bytes = 0;
        }
        current.push(ch);
        bytes += size;
    }
    parts.push(current);
    parts
        .iter()
        .enumerate()
        .map(|(i, part)| if i == 0 { part.clone() } else { format!(" {part}") })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Every character whose canonical decomposition (NFD) without the combining marks
/// U+0300..U+036F contains an ASCII letter or digit, with that letter (generated from
/// `String.prototype.normalize('NFD')` of Node; there is no other such character).
const NFD_BASE: &[(char, u8)] = &[
    ('\u{C0}', b'A'), ('\u{C1}', b'A'), ('\u{C2}', b'A'), ('\u{C3}', b'A'), ('\u{C4}', b'A'), ('\u{C5}', b'A'),
    ('\u{C7}', b'C'), ('\u{C8}', b'E'), ('\u{C9}', b'E'), ('\u{CA}', b'E'), ('\u{CB}', b'E'), ('\u{CC}', b'I'),
    ('\u{CD}', b'I'), ('\u{CE}', b'I'), ('\u{CF}', b'I'), ('\u{D1}', b'N'), ('\u{D2}', b'O'), ('\u{D3}', b'O'),
    ('\u{D4}', b'O'), ('\u{D5}', b'O'), ('\u{D6}', b'O'), ('\u{D9}', b'U'), ('\u{DA}', b'U'), ('\u{DB}', b'U'),
    ('\u{DC}', b'U'), ('\u{DD}', b'Y'), ('\u{E0}', b'a'), ('\u{E1}', b'a'), ('\u{E2}', b'a'), ('\u{E3}', b'a'),
    ('\u{E4}', b'a'), ('\u{E5}', b'a'), ('\u{E7}', b'c'), ('\u{E8}', b'e'), ('\u{E9}', b'e'), ('\u{EA}', b'e'),
    ('\u{EB}', b'e'), ('\u{EC}', b'i'), ('\u{ED}', b'i'), ('\u{EE}', b'i'), ('\u{EF}', b'i'), ('\u{F1}', b'n'),
    ('\u{F2}', b'o'), ('\u{F3}', b'o'), ('\u{F4}', b'o'), ('\u{F5}', b'o'), ('\u{F6}', b'o'), ('\u{F9}', b'u'),
    ('\u{FA}', b'u'), ('\u{FB}', b'u'), ('\u{FC}', b'u'), ('\u{FD}', b'y'), ('\u{FF}', b'y'), ('\u{100}', b'A'),
    ('\u{101}', b'a'), ('\u{102}', b'A'), ('\u{103}', b'a'), ('\u{104}', b'A'), ('\u{105}', b'a'), ('\u{106}', b'C'),
    ('\u{107}', b'c'), ('\u{108}', b'C'), ('\u{109}', b'c'), ('\u{10A}', b'C'), ('\u{10B}', b'c'), ('\u{10C}', b'C'),
    ('\u{10D}', b'c'), ('\u{10E}', b'D'), ('\u{10F}', b'd'), ('\u{112}', b'E'), ('\u{113}', b'e'), ('\u{114}', b'E'),
    ('\u{115}', b'e'), ('\u{116}', b'E'), ('\u{117}', b'e'), ('\u{118}', b'E'), ('\u{119}', b'e'), ('\u{11A}', b'E'),
    ('\u{11B}', b'e'), ('\u{11C}', b'G'), ('\u{11D}', b'g'), ('\u{11E}', b'G'), ('\u{11F}', b'g'), ('\u{120}', b'G'),
    ('\u{121}', b'g'), ('\u{122}', b'G'), ('\u{123}', b'g'), ('\u{124}', b'H'), ('\u{125}', b'h'), ('\u{128}', b'I'),
    ('\u{129}', b'i'), ('\u{12A}', b'I'), ('\u{12B}', b'i'), ('\u{12C}', b'I'), ('\u{12D}', b'i'), ('\u{12E}', b'I'),
    ('\u{12F}', b'i'), ('\u{130}', b'I'), ('\u{134}', b'J'), ('\u{135}', b'j'), ('\u{136}', b'K'), ('\u{137}', b'k'),
    ('\u{139}', b'L'), ('\u{13A}', b'l'), ('\u{13B}', b'L'), ('\u{13C}', b'l'), ('\u{13D}', b'L'), ('\u{13E}', b'l'),
    ('\u{143}', b'N'), ('\u{144}', b'n'), ('\u{145}', b'N'), ('\u{146}', b'n'), ('\u{147}', b'N'), ('\u{148}', b'n'),
    ('\u{14C}', b'O'), ('\u{14D}', b'o'), ('\u{14E}', b'O'), ('\u{14F}', b'o'), ('\u{150}', b'O'), ('\u{151}', b'o'),
    ('\u{154}', b'R'), ('\u{155}', b'r'), ('\u{156}', b'R'), ('\u{157}', b'r'), ('\u{158}', b'R'), ('\u{159}', b'r'),
    ('\u{15A}', b'S'), ('\u{15B}', b's'), ('\u{15C}', b'S'), ('\u{15D}', b's'), ('\u{15E}', b'S'), ('\u{15F}', b's'),
    ('\u{160}', b'S'), ('\u{161}', b's'), ('\u{162}', b'T'), ('\u{163}', b't'), ('\u{164}', b'T'), ('\u{165}', b't'),
    ('\u{168}', b'U'), ('\u{169}', b'u'), ('\u{16A}', b'U'), ('\u{16B}', b'u'), ('\u{16C}', b'U'), ('\u{16D}', b'u'),
    ('\u{16E}', b'U'), ('\u{16F}', b'u'), ('\u{170}', b'U'), ('\u{171}', b'u'), ('\u{172}', b'U'), ('\u{173}', b'u'),
    ('\u{174}', b'W'), ('\u{175}', b'w'), ('\u{176}', b'Y'), ('\u{177}', b'y'), ('\u{178}', b'Y'), ('\u{179}', b'Z'),
    ('\u{17A}', b'z'), ('\u{17B}', b'Z'), ('\u{17C}', b'z'), ('\u{17D}', b'Z'), ('\u{17E}', b'z'), ('\u{1A0}', b'O'),
    ('\u{1A1}', b'o'), ('\u{1AF}', b'U'), ('\u{1B0}', b'u'), ('\u{1CD}', b'A'), ('\u{1CE}', b'a'), ('\u{1CF}', b'I'),
    ('\u{1D0}', b'i'), ('\u{1D1}', b'O'), ('\u{1D2}', b'o'), ('\u{1D3}', b'U'), ('\u{1D4}', b'u'), ('\u{1D5}', b'U'),
    ('\u{1D6}', b'u'), ('\u{1D7}', b'U'), ('\u{1D8}', b'u'), ('\u{1D9}', b'U'), ('\u{1DA}', b'u'), ('\u{1DB}', b'U'),
    ('\u{1DC}', b'u'), ('\u{1DE}', b'A'), ('\u{1DF}', b'a'), ('\u{1E0}', b'A'), ('\u{1E1}', b'a'), ('\u{1E6}', b'G'),
    ('\u{1E7}', b'g'), ('\u{1E8}', b'K'), ('\u{1E9}', b'k'), ('\u{1EA}', b'O'), ('\u{1EB}', b'o'), ('\u{1EC}', b'O'),
    ('\u{1ED}', b'o'), ('\u{1F0}', b'j'), ('\u{1F4}', b'G'), ('\u{1F5}', b'g'), ('\u{1F8}', b'N'), ('\u{1F9}', b'n'),
    ('\u{1FA}', b'A'), ('\u{1FB}', b'a'), ('\u{200}', b'A'), ('\u{201}', b'a'), ('\u{202}', b'A'), ('\u{203}', b'a'),
    ('\u{204}', b'E'), ('\u{205}', b'e'), ('\u{206}', b'E'), ('\u{207}', b'e'), ('\u{208}', b'I'), ('\u{209}', b'i'),
    ('\u{20A}', b'I'), ('\u{20B}', b'i'), ('\u{20C}', b'O'), ('\u{20D}', b'o'), ('\u{20E}', b'O'), ('\u{20F}', b'o'),
    ('\u{210}', b'R'), ('\u{211}', b'r'), ('\u{212}', b'R'), ('\u{213}', b'r'), ('\u{214}', b'U'), ('\u{215}', b'u'),
    ('\u{216}', b'U'), ('\u{217}', b'u'), ('\u{218}', b'S'), ('\u{219}', b's'), ('\u{21A}', b'T'), ('\u{21B}', b't'),
    ('\u{21E}', b'H'), ('\u{21F}', b'h'), ('\u{226}', b'A'), ('\u{227}', b'a'), ('\u{228}', b'E'), ('\u{229}', b'e'),
    ('\u{22A}', b'O'), ('\u{22B}', b'o'), ('\u{22C}', b'O'), ('\u{22D}', b'o'), ('\u{22E}', b'O'), ('\u{22F}', b'o'),
    ('\u{230}', b'O'), ('\u{231}', b'o'), ('\u{232}', b'Y'), ('\u{233}', b'y'), ('\u{1E00}', b'A'), ('\u{1E01}', b'a'),
    ('\u{1E02}', b'B'), ('\u{1E03}', b'b'), ('\u{1E04}', b'B'), ('\u{1E05}', b'b'), ('\u{1E06}', b'B'), ('\u{1E07}', b'b'),
    ('\u{1E08}', b'C'), ('\u{1E09}', b'c'), ('\u{1E0A}', b'D'), ('\u{1E0B}', b'd'), ('\u{1E0C}', b'D'), ('\u{1E0D}', b'd'),
    ('\u{1E0E}', b'D'), ('\u{1E0F}', b'd'), ('\u{1E10}', b'D'), ('\u{1E11}', b'd'), ('\u{1E12}', b'D'), ('\u{1E13}', b'd'),
    ('\u{1E14}', b'E'), ('\u{1E15}', b'e'), ('\u{1E16}', b'E'), ('\u{1E17}', b'e'), ('\u{1E18}', b'E'), ('\u{1E19}', b'e'),
    ('\u{1E1A}', b'E'), ('\u{1E1B}', b'e'), ('\u{1E1C}', b'E'), ('\u{1E1D}', b'e'), ('\u{1E1E}', b'F'), ('\u{1E1F}', b'f'),
    ('\u{1E20}', b'G'), ('\u{1E21}', b'g'), ('\u{1E22}', b'H'), ('\u{1E23}', b'h'), ('\u{1E24}', b'H'), ('\u{1E25}', b'h'),
    ('\u{1E26}', b'H'), ('\u{1E27}', b'h'), ('\u{1E28}', b'H'), ('\u{1E29}', b'h'), ('\u{1E2A}', b'H'), ('\u{1E2B}', b'h'),
    ('\u{1E2C}', b'I'), ('\u{1E2D}', b'i'), ('\u{1E2E}', b'I'), ('\u{1E2F}', b'i'), ('\u{1E30}', b'K'), ('\u{1E31}', b'k'),
    ('\u{1E32}', b'K'), ('\u{1E33}', b'k'), ('\u{1E34}', b'K'), ('\u{1E35}', b'k'), ('\u{1E36}', b'L'), ('\u{1E37}', b'l'),
    ('\u{1E38}', b'L'), ('\u{1E39}', b'l'), ('\u{1E3A}', b'L'), ('\u{1E3B}', b'l'), ('\u{1E3C}', b'L'), ('\u{1E3D}', b'l'),
    ('\u{1E3E}', b'M'), ('\u{1E3F}', b'm'), ('\u{1E40}', b'M'), ('\u{1E41}', b'm'), ('\u{1E42}', b'M'), ('\u{1E43}', b'm'),
    ('\u{1E44}', b'N'), ('\u{1E45}', b'n'), ('\u{1E46}', b'N'), ('\u{1E47}', b'n'), ('\u{1E48}', b'N'), ('\u{1E49}', b'n'),
    ('\u{1E4A}', b'N'), ('\u{1E4B}', b'n'), ('\u{1E4C}', b'O'), ('\u{1E4D}', b'o'), ('\u{1E4E}', b'O'), ('\u{1E4F}', b'o'),
    ('\u{1E50}', b'O'), ('\u{1E51}', b'o'), ('\u{1E52}', b'O'), ('\u{1E53}', b'o'), ('\u{1E54}', b'P'), ('\u{1E55}', b'p'),
    ('\u{1E56}', b'P'), ('\u{1E57}', b'p'), ('\u{1E58}', b'R'), ('\u{1E59}', b'r'), ('\u{1E5A}', b'R'), ('\u{1E5B}', b'r'),
    ('\u{1E5C}', b'R'), ('\u{1E5D}', b'r'), ('\u{1E5E}', b'R'), ('\u{1E5F}', b'r'), ('\u{1E60}', b'S'), ('\u{1E61}', b's'),
    ('\u{1E62}', b'S'), ('\u{1E63}', b's'), ('\u{1E64}', b'S'), ('\u{1E65}', b's'), ('\u{1E66}', b'S'), ('\u{1E67}', b's'),
    ('\u{1E68}', b'S'), ('\u{1E69}', b's'), ('\u{1E6A}', b'T'), ('\u{1E6B}', b't'), ('\u{1E6C}', b'T'), ('\u{1E6D}', b't'),
    ('\u{1E6E}', b'T'), ('\u{1E6F}', b't'), ('\u{1E70}', b'T'), ('\u{1E71}', b't'), ('\u{1E72}', b'U'), ('\u{1E73}', b'u'),
    ('\u{1E74}', b'U'), ('\u{1E75}', b'u'), ('\u{1E76}', b'U'), ('\u{1E77}', b'u'), ('\u{1E78}', b'U'), ('\u{1E79}', b'u'),
    ('\u{1E7A}', b'U'), ('\u{1E7B}', b'u'), ('\u{1E7C}', b'V'), ('\u{1E7D}', b'v'), ('\u{1E7E}', b'V'), ('\u{1E7F}', b'v'),
    ('\u{1E80}', b'W'), ('\u{1E81}', b'w'), ('\u{1E82}', b'W'), ('\u{1E83}', b'w'), ('\u{1E84}', b'W'), ('\u{1E85}', b'w'),
    ('\u{1E86}', b'W'), ('\u{1E87}', b'w'), ('\u{1E88}', b'W'), ('\u{1E89}', b'w'), ('\u{1E8A}', b'X'), ('\u{1E8B}', b'x'),
    ('\u{1E8C}', b'X'), ('\u{1E8D}', b'x'), ('\u{1E8E}', b'Y'), ('\u{1E8F}', b'y'), ('\u{1E90}', b'Z'), ('\u{1E91}', b'z'),
    ('\u{1E92}', b'Z'), ('\u{1E93}', b'z'), ('\u{1E94}', b'Z'), ('\u{1E95}', b'z'), ('\u{1E96}', b'h'), ('\u{1E97}', b't'),
    ('\u{1E98}', b'w'), ('\u{1E99}', b'y'), ('\u{1EA0}', b'A'), ('\u{1EA1}', b'a'), ('\u{1EA2}', b'A'), ('\u{1EA3}', b'a'),
    ('\u{1EA4}', b'A'), ('\u{1EA5}', b'a'), ('\u{1EA6}', b'A'), ('\u{1EA7}', b'a'), ('\u{1EA8}', b'A'), ('\u{1EA9}', b'a'),
    ('\u{1EAA}', b'A'), ('\u{1EAB}', b'a'), ('\u{1EAC}', b'A'), ('\u{1EAD}', b'a'), ('\u{1EAE}', b'A'), ('\u{1EAF}', b'a'),
    ('\u{1EB0}', b'A'), ('\u{1EB1}', b'a'), ('\u{1EB2}', b'A'), ('\u{1EB3}', b'a'), ('\u{1EB4}', b'A'), ('\u{1EB5}', b'a'),
    ('\u{1EB6}', b'A'), ('\u{1EB7}', b'a'), ('\u{1EB8}', b'E'), ('\u{1EB9}', b'e'), ('\u{1EBA}', b'E'), ('\u{1EBB}', b'e'),
    ('\u{1EBC}', b'E'), ('\u{1EBD}', b'e'), ('\u{1EBE}', b'E'), ('\u{1EBF}', b'e'), ('\u{1EC0}', b'E'), ('\u{1EC1}', b'e'),
    ('\u{1EC2}', b'E'), ('\u{1EC3}', b'e'), ('\u{1EC4}', b'E'), ('\u{1EC5}', b'e'), ('\u{1EC6}', b'E'), ('\u{1EC7}', b'e'),
    ('\u{1EC8}', b'I'), ('\u{1EC9}', b'i'), ('\u{1ECA}', b'I'), ('\u{1ECB}', b'i'), ('\u{1ECC}', b'O'), ('\u{1ECD}', b'o'),
    ('\u{1ECE}', b'O'), ('\u{1ECF}', b'o'), ('\u{1ED0}', b'O'), ('\u{1ED1}', b'o'), ('\u{1ED2}', b'O'), ('\u{1ED3}', b'o'),
    ('\u{1ED4}', b'O'), ('\u{1ED5}', b'o'), ('\u{1ED6}', b'O'), ('\u{1ED7}', b'o'), ('\u{1ED8}', b'O'), ('\u{1ED9}', b'o'),
    ('\u{1EDA}', b'O'), ('\u{1EDB}', b'o'), ('\u{1EDC}', b'O'), ('\u{1EDD}', b'o'), ('\u{1EDE}', b'O'), ('\u{1EDF}', b'o'),
    ('\u{1EE0}', b'O'), ('\u{1EE1}', b'o'), ('\u{1EE2}', b'O'), ('\u{1EE3}', b'o'), ('\u{1EE4}', b'U'), ('\u{1EE5}', b'u'),
    ('\u{1EE6}', b'U'), ('\u{1EE7}', b'u'), ('\u{1EE8}', b'U'), ('\u{1EE9}', b'u'), ('\u{1EEA}', b'U'), ('\u{1EEB}', b'u'),
    ('\u{1EEC}', b'U'), ('\u{1EED}', b'u'), ('\u{1EEE}', b'U'), ('\u{1EEF}', b'u'), ('\u{1EF0}', b'U'), ('\u{1EF1}', b'u'),
    ('\u{1EF2}', b'Y'), ('\u{1EF3}', b'y'), ('\u{1EF4}', b'Y'), ('\u{1EF5}', b'y'), ('\u{1EF6}', b'Y'), ('\u{1EF7}', b'y'),
    ('\u{1EF8}', b'Y'), ('\u{1EF9}', b'y'), ('\u{212A}', b'K'), ('\u{212B}', b'A'),
];

/// ASCII base letter of a precomposed letter (`'Ǎ'` → `'A'`, `'ẞ'` has none).
fn base_letter(ch: char) -> Option<char> {
    NFD_BASE
        .binary_search_by_key(&ch, |(precomposed, _)| *precomposed)
        .ok()
        .map(|index| char::from(NFD_BASE[index].1))
}

/// Slug of a value for UIDs: `String(value || 'all').normalize('NFD')` without the
/// combining marks, then every run of characters outside [A-Za-z0-9.] becomes "_".
/// Empty results become "all".
fn slug(value: &str) -> String {
    let source = if value.is_empty() { "all" } else { value };
    let mut out = String::new();
    let mut in_run = false;
    for ch in source.chars() {
        // combining diacritical marks (U+0300..U+036F) disappear after NFD
        if ('\u{0300}'..='\u{036F}').contains(&ch) {
            continue;
        }
        let ch = base_letter(ch).unwrap_or(ch);
        if ch.is_ascii_alphanumeric() || ch == '.' {
            out.push(ch);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    if out.is_empty() { "all".to_string() } else { out }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

/// 'YYYYMMDDTHHMMSSZ' (UTC, no fractional seconds).
fn utc_stamp(dt: DateTime<Utc>) -> String {
    dt.format("%Y%m%dT%H%M%SZ").to_string()
}

/// 'YYYY-MM-DD' → 'YYYYMMDD'.
fn compact_date(iso: &str) -> String {
    iso.replace('-', "")
}

/// Local date-time 'YYYYMMDDTHHMM00' for a lesson time.
fn local_date_time(iso: &str, [h, m]: [u32; 2]) -> String {
    format!("{}T{:02}{:02}00", compact_date(iso), h, m)
}

/// Date of "today" in Prague.
fn prague_today(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&Prague).date_naive()
}

/// Strict 'YYYY-MM-DD' parse.
fn parse_iso_strict(value: &str) -> Option<NaiveDate> {
    let well_formed = value.len() == 10
        && value.chars().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 { c == '-' } else { c.is_ascii_digit() }
        });
    if !well_formed {
        return None;
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

/// DTSTAMP of a `Date.parse` result (ms since the epoch): `toISOString()` without
/// "-", ":" and the milliseconds, as `utcStamp` does (years outside 0..9999 keep
/// their 6 digits; the sign of a negative year goes with the dashes).
fn utc_stamp_ms(ms: i64) -> Option<String> {
    let (year, month, day) = v8_date::civil_from_days(ms.div_euclid(86_400_000));
    let seconds = ms.rem_euclid(86_400_000) / 1000;
    let year_text = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { "" } else { "+" }, year.unsigned_abs())
    };
    Some(format!(
        "{year_text}{month:02}{day:02}T{:02}{:02}{:02}Z",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    ))
}

/// `Date.parse(text)` of V8 (Node), in ms since the epoch; None for NaN. Both of its
/// parsers are ported: the ES Date Time String Format (`2026-11-04T08:15:00.000Z`,
/// `2026-11`, `2026-11-04T08:15Z`, ...) and the legacy one that takes the rest
/// (`Wed, 04 Nov 2026 08:15:00 GMT`, `2026/11/04`, ...). A time without a zone is
/// local time, which is Europe/Prague here (the zone of the school and its server).
fn js_date_parse(text: &str) -> Option<i64> {
    v8_date::parse(text)
}

mod v8_date {
    //! Port of V8's `DateParser` (src/date/dateparser*.{h,cc}) and of the date
    //! arithmetic of `ParseDateTimeString` (MakeDay, MakeTime, TimeClip).
    use super::{DateTime, LocalResult, Prague, TimeDelta, TimeZone, is_js_whitespace};

    const NONE: i64 = i64::MAX;
    const MAX_SIGNIFICANT_DIGITS: usize = 9;
    const MAX_TIME_MS: f64 = 8.64e15;
    const MAX_TIME_BEFORE_UTC_MS: f64 = 8.64e15 + 864e6;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Keyword {
        MonthName,
        AmPm,
        TimeZoneName,
        TimeSeparator,
        Invalid,
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Token {
        Number { value: i64, length: usize },
        Symbol(char),
        WhiteSpace,
        Keyword { kind: Keyword, value: i64, length: usize },
        Unknown,
        End,
    }

    impl Token {
        fn is_number(self) -> bool {
            matches!(self, Token::Number { .. })
        }
        fn is_fixed_number(self, wanted: usize) -> bool {
            matches!(self, Token::Number { length, .. } if length == wanted)
        }
        fn number(self) -> i64 {
            match self {
                Token::Number { value, .. } => value,
                _ => 0,
            }
        }
        fn is_symbol(self, symbol: char) -> bool {
            self == Token::Symbol(symbol)
        }
        fn is_sign(self) -> bool {
            self.is_symbol('+') || self.is_symbol('-')
        }
        fn sign(self) -> i64 {
            if self.is_symbol('-') { -1 } else { 1 }
        }
        fn is_keyword(self, wanted: Keyword) -> bool {
            matches!(self, Token::Keyword { kind, .. } if kind == wanted)
        }
        fn is_keyword_z(self) -> bool {
            matches!(self, Token::Keyword { kind: Keyword::TimeZoneName, value: 0, length: 1 })
        }
    }

    const KEYWORDS: [(&str, Keyword, i64); 27] = [
        ("jan", Keyword::MonthName, 1),
        ("feb", Keyword::MonthName, 2),
        ("mar", Keyword::MonthName, 3),
        ("apr", Keyword::MonthName, 4),
        ("may", Keyword::MonthName, 5),
        ("jun", Keyword::MonthName, 6),
        ("jul", Keyword::MonthName, 7),
        ("aug", Keyword::MonthName, 8),
        ("sep", Keyword::MonthName, 9),
        ("oct", Keyword::MonthName, 10),
        ("nov", Keyword::MonthName, 11),
        ("dec", Keyword::MonthName, 12),
        ("am", Keyword::AmPm, 0),
        ("pm", Keyword::AmPm, 12),
        ("ut", Keyword::TimeZoneName, 0),
        ("utc", Keyword::TimeZoneName, 0),
        ("z", Keyword::TimeZoneName, 0),
        ("gmt", Keyword::TimeZoneName, 0),
        ("cdt", Keyword::TimeZoneName, -5),
        ("cst", Keyword::TimeZoneName, -6),
        ("edt", Keyword::TimeZoneName, -4),
        ("est", Keyword::TimeZoneName, -5),
        ("mdt", Keyword::TimeZoneName, -6),
        ("mst", Keyword::TimeZoneName, -7),
        ("pdt", Keyword::TimeZoneName, -7),
        ("pst", Keyword::TimeZoneName, -8),
        ("t", Keyword::TimeSeparator, 0),
    ];

    /// `KeywordTable::Lookup`: the first 3 characters (lower-cased) must match; only
    /// month names may be longer.
    fn keyword(prefix: &[char; 3], length: usize) -> (Keyword, i64) {
        for (name, kind, value) in KEYWORDS {
            let mut wanted = ['\0'; 3];
            for (slot, c) in wanted.iter_mut().zip(name.chars()) {
                *slot = c;
            }
            if wanted == *prefix && (length <= 3 || kind == Keyword::MonthName) {
                return (kind, value);
            }
        }
        (Keyword::Invalid, 0)
    }

    /// V8 `IsWhiteSpace` (without the line terminators).
    fn is_white_space(c: char) -> bool {
        is_js_whitespace(c) && !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
    }

    struct Scanner {
        chars: Vec<char>,
        position: usize,
        next: Token,
    }

    impl Scanner {
        fn new(text: &str) -> Self {
            let mut scanner = Self { chars: text.chars().collect(), position: 0, next: Token::End };
            scanner.next = scanner.scan();
            scanner
        }

        /// Current character; NUL (also an embedded one) is the end, as in V8.
        fn ch(&self) -> char {
            self.chars.get(self.position).copied().unwrap_or('\0')
        }

        fn scan(&mut self) -> Token {
            let start = self.position;
            let c = self.ch();
            if c == '\0' {
                return Token::End;
            }
            if c.is_ascii_digit() {
                // ReadUnsignedNumeral: leading zeros skipped, 9 significant digits kept.
                while self.ch() == '0' {
                    self.position += 1;
                }
                let mut value: i64 = 0;
                let mut digits = 0;
                while self.ch().is_ascii_digit() {
                    if digits < MAX_SIGNIFICANT_DIGITS {
                        value = value * 10 + i64::from(self.ch() as u8 - b'0');
                    }
                    digits += 1;
                    self.position += 1;
                }
                return Token::Number { value, length: self.position - start };
            }
            if matches!(c, ':' | '-' | '+' | '.' | ')') {
                self.position += 1;
                return Token::Symbol(c);
            }
            if c >= 'A' && !is_white_space(c) {
                let mut prefix = ['\0'; 3];
                let mut length = 0;
                while self.ch() >= 'A' && !is_white_space(self.ch()) {
                    if length < 3 {
                        prefix[length] = self.ch().to_ascii_lowercase();
                    }
                    length += 1;
                    self.position += 1;
                }
                let (kind, value) = keyword(&prefix, length);
                return Token::Keyword { kind, value, length };
            }
            if is_js_whitespace(c) {
                self.position += 1;
                return Token::WhiteSpace;
            }
            if c == '(' {
                let mut balance = 0;
                loop {
                    match self.ch() {
                        ')' => balance -= 1,
                        '(' => balance += 1,
                        _ => {}
                    }
                    self.position += 1;
                    if balance <= 0 || self.ch() == '\0' {
                        break;
                    }
                }
                return Token::Unknown;
            }
            self.position += 1;
            Token::Unknown
        }

        fn peek(&self) -> Token {
            self.next
        }

        fn next(&mut self) -> Token {
            let token = self.next;
            self.next = self.scan();
            token
        }

        fn skip_symbol(&mut self, symbol: char) -> bool {
            if self.next.is_symbol(symbol) {
                self.next();
                true
            } else {
                false
            }
        }
    }

    fn between(x: i64, low: i64, high: i64) -> bool {
        (low..=high).contains(&x)
    }

    #[derive(Default)]
    struct Day {
        comp: Vec<i64>,
        named_month: Option<i64>,
        iso: bool,
    }

    impl Day {
        fn add(&mut self, n: i64) -> bool {
            if self.comp.len() < 3 {
                self.comp.push(n);
                true
            } else {
                false
            }
        }

        /// (year, month 0-11, day)
        fn write(&mut self) -> Option<(i64, i64, i64)> {
            if self.comp.is_empty() {
                return None;
            }
            while self.comp.len() < 3 {
                self.comp.push(1);
            }
            let c = &self.comp;
            let (mut year, month, day) = match self.named_month {
                None if self.iso || !between(c[0], 1, 31) => (c[0], c[1], c[2]),
                None => (c[2], c[0], c[1]),
                Some(month) if !between(c[0], 1, 31) => (c[0], month, c[1]),
                Some(month) => (c[1], month, c[0]),
            };
            if !self.iso {
                if between(year, 0, 49) {
                    year += 2000;
                } else if between(year, 50, 99) {
                    year += 1900;
                }
            }
            if !between(year, -(1 << 30), (1 << 30) - 1) || !between(month, 1, 12) || !between(day, 1, 31) {
                return None;
            }
            Some((year, month - 1, day))
        }
    }

    #[derive(Default)]
    struct Time {
        comp: Vec<i64>,
        hour_offset: Option<i64>,
    }

    impl Time {
        fn is_empty(&self) -> bool {
            self.comp.is_empty()
        }
        fn is_expecting(&self, n: i64) -> bool {
            match self.comp.len() {
                1 | 2 => between(n, 0, 59),
                3 => between(n, 0, 999),
                _ => false,
            }
        }
        fn add(&mut self, n: i64) -> bool {
            if self.comp.len() < 4 {
                self.comp.push(n);
                true
            } else {
                false
            }
        }
        fn add_final(&mut self, n: i64) -> bool {
            if !self.add(n) {
                return false;
            }
            while self.comp.len() < 4 {
                self.comp.push(0);
            }
            true
        }
        /// (hour, minute, second, millisecond)
        fn write(&mut self) -> Option<(i64, i64, i64, i64)> {
            while self.comp.len() < 4 {
                self.comp.push(0);
            }
            let (mut hour, minute, second, ms) = (self.comp[0], self.comp[1], self.comp[2], self.comp[3]);
            if let Some(offset) = self.hour_offset {
                if !between(hour, 0, 12) {
                    return None;
                }
                hour = hour % 12 + offset;
            }
            let valid = between(hour, 0, 23) && between(minute, 0, 59) && between(second, 0, 59) && between(ms, 0, 999);
            if !valid && (hour != 24 || minute != 0 || second != 0 || ms != 0) {
                return None;
            }
            Some((hour, minute, second, ms))
        }
    }

    struct Zone {
        sign: i64,
        hour: i64,
        minute: i64,
    }

    impl Default for Zone {
        fn default() -> Self {
            Self { sign: NONE, hour: NONE, minute: NONE }
        }
    }

    impl Zone {
        fn set(&mut self, offset_hours: i64) {
            self.sign = if offset_hours < 0 { -1 } else { 1 };
            self.hour = offset_hours.abs();
            self.minute = 0;
        }
        fn is_expecting(&self, n: i64) -> bool {
            self.hour != NONE && self.minute == NONE && between(n, 0, 59)
        }
        fn is_utc(&self) -> bool {
            self.hour == 0 && self.minute == 0
        }
        fn is_empty(&self) -> bool {
            self.hour == NONE
        }
        /// Offset in seconds; Some(None) for local time; None when invalid.
        fn write(&self) -> Option<Option<i64>> {
            if self.sign == NONE {
                return Some(None);
            }
            let hour = if self.hour == NONE { 0 } else { self.hour };
            let minute = if self.minute == NONE { 0 } else { self.minute };
            let total = hour.checked_mul(3600)?.checked_add(minute.checked_mul(60)?)?;
            if !(0..=i64::from(i32::MAX >> 1)).contains(&total) {
                return None;
            }
            Some(Some(if self.sign < 0 { -total } else { total }))
        }
    }

    /// `ReadMilliseconds`: the first three significant digits of the numeral.
    fn read_milliseconds(token: Token) -> i64 {
        let Token::Number { value, length } = token else {
            return 0;
        };
        match length {
            1 => value * 100,
            2 => value * 10,
            3 => value,
            _ => {
                let length = length.min(MAX_SIGNIFICANT_DIGITS);
                value / 10_i64.pow(u32::try_from(length - 3).unwrap_or(0))
            }
        }
    }

    enum Iso {
        /// Parsed completely.
        Done,
        /// Not (only) an ES date: the legacy parser continues with this token.
        Legacy(Token),
        Invalid,
    }

    /// `ParseES5DateTime`.
    fn parse_iso(scanner: &mut Scanner, day: &mut Day, time: &mut Time, zone: &mut Zone) -> Iso {
        if scanner.peek().is_sign() {
            let sign_token = scanner.next();
            if !scanner.peek().is_fixed_number(6) {
                return Iso::Legacy(sign_token);
            }
            let year = scanner.next().number();
            if sign_token.sign() < 0 && year == 0 {
                return Iso::Legacy(sign_token);
            }
            day.add(sign_token.sign() * year);
        } else if scanner.peek().is_fixed_number(4) {
            day.add(scanner.next().number());
        } else {
            return Iso::Legacy(scanner.next());
        }
        if scanner.skip_symbol('-') {
            if !scanner.peek().is_fixed_number(2) || !between(scanner.peek().number(), 1, 12) {
                return Iso::Legacy(scanner.next());
            }
            day.add(scanner.next().number());
            if scanner.skip_symbol('-') {
                if !scanner.peek().is_fixed_number(2) || !between(scanner.peek().number(), 1, 31) {
                    return Iso::Legacy(scanner.next());
                }
                day.add(scanner.next().number());
            }
        }
        if !scanner.peek().is_keyword(Keyword::TimeSeparator) {
            if scanner.peek() != Token::End {
                return Iso::Legacy(scanner.next());
            }
        } else {
            scanner.next();
            if !scanner.peek().is_fixed_number(2) || !between(scanner.peek().number(), 0, 24) {
                return Iso::Invalid;
            }
            let hour_is_24 = scanner.peek().number() == 24;
            time.add(scanner.next().number());
            if !scanner.skip_symbol(':') {
                return Iso::Invalid;
            }
            if !scanner.peek().is_fixed_number(2)
                || !between(scanner.peek().number(), 0, 59)
                || (hour_is_24 && scanner.peek().number() > 0)
            {
                return Iso::Invalid;
            }
            time.add(scanner.next().number());
            if scanner.skip_symbol(':') {
                if !scanner.peek().is_fixed_number(2)
                    || !between(scanner.peek().number(), 0, 59)
                    || (hour_is_24 && scanner.peek().number() > 0)
                {
                    return Iso::Invalid;
                }
                time.add(scanner.next().number());
                if scanner.skip_symbol('.') {
                    if !scanner.peek().is_number() || (hour_is_24 && scanner.peek().number() > 0) {
                        return Iso::Invalid;
                    }
                    time.add(read_milliseconds(scanner.next()));
                }
            }
            if scanner.peek().is_keyword_z() {
                scanner.next();
                zone.set(0);
            } else if scanner.peek().is_sign() {
                zone.sign = scanner.next().sign();
                if scanner.peek().is_fixed_number(4) {
                    let hour_minute = scanner.next().number();
                    let (hour, minute) = (hour_minute / 100, hour_minute % 100);
                    if !between(hour, 0, 23) || !between(minute, 0, 59) {
                        return Iso::Invalid;
                    }
                    zone.hour = hour;
                    zone.minute = minute;
                } else {
                    if !scanner.peek().is_fixed_number(2) || !between(scanner.peek().number(), 0, 23) {
                        return Iso::Invalid;
                    }
                    zone.hour = scanner.next().number();
                    if !scanner.skip_symbol(':') {
                        return Iso::Invalid;
                    }
                    if !scanner.peek().is_fixed_number(2) || !between(scanner.peek().number(), 0, 59) {
                        return Iso::Invalid;
                    }
                    zone.minute = scanner.next().number();
                }
            }
            if scanner.peek() != Token::End {
                return Iso::Invalid;
            }
        }
        // Date-only forms are UTC, date-time forms without a zone local time.
        if zone.is_empty() && time.is_empty() {
            zone.set(0);
        }
        day.iso = true;
        Iso::Done
    }

    /// `DateParser::Parse` + `ParseDateTimeString`.
    pub fn parse(text: &str) -> Option<i64> {
        let mut scanner = Scanner::new(text);
        let mut day = Day::default();
        let mut time = Time::default();
        let mut zone = Zone::default();
        let mut token = match parse_iso(&mut scanner, &mut day, &mut time, &mut zone) {
            Iso::Invalid => return None,
            Iso::Done => Token::End,
            Iso::Legacy(token) => token,
        };
        let mut has_read_number = !day.comp.is_empty();
        while token != Token::End {
            match token {
                Token::Number { value: n, .. } => {
                    has_read_number = true;
                    if scanner.skip_symbol(':') {
                        if scanner.skip_symbol(':') {
                            if !time.is_empty() {
                                return None;
                            }
                            time.add(n);
                            time.add(0);
                        } else {
                            if !time.add(n) {
                                return None;
                            }
                            if scanner.peek().is_symbol('.') {
                                scanner.next();
                            }
                        }
                    } else if scanner.skip_symbol('.') && time.is_expecting(n) {
                        // (the '.' is consumed even when no time is expected, as in V8)
                        time.add(n);
                        if !scanner.peek().is_number() {
                            return None;
                        }
                        let ms = read_milliseconds(scanner.next());
                        if ms < 0 {
                            return None;
                        }
                        time.add_final(ms);
                    } else if zone.is_expecting(n) {
                        zone.minute = n;
                    } else if time.is_expecting(n) {
                        time.add_final(n);
                        let peek = scanner.peek();
                        if peek != Token::End && peek != Token::WhiteSpace && !peek.is_keyword_z() && !peek.is_sign() {
                            return None;
                        }
                    } else {
                        if !day.add(n) {
                            return None;
                        }
                        scanner.skip_symbol('-');
                    }
                }
                Token::Keyword { kind, value, .. } => {
                    if kind == Keyword::AmPm && !time.is_empty() {
                        time.hour_offset = Some(value);
                    } else if kind == Keyword::MonthName {
                        day.named_month = Some(value);
                        scanner.skip_symbol('-');
                    } else if kind == Keyword::TimeZoneName && has_read_number {
                        zone.set(value);
                    } else {
                        // Garbage words are illegal once a number has been read, and the
                        // first number must be separated from them.
                        if has_read_number || scanner.peek().is_number() {
                            return None;
                        }
                    }
                }
                _ if token.is_sign() && (zone.is_utc() || !time.is_empty()) => {
                    zone.sign = token.sign();
                    let (n, length) = match scanner.peek() {
                        Token::Number { value, length } => {
                            scanner.next();
                            (value, length)
                        }
                        _ => (0, 0),
                    };
                    has_read_number = true;
                    if scanner.peek().is_symbol(':') {
                        zone.hour = n;
                        zone.minute = NONE;
                    } else if length == 1 || length == 2 {
                        zone.hour = n;
                        zone.minute = 0;
                    } else if length == 3 || length == 4 {
                        zone.hour = n / 100;
                        zone.minute = n % 100;
                    } else {
                        return None;
                    }
                }
                _ if (token.is_sign() || token.is_symbol(')')) && has_read_number => return None,
                _ => {}
            }
            token = scanner.next();
        }

        let (year, month, date) = day.write()?;
        let (hour, minute, second, ms) = time.write()?;
        let offset = zone.write()?;
        let local_ms = make_day(year, month, date)? * 86_400_000.0
            + (hour * 3_600_000 + minute * 60_000 + second * 1000 + ms) as f64;
        let utc_ms = match offset {
            Some(seconds) => {
                let utc = local_ms - seconds as f64 * 1000.0;
                if utc.abs() > MAX_TIME_MS {
                    return None;
                }
                utc
            }
            None => {
                if local_ms.abs() > MAX_TIME_BEFORE_UTC_MS {
                    return None;
                }
                local_to_utc(local_ms)?
            }
        };
        // TimeClip
        (utc_ms.abs() <= MAX_TIME_MS).then_some(utc_ms as i64)
    }

    /// `MakeDay(year, month 0-11, date)` in days since the epoch (the date may overflow
    /// the month: `2026-02-30` is March 2).
    fn make_day(year: i64, month: i64, date: i64) -> Option<f64> {
        if !between(year, -1_000_000, 1_000_000) || !between(month, 0, 11) {
            return None;
        }
        Some((days_from_civil(year, month + 1) + date - 1) as f64)
    }

    /// Days from 1970-01-01 to the first day of a month (proleptic Gregorian, any year).
    fn days_from_civil(year: i64, month: i64) -> i64 {
        let year = if month <= 2 { year - 1 } else { year };
        let era = year.div_euclid(400);
        let year_of_era = year.rem_euclid(400);
        let day_of_year = (153 * ((month + 9) % 12) + 2) / 5;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }

    /// (year, month, day) of a day since 1970-01-01 (proleptic Gregorian, any year).
    pub(super) fn civil_from_days(days: i64) -> (i64, u32, u32) {
        let shifted = days + 719_468;
        let era = shifted.div_euclid(146_097);
        let day_of_era = shifted.rem_euclid(146_097);
        let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let shifted_month = (5 * day_of_year + 2) / 153;
        let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
        let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
        let year = year_of_era + era * 400 + i64::from(month <= 2);
        (year, u32::try_from(month).unwrap_or(1), u32::try_from(day).unwrap_or(1))
    }

    const HOUR_MS: i64 = 3_600_000;
    const DAY_MS: i64 = 86_400_000;
    /// Prague Mean Time (+0:57:44), the offset before 1891 (Node reads every older
    /// local time with it).
    const PRAGUE_MEAN_TIME_MS: i64 = 3_464_000;

    /// Local time (Europe/Prague) in ms → UTC ms, as V8 with ICU computes it. An
    /// ambiguous time (the hour repeated in October) is the earlier one; a time in the gap
    /// of March is read in winter time. chrono-tz has transitions only up to 2037 and
    /// ICU continues the EU rule, so later years use the rule itself.
    fn local_to_utc(local_ms: f64) -> Option<f64> {
        let local = local_ms as i64;
        let (year, _, _) = civil_from_days(local.div_euclid(DAY_MS));
        if year < 1850 {
            return Some((local - PRAGUE_MEAN_TIME_MS) as f64);
        }
        if year >= 2038 {
            // summer time from the last Sunday of March to the last Sunday of October, 01:00 UTC
            let last_sunday = |month: i64| {
                let last_day = days_from_civil(year, month + 1) - 1;
                (last_day - (last_day + 4).rem_euclid(7)) * DAY_MS + HOUR_MS
            };
            let summer = last_sunday(3)..last_sunday(10);
            let in_summer_time = local - 2 * HOUR_MS;
            let utc = if summer.contains(&in_summer_time) { in_summer_time } else { local - HOUR_MS };
            return Some(utc as f64);
        }
        let naive = DateTime::UNIX_EPOCH
            .naive_utc()
            .checked_add_signed(TimeDelta::try_milliseconds(local_ms as i64)?)?;
        let utc = match Prague.from_local_datetime(&naive) {
            LocalResult::Single(at) | LocalResult::Ambiguous(at, _) => at.naive_utc(),
            LocalResult::None => naive.checked_sub_signed(TimeDelta::try_hours(1)?)?,
        };
        Some(utc.and_utc().timestamp_millis() as f64)
    }
}

/// Last day of the current school half-year. SEMESTER_END (`configured`) wins
/// when valid and still ahead; otherwise 31 January (1st half, §2 vyhláška
/// 16/2005 Sb.) or 30 June (2nd half) by today's Prague date. In July and
/// August the coming first half is assumed.
pub fn semester_end(now: DateTime<Utc>, configured: Option<&str>) -> NaiveDate {
    let today = prague_today(now);
    if let Some(date) = configured.map(js_trim).and_then(parse_iso_strict)
        && date >= today
    {
        return date;
    }
    let ymd = |year: i32, month: u32, day: u32| NaiveDate::from_ymd_opt(year, month, day).unwrap_or(today);
    let year = today.year();
    match today.month() {
        1 => ymd(year, 1, 31),
        2..=6 => ymd(year, 6, 30),
        _ => ymd(year + 1, 1, 31),
    }
}

/// UNTIL in UTC: with a TZID'd DTSTART, RFC 5545 3.3.10 requires a UTC UNTIL.
/// The end of `last_day` in Prague ('YYYYMMDDTHHMMSSZ').
pub fn until_utc(last_day: NaiveDate) -> String {
    last_day
        .and_hms_opt(23, 59, 59)
        .and_then(|end| Prague.from_local_datetime(&end).earliest())
        .map(|dt| utc_stamp(dt.with_timezone(&Utc)))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

fn is_cancelled(lesson: &Lesson) -> bool {
    lesson.kind == "removed" || lesson.kind == "absent"
}

fn lesson_time_of(lesson: &Lesson) -> Option<LessonTime> {
    u32::try_from(lesson.hour)
        .ok()
        .and_then(lesson_time_by_hour)
        .copied()
}

/// DESCRIPTION text: teacher, group, theme and change, one per line.
fn describe(lesson: &Lesson) -> String {
    let change = lesson
        .change_info
        .as_ref()
        .and_then(|info| non_empty(Some(&info.description)).or(non_empty(Some(&info.raw))));
    [
        non_empty(Some(&lesson.teacher)).map(|t| format!("Vyučující: {t}")),
        non_empty(lesson.group.as_deref()).map(|g| format!("Skupina: {g}")),
        non_empty(lesson.theme.as_deref()).map(|t| format!("Téma: {t}")),
        change.map(|c| format!("Změna: {c}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
}

/// SUMMARY text (before escaping).
fn summarize(lesson: &Lesson) -> String {
    let prefix = if is_cancelled(lesson) {
        "Odpadá: "
    } else if lesson.changed {
        "Změna: "
    } else {
        ""
    };
    let subject = non_empty(Some(&lesson.subject)).unwrap_or("Hodina");
    let group = non_empty(lesson.group.as_deref()).map_or(String::new(), |g| format!(" ({g})"));
    format!("{prefix}{subject}{group}")
}

/// Stable UIDs: one per slot. A substitution keeps the UID of its slot, so the
/// calendar updates the event instead of adding a second one. Repeats in a
/// slot get a counter.
struct UidFactory {
    prefix: String,
    seen: HashMap<String, usize>,
}

impl UidFactory {
    fn new(prefix: String) -> Self {
        Self { prefix, seen: HashMap::new() }
    }

    fn uid(&mut self, parts: &[&str]) -> String {
        let key = std::iter::once(self.prefix.as_str())
            .chain(parts.iter().copied())
            .map(slug)
            .collect::<Vec<_>>()
            .join("-");
        let n = self.seen.get(&key).copied().unwrap_or(0);
        self.seen.insert(key.clone(), n + 1);
        let counter = if n > 0 { format!("-{n}") } else { String::new() };
        format!("{key}{counter}@{UID_DOMAIN}")
    }
}

/// Everything one VEVENT needs.
struct EventSpec<'a> {
    uid: String,
    stamp: &'a str,
    date: &'a str,
    time: LessonTime,
    lesson: &'a Lesson,
    rrule: Option<&'a str>,
}

fn event_lines(spec: &EventSpec<'_>) -> Vec<String> {
    let lesson = spec.lesson;
    let cancelled = is_cancelled(lesson);
    let mut lines = vec![
        "BEGIN:VEVENT".to_string(),
        format!("UID:{}", spec.uid),
        format!("DTSTAMP:{}", spec.stamp),
        format!("DTSTART;TZID={TZID}:{}", local_date_time(spec.date, spec.time.start)),
        format!("DTEND;TZID={TZID}:{}", local_date_time(spec.date, spec.time.end)),
    ];
    if let Some(rrule) = spec.rrule {
        lines.push(format!("RRULE:{rrule}"));
    }
    lines.push(format!("SUMMARY:{}", escape_text(&summarize(lesson))));
    if let Some(room) = non_empty(lesson.room.as_deref()) {
        lines.push(format!("LOCATION:{}", escape_text(room)));
    }
    let description = describe(lesson);
    if !description.is_empty() {
        lines.push(format!("DESCRIPTION:{}", escape_text(&description)));
    }
    // RFC 5545 3.8.1.11 / 3.8.2.7: a cancelled lesson stays visible but does not block time.
    lines.push(format!("STATUS:{}", if cancelled { "CANCELLED" } else { "CONFIRMED" }));
    lines.push(format!("TRANSP:{}", if cancelled { "TRANSPARENT" } else { "OPAQUE" }));
    lines.push("END:VEVENT".to_string());
    lines
}

fn by_day_hour(a: &Lesson, b: &Lesson) -> Ordering {
    a.day
        .cmp(&b.day)
        .then(a.hour.cmp(&b.hour))
        .then_with(|| {
            locale_compare(
                a.group.as_deref().unwrap_or(""),
                b.group.as_deref().unwrap_or(""),
            )
        })
}

/// Shared inputs of one source.
struct SourceContext<'a> {
    stamp: &'a str,
    now: DateTime<Utc>,
    semester_end_env: Option<&'a str>,
}

/// Permanent schedule: a weekly series from this week to the end of the half-year.
fn push_permanent(
    lines: &mut Vec<String>,
    lessons: &[&Lesson],
    uid: &mut UidFactory,
    ctx: &SourceContext<'_>,
) {
    let this_monday = monday_of(&prague_today(ctx.now).to_string());
    let last_day = semester_end(ctx.now, ctx.semester_end_env);
    let last_str = last_day.to_string();
    let rrule = format!("FREQ=WEEKLY;UNTIL={}", until_utc(last_day));
    for lesson in lessons {
        let Some(time) = lesson_time_of(lesson) else { continue };
        if !(0..=4).contains(&lesson.day) {
            continue;
        }
        // A one-off cancellation or change has no place in a weekly series.
        if is_cancelled(lesson) {
            continue;
        }
        let Some(first) = this_monday.as_deref().and_then(|m| add_days_iso(m, lesson.day)) else {
            continue;
        };
        if first > last_str {
            continue;
        }
        let day_part = format!("d{}", lesson.day);
        let hour_part = format!("h{}", lesson.hour);
        let group = lesson.group.as_deref().unwrap_or("");
        let plain = Lesson { changed: false, change_info: None, ..(*lesson).clone() };
        let id = uid.uid(&[day_part.as_str(), hour_part.as_str(), group, "a"]);
        lines.extend(event_lines(&EventSpec {
            uid: id,
            stamp: ctx.stamp,
            date: &first,
            time,
            lesson: &plain,
            rrule: Some(&rrule),
        }));
    }
}

/// Current / next week: single events on their real dates.
fn push_dated(
    lines: &mut Vec<String>,
    lessons: &[&Lesson],
    snapshot: &TimetableSnapshot,
    uid: &mut UidFactory,
    ctx: &SourceContext<'_>,
) {
    for lesson in lessons {
        let Some(time) = lesson_time_of(lesson) else { continue };
        let date = non_empty(lesson.date.as_deref()).map(str::to_string).or_else(|| {
            let week_start = non_empty(snapshot.week_start.as_deref())?;
            add_days_iso(week_start, lesson.day)
        });
        let Some(date) = date else { continue };
        let hour_part = format!("h{}", lesson.hour);
        let group = lesson.group.as_deref().unwrap_or("");
        let state = if is_cancelled(lesson) { "x" } else { "a" };
        let id = uid.uid(&[date.as_str(), hour_part.as_str(), group, state]);
        lines.extend(event_lines(&EventSpec {
            uid: id,
            stamp: ctx.stamp,
            date: &date,
            time,
            lesson,
            rrule: None,
        }));
    }
}

/// Holidays as all-day events, so an empty day reads "volno", not "no data".
fn push_days_off(
    lines: &mut Vec<String>,
    days_off: &[DayOff],
    uid: &mut UidFactory,
    stamp: &str,
) {
    for off in days_off {
        let Some(date) = non_empty(off.date.as_deref()) else { continue };
        let Some(end) = add_days_iso(date, 1) else { continue };
        let summary = match non_empty(Some(&off.name)) {
            Some(name) => format!("Volno: {name}"),
            None => "Volno".to_string(),
        };
        let id = uid.uid(&["volno", date]);
        lines.extend([
            "BEGIN:VEVENT".to_string(),
            format!("UID:{id}"),
            format!("DTSTAMP:{stamp}"),
            format!("DTSTART;VALUE=DATE:{}", compact_date(date)),
            format!("DTEND;VALUE=DATE:{}", compact_date(&end)),
            format!("SUMMARY:{}", escape_text(&summary)),
            "TRANSP:TRANSPARENT".to_string(),
            "END:VEVENT".to_string(),
        ]);
    }
}

/// The whole VCALENDAR text (CRLF line ends, folded at 75 octets).
///
/// `groups` is the group filter (whole-class lessons always pass). `semester_end_env`
/// is the `SEMESTER_END` value, `now` the current time.
pub fn build_calendar(
    timetable: &TimetableRef<'_>,
    sources: &[ScheduleSource<'_>],
    groups: &[String],
    now: DateTime<Utc>,
    semester_end_env: Option<&str>,
) -> String {
    let label = sources
        .iter()
        .map(|source| source.schedule.label())
        .collect::<Vec<_>>()
        .join(" + ");
    let name = non_empty(timetable.name).unwrap_or(timetable.id);
    let title = format!("Rozvrh {name} ({label})");
    let mut lines: Vec<String> = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".to_string(),
        format!("PRODID:{PRODID}"),
        "CALSCALE:GREGORIAN".to_string(),
        "METHOD:PUBLISH".to_string(),
        format!("NAME:{}", escape_text(&title)),            // RFC 7986 5.1
        format!("X-WR-CALNAME:{}", escape_text(&title)),    // older clients
        format!("X-WR-TIMEZONE:{TZID}"),
        "REFRESH-INTERVAL;VALUE=DURATION:PT1H".to_string(), // RFC 7986 5.7
        "X-PUBLISHED-TTL:PT1H".to_string(),
    ];
    lines.extend(VTIMEZONE.iter().map(|line| line.to_string()));

    let prefix = format!("{}_{}", timetable.kind, timetable.id);
    for source in sources {
        let snapshot = source.snapshot;
        let mut lessons: Vec<&Lesson> = snapshot
            .data
            .iter()
            .filter(|lesson| groups.is_empty() || matches_group_filters(lesson.group.as_deref(), groups))
            .collect();
        lessons.sort_by(|a, b| by_day_hour(a, b));

        // DTSTAMP from the snapshot's last update: the same data gives the same
        // bytes, so ETag / 304 and calendar caches work.
        let stamp = snapshot
            .last_update
            .as_deref()
            .and_then(js_date_parse)
            .and_then(utc_stamp_ms)
            .unwrap_or_else(|| utc_stamp(now));
        let ctx = SourceContext { stamp: &stamp, now, semester_end_env };

        match source.schedule {
            Schedule::Permanent => {
                let mut uid = UidFactory::new(format!("{prefix}_P"));
                push_permanent(&mut lines, &lessons, &mut uid, &ctx);
            }
            _ => {
                let mut uid = UidFactory::new(prefix.clone());
                push_dated(&mut lines, &lessons, snapshot, &mut uid, &ctx);
                push_days_off(&mut lines, &snapshot.days_off, &mut uid, &stamp);
            }
        }
    }

    lines.push("END:VCALENDAR".to_string());
    lines
        .iter()
        .map(|line| fold_line(line))
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n"
}

/// `?schedule=` → list of schedules. Missing or empty → this and next week
/// (what a calendar subscription is for). Permanent cannot be mixed with the
/// weeks: the recurring events would duplicate the dated ones.
pub fn parse_schedule_param(value: Option<&str>) -> Result<Vec<Schedule>, &'static str> {
    const ERR_SCHEDULE: &str = "schedule must be permanent, actual, next or actual,next";
    const ERR_PERMANENT: &str = "permanent cannot be combined with actual/next";
    let raw = match value {
        None | Some("") => "actual,next".to_string(),
        Some(v) => v.to_lowercase(),
    };
    let mut schedules: Vec<Schedule> = Vec::new();
    for part in raw.split(',').map(js_trim).filter(|s| !s.is_empty()) {
        let schedule = Schedule::from_key(part).ok_or(ERR_SCHEDULE)?;
        if !schedules.contains(&schedule) {
            schedules.push(schedule);
        }
    }
    if schedules.is_empty() {
        return Err(ERR_SCHEDULE);
    }
    if schedules.contains(&Schedule::Permanent) && schedules.len() > 1 {
        return Err(ERR_PERMANENT);
    }
    Ok(schedules)
}

/// `ICAL_ENABLED`: anything but false / 0 / off / no (case-insensitive) enables; unset enables.
pub fn is_ical_enabled(value: Option<&str>) -> bool {
    let normalized = js_trim(value.unwrap_or("true")).to_lowercase();
    !["false", "0", "off", "no"].contains(&normalized.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bakalari_parser::ChangeInfo;
    use chrono::{NaiveDateTime, TimeDelta, Timelike, Weekday};
    use regex::Regex;
    use std::collections::HashSet;

    fn utc(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value).expect("rfc3339").with_timezone(&Utc)
    }

    fn date(value: &str) -> NaiveDate {
        NaiveDate::parse_from_str(value, "%Y-%m-%d").expect("date")
    }

    fn lesson(day: i64, hour: i64, subject: &str) -> Lesson {
        Lesson {
            day,
            day_name: crate::bakalari_parser::DAY_NAMES
                .get(day as usize)
                .copied()
                .unwrap_or("")
                .to_string(),
            date: None,
            hour,
            subject: subject.to_string(),
            teacher: "Ing. Synt. Učitelka".to_string(),
            room: Some(format!("U{}", 100 + hour)),
            group: None,
            theme: None,
            kind: "atom".to_string(),
            changed: false,
            change_info: None,
        }
    }

    fn week(week_start: &str) -> Vec<Lesson> {
        let on = |n: i64| add_days_iso(week_start, n);
        vec![
            Lesson { date: on(0), ..lesson(0, 1, "Matematika") },
            Lesson { date: on(0), group: Some("1.sk".into()), ..lesson(0, 2, "Programování") },
            Lesson { date: on(0), group: Some("2.sk".into()), ..lesson(0, 2, "Databázové systémy") },
            // substitution: the changed lesson + the struck-through original in the same slot
            Lesson {
                date: on(1),
                changed: true,
                teacher: "Mgr. Zástup".into(),
                change_info: Some(ChangeInfo {
                    raw: String::new(),
                    description: "Suplování; za Ing. Synt. Učitelku, učebna změněna".into(),
                }),
                ..lesson(1, 3, "Fyzika")
            },
            Lesson {
                date: on(1),
                kind: "removed".into(),
                changed: true,
                change_info: Some(ChangeInfo { raw: String::new(), description: "Hodina odpadla".into() }),
                ..lesson(1, 3, "Chemie")
            },
            Lesson {
                date: on(3),
                theme: Some("Žluťoučký kůň úpěl ďábelské ódy – velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů".into()),
                ..lesson(3, 4, "Český jazyk a literatura")
            },
            Lesson {
                date: on(4),
                kind: "absent".into(),
                changed: true,
                change_info: Some(ChangeInfo { raw: String::new(), description: "Exkurze".into() }),
                ..lesson(4, 0, "Tělesná výchova")
            },
        ]
    }

    fn snapshot(week_start: &str, last_update: &str) -> TimetableSnapshot {
        TimetableSnapshot {
            data: week(week_start),
            week_start: Some(week_start.to_string()),
            days_off: vec![DayOff {
                day: 2,
                date: add_days_iso(week_start, 2),
                name: "ředitelské volno".to_string(),
            }],
            last_update: Some(last_update.to_string()),
        }
    }

    const DEFAULT_UPDATE: &str = "2026-11-04T08:15:00.000Z";

    fn timetable() -> TimetableRef<'static> {
        TimetableRef { kind: "Class", id: "SYN", name: Some("SYN.A") }
    }

    fn now() -> DateTime<Utc> {
        utc("2026-11-04T09:00:00Z")
    }

    fn source(schedule: Schedule, snapshot: &TimetableSnapshot) -> ScheduleSource<'_> {
        ScheduleSource { schedule, snapshot }
    }

    // ─── minimal validator (independent of the generator) ─────────────────

    struct Ev {
        props: Vec<(String, String, String)>, // (name, params, value)
    }

    impl Ev {
        fn get(&self, name: &str) -> Option<&(String, String, String)> {
            self.props.iter().find(|p| p.0 == name)
        }

        fn value(&self, name: &str) -> String {
            self.get(name).map(|p| p.2.clone()).unwrap_or_default()
        }

        fn summary(&self) -> String {
            unescape(&self.value("SUMMARY"))
        }
    }

    fn unescape(value: &str) -> String {
        value
            .replace("\\n", "\n")
            .replace("\\;", ";")
            .replace("\\,", ",")
            .replace("\\\\", "\\")
    }

    fn has_unescaped_separator(value: &str) -> bool {
        let mut chars = value.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    chars.next();
                }
                ';' | ',' => return true,
                _ => {}
            }
        }
        false
    }

    /// Checks what calendar clients rely on. Returns the errors and the VEVENTs.
    fn validate(text: &str) -> (Vec<String>, Vec<Ev>) {
        let mut errors = Vec::new();
        if text.replace("\r\n", "").contains(['\r', '\n']) {
            errors.push("line ends must be CRLF".to_string());
        }
        if !text.ends_with("\r\n") {
            errors.push("must end with CRLF".to_string());
        }
        let physical: Vec<&str> = text.strip_suffix("\r\n").unwrap_or(text).split("\r\n").collect();
        for (i, line) in physical.iter().enumerate() {
            if line.len() > 75 {
                errors.push(format!("line {} longer than 75 octets", i + 1));
            }
        }
        // unfold (RFC 5545 3.1)
        let mut lines: Vec<String> = Vec::new();
        for line in &physical {
            if let Some(rest) = line.strip_prefix(' ') {
                match lines.last_mut() {
                    Some(last) => last.push_str(rest),
                    None => errors.push("continuation without a line".to_string()),
                }
            } else {
                lines.push(line.to_string());
            }
        }

        type Component = (String, Vec<(String, String, String)>);
        let mut stack: Vec<Component> = Vec::new();
        let mut done: Vec<Component> = Vec::new();
        for line in &lines {
            let Some((head, value)) = line.split_once(':') else {
                errors.push(format!("unparsable line: {line}"));
                continue;
            };
            let (name, params) = match head.split_once(';') {
                Some((name, params)) => (name, format!(";{params}")),
                None => (head, String::new()),
            };
            match name {
                "BEGIN" => stack.push((value.to_string(), Vec::new())),
                "END" => match stack.pop() {
                    Some((kind, props)) if kind == value => done.push((kind, props)),
                    _ => errors.push(format!("END:{value} does not close the open component")),
                },
                _ => match stack.last_mut() {
                    Some((_, props)) => props.push((name.to_string(), params, value.to_string())),
                    None => errors.push(format!("property {name} outside a component")),
                },
            }
        }
        if !stack.is_empty() {
            errors.push("unclosed component".to_string());
        }

        let tzids: HashSet<String> = done
            .iter()
            .filter(|(kind, _)| kind == "VTIMEZONE")
            .flat_map(|(_, props)| props.iter().filter(|p| p.0 == "TZID").map(|p| p.2.clone()))
            .collect();
        match done.iter().find(|(kind, _)| kind == "VCALENDAR") {
            None => errors.push("no VCALENDAR".to_string()),
            Some((_, props)) => {
                for required in ["VERSION", "PRODID"] {
                    if !props.iter().any(|p| p.0 == required) {
                        errors.push(format!("VCALENDAR without {required}"));
                    }
                }
            }
        }

        let until = Regex::new(r"UNTIL=\d{8}T\d{6}Z").expect("regex");
        let uid_re = Regex::new(r"^[A-Za-z0-9._-]+@lepsi-rozvrh$").expect("regex");
        let mut events = Vec::new();
        let mut uids: HashSet<String> = HashSet::new();
        for (kind, props) in done {
            if kind != "VEVENT" {
                continue;
            }
            let ev = Ev { props };
            for required in ["UID", "DTSTAMP", "DTSTART"] {
                if ev.get(required).is_none() {
                    errors.push(format!("VEVENT without {required}"));
                }
            }
            let uid = ev.value("UID");
            if !uids.insert(uid.clone()) {
                errors.push(format!("duplicate UID {uid}"));
            }
            if !uid_re.is_match(&uid) {
                errors.push(format!("UID has an invalid form: {uid}"));
            }
            let stamp = ev.value("DTSTAMP");
            if stamp.len() != 16 || !stamp.ends_with('Z') {
                errors.push("DTSTAMP must be UTC".to_string());
            }
            for (name, params, _) in &ev.props {
                if let Some(tz) = params.strip_prefix(";TZID=")
                    && !tzids.contains(tz)
                {
                    errors.push(format!("TZID {tz} not defined"));
                }
                if ["SUMMARY", "DESCRIPTION", "LOCATION"].contains(&name.as_str())
                    && has_unescaped_separator(&ev.value(name))
                {
                    errors.push(format!("{name} has an unescaped ; or ,"));
                }
            }
            let start = ev.value("DTSTART");
            if let Some(end) = ev.get("DTEND").map(|p| p.2.clone())
                && end <= start
            {
                errors.push(format!("DTEND not after DTSTART ({uid})"));
            }
            if let Some(rrule) = ev.get("RRULE") {
                let timed = ev.get("DTSTART").is_some_and(|p| p.1.contains("TZID"));
                if timed && !until.is_match(&rrule.2) {
                    errors.push("UNTIL must be UTC when DTSTART has a TZID".to_string());
                }
            }
            events.push(ev);
        }
        (errors, events)
    }

    fn summaries(events: &[Ev]) -> Vec<String> {
        events.iter().map(|e| e.summary()).collect()
    }

    // ─── unit tests ───────────────────────────────────────────────────────

    #[test]
    fn escape_text_escapes_backslash_semicolon_comma_and_newlines() {
        assert_eq!(escape_text("a\\b;c,d\ne\r\nf"), "a\\\\b\\;c\\,d\\ne\\nf");
        assert_eq!(escape_text(""), "");
    }

    #[test]
    fn fold_line_keeps_75_octets_and_never_splits_a_character() {
        let line = format!("DESCRIPTION:{}", "Žluťoučký kůň úpěl ďábelské ódy. ".repeat(8));
        let folded = fold_line(&line);
        for part in folded.split("\r\n") {
            assert!(part.len() <= 75, "{part}");
        }
        let unfolded: String = folded
            .split("\r\n")
            .enumerate()
            .map(|(i, p)| if i == 0 { p.to_string() } else { p[1..].to_string() })
            .collect();
        assert_eq!(unfolded, line);
        assert_eq!(fold_line("SHORT:x"), "SHORT:x");
    }

    #[test]
    fn slug_strips_diacritics_and_replaces_other_characters() {
        assert_eq!(slug("Čeština 1.sk"), "Cestina_1.sk");
        assert_eq!(slug(""), "all");
        assert_eq!(slug("Class_SYN_P"), "Class_SYN_P");
    }

    #[test]
    fn semester_end_uses_configured_value_or_half_year_boundary() {
        assert_eq!(semester_end(utc("2026-11-04T09:00:00Z"), None), date("2027-01-31"));
        assert_eq!(semester_end(utc("2027-01-15T09:00:00Z"), None), date("2027-01-31"));
        assert_eq!(semester_end(utc("2027-02-01T09:00:00Z"), None), date("2027-06-30"));
        assert_eq!(semester_end(utc("2027-07-10T09:00:00Z"), None), date("2028-01-31"));
        // 31. 1. 23:30 UTC is already 1. 2. in Prague
        assert_eq!(semester_end(utc("2027-01-31T23:30:00Z"), None), date("2027-06-30"));
        assert_eq!(semester_end(utc("2026-11-04T09:00:00Z"), Some("2027-01-29")), date("2027-01-29"));
        assert_eq!(semester_end(utc("2026-11-04T09:00:00Z"), Some("2026-06-30")), date("2027-01-31"), "past value ignored");
        assert_eq!(semester_end(utc("2026-11-04T09:00:00Z"), Some("leden")), date("2027-01-31"));
    }

    #[test]
    fn until_is_end_of_prague_day_in_utc() {
        assert_eq!(until_utc(date("2027-01-31")), "20270131T225959Z");
        assert_eq!(until_utc(date("2027-06-30")), "20270630T215959Z");
    }

    #[test]
    fn actual_week_is_valid_with_cancelled_all_day_and_timed_events() {
        let snap = snapshot("2026-11-02", DEFAULT_UPDATE);
        let text = build_calendar(&timetable(), &[source(Schedule::Actual, &snap)], &[], now(), None);
        let (errors, events) = validate(&text);
        assert_eq!(errors, Vec::<String>::new());
        assert_eq!(events.len(), 8, "7 lessons + 1 day off");

        let find = |summary: &str| events.iter().find(|e| e.summary() == summary).expect("event");
        let math = find("Matematika");
        assert_eq!(math.get("DTSTART").expect("dtstart").1, ";TZID=Europe/Prague");
        assert_eq!(math.value("DTSTART"), "20261102T080000");
        assert_eq!(math.value("DTEND"), "20261102T084500");
        assert_eq!(math.value("LOCATION"), "U101");
        assert_eq!(math.value("STATUS"), "CONFIRMED");
        assert_eq!(math.value("DTSTAMP"), "20261104T081500Z", "DTSTAMP = last data update");

        let mut cancelled: Vec<String> = events
            .iter()
            .filter(|e| e.value("STATUS") == "CANCELLED")
            .map(|e| e.summary())
            .collect();
        cancelled.sort();
        assert_eq!(cancelled, vec!["Odpadá: Chemie".to_string(), "Odpadá: Tělesná výchova".to_string()]);

        let sub = events.iter().find(|e| e.summary().starts_with("Změna: Fyzika")).expect("substitution");
        assert!(unescape(&sub.value("DESCRIPTION"))
            .contains("Změna: Suplování; za Ing. Synt. Učitelku, učebna změněna"));
        assert_eq!(sub.value("TRANSP"), "OPAQUE");

        let off = events.iter().find(|e| e.summary().starts_with("Volno")).expect("day off");
        assert_eq!(off.get("DTSTART").expect("dtstart").1, ";VALUE=DATE");
        assert_eq!(off.value("DTSTART"), "20261104");
        assert_eq!(off.value("DTEND"), "20261105");
        assert_eq!(off.summary(), "Volno: ředitelské volno");

        let theme = events.iter().find(|e| e.summary().starts_with("Český")).expect("theme");
        assert!(unescape(&theme.value("DESCRIPTION"))
            .contains("velmi dlouhé téma hodiny, aby se řádek musel zalomit podle oktetů"));
    }

    #[test]
    fn vtimezone_matches_date_fns_tz_across_the_october_change() {
        let first = snapshot("2026-10-19", DEFAULT_UPDATE);
        let second = snapshot("2026-10-26", DEFAULT_UPDATE);
        let text = build_calendar(
            &timetable(),
            &[source(Schedule::Actual, &first), source(Schedule::Next, &second)],
            &[],
            utc("2026-10-20T09:00:00Z"),
            None,
        );
        let (errors, events) = validate(&text);
        assert_eq!(errors, Vec::<String>::new());
        let timed: Vec<&Ev> = events.iter().filter(|e| e.get("DTSTART").is_some_and(|p| p.1.contains("TZID"))).collect();
        assert!(timed.len() >= 12);
        for event in timed {
            let local = event.value("DTSTART");
            let naive = NaiveDateTime::parse_from_str(&local, "%Y%m%dT%H%M%S").expect("local");
            let via_lib = Prague.from_local_datetime(&naive).earliest().expect("local time").with_timezone(&Utc);
            assert_eq!(utc_from_vtimezone(&local), via_lib, "{local}");
        }
        assert_eq!(utc_from_vtimezone("20261019T080000"), utc("2026-10-19T06:00:00Z"));
        assert_eq!(utc_from_vtimezone("20261026T080000"), utc("2026-10-26T07:00:00Z"));
    }

    /// UTC instant of a local DTSTART by the rules of the embedded VTIMEZONE
    /// (last Sunday of March 02:00 → +2, last Sunday of October 03:00 → +1).
    fn utc_from_vtimezone(local: &str) -> DateTime<Utc> {
        let naive = NaiveDateTime::parse_from_str(local, "%Y%m%dT%H%M%S").expect("local");
        let (y, mo, d, h, mi) = (naive.year(), naive.month(), naive.day(), naive.hour(), naive.minute());
        let last_sunday = |m: u32| {
            (25..=31u32)
                .rev()
                .find(|&day| NaiveDate::from_ymd_opt(y, m, day).is_some_and(|x| x.weekday() == Weekday::Sun))
                .unwrap_or(25)
        };
        let key = (mo, d, h, mi);
        let summer = key >= (3, last_sunday(3), 2, 0) && key < (10, last_sunday(10), 3, 0);
        let offset = if summer { 2 } else { 1 };
        Utc.from_utc_datetime(&(naive - TimeDelta::hours(offset)))
    }

    #[test]
    fn uids_are_stable_across_downloads_and_substitutions_keep_the_slot() {
        let build = |snap: &TimetableSnapshot| {
            build_calendar(&timetable(), &[source(Schedule::Actual, snap)], &[], now(), None)
        };
        let first = snapshot("2026-11-02", DEFAULT_UPDATE);
        let (_, a) = validate(&build(&first));
        let later = snapshot("2026-11-02", "2026-11-04T08:30:00.000Z");
        let (_, b) = validate(&build(&later));
        let uids = |events: &[Ev]| {
            let mut all: Vec<String> = events.iter().map(|e| e.value("UID")).collect();
            all.sort();
            all
        };
        assert_eq!(uids(&a), uids(&b));

        // the teacher changes in a later download: same UID, new content
        let mut changed = snapshot("2026-11-02", DEFAULT_UPDATE);
        changed.data[0] = Lesson { teacher: "Mgr. Jiná".into(), changed: true, ..changed.data[0].clone() };
        let (errors, c) = validate(&build(&changed));
        assert_eq!(errors, Vec::<String>::new());
        let uid_of = |events: &[Ev], summary: &str| {
            events.iter().find(|e| e.summary().ends_with(summary)).expect("event").value("UID")
        };
        assert_eq!(uid_of(&a, "Matematika"), uid_of(&c, "Matematika"));
        // same data, same bytes (ETag / 304 work)
        assert_eq!(build(&first), build(&snapshot("2026-11-02", DEFAULT_UPDATE)));
    }

    #[test]
    fn permanent_schedule_is_a_weekly_series_until_the_end_of_the_half_year() {
        let mut permanent = snapshot("2026-11-02", "2026-09-01T05:00:00.000Z");
        permanent.week_start = None;
        permanent.days_off.clear();
        for lesson in &mut permanent.data {
            lesson.date = None;
        }
        let text = build_calendar(&timetable(), &[source(Schedule::Permanent, &permanent)], &[], now(), None);
        let (errors, events) = validate(&text);
        assert_eq!(errors, Vec::<String>::new());
        assert_eq!(events.len(), 5, "no day-off events, no cancelled lessons in a weekly series");
        assert!(events.iter().all(|e| e.value("STATUS") == "CONFIRMED"
            && !(e.summary().starts_with("Změna") || e.summary().starts_with("Odpadá"))));
        for e in &events {
            assert_eq!(e.value("RRULE"), "FREQ=WEEKLY;UNTIL=20270131T225959Z");
        }
        let math = events.iter().find(|e| e.summary() == "Matematika").expect("math");
        assert_eq!(math.value("DTSTART"), "20261102T080000", "Monday of the current week");
        let theme = events.iter().find(|e| e.summary().starts_with("Český")).expect("theme");
        assert_eq!(theme.value("DTSTART"), "20261105T105000");
        assert!(text.contains("X-WR-CALNAME:Rozvrh SYN.A (stálý)"));
    }

    #[test]
    fn group_filter_keeps_whole_class_lessons_and_drops_other_groups() {
        let snap = snapshot("2026-11-02", DEFAULT_UPDATE);
        let text = build_calendar(
            &timetable(),
            &[source(Schedule::Actual, &snap)],
            &["1.sk".to_string()],
            now(),
            None,
        );
        let (errors, events) = validate(&text);
        assert_eq!(errors, Vec::<String>::new());
        let names = summaries(&events);
        assert!(names.contains(&"Programování (1.sk)".to_string()));
        assert!(!names.iter().any(|s| s.contains("2.sk")));
        assert!(names.contains(&"Matematika".to_string()));
    }

    #[test]
    fn schedule_param_and_ical_flag() {
        assert_eq!(parse_schedule_param(None), Ok(vec![Schedule::Actual, Schedule::Next]));
        assert_eq!(parse_schedule_param(Some("Permanent")), Ok(vec![Schedule::Permanent]));
        assert!(parse_schedule_param(Some("permanent,actual")).is_err());
        assert!(parse_schedule_param(Some("tomorrow")).is_err());
        assert!(is_ical_enabled(None));
        assert!(!is_ical_enabled(Some("false")));
        assert!(!is_ical_enabled(Some("0")));
    }
}

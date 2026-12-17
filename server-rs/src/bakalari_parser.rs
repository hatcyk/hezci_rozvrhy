//! Bakaláři parser & normalization helpers (port of `backend/bakalari-parser.js`).
//!
//! Single source of truth for everything that turns raw Bakaláři data into the
//! lesson objects stored in Firestore and consumed by the client, the change
//! detector, FCM group filtering and lesson reminders.
//!
//! Time is never read from the system: every function that needs "now" takes
//! it as an argument (callers pass `Clock::now()`), which replaces `new Date()`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, TimeDelta, Utc};
use once_cell::sync::Lazy;
use regex::Regex;
use scraper::{Html, Selector};
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::js_compat::{is_js_whitespace, js_trim};

/// Day abbreviations of the week, Monday first (index = day of the lesson).
pub const DAY_NAMES: [&str; 5] = ["po", "út", "st", "čt", "pá"];

/// `day` / `hour` of a stored lesson (or day off) that is missing or not an integer
/// (JS `undefined`, `null`, `"1"`, `1.5`): no real index has this value, so date
/// arithmetic and lookups fail on it as `Number.isInteger` does in the JS, and it
/// is left out when the value is serialized again.
pub const MISSING_INDEX: i64 = i64::MIN;

/// Text of the change of a lesson copied from the permanent schedule as cancelled.
pub const REMOVED_LESSON_INFO: &str = "Hodina odpadla";

/// Surname endings used to detect the "Příjmení Jméno" (Bakaláři) order.
const SURNAME_SUFFIXES: [&str; 10] = [
    "ová", "ný", "ná", "ský", "ská", "ík", "ek", "ák", "vič", "ovič",
];

/// A lesson (or a lesson-like entry: atom, removed, absent) of one day.
///
/// Every field is read leniently (see [`lenient`]), as tolerant as the JS code that
/// reads stored snapshots: a missing field is JS `undefined`, non-string values are
/// read as JS `String(value)`. A snapshot written by an older version or by the Node
/// parser (`room: 12`, no `dayName`) is therefore never unreadable. What the parser
/// produces serializes exactly as before.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lesson {
    /// Day index 0-4 (Mon-Fri). Legacy pages may yield -1 for unknown day names.
    /// [`MISSING_INDEX`] when a stored lesson has no integer day.
    #[serde(
        default = "lenient::missing_index",
        deserialize_with = "lenient::index",
        skip_serializing_if = "lenient::is_missing_index"
    )]
    pub day: i64,
    #[serde(default, deserialize_with = "lenient::text")]
    pub day_name: String,
    /// Calendar date 'YYYY-MM-DD' of the lesson, or null when the week is unknown.
    #[serde(default, deserialize_with = "lenient::opt_text")]
    pub date: Option<String>,
    /// Hour number; [`MISSING_INDEX`] when a stored lesson has no integer hour.
    #[serde(
        default = "lenient::missing_index",
        deserialize_with = "lenient::index",
        skip_serializing_if = "lenient::is_missing_index"
    )]
    pub hour: i64,
    #[serde(default, deserialize_with = "lenient::text")]
    pub subject: String,
    #[serde(default, deserialize_with = "lenient::text")]
    pub teacher: String,
    #[serde(default, deserialize_with = "lenient::opt_text")]
    pub room: Option<String>,
    #[serde(default, deserialize_with = "lenient::opt_text")]
    pub group: Option<String>,
    #[serde(default, deserialize_with = "lenient::opt_text")]
    pub theme: Option<String>,
    /// Bakaláři entry type: "atom", "removed", "absent", ... ("normal" when missing).
    #[serde(rename = "type", default, deserialize_with = "lenient::text")]
    pub kind: String,
    #[serde(default, deserialize_with = "lenient::truthy")]
    pub changed: bool,
    #[serde(default, deserialize_with = "lenient::change_info")]
    pub change_info: Option<ChangeInfo>,
}

/// Description of a change of a lesson.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeInfo {
    #[serde(default, deserialize_with = "lenient::text")]
    pub raw: String,
    #[serde(default, deserialize_with = "lenient::text")]
    pub description: String,
}

/// Readers of stored documents with the tolerance of the JS code that reads them.
///
/// Text: JS `value || ''`: missing, `null`, `""`, `0` and `false` are empty, other
/// numbers and `true` are `String(value)`. Arrays and objects cannot be represented
/// and are read as empty too (instead of making the whole document unreadable).
pub mod lenient {
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    use super::{ChangeInfo, DayOff, Lesson, MISSING_INDEX, js_number_to_string};

    /// JS truthiness of a JSON value.
    pub fn is_truthy(value: &Value) -> bool {
        match value {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
            Value::String(s) => !s.is_empty(),
            Value::Array(_) | Value::Object(_) => true,
        }
    }

    /// `String(value)` of a string, number or boolean; None for null, arrays and objects.
    /// A stored `""` stays `""`, so what was read is written back unchanged.
    pub fn text_of(value: &Value) -> Option<String> {
        match value {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.as_f64().map_or_else(|| n.to_string(), js_number_to_string)),
            Value::Bool(b) => Some(b.to_string()),
            Value::Null | Value::Array(_) | Value::Object(_) => None,
        }
    }

    /// [`text_of`] of a truthy value (`value && String(value)`): None for `""`, `0`, `false`.
    pub fn truthy_text_of(value: &Value) -> Option<String> {
        if is_truthy(value) { text_of(value) } else { None }
    }

    /// An integer index (`Number.isInteger(value)`), else [`MISSING_INDEX`].
    pub fn index_of(value: &Value) -> i64 {
        match value {
            Value::Number(n) => n.as_i64().or_else(|| {
                n.as_f64()
                    .filter(|f| f.fract() == 0.0 && f.abs() < 9.2e18)
                    .map(|f| f as i64)
            }),
            _ => None,
        }
        .unwrap_or(MISSING_INDEX)
    }

    pub fn missing_index() -> i64 {
        MISSING_INDEX
    }

    pub fn is_missing_index(value: &i64) -> bool {
        *value == MISSING_INDEX
    }

    pub fn text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
        Ok(text_of(&Value::deserialize(deserializer)?).unwrap_or_default())
    }

    pub fn opt_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
        Ok(text_of(&Value::deserialize(deserializer)?))
    }

    pub fn index<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        Ok(index_of(&Value::deserialize(deserializer)?))
    }

    pub fn truthy<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
        Ok(is_truthy(&Value::deserialize(deserializer)?))
    }

    /// `changeInfo`: None when falsy; an object gives its (lenient) fields, any other
    /// truthy value a change without text (`changeInfo.description` is undefined).
    pub fn change_info<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<ChangeInfo>, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !is_truthy(&value) {
            return Ok(None);
        }
        let field = |key: &str| value.get(key).and_then(text_of).unwrap_or_default();
        Ok(Some(ChangeInfo { raw: field("raw"), description: field("description") }))
    }

    /// One stored lesson: an object (read field by field), else None (JS reads a
    /// primitive's fields as `undefined`, a `null` makes it throw: see the callers).
    pub fn lesson_of(value: &Value) -> Option<Lesson> {
        if !value.is_object() {
            return None;
        }
        Lesson::deserialize(value).ok()
    }

    /// A stored `daysOff` entry: an object, or a bare day index (JS `dayOffIndexes`).
    /// Anything else carries neither a day nor a date and is dropped.
    pub fn day_off_of(value: &Value) -> Option<DayOff> {
        match value {
            Value::Object(_) => DayOff::deserialize(value).ok(),
            Value::Number(_) => {
                let day = index_of(value);
                (day != MISSING_INDEX).then(|| DayOff { day, date: None, name: String::new() })
            }
            _ => None,
        }
    }

    /// `daysOff` of a stored snapshot: `Array.isArray(x) ? x : []`, entries as in `day_off_of`.
    pub fn days_off<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<DayOff>, D::Error> {
        Ok(match Value::deserialize(deserializer)? {
            Value::Array(items) => items.iter().filter_map(day_off_of).collect(),
            _ => Vec::new(),
        })
    }
}

/// A day of the week that is a holiday ("ředitelské volno", "prázdniny", ...).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DayOff {
    #[serde(
        default = "lenient::missing_index",
        deserialize_with = "lenient::index",
        skip_serializing_if = "lenient::is_missing_index"
    )]
    pub day: i64,
    #[serde(default, deserialize_with = "lenient::opt_text")]
    pub date: Option<String>,
    #[serde(default, deserialize_with = "lenient::text")]
    pub name: String,
}

/// Which markup a timetable page was parsed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PageFormat {
    Embedded,
    Legacy,
}

/// Result of `parse_timetable_page`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimetablePage {
    pub lessons: Vec<Lesson>,
    /// Monday of the week as 'YYYY-MM-DD' (embedded pages only).
    pub week_start: Option<String>,
    pub all_days_off: bool,
    pub days_off: Vec<DayOff>,
    /// Hour numbers of the raster (embedded pages only), sorted.
    pub hours: Vec<i64>,
    pub format: PageFormat,
}

/// The JavaScript regex class `\s` (WhiteSpace and LineTerminator). It differs from
/// the Unicode `\s` of the regex crate: U+FEFF is included, U+0085 is not.
const JS_WHITESPACE_CLASS: &str =
    r"[\t\n\x0B\x0C\r \xA0\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";

/// Compiles a fixed pattern written with JS `\s` semantics.
fn js_regex(pattern: &str) -> Regex {
    Regex::new(&pattern.replace(r"\s", JS_WHITESPACE_CLASS)).expect("static regex")
}

static REMOVED_RE: Lazy<Regex> = Lazy::new(|| js_regex(r"\(([^,]+),\s*([^)]+)\)"));
static CODE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^(sk|ak|tvk)([0-9]+)$").expect("static regex"));
static GROUP_RE: Lazy<Regex> = Lazy::new(|| {
    js_regex(r"^([0-9]+)[.\s]*(?:skupina|sk)?$|^(?:skupina|sk)[.\s]*([0-9]+)$")
});
static CLASS_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[0-9]+\.[A-Za-z]+$").expect("static regex"));
static TITLE_RE: Lazy<Regex> =
    Lazy::new(|| js_regex(r"(?i)^(?:Mgr\.|Ing\.|Bc\.|Dr\.|Ph\.D\.|RNDr\.|PaedDr\.|MBA)\s+"));
static DEGREE_RE: Lazy<Regex> = Lazy::new(|| js_regex(r"(?i),?\s*(?:Ph\.D\.|CSc\.|MBA)$"));
static DATE_LABEL_RE: Lazy<Regex> =
    Lazy::new(|| js_regex(r"^([0-9]{1,2})\.\s*([0-9]{1,2})\.?\s*([0-9]{4})?$"));
static ISO_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})$").expect("static regex"));
static TIME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^([0-9]{1,2}):([0-9]{2})").expect("static regex"));

static ROW_SEL: Lazy<Selector> =
    Lazy::new(|| Selector::parse(".bk-timetable-row").expect("static selector"));
static DAY_SEL: Lazy<Selector> =
    Lazy::new(|| Selector::parse(".bk-day-day").expect("static selector"));
static CELL_SEL: Lazy<Selector> =
    Lazy::new(|| Selector::parse(".bk-timetable-cell").expect("static selector"));
static ITEM_SEL: Lazy<Selector> =
    Lazy::new(|| Selector::parse(".day-item-hover").expect("static selector"));

// ---------------------------------------------------------------------------
// JSON of the page (JS semantics of `a.b || ''`, `String(x)`, truthiness)
// ---------------------------------------------------------------------------

/// A value of the page's JSON as `JSON.parse` gives it to the JS parser: numbers are
/// doubles, an object member read twice is the last one. Strings borrow from the input
/// when they have no escapes, and members the parser never reads (see `is_read_member`)
/// are skipped while parsing (still validated), so a page costs few allocations.
#[derive(Debug)]
enum Js<'a> {
    Null,
    Bool(bool),
    Num(f64),
    Str(Cow<'a, str>),
    Arr(Vec<Js<'a>>),
    Obj(Vec<(Cow<'a, str>, Js<'a>)>),
}

static JS_NULL: Js<'static> = Js::Null;

/// Members of the page model and of the lesson details that the parser reads.
fn is_read_member(name: &str) -> bool {
    matches!(
        name,
        "Hours"
            | "Days"
            | "BeginTime"
            | "Caption"
            | "Date"
            | "DayAbbrev"
            | "DayOff"
            | "DayOffName"
            | "Begin"
            | "Atoms"
            | "TooltipDetails"
            | "Room"
            | "GroupsNames"
            | "TeacherFullname"
            | "subjecttext"
            | "teacher"
            | "changeinfo"
            | "type"
            | "removedinfo"
            | "InfoAbsentName"
            | "absentinfo"
            | "room"
            | "group"
            | "theme"
    )
}

impl<'de> Deserialize<'de> for Js<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(JsVisitor)
    }
}

struct JsVisitor;

impl<'de> Visitor<'de> for JsVisitor {
    type Value = Js<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }
    fn visit_unit<E>(self) -> Result<Js<'de>, E> {
        Ok(Js::Null)
    }
    fn visit_bool<E>(self, value: bool) -> Result<Js<'de>, E> {
        Ok(Js::Bool(value))
    }
    fn visit_i64<E>(self, value: i64) -> Result<Js<'de>, E> {
        Ok(Js::Num(value as f64))
    }
    fn visit_u64<E>(self, value: u64) -> Result<Js<'de>, E> {
        Ok(Js::Num(value as f64))
    }
    fn visit_f64<E>(self, value: f64) -> Result<Js<'de>, E> {
        Ok(Js::Num(value))
    }
    fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Js<'de>, E> {
        Ok(Js::Str(Cow::Borrowed(value)))
    }
    fn visit_str<E>(self, value: &str) -> Result<Js<'de>, E> {
        Ok(Js::Str(Cow::Owned(value.to_string())))
    }
    fn visit_string<E>(self, value: String) -> Result<Js<'de>, E> {
        Ok(Js::Str(Cow::Owned(value)))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Js<'de>, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Js::Arr(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Js<'de>, A::Error> {
        let mut members = Vec::new();
        while let Some(MemberName(name)) = map.next_key()? {
            if is_read_member(&name) {
                members.push((name, map.next_value()?));
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(Js::Obj(members))
    }
}

/// Name of an object member, borrowed from the input when it has no escapes.
struct MemberName<'a>(Cow<'a, str>);

impl<'de> Deserialize<'de> for MemberName<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NameVisitor;
        impl<'de> Visitor<'de> for NameVisitor {
            type Value = MemberName<'de>;
            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a member name")
            }
            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<MemberName<'de>, E> {
                Ok(MemberName(Cow::Borrowed(value)))
            }
            fn visit_str<E>(self, value: &str) -> Result<MemberName<'de>, E> {
                Ok(MemberName(Cow::Owned(value.to_string())))
            }
            fn visit_string<E>(self, value: String) -> Result<MemberName<'de>, E> {
                Ok(MemberName(Cow::Owned(value)))
            }
        }
        deserializer.deserialize_str(NameVisitor)
    }
}

/// `JSON.parse(text)`, or None when it throws.
fn parse_json(text: &str) -> Option<Js<'_>> {
    serde_json::from_str(text).ok()
}

impl<'a> Js<'a> {
    /// `value[key]`: the last member of that name, or null when missing or when
    /// `self` is not an object.
    fn field(&self, key: &str) -> &Js<'a> {
        match self {
            Js::Obj(members) => members
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map_or(&JS_NULL, |(_, value)| value),
            _ => &JS_NULL,
        }
    }

    /// Elements of an array value, or an empty slice for anything else.
    fn items(&self) -> &[Js<'a>] {
        match self {
            Js::Arr(items) => items,
            _ => &[],
        }
    }

    /// JS truthiness.
    fn truthy(&self) -> bool {
        match self {
            Js::Null => false,
            Js::Bool(b) => *b,
            Js::Num(n) => *n != 0.0 && !n.is_nan(),
            Js::Str(s) => !s.is_empty(),
            Js::Arr(_) | Js::Obj(_) => true,
        }
    }

    /// JavaScript `String(value)` of a primitive (numbers formatted as JS does);
    /// None for null, arrays and objects.
    fn string(&self) -> Option<Cow<'_, str>> {
        match self {
            Js::Str(s) => Some(Cow::Borrowed(s.as_ref())),
            Js::Num(n) => Some(Cow::Owned(js_number_to_string(*n))),
            Js::Bool(b) => Some(Cow::Borrowed(if *b { "true" } else { "false" })),
            Js::Null | Js::Arr(_) | Js::Obj(_) => None,
        }
    }

    /// `String(value[key])` when the value is truthy (the JS `value[key] || fallback`):
    /// None for missing, null, `""`, `0` and `false`.
    fn text(&self, key: &str) -> Option<Cow<'_, str>> {
        let value = self.field(key);
        if value.truthy() { value.string() } else { None }
    }
}

/// JavaScript `String(number)` (Number::toString): shortest round-trip digits,
/// plain notation for exponents -7 < e < 21, otherwise `1e+21` / `1.5e-7`.
pub fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value == 0.0 {
        return "0".to_string(); // also -0
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    // `{:e}` gives the shortest digits that round-trip: "1.2345e-7", "1e21".
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((scientific.as_str(), "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = digits.len() as i64;
    // value = 0.digits × 10^n
    let n = exponent.parse::<i64>().unwrap_or(0) + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        let (int, frac) = digits.split_at(n as usize);
        format!("{int}.{frac}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let e_sign = if e < 0 { '-' } else { '+' };
        let (first, rest) = digits.split_at(1);
        if rest.is_empty() {
            format!("{first}e{e_sign}{}", e.abs())
        } else {
            format!("{first}.{rest}e{e_sign}{}", e.abs())
        }
    };
    format!("{sign}{body}")
}

/// JavaScript `text.split(/\s+/).filter(Boolean)`.
fn js_split_whitespace(text: &str) -> impl Iterator<Item = &str> {
    text.split(is_js_whitespace).filter(|part| !part.is_empty())
}

/// Non-empty `Option<&str>` (JS `x || fallback` on strings).
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Groups and teachers
// ---------------------------------------------------------------------------

/// Standardize a group name so the same group spelled differently maps to one value.
///   "1. sk" / "skupina 1" / "1.skupina"  → "1.sk"
///   "TVk1" / "TVDi"                        → kept as-is (special groups)
///   "celá třída"                           → "" (whole class, treated like "no group")
pub fn standardize_group_name(group_name: Option<&str>) -> String {
    let Some(name) = non_empty(group_name) else {
        return String::new();
    };

    // "sk1 - 1. skupina" (2026 Bakaláři format): keep the code, drop the description
    let code = js_trim(name.split(" - ").next().unwrap_or(""));
    let lower = code.to_lowercase();

    // Whole class – callers treat "" the same as "no group"
    if lower.contains("celá") || lower == "cela" {
        return String::new();
    }

    // Bakaláři group codes: sk1 → 1.sk, ak2 → 2.ak, tvk1 → TVk1
    if let Some(caps) = CODE_RE.captures(&lower) {
        let prefix = caps.get(1).map_or("", |m| m.as_str());
        let number = caps.get(2).map_or("", |m| m.as_str());
        return if prefix == "tvk" {
            format!("TVk{number}")
        } else {
            format!("{number}.{prefix}")
        };
    }

    // Numbered groups: "1. sk", "1.sk", "skupina 1", "sk 2", "2.skupina"
    if let Some(caps) = GROUP_RE.captures(&lower) {
        let number = caps.get(1).or(caps.get(2)).map_or("", |m| m.as_str());
        return format!("{number}.sk");
    }

    // Anything else (TVk1, TVDi, xtvd, sem, ...) is kept verbatim (without a description)
    code.to_string()
}

/// True when `group_name` matches one of the user's group filters.
/// Filters are normalized too, so preferences saved under an older spelling
/// ("1. sk", "skupina 1") keep matching. Empty filters or "all" match everything;
/// whole-class lessons always match.
pub fn matches_group_filters(group_name: Option<&str>, group_filters: &[String]) -> bool {
    if group_filters.is_empty() || group_filters.iter().any(|f| f == "all") {
        return true;
    }
    let standardized = standardize_group_name(group_name);
    if standardized.is_empty() {
        return true;
    }
    group_filters
        .iter()
        .any(|filter| standardize_group_name(Some(filter)) == standardized)
}

/// Abbreviate a teacher name to "R. Příkladovič" from either
/// "Příkladovič Radim" (Bakaláři order) or "Radim Příkladovič".
pub fn abbreviate_teacher_name(full_name: Option<&str>) -> String {
    let Some(full) = non_empty(full_name) else {
        return String::new();
    };

    let mut cleaned = full.to_string();
    loop {
        let next = TITLE_RE.replace(&cleaned, "").into_owned();
        if next == cleaned {
            break;
        }
        cleaned = next;
    }
    let cleaned = js_trim(&DEGREE_RE.replace(&cleaned, "")).to_string();

    let parts: Vec<&str> = js_split_whitespace(&cleaned).collect();
    if parts.len() == 1 {
        return parts
            .first()
            .map(|p| p.chars().take(2).collect::<String>().to_uppercase())
            .unwrap_or_default();
    }
    let (Some(&head), Some(&tail)) = (parts.first(), parts.last()) else {
        return String::new();
    };

    let head_lower = head.to_lowercase();
    let is_reversed = SURNAME_SUFFIXES
        .iter()
        .any(|suffix| head_lower.ends_with(suffix));

    let (first_name, last_name) = if is_reversed {
        (tail, head)
    } else {
        (head, tail)
    };
    let initial: String = first_name.chars().take(1).collect();
    format!("{initial}. {last_name}")
}

/// Normalize a Bakaláři group reference to the app's canonical form.
///   class pages:   "sk1 - 1. skupina" → "1.sk", "tvk1 - …" → "TVk1", "" → None
///   teacher/room:  "2.A sk1 - 1. skupina" → "2.A 1.sk", "2.D celá - celá třída" / "2.D" → "2.D celá"
pub fn normalize_group(groups_names: Option<&str>, tooltip_group: Option<&str>) -> Option<String> {
    let base = non_empty(groups_names)
        .or(non_empty(tooltip_group))
        .unwrap_or("");
    let raw = js_trim(base.split(" - ").next().unwrap_or(""));
    if raw.is_empty() {
        return None;
    }

    let parts: Vec<&str> = js_split_whitespace(raw).collect();
    let class_name = parts
        .first()
        .filter(|part| CLASS_RE.is_match(part))
        .map(|part| part.to_string());
    let code = if class_name.is_some() {
        parts.iter().skip(1).copied().collect::<Vec<_>>().join(" ")
    } else {
        raw.to_string()
    };
    let code = js_trim(&code);
    let normalized = if code.is_empty() {
        "celá".to_string()
    } else {
        let standardized = standardize_group_name(Some(code));
        if standardized.is_empty() {
            "celá".to_string()
        } else {
            standardized
        }
    };

    match class_name {
        Some(class) => Some(format!("{class} {normalized}")),
        None if normalized == "celá" => None,
        None => Some(normalized),
    }
}

// ---------------------------------------------------------------------------
// Lesson details
// ---------------------------------------------------------------------------

/// `text.charAt(0).toUpperCase() + text.slice(1)`. `charAt(0)` of a character
/// outside the BMP is half a surrogate pair, which JS leaves as it is.
fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if first.len_utf16() == 1 => {
            first.to_uppercase().collect::<String>() + chars.as_str()
        }
        Some(_) => text.to_string(),
        None => String::new(),
    }
}

/// Subject name from `subjecttext` ("Matematika | po 1 (8:00 - 8:45)" → "Matematika").
fn subject_from_subjecttext(data: &Js<'_>) -> String {
    data.text("subjecttext")
        .map(|text| js_trim(text.split('|').next().unwrap_or("")).to_string())
        .unwrap_or_default()
}

/// One `.day-item-hover` data-detail / `TooltipDetails` payload (already parsed)
/// as a lesson. None when the payload is JSON `null`.
fn lesson_from_detail(
    data: &Js<'_>,
    day_index: i64,
    day_name: &str,
    hour: i64,
    date: Option<&str>,
) -> Option<Lesson> {
    if matches!(data, Js::Null) {
        return None;
    }
    let owned = |key: &str| data.text(key).map(Cow::into_owned);

    let subject: String;
    let mut teacher = owned("teacher").unwrap_or_default();
    let mut change_info = owned("changeinfo").map(|text| ChangeInfo {
        raw: text.clone(),
        description: text,
    });
    let type_raw = data.text("type");
    let removed_info = data.text("removedinfo");
    let absent_name = data.text("InfoAbsentName");

    match (
        type_raw.as_deref(),
        removed_info.as_deref(),
        absent_name.as_deref(),
    ) {
        // "Vyjmuto z rozvrhu (PŘEDMĚT, UČITEL)" / "Zrušeno (PŘEDMĚT, UČITEL)"
        (Some("removed"), Some(info), _) => {
            if let Some(caps) = REMOVED_RE.captures(info) {
                subject = js_trim(caps.get(1).map_or("", |m| m.as_str())).to_string();
                teacher =
                    abbreviate_teacher_name(Some(js_trim(caps.get(2).map_or("", |m| m.as_str()))));
            } else {
                subject = subject_from_subjecttext(data);
            }
            change_info = Some(ChangeInfo {
                raw: info.to_string(),
                description: info.to_string(),
            });
        }
        (Some("absent"), _, Some(name)) => {
            subject = capitalize(name);
            let absent_info = owned("absentinfo");
            change_info = Some(ChangeInfo {
                raw: absent_info.clone().unwrap_or_else(|| "Absence".to_string()),
                description: match &absent_info {
                    Some(info) => format!("{name} ({info})"),
                    None => name.to_string(),
                },
            });
        }
        _ => {
            subject = subject_from_subjecttext(data);
        }
    }

    Some(Lesson {
        day: day_index,
        day_name: day_name.to_string(),
        // Calendar date of the lesson. Without it two different weeks look the
        // same to the change detector (false "changes" every Monday).
        date: date.map(str::to_string),
        hour,
        subject,
        teacher,
        room: owned("room"),
        group: owned("group"),
        theme: owned("theme"),
        kind: type_raw.map_or_else(|| "normal".to_string(), Cow::into_owned),
        changed: change_info.is_some(),
        change_info,
    })
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

/// "7:10" / "07:10:00" → minutes since midnight.
fn to_minutes(time: Option<&str>) -> Option<i64> {
    let caps = TIME_RE.captures(non_empty(time).unwrap_or(""))?;
    let hours: i64 = caps.get(1)?.as_str().parse().ok()?;
    let minutes: i64 = caps.get(2)?.as_str().parse().ok()?;
    Some(hours * 60 + minutes)
}

/// 'YYYY-MM-DD' → date, or None for anything else (including impossible dates).
fn parse_iso_date(iso: &str) -> Option<NaiveDate> {
    let caps = ISO_RE.captures(iso)?;
    let year: i32 = caps.get(1)?.as_str().parse().ok()?;
    let month: u32 = caps.get(2)?.as_str().parse().ok()?;
    let day: u32 = caps.get(3)?.as_str().parse().ok()?;
    NaiveDate::from_ymd_opt(year, month, day)
}

fn format_iso(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

fn midnight_ms(date: NaiveDate) -> i64 {
    date.and_time(NaiveTime::MIN).and_utc().timestamp_millis()
}

/// Turn Bakaláři's "D.M." day label (`Days[].Date`, e.g. "7.9." — the page has
/// no year) into 'YYYY-MM-DD'. The year is the one of Y−1, Y, Y+1 (Y = year of
/// `now`, i.e. when the page was downloaded) that puts the date closest to
/// `now`, so the week across New Year resolves correctly ("4.1." fetched on
/// 30.12.2026 → 2027-01-04). An explicit year ("7.9.2026") is used as is.
pub fn infer_iso_date(label: Option<&str>, now: DateTime<Utc>) -> Option<String> {
    let caps = DATE_LABEL_RE.captures(js_trim(non_empty(label)?))?;
    let day: u32 = caps.get(1)?.as_str().parse().ok()?;
    let month: u32 = caps.get(2)?.as_str().parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    // Rejects 31.4., 29.2.2027 and the like.
    let valid = |year: i32| NaiveDate::from_ymd_opt(year, month, day);

    if let Some(year) = caps.get(3) {
        let year: i32 = year.as_str().parse().ok()?;
        return valid(year).map(format_iso);
    }

    let reference = now.timestamp_millis();
    let mut best: Option<(i64, NaiveDate)> = None;
    for year in [now.year() - 1, now.year(), now.year() + 1] {
        let Some(date) = valid(year) else {
            continue;
        };
        let ms = midnight_ms(date);
        let better = match best {
            None => true,
            Some((best_ms, _)) => (ms - reference).abs() < (best_ms - reference).abs(),
        };
        if better {
            best = Some((ms, date));
        }
    }
    best.map(|(_, date)| format_iso(date))
}

/// Monday of the ISO week containing `iso` ('YYYY-MM-DD'), or None.
pub fn monday_of(iso: &str) -> Option<String> {
    let date = parse_iso_date(iso)?;
    let weekday = u64::from(date.weekday().num_days_from_monday());
    date.checked_sub_days(chrono::Days::new(weekday))
        .map(format_iso)
}

/// `iso` + `days` calendar days ('YYYY-MM-DD'), or None.
pub fn add_days_iso(iso: &str, days: i64) -> Option<String> {
    let date = parse_iso_date(iso)?;
    let delta = TimeDelta::try_days(days)?;
    date.checked_add_signed(delta).map(format_iso)
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------

/// Extract the JSON object assigned to `const timetableData = {...}` in the
/// page's inline script (Bakaláři timetable since 2026-08). None when the
/// marker is missing or the object is not valid JSON.
fn extract_embedded_timetable_data(html: &str) -> Option<Js<'_>> {
    const MARKER: &str = "const timetableData = ";
    let start = html.find(MARKER)?;
    let rest = &html[start + MARKER.len()..];
    // The JS scans to the brace that closes the first one (skipping strings) and
    // JSON.parses the text up to there. That text is valid JSON exactly when the rest
    // of the page starts (after JSON whitespace) with a valid JSON object, and it is
    // then that object: parsing one value from the rest of the page gives the same
    // result without scanning the page twice.
    if !rest.trim_start_matches([' ', '\t', '\n', '\r']).starts_with('{') {
        return None;
    }
    let mut deserializer = serde_json::Deserializer::from_str(rest);
    Js::deserialize(&mut deserializer).ok()
}

/// Parse the embedded timetable model (Days → Hours → Atoms).
/// The hour number comes from the raster (`Hours[].Caption` matched by begin
/// time); an hour or atom whose time is not in the raster is skipped.
fn parse_embedded_timetable(data: &Js<'_>, now: DateTime<Utc>) -> TimetablePage {
    let mut hour_by_start: BTreeMap<i64, i64> = BTreeMap::new();
    for raster_hour in data.field("Hours").items() {
        let Some(minutes) = to_minutes(raster_hour.text("BeginTime").as_deref()) else {
            continue;
        };
        // JS: /^\d+$/.test(String(h.Caption)), so a numeric 0 is a valid caption
        let Some(caption) = raster_hour.field("Caption").string() else {
            continue;
        };
        if caption.chars().all(|c| c.is_ascii_digit())
            && let Ok(hour) = caption.parse::<i64>()
        {
            hour_by_start.insert(minutes, hour);
        }
    }

    let days = data.field("Days").items();
    let mut lessons = Vec::new();
    let mut days_off = Vec::new();
    let mut week_start: Option<String> = None;

    for (position, day) in days.iter().enumerate() {
        let date = infer_iso_date(day.text("Date").as_deref(), now);
        // Day-off days still carry a date, so a week that is entirely off gets a weekStart too.
        if week_start.is_none()
            && let Some(date) = &date
        {
            week_start = monday_of(date);
        }
        let day_name = js_trim(day.text("DayAbbrev").as_deref().unwrap_or("")).to_string();
        let day_index = DAY_NAMES
            .iter()
            .position(|name| *name == day_name.to_lowercase())
            .map_or(position as i64, |index| index as i64);

        if day.field("DayOff").truthy() {
            // Kept so later steps know the day is a holiday, not a day whose
            // lessons all disappeared (see add_removed_lessons_from_permanent).
            days_off.push(DayOff {
                day: day_index,
                date: date.clone(),
                name: js_trim(day.text("DayOffName").as_deref().unwrap_or("")).to_string(),
            });
            continue;
        }

        for slot in day.field("Hours").items() {
            let Some(hour) = to_minutes(slot.text("Begin").as_deref())
                .and_then(|minutes| hour_by_start.get(&minutes).copied())
            else {
                continue;
            };

            let atom_list = slot.field("Atoms").items();
            let atoms: &[Js<'_>] = if !atom_list.is_empty() {
                atom_list
            } else if slot.field("TooltipDetails").truthy() {
                std::slice::from_ref(slot)
            } else {
                &[]
            };

            for atom in atoms {
                let Some(tooltip) = atom.text("TooltipDetails") else {
                    continue;
                };
                // The JS parses the tooltip twice (once for the lesson, once for its
                // group); one parse gives the same values.
                let Some(detail) = parse_json(&tooltip) else {
                    continue;
                };
                let Some(mut lesson) =
                    lesson_from_detail(&detail, day_index, &day_name, hour, date.as_deref())
                else {
                    continue;
                };

                let derived_room = lesson
                    .room
                    .as_deref()
                    .map(|room| js_trim(room.split(" - ").next().unwrap_or("")).to_string())
                    .filter(|room| !room.is_empty());
                lesson.room = atom.text("Room").map(Cow::into_owned).or(derived_room);
                lesson.group = normalize_group(
                    atom.text("GroupsNames").as_deref(),
                    detail.text("group").as_deref(),
                );
                if lesson.teacher.is_empty()
                    && let Some(teacher) = atom.text("TeacherFullname")
                {
                    lesson.teacher = teacher.into_owned();
                }
                lessons.push(lesson);
            }
        }
    }

    // Distinct hour numbers of the raster, sorted.
    let hours: BTreeSet<i64> = hour_by_start.values().copied().collect();

    TimetablePage {
        lessons,
        week_start,
        // "Nothing to show because the whole week is off" (holidays) is a legitimate
        // empty timetable; an empty Days list is not (prefetch keeps the old snapshot then).
        all_days_off: !days.is_empty() && days.iter().all(|day| day.field("DayOff").truthy()),
        days_off,
        hours: hours.into_iter().collect(),
        format: PageFormat::Embedded,
    }
}

/// Pre-2026 markup: one .bk-timetable-cell per hour, lessons in data-detail.
fn parse_legacy_timetable_html(html: &str) -> Vec<Lesson> {
    let document = Html::parse_document(html);
    let mut lessons = Vec::new();

    for row in document.select(&ROW_SEL) {
        let day_text: String = row.select(&DAY_SEL).flat_map(|element| element.text()).collect();
        let day_name = js_trim(&day_text).to_string();
        let day_index = DAY_NAMES
            .iter()
            .position(|name| *name == day_name.to_lowercase())
            .map_or(-1, |index| index as i64);

        for (hour, cell) in row.select(&CELL_SEL).enumerate() {
            for item in cell.select(&ITEM_SEL) {
                let Some(detail) = item.value().attr("data-detail") else {
                    continue;
                };
                if detail.is_empty() {
                    continue;
                }
                if let Some(lesson) = parse_json(detail).and_then(|data| {
                    lesson_from_detail(&data, day_index, &day_name, hour as i64, None)
                }) {
                    lessons.push(lesson);
                }
            }
        }
    }

    lessons
}

/// Parse a Bakaláři public timetable page with everything prefetch needs.
/// `now` = download time, used to infer the year of "D.M." dates.
pub fn parse_timetable_page(html: &str, now: DateTime<Utc>) -> TimetablePage {
    if let Some(embedded) = extract_embedded_timetable_data(html) {
        return parse_embedded_timetable(&embedded, now);
    }
    // The pre-2026 markup has no dates in its cells, so its week is unknown (None):
    // the change detector then does not compare it rather than guess.
    TimetablePage {
        lessons: parse_legacy_timetable_html(html),
        week_start: None,
        all_days_off: false,
        days_off: Vec::new(),
        hours: Vec::new(),
        format: PageFormat::Legacy,
    }
}

/// Parse a Bakaláři public timetable HTML page into a flat list of lessons.
/// Supports the current page (data embedded as `const timetableData = {...}`)
/// and the pre-2026 server-rendered markup (`.day-item-hover[data-detail]`).
pub fn parse_timetable_html(html: &str, now: DateTime<Utc>) -> Vec<Lesson> {
    parse_timetable_page(html, now).lessons
}

/// Day indexes of the days off of a page (integer days only, as `dayOffIndexes`).
pub fn day_off_indexes(days_off: &[DayOff]) -> BTreeSet<i64> {
    days_off
        .iter()
        .map(|entry| entry.day)
        .filter(|day| *day != MISSING_INDEX)
        .collect()
}

/// `keyOf` of `addRemovedLessonsFromPermanent` (a missing day or hour joins as "").
fn lesson_key(lesson: &Lesson) -> String {
    let index = |value: i64| {
        if value == MISSING_INDEX { String::new() } else { value.to_string() }
    };
    [
        index(lesson.day),
        index(lesson.hour),
        js_trim(&lesson.subject).to_lowercase(),
        js_trim(&lesson.teacher).to_lowercase(),
        standardize_group_name(lesson.group.as_deref()),
    ]
    .join("-")
}

/// Positions in `permanent` of the lessons that [`add_removed_lessons_from_permanent`]
/// copies as cancelled: not "removed" themselves, not on a day off, and without a
/// lesson of the same day, hour, subject, teacher and group in `actual`.
pub fn removed_from_permanent(actual: &[Lesson], permanent: &[Lesson], days_off: &[DayOff]) -> Vec<usize> {
    let off_days = day_off_indexes(days_off);
    let actual_keys: HashSet<String> = actual
        .iter()
        .filter(|lesson| lesson.kind != "removed")
        .map(lesson_key)
        .collect();
    permanent
        .iter()
        .enumerate()
        .filter(|(_, perm)| {
            perm.kind != "removed"
                && !off_days.contains(&perm.day)
                && !actual_keys.contains(&lesson_key(perm))
        })
        .map(|(position, _)| position)
        .collect()
}

/// Date of a lesson copied from the permanent schedule into the week `week_start`:
/// the day of that week, or None (no week, no integer day).
pub fn removed_lesson_date(week_start: Option<&str>, day: i64) -> Option<String> {
    match week_start {
        Some(start) if !start.is_empty() && day >= 0 => add_days_iso(start, day),
        _ => None,
    }
}

/// Add lessons that exist in the permanent schedule but are missing from the
/// actual one as type="removed", so cancelled group lessons still render
/// (struck through). Existing "removed" entries in `actual` are rebuilt.
/// Days off (holidays, "ředitelské volno") are skipped: their lessons are not
/// cancelled one by one, the whole day is free.
///
/// `week_start` is the week of `actual`; the copied lessons get the date of
/// their day in that week (the permanent ones have none). `days_off` is
/// `TimetablePage::days_off` of the same week.
pub fn add_removed_lessons_from_permanent(
    actual: &[Lesson],
    permanent: &[Lesson],
    week_start: Option<&str>,
    days_off: &[DayOff],
) -> Vec<Lesson> {
    if permanent.is_empty() {
        return actual.to_vec();
    }
    let removed_lessons: Vec<Lesson> = removed_from_permanent(actual, permanent, days_off)
        .into_iter()
        .map(|position| {
            let perm = &permanent[position];
            Lesson {
                date: removed_lesson_date(week_start, perm.day),
                kind: "removed".to_string(),
                changed: true,
                change_info: Some(ChangeInfo {
                    raw: REMOVED_LESSON_INFO.to_string(),
                    description: REMOVED_LESSON_INFO.to_string(),
                }),
                ..perm.clone()
            }
        })
        .collect();

    if !removed_lessons.is_empty() {
        info!(
            "   📍 Added {} removed lessons from permanent schedule",
            removed_lessons.len()
        );
    }

    let mut result: Vec<Lesson> = actual
        .iter()
        .filter(|lesson| lesson.kind != "removed")
        .cloned()
        .collect();
    result.extend(removed_lessons);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const SAMPLE: &str = include_str!("../../test/fixtures/timetable-sample.html");
    const EMBEDDED: &str = include_str!("../../test/fixtures/timetable-embedded.html");

    /// Fixture page shows the week of Monday 7.9.2026; downloaded on Tuesday 8.9.2026.
    fn fetched_at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 8, 10, 0, 0)
            .single()
            .expect("valid date")
    }

    fn s(text: &str) -> String {
        text.to_string()
    }

    #[test]
    fn standardize_group_name_understands_2026_codes() {
        assert_eq!(standardize_group_name(Some("sk1 - 1. skupina")), "1.sk");
        assert_eq!(standardize_group_name(Some("sk2")), "2.sk");
        assert_eq!(standardize_group_name(Some("ak1 - 1. skupina AK")), "1.ak");
        assert_eq!(
            standardize_group_name(Some("tvk1 - Tělesná výchova - kluci")),
            "TVk1"
        );
        assert_eq!(standardize_group_name(Some("celá - celá třída")), "");
        assert_eq!(standardize_group_name(Some("xtvd - TV dívky all")), "xtvd");
        assert_eq!(
            standardize_group_name(Some("sem - volitelné semináře")),
            "sem"
        );
        assert_eq!(standardize_group_name(Some("1.ak")), "1.ak");
        assert_eq!(standardize_group_name(Some("TVk1")), "TVk1");
    }

    #[test]
    fn standardize_group_name_normalizes_numbered_groups() {
        let cases = [
            ("1. sk", "1.sk"),
            ("1.sk", "1.sk"),
            ("skupina 1", "1.sk"),
            ("2.skupina", "2.sk"),
            ("sk 3", "3.sk"),
            ("TVk1", "TVk1"),
            ("TVDi", "TVDi"),
            ("TVCh", "TVCh"),
            ("celá třída", ""),
            ("cela", ""),
            ("", ""),
            ("něco jiného", "něco jiného"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                standardize_group_name(Some(input)),
                expected,
                "input {input:?}"
            );
        }
        assert_eq!(standardize_group_name(None), "");
    }

    #[test]
    fn normalize_group_maps_class_and_teacher_room_references() {
        assert_eq!(
            normalize_group(Some("sk1"), Some("sk1 - 1. skupina")).as_deref(),
            Some("1.sk")
        );
        assert_eq!(
            normalize_group(Some("tvk2"), Some("tvk2 - Tělesná výchova - kluci 2")).as_deref(),
            Some("TVk2")
        );
        assert_eq!(
            normalize_group(Some(""), Some("")),
            None,
            "whole class on a class page"
        );
        assert_eq!(normalize_group(None, None), None);
        assert_eq!(
            normalize_group(Some("2.A sk1"), Some("2.A sk1 - 1. skupina")).as_deref(),
            Some("2.A 1.sk")
        );
        assert_eq!(
            normalize_group(Some("2.D"), Some("2.D celá - celá třída")).as_deref(),
            Some("2.D celá")
        );
        assert_eq!(
            normalize_group(None, Some("3.A celá - celá třída")).as_deref(),
            Some("3.A celá"),
            "tooltip fallback"
        );
        assert_eq!(
            normalize_group(Some("4.A tvk1"), None).as_deref(),
            Some("4.A TVk1")
        );
    }

    #[test]
    fn abbreviate_teacher_name_handles_both_orders_and_titles() {
        assert_eq!(
            abbreviate_teacher_name(Some("Příkladovič Radim")),
            "R. Příkladovič"
        );
        assert_eq!(
            abbreviate_teacher_name(Some("Radim Příkladovič")),
            "R. Příkladovič"
        );
        assert_eq!(
            abbreviate_teacher_name(Some("Ing. Mgr. Nováková Jana")),
            "J. Nováková"
        );
        assert_eq!(abbreviate_teacher_name(Some("Jan Malý, Ph.D.")), "J. Malý");
        assert_eq!(abbreviate_teacher_name(Some("Horák")), "HO");
        assert_eq!(abbreviate_teacher_name(Some("")), "");
        assert_eq!(abbreviate_teacher_name(None), "");
    }

    #[test]
    fn matches_group_filters_normalizes_both_sides_and_passes_whole_class() {
        let f = |items: &[&str]| items.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        assert!(
            matches_group_filters(Some("1. sk"), &f(&[])),
            "no filters = everything"
        );
        assert!(matches_group_filters(Some("1. sk"), &f(&["all"])));
        assert!(
            matches_group_filters(None, &f(&["2.sk"])),
            "no group = whole class"
        );
        assert!(matches_group_filters(Some("celá třída"), &f(&["2.sk"])));
        assert!(matches_group_filters(Some("1. sk"), &f(&["1.sk"])));
        assert!(
            matches_group_filters(Some("1.sk"), &f(&["skupina 1"])),
            "legacy filter spelling still matches"
        );
        assert!(!matches_group_filters(Some("1. sk"), &f(&["2.sk"])));
        assert!(
            !matches_group_filters(Some("TVk1"), &f(&["1.sk"])),
            "special groups never collapse to 1.sk"
        );
        assert!(matches_group_filters(Some("TVk1"), &f(&["TVk1", "2.sk"])));
    }

    #[test]
    fn infer_iso_date_picks_the_year_closest_to_the_download() {
        let at = |iso: &str| {
            Utc.with_ymd_and_hms(
                iso[0..4].parse().expect("year"),
                iso[5..7].parse().expect("month"),
                iso[8..10].parse().expect("day"),
                12,
                0,
                0,
            )
            .single()
            .expect("valid date")
        };
        assert_eq!(
            infer_iso_date(Some("7.9."), at("2026-09-08")).as_deref(),
            Some("2026-09-07")
        );
        assert_eq!(
            infer_iso_date(Some("9.11."), at("2026-11-06")).as_deref(),
            Some("2026-11-09"),
            "next week, same year"
        );
        assert_eq!(
            infer_iso_date(Some("4.1."), at("2026-12-30")).as_deref(),
            Some("2027-01-04")
        );
        assert_eq!(
            infer_iso_date(Some("28.12."), at("2027-01-02")).as_deref(),
            Some("2026-12-28")
        );
        assert_eq!(
            infer_iso_date(Some("31.12."), at("2026-12-31")).as_deref(),
            Some("2026-12-31")
        );
        assert_eq!(
            infer_iso_date(Some("1.1."), at("2026-12-31")).as_deref(),
            Some("2027-01-01")
        );
        assert_eq!(
            infer_iso_date(Some(" 7. 9. "), at("2026-09-08")).as_deref(),
            Some("2026-09-07")
        );
        assert_eq!(
            infer_iso_date(Some("7.9"), at("2026-09-08")).as_deref(),
            Some("2026-09-07")
        );
        assert_eq!(
            infer_iso_date(Some("7.9.2025"), at("2026-09-08")).as_deref(),
            Some("2025-09-07"),
            "explicit year wins"
        );
        assert_eq!(
            infer_iso_date(Some("29.2."), at("2027-03-01")).as_deref(),
            Some("2028-02-29")
        );
        for bad in [
            Some(""),
            None,
            Some("pondělí"),
            Some("32.1."),
            Some("0.5."),
            Some("1.13."),
            Some("31.4."),
            Some("29.2.2027"),
        ] {
            assert_eq!(infer_iso_date(bad, at("2026-09-08")), None, "input {bad:?}");
        }
    }

    #[test]
    fn js_number_to_string_matches_node() {
        // expected values: String(x) in Node 22
        let cases: [(f64, &str); 21] = [
            (1.0, "1"),
            (1.5, "1.5"),
            (1e21, "1e+21"),
            (1e-7, "1e-7"),
            (1e5, "100000"),
            (12_345_678_901_234_567_890.0, "12345678901234567000"),
            (-5.0, "-5"),
            (0.1, "0.1"),
            (123e-20, "1.23e-18"),
            (f64::MAX, "1.7976931348623157e+308"),
            (5e-324, "5e-324"),
            (0.000_001, "0.000001"),
            (1.234_567_890_123_456_8e20, "123456789012345680000"),
            (1e20, "100000000000000000000"),
            (9_007_199_254_740_992.0, "9007199254740992"),
            (-0.0, "0"),
            (-1.5e-10, "-1.5e-10"),
            (123.456, "123.456"),
            (1.0 / 3.0, "0.3333333333333333"),
            (f64::INFINITY, "Infinity"),
            (f64::NAN, "NaN"),
        ];
        for (value, expected) in cases {
            assert_eq!(js_number_to_string(value), expected, "{value:e}");
        }
    }

    #[test]
    fn date_helpers_do_not_panic_on_extreme_input() {
        assert_eq!(add_days_iso("2026-01-01", i64::MAX), None);
        assert_eq!(add_days_iso("2026-01-01", i64::MIN), None);
        assert!(add_days_iso("9999-12-31", 1).is_some());
        assert!(add_days_iso("0000-01-01", -1).is_some());
        assert!(monday_of("0000-01-01").is_some());
        assert_eq!(monday_of("99999-01-01"), None);
        assert_eq!(infer_iso_date(Some("31.12.9999"), fetched_at()).as_deref(), Some("9999-12-31"));
        // years outside 0000-9999 are formatted by chrono (Node prints "10000-01-01");
        // unreachable, the labels come from Bakaláři pages (see PORTING.md)
        let far = Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59).single().expect("valid date");
        assert_eq!(infer_iso_date(Some("1.1."), far).as_deref(), Some("+10000-01-01"));
    }

    #[test]
    fn monday_of_and_add_days_iso_do_calendar_arithmetic() {
        assert_eq!(
            monday_of("2026-09-07").as_deref(),
            Some("2026-09-07"),
            "Monday stays"
        );
        assert_eq!(
            monday_of("2026-09-13").as_deref(),
            Some("2026-09-07"),
            "Sunday belongs to the week before"
        );
        assert_eq!(
            monday_of("2027-01-01").as_deref(),
            Some("2026-12-28"),
            "week across New Year"
        );
        assert_eq!(
            monday_of("2026-03-29").as_deref(),
            Some("2026-03-23"),
            "DST change day (Europe)"
        );
        assert_eq!(monday_of("2026-02-30"), None);
        assert_eq!(add_days_iso("2026-12-28", 4).as_deref(), Some("2027-01-01"));
        assert_eq!(add_days_iso("bad", 1), None);
    }

    #[test]
    fn parse_timetable_html_parses_the_2026_embedded_json_page() {
        let lessons = parse_timetable_html(EMBEDDED, fetched_at());

        // 21 atoms in the fixture (po + út) + 1 hour-level absence (čt); day-off (st) contributes nothing
        assert_eq!(lessons.len(), 22);
        let mut days: Vec<i64> = lessons.iter().map(|l| l.day).collect();
        days.sort_unstable();
        days.dedup();
        assert_eq!(days, vec![0, 1, 3]);

        // hour numbers come from the raster, not from Hour.Index (which is offset by 2)
        let mut mon: Vec<&Lesson> = lessons
            .iter()
            .filter(|l| l.day == 0 && l.kind != "removed")
            .collect();
        mon.sort_by_key(|l| l.hour);
        assert_eq!(
            mon.iter().map(|l| l.hour).collect::<Vec<_>>(),
            vec![0, 1, 2, 2, 3, 4, 5, 6]
        );
        let first = mon[0];
        assert_eq!(first.day_name, "po");
        assert_eq!(first.subject, "Dopravní telematika");
        assert_eq!(first.teacher, "Ing. Bc. Jan Vzorek MBA");
        assert_eq!(
            first.date.as_deref(),
            Some("2026-09-07"),
            "date of the day from Days[].Date + year of the download"
        );
        assert_eq!(
            first.room.as_deref(),
            Some("A104"),
            "short room code from the atom, not the tooltip description"
        );
        assert_eq!(first.group, None, "whole-class lesson has no group");
        assert_eq!(first.kind, "atom");

        // split hour keeps both groups in canonical form
        let mut split: Vec<String> = mon
            .iter()
            .filter(|l| l.hour == 2)
            .filter_map(|l| l.group.clone())
            .collect();
        split.sort();
        assert_eq!(split, vec![s("1.sk"), s("2.sk")]);

        // substitution / move carries changeInfo
        let changed = lessons.iter().find(|l| l.changed && l.kind == "atom");
        assert!(changed.is_some_and(|l| l.change_info.as_ref().is_some_and(|c| !c.raw.is_empty())));

        // removed atoms: subject + abbreviated teacher parsed from removedinfo, no group
        let removed: Vec<&Lesson> = lessons.iter().filter(|l| l.kind == "removed").collect();
        assert!(removed.len() >= 2);
        assert_eq!(removed[0].subject, "MOD");
        assert_eq!(removed[0].teacher, "V. Vzorová");
        assert_eq!(removed[0].group, None);
        assert!(removed[0].changed);

        // special TV group and hour-level absence
        assert!(
            lessons
                .iter()
                .any(|l| l.group.as_deref() == Some("xtvd") && l.day == 1)
        );
        let absent = lessons
            .iter()
            .find(|l| l.kind == "absent")
            .expect("absent lesson");
        assert_eq!(absent.day, 3);
        assert_eq!(absent.hour, 1);
        assert_eq!(absent.subject, "Exkurze");
        assert_eq!(absent.date.as_deref(), Some("2026-09-10"));

        // every lesson carries the date of its day
        for lesson in &lessons {
            let expected = match lesson.day {
                0 => "2026-09-07",
                1 => "2026-09-08",
                3 => "2026-09-10",
                _ => "",
            };
            assert_eq!(lesson.date.as_deref(), Some(expected), "day {}", lesson.day);
        }
    }

    #[test]
    fn parse_timetable_page_returns_week_start_hour_raster_and_day_off() {
        let page = parse_timetable_page(EMBEDDED, fetched_at());
        assert_eq!(page.format, PageFormat::Embedded);
        assert_eq!(page.week_start.as_deref(), Some("2026-09-07"));
        assert!(!page.all_days_off, "only Wednesday is a day off");
        assert_eq!(page.hours, (0..=11).collect::<Vec<i64>>());
        assert_eq!(page.lessons.len(), 22);
        assert_eq!(
            page.days_off,
            vec![DayOff {
                day: 2,
                date: Some(s("2026-09-09")),
                name: s("ředitelské volno")
            }]
        );
        assert!(
            !page.lessons.iter().any(|l| l.day == 2),
            "no lessons on the day off"
        );

        // the same page fetched at New Year's Eve 2026 is still read as September 2026 (nearest year)
        let new_year = Utc
            .with_ymd_and_hms(2026, 12, 31, 12, 0, 0)
            .single()
            .expect("valid date");
        assert_eq!(
            parse_timetable_page(EMBEDDED, new_year)
                .week_start
                .as_deref(),
            Some("2026-09-07")
        );

        let legacy = parse_timetable_page(SAMPLE, fetched_at());
        assert_eq!(legacy.format, PageFormat::Legacy);
        assert!(legacy.days_off.is_empty());
        assert_eq!(legacy.week_start, None);
    }

    #[test]
    fn parse_timetable_page_handles_whole_week_off_empty_days_and_legacy_pages() {
        let page_with = |days: &str| {
            format!(
                r#"<script>const timetableData = {{"Hours": [{{"Caption": "1", "BeginTime": "8:00"}}], "Days": {days}}};</script>"#
            )
        };
        let holidays = parse_timetable_page(
            &page_with(
                r#"[{"DayAbbrev":"po","Date":"28.12.","DayOff":true,"DayOffName":"vánoční prázdniny","Hours":[]},{"DayAbbrev":"út","Date":"29.12.","DayOff":true,"Hours":[]}]"#,
            ),
            Utc.with_ymd_and_hms(2026, 12, 20, 8, 0, 0)
                .single()
                .expect("valid date"),
        );
        assert!(holidays.lessons.is_empty());
        assert!(holidays.all_days_off);
        assert_eq!(
            holidays.week_start.as_deref(),
            Some("2026-12-28"),
            "a week entirely off still has a week"
        );

        let empty = parse_timetable_page(&page_with("[]"), fetched_at());
        assert!(!empty.all_days_off, "no days at all is not holidays");
        assert_eq!(empty.week_start, None);
    }

    #[test]
    fn parse_timetable_html_parses_legacy_markup() {
        let lessons = parse_timetable_html(SAMPLE, fetched_at());
        assert_eq!(
            lessons.len(),
            6,
            "invalid JSON and missing data-detail are skipped"
        );

        assert_eq!(
            lessons[0],
            Lesson {
                day: 0,
                day_name: s("po"),
                date: None,
                hour: 1,
                subject: s("Matematika"),
                teacher: s("Nováková Jana"),
                room: Some(s("A12")),
                group: None,
                theme: Some(s("Rovnice")),
                kind: s("atom"),
                changed: false,
                change_info: None,
            }
        );

        let (grp1, grp2) = (&lessons[1], &lessons[2]);
        assert_eq!(grp1.hour, 2);
        assert_eq!(
            grp1.group.as_deref(),
            Some("1. sk"),
            "legacy markup keeps the raw group"
        );
        assert!(!grp1.changed);
        assert_eq!(grp2.group.as_deref(), Some("2. sk"));
        assert!(grp2.changed);
        assert_eq!(
            grp2.change_info,
            Some(ChangeInfo {
                raw: s("Suplování: Dvořák Petr za Malý Jan"),
                description: s("Suplování: Dvořák Petr za Malý Jan"),
            })
        );

        let removed = &lessons[3];
        assert_eq!(removed.kind, "removed");
        assert_eq!(removed.subject, "Fyzika");
        assert_eq!(
            removed.teacher, "T. Horák",
            "teacher from removedinfo is abbreviated"
        );
        assert!(removed.changed);
        assert_eq!(
            removed.change_info.as_ref().map(|c| c.raw.as_str()),
            Some("Vyjmuto z rozvrhu (Fyzika, Ing. Horák Tomáš)")
        );

        let absent = &lessons[4];
        assert_eq!(absent.kind, "absent");
        assert_eq!(absent.subject, "Exkurze");
        assert_eq!(
            absent.change_info.as_ref().map(|c| c.description.as_str()),
            Some("exkurze (celý den)")
        );

        let tue = &lessons[5];
        assert_eq!(tue.day, 1);
        assert_eq!(tue.day_name, "út");
        assert_eq!(tue.hour, 0);
        assert_eq!(tue.group.as_deref(), Some("TVk1"));

        assert!(lessons.iter().all(|l| l.date.is_none()));
        assert!(
            parse_timetable_html(
                "<html><body><h1>Přihlášení</h1></body></html>",
                fetched_at()
            )
            .is_empty()
        );
        assert!(parse_timetable_html("", fetched_at()).is_empty());
    }

    #[test]
    fn add_removed_lessons_from_permanent_marks_missing_lessons_as_removed() {
        let lesson =
            |day, hour, subject: &str, teacher: &str, group: Option<&str>, kind: &str| Lesson {
                day,
                day_name: s("po"),
                date: None,
                hour,
                subject: s(subject),
                teacher: s(teacher),
                room: None,
                group: group.map(s),
                theme: None,
                kind: s(kind),
                changed: false,
                change_info: None,
            };
        let permanent = vec![
            lesson(0, 1, "Matematika", "Nováková Jana", None, "atom"),
            lesson(
                0,
                2,
                "Programování",
                "Příkladovič Radim",
                Some("1. sk"),
                "atom",
            ),
            lesson(0, 2, "Programování", "Dvořák Petr", Some("2. sk"), "atom"),
            lesson(0, 3, "Fyzika", "Horák", None, "removed"),
        ];
        let actual = vec![
            lesson(0, 1, "Matematika", "Nováková Jana", None, "atom"),
            // group spelled differently must still match
            lesson(
                0,
                2,
                "Programování",
                "Příkladovič Radim",
                Some("1.sk"),
                "atom",
            ),
            // stale removed entry in actual is dropped and rebuilt
            lesson(0, 5, "Stale", "", None, "removed"),
        ];

        let result = add_removed_lessons_from_permanent(&actual, &permanent, None, &[]);
        assert_eq!(result.len(), 3);
        assert!(!result.iter().any(|l| l.subject == "Stale"));
        let removed = result
            .iter()
            .find(|l| l.kind == "removed")
            .expect("removed lesson");
        assert_eq!(removed.subject, "Programování");
        assert_eq!(removed.group.as_deref(), Some("2. sk"));
        assert!(removed.changed);
        assert_eq!(
            removed.change_info,
            Some(ChangeInfo {
                raw: s("Hodina odpadla"),
                description: s("Hodina odpadla")
            })
        );
        assert_eq!(removed.date, None, "week unknown, no date");

        let dated =
            add_removed_lessons_from_permanent(&actual, &permanent, Some("2026-11-02"), &[]);
        assert_eq!(
            dated
                .iter()
                .find(|l| l.kind == "removed")
                .and_then(|l| l.date.clone())
                .as_deref(),
            Some("2026-11-02")
        );
        let tuesday = add_removed_lessons_from_permanent(
            &[],
            &[lesson(1, 1, "X", "", None, "atom")],
            Some("2026-12-28"),
            &[],
        );
        assert_eq!(tuesday[0].date.as_deref(), Some("2026-12-29"));

        assert_eq!(
            add_removed_lessons_from_permanent(&actual, &[], None, &[]),
            actual
        );
    }

    #[test]
    fn add_removed_lessons_from_permanent_skips_days_off() {
        let lesson = |day, hour, subject: &str| Lesson {
            day,
            day_name: s("x"),
            date: None,
            hour,
            subject: s(subject),
            teacher: s("Vzorek"),
            room: None,
            group: None,
            theme: None,
            kind: s("atom"),
            changed: false,
            change_info: None,
        };
        let permanent = vec![
            lesson(1, 1, "Matematika"),
            lesson(2, 1, "Fyzika"),
            lesson(2, 2, "Chemie"),
        ];
        // Wednesday is "ředitelské volno": no lessons that day, Tuesday's maths really was cancelled.
        let off = [DayOff {
            day: 2,
            date: Some(s("2026-09-09")),
            name: s("ředitelské volno"),
        }];
        let result = add_removed_lessons_from_permanent(&[], &permanent, Some("2026-09-07"), &off);
        assert_eq!(
            result
                .iter()
                .map(|l| (l.day, l.subject.as_str(), l.kind.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "Matematika", "removed")]
        );
        assert_eq!(
            add_removed_lessons_from_permanent(&[], &permanent, None, &[]).len(),
            3
        );
    }
}

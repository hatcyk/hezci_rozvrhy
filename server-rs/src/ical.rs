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

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Prague;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

use crate::bakalari_parser::{add_days_iso, matches_group_filters, monday_of, DayOff, Lesson};
use crate::lesson_times::{lesson_time_by_hour, LessonTime};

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
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimetableSnapshot {
    #[serde(default)]
    pub data: Vec<Lesson>,
    #[serde(default)]
    pub week_start: Option<String>,
    #[serde(default)]
    pub days_off: Vec<DayOff>,
    #[serde(default)]
    pub last_update: Option<String>,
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

/// Precomposed Latin letters (U+00C0..U+017F) as "<char><base>" tokens. Used to
/// emulate the NFD decomposition that `slug` and the collation rely on.
const PRECOMPOSED: &str = "ÀA ÁA ÂA ÃA ÄA ÅA ÇC ÈE ÉE ÊE ËE ÌI ÍI ÎI ÏI ÑN ÒO ÓO ÔO ÕO ÖO ÙU ÚU ÛU ÜU ÝY \
    àa áa âa ãa äa åa çc èe ée êe ëe ìi íi îi ïi ñn òo óo ôo õo öo ùu úu ûu üu ýy ÿy \
    ĀA āa ĂA ăa ĄA ąa ĆC ćc ĈC ĉc ĊC ċc ČC čc ĎD ďd ĒE ēe ĔE ĕe ĖE ėe ĘE ęe ĚE ěe \
    ĜG ĝg ĞG ğg ĠG ġg ĢG ģg ĤH ĥh ĨI ĩi ĪI īi ĬI ĭi ĮI įi İI ĴJ ĵj ĶK ķk ĹL ĺl ĻL ļl \
    ĽL ľl ŃN ńn ŅN ņn ŇN ňn ŌO ōo ŎO ŏo ŐO őo ŔR ŕr ŖR ŗr ŘR řr ŚS śs ŜS ŝs ŞS şs \
    ŠS šs ŢT ţt ŤT ťt ŨU ũu ŪU ūu ŬU ŭu ŮU ůu ŰU űu ŲU ųu ŴW ŵw ŶY ŷy ŸY ŹZ źz ŻZ żz ŽZ žz";

static BASE_LETTERS: Lazy<HashMap<char, char>> = Lazy::new(|| {
    PRECOMPOSED
        .split_whitespace()
        .filter_map(|token| {
            let mut chars = token.chars();
            let precomposed = chars.next()?;
            let base = chars.next()?;
            Some((precomposed, base))
        })
        .collect()
});

/// Base ASCII letter of a precomposed Latin letter, if any.
fn base_letter(ch: char) -> Option<char> {
    BASE_LETTERS.get(&ch).copied()
}

/// Slug of a value for UIDs: NFD without combining marks, then every run of
/// characters outside [A-Za-z0-9.] becomes "_". Empty results become "all".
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

/// Approximation of `localeCompare` for group names: letters ignoring case and
/// accents first, then accents (unaccented first), then case (lower first).
fn locale_compare(a: &str, b: &str) -> Ordering {
    let keys = |s: &str| {
        let mut primary: Vec<(u8, char)> = Vec::new();
        let mut accents: Vec<bool> = Vec::new();
        let mut uppers: Vec<bool> = Vec::new();
        for ch in s.chars() {
            let base = base_letter(ch);
            let accented = base.is_some();
            let letter = base.unwrap_or(ch);
            let lower = letter.to_lowercase().next().unwrap_or(letter);
            let class = if lower.is_alphabetic() {
                2
            } else if lower.is_numeric() {
                1
            } else {
                0
            };
            primary.push((class, lower));
            accents.push(accented);
            uppers.push(letter.is_uppercase());
        }
        (primary, accents, uppers)
    };
    let (pa, aa, ua) = keys(a);
    let (pb, ab, ub) = keys(b);
    pa.cmp(&pb).then(aa.cmp(&ab)).then(ua.cmp(&ub))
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

/// `Date.parse` of a stored `lastUpdate`: RFC 3339 or a bare date (UTC midnight).
fn parse_last_update(value: Option<&str>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt.with_timezone(&Utc));
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    let midnight = date.and_hms_opt(0, 0, 0)?;
    Some(Utc.from_utc_datetime(&midnight))
}

/// Last day of the current school half-year. SEMESTER_END (`configured`) wins
/// when valid and still ahead; otherwise 31 January (1st half, §2 vyhláška
/// 16/2005 Sb.) or 30 June (2nd half) by today's Prague date. In July and
/// August the coming first half is assumed.
pub fn semester_end(now: DateTime<Utc>, configured: Option<&str>) -> NaiveDate {
    let today = prague_today(now);
    if let Some(date) = configured.map(str::trim).and_then(parse_iso_strict)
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
        let stamp = utc_stamp(parse_last_update(snapshot.last_update.as_deref()).unwrap_or(now));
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
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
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
    let normalized = value.unwrap_or("true").trim().to_lowercase();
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

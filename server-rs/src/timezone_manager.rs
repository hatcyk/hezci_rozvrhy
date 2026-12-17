//! Port of `backend/timezone-manager.js`: Prague timezone handling with DST support.
//!
//! Every function takes the instant explicitly (the Node code defaults to `new Date()`);
//! callers pass `clock.now()` from `ports::Clock`.

use chrono::{DateTime, Datelike, Offset, Timelike, Utc};
use chrono_tz::Europe::Prague;
use chrono_tz::Tz;
use serde::Serialize;

/// Prague IANA timezone name.
pub const PRAGUE_TIMEZONE: &str = "Europe/Prague";

/// Default pattern of `format_prague_time` (date-fns style).
pub const DEFAULT_PATTERN: &str = "yyyy-MM-dd HH:mm:ss";

/// Prague wall-clock time of the instant, as a zoned `DateTime`.
///
/// Unlike the JS "wall clock" Date, the value is a real instant in the Prague zone:
/// its fields (`hour()`, `minute()`, ...) are the Prague wall-clock fields.
pub fn get_prague_time(instant: DateTime<Utc>) -> DateTime<Tz> {
    instant.with_timezone(&Prague)
}

/// Offset of Europe/Prague from UTC at the given instant, in hours (1 in winter, 2 in summer).
pub fn get_prague_utc_offset_hours(instant: DateTime<Utc>) -> f64 {
    f64::from(offset_seconds(instant)) / 3600.0
}

/// Prague wall-clock time of the instant formatted with a date-fns-like pattern.
///
/// Supported tokens: `y` (year), `M` (month), `d` (day), `H` (hour 0-23), `m` (minute),
/// `s` (second), `i` (ISO weekday 1-7, Monday = 1) and `xxx` (offset `+01:00`).
/// A run of letters is one token, its length gives the padding (`HH` = 2 digits, `H` = unpadded).
/// Non-letters are copied; other letters are copied as-is (date-fns would throw).
pub fn format_prague_time(instant: DateTime<Utc>, pattern: &str) -> String {
    let local = get_prague_time(instant);
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(letter) = chars.next() {
        if !letter.is_ascii_alphabetic() {
            out.push(letter);
            continue;
        }
        let mut run = 1;
        while chars.peek() == Some(&letter) {
            chars.next();
            run += 1;
        }
        out.push_str(&format_token(&local, letter, run));
    }
    out
}

/// Time information for the instant (the Node `getPragueTimeInfo` result object).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PragueTimeInfo {
    /// Prague wall-clock time as a zoned `DateTime`. Serialized as `toISOString()` of the
    /// instant (`2026-11-04T09:00:00.000Z`), what Node's zoned `Date` gives on a server in
    /// Europe/Prague.
    #[serde(serialize_with = "serialize_js_iso")]
    pub time: DateTime<Tz>,
    /// `yyyy-MM-dd HH:mm:ss`.
    pub formatted: String,
    /// `HH:mm:ss`.
    pub formatted_time: String,
    /// `yyyy-MM-dd`.
    pub formatted_date: String,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    /// 0 = Sunday, 1 = Monday, ..., 6 = Saturday.
    pub day_of_week: u32,
    /// 0 = Monday, 4 = Friday, -1 = weekend.
    pub day_index: i32,
    pub time_in_minutes: u32,
    pub timezone: String,
    /// UTC offset in hours (1 or 2); serialized like a JS number (`2`, not `2.0`).
    #[serde(serialize_with = "serialize_js_number")]
    pub utc_offset: f64,
    /// Serialized as `isDST`, the key of the Node object.
    #[serde(rename = "isDST")]
    pub is_dst: bool,
}

/// `Date.prototype.toISOString()` of the instant: UTC, milliseconds, `Z`.
fn serialize_js_iso<S: serde::Serializer>(value: &DateTime<Tz>, serializer: S) -> Result<S::Ok, S::Error> {
    let text = value.with_timezone(&Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    serializer.serialize_str(&text)
}

/// A float as `JSON.stringify` writes a JS number: whole values without a fraction.
fn serialize_js_number<S: serde::Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    // Whole numbers below 2^53 are exactly representable as i64.
    const MAX_SAFE: f64 = 9_007_199_254_740_992.0;
    if value.fract() == 0.0 && value.abs() < MAX_SAFE {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

/// Comprehensive Prague time information for the instant.
pub fn get_prague_time_info(instant: DateTime<Utc>) -> PragueTimeInfo {
    let local = get_prague_time(instant);
    let offset_secs = offset_seconds(instant);

    // Prague is UTC+1 in winter (CET) and UTC+2 in summer (CEST).
    let is_dst = offset_secs == 2 * 3600;
    let day_of_week = local.weekday().num_days_from_sunday();
    let day_index = match day_of_week {
        0 | 6 => -1,
        d => d as i32 - 1,
    };
    let hour = local.hour();
    let minute = local.minute();

    PragueTimeInfo {
        time: local,
        formatted: format_prague_time(instant, DEFAULT_PATTERN),
        formatted_time: format_prague_time(instant, "HH:mm:ss"),
        formatted_date: format_prague_time(instant, "yyyy-MM-dd"),
        hour,
        minute,
        second: local.second(),
        day_of_week,
        day_index,
        time_in_minutes: hour * 60 + minute,
        timezone: PRAGUE_TIMEZONE.to_string(),
        utc_offset: f64::from(offset_secs) / 3600.0,
        is_dst,
    }
}

/// True if the instant is Saturday or Sunday in Prague.
pub fn is_weekend(instant: DateTime<Utc>) -> bool {
    get_prague_time_info(instant).day_index == -1
}

/// UTC offset of Prague at the instant, in seconds.
fn offset_seconds(instant: DateTime<Utc>) -> i32 {
    get_prague_time(instant).offset().fix().local_minus_utc()
}

fn format_token(local: &DateTime<Tz>, letter: char, run: usize) -> String {
    match letter {
        'y' if run == 2 => numeric(local.year().unsigned_abs() % 100, 2),
        'y' => numeric(local.year().unsigned_abs(), run),
        'M' => numeric(local.month(), run),
        'd' => numeric(local.day(), run),
        'H' => numeric(local.hour(), run),
        'm' => numeric(local.minute(), run),
        's' => numeric(local.second(), run),
        'i' => numeric(local.weekday().number_from_monday(), run),
        'x' if run == 3 => offset_text(local.offset().fix().local_minus_utc()),
        _ => letter.to_string().repeat(run),
    }
}

/// Zero-padded to `width` digits (width 1 = unpadded).
fn numeric(value: u32, width: usize) -> String {
    format!("{value:0width$}")
}

/// `+HH:mm` / `-HH:mm`.
fn offset_text(offset_secs: i32) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    format!("{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
    }

    #[test]
    fn summer_time_info() {
        // 2026-07-01 is a Wednesday, CEST (UTC+2).
        let info = get_prague_time_info(utc(2026, 7, 1, 10, 0, 0));
        assert_eq!(info.formatted, "2026-07-01 12:00:00");
        assert_eq!(info.formatted_time, "12:00:00");
        assert_eq!(info.formatted_date, "2026-07-01");
        assert_eq!((info.hour, info.minute, info.second), (12, 0, 0));
        assert_eq!(info.time_in_minutes, 720);
        assert_eq!(info.day_of_week, 3);
        assert_eq!(info.day_index, 2);
        assert_eq!(info.utc_offset, 2.0);
        assert!(info.is_dst);
        assert_eq!(info.timezone, "Europe/Prague");
        assert!(!is_weekend(utc(2026, 7, 1, 10, 0, 0)));
    }

    #[test]
    fn winter_time_info() {
        // 2026-01-15 is a Thursday, CET (UTC+1).
        let info = get_prague_time_info(utc(2026, 1, 15, 10, 0, 0));
        assert_eq!(info.formatted, "2026-01-15 11:00:00");
        assert_eq!(info.hour, 11);
        assert_eq!(info.day_of_week, 4);
        assert_eq!(info.day_index, 3);
        assert_eq!(info.utc_offset, 1.0);
        assert!(!info.is_dst);
        assert!((get_prague_utc_offset_hours(utc(2026, 1, 15, 10, 0, 0)) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn spring_dst_switch_2026_03_29() {
        // Switch at 01:00 UTC (02:00 CET -> 03:00 CEST).
        let before = utc(2026, 3, 29, 0, 59, 59);
        let after = utc(2026, 3, 29, 1, 0, 0);
        assert_eq!(get_prague_utc_offset_hours(before), 1.0);
        assert_eq!(get_prague_utc_offset_hours(after), 2.0);
        assert_eq!(format_prague_time(before, DEFAULT_PATTERN), "2026-03-29 01:59:59");
        assert_eq!(format_prague_time(after, DEFAULT_PATTERN), "2026-03-29 03:00:00");
        assert!(!get_prague_time_info(before).is_dst);
        assert!(get_prague_time_info(after).is_dst);
    }

    #[test]
    fn autumn_dst_switch_2026_10_25() {
        // Switch at 01:00 UTC (03:00 CEST -> 02:00 CET).
        let before = utc(2026, 10, 25, 0, 59, 59);
        let after = utc(2026, 10, 25, 1, 0, 0);
        assert_eq!(get_prague_utc_offset_hours(before), 2.0);
        assert_eq!(get_prague_utc_offset_hours(after), 1.0);
        assert_eq!(format_prague_time(before, DEFAULT_PATTERN), "2026-10-25 02:59:59");
        assert_eq!(format_prague_time(after, DEFAULT_PATTERN), "2026-10-25 02:00:00");
        assert!(get_prague_time_info(before).is_dst);
        assert!(!get_prague_time_info(after).is_dst);
    }

    #[test]
    fn format_patterns() {
        let at = utc(2026, 7, 1, 10, 5, 9);
        assert_eq!(format_prague_time(at, "H m s i"), "12 5 9 3");
        assert_eq!(format_prague_time(at, "yyyy-MM-dd HH:mm"), "2026-07-01 12:05");
        assert_eq!(format_prague_time(at, "d.M.yy"), "1.7.26");
        assert_eq!(format_prague_time(at, "xxx"), "+02:00");
        assert_eq!(format_prague_time(utc(2026, 1, 15, 10, 0, 0), "xxx"), "+01:00");
    }

    #[test]
    fn weekend_detection() {
        // 2026-12-19 is a Saturday, 2026-12-17 a Thursday.
        assert!(is_weekend(utc(2026, 12, 19, 12, 0, 0)));
        assert_eq!(get_prague_time_info(utc(2026, 12, 19, 12, 0, 0)).day_index, -1);
        assert!(!is_weekend(utc(2026, 12, 17, 12, 0, 0)));
    }

    #[test]
    fn weekday_is_taken_in_prague_not_utc() {
        // Sunday 23:30 UTC is already Monday 00:30 in Prague.
        let info = get_prague_time_info(utc(2026, 11, 8, 23, 30, 0));
        assert_eq!(info.day_index, 0);
        assert_eq!(info.formatted_date, "2026-11-09");
        // Saturday 10:00 UTC is a weekend day in Prague.
        assert!(is_weekend(utc(2026, 11, 7, 10, 0, 0)));
    }

    #[test]
    fn time_info_json_uses_node_keys_and_number_format() {
        let summer = serde_json::to_string(&get_prague_time_info(utc(2026, 7, 1, 10, 0, 0))).unwrap();
        assert!(summer.contains(r#""utcOffset":2,"isDST":true"#), "{summer}");
        assert!(!summer.contains("isDst"), "{summer}");
        let winter = serde_json::to_string(&get_prague_time_info(utc(2026, 1, 15, 10, 0, 0))).unwrap();
        assert!(winter.contains(r#""utcOffset":1,"isDST":false"#), "{winter}");
        // a fractional offset keeps its fraction (JSON.stringify(1.5) is "1.5")
        let fractional = serde_json::to_value(JsNumber(1.5)).unwrap();
        assert_eq!(fractional.to_string(), "1.5");
        assert_eq!(serde_json::to_value(JsNumber(-2.0)).unwrap().to_string(), "-2");
    }

    #[derive(Serialize)]
    struct JsNumber(#[serde(serialize_with = "serialize_js_number")] f64);

    #[test]
    fn zoned_time_fields() {
        let local = get_prague_time(utc(2026, 7, 1, 10, 0, 0));
        assert_eq!(local.hour(), 12);
        assert_eq!(local.offset().fix().local_minus_utc(), 7200);
    }
}

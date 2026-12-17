//! `Date.parse` of V8 (Node): port of V8's `DateParser` (src/date/dateparser*.{h,cc}) and of the date
//! arithmetic of `ParseDateTimeString` (MakeDay, MakeTime, TimeClip).
use crate::js_compat::is_js_whitespace;
use chrono::{DateTime, LocalResult, TimeDelta, TimeZone};
use chrono_tz::Europe::Prague;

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

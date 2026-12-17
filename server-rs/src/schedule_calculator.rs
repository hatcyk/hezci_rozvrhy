//! Port of `backend/schedule-calculator.js`: notification windows of the lesson reminders.
//!
//! Times are minutes since midnight in Europe/Prague local time. The current time is passed
//! in by the caller (this module never reads a clock); configuration comes from `Config`.
use crate::config::Config;
use serde::{Deserialize, Serialize};

const DEFAULT_MINUTES_BEFORE: i64 = 5;
const DEFAULT_WINDOW_START_MINUTES: i64 = 6;
const DEFAULT_WINDOW_END_MINUTES: i64 = 1;

/// One entry of the bell schedule (`lessonTimes` in `backend/lesson-times.js`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LessonTime {
    pub hour: i64,
    /// `[hours, minutes]` in Prague local time.
    pub start: [i64; 2],
    pub label: String,
}

/// Notification settings (minutes relative to the lesson start).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationConfig {
    /// Target notification time (minutes before the lesson starts).
    pub minutes_before: i64,
    /// Window start (how early can we send? minutes before the lesson).
    pub window_start_minutes: i64,
    /// Window end (how late can we send? minutes before the lesson).
    pub window_end_minutes: i64,
    /// Feature flag (`LESSON_REMINDER_ENABLED`).
    pub enabled: bool,
    /// `LESSON_REMINDER_DEBUG === "true"`.
    pub debug: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowStatus {
    TooEarly,
    TooLate,
    InWindow,
}

/// Window information of one lesson.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LessonWindow {
    pub hour: i64,
    pub label: String,
    pub lesson_start: i64,
    pub lesson_start_formatted: String,
    pub window_start: i64,
    pub window_end: i64,
    pub target_time: i64,
    pub window_start_formatted: String,
    pub window_end_formatted: String,
    pub target_time_formatted: String,
    pub in_window: bool,
    pub status: WindowStatus,
    pub minutes_until_lesson: i64,
}

/// Detailed status for debugging (`routes/debug.js`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleStatus {
    pub current_time: String,
    pub current_time_in_minutes: i64,
    pub config: NotificationConfig,
    pub total_lessons: usize,
    pub windows: Vec<LessonWindow>,
    pub lessons_in_window: Vec<LessonWindow>,
    pub lessons_to_notify_count: usize,
    pub next_lesson: Option<LessonWindow>,
}

/// `parseInt(raw, 10)` as JS does it: leading whitespace skipped, optional sign,
/// then the longest run of digits; anything else after the digits is ignored.
/// Huge values saturate at `i64::MAX`.
fn parse_js_int(raw: &str) -> Option<i64> {
    let s = raw.trim_start();
    let (sign, rest) = match s.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, s.strip_prefix('+').unwrap_or(s)),
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let magnitude = rest.as_bytes()[..digits]
        .iter()
        .fold(0i64, |acc, d| acc.saturating_mul(10).saturating_add(i64::from(d - b'0')));
    Some(sign * magnitude)
}

/// Non-negative integer from an environment variable. An empty, unparsable or negative
/// value gives `fallback`; a deliberate `0` is kept (e.g. "send until the lesson starts").
pub fn int_from_env(config: &Config, name: &str, fallback: i64) -> i64 {
    let Some(raw) = config.var(name) else {
        return fallback;
    };
    if raw.trim().is_empty() {
        return fallback;
    }
    match parse_js_int(raw) {
        Some(value) if value >= 0 => value,
        _ => fallback,
    }
}

/// Feature flag from an environment variable; anything but an explicit "off" value
/// (`false`, `0`, `off`, `no`) keeps it on.
fn flag_from_env(config: &Config, name: &str, fallback: bool) -> bool {
    let Some(raw) = config.var(name) else {
        return fallback;
    };
    let value = raw.trim();
    if value.is_empty() {
        return fallback;
    }
    !matches!(value.to_lowercase().as_str(), "false" | "0" | "off" | "no")
}

/// Notification configuration from the environment, or the defaults.
pub fn get_notification_config(config: &Config) -> NotificationConfig {
    NotificationConfig {
        minutes_before: int_from_env(config, "LESSON_REMINDER_MINUTES_BEFORE", DEFAULT_MINUTES_BEFORE),
        window_start_minutes: int_from_env(config, "LESSON_REMINDER_WINDOW_START", DEFAULT_WINDOW_START_MINUTES),
        window_end_minutes: int_from_env(config, "LESSON_REMINDER_WINDOW_END", DEFAULT_WINDOW_END_MINUTES),
        enabled: flag_from_env(config, "LESSON_REMINDER_ENABLED", true),
        debug: config.var("LESSON_REMINDER_DEBUG") == Some("true"),
    }
}

/// Minutes since midnight as `HH:MM`. Negative values keep the JS output
/// (`Math.floor` for hours, truncating `%` for minutes, sign kept by padding).
pub fn format_minutes_to_time(minutes: i64) -> String {
    let hours = minutes.div_euclid(60);
    let mins = minutes % 60;
    format!("{hours:02}:{mins:02}")
}

fn calculate_lesson_window(lesson: &LessonTime, current: i64, config: &NotificationConfig) -> LessonWindow {
    let [start_h, start_m] = lesson.start;
    let lesson_start = start_h * 60 + start_m;

    let window_start = lesson_start - config.window_start_minutes;
    let window_end = lesson_start - config.window_end_minutes;
    let target_time = lesson_start - config.minutes_before;

    let in_window = current >= window_start && current <= window_end;
    let minutes_until_lesson = lesson_start - current;

    let status = if current < window_start {
        WindowStatus::TooEarly
    } else if current > window_end {
        WindowStatus::TooLate
    } else {
        WindowStatus::InWindow
    };

    LessonWindow {
        hour: lesson.hour,
        label: lesson.label.clone(),
        lesson_start,
        lesson_start_formatted: format!("{start_h:02}:{start_m:02}"),
        window_start,
        window_end,
        target_time,
        window_start_formatted: format_minutes_to_time(window_start),
        window_end_formatted: format_minutes_to_time(window_end),
        target_time_formatted: format_minutes_to_time(target_time),
        in_window,
        status,
        minutes_until_lesson,
    }
}

/// Notification windows of all lessons. `custom` overrides the environment configuration.
pub fn calculate_notification_windows(
    config: &Config,
    current_time_in_minutes: i64,
    lesson_times: &[LessonTime],
    custom: Option<&NotificationConfig>,
) -> Vec<LessonWindow> {
    let resolved = custom.copied().unwrap_or_else(|| get_notification_config(config));
    lesson_times
        .iter()
        .map(|lesson| calculate_lesson_window(lesson, current_time_in_minutes, &resolved))
        .collect()
}

/// The windows that contain the current time.
pub fn find_lessons_to_notify(windows: &[LessonWindow]) -> Vec<LessonWindow> {
    windows.iter().filter(|w| w.in_window).cloned().collect()
}

/// Detailed status for debugging.
pub fn get_schedule_status(
    config: &Config,
    current_time_in_minutes: i64,
    lesson_times: &[LessonTime],
    custom: Option<&NotificationConfig>,
) -> ScheduleStatus {
    let resolved = custom.copied().unwrap_or_else(|| get_notification_config(config));
    let windows = calculate_notification_windows(config, current_time_in_minutes, lesson_times, Some(&resolved));
    let to_notify = find_lessons_to_notify(&windows);
    let next_lesson = windows.iter().find(|w| w.minutes_until_lesson > 0).cloned();

    ScheduleStatus {
        current_time: format_minutes_to_time(current_time_in_minutes),
        current_time_in_minutes,
        config: resolved,
        total_lessons: lesson_times.len(),
        lessons_to_notify_count: to_notify.len(),
        lessons_in_window: to_notify,
        windows,
        next_lesson,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// `lessonTimes` of backend/lesson-times.js.
    fn bell_schedule() -> Vec<LessonTime> {
        let rows: [(i64, i64, i64, &str); 13] = [
            (0, 7, 10, "7:10-7:55"),
            (1, 8, 0, "8:00-8:45"),
            (2, 8, 50, "8:50-9:35"),
            (3, 9, 45, "9:45-10:30"),
            (4, 10, 50, "10:50-11:35"),
            (5, 11, 40, "11:40-12:25"),
            (6, 12, 35, "12:35-13:20"),
            (7, 13, 25, "13:25-14:10"),
            (8, 14, 20, "14:20-15:05"),
            (9, 15, 10, "15:10-15:55"),
            (10, 16, 0, "16:00-16:45"),
            (11, 16, 50, "16:50-17:35"),
            (12, 17, 40, "17:40-18:25"),
        ];
        rows.iter()
            .map(|&(hour, h, m, label)| LessonTime { hour, start: [h, m], label: label.to_string() })
            .collect()
    }

    fn cfg() -> NotificationConfig {
        NotificationConfig { minutes_before: 5, window_start_minutes: 6, window_end_minutes: 1, enabled: true, debug: false }
    }

    fn at(h: i64, m: i64) -> i64 {
        h * 60 + m
    }

    fn to_notify(h: i64, m: i64) -> Vec<i64> {
        let config = Config::from_map(HashMap::new());
        let windows = calculate_notification_windows(&config, at(h, m), &bell_schedule(), Some(&cfg()));
        find_lessons_to_notify(&windows).iter().map(|w| w.hour).collect()
    }

    fn env(pairs: &[(&str, &str)]) -> Config {
        Config::from_map(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    #[test]
    fn window_of_first_lesson_is_7_54_to_7_59_inclusive() {
        assert_eq!(to_notify(7, 53), Vec::<i64>::new());
        assert_eq!(to_notify(7, 54), vec![1]);
        assert_eq!(to_notify(7, 59), vec![1]);
        assert_eq!(to_notify(8, 0), Vec::<i64>::new());
    }

    #[test]
    fn windows_do_not_overlap_each_minute_fires_at_most_one_lesson() {
        let config = Config::from_map(HashMap::new());
        let schedule = bell_schedule();
        for m in 0..24 * 60 {
            let windows = calculate_notification_windows(&config, m, &schedule, Some(&cfg()));
            assert!(find_lessons_to_notify(&windows).len() <= 1, "minute {m}");
        }
    }

    #[test]
    fn env_zero_is_a_valid_value_and_garbage_gives_the_default() {
        let config = env(&[
            ("LESSON_REMINDER_WINDOW_END", "0"),
            ("LESSON_REMINDER_MINUTES_BEFORE", "0"),
            ("LESSON_REMINDER_WINDOW_START", "abc"),
        ]);
        let cfg = get_notification_config(&config);
        assert_eq!(cfg.window_end_minutes, 0);
        assert_eq!(cfg.minutes_before, 0);
        assert_eq!(cfg.window_start_minutes, 6);
    }

    #[test]
    fn int_from_env_rejects_negative_and_blank_values() {
        assert_eq!(int_from_env(&env(&[("X_TEST_INT", "-3")]), "X_TEST_INT", 7), 7);
        assert_eq!(int_from_env(&env(&[("X_TEST_INT", " ")]), "X_TEST_INT", 7), 7);
        assert_eq!(int_from_env(&env(&[("X_TEST_INT", " 12 ")]), "X_TEST_INT", 7), 12);
        assert_eq!(int_from_env(&env(&[("X_TEST_INT", "42abc")]), "X_TEST_INT", 7), 42);
        assert_eq!(int_from_env(&env(&[]), "X_TEST_INT", 7), 7);
    }

    #[test]
    fn enabled_flag_is_on_unless_explicitly_off() {
        assert!(get_notification_config(&env(&[])).enabled);
        for off in ["false", "FALSE", "0", "off", "no"] {
            let config = env(&[("LESSON_REMINDER_ENABLED", off)]);
            assert!(!get_notification_config(&config).enabled, "{off}");
        }
        assert!(get_notification_config(&env(&[("LESSON_REMINDER_ENABLED", "yes")])).enabled);
    }

    #[test]
    fn debug_flag_needs_exact_true() {
        assert!(get_notification_config(&env(&[("LESSON_REMINDER_DEBUG", "true")])).debug);
        assert!(!get_notification_config(&env(&[("LESSON_REMINDER_DEBUG", "TRUE")])).debug);
    }

    #[test]
    fn status_of_a_lesson_before_its_window_is_too_early() {
        let config = Config::from_map(HashMap::new());
        let windows = calculate_notification_windows(&config, at(7, 0), &bell_schedule(), Some(&cfg()));
        assert_eq!(windows[1].status, WindowStatus::TooEarly);
        assert_eq!(windows[1].window_start_formatted, "07:54");
        assert_eq!(windows[1].target_time_formatted, "07:55");
        assert_eq!(windows[1].lesson_start_formatted, "08:00");
        assert_eq!(windows[1].minutes_until_lesson, 60);
        assert!(!windows[1].in_window);
    }

    #[test]
    fn format_minutes_to_time_pads_and_keeps_negative_sign_like_js() {
        assert_eq!(format_minutes_to_time(0), "00:00");
        assert_eq!(format_minutes_to_time(at(7, 5)), "07:05");
        assert_eq!(format_minutes_to_time(at(23, 59)), "23:59");
        assert_eq!(format_minutes_to_time(-1), "-1:-1");
    }

    #[test]
    fn schedule_status_reports_next_lesson_and_counts() {
        let config = Config::from_map(HashMap::new());
        let status = get_schedule_status(&config, at(7, 56), &bell_schedule(), Some(&cfg()));
        assert_eq!(status.current_time, "07:56");
        assert_eq!(status.total_lessons, 13);
        assert_eq!(status.lessons_to_notify_count, 1);
        assert_eq!(status.lessons_in_window[0].hour, 1);
        let next = status.next_lesson.expect("a lesson is still ahead");
        assert_eq!(next.hour, 1);
        assert_eq!(status.config, cfg());
    }

    #[test]
    fn schedule_status_without_lessons_ahead_has_no_next_lesson() {
        let config = Config::from_map(HashMap::new());
        let status = get_schedule_status(&config, at(23, 0), &bell_schedule(), Some(&cfg()));
        assert!(status.next_lesson.is_none());
        assert_eq!(status.lessons_to_notify_count, 0);
    }

    #[test]
    fn environment_config_is_used_when_no_custom_config_is_given() {
        let config = env(&[("LESSON_REMINDER_WINDOW_END", "0")]);
        let windows = calculate_notification_windows(&config, at(7, 59), &bell_schedule(), None);
        assert!(windows[1].in_window, "window end 0 keeps the window open until the lesson starts");
        assert_eq!(windows[1].status, WindowStatus::InWindow);
    }
}

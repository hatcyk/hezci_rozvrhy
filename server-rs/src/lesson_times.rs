//! Bell schedule of the school (hour number -> start / end, Prague local time).
//! Port of `backend/lesson-times.js`. Same table as `public/js/constants.js`.
//! Shared by the lesson reminders and the iCal export so both use one source on the server.

use serde::Serialize;

/// One lesson slot. `start` and `end` are `[hour, minute]` in Prague local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LessonTime {
    pub hour: u32,
    pub start: [u32; 2],
    pub end: [u32; 2],
    pub label: &'static str,
}

/// The whole bell schedule, ordered by hour.
pub const LESSON_TIMES: &[LessonTime] = &[
    LessonTime { hour: 0, start: [7, 10], end: [7, 55], label: "7:10-7:55" },
    LessonTime { hour: 1, start: [8, 0], end: [8, 45], label: "8:00-8:45" },
    LessonTime { hour: 2, start: [8, 50], end: [9, 35], label: "8:50-9:35" },
    LessonTime { hour: 3, start: [9, 45], end: [10, 30], label: "9:45-10:30" },
    LessonTime { hour: 4, start: [10, 50], end: [11, 35], label: "10:50-11:35" },
    LessonTime { hour: 5, start: [11, 40], end: [12, 25], label: "11:40-12:25" },
    LessonTime { hour: 6, start: [12, 35], end: [13, 20], label: "12:35-13:20" },
    LessonTime { hour: 7, start: [13, 25], end: [14, 10], label: "13:25-14:10" },
    LessonTime { hour: 8, start: [14, 20], end: [15, 5], label: "14:20-15:05" },
    LessonTime { hour: 9, start: [15, 10], end: [15, 55], label: "15:10-15:55" },
    LessonTime { hour: 10, start: [16, 0], end: [16, 45], label: "16:00-16:45" },
    LessonTime { hour: 11, start: [16, 50], end: [17, 35], label: "16:50-17:35" },
    LessonTime { hour: 12, start: [17, 40], end: [18, 25], label: "17:40-18:25" },
];

/// Lookup by hour number (JS `lessonTimeByHour.get(hour)`).
pub fn lesson_time_by_hour(hour: u32) -> Option<&'static LessonTime> {
    LESSON_TIMES.iter().find(|t| t.hour == hour)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_has_thirteen_consecutive_hours() {
        assert_eq!(LESSON_TIMES.len(), 13);
        for (i, t) in LESSON_TIMES.iter().enumerate() {
            assert_eq!(t.hour as usize, i);
        }
    }

    #[test]
    fn label_matches_start_and_end() {
        for t in LESSON_TIMES {
            let expected = format!(
                "{}:{:02}-{}:{:02}",
                t.start[0], t.start[1], t.end[0], t.end[1]
            );
            assert_eq!(t.label, expected);
        }
    }

    #[test]
    fn lookup_by_hour() {
        assert_eq!(lesson_time_by_hour(0).map(|t| t.label), Some("7:10-7:55"));
        assert_eq!(lesson_time_by_hour(12).map(|t| t.label), Some("17:40-18:25"));
        assert!(lesson_time_by_hour(13).is_none());
    }

    #[test]
    fn serializes_with_camel_case_keys() {
        let v = serde_json::to_value(LESSON_TIMES[1]).expect("serialize");
        assert_eq!(v["hour"], 1);
        assert_eq!(v["start"], serde_json::json!([8, 0]));
        assert_eq!(v["label"], "8:00-8:45");
    }
}

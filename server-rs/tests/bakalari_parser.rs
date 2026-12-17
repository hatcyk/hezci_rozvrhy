//! Integration tests of `bakalari_parser` against the behaviour of the Node original
//! (`backend/bakalari-parser.js`). The expected values of the table and `parse_*`
//! tests below were produced by running the JS functions on the same input.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use lepsi_rozvrh_server::bakalari_parser::{
    ChangeInfo, DAY_NAMES, DayOff, Lesson, PageFormat, TimetablePage, abbreviate_teacher_name,
    add_days_iso, add_removed_lessons_from_permanent, day_off_indexes, infer_iso_date,
    matches_group_filters, monday_of, normalize_group, parse_timetable_html,
    parse_timetable_page, standardize_group_name,
};
use pretty_assertions::assert_eq;
use serde_json::{Value, json};

fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("test")
        .join("fixtures")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn at(iso: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(iso)
        .unwrap_or_else(|e| panic!("bad test date {iso}: {e}"))
        .with_timezone(&Utc)
}

/// Fixture page shows the week of Monday 7.9.2026; downloaded on Tuesday 8.9.2026.
fn fetched_at() -> DateTime<Utc> {
    at("2026-09-08T10:00:00Z")
}

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("bad expected json: {e}"))
}

/// Parse `html` and compare the serialized page with the JSON produced by the Node parser.
fn check_page(html: &str, now: &str, expected: &str) {
    let page = parse_timetable_page(html, at(now));
    let actual = serde_json::to_value(&page).expect("serialize page");
    assert_eq!(actual, parse_json(expected));
    // parse_timetable_html is just the lessons of the page
    let lessons = parse_timetable_html(html, at(now));
    assert_eq!(lessons, page.lessons);
}

fn lessons_from(json: &str) -> Vec<Lesson> {
    serde_json::from_str(json).unwrap_or_else(|e| panic!("bad lesson json: {e}"))
}

fn check_add_removed(
    actual: &str,
    permanent: &str,
    week_start: Option<&str>,
    days_off: &str,
    expected: &str,
) {
    let days_off: Vec<DayOff> =
        serde_json::from_str(days_off).unwrap_or_else(|e| panic!("bad days off json: {e}"));
    let result = add_removed_lessons_from_permanent(
        &lessons_from(actual),
        &lessons_from(permanent),
        week_start,
        &days_off,
    );
    assert_eq!(
        serde_json::to_value(&result).expect("serialize lessons"),
        parse_json(expected)
    );
}

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn lesson(day: i64, hour: i64, subject: &str, teacher: &str, group: Option<&str>, kind: &str) -> Lesson {
    Lesson {
        day,
        day_name: DAY_NAMES.get(day as usize).copied().unwrap_or("").to_string(),
        date: None,
        hour,
        subject: subject.to_string(),
        teacher: teacher.to_string(),
        room: None,
        group: group.map(str::to_string),
        theme: None,
        kind: kind.to_string(),
        changed: false,
        change_info: None,
    }
}

// ---------------------------------------------------------------------------
// Ports of test/bakalari-parser.test.js
// ---------------------------------------------------------------------------

#[test]
fn standardize_group_name_understands_2026_group_codes() {
    let s = |v: &str| standardize_group_name(Some(v));
    assert_eq!(s("sk1 - 1. skupina"), "1.sk");
    assert_eq!(s("sk2"), "2.sk");
    assert_eq!(s("ak1 - 1. skupina AK"), "1.ak");
    assert_eq!(s("tvk1 - Tělesná výchova - kluci"), "TVk1");
    assert_eq!(s("celá - celá třída"), "");
    assert_eq!(s("xtvd - TV dívky all"), "xtvd");
    assert_eq!(s("sem - volitelné semináře"), "sem");
    // already-normalized values are stable
    assert_eq!(s("1.ak"), "1.ak");
    assert_eq!(s("TVk1"), "TVk1");
}

#[test]
fn normalize_group_maps_class_and_teacher_room_references() {
    let n = normalize_group;
    assert_eq!(n(Some("sk1"), Some("sk1 - 1. skupina")).as_deref(), Some("1.sk"));
    assert_eq!(
        n(Some("tvk2"), Some("tvk2 - Tělesná výchova - kluci 2")).as_deref(),
        Some("TVk2")
    );
    assert_eq!(n(Some(""), Some("")), None, "whole class on a class page");
    assert_eq!(n(None, None), None);
    assert_eq!(
        n(Some("2.A sk1"), Some("2.A sk1 - 1. skupina")).as_deref(),
        Some("2.A 1.sk")
    );
    assert_eq!(
        n(Some("2.D"), Some("2.D celá - celá třída")).as_deref(),
        Some("2.D celá")
    );
    assert_eq!(
        n(None, Some("3.A celá - celá třída")).as_deref(),
        Some("3.A celá"),
        "tooltip fallback"
    );
    assert_eq!(n(Some("4.A tvk1"), None).as_deref(), Some("4.A TVk1"));
}

#[test]
fn parse_embedded_fixture_lessons() {
    let html = fixture("timetable-embedded.html");
    let lessons = parse_timetable_html(&html, fetched_at());

    // 21 atoms in the fixture (po + út) + 1 hour-level absence (čt); day-off (st) contributes nothing
    assert_eq!(lessons.len(), 22);
    let mut days: Vec<i64> = lessons.iter().map(|l| l.day).collect();
    days.sort();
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
    assert_eq!(first.date.as_deref(), Some("2026-09-07"));
    assert_eq!(first.room.as_deref(), Some("A104"));
    assert_eq!(first.group, None, "whole-class lesson has no group");
    assert_eq!(first.kind, "atom");

    // split hour keeps both groups in canonical form
    let mut split: Vec<Option<&str>> = mon
        .iter()
        .filter(|l| l.hour == 2)
        .map(|l| l.group.as_deref())
        .collect();
    split.sort();
    assert_eq!(split, vec![Some("1.sk"), Some("2.sk")]);

    // substitution / move carries changeInfo
    let changed = lessons
        .iter()
        .find(|l| l.changed && l.kind == "atom")
        .expect("a changed atom");
    assert!(!changed.change_info.as_ref().expect("changeInfo").raw.is_empty());

    // removed atoms: subject + abbreviated teacher parsed from removedinfo, no group
    let removed: Vec<&Lesson> = lessons.iter().filter(|l| l.kind == "removed").collect();
    assert!(removed.len() >= 2);
    assert_eq!(removed[0].subject, "MOD");
    assert_eq!(removed[0].teacher, "V. Vzorová");
    assert_eq!(removed[0].group, None);
    assert!(removed[0].changed);

    // special TV group and hour-level absence
    assert!(lessons.iter().any(|l| l.group.as_deref() == Some("xtvd") && l.day == 1));
    let absent = lessons.iter().find(|l| l.kind == "absent").expect("absent");
    assert_eq!(absent.day, 3);
    assert_eq!(absent.hour, 1);
    assert_eq!(absent.subject, "Exkurze");
    assert_eq!(absent.date.as_deref(), Some("2026-09-10"));

    // every lesson carries the date of its day
    for l in &lessons {
        let expected = match l.day {
            0 => "2026-09-07",
            1 => "2026-09-08",
            3 => "2026-09-10",
            other => panic!("unexpected day {other}"),
        };
        assert_eq!(l.date.as_deref(), Some(expected), "day {}", l.day);
    }
}

#[test]
fn parse_page_returns_week_start_hour_raster_and_day_off_flag() {
    let html = fixture("timetable-embedded.html");
    let page = parse_timetable_page(&html, fetched_at());
    assert_eq!(page.format, PageFormat::Embedded);
    assert_eq!(page.week_start.as_deref(), Some("2026-09-07"));
    assert!(!page.all_days_off, "only Wednesday is a day off");
    assert_eq!(page.hours, (0..=11).collect::<Vec<i64>>());
    assert_eq!(page.lessons.len(), 22);

    // the same page fetched at New Year's Eve 2026 would be read as September 2026 still (nearest year)
    assert_eq!(
        parse_timetable_page(&html, at("2026-12-31T12:00:00Z")).week_start.as_deref(),
        Some("2026-09-07")
    );
}

#[test]
fn parse_page_whole_week_off_empty_week_and_legacy() {
    let page = |days: Value| {
        format!(
            "<script>const timetableData = {};</script>",
            json!({"Hours": [{"Caption": "1", "BeginTime": "8:00"}], "Days": days})
        )
    };
    let holidays = parse_timetable_page(
        &page(json!([
            {"DayAbbrev": "po", "Date": "28.12.", "DayOff": true, "DayOffName": "vánoční prázdniny", "Hours": []},
            {"DayAbbrev": "út", "Date": "29.12.", "DayOff": true, "Hours": []},
        ])),
        at("2026-12-20T08:00:00Z"),
    );
    assert_eq!(holidays.lessons.len(), 0);
    assert!(holidays.all_days_off);
    assert_eq!(
        holidays.week_start.as_deref(),
        Some("2026-12-28"),
        "a week entirely off still has a week"
    );

    let empty = parse_timetable_page(&page(json!([])), Utc::now());
    assert!(!empty.all_days_off, "no days at all is not \"holidays\"");
    assert_eq!(empty.week_start, None);

    let legacy = parse_timetable_page(&fixture("timetable-sample.html"), Utc::now());
    assert_eq!(legacy.format, PageFormat::Legacy);
    assert_eq!(legacy.week_start, None, "pre-2026 markup has no dates");
    assert!(legacy.lessons.iter().all(|l| l.date.is_none()));
}

#[test]
fn infer_iso_date_picks_the_year_closest_to_the_download() {
    let f = |label: &str, now: &str| infer_iso_date(Some(label), at(&format!("{now}T12:00:00Z")));
    assert_eq!(f("7.9.", "2026-09-08").as_deref(), Some("2026-09-07"));
    assert_eq!(f("9.11.", "2026-11-06").as_deref(), Some("2026-11-09"));
    assert_eq!(f("4.1.", "2026-12-30").as_deref(), Some("2027-01-04"));
    assert_eq!(f("28.12.", "2027-01-02").as_deref(), Some("2026-12-28"));
    assert_eq!(f("31.12.", "2026-12-31").as_deref(), Some("2026-12-31"));
    assert_eq!(f("1.1.", "2026-12-31").as_deref(), Some("2027-01-01"));
    // tolerated spellings
    assert_eq!(f(" 7. 9. ", "2026-09-08").as_deref(), Some("2026-09-07"));
    assert_eq!(f("7.9", "2026-09-08").as_deref(), Some("2026-09-07"));
    assert_eq!(f("7.9.2025", "2026-09-08").as_deref(), Some("2025-09-07"));
    // 29.2. only exists in leap years: the nearest valid one is chosen
    assert_eq!(f("29.2.", "2027-03-01").as_deref(), Some("2028-02-29"));
    // garbage
    for bad in ["", "pondělí", "32.1.", "0.5.", "1.13.", "31.4.", "29.2.2027"] {
        assert_eq!(f(bad, "2026-09-08"), None, "input {bad:?}");
    }
    assert_eq!(infer_iso_date(None, fetched_at()), None, "null label");
}

#[test]
fn monday_of_and_add_days_iso_do_calendar_arithmetic() {
    assert_eq!(monday_of("2026-09-07").as_deref(), Some("2026-09-07"));
    assert_eq!(monday_of("2026-09-13").as_deref(), Some("2026-09-07"));
    assert_eq!(monday_of("2027-01-01").as_deref(), Some("2026-12-28"));
    assert_eq!(monday_of("2026-03-29").as_deref(), Some("2026-03-23"));
    assert_eq!(monday_of("2026-02-30"), None);
    assert_eq!(add_days_iso("2026-12-28", 4).as_deref(), Some("2027-01-01"));
    assert_eq!(add_days_iso("bad", 1), None);
}

#[test]
fn matches_group_filters_normalizes_both_sides() {
    assert!(matches_group_filters(Some("1. sk"), &[]), "no filters = everything");
    assert!(matches_group_filters(Some("1. sk"), &strs(&["all"])));
    assert!(matches_group_filters(None, &strs(&["2.sk"])), "no group = whole class");
    assert!(matches_group_filters(Some("celá třída"), &strs(&["2.sk"])));
    assert!(matches_group_filters(Some("1. sk"), &strs(&["1.sk"])));
    assert!(matches_group_filters(Some("1.sk"), &strs(&["skupina 1"])));
    assert!(!matches_group_filters(Some("1. sk"), &strs(&["2.sk"])));
    assert!(!matches_group_filters(Some("TVk1"), &strs(&["1.sk"])));
    assert!(matches_group_filters(Some("TVk1"), &strs(&["TVk1", "2.sk"])));
}

#[test]
fn standardize_group_name_numbered_and_special_groups() {
    let cases = [
        ("1. sk", "1.sk"), ("1.sk", "1.sk"), ("skupina 1", "1.sk"), ("2.skupina", "2.sk"), ("sk 3", "3.sk"),
        ("TVk1", "TVk1"), ("TVDi", "TVDi"), ("TVCh", "TVCh"),
        ("celá třída", ""), ("cela", ""), ("", ""), ("něco jiného", "něco jiného"),
    ];
    for (input, expected) in cases {
        assert_eq!(standardize_group_name(Some(input)), expected, "input {input:?}");
    }
    assert_eq!(standardize_group_name(None), "");
}

#[test]
fn abbreviate_teacher_name_both_orders_and_titles() {
    let a = |v: &str| abbreviate_teacher_name(Some(v));
    assert_eq!(a("Příkladovič Radim"), "R. Příkladovič");
    assert_eq!(a("Radim Příkladovič"), "R. Příkladovič");
    assert_eq!(a("Ing. Mgr. Nováková Jana"), "J. Nováková");
    assert_eq!(a("Jan Malý, Ph.D."), "J. Malý");
    assert_eq!(a("Horák"), "HO");
    assert_eq!(a(""), "");
    assert_eq!(abbreviate_teacher_name(None), "");
}

#[test]
fn parse_legacy_fixture_normal_substituted_removed_absent() {
    let html = fixture("timetable-sample.html");
    let lessons = parse_timetable_html(&html, fetched_at());
    assert_eq!(lessons.len(), 6, "invalid JSON and missing data-detail are skipped");

    assert_eq!(
        lessons[0],
        Lesson {
            day: 0,
            day_name: "po".into(),
            date: None,
            hour: 1,
            subject: "Matematika".into(),
            teacher: "Nováková Jana".into(),
            room: Some("A12".into()),
            group: None,
            theme: Some("Rovnice".into()),
            kind: "atom".into(),
            changed: false,
            change_info: None,
        }
    );

    let (grp1, grp2) = (&lessons[1], &lessons[2]);
    assert_eq!(grp1.hour, 2);
    assert_eq!(grp1.group.as_deref(), Some("1. sk"));
    assert!(!grp1.changed);
    assert_eq!(grp2.group.as_deref(), Some("2. sk"));
    assert!(grp2.changed);
    assert_eq!(
        grp2.change_info,
        Some(ChangeInfo {
            raw: "Suplování: Dvořák Petr za Malý Jan".into(),
            description: "Suplování: Dvořák Petr za Malý Jan".into(),
        })
    );

    let removed = &lessons[3];
    assert_eq!(removed.kind, "removed");
    assert_eq!(removed.subject, "Fyzika");
    assert_eq!(removed.teacher, "T. Horák", "teacher from removedinfo is abbreviated");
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
}

#[test]
fn parse_html_without_timetable_markup_is_empty() {
    assert!(parse_timetable_html("<html><body><h1>Přihlášení</h1></body></html>", fetched_at()).is_empty());
    assert!(parse_timetable_html("", fetched_at()).is_empty());
}

#[test]
fn add_removed_marks_lessons_missing_from_actual() {
    let permanent = vec![
        lesson(0, 1, "Matematika", "Nováková Jana", None, "atom"),
        lesson(0, 2, "Programování", "Příkladovič Radim", Some("1. sk"), "atom"),
        lesson(0, 2, "Programování", "Dvořák Petr", Some("2. sk"), "atom"),
        lesson(0, 3, "Fyzika", "Horák", None, "removed"),
    ];
    let actual = vec![
        lesson(0, 1, "Matematika", "Nováková Jana", None, "atom"),
        // group spelled differently must still match
        lesson(0, 2, "Programování", "Příkladovič Radim", Some("1.sk"), "atom"),
        // stale removed entry in actual is dropped and rebuilt
        lesson(0, 5, "Stale", "", None, "removed"),
    ];

    let result = add_removed_lessons_from_permanent(&actual, &permanent, None, &[]);
    assert_eq!(result.len(), 3);
    assert!(!result.iter().any(|l| l.subject == "Stale"));
    let removed = result.iter().find(|l| l.kind == "removed").expect("removed");
    assert_eq!(removed.subject, "Programování");
    assert_eq!(removed.group.as_deref(), Some("2. sk"));
    assert!(removed.changed);
    assert_eq!(
        removed.change_info,
        Some(ChangeInfo { raw: "Hodina odpadla".into(), description: "Hodina odpadla".into() })
    );
    assert_eq!(removed.date, None, "week unknown -> no date");

    // with the week of the actual timetable the copied lesson gets the date of its day
    let dated = add_removed_lessons_from_permanent(&actual, &permanent, Some("2026-11-02"), &[]);
    assert_eq!(
        dated.iter().find(|l| l.kind == "removed").and_then(|l| l.date.as_deref()),
        Some("2026-11-02")
    );
    let tuesday = add_removed_lessons_from_permanent(
        &[],
        &[lesson(1, 1, "X", "", None, "atom")],
        Some("2026-12-28"),
        &[],
    );
    assert_eq!(tuesday[0].date.as_deref(), Some("2026-12-29"));

    assert_eq!(add_removed_lessons_from_permanent(&actual, &[], None, &[]), actual);
}

#[test]
fn parse_page_returns_days_off() {
    let html = fixture("timetable-embedded.html");
    let page = parse_timetable_page(&html, fetched_at());
    assert_eq!(
        page.days_off,
        vec![DayOff { day: 2, date: Some("2026-09-09".into()), name: "ředitelské volno".into() }]
    );
    assert!(!page.lessons.iter().any(|l| l.day == 2), "no lessons on the day off");

    let legacy = parse_timetable_page(&fixture("timetable-sample.html"), fetched_at());
    assert!(legacy.days_off.is_empty());
}

#[test]
fn add_removed_skips_days_off() {
    let permanent = vec![
        lesson(1, 1, "Matematika", "Vzorová", None, "atom"),
        lesson(2, 1, "Fyzika", "Vzorek", None, "atom"),
        lesson(2, 2, "Chemie", "Vzorek", Some("1.sk"), "atom"),
    ];
    let off = vec![DayOff { day: 2, date: Some("2026-09-09".into()), name: "ředitelské volno".into() }];
    let result = add_removed_lessons_from_permanent(&[], &permanent, Some("2026-09-07"), &off);
    let summary: Vec<(i64, &str, &str)> = result
        .iter()
        .map(|l| (l.day, l.subject.as_str(), l.kind.as_str()))
        .collect();
    assert_eq!(summary, vec![(1, "Matematika", "removed")]);

    let both = vec![
        DayOff { day: 1, date: None, name: String::new() },
        DayOff { day: 2, date: None, name: String::new() },
    ];
    assert_eq!(add_removed_lessons_from_permanent(&[], &permanent, None, &both).len(), 0);
    assert_eq!(add_removed_lessons_from_permanent(&[], &permanent, None, &[]).len(), 3);
}

// ---------------------------------------------------------------------------
// Extra cases derived from reading the JS against the Rust source
// ---------------------------------------------------------------------------

#[test]
fn day_off_indexes_collects_distinct_days() {
    let off = |day| DayOff { day, date: None, name: String::new() };
    assert!(day_off_indexes(&[]).is_empty());
    let set = day_off_indexes(&[off(2), off(0), off(2)]);
    assert_eq!(set.into_iter().collect::<Vec<_>>(), vec![0, 2]);
}

#[test]
fn day_names_constant_matches_node() {
    assert_eq!(DAY_NAMES, ["po", "út", "st", "čt", "pá"]);
}

#[test]
fn serialized_lesson_has_node_field_names_and_explicit_nulls() {
    let html = fixture("timetable-sample.html");
    let lessons = parse_timetable_html(&html, fetched_at());
    let value = serde_json::to_value(&lessons[0]).unwrap();
    let object = value.as_object().unwrap();
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "changeInfo", "changed", "date", "day", "dayName", "group", "hour", "room", "subject",
            "teacher", "theme", "type",
        ]
    );
    // null (not missing) when absent, like the Node `|| null`
    assert_eq!(object["date"], Value::Null);
    assert_eq!(object["group"], Value::Null);
    assert_eq!(object["changeInfo"], Value::Null);
    assert_eq!(object["changed"], json!(false));
    assert_eq!(object["type"], json!("atom"));
    assert_eq!(object["day"], json!(0));
    assert_eq!(object["hour"], json!(1));
}

#[test]
fn serialized_page_has_node_field_names() {
    let page = parse_timetable_page(&fixture("timetable-embedded.html"), fetched_at());
    let value = serde_json::to_value(&page).unwrap();
    let mut keys: Vec<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, vec!["allDaysOff", "daysOff", "format", "hours", "lessons", "weekStart"]);
    assert_eq!(value["format"], json!("embedded"));
    assert_eq!(value["daysOff"][0], json!({"day": 2, "date": "2026-09-09", "name": "ředitelské volno"}));

    let legacy = serde_json::to_value(parse_timetable_page(&fixture("timetable-sample.html"), fetched_at())).unwrap();
    assert_eq!(legacy["format"], json!("legacy"));
    assert_eq!(legacy["weekStart"], Value::Null, "null, not missing");
    assert_eq!(legacy["daysOff"], json!([]));
    assert_eq!(legacy["hours"], json!([]));
    assert_eq!(legacy["allDaysOff"], json!(false));
}

#[test]
fn lesson_round_trips_through_json() {
    let page = parse_timetable_page(&fixture("timetable-embedded.html"), fetched_at());
    let text = serde_json::to_string(&page).unwrap();
    let back: TimetablePage = serde_json::from_str(&text).unwrap();
    assert_eq!(back, page);
    let back_lesson: Lesson = serde_json::from_value(json!({
        "day": 1, "dayName": "út", "date": null, "hour": 3, "subject": "S", "teacher": "T",
        "room": null, "group": null, "theme": null, "type": "removed", "changed": true,
        "changeInfo": {"raw": "r", "description": "d"}
    }))
    .unwrap();
    assert_eq!(back_lesson.kind, "removed");
    assert_eq!(back_lesson.change_info, Some(ChangeInfo { raw: "r".into(), description: "d".into() }));
}

#[test]
fn page_format_serializes_lowercase() {
    assert_eq!(serde_json::to_value(PageFormat::Embedded).unwrap(), json!("embedded"));
    assert_eq!(serde_json::to_value(PageFormat::Legacy).unwrap(), json!("legacy"));
}

#[test]
fn removed_copy_keeps_the_permanent_lessons_other_fields() {
    let mut perm = lesson(1, 4, "Fyzika", "Horák", Some("2. sk"), "atom");
    perm.room = Some("A1".into());
    perm.theme = Some("Téma".into());
    perm.date = Some("2020-01-01".into());
    perm.change_info = Some(ChangeInfo { raw: "old".into(), description: "old".into() });
    let result = add_removed_lessons_from_permanent(&[], &[perm], Some("2026-11-02"), &[]);
    assert_eq!(result.len(), 1);
    let copy = &result[0];
    assert_eq!(copy.room.as_deref(), Some("A1"));
    assert_eq!(copy.theme.as_deref(), Some("Téma"));
    assert_eq!(copy.date.as_deref(), Some("2026-11-03"), "old date replaced");
    assert_eq!(copy.kind, "removed");
    assert!(copy.changed);
    assert_eq!(copy.change_info.as_ref().unwrap().raw, "Hodina odpadla");
}

#[test]
fn year_boundary_nearest_year_mid_year() {
    // values computed with the Node function
    let f = |label: &str, now: &str| infer_iso_date(Some(label), at(now));
    assert_eq!(f("1.7.", "2026-07-02T00:00:00Z").as_deref(), Some("2026-07-01"));
    assert_eq!(f("2.7.", "2026-01-01T12:00:00Z").as_deref(), Some("2026-07-02"));
    assert_eq!(f("1.1.", "2026-07-02T12:00:00Z").as_deref(), Some("2026-01-01"));
    assert_eq!(f("2.1.", "2026-07-02T12:00:00Z").as_deref(), Some("2026-01-02"));
}

#[test]
fn exotic_bom_is_trimmed_like_js() {
    assert_eq!(infer_iso_date(Some("\u{feff}7.9."), fetched_at()).as_deref(), Some("2026-09-07"));
    assert_eq!(standardize_group_name(Some("\u{feff}sk1")), "1.sk");
    assert_eq!(standardize_group_name(Some("1.sk\u{feff}")), "1.sk");
}

#[test]
fn whitespace_is_javascript_whitespace_everywhere() {
    // values computed with the Node functions: JS trim() and \s include U+FEFF and
    // U+3000, but not U+0085, U+180E or U+200B (Rust's own trim/\s differ on these)
    let std = |s: &str| standardize_group_name(Some(s));
    assert_eq!(std("\u{85}sk1"), "\u{85}sk1");
    assert_eq!(std("sk1\u{85}"), "sk1\u{85}");
    assert_eq!(std("1\u{feff}sk"), "1.sk");
    assert_eq!(std("sk\u{feff}2"), "2.sk");
    assert_eq!(std("\u{200b}sk1"), "\u{200b}sk1");
    assert_eq!(std("\u{180e}sk1"), "\u{180e}sk1");
    assert_eq!(std("\u{3000}sk1 - x"), "1.sk");
    assert_eq!(std("1.\u{2028}sk"), "1.sk");

    let abbr = |s: &str| abbreviate_teacher_name(Some(s));
    assert_eq!(abbr("Jan\u{feff}Novák"), "J. Novák");
    assert_eq!(abbr("\u{feff}Novák Jan"), "J. Novák");
    assert_eq!(abbr("Jan\u{85}Novák"), "JA");
    assert_eq!(abbr("Mgr.\u{feff}Jan Novák"), "J. Novák");
    assert_eq!(abbr("Jan Novák,\u{feff}Ph.D."), "J. Novák");
    assert_eq!(abbr("Jan\u{3000}Novák"), "J. Novák");

    let infer = |s: &str| infer_iso_date(Some(s), at("2026-09-08T12:00:00Z"));
    assert_eq!(infer("7.\u{feff}9.").as_deref(), Some("2026-09-07"));
    assert_eq!(infer("7.9.\u{feff}2026").as_deref(), Some("2026-09-07"));
    assert_eq!(infer("7.\u{2028}9.").as_deref(), Some("2026-09-07"));
    assert_eq!(infer("\u{85}7.9."), None);
    assert_eq!(infer("7.9.\u{85}"), None);

    assert_eq!(normalize_group(Some("2.A\u{feff}sk1"), None).as_deref(), Some("2.A 1.sk"));
    assert_eq!(normalize_group(Some("\u{feff}2.A sk1"), None).as_deref(), Some("2.A 1.sk"));
    assert_eq!(normalize_group(Some("2.A\u{85}sk1"), None).as_deref(), Some("2.A\u{85}sk1"));
    assert_eq!(normalize_group(Some("2.A sk1\u{feff} - x"), None).as_deref(), Some("2.A 1.sk"));
}

// ---------------------------------------------------------------------------
// Tables whose expected values were computed with the Node functions
// ---------------------------------------------------------------------------

const STD: &[(&str, &str)] = &[
    ("1. sk", "1.sk"),
    ("1.sk", "1.sk"),
    ("skupina 1", "1.sk"),
    ("2.skupina", "2.sk"),
    ("sk 3", "3.sk"),
    ("Sk3", "3.sk"),
    ("SK 3", "3.sk"),
    ("  1 . sk ", "1.sk"),
    ("1", "1.sk"),
    ("1.", "1.sk"),
    ("1 sk", "1.sk"),
    ("sk", "sk"),
    ("skupina", "skupina"),
    ("sk1", "1.sk"),
    ("SK1", "1.sk"),
    ("Ak2", "2.ak"),
    ("ak2 - 2. skupina AK", "2.ak"),
    ("tvk3", "TVk3"),
    ("TVK3", "TVk3"),
    ("TVk1", "TVk1"),
    ("TVDi", "TVDi"),
    ("celá", ""),
    ("Celá třída", ""),
    ("CELÁ", ""),
    ("cela", ""),
    ("Cela", ""),
    ("celá - celá třída", ""),
    ("cela třída", "cela třída"),
    ("", ""),
    ("   ", ""),
    (" ", ""),
    ("10.sk", "10.sk"),
    ("sk10", "10.sk"),
    ("sk 10", "10.sk"),
    ("1.  sk", "1.sk"),
    ("1\u{a0}sk", "1.sk"),
    ("skupina1", "1.sk"),
    ("1.skupina", "1.sk"),
    ("0.sk", "0.sk"),
    ("sk0", "0.sk"),
    ("xtvd - TV dívky all", "xtvd"),
    ("a - b - c", "a"),
    ("1. sk - x", "1.sk"),
    ("- foo", "- foo"),
    (" - foo", ""),
    ("x -y", "x -y"),
    ("sk1-1", "sk1-1"),
    ("sk1 - ", "1.sk"),
    ("\u{a0}sk1", "1.sk"),
    ("Ž. skupina", "Ž. skupina"),
    ("İ", "İ"),
    ("ǅ", "ǅ"),
    ("ß", "ß"),
    ("sem", "sem"),
    ("1.sk.", "1.sk."),
    ("1..sk", "1.sk"),
    ("1.skupina.", "1.skupina."),
    ("sk.1", "1.sk"),
    ("sk . 1", "1.sk"),
    ("sk  2", "2.sk"),
    ("٣.sk", "٣.sk"),
];
const NG: &[(Option<&str>, Option<&str>, Option<&str>)] = &[
    (Some("sk1"), Some("sk1 - 1. skupina"), Some("1.sk")),
    (Some(""), Some(""), None),
    (None, None, None),
    (None, None, None),
    (Some(""), Some("sk2"), Some("2.sk")),
    (None, Some("tvk1 - TV"), Some("TVk1")),
    (Some("2.A sk1"), Some("x"), Some("2.A 1.sk")),
    (Some("2.A"), Some("2.A celá - celá třída"), Some("2.A celá")),
    (Some("2.D"), None, Some("2.D celá")),
    (Some("2.D celá - celá třída"), None, Some("2.D celá")),
    (Some("2.A sk1 - 1. skupina"), None, Some("2.A 1.sk")),
    (Some("2.A   sk1"), None, Some("2.A 1.sk")),
    (Some("2.A tvk1"), None, Some("2.A TVk1")),
    (Some("2.A TVk1"), None, Some("2.A TVk1")),
    (Some("4.A xtvd"), None, Some("4.A xtvd")),
    (Some("2.A celá"), None, Some("2.A celá")),
    (Some("2.A cela"), None, Some("2.A celá")),
    (Some("A2 sk1"), None, Some("A2 sk1")),
    (Some("2.a sk1"), None, Some("2.a 1.sk")),
    (Some("10.AB sk2"), None, Some("10.AB 2.sk")),
    (Some("2.A sk 1"), None, Some("2.A 1.sk")),
    (Some("2.A 1. sk"), None, Some("2.A 1.sk")),
    (Some("2.A skupina 1"), None, Some("2.A 1.sk")),
    (Some("celá"), None, None),
    (Some("celá - celá třída"), None, None),
    (Some("  "), None, None),
    (Some("  "), Some("sk1"), None),
    (Some("2.A "), None, Some("2.A celá")),
    (Some(" 2.A "), None, Some("2.A celá")),
    (Some("2.A.B sk1"), None, Some("2.A.B sk1")),
    (Some("2.Á sk1"), None, Some("2.Á sk1")),
    (Some("2. A sk1"), None, Some("2. A sk1")),
    (Some("2.A sk1 sk2"), None, Some("2.A sk1 sk2")),
    (Some("sem"), None, Some("sem")),
    (Some("sk1 sk2"), None, Some("sk1 sk2")),
    (Some("1.sk"), None, Some("1.sk celá")),
    (Some("3"), None, Some("3.sk")),
    (Some("2.A 3"), None, Some("2.A 3.sk")),
    (Some("2.A xyz - abc"), None, Some("2.A xyz")),
];
const ABBR: &[(&str, &str)] = &[
    ("Příkladovič Radim", "R. Příkladovič"),
    ("Radim Příkladovič", "R. Příkladovič"),
    ("Ing. Mgr. Nováková Jana", "J. Nováková"),
    ("Jan Malý, Ph.D.", "J. Malý"),
    ("Horák", "HO"),
    ("", ""),
    ("  ", ""),
    ("Mgr. Ing. Bc. Dr. RNDr. PaedDr. Ph.D. MBA Novák Jan", "J. Novák"),
    ("mgr. novák jan", "j. novák"),
    ("ING. Jan Novák", "J. Novák"),
    ("Novák Jan MBA", "J. Novák"),
    ("Jan Novák CSc.", "J. Novák"),
    ("Jan Novák, CSc.", "J. Novák"),
    ("Jan Novák,MBA", "J. Novák"),
    ("Jan Novák Ph.D.", "J. Novák"),
    ("Jan Novák, ph.d.", "J. Novák"),
    ("Ing.Novák Jan", "J. Ing.Novák"),
    ("Ing.  Novák Jan", "J. Novák"),
    ("Ing. Novák", "NO"),
    ("Mgr.", "MG"),
    ("Mgr. ", ""),
    ("Ing. Bc.", "BC"),
    ("Ing. Bc. Novák", "NO"),
    ("Novák", "NO"),
    ("Žaneta", "ŽA"),
    ("Éva", "ÉV"),
    ("Ěž", "ĚŽ"),
    ("ř", "Ř"),
    ("Jan Karel Novák", "J. Novák"),
    ("Novák Jan Karel", "K. Novák"),
    ("Nováková Jana Marie", "M. Nováková"),
    ("Jana Marie Nováková", "J. Nováková"),
    ("Šimek Jan", "J. Šimek"),
    ("Jan Šimek", "J. Šimek"),
    ("Procházka Jan", "P. Jan"),
    ("Dvořák Petr", "P. Dvořák"),
    ("Černý Petr", "P. Černý"),
    ("Petr Černý", "P. Černý"),
    ("Novotný Jan", "J. Novotný"),
    ("Jan Novotný", "J. Novotný"),
    ("Svoboda Karel", "S. Karel"),
    ("Karel Svoboda", "K. Svoboda"),
    ("Vzorek Jan", "J. Vzorek"),
    ("Jan Vzorek", "J. Vzorek"),
    ("Ing. Bc. Jan Vzorek MBA", "J. Vzorek"),
    ("Kubík Ondřej", "O. Kubík"),
    ("Ondřej Kubík", "O. Kubík"),
    ("Tomáš Hlaváček", "T. Hlaváček"),
    ("Hlaváček Tomáš", "T. Hlaváček"),
    ("Vojtěch Janák", "V. Janák"),
    ("Janák Vojtěch", "V. Janák"),
    ("Ondrovič Pavel", "P. Ondrovič"),
    ("Pavel Ondrovič", "P. Ondrovič"),
    ("Příkladovič", "PŘ"),
    ("ÚŘ", "ÚŘ"),
    ("  Jan   Novák  ", "J. Novák"),
    ("Jan\tNovák", "J. Novák"),
    ("Jan\u{a0}Novák", "J. Novák"),
    ("\u{a0}Novák Jan", "J. Novák"),
    ("ŽŽ Jan", "Ž. Jan"),
    ("Ji Ří", "J. Ří"),
    ("Mgr. Ph.D.", ""),
    ("Dr. Dr. Novák Jan", "J. Novák"),
    ("Dr.Novák Jan", "J. Dr.Novák"),
    ("MBA Novák Jan", "J. Novák"),
    ("Jan Novák MBA, Ph.D.", "J. MBA"),
    ("Jan Novák, Ph.D., MBA", "J. Ph.D."),
    ("Jan Novák Ph.D., CSc.", "J. Ph.D."),
    ("ß", "SS"),
    ("ßa Jan", "ß. Jan"),
    ("ǆ", "Ǆ"),
    ("a b", "a. b"),
    ("A B", "A. B"),
    ("ab", "AB"),
    ("a", "A"),
    ("ek Jan", "J. ek"),
    ("Jan ek", "J. ek"),
    ("ÁK Jan", "J. ÁK"),
    ("ová Jan", "J. ová"),
    ("Jan Dr.", "J. Dr."),
    ("Jan Dr. Novák", "J. Novák"),
];
const INFER: &[(&str, &str, Option<&str>)] = &[
    ("7.9.", "2026-09-08T12:00:00Z", Some("2026-09-07")),
    ("9.11.", "2026-11-06T12:00:00Z", Some("2026-11-09")),
    ("4.1.", "2026-12-30T12:00:00Z", Some("2027-01-04")),
    ("28.12.", "2027-01-02T12:00:00Z", Some("2026-12-28")),
    ("31.12.", "2026-12-31T12:00:00Z", Some("2026-12-31")),
    ("1.1.", "2026-12-31T12:00:00Z", Some("2027-01-01")),
    (" 7. 9. ", "2026-09-08T12:00:00Z", Some("2026-09-07")),
    ("7.9", "2026-09-08T12:00:00Z", Some("2026-09-07")),
    ("7.9.2025", "2026-09-08T12:00:00Z", Some("2025-09-07")),
    ("29.2.", "2027-03-01T12:00:00Z", Some("2028-02-29")),
    ("29.2.", "2026-03-01T12:00:00Z", None),
    ("29.2.", "2025-03-01T12:00:00Z", Some("2024-02-29")),
    ("29.2.", "2028-03-01T12:00:00Z", Some("2028-02-29")),
    ("29.2.2028", "2026-01-01T12:00:00Z", Some("2028-02-29")),
    ("29.2.2027", "2026-01-01T12:00:00Z", None),
    ("", "2026-09-08T12:00:00Z", None),
    ("pondělí", "2026-09-08T12:00:00Z", None),
    ("32.1.", "2026-09-08T12:00:00Z", None),
    ("0.5.", "2026-09-08T12:00:00Z", None),
    ("1.13.", "2026-09-08T12:00:00Z", None),
    ("1.0.", "2026-09-08T12:00:00Z", None),
    ("31.4.", "2026-09-08T12:00:00Z", None),
    ("31.4.2026", "2026-09-08T12:00:00Z", None),
    ("31.12.", "2026-01-01T12:00:00Z", Some("2025-12-31")),
    ("1.1.", "2026-01-01T12:00:00Z", Some("2026-01-01")),
    ("1.1.", "2026-07-01T12:00:00Z", Some("2026-01-01")),
    ("30.6.", "2026-12-31T12:00:00Z", Some("2027-06-30")),
    ("1.7.", "2026-01-01T12:00:00Z", Some("2026-07-01")),
    ("2.7.", "2026-01-01T12:00:00Z", Some("2026-07-02")),
    ("1.7.", "2026-01-02T12:00:00Z", Some("2026-07-01")),
    ("07.09.", "2026-09-08T12:00:00Z", Some("2026-09-07")),
    ("7.09.", "2026-09-08T12:00:00Z", Some("2026-09-07")),
    ("7 .9.", "2026-09-08T12:00:00Z", None),
    ("7. 9. 2026", "2026-09-08T12:00:00Z", Some("2026-09-07")),
    ("7.9.26", "2026-09-08T12:00:00Z", None),
    ("7.9.20266", "2026-09-08T12:00:00Z", None),
    ("7.9.1900", "2026-09-08T12:00:00Z", Some("1900-09-07")),
    ("7.9.9999", "2026-09-08T12:00:00Z", Some("9999-09-07")),
    ("7.9..", "2026-09-08T12:00:00Z", None),
    ("7..9.", "2026-09-08T12:00:00Z", None),
    ("7.9.2026.", "2026-09-08T12:00:00Z", None),
    (".7.9.", "2026-09-08T12:00:00Z", None),
    ("7.9.\u{a0}", "2026-09-08T12:00:00Z", Some("2026-09-07")),
    ("\u{a0}7.9.", "2026-09-08T12:00:00Z", Some("2026-09-07")),
    ("001.9.", "2026-09-08T12:00:00Z", None),
    ("7.009.", "2026-09-08T12:00:00Z", None),
    ("٧.9.", "2026-09-08T12:00:00Z", None),
    ("1.1.", "1999-12-31T12:00:00Z", Some("2000-01-01")),
    ("29.2.", "2024-02-29T12:00:00Z", Some("2024-02-29")),
    ("29.2.", "2000-02-29T12:00:00Z", Some("2000-02-29")),
    ("29.2.", "1900-03-01T12:00:00Z", None),
    ("29.2.", "2100-03-01T12:00:00Z", None),
];
const MONDAY: &[(&str, Option<&str>)] = &[
    ("2026-09-07", Some("2026-09-07")),
    ("2026-09-13", Some("2026-09-07")),
    ("2027-01-01", Some("2026-12-28")),
    ("2026-03-29", Some("2026-03-23")),
    ("2026-02-30", None),
    ("", None),
    ("2026-9-7", None),
    ("2026-09-7", None),
    ("20260907", None),
    ("2026-09-07 ", None),
    ("2026-13-01", None),
    ("2026-00-10", None),
    ("2026-01-00", None),
    ("2026-01-32", None),
    ("2024-02-29", Some("2024-02-26")),
    ("2023-02-29", None),
    ("2100-02-29", None),
    ("2000-02-29", Some("2000-02-28")),
    ("1900-01-01", Some("1900-01-01")),
    ("1970-01-01", Some("1969-12-29")),
    ("9999-12-31", Some("9999-12-27")),
    ("9999-12-27", Some("9999-12-27")),
    ("2026-12-31", Some("2026-12-28")),
    ("2026-10-25", Some("2026-10-19")),
    ("٢٠٢٦-09-07", None),
    ("2026-09-07T00:00", None),
    ("1582-10-15", Some("1582-10-11")),
    ("1582-10-04", Some("1582-10-04")),
];
const ADD: &[(&str, i64, Option<&str>)] = &[
    ("2026-12-28", 4, Some("2027-01-01")),
    ("2026-12-28", 0, Some("2026-12-28")),
    ("2026-12-28", -1, Some("2026-12-27")),
    ("2026-12-28", -365, Some("2025-12-28")),
    ("2026-12-28", 365, Some("2027-12-28")),
    ("2024-02-28", 1, Some("2024-02-29")),
    ("2024-02-28", 2, Some("2024-03-01")),
    ("2023-02-28", 1, Some("2023-03-01")),
    ("bad", 1, None),
    ("", 1, None),
    ("2026-02-30", 1, None),
    ("9999-12-30", 1, Some("9999-12-31")),
    ("2026-01-01", 100000, Some("2299-10-17")),
    ("2026-01-01", -100000, Some("1752-03-18")),
    ("2026-10-24", 1, Some("2026-10-25")),
    ("2026-03-28", 1, Some("2026-03-29")),
    ("2026-03-28", 2, Some("2026-03-30")),
];
/// (group name, group filters, expected `matchesGroupFilters` result)
type MatchCase = (Option<&'static str>, Option<&'static [&'static str]>, bool);
const MATCH: &[MatchCase] = &[
    (Some("1. sk"), Some(&[]), true),
    (Some("1. sk"), Some(&["all"]), true),
    (None, Some(&["2.sk"]), true),
    (Some("celá třída"), Some(&["2.sk"]), true),
    (Some("1. sk"), Some(&["1.sk"]), true),
    (Some("1.sk"), Some(&["skupina 1"]), true),
    (Some("1. sk"), Some(&["2.sk"]), false),
    (Some("TVk1"), Some(&["1.sk"]), false),
    (Some("TVk1"), Some(&["TVk1", "2.sk"]), true),
    (Some(""), Some(&["2.sk"]), true),
    (Some("sk1 - 1. skupina"), Some(&["1.sk"]), true),
    (Some("sk1"), Some(&["sk 1"]), true),
    (Some("tvk1"), Some(&["TVk1"]), true),
    (Some("TVK1"), Some(&["TVk1"]), true),
    (Some("xtvd"), Some(&["XTVD"]), false),
    (Some("xtvd"), Some(&["xtvd"]), true),
    (Some("1.sk"), Some(&["", "x"]), false),
    (Some("1.sk"), Some(&[" "]), false),
    (Some("1.sk"), Some(&["celá"]), false),
    (Some("2.sk"), Some(&["1.sk", "all"]), true),
    (Some("2.sk"), Some(&["ALL"]), false),
    (Some("2.sk"), Some(&["1.sk", "2. sk"]), true),
    (Some("sem"), Some(&["sem - volitelné"]), true),
    (Some("2.A 1.sk"), Some(&["1.sk"]), false),
    (Some("2.A 1.sk"), Some(&["2.A 1.sk"]), true),
    (None, Some(&["1.sk"]), true),
    (Some("1.sk"), None, true),
    (Some("1.sk"), None, true),
];

fn report(name: &str, failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "{name}: {} mismatch(es) against the Node output:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn table_standardize_group_name_matches_node() {
    let mut bad = Vec::new();
    for (input, expected) in STD {
        let got = standardize_group_name(Some(input));
        if got != *expected {
            bad.push(format!("  input {input:?}: node {expected:?}, rust {got:?}"));
        }
    }
    report("standardize_group_name", bad);
}

#[test]
fn table_normalize_group_matches_node() {
    let mut bad = Vec::new();
    for (groups, tooltip, expected) in NG {
        let got = normalize_group(*groups, *tooltip);
        if got.as_deref() != *expected {
            bad.push(format!("  input {groups:?} / {tooltip:?}: node {expected:?}, rust {got:?}"));
        }
    }
    report("normalize_group", bad);
}

#[test]
fn table_abbreviate_teacher_name_matches_node() {
    let mut bad = Vec::new();
    for (input, expected) in ABBR {
        let got = abbreviate_teacher_name(Some(input));
        if got != *expected {
            bad.push(format!("  input {input:?}: node {expected:?}, rust {got:?}"));
        }
    }
    report("abbreviate_teacher_name", bad);
}

#[test]
fn table_infer_iso_date_matches_node() {
    let mut bad = Vec::new();
    for (label, now, expected) in INFER {
        let got = infer_iso_date(Some(label), at(now));
        if got.as_deref() != *expected {
            bad.push(format!("  label {label:?} at {now}: node {expected:?}, rust {got:?}"));
        }
    }
    report("infer_iso_date", bad);
}

#[test]
fn table_monday_of_matches_node() {
    let mut bad = Vec::new();
    for (input, expected) in MONDAY {
        let got = monday_of(input);
        if got.as_deref() != *expected {
            bad.push(format!("  input {input:?}: node {expected:?}, rust {got:?}"));
        }
    }
    report("monday_of", bad);
}

#[test]
fn table_add_days_iso_matches_node() {
    let mut bad = Vec::new();
    for (input, days, expected) in ADD {
        let got = add_days_iso(input, *days);
        if got.as_deref() != *expected {
            bad.push(format!("  input {input:?} + {days}: node {expected:?}, rust {got:?}"));
        }
    }
    report("add_days_iso", bad);
}

#[test]
fn table_matches_group_filters_matches_node() {
    let mut bad = Vec::new();
    for (group, filters, expected) in MATCH {
        let list: Vec<String> = filters.map(strs).unwrap_or_default();
        let got = matches_group_filters(*group, &list);
        if got != *expected {
            bad.push(format!("  group {group:?} filters {list:?}: node {expected}, rust {got}"));
        }
    }
    report("matches_group_filters", bad);
}

// ---------------------------------------------------------------------------
// parse_timetable_page / add_removed cases (expected JSON from the Node parser)
// ---------------------------------------------------------------------------

#[test]
fn embedded_slot_level_tooltip_without_atoms() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"Matematika | po 1\\\",\\\"teacher\\\":\\\"Novák Jan\\\",\\\"room\\\":\\\"A1 - Učebna\\\",\\\"group\\\":\\\"sk1 - 1. skupina\\\",\\\"theme\\\":\\\"T\\\"}\",\"GroupsNames\":\"sk1\",\"Room\":\"A1\"},{\"Begin\":\"8:55\",\"Atoms\":[],\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"Fyzika\\\"}\"},{\"Begin\":\"10:00\",\"Atoms\":[],\"TooltipDetails\":\"\"},{\"Begin\":\"10:00\",\"Atoms\":null}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Matematika","teacher":"Novák Jan","room":"A1","group":"1.sk","theme":"T","type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":2,"subject":"Fyzika","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_skips_bad_atoms_and_unknown_hours() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{not json\"},{},{\"TooltipDetails\":\"\"},{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"OK\\\"}\"}]},{\"Begin\":\"9:30\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"Not in raster\\\"}\"}]},{\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"No begin\\\"}\"}]},{\"Begin\":\"xx\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"Bad begin\\\"}\"}]},{\"Begin\":\"08:55:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"Padded begin\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"OK","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":2,"subject":"Padded begin","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_day_abbrev_variants() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"PO\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"A\\\"}\"}]}]},{\"DayAbbrev\":\" pá \",\"Date\":\"8.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"B\\\"}\"}]}]},{\"DayAbbrev\":\"so\",\"Date\":\"9.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"C\\\"}\"}]}]},{\"Date\":\"10.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"D\\\"}\"}]}]},{\"DayAbbrev\":\"ČT\",\"Date\":\"11.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"E\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"PO","date":"2026-09-07","hour":1,"subject":"A","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2026-09-08","hour":1,"subject":"B","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":2,"dayName":"so","date":"2026-09-09","hour":1,"subject":"C","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":3,"dayName":"","date":"2026-09-10","hour":1,"subject":"D","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":3,"dayName":"ČT","date":"2026-09-11","hour":1,"subject":"E","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_raster_variants() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"1\",\"BeginTime\":\"08:00:00\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"x\",\"BeginTime\":\"9:00\"},{\"Caption\":\"\",\"BeginTime\":\"9:50\"},{\"Caption\":\"12\",\"BeginTime\":\"12:00\"},{\"Caption\":3,\"BeginTime\":\"10:00\"},{\"Caption\":\"4\"},{\"BeginTime\":\"11:00\"},{\"Caption\":\"02\",\"BeginTime\":\"7:00\"},{\"Caption\":\"5\",\"BeginTime\":\"bad\"},{\"Caption\":\" 6\",\"BeginTime\":\"13:00\"},{\"Caption\":\"7\",\"BeginTime\":\"14:00\"},{\"Caption\":\"7\",\"BeginTime\":\"14:05\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"a\\\"}\"}]},{\"Begin\":\"7:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"b\\\"}\"}]},{\"Begin\":\"12:00:30\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"c\\\"}\"}]},{\"Begin\":\"10:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"d\\\"}\"}]},{\"Begin\":\"9:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"e\\\"}\"}]},{\"Begin\":\"14:05\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"f\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"a","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":2,"subject":"b","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":12,"subject":"c","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":3,"subject":"d","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":7,"subject":"f","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[1,2,3,7,12],"format":"embedded"}"##);
}

#[test]
fn embedded_room_fallbacks() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"Room\":\"R1\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"a\\\",\\\"room\\\":\\\"X - long\\\"}\"},{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"b\\\",\\\"room\\\":\\\"A1 - Učebna - 2\\\"}\"},{\"Room\":\"\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"c\\\",\\\"room\\\":\\\"  B2  \\\"}\"},{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"d\\\"}\"},{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"e\\\",\\\"room\\\":\\\" - x\\\"}\"},{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"f\\\",\\\"room\\\":\\\"\\\"}\"},{\"Room\":\"R9\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"g\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"a","teacher":"","room":"R1","group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"b","teacher":"","room":"A1","group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"c","teacher":"","room":"B2","group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"d","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"e","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"f","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"g","teacher":"","room":"R9","group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_teacher_fallbacks() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TeacherFullname\":\"Full Name\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"a\\\"}\"},{\"TeacherFullname\":\"Full Name\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"b\\\",\\\"teacher\\\":\\\"Detail T\\\"}\"},{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"c\\\"}\"},{\"TeacherFullname\":\"\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"d\\\",\\\"teacher\\\":\\\"\\\"}\"},{\"TeacherFullname\":\"Full Name\",\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"Zrušeno (MOD, Vzorová Věra)\\\",\\\"teacher\\\":\\\"Original\\\"}\"},{\"TeacherFullname\":\"Full Name\",\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"Zrušeno bez závorek\\\",\\\"subjecttext\\\":\\\"MOD | x\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"a","teacher":"Full Name","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"b","teacher":"Detail T","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"c","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"d","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"MOD","teacher":"V. Vzorová","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, Vzorová Věra)","description":"Zrušeno (MOD, Vzorová Věra)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"MOD","teacher":"Full Name","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno bez závorek","description":"Zrušeno bez závorek"}}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_group_variants() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"GroupsNames\":\"sk1\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"a\\\"}\"},{\"GroupsNames\":\"2.A sk1\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"b\\\"}\"},{\"GroupsNames\":\"2.D\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"c\\\"}\"},{\"GroupsNames\":\"\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"d\\\",\\\"group\\\":\\\"sk2 - 2. skupina\\\"}\"},{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"e\\\",\\\"group\\\":\\\"3.A celá - celá třída\\\"}\"},{\"GroupsNames\":\"celá\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"f\\\"}\"},{\"GroupsNames\":\"tvk1\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"g\\\",\\\"group\\\":\\\"ignored\\\"}\"},{\"GroupsNames\":\"4.A xtvd\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"h\\\"}\"},{\"GroupsNames\":\"1. sk\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"i\\\"}\"},{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"j\\\",\\\"group\\\":\\\"1. sk\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"a","teacher":"","room":null,"group":"1.sk","theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"b","teacher":"","room":null,"group":"2.A 1.sk","theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"c","teacher":"","room":null,"group":"2.D celá","theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"d","teacher":"","room":null,"group":"2.sk","theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"e","teacher":"","room":null,"group":"3.A celá","theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"f","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"g","teacher":"","room":null,"group":"TVk1","theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"h","teacher":"","room":null,"group":"4.A xtvd","theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"i","teacher":"","room":null,"group":"1.sk","theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"j","teacher":"","room":null,"group":"1.sk","theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_detail_types_and_changes() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"  Mat | rest | more  \\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"atom\\\",\\\"subjecttext\\\":\\\"a\\\",\\\"changeinfo\\\":\\\"Suplování\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"absent\\\",\\\"InfoAbsentName\\\":\\\"exkurze\\\",\\\"absentinfo\\\":\\\"celý den\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"absent\\\",\\\"InfoAbsentName\\\":\\\"ékurze\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"absent\\\",\\\"subjecttext\\\":\\\"Fallback | x\\\",\\\"absentinfo\\\":\\\"info\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"absent\\\",\\\"InfoAbsentName\\\":\\\"x\\\",\\\"absentinfo\\\":\\\"\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"absent\\\",\\\"InfoAbsentName\\\":\\\"\\\",\\\"subjecttext\\\":\\\"S\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"subjecttext\\\":\\\"Zrušená | x\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"bez závorek\\\",\\\"subjecttext\\\":\\\"S\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"bez závorek\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"Zrušeno ( MOD ,  Ing. Horák Tomáš )\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"Zrušeno (MOD, A, B)\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"Zrušeno (MOD)\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"Zrušeno (A (B), C D) a (E, F G)\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"Přesun (UI, Radim Příkladovič)\\\",\\\"changeinfo\\\":\\\"ignored\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"x\\\",\\\"changeinfo\\\":\\\"ignored\\\",\\\"subjecttext\\\":\\\"S\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"removed\\\",\\\"removedinfo\\\":\\\"Zrušeno (Tělesná výchova, Novák)\\\",\\\"theme\\\":\\\"t\\\",\\\"group\\\":\\\"g\\\",\\\"room\\\":\\\"r\\\"}\"},{\"TooltipDetails\":\"{\\\"changeinfo\\\":\\\"\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"\\\",\\\"subjecttext\\\":\\\"z\\\"}\"},{\"TooltipDetails\":\"{\\\"type\\\":\\\"custom\\\",\\\"subjecttext\\\":\\\"z\\\"}\"},{\"TooltipDetails\":\"{\\\"theme\\\":\\\"\\\",\\\"room\\\":\\\"\\\",\\\"group\\\":\\\"\\\",\\\"subjecttext\\\":\\\"q\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Mat","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"a","teacher":"","room":null,"group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování","description":"Suplování"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Exkurze","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"celý den","description":"exkurze (celý den)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Ékurze","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Absence","description":"ékurze"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Fallback","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"X","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"Absence","description":"x"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"S","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Zrušená","teacher":"","room":null,"group":null,"theme":null,"type":"removed","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"S","teacher":"","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"bez závorek","description":"bez závorek"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"bez závorek","description":"bez závorek"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"MOD","teacher":"T. Horák","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno ( MOD ,  Ing. Horák Tomáš )","description":"Zrušeno ( MOD ,  Ing. Horák Tomáš )"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"MOD","teacher":"A. B","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, A, B)","description":"Zrušeno (MOD, A, B)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD)","description":"Zrušeno (MOD)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"A (B)","teacher":"C. D","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (A (B), C D) a (E, F G)","description":"Zrušeno (A (B), C D) a (E, F G)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"UI","teacher":"R. Příkladovič","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Přesun (UI, Radim Příkladovič)","description":"Přesun (UI, Radim Příkladovič)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"S","teacher":"","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"x","description":"x"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Tělesná výchova","teacher":"NO","room":"r","group":"g","theme":"t","type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (Tělesná výchova, Novák)","description":"Zrušeno (Tělesná výchova, Novák)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"z","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"z","teacher":"","room":null,"group":null,"theme":null,"type":"custom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"q","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_tooltip_non_object_json() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"[]\",\"TeacherFullname\":\"T\"},{\"TooltipDetails\":\"\\\"str\\\"\",\"Room\":\"R\"},{\"TooltipDetails\":\"7\",\"GroupsNames\":\"sk1\"},{\"TooltipDetails\":\"true\"},{\"TooltipDetails\":{\"subjecttext\":\"object not string\"}},{\"TooltipDetails\":5}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"","teacher":"T","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"","teacher":"","room":"R","group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"","teacher":"","room":null,"group":"1.sk","theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_days_off() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"DayOff\":true,\"DayOffName\":\"  státní svátek  \",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"ignored\\\"}\"}]}]},{\"DayAbbrev\":\"út\",\"Date\":\"8.9.\",\"DayOff\":1,\"Hours\":[]},{\"DayAbbrev\":\"st\",\"Date\":\"9.9.\",\"DayOff\":\"\",\"DayOffName\":\"x\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"kept\\\"}\"}]}]},{\"DayAbbrev\":\"čt\",\"DayOff\":true,\"DayOffName\":\"bez data\"},{\"DayAbbrev\":\"pá\",\"Date\":\"bad\",\"DayOff\":\"yes\",\"DayOffName\":5}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":2,"dayName":"st","date":"2026-09-09","hour":1,"subject":"kept","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[{"day":0,"date":"2026-09-07","name":"státní svátek"},{"day":1,"date":"2026-09-08","name":""},{"day":3,"date":null,"name":"bez data"},{"day":4,"date":null,"name":"5"}],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_all_days_off_new_year() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"28.12.\",\"DayOff\":true,\"DayOffName\":\"vánoční prázdniny\"},{\"DayAbbrev\":\"út\",\"Date\":\"29.12.\",\"DayOff\":true},{\"DayAbbrev\":\"st\",\"Date\":\"30.12.\",\"DayOff\":true},{\"DayAbbrev\":\"čt\",\"Date\":\"31.12.\",\"DayOff\":true},{\"DayAbbrev\":\"pá\",\"Date\":\"1.1.\",\"DayOff\":true}]};\nrender();</script></head></html>");
    check_page(&html, "2026-12-20T08:00:00Z", r##"{"lessons":[],"weekStart":"2026-12-28","allDaysOff":true,"daysOff":[{"day":0,"date":"2026-12-28","name":"vánoční prázdniny"},{"day":1,"date":"2026-12-29","name":""},{"day":2,"date":"2026-12-30","name":""},{"day":3,"date":"2026-12-31","name":""},{"day":4,"date":"2027-01-01","name":""}],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_week_across_new_year_fetched_before() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"28.12.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L0\\\"}\"}]}]},{\"DayAbbrev\":\"út\",\"Date\":\"29.12.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L1\\\"}\"}]}]},{\"DayAbbrev\":\"st\",\"Date\":\"30.12.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L2\\\"}\"}]}]},{\"DayAbbrev\":\"čt\",\"Date\":\"31.12.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L3\\\"}\"}]}]},{\"DayAbbrev\":\"pá\",\"Date\":\"1.1.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L4\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-12-30T12:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-12-28","hour":1,"subject":"L0","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-12-29","hour":1,"subject":"L1","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-12-30","hour":1,"subject":"L2","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-12-31","hour":1,"subject":"L3","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2027-01-01","hour":1,"subject":"L4","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-12-28","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_week_across_new_year_fetched_after() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"28.12.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L0\\\"}\"}]}]},{\"DayAbbrev\":\"út\",\"Date\":\"29.12.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L1\\\"}\"}]}]},{\"DayAbbrev\":\"st\",\"Date\":\"30.12.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L2\\\"}\"}]}]},{\"DayAbbrev\":\"čt\",\"Date\":\"31.12.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L3\\\"}\"}]}]},{\"DayAbbrev\":\"pá\",\"Date\":\"1.1.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L4\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2027-01-02T12:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-12-28","hour":1,"subject":"L0","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-12-29","hour":1,"subject":"L1","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-12-30","hour":1,"subject":"L2","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-12-31","hour":1,"subject":"L3","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":4,"dayName":"pá","date":"2027-01-01","hour":1,"subject":"L4","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-12-28","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_next_week_in_january_fetched_in_december() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"4.1.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L0\\\"}\"}]}]},{\"DayAbbrev\":\"út\",\"Date\":\"5.1.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"L1\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-12-30T12:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2027-01-04","hour":1,"subject":"L0","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-01-05","hour":1,"subject":"L1","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2027-01-04","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_explicit_year_dates() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.2025\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"a\\\"}\"}]}]},{\"DayAbbrev\":\"út\",\"Date\":\"8.9.2025\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"b\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2025-09-07","hour":1,"subject":"a","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2025-09-08","hour":1,"subject":"b","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2025-09-01","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_weekstart_from_first_dated_day() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"nodate\\\"}\"}]}]},{\"DayAbbrev\":\"út\",\"Date\":\"bad\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"baddate\\\"}\"}]}]},{\"DayAbbrev\":\"st\",\"Date\":\"9.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"ok\\\"}\"}]}]},{\"DayAbbrev\":\"čt\",\"Date\":\"17.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"later\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"nodate","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":1,"subject":"baddate","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":"2026-09-09","hour":1,"subject":"ok","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-09-17","hour":1,"subject":"later","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_weekstart_sunday_first() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"13.9.\",\"Hours\":[]},{\"DayAbbrev\":\"út\",\"Date\":\"14.9.\",\"Hours\":[]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_no_dates_at_all() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"a\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"a","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_empty_days_list() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_days_missing() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_days_not_array() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":{\"po\":1}};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_hours_missing() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"a\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[],"format":"embedded"}"##);
}

#[test]
fn embedded_empty_object() {
    let html = String::from("<html><head><script>\nconst timetableData = {};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"embedded"}"##);
}

#[test]
fn embedded_day_hours_missing_or_not_array() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\"},{\"DayAbbrev\":\"út\",\"Date\":\"8.9.\",\"Hours\":\"x\"}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_braces_and_quotes_inside_strings() {
    let html = String::from("<script>var x=1;\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"Brace } { \\\\\\\"q\\\\\\\" \\\\\\\\ end\\\",\\\"theme\\\":\\\"}}}\\\"}\"}]}]}]};\nvar after = {a:1};</script>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Brace } { \"q\" \\ end","teacher":"","room":null,"group":null,"theme":"}}}","type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_non_ascii_before_marker() {
    let html = String::from("<html><head><title>Rozvrh čšřž 😀</title></head><body>ěščř</body><script>const timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"út\",\"Date\":\"8.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"Čeština 😀 | x\\\"}\"}]}]}]}</script>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":1,"dayName":"út","date":"2026-09-08","hour":1,"subject":"Čeština 😀","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_invalid_json_falls_back_to_legacy() {
    let html = String::from("<script>const timetableData = {\"Days\": [1,2,};</script><div class=\"bk-timetable-row\"><span class=\"bk-day-day\">po</span><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"Legacy\"}'></div></div></div>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":0,"subject":"Legacy","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn embedded_unclosed_object_falls_back_to_legacy() {
    let html = String::from("<script>const timetableData = {\"Days\": [</script>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn embedded_marker_without_object() {
    let html = String::from("<script>const timetableData = null; var o = {a:1};</script>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn embedded_wins_over_legacy_markup() {
    let html = String::from("<div class=\"bk-timetable-row\"><span class=\"bk-day-day\">po</span><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"Legacy\"}'></div></div></div><script>const timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[]};</script>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_marker_exact_spacing_required() {
    let html = String::from("<script>const timetableData= {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[]};</script>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn embedded_marker_must_have_single_space() {
    let html = String::from("<script>const timetableData  = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[]};</script>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn embedded_second_marker_ignored() {
    let html = String::from("<script>const timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"DayOff\":true}]};</script><script>const timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[]};</script>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":"2026-09-07","allDaysOff":true,"daysOff":[{"day":0,"date":"2026-09-07","name":""}],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_nested_objects_are_handled() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Extra\":{\"a\":{\"b\":{}}},\"Hours\":[{\"Begin\":\"8:00\",\"Extra\":{\"x\":{}},\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"N\\\",\\\"nested\\\":{\\\"a\\\":{\\\"b\\\":1}}}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"N","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_many_hours_same_slot_order() {
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"0\",\"BeginTime\":\"7:10\"},{\"Caption\":\"1\",\"BeginTime\":\"8:00\"},{\"Caption\":\"2\",\"BeginTime\":\"8:55\"},{\"Caption\":\"3\",\"BeginTime\":\"10:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"10:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"late\\\"}\"}]},{\"Begin\":\"8:00\",\"Atoms\":[{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"early\\\"}\"},{\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"early2\\\"}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":3,"subject":"late","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"early","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"early2","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1,2,3],"format":"embedded"}"##);
}

#[test]
fn embedded_numeric_fields_keep_their_js_string_value() {
    // Node passes the numbers through ("room":12,"theme":5); Lesson keeps text fields
    // as strings (its consumers need them so), so the port stores String(value).
    // Everything else is the JSON of the Node parser. See PORTING.md.
    let html = String::from("<html><head><script>\nconst timetableData = {\"Hours\":[{\"Caption\":\"1\",\"BeginTime\":\"8:00\"}],\"Days\":[{\"DayAbbrev\":\"po\",\"Date\":\"7.9.\",\"Hours\":[{\"Begin\":\"8:00\",\"Atoms\":[{\"Room\":12,\"TeacherFullname\":\"T\",\"GroupsNames\":\"sk1\",\"TooltipDetails\":\"{\\\"subjecttext\\\":\\\"a\\\",\\\"room\\\":7,\\\"theme\\\":5,\\\"group\\\":3}\"}]}]}]};\nrender();</script></head></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"a","teacher":"T","room":"12","group":"1.sk","theme":"5","type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[1],"format":"embedded"}"##);
}

#[test]
fn embedded_numeric_fields_follow_js_truthiness_and_number_format() {
    // Node: Caption 0 is a valid hour (String(0) is all digits), Caption 1.0 is "1",
    // BeginTime 855 is "855" (no hour), Room 0 / theme 0 / teacher 0 are falsy,
    // the tooltip room 7.50 becomes "7.5", theme 1e21 is "1e+21".
    let html = String::from(r#"<script>const timetableData = {"Hours":[{"Caption":0,"BeginTime":"7:10"},{"Caption":1.0,"BeginTime":"8:00"},{"Caption":"2","BeginTime":855}],"Days":[{"DayAbbrev":"po","Date":"7.9.","Hours":[{"Begin":"7:10","Atoms":[{"Room":12.0,"TooltipDetails":"{\"subjecttext\":\"a\",\"theme\":0,\"teacher\":0,\"room\":\"R - x\"}"}]},{"Begin":"8:00","Atoms":[{"Room":0,"TooltipDetails":"{\"subjecttext\":\"b\",\"room\":7.50,\"theme\":1e21,\"changeinfo\":0}"}]}]}]};</script>"#);
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":0,"subject":"a","teacher":"","room":"12","group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"b","teacher":"","room":"7.5","group":null,"theme":"1e+21","type":"normal","changed":false,"changeInfo":null}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[],"hours":[0,1],"format":"embedded"}"##);
}

#[test]
fn lessons_stored_by_node_with_non_string_values_are_readable() {
    // The Node parser can store numbers where the port has strings
    // ({"teacher":9,"room":12,"type":4,"changeInfo":{"raw":6,"description":6}}).
    let stored = r#"{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"a","teacher":9,"room":12.0,"group":null,"theme":true,"type":4,"changed":true,"changeInfo":{"raw":6,"description":1e21}}"#;
    let lesson: Lesson = serde_json::from_str(stored).expect("lenient lesson");
    assert_eq!(lesson.teacher, "9");
    assert_eq!(lesson.room.as_deref(), Some("12"));
    assert_eq!(lesson.theme.as_deref(), Some("true"));
    assert_eq!(lesson.kind, "4");
    assert_eq!(lesson.change_info, Some(ChangeInfo { raw: "6".into(), description: "1e+21".into() }));
    // arrays/objects cannot be represented: empty text or None instead of an unreadable document
    let odd = r#"{"day":0,"dayName":"po","hour":1,"subject":["x"],"teacher":{"a":1},"room":[1],"type":"atom","changed":false,"changeInfo":null}"#;
    let lesson: Lesson = serde_json::from_str(odd).expect("lenient lesson");
    assert_eq!((lesson.subject.as_str(), lesson.teacher.as_str(), lesson.room, lesson.date), ("", "", None, None));
}

#[test]
fn legacy_unknown_day_name_and_uppercase() {
    let html = String::from("<html><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">PO</div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"A\"}'></div></div></div><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">so</div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"B\"}'></div></div></div><div class=\"bk-timetable-row\"><div class=\"bk-day-day\"></div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"C\"}'></div></div></div><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">  út  </div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"D\"}'></div></div></div></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"PO","date":null,"hour":0,"subject":"A","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":-1,"dayName":"so","date":null,"hour":0,"subject":"B","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":-1,"dayName":"","date":null,"hour":0,"subject":"C","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":0,"subject":"D","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn legacy_hour_is_cell_index_including_empty_cells() {
    let html = String::from("<html><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">st</div><div class=\"bk-timetable-cell\"></div><div class=\"bk-timetable-cell\"></div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"A\"}'></div><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"B\"}'></div></div><div class=\"bk-timetable-cell\"></div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"C\"}'></div></div></div></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":2,"dayName":"st","date":null,"hour":2,"subject":"A","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":null,"hour":2,"subject":"B","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":2,"dayName":"st","date":null,"hour":4,"subject":"C","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn legacy_skips_invalid_and_empty_details() {
    let html = String::from("<html><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">po</div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"A\"}'></div><div class=\"day-item-hover\" data-detail='{bad'></div><div class=\"day-item-hover\" data-detail=''></div><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"B\"}'></div></div></div><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">út</div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\"></div><div class=\"day-item-hover\" data-detail=\"\"></div><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"C\"}'></div></div></div></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":0,"subject":"A","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":0,"subject":"B","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":null,"hour":0,"subject":"C","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn legacy_non_object_json_details() {
    let html = String::from("<html><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">po</div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='[]'></div><div class=\"day-item-hover\" data-detail='\"s\"'></div><div class=\"day-item-hover\" data-detail='7'></div><div class=\"day-item-hover\" data-detail='true'></div><div class=\"day-item-hover\" data-detail='{}'></div></div></div></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":0,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":0,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":0,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":0,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":0,"subject":"","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn legacy_html_entities_in_data_detail() {
    let html = String::from("<html><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">po</div><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail=\"{&quot;subjecttext&quot;:&quot;Fyzika &amp; Chemie | x&quot;,&quot;teacher&quot;:&quot;Nov&aacute;k&quot;,&quot;room&quot;:&quot;A1&quot;}\"></div></div></div></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":0,"subject":"Fyzika & Chemie","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn legacy_multiple_days_and_nested_markup() {
    let html = String::from("<html><body><table><tr class=\"bk-timetable-row\"><td><span class=\"bk-day-day\"> po <b></b></span></td><td class=\"bk-timetable-cell\"><div><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"N|x\",\"type\":\"atom\",\"teacher\":\"T\",\"room\":\"A - B\",\"group\":\"1. sk\",\"theme\":\"th\",\"changeinfo\":\"ch\"}'></div></div></td></tr><tr class=\"bk-timetable-row\"><td><span class=\"bk-day-day\">pá</span></td><td class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"type\":\"absent\",\"InfoAbsentName\":\"volno\",\"absentinfo\":\"dnes\"}'></div></td></tr></table></body></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":0,"subject":"N","teacher":"T","room":"A - B","group":"1. sk","theme":"th","type":"atom","changed":true,"changeInfo":{"raw":"ch","description":"ch"}},{"day":4,"dayName":"pá","date":null,"hour":0,"subject":"Volno","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"dnes","description":"volno (dnes)"}}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn legacy_row_without_day_label() {
    let html = String::from("<html><div class=\"bk-timetable-row\"><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"X\"}'></div></div></div></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":-1,"dayName":"","date":null,"hour":0,"subject":"X","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn legacy_item_outside_cell_ignored() {
    let html = String::from("<html><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">po</div><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"X\"}'></div></div><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"Y\"}'></div></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn legacy_nested_cells_count_each() {
    let html = String::from("<html><div class=\"bk-timetable-row\"><div class=\"bk-day-day\">po</div><div class=\"bk-timetable-cell\"><div class=\"bk-timetable-cell\"><div class=\"day-item-hover\" data-detail='{\"subjecttext\":\"X\"}'></div></div></div></div></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":0,"subject":"X","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"X","teacher":"","room":null,"group":null,"theme":null,"type":"normal","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn page_empty_and_garbage() {
    let html = String::from("");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn page_whitespace_only() {
    let html = String::from("   \n\t ");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn page_login_html() {
    let html = String::from("<html><body><h1>Přihlášení</h1></body></html>");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn page_plain_text() {
    let html = String::from("timetableData");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn page_fixture_embedded_new_year_now() {
    let html = fixture("timetable-embedded.html");
    check_page(&html, "2026-12-31T12:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":0,"subject":"Dopravní telematika","teacher":"Ing. Bc. Jan Vzorek MBA","room":"A104","group":null,"theme":"Úvod, seznámení s náplní předmětu","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Dopravní telematika","teacher":"Ing. Bc. Jan Vzorek MBA","room":"A104","group":null,"theme":"Úvod, seznámení s náplní předmětu","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":2,"subject":"Anglický jazyk","teacher":"Lee Sample","room":"A205","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":2,"subject":"Anglický jazyk","teacher":"Mgr. Michala Ukázková","room":"A211","group":"2.sk","theme":"Review grammar","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":3,"subject":"Telekomunikace a sítě","teacher":"Mgr. Miroslav Testovský","room":"D121","group":null,"theme":"směrování mezi sítěmi","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":4,"subject":"Umělá inteligence","teacher":"Ing. Radim Příkladovič Ph.D.","room":"A207","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Přesun z  7.9., 13:25: UI, Příkladovič Radim, A207","description":"Přesun z  7.9., 13:25: UI, Příkladovič Radim, A207"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":5,"subject":"Modelování a aditivní technologie","teacher":"Ing. Dagmar Pokusná","room":"E123","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":5,"subject":"MOD","teacher":"V. Vzorová","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, Vzorová Věra)","description":"Zrušeno (MOD, Vzorová Věra)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":6,"subject":"Modelování a aditivní technologie","teacher":"Ing. Dagmar Pokusná","room":"E123","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":6,"subject":"MOD","teacher":"V. Vzorová","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, Vzorová Věra)","description":"Zrušeno (MOD, Vzorová Věra)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":7,"subject":"UI","teacher":"R. Příkladovič","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Přesun na 7.9., 10:50 (UI, Příkladovič Radim)","description":"Přesun na 7.9., 10:50 (UI, Příkladovič Radim)"}},{"day":1,"dayName":"út","date":"2026-09-08","hour":1,"subject":"Občanská nauka","teacher":"Mgr. Karel Smyšlený","room":"A210","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":2,"subject":"Doprava a logistika","teacher":"Ing. Věra Vzorová","room":"A104","group":"vol","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":2,"subject":"Seminář z fyziky","teacher":"Ing. Bc. Jitka Šablonová Ph.D.","room":"A208","group":"sem","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":3,"subject":"Matematika","teacher":"Ing. Jana Cvičná","room":"A209","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":4,"subject":"Matematika","teacher":"Ing. Jana Cvičná","room":"A209","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":5,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":6,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":7,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":8,"subject":"Tělesná výchova","teacher":"Mgr. Hana Náčrtová","room":"A125","group":"xtvd","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":9,"subject":"Tělesná výchova","teacher":"Mgr. Hana Náčrtová","room":"A125","group":"xtvd","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-09-10","hour":1,"subject":"Exkurze","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"celý den","description":"exkurze (celý den)"}}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[{"day":2,"date":"2026-09-09","name":"ředitelské volno"}],"hours":[0,1,2,3,4,5,6,7,8,9,10,11],"format":"embedded"}"##);
}

#[test]
fn page_fixture_embedded_july_now() {
    let html = fixture("timetable-embedded.html");
    check_page(&html, "2026-07-01T00:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":0,"subject":"Dopravní telematika","teacher":"Ing. Bc. Jan Vzorek MBA","room":"A104","group":null,"theme":"Úvod, seznámení s náplní předmětu","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Dopravní telematika","teacher":"Ing. Bc. Jan Vzorek MBA","room":"A104","group":null,"theme":"Úvod, seznámení s náplní předmětu","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":2,"subject":"Anglický jazyk","teacher":"Lee Sample","room":"A205","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":2,"subject":"Anglický jazyk","teacher":"Mgr. Michala Ukázková","room":"A211","group":"2.sk","theme":"Review grammar","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":3,"subject":"Telekomunikace a sítě","teacher":"Mgr. Miroslav Testovský","room":"D121","group":null,"theme":"směrování mezi sítěmi","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":4,"subject":"Umělá inteligence","teacher":"Ing. Radim Příkladovič Ph.D.","room":"A207","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Přesun z  7.9., 13:25: UI, Příkladovič Radim, A207","description":"Přesun z  7.9., 13:25: UI, Příkladovič Radim, A207"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":5,"subject":"Modelování a aditivní technologie","teacher":"Ing. Dagmar Pokusná","room":"E123","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":5,"subject":"MOD","teacher":"V. Vzorová","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, Vzorová Věra)","description":"Zrušeno (MOD, Vzorová Věra)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":6,"subject":"Modelování a aditivní technologie","teacher":"Ing. Dagmar Pokusná","room":"E123","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":6,"subject":"MOD","teacher":"V. Vzorová","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, Vzorová Věra)","description":"Zrušeno (MOD, Vzorová Věra)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":7,"subject":"UI","teacher":"R. Příkladovič","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Přesun na 7.9., 10:50 (UI, Příkladovič Radim)","description":"Přesun na 7.9., 10:50 (UI, Příkladovič Radim)"}},{"day":1,"dayName":"út","date":"2026-09-08","hour":1,"subject":"Občanská nauka","teacher":"Mgr. Karel Smyšlený","room":"A210","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":2,"subject":"Doprava a logistika","teacher":"Ing. Věra Vzorová","room":"A104","group":"vol","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":2,"subject":"Seminář z fyziky","teacher":"Ing. Bc. Jitka Šablonová Ph.D.","room":"A208","group":"sem","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":3,"subject":"Matematika","teacher":"Ing. Jana Cvičná","room":"A209","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":4,"subject":"Matematika","teacher":"Ing. Jana Cvičná","room":"A209","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":5,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":6,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":7,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":8,"subject":"Tělesná výchova","teacher":"Mgr. Hana Náčrtová","room":"A125","group":"xtvd","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":9,"subject":"Tělesná výchova","teacher":"Mgr. Hana Náčrtová","room":"A125","group":"xtvd","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-09-10","hour":1,"subject":"Exkurze","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"celý den","description":"exkurze (celý den)"}}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[{"day":2,"date":"2026-09-09","name":"ředitelské volno"}],"hours":[0,1,2,3,4,5,6,7,8,9,10,11],"format":"embedded"}"##);
}

#[test]
fn page_fixture_embedded_next_year_now() {
    let html = fixture("timetable-embedded.html");
    check_page(&html, "2027-09-01T00:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2027-09-07","hour":0,"subject":"Dopravní telematika","teacher":"Ing. Bc. Jan Vzorek MBA","room":"A104","group":null,"theme":"Úvod, seznámení s náplní předmětu","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-09-07","hour":1,"subject":"Dopravní telematika","teacher":"Ing. Bc. Jan Vzorek MBA","room":"A104","group":null,"theme":"Úvod, seznámení s náplní předmětu","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-09-07","hour":2,"subject":"Anglický jazyk","teacher":"Lee Sample","room":"A205","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-09-07","hour":2,"subject":"Anglický jazyk","teacher":"Mgr. Michala Ukázková","room":"A211","group":"2.sk","theme":"Review grammar","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-09-07","hour":3,"subject":"Telekomunikace a sítě","teacher":"Mgr. Miroslav Testovský","room":"D121","group":null,"theme":"směrování mezi sítěmi","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-09-07","hour":4,"subject":"Umělá inteligence","teacher":"Ing. Radim Příkladovič Ph.D.","room":"A207","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Přesun z  7.9., 13:25: UI, Příkladovič Radim, A207","description":"Přesun z  7.9., 13:25: UI, Příkladovič Radim, A207"}},{"day":0,"dayName":"po","date":"2027-09-07","hour":5,"subject":"Modelování a aditivní technologie","teacher":"Ing. Dagmar Pokusná","room":"E123","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-09-07","hour":5,"subject":"MOD","teacher":"V. Vzorová","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, Vzorová Věra)","description":"Zrušeno (MOD, Vzorová Věra)"}},{"day":0,"dayName":"po","date":"2027-09-07","hour":6,"subject":"Modelování a aditivní technologie","teacher":"Ing. Dagmar Pokusná","room":"E123","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2027-09-07","hour":6,"subject":"MOD","teacher":"V. Vzorová","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, Vzorová Věra)","description":"Zrušeno (MOD, Vzorová Věra)"}},{"day":0,"dayName":"po","date":"2027-09-07","hour":7,"subject":"UI","teacher":"R. Příkladovič","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Přesun na 7.9., 10:50 (UI, Příkladovič Radim)","description":"Přesun na 7.9., 10:50 (UI, Příkladovič Radim)"}},{"day":1,"dayName":"út","date":"2027-09-08","hour":1,"subject":"Občanská nauka","teacher":"Mgr. Karel Smyšlený","room":"A210","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-09-08","hour":2,"subject":"Doprava a logistika","teacher":"Ing. Věra Vzorová","room":"A104","group":"vol","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-09-08","hour":2,"subject":"Seminář z fyziky","teacher":"Ing. Bc. Jitka Šablonová Ph.D.","room":"A208","group":"sem","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-09-08","hour":3,"subject":"Matematika","teacher":"Ing. Jana Cvičná","room":"A209","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-09-08","hour":4,"subject":"Matematika","teacher":"Ing. Jana Cvičná","room":"A209","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-09-08","hour":5,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-09-08","hour":6,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-09-08","hour":7,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-09-08","hour":8,"subject":"Tělesná výchova","teacher":"Mgr. Hana Náčrtová","room":"A125","group":"xtvd","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2027-09-08","hour":9,"subject":"Tělesná výchova","teacher":"Mgr. Hana Náčrtová","room":"A125","group":"xtvd","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2027-09-10","hour":1,"subject":"Exkurze","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"celý den","description":"exkurze (celý den)"}}],"weekStart":"2027-09-06","allDaysOff":false,"daysOff":[{"day":2,"date":"2027-09-09","name":"ředitelské volno"}],"hours":[0,1,2,3,4,5,6,7,8,9,10,11],"format":"embedded"}"##);
}

#[test]
fn page_fixture_embedded_main() {
    let html = fixture("timetable-embedded.html");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":"2026-09-07","hour":0,"subject":"Dopravní telematika","teacher":"Ing. Bc. Jan Vzorek MBA","room":"A104","group":null,"theme":"Úvod, seznámení s náplní předmětu","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":1,"subject":"Dopravní telematika","teacher":"Ing. Bc. Jan Vzorek MBA","room":"A104","group":null,"theme":"Úvod, seznámení s náplní předmětu","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":2,"subject":"Anglický jazyk","teacher":"Lee Sample","room":"A205","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":2,"subject":"Anglický jazyk","teacher":"Mgr. Michala Ukázková","room":"A211","group":"2.sk","theme":"Review grammar","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":3,"subject":"Telekomunikace a sítě","teacher":"Mgr. Miroslav Testovský","room":"D121","group":null,"theme":"směrování mezi sítěmi","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":4,"subject":"Umělá inteligence","teacher":"Ing. Radim Příkladovič Ph.D.","room":"A207","group":null,"theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Přesun z  7.9., 13:25: UI, Příkladovič Radim, A207","description":"Přesun z  7.9., 13:25: UI, Příkladovič Radim, A207"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":5,"subject":"Modelování a aditivní technologie","teacher":"Ing. Dagmar Pokusná","room":"E123","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":5,"subject":"MOD","teacher":"V. Vzorová","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, Vzorová Věra)","description":"Zrušeno (MOD, Vzorová Věra)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":6,"subject":"Modelování a aditivní technologie","teacher":"Ing. Dagmar Pokusná","room":"E123","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":"2026-09-07","hour":6,"subject":"MOD","teacher":"V. Vzorová","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Zrušeno (MOD, Vzorová Věra)","description":"Zrušeno (MOD, Vzorová Věra)"}},{"day":0,"dayName":"po","date":"2026-09-07","hour":7,"subject":"UI","teacher":"R. Příkladovič","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Přesun na 7.9., 10:50 (UI, Příkladovič Radim)","description":"Přesun na 7.9., 10:50 (UI, Příkladovič Radim)"}},{"day":1,"dayName":"út","date":"2026-09-08","hour":1,"subject":"Občanská nauka","teacher":"Mgr. Karel Smyšlený","room":"A210","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":2,"subject":"Doprava a logistika","teacher":"Ing. Věra Vzorová","room":"A104","group":"vol","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":2,"subject":"Seminář z fyziky","teacher":"Ing. Bc. Jitka Šablonová Ph.D.","room":"A208","group":"sem","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":3,"subject":"Matematika","teacher":"Ing. Jana Cvičná","room":"A209","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":4,"subject":"Matematika","teacher":"Ing. Jana Cvičná","room":"A209","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":5,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":6,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":7,"subject":"Databázové systémy","teacher":"Ing. Kamila Návrhová","room":"A312","group":"2.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":8,"subject":"Tělesná výchova","teacher":"Mgr. Hana Náčrtová","room":"A125","group":"xtvd","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"út","date":"2026-09-08","hour":9,"subject":"Tělesná výchova","teacher":"Mgr. Hana Náčrtová","room":"A125","group":"xtvd","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"čt","date":"2026-09-10","hour":1,"subject":"Exkurze","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"celý den","description":"exkurze (celý den)"}}],"weekStart":"2026-09-07","allDaysOff":false,"daysOff":[{"day":2,"date":"2026-09-09","name":"ředitelské volno"}],"hours":[0,1,2,3,4,5,6,7,8,9,10,11],"format":"embedded"}"##);
}

#[test]
fn page_fixture_legacy() {
    let html = fixture("timetable-sample.html");
    check_page(&html, "2026-09-08T10:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Nováková Jana","room":"A12","group":null,"theme":"Rovnice","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Programování","teacher":"Příkladovič Radim","room":"IT1","group":"1. sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Programování","teacher":"Dvořák Petr","room":"IT2","group":"2. sk","theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování: Dvořák Petr za Malý Jan","description":"Suplování: Dvořák Petr za Malý Jan"}},{"day":0,"dayName":"po","date":null,"hour":3,"subject":"Fyzika","teacher":"T. Horák","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Vyjmuto z rozvrhu (Fyzika, Ing. Horák Tomáš)","description":"Vyjmuto z rozvrhu (Fyzika, Ing. Horák Tomáš)"}},{"day":0,"dayName":"po","date":null,"hour":4,"subject":"Exkurze","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"celý den","description":"exkurze (celý den)"}},{"day":1,"dayName":"út","date":null,"hour":0,"subject":"Tělesná výchova","teacher":"Svoboda Karel","room":"TV","group":"TVk1","theme":null,"type":"atom","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn page_fixture_legacy_ignores_now() {
    let html = fixture("timetable-sample.html");
    check_page(&html, "2031-01-01T00:00:00Z", r##"{"lessons":[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Matematika","teacher":"Nováková Jana","room":"A12","group":null,"theme":"Rovnice","type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Programování","teacher":"Příkladovič Radim","room":"IT1","group":"1. sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Programování","teacher":"Dvořák Petr","room":"IT2","group":"2. sk","theme":null,"type":"atom","changed":true,"changeInfo":{"raw":"Suplování: Dvořák Petr za Malý Jan","description":"Suplování: Dvořák Petr za Malý Jan"}},{"day":0,"dayName":"po","date":null,"hour":3,"subject":"Fyzika","teacher":"T. Horák","room":null,"group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Vyjmuto z rozvrhu (Fyzika, Ing. Horák Tomáš)","description":"Vyjmuto z rozvrhu (Fyzika, Ing. Horák Tomáš)"}},{"day":0,"dayName":"po","date":null,"hour":4,"subject":"Exkurze","teacher":"","room":null,"group":null,"theme":null,"type":"absent","changed":true,"changeInfo":{"raw":"celý den","description":"exkurze (celý den)"}},{"day":1,"dayName":"út","date":null,"hour":0,"subject":"Tělesná výchova","teacher":"Svoboda Karel","room":"TV","group":"TVk1","theme":null,"type":"atom","changed":false,"changeInfo":null}],"weekStart":null,"allDaysOff":false,"daysOff":[],"hours":[],"format":"legacy"}"##);
}

#[test]
fn ar_key_trim_and_case_insensitive() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"  MAT ","teacher":" novák ","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Fyz","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"  MAT ","teacher":" novák ","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Fyz","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_group_spellings_match() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":"sk1 - 1. skupina","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Mat","teacher":"Novák","room":"A1","group":"celá třída","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":3,"subject":"Mat","teacher":"Novák","room":"A1","group":"TVk1","theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":3,"subject":"Mat","teacher":"Novák","room":"A1","group":"tvk1","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":4,"subject":"Mat","teacher":"Novák","room":"A1","group":"2. sk","theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":"sk1 - 1. skupina","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Mat","teacher":"Novák","room":"A1","group":"celá třída","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":3,"subject":"Mat","teacher":"Novák","room":"A1","group":"TVk1","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":4,"subject":"Mat","teacher":"Novák","room":"A1","group":"2. sk","theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_whole_class_vs_group_differs() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":"1.sk","theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":"1.sk","theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_removed_in_permanent_never_copied() {
    check_add_removed(r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, Some("2026-11-02"), r##"[]"##, r##"[{"day":0,"dayName":"po","date":"2026-11-02","hour":2,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_actual_removed_dropped_even_if_matching() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":null}]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_actual_removed_kept_when_permanent_empty() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":null}]"##, r##"[]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":null}]"##);
}

#[test]
fn ar_permanent_none_in_rust_is_empty() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[]"##, Some("2026-11-02"), r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##);
}

#[test]
fn ar_actual_absent_counts_as_present() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"absent","changed":false,"changeInfo":null}]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"absent","changed":false,"changeInfo":null}]"##);
}

#[test]
fn ar_order_non_removed_then_removed() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":5,"subject":"Z","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"A","teacher":"x","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":9,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":false,"changeInfo":null}]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":3,"subject":"P3","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"P2","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":5,"subject":"Z","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"A","teacher":"x","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":3,"subject":"P3","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"P2","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_duplicates_in_permanent_all_added() {
    check_add_removed(r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_copied_lesson_keeps_other_fields() {
    check_add_removed(r##"[]"##, r##"[{"day":1,"dayName":"út","date":"2020-01-01","hour":1,"subject":"Mat","teacher":"Novák","room":"R","group":"1. sk","theme":"Th","type":"atom","changed":false,"changeInfo":{"raw":"old","description":"old"}}]"##, Some("2026-11-02"), r##"[]"##, r##"[{"day":1,"dayName":"út","date":"2026-11-03","hour":1,"subject":"Mat","teacher":"Novák","room":"R","group":"1. sk","theme":"Th","type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_date_from_weekstart_each_day() {
    check_add_removed(r##"[]"##, r##"[{"day":0,"dayName":"x","date":null,"hour":1,"subject":"S0","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"x","date":null,"hour":1,"subject":"S1","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"x","date":null,"hour":1,"subject":"S2","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":3,"dayName":"x","date":null,"hour":1,"subject":"S3","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":4,"dayName":"x","date":null,"hour":1,"subject":"S4","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, Some("2026-12-28"), r##"[]"##, r##"[{"day":0,"dayName":"x","date":"2026-12-28","hour":1,"subject":"S0","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":1,"dayName":"x","date":"2026-12-29","hour":1,"subject":"S1","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":2,"dayName":"x","date":"2026-12-30","hour":1,"subject":"S2","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":3,"dayName":"x","date":"2026-12-31","hour":1,"subject":"S3","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":4,"dayName":"x","date":"2027-01-01","hour":1,"subject":"S4","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_weekstart_invalid_or_empty() {
    check_add_removed(r##"[]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, Some("garbage"), r##"[]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_weekstart_empty_string() {
    check_add_removed(r##"[]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, Some(""), r##"[]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_weekstart_null() {
    check_add_removed(r##"[]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_weekstart_leap_day() {
    check_add_removed(r##"[]"##, r##"[{"day":3,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, Some("2028-02-28"), r##"[]"##, r##"[{"day":3,"dayName":"po","date":"2028-03-02","hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_negative_day_gets_no_date() {
    check_add_removed(r##"[]"##, r##"[{"day":-1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, Some("2026-11-02"), r##"[]"##, r##"[{"day":-1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_days_off_skipped() {
    check_add_removed(r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"po","date":null,"hour":1,"subject":"B","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":2,"dayName":"po","date":null,"hour":1,"subject":"C","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, Some("2026-11-02"), r##"[{"day":1,"date":"2026-11-03","name":"x"},{"day":1,"date":null,"name":"dup"}]"##, r##"[{"day":0,"dayName":"po","date":"2026-11-02","hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}},{"day":2,"dayName":"po","date":"2026-11-04","hour":1,"subject":"C","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_days_off_without_weekstart() {
    check_add_removed(r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"po","date":null,"hour":1,"subject":"B","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[{"day":0,"date":null,"name":""}]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"B","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_days_off_all_days() {
    check_add_removed(r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"po","date":null,"hour":1,"subject":"B","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[{"day":0,"date":null,"name":""},{"day":1,"date":null,"name":""}]"##, r##"[]"##);
}

#[test]
fn ar_days_off_do_not_filter_actual() {
    check_add_removed(r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Kept","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[]"##, None, r##"[{"day":1,"date":null,"name":""}]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Kept","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##);
}

#[test]
fn ar_actual_has_day_off_lessons_unchanged() {
    check_add_removed(r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Kept","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Other","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[{"day":1,"date":null,"name":""}]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Kept","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##);
}

#[test]
fn ar_empty_both() {
    check_add_removed(r##"[]"##, r##"[]"##, None, r##"[]"##, r##"[]"##);
}

#[test]
fn ar_teacher_empty_matches_empty() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"X","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"X","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_hour_distinguishes() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":2,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_day_distinguishes() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":1,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":null,"theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}

#[test]
fn ar_group_filter_kind_unknown_group_kept_verbatim() {
    check_add_removed(r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":"XTVD","theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":"xtvd","theme":null,"type":"atom","changed":false,"changeInfo":null}]"##, None, r##"[]"##, r##"[{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":"XTVD","theme":null,"type":"atom","changed":false,"changeInfo":null},{"day":0,"dayName":"po","date":null,"hour":1,"subject":"Mat","teacher":"Novák","room":"A1","group":"xtvd","theme":null,"type":"removed","changed":true,"changeInfo":{"raw":"Hodina odpadla","description":"Hodina odpadla"}}]"##);
}


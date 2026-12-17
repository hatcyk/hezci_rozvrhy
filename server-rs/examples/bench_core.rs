//! Core-computation benchmark: `bench_core <case> <iterations>`.
//! Counterpart of `tools/bench/core.js`; both must do the same work and report the same checksum.
//! Prints one JSON line. Time is measured inside the process around the loop only.

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Instant;

use chrono::{DateTime, Utc};
use lepsi_rozvrh_server::aggregates::{
    TimetableSnapshot as AggSnapshot, build_changes_aggregate, build_free_rooms_aggregate, stable_stringify,
};
use lepsi_rozvrh_server::bakalari_parser::{ChangeInfo, Lesson, TimetablePage, parse_timetable_page};
use lepsi_rozvrh_server::change_detector::{
    Change, DetectOptions, create_change_summary, create_detailed_change_summary, detect_timetable_changes,
};
use lepsi_rozvrh_server::ical::{
    Schedule, ScheduleSource, TimetableRef, TimetableSnapshot as IcalSnapshot, build_calendar,
};
use serde_json::json;
use sha2::{Digest, Sha256};

fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("test").join("fixtures").join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-09-08T10:00:00Z").map(|d| d.with_timezone(&Utc)).unwrap_or_default()
}

/// Deterministic modification, rule by lesson index i (same in core.js):
/// i%30==0 room changed, i%30==10 removed, i%30==20 teacher changed.
fn modified(lessons: &[Lesson]) -> Vec<Lesson> {
    let mut out = lessons.to_vec();
    for (i, l) in out.iter_mut().enumerate() {
        match i % 30 {
            0 => {
                let old = l.room.clone().unwrap_or_default();
                l.room = Some("Z9".to_string());
                l.changed = true;
                l.change_info = Some(ChangeInfo { raw: format!("room {old}"), description: format!("Změna učebny z {old}") });
            }
            10 => {
                l.kind = "removed".to_string();
                l.changed = true;
                l.change_info = Some(ChangeInfo { raw: "removed".to_string(), description: "Vyučování odpadá".to_string() });
            }
            20 => {
                let old = l.teacher.clone();
                l.teacher = "Nový Učitel".to_string();
                l.changed = true;
                l.change_info = Some(ChangeInfo { raw: format!("teacher {old}"), description: format!("Suplování za {old}") });
            }
            _ => {}
        }
    }
    out
}

fn snapshots(page: &TimetablePage, new: &[Lesson]) -> Vec<AggSnapshot> {
    (0..130)
        .map(|i| AggSnapshot {
            id: format!("id{i}"),
            name: format!("T{:03}", (i * 7) % 130),
            week_start: page.week_start.clone(),
            lessons: new.iter().enumerate().filter(|(j, _)| (j + i) % 3 != 0).map(|(_, l)| l.clone()).collect(),
        })
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: bench_core <case> <iterations>");
        std::process::exit(2);
    }
    let case = args[1].as_str();
    let iterations: u64 = args[2].parse().unwrap_or_else(|_| {
        eprintln!("bad iterations");
        std::process::exit(2);
    });

    // Setup (not timed). Only what the case needs, so a cold run does not pay for the others.
    let now = now();
    let sample = if case == "parse_sample" { fixture("timetable-sample.html") } else { String::new() };
    let embedded = fixture("timetable-embedded.html");
    let needs_page = matches!(case, "detect_changes" | "summaries" | "aggregates" | "ical");
    let page = if needs_page {
        parse_timetable_page(&embedded, now)
    } else {
        parse_timetable_page("", now)
    };
    let old = page.lessons.clone();
    let new = if needs_page { modified(&old) } else { Vec::new() };
    let meta = json!({"type": "Class", "id": "3A", "name": "3.A", "scheduleType": "Actual"});
    let opts = DetectOptions::default();
    let changes: Vec<Change> = if case == "summaries" {
        detect_timetable_changes(&old, &new, &meta, &opts, now)
    } else {
        Vec::new()
    };
    let snaps = if case == "aggregates" { snapshots(&page, &new) } else { Vec::new() };
    let ical_snap = IcalSnapshot {
        data: new.clone(),
        week_start: page.week_start.clone(),
        days_off: page.days_off.clone(),
        last_update: Some("2026-09-08T08:00:00Z".to_string()),
    };
    let timetable = TimetableRef { kind: "Class", id: "3A", name: Some("3.A") };
    let sources = [
        ScheduleSource { schedule: Schedule::Actual, snapshot: &ical_snap },
        ScheduleSource { schedule: Schedule::Next, snapshot: &ical_snap },
    ];
    let mut sha = None;

    let mut checksum: u64 = 0;
    let start = Instant::now();
    for _ in 0..iterations {
        match case {
            "parse_sample" => {
                checksum += black_box(parse_timetable_page(black_box(&sample), now)).lessons.len() as u64;
            }
            "parse_embedded" => {
                checksum += black_box(parse_timetable_page(black_box(&embedded), now)).lessons.len() as u64;
            }
            "parse_school" => {
                for _ in 0..390 {
                    checksum += black_box(parse_timetable_page(black_box(&embedded), now)).lessons.len() as u64;
                }
            }
            "detect_changes" => {
                checksum += black_box(detect_timetable_changes(black_box(&old), black_box(&new), &meta, &opts, now)).len() as u64;
            }
            "summaries" => {
                let a = create_change_summary(black_box(&changes));
                let b = create_detailed_change_summary(black_box(&changes), 2500);
                checksum += (black_box(a).len() + black_box(b).len()) as u64;
            }
            "aggregates" => {
                let c = build_changes_aggregate(black_box(&snaps), "2026-09-08T10:00:00.000Z");
                let f = build_free_rooms_aggregate(black_box(&snaps), "2026-09-08T10:00:00.000Z", &page.hours);
                let cs = stable_stringify(&serde_json::to_value(&c).unwrap_or_default());
                let fs = stable_stringify(&serde_json::to_value(&f).unwrap_or_default());
                checksum += (cs.len() + fs.len()) as u64;
            }
            "ical" => {
                let text = build_calendar(&timetable, black_box(&sources), &[], now, None);
                checksum += text.len() as u64;
                if sha.is_none() {
                    sha = Some(hex::encode(Sha256::digest(text.as_bytes())));
                }
            }
            other => {
                eprintln!("unknown case {other}");
                std::process::exit(2);
            }
        }
    }
    let elapsed = start.elapsed();
    black_box(checksum);
    let total_ms = elapsed.as_secs_f64() * 1000.0;
    let per_op_us = if iterations > 0 { elapsed.as_secs_f64() * 1e6 / iterations as f64 } else { 0.0 };
    let mut out = json!({"runtime": "rust", "case": case, "iterations": iterations,
        "total_ms": total_ms, "per_op_us": per_op_us, "checksum": checksum});
    if let Some(s) = sha {
        out["sha256"] = json!(s);
    }
    println!("{out}");
}

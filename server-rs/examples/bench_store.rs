//! Store benchmark: `bench_store [rounds]` (default 5).
//! The operations the server does on its documents, timed on `MemoryStore` and on `SqliteStore`
//! (a file in a temporary directory, opened as in production). Prints one JSON line per
//! (store, case, round) and one line with the size of the database. No network.

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use lepsi_rozvrh_server::sqlite_store::SqliteStore;
use lepsi_rozvrh_server::store::{MemoryStore, Op, Precondition, Query, Store, Write};
use serde_json::{Value, json};

const CLASSES: usize = 30;
const TEACHERS: usize = 60;
const ROOMS: usize = 40;
const USERS: usize = 200;
const LESSONS: usize = 30;

const DAYS: [&str; 5] = ["Po", "Út", "St", "Čt", "Pá"];

fn lesson(i: usize, seed: usize) -> Value {
    json!({
        "day": i % 5,
        "dayName": DAYS[i % 5],
        "hour": i / 5,
        "subject": format!("Předmět {}", (i + seed) % 14),
        "subjectText": format!("Dlouhý název předmětu číslo {}", (i + seed) % 14),
        "teacher": format!("Učitel {}", (i * 7 + seed) % TEACHERS),
        "room": format!("{}", 100 + (i * 3 + seed) % ROOMS),
        "group": if i.is_multiple_of(4) { "1.sk" } else { "" },
        "theme": "Opakování učiva a procvičování příkladů z minulé hodiny",
        "type": "normal",
        "changed": i.is_multiple_of(11),
        "changeInfo": if i.is_multiple_of(11) { json!({ "description": "Suplování: přesun do jiné učebny" }) } else { Value::Null },
    })
}

fn timetable(kind: &str, id: &str, schedule: &str, seed: usize) -> Value {
    json!({
        "type": kind,
        "id": id,
        "name": format!("{kind} {id}"),
        "scheduleType": schedule,
        "weekStart": "2026-09-07",
        "daysOff": [],
        "data": (0..LESSONS).map(|i| lesson(i, seed)).collect::<Vec<_>>(),
        "lessonCount": LESSONS,
        "lastUpdate": "2026-09-08T09:55:00.000Z",
    })
}

fn user(i: usize) -> Value {
    json!({
        "tokens": [format!("bench-device-{i}")],
        "notificationsEnabled": !i.is_multiple_of(4),
        "createdAt": "2026-09-01T08:00:00.000Z",
        "counter": 0,
        "preferences": {
            "watchedTimetables": [
                { "type": "Class", "id": format!("C{:02}", i % CLASSES), "name": "třída", "scheduleType": "Actual", "groupFilters": ["1.sk"] },
                { "type": "Teacher", "id": format!("T{:02}", i % TEACHERS), "name": "učitel", "scheduleType": "Actual", "groupFilters": [] },
            ],
            "favoriteTimetables": [
                { "type": "Class", "id": format!("C{:02}", i % CLASSES), "name": "třída" },
                { "type": "Room", "id": format!("R{:02}", i % ROOMS), "name": "učebna" },
            ],
            "notificationTypes": { "systemStatus": false },
        },
    })
}

fn user_path(i: usize) -> String {
    format!("users/anon-0b7f6c1e-8a1d-4c3b-9f2e-{i:012x}")
}

/// Every timetable document of a school: 130 timetables in 3 schedules.
fn timetables(seed: usize) -> Vec<Write> {
    let mut writes = Vec::new();
    let kinds = [("Class", "C", CLASSES), ("Teacher", "T", TEACHERS), ("Room", "R", ROOMS)];
    for (kind, prefix, count) in kinds {
        for n in 0..count {
            let id = format!("{prefix}{n:02}");
            for schedule in ["Actual", "Permanent", "Next"] {
                writes.push(Write::Set {
                    path: format!("timetables/{kind}_{id}_{schedule}"),
                    data: timetable(kind, &id, schedule, seed + n),
                    merge: false,
                });
            }
        }
    }
    writes
}

async fn fill(store: &dyn Store) {
    store.batch(timetables(0)).await.expect("timetables");
    let users = (0..USERS).map(|i| Write::Set { path: user_path(i), data: user(i), merge: false }).collect();
    store.batch(users).await.expect("users");
}

/// One case: its name, how many operations one round does, and the round itself.
async fn round(store: &dyn Store, case: &str, iterations: usize) {
    match case {
        // GET /api/data/timetables/...: one timetable
        "read_timetable" => {
            for i in 0..iterations {
                let path = format!("timetables/Class_C{:02}_Actual", i % CLASSES);
                black_box(store.get_doc(&path).await.expect("read"));
            }
        }
        // every signed-in request: the user's document
        "read_user" => {
            for i in 0..iterations {
                black_box(store.get_doc(&user_path(i % USERS)).await.expect("read"));
            }
        }
        // the notification job: users with notifications on
        "list_users" => {
            for _ in 0..iterations {
                let query = Query::new().filter("notificationsEnabled", Op::Eq, json!(true));
                black_box(store.list("users", query).await.expect("list"));
            }
        }
        // the aggregates of a prefetch run: every timetable
        "list_timetables" => {
            for _ in 0..iterations {
                black_box(store.list("timetables", Query::new()).await.expect("list"));
            }
        }
        // saving the favourites: a merge into the user's document
        "write_user" => {
            for i in 0..iterations {
                let fields = json!({ "preferences": { "favoriteTimetables": [{ "type": "Class", "id": format!("C{:02}", i % CLASSES), "name": "třída" }] } });
                store.set_merge(&user_path(i % USERS), fields).await.expect("write");
            }
        }
        // a read-modify-write guarded by the version (subscribing a device, the job locks)
        "transaction" => {
            for i in 0..iterations {
                let path = user_path(i % USERS);
                let doc = store.get_doc(&path).await.expect("read").expect("user");
                let next = doc.data["counter"].as_i64().unwrap_or(0) + 1;
                let write = Write::Update { path: path.clone(), fields: json!({ "counter": next }) };
                let ok = store.commit(vec![write], vec![Precondition { path, version: Some(doc.version) }]).await.expect("commit");
                assert!(ok, "nobody else writes");
            }
        }
        // a prefetch run that found every timetable changed: 390 documents in one commit
        "write_timetables" => {
            for i in 0..iterations {
                store.batch(timetables(i + 1)).await.expect("batch");
            }
        }
        other => panic!("unknown case {other}"),
    }
}

const CASES: &[(&str, usize)] = &[
    ("read_timetable", 20_000),
    ("read_user", 20_000),
    ("list_users", 400),
    ("list_timetables", 40),
    ("write_user", 4_000),
    ("transaction", 4_000),
    ("write_timetables", 10),
];

fn main() {
    let rounds: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(5);
    let dir = tempfile::tempdir().expect("temporary directory");
    let file = dir.path().join("bench.db");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime");

    runtime.block_on(async {
        let stores: Vec<(&str, Arc<dyn Store>)> = vec![
            ("memory", Arc::new(MemoryStore::new())),
            ("sqlite", Arc::new(SqliteStore::open(&file).expect("database"))),
        ];
        for (_, store) in &stores {
            fill(store.as_ref()).await;
        }
        for r in 0..=rounds {
            for (case, iterations) in CASES {
                for (name, store) in &stores {
                    let started = Instant::now();
                    round(store.as_ref(), case, *iterations).await;
                    let total = started.elapsed().as_secs_f64();
                    // round 0 warms the caches and is not reported
                    if r > 0 {
                        println!(
                            "{}",
                            json!({ "kind": "op", "store": name, "case": case, "round": r, "iterations": iterations,
                                    "total_ms": total * 1e3, "per_op_us": total * 1e6 / *iterations as f64 })
                        );
                    }
                }
            }
        }
    });

    let size = |suffix: &str| {
        let mut name = file.clone().into_os_string();
        name.push(suffix);
        std::fs::metadata(name).map(|m| m.len()).unwrap_or(0)
    };
    println!(
        "{}",
        json!({ "kind": "size", "documents": 3 * (CLASSES + TEACHERS + ROOMS) + USERS,
                "database_bytes": size(""), "wal_bytes": size("-wal"), "shm_bytes": size("-shm") })
    );
}

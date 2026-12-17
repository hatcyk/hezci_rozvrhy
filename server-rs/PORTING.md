# Porting the Node backend to Rust

`server-rs/` is a Rust port of `index.js`, `backend/`, `routes/` and `scripts/`.
The Node sources stay in the repository as the reference: behaviour, JSON shapes,
status codes, header values, log texts and Firestore document shapes must stay the same,
so the existing frontend (`public/`) works against either server.

## Layout

| Node | Rust |
| --- | --- |
| `backend/<name>.js` | `src/<name>.rs` (dashes become underscores) |
| `routes/<name>.js` | `src/routes/<name>.rs` |
| `routes/index.js` | `src/routes/mod.rs` |
| `index.js` | `src/bin/server.rs` |
| `scripts/<name>.js` | `src/bin/<name>.rs` |
| `backend/firebase-admin-init.js` | replaced by the ports below |

## Ports (never talk to the network directly)

- `store::Store` instead of `admin.firestore()`: `get`, `set`, `set_merge`, `update`, `create`,
  `delete`, `list(collection, Query)`, `count`, `add`, `batch`, `commit(writes, preconditions)`.
  Documents are `serde_json::Value`. Firestore `FieldValue`/`Timestamp` become the helpers
  `store::server_timestamp()`, `increment`, `array_union`, `array_remove`, `delete_field`, `ts`, `as_ts`.
  `runTransaction` becomes: `get_doc` (gives `version`), decide, `commit` with a `Precondition`;
  on `Ok(false)` read again and retry (at most 5 times).
- `ports::TokenVerifier` instead of `admin.auth().verifyIdToken`.
- `ports::Messaging` instead of `admin.messaging().send`.
- `ports::HttpFetch` instead of axios (Bakaláři, GitHub API).
- `ports::Clock` instead of `new Date()` / `Date.now()`.
- `config::Config` instead of `process.env`.
- `state::AppState` carries all of them; functions take what they need
  (`&dyn Store`, `&dyn Clock`, ...) or `&AppState`.

## Rules

- Exported JS functions keep their names in snake_case (`detectChanges` -> `detect_changes`),
  exported constants in SCREAMING_SNAKE_CASE. Keep the same split into functions.
- Data that the Node code passes around as plain objects becomes a `struct` with
  `#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]` and `#[serde(rename_all = "camelCase")]`
  when its shape is fixed, otherwise `serde_json::Value`. JSON field names never change.
- Errors: `error::AppError` / `AppResult`. No `unwrap`/`expect`/`panic!` on data from outside
  (HTTP, Firestore, environment). No `unsafe`.
- Time zone: `chrono_tz::Europe::Prague`.
- Route modules export `pub fn router() -> axum::Router<AppState>`.
- Logging: `tracing::{info, warn, error}` with the same message text as the `console.*` call.
- Comments and identifiers in English; user-facing Czech texts copied exactly.
- Tests never use the network (only 127.0.0.1 mock servers), never read `.env` or any
  service-account file, and never touch production.
- Do not edit `Cargo.toml`, `src/lib.rs`, `src/routes/mod.rs` or files of other modules.
  If a dependency or a function of another module is missing, say so in your report.

## Known differences from the Node server

Deliberate: Express/V8 quirks no browser, frontend or proxy depends on, or hardening.

- Route paths are case-sensitive (`/API/CSP-REPORT` is 404): Express matches case-insensitively, but the frontend and the CSP header always use the lower-case paths.
- No ETag/304 on JSON API responses: `public/js` fetches `/api/groups` without revalidation and the service worker skips `/api/`, so nothing relies on Express' weak ETag.
- `GET /api/groups/__proto__` (`constructor`, `toString`, ...) gives `{"groups":[]}`; Node reads Object.prototype (`{"groups":{}}` or `{}`). A non-object `classGroups` (array, string) has no class entries; Node indexes it (`["x","y"]["1"]`).
- CSP report log lines escape control characters, U+2028/U+2029, bidi controls and `\` (`\n`, `\u001b`, `\\`) and cut every value, URLs and the non-string `blocked` fallback included, to 100 UTF-16 units: Node logs them raw and uncut, so one report could forge log lines.
- CSP report bodies that serde_json rejects answer 400 (Node: 204): lone surrogate escapes (`"\ud800"`), numbers beyond f64 (`1e400`, Infinity in JS), nesting deeper than 128. Browsers never send them; the report was garbage anyway.
- CSP report bodies declared as another `utf-*` charset (`utf-16`, `utf-32`) or with Content-Encoding gzip/deflate/br answer 415, like body-parser does for non-utf charsets and unknown codings; body-parser decodes these. Browsers send neither (and decompression would need a new dependency).
- Embedded Bakaláři numbers and booleans in text fields (`Room: 12`, `theme: 5`) are stored as `String(value)` (`"12"`): Node keeps the JSON number. `Lesson` fields are strings for all Rust consumers, and every JS consumer (frontend, change detector, iCal) converts with `String()` anyway. Reading lessons stored by Node accepts such numbers. Arrays/objects there (absurd input) become empty.
- Numeric `subjecttext`/`removedinfo`/`InfoAbsentName` give a lesson; Node throws a TypeError for the whole page.
- Date helpers outside the years 1000-9999 (unreachable: dates come from Bakaláři labels and the clock): Node maps years 0-99 to 1900-1999 (`Date.UTC`) and prints years unpadded (`999-12-30`, `10000-01-01`); the port keeps the year and prints chrono's `0999-12-30` / `+10000-01-01`.
- `is_cloudflare_ip` rejects IPv6 zone ids (`2606:4700::1%eth0`), which Node's `net.isIP` accepts; a socket peer address never carries one on a global address.
- `PragueTimeInfo.time` (the `pragueTime.time` of `/api/debug/lesson-reminder-status`) is `toISOString()` of the instant, what Node prints on a server in Europe/Prague; Node's zoned `Date` prints a time shifted by the Prague offset on a server in another zone.
- `stable_stringify` writes floats and integers above 2^53 the serde_json way (`1.0`, `1e+21`, exact digits) where JS writes `1`, `1e21` or a rounded value: aggregates hold only small integers and strings (tests `stringify_floats_and_exponents`, `stringify_integers_beyond_2_pow_53` deleted).
- `same_aggregate_content` compares falsy or non-object documents (`0`, `""`, `false`, arrays) by content; Node answers false for falsy ones and spreads strings/arrays into objects. Both sides are always aggregate objects or missing (test `same_aggregate_content_table_falsy_and_non_objects` deleted).
- Aggregates do not drop a snapshot without a `lessons` array: prefetch's `snapshot_from_doc` already drops such a stored timetable, and `TimetableSnapshot` is never read from JSON (test `snapshots_without_lessons_field_are_dropped_by_node` deleted).
- `infer_week_start` of dates outside the years 1000-9999: the date helper difference above (test `infer_week_start_outside` deleted).
- Change notifications never print the words `undefined`/`null`/`[object Object]`: a missing or null `hour` of a stored change is written `?.h` (Node `undefined.h`, `null.h`) and a missing subject, teacher or old value is left empty (Node `undefined - A → B`). The fcm golden tests normalise these words.
- A user's `tokens` stored as a string is one token (Node sends to each character) and non-string entries are skipped (Node sends to `null`); `groupFilters` stored as a string is that one filter (Node fails and the user gets nothing).
- A change document without `timetable`, or a user whose `watchedTimetables` is no array, does not abort the run: Node throws after the claim, so that document is never delivered and the following ones wait for the next run; the port records it as unwatched / skips that user and goes on.
- A stored change whose `day`/`hour` JS cannot turn into a number (`"Po"`) sorts like a missing one (99) in the notification texts; Node's comparator returns NaN there, an inconsistent order.
- A second `start()` of `Scheduler` / `ReminderScheduler` while it runs does nothing; Node starts another timer and every job runs twice.
- A negative `PREFETCH_CONCURRENCY` (`parseInt` gives e.g. -2) makes Node's batch loop (`i += -2`) run forever; the port uses the default 3, like for 0 or garbage.
- iCal export: lessons without an integer `day`/`hour` (only hand-edited or very old documents) sort before the others; Node's comparator gives NaN for them, so their place depends on V8's sort algorithm.
- iCal `lastUpdate` without a zone (`2026-11-04T08:15:00`, `Nov 4, 2026`) is read in Europe/Prague time; Node uses the process time zone. Prefetch always writes `toISOString()` (with `Z`).
- A stored lesson read into `Lesson` and written again (change entries) has every text field: a missing `dayName`/`subject`/... becomes `""`, a missing `date`/`room`/`group`/`theme` becomes `null`; Node copies the object without them. Documents written by the prefetch always have them.
- A `slice()` that cuts an emoji in half (run `error` at 500 UTF-16 units, reminder `error`, admin previews, GitHub messages and stat errors at 200/300) ends with U+FFFD: Node keeps the lone high surrogate, which Firestore stores as U+FFFD and `res.json` sends as the escape `\ud83d`; a Rust string cannot hold it.
- Read-modify-writes (`system/health`, the change claim, the admin dispatch slot, the legacy-ID migration) retry up to 50 times with 0-25 ms random backoff, then fail with an error that is logged or answered; Node's `runTransaction` gives up after 5, but Firestore's locks make it wait instead of losing, so ten parallel prefetch records all count in Node too.

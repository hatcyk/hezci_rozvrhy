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
  on `Ok(false)` read again and retry (`store::CONTENTION_ATTEMPTS` times, with `store::contention_backoff`).
- `ports::TokenVerifier` instead of `admin.auth().verifyIdToken`.
- `ports::Messaging` instead of `admin.messaging().send`.
- `ports::HttpFetch` instead of axios (Bakaláři, GitHub API).
- `ports::Clock` instead of `new Date()` / `Date.now()`.
- `config::Config` instead of `process.env`. `.env` is read by `dotenv.rs` with the rules of the
  `dotenv` package and merged into the `Config`, never into the process environment.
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

- API route paths are case-sensitive (`/API/CSP-REPORT` is 404, `.ICS` is no iCal route): Express matches case-insensitively, but the frontend and the CSP header always use the lower-case paths. (The `/admin` page route ignores the case, as in Express.)
- `GET /api/groups/__proto__` (`constructor`, `toString`, ...) gives `{"groups":[]}`; Node reads Object.prototype (`{"groups":{}}` or `{}`). A non-object `classGroups` (array, string) has no class entries; Node indexes it (`["x","y"]["1"]`).
- CSP report log lines escape control characters, U+2028/U+2029, bidi controls and `\` (`\n`, `\u001b`, `\\`) and cut every value, URLs and the non-string `blocked` fallback included, to 100 UTF-16 units: Node logs them raw and uncut, so one report could forge log lines.
- JSON bodies (the app-wide `express.json` and the CSP report parser) that serde_json rejects answer 400 where `JSON.parse` takes them: lone surrogate escapes (`"\ud800"`), numbers beyond f64 (`1e400`, Infinity in JS), nesting deeper than 128. No client sends them.
- Request bodies with Content-Encoding `br` or `zstd`, or with the charset `utf-7`, answer 415 (unsupported coding / charset); body-parser decodes them (Node 22 has zstd), so it answers 200 for valid data and 400 for data that is not. The decoders would need new dependencies and no client sends them. gzip and deflate are inflated as in Node, with the 50 kB limit on the inflated size.
- A body with a Content-Type that has no media type before `;` (`;charset=utf-8`, a lone space) is not read; Node's type-is throws a TypeError there and Express answers its 500 page.
- The favorites routes also check a `userId` in the body next to the path's (`requireUser`): it must be absent, empty or the signed-in uid, else 403. Node looks only at the path, so a body naming another user was accepted.
- The admin headers (`Cache-Control: no-cache`, the enforced CSP, `X-Robots-Tag`) go on every spelling of an admin path (`/%61dmin.html`, `//admin.html`, `/ADMIN.html`, `/admin/../x`); Node decides on the raw `req.path`, so the spellings the file service also resolves got the public headers.
- The 204 of a CORS preflight has no `Content-Length: 0`: hyper never sends the header with a 204 (RFC 9110, 8.6), the cors package does.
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
- Shutdown (Ctrl-C / SIGTERM): Node stops the schedulers by sending the child SIGTERM, which kills it at once (with the scheduler off, SIGTERM ends the process at once), and never drains HTTP. Here the listener stops accepting and the schedulers start nothing new at the same moment; open requests and a running in-process job get 5 s (under Docker's 10 s before SIGKILL), then they are dropped at their next await, so no Firestore write is half done (a change and its snapshot are one batch). A job cut after the grace loses what a killed child loses (its run record, the timetables not reached yet). Background work an HTTP request started ends with the process, as with `process.exit`.
- A full `AttemptLimiter` table (admin lock-out, new users per address, FCM writes) evicts the oldest entry that is not locked, and a lock only when every other entry holds one (then the oldest lock, as Node); the key being recorded is never evicted and is counted normally. Node evicts the oldest entry whatever it is, so a flood of single failures from more than `maxEntries` addresses (an IPv6 /48 has 65536 /64s) lifted any lock; here that takes more than `maxEntries` (10,000) addresses locked at once, the same bound as Node, beyond which the limit has to come from the edge. A key without an entry is never refused.
- JSON answers write object keys in sorted order (serde_json without `preserve_order`, which would need a crate that is not vendored); Node writes them in insertion order. The JSON is equal, but the bytes, and so the Express `ETag` of `res.json`, differ from Node's for objects whose keys are not already sorted.
- Requests that are not valid HTTP/1.1, or go beyond a parser's limits, are answered by the HTTP parser below the application (llhttp in Node, hyper here), the same on every route; browsers and `fetch` never send them (`tools/compare/known.js` B9-B13): a raw byte outside ASCII in the request target is Node's bare 400, while hyper refuses only a target that is not UTF-8 and hands a UTF-8 one to the application, which reads the bytes as if percent-encoded; a raw space or control character is a bare 400 on both (hyper's with `Content-Length: 0`); a request head over 16 kB is Node's bare 431, while hyper reads up to its ~400 kB buffer and lets the application answer (a target over 65534 bytes is hyper's bare 414); more than 100 header fields is hyper's bare 431, while Node keeps up to 2000; HTTP/1.1 without `Host` is Node's bare 400 and is served by hyper. In production nginx refuses the last two first (8 kB header buffers, `Host` required).

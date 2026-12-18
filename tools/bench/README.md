# Core benchmark: Node backend against its Rust port

Measures the **pure computation** the backend does in a job, on identical input, once in Node
(`backend/*.js`) and once in Rust (`server-rs`, crate `lepsi_rozvrh_server`). It does **not** measure
network time: in production the download of ~390 pages dominates the job, the computation measured
here is the small part around it.

## Files

- `server-rs/examples/bench_core.rs` – Rust side, `bench_core <case> <iterations>`
- `tools/bench/core.js` – Node side, same CLI (requires only the pure modules `bakalari-parser`,
  `change-detector`, `aggregates`, `ical`; no Firebase, no `.env`)
- `tools/bench/run-core.sh` – builds, runs everything, writes `results/core.jsonl` and `results/core.md`
- `tools/bench/core-report.js` – statistics, checksum verification, markdown (called by the script)

## Run

```
# Node needs cheerio and date-fns-tz; if the worktree has no node_modules:
export NODE_PATH=/path/to/some/node_modules
# optional: private cargo target dir
export CARGO_TARGET_DIR=/path/to/target
tools/bench/run-core.sh
```

Needs macOS (`/usr/bin/time -l`), `perl` (high-resolution wall clock), `node`, `cargo`. Takes a few minutes.
Rust is built with `cargo build --release --offline --example bench_core` (default release profile, no tuning);
Node is plain `node`.

## Cases

All inputs are the fixtures in `test/fixtures` and a fixed "now" (2026-09-08T10:00:00Z).

| case | work | checksum |
| --- | --- | --- |
| `parse_sample` | parse `timetable-sample.html` | lessons parsed |
| `parse_embedded` | parse `timetable-embedded.html` | lessons parsed |
| `parse_school` | parse the embedded fixture 390 times (130 timetables x 3 schedules) | lessons parsed |
| `detect_changes` | old list = parsed fixture, new list = same with every 30th lesson changed in room (i%30=0), cancelled (i%30=10) or changed in teacher (i%30=20); `detectTimetableChanges` | number of changes |
| `summaries` | `createChangeSummary` + `createDetailedChangeSummary(2500)` on those changes | UTF-8 bytes of both texts |
| `aggregates` | `buildChangesAggregate` + `buildFreeRoomsAggregate` over 130 snapshots made from the modified list (snapshot i drops lessons with (index+i)%3==0) | UTF-8 bytes of both stable JSONs |
| `ical` | `buildCalendar` for one class, sources actual + next, fixed now | UTF-8 bytes of the calendar (plus SHA-256, compared too) |

Setup (reading fixtures, building the old/new lists, `detect` for `summaries`) is outside the timed loop;
the timer runs inside the process around the loop only (`Instant` / `process.hrtime.bigint()`).
The checksum accumulates over all iterations; `run-core.sh` fails when any checksum (or the iCal SHA-256)
differs between Node and Rust, or between runs.

## Modes

- **cold**: `iterations=1`, a fresh process per run, measured from outside: wall time (perl `Time::HiRes`
  around `/usr/bin/time`), user+sys CPU and peak RSS (`/usr/bin/time -l`). This is how the backend's
  short-lived jobs run. For Node it includes starting V8 and `require`-ing the needed modules.
- **warm**: an iteration count that makes the Node loop last at least 1 s (the report notes it if not),
  so V8 has optimised the code; the per-operation time is `total_ms / iterations` from inside the process.
  Rust runs the same count.

Each (case, runtime, mode) is run 5 times; tables show the median and (min–max). Ratio = Node / Rust:
above 1 Rust is faster, below 1 Node is faster.

## Limits

- Pure computation in one process. No network, no Firestore, no HTTP server.
- Absolute numbers depend on the machine and its load; compare ratios. Re-run on a quiet machine for
  final numbers.
- CPU time from `/usr/bin/time` has 10 ms resolution: short Rust runs show 0 (the ratio is then a lower bound).
- Cold Node time includes loading cheerio and date-fns-tz from `node_modules`; the Rust binary is static.
  Peak RSS of Node includes the V8 heap and the runtime; it is not a measure of the algorithm alone.
- `detect_changes` in Node takes the change timestamp from the clock (`new Date()`), Rust gets it as an
  argument; the difference is negligible.
- The synthetic changes follow a fixed rule, real change rates differ. The fixture pages are small
  (6 and 22 lessons), so per-call overhead weighs more than in large pages.
- Only the parts with an identical, comparable result are measured; the HTTP download, scheduling and
  Firestore access are not part of it.

## HTTP benchmark

`tools/bench/http.js` starts the **whole servers** and loads them over HTTP with ApacheBench (`/usr/sbin/ab`,
part of macOS): the Express app (`routes/index.js` `createApp`, launcher `http-node.js`) and the Rust binary
`server`. Everything stays on 127.0.0.1.

- All run with the same seed (`http-seed.js`: 130 timetables x 3 schedules, definitions, the health document,
  200 users): Node on the test suite's in-memory Firestore fake, Rust with `DEV_FAKE_BACKEND=1` in memory and,
  as a fourth target, with `DEV_DATABASE_PATH` in a SQLite file (the store of the Rust server in production).
  That file is created and filled by one unmeasured start; the measured starts open it without reading a seed.
  ID tokens are the test tokens `valid:<uid>`. No Firebase, no `.env` (the servers run in an empty temporary
  directory with a minimal environment), no outgoing network.
- So the in-memory numbers describe the servers themselves: routing, guards, JSON, building the calendar,
  static files. The SQLite target adds what the Rust server really does in production: reading its file.
  The Node server in production waits for Firestore over the network instead; that part is not measured.
- Targets: Node, Rust with one worker thread (`TOKIO_WORKER_THREADS=1`, the like-for-like comparison with
  single-threaded Node), Rust with one worker thread per core, and the latter on a SQLite file.
- Measured: time from starting the process to the first answer and the memory after start (empty store, median
  of `STARTS` fresh processes after one unrecorded warm-up), then per request type throughput and latency at 1
  and 64 kept-alive connections, the server's processor time per request and its memory (`ps`), and what has
  to be installed on the server. Only read requests are loaded: the writing routes are rate limited.
- `ab` is single-threaded; where it used more than 85 % of a core the report marks the number, the server
  could do more.

```
cd server-rs && cargo build --release --offline --bin server
RUST_SERVER=$CARGO_TARGET_DIR/release/server \
STATIC_DIR=/path/to/public NODE_PATH=/path/to/node_modules NODE_MODULES=/path/to/node_modules \
node tools/bench/http.js          # SECONDS=5 RUNS=3 STARTS=10 by default, about 20 minutes
```

Results: `results/http.jsonl` (every measurement) and `results/http.md` (medians). Run it on an idle machine.

## Store benchmark

`tools/bench/run-store.sh [rounds]` builds and runs `server-rs/examples/bench_store.rs`: the operations the
server does on its documents (reading a timetable or a user, listing, saving the favourites, a guarded
read-modify-write, writing every timetable of a prefetch run), timed per operation on the memory store and on
the SQLite store (a file in a temporary directory, opened as in production). One caller, a school-sized
content, one unrecorded warm-up round. Results: `results/store.jsonl` and `results/store.md`
(`store-report.js`). The round trip to Firestore that these calls replace is not measured.

# Differential test: Node server vs Rust port

The same HTTP requests are sent to the Node server (`routes/createApp`, Express 5) and to the Rust
server (`server-rs`, `DEV_FAKE_BACKEND=1`), both on 127.0.0.1 with in-memory fake backends and the same
seed. Every difference in status, selected headers and body is reported.

No network is used (the Node side loads `test/helpers/no-network.js`, the Rust fake backend sends no
HTTP), no `.env` is read (both servers start in an empty temporary directory with an explicit,
minimal environment) and no Firebase credential is involved.

## Run

```sh
# once: the Rust binary (never needs the network)
export CARGO_TARGET_DIR=<worktrees>/tg-rt-diff
(cd server-rs && cargo build --offline --bin server)

# the Node side needs the packages of the project (the worktree has no node_modules)
export NODE_PATH=<path to a node_modules of the project>
node tools/compare/run.js              # all scenarios, ~45 s
node tools/compare/run.js --only admin # scenarios whose name contains "admin"
node tools/compare/run.js --list       # scenarios and request counts
node tools/compare/run.js --full       # keep complete bodies in diff.json
COMPARE_TRACE=/tmp/trace.tsv node tools/compare/run.js   # also write id, both statuses, name and body sizes of EVERY request
```

Defaults can be overridden with environment variables: `COMPARE_PORT_NODE` (4321), `COMPARE_PORT_RUST`
(4322), `STATIC_DIR` (the built `public/` of `../integrace2`), `RUST_BIN`, `CARGO_TARGET_DIR`, `NODE_PATH`.
The exit code is 1 when a difference is not listed in `known.js`, 2 on a harness failure, otherwise 0.
Both servers are killed at the end, also on failure or Ctrl-C.

`NODE_ENV=production` scenarios are not possible (the Rust fake backend refuses production), so
`CRON_SECRET` missing -> 503, the short-`ADMIN_SECRET` check, HSTS and the process cache of `/api/status`
are not covered.

## Files

| File | What |
| --- | --- |
| `start-node.js` | Launcher of the Node server: seeded fake Firestore, `valid:<uid>` tokens, no dotenv. Env: `PORT`, `SEED_FILE`, `STATIC_DIR`. |
| `build-seed.js` -> `seed.json` | Seed documents (definitions, timetables of the three schedule types parsed from `test/fixtures`, health, runs, changes, users, audit, ...). Times are `"@now-<seconds>s"` markers that `run.js` turns into ISO strings before every scenario. All timestamps in the stored documents are ISO strings (the code never reads Firestore `Timestamp`s); the Rust `{"$timestamp": ...}` form is converted by `start-node.js` if a seed ever uses it. |
| `requests.js` | The corpus: scenarios (fresh server pair + seed + environment) with ordered requests; `seq` names the stateful sequences. `patch` removes or replaces seed documents for a scenario. |
| `requests-data.js` | The corpus of the read API `/api/data/*` (route group `data`): tokens, odd documents, ids, conditional requests, CORS, methods, paths. Appended to the scenarios of `requests.js`. Ids with raw bytes are written with `wire()` (the client writes the request line as latin1). |
| `requests-parser.js` | Requests that are not valid HTTP/1.1 or go beyond a parser's limits (raw bytes outside ASCII, a raw space or control character in the target, heads over 16 kB, more than 100 header fields, no `Host`, HTTP/1.0) on a route of every group: they tell a difference of the HTTP parsers (known B9-B13) from one of the application. |
| `run.js` | Starts the servers, replays the corpus on a raw socket client (the request line is sent as written, also as HTTP/1.0; a header field can be repeated or left out), normalises, compares, writes the report. A request with `parallel: N` is sent N times at once; every answer of the burst must be the same (status, ETag, body bytes), else it is a `parallel` difference. |
| `known.js` | Differences that are understood, with a class. |
| `results/report.md`, `results/diff.json` | Output of the last run (`results/logs/` holds the server logs, git-ignored). |

## Reading the report

* **Summary per route group**: requests, identical, different. "Explained" = every difference of the
  request is in `known.js` with class b, c or d; "open deviation (a)" = at least one difference is a
  known deviation of the Rust port that has not been fixed; "not known" = a new difference (exit code 1).
* **Known differences by class** (`known.js`): `a` deviation of the port (open), `b` documented in
  `server-rs/PORTING.md`, `c` artefact of the fake backends, `d` Node quirk the port does not copy.
  An entry must match every difference of a request to make it known. Remove an `a` entry when the bug
  is fixed: the test then fails if the difference comes back.
* **Differences that are not known**: each with the request, both responses and the differing fields
  (`body $.path`, `header:<name>`, `status`).
* **Normalisations applied**: everything the comparison treats as equal although the bytes differ, with
  how often each rule fired. Check this list when a difference you expected is missing:
  * the `Date`, `Connection`, `Keep-Alive`, `Transfer-Encoding` headers are not compared; `Content-Length`
    only when the body was not normalised and not for HEAD; `ETag` exactly when both bodies are exactly
    equal JSON or bytes (else, for HEAD and for 304 only weak/strong/absent; a JSON body that differs only
    in key order is marked and must be the Node value with sorted keys, see B7); `Vary` as a set;
  * ISO timestamps within 3 s, `retryAfterSec`/`Retry-After` within 2 s, `dataAgeMin` within 1;
  * generated user ids and document ids are replaced by a label of the request that first returned them
    (Node `autoN` vs Rust uuid ids), the fake custom token string (`custom:<uid>` vs `custom-token-for-<uid>`);
  * `durationMs`/`finishedAt` of runs recorded during the test, seconds of `pragueTime`, `DTSTAMP` of `.ics`;
  * the text inside `<pre>` of Express' default HTML error page (Node prints the stack trace outside
    production, Rust the status text); status, content type and headers are still compared;
  * the order of the unordered debug listings (users, pending changes), which the Node fake returns in
    insertion order and the Rust store (like Firestore) in id order.

# Storage: a local SQLite file instead of Firestore

The Rust server keeps its documents in one SQLite file on the machine it runs on. Firestore is no
longer read or written by the server; Firebase stays for sign-in (ID tokens, custom tokens) and for
push notifications (FCM). The frontend, which used to read four kinds of documents straight from
Firestore, reads them from the server ("Read API" below).

The Node server is unchanged in what it stores (Firestore). It gets the same read API so that one
frontend works with both servers and the differential test (`tools/compare`) can compare them.

## The store

`SqliteStore` (`src/sqlite_store.rs`) implements the `Store` port of `src/store.rs`. It must answer
exactly like `MemoryStore`: both use `QueryRun` (filters, implicit ordering, cursor, limit,
projection) and `stage_writes` (set / merge / update / create / delete, sentinels, each write seeing
the earlier writes of its commit) from `store.rs`. Only reading rows, writing rows and the
transaction are SQLite's.

```sql
PRAGMA journal_mode = WAL;      -- readers do not block the writer, several processes may open the file
PRAGMA synchronous  = NORMAL;   -- safe with WAL; a power cut can lose the last commits, never corrupt
PRAGMA busy_timeout = 5000;     -- wait for another process (a job binary) instead of failing
PRAGMA trusted_schema = OFF;    -- SQLite's advice: views and triggers of a file may not run functions with side effects

CREATE TABLE IF NOT EXISTS docs (
    path       TEXT PRIMARY KEY,   -- "users/anon-…", "timetables/Class_1A_Actual"
    collection TEXT NOT NULL,      -- the path without its last segment: "users"
    data       TEXT NOT NULL,      -- the document as JSON, exactly what MemoryStore holds
    version    INTEGER NOT NULL    -- number of the commit that wrote the row
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS docs_by_collection ON docs (collection);

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,        -- 'schema' (1), 'version' (the last commit number)
    value INTEGER NOT NULL
) WITHOUT ROWID;
```

- `Doc.version` is the row's `version` as decimal text. Every commit that stores something takes
  the next number from `meta` inside its transaction, so versions are unique across processes and
  all writes of one commit share one.
- `commit` is one `BEGIN IMMEDIATE` transaction: check the preconditions (`Ok(false)` and nothing
  written when one fails), stage the writes with `stage_writes`, write the rows, commit. An error of
  a write (`Conflict`, `NotFound`) rolls everything back.
- Values are stored as written by the callers: timestamps as `{"$timestamp": "<RFC 3339>"}`,
  `server_timestamp()` resolved at commit time by `stage_writes`.
- Depth limit (both stores, in `stage_writes`): a write whose document, after its sentinels are
  resolved, nests maps and arrays deeper than `MAX_DEPTH` = 100 levels below the document's own
  map (`{"a": {"b": [1]}}` is 2) fails with `AppError::BadRequest` naming the document path,
  and nothing of the commit is written. serde_json reads at most 127 levels, so everything
  stored can be read back. The user routes refuse a deeper list item themselves (400, see
  `routes/validation.rs`). Firestore allows 20.
- SQL is always parameterised; paths and collection names are data.
- The file holds push tokens: on Unix a missing file is created with mode 0600. A symlink at the
  path is followed (a dangling one gets a 0600 target); SQLite keeps `-wal`/`-shm` next to the
  real file, where every connection looks for them.
- rusqlite is synchronous: every call runs on the blocking pool (`tokio::task::spawn_blocking`).
  The work runs to its end even when the caller's future is dropped (a timeout): a commit is then
  applied or not as a whole, only its answer is lost.
- A failed commit (busy timeout, full disk, a panic) is rolled back and leaves the store usable;
  a transaction still open at the next call is rolled back first.

Opening (`SqliteStore::open`):

- Several processes may open one file at the same moment (the server and a job binary).
  SQLite does not use the busy handler for every lock conflict of the first steps (switching to
  WAL answers SQLITE_BUSY at once), so the initialisation is retried on SQLITE_BUSY /
  SQLITE_LOCKED after a short random pause, within the 5 s budget. Tables and `meta` rows are
  created in one `BEGIN IMMEDIATE` transaction.
- A database whose `meta.schema` is higher than 1, not a number, or whose `meta` table has
  another layout, is refused with `AppError::Store` before anything is written (not even the
  journal mode). A lower or missing number opens.
- `meta.version` is raised to the highest integer `docs.version` when it is lower, missing or not
  a number (a restored or hand-edited file), so a new commit never repeats a stored version and
  a stale precondition cannot hold. A healthy database is not written.

Reading:

- A row whose `data` is not valid JSON, or valid JSON that is not an object, is damage:
  `AppError::Store` naming the path for `get_doc`, `get_many`, `list` and `count` of its
  collection, and for every write that needs the stored document (update, merge, create). A
  replacing set and a delete never read it, so they repair such a row.
- `get_many` reads all paths in one read transaction: one snapshot, never half of another
  handle's commit (`MemoryStore` keeps the trait default, one `get_doc` per path).
- `count` is `list(...).len()`, also without filters: a `SELECT COUNT(*)` would count a damaged
  row that makes `list` fail.
- `is_empty()`: true when the file holds no row at all, in any collection.

## Configuration

| Variable | Meaning |
| --- | --- |
| `DATABASE_PATH` | The SQLite file. Default `data/lepsi-rozvrh.db` in the working directory; the directory is created. |
| `STORE` | `sqlite` (default) or `firestore` (the previous store, kept for the import and as a way back). |

With `DEV_FAKE_BACKEND=1` the store is in memory unless `DEV_DATABASE_PATH` is set; then it is that
SQLite file, with the fake sign-in and the fake messaging as before. The fake backend accepts made-up
tokens (`valid:<uid>`), so it never reads `DATABASE_PATH`, and the two kinds of database are kept
apart by a mark (`system/devBackend`): the fake backend only opens an empty database, which it
marks, or one it marked before; the real server refuses to start on a marked one.

`FIREBASE_SERVICE_ACCOUNT` is still needed with `STORE=sqlite`: it signs the custom tokens of
`/api/auth` and sends the FCM messages.

The server and every tool read `.env` of the working directory with the rules of the Node
server's `dotenv` (`src/dotenv.rs`, a port checked against the package on 2,397 cases,
`tests/dotenv_cases.rs`): one file serves both servers, and a value the Node server reads as
`pa$$ word` must not arrive here expanded, cut or not at all. A file the two would read
differently (U+2028/U+2029 line separators) is refused. Variables of the process win over the file.

## Moving the data

On the Hestia hosting the whole move is scripted, with a rehearsal on a copy and an undo:
`deploy/hestia/rust-rehearsal.sh` and `rust-switch.sh`, described step by step in DEPLOYMENT.md
4.13. They run the commands of this chapter; what follows is what each of them does.

The documents move once from Firestore into the SQLite file: by the operator, on the server, with
the old server stopped. Nothing here ever writes to Firestore. The recommended way splits the work:
the Node server's own reader of Firestore (the Admin SDK, proven in production) writes every
document to a file, `import_firestore --from-file` imports that file, and `import_firestore --check`
then compares what the Rust reader of Firestore (`src/firestore_rest.rs`) sees with what was
imported.

Run everything in the directory of the deployment, so that both tools read its `.env`
(`FIREBASE_SERVICE_ACCOUNT` or `FIREBASE_SERVICE_ACCOUNT_PATH`, and `DATABASE_PATH` of the new
server). In this order:

1. **Stop the old server and its scheduled jobs** (the cron lines of prefetch, notifications,
   reminders and cleanup, `deploy/hestia/crontab.hestia`), so that nothing on this machine writes to
   Firestore during the move.
2. **Export:** `node scripts/export-firestore.js ../firestore-export.jsonl`. The file must not exist
   yet (it is never overwritten) and must be outside the repository (refused inside it: `public/`
   is served to everyone); on Hestia `../` is `private/`, next to the application. It is created
   with mode 0600 and removed again when the export fails. The script prints one line per
   collection, the total, how many non-finite numbers (NaN, ±Infinity) it wrote as null, and the
   root collections of Firestore that it does not export ("Not exported: …", names only). A name
   there that the server uses means `COLLECTIONS` in `src/store_copy.rs` is incomplete: stop.
3. **Import:** `import_firestore --from-file ../firestore-export.jsonl --dry-run` checks the whole
   file and prints the documents per collection without opening the database; then the same
   command without `--dry-run` checks the file again, then writes it into `DATABASE_PATH` (the file
   and its directory are created). The counts must be those of step 2.
4. **Check:** `import_firestore --check` reads every collection from Firestore through the Rust
   reader and from the database (which must exist; it is not created), and compares them document
   by document: numbers by value (the integer 2 equals the double 2.0, which the export cannot tell
   apart), timestamps by their instant at the precision of the export (milliseconds), maps by keys,
   arrays in order, everything else exactly. It writes nothing anywhere. It prints per collection
   the documents only in Firestore, only in the database, different and equal, then up to 20 paths
   per category, and for a different document the names of the fields that differ (never values).
   Exit 0: everything is equal. Exit 3: differences, which are one of two things. Documents that
   changed in Firestore after the export: another deployment still writes to it (a user who
   subscribed meanwhile: `tokens`, `lastUpdated`; new `runs`, `audit`, `changes`); these are expected
   and are what the old server would have had too. Or values the Rust reader decodes differently
   from the Admin SDK: the database is still right, as it holds what the SDK read, but the field
   names go to whoever maintains `src/firestore_rest.rs`, and the direct import below must not be
   used.
5. **Start the new server.**
6. **Delete the export file** (`rm ../firestore-export.jsonl`): it holds every push token.

### The direct import, without Node

`import_firestore [--dry-run] [--only a,b,c] [--force]` reads Firestore through the Rust reader
itself and writes the database, collection by collection. It is the way when Node cannot run, and
the less safe one: that reader has never read the real Firestore (below), and `--check` after it
compares the reader with what the same reader wrote, so it shows only documents that changed in
between, not a decoding mistake.

### Flags and exit codes

`--from-file <file>` imports the export file. `--dry-run` checks and counts, writes nothing, and
does not open the database. `--only a,b,c` limits the run to these collections (comma-separated,
spaces and empty items ignored; with `--from-file` each must be in the file). `--force` writes
even when the database already holds users: documents of the same path are replaced, all others
are kept. `--check` compares and takes `--only` only. `--help` prints the usage.

| Exit | `import_firestore` | `scripts/export-firestore.js` |
| --- | --- | --- |
| 0 | done; `--check`: everything equal | done |
| 1 | failed; the message says whether anything was written | failed; the partial file is removed |
| 2 | usage error or refusal; nothing was written | usage error or refusal; nothing was written |
| 3 | `--check`: differences | |

### Refusals (exit 2)

- *The database already has users.* An import ran before, or the new server already ran on this
  file and users signed in. After a failed import (below) run the same command with `--force`.
  When the new server has already been used, `--force` would put the older Firestore version of
  every user back over theirs: think first.
- *This database was created by the fake backend* (`DATABASE_PATH` holds `system/devBackend`, see
  Configuration). Its users and tokens are made up and anybody can sign in as any of them: real
  users are never imported into it, `--force` or not. Point `DATABASE_PATH` at another file.
- *The source holds `system/devBackend`.* The file (or Firestore) carries the mark of a database
  of the fake backend, so it is not the production data; nothing is written, `--force` or not.
  The server never writes that document to Firestore: find out where it came from.
- *`DEV_FAKE_BACKEND=1` is set*: this is the fake backend's environment, not the real server's.
- Of the export: the file already exists, or its path is inside the repository or in a directory
  that does not exist.

### Failures (exit 1)

- *Not a valid export*: the message names the line and the reason, never the content. No footer
  (the export did not finish, or the copy of the file is incomplete), counts that do not match, a
  path twice, a collection that is not in `COLLECTIONS` (the file was written by another version),
  an object the store would read as a write operation (`{"$delete": true}` and the like) or a
  `$timestamp` that is not a time. Nothing was written; the database was not even opened.
- *A failure while writing* (a full disk, an I/O error). The file was checked whole before the
  first write, but the store commits at most one batch atomically, so the import writes 200
  documents per commit and a failure can leave the first part of the file in the database: one
  commit for everything would hold the whole file in memory. The message says so; after fixing the
  cause run the same command with `--force`, which writes every document again and gives the
  result of a clean import.
- Firestore or database errors of the direct import and of `--check`.

### Going back

Firestore is never written by the export, the import or the check. To go back, stop the new
server and start the old one with its jobs: it finds Firestore as it was, plus whatever another
deployment wrote. What users did on the new server meanwhile (subscriptions, settings) exists only
in the SQLite file and does not come back with it. To start the move over, delete the SQLite file
with its `-wal` and `-shm` files.

### Checking the outside services before the move

Two things can be tried against the real services without changing anything a visitor sees, and
the rehearsal does both:

- `run_prefetch` with `DATABASE_PATH` pointing at a scratch database logs in to Bakaláři and
  reads every timetable; `import_firestore --check --only definitions,timetables` then shows
  whether the Rust parser stored what the Node parser stored. The tool sends no notification.
- `check_push [--limit N]` asks FCM to validate (never deliver) the change notification for the
  first stored device token of up to N users, with the server's own message builder and
  credentials. It prints counts and refusal codes only. Exit 0: at least one accepted and nothing
  refused for a reason of ours; 3: no token FCM still knows; 1: refused.

`server --version` prints the commit a build was made from.

### What is not verified

The Rust reader of Firestore has never talked to the real service: its tests run against fakes
written from the REST documentation (the `TODO(emulator)` notes in `src/firestore_rest.rs`), and
nobody on the project but the operator may run anything against the production Firestore. The
export goes through the Admin SDK, which the Node server has used in production, which is why the
file is the recommended way; its paging (`orderBy(FieldPath.documentId())`, `startAfter`) and
`listCollections()` are plain Admin SDK calls but were also tested only against the in-memory fake
of `test/helpers/fake-firestore.js`, so compare its counts with what you expect. `--check`, run by
the operator right after the import, is the test of the Rust reader: a difference that a change in
between does not explain is a decoding difference.

## Read API

Both servers, mounted at `/api/data`. Every route needs `Authorization: Bearer <Firebase ID token>`
of any signed-in user (the Firestore rules allowed these reads to `signedIn()` and to nobody else);
whether that user has a user document does not matter. Without a valid token the answer is the 401 of
the other authenticated routes (`{"error":"Missing Authorization: Bearer <Firebase ID token>"}` /
`{"error":"Invalid or expired ID token"}`). The token is read from the first `Authorization` field as
`^Bearer\s+(\S+)\s*$` (scheme in any case); a repeated field is ignored.

Every 200 answer, and the 304 that replaces it, carries `Cache-Control: private, no-cache`; no other
answer has a `Cache-Control`. Every JSON answer carries the weak `ETag` of `res.json`. A GET or HEAD
whose `If-None-Match` names the ETag of a 200 (or is `*`) gets a 304 without a body, so a repeated
read costs a 304 (Express' `fresh`: `If-None-Match` decides over `If-Modified-Since`, a request
`Cache-Control: no-cache` asks for the 200); only a 200 becomes a 304. HEAD answers like GET without
the body. `Range` is ignored and no answer is compressed. Security and CORS headers are those of the
other API routes.

| Route | 200 | Other answers |
| --- | --- | --- |
| `GET /api/data/definitions` | `{"classes":[…],"teachers":[…],"rooms":[…]}` from `definitions/current`; a field that is missing or not an array is `[]` | 404 `{"error":"Definitions not available"}` when the document does not exist |
| `GET /api/data/timetables/{type}/{id}/{schedule}` | `{"data":[…]}`: the `data` field of `timetables/{type}_{id}_{schedule}`; missing or not an array is `[]` | 400 `{"error":"Invalid timetable"}`: `type` not `Class`/`Teacher`/`Room`, `schedule` not `Actual`/`Next`/`Permanent` (exact case), or an `id` longer than 64 characters (Unicode code points: an emoji is one, 64 pass, 65 do not), or one that holds `/` or a control character (C0 U+0000–U+001F, DEL U+007F, C1 U+0080–U+009F); all after percent-decoding. 404 `{"error":"Timetable not available"}` when the document does not exist |
| `GET /api/data/aggregates/{id}` | the stored document of `aggregates/{id}` as a JSON object | 400 `{"error":"Invalid aggregate"}` unless `id` (after percent-decoding) is `changes_Actual`, `changes_Next`, `freeRooms_Actual` or `freeRooms_Next`. 404 `{"error":"Aggregate not available"}` when the document does not exist |
| `GET /api/data/last-update` | `{"timestamp": …}`: the `timestamp` field of `metadata/lastPrefetch`, `null` when the document or the field is missing | never 404 |

The checks, in this order (the first that applies answers):

1. App-wide, as for every path: a CORS preflight (`OPTIONS`) is 204; a body the app-wide JSON
   parser refuses is its 400 / 413 / 415 page.
2. No route: an unknown path below `/api/data`, a path of another shape, or an empty segment where
   a parameter stands (`/timetables/Class//Actual`, `/timetables//1A/Actual`, `/aggregates//`;
   Express matches no empty `:param`). Express' 404 page `Cannot <METHOD> <path>`, with the headers of
   any unknown path, whatever the token says. A trailing slash matches the route.
3. A parameter of a route path that does not percent-decode to UTF-8 (`%ZZ`, `%E0%A4%A`, `%C0%AF`,
   `%FF`): Express' 400 page (`Bad Request`), for any method, whatever the token says.
4. Another method than GET or HEAD: Express' 404 page.
5. The token: 401.
6. The path parameters: 400 `Invalid timetable` / `Invalid aggregate`.
7. The read: 200, the 404 of a missing document, or 500.

- A stored timestamp (`{"$timestamp": …}` in the Rust stores, a Firestore `Timestamp` in Node) is
  written as an ISO 8601 string with milliseconds and `Z`, at any depth.
- The stored document is answered as it is: every key stays, also one named like a member of a JS
  prototype (`__proto__`, `constructor`, `toString`, …) at any depth, and only fields of the document
  itself are read. Numbers keep the digits of the stored double (its shortest round-trip form).
- A store error is a 500 with `{"error":"Failed to read data"}`; the cause goes to the log only.
- No route takes a body: one sent along is parsed by the app-wide JSON parser (step 1) and otherwise
  ignored, also a `userId` in it (the user routes check that against the token, these do not). No
  route writes anything or creates a user document.
- A request that is not valid HTTP (raw bytes outside ASCII, a raw space or control character in the
  request target, a request head over 16 kB, more than 100 header fields, HTTP/1.1 without `Host`) is
  answered by the HTTP parser of each server before this API; see PORTING.md, "Known differences
  from the Node server".

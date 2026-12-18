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
- SQL is always parameterised; paths and collection names are data.
- The file holds push tokens: on Unix it is created with mode 0600.
- rusqlite is synchronous: every call runs on the blocking pool (`tokio::task::spawn_blocking`).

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

## Moving the data

`import_firestore` (`src/bin/import_firestore.rs`, logic in `src/store_copy.rs`) copies the
collections from Firestore into the SQLite file. It only reads from Firestore. It is run once, by the
operator, on the server, with the server stopped.

How to run it, in this order (same `.env` as the server, so `FIREBASE_SERVICE_ACCOUNT` is set):

1. Stop the server.
2. Dry run: `import_firestore --dry-run` reads every collection of Firestore and prints the counts
   (`<collection>: read N, written M`); nothing is written and the SQLite file is not touched.
3. Run: `import_firestore` copies every collection into `DATABASE_PATH`. It refuses when the database
   already holds users (exit 2); `--force` overwrites the documents of the same paths, keeps the
   others. `--only a,b,c` copies only the named collections.
4. Start the server.

Flags: `--dry-run`, `--only a,b,c` (comma-separated, spaces and empty items ignored), `--force`,
`--help`. Firestore is only read, never written; the copy replaces documents of the same path and
keeps the rest of the target.

## Read API

Both servers, mounted at `/api/data`. Every route needs `Authorization: Bearer <Firebase ID token>`
of any signed-in user (the Firestore rules allowed these reads to `signedIn()` and to nobody else).
Without a valid token the answer is the 401 of the other authenticated routes
(`{"error":"Missing Authorization: Bearer <Firebase ID token>"}` / `{"error":"Invalid or expired ID token"}`).

Every 200 answer carries `Cache-Control: private, no-cache` and the weak `ETag` of `res.json`, so a
repeated read costs a 304.

| Route | 200 | Other answers |
| --- | --- | --- |
| `GET /api/data/definitions` | `{"classes":[…],"teachers":[…],"rooms":[…]}` from `definitions/current`; a field that is missing or not an array is `[]` | 404 `{"error":"Definitions not available"}` when the document does not exist |
| `GET /api/data/timetables/{type}/{id}/{schedule}` | `{"data":[…]}`: the `data` field of `timetables/{type}_{id}_{schedule}`; missing or not an array is `[]` | 400 `{"error":"Invalid timetable"}`: `type` not `Class`/`Teacher`/`Room`, `schedule` not `Actual`/`Next`/`Permanent` (exact case), or an `id` that is empty, longer than 64 characters, or holds `/` or a control character (after percent-decoding). 404 `{"error":"Timetable not available"}` when the document does not exist |
| `GET /api/data/aggregates/{id}` | the stored document of `aggregates/{id}` as a JSON object | 400 `{"error":"Invalid aggregate"}` unless `id` is `changes_Actual`, `changes_Next`, `freeRooms_Actual` or `freeRooms_Next`. 404 `{"error":"Aggregate not available"}` when the document does not exist |
| `GET /api/data/last-update` | `{"timestamp": …}`: the `timestamp` field of `metadata/lastPrefetch`, `null` when the document or the field is missing | never 404 |

- A stored timestamp (`{"$timestamp": …}` in the Rust stores, a Firestore `Timestamp` in Node) is
  written as an ISO 8601 string with milliseconds and `Z`, at any depth.
- Other methods, unknown paths below `/api/data` and a trailing slash behave like in the other
  routers (Express' 404 page; the trailing slash matches).
- A store error is a 500 with `{"error":"Failed to read data"}`; the cause goes to the log only.
- No route takes a body, writes anything, or creates a user document.

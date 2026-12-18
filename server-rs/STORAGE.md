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

# HTTP benchmark: Node server against its Rust port

Measured 2026-12-18 on Apple M3, 8 cores, 16 GB, Darwin 25.5.0. 3 runs per server, 5 s per measurement, median shown;
every server on 127.0.0.1 with the same seed, load from ApacheBench (`ab -k`).
The first three keep the documents in memory, so their numbers describe the servers themselves (routing,
guards, JSON, calendar building, static files). The last column is the Rust server with the documents in a
SQLite file, as it runs in production. The Node server in production asks Firestore over the network instead,
which is not measured here. Sign-in tokens are test tokens: checking the signature of a real token is not measured.

## Start-up and memory

| | Node 22.16.0 (Express) | Rust, 1 worker thread | Rust, 8 worker threads | Rust on a SQLite file, 8 worker threads | Node / Rust |
| --- | --- | --- | --- | --- | --- |
| start to first answer, empty store (SQLite: an existing database without documents) | 401 (392–430) ms | 26 (25–27) ms | 28 (23–32) ms | 30 (24–32) ms | 14× |
| memory (RSS) after start, empty store | 147.2 MiB | 13.6 MiB | 13.8 MiB | 15.2 MiB | 11× |
| memory idle, school-sized store (in memory: loaded from the seed; SQLite: the existing file) | 130.8 MiB | 58.6 MiB | 50.6 MiB | 15.6 MiB | 2.6× |
| memory peak during the load | 655.8 MiB | 73.9 MiB | 75.9 MiB | 48.0 MiB | 8.6× |
| memory after the load | 655.8 MiB | 73.9 MiB | 75.9 MiB | 48.0 MiB | 8.6× |

## Throughput, 1 connection (requests per second)

| request | Node 22.16.0 (Express) | Rust, 1 worker thread | Rust, 8 worker threads | Rust on a SQLite file, 8 worker threads | Rust 1 thread / Node | Rust / Node | Rust on SQLite / Node |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `GET /api/status` | 7,505 | 27,183 | 27,207 | 14,141 | 3.6× | 3.6× | 1.9× |
| `GET /api/groups/:class` | 3,977 | 18,351 | 18,363 | 10,885 | 4.6× | 4.6× | 2.7× |
| `GET /api/fcm/preferences/:user` (signed in) | 9,419 | 24,574 | 24,326 | 17,514 | 2.6× | 2.6× | 1.9× |
| `GET /api/favorites/:user` (signed in) | 9,496 | 26,318 | 26,204 | 18,521 | 2.8× | 2.8× | 2.0× |
| `GET /api/data/definitions` (signed in) | 3,326 | 10,650 | 10,466 | 7,368 | 3.2× | 3.1× | 2.2× |
| `GET /api/data/timetables/Class/:id/Actual` (signed in) | 3,806 | 11,395 | 11,510 | 7,847 | 3.0× | 3.0× | 2.1× |
| `GET /api/ical/Class/:id.ics` (calendar built per request) | 1,191 | 2,667 | 2,662 | 2,295 | 2.2× | 2.2× | 1.9× |
| `GET /` (index.html) | 7,223 | 13,919 | 13,632 | 12,271 | 1.9× | 1.9× | 1.7× |
| `GET /js/app.js?v=…` (bundle) | 4,945 | 8,558 | 7,375 | 7,404 | 1.7× | 1.5× | 1.5× |

## Throughput, 64 connections (requests per second)

| request | Node 22.16.0 (Express) | Rust, 1 worker thread | Rust, 8 worker threads | Rust on a SQLite file, 8 worker threads | Rust 1 thread / Node | Rust / Node | Rust on SQLite / Node |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `GET /api/status` | 9,155 | 66,548 ᵃ | 66,218 ᵃ | 32,896 | 7.3× | 7.2× | 3.6× |
| `GET /api/groups/:class` | 4,980 | 29,304 | 49,657 | 24,449 | 5.9× | 10.0× | 4.9× |
| `GET /api/fcm/preferences/:user` (signed in) | 11,749 | 53,989 ᵃ | 74,435 ᵃ | 53,039 | 4.6× | 6.3× | 4.5× |
| `GET /api/favorites/:user` (signed in) | 11,764 | 64,285 ᵃ | 71,001 ᵃ | 54,208 | 5.5× | 6.0× | 4.6× |
| `GET /api/data/definitions` (signed in) | 4,081 | 13,229 | 32,025 | 21,892 | 3.2× | 7.8× | 5.4× |
| `GET /api/data/timetables/Class/:id/Actual` (signed in) | 4,789 | 14,381 | 40,542 | 24,228 | 3.0× | 8.5× | 5.1× |
| `GET /api/ical/Class/:id.ics` (calendar built per request) | 1,304 | 3,293 | 14,351 | 10,458 | 2.5× | 11× | 8.0× |
| `GET /` (index.html) | 12,065 | 38,997 | 36,336 | 37,345 | 3.2× | 3.0× | 3.1× |
| `GET /js/app.js?v=…` (bundle) | 8,238 | 18,561 | 16,857 | 17,073 | 2.3× | 2.0× | 2.1× |

## Latency

One connection: mean time per request in µs. 64 connections: 99th percentile in ms (ab reports whole milliseconds).

| request | node mean µs | rust1 mean µs | rust mean µs | rustsql mean µs | node p99 ms | rust1 p99 ms | rust p99 ms | rustsql p99 ms |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `GET /api/status` | 133 | 37 | 37 | 71 | 9 | 2 | 2 | 6 |
| `GET /api/groups/:class` | 251 | 54 | 54 | 92 | 17 | 2 | 3 | 5 |
| `GET /api/fcm/preferences/:user` (signed in) | 106 | 41 | 41 | 57 | 7 | 1 | 2 | 5 |
| `GET /api/favorites/:user` (signed in) | 105 | 38 | 38 | 54 | 8 | 1 | 2 | 5 |
| `GET /api/data/definitions` (signed in) | 301 | 94 | 96 | 136 | 19 | 5 | 4 | 6 |
| `GET /api/data/timetables/Class/:id/Actual` (signed in) | 263 | 88 | 87 | 127 | 15 | 5 | 3 | 8 |
| `GET /api/ical/Class/:id.ics` (calendar built per request) | 840 | 375 | 376 | 436 | 72 | 20 | 9 | 17 |
| `GET /` (index.html) | 138 | 72 | 73 | 81 | 8 | 2 | 4 | 4 |
| `GET /js/app.js?v=…` (bundle) | 202 | 117 | 136 | 135 | 11 | 5 | 8 | 8 |

## Processor time of the server per 1000 requests (ms, 64 connections)

| request | Node 22.16.0 (Express) | Rust, 1 worker thread | Rust, 8 worker threads | Rust on a SQLite file, 8 worker threads | Node / Rust | Node / Rust on SQLite |
| --- | --- | --- | --- | --- | --- | --- |
| `GET /api/status` | 126.3 | 14.8 | 16.0 | 81.3 | 7.9× | 1.6× |
| `GET /api/groups/:class` | 217.7 | 34.1 | 43.1 | 82.6 | 5.1× | 2.6× |
| `GET /api/fcm/preferences/:user` (signed in) | 102.5 | 18.4 | 26.9 | 75.2 | 3.8× | 1.4× |
| `GET /api/favorites/:user` (signed in) | 102.9 | 15.5 | 21.5 | 68.4 | 4.8× | 1.5× |
| `GET /api/data/definitions` (signed in) | 260.6 | 75.6 | 115.3 | 137.2 | 2.3× | 1.9× |
| `GET /api/data/timetables/Class/:id/Actual` (signed in) | 224.5 | 69.4 | 105.1 | 131.7 | 2.1× | 1.7× |
| `GET /api/ical/Class/:id.ics` (calendar built per request) | 806.2 | 303.7 | 478.3 | 527.4 | 1.7× | 1.5× |
| `GET /` (index.html) | 133.8 | 71.2 | 134.5 | 135.1 | 1.0× | 1.0× |
| `GET /js/app.js?v=…` (bundle) | 210.1 | 117.3 | 282.7 | 281.2 | 0.7× | 0.7× |

## What has to be on the server

| | size |
| --- | --- |
| Rust: one binary (`server`, release build) | 21.1 MiB |
| Node: the `node` runtime binary | 105.4 MiB |
| Node: production dependencies (276 packages in node_modules) | 119.5 MiB |
| Node: node_modules of the checkout, development tools included | 203.5 MiB |

## Validity

Every measurement completed with 2xx answers only.
All connections were kept alive.
ᵃ ab itself used more than 85 % of one core: the load generator, not the server, limits this number (the true throughput is higher).

Response sizes (bytes per response including headers): status 1659/1636/1636/1636, groups 1424/1401/1401/1401, preferences 1675/1652/1652/1652, favorites 1494/1471/1471/1471, definitions 5243/5220/5220/5220, timetable 6532/6509/6509/6509, ical 17440/17417/17417/17417, index 51308/51285/51285/51285, appjs 261247/261224/261224/261224 (node/rust1/rust/rustsql).


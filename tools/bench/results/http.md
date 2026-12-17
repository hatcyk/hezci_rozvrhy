# HTTP benchmark: Node server against its Rust port

Measured 2026-12-17 on Apple M3, 8 cores, 16 GB, Darwin 25.5.0. 3 runs per server, 5 s per measurement, median shown;
both servers on 127.0.0.1 with in-memory stores and the same seed, load from ApacheBench (`ab -k`).
The numbers describe the servers themselves (routing, guards, JSON, calendar building, static files);
in production the round trips to Firestore are added to every API request on both sides.

## Start-up and memory

| | Node 22.16.0 (Express) | Rust, 1 worker thread | Rust, 8 worker threads | Node / Rust |
| --- | --- | --- | --- | --- |
| start to first answer, empty store | 420 (390–428) ms | 24 (15–27) ms | 26 (18–30) ms | 16× |
| memory (RSS) after start, empty store | 147.1 MiB | 13.4 MiB | 13.6 MiB | 11× |
| memory idle, school-sized store loaded | 176.4 MiB | 62.8 MiB | 63.0 MiB | 2.8× |
| memory peak during the load | 624.8 MiB | 78.0 MiB | 88.1 MiB | 7.1× |
| memory after the load | 624.8 MiB | 76.0 MiB | 88.1 MiB | 7.1× |

## Throughput, 1 connection (requests per second)

| request | Node 22.16.0 (Express) | Rust, 1 worker thread | Rust, 8 worker threads | Rust 1 thread / Node | Rust / Node |
| --- | --- | --- | --- | --- | --- |
| `GET /api/status` | 7,537 | 26,906 | 26,921 | 3.6× | 3.6× |
| `GET /api/groups/:class` | 6,509 | 18,660 | 18,518 | 2.9× | 2.8× |
| `GET /api/fcm/preferences/:user` (signed in) | 9,654 | 24,368 | 24,167 | 2.5× | 2.5× |
| `GET /api/favorites/:user` (signed in) | 9,709 | 26,034 | 25,952 | 2.7× | 2.7× |
| `GET /api/ical/Class/:id.ics` (calendar built per request) | 1,448 | 2,668 | 2,672 | 1.8× | 1.8× |
| `GET /` (index.html) | 7,188 | 13,841 | 13,746 | 1.9× | 1.9× |
| `GET /js/app.js?v=…` (bundle) | 4,907 | 8,618 | 7,376 | 1.8× | 1.5× |

## Throughput, 64 connections (requests per second)

| request | Node 22.16.0 (Express) | Rust, 1 worker thread | Rust, 8 worker threads | Rust 1 thread / Node | Rust / Node |
| --- | --- | --- | --- | --- | --- |
| `GET /api/status` | 9,297 | 65,095 ᵃ | 65,051 ᵃ | 7.0× | 7.0× |
| `GET /api/groups/:class` | 7,575 | 30,620 | 54,749 ᵃ | 4.0× | 7.2× |
| `GET /api/fcm/preferences/:user` (signed in) | 12,255 | 54,337 ᵃ | 70,383 ᵃ | 4.4× | 5.7× |
| `GET /api/favorites/:user` (signed in) | 12,267 | 63,573 ᵃ | 69,398 ᵃ | 5.2× | 5.7× |
| `GET /api/ical/Class/:id.ics` (calendar built per request) | 1,597 | 3,330 | 14,140 | 2.1× | 8.9× |
| `GET /` (index.html) | 12,047 | 38,532 | 36,611 | 3.2× | 3.0× |
| `GET /js/app.js?v=…` (bundle) | 8,186 | 18,402 | 16,991 | 2.2× | 2.1× |

## Latency

One connection: mean time per request in µs. 64 connections: 99th percentile in ms (ab reports whole milliseconds).

| request | node mean µs | rust1 mean µs | rust mean µs | node p99 ms | rust1 p99 ms | rust p99 ms |
| --- | --- | --- | --- | --- | --- | --- |
| `GET /api/status` | 133 | 37 | 37 | 8 | 2 | 2 |
| `GET /api/groups/:class` | 154 | 54 | 54 | 10 | 2 | 2 |
| `GET /api/fcm/preferences/:user` (signed in) | 104 | 41 | 41 | 7 | 1 | 2 |
| `GET /api/favorites/:user` (signed in) | 103 | 38 | 39 | 7 | 1 | 2 |
| `GET /api/ical/Class/:id.ics` (calendar built per request) | 690 | 375 | 374 | 57 | 20 | 9 |
| `GET /` (index.html) | 139 | 72 | 73 | 7 | 2 | 4 |
| `GET /js/app.js?v=…` (bundle) | 204 | 116 | 136 | 11 | 5 | 8 |

## Processor time of the server per 1000 requests (ms, 64 connections)

| request | Node 22.16.0 (Express) | Rust, 1 worker thread | Rust, 8 worker threads | Node / Rust |
| --- | --- | --- | --- | --- |
| `GET /api/status` | 124.6 | 15.1 | 16.0 | 7.8× |
| `GET /api/groups/:class` | 148.1 | 32.6 | 39.6 | 3.7× |
| `GET /api/fcm/preferences/:user` (signed in) | 98.9 | 18.4 | 26.6 | 3.7× |
| `GET /api/favorites/:user` (signed in) | 98.9 | 15.6 | 22.1 | 4.5× |
| `GET /api/ical/Class/:id.ics` (calendar built per request) | 662.5 | 300.6 | 482.7 | 1.4× |
| `GET /` (index.html) | 133.1 | 71.2 | 134.6 | 1.0× |
| `GET /js/app.js?v=…` (bundle) | 210.7 | 118.6 | 282.9 | 0.7× |

## What has to be on the server

| | size |
| --- | --- |
| Rust: one binary (`server`, release build) | 19.0 MiB |
| Node: the `node` runtime binary | 105.4 MiB |
| Node: production dependencies (276 packages in node_modules) | 119.5 MiB |
| Node: node_modules of the checkout, development tools included | 203.5 MiB |

## Validity

Every measurement completed with 2xx answers only.
All connections were kept alive.
ᵃ ab itself used more than 85 % of one core: the load generator, not the server, limits this number (the true throughput is higher).

Response sizes (bytes per response including headers): status 1691/1669/1669, groups 1457/1434/1434, preferences 1708/1685/1685, favorites 1527/1504/1504, ical 17473/17450/17450, index 51662/51639/51639, appjs 259730/259707/259707 (node/rust1/rust).


# Store benchmark: documents in memory against documents in a SQLite file

Measured 2026-12-18 on Apple M3, 8 cores, 16 GB.
5 rounds after one unrecorded warm-up, median (min–max) of the time per operation. One caller, no concurrency.
The memory store is what the tests and the earlier benchmarks ran on; the SQLite store is the server's store
in production (WAL journal, `synchronous = NORMAL`, every call on the blocking thread pool). The store holds a
school-sized content: 590 documents (390 timetables of 30 lessons, 200 users).

| operation | operations per round | memory | SQLite file | SQLite / memory |
| --- | --- | --- | --- | --- |
| read one timetable (`GET /api/data/timetables/…`) | 20,000 | 14.4 µs (14.2 µs–14.6 µs) | 43.7 µs (43.6 µs–44.1 µs) | 3.0× |
| read one user's document (every signed-in request) | 20,000 | 1.2 µs (1.2 µs–1.2 µs) | 7.4 µs (7.4 µs–7.5 µs) | 6.3× |
| list the users with notifications on (200 users, the notification job) | 400 | 186 µs (184 µs–188 µs) | 534 µs (532 µs–537 µs) | 2.9× |
| list every timetable (390 documents, the overviews of a prefetch run) | 40 | 6.73 ms (6.66 ms–7.11 ms) | 14.4 ms (14.3 ms–14.4 ms) | 2.1× |
| save a user's favourites (merge into one document) | 4,000 | 3.8 µs (3.8 µs–3.9 µs) | 32.0 µs (31.9 µs–32.3 µs) | 8.3× |
| read, change and write one document guarded by its version | 4,000 | 4.3 µs (4.3 µs–4.4 µs) | 44.5 µs (43.3 µs–44.9 µs) | 10× |
| write all 390 timetables in one commit (a prefetch run with everything changed) | 10 | 27.3 ms (26.9 ms–27.6 ms) | 40.0 ms (39.8 ms–40.1 ms) | 1.5× |

## Size on disk

After the run: database file 3.5 MiB, write-ahead log 0.0 MiB, shared-memory index 0.0 MiB.
The log is folded back into the database file by SQLite (automatically after about 1000 pages, and when the last connection closes).

## What this does and does not say

- Both stores filter, order and apply writes with the same code; the difference is reading and writing the rows:
  JSON text to and from the file, the transaction, and the hop to a blocking thread.
- A listing reads and parses every document of the collection and filters afterwards, in both stores.
- The round trip to Firestore that these calls replace is a network request and is not measured here.
- `synchronous = NORMAL` in WAL mode does not wait for the disk on every commit: after a power failure the last
  commits can be missing, the database stays consistent.

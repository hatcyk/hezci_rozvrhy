'use strict';
// Report of the store benchmark: node tools/bench/store-report.js <store.jsonl> <store.md>
const fs = require('fs');
const os = require('os');

const [, , input, output] = process.argv;
if (!input || !output) {
    console.error('usage: store-report.js <store.jsonl> <store.md>');
    process.exit(2);
}

const rows = fs.readFileSync(input, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line));
const ops = rows.filter((r) => r.kind === 'op');
const size = rows.find((r) => r.kind === 'size');

const LABELS = {
    read_timetable: 'read one timetable (`GET /api/data/timetables/…`)',
    read_user: "read one user's document (every signed-in request)",
    list_users: 'list the users with notifications on (200 users, the notification job)',
    list_timetables: 'list every timetable (390 documents, the overviews of a prefetch run)',
    write_user: "save a user's favourites (merge into one document)",
    transaction: 'read, change and write one document guarded by its version',
    write_timetables: 'write all 390 timetables in one commit (a prefetch run with everything changed)',
};

const median = (values) => {
    const v = [...values].sort((a, b) => a - b);
    return v.length % 2 ? v[(v.length - 1) / 2] : (v[v.length / 2 - 1] + v[v.length / 2]) / 2;
};
const of = (store, name) => ops.filter((r) => r.store === store && r.case === name).map((r) => r.per_op_us);
const time = (us) => (us >= 10000 ? `${(us / 1000).toFixed(1)} ms` : us >= 1000 ? `${(us / 1000).toFixed(2)} ms` : us >= 100 ? `${Math.round(us)} µs` : `${us.toFixed(1)} µs`);
const cell = (values) => `${time(median(values))} (${time(Math.min(...values))}–${time(Math.max(...values))})`;
const mib = (bytes) => `${(bytes / 2 ** 20).toFixed(1)} MiB`;

const cases = [...new Set(ops.map((r) => r.case))];
const rounds = Math.max(...ops.map((r) => r.round));
const lines = [
    '# Store benchmark: documents in memory against documents in a SQLite file',
    '',
    `Measured ${new Date().toISOString().slice(0, 10)} on ${os.cpus()[0].model}, ${os.cpus().length} cores, ${Math.round(os.totalmem() / 2 ** 30)} GB.`,
    `${rounds} rounds after one unrecorded warm-up, median (min–max) of the time per operation. One caller, no concurrency.`,
    'The memory store is what the tests and the earlier benchmarks ran on; the SQLite store is the server\'s store',
    'in production (WAL journal, `synchronous = NORMAL`, every call on the blocking thread pool). The store holds a',
    `school-sized content: ${size ? size.documents : '590'} documents (390 timetables of 30 lessons, 200 users).`,
    '',
    '| operation | operations per round | memory | SQLite file | SQLite / memory |',
    '| --- | --- | --- | --- | --- |',
];
for (const name of cases) {
    const memory = of('memory', name);
    const sqlite = of('sqlite', name);
    const iterations = ops.find((r) => r.case === name).iterations;
    const ratio = median(sqlite) / median(memory);
    lines.push(`| ${LABELS[name] || name} | ${iterations.toLocaleString('en-US')} | ${cell(memory)} | ${cell(sqlite)} | ${ratio.toFixed(ratio >= 10 ? 0 : 1)}× |`);
}
lines.push('');
if (size) {
    lines.push('## Size on disk', '',
        `After the run: database file ${mib(size.database_bytes)}, write-ahead log ${mib(size.wal_bytes)}, shared-memory index ${mib(size.shm_bytes)}.`,
        'The log is folded back into the database file by SQLite (automatically after about 1000 pages, and when the last connection closes).', '');
}
lines.push('## What this does and does not say', '',
    '- Both stores filter, order and apply writes with the same code; the difference is reading and writing the rows:',
    '  JSON text to and from the file, the transaction, and the hop to a blocking thread.',
    '- A listing reads and parses every document of the collection and filters afterwards, in both stores.',
    '- The round trip to Firestore that these calls replace is a network request and is not measured here.',
    '- `synchronous = NORMAL` in WAL mode does not wait for the disk on every commit: after a power failure the last',
    '  commits can be missing, the database stays consistent.', '');
fs.writeFileSync(output, lines.join('\n'));

'use strict';
// Core-computation benchmark: node tools/bench/core.js <case> <iterations>
// Counterpart of server-rs/examples/bench_core.rs: same cases, inputs and checksums.
// Requires only pure backend modules (no firebase, no .env).
const fs = require('fs');
const path = require('path');
const crypto = require('crypto');

const root = path.join(__dirname, '..', '..');
// Modules are required lazily (per case), so a cold run only pays for what the case uses.
const mod = (name) => require(path.join(root, 'backend', name));

const [, , benchCase, iterArg] = process.argv;
const iterations = Number(iterArg);
if (!benchCase || !Number.isInteger(iterations) || iterations < 0) {
    console.error('usage: core.js <case> <iterations>');
    process.exit(2);
}

const fixture = (name) => fs.readFileSync(path.join(root, 'test', 'fixtures', name), 'utf8');
const bytes = (s) => Buffer.byteLength(s, 'utf8');

// Deterministic modification, rule by lesson index i (same in bench_core.rs):
// i%30==0 room changed, i%30==10 removed, i%30==20 teacher changed.
function modified(lessons) {
    return lessons.map((src, i) => {
        const l = { ...src };
        switch (i % 30) {
            case 0: {
                const old = l.room ?? '';
                l.room = 'Z9';
                l.changed = true;
                l.changeInfo = { raw: `room ${old}`, description: `Změna učebny z ${old}` };
                break;
            }
            case 10:
                l.type = 'removed';
                l.changed = true;
                l.changeInfo = { raw: 'removed', description: 'Vyučování odpadá' };
                break;
            case 20: {
                const old = l.teacher;
                l.teacher = 'Nový Učitel';
                l.changed = true;
                l.changeInfo = { raw: `teacher ${old}`, description: `Suplování za ${old}` };
                break;
            }
            default:
        }
        return l;
    });
}

// Setup (not timed). Only what the case needs, so a cold run does not pay for the others.
const now = new Date('2026-09-08T10:00:00Z');
const parseTimetablePage = mod('bakalari-parser').parseTimetablePage;
const sample = benchCase === 'parse_sample' ? fixture('timetable-sample.html') : '';
const embedded = fixture('timetable-embedded.html');
const needsPage = ['detect_changes', 'summaries', 'aggregates', 'ical'].includes(benchCase);
const page = needsPage ? parseTimetablePage(embedded, { now }) : { lessons: [], hours: [], daysOff: [], weekStart: null };
const oldLessons = page.lessons;
const newLessons = needsPage ? modified(oldLessons) : [];
const meta = { type: 'Class', id: '3A', name: '3.A', scheduleType: 'Actual' };
const cd = ['detect_changes', 'summaries'].includes(benchCase) ? mod('change-detector') : {};
const { detectTimetableChanges, createChangeSummary, createDetailedChangeSummary } = cd;
const changes = benchCase === 'summaries' ? detectTimetableChanges(oldLessons, newLessons, meta) : [];
const { buildChangesAggregate, buildFreeRoomsAggregate, stableStringify } = benchCase === 'aggregates' ? mod('aggregates') : {};
const snaps = benchCase === 'aggregates' ? Array.from({ length: 130 }, (_, i) => ({
    id: `id${i}`,
    name: `T${String((i * 7) % 130).padStart(3, '0')}`,
    weekStart: page.weekStart,
    lessons: newLessons.filter((_, j) => (j + i) % 3 !== 0),
})) : [];
const buildCalendar = benchCase === 'ical' ? mod('ical').buildCalendar : null;
const icalSnap = { data: newLessons, weekStart: page.weekStart, daysOff: page.daysOff, lastUpdate: '2026-09-08T08:00:00Z' };
const timetable = { type: 'Class', id: '3A', name: '3.A' };
const sources = [{ schedule: 'actual', snapshot: icalSnap }, { schedule: 'next', snapshot: icalSnap }];
let sha = null;
let sink = null;

let checksum = 0;
const start = process.hrtime.bigint();
for (let it = 0; it < iterations; it++) {
    switch (benchCase) {
        case 'parse_sample':
            sink = parseTimetablePage(sample, { now });
            checksum += sink.lessons.length;
            break;
        case 'parse_embedded':
            sink = parseTimetablePage(embedded, { now });
            checksum += sink.lessons.length;
            break;
        case 'parse_school':
            for (let k = 0; k < 390; k++) {
                sink = parseTimetablePage(embedded, { now });
                checksum += sink.lessons.length;
            }
            break;
        case 'detect_changes':
            sink = detectTimetableChanges(oldLessons, newLessons, meta);
            checksum += sink.length;
            break;
        case 'summaries': {
            const a = createChangeSummary(changes);
            const b = createDetailedChangeSummary(changes, { maxBytes: 2500 });
            checksum += bytes(a) + bytes(b);
            break;
        }
        case 'aggregates': {
            const c = buildChangesAggregate(snaps, { generatedAt: '2026-09-08T10:00:00.000Z' });
            const f = buildFreeRoomsAggregate(snaps, { generatedAt: '2026-09-08T10:00:00.000Z', hours: page.hours });
            checksum += bytes(stableStringify(c)) + bytes(stableStringify(f));
            break;
        }
        case 'ical': {
            const text = buildCalendar({ timetable, sources, groups: [], now, env: {} });
            checksum += bytes(text);
            if (sha === null) sha = crypto.createHash('sha256').update(text).digest('hex');
            break;
        }
        default:
            console.error(`unknown case ${benchCase}`);
            process.exit(2);
    }
}
const elapsedNs = process.hrtime.bigint() - start;
void sink;
const totalMs = Number(elapsedNs) / 1e6;
const out = {
    runtime: 'node', case: benchCase, iterations,
    total_ms: totalMs, per_op_us: iterations > 0 ? (totalMs * 1000) / iterations : 0, checksum,
};
if (sha) out.sha256 = sha;
console.log(JSON.stringify(out));

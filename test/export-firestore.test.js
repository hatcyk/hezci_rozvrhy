const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { Firestore, FieldValue, GeoPoint, Timestamp } = require('firebase-admin/firestore');

const { createFakeFirestore } = require('./helpers/fake-firestore');
const { exportFirestore, COLLECTIONS, FORMAT, Refusal } = require('../scripts/export-firestore');

const ROOT = path.join(__dirname, '..');
const FIXTURE = path.join(__dirname, 'fixtures', 'firestore-export-sample.jsonl');
const EXPORTED_AT = new Date('2026-12-18T09:30:00.000Z');

/** A new, not yet existing file in a fresh temporary directory (outside the repository). */
function tempTarget(name = 'export.jsonl') {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'export-firestore-'));
    return path.join(dir, name);
}

const lines = (file) => fs.readFileSync(file, 'utf8').split('\n');
const parsed = (file) => lines(file).filter(Boolean).map((line) => JSON.parse(line));
const quiet = () => {};

function at(iso, nanos = 0) {
    return new Timestamp(Math.floor(Date.parse(iso) / 1000), nanos);
}

/** The fixed database of the committed sample export (read by server-rs/tests/import_firestore.rs too). */
function sampleDatabase() {
    return createFakeFirestore({
        'users/anon-1': {
            tokens: ['fcm-token-sample-1', 'fcm-token-sample-2'],
            notificationsEnabled: true,
            preferences: { changes: { substitution: true, cancellation: false }, empty: {} },
            watchedTimetables: [{ type: 'Class', id: '4A', scheduleType: 'Actual', groupFilters: [] }],
            createdAt: at('2025-09-01T07:00:00Z', 123456789),
            roundsUp: at('2025-09-01T07:00:00Z', 999600000),
            history: [at('2026-01-01T00:00:00Z'), { at: at('2026-02-03T04:05:06Z', 7000000), list: [[at('1970-01-01T00:00:00Z')]] }],
            score: 1.5,
            wholeDouble: 2.0,
            count: 42,
            negative: -7,
            largest: 9007199254740991,
            tiny: 1e-300,
            notANumber: NaN,
            infinite: -Infinity,
            nothing: null,
            emptyArray: [],
            'key.with.dots': 'dots',
            'key with space': 'space',
            $dollar: 'dollar',
            notATimestamp: { $timestamp: '2026-01-01T00:00:00Z', other: 1 },
            numberStamp: { $timestamp: 5 },
        },
        'users/anon 2 ž%"\'': {
            text: 'Žluťoučký kůň úpěl ďábelské ódy 😀',
            escapes: 'quote " backslash \\ newline \n tab \t control \u0001',
            tokens: [],
        },
        'users/empty': {},
        'userMigrations/anonymous-1700000000000': { to: 'anon-1', at: at('2026-11-20T18:00:00Z') },
        'system/health': { isHealthy: true, at: at('2026-12-01T10:00:00Z', 123000000) },
        'metadata/lastPrefetch': { timestamp: '2026-12-17T08:30:00.000Z', status: 'ok' },
        'definitions/current': { classes: [{ id: '4A', name: '4.A' }], teachers: [], rooms: [] },
        'timetables/Class_4A_Actual': { data: [{ day: 0, hour: 1, subject: 'M', room: 'R1' }] },
        'aggregates/changes_Actual': { generatedAt: '2026-12-17T08:30:00.000Z', items: [] },
        'changes/Class_4A_Actual_1': { sent: false, createdAt: at('2026-12-17T08:30:00Z'), changes: [{ type: 'substitution' }] },
        'runs/prefetch-1': { job: 'prefetch', ok: true, durationMs: 1234 },
        // audit and lesson_notifications_sent stay empty
    });
}

test('COLLECTIONS are the names and the order of COLLECTIONS in server-rs/src/store_copy.rs', () => {
    const rust = fs.readFileSync(path.join(ROOT, 'server-rs', 'src', 'store_copy.rs'), 'utf8');
    const block = rust.match(/pub const COLLECTIONS: &\[&str\] = &\[([\s\S]*?)\];/);
    assert.ok(block, 'COLLECTIONS not found in store_copy.rs');
    const names = [...block[1].matchAll(/"([^"]+)"/g)].map((m) => m[1]);
    assert.ok(names.length >= 10, names.join(','));
    assert.deepEqual(COLLECTIONS, names);
});

test('the committed sample export is exactly what the script writes for the sample database', async () => {
    const target = tempTarget();
    await exportFirestore(sampleDatabase(), target, { now: EXPORTED_AT, log: quiet });
    const written = fs.readFileSync(target);
    if (process.env.UPDATE_FIXTURES === '1') fs.writeFileSync(FIXTURE, written);
    assert.ok(fs.existsSync(FIXTURE), 'run with UPDATE_FIXTURES=1 to create the fixture');
    assert.ok(written.equals(fs.readFileSync(FIXTURE)), 'the sample export changed: check it, then UPDATE_FIXTURES=1');
});

test('format: header, one line per document, footer with the counts; every value type', async () => {
    const target = tempTarget();
    const printed = [];
    const result = await exportFirestore(sampleDatabase(), target, { now: EXPORTED_AT, log: (l) => printed.push(l) });
    const text = fs.readFileSync(target, 'utf8');
    assert.ok(text.endsWith('}\n'), 'every line ends with a newline');
    const rows = parsed(target);

    assert.deepEqual(rows[0], { format: FORMAT, exportedAt: '2026-12-18T09:30:00.000Z', collections: COLLECTIONS });
    const counts = {
        users: 3, userMigrations: 1, system: 1, metadata: 1, definitions: 1, timetables: 1,
        aggregates: 1, changes: 1, runs: 1, audit: 0, lesson_notifications_sent: 0,
    };
    assert.deepEqual(rows.at(-1), { end: true, documents: 11, counts });
    assert.deepEqual(result.counts, counts);
    assert.equal(result.documents, 11);
    const docs = rows.slice(1, -1);
    assert.equal(docs.length, 11);
    for (const row of docs) assert.deepEqual(Object.keys(row), ['path', 'data']);
    // collections in the order of the list, documents ordered by id inside each
    assert.deepEqual(docs.map((d) => d.path), [
        'users/anon 2 ž%"\'', 'users/anon-1', 'users/empty',
        'userMigrations/anonymous-1700000000000', 'system/health', 'metadata/lastPrefetch',
        'definitions/current', 'timetables/Class_4A_Actual', 'aggregates/changes_Actual',
        'changes/Class_4A_Actual_1', 'runs/prefetch-1',
    ]);

    const user = docs.find((d) => d.path === 'users/anon-1').data;
    // timestamps at any depth, milliseconds, Z; sub-millisecond precision rounded like toDate()
    assert.deepEqual(user.createdAt, { $timestamp: '2025-09-01T07:00:00.123Z' });
    assert.deepEqual(user.roundsUp, { $timestamp: '2025-09-01T07:00:01.000Z' });
    assert.deepEqual(user.history, [
        { $timestamp: '2026-01-01T00:00:00.000Z' },
        { at: { $timestamp: '2026-02-03T04:05:06.007Z' }, list: [[{ $timestamp: '1970-01-01T00:00:00.000Z' }]] },
    ]);
    assert.equal(user.score, 1.5);
    assert.equal(user.wholeDouble, 2);
    assert.match(text, /"wholeDouble":2[,}]/);
    assert.equal(user.largest, 9007199254740991);
    assert.equal(user.tiny, 1e-300);
    assert.equal(user.notANumber, null);
    assert.equal(user.infinite, null);
    assert.ok('nothing' in user && user.nothing === null);
    assert.deepEqual(user.emptyArray, []);
    assert.deepEqual(user.preferences.empty, {});
    assert.equal(user['key.with.dots'], 'dots');
    assert.deepEqual(user.notATimestamp, { $timestamp: '2026-01-01T00:00:00Z', other: 1 });
    assert.deepEqual(user.numberStamp, { $timestamp: 5 });
    assert.deepEqual(docs.find((d) => d.path === 'users/empty').data, {});
    const odd = docs.find((d) => d.path.startsWith('users/anon 2')).data;
    assert.equal(odd.escapes, 'quote " backslash \\ newline \n tab \t control \u0001');
    assert.equal(odd.text, 'Žluťoučký kůň úpěl ďábelské ódy 😀');

    assert.equal(result.nonFinite, 2);
    assert.deepEqual(printed, [
        'users: 3', 'userMigrations: 1', 'system: 1', 'metadata: 1', 'definitions: 1', 'timetables: 1',
        'aggregates: 1', 'changes: 1', 'runs: 1', 'audit: 0', 'lesson_notifications_sent: 0',
        `Total: 11 documents -> ${target}`,
        'Non-finite numbers written as null: 2',
        'Not exported (in Firestore, not in the list): none',
    ]);
});

test('paging: several pages per collection, each document exactly once, every page bounded', async () => {
    const initial = {};
    for (let i = 0; i < 7; i += 1) initial[`users/u${i}`] = { n: i, tokens: [`t${i}`] };
    for (let i = 0; i < 6; i += 1) initial[`runs/r${i}`] = { n: i };
    const db = createFakeFirestore(initial);
    const queries = [];
    db._failQuery = (state) => { queries.push(state); return null; };
    const target = tempTarget();
    const result = await exportFirestore(db, target, { pageSize: 3, log: quiet });

    assert.equal(result.counts.users, 7);
    assert.equal(result.counts.runs, 6);
    const docs = parsed(target).slice(1, -1);
    assert.deepEqual(docs.filter((d) => d.path.startsWith('users/')).map((d) => d.data.n), [0, 1, 2, 3, 4, 5, 6]);
    assert.deepEqual(docs.filter((d) => d.path.startsWith('runs/')).map((d) => d.data.n), [0, 1, 2, 3, 4, 5]);
    for (const q of queries) {
        assert.equal(q.limit, 3);
        assert.equal(q.orders.length, 1);
        assert.equal(String(q.orders[0].field), '__name__');
    }
    const of = (c) => queries.filter((q) => q.collection === c).map((q) => (q.startAfter ? q.startAfter.id : null));
    // 3 + 3 + 1: the short page ends it; 3 + 3 + 0: a full page asks once more
    assert.deepEqual(of('users'), [null, 'u2', 'u5']);
    assert.deepEqual(of('runs'), [null, 'r2', 'r5']);
    // every other collection: one (empty) page
    for (const c of COLLECTIONS.filter((c) => c !== 'users' && c !== 'runs')) assert.deepEqual(of(c), [null], c);
});

test('the file is new, private (0600) and never overwrites an existing one', async () => {
    const target = tempTarget();
    await exportFirestore(createFakeFirestore({ 'users/a': { tokens: ['x'] } }), target, { log: quiet });
    if (process.platform !== 'win32') assert.equal(fs.statSync(target).mode & 0o777, 0o600);

    const before = fs.readFileSync(target);
    const db = createFakeFirestore({ 'users/b': { tokens: ['y'] } });
    await assert.rejects(exportFirestore(db, target, { log: quiet }), (e) => e instanceof Refusal && /already exists/.test(e.message));
    assert.ok(fs.readFileSync(target).equals(before), 'the existing file is untouched');
    assert.equal(db._log.filter((l) => l.op === 'query').length, 0, 'nothing was read');
});

test('a target inside the repository is refused before anything is read or written', async () => {
    const db = createFakeFirestore({ 'users/a': { tokens: ['x'] } });
    for (const inside of [path.join(ROOT, 'firestore-export-test.jsonl'), path.join(ROOT, 'public', 'firestore-export-test.jsonl')]) {
        await assert.rejects(exportFirestore(db, inside, { log: quiet }), (e) => e instanceof Refusal && /inside the repository/.test(e.message));
        assert.equal(fs.existsSync(inside), false);
    }
    await assert.rejects(exportFirestore(db, path.join(tempTarget(), 'missing-dir', 'x.jsonl'), { log: quiet }), Refusal);
    assert.deepEqual(db._log, []);
});

test('a failure while reading removes the partial file', async () => {
    const initial = {};
    for (let i = 0; i < 5; i += 1) initial[`users/u${i}`] = { tokens: [`t${i}`] };
    initial['changes/c1'] = { sent: false };
    const db = createFakeFirestore(initial);
    let pages = 0;
    db._failQuery = (state) => {
        if (state.collection === 'users') pages += 1;
        return state.collection === 'users' && pages === 2 ? new Error('14 UNAVAILABLE: simulated outage') : null;
    };
    const target = tempTarget();
    await assert.rejects(exportFirestore(db, target, { pageSize: 2, log: quiet }), /UNAVAILABLE/);
    assert.equal(fs.existsSync(target), false, 'the partial file is gone');
    assert.deepEqual(fs.readdirSync(path.dirname(target)), []);
});

test('values that are not plain JSON stop the export, naming the path and the field, never the value', async () => {
    const reference = new Firestore({ projectId: 'demo-export-test' }).doc('users/secret-ref-target');
    const cases = [
        ['GeoPoint', new GeoPoint(49.123456, 16.654321), /49\.12|16\.65/],
        ['DocumentReference', reference, /secret-ref-target/],
        ['Buffer', Buffer.from('secret-bytes'), /secret-bytes|c2VjcmV0/],
        ['VectorValue', FieldValue.vector([0.25, 0.75]), /0\.25|0\.75/],
        ['bigint', 12345678901234567890n, /12345678901234567890/],
    ];
    for (const [type, value, leak] of cases) {
        const db = createFakeFirestore({
            'users/a-ok': { tokens: ['token-before'] },
            'users/b-bad': { tokens: ['secret-token'], prefs: { list: [1, { deep: value }] } },
        });
        const target = tempTarget();
        const error = await exportFirestore(db, target, { log: quiet }).then(() => null, (e) => e);
        assert.ok(error, `${type}: the export must fail`);
        assert.equal(error.message, `users/b-bad: field prefs.list[1].deep: a ${type} value cannot be exported`);
        assert.doesNotMatch(error.message, leak);
        assert.doesNotMatch(error.message, /secret-token|token-before/);
        assert.equal(fs.existsSync(target), false, `${type}: the partial file is removed`);
    }
});

test('a map whose only key is $timestamp with a string would be misread: the export stops', async () => {
    for (const [data, field] of [
        [{ x: { $timestamp: 'secret-looking-like-a-time' } }, 'x'],
        [{ a: [{ $timestamp: '2026-01-01T00:00:00.000Z' }] }, 'a[0]'],
        [{ $timestamp: 'whole-document' }, '(document)'],
    ]) {
        const db = createFakeFirestore({ 'system/x': data });
        const target = tempTarget();
        await assert.rejects(exportFirestore(db, target, { log: quiet }), (e) => {
            assert.equal(e.message, `system/x: field ${field}: a map whose only key is $timestamp would be read as a timestamp`);
            assert.doesNotMatch(e.message, /secret|whole-document|2026/);
            return true;
        });
        assert.equal(fs.existsSync(target), false);
    }
});

test('root collections outside the list are named (names only) and not exported', async () => {
    const db = createFakeFirestore({
        'users/a': { tokens: ['x'] },
        'notes/n1': { secret: 'secret-note' },
        'zzz_forgotten/f': { tokens: ['secret-token'] },
    });
    const printed = [];
    const target = tempTarget();
    const result = await exportFirestore(db, target, { log: (l) => printed.push(l) });
    assert.deepEqual(result.notExported, ['notes', 'zzz_forgotten']);
    assert.ok(printed.includes('Not exported (in Firestore, not in the list): notes, zzz_forgotten'));
    assert.doesNotMatch(fs.readFileSync(target, 'utf8'), /secret/);
    assert.doesNotMatch(printed.join('\n'), /secret|"x"/);
});

test('an empty database gives a valid file with zero counts', async () => {
    const target = tempTarget();
    const result = await exportFirestore(createFakeFirestore(), target, { now: EXPORTED_AT, log: quiet });
    const rows = parsed(target);
    assert.equal(rows.length, 2);
    assert.equal(result.documents, 0);
    assert.deepEqual(rows[1], { end: true, documents: 0, counts: Object.fromEntries(COLLECTIONS.map((c) => [c, 0])) });
});

test('nothing of the documents is printed', async () => {
    const printed = [];
    await exportFirestore(sampleDatabase(), tempTarget(), { log: (l) => printed.push(l) });
    const out = printed.join('\n');
    for (const secret of ['fcm-token', 'Žluťoučký', '4.A', 'substitution', '2025-09-01']) assert.ok(!out.includes(secret), secret);
});

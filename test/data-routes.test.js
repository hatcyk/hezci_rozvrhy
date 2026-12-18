// Read API /api/data (server-rs/STORAGE.md, "Read API") on the real app with the fake Firestore.
// Synthetic data only. Bodies are compared as text: the contract is byte for byte.
const test = require('node:test');
const assert = require('node:assert/strict');
const { createFakeFirestore, stubFirebase, stubModule, listen } = require('./helpers/fake-firestore');

process.env.NODE_ENV = 'test';
delete process.env.CORS_ORIGINS;

const db = createFakeFirestore({
    'definitions/current': {
        classes: [{ id: '1A', name: 'Class 1A' }],
        teachers: [{ id: 'T1' }],
        rooms: [{ id: 'R1' }],
    },
    'timetables/Class_1A_Actual': { data: [{ lesson: 1, subject: 'Maths' }] },
    'timetables/Class_1A_Permanent': { data: [{ lesson: 2 }] },
    'timetables/Teacher_T1_Next': { data: [] },
    'timetables/Class_2C_Next': { data: 'not an array' },
    'timetables/Class_2D_Actual': { status: 'ok' },
    [`timetables/Class_${'a'.repeat(64)}_Actual`]: { data: [{ lesson: 3 }] },
    'timetables/Room_Učebna-č.3_Actual': { data: [{ room: 'Učebna' }] },
    'aggregates/changes_Actual': { generatedAt: '2026-12-17T08:30:00.000Z', items: [] },
    'aggregates/changes_Next': { generatedAt: '2026-12-17T08:30:00.000Z', items: [{ id: 1 }] },
    'aggregates/freeRooms_Actual': { generatedAt: '2026-12-17T08:30:00.000Z', days: {} },
    'aggregates/freeRooms_Next': { generatedAt: '2026-12-17T08:30:00.000Z', days: { Mon: [] } },
    'metadata/lastPrefetch': { timestamp: '2026-12-17T08:30:00.000Z', status: 'ok' },
});

// The fake Firestore clones every document, so a Firestore Timestamp (a method on
// an object) cannot be stored in it. These documents are answered from here instead.
const rawDocs = new Map();
// Documents whose read fails (a store error).
const failing = new Set();
const ts = (iso) => ({ toDate() { return new Date(iso); } });

const collection = db.collection.bind(db);
db.collection = (name) => {
    const c = collection(name);
    return {
        ...c,
        doc: (id) => {
            const path = `${name}/${id}`;
            const ref = c.doc(id);
            if (failing.has(path)) return { ...ref, get: async () => { throw new Error('simulated store outage'); } };
            if (rawDocs.has(path)) return { ...ref, get: async () => ({ id, ref, exists: true, data: () => rawDocs.get(path) }) };
            return ref;
        },
    };
};

stubFirebase(db);
stubModule('backend/prefetch.js', { prefetchAllData: async () => ({ success: true }) });
stubModule('backend/lesson-reminder.js', { sendLessonReminders: async () => ({ sent: 0, users: 0, skipped: 0 }), getPragueTime: () => new Date(), lessonTimes: [] });

const { createApp } = require('../routes');

const A = 'anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f';
const asUser = (uid) => ({ authorization: `Bearer valid:${uid}` });
const UNAUTH = 'Missing Authorization: Bearer <Firebase ID token>';
const INVALID = 'Invalid or expired ID token';

let base, close;
test.before(async () => {
    console.log = () => {};   // keep the test output readable
    console.error = () => {};
    ({ base, close } = await listen(createApp({ staticDir: null })));
});
test.after(() => close());

const get = (p, headers = asUser(A)) => fetch(base + p, { headers });

/** A GET with exactly the headers given (fetch adds Cache-Control to conditional requests). */
function rawGet(p, headers) {
    const http = require('node:http');
    const { port } = new URL(base);
    return new Promise((resolve, reject) => {
        const r = http.request({ host: '127.0.0.1', port, method: 'GET', path: p, headers }, (res) => {
            let body = '';
            res.on('data', (c) => { body += c; });
            res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body }));
        });
        r.on('error', reject);
        r.end();
    });
}

/** Runs fn with a document replaced (or removed when value is undefined), then restores it. */
async function withDoc(path, value, fn) {
    const saved = db._store.get(path);
    if (value === undefined) db._store.delete(path);
    else db._store.set(path, structuredClone(value));
    try {
        await fn();
    } finally {
        if (saved === undefined) db._store.delete(path);
        else db._store.set(path, saved);
    }
}

/** Runs fn with a document answered from rawDocs (value undefined: the document is missing). */
async function withRaw(path, value, fn) {
    rawDocs.set(path, value);
    try {
        await fn();
    } finally {
        rawDocs.delete(path);
    }
}

// ─── authentication ──────────────────────────────────────────────────────────

test('bez tokenu: 401 s přesným textem, na všech GET trasách', async () => {
    for (const p of ['/api/data/definitions', '/api/data/timetables/Class/1A/Actual', '/api/data/aggregates/changes_Actual', '/api/data/last-update']) {
        const r = await get(p, {});
        assert.equal(r.status, 401, p);
        assert.equal(await r.text(), JSON.stringify({ error: UNAUTH }), p);
    }
});

test('neplatný token: 401 s přesným textem', async () => {
    const r = await get('/api/data/definitions', { authorization: 'Bearer not-a-token' });
    assert.equal(r.status, 401);
    assert.equal(await r.text(), JSON.stringify({ error: INVALID }));
});

test('pořadí kontrol: bez tokenu je 401 i pro neplatné parametry', async () => {
    const r = await get('/api/data/timetables/Student/1A/Actual', {});
    assert.equal(r.status, 401);
    assert.equal(await r.text(), JSON.stringify({ error: UNAUTH }));
});

// ─── definitions ─────────────────────────────────────────────────────────────

test('definitions: 200 s přesným JSON, hlavička Cache-Control a slabý ETag', async () => {
    const r = await get('/api/data/definitions');
    assert.equal(r.status, 200);
    assert.equal(r.headers.get('cache-control'), 'private, no-cache');
    assert.equal(await r.text(), '{"classes":[{"id":"1A","name":"Class 1A"}],"teachers":[{"id":"T1"}],"rooms":[{"id":"R1"}]}');
});

test('definitions: chybějící nebo nepole je []', async () => {
    await withDoc('definitions/current', { classes: 'x', rooms: [{ id: 'R2' }] }, async () => {
        const r = await get('/api/data/definitions');
        assert.equal(await r.text(), '{"classes":[],"teachers":[],"rooms":[{"id":"R2"}]}');
    });
});

test('definitions: dokument chybí → 404', async () => {
    await withDoc('definitions/current', undefined, async () => {
        const r = await get('/api/data/definitions');
        assert.equal(r.status, 404);
        assert.equal(await r.text(), '{"error":"Definitions not available"}');
    });
});

// ─── timetables ──────────────────────────────────────────────────────────────

test('timetable: 200 s přesným JSON', async () => {
    const r = await get('/api/data/timetables/Class/1A/Actual');
    assert.equal(r.status, 200);
    assert.equal(r.headers.get('cache-control'), 'private, no-cache');
    assert.equal(await r.text(), '{"data":[{"lesson":1,"subject":"Maths"}]}');
});

test('timetable: schedule Permanent a Teacher', async () => {
    assert.equal(await (await get('/api/data/timetables/Class/1A/Permanent')).text(), '{"data":[{"lesson":2}]}');
    assert.equal(await (await get('/api/data/timetables/Teacher/T1/Next')).text(), '{"data":[]}');
});

test('timetable: pole data chybí nebo není pole → {"data":[]}', async () => {
    assert.equal(await (await get('/api/data/timetables/Class/2D/Actual')).text(), '{"data":[]}');
    assert.equal(await (await get('/api/data/timetables/Class/2C/Next')).text(), '{"data":[]}');
});

test('timetable: dokument neexistuje → 404', async () => {
    const r = await get('/api/data/timetables/Class/9Z/Actual');
    assert.equal(r.status, 404);
    assert.equal(await r.text(), '{"error":"Timetable not available"}');
});

test('timetable: neplatný type, schedule nebo id → 400 "Invalid timetable"', async () => {
    const bad = [
        '/api/data/timetables/class/1A/Actual',          // type is case-sensitive
        '/api/data/timetables/Student/1A/Actual',
        '/api/data/timetables/Class/1A/actual',          // schedule is case-sensitive
        '/api/data/timetables/Class/1A/Previous',
        `/api/data/timetables/Class/${'a'.repeat(65)}/Actual`,
        '/api/data/timetables/Class/1A%2Fx/Actual',      // "/" after decoding
        '/api/data/timetables/Class/1A%00/Actual',       // control character
        '/api/data/timetables/Class/1A%1F/Actual',
        '/api/data/timetables/Class/1A%7F/Actual',
        `/api/data/timetables/Class/${'😀'.repeat(65)}/Actual`, // 65 characters (code points)
    ];
    for (const p of bad) {
        const r = await get(p);
        assert.equal(r.status, 400, p);
        assert.equal(await r.text(), '{"error":"Invalid timetable"}', p);
    }
});

test('timetable: id s 64 znaky projde, 64 emoji (code points) také', async () => {
    const r = await get(`/api/data/timetables/Class/${'a'.repeat(64)}/Actual`);
    assert.equal(r.status, 200);
    assert.equal(await r.text(), '{"data":[{"lesson":3}]}');
    // 64 emoji are 64 characters (128 UTF-16 units): accepted, the document is missing so 404
    const emoji = await get(`/api/data/timetables/Class/${encodeURIComponent('😀'.repeat(64))}/Actual`);
    assert.equal(emoji.status, 404);
});

test('timetable: id s českými znaky (percent-encoded) čte správný dokument', async () => {
    const r = await get(`/api/data/timetables/Room/${encodeURIComponent('Učebna-č.3')}/Actual`);
    assert.equal(r.status, 200);
    assert.equal(await r.text(), '{"data":[{"room":"Učebna"}]}');
});

test('timetable: časové značky ve vnořených objektech a polích jsou ISO řetězce', async () => {
    await withRaw('timetables/Class_2B_Actual', {
        data: [{ from: ts('2026-12-18T07:05:00Z'), nested: { at: new Date('2026-12-16T12:00:00.500Z') } }],
    }, async () => {
        const r = await get('/api/data/timetables/Class/2B/Actual');
        assert.equal(await r.text(), '{"data":[{"from":"2026-12-18T07:05:00.000Z","nested":{"at":"2026-12-16T12:00:00.500Z"}}]}');
    });
});

// ─── aggregates ──────────────────────────────────────────────────────────────

test('aggregates: všechna čtyři id vrací uložený dokument', async () => {
    const expected = {
        changes_Actual: '{"generatedAt":"2026-12-17T08:30:00.000Z","items":[]}',
        changes_Next: '{"generatedAt":"2026-12-17T08:30:00.000Z","items":[{"id":1}]}',
        freeRooms_Actual: '{"generatedAt":"2026-12-17T08:30:00.000Z","days":{}}',
        freeRooms_Next: '{"generatedAt":"2026-12-17T08:30:00.000Z","days":{"Mon":[]}}',
    };
    for (const [id, body] of Object.entries(expected)) {
        const r = await get(`/api/data/aggregates/${id}`);
        assert.equal(r.status, 200, id);
        assert.equal(r.headers.get('cache-control'), 'private, no-cache', id);
        assert.equal(await r.text(), body, id);
    }
});

test('aggregates: jiné id → 400 "Invalid aggregate"', async () => {
    for (const id of ['changes_Permanent', 'freeRooms', 'metadata', 'changes_actual']) {
        const r = await get(`/api/data/aggregates/${id}`);
        assert.equal(r.status, 400, id);
        assert.equal(await r.text(), '{"error":"Invalid aggregate"}', id);
    }
});

test('aggregates: dokument chybí → 404', async () => {
    await withDoc('aggregates/freeRooms_Actual', undefined, async () => {
        const r = await get('/api/data/aggregates/freeRooms_Actual');
        assert.equal(r.status, 404);
        assert.equal(await r.text(), '{"error":"Aggregate not available"}');
    });
});

test('aggregates: časové značky se převedou na ISO', async () => {
    await withRaw('aggregates/changes_Next', {
        generatedAt: ts('2026-12-17T08:30:00.123Z'),
        items: [{ at: ts('2026-12-18T07:05:00Z') }],
        note: { when: new Date('2026-12-16T12:00:00Z') },
        count: 2,
    }, async () => {
        const r = await get('/api/data/aggregates/changes_Next');
        assert.equal(await r.text(),
            '{"generatedAt":"2026-12-17T08:30:00.123Z","items":[{"at":"2026-12-18T07:05:00.000Z"}],"note":{"when":"2026-12-16T12:00:00.000Z"},"count":2}');
    });
});

// ─── last update ─────────────────────────────────────────────────────────────

test('last-update: timestamp z metadata/lastPrefetch', async () => {
    const r = await get('/api/data/last-update');
    assert.equal(r.status, 200);
    assert.equal(r.headers.get('cache-control'), 'private, no-cache');
    assert.equal(await r.text(), '{"timestamp":"2026-12-17T08:30:00.000Z"}');
});

test('last-update: dokument chybí nebo pole chybí → null, nikdy 404', async () => {
    await withDoc('metadata/lastPrefetch', undefined, async () => {
        const r = await get('/api/data/last-update');
        assert.equal(r.status, 200);
        assert.equal(await r.text(), '{"timestamp":null}');
    });
    await withDoc('metadata/lastPrefetch', { status: 'ok' }, async () => {
        assert.equal(await (await get('/api/data/last-update')).text(), '{"timestamp":null}');
    });
});

// ─── caching and errors ──────────────────────────────────────────────────────

test('ETag na 200 a If-None-Match s ním dá 304', async () => {
    for (const p of ['/api/data/definitions', '/api/data/timetables/Class/1A/Actual', '/api/data/aggregates/changes_Actual', '/api/data/last-update']) {
        const first = await get(p);
        const etag = first.headers.get('etag');
        assert.match(etag, /^W\//, p);
        await first.arrayBuffer();
        // fetch() adds "Cache-Control: no-cache" to conditional requests, and Express then
        // treats the copy as stale on purpose; a plain http request sends only the validator.
        const again = await rawGet(p, { ...asUser(A), 'if-none-match': etag });
        assert.equal(again.status, 304, p);
        assert.equal(again.body, '', p);
    }
});

test('chyba čtení → 500 "Failed to read data", bez detailu chyby', async () => {
    failing.add('metadata/lastPrefetch');
    try {
        const r = await get('/api/data/last-update');
        assert.equal(r.status, 500);
        assert.equal(await r.text(), '{"error":"Failed to read data"}');
    } finally {
        failing.delete('metadata/lastPrefetch');
    }
});

// ─── routing ─────────────────────────────────────────────────────────────────

test('POST na trasu → 404 (s tokenem i bez něj)', async () => {
    for (const headers of [asUser(A), {}]) {
        const r = await fetch(base + '/api/data/definitions', { method: 'POST', headers: { 'content-type': 'application/json', ...headers }, body: '{}' });
        assert.equal(r.status, 404);
    }
});

test('neznámá cesta pod /api/data → 404', async () => {
    assert.equal((await get('/api/data/unknown')).status, 404);
    assert.equal((await get('/api/data/timetables/Class/1A')).status, 404);
});

test('koncové lomítko se shoduje', async () => {
    const plain = await get('/api/data/definitions');
    const slash = await get('/api/data/definitions/');
    assert.equal(slash.status, 200);
    assert.equal(await slash.text(), await plain.text());
});

test('žádný zápis do Firestore a žádný dokument uživatele', async () => {
    const writes = db._log.filter(e => ['set', 'create', 'update', 'delete'].includes(e.op));
    assert.deepEqual(writes, []);
    assert.deepEqual(db._paths('users'), []);
});

// ─── decisions taken on the differences found by the differential corpus (tools/compare/requests-data.js) ──

test('prázdný segment cesty není trasa: 404 stránka neznámé cesty, bez ohledu na token (STORAGE.md)', async () => {
    // Express matches no empty :param; the answer is the one of any unknown path below /api/data.
    const unknown = await rawGet('/api/data/nope', {});
    assert.equal(unknown.status, 404);
    for (const p of ['/api/data/timetables/Class//Actual', '/api/data/timetables/Class//Actual/', '/api/data/timetables//1A/Actual',
        '/api/data/timetables///Actual', '/api/data/aggregates//']) {
        for (const headers of [{}, { authorization: 'Bearer garbage' }, asUser(A)]) {
            const r = await rawGet(p, headers);
            assert.equal(r.status, 404, p);
            assert.equal(r.headers['content-type'], 'text/html; charset=utf-8', p);
            assert.equal(r.headers['content-security-policy'], unknown.headers['content-security-policy'], p);
            assert.equal(r.headers['cache-control'], undefined, p);
            assert.match(r.body, new RegExp(`Cannot GET ${p.replace(/[/.]/g, '\\$&')}`), p);
        }
    }
});

test('timetable: řídicí znaky C1 (U+0080–U+009F) v id jsou 400 "Invalid timetable", U+00A0 ne', async () => {
    for (let c = 0x80; c <= 0x9f; c++) {
        const r = await get(`/api/data/timetables/Class/${encodeURIComponent(`1A${String.fromCharCode(c)}`)}/Actual`);
        assert.equal(r.status, 400, c.toString(16));
        assert.equal(await r.text(), '{"error":"Invalid timetable"}');
    }
    assert.equal((await get(`/api/data/timetables/Class/${encodeURIComponent('1A\u00a0')}/Actual`)).status, 404);
});

test('userId v těle GET nic nemění: žádná trasa tělo nečte (STORAGE.md)', async () => {
    const http = require('node:http');
    const { port } = new URL(base);
    const getWithBody = (p, headers, value) => new Promise((resolve, reject) => {
        const body = JSON.stringify(value);
        const r = http.request({ host: '127.0.0.1', port, method: 'GET', path: p, headers: { ...headers, 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) } }, (res) => {
            let text = '';
            res.on('data', (c) => { text += c; });
            res.on('end', () => resolve({ status: res.statusCode, body: text }));
        });
        r.on('error', reject);
        r.end(body);
    });
    for (const p of ['/api/data/definitions', '/api/data/timetables/Class/1A/Actual', '/api/data/aggregates/changes_Actual', '/api/data/last-update']) {
        const plain = await rawGet(p, asUser(A));
        for (const body of [{ userId: 'anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70' }, { userId: 'garbage' }, { userId: 5 }, { userId: A }]) {
            const r = await getWithBody(p, asUser(A), body);
            assert.deepEqual(r, { status: 200, body: plain.body }, `${p} ${JSON.stringify(body)}`);
        }
        const noToken = await getWithBody(p, {}, { userId: A });
        assert.equal(noToken.status, 401, p);
    }
});

test('klíče __proto__ v uloženém dokumentu zůstanou klíči (toJsonValue je nezahodí)', async () => {
    // `out[key] = ...` on a plain object with the key "__proto__" sets the prototype instead of an own
    // property, so the field vanishes from the answer (and the stored object becomes the prototype of the copy).
    const stored = JSON.parse('{"__proto__":{"polluted":true},"a":1,"list":[{"__proto__":"text","b":2}]}');
    await withDoc('aggregates/changes_Next', stored, async () => {
        const r = await get('/api/data/aggregates/changes_Next');
        assert.equal(r.status, 200);
        const text = await r.text();
        assert.equal(text, '{"__proto__":{"polluted":true},"a":1,"list":[{"__proto__":"text","b":2}]}');
    });
    await withDoc('timetables/Class_2P_Actual', { data: [JSON.parse('{"__proto__":{"x":1},"y":2}')] }, async () => {
        const r = await get('/api/data/timetables/Class/2P/Actual');
        assert.equal(await r.text(), '{"data":[{"__proto__":{"x":1},"y":2}]}');
    });
});

test('klíče jako jména Object.prototype zůstanou v každé hloubce, žádný se neztratí ani nezmění prototyp', async () => {
    const text = '{"constructor":{"prototype":{"__proto__":null}},"prototype":1,"toString":"x","hasOwnProperty":[null,{"__proto__":[1]}],' +
        '"valueOf":null,"__proto__":{"constructor":"y","toString":{"__proto__":{"a":1}}},"list":[[{"__proto__":{}}],null,{"toJSON":"z"}]}';
    await withDoc('aggregates/changes_Next', JSON.parse(text), async () => {
        const r = await get('/api/data/aggregates/changes_Next');
        assert.equal(r.status, 200);
        assert.equal(await r.text(), text);
    });
    // a field only the prototype would have is not read: definitions, data and timestamp are own fields
    await withDoc('definitions/current', JSON.parse('{"__proto__":{"classes":[1],"teachers":[2],"rooms":[3]}}'), async () => {
        assert.equal(await (await get('/api/data/definitions')).text(), '{"classes":[],"teachers":[],"rooms":[]}');
    });
    await withDoc('timetables/Class_2P_Actual', JSON.parse('{"__proto__":{"data":[1]}}'), async () => {
        assert.equal(await (await get('/api/data/timetables/Class/2P/Actual')).text(), '{"data":[]}');
    });
    await withDoc('metadata/lastPrefetch', JSON.parse('{"__proto__":{"timestamp":"x"}}'), async () => {
        assert.equal(await (await get('/api/data/last-update')).text(), '{"timestamp":null}');
    });
    assert.equal({}.polluted, undefined, 'Object.prototype is untouched');
});

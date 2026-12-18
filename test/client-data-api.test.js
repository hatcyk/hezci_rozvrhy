/**
 * The reads of public/js/firebase-client.js over the server's read API
 * (server-rs/STORAGE.md, "Read API"): URL, `Authorization: Bearer <ID token>`,
 * one retry with a fresh token after a 401, the time limit, the Czech error
 * texts of the 404 answers and the other failures, and the `null` answers.
 * Firebase, fetch and time (node:test mock.timers) are fakes; no network.
 */
const test = require('node:test');
const assert = require('node:assert/strict');
const { mock } = require('node:test');

console.log = () => {};
console.warn = () => {};
console.error = () => {};

const UID = 'anon-0b5f6c1e-7d3a-4c2b-9e8f-1a2b3c4d5e6f';
const store = new Map([['userId', UID]]);
globalThis.localStorage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: (k) => store.delete(k),
};
globalThis.window = globalThis;
Object.defineProperty(globalThis.navigator, 'onLine', { configurable: true, get: () => true });

// ---- fake Firebase compat SDK: the ID token is "fresh" only after a forced refresh
let user = null;
globalThis.firebase = {
    initializeApp: () => ({}),
    auth: () => ({
        get currentUser() { return user; },
        async signInWithCustomToken(token) {
            const uid = token.replace(/^custom-/, '');
            user = { uid, getIdToken: async (force) => (force ? 'fresh' : 'cached') };
            return { user };
        },
    }),
};

// ---- fake fetch: one handler per URL; a URL without one is a 404 of Express
const calls = [];
let routes = {};
const json = (status, body, headers = {}) => new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json', ...headers },
});
globalThis.fetch = async (url, init = {}) => {
    calls.push({ url, init });
    const handler = routes[url];
    return handler ? handler(init) : json(404, { error: 'Not Found' });
};
const dataCalls = () => calls.filter((c) => c.url.startsWith('/api/data/'));
const settle = async () => { for (let i = 0; i < 30; i++) await new Promise((r) => setImmediate(r)); };

test.beforeEach(() => {
    user = { uid: UID, getIdToken: async (force) => (force ? 'fresh' : 'cached') };
    calls.length = 0;
    routes = {};
});

test('definitions: GET /api/data/definitions with the ID token; missing lists are empty', async () => {
    const { fetchDefinitionsFromFirebase } = await import('../public/js/firebase-client.js');
    routes['/api/data/definitions'] = () => json(200, { classes: [{ id: 'C2A' }], teachers: [], rooms: undefined });
    const defs = await fetchDefinitionsFromFirebase();
    assert.deepEqual(defs, { classes: [{ id: 'C2A' }], teachers: [], rooms: [] });
    assert.equal(calls[0].init.headers.Authorization, 'Bearer cached');
});

test('definitions: 404 → the Czech text of the missing lists; other failures → the Czech fallback', async () => {
    const { fetchDefinitionsFromFirebase } = await import('../public/js/firebase-client.js');
    routes['/api/data/definitions'] = () => json(404, { error: 'Definitions not available' });
    await assert.rejects(fetchDefinitionsFromFirebase(), { message: 'Seznam tříd, učitelů a učeben zatím není k dispozici.' });

    routes['/api/data/definitions'] = () => json(500, { error: 'Failed to read data' });
    await assert.rejects(fetchDefinitionsFromFirebase(), (err) => {
        assert.equal(err.message, 'Seznam tříd, učitelů a učeben se nepodařilo načíst.');
        assert.equal(err.status, 500);
        return true;
    });
});

test('timetable: GET /api/data/timetables/{type}/{id}/{Schedule}, the id percent-encoded, schedule capitalised', async () => {
    const { fetchTimetableFromFirebase } = await import('../public/js/firebase-client.js');
    routes['/api/data/timetables/Room/U%201%2F2/Permanent'] = () => json(200, { data: [{ day: 0, hour: 1, subject: 'M' }] });
    const lessons = await fetchTimetableFromFirebase('Room', 'U 1/2', 'permanent');
    assert.deepEqual(lessons, [{ day: 0, hour: 1, subject: 'M' }]);
    assert.equal(calls[0].url, '/api/data/timetables/Room/U%201%2F2/Permanent');
    assert.equal(calls[0].init.headers.Authorization, 'Bearer cached');

    routes['/api/data/timetables/Class/ZL/Next'] = () => json(200, {});
    assert.deepEqual(await fetchTimetableFromFirebase('Class', 'ZL', 'next'), [], 'a body without data is empty');
});

test('timetable: 404 → the Czech "not available yet" text; 400 → the Czech fallback', async () => {
    const { fetchTimetableFromFirebase } = await import('../public/js/firebase-client.js');
    routes['/api/data/timetables/Class/ZL/Actual'] = () => json(404, { error: 'Timetable not available' });
    await assert.rejects(fetchTimetableFromFirebase('Class', 'ZL', 'actual'), { message: 'Tento rozvrh zatím není k dispozici. Zkuste to prosím později.' });

    routes['/api/data/timetables/Class/ZL/Actual'] = () => json(400, { error: 'Invalid timetable' });
    await assert.rejects(fetchTimetableFromFirebase('Class', 'ZL', 'actual'), (err) => {
        assert.equal(err.message, 'Rozvrh se nepodařilo načíst. Zkuste to prosím později.');
        assert.ok(!/Invalid/.test(err.message), 'the server English is not shown');
        return true;
    });
});

test('aggregate: GET /api/data/aggregates/{id}; 404 is null; other failures throw', async () => {
    const { fetchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    routes['/api/data/aggregates/changes_Next'] = () => json(200, { generatedAt: '2026-12-18T07:00:00.000Z', changes: [] });
    assert.deepEqual(await fetchAggregateFromFirebase('changes_Next'), { generatedAt: '2026-12-18T07:00:00.000Z', changes: [] });
    assert.equal(calls[0].url, '/api/data/aggregates/changes_Next');
    assert.equal(calls[0].init.headers.Authorization, 'Bearer cached');

    routes['/api/data/aggregates/freeRooms_Actual'] = () => json(404, { error: 'Aggregate not available' });
    assert.equal(await fetchAggregateFromFirebase('freeRooms_Actual'), null);

    routes['/api/data/aggregates/freeRooms_Actual'] = () => json(400, { error: 'Invalid aggregate' });
    await assert.rejects(fetchAggregateFromFirebase('freeRooms_Actual'), { message: 'Přehled se nepodařilo načíst.' });
});

test('last update: the timestamp of /api/data/last-update; null when missing or on any failure', async () => {
    const { getLastUpdateTime } = await import('../public/js/firebase-client.js');
    routes['/api/data/last-update'] = () => json(200, { timestamp: '2026-12-18T07:30:00.000Z' });
    assert.equal(await getLastUpdateTime(), '2026-12-18T07:30:00.000Z');
    assert.equal(calls[0].url, '/api/data/last-update');

    routes['/api/data/last-update'] = () => json(200, { timestamp: null });
    assert.equal(await getLastUpdateTime(), null);
    routes['/api/data/last-update'] = () => json(500, { error: 'Failed to read data' });
    assert.equal(await getLastUpdateTime(), null);
    routes['/api/data/last-update'] = () => Promise.reject(new TypeError('Failed to fetch'));
    assert.equal(await getLastUpdateTime(), null);
});

test('a 401 gets one re-sign-in and one retry with a freshly minted token', async () => {
    const { fetchDefinitionsFromFirebase } = await import('../public/js/firebase-client.js');
    let seen = 0;
    routes['/api/data/definitions'] = () => (++seen === 1 ? json(401, { error: 'Invalid or expired ID token' }) : json(200, { classes: [] }));
    routes['/api/auth'] = () => json(200, { token: `custom-${UID}`, userId: UID });
    await fetchDefinitionsFromFirebase();
    assert.deepEqual(dataCalls().map((c) => c.init.headers.Authorization), ['Bearer cached', 'Bearer fresh']);
    assert.equal(calls.filter((c) => c.url === '/api/auth').length, 1);
});

test('a second 401 is the answer: no endless loop', async () => {
    const { fetchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    routes['/api/data/aggregates/changes_Actual'] = () => json(401, { error: 'Invalid or expired ID token' });
    routes['/api/auth'] = () => json(200, { token: `custom-${UID}`, userId: UID });
    await assert.rejects(fetchAggregateFromFirebase('changes_Actual'), (err) => err.status === 401);
    assert.equal(dataCalls().length, 2);
});

test('a failed connection: the Czech connection text (no SDK or fetch internals)', async () => {
    const { fetchTimetableFromFirebase, FIREBASE_UNAVAILABLE_MESSAGE } = await import('../public/js/firebase-client.js');
    routes['/api/data/timetables/Class/ZL/Actual'] = () => Promise.reject(new TypeError('Failed to fetch'));
    await assert.rejects(fetchTimetableFromFirebase('Class', 'ZL', 'actual'), (err) => {
        assert.equal(err.message, FIREBASE_UNAVAILABLE_MESSAGE);
        assert.match(err.message, /připojit k serveru/);
        return true;
    });
});

test('every read has the time limit: no answer → aborted, and the read ends with the timeout', async () => {
    const { getLastUpdateTime, STEP_LIMITS } = await import('../public/js/firebase-client.js');
    mock.timers.enable({ apis: ['setTimeout'] });
    try {
        routes['/api/data/last-update'] = (init) => new Promise((_, reject) => {
            init.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })));
        });
        const read = getLastUpdateTime();
        await settle();
        mock.timers.tick(STEP_LIMITS.read);
        await settle();
        assert.equal(await read, null, 'last update: null after the limit (as on any error)');
        assert.equal(calls[0].init.signal.aborted, true, 'the request is cancelled');
    } finally {
        mock.timers.reset();
    }
});

test('a refused read carries the code permission-denied (401 after the retry, 403)', async () => {
    const { fetchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    routes['/api/auth'] = () => json(200, { token: `custom-${UID}`, userId: UID });
    for (const status of [401, 403]) {
        routes['/api/data/aggregates/freeRooms_Actual'] = () => json(status, { error: 'refused' });
        await assert.rejects(fetchAggregateFromFirebase('freeRooms_Actual'), (err) => {
            assert.equal(err.status, status);
            assert.equal(err.code, 'permission-denied');
            return true;
        });
    }
    routes['/api/data/aggregates/freeRooms_Actual'] = () => json(500, { error: 'Failed to read data' });
    await assert.rejects(fetchAggregateFromFirebase('freeRooms_Actual'), (err) => err.status === 500 && err.code === undefined);
});

test('right after a failed sign-in a read ends with its error and starts no sign-in; later reads sign in again', async () => {
    const client = await import('../public/js/firebase-client.js');
    const authCalls = () => calls.filter((c) => c.url === '/api/auth').length;
    mock.timers.enable({ apis: ['Date'], now: 1_800_000_000_000 });
    try {
        user = null; // no session: the sign-in needs /api/auth, which fails (a 5xx is tried twice)
        routes['/api/auth'] = () => json(500, { error: 'down' });
        routes['/api/data/definitions'] = () => json(200, { classes: [{ id: 'C2A' }] });
        let failure = null;
        await assert.rejects(client.authenticateWithFirebase({ force: true }), (err) => { failure = err; return true; });
        assert.equal(authCalls(), 2);

        // the server is back, but the page has just waited for the failed sign-in
        routes['/api/auth'] = () => json(200, { token: `custom-${UID}`, userId: UID });
        await assert.rejects(client.fetchDefinitionsFromFirebase(), (err) => err === failure);
        mock.timers.tick(client.SIGN_IN_RETRY_MS - 1);
        await assert.rejects(client.fetchTimetableFromFirebase('Class', 'ZL', 'actual'), (err) => err === failure);
        assert.equal(authCalls(), 2, 'no sign-in was started by the reads');
        assert.equal(dataCalls().length, 0, 'and nothing was read without a token');

        mock.timers.tick(1);
        assert.deepEqual(await client.fetchDefinitionsFromFirebase(), { classes: [{ id: 'C2A' }], teachers: [], rooms: [] });
        assert.equal(authCalls(), 3, 'a later read signs in again');

        // a session that exists is used whatever happened before
        assert.deepEqual((await client.fetchDefinitionsFromFirebase()).classes, [{ id: 'C2A' }]);
        assert.equal(authCalls(), 3);
    } finally {
        mock.timers.reset();
    }
});

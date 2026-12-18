/**
 * Live aggregates for the kiosk (public/js/api.js watchAggregate, which reads
 * through watchAggregateFromFirebase): when the document cannot be read at all
 * (the server denies it, no SDK for the ID token, offline without a stored
 * copy) the caller learns about it, so the board can say so instead of
 * "Načítám změny…" forever. Firebase and fetch are fakes; no network.
 */
const test = require('node:test');
const assert = require('node:assert/strict');

console.log = () => {};
console.warn = () => {};

const store = new Map();
globalThis.localStorage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: (k) => store.delete(k),
};
globalThis.navigator = { onLine: true };

const user = { uid: 'anon-0b5f6c1e-7d3a-4c2b-9e8f-1a2b3c4d5e6f', getIdToken: async () => 'id-token' };
globalThis.firebase = {
    initializeApp: () => ({}),
    auth: () => ({ get currentUser() { return user; }, async signInWithCustomToken() { return { user }; } }),
};

// read API answers per URL: [status, body]; anything else is 404
const answers = {};
const requested = [];
globalThis.fetch = async (url, init = {}) => {
    requested.push({ url, auth: init.headers && init.headers.Authorization });
    const [status, body] = answers[url] || [404, { error: 'Aggregate not available' }];
    return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
};

const tick = () => new Promise((r) => setTimeout(r, 20));

test('Firebase SDK not loaded (no ID token): no value, onError, no request', async () => {
    const { watchAggregate } = await import('../public/js/api.js');
    const saved = globalThis.firebase;
    delete globalThis.firebase;
    const values = [];
    const errors = [];
    try {
        const stop = watchAggregate('changes_Actual', (v) => values.push(v), (e) => errors.push(e));
        await tick();
        stop();
    } finally {
        globalThis.firebase = saved;
    }
    assert.equal(values.length, 0);
    assert.equal(errors.length, 1);
    assert.equal(requested.length, 0, 'no request without a token');
});

test('server denies the read: onError with the Czech text; a missing document is an answer, not an error', async () => {
    const { watchAggregate } = await import('../public/js/api.js');
    answers['/api/data/aggregates/changes_Actual'] = [403, { error: 'Forbidden' }];
    let values = [];
    let errors = [];
    let stop = watchAggregate('changes_Actual', (v) => values.push(v), (e) => errors.push(e));
    await tick();
    stop();
    assert.equal(values.length, 0);
    assert.equal(errors.length, 1);
    assert.equal(errors[0].message, 'Přehled se nepodařilo načíst.');
    assert.equal(errors[0].status, 403);
    assert.equal(requested[0].auth, 'Bearer id-token', 'the read carries the ID token');

    values = [];
    errors = [];
    stop = watchAggregate('changes_Next', (v) => values.push(v), (e) => errors.push(e));
    await tick();
    stop();
    assert.deepEqual(values, [{ data: null, fromCache: false, cacheAgeMs: null }]);
    assert.equal(errors.length, 0);
});

test('a failed read with a stored copy: the copy is shown (fromCache), and onError is told', async () => {
    const { watchAggregate } = await import('../public/js/api.js');
    const { setCache } = await import('../public/js/cache.js');
    setCache('aggregate_freeRooms_Actual', { generatedAt: '2026-11-02T08:00:00.000Z' }, 60 * 60e3);
    answers['/api/data/aggregates/freeRooms_Actual'] = [500, { error: 'Failed to read data' }];
    const values = [];
    const errors = [];
    const stop = watchAggregate('freeRooms_Actual', (v) => values.push(v), (e) => errors.push(e));
    await tick();
    stop();
    assert.equal(values.length, 1);
    assert.equal(values[0].fromCache, true);
    assert.deepEqual(values[0].data, { generatedAt: '2026-11-02T08:00:00.000Z' });
    assert.equal(errors.length, 1);
});

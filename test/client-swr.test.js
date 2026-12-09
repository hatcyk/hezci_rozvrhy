/**
 * Rychlost načítání (B2, B3; public/js/api.js):
 *  - stav serveru (/api/status) se pamatuje 60 s a souběžné dotazy sdílejí jeden požadavek;
 *    `fresh: true` paměť obejde;
 *  - rozvrh z paměti prohlížeče (localStorage) jde na obrazovku hned: platná kopie bez Firestore,
 *    prošlá kopie hned a na pozadí čerstvá (událost timetablefresh jen při změně).
 * Firebase, fetch a document jsou atrapy.
 */
const test = require('node:test');
const assert = require('node:assert/strict');

console.log = () => {};
console.warn = () => {};
console.error = () => {};

const store = new Map();
globalThis.localStorage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: (k) => store.delete(k),
};
globalThis.window = globalThis;
Object.defineProperty(globalThis.navigator, 'onLine', { configurable: true, get: () => true });

// ---- Firebase: jen čtení dokumentů rozvrhu ---------------------------------
const UID = 'anon-0b5f6c1e-7d3a-4c2b-9e8f-1a2b3c4d5e6f';
const docs = {};
const reads = [];
const fakeDb = {
    settings() {},
    collection: (c) => ({
        doc: (id) => ({
            get: async () => {
                const p = `${c}/${id}`;
                reads.push(p);
                return { exists: p in docs, data: () => JSON.parse(JSON.stringify(docs[p])) };
            },
        }),
    }),
};
const user = { uid: UID, getIdToken: async () => 'id-token' };
globalThis.firebase = {
    initializeApp: () => ({}),
    firestore: () => fakeDb,
    auth: () => ({ get currentUser() { return user; }, async signInWithCustomToken() { return { user }; } }),
    messaging: () => ({ getToken: async () => 'fcm', onMessage() {}, deleteToken: async () => true }),
};

// ---- fetch: /api/status počítá volání ---------------------------------------
let statusCalls = 0;
let statusAnswer = () => new Response(JSON.stringify({ isHealthy: true, dataAgeMin: 3, lastSuccessAt: '2026-11-02T08:00:00Z', lastStatus: 'ok' }), { status: 200, headers: { 'Content-Type': 'application/json' } });
globalThis.fetch = async (url) => {
    if (url === '/api/status') { statusCalls++; return statusAnswer(); }
    return new Response('{}', { status: 404 });
};

// ---- document: sbírá událost timetablefresh ---------------------------------
const events = [];
globalThis.document = { dispatchEvent: (e) => { events.push(e); return true; } };

const WEEK = '2026-11-02';
const TT_KEY = 'bakalari_cache_timetable_Class_C2A_actual';
const entry = (data, { age = 60e3, week = WEEK } = {}) => JSON.stringify({ data, timestamp: Date.now() - age, ttl: 600e3, ...(week ? { week } : {}) });
const LESSONS = (subject) => [{ day: 0, hour: 1, subject }];
const settle = async () => { for (let i = 0; i < 30; i++) await new Promise((r) => setImmediate(r)); };

test.before(async () => {
    const { initializeFirebase } = await import('../public/js/firebase-client.js');
    await initializeFirebase({});
});

test.beforeEach(() => {
    store.clear();
    reads.length = 0;
    events.length = 0;
    for (const k of Object.keys(docs)) delete docs[k];
    statusCalls = 0;
});

test('stav serveru: souběžné dotazy sdílejí jeden požadavek a pamatuje se 60 s', async () => {
    const api = await import('../public/js/api.js');
    api.clearSessionCache();
    const [a, b] = await Promise.all([api.fetchBackendStatus(), api.fetchBackendStatus()]);
    assert.equal(statusCalls, 1);
    assert.equal(a.dataAgeMin, 3);
    assert.deepEqual(b, a);
    await api.fetchBackendStatus();
    assert.equal(statusCalls, 1, 'znovu z paměti');
    await api.fetchBackendStatus({ fresh: true });
    assert.equal(statusCalls, 2, 'fresh obejde paměť');
});

test('stav serveru: neúspěch se nepamatuje a clearSessionCache paměť smaže', async () => {
    const api = await import('../public/js/api.js');
    api.clearSessionCache();
    statusAnswer = () => new Response('{}', { status: 503 });
    const failed = await api.fetchBackendStatus();
    assert.equal(failed.isHealthy, true, 'neúspěch = zdravý (banner by lhal)');
    statusAnswer = () => new Response(JSON.stringify({ isHealthy: false, dataAgeMin: 500 }), { status: 200, headers: { 'Content-Type': 'application/json' } });
    const again = await api.fetchBackendStatus();
    assert.equal(again.isHealthy, false, 'po neúspěchu se dotazuje znovu');
    api.clearSessionCache();
    await api.fetchBackendStatus();
    assert.equal(statusCalls, 3, 'po clearSessionCache jde nový dotaz');
    statusAnswer = () => new Response(JSON.stringify({ isHealthy: true, dataAgeMin: 3 }), { status: 200, headers: { 'Content-Type': 'application/json' } });
});

/**
 * Rychlost načítání (B2, B3; public/js/api.js):
 *  - stav serveru (/api/status) se pamatuje 60 s a souběžné dotazy sdílejí jeden požadavek;
 *    `fresh: true` paměť obejde;
 *  - rozvrh z paměti prohlížeče (localStorage) jde na obrazovku hned: platná kopie bez čtení ze serveru,
 *    prošlá kopie hned a na pozadí čerstvá (událost timetablefresh jen při změně).
 * Firebase a fetch (read API /api/data nad mapou dokumentů) jsou atrapy.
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

// ---- Firebase: jen přihlášení; data jdou z /api/data ------------------------
const UID = 'anon-0b5f6c1e-7d3a-4c2b-9e8f-1a2b3c4d5e6f';
const docs = {};
const reads = [];   // dokumenty čtené přes /api/data, jako "kolekce/id"
const user = { uid: UID, getIdToken: async () => 'id-token' };
globalThis.firebase = {
    initializeApp: () => ({}),
    auth: () => ({ get currentUser() { return user; }, async signInWithCustomToken() { return { user }; } }),
    messaging: () => ({ getToken: async () => 'fcm', onMessage() {}, deleteToken: async () => true }),
};

// ---- fetch: /api/data (dokumenty), /api/status počítá volání ---------------
const json = (status, body) => new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
/** Dokument z URL read API (server-rs/STORAGE.md): definitions, timetables/{type}/{id}/{schedule}. */
function dataKey(url) {
    if (url === '/api/data/definitions') return 'definitions/current';
    const m = /^\/api\/data\/timetables\/(\w+)\/([^/]+)\/(\w+)$/.exec(url);
    return m ? `timetables/${m[1]}_${decodeURIComponent(m[2])}_${m[3]}` : null;
}
let statusCalls = 0;
let statusAnswer = () => json(200, { isHealthy: true, dataAgeMin: 3, lastSuccessAt: '2026-11-02T08:00:00Z', lastStatus: 'ok' });
globalThis.fetch = async (url) => {
    const key = dataKey(url);
    if (key) {
        reads.push(key);
        return key in docs ? json(200, docs[key]) : json(404, { error: 'not available' });
    }
    if (url === '/api/status') { statusCalls++; return statusAnswer(); }
    return new Response('{}', { status: 404 });
};

// ---- document: sbírá událost timetablefresh ---------------------------------
const events = [];
globalThis.document = { dispatchEvent: (e) => { events.push(e); return true; } };

const WEEK = '2026-11-02';
const ttKey = (id) => `bakalari_cache_timetable_Class_${id}_actual`;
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

test('kopie téhož týdne: vrátí se hned, na pozadí 1 čtení a timetablefresh při změně', async () => {
    const api = await import('../public/js/api.js');
    localStorage.setItem(ttKey('X1'), entry(LESSONS('Uložená'), { age: 60e3 }));
    docs['timetables/Class_X1_Actual'] = { data: LESSONS('Čerstvá') };
    assert.deepEqual(await api.fetchTimetable('Class', 'X1', 'actual', WEEK), LESSONS('Uložená'), 'hned, bez čekání na síť');
    await settle();
    assert.deepEqual(reads, ['timetables/Class_X1_Actual'], 'přesně jedno čtení na pozadí');
    assert.equal(events.length, 1);
    assert.equal(events[0].type, 'timetablefresh');
    assert.deepEqual(events[0].detail, { type: 'Class', id: 'X1', scheduleType: 'actual' });
});

test('po dokončení obnovy se ve stejné relaci už nečte a timetablefresh se nepošle znovu', async () => {
    const api = await import('../public/js/api.js');
    localStorage.setItem(ttKey('X2'), entry(LESSONS('Uložená'), { age: 60e3 }));
    docs['timetables/Class_X2_Actual'] = { data: LESSONS('Čerstvá') };
    await api.fetchTimetable('Class', 'X2', 'actual', WEEK);
    await settle();
    assert.deepEqual(await api.fetchTimetable('Class', 'X2', 'actual', WEEK), LESSONS('Čerstvá'), 'session cache');
    await settle();
    assert.equal(reads.length, 1, 'žádné další čtení');
    assert.equal(events.length, 1);
});

test('beze změny dat: žádné timetablefresh', async () => {
    const api = await import('../public/js/api.js');
    localStorage.setItem(ttKey('X3'), entry(LESSONS('Stejná'), { age: 60e3 }));
    docs['timetables/Class_X3_Actual'] = { data: LESSONS('Stejná') };
    await api.fetchTimetable('Class', 'X3', 'actual', WEEK);
    await settle();
    assert.equal(reads.length, 1);
    assert.deepEqual(events, []);
});

test('prošlá kopie (20 min) se chová stejně: hned a jedno čtení na pozadí', async () => {
    const api = await import('../public/js/api.js');
    localStorage.setItem(ttKey('X4'), entry(LESSONS('Stará'), { age: 20 * 60e3 }));
    docs['timetables/Class_X4_Actual'] = { data: LESSONS('Čerstvá') };
    assert.deepEqual(await api.fetchTimetable('Class', 'X4', 'actual', WEEK), LESSONS('Stará'));
    await settle();
    assert.equal(reads.length, 1);
    assert.equal(events.length, 1);
});

test('souběžné dotazy před dokončením obnovy spustí jedno čtení', async () => {
    const api = await import('../public/js/api.js');
    localStorage.setItem(ttKey('X5'), entry(LESSONS('Stará'), { age: 60e3 }));
    docs['timetables/Class_X5_Actual'] = { data: LESSONS('Čerstvá') };
    await Promise.all([api.fetchTimetable('Class', 'X5', 'actual', WEEK), api.fetchTimetable('Class', 'X5', 'actual', WEEK)]);
    await settle();
    assert.equal(reads.length, 1, 'jedno čtení, ne dvě');
});

test('kopie z jiného týdne se nepoužije: čte se ze serveru', async () => {
    const api = await import('../public/js/api.js');
    localStorage.setItem(ttKey('X6'), entry(LESSONS('Minulý týden'), { age: 60e3, week: '2026-10-26' }));
    docs['timetables/Class_X6_Actual'] = { data: LESSONS('Tento týden') };
    assert.deepEqual(await api.fetchTimetable('Class', 'X6', 'actual', WEEK), LESSONS('Tento týden'));
    assert.equal(reads.length, 1);
    assert.equal(JSON.parse(localStorage.getItem(ttKey('X6'))).week, WEEK);
});

test('bez uložené kopie se čte ze serveru a výsledek se uloží s týdnem', async () => {
    const api = await import('../public/js/api.js');
    docs['timetables/Class_X7_Actual'] = { data: LESSONS('Ze serveru') };
    assert.deepEqual(await api.fetchTimetable('Class', 'X7', 'actual', WEEK), LESSONS('Ze serveru'));
    assert.equal(JSON.parse(localStorage.getItem(ttKey('X7'))).week, WEEK);
});

test('předčtení (quiet) nehlásí chybu: chybějící rozvrh vyhodí', async () => {
    const api = await import('../public/js/api.js');
    await assert.rejects(api.fetchTimetable('Class', 'NEEXISTUJE', 'actual', WEEK, { quiet: true }), /zatím není k dispozici/);
});

test('výpadek na pozadí: kopie zůstane bez chyby a další dotaz obnovu zkusí znovu', async () => {
    const api = await import('../public/js/api.js');
    localStorage.setItem(ttKey('X8'), entry(LESSONS('Záchranná'), { age: 60e3 }));
    assert.deepEqual(await api.fetchTimetable('Class', 'X8', 'actual', WEEK), LESSONS('Záchranná'));
    await settle();
    assert.equal(reads.length, 1);
    assert.deepEqual(await api.fetchTimetable('Class', 'X8', 'actual', WEEK), LESSONS('Záchranná'));
    await settle();
    assert.equal(reads.length, 2, 'neúspěšná obnova se nezapamatuje');
    assert.deepEqual(events, []);
});

test('po clearSessionCache se kopie vrátí hned a obnova na pozadí proběhne znovu', async () => {
    const api = await import('../public/js/api.js');
    localStorage.setItem(ttKey('X9'), entry(LESSONS('Uložená'), { age: 60e3 }));
    docs['timetables/Class_X9_Actual'] = { data: LESSONS('Čerstvá') };
    await api.fetchTimetable('Class', 'X9', 'actual', WEEK);
    await settle();
    api.clearSessionCache();
    assert.deepEqual(await api.fetchTimetable('Class', 'X9', 'actual', WEEK), LESSONS('Čerstvá'));
    await settle();
    assert.equal(reads.length, 2);
});

test('ruční obnovení (network): čeká na server, ne na uloženou kopii; při chybě kopie jako záloha', async () => {
    const api = await import('../public/js/api.js');
    localStorage.setItem(ttKey('X10'), entry(LESSONS('Uložená'), { age: 60e3 }));
    docs['timetables/Class_X10_Actual'] = { data: LESSONS('Ze serveru') };
    assert.deepEqual(await api.fetchTimetable('Class', 'X10', 'actual', WEEK, { network: true }), LESSONS('Ze serveru'));
    assert.equal(reads.length, 1);
    api.clearSessionCache();
    delete docs['timetables/Class_X10_Actual'];
    localStorage.setItem(ttKey('X10'), entry(LESSONS('Uložená'), { age: 60e3 }));
    assert.deepEqual(await api.fetchTimetable('Class', 'X10', 'actual', WEEK, { network: true }), LESSONS('Uložená'));
});

test('kopie bez pole week (před jeho zavedením) z tohoto týdne: vrátí se hned a obnoví se na pozadí', async () => {
    const api = await import('../public/js/api.js');
    const { weekKeyOf } = await import('../public/js/utils.js');
    const thisWeek = weekKeyOf(new Date());
    localStorage.setItem(ttKey('X7'), entry(LESSONS('Bez týdne'), { age: 60e3, week: null }));
    docs['timetables/Class_X7_Actual'] = { data: LESSONS('Čerstvá') };
    assert.deepEqual(await api.fetchTimetable('Class', 'X7', 'actual', thisWeek), LESSONS('Bez týdne'), 'hned, bez čekání na síť');
    await settle();
    assert.deepEqual(reads, ['timetables/Class_X7_Actual'], 'na pozadí přesně jedno čtení');
    assert.equal(events.length, 1);
});

test('kopie bez pole week z minulého týdne se nepoužije: čte se ze serveru', async () => {
    const api = await import('../public/js/api.js');
    const { weekKeyOf } = await import('../public/js/utils.js');
    const thisWeek = weekKeyOf(new Date());
    const eightDaysAgo = Date.now() - 8 * 24 * 3600e3;
    localStorage.setItem(ttKey('X8'), JSON.stringify({ data: LESSONS('Minulý'), timestamp: eightDaysAgo, ttl: 600e3 }));
    docs['timetables/Class_X8_Actual'] = { data: LESSONS('Tento týden') };
    assert.deepEqual(await api.fetchTimetable('Class', 'X8', 'actual', thisWeek), LESSONS('Tento týden'));
    assert.equal(reads.length, 1, 'kopie z minulého týdne nesmí být vrácena bez čtení');
});

test('souběžné dotazy na rozvrh bez uložené kopie: jedno čtení ze serveru, oba dostanou data', async () => {
    const api = await import('../public/js/api.js');
    docs['timetables/Class_X9_Actual'] = { data: LESSONS('Sdílené') };
    const [a, b] = await Promise.all([
        api.fetchTimetable('Class', 'X9', 'actual', WEEK),
        api.fetchTimetable('Class', 'X9', 'actual', WEEK),
    ]);
    assert.deepEqual(a, LESSONS('Sdílené'));
    assert.deepEqual(b, LESSONS('Sdílené'));
    assert.equal(reads.length, 1, 'jedno čtení, ne dvě');
});

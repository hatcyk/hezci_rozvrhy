/**
 * Polling of the live aggregate (public/js/firebase-client.js,
 * watchAggregateFromFirebase): one read at once, then every AGGREGATE_POLL_MS
 * while the page is visible; onData only for a new answer (ETag, or the body
 * text without an ETag); a read on return to the page; an error goes to
 * onError and the polling goes on; unsubscribe stops everything. Time is mocked
 * (node:test mock.timers), fetch and Firebase are fakes; no network.
 */
const test = require('node:test');
const assert = require('node:assert/strict');
const { mock } = require('node:test');

console.log = () => {};
console.warn = () => {};
console.error = () => {};

const store = new Map();
globalThis.localStorage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: (k) => store.delete(k),
};

const user = { uid: 'anon-0b5f6c1e-7d3a-4c2b-9e8f-1a2b3c4d5e6f', getIdToken: async () => 'id-token' };
globalThis.firebase = {
    initializeApp: () => ({}),
    auth: () => ({ get currentUser() { return user; }, async signInWithCustomToken() { return { user }; } }),
};

// ---- document: visibility and its listeners --------------------------------
const listeners = new Map();
globalThis.document = {
    hidden: false,
    addEventListener: (type, fn) => { if (!listeners.has(type)) listeners.set(type, []); listeners.get(type).push(fn); },
    removeEventListener: (type, fn) => {
        const list = listeners.get(type) || [];
        const i = list.indexOf(fn);
        if (i >= 0) list.splice(i, 1);
    },
};
const listenerCount = (type) => (listeners.get(type) || []).length;
const fireVisibility = (hidden) => {
    document.hidden = hidden;
    for (const fn of [...(listeners.get('visibilitychange') || [])]) fn();
};

// ---- fetch: the answer of the next read, set by each test -------------------
let answer = null;      // () => Promise<Response> | Response
let requests = [];      // URLs of the reads of the aggregate
globalThis.fetch = (url, init = {}) => {
    requests.push({ url, auth: init.headers && init.headers.Authorization, signal: init.signal });
    return answer(init);
};
const reply = (status, body, etag) => () => new Response(body === undefined ? '' : JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json', ...(etag ? { ETag: etag } : {}) },
});

const URL_ACTUAL = '/api/data/aggregates/changes_Actual';
const settle = async () => { for (let i = 0; i < 30; i++) await new Promise((r) => setImmediate(r)); };
/** Let pending reads finish, then move the mocked clock by `ms`. */
async function advance(ms) {
    await settle();
    mock.timers.tick(ms);
    await settle();
}

test.beforeEach(() => {
    mock.timers.enable({ apis: ['setTimeout'] });
    requests = [];
    answer = reply(200, { generatedAt: '2026-11-02T08:00:00.000Z', changes: [] }, 'W/"1"');
    document.hidden = false;
    listeners.clear();
});
test.afterEach(() => mock.timers.reset());

test('the interval is 30 s', async () => {
    const { AGGREGATE_POLL_MS } = await import('../public/js/firebase-client.js');
    assert.equal(AGGREGATE_POLL_MS, 30000);
});

test('reads at once with the ID token, and delivers the answer', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    const values = [];
    const stop = watchAggregateFromFirebase('changes_Actual', (v) => values.push(v));
    await settle();
    stop();
    assert.equal(requests.length, 1);
    assert.equal(requests[0].url, URL_ACTUAL);
    assert.equal(requests[0].auth, 'Bearer id-token');
    assert.deepEqual(values, [{ generatedAt: '2026-11-02T08:00:00.000Z', changes: [] }]);
});

test('polls every 30 s: nothing before the interval, one read at it', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    const stop = watchAggregateFromFirebase('changes_Actual', () => {});
    await settle();
    assert.equal(requests.length, 1);
    await advance(29999);
    assert.equal(requests.length, 1, 'not yet at 29.999 s');
    await advance(1);
    assert.equal(requests.length, 2, 'the second read at 30 s');
    await advance(30000);
    assert.equal(requests.length, 3, 'and the third at 60 s');
    stop();
});

test('onData is not called again for an unchanged ETag; a new ETag is delivered', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    const values = [];
    const stop = watchAggregateFromFirebase('changes_Actual', (v) => values.push(v));
    await settle();
    await advance(30000);
    await advance(30000);
    assert.equal(requests.length, 3);
    assert.equal(values.length, 1, 'the same ETag three times: one delivery');

    answer = reply(200, { changes: ['new'] }, 'W/"2"');
    await advance(30000);
    assert.equal(values.length, 2);
    assert.deepEqual(values[1], { changes: ['new'] });
    stop();
});

test('without an ETag the body text decides: same text, no call', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    answer = reply(200, { changes: [] });
    const values = [];
    const stop = watchAggregateFromFirebase('changes_Actual', (v) => values.push(v));
    await settle();
    await advance(30000);
    assert.equal(values.length, 1);
    answer = reply(200, { changes: [{ id: 1 }] });
    await advance(30000);
    assert.equal(values.length, 2);
    assert.deepEqual(values[1], { changes: [{ id: 1 }] });
    stop();
});

test('a missing aggregate (404) is delivered as null, once', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    answer = reply(404, { error: 'Aggregate not available' });
    const values = [];
    const stop = watchAggregateFromFirebase('changes_Actual', (v) => values.push(v));
    await settle();
    await advance(30000);
    stop();
    assert.deepEqual(values, [null]);
    assert.equal(requests.length, 2);
});

test('hidden page: no polling; back on the page a read at once and the interval goes on', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    const values = [];
    const stop = watchAggregateFromFirebase('changes_Actual', (v) => values.push(v));
    await settle();
    assert.equal(requests.length, 1);

    fireVisibility(true);
    await advance(10 * 60e3);
    assert.equal(requests.length, 1, 'no request while hidden, however long');

    answer = reply(200, { changes: ['after'] }, 'W/"9"');
    fireVisibility(false);
    await settle();
    assert.equal(requests.length, 2, 'read at once on return');
    assert.deepEqual(values[values.length - 1], { changes: ['after'] });

    await advance(30000);
    assert.equal(requests.length, 3, 'polling continues with the 30 s interval');
    stop();
});

test('a read still in flight when the page is hidden does not start a new timer', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    let release = null;
    answer = () => new Promise((resolve) => { release = resolve; });
    const stop = watchAggregateFromFirebase('changes_Actual', () => {});
    await settle();
    fireVisibility(true);
    release(new Response(JSON.stringify({ changes: [] }), { status: 200, headers: { ETag: 'W/"3"' } }));
    await settle();
    await advance(5 * 60e3);
    assert.equal(requests.length, 1, 'hidden: nothing scheduled');
    stop();
});

test('unsubscribe stops the timer and the visibility listener', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    const values = [];
    const stop = watchAggregateFromFirebase('changes_Actual', (v) => values.push(v));
    await settle();
    assert.equal(listenerCount('visibilitychange'), 1);
    stop();
    assert.equal(listenerCount('visibilitychange'), 0);
    await advance(5 * 60e3);
    fireVisibility(false);
    await settle();
    assert.equal(requests.length, 1, 'no read after unsubscribe');
    assert.equal(values.length, 1);
});

test('unsubscribe while a read is in flight: its answer is not delivered', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    let release = null;
    answer = () => new Promise((resolve) => { release = resolve; });
    const values = [];
    const errors = [];
    const stop = watchAggregateFromFirebase('changes_Actual', (v) => values.push(v), (e) => errors.push(e));
    await settle();
    stop();
    release(new Response(JSON.stringify({ changes: [] }), { status: 200, headers: { ETag: 'W/"4"' } }));
    await settle();
    assert.equal(values.length, 0, 'no callback after unsubscribe');
    assert.equal(errors.length, 0);
});

test('a failed read goes to onError, polling goes on, and the next good answer is delivered', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    answer = reply(500, { error: 'Failed to read data' });
    const values = [];
    const errors = [];
    const stop = watchAggregateFromFirebase('changes_Actual', (v) => values.push(v), (e) => errors.push(e));
    await settle();
    assert.equal(errors.length, 1);
    assert.equal(errors[0].message, 'Přehled se nepodařilo načíst.');
    assert.equal(values.length, 0);

    // the same body as before the failure is still delivered: the caller left its error state
    answer = reply(200, { generatedAt: '2026-11-02T08:00:00.000Z', changes: [] }, 'W/"1"');
    await advance(30000);
    assert.equal(requests.length, 2, 'polling went on after the failure');
    assert.equal(values.length, 1);
    stop();
});

test('a failed connection (no answer at all) goes to onError and polling goes on', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    answer = () => Promise.reject(new TypeError('Failed to fetch'));
    const errors = [];
    const stop = watchAggregateFromFirebase('changes_Actual', () => {}, (e) => errors.push(e));
    await settle();
    await advance(30000);
    stop();
    assert.equal(errors.length, 2);
    assert.match(errors[0].message, /připojit k serveru/);
});

test('an error without onError is swallowed and polling goes on', async () => {
    const { watchAggregateFromFirebase } = await import('../public/js/firebase-client.js');
    answer = reply(503, { error: 'x' });
    const stop = watchAggregateFromFirebase('changes_Actual', () => {});
    await settle();
    await advance(30000);
    stop();
    assert.equal(requests.length, 2);
});

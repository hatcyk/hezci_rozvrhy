/**
 * Client side of contract S1 (public/js/firebase-client.js + api.js):
 * the server-issued userId is stored (also after migrating an old ID), every
 * per-user call carries `Authorization: Bearer <ID token>`, and a 401 leads to
 * one re-sign-in and a retry with a fresh token. Firebase and fetch are fakes.
 */
const test = require('node:test');
const assert = require('node:assert/strict');

// The client logs to stdout ("✅ Authenticated with Firebase"), which the test
// runner also uses for its own binary messages; a log line can break that
// stream ("Unable to deserialize cloned data"). Same guard as test/auth.test.js.
console.log = () => {};

const store = new Map();
globalThis.localStorage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: (k) => store.delete(k),
};

// ---- fake Firebase compat SDK ---------------------------------------------
let currentUser = null;
let signIns = 0;
const fakeFirebase = {
    initializeApp: () => ({}),
    auth: () => ({
        get currentUser() { return currentUser; },
        async signInWithCustomToken(token) {
            signIns++;
            const uid = token.replace(/^custom-/, '');
            let n = 0;
            currentUser = { uid, getIdToken: async (force) => `id-${uid}-${force ? 'fresh' : 'cached'}-${++n}` };
        },
    }),
};
globalThis.firebase = fakeFirebase;

// ---- fake fetch -----------------------------------------------------------
const calls = [];
let routes = {};
globalThis.fetch = async (url, init = {}) => {
    const headers = init.headers instanceof Headers ? init.headers : new Headers(init.headers || {});
    calls.push({ url, method: init.method || 'GET', auth: headers.get('Authorization'), body: init.body ? JSON.parse(init.body) : undefined });
    const handler = routes[url] || routes['*'];
    const [status, body] = handler ? handler(calls[calls.length - 1]) : [404, {}];
    return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
};

const NEW_ID = 'anon-0b5f6c1e-7d3a-4c2b-9e8f-1a2b3c4d5e6f';

test('first visit: no stored ID → server issues anon-<uuid>, client stores it', async () => {
    const { authenticateWithFirebase } = await import('../public/js/firebase-client.js');
    routes = { '/api/auth': () => [200, { token: `custom-${NEW_ID}`, userId: NEW_ID }] };
    calls.length = 0;
    await authenticateWithFirebase();
    assert.equal(calls[0].url, '/api/auth');
    assert.equal(calls[0].body.userId, undefined, 'client must not invent an ID');
    assert.equal(localStorage.getItem('userId'), NEW_ID);
    assert.equal(currentUser.uid, NEW_ID);
});

test('legacy anonymous-<ms> ID is replaced by the migrated ID from /api/auth', async () => {
    const { authenticateWithFirebase } = await import('../public/js/firebase-client.js');
    const LEGACY = 'anonymous-1730000000000';
    localStorage.setItem('userId', LEGACY);
    currentUser = { uid: LEGACY, getIdToken: async () => `id-${LEGACY}` }; // session left by version 1.x
    const MIGRATED = 'anon-11111111-2222-4333-8444-555555555555';
    routes = { '/api/auth': (c) => [200, { token: `custom-${MIGRATED}`, userId: MIGRATED, migratedFrom: c.body.userId }] };
    calls.length = 0;
    await authenticateWithFirebase({ force: true });
    assert.equal(calls[0].body.userId, LEGACY, 'old ID is sent once for migration');
    assert.equal(calls[0].auth, `Bearer id-${LEGACY}`, 'and proven with the ID token of its 1.x session');
    assert.equal(localStorage.getItem('userId'), MIGRATED);
});

test('apiFetch sends Bearer ID token and builds the URL from the signed-in uid', async () => {
    const { apiFetch } = await import('../public/js/api.js');
    routes = { '*': () => [200, { ok: true }] };
    calls.length = 0;
    const res = await apiFetch((uid) => [`/api/favorites/${uid}`]);
    assert.equal(res.status, 200);
    assert.equal(calls[0].url, `/api/favorites/${currentUser.uid}`);
    assert.match(calls[0].auth, /^Bearer id-anon-[0-9a-f-]+-cached-\d+$/);
});

test('apiFetch: 401 → sign in again once, retry with a freshly minted token', async () => {
    const { apiFetch } = await import('../public/js/api.js');
    const uid = currentUser.uid;
    let n = 0;
    routes = {
        '/api/auth': () => [200, { token: `custom-${uid}`, userId: uid }],
        '/api/fcm/update-preferences': () => (++n === 1 ? [401, { error: 'expired' }] : [200, { ok: true }]),
    };
    calls.length = 0;
    const before = signIns;
    const res = await apiFetch((u) => ['/api/fcm/update-preferences', { method: 'POST', body: JSON.stringify({ userId: u, watchedTimetables: [] }) }]);
    assert.equal(res.status, 200);
    assert.deepEqual(calls.map(c => c.url), ['/api/fcm/update-preferences', '/api/auth', '/api/fcm/update-preferences']);
    assert.match(calls[1].auth, /^Bearer id-anon-.*-fresh-/, 're-sign-in proves the identity with a refreshed ID token');
    assert.equal(signIns, before + 1);
    assert.match(calls[2].auth, /-fresh-/, 'retry forces a token refresh');
    assert.equal(calls[2].body.userId, uid);
});

test('apiFetch: a second 401 is returned to the caller (no endless loop)', async () => {
    const { apiFetch } = await import('../public/js/api.js');
    const uid = currentUser.uid;
    routes = { '/api/auth': () => [200, { token: `custom-${uid}`, userId: uid }], '/api/fcm/preferences/x': () => [401, {}] };
    calls.length = 0;
    const res = await apiFetch(() => ['/api/fcm/preferences/x']);
    assert.equal(res.status, 401);
    assert.equal(calls.filter(c => c.url === '/api/auth').length, 1);
});

test('concurrent re-sign-ins share one /api/auth request', async () => {
    const { authenticateWithFirebase } = await import('../public/js/firebase-client.js');
    const uid = currentUser.uid;
    routes = { '/api/auth': () => [200, { token: `custom-${uid}`, userId: uid }] };
    calls.length = 0;
    await Promise.all([authenticateWithFirebase({ force: true }), authenticateWithFirebase({ force: true })]);
    assert.equal(calls.filter(c => c.url === '/api/auth').length, 1);
});

test('favorites use the authenticated helper (no anonymous-<ms> IDs)', async () => {
    const { loadFavorites, saveFavorites } = await import('../public/js/favorites.js');
    const { state } = await import('../public/js/state.js');
    routes = { '*': (c) => [200, c.method === 'GET' ? { favoriteTimetables: [{ type: 'Class', id: 'ZL' }] } : { ok: true }] };
    calls.length = 0;
    await loadFavorites();
    await saveFavorites([{ type: 'Room', id: 'R1' }]);
    assert.deepEqual(state.favoriteTimetables, [{ type: 'Room', id: 'R1' }]);
    for (const c of calls) {
        assert.equal(c.url, `/api/favorites/${encodeURIComponent(currentUser.uid)}`);
        assert.match(c.auth, /^Bearer /);
    }
    assert.ok(!/^anonymous-/.test(localStorage.getItem('userId')));
});

test('missing Firebase SDK → readable Czech message instead of SDK internals', async () => {
    const fc = await import('../public/js/firebase-client.js');
    delete globalThis.firebase;
    try {
        assert.equal(fc.isFirebaseSdkLoaded(), false);
        await assert.rejects(fc.initializeFirebase({}), { message: fc.FIREBASE_UNAVAILABLE_MESSAGE });
        // a read needs the ID token: without the SDK it fails with the same message, before any request
        const calls0 = calls.length;
        await assert.rejects(fc.fetchDefinitionsFromFirebase(), { message: fc.FIREBASE_UNAVAILABLE_MESSAGE });
        assert.equal(calls.length, calls0, 'no request without a token');
    } finally {
        globalThis.firebase = fakeFirebase;
    }
});

// ---- sign-in with a session restored by the SDK (fresh module instances) ----
const STORED = 'anon-22222222-3333-4444-8555-666666666666';

test('restored session for the stored anon ID: waits for it and makes no /api/auth call', async () => {
    const saved = globalThis.firebase;
    localStorage.setItem('userId', STORED);
    let restored = null;
    let listeners = 0;
    globalThis.firebase = {
        ...saved,
        auth: () => ({
            get currentUser() { return restored; },
            onAuthStateChanged(cb) {
                listeners++;
                setTimeout(() => { restored = { uid: STORED, getIdToken: async () => `id-${STORED}` }; cb(restored); }, 10);
                return () => {};
            },
            async signInWithCustomToken() { throw new Error('must not sign in again'); },
        }),
    };
    try {
        const fc = await import('../public/js/firebase-client.js?restored-session');
        calls.length = 0;
        assert.equal(await fc.authenticateWithFirebase(), true);
        assert.equal(listeners, 1, 'waited for Firebase to restore the session');
        assert.equal(calls.length, 0);
    } finally {
        globalThis.firebase = saved;
    }
});

test('start of a 1.x user: restored legacy session, no force → ID migrated with its ID token', async () => {
    const saved = globalThis.firebase;
    const LEGACY = 'anonymous-1731111111111';
    const MIGRATED = 'anon-33333333-4444-4555-8666-777777777777';
    localStorage.setItem('userId', LEGACY);
    let user = null;
    globalThis.firebase = {
        ...saved,
        auth: () => ({
            get currentUser() { return user; },
            // The session version 1.x left in the browser comes back asynchronously.
            onAuthStateChanged(cb) {
                setTimeout(() => { user = { uid: LEGACY, getIdToken: async () => `id-${LEGACY}` }; cb(user); }, 10);
                return () => {};
            },
            async signInWithCustomToken(token) { user = { uid: token.replace(/^custom-/, ''), getIdToken: async () => 'x' }; },
        }),
    };
    try {
        const fc = await import('../public/js/firebase-client.js?legacy-start');
        routes = { '/api/auth': (c) => [200, { token: `custom-${MIGRATED}`, userId: MIGRATED, migratedFrom: c.body.userId }] };
        calls.length = 0;
        // Exactly what public/js/main.js does at boot: no `force`.
        assert.equal(await fc.authenticateWithFirebase(), true);
        assert.equal(calls.length, 1, 'a restored LEGACY session must not be taken for a finished sign-in');
        assert.equal(calls[0].url, '/api/auth');
        assert.equal(calls[0].body.userId, LEGACY);
        assert.equal(calls[0].auth, `Bearer id-${LEGACY}`);
        assert.equal(localStorage.getItem('userId'), MIGRATED);
        assert.equal(user.uid, MIGRATED);
    } finally {
        globalThis.firebase = saved;
    }
});

test('stored ID without its own session: no foreign ID token is sent, the server issues a new identity', async () => {
    const saved = globalThis.firebase;
    const OTHER = 'anon-77777777-8888-4999-8aaa-bbbbbbbbbbbb';
    try {
        for (const session of [null, { uid: OTHER, getIdToken: async () => `id-${OTHER}` }]) {
            let user = session;
            globalThis.firebase = {
                ...saved,
                auth: () => ({
                    get currentUser() { return user; },
                    async signInWithCustomToken(token) { user = { uid: token.replace(/^custom-/, ''), getIdToken: async () => 'x' }; },
                }),
            };
            localStorage.setItem('userId', STORED);
            const fc = await import(`../public/js/firebase-client.js?no-session-${session ? 'foreign' : 'none'}`);
            routes = { '/api/auth': () => [200, { token: `custom-${NEW_ID}`, userId: NEW_ID }] };
            calls.length = 0;
            await fc.authenticateWithFirebase();
            assert.equal(calls[0].url, '/api/auth');
            assert.equal(calls[0].auth, null);
            assert.equal(calls[0].body.userId, STORED);
            assert.equal(localStorage.getItem('userId'), NEW_ID);
        }
    } finally {
        globalThis.firebase = saved;
    }
});

test('1.x migration: a failed Firebase sign-in keeps the old ID, the retry migrates it with its ID token', async () => {
    const saved = globalThis.firebase;
    const savedError = console.error;
    console.error = () => {};
    const LEGACY = 'anonymous-1732222222222';
    const MIGRATED = 'anon-44444444-5555-4666-8777-888888888888';
    localStorage.setItem('userId', LEGACY);
    let user = { uid: LEGACY, getIdToken: async () => `id-${LEGACY}` };
    let failing = true;
    globalThis.firebase = {
        ...saved,
        auth: () => ({
            get currentUser() { return user; },
            async signInWithCustomToken(token) {
                if (failing) throw new Error('auth/network-request-failed');
                user = { uid: token.replace(/^custom-/, ''), getIdToken: async () => 'x' };
            },
        }),
    };
    try {
        const fc = await import('../public/js/firebase-client.js?migration-retry');
        // Like the server: the migrated ID only for the legacy ID proven by its token
        routes = {
            '/api/auth': (c) => (c.body.userId === LEGACY && c.auth === `Bearer id-${LEGACY}`
                ? [200, { token: `custom-${MIGRATED}`, userId: MIGRATED, migratedFrom: LEGACY }]
                : [200, { token: `custom-${NEW_ID}`, userId: NEW_ID }]),
        };
        calls.length = 0;
        await assert.rejects(fc.authenticateWithFirebase(), /network-request-failed/);
        assert.equal(localStorage.getItem('userId'), LEGACY, 'the new ID is stored only once its session exists');
        assert.equal(user.uid, LEGACY);

        // Next start
        failing = false;
        assert.equal(await fc.authenticateWithFirebase(), true);
        assert.equal(calls.length, 2);
        assert.equal(calls[1].body.userId, LEGACY);
        assert.equal(calls[1].auth, `Bearer id-${LEGACY}`, 'still proves the old identity');
        assert.equal(localStorage.getItem('userId'), MIGRATED, 'the settings moved with the migrated ID');
        assert.equal(user.uid, MIGRATED);
    } finally {
        globalThis.firebase = saved;
        console.error = savedError;
    }
});

// The app's own /api/auth no longer limits (routes/new-users.js limits new users
// documents instead), but a rate limit in front of it (Vercel Firewall) may.
test('429 from /api/auth (a rate limit in front of the app): sign-in fails cleanly, nothing is lost, a later attempt asks again', async () => {
    const saved = globalThis.firebase;
    const savedError = console.error;
    console.error = () => {};
    const LIMIT = [429, { error: 'Příliš mnoho nových přihlášení z této sítě, zkuste to později.', retryAfterSec: 120 }];
    let user = null;
    let signedIn = 0;
    globalThis.firebase = {
        ...saved,
        auth: () => ({
            get currentUser() { return user; },
            async signInWithCustomToken(token) { signedIn++; user = { uid: token.replace(/^custom-/, ''), getIdToken: async () => 'x' }; },
        }),
    };
    localStorage.setItem('userId', STORED); // its session is gone (cleared site data)
    try {
        const fc = await import('../public/js/firebase-client.js?rate-limited');
        routes = { '/api/auth': () => LIMIT };
        calls.length = 0;
        await assert.rejects(fc.authenticateWithFirebase());
        assert.equal(calls.length, 1, 'one request, no retry loop');
        assert.equal(signedIn, 0, 'no Firebase sign-in without a token');
        assert.equal(localStorage.getItem('userId'), STORED, 'the stored ID is kept for the next start');

        // Per-user calls fail the same way instead of hanging or looping.
        const { apiFetch } = await import('../public/js/api.js');
        calls.length = 0;
        await assert.rejects(apiFetch((uid) => [`/api/favorites/${uid}`]));
        assert.deepEqual(calls.map(c => c.url), ['/api/auth'], 'nothing is sent without a session');

        // The limit is over: the next attempt is not stuck on the failure.
        routes = { '/api/auth': () => [200, { token: `custom-${NEW_ID}`, userId: NEW_ID }] };
        calls.length = 0;
        assert.equal(await fc.authenticateWithFirebase(), true);
        assert.equal(calls.length, 1);
        assert.equal(localStorage.getItem('userId'), NEW_ID);
    } finally {
        globalThis.firebase = saved;
        console.error = savedError;
    }
});

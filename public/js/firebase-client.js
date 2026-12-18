/**
 * Firebase Client SDK
 * Handles Firebase initialization and authentication for frontend.
 * The documents of the app (definitions, timetables, aggregates, last update)
 * are read from the server's read API (/api/data, server-rs/STORAGE.md).
 */

// Firebase will be loaded via CDN in index.html
// This file assumes window.firebase is available

import { apiError } from './api-error.js';

let firebaseApp = null;
let isAuthenticated = false;
let authPromise = null;
// The last failed sign-in ({ at, error }); null after a successful one.
let signInFailure = null;

/**
 * Shown instead of SDK internals ("Firestore not initialized...") when the
 * Firebase scripts did not load - blocked by an ad blocker, a captive portal
 * or a dead connection before the service worker cached them.
 */
export const FIREBASE_UNAVAILABLE_MESSAGE =
    'Nepodařilo se připojit k serveru rozvrhů. Zkontrolujte připojení k internetu, případně vypněte blokování obsahu pro tuto stránku, a obnovte ji.';

/**
 * Every step of the start has a time limit, so a request that never answers
 * (a proxy holding the connection, an extension, a dead Wi-Fi) cannot leave
 * "Načítám…" on screen for good. Normal answers take well under a second
 * (sign-in ~1 s, a read ~0.3-0.8 s); the limits only cut off a hang.
 */
export const STEP_LIMITS = Object.freeze({
    authState: 5000,  // restoring the saved Firebase session
    authFetch: 6000,  // POST /api/auth, per attempt (one retry)
    signIn: 8000,     // signInWithCustomToken, getIdToken
    read: 8000,       // one GET of the read API (definitions, timetable, aggregate, last update)
});

/** Shown when a step ran out of time. */
export const TIMEOUT_MESSAGE =
    'Server rozvrhů neodpovídá. Zkontrolujte připojení k internetu, případně vypněte blokování obsahu pro tuto stránku, a zkuste to znovu.';

/**
 * Rejects with a `code: 'timeout'` error when `promise` takes longer than
 * `ms`. The work itself goes on (a caller that can abort it does so); its
 * outcome stays in `error.pending` for callers that can still use a late answer.
 * Plain setTimeout, so the limit also works with fake timers in tests.
 */
export function withTimeout(promise, ms, message = TIMEOUT_MESSAGE) {
    let timer = null;
    const limit = new Promise((_, reject) => {
        timer = setTimeout(() => {
            const error = new Error(message);
            error.code = 'timeout';
            error.pending = promise;
            reject(error);
        }, ms);
    });
    return Promise.race([promise, limit]).finally(() => clearTimeout(timer));
}

export const isTimeout = (error) => !!error && error.code === 'timeout';

/** True when the Firebase compat SDK scripts from index.html are loaded. */
export function isFirebaseSdkLoaded() {
    return typeof firebase !== 'undefined' && !!firebase && typeof firebase.initializeApp === 'function';
}

function requireSdk() {
    if (!isFirebaseSdkLoaded()) throw new Error(FIREBASE_UNAVAILABLE_MESSAGE);
    return firebase;
}

/**
 * Initialize Firebase Client SDK (sign-in and push notifications only)
 * @param {object} config - Firebase configuration (from index.html)
 */
export async function initializeFirebase(config) {
    try {
        if (firebaseApp) {
            console.log('Firebase already initialized');
            return { app: firebaseApp };
        }

        // Initialize Firebase App
        const sdk = requireSdk();
        firebaseApp = sdk.initializeApp(config);

        console.log('✅ Firebase Client initialized');

        return { app: firebaseApp };
    } catch (error) {
        console.error('❌ Failed to initialize Firebase:', error);
        throw error;
    }
}

// Same format check as the server (backend/auth-middleware.js).
const USER_ID_RE = /^anon-[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

/**
 * Wait until Firebase has restored the session saved in the browser:
 * auth().currentUser is null until then, even for a signed-in user.
 */
function authStateReady(auth) {
    // Past the limit the start goes on as if there were no saved session
    if (typeof auth.authStateReady === 'function') return withTimeout(auth.authStateReady(), STEP_LIMITS.authState).catch(() => {});
    if (typeof auth.onAuthStateChanged !== 'function') return Promise.resolve();
    return new Promise((resolve) => {
        let unsubscribe = null;
        let settled = false;
        const done = () => {
            if (settled) return;
            settled = true;
            clearTimeout(timer);
            if (unsubscribe) unsubscribe();
            resolve();
        };
        const timer = setTimeout(done, STEP_LIMITS.authState);
        unsubscribe = auth.onAuthStateChanged(done, done);
        if (settled) unsubscribe();
    });
}

/**
 * Authenticate with backend and Firebase (contract S1).
 *
 * The server decides the identity: it returns a new `anon-<uuid>` for first
 * visits and migrates the old guessable `anonymous-<ms>` IDs, so the returned
 * userId - not the one we sent - is what gets stored. The stored ID alone is
 * not enough: the server re-issues it (or migrates a legacy one) only with
 * the ID token of the Firebase session that belongs to it.
 * Concurrent callers (boot + a 401 retry) share one sign-in.
 * @param {{ force?: boolean }} [opts] - force a new sign-in (after a 401)
 */
export function authenticateWithFirebase({ force = false } = {}) {
    if (isAuthenticated && !force) return Promise.resolve(true);
    if (!authPromise) {
        authPromise = signIn(force).finally(() => { authPromise = null; });
    }
    return authPromise;
}

async function signIn(force = false) {
    try {
        const sdk = requireSdk();
        const auth = sdk.auth();
        await authStateReady(auth);

        const storedId = localStorage.getItem('userId') || undefined;
        const user = auth.currentUser;
        const ownsStoredId = !!(user && storedId && user.uid === storedId);

        // The SDK keeps the session by itself: a restored session for the
        // stored anon-<uuid> needs no new custom token.
        if (ownsStoredId && !force && USER_ID_RE.test(storedId)) {
            isAuthenticated = true;
            signInFailure = null;
            return true;
        }

        // Prove that the stored ID is ours with the session's ID token.
        let idToken = null;
        if (ownsStoredId) {
            try {
                idToken = await withTimeout(user.getIdToken(force), STEP_LIMITS.signIn);
            } catch (err) {
                // No answer: give up this sign-in and keep the stored ID with its
                // session, the next start proves it again. A refused refresh is
                // final: the server hands out a new ID.
                if (isTimeout(err)) throw err;
                idToken = null;
            }
        }

        // Get custom token from backend
        const { token, userId, migratedFrom } = await requestCustomToken(storedId, idToken);
        if (!token || !userId) throw new Error('Auth response is missing token or userId');

        // Sign in with custom token
        await withTimeout(auth.signInWithCustomToken(token), STEP_LIMITS.signIn);

        // Save the server-issued userId (it changes once when an old ID is
        // migrated) only now: while the sign-in fails, the old ID and its
        // session stay together and the next start can prove the ID again.
        localStorage.setItem('userId', userId);
        if (migratedFrom) console.log(`🔁 User ID migrated from ${migratedFrom}`);

        isAuthenticated = true;
        signInFailure = null;
        console.log('✅ Authenticated with Firebase');

        return true;
    } catch (error) {
        isAuthenticated = false;
        signInFailure = { at: Date.now(), error };
        console.error('❌ Firebase authentication failed:', error);
        throw error;
    }
}

// Shown in toasts (enabling notifications): Czech, with the limit's own text on 429
const AUTH_FAILED_MESSAGE = 'Nepodařilo se přihlásit k serveru aplikace. Zkuste to prosím znovu.';

/**
 * The /api/auth request that index.html sends on a first visit (no saved ID,
 * nothing to prove) while the SDK still downloads: the same request as below,
 * only earlier. Used once.
 */
function takeEarlyAuth() {
    const early = typeof window !== 'undefined' ? window.__authEarly : null;
    if (!early || !early.response) return null;
    window.__authEarly = null;
    return early;
}

/** One POST /api/auth (or the early one), answer and body within STEP_LIMITS.authFetch. */
function postAuth(early, headers, body) {
    const controller = early || typeof AbortController === 'undefined' ? null : new AbortController();
    const request = early
        ? early.response
        : fetch('/api/auth', { method: 'POST', headers, body, ...(controller ? { signal: controller.signal } : {}) });
    const read = request.then(async (response) => ({ response, data: response.ok ? await response.json() : null }));
    return withTimeout(read, STEP_LIMITS.authFetch).catch((err) => {
        if (isTimeout(err)) {
            if (early && early.abort) early.abort();
            else if (controller) controller.abort();
        }
        throw err;
    });
}

/**
 * Custom token from POST /api/auth. A hang, a dropped connection or a 5xx
 * (cold start of the serverless function, a lost answer) gets one more try;
 * a 4xx - the limit's 429 - is the server's answer and is not repeated.
 */
async function requestCustomToken(storedId, idToken) {
    const headers = { 'Content-Type': 'application/json' };
    if (idToken) headers.Authorization = `Bearer ${idToken}`;
    const body = JSON.stringify({ userId: storedId });
    let lastError = null;
    for (let attempt = 0; attempt < 2; attempt++) {
        const early = attempt === 0 && !storedId && !idToken ? takeEarlyAuth() : null;
        let result;
        try {
            result = await postAuth(early, headers, body);
        } catch (err) {
            lastError = isTimeout(err) ? err : new Error(AUTH_FAILED_MESSAGE);
            continue;
        }
        const { response, data } = result;
        if (response.ok) return data || {};
        lastError = await apiError(response, AUTH_FAILED_MESSAGE);
        if (response.status < 500) break;
    }
    throw lastError;
}

/**
 * The signed-in user's ID: the token's uid is authoritative (the server
 * compares it with the userId in the URL/body), localStorage is the fallback.
 */
export function getCurrentUserId() {
    try {
        const uid = isFirebaseSdkLoaded() && firebase.auth && firebase.auth().currentUser
            ? firebase.auth().currentUser.uid
            : null;
        return uid || localStorage.getItem('userId');
    } catch {
        return localStorage.getItem('userId');
    }
}

/**
 * Fresh Firebase ID token for `Authorization: Bearer`. getIdToken() refreshes
 * an expired token by itself (they live one hour); forceRefresh is used after
 * the server rejected one.
 * @param {boolean} [forceRefresh]
 * @returns {Promise<string>}
 */
export async function getIdToken(forceRefresh = false) {
    let user = isFirebaseSdkLoaded() ? firebase.auth().currentUser : null;
    if (!user) {
        await authenticateWithFirebase({ force: true });
        user = firebase.auth().currentUser;
    }
    if (!user) throw new Error('Not signed in');
    return user.getIdToken(forceRefresh);
}

/* ── read API (server-rs/STORAGE.md, "Read API") ─────────────────────── */

const DATA_API = '/api/data';

/**
 * How long after a failed sign-in a read fails with that sign-in's error
 * instead of starting a sign-in of its own. The page has just waited for the
 * failed one: a second wait would only delay the error message (or the notice
 * above the saved copy). Later reads (the next poll, another timetable, "Zkusit
 * znovu") sign in again.
 */
export const SIGN_IN_RETRY_MS = 10000;

/** The ID token for a read; see SIGN_IN_RETRY_MS. A sign-in in progress is awaited. */
function getReadToken(forceRefresh) {
    const signedIn = isFirebaseSdkLoaded() && !!firebase.auth().currentUser;
    if (!signedIn && !authPromise && signInFailure && Date.now() - signInFailure.at < SIGN_IN_RETRY_MS) {
        return Promise.reject(signInFailure.error);
    }
    return getIdToken(forceRefresh);
}

/**
 * One GET of the read API with `Authorization: Bearer <ID token>`. Same
 * mechanism as apiFetch in api.js (which cannot be imported here, api.js
 * imports this file): a 401 gets one re-sign-in and one retry with a fresh token.
 * A failed connection is FIREBASE_UNAVAILABLE_MESSAGE; an abort passes through.
 */
async function sendDataRequest(path, signal) {
    const send = async (forceRefresh) => {
        const token = await getReadToken(forceRefresh);
        try {
            return await fetch(`${DATA_API}${path}`, { headers: { Authorization: `Bearer ${token}` }, ...(signal ? { signal } : {}) });
        } catch (err) {
            if (err && err.name === 'AbortError') throw err;
            throw new Error(FIREBASE_UNAVAILABLE_MESSAGE);
        }
    };
    const response = await send(false);
    if (response.status !== 401) return response;

    await authenticateWithFirebase({ force: true });
    return send(true);
}

/**
 * One read of the API within STEP_LIMITS.read: resolves with the response and,
 * for a 200 answer only, its body text (the caller parses it). A timeout aborts
 * the request and rejects with the timeout error.
 * @returns {Promise<{ response: Response, text: string|null }>}
 */
async function readData(path) {
    const controller = typeof AbortController === 'function' ? new AbortController() : null;
    const read = sendDataRequest(path, controller ? controller.signal : null).then(async (response) => ({
        response,
        text: response.ok ? await response.text() : null,
    }));
    try {
        return await withTimeout(read, STEP_LIMITS.read);
    } catch (err) {
        if (isTimeout(err) && controller) controller.abort();
        throw err;
    }
}

/**
 * Fetch definitions (classes, teachers, rooms) from the server
 */
export async function fetchDefinitionsFromFirebase() {
    try {
        const { response, text } = await readData('/definitions');
        if (response.status === 404) {
            throw new Error('Seznam tříd, učitelů a učeben zatím není k dispozici.');
        }
        if (!response.ok) {
            throw await apiError(response, 'Seznam tříd, učitelů a učeben se nepodařilo načíst.');
        }

        const data = JSON.parse(text);
        return {
            classes: data.classes || [],
            teachers: data.teachers || [],
            rooms: data.rooms || [],
        };
    } catch (error) {
        console.error('Failed to fetch definitions from server:', error);
        throw error;
    }
}

/**
 * Fetch timetable from the server
 */
export async function fetchTimetableFromFirebase(type, id, scheduleType) {
    try {
        // Capitalize schedule type to match the stored keys (Actual/Permanent/Next)
        const capitalizedScheduleType = scheduleType.charAt(0).toUpperCase() + scheduleType.slice(1);
        const { response, text } = await readData(`/timetables/${type}/${encodeURIComponent(id)}/${capitalizedScheduleType}`);
        if (response.status === 404) {
            // Shown to the user (loadTimetable), so Czech and without the internal key
            throw new Error('Tento rozvrh zatím není k dispozici. Zkuste to prosím později.');
        }
        if (!response.ok) {
            throw await apiError(response, 'Rozvrh se nepodařilo načíst. Zkuste to prosím později.');
        }

        const data = JSON.parse(text);
        return data.data || [];
    } catch (error) {
        console.error(`Failed to fetch timetable from server:`, error);
        throw error;
    }
}

/**
 * Summary aggregate (contract S3: changes_Actual|Next, freeRooms_Actual|Next).
 * One read instead of every class / room timetable.
 * @returns {Promise<object|null>} null until prefetch has written it
 */
export async function fetchAggregateFromFirebase(id) {
    const { response, text } = await readData(`/aggregates/${encodeURIComponent(id)}`);
    if (response.status === 404) return null;
    if (!response.ok) throw await apiError(response, 'Přehled se nepodařilo načíst.');
    return JSON.parse(text);
}

/** Interval of the aggregate watch: one read every 30 s while the page is visible. */
export const AGGREGATE_POLL_MS = 30000;

/**
 * Live aggregate for the kiosk: read at once, then every AGGREGATE_POLL_MS.
 * `onData` gets only a new answer (the ETag changed, or the body text when
 * there is no ETag); a missing aggregate is `null`. No polling while the page
 * is hidden; on return to the page a read follows at once. A failed read goes
 * to `onError` (when given) and the polling goes on.
 * @returns {() => void} unsubscribe: stops the timer and the listener; no
 *   callback is called after it, not even by a request still in flight
 */
export function watchAggregateFromFirebase(id, onData, onError) {
    const path = `/aggregates/${encodeURIComponent(id)}`;
    const hasDocument = typeof document !== 'undefined' && !!document;
    let stopped = false;
    let inFlight = false;
    let timer = null;
    let lastKey = null; // ETag (or body text) of the last answer given to onData

    const hidden = () => hasDocument && !!document.hidden;

    const schedule = () => {
        clearTimeout(timer);
        timer = null;
        if (!stopped && !hidden()) timer = setTimeout(refresh, AGGREGATE_POLL_MS);
    };

    /** One read: { key, data } of the answer, or a throw for a failed one. */
    async function readAnswer() {
        const { response, text } = await readData(path);
        if (response.status === 404) return { key: 'missing', data: null };
        if (!response.ok) throw await apiError(response, 'Přehled se nepodařilo načíst.');
        return { key: response.headers.get('ETag') || `text:${text}`, data: JSON.parse(text) };
    }

    async function refresh() {
        if (stopped || inFlight) return; // the request in flight schedules the next read
        inFlight = true;
        clearTimeout(timer);
        timer = null;
        let answer;
        try {
            answer = await readAnswer();
        } catch (error) {
            inFlight = false;
            if (stopped) return;
            lastKey = null; // the next good answer is given even when it equals the last one
            try {
                if (onError) onError(error);
            } finally {
                schedule();
            }
            return;
        }
        inFlight = false;
        if (stopped) return;
        try {
            if (answer.key !== lastKey) {
                lastKey = answer.key;
                onData(answer.data);
            }
        } finally {
            schedule(); // a throwing callback must not stop the polling
        }
    }

    const onVisibility = () => {
        if (stopped) return;
        if (hidden()) {
            clearTimeout(timer);
            timer = null;
        } else {
            refresh();
        }
    };
    if (hasDocument && typeof document.addEventListener === 'function') {
        document.addEventListener('visibilitychange', onVisibility);
    }

    refresh();

    return () => {
        stopped = true;
        clearTimeout(timer);
        timer = null;
        if (hasDocument && typeof document.removeEventListener === 'function') {
            document.removeEventListener('visibilitychange', onVisibility);
        }
    };
}

/**
 * Get last update timestamp (ISO 8601 text from the server), or null
 */
export async function getLastUpdateTime() {
    try {
        const { response, text } = await readData('/last-update');
        if (!response.ok) throw await apiError(response, 'Čas poslední aktualizace se nepodařilo načíst.');
        return JSON.parse(text).timestamp ?? null;
    } catch (error) {
        console.error('Failed to get last update time:', error);
        return null;
    }
}

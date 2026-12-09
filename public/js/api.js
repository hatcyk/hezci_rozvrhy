/**
 * API Layer - reads from Firebase instead of Bakalari API directly
 */

import { fetchDefinitionsFromFirebase, fetchTimetableFromFirebase, fetchAggregateFromFirebase, watchAggregateFromFirebase, authenticateWithFirebase, getIdToken, getCurrentUserId, withTimeout, isTimeout, STEP_LIMITS } from './firebase-client.js';
import { setCache, getCacheEvenExpired, getCacheEntry, getCacheAge, TTL } from './cache.js';
import { setOfflineMode, isOffline } from './offline.js';
import { weekKeyOf } from './utils.js';

/**
 * Call a per-user API endpoint with `Authorization: Bearer <Firebase ID token>`
 * (contract S1: the server verifies the token and rejects a userId that is not
 * the caller's).
 *
 * `build` receives the current userId and returns [url, init], so a retry after
 * a re-sign-in uses the new ID if the server migrated it in between.
 * On 401 (expired/revoked token, unknown user) it signs in again once and
 * retries with a freshly minted token; other statuses are returned as they are.
 *
 * @param {(userId: string) => [string, RequestInit?]} build
 * @returns {Promise<Response>}
 */
export async function apiFetch(build) {
    const send = async (forceRefresh) => {
        const token = await getIdToken(forceRefresh);
        const userId = getCurrentUserId();
        if (!userId) throw new Error('User ID not found');
        const [url, init = {}] = build(userId);
        const headers = new Headers(init.headers || {});
        headers.set('Authorization', `Bearer ${token}`);
        if (init.body !== undefined && !headers.has('Content-Type')) {
            headers.set('Content-Type', 'application/json');
        }
        return fetch(url, { ...init, headers });
    };

    const response = await send(false);
    if (response.status !== 401) return response;

    await authenticateWithFirebase({ force: true });
    return send(true);
}

// Session cache for faster repeated access
const sessionCache = {
    definitions: null,
    timetables: new Map(),
};

const DEFINITIONS_KEY = 'definitions';
const timetableKey = (type, id, scheduleType) => `timetable_${type}_${id}_${scheduleType}`;

/*
 * Start: Firestore reads need the signed-in session (contract S1), but the
 * saved copy of the last timetable can be on screen before that. While
 * main.js signs in, reads wait here; callers that render the saved
 * timetable right away (`early`) take the saved copy instead and are
 * refreshed by main.js once the sign-in is over.
 */
let signInGate = null;

/** Reads wait for `promise` (the sign-in; it must not reject for good). */
export function holdReadsUntil(promise) {
    const gate = Promise.resolve(promise).catch(() => {}).then(() => {
        if (signInGate === gate) signInGate = null;
    });
    signInGate = gate;
    return gate;
}

/** Saved definitions (any age) or null - for the first paint, no network. */
export function cachedDefinitions() {
    return getCacheEvenExpired(DEFINITIONS_KEY);
}

/** Saved copy of a timetable (any age) or null - for the first paint, no network. */
export function cachedTimetable(type, id, scheduleType) {
    return getCacheEvenExpired(timetableKey(type, id, scheduleType));
}

/**
 * Fetch definitions (classes, teachers, rooms) from Firebase
 * Falls back to localStorage cache when offline.
 */
export async function fetchDefinitions() {
    // Check session cache first
    if (sessionCache.definitions) {
        return sessionCache.definitions;
    }

    // If browser reports offline, prefer cached data immediately
    if (!navigator.onLine) {
        const cached = getCacheEvenExpired(DEFINITIONS_KEY);
        if (cached) {
            console.log('📴 Offline — using cached definitions');
            sessionCache.definitions = cached;
            setOfflineMode(true, getCacheAge(DEFINITIONS_KEY));
            return cached;
        }
    }

    if (signInGate) await signInGate;

    try {
        const definitions = await fetchDefinitionsFromFirebase();

        sessionCache.definitions = definitions;
        setCache(DEFINITIONS_KEY, definitions, TTL.DEFINITIONS);

        if (isOffline() && navigator.onLine) setOfflineMode(false);

        console.log(`Loaded definitions from Firebase: ${definitions.classes.length} classes, ${definitions.teachers.length} teachers, ${definitions.rooms.length} rooms`);

        return definitions;
    } catch (error) {
        console.error('Failed to fetch definitions:', error);

        // Network/Firebase failure — fall back to any cached copy
        const cached = getCacheEvenExpired(DEFINITIONS_KEY);
        if (cached) {
            console.warn('⚠️ Using cached definitions (fetch failed)');
            sessionCache.definitions = cached;
            setOfflineMode(true, getCacheAge(DEFINITIONS_KEY));
            return cached;
        }

        // No answer in time: the error says so (main.js shows TIMEOUT_MESSAGE)
        if (isTimeout(error)) throw error;
        throw new Error('Nepodařilo se načíst seznamy z Firebase');
    }
}

/* Obnova rozvrhu na pozadí (B3): jedna běžící obnova na uložený klíč. */
const timetableRefresh = new Map(); // persistKey -> Promise
// Rozpracovaná čtení Firestore podle persistKey: souběžní volající (předčtení + Enter, obnova) čekají na jedno
const networkReads = new Map();

/**
 * Čerstvá kopie se liší od uložené: timetable.js překreslí rozvrh, pokud je
 * na obrazovce (bez něj by prošlá kopie zůstala až do dalšího výběru).
 */
function announceFreshTimetable(detail) {
    if (typeof document !== 'undefined') document.dispatchEvent(new CustomEvent('timetablefresh', { detail }));
}

/** Týden uložené kopie: pole `week`, a když chybí (kopie před jeho zavedením), den uložení. */
function savedWeekOf(saved) {
    if (saved.week) return saved.week;
    if (!Number.isFinite(saved.timestamp)) return null;
    return weekKeyOf(new Date(saved.timestamp));
}

/** Čtení rozvrhu z Firestore; souběžný dotaz na stejný rozvrh dostane tentýž Promise (jedno čtení). */
function readTimetableNetwork(type, id, scheduleType, persistKey) {
    let read = networkReads.get(persistKey);
    if (!read) {
        read = (async () => {
            if (signInGate) await signInGate;
            return fetchTimetableFromFirebase(type, id, scheduleType);
        })().finally(() => networkReads.delete(persistKey));
        networkReads.set(persistKey, read);
    }
    return read;
}

/** Načte čerstvý rozvrh na pozadí; při změně oznámí `timetablefresh`. Chyba je tichá (zůstane uložená kopie). */
function refreshTimetableInBackground({ type, id, scheduleType, week, sessionKey, persistKey, previous }) {
    if (timetableRefresh.has(persistKey)) return;
    const job = (async () => {
        const data = await readTimetableNetwork(type, id, scheduleType, persistKey);
        // Session cache se plní až z odpovědi Firestore (ne z uložené kopie): jinak by se obnova nespustila
        sessionCache.timetables.set(sessionKey, data);
        setCache(persistKey, data, TTL.TIMETABLE, week);
        if (isOffline() && navigator.onLine) setOfflineMode(false);
        if (JSON.stringify(data) !== JSON.stringify(previous)) announceFreshTimetable({ type, id, scheduleType });
    })()
        .catch((error) => console.warn(`Background refresh of timetable failed: ${persistKey}`, error?.message || error))
        .finally(() => timetableRefresh.delete(persistKey));
    timetableRefresh.set(persistKey, job);
}

/**
 * Fetch timetable from Firebase (stale-while-revalidate, B3):
 *  - session cache → hned;
 *  - offline → uložená kopie v jakémkoli stáří;
 *  - uložená kopie téhož týdne (any age) → hned, a na pozadí se načte čerstvá
 *    (jednou za relaci; timetablefresh při změně);
 *  - jinak Firestore (po přihlášení).
 * @param {{ early?: boolean, noWait?: boolean, quiet?: boolean }} [opts]
 *   early/noWait: bez uložené kopie se nečeká na přihlášení (viz níže);
 *   quiet: předčtení – nemění stav offline režimu a nehlásí chyby (predictive prefetch)
 */
export async function fetchTimetable(type, id, scheduleType, date = null, { early = false, noWait = false, quiet = false, network = false } = {}) {
    const sessionKey = `${type}_${id}_${scheduleType}_${date || 'current'}`;
    const persistKey = timetableKey(type, id, scheduleType);
    const week = date || null;

    // Check session cache first
    if (sessionCache.timetables.has(sessionKey)) return sessionCache.timetables.get(sessionKey);

    // If browser reports offline, prefer cached data immediately
    if (!navigator.onLine) {
        const cached = getCacheEvenExpired(persistKey);
        if (cached) {
            sessionCache.timetables.set(sessionKey, cached);
            if (!quiet) setOfflineMode(true, getCacheAge(persistKey));
            return cached;
        }
    }

    // Uložená kopie téhož týdne se ukáže hned, bez čekání na síť či přihlášení, a čerstvá
    // se načte na pozadí. Session cache (plní se až z odpovědi Firestore) brání dalším čtením v relaci.
    // network: ruční obnovení – čeká se na Firestore (uložená kopie jen jako záloha při chybě)
    // Kopie uložené před zavedením pole week nemá týden: odvodí se z jejího data uložení
    const saved = network ? null : getCacheEntry(persistKey);
    if (saved && saved.data && savedWeekOf(saved) === (week || weekKeyOf(new Date()))) {
        refreshTimetableInBackground({ type, id, scheduleType, week, sessionKey, persistKey, previous: saved.data });
        return saved.data;
    }

    if (signInGate) {
        // noWait: an optional extra of the first paint (next week in the overview) - not now
        if (early && noWait) throw new Error('Rozvrh se načte po přihlášení.');
        await signInGate;
    }

    try {
        // Note: Firebase stores data by scheduleType (Actual/Permanent/Next),
        // not by date. The backend prefetches all schedule types.
        const data = await readTimetableNetwork(type, id, scheduleType, persistKey);

        sessionCache.timetables.set(sessionKey, data);
        setCache(persistKey, data, TTL.TIMETABLE, week);

        if (isOffline() && navigator.onLine) setOfflineMode(false);

        return data;
    } catch (error) {
        if (!quiet) console.error(`Failed to fetch timetable:`, error);

        // Network/Firebase failure — fall back to any cached copy
        const cached = getCacheEvenExpired(persistKey);
        if (cached) {
            sessionCache.timetables.set(sessionKey, cached);
            if (!quiet) setOfflineMode(true, getCacheAge(persistKey));
            return cached;
        }
        throw error;
    }
}

/* ── aggregates (S3) ─────────────────────────────────────────────────── */

const aggregateKey = (id) => `aggregate_${id}`;
const aggregateSession = new Map(); // id -> { value, at }
const AGGREGATE_SESSION_MS = 2 * 60 * 1000;

/**
 * The last copy of aggregates/{id} stored in this browser, or null.
 * @param {string} id
 * @returns {{ data: object, fromCache: true, cacheAgeMs: number|null } | null}
 */
export function storedAggregate(id) {
    const cached = getCacheEvenExpired(aggregateKey(id));
    if (cached === null || cached === undefined) return null;
    return { data: cached, fromCache: true, cacheAgeMs: getCacheAge(aggregateKey(id)) };
}

/**
 * Read aggregates/{id} with the same offline fallback as timetables: the last
 * copy stays in localStorage, so the changes board and free rooms still open
 * without a connection (with a note how old the data are).
 * @param {string} id - changes_Actual | changes_Next | freeRooms_Actual | freeRooms_Next
 * @param {{ fresh?: boolean, early?: boolean }} [opts] - skip the 2-minute session cache;
 *   early: during the sign-in the saved copy, or no data at all, right away
 *   (the overview tile; it is refreshed after the sign-in)
 * @returns {Promise<{ data: object|null, fromCache: boolean, cacheAgeMs: number|null }>}
 */
export async function fetchAggregate(id, { fresh = false, early = false } = {}) {
    const hit = aggregateSession.get(id);
    if (!fresh && hit && Date.now() - hit.at < AGGREGATE_SESSION_MS) return hit.value;

    const fromCache = () => storedAggregate(id);

    if (!navigator.onLine) {
        const cached = fromCache();
        if (cached) return cached;
    }

    if (signInGate) {
        if (early) return fromCache() || { data: null, fromCache: true, cacheAgeMs: null };
        await signInGate;
    }

    try {
        const data = await fetchAggregateFromFirebase(id);
        const value = { data, fromCache: false, cacheAgeMs: null };
        if (data) setCache(aggregateKey(id), data, TTL.TIMETABLE);
        aggregateSession.set(id, { value, at: Date.now() });
        return value;
    } catch (error) {
        console.warn(`Failed to fetch aggregate ${id}:`, error?.message || error);
        const cached = fromCache();
        if (cached) return cached;
        throw error;
    }
}

/**
 * Follow aggregates/{id} live (Firestore onSnapshot). Without Firestore
 * (SDK blocked, offline boot) it falls back to polling every 5 minutes.
 * A document that does not exist is an answer ({ data: null }); a read that
 * fails with no stored copy (Firestore rules, no SDK, offline) goes to
 * `onError`, so the caller can say so instead of loading forever.
 * @param {string} id
 * @param {(value: { data, fromCache, cacheAgeMs }) => void} onUpdate
 * @param {(error: Error) => void} [onError]
 * @returns {() => void} stop
 */
export function watchAggregate(id, onUpdate, onError) {
    let stopped = false;
    let timer = null;
    const poll = async () => {
        if (stopped) return;
        try {
            onUpdate(await fetchAggregate(id, { fresh: true }));
        } catch (err) {
            if (onError && !stopped) onError(err); // keep the last board, but tell the caller
        }
        if (!stopped) timer = setTimeout(poll, 5 * 60 * 1000);
    };
    let unsubscribe = null;
    try {
        unsubscribe = watchAggregateFromFirebase(id, (data) => {
            if (data) setCache(aggregateKey(id), data, TTL.TIMETABLE);
            const value = { data, fromCache: false, cacheAgeMs: null };
            aggregateSession.set(id, { value, at: Date.now() });
            onUpdate(value);
        }, (err) => {
            console.warn(`Live aggregate ${id} failed, polling instead:`, err?.message || err);
            if (!timer && !stopped) poll();
        });
    } catch {
        poll();
    }
    return () => {
        stopped = true;
        if (unsubscribe) unsubscribe();
        clearTimeout(timer);
    };
}

/**
 * Fetch sunrise/sunset data (kept as-is, not affected by Firebase migration)
 */
export async function fetchSunriseSunset(lat, lng) {
    try {
        // Add timezone parameter to get times in Europe/Prague timezone
        const res = await fetch(`https://api.sunrisesunset.io/json?lat=${lat}&lng=${lng}&timezone=Europe/Prague`);
        const data = await res.json();

        if (data.status !== 'OK') {
            throw new Error('Failed to fetch sunrise/sunset data');
        }

        console.log('Sunrise/Sunset data for Prague:', {
            sunrise: data.results.sunrise,
            sunset: data.results.sunset,
            dawn: data.results.dawn,
            dusk: data.results.dusk
        });

        return {
            sunrise: data.results.sunrise,
            sunset: data.results.sunset,
            dawn: data.results.dawn,
            dusk: data.results.dusk
        };
    } catch (error) {
        console.error('Error fetching sunrise/sunset data:', error);
        return null;
    }
}

/**
 * Clear session cache (useful for forcing refresh)
 */
export function clearSessionCache() {
    sessionCache.definitions = null;
    sessionCache.timetables.clear();
    aggregateSession.clear();
    statusSession = null;
    console.log('Session cache cleared');
}

/* Stav serveru (/api/status) se pamatuje 60 s; souběžné dotazy sdílejí jeden požadavek (B2). */
const STATUS_SESSION_MS = 60 * 1000;
let statusSession = null; // { value, at } nebo { promise } (právě probíhající dotaz)

/**
 * Ask our backend how fresh the timetable data is (contract S4).
 * Unreachable backend → treated as healthy: the offline banner covers that
 * case, and a false outage alarm would only confuse.
 * `lastStatus` is the result of the last prefetch run; 'partial' means a part
 * of the timetables was not refreshed.
 * The answer is kept for 60 s and concurrent callers share one request;
 * `fresh: true` skips the memory (the periodic check in main.js).
 * @param {{ fresh?: boolean }} [opts]
 * @returns {Promise<{ isHealthy: boolean, dataAgeMin: number|null, lastSuccessAt: string|null, lastStatus: string|null }>}
 */
export function fetchBackendStatus({ fresh = false } = {}) {
    if (!fresh && statusSession) {
        if (statusSession.promise) return statusSession.promise;
        if (Date.now() - statusSession.at < STATUS_SESSION_MS) return Promise.resolve(statusSession.value);
    }
    // Vlastní odkaz: odpověď staršího dotazu nesmí přepsat novější
    const mine = {};
    mine.promise = requestBackendStatus().then(({ value, ok }) => {
        if (statusSession !== mine) return value;
        statusSession = ok ? { value, at: Date.now() } : null;
        return value;
    });
    statusSession = mine;
    return mine.promise;
}

/** Jeden dotaz na /api/status; `ok` říká, zda přišla skutečná odpověď (jen ta se pamatuje). */
async function requestBackendStatus() {
    // The start waits for this answer too: a hang counts as "unreachable"
    const controller = typeof AbortController === 'function' ? new AbortController() : null;
    try {
        const request = fetch('/api/status', {
            method: 'GET',
            cache: 'no-store',
            ...(controller ? { signal: controller.signal } : {}),
        }).then(async (response) => ({ response, data: response.ok ? await response.json() : null }));
        const { response, data } = await withTimeout(request, STEP_LIMITS.read);

        if (!response.ok) {
            console.error('⚠️ Failed to fetch backend status');
            return { ok: false, value: { isHealthy: true, dataAgeMin: null, lastSuccessAt: null } };
        }

        return {
            ok: true,
            value: {
                isHealthy: data.isHealthy !== false,
                dataAgeMin: Number.isFinite(data.dataAgeMin) ? data.dataAgeMin : null,
                lastSuccessAt: data.lastSuccessAt || null,
                lastStatus: typeof data.lastStatus === 'string' ? data.lastStatus : null,
            },
        };
    } catch (error) {
        if (controller && isTimeout(error)) controller.abort();
        console.error('⚠️ Backend status check failed:', error.message);
        return { ok: false, value: { isHealthy: true, dataAgeMin: null, lastSuccessAt: null } };
    }
}

/**
 * Check if Bakalari API is available by asking our backend
 * @returns {Promise<boolean>}
 */
export async function checkBakalariStatus() {
    const status = await fetchBackendStatus();
    if (!status.isHealthy) console.warn('⚠️ Bakaláři data are stale');
    return status.isHealthy;
}

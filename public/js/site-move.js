/**
 * Moving the app to another address (pure functions, test/client-site-move.test.js).
 *
 * A browser keeps settings, the sign-in, the push subscription and the
 * installed app per address (DEPLOYMENT.md 3.2). An old address that only
 * passes requests on to the new one serves one file of its own, /moved.json,
 * with the address the app moved to. In this repository the file says null,
 * so nothing happens anywhere else and no address of a deployment is in the
 * code (test/domain.test.js).
 *
 * Old address: the page offers the move and sends the local settings, the
 * favourites and the watched timetables in the fragment of the link
 * (#prenos=…). A fragment never reaches a server and it carries no sign-in:
 * settings move, the identity does not. The new address takes the fragment
 * out of the URL at once and checks every value. A link can come from
 * anybody, so nothing of it becomes a setting until the visitor says so in
 * the guide.
 */

/** The file an old address serves: { "movedTo": "https://new.example" }. */
export const MOVED_URL = '/moved.json';

/** Name of the fragment: #prenos or #prenos=<data>. */
export const FRAGMENT = 'prenos';

/** localStorage keys of this feature. */
export const STORAGE = Object.freeze({
    target: 'moveTarget',        // old address: where the app moved, for a start without a connection
    started: 'moveStartedAt',    // old address: the user went to the new one
    snoozed: 'moveSnoozedAt',    // old address: "Teď ne"
    cleanup: 'movePushCleanup',  // old address: notifications from here still have to be switched off
    arrival: 'moveArrival',      // new address: what came from the old one, until the guide is closed
});

/** After "Teď ne" the sheet stays away this long; the banner keeps showing. */
export const SNOOZE_MS = 8 * 60 * 60 * 1000;

/** Longest fragment written and accepted. */
export const MAX_FRAGMENT_LENGTH = 12000;

// The same limits as the server (routes/validation.js): what passes here is
// accepted there.
const TYPES = new Set(['Class', 'Teacher', 'Room']);
const SCHEDULES = new Set(['Actual', 'Next', 'Permanent']);
const MAX_FAVORITES = 50;
const MAX_WATCHED = 200;
const MAX_ID = 64;
const MAX_NAME = 200;
const MAX_GROUPS = 30;
const MAX_FLAGS = 20;
const MAX_JSON = 4000;

const isObject = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);
const isId = (v) => typeof v === 'string' && v.trim() !== '' && v.length <= MAX_ID;

const oneOf = (...values) => (v) => values.includes(v);
const jsonOf = (check) => (v) => {
    if (v.length > MAX_JSON) return false;
    try { return check(JSON.parse(v)); } catch { return false; }
};

/**
 * Local settings that move: the key in localStorage and what its text may be.
 * The app reads each of them defensively anyway; this keeps a made-up link
 * from storing anything else.
 */
export const LOCAL_SETTINGS = Object.freeze({
    theme: oneOf('light', 'dark', 'system'),
    layoutMode: (v) => /^[a-z][a-z0-9-]{0,39}$/.test(v),
    layoutPreferences: jsonOf(isObject),
    transparency: oneOf('normal', 'reduced'),
    background: oneOf('animated', 'static'),
    selectedType: (v) => TYPES.has(v),
    selectedValue: (v) => isId(v) && !/[\u0000-\u001f]/.test(v),
    hiddenRooms: jsonOf(Array.isArray),
    recentTimetables: jsonOf(Array.isArray),
    myTimetable: jsonOf(isObject),
});

export function sanitizeSettings(raw) {
    const out = {};
    if (!isObject(raw)) return out;
    for (const [key, valid] of Object.entries(LOCAL_SETTINGS)) {
        const value = raw[key];
        if (typeof value === 'string' && valid(value)) out[key] = value;
    }
    // The selected timetable is a pair; half of it would open another one
    if (!('selectedType' in out) || !('selectedValue' in out)) {
        delete out.selectedType;
        delete out.selectedValue;
    }
    return out;
}

export function sanitizeFavorites(raw) {
    const out = [];
    for (const item of Array.isArray(raw) ? raw : []) {
        if (out.length >= MAX_FAVORITES) break;
        if (!isObject(item) || !TYPES.has(item.type) || !isId(item.id)) continue;
        if (out.some((f) => f.type === item.type && f.id === item.id)) continue;
        out.push({ type: item.type, id: item.id });
    }
    return out;
}

/** { name: true|false } with plain names only. */
function sanitizeFlags(raw) {
    const out = {};
    if (!isObject(raw)) return out;
    for (const [key, value] of Object.entries(raw).slice(0, MAX_FLAGS)) {
        if (/^[a-z][a-z_]{0,39}$/.test(key) && typeof value === 'boolean') out[key] = value;
    }
    return out;
}

export function sanitizeWatched(raw) {
    const out = [];
    for (const item of Array.isArray(raw) ? raw : []) {
        if (out.length >= MAX_WATCHED) break;
        if (!isObject(item) || !TYPES.has(item.type) || !isId(item.id) || !SCHEDULES.has(item.scheduleType)) continue;
        if (out.some((w) => w.type === item.type && w.id === item.id && w.scheduleType === item.scheduleType)) continue;
        const entry = { type: item.type, id: item.id, scheduleType: item.scheduleType };
        if (typeof item.name === 'string' && item.name.length <= MAX_NAME) entry.name = item.name;
        entry.groupFilters = (Array.isArray(item.groupFilters) ? item.groupFilters : [])
            .filter((g) => typeof g === 'string' && g.length <= MAX_ID)
            .slice(0, MAX_GROUPS);
        const types = isObject(item.notificationTypes) ? item.notificationTypes : {};
        entry.notificationTypes = { changes: sanitizeFlags(types.changes), reminders: sanitizeFlags(types.reminders) };
        out.push(entry);
    }
    return out;
}

/** A payload with nothing but checked values, or null when it is not one. */
export function sanitizePayload(raw) {
    if (!isObject(raw) || raw.v !== 1) return null;
    const n = isObject(raw.n) ? raw.n : {};
    return {
        v: 1,
        s: sanitizeSettings(raw.s),
        f: sanitizeFavorites(raw.f),
        n: { on: n.on === true, w: sanitizeWatched(n.w) },
    };
}

/**
 * What the old address sends along.
 * @param {{ storage: Storage, favorites?: object[], watched?: object[], notificationsOn?: boolean }} from
 */
export function buildPayload({ storage, favorites = [], watched = [], notificationsOn = false }) {
    const s = {};
    for (const key of Object.keys(LOCAL_SETTINGS)) {
        let value = null;
        try { value = storage.getItem(key); } catch { /* storage blocked */ }
        if (typeof value === 'string') s[key] = value;
    }
    return sanitizePayload({ v: 1, s, f: favorites, n: { on: notificationsOn === true, w: watched } });
}

function toBase64Url(text) {
    let binary = '';
    for (const byte of new TextEncoder().encode(text)) binary += String.fromCharCode(byte);
    return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function fromBase64Url(text) {
    const base64 = text.replace(/-/g, '+').replace(/_/g, '/');
    const binary = atob(base64 + '='.repeat((4 - (base64.length % 4)) % 4));
    return new TextDecoder('utf-8', { fatal: true }).decode(Uint8Array.from(binary, (c) => c.charCodeAt(0)));
}

// Left out one after another when the link would be too long: what is missed least goes first.
const LEAVE_OUT = [
    (p) => { delete p.s.recentTimetables; },
    (p) => { delete p.s.hiddenRooms; },
    (p) => { p.n.w = []; },
    (p) => { p.f = []; },
    (p) => { p.s = {}; },
];

/** The payload as the text of the fragment ('' when even the smallest form does not fit). */
export function encodePayload(payload, maxLength = MAX_FRAGMENT_LENGTH) {
    const copy = JSON.parse(JSON.stringify(payload));
    let text = toBase64Url(JSON.stringify(copy));
    for (const leaveOut of LEAVE_OUT) {
        if (text.length <= maxLength) break;
        leaveOut(copy);
        text = toBase64Url(JSON.stringify(copy));
    }
    return text.length <= maxLength ? text : '';
}

/** The checked payload of a fragment text, or null (never throws). */
export function decodePayload(text) {
    if (typeof text !== 'string' || !text || text.length > MAX_FRAGMENT_LENGTH || !/^[A-Za-z0-9_-]+$/.test(text)) return null;
    try { return sanitizePayload(JSON.parse(fromBase64Url(text))); } catch { return null; }
}

/**
 * The fragment of a visitor coming from the old address.
 * @param {string} hash - location.hash
 * @returns {{ payload: object|null }|null} null: the fragment is something else
 */
export function readArrival(hash) {
    const text = typeof hash === 'string' ? hash.replace(/^#/, '') : '';
    if (text !== FRAGMENT && !text.startsWith(`${FRAGMENT}=`)) return null;
    return { payload: decodePayload(text.slice(FRAGMENT.length + 1)) };
}

/**
 * Where this address moved to: the origin from /moved.json, or null when it
 * names nothing usable or this very address. Only a plain https origin
 * passes, so the file cannot send visitors to a path, an account or a scheme
 * of somebody's choice.
 * @param {unknown} config - parsed /moved.json
 * @param {string} ownOrigin - location.origin
 */
export function movedTarget(config, ownOrigin) {
    const value = isObject(config) ? config.movedTo : null;
    if (typeof value !== 'string') return null;
    let url;
    try { url = new URL(value); } catch { return null; }
    if (url.protocol !== 'https:' || url.username || url.password) return null;
    if (url.pathname !== '/' || url.search || url.hash) return null;
    return url.origin === ownOrigin ? null : url.origin;
}

/** The link the old address sends its visitor to. */
export const moveLink = (target, encoded = '') => `${target}/#${FRAGMENT}${encoded ? `=${encoded}` : ''}`;

/** The address as people say it: without https://. */
export function hostOf(origin) {
    try { return new URL(origin).host; } catch { return ''; }
}

/** Store the settings that came along; returns the keys written. */
export function applySettings(storage, settings) {
    const written = [];
    for (const [key, value] of Object.entries(sanitizeSettings(settings))) {
        try {
            storage.setItem(key, value);
            written.push(key);
        } catch { /* storage blocked: the app starts with its defaults */ }
    }
    return written;
}

/** Favourites of this address first, then the ones that came along; no doubles, the server's limit. */
export function mergeFavorites(current, incoming) {
    return sanitizeFavorites([...(Array.isArray(current) ? current : []), ...(Array.isArray(incoming) ? incoming : [])]);
}

function readTime(storage, key) {
    try {
        const value = Number(storage.getItem(key));
        return Number.isFinite(value) && value > 0 ? value : 0;
    } catch {
        return 0;
    }
}

/**
 * Where the visitor of the old address stands.
 * @returns {{ started: boolean, snoozed: boolean }} started: already went to
 *   the new address from here; snoozed: said "not now" a moment ago
 */
export function oldAddressState(storage, now = Date.now()) {
    const snoozedAt = readTime(storage, STORAGE.snoozed);
    return {
        started: readTime(storage, STORAGE.started) > 0,
        snoozed: snoozedAt > 0 && now - snoozedAt < SNOOZE_MS && now >= snoozedAt,
    };
}

/**
 * Notifications of the old address are switched off when the visitor leaves
 * for the new one, where the same timetables are watched again: otherwise
 * every change would arrive twice. Not for an app on the Home Screen of an
 * iPhone: its settings do not reach the app installed from the new address
 * (the storage of Safari and of each Home Screen app is separate), and its
 * subscription ends when the old icon is removed.
 */
export function disablesPushOnMove({ notificationsOn, platform, standalone }) {
    return notificationsOn === true && !(platform === 'ios' && standalone === true);
}

/** Do the settings travel in the link? Not out of a Home Screen app on an iPhone (see above). */
export function settingsTravel({ platform, standalone }) {
    return !(platform === 'ios' && standalone === true);
}

/** The stored record of an arrival, with its payload checked again; null when there is none. */
export function readArrivalRecord(storage) {
    let record = null;
    try { record = JSON.parse(storage.getItem(STORAGE.arrival) || 'null'); } catch { return null; }
    if (!isObject(record)) return null;
    return {
        at: Number.isFinite(record.at) ? record.at : 0,
        payload: sanitizePayload(record.payload),
        known: record.known === true,
        settingsApplied: record.settingsApplied === true,
        synced: record.synced === true,
    };
}

export function writeArrivalRecord(storage, record) {
    try {
        if (record) storage.setItem(STORAGE.arrival, JSON.stringify(record));
        else storage.removeItem(STORAGE.arrival);
    } catch { /* storage blocked: the guide shows for this visit only */ }
}

/**
 * First thing on the new address: take the fragment out of the URL (also out
 * of the history entry) and remember what came. Nothing is stored as a
 * setting here. Whoever sends a link decides what is in it, so the visitor
 * takes the settings over in the guide, with one tap (applySettings).
 * @param {{ location: Location, history: History, storage: Storage, now?: number }} env
 * @returns {object|null} the record, null when nobody arrived; known: this
 *   browser has used the address before (it has settings of its own)
 */
export function takeArrival({ location, history, storage, now = Date.now() }) {
    const arrival = readArrival(location.hash);
    if (!arrival) return null;
    try { history.replaceState(history.state, '', location.pathname + location.search); } catch { /* still handled below */ }

    let known = false;
    try { known = storage.getItem('userId') !== null; } catch { /* storage blocked */ }
    const record = { at: now, payload: arrival.payload, known, settingsApplied: false, synced: false };
    writeArrivalRecord(storage, record);
    return record;
}

/** Is there anything of the payload this address does not have yet? */
export function hasSettingsToTake(record) {
    const p = record && record.payload;
    if (!p || record.settingsApplied) return false;
    return Object.keys(p.s).length > 0 || p.f.length > 0 || p.n.w.length > 0;
}

/**
 * What a payload would bring, for the guide to say before the visitor takes it.
 * @returns {{ selected: {type: string, id: string}|null, appearance: boolean, favorites: number, watched: number }}
 *   watched: timetables, not entries (one timetable is watched in two weeks)
 */
export function payloadSummary(payload) {
    const s = (payload && payload.s) || {};
    const watched = new Set(((payload && payload.n.w) || []).map((w) => `${w.type}:${w.id}`));
    return {
        selected: s.selectedType && s.selectedValue ? { type: s.selectedType, id: s.selectedValue } : null,
        appearance: ['theme', 'layoutMode', 'layoutPreferences', 'transparency', 'background'].some((key) => key in s),
        favorites: payload ? payload.f.length : 0,
        watched: watched.size,
    };
}

/**
 * Steps of the guide on the new address.
 * @param {{ platform: 'ios'|'android'|'desktop', standalone: boolean, canPrompt: boolean,
 *           wantsPush: boolean, delivery: string, toTake?: boolean, known?: boolean }} ctx
 *   canPrompt: the browser offered an install prompt (beforeinstallprompt);
 *   wantsPush: notifications were on at the old address;
 *   delivery: deliveryStatus() of this browser;
 *   toTake: settings came along and wait for the visitor's word (hasSettingsToTake);
 *   known: this browser has settings of its own here
 * @returns {{ id: 'take'|'install'|'push'|'old', kind: string }[]}
 */
export function arrivalSteps({ platform, standalone, canPrompt, wantsPush, delivery, toTake = false, known = false }) {
    const steps = [];
    if (toTake) steps.push({ id: 'take', kind: known ? 'known' : 'fresh' });
    if (!standalone) steps.push({ id: 'install', kind: canPrompt ? 'prompt' : platform });
    // Notifications come after the watched timetables: before, their panel would open empty
    if (!toTake && wantsPush && delivery !== 'on' && delivery !== 'unsupported') {
        steps.push({ id: 'push', kind: delivery === 'ios-install' ? 'after-install' : 'button' });
    }
    steps.push({ id: 'old', kind: platform });
    return steps;
}

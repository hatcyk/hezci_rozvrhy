// Moving to another address (public/js/site-move.js): what an old address
// sends along, what the new one accepts, and the rules around it.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const load = () => import('../public/js/site-move.js');
const PUBLIC = path.join(__dirname, '..', 'public');

/** localStorage stand-in. */
function memory(initial = {}) {
    const map = new Map(Object.entries(initial));
    return {
        getItem: (k) => (map.has(k) ? map.get(k) : null),
        setItem: (k, v) => { map.set(k, String(v)); },
        removeItem: (k) => { map.delete(k); },
        dump: () => Object.fromEntries(map),
    };
}

const WATCHED = [{
    type: 'Class', id: 'C2A', name: '2.A', scheduleType: 'Actual', groupFilters: ['1. sk'],
    notificationTypes: {
        changes: { lesson_removed: true, substitution: true, room_change: false },
        reminders: { next_lesson_room: true },
    },
}];

const OLD_STORAGE = {
    theme: 'light',
    layoutMode: 'week-view',
    layoutPreferences: '{"card-view":{"cardIndex":2}}',
    transparency: 'reduced',
    background: 'static',
    selectedType: 'Teacher',
    selectedValue: 'UZYT2',
    hiddenRooms: '["105","Tv"]',
    recentTimetables: '[{"type":"Class","id":"C2A"}]',
    myTimetable: '{"id":"C2A","groups":["1. sk"]}',
    // never sent: the identity and the app's own bookkeeping
    userId: 'anon-11111111-2222-4333-8444-555555555555',
    DEBUG_MODE: 'true',
    definitions: '{"classes":[]}',
};

test('movedTarget: only a plain https origin other than this address', async () => {
    const { movedTarget } = await load();
    const own = 'https://stara.example';
    assert.equal(movedTarget({ movedTo: 'https://nova.example' }, own), 'https://nova.example');
    assert.equal(movedTarget({ movedTo: 'https://nova.example/' }, own), 'https://nova.example');
    assert.equal(movedTarget({ movedTo: 'https://nova.example:8443' }, own), 'https://nova.example:8443');
    // this very address, nothing, or the file of this repository
    assert.equal(movedTarget({ movedTo: own }, own), null);
    assert.equal(movedTarget({ movedTo: null }, own), null);
    assert.equal(movedTarget({}, own), null);
    for (const config of [null, undefined, 'https://nova.example', ['https://nova.example'], 7]) {
        assert.equal(movedTarget(config, own), null);
    }
    // nothing but an origin: no path, query, fragment, account or other scheme
    for (const movedTo of [
        'http://nova.example', 'https://nova.example/kam', 'https://nova.example/?a=1', 'https://nova.example/#x',
        'https://uzivatel:heslo@nova.example', 'javascript:alert(1)', 'data:text/html,x', '//nova.example', 'nova.example', '', 5,
    ]) {
        assert.equal(movedTarget({ movedTo }, own), null, String(movedTo));
    }
});

test('the file of this repository names no address (the notice is off everywhere but behind a proxy)', async () => {
    const { movedTarget, MOVED_URL } = await load();
    const config = JSON.parse(fs.readFileSync(path.join(PUBLIC, MOVED_URL), 'utf8'));
    assert.deepEqual(config, { movedTo: null });
    assert.equal(movedTarget(config, 'https://kdekoli.example'), null);
});

test('buildPayload: the settings, favourites and watched timetables; never the identity', async () => {
    const { buildPayload, LOCAL_SETTINGS } = await load();
    const payload = buildPayload({
        storage: memory(OLD_STORAGE),
        favorites: [{ type: 'Class', id: 'C2A' }, { type: 'Room', id: '105' }],
        watched: WATCHED,
        notificationsOn: true,
    });
    assert.equal(payload.v, 1);
    assert.deepEqual(Object.keys(payload.s).sort(), Object.keys(LOCAL_SETTINGS).sort());
    assert.equal(payload.s.selectedValue, 'UZYT2');
    assert.deepEqual(payload.f, [{ type: 'Class', id: 'C2A' }, { type: 'Room', id: '105' }]);
    assert.deepEqual(payload.n, { on: true, w: WATCHED });
    const text = JSON.stringify(payload);
    assert.doesNotMatch(text, /anon-|userId|DEBUG_MODE|definitions/);
});

test('encode and decode: the same payload comes out, Czech names included', async () => {
    const { buildPayload, encodePayload, decodePayload } = await load();
    const watched = [{ ...WATCHED[0], name: 'Ukázková Žaneta, Ing. – 2.A' }];
    const payload = buildPayload({ storage: memory(OLD_STORAGE), favorites: [{ type: 'Teacher', id: 'UZYT2' }], watched, notificationsOn: true });
    const text = encodePayload(payload);
    assert.match(text, /^[A-Za-z0-9_-]+$/, 'safe in a fragment without escaping');
    assert.deepEqual(decodePayload(text), payload);
});

test('decodePayload: anything that is not a payload gives null and never throws', async () => {
    const { decodePayload, encodePayload, MAX_FRAGMENT_LENGTH } = await load();
    const b64 = (value) => Buffer.from(typeof value === 'string' ? value : JSON.stringify(value)).toString('base64url');
    for (const text of [undefined, null, 5, '', 'not base64!', '%%%', b64('{'), b64('[]'), b64('null'), b64({ v: 2 }), b64({}), 'a'.repeat(MAX_FRAGMENT_LENGTH + 1)]) {
        assert.equal(decodePayload(text), null, String(text).slice(0, 30));
    }
    // invalid UTF-8 is refused, not replaced
    assert.equal(decodePayload(Buffer.from([0x7b, 0xff, 0xfe, 0x7d]).toString('base64url')), null);
    assert.deepEqual(decodePayload(encodePayload({ v: 1, s: {}, f: [], n: { on: false, w: [] } })), { v: 1, s: {}, f: [], n: { on: false, w: [] } });
});

test('a made-up link stores nothing but checked values', async () => {
    const { sanitizePayload } = await load();
    const payload = sanitizePayload({
        v: 1,
        extra: 'ignored',
        s: {
            theme: 'pink',                              // not a theme
            layoutMode: '<img src=x onerror=alert(1)>', // not a layout name
            layoutPreferences: '[1,2]',                 // JSON, but not an object
            transparency: 'reduced',
            background: 'animated; x',
            selectedType: 'Class',                      // half of a pair
            hiddenRooms: `[${'"x",'.repeat(2000)}"x"]`, // too long
            recentTimetables: '{oops',
            myTimetable: '{"id":"C2A"}',
            userId: 'anon-attacker',                    // not a setting that moves
            definitions: '{}',
            __proto__: { polluted: true },
        },
        f: [
            { type: 'Class', id: 'C2A' }, { type: 'Class', id: 'C2A' },
            { type: 'Admin', id: 'x' }, { type: 'Class', id: '' }, { type: 'Class', id: 'x'.repeat(65) },
            'Class:C2A', null, { type: 'Room', id: '105', evil: '<script>' },
        ],
        n: {
            on: 'yes',
            w: [
                { type: 'Class', id: 'C2A', scheduleType: 'Actual', name: 5, groupFilters: ['1. sk', 7, 'x'.repeat(65)],
                    notificationTypes: JSON.parse('{"changes":{"substitution":true,"bad key":true,"room_change":"yes","__proto__":true,"_x":true},"reminders":"no","other":{"a":true}}'), token: 'device-token' },
                { type: 'Class', id: 'C2A', scheduleType: 'Actual' },
                { type: 'Class', id: 'C2A', scheduleType: 'Someday' },
                { type: 'Room', id: '105', scheduleType: 'Next' },
            ],
        },
    });
    assert.deepEqual(payload.s, { transparency: 'reduced', myTimetable: '{"id":"C2A"}' });
    assert.deepEqual(payload.f, [{ type: 'Class', id: 'C2A' }, { type: 'Room', id: '105' }]);
    assert.equal(payload.n.on, false, 'only true switches anything on');
    assert.deepEqual(payload.n.w, [
        { type: 'Class', id: 'C2A', scheduleType: 'Actual', groupFilters: ['1. sk'], notificationTypes: { changes: { substitution: true }, reminders: {} } },
        { type: 'Room', id: '105', scheduleType: 'Next', groupFilters: [], notificationTypes: { changes: {}, reminders: {} } },
    ]);
    assert.equal({}.polluted, undefined);
    assert.equal(sanitizePayload({ v: 1 }).f.length, 0);
    assert.equal(sanitizePayload({ s: {} }), null, 'no version, no payload');
});

test('what passes here passes the validation of the server', async () => {
    const { sanitizePayload } = await load();
    const { validateFavorites, validateWatchedTimetables, MAX_FAVORITES, MAX_WATCHED } = require('../routes/validation');
    const many = (n, make) => Array.from({ length: n }, (_, i) => make(i));
    const payload = sanitizePayload({
        v: 1,
        f: many(80, (i) => ({ type: 'Class', id: `C${i}` })),
        n: { on: true, w: many(260, (i) => ({ ...WATCHED[0], id: `C${i}` })) },
    });
    assert.equal(payload.f.length, MAX_FAVORITES);
    assert.equal(payload.n.w.length, MAX_WATCHED);
    assert.equal(validateFavorites(payload.f), null);
    assert.equal(validateWatchedTimetables(payload.n.w), null);
});

test('encodePayload: a link that would be too long leaves out what is missed least', async () => {
    const { buildPayload, encodePayload, decodePayload } = await load();
    const payload = buildPayload({
        storage: memory({ ...OLD_STORAGE, recentTimetables: JSON.stringify(Array.from({ length: 60 }, (_, i) => ({ type: 'Class', id: `TRIDA-${i}` }))) }),
        favorites: Array.from({ length: 50 }, (_, i) => ({ type: 'Class', id: `OBLIBENA-${i}` })),
        watched: Array.from({ length: 12 }, (_, i) => ({ ...WATCHED[0], id: `SLEDOVANA-${i}` })),
        notificationsOn: true,
    });
    const full = decodePayload(encodePayload(payload));
    assert.deepEqual(full, payload, 'six watched timetables in both weeks and fifty favourites fit as a whole');

    const limit = encodePayload(payload).length - 1;
    const first = decodePayload(encodePayload(payload, limit));
    assert.equal(first.s.recentTimetables, undefined, 'recent searches go first');
    assert.equal(first.s.selectedValue, 'UZYT2');
    assert.equal(first.f.length, 50);

    const small = decodePayload(encodePayload(payload, 4000));
    assert.equal(small.n.w.length, 0);
    assert.equal(small.n.on, true, 'that notifications were on is still told');
    assert.equal(small.f.length, 50);
    assert.equal(small.s.theme, 'light');

    assert.equal(encodePayload(payload, 10), '', 'nothing fits: the link goes without data');
    assert.equal(payload.s.recentTimetables.length > 0, true, 'the payload itself is not changed');
});

test('readArrival: #prenos with or without data, nothing else', async () => {
    const { readArrival, encodePayload, moveLink, FRAGMENT } = await load();
    const payload = { v: 1, s: { theme: 'light' }, f: [], n: { on: false, w: [] } };
    const link = moveLink('https://nova.example', encodePayload(payload));
    assert.equal(link.startsWith(`https://nova.example/#${FRAGMENT}=`), true);
    assert.deepEqual(readArrival(new URL(link).hash), { payload });
    assert.equal(moveLink('https://nova.example'), 'https://nova.example/#prenos');
    assert.deepEqual(readArrival('#prenos'), { payload: null });
    assert.deepEqual(readArrival('#prenos='), { payload: null });
    assert.deepEqual(readArrival('#prenos=poškozeno'), { payload: null }, 'the visitor still arrived');
    for (const hash of ['', '#', '#presun', '#prenosy', '#x=prenos', undefined, null]) assert.equal(readArrival(hash), null, String(hash));
});

function arrive(hash, stored = {}) {
    const location = { hash, pathname: '/', search: '?view=changes' };
    const replaced = [];
    const history = { state: { screen: 'overview' }, replaceState: (state, title, url) => { replaced.push({ state, url }); location.hash = ''; } };
    const storage = memory(stored);
    return { location, history, storage, replaced };
}

test('takeArrival: the fragment leaves the URL and nothing of it is stored as a setting', async () => {
    const { takeArrival, readArrivalRecord, hasSettingsToTake, buildPayload, encodePayload, STORAGE } = await load();
    const payload = buildPayload({ storage: memory(OLD_STORAGE), favorites: [{ type: 'Class', id: 'C2A' }], watched: WATCHED, notificationsOn: true });
    const env = arrive(`#prenos=${encodePayload(payload)}`);
    const record = takeArrival({ ...env, now: 1234 });

    assert.deepEqual(env.replaced, [{ state: { screen: 'overview' }, url: '/?view=changes' }], 'the rest of the URL and the history state stay');
    // a link can come from anybody: a browser new to the address waits for the visitor's word too
    assert.deepEqual(Object.keys(env.storage.dump()), [STORAGE.arrival]);
    assert.deepEqual(record, { at: 1234, payload, known: false, settingsApplied: false, synced: false });
    assert.deepEqual(readArrivalRecord(env.storage), record);
    assert.equal(hasSettingsToTake(record), true, 'the guide offers them');
});

test('takeArrival: a browser that already uses the address is marked as known and keeps its settings', async () => {
    const { takeArrival, hasSettingsToTake, buildPayload, encodePayload } = await load();
    const payload = buildPayload({ storage: memory(OLD_STORAGE), favorites: [], watched: [], notificationsOn: false });
    const env = arrive(`#prenos=${encodePayload(payload)}`, { userId: 'anon-here', theme: 'dark', selectedType: 'Class', selectedValue: 'ZL' });
    const record = takeArrival(env);
    assert.equal(record.known, true);
    assert.equal(record.settingsApplied, false);
    assert.equal(env.storage.getItem('theme'), 'dark');
    assert.equal(env.storage.getItem('selectedValue'), 'ZL');
    assert.equal(env.replaced.length, 1, 'the fragment is removed all the same');
    assert.equal(hasSettingsToTake(record), true);
});

test('takeArrival: no fragment, another fragment, a damaged one', async () => {
    const { takeArrival, hasSettingsToTake, readArrivalRecord } = await load();
    for (const hash of ['', '#presun', '#jine']) {
        const env = arrive(hash);
        assert.equal(takeArrival(env), null);
        assert.equal(env.replaced.length, 0, 'a URL that is not ours is left alone');
        assert.equal(readArrivalRecord(env.storage), null);
    }
    const env = arrive('#prenos=%%%');
    const record = takeArrival(env);
    assert.deepEqual({ payload: record.payload, settingsApplied: record.settingsApplied }, { payload: null, settingsApplied: false });
    assert.equal(hasSettingsToTake(record), false);
    assert.deepEqual(Object.keys(env.storage.dump()), ['moveArrival'], 'nothing but the note that somebody arrived');
});

test('the visitor\'s word: applySettings stores the checked settings, the record says so', async () => {
    const { takeArrival, applySettings, readArrivalRecord, writeArrivalRecord, hasSettingsToTake, buildPayload, encodePayload } = await load();
    const payload = buildPayload({ storage: memory(OLD_STORAGE), favorites: [{ type: 'Class', id: 'C2A' }], watched: WATCHED, notificationsOn: true });
    const env = arrive(`#prenos=${encodePayload(payload)}`);
    const record = takeArrival(env);
    // what "Převzít nastavení" does (site-move-view.js takeSettings)
    applySettings(env.storage, record.payload.s);
    writeArrivalRecord(env.storage, { ...record, settingsApplied: true, synced: false });

    const stored = env.storage.dump();
    assert.equal(stored.theme, 'light');
    assert.equal(stored.selectedType, 'Teacher');
    assert.equal(stored.selectedValue, 'UZYT2');
    assert.equal(stored.myTimetable, OLD_STORAGE.myTimetable);
    assert.equal(stored.userId, undefined, 'the identity of the old address does not move');
    const after = readArrivalRecord(env.storage);
    assert.equal(after.settingsApplied, true);
    assert.equal(hasSettingsToTake(after), false);
});

test('takeArrival works with storage that throws and with a history that refuses', async () => {
    const { takeArrival, encodePayload } = await load();
    const text = encodePayload({ v: 1, s: { theme: 'light' }, f: [], n: { on: false, w: [] } });
    const storage = { getItem() { throw new Error('blocked'); }, setItem() { throw new Error('blocked'); }, removeItem() { throw new Error('blocked'); } };
    const history = { state: null, replaceState() { throw new Error('SecurityError'); } };
    const record = takeArrival({ location: { hash: `#prenos=${text}`, pathname: '/', search: '' }, history, storage });
    assert.equal(record.payload.s.theme, 'light');
});

test('readArrivalRecord checks the stored payload again', async () => {
    const { readArrivalRecord, writeArrivalRecord, STORAGE } = await load();
    const storage = memory({ [STORAGE.arrival]: JSON.stringify({ at: 5, settingsApplied: true, synced: 'yes', payload: { v: 1, s: { theme: 'pink', userId: 'x' }, f: [{ type: 'Class', id: 'C2A' }] } }) });
    assert.deepEqual(readArrivalRecord(storage), { at: 5, payload: { v: 1, s: {}, f: [{ type: 'Class', id: 'C2A' }], n: { on: false, w: [] } }, known: false, settingsApplied: true, synced: false });
    for (const raw of ['{', '[]', 'null', '"x"']) assert.equal(readArrivalRecord(memory({ [STORAGE.arrival]: raw })), null);
    writeArrivalRecord(storage, null);
    assert.equal(readArrivalRecord(storage), null);
});

test('applySettings and mergeFavorites', async () => {
    const { applySettings, mergeFavorites } = await load();
    const storage = memory({ theme: 'dark', userId: 'anon-here' });
    assert.deepEqual(applySettings(storage, { theme: 'light', layoutMode: 'day', userId: 'anon-other', selectedType: 'Class' }).sort(), ['layoutMode', 'theme']);
    assert.deepEqual(storage.dump(), { theme: 'light', userId: 'anon-here', layoutMode: 'day' });

    const here = [{ type: 'Class', id: 'ZL' }];
    assert.deepEqual(mergeFavorites(here, [{ type: 'Class', id: 'C2A' }, { type: 'Class', id: 'ZL' }]), [{ type: 'Class', id: 'ZL' }, { type: 'Class', id: 'C2A' }]);
    assert.deepEqual(mergeFavorites(here, []), here);
    assert.deepEqual(mergeFavorites(null, undefined), []);
    const full = Array.from({ length: 50 }, (_, i) => ({ type: 'Class', id: `C${i}` }));
    assert.deepEqual(mergeFavorites(full, [{ type: 'Room', id: '105' }]), full, 'the list of this address is never pushed out');
});

test('oldAddressState: started for good, snoozed for eight hours', async () => {
    const { oldAddressState, STORAGE, SNOOZE_MS } = await load();
    const now = 1_800_000_000_000;
    assert.deepEqual(oldAddressState(memory(), now), { started: false, snoozed: false });
    assert.deepEqual(oldAddressState(memory({ [STORAGE.started]: String(now - 9e9) }), now), { started: true, snoozed: false });
    assert.equal(oldAddressState(memory({ [STORAGE.snoozed]: String(now - 1000) }), now).snoozed, true);
    assert.equal(oldAddressState(memory({ [STORAGE.snoozed]: String(now - SNOOZE_MS + 1) }), now).snoozed, true);
    assert.equal(oldAddressState(memory({ [STORAGE.snoozed]: String(now - SNOOZE_MS) }), now).snoozed, false);
    // a clock set back, or text that is no time: the sheet shows
    assert.equal(oldAddressState(memory({ [STORAGE.snoozed]: String(now + 60_000) }), now).snoozed, false);
    for (const junk of ['abc', '-5', '', 'NaN', 'Infinity']) {
        assert.deepEqual(oldAddressState(memory({ [STORAGE.snoozed]: junk, [STORAGE.started]: junk }), now), { started: false, snoozed: false }, junk);
    }
});

test('notifications of the old address: off on the way out, except for an iPhone app on the Home Screen', async () => {
    const { disablesPushOnMove, settingsTravel } = await load();
    assert.equal(disablesPushOnMove({ notificationsOn: true, platform: 'android', standalone: true }), true);
    assert.equal(disablesPushOnMove({ notificationsOn: true, platform: 'desktop', standalone: false }), true);
    assert.equal(disablesPushOnMove({ notificationsOn: true, platform: 'ios', standalone: true }), false);
    assert.equal(disablesPushOnMove({ notificationsOn: false, platform: 'android', standalone: true }), false);
    assert.equal(disablesPushOnMove({ notificationsOn: undefined, platform: 'desktop', standalone: false }), false);
    // the same line decides what the link carries
    assert.equal(settingsTravel({ platform: 'ios', standalone: true }), false);
    assert.equal(settingsTravel({ platform: 'ios', standalone: false }), true);
    assert.equal(settingsTravel({ platform: 'android', standalone: true }), true);
});

test('arrivalSteps: what is left to do on the new address', async () => {
    const { arrivalSteps } = await load();
    const ids = (ctx) => arrivalSteps({ platform: 'android', standalone: false, canPrompt: false, wantsPush: false, delivery: 'off', ...ctx })
        .map((s) => `${s.id}:${s.kind}`);
    assert.deepEqual(ids({}), ['install:android', 'old:android']);
    assert.deepEqual(ids({ canPrompt: true }), ['install:prompt', 'old:android']);
    assert.deepEqual(ids({ standalone: true }), ['old:android'], 'installed already');
    assert.deepEqual(ids({ wantsPush: true }), ['install:android', 'push:button', 'old:android']);
    assert.deepEqual(ids({ wantsPush: true, delivery: 'on' }), ['install:android', 'old:android'], 'on already');
    assert.deepEqual(ids({ wantsPush: true, delivery: 'blocked' }), ['install:android', 'push:button', 'old:android'], 'the panel says how to unblock');
    assert.deepEqual(ids({ wantsPush: true, delivery: 'unsupported' }), ['install:android', 'old:android']);
    assert.deepEqual(ids({ platform: 'ios', wantsPush: true, delivery: 'ios-install' }), ['install:ios', 'push:after-install', 'old:ios']);
    assert.deepEqual(ids({ platform: 'ios', standalone: true, wantsPush: true, delivery: 'off' }), ['push:button', 'old:ios']);
    assert.deepEqual(ids({ platform: 'desktop' }), ['install:desktop', 'old:desktop']);
    // settings wait for the visitor's word: that comes first, notifications only after it
    assert.deepEqual(ids({ toTake: true, wantsPush: true }), ['take:fresh', 'install:android', 'old:android']);
    assert.deepEqual(ids({ toTake: true, known: true, canPrompt: true }), ['take:known', 'install:prompt', 'old:android']);
    assert.deepEqual(ids({ toTake: false, known: true, wantsPush: true }), ['install:android', 'push:button', 'old:android']);
});

test('payloadSummary: what the link would bring', async () => {
    const { payloadSummary, buildPayload } = await load();
    const payload = buildPayload({ storage: memory(OLD_STORAGE), favorites: [{ type: 'Class', id: 'C2A' }, { type: 'Room', id: '105' }],
        watched: [WATCHED[0], { ...WATCHED[0], scheduleType: 'Next' }, { ...WATCHED[0], type: 'Teacher', id: 'UZYT2' }], notificationsOn: true });
    assert.deepEqual(payloadSummary(payload), { selected: { type: 'Teacher', id: 'UZYT2' }, appearance: true, favorites: 2, watched: 2 });
    assert.deepEqual(payloadSummary({ v: 1, s: { hiddenRooms: '[]' }, f: [], n: { on: false, w: [] } }), { selected: null, appearance: false, favorites: 0, watched: 0 });
    assert.deepEqual(payloadSummary(null), { selected: null, appearance: false, favorites: 0, watched: 0 });
});

// ---- the service worker's side -------------------------------------------------

const SW_CODE = fs.readFileSync(path.join(PUBLIC, 'firebase-messaging-sw.js'), 'utf8');
const WEEK = 7 * 24 * 60 * 60 * 1000;

/** The worker in a sandbox, as in test/client-sw.test.js, with a cache, a clock and /moved.json. */
function loadSW({ moved = { movedTo: 'https://nova.example' }, visible = false, fetchFails = false, now = () => 1_800_000_000_000, apple = false } = {}) {
    const listeners = {};
    const shown = [];
    const asked = [];
    const store = new Map();
    let background = null;
    const clients = {
        matchAll: async () => (visible ? [{ visibilityState: 'visible', url: 'https://stara.example/' }] : [{ visibilityState: 'hidden', url: 'https://stara.example/' }]),
        claim: async () => {},
        opened: [],
        openWindow: async (url) => { clients.opened.push(url); },
    };
    const self = {
        addEventListener: (type, fn) => (listeners[type] ||= []).push(fn),
        location: { origin: 'https://stara.example' },
        registration: {
            showNotification: async (title, options) => { shown.push({ title, options }); },
            pushManager: { getSubscription: async () => (apple ? { endpoint: 'https://web.push.apple.com/x' } : null) },
        },
        skipWaiting: async () => {},
        clients,
    };
    class FakeDate extends Date { static now() { return now(); } }
    const sandbox = {
        self, clients, URL, URLSearchParams, Promise, Request: class {}, Response, AbortController, setTimeout, clearTimeout,
        Date: FakeDate,
        importScripts() {},
        console: { log() {}, warn() {}, error() {} },
        caches: {
            keys: async () => [],
            open: async (name) => ({
                match: async (key) => (store.has(`${name}|${key}`) ? new Response(store.get(`${name}|${key}`)) : undefined),
                put: async (key, response) => { store.set(`${name}|${key}`, await response.text()); },
            }),
        },
        fetch: async (url, options) => {
            asked.push({ url, options });
            if (fetchFails) throw new TypeError('Failed to fetch');
            if (moved === 404) return new Response('Not found', { status: 404 });
            return new Response(typeof moved === 'string' ? moved : JSON.stringify(moved), { status: 200 });
        },
        firebase: { initializeApp() {}, messaging: () => ({ onBackgroundMessage(fn) { background = fn; } }) },
    };
    vm.createContext(sandbox);
    vm.runInContext(SW_CODE, sandbox);
    const push = async (data = { type: 'timetable_change', timetableType: 'Class', timetableId: 'C2A', title: 'Změna' }) => {
        const event = { data: { json: () => ({ data }) }, waitUntil(p) { this.promise = p; } };
        for (const fn of listeners.push || []) fn(event);
        await event.promise;
        if (!apple) await background({ data });
    };
    return { sandbox, listeners, shown, asked, store, clients, push };
}

const notices = (sw) => sw.shown.filter((n) => n.options.tag === 'site_move');

test('worker: a push at an address that moved brings the notice of the move along, once a week', async () => {
    let now = 1_800_000_000_000;
    const sw = loadSW({ now: () => now });
    await sw.push();
    assert.equal(sw.shown.length, 2, 'the change itself and the notice');
    const [notice] = notices(sw);
    assert.equal(notice.title, 'Lepší Rozvrh má novou adresu');
    assert.match(notice.options.body, /nova\.example/);
    assert.doesNotMatch(notice.options.body, /https:\/\//, 'the address as people say it');
    assert.equal(notice.options.data.type, 'site_move');
    assert.equal(sw.asked[0].url, '/moved.json');
    assert.equal(sw.asked[0].options.cache, 'no-store');

    await sw.push();
    now += WEEK - 1000;
    await sw.push();
    assert.equal(notices(sw).length, 1, 'not again within a week');
    assert.equal(sw.asked.length, 1, 'and without asking the server');
    now += 2000;
    await sw.push();
    assert.equal(notices(sw).length, 2, 'a week later once more');
});

test('worker: no notice where the address did not move, and none in the way of a push', async () => {
    for (const options of [
        { moved: { movedTo: null } },                          // the file of this repository
        { moved: { movedTo: 'https://stara.example' } },       // this very address
        { moved: { movedTo: 'http://nova.example' } },
        { moved: { movedTo: 'https://nova.example/kam' } },
        { moved: 404 },
        { moved: '<html>captive portal</html>' },
        { fetchFails: true },
    ]) {
        const sw = loadSW(options);
        await sw.push();
        assert.equal(notices(sw).length, 0, JSON.stringify(options));
        assert.equal(sw.shown.length, 1, 'the change is still shown');
        assert.equal(sw.store.size, 0, 'nothing shown, nothing remembered: the next push asks again');
    }
});

test('worker: a visible app shows the banner itself; on Apple\'s push service the notice follows the push', async () => {
    const visible = loadSW({ visible: true });
    await visible.push();
    assert.equal(notices(visible).length, 0);
    assert.equal(visible.asked.length, 0);

    const apple = loadSW({ apple: true });
    await apple.push();
    assert.deepEqual(apple.shown.map((n) => n.options.tag), ['change_Class_C2A_Actual', 'site_move'], 'the change first');
});

test('worker: a click on the notice opens the app with the sheet; /moved.json is never served from a cache', async () => {
    const sw = loadSW();
    assert.equal(sw.sandbox.deepLinkPathFromData({ type: 'site_move' }), '/#presun');
    const event = { notification: { close() {}, data: { type: 'site_move' } }, waitUntil(p) { this.promise = p; } };
    sw.sandbox.clients.matchAll = async () => [];
    for (const fn of sw.listeners.notificationclick) fn(event);
    await event.promise;
    assert.deepEqual(sw.clients.opened, ['/#presun']);

    let answered = false;
    const fetchEvent = { request: { method: 'GET', url: 'https://stara.example/moved.json', mode: 'cors' }, respondWith() { answered = true; }, waitUntil() {} };
    for (const fn of sw.listeners.fetch) fn(fetchEvent);
    assert.equal(answered, false, 'left to the network');
});

test('worker and page read /moved.json by the same rule', async () => {
    const { movedTarget } = await load();
    const sw = loadSW();
    const own = 'https://stara.example';
    for (const movedTo of ['https://nova.example', 'https://nova.example/', own, 'http://nova.example', 'https://nova.example/x', 'https://a:b@nova.example', null, 7, 'x']) {
        assert.equal(sw.sandbox.movedTarget({ movedTo }, own), movedTarget({ movedTo }, own), String(movedTo));
    }
    assert.equal(sw.sandbox.movedTarget(null, own), null);
    assert.equal(sw.sandbox.movedTarget(['https://nova.example'], own), null);
});

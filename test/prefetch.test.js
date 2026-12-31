// prefetchAllData() proti atrapám: Bakaláři = podstrčené axios.get/post, Firestore = paměťová atrapa.
// Žádná síť, žádné skutečné přihlašovací údaje (jen syntetické hodnoty v process.env tohoto procesu).
const test = require('node:test');
const assert = require('node:assert/strict');
const axios = require('axios');

delete process.env.PREFETCH_CONCURRENCY; // test the built-in default
delete process.env.VERCEL;
delete process.env.BAKALARI_USER_AGENT;
process.env.BAKALARI_USERNAME = 'syntheticky-uzivatel';
process.env.BAKALARI_PASSWORD = 'syntheticke-heslo';

const prefetch = require('../backend/prefetch');
const { prefetchAllData, assessLoginResponse, parseSetCookies, classifyError, requestConfig, DEFAULT_CONCURRENCY, CONCURRENT_REQUESTS } = prefetch;
const { parseTimetablePage, addRemovedLessonsFromPermanent } = require('../backend/bakalari-parser');
const { createChangeSummary } = require('../backend/change-detector');
const { filterChangesByPreferences } = require('../backend/fcm');

// Monday of week 46/2026, 6:00 Prague time
const NOW = new Date('2026-11-09T05:00:00Z');
const W45 = '2026-11-02';
const W46 = '2026-11-09';
const W47 = '2026-11-16';

// ─── atrapa Firestore ───────────────────────────────────────────────────────

function fakeFirestore(initial = {}) {
    const store = new Map(Object.entries(initial).map(([path, data]) => [path, structuredClone(data)]));
    const writes = [];
    const snap = (path) => ({
        id: path.split('/')[1],
        exists: store.has(path),
        data: () => structuredClone(store.get(path)),
    });
    const ref = (collection, id) => ({
        id,
        path: `${collection}/${id}`,
        async set(data) {
            assert.ok(!JSON.stringify(data, (k, v) => (v === undefined ? '__undefined__' : v)).includes('__undefined__'),
                `undefined value written to ${collection}/${id} (Firestore rejects it)`);
            store.set(`${collection}/${id}`, structuredClone(data));
            writes.push(`${collection}/${id}`);
        },
        async get() { return snap(`${collection}/${id}`); },
    });
    const alreadyExists = (path) => Object.assign(new Error(`6 ALREADY_EXISTS: Document already exists: ${path}`), { code: 6 });
    return {
        store,
        writes,
        // Atomic like Firestore: either every operation is applied or none.
        batch() {
            const ops = [];
            const batch = {
                set(r, data) { ops.push({ r, data, create: false }); return batch; },
                create(r, data) { ops.push({ r, data, create: true }); return batch; },
                async commit() {
                    await new Promise(resolve => setTimeout(resolve, 1));
                    const clash = ops.find(op => op.create && store.has(op.r.path));
                    if (clash) throw alreadyExists(clash.r.path);
                    for (const op of ops) await op.r.set(op.data);
                },
            };
            return batch;
        },
        collection: (collection) => ({
            doc: (id) => ref(collection, id),
            where: (field, op, value) => ({
                select: () => ({
                    async get() {
                        const docs = [...store.keys()]
                            .filter(p => p.startsWith(`${collection}/`) && store.get(p)[field] === value)
                            .map(snap);
                        return { docs, forEach: (fn) => docs.forEach(fn) };
                    },
                }),
            }),
        }),
        async getAll(...refs) { return refs.map(r => snap(r.path)); },
    };
}

// ─── atrapa stránek Bakalářů ────────────────────────────────────────────────

const HOURS = [
    { Caption: '1', BeginTime: '8:00', EndTime: '8:45' },
    { Caption: '2', BeginTime: '8:50', EndTime: '9:35' },
    { Caption: '3', BeginTime: '9:45', EndTime: '10:30' },
];
const BEGIN = { 1: '08:00:00', 2: '08:50:00', 3: '09:45:00' };
const ABBR = ['po', 'út', 'st', 'čt', 'pá'];
const addDays = (iso, n) => new Date(Date.parse(`${iso}T00:00:00Z`) + n * 86400000).toISOString().slice(0, 10);
const dm = (iso) => { const [, m, d] = iso.split('-'); return `${Number(d)}.${Number(m)}.`; };

/** Embedded-JSON page of one week (weekStart null = permanent: no dates). */
function page(weekStart, lessons = [], { dayOff = [] } = {}) {
    const Days = [0, 1, 2, 3, 4].map(day => ({
        DayAbbrev: ABBR[day],
        Date: weekStart ? dm(addDays(weekStart, day)) : '',
        DayOff: dayOff.includes(day),
        Hours: [1, 2, 3].map(hour => ({
            Begin: BEGIN[hour],
            Atoms: lessons.filter(l => l.day === day && l.hour === hour).map(l => ({
                Room: l.room,
                GroupsNames: l.group || '',
                TeacherFullname: l.teacher,
                TooltipDetails: JSON.stringify({
                    type: l.type || 'atom', subjecttext: l.subject, teacher: l.teacher,
                    room: l.room, group: l.group || '', changeinfo: l.changeinfo || '',
                }),
            })),
        })).filter(h => h.Atoms.length),
    }));
    return `<html><body><script>const timetableData = ${JSON.stringify({ Days, Hours: HOURS })};</script></body></html>`;
}

const DEFINITIONS_PAGE = `<html><body>
<select id="selectedClass"><option value="">-</option><option value="C1">1.A</option></select>
<select id="selectedTeacher"><option value="T1">Cvičná Jana</option></select>
<select id="selectedRoom"><option value="R1">A101</option><option value="R2">A102</option></select>
</body></html>`;
const LOGIN_FORM = '<form method="post"><input name="__RequestVerificationToken" value="tok"><input name="username"><input type="password" name="password"></form>';

// Class 1.A: permanent schedule and its weeks
const LESSON = (day, hour, subject, teacher, room, extra = {}) => ({ day, hour, subject, teacher, room, ...extra });
const PERM = [
    LESSON(0, 1, 'Matematika', 'Ing. Jana Cvičná', 'A101'),
    LESSON(0, 2, 'Český jazyk', 'Mgr. Hana Náčrtová', 'A102'),
    LESSON(1, 1, 'Angličtina', 'Lee Sample', 'A101'),
];
const withMods = (mods) => PERM.map(l => {
    const m = mods.find(x => x.day === l.day && x.hour === l.hour);
    return m ? { ...l, ...m, changeinfo: 'Změna (syntetická)' } : l;
});
const A45 = withMods([{ day: 0, hour: 2, teacher: 'Mgr. Karel Smyšlený' }]);             // supl. minulý týden
const N46_OLD = withMods([{ day: 1, hour: 1, room: 'A105' }]);                            // předem známá změna
const A46 = withMods([{ day: 1, hour: 1, room: 'A105' }, { day: 0, hour: 1, teacher: 'Ing. Radim Příkladovič Ph.D.' }]);
const N47 = withMods([]);

/** Stored snapshot doc exactly as an earlier prefetch run would have written it. */
function storedDoc(type, id, scheduleType, lessons, weekStart, { withWeek = true, permanent = null } = {}) {
    let data = parseTimetablePage(page(weekStart, lessons), { now: NOW }).lessons;
    if (scheduleType === 'Permanent') data = data.map(l => ({ ...l, date: null }));
    if (permanent) data = addRemovedLessonsFromPermanent(data, permanent, { weekStart });
    const doc = { type, id, name: id, scheduleType, data, lessonCount: data.length, lastUpdate: 'x' };
    if (withWeek) doc.weekStart = scheduleType === 'Permanent' ? null : weekStart;
    return doc;
}

function initialStore({ withWeek = true } = {}) {
    const permanentLessons = storedDoc('Class', 'C1', 'Permanent', PERM, null).data;
    return {
        'timetables/Class_C1_Permanent': storedDoc('Class', 'C1', 'Permanent', PERM, null),
        'timetables/Teacher_T1_Permanent': storedDoc('Teacher', 'T1', 'Permanent', PERM, null),
        'timetables/Room_R1_Permanent': storedDoc('Room', 'R1', 'Permanent', PERM, null),
        'timetables/Room_R2_Permanent': storedDoc('Room', 'R2', 'Permanent', PERM.slice(0, 1), null),
        'timetables/Class_C1_Actual': storedDoc('Class', 'C1', 'Actual', A45, W45, { withWeek, permanent: permanentLessons }),
        'timetables/Class_C1_Next': storedDoc('Class', 'C1', 'Next', N46_OLD, W46, { withWeek }),
        // permanent schedules already re-checked today (see the daily refresh tests)
        'system/permanentRefresh': { date: '2026-11-09', checkedAt: '2026-11-09T00:05:00.000Z', pending: [] },
    };
}

/** Default pages: Class 1.A week 46/47, teacher and rooms with a few lessons. */
function defaultPages() {
    return {
        'Actual/Class/C1': page(W46, A46),
        'Next/Class/C1': page(W47, N47),
        'Actual/Teacher/T1': page(W46, [A46[0]]),
        'Next/Teacher/T1': page(W47, [N47[0]]),
        'Actual/Room/R1': page(W46, [A46[0], A46[2]]),
        'Next/Room/R1': page(W47, [N47[0]]),
        'Actual/Room/R2': page(W46, []),
        'Next/Room/R2': page(W47, []),
        'Permanent/Class/C1': page(null, PERM),
        'Permanent/Teacher/T1': page(null, PERM),
        'Permanent/Room/R1': page(null, PERM),
        'Permanent/Room/R2': page(null, PERM.slice(0, 1)),
    };
}

/**
 * Install the Bakaláři fake on axios for one test.
 * @returns {{ calls: Array, maxInFlight: () => Number }}
 */
function fakeBakalari(t, { pages = defaultPages(), login = 'ok', relogin = login, definitions = DEFINITIONS_PAGE, failures = {} } = {}) {
    const calls = [];
    let logins = 0;
    let inFlight = 0;
    let maxInFlight = 0;
    const respond = async (fn) => {
        inFlight++;
        maxInFlight = Math.max(maxInFlight, inFlight);
        try {
            await new Promise(resolve => setTimeout(resolve, 1));
            return fn();
        } finally {
            inFlight--;
        }
    };
    const httpError = (status, headers = {}) => Object.assign(new Error(`Request failed with status code ${status}`),
        { isAxiosError: true, response: { status, headers } });
    const netError = (code) => Object.assign(new Error(`${code} (synthetic)`), { isAxiosError: true, code });

    t.mock.method(axios, 'get', (url, config) => respond(() => {
        calls.push({ method: 'GET', url, ua: config && config.headers && config.headers['User-Agent'] });
        const path = new URL(url).pathname;
        const failure = failures[path];
        if (failure && failure.remaining > 0) {
            failure.remaining--;
            throw failure.status ? httpError(failure.status) : netError(failure.code);
        }
        if (path === '/login') {
            // `relogin`: how the server treats a login after the first successful one
            if ((logins > 0 ? relogin : login) === 'network') throw netError('ECONNRESET');
            return { status: 200, headers: { 'set-cookie': ['pre=1; path=/'] }, data: LOGIN_FORM };
        }
        if (path === '/Timetable/Public/Actual/Class/ZL') return { status: 200, headers: {}, data: definitions };
        const key = path.replace('/Timetable/Public/', '');
        // a page may be a function of the session state (expired session → login form)
        if (pages[key] !== undefined) return { status: 200, headers: {}, data: typeof pages[key] === 'function' ? pages[key]({ logins }) : pages[key] };
        throw httpError(404);
    }));
    t.mock.method(axios, 'post', (url) => respond(() => {
        calls.push({ method: 'POST', url });
        logins++;
        const mode = logins > 1 ? relogin : login;
        if (mode === 'ok') return { status: 302, headers: { location: '/dashboard', 'set-cookie': ['BakaAuth=c2Vzc2lvbg==; path=/; HttpOnly'] }, data: '' };
        if (mode === 'wrong_password') return { status: 200, headers: {}, data: `<p>Neplatné přihlašovací údaje</p>${LOGIN_FORM}` };
        if (mode === 'redirect_login') return { status: 302, headers: { location: '/login?error=1' }, data: '' };
        if (mode === 'no_cookie') return { status: 302, headers: { location: '/dashboard' }, data: '' };
        throw new Error('unexpected');
    }));
    return { calls, maxInFlight: () => maxInFlight };
}

const quiet = (t) => {
    for (const level of ['log', 'warn', 'error']) t.mock.method(console, level, () => {});
};
const run = (db, extra = {}) => prefetchAllData({ db, now: NOW, retryDelayMs: 0, ...extra });
const changeDocs = (db) => [...db.store.keys()].filter(p => p.startsWith('changes/'));

// ─── přihlášení ─────────────────────────────────────────────────────────────

test('assessLoginResponse pozná odmítnuté přihlášení', () => {
    assert.deepEqual(assessLoginResponse({ status: 302, headers: { location: '/dashboard', 'set-cookie': ['a=b'] } }), { ok: true });
    assert.equal(assessLoginResponse({ status: 302, headers: { location: '/login?ReturnUrl=%2F', 'set-cookie': ['a=b'] } }).ok, false);
    assert.equal(assessLoginResponse({ status: 302, headers: { location: 'https://mot-spsd.bakalari.cz/Login', 'set-cookie': ['a=b'] } }).ok, false);
    assert.match(assessLoginResponse({ status: 200, headers: { 'set-cookie': ['a=b'] }, data: LOGIN_FORM }).reason, /login form/);
    assert.match(assessLoginResponse({ status: 302, headers: { location: '/dashboard' } }).reason, /no session cookie/);
    assert.equal(assessLoginResponse({ status: 200, headers: { 'set-cookie': 'a=b' }, data: '<h1>Rozvrh</h1>' }).ok, true);
    assert.equal(assessLoginResponse(null).ok, false);
});

test('parseSetCookies nechá "=" v hodnotě (base64), ignoruje atributy', () => {
    assert.deepEqual(parseSetCookies(['BakaAuth=YWJj==; path=/; HttpOnly', 'x=1', 'bad', '=nojmeno']), { BakaAuth: 'YWJj==', x: '1' });
    assert.deepEqual(parseSetCookies(undefined), {});
});

for (const [login, why] of [['wrong_password', 'vrácený formulář'], ['redirect_login', 'přesměrování na /login'], ['no_cookie', 'chybějící cookie']]) {
    test(`špatné přihlášení (${why}) → status login_failed, bez opakování a bez zápisu`, async (t) => {
        quiet(t);
        const bak = fakeBakalari(t, { login });
        const db = fakeFirestore(initialStore());
        const result = await run(db);
        assert.equal(result.status, 'login_failed');
        assert.equal(result.success, false);
        assert.match(result.error, /login rejected/);
        assert.equal(bak.calls.filter(c => c.method === 'POST').length, 1, 'wrong credentials are not retried');
        assert.deepEqual(db.writes, []);
    });
}

test('stránka definic je přihlašovací formulář (relace nepřijata) → login_failed', async (t) => {
    quiet(t);
    fakeBakalari(t, { definitions: LOGIN_FORM });
    const db = fakeFirestore();
    const result = await run(db);
    assert.equal(result.status, 'login_failed');
    assert.deepEqual(db.writes, []);
});

test('nedostupný server při přihlášení → status network po 3 pokusech', async (t) => {
    quiet(t);
    const bak = fakeBakalari(t, { login: 'network' });
    const result = await run(fakeFirestore());
    assert.equal(result.status, 'network');
    assert.match(result.error, /login failed after 3 attempts/);
    assert.equal(bak.calls.filter(c => c.url.endsWith('/login')).length, 3);
});

// ─── pojistky ───────────────────────────────────────────────────────────────

test('0 definic → guard_no_definitions, Firestore beze změny', async (t) => {
    quiet(t);
    fakeBakalari(t, { definitions: '<html><body><h1>Rozvrh</h1><select id="selectedClass"></select></body></html>' });
    const db = fakeFirestore(initialStore());
    const result = await run(db);
    assert.equal(result.status, 'guard_no_definitions');
    assert.equal(result.success, false);
    assert.deepEqual(db.writes, []);
});

test('0 hodin ve všech třídách → guard_no_lessons, Firestore beze změny', async (t) => {
    quiet(t);
    fakeBakalari(t, { pages: { ...defaultPages(), 'Actual/Class/C1': page(W46, []), 'Next/Class/C1': page(W47, []) } });
    const db = fakeFirestore(initialStore());
    const result = await run(db);
    assert.equal(result.status, 'guard_no_lessons');
    assert.deepEqual(db.writes, []);
});

test('stažení všech tříd selže (síť) → network, ne guard_no_lessons', async (t) => {
    quiet(t);
    fakeBakalari(t, { failures: {
        '/Timetable/Public/Actual/Class/C1': { code: 'ETIMEDOUT', remaining: 99 },
    } });
    const db = fakeFirestore(initialStore());
    const result = await run(db);
    assert.equal(result.status, 'network');
    assert.deepEqual(db.writes, []);
});

// ─── hlavní běh: přechod týdne, snímky, agregáty ────────────────────────────

test('pondělní běh: nový Actual se porovná se starým Next téhož týdne → jen skutečná nová změna', async (t) => {
    quiet(t);
    const bak = fakeBakalari(t);
    const db = fakeFirestore(initialStore());
    const result = await run(db);

    assert.equal(result.status, 'ok');
    assert.equal(result.success, true);
    assert.equal(result.errorCount, 0);
    assert.equal(result.definitionsCount, 4);

    // jediný dokument změn: Class_C1_Actual, jen nové suplování po 1. hod.
    const docs = changeDocs(db);
    assert.equal(docs.length, 1, docs.join(', '));
    assert.match(docs[0], /^changes\/Class_C1_Actual_[0-9a-f]{20}$/);
    const changeDoc = db.store.get(docs[0]);
    assert.equal(changeDoc.weekStart, W46);
    assert.equal(changeDoc.sent, false);
    assert.deepEqual(changeDoc.changes.map(c => `${c.type} ${c.day}-${c.hour}`), ['substitution 0-1']);
    assert.equal(changeDoc.changes[0].lesson.date, '2026-11-09');
    assert.equal(result.changesDetected, 1);

    // snímky mají weekStart a hodiny datum (S2)
    const actual = db.store.get('timetables/Class_C1_Actual');
    assert.equal(actual.weekStart, W46);
    assert.ok(actual.data.every(l => /^2026-11-(09|1[0-3])$/.test(l.date)));
    assert.equal(db.store.get('timetables/Class_C1_Next').weekStart, W47);
    assert.equal(db.store.get('timetables/Class_C1_Permanent').weekStart, null, 'permanent not refetched outside September');

    // agregáty (S3)
    const changesAgg = db.store.get('aggregates/changes_Actual');
    assert.equal(changesAgg.weekStart, W46);
    // S3 filter taken literally: a substitution = the substitute (changed) + the struck-through
    // original copied from the permanent schedule (removed), exactly as the timetable shows it
    assert.deepEqual(changesAgg.days[0].items.map(i => `${i.className} ${i.hour} ${i.kind} ${i.teacher}`).sort(),
        ['1.A 1 changed Ing. Radim Příkladovič Ph.D.', '1.A 1 removed Ing. Jana Cvičná']);
    assert.deepEqual(changesAgg.days[1].items.map(i => `${i.hour} ${i.room}`), ['1 A105']);
    assert.equal(db.store.get('aggregates/changes_Next').weekStart, W47);
    const free = db.store.get('aggregates/freeRooms_Actual');
    assert.deepEqual(free.rooms, [{ id: 'R1', name: 'A101' }, { id: 'R2', name: 'A102' }]);
    assert.deepEqual(free.free['0-1'], ['R2'], 'A101 hosts 1.A in Mon 1st hour');
    assert.deepEqual(free.free['0-2'], ['R1', 'R2']);
    assert.deepEqual(Object.keys(free.free).length, 5 * 3, 'raster hours 1–3');
    assert.equal(result.aggregatesWritten, 4);

    // šetrnost: výchozí souběžnost 3 a nikdy víc požadavků najednou
    assert.equal(DEFAULT_CONCURRENCY, 3);
    assert.equal(CONCURRENT_REQUESTS, 3);
    assert.ok(bak.maxInFlight() <= 3, `max in flight ${bak.maxInFlight()}`);
    // Class Actual/Next pages are downloaded once (reused from the group step)
    assert.equal(bak.calls.filter(c => c.url.endsWith('/Actual/Class/C1')).length, 1);
});

test('druhý běh se stejnými stránkami: žádné zápisy snímků, změn ani agregátů', async (t) => {
    quiet(t);
    fakeBakalari(t);
    const db = fakeFirestore(initialStore());
    await run(db);
    const before = db.writes.length;
    const result = await run(db);
    assert.equal(result.status, 'ok');
    assert.equal(result.timetablesWritten, 0);
    assert.equal(result.changeDocs, 0);
    assert.equal(result.aggregatesWritten, 0);
    assert.deepEqual(db.writes.slice(before).sort(), ['definitions/current', 'metadata/lastPrefetch']);
});

test('první běh po nasazení: staré snímky bez weekStart → nic se nehlásí, snímky se přepíšou s týdnem', async (t) => {
    quiet(t);
    fakeBakalari(t);
    const db = fakeFirestore(initialStore({ withWeek: false }));
    const result = await run(db);
    assert.equal(result.status, 'ok');
    assert.deepEqual(changeDocs(db), []);
    assert.ok(result.comparisonsSkipped >= 2);
    assert.equal(db.store.get('timetables/Class_C1_Actual').weekStart, W46);
});

test('prázdná stránka jednoho rozvrhu nepřepíše neprázdný snímek; celý týden volna ano', async (t) => {
    quiet(t);
    // the week after (Monday 16. 11.): 1.A Actual comes back empty (glitch); room A101 has a holiday week next
    const db = fakeFirestore(initialStore());
    {
        fakeBakalari(t);
        await run(db);
    }
    t.mock.restoreAll();
    quiet(t);
    fakeBakalari(t, { pages: {
        ...defaultPages(),
        'Actual/Class/C1': page(W47, []),
        'Next/Class/C1': page('2026-11-23', N47),
        'Actual/Room/R1': page(W47, [N47[0]]),
        'Next/Room/R1': page('2026-11-23', [], { dayOff: [0, 1, 2, 3, 4] }),
    } });
    const beforeActual = db.store.get('timetables/Class_C1_Actual');
    const result = await run(db, { now: new Date('2026-11-16T05:00:00Z') });

    assert.equal(result.status, 'ok');
    assert.equal(result.emptyGuarded, 1);
    assert.deepEqual(db.store.get('timetables/Class_C1_Actual'), beforeActual, 'kept as it was');
    const roomNext = db.store.get('timetables/Room_R1_Next');
    assert.equal(roomNext.lessonCount, 0, 'holiday week (all DayOff) replaces the non-empty snapshot');
    assert.equal(roomNext.weekStart, '2026-11-23');
    assert.equal(changeDocs(db).filter(p => p.includes('Class_C1_Actual')).length, 1, 'only the one from the first run');
    // the kept snapshot is from another week than the other classes' → left out of the board
    assert.equal(db.store.get('aggregates/changes_Actual').weekStart, W46, 'only 1 class: its (kept) week');
});

test('opakování stahování: 503 a výpadek se zopakují, 404 ne', async (t) => {
    quiet(t);
    const bak = fakeBakalari(t, { failures: {
        '/Timetable/Public/Actual/Teacher/T1': { status: 503, remaining: 1 },
        '/Timetable/Public/Next/Teacher/T1': { code: 'ECONNRESET', remaining: 2 },
    }, pages: (() => { const p = defaultPages(); delete p['Next/Room/R2']; return p; })() });
    const db = fakeFirestore(initialStore());
    const result = await run(db);
    assert.equal(result.status, 'partial', '1 of 8 pages (the 404) is over the 10 % limit of this tiny school');
    assert.equal(bak.calls.filter(c => c.url.endsWith('/Actual/Teacher/T1')).length, 2);
    assert.equal(bak.calls.filter(c => c.url.endsWith('/Next/Teacher/T1')).length, 3);
    assert.equal(bak.calls.filter(c => c.url.endsWith('/Next/Room/R2')).length, 1, '404 is not retried');
    assert.equal(result.errorCount, 1);
    assert.ok(db.store.has('timetables/Teacher_T1_Next'));
});

test('User-Agent: výchozí zůstává, BAKALARI_USER_AGENT ho přepíše', async (t) => {
    assert.match(requestConfig().headers['User-Agent'], /^Mozilla\/5\.0/);
    t.after(() => { delete process.env.BAKALARI_USER_AGENT; });
    process.env.BAKALARI_USER_AGENT = 'LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)';
    quiet(t);
    const bak = fakeBakalari(t);
    await run(fakeFirestore(initialStore()));
    const agents = new Set(bak.calls.filter(c => c.method === 'GET').map(c => c.ua));
    assert.deepEqual([...agents], ['LepsiRozvrh-test/1.0 (+https://example.invalid/kontakt)']);
});

test('classifyError mapuje chyby na status S4', () => {
    const e = (props) => Object.assign(new Error('x'), props);
    assert.equal(classifyError(e({ code: 'BAKALARI_LOGIN_FAILED' })), 'login_failed');
    assert.equal(classifyError(e({ code: 'ECONNRESET' })), 'network');
    assert.equal(classifyError(e({ cause: e({ code: 'ENOTFOUND' }) })), 'network');
    assert.equal(classifyError(e({ response: { status: 502 } })), 'network');
    assert.equal(classifyError(e({ response: { status: 429 } })), 'network');
    assert.equal(classifyError(e({ response: { status: 404 } })), 'error');
    assert.equal(classifyError(new TypeError('bug')), 'error');
    assert.equal(classifyError(null), 'error');
});

test('neočekávaná chyba (Firestore) → status error, funkce nevyhazuje', async (t) => {
    quiet(t);
    fakeBakalari(t);
    const db = fakeFirestore(initialStore());
    db.getAll = async () => { throw new Error('Firestore unavailable (synthetic)'); };
    const result = await run(db);
    assert.equal(result.status, 'error');
    assert.equal(result.success, false);
    assert.match(result.error, /Firestore unavailable/);
});

test('září: stálé rozvrhy se stáhnou znovu, bez týdne a bez dat; skupiny jdou do definic', async (t) => {
    quiet(t);
    const grouped = [...PERM, LESSON(2, 3, 'Programování', 'Ing. Jana Cvičná', 'A102', { group: 'sk1 - 1. skupina' })];
    const pages = {
        ...defaultPages(),
        'Actual/Class/C1': page('2026-09-07', grouped),
        'Next/Class/C1': page('2026-09-14', grouped),
        'Permanent/Class/C1': page('2026-09-07', grouped), // even if the page had dates, Permanent has no week
        'Permanent/Teacher/T1': page(null, PERM),
        'Permanent/Room/R1': page(null, PERM),
        'Permanent/Room/R2': page(null, []),
    };
    fakeBakalari(t, { pages });
    const db = fakeFirestore(initialStore());
    const result = await run(db, { now: new Date('2026-09-08T05:00:00Z') });
    assert.equal(result.status, 'ok');
    const permanent = db.store.get('timetables/Class_C1_Permanent');
    assert.equal(permanent.weekStart, null);
    assert.ok(permanent.data.every(l => l.date === null));
    assert.deepEqual(db.store.get('definitions/current').classGroups, { C1: ['1.sk'] });
    assert.equal(db.store.get('timetables/Class_C1_Actual').weekStart, '2026-09-07');
});

test('chybějící přihlašovací údaje → login_failed', async (t) => {
    quiet(t);
    fakeBakalari(t);
    const saved = process.env.BAKALARI_PASSWORD;
    t.after(() => { process.env.BAKALARI_PASSWORD = saved; });
    delete process.env.BAKALARI_PASSWORD;
    const result = await run(fakeFirestore());
    assert.equal(result.status, 'login_failed');
    assert.match(result.error, /must be set/);
});

test('selhání zápisu agregátů nezmění úspěšný běh, jen se ohlásí', async (t) => {
    quiet(t);
    fakeBakalari(t);
    const db = fakeFirestore(initialStore());
    const getAll = db.getAll;
    db.getAll = async (...refs) => {
        if (refs.some(r => r.path.startsWith('aggregates/'))) throw new Error('aggregates read failed (synthetic)');
        return getAll(...refs);
    };
    const result = await run(db);
    assert.equal(result.status, 'ok');
    assert.match(result.aggregatesError, /synthetic/);
    assert.ok(db.store.has('timetables/Class_C1_Actual'));
});

test('den volna: žádné „odpadlé“ hodiny ze stálého rozvrhu, žádné řádky na tabuli změn, daysOff v dokumentu', async (t) => {
    quiet(t);
    // Monday of week 46 is a day off. Bakaláři shows no lessons that day in
    // both the old Next snapshot and the new Actual page.
    const tuesdayOnly = A46.filter(l => l.day !== 0);
    const store = initialStore();
    store['timetables/Class_C1_Next'] = storedDoc('Class', 'C1', 'Next', N46_OLD.filter(l => l.day !== 0), W46);
    fakeBakalari(t, { pages: { ...defaultPages(), 'Actual/Class/C1': page(W46, tuesdayOnly, { dayOff: [0] }) } });
    const db = fakeFirestore(store);
    const result = await run(db);

    assert.equal(result.status, 'ok');
    const actual = db.store.get('timetables/Class_C1_Actual');
    assert.deepEqual(actual.daysOff, [{ day: 0, date: W46, name: '' }]);
    assert.deepEqual(actual.data.filter(l => l.day === 0), [], 'used to hold Matematika + Český jazyk as "Hodina odpadla"');
    assert.equal(changeDocs(db).filter(p => p.includes('Class_C1_Actual')).length, 0);
    assert.deepEqual(db.store.get('aggregates/changes_Actual').days[0].items, []);
    // the other snapshots carry an empty list, the permanent one too
    assert.deepEqual(db.store.get('timetables/Class_C1_Next').daysOff, []);
});

test('odpadlá hodina, do které se později doplní suplování → lesson_restored / lesson_replaced, ne lesson_added', async (t) => {
    // Monday 1st lesson (Matematika, Cvičná) was cancelled in the stored snapshot of this week.
    const cancelled = N46_OLD.filter(l => !(l.day === 0 && l.hour === 1));
    const cases = [
        [{ teacher: 'Ing. Radim Příkladovič Ph.D.' }, 'lesson_restored', 'po 1.h: Matematika se koná, supluje Ing. Radim Příkladovič Ph.D. (zrušení odvoláno)'],
        [{ subject: 'Fyzika', teacher: 'Mgr. Petr Novák' }, 'lesson_replaced', 'po 1.h: Fyzika (Mgr. Petr Novák) místo odpadlé hodiny Matematika'],
    ];
    for (const [mod, type, text] of cases) {
        t.mock.restoreAll();
        quiet(t);
        const store = initialStore();
        store['timetables/Class_C1_Actual'] = storedDoc('Class', 'C1', 'Actual', cancelled, W46,
            { permanent: store['timetables/Class_C1_Permanent'].data });
        assert.deepEqual(store['timetables/Class_C1_Actual'].data.filter(l => l.type === 'removed').map(l => l.subject), ['Matematika']);
        fakeBakalari(t, { pages: { ...defaultPages(), 'Actual/Class/C1': page(W46, [{ ...PERM[0], ...mod, changeinfo: 'Suplování (syntetické)' }, ...cancelled]) } });
        const db = fakeFirestore(store);
        assert.equal((await run(db)).status, 'ok');

        const docs = changeDocs(db).filter(p => p.includes('Class_C1_Actual'));
        assert.equal(docs.length, 1);
        const changes = db.store.get(docs[0]).changes;
        assert.deepEqual(changes.map(c => c.type), [type]);
        // what a user with the app's default switches gets
        const defaults = { changes: { lesson_removed: true, substitution: true, room_change: true, lesson_added: false, subject_change: false } };
        assert.equal(createChangeSummary(filterChangesByPreferences(changes, defaults)), text);

        // the next run sees the same page: nothing new
        assert.equal((await run(db)).changeDocs, 0);
    }
});

// ─── stálý rozvrh: denní obnova a pořadí zpracování ─────────────────────────

const permanentCalls = (bak) => bak.calls.filter(c => c.url.includes('/Timetable/Public/Permanent/')).map(c => c.url.split('/Public/')[1]);

test('listopad: změněný stálý rozvrh se při první běhu dne stáhne znovu → žádná falešná „Hodina odpadla“', async (t) => {
    quiet(t);
    // Mid-year change: Monday 1st lesson is Fyzika instead of Matematika, in the
    // permanent schedule and (without any change flag) in the current week.
    const NEW_PERM = [LESSON(0, 1, 'Fyzika', 'Mgr. Petr Novák', 'A101'), ...PERM.slice(1)];
    const store = initialStore();
    store['system/permanentRefresh'] = { date: '2026-11-08', checkedAt: '2026-11-08T00:05:00.000Z', pending: [] };
    store['timetables/Class_C1_Next'] = storedDoc('Class', 'C1', 'Next', PERM, W46);
    const pages = { ...defaultPages(), 'Actual/Class/C1': page(W46, NEW_PERM), 'Next/Class/C1': page(W47, NEW_PERM), 'Permanent/Class/C1': page(null, NEW_PERM) };
    const bak = fakeBakalari(t, { pages });
    const db = fakeFirestore(store);
    const result = await run(db);

    assert.equal(result.status, 'ok');
    assert.deepEqual(permanentCalls(bak).sort(), ['Permanent/Class/C1', 'Permanent/Room/R1', 'Permanent/Room/R2', 'Permanent/Teacher/T1'],
        'every permanent page once: 1 extra request per timetable and day');
    assert.equal(db.store.get('timetables/Class_C1_Permanent').data[0].subject, 'Fyzika');
    const actual = db.store.get('timetables/Class_C1_Actual');
    assert.deepEqual(actual.data.filter(l => l.type === 'removed'), [], 'used to keep "Matematika / Hodina odpadla" until September');
    assert.deepEqual(db.store.get('aggregates/changes_Actual').days[0].items, []);
    assert.equal(db.store.get('system/permanentRefresh').date, '2026-11-09');
    assert.deepEqual(db.store.get('system/permanentRefresh').pending, []);

    // later the same day: nothing permanent is downloaded again
    bak.calls.length = 0;
    const again = await run(db, { now: new Date('2026-11-09T12:00:00Z') });
    assert.equal(again.status, 'ok');
    assert.deepEqual(permanentCalls(bak), []);
    // the next day (Prague time): once more
    bak.calls.length = 0;
    await run(db, { now: new Date('2026-11-09T23:10:00Z') });
    assert.equal(permanentCalls(bak).length, 4);
});

test('denní obnova: stálý rozvrh, který se nepodařilo stáhnout, se zkusí znovu v dalším běhu (jen on)', async (t) => {
    quiet(t);
    const store = initialStore();
    store['system/permanentRefresh'] = { date: '2026-11-08', pending: [] };
    const bak = fakeBakalari(t, { failures: { '/Timetable/Public/Permanent/Teacher/T1': { status: 503, remaining: 3 } } });
    const db = fakeFirestore(store);
    await run(db);
    assert.deepEqual(db.store.get('system/permanentRefresh').pending, ['Teacher_T1_Permanent']);
    assert.equal(db.store.get('system/permanentRefresh').date, '2026-11-09');

    bak.calls.length = 0;
    const second = await run(db, { now: new Date('2026-11-09T05:15:00Z') });
    assert.deepEqual(permanentCalls(bak), ['Permanent/Teacher/T1']);
    assert.equal(second.errorCount, 0);
    assert.deepEqual(db.store.get('system/permanentRefresh').pending, []);
});

test('září: stálý rozvrh se zpracuje před aktuálním, takže Actual v témže běhu už počítá s novým', async (t) => {
    quiet(t);
    const NEW_PERM = [LESSON(0, 1, 'Fyzika', 'Mgr. Petr Novák', 'A101'), ...PERM.slice(1)];
    const pages = {
        ...defaultPages(),
        'Actual/Class/C1': page('2026-09-07', NEW_PERM),
        'Next/Class/C1': page('2026-09-14', NEW_PERM),
        'Permanent/Class/C1': page(null, NEW_PERM),
    };
    fakeBakalari(t, { pages });
    const db = fakeFirestore(initialStore()); // holds last year's permanent schedule (Matematika)
    const result = await run(db, { now: new Date('2026-09-08T05:00:00Z') });
    assert.equal(result.status, 'ok');
    assert.deepEqual(db.store.get('timetables/Class_C1_Actual').data.filter(l => l.type === 'removed'), [],
        'used to get "Matematika / Hodina odpadla" from the permanent schedule of the previous run');
});

// ─── částečně selhaný běh ───────────────────────────────────────────────────

test('runStatus: ok do 10 % nepovedených stránek, pak partial, při 100 % chyb druh výpadku', () => {
    const { runStatus } = prefetch;
    const net = Object.assign(new Error('x'), { response: { status: 503 } });
    assert.equal(runStatus({ totalRequests: 220, errorCount: 0, emptyGuarded: 0 }), 'ok');
    assert.equal(runStatus({ totalRequests: 220, errorCount: 3, emptyGuarded: 2 }), 'ok', 'a few pages failing is everyday noise');
    assert.equal(runStatus({ totalRequests: 220, errorCount: 22, emptyGuarded: 0 }), 'ok', 'exactly 10 %');
    assert.equal(runStatus({ totalRequests: 220, errorCount: 20, emptyGuarded: 3 }), 'partial');
    assert.equal(runStatus({ totalRequests: 9, errorCount: 7, emptyGuarded: 0 }), 'partial');
    assert.equal(runStatus({ totalRequests: 7, errorCount: 0, emptyGuarded: 4 }), 'partial', 'kept snapshots are not fresh data');
    assert.equal(runStatus({ totalRequests: 9, errorCount: 9, emptyGuarded: 0 }, net), 'network');
    assert.equal(runStatus({ totalRequests: 0, errorCount: 0, emptyGuarded: 0 }), 'ok');
});

test('503 na stránkách učitelů a učeben (6 z 8) → status partial, ne ok; změny třídy se přesto uloží', async (t) => {
    quiet(t);
    const down = { status: 503, remaining: 99 };
    fakeBakalari(t, { failures: Object.fromEntries(['Actual/Teacher/T1', 'Next/Teacher/T1', 'Actual/Room/R1', 'Next/Room/R1', 'Actual/Room/R2', 'Next/Room/R2']
        .map(key => [`/Timetable/Public/${key}`, { ...down }])) });
    const db = fakeFirestore(initialStore());
    const result = await run(db);
    assert.equal(result.status, 'partial');
    assert.equal(result.success, false);
    assert.equal(result.errorCount, 6);
    assert.equal(result.successCount, 2);
    assert.match(result.error, /6 of 8 timetables not refreshed/);
    assert.equal(db.store.get('metadata/lastPrefetch').status, 'partial');
    assert.equal(changeDocs(db).length, 1, 'what did download is processed as usual');
});

test('relace vyprší uprostřed běhu: jedno nové přihlášení a stránka se stáhne znovu → ok', async (t) => {
    quiet(t);
    // Until the second login the teacher/room pages come back as the login form (HTTP 200).
    const pages = defaultPages();
    for (const key of ['Actual/Teacher/T1', 'Next/Teacher/T1', 'Actual/Room/R1', 'Next/Room/R1']) {
        const html = pages[key];
        pages[key] = ({ logins }) => (logins >= 2 ? html : LOGIN_FORM);
    }
    const bak = fakeBakalari(t, { pages });
    const db = fakeFirestore(initialStore());
    const result = await run(db);
    assert.equal(result.status, 'ok');
    assert.equal(result.errorCount, 0);
    assert.equal(result.emptyGuarded, 0);
    assert.equal(bak.calls.filter(c => c.method === 'POST').length, 2, 'exactly one re-login');
    assert.ok(db.store.has('timetables/Room_R1_Actual'));
});

test('přihlašovací stránka místo rozvrhů i po novém přihlášení → chyby a partial, žádné „prázdné stránky“', async (t) => {
    quiet(t);
    const pages = defaultPages();
    for (const key of ['Actual/Teacher/T1', 'Next/Teacher/T1', 'Actual/Room/R1', 'Next/Room/R1', 'Actual/Room/R2', 'Next/Room/R2']) pages[key] = LOGIN_FORM;
    const bak = fakeBakalari(t, { pages });
    const store = initialStore();
    store['timetables/Room_R1_Actual'] = storedDoc('Room', 'R1', 'Actual', [A45[0]], W45);
    const db = fakeFirestore(store);
    const result = await run(db);
    assert.equal(result.status, 'partial');
    assert.equal(result.errorCount, 6);
    assert.equal(result.emptyGuarded, 0, 'used to be counted as successful "empty pages"');
    assert.match(result.error, /login page/);
    assert.equal(bak.calls.filter(c => c.method === 'POST').length, 2, 'one re-login per run, not one per page');
    assert.equal(db.store.get('timetables/Room_R1_Actual').weekStart, W45, 'snapshot kept');
});

for (const [relogin, why, expected] of [
    ['wrong_password', 'Bakaláři ho odmítnou', { posts: 2, loginPages: 2, error: /login rejected/ }],
    ['network', '/login neodpovídá', { posts: 1, loginPages: 2, error: /ECONNRESET/ }],
]) {
    test(`relace vyprší a nové přihlášení selže (${why}) → jediný pokus, zbytek běhu se už nepřihlašuje ani nestahuje`, async (t) => {
        quiet(t);
        const FORM_PAGES = ['Actual/Teacher/T1', 'Next/Teacher/T1', 'Actual/Room/R1', 'Next/Room/R1', 'Actual/Room/R2', 'Next/Room/R2'];
        const pages = defaultPages();
        for (const key of FORM_PAGES) pages[key] = LOGIN_FORM;
        const bak = fakeBakalari(t, { pages, relogin });
        const db = fakeFirestore(initialStore());
        const result = await run(db);

        // 1 login at the start + exactly one attempt to log in again
        // (used to be 7× POST /login, or 19× GET /login when the server did not answer)
        assert.equal(bak.calls.filter(c => c.method === 'POST').length, expected.posts);
        assert.equal(bak.calls.filter(c => c.method === 'GET' && c.url.endsWith('/login')).length, expected.loginPages);
        // without a session the remaining pages are not requested at all
        const formRequests = bak.calls.filter(c => FORM_PAGES.some(key => c.url.endsWith(`/Timetable/Public/${key}`))).length;
        assert.ok(formRequests >= 1 && formRequests <= CONCURRENT_REQUESTS, `${formRequests} requests for pages behind the lost session`);

        assert.equal(result.status, 'partial', 'the class pages did download');
        assert.equal(result.success, false);
        assert.equal(result.errorCount, 6);
        assert.equal(result.successCount, 2);
        assert.match(result.error, /session lost/);
        assert.match(result.error, expected.error);
        assert.equal(changeDocs(db).length, 1, 'what was downloaded before is processed as usual');

        // the lost session is not carried over: the next run (server healthy again) is a normal one
        t.mock.restoreAll();
        quiet(t);
        fakeBakalari(t);
        const next = await run(db);
        assert.equal(next.status, 'ok');
        assert.equal(next.errorCount, 0);
    });
}

test('relace vyprší hned po přihlášení a nové přihlášení selže → login_failed (nic se nestáhlo), síťová chyba → network', async (t) => {
    for (const [relogin, status] of [['wrong_password', 'login_failed'], ['network', 'network']]) {
        t.mock.restoreAll();
        quiet(t);
        const pages = Object.fromEntries(Object.keys(defaultPages()).map(key => [key, LOGIN_FORM]));
        const bak = fakeBakalari(t, { pages, relogin });
        const db = fakeFirestore(initialStore());
        const result = await run(db);
        assert.equal(result.status, status);
        assert.ok(bak.calls.filter(c => c.method === 'POST').length <= 2, 'one login + at most one re-login');
        assert.equal(bak.calls.filter(c => c.method === 'GET' && c.url.endsWith('/login')).length, 2);
        assert.deepEqual(db.writes, []);
    }
});

// ─── dokument změn: nejvýš jednou, atomicky se snímkem ──────────────────────

test('dva překryté běhy (cron bez zámku) zapíší tutéž změnu jen jednou', async (t) => {
    quiet(t);
    fakeBakalari(t);
    const db = fakeFirestore(initialStore());

    // Barrier: both runs load the old snapshots before either writes anything,
    // so BOTH find the same change and both try to store it. (Without it the
    // second run already saw the first one's snapshot and never got here.)
    const realGetAll = db.getAll;
    let preloads = 0;
    let release;
    const bothLoaded = new Promise(resolve => { release = resolve; });
    db.getAll = async (...refs) => {
        // A Firestore snapshot is the document as it was when it was read
        // (the fake reads the store lazily, in data()).
        const docs = (await realGetAll(...refs)).map((doc) => {
            const data = doc.data();
            return { ...doc, data: () => structuredClone(data) };
        });
        if (refs.some(r => r.path.startsWith('timetables/')) && ++preloads <= 2) {
            if (preloads === 2) release();
            await bothLoaded;
        }
        return docs;
    };

    // Every batch that tries to store the change document, and how it ended.
    // The moment the first one is stored, the sender picks it up (sent: true).
    const attempts = [];
    const realBatch = db.batch;
    db.batch = () => {
        const batch = realBatch();
        let changePath = null;
        for (const op of ['create', 'set']) {
            const original = batch[op];
            batch[op] = (r, data) => { if (r.path.startsWith('changes/')) changePath = r.path; return original(r, data); };
        }
        const commit = batch.commit;
        batch.commit = async () => {
            if (!changePath) return commit();
            try {
                await commit();
                attempts.push('stored');
                db.store.set(changePath, { ...db.store.get(changePath), sent: true, sentAt: '2026-11-09T05:01:00.000Z' });
            } catch (error) {
                attempts.push(/ALREADY_EXISTS/.test(error.message) ? 'already exists' : `failed: ${error.message}`);
                throw error;
            }
        };
        return batch;
    };

    const [a, b] = await Promise.all([run(db), run(db)]);
    assert.equal(preloads >= 2, true);
    assert.equal(a.status, 'ok');
    assert.equal(b.status, 'ok');
    assert.equal(a.errorCount + b.errorCount, 0);
    assert.deepEqual(attempts.sort(), ['already exists', 'stored'], 'both runs tried, the second was refused');
    assert.equal(changeDocs(db).length, 1, changeDocs(db).join(', '));
    assert.equal(a.changeDocs + b.changeDocs, 1, 'only the run that created the document counts it');
    // set() instead of create() would have put sent: false back → the same notification twice
    const doc = db.store.get(changeDocs(db)[0]);
    assert.equal(doc.sent, true);
    assert.equal(doc.sentAt, '2026-11-09T05:01:00.000Z');
    // the refused run still stored its snapshot
    assert.equal(db.store.get('timetables/Class_C1_Actual').weekStart, W46);
});

test('změna, která se vrátí a nastane znovu, dostane nový dokument (jiný výchozí snímek)', async (t) => {
    quiet(t);
    const db = fakeFirestore(initialStore());
    const withSub = defaultPages();
    const without = { ...defaultPages(), 'Actual/Class/C1': page(W46, N46_OLD) };
    for (const pages of [withSub, without, withSub]) {
        t.mock.restoreAll();
        quiet(t);
        fakeBakalari(t, { pages });
        assert.equal((await run(db)).status, 'ok');
        await new Promise(resolve => setTimeout(resolve, 2)); // distinct lastUpdate stamps
    }
    const all = changeDocs(db).map(p => db.store.get(p).changes.map(c => c.type).join('+'));
    assert.deepEqual(all.sort(), ['substitution', 'substitution', 'substitution'], 'on, off (back to the original teacher), on again');
});

test('zápis změny a snímku je atomický: selhání zápisu nenechá změnu bez snímku ani ji příště nezdvojí', async (t) => {
    quiet(t);
    fakeBakalari(t);
    // mid-week: the stored Actual snapshot is already this week's (without the new substitution)
    const store = initialStore();
    store['timetables/Class_C1_Actual'] = storedDoc('Class', 'C1', 'Actual', N46_OLD, W46,
        { permanent: store['timetables/Class_C1_Permanent'].data });
    const db = fakeFirestore(store);
    const realBatch = db.batch;
    let failOnce = true;
    db.batch = () => {
        const batch = realBatch();
        const commit = batch.commit;
        let touchesActual = false;
        const set = batch.set;
        batch.set = (r, data) => { if (r.path === 'timetables/Class_C1_Actual') touchesActual = true; return set(r, data); };
        batch.commit = async () => {
            if (touchesActual && failOnce) { failOnce = false; throw new Error('DEADLINE_EXCEEDED (synthetic)'); }
            return commit();
        };
        return batch;
    };
    const before = db.store.get('timetables/Class_C1_Actual');
    const first = await run(db);
    assert.equal(first.errorCount, 1);
    assert.deepEqual(changeDocs(db), [], 'no change document without its snapshot');
    assert.deepEqual(db.store.get('timetables/Class_C1_Actual'), before);

    const second = await run(db);
    assert.equal(second.errorCount, 0);
    assert.equal(changeDocs(db).length, 1);
    assert.deepEqual(db.store.get(changeDocs(db)[0]).changes.map(c => c.type), ['substitution']);
    assert.notDeepEqual(db.store.get('timetables/Class_C1_Actual'), before);
});

// ─── prázdný týden: kdy prázdná stránka smí nahradit neprázdný snímek ───────

const W48 = '2026-11-23';
// Week 47, Prague time (CET = UTC+1)
const MON47_0010 = new Date('2026-11-15T23:10:00Z');
const MON47_0020 = new Date('2026-11-15T23:20:00Z');
const MON47_0300 = new Date('2026-11-16T02:00:00Z');
const MON47_0310 = new Date('2026-11-16T02:10:00Z');
const MON47_0559 = new Date('2026-11-16T04:59:00Z');
const MON47_0600 = new Date('2026-11-16T05:00:00Z');
const TUE47 = new Date('2026-11-17T09:00:00Z');
const TUE47_1010 = new Date('2026-11-17T09:10:00Z');

/** Pages one week after defaultPages(): Actual = week 47, Next = week 48. */
function week47Pages(extra = {}) {
    return {
        ...defaultPages(),
        'Actual/Class/C1': page(W47, N47),
        'Next/Class/C1': page(W48, N47),
        'Actual/Teacher/T1': page(W47, [N47[0]]),
        'Next/Teacher/T1': page(W48, [N47[0]]),
        'Actual/Room/R1': page(W47, [N47[0]]),
        'Next/Room/R1': page(W48, [N47[0]]),
        'Actual/Room/R2': page(W47, [N47[1]]),
        'Next/Room/R2': page(W48, [N47[1]]),
        ...extra,
    };
}

/** initialStore() during week 47: room A101 still holds week 46, its Next of week 47 was empty. */
function week47Store(extra = {}) {
    return {
        ...initialStore(),
        'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [A46[0], A46[2]], W46),
        'timetables/Room_R1_Next': storedDoc('Room', 'R1', 'Next', [], W47),
        ...extra,
    };
}

/** Like quiet(), but keeps what the run printed with console.warn. */
const warningsOf = (t) => {
    const lines = [];
    for (const level of ['log', 'error']) t.mock.method(console, level, () => {});
    t.mock.method(console, 'warn', (...args) => { lines.push(args.join(' ')); });
    return lines;
};

/** One of several runs on the same store: the fakes serve `pages` for this run only. */
async function runOn(t, db, pages, now) {
    const lines = [];
    t.mock.method(console, 'error', () => {});
    for (const level of ['log', 'warn']) t.mock.method(console, level, (...args) => { lines.push(args.join(' ')); });
    fakeBakalari(t, { pages });
    try {
        return { result: await run(db, { now }), lines };
    } finally {
        t.mock.restoreAll();
    }
}

/** What the change documents `paths` report: ['type:day-hour', ...] per document. */
const reported = (db, paths) => paths.map(path => db.store.get(path).changes.map(c => `${c.type}:${c.day}-${c.hour}`));

/** One class, one teacher, eight rooms; the `scheduleType` pages of the first `emptyCount` rooms come back empty after their stored week. */
function manyRooms(emptyCount, scheduleType = 'Actual') {
    const rooms = Array.from({ length: 8 }, (_, i) => ({ id: `R${i + 1}`, name: `B${i + 1}` }));
    const definitions = `<html><body>
<select id="selectedClass"><option value="C1">1.A</option></select>
<select id="selectedTeacher"><option value="T1">Cvičná Jana</option></select>
<select id="selectedRoom">${rooms.map(r => `<option value="${r.id}">${r.name}</option>`).join('')}</select>
</body></html>`;
    const [pageWeek, storedWeek] = scheduleType === 'Actual' ? [W47, W46] : [W48, W47];
    const store = initialStore();
    const pages = week47Pages();
    rooms.forEach((room, i) => {
        store[`timetables/Room_${room.id}_Permanent`] = storedDoc('Room', room.id, 'Permanent', [PERM[0]], null);
        pages[`Permanent/Room/${room.id}`] = page(null, [PERM[0]]);
        pages[`Actual/Room/${room.id}`] = page(W47, [N47[0]]);
        pages[`Next/Room/${room.id}`] = page(W48, [N47[0]]);
        if (i < emptyCount) {
            store[`timetables/Room_${room.id}_${scheduleType}`] = storedDoc('Room', room.id, scheduleType, [A46[0]], storedWeek);
            pages[`${scheduleType}/Room/${room.id}`] = page(pageWeek, []);
        }
    });
    return { store, pages, definitions };
}

test('prázdný týden 1: prázdná stránka téhož týdne bez volna → snímek zůstane (jako dosud)', async (t) => {
    quiet(t);
    const store = week47Store({ 'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [N47[0], N47[2]], W47) });
    fakeBakalari(t, { pages: week47Pages({ 'Actual/Room/R1': page(W47, []) }) });
    const db = fakeFirestore(store);
    const before = db.store.get('timetables/Room_R1_Actual');
    const result = await run(db, { now: TUE47 });
    assert.equal(result.emptyGuarded, 1);
    assert.equal(result.emptyAccepted ?? 0, 0);
    assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), before);
    assert.deepEqual(changeDocs(db), []);
});

test('prázdný týden 2: Actual po skončení uloženého týdne (pondělí 6:00, Next bez hodin) → uloží se prázdný, nic se nehlásí', async (t) => {
    const warnings = warningsOf(t);
    fakeBakalari(t, { pages: week47Pages({ 'Actual/Room/R1': page(W47, []) }) });
    const db = fakeFirestore(week47Store());
    const result = await run(db, { now: MON47_0600 });

    assert.equal(result.status, 'ok');
    assert.equal(result.emptyAccepted, 1);
    assert.equal(result.emptyGuarded, 0);
    const room = db.store.get('timetables/Room_R1_Actual');
    assert.deepEqual(room.data, []);
    assert.equal(room.lessonCount, 0);
    assert.equal(room.weekStart, W47);
    assert.deepEqual(room.daysOff, []);
    assert.deepEqual(changeDocs(db), [], 'nothing is reported (no baseline either: week 46 is over, the Next of week 47 has no lessons)');
    // free rooms: A101 counts as free in week 47, its lessons of week 46 are gone
    const free = db.store.get('aggregates/freeRooms_Actual');
    assert.equal(free.weekStart, W47);
    assert.deepEqual(free.rooms.map(r => r.id), ['R1', 'R2']);
    assert.deepEqual(free.free['0-1'], ['R1', 'R2']);
    assert.deepEqual(free.free['1-1'], ['R1', 'R2']);
    const lines = warnings.filter(w => w.includes('Room/A101/Actual'));
    assert.equal(lines.length, 1, lines.join('\n'));
    assert.match(lines[0], /empty page accepted \(week 2026-11-09 ended, now 2026-11-16\), replacing the previous snapshot \(2 lessons\), no changes reported/);
});

test('prázdný týden 3: totéž v pondělí před 6:00 → snímek zůstane', async (t) => {
    quiet(t);
    fakeBakalari(t, { pages: week47Pages({ 'Actual/Room/R1': page(W47, []) }) });
    const db = fakeFirestore(week47Store());
    const before = db.store.get('timetables/Room_R1_Actual');
    const result = await run(db, { now: MON47_0559 });
    assert.equal(result.emptyGuarded, 1);
    assert.equal(result.emptyAccepted ?? 0, 0);
    assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), before);
});

test('prázdný týden 4: uložený Next má pro ten týden hodiny → snímek zůstane; pojistka drží jen do posunu Next, další běh prázdný týden uloží a nic nehlásí', async (t) => {
    const db = fakeFirestore(week47Store({ 'timetables/Room_R1_Next': storedDoc('Room', 'R1', 'Next', [N47[0]], W47) }));
    const pages = week47Pages({ 'Actual/Room/R1': page(W47, []) }); // its Next page: week 48 with a lesson
    const before = db.store.get('timetables/Room_R1_Actual');
    // Tuesday 10:00
    let { result } = await runOn(t, db, pages, TUE47);
    assert.equal(result.emptyGuarded, 1);
    assert.equal(result.emptyAccepted ?? 0, 0);
    assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), before);
    assert.deepEqual(changeDocs(db), [], 'kept: nothing is reported');
    assert.equal(db.store.get('timetables/Room_R1_Next').weekStart, W48, 'the Next moved on to week 48 in this run');
    // 10:10: the stored Next is of week 48, nothing holds the empty week back any more
    ({ result } = await runOn(t, db, pages, TUE47_1010));
    assert.equal(result.emptyAccepted, 1);
    assert.equal(result.emptyGuarded, 0);
    const room = db.store.get('timetables/Room_R1_Actual');
    assert.deepEqual([room.weekStart, room.lessonCount], [W47, 0]);
    assert.deepEqual(changeDocs(db), [], 'nothing is reported (not compared, and no Next of week 47 is stored any more)');
});

test('prázdný týden 5: Next po přelomu týdne → uloží se prázdný (i stránka bez týdne)', async (t) => {
    const warnings = warningsOf(t);
    // since Monday the Next pages of week 48 came back empty, the stored ones are still week 47
    const store = week47Store({
        'timetables/Room_R1_Next': storedDoc('Room', 'R1', 'Next', [N47[0]], W47),
        'timetables/Room_R2_Next': storedDoc('Room', 'R2', 'Next', [N47[1]], W47),
    });
    fakeBakalari(t, { pages: week47Pages({
        'Actual/Room/R1': page(W47, [N47[0]]),
        'Next/Room/R1': page(W48, []),
        'Next/Room/R2': '<html><body><h1>Rozvrh</h1></body></html>', // no week on the page
    }) });
    const db = fakeFirestore(store);
    const result = await run(db, { now: TUE47 });

    assert.equal(result.emptyAccepted, 2);
    assert.equal(result.emptyGuarded, 0);
    const r1 = db.store.get('timetables/Room_R1_Next');
    assert.deepEqual([r1.weekStart, r1.lessonCount], [W48, 0]);
    const r2 = db.store.get('timetables/Room_R2_Next');
    assert.deepEqual([r2.weekStart, r2.lessonCount], [null, 0], 'stored as the page is');
    assert.deepEqual(changeDocs(db), [], 'nothing is reported (a Next is compared only with the same week)');
    assert.equal(db.store.get('aggregates/freeRooms_Next').weekStart, W48, 'the Next board is not stuck on week 47');
    assert.match(warnings.find(w => w.includes('Room/A102/Next')) || '', /week 2026-11-16 ended, now 2026-11-23/);
});

test('prázdný týden 6: příliš mnoho prázdných stránek naráz (nad max(5, 15 %)) → všechny zůstanou, jedno varování', async (t) => {
    // 10 Actual timetables (1 class, 1 teacher, 8 rooms): the limit is max(5, 1) = 5
    {
        const warnings = warningsOf(t);
        const { store, pages, definitions } = manyRooms(6);
        fakeBakalari(t, { pages, definitions });
        const db = fakeFirestore(store);
        const before = db.store.get('timetables/Room_R1_Actual');
        const result = await run(db, { now: TUE47 });
        assert.equal(result.emptyGuarded, 6);
        assert.equal(result.emptyAccepted ?? 0, 0);
        assert.equal(result.status, 'partial', 'kept snapshots count as not refreshed, as before');
        assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), before);
        const mass = warnings.filter(w => /came back empty after their week ended/.test(w));
        assert.equal(mass.length, 1, warnings.join('\n'));
        assert.match(mass[0], /6 Actual timetables came back empty after their week ended \(limit 5\)/);
    }
    t.mock.restoreAll();
    // exactly at the limit: accepted
    {
        quiet(t);
        const { store, pages, definitions } = manyRooms(5);
        fakeBakalari(t, { pages, definitions });
        const db = fakeFirestore(store);
        const result = await run(db, { now: TUE47 });
        assert.equal(result.emptyAccepted, 5);
        assert.equal(result.emptyGuarded, 0);
        assert.equal(result.status, 'ok');
        assert.equal(db.store.get('timetables/Room_R5_Actual').lessonCount, 0);
    }
});

test('prázdný týden 7: dny volna pokrývají všechny uložené hodiny (i týž týden, před 6:00) → uloží se prázdný s daysOff', async (t) => {
    quiet(t);
    // Monday of week 47 was declared a day off after the snapshot with its lesson was stored
    const store = week47Store({ 'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [N47[0]], W47) });
    fakeBakalari(t, { pages: week47Pages({ 'Actual/Room/R1': page(W47, [], { dayOff: [0] }) }) });
    const db = fakeFirestore(store);
    const result = await run(db, { now: MON47_0559 });
    assert.equal(result.emptyAccepted, 1);
    assert.equal(result.emptyGuarded, 0);
    const room = db.store.get('timetables/Room_R1_Actual');
    assert.deepEqual(room.data, []);
    assert.equal(room.weekStart, W47);
    assert.deepEqual(room.daysOff, [{ day: 0, date: W47, name: '' }]);
    assert.deepEqual(changeDocs(db), [], 'compared, the Monday lesson would be reported as cancelled');
});

test('prázdný týden 8: dny volna nepokrývají všechny uložené hodiny → snímek zůstane', async (t) => {
    quiet(t);
    const store = week47Store({ 'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [N47[0], N47[2]], W47) });
    fakeBakalari(t, { pages: week47Pages({ 'Actual/Room/R1': page(W47, [], { dayOff: [0] }) }) });
    const db = fakeFirestore(store);
    const before = db.store.get('timetables/Room_R1_Actual');
    const result = await run(db, { now: TUE47 });
    assert.equal(result.emptyGuarded, 1);
    assert.equal(result.emptyAccepted ?? 0, 0);
    assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), before);
    assert.deepEqual(changeDocs(db), []);
});

test('prázdný týden 9: stálý rozvrh a snímek bez weekStart → zůstanou', async (t) => {
    quiet(t);
    const store = week47Store({
        'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [A46[0]], W46, { withWeek: false }),
    });
    // the permanent schedules are re-checked in the first run of the day (store: 2026-11-09)
    fakeBakalari(t, { pages: week47Pages({ 'Actual/Room/R1': page(W47, []), 'Permanent/Room/R1': page(null, []) }) });
    const db = fakeFirestore(store);
    const before = { actual: db.store.get('timetables/Room_R1_Actual'), permanent: db.store.get('timetables/Room_R1_Permanent') };
    const result = await run(db, { now: TUE47 });
    assert.equal(result.emptyGuarded, 2);
    assert.equal(result.emptyAccepted ?? 0, 0);
    assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), before.actual);
    assert.deepEqual(db.store.get('timetables/Room_R1_Permanent'), before.permanent);
});

test('prázdný týden 10: po přijatém prázdném týdnu přijdou v témže týdnu hodiny a uložený Next je mezitím týž týden s hodinami → uloží se, žádný dokument změn', async (t) => {
    const db = fakeFirestore(week47Store());
    // Monday 6:00: the empty week is accepted; Bakaláři still shows week 47 as the Next
    const first = await runOn(t, db, week47Pages({ 'Actual/Room/R1': page(W47, []), 'Next/Room/R1': page(W47, [N47[0]]) }), MON47_0600);
    assert.equal(first.result.emptyAccepted, 1);
    const next = db.store.get('timetables/Room_R1_Next');
    assert.deepEqual([next.weekStart, next.lessonCount], [W47, 1]);
    const { result } = await runOn(t, db, week47Pages({ 'Actual/Room/R1': page(W47, [N47[0], N47[2]]) }), TUE47);
    assert.equal(result.emptyAccepted, 0);
    const room = db.store.get('timetables/Room_R1_Actual');
    assert.deepEqual([room.weekStart, room.lessonCount], [W47, 2]);
    assert.deepEqual(changeDocs(db), [],
        'neither the empty snapshot nor the Next of week 47 is a baseline: the Tuesday lesson is not reported as added');
});

test('prázdný týden 11: Actual třídy se stálým rozvrhem se nepřijme (stálý rozvrh by týden zaplnil odpadlými hodinami)', async (t) => {
    const warnings = warningsOf(t);
    const store = initialStore();
    store['timetables/Class_C1_Actual'] = storedDoc('Class', 'C1', 'Actual', A46, W46, { permanent: store['timetables/Class_C1_Permanent'].data });
    fakeBakalari(t, { pages: week47Pages({ 'Actual/Class/C1': page(W47, []) }) });
    const db = fakeFirestore(store);
    const before = db.store.get('timetables/Class_C1_Actual');
    const result = await run(db, { now: TUE47 });
    assert.equal(result.emptyGuarded, 1);
    assert.equal(result.emptyAccepted ?? 0, 0);
    assert.deepEqual(db.store.get('timetables/Class_C1_Actual'), before);
    assert.deepEqual(changeDocs(db), []);
    const lines = warnings.filter(w => w.includes('Class/1.A/Actual'));
    assert.equal(lines.length, 1, lines.join('\n'));
    assert.match(lines[0], /keeping the previous snapshot \(\d+ lessons\), no changes reported$/);
});

test('prázdný týden 12: v noci na pondělí stránka bez hodin s volnem v pondělí, uložený Next tohoto týdne má hodiny → snímek zůstane v obou bězích, nic se nehlásí', async (t) => {
    const db = fakeFirestore(week47Store({
        'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [A46[0]], W46), // Monday only
        'timetables/Room_R1_Next': storedDoc('Room', 'R1', 'Next', [N47[0], N47[2]], W47),
    }));
    const before = db.store.get('timetables/Room_R1_Actual');
    // the Next of week 48 is not published yet (kept as well)
    const pages = week47Pages({ 'Actual/Room/R1': page(W47, [], { dayOff: [0] }), 'Next/Room/R1': page(W48, []) });
    const runs = [];
    for (const now of [MON47_0010, MON47_0020]) runs.push(await runOn(t, db, pages, now));
    assert.deepEqual(changeDocs(db), [], 'stored empty, the next run would have compared the page with this Next: both lessons cancelled');
    assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), before);
    for (const { result, lines } of runs) {
        assert.equal(result.emptyAccepted ?? 0, 0);
        assert.equal(result.emptyGuarded, 2, 'the Actual and the unpublished Next of room A101');
        assert.equal(lines.filter(l => l.includes('Room/A101/Actual: empty page, keeping the previous snapshot')).length, 1);
    }
});

test('prázdný týden 13: po nahlášené změně stránka bez hodin s volnem v pondělí, pak se hodiny vrátí s novou → nahlásí se jen nová hodina', async (t) => {
    const thursday = LESSON(3, 1, 'Fyzika', 'Mgr. Hana Náčrtová', 'A101');
    const db = fakeFirestore(week47Store({ 'timetables/Room_R1_Next': storedDoc('Room', 'R1', 'Next', [N47[0], N47[2]], W47) }));
    const pagesWith = (actual) => week47Pages({ 'Actual/Room/R1': actual, 'Next/Room/R1': page(W48, []) });
    // Monday 0:10: the Tuesday lesson of the Next of week 47 is gone
    await runOn(t, db, pagesWith(page(W47, [N47[0]])), MON47_0010);
    const first = changeDocs(db);
    assert.deepEqual(reported(db, first), [['lesson_removed:1-1']]);
    // 3:00: no lessons, Monday is a day off
    await runOn(t, db, pagesWith(page(W47, [], { dayOff: [0] })), MON47_0300);
    // 3:10: the Monday lesson is back, a Thursday lesson is new
    await runOn(t, db, pagesWith(page(W47, [N47[0], thursday])), MON47_0310);
    const added = changeDocs(db).filter(path => !first.includes(path));
    assert.deepEqual(reported(db, added), [['lesson_added:3-1']], 'the cancelled Tuesday lesson is not reported again');
    assert.equal(db.store.get('timetables/Room_R1_Actual').lessonCount, 2);
});

test('prázdný týden 14: tatáž prázdná stránka podruhé po přijetí (dny volna i skončený týden) → žádný dokument změn, zápis se přeskočí', async (t) => {
    const cases = [
        {
            name: 'days off',
            store: week47Store({ 'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [N47[0]], W47) }),
            actual: page(W47, [], { dayOff: [0] }),
            runs: [MON47_0300, MON47_0310],
        },
        { name: 'week ended', store: week47Store(), actual: page(W47, []), runs: [MON47_0600, TUE47] },
    ];
    for (const { name, store, actual, runs } of cases) {
        const db = fakeFirestore(store);
        const pages = week47Pages({ 'Actual/Room/R1': actual });
        assert.equal((await runOn(t, db, pages, runs[0])).result.emptyAccepted, 1, name);
        const accepted = db.store.get('timetables/Room_R1_Actual');
        const { result, lines } = await runOn(t, db, pages, runs[1]);
        assert.equal(result.emptyAccepted, 0, `${name}: an empty snapshot is not replaced again`);
        assert.equal(result.emptyGuarded, 0, name);
        assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), accepted, `${name}: not written again`);
        assert.ok(lines.some(l => l.includes('⏭️  Room/A101/Actual (No changes, skipped write)')), name);
        assert.deepEqual(changeDocs(db), [], name);
    }
});

test('prázdný týden 15: limit hromadnosti platí i pro Next', async (t) => {
    // 10 Next timetables (1 class, 1 teacher, 8 rooms): the limit is max(5, 1) = 5
    {
        const warnings = warningsOf(t);
        const { store, pages, definitions } = manyRooms(6, 'Next');
        fakeBakalari(t, { pages, definitions });
        const db = fakeFirestore(store);
        const before = db.store.get('timetables/Room_R1_Next');
        const result = await run(db, { now: TUE47 });
        assert.equal(result.emptyGuarded, 6);
        assert.equal(result.emptyAccepted ?? 0, 0);
        assert.equal(result.status, 'partial');
        assert.deepEqual(db.store.get('timetables/Room_R1_Next'), before);
        const mass = warnings.filter(w => /came back empty after their week ended/.test(w));
        assert.equal(mass.length, 1, warnings.join('\n'));
        assert.match(mass[0], /6 Next timetables came back empty after their week ended \(limit 5\)/);
    }
    t.mock.restoreAll();
    // exactly at the limit: accepted
    {
        quiet(t);
        const { store, pages, definitions } = manyRooms(5, 'Next');
        fakeBakalari(t, { pages, definitions });
        const db = fakeFirestore(store);
        const result = await run(db, { now: TUE47 });
        assert.equal(result.emptyAccepted, 5);
        assert.equal(result.emptyGuarded, 0);
        assert.equal(result.status, 'ok');
        const next = db.store.get('timetables/Room_R5_Next');
        assert.deepEqual([next.weekStart, next.lessonCount], [W48, 0]);
    }
});

test('prázdný týden 16: Next tohoto týdne s hodinami se uloží až po přijetí (i u stránky bez data) → další běh s ním neporovnává', async (t) => {
    // Monday 3:00, days off; Bakaláři still shows week 47 as the Next. 3:10: the same empty page.
    {
        const db = fakeFirestore(week47Store({ 'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [N47[0]], W47) }));
        const pages = week47Pages({ 'Actual/Room/R1': page(W47, [], { dayOff: [0] }), 'Next/Room/R1': page(W47, [N47[0]]) });
        assert.equal((await runOn(t, db, pages, MON47_0300)).result.emptyAccepted, 1);
        const next = db.store.get('timetables/Room_R1_Next');
        assert.deepEqual([next.weekStart, next.lessonCount], [W47, 1]);
        const accepted = db.store.get('timetables/Room_R1_Actual');
        await runOn(t, db, pages, MON47_0310);
        assert.deepEqual(changeDocs(db), [], 'compared with this Next, the Monday lesson would be reported as cancelled');
        assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), accepted);
    }
    // Monday 6:00: a page without dates is accepted (stored without a week), the Next of week 47 gets a lesson;
    // Tuesday: the page of week 47 with two lessons
    {
        const db = fakeFirestore(week47Store());
        const undated = '<html><body><h1>Rozvrh</h1></body></html>';
        const first = await runOn(t, db, week47Pages({ 'Actual/Room/R1': undated, 'Next/Room/R1': page(W47, [N47[0]]) }), MON47_0600);
        assert.equal(first.result.emptyAccepted, 1);
        assert.equal(db.store.get('timetables/Room_R1_Actual').weekStart, null);
        await runOn(t, db, week47Pages({ 'Actual/Room/R1': page(W47, [N47[0], N47[2]]) }), TUE47);
        const room = db.store.get('timetables/Room_R1_Actual');
        assert.deepEqual([room.weekStart, room.lessonCount], [W47, 2]);
        assert.deepEqual(changeDocs(db), [], 'compared with the Next of week 47, the Tuesday lesson would be reported as added');
    }
});

// ─── prázdná stránka se nikdy neporovná s uloženým Next ─────────────────────

const TUE46 = new Date('2026-11-10T09:00:00Z');
/** The change documents of one timetable. */
const changeDocsOf = (db, docKey) => changeDocs(db).filter(path => path.startsWith(`changes/${docKey}_`));
/** Days off of a whole week as the prefetch stores them. */
const wholeWeekOff = (weekStart) => [0, 1, 2, 3, 4].map(day => ({ day, date: addDays(weekStart, day), name: '' }));

test('prázdný týden 17: přijatý prázdný týden 46, v pondělí 0:10 týdne 47 prázdná stránka a Next týdne 47 s hodinami → nic se nehlásí, ani když se pak hodiny vrátí', async (t) => {
    const db = fakeFirestore({
        ...initialStore(),
        'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [A45[0]], W45),
        'timetables/Room_R1_Next': storedDoc('Room', 'R1', 'Next', [], W46),
    });
    // Tuesday of week 46: the Actual is really empty, the Next of week 47 has two lessons
    const first = await runOn(t, db, { ...defaultPages(), 'Actual/Room/R1': page(W46, []), 'Next/Room/R1': page(W47, [N47[0], N47[2]]) }, TUE46);
    assert.equal(first.result.emptyAccepted, 1);
    // Monday 0:10: the Actual page of week 47 comes back empty, the Next of week 48 is not published yet
    await runOn(t, db, week47Pages({ 'Actual/Room/R1': page(W47, []), 'Next/Room/R1': page(W48, []) }), MON47_0010);
    assert.deepEqual(changeDocsOf(db, 'Room_R1_Actual'), [], 'compared with the Next of week 47, both lessons would be reported as cancelled');
    let room = db.store.get('timetables/Room_R1_Actual');
    assert.deepEqual([room.weekStart, room.lessonCount], [W47, 0]);
    // 3:00: only the Monday lesson
    await runOn(t, db, week47Pages({ 'Actual/Room/R1': page(W47, [N47[0]]), 'Next/Room/R1': page(W48, []) }), MON47_0300);
    assert.deepEqual(changeDocsOf(db, 'Room_R1_Actual'), [], 'the stored snapshot of week 47 has no lessons and the Next is no baseline: the Tuesday lesson is not reported');
    room = db.store.get('timetables/Room_R1_Actual');
    assert.deepEqual([room.weekStart, room.lessonCount], [W47, 1]);
});

/** A whole school week off (week 46) stored for room A101, its Next of week 47 with two lessons. */
const afterHolidaysStore = () => ({
    ...initialStore(),
    'timetables/Room_R1_Actual': { ...storedDoc('Room', 'R1', 'Actual', [], W46), daysOff: wholeWeekOff(W46) },
    'timetables/Room_R1_Next': storedDoc('Room', 'R1', 'Next', [N47[0], N47[2]], W47),
});

test('prázdný týden 18: po týdnu samého volna prázdná stránka Actual a Next téhož týdne s hodinami → žádný dokument změn', async (t) => {
    const db = fakeFirestore(afterHolidaysStore());
    await runOn(t, db, week47Pages({ 'Actual/Room/R1': page(W47, []), 'Next/Room/R1': page(W48, []) }), MON47_0010);
    assert.deepEqual(changeDocs(db), [], 'compared with the Next of week 47, both lessons would be reported as cancelled');
    const room = db.store.get('timetables/Room_R1_Actual');
    assert.deepEqual([room.weekStart, room.lessonCount], [W47, 0]);
});

test('prázdný týden 19: po týdnu samého volna stránka s hodinami, jedna jiná než v Next téhož týdne → právě jedna změna (proti Next, jako dosud)', async (t) => {
    const db = fakeFirestore(afterHolidaysStore());
    const substituted = { ...N47[2], teacher: 'Mgr. Karel Smyšlený', changeinfo: 'Změna (syntetická)' };
    const { lines } = await runOn(t, db, week47Pages({ 'Actual/Room/R1': page(W47, [N47[0], substituted]), 'Next/Room/R1': page(W48, []) }), MON47_0010);
    assert.deepEqual(reported(db, changeDocs(db)), [['substitution:1-1']]);
    assert.ok(lines.some(l => l.includes("🔔 1 changes detected for A101 (vs. last run's Next of the same week)")), lines.join('\n'));
});

test('prázdný týden 20: třída se stálým rozvrhem po týdnu samého volna, prázdná stránka Actual a Next téhož týdne s hodinami → v tomto běhu žádný dokument změn', async (t) => {
    const db = fakeFirestore({
        ...initialStore(),
        'timetables/Class_C1_Actual': { ...storedDoc('Class', 'C1', 'Actual', [], W46), daysOff: wholeWeekOff(W46) },
        'timetables/Class_C1_Next': storedDoc('Class', 'C1', 'Next', N47, W47),
    });
    // the Next of week 48 has lessons (with no lesson in any class page the run stops before the timetables)
    await runOn(t, db, week47Pages({ 'Actual/Class/C1': page(W47, []), 'Next/Class/C1': page(W48, N47) }), MON47_0010);
    assert.deepEqual(changeDocs(db), [], 'compared with the Next of week 47, every lesson would be reported as cancelled');
    // stored as before: the lessons of the permanent schedule as cancelled ones
    const actual = db.store.get('timetables/Class_C1_Actual');
    assert.equal(actual.weekStart, W47);
    assert.deepEqual(actual.data.map(l => `${l.type}:${l.day}-${l.hour}`), ['removed:0-1', 'removed:0-2', 'removed:1-1']);
});

test('prázdný týden 21: Actual třídy se nepřijme nikdy, ani bez stálého rozvrhu (později uložené odpadlé hodiny by se staly základem týdne)', async (t) => {
    const warnings = warningsOf(t);
    const store = initialStore();
    delete store['timetables/Class_C1_Permanent'];
    store['timetables/Class_C1_Actual'] = storedDoc('Class', 'C1', 'Actual', A46, W46);
    fakeBakalari(t, { pages: week47Pages({ 'Permanent/Class/C1': page(null, []), 'Actual/Class/C1': page(W47, []) }) });
    const db = fakeFirestore(store);
    const before = db.store.get('timetables/Class_C1_Actual');
    const result = await run(db, { now: TUE47 });
    assert.equal(result.emptyGuarded, 1);
    assert.equal(result.emptyAccepted ?? 0, 0);
    assert.deepEqual(db.store.get('timetables/Class_C1_Actual'), before);
    assert.deepEqual(changeDocs(db), []);
    const lines = warnings.filter(w => w.includes('Class/1.A/Actual'));
    assert.equal(lines.length, 1, lines.join('\n'));
    assert.match(lines[0], /keeping the previous snapshot \(\d+ lessons\), no changes reported$/);
});

test('prázdný týden 22: uložený prázdný snímek je z pozdějšího týdne než stránka (stránka se vrátila o týden) → s Next toho týdne se neporovnává', async (t) => {
    const db = fakeFirestore({ ...afterHolidaysStore(), 'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [], W48) });
    const substituted = { ...N47[2], teacher: 'Mgr. Karel Smyšlený', changeinfo: 'Změna (syntetická)' };
    await runOn(t, db, week47Pages({ 'Actual/Room/R1': page(W47, [N47[0], substituted]), 'Next/Room/R1': page(W48, []) }), MON47_0010);
    assert.deepEqual(changeDocs(db), [], 'the stored empty snapshot is of a later week: the Next of week 47 is no baseline');
    const room = db.store.get('timetables/Room_R1_Actual');
    assert.deepEqual([room.weekStart, room.lessonCount], [W47, 2]);
});

test('prázdný týden 23: stránka o týden zpět, bez hodin a s volnem, které pokryje uložené hodiny → snímek pozdějšího týdne zůstane a jeho stránka se pak neporovná s Next', async (t) => {
    const db = fakeFirestore({
        ...initialStore(),
        'timetables/Room_R1_Actual': storedDoc('Room', 'R1', 'Actual', [N47[0]], W47), // Monday only
        'timetables/Room_R1_Next': storedDoc('Room', 'R1', 'Next', [N47[0], N47[2]], W47),
    });
    const before = db.store.get('timetables/Room_R1_Actual');
    // Tuesday of week 46: the page shows week 46 again, without lessons, Monday off
    const first = await runOn(t, db, { ...defaultPages(), 'Actual/Room/R1': page(W46, [], { dayOff: [0] }), 'Next/Room/R1': page(W47, [N47[0], N47[2]]) }, TUE46);
    assert.equal(first.result.emptyAccepted ?? 0, 0);
    assert.deepEqual(db.store.get('timetables/Room_R1_Actual'), before);
    // Monday of week 47, 8:00: the page of the stored week, unchanged
    await runOn(t, db, week47Pages({ 'Actual/Room/R1': page(W47, [N47[0]]), 'Next/Room/R1': page(W48, []) }), new Date('2026-11-16T07:00:00Z'));
    assert.deepEqual(changeDocsOf(db, 'Room_R1_Actual'), [], 'stored empty for week 46, the page of week 47 would have been compared with the Next: the Tuesday lesson cancelled');
});

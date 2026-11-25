// Operational records (contract S4): runs/{auto}, system/health, /api/status.
const test = require('node:test');
const assert = require('node:assert/strict');
const express = require('express');
// Job logs go to stdout, which the test runner shares with its own binary
// messages; keep them out (see test/auth.test.js).
console.log = () => {};
const { createFakeFirestore, stubFirebase, stubModule, listen } = require('./helpers/fake-firestore');

const db = createFakeFirestore();
stubFirebase(db);
let prefetchImpl = async () => ({ success: true, status: 'ok' });
stubModule('backend/prefetch.js', { prefetchAllData: () => prefetchImpl() });

const cron = require('../backend/cron');
const {
    getTrigger, classifyError, classifyPrefetchResult, prefetchCounts, nextHealth, recordRun,
    computeStatus, maxDataAgeMinutes, cleanupOldRuns, runPrefetchJob, failedCleanup,
} = cron;

const quiet = () => { const e = console.error, l = console.log; console.error = console.log = () => {}; return () => { console.error = e; console.log = l; }; };

test('spouštěč běhu z GITHUB_EVENT_NAME / RUN_TRIGGER / terminálu', () => {
    assert.equal(getTrigger({ GITHUB_EVENT_NAME: 'schedule' }, false), 'schedule');
    assert.equal(getTrigger({ GITHUB_EVENT_NAME: 'workflow_dispatch' }, false), 'dispatch');
    assert.equal(getTrigger({ GITHUB_EVENT_NAME: 'push' }, false), 'manual');
    assert.equal(getTrigger({ RUN_TRIGGER: 'cron', GITHUB_EVENT_NAME: 'schedule' }, false), 'cron');
    assert.equal(getTrigger({}, true), 'manual');
    assert.equal(getTrigger({}, false), 'cron');
});

test('výsledek prefetche: nový tvar se status i starý tvar jen se success/error', () => {
    assert.equal(classifyPrefetchResult({ success: true, status: 'ok' }), 'ok');
    assert.equal(classifyPrefetchResult({ success: false, status: 'guard_no_lessons' }), 'guard_no_lessons');
    assert.equal(classifyPrefetchResult({ success: true }), 'ok');
    assert.equal(classifyPrefetchResult({ success: false, error: 'No definitions fetched - check cookie validity' }), 'guard_no_definitions');
    assert.equal(classifyPrefetchResult({ success: false, error: 'No lessons parsed from Bakaláři - timetable not published' }), 'guard_no_lessons');
    assert.equal(classifyPrefetchResult({ success: false, status: 'nonsense' }), 'error');
    assert.equal(classifyPrefetchResult(null), 'error');

    assert.equal(classifyError(new Error('Bakalari login failed after 3 attempts: 500')), 'login_failed');
    assert.equal(classifyError(new Error('connect ETIMEDOUT 1.2.3.4:443')), 'network');
    assert.equal(classifyError(new Error('Cannot read properties of undefined')), 'error');

    assert.deepEqual(prefetchCounts({ success: true, totalRequests: 5, successCount: 4, duration: 9, error: 'x' }), { totalRequests: 5, successCount: 4 });
    assert.deepEqual(prefetchCounts({ stats: { writes: 3 }, totalRequests: 9 }), { writes: 3 });
});

test('částečný běh (partial): platný status, lastSuccessAt se neposune, strict po limitu vrátí neúspěch', () => {
    assert.equal(classifyPrefetchResult({ success: false, status: 'partial', error: '7 of 9 timetables not refreshed' }), 'partial');
    assert.equal(cron.buildRunDoc({ job: 'prefetch', startedAt: new Date(), status: 'partial' }).status, 'partial');

    const ok = nextHealth(null, { status: 'ok', finishedAt: '2026-11-04T08:00:00.000Z', error: null });
    const partial = nextHealth(ok, { status: 'partial', finishedAt: '2026-11-04T08:15:00.000Z', error: '7 of 9 timetables not refreshed' });
    assert.equal(partial.lastSuccessAt, '2026-11-04T08:00:00.000Z');
    assert.equal(partial.lastStatus, 'partial');
    assert.equal(partial.consecutiveFailures, 1);
    assert.equal(partial.lastError, '7 of 9 timetables not refreshed');

    // Wednesday 9:20 Prague: 80 min old → still healthy; 11:01 → stale, with the reason.
    const soon = computeStatus(partial, new Date('2026-11-04T09:20:00.000Z'));
    assert.equal(soon.isHealthy, true);
    assert.equal(soon.lastStatus, 'partial');
    const late = computeStatus(partial, new Date('2026-11-04T10:01:00.000Z'));
    assert.equal(late.isHealthy, false);
    assert.equal(late.error, '7 of 9 timetables not refreshed');
});

test('system/health: lastSuccessAt se posune JEN při skutečném úspěchu', () => {
    const ok = nextHealth(null, { status: 'ok', finishedAt: '2026-11-04T08:00:00.000Z', error: null });
    assert.equal(ok.lastSuccessAt, '2026-11-04T08:00:00.000Z');
    assert.equal(ok.consecutiveFailures, 0);

    const guard = nextHealth(ok, { status: 'guard_no_definitions', finishedAt: '2026-11-04T08:15:00.000Z', error: 'No definitions' });
    assert.equal(guard.lastSuccessAt, '2026-11-04T08:00:00.000Z', 'pojistka není úspěch');
    assert.equal(guard.lastRunAt, '2026-11-04T08:15:00.000Z');
    assert.equal(guard.lastStatus, 'guard_no_definitions');
    assert.equal(guard.consecutiveFailures, 1);
    assert.equal(guard.lastError, 'No definitions');

    const again = nextHealth(guard, { status: 'network', finishedAt: '2026-11-04T08:30:00.000Z', error: 'ETIMEDOUT' });
    assert.equal(again.consecutiveFailures, 2);
    assert.equal(nextHealth(again, { status: 'ok', finishedAt: '2026-11-04T08:45:00.000Z' }).consecutiveFailures, 0);
});

test('CHYBA (opraveno): běh s pojistkou „0 definic“ dřív zapsal lastSuccess = teď', async () => {
    const restore = quiet();
    try {
        prefetchImpl = async () => ({ success: true, status: 'ok', totalRequests: 3, successCount: 3 });
        const first = await runPrefetchJob({ trigger: 'schedule' });
        assert.equal(first.run.status, 'ok');
        const successAt = db._get('system/health').lastSuccessAt;
        assert.ok(successAt);

        // Old-shape guard result (prefetch.js before S4): no `status` field.
        prefetchImpl = async () => ({ success: false, definitionsCount: 0, error: 'No definitions fetched - check cookie validity' });
        const guarded = await runPrefetchJob({ trigger: 'dispatch' });
        assert.equal(guarded.run.status, 'guard_no_definitions');
        assert.equal(db._get('system/health').lastSuccessAt, successAt);
        assert.equal(db._get('system/health').consecutiveFailures, 1);

        prefetchImpl = async () => { throw new Error('Bakalari login failed after 3 attempts: 401'); };
        const failed = await runPrefetchJob({ trigger: 'schedule' });
        assert.equal(failed.run.status, 'login_failed');
        assert.match(failed.run.error, /login failed/);
        assert.equal(db._get('system/health').consecutiveFailures, 2);

        const runs = db._docs('runs').filter(r => r.job === 'prefetch');
        assert.deepEqual(runs.map(r => r.status), ['ok', 'guard_no_definitions', 'login_failed']);
        assert.deepEqual(runs.map(r => r.trigger), ['schedule', 'dispatch', 'schedule']);
        for (const r of runs) {
            assert.equal(typeof r.durationMs, 'number');
            assert.ok(Date.parse(r.finishedAt) >= Date.parse(r.startedAt));
        }
    } finally {
        restore();
    }
});

test('záznam běhu nikdy neshodí úlohu, ani když Firestore selže', async () => {
    const restore = quiet();
    try {
        const broken = { collection: () => ({ add: async () => { throw new Error('UNAVAILABLE'); } }) };
        const run = await recordRun({ job: 'notify', startedAt: new Date(), status: 'ok' }, { db: broken });
        assert.equal(run.job, 'notify');
    } finally {
        restore();
    }
});

test('úklid smaže jen runs starší 30 dní a nahlásí selhání pomocných funkcí', async () => {
    const now = new Date('2026-11-04T10:00:00Z');
    const local = createFakeFirestore({
        'runs/a': { startedAt: '2026-10-01T10:00:00.000Z' },
        'runs/b': { startedAt: '2026-10-10T10:00:00.000Z' },
        'runs/c': { startedAt: '2026-11-04T09:00:00.000Z' },
    });
    const restore = quiet();
    try {
        assert.deepEqual(await cleanupOldRuns(30, { db: local, now }), { deleted: 1, errors: 0 });
    } finally {
        restore();
    }
    assert.deepEqual(local._paths('runs').sort(), ['runs/b', 'runs/c']);

    assert.deepEqual(failedCleanup([{ deleted: 1, errors: 0 }]), {});
    assert.equal(failedCleanup([{ deleted: 0, errors: 1, error: 'index missing' }]).status, 'error');
});

test('stáří dat: ve školní den 6–18 h pražského času limit 120 min, jinak 12 h', () => {
    // Wednesday 2026-11-04, CET (UTC+1)
    assert.equal(maxDataAgeMinutes(new Date('2026-11-04T09:00:00Z')), 120);   // 10:00
    assert.equal(maxDataAgeMinutes(new Date('2026-11-04T04:30:00Z')), 720);   // 5:30
    assert.equal(maxDataAgeMinutes(new Date('2026-11-04T17:00:00Z')), 720);   // 18:00
    assert.equal(maxDataAgeMinutes(new Date('2026-11-07T09:00:00Z')), 720);   // Saturday

    const now = new Date('2026-11-04T09:00:00Z');
    const at = (minAgo) => new Date(now.getTime() - minAgo * 60000).toISOString();

    const fresh = computeStatus({ lastSuccessAt: at(60), lastStatus: 'ok' }, now);
    assert.equal(fresh.isHealthy, true);
    assert.equal(fresh.dataAgeMin, 60);
    assert.equal(fresh.lastSuccessAt, at(60));

    const stale = computeStatus({ lastSuccessAt: at(130), lastStatus: 'network', lastError: 'ETIMEDOUT', consecutiveFailures: 5 }, now);
    assert.equal(stale.isHealthy, false);
    assert.equal(stale.consecutiveFailures, 5);
    assert.equal(stale.lastError, 'ETIMEDOUT');

    // The same 130 min on a Saturday morning is fine.
    const saturday = new Date('2026-11-07T09:00:00Z');
    assert.equal(computeStatus({ lastSuccessAt: new Date(saturday.getTime() - 130 * 60000).toISOString() }, saturday).isHealthy, true);

    const never = computeStatus(null, now);
    assert.equal(never.isHealthy, false);
    assert.equal(never.dataAgeMin, null);

    // Until the first S4 run only the legacy system/prefetchStatus exists.
    const legacy = computeStatus(null, now, { isHealthy: true, lastSuccess: at(30), lastRun: at(30) });
    assert.equal(legacy.isHealthy, true);
    assert.equal(legacy.dataAgeMin, 30);
});

test('/api/status: klient dostane 200 i se zastaralými daty, monitor s ?strict=1 dostane 503', async () => {
    db._store.set('system/health', { lastSuccessAt: new Date(Date.now() - 13 * 3600 * 1000).toISOString(), lastStatus: 'network' });
    const app = express();
    app.use('/api', require('../routes/status'));
    const { base, close } = await listen(app);
    try {
        const plain = await fetch(base + '/api/status');
        assert.equal(plain.status, 200);
        const body = await plain.json();
        assert.equal(body.isHealthy, false);
        assert.ok(body.dataAgeMin >= 13 * 60);

        assert.equal((await fetch(base + '/api/status?strict=1')).status, 503);

        db._store.set('system/health', { lastSuccessAt: new Date(Date.now() - 5 * 60000).toISOString(), lastStatus: 'ok' });
        const healthy = await fetch(base + '/api/status?strict=1');
        assert.equal(healthy.status, 200);
        assert.equal((await healthy.json()).isHealthy, true);
    } finally {
        await close();
    }
});

test('/api/status: CDN ho drží nejvýš 30 s (2 čtení Firestore na dotaz), prohlížeč vždy znovu; chyba se necachuje', async () => {
    db._store.set('system/health', { lastSuccessAt: new Date(Date.now() - 5 * 60000).toISOString(), lastStatus: 'ok' });
    const app = express();
    app.use('/api', require('../routes/status'));
    const { base, close } = await listen(app);
    const CACHED = 'public, max-age=0, s-maxage=30';
    try {
        assert.equal((await fetch(base + '/api/status')).headers.get('cache-control'), CACHED);
        assert.equal((await fetch(base + '/api/status?strict=1')).headers.get('cache-control'), CACHED);
        db._store.set('system/health', { lastSuccessAt: new Date(Date.now() - 13 * 3600 * 1000).toISOString(), lastStatus: 'network' });
        const stale = await fetch(base + '/api/status?strict=1');
        assert.equal(stale.status, 503);
        assert.equal(stale.headers.get('cache-control'), CACHED, 'a stale answer is as true 30 s later');

        // Firestore unreachable: not a fact worth keeping for anyone.
        const realCollection = db.collection;
        const restore = quiet();
        db.collection = () => { throw new Error('synthetic Firestore outage'); };
        try {
            for (const p of ['/api/status', '/api/status?strict=1']) {
                const r = await fetch(base + p);
                assert.ok(r.status >= 500, p);
                assert.equal(r.headers.get('cache-control'), 'no-store', p);
            }
        } finally {
            db.collection = realCollection;
            restore();
        }
    } finally {
        await close();
    }
});

// ─── HTTP cron: sběr v procesu a odeslání změn ──────────────────────────────

test('HTTP cron: po běhu ok i partial se uložené změny hned odešlou, po výpadku ne', async () => {
    // A partial run stores the changes of the timetables it did download, in one
    // batch with their snapshots, so they are as real as those of a full run
    // and nothing else would send them before the next run. A run that stored
    // nothing (guard, login, network, error) has nothing new to send; changes
    // still pending from before are left to the separate notification job.
    const TT = { type: 'Class', id: 'ZL', name: '1.A', scheduleType: 'Actual' };
    db._store.set('users/watcher', {
        tokens: ['t-watch'],
        watchedKeys: ['Class_ZL_Actual'],
        preferences: { watchedTimetables: [{ ...TT, groupFilters: ['all'] }] },
    });
    db._store.set('system/migrations', { watchIndexV1: true, watchIndexV2: true });
    const pending = () => db._store.set('changes/c-http', {
        timetable: TT, weekStart: '2026-11-09', timestamp: '2026-11-09T07:00:00.000Z', sent: false,
        changes: [{ type: 'lesson_removed', day: 0, dayName: 'Po', hour: 2, lesson: { subject: 'Fyzika', teacher: 'K. Malá', room: 'B1', group: '' } }],
    });
    const restore = quiet();
    const warn = console.warn;
    console.warn = () => {};
    try {
        for (const [status, sends] of [['ok', true], ['partial', true], ['guard_no_definitions', false], ['guard_no_lessons', false],
            ['login_failed', false], ['network', false], ['error', false]]) {
            pending();
            prefetchImpl = async () => ({ success: status === 'ok', status, totalRequests: 8, errorCount: status === 'ok' ? 0 : 6 });
            const outcome = await cron.triggerManualPrefetch();
            assert.equal(outcome.run.status, status);
            assert.equal(outcome.run.trigger, 'http');
            assert.equal(db._get('changes/c-http').sent, sends, status);
            assert.equal(db._get('changes/c-http').sentToDevices, sends ? 1 : undefined, status);
            assert.equal(cron.isPrefetchRunning(), false);
        }
        // a partial run does not count as fresh data
        prefetchImpl = async () => ({ success: true, status: 'ok' });
        await cron.triggerManualPrefetch();
        const successAt = db._get('system/health').lastSuccessAt;
        prefetchImpl = async () => ({ success: false, status: 'partial', error: '6 of 8 timetables not refreshed' });
        await cron.triggerManualPrefetch();
        assert.equal(db._get('system/health').lastSuccessAt, successAt);
        assert.equal(db._get('system/health').lastStatus, 'partial');
    } finally {
        console.warn = warn;
        restore();
        for (const p of ['users/watcher', 'changes/c-http']) db._store.delete(p);
    }
});

// On Vercel the CDN answers repeated /api/status requests for 30 s
// (s-maxage); behind nginx and Cloudflare nothing does (Cloudflare caches no
// path without a file extension), and every open tab asks every 2 minutes.
test('/api/status na vlastním serveru: proces drží stav 30 s jako CDN Vercelu (2 čtení Firestore na 30 s), chybu ne', async () => {
    const status = require('../routes/status');
    const saved = { NODE_ENV: process.env.NODE_ENV, VERCEL: process.env.VERCEL };
    db._store.set('system/health', { lastSuccessAt: new Date(Date.now() - 5 * 60000).toISOString(), lastStatus: 'ok' });
    const realCollection = db.collection;
    let reads = 0;
    db.collection = (...args) => { reads++; return realCollection.apply(db, args); };
    const app = express();
    app.use('/api', status);
    const { base, close } = await listen(app);
    try {
        process.env.NODE_ENV = 'production';
        delete process.env.VERCEL;
        status.resetCache();
        for (let i = 0; i < 5; i++) assert.equal((await fetch(base + '/api/status')).status, 200);
        assert.equal(reads, 2, 'one getStatus (health + legacy) for five requests');
        // the HTTP code still follows ?strict=1, from the same cached status
        db._store.set('system/health', { lastSuccessAt: new Date(Date.now() - 13 * 3600 * 1000).toISOString(), lastStatus: 'network' });
        assert.equal((await fetch(base + '/api/status?strict=1')).status, 200, 'the cached answer (at most 30 s old)');
        assert.equal(reads, 2);

        // 30 s later it is read again
        const t0 = Date.now();
        const s1 = await status.cachedStatus(process.env, t0 + 31000);
        assert.equal(s1.isHealthy, false);
        assert.equal(reads, 4);

        // an error is never kept
        status.resetCache();
        const restore = quiet();
        db.collection = () => { throw new Error('synthetic Firestore outage'); };
        try {
            assert.equal((await fetch(base + '/api/status')).status, 500);
        } finally {
            restore();
            db.collection = (...args) => { reads++; return realCollection.apply(db, args); };
        }
        assert.equal((await fetch(base + '/api/status')).status, 200, 'read again after the failure');

        // on Vercel (its CDN caches) and outside production every request reads
        process.env.VERCEL = '1';
        const before = reads;
        await fetch(base + '/api/status');
        await fetch(base + '/api/status');
        assert.equal(reads, before + 4);
    } finally {
        db.collection = realCollection;
        for (const [k, v] of Object.entries(saved)) { if (v === undefined) delete process.env[k]; else process.env[k] = v; }
        status.resetCache();
        await close();
    }
});

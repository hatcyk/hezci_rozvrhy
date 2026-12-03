// Scheduler runner (backend/scheduler.js): lock, timeout, notifications step,
// clean stop. spawn and timers are injected, so no real script starts and
// nothing touches the network.
require('./helpers/no-network');
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { EventEmitter } = require('node:events');
const { createScheduler, isSchedulerEnabled } = require('../backend/scheduler');

const MIN = 60 * 1000;
const flush = () => new Promise((resolve) => setImmediate(resolve));

// Fake clock with a timer queue; advance(ms) fires due timers in order.
function fakeClock(startIso) {
    let now = Date.parse(startIso);
    let nextId = 1;
    const timers = new Map();
    return {
        now: () => new Date(now),
        setTimer(fn, ms) { const id = nextId++; timers.set(id, { fn, at: now + ms }); return id; },
        clearTimer(id) { timers.delete(id); },
        pending: () => [...timers.values()].map((t) => t.at - now),
        setNow(ms) { now = ms; },
        fireNext() {
            const due = [...timers.entries()].sort((a, b) => a[1].at - b[1].at)[0];
            timers.delete(due[0]);
            due[1].fn();
        },
        async advance(ms) {
            const target = now + ms;
            for (;;) {
                const due = [...timers.entries()].filter(([, t]) => t.at <= target).sort((a, b) => a[1].at - b[1].at)[0];
                if (!due) break;
                now = due[1].at;
                timers.delete(due[0]);
                due[1].fn();
                await flush();
            }
            now = target;
            await flush();
        },
    };
}

function fakeSpawn() {
    const calls = [];
    const spawn = (command, args, options) => {
        const child = new EventEmitter();
        child.stdout = new EventEmitter();
        child.stderr = new EventEmitter();
        child.signals = [];
        child.kill = (signal) => { child.signals.push(signal); return true; };
        child.finish = (code, signal = null) => child.emit('exit', code, signal);
        calls.push({ command, args, options, child });
        return child;
    };
    spawn.calls = calls;
    return spawn;
}

function makeScheduler(overrides = {}) {
    const clock = fakeClock('2026-12-03T16:59:00Z'); // 17:59 CET
    const spawn = fakeSpawn();
    const lines = [];
    const scheduler = createScheduler({
        spawn,
        now: clock.now,
        setTimer: clock.setTimer,
        clearTimer: clock.clearTimer,
        log: (line) => lines.push(line),
        ...overrides,
    });
    return { scheduler, clock, spawn, lines };
}

test('zapnutí jen s RUN_SCHEDULER=1 a mimo Vercel', () => {
    assert.equal(isSchedulerEnabled({ RUN_SCHEDULER: '1' }), true);
    assert.equal(isSchedulerEnabled({}), false);
    assert.equal(isSchedulerEnabled({ RUN_SCHEDULER: '0' }), false);
    assert.equal(isSchedulerEnabled({ RUN_SCHEDULER: 'true' }), false);
    assert.equal(isSchedulerEnabled({ RUN_SCHEDULER: '1', VERCEL: '1' }), false);
    assert.equal(isSchedulerEnabled({ RUN_SCHEDULER: '1', VERCEL: 'true' }), false);
});

test('start naplánuje první běh na 18:07 (8 minut od 17:59)', async () => {
    const { scheduler, clock, spawn } = makeScheduler();
    scheduler.start();
    assert.deepEqual(clock.pending(), [8 * MIN]);
    await clock.advance(8 * MIN);
    assert.equal(spawn.calls.length, 1);
    assert.match(path.basename(spawn.calls[0].args[0]), /^run-prefetch\.js$/);
    scheduler.stop();
});

test('po úspěšném sběru (kód 0) se spustí notifikace, po chybě ne', async () => {
    const { scheduler, spawn } = makeScheduler();
    const first = scheduler.runCycle();
    assert.equal(spawn.calls.length, 1);
    spawn.calls[0].child.finish(0);
    await flush();
    assert.equal(spawn.calls.length, 2);
    assert.match(path.basename(spawn.calls[1].args[0]), /^process-notifications\.js$/);
    spawn.calls[1].child.finish(0);
    await first;

    const second = scheduler.runCycle();
    spawn.calls[2].child.finish(1);
    await second;
    assert.equal(spawn.calls.length, 3, 'po chybě sběru se notifikace nespouští');
});

test('běh se nesmí překrýt: druhý pokus se přeskočí a hlásí se to v logu', async () => {
    const { scheduler, spawn, lines } = makeScheduler();
    const first = scheduler.runCycle();
    const second = scheduler.runCycle();
    await second;
    assert.equal(spawn.calls.length, 1);
    assert.ok(lines.some((l) => l.startsWith('[plánovač]') && /přeskakuji/.test(l)), lines.join('\n'));
    spawn.calls[0].child.finish(1);
    await first;
    assert.equal(scheduler.isRunning(), false);
});

test('běh delší než 20 minut dostane SIGTERM a po 10 s SIGKILL', async () => {
    const { scheduler, clock, spawn } = makeScheduler();
    const run = scheduler.runCycle();
    await clock.advance(19 * MIN);
    assert.deepEqual(spawn.calls[0].child.signals, []);
    await clock.advance(1 * MIN + 1);
    assert.deepEqual(spawn.calls[0].child.signals, ['SIGTERM']);
    await clock.advance(10 * 1000);
    assert.deepEqual(spawn.calls[0].child.signals, ['SIGTERM', 'SIGKILL']);
    spawn.calls[0].child.finish(null, 'SIGKILL');
    await run;
    assert.equal(scheduler.isRunning(), false);
});

test('podproces, který po SIGTERM skončí, už nedostane SIGKILL', async () => {
    const { scheduler, clock, spawn } = makeScheduler();
    const run = scheduler.runCycle();
    await clock.advance(20 * MIN + 1);
    spawn.calls[0].child.finish(null, 'SIGTERM');
    await run;
    await clock.advance(60 * 1000);
    assert.deepEqual(spawn.calls[0].child.signals, ['SIGTERM']);
});

test('časovač vystřelený těsně před slotem nespustí běh dvakrát (počká na slot)', async () => {
    const { scheduler, clock, spawn } = makeScheduler();
    scheduler.start(); // slot 18:07:00
    clock.setNow(Date.parse('2026-12-03T17:06:59.999Z')); // 18:06:59.999 CET
    clock.fireNext();
    await flush();
    assert.equal(spawn.calls.length, 0, 'předčasné spuštění nesmí startovat sběr');
    await clock.advance(1);
    assert.equal(spawn.calls.length, 1);
    assert.match(path.basename(spawn.calls[0].args[0]), /^run-prefetch\.js$/);
    scheduler.stop();
});

test('všechny řádky z plánovače i z podprocesů mají prefix [plánovač]', async () => {
    const { scheduler, spawn, lines } = makeScheduler();
    const run = scheduler.runCycle();
    spawn.calls[0].child.stdout.emit('data', Buffer.from('Prefetch status: ok\nhotovo\n'));
    spawn.calls[0].child.finish(1);
    await run;
    assert.ok(lines.length >= 2);
    for (const line of lines) assert.ok(line.startsWith('[plánovač]'), line);
    assert.ok(lines.some((l) => l.includes('Prefetch status: ok')));
});

test('stop při SIGTERM: zruší časovač, ukončí běžící podproces a čeká na jeho konec', async () => {
    const { scheduler, clock, spawn } = makeScheduler();
    scheduler.start();
    await clock.advance(8 * MIN);
    const child = spawn.calls[0].child;
    let stopped = false;
    const stopping = scheduler.stop().then(() => { stopped = true; });
    assert.deepEqual(child.signals, ['SIGTERM']);
    await flush();
    assert.equal(stopped, false, 'stop čeká, dokud podproces neskončí');
    await clock.advance(10 * 1000);
    assert.deepEqual(child.signals, ['SIGTERM', 'SIGKILL']);
    child.finish(null, 'SIGKILL');
    await stopping;
    assert.equal(stopped, true);
    assert.equal(clock.pending().length, 0, 'žádný další běh se nenaplánuje');
});

test('stop bez běžícího podprocesu skončí hned a zruší naplánovaný běh', async () => {
    const { scheduler, clock, spawn } = makeScheduler();
    scheduler.start();
    await scheduler.stop();
    await clock.advance(60 * MIN);
    assert.equal(spawn.calls.length, 0);
});

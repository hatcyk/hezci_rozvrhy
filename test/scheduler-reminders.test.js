// Reminder tick of the built-in scheduler (backend/scheduler.js): every minute
// on weekdays 7:00-17:59 Prague time, one run at a time, quiet on success.
require('./helpers/no-network');
const test = require('node:test');
const assert = require('node:assert/strict');
const { EventEmitter } = require('node:events');
const { createReminderScheduler, isReminderDue, areRemindersEnabled } = require('../backend/scheduler');

const MIN = 60 * 1000;
const flush = () => new Promise((resolve) => setImmediate(resolve));

function fakeClock(startIso) {
    let now = Date.parse(startIso);
    let nextId = 1;
    const timers = new Map();
    return {
        now: () => new Date(now),
        setTimer(fn, ms) { const id = nextId++; timers.set(id, { fn, at: now + ms }); return id; },
        clearTimer(id) { timers.delete(id); },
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
    const spawn = (command, args) => {
        const child = new EventEmitter();
        child.stderr = new EventEmitter();
        child.signals = [];
        child.kill = (signal) => { child.signals.push(signal); child.emit('exit', null, signal); return true; };
        child.finish = (code) => child.emit('exit', code, null);
        calls.push({ args, child });
        return child;
    };
    spawn.calls = calls;
    return spawn;
}

test('isReminderDue: weekdays 7:00-17:59 Prague time only', () => {
    assert.equal(isReminderDue(new Date('2026-12-17T06:00:00Z')), true);   // Thu 7:00 CET
    assert.equal(isReminderDue(new Date('2026-12-17T16:59:00Z')), true);   // Thu 17:59
    assert.equal(isReminderDue(new Date('2026-12-17T05:59:00Z')), false);  // Thu 6:59
    assert.equal(isReminderDue(new Date('2026-12-17T17:00:00Z')), false);  // Thu 18:00
    assert.equal(isReminderDue(new Date('2026-12-19T09:00:00Z')), false);  // Saturday
    assert.equal(isReminderDue(new Date('2026-06-17T05:00:00Z')), true);   // summer time: 7:00 CEST
});

test('areRemindersEnabled: with the scheduler, unless RUN_REMINDERS=0', () => {
    assert.equal(areRemindersEnabled({ RUN_SCHEDULER: '1' }), true);
    assert.equal(areRemindersEnabled({ RUN_SCHEDULER: '1', RUN_REMINDERS: '0' }), false);
    assert.equal(areRemindersEnabled({}), false);
    assert.equal(areRemindersEnabled({ RUN_SCHEDULER: '1', VERCEL: '1' }), false);
});

test('runs the reminder script once a minute in school hours, quietly', async () => {
    const clock = fakeClock('2026-12-17T08:00:30Z'); // Thu 9:00:30 CET
    const spawn = fakeSpawn();
    const lines = [];
    const s = createReminderScheduler({ spawn, now: clock.now, setTimer: clock.setTimer, clearTimer: clock.clearTimer, log: (l) => lines.push(l) });
    s.start();
    await clock.advance(30 * 1000);
    assert.equal(spawn.calls.length, 1);
    assert.match(spawn.calls[0].args[0], /send-lesson-reminders\.js$/);
    spawn.calls[0].child.finish(0);
    await flush();
    await clock.advance(MIN);
    assert.equal(spawn.calls.length, 2);
    spawn.calls[1].child.finish(0);
    await flush();
    assert.deepEqual(lines, [], 'no log line for a successful run');
    await s.stop();
    await clock.advance(5 * MIN);
    assert.equal(spawn.calls.length, 2, 'nothing after stop');
});

test('skips a minute while the previous run is alive, kills a hung run, logs a failure', async () => {
    const clock = fakeClock('2026-12-17T08:00:59Z');
    const spawn = fakeSpawn();
    const lines = [];
    const s = createReminderScheduler({ spawn, now: clock.now, setTimer: clock.setTimer, clearTimer: clock.clearTimer, log: (l) => lines.push(l), timeoutMs: 90 * 1000 });
    s.start();
    await clock.advance(1000);
    assert.equal(spawn.calls.length, 1);
    await clock.advance(MIN);
    assert.equal(spawn.calls.length, 1, 'previous run still alive');
    await clock.advance(30 * 1000); // timeout at 90 s
    assert.deepEqual(spawn.calls[0].child.signals, ['SIGTERM']);
    assert.ok(lines.some(l => /běží déle/.test(l)));
    await clock.advance(30 * 1000);
    assert.equal(spawn.calls.length, 2);
    spawn.calls[1].child.stderr.emit('data', 'boom\n');
    spawn.calls[1].child.finish(1);
    await flush();
    assert.ok(lines.some(l => /selhal \(kód 1\): boom/.test(l)));
    await s.stop();
});

test('no runs outside school hours', async () => {
    const clock = fakeClock('2026-12-19T09:00:00Z'); // Saturday
    const spawn = fakeSpawn();
    const s = createReminderScheduler({ spawn, now: clock.now, setTimer: clock.setTimer, clearTimer: clock.clearTimer, log: () => {} });
    s.start();
    await clock.advance(10 * MIN);
    assert.equal(spawn.calls.length, 0);
    await s.stop();
});

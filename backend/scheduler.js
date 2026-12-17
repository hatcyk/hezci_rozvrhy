/**
 * Built-in scheduler for the self-hosted server (RUN_SCHEDULER=1).
 *
 * Runs scripts/run-prefetch.js as a separate child process on the same
 * timetable as deploy/hestia/crontab.hestia, then scripts/process-notifications.js.
 * Times are Europe/Prague wall-clock times (timezone-manager.js).
 */

const path = require('node:path');
const childProcess = require('node:child_process');
const { StringDecoder } = require('node:string_decoder');
const { formatPragueTime, getPragueUtcOffsetHours } = require('./timezone-manager');

const MINUTE_MS = 60 * 1000;
const ROOT = path.join(__dirname, '..');
const PREFETCH_TIMEOUT_MS = 20 * MINUTE_MS;
const KILL_GRACE_MS = 10 * 1000;
const LOG_PREFIX = '[plánovač]';

/**
 * Prague wall-clock fields of an instant: hour, minute, ISO weekday (1 = Monday).
 */
function pragueFields(instant) {
    const [hour, minute, isoDay] = formatPragueTime(instant, 'H m i').split(' ').map(Number);
    return { hour, minute, isoDay };
}

/**
 * Does the crontab fire at this instant? Weekdays 6:00-17:59 every 15 minutes;
 * otherwise at :07 of every hour on weekdays outside 6-17 and on weekends.
 */
function isDue(instant) {
    const { hour, minute, isoDay } = pragueFields(instant);
    const schoolDay = isoDay <= 5;
    if (schoolDay && hour >= 6 && hour <= 17) return minute % 15 === 0;
    return minute === 7;
}

/**
 * The second pass through a repeated wall-clock hour after the autumn switch
 * (02:xx CET after 02:xx CEST): cron runs such a job once, so it is skipped.
 */
function isRepeatedHour(instant) {
    const earlier = new Date(instant.getTime() - 60 * MINUTE_MS);
    const sameWallClock = formatPragueTime(earlier, 'yyyy-MM-dd HH:mm') === formatPragueTime(instant, 'yyyy-MM-dd HH:mm');
    return sameWallClock && getPragueUtcOffsetHours(earlier) !== getPragueUtcOffsetHours(instant);
}

/**
 * The first run time strictly after `from`, in whole minutes.
 * Walks minute by minute in UTC, so the spring gap is skipped and the autumn
 * repeat is handled by isRepeatedHour; the longest gap is about one hour.
 * @param {Date} [from]
 * @returns {Date}
 */
function nextRun(from = new Date()) {
    const MAX_MINUTES = 8 * 24 * 60; // a week is always enough
    let t = Math.floor(from.getTime() / MINUTE_MS) * MINUTE_MS + MINUTE_MS;
    for (let i = 0; i < MAX_MINUTES; i++, t += MINUTE_MS) {
        const instant = new Date(t);
        if (isDue(instant) && !isRepeatedHour(instant)) return instant;
    }
    throw new Error('nextRun: no run found within a week');
}

/**
 * Enabled by RUN_SCHEDULER=1, never on Vercel (its functions do not live long enough).
 */
function isSchedulerEnabled(env = process.env) {
    return env.RUN_SCHEDULER === '1' && !env.VERCEL;
}

/**
 * The scheduler: one run at a time (sběr, then notifikace after a successful sběr),
 * each child process killed after PREFETCH_TIMEOUT_MS, every line logged with the
 * [plánovač] prefix. spawn, timers and log are injectable for the tests.
 */
function createScheduler({
    spawn = childProcess.spawn,
    now = () => new Date(),
    setTimer = setTimeout,
    clearTimer = clearTimeout,
    log = console.log,
    timeoutMs = PREFETCH_TIMEOUT_MS,
    scriptsDir = path.join(ROOT, 'scripts'),
} = {}) {
    const say = (text) => log(`${LOG_PREFIX} ${text}`);
    let running = false;
    let child = null;
    let timer = null;
    let stopped = false;

    // SIGTERM first; SIGKILL only if the child is still alive KILL_GRACE_MS later.
    function terminate(proc) {
        proc.kill('SIGTERM');
        const grace = setTimer(() => proc.kill('SIGKILL'), KILL_GRACE_MS);
        proc.once('exit', () => clearTimer(grace));
    }

    function runScript(name) {
        return new Promise((resolve) => {
            const proc = spawn(process.execPath, [path.join(scriptsDir, name)], {
                cwd: ROOT,
                stdio: ['ignore', 'pipe', 'pipe'],
                env: { ...process.env, RUN_TRIGGER: 'cron' },
            });
            child = proc;
            const killer = setTimer(() => {
                say(`${name} běží déle než ${timeoutMs / MINUTE_MS} min, ukončuji`);
                terminate(proc);
            }, timeoutMs);

            const forward = (stream) => {
                const decoder = new StringDecoder('utf8');
                let rest = '';
                stream.on('data', (chunk) => {
                    rest += decoder.write(chunk);
                    let at;
                    while ((at = rest.indexOf('\n')) >= 0) {
                        const line = rest.slice(0, at).replace(/\r$/, '');
                        rest = rest.slice(at + 1);
                        if (line) say(`${name}: ${line}`);
                    }
                });
            };
            forward(proc.stdout);
            forward(proc.stderr);

            const done = (code, signal) => {
                clearTimer(killer);
                if (child === proc) child = null;
                say(`${name} skončil (${signal ? `signál ${signal}` : `kód ${code}`})`);
                resolve(code);
            };
            proc.once('exit', done);
            proc.once('error', (error) => {
                say(`${name} se nespustil: ${error.message}`);
                done(null, null);
            });
        });
    }

    async function runCycle() {
        if (running) {
            say('předchozí běh ještě neskončil, přeskakuji');
            return;
        }
        running = true;
        try {
            say('spouštím sběr z Bakalářů');
            const code = await runScript('run-prefetch.js');
            if (code === 0 && !stopped) {
                await runScript('process-notifications.js');
            } else if (code !== 0) {
                say('sběr nebyl úspěšný, notifikace se nespouštějí');
            }
        } finally {
            running = false;
        }
    }

    function scheduleNext() {
        if (stopped) return;
        const at = nextRun(now());
        say(`další běh v ${formatPragueTime(at, 'yyyy-MM-dd HH:mm')} (pražský čas)`);
        armTimer(at);
    }

    // A timer that fires before its slot (clock granularity) only re-arms;
    // running there would start the same slot twice.
    function armTimer(at) {
        timer = setTimer(() => {
            timer = null;
            if (stopped) return;
            if (now().getTime() < at.getTime()) {
                armTimer(at);
                return;
            }
            runCycle().catch((error) => say(`chyba běhu: ${error.message}`));
            scheduleNext();
        }, Math.max(0, at.getTime() - now().getTime()));
    }

    function start() {
        stopped = false;
        scheduleNext();
    }

    async function stop() {
        stopped = true;
        if (timer !== null) {
            clearTimer(timer);
            timer = null;
        }
        const proc = child;
        if (!proc) return;
        say('zastavuji, ukončuji běžící sběr');
        await new Promise((resolve) => {
            proc.once('exit', resolve);
            terminate(proc);
        });
    }

    return { start, stop, runCycle, isRunning: () => running };
}

/**
 * Lesson reminders are due every minute on weekdays 7:00-17:59 Prague time
 * (deploy/hestia/crontab.hestia: "* 7-17 * * 1-5").
 */
function isReminderDue(instant) {
    const { hour, isoDay } = pragueFields(instant);
    return isoDay <= 5 && hour >= 7 && hour <= 17;
}

const REMINDER_TIMEOUT_MS = 50 * 1000;

/**
 * Minute tick for scripts/send-lesson-reminders.js, next to the prefetch
 * scheduler. Without it the reminders depended on an external cron hitting
 * /api/cron/lesson-reminders, and a server without that cron sent none.
 * A reminder is claimed in Firestore before it is sent (notification-tracker.js),
 * so an external cron running as well does not send it twice.
 * One run at a time; only failures and timeouts are logged (a line per minute would flood the log).
 */
function createReminderScheduler({
    spawn = childProcess.spawn,
    now = () => new Date(),
    setTimer = setTimeout,
    clearTimer = clearTimeout,
    log = console.log,
    timeoutMs = REMINDER_TIMEOUT_MS,
    scriptsDir = path.join(ROOT, 'scripts'),
} = {}) {
    const say = (text) => log(`${LOG_PREFIX} ${text}`);
    const SCRIPT = 'send-lesson-reminders.js';
    let child = null;
    let timer = null;
    let stopped = false;

    function runOnce() {
        if (child) return Promise.resolve(null); // previous minute still running
        return new Promise((resolve) => {
            const proc = spawn(process.execPath, [path.join(scriptsDir, SCRIPT)], {
                cwd: ROOT,
                stdio: ['ignore', 'ignore', 'pipe'],
                env: { ...process.env, RUN_TRIGGER: 'cron' },
            });
            child = proc;
            let errText = '';
            if (proc.stderr) proc.stderr.on('data', (chunk) => { if (errText.length < 2000) errText += String(chunk); });
            const killer = setTimer(() => {
                say(`${SCRIPT} běží déle než ${Math.round(timeoutMs / 1000)} s, ukončuji`);
                proc.kill('SIGTERM');
            }, timeoutMs);
            const done = (code) => {
                clearTimer(killer);
                if (child === proc) child = null;
                if (code !== 0) say(`${SCRIPT} selhal (kód ${code})${errText ? `: ${errText.trim().split('\n').pop()}` : ''}`);
                resolve(code);
            };
            proc.once('exit', done);
            proc.once('error', (error) => { errText = error.message; done(null); });
        });
    }

    function arm() {
        if (stopped) return;
        const at = Math.floor(now().getTime() / MINUTE_MS) * MINUTE_MS + MINUTE_MS;
        timer = setTimer(() => {
            timer = null;
            if (stopped) return;
            if (now().getTime() >= at && isReminderDue(new Date(at))) runOnce();
            arm();
        }, Math.max(0, at - now().getTime()));
    }

    return {
        start() { stopped = false; arm(); },
        async stop() {
            stopped = true;
            if (timer !== null) { clearTimer(timer); timer = null; }
            const proc = child;
            if (!proc) return;
            await new Promise((resolve) => { proc.once('exit', resolve); proc.kill('SIGTERM'); });
        },
        runOnce,
        isRunning: () => !!child,
    };
}

/** Reminders run with the scheduler unless RUN_REMINDERS=0 (e.g. an external cron sends them). */
function areRemindersEnabled(env = process.env) {
    return isSchedulerEnabled(env) && env.RUN_REMINDERS !== '0';
}

module.exports = { nextRun, isSchedulerEnabled, createScheduler, isReminderDue, createReminderScheduler, areRemindersEnabled };

// Files for the Hestia hosting (deploy/hestia/, DEPLOYMENT.md chapter 4): the
// cron lines run the real scripts with the Node version of package.json, keep
// to the schedule the app expects (/api/status counts school hours 6-18 h),
// survive the Hestia panel (no %, no backticks) and are the same lines the
// documentation shows. The env template names only variables the code reads.
// A command is also run for real against a temporary copy (fake flock and
// node script, nothing leaves this machine).
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const ROOT = path.join(__dirname, '..');
const DIR = path.join(ROOT, 'deploy', 'hestia');
const APP = '/home/UZIVATEL/web/rozvrhy.baratslab.eu/private/nodeapp';
const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, 'package.json'), 'utf8'));

/** The job lines of crontab.hestia: { fields: [m, h, dom, mon, dow], command, line }. */
function cronJobs() {
    return fs.readFileSync(path.join(DIR, 'crontab.hestia'), 'utf8').split('\n')
        .filter((l) => l.trim() && !l.trim().startsWith('#'))
        .map((line) => {
            const parts = line.trim().split(/\s+/);
            return { fields: parts.slice(0, 5), command: parts.slice(5).join(' '), line: line.trim() };
        });
}

/** Values a cron field allows (numbers, *, ranges, lists, steps). */
function expand(field, min, max) {
    const values = new Set();
    for (const part of field.split(',')) {
        const [range, stepText] = part.split('/');
        const step = stepText === undefined ? 1 : Number(stepText);
        assert.ok(Number.isInteger(step) && step > 0, `step in ${field}`);
        let [lo, hi] = range === '*' ? [min, max] : range.split('-').map(Number);
        if (hi === undefined) hi = stepText === undefined ? lo : max;
        assert.ok(Number.isInteger(lo) && Number.isInteger(hi) && lo >= min && hi <= max && lo <= hi, `${field} within ${min}-${max}`);
        for (let v = lo; v <= hi; v += step) values.add(v);
    }
    return values;
}

/** How many times the job starts in each hour of a week: runs[dow][hour]. */
function runsPerHour(fields) {
    const [m, h, dom, mon, dow] = fields;
    assert.equal(dom, '*');
    assert.equal(mon, '*');
    const minutes = expand(m, 0, 59).size;
    const hours = expand(h, 0, 23);
    const days = expand(dow, 0, 6);
    return [0, 1, 2, 3, 4, 5, 6].map((d) => Array.from({ length: 24 }, (_, hour) => (days.has(d) && hours.has(hour) ? minutes : 0)));
}

const sum = (a, b) => a.map((row, d) => row.map((n, hour) => n + b[d][hour]));
const SCRIPT_RE = /\/opt\/nodejs\/(\d+)\/bin\/node scripts\/([\w-]+\.js) /;

test('crontab.hestia: každá úloha spouští skutečný skript s Node z engines, se zámkem a logem v private/', () => {
    const jobs = cronJobs();
    assert.ok(jobs.length >= 6, `${jobs.length} úloh`);
    const engines = /^(\d+)\./.exec(pkg.engines.node)[1];
    const locks = new Map();
    for (const { fields, command, line } of jobs) {
        assert.equal(fields.length, 5, line);
        const m = SCRIPT_RE.exec(command);
        assert.ok(m, `${line}: /opt/nodejs/<verze>/bin/node scripts/<skript>.js`);
        assert.equal(m[1], engines, `${line}: Node ${engines} podle package.json`);
        assert.ok(fs.existsSync(path.join(ROOT, 'scripts', m[2])), `scripts/${m[2]} neexistuje`);
        const expected = `cd ${APP} && RUN_TRIGGER=cron /usr/bin/flock -n ../cron-`;
        assert.ok(command.startsWith(expected), `${line}\n  má začínat: ${expected}`);
        const lock = /flock -n (\S+)/.exec(command)[1];
        const log = / >> (\.\.\/logs\/cron-[\w-]+\.log) 2>&1$/.exec(command);
        assert.ok(log, `${line}: log do ../logs (private/logs)`);
        // one lock per script: two prefetch lines share one, two scripts never do
        assert.ok(!locks.has(lock) || locks.get(lock) === m[2], `${lock} pro ${m[2]} i ${locks.get(lock)}`);
        locks.set(lock, m[2]);
        // the Hestia panel refuses backticks and newlines; % is a newline for cron
        assert.doesNotMatch(line, /[`%]/, line);
        assert.doesNotMatch(command, /\$HOME|~\//, 'absolutní cesta (panel Hestie a cron bez proměnných)');
    }
    // every job of package.json that a scheduler has to start is there
    const scheduled = ['prefetch', 'process-notifications', 'lesson-reminders', 'cleanup']
        .map((name) => /node (scripts\/[\w-]+\.js)/.exec(pkg.scripts[name])[1].replace('scripts/', ''));
    assert.deepEqual([...new Set(locks.values())].sort(), scheduled.sort());
});

test('crontab.hestia: sběr 4× za hodinu ve školní hodiny (Po–Pá 6–17:59), jinak 1×; notifikace, upomínky a úklid', () => {
    const jobs = cronJobs();
    const of = (script) => jobs.filter((j) => SCRIPT_RE.exec(j.command)[2] === script).map((j) => runsPerHour(j.fields));
    const total = (list) => list.reduce(sum);

    // the same hours as maxDataAgeMinutes() in backend/cron.js
    const prefetch = total(of('run-prefetch.js'));
    for (let d = 0; d < 7; d++) {
        for (let hour = 0; hour < 24; hour++) {
            const school = d >= 1 && d <= 5 && hour >= 6 && hour < 18;
            assert.equal(prefetch[d][hour], school ? 4 : 1, `den ${d}, ${hour} h`);
        }
    }
    const school15 = jobs.find((j) => j.command.includes('run-prefetch.js') && j.fields[0] === '*/15');
    assert.ok(school15, 'každých 15 minut (0, 15, 30, 45)');

    const notify = total(of('process-notifications.js'));
    assert.ok(notify.every((row) => row.every((n) => n === 12)), 'notifikace každých 5 minut, celý týden');

    const reminders = total(of('send-lesson-reminders.js'));
    for (let d = 0; d < 7; d++) {
        for (let hour = 0; hour < 24; hour++) {
            const on = d >= 1 && d <= 5 && hour >= 7 && hour <= 17;
            assert.equal(reminders[d][hour], on ? 60 : 0, `upomínky: den ${d}, ${hour} h`);
        }
    }
    const cleanup = total(of('cleanup.js'));
    assert.ok(cleanup.every((row) => row.reduce((a, b) => a + b) === 1), 'úklid jednou denně');
});

test('crontab.hestia: příkaz z panelu proběhne v sh (cd, proměnná, flock, node, log)', (t) => {
    if (spawnSync('sh', ['-c', 'true']).status !== 0) return t.skip('sh není k dispozici');
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'hestia-cron-'));
    try {
        const app = path.join(tmp, 'private', 'nodeapp');
        fs.mkdirSync(path.join(app, 'scripts'), { recursive: true });
        fs.mkdirSync(path.join(tmp, 'private', 'logs'));
        // stand-ins: the script records how it was started, flock just runs its command
        fs.writeFileSync(path.join(app, 'scripts', 'run-prefetch.js'),
            "console.log(JSON.stringify({ cwd: process.cwd(), trigger: process.env.RUN_TRIGGER })); console.error('stderr line');");
        const flock = path.join(tmp, 'flock');
        fs.writeFileSync(flock, '#!/bin/sh\n[ "$1" = -n ] || exit 64\nshift\n: > "$1" || exit 65\nshift\nexec "$@"\n', { mode: 0o755 });
        const job = cronJobs().find((j) => j.command.includes('run-prefetch.js'));
        const command = job.command
            .replace(APP, app)
            .replace('/usr/bin/flock', flock)
            .replace(/\/opt\/nodejs\/\d+\/bin\/node/, process.execPath);
        // cron: /bin/sh, PATH=/usr/bin:/bin, started in HOME
        const r = spawnSync('/bin/sh', ['-c', command], { cwd: tmp, env: { PATH: '/usr/bin:/bin', HOME: tmp }, encoding: 'utf8' });
        assert.equal(r.status, 0, r.stdout + r.stderr);
        const log = fs.readFileSync(path.join(tmp, 'private', 'logs', 'cron-prefetch.log'), 'utf8').split('\n');
        assert.deepEqual(JSON.parse(log[0]), { cwd: fs.realpathSync(app), trigger: 'cron' });
        assert.equal(log[1], 'stderr line', 'stderr goes to the same log');
        assert.ok(fs.existsSync(path.join(tmp, 'private', 'cron-prefetch.lock')), 'lock in private/');
    } finally {
        fs.rmSync(tmp, { recursive: true, force: true });
    }
});

test('DEPLOYMENT.md kapitola 4 ukazuje přesně řádky z crontab.hestia', () => {
    const doc = fs.readFileSync(path.join(ROOT, 'DEPLOYMENT.md'), 'utf8');
    const chapter = doc.slice(doc.indexOf('\n## 4. '));
    assert.ok(chapter.length > 1000, 'kapitola 4');
    for (const { line } of cronJobs()) assert.ok(chapter.includes(`\n${line}\n`), `chybí v kapitole 4:\n${line}`);
});

test('deploy/hestia/env.example: jen proměnné, které kód čte, bez skutečných hodnot', () => {
    const src = fs.readFileSync(path.join(DIR, 'env.example'), 'utf8');
    // the Node server and, for the lines the switch writes (4.13), the settings of the Rust server
    const code = ['index.js', 'backend', 'routes', 'scripts', 'server-rs/src/bootstrap.rs', 'server-rs/src/config.rs'].flatMap(function list(rel) {
        const abs = path.join(ROOT, rel);
        if (fs.statSync(abs).isFile()) return [fs.readFileSync(abs, 'utf8')];
        return fs.readdirSync(abs).flatMap((f) => list(path.join(rel, f)));
    }).join('\n');
    const names = [...src.matchAll(/^#?\s*([A-Z][A-Z0-9_]+)=/gm)].map((m) => m[1]);
    assert.ok(names.length >= 8, names.join(' '));
    for (const name of names) assert.ok(code.includes(name), `${name}: kód tuto proměnnou nečte`);
    // set (uncommented) for this server
    const set = Object.fromEntries([...src.matchAll(/^([A-Z][A-Z0-9_]+)=(.*)$/gm)].map((m) => [m[1], m[2]]));
    assert.equal(set.TRUST_PROXY, 'cloudflare');
    // private/firebase-service-account.json: outside the checkout, relative to private/nodeapp
    assert.equal(set.FIREBASE_SERVICE_ACCOUNT_PATH, '../firebase-service-account.json', 'klíč v private/, mimo checkout');
    for (const name of ['BAKALARI_USERNAME', 'BAKALARI_PASSWORD', 'ADMIN_SECRET']) assert.equal(set[name], "'...'", `${name}: jen zástupná hodnota`);
    // set by the hosting's ecosystem.config.js, or not used on this server
    for (const name of ['NODE_ENV', 'HOST', 'PORT', 'CRON_SECRET', 'DEBUG', 'FIREBASE_SERVICE_ACCOUNT', 'GITHUB_DISPATCH_TOKEN']) {
        assert.equal(set[name], undefined, `${name} se tu nenastavuje`);
    }
    // not ignored by .gitignore (.env.* is) and no deployment address inside (test/domain.test.js scans deploy/)
    assert.doesNotMatch(src, /baratslab\.eu|vercel\.app/);
});

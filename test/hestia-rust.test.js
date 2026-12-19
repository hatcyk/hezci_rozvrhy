const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const net = require('net');
const http = require('http');
const { spawnSync } = require('child_process');

// The scripts that move a deployment on the hosting to the Rust server (deploy/hestia/
// rust-*.sh, start.sh), run for real in a throw-away copy of the hosting's layout. Only the
// outside world is replaced: pm2, the two servers, the Rust tools and the export are small
// stand-ins that do what `control/<name>` files tell them, so every failure of the real
// thing can be played and the undo of the switch is seen to work.

const ROOT = path.join(__dirname, '..');
const HESTIA = path.join(ROOT, 'deploy', 'hestia');
const has = (cmd) => spawnSync('sh', ['-c', `command -v ${cmd}`]).status === 0;
const usable = process.platform !== 'win32' && ['bash', 'jq', 'curl', 'tar', 'python3'].every(has);
const opts = { skip: usable ? false : 'needs bash, jq, curl, tar and python3' };

const STUB_SERVER = `#!/usr/bin/env node
const http = require('http'); const fs = require('fs'); const path = require('path');
if (process.argv[2] === '--version') { console.log('lepsi-rozvrh-server 0.0.0 (stand-in)'); process.exit(0); }
const control = (name, fallback) => { try { return fs.readFileSync(path.join(process.env.STUB_CONTROL, name), 'utf8').trim(); } catch { return fallback; } };
if (control('server', 'ok') === 'crash') { console.error('stand-in: the server crashes at start'); process.exit(1); }
fs.appendFileSync(path.join(process.env.STUB_CONTROL, 'server.starts'), JSON.stringify({
    db: process.env.DATABASE_PATH || null, cwd: process.cwd(), port: process.env.PORT,
    scheduler: process.env.RUN_SCHEDULER === undefined ? null : process.env.RUN_SCHEDULER,
    nodeEnv: process.env.NODE_ENV || null, arenas: process.env.MALLOC_ARENA_MAX || null,
    envFile: fs.readFileSync('.env', 'utf8') }) + '\\n');
const authorised = (req) => req.headers.authorization === 'Bearer stand-in-id-token' && control('server', 'ok') !== 'rejects-tokens';
http.createServer((req, res) => {
    const send = (code, body) => { res.writeHead(code, { 'Content-Type': 'application/json' }); res.end(JSON.stringify(body)); };
    const url = req.url.split('?')[0];
    if (url === '/api/status') return send(200, { isHealthy: true, lastSuccessAt: null });
    if (url === '/') { res.writeHead(200, { 'Content-Type': 'text/html' }); return res.end('<script type="module" src="js/app.js?v=1"></script>'); }
    if (url === '/js/app.js') return send(200, {});
    if (url === '/api/auth' && req.method === 'POST') return send(200, { token: 'stand-in-custom-token', userId: 'anon-stand-in' });
    if (url.startsWith('/api/data/') || url.startsWith('/api/favorites/')) {
        if (!authorised(req)) return send(401, { error: 'Unauthorized' });
        if (url === '/api/data/definitions') return send(200, { classes: [{ id: '1 A', name: '1.A' }], teachers: [], rooms: [] });
        return send(200, {});
    }
    send(404, {});
}).listen(Number(process.env.PORT), '127.0.0.1');
process.on('SIGTERM', () => process.exit(0));
process.on('SIGINT', () => process.exit(0));
`;

// The old server: answers like the Node server, and (as the real index.js) refuses to run
// on a deployment that was moved.
const STUB_NODE_SERVER = `
const fs = require('fs'); const http = require('http'); const path = require('path');
if (/^SERVER_IMPL=rust$/m.test(fs.readFileSync('.env', 'utf8'))) { console.error('moved'); process.exit(1); }
if (fs.existsSync(path.join(process.env.STUB_CONTROL, 'node-crash'))) process.exit(1);
fs.appendFileSync(path.join(process.env.STUB_CONTROL, 'node.starts'), 'x\\n');
http.createServer((req, res) => {
    const url = req.url.split('?')[0];
    if (url === '/api/status') { res.writeHead(200, { 'Content-Type': 'application/json' }); return res.end('{"isHealthy":true}'); }
    res.writeHead(404); res.end();
}).listen(Number(process.env.PORT), '127.0.0.1');
process.on('SIGTERM', () => process.exit(0));
`;

const STUB_EXPORT = `
const fs = require('fs'); const path = require('path');
const code = (() => { try { return Number(fs.readFileSync(path.join(process.env.STUB_CONTROL, 'export'), 'utf8')); } catch { return 0; } })();
if (code) { console.error('stand-in: the export fails'); process.exit(code); }
fs.writeFileSync(process.argv[2], '{"format":"stand-in"}\\n', { flag: 'wx', mode: 0o600 });
console.log('users: 2');
`;

// One shell stand-in for the Rust tools; \`control/<tool>\` holds the exit code to play.
const stubTool = (name, body) => `#!/bin/sh
code="$(cat "$STUB_CONTROL/${name}" 2>/dev/null || echo 0)"
echo "${name} $* db=$DATABASE_PATH scheduler=$RUN_SCHEDULER" >> "$STUB_CONTROL/calls"
${body}
`;
const STUB_IMPORT = stubTool('import_firestore', `case "$*" in
    --help) exit 0 ;;
    *--dry-run*) echo "Total: read 2, written 0 (dry run)"; exit 0 ;;
    *--check*--only*) code="$(cat "$STUB_CONTROL/check_only" 2>/dev/null || echo 0)"
        if [ "$code" = 3 ]; then printf 'Different (2, up to 20 listed):\\n  definitions/current: lastUpdate\\n  timetables/Class_1A_Actual: data[0].teacher, lastUpdate\\n'; else printf 'Different (1, up to 20 listed):\\n  definitions/current: lastUpdate\\n'; code=3; fi
        exit "$code" ;;
    *--check*) code="$(cat "$STUB_CONTROL/check" 2>/dev/null || echo 0)"; echo "Total: 2 equal"; exit "$code" ;;
    *--from-file*) [ "$code" = 0 ] || exit "$code"; mkdir -p "$(dirname "$DATABASE_PATH")"; echo db > "$DATABASE_PATH"; echo wal > "$DATABASE_PATH-wal"; echo "Total: read 2, written 2"; exit 0 ;;
esac
exit 2`);
const STUB_PREFETCH = stubTool('run_prefetch', `status="$(cat "$STUB_CONTROL/prefetch_status" 2>/dev/null || echo ok)"
echo "Prefetch status: $status (trigger manual, 1.0 s)"
exit 0`);
const STUB_PUSH = stubTool('check_push', 'echo "Accepted by FCM: 1"; exit "$code"');

// pm2 as the scripts use it, for the one process, started through \`npm start\`'s command with the
// port of the hosting. It behaves as pm2 6 does on the server: a stop ends the watch of files (the
// hosting restarts the application when restart.txt changes), a restart does not start the watch
// again, and neither does a start of a process that exists. Only a process created from the
// configuration watches.
const STUB_PM2 = `#!/bin/sh
pidfile="$STUB_CONTROL/pm2.pid"
stop() { [ -f "$pidfile" ] && kill "$(cat "$pidfile")" 2>/dev/null; rm -f "$pidfile"; return 0; }
run() {
    ( cd "$STUB_APP" && PORT="$(cat "$STUB_CONTROL/port")" NODE_ENV=production exec sh deploy/hestia/start.sh >> "$STUB_CONTROL/app.log" 2>&1 ) &
    echo $! > "$pidfile"
}
known() { [ -f "$STUB_CONTROL/pm2.process" ] && [ "$1" = "$(cat "$STUB_CONTROL/pm2.name")" ]; }
echo "pm2 $*" >> "$STUB_CONTROL/calls"
case "$1" in
    describe) known "$2" ;;
    stop) stop; echo off > "$STUB_CONTROL/pm2.watch" ;;
    restart) known "$2" || exit 1; stop; sleep 0.2; run ;;
    delete) known "$2" || exit 1; stop; rm -f "$STUB_CONTROL/pm2.process" "$STUB_CONTROL/pm2.watch" ;;
    start) [ -f "$2" ] && [ "$3" = "--only" ] && [ "$4" = "$(cat "$STUB_CONTROL/pm2.name")" ] && grep -q "$4" "$2" || exit 1
        stop; sleep 0.2
        if ! known "$4"; then : > "$STUB_CONTROL/pm2.process"; echo on > "$STUB_CONTROL/pm2.watch"; fi
        run ;;
    *) exit 1 ;;
esac
`;

function freePort() {
    return new Promise((resolve, reject) => {
        const server = net.createServer();
        server.once('error', reject);
        server.listen(0, '127.0.0.1', () => { const { port } = server.address(); server.close(() => resolve(port)); });
    });
}

function get(url) {
    return new Promise((resolve) => {
        // no kept-alive connection: the servers behind the port are restarted between requests
        http.get(url, { agent: false }, (res) => { res.resume(); res.on('end', () => resolve(res.statusCode)); }).on('error', () => resolve(0));
    });
}

async function waitFor(check, what) {
    for (let i = 0; i < 100; i++) {
        if (await check()) return;
        await new Promise((r) => setTimeout(r, 100));
    }
    assert.fail(`timed out: ${what}`);
}

/** A copy of the hosting's layout with the stand-ins; the old server is running. */
async function deployment(t) {
    const base = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'hestia-rust-')));
    const priv = path.join(base, 'web', 'example.test', 'private');
    const app = path.join(priv, 'nodeapp');
    const control = path.join(base, 'control');
    const bin = path.join(base, 'bin');
    for (const dir of [path.join(app, 'deploy', 'hestia'), path.join(app, 'public'), path.join(app, 'scripts'), path.join(priv, 'logs'), control, bin, path.join(base, 'build')]) {
        fs.mkdirSync(dir, { recursive: true });
    }
    for (const file of fs.readdirSync(HESTIA).filter((f) => f.endsWith('.sh'))) {
        fs.copyFileSync(path.join(HESTIA, file), path.join(app, 'deploy', 'hestia', file));
        fs.chmodSync(path.join(app, 'deploy', 'hestia', file), 0o755);
    }
    const port = await freePort();
    const stagingPort = await freePort();
    fs.writeFileSync(path.join(app, 'package.json'), fs.readFileSync(path.join(ROOT, 'package.json')));
    fs.writeFileSync(path.join(app, 'public', 'index.html'), '<script>window.firebaseConfig = {\n apiKey: "stand-in-key",\n};</script>');
    fs.writeFileSync(path.join(app, 'index.js'), STUB_NODE_SERVER);
    fs.writeFileSync(path.join(app, 'scripts', 'export-firestore.js'), STUB_EXPORT);
    fs.writeFileSync(path.join(app, '.env'), `PORT=${port}\nNODE_ENV=production\nBAKALARI_PASSWORD='#x'\nRUN_SCHEDULER=1`, { mode: 0o600 });
    fs.writeFileSync(path.join(control, 'port'), String(port));
    fs.writeFileSync(path.join(control, 'pm2.name'), 'example.test');
    fs.writeFileSync(path.join(bin, 'pm2'), STUB_PM2, { mode: 0o755 });
    // the configuration of the hosting: outside git, next to the application
    const ecosystem = path.join(app, 'ecosystem.config.js');
    fs.writeFileSync(ecosystem, "module.exports = { apps: [{ name: 'example.test', script: '.hestia/start.sh', watch: ['restart.txt'] }] };\n");

    const env = {
        ...process.env,
        PATH: `${bin}:${process.env.PATH}`,
        STUB_CONTROL: control,
        STUB_APP: app,
        SMOKE_ID_TOKEN: 'stand-in-id-token',
        STAGING_PORT: String(stagingPort),
        RUST_START_WAIT: '6',
        NODE_START_WAIT: '20',
    };
    delete env.DATABASE_PATH; delete env.SERVER_IMPL; delete env.PORT; delete env.NODE_ENV; delete env.MALLOC_ARENA_MAX;

    const d = {
        base, priv, app, control, env, port, stagingPort,
        run(script, ...args) {
            const result = spawnSync('bash', [path.join(app, 'deploy', 'hestia', script), ...args], { env, encoding: 'utf8', timeout: 120000 });
            return { code: result.status, out: `${result.stdout}${result.stderr}` };
        },
        play(name, value) { fs.writeFileSync(path.join(control, name), String(value)); },
        calls() { try { return fs.readFileSync(path.join(control, 'calls'), 'utf8').trim().split('\n'); } catch { return []; } },
        starts(name) { try { return fs.readFileSync(path.join(control, `${name}.starts`), 'utf8').trim().split('\n'); } catch { return []; } },
        envFile() { return fs.readFileSync(path.join(app, '.env'), 'utf8'); },
        status() { return get(`http://127.0.0.1:${port}/api/status`); },
        diagnose() { const read = (f) => { try { return fs.readFileSync(path.join(control, f), 'utf8'); } catch { return '(none)'; } }; return `calls:\n${read('calls')}\napp.log:\n${read('app.log')}`; },
        pm2(...args) { return spawnSync(path.join(bin, 'pm2'), args, { env, encoding: 'utf8' }); },
        ecosystem,
        /** 'on' while pm2 would restart the application on a change of restart.txt. */
        watch() { try { return fs.readFileSync(path.join(control, 'pm2.watch'), 'utf8').trim(); } catch { return 'none'; } },
        /** tar + checksum of a build made of the stand-ins, as the workflow makes it. */
        archive({ commit = 'abc123def4567890', without = [] } = {}) {
            const build = fs.mkdtempSync(path.join(base, 'build', 'b-'));
            const tools = { server: STUB_SERVER, import_firestore: STUB_IMPORT, check_push: STUB_PUSH, run_prefetch: STUB_PREFETCH, cleanup: stubTool('cleanup', 'exit "$code"') };
            for (const [name, source] of Object.entries(tools)) if (!without.includes(name)) fs.writeFileSync(path.join(build, name), source, { mode: 0o755 });
            fs.writeFileSync(path.join(build, 'BUILD'), `commit=${commit}\nbuilt=2026-12-18T10:00:00Z\n`);
            const file = path.join(build, 'server.tar.gz');
            const tar = spawnSync('tar', ['-czf', file, '-C', build, ...fs.readdirSync(build).filter((f) => f !== 'server.tar.gz')]);
            assert.equal(tar.status, 0, String(tar.stderr));
            const sum = spawnSync('sh', ['-c', `(sha256sum "${file}" 2>/dev/null || shasum -a 256 "${file}") | cut -d' ' -f1`], { encoding: 'utf8' }).stdout.trim();
            fs.writeFileSync(`${file}.sha256`, `${sum}  server.tar.gz\n`);
            return file;
        },
    };
    t.after(() => {
        d.pm2('stop', 'example.test');
        fs.rmSync(base, { recursive: true, force: true });
    });
    d.pm2('start', ecosystem, '--only', 'example.test');
    await waitFor(async () => (await d.status()) === 200, 'the old server starts');
    assert.equal(d.watch(), 'on');
    fs.rmSync(path.join(control, 'calls'), { force: true });
    return d;
}

const installed = (d) => { const r = d.run('rust-install.sh', d.archive()); assert.equal(r.code, 0, r.out); return r; };
const dataDir = (d) => path.join(d.priv, 'data');
const leftovers = (d) => fs.readdirSync(d.priv).filter((f) => /^(rehearsal-|firestore-export)/.test(f));

test('npm start: the Node server unless the last SERVER_IMPL line of .env says rust', opts, async (t) => {
    const d = await deployment(t);
    installed(d);
    const which = (envText) => {
        fs.writeFileSync(path.join(d.app, '.env'), envText);
        const probe = path.join(d.base, 'probe.sh');
        fs.writeFileSync(probe, '#!/bin/sh\necho RUST\n', { mode: 0o755 });
        fs.writeFileSync(path.join(d.app, 'index.js'), 'console.log("NODE")');
        const r = spawnSync('sh', [path.join(d.app, 'deploy', 'hestia', 'start.sh')], { env: { ...d.env, RUST_SERVER_BIN: probe }, encoding: 'utf8', cwd: os.tmpdir() });
        return r.stdout.trim();
    };
    d.pm2('stop', 'example.test');
    assert.equal(which('PORT=1\n'), 'NODE');
    assert.equal(which('SERVER_IMPL=rust\n'), 'RUST');
    assert.equal(which('A=1\nSERVER_IMPL=rust'), 'RUST', 'no newline at the end');
    assert.equal(which('SERVER_IMPL="rust"  # moved\r\n'), 'RUST', 'quotes, a comment, CRLF');
    assert.equal(which('SERVER_IMPL=rust\nSERVER_IMPL=node\n'), 'NODE', 'the last line counts, as for dotenv');
    assert.equal(which('SERVER_IMPL=rusty\n'), 'NODE');
    assert.equal(which('# SERVER_IMPL=rust\nXSERVER_IMPL=rust\n'), 'NODE');
    // package.json really starts through the launcher
    assert.equal(JSON.parse(fs.readFileSync(path.join(ROOT, 'package.json'), 'utf8')).scripts.start, 'sh deploy/hestia/start.sh');
});

test('start-rust.sh: without an installed build it says so and does not spin', opts, () => {
    const script = fs.readFileSync(path.join(HESTIA, 'start-rust.sh'), 'utf8');
    assert.match(script, /sleep 30/);
    const r = spawnSync('sh', ['-c', `sed 's/sleep 30/sleep 0/' "${path.join(HESTIA, 'start-rust.sh')}" | RUST_SERVER_BIN=/nonexistent/server sh -s`], { encoding: 'utf8', cwd: ROOT });
    assert.equal(r.status, 1);
    assert.match(r.stderr, /is missing: install a build/);
});

test('rust-install.sh: checks the archive, installs it as current and keeps three builds', opts, async (t) => {
    const d = await deployment(t);
    const first = installed(d);
    assert.match(first.out, /commit=abc123def4567890/);
    assert.match(first.out, /still runs the Node server/);
    const current = () => fs.readlinkSync(path.join(d.priv, 'rust', 'current'));
    assert.match(current(), /^releases\/\d{8}-\d{6}-abc123def456$/);
    assert.equal(spawnSync(path.join(d.priv, 'rust', 'current', 'server'), ['--version'], { encoding: 'utf8' }).stdout.trim(), 'lepsi-rozvrh-server 0.0.0 (stand-in)');

    // a damaged copy, a missing checksum, an archive that is something else: nothing changes
    const damaged = d.archive();
    fs.appendFileSync(damaged, 'x');
    assert.match(d.run('rust-install.sh', damaged).out, /does not match its checksum/);
    const unsigned = d.archive();
    fs.rmSync(`${unsigned}.sha256`);
    assert.match(d.run('rust-install.sh', unsigned).out, /\.sha256 is missing/);
    const partial = d.archive({ without: ['check_push'] });
    const refused = d.run('rust-install.sh', partial);
    assert.equal(refused.code, 1);
    assert.match(refused.out, /has no 'check_push'/);
    assert.equal(fs.readdirSync(path.join(d.priv, 'rust', 'releases')).length, 1, 'no half-installed build is left');

    const before = current();
    for (const commit of ['1111111111111111', '2222222222222222', '3333333333333333']) {
        await new Promise((r) => setTimeout(r, 1100)); // the directory name has the second
        assert.equal(d.run('rust-install.sh', d.archive({ commit })).code, 0);
    }
    const releases = fs.readdirSync(path.join(d.priv, 'rust', 'releases')).sort();
    assert.equal(releases.length, 3, releases.join(' '));
    assert.ok(!releases.includes(path.basename(before)), 'the oldest build went');
    assert.match(current(), /-333333333333$/);
    assert.equal(await d.status(), 200, 'the running server was not touched');
});

test('rust-switch.sh: refuses without --confirm, without a build, and on an already moved deployment', opts, async (t) => {
    const d = await deployment(t);
    assert.match(d.run('rust-switch.sh').out, /Run the rehearsal first/);
    const noBuild = d.run('rust-switch.sh', '--confirm');
    assert.equal(noBuild.code, 1);
    assert.match(noBuild.out, /no build of the Rust server is installed/);
    assert.match(noBuild.out, /NOT SWITCHED\. Nothing was changed\./);
    installed(d);
    fs.appendFileSync(path.join(d.app, '.env'), '\nDATABASE_PATH=/somewhere.db\n');
    assert.match(d.run('rust-switch.sh', '--confirm').out, /already has DATABASE_PATH/);
    assert.equal(await d.status(), 200, 'the old server keeps running');
    assert.ok(!d.calls().some((c) => c.startsWith('pm2 stop')), 'nothing was stopped');
});

test('rust-switch.sh: the whole move, then rust-back.sh', opts, async (t) => {
    const d = await deployment(t);
    installed(d);
    const envBefore = d.envFile();

    const r = d.run('rust-switch.sh', '--confirm');
    assert.equal(r.code, 0, r.out);
    assert.match(r.out, /SWITCHED\. This deployment runs the Rust server/);
    assert.match(r.out, /Smoke test passed/);
    assert.match(r.out, /ok {2}the timetable of the first class \(200\)/);

    const db = path.join(dataDir(d), 'lepsi-rozvrh.db');
    const added = d.envFile().slice(envBefore.length).split('\n');
    assert.deepEqual([added[0], added[2], added[3], added[4]], ['', `DATABASE_PATH='${db}'`, 'SERVER_IMPL=rust', ''], 'two settings after a comment, the old lines untouched');
    assert.match(added[1], /^# The Rust server and its SQLite file \(deploy\/hestia\/rust-switch\.sh, \d{8}-\d{6}\)/);
    assert.ok(d.envFile().startsWith(envBefore));
    assert.ok(fs.existsSync(db));
    assert.equal(fs.statSync(dataDir(d)).mode & 0o777, 0o700);
    assert.deepEqual(leftovers(d), [], 'the export file is deleted');
    const backups = fs.readdirSync(d.priv).filter((f) => f.startsWith('env-before-rust-'));
    assert.equal(backups.length, 1);
    assert.equal(fs.readFileSync(path.join(d.priv, backups[0]), 'utf8'), envBefore);
    assert.equal(fs.statSync(path.join(d.priv, backups[0])).mode & 0o777, 0o600);

    // the order of the steps, and that every tool worked on the new database with no scheduler
    const calls = d.calls();
    const order = ['pm2 stop', 'import_firestore --from-file', 'import_firestore --check', 'run_prefetch', 'pm2 delete', 'pm2 start'];
    let at = -1;
    for (const step of order) {
        const next = calls.findIndex((c, i) => i > at && c.startsWith(step));
        assert.ok(next > at, `${step} after the previous step:\n${calls.join('\n')}`);
        at = next;
    }
    for (const call of calls.filter((c) => /^(import_firestore --(from|check)|run_prefetch)/.test(c))) assert.match(call, new RegExp(`db=${db} scheduler=0$`), call);

    // what runs now is the Rust server, started by npm start's command, reading the new .env
    const start = JSON.parse(d.starts('server').at(-1));
    assert.equal(start.cwd, d.app);
    assert.equal(start.port, String(d.port));
    assert.match(start.envFile, /SERVER_IMPL=rust/);
    assert.equal(start.scheduler, null, 'the scheduler setting comes from .env, not from the switch');
    assert.equal(start.arenas, '1', 'one malloc arena: the server does not keep what every collection freed');
    assert.equal(d.starts('node').length, 1, 'the Node server was not started again');
    // pm2 stop ended the watch of restart.txt: the process was created again from the configuration
    assert.equal(d.watch(), 'on', `a later deploy restarts the server again:\n${calls.join('\n')}`);
    assert.ok(!calls.some((c) => c.startsWith('pm2 restart')), 'a restart would leave the watch off');
    assert.doesNotMatch(r.out, /NOTE: pm2 stop ended/);

    // and back
    const back = d.run('rust-back.sh', '--confirm');
    assert.equal(back.code, 0, back.out);
    assert.equal(d.watch(), 'on', 'the way back keeps the watch too');
    assert.doesNotMatch(d.envFile(), /SERVER_IMPL/);
    assert.match(d.envFile(), /DATABASE_PATH=/);
    assert.equal(d.starts('node').length, 2);
    assert.ok(fs.existsSync(db), 'the database is kept');
    assert.match(d.run('rust-back.sh', '--confirm').out, /runs the Node server already/);
});

test('rust-switch.sh without the configuration of the hosting: the server is restarted and the lost watch is said', opts, async (t) => {
    const d = await deployment(t);
    installed(d);
    fs.rmSync(d.ecosystem);

    const r = d.run('rust-switch.sh', '--confirm');

    assert.equal(r.code, 0, r.out);
    assert.match(r.out, /SWITCHED\. This deployment runs the Rust server/);
    assert.equal(await d.status(), 200);
    assert.ok(d.calls().some((c) => c === 'pm2 restart example.test'), d.calls().join('\n'));
    assert.ok(!d.calls().some((c) => c.startsWith('pm2 delete')), 'nothing is deleted that could not be created again');
    assert.equal(d.watch(), 'off');
    assert.match(r.out, /NOTE: pm2 stop ended pm2's watch of files and no ecosystem\.config\.js that names 'example\.test' was found\./);
    assert.match(r.out, /pm2 delete example\.test && pm2 start <its configuration> --only example\.test/);

    // a configuration of another application is not used either
    fs.writeFileSync(d.ecosystem, "module.exports = { apps: [{ name: 'other.test' }] };\n");
    const back = d.run('rust-back.sh', '--confirm');
    assert.equal(back.code, 0, back.out);
    assert.match(back.out, /NOTE: pm2 stop ended/);
    assert.ok(!d.calls().some((c) => c.startsWith('pm2 delete') || c.startsWith('pm2 start')), d.calls().join('\n'));
});

test('rust-switch.sh: a terminal that goes away does not stop the move half-way', opts, async (t) => {
    const d = await deployment(t);
    installed(d);
    // the reader of the output leaves after the first line, as a dropped connection does:
    // without care the next line the script prints would end it, with the old server stopped
    const script = path.join(d.app, 'deploy', 'hestia', 'rust-switch.sh');
    const r = spawnSync('bash', ['-c', `bash "${script}" --confirm | head -n 1`], { env: d.env, encoding: 'utf8', timeout: 120000 });
    assert.equal(r.status, 0, r.stderr);
    const logs = fs.readdirSync(path.join(d.priv, 'logs')).filter((f) => f.startsWith('rust-switch-'));
    assert.equal(logs.length, 1);
    const log = fs.readFileSync(path.join(d.priv, 'logs', logs[0]), 'utf8');
    assert.match(log, /8\/8 Delete the export file/);
    assert.match(log, /SWITCHED\. This deployment runs the Rust server/, 'the log tells how it ended');
    assert.match(d.envFile(), /^SERVER_IMPL=rust$/m);
    assert.equal(await d.status(), 200);
    assert.equal(d.starts('server').length, 1);
    assert.deepEqual(leftovers(d), []);
});

const failures = [
    ['the export fails', (d) => d.play('export', 1), /stand-in: the export fails/],
    ['the import fails', (d) => d.play('import_firestore', 1), /3\/8 Import/],
    ['the database differs from Firestore', (d) => d.play('check', 3), /is not equal to Firestore \(exit 3\)/],
    ['the prefetch cannot log in', (d) => d.play('prefetch_status', 'login_failed'), /the prefetch did not end ok/],
    ['the Rust server does not start', (d) => d.play('server', 'crash'), /the Rust server does not answer on port \d+ within 6 s/],
    ['the Rust server rejects the sign-in', (d) => d.play('server', 'rejects-tokens'), /did not accept the ID token/],
];
for (const [name, arrange, message] of failures) {
    test(`rust-switch.sh undoes everything when ${name}`, opts, async (t) => {
        const d = await deployment(t);
        installed(d);
        const envBefore = d.envFile();
        arrange(d);

        const r = d.run('rust-switch.sh', '--confirm');

        assert.equal(r.code, 1, r.out);
        assert.match(r.out, message);
        assert.match(r.out, /NOT SWITCHED, and undone: the Node server runs again as before\./);
        assert.equal(d.envFile(), envBefore, '.env is as it was');
        assert.equal(await d.status(), 200, d.diagnose());
        assert.equal(d.starts('node').length, 2, 'the old server was started again');
        assert.equal(d.watch(), 'on', 'and pm2 watches restart.txt as before');
        assert.deepEqual(leftovers(d), [], 'no export file with tokens is left');
        assert.ok(!fs.existsSync(path.join(dataDir(d), 'lepsi-rozvrh.db')), 'the half-made database is not where the next attempt would find it');
        if (fs.existsSync(dataDir(d))) {
            for (const dir of fs.readdirSync(dataDir(d))) assert.match(dir, /^failed-\d{8}-\d{6}$/);
        }
        // a second attempt is possible right away
        for (const name2 of ['export', 'import_firestore', 'check', 'prefetch_status', 'server']) fs.rmSync(path.join(d.control, name2), { force: true });
        const again = d.run('rust-switch.sh', '--confirm');
        assert.equal(again.code, 0, again.out);
    });
}

test('rust-switch.sh: the two flags let a known difference and a Bakaláři outage pass', opts, async (t) => {
    const d = await deployment(t);
    installed(d);
    d.play('check', 3);
    d.play('prefetch_status', 'network');
    const r = d.run('rust-switch.sh', '--confirm', '--accept-differences', '--allow-prefetch-failure');
    assert.equal(r.code, 0, r.out);
    assert.match(r.out, /differences accepted/);
    assert.match(r.out, /NOTE: the prefetch did not end ok/);
    // an error of the comparison itself is never accepted
    d.run('rust-back.sh', '--confirm');
    fs.rmSync(dataDir(d), { recursive: true });
    fs.writeFileSync(path.join(d.app, '.env'), d.envFile().replace(/^DATABASE_PATH=.*\n/m, ''));
    d.play('check', 1);
    assert.equal(d.run('rust-switch.sh', '--confirm', '--accept-differences').code, 1);
});

test('rust-rehearsal.sh: everything on a copy, the running server untouched, nothing left behind', opts, async (t) => {
    const d = await deployment(t);
    installed(d);
    const envBefore = d.envFile();

    const r = d.run('rust-rehearsal.sh');

    assert.equal(r.code, 0, r.out);
    assert.match(r.out, /REHEARSAL PASSED\./);
    assert.match(r.out, /ok {2}every timetable the Rust server read equals/, 'the time of the definitions is no difference');
    assert.equal(d.envFile(), envBefore);
    assert.equal(await d.status(), 200);
    assert.ok(!d.calls().some((c) => c.startsWith('pm2')), `pm2 is never called:\n${d.calls().join('\n')}`);
    assert.deepEqual(leftovers(d), [], 'the scratch directory with tokens is removed');
    assert.ok(!fs.existsSync(dataDir(d)), 'the real database is not created');
    for (const call of d.calls().filter((c) => !c.startsWith('import_firestore --help'))) assert.match(call, /db=.*\/rehearsal-\d{8}-\d{6}\/rehearsal\.db scheduler=0$/, call);
    const start = JSON.parse(d.starts('server').at(-1));
    assert.equal(start.port, String(d.stagingPort), 'the spare port');
    assert.equal(start.scheduler, '0', 'the staging server never runs the scheduler, whatever .env says');
    assert.equal(start.nodeEnv, 'production');
    assert.match(start.db, /rehearsal\.db$/);
    assert.equal(await get(`http://127.0.0.1:${d.stagingPort}/api/status`), 0, 'the staging server is stopped');
});

test('rust-rehearsal.sh: notes and failures', opts, async (t) => {
    const d = await deployment(t);
    installed(d);

    d.play('check', 3); d.play('check_only', 3); d.play('check_push', 3);
    const noted = d.run('rust-rehearsal.sh');
    assert.equal(noted.code, 3, noted.out);
    assert.match(noted.out, /REHEARSAL PASSED WITH 3 NOTE\(S\)/);
    assert.match(noted.out, /NOTE: 1 document\(s\) differ from those of the Node server/);

    d.play('check', 0); d.play('check_only', 0); d.play('check_push', 1);
    const push = d.run('rust-rehearsal.sh');
    assert.equal(push.code, 1);
    assert.match(push.out, /FCM refused the notifications/);
    assert.match(push.out, /REHEARSAL FAILED/);

    d.play('check_push', 0); d.play('prefetch_status', 'login_failed');
    assert.match(d.run('rust-rehearsal.sh').out, /the prefetch did not end with status ok/);

    d.play('prefetch_status', 'ok'); d.play('server', 'rejects-tokens');
    const auth = d.run('rust-rehearsal.sh');
    assert.equal(auth.code, 1);
    assert.match(auth.out, /did not accept the ID token/);
    assert.deepEqual(leftovers(d), [], 'removed after a failure too');
    assert.equal(await get(`http://127.0.0.1:${d.stagingPort}/api/status`), 0, 'the staging server is stopped after a failure too');
    assert.equal(await d.status(), 200);
});

test('rust-backup.sh: a checked copy of the database, old copies removed', opts, async (t) => {
    const d = await deployment(t);
    fs.mkdirSync(dataDir(d), { recursive: true });
    const db = path.join(dataDir(d), 'lepsi-rozvrh.db');
    const make = spawnSync('python3', ['-I', '-c', `
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
c.execute("PRAGMA journal_mode=WAL")
c.execute("CREATE TABLE docs (path TEXT PRIMARY KEY, collection TEXT NOT NULL, data TEXT NOT NULL, version INTEGER NOT NULL) WITHOUT ROWID")
c.executemany("INSERT INTO docs VALUES (?, 'users', '{}', 1)", [(f"users/u{i}",) for i in range(5)])
c.commit()
`, db]);
    assert.equal(make.status, 0, String(make.stderr));

    const env = { ...d.env, BACKUP_KEEP: '2' };
    const run = () => spawnSync('bash', [path.join(d.app, 'deploy', 'hestia', 'rust-backup.sh')], { env, encoding: 'utf8' });
    const first = run();
    assert.equal(first.status, 0, first.stderr);
    assert.match(first.stdout, /5 documents/);
    const dir = path.join(d.priv, 'backups');
    assert.equal(fs.statSync(dir).mode & 0o777, 0o700);
    const [file] = fs.readdirSync(dir);
    assert.match(file, /^lepsi-rozvrh-\d{8}-\d{6}\.db\.gz$/);
    assert.equal(fs.statSync(path.join(dir, file)).mode & 0o777, 0o600);
    const count = spawnSync('sh', ['-c', `gunzip -c "${path.join(dir, file)}" > "${d.base}/copy.db" && python3 -I -c "import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute('select count(*) from docs').fetchone()[0])" "${d.base}/copy.db"`], { encoding: 'utf8' });
    assert.equal(count.stdout.trim(), '5', count.stderr);

    for (let i = 0; i < 2; i++) { await new Promise((r) => setTimeout(r, 1100)); assert.equal(run().status, 0); }
    assert.equal(fs.readdirSync(dir).length, 2, 'BACKUP_KEEP newest copies stay');
    assert.ok(!fs.readdirSync(dir).includes(file), 'the oldest copy went');

    fs.rmSync(db);
    const missing = run();
    assert.equal(missing.status, 1);
    assert.match(missing.stderr, /no database at/);
});

test('DEPLOYMENT.md 4.13 names what exists: scripts, tools of the build, workflows, the closed rules', () => {
    const guide = fs.readFileSync(path.join(ROOT, 'DEPLOYMENT.md'), 'utf8');
    const start = guide.indexOf('### 4.13 Rust server se SQLite');
    assert.notEqual(start, -1);
    const section = guide.slice(start);
    assert.ok(section.length > 3000);

    for (const script of new Set(section.match(/deploy\/hestia\/[\w-]+\.sh/g))) {
        assert.ok(fs.existsSync(path.join(ROOT, script)), `${script} exists`);
    }
    for (const script of ['rust-install.sh', 'rust-rehearsal.sh', 'rust-switch.sh', 'rust-back.sh', 'rust-backup.sh']) {
        assert.ok(section.includes(`deploy/hestia/${script}`), `${script} is described`);
    }
    // the flags the guide shows are the flags the switch takes
    const switchSource = fs.readFileSync(path.join(HESTIA, 'rust-switch.sh'), 'utf8');
    for (const flag of new Set(section.match(/--(?:confirm|accept-differences|allow-prefetch-failure)/g))) {
        assert.ok(switchSource.includes(`${flag})`), flag);
    }
    // every tool run from ../rust/current is in the archive the workflow builds and the installer checks
    const workflow = fs.readFileSync(path.join(ROOT, '.github', 'workflows', 'rust.yml'), 'utf8');
    const built = workflow.match(/tools="([^"]+)"/)[1].split(' ');
    const installer = fs.readFileSync(path.join(HESTIA, 'rust-install.sh'), 'utf8');
    const required = installer.match(/for tool in ([^;]+); do\n\s+\[ -f "\$incoming/)[1].split(' ');
    const used = [...new Set([...section.matchAll(/\.\.\/rust\/current\/(\w+)/g)].map((m) => m[1]))];
    assert.deepEqual(used.sort(), ['cleanup', 'run_prefetch', 'server']);
    for (const tool of used) {
        assert.ok(built.includes(tool), `${tool} is built`);
        assert.ok(required.includes(tool), `${tool} is required by the installer`);
        assert.ok(fs.existsSync(path.join(ROOT, 'server-rs', 'src', 'bin', `${tool}.rs`)), `${tool} is a binary of the crate`);
    }
    // the two cron lines: one job each, with a lock and a log outside the checkout, no % (the panel)
    const cron = section.split('\n').map((l) => l.trim()).filter((l) => /^\d+ \d+ \* \* \* cd /.test(l));
    assert.equal(cron.length, 2);
    for (const line of cron) {
        assert.match(line, /^\d+ \d+ \* \* \* cd \/home\/UZIVATEL\/web\/[\w.-]+\/private\/nodeapp && (RUN_TRIGGER=cron )?\/usr\/bin\/flock -n \.\.\/cron-[\w]+\.lock \S+ >> \.\.\/logs\/[\w-]+\.log 2>&1$/);
        assert.doesNotMatch(line, /[%`]/);
    }
    // the workflows the guide tells to disable exist and are the scheduled ones that write or send
    for (const name of ['prefetch.yml', 'process-notifications.yml', 'cleanup.yml']) {
        assert.ok(section.includes(`gh workflow disable ${name}`), name);
        assert.match(fs.readFileSync(path.join(ROOT, '.github', 'workflows', name), 'utf8'), /^\s+schedule:/m, `${name} is scheduled`);
    }
    assert.ok(section.includes('firestore.rules.closed'));
});

test('firestore.rules.closed: one rule, nothing is allowed', () => {
    const rules = fs.readFileSync(path.join(ROOT, 'firestore.rules.closed'), 'utf8').replace(/^\s*\/\/.*$/gm, '');
    assert.deepEqual(rules.match(/allow [^;]+;/g), ['allow read, write: if false;']);
    assert.deepEqual(rules.match(/match \S+/g), ['match /databases/{database}/documents', 'match /{document=**}']);
});

test('the scripts name no deployment and print no token', opts, () => {
    for (const file of fs.readdirSync(HESTIA).filter((f) => f.endsWith('.sh'))) {
        const source = fs.readFileSync(path.join(HESTIA, file), 'utf8');
        assert.doesNotMatch(source, /baratslab|vercel\.app|\/home\/|\b\d{1,3}(\.\d{1,3}){3}\b(?<!127\.0\.0\.1)/, file);
        assert.doesNotMatch(source, /set -x|echo "\$(custom_token|id_token)/, `${file}: no tracing, no token on the output`);
        assert.equal(spawnSync('bash', ['-n', path.join(HESTIA, file)]).status, 0, `${file}: syntax`);
    }
});

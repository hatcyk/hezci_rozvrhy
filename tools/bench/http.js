'use strict';
// HTTP benchmark of the Node server and its Rust port; see README.md ("HTTP benchmark").
// usage: RUST_SERVER=<release binary> node tools/bench/http.js
// env:   STATIC_DIR (default ./public), NODE_PATH, NODE_MODULES (for the size table),
//        SECONDS (per measurement, default 5), RUNS (default 3), STARTS (default 10), OUT.
// Every server listens on 127.0.0.1 only, with the same seed: in memory, and for the last target
// in a SQLite file (the store of the Rust server in production).
const fs = require('fs');
const os = require('os');
const path = require('path');
const http = require('http');
const net = require('net');
const { spawn, spawnSync, execFileSync } = require('child_process');

const root = path.join(__dirname, '..', '..');
const RUST_SERVER = process.env.RUST_SERVER;
const STATIC_DIR = process.env.STATIC_DIR || path.join(root, 'public');
const NODE_MODULES = process.env.NODE_MODULES || '';
const SECONDS = Number(process.env.SECONDS || 5);
const RUNS = Number(process.env.RUNS || 3);
const STARTS = Number(process.env.STARTS || 10);
const OUT = process.env.OUT || path.join(__dirname, 'results');
const AB = '/usr/sbin/ab';
const CONCURRENCY = [1, 64];

if (!RUST_SERVER || !fs.existsSync(RUST_SERVER)) {
    console.error('RUST_SERVER must point to the built server binary (cargo build --release --bin server)');
    process.exit(2);
}
if (!fs.existsSync(path.join(STATIC_DIR, 'index.html'))) {
    console.error(`STATIC_DIR has no index.html: ${STATIC_DIR}`);
    process.exit(2);
}

// The servers run in an empty directory with a minimal environment: no .env, no secrets.
const work = fs.mkdtempSync(path.join(os.tmpdir(), 'lr-bench-'));
const baseEnv = { PATH: process.env.PATH, HOME: work, TMPDIR: work };
const rustEnv = (port, seed) => ({
    ...baseEnv, DEV_FAKE_BACKEND: '1', DEV_SEED_FILE: seed, PORT: String(port), HOST: '127.0.0.1', STATIC_DIR, RUST_LOG: 'error',
});
const TARGETS = [
    {
        name: 'node',
        label: `Node ${process.versions.node} (Express)`,
        cmd: process.execPath,
        args: [path.join(__dirname, 'http-node.js')],
        env: (port, seed) => ({ ...baseEnv, NODE_PATH: process.env.NODE_PATH || '', PORT: String(port), SEED_FILE: seed, STATIC_DIR }),
    },
    { name: 'rust1', label: 'Rust, 1 worker thread', cmd: RUST_SERVER, args: [], env: (p, s) => ({ ...rustEnv(p, s), TOKIO_WORKER_THREADS: '1' }) },
    { name: 'rust', label: `Rust, ${os.cpus().length} worker threads`, cmd: RUST_SERVER, args: [], env: rustEnv },
    {
        // One database per seed. An unmeasured start creates and fills it (`prepare`); the
        // measured starts open the existing file without a seed, as the server in production does.
        name: 'rustsql',
        label: `Rust on a SQLite file, ${os.cpus().length} worker threads`,
        cmd: RUST_SERVER,
        args: [],
        prepare: true,
        env: (p, s) => {
            const env = { ...rustEnv(p, s), DEV_DATABASE_PATH: `${s}.db` };
            if (fs.existsSync(`${s}.db`)) delete env.DEV_SEED_FILE;
            return env;
        },
    },
];

const UID = 'anon-0b7f6c1e-8a1d-4c3b-9f2e-000000000007';
const AUTH = ['-H', `Authorization: Bearer valid:${UID}`];
const SCENARIOS = [
    { name: 'status', label: '`GET /api/status`', path: '/api/status' },
    { name: 'groups', label: '`GET /api/groups/:class`', path: '/api/groups/C07' },
    { name: 'preferences', label: '`GET /api/fcm/preferences/:user` (signed in)', path: `/api/fcm/preferences/${UID}`, extra: AUTH },
    { name: 'favorites', label: '`GET /api/favorites/:user` (signed in)', path: `/api/favorites/${UID}`, extra: AUTH },
    { name: 'definitions', label: '`GET /api/data/definitions` (signed in)', path: '/api/data/definitions', extra: AUTH },
    { name: 'timetable', label: '`GET /api/data/timetables/Class/:id/Actual` (signed in)', path: '/api/data/timetables/Class/C07/Actual', extra: AUTH },
    { name: 'ical', label: '`GET /api/ical/Class/:id.ics` (calendar built per request)', path: '/api/ical/Class/C07.ics' },
    { name: 'index', label: '`GET /` (index.html)', path: '/' },
    { name: 'appjs', label: '`GET /js/app.js?v=…` (bundle)', path: '/js/app.js?v=bench' },
];

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const elapsedMs = (t0) => Number(process.hrtime.bigint() - t0) / 1e6;

function freePort() {
    return new Promise((resolve, reject) => {
        const server = net.createServer();
        server.on('error', reject);
        server.listen(0, '127.0.0.1', () => {
            const { port } = server.address();
            server.close(() => resolve(port));
        });
    });
}

function probe(port) {
    return new Promise((resolve) => {
        const req = http.get({ host: '127.0.0.1', port, path: '/api/status', agent: false, timeout: 1000 }, (res) => {
            res.resume();
            res.on('end', () => resolve(res.statusCode));
        });
        req.on('error', () => resolve(null));
        req.on('timeout', () => { req.destroy(); resolve(null); });
    });
}

async function startServer(target, seed) {
    const port = await freePort();
    const t0 = process.hrtime.bigint();
    const child = spawn(target.cmd, target.args, { cwd: work, env: target.env(port, seed), stdio: 'ignore' });
    let exited = false;
    const done = new Promise((resolve) => child.once('exit', () => { exited = true; resolve(); }));
    for (;;) {
        if (exited) throw new Error(`${target.name}: the server exited while starting`);
        if ((await probe(port)) !== null) break;
        if (elapsedMs(t0) > 30000) { child.kill('SIGKILL'); throw new Error(`${target.name}: start timeout`); }
        await sleep(1);
    }
    return { child, port, done, startMs: elapsedMs(t0) };
}

async function stopServer(server) {
    server.child.kill('SIGTERM');
    await Promise.race([server.done, sleep(3000)]);
    if (server.child.exitCode === null && server.child.signalCode === null) server.child.kill('SIGKILL');
}

// "[[h:]m:]s.cc" of ps -> milliseconds
function cpuMs(text) {
    return Math.round(text.split(':').reduce((acc, part) => acc * 60 + Number(part), 0) * 1000);
}

function ps(pid) {
    const out = spawnSync('/bin/ps', ['-o', 'rss=,utime=,stime=', '-p', String(pid)], { encoding: 'utf8' }).stdout.trim();
    const [rss, user, sys] = out.split(/\s+/);
    return { rssKb: Number(rss), cpuMs: cpuMs(user || '0') + cpuMs(sys || '0') };
}

function run(cmd, args) {
    return new Promise((resolve) => {
        const child = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'] });
        let out = '';
        let err = '';
        child.stdout.on('data', (d) => { out += d; });
        child.stderr.on('data', (d) => { err += d; });
        child.on('close', (code) => resolve({ code, out, err }));
    });
}

const num = (text, re) => { const m = re.exec(text); return m ? Number(m[1]) : null; };

async function load(server, scenario, connections) {
    const args = ['-p', AB, '-t', String(SECONDS), '-n', '100000000', '-c', String(connections), '-k', '-l', '-q', '-r',
        ...(scenario.extra || []), `http://127.0.0.1:${server.port}${scenario.path}`];
    const before = ps(server.child.pid);
    let peakRssKb = before.rssKb;
    const sampler = setInterval(() => { peakRssKb = Math.max(peakRssKb, ps(server.child.pid).rssKb || 0); }, 250);
    const { out, err } = await run('/usr/bin/time', args);
    clearInterval(sampler);
    const after = ps(server.child.pid);
    const complete = num(out, /Complete requests:\s+(\d+)/);
    const abReal = num(err, /real\s+([\d.]+)/);
    const abCpu = (num(err, /user\s+([\d.]+)/) || 0) + (num(err, /sys\s+([\d.]+)/) || 0);
    return {
        complete,
        failed: num(out, /Failed requests:\s+(\d+)/),
        non2xx: num(out, /Non-2xx responses:\s+(\d+)/) || 0,
        keepAlive: num(out, /Keep-Alive requests:\s+(\d+)/),
        bytesPerResponse: complete ? Math.round((num(out, /Total transferred:\s+(\d+)/) || 0) / complete) : null,
        rps: num(out, /Requests per second:\s+([\d.]+)/),
        meanMs: num(out, /Time per request:\s+([\d.]+) \[ms\] \(mean\)/),
        p50: num(out, /^\s+50%\s+(\d+)/m),
        p95: num(out, /^\s+95%\s+(\d+)/m),
        p99: num(out, /^\s+99%\s+(\d+)/m),
        max: num(out, /^\s+100%\s+(\d+)/m),
        serverCpuMs: after.cpuMs - before.cpuMs,
        serverPeakRssKb: Math.max(peakRssKb, after.rssKb),
        abBusy: abReal ? abCpu / abReal : null,
        error: complete ? null : (err.split('\n').find((l) => /apr_|error|refused/i.test(l)) || 'no requests completed'),
    };
}

function duKb(target, ...flags) {
    return Number(execFileSync('/usr/bin/du', ['-sk', ...flags, target], { encoding: 'utf8' }).split(/\s+/)[0]);
}

function sizes() {
    const result = { rustBinaryKb: duKb(RUST_SERVER), nodeBinaryKb: duKb(fs.realpathSync(process.execPath)) };
    if (NODE_MODULES && fs.existsSync(NODE_MODULES)) {
        result.nodeModulesKb = duKb(NODE_MODULES);
        try {
            // production dependencies only: every package npm lists without dev ones, nested node_modules not counted twice
            const listed = spawnSync('npm', ['ls', '--omit=dev', '--all', '--parseable', '--offline'], {
                cwd: path.dirname(NODE_MODULES), encoding: 'utf8', env: { PATH: process.env.PATH, HOME: work },
            }).stdout.split('\n').filter((p) => p.includes(`${path.sep}node_modules${path.sep}`));
            const unique = [...new Set(listed)];
            if (unique.length) {
                result.nodeModulesProdKb = unique.reduce((sum, dir) => sum + duKb(dir, '-I', 'node_modules'), 0);
                result.nodeModulesProdPackages = unique.length;
            }
        } catch { /* the size of all of node_modules is still reported */ }
    }
    return result;
}

const median = (values) => {
    const v = values.filter((x) => x !== null && x !== undefined && !Number.isNaN(x)).sort((a, b) => a - b);
    if (!v.length) return null;
    return v.length % 2 ? v[(v.length - 1) / 2] : (v[v.length / 2 - 1] + v[v.length / 2]) / 2;
};
const range = (values, digits = 0) => (values.length
    ? `${median(values).toFixed(digits)} (${Math.min(...values).toFixed(digits)}–${Math.max(...values).toFixed(digits)})`
    : '–');
const mib = (kb) => (kb === null || kb === undefined ? '–' : `${(kb / 1024).toFixed(1)} MiB`);
const ratio = (a, b) => (a && b ? `${(a / b).toFixed(a / b >= 10 ? 0 : 1)}×` : '–');

function report(rows, meta) {
    const of = (kind, target) => rows.filter((r) => r.kind === kind && r.target === target);
    const loadOf = (target, scenario, c) => rows.filter((r) => r.kind === 'load' && r.target === target && r.scenario === scenario && r.c === c);
    const med = (target, scenario, c, field) => median(loadOf(target, scenario, c).map((r) => r[field]));
    const names = TARGETS.map((t) => t.name);
    const head = TARGETS.map((t) => t.label).join(' | ');
    const lines = [];
    const push = (...l) => lines.push(...l);

    push('# HTTP benchmark: Node server against its Rust port', '',
        `Measured ${meta.date} on ${meta.machine}. ${RUNS} runs per server, ${SECONDS} s per measurement, median shown;`,
        'every server on 127.0.0.1 with the same seed, load from ApacheBench (`ab -k`).',
        'The first three keep the documents in memory, so their numbers describe the servers themselves (routing,',
        'guards, JSON, calendar building, static files). The last column is the Rust server with the documents in a',
        'SQLite file, as it runs in production. The Node server in production asks Firestore over the network instead,',
        'which is not measured here. Sign-in tokens are test tokens: checking the signature of a real token is not measured.', '');

    push('## Start-up and memory', '', `| | ${head} | Node / Rust |`, `| --- | ${names.map(() => '---').join(' | ')} | --- |`);
    const startRow = (label, field, fmt, digits) => {
        const cells = names.map((n) => {
            const values = of('start', n).map((r) => r[field]);
            return fmt === 'ms' ? `${range(values, digits)} ms` : mib(median(values));
        });
        const node = median(of('start', 'node').map((r) => r[field]));
        const rust = median(of('start', 'rust').map((r) => r[field]));
        push(`| ${label} | ${cells.join(' | ')} | ${ratio(node, rust)} |`);
    };
    startRow('start to first answer, empty store (SQLite: an existing database without documents)', 'startMs', 'ms', 0);
    startRow('memory (RSS) after start, empty store', 'rssKb', 'mib');
    const memRow = (label, field) => {
        const values = names.map((n) => median(of('memory', n).map((r) => r[field])));
        push(`| ${label} | ${values.map(mib).join(' | ')} | ${ratio(values[0], values[names.indexOf('rust')])} |`);
    };
    memRow('memory idle, school-sized store (in memory: loaded from the seed; SQLite: the existing file)', 'idleRssKb');
    memRow('memory peak during the load', 'peakRssKb');
    memRow('memory after the load', 'endRssKb');
    push('');

    for (const c of CONCURRENCY) {
        push(`## Throughput, ${c} connection${c > 1 ? 's' : ''} (requests per second)`, '',
            `| request | ${head} | Rust 1 thread / Node | Rust / Node | Rust on SQLite / Node |`, `| --- | ${names.map(() => '---').join(' | ')} | --- | --- | --- |`);
        for (const s of SCENARIOS) {
            const v = names.map((n) => med(n, s.name, c, 'rps'));
            const busy = names.map((n) => (median(loadOf(n, s.name, c).map((r) => r.abBusy)) > 0.85 ? ' ᵃ' : ''));
            push(`| ${s.label} | ${v.map((x, i) => (x === null ? '–' : Math.round(x).toLocaleString('en-US') + busy[i])).join(' | ')} | ${ratio(v[1], v[0])} | ${ratio(v[2], v[0])} | ${ratio(v[3], v[0])} |`);
        }
        push('');
    }

    push('## Latency', '', `One connection: mean time per request in µs. ${CONCURRENCY[1]} connections: 99th percentile in ms (ab reports whole milliseconds).`, '',
        `| request | ${names.map((n) => `${n} mean µs`).join(' | ')} | ${names.map((n) => `${n} p99 ms`).join(' | ')} |`,
        `| --- | ${names.map(() => '---').join(' | ')} | ${names.map(() => '---').join(' | ')} |`);
    for (const s of SCENARIOS) {
        const mean = names.map((n) => { const m = med(n, s.name, 1, 'meanMs'); return m === null ? '–' : Math.round(m * 1000); });
        const p99 = names.map((n) => { const p = med(n, s.name, CONCURRENCY[1], 'p99'); return p === null ? '–' : p; });
        push(`| ${s.label} | ${mean.join(' | ')} | ${p99.join(' | ')} |`);
    }
    push('');

    push(`## Processor time of the server per 1000 requests (ms, ${CONCURRENCY[1]} connections)`, '',
        `| request | ${head} | Node / Rust | Node / Rust on SQLite |`, `| --- | ${names.map(() => '---').join(' | ')} | --- | --- |`);
    for (const s of SCENARIOS) {
        const v = names.map((n) => median(loadOf(n, s.name, CONCURRENCY[1]).map((r) => (r.complete ? (r.serverCpuMs / r.complete) * 1000 : null))));
        push(`| ${s.label} | ${v.map((x) => (x === null ? '–' : x.toFixed(1))).join(' | ')} | ${ratio(v[0], v[2])} | ${ratio(v[0], v[3])} |`);
    }
    push('');

    const size = rows.find((r) => r.kind === 'size');
    if (size) {
        push('## What has to be on the server', '', '| | size |', '| --- | --- |',
            `| Rust: one binary (\`server\`, release build) | ${mib(size.rustBinaryKb)} |`,
            `| Node: the \`node\` runtime binary | ${mib(size.nodeBinaryKb)} |`);
        if (size.nodeModulesProdKb) push(`| Node: production dependencies (${size.nodeModulesProdPackages} packages in node_modules) | ${mib(size.nodeModulesProdKb)} |`);
        if (size.nodeModulesKb) push(`| Node: node_modules of the checkout, development tools included | ${mib(size.nodeModulesKb)} |`);
        push('');
    }

    const bad = rows.filter((r) => r.kind === 'load' && (r.non2xx > 0 || !r.complete));
    const noKeepAlive = rows.filter((r) => r.kind === 'load' && r.complete && r.keepAlive !== null && r.keepAlive < r.complete * 0.9);
    push('## Validity', '',
        bad.length
            ? `**${bad.length} measurements are invalid** (errors or non-2xx answers): ${[...new Set(bad.map((r) => `${r.target}/${r.scenario}/c${r.c}${r.error ? ` (${r.error})` : ` (${r.non2xx} non-2xx)`}`))].join(', ')}.`
            : 'Every measurement completed with 2xx answers only.',
        noKeepAlive.length
            ? `Keep-alive was not used in: ${[...new Set(noKeepAlive.map((r) => `${r.target}/${r.scenario}/c${r.c}`))].join(', ')}.`
            : 'All connections were kept alive.',
        'ᵃ ab itself used more than 85 % of one core: the load generator, not the server, limits this number (the true throughput is higher).',
        '', 'Response sizes (bytes per response including headers): '
        + SCENARIOS.map((s) => `${s.name} ${names.map((n) => med(n, s.name, 1, 'bytesPerResponse')).join('/')}`).join(', ') + ` (${names.join('/')}).`, '');
    return lines.join('\n');
}

async function main() {
    fs.mkdirSync(OUT, { recursive: true });
    const seed = path.join(work, 'seed.json');
    const empty = path.join(work, 'empty.json');
    const seedEnv = { ...process.env };
    const made = spawnSync(process.execPath, [path.join(__dirname, 'http-seed.js'), seed], { encoding: 'utf8', env: seedEnv });
    if (made.status !== 0) throw new Error(`seed: ${made.stderr}`);
    spawnSync(process.execPath, [path.join(__dirname, 'http-seed.js'), empty, '--empty'], { env: seedEnv });
    const meta = {
        date: new Date().toISOString().slice(0, 10),
        machine: `${os.cpus()[0].model}, ${os.cpus().length} cores, ${Math.round(os.totalmem() / 2 ** 30)} GB, ${os.type()} ${os.release()}`,
        seed: JSON.parse(made.stdout),
    };
    const rows = [{ kind: 'meta', ...meta, seconds: SECONDS, runs: RUNS }];
    const save = () => {
        fs.writeFileSync(path.join(OUT, 'http.jsonl'), rows.map((r) => JSON.stringify(r)).join('\n') + '\n');
        fs.writeFileSync(path.join(OUT, 'http.md'), report(rows, meta) + '\n');
    };
    let current = null;
    const cleanup = () => { if (current) current.child.kill('SIGKILL'); fs.rmSync(work, { recursive: true, force: true }); };
    process.on('SIGINT', () => { cleanup(); process.exit(130); });

    try {
        rows.push({ kind: 'size', ...sizes() });

        for (const target of TARGETS.filter((t) => t.prepare)) {
            for (const file of [empty, seed]) {
                current = await startServer(target, file);
                await stopServer(current);
                current = null;
            }
        }

        // i = -1 is an unrecorded warm-up: the first launch of a fresh binary pays for the
        // system's one-time checks and a cold file cache.
        for (let i = -1; i < STARTS; i++) {
            for (const target of TARGETS) {
                current = await startServer(target, empty);
                await sleep(300);
                if (i >= 0) rows.push({ kind: 'start', target: target.name, run: i, startMs: current.startMs, rssKb: ps(current.child.pid).rssKb });
                await stopServer(current);
                current = null;
            }
        }
        save();

        for (let i = 0; i < RUNS; i++) {
            for (const target of TARGETS) {
                current = await startServer(target, seed);
                await sleep(1000);
                const idleRssKb = ps(current.child.pid).rssKb;
                let peakRssKb = idleRssKb;
                for (const scenario of SCENARIOS) {
                    for (const c of CONCURRENCY) {
                        const result = await load(current, scenario, c);
                        peakRssKb = Math.max(peakRssKb, result.serverPeakRssKb);
                        rows.push({ kind: 'load', target: target.name, run: i, scenario: scenario.name, c, ...result });
                        console.log(`${target.name} run ${i + 1}/${RUNS} ${scenario.name} c=${c}: ${result.rps} req/s${result.non2xx ? ` (${result.non2xx} non-2xx!)` : ''}${result.error ? ` ERROR ${result.error}` : ''}`);
                        await sleep(300);
                    }
                }
                await sleep(1000);
                rows.push({ kind: 'memory', target: target.name, run: i, idleRssKb, peakRssKb, endRssKb: ps(current.child.pid).rssKb });
                await stopServer(current);
                current = null;
                save();
            }
        }
        save();
        console.log(`written: ${path.join(OUT, 'http.md')}`);
    } finally {
        cleanup();
    }
}

main().catch((error) => { console.error(error); process.exit(1); });

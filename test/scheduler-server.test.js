// index.js as a real process: the built-in scheduler starts only with
// RUN_SCHEDULER=1 outside Vercel and stops cleanly on SIGTERM. See
// test/helpers/scheduler-server-preload.js (network blocked, no real run).
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { spawn } = require('node:child_process');

const ROOT = path.join(__dirname, '..');
const PRELOAD = path.join(__dirname, 'helpers', 'scheduler-server-preload.js');

function startServer(env) {
    const child = spawn(process.execPath, ['-r', PRELOAD, path.join(ROOT, 'index.js')], {
        cwd: ROOT,
        env: { PATH: process.env.PATH, NODE_OPTIONS: '', PORT: '0', HOST: '127.0.0.1', ...env },
        stdio: ['ignore', 'pipe', 'pipe'],
    });
    let output = '';
    child.stdout.on('data', (d) => { output += d; });
    child.stderr.on('data', (d) => { output += d; });
    const exited = new Promise((resolve) => child.once('exit', (code, signal) => resolve({ code, signal })));
    const waitFor = (text, ms = 20000) => new Promise((resolve, reject) => {
        const started = Date.now();
        const tick = setInterval(() => {
            if (output.includes(text)) { clearInterval(tick); resolve(); }
            else if (Date.now() - started > ms) { clearInterval(tick); reject(new Error(`timeout: ${text}\n${output}`)); }
        }, 50);
    });
    return { child, exited, waitFor, output: () => output };
}

test('RUN_SCHEDULER=1 zapne plánovač a SIGTERM ho čistě zastaví (kód 0)', async () => {
    const server = startServer({ RUN_SCHEDULER: '1' });
    await server.waitFor('[plánovač] zapnut');
    await server.waitFor('další běh');
    server.child.kill('SIGTERM');
    const { code, signal } = await server.exited;
    assert.equal(signal, null);
    assert.equal(code, 0, server.output());
    assert.doesNotMatch(server.output(), /STUB spawn/, 'žádný sběr se nespustil');
});

test('bez RUN_SCHEDULER a na Vercelu se plánovač nezapne', async () => {
    for (const env of [{}, { RUN_SCHEDULER: '1', VERCEL: '1' }]) {
        const server = startServer(env);
        await server.waitFor('Server started');
        server.child.kill('SIGTERM');
        await server.exited;
        assert.doesNotMatch(server.output(), /\[plánovač\]/, JSON.stringify(env));
    }
});

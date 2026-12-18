const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');
const { isMoved, refuseWhenMoved } = require('../backend/server-impl');

// A deployment that moved to the Rust server (SERVER_IMPL=rust in .env) must never run the
// Node server or its jobs next to it: they would serve and notify from a Firestore that
// nothing updates any more.

const ROOT = path.join(__dirname, '..');
const ENTRY_POINTS = [
    'index.js',
    'scripts/run-prefetch.js',
    'scripts/process-notifications.js',
    'scripts/send-lesson-reminders.js',
    'scripts/cleanup.js',
];

test('isMoved: only the exact value rust', () => {
    assert.equal(isMoved({ SERVER_IMPL: 'rust' }), true);
    for (const value of [undefined, '', 'node', 'Rust', 'rust ', 'rusty', '1']) {
        assert.equal(isMoved({ SERVER_IMPL: value }), false, JSON.stringify(value));
    }
});

test('refuseWhenMoved: ends the process with a message that says how to go back', () => {
    const calls = [];
    const refused = refuseWhenMoved('index.js', {
        env: { SERVER_IMPL: 'rust' },
        exit: (code) => calls.push(['exit', code]),
        error: (text) => calls.push(['error', text]),
    });
    assert.equal(refused, true);
    assert.deepEqual(calls.map((c) => c[0]), ['error', 'exit']);
    assert.equal(calls[1][1], 1);
    assert.match(calls[0][1], /index\.js: this deployment runs the Rust server/);
    assert.match(calls[0][1], /deploy\/hestia\/rust-back\.sh/);
});

test('refuseWhenMoved: does nothing on a deployment that runs the Node server', () => {
    const exit = () => assert.fail('must not exit');
    assert.equal(refuseWhenMoved('index.js', { env: {}, exit, error: exit }), false);
    assert.equal(refuseWhenMoved('index.js', { env: { SERVER_IMPL: 'node' }, exit, error: exit }), false);
});

test('every entry point of the Node server checks right after it read .env, before anything else is loaded', () => {
    for (const file of ENTRY_POINTS) {
        const lines = fs.readFileSync(path.join(ROOT, file), 'utf8').split('\n');
        const dotenvAt = lines.findIndex((line) => line.trim() === "require('dotenv').config();");
        assert.notEqual(dotenvAt, -1, `${file} reads .env`);
        const up = file.includes('/') ? '..' : '.';
        assert.equal(lines[dotenvAt + 1].trim(), `require('${up}/backend/server-impl').refuseWhenMoved('${file}');`, file);
        const before = lines.slice(0, dotenvAt).filter((line) => /require\(|import /.test(line) && !/^\s*(\/\/|\*|\/\*)/.test(line));
        assert.deepEqual(before, [], `${file}: nothing is loaded before .env`);
    }
    // the scripts that only read stay usable after the move (the export is how the data get out)
    for (const file of ['scripts/export-firestore.js', 'scripts/backup-users.js']) {
        assert.doesNotMatch(fs.readFileSync(path.join(ROOT, file), 'utf8'), /refuseWhenMoved/, file);
    }
});

test('started on a moved deployment, every entry point stops before it touches anything', () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'server-impl-'));
    try {
        // no credentials, no project: anything past the check would fail in another way
        fs.writeFileSync(path.join(dir, '.env'), 'PORT=1\nSERVER_IMPL=rust\n');
        const env = { PATH: process.env.PATH, NODE_PATH: process.env.NODE_PATH || '' };
        for (const file of ENTRY_POINTS) {
            const result = spawnSync(process.execPath, [path.join(ROOT, file)], { cwd: dir, env, encoding: 'utf8', timeout: 20000 });
            assert.equal(result.status, 1, `${file}: ${result.stderr}`);
            assert.match(result.stderr, new RegExp(`${file.replace(/[.]/g, '\\.')}: this deployment runs the Rust server`), file);
            assert.equal(result.stdout.replace(/^.*dotenv.*\n/gm, ''), '', `${file} printed nothing else`);
        }
        assert.deepEqual(fs.readdirSync(dir), ['.env'], 'nothing was written');
    } finally {
        fs.rmSync(dir, { recursive: true, force: true });
    }
});

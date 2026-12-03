// Preload (node -r) for test/scheduler-server.test.js: starts index.js with the
// network blocked, dotenv stubbed (no .env is read) and child_process.spawn
// replaced, so a scheduled run can only print a line and never runs a script.
// Not a test file itself (no .test.js suffix).
require('./no-network');
const path = require('node:path');
const childProcess = require('node:child_process');
const { EventEmitter } = require('node:events');

const ROOT = path.join(__dirname, '..', '..');
require.cache[require.resolve('dotenv')] = {
    id: 'dotenv', filename: 'dotenv', loaded: true, exports: { config: () => ({}) },
};
childProcess.spawn = (command, args) => {
    console.log(`STUB spawn ${path.relative(ROOT, args[0])}`);
    const child = new EventEmitter();
    child.stdout = new EventEmitter();
    child.stderr = new EventEmitter();
    child.kill = () => { setImmediate(() => child.emit('exit', 0, null)); return true; };
    setImmediate(() => child.emit('exit', 0, null));
    return child;
};

// Required first by tests that load code from backend/ or routes/: anything
// but a loopback address throws, so a test can never reach Bakaláři, Firebase
// or any other host. Not a test file itself (no .test.js suffix).
const net = require('node:net');
const tls = require('node:tls');
const http = require('node:http');
const https = require('node:https');

const LOCAL = new Set(['127.0.0.1', 'localhost', '::1']);
const refuse = (what) => { throw new Error(`network blocked in tests: ${what}`); };
const hostOf = (args) => {
    const first = Array.isArray(args[0]) ? args[0][0] : args[0];
    if (first && typeof first === 'object') return first.path ? 'localhost' : (first.host || first.hostname || 'localhost');
    if (typeof first === 'string' && !/^\d+$/.test(first)) {
        try { return new URL(first).hostname; } catch { return 'localhost'; }
    }
    return typeof args[1] === 'string' ? args[1] : 'localhost';
};
const guard = (object, name) => {
    const original = object[name];
    object[name] = function (...args) {
        const host = String(hostOf(args)).replace(/^\[|\]$/g, '');
        if (!LOCAL.has(host)) refuse(`${name} ${host}`);
        return original.apply(this, args);
    };
};
guard(net.Socket.prototype, 'connect');
guard(tls, 'connect');
for (const mod of [http, https]) for (const name of ['request', 'get']) guard(mod, name);
globalThis.fetch = () => refuse('fetch');

module.exports = { LOCAL };

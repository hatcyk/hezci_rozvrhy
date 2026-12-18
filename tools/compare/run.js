#!/usr/bin/env node
'use strict';
const crypto = require('crypto');
// Differential test: the same HTTP requests against the Node server and the
// Rust port, both on 127.0.0.1 with in-memory fake backends and the same seed.
// See README.md. Usage:
//   NODE_PATH=<.../node_modules> node tools/compare/run.js [--only <scenario-substring>] [--list] [--verbose]
const fs = require('node:fs');
const os = require('node:os');
const net = require('node:net');
const path = require('node:path');
const { spawn } = require('node:child_process');

const ROOT = path.resolve(__dirname, '..', '..');
const RESULTS = path.join(__dirname, 'results');
const LOGS = path.join(RESULTS, 'logs');
const { scenarios } = require('./requests');
const KNOWN = require('./known');

const argv = process.argv.slice(2);
const opt = (name) => { const i = argv.indexOf(name); return i >= 0 ? argv[i + 1] : null; };
const ONLY = opt('--only');
const VERBOSE = argv.includes('--verbose');
const FULL = argv.includes('--full');   // keep complete response bodies in diff.json (debugging)

const PORT_NODE = Number(process.env.COMPARE_PORT_NODE || 4321);
const PORT_RUST = Number(process.env.COMPARE_PORT_RUST || 4322);
const STATIC_DIR = process.env.STATIC_DIR || path.resolve(ROOT, '..', 'integrace2', 'public');
const NODE_MODULES = process.env.NODE_PATH || path.resolve(ROOT, '..', 'integrace2', 'node_modules');
const TARGET = process.env.CARGO_TARGET_DIR || path.resolve(ROOT, '..', 'tg-rt-diff');
const RUST_BIN = process.env.RUST_BIN || path.join(TARGET, 'debug', 'server');
const MINIMAL_PATH = '/usr/bin:/bin';
const TOLERANCE_MS = 3000;

if (argv.includes('--list')) { for (const s of scenarios) console.log(`${s.name}\t${s.requests.length}`); process.exit(0); }

// ───────────────────────────── processes ─────────────────────────────
const children = new Set();
function killAll() { for (const c of children) { try { c.kill('SIGKILL'); } catch { /* gone */ } } children.clear(); }
process.on('exit', killAll);
for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(sig, () => { killAll(); process.exit(130); });
process.on('uncaughtException', (e) => { console.error(e); killAll(); process.exit(2); });

function portFree(port) {
    return new Promise((resolve) => {
        const s = net.createServer();
        s.once('error', () => resolve(false));
        s.listen(port, '127.0.0.1', () => s.close(() => resolve(true)));
    });
}

function start(kind, scenario, seedFile, tmpRoot) {
    const cwd = fs.mkdtempSync(path.join(tmpRoot, `${kind}-`));   // empty, outside the repository: no .env can be found
    const base = { PATH: MINIMAL_PATH, TZ: 'Europe/Prague', HOST: '127.0.0.1', STATIC_DIR, ...scenario.env };
    const log = fs.openSync(path.join(LOGS, `${scenario.name}.${kind}.log`), 'w');
    let cmd, env;
    if (kind === 'node') {
        cmd = [process.execPath, [path.join(__dirname, 'start-node.js')]];
        env = { ...base, PORT: String(PORT_NODE), SEED_FILE: seedFile, NODE_PATH: NODE_MODULES };
    } else {
        cmd = [RUST_BIN, []];
        env = { ...base, PORT: String(PORT_RUST), DEV_FAKE_BACKEND: '1', DEV_SEED_FILE: seedFile };
    }
    const child = spawn(cmd[0], cmd[1], { cwd, env, stdio: ['ignore', log, log] });   // `env` replaces the environment: like env -i
    children.add(child);
    const state = { child, exited: false, kind };
    child.on('exit', (code, sig) => { state.exited = true; state.code = code ?? sig; children.delete(child); });
    return state;
}

async function stop(state) {
    if (!state || state.exited) return;
    state.child.kill('SIGTERM');
    for (let i = 0; i < 30 && !state.exited; i++) await sleep(50);
    if (!state.exited) state.child.kill('SIGKILL');
    for (let i = 0; i < 20 && !state.exited; i++) await sleep(50);
}

const sleep = (ms) => new Promise(r => setTimeout(r, ms));

// ───────────────────────────── seed ─────────────────────────────
function materializeSeed(scenario, t0) {
    const seed = JSON.parse(fs.readFileSync(path.join(__dirname, 'seed.json'), 'utf8'));
    for (const [k, v] of Object.entries(scenario.patch || {})) { if (v === null) delete seed[k]; else seed[k] = v; }
    const text = JSON.stringify(seed).replace(/"@now([+-])(\d+)s"/g, (_, sign, s) => JSON.stringify(new Date(t0 + (sign === '-' ? -1 : 1) * Number(s) * 1000).toISOString()));
    return text;
}

// ───────────────────────────── HTTP client ─────────────────────────────
// A small HTTP/1.1 client on a raw socket: the request line is sent exactly as given
// (unescaped characters, `..`, `//`, backslashes), which http.request would refuse or rewrite.
function send(port, spec, resolvedHeaders) {
    return new Promise((resolve) => {
        const headers = { ...resolvedHeaders };
        let body = null;
        if (spec.json !== undefined) { body = Buffer.from(JSON.stringify(spec.json)); headers['content-type'] = headers['content-type'] || 'application/json'; }
        else if (spec.body !== undefined) body = Buffer.isBuffer(spec.body) ? spec.body : Buffer.from(String(spec.body));
        if (!('host' in headers)) headers.host = `127.0.0.1:${port}`;
        headers.connection = 'close';
        if (body && !spec.chunked) headers['content-length'] = String(body.length);
        if (body && spec.chunked) headers['transfer-encoding'] = 'chunked';
        const lines = [`${spec.method} ${spec.path} HTTP/${spec.httpVersion || '1.1'}`];
        // an array is the same header field several times, in order; undefined leaves the field out (also Host)
        for (const [k, v] of Object.entries(headers)) for (const one of Array.isArray(v) ? v : [v]) if (one !== undefined) lines.push(`${k}: ${one}`);
        let payload = Buffer.concat([Buffer.from(lines.join('\r\n') + '\r\n\r\n', 'latin1')]);
        if (body && spec.chunked) {
            const parts = [];
            for (let i = 0; i < body.length; i += 16384) { const c = body.subarray(i, i + 16384); parts.push(Buffer.from(`${c.length.toString(16)}\r\n`), c, Buffer.from('\r\n')); }
            parts.push(Buffer.from('0\r\n\r\n'));
            payload = Buffer.concat([payload, ...parts]);
        } else if (body) payload = Buffer.concat([payload, body]);
        const chunks = [];
        let done = false;
        const finish = (r) => { if (!done) { done = true; sock.destroy(); resolve(r); } };
        const sock = net.connect(port, '127.0.0.1');
        sock.setTimeout(20000, () => finish({ error: 'timeout' }));
        sock.on('connect', () => sock.write(payload));
        sock.on('data', c => chunks.push(c));
        sock.on('error', (e) => { if (!chunks.length) finish({ error: e.message }); });
        sock.on('close', () => finish(parseResponse(Buffer.concat(chunks), spec.method)));
    });
}

function parseResponse(buf, method) {
    const end = buf.indexOf('\r\n\r\n');
    if (end < 0) return { error: buf.length ? 'malformed response' : 'connection closed without a response' };
    const head = buf.subarray(0, end).toString('latin1').split('\r\n');
    const m = /^HTTP\/1\.[01] (\d{3})/.exec(head[0]);
    if (!m) return { error: `bad status line: ${head[0]}` };
    const headers = {};
    for (const line of head.slice(1)) {
        const i = line.indexOf(':');
        if (i < 0) continue;
        const k = line.slice(0, i).toLowerCase(), v = line.slice(i + 1).trim();
        headers[k] = k in headers ? `${headers[k]}, ${v}` : v;
    }
    const status = Number(m[1]);
    let rest = buf.subarray(end + 4);
    let body;
    if (method === 'HEAD' || status === 204 || status === 304 || status < 200) body = Buffer.alloc(0);
    else if (/chunked/i.test(headers['transfer-encoding'] || '')) {
        const parts = [];
        let pos = 0;
        for (;;) {
            const eol = rest.indexOf('\r\n', pos);
            if (eol < 0) break;
            const size = parseInt(rest.subarray(pos, eol).toString('latin1').split(';')[0], 16);
            if (!Number.isFinite(size) || size === 0) break;
            parts.push(rest.subarray(eol + 2, eol + 2 + size));
            pos = eol + 2 + size + 2;
        }
        body = Buffer.concat(parts);
    } else if (headers['content-length'] !== undefined) body = rest.subarray(0, Number(headers['content-length']));
    else body = rest;
    return { status, headers, body };
}

async function waitReady(port, state) {
    for (let i = 0; i < 100; i++) {
        if (state.exited) return false;
        const r = await send(port, { method: 'GET', path: '/api/status' }, {});
        if (!r.error) return true;
        await sleep(100);
    }
    return false;
}

// ───────────────────────────── normalisation ─────────────────────────────
const ISO_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$/;
const UUID_RE = /anon-[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}/g;
const AUTOID_RE = /^(?:auto\d+|[0-9a-f]{32}|[A-Za-z0-9]{20})$/;
const norm = { applied: new Map() };   // rule -> count, for the report
const used = (rule) => norm.applied.set(rule, (norm.applied.get(rule) || 0) + 1);

function sideState(known, t0) { return { uuids: new Map(), ids: new Map(), known, t0 }; }

function normString(value, key, st, ctx) {
    let v = value;
    v = v.replace(/127\.0\.0\.1:\d+/g, () => { used('port of 127.0.0.1:<port> in text'); return '127.0.0.1:<port>'; });
    if (key === 'token' && ctx.isAuth) {
        const m = v.match(/^(?:custom:|custom-token-for-)(.+)$/);
        if (m) { used('fake custom token string (Node `custom:<uid>` / Rust `custom-token-for-<uid>`)'); v = `<custom-token for ${m[1]}>`; }
    }
    v = v.replace(UUID_RE, (u) => {
        if (st.known.has(u)) return u;
        if (!st.uuids.has(u)) st.uuids.set(u, `<generated-uuid of request ${ctx.n}>`);
        used('generated user ids (anon-<uuid>) labelled by the request that first returned them');
        return st.uuids.get(u);
    });
    if ((key === 'id' || key === 'changeId') && AUTOID_RE.test(v) && !st.known.has(v)) {
        if (!st.ids.has(v)) st.ids.set(v, `<generated-doc-id of request ${ctx.n}>`);
        used('auto-generated document ids (Node `autoN`, Rust uuid) labelled by the request that first returned them');
        return st.ids.get(v);
    }
    if (key === 'pragueTime' && /\d{1,2}:\d{2}:\d{2}/.test(v)) { used('seconds of `pragueTime` of the cron answers'); v = v.replace(/\d{1,2}:\d{2}:\d{2}/, 'HH:MM:SS'); }
    return v;
}

function normJson(value, key, st, ctx, parent) {
    if (Array.isArray(value)) {
        const items = value.map(v => normJson(v, key, st, ctx, value));
        // Unordered reads (collection.get() without orderBy): real Firestore and the Rust store answer in document-id order,
        // the Node fake in insertion order. Only the debug listings of users and pending changes are affected.
        if (ctx.path.startsWith('/api/debug') && (key === 'users' || key === 'changes') && items.every(i => i && typeof i === 'object')) {
            const k = key === 'users' ? 'userId' : 'id';
            used('order of the unordered debug listings (users, pending changes): sorted by id');
            return items.sort((a, b) => String(a[k]).localeCompare(String(b[k])));
        }
        return items;
    }
    if (value && typeof value === 'object') {
        const out = Object.create(null);   // not {}: a `__proto__` key must stay a key (out['__proto__'] = v on {} sets the prototype and drops it from the comparison)
        const recent = typeof value.startedAt === 'string' && Date.parse(value.startedAt) >= st.t0 - 30000;
        for (const [k, v] of Object.entries(value)) {
            if (recent && (k === 'durationMs' || k === 'finishedAt')) { used('duration/finish time of runs recorded during the test'); out[k] = '<run-timing>'; continue; }
            out[k] = normJson(v, k, st, ctx, value);
        }
        return out;
    }
    if (typeof value === 'string') return normString(value, key, st, ctx);
    return value;
}

const NUMERIC_TOLERANCE = { retryAfterSec: 2, dataAgeMin: 1 };

function leafEqual(a, b, key) {
    if (a === b) return true;
    if (typeof a === 'string' && typeof b === 'string' && ISO_RE.test(a) && ISO_RE.test(b)) {
        if (Math.abs(Date.parse(a) - Date.parse(b)) <= TOLERANCE_MS) { used(`ISO timestamps that differ by at most ${TOLERANCE_MS} ms`); return true; }
        return false;
    }
    if (typeof a === 'number' && typeof b === 'number' && NUMERIC_TOLERANCE[key] !== undefined && Math.abs(a - b) <= NUMERIC_TOLERANCE[key]) {
        used(`\`${key}\` within ${NUMERIC_TOLERANCE[key]}`); return true;
    }
    return false;
}

function deepDiff(a, b, p = '$', key = '', out = []) {
    if (out.length >= 12) return out;
    if (Array.isArray(a) || Array.isArray(b)) {
        if (!Array.isArray(a) || !Array.isArray(b)) { out.push({ path: p, node: a, rust: b }); return out; }
        if (a.length !== b.length) out.push({ path: `${p}.length`, node: a.length, rust: b.length });
        for (let i = 0; i < Math.min(a.length, b.length); i++) deepDiff(a[i], b[i], `${p}[${i}]`, key, out);
        return out;
    }
    if (a && b && typeof a === 'object' && typeof b === 'object') {
        for (const k of new Set([...Object.keys(a), ...Object.keys(b)])) {
            if (!(k in a)) out.push({ path: `${p}.${k}`, node: '<absent>', rust: b[k] });
            else if (!(k in b)) out.push({ path: `${p}.${k}`, node: a[k], rust: '<absent>' });
            else deepDiff(a[k], b[k], `${p}.${k}`, k, out);
        }
        return out;
    }
    if (!leafEqual(a, b, key)) out.push({ path: p, node: a, rust: b });
    return out;
}

const COMPARED_HEADERS = [/^content-type$/, /^cache-control$/, /^vary$/, /^access-control-/, /^retry-after$/, /^location$/, /^content-security-policy/, /^x-/,
    /^referrer-policy$/, /^permissions-policy$/, /^strict-transport-security$/, /^content-disposition$/, /^last-modified$/, /^accept-ranges$/, /^content-range$/,
    /^allow$/, /^content-encoding$/, /^www-authenticate$/, /^cross-origin-/, /^timing-allow-origin$/];

function headerView(res) {
    const view = {};
    for (const [k, v] of Object.entries(res.headers)) {
        if (COMPARED_HEADERS.some(re => re.test(k))) {
            let value = String(v).replace(/127\.0\.0\.1:\d+/g, '127.0.0.1:<port>');
            if (k === 'vary') value = value.split(',').map(s => s.trim().toLowerCase()).filter(Boolean).sort().join(', ');
            if (k === 'retry-after' && /^\d+$/.test(value)) value = Number(value);
            view[k] = value;
        }
    }
    // the kind here; compareResponses compares the exact value when the bodies were compared unaltered
    if (res.headers.etag !== undefined) view['etag'] = /^W\//.test(String(res.headers.etag)) ? '<weak etag>' : '<strong etag>';
    return view;
}

function textOf(buf) { return buf.toString('utf8'); }
const isTextType = (ct) => /^(?:text\/|application\/(?:json|javascript|xml|manifest\+json)|image\/svg|application\/.*\+json)/.test(ct || '') || /webmanifest/.test(ct || '');

function normText(text, ct, st, ctx) {
    let t = text.replace(/127\.0\.0\.1:\d+/g, '127.0.0.1:<port>');
    if (/text\/calendar/.test(ct)) t = t.replace(/^DTSTAMP:\d{8}T\d{6}Z$/gm, () => { used('DTSTAMP (generation time) lines of .ics files'); return 'DTSTAMP:<now>'; });
    if (/text\/html/.test(ctx.ct) && /<title>Error<\/title>/.test(t)) {
        // Express' default error page: in non-production mode it prints the JS stack trace (with file paths of the Node
        // tree), in production only the status text, which is what the Rust server always prints. Status and headers are still compared.
        t = t.replace(/<pre>([\s\S]*?)<\/pre>/, (m, inner) => {
            const stack = /&nbsp; &nbsp;at /.test(inner);
            if (stack || (ctx.pairHasStack && /^[A-Za-z ]+$/.test(inner))) { used('text inside <pre> of the default HTML error page (Node dev: stack trace, Rust: status text)'); return '<pre><error-page></pre>'; }
            return m;
        });
    }
    return t;
}

/** null when every answer of a parallel burst has the same status, ETag and body bytes, else the groups of answers. */
function burstDifference(answers) {
    const key = (a) => (a.error ? `ERROR ${a.error}` : `${a.status} ${a.headers.etag || '-'} ${a.body.length} bytes sha1 ${crypto.createHash('sha1').update(a.body).digest('hex').slice(0, 12)}`);
    const groups = new Map();
    for (const a of answers) groups.set(key(a), (groups.get(key(a)) || 0) + 1);
    return groups.size === 1 ? null : [...groups.entries()].map(([k, n]) => `${n}x ${k}`).join('; ');
}

function compareResponses(spec, node, rust, ctxs, now) {
    const diffs = [];
    const add = (kind, detail) => diffs.push({ kind, ...detail });
    if (spec.parallel && (node.burst || rust.burst)) add('parallel', { node: node.burst || `all ${spec.parallel} equal`, rust: rust.burst || `all ${spec.parallel} equal` });
    if (node.error || rust.error) {
        if (node.error && rust.error) return diffs;
        add('transport', { node: node.error ? `ERROR ${node.error}` : `HTTP ${node.status}`, rust: rust.error ? `ERROR ${rust.error}` : `HTTP ${rust.status}` });
        return diffs;
    }
    if (node.status !== rust.status) add('status', { node: node.status, rust: rust.status });
    const hn = headerView(node), hr = headerView(rust);
    let bodyAltered = false;
    // body
    const ctN = node.headers['content-type'] || '', ctR = rust.headers['content-type'] || '';
    let bodyEqual = Buffer.compare(node.body, rust.body) === 0;
    if (!bodyEqual) {
        const sN = ctxs.node, sR = ctxs.rust;
        const textual = isTextType(ctN) || isTextType(ctR) || node.body.length === 0 || rust.body.length === 0;
        if (textual) {
            let jn, jr;
            try { jn = JSON.parse(textOf(node.body)); jr = JSON.parse(textOf(rust.body)); } catch { jn = undefined; }
            if (jn !== undefined) {
                const ctx = { isAuth: spec.path.startsWith('/api/auth'), ct: ctN, n: spec.n, path: spec.path };
                const nn = normJson(jn, '', sN, ctx), nr = normJson(jr, '', sR, { ...ctx, ct: ctR });
                const d = deepDiff(nn, nr);
                bodyAltered = JSON.stringify(nn) !== JSON.stringify(jn) || JSON.stringify(nr) !== JSON.stringify(jr);
                if (d.length) add('body', { node: truncate(textOf(node.body)), rust: truncate(textOf(rust.body)), fields: d });
                else bodyEqual = true;
            } else {
                const pairHasStack = /&nbsp; &nbsp;at /.test(textOf(node.body)) || /&nbsp; &nbsp;at /.test(textOf(rust.body));
                const tn = normText(textOf(node.body), ctN, sN, { ct: ctN, n: spec.n, pairHasStack }), tr = normText(textOf(rust.body), ctR, sR, { ct: ctR, n: spec.n, pairHasStack });
                bodyAltered = tn !== textOf(node.body) || tr !== textOf(rust.body);
                if (tn !== tr) add('body', { node: truncate(tn), rust: truncate(tr), fields: [{ path: 'text', node: firstDiffContext(tn, tr, 'a'), rust: firstDiffContext(tn, tr, 'b') }] });
                else bodyEqual = true;
            }
        } else {
            add('body', { node: `${node.body.length} bytes`, rust: `${rust.body.length} bytes`, fields: [{ path: 'binary', node: node.body.length, rust: rust.body.length }] });
        }
    }
    // headers (content-length only when the body was not altered by a normalisation)
    // (not for HEAD: the length of a body that is not sent cannot be judged once ids/timestamps differ in length)
    if (!bodyAltered && spec.method !== 'HEAD') { hn['content-length'] = node.headers['content-length']; hr['content-length'] = rust.headers['content-length']; }
    // the ETag value is a hash of the body (Express res.send) or size + mtime of the same file (send): exact,
    // unless the body was normalised (timestamps, ids, ports), differs anyway (reported as a body difference)
    // or is not there to judge (HEAD, 304)
    // (a body the comparison only judged equal within a tolerance, e.g. a generated time 1 ms apart, counts as different)
    const bodyExact = Buffer.compare(node.body, rust.body) === 0 || (sortedJson(node.body) !== undefined && sortedJson(node.body) === sortedJson(rust.body));
    let exactEtag = false;
    if (bodyExact && !bodyAltered && !diffs.some(d => d.kind === 'body') && spec.method !== 'HEAD' && node.status !== 304 && rust.status !== 304) {
        exactEtag = true;
        if (node.headers.etag !== undefined) hn['etag'] = node.headers.etag;
        if (rust.headers.etag !== undefined) hr['etag'] = rust.headers.etag;
    } else if (node.headers.etag !== undefined || rust.headers.etag !== undefined) {
        used('ETag value of a normalised or different body, a HEAD answer or a 304 (only weak/strong/absent compared)');
    }
    // HEAD / 304: content-length of an empty body is not meaningful to compare when bodies were altered
    for (const k of new Set([...Object.keys(hn), ...Object.keys(hr)])) {
        if (hn[k] === hr[k]) continue;
        const d = { node: hn[k] ?? '<absent>', rust: hr[k] ?? '<absent>' };
        // equal JSON written in another key order: the Rust bytes must be exactly the Node value with
        // every object's keys sorted (serde_json), and the Rust ETag the Express ETag of those bytes
        if (k === 'etag' && exactEtag && node.headers.etag !== undefined && rust.headers.etag !== undefined) {
            d.keyOrderOnly = sortedJsonEquals(node.body, rust.body) && rust.headers.etag === expressEtag(rust.body);
        }
        add(`header:${k}`, d);
    }
    return diffs;
}

/** `etag(body)` of Express' res.send: weak, byte length in hex, 27 characters of the base64 SHA-1. */
function expressEtag(buf) {
    return `W/"${buf.length.toString(16)}-${crypto.createHash('sha1').update(buf).digest('base64').substring(0, 27)}"`;
}

/** A JSON body re-written with sorted object keys (UTF-8 byte order, as a Rust BTreeMap); undefined if it is no JSON. */
function sortedJson(buf) {
    let value;
    try { value = JSON.parse(textOf(buf)); } catch { return undefined; }
    const byBytes = (a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b));
    const write = (v) => {
        if (Array.isArray(v)) return `[${v.map(write).join(',')}]`;
        if (v && typeof v === 'object') return `{${Object.keys(v).sort(byBytes).map(k => `${JSON.stringify(k)}:${write(v[k])}`).join(',')}}`;
        return JSON.stringify(v);
    };
    return write(value);
}

/** The Node body with sorted keys is exactly the Rust body (and the Node bytes were not sorted already). */
function sortedJsonEquals(nodeBuf, rustBuf) {
    const sorted = sortedJson(nodeBuf);
    return sorted !== undefined && sorted !== textOf(nodeBuf) && sorted === textOf(rustBuf);
}

function truncate(s, n = 600) { return s.length > n ? `${s.slice(0, n)}… (${s.length} chars)` : s; }
function firstDiffContext(a, b, which) {
    let i = 0; while (i < a.length && i < b.length && a[i] === b[i]) i++;
    const s = which === 'a' ? a : b;
    return `…${s.slice(Math.max(0, i - 40), i + 120)}`;
}

// ───────────────────────────── main ─────────────────────────────
async function main() {
    fs.mkdirSync(LOGS, { recursive: true });
    if (!(await portFree(PORT_NODE)) || !(await portFree(PORT_RUST))) throw new Error(`ports ${PORT_NODE}/${PORT_RUST} are not free`);
    if (!fs.existsSync(RUST_BIN)) throw new Error(`Rust binary not found: ${RUST_BIN} (cargo build --offline --bin server with CARGO_TARGET_DIR=${TARGET})`);
    if (!fs.existsSync(path.join(STATIC_DIR, 'index.html'))) throw new Error(`STATIC_DIR has no index.html: ${STATIC_DIR}`);
    const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'lepsi-compare-'));
    const all = [];
    const perScenario = [];
    const started = Date.now();

    for (const scenario of scenarios) {
        if (ONLY && !scenario.name.includes(ONLY)) continue;
        const t0 = Date.now();
        const seedText = materializeSeed(scenario, t0);
        const seedFile = path.join(tmpRoot, `seed-${scenario.name}.json`);
        fs.writeFileSync(seedFile, seedText);
        const knownIds = new Set([...seedText.matchAll(new RegExp(UUID_RE.source, 'g'))].map(m => m[0]));
        for (const r of scenario.requests) for (const m of JSON.stringify([r.path, r.headers || {}, r.json || null, typeof r.body === 'string' ? r.body : '']).matchAll(new RegExp(UUID_RE.source, 'g'))) knownIds.add(m[0]);
        for (const id of Object.keys(JSON.parse(seedText))) knownIds.add(id.split('/')[1]);   // seeded document ids are not "generated"
        const ctxs = { node: sideState(knownIds, t0), rust: sideState(knownIds, t0) };
        let node = null, rust = null;
        process.stdout.write(`${scenario.name} (${scenario.requests.length}) `);
        try {
            node = start('node', scenario, seedFile, tmpRoot);
            rust = start('rust', scenario, seedFile, tmpRoot);
            const [okN, okR] = [await waitReady(PORT_NODE, node), await waitReady(PORT_RUST, rust)];
            if (!okN || !okR) throw new Error(`server did not start: node=${okN} rust=${okR} (see results/logs/${scenario.name}.*.log)`);
            const answers = { node: new Map(), rust: new Map() };
            let n = 0;
            for (const spec of scenario.requests) {
                n++;
                if (spec.delay || scenario.spacing) await sleep(Math.max(spec.delay || 0, scenario.spacing || 0));
                const id = `${scenario.name}#${n}`;
                const res = {};
                for (const [side, port] of [['node', PORT_NODE], ['rust', PORT_RUST]]) {
                    const headers = {};
                    for (const [k, v] of Object.entries(spec.headers || {})) headers[k.toLowerCase()] = v;
                    if (spec.cond) {
                        const src = answers[side].get(spec.cond.ref);
                        let value = src && src.headers ? src.headers[spec.cond.from] : undefined;
                        if (value && spec.cond.weak) value = value.startsWith('W/') ? value.slice(2) : `W/${value}`;
                        if (value && spec.cond.map) value = spec.cond.map(value);   // e.g. several validators, a quoted list
                        if (value) headers[spec.cond.header] = value;
                    }
                    if (spec.parallel) {
                        // a burst of identical requests at once: every answer must be the same (status, ETag, body bytes)
                        const burst = await Promise.all(Array.from({ length: spec.parallel }, () => send(port, spec, headers)));
                        res[side] = { ...burst[0], burst: burstDifference(burst) };
                    } else res[side] = await send(port, spec, headers);
                    if (!answers[side].has(spec.name)) answers[side].set(spec.name, res[side]);
                }
                const diffs = compareResponses({ ...spec, n }, res.node, res.rust, ctxs, Date.now());
                const record = { id, scenario: scenario.name, seq: spec.seq || null, route: spec.route, name: spec.name, method: spec.method, path: spec.path, httpVersion: spec.httpVersion, parallel: spec.parallel,
                    requestHeaders: spec.headers || {}, requestBody: spec.json !== undefined ? spec.json : (spec.body === undefined ? undefined : truncate(Buffer.isBuffer(spec.body) ? `<${spec.body.length} bytes>` : String(spec.body), 200)),
                    node: summarize(res.node), rust: summarize(res.rust), diffs };
                record.nodeStatus = res.node.status ?? 'ERR'; record.rustStatus = res.rust.status ?? 'ERR';
                all.push(record);
                if (process.env.COMPARE_TRACE) fs.appendFileSync(process.env.COMPARE_TRACE, `${id}\t${record.nodeStatus}\t${record.rustStatus}\t${spec.method} ${spec.name}\t${(res.node.body || '').length}/${(res.rust.body || '').length}\n`);   // every status, also of identical answers (debugging the corpus)
                if (VERBOSE && diffs.length) console.log(`\n  DIFF ${id} ${spec.method} ${spec.path}: ${diffs.map(d => d.kind).join(',')}`);
                if (node.exited || rust.exited) { process.stdout.write(`[server exited: node=${node.exited} rust=${rust.exited}] `); }
            }
            process.stdout.write(`done (${Date.now() - t0} ms)\n`);
        } catch (e) {
            process.stdout.write(`FAILED: ${e.message}\n`);
            all.push({ id: `${scenario.name}#setup`, scenario: scenario.name, route: 'harness', name: 'scenario setup', method: '-', path: '-', node: {}, rust: {}, diffs: [{ kind: 'harness', node: e.message, rust: '' }] });
        } finally {
            await stop(node); await stop(rust);
        }
        perScenario.push({ name: scenario.name, env: scenario.env, requests: scenario.requests.length });
    }
    fs.rmSync(tmpRoot, { recursive: true, force: true });
    return { all, perScenario, ms: Date.now() - started };
}

function summarize(res) {
    if (!res) return null;
    if (res.error) return { error: res.error };
    return { status: res.status, headers: headerView(res), contentLength: res.headers['content-length'], body: isTextType(res.headers['content-type']) || res.body.length === 0 ? truncate(textOf(res.body), FULL ? 1000000 : 1200) : `<${res.body.length} bytes ${res.headers['content-type'] || ''}>` };
}

// ───────────────────────────── report ─────────────────────────────
function classify(record) {
    if (!record.diffs.length) return null;
    const hits = record.diffs.map(d => KNOWN.find(k => k.matches(record, d)));
    if (!hits.every(Boolean)) return null;
    return [...new Map(hits.map(h => [h.id, h])).values()];
}

function writeReport({ all, perScenario, ms }) {
    const groups = new Map();
    const different = [];
    for (const r of all) {
        const g = groups.get(r.route) || { total: 0, same: 0, bcd: 0, open: 0, unknown: 0 };
        g.total++;
        if (!r.diffs.length) g.same++;
        else {
            const k = classify(r);
            r.known = k ? k.map(({ id, cls, reason }) => ({ id, cls, reason })) : null;
            if (!k) g.unknown++; else if (k.some(x => x.cls === 'a')) g.open++; else g.bcd++;
            different.push(r);
        }
        groups.set(r.route, g);
    }
    const total = all.length, same = all.filter(r => !r.diffs.length).length;
    const unknown = different.filter(r => !r.known).length;
    const out = [];
    out.push('# Differential test: Node server vs Rust port', '');
    out.push(`Generated by \`tools/compare/run.js\`. ${total} requests in ${perScenario.length} scenarios (fresh server pair and fresh seed per scenario), ${(ms / 1000).toFixed(1)} s.`, '');
    const openCount = different.filter(r => r.known && r.known.some(x => x.cls === 'a')).length;
    out.push(`**Identical: ${same}. Different: ${different.length}, of which ${openCount} with an open deviation of the Rust port (class a), ${different.length - unknown - openCount} explained as b/c/d only, ${unknown} not known.**`, '');
    out.push('## Summary per route group', '', '| Route group | Requests | Identical | Different, explained (b/c/d only) | Different, with an open Rust deviation (a) | Different, not known |', '| --- | ---: | ---: | ---: | ---: | ---: |');
    for (const [name, g] of [...groups.entries()].sort()) out.push(`| ${name} | ${g.total} | ${g.same} | ${g.bcd} | ${g.open} | ${g.unknown} |`);
    out.push('', '## Status codes answered by the Node server per route group (coverage of the corpus)', '', '| Route group | Status codes (count) |', '| --- | --- |');
    for (const name of [...groups.keys()].sort()) {
        const h = {};
        for (const r of all.filter(x => x.route === name)) h[r.nodeStatus] = (h[r.nodeStatus] || 0) + 1;
        out.push(`| ${name} | ${Object.entries(h).sort().map(([k, v]) => `${k}: ${v}`).join(', ')} |`);
    }
    out.push('', '## Scenarios', '', '| Scenario | Requests | Environment (both servers) |', '| --- | ---: | --- |');
    for (const s of perScenario) out.push(`| ${s.name} | ${s.requests} | ${Object.keys(s.env).length ? '`' + Object.entries(s.env).map(([k, v]) => `${k}=${/SECRET|TOKEN/.test(k) ? '<set>' : v}`).join(' ') + '`' : '(defaults)'} |`);
    out.push('', '## Normalisations applied', '', 'Rules that treated legitimately different values as equal (count = how often a rule fired):', '');
    for (const [rule, count] of [...norm.applied.entries()].sort((a, b) => b[1] - a[1])) out.push(`- ${rule}: ${count}`);
    out.push('- The `Date`, `Connection`, `Keep-Alive`, `Content-Length` (not for HEAD, and not when the body was normalised) and `Transfer-Encoding` headers are not compared; `ETag` exactly (by kind only, weak/strong/absent, when the body was normalised, for HEAD and for 304), `Vary` as a set; `X-Powered-By` is covered by the `x-*` rule (absent on both).',
        '- Both servers get the same environment: `PATH`, `TZ=Europe/Prague`, `HOST`, `PORT` (different port), `STATIC_DIR` and the scenario variables. Node additionally gets `NODE_PATH`, `SEED_FILE`; Rust gets `DEV_FAKE_BACKEND=1`, `DEV_SEED_FILE`. Both run in an empty temporary directory with no other variables.', '');
    const known = different.filter(r => r.known), notKnown = different.filter(r => !r.known);
    const section = (title, list) => {
        out.push(`## ${title} (${list.length})`, '');
        for (const r of list) {
            out.push(`### ${r.id} [${r.route}] ${r.name}`, '', `\`${r.method} ${r.path.length > 140 ? r.path.slice(0, 140) + '…' : r.path}${r.httpVersion ? ` HTTP/${r.httpVersion}` : ''}\`${r.parallel ? ` (${r.parallel} at once)` : ''}${r.seq ? ` (sequence ${r.seq})` : ''}${r.known ? `  ->  known ${r.known.map(k => `${k.id} (${k.cls})`).join(', ')}` : ''}`, '');
            if (Object.keys(r.requestHeaders || {}).length) out.push(`Request headers: \`${JSON.stringify(r.requestHeaders).slice(0, 300)}\``, '');
            if (r.requestBody !== undefined) out.push(`Request body: \`${JSON.stringify(r.requestBody).slice(0, 300)}\``, '');
            out.push('| | Node | Rust |', '| --- | --- | --- |');
            for (const d of r.diffs) {
                if (d.fields) for (const f of d.fields) out.push(`| body ${f.path} | ${cell(f.node)} | ${cell(f.rust)} |`);
                else out.push(`| ${d.kind} | ${cell(d.node)} | ${cell(d.rust)} |`);
            }
            out.push('', `Node response: \`${r.node && r.node.status}\` ${cell(r.node && (r.node.error || r.node.body), 500)}`, '', `Rust response: \`${r.rust && r.rust.status}\` ${cell(r.rust && (r.rust.error || r.rust.body), 500)}`, '');
        }
    };
    const byKnown = new Map();
    for (const r of known) for (const k of r.known) { const e = byKnown.get(k.id) || { ...k, n: 0, examples: [] }; e.n++; if (e.examples.length < 3) e.examples.push(r.id); byKnown.set(k.id, e); }
    out.push('## Known differences by class', '', '| Id | Class | Requests | Explanation | Examples |', '| --- | --- | ---: | --- | --- |');
    for (const e of [...byKnown.values()].sort((a, b) => (a.cls + a.id).localeCompare(b.cls + b.id, 'en', { numeric: true }))) out.push(`| ${e.id} | ${e.cls} | ${e.n} | ${e.reason.replace(/\|/g, '\\|')} | ${e.examples.join(', ')} |`);
    out.push('', 'Classes: a = deviation of the Rust port (open), b = documented in PORTING.md, c = artefact of the fake backends, d = Node quirk/bug not copied by Rust.', '');
    section('Differences that are not known', notKnown);
    section('Known differences', known);
    fs.writeFileSync(path.join(RESULTS, 'report.md'), out.join('\n') + '\n');
    fs.writeFileSync(path.join(RESULTS, 'diff.json'), JSON.stringify({ total, identical: same, open: different.filter(r => r.known && r.known.some(x => x.cls === 'a')).length, different: different.length, unknown, scenarios: perScenario, normalisations: Object.fromEntries(norm.applied), differences: different }, null, 1) + '\n');
    return { total, same, different: different.length, unknown };
}
function cell(v, n = 160) {
    if (v === undefined || v === null) return '';
    const s = typeof v === 'string' ? v : JSON.stringify(v);
    return '`' + truncate(s, n).replace(/`/g, "'").replace(/\|/g, '\\|').replace(/\r?\n/g, '\\n') + '`';
}

main().then((result) => {
    const s = writeReport(result);
    console.log(`\n${s.total} requests, ${s.same} identical, ${s.different} different, ${s.unknown} not known. Report: tools/compare/results/report.md`);
    killAll();
    process.exit(s.unknown ? 1 : 0);
}).catch((e) => { console.error(e); killAll(); process.exit(2); });

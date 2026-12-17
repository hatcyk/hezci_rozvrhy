'use strict';
// Differences that are understood. An entry matches a difference record
// (request record + one diff {kind, node, rust, fields}); a request counts as
// "known" only when EVERY one of its differences matches an entry.
//
// cls: a = deviation of the Rust port (open: not fixed, listed so that a NEW
//          difference stands out; the report lists them as "open")
//      b = documented in server-rs/PORTING.md "Known differences from the Node server"
//      c = artefact of the two fake backends
//      d = Node quirk or bug that the Rust server does not copy
const header = (r, side, name) => ((r[side] && r[side].headers) || {})[name];
const ctOf = (r, side) => header(r, side, 'content-type') || '';
const isJson = (r) => /json/.test(ctOf(r, 'node'));
const pathOf = (r) => r.path.split('?')[0];
const bodyOf = (r, side) => (r[side] && r[side].body) || '';
const field = (d, p) => d.fields && d.fields.length > 0 && d.fields.every(f => p.test(f.path));
const named = (r, list) => list.some(n => (n instanceof RegExp ? n.test(r.name) : r.name === n));

// Express matches route paths case-insensitively (also the static /admin); the port does not.
const upperCasePath = (r) => /\/[A-Z-]{3,}(?=\/|$)|\.ICS$/.test(pathOf(r)) && r.node.status < 400 && r.node.status !== r.rust.status || (/\/[A-Z-]{3,}(?=\/|$)|\.ICS$/.test(pathOf(r)) && r.node.status !== 404 && r.rust.status === 404);

module.exports = [
    // ───── b: documented ─────
    { id: 'B2', cls: 'b', reason: 'PORTING.md: route paths are case-sensitive (Express: case-insensitive)',
        matches: (r) => upperCasePath(r) },
    { id: 'B3', cls: 'b', reason: 'PORTING.md: GET /api/groups/__proto__ (constructor, toString, ...) and non-object classGroups',
        matches: (r) => r.route === 'groups' && /^\/api\/groups\/(?:__proto__|constructor|toString|hasOwnProperty|0|1|length)$/.test(pathOf(r)) },
    { id: 'B4', cls: 'b', reason: 'PORTING.md: JSON bodies serde_json rejects answer 400 where JSON.parse takes them (lone surrogate escapes, 1e400)',
        matches: (r) => r.route === 'csp-report' && named(r, ['lone surrogate escape', 'giant number']) },
    { id: 'B6', cls: 'b', reason: 'PORTING.md: Content-Encoding br / zstd answers 415 (no decoder); body-parser 2.4 (package-lock) decodes them, so data that is not zstd is a 400 in Node. Fires only with up-to-date node_modules: body-parser 2.2 has no zstd and answers 415 like the port',
        matches: (r) => named(r, ['unknown content-encoding']) && r.node.status === 400 && r.rust.status === 415 },
    { id: 'B7', cls: 'b', reason: 'PORTING.md: JSON object keys are written in sorted order (serde_json), Node keeps insertion order; the JSON is equal, the bytes and so the Express ETag of res.json differ (run.js checks that the Rust bytes are the Node value with sorted keys and that the Rust ETag is the Express ETag of them)',
        matches: (r, d) => d.kind === 'header:etag' && d.keyOrderOnly === true },
    { id: 'B8', cls: 'b', reason: 'PORTING.md: the admin headers (no-cache, enforced CSP, X-Robots-Tag) go on every spelling of an admin path; Node decides on the raw req.path, so /ADMIN (served by the case-insensitive route) gets the public headers',
        matches: (r, d) => r.route === 'static' && /^\/admin(?:\/|\.html)?$/i.test(pathOf(r)) && !/^\/admin(?:\/|\.html)?$/.test(pathOf(r))
            && ['header:cache-control', 'header:content-security-policy', 'header:x-robots-tag'].includes(d.kind) && /no-cache|noindex|default-src/.test(String(d.rust)) },
    { id: 'B5c', cls: 'b', reason: 'PORTING.md: defs quirks: body length follows the different groups value',
        matches: (r, d) => d.kind === 'header:content-length' && r.route === 'groups' && /\/api\/groups\/(?:__proto__|constructor|toString|hasOwnProperty|0|1|length)$/.test(pathOf(r)) },

    // ───── c: fake backends ─────
    { id: 'C4', cls: 'c', reason: 'the dispatch to GitHub cannot succeed in either fake: Node refuses fetch() (no-network.js: githubStatus null, message "network blocked in tests: fetch"), the Rust FakeHttp answers 404 (githubStatus 404, empty message); the 502 github_error is the same',
        matches: (r) => r.scenario === 'admin-dispatch' },
    { id: 'C2', cls: 'c', reason: 'Rust FakeMessaging puts `messageId: fake-message-N` into every response; the Node fake gives none',
        matches: (r, d) => r.route === 'debug' && /test-notification-all|simulate-change/.test(r.path) && (field(d, /\.messageId$/) || d.kind === 'header:content-length') },

    // ───── d: Node quirks ─────
    { id: 'D1', cls: 'd', reason: 'Node (cors package) adds Content-Length: 0 to the 204 of a preflight; the port sets it too, but hyper never writes Content-Length for a 204 (RFC 9110 8.6), PORTING.md',
        matches: (r, d) => d.kind === 'header:content-length' && r.method === 'OPTIONS' && r.node.status === 204 && r.rust.status === 204 && d.node === '0' && d.rust === '<absent>' },
    { id: 'D2', cls: 'd', reason: 'Node derives debug mock times without a zone from the process TZ (here UTC), the port always reads them as Prague time (identical when TZ=Europe/Prague, as in every other scenario)',
        matches: (r) => r.scenario === 'debug-utc' },
    { id: 'D3', cls: 'd', reason: 'Node reports an invalid mock time as "Invalid time zone specified: Europe/Prague" (RangeError of date-fns-tz); Rust says "Invalid time value"',
        matches: (r, d) => r.route === 'debug' && ((d.kind === 'body' && d.fields && d.fields.every(f => f.path === '$.error' && /Invalid time zone/.test(String(f.node)))) || (d.kind === 'header:content-length' && /Invalid time zone/.test(bodyOf(r, 'node')))) },
    { id: 'D4', cls: 'd', reason: 'Rust additionally requires a body userId next to the path userId to be the signed-in user (hardening, see auth_middleware.rs); Node ignores it',
        matches: (r) => r.route === 'favorites' && /body userId (?:of another user|malformed) beside the path/.test(r.name) },

    // ───── a: deviations of the port (open) ─────
    // none
];

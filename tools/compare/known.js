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
    { id: 'B1', cls: 'b', reason: 'PORTING.md: no ETag/304 on JSON API responses (Express adds a weak ETag)',
        matches: (r, d) => (d.kind === 'header:etag' && isJson(r) && d.rust === '<absent>')
            || (r.node.status === 304 && r.rust.status === 200 && r.route !== 'static' && ['status', 'body', 'header:etag', 'header:content-length', 'header:content-type'].includes(d.kind)) },
    { id: 'B2', cls: 'b', reason: 'PORTING.md: route paths are case-sensitive (Express: case-insensitive)',
        matches: (r) => upperCasePath(r) },
    { id: 'B3', cls: 'b', reason: 'PORTING.md: GET /api/groups/__proto__ (constructor, toString, ...) and non-object classGroups',
        matches: (r) => r.route === 'groups' && /^\/api\/groups\/(?:__proto__|constructor|toString|hasOwnProperty|0|1|length)$/.test(pathOf(r)) },
    { id: 'B4', cls: 'b', reason: 'PORTING.md: CSP report bodies serde_json rejects (400), charset utf-16 / Content-Encoding (415)',
        matches: (r) => r.route === 'csp-report' && named(r, ['gzip', 'lone surrogate escape', 'giant number', 'charset=utf-16']) },
    { id: 'B5', cls: 'b', reason: 'PORTING.md: PragueTimeInfo.time is an RFC 3339 instant with offset in Rust',
        matches: (r, d) => d.kind === 'body' && r.route === 'debug' && /lesson-reminder-status/.test(r.path) && field(d, /^\$\.pragueTime\.time$/) },
    { id: 'B5b', cls: 'b', reason: 'PORTING.md: PragueTimeInfo.time (the body is longer by the offset)',
        matches: (r, d) => d.kind === 'header:content-length' && r.route === 'debug' && /lesson-reminder-status/.test(r.path) && r.node.status === 200 && r.rust.status === 200 },
    { id: 'B5c', cls: 'b', reason: 'PORTING.md: defs quirks: body length follows the different groups value',
        matches: (r, d) => d.kind === 'header:content-length' && r.route === 'groups' && /\/api\/groups\/(?:__proto__|constructor|toString|hasOwnProperty|0|1|length)$/.test(pathOf(r)) },

    // ───── c: fake backends ─────
    { id: 'C1', cls: 'c', reason: 'DevVerifier of the Rust fake backend knows only `valid:<uid>`: no `#<auth_time>` suffix and no auth_time claim (the Node fake returns 1762000000), so the legacy-id session logic of /api/auth cannot be reached',
        matches: (r) => r.route === 'auth' && named(r, ['token with auth_time suffix', 'legacy id owned: repeated (same session)', 'legacy id owned: other session', 'legacy id of a recorded migration']) },
    { id: 'C4', cls: 'c', reason: 'the dispatch to GitHub cannot succeed in either fake: Node refuses fetch() (no-network.js: githubStatus null, message "network blocked in tests: fetch"), the Rust FakeHttp answers 404 (githubStatus 404, empty message); the 502 github_error is the same',
        matches: (r) => r.scenario === 'admin-dispatch' },
    { id: 'C2', cls: 'c', reason: 'Rust FakeMessaging puts `messageId: fake-message-N` into every response; the Node fake gives none',
        matches: (r, d) => r.route === 'debug' && /test-notification-all|simulate-change/.test(r.path) && (field(d, /\.messageId$/) || d.kind === 'header:content-length') },

    // ───── d: Node quirks ─────
    { id: 'D1', cls: 'd', reason: 'Node (cors package) adds Content-Length: 0 to the 204 of a preflight; a 204 has no content (RFC 9110)',
        matches: (r, d) => d.kind === 'header:content-length' && r.method === 'OPTIONS' && r.node.status === 204 && r.rust.status === 204 && d.node === '0' && d.rust === '<absent>' },
    { id: 'D2', cls: 'd', reason: 'Node derives debug mock times without a zone from the process TZ (here UTC), the port always reads them as Prague time (identical when TZ=Europe/Prague, as in every other scenario)',
        matches: (r) => r.scenario === 'debug-utc' },
    { id: 'D3', cls: 'd', reason: 'Node reports an invalid mock time as "Invalid time zone specified: Europe/Prague" (RangeError of date-fns-tz); Rust says "Invalid time value"',
        matches: (r, d) => r.route === 'debug' && ((d.kind === 'body' && d.fields && d.fields.every(f => f.path === '$.error' && /Invalid time zone/.test(String(f.node)))) || (d.kind === 'header:content-length' && /Invalid time zone/.test(bodyOf(r, 'node')))) },
    { id: 'D4', cls: 'd', reason: 'Rust additionally requires a body userId next to the path userId to be the signed-in user (hardening, see auth_middleware.rs); Node ignores it',
        matches: (r) => r.route === 'favorites' && /body userId (?:of another user|malformed) beside the path/.test(r.name) },

    // ───── a: deviations of the port (open) ─────
    { id: 'A1', cls: 'a', reason: 'serve_static (routes/mod.rs) falls through only on 404; ServeDir answers 500 (ENAMETOOLONG) for a path of ~1 kB, so GET /api/groups/<very long id> gives 500 (Node 200)',
        matches: (r) => r.rust.status === 500 && /very long id/.test(r.name) },
    { id: 'A2', cls: 'a', reason: 'routes/debug.rs simulate-change: `changeId` is the path `changes/<id>` returned by Store::add (Node: the id)',
        matches: (r, d) => r.route === 'debug' && /simulate-change/.test(r.path) && field(d, /^\$\.changeId$/) },
    { id: 'A3', cls: 'a', reason: 'static files are served without `; charset=utf-8` in Content-Type (Express: text/html; charset=utf-8, text/javascript; charset=utf-8, ...)',
        matches: (r, d) => d.kind === 'header:content-type' && String(d.node).startsWith(`${d.rust};`) },
    { id: 'A4', cls: 'a', reason: '304 answers of static files omit Cache-Control and Accept-Ranges (Express sends them, so a cache keeps the updated headers)',
        matches: (r, d) => r.node.status === 304 && r.rust.status === 304 && (d.kind === 'header:cache-control' || d.kind === 'header:accept-ranges') },
    { id: 'A5', cls: 'a', reason: 'Range handling of static files: unknown unit and multiple ranges answer 416 (Express ignores them: 200), If-Range with another validator still answers 206 (Express: 200)',
        matches: (r) => r.route === 'static' && /^Range (?:two ranges|bad unit|\+ If-Range other)$/.test(r.name) },
    { id: 'A6', cls: 'a', reason: 'error answers of static files / unknown ical paths carry an empty body and no Content-Type (Express: HTML error page) - same status',
        matches: (r, d) => r.node.status === r.rust.status && bodyOf(r, 'rust') === '' && /text\/html/.test(ctOf(r, 'node')) && ['body', 'header:content-type', 'header:content-length', 'header:content-security-policy', 'header:accept-ranges', 'header:etag', 'header:last-modified'].includes(d.kind) },
    { id: 'A7', cls: 'a', reason: 'paths with `.` / `..` segments (`/js/./app.js`, `/css/../js/app.js`, `/.`) are not normalised: 404 (Express serves the file / redirects)',
        matches: (r) => r.route === 'static' && /^path \/(?:css\/\.\.\/js\/app\.js|js\/\.\/app\.js|\.)$/.test(r.name) },
    { id: 'A8', cls: 'a', reason: 'malformed percent escapes: Express answers 400 (URIError page) for route params, 404 "Cannot GET /%25ZZ" for static paths; the port answers its own JSON 400 / 404 text / 400 for invalid UTF-8',
        matches: (r) => /%ZZ|%C0%AE/.test(r.path) },
    { id: 'A9', cls: 'a', reason: 'no global body parser: charset / Content-Encoding of JSON bodies are ignored (Node: 415 for latin1 and unknown codings, gzip bodies are inflated) and a malformed or oversized body to an unknown path is 404 (Node: 400/413)',
        matches: (r) => (r.route === 'auth' && named(r, ['charset=latin1', 'gzip body', 'unknown content-encoding'])) || (r.route === 'other' && /^POST (?:\/ |\/api\/unknown )?(?:malformed JSON|60 kB)/.test(r.name)) || r.scenario === 'admin-body-errors' },
    { id: 'A10', cls: 'a', reason: '`/api/admin/` (root with a trailing slash) is not guarded by the admin middleware: 404 (Node: 503/401/429 as for every admin path)',
        matches: (r) => pathOf(r) === '/api/admin/' },
    { id: 'A12', cls: 'a', reason: 'Content-Type of a .map file is text/plain (Express: application/json; charset=utf-8)',
        matches: (r, d) => d.kind === 'header:content-type' && /\.map(?:\?|$)/.test(r.path) },
    { id: 'A13', cls: 'a', reason: 'serve_static (routes/mod.rs) treats only /admin and /admin/ as admin: /admin.html and /admin/* get `Cache-Control: public, max-age=0` instead of the `no-cache` of the admin headers (Node: no-cache)',
        matches: (r, d) => d.kind === 'header:cache-control' && /^\/admin(?:\.html|\/.+)$/.test(pathOf(r)) && d.node === 'no-cache' },
    { id: 'A11', cls: 'a', reason: 'a request with a wrong method to an existing route is 404 as in Node, but carries an `Allow` header',
        matches: (r, d) => d.kind === 'header:allow' && d.node === '<absent>' },
];

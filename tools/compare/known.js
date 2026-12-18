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
/** The id (3rd segment after /api/data/timetables/, percent-decoded) of a timetable request, null for other paths. */
const dataTimetableId = (r) => {
    const m = /^\/api\/data\/timetables\/[^/]+\/([^/]+)\/[^/]+\/?$/.exec(pathOf(r));
    if (!m || r.route !== 'data') return null;
    try { return decodeURIComponent(m[1]); } catch { return null; }
};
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

    { id: 'C5', cls: 'c', reason: 'the fake token `valid:` (empty uid): the Node fake verifier returns uid "" and requireUser accepts it, the Rust DevVerifier (bootstrap.rs) refuses an empty uid with 401. A real Firebase token never has an empty uid, and the Rust `authenticate` itself has no such check',
        matches: (r) => r.route === 'data' && /empty uid/.test(r.name) && r.node.status === 200 && r.rust.status === 401 },

    // ───── a: deviations between the two implementations of the read API /api/data (open) ─────
    // Each entry says which side the contract (server-rs/STORAGE.md "Read API") supports, or that it is silent.
    { id: 'A1', cls: 'a', reason: 'timetable id with a C1 control character (U+0080-U+009F, percent-encoded): Rust refuses it with 400 "Invalid timetable" (`char::is_control` = Unicode Cc, C0 + DEL + C1), Node accepts it and reads the document (its regex is [\\u0000-\\u001f\\u007f]). STORAGE.md says "a control character": contract silent on C1',
        matches: (r) => dataTimetableId(r) !== null && /[\u0080-\u009f]/.test(dataTimetableId(r)) && r.node.status !== 400 && r.rust.status === 400 },
    { id: 'A2', cls: 'a', reason: 'timetable id length: Node counts code points (`Array.from(id).length`), Rust counts UTF-16 units (`js_length`), so an id of 33-64 characters outside the BMP (emoji) is accepted by Node (200/404) and refused by Rust (400 "Invalid timetable"); an id of 64 code points with 65-128 units likewise. STORAGE.md says "longer than 64 characters": contract silent; the Node unit test expects code points (64 emoji pass), the Rust unit test UTF-16 units (33 emoji fail)',
        matches: (r) => { const id = dataTimetableId(r); return id !== null && !/[\u0000-\u001f\u007f-\u009f]/.test(id) && [...id].length <= 64 && id.length > 64 && r.node.status !== 400 && r.rust.status === 400; } },
    { id: 'A3', cls: 'a', reason: 'an empty path segment (empty id `/timetables/Class//Actual`, empty type `/timetables//C1/Actual`, empty aggregate id `/aggregates//`): Express does not match an empty `:param` and answers its 404 page, Rust routes it and answers 400 "Invalid timetable" / "Invalid aggregate". STORAGE.md lists an empty id as 400 and the aggregate 400 as "unless the id is one of the four": Node violates the contract',
        matches: (r) => r.route === 'data' && r.node.status === 404 && r.rust.status === 400 && /^\/api\/data\/(?:timetables\/(?:\/[^/]+\/[^/]+|[^/]+\/\/[^/]+)\/?|aggregates\/\/)$/.test(pathOf(r)) },
    { id: 'A4', cls: 'a', reason: 'JSON numbers that are not exactly representable (ratio 0.142857..., 123456789.123456789): Node prints the shortest round-trip form of the double it parsed, serde_json (no `float_roundtrip` feature in Cargo.toml) parses the stored text up to 1 ulp off, so Rust prints another digit string (123456789.12345679 / 123456789.1234568). Same stored document, different bytes. STORAGE.md: contract silent ("the stored document")',
        matches: (r, d) => r.route === 'data' && ((d.kind === 'body' && d.fields.length > 0 && d.fields.every(f => typeof f.node === 'number' && typeof f.rust === 'number' && f.node !== f.rust && Math.abs(f.node - f.rust) <= Math.abs(f.node) * 1e-14))
            || (d.kind === 'header:content-length' && r.diffs.some(x => x.kind === 'body' && x.fields.every(f => typeof f.node === 'number' && typeof f.rust === 'number')))) },
    { id: 'A5', cls: 'a', reason: 'raw non-ASCII bytes in the request target (not valid HTTP): Node\'s parser refuses them with an empty 400, hyper accepts them and the route decodes them as UTF-8 (200/404 or its own 400). Contract silent; only a hand-written client sends them (browsers percent-encode)',
        matches: (r) => r.route === 'data' && /[\u0080-\u00ff]/.test(pathOf(r)) },
    { id: 'A7', cls: 'a', reason: 'a key named `__proto__` inside a stored document: Node\'s toJsonValue does `out[key] = ...` on a plain object, which sets the prototype instead of an own property, so the field (and its whole value) vanishes from the answer; Rust writes the stored document as it is. STORAGE.md says the stored document: Node violates the contract (Firestore refuses such field names, a document imported from another store may have one)',
        matches: (r) => r.scenario === 'data-proto-keys' },
    { id: 'A6', cls: 'a', reason: 'a raw space in the request target (`GET /a b HTTP/1.1`): both HTTP stacks answer 400 without a contract body, with different headers. Contract silent',
        matches: (r) => r.route === 'data' && / /.test(pathOf(r)) && r.node.status === 400 && r.rust.status === 400 },
];

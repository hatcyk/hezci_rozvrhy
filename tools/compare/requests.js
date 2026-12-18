'use strict';
// The request corpus of the differential test, as data.
//
// A scenario is one fresh pair of servers (fresh process, fresh seed, own
// environment); its requests are replayed IN ORDER against both, so stateful
// sequences (subscribe -> preferences -> unsubscribe, rate limits, ...) work.
// `seq` names the sequences that belong together.
//
// Request fields:
//   route    report group (groups, auth, status, fcm, debug, cron, favorites, admin, ical, csp-report, static, cors, other)
//   name     short description
//   method, path (sent as is, no normalisation), headers
//   json     object serialised as the JSON body (content-type: application/json added)
//   body     string/Buffer sent as is (headers decide the type)
//   chunked  send with Transfer-Encoding: chunked
//   cond     { header, from: 'etag'|'last-modified', ref: <name of an earlier request> } conditional header taken
//            from the answer of that request (per server)
//            optional `map(value)` rewrites the validator (several values, other forms), `weak` toggles the W/ prefix first
//   delay    ms to wait before the request
//   seq      sequence label
//   httpVersion  '1.0' writes the request line as HTTP/1.0 (default 1.1)
//   parallel N   sends N copies at once (one connection each); every answer must be the same (status, ETag, body)
//   headers  a value that is an array is the field several times, in order; undefined leaves it out (also Host)
const zlib = require('node:zlib');

const SECRET_ADMIN = 'adm-0123456789abcdef0123456789ABCDEF'; // 36 chars
const SECRET_CRON = 'test-secret';
const ADMIN_SECRET = SECRET_ADMIN;

const A = 'anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f';   // in the seed: token, watched, favourites
const B = 'anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70';   // in the seed: no token, empty preferences
const C = 'anon-2d9f8e30-ac3f-4e5d-9b40-3c4d5e6f7081';   // in the seed: two tokens, no notificationsEnabled flag
const LEG = 'anonymous-1700000000000';                   // legacy, in the seed (holds token tok-A-1 too)
const LEG2 = 'anonymous-1700000000001';                  // legacy, in the seed without settings
const LEG_NONE = 'anonymous-1700000000555';              // legacy, not in the seed

let uuidCounter = 0;
/** Fresh valid anon-<uuid v4> ids, not in the seed. */
const fresh = () => {
    uuidCounter++;
    const h = (n, w) => n.toString(16).padStart(w, '0');
    return `anon-${h(0x5a000000 + uuidCounter, 8)}-${h(0xbeef, 4)}-4${h(uuidCounter, 3)}-8${h(0xabc, 3)}-${h(0x100000000000 + uuidCounter, 12)}`;
};

const bearer = (uid) => ({ authorization: `Bearer valid:${uid}` });
const withAuth = (uid, extra = {}) => ({ ...bearer(uid), ...extra });
const admin = (secret = SECRET_ADMIN) => ({ authorization: `Bearer ${secret}` });
const cron = (secret = SECRET_CRON) => ({ authorization: `Bearer ${secret}` });
const JSON_CT = { 'content-type': 'application/json' };

function scenario(name, env, build, patch = {}) {
    const requests = [];
    const add = (route, rname, method, path, opts = {}) => { requests.push({ route, name: rname, method, path, ...opts }); };
    const api = {
        add,
        get: (route, n, p, o) => add(route, n, 'GET', p, o),
        post: (route, n, p, o) => add(route, n, 'POST', p, o),
    };
    build(api);
    return { name, env, patch, requests };
}

const scenarios = [];

// ─────────────────────────────────────────────────────────────────────────
// 1. groups, status, auth, fcm, favorites: default development environment
// ─────────────────────────────────────────────────────────────────────────
scenarios.push(scenario('base-api', {}, ({ add, get, post }) => {
    // ── groups ──
    for (const id of ['C1', 'C2', 'C3', 'NOPE', '1.A', 'C%201', '%E2%82%AC', '%C4%8C1', '__proto__', 'constructor', 'toString', 'hasOwnProperty', '%00', '..']) {
        get('groups', `groups/${id}`, `/api/groups/${id}`);
    }
    get('groups', 'bad percent escape', '/api/groups/%ZZ');
    get('groups', 'trailing slash', '/api/groups/C1/');
    get('groups', 'no id', '/api/groups/');
    get('groups', 'no id, no slash', '/api/groups');
    get('groups', 'sub-path', '/api/groups/C1/extra');
    get('groups', 'query string', '/api/groups/C1?x=1&x=2');
    get('groups', 'double slash', '/api//groups/C1');
    get('groups', 'upper-case path', '/API/GROUPS/C1');
    get('groups', 'very long id', `/api/groups/${'x'.repeat(5000)}`);
    add('groups', 'HEAD', 'HEAD', '/api/groups/C1');
    add('groups', 'POST', 'POST', '/api/groups/C1', { json: {} });
    add('groups', 'PUT', 'PUT', '/api/groups/C1', { json: {} });
    add('groups', 'DELETE', 'DELETE', '/api/groups/C1');
    add('groups', 'OPTIONS', 'OPTIONS', '/api/groups/C1');
    get('groups', 'Accept-Encoding gzip', '/api/groups/C2', { headers: { 'accept-encoding': 'gzip, br' } });

    // ── status ──
    get('status', 'plain', '/api/status');
    for (const q of ['strict=1', 'strict=true', 'strict=TRUE', 'strict=yes', 'strict=0', 'strict=', 'strict=1&strict=0', 'strict[]=1', 'strict=%201', 'x=y']) {
        get('status', `?${q}`, `/api/status?${q}`);
    }
    get('status', 'trailing slash', '/api/status/');
    get('status', 'sub-path', '/api/status/x');
    add('status', 'HEAD', 'HEAD', '/api/status');
    add('status', 'POST', 'POST', '/api/status', { json: {} });
    add('status', 'upper-case', 'GET', '/API/STATUS');
    get('status', 'If-None-Match: *', '/api/status', { headers: { 'if-none-match': '*' } });

    // ── auth ──
    const authSeq = 'auth-basic';
    post('auth', 'empty object', '/api/auth', { json: {}, seq: authSeq });
    post('auth', 'no body at all', '/api/auth', { seq: authSeq });
    post('auth', 'empty body, json content-type', '/api/auth', { headers: JSON_CT, body: '' });
    post('auth', 'owned valid id', '/api/auth', { json: { userId: A }, headers: bearer(A), seq: 'auth-owned' });
    post('auth', 'owned valid id again', '/api/auth', { json: { userId: A }, headers: bearer(A), seq: 'auth-owned' });
    post('auth', 'valid id without token', '/api/auth', { json: { userId: A } });
    post('auth', 'valid id, foreign token', '/api/auth', { json: { userId: A }, headers: bearer(B) });
    post('auth', 'valid id, garbage token', '/api/auth', { json: { userId: A }, headers: { authorization: 'Bearer garbage' } });
    post('auth', 'valid id, Basic auth', '/api/auth', { json: { userId: A }, headers: { authorization: 'Basic dXNlcjpwYXNz' } });
    post('auth', 'lower-case bearer', '/api/auth', { json: { userId: A }, headers: { authorization: `bearer valid:${A}` } });
    post('auth', 'two spaces after Bearer', '/api/auth', { json: { userId: A }, headers: { authorization: `Bearer  valid:${A}` } });
    post('auth', 'token with auth_time suffix', '/api/auth', { json: { userId: A }, headers: bearer(`${A}#1762000999`) });
    post('auth', 'empty uid token (fake-backend artefact)', '/api/auth', { json: { userId: A }, headers: { authorization: 'Bearer valid:' } });
    post('auth', 'unknown valid id with its token', '/api/auth', { json: { userId: fresh() }, headers: undefined });
    const f1 = fresh();
    post('auth', 'new valid id with its token', '/api/auth', { json: { userId: f1 }, headers: bearer(f1) });
    post('auth', 'upper-case uuid', '/api/auth', { json: { userId: A.toUpperCase() }, headers: bearer(A.toUpperCase()) });
    post('auth', 'uuid v1 shape', '/api/auth', { json: { userId: 'anon-0b7f6c1e-8a1d-1c3b-9f2e-1a2b3c4d5e6f' } });
    post('auth', 'userId number', '/api/auth', { json: { userId: 123 } });
    post('auth', 'userId array', '/api/auth', { json: { userId: [A] }, headers: bearer(A) });
    post('auth', 'userId null', '/api/auth', { json: { userId: null } });
    post('auth', 'userId very long', '/api/auth', { json: { userId: 'a'.repeat(10000) } });
    // legacy migration: once, repeated (same session), another session, no stored settings, nothing to prove
    post('auth', 'legacy id owned: moves settings', '/api/auth', { json: { userId: LEG }, headers: bearer(LEG), seq: 'auth-legacy' });
    post('auth', 'legacy id owned: repeated (same session)', '/api/auth', { json: { userId: LEG }, headers: bearer(LEG), seq: 'auth-legacy' });
    post('auth', 'legacy id owned: other session', '/api/auth', { json: { userId: LEG }, headers: bearer(`${LEG}#1762000555`), seq: 'auth-legacy' });
    post('auth', 'legacy id without token', '/api/auth', { json: { userId: LEG2 }, seq: 'auth-legacy' });
    post('auth', 'legacy id without stored settings', '/api/auth', { json: { userId: LEG2 }, headers: bearer(LEG2), seq: 'auth-legacy' });
    post('auth', 'legacy id not in the seed', '/api/auth', { json: { userId: LEG_NONE }, headers: bearer(LEG_NONE), seq: 'auth-legacy' });
    post('auth', 'legacy id, foreign token', '/api/auth', { json: { userId: 'anonymous-1700000000099' }, headers: bearer(A) });
    post('auth', 'legacy id of a recorded migration', '/api/auth', { json: { userId: 'anonymous-1700000000099' }, headers: bearer('anonymous-1700000000099') });
    post('auth', 'legacy id too short', '/api/auth', { json: { userId: 'anonymous-123' }, headers: bearer('anonymous-123') });
    // body problems
    post('auth', 'malformed JSON', '/api/auth', { headers: JSON_CT, body: '{"userId": ' });
    post('auth', 'JSON string (strict mode)', '/api/auth', { headers: JSON_CT, body: '"abc"' });
    post('auth', 'JSON null', '/api/auth', { headers: JSON_CT, body: 'null' });
    post('auth', 'JSON number', '/api/auth', { headers: JSON_CT, body: '5' });
    post('auth', 'JSON array', '/api/auth', { headers: JSON_CT, body: '[1,2]' });
    post('auth', 'text/plain body', '/api/auth', { headers: { 'content-type': 'text/plain' }, body: JSON.stringify({ userId: A }) });
    post('auth', 'form body', '/api/auth', { headers: { 'content-type': 'application/x-www-form-urlencoded' }, body: `userId=${A}` });
    post('auth', 'charset=utf-8', '/api/auth', { headers: { 'content-type': 'application/json; charset=utf-8', ...bearer(A) }, body: JSON.stringify({ userId: A }) });
    post('auth', 'charset=latin1', '/api/auth', { headers: { 'content-type': 'application/json; charset=latin1' }, body: '{}' });
    post('auth', 'content-type vnd+json', '/api/auth', { headers: { 'content-type': 'application/vnd.api+json' }, body: '{}' });
    post('auth', 'BOM in body', '/api/auth', { headers: JSON_CT, body: '\uFEFF{}' });
    post('auth', 'gzip body', '/api/auth', { headers: { 'content-type': 'application/json', 'content-encoding': 'gzip' }, body: zlib.gzipSync('{}') });
    post('auth', 'identity content-encoding', '/api/auth', { headers: { 'content-type': 'application/json', 'content-encoding': 'identity' }, body: '{}' });
    post('auth', 'unknown content-encoding', '/api/auth', { headers: { 'content-type': 'application/json', 'content-encoding': 'zstd' }, body: '{}' });
    post('auth', '60 kB body (limit 50 kB)', '/api/auth', { headers: JSON_CT, body: JSON.stringify({ userId: 'x'.repeat(60000) }) });
    post('auth', '60 kB body, chunked', '/api/auth', { headers: JSON_CT, body: JSON.stringify({ userId: 'x'.repeat(60000) }), chunked: true });
    post('auth', '49 kB body', '/api/auth', { headers: JSON_CT, body: JSON.stringify({ pad: 'x'.repeat(49000) }) });
    get('auth', 'GET', '/api/auth');
    add('auth', 'PUT', 'PUT', '/api/auth', { json: {} });
    add('auth', 'DELETE', 'DELETE', '/api/auth');
    post('auth', 'trailing slash', '/api/auth/', { json: {} });
    post('auth', 'sub-path', '/api/auth/x', { json: {} });
    post('auth', 'upper-case path', '/API/AUTH', { json: {} });
    add('auth', 'HEAD', 'HEAD', '/api/auth');

    // ── fcm: subscribe ──
    const S = '/api/fcm/subscribe';
    const sub = (n, o) => post('fcm', n, S, o);
    sub('no auth', { json: { userId: A, token: 'tok-x' } });
    sub('garbage token', { json: { userId: A, token: 'tok-x' }, headers: { authorization: 'Bearer nope' } });
    sub('foreign token', { json: { userId: A, token: 'tok-x' }, headers: bearer(B) });
    sub('invalid userId format', { json: { userId: 'x', token: 'tok-x' }, headers: bearer('x') });
    sub('userId number', { json: { userId: 5, token: 'tok-x' }, headers: bearer(A) });
    sub('userId missing', { json: { token: 'tok-x' }, headers: bearer(A) });
    sub('userId empty string', { json: { userId: '', token: 'tok-x' }, headers: bearer(A) });
    sub('token missing', { json: { userId: A }, headers: bearer(A) });
    sub('token number', { json: { userId: A, token: 12345 }, headers: bearer(A) });
    sub('token empty', { json: { userId: A, token: '' }, headers: bearer(A) });
    sub('token blank', { json: { userId: A, token: '   ' }, headers: bearer(A) });
    sub('token array', { json: { userId: A, token: ['a'] }, headers: bearer(A) });
    sub('token object', { json: { userId: A, token: { a: 1 } }, headers: bearer(A) });
    sub('token 4097 chars', { json: { userId: A, token: 't'.repeat(4097) }, headers: bearer(A) });
    sub('body missing', { headers: bearer(A) });
    sub('malformed JSON', { headers: { ...bearer(A), ...JSON_CT }, body: '{"userId":' });
    sub('60 kB body', { headers: { ...bearer(A), ...JSON_CT }, body: JSON.stringify({ userId: A, token: 'x'.repeat(60000) }) });
    const flow = 'subscribe-flow';
    get('fcm', 'preferences before (A)', `/api/fcm/preferences/${A}`, { headers: bearer(A), seq: flow });
    sub('existing user, token 4096 chars', { json: { userId: A, token: 't'.repeat(4096) }, headers: bearer(A), seq: flow });
    sub('existing user', { json: { userId: A, token: 'tok-A-2' }, headers: bearer(A), seq: flow });
    get('fcm', 'preferences after (A)', `/api/fcm/preferences/${A}`, { headers: bearer(A), seq: flow });
    sub('empty user B', { json: { userId: B, token: 'tok-B-1' }, headers: bearer(B), seq: flow });
    get('fcm', 'preferences after (B)', `/api/fcm/preferences/${B}`, { headers: bearer(B), seq: flow });
    const n1 = fresh();
    sub('new user, creates the document', { json: { userId: n1, token: 'tok-N1' }, headers: bearer(n1), seq: 'new-user' });
    get('fcm', 'preferences of the new user', `/api/fcm/preferences/${n1}`, { headers: bearer(n1), seq: 'new-user' });
    sub('new user again (now existing)', { json: { userId: n1, token: 'tok-N1b' }, headers: bearer(n1), seq: 'new-user' });
    const n2 = fresh();
    sub('token held by a legacy document', { json: { userId: n2, token: 'tok-A-1' }, headers: bearer(n2), seq: 'legacy-holder' });
    sub('same token, other user', { json: { userId: n1, token: 'tok-A-1' }, headers: bearer(n1), seq: 'legacy-holder' });
    sub('extra fields are ignored', { json: { userId: n1, token: 'tok-N1c', evil: { $set: 1 } }, headers: bearer(n1) });
    sub('unicode token', { json: { userId: n1, token: 'tok-ěščř-😀' }, headers: bearer(n1) });
    get('fcm', 'GET subscribe', S, { headers: bearer(A) });
    add('fcm', 'PUT subscribe', 'PUT', S, { json: {}, headers: bearer(A) });
    post('fcm', 'subscribe trailing slash', `${S}/`, { json: { userId: A, token: 'x' }, headers: bearer(A) });
    post('fcm', 'subscribe upper-case', S.toUpperCase(), { json: { userId: A, token: 'x' }, headers: bearer(A) });
    post('fcm', 'unknown fcm sub-path', '/api/fcm/nope', { json: {}, headers: bearer(A) });
    get('fcm', 'fcm root', '/api/fcm');

    // ── fcm: unsubscribe ──
    const U = '/api/fcm/unsubscribe';
    const unsub = (n, o) => post('fcm', n, U, o);
    unsub('no auth', { json: { userId: A } });
    unsub('foreign token', { json: { userId: A }, headers: bearer(B) });
    unsub('userId missing', { json: {}, headers: bearer(A) });
    unsub('invalid token type', { json: { userId: A, token: 5 }, headers: bearer(A) });
    unsub('token blank', { json: { userId: A, token: ' ' }, headers: bearer(A) });
    unsub('token empty string', { json: { userId: A, token: '' }, headers: bearer(A) });
    unsub('token null', { json: { userId: A, token: null }, headers: bearer(A), seq: 'unsub' });
    get('fcm', 'preferences after unsubscribe (A)', `/api/fcm/preferences/${A}`, { headers: bearer(A), seq: 'unsub' });
    unsub('user without a document', { json: { userId: fresh() }, headers: undefined });
    const n3 = fresh();
    unsub('user without a document, own token', { json: { userId: n3 }, headers: bearer(n3) });
    unsub('one token of C', { json: { userId: C, token: 'tok-C-1' }, headers: bearer(C), seq: 'unsub-C' });
    get('fcm', 'preferences of C after one token', `/api/fcm/preferences/${C}`, { headers: bearer(C), seq: 'unsub-C' });
    unsub('unknown token of C', { json: { userId: C, token: 'nope' }, headers: bearer(C), seq: 'unsub-C' });
    unsub('all tokens of C', { json: { userId: C }, headers: bearer(C), seq: 'unsub-C' });
    get('fcm', 'preferences of C after all', `/api/fcm/preferences/${C}`, { headers: bearer(C), seq: 'unsub-C' });
    get('fcm', 'GET unsubscribe', U, { headers: bearer(A) });

    // ── fcm: update-preferences ──
    const P = '/api/fcm/update-preferences';
    const upd = (n, o) => post('fcm', n, P, o);
    const item = (o = {}) => ({ type: 'Class', id: 'C1', name: '1.A', scheduleType: 'Actual', ...o });
    const reminders = { reminders: { next_lesson_room: true }, changes: true };
    upd('no auth', { json: { userId: A, watchedTimetables: [] } });
    upd('foreign token', { json: { userId: A, watchedTimetables: [] }, headers: bearer(B) });
    upd('userId missing', { json: { watchedTimetables: [] }, headers: bearer(A) });
    upd('list missing', { json: { userId: A }, headers: bearer(A) });
    upd('list is an object', { json: { userId: A, watchedTimetables: {} }, headers: bearer(A) });
    upd('list is a string', { json: { userId: A, watchedTimetables: 'x' }, headers: bearer(A) });
    upd('list is null', { json: { userId: A, watchedTimetables: null }, headers: bearer(A) });
    upd('201 items', { json: { userId: A, watchedTimetables: Array.from({ length: 201 }, (_, i) => item({ id: `X${i}` })) }, headers: bearer(A) });
    upd('item is a string', { json: { userId: A, watchedTimetables: ['x'] }, headers: bearer(A) });
    upd('item is null', { json: { userId: A, watchedTimetables: [null] }, headers: bearer(A) });
    upd('item is an array', { json: { userId: A, watchedTimetables: [[]] }, headers: bearer(A) });
    upd('bad type', { json: { userId: A, watchedTimetables: [item({ type: 'Group' })] }, headers: bearer(A) });
    upd('type lower-case', { json: { userId: A, watchedTimetables: [item({ type: 'class' })] }, headers: bearer(A) });
    upd('id empty', { json: { userId: A, watchedTimetables: [item({ id: '' })] }, headers: bearer(A) });
    upd('id blank', { json: { userId: A, watchedTimetables: [item({ id: '  ' })] }, headers: bearer(A) });
    upd('id number', { json: { userId: A, watchedTimetables: [item({ id: 5 })] }, headers: bearer(A) });
    upd('id 65 chars', { json: { userId: A, watchedTimetables: [item({ id: 'a'.repeat(65) })] }, headers: bearer(A) });
    upd('bad scheduleType', { json: { userId: A, watchedTimetables: [item({ scheduleType: 'actual' })] }, headers: bearer(A) });
    upd('name 201 chars', { json: { userId: A, watchedTimetables: [item({ name: 'n'.repeat(201) })] }, headers: bearer(A) });
    upd('name number', { json: { userId: A, watchedTimetables: [item({ name: 7 })] }, headers: bearer(A) });
    upd('groupFilters not an array', { json: { userId: A, watchedTimetables: [item({ groupFilters: '1. sk' })] }, headers: bearer(A) });
    upd('groupFilters 31 items', { json: { userId: A, watchedTimetables: [item({ groupFilters: Array.from({ length: 31 }, (_, i) => `g${i}`) })] }, headers: bearer(A) });
    upd('groupFilters with a number', { json: { userId: A, watchedTimetables: [item({ groupFilters: [1] })] }, headers: bearer(A) });
    upd('groupFilters entry 65 chars', { json: { userId: A, watchedTimetables: [item({ groupFilters: ['g'.repeat(65)] })] }, headers: bearer(A) });
    upd('notificationTypes an array', { json: { userId: A, watchedTimetables: [item({ notificationTypes: [] })] }, headers: bearer(A) });
    upd('malformed JSON', { headers: { ...bearer(A), ...JSON_CT }, body: '{' });
    upd('60 kB body', { headers: { ...bearer(A), ...JSON_CT }, body: JSON.stringify({ userId: A, watchedTimetables: [item({ name: 'x'.repeat(60000) })] }) });
    const seq3 = 'preferences-flow';
    upd('valid list (A)', { json: { userId: A, watchedTimetables: [item({ notificationTypes: reminders, groupFilters: ['1. sk'] }), item({ type: 'Teacher', id: 'T1', scheduleType: 'Next' }), item({ type: 'Room', id: 'R1', scheduleType: 'Permanent', name: null, groupFilters: null, notificationTypes: null })] }, headers: bearer(A), seq: seq3 });
    get('fcm', 'preferences after update (A)', `/api/fcm/preferences/${A}`, { headers: bearer(A), seq: seq3 });
    upd('200 items (the limit)', { json: { userId: A, watchedTimetables: Array.from({ length: 200 }, (_, i) => item({ id: `X${i}` })) }, headers: bearer(A), seq: seq3 });
    upd('empty list', { json: { userId: A, watchedTimetables: [] }, headers: bearer(A), seq: seq3 });
    get('fcm', 'preferences after empty list (A)', `/api/fcm/preferences/${A}`, { headers: bearer(A), seq: seq3 });
    const n4 = fresh();
    upd('new user', { json: { userId: n4, watchedTimetables: [item()] }, headers: bearer(n4), seq: 'new-user-prefs' });
    get('fcm', 'preferences of the new user', `/api/fcm/preferences/${n4}`, { headers: bearer(n4), seq: 'new-user-prefs' });
    upd('extra item fields are kept', { json: { userId: B, watchedTimetables: [item({ extra: { deep: [1, 2, { x: null }] }, notificationTypes: { a: 1 } })] }, headers: bearer(B), seq: 'extra' });
    get('fcm', 'preferences of B', `/api/fcm/preferences/${B}`, { headers: bearer(B), seq: 'extra' });
    get('fcm', 'GET update-preferences', P, { headers: bearer(A) });

    // ── fcm: update-global-preferences ──
    const G = '/api/fcm/update-global-preferences';
    const glob = (n, o) => post('fcm', n, G, o);
    glob('no auth', { json: { userId: A, notificationTypes: { systemStatus: true } } });
    glob('foreign token', { json: { userId: A, notificationTypes: { systemStatus: true } }, headers: bearer(C) });
    glob('userId missing', { json: { notificationTypes: {} }, headers: bearer(A) });
    glob('types missing', { json: { userId: A }, headers: bearer(A) });
    glob('types array', { json: { userId: A, notificationTypes: [] }, headers: bearer(A) });
    glob('types null', { json: { userId: A, notificationTypes: null }, headers: bearer(A) });
    glob('types string', { json: { userId: A, notificationTypes: 'x' }, headers: bearer(A) });
    glob('systemStatus true', { json: { userId: A, notificationTypes: { systemStatus: true } }, headers: bearer(A), seq: 'global' });
    get('fcm', 'preferences after (A)', `/api/fcm/preferences/${A}`, { headers: bearer(A), seq: 'global' });
    glob('systemStatus "true" (string) -> false', { json: { userId: A, notificationTypes: { systemStatus: 'true' } }, headers: bearer(A), seq: 'global' });
    get('fcm', 'preferences after string (A)', `/api/fcm/preferences/${A}`, { headers: bearer(A), seq: 'global' });
    glob('empty types', { json: { userId: C, notificationTypes: {} }, headers: bearer(C), seq: 'global' });
    const n5 = fresh();
    glob('new user', { json: { userId: n5, notificationTypes: { systemStatus: true } }, headers: bearer(n5), seq: 'global-new' });
    get('fcm', 'preferences of the new user', `/api/fcm/preferences/${n5}`, { headers: bearer(n5), seq: 'global-new' });

    // ── fcm: preferences (GET) ──
    const pr = (n, p, o) => get('fcm', n, p, o);
    pr('A', `/api/fcm/preferences/${A}`, { headers: bearer(A) });
    pr('B (no tokens)', `/api/fcm/preferences/${B}`, { headers: bearer(B) });
    pr('C (no flag)', `/api/fcm/preferences/${C}`, { headers: bearer(C) });
    pr('unknown valid user', `/api/fcm/preferences/${fresh()}`, {});
    const n6 = fresh();
    pr('user without a document', `/api/fcm/preferences/${n6}`, { headers: bearer(n6) });
    pr('no auth', `/api/fcm/preferences/${A}`);
    pr('foreign token', `/api/fcm/preferences/${A}`, { headers: bearer(B) });
    pr('garbage token', `/api/fcm/preferences/${A}`, { headers: { authorization: 'Bearer x' } });
    pr('invalid id format', '/api/fcm/preferences/abc', { headers: bearer('abc') });
    pr('legacy id', `/api/fcm/preferences/${LEG}`, { headers: bearer(LEG) });
    pr('upper-case id', `/api/fcm/preferences/${A.toUpperCase()}`, { headers: bearer(A.toUpperCase()) });
    pr('no id', '/api/fcm/preferences/', { headers: bearer(A) });
    pr('trailing slash', `/api/fcm/preferences/${A}/`, { headers: bearer(A) });
    pr('sub-path', `/api/fcm/preferences/${A}/x`, { headers: bearer(A) });
    pr('bad percent escape', '/api/fcm/preferences/%ZZ', { headers: bearer(A) });
    add('fcm', 'POST preferences', 'POST', `/api/fcm/preferences/${A}`, { json: {}, headers: bearer(A) });
    add('fcm', 'HEAD preferences', 'HEAD', `/api/fcm/preferences/${A}`, { headers: bearer(A) });

    // ── favorites ──
    const F = (u) => `/api/favorites/${u}`;
    get('favorites', 'A', F(A), { headers: bearer(A) });
    get('favorites', 'B (no favourites)', F(B), { headers: bearer(B) });
    get('favorites', 'C', F(C), { headers: bearer(C) });
    const n7 = fresh();
    get('favorites', 'user without a document', F(n7), { headers: bearer(n7) });
    get('favorites', 'no auth', F(A));
    get('favorites', 'foreign token', F(A), { headers: bearer(B) });
    get('favorites', 'garbage token', F(A), { headers: { authorization: 'Bearer ' } });
    get('favorites', 'invalid id', F('bad'), { headers: bearer('bad') });
    get('favorites', 'legacy id', F(LEG), { headers: bearer(LEG) });
    get('favorites', 'trailing slash', `${F(A)}/`, { headers: bearer(A) });
    get('favorites', 'no id', '/api/favorites', { headers: bearer(A) });
    get('favorites', 'no id slash', '/api/favorites/', { headers: bearer(A) });
    get('favorites', 'sub-path', `${F(A)}/x`, { headers: bearer(A) });
    const fav = (type = 'Class', id = 'C2') => ({ type, id });
    const fpost = (n, uid, body, o = {}) => post('favorites', n, F(uid), { headers: bearer(uid), ...(typeof body === 'string' ? { body, headers: { ...bearer(uid), ...JSON_CT } } : { json: body }), ...o });
    fpost('set (A)', A, { favoriteTimetables: [fav(), fav('Teacher', 'T1'), fav('Room', 'R1')] }, { seq: 'fav-set' });
    get('favorites', 'get after set (A)', F(A), { headers: bearer(A), seq: 'fav-set' });
    fpost('set empty list (A)', A, { favoriteTimetables: [] }, { seq: 'fav-set' });
    get('favorites', 'get after empty (A)', F(A), { headers: bearer(A), seq: 'fav-set' });
    fpost('extra fields are kept', A, { favoriteTimetables: [{ type: 'Class', id: 'C1', name: 'x', extra: [1] }] }, { seq: 'fav-set' });
    get('favorites', 'get after extra (A)', F(A), { headers: bearer(A), seq: 'fav-set' });
    fpost('50 items (the limit)', B, { favoriteTimetables: Array.from({ length: 50 }, (_, i) => fav('Class', `X${i}`)) });
    fpost('51 items', B, { favoriteTimetables: Array.from({ length: 51 }, (_, i) => fav('Class', `X${i}`)) });
    fpost('not an array', B, { favoriteTimetables: {} });
    fpost('missing', B, {});
    fpost('null', B, { favoriteTimetables: null });
    fpost('item is a string', B, { favoriteTimetables: ['x'] });
    fpost('item without id', B, { favoriteTimetables: [{ type: 'Class' }] });
    fpost('item bad type', B, { favoriteTimetables: [{ type: 'Teachers', id: 'T1' }] });
    fpost('item id blank', B, { favoriteTimetables: [{ type: 'Class', id: ' ' }] });
    fpost('item id 65 chars', B, { favoriteTimetables: [{ type: 'Class', id: 'i'.repeat(65) }] });
    fpost('item id number', B, { favoriteTimetables: [{ type: 'Class', id: 1 }] });
    fpost('malformed JSON', B, '{"favoriteTimetables":');
    fpost('JSON null body', B, 'null');
    fpost('60 kB body', B, JSON.stringify({ favoriteTimetables: [], pad: 'x'.repeat(60000) }));
    post('favorites', 'text/plain body', F(B), { headers: { ...bearer(B), 'content-type': 'text/plain' }, body: '{"favoriteTimetables":[]}' });
    post('favorites', 'no body', F(B), { headers: bearer(B) });
    post('favorites', 'no auth', F(B), { json: { favoriteTimetables: [] } });
    post('favorites', 'foreign token', F(B), { json: { favoriteTimetables: [] }, headers: bearer(A) });
    post('favorites', 'invalid id', F('x'), { json: { favoriteTimetables: [] }, headers: bearer('x') });
    const n8 = fresh();
    fpost('new user creates the document', n8, { favoriteTimetables: [fav()] }, { seq: 'fav-new' });
    get('favorites', 'get of the new user', F(n8), { headers: bearer(n8), seq: 'fav-new' });
    fpost('new user again', n8, { favoriteTimetables: [fav('Room', 'R2')] }, { seq: 'fav-new' });
    get('favorites', 'get after the second set', F(n8), { headers: bearer(n8), seq: 'fav-new' });
    // a body userId next to the path userId: Node ignores it, Rust requires it to be the signed-in user too
    post('favorites', 'body userId of another user beside the path', F(A), { json: { userId: B, favoriteTimetables: [] }, headers: bearer(A) });
    post('favorites', 'body userId equal to the path', F(A), { json: { userId: A, favoriteTimetables: [] }, headers: bearer(A) });
    post('favorites', 'body userId malformed beside the path', F(A), { json: { userId: 'x', favoriteTimetables: [] }, headers: bearer(A) });
    add('favorites', 'PUT', 'PUT', F(A), { json: { favoriteTimetables: [] }, headers: bearer(A) });
    add('favorites', 'DELETE', 'DELETE', F(A), { headers: bearer(A) });
    post('favorites', 'trailing slash', `${F(A)}/`, { json: { favoriteTimetables: [] }, headers: bearer(A) });
    post('favorites', 'upper-case path', `/API/FAVORITES/${A}`, { json: { favoriteTimetables: [] }, headers: bearer(A) });
}));

// ─────────────────────────────────────────────────────────────────────────
// 2. iCal, CSP reports, static files, CORS, unknown paths, closed admin/debug/cron
// ─────────────────────────────────────────────────────────────────────────
scenarios.push(scenario('base-public', {}, ({ add, get, post }) => {
    // ── ical ──
    const I = (p) => `/api/ical/${p}`;
    for (const p of ['Class/C1.ics', 'Class/C2.ics', 'Class/C3.ics', 'Teacher/T1.ics', 'Room/R1.ics', 'Room/R2.ics', 'Class/NOPE.ics']) get('ical', p, I(p));
    for (const s of ['actual', 'next', 'permanent', 'actual,next', 'next,actual', 'ACTUAL', ' actual , next ', 'actual,actual', '', 'permanent,actual', 'bogus', 'actual,', ',', 'actual;next', 'next%2Cactual']) {
        get('ical', `Class/C1 schedule=${s}`, I(`Class/C1.ics?schedule=${encodeURIComponent(s).replace(/%2C/g, ',')}`));
    }
    get('ical', 'schedule given twice', I('Class/C1.ics?schedule=actual&schedule=next'));
    get('ical', 'schedule[]', I('Class/C1.ics?schedule[]=actual'));
    get('ical', 'Room/R1 permanent (missing)', I('Room/R1.ics?schedule=permanent'));
    get('ical', 'Teacher/T1 permanent', I('Teacher/T1.ics?schedule=permanent'));
    get('ical', 'Room/R2 permanent', I('Room/R2.ics?schedule=permanent'));
    for (const g of ['1.%20sk', '1.%20sk,2.%20sk', 'TVk1', 'TVk1,,Aj1', '%20%20', 'a%3Cb', 'a%0Ab', '%C4%8D', 'x'.repeat(41), Array.from({ length: 10 }, (_, i) => `g${i}`).join(','), Array.from({ length: 11 }, (_, i) => `g${i}`).join(','), '']) {
        get('ical', `group=${g.slice(0, 40)}`, I(`Class/C1.ics?group=${g}`));
    }
    get('ical', 'group twice', I('Class/C1.ics?group=1.%20sk&group=2.%20sk'));
    get('ical', 'group + permanent', I('Class/C1.ics?schedule=permanent&group=1.%20sk'));
    for (const [n, p] of [['bad type (lower-case)', 'class/C1.ics'], ['bad type Group', 'Group/C1.ics'], ['id with dot start', 'Class/.C1.ics'], ['id 64 chars', `Class/${'a'.repeat(64)}.ics`], ['id 65 chars', `Class/${'a'.repeat(65)}.ics`],
        ['id with dots and dashes', 'Class/a.b-c_d.ics'], ['id traversal', 'Class/..%2F..%2Fx.ics'], ['id with slash', 'Class/a%2Fb.ics'], ['id unicode', 'Class/%C4%8D.ics'], ['id with space', 'Class/a%20b.ics'],
        ['no .ics', 'Class/C1'], ['upper-case .ICS', 'Class/C1.ICS'], ['.ics.ics', 'Class/C1.ics.ics'], ['trailing slash', 'Class/C1.ics/'], ['no id', 'Class/.ics'], ['no type', 'C1.ics'], ['sub-path', 'Class/C1.ics/x'], ['bad percent', 'Class/%ZZ.ics'], ['upper-case ical path', null]]) {
        if (p === null) get('ical', n, '/API/ICAL/Class/C1.ics'); else get('ical', n, I(p));
    }
    add('ical', 'HEAD', 'HEAD', I('Class/C1.ics'));
    add('ical', 'POST', 'POST', I('Class/C1.ics'), { json: {} });
    get('ical', 'first (for conditional requests)', I('Class/C2.ics'), { seq: 'ical-cond' });
    get('ical', 'If-None-Match = ETag', I('Class/C2.ics'), { cond: { header: 'if-none-match', from: 'etag', ref: 'first (for conditional requests)' }, seq: 'ical-cond' });
    get('ical', 'If-None-Match other', I('Class/C2.ics'), { headers: { 'if-none-match': '"x"' }, seq: 'ical-cond' });
    get('ical', 'If-Modified-Since future', I('Class/C2.ics'), { headers: { 'if-modified-since': 'Wed, 01 Jan 2200 00:00:00 GMT' }, seq: 'ical-cond' });
    get('ical', 'Range', I('Class/C2.ics'), { headers: { range: 'bytes=0-9' } });
    get('ical', 'Accept-Encoding gzip', I('Class/C2.ics'), { headers: { 'accept-encoding': 'gzip' } });

    // ── csp-report ──
    const C = '/api/csp-report';
    const cspBody = { 'csp-report': { 'document-uri': 'https://app.example/?q=1', 'violated-directive': 'script-src', 'blocked-uri': 'https://evil.example/x.js?y=2', 'effective-directive': 'script-src-elem' } };
    post('csp-report', 'application/csp-report', C, { headers: { 'content-type': 'application/csp-report' }, body: JSON.stringify(cspBody) });
    post('csp-report', 'application/json', C, { json: cspBody });
    post('csp-report', 'reports+json array', C, { headers: { 'content-type': 'application/reports+json' }, body: JSON.stringify([{ type: 'csp-violation', body: { effectiveDirective: 'img-src', blockedURL: 'data:x', documentURL: 'https://app.example/' } }, null, 5, { body: null }]) });
    post('csp-report', 'text/plain is ignored', C, { headers: { 'content-type': 'text/plain' }, body: JSON.stringify(cspBody) });
    post('csp-report', 'no content-type', C, { body: JSON.stringify(cspBody) });
    post('csp-report', 'no body', C, {});
    post('csp-report', 'empty json body', C, { headers: { 'content-type': 'application/csp-report' }, body: '' });
    post('csp-report', 'empty object', C, { json: {} });
    post('csp-report', 'null body', C, { headers: JSON_CT, body: 'null' });
    post('csp-report', 'string body', C, { headers: JSON_CT, body: '"x"' });
    post('csp-report', 'report is not an object', C, { json: { 'csp-report': 'x' } });
    post('csp-report', 'non-string fields', C, { json: { 'csp-report': { 'violated-directive': 5, 'blocked-uri': { a: 1 }, 'document-uri': [] } } });
    post('csp-report', 'malformed JSON', C, { headers: { 'content-type': 'application/csp-report' }, body: '{"csp-report":' });
    post('csp-report', '11 kB body (limit 10 kB)', C, { headers: { 'content-type': 'application/csp-report' }, body: JSON.stringify({ 'csp-report': { 'blocked-uri': 'x'.repeat(11000) } }) });
    post('csp-report', '9 kB body', C, { headers: { 'content-type': 'application/csp-report' }, body: JSON.stringify({ 'csp-report': { 'blocked-uri': 'x'.repeat(9000) } }) });
    post('csp-report', 'charset=utf-16', C, { headers: { 'content-type': 'application/json; charset=utf-16' }, body: '{}' });
    post('csp-report', 'gzip', C, { headers: { 'content-type': 'application/json', 'content-encoding': 'gzip' }, body: zlib.gzipSync(JSON.stringify(cspBody)) });
    post('csp-report', 'lone surrogate escape', C, { headers: JSON_CT, body: '{"csp-report":{"blocked-uri":"\\ud800"}}' });
    post('csp-report', 'giant number', C, { headers: JSON_CT, body: '{"a":1e400}' });
    post('csp-report', 'control characters in values', C, { json: { 'csp-report': { 'violated-directive': 'a\nb\u001b[31m', 'blocked-uri': 'x\r\ny', 'document-uri': 'not a url\u2028x' } } });
    post('csp-report', '6 reports (only 5 logged)', C, { headers: { 'content-type': 'application/reports+json' }, body: JSON.stringify(Array.from({ length: 6 }, (_, i) => ({ body: { effectiveDirective: `d${i}` } }))) });
    get('csp-report', 'GET', C);
    add('csp-report', 'PUT', 'PUT', C, { json: {} });
    add('csp-report', 'OPTIONS', 'OPTIONS', C);
    add('csp-report', 'HEAD', 'HEAD', C);
    post('csp-report', 'trailing slash', `${C}/`, { json: cspBody });
    post('csp-report', 'sub-path', `${C}/x`, { json: cspBody });
    post('csp-report', 'upper-case path (documented difference)', '/API/CSP-REPORT', { json: cspBody });
    for (let i = 0; i < 62; i++) post('csp-report', `limiter ${i + 1}/62 (60 per minute are logged)`, C, { json: cspBody, seq: 'csp-limiter' });

    // ── static files ──
    const st = (n, p, o) => get('static', n, p, o);
    st('/', '/');
    st('/index.html', '/index.html');
    st('/index.html?x=1', '/index.html?x=1');
    st('/index.html/', '/index.html/');
    st('/Index.html (case)', '/Index.html');
    st('/?', '/?');
    st('//', '//');
    st('/css/app.css', '/css/app.css', { seq: 'cond-css' });
    st('/css/app.css?v=abc', '/css/app.css?v=abc');
    st('/css/app.css?v= (empty)', '/css/app.css?v=');
    st('/css/app.css?x=1', '/css/app.css?x=1');
    st('/js/app.js', '/js/app.js');
    st('/js/app.js?v=1', '/js/app.js?v=1');
    st('/js/app.js?v', '/js/app.js?v');
    st('/js/app.js?v[]=1', '/js/app.js?v[]=1');
    st('/js/app.js.map', '/js/app.js.map');
    st('/js/app.js.map?v=1', '/js/app.js.map?v=1');
    st('/js/main.js', '/js/main.js');
    st('/js/main.js?v=1', '/js/main.js?v=1');
    st('/css/g/tokens.css', '/css/g/tokens.css');
    st('/firebase-messaging-sw.js', '/firebase-messaging-sw.js');
    st('/firebase-messaging-sw.js?v=1', '/firebase-messaging-sw.js?v=1');
    st('/manifest.webmanifest', '/manifest.webmanifest');
    st('/icon-g-192.png', '/icon-g-192.png');
    st('/icon-g-maskable-512.png', '/icon-g-maskable-512.png');
    st('/favicon.png', '/favicon.png');
    st('/badge-96.png', '/badge-96.png');
    st('/icons.svg', '/icons.svg');
    st('/spsd_logo_white.png', '/spsd_logo_white.png');
    st('/img/sky-band-a.webp', '/img/sky-band-a.webp');
    st('/design.html', '/design.html');
    st('/admin', '/admin');
    st('/admin/', '/admin/');
    st('/admin?x=1', '/admin?x=1');
    st('/ADMIN', '/ADMIN');
    st('/admin.html', '/admin.html');
    st('/admin/admin.js', '/admin/admin.js');
    st('/admin/admin.css', '/admin/admin.css');
    st('/admin/api.js', '/admin/api.js');
    st('/admin/package.json', '/admin/package.json');
    st('/js/package.json', '/js/package.json');
    st('/favicon.ico', '/favicon.ico');
    st('/robots.txt', '/robots.txt');
    st('/nonexistent.js', '/nonexistent.js');
    st('/js/nonexistent.js', '/js/nonexistent.js');
    st('/foo/bar/baz', '/foo/bar/baz');
    // dot files and traversal
    for (const p of ['/.env', '/.git/config', '/.DS_Store', '/.well-known/x', '/js/.hidden', '/%2eenv', '/.', '/..', '/../package.json', '/../../etc/passwd', '/%2e%2e/package.json', '/..%2fpackage.json', '/js/..%2f..%2fpackage.json', '/js/../../package.json', '/css/../js/app.js', '/js/./app.js', '/js//app.js', '/%2e%2e%2f%2e%2e%2fetc/passwd', '/js/%2e%2e/app.js', '/\\..\\package.json', '/js/app.js%00.png', '/%00', '/%ZZ', '/%C0%AE%C0%AE/package.json', '/index.html%20', '/js/app.js/', '/js/app.js/x']) {
        st(`path ${p}`, p);
    }
    // directories
    for (const p of ['/css', '/css/', '/js', '/js/', '/img', '/img/', '/css/g', '/css/g/', '/screenshots', '/screenshots/', '/admin/x/']) st(`dir ${p}`, p);
    // methods
    add('static', 'HEAD /', 'HEAD', '/');
    add('static', 'HEAD /js/app.js', 'HEAD', '/js/app.js');
    add('static', 'HEAD /js/app.js?v=1', 'HEAD', '/js/app.js?v=1');
    add('static', 'HEAD /admin', 'HEAD', '/admin');
    add('static', 'HEAD /nonexistent', 'HEAD', '/nonexistent');
    add('static', 'POST /', 'POST', '/', { json: {} });
    add('static', 'POST /index.html', 'POST', '/index.html', { json: {} });
    add('static', 'POST /admin', 'POST', '/admin', { json: {} });
    add('static', 'PUT /index.html', 'PUT', '/index.html', { json: {} });
    add('static', 'DELETE /index.html', 'DELETE', '/index.html');
    add('static', 'OPTIONS /', 'OPTIONS', '/');
    add('static', 'OPTIONS /js/app.js', 'OPTIONS', '/js/app.js');
    // conditional and range requests
    st('conditional: /index.html (source)', '/index.html', { seq: 'cond-index' });
    st('If-None-Match = ETag', '/index.html', { cond: { header: 'if-none-match', from: 'etag', ref: 'conditional: /index.html (source)' }, seq: 'cond-index' });
    st('If-None-Match = ETag, weak prefix', '/index.html', { cond: { header: 'if-none-match', from: 'etag', ref: 'conditional: /index.html (source)', weak: true }, seq: 'cond-index' });
    st('If-None-Match: *', '/index.html', { headers: { 'if-none-match': '*' } });
    st('If-None-Match: other', '/index.html', { headers: { 'if-none-match': '"nope"' } });
    st('If-Modified-Since = Last-Modified', '/index.html', { cond: { header: 'if-modified-since', from: 'last-modified', ref: 'conditional: /index.html (source)' }, seq: 'cond-index' });
    st('If-Modified-Since ancient', '/index.html', { headers: { 'if-modified-since': 'Thu, 01 Jan 1970 00:00:00 GMT' } });
    st('If-Modified-Since future', '/index.html', { headers: { 'if-modified-since': 'Wed, 01 Jan 2200 00:00:00 GMT' } });
    st('If-Modified-Since garbage', '/index.html', { headers: { 'if-modified-since': 'yesterday' } });
    st('INM + IMS both', '/index.html', { cond: { header: 'if-none-match', from: 'etag', ref: 'conditional: /index.html (source)' }, headers: { 'if-modified-since': 'Thu, 01 Jan 1970 00:00:00 GMT' } });
    st('If-Match: other', '/index.html', { headers: { 'if-match': '"nope"' } });
    st('If-Unmodified-Since ancient', '/index.html', { headers: { 'if-unmodified-since': 'Thu, 01 Jan 1970 00:00:00 GMT' } });
    st('conditional: /js/app.js?v=1 (source)', '/js/app.js?v=1', { seq: 'cond-js' });
    st('js 304', '/js/app.js?v=1', { cond: { header: 'if-none-match', from: 'etag', ref: 'conditional: /js/app.js?v=1 (source)' }, seq: 'cond-js' });
    st('Range bytes=0-99', '/js/app.js', { headers: { range: 'bytes=0-99' } });
    st('Range bytes=-50', '/js/app.js', { headers: { range: 'bytes=-50' } });
    st('Range bytes=100-', '/js/app.js', { headers: { range: 'bytes=100-' } });
    st('Range bytes=0-0', '/index.html', { headers: { range: 'bytes=0-0' } });
    st('Range two ranges', '/index.html', { headers: { range: 'bytes=0-9,20-29' } });
    st('Range beyond the end', '/index.html', { headers: { range: 'bytes=999999999-' } });
    st('Range end beyond the file', '/manifest.webmanifest', { headers: { range: 'bytes=0-99999999' } });
    st('Range bad unit', '/index.html', { headers: { range: 'items=0-5' } });
    st('Range garbage', '/index.html', { headers: { range: 'bytes=abc' } });
    st('Range reversed', '/index.html', { headers: { range: 'bytes=10-5' } });
    st('Range on an image', '/icon-g-192.png', { headers: { range: 'bytes=0-15' } });
    st('Range + If-Range ETag', '/index.html', { cond: { header: 'if-range', from: 'etag', ref: 'conditional: /index.html (source)' }, headers: { range: 'bytes=0-9' } });
    st('Range + If-Range other', '/index.html', { headers: { range: 'bytes=0-9', 'if-range': '"nope"' } });
    add('static', 'HEAD with Range', 'HEAD', '/index.html', { headers: { range: 'bytes=0-9' } });
    st('Accept-Encoding gzip', '/js/app.js', { headers: { 'accept-encoding': 'gzip, deflate, br' } });
    st('Accept: text/html on unknown path', '/nope', { headers: { accept: 'text/html' } });

    // ── CORS (default origins: localhost:3000 and 127.0.0.1:3000) ──
    const ORIGIN = 'http://localhost:3000';
    get('cors', 'allowed origin on API', '/api/status', { headers: { origin: ORIGIN } });
    get('cors', 'allowed origin 127.0.0.1:3000', '/api/status', { headers: { origin: 'http://127.0.0.1:3000' } });
    get('cors', 'foreign origin', '/api/status', { headers: { origin: 'https://evil.example' } });
    get('cors', 'origin null', '/api/status', { headers: { origin: 'null' } });
    get('cors', 'origin with trailing slash', '/api/status', { headers: { origin: `${ORIGIN}/` } });
    get('cors', 'origin upper-case', '/api/status', { headers: { origin: 'HTTP://LOCALHOST:3000' } });
    get('cors', 'origin other port', '/api/status', { headers: { origin: 'http://localhost:3001' } });
    get('cors', 'origin https', '/api/status', { headers: { origin: 'https://localhost:3000' } });
    get('cors', 'two origins in one header', '/api/status', { headers: { origin: `${ORIGIN}, https://evil.example` } });
    get('cors', 'allowed origin on a 404', '/api/nope', { headers: { origin: ORIGIN } });
    get('cors', 'allowed origin on a 401', '/api/fcm/preferences/' + A, { headers: { origin: ORIGIN } });
    get('cors', 'allowed origin on static', '/index.html', { headers: { origin: ORIGIN } });
    get('cors', 'allowed origin on a 400', '/api/ical/x/y.ics', { headers: { origin: ORIGIN } });
    post('cors', 'allowed origin on a 400 body error', '/api/auth', { headers: { origin: ORIGIN, ...JSON_CT }, body: '{' });
    for (const p of ['/api/fcm/subscribe', '/api/status', '/api/auth', '/index.html', '/api/nope']) {
        add('cors', `preflight ${p}`, 'OPTIONS', p, { headers: { origin: ORIGIN, 'access-control-request-method': 'POST', 'access-control-request-headers': 'content-type,authorization' } });
    }
    add('cors', 'preflight foreign origin', 'OPTIONS', '/api/fcm/subscribe', { headers: { origin: 'https://evil.example', 'access-control-request-method': 'POST', 'access-control-request-headers': 'content-type' } });
    add('cors', 'preflight other request headers', 'OPTIONS', '/api/fcm/subscribe', { headers: { origin: ORIGIN, 'access-control-request-method': 'POST', 'access-control-request-headers': 'x-custom, content-type' } });
    add('cors', 'preflight DELETE', 'OPTIONS', '/api/debug/clear-changes', { headers: { origin: ORIGIN, 'access-control-request-method': 'DELETE' } });
    add('cors', 'preflight without request-method', 'OPTIONS', '/api/status', { headers: { origin: ORIGIN } });
    add('cors', 'OPTIONS without origin', 'OPTIONS', '/api/status');
    add('cors', 'preflight with Authorization only', 'OPTIONS', '/api/favorites/' + A, { headers: { origin: ORIGIN, 'access-control-request-method': 'GET', 'access-control-request-headers': 'authorization' } });
    add('cors', 'preflight request-headers upper-case', 'OPTIONS', '/api/status', { headers: { origin: ORIGIN, 'access-control-request-method': 'GET', 'access-control-request-headers': 'Content-Type,AUTHORIZATION' } });
    add('cors', 'preflight max-age/credentials check', 'OPTIONS', '/api/status', { headers: { origin: ORIGIN, 'access-control-request-method': 'GET', 'access-control-request-headers': '' } });

    // ── unknown paths, closed areas ──
    for (const p of ['/api', '/api/', '/api/unknown', '/api/unknown/', '/api/fcm/', '/api/admin', '/api/admin/', '/api/admin/health', '/api/cron', '/api/cron/prefetch/x', '/api/debug', '/api/debug/status', '/api/prefetch/trigger', '/api/prefetch/status', '/api/definitions', '/api/timetable/Class/C1', '/_vercel/insights/script.js', '/api/%ZZ', '/api/../index.js']) {
        get('other', p, p);
    }
    for (const m of ['POST', 'PUT', 'PATCH', 'DELETE']) add('other', `${m} /api/unknown`, m, '/api/unknown', { json: {} });
    add('other', 'OPTIONS /api/unknown', 'OPTIONS', '/api/unknown');
    add('other', 'HEAD /api/unknown', 'HEAD', '/api/unknown');
    post('other', 'POST /api/unknown malformed JSON', '/api/unknown', { headers: JSON_CT, body: '{' });
    post('other', 'POST /api/unknown 60 kB', '/api/unknown', { headers: JSON_CT, body: JSON.stringify({ x: 'y'.repeat(60000) }) });
    post('other', 'POST / malformed JSON', '/', { headers: JSON_CT, body: '{' });
    get('other', 'very long query string', `/api/status?${'a=b&'.repeat(2000)}`);
    get('other', 'Host header with a different name', '/api/status', { headers: { host: 'example.org' } });
    get('other', 'duplicate query keys', '/api/status?strict=1&strict=1');

    // ── routes that are closed without configuration ──
    get('admin', 'GET /api/admin/health (no ADMIN_SECRET -> 503)', '/api/admin/health');
    get('admin', 'with a bearer (no ADMIN_SECRET -> 503)', '/api/admin/health', { headers: admin() });
    post('admin', 'POST dispatch (no ADMIN_SECRET -> 503)', '/api/admin/prefetch/dispatch', { json: {} });
    get('admin', 'unknown admin path (503)', '/api/admin/nope');
    add('admin', 'OPTIONS admin', 'OPTIONS', '/api/admin/health');
    for (const [m, p] of [['GET', '/api/debug/status'], ['POST', '/api/debug/test-notification-all'], ['POST', '/api/debug/simulate-change'], ['GET', '/api/debug/users'], ['GET', '/api/debug/pending-changes'], ['DELETE', '/api/debug/clear-changes'], ['GET', '/api/debug/lesson-reminder-status'], ['POST', '/api/debug/test-lesson-reminder'], ['DELETE', '/api/debug/clear-lesson-notifications?date=2026-09-08']]) {
        add('debug', `${m} ${p} (DEBUG unset -> 404)`, m, p, { headers: m === 'GET' ? {} : JSON_CT, body: m === 'POST' ? '{}' : undefined });
    }
}));

// ─────────────────────────────────────────────────────────────────────────
// 3. cron routes without CRON_SECRET (development: unprotected)
// ─────────────────────────────────────────────────────────────────────────
scenarios.push(scenario('cron-open', { ADMIN_SECRET }, ({ add, get, post }) => {
    get('cron', 'process-notifications, no secret needed', '/api/cron/process-notifications', { seq: 'open' });
    get('cron', 'process-notifications again (nothing pending)', '/api/cron/process-notifications', { seq: 'open' });
    get('cron', 'lesson-reminders', '/api/cron/lesson-reminders', { seq: 'open' });
    get('cron', 'cleanup', '/api/cron/cleanup', { seq: 'open' });
    post('cron', 'fcm/process-changes', '/api/fcm/process-changes', { seq: 'open' });
    get('admin', 'runs after the cron calls', '/api/admin/runs?limit=100', { headers: admin(), delay: 300, seq: 'open' });
    get('admin', 'changes after the cron calls', '/api/admin/changes', { headers: admin(), seq: 'open' });
}));

// ─────────────────────────────────────────────────────────────────────────
// 4. cron routes with CRON_SECRET + admin views of what they did
// ─────────────────────────────────────────────────────────────────────────
scenarios.push(scenario('cron', { CRON_SECRET: SECRET_CRON, ADMIN_SECRET }, ({ add, get, post }) => {
    const routes = ['/api/cron/prefetch', '/api/cron/lesson-reminders', '/api/cron/process-notifications', '/api/cron/cleanup'];
    for (const p of routes) {
        const short = p.replace('/api/cron/', '');
        get('cron', `${short}: no auth`, p);
        get('cron', `${short}: wrong secret`, p, { headers: cron('wrong') });
        get('cron', `${short}: secret prefix`, p, { headers: cron('test-secre') });
        get('cron', `${short}: secret + extra char`, p, { headers: cron('test-secrets') });
        get('cron', `${short}: Basic scheme`, p, { headers: { authorization: `Basic ${SECRET_CRON}` } });
        get('cron', `${short}: lower-case bearer`, p, { headers: { authorization: `bearer ${SECRET_CRON}` } });
        get('cron', `${short}: secret only (no scheme)`, p, { headers: { authorization: SECRET_CRON } });
        get('cron', `${short}: secret in query`, `${p}?secret=${SECRET_CRON}`);
        get('cron', `${short}: x-cron-secret header`, p, { headers: { 'x-cron-secret': SECRET_CRON } });
        post('cron', `${short}: POST with the right secret`, p, { headers: cron() });
        add('cron', `${short}: HEAD no auth`, 'HEAD', p);
        get('cron', `${short}: trailing slash`, `${p}/`, { headers: cron() });
    }
    get('cron', 'unknown cron path, right secret', '/api/cron/nope', { headers: cron() });
    get('cron', 'unknown cron path, no secret', '/api/cron/nope');
    get('cron', '/api/cron, right secret', '/api/cron', { headers: cron() });
    post('cron', 'fcm/process-changes: no auth', '/api/fcm/process-changes');
    post('cron', 'fcm/process-changes: wrong secret', '/api/fcm/process-changes', { headers: cron('x') });
    get('cron', 'fcm/process-changes: GET', '/api/fcm/process-changes', { headers: cron() });
    // work: pending changes are delivered once, the reminder job and cleanup record runs
    get('admin', 'changes before', '/api/admin/changes', { headers: admin(), seq: 'cron-work' });
    get('cron', 'process-notifications', '/api/cron/process-notifications', { headers: cron(), seq: 'cron-work' });
    get('cron', 'process-notifications again', '/api/cron/process-notifications', { headers: cron(), seq: 'cron-work' });
    get('admin', 'changes after', '/api/admin/changes', { headers: admin(), seq: 'cron-work' });
    get('cron', 'lesson-reminders', '/api/cron/lesson-reminders', { headers: cron(), seq: 'cron-work' });
    get('cron', 'cleanup (old runs and audit records)', '/api/cron/cleanup', { headers: cron(), seq: 'cron-work' });
    post('cron', 'fcm/process-changes', '/api/fcm/process-changes', { headers: cron(), seq: 'cron-work' });
    get('admin', 'runs after', '/api/admin/runs?limit=100', { headers: admin(), delay: 300, seq: 'cron-work' });
    get('admin', 'audit after', '/api/admin/audit?limit=200', { headers: admin(), seq: 'cron-work' });
    get('status', 'status after', '/api/status', { seq: 'cron-work' });
    // prefetch last: it runs in the background and cannot reach Bakalari (Node: no-network, Rust: FakeHttp)
    get('cron', 'prefetch: starts', '/api/cron/prefetch', { headers: cron(), seq: 'cron-prefetch' });
    get('cron', 'prefetch: second call right away', '/api/cron/prefetch', { headers: cron(), seq: 'cron-prefetch' });
    get('status', 'status while/after prefetch', '/api/status', { delay: 1500, seq: 'cron-prefetch' });
    // upper-case paths: Express matches them, Rust does not (documented); last, so that the runs they create in Node do not disturb the reads above
    for (const p of routes) get('cron', `${p.replace('/api/cron/', '')}: upper-case`, p.toUpperCase(), { headers: cron(), delay: 200 });
}));

// ─────────────────────────────────────────────────────────────────────────
// 5. admin API
// ─────────────────────────────────────────────────────────────────────────
scenarios.push(scenario('admin', { ADMIN_SECRET, CRON_SECRET: SECRET_CRON }, ({ add, get, post }) => {
    const ad = admin();
    const endpoints = ['health', 'runs', 'runs/intervals', 'changes', 'stats', 'audit'];
    for (const e of endpoints) {
        get('admin', `${e}: no auth`, `/api/admin/${e}`);
        get('admin', `${e}: wrong secret`, `/api/admin/${e}`, { headers: admin('wrong') });
        get('admin', `${e}: ok`, `/api/admin/${e}`, { headers: ad });
        get('admin', `${e}: trailing slash`, `/api/admin/${e}/`, { headers: ad });
        add('admin', `${e}: POST`, 'POST', `/api/admin/${e}`, { headers: ad, json: {} });
        add('admin', `${e}: HEAD`, 'HEAD', `/api/admin/${e}`, { headers: ad });
    }
    get('admin', 'health: Cache-Control on 401', '/api/admin/health');
    // every failing form is followed by a good request: five failures in a row would lock the address (see admin-limit)
    const bad = (n, headers, p = '/api/admin/health') => {
        get('admin', n, p, { headers });
        get('admin', `${n} (reset by a good request)`, '/api/admin/health', { headers: ad });
    };
    bad('lower-case bearer', { authorization: `bearer ${SECRET_ADMIN}` });
    bad('trailing space in header', { authorization: `Bearer ${SECRET_ADMIN} ` });
    bad('two spaces', { authorization: `Bearer  ${SECRET_ADMIN}` });
    bad('Basic scheme', { authorization: `Basic ${SECRET_ADMIN}` });
    bad('secret only', { authorization: SECRET_ADMIN });
    bad('secret in query', {}, `/api/admin/health?secret=${SECRET_ADMIN}`);
    bad('shorter secret (prefix)', admin(SECRET_ADMIN.slice(0, 20)));
    bad('cron secret is not the admin secret', cron());
    bad('empty bearer', { authorization: 'Bearer ' });
    bad('unknown path, no secret', {}, '/api/admin/nope');
    get('admin', 'unknown path, right secret', '/api/admin/nope', { headers: ad });
    get('admin', 'root, right secret', '/api/admin', { headers: ad });
    get('admin', 'root slash, right secret', '/api/admin/', { headers: ad });
    get('admin', 'dispatch via GET', '/api/admin/prefetch/dispatch', { headers: ad });
    // runs
    for (const q of ['job=prefetch', 'job=notify', 'job=reminders', 'job=cleanup', 'job=bogus', 'job=', 'job=PREFETCH', 'job[]=prefetch', 'job=prefetch&job=notify', 'limit=1', 'limit=2', 'limit=0', 'limit=-5', 'limit=abc', 'limit=1.9', 'limit=3x', 'limit=100', 'limit=1000', 'limit=', 'limit[]=2', 'limit=1e1', 'limit=0x10', 'job=prefetch&limit=2', 'job=reminders&limit=1']) {
        get('admin', `runs?${q}`, `/api/admin/runs?${q}`, { headers: ad });
    }
    for (const q of ['days=1', 'days=3', 'days=14', 'days=15', 'days=99', 'days=0', 'days=-1', 'days=abc', 'days=', 'days=2.5']) {
        get('admin', `runs/intervals?${q}`, `/api/admin/runs/intervals?${q}`, { headers: ad });
    }
    for (const q of ['limit=1', 'limit=2', 'limit=0', 'limit=100', 'limit=101', 'limit=abc']) get('admin', `changes?${q}`, `/api/admin/changes?${q}`, { headers: ad });
    for (const q of ['limit=1', 'limit=3', 'limit=0', 'limit=200', 'limit=201', 'limit=abc', 'limit=-1']) get('admin', `audit?${q}`, `/api/admin/audit?${q}`, { headers: ad });
    // dispatch without GITHUB_* configuration
    post('admin', 'dispatch: not configured', '/api/admin/prefetch/dispatch', { headers: ad, seq: 'dispatch' });
    post('admin', 'dispatch: with a JSON body', '/api/admin/prefetch/dispatch', { headers: { ...ad, ...JSON_CT }, body: '{"ref":"x"}', seq: 'dispatch' });
    post('admin', 'dispatch: no auth', '/api/admin/prefetch/dispatch');
    post('admin', 'dispatch: trailing slash', '/api/admin/prefetch/dispatch/', { headers: ad });
    // user data changes the counts of /stats
    const u = [fresh(), fresh()];
    post('fcm', 'stats setup: subscribe', '/api/fcm/subscribe', { json: { userId: u[0], token: 'tok-s1' }, headers: bearer(u[0]), seq: 'stats' });
    post('fcm', 'stats setup: reminders on', '/api/fcm/update-preferences', { json: { userId: u[0], watchedTimetables: [{ type: 'Room', id: 'R1', scheduleType: 'Actual', notificationTypes: { reminders: { next_lesson_room: true } } }] }, headers: bearer(u[0]), seq: 'stats' });
    post('fcm', 'stats setup: second user watching a teacher', '/api/fcm/update-preferences', { json: { userId: u[1], watchedTimetables: [{ type: 'Teacher', id: 'T1', scheduleType: 'Next' }] }, headers: bearer(u[1]), seq: 'stats' });
    get('admin', 'stats after setup', '/api/admin/stats', { headers: ad, seq: 'stats' });
    get('admin', 'audit at the end (every request above is recorded)', '/api/admin/audit?limit=200', { headers: ad, seq: 'stats' });
    get('admin', 'health at the end', '/api/admin/health', { headers: ad, seq: 'stats' });
    for (const e of endpoints) get('admin', `${e}: upper-case (Express matches case-insensitively)`, `/api/admin/${e.toUpperCase()}`, { headers: ad });
}));

scenarios.push(scenario('admin-body-errors', { ADMIN_SECRET }, ({ add, get, post }) => {
    // express.json runs before every router: a bad body is answered before the admin guard and leaves no audit record
    const ad = admin();
    post('admin', 'dispatch: malformed JSON', '/api/admin/prefetch/dispatch', { headers: { ...ad, ...JSON_CT }, body: '{', seq: 'body-errors' });
    post('admin', 'dispatch: 60 kB body', '/api/admin/prefetch/dispatch', { headers: { ...ad, ...JSON_CT }, body: JSON.stringify({ x: 'y'.repeat(60000) }), seq: 'body-errors' });
    get('admin', 'audit has no record of the refused bodies', '/api/admin/audit', { headers: ad, seq: 'body-errors' });
    post('admin', 'bad body and a wrong secret: the body error comes first in Node', '/api/admin/prefetch/dispatch', { headers: { ...admin('wrong'), ...JSON_CT }, body: '{', seq: 'body-errors' });
    get('admin', 'audit again', '/api/admin/audit', { headers: ad, seq: 'body-errors' });
}));

// ─────────────────────────────────────────────────────────────────────────
// 6. admin: GitHub dispatch configured (the fake backends have no GitHub)
// ─────────────────────────────────────────────────────────────────────────
const GH = { ADMIN_SECRET, GITHUB_DISPATCH_TOKEN: 'ghp_fake', GITHUB_REPO: 'owner/repo' };
scenarios.push(scenario('admin-dispatch', GH, ({ add, get, post }) => {
    const ad = admin();
    post('admin', 'dispatch: GitHub unreachable (fake)', '/api/admin/prefetch/dispatch', { headers: ad, seq: 'dispatch' });
    post('admin', 'dispatch: again (slot released)', '/api/admin/prefetch/dispatch', { headers: ad, seq: 'dispatch' });
    get('admin', 'audit shows result github_error', '/api/admin/audit?limit=5', { headers: ad, seq: 'dispatch' });
}));
scenarios.push(scenario('admin-dispatch-bad-config', { ADMIN_SECRET, GITHUB_DISPATCH_TOKEN: 'ghp_fake', GITHUB_REPO: 'not a repo', GITHUB_DISPATCH_WORKFLOW: 'x.txt' }, ({ post, get }) => {
    post('admin', 'dispatch: bad repo/workflow -> missing', '/api/admin/prefetch/dispatch', { headers: admin() });
    get('admin', 'audit', '/api/admin/audit?limit=3', { headers: admin() });
}));
scenarios.push(scenario('admin-dispatch-recent', GH, ({ post, get }) => {
    post('admin', 'dispatch: rate limited (seed: last dispatch 2 min ago)', '/api/admin/prefetch/dispatch', { headers: admin(), seq: 'dispatch-recent' });
    post('admin', 'dispatch: still rate limited', '/api/admin/prefetch/dispatch', { headers: admin(), seq: 'dispatch-recent' });
}, { 'system/adminDispatch': { lastDispatchAt: '@now-120s' } }));

// ─────────────────────────────────────────────────────────────────────────
// 7. admin brute-force limiter, proxies and client addresses
// ─────────────────────────────────────────────────────────────────────────
scenarios.push(scenario('admin-limit', { ADMIN_SECRET }, ({ get }) => {
    for (let i = 1; i <= 7; i++) get('admin', `wrong secret #${i} (limit 5)`, '/api/admin/health', { headers: admin(`wrong-${i}`), seq: 'limit' });
    get('admin', 'right secret while locked', '/api/admin/health', { headers: admin(), seq: 'limit' });
    get('admin', 'other path while locked', '/api/admin/runs', { headers: admin(), seq: 'limit' });
    get('admin', 'no header while locked', '/api/admin/stats', { seq: 'limit' });
    get('admin', 'unknown path while locked', '/api/admin/nope', { headers: admin(), seq: 'limit' });
}));
const proxyRun = (name, env, ips, extra = () => ({})) => scenarios.push(scenario(name, { ADMIN_SECRET, ...env }, ({ get }) => {
    ips.forEach((ipHeaders, k) => {
        get('admin', `${name}: failure ${k + 1} (${JSON.stringify(ipHeaders)})`, '/api/admin/health', { headers: { ...admin('wrong'), ...ipHeaders }, seq: name });
    });
    get('admin', `${name}: right secret from the first address`, '/api/admin/health', { headers: { ...admin(), ...(ips[0] || {}) }, seq: name });
    get('admin', `${name}: right secret from another address`, '/api/admin/health', { headers: { ...admin(), ...extra() }, seq: name });
    get('admin', `${name}: audit (ipHash shows which address was used)`, '/api/admin/audit?limit=20', { headers: { ...admin(), ...extra() }, seq: name });
}));
const same = (h, n) => Array.from({ length: n }, () => h);
proxyRun('proxy-none', {}, [{ 'x-real-ip': '9.9.9.1' }, { 'x-real-ip': '9.9.9.2' }, { 'x-forwarded-for': '9.9.9.3' }, { 'x-real-ip': '9.9.9.4' }, { 'x-real-ip': '9.9.9.5' }, { 'x-real-ip': '9.9.9.6' }], () => ({ 'x-real-ip': '9.9.9.77' }));
proxyRun('proxy-trust1', { TRUST_PROXY: '1' }, [...same({ 'x-real-ip': '9.9.9.1' }, 5), { 'x-real-ip': '9.9.9.1' }, { 'x-forwarded-for': '9.9.9.2' }], () => ({ 'x-real-ip': '9.9.9.77' }));
proxyRun('proxy-trust1-xff', { TRUST_PROXY: '1' }, [{ 'x-forwarded-for': '8.8.8.1, 10.0.0.1' }, { 'x-forwarded-for': '8.8.8.1, 10.0.0.2' }, { 'x-forwarded-for': ' 8.8.8.1 ' }, { 'x-forwarded-for': '8.8.8.1,x' }, { 'x-forwarded-for': '8.8.8.1' }, { 'x-real-ip': '  ', 'x-forwarded-for': '7.7.7.7' }], () => ({ 'x-forwarded-for': '1.1.1.1' }));
proxyRun('proxy-trust1-ipv6', { TRUST_PROXY: '1' }, [{ 'x-real-ip': '2001:db8:1:2::1' }, { 'x-real-ip': '2001:db8:1:2::2' }, { 'x-real-ip': '2001:DB8:1:2:ffff::3' }, { 'x-real-ip': '2001:db8:1:2:0:0:0:4' }, { 'x-real-ip': '2001:db8:1:2::5' }, { 'x-real-ip': '2001:db8:1:3::1' }, { 'x-real-ip': '::ffff:9.9.9.9' }], () => ({ 'x-real-ip': '2001:db8:1:9::1' }));
proxyRun('proxy-cloudflare', { TRUST_PROXY: 'cloudflare' }, [
    { 'x-real-ip': '173.245.48.1', 'cf-connecting-ip': '1.1.1.1' }, { 'x-real-ip': '173.245.48.2', 'cf-connecting-ip': '1.1.1.2' },
    { 'x-real-ip': '173.245.48.3', 'cf-connecting-ip': '1.1.1.1' }, { 'x-real-ip': '173.245.48.4', 'cf-connecting-ip': '1.1.1.1', 'cf-worker': 'evil.example' },
    { 'x-real-ip': '173.245.48.5', 'cf-connecting-ip': '1.1.1.1' }, { 'x-real-ip': '173.245.48.6', 'cf-connecting-ip': 'not-an-ip' },
    { 'x-real-ip': '9.9.9.9', 'cf-connecting-ip': '1.1.1.1' }, { 'x-real-ip': '2606:4700::1', 'cf-connecting-ip': '2001:db8::1' }, { 'cf-connecting-ip': '1.1.1.1' },
], () => ({ 'x-real-ip': '173.245.48.9', 'cf-connecting-ip': '5.5.5.5' }));

// ─────────────────────────────────────────────────────────────────────────
// 8. write limiters: per user (60 / 10 min) and per address for new users
// ─────────────────────────────────────────────────────────────────────────
scenarios.push(scenario('fcm-limit', {}, ({ add, get, post }) => {
    for (let i = 1; i <= 62; i++) {
        post('fcm', `A write #${i} (limit 60)`, '/api/fcm/update-global-preferences', { json: { userId: A, notificationTypes: { systemStatus: i % 2 === 0 } }, headers: bearer(A), seq: 'write-limit' });
    }
    post('fcm', 'B is counted separately', '/api/fcm/update-global-preferences', { json: { userId: B, notificationTypes: { systemStatus: true } }, headers: bearer(B), seq: 'write-limit' });
    post('fcm', 'A subscribe while locked', '/api/fcm/subscribe', { json: { userId: A, token: 'x' }, headers: bearer(A), seq: 'write-limit' });
    post('fcm', 'A unsubscribe while locked', '/api/fcm/unsubscribe', { json: { userId: A }, headers: bearer(A), seq: 'write-limit' });
    post('fcm', 'A update-preferences while locked', '/api/fcm/update-preferences', { json: { userId: A, watchedTimetables: [] }, headers: bearer(A), seq: 'write-limit' });
    post('fcm', 'A invalid body while locked (limiter runs first)', '/api/fcm/update-preferences', { json: { userId: A, watchedTimetables: 5 }, headers: bearer(A), seq: 'write-limit' });
    get('fcm', 'A can still read preferences', `/api/fcm/preferences/${A}`, { headers: bearer(A), seq: 'write-limit' });
    post('fcm', 'A favourites are not limited', `/api/favorites/${A}`, { json: { favoriteTimetables: [] }, headers: bearer(A), seq: 'write-limit' });
    post('fcm', 'A without a token: 401 before the limiter', '/api/fcm/update-global-preferences', { json: { userId: A, notificationTypes: {} }, seq: 'write-limit' });
}));
scenarios.push(scenario('new-users-limit', { NEW_USERS_PER_IP_LIMIT: '3' }, ({ add, get, post }) => {
    for (let i = 1; i <= 6; i++) {
        const u = fresh();
        post('fcm', `new user #${i} via favourites (limit 3)`, `/api/favorites/${u}`, { json: { favoriteTimetables: [] }, headers: bearer(u), seq: 'new-users' });
    }
    const w = fresh();
    post('fcm', 'new user via subscribe while locked', '/api/fcm/subscribe', { json: { userId: w, token: 't' }, headers: bearer(w), seq: 'new-users' });
    post('fcm', 'new user via update-preferences while locked', '/api/fcm/update-preferences', { json: { userId: w, watchedTimetables: [] }, headers: bearer(w), seq: 'new-users' });
    post('fcm', 'new user via update-global-preferences while locked', '/api/fcm/update-global-preferences', { json: { userId: w, notificationTypes: {} }, headers: bearer(w), seq: 'new-users' });
    post('fcm', 'existing user is not limited', `/api/favorites/${A}`, { json: { favoriteTimetables: [{ type: 'Class', id: 'C1' }] }, headers: bearer(A), seq: 'new-users' });
    post('fcm', 'existing user subscribe', '/api/fcm/subscribe', { json: { userId: B, token: 'tb' }, headers: bearer(B), seq: 'new-users' });
    get('favorites', 'the locked new user has no document', `/api/favorites/${w}`, { headers: bearer(w), seq: 'new-users' });
    post('auth', '/api/auth is not limited', '/api/auth', { json: {}, seq: 'new-users' });
}));
scenarios.push(scenario('new-users-limit-bad-env', { NEW_USERS_PER_IP_LIMIT: 'abc' }, ({ post }) => {
    for (let i = 1; i <= 3; i++) { const u = fresh(); post('fcm', `new user #${i} with an invalid limit (default 60)`, `/api/favorites/${u}`, { json: { favoriteTimetables: [] }, headers: bearer(u) }); }
}));

// ─────────────────────────────────────────────────────────────────────────
// 9. debug routes (DEBUG=true, requests from 127.0.0.1)
// ─────────────────────────────────────────────────────────────────────────
scenarios.push(scenario('debug', { DEBUG: 'true', CRON_SECRET: SECRET_CRON }, ({ add, get, post }) => {
    const D = '/api/debug';
    const dj = (o = {}) => ({ headers: JSON_CT, ...o });
    get('debug', 'status', `${D}/status`);
    get('debug', 'status, trailing slash', `${D}/status/`);
    get('debug', 'status, upper-case', `${D}/STATUS`);
    add('debug', 'status HEAD', 'HEAD', `${D}/status`);
    post('debug', 'status POST (json)', `${D}/status`, dj({ body: '{}' }));
    get('debug', 'unknown debug path', `${D}/nope`);
    get('debug', 'debug root', D);
    // the gate: every header that must close it
    const gate = (n, h, m = 'GET', p = `${D}/status`, o = {}) => add('debug', `gate: ${n}`, m, p, { headers: h, ...o });
    gate('Origin localhost:3000', { origin: 'http://localhost:3000' });
    gate('Origin 127.0.0.1', { origin: 'http://127.0.0.1:5173' });
    gate('Origin [::1]', { origin: 'http://[::1]:3000' });
    gate('Origin https localhost', { origin: 'https://localhost' });
    gate('Origin foreign', { origin: 'https://evil.example' });
    gate('Origin lookalike', { origin: 'http://localhost.evil.example' });
    gate('Origin null', { origin: 'null' });
    gate('Sec-Fetch-Site same-origin', { 'sec-fetch-site': 'same-origin' });
    gate('Sec-Fetch-Site none', { 'sec-fetch-site': 'none' });
    gate('Sec-Fetch-Site cross-site', { 'sec-fetch-site': 'cross-site' });
    gate('Sec-Fetch-Site same-site', { 'sec-fetch-site': 'same-site' });
    gate('Host localhost', { host: 'localhost' });
    gate('Host localhost:3000', { host: 'localhost:3000' });
    gate('Host LOCALHOST:99999', { host: 'LOCALHOST:99999' });
    gate('Host localhost:123456', { host: 'localhost:123456' });
    gate('Host 127.0.0.1', { host: '127.0.0.1' });
    gate('Host [::1]:80', { host: '[::1]:80' });
    gate('Host evil.example', { host: 'evil.example' });
    gate('Host localhost.evil.example', { host: 'localhost.evil.example' });
    gate('Host localhost:abc', { host: 'localhost:abc' });
    gate('Host with trailing dot', { host: 'localhost.' });
    gate('Host 127.0.0.1.nip.io', { host: '127.0.0.1.nip.io' });
    for (const h of ['forwarded', 'x-forwarded-for', 'x-forwarded-host', 'x-real-ip', 'via', 'cf-connecting-ip']) gate(`${h} present`, { [h]: '1.2.3.4' });
    gate('x-forwarded-proto is fine', { 'x-forwarded-proto': 'https' });
    gate('POST without a body type', {}, 'POST', `${D}/clear-changes`);
    gate('DELETE without a body type', {}, 'DELETE', `${D}/clear-changes`);
    gate('POST text/plain', { 'content-type': 'text/plain' }, 'POST', `${D}/test-lesson-reminder`, { body: '{"dryRun":true}' });
    gate('POST form', { 'content-type': 'application/x-www-form-urlencoded' }, 'POST', `${D}/test-lesson-reminder`, { body: 'dryRun=true' });
    gate('POST json; charset', { 'content-type': 'application/json; charset=utf-8' }, 'POST', `${D}/test-lesson-reminder`, { body: '{"dryRun":true,"time":"2026-09-08T09:00:00"}' });
    gate('POST json upper-case', { 'content-type': 'APPLICATION/JSON' }, 'POST', `${D}/test-lesson-reminder`, { body: '{"dryRun":true,"time":"2026-09-08T09:00:00"}' });
    gate('POST application/json5', { 'content-type': 'application/json5' }, 'POST', `${D}/test-lesson-reminder`, { body: '{}' });
    gate('POST application/jsonx', { 'content-type': 'application/jsonx' }, 'POST', `${D}/test-lesson-reminder`, { body: '{}' });
    gate('POST application/json ;x', { 'content-type': 'application/json ;x=1' }, 'POST', `${D}/test-lesson-reminder`, { body: '{"dryRun":true,"time":"2026-09-08T09:00:00"}' });
    gate('HEAD status', {}, 'HEAD');
    gate('OPTIONS status', { origin: 'http://localhost:3000', 'access-control-request-method': 'GET' }, 'OPTIONS');
    // data routes
    get('debug', 'users', `${D}/users`, { seq: 'debug-data' });
    get('debug', 'pending-changes', `${D}/pending-changes`, { seq: 'debug-data' });
    post('debug', 'test-notification-all', `${D}/test-notification-all`, dj({ body: '{}', seq: 'debug-data' }));
    post('debug', 'simulate-change: default', `${D}/simulate-change`, dj({ body: '{}', seq: 'debug-data' }));
    post('debug', 'simulate-change: room_change with names', `${D}/simulate-change`, dj({ body: JSON.stringify({ changeType: 'room_change', timetableType: 'Class', timetableId: 'C1', timetableName: '1.A', scheduleType: 'Actual' }), seq: 'debug-data' }));
    post('debug', 'simulate-change: Teacher/T1 Actual (watched by A)', `${D}/simulate-change`, dj({ body: JSON.stringify({ timetableType: 'Teacher', timetableId: 'T1', timetableName: 'Nováková', scheduleType: 'Actual' }), seq: 'debug-data' }));
    post('debug', 'simulate-change: no body', `${D}/simulate-change`, dj({ body: '', seq: 'debug-data' }));
    post('debug', 'simulate-change: malformed JSON', `${D}/simulate-change`, dj({ body: '{' }));
    post('debug', 'simulate-change: array body', `${D}/simulate-change`, dj({ body: '[]' }));
    get('debug', 'pending-changes after', `${D}/pending-changes`, { seq: 'debug-data' });
    get('debug', 'users after', `${D}/users`, { seq: 'debug-data' });
    add('debug', 'clear-changes', 'DELETE', `${D}/clear-changes`, { seq: 'debug-data' });
    get('debug', 'pending-changes after clear', `${D}/pending-changes`, { seq: 'debug-data' });
    post('debug', 'test-notification-all POST again', `${D}/test-notification-all`, dj({ body: '{}' }));
    get('debug', 'GET test-notification-all', `${D}/test-notification-all`);
    get('debug', 'GET simulate-change', `${D}/simulate-change`);
    post('debug', 'POST users', `${D}/users`, dj({ body: '{}' }));
    add('debug', 'DELETE users', 'DELETE', `${D}/users`);
    // lesson reminder helpers
    for (const q of ['', '?time=2026-09-08T09:00:00', '?time=2026-09-08T09:00:00Z', '?time=2026-09-08T09:00:00%2B02:00', '?time=2026-09-12T09:00:00', '?time=2026-09-08', '?time=09:00', '?time=garbage', '?time=', '?time=1700000000000', '?time=2026-07-01T05:00:00Z', '?time=2026-09-08T07:05:00', '?time=2026-09-08T12:25:00', '?time=2026-09-08T18:30:00', '?time=2026-03-29T01:30:00', '?time[]=x', '?time=2026-09-08T09:00:00&time=x']) {
        get('debug', `lesson-reminder-status${q}`, `${D}/lesson-reminder-status${q}`);
    }
    const tl = (n, body, o = {}) => post('debug', `test-lesson-reminder: ${n}`, `${D}/test-lesson-reminder`, dj({ body: typeof body === 'string' ? body : JSON.stringify(body), ...o }));
    tl('no body', '');
    tl('empty object', {});
    tl('dryRun true, ISO time', { time: '2026-09-08T09:00:00', dryRun: true });
    tl('dryRun "true"', { time: '2026-09-08T09:00:00', dryRun: 'true' });
    tl('dryRun "1"', { time: '2026-09-08T09:00:00', dryRun: '1' });
    tl('dryRun 1 (number: not dry)', { time: '2026-09-08T09:00:00', dryRun: 1 });
    tl('real send on a school day 08:50 (A has reminders)', { time: '2026-09-08T08:42:00' });
    tl('real send again (claims are deduplicated)', { time: '2026-09-08T08:42:00' });
    tl('time Z suffix', { time: '2026-09-08T08:42:00Z', dryRun: true });
    tl('time only HH:mm', { time: '08:42', dryRun: true });
    tl('time HH:mm:ss', { time: '08:42:30', dryRun: true });
    tl('time number', { time: 5 });
    tl('time object', { time: {} });
    tl('time without T or colon', { time: '2026' });
    tl('time garbage with T', { time: 'xTy', dryRun: true });
    tl('time Saturday', { time: '2026-09-12T08:42:00', dryRun: true });
    tl('time at night', { time: '2026-09-08T02:00:00', dryRun: true });
    tl('time on a day off of C1 (seed has none)', { time: '2026-09-09T08:42:00', dryRun: true });
    tl('time array body', '[]');
    tl('malformed JSON', '{');
    get('debug', 'GET test-lesson-reminder', `${D}/test-lesson-reminder`);
    for (const q of ['?date=2026-09-08', '?date=2026-09-08', '', '?date=', '?date=2026-09-09', '?date=nope', '?date=%C4%8D', '?date[]=x', '?date=2026-09-08&date=2026-09-09']) {
        add('debug', `clear-lesson-notifications${q}`, 'DELETE', `${D}/clear-lesson-notifications${q}`);
    }
    get('debug', 'GET clear-lesson-notifications', `${D}/clear-lesson-notifications?date=2026-09-08`);
    // subscribe / migrate flows and what they did to the documents
    const n = fresh();
    post('fcm', 'subscribe with a token a legacy document holds', '/api/fcm/subscribe', { json: { userId: n, token: 'tok-A-1' }, headers: bearer(n), seq: 'debug-flow' });
    post('auth', 'migrate legacy user', '/api/auth', { json: { userId: LEG }, headers: bearer(LEG), seq: 'debug-flow' });
    post('fcm', 'A watches a Class timetable with reminders', '/api/fcm/update-preferences', { json: { userId: A, watchedTimetables: [{ type: 'Class', id: 'C1', scheduleType: 'Actual', notificationTypes: { reminders: { next_lesson_subject: true } } }] }, headers: bearer(A), seq: 'debug-flow' });
    get('debug', 'users after the flow', `${D}/users`, { seq: 'debug-flow' });
}));
scenarios.push(scenario('debug-utc', { DEBUG: 'true', TZ: 'UTC' }, ({ get, post }) => {
    const D = '/api/debug';
    post('debug', 'test-lesson-reminder HH:mm in UTC', `${D}/test-lesson-reminder`, { headers: JSON_CT, body: '{"time":"08:42","dryRun":true}' });
    get('debug', 'lesson-reminder-status in UTC', `${D}/lesson-reminder-status?time=2026-09-08T09:00:00`);
    get('debug', 'lesson-reminder-status local time (naive ISO)', `${D}/lesson-reminder-status?time=2026-07-08T09:00:00`);
}));
scenarios.push(scenario('debug-upper-case', { DEBUG: 'TRUE' }, ({ get }) => {
    get('debug', 'DEBUG=TRUE is not "true"', '/api/debug/status');
}));
scenarios.push(scenario('debug-nonlocal-host', { DEBUG: 'true' }, ({ get }) => {
    get('debug', 'Host is a LAN name', '/api/debug/users', { headers: { host: 'school-pc.local:3000' } });
    get('debug', 'ok again', '/api/debug/status');
}));

// ─────────────────────────────────────────────────────────────────────────
// 10. iCal switch and CORS_ORIGINS
// ─────────────────────────────────────────────────────────────────────────
for (const [i, v] of ['false', ' No ', '0', 'OFF', 'off ', 'true', ''].entries()) {
    scenarios.push(scenario(`ical-enabled-${i}`, { ICAL_ENABLED: v }, ({ get }) => {
        get('ical', `ICAL_ENABLED=${JSON.stringify(v)}: valid`, '/api/ical/Class/C1.ics');
        get('ical', `ICAL_ENABLED=${JSON.stringify(v)}: invalid type`, '/api/ical/x/C1.ics');
        get('ical', `ICAL_ENABLED=${JSON.stringify(v)}: missing`, '/api/ical/Class/NOPE.ics');
    }));
}
scenarios.push(scenario('cors-env', { CORS_ORIGINS: ' https://example.cz , https://foo.cz/ ,, http://localhost:3000' }, ({ add, get, post }) => {
    for (const o of ['https://example.cz', 'https://foo.cz', 'https://foo.cz/', 'http://localhost:3000', 'http://127.0.0.1:3000', 'https://bar.cz', 'https://EXAMPLE.cz', '']) {
        get('cors', `origin ${JSON.stringify(o)}`, '/api/status', { headers: { origin: o } });
    }
    add('cors', 'preflight allowed', 'OPTIONS', '/api/fcm/subscribe', { headers: { origin: 'https://example.cz', 'access-control-request-method': 'POST', 'access-control-request-headers': 'content-type' } });
    add('cors', 'preflight default origin (no longer allowed)', 'OPTIONS', '/api/fcm/subscribe', { headers: { origin: 'http://127.0.0.1:3000', 'access-control-request-method': 'POST' } });
    get('cors', 'static with allowed origin', '/index.html', { headers: { origin: 'https://example.cz' } });
}));
scenarios.push(scenario('cors-env-empty', { CORS_ORIGINS: '   ' }, ({ get }) => {
    get('cors', 'blank CORS_ORIGINS falls back to the defaults', '/api/status', { headers: { origin: 'http://localhost:3000' } });
    get('cors', 'blank CORS_ORIGINS: foreign', '/api/status', { headers: { origin: 'https://example.cz' } });
}));
scenarios.push(scenario('cors-env-star', { CORS_ORIGINS: '*' }, ({ get }) => {
    get('cors', 'CORS_ORIGINS=* literal', '/api/status', { headers: { origin: 'https://example.cz' } });
    get('cors', 'CORS_ORIGINS=* without origin', '/api/status');
}));

// ─────────────────────────────────────────────────────────────────────────
// 11. data variants: no data, stale data, odd definitions
// ─────────────────────────────────────────────────────────────────────────
scenarios.push(scenario('no-data', { ADMIN_SECRET }, ({ get }) => {
    get('groups', 'definitions missing', '/api/groups/C1');
    get('status', 'no health, no legacy status', '/api/status');
    get('status', 'strict, no data', '/api/status?strict=1');
    get('ical', 'no timetables', '/api/ical/Class/C1.ics');
    get('ical', 'no timetables, permanent', '/api/ical/Class/C1.ics?schedule=permanent');
    get('admin', 'health without documents', '/api/admin/health', { headers: admin() });
    get('admin', 'runs empty', '/api/admin/runs', { headers: admin() });
    get('admin', 'runs job filter empty', '/api/admin/runs?job=prefetch', { headers: admin() });
    get('admin', 'intervals empty', '/api/admin/runs/intervals', { headers: admin() });
    get('admin', 'changes empty', '/api/admin/changes', { headers: admin() });
    get('admin', 'stats empty', '/api/admin/stats', { headers: admin() });
    get('admin', 'audit has only this run', '/api/admin/audit', { headers: admin() });
    get('fcm', 'preferences of an unknown user', `/api/fcm/preferences/${A}`, { headers: bearer(A) });
    get('favorites', 'favourites of an unknown user', `/api/favorites/${A}`, { headers: bearer(A) });
}, Object.fromEntries(['definitions/current', 'system/health', 'system/prefetchStatus', 'system/migrations', 'timetables/Class_C1_Actual', 'timetables/Class_C1_Next', 'timetables/Class_C1_Permanent', 'timetables/Class_C2_Actual', 'timetables/Class_C2_Next', 'timetables/Class_C2_Permanent', 'timetables/Teacher_T1_Actual', 'timetables/Teacher_T1_Permanent', 'timetables/Room_R1_Actual', 'timetables/Room_R1_Next', 'timetables/Room_R2_Permanent', ...['A', 'B', 'C'].map(() => null).filter(Boolean)].map(k => [k, null])
    .concat(['runs/run-p1', 'runs/run-p2', 'runs/run-p3', 'runs/run-p4', 'runs/run-n1', 'runs/run-n2', 'runs/run-r1', 'runs/run-r2', 'runs/run-c1', 'runs/run-old', 'changes/chg-pending-1', 'changes/chg-pending-2', 'changes/chg-sent-1', 'changes/chg-sent-2', 'changes/chg-sending-1', 'audit/aud-1', 'audit/aud-2', 'audit/aud-3', 'audit/aud-old', 'users/' + A, 'users/' + B, 'users/' + C, 'users/' + LEG, 'users/' + LEG2].map(k => [k, null])))));
scenarios.push(scenario('stale-data', { ADMIN_SECRET }, ({ get }) => {
    get('status', 'stale health', '/api/status');
    get('status', 'stale health, strict', '/api/status?strict=1');
    get('status', 'stale health, strict=true', '/api/status?strict=true');
    get('admin', 'health with stale data and a failing last run', '/api/admin/health', { headers: admin() });
}, {
    'system/health': { lastRunAt: '@now-300s', lastSuccessAt: '@now-100000s', lastStatus: 'login_failed', consecutiveFailures: 7, lastError: 'Login failed', updatedAt: '@now-300s' },
}));
scenarios.push(scenario('legacy-status', {}, ({ get }) => {
    get('status', 'only the legacy prefetchStatus document', '/api/status');
    get('status', 'legacy, strict', '/api/status?strict=1');
}, { 'system/health': null, 'system/prefetchStatus': { isHealthy: true, lastSuccess: '@now-1000s', lastRun: '@now-500s', error: null } }));
scenarios.push(scenario('legacy-status-unhealthy', {}, ({ get }) => {
    get('status', 'legacy status that says unhealthy', '/api/status');
    get('status', 'legacy unhealthy, strict', '/api/status?strict=1');
}, { 'system/health': null, 'system/prefetchStatus': { isHealthy: false, lastSuccess: '@now-1000s', lastRun: '@now-500s', error: 'old failure' } }));
const oddDefinitions = (n, classGroups) => scenarios.push(scenario(`defs-${n}`, {}, ({ get }) => {
    for (const id of ['C1', '0', '1', 'length', '__proto__', 'constructor', 'toString', 'x']) get('groups', `${n}: /api/groups/${id}`, `/api/groups/${id}`);
}, { 'definitions/current': { classes: [], teachers: [], rooms: [], classGroups } }));
oddDefinitions('array', ['x', 'y']);
oddDefinitions('string', 'abc');
oddDefinitions('null', null);
oddDefinitions('number', 5);
oddDefinitions('values', { C1: 'x', C2: null, C3: { a: 1 }, 0: [1], x: [] });
scenarios.push(scenario('defs-missing-field', {}, ({ get }) => { get('groups', 'definitions without classGroups', '/api/groups/C1'); }, { 'definitions/current': { classes: [] } }));

// The read API /api/data/* has its own file.
scenarios.push(...require('./requests-data').scenarios);
scenarios.push(...require('./requests-parser').scenarios);

// Scenarios whose answers list records ordered by a millisecond timestamp (audit, runs): a pause between the
// requests keeps two records from getting the same timestamp, whose order the two stores break differently.
for (const s of scenarios) if (/^(?:admin|cron|proxy)/.test(s.name) || s.name === 'debug') s.spacing = 5;

module.exports = { scenarios, ids: { A, B, C, LEG, LEG2 }, secrets: { admin: SECRET_ADMIN, cron: SECRET_CRON } };

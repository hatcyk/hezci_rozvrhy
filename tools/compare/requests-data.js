'use strict';
// The corpus of the read API /api/data/* (server-rs/STORAGE.md, "Read API"): every route, every kind
// of token, odd documents, ids that stretch the validation, conditional requests, methods and paths.
// Required by requests.js, which appends the scenarios to its list. All requests use route `data`.
//
// Request paths are written as they go on the wire. `wire()` turns a JS string into the bytes of its
// UTF-8 form, one character per byte, because the harness client writes the request line as latin1.

const A = 'anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f';        // in the seed (users/<A>)
const FRESH = 'anon-6e1f0a52-3b7c-4d98-a0e1-7f2b9c4d1e83';    // valid token, no user document
const LEG = 'anonymous-1700000000000';                        // legacy id, in the seed
const NOBODY = 'anonymous-1700000000777';                     // legacy id, not in the seed
const ORIGIN = 'http://localhost:3000';

const wire = (s) => Buffer.from(s, 'utf8').toString('latin1');
const bearer = (uid) => ({ authorization: `Bearer valid:${uid}` });
const D = '/api/data';
const TT = (type, id, schedule) => `${D}/timetables/${type}/${id}/${schedule}`;
const hex = (n) => n.toString(16).toUpperCase().padStart(2, '0');
const pct = (s) => [...Buffer.from(s, 'utf8')].map((b) => `%${hex(b)}`).join('');
const cp = (s) => [...s].map((c) => c.codePointAt(0).toString(16).toUpperCase().padStart(4, '0')).join('+');

const TYPES = ['Class', 'Teacher', 'Room'];
const SCHEDULES = ['Actual', 'Next', 'Permanent'];
const AGGREGATES = ['changes_Actual', 'changes_Next', 'freeRooms_Actual', 'freeRooms_Next'];
const ROUTES = [`${D}/definitions`, TT('Class', 'C1', 'Actual'), `${D}/aggregates/changes_Actual`, `${D}/last-update`];

function scenario(name, env, build, patch = {}) {
    const requests = [];
    const add = (rname, method, path, opts = {}) => { requests.push({ route: 'data', name: rname, method, path, ...opts }); };
    build({ add, get: (n, p, o) => add(n, 'GET', p, { headers: bearer(A), ...o }), raw: (n, p, o) => add(n, 'GET', p, o) });
    return { name, env, patch, requests };
}

const out = [];

// ── tokens: every route with every kind of Authorization header ──────────────────────────────────
out.push(scenario('data-auth', { DEBUG: 'true' }, ({ add, raw }) => {
    add('debug listing of users before', 'GET', '/api/debug/users');
    const tokens = [
        ['no Authorization', undefined],
        ['empty Authorization', ''],
        ['Bearer without a token', 'Bearer'],
        ['Bearer and a space', 'Bearer '],
        ['lower-case bearer', `bearer valid:${A}`],
        ['upper-case BEARER', `BEARER valid:${A}`],
        ['Basic', 'Basic dXNlcjpwYXNz'],
        ['token without the scheme', `valid:${A}`],
        ['garbage token', 'Bearer garbage'],
        ['empty uid (fake-backend artefact)', 'Bearer valid:'],
        ['two spaces after Bearer', `Bearer  valid:${A}`],
        ['trailing space', `Bearer valid:${A} `],
        ['token with a second word', `Bearer valid:${A} extra`],
        ['tab after Bearer', `Bearer\tvalid:${A}`],
        ['valid user with a document', `Bearer valid:${A}`],
        ['valid user without a document', `Bearer valid:${FRESH}`],
        ['valid legacy user with a document', `Bearer valid:${LEG}`],
        ['valid legacy user without a document', `Bearer valid:${NOBODY}`],
        ['valid with an auth_time suffix', `Bearer valid:${A}#1762000999`],
        ['uid that is no user id at all', 'Bearer valid:../users/x'],
        ['a path as the uid', `Bearer valid:users/${A}`],
        ['very long garbage token', `Bearer ${'x'.repeat(9000)}`],
    ];
    for (const route of ROUTES) {
        for (const [n, value] of tokens) raw(`${route.replace(D, '')}: ${n}`, route, { headers: value === undefined ? {} : { authorization: value } });
    }
    // 401 comes before everything else
    raw('401 before 400: bad timetable, no token', TT('Nope', 'x', 'Never'), {});
    raw('401 before 400: bad timetable, bad token', TT('Nope', 'x', 'Never'), { headers: { authorization: 'Bearer garbage' } });
    raw('401 before 400: bad aggregate, no token', `${D}/aggregates/nope`, {});
    raw('401 before 404: missing timetable, no token', TT('Class', 'ZZZ', 'Actual'), {});
    raw('malformed escape and no token', TT('Class', '%ZZ', 'Actual'), {});
    raw('malformed escape and a valid token', TT('Class', '%ZZ', 'Actual'), { headers: bearer(A) });
    raw('unknown path, no token', `${D}/nope`, {});
    raw('unknown path, valid token', `${D}/nope`, { headers: bearer(A) });
    raw('token in the query string only', `${D}/definitions?access_token=valid:${A}&token=valid:${A}`, {});
    raw('token in other headers only', `${D}/definitions`, { headers: { 'x-forwarded-authorization': `Bearer valid:${A}`, cookie: `token=valid:${A}`, 'proxy-authorization': `Bearer valid:${A}` } });
    for (const m of ['POST', 'PUT', 'DELETE', 'PATCH']) {
        add(`${m} without a token`, m, `${D}/definitions`);
        add(`${m} with a token and a body`, m, `${D}/definitions`, { headers: bearer(A), json: { userId: A } });
    }
    add('debug listing of users after (no document was created)', 'GET', '/api/debug/users');
}));

// ── definitions, and the routing around /api/data ─────────────────────────────────────────────────
out.push(scenario('data-definitions', {}, ({ add, get }) => {
    get('definitions', `${D}/definitions`);
    get('trailing slash', `${D}/definitions/`);
    get('double trailing slash', `${D}/definitions//`);
    get('upper-case path', '/API/DATA/DEFINITIONS');
    get('upper-case route name', `${D}/DEFINITIONS`);
    get('upper-case segment /API', '/API/data/definitions');
    get('query string', `${D}/definitions?x=1&x=2`);
    get('empty query', `${D}/definitions?`);
    get('matrix parameter', `${D}/definitions;a=b`);
    get('encoded hash', `${D}/definitions%23x`);
    get('encoded slash after', `${D}/definitions%2F`);
    get('encoded letter in the route name', `${D}/%64efinitions`);
    get('double slash before data', '/api//data/definitions');
    get('double slash inside', '/api/data//definitions');
    get('leading double slash', '//api/data/definitions');
    get('dot segment', '/api/data/./definitions');
    get('dot-dot segment', '/api/data/x/../definitions');
    get('dot-dot out of data', '/api/data/../data/definitions');
    get('sub-path', `${D}/definitions/extra`);
    get('/api/data', D);
    get('/api/data/', `${D}/`);
    get('/api/data//', `${D}//`);
    get('/api/data?x=1', `${D}?x=1`);
    get('unknown', `${D}/unknown`);
    get('unknown, deep', `${D}/a/b/c/d`);
    get('/api/dat', '/api/dat');
    get('/api/datax/definitions', '/api/datax/definitions');
    get('/api/data.json', '/api/data.json');
    get('/api/data/users', `${D}/users`);
    get('/api/data/system/health', `${D}/system/health`);
    get('/api/data/audit/aud-1', `${D}/audit/aud-1`);
    get('/api/data/definitions/current', `${D}/definitions/current`);
    get('/api/data/metadata/lastPrefetch', `${D}/metadata/lastPrefetch`);
    add('HEAD', 'HEAD', `${D}/definitions`, { headers: bearer(A) });
    add('HEAD, no token', 'HEAD', `${D}/definitions`);
    add('HEAD, trailing slash', 'HEAD', `${D}/definitions/`, { headers: bearer(A) });
    add('HEAD, unknown', 'HEAD', `${D}/unknown`, { headers: bearer(A) });
    for (const m of ['POST', 'PUT', 'DELETE', 'PATCH']) {
        add(`${m} with a token, no body`, m, `${D}/definitions`, { headers: bearer(A) });
        add(`${m} with a token and a JSON body`, m, `${D}/definitions`, { headers: bearer(A), json: { classes: [] } });
        add(`${m} no token, JSON body`, m, `${D}/definitions`, { json: { classes: [] } });
    }
    add('POST with a broken JSON body', 'POST', `${D}/definitions`, { headers: { ...bearer(A), 'content-type': 'application/json' }, body: '{' });
    add('GET with a broken JSON body', 'GET', `${D}/definitions`, { headers: { ...bearer(A), 'content-type': 'application/json' }, body: '{' });
    add('GET with a JSON body', 'GET', `${D}/definitions`, { headers: bearer(A), json: { a: 1 } });
    add('GET with a body over 50 kB', 'GET', `${D}/definitions`, { headers: { ...bearer(A), 'content-type': 'application/json' }, body: JSON.stringify({ pad: 'x'.repeat(60000) }) });
    add('POST to a timetable', 'POST', TT('Class', 'C1', 'Actual'), { headers: bearer(A), json: {} });
    add('POST to an aggregate', 'POST', `${D}/aggregates/changes_Actual`, { headers: bearer(A), json: {} });
    add('POST to last-update', 'POST', `${D}/last-update`, { headers: bearer(A), json: {} });
    add('POST to an unknown path', 'POST', `${D}/nope`, { headers: bearer(A), json: {} });
    add('OPTIONS without Origin', 'OPTIONS', `${D}/definitions`);
    get('Accept-Encoding gzip', `${D}/definitions`, { headers: { ...bearer(A), 'accept-encoding': 'gzip, br' } });
    get('Accept: text/html', `${D}/definitions`, { headers: { ...bearer(A), accept: 'text/html' } });
    get('Accept: application/xml', `${D}/definitions`, { headers: { ...bearer(A), accept: 'application/xml' } });
    get('Range', `${D}/definitions`, { headers: { ...bearer(A), range: 'bytes=0-9' } });
    get('Host with another name', `${D}/definitions`, { headers: { ...bearer(A), host: 'rozvrhy.example' } });
    get('Origin allowed', `${D}/definitions`, { headers: { ...bearer(A), origin: ORIGIN } });
    get('Origin foreign', `${D}/definitions`, { headers: { ...bearer(A), origin: 'https://evil.example' } });
    get('Origin null', `${D}/definitions`, { headers: { ...bearer(A), origin: 'null' } });
}));

// ── CORS, Cache-Control and conditional requests on every route ───────────────────────────────────
out.push(scenario('data-headers', {}, ({ add, get, raw }) => {
    for (const route of ROUTES) {
        const n = route.replace(D, '');
        get(`${n}: first`, route, { seq: `etag ${n}` });
        for (const origin of [ORIGIN, 'https://evil.example', 'null', 'HTTP://LOCALHOST:3000', `${ORIGIN}/`]) get(`${n}: Origin ${origin}`, route, { headers: { ...bearer(A), origin } });
        raw(`${n}: allowed origin, no token (401)`, route, { headers: { origin: ORIGIN } });
        add(`${n}: allowed origin, no token, HEAD`, 'HEAD', route, { headers: { origin: ORIGIN } });
        add(`${n}: preflight allowed origin`, 'OPTIONS', route, { headers: { origin: ORIGIN, 'access-control-request-method': 'GET', 'access-control-request-headers': 'authorization' } });
        add(`${n}: preflight foreign origin`, 'OPTIONS', route, { headers: { origin: 'https://evil.example', 'access-control-request-method': 'GET', 'access-control-request-headers': 'authorization' } });
        add(`${n}: preflight no Access-Control-Request-Method`, 'OPTIONS', route, { headers: { origin: ORIGIN } });
        add(`${n}: preflight with a token`, 'OPTIONS', route, { headers: { origin: ORIGIN, 'access-control-request-method': 'GET', ...bearer(A) } });
        add(`${n}: preflight for POST`, 'OPTIONS', route, { headers: { origin: ORIGIN, 'access-control-request-method': 'POST', 'access-control-request-headers': 'content-type,authorization,if-none-match' } });
        add(`${n}: OPTIONS without Origin`, 'OPTIONS', route);
        add(`${n}: HEAD`, 'HEAD', route, { headers: bearer(A) });
        add(`${n}: HEAD, Origin`, 'HEAD', route, { headers: { ...bearer(A), origin: ORIGIN } });
        // conditional requests: the validator of the first answer in all its forms
        const c = (nm, map, extra = {}) => get(`${n}: If-None-Match ${nm}`, route, { cond: { header: 'if-none-match', from: 'etag', ref: `${n}: first`, map }, seq: `etag ${n}`, ...extra });
        c('= ETag', undefined);
        c('weak toggled (strong form)', undefined, { cond: { header: 'if-none-match', from: 'etag', ref: `${n}: first`, weak: true } });
        c('strong copy', (v) => v.replace(/^W\//, ''));
        c('wrong value', () => '"x"');
        c('wrong weak value', () => 'W/"x"');
        c('*', () => '*');
        c('* and a wrong value', () => '*, "x"');
        c('ETag after a wrong one', (v) => `"x", ${v}`);
        c('ETag before a wrong one', (v) => `${v}, "x"`);
        c('ETag without a space after the comma', (v) => `"x",${v}`);
        c('ETag twice', (v) => `${v}, ${v}`);
        c('ETag in lower-case w/', (v) => v.replace(/^W\//, 'w/'));
        c('ETag without quotes', (v) => v.replace(/^W\//, '').replace(/"/g, ''));
        c('ETag with a trailing space', (v) => `${v} `);
        c('ETag, tab-separated list', (v) => `"x"\t,\t${v}`);
        c('empty quotes', () => '""');
        c('= ETag, token missing (401, not 304)', undefined, { headers: {} });
        c('= ETag, Cache-Control: no-cache in the request', undefined, { headers: { ...bearer(A), 'cache-control': 'no-cache' } });
        c('= ETag, Cache-Control: max-age=0', undefined, { headers: { ...bearer(A), 'cache-control': 'max-age=0' } });
        c('= ETag, Pragma: no-cache', undefined, { headers: { ...bearer(A), pragma: 'no-cache' } });
        c('= ETag, If-Modified-Since in the past', undefined, { headers: { ...bearer(A), 'if-modified-since': 'Thu, 01 Jan 1970 00:00:00 GMT' } });
        c('= ETag, If-Match', undefined, { headers: { ...bearer(A), 'if-match': '"x"' } });
        c('= ETag, Origin', undefined, { headers: { ...bearer(A), origin: ORIGIN } });
        c('= ETag, HEAD', undefined, { method: 'HEAD' });
        get(`${n}: If-Modified-Since far in the future`, route, { headers: { ...bearer(A), 'if-modified-since': 'Wed, 01 Jan 2200 00:00:00 GMT' } });
        get(`${n}: If-Modified-Since garbage`, route, { headers: { ...bearer(A), 'if-modified-since': 'x' } });
        get(`${n}: If-Unmodified-Since`, route, { headers: { ...bearer(A), 'if-unmodified-since': 'Thu, 01 Jan 1970 00:00:00 GMT' } });
        get(`${n}: Range`, route, { headers: { ...bearer(A), range: 'bytes=0-4' } });
        get(`${n}: If-Range`, route, { headers: { ...bearer(A), range: 'bytes=0-4', 'if-range': '"x"' } });
    }
    // the validator of one resource sent to another
    get('definitions: first (for the foreign validator)', `${D}/definitions`, { seq: 'etag cross' });
    get('timetable with the ETag of the definitions', TT('Class', 'C1', 'Actual'), { cond: { header: 'if-none-match', from: 'etag', ref: 'definitions: first (for the foreign validator)' }, seq: 'etag cross' });
    // a 404 / 400 answer carries an ETag too, and 304 only exists for 2xx
    get('404: first', TT('Class', 'ZZZ', 'Actual'), { seq: 'etag 404' });
    get('404: If-None-Match = its ETag', TT('Class', 'ZZZ', 'Actual'), { cond: { header: 'if-none-match', from: 'etag', ref: '404: first' }, seq: 'etag 404' });
    get('404: If-None-Match *', TT('Class', 'ZZZ', 'Actual'), { headers: { ...bearer(A), 'if-none-match': '*' } });
    get('400: If-None-Match *', TT('Class', 'ZZZ', 'Never'), { headers: { ...bearer(A), 'if-none-match': '*' } });
    raw('401: If-None-Match *', `${D}/definitions`, { headers: { 'if-none-match': '*' } });
    // Accept-Encoding does not change the ETag or the bytes
    get('gzip', `${D}/definitions`, { headers: { ...bearer(A), 'accept-encoding': 'gzip' } });
    get('identity', `${D}/definitions`, { headers: { ...bearer(A), 'accept-encoding': 'identity' } });
}));

// ── timetables: the matrix, then every spelling of an id ──────────────────────────────────────────
const astral = (n) => '😀'.repeat(n);                // U+1F600: 2 UTF-16 units, 1 code point
const SEEDED = [['Class', 'C1'], ['Class', 'C2'], ['Teacher', 'T1'], ['Room', 'R1'], ['Room', 'R2']];

const oddDocs = {
    'timetables/Class_D1_Actual': { type: 'Class', id: 'D1', scheduleType: 'Actual' },                  // data missing
    'timetables/Class_D2_Actual': { data: null },
    'timetables/Class_D3_Actual': { data: { a: 1 } },
    'timetables/Class_D4_Actual': { data: 'text' },
    'timetables/Class_D5_Actual': { data: [] },
    'timetables/Class_D6_Actual': { data: 5 },
    'timetables/Class_D7_Actual': { data: [null, 1, 'x', [], {}, [[1]], { a: null }, true, false, 0, -0, 1.5, 0.1, 1e21, 1e-7, 123456789.123456789] },
    'timetables/Class_D8_Actual': { data: false },
    'timetables/Class_D9_Actual': {},
    'timetables/Class_D10_Actual': { Data: [1], DATA: [2], data: [3], data2: [4] },
    'timetables/Class_D11_Actual': { data: [{ $timestamp: '2026-01-02T03:04:05Z' }, { $timestamp: '2026-01-02T03:04:05.5+01:00' }, { $timestamp: '2026-01-02T03:04:05.1239Z' }, { $timestamp: '1969-12-31T23:59:59.999Z' }, { $timestamp: '0001-01-01T00:00:00Z' }, { $timestamp: '2026-01-02T03:04:05-00:00' }] },
    'timetables/Class_D12_Actual': { data: [{ x: { y: [{ z: { $timestamp: '2026-05-06T07:08:09Z' } }] } }, { $timestamp: '2026-05-06T07:08:09Z', other: 1 }, { $timestamp: 5 }, { $timestamp: null }, { $timestamp: ['2026-05-06T07:08:09Z'] }, { $timestamp: { $timestamp: '2026-05-06T07:08:09Z' } }] },
    'timetables/Class_D13_Actual': { data: [{ '10': 'a', '9': 'b', b: 'c', a: 'd', B: 'e', 'é': 'f', 'z': 'g', '': 'h', '-1': 'i', '01': 'j', '1': 'k', '4294967294': 'l', '4294967295': 'm' }] },
    'timetables/Class_D14_Actual': { data: ['\u0000 NUL', '\u007f DEL', '\u0085 NEL', '\u2028 LS \u2029 PS', '</script><!--', '"quoted" \\ back', '😀 astral', 'Ž\u0301 combining', '\ufeff BOM', '\ufffe nonchar', '\n\r\t'] },
    'timetables/Class_D15_Actual': { data: [], timetable: 'Class_D14_Actual' },
    // the document key is type_id_schedule: ids that contain "_" or a schedule word
    'timetables/Class_1A_Actual': { data: [{ which: 'Class/1A/Actual' }] },
    'timetables/Class_1A_Actual_Next': { data: [{ which: 'Class/1A_Actual/Next' }] },
    'timetables/Class_1A_Next': { data: [{ which: 'Class/1A/Next' }] },
    'timetables/Class_1A_Next_Actual': { data: [{ which: 'Class/1A_Next/Actual' }] },
    'timetables/Class_Teacher_T1_Actual': { data: [{ which: 'Class/Teacher_T1/Actual' }] },
    'timetables/Class_T1_Actual_Permanent': { data: [{ which: 'Class/T1_Actual/Permanent' }] },
    'timetables/Teacher_T1_Actual_Permanent': { data: [{ which: 'Teacher/T1_Actual/Permanent' }] },
    'timetables/Class__Actual': { data: [{ which: 'Class//Actual (empty id)' }] },
    'timetables/Class_._Actual': { data: [{ which: 'dot id' }] },
    'timetables/Class_.._Actual': { data: [{ which: 'dot-dot id' }] },
    'timetables/Class_a b_Actual': { data: [{ which: 'space' }] },
    'timetables/Class_a+b_Actual': { data: [{ which: 'plus' }] },
    'timetables/Class_a%b_Actual': { data: [{ which: 'percent' }] },
    'timetables/Class_a%2Fb_Actual': { data: [{ which: 'literal %2F' }] },
    'timetables/Class_a\\b_Actual': { data: [{ which: 'backslash' }] },
    'timetables/Class_a?b_Actual': { data: [{ which: 'question mark' }] },
    'timetables/Class_a#b_Actual': { data: [{ which: 'hash' }] },
    'timetables/Class_Š1_Actual': { data: [{ which: 'S caron' }] },
    'timetables/Class_é_Actual': { data: [{ which: 'e acute, precomposed' }] },
    'timetables/Class_e\u0301_Actual': { data: [{ which: 'e + combining acute' }] },
    'timetables/Class_\u0080_Actual': { data: [{ which: 'C1 control U+0080' }] },
    'timetables/Class_\u0085_Actual': { data: [{ which: 'C1 control U+0085 (NEL)' }] },
    'timetables/Class_\u009f_Actual': { data: [{ which: 'C1 control U+009F' }] },
    'timetables/Class_\u00a0_Actual': { data: [{ which: 'no-break space' }] },
    'timetables/Class_\u2028_Actual': { data: [{ which: 'line separator' }] },
    'timetables/Class_\u200b_Actual': { data: [{ which: 'zero width space' }] },
    'timetables/Class_\ufeff_Actual': { data: [{ which: 'BOM' }] },
    [`timetables/Class_${'a'.repeat(63)}_Actual`]: { data: [{ which: '63' }] },
    [`timetables/Class_${'a'.repeat(64)}_Actual`]: { data: [{ which: '64' }] },
    [`timetables/Class_${'a'.repeat(65)}_Actual`]: { data: [{ which: '65' }] },
    [`timetables/Class_${'š'.repeat(64)}_Actual`]: { data: [{ which: '64 x s caron (BMP, 2 bytes each)' }] },
    [`timetables/Class_${'š'.repeat(65)}_Actual`]: { data: [{ which: '65 x s caron' }] },
    [`timetables/Class_${'\u20ac'.repeat(64)}_Actual`]: { data: [{ which: '64 x euro (BMP, 3 bytes)' }] },
    [`timetables/Class_${astral(31)}_Actual`]: { data: [{ which: '31 astral' }] },
    [`timetables/Class_${astral(32)}_Actual`]: { data: [{ which: '32 astral = 64 UTF-16 units' }] },
    [`timetables/Class_${astral(33)}_Actual`]: { data: [{ which: '33 astral = 66 UTF-16 units' }] },
    [`timetables/Class_${astral(40)}_Actual`]: { data: [{ which: '40 astral = 80 units, 40 code points' }] },
    [`timetables/Class_${astral(64)}_Actual`]: { data: [{ which: '64 astral = 128 units, 64 code points' }] },
    [`timetables/Class_${astral(65)}_Actual`]: { data: [{ which: '65 astral' }] },
    [`timetables/Class_${'a'.repeat(63)}${astral(1)}_Actual`]: { data: [{ which: '63 ascii + 1 astral = 64 code points, 65 units' }] },
    [`timetables/Class_${'a'.repeat(62)}${astral(1)}_Actual`]: { data: [{ which: '62 ascii + 1 astral = 63 code points, 64 units' }] },
    [`timetables/Class_${'e\u0301'.repeat(32)}_Actual`]: { data: [{ which: '32 x (e + combining acute) = 64 code points' }] },
    [`timetables/Class_${'e\u0301'.repeat(33)}_Actual`]: { data: [{ which: '33 x (e + combining acute) = 66 code points' }] },
    'timetables/Teacher_NOV_Next': { data: [{ which: 'Teacher/NOV/Next' }] },
    // a document of another collection that a crafted id would have to reach
    'users/Class_x_Actual': { tokens: ['SECRET-USER-TOKEN'], data: [{ which: 'LEAK users/' }] },
};

out.push(scenario('data-timetables', {}, ({ add, get }) => {
    // 3 types x 3 schedules over the seeded ids, and the ones the seed does not have
    for (const [type, id] of SEEDED) for (const s of SCHEDULES) get(`${type}/${id}/${s}`, TT(type, id, s));
    for (const type of TYPES) for (const s of SCHEDULES) get(`missing ${type}/ZZZ/${s}`, TT(type, 'ZZZ', s));
    for (const [type, id] of SEEDED) for (const s of SCHEDULES) get(`trailing slash ${type}/${id}/${s}`, `${TT(type, id, s)}/`);
    for (const [n, t, s] of [['lower-case type', 'class', 'Actual'], ['upper-case type', 'CLASS', 'Actual'], ['plural type', 'Classes', 'Actual'], ['empty type', '', 'Actual'], ['type with a space', 'Class%20', 'Actual'], ['encoded type', '%43lass', 'Actual'], ['type with a NUL', 'Class%00', 'Actual'], ['type Group', 'Group', 'Actual'], ['type __proto__', '__proto__', 'Actual'], ['type constructor', 'constructor', 'Actual'], ['type toString', 'toString', 'Actual'], ['type hasOwnProperty', 'hasOwnProperty', 'Actual'],
        ['lower-case schedule', 'Class', 'actual'], ['upper-case schedule', 'Class', 'ACTUAL'], ['schedule Current', 'Class', 'Current'], ['schedule Permanent2', 'Class', 'Permanent2'], ['schedule permanent', 'Class', 'permanent'], ['empty schedule', 'Class', ''], ['schedule with a space', 'Class', 'Actual%20'], ['schedule Actual_Next', 'Class', 'Actual_Next'], ['encoded schedule', 'Class', '%41ctual'], ['schedule __proto__', 'Class', '__proto__'], ['schedule constructor', 'Class', 'constructor'], ['schedule with a NUL', 'Class', 'Actual%00']]) {
        get(`${n}: ${t}/C1/${s}`, TT(t, 'C1', s));
    }
    // wrong shape
    get('no schedule', `${D}/timetables/Class/C1`);
    get('no schedule, trailing slash', `${D}/timetables/Class/C1/`);
    get('no id and no schedule', `${D}/timetables/Class`);
    get('only timetables', `${D}/timetables`);
    get('only timetables/', `${D}/timetables/`);
    get('extra segment', `${D}/timetables/Class/C1/Actual/extra`);
    get('extra empty segment (two slashes)', `${D}/timetables/Class/C1/Actual//`);
    get('double slash before the type', `${D}/timetables//Class/C1/Actual`);
    get('double slash after the type: empty id', `${D}/timetables/Class//Actual`);
    get('double slash before the schedule', `${D}/timetables/Class/C1//Actual`);
    get('empty id, trailing slash', `${D}/timetables/Class//Actual/`);
    get('all empty', `${D}/timetables///`);
    get('upper-case TIMETABLES', `${D}/TIMETABLES/Class/C1/Actual`);
    get('upper-case path', '/API/DATA/TIMETABLES/Class/C1/Actual');
    get('singular /timetable/', `${D}/timetable/Class/C1/Actual`);
    get('swapped: schedule before id', `${D}/timetables/Class/Actual/C1`);
    get('query string', `${TT('Class', 'C1', 'Actual')}?type=Teacher&id=T1&schedule=Next`);
    get('query string with a slash', `${TT('Class', 'C1', 'Actual')}?x=/../..`);
    get('encoded hash in the id', TT('Class', 'C1%23x', 'Actual'));
    get('matrix parameter on the id', TT('Class', 'C1;x=1', 'Actual'));
    // the id
    const id = (n, i, o) => get(n, TT('Class', i, 'Actual'), o);
    id('id 1 char', 'x');
    id('id 63 chars', 'a'.repeat(63));
    id('id 64 chars', 'a'.repeat(64));
    id('id 65 chars', 'a'.repeat(65));
    id('id 2000 chars', 'a'.repeat(2000));
    id('id 8000 chars', 'a'.repeat(8000));
    id('id 64 chars encoded', '%61'.repeat(64));
    id('id 65 chars encoded', '%61'.repeat(65));
    id('id 64 x s-caron, encoded', pct('š'.repeat(64)));
    id('id 65 x s-caron, encoded', pct('š'.repeat(65)));
    id('id 64 x s-caron, raw bytes', wire('š'.repeat(64)));
    id('id 64 x euro, encoded', pct('\u20ac'.repeat(64)));
    id('id 64 x euro, raw bytes', wire('\u20ac'.repeat(64)));
    for (const n of [31, 32, 33, 40, 64, 65, 200]) {
        id(`id ${n} astral, encoded (${n * 2} UTF-16 units, ${n} code points)`, pct(astral(n)));
        id(`id ${n} astral, raw bytes`, wire(astral(n)));
    }
    id('id 63 ascii + 1 astral, encoded (64 code points, 65 units)', pct('a'.repeat(63) + astral(1)));
    id('id 62 ascii + 1 astral, encoded (63 code points, 64 units)', pct('a'.repeat(62) + astral(1)));
    id('id 64 ascii + 1 astral, encoded (65 code points)', pct('a'.repeat(64) + astral(1)));
    id('id 32 x (e + combining acute), encoded', pct('e\u0301'.repeat(32)));
    id('id 33 x (e + combining acute), encoded', pct('e\u0301'.repeat(33)));
    id('id of a seeded document: S caron, encoded', '%C5%A01');
    id('id of a seeded document: S caron, raw bytes', wire('Š1'));
    id('S caron, encoded in lower-case hex', '%c5%a01');
    id('S caron, Latin-1 encoded (invalid UTF-8)', '%8A1');
    id('e acute precomposed, encoded', '%C3%A9');
    id('e + combining acute, encoded', 'e%CC%81');
    id('id with an encoded space', 'a%20b');
    id('id with a raw space (not valid HTTP; the client sends it as is)', 'a b');
    id('id with +', 'a+b');
    id('id with %2B', 'a%2Bb');
    id('id with a literal percent (%25)', 'a%25b');
    id('id %252F (a literal %2F after decoding)', 'a%252Fb');
    id('id with an encoded backslash', 'a%5Cb');
    id('id with a raw backslash', 'a\\b');
    id('id with ?', 'a%3Fb');
    id('id with #', 'a%23b');
    id('id with ;', 'a%3Bb');
    id('id with &=', 'a%26b%3Dc');
    id('id .', '.');
    id('id ..', '..');
    id('id %2e', '%2e');
    id('id %2e%2e', '%2e%2e');
    id('id %2E%2E', '%2E%2E');
    id('id ...', '...');
    id('id .%2e', '.%2e');
    id('id with %2F', 'a%2Fb');
    id('id with %2f (lower-case)', 'a%2fb');
    id('id %2F only', '%2F');
    id('id %2F%2E%2E%2F (slash dot dot slash)', '%2F%2E%2E%2F');
    id('id ..%2F..%2Fusers%2F<uid>', `..%2F..%2Fusers%2F${A}`);
    id('id traversal to users, raw ..', `../../users/${A}`);
    id('id %5C..%5C', '%5C..%5C');
    id('id %2Fusers%2F<uid>', `%2Fusers%2F${A}`);
    id('id x (users/Class_x_Actual exists, timetables/ does not)', 'x');
    id('id %00', '%00');
    id('id a%00b', 'a%00b');
    id('id a%00 (trailing NUL)', 'a%00');
    id('id %00a', '%00a');
    id('id %2500 (literal %00)', '%2500');
    id('id %20', '%20');
    id('id %20%20', '%20%20');
    id('id %E2%80%A8 (U+2028)', '%E2%80%A8');
    id('id %E2%80%8B (zero width space)', '%E2%80%8B');
    id('id %EF%BB%BF (BOM)', '%EF%BB%BF');
    id('id %EF%BF%BE (noncharacter U+FFFE)', '%EF%BF%BE');
    id('id %EF%BF%BD (U+FFFD)', '%EF%BF%BD');
    id('id %F3%A0%80%80 (tag character)', '%F3%A0%80%80');
    id('id %E2%80%AE (right-to-left override)', '%E2%80%AE');
    id('id %EE%80%80 (private use)', '%EE%80%80');
    // C0, DEL and every C1 character
    for (let c = 0; c <= 0x1f; c++) id(`id a%${hex(c)}b (C0 U+${hex(c).padStart(4, '0')})`, `a%${hex(c)}b`);
    id('id a%7Fb (DEL)', 'a%7Fb');
    for (let c = 0x80; c <= 0x9f; c++) id(`id a%C2%${hex(c)}b (C1 U+${c.toString(16).toUpperCase().padStart(4, '0')})`, `a%C2%${hex(c)}b`);
    id('id %C2%80 alone', '%C2%80');
    id('id %C2%9F alone', '%C2%9F');
    id('id %C2%A0 (the first character after the C1 block)', '%C2%A0');
    id('raw bytes: C1 U+0085', wire('a\u0085b'));
    // percent-decoding errors and invalid UTF-8
    for (const bad of ['%E0%A4%A', '%zz', '%ZZ', '%', 'a%', 'a%4', '%4', '%G1', '%1G', '%u0041', '%%', '%25%', '%FF', '%C0%AF', '%C1%81', '%ED%A0%80', '%ED%BF%BF', '%F4%90%80%80', '%F8%88%80%80%80', '%80', '%C2', '%E2%82', '%E2%82%', 'a%FFb', '%FE%FF', '%EF%BB%BF%FF', '%00%FF', '%F0%9F%98', '%F0%9F%98%80%F0']) {
        id(`id ${bad} (decoding)`, bad);
    }
    // ids that confuse the document key type_id_schedule
    get('key: Class/1A/Actual', TT('Class', '1A', 'Actual'));
    get('key: Class/1A_Actual/Next -> Class_1A_Actual_Next', TT('Class', '1A_Actual', 'Next'));
    get('key: Class/1A/Next', TT('Class', '1A', 'Next'));
    get('key: Class/1A_Next/Actual', TT('Class', '1A_Next', 'Actual'));
    get('key: Class/Teacher_T1/Actual', TT('Class', 'Teacher_T1', 'Actual'));
    get('key: Teacher/T1/Actual (seeded, not the Class_ ones)', TT('Teacher', 'T1', 'Actual'));
    get('key: Class/T1_Actual/Permanent', TT('Class', 'T1_Actual', 'Permanent'));
    get('key: Teacher/T1_Actual/Permanent', TT('Teacher', 'T1_Actual', 'Permanent'));
    get('key: Class//Actual (empty id) -> Class__Actual', `${D}/timetables/Class//Actual`);
    get('key: Class/_/Actual', TT('Class', '_', 'Actual'));
    get('key: Class/__/Actual', TT('Class', '__', 'Actual'));
    get('key: Class/_Actual/Actual', TT('Class', '_Actual', 'Actual'));
    get('key: Room/C1_Actual/Actual', TT('Room', 'C1_Actual', 'Actual'));
    get('key: Class/NOV/Next (the document is Teacher_NOV_Next)', TT('Class', 'NOV', 'Next'));
    get('key: Teacher/NOV/Next', TT('Teacher', 'NOV', 'Next'));
    // documents with odd contents
    for (let i = 1; i <= 15; i++) get(`document D${i}`, TT('Class', `D${i}`, 'Actual'));
    for (const i of ['e\u0301', 'é', '\u0080', '\u0085', '\u009f', '\u00a0', '\u2028', '\u200b', '\ufeff']) get(`document with the id U+${cp(i)}, encoded`, TT('Class', pct(i), 'Actual'));
    for (const k of ['a'.repeat(63), 'a'.repeat(64), 'a'.repeat(65), 'š'.repeat(64), 'š'.repeat(65), '\u20ac'.repeat(64), astral(31), astral(32), astral(33), astral(40), astral(64), astral(65), 'a'.repeat(63) + astral(1), 'a'.repeat(62) + astral(1), 'e\u0301'.repeat(32), 'e\u0301'.repeat(33)]) {
        get(`seeded document of a ${[...k].length}-code-point id (${k.length} UTF-16 units, first ${[...k].slice(0, 2).join('')}), encoded`, TT('Class', pct(k), 'Actual'));
    }
    add('HEAD, existing', 'HEAD', TT('Class', 'C1', 'Actual'), { headers: bearer(A) });
    add('HEAD, 404', 'HEAD', TT('Class', 'ZZZ', 'Actual'), { headers: bearer(A) });
    add('HEAD, 400', 'HEAD', TT('Class', 'C1', 'Never'), { headers: bearer(A) });
    add('HEAD, malformed escape', 'HEAD', TT('Class', '%ZZ', 'Actual'), { headers: bearer(A) });
    add('OPTIONS', 'OPTIONS', TT('Class', 'C1', 'Actual'), { headers: { origin: ORIGIN, 'access-control-request-method': 'GET' } });
    add('OPTIONS, invalid id', 'OPTIONS', TT('Class', '%ZZ', 'Actual'), { headers: { origin: ORIGIN, 'access-control-request-method': 'GET' } });
    for (const m of ['POST', 'PUT', 'DELETE']) add(`${m} on an existing timetable`, m, TT('Class', 'C1', 'Actual'), { headers: bearer(A), json: { data: [] } });
}, oddDocs));

// ── timetables: a large document (several hundred lessons) ────────────────────────────────────────
const lessons = [];
for (let i = 0; i < 700; i++) {
    lessons.push({
        day: i % 5, dayName: ['po', 'út', 'st', 'čt', 'pá'][i % 5], hour: i % 11, subject: `Předmět ${i} – ${'ěščřžýáíé'.slice(0, (i % 9) + 1)} 😀`,
        teacher: `Učitel č. ${i % 37}`, room: `A${i % 41}`, group: i % 3 === 0 ? '1. sk' : '', theme: i % 7 === 0 ? null : `Téma "${i}" \\ / <b>`,
        change: i % 4 === 0 ? { field: 'room', oldValue: 'A1', newValue: `A${i}`, type: 'room_change' } : undefined,
        date: `2026-09-${String(1 + (i % 28)).padStart(2, '0')}`, nested: { b: i, a: [i, { z: 1, y: [2, 3] }], '10': 1, '9': 2 },
        ratio: i / 7, big: i * 1e15, small: i / 1e9, flag: i % 2 === 0, at: { $timestamp: `2026-09-01T0${i % 10}:00:00.${String(i % 1000).padStart(3, '0')}Z` },
    });
}
out.push(scenario('data-large', {}, ({ get, add }) => {
    get('large timetable', TT('Class', 'BIG', 'Actual'), { seq: 'big' });
    get('large timetable again (same bytes, same ETag)', TT('Class', 'BIG', 'Actual'), { seq: 'big' });
    get('large timetable, If-None-Match = ETag', TT('Class', 'BIG', 'Actual'), { cond: { header: 'if-none-match', from: 'etag', ref: 'large timetable' }, seq: 'big' });
    get('large timetable, gzip accepted', TT('Class', 'BIG', 'Actual'), { headers: { ...bearer(A), 'accept-encoding': 'gzip, deflate, br' } });
    add('large timetable, HEAD', 'HEAD', TT('Class', 'BIG', 'Actual'), { headers: bearer(A) });
    get('large aggregate', `${D}/aggregates/changes_Actual`);
    get('large definitions', `${D}/definitions`);
    get('large timetable, 200 reads at once', TT('Class', 'BIG', 'Actual'), { parallel: 200 });
}, {
    'timetables/Class_BIG_Actual': { data: lessons },
    'aggregates/changes_Actual': { kind: 'changes', generatedAt: '@now-100s', items: lessons.slice(0, 300), count: 300 },
    'definitions/current': {
        classes: Array.from({ length: 400 }, (_, i) => ({ id: `C${i}`, name: `${1 + (i % 4)}.${String.fromCharCode(65 + (i % 26))}`, updated: { $timestamp: '@now-3600s' } })),
        teachers: Array.from({ length: 300 }, (_, i) => ({ id: `T${i}`, name: `Učitel ${i}` })),
        rooms: Array.from({ length: 200 }, (_, i) => ({ id: `R${i}`, name: `A${i}` })),
        classGroups: { C1: ['x'] },
    },
}));

// ── aggregates ────────────────────────────────────────────────────────────────────────────────────
out.push(scenario('data-aggregates', {}, ({ add, get }) => {
    for (const id of AGGREGATES) get(id, `${D}/aggregates/${id}`);
    for (const id of AGGREGATES) get(`${id}, trailing slash`, `${D}/aggregates/${id}/`);
    for (const id of AGGREGATES) add(`${id}, HEAD`, 'HEAD', `${D}/aggregates/${id}`, { headers: bearer(A) });
    const bad = ['changes_actual', 'CHANGES_ACTUAL', 'changes_Actual%20', '%20changes_Actual', 'changes_Actual%00', 'changes_Actual.json', 'changes', 'freeRooms', 'freerooms_actual', 'freeRooms_Permanent', 'changes_Permanent', 'changes-Actual', 'changes__Actual',
        'changes_Other', 'metadata', 'lastPrefetch', 'current', 'users', 'system', 'health', 'definitions', 'timetables', 'Class_C1_Actual', '__proto__', 'constructor', 'toString', 'hasOwnProperty', 'valueOf', '__defineGetter__', 'prototype', '0', '1', 'length', 'null', 'undefined', 'true', 'NaN',
        '..', '.', '%2e%2e', '%2E', '...', 'a%2Fb', '%2F', `changes_Actual%2F..%2F..%2Fusers%2F${A}`, `..%2Fusers%2F${A}`, '..%2Fsystem%2Fhealth', 'changes_Actual%2F', '%5C', '%ZZ', '%', '%FF', '%C0%AF', '%E0%A4%A', '%C5%A1', 'changes_Actual%C2%A0', 'changes_Actual%E2%80%8B', 'changes_Actual%C2%80', 'changes%5FActual', '%63hanges_Actual', 'changes_%41ctual', 'freeRooms_%4Eext', 'changes_Actual%0A', 'changes_Actual%7F', 'changes_Actual%EF%BB%BF'];
    for (const id of bad) get(`id ${id}`, `${D}/aggregates/${id}`);
    get('raw bytes id', `${D}/aggregates/${wire('š')}`);
    get('no id', `${D}/aggregates`);
    get('no id, slash', `${D}/aggregates/`);
    get('double slash: empty id', `${D}/aggregates//`);
    get('extra segment', `${D}/aggregates/changes_Actual/extra`);
    get('extra segments: timetable-like', `${D}/aggregates/changes_Actual/Class/Actual`);
    get('upper-case AGGREGATES', `${D}/AGGREGATES/changes_Actual`);
    get('singular /aggregate/', `${D}/aggregate/changes_Actual`);
    get('query string', `${D}/aggregates/changes_Actual?id=changes_Next`);
    get('query string on an invalid id', `${D}/aggregates/changes_Next_?id=changes_Next`);
    get('matrix parameter', `${D}/aggregates/changes_Actual;x=1`);
    get('encoded dot-dot segment before', `${D}/aggregates/%2e%2e/aggregates/changes_Actual`);
    get('dot-dot segment before', `${D}/aggregates/../aggregates/changes_Actual`);
    get('dot segment', `${D}/aggregates/./changes_Actual`);
    for (const m of ['POST', 'PUT', 'DELETE']) add(`${m}`, m, `${D}/aggregates/changes_Actual`, { headers: bearer(A), json: { x: 1 } });
    add('preflight', 'OPTIONS', `${D}/aggregates/changes_Actual`, { headers: { origin: ORIGIN, 'access-control-request-method': 'GET', 'access-control-request-headers': 'authorization' } });
    add('preflight, invalid id', 'OPTIONS', `${D}/aggregates/nope`, { headers: { origin: ORIGIN, 'access-control-request-method': 'GET' } });
}, {
    // documents the route must not serve (changes_Next and freeRooms_Next are in the seed)
    'aggregates/changes_actual': { kind: 'LEAK lower-case' },
    'aggregates/changes_Other': { kind: 'LEAK other' },
    'aggregates/__proto__': { kind: 'LEAK proto' },
    'aggregates/constructor': { kind: 'LEAK constructor' },
    'aggregates/changes_Actual ': { kind: 'LEAK trailing space' },
    'users/changes_Actual': { kind: 'LEAK users' },
}));
out.push(scenario('data-aggregates-odd', {}, ({ get }) => {
    for (const id of AGGREGATES) get(id, `${D}/aggregates/${id}`);
}, {
    'aggregates/changes_Actual': {},                                                                     // an empty document
    'aggregates/changes_Next': { a: { $timestamp: '2026-01-02T03:04:05Z' }, b: [{ $timestamp: '2026-01-02T03:04:05.123456Z' }], c: { d: { e: { $timestamp: '1970-01-01T00:00:00Z' } } }, f: { $timestamp: '2026-01-02T03:04:05Z', g: 1 }, h: null, i: [], j: {}, k: '', l: 0, m: false, '10': 1, '9': 2, '': 'empty key', 'é': 1, 'Z': 2, 'z': 3, '_': 4 },
    'aggregates/freeRooms_Actual': { days: { Mon: [{ hour: 1, rooms: ['A1'] }], '3': [], '10': [] } },
    'aggregates/freeRooms_Next': { text: '\u0000\u007f\u0085\u2028\u2029</script> 😀 \\ "', long: 'x'.repeat(100000), n: [1, 1.5, 0.1, 1e21, 1e-7, -0, 9007199254740991, 123456789.123456789, 5e-324, 1.7976931348623157e308] },
}));

// ── keys that are names on Object.prototype, inside the stored documents ─────────────────────────
// (JSON.parse makes `__proto__` an own property; assigning it to a plain object sets the prototype instead)
const protoKeys = JSON.parse('{"__proto__":{"polluted":true},"constructor":{"a":1},"toString":"x","hasOwnProperty":1,"valueOf":null,"a":1}');
out.push(scenario('data-proto-keys', {}, ({ get }) => {
    get('aggregate with __proto__, constructor, toString keys', `${D}/aggregates/changes_Actual`);
    get('aggregate, key __proto__ with a primitive value', `${D}/aggregates/changes_Next`);
    get('timetable data items with __proto__ keys', TT('Class', 'P1', 'Actual'));
    get('definitions with __proto__ keys', `${D}/definitions`);
    get('last-update with a __proto__ key in the timestamp', `${D}/last-update`);
}, {
    'aggregates/changes_Actual': protoKeys,
    'aggregates/changes_Next': JSON.parse('{"__proto__":"text","b":{"__proto__":[1,2]},"c":[{"__proto__":{"x":1}}]}'),
    'timetables/Class_P1_Actual': { data: [protoKeys, [protoKeys], { nested: protoKeys }], __proto__x: 1 },
    'definitions/current': { classes: [protoKeys], teachers: [], rooms: [] },
    'metadata/lastPrefetch': { timestamp: protoKeys },
}));

// ── last-update ───────────────────────────────────────────────────────────────────────────────────
const lastUpdate = (name, doc) => out.push(scenario(`data-last-update-${name}`, {}, ({ get, add }) => {
    get('last-update', `${D}/last-update`, { seq: 'lu' });
    get('last-update, trailing slash', `${D}/last-update/`);
    get('last-update, If-None-Match = ETag', `${D}/last-update`, { cond: { header: 'if-none-match', from: 'etag', ref: 'last-update' }, seq: 'lu' });
    add('last-update, HEAD', 'HEAD', `${D}/last-update`, { headers: bearer(A) });
}, { 'metadata/lastPrefetch': doc }));
lastUpdate('store-timestamp', { at: '@now-610s', status: 'ok', timestamp: { $timestamp: '@now-610s' } });
lastUpdate('string', { timestamp: '2026-12-17T08:30:00.000Z', status: 'ok' });
lastUpdate('string-not-a-date', { timestamp: 'yesterday' });
lastUpdate('string-no-millis', { timestamp: '2026-12-17T08:30:00Z' });
lastUpdate('missing-field', { status: 'ok', at: '@now-100s' });
lastUpdate('missing-document', null);
lastUpdate('null', { timestamp: null });
lastUpdate('empty-string', { timestamp: '' });
lastUpdate('number', { timestamp: 1765960200000 });
lastUpdate('zero', { timestamp: 0 });
lastUpdate('false', { timestamp: false });
lastUpdate('true', { timestamp: true });
lastUpdate('object', { timestamp: { seconds: 1765960200, nanoseconds: 0 } });
lastUpdate('object-nested-ts', { timestamp: { when: { $timestamp: '2026-12-17T08:30:00Z' }, list: [{ $timestamp: '2026-12-17T08:30:00.5Z' }] } });
lastUpdate('array', { timestamp: [{ $timestamp: '2026-12-17T08:30:00Z' }, 'x', 1] });
lastUpdate('ts-with-extra-key', { timestamp: { $timestamp: '2026-12-17T08:30:00Z', extra: 1 } });
lastUpdate('ts-offset', { timestamp: { $timestamp: '2026-12-17T10:30:00.987+02:00' } });
lastUpdate('ts-micros', { timestamp: { $timestamp: '2026-12-17T08:30:00.123987Z' } });
lastUpdate('ts-year-1', { timestamp: { $timestamp: '0001-01-01T00:00:00Z' } });
lastUpdate('ts-year-9999', { timestamp: { $timestamp: '9999-12-31T23:59:59.999Z' } });
lastUpdate('ts-before-epoch', { timestamp: { $timestamp: '1969-12-31T23:59:59.999Z' } });
lastUpdate('other-fields-only', { at: { $timestamp: '@now-600s' }, Timestamp: 'x', TIMESTAMP: 'y', timestamps: 'z' });
lastUpdate('long-string', { timestamp: 'x'.repeat(100000) });
lastUpdate('unicode-string', { timestamp: '\u0000\u2028😀</script>' });

// ── definitions: documents ────────────────────────────────────────────────────────────────────────
const defs = (name, doc) => out.push(scenario(`data-defs-${name}`, {}, ({ get, add }) => {
    get('definitions', `${D}/definitions`, { seq: 'd' });
    get('definitions, trailing slash', `${D}/definitions/`);
    get('definitions, If-None-Match = ETag', `${D}/definitions`, { cond: { header: 'if-none-match', from: 'etag', ref: 'definitions' }, seq: 'd' });
    add('definitions, HEAD', 'HEAD', `${D}/definitions`, { headers: bearer(A) });
}, { 'definitions/current': doc }));
defs('absent', null);
defs('empty', {});
defs('only-classes', { classes: [{ id: 'C1' }] });
defs('only-rooms', { rooms: [{ id: 'R1' }] });
defs('null-fields', { classes: null, teachers: null, rooms: null });
defs('strings', { classes: 'x', teachers: 'y', rooms: 'z' });
defs('numbers', { classes: 5, teachers: 0, rooms: -1 });
defs('booleans', { classes: true, teachers: false, rooms: true });
defs('objects', { classes: { a: 1 }, teachers: {}, rooms: { 0: 'x', length: 1 } });
defs('array-like-objects', { classes: { 0: 'a', 1: 'b', length: 2 }, teachers: { length: 0 }, rooms: [] });
defs('empty-arrays', { classes: [], teachers: [], rooms: [] });
defs('arrays-of-arrays', { classes: [[]], teachers: [[], [[]]], rooms: [null, 1, 'x', true, {}, []] });
defs('falsy-items', { classes: [null, null], teachers: [0, ''], rooms: [false] });
defs('mixed', { classes: [{ id: 'C1', name: '1.A' }], teachers: 'none', rooms: null });
defs('extra-fields', { classes: [], teachers: [], rooms: [], classGroups: { C1: ['x'] }, lastUpdate: '@now-10s', secret: 'LEAK extra', version: 3, Classes: [1], ROOMS: [2], class: [3] });
defs('timestamps', {
    classes: [{ id: 'C1', changed: { $timestamp: '2026-01-02T03:04:05Z' }, history: [{ at: { $timestamp: '2026-01-02T03:04:05.5Z' } }] }],
    teachers: [{ $timestamp: '2026-02-03T04:05:06Z' }, [{ $timestamp: '2026-02-03T04:05:06.789Z' }]],
    rooms: [{ id: 'R1', x: { y: { z: { $timestamp: '2026-03-04T05:06:07+01:00' } } }, notOnly: { $timestamp: '2026-03-04T05:06:07Z', k: 1 } }],
    lastUpdate: { $timestamp: '2026-01-01T00:00:00Z' },
});
defs('key-order', { rooms: [{ b: 1, a: 2, '10': 3, '9': 4, A: 5, '': 6, 'é': 7 }], teachers: [{ z: { y: 1, x: 2 } }], classes: [{ '2': 1, '1': 2, c: 3 }] });
defs('unicode', { classes: [{ id: 'Č1', name: '1.Á 😀 \u2028 \u0000 \u007f \u0085' }], teachers: ['Nováková \\ " / <>'], rooms: ['\ufeff'] });
defs('numbers-in-lists', { classes: [1, 1.5, 0.1, 1e21, 1e-7, -0, 123456789.123456789, 9007199254740991, 5e-324, 1.7976931348623157e308], teachers: [], rooms: [] });
defs('large-lists', { classes: Array.from({ length: 2000 }, (_, i) => ({ id: `C${i}`, n: i })), teachers: [], rooms: [] });

// ── every document missing ────────────────────────────────────────────────────────────────────────
out.push(scenario('data-no-documents', {}, ({ get }) => {
    for (const r of ROUTES) get(r.replace(D, ''), r);
    for (const id of AGGREGATES) get(id, `${D}/aggregates/${id}`);
    for (const [t, i, s] of [['Class', 'C1', 'Actual'], ['Teacher', 'T1', 'Next'], ['Room', 'R1', 'Permanent']]) get(`${t}/${i}/${s}`, TT(t, i, s));
}, Object.fromEntries(['definitions/current', 'metadata/lastPrefetch', 'aggregates/changes_Actual', 'aggregates/changes_Next', 'aggregates/freeRooms_Actual', 'aggregates/freeRooms_Next',
    ...['Class_C1_Actual', 'Class_C1_Next', 'Class_C1_Permanent', 'Class_C2_Actual', 'Class_C2_Next', 'Class_C2_Permanent', 'Teacher_T1_Actual', 'Teacher_T1_Permanent', 'Room_R1_Actual', 'Room_R1_Next', 'Room_R2_Permanent'].map((k) => `timetables/${k}`)].map((k) => [k, null]))));

// ── probes: bodies, header forms, HTTP versions, order of the checks, odd ids, bursts ────────────
const B = 'anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70';        // in the seed, another user
out.push(scenario('data-probes', {}, ({ add, get, raw }) => {
    // a body on a GET: no route takes one (STORAGE.md), so a userId in it changes nothing
    for (const route of ROUTES) {
        const n = route.replace(D, '');
        get(`${n}: GET with a body userId of another user`, route, { json: { userId: B } });
        get(`${n}: GET with a malformed body userId`, route, { json: { userId: 'garbage' } });
        get(`${n}: GET with the own userId in the body`, route, { json: { userId: A } });
        get(`${n}: GET with a body userId that is a number`, route, { json: { userId: 5 } });
        raw(`${n}: GET with a body userId, no token`, route, { json: { userId: A } });
    }
    get('GET with a body userId of another user, chunked', `${D}/definitions`, { json: { userId: B }, chunked: true });
    add('HEAD with a body userId of another user', 'HEAD', `${D}/definitions`, { headers: bearer(A), json: { userId: B } });
    get('GET with a body userId and an If-None-Match *', `${D}/definitions`, { headers: { ...bearer(A), 'if-none-match': '*' }, json: { userId: B } });
    // Authorization given twice (both HTTP stacks keep the first field), other spellings and spaces
    raw('Authorization twice: valid, then garbage', `${D}/definitions`, { headers: { authorization: [`Bearer valid:${A}`, 'Bearer garbage'] } });
    raw('Authorization twice: garbage, then valid', `${D}/definitions`, { headers: { authorization: ['Bearer garbage', `Bearer valid:${A}`] } });
    raw('Authorization twice: the same valid token', `${D}/definitions`, { headers: { authorization: [`Bearer valid:${A}`, `Bearer valid:${A}`] } });
    raw('Authorization twice: empty, then valid', `${D}/definitions`, { headers: { authorization: ['', `Bearer valid:${A}`] } });
    raw('bEaReR in mixed case', `${D}/definitions`, { headers: { authorization: `bEaReR valid:${A}` } });
    raw('three spaces before and after the token', `${D}/definitions`, { headers: { authorization: `Bearer   valid:${A}   ` } });
    raw('leading spaces before Bearer', `${D}/definitions`, { headers: { authorization: `   Bearer valid:${A}` } });
    raw('tab after the token', `${D}/definitions`, { headers: { authorization: `Bearer valid:${A}\t` } });
    raw('no-break space (byte A0) after Bearer', `${D}/definitions`, { headers: { authorization: `Bearer\u00a0valid:${A}` } });
    raw('Bearer: with a colon', `${D}/definitions`, { headers: { authorization: `Bearer: valid:${A}` } });
    raw('token with a byte FF', `${D}/definitions`, { headers: { authorization: `Bearer valid:${A}\u00ff` } });
    raw('token of a user without a user document', `${D}/definitions`, { headers: bearer(FRESH) });
    raw('token 15000 characters', `${D}/definitions`, { headers: { authorization: `Bearer ${'x'.repeat(15000)}` } });
    // HTTP/1.0
    get('HTTP/1.0 with Host', `${D}/definitions`, { httpVersion: '1.0' });
    get('HTTP/1.0 without Host', `${D}/definitions`, { httpVersion: '1.0', headers: { ...bearer(A), host: undefined } });
    get('HTTP/1.0 timetable', TT('Class', 'C1', 'Actual'), { httpVersion: '1.0' });
    get('HTTP/1.0 invalid aggregate', `${D}/aggregates/nope`, { httpVersion: '1.0' });
    raw('HTTP/1.0 no token', `${D}/last-update`, { httpVersion: '1.0' });
    add('HTTP/1.0 HEAD', 'HEAD', `${D}/definitions`, { httpVersion: '1.0', headers: bearer(A) });
    add('HTTP/1.0 unknown path', 'GET', `${D}/nope`, { httpVersion: '1.0' });
    // the order of the checks: unknown path / empty segment (404 page) > undecodable parameter (400 page) > token (401) > parameters (400) > document (404)
    raw('undecodable id and an invalid type, no token', TT('Nope', '%ZZ', 'Actual'), {});
    raw('undecodable type, empty id, no token', `${D}/timetables/%ZZ//Actual`, {});
    raw('empty id, undecodable schedule, no token', `${D}/timetables/Class//%ZZ`, {});
    raw('empty type and empty id, no token', `${D}/timetables///Actual`, {});
    raw('empty schedule (trailing slash after the id), no token', `${D}/timetables/Class/C1/`, {});
    raw('undecodable id, trailing slash, no token', `${TT('Class', '%ZZ', 'Actual')}/`, {});
    get('undecodable id, trailing slash, valid token', `${TT('Class', '%ZZ', 'Actual')}/`);
    get('undecodable aggregate id, trailing slash', `${D}/aggregates/%ZZ/`);
    raw('undecodable aggregate id, garbage token', `${D}/aggregates/%E0%A4%A`, { headers: { authorization: 'Bearer garbage' } });
    raw('empty aggregate id, no token', `${D}/aggregates//`, {});
    raw('empty aggregate id, garbage token', `${D}/aggregates//`, { headers: { authorization: 'Bearer garbage' } });
    get('empty id with a query string', `${D}/timetables/Class//Actual?x=1`);
    get('empty id, encoded slash in the type', `${D}/timetables/Class%2F//Actual`);
    add('HEAD, empty id', 'HEAD', `${D}/timetables/Class//Actual`, { headers: bearer(A) });
    add('POST, empty id', 'POST', `${D}/timetables/Class//Actual`, { headers: bearer(A), json: {} });
    add('OPTIONS, empty id', 'OPTIONS', `${D}/timetables/Class//Actual`, { headers: { origin: ORIGIN, 'access-control-request-method': 'GET' } });
    get('empty id, allowed Origin', `${D}/timetables/Class//Actual`, { headers: { ...bearer(A), origin: ORIGIN } });
    for (const m of ['POST', 'PUT', 'DELETE', 'PATCH']) {
        add(`${m} with an undecodable id`, m, TT('Class', '%ZZ', 'Actual'), { headers: bearer(A), json: {} });
        add(`${m} with an undecodable aggregate id`, m, `${D}/aggregates/%ZZ`, {});
    }
    add('HEAD, undecodable aggregate id', 'HEAD', `${D}/aggregates/%ZZ`, {});
    add('OPTIONS, undecodable id', 'OPTIONS', TT('Class', '%E0%A4%A', 'Actual'), { headers: { origin: ORIGIN, 'access-control-request-method': 'GET' } });
    // ids with a trailing or leading dot or space, names of Object.prototype, separators inside the id
    for (const id of ['C1.', 'C1..', 'C1%2E', 'C1%20', '%20C1', 'C1%20%20', 'C1%09', 'C1%C2%A0', 'C1%E3%80%80', 'C1%E2%80%8B', '.C1', 'C1~', 'C1%7E',
        '__proto__', 'constructor', 'prototype', 'toString', 'hasOwnProperty', 'valueOf', '__defineGetter__', 'isPrototypeOf', '%5F%5Fproto%5F%5F', 'length', '0',
        'C1%3F', 'C1%3Fx=1', '%3F', 'C1%23', 'C1%2523', 'C1%25252F', 'C1;', ';C1', 'C1%3B', 'C1,C2', 'C1%2CC2', 'C1*', 'C1%00%00', 'C1%C2%85', 'C1%C2%9F']) {
        get(`id ${id}`, TT('Class', id, 'Actual'));
    }
    for (const [type, schedule] of [['Class;x', 'Actual'], ['Class', 'Actual;x'], ['Class%2F', 'Actual'], ['Class', '%2FActual'], ['%2FClass', 'Actual'], ['Class%3F', 'Actual'], ['Class', 'Actual%3F']]) {
        get(`type ${type}, schedule ${schedule}`, TT(type, 'C1', schedule));
    }
    // a raw "?" or "#" in the request target ends the path
    get('raw ? inside the id', `${D}/timetables/Class/C1?x/Actual`);
    get('raw # inside the id', `${D}/timetables/Class/C1#x/Actual`);
    get('raw # after the route', `${D}/definitions#x`);
    get('raw ? and # after the route', `${D}/definitions?a=1#x`);
    // the route prefix in other cases (Express matches it case-insensitively, the port does not: B2)
    get('/Api/Data/definitions', '/Api/Data/definitions');
    get('/api/data/Definitions', `${D}/Definitions`);
    get('/api/data/Last-Update', `${D}/Last-Update`);
    get('/api/data/Timetables/...', `${D}/Timetables/Class/C1/Actual`);
    get('/api/data/Aggregates/changes_Actual', `${D}/Aggregates/changes_Actual`);
    // paths longer than the 8 kB of the corpus (Node's parser stops at 16 kB of request head)
    get('id 12000 characters', TT('Class', 'a'.repeat(12000), 'Actual'));
    get('id 20000 characters', TT('Class', 'a'.repeat(20000), 'Actual'));
    get('id 70000 characters', TT('Class', 'a'.repeat(70000), 'Actual'));
    raw('token 100000 characters', `${D}/definitions`, { headers: { authorization: `Bearer ${'x'.repeat(100000)}` } });
    // If-None-Match together with If-Modified-Since: If-None-Match decides (fresh)
    get('C1: first', TT('Class', 'C1', 'Actual'), { seq: 'inm+ims' });
    const c = (n, map, extra) => get(`C1: ${n}`, TT('Class', 'C1', 'Actual'), { cond: { header: 'if-none-match', from: 'etag', ref: 'C1: first', map }, seq: 'inm+ims', headers: { ...bearer(A), ...extra } });
    c('= ETag and If-Modified-Since in the future', undefined, { 'if-modified-since': 'Wed, 01 Jan 2200 00:00:00 GMT' });
    c('= ETag and If-Modified-Since garbage', undefined, { 'if-modified-since': 'x' });
    c('wrong ETag and If-Modified-Since in the future', () => '"x"', { 'if-modified-since': 'Wed, 01 Jan 2200 00:00:00 GMT' });
    c('= ETag and If-Match', undefined, { 'if-match': '*' });
    c('= ETag, If-None-Match given twice', (v) => [v, '"x"'], {});
    c('wrong, then = ETag, as two fields', (v) => ['"x"', v], {});
    // Range, Accept-Encoding and Origin on a timetable (the corpus has them on the definitions)
    get('C1: Range bytes=0-0', TT('Class', 'C1', 'Actual'), { headers: { ...bearer(A), range: 'bytes=0-0' } });
    get('C1: Range of the end', TT('Class', 'C1', 'Actual'), { headers: { ...bearer(A), range: 'bytes=-5' } });
    get('C1: unsatisfiable Range', TT('Class', 'C1', 'Actual'), { headers: { ...bearer(A), range: 'bytes=99999-' } });
    get('C1: gzip only', TT('Class', 'C1', 'Actual'), { headers: { ...bearer(A), 'accept-encoding': 'gzip;q=1, identity;q=0' } });
    get('C1: Origin allowed', TT('Class', 'C1', 'Actual'), { headers: { ...bearer(A), origin: ORIGIN } });
    raw('C1: Origin allowed, garbage token', TT('Class', 'C1', 'Actual'), { headers: { origin: ORIGIN, authorization: 'Bearer garbage' } });
    get('400: Origin allowed', TT('Class', 'C1', 'Never'), { headers: { ...bearer(A), origin: ORIGIN } });
    get('404 page: Origin allowed', `${D}/nope`, { headers: { ...bearer(A), origin: ORIGIN } });
    get('400 page: Origin allowed', TT('Class', '%ZZ', 'Actual'), { headers: { ...bearer(A), origin: ORIGIN } });
    // bursts: the same request many times at once gives the same answer every time, on both servers
    get('200 timetable reads at once', TT('Class', 'C1', 'Actual'), { parallel: 200 });
    get('200 definitions reads at once', `${D}/definitions`, { parallel: 200 });
    get('200 aggregate reads at once', `${D}/aggregates/changes_Next`, { parallel: 200 });
    raw('200 reads without a token at once', TT('Class', 'C1', 'Actual'), { parallel: 200 });
    get('200 reads of a missing timetable at once', TT('Class', 'ZZZ', 'Actual'), { parallel: 200 });
}));

// ── reads of a user the store has never seen: nothing is created ─────────────────────────────────
out.push(scenario('data-reads-write-nothing', { DEBUG: 'true' }, ({ add, get }) => {
    add('users before', 'GET', '/api/debug/users');
    for (const r of [...ROUTES, ...AGGREGATES.map((a) => `${D}/aggregates/${a}`), TT('Class', 'ZZZ', 'Next')]) {
        get(`new user: ${r.replace(D, '')}`, r, { headers: bearer(FRESH) });
        get(`legacy id without a document: ${r.replace(D, '')}`, r, { headers: bearer(NOBODY) });
    }
    add('users after', 'GET', '/api/debug/users');
    add('pending changes after', 'GET', '/api/debug/pending-changes');
}));

module.exports = { scenarios: out };

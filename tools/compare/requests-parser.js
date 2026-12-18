'use strict';
// Requests that are not valid HTTP/1.1, or that go beyond the limits of an HTTP parser, on every kind of
// route: raw bytes outside ASCII, a raw space or control character in the request target, a request head
// over 16 kB, more than 100 header fields, HTTP/1.1 without Host, HTTP/1.0. They show what Node's parser
// (llhttp) and hyper do below both applications, so that a difference of the read API /api/data can be
// told apart from one of the parser (known.js, B9-B13). Required by requests.js, which appends the
// scenario to its list.
//
// Request paths are written as they go on the wire: `wire()` gives the bytes of the UTF-8 form, one
// character per byte, because the harness client writes the request line as latin1.

const A = 'anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f';        // in the seed
const wire = (s) => Buffer.from(s, 'utf8').toString('latin1');
const bearer = { authorization: `Bearer valid:${A}` };

const requests = [];
const add = (route, name, method, path, opts = {}) => requests.push({ route, name, method, path, ...opts });

// the same malformations on a route of each group, and on a path no route serves
const TARGETS = [
    ['groups', '/api/groups/C1', '/api/groups/'],
    ['status', '/api/status', '/api/status?x='],
    ['static', '/index.html', '/'],
    ['other', '/api/nope', '/api/nope/'],
    ['data', '/api/data/definitions', '/api/data/timetables/Class/'],
];
for (const [route, plain, prefix] of TARGETS) {
    const headers = route === 'data' ? bearer : {};
    add(route, `${plain}: as it is`, 'GET', plain, { headers });
    add(route, `${plain}: raw bytes of S caron`, 'GET', `${prefix}${wire('Š1')}${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: raw byte 80`, 'GET', `${prefix}a\u0080b${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: raw byte FF`, 'GET', `${prefix}a\u00ffb${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: raw space`, 'GET', `${prefix}a b${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: raw tab`, 'GET', `${prefix}a\tb${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: raw DEL`, 'GET', `${prefix}a\u007fb${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: raw NUL`, 'GET', `${prefix}a\u0000b${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: raw byte 01`, 'GET', `${prefix}a\u0001b${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: path of 20000 characters`, 'GET', `${prefix}${'a'.repeat(20000)}${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: path of 70000 characters`, 'GET', `${prefix}${'a'.repeat(70000)}${route === 'data' ? '/Actual' : ''}`, { headers });
    add(route, `${plain}: a header of 20000 characters`, 'GET', plain, { headers: { ...headers, 'x-pad': 'x'.repeat(20000) } });
    add(route, `${plain}: a header of 100000 characters`, 'GET', plain, { headers: { ...headers, 'x-pad': 'x'.repeat(100000) } });
    const fields = (n) => Object.fromEntries(Array.from({ length: n }, (_, i) => [`x-field-${i}`, 'v']));
    add(route, `${plain}: 90 more header fields`, 'GET', plain, { headers: { ...headers, ...fields(90) } });
    add(route, `${plain}: 120 more header fields`, 'GET', plain, { headers: { ...headers, ...fields(120) } });
    add(route, `${plain}: HTTP/1.1 without Host`, 'GET', plain, { headers: { ...headers, host: undefined } });
    add(route, `${plain}: HTTP/1.0 without Host`, 'GET', plain, { headers: { ...headers, host: undefined }, httpVersion: '1.0' });
    add(route, `${plain}: HTTP/1.0 with Host`, 'GET', plain, { headers, httpVersion: '1.0' });
}

module.exports = { scenarios: [{ name: 'parser', env: {}, patch: {}, requests }] };

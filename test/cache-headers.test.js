/**
 * HTTP cache headers of the static files on the CDN (vercel.json): long-lived
 * caching only where the address carries a content hash.
 */
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const ROOT = path.join(__dirname, '..');

test('vercel.json: cache headers match how the files are versioned', () => {
    const vercel = JSON.parse(fs.readFileSync(path.join(ROOT, 'vercel.json'), 'utf8'));
    /** Cache-Control rules whose `source` pattern matches the path. */
    const rulesFor = (p) => vercel.headers.filter((r) => new RegExp(`^${r.source}$`).test(p)
        && r.headers.some((h) => h.key === 'Cache-Control'));
    const cacheControl = (rule) => rule.headers.find((h) => h.key === 'Cache-Control').value;

    // the worker itself is always revalidated, otherwise a deploy would not reach anybody
    assert.deepEqual(rulesFor('/firebase-messaging-sw.js').map(cacheControl), ['no-cache']);

    // immutable only together with the ?v= content hash
    for (const file of ['/css/app.css', '/js/app.js']) {
        const rules = rulesFor(file);
        assert.equal(rules.length, 1, file);
        assert.match(cacheControl(rules[0]), /immutable/);
        assert.deepEqual(rules[0].has, [{ type: 'query', key: 'v' }], `${file}: immutable only for ?v=<hash>`);
    }
    // nothing without a version in its address may be immutable or cached for days
    for (const file of ['/js/app.js.map', '/manifest.webmanifest', '/icon-g-192.png', '/icon-g-512.png', '/icon-g-maskable-512.png', '/favicon.png', '/screenshots/mobil-rozvrh.png']) {
        for (const rule of rulesFor(file)) {
            const value = cacheControl(rule);
            assert.doesNotMatch(value, /immutable/, file);
            const maxAge = Number((/max-age=(\d+)/.exec(value) || [0, 0])[1]);
            assert.ok(maxAge <= 3600, `${file}: max-age ${maxAge} s is too long for an address without a version`);
        }
    }
    assert.deepEqual(rulesFor('/manifest.webmanifest').map(cacheControl), ['no-cache']);
    assert.deepEqual(rulesFor('/js/app.js.map').map(cacheControl), ['no-cache']);
    // index.html and the sprite keep the CDN default (max-age=0, must-revalidate)
    assert.deepEqual(rulesFor('/index.html'), []);
    assert.deepEqual(rulesFor('/icons.svg'), []);
});

// ---- the same rules on a self-hosted server (Express serves public/) ----------
//
// Behind a CDN or Cloudflare (which caches .js, .css, .png, .ico and .svg by
// default and keeps them as long as Cache-Control allows), an address without
// a version that is marked immutable would stay stale at the edge for a year.

const { stubFirebase, listen } = require('./helpers/fake-firestore');

/** Cache-Control vercel.json gives the path, or null for the CDN default. */
function vercelCacheControl(vercel, pathname, query) {
    for (const rule of vercel.headers) {
        if (!new RegExp(`^${rule.source}$`).test(pathname)) continue;
        if (rule.has && !rule.has.every((h) => h.type === 'query' && query.has(h.key))) continue;
        const header = rule.headers.find((h) => h.key === 'Cache-Control');
        if (header) return header.value;
    }
    return null;
}

test('Express (vlastní server): Cache-Control statických souborů jako vercel.json', async () => {
    stubFirebase();
    const { createApp } = require('../routes');
    const vercel = JSON.parse(fs.readFileSync(path.join(ROOT, 'vercel.json'), 'utf8'));
    const html = fs.readFileSync(path.join(ROOT, 'public', 'index.html'), 'utf8');
    const js = /js\/app\.js\?v=([a-f0-9]+)/.exec(html)[1];
    const css = /css\/app\.css\?v=([a-f0-9]+)/.exec(html)[1];
    const { base, close } = await listen(createApp({ staticDir: path.join(ROOT, 'public') }));
    try {
        const paths = [`/js/app.js?v=${js}`, `/css/app.css?v=${css}`, '/js/app.js', '/css/app.css', '/js/app.js.map',
            '/firebase-messaging-sw.js', '/manifest.webmanifest', '/icon-g-192.png', '/icon-g-512.png', '/icon-g-maskable-512.png', '/favicon.png',
            '/', '/index.html', '/icons.svg'];
        for (const p of paths) {
            const url = new URL(p, base);
            const r = await fetch(url);
            assert.equal(r.status, 200, p);
            const got = r.headers.get('cache-control');
            const want = vercelCacheControl(vercel, url.pathname, url.searchParams);
            if (want) {
                assert.equal(got, want, `${p}: the same as on Vercel`);
            } else {
                // the CDN default of Vercel: always revalidated
                assert.match(got || '', /max-age=0\b/, `${p}: revalidated (${got})`);
                assert.doesNotMatch(got || '', /immutable/, p);
            }
        }
    } finally {
        await close();
    }
});

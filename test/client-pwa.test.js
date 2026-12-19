/**
 * PWA manifest, icons and the static HTML shell (public/).
 */
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const zlib = require('node:zlib');

const PUBLIC = path.join(__dirname, '..', 'public');
const manifest = JSON.parse(fs.readFileSync(path.join(PUBLIC, 'manifest.webmanifest'), 'utf8'));
const html = fs.readFileSync(path.join(PUBLIC, 'index.html'), 'utf8');

/** Width, height and colour type from a PNG's IHDR chunk. */
function pngInfo(file) {
    const buf = fs.readFileSync(path.join(PUBLIC, file.replace(/^\//, '')));
    assert.equal(buf.toString('ascii', 1, 4), 'PNG', `${file} is not a PNG`);
    return { width: buf.readUInt32BE(16), height: buf.readUInt32BE(20), colorType: buf[25] };
}

/** Pixels of a non-interlaced 8-bit RGB or RGBA PNG: { width, height, channels, at(x, y) → [r, g, b] }. */
function decodePng(file) {
    const buf = fs.readFileSync(path.join(PUBLIC, file.replace(/^\//, '')));
    const width = buf.readUInt32BE(16), height = buf.readUInt32BE(20);
    assert.equal(buf[24], 8, `${file}: 8 bits per channel`);
    assert.equal(buf[28], 0, `${file}: not interlaced`);
    const channels = { 2: 3, 6: 4 }[buf[25]];
    assert.ok(channels, `${file}: RGB or RGBA`);
    const idat = [];
    for (let at = 8; at < buf.length;) {
        const len = buf.readUInt32BE(at);
        if (buf.toString('ascii', at + 4, at + 8) === 'IDAT') idat.push(buf.subarray(at + 8, at + 8 + len));
        at += 12 + len;
    }
    const raw = zlib.inflateSync(Buffer.concat(idat));
    const stride = width * channels;
    const px = Buffer.alloc(height * stride);
    for (let y = 0; y < height; y++) {
        const filter = raw[y * (stride + 1)];
        for (let i = 0; i < stride; i++) {
            const x = raw[y * (stride + 1) + 1 + i];
            const a = i >= channels ? px[y * stride + i - channels] : 0;
            const b = y ? px[(y - 1) * stride + i] : 0;
            const c = y && i >= channels ? px[(y - 1) * stride + i - channels] : 0;
            const p = a + b - c, pa = Math.abs(p - a), pb = Math.abs(p - b), pc = Math.abs(p - c);
            const pred = [0, a, b, (a + b) >> 1, pa <= pb && pa <= pc ? a : pb <= pc ? b : c][filter];
            px[y * stride + i] = (x + pred) & 255;
        }
    }
    return { width, height, channels, at: (x, y) => [...px.subarray((y * width + x) * channels, (y * width + x) * channels + 3)] };
}

// WCAG relative luminance and contrast of two sRGB colours
const lum = (c) => c.map((v) => { v /= 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; })
    .reduce((s, v, i) => s + v * [0.2126, 0.7152, 0.0722][i], 0);
const contrast = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };
const near = (a, b, tol) => a.every((v, i) => Math.abs(v - b[i]) <= tol);

// design G night sky (tokens.css --sky-1 / --sky-3) and the school logo for dark backgrounds
const SKY_TOP = [0x05, 0x0A, 0x1A];
const SKY_BOTTOM = [0x15, 0x22, 0x4B];
const LOGO = { white: [255, 255, 255], coral: [235, 93, 67], red: [255, 0, 51] };

test('install icons: opaque night sky of design G with the logo for dark backgrounds', () => {
    for (const icon of manifest.icons) {
        const img = decodePng(icon.src);
        // a transparent icon is laid on background_color (#050A1A) or a white plate by the launcher:
        // the navy first chevron of the 1.x artwork had 1.37 : 1 there
        assert.equal(img.channels, 3, `${icon.src}: truecolour PNG without an alpha channel`);
        const n = img.width - 1;
        assert.ok(near(img.at(0, 0), SKY_TOP, 6), `${icon.src}: top-left ${img.at(0, 0)} is --sky-1`);
        assert.ok(near(img.at(0, n), SKY_BOTTOM, 6), `${icon.src}: bottom-left ${img.at(0, n)} is --sky-3`);
        // every chevron is on the icon in its colour
        const seen = { white: 0, coral: 0, red: 0 };
        for (let y = 0; y < img.height; y++) for (let x = 0; x < img.width; x++) {
            const p = img.at(x, y);
            for (const [k, c] of Object.entries(LOGO)) if (near(p, c, 8)) seen[k]++;
        }
        for (const [k, count] of Object.entries(seen)) {
            assert.ok(count > img.width * img.height * 0.02, `${icon.src}: ${k} chevron (${count} px)`);
        }
    }
    // the logo colours stand out from the lightest part of the sky (WCAG 1.4.11, 3 : 1)
    for (const [k, c] of Object.entries(LOGO)) assert.ok(contrast(c, SKY_BOTTOM) >= 3, `${k} ${contrast(c, SKY_BOTTOM).toFixed(2)} : 1`);
});

test('maskable icons: the whole logo inside the safe zone (circle of 40 % radius)', () => {
    for (const icon of manifest.icons.filter(i => i.purpose === 'maskable')) {
        const img = decodePng(icon.src);
        const c = (img.width - 1) / 2, r = img.width * 0.4;
        let logo = 0, outside = 0;
        for (let y = 0; y < img.height; y++) for (let x = 0; x < img.width; x++) {
            // the sky has red ≤ 30; every chevron (and its anti-aliased edge) has much more
            if (img.at(x, y)[0] < 64) continue;
            logo++;
            if (Math.hypot(x - c, y - c) > r) outside++;
        }
        assert.ok(logo > img.width * img.height * 0.08, `${icon.src}: the logo is there (${logo} px)`);
        assert.equal(outside, 0, `${icon.src}: ${outside} logo pixels outside the safe zone`);
    }
});

test('install icons have new addresses: the old artwork stays cached under the old ones', () => {
    // Android updates the icon of an installed app when the manifest names another file;
    // the old names were cached for an hour plus a day of stale-while-revalidate
    const OLD = ['/icon-192.png', '/icon-512.png', '/icon-maskable-192.png', '/icon-maskable-512.png'];
    const srcs = [...manifest.icons, ...manifest.shortcuts.flatMap(s => s.icons)].map(i => i.src);
    for (const src of srcs) assert.ok(!OLD.includes(src), `${src} is an old address`);
    for (const src of OLD) assert.ok(!fs.existsSync(path.join(PUBLIC, src)), `${src} is no longer published`);
    // the "about" row in the settings shows the same icon
    const about = html.match(/<img class="set-app-icon" src="([^"]+)"/)[1];
    assert.ok(srcs.includes('/' + about), `settings icon ${about} is one of the install icons`);
});

test('manifest identity and installability fields', () => {
    assert.equal(manifest.id, '/');
    assert.equal(manifest.start_url, '/');
    assert.equal(manifest.scope, '/');
    assert.equal(manifest.lang, 'cs');
    assert.equal(manifest.display, 'standalone');
    assert.ok(manifest.description && manifest.description.length > 20);
    assert.match(manifest.theme_color, /^#[0-9A-Fa-f]{6}$/);
});

test('every icon exists with the declared size; maskable icons are present', () => {
    for (const icon of manifest.icons) {
        const { width, height } = pngInfo(icon.src);
        assert.equal(`${width}x${height}`, icon.sizes, icon.src);
    }
    const maskable = manifest.icons.filter(i => i.purpose === 'maskable').map(i => i.sizes);
    assert.deepEqual(maskable.sort(), ['192x192', '512x512']);
    // maskable icons must not reuse the edge-to-edge "any" artwork
    for (const i of manifest.icons.filter(x => x.purpose === 'maskable')) {
        assert.match(i.src, /maskable/);
    }
});

test('notification badge is 96x96 with an alpha channel (monochrome mask)', () => {
    const { width, height, colorType } = pngInfo('/badge-96.png');
    assert.equal(width, 96);
    assert.equal(height, 96);
    assert.ok(colorType === 6 || colorType === 4, 'PNG colour type with alpha');
});

test('apple-touch-icon is opaque (iOS fills transparency with black, the logo vanished on it)', () => {
    const href = html.match(/<link rel="apple-touch-icon" href="([^"]+)"/)[1];
    const { width, height, colorType } = pngInfo(href);
    assert.equal(`${width}x${height}`, '180x180');
    assert.equal(colorType, 2, 'truecolour PNG without an alpha channel');
});

test('screenshots exist, match their declared size and cover narrow + wide', () => {
    assert.ok(manifest.screenshots.length >= 2);
    for (const s of manifest.screenshots) {
        const { width, height } = pngInfo(s.src);
        assert.equal(`${width}x${height}`, s.sizes, s.src);
        assert.ok(s.label, `${s.src} has a label`);
        assert.ok(Math.max(width, height) / Math.min(width, height) <= 2.3, 'aspect ratio Chrome accepts');
    }
    const factors = new Set(manifest.screenshots.map(s => s.form_factor));
    assert.ok(factors.has('narrow') && factors.has('wide'));
});

test('shortcuts: my timetable, today\'s changes, free rooms', () => {
    const urls = manifest.shortcuts.map(s => s.url);
    assert.deepEqual(urls, ['/', '/?view=changes', '/?view=rooms']);
    for (const s of manifest.shortcuts) assert.ok(s.name && s.icons && s.icons.length);
});

test('index.html: zoom allowed in the browser tab, theme-color per scheme, early theme script', () => {
    assert.ok(!/user-scalable\s*=\s*no/i.test(html), 'user-scalable=no blocks zoom in the browser tab (WCAG 1.4.4) and iOS ignores it anyway');
    assert.ok(!/maximum-scale\s*=\s*1(\.0)?\b/i.test(html));
    // env(safe-area-inset-*) in the CSS is 0 without viewport-fit=cover, and the black-translucent
    // status bar of the installed app then covers the top bar
    assert.match(html, /<meta name="viewport" content="[^"]*viewport-fit=cover[^"]*">/);
    assert.match(html, /name="apple-mobile-web-app-status-bar-style" content="black-translucent"/);
    assert.match(html, /<html lang="cs">/);
    assert.match(html, /name="theme-color" media="\(prefers-color-scheme: dark\)"/);
    assert.match(html, /name="theme-color" media="\(prefers-color-scheme: light\)"/);
    assert.match(html, /prefers-color-scheme: light\)'\)\.matches/, 'first visit follows the system theme');
    assert.ok(!/id="loading"/.test(html), 'dead #loading overlay removed');
    assert.match(html, /sunrisesunset\.io/i, 'API attribution');
});

test('index.html: sheets are native dialogs with a name and labelled close buttons', () => {
    const dialogs = [...html.matchAll(/<dialog\b[^>]*>/g)].map(m => m[0]);
    // detail hodiny, hledání (návrh G), upozornění, nastavení, oblíbené, nová adresa
    assert.equal(dialogs.length, 6);
    for (const d of dialogs) {
        assert.match(d, /aria-labelledby="[^"]+"/, d);
        assert.ok(!/role="dialog"|aria-modal/.test(d), 'native modal dialogs need no role/aria-modal');
        const id = d.match(/aria-labelledby="([^"]+)"/)[1];
        assert.ok(html.includes(`id="${id}"`), `label element #${id} exists`);
    }
    assert.ok(!/<div class="bottom-sheet[ "]/.test(html), 'no div-based sheets left');
    // Design G: the close button is also a g-circle ("modal-close g-circle")
    const closeButtons = [...html.matchAll(/<button\b[^>]*class="[^"]*\bmodal-close\b[^"]*"[^>]*>/g)].map(m => m[0]);
    assert.ok(closeButtons.length >= 4);
    for (const b of closeButtons) assert.match(b, /aria-label="[^"]+"/, b);
});

test('index.html: segmented controls expose their state (aria-pressed)', () => {
    // Návrh G: typové záložky Třídy / Učitelé / Učebny nahradilo hledání;
    // zůstává Stálý / Aktuální / Příští a na počítači Den / Týden
    const sched = [...html.matchAll(/<button\b[^>]*class="schedule-type-btn[^"]*"[^>]*>/g)].map(m => m[0]);
    assert.equal(sched.length, 3);
    assert.equal(sched.filter(b => /aria-pressed="true"/.test(b)).length, 1);
    assert.equal(sched.filter(b => /aria-pressed="false"/.test(b)).length, 2);
    const layout = [...html.matchAll(/<button\b[^>]*data-layout="[^"]+"[^>]*>/g)].map(m => m[0]);
    assert.equal(layout.length, 2);
    assert.ok(layout.every(b => /aria-pressed="(true|false)"/.test(b)));
    assert.ok(!/class="type-btn/.test(html), 'type tabs are gone (search covers all kinds)');
    // Hledání: pole má jméno, výsledky jsou bez dotazu skryté, popisek rozvrhu zůstává
    assert.match(html, /<input\b[^>]*id="searchInput"[^>]*aria-label="[^"]+"/);
    assert.match(html, /id="searchResults"[^>]*\bhidden\b/, 'closed results are hidden');
    assert.match(html, /id="valueDropdownLabel"/);
});

test('pinch and double-tap zoom: on in the browser tab, off only in the installed app (touch-action on the root)', () => {
    const css = fs.readFileSync(path.join(PUBLIC, 'css', 'g', 'base.css'), 'utf8');
    // the rule sits directly inside the standalone/fullscreen media query and nowhere else
    assert.match(css, /@media \(display-mode: standalone\), \(display-mode: fullscreen\) \{\s*html \{ touch-action: pan-x pan-y; \}\s*\}/,
        'panning stays (pan-x pan-y), pinch and double-tap are off');
    // the meta viewport stays untouched: no zoom lock there (iOS ignores user-scalable=no, axe reports it)
    assert.ok(!/user-scalable|maximum-scale|minimum-scale/i.test(html.match(/<meta name="viewport"[^>]*>/)[0]));
    // no other global touch-action that would turn zoom off in the browser tab
    const all = [...css.matchAll(/touch-action:\s*[^;}]+/g)].map(m => m[0]);
    assert.deepEqual(all, ['touch-action: pan-x pan-y']);
    // elements with their own touch-action keep it (the bottom bar needs none: horizontal drag belongs to the pill)
    const shell = fs.readFileSync(path.join(PUBLIC, 'css', 'g', 'shell.css'), 'utf8');
    assert.match(shell, /\.view-nav \{[^}]*touch-action: none/);
});

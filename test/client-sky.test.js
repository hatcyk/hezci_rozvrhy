/**
 * Animované pozadí (Nastavení → Vzhled → Animované pozadí): obloha pomalu „dýchá“
 * (světlejší spodek oblohy stoupá a klesá, vlevo dole se vlní pás světla).
 *  - volba se ukládá do localStorage 'background' ('animated' / 'static'), výchozí je vypnuto;
 *  - WCAG 2.2.2 (Pozastavit, zastavit, skrýt): pohyb delší než 5 s musí jít zastavit.
 *    Animace je ve výchozím stavu vypnutá a zapíná i vypíná ji přepínač v Nastavení;
 *  - v CSS jen transform a opacity (kompozitor, bez překreslování), pomalý cyklus po krocích,
 *    jen bez omezeného pohybu, mimo kiosk, tisk a vynucené barvy, pozastavení ve skryté kartě.
 */
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const PUBLIC = path.join(__dirname, '..', 'public');
const read = (f) => fs.readFileSync(path.join(PUBLIC, f), 'utf8');
const stripComments = (s) => s.replace(/\/\*[\s\S]*?\*\//g, '');

/* ── prostředí prohlížeče pro modul sky.js ─────────────────────────────── */

const store = new Map();
let storageBlocked = false;
globalThis.localStorage = {
    getItem: (k) => { if (storageBlocked) throw new Error('blocked'); return store.has(k) ? store.get(k) : null; },
    setItem: (k, v) => { if (storageBlocked) throw new Error('blocked'); store.set(k, String(v)); },
    removeItem: (k) => store.delete(k),
};
let reduceMotion = false;
globalThis.window = { matchMedia: (q) => ({ matches: q.includes('prefers-reduced-motion: reduce') && reduceMotion, addEventListener() {} }) };
const rootAttrs = new Map();
const listeners = {};
const skyAttrs = new Set();
const skyEl = { toggleAttribute: (n, on) => (on ? skyAttrs.add(n) : skyAttrs.delete(n)), hasAttribute: (n) => skyAttrs.has(n) };
globalThis.document = {
    hidden: false,
    documentElement: {
        getAttribute: (n) => (rootAttrs.has(n) ? rootAttrs.get(n) : null),
        setAttribute: (n, v) => rootAttrs.set(n, String(v)),
        removeAttribute: (n) => rootAttrs.delete(n),
    },
    getElementById: (id) => (id === 'sky' ? skyEl : null),
    addEventListener: (t, fn) => { (listeners[t] ||= []).push(fn); },
};

test('volba: výchozí je vypnuto, zapnuté jen přesně „animated“', async () => {
    const { resolveBackground, BACKGROUND_KEY } = await import('../public/js/sky.js');
    assert.equal(BACKGROUND_KEY, 'background');
    assert.equal(resolveBackground(null), 'static');
    assert.equal(resolveBackground('animated'), 'animated');
    assert.equal(resolveBackground('static'), 'static');
    assert.equal(resolveBackground('on'), 'static');
    assert.equal(resolveBackground('<script>'), 'static');
});

test('uložená volba se při startu použije, bez uložené zůstane obloha statická', async () => {
    const { applySavedBackground } = await import('../public/js/sky.js');
    store.clear(); rootAttrs.clear();
    applySavedBackground();
    assert.equal(rootAttrs.get('data-background'), undefined, 'výchozí: žádná animace');
    store.set('background', 'animated');
    applySavedBackground();
    assert.equal(rootAttrs.get('data-background'), 'animated');
    store.set('background', 'static');
    applySavedBackground();
    assert.equal(rootAttrs.get('data-background'), undefined);
    storageBlocked = true;
    assert.doesNotThrow(() => applySavedBackground(), 'zablokované úložiště');
    storageBlocked = false;
});

test('přepnutí platí hned (atribut <html>) a uloží se; bez úložiště aspoň pro tuto návštěvu', async () => {
    const { setBackgroundAnimated, isBackgroundAnimated } = await import('../public/js/sky.js');
    store.clear(); rootAttrs.clear();
    setBackgroundAnimated(true);
    assert.equal(rootAttrs.get('data-background'), 'animated');
    assert.equal(store.get('background'), 'animated');
    assert.equal(isBackgroundAnimated(), true);
    setBackgroundAnimated(false);
    assert.equal(rootAttrs.get('data-background'), undefined);
    assert.equal(store.get('background'), 'static');
    assert.equal(isBackgroundAnimated(), false);
    storageBlocked = true;
    setBackgroundAnimated(true);
    storageBlocked = false;
    assert.equal(rootAttrs.get('data-background'), 'animated');
});

test('omezený pohyb v systému: animace nejde zapnout', async () => {
    const { motionReduced } = await import('../public/js/sky.js');
    reduceMotion = true;
    assert.equal(motionReduced(), true);
    reduceMotion = false;
    assert.equal(motionReduced(), false);
});

test('skrytá karta: vrstvy oblohy se pozastaví, po návratu pokračují (bez smyčky v JS)', async () => {
    const { initSky } = await import('../public/js/sky.js');
    initSky();
    assert.ok((listeners.visibilitychange || []).length >= 1, 'posluchač visibilitychange');
    document.hidden = true;
    listeners.visibilitychange.forEach(fn => fn());
    assert.equal(skyEl.hasAttribute('data-paused'), true);
    document.hidden = false;
    listeners.visibilitychange.forEach(fn => fn());
    assert.equal(skyEl.hasAttribute('data-paused'), false);
    const src = stripComments(read('js/sky.js'));
    assert.doesNotMatch(src, /requestAnimationFrame|setInterval|setTimeout/, 'animace běží jen v CSS');
});

/* ── HTML ───────────────────────────────────────────────────────────────── */

test('Nastavení → Vzhled: přepínač „Animované pozadí“ (role switch, výchozí vypnuto, popis)', () => {
    const html = read('index.html');
    const input = html.match(/<input[^>]*id="settingsBackground"[^>]*>/);
    assert.ok(input, 'přepínač #settingsBackground');
    assert.match(input[0], /type="checkbox"/);
    assert.match(input[0], /role="switch"/);
    assert.doesNotMatch(input[0], /\schecked/, 'výchozí stav je vypnuto (WCAG 2.2.2)');
    const desc = input[0].match(/aria-describedby="([^"]+)"/);
    assert.ok(desc && html.includes(`id="${desc[1]}"`), 'popis přepínače');
    const look = html.slice(html.indexOf('id="setLookTitle"'), html.indexOf('id="setLayoutTitle"'));
    assert.ok(look.includes('id="settingsBackground"'), 've skupině Vzhled');
    assert.match(look, /Animované pozadí/);
    assert.match(look, /icons\.svg#waves/);
    assert.match(read('icons.svg'), /<symbol id="waves"/);
});

test('vrstva oblohy je v HTML hned na začátku <body>, skrytá před čtečkou', () => {
    const html = read('index.html');
    const body = html.slice(html.indexOf('<body>') + '<body>'.length).replace(/<!--[\s\S]*?-->/g, '').trimStart();
    assert.match(body, /^<div class="g-sky" id="sky" aria-hidden="true"><\/div>/);
});

/* ── CSS ────────────────────────────────────────────────────────────────── */

const CSS_DIR = path.join(PUBLIC, 'css', 'g');
const cssFiles = fs.readdirSync(CSS_DIR).filter(f => f.endsWith('.css'));
const css = Object.fromEntries(cssFiles.map(f => [f, stripComments(fs.readFileSync(path.join(CSS_DIR, f), 'utf8'))]));

/** Bloky { … }: [{ prelude, body, at: [nadřazené @media/@layer], start }] */
function blocks(text) {
    const out = [];
    const stack = [];
    let from = 0;
    for (let i = 0; i < text.length; i++) {
        const ch = text[i];
        if (ch === '{') {
            const prelude = text.slice(from, i).split(/[;}]/).pop().trim();
            stack.push({ prelude, start: i + 1 });
            from = i + 1;
        } else if (ch === '}') {
            const b = stack.pop();
            out.push({ prelude: b.prelude, body: text.slice(b.start, i), at: stack.map(s => s.prelude), start: b.start });
            from = i + 1;
        } else if (ch === ';') from = i + 1;
    }
    return out;
}
const all = Object.entries(css).flatMap(([file, text]) => blocks(text).map(b => ({ ...b, file })));
const skyKeyframes = all.filter(b => /^@keyframes g-sky-/.test(b.prelude));
// vrstvy oblohy: .g-sky (obzor) a .g-wave (vlna, tatáž SVG jako ve statickém motivu)
const skyRules = all.filter(b => /\.(g-sky|g-wave)\b/.test(b.prelude) && !b.prelude.startsWith('@'));

test('pohyb: jen transform a opacity (kompozitor), žádné filtry ani rozostření na vrstvách oblohy', () => {
    assert.ok(skyKeyframes.length >= 2, '@keyframes g-sky-* (obzor a vlna)');
    for (const k of skyKeyframes) {
        const frames = all.filter(b => b.file === k.file && b.start > k.start && b.start < k.start + k.body.length);
        for (const f of frames) {
            for (const decl of f.body.split(';').map(d => d.trim()).filter(Boolean)) {
                const prop = decl.slice(0, decl.indexOf(':')).trim();
                assert.ok(['transform', 'opacity'].includes(prop), `${k.prelude} animuje ${prop}`);
            }
        }
    }
    for (const r of skyRules) {
        assert.doesNotMatch(r.body, /(^|[;\s])(-webkit-)?(backdrop-)?filter\s*:|mix-blend-mode|will-change\s*:\s*(?!transform|opacity)/, `${r.prelude}: filtr nebo prolínání by se počítalo každý snímek`);
    }
});

test('pohyb: jen bez omezeného pohybu, na obrazovce, bez vynucených barev; ne v kiosku', () => {
    const shown = skyRules.filter(r => /display\s*:\s*block/.test(r.body));
    assert.equal(shown.length, 1, 'vrstvu oblohy zobrazuje jediné pravidlo');
    const [rule] = shown;
    const media = rule.at.filter(a => a.startsWith('@media')).join(' and ');
    assert.match(media, /screen/, 'tisk bez pozadí');
    assert.match(media, /prefers-reduced-motion:\s*no-preference/, 'omezený pohyb: žádná animace');
    assert.match(media, /forced-colors:\s*none/, 'vynucené barvy: bez oblohy');
    assert.match(rule.prelude, /\[data-background="animated"\]/, 'jen se zapnutou volbou');
    assert.match(rule.prelude, /:not\(\[data-kiosk\]\)/, 'kiosk bez animace');
    const base = skyRules.find(r => r.prelude === '.g-sky' && /display\s*:\s*none/.test(r.body) && !r.at.some(a => a.startsWith('@media')));
    assert.ok(base, 'jinak je vrstva skrytá (display: none), obloha vypadá jako dřív');
    for (const r of skyRules.filter(r => /animation(-name)?\s*:/.test(r.body) && !/animation-play-state/.test(r.body))) {
        assert.match(r.at.filter(a => a.startsWith('@media')).join(' '), /prefers-reduced-motion:\s*no-preference/, `${r.prelude}: animace mimo no-preference`);
    }
    assert.match(css['print.css'], /\.g-sky/, 'print.css skrývá vrstvu oblohy');
});

test('pomalý cyklus (desítky sekund) po krocích, aby se sklo nepřepočítávalo každý snímek', () => {
    const anims = skyRules.filter(r => /animation\s*:[^;]*g-sky-(?!in)/.test(r.body));
    assert.ok(anims.length >= 2, 'obzor a vlna');
    for (const r of anims) {
        const decl = r.body.match(/animation\s*:([^;]+)/)[1];
        const dur = Number(decl.match(/([\d.]+)s\b/)[1]);
        assert.ok(dur >= 20, `${r.prelude}: cyklus ${dur} s`);
        assert.match(decl, /infinite/);
        assert.match(r.body, /animation-timing-function\s*:\s*steps\(\d+\)/, `${r.prelude}: kroky`);
        // aspoň 1 a nejvýš 4 změny za sekundu (úseky klíčových snímků mají stejnou délku)
        const steps = Number(r.body.match(/steps\((\d+)\)/)[1]);
        const name = decl.match(/g-sky-[a-z]+/)[0];
        const kf = skyKeyframes.find(k => k.prelude === `@keyframes ${name}`);
        const segments = all.filter(b => b.file === kf.file && b.start > kf.start && b.start < kf.start + kf.body.length)
            .reduce((n, f) => n + f.prelude.split(',').length, 0) - 1;
        const perSecond = (steps * segments) / dur;
        assert.ok(perSecond >= 1 && perSecond <= 4, `${name}: ${perSecond.toFixed(2)} změn za sekundu`);
    }
    const paused = skyRules.find(r => /\[data-paused\]/.test(r.prelude) && /animation-play-state\s*:\s*paused/.test(r.body));
    assert.ok(paused, 'skrytá karta: .g-sky[data-paused] → animation-play-state: paused');
});

test('vrstvy oblohy kreslí jen tokeny', () => {
    for (const r of skyRules) {
        assert.doesNotMatch(r.body, /#[0-9a-f]{3,8}\b|rgb\(|hsl\(/i, `${r.prelude}: barva mimo tokeny`);
    }
    assert.ok(skyRules.some(r => /var\(--sky-3\)/.test(r.body)), 'obzor používá --sky-3');
});

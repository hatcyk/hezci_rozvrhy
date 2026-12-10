/**
 * Animované pozadí (Nastavení → Vzhled → Animované pozadí): tři světelné pásy v tmavém motivu se pomalu pohybují
 * (návrh pozadi-navrh.html, test/g-bands.test.js hlídá CSS a SVG).
 *  - volba se ukládá do localStorage 'background' ('animated' / 'static'); bez uložené volby platí motiv:
 *    v tmavém je pohyb zapnutý, ve světlém se nehýbe (pásy tam stejně nejsou);
 *  - kdo výslovně vypnul ('static'), zůstane vypnutý; kdo nic nenastavil, dostane zapnuto;
 *  - WCAG 2.2.2 (Pozastavit, zastavit, skrýt): přepínač v Nastavení ho zastaví i spustí;
 *  - pohyb je jen v CSS (transform a opacity), JS jen přepne atribut <html data-background>.
 */
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const PUBLIC = path.join(__dirname, '..', 'public');
const read = (f) => fs.readFileSync(path.join(PUBLIC, f), 'utf8');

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

test('volba: uložené hodnoty jsou jen „animated“ a „static“, cokoli jiného znamená „nic nenastaveno“', async () => {
    const { resolveBackground, BACKGROUND_KEY } = await import('../public/js/sky.js');
    assert.equal(BACKGROUND_KEY, 'background');
    assert.equal(resolveBackground(null), null);
    assert.equal(resolveBackground('animated'), 'animated');
    assert.equal(resolveBackground('static'), 'static');
    assert.equal(resolveBackground('on'), null);
    assert.equal(resolveBackground('<script>'), null);
});

test('výchozí: bez uložené volby se pohybuje v tmavém motivu a v tmavém se nehýbe jen po výslovném vypnutí', async () => {
    const { isBackgroundAnimated, applySavedBackground } = await import('../public/js/sky.js');
    store.clear(); rootAttrs.clear();
    rootAttrs.set('data-theme', 'dark');
    applySavedBackground();
    assert.equal(rootAttrs.has('data-background'), false, 'nic neuloženo: atribut se nenastaví, platí motiv');
    assert.equal(isBackgroundAnimated(), true, 'tmavý motiv: zapnuto');
    rootAttrs.set('data-theme', 'light');
    assert.equal(isBackgroundAnimated(), false, 'světlý motiv bez volby: vypnuto');
    rootAttrs.set('data-theme', 'dark');
    store.set('background', 'static');
    applySavedBackground();
    assert.equal(rootAttrs.get('data-background'), 'static');
    assert.equal(isBackgroundAnimated(), false, 'kdo vypnul, zůstane vypnutý');
    store.set('background', 'animated');
    applySavedBackground();
    assert.equal(isBackgroundAnimated(), true);
    rootAttrs.set('data-theme', 'light');
    assert.equal(isBackgroundAnimated(), true, 'výslovné zapnutí platí i ve světlém (pásy tam nejsou)');
});

test('zablokované úložiště: nic nepadne, výchozí platí', async () => {
    const { applySavedBackground, isBackgroundAnimated } = await import('../public/js/sky.js');
    rootAttrs.clear(); rootAttrs.set('data-theme', 'dark');
    storageBlocked = true;
    assert.doesNotThrow(() => applySavedBackground(), 'zablokované úložiště');
    assert.equal(isBackgroundAnimated(), true);
    storageBlocked = false;
});

test('přepnutí platí hned (atribut <html>) a uloží se; bez úložiště aspoň pro tuto návštěvu', async () => {
    const { setBackgroundAnimated, isBackgroundAnimated } = await import('../public/js/sky.js');
    store.clear(); rootAttrs.clear(); rootAttrs.set('data-theme', 'dark');
    setBackgroundAnimated(false);
    assert.equal(rootAttrs.get('data-background'), 'static');
    assert.equal(store.get('background'), 'static');
    assert.equal(isBackgroundAnimated(), false);
    setBackgroundAnimated(true);
    assert.equal(rootAttrs.get('data-background'), 'animated');
    assert.equal(store.get('background'), 'animated');
    assert.equal(isBackgroundAnimated(), true);
    storageBlocked = true;
    setBackgroundAnimated(false);
    storageBlocked = false;
    assert.equal(rootAttrs.get('data-background'), 'static');
});

test('omezený pohyb v systému: animace nejde zapnout', async () => {
    const { motionReduced } = await import('../public/js/sky.js');
    reduceMotion = true;
    assert.equal(motionReduced(), true);
    reduceMotion = false;
    assert.equal(motionReduced(), false);
});

test('skrytá karta: pásy se pozastaví, po návratu pokračují (bez smyčky v JS)', async () => {
    const { initSky } = await import('../public/js/sky.js');
    initSky();
    assert.ok((listeners.visibilitychange || []).length >= 1, 'posluchač visibilitychange');
    document.hidden = true;
    listeners.visibilitychange.forEach(fn => fn());
    assert.equal(skyEl.hasAttribute('data-paused'), true);
    document.hidden = false;
    listeners.visibilitychange.forEach(fn => fn());
    assert.equal(skyEl.hasAttribute('data-paused'), false);
    const src = read('js/sky.js').replace(/\/\*[\s\S]*?\*\//g, '');
    assert.doesNotMatch(src, /requestAnimationFrame|setInterval|setTimeout/, 'animace běží jen v CSS');
});

test('otevřený panel nebo klávesnice pozastaví pásy; zavření a zavřená klávesnice je pustí', async () => {
    const { initSky } = await import('../public/js/sky.js');
    const sync = initSky();
    document.hidden = false;
    rootAttrs.delete('data-keyboard');
    sync();
    assert.equal(skyEl.hasAttribute('data-paused'), false, 'nic nepřekáží');

    listeners.sheetchange.forEach(fn => fn({ detail: { count: 1 } }));
    assert.equal(skyEl.hasAttribute('data-paused'), true, 'otevřený panel');
    listeners.sheetchange.forEach(fn => fn({ detail: { count: 2 } }));
    listeners.sheetchange.forEach(fn => fn({ detail: { count: 1 } }));
    assert.equal(skyEl.hasAttribute('data-paused'), true, 'vnořený panel: zůstává stát, dokud je otevřený aspoň jeden');
    listeners.sheetchange.forEach(fn => fn({ detail: { count: 0 } }));
    assert.equal(skyEl.hasAttribute('data-paused'), false, 'po zavření pokračuje');

    rootAttrs.set('data-keyboard', '');
    sync();
    assert.equal(skyEl.hasAttribute('data-paused'), true, 'otevřená klávesnice');
    rootAttrs.delete('data-keyboard');
    sync();
    assert.equal(skyEl.hasAttribute('data-paused'), false, 'zavřená klávesnice');
});

test('dialog otevřený mimo openBottomSheet pásy nepozastaví (po zavření by nepřišla žádná událost)', async () => {
    const { initSky } = await import('../public/js/sky.js');
    const sync = initSky();
    document.hidden = false;
    rootAttrs.delete('data-keyboard');
    document.querySelector = () => ({}); // dialog.g-sheet[open] existuje, ale sheetchange nepřišel
    try {
        sync();
        assert.equal(skyEl.hasAttribute('data-paused'), false);
    } finally { delete document.querySelector; }
});

/* ── HTML ───────────────────────────────────────────────────────────────── */

test('Nastavení → Vzhled: přepínač „Animované pozadí“ (role switch, bez pevného stavu, popis)', () => {
    const html = read('index.html');
    const input = html.match(/<input[^>]*id="settingsBackground"[^>]*>/);
    assert.ok(input, 'přepínač #settingsBackground');
    assert.match(input[0], /type="checkbox"/);
    assert.match(input[0], /role="switch"/);
    assert.doesNotMatch(input[0], /\schecked/, 'stav nastaví settings.js podle motivu a volby');
    const desc = input[0].match(/aria-describedby="([^"]+)"/);
    assert.ok(desc && html.includes(`id="${desc[1]}"`), 'popis přepínače');
    const look = html.slice(html.indexOf('id="setLookTitle"'), html.indexOf('id="setLayoutTitle"'));
    assert.ok(look.includes('id="settingsBackground"'), 've skupině Vzhled');
    assert.match(look, /Animované pozadí/);
    assert.match(look, /icons\.svg#waves/);
    assert.match(read('icons.svg'), /<symbol id="waves"/);
});

test('vrstvy pozadí jsou v HTML hned na začátku <body>: vlna, pak #sky se třemi pásy, skryté před čtečkou', () => {
    const html = read('index.html');
    const body = html.slice(html.indexOf('<body>') + '<body>'.length).replace(/<!--[\s\S]*?-->/g, '').trimStart();
    assert.match(body, /^<svg class="g-wave"[\s\S]*?<\/svg>\s*<div class="g-sky" id="sky" aria-hidden="true">/);
});

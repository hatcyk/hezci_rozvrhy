// Statická vlna tmavého motivu (návrh G): svítivý modrý oblouk vlevo dole jako na referenčním snímku
// reference-pocitac-tyden.png. Vykresluje ho body::before čistě CSS (bez obrázků a bez JS) a animované
// pozadí (.g-sky::after) kreslí PŘESNĚ TUTÉŽ vrstvu --arc-layers, jen s pohybem; přepnutí volby tedy
// nemění tvar. Světlý motiv vlnu nekreslí (barvy jsou průhledné), ani kiosk ji nemusí mít.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const DIR = path.join(__dirname, '..', 'public', 'css', 'g');
const read = (f) => fs.readFileSync(path.join(DIR, f), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
const tokens = read('tokens.css');
const base = read('base.css');

/** Obsah bloku { … } začínajícího prvním „{“ za indexem `at`. */
function blockAt(text, at) {
    const open = text.indexOf('{', at);
    let depth = 0;
    for (let i = open; i < text.length; i++) {
        if (text[i] === '{') depth++;
        else if (text[i] === '}' && --depth === 0) return text.slice(open + 1, i);
    }
    throw new Error('neuzavřený blok');
}
/** Hodnota vlastnosti v deklaracích bloku selektoru `sel` (první výskyt). */
function declIn(text, sel, prop) {
    const re = new RegExp(`(^|[}\\s,])${sel.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}\\s*\\{`, 'g');
    let m, found = null;
    while ((m = re.exec(text))) {
        const body = blockAt(text, m.index + m[0].length - 1);
        const d = body.match(new RegExp(`(?:^|;|\\s)${prop.replace(/[-]/g, '\\-')}\\s*:\\s*([^;]+)`));
        if (d) found = d[1].trim();
    }
    return found;
}

/** Hodnoty barev tokenů: větev light-dark() a náhrada bez light-dark() (noc = :root, ráno = data-theme light). */
const LIGHT_MARK = ':root:where([data-theme="light"]';
function tokenValue(name, mode, fallback) {
    if (fallback) {
        const tail = tokens.slice(tokens.indexOf('@supports not (color: light-dark'));
        const cut = tail.indexOf(LIGHT_MARK);
        const seg = mode === 'dark' ? tail.slice(0, cut) : tail.slice(cut);
        const m = [...seg.matchAll(new RegExp(`--${name}:\\s*([^;]+);`, 'g'))];
        assert.ok(m.length, `náhrada --${name} (${mode}) chybí`);
        return m[0][1].trim();
    }
    const sup = tokens.slice(tokens.indexOf('@supports (color: light-dark'), tokens.indexOf('@supports not (color: light-dark'));
    const m = sup.match(new RegExp(`--${name}:\\s*light-dark\\(([^;]+)\\);`));
    assert.ok(m, `--${name} není light-dark()`);
    const inner = m[1];
    let depth = 0, cut = -1;
    for (let i = 0; i < inner.length; i++) {
        const ch = inner[i];
        if (ch === '(') depth++; else if (ch === ')') depth--; else if (ch === ',' && depth === 0) { cut = i; break; }
    }
    return mode === 'light' ? inner.slice(0, cut).trim() : inner.slice(cut + 1).trim();
}

const RGBA = /^rgb\(\s*(\d+)\s+(\d+)\s+(\d+)\s*(?:\/\s*([\d.]+))?\s*\)$/;
const hex = (h) => [0, 2, 4].map((i) => parseInt(h.slice(i, i + 2), 16));

for (const mode of ['dark', 'light']) {
    test(`${mode}: barvy vlny jsou --arc #1161F8, --arc-core #104FC4 a hřbet --arc-crest #1B78FD (světlý motiv průhledný)`, () => {
        const arc = tokenValue('arc', mode), core = tokenValue('arc-core', mode), crest = tokenValue('arc-crest', mode);
        if (mode === 'light') {
            assert.strictEqual(arc, 'transparent');
            assert.strictEqual(core, 'transparent');
            assert.strictEqual(crest, 'transparent');
            return;
        }
        assert.match(arc, /^rgb\(17 97 248(?: \/ [\d.]+)?\)$/, arc);
        assert.match(core, /^rgb\(16 79 196(?: \/ [\d.]+)?\)$/, core);
        // světlejší hřbet (reference na (130, 973): 27, 120, 253); bez něj zelená složka vypadá o 23 níž
        assert.match(crest, /^rgb\(27 120 253(?: \/ [\d.]+)?\)$/, crest);
    });
}

test('náhrada bez light-dark(): vlna stejná jako ve větvích light-dark()', () => {
    for (const mode of ['dark', 'light']) {
        for (const name of ['arc', 'arc-core', 'arc-crest']) {
            assert.strictEqual(tokenValue(name, mode, true).replace(/\s+/g, ' '), tokenValue(name, mode).replace(/\s+/g, ' '), `--${name} ${mode}`);
        }
    }
});

test('vlna je v base.css jedna sdílená vrstva --arc-layers na body::before i .g-sky::after (stejný tvar)', () => {
    assert.ok(declIn(base, 'body::before, .g-sky::after', '--arc-layers') || /body::before,\s*\.g-sky::after\s*\{[^}]*--arc-layers:/.test(base),
        '--arc-layers se deklaruje na obou prvcích');
    assert.match(declIn(base, 'body::before', 'background-image') || '', /var\(--arc-layers\)/, 'body::before kreslí vlnu');
    assert.match(base, /\.g-sky::after\s*\{[^}]*background-image:\s*var\(--arc-layers\)/, '.g-sky::after kreslí tutéž vrstvu');
});

test('vlna začíná u levého okraje ~97 % výšky a v 250 px dohasíná (podle referenčního snímku)', () => {
    // vrstvy jsou v jednotkách --wu (1vmin na počítači, 2,16vmin na telefonu); pro měření je vracíme na vmin
    const layers = (declIn(base, 'body::before, .g-sky::after', '--arc-layers') || base)
        .replace(/calc\(([\d.]+) \* var\(--wu\)\)/g, '$1vmin')
        .replace(/calc\(100% - ([\d.]+) \* var\(--wu\)\)/g, 'calc(100% - $1vmin)');
    const pts = [...layers.matchAll(/radial-gradient\(\s*[\d.]+vmin\s+[\d.]+vmin\s+at\s+(-?[\d.]+)vmin\s+calc\(100%\s*-\s*([\d.]+)vmin\)/g)]
        .map((m) => ({ x: +m[1], y: +m[2] }));
    assert.ok(pts.length >= 30, 'pásy vlny');
    // 1 vmin = 10,1 px na 1010 px výšky: hřbet u x = 0 je 1,98 vmin od spodku (98 % výšky, reference 985 až 990 px);
    // hřbet je pás s barvou --arc-crest; tělo a podklad jsou kolem něj
    const crestEdge = layers.match(/at\s+0(?:\.0+)?vmin\s+calc\(100%\s*-\s*([\d.]+)vmin\),\s*color-mix\(in srgb, var\(--arc-crest\)/);
    assert.ok(crestEdge, 'hřbet u levého okraje (x = 0)');
    const crest = +crestEdge[1];
    assert.ok(crest >= 1.8 && crest <= 2.3, `výška hřbetu u levého okraje ${crest} vmin od spodku`);
    // dohasíná kolem 250 px (26 vmin): nic za 26,5 vmin
    assert.ok(Math.max(...pts.map((p) => p.x)) <= 26.5, 'vlna dohasíná kolem 250 px');
});

test('vlna na telefonu: stejný tvar v měřítku telefonu (--wu 2,16vmin), ne vypnutá', () => {
    // telefon: vmin je šířka (390 px), takže 1vmin by vlnu zmenšil na třetinu počítače a schoval ji pod lištu;
    // proto se jednotka pro telefon zvětší tak, aby 1 jednotka byla ~8,4 px (počítač ~10,1 px)
    assert.match(base, /@media \(max-width: 699px\)\s*\{\s*:root\s*\{\s*--wu:\s*2\.16vmin/s, 'telefon zvětší jednotku vlny');
    assert.doesNotMatch(base, /@media \(max-width: 699px\)\s*\{[^}]*--arc-layers:\s*none/s, 'telefon vlnu nevypíná');
    // vypnutá vlna nesmí jen zprůhlednit barvy: 85 gradientů by se dál kreslilo (na telefonu se to projevilo
    // jako zpoždění přechodů), proto se vypíná celý seznam
    assert.ok((base.match(/--arc-layers:\s*none/g) || []).length >= 3, 'všechna vypnutí vlny vyřadí --arc-layers');
    // omezená průhlednost (přepínač i systém)
    assert.match(base, /\:root\[data-transparency="reduced"\][^{]*body::before\s*\{[^}]*--arc:\s*transparent/s, 'přepínač omezené průhlednosti');
    assert.match(base, /prefers-reduced-transparency: reduce\)\s*\{\s*:root:not\(\[data-transparency="normal"\]\)\s+body::before\s*\{[^}]*--arc:\s*transparent/s, 'systémová omezená průhlednost');
    // animované pozadí kreslí vlnu jen ve vrstvě .g-sky, statická se vypne (jinak by se vrstvy sčítaly)
    assert.match(base, /data-background="animated"\]:not\(\[data-kiosk\]\)\s+body::before\s*\{[^}]*--arc:\s*transparent/s, 'animovaný režim vypíná statickou vlnu');
    // tisk a vynucené barvy už body::before skrývají
    assert.match(read('print.css'), /body::before[^}]*display:\s*none/);
    assert.match(base, /@media \(forced-colors: active\)\s*\{\s*body::before\s*\{\s*display:\s*none/);
});

test('pohyb vlny je jen posun a průhlednost (bez otáčení, které by měnilo tvar)', () => {
    const kf = base.slice(base.indexOf('@keyframes g-sky-wave'), base.indexOf('@keyframes g-sky-wave') + 600);
    assert.ok(!/rotate/.test(kf.slice(0, kf.indexOf('}\n') > 0 ? 500 : 500)), 'bez rotate');
});

test('vlna nad obsahem: boční panel a obsah na počítači končí nad vlnou (--wave-band); světlý motiv pás nemá', () => {
    // délka, ne barva: light-dark() uvnitř calc() neplatí, proto se pás zapíná médiem a motivem
    assert.match(tokens, /:root\s*\{[^}]*--wave-band:\s*0px;/s, '--wave-band je nulový mimo počítač');
    assert.match(tokens, /@media \(min-width: 1080px\)\s*\{\s*:root:not\(\[data-theme="light"\]\)\s*\{\s*--wave-band:\s*7vh;/, '7vh jen na počítači v tmavém motivu');
    const shell = read('shell.css');
    assert.match(shell, /\.side\s*\{[^}]*bottom:\s*calc\(16px \+ env\(safe-area-inset-bottom\) \+ var\(--wave-band\)\)/s, 'boční panel');
    assert.match(shell, /padding:\s*calc\(16px \+ env\(safe-area-inset-top\)\)[^;]*calc\(16px \+ env\(safe-area-inset-bottom\) \+ var\(--wave-band\)\) calc\(var\(--side-w\)/s, 'obsah');
});

test('animovaná vrstva: seznam velikostí a poloh má tolik položek, kolik vrstev (jinak se pásy cyklicky přeskupí)', () => {
    const all = base.match(/body::before, \.g-sky::after\s*\{\s*--arc-layers:([\s\S]*?);\s*\}/);
    const layers = (all[1].match(/radial-gradient\(/g) || []).length;
    assert.ok(layers >= 10, 'pásy vlny');
    const at = base.indexOf('.g-sky::after {\n      left:');
    assert.ok(at > 0, 'animovaná vrstva');
    const body = blockAt(base, at + '.g-sky::after'.length);
    const list = (prop) => body.match(new RegExp(`${prop}:([^;]+);`))[1].split(/,(?![^(]*\))/).length;
    // +3: vlnu v animovaném pozadí doplňují tři barevné vrstvy (--wave, --wave-crest) s velikostí auto
    assert.strictEqual(list('background-size'), layers + 3, 'velikosti');
    assert.strictEqual(list('background-position'), layers + 3, 'polohy');
});

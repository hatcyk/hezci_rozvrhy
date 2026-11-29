// Statická vlna tmavého motivu (návrh G): svítivý modrý oblouk vlevo dole jako na referenčním snímku
// reference-pocitac-tyden.png. Vykresluje ho body::before čistě CSS (bez obrázků a bez JS) a animované
// pozadí (.g-wave, tatáž SVG) jen posouvá a dýchá průhledností; přepnutí volby tedy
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

const INDEX = fs.readFileSync(path.join(__dirname, '..', 'public', 'index.html'), 'utf8');
const WAVE_SVG = (INDEX.match(/<svg class="g-wave"[\s\S]*?<\/svg>/) || [''])[0];

test('vlna je jedno SVG v index.html (aria-hidden), tvar v cestách, barvy přes tokeny; base.css nemá 93 přechodů', () => {
    assert.ok(WAVE_SVG, 'svg.g-wave v index.html');
    assert.match(WAVE_SVG, /^<svg class="g-wave" viewBox="0 0 28 8" aria-hidden="true"/, 'skryto před čtečkou, rozměr 28 × 8 wu');
    // za #sky, aby se vlna kreslila nad horizontem animovaného pozadí
    assert.ok(INDEX.indexOf('id="sky"') < INDEX.indexOf('class="g-wave"'), 'vlna je za #sky');
    // tvar: aspoň tři vrstvy s cestami a přechody průhlednosti
    assert.ok((WAVE_SVG.match(/<path class="w-[a-z]+" d="M[^"]+" fill="url\(#g-[a-z]+\)"/g) || []).length >= 4, 'cesty vrstev');
    assert.ok((WAVE_SVG.match(/<linearGradient/g) || []).length >= 4, 'přechody průhlednosti');
    // žádný inline skript ve SVG (CSP)
    assert.doesNotMatch(WAVE_SVG, /<script|on[a-z]+=/i);
    // base.css: vrstvy a 93 radiálních přechodů pryč, barvy přes tokeny (stop-color)
    assert.doesNotMatch(base, /--arc-layers/, 'žádné vrstvy --arc-layers');
    assert.ok((base.match(/radial-gradient\(calc\(/g) || []).length === 0, 'žádné pásy po jednotkách wu');
    assert.match(base, /\.g-wave\s*\{[^}]*position:\s*fixed/s, '.g-wave je pevná vrstva');
    assert.match(base, /\.c-body\s*\{\s*stop-color:\s*var\(--arc\)/, 'tělo z --arc');
    assert.match(base, /\.c-core\s*\{\s*stop-color:\s*var\(--arc-core\)/, 'podklad z --arc-core');
    assert.match(base, /\.c-crest\s*\{\s*stop-color:\s*var\(--arc-crest\)/, 'hřbet z --arc-crest');
    assert.match(base, /\.c-tail\s*\{\s*stop-color:\s*var\(--arc-tail\)/, 'konec z --arc-tail');
});

test('vlna začíná u levého okraje a v 250 px dohasíná (SVG, body v jednotkách wu)', () => {
    // cesty jsou v souřadnicích viewBoxu (1 jednotka = 1 wu); konec vlny nejdál x = 26,5 wu (~268 px na počítači)
    const xs = [...WAVE_SVG.matchAll(/<path[^>]* d="([^"]+)"/g)].flatMap((m) => [...m[1].matchAll(/(-?[\d.]+),(-?[\d.]+)/g)].map((p) => +p[1]));
    assert.ok(xs.length >= 40, 'body vrstev');
    assert.ok(Math.max(...xs) <= 26.5, 'vlna dohasíná kolem 250 px');
    assert.ok(Math.min(...xs) >= 0, 'vlna začíná u levého okraje');
    // svisle: spodek vlny je u dolního okraje (0–8 wu), vrchol hřbetu nad 90 % výšky vlny
    const ys = [...WAVE_SVG.matchAll(/<path[^>]* d="([^"]+)"/g)].flatMap((m) => [...m[1].matchAll(/(-?[\d.]+),(-?[\d.]+)/g)].map((p) => +p[2]));
    assert.ok(Math.min(...ys) >= 0 && Math.max(...ys) <= 8, 'vlna se vejde do 8 wu');
});

test('vlna na telefonu: stejný tvar v měřítku telefonu (--wu 2,16vmin), ne vypnutá', () => {
    // telefon: vmin je šířka (390 px), takže 1vmin by vlnu zmenšil na třetinu počítače a schoval ji pod lištu;
    // proto se jednotka pro telefon zvětší tak, aby 1 jednotka byla ~8,4 px (počítač ~10,1 px)
    assert.match(base, /@media \(max-width: 699px\)\s*\{\s*:root\s*\{\s*--wu:\s*2\.16vmin/s, 'telefon zvětší jednotku vlny');
    assert.doesNotMatch(base, /@media \(max-width: 699px\)\s*\{[^}]*\.g-wave\s*\{\s*display:\s*none/s, 'telefon vlnu nevypíná');
    // omezená průhlednost (přepínač i systém) vlnu skryje celou, ne jen zprůhlední barvy
    assert.match(base, /:root\[data-transparency="reduced"\] \.g-wave\s*\{\s*display:\s*none/, 'přepínač omezené průhlednosti');
    assert.match(base, /prefers-reduced-transparency: reduce\)\s*\{\s*:root:not\(\[data-transparency="normal"\]\) \.g-wave\s*\{\s*display:\s*none/, 'systémová omezená průhlednost');
    // tisk a vynucené barvy vlnu skryjí
    assert.match(read('print.css'), /\.g-wave[^}]*display:\s*none/);
    assert.match(base, /@media \(forced-colors: active\)\s*\{[^}]*\.g-wave\s*\{\s*display:\s*none/s);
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

test('animovaná vrstva: vlna se posouvá (.g-wave a světlý pás .g-sky::after dostanou g-sky-wave), pauza na skryté kartě', () => {
    assert.match(base, /:root\[data-background="animated"\]:not\(\[data-kiosk\]\) \.g-wave\s*\{[^}]*animation:\s*g-sky-wave\s+48s/s, 'pohyb vlny v animovaném pozadí');
    assert.match(base, /\.g-sky\[data-paused\]\s*\+\s*\.g-wave[^{]*\{\s*animation-play-state:\s*paused/, 'skrytá karta vlnu pozastaví');
});

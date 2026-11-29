// Statická vlna tmavého motivu (návrh G): svítivý modrý oblouk vlevo dole podle referenčního snímku
// reference-pocitac-tyden.png a návrhu vlna-navrh.svg (hladká Bézierova křivka hřbetu, čtyři vrstvy).
// Vykresluje ji jedno SVG v index.html; animované pozadí (.g-wave) tentýž tvar jen posune a dýchá průhledností.
// Barvy stopů jsou třídy na tokenech --wv-* (tokens.css, obě větve light-dark() a náhrada), v SVG žádný
// barevný literál. Světlý motiv vlnu nekreslí (tokeny jsou průhledné), omezená průhlednost a tisk ji skryjí.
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

// Barvy stopů podle návrhu vlna-navrh.svg: záře nad hřbetem (u), záře pod hřbetem (d), halo a jádro (c).
const WAVE_COLORS = {
    'wv-u1': '#0B52E0', 'wv-u2': '#0C4CCB', 'wv-u3': '#0A3A9C', 'wv-u4': '#062A80',
    'wv-d1': '#0A47B5', 'wv-d2': '#0942AB', 'wv-d3': '#05317F',
    'wv-c1': '#0A3EB8', 'wv-c2': '#0956F5', 'wv-c3': '#1180F8', 'wv-c4': '#22A8FC', 'wv-c5': '#58E3FE', 'wv-c6': '#77DFFE',
    'wv-c7': '#46B9FE', 'wv-c8': '#1A6FF0', 'wv-c9': '#0A44BA', 'wv-c10': '#06359F', 'wv-c11': '#032264',
};
const WAVE_TOKENS = Object.keys(WAVE_COLORS);

test('tmavý motiv: každý stop vlny má barvu podle návrhu (light-dark, tmavá větev); světlý motiv je průhledný', () => {
    for (const [name, hex] of Object.entries(WAVE_COLORS)) {
        assert.strictEqual(tokenValue(name, 'dark'), hex, `--${name} noc`);
        assert.strictEqual(tokenValue(name, 'light'), 'transparent', `--${name} ráno`);
    }
});

test('náhrada bez light-dark(): vlna stejná jako ve větvích light-dark() (noc i ráno)', () => {
    for (const mode of ['dark', 'light']) {
        for (const name of WAVE_TOKENS) {
            assert.strictEqual(tokenValue(name, mode, true).replace(/\s+/g, ' '), tokenValue(name, mode).replace(/\s+/g, ' '), `--${name} ${mode}`);
        }
    }
});

test('žádné zbytky staré vlny: --arc a jeho varianty, mnohoúhelníkové vrstvy a třídy c-/w- pryč', () => {
    for (const name of ['arc', 'arc-core', 'arc-crest', 'arc-tail']) {
        assert.doesNotMatch(tokens, new RegExp(`--${name}:`), `--${name} je v tokens.css`);
        assert.doesNotMatch(base, new RegExp(`var\\(--${name}\\)`), `--${name} se čte v base.css`);
    }
    assert.doesNotMatch(base, /\.c-(core|body|crest|tail|deep)\b/, 'staré třídy c-*');
    const index = fs.readFileSync(path.join(__dirname, '..', 'public', 'index.html'), 'utf8');
    assert.doesNotMatch(index, /class="w-(core|body|crest|tail|deep)"/, 'staré cesty w-*');
    assert.doesNotMatch(index, /class="c-(core|body|crest|tail|deep)"/, 'staré třídy c-* v HTML');
});

const INDEX = fs.readFileSync(path.join(__dirname, '..', 'public', 'index.html'), 'utf8');
const WAVE_SVG = (INDEX.match(/<svg class="g-wave"[\s\S]*?<\/svg>/) || [''])[0];
const WAVE_PATH = 'M0,56 C30,62 60,66 85,63 S130,48 160,33 S230,8 285,-1';

test('vlna je jedno SVG v index.html za #sky (aria-hidden), viewBox 300 × 80 px referenčního snímku', () => {
    assert.ok(WAVE_SVG, 'svg.g-wave v index.html');
    assert.match(WAVE_SVG, /^<svg class="g-wave" viewBox="0 0 300 80" preserveAspectRatio="none" aria-hidden="true" focusable="false"/, 'rozměr a skrytí před čtečkou');
    assert.ok(INDEX.indexOf('id="sky"') < INDEX.indexOf('class="g-wave"'), 'vlna je za #sky');
    assert.doesNotMatch(WAVE_SVG, /<script|\son[a-z]+=/i, 'žádný skript ve SVG (CSP)');
});

test('vlna má čtyři vrstvy stejného tvaru: záře nad hřbetem (oříznutá), záře pod hřbetem, halo, jádro', () => {
    const paths = [...WAVE_SVG.matchAll(/<path [^>]*d="([^"]+)"[^>]*stroke=/g)].map((m) => m[1]);
    assert.strictEqual(paths.length, 4, 'čtyři cesty');
    for (const d of paths) assert.strictEqual(d, WAVE_PATH, 'hřbet je hladká křivka z návrhu');
    assert.match(WAVE_SVG, /<clipPath id="wv-above">/, 'záře nad hřbetem je oříznutá');
    assert.match(WAVE_SVG, /<path d="[^"]+" transform="translate\(0,5\)" stroke="url\(#wv-down\)"/, 'záře pod hřbetem');
    assert.match(WAVE_SVG, /stroke="url\(#wv-core\)" stroke-width="10" opacity="\.7"/, 'halo');
    assert.match(WAVE_SVG, /stroke="url\(#wv-core\)" stroke-width="3"/, 'jádro');
    // starý tvar (mnohoúhelník „šmouha“ s L úseky) zůstal pryč
    assert.doesNotMatch(WAVE_SVG.replace(/<clipPath[\s\S]*?<\/clipPath>/, ''), /\sL\d/, 'žádné lomené úseky (ořez je jen tvar oblasti)');
});

test('barvy vlny jsou jen třídy na tokenech: žádný barevný literál v SVG, každá třída čte svůj token', () => {
    assert.doesNotMatch(WAVE_SVG, /#[0-9a-f]{3,8}\b|rgba?\(|hsl\(|stop-color=/i, 'barva přímo v SVG');
    const stopClasses = [...WAVE_SVG.matchAll(/<stop [^>]*class="([^"]+)"/g)].map((m) => m[1]);
    assert.strictEqual(stopClasses.length, 21, `stopy vrstev: ${stopClasses.length} (jádro 11, záře nad 5, záře pod 5)`);
    for (const cls of new Set(stopClasses)) {
        assert.ok(WAVE_TOKENS.includes(cls), `třída ${cls} nemá token`);
        assert.match(base, new RegExp(`\\.${cls}\\s*\\{\\s*stop-color:\\s*var\\(--${cls}\\)\\s*;?\\s*\\}`), `${cls} v base.css`);
    }
    // každý token vlny je použit (žádný nepoužitý)
    for (const name of WAVE_TOKENS) assert.ok(stopClasses.includes(name), `--${name} se nepoužívá`);
});

test('vlna: geometrie a průhlednost jako v návrhu (ridge na referenci, dohasíná vpravo nahoře)', () => {
    // hřbet je v bodech vlevo dole (px referenčního snímku, y od horního okraje 930) už v souřadnicích viewBoxu
    const pts = WAVE_PATH.match(/-?[\d.]+,-?[\d.]+/g).map((p) => p.split(',').map(Number));
    assert.ok(pts[0][0] === 0 && pts[0][1] === 56, 'začíná u levého okraje');
    assert.ok(pts[pts.length - 1][0] === 285, 'konec 285 px (dohasíná za 250 px)');
    // jádro a halo mají průhledný začátek a konec, záře nad hřbetem je průhledná u nejvyššího konce
    assert.match(WAVE_SVG, /wv-c1" stop-opacity="\.2"/, 'začátek jádra je slabý');
    assert.match(WAVE_SVG, /wv-c11" stop-opacity="0"/, 'konec jádra je průhledný');
    assert.match(WAVE_SVG, /wv-u4" stop-opacity="0"/, 'záře nad hřbetem dohasíná');
});

test('CSS: .g-wave je pevná vrstva vlevo dole, 29,7 × 7,92 vmin (wu = 1 vmin na počítači)', () => {
    assert.match(base, /\.g-wave\s*\{[^}]*position:\s*fixed/s, 'pevná vrstva');
    assert.match(base, /\.g-wave\s*\{[^}]*left:\s*0[^}]*bottom:\s*0/s, 'vlevo dole');
    assert.match(base, /\.g-wave\s*\{[^}]*width:\s*calc\(29\.7\s*\*\s*var\(--wu\)\)/s, 'šířka 29,7 wu');
    assert.match(base, /\.g-wave\s*\{[^}]*height:\s*calc\(7\.92\s*\*\s*var\(--wu\)\)/s, 'výška 7,92 wu');
    assert.match(base, /:root\s*\{\s*--wu:\s*1vmin;\s*\}/, 'počítač: 1 wu = 1vmin');
    // 300 × 80 px se stejným poměrem stran jako 29,7 × 7,92 vmin
    assert.ok(Math.abs(29.7 / 7.92 - 300 / 80) < 0.01, 'poměr stran shodný s viewBoxem');
    // žádné barevné literály v base.css kvůli vlně
    assert.doesNotMatch(base.slice(base.indexOf('.g-wave {'), base.indexOf('.wv-u1')), /#[0-9a-f]{3,8}\b|rgb\(/i, 'literál u vlny');
});

test('žádné staré pásy: base.css nemá vrstvy --arc-layers ani radiální pásy po jednotkách wu', () => {
    assert.doesNotMatch(base, /--arc-layers/, 'žádné vrstvy --arc-layers');
    assert.strictEqual((base.match(/radial-gradient\(calc\(/g) || []).length, 0, 'žádné pásy po jednotkách wu');
});

test('vlna na telefonu: stejný tvar v měřítku telefonu (--wu 2,16vmin), ne vypnutá', () => {
    // telefon: vmin je šířka (390 px), takže se jednotka zvětší, aby vlna nezmizela pod spodní lištou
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
    const at = base.indexOf('@keyframes g-sky-wave');
    assert.ok(at > 0, 'keyframes existuje');
    assert.ok(!/rotate|scale/.test(base.slice(at, at + 500)), 'bez rotate a scale');
});

test('vlna nad obsahem: boční panel a obsah na počítači končí nad vlnou (--wave-band); světlý motiv pás nemá', () => {
    // délka, ne barva: light-dark() uvnitř calc() neplatí, proto se pás zapíná médiem a motivem
    assert.match(tokens, /:root\s*\{[^}]*--wave-band:\s*0px;/s, '--wave-band je nulový mimo počítač');
    assert.match(tokens, /@media \(min-width: 1080px\)\s*\{\s*:root:not\(\[data-theme="light"\]\)\s*\{\s*--wave-band:\s*7vh;/, '7vh jen na počítači v tmavém motivu');
    const shell = read('shell.css');
    assert.match(shell, /\.side\s*\{[^}]*bottom:\s*calc\(16px \+ env\(safe-area-inset-bottom\) \+ var\(--wave-band\)\)/s, 'boční panel');
    assert.match(shell, /padding:\s*calc\(16px \+ env\(safe-area-inset-top\)\)[^;]*calc\(16px \+ env\(safe-area-inset-bottom\) \+ var\(--wave-band\)\) calc\(var\(--side-w\)/s, 'obsah');
});

test('animovaná vrstva: vlna se posouvá (.g-wave dostane g-sky-wave), pauza na skryté kartě', () => {
    assert.match(base, /:root\[data-background="animated"\]:not\(\[data-kiosk\]\) \.g-wave\s*\{[^}]*animation:\s*g-sky-wave\s+48s/s, 'pohyb vlny v animovaném pozadí');
    assert.match(base, /\.g-sky\[data-paused\]\s*\+\s*\.g-wave[^{]*\{\s*animation-play-state:\s*paused/, 'skrytá karta vlnu pozastaví');
});

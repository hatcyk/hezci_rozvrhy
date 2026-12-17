// Živé pozadí podle návrhu pozadi-navrh.html (kolo 5, úkol 3): tři světelné pásy r-c, r-b, r-a v <div class="g-sky">.
// Každý pás je jedno SVG s Bézierovou cestou, září a jádrem; animují se jen transform a opacity (kompozitor)
// s délkami 19, 27 a 23 s. Barvy jsou tokeny --bd-* v tokens.css, v SVG žádný barevný literál.
// Na počítači (≥ 1080 px) je r-a skrytý (roli vlny má .g-wave), na mobilu a tabletu vlnu nahrazuje r-a.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const PUBLIC = path.join(__dirname, '..', 'public');
const read = (f) => fs.readFileSync(path.join(PUBLIC, f), 'utf8');
const strip = (s) => s.replace(/\/\*[\s\S]*?\*\//g, '');
const index = read('index.html');
const base = strip(read('css/g/base.css'));
const tokens = strip(read('css/g/tokens.css'));
const print = strip(read('css/g/print.css'));

/** Úsek HTML od značky <div class="g-sky" do jejího konce (sledují se vnořené <svg>). */
/** Obsah bloku { … } začínajícího prvním „{“ za indexem `at` (vnořené závorky se počítají). */
function blockAt(text, at) {
    const open = text.indexOf('{', at);
    let depth = 0;
    for (let i = open; i < text.length; i++) {
        if (text[i] === '{') depth++;
        else if (text[i] === '}' && --depth === 0) return text.slice(open + 1, i);
    }
    throw new Error('neuzavřený blok');
}

// Návrh pásů (SVG) je zdroj pro obrázky: tools/sky/bands.html + tools/sky/bands.css → tools/sky/render.mjs → public/img.
// V index.html jsou jen tři <img> (prohlížeč je posouvá, nic nepřekresluje).
const SKY = fs.readFileSync(path.join(__dirname, '..', 'tools', 'sky', 'bands.html'), 'utf8');
const BANDS_CSS = fs.readFileSync(path.join(__dirname, '..', 'tools', 'sky', 'bands.css'), 'utf8');
const IMGS = [...index.slice(index.indexOf('<div class="g-sky"')).split('</div>')[0].matchAll(/<img class="(r-[abc])" src="([^"]+)"([^>]*)>/g)];
const SVGS = [...SKY.matchAll(/<svg class="(r-[abc])"([^>]*)>([\s\S]*?)<\/svg>/g)];

test('tři pásy v pořadí návrhu (r-c, r-b, r-a: nahoře nejdřív, r-a nakonec), každý jedno SVG s viewBoxem 1000', () => {
    assert.deepStrictEqual(SVGS.map((m) => m[1]), ['r-c', 'r-b', 'r-a'], 'pořadí vrstev');
    for (const [, , attrs] of SVGS) {
        assert.match(attrs, /viewBox="0 0 1000 1000"/);
        assert.match(attrs, /preserveAspectRatio="xMidYMid slice"/);
        assert.match(attrs, /aria-hidden="true"|focusable="false"/, 'dekorace bez čtečky');
    }
    assert.match(index, /<div class="g-sky" id="sky" aria-hidden="true">/);
});

test('index.html: tři předem vykreslené obrázky pásů ve stejném pořadí, dekorativní, soubory existují', () => {
    assert.deepStrictEqual(IMGS.map((m) => m[1]), ['r-c', 'r-b', 'r-a'], 'pořadí vrstev');
    for (const [, name, src, attrs] of IMGS) {
        assert.strictEqual(src, `img/sky-band-${name.slice(2)}.webp`);
        assert.match(attrs, /alt=""/, `${name}: dekorace bez popisku`);
        assert.ok(fs.statSync(path.join(PUBLIC, src)).size > 5000, `${src} existuje`);
    }
    assert.doesNotMatch(index.slice(index.indexOf('<div class="g-sky"')).split('</div>')[0], /<svg|filter/, 'žádné SVG s filtrem v pozadí (překreslovalo se při pohybu)');
});

test('každý pás má cestu s Bézierovou křivkou, záři (rozmazanou) a jádro', () => {
    for (const [, name, , body] of SVGS) {
        assert.match(body, /<path d="M[^"]*C[^"]*"/, `${name}: Bézierova cesta`);
        assert.match(body, /stroke-width="(90|150|14|5|4)"/, `${name}: široký pás (záře)`);
        assert.match(body, /filter="url\(#sky-b\d+\)"/, `${name}: rozostření`);
    }
    assert.strictEqual(SVGS.reduce((n, m) => n + (m[3].match(/<path /g) || []).length, 0), 7, 'sedm cest: r-c a r-b po dvou (záře, jádro), r-a po třech');
});

test('v SVG žádné barevné literály: barvy jsou třídy na tokenech --bd-*, které tokens.css definuje', () => {
    for (const [, name, , body] of SVGS) {
        assert.doesNotMatch(body, /#[0-9a-f]{3,8}\b|rgba?\(|hsl\(|stop-color=/i, `${name}: barva přímo v SVG`);
    }
    const stopClasses = new Set([...SKY.matchAll(/<stop [^>]*class="([^"]+)"/g)].map((m) => m[1]));
    assert.ok(stopClasses.size >= 8, `třídy stopů: ${[...stopClasses].join(' ')}`);
    for (const cls of stopClasses) {
        assert.match(BANDS_CSS, new RegExp(`\\.${cls}\\s*\\{\\s*stop-color:\\s*var\\(--${cls}\\)\\s*;?\\s*\\}`), `.${cls} čte --${cls}`);
        const hex = tokens.match(new RegExp(`--${cls}:\\s*(#[0-9A-Fa-f]{6});`));
        assert.ok(hex && BANDS_CSS.includes(`--${cls}:${hex[1]};`), `--${cls} v tools/sky/bands.css odpovídá tokens.css (po změně tokenu přegeneruj obrázky)`);
        assert.match(tokens, new RegExp(`--${cls}:\\s*#[0-9A-Fa-f]{6};`), `--${cls} je hex v tokens.css`);
    }
    // žádný další barevný literál v CSS pásů (base.css), jen tokeny a průhlednost
    const bandRules = [...base.matchAll(/\.g-sky[^{}]*\{[^{}]*\}/g)].map((m) => m[0]);
    assert.ok(bandRules.length >= 3, 'pravidla .g-sky');
    for (const r of bandRules) assert.doesNotMatch(r, /#[0-9a-f]{3,8}\b|rgb\(/i, `literál v ${r.slice(0, 40)}`);
});

/** Text pravidel pod @media … no-preference a forced-colors: none (oblast pohybu pásů). */
function motionMedia() {
    const at = base.indexOf('@media screen and (prefers-reduced-motion: no-preference) and (forced-colors: none)');
    assert.ok(at > 0, 'blok pohybu pásů');
    return blockAt(base, at);
}

test('animace: jen transform a opacity, délky 19 / 27 / 23 s, jen bez omezeného pohybu', () => {
    const kf = (name) => {
        const at = base.indexOf(`@keyframes ${name} {`);
        assert.ok(at > 0, `@keyframes ${name}`);
        return blockAt(base, at);
    };
    for (const [name, want] of [['g-band-a', 19], ['g-band-b', 27], ['g-band-c', 23]]) {
        const frames = kf(name);
        for (const prop of frames.match(/([a-z-]+)\s*:/g).map((p) => p.replace(/\s*:/, ''))) {
            assert.ok(['transform', 'opacity'].includes(prop), `${name} animuje ${prop}`);
        }
        const rule = base.match(new RegExp(`animation:\\s*${name}\\s+(\\d+)s\\b[^;]*infinite`));
        assert.ok(rule, `${name}: animation s ${want} s`);
        assert.strictEqual(Number(rule[1]), want, `${name}: délka cyklu`);
    }
    assert.match(base, /\.g-sky \.r-a\s*\{[^}]*animation:\s*g-band-a 19s ease-in-out infinite alternate/);
    assert.match(base, /\.g-sky \.r-b\s*\{[^}]*animation:\s*g-band-b 27s ease-in-out infinite/);
    assert.match(base, /\.g-sky \.r-c\s*\{[^}]*animation:\s*g-band-c 23s ease-in-out infinite/);
    // pohyb jen v no-preference bloku a bez kiosku, při pozastavení (skrytá karta) stojí
    const media = motionMedia();
    assert.match(media, /:not\(\[data-kiosk\]\)/, 'kiosk bez pohybu');
    assert.match(media, /:not\(\[data-background="static"\]\)/, 'volba „static“ pohyb vypne');
    assert.match(media, /\[data-paused\][^{]*img[^{]*\{\s*animation-play-state:\s*paused/, 'skrytá karta pozastaví pásy');
});

test('klidová poloha (bez pohybu) je pás na místě a s průhledností, ne ploché pozadí', () => {
    assert.match(base, /\.g-sky img\s*\{[^}]*position:\s*absolute[^}]*inset:\s*-12%/s, 'pásy přesahují o 12 % (jako v návrhu)');
    assert.match(base, /\.g-sky img\s*\{[^}]*width:\s*124%[^}]*height:\s*124%/s);
    assert.match(base, /\.g-sky img\s*\{[^}]*will-change:\s*transform,\s*opacity/s);
    assert.match(base, /\.g-sky \.r-a\s*\{[^}]*opacity:\s*\.9/s, 'klidová průhlednost r-a (průměr návrhu)');
});

test('zobrazení: pásy jsou jen v tmavém motivu, na počítači bez r-a, skryté při omezené průhlednosti, tisku a vynucených barvách', () => {
    // světlý motiv nemá pásy
    assert.match(base, /:root:not\(\[data-theme="light"\]\)\s*\.g-sky\s*\{[^}]*display:\s*block/s, 'tmavý motiv zobrazí pásy');
    assert.match(base, /\.g-sky\s*\{\s*display:\s*none;?\s*\}/, 'výchozí stav: skryté');
    // počítač: r-a je skrytý, vlnu má .g-wave
    assert.match(base, /@media \(min-width: 1080px\)\s*\{[^}]*\.g-sky \.r-a\s*\{\s*display:\s*none/s, 'r-a pryč na počítači');
    // mobil a tablet: vlna pryč, r-a ji nahrazuje
    assert.match(base, /@media \(max-width: 1079px\)\s*\{[^}]*\.g-wave\s*\{\s*display:\s*none/s, 'vlna na mobilu a tabletu pryč');
    // omezená průhlednost a tisk
    assert.match(base, /prefers-reduced-transparency: reduce\)\s*\{\s*:root:not\(\[data-transparency="normal"\]\) \.g-sky/, 'systémová omezená průhlednost');
    assert.match(base, /:root\[data-transparency="reduced"\] \.g-sky\s*\{\s*display:\s*none/, 'přepínač omezené průhlednosti');
    assert.match(print, /\.g-sky[^}]*display:\s*none/, 'tisk');
    const forced = base.slice(base.indexOf('@media (forced-colors: active)'), base.indexOf('@media (forced-colors: active)') + 400);
    assert.match(forced, /\.g-sky\s*\{\s*display:\s*none/, 'vynucené barvy');
});

test('volba: pohyb jen když není vypnutá, ve světlém motivu a v kiosku se nehýbe', () => {
    const media = motionMedia();
    assert.match(media, /:root:not\(\[data-theme="light"\]\)/, 've světlém motivu se nehýbe');
});

test('tokeny pásů: jen v tokens.css, žádné zbytky staré oblohy (--wave, --wave-crest, g-sky-horizon/wave)', () => {
    assert.doesNotMatch(tokens, /--wave(-crest)?:/, 'staré tokeny vlny světlého motivu');
    assert.doesNotMatch(base, /g-sky-(horizon|wave|in)\b/, 'staré keyframes oblohy');
    assert.doesNotMatch(base, /\.g-sky::(before|after)/, 'staré vrstvy ::before a ::after');
    assert.doesNotMatch(base, /var\(--wave(-crest)?\)/, 'čtení starých tokenů');
});

test('vlna je za pásy: .g-wave je v HTML před #sky (r-b a r-c jsou nad ní)', () => {
    const wave = index.indexOf('class="g-wave"');
    const sky = index.indexOf('<div class="g-sky"');
    assert.ok(wave > 0 && sky > 0, 'vlna i #sky existují');
    assert.ok(wave < sky, 'vlna je před #sky ve stejném stacking kontextu');
});

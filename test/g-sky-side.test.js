// Obloha za bočním panelem (návrh G, kolo 4 úkol 2, ZADANI-kolo4): na počítači (kde je boční panel) je v tmavém
// motivu eliptická záře u levého sloupce a ztmavení k mezeře u mřížky. Vrstvy jsou jeden token --sky-side-layers
// (tokens.css), který base.css skládá nad oblohu v body::before a body::after. Barvy jsou tokeny --sky-side
// a --sky-side-dark s light-dark() (náhrada bez light-dark() je v NOT bloku a hlídá to g-tokens-fallback.test.js).
// Hodnoty bodů proti referenci měří test/e2e/sky-side.spec.js; tento test hlídá strukturu.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const DIR = path.join(__dirname, '..', 'public', 'css', 'g');
const read = (f) => fs.readFileSync(path.join(DIR, f), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
const tokens = read('tokens.css');
const base = read('base.css');

const SUP = '@supports (color: light-dark(#000, #fff))';
const NOT = '@supports not (color: light-dark(#000, #fff))';

test('tokeny záře za panelem: tmavá větev light-dark() a náhrada bez něj, světlá větev průhledná', () => {
    const sup = tokens.slice(tokens.indexOf(SUP), tokens.indexOf(NOT));
    const dark = sup.match(/--sky-side:\s*light-dark\(transparent,\s*rgb\(29 77 167 \/ \.35\)\);/);
    const darkEdge = sup.match(/--sky-side-dark:\s*light-dark\(transparent,\s*rgb\(2 18 52 \/ \.8\)\);/);
    assert.ok(dark, '--sky-side: light-dark(transparent, modrá záře)');
    assert.ok(darkEdge, '--sky-side-dark: light-dark(transparent, ztmavení #021235)');
    const not = tokens.slice(tokens.indexOf(NOT));
    assert.match(not, /--sky-side:\s*rgb\(29 77 167 \/ \.35\);/, 'noc bez light-dark(): stejná záře');
    assert.match(not, /--sky-side-dark:\s*rgb\(2 18 52 \/ \.8\);/, 'noc bez light-dark(): stejné ztmavení');
    assert.match(not, /--sky-side:\s*transparent;/, 'ráno bez light-dark(): průhledná');
});

test('vrstvy záře jsou jen na počítači a ne v kiosku: výchozí none, desktopová úprava s min-width 1080', () => {
    // výchozí hodnota mimo media dotaz: none (jinak by background-image s neplatnou proměnnou spadl na initial)
    const first = tokens.slice(0, tokens.indexOf('@supports'));
    assert.match(first, /--sky-side-layers:\s*none;/, 'výchozí vrstvy: none (telefon, kiosk)');
    const m = first.match(/@media \(min-width: 1080px\)\s*\{\s*:root:not\(\[data-kiosk\]\)\s*\{\s*--sky-side-layers:\s*([^;]+);/);
    assert.ok(m, 'počítač bez kiosku nastaví --sky-side-layers');
    const layers = m[1];
    assert.match(layers, /radial-gradient\(\s*90px 440px at 258px 50%,\s*var\(--sky-side-dark\),\s*transparent\)/, 'ztmavení u mezery u mřížky (navrch)');
    assert.match(layers, /radial-gradient\(\s*115px 300px at 120px 52%,\s*var\(--sky-side\),\s*transparent\)/, 'záře za levým sloupcem (pod ní)');
});

test('base.css skládá vrstvy záře nad oblohu v body::before i body::after', () => {
    const occurrences = base.match(/var\(--sky-side-layers\),/g) || [];
    assert.ok(occurrences.length >= 2, `var(--sky-side-layers) v body::before a body::after (nalezeno ${occurrences.length})`);
    // na prvním místě seznamu pozadí (nad oblohou, pod obsahem)
    assert.match(base, /background(-image)?:\s*var\(--sky-side-layers\),\s*radial-gradient/);
});

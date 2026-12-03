// Horní lišta v tmavém motivu bez světlého obrysu (návrh G, kolo 4 úkol 3, ZADANI-kolo4): reference
// reference-pocitac-tyden.png má výplň ovládání #182A4F – #1A2B50 a tmavší hranu #010F2B, žádný světlý rámeček.
// Výplň a hrana jsou tokeny --bar-* (tokens.css), lišta je v shell.css a ráno se nemění.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const DIR = path.join(__dirname, '..', 'public', 'css', 'g');
const read = (f) => fs.readFileSync(path.join(DIR, f), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
const tokens = read('tokens.css');
const shell = read('shell.css');

const hex = (s) => [1, 3, 5].map((i) => parseInt(s.slice(i, i + 2), 16));

test('noc: výplň lišty je tokenem do ±12 od #192A4F na každé složce', () => {
    const m = tokens.match(/--bar-fill:\s*light-dark\(var\(--glass\),\s*(#[0-9A-Fa-f]{6})\)/);
    assert.ok(m, 'token --bar-fill s větví pro noc');
    const want = hex('#192A4F');
    const got = hex(m[1]);
    for (let c = 0; c < 3; c++) assert.ok(Math.abs(got[c] - want[c]) <= 12, `složka ${c}: ${m[1]} proti #192A4F`);
});

test('noc: hrana lišty je tmavá (#010F2B), ne světlý obrys', () => {
    const m = tokens.match(/--bar-rim:\s*light-dark\(var\(--rim\),\s*(#[0-9A-Fa-f]{6})\)/);
    assert.ok(m, 'token --bar-rim s větví pro noc');
    assert.strictEqual(m[1].toUpperCase(), '#010F2B');
});

test('lišta pohledu čte výplň a hranu z tokenů --bar-* (ne z průhledného skla s bílým rámečkem)', () => {
    const rule = shell.match(/\.topbar :is\(\.who, \.sh-ctl\)\s*\{([^}]*)\}/);
    assert.ok(rule, 'pravidlo pro .topbar :is(.who, .sh-ctl) v shell.css');
    assert.match(rule[1], /background:\s*var\(--bar-fill\)/);
    assert.match(rule[1], /border-color:\s*var\(--bar-rim\)/);
    assert.match(rule[1], /box-shadow:\s*inset 0 1px 0 var\(--bar-gloss\)/);
    assert.match(shell, /\.topbar :is\(\.who, \.sh-ctl\):hover\s*\{[^}]*var\(--bar-fill-hover\)/);
});

test('světlý motiv: tokeny --bar-* jsou dosavadní sklo a rámeček', () => {
    assert.match(tokens, /--bar-fill:\s*light-dark\(var\(--glass\),/);
    assert.match(tokens, /--bar-rim:\s*light-dark\(var\(--rim\),/);
    assert.match(tokens, /--bar-gloss:\s*light-dark\(var\(--hi\),/);
});

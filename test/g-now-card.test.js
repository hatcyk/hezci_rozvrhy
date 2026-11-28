// Karta „teď“ v bočním panelu (ZADANI-kolo2, úkol 3; reference-pocitac-tyden.png): tmavší modré sklo #162E5C
// vlastním tokenem --now-card (světlý motiv zůstává na --chip), číslo místnosti tučné a o třetinu menší
// než velké číslo (--fs-big 46 px → 30 px), v rem kvůli zvětšení písma v prohlížeči.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const DIR = path.join(__dirname, '..', 'public', 'css', 'g');
const read = (f) => fs.readFileSync(path.join(DIR, f), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');

/** Deklarace v prvním pravidle, jehož selektor přesně odpovídá `selector`. */
function declsOf(css, selector) {
    const esc = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const m = css.match(new RegExp(`(?:^|[\\s}])${esc}\\s*\\{([^{}]*)\\}`));
    assert.ok(m, `pravidlo ${selector} chybí`);
    return m[1];
}

test('karta „teď“ má tmavé sklo #162E5C přes token --now-card (světlý motiv na --chip)', () => {
    const tokens = read('tokens.css');
    // větev light-dark(): světlá hodnota je čip jako dřív, tmavá referenční #162E5C
    assert.match(tokens, /--now-card:\s*light-dark\(\s*rgb\(255 255 255 \/ \.14\)\s*,\s*#162E5C\s*\)/);
    // náhradní větev bez light-dark(): stejné hodnoty napevno
    assert.match(tokens, /--now-card:\s*#162E5C;/);
    assert.match(tokens, /:root:where\(\[data-theme="light"\][^)]*\)[^{]*\{[^}]*--now-card:\s*rgb\(255 255 255 \/ \.14\);/);
    assert.match(read('shell.css'), /(?:^|[\s}])\.now-card\s*\{[^{}]*background:\s*var\(--now-card\)/, 'karta nečte --now-card');
});

test('číslo místnosti na kartě „teď“: tučné (600–700) a asi o třetinu menší (30 px = 1,875 rem)', () => {
    const shell = read('shell.css');
    const d = declsOf(shell, '.now-card .now-big');
    assert.match(d, /font-size:\s*1\.875rem\b/, d);
    const weight = Number(d.match(/font-weight:\s*(\d+)/)?.[1]);
    assert.ok(weight >= 600 && weight <= 700, `font-weight ${weight}`);
});

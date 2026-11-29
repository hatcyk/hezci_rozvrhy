// Miniatura tmavého motivu v Nastavení (.set-theme-sky--dark) nese stejnou jemnou záři nahoře uprostřed
// jako obloha v aplikaci (--sky-glow, reference reference-pocitac-tyden.png). Záři kreslí společné pravidlo
// pozadí náhledů v sheets.css; světlý náhled má --sky-glow průhledný, takže se na něm nic nezmění.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const DIR = path.join(__dirname, '..', 'public', 'css', 'g');
const sheets = fs.readFileSync(path.join(DIR, 'sheets.css'), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');

test('miniatura tmavého motivu kreslí záři --sky-glow', () => {
    const m = sheets.match(/\.set-theme-sky--light,\s*\.set-theme-sky--dark,[^{]*\{([^}]*)\}/);
    assert.ok(m, 'pravidlo pozadí náhledů oblohy (light + dark) v sheets.css');
    assert.match(m[1], /var\(--sky-glow\)/, 'záře --sky-glow v pozadí náhledu tmavého motivu');
});

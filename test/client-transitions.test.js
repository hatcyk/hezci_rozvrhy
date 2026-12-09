/**
 * Přechody mezi obrazovkami nesmí zdržet kliknutí (B5): kořen se nepřelévá,
 * jen nadpis dne a nejvýš 200 ms; běžící přechod přebije nový (skipTransition);
 * nečeká se na konec animace. Kontrola zdrojů (CSS a shell.js), bez prohlížeče.
 */
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const ROOT = path.join(__dirname, '..', 'public');
const read = (f) => fs.readFileSync(path.join(ROOT, f), 'utf8');

test('kořen se nepřelévá: přechod nezdržuje obsah', () => {
    const base = read('css/g/base.css');
    assert.match(base, /::view-transition-group\(root\)[^{]*\{\s*animation:\s*none;?\s*\}/);
    assert.match(base, /::view-transition-old\(root\),\s*::view-transition-new\(root\)\s*\{\s*animation:\s*none;?\s*\}/);
});

test('nadpis dne se přelévá nejvýš 200 ms', () => {
    const shell = read('css/g/shell.css');
    const m = shell.match(/::view-transition-old\(day-title\),\s*::view-transition-new\(day-title\)\s*\{[^}]*animation-duration:\s*([^;]+);/);
    assert.ok(m, 'pravidlo pro day-title');
    assert.equal(m[1].trim(), '.2s');
});

test('shell.js: nový přechod přebije běžící a nečeká na konec animace', () => {
    const js = read('js/shell.js');
    assert.match(js, /activeTransition\.skipTransition\(\)/);
    // čeká se jen na aktualizaci obsahu, ne na vt.finished (to by blokovalo kliknutí)
    assert.match(js, /await vt\.updateCallbackDone/);
    assert.doesNotMatch(js, /await vt\.finished/);
});

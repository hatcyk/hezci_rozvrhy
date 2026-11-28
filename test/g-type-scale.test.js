// Velikost písma návrhu G v rem (WCAG 1.4.4 Změna velikosti textu): písmo v px nereaguje na
// velikost písma nastavenou v prohlížeči (Chrome, Firefox, Edge: Nastavení → Vzhled → Velikost
// písma; Android Chrome: Velikost textu), rem ano. Výchozí 16 px dává stejné rozměry jako dřív.
// Tisk má body (pt), ty jsou pro papír správně.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const DIR = path.join(__dirname, '..', 'public', 'css', 'g');
const read = (f) => fs.readFileSync(path.join(DIR, f), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');

test('tokeny velikosti písma (--fs-*) jsou v rem', () => {
    const tokens = [...read('tokens.css').matchAll(/(--fs-[\w-]+)\s*:\s*([^;]+);/g)];
    assert.ok(tokens.length >= 8, `${tokens.length} tokenů`);
    for (const [, name, value] of tokens) assert.match(value.trim(), /^\d*\.?\d+rem$/, `${name}: ${value}`);
    // stupnice beze změny při výchozích 16 px
    const px = Object.fromEntries(tokens.map(([, n, v]) => [n, Math.round(parseFloat(v) * 16 * 100) / 100]));
    assert.deepStrictEqual(
        [px['--fs-caption'], px['--fs-foot'], px['--fs-body'], px['--fs-em'], px['--fs-title3'], px['--fs-title'], px['--fs-large'], px['--fs-hero']],
        [12, 13, 15, 17, 20, 28, 34, 96]);
});

// Horní mez v px u písma, které roste jen omezeně: [soubor, deklarace, důvod]
const CAPPED = [
    ['shell.css', 'font-size: min(var(--fs-mini), 13px)', 'popisky spodní lišty na telefonu: pevná výška a čtyři záložky na šířku, jako v iOS'],
];

test('v CSS návrhu G není velikost písma v px (kromě tisku a zdůvodněných horních mezí)', () => {
    const bad = [];
    for (const [file, decl, why] of CAPPED) assert.ok(read(file).includes(decl), `${file}: mez „${why}“ už není, smaž ji`);
    for (const file of fs.readdirSync(DIR).filter((f) => f.endsWith('.css') && f !== 'print.css')) {
        const css = read(file);
        // font-size i zkratka font, a vlastní vlastnosti, ze kterých se velikost písma bere (kiosk --k)
        for (const m of css.matchAll(/(?:^|[;{\s])(font-size|font|--k)\s*:\s*([^;{}]+)/g)) {
            const decl = `${m[1]}: ${m[2].trim()}`;
            if (CAPPED.some(([f, d]) => f === file && d === decl)) continue;
            if (/\d(?:\.\d+)?px\b/.test(m[2])) bad.push(`${file}: ${decl}`);
        }
    }
    assert.deepStrictEqual(bad, []);
});

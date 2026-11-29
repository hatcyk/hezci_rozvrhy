// Paleta tmavého motivu návrhu G podle referenčního snímku (lepsi-rozvrh-podklady, reference/ZADANI.md,
// tabulka „Změřené barvy“). Počítá se z hodnot v tokens.css: tmavá větev light-dark() a průhledné vrstvy
// se skládají přes oblohu stejně jako v prohlížeči (sytost 170 % pod sklem). Světlý motiv se nemění.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const css = fs.readFileSync(path.join(__dirname, '..', 'public', 'css', 'g', 'tokens.css'), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
const weekCss = fs.readFileSync(path.join(__dirname, '..', 'public', 'css', 'g', 'rozvrh.css'), 'utf8');
const TOL = 12;

/** Hodnota tokenu {light, dark}: u light-dark() obě větve, jinak stejná hodnota pro oba motivy. */
function raw(name) {
    const m = css.match(new RegExp(`--${name}:\\s*([^;]+);`));
    assert.ok(m, `token --${name} chybí`);
    const v = m[1].trim();
    const ld = v.match(/^light-dark\((.+)\)$/);
    if (!ld) return { light: v, dark: v };
    let depth = 0;
    for (let i = 0; i < ld[1].length; i++) {
        const ch = ld[1][i];
        if (ch === '(') depth++; else if (ch === ')') depth--;
        else if (ch === ',' && depth === 0) return { light: ld[1].slice(0, i).trim(), dark: ld[1].slice(i + 1).trim() };
    }
    throw new Error(`light-dark bez dvou větví: ${v}`);
}
function parse(s) {
    if (s === 'transparent') return { c: [0, 0, 0], a: 0 };
    let m = s.match(/^#([0-9a-f]{6})$/i);
    if (m) return { c: [0, 2, 4].map(i => parseInt(m[1].slice(i, i + 2), 16)), a: 1 };
    m = s.match(/^rgb\(\s*(\d+)\s+(\d+)\s+(\d+)\s*(?:\/\s*([\d.]+))?\s*\)$/);
    if (m) return { c: [+m[1], +m[2], +m[3]], a: m[4] === undefined ? 1 : +m[4] };
    throw new Error(`neznámá barva: ${s}`);
}
const dark = (n) => parse(raw(n).dark);
const over = (fg, bg) => fg.c.map((v, i) => fg.a * v + (1 - fg.a) * bg[i]);
const sat = ([r, g, b], s = 1.7) => [
    (0.213 + 0.787 * s) * r + (0.715 - 0.715 * s) * g + (0.072 - 0.072 * s) * b,
    (0.213 - 0.213 * s) * r + (0.715 + 0.285 * s) * g + (0.072 - 0.072 * s) * b,
    (0.213 - 0.213 * s) * r + (0.715 - 0.715 * s) * g + (0.072 + 0.928 * s) * b,
].map(v => Math.max(0, Math.min(255, v)));
const hex = (c) => '#' + c.map(v => Math.round(v).toString(16).padStart(2, '0')).join('').toUpperCase();
const near = (c, ref) => {
    const want = [0, 2, 4].map(i => parseInt(ref.slice(i, i + 2), 16));
    const d = c.map((v, i) => Math.round(v) - want[i]);
    assert.ok(d.every(v => Math.abs(v) <= TOL), `měřeno ${hex(c)}, reference #${ref}, rozdíl ${d}`);
};

// obloha: okraj nahoře, střed a spodek
test('tmavý motiv: obloha okraje #02133B, střed a spodek #031A50', () => {
    near(dark('sky-1').c, '02133B');
    near(dark('sky-2').c, '031A50');
    near(dark('sky-3').c, '031A50');
});

test('tmavý motiv: boční panel je modré sklo se středem #032370 (sklo nad oblohou se sytostí 170 %)', () => {
    near(over(dark('glass'), sat(dark('sky-3').c)), '032370');
});

test('tmavý motiv: plocha mřížky týdne #0A2357 (závoj nad oblohou)', () => {
    near(over(dark('veil'), dark('sky-3').c), '0A2357');
});

test('tmavý motiv: hlavička týdne #091E48 a čáry #122856 (vlastní tokeny, aby se hlavička lišila od mřížky)', () => {
    const head = dark('wk-head');
    near(head.c, '091E48');
    near(over(dark('wk-line'), head.c), '122856');
});

test('tmavý motiv: karta hodiny je modré sklo #304C7F', () => {
    near(dark('blk').c, '304C7F');
});

test('tlumený text a bílý text na kartě hodiny zůstávají čitelné (nad 4,5 : 1)', () => {
    const lum = (c) => { const l = c.map(v => { v /= 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; }); return 0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2]; };
    const r = (a, b) => (Math.max(lum(a), lum(b)) + 0.05) / (Math.min(lum(a), lum(b)) + 0.05);
    const bg = dark('blk').c;
    assert.ok(r([255, 255, 255], bg) >= 4.5);
    assert.ok(r(over(dark('tx-2'), bg), bg) >= 4.5);
});

// světlý motiv se nesmí změnit: hodnoty nových a přepracovaných tokenů z ranní větve
test('světlý motiv: nové tokeny zachovávají dřívější vzhled (průhledná hlavička, stejné čáry)', () => {
    assert.strictEqual(raw('wk-head').light, 'transparent');
    assert.strictEqual(raw('wk-line').light, 'rgb(255 255 255 / .16)');
    assert.strictEqual(raw('veil').light, 'rgb(0 55 200 / .38)');
    assert.strictEqual(raw('blk').light, '#44669A');
    assert.strictEqual(raw('sky-1').light, '#14407D');
});

test('týden: hlavička a čáry čtou nové tokeny (ne --hair ani --veil)', () => {
    const head = weekCss.match(/\.wg-head\s*\{[^}]*\}/);
    assert.ok(head && /background:\s*var\(--wk-head\)/.test(head[0]), '.wg-head bez var(--wk-head)');
    assert.ok(head && /border-bottom:\s*1px solid var\(--wk-line\)/.test(head[0]), '.wg-head bez čáry var(--wk-line)');
    const dh = weekCss.match(/\.wg-dh\s*\{[^}]*\}/);
    assert.ok(dh && /border-left:\s*1px solid var\(--wk-line\)/.test(dh[0]), '.wg-dh bez var(--wk-line)');
});

// mobil: štítek skupiny ve Změnách (1.A, 2.B …) je tmavé sklo ovládání, ne bílý závoj (šedavá plocha na modré kartě)
test('tmavý motiv: štítek skupiny ve Změnách čte token ovládání (#15274B), ne bílý závoj --chip', () => {
    const viewsCss = fs.readFileSync(path.join(__dirname, '..', 'public', 'css', 'g', 'views.css'), 'utf8');
    const group = viewsCss.match(/\.chg-group\s*\{[^}]*\}/);
    assert.ok(group && /background:\s*var\(--ctl\)/.test(group[0]), '.chg-group bez var(--ctl)');
    near(dark('ctl').c, '15274B');
});

// okraj plochy týdne (kolo 3, úkol 5): referenční snímek #193A76 (x=263 při y=600) místo šedobílého --rim;
// světlý motiv zůstává na --rim (stejný vzhled jako dřív)
test('tmavý motiv: okraj plochy týdne #193A76 (reference), světlý motiv zůstává --rim', () => {
    near(dark('wk-rim').c, '193A76');
    assert.strictEqual(raw('wk-rim').light, 'var(--rim)');
});

test('týden: plocha mřížky (.wg) čte okraj z tokenu --wk-rim, ne z --rim', () => {
    const wg = weekCss.match(/\n\s*\.wg\s*\{[^}]*\}/);
    assert.ok(wg && /border-color:\s*var\(--wk-rim\)/.test(wg[0]), '.wg bez border-color: var(--wk-rim)');
});

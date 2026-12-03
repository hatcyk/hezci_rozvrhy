// Zrušená (odpadlá) hodina v tmavém motivu návrhu G: vyplněná fialová plocha #56466E (reference,
// reference/ZADANI.md) místo průhledné karty s červeným obrysem. Přeškrtnutí, ikona a červený štítek
// „odpadá“ zůstávají; štítek musí mít na fialové kontrast ≥ 4,5 : 1 (upravuje se odstín štítku, ne plocha).
// Světlý motiv se nemění: plocha je průhledná a obrys zůstává.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const css = fs.readFileSync(path.join(__dirname, '..', 'public', 'css', 'g', 'tokens.css'), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
const layoutCss = fs.readFileSync(path.join(__dirname, '..', 'public', 'css', 'g', 'rozvrh.css'), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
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
const lum = (c) => {
    const l = c.map((v) => { v /= 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; });
    return 0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2];
};
const ratio = (a, b) => (Math.max(lum(a), lum(b)) + 0.05) / (Math.min(lum(a), lum(b)) + 0.05);
const hex = (c) => '#' + c.map(v => Math.round(v).toString(16).padStart(2, '0')).join('').toUpperCase();
const near = (c, ref) => {
    const want = [0, 2, 4].map(i => parseInt(ref.slice(i, i + 2), 16));
    const d = c.map((v, i) => Math.round(v) - want[i]);
    assert.ok(d.every(v => Math.abs(v) <= TOL), `měřeno ${hex(c)}, reference #${ref}, rozdíl ${d}`);
};

test('tmavý motiv: plocha zrušené hodiny je vyplněná fialová #56466E (reference)', () => {
    near(dark('blk-off').c, '56466E');
    assert.strictEqual(dark('blk-off').a, 1, 'plocha je plná, ne průhledná');
});

test('světlý motiv: zrušená hodina zůstává průhledná s obrysem', () => {
    assert.strictEqual(raw('blk-off').light, 'transparent');
    assert.strictEqual(raw('off-line').light, 'var(--cancel-line)');
});

test('tmavý motiv: obrys zrušené hodiny se ruší, plochu nahrazuje fialová', () => {
    assert.strictEqual(dark('off-line').a, 0, 'obrys na tmavé ploše být nemá');
});

test('tmavý motiv: štítek „odpadá“ na zrušené hodině má kontrast ≥ 4,5 : 1 (ikona i text)', () => {
    const bg = dark('blk-off').c;
    const label = dark('cancel-off').c;
    const r = ratio(label, bg);
    assert.ok(r >= 4.5, `štítek ${hex(label)} na ${hex(bg)}: ${r.toFixed(2)} : 1`);
    assert.ok(ratio([255, 255, 255], bg) >= 4.5, 'bílý text na fialové');
    assert.ok(ratio(over(dark('tx-2'), bg), bg) >= 4.5, 'tlumený text na fialové');
    assert.ok(ratio(over(dark('hover'), bg), bg) > 1, 'najetí myší se na fialové vidí');
});

test('světlý motiv: štítek zrušené hodiny je jako dřív (#FFA394)', () => {
    assert.strictEqual(raw('cancel-off').light, '#FFA394');
});

test('tmavý motiv: plocha zrušené hodiny je svislý přechod #675882 nahoře → #42385F dole (reference)', () => {
    const fill = raw('blk-off-fill').dark;
    assert.strictEqual(fill, 'linear-gradient(180deg, var(--blk-off-top), var(--blk-off-bottom))', `přechod není svislý z tokenů: ${fill}`);
    const top = dark('blk-off-top').c, bottom = dark('blk-off-bottom').c;
    near(top, '675882');
    near(bottom, '42385F');
    // střed přechodu zůstává u plné plochy #56466E (světlý i tmavý konec jsou jen odchylka kolem ní)
    near(top.map((v, i) => (v + bottom[i]) / 2), '56466E');
});

test('tmavý motiv: odznak učebny na zrušené hodině je #74597E (reference), bílé písmo ≥ 4,5 : 1', () => {
    near(dark('room-tag-off').c, '74597E');
    assert.ok(ratio([255, 255, 255], dark('room-tag-off').c) >= 4.5, 'bílé písmo na odznaku');
});

test('tmavý motiv: bílý text ≥ 4,5 : 1 v nejsvětlejším místě přechodu zrušené hodiny', () => {
    const stops = [dark('blk-off-top').c, dark('blk-off-bottom').c];
    const lightest = stops.reduce((a, b) => (lum(a) > lum(b) ? a : b));
    assert.ok(ratio([255, 255, 255], lightest) >= 4.5, `bílý text na ${hex(lightest)}`);
});

test('týden, den, přehled, seznam a karty čtou tokeny zrušené hodiny (ne napevno průhlednou plochu)', () => {
    const ev = layoutCss.match(/\.ev\.is-cancelled\s*\{[^}]*\}/);
    assert.ok(ev && /background:\s*var\(--blk-off-fill\)/.test(ev[0]), '.ev.is-cancelled bez var(--blk-off-fill)');
    assert.ok(ev && /var\(--off-line\)/.test(ev[0]), '.ev.is-cancelled bez var(--off-line)');
    const card = layoutCss.match(/\.card-main\.is-cancelled,\s*\.card-half\.is-cancelled\s*\{[^}]*\}/);
    assert.ok(card && /background:\s*var\(--blk-off-fill\)/.test(card[0]), 'karta bez var(--blk-off-fill)');
    const ov = layoutCss.match(/\.ov-h\.is-cancelled\s*\{[^}]*\}/);
    assert.ok(ov && /background:\s*var\(--blk-off-fill\)/.test(ov[0]), 'přehled bez var(--blk-off-fill)');
    const ls = layoutCss.match(/\.ls-row\.is-cancelled\s*\{[^}]*\}/);
    assert.ok(ls && /background:\s*var\(--blk-off-fill\)/.test(ls[0]), 'seznam bez var(--blk-off-fill)');
    const oc = layoutCss.match(/\.chg-row--removed\s*>\s*\*\s*\{[^}]*\}/);
    assert.ok(oc && /background:\s*var\(--blk-off-fill\)/.test(oc[0]), 'tabulka změn (Jen změny) bez var(--blk-off-fill)');
});

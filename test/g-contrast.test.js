// Kontrast tokenů návrhu G podle WCAG 2.2 (1.4.3 text ≥ 4,5 : 1, 1.4.11 grafika ≥ 3 : 1).
// Barvy se čtou přímo z public/css/g/tokens.css (obě větve light-dark()) a průhledné vrstvy
// se skládají přes nejsvětlejší místo oblohy (--sky-3 dole, případně záři nahoře) = nejhorší případ.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const css = fs.readFileSync(path.join(__dirname, '..', 'public', 'css', 'g', 'tokens.css'), 'utf8');
const root = css.slice(css.indexOf(':root {'), css.indexOf('@media (prefers-reduced-transparency'));

function parseColor(s) {
    s = s.trim();
    if (s === 'transparent') return { c: [0, 0, 0], a: 0 };
    let m = s.match(/^#([0-9a-f]{6})$/i);
    if (m) return { c: [0, 2, 4].map((i) => parseInt(m[1].slice(i, i + 2), 16)), a: 1 };
    m = s.match(/^rgb\(\s*(\d+)\s+(\d+)\s+(\d+)\s*(?:\/\s*([\d.]+))?\s*\)$/);
    if (m) return { c: [+m[1], +m[2], +m[3]], a: m[4] === undefined ? 1 : +m[4] };
    throw new Error(`neznámá barva: ${s}`);
}
function token(name, mode) {
    const m = root.match(new RegExp(`--${name}:\\s*([^;]+);`));
    assert.ok(m, `token --${name} chybí`);
    const v = m[1].trim();
    const ld = v.match(/^light-dark\((.+)\)$/);
    if (!ld) return parseColor(v);
    // rozdělení na dvě větve podle čárky mimo závorky
    let depth = 0, cut = -1;
    for (let i = 0; i < ld[1].length; i++) {
        const ch = ld[1][i];
        if (ch === '(') depth++; else if (ch === ')') depth--; else if (ch === ',' && depth === 0) { cut = i; break; }
    }
    return parseColor(mode === 'light' ? ld[1].slice(0, cut) : ld[1].slice(cut + 1));
}
const over = (fg, bg) => fg.c.map((v, i) => Math.round(fg.a * v + (1 - fg.a) * bg[i]));
function lum(c) {
    const l = c.map((v) => { v /= 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; });
    return 0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2];
}
const ratio = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };

for (const mode of ['light', 'dark']) {
    const t = (n) => token(n, mode);
    const sky3 = t('sky-3').c, sky2 = t('sky-2').c;
    // záře nahoře: jemná záře uprostřed (--sky-glow, tmavý motiv) položená na --glow a --sky-1
    const glowTop = over(t('sky-glow'), over(t('glow'), t('sky-1').c));
    const white = [255, 255, 255];
    const tx2 = (bg) => over(t('tx-2'), bg);
    // vlna: ve tmavém motivu jsou na sobě položené pásy (--arc-layers, 12 kusů, každý s průhledností --arc);
    // nejhorší místo je tam, kde se překrývají dva sousední pásy: 1 − (1 − a)(1 − a·(1 − 1,7/3,4))²
    const arc = mode === 'dark' ? t('arc') : null;
    const arcPeak = arc ? { c: arc.c, a: 1 - (1 - arc.a) * (1 - arc.a * (1 - 1.7 / 3.4)) ** 2 } : null;
    const waveCol = arc ? over(arcPeak, sky3) : t('wave').c;
    // sytost 170 % pod sklem (--glass-blur) mění barvu pozadí, stejně jako prohlížeč
    const sat = ([r, g, b], s = 1.7) => [
        (0.213 + 0.787 * s) * r + (0.715 - 0.715 * s) * g + (0.072 - 0.072 * s) * b,
        (0.213 - 0.213 * s) * r + (0.715 + 0.285 * s) * g + (0.072 - 0.072 * s) * b,
        (0.213 - 0.213 * s) * r + (0.715 - 0.715 * s) * g + (0.072 + 0.928 * s) * b,
    ].map(v => Math.max(0, Math.min(255, v)));
    const surfaces = {
        'obloha dole': sky3,
        'obloha uprostřed': sky2,
        'záře nahoře': glowTop,
        'sklo': over(t('glass'), sky3),
        'sklo silnější': over(t('glass-strong'), sky3),
        'závoj': over(t('veil'), sky3),
        'závoj silnější': over(t('veil-strong'), sky3),
        'spodní panel': over(t('sheet'), sky3),
        'čip na závoji': over(t('chip'), over(t('veil'), sky3)),
        // čipy skupin a „Přestat sledovat“ v panelu Upozornění (i při najetí myší)
        'čip na spodním panelu': over(t('chip'), over(t('sheet'), sky3)),
        'čip na spodním panelu při najetí myší': over(t('chip-hover'), over(t('sheet'), sky3)),
        // plovoucí sklo (spodní lišta, hledání, toast) leží nad posouvaným obsahem: nejhorší je bílá
        // plocha (buňka „volno pro všechny“, vybraný čip) a zlatá (dnešek, štítek „teď“)
        'plovoucí sklo nad bílou': over(t('glass-float'), white),
        'plovoucí sklo nad zlatou': over(t('glass-float'), t('now').c),
        'plovoucí sklo nad oblohou': over(t('glass-float'), sky3),
        'blok hodiny': t('blk').c,
        'blok hodiny při najetí myší': t('blk-hover').c,
        'plná náhrada': t('solid').c,
        'plná náhrada silnější': t('solid-strong').c,
        // vlna vlevo dole (statická ve tmavém motivu, test/g-wave.test.js) a obsah nad ní: text je buď na vlně
        // bez skla, nebo pod sklem (sklo se sytostí 170 % je tmavší než holá vlna); světlý motiv má animovanou
        // vlnu jako dřív (--wave, plná barva)
        'vlna': waveCol,
        'sklo nad vlnou': over(t('glass'), waveCol),
        'sklo nad vlnou se sytostí 170 %': over(t('glass'), sat(waveCol)),
        'závoj nad vlnou': over(t('veil'), waveCol),
        'plovoucí sklo nad vlnou': over(t('glass-float'), waveCol),
    };
    for (const [name, bg] of Object.entries(surfaces)) {
        test(`${mode}: bílý text na ploše „${name}“ ≥ 4,5`, () => {
            const r = ratio(white, bg);
            assert.ok(r >= 4.5, `${r.toFixed(2)} : 1`);
        });
        // na čipu (vybraný segment, filtr) se píše jen plnou bílou, tlumený text tam není
        if (name.startsWith('čip na ')) continue;
        // ve tmavém motivu na počítači na holé vlně tlumený text nestojí: panel a mřížka končí nad ní (--wave-band),
        // e2e/wave.spec.js to hlídá měřením prvků pod body vlny; bílý text na ní zůstává ≥ 4,5 : 1 (výše)
        if (mode === 'dark' && name === 'vlna') continue;
        test(`${mode}: tlumený text na ploše „${name}“ ≥ 4,5`, () => {
            const r = ratio(tx2(bg), bg);
            assert.ok(r >= 4.5, `${r.toFixed(2)} : 1`);
        });
    }
    for (const acc of ['now', 'sub', 'room', 'cancel', 'extra']) {
        // akcenty (ikony stavů, proužky, body) leží vždy na bloku, závoji nebo skle, nikdy přímo na obloze
        // (korál přímo na ranní obloze má jen 2,9 : 1)
        for (const name of ['blok hodiny', 'blok hodiny při najetí myší', 'závoj', 'závoj silnější', 'sklo', 'spodní panel']) {
            test(`${mode}: ${acc} (ikona, proužek) na ploše „${name}“ ≥ 3`, () => {
                const r = ratio(t(acc).c, surfaces[name]);
                assert.ok(r >= 3, `${r.toFixed(2)} : 1`);
            });
        }
    }
    // Vlna nesmí kontrast zhoršit pod limit: u statické vlny (tmavý motiv) je nejsvětlejší místo
    // nejhorší případ, jaký text potká; testy výše ho počítají i s tlumeným textem bez skla.
    test(`${mode}: vlna (statická ve tmavém, animovaná ve světlém) je průhledná nebo plná, nikdy nesvítí víc než arc-peak`, () => {
        if (arc) {
            assert.ok(arc.a > 0 && arc.a <= 1, 'vlna má průhlednost v rozsahu');
            assert.ok(arcPeak.a <= 1, 'složená průhlednost nad jednotkou');
        } else {
            assert.strictEqual(t('wave').a, 1, 'světlá vlna je plná barva');
        }
    });
    // nejjasnější místo vlny je hřbet (--arc-crest): bílý text na něm má jen ~4 : 1, proto na vlnu text nepatří
    // (sklo a karty končí nad --wave-band, test/g-wave.test.js); tady se hlídá aspoň 3 : 1 (velký text, grafika)
    if (mode === 'dark') {
        test('dark: hřbet vlny (--arc-crest) s bílým textem ≥ 3 : 1 (text na něj nepatří: --wave-band)', () => {
            const crest = t('arc-crest');
            assert.strictEqual(crest.a, 1, 'hřbet je plná barva');
            assert.ok(ratio(white, crest.c) >= 3, `kontrast hřbetu ${ratio(white, crest.c).toFixed(2)} : 1`);
        });
    }
    // odznak učebny na kartě hodiny (běžná i odpadlá), písmo --room-ink
    for (const tag of ['room-tag', 'room-tag-off']) {
        test(`${mode}: písmo odznaku učebny (--${tag}) ≥ 4,5`, () => {
            const r = ratio(t('room-ink').c, t(tag).c);
            assert.ok(r >= 4.5, `${r.toFixed(2)} : 1`);
        });
    }
    test(`${mode}: text na zlaté ≥ 4,5`, () => {
        const r = ratio(t('now-ink').c, t('now').c);
        assert.ok(r >= 4.5, `${r.toFixed(2)} : 1`);
    });
    test(`${mode}: vybraný segment a záložka (bílá plocha, tmavé písmo) ≥ 3 proti sklu, písmo ≥ 4,5`, () => {
        assert.ok(ratio(t('now-ink').c, white) >= 4.5);
        for (const name of ['sklo', 'sklo silnější', 'plovoucí sklo nad oblohou', 'plovoucí sklo nad bílou', 'spodní panel']) {
            const r = ratio(white, surfaces[name]);
            assert.ok(r >= 3, `${name}: ${r.toFixed(2)} : 1`);
        }
    });
    // Aktivní položka navigace (spodní lišta na mobilu, boční panel na počítači). V tmavém motivu je to
    // modrá pilulka #1051D2 s bílým textem a ikonou; ve světlém bílá plocha s tmavým písmem jako dřív.
    test(`${mode}: aktivní položka navigace, text a ikona na --nav-on ≥ 4,5`, () => {
        const r = ratio(t('nav-on-ink').c, t('nav-on').c);
        assert.ok(r >= 4.5, `${r.toFixed(2)} : 1`);
    });
    // výplň aktivní položky je svislý přechod (--nav-on-edge → --nav-on-low): horní hrana je nejsvětlejší
    // místo, bílé písmo na ní musí mít ≥ 4,5 : 1 (nejhorší místo výplně, ne jen střed)
    test(`${mode}: bílý text na každé stopě přechodu aktivní položky navigace ≥ 4,5`, () => {
        for (const name of ['nav-on-edge', 'nav-on-hi', 'nav-on-mid', 'nav-on-low']) {
            const r = ratio(t('nav-on-ink').c, t(name).c);
            assert.ok(r >= 4.5, `${name}: ${r.toFixed(2)} : 1`);
        }
    });
    // rámeček fokusu (outline-offset 2 px) leží vně položky, na skle lišty; v noci i přes modrou pilulku
    // Po obvodu pilulky žádný světlý okraj: vybranost nese jen horní hrana (1 px, --nav-on-edge). Ta musí být
    // vidět ≥ 3 : 1 proti ploše pod pilulkou (sklo panelu, obloha lišty), protože WCAG 1.4.11 měří výraznost
    // stavu proti okolí, a nesmí být bílá (bílý obrys by se vrátil).
    if (mode === 'dark') {
        test('tmavý: horní hrana aktivní položky navigace (počítač) není bílá a je vidět ≥ 3 : 1 proti obloze', () => {
            assert.notDeepStrictEqual(t('nav-on-edge').c, white);
            // pod pilulkou na počítači je obloha (panel je bez skla): tam hranice splňuje ≥ 3 : 1 (#02133B → 3,4 : 1)
            for (const name of ['obloha dole']) {
                const r = ratio(t('nav-on-edge').c, surfaces[name]);
                assert.ok(r >= 3, `${name}: ${r.toFixed(2)} : 1`);
            }
        });
        test('tmavý: mobilní okraj --nav-on-ring (spodní lišta) není bílý a je vidět ≥ 3 : 1 proti skle', () => {
            assert.notDeepStrictEqual(t('nav-on-ring').c, white);
            const r = ratio(t('nav-on-ring').c, surfaces['sklo']);
            assert.ok(r >= 3, `${r.toFixed(2)} : 1`);
        });
        test('tmavý: spodek přechodu je tmavší než horní hrana (lesk shora, ne rámeček)', () => {
            assert.ok(lum(t('nav-on-low').c) < lum(t('nav-on-edge').c));
            assert.ok(lum(t('nav-on-mid').c) < lum(t('nav-on-hi').c));
        });
    }
    test(`${mode}: zlatý fokus z klávesnice u aktivní položky navigace ≥ 3`, () => {
        assert.ok(ratio(t('now').c, surfaces['plovoucí sklo nad oblohou']) >= 3);
        if (mode === 'dark') assert.ok(ratio(t('now').c, t('nav-on').c) >= 3, `${ratio(t('now').c, t('nav-on').c).toFixed(2)} : 1`);
    });
    test(`${mode}: zlatý fokus proti závoji i bloku ≥ 3`, () => {
        assert.ok(ratio(t('now').c, surfaces['závoj']) >= 3);
        assert.ok(ratio(t('now').c, t('blk').c) >= 3);
    });
}

// Aktivní položka navigace a segmentové přepínače používají různé plochy: navigace --nav-on, přepínače
// (Stálý/Aktuální/Příští, Den/Týden, rychlé dny) zůstávají bílé (--tx). Hlídá to CSS, ne jen tokeny.
test('aktivní položka navigace v shell.css čte --nav-on a přechod horní hrany, segmenty zůstávají na --tx', () => {
    const shell = fs.readFileSync(path.join(__dirname, '..', 'public', 'css', 'g', 'shell.css'), 'utf8').replace(/\s+/g, ' ');
    const grad = 'linear-gradient\\(var\\(--nav-on-edge\\) 0 1px, var\\(--nav-on-hi\\) 1px, var\\(--nav-on-mid\\) 50%, var\\(--nav-on-low\\)\\)';
    assert.match(shell, new RegExp('\\.view-nav a\\[aria-current\\] \\{ background-color: var\\(--nav-on\\); background-image: ' + grad + '; color: var\\(--nav-on-ink\\); \\}'));
    assert.match(shell, new RegExp('\\.side-item\\[aria-current\\] \\{ background-color: var\\(--nav-on\\); background-image: ' + grad + '; color: var\\(--nav-on-ink\\); font-weight: 600; \\}'));
    // na počítači žádný rámeček kolem dokola; na mobilu (spodní lišta) zůstává 1px okraj --nav-on-ring
    assert.match(shell, /@media \(max-width: 1079px\) \{ \.view-nav a\[aria-current\] \{ background-image: none; box-shadow: inset 0 0 0 1px var\(--nav-on-ring\); \} \}/);
    // vysoký kontrast: gradient se nevykreslí, proto je vybranost obrysem systémové barvy
    const forced = shell.slice(shell.indexOf('@media (forced-colors: active)'));
    assert.match(forced, /\.view-nav a\[aria-current\][^{]*\{[^}]*outline: 2px solid CanvasText/);
    const base = fs.readFileSync(path.join(__dirname, '..', 'public', 'css', 'g', 'base.css'), 'utf8');
    assert.match(base, /\.g-chip\[aria-pressed="true"\] \{ background: var\(--tx\); color: var\(--now-ink\); \}/);
});

// Vyučující na kartě hodiny (.ev-w) je tlumenější než --tx-2 jako v referenci (ZADANI-kolo2, úkol 5).
// Reference: řádek vyučujícího na modrém skle #304C7F je (208, 221, 238), shoda ±12 na každé složce.
const teacherRef = [208, 221, 238];
test('dark: vyučující na kartě hodiny (--tx-teacher přes #304C7F) je shodný s referencí ±12', () => {
    const shown = over(token('tx-teacher', 'dark'), token('blk', 'dark').c);
    shown.forEach((v, i) => assert.ok(Math.abs(v - teacherRef[i]) <= 12, `složka ${i}: ${v} proti ${teacherRef[i]}`));
});
test('vyučující na kartě hodiny čte --tx-teacher (.ev-w), ne --tx-2', () => {
    const rozvrh = fs.readFileSync(path.join(__dirname, '..', 'public', 'css', 'g', 'rozvrh.css'), 'utf8');
    assert.match(rozvrh, /\.ev-w \{[^}]*color: var\(--tx-teacher\)/);
});
for (const mode of ['light', 'dark']) {
    test(`${mode}: vyučující (--tx-teacher) je tlumenější než --tx-2`, () => {
        assert.ok(token('tx-teacher', mode).a < token('tx-2', mode).a, 'průhlednost vyučujícího musí být menší');
    });
    for (const [name, tokenName] of [['blok hodiny', 'blk'], ['blok hodiny při najetí myší', 'blk-hover']]) {
        test(`${mode}: vyučující na ploše „${name}“ (--tx-teacher) ≥ 4,5`, () => {
            const bg = token(tokenName, mode).c;
            const r = ratio(over(token('tx-teacher', mode), bg), bg);
            assert.ok(r >= 4.5, `${r.toFixed(2)} : 1`);
        });
    }
}

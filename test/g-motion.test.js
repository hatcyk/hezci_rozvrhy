// Pohyb v CSS návrhu G (WCAG 2.2.2 Pozastavit, zastavit, skrýt; 2.3.3 Animace z interakcí):
//  - nic se nehýbe donekonečna kromě ukazatelů načítání, kde je pohyb podstatný (zdůvodněno níže),
//  - samo spuštěná animace doběhne do 5 s,
//  - každá animace je jen pro prefers-reduced-motion: no-preference, nebo ji omezený pohyb vypne.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const DIR = path.join(__dirname, '..', 'public', 'css', 'g');
const FILES = fs.readdirSync(DIR).filter((f) => f.endsWith('.css'));

/** Deklarace animation v CSS bez komentářů: [{ file, selector, value, at: [obalující @pravidla] }]. */
function animations() {
    const out = [];
    for (const file of FILES) {
        const css = fs.readFileSync(path.join(DIR, file), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
        const stack = [];
        let start = 0;
        for (let i = 0; i < css.length; i++) {
            const ch = css[i];
            if (ch === '{') { stack.push(css.slice(start, i).trim().replace(/\s+/g, ' ')); start = i + 1; }
            else if (ch === '}' || ch === ';') {
                const decl = css.slice(start, i).trim();
                const m = /^animation\s*:\s*(.+)$/s.exec(decl);
                if (m && stack.length) {
                    out.push({ file, selector: stack[stack.length - 1], value: m[1].trim(), at: stack.slice(0, -1).filter((s) => s.startsWith('@')) });
                }
                if (ch === '}') stack.pop();
                start = i + 1;
            }
        }
    }
    return out;
}
const ALL = animations();

/** Délka jednoho běhu v sekundách a počet opakování z hodnoty animation. */
function timing(value) {
    const dur = /(?:^|\s)(\d*\.?\d+)(m?s)\b/.exec(value);
    const seconds = dur ? Number(dur[1]) / (dur[2] === 'ms' ? 1000 : 1) : 0;
    const count = /\binfinite\b/.test(value) ? Infinity : Number((/(?:^|\s)(\d+)(?=\s|$|,)/.exec(value.replace(/\d*\.?\d+m?s\b/g, '')) || [0, 1])[1]);
    return { seconds, count };
}

// Nekonečný pohyb jen tam, kde ukazuje, že se něco děje a čekání nejde přeskočit (výjimka
// „podstatné“ ve WCAG 2.2.2); zmizí, jakmile načítání skončí.
const INFINITE_OK = {
    '.g-skel': 'zástupné bloky při načítání',
    '.menu-item.refreshing svg': 'ikona obnovování, dokud obnovování běží',
    // Animované pozadí není samo spuštěné: zapíná ho uživatel v Nastavení (výchozí vypnuto)
    // a stejný přepínač ho zastaví, což je mechanismus, který WCAG 2.2.2 žádá. Hlídá to test níže.
    '.g-sky::before': 'animované pozadí, jen po zapnutí v Nastavení',
    '.g-sky::after': 'animované pozadí (světlá vlna), jen po zapnutí v Nastavení',
    ':root[data-background="animated"]:not([data-kiosk]) .g-wave': 'animované pozadí (tatáž SVG vlna se posouvá), jen po zapnutí v Nastavení',
};

test('animace v CSS návrhu G se najdou', () => {
    assert.ok(ALL.length >= 8, `${ALL.length} animací`);
    assert.ok(ALL.some((a) => a.selector === '.nowline::after'), 'kroužek kolem bodu „teď“');
});

test('nic se nehýbe donekonečna, kromě ukazatelů načítání (WCAG 2.2.2)', () => {
    const endless = ALL.filter((a) => timing(a.value).count === Infinity && !INFINITE_OK[a.selector]);
    assert.deepStrictEqual(endless.map((a) => `${a.file}: ${a.selector} { animation: ${a.value} }`), []);
});

test('samo spuštěná animace doběhne do 5 s (bod „teď“ jen pár nádechů)', () => {
    const long = ALL.filter((a) => !INFINITE_OK[a.selector]).filter((a) => {
        const { seconds, count } = timing(a.value);
        return seconds * count > 5;
    });
    assert.deepStrictEqual(long.map((a) => `${a.file}: ${a.selector} { animation: ${a.value} }`), []);
    const now = ALL.find((a) => a.selector === '.nowline::after');
    const { seconds, count } = timing(now.value);
    assert.ok(count >= 1 && count < Infinity, `.nowline::after: ${count}×`);
});

test('animace jen bez omezeného pohybu, nebo ji omezený pohyb vypne', () => {
    const offWhenReduced = new Set(ALL
        .filter((a) => /^none\b/.test(a.value) && a.at.some((s) => /prefers-reduced-motion:\s*reduce/.test(s)))
        .flatMap((a) => a.selector.split(',').map((s) => s.trim())));
    const bad = ALL.filter((a) => !/^none\b/.test(a.value))
        .filter((a) => !a.at.some((s) => /prefers-reduced-motion:\s*no-preference/.test(s)))
        .filter((a) => !a.selector.split(',').every((s) => offWhenReduced.has(s.trim())));
    assert.deepStrictEqual(bad.map((a) => `${a.file}: ${a.selector} { animation: ${a.value} }`), []);
});

test('animované pozadí se hýbe jen po zapnutí v Nastavení a omezený pohyb ho vypne', () => {
    const css = fs.readFileSync(path.join(DIR, 'base.css'), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
    assert.match(css, /\.g-sky\s*\{\s*display:\s*none;?\s*\}/, 'vrstvy oblohy jsou ve výchozím stavu skryté');
    const shown = /([^{}]*)\{[^{}]*\bdisplay:\s*(?!none)[a-z-]+[^{}]*\}/g;
    const selectors = [];
    for (const m of css.matchAll(shown)) if (/\.g-sky(?![\w-])(?!::)/.test(m[1])) selectors.push(m[1].trim());
    assert.ok(selectors.length > 0, 'pravidlo, které oblohu zobrazí');
    for (const s of selectors) assert.match(s, /:root\[data-background="animated"\]/, s);
    for (const sel of ['.g-sky::before', ':root[data-background="animated"]:not([data-kiosk]) .g-wave']) {
        const a = ALL.find((x) => x.selector === sel);
        assert.ok(a, sel);
        assert.ok(a.at.some((at) => /prefers-reduced-motion:\s*no-preference/.test(at)), `${sel} jen bez omezeného pohybu`);
    }
});

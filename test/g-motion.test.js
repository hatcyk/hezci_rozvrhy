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
    // Živé pozadí (tři pásy v tmavém motivu) se nehýbe samo od sebe: je zapnuté výchozí, ale přepínač
    // v Nastavení ho zastaví (WCAG 2.2.2), omezený pohyb a kiosk ho vypnou. Hlídá to test níže.
    '.g-sky .r-a': 'živé pozadí, pás r-a (tmavý motiv, zastaví ho přepínač v Nastavení)',
    '.g-sky .r-b': 'živé pozadí, pás r-b (tmavý motiv, zastaví ho přepínač v Nastavení)',
    '.g-sky .r-c': 'živé pozadí, pás r-c (tmavý motiv, zastaví ho přepínač v Nastavení)',
};
/** Selektor pravidla končí nějakým klíčem z INFINITE_OK (pravidlo může mít před sebou stav motivu). */
const infiniteOk = (sel) => Object.keys(INFINITE_OK).some((k) => sel === k || sel.endsWith(` ${k}`) || sel.endsWith(k));

test('animace v CSS návrhu G se najdou', () => {
    assert.ok(ALL.length >= 8, `${ALL.length} animací`);
    assert.ok(ALL.some((a) => a.selector === '.nowline::after'), 'kroužek kolem bodu „teď“');
});

test('nic se nehýbe donekonečna, kromě ukazatelů načítání (WCAG 2.2.2)', () => {
    const endless = ALL.filter((a) => timing(a.value).count === Infinity && !infiniteOk(a.selector));
    assert.deepStrictEqual(endless.map((a) => `${a.file}: ${a.selector} { animation: ${a.value} }`), []);
});

test('samo spuštěná animace doběhne do 5 s (bod „teď“ jen pár nádechů)', () => {
    const long = ALL.filter((a) => !infiniteOk(a.selector)).filter((a) => {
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

// Plynulá smyčka pásů: nekonečný pás buď běží střídavě (alternate), nebo má shodné snímky 0 % a 100 %,
// jinak na konci každého běhu přeskočí zpět na začátek.
test('živé pozadí: nekonečný pás nepřeskočí na konci smyčky', () => {
    const css = fs.readFileSync(path.join(DIR, 'base.css'), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
    const bands = ALL.filter((a) => /\.g-sky \.r-[abc]$/.test(a.selector) && timing(a.value).count === Infinity);
    assert.strictEqual(bands.length, 3, 'tři nekonečné pásy');
    for (const a of bands) {
        if (/\balternate\b/.test(a.value)) continue;
        const name = a.value.split(/\s+/).find((t) => /^g-band-/.test(t));
        const kf = new RegExp(`@keyframes ${name}\\s*\\{((?:[^{}]|\\{[^{}]*\\})*)\\}`).exec(css);
        assert.ok(kf, `${a.selector}: chybí @keyframes ${name}`);
        const frame = (pct) => {
            const m = new RegExp(`(?:^|[\\s}])${pct}%\\s*\\{([^}]*)\\}`).exec(kf[1]);
            assert.ok(m, `${name}: chybí snímek ${pct} %`);
            return m[1].replace(/\s+/g, ' ').trim();
        };
        assert.strictEqual(frame(0), frame(100), `${a.selector}: snímky 0 % a 100 % se liší (skok na konci smyčky), přidej alternate`);
    }
});

test('živé pozadí: pásy se hýbou jen v tmavém motivu, mimo kiosk, a jen bez omezeného pohybu', () => {
    const css = fs.readFileSync(path.join(DIR, 'base.css'), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '');
    assert.match(css, /\.g-sky\s*\{\s*display:\s*none;?\s*\}/, 'vrstvy pozadí jsou ve výchozím stavu skryté');
    const bands = ALL.filter((a) => /\.g-sky \.r-[abc]$/.test(a.selector));
    assert.strictEqual(bands.length, 3, 'tři pásy s animací');
    for (const a of bands) {
        assert.match(a.selector, /:not\(\[data-theme="light"\]\)/, `${a.selector}: jen v tmavém motivu`);
        assert.match(a.selector, /:not\(\[data-kiosk\]\)/, `${a.selector}: kiosk bez pohybu`);
        assert.match(a.selector, /:not\(\[data-background="static"\]\)/, `${a.selector}: vypnutá volba zastaví`);
        assert.ok(a.at.some((at) => /prefers-reduced-motion:\s*no-preference/.test(at)), `${a.selector}: jen bez omezeného pohybu`);
    }
});

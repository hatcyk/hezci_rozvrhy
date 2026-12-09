/**
 * Diagnostika zobrazení (Nastavení → O aplikaci, skrytá). Jen čtení, jen lokálně.
 * Falešné window, document a navigator; čísla odpovídají instalované aplikaci na iPhonu
 * (innerHeight 874, clientHeight 812, klávesnice s lištou 403 px, posun 350 px).
 */
const test = require('node:test');
const assert = require('node:assert/strict');

const mod = () => import('../public/js/display-diagnostics.js');

function fakeEnv({ keyboard = false, standalone = true, vv = true } = {}) {
    const rootStyle = new Map([['--vv-h', keyboard ? '471px' : '874px']]); // proměnná je na otevřeném panelu
    const root = {
        clientHeight: 812,
        hasAttribute: (name) => name === 'data-keyboard' && keyboard,
    };
    const panel = { id: 'settingsModal', style: { getPropertyValue: (name) => rootStyle.get(name) ?? '' }, getBoundingClientRect: () => ({ top: 400.4, bottom: 874 }) };
    const win = {
        innerHeight: 874,
        devicePixelRatio: 3,
        visualViewport: vv ? { height: keyboard ? 471 : 874, offsetTop: keyboard ? 350 : 0 } : undefined,
        matchMedia: (q) => ({ matches: q === '(display-mode: standalone)' && standalone }),
        navigator: { standalone: standalone ? true : undefined },
        screen: { height: 932 },
    };
    const doc = { documentElement: root, querySelector: (sel) => (sel === 'dialog.g-sheet[open]' ? panel : null) };
    return { win, doc, measureInsets: () => ({ top: 59, right: 0, bottom: 34, left: 0 }) };
}

const valueOf = (rows, label) => rows.find(r => r.label === label)?.value;

test('collectDisplayInfo: iPhone installed app with the keyboard closed', async () => {
    const { collectDisplayInfo } = await mod();
    const rows = collectDisplayInfo(fakeEnv());
    assert.equal(valueOf(rows, 'Výška okna (innerHeight)'), '874');
    assert.equal(valueOf(rows, 'Výška dokumentu (clientHeight)'), '812');
    assert.equal(valueOf(rows, 'Viditelná oblast: výška'), '874');
    assert.equal(valueOf(rows, 'Viditelná oblast: posun (offsetTop)'), '0');
    assert.equal(valueOf(rows, 'Výška obrazovky (screen.height)'), '932');
    assert.equal(valueOf(rows, 'Poměr pixelů (devicePixelRatio)'), '3');
    assert.equal(valueOf(rows, 'Samostatná aplikace (display-mode)'), 'ano');
    assert.equal(valueOf(rows, 'navigator.standalone'), 'ano');
    assert.equal(valueOf(rows, 'Bezpečná oblast nahoře'), '59 px');
    assert.equal(valueOf(rows, 'Bezpečná oblast dole'), '34 px');
    assert.equal(valueOf(rows, 'Klávesnice (data-keyboard)'), 'ne');
    assert.equal(valueOf(rows, '--vv-h'), '874px');
    assert.equal(valueOf(rows, 'Otevřený panel'), 'settingsModal: 400 až 874');
});

test('collectDisplayInfo: keyboard open, panned by iOS, browser tab without standalone', async () => {
    const { collectDisplayInfo } = await mod();
    const rows = collectDisplayInfo(fakeEnv({ keyboard: true, standalone: false }));
    assert.equal(valueOf(rows, 'Viditelná oblast: výška'), '471');
    assert.equal(valueOf(rows, 'Viditelná oblast: posun (offsetTop)'), '350');
    assert.equal(valueOf(rows, 'Samostatná aplikace (display-mode)'), 'ne');
    assert.equal(valueOf(rows, 'navigator.standalone'), 'neuvedeno');
    assert.equal(valueOf(rows, 'Klávesnice (data-keyboard)'), 'ano');
    assert.equal(valueOf(rows, '--vv-h'), '471px');
});

test('collectDisplayInfo: no visualViewport and no open panel show a dash, never throw', async () => {
    const { collectDisplayInfo } = await mod();
    const env = fakeEnv({ vv: false });
    env.doc.querySelector = () => null;
    const rows = collectDisplayInfo(env);
    assert.equal(valueOf(rows, 'Viditelná oblast: výška'), '—');
    assert.equal(valueOf(rows, 'Otevřený panel'), 'žádný');
});

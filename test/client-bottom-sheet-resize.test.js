/**
 * Změna výšky okna nevypíná animace panelů (public/js/bottom-sheet.js, watchWidthResize).
 * iOS posílá resize při skrývání lišty Safari během rolování a při vyjetí klávesnice; dřív to vypnulo
 * přechody, takže se panel otevřel a zavřel bez animace (záznam kola 7, snímky 1,4 s a 1 snímek).
 */
const test = require('node:test');
const assert = require('node:assert/strict');

const mod = () => import('../public/js/bottom-sheet.js');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function fakeEnv(innerWidth, innerHeight) {
    const classes = new Set();
    const body = { classList: { add: (c) => classes.add(c), remove: (c) => classes.delete(c), contains: (c) => classes.has(c) } };
    const win = Object.assign(new EventTarget(), { innerWidth, innerHeight });
    return { win, body, classes };
}

test('resize beze změny šířky (výška, klávesnice, lišta Safari) přechody nevypne', async () => {
    const { watchWidthResize } = await mod();
    const { win, body, classes } = fakeEnv(390, 844);
    const stop = watchWidthResize(win, body);
    for (const h of [500, 844, 380]) {
        win.innerHeight = h;
        win.dispatchEvent(new Event('resize'));
        assert.equal(classes.has('no-transitions'), false, `výška ${h}: animace zůstávají`);
    }
    stop();
});

test('změna šířky přechody dočasně vypne a po 150 ms je zase zapne', async () => {
    const { watchWidthResize } = await mod();
    const { win, body, classes } = fakeEnv(390, 844);
    const stop = watchWidthResize(win, body);
    win.innerWidth = 1280;
    win.dispatchEvent(new Event('resize'));
    assert.equal(classes.has('no-transitions'), true, 'přes breakpoint se nepřejíždí');
    await sleep(170);
    assert.equal(classes.has('no-transitions'), false, 'po 150 ms se přechody vrátí');
    stop();
});

test('výška se po změně šířky nepočítá proti staré šířce', async () => {
    const { watchWidthResize } = await mod();
    const { win, body, classes } = fakeEnv(390, 844);
    const stop = watchWidthResize(win, body);
    win.innerWidth = 1280;
    win.dispatchEvent(new Event('resize'));
    await sleep(170);
    win.innerHeight = 600; // jen výška, šířka zůstala 1280
    win.dispatchEvent(new Event('resize'));
    assert.equal(classes.has('no-transitions'), false, 'šířka se od poslední změny nezměnila');
    stop();
});

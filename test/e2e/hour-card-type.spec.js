// Typografie karet hodin (ZADANI-kolo2, úkol 5): název předmětu tučnější (600–700), řádek s vyučujícím
// o stupeň menší než dosud. Měří se v computed stylu na první běžné hodině (ne zrušené, ne dělené) na
// počítači: v Týdnu (sloupec .wg-col) a v Dni (.tl, od 1080 px).
const { test, expect } = require('./support/fixtures');

/** Velikost a tloušťka písma prvku uvnitř první běžné hodiny. */
async function typeOf(page, sel) {
    return page.locator(`.ev:not(.is-split):not(.is-cancelled) ${sel}`).first().evaluate((el) => {
        const s = getComputedStyle(el);
        // barva v rgba(r, g, b, a): u vyučujícího hlídáme průhlednost (tlumenější než --tx-2 = .88)
        const alpha = s.color.startsWith('rgba') ? parseFloat(s.color.split(',')[3]) : 1;
        return { size: parseFloat(s.fontSize), weight: Number(s.fontWeight), alpha };
    });
}

test.describe('Typografie karet hodin (tmavý motiv, počítač)', () => {
    test.skip(({ isMobile }) => isMobile, 'Týden a Den jsou na počítači');

    test('týden: předmět tučný 600–700, vyučující 11 px (o stupeň menší než 12 px)', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        await expect(page.locator('.wg-col .ev').first()).toBeVisible();
        const subj = await typeOf(page, '.ev-s');
        const who = await typeOf(page, '.ev-w');
        // dosud 600 (na hranici zadání); předmět má být tučnější, 700
        expect(subj.weight, `tloušťka předmětu ${subj.weight}`).toBe(700);
        expect(who.size, `velikost vyučujícího ${who.size}px`).toBe(11);
        expect(who.size, `vyučující ${who.size}px proti předmětu ${subj.size}px`).toBeLessThan(subj.size);
        expect(who.alpha, `průhlednost vyučujícího ${who.alpha}`).toBeLessThan(0.88);
    });

    test('den: předmět tučný 600–700, vyučující 14 px (o stupeň menší než 15 px)', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'day' });
        await app.timetableReady();
        await expect(page.locator('.tl .ev').first()).toBeVisible();
        const subj = await typeOf(page, '.ev-s');
        const who = await typeOf(page, '.ev-w');
        // dosud 600 (na hranici zadání); předmět má být tučnější, 700
        expect(subj.weight, `tloušťka předmětu ${subj.weight}`).toBe(700);
        expect(who.size, `velikost vyučujícího ${who.size}px`).toBe(14);
        expect(who.size, `vyučující ${who.size}px proti předmětu ${subj.size}px`).toBeLessThan(subj.size);
        expect(who.alpha, `průhlednost vyučujícího ${who.alpha}`).toBeLessThan(0.88);
    });
});

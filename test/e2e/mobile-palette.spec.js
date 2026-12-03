// Mobil (390×844), tmavý motiv: obrazovky sjednocené s paletou návrhu G podle referenčního snímku.
// Hodiny jsou modré sklo #304C7F, „teď“ v přehledu tmavší #162E5C, zrušená hodina fialová #56466E,
// ovládání (Jen změny, výběry, hledání, kulatá tlačítka) tmavé sklo #15274B místo šedé plochy
// a spodní panel modrošedé sklo s modrým nádechem, ne šedé. Aktivní položka lišty zůstává #1051D2.
const { test, expect } = require('./support/fixtures');

const BLUE_GLASS = 'rgb(48, 76, 127)'; // #304C7F, karta hodiny
const NOW_GLASS = 'rgb(22, 46, 92)'; // #162E5C, karta „teď“
const CANCELLED = 'rgb(86, 70, 110)'; // #56466E, zrušená hodina
const CONTROL = 'rgb(21, 39, 75)'; // #15274B, tmavé sklo ovládání

const bg = (page, sel) => page.locator(sel).first().evaluate((el) => getComputedStyle(el).backgroundColor);
// zrušená hodina je svislý přechod (--blk-off-fill): průměr obou konců, tolerance ±12 na kanál
const fillBg = (page, sel) => page.locator(sel).first().evaluate((el) => {
    const stops = (getComputedStyle(el).backgroundImage.match(/rgba?\([^)]*\)/g) || []).map((s) => s.match(/[\d.]+/g).map(Number));
    if (stops.length < 2) return getComputedStyle(el).backgroundColor;
    return `rgb(${[0, 1, 2].map((i) => Math.round((stops[0][i] + stops[1][i]) / 2)).join(', ')})`;
});

test.describe('Mobil, tmavý motiv: paleta', () => {
    test.beforeEach(({ isMobile }) => {
        test.skip(!isMobile, 'jen mobilní projekt');
    });

    test('přehled: hodiny jsou modré sklo, „teď“ tmavší, zrušená fialová', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        await expect(page.locator('#overview .ov-h.cur')).toHaveCount(1);
        expect(await bg(page, '#overview .ov-h:not(.cur):not(.is-cancelled)')).toBe(BLUE_GLASS);
        expect(await bg(page, '#overview .ov-h.cur')).toBe(NOW_GLASS);
        await expect(page.locator('#overview .ov-h.is-cancelled')).not.toHaveCount(0);
        const fill = await fillBg(page, '#overview .ov-h.is-cancelled');
        const [a, e] = [fill.match(/\d+/g).map(Number), CANCELLED.match(/\d+/g).map(Number)];
        expect(a.every((v, i) => Math.abs(v - e[i]) <= 12), `plocha ${fill}`).toBe(true);
    });

    test('přehled: „teď“ má žlutý obrys (zlatý akcent z referenčního snímku), ne jen tmavší plochu', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        // #FFD25E = --now; obrys je vnitřní box-shadow, takže plocha karty zůstává #162E5C
        const shadow = await page.locator('#overview .ov-h.cur').first().evaluate((el) => getComputedStyle(el).boxShadow);
        expect(shadow).toContain('rgb(255, 210, 94)');
        expect(await bg(page, '#overview .ov-h.cur')).toBe(NOW_GLASS);
    });

    test('den: „Jen změny“ je tmavé sklo ovládání, ne šedé', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        await app.openDay(true);
        await expect(page.locator('#onlyChangesBtn')).toHaveAttribute('aria-pressed', 'false');
        expect(await bg(page, '#onlyChangesBtn')).toBe(CONTROL);
    });

    test('změny: výběr dne je tmavé sklo ovládání', async ({ page, app }) => {
        await app.open('/?view=changes', { theme: 'dark' });
        await app.timetableReady();
        await expect(page.locator('#changesView')).toBeVisible();
        expect(await bg(page, '#changesDay')).toBe(CONTROL);
    });

    test('učebny: výběr dne a hodiny je tmavé sklo ovládání', async ({ page, app }) => {
        await app.open('/?view=rooms', { theme: 'dark' });
        await app.timetableReady();
        await expect(page.locator('#roomsDay')).toBeVisible();
        expect(await bg(page, '#roomsDay')).toBe(CONTROL);
        expect(await bg(page, '#roomsHour')).toBe(CONTROL);
    });

    test('volno: výběr vyučujícího je tmavé sklo ovládání', async ({ page, app }) => {
        await app.open('/?view=common', { theme: 'dark' });
        await app.timetableReady();
        await expect(page.locator('#commonPick')).toBeVisible();
        expect(await bg(page, '#commonPick')).toBe(CONTROL);
    });

    test('hledání: pole v panelu je tmavé sklo ovládání', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        await page.click('#searchFab');
        await expect(page.locator('#searchSheet')).toHaveAttribute('open', '');
        expect(await bg(page, '#searchSheet .search-field')).toBe(CONTROL);
    });

    test('spodní panel (Nastavení): modré sklo s modrým nádechem, ne šedé', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        await page.click('#settingsToggle');
        await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
        const [r, , b, a] = await page.locator('#settingsModal').evaluate((el) => {
            const m = getComputedStyle(el).backgroundColor.match(/[\d.]+/g).map(Number);
            return [m[0], m[1], m[2], m[3] ?? 1];
        });
        // podklad je blízko oblohy #031A50: tmavě modrý (modře výrazně víc než červeně), skoro neprůhledný
        expect(a).toBeGreaterThanOrEqual(0.85);
        expect(b - r).toBeGreaterThanOrEqual(55);
        // ikonové plošky řádků nastavení jsou stejné tmavé sklo ovládání, ne šedé
        expect(await bg(page, '#settingsModal .set-row-icon')).toBe(CONTROL);
    });
});

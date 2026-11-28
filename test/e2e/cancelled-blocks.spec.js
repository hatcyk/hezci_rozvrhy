// Zrušená (odpadlá) hodina v tmavém motivu: vyplněná fialová plocha #56466E podle referenčního snímku
// místo průhledné karty s červeným obrysem. Přeškrtnutí, ikona a červený štítek „odpadá“ zůstávají.
// Plocha se mění ve všech rozvrženích, kde hodina je blok nebo karta; světlý motiv zůstává průhledný.
const { test, expect } = require('./support/fixtures');

const style = (page, sel) => page.locator(sel).first().evaluate((el) => {
    const cs = getComputedStyle(el);
    const icon = el.querySelector('svg');
    const word = el.querySelector('.ev-s, .card-s, .ls-s, .a') || el;
    return {
        bg: cs.backgroundColor,
        shadow: cs.boxShadow,
        icon: icon ? getComputedStyle(icon).color : null,
        deco: getComputedStyle(word).textDecorationLine,
    };
});

const FILL = 'rgb(86, 70, 110)'; // #56466E
const LABEL = 'rgb(255, 184, 171)'; // #FFB8AB, štítek na fialové (5,08 : 1)

test.describe('Zrušená hodina v tmavém motivu', () => {
    test('Týden: fialová plocha, přeškrtnutí a štítek „odpadá“ na světlejším odstínu', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const s = await style(page, '.ev.is-cancelled');
        expect(s.bg).toBe(FILL);
        expect(s.deco).toBe('line-through');
        expect(s.icon).toBe(LABEL);
        expect(page.locator('.ev.is-cancelled .g-st--cancel')).not.toHaveCount(0);
    });

    test('Den: stejná fialová plocha', async ({ page, app, isMobile }) => {
        await app.open('/', { theme: 'dark', layout: 'day' });
        await app.timetableReady();
        await app.openDay(isMobile);
        await expect(page.locator('.ev.is-cancelled').first()).toBeVisible();
        expect((await style(page, '.ev.is-cancelled')).bg).toBe(FILL);
    });

    test('Přehled: pás hodin ukazuje zrušenou hodinu fialově', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'Přehled je na telefonu; na počítači je týden');
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const tile = page.locator('#overview .ov-h.is-cancelled').first();
        if (await tile.count() === 0) test.skip(true, 'v přehledu dnes není zrušená hodina');
        await expect(tile).toBeVisible();
        expect(await tile.evaluate((el) => getComputedStyle(el).backgroundColor)).toBe(FILL);
    });

    test('Seznam: řádek zrušené hodiny je fialový', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'Seznam je jen na telefonu');
        await app.open('/', { theme: 'dark', layout: 'compact-list' });
        await app.timetableReady();
        const row = page.locator('.ls-row.is-cancelled').first();
        if (await row.count() === 0) test.skip(true, 'v tomto dni není zrušená hodina');
        expect(await row.evaluate((el) => getComputedStyle(el).backgroundColor)).toBe(FILL);
    });

    test('Karty: karta zrušené hodiny je fialová, bez průhledného obrysu', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'Karty jsou jen na telefonu');
        await app.open('/', { theme: 'dark', layout: 'card-view' });
        await app.timetableReady();
        const card = page.locator('.card-main.is-cancelled, .card-half.is-cancelled').first();
        if (await card.count() === 0) test.skip(true, 'v tomto dni není zrušená hodina');
        expect(await card.evaluate((el) => getComputedStyle(el).backgroundColor)).toBe(FILL);
        // obrys (inset) je průhledný: na fialové ploše se nekreslí
        expect(await card.evaluate((el) => getComputedStyle(el).boxShadow)).toMatch(/rgba\(0, 0, 0, 0\) 0px 0px 0px 1\.5px inset/);
    });

    test('Jen změny: odpadlý řádek tabulky změn je fialový, štítek a přeškrtnutí zůstávají', async ({ page, app, isMobile }) => {
        // na telefonu je přepínač „Jen změny“ pod pásem týdne (shell.js), jinde než na počítači; tabulka je tatáž
        test.skip(isMobile, 'přepínač „Jen změny“ je na telefonu jinde; test běží na počítači');
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        await page.locator('#onlyChangesBtn').click();
        const row = page.locator('.chg-row--removed').first();
        await expect(row).toBeVisible();
        expect(await row.locator('td').first().evaluate((el) => getComputedStyle(el).backgroundColor)).toBe(FILL);
        expect(await row.locator('s.chg-struck').first().evaluate((el) => getComputedStyle(el).textDecorationLine)).toBe('line-through');
        expect(await row.locator('.g-st--cancel svg').first().evaluate((el) => getComputedStyle(el).color)).toBe(LABEL);
    });

    test('světlý motiv: zrušená hodina zůstává průhledná s červeným obrysem', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'light', layout: 'week-view' });
        await app.timetableReady();
        const s = await style(page, '.ev.is-cancelled');
        expect(s.bg).toBe('rgba(0, 0, 0, 0)');
        expect(s.shadow).toContain('inset');
    });
});

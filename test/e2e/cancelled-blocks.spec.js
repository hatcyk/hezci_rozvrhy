// Zrušená (odpadlá) hodina v tmavém motivu: vyplněná fialová plocha #56466E podle referenčního snímku
// místo průhledné karty s červeným obrysem. Přeškrtnutí, ikona a červený štítek „odpadá“ zůstávají.
// Plocha se mění ve všech rozvrženích, kde hodina je blok nebo karta; světlý motiv zůstává průhledný.
const { test, expect } = require('./support/fixtures');

// Plocha zrušené hodiny je svislý přechod (--blk-off-fill, nahoře #675882, dole #42385F); měří se průměr
// obou konců, střed přechodu leží u #56466E. Průhledná plocha (světlý motiv) vrací backgroundColor.
const fillOf = (el) => {
    const cs = getComputedStyle(el);
    const stops = (cs.backgroundImage.match(/rgba?\([^)]*\)/g) || []).map((s) => s.match(/[\d.]+/g).map(Number));
    if (stops.length < 2 || stops.some((c) => c[3] === 0)) return cs.backgroundColor;
    const avg = [0, 1, 2].map((i) => Math.round((stops[0][i] + stops[1][i]) / 2));
    return `rgb(${avg.join(', ')})`;
};
// barva v toleranci ±12 na kanál (reference, ZADANI-kolo4 úkol 4)
const nearRgb = (actual, expected, tol = 12) => {
    const a = actual.match(/[\d.]+/g).map(Number), e = expected.match(/[\d.]+/g).map(Number);
    return a.slice(0, 3).every((v, i) => Math.abs(v - e[i]) <= tol);
};

const style = async (page, sel) => {
    const loc = page.locator(sel).first();
    const bg = await loc.evaluate(fillOf);
    const rest = await loc.evaluate((el) => {
        const cs = getComputedStyle(el);
        const icon = el.querySelector('svg');
        const word = el.querySelector('.ev-s, .card-s, .ls-s, .a') || el;
        return {
            shadow: cs.boxShadow,
            icon: icon ? getComputedStyle(icon).color : null,
            deco: getComputedStyle(word).textDecorationLine,
        };
    });
    return { bg, ...rest };
};

const FILL = 'rgb(86, 70, 110)'; // #56466E
const LABEL = 'rgb(255, 184, 171)'; // #FFB8AB, štítek na fialové (5,08 : 1)

test.describe('Zrušená hodina v tmavém motivu', () => {
    test('Týden: fialová plocha, přeškrtnutí a štítek „odpadá“ na světlejším odstínu', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const s = await style(page, '.ev.is-cancelled');
        expect(nearRgb(s.bg, FILL)).toBe(true);
        expect(s.deco).toBe('line-through');
        expect(s.icon).toBe(LABEL);
        expect(page.locator('.ev.is-cancelled .g-st--cancel')).not.toHaveCount(0);
    });

    test('Den: stejná fialová plocha', async ({ page, app, isMobile }) => {
        await app.open('/', { theme: 'dark', layout: 'day' });
        await app.timetableReady();
        await app.openDay(isMobile);
        await expect(page.locator('.ev.is-cancelled').first()).toBeVisible();
        expect(nearRgb((await style(page, '.ev.is-cancelled')).bg, FILL)).toBe(true);
    });

    test('Přehled: pás hodin ukazuje zrušenou hodinu fialově', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'Přehled je na telefonu; na počítači je týden');
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const tile = page.locator('#overview .ov-h.is-cancelled').first();
        if (await tile.count() === 0) test.skip(true, 'v přehledu dnes není zrušená hodina');
        await expect(tile).toBeVisible();
        expect(nearRgb(await tile.evaluate(fillOf), FILL)).toBe(true);
    });

    test('Seznam: řádek zrušené hodiny je fialový', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'Seznam je jen na telefonu');
        await app.open('/', { theme: 'dark', layout: 'compact-list' });
        await app.timetableReady();
        const row = page.locator('.ls-row.is-cancelled').first();
        if (await row.count() === 0) test.skip(true, 'v tomto dni není zrušená hodina');
        expect(nearRgb(await row.evaluate(fillOf), FILL)).toBe(true);
    });

    test('Karty: karta zrušené hodiny je fialová, bez průhledného obrysu', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'Karty jsou jen na telefonu');
        await app.open('/', { theme: 'dark', layout: 'card-view' });
        await app.timetableReady();
        const card = page.locator('.card-main.is-cancelled, .card-half.is-cancelled').first();
        if (await card.count() === 0) test.skip(true, 'v tomto dni není zrušená hodina');
        expect(nearRgb(await card.evaluate(fillOf), FILL)).toBe(true);
        // obrys (inset) je průhledný: na fialové ploše se nekreslí
        expect(await card.evaluate((el) => getComputedStyle(el).boxShadow)).toMatch(/rgba\(0, 0, 0, 0\) 0px 0px 0px 1\.5px inset/);
    });

    test('tmavý motiv: odpadlá hodina má odlesk a tmavý okraj jako běžná, navíc svůj obrys (Týden, Den, karta)', async ({ page, app, isMobile }) => {
        // stín běžné hodiny a odpadlé musí mít stejnou vnější hranu (0 0 0 1px, barva --blk-edge) a odlesk nahoře
        const shadowOf = (sel) => page.locator(sel).first().evaluate((el) => getComputedStyle(el).boxShadow);
        const check = async (cancelled, plain) => {
            const off = await shadowOf(cancelled);
            const on = await shadowOf(plain);
            expect(off, `vnější hrana odpadlé („${cancelled}“)`).toContain('rgb(5, 26, 64) 0px 0px 0px 1px');
            expect(off, `odlesk odpadlé („${cancelled}“)`).toContain('rgb(59, 87, 143) 0px 1px 0px 0px inset');
            expect(off, `tmavý okraj uvnitř odpadlé („${cancelled}“)`).toContain('rgb(30, 54, 98) 0px 0px 0px 1px inset');
            expect(on).toContain('rgb(5, 26, 64) 0px 0px 0px 1px');
        };
        if (isMobile) {
            await app.open('/', { theme: 'dark', layout: 'day' });
            await app.timetableReady();
            await app.openDay(isMobile);
            await expect(page.locator('.ev.is-cancelled').first()).toBeVisible();
            await check('.ev.is-cancelled', '.ev:not(.is-cancelled)');
            await app.open('/', { theme: 'dark', layout: 'card-view' });
            await app.timetableReady();
            if (await page.locator('.card-main.is-cancelled, .card-half.is-cancelled').count() === 0) test.skip(true, 'v tomto dni není zrušená hodina');
            await check('.card-main.is-cancelled, .card-half.is-cancelled', '.card-main:not(.is-cancelled), .card-half:not(.is-cancelled)');
        } else {
            await app.open('/', { theme: 'dark', layout: 'week-view' });
            await app.timetableReady();
            await check('.ev.is-cancelled', '.ev:not(.is-cancelled)');
        }
    });

    test('Jen změny: odpadlý řádek tabulky změn je fialový, štítek a přeškrtnutí zůstávají', async ({ page, app, isMobile }) => {
        // na telefonu je přepínač „Jen změny“ pod pásem týdne (shell.js), jinde než na počítači; tabulka je tatáž
        test.skip(isMobile, 'přepínač „Jen změny“ je na telefonu jinde; test běží na počítači');
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        await page.locator('#onlyChangesBtn').click();
        const row = page.locator('.chg-row--removed').first();
        await expect(row).toBeVisible();
        expect(nearRgb(await row.locator('td').first().evaluate(fillOf), FILL)).toBe(true);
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

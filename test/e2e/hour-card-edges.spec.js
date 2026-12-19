// Okraje karet hodin (návrh G „Obloha“, kolo 3 úkol 2, reference-pocitac-tyden.png): běžná hodina
// v tmavém motivu nemá světlý levý pruh, jen odlesk skla na horní hraně. Změněné hodiny ponechávají
// barevný pruh (informace), „teď“ zůstává žlutý. Světlý motiv se nemění.
const { test, expect } = require('./support/fixtures');

/** Běžná hodina = bez stavu (není změněná, odpadlá ani „teď“). */
const plainOf = (list) => list.filter(c => !/g-bar--|current-time|is-cancelled/.test(c.cls));

test.describe('Okraje karet hodin', () => {
    for (const layout of ['week-view', 'day']) {
        test(`tmavý motiv (${layout}): běžná hodina bez světlého proužku, s odleskem nahoře`, async ({ page, app, isMobile }) => {
            test.skip(isMobile && layout === 'week-view', 'Týden je jen na počítači');
            await app.open('/', { theme: 'dark', layout, reducedMotion: 'reduce' });
            await app.timetableReady();
            if (isMobile && !await page.locator('html[data-screen="day"]').count()) await page.locator('#overview .wr.today').click();
            await expect(page.locator('.lesson[data-ref]').first()).toBeVisible();
            const list = plainOf(await page.evaluate(() => [...document.querySelectorAll('.lesson[data-ref]')].filter(el => el.offsetParent).map(el => {
                const before = getComputedStyle(el, '::before');
                return { cls: el.className, stripe: before.content === 'none' ? null : before.backgroundColor, shadow: getComputedStyle(el).boxShadow };
            })));
            expect(list.length, 'běžné hodiny na stránce').toBeGreaterThan(0);
            const lit = list.filter(c => c.stripe !== null && c.stripe !== 'rgba(0, 0, 0, 0)');
            expect(lit.map(c => c.cls), 'běžné hodiny se světlým proužkem').toEqual([]);
            for (const c of list) {
                expect(c.shadow, `odlesk nahoře u „${c.cls}“`).toContain('rgb(59, 87, 143) 0px 1px 0px 0px inset');
                expect(c.shadow, `tmavý okraj uvnitř u „${c.cls}“`).toContain('rgb(30, 54, 98) 0px 0px 0px 1px inset');
                expect(c.shadow, `tmavý okraj vně u „${c.cls}“`).toContain('rgb(5, 26, 64) 0px 0px 0px 1px');
            }
        });
    }

    test('tmavý motiv (počítač, Týden): změněná hodina si pruh ponechá, odpadlá je fialová s červeným pruhem', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'dark', layout: 'week-view', reducedMotion: 'reduce' });
        await app.timetableReady();
        const list = await page.evaluate(() => [...document.querySelectorAll('.lesson[data-ref]')].filter(el => el.offsetParent).map(el => {
            const before = getComputedStyle(el, '::before');
            return { cls: el.className, stripe: before.content === 'none' ? null : before.backgroundColor, shadow: getComputedStyle(el).boxShadow };
        }));
        const sub = list.find(c => c.cls.includes('g-bar--sub'));
        expect(sub, 'změněná hodina (suplování) na stránce').toBeTruthy();
        expect(sub.stripe, 'pruh suplování').toBe('rgb(127, 240, 210)');
        const off = list.find(c => c.cls.includes('is-cancelled'));
        expect(off, 'odpadlá hodina na stránce').toBeTruthy();
        expect(off.stripe, 'pruh odpadlé hodiny').toBe('rgb(255, 163, 148)');
    });

    test('světlý motiv: běžná hodina si proužek i odlesk ponechá beze změny', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'light', layout: 'week-view', reducedMotion: 'reduce' });
        await app.timetableReady();
        const list = plainOf(await page.evaluate(() => [...document.querySelectorAll('.lesson[data-ref]')].filter(el => el.offsetParent).map(el => {
            const before = getComputedStyle(el, '::before');
            return { cls: el.className, stripe: before.content === 'none' ? null : before.backgroundColor, shadow: getComputedStyle(el).boxShadow };
        })));
        expect(list.length).toBeGreaterThan(0);
        for (const c of list) {
            expect(c.stripe, `proužek ráno u „${c.cls}“`).toBe('rgba(255, 255, 255, 0.6)');
            expect(c.shadow.replace(/rgba\(0, 0, 0, 0\)/g, '').includes('rgb'), `ráno žádný odlesk ani okraj u „${c.cls}“: ${c.shadow}`).toBe(false);
        }
    });

    // Snímek z telefonu při přiblížení: proužek stavu vyčníval z levých rohů karty. Je jen 4 px široký, takže
    // oblouk karty (14 px) kopírovat nemůže; teď je to rovný obdélník oříznutý tvarem karty.
    test('Karty: proužek stavu je oříznutý tvarem karty a z rohu nevyčnívá', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'rozložení Karty je na telefonu');
        await app.open('/', { theme: 'dark', layout: 'card-view', reducedMotion: 'reduce' });
        await app.timetableReady();
        if (!await page.locator('html[data-screen="day"]').count()) await page.locator('#overview .wr.today').click();
        const card = page.locator('.card-main[class*="g-bar--"], .card-half[class*="g-bar--"], .card-main.current-time, .card-half.current-time').first();
        await expect(card).toBeVisible();
        await card.scrollIntoViewIfNeeded();
        const m = await card.evaluate((el) => {
            const b = el.getBoundingClientRect();
            const cs = getComputedStyle(el);
            const before = getComputedStyle(el, '::before');
            // bod 1 px od levého okraje a 4 px od rohu: uvnitř proužku se zaoblením 4 px, ale vně oblouku karty (14 px)
            const inside = (x, y) => { const hit = document.elementFromPoint(x, y); return !!hit && (hit === el || el.contains(hit)); };
            return {
                radius: parseFloat(cs.borderTopLeftRadius), clip: cs.overflowX, stripeWidth: parseFloat(before.width),
                stripeColor: before.backgroundColor, topCorner: inside(b.left + 1, b.top + 4), bottomCorner: inside(b.left + 1, b.bottom - 4),
                middle: inside(b.left + 1, b.top + b.height / 2),
            };
        });
        expect(m.radius, 'karta je zaoblená víc, než je proužek široký').toBeGreaterThan(m.stripeWidth);
        expect(['clip', 'hidden'], `karta ořezává: ${m.clip}`).toContain(m.clip);
        expect(m.stripeColor, 'proužek má barvu').not.toBe('rgba(0, 0, 0, 0)');
        expect(m.middle, 'uprostřed výšky proužek je').toBe(true);
        expect(m.topCorner, 'v horním rohu nic nevyčnívá').toBe(false);
        expect(m.bottomCorner, 'v dolním rohu nic nevyčnívá').toBe(false);
    });
});

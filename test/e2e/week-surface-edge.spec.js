// Okraj plochy týdne (návrh G „Obloha“, kolo 3 úkol 5, reference-pocitac-tyden.png): v tmavém motivu
// je tenký okraj plochy mřížky #193A76 (x=263 při y=600 na referenci), ne šedobílý --rim. Světlý motiv
// zůstává na --rim. Mobil týden nemá.
const { test, expect } = require('./support/fixtures');

/** Počítané okraje plochy týdne. */
function edgeStyle(page) {
    return page.evaluate(() => {
        const s = getComputedStyle(document.querySelector('.wg'));
        return { width: s.borderLeftWidth, style: s.borderLeftStyle, color: s.borderLeftColor, top: s.borderTopColor, right: s.borderRightColor };
    });
}

test.describe('Okraj plochy týdne', () => {
    test('tmavý motiv (počítač, Týden): okraj #193A76 na všech stranách, šířka 1 px', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'dark', layout: 'week-view', reducedMotion: 'reduce' });
        await app.timetableReady();
        await expect(page.locator('.wg')).toBeVisible();
        const s = await edgeStyle(page);
        expect(s.width).toBe('1px');
        expect(s.style).toBe('solid');
        expect(s.color, 'levý okraj').toBe('rgb(25, 58, 118)');
        expect(s.top, 'horní okraj').toBe('rgb(25, 58, 118)');
        expect(s.right, 'pravý okraj').toBe('rgb(25, 58, 118)');
    });

    test('světlý motiv (počítač, Týden): okraj zůstává --rim (bílý závoj 20 %)', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'light', layout: 'week-view', reducedMotion: 'reduce' });
        await app.timetableReady();
        await expect(page.locator('.wg')).toBeVisible();
        const s = await edgeStyle(page);
        expect(s.color, 'levý okraj').toBe('rgba(255, 255, 255, 0.2)');
    });
});

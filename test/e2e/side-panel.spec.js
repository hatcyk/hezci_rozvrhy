// Boční panel bez rámu (návrh G „Obloha“, kolo 3 úkol 1, reference-pocitac-tyden.png): v tmavém motivu
// na počítači nemá panel viditelný rám, plochu ani stín, položky leží přímo na obloze. Světlý motiv
// zůstává sklo s rámem. Nad „Oblíbené“ je vodorovný oddělovač 2 px v tokenu --side-rule.
const { test, expect } = require('./support/fixtures');

/** Počítané styly bočního panelu a oddělovače „Oblíbené“. */
function panelStyle(page) {
    return page.evaluate(() => {
        const side = getComputedStyle(document.querySelector('.side'));
        const rule = getComputedStyle(document.querySelector('.side-favs'), '::before');
        return {
            background: side.backgroundColor,
            boxShadow: side.boxShadow,
            borderColor: side.borderTopColor,
            borderWidth: side.borderTopWidth,
            backdropFilter: side.backdropFilter,
            ruleColor: rule.backgroundColor,
            ruleHeight: rule.height,
            ruleContent: rule.content,
        };
    });
}

test.describe('Boční panel bez rámu (počítač)', () => {
    test.beforeEach(async ({ page }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
    });

    test('tmavý motiv: panel nemá plochu, stín ani viditelný rám; rozměr zůstává', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'boční panel je jen na počítači');
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const s = await panelStyle(page);
        // průhledná plocha (rgba(0, 0, 0, 0)), žádný stín, okraj neviditelný, rozostření se neuplatní
        expect(s.background, 'pozadí panelu').toBe('rgba(0, 0, 0, 0)');
        expect(s.boxShadow, 'stín panelu').toBe('none');
        expect(s.borderColor.endsWith(', 0)'), `barva rámu ${s.borderColor}`).toBe(true);
        expect(s.backdropFilter, 'rozostření panelu').toBe('none');
        // šířka se nemění: panel má pořád 1px okraj (průhledný), takže rozložení zůstává
        expect(s.borderWidth).toBe('1px');
        const width = await page.locator('.side').evaluate(el => el.getBoundingClientRect().width);
        expect(Math.round(width)).toBe(280);
    });

    test('tmavý motiv s omezenou průhledností: panel je plná plocha s rámem a bez rozostření', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'boční panel je jen na počítači');
        await app.open('/', { theme: 'dark', layout: 'week-view', storage: { transparency: 'reduced' } });
        await app.timetableReady();
        const s = await panelStyle(page);
        expect(s.background, 'plocha panelu je plná').toBe('rgb(24, 33, 61)');
        expect(s.backdropFilter, 'rozostření panelu').toBe('none');
        expect(s.borderColor.endsWith(', 0)'), `rám ${s.borderColor}`).toBe(false);
    });

    test('tmavý motiv: nad „Oblíbené“ je oddělovač 2 px v tokenu (#192E53)', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'boční panel je jen na počítači');
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const s = await panelStyle(page);
        expect(s.ruleContent, 'oddělovač existuje').not.toBe('none');
        expect(s.ruleHeight, 'výška oddělovače').toBe('2px');
        expect(s.ruleColor, 'barva oddělovače').toBe('rgb(25, 46, 83)');
    });

    test('světlý motiv: panel zůstává sklo s rámem a stínem, oddělovač je neviditelný', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'boční panel je jen na počítači');
        await app.open('/', { theme: 'light', layout: 'week-view' });
        await app.timetableReady();
        const s = await panelStyle(page);
        expect(s.background, 'pozadí panelu ráno').not.toBe('rgba(0, 0, 0, 0)');
        expect(s.boxShadow, 'stín panelu ráno').not.toBe('none');
        expect(s.borderColor.endsWith(', 0)'), `rám ráno ${s.borderColor}`).toBe(false);
        expect(s.ruleColor, 'oddělovač ráno je průhledný').toBe('rgba(0, 0, 0, 0)');
    });
});

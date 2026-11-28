// Aktivní položka navigace: v tmavém motivu modrá pilulka #1051D2 s bílým písmem a ikonou (spodní lišta
// na mobilu, boční panel na počítači) bez bílého obrysu, ve světlém bílá s tmavým písmem jako dřív. Segmentové přepínače
// zůstávají bílé. Fokus z klávesnice na aktivní položce je vidět.
const { test, expect } = require('./support/fixtures');

const style = (page, sel) => page.locator(sel).evaluate((el) => {
    const cs = getComputedStyle(el);
    const icon = el.querySelector('svg');
    return {
        bg: cs.backgroundColor,
        color: cs.color,
        icon: icon ? getComputedStyle(icon).color : null,
        outline: cs.outlineStyle === 'none' ? 'none' : `${cs.outlineStyle} ${cs.outlineWidth} ${cs.outlineColor}`,
    };
});

test.describe('Aktivní položka navigace', () => {
    test('tmavý motiv: modrá pilulka #1051D2, bílé písmo a ikona', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const s = await style(page, '#viewNav a[aria-current]');
        expect(s.bg).toBe('rgb(16, 81, 210)');
        expect(s.color).toBe('rgb(255, 255, 255)');
        expect(s.icon).toBe('rgb(255, 255, 255)');
    });

    test('tmavý motiv: bez bílého obrysu, vybranost nese jen 1px světlejší modrý okraj', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const shadow = await page.locator('#viewNav a[aria-current]').evaluate((el) => getComputedStyle(el).boxShadow);
        expect(shadow).not.toContain('255, 255, 255');
        expect(shadow).toContain('inset');
        expect(shadow).toMatch(/0px 0px 0px 1px/);
    });

    test('světlý motiv: bílá pilulka s tmavým písmem jako dřív', async ({ page, app }) => {
        await app.open('/', { theme: 'light' });
        await app.timetableReady();
        const s = await style(page, '#viewNav a[aria-current]');
        expect(s.bg).toBe('rgb(255, 255, 255)');
        expect(s.color).toBe('rgb(26, 35, 64)');
    });

    test('segmentové přepínače v tmavém motivu zůstávají bílé', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        // Stálý/Aktuální/Příští a Den/Týden; „teď“ dnešek je zlatý záměrně a není segment
        const segs = page.locator('.tt-sched [aria-pressed="true"], #layoutSeg [aria-pressed="true"]');
        expect(await segs.count()).toBeGreaterThan(0);
        for (const el of await segs.all()) {
            expect(await el.evaluate((n) => getComputedStyle(n).backgroundColor)).toBe('rgb(255, 255, 255)');
        }
    });

    test('fokus z klávesnice na aktivní položce je vidět (zlatý rámeček)', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const sel = '#viewNav a[aria-current]';
        // klávesnicí (Tab) až na aktivní položku: v řadě odkazů je pořadí fokusu dané DOM
        for (let i = 0; i < 80 && !(await page.locator(sel).evaluate((el) => el === document.activeElement)); i++) {
            await page.keyboard.press('Tab');
        }
        await expect(page.locator(sel)).toBeFocused();
        expect(await page.locator(sel).evaluate((el) => el.matches(':focus-visible'))).toBe(true);
        const s = await style(page, sel);
        expect(s.outline).toContain('solid');
        expect(s.outline).toContain('3px');
        expect(s.outline).toContain('rgb(255, 210, 94)');
    });
});

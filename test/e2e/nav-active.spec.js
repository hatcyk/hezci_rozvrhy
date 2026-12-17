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

// Plochu vybrané záložky nese na mobilu „kapka“ .vn-pill pod odkazem, na počítači odkaz sám.
const surface = (isMobile) => (isMobile ? '#viewNav .vn-pill' : '#viewNav a[aria-current]');
const bgOf = (page, sel) => page.locator(sel).evaluate((el) => getComputedStyle(el).backgroundColor);

test.describe('Aktivní položka navigace', () => {
    test('tmavý motiv: modrá pilulka #1051D2, bílé písmo a ikona', async ({ page, app, isMobile }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const s = await style(page, '#viewNav a[aria-current]');
        expect(await bgOf(page, surface(isMobile))).toBe('rgb(16, 81, 210)');
        expect(s.color).toBe('rgb(255, 255, 255)');
        expect(s.icon).toBe('rgb(255, 255, 255)');
    });

    test('tmavý motiv (počítač): bez rámečku, výplň je přechod s jasnou horní hranou (#0F62EC → #0F3CA1)', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'mobilní spodní lišta si drží 1px okraj, viz další test');
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const s = await page.locator('#viewNav a[aria-current]').evaluate((el) => {
            const cs = getComputedStyle(el);
            return { shadow: cs.boxShadow, image: cs.backgroundImage };
        });
        expect(s.shadow).toBe('none');
        expect(s.image).toContain('rgb(15, 98, 236)');
        expect(s.image).toContain('rgb(15, 77, 205)');
        expect(s.image).toContain('rgb(14, 70, 185)');
        expect(s.image).toContain('rgb(15, 60, 161)');
        expect(s.image).not.toContain('255, 255, 255');
    });

    test('tmavý motiv (mobil): spodní lišta drží 1px světlejší okraj a bez přechodu', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'přechod je na počítači, spodní lišta je jen na mobilu');
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const shadow = await page.locator('#viewNav .vn-pill').evaluate((el) => getComputedStyle(el).boxShadow);
        expect(await page.locator('#viewNav .vn-pill').evaluate((el) => getComputedStyle(el).backgroundImage)).toBe('none');
        expect(shadow).toContain('rgb(91, 140, 255)');
        expect(shadow).toMatch(/0px 0px 0px 1px/);
    });

    test('vysoký kontrast: vybraná položka má viditelný obrys (CanvasText)', async ({ page, app }) => {
        await page.emulateMedia({ forcedColors: 'active' });
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const outline = await page.locator('#viewNav a[aria-current]').evaluate((el) => {
            const cs = getComputedStyle(el);
            return { style: cs.outlineStyle, width: cs.outlineWidth };
        });
        expect(outline.style).toBe('solid');
        expect(outline.width).toBe('2px');
    });

    test('světlý motiv: bílá pilulka s tmavým písmem jako dřív', async ({ page, app, isMobile }) => {
        await app.open('/', { theme: 'light' });
        await app.timetableReady();
        const s = await style(page, '#viewNav a[aria-current]');
        expect(await bgOf(page, surface(isMobile))).toBe('rgb(255, 255, 255)');
        expect(s.color).toBe('rgb(26, 35, 64)');
    });

    test('segmentové přepínače v tmavém motivu zůstávají bílé', async ({ page, app }) => {
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        // Stálý/Aktuální/Příští a Den/Týden; „teď“ dnešek je zlatý záměrně a není segment
        // bílou plochu nese posuvný podklad přepínače (::before, slide-thumb.js), vybraný segment je průhledný
        const segs = page.locator(':is(.tt-sched, #layoutSeg):has([aria-pressed="true"])');
        expect(await segs.count()).toBeGreaterThan(0);
        for (const el of await segs.all()) {
            if (!(await el.isVisible())) continue; // skrytý přepínač podklad nemá, dostane ho po zobrazení
            await expect(el).toHaveAttribute('data-thumb', 'on');
            expect(await el.evaluate((n) => getComputedStyle(n, '::before').backgroundColor)).toBe('rgb(255, 255, 255)');
            expect(await el.locator('[aria-pressed="true"]').evaluate((n) => getComputedStyle(n).color)).toBe('rgb(26, 35, 64)');
            // podklad leží přesně pod vybraným segmentem
            const off = await el.evaluate((n) => {
                const on = n.querySelector('[aria-pressed="true"]').getBoundingClientRect();
                const box = n.getBoundingClientRect();
                const x = parseFloat(n.style.getPropertyValue('--th-x')) + box.left + parseFloat(getComputedStyle(n).borderLeftWidth);
                return Math.abs(x - on.left) + Math.abs(parseFloat(n.style.getPropertyValue('--th-w')) - on.width);
            });
            expect(off).toBeLessThanOrEqual(1);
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

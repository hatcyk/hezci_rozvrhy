// Odznak učebny (návrh G „Obloha“, kolo 3 úkol 3, reference-pocitac-tyden.png): číslo učebny na kartě
// hodiny je v malém zaobleném štítku (#446197 v tmavém motivu, o odstín světlejší než karta #2F4D83),
// bílé písmo o váze 600 s kontrastem ≥ 4,5 : 1. U zrušené hodiny je štítek ve fialovém odstínu karty.
// Dlouhá učebna se zkrátí a nesmí rozbít kartu.
const { test, expect } = require('./support/fixtures');

/** Relativní luminance sRGB (WCAG 2.2). */
function luminance([r, g, b]) {
    const c = [r, g, b].map((v) => { v /= 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; });
    return 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
}
const contrast = (a, b) => {
    const x = luminance(a), y = luminance(b);
    return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05);
};
const parseRgb = (s) => s.match(/\d+(\.\d+)?/g).slice(0, 3).map(Number);

/** Štítky učebny viditelných hodin: barvy, zaoblení, okraje a poloha vůči kartě. */
async function badges(page) {
    return page.evaluate(() => [...document.querySelectorAll('.lesson[data-ref]')]
        .filter(el => el.offsetParent && el.querySelector('.ev-r'))
        .map((el) => {
            const tag = el.querySelector('.ev-r');
            const cs = getComputedStyle(tag);
            const r = tag.getBoundingClientRect();
            const b = el.getBoundingClientRect();
            return {
                cls: el.className,
                text: tag.textContent.trim(),
                bg: cs.backgroundColor,
                ink: cs.color,
                radius: cs.borderRadius,
                padding: cs.padding,
                weight: cs.fontWeight,
                inside: r.right <= b.right && r.left >= b.left && r.top >= b.top && r.bottom <= b.bottom,
            };
        }));
}

test.describe('Odznak učebny', () => {
    for (const layout of ['week-view', 'day']) {
        test(`tmavý motiv (${layout}): štítek #446197, bílé písmo 600, zaoblení 6 px, vnitřní okraj 2 × 6 px`, async ({ page, app, isMobile }) => {
            test.skip(isMobile && layout === 'week-view', 'Týden je jen na počítači');
            await app.open('/', { theme: 'dark', layout, reducedMotion: 'reduce' });
            await app.timetableReady();
            if (isMobile && !await page.locator('html[data-screen="day"]').count()) await page.locator('#overview .wr.today').click();
            await expect(page.locator('.lesson[data-ref] .ev-r').first()).toBeVisible();
            const list = (await badges(page)).filter(b => !/is-cancelled/.test(b.cls));
            expect(list.length, 'běžné hodiny s učebnou').toBeGreaterThan(0);
            for (const b of list) {
                expect(b.bg, `pozadí štítku u „${b.text}“`).toBe('rgb(68, 97, 151)');
                expect(b.ink, `písmo štítku u „${b.text}“`).toBe('rgb(255, 255, 255)');
                expect(b.radius, `zaoblení u „${b.text}“`).toBe('6px');
                expect(b.padding, `vnitřní okraj u „${b.text}“`).toBe('2px 6px');
                expect(b.weight, `váha písma u „${b.text}“`).toBe('600');
                expect(contrast([255, 255, 255], parseRgb(b.bg)), `kontrast bílého písma u „${b.text}“`).toBeGreaterThanOrEqual(4.5);
                expect(b.inside, `štítek uvnitř karty u „${b.text}“`).toBe(true);
            }
        });
    }

    test('tmavý motiv (počítač, Týden): odpadlá hodina má štítek ve fialovém odstínu karty, přeškrtnutí zůstává', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'dark', layout: 'week-view', reducedMotion: 'reduce' });
        await app.timetableReady();
        const off = (await badges(page)).filter(b => /is-cancelled/.test(b.cls));
        expect(off.length, 'odpadlá hodina s učebnou na stránce').toBeGreaterThan(0);
        for (const b of off) {
            expect(b.bg, `pozadí štítku odpadlé hodiny u „${b.text}“`).toBe('rgb(116, 89, 126)');
            expect(contrast([255, 255, 255], parseRgb(b.bg)), `kontrast u „${b.text}“`).toBeGreaterThanOrEqual(4.5);
        }
        const strike = await page.evaluate(() => getComputedStyle(document.querySelector('.ev.is-cancelled .ev-r')).textDecorationLine);
        expect(strike).toContain('line-through');
    });

    test('světlý motiv: štítek tmavší než karta a písmo bílé s kontrastem ≥ 4,5 : 1', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'light', layout: 'week-view', reducedMotion: 'reduce' });
        await app.timetableReady();
        const list = await badges(page);
        expect(list.length).toBeGreaterThan(0);
        for (const b of list) {
            expect(b.bg, `pozadí štítku u „${b.text}“`).toBe('rgb(23, 62, 114)');
            expect(contrast([255, 255, 255], parseRgb(b.bg)), `kontrast u „${b.text}“`).toBeGreaterThanOrEqual(4.5);
        }
    });

    test('dlouhá učebna („U12, A102“) se zkrátí a nerozbije kartu', async ({ page, app, isMobile }) => {
        await app.open('/', { theme: 'dark', layout: isMobile ? 'day' : 'week-view', reducedMotion: 'reduce' });
        await app.timetableReady();
        if (isMobile && !await page.locator('html[data-screen="day"]').count()) await page.locator('#overview .wr.today').click();
        await expect(page.locator('.lesson[data-ref] .ev-r').first()).toBeVisible();
        // nejdelší označení učebny, které se může na kartě objevit (i tři učebny)
        for (const text of ['U12, A102', 'Učebna U12, A102, D121, PC-Lab']) {
            // řádek se stavem (ev-l2, ev-l3) se u nízkých bloků zalomí mimo kartu a schová se; měří se
            // jen první řádek (název a štítek), který je vidět
            const res = await page.evaluate((t) => {
                const cards = [...document.querySelectorAll('.lesson[data-ref]')].filter(el => el.offsetParent && el.querySelector('.ev-r'));
                return cards.map((el) => {
                    const tag = el.querySelector('.ev-r');
                    tag.textContent = t;
                    const row = el.querySelector('.ev-l1');
                    const r = tag.getBoundingClientRect();
                    const b = el.getBoundingClientRect();
                    const rowR = row.getBoundingClientRect();
                    return {
                        cls: el.className,
                        tagInside: r.right <= b.right + 0.5 && r.left >= b.left - 0.5,
                        rowInside: rowR.right <= b.right + 0.5,
                        truncated: tag.scrollWidth > tag.clientWidth && getComputedStyle(tag).textOverflow === 'ellipsis',
                        tagWidth: Math.round(r.width),
                        cardWidth: Math.round(b.width),
                    };
                });
            }, text);
            expect(res.length).toBeGreaterThan(0);
            expect(res.filter(c => !c.tagInside || !c.rowInside), `štítek „${text}“ mimo kartu`).toEqual([]);
            // delší text se zkrátí trojtečkou, nevytlačí název a nezabere víc než půl řádku
            expect(res.filter(c => c.tagWidth > c.cardWidth / 2 + 1), `štítek „${text}“ je širší než půl karty`).toEqual([]);
            if (text.length > 12) expect(res.filter(c => !c.truncated), `„${text}“ se nezkrátí`).toEqual([]);
        }
    });

    test('vynucené barvy: štítek zůstane vidět obrysem', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'Týden je jen na počítači');
        await app.open('/', { theme: 'dark', layout: 'week-view', reducedMotion: 'reduce' });
        await app.timetableReady();
        await page.emulateMedia({ forcedColors: 'active' });
        const outline = await page.evaluate(() => getComputedStyle(document.querySelector('.lesson[data-ref] .ev-r')).outlineStyle);
        expect(outline).toBe('solid');
    });
});

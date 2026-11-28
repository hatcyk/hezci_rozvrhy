// Karta „teď“ v bočním panelu (ZADANI-kolo2, úkol 3): tmavší modré sklo #162E5C a číslo místnosti tučné
// a menší. Měří se na snímku obrazovky (počítač 1558 × 1010, Týden, tmavý motiv) a v computed stylu;
// body měření jsou v plošce karty mimo text (vnitřní odsazení 14 px).
const { test, expect } = require('./support/fixtures');

/** Barvy [r, g, b] na bodech snímku obrazovky (dekódováno v prohlížeči přes canvas). */
async function pixels(page, points) {
    const buf = await page.screenshot();
    const vw = await page.evaluate(() => window.innerWidth);
    return page.evaluate(async ({ b64, points, vw }) => {
        const bin = atob(b64);
        const bytes = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        const bmp = await createImageBitmap(new Blob([bytes], { type: 'image/png' }));
        const c = new OffscreenCanvas(bmp.width, bmp.height);
        const ctx = c.getContext('2d');
        ctx.drawImage(bmp, 0, 0);
        const k = bmp.width / vw;
        return points.map(([x, y]) => Array.from(ctx.getImageData(Math.round(x * k), Math.round(y * k), 1, 1).data.slice(0, 3)));
    }, { b64: buf.toString('base64'), points, vw });
}

// reference-pocitac-tyden.png: sklo karty „teď“ #162E5C (střed), u spodku #15326B
const REF = [22, 46, 92];

test.describe('Karta „teď“ v bočním panelu (tmavý motiv)', () => {
    test('počítač: sklo karty má barvu reference #162E5C (±12 na složku), číslo místnosti tučné a menší', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const card = page.locator('#nowCard');
        await expect(card).toBeVisible();
        const box = await card.boundingBox();
        // dva body v plošce karty: pod průběhem uprostřed (spodek) a u levého okraje mimo text
        const pts = [[box.x + box.width / 2, box.y + box.height - 5], [box.x + 7, box.y + box.height / 2]];
        const got = await pixels(page, pts);
        got.forEach((rgb, i) => {
            for (let c = 0; c < 3; c++) {
                expect(Math.abs(rgb[c] - REF[c]), `bod ${i} kanál ${c}: ${rgb} proti ${REF}`).toBeLessThanOrEqual(12);
            }
        });
        // číslo místnosti: tučné (600–700) a asi o třetinu menší než dřívějších 46 px
        const big = await page.locator('#nowCard .now-big').first().evaluate((el) => {
            const s = getComputedStyle(el);
            return { size: parseFloat(s.fontSize), weight: Number(s.fontWeight) };
        });
        expect(big.weight, `font-weight ${big.weight}`).toBeGreaterThanOrEqual(600);
        expect(big.weight, `font-weight ${big.weight}`).toBeLessThanOrEqual(700);
        expect(big.size, `font-size ${big.size}px`).toBeGreaterThanOrEqual(28);
        expect(big.size, `font-size ${big.size}px`).toBeLessThanOrEqual(34);
        // text se do karty nevejde jen přetečením: karta nemá vodorovné přetečení
        await expect.poll(() => card.evaluate((el) => el.scrollWidth <= el.clientWidth + 1)).toBe(true);
    });

    test('světlý motiv karty nemění (čip, tmavý text zůstává bílý na skle)', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'light', layout: 'week-view' });
        await app.timetableReady();
        const bg = await page.locator('#nowCard').evaluate((el) => getComputedStyle(el).backgroundColor);
        expect(bg).not.toBe('rgb(22, 46, 92)');
    });
});

test.describe('Karta „teď“ v Přehledu na telefonu (ZADANI-kolo2, úkol 6)', () => {
    test('telefon: číslo místnosti v Přehledu tučné (600–700) a asi o třetinu menší než 96 px', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'jen telefonní projekt');
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        const big = page.locator('#overview .ov-big').first();
        await expect(big).toBeVisible();
        const s = await big.evaluate((el) => {
            const cs = getComputedStyle(el);
            return { size: parseFloat(cs.fontSize), weight: Number(cs.fontWeight) };
        });
        expect(s.weight, `font-weight ${s.weight}`).toBeGreaterThanOrEqual(600);
        expect(s.weight, `font-weight ${s.weight}`).toBeLessThanOrEqual(700);
        // 96 px dříve (6rem), o třetinu menší = 64 px; na úzkém telefonu se vejde i při 17 vw
        expect(s.size, `font-size ${s.size}px`).toBeGreaterThanOrEqual(56);
        expect(s.size, `font-size ${s.size}px`).toBeLessThanOrEqual(68);
    });
});

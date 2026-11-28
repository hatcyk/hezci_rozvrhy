// Statická vlna tmavého motivu (návrh G, reference-pocitac-tyden.png): svítivý modrý oblouk vlevo dole.
// Měří se barvy na snímku obrazovky (počítač 1558 × 1010, Týden) a vlastní vlastnosti --arc na body::before.
// Na telefonu (390 px), při omezené průhlednosti a v animovaném pozadí (tvar je stejný, jen pohyb) se
// měří, že se vlna kreslí tak, jak má.
const { test, expect } = require('./support/fixtures');

/** Vlna je v pozadí body::before jen tehdy, když jde o modrou barvu #1161F8 (světlý motiv má průhlednou). */
const arcPainted = (page) => page.evaluate(() => getComputedStyle(document.body, '::before').backgroundImage.includes('17, 97, 248'));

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
        // snímek může mít jiný poměr pixelů (DPR): souřadnice z CSS pixelů přepočítá na snímek
        const k = bmp.width / vw;
        return points.map(([x, y]) => Array.from(ctx.getImageData(Math.round(x * k), Math.round(y * k), 1, 1).data.slice(0, 3)));
    }, { b64: buf.toString('base64'), points, vw });
}

const bodyBlue = (rgb) => rgb[2] - rgb[0];

test.describe('Statická vlna (tmavý motiv)', () => {
    test('počítač: modrá vlna vlevo dole, barva #1161F8 (průhledná 0,8), mimo ni tmavá obloha', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        expect(await arcPainted(page)).toBe(true);
        // vlna u levého okraje, kousek nad spodkem (97 % výšky), nad sklem bočního panelu je vidět jako záře
        const [hot, far] = await pixels(page, [[60, 991], [1500, 990]]);
        expect(bodyBlue(hot), `vlna na (60, 991): ${hot}`).toBeGreaterThanOrEqual(100);
        expect(bodyBlue(far), `pravý spodek bez vlny: ${far}`).toBeLessThan(100);
    });

    test('animované pozadí: stejný tvar (v nule pohybu se barvy shodují se statickou vlnou)', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const [still] = await pixels(page, [[60, 991]]);
        // přepnutí volby = atribut na <html>; statická vlna se v animovaném režimu vypíná (nekreslí se dvakrát),
        // vlnu nese .g-sky::after se stejným seznamem pásů
        await page.evaluate(() => document.documentElement.setAttribute('data-background', 'animated'));
        await expect.poll(() => arcPainted(page)).toBe(false);
        // vrstva se nejdřív vyjasní (g-sky-in, 1,6 s), pak se pohyb zastaví v nule a snímek se srovná se statickým
        await page.waitForTimeout(2000);
        await page.evaluate(() => document.getAnimations().forEach((a) => { if (/^g-sky-/.test(a.animationName || '')) { a.pause(); a.currentTime = 0; } }));
        const [moving] = await pixels(page, [[60, 991]]);
        for (let i = 0; i < 3; i++) expect(Math.abs(still[i] - moving[i]), `kanál ${i}: ${still} proti ${moving}`).toBeLessThanOrEqual(40);
    });

    test('omezená průhlednost vlnu vypne (přepínač v Nastavení)', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        await page.evaluate(() => document.documentElement.setAttribute('data-transparency', 'reduced'));
        expect(await arcPainted(page)).toBe(false);
    });

    test('telefon 390 px: vlna se nekreslí (spodní lišta a karty)', async ({ page, app }) => {
        await page.setViewportSize({ width: 390, height: 844 });
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        expect(await arcPainted(page)).toBe(false);
    });

    test('světlý motiv vlnu nekreslí (barva je průhledná)', async ({ page, app }) => {
        await app.open('/', { theme: 'light', layout: 'week-view' });
        await app.timetableReady();
        expect(await arcPainted(page)).toBe(false);
    });
});

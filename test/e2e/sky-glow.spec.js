// Záře oblohy (návrh G, kolo 2 úkol 4, ZADANI-kolo2): tmavé pozadí nemá být ploché. Reference
// reference-pocitac-tyden.png má nahoře uprostřed mírně světlejší modř, vpravo nahoře tmavší, dole #031A50.
// Měří se barvy na snímku obrazovky (počítač 1558 × 1010, Týden) v místech bez obsahu, shoda ±12 na složku.
const { test, expect } = require('./support/fixtures');

// tato spec testuje živé pozadí, takže se pásy hýbou jako u uživatele (support/fixtures.js)
test.use({ liveBackground: true });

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
        // snímek má jiný počet pixelů na CSS pixel (DPR telefonního projektu): souřadnice se přepočítají
        const k = bmp.width / vw;
        return points.map(([x, y]) => Array.from(ctx.getImageData(Math.round(x * k), Math.round(y * k), 1, 1).data.slice(0, 3)));
    }, { b64: buf.toString('base64'), points, vw });
}


/** Pásy živého pozadí (.g-sky) skryje: tyto testy měří samotnou oblohu, pásy mají vlastní test (test/e2e/sky.spec.js). */
const hideBands = (page) => page.addStyleTag({ content: '.g-sky { display: none !important; }' });

test.describe('Záře oblohy (tmavý motiv)', () => {
    test('počítač: obloha nahoře odpovídá referenci (±12 na složku), vpravo nahoře je tmavší', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        await hideBands(page);
        // reference: nahoře uprostřed #031846 (x 1000), vlevo nahoře #041336, vpravo nahoře #031331, dole #031A4E;
        // snímek referenční aplikace je o hlavičku prohlížeče níž, proto se měří těsně pod horní hranou
        const ref = [
            [1000, 4, [3, 24, 70]],
            [779, 4, [3, 20, 55]],
            [5, 4, [4, 19, 54]],
            [1550, 4, [3, 19, 49]],
            [1000, 1005, [3, 26, 78]],
        ];
        const got = await pixels(page, ref.map(([x, y]) => [x, y]));
        const bad = [];
        ref.forEach(([x, y, want], i) => {
            const d = Math.max(...want.map((_, c) => Math.abs(got[i][c] - want[c])));
            if (d > 12) bad.push(`(${x}, ${y}) ${got[i]} proti ${want} (rozdíl ${d})`);
        });
        expect(bad, `mimo toleranci 12:\n${bad.join('\n')}`).toEqual([]);
    });

    test('počítač: záře nahoře uprostřed je jemná (nad levým okrajem), ne ploché pozadí', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        await hideBands(page);
        const [mid, edge] = await pixels(page, [[1000, 4], [5, 4]]);
        const lift = mid.map((v, c) => v - edge[c]);
        // reference: (1000, 72) #031846 proti levému okraji #041336, modrá +16; záře je vidět, ale nepřebíjí oblohu
        expect(lift[2], `zvednutí modré: ${mid} proti ${edge}`).toBeGreaterThanOrEqual(4);
        expect(Math.max(...lift), `záře je příliš silná: ${mid} proti ${edge}`).toBeLessThanOrEqual(20);
    });

    test('počítač: pásy živého pozadí oblohu nahoře vpravo mění (r-c svítí), bez nich je tam tmavší obloha', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'jen počítač: záře a pás r-c vpravo nahoře');
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        // pás se pohybuje, takže se neměří jeden bod, ale pruh nahoře vpravo; rozhoduje největší zvednutí modré
        const strip = [[900, 4], [1000, 4], [1100, 4], [1200, 4], [1300, 20], [1400, 40], [1500, 60]];
        await hideBands(page);
        const without = await pixels(page, strip);
        await page.addStyleTag({ content: '.g-sky { display: block !important; }' });
        const withBands = await pixels(page, strip);
        const lift = Math.max(...withBands.map((p, i) => p[2] - without[i][2]));
        expect(lift, `modrá s pásy ${JSON.stringify(withBands)} proti ${JSON.stringify(without)}`).toBeGreaterThanOrEqual(10);
    });
});

test.describe('Záře oblohy na telefonu (tmavý motiv)', () => {
    test('telefon: nahoře uprostřed je jemná záře, vlevo nahoře tmavší obloha (ZADANI-kolo2, úkol 6)', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'jen telefonní projekt');
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        await hideBands(page);
        const vw = await page.evaluate(() => window.innerWidth);
        const [mid, edge] = await pixels(page, [[Math.round(vw * 0.62), 4], [5, 4]]);
        const lift = mid.map((v, c) => v - edge[c]);
        // stejný princip jako na počítači: modrá složka výš o 4–20, nic přebíjejícího
        expect(lift[2], `zvednutí modré: ${mid} proti ${edge}`).toBeGreaterThanOrEqual(4);
        expect(Math.max(...lift), `záře je příliš silná: ${mid} proti ${edge}`).toBeLessThanOrEqual(20);
    });
});

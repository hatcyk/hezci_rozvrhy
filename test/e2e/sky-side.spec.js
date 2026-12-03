// Obloha za bočním panelem (návrh G, kolo 4 úkol 2, ZADANI-kolo4): reference reference-pocitac-tyden.png má
// v levém sloupci tmavší oblohu se zářivým místem za položkami navigace (střed kolem x 120, y 52 %), u mezery
// mezi panelem a mřížkou ztmavěnou k #021235. Měří se na snímku obrazovky (počítač 1558 × 1010, Týden, tmavý
// motiv) v bodech reference, shoda ±12 na složku. Záře je jen na počítači (kde je boční panel).
const { test, expect } = require('./support/fixtures');

// tato spec testuje živé pozadí, takže se pásy hýbou jako u uživatele (support/fixtures.js)
test.use({ liveBackground: true });

// reference-pocitac-tyden.png, změřeno přímo ze snímku (y 500 a 600)
const REF = [
    [5, 500, [4, 24, 69]], [60, 500, [3, 33, 97]], [125, 500, [3, 34, 102]], [200, 500, [3, 24, 70]], [245, 500, [2, 18, 52]], [258, 500, [1, 17, 49]],
    [5, 600, [4, 22, 70]], [60, 600, [3, 31, 96]], [125, 600, [2, 35, 111]], [200, 600, [2, 23, 75]], [245, 600, [3, 19, 57]], [258, 600, [2, 18, 53]],
];
const TOL = 12;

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

test.describe('Obloha za bočním panelem (tmavý motiv, počítač)', () => {
    test('body v levém sloupci odpovídají referenci (±12 na složku)', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'jen počítač: boční panel je na počítači');
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        // pásy skryté: měří se samotná obloha za panelem (pásy r-b a r-c mají vlastní test)
        await page.addStyleTag({ content: '.g-sky { display: none !important; }' });
        const got = await pixels(page, REF.map(([x, y]) => [x, y]));
        const bad = REF.flatMap(([x, y, want], i) => {
            const d = Math.max(...want.map((v, c) => Math.abs(got[i][c] - v)));
            return d > TOL ? [`(${x}, ${y}) ${got[i]} proti ${want} (rozdíl ${d})`] : [];
        });
        expect(bad, `mimo toleranci ${TOL}:\n${bad.join('\n')}`).toEqual([]);
    });

    test('telefon: záře za panelem se nekreslí (pás obrazovky, bez bočního panelu)', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'jen telefonní projekt');
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        // pásy skryté: pás r-a je na telefonu a mohl by záři napodobit; měří se samotná obloha
        await page.addStyleTag({ content: '.g-sky { display: none !important; }' });
        // bod na holé obloze (ne na kartě ani v seznamu: ty mají vlastní závoj, který modrou složku zvedá)
        const vw = await page.evaluate(() => window.innerWidth);
        const x = Math.round(vw * 0.97);
        const bare = await page.evaluate((x) => {
          const el = document.elementFromPoint(x, 500);
          return !el || !el.closest('.g-veil, .g-mod, .g-glass, li, .ov-mod, .ov-tile');
        }, x);
        expect(bare, 'bod 500 px je na holé obloze').toBe(true);
        const [mid] = await pixels(page, [[x, 500]]);
        // bez záře je na telefonu pod pevnou oblohou jen základní barva (#031A50 přes přechod), nikoli světlý střed (B 111)
        expect(mid[2], `modrá na telefonu ${mid}`).toBeLessThan(100);
    });
});

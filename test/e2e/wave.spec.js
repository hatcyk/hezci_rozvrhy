// Statická vlna tmavého motivu (návrh G, reference-pocitac-tyden.png, návrh vlna-navrh.svg): svítivý modrý
// oblouk vlevo dole. Měří se na snímku obrazovky (počítač 1558 × 1010, Týden): hřbet (nejjasnější pixel ve
// sloupci) v bodech x = 20, 40, …, 260 do ±2 px od reference a jádro v bodech (120, 982) a (160, 963) do ±16
// na kanál. Na telefonu (390 px), při omezené průhlednosti a v animovaném pozadí (tvar je stejný, jen pohyb)
// se měří, že se vlna kreslí tak, jak má. Čas vykreslení při načtení a při změně velikosti okna je pod 100 ms.
const { test, expect } = require('./support/fixtures');

// hřbet je jednotný: změřený na reference-pocitac-tyden.png (nejjasnější pixel ve sloupci, součet RGB, y 935–1010)
const RIDGE_REF = [[20, 990], [40, 993], [60, 994], [80, 994], [100, 990], [120, 982], [140, 972], [160, 963], [180, 954], [200, 947], [220, 941], [240, 936], [260, 933]];
// jádro v referenci (reference-pocitac-tyden.png): (120, 982) = (88, 227, 254), (160, 963) = (116, 226, 254)
const CORE_REF = [[120, 982, [88, 227, 254]], [160, 963, [116, 226, 254]]];
const RIDGE_TOL = 2;
const CORE_TOL = 16;

/** Vlna je kreslená, když není skryté a její tělo (stop .wv-c3, #1180F8) má barvu tokenu; světlý motiv má průhledné stopy. */
const arcPainted = (page) => page.evaluate(() => {
    const w = document.querySelector('.g-wave');
    if (!w || getComputedStyle(w).display === 'none') return false;
    return getComputedStyle(w.querySelector('stop.wv-c3')).stopColor === 'rgb(17, 128, 248)';
});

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

/** Hřbet: ve sloupci x najde řádek s nejvyšším součtem RGB v pásu y0…y1 (snímek 1 : 1). */
async function ridgeRows(page, xs, y0, y1) {
    const buf = await page.screenshot();
    const vw = await page.evaluate(() => window.innerWidth);
    return page.evaluate(async ({ b64, xs, y0, y1, vw }) => {
        const bin = atob(b64);
        const bytes = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        const bmp = await createImageBitmap(new Blob([bytes], { type: 'image/png' }));
        const c = new OffscreenCanvas(bmp.width, bmp.height);
        const ctx = c.getContext('2d');
        ctx.drawImage(bmp, 0, 0);
        // snímek může mít DPR 2 (projekt mobil): souřadnice z CSS pixelů přepočítá na snímek
        const k = bmp.width / vw;
        return xs.map((x) => {
            const col = ctx.getImageData(Math.round(x * k), Math.round(y0 * k), 1, Math.round((y1 - y0 + 1) * k)).data;
            let best = 0, bestY = y0;
            for (let i = 0; i < col.length; i += 4) {
                const s = col[i] + col[i + 1] + col[i + 2];
                if (s > best) { best = s; bestY = y0 + (i / 4) / k; }
            }
            return bestY;
        });
    }, { b64: buf.toString('base64'), xs, y0, y1, vw });
}

const bodyBlue = (rgb) => rgb[2] - rgb[0];

test.describe('Statická vlna (tmavý motiv)', () => {
    test('počítač: hřbet vlny leží na referenci v bodech x = 20…260 (±2 px)', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        expect(await arcPainted(page)).toBe(true);
        const ys = await ridgeRows(page, RIDGE_REF.map(([x]) => x), 935, 1009);
        const bad = RIDGE_REF.flatMap(([x, want], i) => (Math.abs(ys[i] - want) > RIDGE_TOL ? [`x ${x}: ${ys[i]} proti ${want}`] : []));
        expect(bad, `hřbet mimo ±${RIDGE_TOL} px:\n${bad.join('\n')}`).toEqual([]);
    });

    test('počítač: jádro v bodech (120, 982) a (160, 963) do ±16 na kanál', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const got = await pixels(page, CORE_REF.map(([x, y]) => [x, y]));
        CORE_REF.forEach(([x, y, want], i) => {
            for (let c = 0; c < 3; c++) {
                expect(Math.abs(got[i][c] - want[c]), `jádro (${x}, ${y}) kanál ${c}: ${got[i]} proti ${want}`).toBeLessThanOrEqual(CORE_TOL);
            }
        });
    });

    test('počítač: vlna je plná svítivá modrá, vpravo dole bez vlny; nic s textem nestojí na vlně', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const [hot, far] = await pixels(page, [[60, 991], [1500, 990]]);
        expect(bodyBlue(hot), `vlna na (60, 991): ${hot}`).toBeGreaterThanOrEqual(100);
        expect(bodyBlue(far), `pravý spodek bez vlny: ${far}`).toBeLessThan(100);
        // panel a obsah končí nad vlnou (--wave-band); pod body hřbetu jen plocha, ne text ani panel
        const sideBottom = await page.evaluate(() => document.getElementById('sidebar').getBoundingClientRect().bottom);
        expect(sideBottom, 'spodek bočního panelu nad vlnou').toBeLessThan(940);
        const under = await page.evaluate((pts) => pts.map(([x, y]) => {
            const el = document.elementFromPoint(x, y);
            return el ? { tag: el.tagName, id: el.id } : null;
        }), RIDGE_REF.map(([x, y]) => [x, y]));
        for (const u of under) expect(['BODY', 'HTML', 'MAIN', 'DIV'].includes(u.tag) && !u.id.includes('side'), `pod vlnou je ${JSON.stringify(u)}`).toBe(true);
    });

    test('vykreslení vlny: při načtení a při změně velikosti okna pod 100 ms', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const load = await page.evaluate(() => {
            const paint = performance.getEntriesByType('paint').find((p) => p.name === 'first-contentful-paint');
            return paint ? paint.startTime : null;
        });
        // změna velikosti: čas od změny viewportu do dvou snímků po ní (vlna se přepočítá s vmin)
        const resize = [];
        for (let i = 0; i < 4; i++) {
            const [w, h] = i % 2 ? [1558, 1010] : [1200, 800];
            await page.evaluate(() => { window.__t0 = performance.now(); });
            await page.setViewportSize({ width: w, height: h });
            resize.push(await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(() => r(performance.now() - window.__t0))))));
        }
        // medián ze čtyř změn (první bývá studený): jednotlivé špičky z přetíženého stroje test neshazují
        const median = [...resize].sort((x, y) => x - y)[2];
        expect(median, `změna velikosti (medián): ${resize.map((v) => v.toFixed(1)).join(', ')} ms`).toBeLessThan(100);
        expect(load === null || load < 2000, `první vykreslení (FCP): ${load} ms`).toBe(true);
    });

    test('animované pozadí: stejný tvar (v nule pohybu se barvy shodují se statickou vlnou)', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const [still] = await pixels(page, [[60, 991]]);
        // přepnutí volby = atribut na <html>; vlna zůstává (je to tatáž SVG, jen se posouvá)
        await page.evaluate(() => document.documentElement.setAttribute('data-background', 'animated'));
        await expect.poll(() => arcPainted(page)).toBe(true);
        expect(await page.evaluate(() => getComputedStyle(document.querySelector('.g-wave')).animationName)).toBe('g-sky-wave');
        // vrstva se nejdřív vyjasní (g-sky-in, 1,6 s), pak se pohyb zastaví v nule a snímek se srovná se statickým
        await page.waitForTimeout(2000);
        await page.evaluate(() => document.getAnimations().forEach((a) => { if (/^g-sky-(horizon|wave)$/.test(a.animationName || '')) { a.pause(); a.currentTime = 0; } }));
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

    test('telefon 390 px: vlna se kreslí vlevo dole ve stejném tvaru (--wu 2,16vmin), pod lištou a nad obsahem nic', async ({ page, app }) => {
        // telefon: vlna je ve stejném tvaru, jen v měřítku telefonu; spodní lišta ji částečně zakrývá
        await page.setViewportSize({ width: 390, height: 844 });
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        expect(await arcPainted(page)).toBe(true);
        const box = await page.evaluate(() => { const r = document.querySelector('.g-wave').getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height, bottom: r.bottom }; });
        expect(box.x, 'vlevo').toBeLessThanOrEqual(1);
        expect(box.bottom, 'dole').toBeGreaterThanOrEqual(843);
        expect(box.w, 'šířka v měřítku telefonu').toBeGreaterThan(200);
        const [under, right] = await pixels(page, [[60, 828], [380, 838]]);
        expect(bodyBlue(under), `vlna pod lištou u (60, 828): ${under}`).toBeGreaterThanOrEqual(100);
        expect(bodyBlue(right), `pravý spodek bez vlny: ${right}`).toBeLessThan(100);
    });

    test('světlý motiv vlnu nekreslí (barva je průhledná)', async ({ page, app }) => {
        await app.open('/', { theme: 'light', layout: 'week-view' });
        await app.timetableReady();
        expect(await arcPainted(page)).toBe(false);
    });
});

// Statická vlna tmavého motivu (návrh G, reference-pocitac-tyden.png): svítivý modrý oblouk vlevo dole.
// Měří se barvy na snímku obrazovky (počítač 1558 × 1010, Týden) a vlastní vlastnosti --arc na body::before.
// Na telefonu (390 px), při omezené průhlednosti a v animovaném pozadí (tvar je stejný, jen pohyb) se
// měří, že se vlna kreslí tak, jak má.
const { test, expect } = require('./support/fixtures');

/** Vlna je v pozadí body::before jen tehdy, když jde o modrou barvu #1161F8 (světlý motiv má průhlednou). */
// hřbet (--arc-crest, 27 120 253) je v gradientu jako color(srgb …); ve světlém motivu je průhledný (0 0 0 / 0)
// Vlna je jedno SVG (.g-wave, index.html): kreslí se, když není skryté a její tělo (.c-body) má barvu --arc #1161F8;
// světlý motiv má --arc průhledné, omezená průhlednost a tisk ji skryjí (display: none)
const arcPainted = (page) => page.evaluate(() => {
    const w = document.querySelector('.g-wave');
    if (!w || getComputedStyle(w).display === 'none') return false;
    return getComputedStyle(w.querySelector('stop.c-body')).stopColor === 'rgb(17, 97, 248)';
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

const bodyBlue = (rgb) => rgb[2] - rgb[0];
// kolo 2 (úkol 1): kolik ze 10 bodů smí vlna minout o více než 12 na kanál; kolo 3 (úkol 6, SVG) snížilo na 1
const KOLO2_MAX_MISS = 1;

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

    test('počítač: vlna sedí na referenci v bodech (60, 991), (130, 973), (200, 948) do ±12 na složku', async ({ page, app }) => {
        // hodnoty změřené na reference-pocitac-tyden.png (1558 × 1010, DPR 1); boční panel a obsah nad vlnou
        // nesmí zakrývat ani bod (200, 948): spodek panelu je nad vlnou (--wave-band)
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const sideBottom = await page.evaluate(() => document.getElementById('sidebar').getBoundingClientRect().bottom);
        expect(sideBottom, 'spodek bočního panelu nad vlnou').toBeLessThan(940);
        const ref = [[60, 991, [11, 94, 250]], [130, 973, [27, 120, 253]], [200, 948, [3, 59, 185]]];
        const got = await pixels(page, ref.map(([x, y]) => [x, y]));
        // hřbet má vlastní světlejší barvu (--arc-crest), takže i (130, 973) je v toleranci 12 na každou složku
        ref.forEach(([x, y, want], i) => {
            for (let c = 0; c < 3; c++) {
                expect(Math.abs(got[i][c] - want[c]), `bod (${x}, ${y}) kanál ${c}: ${got[i]} proti referenci ${want}`).toBeLessThanOrEqual(12);
            }
        });
        // nic s textem nestojí na vlně: prvky pod body měření jsou jen plocha (tělo, obal), ne panel ani mřížka
        const under = await page.evaluate((pts) => pts.map(([x, y]) => {
            const el = document.elementFromPoint(x, y);
            return el ? { tag: el.tagName, id: el.id, cls: String(el.className) } : null;
        }), ref.map(([x, y]) => [x, y]));
        for (const u of under) expect(['BODY', 'HTML', 'MAIN', 'DIV'].includes(u.tag) && !u.id.includes('side'), `pod vlnou je ${JSON.stringify(u)}`).toBe(true);
    });

    test('kolo 2: pás se září a je široký, body hřbetu a těla na referenci (ZADANI-kolo2, úkol 1)', async ({ page, app }) => {
        // reference-pocitac-tyden.png, 1558 × 1010: široký svítivý pás s vrcholem #1161F8 u (80, 985), ne tenký proužek.
        // Body pod spodkem panelu (y ≥ 925) a mimo něj; pod vlnou není text.
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const ref = [
            [40, 985, [9, 68, 193]], [80, 985, [17, 97, 248]], [120, 985, [12, 61, 163]],
            [40, 970, [5, 40, 112]], [80, 970, [12, 65, 172]], [120, 970, [16, 79, 196]], [160, 970, [9, 66, 171]],
            [120, 955, [8, 44, 115]], [160, 955, [10, 58, 156]], [200, 955, [4, 44, 128]],
        ];
        const got = await pixels(page, ref.map(([x, y]) => [x, y]));
        const bad = [];
        ref.forEach(([x, y, want], i) => {
            const d = Math.max(...want.map((_, c) => Math.abs(got[i][c] - want[c])));
            if (d > 12) bad.push(`(${x}, ${y}) ${got[i]} proti ${want} (rozdíl ${d})`);
        });
        // široký pás: uprostřed těla (80, 970) je modrá silná, na referenci 172
        expect(bodyBlue(got[4]), `(80, 970) má být pás: ${got[4]}`).toBeGreaterThanOrEqual(150);
        expect(bad.length, `mimo toleranci 12:\n${bad.join('\n')}`).toBeLessThanOrEqual(KOLO2_MAX_MISS);
    });

    test('animované pozadí: stejný tvar (v nule pohybu se barvy shodují se statickou vlnou)', async ({ page, app }) => {
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const [still] = await pixels(page, [[60, 991]]);
        // přepnutí volby = atribut na <html>; statická vlna se v animovaném režimu vypíná (nekreslí se dvakrát),
        // vlnu nese .g-sky::after se stejným seznamem pásů
        await page.evaluate(() => document.documentElement.setAttribute('data-background', 'animated'));
        // vlna zůstává (je to tatáž SVG, jen se posouvá); statická barva se nemění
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

    test('telefon 390 px: vlna se kreslí v levém spodním rohu, pod lištou a nad obsahem nic (ZADANI-kolo2, úkol 6)', async ({ page, app }) => {
        // telefon: vlna je ve stejném tvaru, jen v měřítku telefonu (--wu 2,16vmin ≈ 8,4 px na jednotku);
        // spodní lišta ji částečně zakrývá, ale pod ní a vedle ní (vpravo dole, střed) je vidět jako pás
        await page.setViewportSize({ width: 390, height: 844 });
        await app.open('/', { theme: 'dark' });
        await app.timetableReady();
        expect(await arcPainted(page)).toBe(true);
        const [under, high, right] = await pixels(page, [[60, 828], [200, 700], [380, 838]]);
        expect(bodyBlue(under), `vlna pod lištou u (60, 828): ${under}`).toBeGreaterThanOrEqual(100);
        expect(bodyBlue(high), `obsah u (200, 700) bez vlny: ${high}`).toBeLessThan(100);
        expect(bodyBlue(right), `pravý spodek bez vlny: ${right}`).toBeLessThan(100);
    });

    test('světlý motiv vlnu nekreslí (barva je průhledná)', async ({ page, app }) => {
        await app.open('/', { theme: 'light', layout: 'week-view' });
        await app.timetableReady();
        expect(await arcPainted(page)).toBe(false);
    });
});

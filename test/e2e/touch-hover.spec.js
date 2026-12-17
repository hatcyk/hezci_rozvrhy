// Dotyk: najetí (:hover) na telefonu po ťuknutí nebo při posouvání „zůstane viset“, proto jsou styly
// najetí jen pro zařízení s ukazatelem. Vybraný den v pásu přejíždí posuvným podkladem.
const { test, expect } = require('./support/fixtures');

test('styly :hover platí jen pod @media (hover: hover)', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    const loose = await page.evaluate(() => {
        const out = [];
        const walk = (rules, inHover) => {
            for (const r of rules) {
                const hover = inHover || (r.media && /hover:\s*hover/.test(r.media.mediaText));
                if (r.selectorText && /:hover/.test(r.selectorText) && !hover) out.push(r.selectorText);
                if (r.cssRules) walk(r.cssRules, hover);
            }
        };
        for (const sheet of document.styleSheets) { try { walk(sheet.cssRules, false); } catch { /* cizí původ */ } }
        return out;
    });
    // výjimky: pravidla, která najetí naopak ruší nebo jen opakují vybraný stav
    const allowed = [/\.ntf-chip\[aria-pressed="true"\]/, /\.who--static/, /\.g-switch:disabled/];
    expect(loose.filter(s => !allowed.some(a => a.test(s)))).toEqual([]);
});

test('ťuknutí nenechává šedý záblesk prohlížeče', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    const c = await page.evaluate(() => getComputedStyle(document.querySelector('#viewNav a')).webkitTapHighlightColor);
    expect(c).toBe('rgba(0, 0, 0, 0)');
});

test('pás dnů: kroužek vybraného dne je posuvný podklad a přejede na nový den', async ({ page, app, isMobile }) => {
    test.skip(!isMobile, 'pás dnů je na telefonu');
    await app.open('/?type=Class&id=C2A&day=2');
    await app.timetableReady();
    const strip = page.locator('#daySelector');
    await expect(strip).toHaveAttribute('data-thumb', 'on');
    const off = () => strip.evaluate((n) => {
        const num = n.querySelector('[aria-pressed="true"] .wk-num').getBoundingClientRect();
        const box = n.getBoundingClientRect();
        const cs = getComputedStyle(n);
        return Math.abs(parseFloat(n.style.getPropertyValue('--th-x')) + box.left + parseFloat(cs.borderLeftWidth) - num.left)
            + Math.abs(parseFloat(n.style.getPropertyValue('--th-y')) + box.top + parseFloat(cs.borderTopWidth) - num.top);
    });
    expect(await off()).toBeLessThanOrEqual(1);
    await strip.locator('.wk-day').nth(0).tap();
    await expect(strip.locator('.wk-day').nth(0)).toHaveAttribute('aria-pressed', 'true');
    await expect.poll(off).toBeLessThanOrEqual(1);
    expect(await strip.locator('[aria-pressed="true"] .wk-num').evaluate(n => getComputedStyle(n).backgroundColor)).toBe('rgba(0, 0, 0, 0)');
});

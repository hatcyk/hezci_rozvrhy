// Horní lišta bez světlých obrysů (návrh G, kolo 4 úkol 3, ZADANI-kolo4): v tmavém motivu na počítači
// (Týden) mají tlačítka lišty výplň #192A4F ±12 na složku a tmavou hranu, ne bílý rámeček. Měří se vypočtený
// styl (výplň je neprůhledná, takže se nemíchá s oblohou). Fokus zůstává zlatý (to hlídá focus-order.spec.js).
const { test, expect } = require('./support/fixtures');

const WANT = [25, 42, 79]; // #192A4F, reference #182A4F – #1A2B50
const TOL = 12;
const CONTROLS = ['#layoutSeg', '.tt-sched', '#todayBtn', '#prevBtn', '#nextBtn', '#settingsToggle', '#notificationBell'];

test.describe('Horní lišta bez světlých obrysů (tmavý motiv, počítač)', () => {
    test('ovládání lišty má výplň #192A4F ±12 a tmavou hranu, bez bílého rámečku', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'jen počítač: segmenty Stálý/Aktuální/Příští jsou na počítači v liště');
        await page.setViewportSize({ width: 1558, height: 1010 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const styles = await page.evaluate((sels) => sels.map((s) => {
            const el = document.querySelector(s);
            if (!el) return { s, missing: true };
            const cs = getComputedStyle(el);
            return { s, bg: cs.backgroundColor, edge: cs.borderTopColor, shadow: cs.boxShadow };
        }), CONTROLS);
        const rgb = (v) => v.match(/[\d.]+/g).slice(0, 3).map(Number);
        const bad = [];
        for (const st of styles) {
            if (st.missing) { bad.push(`${st.s}: chybí`); continue; }
            const bg = rgb(st.bg);
            const d = Math.max(...WANT.map((w, c) => Math.abs(bg[c] - w)));
            if (d > TOL) bad.push(`${st.s}: výplň ${st.bg} (rozdíl ${d})`);
            const edge = rgb(st.edge);
            if (Math.min(...edge) > 60) bad.push(`${st.s}: světlý obrys ${st.edge}`);
        }
        expect(bad, bad.join('\n')).toEqual([]);
    });

    test('rozvrh je na počítači jen nápis: bez výplně, obrysu a stínu', async ({ page, app, isMobile }) => {
        test.skip(isMobile, 'mobil má tlačítko rozvrhu');
        await page.setViewportSize({ width: 1440, height: 900 });
        await app.open('/', { theme: 'dark', layout: 'week-view' });
        await app.timetableReady();
        const st = await page.locator('#whoStatic').evaluate((el) => {
            const cs = getComputedStyle(el);
            return { bg: cs.backgroundColor, border: cs.borderTopColor, shadow: cs.boxShadow, tag: el.tagName, role: el.getAttribute('role') };
        });
        expect(st.tag).toBe('P');
        expect(st.role).toBeNull();
        expect(st.bg).toBe('rgba(0, 0, 0, 0)');
        expect(st.border).toBe('rgba(0, 0, 0, 0)');
        expect(st.shadow).toBe('none');
    });
});

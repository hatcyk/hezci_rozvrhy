// Měření výkonu na telefonu (390 × 844): přepočty stylů a rozložení
// přes CDP Performance (CPU 4×). Živé pozadí je vypnuté (statické): pásy by přidávaly přepočty v každém snímku
// a zkreslily rozdíly mezi scénáři. Běží jen se štítkem @vykon (npm run test:e2e:vykon, E2E_VYKON=1, jeden worker).
// Výsledky se vypíšou do konzole a uloží do test-results/vykon-mobil.json (VYKON_LABEL označí běh, např. pred).
//  (a) 20 událostí window resize se stejnou šířkou při rolování Přehledu (lišta Safari) – proti rolování bez nich;
//  (b) otevřené hledání a 20 událostí atrapy visualViewport (klávesnice vyjíždí po 15 px) – přepočty na snímek;
//  (c) otevření a zavření Nastavení.
const fs = require('node:fs');
const path = require('node:path');
const { test, expect } = require('./support/fixtures');

test.setTimeout(180_000);

const COUNTERS = ['RecalcStyleCount', 'LayoutCount', 'RecalcStyleDuration', 'LayoutDuration'];
const LABEL = process.env.VYKON_LABEL || 'po';

async function metrics(cdp) {
  const { metrics: list } = await cdp.send('Performance.getMetrics');
  const m = Object.fromEntries(list.map(x => [x.name, x.value]));
  return Object.fromEntries(COUNTERS.map(k => [k, m[k] || 0]));
}
const diff = (a, b) => Object.fromEntries(COUNTERS.map(k => [k, b[k] - a[k]]));
const frames = (page, n = 2) => page.evaluate(async (n) => {
  for (let i = 0; i < n; i++) await new Promise(r => requestAnimationFrame(() => r()));
}, n);
const ms = (d) => ({ ...d, RecalcStyleDuration: +(d.RecalcStyleDuration * 1000).toFixed(2), LayoutDuration: +(d.LayoutDuration * 1000).toFixed(2) });

test.describe('Výkon na telefonu', () => {
  test.beforeEach(async ({ isMobile }) => {
    test.skip(!isMobile, 'telefon');
  });

  test('@vykon měření: rolování a resize, klávesnice, panel', async ({ page, app, context }) => {
    const cdp = await context.newCDPSession(page);
    await cdp.send('Performance.enable');
    await cdp.send('Emulation.setCPUThrottlingRate', { rate: 4 });
    await app.open('/');
    await app.timetableReady();
    await frames(page, 30); // načtení se usadí, než se začne měřit

    const out = { label: LABEL, viewport: '390x844', cpu: '4x', pozadi: 'staticke', a: {}, b: {}, c: {} };

    // (a) rolování Přehledu bez událostí a s 20 resize se stejnou šířkou
    const scrollRun = async (withResize, pauseMs = 0) => {
      await page.evaluate(() => window.scrollTo(0, 0));
      await frames(page, 2);
      const before = await metrics(cdp);
      for (let i = 0; i < 20; i++) {
        await page.evaluate((withResize) => {
          window.scrollBy(0, 8);
          if (withResize) window.dispatchEvent(new Event('resize'));
        }, withResize);
        await frames(page, 1);
        if (pauseMs) await page.waitForTimeout(pauseMs); // události odděleně (delší než 150 ms)
      }
      await frames(page, 2);
      return diff(before, await metrics(cdp));
    };
    out.a.bez_udalosti = ms(await scrollRun(false));
    out.a.s_resize = ms(await scrollRun(true));
    out.a.navic = {
      RecalcStyleCount: out.a.s_resize.RecalcStyleCount - out.a.bez_udalosti.RecalcStyleCount,
      LayoutCount: out.a.s_resize.LayoutCount - out.a.bez_udalosti.LayoutCount,
    };
    // stejné události po 200 ms: každá dostane vlastní přepočet (informativně, limit má jen výše)
    out.a.s_resize_po_200ms = ms(await scrollRun(true, 200));

    // (b) hledání otevřené, klávesnice přes atrapu visualViewport: 20 kroků po 15 px, každý v jiném snímku
    await page.evaluate(() => window.scrollTo(0, 0));
    await page.click('#searchFab');
    await expect(page.locator('#searchSheet')).toHaveAttribute('open', '');
    await page.waitForFunction(() => document.querySelector('#searchSheet').getAnimations().every(a => a.playState !== 'running'));
    await page.evaluate(() => {
      const vv = window.visualViewport;
      window.__vvH = vv.height;
      Object.defineProperty(vv, 'height', { configurable: true, get: () => window.__vvH });
    });
    await frames(page, 4);
    const steps = [];
    for (let i = 0; i < 20; i++) {
      const h = 844 - 15 * (i + 1);
      const before = await metrics(cdp);
      await page.evaluate((h) => {
        window.__vvH = h;
        window.visualViewport.dispatchEvent(new Event('resize'));
      }, h);
      await frames(page, 2);
      steps.push(diff(before, await metrics(cdp)));
    }
    const sum = (k) => steps.reduce((s, d) => s + d[k], 0);
    out.b.kroky = steps.length;
    out.b.soucet = ms(Object.fromEntries(COUNTERS.map(k => [k, sum(k)])));
    out.b.nejvice_prepoctu_na_snimek = Math.max(...steps.map(d => d.RecalcStyleCount));
    out.b.nejvice_rozlozeni_na_snimek = Math.max(...steps.map(d => d.LayoutCount));

    // burst: 10 událostí v jednom snímku, hodnota se mění (sloučení: nejvýš jeden přepočet)
    const burstBefore = await metrics(cdp);
    await page.evaluate(() => {
      for (let i = 0; i < 10; i++) {
        window.__vvH = 544 - i;
        window.visualViewport.dispatchEvent(new Event('resize'));
      }
    });
    await frames(page, 2);
    out.b.burst_10_v_jednom_snimku = ms(diff(burstBefore, await metrics(cdp)));

    // (c) Nastavení: otevření a zavření
    await page.keyboard.press('Escape');
    await expect(page.locator('#searchSheet')).not.toHaveAttribute('open', '');
    await frames(page, 4);
    const openBefore = await metrics(cdp);
    await page.click('#settingsToggle');
    await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
    await page.waitForFunction(() => document.querySelector('#settingsModal').getAnimations().every(a => a.playState !== 'running'));
    const opened = await metrics(cdp);
    await page.keyboard.press('Escape');
    await expect(page.locator('#settingsModal')).not.toHaveAttribute('open', '');
    await frames(page, 2);
    const closed = await metrics(cdp);
    out.c.otevreni = ms(diff(openBefore, opened));
    out.c.zavreni = ms(diff(opened, closed));

    // výpis a uložení (před asserty, ať se výsledek uloží i při nesplněném limitu)
    console.log(JSON.stringify(out, null, 2));
    const dir = path.join(__dirname, '..', '..', 'test-results');
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, 'vykon-mobil.json'), JSON.stringify(out, null, 2) + '\n');

    // limity z kola 7: (a) nejvýš 2 přepočty stylů navíc; (b) nejvýš 1 přepočet na snímek se změnou
    expect(out.a.navic.RecalcStyleCount, 'resize se stejnou šířkou přidá nejvýš 2 přepočty stylů').toBeLessThanOrEqual(2);
    expect(out.b.nejvice_prepoctu_na_snimek, 'nejvýš 1 přepočet stylů na snímek').toBeLessThanOrEqual(1);
    expect(out.b.burst_10_v_jednom_snimku.RecalcStyleCount, 'deset událostí v jednom snímku = nejvýš 1 přepočet').toBeLessThanOrEqual(1);
  });
});

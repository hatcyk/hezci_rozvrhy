// Změna výšky okna nesmí vypnout animaci zavření panelu (iOS posílá resize při skrytí lišty Safari
// a při klávesnici). Šířka se mění jen při přechodu přes breakpoint, tam se přechody dočasně vypnou.
const { test, expect } = require('./support/fixtures');

test.describe('Animace panelu přežije změnu výšky okna', () => {
  test('resize beze změny šířky: zavření panelu proběhne s přechodem', async ({ page, app, isMobile }) => {
    test.skip(!isMobile, 'telefon');
    await app.open('/');
    await app.timetableReady();
    await page.click('#searchFab');
    const sheet = page.locator('#searchSheet');
    await expect(sheet).toHaveAttribute('open', '');
    await page.waitForFunction(() => document.querySelector('#searchSheet').getAnimations().every(a => a.playState !== 'running'));

    const { width } = page.viewportSize();
    await page.setViewportSize({ width, height: 700 });
    await expect(page.locator('body')).not.toHaveClass(/no-transitions/);

    await page.evaluate(() => {
      window.__konecPrechodu = 0;
      document.querySelector('#searchSheet').addEventListener('transitionend', (e) => {
        if (e.target.id === 'searchSheet') window.__konecPrechodu++;
      });
    });
    await page.keyboard.press('Escape');
    await expect(sheet).not.toHaveAttribute('open', '');
    expect(await page.evaluate(() => window.__konecPrechodu), 'zavírací přechod doběhl (data-closing aspoň jeden snímek)').toBeGreaterThan(0);
  });
});

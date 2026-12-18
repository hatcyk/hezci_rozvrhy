// Kiosk (/?kiosk=changes): tabule změn pro televizi ve vestibulu.
const { test, expect, school, NOW } = require('./support/fixtures');

test.describe('Kiosk', () => {
  test.skip(({ isMobile }) => isMobile, 'kiosk je pro velkou obrazovku');

  test('tabule dneška s hodinami a průběžným čtením, změna dorazí bez obnovení', async ({ page, app }) => {
    await page.setViewportSize({ width: 1920, height: 1080 });
    await page.clock.install({ time: NOW }); // dotazování agregátů (30 s) posouvají hodiny stránky
    await app.open('/?kiosk=changes', { time: null });
    await expect(page.locator('.k-row').first()).toBeVisible();

    await expect(page.locator('#kioskView')).toBeVisible();
    await expect(page.locator('.app-container')).toBeHidden();
    await expect(page.locator('#kioskDay')).toHaveText(/dnes, středa 4\. 11\./);
    await expect(page.locator('#kioskTime')).toHaveText('8:20');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
    // jedno čtení každého ze dvou agregátů (živý odběr nahradilo dotazování)
    expect(await page.evaluate(() => ['aggregates/changes_Actual', 'aggregates/changes_Next'].map(p => window.__reads.filter(r => r === p).length))).toEqual([1, 1]);
    // Kiosk nežádá o notifikace ani nečte oblíbené
    expect(app.api.filter(c => /\/api\/(fcm|favorites)\//.test(c))).toEqual([]);

    const before = await page.locator('.k-row').count();
    const agg = JSON.parse(JSON.stringify(school.docs['aggregates/changes_Actual']));
    agg.days[2].items.push({ classId: 'C10A', className: '10.A', hour: 1, group: null, subject: 'Fyzika', teacher: 'Mgr. Olga Smyšlená', room: 'U15', kind: 'changed', description: 'Suplování: FYZ, Smyšlená Olga (MAT, Ukázková Jana)' });
    app.setDoc('aggregates/changes_Actual', agg);
    await page.clock.runFor(30_000); // další dotaz agregátu
    await expect(page.locator('.k-row')).toHaveCount(before + 1);
  });

  test('samo posouvá a tlačítko pauzy posouvání zastaví (WCAG 2.2.2)', async ({ page, app }) => {
    test.slow(); // posouvání začíná po 6s úvodní pauze (skutečný čas, ne page.clock)
    await page.setViewportSize({ width: 1280, height: 720 });
    await app.open('/?kiosk=changes');
    await expect(page.locator('.k-row').first()).toBeVisible();
    const board = page.locator('#kioskBoard');
    expect(await board.evaluate(b => b.scrollHeight - b.clientHeight), 'obsah musí přetékat').toBeGreaterThan(0);

    await expect.poll(() => board.evaluate(b => b.scrollTop), { timeout: 15_000 }).toBeGreaterThan(0);

    const pause = page.locator('#kioskPause');
    await pause.click();
    await expect(pause).toHaveAttribute('aria-pressed', 'true');
    await expect(pause).toHaveText('Spustit posouvání');
    const stopped = await board.evaluate(b => b.scrollTop);
    await page.waitForTimeout(1500);
    expect(await board.evaluate(b => b.scrollTop)).toBe(stopped);

    await pause.click();
    await expect(pause).toHaveAttribute('aria-pressed', 'false');
  });

  test('po 15:00 ukazuje zítřek; bez Wake Lock srozumitelná hláška', async ({ page, app }) => {
    await page.addInitScript(() => { delete Navigator.prototype.wakeLock; });
    await app.open('/?kiosk=changes', { time: '2026-11-04T15:30:00+01:00' });
    await expect(page.locator('#kioskDay')).toHaveText(/zítra, čtvrtek 5\. 11\./);
    await expect(page.locator('#kioskWake')).toContainText('může zhasnout');
  });
});

// Skrytá diagnostika zobrazení (Nastavení → O aplikaci): odemkne se pětinásobným ťuknutím
// na název aplikace, schová se dalším pětinásobným a zůstane po novém načtení.
const { test, expect } = require('./support/fixtures');

const NAME = '#settingsModal .set-about .set-row-title';
const BLOCK = '#settingsDiag';

async function openSettings(page, app) {
    await app.open('/');
    await app.timetableReady();
    await page.click('#settingsToggle');
    await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
    await page.waitForFunction(() => document.querySelector('#settingsModal').getAnimations({ subtree: true }).every(a => a.playState !== 'running'));
}

async function tap(page, times) {
    for (let i = 0; i < times; i++) await page.locator(NAME).click();
}

test.describe('Diagnostika zobrazení v Nastavení', () => {
    test('je skrytá; po pěti ťuknutích na název aplikace se zobrazí a po dalších pěti zmizí', async ({ page, app }) => {
        await openSettings(page, app);
        const block = page.locator(BLOCK);
        await expect(block).toBeHidden();

        await tap(page, 4);
        await expect(block).toBeHidden();
        await tap(page, 1);
        await expect(block).toBeVisible();
        await expect(block).toContainText('Výška okna (innerHeight)');
        await expect(block).toContainText('Bezpečná oblast dole');
        await expect(block).toContainText('--vv-h');

        await tap(page, 5);
        await expect(block).toBeHidden();
    });

    test('zapamatované zobrazení přežije nové načtení; údaje se přepočítají při změně velikosti okna', async ({ page, app }) => {
        await openSettings(page, app);
        await tap(page, 5);
        await expect(page.locator(BLOCK)).toBeVisible();
        const row = () => page.locator(BLOCK).locator('.set-diag-row', { hasText: 'Výška okna (innerHeight)' }).locator('.set-row-value');
        const before = await row().textContent();
        await page.setViewportSize({ width: 390, height: 700 });
        await expect(row()).toHaveText('700');
        expect(before).not.toBe('700');

        await app.open('/');
        await app.timetableReady();
        await page.click('#settingsToggle');
        await expect(page.locator(BLOCK)).toBeVisible();
    });
});

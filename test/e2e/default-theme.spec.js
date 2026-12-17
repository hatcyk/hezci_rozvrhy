// Výchozí motiv: nová návštěva bez uložené volby je tmavá (i ve dne a se světlým systémem).
// Uložená volba se nemění: „light“ zůstane světlá, „system“ (volba Systém v Nastavení) se řídí systémem.
const { test, expect } = require('./support/fixtures');

const DAY = '2026-11-04T10:00:00+01:00';
/** Aktivní položka navigace je v tmavém motivu modrá pilulka #1051D2 (nav-active.spec.js). */
const DARK_NAV_ON = 'rgb(16, 81, 210)';

test.describe('Výchozí motiv', () => {
    test('nová návštěva bez uložené volby je tmavá v 10:00, i když systém hlásí světlý', async ({ page, app, isMobile }) => {
        await app.open('/', { theme: null, system: 'light', time: DAY });
        await app.timetableReady();
        await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
        // plochu vybrané záložky nese na mobilu kapka .vn-pill
        await expect(page.locator(isMobile ? '#viewNav .vn-pill' : '#viewNav a[aria-current]')).toHaveCSS('background-color', DARK_NAV_ON);
    });

    test('nová návštěva v Nastavení ukazuje Tmavý a Systém není vybraný', async ({ page, app, isMobile }) => {
        await app.open('/', { theme: null, system: 'light', time: DAY });
        await app.timetableReady();
        await page.click('#settingsToggle');
        await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
        await expect(page.locator('#settingsThemeMode [data-theme-mode="dark"]')).toHaveAttribute('aria-pressed', 'true');
        await expect(page.locator('#settingsThemeMode [data-theme-mode="system"]')).toHaveAttribute('aria-pressed', 'false');
    });

    test('uložená světlá volba zůstane světlá v 10:00, i když systém je tmavý', async ({ page, app }) => {
        await app.open('/', { theme: null, system: 'dark', time: DAY, storage: { theme: 'light' } });
        await app.timetableReady();
        await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
    });

    test('uložená tmavá volba zůstane tmavá, i když systém je světlý', async ({ page, app }) => {
        await app.open('/', { theme: null, system: 'light', time: DAY, storage: { theme: 'dark' } });
        await app.timetableReady();
        await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
    });

    test('volba Systém (uložená jako „system“) se řídí systémem', async ({ page, app }) => {
        await app.open('/', { theme: null, system: 'light', time: DAY, storage: { theme: 'system' } });
        await app.timetableReady();
        await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
    });

    test('volba Systém se tmavým systémem chová jako tmavá', async ({ page, app }) => {
        await app.open('/', { theme: null, system: 'dark', time: DAY, storage: { theme: 'system' } });
        await app.timetableReady();
        await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
    });
});

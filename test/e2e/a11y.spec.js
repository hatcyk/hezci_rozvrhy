// Automatický audit přístupnosti (axe-core, WCAG 2.2 A/AA) v obou motivech.
// Automat najde jen část problémů – ruční kontrola se čtečkou a zoomem zůstává.
const { test, expect, axeViolations, LESSON } = require('./support/fixtures');

/** [název, URL, příprava stavu] */
const STATES = [
  ['rozvrh', '/', async (page, app) => { await app.timetableReady(); }],
  ['detail hodiny', '/', async (page, app) => {
    await app.timetableReady();
    await page.locator(LESSON).filter({ visible: true }).first().click();
    await expect(page.locator('#lessonModal')).toHaveAttribute('open', '');
  }],
  ['detail změněné hodiny (původně → nyní)', '/', async (page, app) => {
    await app.timetableReady();
    await page.locator(LESSON).filter({ visible: true }).and(page.locator('[data-changed="true"]')).first().click();
    await expect(page.locator('#modalDiff')).toBeVisible();
  }],
  ['jen změny', '/', async (page, app, isMobile) => {
    await app.timetableReady();
    await app.openDay(isMobile);
    await page.click('#onlyChangesBtn');
    await expect(page.locator('.oc-day').first()).toBeVisible();
  }],
  ['nastavení / notifikace', '/', async (page, app, isMobile) => {
    await app.timetableReady();
    await page.click(isMobile ? '#settingsToggle' : '#notificationBell');
    await expect(page.locator(isMobile ? '#settingsModal' : '#notificationModal')).toHaveAttribute('open', '');
  }],
  ['do kalendáře', '/', async (page, app) => {
    await app.timetableReady();
    await page.click('#moreBtn');
    await page.click('#calendarBtn');
    await expect(page.locator('#calendarModal')).toHaveAttribute('open', '');
  }],
  ['den (časová osa)', '/', async (page, app, isMobile) => {
    await app.timetableReady();
    await app.openDay(isMobile);
    if (!isMobile) await page.click('#layoutSeg [data-layout="day"]');
    await expect(page.locator('.tl .nowline')).toBeVisible();
  }],
  ['seznam a karty (mobil) / týden (počítač)', '/', async (page, app, isMobile) => {
    await app.timetableReady();
    if (!isMobile) { await expect(page.locator('.wg-col').first()).toBeVisible(); return; }
    await page.evaluate(() => localStorage.setItem('layoutMode', 'card-view'));
    await page.reload();
    await app.timetableReady();
    await app.openDay(true);
    await expect(page.locator('.card').first()).toBeVisible();
  }],
  ['hledání s výsledky', '/', async (page, app, isMobile) => {
    await app.timetableReady();
    await (isMobile ? page.click('#valueDropdownTrigger') : page.locator('#searchInput').focus()); // počítač: hledání je v panelu
    await page.keyboard.type('a');
    await expect(page.locator('#searchResults .sr-row').first()).toBeVisible();
  }],
  ['nabídka „⋯“', '/', async (page, app) => {
    await app.timetableReady();
    await page.click('#moreBtn');
    await expect(page.locator('#moreMenu')).toBeVisible();
  }],
  ['změny', '/?view=changes', async (page) => { await expect(page.locator('#changesList tbody tr').first()).toBeVisible(); }],
  ['volné učebny', '/?view=rooms', async (page) => { await expect(page.locator('#roomsResult .room-link').first()).toBeVisible(); }],
  ['společné volno', '/?view=common&with=Teacher:T1,Class:C2A', async (page) => { await expect(page.locator('.common-summary li').first()).toBeVisible(); }],
];

test.describe('Přístupnost (axe)', () => {
  for (const theme of ['dark', 'light']) {
    for (const [name, url, prepare] of STATES) {
      test(`${name} – ${theme === 'dark' ? 'tmavý' : 'světlý'} motiv: 0 porušení`, async ({ page, app, isMobile }) => {
        await app.open(url, { theme });
        await prepare(page, app, isMobile);
        expect(await axeViolations(page)).toEqual([]);
      });
    }
  }

  // Panel Upozornění (notifications-modal.js): každý krok a stav doručení zvlášť
  const entry = (t, scheduleType) => ({ ...t, scheduleType, groupFilters: [], notificationTypes: { changes: { lesson_removed: true, substitution: true, room_change: true, lesson_added: false, subject_change: false }, reminders: {} } });
  const WATCHED = ['Actual', 'Next'].flatMap(w => [entry({ type: 'Teacher', id: 'T1', name: 'Mgr. Jana Ukázková' }, w), entry({ type: 'Class', id: 'C2A', name: '2.A' }, w)]);
  /** [název, oprávnění prohlížeče, sledované rozvrhy, krok] */
  const PANEL = [
    ['seznam', 'granted', WATCHED, async () => {}],
    ['prázdný', 'default', null, async (panel) => { await expect(panel.getByText('Zatím nic nesledujete')).toBeVisible(); }],
    ['přidat rozvrh s výsledky', 'granted', WATCHED, async (panel, page) => {
      await panel.getByRole('button', { name: 'Přidat rozvrh' }).click();
      await page.keyboard.type('ukáz');
      await expect(panel.locator('#notifResults .sr-pick')).toHaveCount(1);
    }],
    ['detail rozvrhu s připomínkou a skupinami', 'granted', WATCHED, async (panel) => {
      await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
      await expect(panel.locator('.ntf-chip').first()).toBeVisible();
      await panel.getByRole('switch', { name: 'Připomenout 5 minut předem' }).click();
      await expect(panel.locator('.ntf-preview')).toBeVisible();
    }],
    ['zablokováno s návodem', 'denied', WATCHED, async (panel) => { await panel.getByText('Návod pro jiné zařízení').click(); }],
    ['zapnuto, ale tady nepovoleno', 'default', WATCHED, async (panel) => { await expect(panel.getByRole('button', { name: 'Povolit tady' })).toBeVisible(); }],
  ];
  for (const theme of ['dark', 'light']) {
    for (const [name, permission, watched, prepare] of PANEL) {
      test(`Upozornění: ${name} – ${theme === 'dark' ? 'tmavý' : 'světlý'} motiv: 0 porušení`, async ({ page, app, isMobile }) => {
        await page.route('**/api/fcm/preferences/*', (route) => (watched
          ? route.fulfill({ json: { watchedTimetables: watched, notificationsEnabled: true, hasTokens: true } })
          : route.fulfill({ status: 404, json: {} })));
        await page.route('**/api/fcm/update-preferences', (route) => route.fulfill({ json: { success: true } }));
        await page.route('**/api/groups/*', (route) => route.fulfill({ json: { groups: ['1.sk', '2.sk'] } }));
        await app.open('/', { theme, push: { permission } });
        await app.timetableReady();
        if (isMobile) { await page.click('#moreBtn'); await page.click('#notifMenuBtn'); } else await page.click('#notificationBell');
        const panel = page.locator('#notificationModal');
        await expect(panel).toHaveAttribute('open', '');
        await prepare(panel, page);
        expect(await axeViolations(page)).toEqual([]);
      });
    }
  }

  test('kiosk: 0 porušení', async ({ page, app, isMobile }) => {
    test.skip(isMobile, 'kiosk je pro velkou obrazovku');
    await page.setViewportSize({ width: 1920, height: 1080 });
    await app.open('/?kiosk=changes');
    await expect(page.locator('.k-row').first()).toBeVisible();
    expect(await axeViolations(page)).toEqual([]);
  });
});

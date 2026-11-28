// Nastavení upozornění, které server neuloží (429 z limitu zápisů, výpadek):
// panel se vrátí do uloženého stavu a toast řekne česky, že se změna
// neuložila. Dřív zůstal přepnutý a uživatel si myslel, že je uloženo.
const { test, expect } = require('./support/fixtures');

const LIMIT = { error: 'Příliš mnoho změn nastavení upozornění, zkuste to později.', retryAfterSec: 300 };
const NOT_SAVED = /Změna nastavení upozornění se neuložila/;

/** Sledovaný rozvrh, jak ho vrací GET /api/fcm/preferences. */
const watched = (scheduleType) => ({
  type: 'Class', id: 'C2A', name: '2.A', scheduleType, groupFilters: [],
  notificationTypes: {
    changes: { lesson_removed: true, substitution: true, room_change: true, lesson_added: false, subject_change: false },
    reminders: { next_lesson_room: false, next_lesson_teacher: false, next_lesson_subject: false },
  },
});

test.describe('Nastavení upozornění, které se neuloží', () => {
  /** Odpovědi serveru na čtení a zápis předvoleb; zápis vrací `save`. */
  async function server(page, { preferences = null, save }) {
    const writes = [];
    await page.route('**/api/fcm/preferences/*', (route) => (preferences
      ? route.fulfill({ json: preferences })
      : route.fulfill({ status: 404, json: { error: 'v e2e testu není' } })));
    await page.route('**/api/fcm/update-preferences', (route) => {
      writes.push(route.request().postDataJSON());
      return route.fulfill(save);
    });
    // první přidaný rozvrh zároveň zapne upozornění (token se uloží)
    await page.route('**/api/fcm/subscribe', (route) => route.fulfill({ json: { success: true } }));
    return writes;
  }

  async function openSheet(page, app, isMobile) {
    await app.open('/', { push: { permission: 'granted' } });
    await app.timetableReady();
    if (isMobile) {
      await page.click('#moreBtn');
      await page.click('#notifMenuBtn');
    } else {
      await page.click('#notificationBell');
    }
    await expect(page.locator('#notificationModal')).toHaveAttribute('open', '');
    return page.locator('#notificationModal');
  }

  test('přidání rozvrhu z hledání (429): karta zmizí, toast řekne proč', async ({ page, app, isMobile }) => {
    const writes = await server(page, { save: { status: 429, json: LIMIT, headers: { 'Retry-After': '300' } } });
    const panel = await openSheet(page, app, isMobile);
    await panel.getByRole('button', { name: 'Vybrat jiný rozvrh' }).click();
    await panel.getByRole('button', { name: '1.A třída přidat ke sledovaným' }).click();
    const toast = page.locator('.toast').filter({ hasText: NOT_SAVED });
    await expect(toast).toBeVisible();
    await expect(toast).toContainText('Příliš mnoho změn nastavení upozornění, zkuste to později. Znovu to půjde zhruba za 5 min.');
    expect(writes).toHaveLength(1);
    expect(writes[0].watchedTimetables.map(e => `${e.id}/${e.scheduleType}`)).toEqual(['C1A/Actual', 'C1A/Next']);
    // ani stav aplikace si nemyslí, že se rozvrh sleduje
    await expect(panel.getByRole('button', { name: /^Třída 1\.A / })).toHaveCount(0);
    await expect(panel.getByText('Zatím nic nesledujete')).toBeVisible();
    await expect(page.locator('#notifStatusDesc')).toHaveText('Zapnuto · zatím nic nehlídáme');
  });

  test('přepínač druhu upozornění (výpadek serveru): vrátí se, jeden zápis se změnou v obou týdnech', async ({ page, app, isMobile }) => {
    const writes = await server(page, {
      preferences: { watchedTimetables: [watched('Actual'), watched('Next')], notificationsEnabled: false, hasTokens: false },
      save: { status: 503, contentType: 'text/html', body: '<html>Service Unavailable</html>' },
    });
    const panel = await openSheet(page, app, isMobile);
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    const substitution = panel.getByRole('switch', { name: 'Suplování' });
    await expect(substitution).toBeChecked();
    await substitution.click();
    const toast = page.locator('.toast').filter({ hasText: NOT_SAVED });
    await expect(toast).toBeVisible();
    await expect(toast).not.toContainText(/Failed|Server refused/);
    expect(writes).toHaveLength(1);
    // jeden přepínač = oba týdny v jednom zápisu (dřív dvě karty a dva zápisy)
    expect(writes[0].watchedTimetables.map(e => e.notificationTypes.changes.substitution), 'odeslaná změna').toEqual([false, false]);
    await expect(substitution, 'vrácený přepínač').toBeChecked();
    await expect(substitution, 'fokus zůstal na přepínači').toBeFocused();
  });

  test('uložení, které projde, toast neukáže a karta zůstane', async ({ page, app, isMobile }) => {
    const writes = await server(page, { save: { json: { success: true } } });
    const panel = await openSheet(page, app, isMobile);
    await panel.getByRole('button', { name: 'Vybrat jiný rozvrh' }).click();
    await panel.getByRole('button', { name: '1.A třída přidat ke sledovaným' }).click();
    await expect.poll(() => writes.length).toBe(1);
    await expect(panel.getByRole('button', { name: /^Třída 1\.A / })).toBeVisible();
    await expect(page.locator('.toast').filter({ hasText: NOT_SAVED })).toHaveCount(0);
  });
});

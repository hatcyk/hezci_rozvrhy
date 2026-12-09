// Volné učebny (agregát freeRooms, smlouva S3) a Společné volno (výpočet
// z rozvrhů vybraných vyučujících a tříd).
const { test, expect, axeViolations } = require('./support/fixtures');

const slotTitles = (page) => page.locator('.rooms-slot-title');

test.describe('Volné učebny', () => {
  test('během 1. hodiny ukáže „Teď“ a „Další hodina“ s poznámkou o rezervacích', async ({ page, app }) => {
    await app.open('/?view=rooms');
    await expect(slotTitles(page)).toHaveCount(2);
    await expect(slotTitles(page).nth(0)).toHaveText(/^Teď.*1\. hodina/s);
    await expect(slotTitles(page).nth(1)).toHaveText(/^Další hodina.*2\. hodina/s);
    await expect(page.locator('#roomsNow')).toHaveAttribute('aria-pressed', 'true');
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible();
    await expect(page.locator('#roomsView p.view-note')).toContainText('rozvrhu');
  });

  test('skrytí přes Upravit seznam přežije obnovení stránky, fokus zůstane v seznamu úprav', async ({ page, app }) => {
    await app.open('/?view=rooms');
    const first = page.locator('#roomsResult .room-link').first();
    const id = await first.getAttribute('data-room');
    await page.click('#roomsEdit');
    await expect(page.locator('#roomsEdit')).toHaveAttribute('aria-pressed', 'true');
    await page.click(`#roomsResult button.room-hide[data-room="${id}"]`);

    await expect(page.locator(`#roomsResult [data-room="${id}"]`)).toHaveCount(0);
    await expect(page.locator('#roomsHiddenCount')).toHaveText('1');
    await expect(page.locator('#roomsResult button.room-hide').first()).toBeFocused();
    expect(await page.evaluate(() => localStorage.getItem('hiddenRooms'))).toBe(JSON.stringify([id]));

    await page.reload();
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible();
    await expect(page.locator(`#roomsResult .room-link[data-room="${id}"]`)).toHaveCount(0);
  });

  test('Upravit seznam: hláška nahoře, Hotovo ukončí, mimo úpravy žádný přepínač Skrýt', async ({ page, app }) => {
    await app.open('/?view=rooms');
    await expect(page.locator('#roomsResult .room-hide')).toHaveCount(0);
    await expect(page.locator('#roomsEditBar')).toBeHidden();
    await page.click('#roomsEdit');
    await expect(page.locator('#roomsEditBar')).toContainText('Vyberte učebny, které nechcete vidět');
    const hide = page.locator('#roomsResult button.room-hide').first();
    await expect(hide).toHaveAttribute('aria-label', /^Skrýt .+/);
    await expect(hide).toHaveText(/Skrýt/);
    await page.click('#roomsEditDone');
    await expect(page.locator('#roomsEdit')).toHaveAttribute('aria-pressed', 'false');
    await expect(page.locator('#roomsEdit')).toBeFocused();
    await expect(page.locator('#roomsEditBar')).toBeHidden();
    await expect(page.locator('#roomsResult .room-hide')).toHaveCount(0);
  });

  test('vzhled: nadpis slotu s hodinou a časem, počet volných vpravo, „volná do …“ na dlaždici, žádné „Teď volné“', async ({ page, app }) => {
    await app.open('/?view=rooms');
    await expect(page.locator('#roomsLead')).toHaveCount(0);
    await expect(slotTitles(page).first()).toHaveText(/^Teď · 1\. hodina \d{1,2}:\d{2}–\d{1,2}:\d{2}$/);
    await expect(page.locator('#roomsResult .chg-count').first()).toHaveText(/^\d+ (volná|volné|volných)$/);
    await expect(page.locator('#roomsResult .room-until').first()).toHaveText(/^(volná do|jen tuto hodinu)/);
    await expect(page.locator('#roomsResult .room-code').first()).toBeVisible();
    await expect(page.locator('#roomsResult .room-link').first()).toHaveAttribute('data-room', /.+/);
  });

  test('výběr dne a hodiny se propíše do adresy, proklik otevře rozvrh učebny a Zpět vrátí pohled', async ({ page, app }) => {
    await app.open('/?view=rooms');
    await expect(slotTitles(page).first()).toBeVisible();
    await page.selectOption('#roomsDay', '2026-11-05');
    await page.selectOption('#roomsHour', '4');
    await expect(page).toHaveURL(/date=2026-11-05/);
    await expect(page).toHaveURL(/hour=4/);
    await expect(slotTitles(page).first()).toHaveText(/Vybraná hodina.*4\. hodina/s);

    const link = page.locator('#roomsResult .room-link').first();
    const name = (await link.locator('.room-code').innerText()).trim();
    await link.click();
    await app.timetableReady(name);
    // Návrh G nemá typové záložky (typy řeší hledání): otevřený rozvrh je rozvrh učebny
    expect(await page.evaluate(() => localStorage.getItem('selectedType'))).toBe('Room');

    await page.goBack();
    await expect.poll(() => page.evaluate(() => document.documentElement.dataset.view)).toBe('rooms');
  });

  test('v pátek odpoledne nabídne pondělí příštího týdne', async ({ page, app }) => {
    await app.open('/?view=rooms', { time: '2026-11-06T16:30:00+01:00' });
    await expect(slotTitles(page).first()).toHaveText(/Příští školní den.*pondělí 9\. 11\./s);
  });
});

test.describe('Volné učebny: načítání a snímky', () => {
  const CACHE = (app, id) => JSON.stringify({ data: app.school.docs[`aggregates/${id}`], timestamp: Date.parse('2026-11-04T07:00:00+01:00'), ttl: 600000 });

  test('bez uložené kopie a s nedoběhlým čtením: do 11 s chybový stav s Zkusit znovu, ne skeleton', async ({ page, app }) => {
    await app.open('/?view=rooms', { stalled: ['aggregates/freeRooms_Actual', 'aggregates/freeRooms_Next'] });
    await expect(page.locator('#roomsResult [data-rooms-retry]')).toBeVisible({ timeout: 11_000 });
    await expect(page.locator('#roomsResult')).toContainText('vypršel časový limit');
    await expect(page.locator('#roomsResult .g-skel')).toHaveCount(0);
    await expect(page.locator('#roomsResult')).toHaveAttribute('aria-busy', 'false');
    await expect(page.locator('#roomsDay')).toBeDisabled();
  });

  test('čtení odmítnuto: chybový stav s důvodem a Zkusit znovu', async ({ page, app }) => {
    await app.open('/?view=rooms', { denied: ['aggregates/freeRooms_Actual', 'aggregates/freeRooms_Next'] });
    await expect(page.locator('#roomsResult')).toContainText('Volné učebny se nepodařilo načíst');
    await expect(page.locator('#roomsResult')).toContainText('permission-denied');
    await expect(page.locator('#roomsResult [data-rooms-retry]')).toBeVisible();
  });

  test('uložená kopie a nedoběhlé čtení: ukáže se kopie s poznámkou o stáří', async ({ page, app }) => {
    await app.open('/?view=rooms', {
      stalled: ['aggregates/freeRooms_Actual', 'aggregates/freeRooms_Next'],
      storage: { bakalari_cache_aggregate_freeRooms_Actual: CACHE(app, 'freeRooms_Actual'), bakalari_cache_aggregate_freeRooms_Next: CACHE(app, 'freeRooms_Next') },
    });
    await expect(slotTitles(page).first()).toBeVisible();
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible();
    // čtení nedoběhlo: kopie zůstane, ale je to selhání, které se dá zkusit znovu
    await expect(page.locator('#roomsNotice')).toContainText('Nepodařilo se načíst nová data', { timeout: 11_000 });
    await expect(page.locator('#roomsNotice [data-rooms-retry]')).toBeVisible({ timeout: 11_000 });
  });

  test('poškozený agregát (free není objekt): chybový stav, ne skeleton', async ({ page, app }) => {
    await app.open('/?view=rooms', {
      docs: { 'aggregates/freeRooms_Actual': { free: null }, 'aggregates/freeRooms_Next': { free: null } },
    });
    await expect(page.locator('#roomsResult')).toContainText('poškozená data');
    await expect(page.locator('#roomsResult [data-rooms-retry]')).toBeVisible();
    await expect(page.locator('#roomsResult .g-skel')).toHaveCount(0);
  });

  test('jeden agregát poškozený: druhý se ukáže a nad seznamem je hláška s Zkusit znovu', async ({ page, app }) => {
    await app.open('/?view=rooms', { docs: { 'aggregates/freeRooms_Next': { free: null } } });
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible();
    await expect(page.locator('#roomsNotice')).toContainText('poškozená data');
    await expect(page.locator('#roomsNotice [data-rooms-retry]')).toBeVisible();
  });

  // Snímky pro kontrolu vzhledu (test-results/k6-rooms-<projekt>-*.png; projekt mobil = 390×844, desktop = 1440×900)
  test('snímek: data a režim úprav', async ({ page, app }, testInfo) => {
    const project = testInfo.project.name;
    await app.open('/?view=rooms');
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible();
    await expect(page.locator('#roomsFreshness')).not.toBeEmpty();
    await page.screenshot({ path: `test-results/k6-rooms-${project}-data.png`, fullPage: true });
    await page.click('#roomsEdit');
    await expect(page.locator('#roomsEditBar')).toBeVisible();
    await page.screenshot({ path: `test-results/k6-rooms-${project}-upravit.png`, fullPage: true });
  });

  test('snímek: chybový stav', async ({ page, app }, testInfo) => {
    await app.open('/?view=rooms', { stalled: ['aggregates/freeRooms_Actual', 'aggregates/freeRooms_Next'] });
    await expect(page.locator('#roomsResult [data-rooms-retry]')).toBeVisible({ timeout: 11_000 });
    await page.screenshot({ path: `test-results/k6-rooms-${testInfo.project.name}-chyba.png`, fullPage: true });
  });
});

test.describe('Volné učebny: start aplikace', () => {
  const CACHE = (app, id) => JSON.stringify({ data: app.school.docs[`aggregates/${id}`], timestamp: Date.parse('2026-11-04T07:00:00+01:00'), ttl: 600000 });

  test('zaseknuté přihlášení: uložená kopie je vidět do 2 s', async ({ page, app }) => {
    await app.open('/?view=rooms', {
      requireSignIn: true,
      slow: { signIn: 'hang' },
      storage: { bakalari_cache_aggregate_freeRooms_Actual: CACHE(app, 'freeRooms_Actual'), bakalari_cache_aggregate_freeRooms_Next: CACHE(app, 'freeRooms_Next') },
    });
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible({ timeout: 2_000 });
  });

  test('zaseknuté přihlášení bez kopie: do 11 s chybový stav se Zkusit znovu, ne prázdno a ne skeleton', async ({ page, app }) => {
    await app.open('/?view=rooms', { requireSignIn: true, slow: { signIn: 'hang' } });
    await expect(page.locator('#roomsResult [data-rooms-retry]')).toBeVisible({ timeout: 11_000 });
    await expect(page.locator('#roomsResult .g-skel')).toHaveCount(0);
    await expect(page.locator('#roomsResult')).not.toBeEmpty();
  });

  test('zaseknutý /api/status nebrzdí dlaždice', async ({ page, app }) => {
    await page.route('**/api/status', () => {}); // odpověď nikdy nepřijde
    await app.open('/?view=rooms');
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible({ timeout: 2_000 });
  });

  test('klik na Volné učebny během startu (pomalé definice) přepne pohled bez znovunačtení a zůstane tam', async ({ page, app }) => {
    await app.open('/', { slow: { 'definitions/current': 3000 } });
    await page.waitForTimeout(1_500); // router se připojuje během startu, než se čeká na definice
    await page.evaluate(() => { window.__marker = 'stay'; });
    await page.click('#viewNav a[data-view="rooms"]');
    await expect(page.locator('html')).toHaveAttribute('data-view', 'rooms');
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible();
    expect(await page.evaluate(() => window.__marker)).toBe('stay');
    await page.waitForTimeout(4_000); // start dokončí (definice přišly)
    await expect(page.locator('html')).toHaveAttribute('data-view', 'rooms');
    await expect(page.locator('#roomsView')).toBeVisible();
    expect(await page.evaluate(() => window.__marker)).toBe('stay');
  });

  test('režim úprav ve světlém motivu: fokus na první Skrýt a axe bez porušení', async ({ page, app }) => {
    await app.open('/?view=rooms', { theme: 'light' });
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible();
    await page.click('#roomsEdit');
    await expect(page.locator('#roomsResult button.room-hide').first()).toBeFocused();
    expect(await axeViolations(page)).toEqual([]);
  });
});

test.describe('Společné volno', () => {
  test('odkaz se 3 vybranými spočítá volné hodiny', async ({ page, app }) => {
    await app.open('/?view=common&with=Teacher:T1,Teacher:T3,Class:C2A');
    await expect(page.locator('#commonChosen .chip')).toHaveCount(3);
    await expect(page.locator('#commonStatus')).toContainText('hodin');
    expect(await page.locator('.cg-cell.is-free, .cg-cell.is-ideal').count()).toBeGreaterThan(0);
    await expect(page.locator('.common-summary li').first()).toBeVisible();
  });

  test('výběr přes seznam, stálý rozvrh, odebrání vrátí fokus na výběr', async ({ page, app }) => {
    await app.open('/?view=common');
    await expect(page.locator('#commonPick')).toBeVisible();
    await page.selectOption('#commonPick', 'Teacher:T2');
    await page.click('#commonAdd');
    await page.selectOption('#commonPick', 'Class:C1A');
    await page.click('#commonAdd');
    await expect(page.locator('#commonChosen .chip')).toHaveCount(2);
    await expect(page).toHaveURL(/with=(Teacher%3AT2%2CClass%3AC1A|Teacher:T2,Class:C1A)/);

    await page.click('#commonWeek [data-week="permanent"]');
    await expect(page).toHaveURL(/week=permanent/);
    await expect(page.locator('#commonStatus')).toContainText(/podle stálého rozvrhu/i);

    await page.locator('#commonChosen .chip-remove').first().click();
    await expect(page.locator('#commonChosen .chip')).toHaveCount(1);
    await expect(page.locator('#commonPick')).toBeFocused();
    await expect(page.locator('#commonStatus')).toContainText('ještě');
  });
});

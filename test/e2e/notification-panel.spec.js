// Panel Upozornění (koncept A, mock-upozorneni/NAVRH.md): úlohy z analýzy na
// skutečném panelu se syntetickou školou. Server (GET/POST /api/fcm/*) i Web Push
// (oprávnění, service worker, token) jsou atrapy; kontroluje se, co panel ukáže,
// kam dá fokus, co ohlásí čtečce a co přesně zapíše (API se nemění).
const { test, expect } = require('./support/fixtures');

const CHANGES = { lesson_removed: true, substitution: true, room_change: true, lesson_added: false, subject_change: false };
const NO_REMINDERS = { next_lesson_room: false, next_lesson_teacher: false, next_lesson_subject: false };
const ALL_REMINDERS = { next_lesson_room: true, next_lesson_teacher: true, next_lesson_subject: true };
const CLASS = { type: 'Class', id: 'C2A', name: '2.A' };
const TEACHER = { type: 'Teacher', id: 'T1', name: 'Mgr. Jana Ukázková' };

/** Záznamy jednoho rozvrhu, jak je vrací GET /api/fcm/preferences (tento a příští týden). */
const watch = (t, { reminders = false, groupFilters = [], weeks = ['Actual', 'Next'], changes = {} } = {}) => weeks.map(scheduleType => ({
  ...t, scheduleType, groupFilters,
  notificationTypes: { changes: { ...CHANGES, ...changes }, reminders: reminders && scheduleType === 'Actual' ? ALL_REMINDERS : NO_REMINDERS },
}));

/** Atrapa /api/fcm/*: čtení předvoleb a zápisy (každý zápis se zaznamená). */
async function server(page, { watched = null, enabled = false, save = { json: { success: true } } } = {}) {
  const calls = { writes: [], subscribe: [], unsubscribe: [] };
  let stored = watched;
  await page.route('**/api/fcm/preferences/*', (route) => (stored
    ? route.fulfill({ json: { watchedTimetables: stored, notificationsEnabled: enabled, hasTokens: enabled } })
    : route.fulfill({ status: 404, json: { error: 'v e2e testu není' } })));
  await page.route('**/api/fcm/update-preferences', (route) => {
    const body = route.request().postDataJSON();
    calls.writes.push(body);
    if (!save.status || save.status < 400) stored = body.watchedTimetables;
    return route.fulfill(save);
  });
  await page.route('**/api/fcm/subscribe', (route) => { calls.subscribe.push(route.request().postDataJSON()); enabled = true; return route.fulfill({ json: { success: true } }); });
  await page.route('**/api/fcm/unsubscribe', (route) => { calls.unsubscribe.push(route.request().postDataJSON()); enabled = false; return route.fulfill({ json: { success: true } }); });
  return calls;
}

/** Otevře panel: na počítači zvonkem, na mobilu z nabídky „⋯“. */
async function openPanel(page, app, isMobile, opts = {}) {
  await app.open('/', opts);
  await app.timetableReady();
  if (isMobile) {
    await page.click('#moreBtn');
    await page.click('#notifMenuBtn');
  } else {
    await page.click('#notificationBell');
  }
  const panel = page.locator('#notificationModal');
  await expect(panel).toHaveAttribute('open', '');
  return panel;
}

const statusText = (panel) => panel.locator('#notifStatusDesc');
const ids = (write) => write.watchedTimetables.map(e => `${e.id}/${e.scheduleType}`);
const entryOf = (write, id, scheduleType) => write.watchedTimetables.find(e => e.id === id && e.scheduleType === scheduleType);
const live = (page) => page.locator('#notifLive');

test.describe('Panel Upozornění: úlohy', () => {
  test('1. zapnout pro svou třídu: prázdný panel → „Sledovat třídu 2.A“ → Povolit → karta a „Zapnuto“', async ({ page, app, isMobile }) => {
    const calls = await server(page);
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'default', answer: 'granted' } });
    await expect(statusText(panel)).toHaveText('Vypnuto · nejdřív vyberte rozvrh');
    await expect(panel.getByText('Zatím nic nesledujete')).toBeVisible();
    await expect(panel.getByText('Potom vás prohlížeč požádá o povolení upozornění.')).toBeVisible();
    await page.evaluate(() => { window.__pushLog.length = 0; });

    await panel.getByRole('button', { name: 'Sledovat třídu 2.A' }).click();

    const card = panel.getByRole('button', { name: /^Třída 2\.A Odpadá, suplování, jiná učebna$/ });
    await expect(card).toBeFocused();
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 1 rozvrh');
    await expect(panel.getByRole('switch', { name: 'Posílat upozornění' })).toBeChecked();
    await expect(panel.getByRole('switch', { name: 'Posílat upozornění' })).toHaveAccessibleDescription('Zapnuto · hlídáme 1 rozvrh');
    // dotaz na oprávnění přišel ve stejném kliknutí dřív než cokoli jiného (Firefox se jinak nezeptá)
    expect((await page.evaluate(() => window.__pushLog))[0]).toBe('permission');
    await expect.poll(() => calls.subscribe.length).toBe(1);
    expect(calls.subscribe[0].token).toBe('e2e-fcm-token');
    await expect.poll(() => calls.writes.length).toBe(1);
    expect(ids(calls.writes[0])).toEqual(['C2A/Actual', 'C2A/Next']);
    expect(entryOf(calls.writes[0], 'C2A', 'Next').notificationTypes).toEqual({ changes: CHANGES, reminders: NO_REMINDERS });
    await expect(page.locator('.toast').filter({ hasText: 'Sledujete: Třída 2.A' })).toBeVisible();
    await expect(live(page)).toHaveText('Upozornění zapnuta. Chodí do tohoto prohlížeče.');
    await expect(panel.getByText('Upozornění chodí jen do jednoho zařízení, do tohoto prohlížeče.', { exact: false })).toBeVisible();
    // zvonek (počítač) a nabídka „⋯“ (mobil) říkají stav slovem
    if (isMobile) await expect(page.locator('#notifMenuText')).toHaveText('Upozornění · zapnuto');
    else await expect(page.locator('#notificationBell')).toHaveAttribute('aria-label', 'Upozornění (zapnuta)');
  });

  test('1b. nový uživatel: token jde na server až po uložení rozvrhů (oba zápisy by jinak dokument založily a jeden přepsal druhý)', async ({ page, app, isMobile }) => {
    // Dokument uživatele ještě neexistuje: /update-preferences i /subscribe ho zakládají
    // celý (set), takže souběh by smazal buď sledované rozvrhy, nebo token (routes/fcm.js).
    const order = [];
    await page.route('**/api/fcm/preferences/*', (route) => route.fulfill({ status: 404, json: { error: 'v e2e testu není' } }));
    await page.route('**/api/fcm/update-preferences', async (route) => {
      order.push('prefs');
      await new Promise((r) => setTimeout(r, 2000)); // studený start serveru
      order.push('prefs done');
      return route.fulfill({ json: { success: true } });
    });
    await page.route('**/api/fcm/subscribe', (route) => { order.push('subscribe'); return route.fulfill({ json: { success: true } }); });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'default', answer: 'granted' } });
    await panel.getByRole('button', { name: 'Sledovat třídu 2.A' }).click();
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 1 rozvrh', { timeout: 10_000 });
    expect(order).toEqual(['prefs', 'prefs done', 'subscribe']);
  });

  test('2. přidat druhý rozvrh: „Přidat rozvrh“ → stejné hledání, „ukáz“ + Enter → karta vyučující, fokus na ní', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 1 rozvrh');
    await panel.getByRole('button', { name: 'Přidat rozvrh' }).click();
    await expect(panel.locator('#notifModalTitle')).toHaveText('Přidat rozvrh');
    await expect(panel).toHaveAccessibleName('Přidat rozvrh');
    const input = panel.getByRole('searchbox', { name: 'Hledat třídu nebo vyučujícího' });
    await expect(input).toBeFocused();
    // bez dotazu: třídy jako ve „Vybrat rozvrh“, sledovaná má „sledujete“, otevřená 2.A se znovu nenabízí
    await expect(panel.getByRole('heading', { name: 'Třídy' })).toBeVisible();
    await expect(panel.getByRole('heading', { name: 'Otevřený rozvrh' })).toHaveCount(0);
    await expect(panel.getByRole('button', { name: '2.A třída sledujete' })).toBeVisible();
    await expect(panel.getByRole('button', { name: '1.A třída přidat ke sledovaným' })).toBeVisible();

    await page.keyboard.type('ukáz');
    await expect(panel.locator('#notifResults .sr-pick')).toHaveCount(1);
    await expect(panel.locator('#notifSearchStatus')).toHaveText('Nalezeno 1 rozvrh.');
    await page.keyboard.press('Enter');

    const card = panel.getByRole('button', { name: /^Mgr\. Jana Ukázková Odpadá, suplování, jiná učebna$/ });
    await expect(card).toBeFocused();
    // Enter v poli nedoručil „keypress“ nové kartě: zůstáváme na seznamu
    await expect(panel.locator('#notifModalTitle')).toHaveText('Upozornění');
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 2 rozvrhy');
    await expect.poll(() => calls.writes.length).toBe(1);
    expect(ids(calls.writes[0])).toEqual(['C2A/Actual', 'C2A/Next', 'T1/Actual', 'T1/Next']);
    expect(calls.subscribe, 'už zapnuto: žádný nový dotaz ani token').toEqual([]);
  });

  test('2b. výsledek, který už sledujete, otevře nastavení toho rozvrhu', async ({ page, app, isMobile }) => {
    await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await panel.getByRole('button', { name: 'Přidat rozvrh' }).click();
    await page.keyboard.type('2.a');
    await panel.getByRole('button', { name: '2.A třída sledujete' }).click();
    await expect(panel.locator('#notifModalTitle')).toHaveText('Třída 2.A');
  });

  test('3. vypnout jen učebny: karta → „Jiná učebna“ → jeden zápis, oba týdny, ostatní druhy zůstanou', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: [...watch(CLASS), ...watch(TEACHER)], enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await expect(panel.locator('#notifModalTitle')).toBeFocused();
    await expect(panel.locator('#notifModalTitle')).toHaveText('Třída 2.A');
    const room = panel.getByRole('switch', { name: 'Jiná učebna' });
    await expect(room).toHaveAccessibleDescription('Hodina se přesune do jiné učebny');
    await expect(room).toBeChecked();
    await room.click();
    await expect(room).not.toBeChecked();
    await expect(room).toBeFocused();
    await expect.poll(() => calls.writes.length).toBe(1);
    const w = calls.writes[0];
    expect(entryOf(w, 'C2A', 'Actual').notificationTypes.changes).toEqual({ ...CHANGES, room_change: false });
    expect(entryOf(w, 'C2A', 'Next').notificationTypes.changes).toEqual({ ...CHANGES, room_change: false });
    expect(entryOf(w, 'T1', 'Actual').notificationTypes.changes).toEqual(CHANGES);

    // rychlé přepínání se sloučí do jednoho zápisu (limit 60 zápisů za 10 min); tři klepnutí
    // v jedné úloze, aby je na přetíženém stroji nerozdělila prodleva mezi příkazy testu
    const sub = panel.getByRole('switch', { name: 'Suplování' });
    await sub.evaluate((el) => { el.click(); el.click(); el.click(); });
    await expect.poll(() => calls.writes.length).toBe(2);
    await page.waitForTimeout(800);
    expect(calls.writes).toHaveLength(2);
    expect(entryOf(calls.writes[1], 'C2A', 'Next').notificationTypes.changes.substitution).toBe(false);

    await panel.getByRole('button', { name: 'Zpět na Upozornění' }).click();
    const card = panel.getByRole('button', { name: /^Třída 2\.A Odpadá$/ });
    await expect(card).toBeFocused();
  });

  test('4. připomínka 5 minut předem: jeden přepínač, ukázka zprávy, chodí jen z jednoho rozvrhu', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: [...watch(TEACHER, { reminders: true }), ...watch(CLASS)], enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await expect(panel.getByRole('button', { name: /^Mgr\. Jana Ukázková Odpadá, suplování, jiná učebna · připomínka před hodinou$/ })).toBeVisible();
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    const reminder = panel.getByRole('switch', { name: 'Připomenout 5 minut předem' });
    await expect(reminder).not.toBeChecked();
    await expect(panel.getByText('Připomínky teď chodí z rozvrhu Mgr. Jana Ukázková.', { exact: false })).toBeVisible();
    await reminder.click();
    await expect(panel.getByRole('img', { name: /^Ukázka připomínky: Za 5 minut: MAT/ })).toBeVisible();
    await expect(live(page)).toHaveText('Připomínky se přesunuly sem z rozvrhu Mgr. Jana Ukázková.');
    await expect.poll(() => calls.writes.length).toBe(1);
    const w = calls.writes[0];
    expect(entryOf(w, 'C2A', 'Actual').notificationTypes.reminders).toEqual(ALL_REMINDERS);
    expect(entryOf(w, 'C2A', 'Next').notificationTypes.reminders).toEqual(NO_REMINDERS);
    expect(entryOf(w, 'T1', 'Actual').notificationTypes.reminders).toEqual(NO_REMINDERS);
    await page.keyboard.press('Escape');
    await expect(panel.getByRole('button', { name: /^Mgr\. Jana Ukázková Odpadá, suplování, jiná učebna$/ })).toBeVisible();
    await expect(panel.getByRole('button', { name: /^Třída 2\.A .*připomínka před hodinou$/ })).toBeFocused();
  });

  test('skupiny: čipy místo rozbalovacího seznamu, poslední nejde odebrat, všechny = []', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    const g1 = panel.getByRole('button', { name: '1. skupina' });
    const g2 = panel.getByRole('button', { name: '2. skupina' });
    // [] = všechny skupiny (dřív panel psal „Žádná skupina vybrána“)
    await expect(g1).toHaveAttribute('aria-pressed', 'true');
    await expect(g2).toHaveAttribute('aria-pressed', 'true');
    await g2.click();
    await expect(g2).toHaveAttribute('aria-pressed', 'false');
    await expect(g2).toBeFocused();
    await expect.poll(() => calls.writes.length).toBe(1);
    expect(calls.writes[0].watchedTimetables.map(e => e.groupFilters)).toEqual([['1.sk'], ['1.sk']]);
    await g1.click();
    // poznámka pod čipy (stejnou větu ohlásí i živý region, proto podle id)
    await expect(panel.locator('#notifGroupsNote')).toBeVisible();
    await expect(panel.locator('#notifGroupsNote')).toContainText('Aspoň jedna skupina musí zůstat.');
    await expect(live(page)).toContainText('Aspoň jedna skupina musí zůstat.');
    await expect(g1).toHaveAttribute('aria-pressed', 'true');
    await page.keyboard.press('Escape');
    await expect(panel.getByRole('button', { name: /^Třída 2\.A Odpadá, suplování, jiná učebna · jen 1\. skupina$/ })).toBeFocused();
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await panel.getByRole('button', { name: '2. skupina' }).click();
    await expect.poll(() => calls.writes.length).toBe(2);
    expect(calls.writes[1].watchedTimetables.map(e => e.groupFilters)).toEqual([[], []]);
  });

  test('příští týden: vypnout odebere Next, karta řekne „jen tento týden“', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await panel.getByRole('switch', { name: 'Hlídat i příští týden' }).click();
    await expect.poll(() => calls.writes.length).toBe(1);
    expect(ids(calls.writes[0])).toEqual(['C2A/Actual']);
    await panel.getByRole('button', { name: 'Zpět na Upozornění' }).click();
    await expect(panel.getByRole('button', { name: /^Třída 2\.A Odpadá, suplování, jiná učebna · jen tento týden$/ })).toBeFocused();
  });

  test('přestat sledovat a „Vrátit“: karta zmizí, fokus na „Přidat rozvrh“, Vrátit ji vrátí', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: [...watch(CLASS), ...watch(TEACHER)], enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await panel.getByRole('button', { name: /^Mgr\. Jana Ukázková / }).click();
    await panel.getByRole('button', { name: 'Přestat sledovat' }).click();
    await expect(panel.getByRole('button', { name: /^Mgr\. Jana Ukázková / })).toHaveCount(0);
    await expect(panel.getByRole('button', { name: 'Přidat rozvrh' })).toBeFocused();
    await expect.poll(() => calls.writes.length).toBe(1);
    expect(ids(calls.writes[0])).toEqual(['C2A/Actual', 'C2A/Next']);
    const toast = page.locator('.toast').filter({ hasText: 'Mgr. Jana Ukázková už nesledujete.' });
    await toast.getByRole('button', { name: 'Vrátit' }).click();
    await expect(panel.getByRole('button', { name: /^Mgr\. Jana Ukázková / })).toBeFocused();
    await expect.poll(() => calls.writes.length).toBe(2);
    expect(ids(calls.writes[1])).toEqual(['C2A/Actual', 'C2A/Next', 'T1/Actual', 'T1/Next']);
    await expect(live(page)).toHaveText('Vráceno, Mgr. Jana Ukázková zase sledujete.');
  });

  test('vypnout a zapnout přepínačem „Posílat upozornění“: sledované rozvrhy zůstanou', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    const master = panel.getByRole('switch', { name: 'Posílat upozornění' });
    await expect(master).toBeChecked();
    await master.click();
    await expect(statusText(panel)).toHaveText('Vypnuto · nic vám nepřijde');
    await expect(master).not.toBeChecked();
    await expect(master).toBeFocused();
    await expect(live(page)).toHaveText('Upozornění vypnuta. Sledované rozvrhy zůstávají.');
    expect(calls.unsubscribe).toHaveLength(1);
    await expect(panel.getByRole('button', { name: /^Třída 2\.A / })).toBeVisible();
    if (!isMobile) await expect(page.locator('#notificationBell')).toHaveAttribute('aria-label', 'Upozornění (vypnuta)');
    await master.click();
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 1 rozvrh');
    expect(calls.subscribe).toHaveLength(1);
    expect(calls.writes, 'vypnutí ani zapnutí nemění sledované rozvrhy').toEqual([]);
  });
});

test.describe('Panel Upozornění: stav doručení', () => {
  test('5. zamítnuté oprávnění: „Blokováno prohlížečem“ slovem i ikonou, návod a „Zkontrolovat znovu“', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'denied' } });
    await expect(statusText(panel)).toHaveText('Blokováno prohlížečem · nic vám nepřijde');
    await expect(statusText(panel).locator('svg use')).toHaveAttribute('href', 'icons.svg#circle-x');
    await expect(panel.getByRole('switch')).toHaveCount(0);
    const steps = panel.locator('.ntf-steps li');
    await expect(steps).toHaveCount(3);
    await expect(steps.first()).toContainText('Klikněte na ikonu vlevo od adresy');
    await panel.getByText('Návod pro jiné zařízení').click();
    await expect(panel.getByText('Android (Chrome)')).toBeVisible();
    // seznam zůstává: co se hlídá, jde měnit dál
    await expect(panel.getByRole('button', { name: /^Třída 2\.A / })).toBeVisible();
    if (isMobile) await expect(page.locator('#notifMenuText')).toHaveText('Upozornění · blokováno');
    else await expect(page.locator('#notificationBell')).toHaveAttribute('aria-label', 'Upozornění (blokována prohlížečem)');

    await panel.getByRole('button', { name: 'Zkontrolovat znovu' }).click();
    await expect(live(page)).toHaveText('Pořád blokováno. Povolte upozornění podle návodu a zkuste to znovu.');
    await expect(panel.getByRole('button', { name: 'Zkontrolovat znovu' })).toBeFocused();

    // uživatel povolí v nastavení prohlížeče
    await page.evaluate(() => window.__setPermission('granted'));
    await panel.getByRole('button', { name: 'Zkontrolovat znovu' }).click();
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 1 rozvrh');
    await expect(live(page)).toHaveText('Povoleno, upozornění jsou zapnutá.');
    await expect.poll(() => calls.subscribe.length, 'token tohoto prohlížeče se znovu uloží').toBe(1);
  });

  test('5b. povolení v nastavení webu při otevřeném panelu (událost „change“): stejně jako „Zkontrolovat znovu“ uloží token a ohlásí to', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'denied', events: true } });
    await expect(statusText(panel)).toHaveText('Blokováno prohlížečem · nic vám nepřijde');
    // uživatel povolí oznámení u ikony vlevo od adresy, prohlížeč pošle „change“
    await page.evaluate(() => window.__setPermission('granted'));
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 1 rozvrh');
    await expect.poll(() => calls.subscribe.length, 'token tohoto prohlížeče se znovu uloží').toBe(1);
    expect(calls.subscribe[0].token).toBe('e2e-fcm-token');
    await expect(live(page)).toHaveText('Povoleno, upozornění jsou zapnutá.');
    expect(calls.writes, 'sledované rozvrhy se nemění').toEqual([]);
  });

  test('5c. povolení v nastavení webu se zavřeným panelem: token jde na server, zvonek i nabídka řeknou „zapnuto“', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: watch(CLASS), enabled: true });
    await app.open('/', { push: { permission: 'denied', events: true } });
    await app.timetableReady();
    if (isMobile) await expect(page.locator('#notifMenuText')).toHaveText('Upozornění · blokováno');
    else await expect(page.locator('#notificationBell')).toHaveAttribute('aria-label', 'Upozornění (blokována prohlížečem)');
    await page.evaluate(() => window.__setPermission('granted'));
    await expect.poll(() => calls.subscribe.length).toBe(1);
    if (isMobile) await expect(page.locator('#notifMenuText')).toHaveText('Upozornění · zapnuto');
    else await expect(page.locator('#notificationBell')).toHaveAttribute('aria-label', 'Upozornění (zapnuta)');
  });

  test('5d. „Povolit tady“ s událostí „change“ od prohlížeče: token jde na server jen jednou', async ({ page, app, isMobile }) => {
    // odpověď na dotaz pošle „change“ ještě během zapínání; to token ukládá samo
    const calls = await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'default', answer: 'granted', events: true } });
    await expect(statusText(panel)).toHaveText('Zapnuto, ale sem nepřijdou');
    await panel.getByRole('button', { name: 'Povolit tady' }).click();
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 1 rozvrh');
    await page.waitForTimeout(800); // případné druhé uložení tokenu by mezitím odešlo
    expect(calls.subscribe).toHaveLength(1);
    expect((await page.evaluate(() => window.__pushLog)).filter(x => x === 'token')).toHaveLength(1);
  });

  test('detail rozvrhu při zamítnutém oprávnění říká, že nic nepřijde', async ({ page, app, isMobile }) => {
    await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'denied' } });
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await expect(panel.locator('#notifDetailStatus')).toContainText('Prohlížeč upozornění blokuje');
  });

  test('zapnuto, ale tady bez oprávnění: „Zapnuto, ale sem nepřijdou“ → „Povolit tady“', async ({ page, app, isMobile }) => {
    const calls = await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'default', answer: 'granted' } });
    await expect(statusText(panel)).toHaveText('Zapnuto, ale sem nepřijdou');
    await panel.getByRole('button', { name: 'Povolit tady' }).click();
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 1 rozvrh');
    expect(calls.subscribe).toHaveLength(1);
  });

  test('odmítnutý dotaz při přidání: karta zůstane, stav řekne „Blokováno“ s návodem', async ({ page, app, isMobile }) => {
    const calls = await server(page);
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'default', answer: 'denied' } });
    await panel.getByRole('button', { name: 'Sledovat třídu 2.A' }).click();
    await expect(statusText(panel)).toHaveText('Blokováno prohlížečem · nic vám nepřijde');
    await expect(live(page)).toHaveText('Prohlížeč upozornění zablokoval. Návod, jak je povolit, je nahoře v panelu.');
    await expect(panel.getByRole('button', { name: /^Třída 2\.A / })).toBeVisible();
    await expect.poll(() => calls.writes.length).toBe(1);
    expect(calls.subscribe).toEqual([]);
  });

  test.describe('iPhone v Safari (bez plochy)', () => {
    test.use({ userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1' });
    test('návod na přidání na plochu, výběr rozvrhů se nenabízí', async ({ page, app, isMobile }) => {
      await server(page, { watched: watch(CLASS), enabled: false });
      const panel = await openPanel(page, app, isMobile);
      await expect(statusText(panel)).toHaveText('Na iPhonu chodí jen z plochy');
      await expect(panel.locator('.ntf-steps li')).toHaveCount(3);
      await expect(panel.locator('.ntf-steps')).toContainText('Sdílet');
      await expect(panel.locator('.ntf-steps')).toContainText('Přidat na plochu');
      await expect(panel.getByRole('button', { name: 'Přidat rozvrh' })).toHaveCount(0);
      await expect(panel.getByRole('button', { name: /^Sledovat / })).toHaveCount(0);
      await expect(panel.getByRole('button', { name: /^Třída 2\.A / })).toHaveCount(0);
    });
  });
});

test.describe('Panel Upozornění: klávesnice a fokus', () => {
  test('Enter na kartě → nadpis detailu; Esc → zpět na kartu; Esc v hledání → „Přidat rozvrh“; Esc na seznamu zavře', async ({ page, app, isMobile }) => {
    await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    const card = panel.getByRole('button', { name: /^Třída 2\.A / });
    await card.focus();
    await page.keyboard.press('Enter');
    await expect(panel.locator('#notifModalTitle')).toBeFocused();
    await expect(panel).toHaveAccessibleName('Třída 2.A');
    await page.keyboard.press('Escape');
    await expect(panel).toHaveAttribute('open', '');
    await expect(card).toBeFocused();

    await page.keyboard.press('Tab');
    await expect(panel.getByRole('button', { name: 'Přidat rozvrh' })).toBeFocused();
    await page.keyboard.press('Enter');
    await expect(panel.getByRole('searchbox')).toBeFocused();
    await page.keyboard.press('ArrowDown');
    await expect(panel.locator('#notifResults .sr-pick').first()).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(panel).toHaveAttribute('open', '');
    await expect(panel.getByRole('button', { name: 'Přidat rozvrh' })).toBeFocused();

    await page.keyboard.press('Escape');
    await expect(panel).not.toHaveAttribute('open', '');
    await expect(page.locator(isMobile ? '#moreBtn' : '#notificationBell')).toBeFocused();
  });

  test('„Zavřít upozornění“ z detailu: panel se zavře, fokus na spouštěč, nové otevření začne seznamem', async ({ page, app, isMobile }) => {
    await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await panel.getByRole('button', { name: /^Třída 2\.A / }).focus();
    await page.keyboard.press('Enter');
    await expect(panel.locator('#notifModalTitle')).toHaveText('Třída 2.A');
    // ze shora: Zpět, nadpis (fokus), Zavřít
    await page.keyboard.press('Tab');
    await expect(panel.getByRole('button', { name: 'Zavřít upozornění' })).toBeFocused();
    await page.keyboard.press('Enter');
    await expect(panel).not.toHaveAttribute('open', '');
    const trigger = page.locator(isMobile ? '#moreBtn' : '#notificationBell');
    await expect(trigger).toBeFocused();
    if (isMobile) {
      await page.click('#moreBtn');
      await page.click('#notifMenuBtn');
    } else {
      await page.keyboard.press('Enter');
    }
    await expect(panel).toHaveAttribute('open', '');
    await expect(panel.locator('#notifModalTitle')).toHaveText('Upozornění');
    await expect(panel.getByRole('button', { name: /^Třída 2\.A / })).toBeVisible();
  });

  test('rozepsané hledání přežije pozdní odpověď serveru: dotaz, fokus i výsledek zůstanou, „sledujete“ se doplní', async ({ page, app, isMobile }) => {
    // Panel se po otevření ptá serveru znovu; po studeném startu nebo na školní wifi
    // odpověď přijde, až když uživatel v „Přidat rozvrh“ píše
    let reads = 0;
    let answer;
    const late = new Promise((resolve) => { answer = resolve; });
    await page.route('**/api/fcm/preferences/*', async (route) => {
      const n = ++reads;
      if (n >= 2) await late;
      // mezitím přibyla Ukázková (z jiné karty prohlížeče)
      const watched = n >= 2 ? [...watch(CLASS), ...watch(TEACHER)] : watch(CLASS);
      return route.fulfill({ json: { watchedTimetables: watched, notificationsEnabled: true, hasTokens: true } });
    });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await panel.getByRole('button', { name: 'Přidat rozvrh' }).click();
    const input = panel.getByRole('searchbox', { name: 'Hledat třídu nebo vyučujícího' });
    await expect(input).toBeFocused();
    await page.keyboard.type('ukáz');
    await expect(panel.getByRole('button', { name: /^Mgr\. Jana Ukázková .*přidat ke sledovaným$/ })).toBeVisible();
    await expect.poll(() => reads).toBe(2);

    answer();
    await expect(panel.getByRole('button', { name: /^Mgr\. Jana Ukázková .*sledujete$/ })).toBeVisible();
    await expect(input).toHaveValue('ukáz');
    await expect(input).toBeFocused();
    await expect(panel.locator('#notifResults .sr-pick')).toHaveCount(1);
  });

  test('rozepsané hledání přežije i dokončení zapnutí po „Sledovat třídu 2.A“', async ({ page, app, isMobile }) => {
    await server(page);
    // zapínání trvá (service worker, token, studený start serveru): mezitím uživatel hledá další rozvrh
    let done;
    const slow = new Promise((resolve) => { done = resolve; });
    await page.route('**/api/fcm/subscribe', async (route) => { await slow; return route.fulfill({ json: { success: true } }); });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'default', answer: 'granted' } });
    await panel.getByRole('button', { name: 'Sledovat třídu 2.A' }).click();
    await expect(statusText(panel)).toHaveText('Zapínám upozornění…');
    await panel.getByRole('button', { name: 'Přidat rozvrh' }).click();
    const input = panel.getByRole('searchbox', { name: 'Hledat třídu nebo vyučujícího' });
    await expect(input).toBeFocused();
    await page.keyboard.type('ukáz');
    await expect(panel.locator('#notifResults .sr-pick')).toHaveCount(1);

    done();
    await expect(live(page)).toHaveText('Upozornění zapnuta. Chodí do tohoto prohlížeče.');
    await expect(input).toHaveValue('ukáz');
    await expect(input).toBeFocused();
    await expect(panel.locator('#notifResults .sr-pick')).toHaveCount(1);
  });

  test('toast s „Vrátit“ nezmizí, dokud je v něm fokus; po zavření se fokus vrátí tam, odkud do toastu přišel', async ({ page, app, isMobile }) => {
    // „Vrátit“ je jediná cesta zpět po „Přestat sledovat“ (s kartou zmizí skupiny, připomínka i příští týden)
    await page.clock.install({ time: new Date('2026-11-04T08:20:00+01:00') });
    await server(page, { watched: [...watch(CLASS), ...watch(TEACHER)], enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await panel.getByRole('button', { name: /^Mgr\. Jana Ukázková / }).click();
    await panel.getByRole('button', { name: 'Přestat sledovat' }).click();
    // myš pryč: na mobilu se toast objeví přímo pod „Přestat sledovat“ a najetí ho taky drží
    await page.mouse.move(1, 1);
    const add = panel.getByRole('button', { name: 'Přidat rozvrh' });
    await expect(add).toBeFocused();
    const toast = page.locator('.toast').filter({ hasText: 'Mgr. Jana Ukázková už nesledujete.' });
    await page.keyboard.press('Tab');
    await expect(toast.getByRole('button', { name: 'Vrátit' })).toBeFocused();
    await page.clock.runFor(20_000);
    await expect(toast).toBeVisible();
    await expect(toast.getByRole('button', { name: 'Vrátit' })).toBeFocused();

    // fokus odejde: časovač běží dál a toast zmizí, fokus zůstane v panelu
    await page.keyboard.press('Shift+Tab');
    await expect(add).toBeFocused();
    await page.clock.runFor(9_000);
    await expect(toast).toHaveCount(0);
    await expect(add).toBeFocused();

    // zavření toastu klávesnicí: fokus nespadne na <body> za panelem
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await panel.getByRole('button', { name: 'Přestat sledovat' }).click();
    await page.mouse.move(1, 1);
    const from = await page.evaluate(() => document.activeElement.id);
    expect(['notifAdd', 'notifPick']).toContain(from);
    const second = page.locator('.toast').filter({ hasText: 'Třída 2.A už nesledujete.' });
    await page.keyboard.press('Tab');
    await expect(second.getByRole('button', { name: 'Vrátit' })).toBeFocused();
    await page.keyboard.press('Tab');
    await expect(second.getByRole('button', { name: 'Zavřít oznámení' })).toBeFocused();
    await page.clock.runFor(20_000);
    await expect(second).toBeVisible();
    await page.keyboard.press('Enter');
    await expect(second).toHaveCount(0);
    await expect(panel.locator(`#${from}`)).toBeFocused();
  });

  test('toast s „Vrátit“ nezmizí, dokud je nad ním myš', async ({ page, app, isMobile }) => {
    test.skip(isMobile, 'najetí myší jen na počítači');
    await page.clock.install({ time: new Date('2026-11-04T08:20:00+01:00') });
    await server(page, { watched: [...watch(CLASS), ...watch(TEACHER)], enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await panel.getByRole('button', { name: /^Mgr\. Jana Ukázková / }).click();
    await panel.getByRole('button', { name: 'Přestat sledovat' }).click();
    const toast = page.locator('.toast').filter({ hasText: 'Mgr. Jana Ukázková už nesledujete.' });
    await toast.locator('.toast-title').hover();
    await page.clock.runFor(20_000);
    await expect(toast).toBeVisible();
    await page.mouse.move(5, 5);
    await page.clock.runFor(9_000);
    await expect(toast).toHaveCount(0);
  });
});

/** Ovládací prvky panelu (a toastu nad ním), které jsou vidět a jsou menší než 44 × 44 px. */
async function smallTargets(page) {
  // měří se klidový stav: přijíždějící krok a toast jsou chvíli posunuté a zmenšené (scale .98)
  await page.waitForFunction(() => document.getAnimations()
    .every(a => a.playState !== 'running' || a.effect.getComputedTiming().iterations === Infinity));
  return page.evaluate(() => {
    const bad = [];
    const roots = [document.getElementById('notificationModal'), ...document.querySelectorAll('.toast')];
    for (const root of roots) {
      for (const el of root.querySelectorAll('button, input, select, summary, a[href], label[for]')) {
        if (el.closest('#debugSimulateSection')) continue;
        if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) continue;
        const b = el.getBoundingClientRect();
        if (b.width < 43.5 || b.height < 43.5) bad.push(`${el.tagName.toLowerCase()}${el.id ? '#' + el.id : ''}.${String(el.className).split(' ').join('.')} ${Math.round(b.width)}×${Math.round(b.height)}`);
      }
    }
    return bad;
  });
}

test.describe('Panel Upozornění: cíle, barvy a výška', () => {
  test('všechny ovládací prvky mají aspoň 44 × 44 px: seznam, hledání, detail, toast, zablokováno, prázdný', async ({ page, app, isMobile }) => {
    await server(page, { watched: [...watch(TEACHER), ...watch(CLASS)], enabled: true });
    await page.route('**/api/groups/*', (route) => route.fulfill({ json: { groups: ['1.sk', '2.sk'] } }));
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    const fails = [];
    const check = async (name) => { const bad = await smallTargets(page); if (bad.length) fails.push(`${name}: ${bad.join(', ')}`); };
    await check('seznam');
    await panel.getByRole('button', { name: 'Přidat rozvrh' }).click();
    await check('přidat bez dotazu');
    await page.keyboard.type('a');
    await expect(panel.locator('#notifResults .sr-pick').first()).toBeVisible();
    await check('přidat s výsledky');
    await page.keyboard.press('Escape');
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await expect(panel.locator('.ntf-chip').first()).toBeVisible();
    await panel.getByRole('switch', { name: 'Připomenout 5 minut předem' }).click();
    await check('detail s připomínkou a čipy');
    await panel.getByRole('button', { name: 'Přestat sledovat' }).click();
    await expect(page.locator('.toast').filter({ hasText: 'už nesledujete' })).toBeVisible();
    await check('seznam s toastem „Vrátit“');
    expect(fails).toEqual([]);
  });

  test('cíle i při zablokovaném oprávnění (rozbalený návod) a v prázdném stavu', async ({ page, app, isMobile }) => {
    await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'denied' } });
    await panel.getByText('Návod pro jiné zařízení').click();
    expect(await smallTargets(page), 'zablokováno').toEqual([]);
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await panel.getByRole('button', { name: 'Přestat sledovat' }).click();
    await expect(panel.getByText('Zatím nic nesledujete')).toBeVisible();
    expect(await smallTargets(page), 'prázdný').toEqual([]);
  });

  test('ikony druhů změn mají barvy stavů z rozvrhu (odpadá, suplování, jiná učebna), přímo na bloku', async ({ page, app, isMobile }) => {
    await server(page, { watched: watch(TEACHER), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' }, theme: 'light' });
    await panel.getByRole('button', { name: /^Mgr\. Jana Ukázková / }).click();
    const icons = await panel.evaluate((root) => {
      const token = (name) => { const i = document.createElement('i'); i.style.color = `var(--${name})`; root.appendChild(i); const c = getComputedStyle(i).color; i.remove(); return c; };
      const tokens = Object.fromEntries(['cancel', 'sub', 'room', 'extra', 'now', 'tx'].map(n => [n, token(n)]));
      return [...root.querySelectorAll('.ntf-opt')].map((row) => {
        const svg = row.querySelector('svg');
        const cs = getComputedStyle(svg);
        const tone = Object.keys(tokens).find(n => tokens[n] === cs.color) || cs.color;
        return `${row.getAttribute('for')}: ${tone}, ${cs.backgroundColor === 'rgba(0, 0, 0, 0)' ? 'bez podkladu' : 'čip'}`;
      });
    });
    expect(icons).toEqual([
      'notifOpt-lesson_removed: cancel, bez podkladu',
      'notifOpt-substitution: sub, bez podkladu',
      'notifOpt-room_change: room, bez podkladu',
      'notifOpt-lesson_added: extra, bez podkladu',
      'notifOpt-subject_change: extra, bez podkladu',
      'notifOptReminder: now, bez podkladu',
      'notifOptNext: tx, bez podkladu',
    ]);
  });

  test('počítač: panel je jen tak vysoký, jak je potřeba, a nic se v něm neposouvá zbytečně', async ({ page, app, isMobile }) => {
    test.skip(isMobile, 'na telefonu je panel vysoký spodní panel');
    await server(page, { watched: watch(CLASS), enabled: true });
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' }, reducedMotion: 'reduce' });
    await expect(statusText(panel)).toHaveText('Zapnuto · hlídáme 1 rozvrh');
    const m = await page.evaluate(() => {
      const d = document.getElementById('notificationModal').getBoundingClientRect();
      const body = document.getElementById('notifBody');
      const last = document.querySelector('#notifStep > :last-child').getBoundingClientRect();
      return { height: d.height, top: d.top, bottom: innerHeight - d.bottom, empty: body.getBoundingClientRect().bottom - last.bottom, scrolls: body.scrollHeight > body.clientHeight + 1 };
    });
    expect(m.empty, 'prázdné místo pod obsahem').toBeLessThan(40);
    expect(m.scrolls).toBe(false);
    expect(Math.abs(m.top - m.bottom), 'panel je svisle uprostřed').toBeLessThan(2);
    // dlouhý detail se do okna vejde a posouvá se uvnitř
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    const d = await page.evaluate(() => {
      const r = document.getElementById('notificationModal').getBoundingClientRect();
      return { top: r.top, bottom: innerHeight - r.bottom };
    });
    expect(d.top).toBeGreaterThan(0);
    expect(d.bottom).toBeGreaterThan(0);
  });
});

test.describe('Panel Upozornění: čtečka obrazovky', () => {
  test('seznam: oblast stavu, přepínač s popisem, seznam karet pod nadpisem; detail: skupiny přepínačů s nadpisy', async ({ page, app, isMobile }) => {
    await server(page, { watched: [...watch(TEACHER, { reminders: true }), ...watch(CLASS)], enabled: true });
    await page.route('**/api/groups/*', (route) => route.fulfill({ json: { groups: ['1.sk', '2.sk'] } }));
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'granted' } });
    await expect(panel).toHaveAccessibleName('Upozornění');
    await expect(panel.locator('#notifStep')).toMatchAriaSnapshot(`
      - region "Posílat upozornění":
        - switch "Posílat upozornění" [checked]
      - heading "Sledované rozvrhy" [level=3]
      - list "Sledované rozvrhy":
        - listitem:
          - button "Mgr. Jana Ukázková Odpadá, suplování, jiná učebna · připomínka před hodinou"
        - listitem:
          - button "Třída 2.A Odpadá, suplování, jiná učebna"
        - listitem:
          - button "Přidat rozvrh"
      - paragraph: /Upozornění chodí jen do jednoho zařízení/
    `);
    await expect(panel.getByRole('switch', { name: 'Posílat upozornění' })).toHaveAccessibleDescription('Zapnuto · hlídáme 2 rozvrhy');

    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await expect(panel).toHaveAccessibleName('Třída 2.A');
    await expect(panel.locator('.ntf-chip').first()).toBeVisible();
    await expect(panel.locator('#notifStep')).toMatchAriaSnapshot(`
      - heading "Co hlídat" [level=3]
      - group "Co hlídat":
        - switch "Odpadá" [checked]
        - switch "Suplování" [checked]
        - switch "Jiná učebna" [checked]
        - switch "Přidaná hodina"
        - switch "Jiný předmět"
      - heading "Připomínka před hodinou" [level=3]
      - group "Připomínka před hodinou":
        - switch "Připomenout 5 minut předem"
        - paragraph: /Připomínky teď chodí z rozvrhu Mgr\\. Jana Ukázková/
      - heading "Skupiny" [level=3]
      - paragraph: /Hodiny celé třídy přijdou vždy/
      - group "Skupiny":
        - button "1. skupina" [pressed]
        - button "2. skupina" [pressed]
      - heading "Týdny" [level=3]
      - group "Týdny":
        - switch "Hlídat i příští týden" [checked]
      - button "Přestat sledovat"
    `);
    await expect(panel.getByRole('switch', { name: 'Připomenout 5 minut předem' })).toHaveAccessibleDescription('Před každou hodinou tohoto týdne: kam jít, co a s kým');
  });

  test('změny, které se samy neukážou u fokusu, ohlásí živý region (přidání, vrácení, zamítnutí)', async ({ page, app, isMobile }) => {
    await server(page);
    const panel = await openPanel(page, app, isMobile, { push: { permission: 'default', answer: 'denied' } });
    await expect(live(page)).toHaveAttribute('role', 'status');
    await expect(live(page)).toHaveAttribute('aria-live', 'polite');
    // živý region je mimo překreslované tělo panelu, takže hlášení překreslení přežije
    expect(await page.evaluate(() => !document.getElementById('notifBody').contains(document.getElementById('notifLive')))).toBe(true);
    await panel.getByRole('button', { name: 'Sledovat třídu 2.A' }).click();
    await expect(live(page)).toHaveText('Prohlížeč upozornění zablokoval. Návod, jak je povolit, je nahoře v panelu.');
    const toast = page.locator('.toast').filter({ hasText: 'Sledujete: Třída 2.A' });
    await expect(toast).toHaveAttribute('role', /status|alert/);
    await toast.getByRole('button', { name: 'Vrátit' }).click();
    await expect(live(page)).toHaveText('Vráceno, Třída 2.A nesledujete.');
    await expect(panel.getByText('Zatím nic nesledujete')).toBeVisible();
  });
});

// Stěhování na novou adresu (public/js/site-move.js, site-move-view.js).
// Stará adresa https://stara.test podává /moved.json s adresou nové
// (https://nova.test), jako to dělá průchod na Vercelu; nová adresa má soubor
// z repozitáře (movedTo: null). Obě domény jsou vyhrazené (.test) a obsluhuje
// je Playwright: soubory z místního serveru, /api/* atrapa s vlastním stavem
// pro každou adresu. Prohlížeč se nikam nepřipojí.
const { test, expect, axeViolations, dataApi, school, HEALTHY, USER_ID, NOW } = require('./support/fixtures');

const OLD = 'https://stara.test';
const NEW = 'https://nova.test';
const HOSTS = { 'stara.test': 'old', 'nova.test': 'new' };

const CHANGES = { lesson_removed: true, substitution: true, room_change: true, lesson_added: false, subject_change: false };
const NO_REMINDERS = { next_lesson_room: false, next_lesson_teacher: false, next_lesson_subject: false };
const WATCHED = ['Actual', 'Next'].map((scheduleType) => ({
  type: 'Class', id: 'C1A', name: '1.A', scheduleType, groupFilters: [], notificationTypes: { changes: CHANGES, reminders: NO_REMINDERS },
}));
const FAVORITES = [{ type: 'Class', id: 'C1A' }, { type: 'Teacher', id: 'T1' }];

/** Co si uživatel staré adresy nastavil (kromě výběru rozvrhu, ten jde přes app.open). */
const OLD_SETTINGS = {
  hiddenRooms: '["RTV"]',
  myTimetable: '{"id":"C1A","groups":[]}',
  transparency: 'reduced',
};

/**
 * Obě adresy: soubory z místního serveru, /moved.json podle adresy a atrapa API se stavem.
 * @returns stav „serverů“: sites.old / sites.new = { favorites, watched, enabled, calls: [] }, movedRequests
 */
async function twoSites(context, baseURL, { oldFavorites = FAVORITES, oldWatched = WATCHED, oldEnabled = true, newFavorites = [], newWatched = [], movedDown = () => false } = {}) {
  const sites = {
    old: { favorites: oldFavorites, watched: oldWatched, enabled: oldEnabled, calls: [] },
    new: { favorites: newFavorites, watched: newWatched, enabled: false, calls: [] },
    moved: [],
  };
  await context.route((url) => url.hostname in HOSTS, async (route) => {
    const req = route.request();
    const url = new URL(req.url());
    const name = HOSTS[url.hostname];
    const site = sites[name];
    const json = (body, status = 200) => route.fulfill({ status, json: body, headers: { 'Cache-Control': 'no-store' } });

    if (url.pathname === '/moved.json') {
      sites.moved.push(name);
      if (movedDown(name)) return route.abort('internetdisconnected');
      return json({ movedTo: name === 'old' ? NEW : null });
    }
    if (url.pathname.startsWith('/api/data/')) {
      const r = dataApi(req.method(), url.pathname, req.headers().authorization, school.docs);
      return route.fulfill({ status: r.status, json: r.json, headers: { 'Cache-Control': 'private, no-cache' } });
    }
    if (url.pathname.startsWith('/api/')) {
      const method = req.method();
      const body = method === 'POST' ? req.postDataJSON() : null;
      site.calls.push({ method, path: url.pathname, body });
      if (method === 'POST' && url.pathname === '/api/auth') return json({ token: 'e2e-custom-token', userId: USER_ID });
      if (method === 'GET' && url.pathname === '/api/status') return json(HEALTHY);
      if (url.pathname === `/api/favorites/${USER_ID}`) {
        if (method === 'POST') site.favorites = body.favoriteTimetables;
        return json(method === 'GET' ? { favoriteTimetables: site.favorites } : { success: true });
      }
      if (method === 'GET' && url.pathname === `/api/fcm/preferences/${USER_ID}`) {
        return json({ watchedTimetables: site.watched, notificationsEnabled: site.enabled, hasTokens: site.enabled });
      }
      if (method === 'POST' && url.pathname === '/api/fcm/update-preferences') { site.watched = body.watchedTimetables; return json({ success: true }); }
      if (method === 'POST' && url.pathname === '/api/fcm/unsubscribe') { site.enabled = false; return json({ success: true }); }
      if (method === 'POST' && url.pathname === '/api/fcm/subscribe') { site.enabled = true; return json({ success: true }); }
      return json({ error: 'v e2e testu není' }, 404);
    }
    const response = await route.fetch({ url: baseURL + url.pathname + url.search });
    return route.fulfill({ response });
  });
  return sites;
}

const posts = (site, path) => site.calls.filter((c) => c.method === 'POST' && c.path === path).map((c) => c.body);
const sheet = (page) => page.locator('#moveSheet');
const banner = (page) => page.locator('#moveBanner');
const stored = (page, key) => page.evaluate((k) => localStorage.getItem(k), key);

/** Data z odkazu „Přejít na novou adresu“. */
function payloadOf(href) {
  const text = new URL(href).hash.replace(/^#prenos=?/, '');
  return text ? JSON.parse(Buffer.from(text, 'base64url').toString('utf8')) : null;
}

function fragmentOf(payload) {
  return `#prenos=${Buffer.from(JSON.stringify(payload)).toString('base64url')}`;
}

/**
 * Nová adresa začíná s vlastním nastavením (tmavý motiv, třída 2.A), jiným než stará:
 * co se na ní potom změní, přinesl odkaz, ne počáteční nastavení testu.
 */
const NEW_SEED = { 'nova.test': { selectedType: 'Class', selectedValue: 'C2A', theme: 'dark' } };

/** Otevře starou adresu jako uživatel třídy 1.A se světlým motivem a vlastním nastavením. */
async function openOld(app, extra = {}) {
  await app.open(`${OLD}/`, { theme: 'light', selected: 'Class:C1A', storage: OLD_SETTINGS, storageByHost: NEW_SEED, ...extra });
  await app.timetableReady('1.A');
}

const steps = (page) => sheet(page).locator('.move-steps > li');
const takeButton = (page) => sheet(page).getByRole('button', { name: 'Převzít nastavení' });

test.describe('Nová adresa', () => {
  test('adresa, která se nestěhovala, neukáže nic', async ({ page, app }) => {
    const moved = [];
    page.on('request', (r) => { if (new URL(r.url()).pathname === '/moved.json') moved.push(r.url()); });
    await app.open('/');
    await app.timetableReady();
    await expect.poll(() => moved.length).toBe(1);
    await expect(banner(page)).toBeHidden();
    await expect(sheet(page)).not.toHaveAttribute('open', '');
    expect(await stored(page, 'moveTarget')).toBeNull();
  });

  test('stará adresa: proužek a panel se ukážou samy, odkaz nese nastavení, oblíbené a sledované rozvrhy', async ({ page, app, context, baseURL }) => {
    await twoSites(context, baseURL);
    await openOld(app);

    await expect(banner(page)).toBeVisible();
    await expect(banner(page)).toContainText('Lepší Rozvrh má novou adresu.');
    await expect(sheet(page)).toHaveAttribute('open', '');
    await expect(sheet(page)).toHaveAccessibleName('Lepší Rozvrh má novou adresu');
    await expect(sheet(page).locator('.move-address')).toHaveText('nova.test');
    await expect(sheet(page).getByText('Oblíbené a nastavení si vezmeš s sebou.')).toBeVisible();
    await expect(sheet(page).getByText(/Upozornění z téhle adresy se vypnou/)).toBeVisible();

    const link = sheet(page).getByRole('link', { name: 'Přejít na novou adresu' });
    const href = await link.getAttribute('href');
    expect(href.startsWith(`${NEW}/#prenos=`)).toBe(true);
    const payload = payloadOf(href);
    expect(payload.v).toBe(1);
    expect(payload.s).toMatchObject({ theme: 'light', selectedType: 'Class', selectedValue: 'C1A', ...OLD_SETTINGS });
    expect(payload.f).toEqual(FAVORITES);
    expect(payload.n).toEqual({ on: true, w: WATCHED });
    // žádná identita ani přihlášení: jen nastavení
    expect(JSON.stringify(payload)).not.toMatch(/anon-|e2e-id-token|e2e-custom-token|userId/);
    expect(await axeViolations(page, { include: '#moveSheet' })).toEqual([]);
    expect(await stored(page, 'moveTarget')).toBe(NEW);
  });

  test('přechod: stará adresa vypne svá upozornění; nová nic neuloží, dokud uživatel neklepne na „Převzít nastavení“', async ({ page, app, context, baseURL }) => {
    const sites = await twoSites(context, baseURL);
    await openOld(app, { push: { permission: 'default', answer: 'granted', remember: true } });
    await sheet(page).getByRole('link', { name: 'Přejít na novou adresu' }).click();

    // nová adresa: fragment je pryč dřív, než se cokoli vykreslí; aplikace běží se svým nastavením
    await expect(page).toHaveURL(`${NEW}/`);
    await app.timetableReady('2.A');
    expect(await page.evaluate(() => location.hash)).toBe('');
    // stará adresa přestala posílat, aby upozornění nechodila dvakrát
    expect(posts(sites.old, '/api/fcm/unsubscribe')).toEqual([{ userId: USER_ID }]);
    expect(sites.old.enabled).toBe(false);

    // průvodce: první krok je převzetí a říká, co se přenese
    await expect(sheet(page)).toHaveAttribute('open', '');
    await expect(sheet(page)).toHaveAccessibleName('Vítej na nové adrese');
    await expect(sheet(page).locator('.move-address')).toHaveText('nova.test');
    await expect(banner(page)).toBeHidden();
    await expect(steps(page)).toHaveCount(3);
    await expect(steps(page).nth(0)).toContainText('Převezmi si nastavení ze staré adresy.');
    await expect(steps(page).nth(0)).toContainText('Přenese se: třída 1.A, vzhled, 2 oblíbené rozvrhy, upozornění pro 1 rozvrh.');
    await expect(steps(page).nth(1)).toContainText('Nainstaluj si aplikaci');
    await expect(steps(page).nth(2)).toContainText('smaž');
    expect(await axeViolations(page, { include: '#moveSheet' })).toEqual([]);
    // odkaz může poslat kdokoli: dokud uživatel neřekne, neuloží se z něj nic, tady ani na serveru
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
    expect(await stored(page, 'selectedValue')).toBe('C2A');
    expect(await stored(page, 'hiddenRooms')).toBeNull();
    expect(await stored(page, 'myTimetable')).toBeNull();
    expect(posts(sites.new, `/api/favorites/${USER_ID}`)).toEqual([]);
    expect(posts(sites.new, '/api/fcm/update-preferences')).toEqual([]);

    await takeButton(page).click();

    // místní nastavení
    await app.timetableReady('1.A');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
    await expect(page.locator('html')).toHaveAttribute('data-transparency', 'reduced');
    expect(await stored(page, 'hiddenRooms')).toBe(OLD_SETTINGS.hiddenRooms);
    expect(await stored(page, 'myTimetable')).toBe(OLD_SETTINGS.myTimetable);
    // průvodce pokračuje tím, co zbývá
    await expect(sheet(page)).toHaveAttribute('open', '');
    await expect(sheet(page).getByText('Nastavení a oblíbené jsme převzali ze staré adresy.')).toBeVisible();
    await expect(steps(page)).toHaveCount(3);
    await expect(steps(page).nth(0)).toContainText('Nainstaluj si aplikaci');
    await expect(steps(page).nth(1)).toContainText('Zapni si upozornění i tady.');
    await expect(steps(page).nth(2)).toContainText('smaž');
    await expect(takeButton(page)).toHaveCount(0);
    expect(await axeViolations(page, { include: '#moveSheet' })).toEqual([]);

    // server nové adresy dostal oblíbené i sledované rozvrhy, upozornění zapnutá nejsou (to je na uživateli)
    expect(sites.new.favorites).toEqual(FAVORITES);
    expect(sites.new.watched).toEqual(WATCHED);
    expect(sites.new.enabled).toBe(false);
    expect(posts(sites.new, '/api/fcm/subscribe')).toEqual([]);

    // „Zapnout upozornění“ otevře panel Upozornění se sledovanou třídou; jedno přepnutí je zapne
    await sheet(page).getByRole('button', { name: 'Zapnout upozornění' }).click();
    const panel = page.locator('#notificationModal');
    await expect(panel).toHaveAttribute('open', '');
    await expect(sheet(page)).not.toHaveAttribute('open', '');
    await expect(panel.getByRole('button', { name: /^Třída 1\.A / })).toBeVisible();
    await panel.getByRole('switch', { name: 'Posílat upozornění' }).click();
    await expect(panel.locator('#notifStatusDesc')).toHaveText('Zapnuto · hlídáme 1 rozvrh');
    expect(posts(sites.new, '/api/fcm/subscribe')).toHaveLength(1);

    // další spuštění: průvodce se vrátí bez kroku, který je hotový, a „Hotovo“ ho zavře nadobro
    await page.reload();
    await app.timetableReady('1.A');
    await expect(sheet(page)).toHaveAttribute('open', '');
    await expect(steps(page)).toHaveCount(2);
    await sheet(page).getByRole('button', { name: 'Hotovo' }).click();
    expect(await stored(page, 'moveArrival')).toBeNull();
    await expect(sheet(page)).not.toHaveAttribute('open', '');
    await page.reload();
    await app.timetableReady('1.A');
    await page.waitForTimeout(600);
    await expect(sheet(page)).not.toHaveAttribute('open', '');
  });

  test('bez upozornění je odkaz obyčejný odkaz a stará adresa nic nevypíná', async ({ page, app, context, baseURL }) => {
    const sites = await twoSites(context, baseURL, { oldWatched: [], oldEnabled: false });
    await openOld(app);
    await expect(sheet(page).getByText(/Upozornění/)).toHaveCount(0);
    await sheet(page).getByRole('link', { name: 'Přejít na novou adresu' }).click();
    await expect(page).toHaveURL(`${NEW}/`);
    await app.timetableReady('2.A');
    await expect(sheet(page)).toHaveAccessibleName('Vítej na nové adrese');
    await expect(steps(page).nth(0)).toContainText('Přenese se: třída 1.A, vzhled, 2 oblíbené rozvrhy.');
    expect(posts(sites.old, '/api/fcm/unsubscribe')).toEqual([]);

    await takeButton(page).click();
    await app.timetableReady('1.A');
    await expect(sheet(page)).toHaveAttribute('open', '');
    await expect(steps(page)).toHaveCount(2);
    expect(posts(sites.new, '/api/fcm/update-preferences')).toEqual([]);
    expect(sites.new.favorites).toEqual(FAVORITES);
  });

  test('„Teď ne“: panel dá osm hodin pokoj, proužek zůstane a otevře ho; pak se ukáže znovu', async ({ page, app, context, baseURL }) => {
    await twoSites(context, baseURL);
    await openOld(app);
    await sheet(page).getByRole('button', { name: 'Teď ne' }).click();
    await expect(sheet(page)).not.toHaveAttribute('open', '');
    await expect(banner(page)).toBeVisible();

    await page.reload();
    await app.timetableReady('1.A');
    await expect(banner(page)).toBeVisible();
    await page.waitForTimeout(800);
    await expect(sheet(page)).not.toHaveAttribute('open', '');

    await banner(page).getByRole('button', { name: 'Přejít' }).click();
    await expect(sheet(page)).toHaveAttribute('open', '');
    // zavření křížkem je totéž co „Teď ne“ a uloží se hned při kliknutí
    await page.evaluate(() => localStorage.removeItem('moveSnoozedAt'));
    await sheet(page).getByRole('button', { name: 'Zavřít' }).click();
    expect(await stored(page, 'moveSnoozedAt')).toBe(String(new Date(NOW).getTime()));
    await expect(sheet(page)).not.toHaveAttribute('open', '');
    // i Esc: uloží se po zavření
    await banner(page).getByRole('button', { name: 'Přejít' }).click();
    await expect(sheet(page)).toHaveAttribute('open', '');
    await page.evaluate(() => localStorage.removeItem('moveSnoozedAt'));
    await page.keyboard.press('Escape');
    await expect(sheet(page)).not.toHaveAttribute('open', '');
    await expect.poll(() => stored(page, 'moveSnoozedAt')).toBe(String(new Date(NOW).getTime()));

    await page.clock.setFixedTime(new Date(new Date(NOW).getTime() + 8 * 60 * 60 * 1000 + 60_000));
    await page.reload();
    await app.timetableReady('1.A');
    await expect(sheet(page)).toHaveAttribute('open', '');
  });

  test('otevření z upozornění na změnu: nejdřív rozvrh, panel se sám neotevře; z upozornění o stěhování ano', async ({ page, app, context, baseURL }) => {
    await twoSites(context, baseURL);
    await app.open(`${OLD}/?type=Class&id=C1A&schedule=Actual&hl=change`, { selected: 'Class:C2A' });
    await app.timetableReady('1.A');
    await expect(banner(page)).toBeVisible();
    await page.waitForTimeout(800);
    await expect(sheet(page)).not.toHaveAttribute('open', '');

    // service worker otevírá /#presun: panel se ukáže i po „Teď ne“
    await page.evaluate(() => localStorage.setItem('moveSnoozedAt', String(Date.now())));
    await page.goto(`${OLD}/#presun`);
    await app.timetableReady('1.A');
    await expect(sheet(page)).toHaveAttribute('open', '');
    expect(await page.evaluate(() => location.hash)).toBe('');
    // totéž v už otevřené aplikaci
    await sheet(page).getByRole('button', { name: 'Teď ne' }).click();
    await expect(sheet(page)).not.toHaveAttribute('open', '');
    await page.evaluate(() => { location.hash = '#presun'; });
    await expect(sheet(page)).toHaveAttribute('open', '');
  });

  test('stará adresa bez spojení: platí, co zjistilo minulé spuštění', async ({ page, app, context, baseURL }) => {
    let down = false;
    const sites = await twoSites(context, baseURL, { movedDown: () => down });
    await openOld(app);
    await expect(sheet(page)).toHaveAttribute('open', '');
    await sheet(page).getByRole('button', { name: 'Teď ne' }).click();

    down = true;
    await page.reload();
    await app.timetableReady('1.A');
    await expect(banner(page)).toBeVisible();
    expect(sites.moved.filter((s) => s === 'old').length).toBeGreaterThanOrEqual(2);
  });

  test('prohlížeč, který novou adresu už používá: průvodce řekne, že se nastavení přepíše; oblíbené se sloučí', async ({ page, app, context, baseURL }) => {
    const sites = await twoSites(context, baseURL, { newFavorites: [{ type: 'Class', id: 'C2B' }] });
    await app.open(`${NEW}/`, { selected: 'Class:C2A' });
    await app.timetableReady('2.A');
    expect(await stored(page, 'userId')).toBe(USER_ID);

    const payload = { v: 1, s: { theme: 'light', selectedType: 'Class', selectedValue: 'C1A', hiddenRooms: '["RTV"]' }, f: FAVORITES, n: { on: false, w: WATCHED } };
    // jiný dotaz v adrese = skutečné načtení stránky, jako když odkaz přijde ze staré adresy
    await page.goto(`${NEW}/?z=1${fragmentOf(payload)}`);
    await app.timetableReady('2.A');
    await expect(sheet(page)).toHaveAttribute('open', '');
    expect(await page.evaluate(() => location.hash)).toBe('');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
    expect(await stored(page, 'hiddenRooms')).toBeNull();
    expect(sites.new.favorites).toEqual([{ type: 'Class', id: 'C2B' }]);
    await expect(sheet(page).getByText('převzali')).toHaveCount(0);
    await expect(steps(page).nth(0)).toContainText('Tady už nastavení máš. Převzetím se přepíše vzhled a vybraný rozvrh, oblíbené se přidají k tvým.');

    await takeButton(page).click();
    await app.timetableReady('1.A');
    await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
    expect(await stored(page, 'hiddenRooms')).toBe('["RTV"]');
    await expect(sheet(page)).toHaveAttribute('open', '');
    await expect(sheet(page).getByText('Nastavení a oblíbené jsme převzali ze staré adresy.')).toBeVisible();
    // oblíbené této adresy zůstaly první, sledované rozvrhy tu žádné nebyly
    await expect.poll(() => sites.new.favorites).toEqual([{ type: 'Class', id: 'C2B' }, ...FAVORITES]);
    await expect.poll(() => sites.new.watched).toEqual(WATCHED);
  });

  test('odkaz otevřený v už běžící aplikaci (bez načtení stránky) ukáže průvodce taky', async ({ page, app, context, baseURL }) => {
    const sites = await twoSites(context, baseURL);
    await app.open(`${NEW}/`, { selected: 'Class:C2A' });
    await app.timetableReady('2.A');
    await page.waitForTimeout(400);
    await expect(sheet(page)).not.toHaveAttribute('open', '');

    const payload = { v: 1, s: { theme: 'light', selectedType: 'Class', selectedValue: 'C1A' }, f: FAVORITES, n: { on: false, w: [] } };
    await page.evaluate((hash) => { location.hash = hash; }, fragmentOf(payload));
    await expect(sheet(page)).toHaveAttribute('open', '');
    await expect(sheet(page)).toHaveAccessibleName('Vítej na nové adrese');
    expect(await page.evaluate(() => location.hash)).toBe('');
    // běžící aplikace si nechá své nastavení, dokud o převzetí uživatel neřekne
    await expect(page.locator('#valueDropdownLabel')).toHaveText('2.A');
    await expect(takeButton(page)).toBeVisible();
    expect(sites.new.favorites).toEqual([]);
  });

  test('podvržený odkaz: bez klepnutí neuloží nic, s klepnutím jen to, co je platné nastavení', async ({ page, app, context, baseURL }) => {
    const sites = await twoSites(context, baseURL);
    const evil = {
      v: 1,
      s: { theme: '"><img src=x onerror=window.__xss=1>', layoutMode: 'javascript:alert(1)', userId: 'anon-utocnik', selectedType: 'Class', selectedValue: 'C1A' },
      f: [{ type: 'Class', id: 'C1A' }, { type: 'Hack', id: '<script>window.__xss=1</script>' }],
      n: { on: true, w: [{ type: 'Class', id: 'C1A', scheduleType: 'Kdykoli' }] },
    };
    // prohlížeč, který adresu ještě nepoužil (nemá userId): ani tomu se nic neuloží samo
    await app.open(`${NEW}/${fragmentOf(evil)}`, { selected: 'Class:C2A' });
    await app.timetableReady('2.A');
    await expect(sheet(page)).toHaveAttribute('open', '');
    expect(await page.evaluate(() => location.hash)).toBe('');
    expect(await stored(page, 'selectedValue')).toBe('C2A');
    expect(await stored(page, 'theme')).toBe('dark');
    expect(sites.new.favorites).toEqual([]);
    expect(posts(sites.new, `/api/favorites/${USER_ID}`)).toEqual([]);
    // průvodce říká, co odkaz nese: jen to, co prošlo kontrolou
    await expect(steps(page).nth(0)).toContainText('Přenese se: třída 1.A, 1 oblíbený rozvrh.');
    expect(await page.evaluate(() => window.__xss)).toBeUndefined();

    await takeButton(page).click();
    await app.timetableReady('1.A');
    await expect(sheet(page)).toHaveAttribute('open', '');
    expect(await stored(page, 'theme')).toBe('dark');
    expect(await stored(page, 'layoutMode')).toBeNull();
    expect(await stored(page, 'userId')).toBe(USER_ID);
    expect(await page.evaluate(() => window.__xss)).toBeUndefined();
    await expect.poll(() => sites.new.favorites).toEqual([{ type: 'Class', id: 'C1A' }]);
    expect(posts(sites.new, '/api/fcm/update-preferences')).toEqual([]);

    // poškozená data: průvodce ano, k převzetí nic
    await sheet(page).getByRole('button', { name: 'Hotovo' }).click();
    await expect(sheet(page)).not.toHaveAttribute('open', '');
    await page.goto(`${NEW}/?z=1#prenos=%%%`);
    await app.timetableReady('1.A');
    await expect(sheet(page)).toHaveAttribute('open', '');
    await expect(sheet(page).getByText('převzali')).toHaveCount(0);
    await expect(takeButton(page)).toHaveCount(0);
    expect(await page.evaluate(() => location.hash)).toBe('');
  });
});

// Čtení dat přes server (GET /api/data/*, server-rs/STORAGE.md „Read API“): token v každém požadavku,
// jedno opakování po 401, kiosk dotazuje agregát po 30 s a jen při viditelné stránce, a žádný Firestore.
// Server je atrapa ve support/fixtures.js (app.data = zapsané požadavky, app.setDoc = změna dokumentu).
const { test, expect, school, NOW } = require('./support/fixtures');

const POLL_MS = 30_000; // AGGREGATE_POLL_MS (firebase-client.js)
const CHANGES = ['aggregates/changes_Actual', 'aggregates/changes_Next'];
const reads = (page, path) => page.evaluate((p) => (window.__reads || []).filter((r) => r === p).length, path);
const setHidden = (page, hidden) => page.evaluate((h) => {
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => h });
  document.dispatchEvent(new Event('visibilitychange'));
}, hidden);
/** Agregát změn dneška s jedním řádkem navíc. */
const withExtraRow = () => {
  const agg = JSON.parse(JSON.stringify(school.docs['aggregates/changes_Actual']));
  agg.days[2].items.push({ classId: 'C10A', className: '10.A', hour: 1, group: null, subject: 'Fyzika', teacher: 'Mgr. Olga Smyšlená', room: 'U15', kind: 'changed', description: 'Suplování: FYZ, Smyšlená Olga (MAT, Ukázková Jana)' });
  return agg;
};

test.describe('Čtecí API: token', () => {
  test('každý požadavek na /api/data/* nese Authorization: Bearer a odpověď je 200 s ETagem a Cache-Control', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    const sent = app.data.filter((d) => d.path.startsWith('/api/data/'));
    expect(sent.length).toBeGreaterThanOrEqual(2);
    expect(sent.filter((d) => !/^Bearer e2e-id-token/.test(d.auth || '')), 'požadavky bez tokenu').toEqual([]);
    expect(sent.map((d) => d.path)).toEqual(expect.arrayContaining(['/api/data/definitions', '/api/data/timetables/Class/C2A/Actual']));
    // první čtení až po přihlášení (smlouva S1)
    expect(app.api[0]).toBe('POST /api/auth');
    const response = await page.evaluate(async () => {
      const r = await fetch('/api/data/definitions', { headers: { Authorization: 'Bearer e2e-id-token' } });
      return { status: r.status, etag: r.headers.get('etag'), cache: r.headers.get('cache-control') };
    });
    expect(response).toEqual({ status: 200, etag: expect.stringMatching(/^W\//), cache: 'private, no-cache' });
  });

  test('vypršelý token (401 jednou): požadavek se zopakuje s novým tokenem a stránka se načte', async ({ page, app }) => {
    app.expireToken(1);
    await app.open('/');
    await app.timetableReady();
    await expect(page.locator('#error')).toBeHidden();
    const sent = app.data;
    const first = sent.find((d) => d.status === 401);
    expect(first, 'server odmítl první požadavek').toBeTruthy();
    expect(first.auth).toBe('Bearer e2e-id-token');
    const retried = sent.filter((d) => d.path === first.path && d.status === 200);
    expect(retried.length, 'stejné čtení se zopakovalo').toBeGreaterThan(0);
    expect(retried[0].auth, 'čerstvý token, ne ten odmítnutý').toMatch(/^Bearer e2e-id-token-\d+$/);
    expect(sent.filter((d) => d.status === 401), 'odmítnut je právě jeden požadavek').toHaveLength(1);
    expect(sent.filter((d) => d.path === first.path), 'jedno opakování, ne smyčka').toHaveLength(2);
  });

  test('401 i po novém tokenu: jedno opakování a srozumitelná chyba, žádná smyčka požadavků', async ({ page, app }) => {
    await app.open('/?view=changes', { denied: ['aggregates/changes_Actual', 'aggregates/changes_Next'] });
    await expect(page.locator('#changesList')).toContainText('Přehled změn');
    await page.waitForTimeout(1000);
    const per = (p) => app.data.filter((d) => d.path === `/api/data/${p}`);
    expect(per('aggregates/changes_Actual').length, 'jeden pokus + jedno opakování').toBe(2);
  });
});

test.describe('Kiosk: dotazování agregátu', () => {
  test.skip(({ isMobile }) => isMobile, 'kiosk je pro velkou obrazovku');

  test('změna dorazí do jednoho intervalu (30 s), dřív ne', async ({ page, app }) => {
    await page.setViewportSize({ width: 1920, height: 1080 });
    await page.clock.install({ time: NOW });
    await app.open('/?kiosk=changes', { time: null });
    await expect(page.locator('.k-row').first()).toBeVisible();
    const before = await page.locator('.k-row').count();
    expect(await reads(page, CHANGES[0])).toBe(1);

    app.setDoc(CHANGES[0], withExtraRow());
    await page.clock.runFor(POLL_MS - 1000);
    await page.waitForTimeout(300);
    expect(await reads(page, CHANGES[0]), 'před uplynutím intervalu se nečte').toBe(1);
    await expect(page.locator('.k-row')).toHaveCount(before);

    await page.clock.runFor(1000);
    await expect(page.locator('.k-row')).toHaveCount(before + 1);
    expect(await reads(page, CHANGES[0])).toBe(2);

    // nezměněný dokument: čte se dál, tabule se nepřekresluje (stejný ETag)
    const rows = await page.locator('.k-row').elementHandles();
    await page.clock.runFor(POLL_MS);
    await expect.poll(() => reads(page, CHANGES[0])).toBe(3);
    expect(await rows[0].evaluate((el) => el.isConnected), 'řádek zůstal ve stránce').toBe(true);
  });

  test('skrytá stránka nedotazuje; po zviditelnění přijde čtení hned', async ({ page, app }) => {
    await page.setViewportSize({ width: 1920, height: 1080 });
    await page.clock.install({ time: NOW });
    await app.open('/?kiosk=changes', { time: null });
    await expect(page.locator('.k-row').first()).toBeVisible();
    const before = await page.locator('.k-row').count();
    expect(await reads(page, CHANGES[0])).toBe(1);

    await setHidden(page, true);
    app.setDoc(CHANGES[0], withExtraRow());
    await page.clock.runFor(2 * POLL_MS);
    await page.waitForTimeout(300);
    expect(await reads(page, CHANGES[0]), 'za skryté stránky se nečte').toBe(1);
    expect(await reads(page, CHANGES[1])).toBe(1);

    await setHidden(page, false);
    // bez posunu hodin: čtení proběhne okamžitě po návratu
    await expect(page.locator('.k-row')).toHaveCount(before + 1);
    expect(await reads(page, CHANGES[0])).toBe(2);
    expect(await reads(page, CHANGES[1])).toBe(2);
  });
});

test.describe('Bez Firestore', () => {
  test('celá relace (start, jiný rozvrh, změny, volné učebny, kiosk) nesáhne na Firestore ani nenačte jeho SDK', async ({ page, app, isMobile }) => {
    await app.open('/');
    await app.timetableReady();
    // jiný rozvrh (učitel)
    if (isMobile) await page.click('#valueDropdownTrigger');
    else await page.click('#searchInput');
    await page.fill('#searchInput', 'Cvičná');
    await page.locator('#searchResults .sr-pick').filter({ hasText: 'Cvičná' }).first().click();
    await expect(page.locator('#valueDropdownLabel')).toContainText('Cvičná');
    await expect.poll(() => app.data.some((d) => d.path === '/api/data/timetables/Teacher/T9/Actual' && d.status === 200)).toBe(true);
    // změny a volné učebny
    await page.click('#viewNav a[data-view="changes"]');
    await expect(page.locator('html')).toHaveAttribute('data-view', 'changes');
    await expect(page.locator('#changesList .chg-class-title').first()).toBeVisible();
    await page.click('#viewNav a[data-view="rooms"]');
    await expect(page.locator('html')).toHaveAttribute('data-view', 'rooms');
    await expect(page.locator('#roomsResult .room-link').first()).toBeVisible();
    // kiosk
    await page.goto('/?kiosk=changes', { waitUntil: 'domcontentloaded' });
    await expect(page.locator('.k-row').first()).toBeVisible();

    const bad = app.urls.filter((u) => /firestore|firebaseio\.com|googleapis\.com/i.test(u));
    expect(bad, 'požadavky na Firestore nebo jeho SDK').toEqual([]);
    expect(app.urls.filter((u) => /firebase-firestore/i.test(u))).toEqual([]);
    // data šla přes server, vždy s tokenem
    expect(app.data.length).toBeGreaterThan(5);
    expect(app.data.filter((d) => !/^Bearer e2e-id-token/.test(d.auth || '')), 'čtení bez tokenu').toEqual([]);
    expect(await page.evaluate(() => typeof window.firebase.firestore)).toBe('undefined');
  });
});

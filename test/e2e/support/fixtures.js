// Společné prostředí e2e testů: syntetická škola, atrapa Firebase a API,
// zablokovaná síť mimo lokální server a pevně nastavený čas.
// Nic se nepřipojuje k produkci (Firebase, Bakaláři, Vercel, GitHub).
const { test: base, expect } = require('@playwright/test');
const { AxeBuilder } = require('@axe-core/playwright');
const { buildSchool } = require('./school');
const { installFakeFirebase } = require('./fake-firebase');

const school = buildSchool();
const USER_ID = 'anon-00000000-0000-4000-8000-000000000000';
/** Středa 4. 11. 2026 8:20 – probíhá 1. hodina. */
const NOW = '2026-11-04T08:20:00+01:00';
const HEALTHY = { isHealthy: true, lastSuccessAt: '2026-11-04T07:15:00.000Z', dataAgeMin: 5 };
const LOCAL_HOSTS = new Set(['127.0.0.1', 'localhost']);
const WCAG_TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'];
/**
 * Hodiny ve všech rozvrženích návrhu G (Den, Týden, Seznam, Karty) i v pásu
 * hodin přehledu: každá je nativní <button class="lesson">.
 */
const LESSON = '.lesson';

/**
 * Cesta požadavku čtecího API (/api/data/...) na cestu dokumentu v úložišti (stejné řetězce jako dřív ve Firestore,
 * podle server-rs/STORAGE.md „Read API“). null = není to čtecí API.
 */
function dataDocPath(pathname) {
  if (!pathname.startsWith('/api/data/')) return null;
  const parts = pathname.slice('/api/data/'.length).split('/').map(decodeURIComponent);
  if (parts[0] === 'definitions' && parts.length === 1) return 'definitions/current';
  if (parts[0] === 'last-update' && parts.length === 1) return 'metadata/lastPrefetch';
  if (parts[0] === 'timetables' && parts.length === 4) return `timetables/${parts[1]}_${parts[2]}_${parts[3]}`;
  if (parts[0] === 'aggregates' && parts.length === 2) return `aggregates/${parts[1]}`;
  return null;
}

const AGGREGATE_IDS = new Set(['changes_Actual', 'changes_Next', 'freeRooms_Actual', 'freeRooms_Next']);
const arr = (v) => (Array.isArray(v) ? v : []);

/**
 * Odpověď čtecího API ze slovníku dokumentů (docs: cesta → dokument, null/chybí = dokument neexistuje).
 * @returns {{ status: number, json: any }}
 */
function dataResponse(pathname, docs) {
  const parts = pathname.slice('/api/data/'.length).split('/').map(decodeURIComponent);
  const get = (p) => (docs[p] == null ? null : docs[p]);
  if (parts[0] === 'definitions' && parts.length === 1) {
    const d = get('definitions/current');
    return d ? { status: 200, json: { classes: arr(d.classes), teachers: arr(d.teachers), rooms: arr(d.rooms) } } : { status: 404, json: { error: 'Definitions not available' } };
  }
  if (parts[0] === 'timetables' && parts.length === 4) {
    const [, type, id, schedule] = parts;
    if (!['Class', 'Teacher', 'Room'].includes(type) || !['Actual', 'Next', 'Permanent'].includes(schedule) || !id || id.length > 64 || /[\/\u0000-\u001f]/.test(id)) {
      return { status: 400, json: { error: 'Invalid timetable' } };
    }
    const d = get(`timetables/${type}_${id}_${schedule}`);
    return d ? { status: 200, json: { data: arr(d.data) } } : { status: 404, json: { error: 'Timetable not available' } };
  }
  if (parts[0] === 'aggregates' && parts.length === 2) {
    if (!AGGREGATE_IDS.has(parts[1])) return { status: 400, json: { error: 'Invalid aggregate' } };
    const d = get(`aggregates/${parts[1]}`);
    return d ? { status: 200, json: d } : { status: 404, json: { error: 'Aggregate not available' } };
  }
  if (parts[0] === 'last-update' && parts.length === 1) {
    const d = get('metadata/lastPrefetch');
    return { status: 200, json: { timestamp: d && d.timestamp != null ? d.timestamp : null } };
  }
  return { status: 404, json: { error: 'v e2e testu není' } };
}

/** Odpověď čtecího API s kontrolou tokenu (pro vlastní servery jednotlivých specs); bez ETagu a poruch. */
function dataApi(method, pathname, authorization, docs) {
  if (method !== 'GET') return { status: 404, json: { error: 'Not found' } };
  if (!authorization || !/^Bearer e2e-id-token(-\d+)?$/.test(authorization)) return { status: 401, json: { error: 'Missing Authorization: Bearer <Firebase ID token>' } };
  return dataResponse(pathname, docs);
}

/** Slabý ETag z těla (jako res.json v Expressu). */
function etagOf(body) {
  let h = 5381;
  for (let i = 0; i < body.length; i++) h = ((h * 33) ^ body.charCodeAt(i)) >>> 0;
  return `W/"${body.length.toString(16)}-${h.toString(16)}"`;
}

/** Odpověď atrapy backendu; cokoli neznámého je 404, aby se nic neočekávaného neschovalo. */
function apiResponse(method, pathname, status) {
  if (method === 'POST' && pathname === '/api/auth') return { json: { token: 'e2e-custom-token', userId: USER_ID } };
  if (method === 'GET' && pathname === '/api/status') return { json: status };
  if (pathname === `/api/favorites/${USER_ID}`) return { json: method === 'GET' ? { favoriteTimetables: [] } : { success: true } };
  return { status: 404, json: { error: 'v e2e testu není' } };
}

const test = base.extend({
  // Živé pozadí (tři rozostřené pásy v pohybu) v e2e běží jen ve specs, které ho testují (test.use({ liveBackground: true })).
  // Jinde se uloží volba „static“: pásy zůstanou vidět, ale nehýbou se. Headless Chromium kreslí bez GPU, takže
  // nepřetržitá animace v mnoha souběžných prohlížečích zahltí procesor a testy pak vyprší, ačkoli aplikace je v pořádku.
  liveBackground: [false, { option: true }],
  app: async ({ page, context, liveBackground }, use) => {
    const errors = [];
    const blocked = new Set();
    const api = [];
    /** Všechny požadavky na místní server včetně čtecího API: { method, path, auth, status } (path bez dotazu). */
    const data = [];
    /** Všechny požadované adresy (i zablokované cizí), pro kontrolu, že se nikdy nesáhne na Firestore. */
    const urls = [];
    let status = HEALTHY;
    // Stav „serveru“ čtecího API pro právě otevřenou stránku
    const server = { docs: {}, denied: new Set(), stalled: new Set(), expire: 0 };

    page.on('pageerror', e => errors.push(e.message));
    // alert()/confirm() aplikace už nepoužívá (nahradily je toasty a <dialog>)
    page.on('dialog', d => { errors.push(`nativní dialog ${d.type()}: ${d.message()}`); d.dismiss().catch(() => {}); });

    await context.route('**/*', async (route) => {
      const req = route.request();
      const url = new URL(req.url());
      urls.push(req.url());
      if (!LOCAL_HOSTS.has(url.hostname)) {
        blocked.add(url.hostname);
        return route.abort('blockedbyclient');
      }
      if (url.pathname.startsWith('/api/data/')) {
        const auth = req.headers().authorization || null;
        const record = { method: req.method(), path: url.pathname, auth, status: 0 };
        data.push(record);
        const answer = (st, json, headers = {}) => { record.status = st; return route.fulfill({ status: st, ...(json === undefined ? {} : { json }), headers: { 'Cache-Control': 'private, no-cache', ...headers } }); };
        const docPath = dataDocPath(url.pathname);
        // zaseknuté spojení: odpověď nikdy nepřijde
        if (docPath && server.stalled.has(docPath)) return new Promise(() => {});
        if (req.method() !== 'GET') return answer(404, { error: 'Not found' });
        if (!auth || !/^Bearer e2e-id-token(-\d+)?$/.test(auth)) return answer(401, { error: 'Missing Authorization: Bearer <Firebase ID token>' });
        // server odmítl token: jeden požadavek (app.expireToken) nebo trvale (denied) – obojí je 401 z čtecího API
        if (server.expire > 0 && auth === 'Bearer e2e-id-token') { server.expire--; return answer(401, { error: 'Invalid or expired ID token' }); }
        if (docPath && server.denied.has(docPath)) return answer(401, { error: 'Invalid or expired ID token' });
        const r = dataResponse(url.pathname, server.docs);
        if (r.status !== 200) return answer(r.status, r.json);
        const body = JSON.stringify(r.json);
        const etag = etagOf(body);
        if (req.headers()['if-none-match'] === etag) { record.status = 304; return route.fulfill({ status: 304, headers: { ETag: etag, 'Cache-Control': 'private, no-cache' } }); }
        record.status = 200;
        return route.fulfill({ status: 200, body, contentType: 'application/json; charset=utf-8', headers: { ETag: etag, 'Cache-Control': 'private, no-cache' } });
      }
      if (url.pathname.startsWith('/api/')) {
        api.push(`${req.method()} ${url.pathname}`);
        const r = apiResponse(req.method(), url.pathname, status);
        return route.fulfill({ status: r.status || 200, json: r.json, headers: { 'Cache-Control': 'no-store' } });
      }
      return route.continue();
    });

    const app = {
      school, errors, blocked, api, data, urls, server,
      /**
       * Otevře aplikaci se syntetickými daty.
       * @param {string} [url]
       * @param {{ time?: string|null, theme?: 'dark'|'light'|null, system?: 'dark'|'light', layout?: string, selected?: string,
       *   docs?: Record<string, object|null>, storage?: Record<string,string>, storageByHost?: Record<string, Record<string,string>>, offline?: boolean,
       *   reducedMotion?: 'reduce'|'no-preference', status?: object, denied?: string[], stalled?: string[],
       *   slow?: Record<string, number|'hang'>, requireSignIn?: boolean,
       *   push?: { permission?: 'default'|'granted'|'denied', answer?: 'default'|'granted'|'denied', events?: boolean, remember?: boolean } }} [opts]  (support/fake-firebase.js)
       */
      async open(url = '/', opts = {}) {
        // theme: null = nová návštěva bez uložené volby; system = barevné schéma systému (výchozí tmavé)
        const { time = NOW, theme = 'dark', system = 'dark', layout, selected = 'Class:C2A', docs = {}, storage = {}, offline = false, reducedMotion = 'no-preference', denied = [], stalled = [], slow = {}, requireSignIn = false, push = null } = opts;
        if (opts.status) status = opts.status;
        if (time) await page.clock.setFixedTime(new Date(time));
        await page.emulateMedia({ colorScheme: theme ?? system, reducedMotion });
        const [selectedType, selectedValue] = selected.split(':');
        const seed = { selectedType, selectedValue, ...(liveBackground ? {} : { background: 'static' }), ...(theme ? { theme } : {}), ...(layout ? { layoutMode: layout } : {}), ...storage };
        server.docs = JSON.parse(JSON.stringify({ ...school.docs, ...docs }));
        server.denied = new Set(denied);
        server.stalled = new Set(stalled);
        // storageByHost: na dané adrese (hostname) se místo `seed` uloží tohle nastavení (stěhování mezi adresami)
        const still = liveBackground ? {} : { background: 'static' };
        const storageByHost = Object.fromEntries(Object.entries(opts.storageByHost || {}).map(([host, own]) => [host, { ...still, ...own }]));
        await page.addInitScript(installFakeFirebase, { storage: seed, storageByHost, offline, userId: USER_ID, slow, requireSignIn, push });
        await page.goto(url, { waitUntil: 'domcontentloaded' });
      },
      /** Počká, až je vykreslený rozvrh s daným názvem (popisek tlačítka hledání). */
      async timetableReady(label = '2.A') {
        await expect(page.locator('#valueDropdownLabel')).toHaveText(label);
        await expect(page.locator('html')).not.toHaveAttribute('data-loading', 'true');
        await expect(page.locator(LESSON).first()).toBeAttached();
      },
      /** Mobil: z přehledu otevře Den (dnešní řádek týdne); na počítači nic. */
      async openDay(isMobile) {
        if (!isMobile) return;
        const today = page.locator('#overview .wr.today');
        await (await today.count() ? today : page.locator('#overview .wr').first()).click();
        await expect(page.locator('html')).toHaveAttribute('data-screen', 'day');
        await expect(page.locator('#ttTitle')).toBeFocused(); // přechod doběhl
      },
      setStatus(next) { status = next; },
      /** Změní dokument „na serveru“ (null = smaže ho); stránka ho uvidí při příštím čtení (u kiosku při dalším dotazu). */
      setDoc(path, doc) { server.docs[path] = doc == null ? null : JSON.parse(JSON.stringify(doc)); },
      /** Příštích `n` čtení s původním tokenem odmítne 401 (vypršelý token); nový token (po forceRefresh) projde. */
      expireToken(n = 1) { server.expire = n; },
      /** Počty požadavků čtecího API podle cesty dokumentu. */
      dataRequests(prefix = '') { return data.filter(d => d.path.startsWith(`/api/data/${prefix}`)); },
    };

    await use(app);

    // Každý test zároveň hlídá, že stránka nevyhodila výjimku a nešla mimo povolené adresy
    expect(errors, 'chyby JavaScriptu na stránce').toEqual([]);
    // www.gstatic.com: Firebase SDK (atrapa je z addInitScript); Vercel Analytics jde z vlastní domény (/_vercel/*), ne z jsDelivr
    const allowed = new Set(['fonts.googleapis.com', 'fonts.gstatic.com', 'www.gstatic.com', 'api.sunrisesunset.io']);
    expect([...blocked].filter(h => !allowed.has(h)), 'neočekávané požadavky mimo lokální server').toEqual([]);
  },
});

/** Porušení WCAG 2.2 A/AA podle axe ve čitelném tvaru (prázdné pole = v pořádku). */
async function axeViolations(page, { include } = {}) {
  // Kontrast se počítá z vykreslených barev: během animace (vysouvání panelu,
  // prolínání) by vyšel špatně, proto se čeká na doběhnutí konečných animací.
  // Pseudoprvky (kroužek kolem bodu „teď“, závoj ::backdrop) axe do kontrastu nepočítá.
  await page.waitForFunction(() => document.getAnimations()
    .filter(a => a.playState === 'running' && a.effect && !a.effect.pseudoElement && a.effect.getComputedTiming().iterations !== Infinity)
    .length === 0, null, { timeout: 5_000 });
  let builder = new AxeBuilder({ page }).withTags(WCAG_TAGS);
  if (include) builder = builder.include(include);
  const result = await builder.analyze();
  return result.violations.map(v => ({
    id: v.id,
    impact: v.impact,
    nodes: v.nodes.map(n => n.target.join(' ') + (v.id === 'color-contrast' ? ` (${(n.any[0] || {}).data?.contrastRatio}:1)` : '')),
  }));
}

module.exports = { test, expect, axeViolations, apiResponse, dataResponse, dataApi, school, NOW, HEALTHY, LESSON, USER_ID };

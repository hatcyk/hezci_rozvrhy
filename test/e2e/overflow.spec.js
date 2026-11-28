// Vodorovné přetečení (WCAG 1.4.10): na žádné běžné šířce se stránka nesmí
// posouvat do strany ani se na telefonu oddálit. Měří se scrollWidth dokumentu
// proti clientWidth a innerWidth proti šířce okna (mobilní Chrome při přetečení
// stránku oddálí, takže samotný scrollWidth by chybu schoval).
// Telefony a tablet běží v projektu „mobil“ (emulace dotyku), počítač v „desktop“.
const { test, expect } = require('./support/fixtures');

const PHONE = [[320, 640], [360, 740], [390, 844], [768, 1024]];
const DESK = [[1080, 800], [1280, 800], [1366, 768], [1536, 864], [1920, 1080]];

async function openDay(page, isMobile) {
  if (!isMobile) {
    await page.click('#layoutSeg [data-layout="day"]');
    await expect(page.locator('#layoutSeg [data-layout="day"]')).toHaveAttribute('aria-pressed', 'true');
    return;
  }
  // po obnovení stránky může zůstat otevřený Den
  if (await page.locator('html[data-screen="day"]').count()) return;
  const today = page.locator('#overview .wr.today');
  await (await today.count() ? today : page.locator('#overview .wr').first()).click();
  await expect(page.locator('html')).toHaveAttribute('data-screen', 'day');
}

async function onlyChanges(page, isMobile) {
  await openDay(page, isMobile);
  if (await page.locator('#onlyChangesBtn[aria-pressed="false"]').count()) await page.locator('#onlyChangesBtn').click();
  await expect(page.locator('.oc-day').first()).toBeVisible();
}

/** [název, URL, rozvržení, příprava, jen mobil / jen počítač] */
const STATES = [
  ['přehled', '/', null, async () => {}, 'mobile'],
  ['týden', '/', null, async (page) => { await expect(page.locator('.wg-col').first()).toBeVisible(); }, 'desk'],
  ['den', '/', null, async (page, isMobile) => { await openDay(page, isMobile); await expect(page.locator('.tl').first()).toBeVisible(); }],
  ['seznam', '/', 'compact-list', async (page) => { await openDay(page, true); await expect(page.locator('.ls-row').first()).toBeVisible(); }, 'mobile'],
  ['karty', '/', 'card-view', async (page) => { await openDay(page, true); await expect(page.locator('.card').first()).toBeVisible(); }, 'mobile'],
  ['jen změny', '/', null, onlyChanges],
  ['změny', '/?view=changes', null, async (page) => { await expect(page.locator('#changesList tbody tr').first()).toBeVisible(); }],
  ['volné učebny', '/?view=rooms', null, async (page) => { await expect(page.locator('#roomsResult .room-link').first()).toBeVisible(); }],
  ['společné volno', '/?view=common&with=Teacher:T1,Class:C2A', null, async (page) => { await expect(page.locator('.common-grid').first()).toBeVisible(); }],
];

/** Rozměry dokumentu a nejvyšší prvky, které přesahují pravý okraj (pro čitelnou chybu). */
function measure() {
  const de = document.documentElement;
  const vw = de.clientWidth;
  const offenders = [];
  for (const e of document.querySelectorAll('body *')) {
    const r = e.getBoundingClientRect();
    if (!r.width || r.right <= vw + 1 || getComputedStyle(e).position === 'fixed') continue;
    const p = e.parentElement && e.parentElement.getBoundingClientRect();
    if (p && p.right > vw + 1) continue;
    offenders.push(`${e.tagName.toLowerCase()}${e.id ? '#' + e.id : ''}${e.classList.length ? '.' + [...e.classList].join('.') : ''} → ${Math.round(r.right)} px`);
  }
  return { scrollWidth: de.scrollWidth, clientWidth: vw, innerWidth: window.innerWidth, offenders: offenders.slice(0, 4) };
}

test.describe('Bez vodorovného přetečení', () => {
  for (const [name, url, layout, prepare, only] of STATES) {
    test(`${name}: ${only === 'desk' ? '' : '320–768 px (mobil), '}${only === 'mobile' ? '' : '1080–1920 px (počítač)'}`.replace(/, $/, ''), async ({ page, app, isMobile }) => {
      test.skip(only === 'mobile' && !isMobile, 'jen mobilní rozvržení');
      test.skip(only === 'desk' && isMobile, 'jen počítač');
      test.setTimeout(90_000);
      const sizes = isMobile ? PHONE : DESK;
      const fails = [];
      for (const [i, [width, height]] of sizes.entries()) {
        await page.setViewportSize({ width, height });
        // omezený pohyb: změna velikosti okna by jinak přerušila přechod mezi obrazovkami
        if (i === 0) await app.open(url, { reducedMotion: 'reduce', ...(layout ? { layout } : {}) });
        else await page.goto(url, { waitUntil: 'domcontentloaded' });
        if (url === '/') await app.timetableReady();
        await prepare(page, width < 1080);
        const m = await page.evaluate(measure);
        if (m.innerWidth !== width || m.scrollWidth > m.clientWidth) {
          fails.push(`${width} px: šířka dokumentu ${m.scrollWidth} px, okno ${m.innerWidth} px${m.offenders.length ? ' | ' + m.offenders.join('; ') : ''}`);
        }
      }
      expect(fails, 'stránka přetéká do strany').toEqual([]);
    });
  }
});

// Přepínač týdne ve Společném volnu a rychlé dny ve Změnách: posuvník je skrytý, takže tlačítko,
// které se nevejde, utíkalo za okraj („Stálý rozvr…“ na 320 px) a nebylo poznat, že tam je.
// Tlačítka se místo toho zúží a popisek se zalomí.
test.describe('Segmenty pohledů bez skrytého posouvání', () => {
  for (const [name, url, sel] of [
    ['společné volno: týden', '/?view=common&with=Teacher:T1,Class:C2A', '#commonWeek'],
    ['změny: rychlé dny', '/?view=changes', '#changesQuickDays'],
  ]) {
    test(`${name}: celý na 320–390 px`, async ({ page, app, isMobile }) => {
      test.skip(!isMobile, 'jen telefon');
      const fails = [];
      for (const [i, width] of [320, 360, 390].entries()) {
        await page.setViewportSize({ width, height: 740 });
        if (i === 0) await app.open(url, { reducedMotion: 'reduce' });
        else await page.goto(url, { waitUntil: 'domcontentloaded' });
        const seg = page.locator(sel);
        await expect(seg.locator('button').first()).toBeVisible();
        const m = await seg.evaluate((e) => ({ sw: e.scrollWidth, cw: e.clientWidth, labels: [...e.querySelectorAll('button')].map(b => b.textContent.trim()) }));
        if (m.sw > m.cw + 1) fails.push(`${width} px: ${m.sw} > ${m.cw} (${m.labels.join(' | ')})`);
      }
      expect(fails, 'segment se nevejde a posouvá se').toEqual([]);
    });
  }
});

// Vybraná hodnota rozbalovacího pole: prohlížeč ji v <select> nezkrátí trojtečkou, jen ořízne. Na
// tabletu (768 px) dostaly Třída a Vyučující ve Změnách čtvrtinu řádku a z „Všichni vyučující“
// zbylo „Všichni vyučujíc“. Měří se šířka textu (canvas, stejné písmo) proti vnitřní šířce pole.
test.describe('Pole s celou vybranou hodnotou', () => {
  for (const [name, url, view] of [
    ['změny', '/?view=changes', '#changesView'],
    ['volné učebny', '/?view=rooms', '#roomsView'],
    ['společné volno', '/?view=common&with=Teacher:T1,Class:C2A', '#commonView'],
  ]) {
    test(`${name}: výchozí hodnoty polí se vejdou`, async ({ page, app, isMobile }) => {
      const sizes = isMobile ? PHONE : DESK;
      const fails = [];
      for (const [i, [width, height]] of sizes.entries()) {
        await page.setViewportSize({ width, height });
        if (i === 0) await app.open(url, { reducedMotion: 'reduce' });
        else await page.goto(url, { waitUntil: 'domcontentloaded' });
        await expect(page.locator(`${view} select`).first()).toBeVisible();
        const cut = await page.locator(view).evaluate((root) => {
          const ctx = document.createElement('canvas').getContext('2d');
          return [...root.querySelectorAll('select')].filter(s => s.offsetParent).flatMap((s) => {
            const cs = getComputedStyle(s);
            ctx.font = `${cs.fontWeight} ${cs.fontSize} ${cs.fontFamily}`;
            const text = s.options[s.selectedIndex] ? s.options[s.selectedIndex].text : '';
            const room = s.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight);
            const need = ctx.measureText(text).width;
            return need > room ? [`#${s.id} „${text}“ ${Math.ceil(need)} > ${Math.floor(room)} px`] : [];
          });
        });
        if (cut.length) fails.push(`${width} px: ${cut.join('; ')}`);
      }
      expect(fails, 'oříznutá hodnota pole').toEqual([]);
    });
  }
});

test.describe('Bez vodorovného přetečení: panel Upozornění', () => {
  const entry = (t, scheduleType, extra = {}) => ({ ...t, scheduleType, groupFilters: [], notificationTypes: { changes: { lesson_removed: true, substitution: true, room_change: true, lesson_added: true, subject_change: false }, reminders: {} }, ...extra });
  // dlouhé jméno vyučujícího a karta s nejdelším shrnutím (skupina, jen tento týden)
  const WATCHED = [
    ...['Actual', 'Next'].map(w => entry({ type: 'Teacher', id: 'T6', name: 'Ing. Tomáš Pokusný' }, w)),
    entry({ type: 'Class', id: 'C2A', name: '2.A' }, 'Actual', { groupFilters: ['1.sk'] }),
  ];
  /** [název, oprávnění, příprava] */
  const STEPS = [
    ['seznam', 'granted', async () => {}],
    ['přidat rozvrh', 'granted', async (panel, page) => { await panel.getByRole('button', { name: 'Přidat rozvrh' }).click(); await page.keyboard.type('i'); await expect(panel.locator('#notifResults .sr-pick').first()).toBeVisible(); }],
    ['detail', 'granted', async (panel) => { await panel.getByRole('button', { name: /^Třída 2\.A / }).click(); await panel.getByRole('switch', { name: 'Připomenout 5 minut předem' }).click(); await expect(panel.locator('.ntf-chip').first()).toBeVisible(); }],
    ['zablokováno s návodem', 'denied', async (panel) => { await panel.getByText('Návod pro jiné zařízení').click(); }],
  ];
  for (const [name, permission, prepare] of STEPS) {
    test(`${name}: 320, 360 a 390 px`, async ({ page, app, isMobile }) => {
      test.skip(!isMobile, 'úzké telefony');
      await page.route('**/api/fcm/preferences/*', (route) => route.fulfill({ json: { watchedTimetables: WATCHED, notificationsEnabled: true, hasTokens: true } }));
      await page.route('**/api/fcm/update-preferences', (route) => route.fulfill({ json: { success: true } }));
      await page.route('**/api/groups/*', (route) => route.fulfill({ json: { groups: ['1.sk', '2.sk', 'TVk1', 'TVk2', 'TVDi'] } }));
      const fails = [];
      for (const [i, width] of [320, 360, 390].entries()) {
        await page.setViewportSize({ width, height: 700 });
        if (i === 0) await app.open('/', { reducedMotion: 'reduce', push: { permission } });
        else await page.goto('/', { waitUntil: 'domcontentloaded' });
        await app.timetableReady();
        await page.click('#moreBtn');
        await page.click('#notifMenuBtn');
        const panel = page.locator('#notificationModal');
        await expect(panel).toHaveAttribute('open', '');
        await prepare(panel, page);
        const m = await page.evaluate(measure);
        const body = await page.locator('#notifBody').evaluate((b) => ({ scroll: b.scrollWidth, client: b.clientWidth }));
        if (m.innerWidth !== width || m.scrollWidth > m.clientWidth || body.scroll > body.client) {
          fails.push(`${width} px: dokument ${m.scrollWidth}/${m.clientWidth}, tělo panelu ${body.scroll}/${body.client}`);
        }
      }
      expect(fails, 'panel přetéká do strany').toEqual([]);
    });
  }
});

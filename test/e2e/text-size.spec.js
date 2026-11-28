// Zvětšené písmo a lupa (WCAG 1.4.4 Změna velikosti textu, 1.4.10 Přizpůsobení obsahu).
// Písmo návrhu G je v rem, takže se řídí velikostí písma nastavenou v prohlížeči (Chrome a Edge:
// Nastavení → Vzhled → Velikost písma, Firefox: Písmo). Test ji nastaví přes CDP (Page.setFontSizes)
// na dvojnásobek výchozích 16 px. S dvojnásobným písmem na telefonu (320 a 390 px) i na počítači
// (1280 a 1920 px) a s lupou prohlížeče 200 % (okno 1280 × 800 a 1920 × 1080 má pak 640 × 400
// a 960 × 540 px CSS) se stránka nesmí posouvat do strany a žádný text se nesmí oříznout ani zkrátit
// trojtečkou.
// Výjimky:
//  - bloky hodin na časové ose (.ev): výška bloku je délka hodiny; řádek, který se nevejde, se skryje
//    celý a na úzké ose se předmět zkrátí na zkratku jako v úzkém sloupci Týdne. Časová osa je
//    dvourozměrné zobrazení (výjimka v 1.4.10), celý obsah hodiny je v jejím detailu a v rozvržení Seznam;
//  - posuvné oblasti (pás karet, pás hodin v přehledu, obsah panelů), které se posunou;
//  - prvky jen pro čtečku (vizuálně skryté);
//  - záměrné přesahy: odznak počtu změn přes roh ikony (.vn-icon), rozbalené výsledky hledání o 4 px
//    širší než pole (.search), pás karet až k okrajům obrazovky (.timetable-grid).
const { test, expect } = require('./support/fixtures');

const PHONE = [[320, 640], [390, 844]];
const DESK = [[1280, 800], [1920, 1080]];
// lupa 200 % na počítači: polovina okna v px CSS, výchozí písmo
const ZOOM = [[640, 400], [960, 540]];

async function openDay(page, isMobile) {
  if (!isMobile) {
    await page.click('#layoutSeg [data-layout="day"]');
    await expect(page.locator('#layoutSeg [data-layout="day"]')).toHaveAttribute('aria-pressed', 'true');
    return;
  }
  if (await page.locator('html[data-screen="day"]').count()) return;
  const today = page.locator('#overview .wr.today');
  await (await today.count() ? today : page.locator('#overview .wr').first()).click();
  await expect(page.locator('html')).toHaveAttribute('data-screen', 'day');
}

const TEACHER = { selected: 'Teacher:T1', label: 'Mgr. Jana Ukázková' };

/** [název, URL, rozvržení nebo { layout, selected, label }, příprava (page, isMobile), jen mobilní / jen počítačové rozvržení] */
const STATES = [
  ['přehled', '/', null, async () => {}, 'mobile'],
  // dlouhé jméno v tlačítku rozvrhu: s velkým písmem se zalomí, nezkrátí
  ['přehled vyučující', '/', TEACHER, async () => {}, 'mobile'],
  ['týden vyučující', '/', TEACHER, async (page) => { await expect(page.locator('.wg-col').first()).toBeVisible(); }, 'desk'],
  ['týden', '/', null, async (page) => { await expect(page.locator('.wg-col').first()).toBeVisible(); }, 'desk'],
  ['den', '/', null, async (page, isMobile) => { await openDay(page, isMobile); await expect(page.locator('.tl').first()).toBeVisible(); }],
  ['seznam', '/', 'compact-list', async (page) => { await openDay(page, true); await expect(page.locator('.ls-row').first()).toBeVisible(); }, 'mobile'],
  ['karty', '/', 'card-view', async (page) => { await openDay(page, true); await expect(page.locator('.card').first()).toBeVisible(); }, 'mobile'],
  ['jen změny', '/', null, async (page, isMobile) => {
    await openDay(page, isMobile);
    if (await page.locator('#onlyChangesBtn[aria-pressed="false"]').count()) await page.locator('#onlyChangesBtn').click();
    await expect(page.locator('.oc-day').first()).toBeVisible();
  }],
  ['změny', '/?view=changes', null, async (page) => { await expect(page.locator('#changesList tbody tr').first()).toBeVisible(); }],
  ['volné učebny', '/?view=rooms', null, async (page) => { await expect(page.locator('#roomsResult .room-link').first()).toBeVisible(); }],
  ['společné volno', '/?view=common&with=Teacher:T1,Class:C2A', null, async (page) => { await expect(page.locator('.common-summary li').first()).toBeVisible(); }],
  ['nastavení', '/', null, async (page) => {
    await page.click('#settingsToggle');
    await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
  }],
  ['detail hodiny', '/', null, async (page) => {
    await page.locator('.lesson').filter({ visible: true }).and(page.locator('[data-changed="true"]')).first().click();
    await expect(page.locator('#lessonModal')).toHaveAttribute('open', '');
  }],
  ['hledání', '/', null, async (page, isMobile) => {
    if (isMobile) {
      await page.click('#searchFab');
      await expect(page.locator('#searchSheet')).toHaveAttribute('open', '');
    } else {
      await page.click('#searchInput');
    }
    await page.keyboard.type('a');
    await expect(page.locator('.sr-row').filter({ visible: true }).first()).toBeVisible();
  }],
];

/** Přetečení stránky, oříznutý a vytékající text (s výjimkami výše) ve čitelném tvaru. */
/** @param {number} width šířka okna; mobilní Chrome při přetečení stránku oddálí (innerWidth > šířka okna) */
function problems(width) {
  const de = document.documentElement;
  const vw = de.clientWidth;
  const name = (e) => `${e.tagName.toLowerCase()}${e.id ? '#' + e.id : ''}${e.classList.length ? '.' + [...e.classList].join('.') : ''}`;
  const out = [];
  if (de.scrollWidth > vw || window.innerWidth !== width) {
    out.push(`stránka ${de.scrollWidth} px, innerWidth ${window.innerWidth} px v okně ${width} px`);
  }
  for (const e of document.querySelectorAll('body *')) {
    const r = e.getBoundingClientRect();
    if (r.width <= 1 || r.height <= 1 || !e.textContent.trim()) continue;
    if (e.closest('.ev, [hidden], .vh, .sr-only')) continue;
    const s = getComputedStyle(e);
    if (s.visibility === 'hidden' || s.clipPath.startsWith('inset(50%')) continue;
    if (e.tagName === 'DIALOG' || /(auto|scroll)/.test(s.overflowX + s.overflowY)) continue;
    const label = `${name(e)} „${e.textContent.trim().replace(/\s+/g, ' ').slice(0, 30)}“`;
    if (s.overflowX !== 'visible' && e.scrollWidth > e.clientWidth + 1) out.push(`${label}: šířka ${e.scrollWidth} > ${e.clientWidth}${s.textOverflow === 'ellipsis' ? ' (…)' : ''}`);
    else if (s.overflowY !== 'visible' && e.scrollHeight > e.clientHeight + 1) out.push(`${label}: výška ${e.scrollHeight} > ${e.clientHeight}`);
  }
  // text, který vytéká z rámečku svého bloku (overflow: visible), např. popisek širší než tlačítko:
  // měří se obdélník textu, ne scrollWidth (ten zvětší i záměrně vysunutý odznak)
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  const range = document.createRange();
  const blockOf = new Map();
  const block = (el) => {
    if (!blockOf.has(el)) blockOf.set(el, el && getComputedStyle(el).display === 'inline' ? block(el.parentElement) : el);
    return blockOf.get(el);
  };
  for (let t = walker.nextNode(); t; t = walker.nextNode()) {
    if (!t.textContent.trim()) continue;
    const box = block(t.parentElement);
    if (!box || box.closest('.ev, thead, [hidden], .vh, .sr-only, .vn-icon, .search, .timetable-grid')) continue;
    const br = box.getBoundingClientRect();
    if (br.width <= 1) continue;
    const s = getComputedStyle(box);
    if (s.visibility === 'hidden' || s.clipPath.startsWith('inset(50%')) continue;
    range.selectNodeContents(t);
    const tr = range.getBoundingClientRect();
    if (tr.width && (tr.right > br.right + 2 || tr.left < br.left - 2)) {
      out.push(`${name(box)} „${t.textContent.trim().slice(0, 30)}“: text ${Math.round(tr.left)}..${Math.round(tr.right)} mimo ${Math.round(br.left)}..${Math.round(br.right)}`);
    }
  }
  return [...new Set(out)].slice(0, 6);
}

/** Velikost písma prohlížeče (px); 16 = výchozí. Platí, dokud je relace CDP otevřená (odpojení ji
 *  vrátí), proto zůstává otevřená do konce testu. Snímek celé stránky (fullPage) ji také vrátí. */
const sessions = new WeakMap();
async function browserFont(page, px) {
  if (!sessions.has(page)) sessions.set(page, await page.context().newCDPSession(page));
  await sessions.get(page).send('Page.setFontSizes', { fontSizes: { standard: px, fixed: 13 } });
}

test.describe('Zvětšené písmo a lupa 200 %', () => {
  test('písmo roste s velikostí písma nastavenou v prohlížeči (rem, ne px)', async ({ page, app, isMobile }) => {
    const sizes = () => page.evaluate(() => [document.body, document.querySelector('#ttTitle'), document.querySelector('.lesson')]
      .map(e => parseFloat(getComputedStyle(e).fontSize)));
    await app.open('/', { reducedMotion: 'reduce' });
    await app.timetableReady();
    await openDay(page, isMobile);
    const base = await sizes();
    await browserFont(page, 32);
    await page.reload({ waitUntil: 'domcontentloaded' });
    await app.timetableReady();
    await openDay(page, isMobile);
    expect(await sizes()).toEqual(base.map(px => 2 * px));
  });

  for (const [name, url, opts, prepare, only] of STATES) {
    const { layout, selected, label } = typeof opts === 'string' ? { layout: opts } : (opts || {});
    test(`${name}: bez přetečení a ořezu`, async ({ page, app, isMobile }) => {
      test.skip(only === 'mobile' && !isMobile, 'jen mobilní rozvržení');
      test.skip(only === 'desk' && isMobile, 'jen počítač');
      test.setTimeout(90_000);
      // [šířka, výška, písmo prohlížeče v px]
      const runs = isMobile
        ? PHONE.map(([w, h]) => [w, h, 32])
        : [...DESK.map(([w, h]) => [w, h, 32]), ...(only === 'desk' ? [] : ZOOM.map(([w, h]) => [w, h, 16]))];
      const fails = [];
      for (const [i, [width, height, font]] of runs.entries()) {
        await page.setViewportSize({ width, height });
        await browserFont(page, font);
        if (i === 0) await app.open(url, { reducedMotion: 'reduce', ...(layout ? { layout } : {}), ...(selected ? { selected } : {}) });
        else await page.goto(url, { waitUntil: 'domcontentloaded' });
        if (url === '/') await app.timetableReady(label);
        await prepare(page, width < 1080);
        // bez zvětšeného písma by test nic neověřil
        expect(await page.evaluate(() => getComputedStyle(document.body).fontSize), `písmo ${font} px`).toBe(`${font * 15 / 16}px`);
        const p = await page.evaluate(problems, width);
        if (p.length) fails.push(`${width} px, písmo ${font * 100 / 16} %: ${p.join('; ')}`);
      }
      expect(fails, 'přetečení nebo oříznutý text').toEqual([]);
    });
  }
});

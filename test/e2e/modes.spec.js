// Zvláštní režimy a pohyb: čára „teď“ bez překreslování a bez nekonečného pulzování, omezený pohyb, zvýšený
// kontrast (iOS a macOS „Zvýšit kontrast“), vysoký kontrast Windows a najetí myší
// na blok hodiny ve světlém režimu.
const { test, expect } = require('./support/fixtures');

// tato spec testuje živé pozadí, takže se pásy hýbou jako u uživatele (support/fixtures.js)
test.use({ liveBackground: true });

function lum([r, g, b]) {
  const l = [r, g, b].map((v) => { v /= 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; });
  return 0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2];
}
const ratio = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };
const parse = (s) => { const v = s.match(/[\d.]+/g).map(Number); return [v[0], v[1], v[2], v.length > 3 ? v[3] : 1]; };

/** Den s čárou „teď“ (mobil: z přehledu, počítač: rozvržení Den). */
async function openToday(page, app, isMobile) {
  await app.timetableReady();
  await app.openDay(isMobile);
  if (!isMobile) await page.click('#layoutSeg [data-layout="day"]');
  await expect(page.locator('.tl .nowline')).toBeVisible();
}

/** Vlastnosti, které mění nekonečné animace na stránce. */
const infiniteAnimations = () => document.getAnimations()
  .filter(a => a.playState === 'running' && a.effect && a.effect.getComputedTiming().iterations === Infinity)
  .map(a => ({
    name: a.animationName || '',
    target: `${a.effect.target?.className || ''}${a.effect.pseudoElement || ''}`,
    props: [...new Set(a.effect.getKeyframes().flatMap(k => Object.keys(k)))].filter(p => !['offset', 'computedOffset', 'easing', 'composite'].includes(p)),
  }));

/** Animace čáry „teď“ (kroužek kolem bodu): vlastnosti, konec v ms a stav. */
const nowLineAnimations = () => document.getAnimations()
  .filter(a => a.effect && a.effect.target && a.effect.target.classList.contains('nowline'))
  .map(a => ({
    target: `nowline${a.effect.pseudoElement || ''}`,
    props: [...new Set(a.effect.getKeyframes().flatMap(k => Object.keys(k)))].filter(p => !['offset', 'computedOffset', 'easing', 'composite'].includes(p)),
    end: a.effect.getComputedTiming().endTime,
  }));

test.describe('Čára „teď“ a pohyb', () => {
  test('bod čáry dýchá jen průhledností a měřítkem a do 5 s se zastaví (kompozitor; WCAG 2.2.2)', async ({ page, app, isMobile }) => {
    await app.open('/', { reducedMotion: 'no-preference' });
    await openToday(page, app, isMobile);
    const anims = await page.evaluate(nowLineAnimations);
    expect(anims.length, 'čára „teď“ má animaci').toBeGreaterThan(0);
    for (const a of anims) {
      expect(a.props.filter(p => p !== 'opacity' && p !== 'transform'), a.target).toEqual([]);
      // pulzování, které trvá déle než 5 s, by potřebovalo tlačítko pro zastavení
      expect(a.end, `${a.target}: konec animace v ms`).toBeLessThanOrEqual(5000);
    }
    // na stránce s rozvrhem se pak nic nehýbe donekonečna. Výjimka: pásy živého pozadí (g-band-*) jsou
    // jediný trvalý pohyb, zapíná ho uživatel (výchozí v tmavém motivu) a zastaví přepínač v Nastavení;
    // jejich pravidla hlídá test/e2e/sky.spec.js (WCAG 2.2.2 má přepínač, který pohyb zastaví).
    const endless = (await page.evaluate(infiniteAnimations)).filter(a => !/^g-band-[abc]$/.test(a.name));
    expect(endless).toEqual([]);
  });

  test('omezený pohyb: nic se samo nepohybuje', async ({ page, app, isMobile }) => {
    await app.open('/', { reducedMotion: 'reduce' });
    await openToday(page, app, isMobile);
    expect(await page.evaluate(infiniteAnimations)).toEqual([]);
  });
});

test.describe('Režimy kontrastu', () => {
  test('zvýšený kontrast (prefers-contrast: more): plné plochy bez skla a plně bílý tlumený text', async ({ page, app, isMobile }) => {
    await page.emulateMedia({ contrast: 'more' });
    await app.open('/', { theme: 'light' });
    await app.timetableReady();
    const s = await page.evaluate((mobile) => {
      const nav = getComputedStyle(document.querySelector(mobile ? '#viewNav' : '#sidebar'));
      const muted = document.querySelector(mobile ? '#viewNav a:not([aria-current])' : '.side-h');
      return { bg: nav.backgroundColor, blur: nav.backdropFilter || nav.webkitBackdropFilter, muted: getComputedStyle(muted).color };
    }, isMobile);
    expect(parse(s.bg)[3], `pozadí lišty ${s.bg}`).toBe(1);
    expect(s.blur).toBe('none');
    expect(s.muted).toBe('rgb(255, 255, 255)');
  });

  test('vysoký kontrast Windows (forced-colors): štítek času „teď“ zůstane čitelný', async ({ page, app, isMobile }) => {
    await page.emulateMedia({ forcedColors: 'active' });
    await app.open('/');
    await openToday(page, app, isMobile);
    const pill = await page.locator('.tl .now-pill').evaluate((el) => {
      const cs = getComputedStyle(el);
      return { text: el.textContent.trim(), adjust: cs.forcedColorAdjust, color: cs.color, bg: cs.backgroundColor };
    });
    expect(pill.text).toMatch(/^\d{1,2}:\d{2}$/);
    // bez forced-color-adjust: none nakreslí Chrome pod text podložku a HighlightText na ní zmizí
    expect(pill.adjust).toBe('none');
    expect(ratio(parse(pill.color), parse(pill.bg))).toBeGreaterThanOrEqual(4.5);
  });

  test('najetí myší na blok hodiny nesníží kontrast tlumeného textu pod 4,5 : 1 (světlý režim)', async ({ page, app, isMobile }) => {
    test.skip(isMobile, 'najetí myší je na počítači');
    await app.open('/', { theme: 'light' });
    await app.timetableReady();
    const block = page.locator('.wg-col .ev:not(.is-cancelled):not(.current-time)').filter({ has: page.locator('.ev-w') }).first();
    await block.hover();
    const s = await block.evaluate((el) => {
      const cs = getComputedStyle(el);
      return { filter: cs.filter, bg: cs.backgroundColor, muted: getComputedStyle(el.querySelector('.ev-w')).color };
    });
    // filtr by zesvětlil i bílý text, který světlejší být nemůže: kontrast by klesl (4,42 : 1)
    expect(s.filter).toBe('none');
    const bg = parse(s.bg), fg = parse(s.muted);
    const text = [0, 1, 2].map(i => fg[3] * fg[i] + (1 - fg[3]) * bg[i]);
    expect(ratio(text, bg)).toBeGreaterThanOrEqual(4.5);
  });
});

test.describe('Režimy: panel Upozornění', () => {
  const entry = (scheduleType, groupFilters) => ({ type: 'Class', id: 'C2A', name: '2.A', scheduleType, groupFilters, notificationTypes: { changes: { lesson_removed: true }, reminders: { next_lesson_room: true } } });

  async function openDetail(page, app, isMobile, opts = {}) {
    await page.route('**/api/fcm/preferences/*', (route) => route.fulfill({ json: { watchedTimetables: [entry('Actual', ['1.sk']), entry('Next', ['1.sk'])], notificationsEnabled: true, hasTokens: true } }));
    await page.route('**/api/groups/*', (route) => route.fulfill({ json: { groups: ['1.sk', '2.sk'] } }));
    await app.open('/', { push: { permission: 'granted' }, reducedMotion: 'reduce', ...opts });
    await app.timetableReady();
    if (isMobile) { await page.click('#moreBtn'); await page.click('#notifMenuBtn'); } else await page.click('#notificationBell');
    const panel = page.locator('#notificationModal');
    // najít a změřit v jednom kroku: panel se po načtení ze serveru překreslí a
    // odpojený prvek by vrátil prázdný styl
    const status = await panel.evaluate((el) => getComputedStyle(el.querySelector('.ntf-status')).borderTopStyle);
    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await expect(panel.locator('.ntf-chip').first()).toBeVisible();
    return { panel, status };
  }

  test('vysoký kontrast Windows (forced-colors): vybraný čip skupiny Highlight, nevybraný se liší; stav a ukázka mají rámeček', async ({ page, app, isMobile }) => {
    await page.emulateMedia({ forcedColors: 'active' });
    const { panel, status } = await openDetail(page, app, isMobile);
    expect(status, 'stavová karta má rámeček').toBe('solid');
    const chip = (name) => panel.getByRole('button', { name }).evaluate((el) => {
      const cs = getComputedStyle(el);
      return { pressed: el.getAttribute('aria-pressed'), bg: cs.backgroundColor, color: cs.color, adjust: cs.forcedColorAdjust };
    });
    const highlight = await page.evaluate(() => { const i = document.createElement('i'); i.style.color = 'Highlight'; document.body.appendChild(i); const c = getComputedStyle(i).color; i.remove(); return c; });
    const on = await chip('1. skupina');
    const off = await chip('2. skupina');
    expect(on.pressed).toBe('true');
    expect(on.adjust).toBe('none');
    expect(on.bg).toBe(highlight);
    expect(ratio(parse(on.color), parse(on.bg))).toBeGreaterThanOrEqual(4.5);
    expect(off.bg, 'nevybraný čip nevypadá jako vybraný').not.toBe(highlight);
    expect(await panel.evaluate((el) => getComputedStyle(el.querySelector('.ntf-preview')).borderTopStyle)).toBe('solid');
  });

  test('omezená průhlednost: panel je plná plocha bez rozmazání, bílý text na čipu skupiny ≥ 4,5 : 1', async ({ page, app, isMobile }) => {
    const { panel } = await openDetail(page, app, isMobile, { storage: { transparency: 'reduced' }, theme: 'light' });
    await expect(page.locator('html')).toHaveAttribute('data-transparency', 'reduced');
    const s = await panel.evaluate((el) => {
      const cs = getComputedStyle(el);
      const chip = getComputedStyle(el.querySelector('.ntf-chip[aria-pressed="false"]'));
      return { bg: cs.backgroundColor, blur: cs.backdropFilter || cs.webkitBackdropFilter, chipBg: chip.backgroundColor, chipColor: chip.color };
    });
    expect(parse(s.bg)[3], `pozadí panelu ${s.bg}`).toBe(1);
    expect(s.blur).toBe('none');
    const sheet = parse(s.bg);
    const chip = parse(s.chipBg);
    const chipOnSheet = [0, 1, 2].map(i => chip[3] * chip[i] + (1 - chip[3]) * sheet[i]);
    expect(ratio(parse(s.chipColor), chipOnSheet)).toBeGreaterThanOrEqual(4.5);
  });
});

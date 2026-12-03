// viewport-fit=cover: stránka sahá pod výřez a zaoblené rohy displeje, takže
// každý prvek u okraje musí sám dodržet env(safe-area-inset-*). Bezpečnou
// oblast telefonu na šířku emuluje Chromium (Emulation.setSafeAreaInsetsOverride).
const { test, expect } = require('./support/fixtures');

const INSET = 47; // iPhone s výřezem na šířku
const INSETS = { top: 0, topMax: 0, left: INSET, leftMax: INSET, right: INSET, rightMax: INSET, bottom: 21, bottomMax: 21 };

async function emulateInsets(page, context) {
  const cdp = await context.newCDPSession(page);
  await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets: INSETS });
}

/**
 * Viditelné prvky uvnitř `rootSelector`, které přesahují do vložek vlevo nebo
 * vpravo (prázdné pole = v pořádku). Pozadí přes celou šířku smí být jen
 * kořen sám.
 */
function outside(page, rootSelector, { self = false } = {}) {
  return page.evaluate(({ rootSelector, inset, self }) => {
    const bad = [];
    const roots = document.querySelectorAll(rootSelector);
    if (!roots.length) return [`${rootSelector} na stránce není`];
    for (const root of roots) {
      const all = [...root.querySelectorAll('*')];
      if (self) all.push(root);
      for (const el of all) {
        // #sky: ozdobné pásy živého pozadí patří k obloze, která záměrně sahá pod stavový řádek (jako body::before)
      if (el.closest('[inert], [hidden], .sr-only, .vh, #sky')) continue;
        if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) continue;
        const b = el.getBoundingClientRect();
        if (b.width < 2 || b.height < 2) continue;
        if (b.right <= 0 || b.left >= innerWidth || b.bottom <= 0 || b.top >= innerHeight) continue; // mimo obrazovku
        if (b.left < inset - 0.5 || b.right > innerWidth - inset + 0.5) {
          bad.push(`${el.tagName.toLowerCase()}${el.id ? '#' + el.id : ''}.${String(el.className.baseVal ?? el.className).split(' ')[0]} ${Math.round(b.left)}..${Math.round(innerWidth - b.right)}`);
        }
      }
    }
    return bad.slice(0, 12);
  }, { rootSelector, inset: INSET, self });
}

async function envWorks(page) {
  return page.evaluate(() => {
    const d = document.createElement('div');
    d.style.cssText = 'position:fixed;left:env(safe-area-inset-left);top:0;width:1px;height:1px';
    document.body.appendChild(d);
    const left = d.getBoundingClientRect().left;
    d.remove();
    return left;
  });
}

test.describe('Bezpečná oblast: telefon na šířku', () => {
  test.beforeEach(async ({ page, context, isMobile }) => {
    test.skip(!isMobile, 'rozvržení telefonu');
    await page.setViewportSize({ width: 844, height: 390 });
    await emulateInsets(page, context);
  });

  test('rám: lišty, hledání, hlášky a toast nesahají pod výřez', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    expect(await envWorks(page), 'emulace bezpečné oblasti').toBe(INSET);
    await page.evaluate(() => {
      for (const id of ['offlineBanner', 'outageBanner', 'updateBanner']) document.getElementById(id).classList.remove('hidden');
      const box = document.createElement('div');
      box.className = 'toast-container';
      box.innerHTML = '<div class="toast g-toast g-glass" style="max-width:none">Zkušební hláška přes celou šířku</div>';
      document.body.appendChild(box);
    });
    for (const sel of ['.topbar', '#banners', '#viewNav', '#searchFab', '.toast-container', '#overview']) {
      expect(await outside(page, sel, { self: sel !== '.toast-container' }), sel).toEqual([]);
    }
    // odkaz „Přeskočit na obsah“
    await page.keyboard.press('Tab');
    await expect(page.locator('.skip-link')).toBeFocused();
    expect(await outside(page, '.skip-link', { self: true }), '.skip-link').toEqual([]);
  });

  const openFromMenu = (opener) => async (page) => { await page.click('#moreBtn'); await page.click(opener); };
  const SHEETS = [
    ['Nastavení', '#settingsModal', (page) => page.click('#settingsToggle')],
    ['Hledání', '#searchSheet', (page) => page.click('#searchFab')],
    ['Upozornění', '#notificationModal', openFromMenu('#notifMenuBtn')],
    ['Oblíbené', '#favoritesModal', openFromMenu('#favoritesBtn')],
    ['Do kalendáře', '#calendarModal', openFromMenu('#calendarBtn')],
  ];
  for (const [name, sheet, open] of SHEETS) {
    test(`panel ${name}: nadpis, zavírací tlačítko a obsah jsou v bezpečné oblasti`, async ({ page, app }) => {
      await app.open('/');
      await app.timetableReady();
      await open(page);
      const dialog = page.locator(sheet);
      await expect(dialog).toHaveAttribute('open', '');
      await page.waitForFunction((s) => document.querySelector(s).getAnimations({ subtree: true }).every(a => a.playState !== 'running' || a.effect.getComputedTiming().iterations === Infinity), sheet);
      // panel sám sahá od okraje k okraji (sklo pod výřezem), obsah ne
      const box = await dialog.boundingBox();
      expect([box.x, box.width]).toEqual([0, 844]);
      expect(await outside(page, `${sheet}`), sheet).toEqual([]);
      const close = await dialog.locator('.g-sheet-head').getByRole('button', { name: /^Zavřít/ }).boundingBox();
      expect(844 - (close.x + close.width)).toBeGreaterThanOrEqual(INSET);
    });
  }

  test('panel Upozornění v detailu rozvrhu: Zpět vlevo i Zavřít vpravo jsou v bezpečné oblasti', async ({ page, app }) => {
    const entry = (scheduleType) => ({ type: 'Class', id: 'C2A', name: '2.A', scheduleType, groupFilters: [], notificationTypes: { changes: { lesson_removed: true } } });
    await page.route('**/api/fcm/preferences/*', (route) => route.fulfill({ json: { watchedTimetables: [entry('Actual'), entry('Next')], notificationsEnabled: false, hasTokens: false } }));
    await app.open('/');
    await app.timetableReady();
    await openFromMenu('#notifMenuBtn')(page);
    const dialog = page.locator('#notificationModal');
    await dialog.getByRole('button', { name: /^Třída 2\.A / }).click();
    await expect(dialog.locator('#notifModalTitle')).toHaveText('Třída 2.A');
    await page.waitForFunction(() => document.querySelector('#notificationModal').getAnimations({ subtree: true }).every(a => a.playState !== 'running' || a.effect.getComputedTiming().iterations === Infinity));
    expect(await outside(page, '#notificationModal'), '#notificationModal').toEqual([]);
    const back = await dialog.getByRole('button', { name: 'Zpět na Upozornění' }).boundingBox();
    expect(back.x).toBeGreaterThanOrEqual(INSET);
    const close = await dialog.getByRole('button', { name: 'Zavřít upozornění' }).boundingBox();
    expect(844 - (close.x + close.width)).toBeGreaterThanOrEqual(INSET);
  });

  test('detail hodiny: obsah je v bezpečné oblasti', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await app.openDay(true);
    await page.locator('#timetable .lesson').first().click();
    await expect(page.locator('#lessonModal')).toHaveAttribute('open', '');
    await page.waitForFunction(() => document.querySelector('#lessonModal').getAnimations({ subtree: true }).every(a => a.playState !== 'running'));
    expect(await outside(page, '#lessonModal'), '#lessonModal').toEqual([]);
  });
});

// iPhone s Dynamic Island na výšku v aplikaci na ploše (black-translucent): stránka sahá pod stavový řádek
const PORTRAIT = { top: 59, topMax: 59, left: 0, leftMax: 0, right: 0, rightMax: 0, bottom: 34, bottomMax: 34 };

/** Viditelné prvky, které do pásu stavového řádku (0 … top) něco kreslí: text, obrázek nebo vlastní pozadí. */
function inStatusBar(page, top) {
  return page.evaluate((top) => {
    const bad = [];
    for (const el of document.body.querySelectorAll('*')) {
      // #sky: ozdobné pásy živého pozadí patří k obloze, která záměrně sahá pod stavový řádek (jako body::before)
      if (el.closest('[inert], [hidden], .sr-only, .vh, #sky')) continue;
      if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) continue;
      const b = el.getBoundingClientRect();
      if (b.width < 2 || b.height < 2 || b.bottom <= 0.5 || b.top >= top - 0.5) continue;
      const cs = getComputedStyle(el);
      const paints = /^(img|svg|video|canvas)$/i.test(el.tagName)
        || [...el.childNodes].some(n => n.nodeType === 3 && n.textContent.trim())
        || !/rgba\(0, 0, 0, 0\)|transparent/.test(cs.backgroundColor) || cs.backgroundImage !== 'none';
      if (paints) bad.push(`${el.tagName.toLowerCase()}${el.id ? '#' + el.id : ''}.${String(el.className.baseVal ?? el.className).split(' ')[0]} ${Math.round(b.top)}..${Math.round(b.bottom)}`);
    }
    return bad.slice(0, 12);
  }, top);
}

test.describe('Bezpečná oblast: telefon na výšku pod stavovým řádkem', () => {
  test.beforeEach(async ({ page, context, isMobile }) => {
    test.skip(!isMobile, 'telefon');
    const cdp = await context.newCDPSession(page);
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets: PORTRAIT });
  });

  test('do pásu stavového řádku nic nevyčnívá: přehled, den a ostatní pohledy', async ({ page, app, isMobile }) => {
    await app.open('/');
    await app.timetableReady();
    expect(await page.evaluate(() => {
      const d = document.createElement('div');
      d.style.cssText = 'position:fixed;top:env(safe-area-inset-top);left:0;width:1px;height:1px';
      document.body.appendChild(d);
      const t = d.getBoundingClientRect().top;
      d.remove();
      return t;
    }), 'emulace bezpečné oblasti').toBe(PORTRAIT.top);
    expect(await inStatusBar(page, PORTRAIT.top), 'přehled').toEqual([]);
    await app.openDay(isMobile);
    expect(await inStatusBar(page, PORTRAIT.top), 'den').toEqual([]);
    for (const view of ['changes', 'rooms', 'common']) {
      await page.click(`#viewNav a[data-view="${view}"]`);
      await expect(page.locator('html')).toHaveAttribute('data-view', view);
      expect(await inStatusBar(page, PORTRAIT.top), view).toEqual([]);
    }
  });

  test('obsah posunutý pod stavový řádek zakryje pás oblohy, bez výřezu pás nic nezabírá', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    const band = () => page.evaluate(() => {
      const cs = getComputedStyle(document.body, '::after');
      return { position: cs.position, top: cs.top, height: cs.height, image: cs.backgroundImage !== 'none', events: cs.pointerEvents, z: Number(cs.zIndex) };
    });
    const zTabbar = await page.evaluate(() => Number(getComputedStyle(document.documentElement).getPropertyValue('--z-tabbar')));
    expect(await band()).toEqual({ position: 'fixed', top: '0px', height: `${PORTRAIT.top}px`, image: true, events: 'none', z: zTabbar });
    const cdp = await page.context().newCDPSession(page);
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets: { ...PORTRAIT, top: 0, topMax: 0 } });
    expect((await band()).height).toBe('0px');
  });

  test('kiosk na telefonu: hlavička i patička jsou v bezpečné oblasti', async ({ page, app }) => {
    await app.open('/?kiosk=changes');
    await expect(page.locator('.k-row').first()).toBeVisible();
    const box = await page.evaluate(() => {
      const r = (s) => document.querySelector(s).getBoundingClientRect();
      return { head: r('.kiosk-head').top, foot: innerHeight - r('.kiosk-foot').bottom };
    });
    expect(box.head).toBeGreaterThanOrEqual(PORTRAIT.top);
    expect(box.foot).toBeGreaterThanOrEqual(PORTRAIT.bottom);
    expect(await inStatusBar(page, PORTRAIT.top), 'kiosk').toEqual([]);
  });
});

test.describe('Bezpečná oblast: počítač a kiosk', () => {
  test.beforeEach(async ({ page, context, isMobile }) => {
    test.skip(isMobile, 'rozvržení počítače');
    await emulateInsets(page, context);
  });

  test('postranní panel, obsah, lišta pohledu a toast', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    expect(await envWorks(page), 'emulace bezpečné oblasti').toBe(INSET);
    await page.evaluate(() => {
      const box = document.createElement('div');
      box.className = 'toast-container';
      box.innerHTML = '<div class="toast g-toast g-glass">Zkušební hláška</div>';
      document.body.appendChild(box);
    });
    for (const sel of ['#sidebar', '.topbar', '#timetableView', '.toast-container']) {
      expect(await outside(page, sel, { self: sel !== '.toast-container' }), sel).toEqual([]);
    }
    await page.click('a[data-view="changes"]');
    await expect(page.locator('html')).toHaveAttribute('data-view', 'changes');
    for (const sel of ['.topbar', '#changesView']) expect(await outside(page, sel, { self: true }), sel).toEqual([]);
  });

  test('kiosk: tabule nesahá pod okraje', async ({ page, app }) => {
    await app.open('/?kiosk=changes');
    await expect(page.locator('.k-row').first()).toBeVisible();
    expect(await outside(page, '#kioskView'), '#kioskView').toEqual([]);
  });
});

// Spodní vložka iPhonu s domovskou lištou (34 px): posuvné tělo panelu sahá k fyzickému spodku,
// obsah se dá vyrolovat nad lištu a nad tělem není pás pozadí panelu (snímky iphone-23, iphone-24).
const HOME_BAR = { top: 59, topMax: 59, left: 0, leftMax: 0, right: 0, rightMax: 0, bottom: 34, bottomMax: 34 };

test.describe('Bezpečná oblast: spodní vložka panelů na telefonu', () => {
  test.beforeEach(async ({ page, context, isMobile }) => {
    test.skip(!isMobile, 'telefon');
    const cdp = await context.newCDPSession(page);
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets: HOME_BAR });
  });

  /** Geometrie posuvného těla panelu odrolovaného úplně dolů. */
  function scrolledToEnd(page, sheet) {
    return page.evaluate((sheet) => {
      const dialog = document.querySelector(sheet);
      const body = dialog.querySelector('.g-sheet-body');
      body.scrollTop = body.scrollHeight;
      const rect = body.getBoundingClientRect();
      const visible = [...body.children].filter(el => el.getClientRects().length && el.getBoundingClientRect().height > 0);
      const last = visible[visible.length - 1].getBoundingClientRect();
      return {
        innerH: innerHeight,
        dialogBottom: dialog.getBoundingClientRect().bottom,
        bodyBottom: rect.bottom,
        dialogPaddingBottom: parseFloat(getComputedStyle(dialog).paddingBottom),
        bodyPaddingBottom: parseFloat(getComputedStyle(body).paddingBottom),
        lastBottom: last.bottom,
        // co je pod spodkem posuvné oblasti: musí to být tělo panelu, ne vnitřní padding dialogu
        atBottomEdge: document.elementFromPoint(innerWidth / 2, innerHeight - 2)?.closest(`${sheet} .g-sheet-body`) != null,
      };
    }, sheet);
  }

  test('panel na telefonu nemá spodní padding, tělo má calc(24px + domovská lišta) a s klávesnicí jen 24 px', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await page.click('#settingsToggle');
    const dialog = page.locator('#settingsModal');
    await expect(dialog).toHaveAttribute('open', '');
    await page.waitForFunction(() => document.querySelector('#settingsModal').getAnimations({ subtree: true }).every(a => a.playState !== 'running'));
    const padding = () => dialog.evaluate((el) => ({
      dialog: getComputedStyle(el).paddingBottom,
      body: getComputedStyle(el.querySelector('.g-sheet-body')).paddingBottom,
    }));
    expect(await padding()).toEqual({ dialog: '0px', body: `${24 + HOME_BAR.bottom}px` });
    await page.evaluate(() => document.documentElement.setAttribute('data-keyboard', ''));
    expect(await padding(), 'klávesnice: vložka se ruší').toEqual({ dialog: '0px', body: '24px' });
    await page.evaluate(() => document.documentElement.removeAttribute('data-keyboard'));
  });

  for (const [w, h] of [[390, 844], [430, 932]]) {
    test(`Nastavení odrolované dolů sahá ke spodku a poslední položka je nad lištou (${w}×${h})`, async ({ page, app }) => {
      await page.setViewportSize({ width: w, height: h });
      await app.open('/');
      await app.timetableReady();
      await page.click('#settingsToggle');
      await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
      await page.waitForFunction(() => document.querySelector('#settingsModal').getAnimations({ subtree: true }).every(a => a.playState !== 'running'));
      const g = await scrolledToEnd(page, '#settingsModal');
      expect(g.dialogPaddingBottom, 'vložka není paddingem dialogu').toBe(0);
      expect(g.bodyPaddingBottom, 'vložka je v posuvném těle: 24 px + domovská lišta').toBe(24 + HOME_BAR.bottom);
      expect(g.bodyBottom, 'tělo končí u fyzického spodku').toBeCloseTo(g.dialogBottom, 0);
      expect(g.atBottomEdge, 'pod posuvnou oblastí je tělo panelu').toBe(true);
      expect(g.lastBottom, 'poslední položka se vyrolovala nad lištu').toBeLessThanOrEqual(g.innerH - HOME_BAR.bottom - 24 + 1);
    });

    test(`Hledání s výsledky: seznam sahá ke spodku a poslední výsledek je nad lištou (${w}×${h})`, async ({ page, app }) => {
      await page.setViewportSize({ width: w, height: h });
      await app.open('/');
      await app.timetableReady();
      await page.click('#searchFab');
      await expect(page.locator('#searchSheet')).toHaveAttribute('open', '');
      await page.waitForFunction(() => document.querySelector('#searchSheet').getAnimations({ subtree: true }).every(a => a.playState !== 'running'));
      await page.fill('#searchInput', 'A');
      await expect(page.locator('#searchSlotSheet').locator('button, a').first()).toBeVisible();
      const g = await scrolledToEnd(page, '#searchSheet');
      expect(g.dialogPaddingBottom).toBe(0);
      expect(g.bodyPaddingBottom).toBe(24 + HOME_BAR.bottom);
      expect(g.bodyBottom).toBeCloseTo(g.dialogBottom, 0);
      expect(g.atBottomEdge).toBe(true);
      expect(g.lastBottom).toBeLessThanOrEqual(g.innerH - HOME_BAR.bottom - 24 + 1);
    });
  }
});

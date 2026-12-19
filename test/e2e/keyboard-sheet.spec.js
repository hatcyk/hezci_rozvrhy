// Hledání při otevřené klávesnici iOS (snímky 7805 a 7807). Klávesnice iOS layout viewport nezmenší,
// jen ho zakryje a viditelnou oblast případně posune dolů; position: fixed se počítá od layout
// viewportu. Chromium klávesnici iOS neumí, proto test podstrčí visualViewport s rozměry naměřenými
// v iOS Simulatoru 26.5 (aplikace na ploše: klávesnice s lištou 403 px z 874) a pošle jeho události.
const { test, expect } = require('./support/fixtures');

const INSETS = { top: 59, topMax: 59, left: 0, leftMax: 0, right: 0, rightMax: 0, bottom: 34, bottomMax: 34 };
const KB = 390; // 403 px z 874 přepočtené na 844

/** Podstrčí rozměry visualViewport (klávesnice, posun) a pošle resize + scroll. */
async function keyboard(page, { open = true, offsetTop = 0 } = {}) {
  await page.evaluate(({ kb, open, offsetTop }) => {
    const vv = window.visualViewport;
    const h = open ? innerHeight - kb : innerHeight;
    Object.defineProperty(vv, 'height', { configurable: true, get: () => h });
    Object.defineProperty(vv, 'offsetTop', { configurable: true, get: () => (open ? offsetTop : 0) });
    vv.dispatchEvent(new Event('resize'));
    vv.dispatchEvent(new Event('scroll'));
  }, { kb: KB, open, offsetTop });
  // viewport.js zapisuje nejvýš jednou za snímek: počkat, až zápis doběhne
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
}

const box = (page, sel) => page.locator(sel).evaluate(el => { const b = el.getBoundingClientRect(); return { top: b.top, bottom: b.bottom }; });

test.describe('Hledání s klávesnicí na telefonu', () => {
  test.beforeEach(async ({ page, context, isMobile }) => {
    test.skip(!isMobile, 'telefon');
    const cdp = await context.newCDPSession(page);
    await cdp.send('Emulation.setSafeAreaInsetsOverride', { insets: INSETS });
  });

  test('panel vyplní viditelnou oblast nad klávesnicí, stránka pod ním stojí a lišta zmizí', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    // posun o 400 px, a když je stránka kratší (Přehled na telefonu), o co nejvíc; měří se skutečná poloha
    await page.evaluate(() => window.scrollTo(0, 400));
    const startY = await page.evaluate(() => Math.round(scrollY));
    expect(startY).toBeGreaterThan(300);
    const pageTop = await box(page, '#overview');
    await page.click('#searchFab');
    const sheet = page.locator('#searchSheet');
    await expect(sheet).toHaveAttribute('open', '');
    await expect(page.locator('#searchInput')).toBeFocused();
    await page.waitForFunction(() => document.querySelector('#searchSheet').getAnimations().every(a => a.playState !== 'running'));

    // stránka pod panelem se neposune a sama posouvat nejde
    expect(await box(page, '#overview')).toEqual(pageTop);
    expect(await page.evaluate(() => document.scrollingElement.scrollHeight <= innerHeight + 1), 'pozadí je zamčené').toBe(true);
    // plovoucí lišta a lupa se pod panelem neukazují
    await expect(page.locator('#viewNav')).toBeHidden();
    await expect(page.locator('#searchFab')).toBeHidden();

    for (const offsetTop of [0, 300]) {
      await keyboard(page, { offsetTop });
      // proměnné jsou na otevřeném panelu, <html> žádné inline --vv-* nemá (jinak by se přepočítával celý dokument)
      expect(await page.evaluate(() => document.documentElement.style.getPropertyValue('--vv-h')), 'html bez --vv-h').toBe('');
      expect(await page.evaluate(() => document.querySelector('#searchSheet').style.getPropertyValue('--vv-h')), 'panel má --vv-h').toBe(`${844 - KB}px`);
      const visTop = offsetTop;
      const visBottom = offsetTop + 844 - KB;
      const s = await box(sheet, ':scope');
      expect(s.top, `panel pod stavovým řádkem (posun ${offsetTop})`).toBeGreaterThanOrEqual(visTop + INSETS.top - 0.5);
      // panel sahá až na spodek obrazovky (pod průhlednou lištou klávesnice iOS 26 nesmí prosvítat stránka),
      // jeho obsah ale končí u klávesnice: o její výšku je panel dole vycpaný
      expect(Math.abs(s.bottom - 844), `panel sahá na spodek obrazovky (posun ${offsetTop})`).toBeLessThanOrEqual(1);
      const pad = await sheet.evaluate(el => parseFloat(getComputedStyle(el).paddingBottom));
      expect(Math.abs(s.bottom - pad - visBottom), `obsah panelu končí u klávesnice (posun ${offsetTop})`).toBeLessThanOrEqual(1);
      const input = await box(page, '#searchInput');
      expect(input.top).toBeGreaterThanOrEqual(visTop + INSETS.top);
      expect(input.bottom).toBeLessThanOrEqual(visBottom);
      // tělo panelu končí nad klávesnicí; posouvá se okno seznamu v něm, ne tělo (to by ořízlo rámeček pole)
      const list = await box(page, '#searchSlotSheet');
      expect(list.bottom).toBeLessThanOrEqual(visBottom + 0.5);
      expect(await page.locator('#searchResults').evaluate(el => getComputedStyle(el).overflowY)).toBe('auto');
      expect(await page.locator('#searchSlotSheet').evaluate(el => getComputedStyle(el).overflowY)).toBe('visible');
    }

    // klávesnice zmizí: panel zase od spodního okraje, po zavření stránka na původním místě a lišta zpět
    await keyboard(page, { open: false });
    expect(Math.round((await box(sheet, ':scope')).bottom)).toBe(844);
    await page.keyboard.press('Escape');
    await expect(sheet).not.toHaveAttribute('open', '');
    expect(await page.evaluate(() => Math.round(scrollY))).toBe(startY);
    expect(await box(page, '#overview')).toEqual(pageTop);
    await expect(page.locator('#viewNav')).toBeVisible();
    await expect(page.locator('#searchFab')).toBeVisible();
  });

  // Snímek z telefonu: při posunu seznamu zmizelo pole hledání a seznam byl nahoře i dole useknutý rovnou hranou.
  test('pole hledání stojí, posouvá se jen zaoblené okno seznamu a končí nad klávesnicí', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await page.click('#searchFab');
    await expect(page.locator('#searchSheet')).toHaveAttribute('open', '');
    await page.waitForFunction(() => document.querySelector('#searchSheet').getAnimations({ subtree: true }).every(a => a.playState !== 'running'));
    await keyboard(page);
    const visBottom = 844 - KB;
    const measure = () => page.evaluate(() => {
      const results = document.querySelector('#searchResults');
      const r = results.getBoundingClientRect();
      const f = document.querySelector('#searchSheet .search-field').getBoundingClientRect();
      const cs = getComputedStyle(results);
      const last = [...results.querySelectorAll('.sr-pick')].pop().getBoundingClientRect();
      return {
        fieldTop: f.top, fieldBottom: f.bottom, top: r.top, bottom: r.bottom, scrollTop: results.scrollTop,
        overflows: results.scrollHeight > results.clientHeight + 1, overflowY: cs.overflowY,
        radius: parseFloat(cs.borderBottomLeftRadius), lastBottom: last.bottom,
        bodyScrolls: (() => { const b = document.querySelector('#searchSlotSheet'); return b.scrollHeight > b.clientHeight + 1; })(),
      };
    });
    const before = await measure();
    expect(before.overflows, 'seznam se do okna nevejde (jinak test nic neměří)').toBe(true);
    expect(before.overflowY).toBe('auto');
    expect(before.bodyScrolls, 'tělo panelu se neposouvá, posouvá se okno seznamu').toBe(false);
    expect(before.radius, 'okno seznamu je dole zaoblené').toBeGreaterThanOrEqual(10);
    expect(before.top, 'okno začíná pod polem').toBeGreaterThanOrEqual(before.fieldBottom + 8);
    expect(before.bottom, 'okno končí s odstupem nad klávesnicí').toBeLessThanOrEqual(visBottom - 8);
    expect(before.lastBottom, 'poslední položka je zatím pod oknem').toBeGreaterThan(before.bottom);

    // žlutý rámeček pole (outline 3 px + odstup 2 px) je celý vidět: tělo panelu nic neořezává a rámeček
    // nesahá pod nadpis (snímek 19. 12., 15:55: horní hrana rámečku byla useknutá)
    const ring = await page.evaluate(() => {
      const f = document.querySelector('#searchSheet .search-field');
      const cs = getComputedStyle(f);
      return {
        outline: cs.outlineStyle,
        top: f.getBoundingClientRect().top - parseFloat(cs.outlineOffset) - parseFloat(cs.outlineWidth),
        headBottom: document.querySelector('#searchSheet .g-sheet-head').getBoundingClientRect().bottom,
        bodyOverflow: getComputedStyle(document.querySelector('#searchSlotSheet')).overflowY,
      };
    });
    expect(ring.outline, 'pole s fokusem má rámeček').toBe('solid');
    expect(ring.bodyOverflow, 'tělo panelu není posuvník (ořízlo by rámeček)').toBe('visible');
    expect(ring.top, 'rámeček začíná pod nadpisem').toBeGreaterThanOrEqual(ring.headBottom);

    await page.locator('#searchResults').evaluate(el => { el.scrollTop = el.scrollHeight; });
    const after = await measure();
    expect(after.scrollTop).toBeGreaterThan(0);
    expect(after.fieldTop, 'pole při posunu seznamu stojí').toBe(before.fieldTop);
    expect(after.bottom).toBe(before.bottom);
    expect(after.lastBottom, 'poslední položka se dá dorolovat do okna').toBeLessThanOrEqual(after.bottom + 0.5);
    await expect(page.locator('#searchInput')).toBeFocused();
  });

  test('tah prstem v panelu posune jen seznam, stránku pod panelem ne; po zavření se tahy nehlídají', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await page.click('#searchFab');
    await expect(page.locator('#searchSheet')).toHaveAttribute('open', '');
    await page.waitForFunction(() => document.querySelector('#searchSheet').getAnimations({ subtree: true }).every(a => a.playState !== 'running'));
    await keyboard(page);
    // syntetický tah: touchstart a jeden touchmove o dy px (kladné = prst dolů); vrací, zda ho stránka zastavila
    const drag = (sel, dy, fingers = 1) => page.evaluate(({ sel, dy, fingers }) => {
      const target = document.querySelector(sel);
      const r = target.getBoundingClientRect();
      const x = r.left + 20, y = r.top + r.height / 2;
      const at = (yy) => Array.from({ length: fingers }, (_, i) => new Touch({ identifier: i + 1, target, clientX: x + i * 30, clientY: yy }));
      const ev = (type, yy, touches = at(yy)) => new TouchEvent(type, { bubbles: true, cancelable: true, touches, targetTouches: touches, changedTouches: at(yy) });
      target.dispatchEvent(ev('touchstart', y));
      const move = ev('touchmove', y + dy);
      target.dispatchEvent(move);
      target.dispatchEvent(ev('touchend', y + dy, []));
      return move.defaultPrevented;
    }, { sel, dy, fingers });

    expect(await drag('#searchResults .sr-pick', -24), 'prst nahoru na seznamu: seznam se posune').toBe(false);
    expect(await drag('#searchResults .sr-pick', 24), 'prst dolů, seznam úplně nahoře: nic se nehne').toBe(true);
    expect(await drag('#searchSheet .g-sheet-head', -24), 'nadpis panelu').toBe(true);
    expect(await drag('#searchInput', 24), 'pole hledání').toBe(true);
    expect(await drag('#searchSheet .g-sheet-head', -24, 2), 'dva prsty (zvětšení v kartě prohlížeče) nechá být').toBe(false);
    await page.locator('#searchResults').evaluate(el => { el.scrollTop = 120; });
    expect(await drag('#searchResults', 24), 'prst dolů, seznam posunutý: vrátí se').toBe(false);

    await page.click('#searchSheetClose');
    await page.waitForFunction(() => !document.querySelector('#searchSheet').open && document.body.style.position === '');
    expect(await drag('#overview', 24), 'bez panelu se stránka posouvá jako dřív').toBe(false);
  });

  test('klávesnice mimo panel: sledování je vypnuté, lišta a lupa zůstávají (pole mimo panely lišta nezakrývá)', async ({ page, app }) => {
    await app.open('/?view=common');
    await expect(page.locator('#commonTitle')).toBeVisible();
    await expect(page.locator('#viewNav')).toBeVisible();
    await keyboard(page);
    await expect(page.locator('html')).not.toHaveAttribute('data-keyboard', '');
    await expect(page.locator('#viewNav')).toBeVisible();
    await expect(page.locator('#searchFab')).toBeVisible();
    await keyboard(page, { open: false });
    await expect(page.locator('#viewNav')).toBeVisible();
  });
});

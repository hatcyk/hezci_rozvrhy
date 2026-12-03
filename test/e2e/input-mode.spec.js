// Žlutý rámeček jen z klávesnice (ZADANI-kolo5, úkol 1): na iPhonu WebKit kreslil :focus-visible
// i na fokus, který vrátil skript nebo prohlížeč po ťuknutí (tlačítko po zavření panelu, <dialog>
// po showModal()). Po dotyku se obrys nekreslí, fokus zůstává (čtečky); z klávesnice zůstává zlatý.
// Chromium po skutečném dotyku focus-visible vynutit nejde (focus({ focusVisible: true }) pak nic
// neudělá), proto se stav WebKitu napodobí: data-input="pointer" + fokus s :focus-visible skriptem.
// Měří se vypočtený outline-style. Běží jen v profilu mobil (hasTouch).
const { test, expect } = require('./support/fixtures');

const outline = (page, sel) => page.locator(sel).evaluate(el => getComputedStyle(el).outlineStyle);
const activeOutline = (page) => page.evaluate(() => getComputedStyle(document.activeElement).outlineStyle);

test.describe('Žlutý rámeček po ťuknutí (dotyk)', () => {
  test.skip(({ isMobile }) => !isMobile, 'dotyk: profil mobil má hasTouch');

  test('ťuknutí na ozubené kolo a zavření Nastavení: obrys není ani na panelu, ani na tlačítku', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await page.tap('#settingsToggle');
    const sheet = page.locator('#settingsModal');
    await expect(sheet).toHaveAttribute('open', '');
    // způsob ovládání: dotyk nastaví data-input="pointer" (modul input-mode.js)
    await expect(page.locator('html')).toHaveAttribute('data-input', 'pointer');
    await page.waitForFunction(() => document.querySelector('#settingsModal').getAnimations().every(a => a.playState !== 'running'));
    expect(await activeOutline(page), 'fokus v panelu po otevření').toBe('none');
    expect(await outline(page, '#settingsModal'), 'panel').toBe('none');

    await page.tap('#settingsModalClose');
    await expect(sheet).not.toHaveAttribute('open', '');
    await expect(page.locator('#settingsToggle')).toBeFocused();
    expect(await outline(page, '#settingsToggle'), 'ozubené kolo po zavření').toBe('none');
  });

  test('WebKit: fokus vynucený s :focus-visible v režimu pointer nekreslí obrys (tlačítko i panel)', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await page.tap('#settingsToggle');
    await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
    await page.waitForFunction(() => document.querySelector('#settingsModal').getAnimations().every(a => a.playState !== 'running'));
    // napodobení WebKitu: fokus, který se počítá jako focus-visible (Chromium ho zdědí od předchozího
    // fokusu z klávesnice), a potom režim pointer, jaký nastaví dotyk
    await page.keyboard.press('Tab');
    await page.evaluate(() => {
      document.getElementById('settingsModalClose').focus();
      document.documentElement.setAttribute('data-input', 'pointer');
    });
    expect(await page.evaluate(() => document.getElementById('settingsModalClose').matches(':focus-visible')), 'vynucený focus-visible').toBe(true);
    expect(await activeOutline(page), 'zavírací tlačítko v režimu pointer').toBe('none');
    expect(await outline(page, '#settingsModal'), 'panel v režimu pointer').toBe('none');
  });

  test('Tab z klávesnice po ťuknutí: obrys je zlatý, 3 px', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await page.tap('#settingsToggle');
    await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
    await page.keyboard.press('Tab');
    await expect(page.locator('html')).toHaveAttribute('data-input', 'keyboard');
    const cs = await page.evaluate(() => {
      const s = getComputedStyle(document.activeElement);
      return { style: s.outlineStyle, width: s.outlineWidth };
    });
    expect(cs).toEqual({ style: 'solid', width: '3px' });
  });

  test('kontejner s tabindex="-1" nikdy neukazuje obrys, ani po klávesnici', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await page.tap('#settingsToggle');
    await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
    await page.keyboard.press('Tab');
    await page.evaluate(() => {
      const d = document.getElementById('settingsModal');
      d.setAttribute('tabindex', '-1');
      d.focus();
    });
    expect(await activeOutline(page)).toBe('none');
  });

  test('textové pole si kreslí svůj stav i po ťuknutí: hledání má zlatý rámeček kolem pole', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await page.tap('#searchFab');
    await expect(page.locator('#searchInput')).toBeFocused();
    await page.waitForFunction(() => document.querySelector('#searchSheet').getAnimations().every(a => a.playState !== 'running'));
    expect(await outline(page, '.search-field'), 'rámeček pole hledání').toBe('solid');
  });
});

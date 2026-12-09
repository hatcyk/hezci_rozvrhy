// Živé pozadí (Nastavení → Vzhled → Animované pozadí, návrh pozadi-navrh.html): tři světelné pásy v tmavém motivu.
// Bez pohybu (vypnuto, omezený pohyb, kiosk) zůstanou staticky na místě. Pohyb jen transform a opacity,
// délky 19, 27 a 23 s; na počítači je pás r-a skrytý (roli vlny má .g-wave). WCAG 2.2.2: stejný přepínač
// pohyb zastaví a spustí. Výchozí je zapnuto v tmavém motivu; kdo výslovně vypnul, zůstává vypnutý.
const { test, expect, axeViolations } = require('./support/fixtures');

// tato spec testuje živé pozadí, takže se pásy hýbou jako u uživatele (support/fixtures.js)
test.use({ liveBackground: true });

const STATIC = { background: 'static' };

/** Běžící animace pásů: název, stav, délka cyklu a animované vlastnosti. */
const bandAnimations = (page) => page.evaluate(() => document.getAnimations()
  .filter(a => /^g-band-[abc]$/.test(a.animationName || ''))
  .map(a => ({
    name: a.animationName,
    state: a.playState,
    duration: a.effect.getComputedTiming().duration,
    iterations: a.effect.getComputedTiming().iterations,
    props: [...new Set(a.effect.getKeyframes().flatMap(k => Object.keys(k)))]
      .filter(p => !['offset', 'computedOffset', 'easing', 'composite'].includes(p)),
  })));
const skyDisplay = (page) => page.evaluate(() => getComputedStyle(document.getElementById('sky')).display);
const bandDisplay = (page, name) => page.evaluate((n) => getComputedStyle(document.querySelector(`#sky .${n}`)).display, name);

async function openSettings(page) {
  await page.click('#settingsToggle');
  await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
}

test.describe('Živé pozadí', () => {
  test('výchozí v tmavém motivu: pásy se pohybují, přepínač je zapnutý', async ({ page, app, isMobile }) => {
    await app.open('/');
    await app.timetableReady();
    const anims = await bandAnimations(page);
    // na počítači je r-a skrytý (display none, animace nemá), na mobilu a tabletu nahrazuje vlnu
    expect(anims.map(a => a.name).sort()).toEqual(isMobile ? ['g-band-a', 'g-band-b', 'g-band-c'] : ['g-band-b', 'g-band-c']);
    expect(await skyDisplay(page)).toBe('block');
    await openSettings(page);
    await expect(page.getByRole('switch', { name: 'Animované pozadí' })).toBeChecked();
  });

  test('pásy jsou širší než okno (bez ostré hrany vpravo) a stránka se nerozšíří', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    const m = await page.evaluate(() => ({
      vw: document.documentElement.clientWidth,
      scroll: document.documentElement.scrollWidth,
      bands: [...document.querySelectorAll('#sky svg')]
        .filter(s => getComputedStyle(s).display !== 'none')
        .map(s => s.getBoundingClientRect().width),
    }));
    // inset -12 % a šířka 124 %: obecné svg { max-width: 100% } nesmí pás zúžit (záře by vpravo končila hranou)
    for (const w of m.bands) expect(w).toBeGreaterThan(m.vw * 1.2);
    // podklad pod hlavičkou ani pásy nesmí stránku rozšířit (vodorovné posouvání na telefonu)
    expect(m.scroll).toBeLessThanOrEqual(m.vw);
  });

  test('světlý motiv bez volby: pásy nejsou, nic se nehýbe, přepínač vypnutý', async ({ page, app }) => {
    await app.open('/', { theme: 'light' });
    await app.timetableReady();
    expect(await bandAnimations(page)).toEqual([]);
    expect(await skyDisplay(page)).toBe('none');
    await openSettings(page);
    await expect(page.getByRole('switch', { name: 'Animované pozadí' })).not.toBeChecked();
  });

  test('vypnutí zastaví pohyb, pásy zůstanou staticky na místě; zapnutí platí hned a vydrží obnovení', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await openSettings(page);
    const sw = page.getByRole('switch', { name: 'Animované pozadí' });
    // cíl aspoň 44 × 44 px a ovládání klávesnicí
    const box = await sw.boundingBox();
    expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
    await sw.focus();
    await page.keyboard.press('Space');
    await expect(sw).not.toBeChecked();
    await expect(page.locator('html')).toHaveAttribute('data-background', 'static');
    expect(await bandAnimations(page)).toEqual([]);
    expect(await skyDisplay(page)).toBe('block');
    expect(await bandDisplay(page, 'r-b')).toBe('block');
    expect(await page.evaluate(() => localStorage.getItem('background'))).toBe('static');

    await page.reload({ waitUntil: 'domcontentloaded' });
    await app.timetableReady();
    expect(await bandAnimations(page)).toEqual([]);
    await openSettings(page);
    await expect(sw).not.toBeChecked();
    await sw.click();
    await expect(sw).toBeChecked();
    expect((await bandAnimations(page)).length).toBeGreaterThanOrEqual(2);
    await page.reload({ waitUntil: 'domcontentloaded' });
    await app.timetableReady();
    expect((await bandAnimations(page)).length).toBeGreaterThanOrEqual(2);
  });

  for (const theme of ['dark']) {
    test(`pomalý pohyb jen transform a opacity, délky 19/27/23 s – ${theme === 'dark' ? 'tmavý' : 'světlý'} motiv`, async ({ page, app, isMobile }) => {
      await app.open('/', { theme });
      await app.timetableReady();
      const anims = await bandAnimations(page);
      const want = { 'g-band-a': 19000, 'g-band-b': 27000, 'g-band-c': 23000 };
      expect(anims.length).toBeGreaterThan(0);
      for (const a of anims) {
        expect(a.state).toBe('running');
        expect(a.iterations).toBe(Infinity);
        expect(a.duration, `${a.name}: délka cyklu`).toBe(want[a.name]);
        expect(a.props.sort(), `${a.name}: jen kompozitor`).toEqual(['opacity', 'transform']);
      }
      if (!isMobile) expect(anims.map(a => a.name)).not.toContain('g-band-a');
    });
  }

  test('skrytá karta: pásy se pozastaví a po návratu pokračují', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    const states = async () => [...new Set((await bandAnimations(page)).map(a => a.state))];
    expect(await states()).toEqual(['running']);
    const setHidden = (hidden) => page.evaluate((hidden) => {
      if (hidden) {
        Object.defineProperty(document, 'hidden', { configurable: true, get: () => true });
        Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
      } else {
        delete document.hidden;
        delete document.visibilityState;
      }
      document.dispatchEvent(new Event('visibilitychange'));
    }, hidden);
    await setHidden(true);
    await expect.poll(states).toEqual(['paused']);
    await setHidden(false);
    await expect.poll(states).toEqual(['running']);
  });

  test('otevřený panel pozastaví pásy; po zavření pokračují ze stejného místa (bez skoku na začátek)', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    const states = async () => [...new Set((await bandAnimations(page)).map(a => a.state))];
    const times = () => page.evaluate(() => document.getAnimations()
      .filter(a => /^g-band-[abc]$/.test(a.animationName || '')).map(a => a.currentTime));
    await expect.poll(states).toEqual(['running']);
    await openSettings(page);
    await expect.poll(states).toEqual(['paused']);
    const whileOpen = await times();
    await page.waitForTimeout(400);
    expect(await times(), 'pod panelem se čas nemění').toEqual(whileOpen);
    await page.keyboard.press('Escape');
    await expect(page.locator('#settingsModal')).not.toHaveAttribute('open', '');
    await expect.poll(states).toEqual(['running']);
    const after = await times();
    after.forEach((t, i) => expect(t, `pás ${i} pokračuje, nevrací se na začátek`).toBeGreaterThanOrEqual(whileOpen[i]));
  });

  test('omezený pohyb: pásy stojí, přepínač zablokovaný s vysvětlením; po vypnutí omezení jde zapnout', async ({ page, app }) => {
    await app.open('/', { reducedMotion: 'reduce' });
    await app.timetableReady();
    expect(await bandAnimations(page)).toEqual([]);
    expect(await skyDisplay(page)).toBe('block');
    await openSettings(page);
    const sw = page.getByRole('switch', { name: 'Animované pozadí' });
    await expect(sw).toBeDisabled();
    await expect(sw).not.toBeChecked();
    await expect(sw).toHaveAccessibleDescription(/omezení pohybu/);
    await expect(page.locator('#settingsBackgroundDesc')).toBeVisible();
    expect(await axeViolations(page)).toEqual([]);

    await page.emulateMedia({ reducedMotion: 'no-preference' });
    await expect(sw).toBeEnabled();
    await expect(sw).toBeChecked();
    await expect(sw).not.toHaveAccessibleDescription(/omezení pohybu/);
    await expect.poll(async () => (await bandAnimations(page)).length).toBeGreaterThanOrEqual(2);
  });

  test('kiosk: pásy stojí, bez pohybu', async ({ page, app, isMobile }) => {
    test.skip(isMobile, 'kiosk je pro velkou obrazovku');
    await app.open('/?kiosk=changes');
    await expect(page.locator('.k-row').first()).toBeVisible();
    expect(await bandAnimations(page)).toEqual([]);
    expect(await skyDisplay(page)).toBe('block');
  });

  test('tisk: bez pozadí', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    expect(await skyDisplay(page)).toBe('block');
    await page.emulateMedia({ media: 'print' });
    expect(await skyDisplay(page)).toBe('none');
  });

  test('vynucené barvy (vysoký kontrast Windows): bez pásů', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await page.emulateMedia({ forcedColors: 'active' });
    expect(await skyDisplay(page)).toBe('none');
    expect(await bandAnimations(page)).toEqual([]);
  });

  test('s omezenou průhledností jsou pásy pryč a panely plné a bez rozostření', async ({ page, app, isMobile }) => {
    await app.open('/', { storage: { transparency: 'reduced' } });
    await app.timetableReady();
    expect(await skyDisplay(page)).toBe('none');
    expect(await bandAnimations(page)).toEqual([]);
    const glass = await page.evaluate((sel) => [...document.querySelectorAll(sel)].filter(el => el.offsetParent || getComputedStyle(el).position === 'fixed').map(el => {
      const s = getComputedStyle(el);
      const alpha = (s.backgroundColor.match(/[\d.]+/g) || []).map(Number)[3];
      return { el: el.id || el.className, blur: s.backdropFilter, alpha: alpha === undefined ? 1 : alpha };
    }), isMobile ? '#viewNav, #searchFab, .sh-ctl' : '#sidebar, .sh-ctl');
    expect(glass.length).toBeGreaterThan(0);
    for (const g of glass) {
      expect(g.blur, `${g.el}: bez rozostření`).toBe('none');
      expect(g.alpha, `${g.el}: plná plocha`).toBe(1);
    }
  });

  test('na počítači r-a skrytý a vlna na místě; na mobilu vlna pryč a r-a ji nahrazuje', async ({ page, app, isMobile }) => {
    await app.open('/');
    await app.timetableReady();
    expect(await bandDisplay(page, 'r-a')).toBe(isMobile ? 'block' : 'none');
    expect(await page.evaluate(() => getComputedStyle(document.querySelector('.g-wave')).display)).toBe(isMobile ? 'none' : 'block');
  });
});

test.describe('Přístupnost se živým pozadím (axe)', () => {
  const STATES = [
    ['rozvrh', '/', async (page, app) => { await app.timetableReady(); }],
    ['nastavení', '/', async (page, app) => { await app.timetableReady(); await openSettings(page); }],
    ['změny', '/?view=changes', async (page) => { await expect(page.locator('#changesList tbody tr').first()).toBeVisible(); }],
    ['volné učebny', '/?view=rooms', async (page) => { await expect(page.locator('#roomsResult .room-link').first()).toBeVisible(); }],
  ];
  for (const theme of ['dark', 'light']) {
    for (const [name, url, prepare] of STATES) {
      test(`${name} – ${theme === 'dark' ? 'tmavý' : 'světlý'} motiv: 0 porušení`, async ({ page, app }) => {
        await app.open(url, { theme });
        await prepare(page, app);
        expect(await axeViolations(page)).toEqual([]);
      });
    }
  }
});

// Animované pozadí (Nastavení → Vzhled → Animované pozadí): obloha pomalu „dýchá“, světlejší spodek
// stoupá a klesá a vlevo dole se vlní pás světla. Jen transform a opacity v kompozitoru, po krocích.
// WCAG 2.2.2 (Pozastavit, zastavit, skrýt): pohyb delší než 5 s musí jít zastavit. Animace je ve
// výchozím stavu vypnutá a zapíná i vypíná ji přepínač v Nastavení.
const { test, expect, axeViolations } = require('./support/fixtures');

const ANIMATED = { background: 'animated' };

/** Běžící animace vrstev oblohy: název, stav, délka cyklu a animované vlastnosti. */
const skyAnimations = (page) => page.evaluate(() => document.getAnimations()
  .filter(a => /^g-sky-(horizon|wave)$/.test(a.animationName || ''))
  .map(a => ({
    name: a.animationName,
    state: a.playState,
    duration: a.effect.getComputedTiming().duration,
    iterations: a.effect.getComputedTiming().iterations,
    props: [...new Set(a.effect.getKeyframes().flatMap(k => Object.keys(k)))]
      .filter(p => !['offset', 'computedOffset', 'easing', 'composite'].includes(p)),
  })));
const skyDisplay = (page) => page.evaluate(() => getComputedStyle(document.getElementById('sky')).display);

async function openSettings(page) {
  await page.click('#settingsToggle');
  await expect(page.locator('#settingsModal')).toHaveAttribute('open', '');
}

test.describe('Animované pozadí', () => {
  test('výchozí stav je vypnuto (WCAG 2.2.2): obloha se nehýbe, přepínač je vypnutý', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    expect(await skyAnimations(page)).toEqual([]);
    expect(await skyDisplay(page)).toBe('none');
    await openSettings(page);
    const sw = page.getByRole('switch', { name: 'Animované pozadí' });
    await expect(sw).toBeVisible();
    await expect(sw).not.toBeChecked();
    await expect(sw).toBeEnabled();
  });

  test('zapnutí platí hned bez obnovení a vydrží obnovení; vypnutí animaci zastaví (WCAG 2.2.2)', async ({ page, app }) => {
    await app.open('/');
    await app.timetableReady();
    await openSettings(page);
    const sw = page.getByRole('switch', { name: 'Animované pozadí' });
    // cíl aspoň 44 × 44 px a ovládání klávesnicí
    const box = await sw.boundingBox();
    expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
    await sw.focus();
    await page.keyboard.press('Space');
    await expect(sw).toBeChecked();
    await expect(page.locator('html')).toHaveAttribute('data-background', 'animated');
    await expect.poll(async () => (await skyAnimations(page)).map(a => `${a.name}:${a.state}`).sort())
      .toEqual(['g-sky-horizon:running', 'g-sky-wave:running', 'g-sky-wave:running']);
    expect(await page.evaluate(() => localStorage.getItem('background'))).toBe('animated');

    await page.reload({ waitUntil: 'domcontentloaded' });
    await app.timetableReady();
    expect((await skyAnimations(page)).length).toBe(3);
    await openSettings(page);
    await expect(sw).toBeChecked();

    await sw.click();
    await expect(sw).not.toBeChecked();
    await expect(page.locator('html')).not.toHaveAttribute('data-background', 'animated');
    expect(await skyAnimations(page)).toEqual([]);
    expect(await skyDisplay(page)).toBe('none');
    expect(await page.evaluate(() => localStorage.getItem('background'))).toBe('static');
  });

  for (const theme of ['dark', 'light']) {
    test(`pomalá animace jen transform a opacity – ${theme === 'dark' ? 'tmavý' : 'světlý'} motiv`, async ({ page, app }) => {
      await app.open('/', { theme, storage: ANIMATED });
      await app.timetableReady();
      const anims = await skyAnimations(page);
      // vlnu nesou dvě vrstvy: světlý pás (.g-sky::after) a tvar tmavé vlny (.g-wave); obě se posouvají stejně
      expect(anims.map(a => a.name).sort()).toEqual(['g-sky-horizon', 'g-sky-wave', 'g-sky-wave']);
      for (const a of anims) {
        expect(a.state).toBe('running');
        expect(a.iterations).toBe(Infinity);
        expect(a.duration, `${a.name}: cyklus v desítkách sekund`).toBeGreaterThanOrEqual(20_000);
        expect(a.props.sort(), `${a.name}: jen kompozitor`).toEqual(['opacity', 'transform']);
      }
      expect(await skyDisplay(page)).toBe('block');
      // vrstva je pod obsahem a nechytá kliknutí
      expect(await page.evaluate(() => {
        const s = getComputedStyle(document.getElementById('sky'));
        return [s.position, s.zIndex, s.pointerEvents];
      })).toEqual(['fixed', '-1', 'none']);
    });
  }

  test('skrytá karta: animace se pozastaví a po návratu pokračuje', async ({ page, app }) => {
    await app.open('/', { storage: ANIMATED });
    await app.timetableReady();
    const states = async () => [...new Set((await skyAnimations(page)).map(a => a.state))];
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

  test('omezený pohyb: animace vypnutá a přepínač zablokovaný s vysvětlením; po vypnutí omezení jde zapnout', async ({ page, app }) => {
    await app.open('/', { storage: ANIMATED, reducedMotion: 'reduce' });
    await app.timetableReady();
    expect(await skyAnimations(page)).toEqual([]);
    expect(await skyDisplay(page)).toBe('none');
    await openSettings(page);
    const sw = page.getByRole('switch', { name: 'Animované pozadí' });
    await expect(sw).toBeDisabled();
    await expect(sw).not.toBeChecked();
    await expect(sw).toHaveAccessibleDescription(/omezení pohybu/);
    await expect(page.locator('#settingsBackgroundDesc')).toBeVisible();
    // zablokovaný přepínač a jeho vysvětlení: 0 porušení
    expect(await axeViolations(page)).toEqual([]);

    await page.emulateMedia({ reducedMotion: 'no-preference' });
    await expect(sw).toBeEnabled();
    await expect(sw).toBeChecked();
    await expect(sw).not.toHaveAccessibleDescription(/omezení pohybu/);
    await expect.poll(async () => (await skyAnimations(page)).length).toBe(3);
  });

  test('kiosk: bez animace, i když ji má prohlížeč zapnutou', async ({ page, app, isMobile }) => {
    test.skip(isMobile, 'kiosk je pro velkou obrazovku');
    await app.open('/?kiosk=changes', { storage: ANIMATED });
    await expect(page.locator('.k-row').first()).toBeVisible();
    expect(await skyAnimations(page)).toEqual([]);
    expect(await skyDisplay(page)).toBe('none');
  });

  test('tisk: bez pozadí', async ({ page, app }) => {
    await app.open('/', { storage: ANIMATED });
    await app.timetableReady();
    expect(await skyDisplay(page)).toBe('block');
    await page.emulateMedia({ media: 'print' });
    expect(await skyDisplay(page)).toBe('none');
    expect(await page.evaluate(() => getComputedStyle(document.body, '::before').display)).toBe('none');
  });

  test('vynucené barvy (vysoký kontrast Windows): bez animované oblohy', async ({ page, app }) => {
    await app.open('/', { storage: ANIMATED });
    await app.timetableReady();
    await page.emulateMedia({ forcedColors: 'active' });
    expect(await skyDisplay(page)).toBe('none');
    expect(await skyAnimations(page)).toEqual([]);
  });

  test('s omezenou průhledností zůstanou lišty a panely plné a bez rozostření', async ({ page, app, isMobile }) => {
    await app.open('/', { storage: { ...ANIMATED, transparency: 'reduced' } });
    await app.timetableReady();
    expect((await skyAnimations(page)).length).toBe(2);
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
});

/* ── kontrast: animace oblohu nikde nezesvětlí nad její nejsvětlejší místo ── */

function lum([r, g, b]) {
  const l = [r, g, b].map((v) => { v /= 255; return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; });
  return 0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2];
}
/** Barvy pixelů v mřížce bodů (CSS px) snímku okna; PNG se dekóduje v prázdné stránce. */
async function pixels(page, rect, step = 12) {
  const png = (await page.screenshot()).toString('base64');
  const scale = await page.evaluate(() => devicePixelRatio);
  const blank = await page.context().newPage();
  try {
    return await blank.evaluate(async ({ png, rect, step, scale }) => {
      const img = new Image(); img.src = 'data:image/png;base64,' + png; await img.decode();
      const cv = document.createElement('canvas'); cv.width = img.width; cv.height = img.height;
      const cx = cv.getContext('2d'); cx.drawImage(img, 0, 0);
      const out = [];
      for (let y = rect.y + 2; y < rect.y + rect.height - 2; y += step) {
        for (let x = rect.x + 2; x < rect.x + rect.width - 2; x += step) {
          out.push([...cx.getImageData(Math.round(x * scale), Math.round(y * scale), 1, 1).data].slice(0, 3));
        }
      }
      return out;
    }, { png, rect, step, scale });
  } finally { await blank.close(); }
}
/** Zastaví animace oblohy v daném zlomku cyklu. */
const seek = (page, fraction) => page.evaluate((f) => {
  for (const a of document.getAnimations()) {
    if (!/^g-sky-/.test(a.animationName || '')) continue;
    a.pause();
    const t = a.effect.getComputedTiming();
    a.currentTime = Number.isFinite(t.duration) && t.iterations === Infinity ? t.duration * f : t.endTime;
  }
}, fraction);

const HIDE_TEXT = `*, *::before, *::after { color: transparent !important; -webkit-text-fill-color: transparent !important; text-shadow: none !important; }
  svg.i, img { visibility: hidden !important; } *:focus, *:focus-visible { outline: none !important; }`;

test.describe('Animované pozadí nezhorší kontrast', () => {
  const PHASES = [0, 0.125, 0.25, 0.375, 0.5, 0.625, 0.75, 0.875];
  /**
   * Nejsvětlejší místo oblasti: statická obloha a pak animovaná v osmi fázích cyklu. `changed` je
   * největší průměrná změna jasu proti statické obloze (podíl jejího nejsvětlejšího místa): animace
   * musí oblohu opravdu měnit, jinak by test prošel i bez ní.
   */
  async function staticAndAnimated(page, rect, step, brightShare = 1, { hideWave = false } = {}) {
    // vlna (.g-wave, návrh G) je tmavý úzký pás s nejjasnějším místem; kolik oblohy v procentech změní horizont,
    // se měří bez ní (jinak by se jas vlny stal jmenovatelem a pohyb oblohy by vypadal menší, ačkoli se nezměnil).
    // Průhlednost 0 (ne display: none) nechá animace běžet, takže počet animací oblohy zůstane stejný
    if (hideWave) await page.addStyleTag({ content: '.g-wave { opacity: 0 !important; }' });
    await page.evaluate(() => document.documentElement.removeAttribute('data-background'));
    const stillPx = (await pixels(page, rect, step)).map(lum);
    const still = Math.max(...stillPx);
    // jen nejjasnější podíl plochy (vlna je úzký pás; průměr přes celou plochu by její pohyb přehlušil)
    const idx = stillPx.map((l, i) => i).sort((a, b) => stillPx[b] - stillPx[a]).slice(0, Math.max(1, Math.round(stillPx.length * brightShare)));
    await page.evaluate(() => document.documentElement.setAttribute('data-background', 'animated'));
    expect((await skyAnimations(page)).map(a => a.name).sort(), 'animace oblohy běží').toEqual(['g-sky-horizon', 'g-sky-wave', 'g-sky-wave']);
    let moving = 0;
    let changed = 0;
    for (const f of PHASES) {
      await seek(page, f);
      const px = (await pixels(page, rect, step)).map(lum);
      moving = Math.max(moving, ...px);
      changed = Math.max(changed, idx.reduce((s, i) => s + Math.abs(px[i] - stillPx[i]), 0) / idx.length / still);
    }
    if (hideWave) await page.evaluate(() => document.querySelectorAll('style').forEach((el) => { if (el.textContent.includes('.g-wave { opacity: 0 !important; }')) el.remove(); }));
    return { still, moving, changed };
  }
  for (const theme of ['dark', 'light']) {
    test(`obloha ani sklo nad ní nejsou v žádné fázi světlejší než nejsvětlejší místo statické oblohy – ${theme === 'dark' ? 'tmavý' : 'světlý'} motiv`, async ({ page, app, isMobile }) => {
      test.slow();
      await app.open('/', { theme, storage: ANIMATED });
      await app.timetableReady();
      await page.mouse.move(1, 1);
      const view = page.viewportSize();
      // tolerance: rozptýlení přechodů (dithering) o jednu úroveň
      const limit = (still) => still * 1.03 + 0.0005;

      // 1) samotná obloha, obsah schovaný
      const hideAll = await page.addStyleTag({ content: '.app-container, .toast-container { visibility: hidden !important; }' });
      const sky = await staticAndAnimated(page, { x: 0, y: 0, width: view.width, height: view.height }, 16, 1, { hideWave: true });
      expect(sky.moving, `obloha: ${sky.moving.toFixed(4)} proti ${sky.still.toFixed(4)}`).toBeLessThanOrEqual(limit(sky.still));
      // a přitom je pohyb vidět: průměrná změna jasu aspoň 0,15 % celé plochy (horizont; vlna je úzký pás a měří se zvlášť)
      // a její pohyb se měří zvlášť níže; průměr přes celou plochu by ji přehlušil
      expect(sky.changed, 'animace oblohu viditelně mění').toBeGreaterThanOrEqual(0.0015);
      // vlna vlevo dole: v jejím pásu se barva mění výrazně (průhlednost a posun v kroku 1/16 cyklu)
      // tmavá vlna je úzký světlý pás: měří se jen nejjasnější podíl plochy; světlá vlna je širší modrá plocha (celá)
      const wave = await staticAndAnimated(page, { x: 0, y: view.height - 130, width: 260, height: 130 }, 4, theme === 'dark' ? 0.05 : 1);
      expect(wave.changed, 'vlna se pohybuje').toBeGreaterThanOrEqual(0.02);
      // a vlna sama se v žádné fázi nerozjasní nad svou statickou nejjasnější hodnotu (kontrast jejího okolí)
      expect(wave.moving, `vlna: ${wave.moving.toFixed(4)} proti ${wave.still.toFixed(4)}`).toBeLessThanOrEqual(limit(wave.still));
      await hideAll.evaluate(el => el.remove());

      // 2) sklo navigace (rozostření se sytostí 170 %) nad oblohou: obsah a vše na skle schované
      const glassSel = isMobile ? '#viewNav' : '#sidebar';
      await page.addStyleTag({ content: `${HIDE_TEXT} main, .topbar, #sidebar > *, #viewNav > *, #searchFab > * { visibility: hidden !important; }` });
      const g = await page.locator(glassSel).boundingBox();
      const rect = { x: g.x + 12, y: g.y + 12, width: g.width - 24, height: g.height - 24 };
      const glass = await staticAndAnimated(page, rect, 8);
      expect(glass.moving, `sklo ${glassSel}: ${glass.moving.toFixed(4)} proti ${glass.still.toFixed(4)}`).toBeLessThanOrEqual(limit(glass.still));
    });
  }
});

test.describe('Přístupnost se zapnutým animovaným pozadím (axe)', () => {
  const STATES = [
    ['rozvrh', '/', async (page, app) => { await app.timetableReady(); }],
    ['nastavení', '/', async (page, app) => { await app.timetableReady(); await openSettings(page); }],
    ['změny', '/?view=changes', async (page) => { await expect(page.locator('#changesList tbody tr').first()).toBeVisible(); }],
    ['volné učebny', '/?view=rooms', async (page) => { await expect(page.locator('#roomsResult .room-link').first()).toBeVisible(); }],
  ];
  for (const theme of ['dark', 'light']) {
    for (const [name, url, prepare] of STATES) {
      test(`${name} – ${theme === 'dark' ? 'tmavý' : 'světlý'} motiv: 0 porušení`, async ({ page, app }) => {
        await app.open(url, { theme, storage: ANIMATED });
        await prepare(page, app);
        expect((await skyAnimations(page)).length).toBe(3);
        // vrchol cyklu: obzor nejvýš a vlna nejsytější (ne začátek náběhu, kdy vrstvy ještě nejsou vidět)
        await seek(page, 0.5);
        expect(await axeViolations(page)).toEqual([]);
      });
    }
  }
});

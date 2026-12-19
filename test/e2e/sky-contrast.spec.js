// Kontrast textu přímo na živém pozadí (návrh pozadi-navrh.html) včetně podkladu a stínu:
// text má color: transparent, takže zůstane měkký podklad za hlavičkou Přehledu (--sky-veil) a stín textu
// (--text-halo). Obrázky pásů (.g-sky img, public/img/sky-band-*.webp) zůstávají VIDITELNÉ: skrývá se jen text
// a ostatní obrázky a ikony. Pohyb pásů se v každém měřeném čase zastaví v pevné poloze (opakovatelný výsledek),
// měří se v osmi časech animace a bere se nejsvětlejší pixel v boxu každého textu (nejhorší případ).
// Běžný text ≥ 4,5 : 1, velký (≥ 24 px, nebo ≥ 18,66 px tučně) ≥ 3 : 1 (WCAG 1.4.3).
// Telefon 390 × 844 a tablet 820 × 1180: hlavička Přehledu (projekt mobil). Počítač 1440 × 900: nadpis Týdne,
// nadpisy v bočním panelu (projekt desktop). Tmavý motiv má pásy; světlý je nemá, ale text je v něm také bílý,
// takže se měří i nad světlou oblohou.
const { test, expect } = require('./support/fixtures');

// tato spec testuje živé pozadí, takže se pásy hýbou jako u uživatele (support/fixtures.js)
test.use({ liveBackground: true });

const HIDE = '*, *::before, *::after { color: transparent !important; -webkit-text-fill-color: transparent !important; } svg.i, img:not(.g-sky img) { visibility: hidden !important; }';
const HEADER = '#overview .ov-eyebrow, #overview .ov-subj, #overview .ov-bigline, #overview .ov-left, #overview .ov-next';
const DESKTOP = '.tb-title, .tb-sub, .view-title, .side-h, .side-brand, .now-k';
const TIMES = [0, 1 / 8, 2 / 8, 3 / 8, 4 / 8, 5 / 8, 6 / 8, 7 / 8];
const THEMES = ['dark', 'light'];
const CASES = [
  { w: 390, h: 844, sel: HEADER, project: 'mobil', name: 'hlavička Přehledu' },
  { w: 820, h: 1180, sel: HEADER, project: 'mobil', name: 'hlavička Přehledu' },
  { w: 1440, h: 900, sel: DESKTOP, project: 'desktop', name: 'nadpisy a boční panel' },
];

/** Relativní jas sRGB (WCAG). */
function lum(v) { return [v[0], v[1], v[2]].map((c) => { const x = c / 255; return x <= 0.04045 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4; }).reduce((s, c, i) => s + c * [0.2126, 0.7152, 0.0722][i], 0); }
/**
 * Poměr kontrastu skutečné barvy textu (rgba z computed style; poloprůhledná bílá, např. --tx-2 .88, se smíchá
 * s pozadím) a pozadí rgb. Dřív se předpokládala vždy plně bílá, takže tlumený řádek vycházel líp, než jak vypadá.
 */
function ratio(fg, bg) {
  const a = fg[3];
  const L1 = lum([0, 1, 2].map((i) => a * fg[i] + (1 - a) * bg[i]));
  const L2 = lum(bg);
  return (Math.max(L1, L2) + 0.05) / (Math.min(L1, L2) + 0.05);
}

/** Nejsvětlejší pixel (podle jasu) v boxech na snímku výřezu hlavičky, dekódováno v prohlížeči přes canvas. */
async function brightest(page, boxes) {
  const x0 = Math.max(0, Math.floor(Math.min(...boxes.map(b => b.x))));
  const y0 = Math.max(0, Math.floor(Math.min(...boxes.map(b => b.y))));
  const x1 = Math.max(...boxes.map(b => b.x + b.w));
  const y1 = Math.max(...boxes.map(b => b.y + b.h));
  const clip = { x: x0, y: y0, width: Math.max(1, Math.ceil(x1 - x0)), height: Math.max(1, Math.ceil(y1 - y0)) };
  const buf = await page.screenshot({ clip, timeout: 60_000 });
  return page.evaluate(async ({ b64, boxes, x0, y0 }) => {
    const bin = atob(b64); const bytes = new Uint8Array(bin.length); for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    const bmp = await createImageBitmap(new Blob([bytes], { type: 'image/png' }));
    const c = new OffscreenCanvas(bmp.width, bmp.height); const ctx = c.getContext('2d'); ctx.drawImage(bmp, 0, 0);
    const k = bmp.width / (Math.max(...boxes.map(b => b.x + b.w)) - x0);
    return boxes.map((b) => {
      const d = ctx.getImageData(Math.floor((b.x - x0) * k), Math.floor((b.y - y0) * k), Math.max(1, Math.ceil(b.w * k)), Math.max(1, Math.ceil(b.h * k))).data;
      let best = [0, 0, 0], bestL = -1;
      for (let i = 0; i < d.length; i += 4) {
        const f = (v) => { const x = v / 255; return x <= 0.04045 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4; };
        const L = 0.2126 * f(d[i]) + 0.7152 * f(d[i + 1]) + 0.0722 * f(d[i + 2]);
        if (L > bestL) { bestL = L; best = [d[i], d[i + 1], d[i + 2]]; }
      }
      return best;
    });
  }, { b64: buf.toString('base64'), boxes, x0, y0 });
}

for (const theme of THEMES) for (const c of CASES) {
  test(`${c.name} ${c.w} × ${c.h}, ${theme === 'dark' ? 'tmavý' : 'světlý'} motiv: text má kontrast (≥ 4,5 : 1, velký ≥ 3 : 1) v osmi časech animace`, async ({ page, app }, testInfo) => {
    test.skip(testInfo.project.name !== c.project, `jen v projektu ${c.project}`);
    test.setTimeout(240_000);
    await page.setViewportSize({ width: c.w, height: c.h });
    await app.open('/', { theme, layout: 'week-view' });
    await app.timetableReady();
    const boxes = await page.evaluate((sel) => {
      // barva textu včetně průhlednosti vlastní barvy a předků (opacity); computed color je rgb()/rgba() nebo color(srgb …)
      const fgOf = (el) => {
        const n = getComputedStyle(el).color.match(/[\d.]+(?:e-?\d+)?/g).map(Number);
        const srgb = /^color\(/.test(getComputedStyle(el).color);
        let a = n.length > 3 ? n[3] : 1;
        for (let e = el; e; e = e.parentElement) a *= Number(getComputedStyle(e).opacity);
        return [...n.slice(0, 3).map((v) => (srgb ? v * 255 : v)), a];
      };
      return [...document.querySelectorAll(sel)].filter(el => el.offsetParent && el.textContent.trim()).map((el) => {
        const r = el.getBoundingClientRect(); const cs = getComputedStyle(el);
        return { text: el.textContent.trim().slice(0, 30), x: r.left, y: r.top, w: r.width, h: r.height, px: parseFloat(cs.fontSize), bold: Number(cs.fontWeight) >= 700, fg: fgOf(el) };
      });
    }, c.sel);
    expect(boxes.length, `${c.name}: texty jsou vidět`).toBeGreaterThan(1);
    // pásy musí být při měření vidět (jinak test měří text bez nich, jako dřív): tmavý motiv je má, světlý ne
    const bands = await page.evaluate(() => [...document.querySelectorAll('.g-sky img')].filter((i) => getComputedStyle(i).display !== 'none' && i.complete && i.naturalWidth > 0).length);
    expect(bands > 0, `pásy pozadí (.g-sky img) jsou ${theme === 'dark' ? 'vidět' : 've světlém motivu skryté'}`).toBe(theme === 'dark');
    const worst = boxes.map(() => ({ ratio: Infinity, at: '' }));
    for (const f of TIMES) {
      const stopped = await page.evaluate((f) => document.getAnimations().filter((a) => /^g-band-/.test(a.animationName || '')).map((a) => {
        a.pause(); a.currentTime = a.effect.getComputedTiming().duration * f; return 1;
      }).length, f);
      if (theme === 'dark') expect(stopped, 'pohyb pásů je zastavený v určené poloze').toBeGreaterThanOrEqual(2);
      const style = await page.addStyleTag({ content: HIDE });
      const hiddenBands = await page.evaluate(() => [...document.querySelectorAll('.g-sky img')].filter((i) => getComputedStyle(i).visibility === 'hidden').length);
      expect(hiddenBands, 'měření nesmí skrývat pásy pozadí').toBe(0);
      const px = await brightest(page, boxes);
      await style.evaluate((el) => el.remove());
      px.forEach((rgb, i) => {
        const r = ratio(boxes[i].fg, rgb);
        if (r < worst[i].ratio) worst[i] = { ratio: r, at: `${Math.round(f * 100)} %, ${rgb.join(' ')}` };
      });
    }
    const report = [];
    const bad = boxes.flatMap((b, i) => {
      const large = b.px >= 24 || (b.px >= 18.66 && b.bold);
      const need = large ? 3 : 4.5;
      const rt = worst[i].ratio;
      report.push(`${b.text}: ${rt.toFixed(2)} : 1 (cíl ${need}, ${b.px} px)`);
      if (process.env.KONTRAST_LOG) console.log(`KONTRAST ${theme} ${c.w}x${c.h} | ${b.text} | ${b.px} px | ${rt.toFixed(2)} : 1 | cíl ${need} | ${worst[i].at}`);
      return rt < need ? [`${b.text} (${b.px} px): ${rt.toFixed(2)} : 1 proti ${need} (pozadí ${worst[i].at})`] : [];
    });
    testInfo.annotations.push({ type: 'kontrast', description: report.join(' | ') });
    expect(bad, `kontrast pod pásy:\n${bad.join('\n')}`).toEqual([]);
  });
}

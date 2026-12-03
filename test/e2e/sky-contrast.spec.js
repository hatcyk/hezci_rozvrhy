// Kontrast bílého textu přímo na živém pozadí (návrh pozadi-navrh.html) včetně podkladu a stínu:
// text má color: transparent, takže zůstane měkký podklad za hlavičkou Přehledu (--sky-veil) a stín textu
// (--text-halo). Pásy se měří v šesti časech animace a bere se nejsvětlejší pixel v boxu každého textu.
// Běžný text ≥ 4,5 : 1, velký (≥ 24 px, nebo ≥ 18,66 px tučně) ≥ 3 : 1 (WCAG 1.4.3).
// Telefon 390 × 844 a tablet 820 × 1180: hlavička Přehledu (projekt mobil). Počítač 1440 × 900: nadpis Týdne,
// nadpisy v bočním panelu (projekt desktop).
const { test, expect } = require('./support/fixtures');

// tato spec testuje živé pozadí, takže se pásy hýbou jako u uživatele (support/fixtures.js)
test.use({ liveBackground: true });

const HIDE = '*, *::before, *::after { color: transparent !important; -webkit-text-fill-color: transparent !important; } svg.i, img { visibility: hidden !important; }';
const HEADER = '#overview .ov-eyebrow, #overview .ov-subj, #overview .ov-bigline, #overview .ov-left, #overview .ov-next';
const DESKTOP = '.tb-title, .tb-sub, .view-title, .side-h, .side-brand, .now-k';
const TIMES = [0, 1 / 6, 2 / 6, 3 / 6, 4 / 6, 5 / 6];
const CASES = [
  { w: 390, h: 844, sel: HEADER, project: 'mobil', name: 'hlavička Přehledu' },
  { w: 820, h: 1180, sel: HEADER, project: 'mobil', name: 'hlavička Přehledu' },
  { w: 1440, h: 900, sel: DESKTOP, project: 'desktop', name: 'nadpisy a boční panel' },
];

/** Relativní jas sRGB (WCAG). */
function lum(v) { return [v[0], v[1], v[2]].map((c) => { const x = c / 255; return x <= 0.04045 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4; }).reduce((s, c, i) => s + c * [0.2126, 0.7152, 0.0722][i], 0); }
/** Poměr kontrastu bílého textu a pozadí jasu L. */
const white = (L) => 1.05 / (L + 0.05);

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
        const L = 0.2126 * (d[i] / 255) ** 2.2 + 0.7152 * (d[i + 1] / 255) ** 2.2 + 0.0722 * (d[i + 2] / 255) ** 2.2;
        if (L > bestL) { bestL = L; best = [d[i], d[i + 1], d[i + 2]]; }
      }
      return best;
    });
  }, { b64: buf.toString('base64'), boxes, x0, y0 });
}

for (const c of CASES) {
  test(`${c.name} ${c.w} × ${c.h}: bílý text má kontrast (≥ 4,5 : 1, velký ≥ 3 : 1) v šesti časech animace`, async ({ page, app }, testInfo) => {
    test.skip(testInfo.project.name !== c.project, `jen v projektu ${c.project}`);
    test.setTimeout(240_000);
    await page.setViewportSize({ width: c.w, height: c.h });
    await app.open('/', { theme: 'dark', layout: 'week-view' });
    await app.timetableReady();
    const boxes = await page.evaluate((sel) => [...document.querySelectorAll(sel)].filter(el => el.offsetParent && el.textContent.trim()).map((el) => {
      const r = el.getBoundingClientRect(); const cs = getComputedStyle(el);
      return { text: el.textContent.trim().slice(0, 30), x: r.left, y: r.top, w: r.width, h: r.height, px: parseFloat(cs.fontSize), bold: Number(cs.fontWeight) >= 700 };
    }), c.sel);
    expect(boxes.length, `${c.name}: texty jsou vidět`).toBeGreaterThan(1);
    const worst = boxes.map(() => ({ L: -1, at: '' }));
    for (const f of TIMES) {
      await page.evaluate((f) => document.getAnimations().forEach((a) => {
        if (/^g-band-/.test(a.animationName || '')) { a.pause(); a.currentTime = a.effect.getComputedTiming().duration * f; }
      }), f);
      const style = await page.addStyleTag({ content: HIDE });
      const px = await brightest(page, boxes);
      await style.evaluate((el) => el.remove());
      px.forEach((rgb, i) => {
        const L = lum(rgb);
        if (L > worst[i].L) worst[i] = { L, at: `${Math.round(f * 100)} %, ${rgb.join(' ')}` };
      });
    }
    const report = [];
    const bad = boxes.flatMap((b, i) => {
      const large = b.px >= 24 || (b.px >= 18.66 && b.bold);
      const need = large ? 3 : 4.5;
      const ratio = white(worst[i].L);
      report.push(`${b.text}: ${ratio.toFixed(2)} : 1 (cíl ${need}, ${b.px} px)`);
      return ratio < need ? [`${b.text} (${b.px} px): ${ratio.toFixed(2)} : 1 proti ${need} (pozadí ${worst[i].at})`] : [];
    });
    testInfo.annotations.push({ type: 'kontrast', description: report.join(' | ') });
    expect(bad, `kontrast pod pásy:\n${bad.join('\n')}`).toEqual([]);
  });
}

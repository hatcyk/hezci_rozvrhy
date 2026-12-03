// Kontrast bílého textu přímo na živém pozadí (návrh pozadi-navrh.html): text je skrytý, pásy se měří v šesti
// časech animace a bere se nejsvětlejší pixel pod každým textem. Běžný text ≥ 4,5 : 1, velký (≥ 24 px, nebo
// ≥ 18,66 px tučně) ≥ 3 : 1 (WCAG 1.4.3). Hlavička Přehledu na telefonu a tabletu (390 × 844, 820 × 1180).
// Pozadí se měří bez textu (color: transparent, text-shadow: none), protože sám text kontrast nemění.
const { test, expect } = require('./support/fixtures');

const HIDE = '*, *::before, *::after { color: transparent !important; -webkit-text-fill-color: transparent !important; text-shadow: none !important; } svg.i, img { visibility: hidden !important; }';
const HEADER = '#overview .ov-eyebrow, #overview .ov-subj, #overview .ov-bigline, #overview .ov-left, #overview .ov-next';
const TIMES = [0, 1 / 6, 2 / 6, 3 / 6, 4 / 6, 5 / 6];
const SIZES = [[390, 844], [820, 1180]];

/** Relativní jas sRGB (WCAG). */
function lum(v) { return [v[0], v[1], v[2]].map((c) => { const x = c / 255; return x <= 0.04045 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4; }).reduce((s, c, i) => s + c * [0.2126, 0.7152, 0.0722][i], 0); }
/** Poměr kontrastu bílého textu a pozadí jasu L. */
const white = (L) => 1.05 / (L + 0.05);

/** Nejsvětlejší pixel (podle jasu) v obdélnících na snímku obrazovky, dekódováno v prohlížeči přes canvas. */
async function brightest(page, boxes) {
  // snímek jen hlavičky (menší plocha = rychlejší na přetíženém stroji); souřadnice se posunou o začátek výřezu
  const x0 = Math.max(0, Math.floor(Math.min(...boxes.map(b => b.x)))), y0 = Math.max(0, Math.floor(Math.min(...boxes.map(b => b.y))));
  const x1 = Math.max(...boxes.map(b => b.x + b.w)), y1 = Math.max(...boxes.map(b => b.y + b.h));
  const clip = { x: x0, y: y0, width: Math.max(1, Math.ceil(x1 - x0)), height: Math.max(1, Math.ceil(y1 - y0)) };
  const buf = await page.screenshot({ clip, timeout: 60_000 });
  return page.evaluate(async ({ b64, boxes, x0, y0 }) => {
    const bin = atob(b64); const bytes = new Uint8Array(bin.length); for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    const bmp = await createImageBitmap(new Blob([bytes], { type: 'image/png' }));
    const c = new OffscreenCanvas(bmp.width, bmp.height); const ctx = c.getContext('2d'); ctx.drawImage(bmp, 0, 0);
    const k = bmp.width / (boxes.length ? Math.max(...boxes.map(b => b.x + b.w)) - x0 : 1);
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

for (const [w, h] of SIZES) {
  test(`hlavička Přehledu ${w} × ${h}: bílý text má kontrast na pásech (≥ 4,5 : 1, velký ≥ 3 : 1) v šesti časech animace`, async ({ page, app }) => {
    test.setTimeout(240_000);
    await page.setViewportSize({ width: w, height: h });
    await app.open('/', { theme: 'dark' });
    await app.timetableReady();
    const boxes = await page.evaluate((sel) => [...document.querySelectorAll(sel)].filter(el => el.offsetParent).map((el) => {
      const r = el.getBoundingClientRect(); const cs = getComputedStyle(el);
      return { text: el.textContent.trim().slice(0, 30), x: r.left, y: r.top, w: r.width, h: r.height, px: parseFloat(cs.fontSize), bold: Number(cs.fontWeight) >= 700 };
    }), HEADER);
    expect(boxes.length, 'hlavička Přehledu má texty').toBeGreaterThan(2);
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
    const bad = boxes.flatMap((b, i) => {
      const large = b.px >= 24 || (b.px >= 18.66 && b.bold);
      const need = large ? 3 : 4.5;
      const ratio = white(worst[i].L);
      return ratio < need ? [`${b.text} (${b.px} px): ${ratio.toFixed(2)} : 1 proti ${need} (pozadí ${worst[i].at})`] : [];
    });
    expect(bad, `kontrast pod pásy:\n${bad.join('\n')}`).toEqual([]);
  });
}

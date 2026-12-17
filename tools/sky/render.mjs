// Vykreslí tři pásy živého pozadí (tools/sky/bands.html, barvy z tokenů --bd-* v tools/sky/bands.css) do
// průhledných obrázků public/img/sky-band-{a,b,c}.png. Pásy jsou rozmazané, takže stačí malé rozlišení;
// prohlížeč je pak jen posouvá (transform/opacity), nic nepřekresluje. Spuštění: node tools/sky/render.mjs
import { chromium } from 'playwright';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const dir = path.dirname(fileURLToPath(import.meta.url));
const out = path.join(dir, '..', '..', 'public', 'img');
const SIZE = 720;
const html = `<!doctype html><meta charset="utf-8"><style>${fs.readFileSync(path.join(dir, 'bands.css'), 'utf8')}
html,body{margin:0;background:transparent}svg{position:fixed;inset:0;width:100%;height:100%;display:none}</style>${fs.readFileSync(path.join(dir, 'bands.html'), 'utf8')}`;
const browser = await chromium.launch();
const page = await browser.newPage({ viewport: { width: SIZE, height: SIZE }, deviceScaleFactor: 1 });
await page.route('**/*', (r) => r.abort());
await page.setContent(html);
for (const name of ['a', 'b', 'c']) {
    await page.addStyleTag({ content: `svg{display:none!important}svg.r-${name}{display:block!important}` });
    await page.screenshot({ path: path.join(out, `sky-band-${name}.png`), omitBackground: true });
}
await browser.close();
// PNG → WebP (menší): python3 -c "from PIL import Image; [Image.open(f'public/img/sky-band-{n}.png').save(f'public/img/sky-band-{n}.webp', quality=80, method=6) for n in 'abc']"

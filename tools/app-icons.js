/**
 * Ikony aplikace návrhu G pro Android a plochu počítače (manifest.webmanifest):
 * noční obloha jako body::before v tokens.css a logo SPŠD ve variantě pro tmavé
 * pozadí (bílá, korálová a červená šipka), stejně jako icon-180.png pro iPhone.
 * Ikony jsou neprůhledné: průhlednost vyplní launcher barvou background_color
 * nebo bílým podkladem a první šipka loga na ní mizela.
 *
 *   icon-g-192.png, icon-g-512.png                    purpose "any", logo na 70 % šířky
 *   icon-g-maskable-192.png, icon-g-maskable-512.png  purpose "maskable": celé logo leží
 *     v kruhu o poloměru 36 % (bezpečná zóna je 40 %, launcher ořízne kruh, čtverec i kapku)
 *
 * Kreslí Chromium z Playwrightu (devDependency) do <canvas>, PNG bez alfa kanálu zapíše Node.
 * Nová podoba ikon = nová jména souborů: nainstalovaná aplikace si ikonu obnoví, až manifest
 * odkáže jinam, a pod starou adresou by ji držely cache.
 * Použití:  node tools/app-icons.js
 */
const fs = require('fs');
const path = require('path');
const zlib = require('zlib');
const { chromium } = require('@playwright/test');

const OUT = path.join(__dirname, '..', 'public');

// obloha (tokens.css, noc): --sky-1, --sky-2, --sky-3 a záře --glow
const SKY = ['#050A1A', '#0B1430', '#15224B'];
const GLOW = 'rgba(150, 165, 255, .12)';
// logo SPŠD pro tmavé pozadí (spsd_logo_white.png); šipky v jeho souřadnicích (1000 × 713 px)
const CHEVRONS = [['#FFFFFF', 33], ['#EB5D43', 294], ['#FF0033', 555]];
const CHEVRON = [[0, 87.5], [87.5, 0], [409, 321.5], [87.5, 643], [0, 555.5], [233.5, 321.5]];
const LOGO = { x: 33, y: 35, w: 931, h: 643 };

const ICONS = [
    { file: 'icon-g-192.png', size: 192, logo: 0.70 },
    { file: 'icon-g-512.png', size: 512, logo: 0.70 },
    { file: 'icon-g-maskable-192.png', size: 192, safe: 0.36 },
    { file: 'icon-g-maskable-512.png', size: 512, safe: 0.36 },
];

/** V prohlížeči: nakreslí ikonu a vrátí pixely RGBA jako base64. */
function draw({ size, logo, safe, SKY, GLOW, CHEVRONS, CHEVRON, LOGO }) {
    const canvas = document.createElement('canvas');
    canvas.width = canvas.height = size;
    const ctx = canvas.getContext('2d');
    // linear-gradient(180deg, sky-1 0 %, sky-2 48 %, sky-3 100 %)
    const sky = ctx.createLinearGradient(0, 0, 0, size);
    sky.addColorStop(0, SKY[0]); sky.addColorStop(0.48, SKY[1]); sky.addColorStop(1, SKY[2]);
    ctx.fillStyle = sky;
    ctx.fillRect(0, 0, size, size);
    // radial-gradient(120% 60% at 85% -8%, glow, transparent 60%): elipsa = kruh stlačený na výšku
    ctx.save();
    ctx.translate(0.85 * size, -0.08 * size);
    ctx.scale(1, 0.5);
    const glow = ctx.createRadialGradient(0, 0, 0, 0, 0, 1.2 * size);
    glow.addColorStop(0, GLOW); glow.addColorStop(0.6, 'rgba(150, 165, 255, 0)');
    ctx.fillStyle = glow;
    ctx.fillRect(-2 * size, 0, 4 * size, 4 * size);
    ctx.restore();

    // měřítko loga: daná šířka, nebo nejvzdálenější vrchol loga na kraji kruhu safe × size
    const cx = LOGO.x + LOGO.w / 2, cy = LOGO.y + LOGO.h / 2;
    const reach = Math.max(...CHEVRONS.flatMap(([, x0]) => CHEVRON.map(([x, y]) => Math.hypot(x0 + x - cx, LOGO.y + y - cy))));
    const k = safe ? (safe * size) / reach : (logo * size) / LOGO.w;
    ctx.translate(size / 2, size / 2);
    ctx.scale(k, k);
    ctx.translate(-cx, -cy);
    for (const [color, x0] of CHEVRONS) {
        ctx.beginPath();
        CHEVRON.forEach(([x, y], i) => ctx[i ? 'lineTo' : 'moveTo'](x0 + x, LOGO.y + y));
        ctx.closePath();
        ctx.fillStyle = color;
        ctx.fill();
    }
    const { data } = ctx.getImageData(0, 0, size, size);
    let bin = '';
    for (let i = 0; i < data.length; i += 0x8000) bin += String.fromCharCode(...data.subarray(i, i + 0x8000));
    return btoa(bin);
}

const CRC = Array.from({ length: 256 }, (_, n) => {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xEDB88320 ^ (c >>> 1) : c >>> 1;
    return c >>> 0;
});
function crc32(buf) {
    let c = 0xFFFFFFFF;
    for (const b of buf) c = CRC[(c ^ b) & 255] ^ (c >>> 8);
    return (c ^ 0xFFFFFFFF) >>> 0;
}
function chunk(type, data) {
    const out = Buffer.alloc(12 + data.length);
    out.writeUInt32BE(data.length, 0);
    out.write(type, 4, 'ascii');
    data.copy(out, 8);
    out.writeUInt32BE(crc32(out.subarray(4, 8 + data.length)), 8 + data.length);
    return out;
}
/** PNG s barevným typem 2 (RGB bez alfa kanálu) z pixelů RGBA. */
function encodePng(size, rgba) {
    const raw = Buffer.alloc(size * (size * 3 + 1));
    for (let y = 0; y < size; y++) {
        raw[y * (size * 3 + 1)] = 0; // filtr None
        for (let x = 0; x < size; x++) {
            const s = (y * size + x) * 4, d = y * (size * 3 + 1) + 1 + x * 3;
            if (rgba[s + 3] !== 255) throw new Error('pixel ikony není neprůhledný');
            raw[d] = rgba[s]; raw[d + 1] = rgba[s + 1]; raw[d + 2] = rgba[s + 2];
        }
    }
    const ihdr = Buffer.alloc(13);
    ihdr.writeUInt32BE(size, 0); ihdr.writeUInt32BE(size, 4);
    ihdr[8] = 8; ihdr[9] = 2; // 8 bitů, RGB
    return Buffer.concat([
        Buffer.from([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]),
        chunk('IHDR', ihdr),
        chunk('IDAT', zlib.deflateSync(raw, { level: 9 })),
        chunk('IEND', Buffer.alloc(0)),
    ]);
}

(async () => {
    const browser = await chromium.launch();
    try {
        const context = await browser.newContext();
        // nic ze sítě: stránka je prázdná a kreslí se jen do canvasu
        await context.route('**/*', (route) => route.abort());
        const page = await context.newPage();
        for (const icon of ICONS) {
            const b64 = await page.evaluate(draw, { ...icon, SKY, GLOW, CHEVRONS, CHEVRON, LOGO });
            const png = encodePng(icon.size, Buffer.from(b64, 'base64'));
            fs.writeFileSync(path.join(OUT, icon.file), png);
            console.log(`${icon.file}: ${icon.size} × ${icon.size}, ${png.length} B`);
        }
    } finally {
        await browser.close();
    }
})().catch((err) => { console.error(err); process.exit(1); });

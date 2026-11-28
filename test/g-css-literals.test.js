// Barvy návrhu G jen přes tokeny: mimo public/css/g/tokens.css nesmí být v CSS barevný literál
// (#hex, rgb(), hsl(), oklch() a další funkce, jména barev). Bílé tóny psané natvrdo se rozcházely
// s tokeny (--hair, --chip, --rim) a kontrastní test v g-contrast.test.js je neviděl.
// Výjimky jsou níže i s důvodem; systémová jména barev (Canvas, CanvasText, Highlight…) pro
// režim vysokého kontrastu a klíčová slova transparent / currentColor literály nejsou.
const { test } = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const DIR = path.join(__dirname, '..', 'public', 'css', 'g');

// jména barev z CSS Color 4 bez systémových a bez transparent / currentColor
const NAMED = ('aliceblue antiquewhite aqua aquamarine azure beige bisque black blanchedalmond blue blueviolet brown '
    + 'burlywood cadetblue chartreuse chocolate coral cornflowerblue cornsilk crimson cyan darkblue darkcyan '
    + 'darkgoldenrod darkgray darkgreen darkgrey darkkhaki darkmagenta darkolivegreen darkorange darkorchid darkred '
    + 'darksalmon darkseagreen darkslateblue darkslategray darkslategrey darkturquoise darkviolet deeppink '
    + 'deepskyblue dimgray dimgrey dodgerblue firebrick floralwhite forestgreen fuchsia gainsboro ghostwhite gold '
    + 'goldenrod gray green greenyellow grey honeydew hotpink indianred indigo ivory khaki lavender lavenderblush '
    + 'lawngreen lemonchiffon lightblue lightcoral lightcyan lightgoldenrodyellow lightgray lightgreen lightgrey '
    + 'lightpink lightsalmon lightseagreen lightskyblue lightslategray lightslategrey lightsteelblue lightyellow lime '
    + 'limegreen linen magenta maroon mediumaquamarine mediumblue mediumorchid mediumpurple mediumseagreen '
    + 'mediumslateblue mediumspringgreen mediumturquoise mediumvioletred midnightblue mintcream mistyrose moccasin '
    + 'navajowhite navy oldlace olive olivedrab orange orangered orchid palegoldenrod palegreen paleturquoise '
    + 'palevioletred papayawhip peachpuff peru pink plum powderblue purple rebeccapurple red rosybrown royalblue '
    + 'saddlebrown salmon sandybrown seagreen seashell sienna silver skyblue slateblue slategray slategrey snow '
    + 'springgreen steelblue tan teal thistle tomato turquoise violet wheat white whitesmoke yellow yellowgreen').split(' ');
const LITERAL = new RegExp([
    '#[0-9a-f]{3,8}\\b',
    '\\b(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|color)\\(',
    // jméno barvy jako samostatné slovo hodnoty (ne white-space, .ico-red, --x-white)
    `(?<![-\\w.#@])(?:${NAMED.join('|')})(?![-\\w(])`,
].join('|'), 'gi');

/**
 * Povolené výjimky: [soubor, úryvek deklarace, důvod]. Úryvek musí v souboru opravdu být
 * (test to hlídá), takže výjimka nepřežije změnu, kvůli které vznikla.
 */
const EXCEPTIONS = [
    // SVG v data: URI je samostatný dokument: nevidí vlastní vlastnosti CSS ani currentColor
    ['base.css', "stroke='white'", 'šipka nativního <select> je SVG v data: URI, proměnné do něj neprojdou'],
    // maska bere jen alfa kanál, barva se nikdy nevykreslí
    ['base.css', 'mask-image: linear-gradient(#000', 'maska pruhu pod stavovým řádkem: rozhoduje jen alfa'],
    ['kiosk.css', 'mask-image: linear-gradient(to bottom, #000', 'maska rozplynutí tabule: rozhoduje jen alfa'],
];

/** Text CSS bez komentářů, s pozicemi řádků zachovanými. */
const stripComments = (css) => css.replace(/\/\*[\s\S]*?\*\//g, (m) => m.replace(/[^\n]/g, ' '));

test('public/css/g: barevné literály jen v tokens.css (kromě zdůvodněných výjimek)', () => {
    const files = fs.readdirSync(DIR).filter((f) => f.endsWith('.css') && f !== 'tokens.css');
    assert.ok(files.length >= 7, 'soubory návrhu G');
    const found = [];
    for (const file of files) {
        const lines = stripComments(fs.readFileSync(path.join(DIR, file), 'utf8')).split('\n');
        lines.forEach((line, i) => {
            // výjimku tvoří jen přesně uvedený úryvek; zbytek řádku se kontroluje dál
            let rest = line;
            for (const [f, snippet] of EXCEPTIONS) if (f === file) rest = rest.split(snippet).join(' ');
            for (const m of rest.matchAll(LITERAL)) found.push(`${file}:${i + 1}: ${m[0]}  ←  ${line.trim().slice(0, 110)}`);
        });
    }
    assert.deepStrictEqual(found, [], 'barvu přidej jako token do tokens.css');
});

test('výjimky z barevných literálů pořád platí (úryvek v souboru je)', () => {
    for (const [file, snippet, why] of EXCEPTIONS) {
        const css = fs.readFileSync(path.join(DIR, file), 'utf8');
        assert.ok(css.includes(snippet), `${file}: výjimka „${why}“ už není potřeba, smaž ji`);
    }
});

test('vzor barevného literálu: najde hex, funkce i jména, nesplete si je s vlastnostmi a třídami', () => {
    const hits = (s) => (s.match(LITERAL) || []).length;
    for (const s of ['color: #fff', 'background: #FFDC7A', 'x: rgb(255 255 255 / .1)', 'x: rgba(0,0,0,.5)', 'x: hsl(0 0% 100%)',
        'x: oklch(70% .1 200)', 'color: white', 'border: 1px solid black', 'color: Red']) assert.equal(hits(s), 1, s);
    for (const s of ['white-space: nowrap', '.ico-red { }', '--now-white: 1px', 'color: var(--tx)', 'background: transparent',
        'color: currentColor', 'background: Canvas', 'color: CanvasText', 'url(icons.svg#calendar)', 'grid-area: h after']) assert.equal(hits(s), 0, s);
});

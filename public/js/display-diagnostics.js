/**
 * Diagnostika zobrazení: skrytý blok v Nastavení → O aplikaci (odemkne se pětinásobným
 * ťuknutím na název aplikace, schová se dalším pětinásobným). Jen čte velikosti a režim
 * zobrazení, nic neposílá ani neukládá kromě přepínače v localStorage ('displayDiagnostics').
 * Slouží k ladění vzhledu na iPhonu, kde se nedá připojit Web Inspector.
 */

export const DIAG_KEY = 'displayDiagnostics';
const TAPS_TO_TOGGLE = 5;

const num = (v) => (Number.isFinite(v) ? String(Math.round(v)) : '—');
const yesNo = (v) => (v ? 'ano' : 'ne');

/**
 * Sebere hodnoty z prostředí (window, document, navigator, screen a změřené vložky).
 * Všechna čtení jsou obalená tak, aby diagnostika nikdy nezpůsobila chybu.
 * @param {{ win: Window, doc: Document, measureInsets?: () => {top:number,right:number,bottom:number,left:number} }} env
 * @returns {{ label: string, value: string }[]}
 */
export function collectDisplayInfo({ win, doc, measureInsets = () => ({}) }) {
    const root = doc.documentElement;
    const vv = win.visualViewport;
    const nav = win.navigator || {};
    const insets = measureInsets() || {};
    const panel = doc.querySelector('dialog.g-sheet[open]');
    const rect = panel ? panel.getBoundingClientRect() : null;
    const standalone = typeof win.matchMedia === 'function' && win.matchMedia('(display-mode: standalone)').matches;
    return [
        { label: 'Výška okna (innerHeight)', value: num(win.innerHeight) },
        { label: 'Výška dokumentu (clientHeight)', value: num(root.clientHeight) },
        { label: 'Viditelná oblast: výška', value: vv ? num(vv.height) : '—' },
        { label: 'Viditelná oblast: posun (offsetTop)', value: vv ? num(vv.offsetTop) : '—' },
        { label: 'Výška obrazovky (screen.height)', value: num(win.screen && win.screen.height) },
        { label: 'Poměr pixelů (devicePixelRatio)', value: num(win.devicePixelRatio) },
        { label: 'Samostatná aplikace (display-mode)', value: yesNo(standalone) },
        { label: 'navigator.standalone', value: typeof nav.standalone === 'boolean' ? yesNo(nav.standalone) : 'neuvedeno' },
        { label: 'Bezpečná oblast nahoře', value: `${num(insets.top)} px` },
        { label: 'Bezpečná oblast vpravo', value: `${num(insets.right)} px` },
        { label: 'Bezpečná oblast dole', value: `${num(insets.bottom)} px` },
        { label: 'Bezpečná oblast vlevo', value: `${num(insets.left)} px` },
        { label: 'Klávesnice (data-keyboard)', value: yesNo(root.hasAttribute('data-keyboard')) },
        { label: '--vv-h', value: (panel && panel.style && panel.style.getPropertyValue('--vv-h')) || '—' }, // na otevřeném panelu (viewport.js)
        { label: 'Otevřený panel', value: rect ? `${panel.id || 'panel'}: ${num(rect.top)} až ${num(rect.bottom)}` : 'žádný' },
    ];
}

/** Bezpečné vložky změřené přes skrytý prvek s padding: env(safe-area-inset-*), v px. */
export function measureSafeArea(doc, win) {
    const probe = doc.createElement('div');
    probe.setAttribute('aria-hidden', 'true');
    probe.style.cssText = 'position:fixed;top:0;left:0;visibility:hidden;pointer-events:none;'
        + 'padding:env(safe-area-inset-top) env(safe-area-inset-right) env(safe-area-inset-bottom) env(safe-area-inset-left)';
    doc.body.appendChild(probe);
    try {
        const cs = win.getComputedStyle(probe);
        const px = (v) => parseFloat(v) || 0;
        return { top: px(cs.paddingTop), right: px(cs.paddingRight), bottom: px(cs.paddingBottom), left: px(cs.paddingLeft) };
    } finally {
        probe.remove();
    }
}

/** Vykreslí řádky do seznamu; texty jen přes textContent. */
export function renderRows(list, rows) {
    list.replaceChildren(...rows.map(({ label, value }) => {
        const row = list.ownerDocument.createElement('div');
        row.className = 'set-row set-diag-row';
        const text = list.ownerDocument.createElement('span');
        text.className = 'set-row-text';
        const title = list.ownerDocument.createElement('span');
        title.className = 'set-row-title';
        title.textContent = label;
        const val = list.ownerDocument.createElement('span');
        val.className = 'set-row-value';
        val.textContent = value;
        text.append(title);
        row.append(text, val);
        return row;
    }));
}

/**
 * Zapojí skrytý blok (#settingsDiag, #settingsDiagRows) a spouštěč (.set-about .set-row-title).
 * Při zobrazeném bloku se přepočítá při resize okna a změnách visualViewport.
 * @returns {{ refresh: () => void, setVisible: (on: boolean) => void }}
 */
export function initDisplayDiagnostics(doc = document, win = window) {
    const block = doc.getElementById('settingsDiag');
    const list = doc.getElementById('settingsDiagRows');
    const trigger = doc.querySelector('.set-about .set-row-title');
    if (!block || !list) return { refresh() {}, setVisible() {} };

    const refresh = () => {
        if (block.hidden) return;
        renderRows(list, collectDisplayInfo({ win, doc, measureInsets: () => measureSafeArea(doc, win) }));
    };
    const setVisible = (on) => {
        block.hidden = !on;
        try {
            if (on) win.localStorage.setItem(DIAG_KEY, '1');
            else win.localStorage.removeItem(DIAG_KEY);
        } catch { /* soukromé okno: přepínač se jen nezapamatuje */ }
        refresh();
    };

    let taps = 0;
    trigger?.addEventListener('click', () => {
        taps += 1;
        if (taps < TAPS_TO_TOGGLE) return;
        taps = 0;
        setVisible(block.hidden);
    });

    let remembered = false;
    try { remembered = win.localStorage.getItem(DIAG_KEY) === '1'; } catch { /* bez úložiště */ }
    block.hidden = !remembered;

    win.addEventListener('resize', refresh);
    if (win.visualViewport) {
        win.visualViewport.addEventListener('resize', refresh);
        win.visualViewport.addEventListener('scroll', refresh);
    }
    refresh();
    return { refresh, setVisible };
}

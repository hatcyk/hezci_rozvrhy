/**
 * Živé pozadí (Nastavení → Vzhled → Animované pozadí): v tmavém motivu tři světelné pásy (návrh pozadi-navrh.html).
 *  - Pásy jsou SVG v index.html (<div class="g-sky" id="sky">); pohyb je jen CSS (base.css, transform a opacity).
 *  - Volba se ukládá do localStorage 'background' ('animated' / 'static'). Bez uložené volby platí motiv: tmavý
 *    má pohyb zapnutý, světlý ho nemá (pásy tam nejsou). Kdo výslovně vypnul ('static'), zůstane vypnutý.
 *  - WCAG 2.2.2: pohyb delší než 5 s musí jít zastavit; přepínač v Nastavení ho zastaví i spustí.
 *  - prefers-reduced-motion: CSS pohyb nepustí a settings.js přepínač zablokuje; pásy stojí v klidové poloze.
 *  - Skrytá karta, otevřený panel nebo klávesnice pohyb pozastaví (data-paused, initSky) a po návratu pokračuje.
 */

export const BACKGROUND_KEY = 'background';
const ATTR = 'data-background';

/** Uložená volba: 'animated' nebo 'static'; cokoli jiného (i nic) znamená „nenastaveno“, rozhodne motiv. */
export function resolveBackground(saved) {
    return saved === 'animated' || saved === 'static' ? saved : null;
}

/** Atribut <html data-background> jen pro výslovnou volbu; bez něj platí motiv (CSS). */
function apply(value) {
    const root = document.documentElement;
    if (value) root.setAttribute(ATTR, value);
    else root.removeAttribute(ATTR);
}

/** Při startu: uložená volba, jinak nic (motiv rozhodne). */
export function applySavedBackground() {
    let saved = null;
    try { saved = localStorage.getItem(BACKGROUND_KEY); } catch { /* storage blocked: motiv rozhodne */ }
    apply(resolveBackground(saved));
}

/** Je pohyb zapnutý (volba, a bez volby tmavý motiv)? Omezený pohyb a kiosk ho CSS stejně nepustí. */
export function isBackgroundAnimated() {
    const root = document.documentElement;
    const value = resolveBackground(root.getAttribute(ATTR));
    if (value) return value === 'animated';
    return root.getAttribute('data-theme') !== 'light';
}

/** Přepínač v Nastavení: platí hned, bez obnovení. */
export function setBackgroundAnimated(on) {
    const value = on ? 'animated' : 'static';
    apply(value);
    try { localStorage.setItem(BACKGROUND_KEY, value); } catch { /* storage blocked: jen tato návštěva */ }
}

/** Systém žádá méně pohybu: animace je vypnutá a nejde zapnout. */
export function motionReduced() {
    return !!(window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches);
}

/**
 * Pozastavení pohybu pásů (atribut data-paused na #sky, CSS ho zastaví přes animation-play-state, takže
 * pohyb po zavření pokračuje ze stejného místa). Pohyb stojí, když:
 *  - je skrytá karta (document.hidden),
 *  - je otevřený nějaký panel (událost sheetchange z bottom-sheet.js; panel pásy zakrývá),
 *  - je otevřená klávesnice (data-keyboard na <html>, viewport.js; pásy pod ní nejsou vidět).
 * Vrací funkci, která stav přepočítá (volá ji i testy).
 */
export function initSky() {
    let sheetsOpen = 0;
    const sync = () => {
        const sky = document.getElementById('sky');
        if (!sky) return;
        const keyboard = document.documentElement.getAttribute('data-keyboard') !== null;
        // jen počet ze sheetchange: dialog otevřený mimo openBottomSheet (např. upozornění na motiv) by se
        // po zavření nikdy neohlásil a pásy by zůstaly stát
        sky.toggleAttribute('data-paused', !!document.hidden || sheetsOpen > 0 || keyboard);
    };
    document.addEventListener('visibilitychange', sync);
    document.addEventListener('sheetchange', (e) => {
        sheetsOpen = (e.detail && e.detail.count) || 0;
        sync();
    });
    if (typeof MutationObserver === 'function') {
        new MutationObserver(sync).observe(document.documentElement, { attributes: true, attributeFilter: ['data-keyboard'] });
    }
    sync();
    return sync;
}

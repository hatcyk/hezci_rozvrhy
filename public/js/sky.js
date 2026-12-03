/**
 * Živé pozadí (Nastavení → Vzhled → Animované pozadí): v tmavém motivu tři světelné pásy (návrh pozadi-navrh.html).
 *  - Pásy jsou SVG v index.html (<div class="g-sky" id="sky">); pohyb je jen CSS (base.css, transform a opacity).
 *  - Volba se ukládá do localStorage 'background' ('animated' / 'static'). Bez uložené volby platí motiv: tmavý
 *    má pohyb zapnutý, světlý ho nemá (pásy tam nejsou). Kdo výslovně vypnul ('static'), zůstane vypnutý.
 *  - WCAG 2.2.2: pohyb delší než 5 s musí jít zastavit; přepínač v Nastavení ho zastaví i spustí.
 *  - prefers-reduced-motion: CSS pohyb nepustí a settings.js přepínač zablokuje; pásy stojí v klidové poloze.
 *  - Skrytá karta pozastaví pohyb (data-paused) a po návratu pokračuje.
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

/** Skrytá karta: pohyb pásů se pozastaví, po návratu pokračuje (bez smyčky v JS). */
export function initSky() {
    const sync = () => {
        const sky = document.getElementById('sky');
        if (sky) sky.toggleAttribute('data-paused', !!document.hidden);
    };
    document.addEventListener('visibilitychange', sync);
    sync();
}

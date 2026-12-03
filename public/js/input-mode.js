/**
 * Způsob ovládání: <html data-input="pointer"> po dotyku, peru nebo myši,
 * "keyboard" po Tab, šipkách, Enter nebo mezerníku mimo textová pole.
 *
 * base.css podle toho kreslí obrys fokusu: WebKit na iPhonu bere jako focus-visible
 * i fokus vrácený skriptem po zavření panelu, a tak svítilo skoro všechno, na co
 * uživatel ťukne. Po dotyku se obrys nekreslí (fokus zůstává pro čtečky), z klávesnice
 * zůstává zlatý. Tab se počítá i v textovém poli (dál se jde klávesnicí).
 */

const TEXT_INPUT_TYPES = new Set(['text', 'search', 'email', 'url', 'tel', 'password', 'number']);
const NAV_KEYS = new Set(['Tab']);
const CONTROL_KEYS = new Set(['ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight', 'Enter', ' ', 'Spacebar']);

/** Textové pole: do něj se píše, šipky a Enter tam nejsou ovládání. */
export function isTextField(el) {
    if (!el || !el.tagName) return false;
    if (el.isContentEditable) return true;
    const tag = el.tagName.toUpperCase();
    if (tag === 'TEXTAREA') return true;
    return tag === 'INPUT' && TEXT_INPUT_TYPES.has((el.type || 'text').toLowerCase());
}

/** Režim, který klávesa signalizuje, nebo null (nic nemění). */
export function modeForKey(key, inTextField) {
    if (NAV_KEYS.has(key)) return 'keyboard';
    if (CONTROL_KEYS.has(key) && !inTextField) return 'keyboard';
    return null;
}

/**
 * Sleduje způsob ovládání a zapisuje ho do root (výchozí <html>). Vrací funkci,
 * která posluchače odstraní.
 */
export function initInputMode({ root = document.documentElement, doc = document } = {}) {
    const set = (mode) => {
        if (root.getAttribute('data-input') !== mode) root.setAttribute('data-input', mode);
    };
    const onPointer = () => set('pointer');
    const onKey = (e) => {
        const mode = modeForKey(e.key, isTextField(doc.activeElement));
        if (mode) set(mode);
    };
    const capture = { capture: true };
    doc.addEventListener('pointerdown', onPointer, { ...capture, passive: true });
    doc.addEventListener('keydown', onKey, capture);
    return () => {
        doc.removeEventListener('pointerdown', onPointer, capture);
        doc.removeEventListener('keydown', onKey, capture);
    };
}

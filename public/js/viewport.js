/**
 * Visible area above the on-screen keyboard (phones).
 *
 * iOS Safari and the installed app do not shrink the layout viewport when the
 * keyboard opens: the keyboard covers the page, and iOS may pan the visible
 * part (the visual viewport) down to show the focused field. position: fixed
 * counts from the layout viewport, so a bottom sheet with a search field ended
 * behind the keyboard, slid under the status bar, or out of sight entirely
 * (photos 7805, 7807). Chrome on Android behaves the same by default.
 *
 * watchVisibleArea() keeps the visible area in CSS variables on the open sheets
 *   --vv-top  how far the visible area is panned from the top of the layout viewport
 *   --vv-h    its height
 * and sets data-keyboard on <html> while the keyboard is open; sheets.css and shell.css
 * use them. It runs only while a sheet is open (bottom-sheet.js). createScrollLock() keeps the page behind an open sheet in place.
 */

/** A visual viewport this much shorter than the layout viewport is a keyboard, not a toolbar. */
export const KEYBOARD_MIN_PX = 150;

/**
 * @param {{ innerHeight: number, clientHeight?: number, vvHeight?: number, vvTop?: number, scale?: number }} m
 *   window.innerHeight, document.documentElement.clientHeight (the installed iOS app reports
 *   it without the status bar) and the visualViewport height, offsetTop and scale
 * @returns {{ top: number, height: number, keyboard: boolean } | null} null = leave the layout alone
 *   (no visualViewport, or pinch zoom: then the visible area is not the keyboard's doing)
 */
export function visibleArea({ innerHeight, clientHeight = 0, vvHeight, vvTop = 0, scale = 1 }) {
    if (!(vvHeight > 0) || Math.abs(scale - 1) > 0.01) return null;
    const layout = Math.max(innerHeight || 0, clientHeight || 0);
    return { top: Math.max(0, vvTop || 0), height: vvHeight, keyboard: layout - vvHeight > KEYBOARD_MIN_PX };
}

/** Otevřené panely (dialog.g-sheet[open]): na ně se zapisují --vv-top a --vv-h, ne na <html>. */
const openSheetEls = () => (typeof document !== 'undefined' ? [...document.querySelectorAll('dialog.g-sheet[open]')] : []);

/**
 * Sleduje visualViewport (resize, scroll) a window (resize: když se klávesnice zavře, iOS nemusí poslat
 * událost visualViewport, a příznak i zkrácená výška by zůstaly).
 *  - --vv-top a --vv-h se zapisují na otevřené panely, jen při otevřené klávesnici; CSS je čte na samotném dialogu.
 *    Dědičná vlastnost na <html> by přepočítala styly celého dokumentu při každém snímku klávesnice.
 *  - data-keyboard se přepíná na <html> (shell.css schovává lištu a lupu).
 *  - Zápis je nejvýš jednou za snímek (requestAnimationFrame) a jen když se hodnota změnila.
 * Volá se jen při otevřeném panelu (bottom-sheet.js startVisibleArea / stopVisibleArea).
 * @param {Window} [win]
 * @param {HTMLElement} [root] - default document.documentElement
 * @param {() => Element[]} [sheetsOf] - otevřené panely
 * @returns {{ refresh: () => void, stop: () => void }} refresh zapíše hned (nový panel), stop vše uklidí
 */
export function watchVisibleArea(win = globalThis.window, root = null, sheetsOf = openSheetEls) {
    const vv = win && win.visualViewport;
    if (!vv) return { refresh() {}, stop() {} };
    root = root || document.documentElement;
    let queued = false;
    let stopped = false;
    let last = null;                 // poslední zapsané hodnoty: top, height, keyboard
    const touched = new Set();       // panely, na které jsme něco zapsali

    const clear = (el) => {
        el.style.removeProperty('--vv-top');
        el.style.removeProperty('--vv-h');
        touched.delete(el);
    };
    const write = () => {
        queued = false;
        if (stopped) return;
        const area = visibleArea({ innerHeight: win.innerHeight, clientHeight: root.clientHeight, vvHeight: vv.height, vvTop: vv.offsetTop, scale: vv.scale });
        const top = area ? Math.round(area.top) : null;
        const height = area ? Math.round(area.height) : null;
        const keyboard = !!(area && area.keyboard);
        const sheets = sheetsOf();
        for (const el of [...touched]) if (!sheets.includes(el)) clear(el);
        if (last && last.top === top && last.height === height && last.keyboard === keyboard) return;
        last = { top, height, keyboard };
        // Proměnné jen při otevřené klávesnici: CSS je čte jen pod :root[data-keyboard] (sheets.css). Jinak
        // by zápis na panel (dědičná vlastnost) přepočítal celý jeho obsah při každém otevření.
        for (const el of sheets) {
            if (keyboard) {
                el.style.setProperty('--vv-top', `${top}px`);
                el.style.setProperty('--vv-h', `${height}px`);
                touched.add(el);
            } else {
                clear(el);
            }
        }
        if (keyboard) root.setAttribute('data-keyboard', '');
        else root.removeAttribute('data-keyboard');
    };
    const schedule = () => {
        if (queued || stopped) return;
        if (typeof win.requestAnimationFrame !== 'function') { write(); return; }
        queued = true;
        win.requestAnimationFrame(write);
    };
    vv.addEventListener('resize', schedule);
    vv.addEventListener('scroll', schedule);
    win.addEventListener('resize', schedule);
    const refresh = () => { last = null; write(); };
    refresh();
    return {
        refresh,
        stop() {
            if (stopped) return;
            stopped = true;
            vv.removeEventListener('resize', schedule);
            vv.removeEventListener('scroll', schedule);
            win.removeEventListener('resize', schedule);
            for (const el of [...touched]) clear(el);
            root.removeAttribute('data-keyboard');
        },
    };
}

/**
 * Should a one-finger vertical drag be stopped while a sheet is open?
 * The page behind is fixed, but with the keyboard open iOS still lets a drag pan the visible area over
 * the page: in the search sheet the page behind slid and the list did not move (photos of 19. 12., 15:55).
 * A drag goes through only to an element that can still scroll in its direction; a list at its end, the
 * field, the heading, the handle and the backdrop stop it, so nothing outside the sheet moves.
 * @param {Element|null} target - where the finger went down
 * @param {number} dy - finger movement since the last event (positive = down: the content would go up)
 * @param {(el: Element) => { overflowY: string }} styleOf - getComputedStyle
 * @returns {boolean} true = preventDefault
 */
export function touchMoveBlocked(target, dy, styleOf) {
    for (let el = target; el && el.nodeType === 1; el = el.parentElement) {
        const oy = styleOf(el).overflowY;
        if ((oy === 'auto' || oy === 'scroll') && el.scrollHeight > el.clientHeight + 1) {
            if (dy === 0) return false;
            if (dy > 0 && el.scrollTop > 0) return false;
            if (dy < 0 && el.scrollTop + el.clientHeight < el.scrollHeight - 1) return false;
        }
        if (el.tagName === 'DIALOG') break; // above a sheet only the page, and that must not move
    }
    return true;
}

/**
 * Lock the page behind open sheets: the body is fixed at its current scroll
 * position, so nothing behind the sheet scrolls or jumps when iOS reveals the
 * focused field, and the page returns to the same place afterwards. While
 * locked, a drag that nothing in the sheet can scroll is stopped (touchMoveBlocked).
 * Counts nested locks (a sheet opened over another).
 * @param {Window} [win] - default window
 * @param {HTMLElement} [body] - default document.body
 */
export function createScrollLock(win = null, body = null) {
    let depth = 0;
    let y = 0;
    const w = () => win || window;
    const b = () => body || document.body;
    let lastX = 0;
    let lastY = 0;
    const onStart = (e) => {
        if (e.touches.length !== 1) return;
        lastX = e.touches[0].clientX;
        lastY = e.touches[0].clientY;
    };
    const onMove = (e) => {
        // two fingers: pinch zoom in a browser tab is the user's; not cancelable: a scroll already runs
        if (e.touches.length !== 1 || !e.cancelable) return;
        const t = e.touches[0];
        const dx = t.clientX - lastX;
        const dy = t.clientY - lastY;
        lastX = t.clientX;
        lastY = t.clientY;
        if (Math.abs(dx) > Math.abs(dy)) return; // sideways: chips and sliders keep their drag
        if (touchMoveBlocked(e.target, dy, (el) => w().getComputedStyle(el))) e.preventDefault();
    };
    const doc = () => w().document;
    return {
        lock() {
            if (depth++ > 0) return;
            y = w().scrollY || 0;
            Object.assign(b().style, { position: 'fixed', top: `-${y}px`, left: '0px', right: '0px' });
            const d = doc();
            if (d && d.addEventListener) {
                d.addEventListener('touchstart', onStart, { passive: true, capture: true });
                d.addEventListener('touchmove', onMove, { passive: false, capture: true });
            }
        },
        unlock() {
            if (depth === 0 || --depth > 0) return;
            const d = doc();
            if (d && d.removeEventListener) {
                d.removeEventListener('touchstart', onStart, { capture: true });
                d.removeEventListener('touchmove', onMove, { capture: true });
            }
            Object.assign(b().style, { position: '', top: '', left: '', right: '' });
            w().scrollTo({ top: y, left: 0, behavior: 'instant' });
        },
    };
}

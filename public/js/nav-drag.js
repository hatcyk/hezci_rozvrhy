/**
 * Spodní lišta na telefonu: vybraná záložka je „kapka“ (.vn-pill), která se mezi záložkami přesouvá.
 * Prst se dá po liště táhnout: kapka jede pod prstem a po puštění se otevře záložka, na které skončila.
 * Ťuknutí funguje dál jako odkaz (view-router.js). Na počítači je lišta svislý seznam a kapka se neukazuje.
 */

/** Na které záložce (0…count−1) je bod x v liště od left o šířce width. */
export function tabIndexAt(x, left, width, count) {
    if (!(width > 0) || count < 1) return 0;
    return Math.max(0, Math.min(count - 1, Math.floor(((x - left) / width) * count)));
}

/** Tah kratší než tolik px je ťuknutí. */
export const DRAG_MIN_PX = 8;

/**
 * @param {HTMLElement} nav - #viewNav
 * @param {{ onPick: (view: string) => void }} opts - volá se po puštění na jiné záložce
 */
export function initNavDrag(nav, { onPick }) {
    if (!nav || !window.PointerEvent) return;
    const links = () => [...nav.querySelectorAll('a[data-view]')];
    let drag = null;        // { id, x0, moved, index }
    let swallowClick = false;

    const mark = (index) => {
        nav.style.setProperty('--vn-i', String(index));
        links().forEach((a, i) => a.classList.toggle('is-target', i === index));
    };
    const end = (pick) => {
        if (!drag) return;
        const { moved, index } = drag;
        drag = null;
        nav.classList.remove('is-dragging');
        const list = links();
        list.forEach(a => a.classList.remove('is-target'));
        const current = list.findIndex(a => a.hasAttribute('aria-current'));
        if (pick && moved && list[index] && index !== current) {
            swallowClick = true;
            onPick(list[index].dataset.view); // view-router nastaví aria-current i --vn-i
        } else {
            nav.style.setProperty('--vn-i', String(Math.max(0, current)));
            if (moved) swallowClick = true;
        }
    };

    nav.addEventListener('pointerdown', (e) => {
        swallowClick = false; // po tahu nemusel žádný click přijít: další ťuknutí už musí projít
        if (e.pointerType === 'mouse' || !e.isPrimary) return;
        const list = links();
        drag = { id: e.pointerId, x0: e.clientX, moved: false, index: Math.max(0, list.findIndex(a => a.hasAttribute('aria-current'))) };
    });
    nav.addEventListener('pointermove', (e) => {
        if (!drag || e.pointerId !== drag.id) return;
        if (!drag.moved) {
            if (Math.abs(e.clientX - drag.x0) < DRAG_MIN_PX) return;
            drag.moved = true;
            nav.classList.add('is-dragging');
            try { nav.setPointerCapture(e.pointerId); } catch { /* starší prohlížeč: tah skončí na okraji lišty */ }
        }
        const r = nav.getBoundingClientRect();
        const index = tabIndexAt(e.clientX, r.left, r.width, links().length);
        drag.index = index;
        mark(index);
    });
    nav.addEventListener('pointerup', (e) => { if (drag && e.pointerId === drag.id) end(true); });
    nav.addEventListener('pointercancel', (e) => { if (drag && e.pointerId === drag.id) end(false); });
    // po tahu prohlížeč pošle i click na záložku pod prstem: ten už nic nedělá
    nav.addEventListener('click', (e) => {
        if (!swallowClick) return;
        swallowClick = false;
        e.preventDefault();
        e.stopImmediatePropagation();
    }, true);
}

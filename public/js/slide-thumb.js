/**
 * Posuvný podklad vybrané položky: v přepínači (.g-seg) a v pásu dnů (.wk-strip) se vybranost
 * nepřepne skokem, ale plocha přejede od staré položky k nové (stejně jako kapka ve spodní liště).
 * Podklad je ::before kontejneru (base.css, shell.css) a čte --th-x, --th-y, --th-w, --th-h, které
 * sem zapisujeme. Proměnné jsou na kontejneru, takže přežijí i překreslení položek přes innerHTML.
 * Bez JS nebo ve vysokém kontrastu zůstává vybraná položka obarvená sama (pravidla platí jen pod
 * [data-thumb]).
 */

const SELECTED = '[aria-pressed="true"], [aria-selected="true"], [aria-current], .active';

/** Poloha podkladu vůči kontejneru (bez jeho rámečku), zaokrouhlená na půl pixelu. */
export function thumbBox(container, target) {
    const r = (n) => Math.round(n * 2) / 2;
    return {
        x: r(target.left - container.left - container.borderLeft + (container.scrollLeft || 0)),
        y: r(target.top - container.top - container.borderTop),
        w: r(target.width),
        h: r(target.height),
    };
}

/**
 * @param {HTMLElement} el - kontejner
 * @param {{ part?: string }} [opts] - part: selektor části vybrané položky, pod kterou podklad patří
 */
export function watchThumb(el, { part = '' } = {}) {
    if (!el || el.dataset.thumb !== undefined) return;
    let queued = false;
    const place = () => {
        queued = false;
        const picked = [...el.children].find(c => c.matches(SELECTED));
        const target = picked && part ? picked.querySelector(part) : picked;
        const box = el.getBoundingClientRect();
        if (!target || !box.width) { delete el.dataset.thumb; return; }
        const cs = getComputedStyle(el);
        const t = thumbBox(
            { left: box.left, top: box.top, scrollLeft: el.scrollLeft, borderLeft: parseFloat(cs.borderLeftWidth) || 0, borderTop: parseFloat(cs.borderTopWidth) || 0 },
            target.getBoundingClientRect());
        el.style.setProperty('--th-x', `${t.x}px`);
        el.style.setProperty('--th-y', `${t.y}px`);
        el.style.setProperty('--th-w', `${t.w}px`);
        el.style.setProperty('--th-h', `${t.h}px`);
        el.toggleAttribute('data-thumb-now', picked.classList.contains('today-btn'));
        if (el.dataset.thumb === undefined) {
            // první umístění bez přejezdu z levého horního rohu; přechod až od dalšího snímku
            el.dataset.thumb = '';
            requestAnimationFrame(() => { if (el.dataset.thumb !== undefined) el.dataset.thumb = 'on'; });
        }
    };
    const schedule = () => {
        if (queued) return;
        queued = true;
        requestAnimationFrame(place);
    };
    new MutationObserver(schedule).observe(el, {
        subtree: true, childList: true, attributes: true,
        attributeFilter: ['aria-pressed', 'aria-selected', 'aria-current', 'class', 'hidden'],
    });
    if (typeof ResizeObserver === 'function') new ResizeObserver(schedule).observe(el);
    schedule();
}

/** Zapne posuvný podklad na všech přepínačích a v pásu dnů. */
export function initSlideThumbs(root = document) {
    if (typeof MutationObserver !== 'function') return;
    root.querySelectorAll('.g-seg').forEach(el => watchThumb(el));
    root.querySelectorAll('.wk-strip').forEach(el => watchThumb(el, { part: '.wk-num' }));
}

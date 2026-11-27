/**
 * Animované pozadí (Nastavení → Vzhled → Animované pozadí): obloha pomalu „dýchá“.
 *  - The motion is all CSS (base.css, layer motion: transform and opacity only, run by the
 *    compositor) on <div class="g-sky" id="sky">; <html data-background="animated"> turns it on.
 *  - Off by default; the choice is kept in localStorage 'background' ('animated' / 'static').
 *    WCAG 2.2.2: motion longer than 5 s can be stopped by the same switch that started it.
 *  - prefers-reduced-motion: CSS does not show it and settings.js disables the switch.
 *  - A hidden tab pauses the layers (animation-play-state) and they go on when it is back.
 */

export const BACKGROUND_KEY = 'background';
const ATTR = 'data-background';

/** The saved choice: 'animated' only for exactly that value, anything else is the still sky. */
export function resolveBackground(saved) {
    return saved === 'animated' ? 'animated' : 'static';
}

function apply(value) {
    const root = document.documentElement;
    if (value === 'animated') root.setAttribute(ATTR, 'animated');
    else root.removeAttribute(ATTR);
}

/** At start: the saved choice, otherwise the still sky. */
export function applySavedBackground() {
    let saved = null;
    try { saved = localStorage.getItem(BACKGROUND_KEY); } catch { /* storage blocked: still sky */ }
    apply(resolveBackground(saved));
}

/** Is the animated background chosen (it still stays still with reduced motion, in the kiosk and in print). */
export function isBackgroundAnimated() {
    return document.documentElement.getAttribute(ATTR) === 'animated';
}

/** Switch in the settings: applies at once, no reload. */
export function setBackgroundAnimated(on) {
    const value = on ? 'animated' : 'static';
    apply(value);
    try { localStorage.setItem(BACKGROUND_KEY, value); } catch { /* storage blocked: this visit only */ }
}

/** The system asks for less motion: the animation is off and cannot be turned on. */
export function motionReduced() {
    return !!(window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches);
}

/** Hidden tab: the sky layers stop, so nothing runs in the background; they go on when it is back. */
export function initSky() {
    const sync = () => {
        const sky = document.getElementById('sky');
        if (sky) sky.toggleAttribute('data-paused', !!document.hidden);
    };
    document.addEventListener('visibilitychange', sync);
    sync();
}

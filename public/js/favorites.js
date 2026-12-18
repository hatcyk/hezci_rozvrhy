/**
 * Favorites Module
 * Handles favorite timetables – loading, saving, toggling
 */

import { state, updateState } from './state.js';
import { apiFetch } from './api.js';
import { showToast } from './toast.js';
import { apiError } from './api-error.js';
import { createFavoriteSync } from './favorites-sync.js';

export const HEART_FILLED_SVG = `<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20.84 4.61a5.5 5.5 0 0 0-7.78 0L12 5.67l-1.06-1.06a5.5 5.5 0 0 0-7.78 7.78l1.06 1.06L12 21.23l7.78-7.78 1.06-1.06a5.5 5.5 0 0 0 0-7.78z"></path></svg>`;
export const HEART_OUTLINE_SVG = `<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20.84 4.61a5.5 5.5 0 0 0-7.78 0L12 5.67l-1.06-1.06a5.5 5.5 0 0 0-7.78 7.78l1.06 1.06L12 21.23l7.78-7.78 1.06-1.06a5.5 5.5 0 0 0 0-7.78z"></path></svg>`;

export function isFavorite(type, id) {
    return state.favoriteTimetables.some(f => f.type === type && f.id === id);
}

export async function loadFavorites() {
    try {
        if (!localStorage.getItem('userId')) return;

        const version = sync.version();
        const response = await apiFetch((userId) => [`/api/favorites/${encodeURIComponent(userId)}`]);
        if (!response.ok) throw new Error('Failed to load favorites');

        const data = await response.json();
        // Serverový seznam je starší, když mezitím přišla změna (čeká nebo už proběhla) – ta platí
        if (sync.version() === version && sync.idle()) {
            updateState('favoriteTimetables', data.favoriteTimetables || []);
            document.dispatchEvent(new CustomEvent('favoriteschanged'));
        }
    } catch (error) {
        console.error('Failed to load favorites:', error);
    }
}

/** Odešle seznam oblíbených na server (přihlášení a ověření tokenu řeší apiFetch). */
async function sendFavorites(list) {
    const response = await apiFetch((userId) => [`/api/favorites/${encodeURIComponent(userId)}`, {
        method: 'POST',
        body: JSON.stringify({ favoriteTimetables: list })
    }]);

    if (!response.ok) throw await apiError(response, 'Zkontrolujte připojení a zkuste to znovu.');
}

/** Uloží seznam a teprve po odpovědi serveru ho nastaví (bez optimismu). */
export async function saveFavorites(list) {
    try {
        await sendFavorites(list);
        updateState('favoriteTimetables', list);
    } catch (error) {
        console.error('Failed to save favorites:', error);
        showFavoritesSaveError(error);
    }
}

function showFavoritesSaveError(error) {
    // The heart simply not changing looked like an ignored tap. A limit
    // (429: too many new users from this network) says why and for how long.
    const body = error.status === 429 ? error.message : 'Zkontrolujte připojení a zkuste to znovu.';
    showToast({ title: 'Oblíbené se nepodařilo uložit.', body, icon: '⚠️' });
}

/**
 * Přidá oblíbené převzaté ze staré adresy (site-move-view.js). Bez hlášky:
 * když se uložení nepovede, zkusí se při příštím spuštění znovu.
 * @param {object[]} incoming - převzatý seznam
 * @param {(current: object[], incoming: object[]) => object[]} merge - sloučení bez dvojic
 * @returns {Promise<boolean>} true, když server seznam má (nebo nebylo co přidat)
 */
export async function importFavorites(incoming, merge) {
    const current = [...state.favoriteTimetables];
    const merged = merge(current, incoming);
    if (merged.length === current.length) return true;
    try {
        await sendFavorites(merged);
    } catch (error) {
        console.error('Failed to import favorites:', error);
        return false;
    }
    updateState('favoriteTimetables', merged);
    document.dispatchEvent(new CustomEvent('favoriteschanged'));
    return true;
}

/** Změny se projeví hned a ukládají se na pozadí (favorites-sync.js, B1). */
const sync = createFavoriteSync({
    send: sendFavorites,
    apply(list) {
        updateState('favoriteTimetables', list);
        document.dispatchEvent(new CustomEvent('favoriteschanged'));
    },
    onFail(error) {
        console.error('Failed to save favorites:', error);
        showFavoritesSaveError(error);
    },
});

/**
 * Přidá nebo odebere oblíbený rozvrh. Vrací nový seznam hned; uložení běží na
 * pozadí, při chybě se seznam vrátí na poslední uložený stav.
 */
export function toggleFavorite(type, id) {
    const current = [...state.favoriteTimetables];
    const existingIndex = current.findIndex(f => f.type === type && f.id === id);

    let updated;
    if (existingIndex >= 0) {
        updated = current.filter((_, i) => i !== existingIndex);
    } else {
        updated = [...current, { type, id }];
    }

    sync.set(updated, current);
    return updated;
}

/**
 * Můj rozvrh (Nastavení → Můj rozvrh): třída a skupiny uživatele, uložené jen v tomto zařízení.
 *  - Aplikace se při spuštění otevře na této třídě (main.js).
 *  - Přehled u této třídy ukazuje jen hodiny celé třídy a mých skupin (overview.js), takže místo
 *    „1. sk Praxe, 2. sk Programování“ je vidět jen moje hodina a počítají se jen moje změny.
 *  - Rozvrh dne ukazuje dál všechny skupiny; cizí jsou jen ztlumené (layout-renderers.js).
 * Čisté funkce (bez DOM) testuje test/client-my-timetable.test.js.
 */
import { standardizeGroupName } from './utils.js';

export const MY_TIMETABLE_KEY = 'myTimetable';
export const MY_TIMETABLE_EVENT = 'mytimetablechange';

/** Uložená hodnota → { id, groups } nebo null (nic, poškozená data). */
export function parseMyTimetable(raw) {
    if (!raw) return null;
    try {
        const v = typeof raw === 'string' ? JSON.parse(raw) : raw;
        if (!v || typeof v.id !== 'string' || !v.id) return null;
        const groups = [];
        for (const g of Array.isArray(v.groups) ? v.groups : []) {
            const name = typeof g === 'string' ? standardizeGroupName(g) : '';
            if (name && !groups.includes(name)) groups.push(name);
        }
        return { id: v.id, groups };
    } catch {
        return null;
    }
}

export function getMyTimetable() {
    try { return parseMyTimetable(localStorage.getItem(MY_TIMETABLE_KEY)); } catch { return null; }
}

/** Uloží (null = zrušit) a ohlásí změnu, aby se přehled a rozvrh překreslily. */
export function setMyTimetable(value) {
    const clean = parseMyTimetable(value);
    try {
        if (clean) localStorage.setItem(MY_TIMETABLE_KEY, JSON.stringify(clean));
        else localStorage.removeItem(MY_TIMETABLE_KEY);
    } catch { /* úložiště zablokované: platí jen do zavření */ }
    if (typeof document !== 'undefined') document.dispatchEvent(new CustomEvent(MY_TIMETABLE_EVENT, { detail: clean }));
    return clean;
}

/** Platí filtr skupin pro zobrazený rozvrh? Jen moje třída s aspoň jednou vybranou skupinou. */
export function myGroupsFor(my, type, id) {
    return my && type === 'Class' && id === my.id && my.groups.length ? my.groups : null;
}

/** Patří hodina mně? Hodina celé třídy vždy, hodina skupiny jen když je mezi mými. */
export function isMyLesson(lesson, groups) {
    if (!groups) return true;
    const g = standardizeGroupName((lesson && lesson.group) || '');
    return !g || groups.includes(g);
}

/** Hodiny celé třídy a mých skupin. Skupinu z jiného dělení (kde nemám vybráno nic) nechává: nevím, kam patřím. */
export function filterMyLessons(lessons, groups) {
    if (!groups) return lessons || [];
    const list = lessons || [];
    // dělení = hodiny ve stejném dni a hodině; skrývá se jen tam, kde je aspoň jedna moje skupina
    const mineIn = new Set();
    for (const l of list) {
        const g = standardizeGroupName(l.group || '');
        if (g && groups.includes(g)) mineIn.add(`${l.day}|${l.hour}`);
    }
    return list.filter(l => {
        const g = standardizeGroupName(l.group || '');
        if (!g || groups.includes(g)) return true;
        return !mineIn.has(`${l.day}|${l.hour}`);
    });
}

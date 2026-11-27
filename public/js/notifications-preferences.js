/**
 * Skupiny třídy pro detail rozvrhu v panelu Upozornění (notifications-modal.js).
 *
 * Výběr skupin jsou čipy (notifications-view.js groupsHtml), ne rozbalovací
 * seznam. Skupiny se čtou z cache serveru (/api/groups/:id), jinak z hodin
 * rozvrhu; výsledek si panel pamatuje po dobu načtení stránky.
 * Druhy změn, připomínka a týdny jsou v notifications-model.js.
 */
import { standardizeGroupName } from './utils.js';
import { fetchTimetable } from './api.js';
import { debug } from './debug.js';
import { aggregateGroups } from './notifications-model.js';

export { aggregateGroups };

const cache = new Map();
const settled = new Map();

/** Skupiny ze stažených hodin (když server skupiny v cache nemá). */
async function groupsFromLessons(classId) {
    const lessons = await fetchTimetable('Class', classId, 'Actual');
    const set = new Set();
    for (const lesson of lessons || []) {
        const std = lesson && lesson.group ? standardizeGroupName(lesson.group) : '';
        if (std) set.add(std);
    }
    return [...set].sort((a, b) => a.localeCompare(b, 'cs'));
}

/**
 * Skupiny třídy (podskupiny jako 1.sk, TVk1) a jejich seskupení podle čísla.
 * Vyučující a učebny skupiny nemají.
 * @param {'Class'|'Teacher'|'Room'} type
 * @param {string} id
 * @returns {Promise<{ state: 'ready'|'none'|'error', all: string[], aggregated: Record<string,string[]> }>}
 */
export function getAvailableGroups(type, id) {
    if (type !== 'Class') return Promise.resolve({ state: 'none', all: [], aggregated: {} });
    if (cache.has(id)) return cache.get(id);
    const load = (async () => {
        let groups = null;
        try {
            const response = await fetch(`/api/groups/${encodeURIComponent(id)}`);
            if (response.ok) {
                const data = await response.json();
                if (Array.isArray(data.groups) && data.groups.length) groups = data.groups;
            }
        } catch (error) {
            debug.warn('Groups from the server cache failed:', error);
        }
        try {
            if (!groups) groups = await groupsFromLessons(id);
        } catch (error) {
            debug.warn('Groups from the lessons failed:', error);
            cache.delete(id); // příště zkusit znovu
            return { state: 'error', all: [], aggregated: {} };
        }
        const aggregated = aggregateGroups(groups);
        const all = Object.values(aggregated).flat();
        return { state: all.length ? 'ready' : 'none', all, aggregated };
    })();
    cache.set(id, load);
    return load;
}

/** Už načtené skupiny (bez čekání), nebo null. */
export function knownGroups(type, id) {
    if (type !== 'Class') return null;
    return settled.get(id) || null;
}

/** Zapamatuje si načtené skupiny, aby je šlo použít synchronně (shrnutí na kartách). */
export async function loadGroups(type, id) {
    const result = await getAvailableGroups(type, id);
    if (type === 'Class' && result.state !== 'error') settled.set(id, result);
    return result;
}

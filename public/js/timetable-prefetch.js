/**
 * Předčtení rozvrhů (B4): ostatní týdenní typy vybraného rozvrhu se načtou do
 * session cache, když je prohlížeč v klidu, a rozvrh z hledání nebo z oblíbených
 * se načte, když na něj uživatel míří (PC: pointerover / focus, mobil: pointerdown).
 *
 * Pravidla: nejvýš jedno předčtení najednou, bez duplicit, fronta je omezená
 * (QUEUE_MAX), nic se nepředčítá offline ani při `navigator.connection.saveData`.
 * Předčtení nemění stav aplikace ani nehlásí chyby (fetchTimetable s quiet).
 */
import { fetchTimetable } from './api.js';
import { getMondayOfWeek } from './utils.js';

const QUEUE_MAX = 3;
const SCHEDULE_TYPES = ['actual', 'next', 'permanent'];

/** Datum pondělí aktuálního týdne ve tvaru, který čte i loadTimetable (YYYY-MM-DD). */
export function weekParam() {
    return getMondayOfWeek(0).toISOString().split('T')[0];
}

/** Smí se teď něco předčítat? Offline a úsporný režim ne. */
export function canPrefetchNow() {
    if (typeof navigator === 'undefined') return false;
    if (navigator.onLine === false) return false;
    if (navigator.connection && navigator.connection.saveData) return false;
    return true;
}

/**
 * Plánovač předčtení jako čistá část (testuje se bez prohlížeče).
 * @param {{ load: (item: { type: string, id: string, scheduleType: string }) => Promise<unknown>,
 *           canPrefetch?: () => boolean }} deps
 * @returns {{ plan: (items: object[]) => number, pending: () => number }}
 */
export function createPrefetchPlanner({ load, canPrefetch = canPrefetchNow }) {
    const queue = [];
    const seen = new Set();   // klíče už naplánované (bez duplicit)
    let running = false;      // nejvýš jedno předčtení najednou

    function pump() {
        if (running || queue.length === 0) return;
        running = true;
        const item = queue.shift();
        let job;
        try {
            job = Promise.resolve(load(item));
        } catch (error) {
            job = Promise.reject(error);
        }
        // Tiché selhání: předčtení je jen zlepšení, chybu nikdo neukazuje
        job.catch(() => {}).finally(() => {
            running = false;
            pump();
        });
    }

    return {
        /**
         * Naplánuje položky (přednost mají ty první). Vrací počet nově zařazených.
         * @param {Array<{ type: string, id: string, scheduleType: string }>} items
         */
        plan(items) {
            if (!canPrefetch()) return 0;
            let added = 0;
            for (const item of items) {
                const key = `${item.type}|${item.id}|${item.scheduleType}`;
                if (seen.has(key)) continue;
                if (queue.length >= QUEUE_MAX) break;
                seen.add(key);
                queue.push(item);
                added++;
            }
            pump();
            return added;
        },
        /** Kolik předčtení čeká nebo běží. */
        pending() {
            return queue.length + (running ? 1 : 0);
        },
    };
}

const planner = createPrefetchPlanner({
    load: ({ type, id, scheduleType }) => fetchTimetable(type, id, scheduleType, weekParam(), { quiet: true }).catch(() => {}),
});

/** Ostatní týdenní typy téhož rozvrhu (bez právě zobrazeného). */
export function siblingWeeks(type, id, currentSchedule) {
    return SCHEDULE_TYPES
        .filter((scheduleType) => scheduleType !== currentSchedule)
        .map((scheduleType) => ({ type, id, scheduleType }));
}

/** Po vykreslení: ostatní týdny rozvrhu, až bude prohlížeč v klidu (B4). */
export function prefetchSiblingWeeksWhenIdle(type, id, currentSchedule) {
    const run = () => planner.plan(siblingWeeks(type, id, currentSchedule));
    if (typeof requestIdleCallback === 'function') requestIdleCallback(run, { timeout: 2000 });
    else setTimeout(run, 300);
}

/** Rozvrh, na který uživatel míří (hledání, oblíbené), v aktuálním týdenním typu. */
export function prefetchTimetableSoon(type, id, scheduleType) {
    planner.plan([{ type, id, scheduleType }]);
}

/**
 * Předčtení rozvrhů (B4, public/js/timetable-prefetch.js): plánovač bez duplicit,
 * nejvýš jedno předčtení najednou, omezená fronta, tiché selhání, a žádné
 * předčítání offline ani při úsporném režimu (navigator.connection.saveData).
 */
const test = require('node:test');
const assert = require('node:assert/strict');

console.log = () => {};
console.warn = () => {};
console.error = () => {};

const store = new Map();
globalThis.localStorage = {
    getItem: (k) => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: (k) => store.delete(k),
};
globalThis.window = globalThis;
Object.defineProperty(globalThis.navigator, 'onLine', { configurable: true, get: () => true });

const deferred = () => {
    let resolve;
    let reject;
    const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
};
const tick = () => new Promise((r) => setImmediate(r));
const item = (id, scheduleType = 'actual') => ({ type: 'Class', id, scheduleType });

test('duplicity: stejný rozvrh se předčte jen jednou', async () => {
    const { createPrefetchPlanner } = await import('../public/js/timetable-prefetch.js');
    const loaded = [];
    const planner = createPrefetchPlanner({ load: async (it) => { loaded.push(it.id); }, canPrefetch: () => true });
    assert.equal(planner.plan([item('A')]), 1);
    assert.equal(planner.plan([item('A')]), 0, 'podruhé nic');
    await tick();
    assert.equal(planner.plan([item('A')]), 0, 'ani po dokončení');
    assert.deepEqual(loaded, ['A']);
});

test('nejvýš jedno předčtení najednou, další čeká na dokončení prvního', async () => {
    const { createPrefetchPlanner } = await import('../public/js/timetable-prefetch.js');
    const jobs = [];
    let inFlight = 0;
    let maxInFlight = 0;
    const planner = createPrefetchPlanner({
        load: (it) => {
            inFlight++;
            maxInFlight = Math.max(maxInFlight, inFlight);
            const d = deferred();
            jobs.push({ id: it.id, d });
            return d.promise.finally(() => { inFlight--; });
        },
        canPrefetch: () => true,
    });
    planner.plan([item('A'), item('B')]);
    await tick();
    assert.equal(jobs.length, 1, 'B čeká');
    jobs[0].d.resolve();
    await tick();
    assert.equal(jobs.length, 2);
    assert.equal(jobs[1].id, 'B');
    jobs[1].d.resolve();
    await tick();
    assert.equal(maxInFlight, 1);
    assert.equal(planner.pending(), 0);
});

test('omezená fronta: nejvýš tři zařazené (včetně běžícího)', async () => {
    const { createPrefetchPlanner } = await import('../public/js/timetable-prefetch.js');
    const planner = createPrefetchPlanner({ load: () => new Promise(() => {}), canPrefetch: () => true });
    const added = planner.plan(['A', 'B', 'C', 'D', 'E'].map((id) => item(id)));
    assert.equal(added, 3, 'E a další se zahodí, dají se naplánovat později');
    assert.equal(planner.pending(), 3);
});

test('tiché selhání: chyba předčtení nic nehlásí a fronta jede dál', async () => {
    const { createPrefetchPlanner } = await import('../public/js/timetable-prefetch.js');
    const loaded = [];
    const planner = createPrefetchPlanner({
        load: async (it) => { loaded.push(it.id); if (it.id === 'A') throw new Error('síť'); },
        canPrefetch: () => true,
    });
    planner.plan([item('A'), item('B')]);
    await tick();
    assert.deepEqual(loaded, ['A', 'B']);
    assert.equal(planner.pending(), 0);
});

test('úsporný režim a offline: nic se nepředčte', async () => {
    const { createPrefetchPlanner, canPrefetchNow } = await import('../public/js/timetable-prefetch.js');
    const loaded = [];
    const planner = createPrefetchPlanner({ load: async (it) => { loaded.push(it.id); }, canPrefetch: () => false });
    assert.equal(planner.plan([item('A')]), 0);
    await tick();
    assert.deepEqual(loaded, []);

    // Výchozí kontrola: online a bez saveData ano, offline a úsporný režim ne
    Object.defineProperty(globalThis.navigator, 'connection', { configurable: true, value: { saveData: false } });
    assert.equal(canPrefetchNow(), true);
    Object.defineProperty(globalThis.navigator, 'connection', { configurable: true, value: { saveData: true } });
    assert.equal(canPrefetchNow(), false, 'saveData');
    Object.defineProperty(globalThis.navigator, 'connection', { configurable: true, value: undefined });
    Object.defineProperty(globalThis.navigator, 'onLine', { configurable: true, get: () => false });
    assert.equal(canPrefetchNow(), false, 'offline');
    Object.defineProperty(globalThis.navigator, 'onLine', { configurable: true, get: () => true });
});

test('sourozenecké týdny: ostatní typy bez právě zobrazeného', async () => {
    const { siblingWeeks } = await import('../public/js/timetable-prefetch.js');
    assert.deepEqual(siblingWeeks('Class', 'A', 'actual'), [
        { type: 'Class', id: 'A', scheduleType: 'next' },
        { type: 'Class', id: 'A', scheduleType: 'permanent' },
    ]);
});

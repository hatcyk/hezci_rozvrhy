/**
 * Oblíbené na pozadí (B1, public/js/favorites-sync.js): změna se projeví hned,
 * odeslání jsou za sebou (nejvýš jedno), posílá se vždy nejnovější seznam a při
 * chybě se stav vrátí na poslední potvrzený serverem. Odeslání je atrapa.
 */
const test = require('node:test');
const assert = require('node:assert/strict');

const deferred = () => {
    let resolve;
    let reject;
    const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
};
const tick = () => new Promise((r) => setImmediate(r));

test('změna se projeví hned, dřív než odpoví server', async () => {
    const { createFavoriteSync } = await import('../public/js/favorites-sync.js');
    const applied = [];
    const reply = deferred();
    const sync = createFavoriteSync({
        send: () => reply.promise,
        apply: (list) => applied.push(list),
        onFail: () => assert.fail('nemělo selhat'),
    });
    const A = [{ type: 'Class', id: 'A' }];
    sync.set(A, []);
    assert.deepEqual(applied, [A], 'stav je změněn synchronně');
    assert.equal(sync.idle(), false, 'odesílá se');
    reply.resolve();
    await tick();
    assert.equal(sync.idle(), true);
});

test('rychlé ťukání: nejvýš jedno odeslání najednou a posílá se poslední seznam', async () => {
    const { createFavoriteSync } = await import('../public/js/favorites-sync.js');
    const sent = [];
    const replies = [];
    let inFlight = 0;
    let maxInFlight = 0;
    const sync = createFavoriteSync({
        send: (list) => {
            sent.push(list);
            inFlight++;
            maxInFlight = Math.max(maxInFlight, inFlight);
            const d = deferred();
            replies.push(d);
            return d.promise.finally(() => { inFlight--; });
        },
        apply: () => {},
        onFail: () => assert.fail('nemělo selhat'),
    });
    const base = [];
    const A = [{ type: 'Class', id: 'A' }];
    const B = [{ type: 'Class', id: 'A' }, { type: 'Room', id: 'R' }];
    const C = [];
    sync.set(A, base);   // odešle se hned
    sync.set(B, A);      // čeká na odeslání
    sync.set(C, B);      // přepíše čekající B
    await tick();
    assert.equal(sent.length, 1, 'druhé odeslání čeká na první');
    replies[0].resolve();
    await tick();
    assert.equal(sent.length, 2);
    assert.deepEqual(sent[1], C, 'posílá se nejnovější seznam, ne mezistav');
    replies[1].resolve();
    await tick();
    assert.equal(maxInFlight, 1);
    assert.equal(sync.idle(), true);
});

test('chyba serveru vrátí stav na poslední potvrzený seznam a ohlásí ji jednou', async () => {
    const { createFavoriteSync } = await import('../public/js/favorites-sync.js');
    const applied = [];
    const failures = [];
    const sent = [];
    const sync = createFavoriteSync({
        send: (list) => { sent.push(list); return Promise.reject(new Error('síť')); },
        apply: (list) => applied.push(list),
        onFail: (e) => failures.push(e.message),
    });
    const base = [{ type: 'Class', id: 'A' }];
    const changed = [];
    sync.set(changed, base);
    await tick();
    assert.equal(sent.length, 1);
    assert.deepEqual(applied.at(-1), base, 'návrat na seznam ze serveru');
    assert.deepEqual(failures, ['síť']);
    assert.equal(sync.idle(), true);
});

test('chyba u probíhajícího odeslání zahodí čekající změnu (nic se neodešle navíc)', async () => {
    const { createFavoriteSync } = await import('../public/js/favorites-sync.js');
    const applied = [];
    const sent = [];
    const first = deferred();
    const sync = createFavoriteSync({
        send: (list) => { sent.push(list); return sent.length === 1 ? first.promise : Promise.resolve(); },
        apply: (list) => applied.push(list),
        onFail: () => {},
    });
    const base = [];
    const A = [{ type: 'Class', id: 'A' }];
    const B = [{ type: 'Class', id: 'B' }];
    sync.set(A, base);
    sync.set(B, A);
    first.reject(new Error('odmítnuto'));
    await tick();
    assert.equal(sent.length, 1, 'čekající B se po chybě neodešle');
    assert.deepEqual(applied.at(-1), base);
    assert.equal(sync.idle(), true);
});

test('po úspěchu je novým návratným bodem potvrzený seznam', async () => {
    const { createFavoriteSync } = await import('../public/js/favorites-sync.js');
    const applied = [];
    const A = [{ type: 'Class', id: 'A' }];
    const B = [];
    const sync = createFavoriteSync({
        send: (list) => (list === B ? Promise.reject(new Error('x')) : Promise.resolve()),
        apply: (list) => applied.push(list),
        onFail: () => {},
    });
    sync.set(A, []);   // uloží se
    await tick();
    sync.set(B, A);    // selže: návrat na A (potvrzený), ne na []
    await tick();
    assert.deepEqual(applied.at(-1), A);
});

test('načtení ze serveru se zastaralé: změna během dotazu (i už odeslaná) verzi posune', async () => {
    const { createFavoriteSync } = await import('../public/js/favorites-sync.js');
    const reply = deferred();
    const sync = createFavoriteSync({
        send: () => reply.promise,
        apply: () => {},
        onFail: () => assert.fail('nemělo selhat'),
    });
    const before = sync.version();
    assert.equal(sync.version(), before, 'bez změny se verze nemění');
    sync.set([{ type: 'Class', id: 'A' }], []);
    assert.notEqual(sync.version(), before, 'změna verzi posune');
    reply.resolve();
    await tick();
    assert.equal(sync.idle(), true, 'fronta je prázdná, ale verze je jiná – starý dotaz se nesmí použít');
    const afterSet = sync.version();
    sync.set([], [{ type: 'Class', id: 'A' }]);
    assert.equal(sync.version(), afterSet + 1, 'každé set() verzi zvýší');
});

test('visící odeslání má časový limit: po něm se stav vrátí na potvrzený seznam a chyba se ohlásí', async () => {
    const { createFavoriteSync } = await import('../public/js/favorites-sync.js');
    const applied = [];
    const errors = [];
    const sync = createFavoriteSync({
        send: () => new Promise(() => {}), // POST nikdy neodpoví
        apply: (list) => applied.push(list),
        onFail: (error) => errors.push(error),
        sendLimit: 20,
    });
    const confirmed = [{ type: 'Class', id: 'K' }];
    const changed = [{ type: 'Class', id: 'A' }];
    sync.set(changed, confirmed);
    assert.deepEqual(applied, [changed], 'změna se projeví hned');
    await new Promise((r) => setTimeout(r, 60));
    assert.equal(sync.idle(), true, 'visící požadavek už nedrží frontu');
    assert.equal(errors.length, 1, 'chyba se ohlásí jednou');
    assert.equal(errors[0].code, 'timeout');
    assert.deepEqual(applied.at(-1), confirmed, 'stav se vrátí na poslední potvrzený seznam');
});

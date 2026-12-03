// Built-in scheduler (RUN_SCHEDULER=1): next-run times follow
// deploy/hestia/crontab.hestia in Europe/Prague. Pure functions only; nothing
// here spawns a process or touches the network.
require('./helpers/no-network');
const test = require('node:test');
const assert = require('node:assert/strict');
const { nextRun } = require('../backend/scheduler');

const at = (iso) => new Date(iso);

test('nextRun: 17:59 pražského času → 18:07 (pauza mezi 15minutovým a hodinovým rozvrhem)', () => {
    // Čtvrtek 3. 12. 2026, 17:59 CET = 16:59 UTC
    assert.equal(nextRun(at('2026-12-03T16:59:00Z')).toISOString(), '2026-12-03T17:07:00.000Z');
});

test('nextRun: školní den každých 15 minut mezi 6:00 a 17:59', () => {
    // 6:00 CET = 5:00 UTC; po 6:00 přijde 6:15, před 6:00 se běží 6:00
    assert.equal(nextRun(at('2026-12-03T04:50:00Z')).toISOString(), '2026-12-03T05:00:00.000Z');
    assert.equal(nextRun(at('2026-12-03T05:00:00Z')).toISOString(), '2026-12-03T05:15:00.000Z');
    assert.equal(nextRun(at('2026-12-03T15:45:00Z')).toISOString(), '2026-12-03T16:00:00.000Z');
});

test('nextRun: začátek sekundy se zaokrouhlí na další minutu', () => {
    assert.equal(nextRun(at('2026-12-03T05:00:30Z')).toISOString(), '2026-12-03T05:15:00.000Z');
});

test('nextRun: v noci a ráno ve školní den jen v :07 každou hodinu', () => {
    // 5:07 CET → 6:00 (první běh 15minutového rozvrhu)
    assert.equal(nextRun(at('2026-12-03T04:07:00Z')).toISOString(), '2026-12-03T05:00:00.000Z');
    // 23:07 CET → 0:07 CET následujícího dne
    assert.equal(nextRun(at('2026-12-03T22:07:00Z')).toISOString(), '2026-12-03T23:07:00.000Z');
});

test('nextRun: pátek večer → sobota v :07 (víkend běží každou hodinu)', () => {
    // Pátek 4. 12. 2026, 23:30 CET = 22:30 UTC → sobota 0:07 CET = 4. 12. 23:07 UTC
    assert.equal(nextRun(at('2026-12-04T22:30:00Z')).toISOString(), '2026-12-04T23:07:00.000Z');
});

test('nextRun: o víkendu každou hodinu v :07', () => {
    // Sobota 5. 12. 2026, 10:07 CET = 9:07 UTC → 11:07 CET = 10:07 UTC
    assert.equal(nextRun(at('2026-12-05T09:07:00Z')).toISOString(), '2026-12-05T10:07:00.000Z');
    // V sobotu 6:00 neběží nic (víkend má jen :07)
    assert.equal(nextRun(at('2026-12-05T05:00:00Z')).toISOString(), '2026-12-05T05:07:00.000Z');
});

test('nextRun: přechod na letní čas (28. 3. 2027, 2:00 → 3:00 CEST)', () => {
    // 1:59 CET = 0:59 UTC; 2:07 neexistuje, další běh je 3:07 CEST = 1:07 UTC
    assert.equal(nextRun(at('2027-03-28T00:59:00Z')).toISOString(), '2027-03-28T01:07:00.000Z');
});

test('nextRun: přechod na zimní čas (31. 10. 2027, 3:00 → 2:00 CET) běží opakovanou hodinu jen jednou', () => {
    // 2:00 CEST = 0:00 UTC; 2:07 CEST je první výskyt
    assert.equal(nextRun(at('2027-10-31T00:00:00Z')).toISOString(), '2027-10-31T00:07:00.000Z');
    // Po něm už 2:07 CET (1:07 UTC) neběží, další je 3:07 CET = 2:07 UTC
    assert.equal(nextRun(at('2027-10-31T00:07:00Z')).toISOString(), '2027-10-31T02:07:00.000Z');
    assert.equal(nextRun(at('2027-10-31T00:30:00Z')).toISOString(), '2027-10-31T02:07:00.000Z');
});

test('nextRun: výsledek je vždy přísně později než vstup', () => {
    const d = at('2026-12-03T16:07:00Z');
    const next = nextRun(d);
    assert.ok(next.getTime() > d.getTime());
});

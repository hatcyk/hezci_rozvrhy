/**
 * Model of the Upozornění panel (public/js/notifications-model.js): one card
 * per watched timetable over the stored watchedTimetables array, whose shape
 * (and the API) stays as it is. Pure functions, no DOM, no network.
 *
 * Covers the plan in mock-upozorneni/NAVRH.md: cards from Actual + Next, one
 * switch writes both weeks, the reminder is one switch for the three stored
 * keys and only one timetable has it, groups (all = []), the next week, add
 * twice, remove, the conversion table of stored data and the summary words.
 */
const test = require('node:test');
const assert = require('node:assert/strict');

const M = () => import('../public/js/notifications-model.js');

const DEFAULT_CHANGES = { lesson_removed: true, substitution: true, room_change: true, lesson_added: false, subject_change: false };
const NO_REMINDERS = { next_lesson_room: false, next_lesson_teacher: false, next_lesson_subject: false };
const entry = (scheduleType, extra = {}) => ({
    type: 'Class', id: 'C2A', name: '2.A', scheduleType, groupFilters: [],
    notificationTypes: { changes: { ...DEFAULT_CHANGES }, reminders: { ...NO_REMINDERS } },
    ...extra,
});
const teacher = (scheduleType, extra = {}) => entry(scheduleType, { type: 'Teacher', id: 'T1', name: 'Mgr. Jana Ukázková', ...extra });
const of = (list, key, scheduleType) => list.find(e => `${e.type}:${e.id}` === key && e.scheduleType === scheduleType);

test('karty: jedna na rozvrh, i když jsou uložené dva týdny (Actual a Next)', async () => {
    const { cardsFrom } = await M();
    const cards = cardsFrom([entry('Actual'), entry('Next'), teacher('Actual'), teacher('Next')]);
    assert.equal(cards.length, 2);
    assert.deepEqual(cards.map(c => c.key), ['Class:C2A', 'Teacher:T1']);
    const [c] = cards;
    assert.equal(c.entries.length, 2);
    assert.deepEqual(c.changes, DEFAULT_CHANGES);
    assert.equal(c.reminder, false);
    assert.equal(c.nextWeek, true);
    assert.equal(c.mixed, false);
    assert.deepEqual(c.groups, []);
});

test('přepínač druhu změny zapíše oba týdny (dřív dvě karty a dva zápisy)', async () => {
    const { setChange, cardsFrom } = await M();
    const before = [entry('Actual'), entry('Next'), teacher('Actual'), teacher('Next')];
    const after = setChange(before, 'Class:C2A', 'room_change', false);
    assert.equal(of(after, 'Class:C2A', 'Actual').notificationTypes.changes.room_change, false);
    assert.equal(of(after, 'Class:C2A', 'Next').notificationTypes.changes.room_change, false);
    // ostatní druhy i jiné rozvrhy zůstanou
    assert.equal(of(after, 'Class:C2A', 'Next').notificationTypes.changes.lesson_removed, true);
    assert.equal(of(after, 'Teacher:T1', 'Actual').notificationTypes.changes.room_change, true);
    assert.equal(cardsFrom(after)[0].changes.room_change, false);
    // nic se nemění na místě: stav aplikace se porovnává podle identity
    assert.equal(before[0].notificationTypes.changes.room_change, true);
    assert.equal(after[2], before[2], 'untouched timetable keeps its objects');
});

test('připomínka: jeden přepínač zapíše všechny tři klíče, jen do tohoto týdne', async () => {
    const { setReminder, cardsFrom } = await M();
    const after = setReminder([entry('Actual'), entry('Next')], 'Class:C2A', true);
    assert.deepEqual(of(after, 'Class:C2A', 'Actual').notificationTypes.reminders,
        { next_lesson_room: true, next_lesson_teacher: true, next_lesson_subject: true });
    assert.deepEqual(of(after, 'Class:C2A', 'Next').notificationTypes.reminders, NO_REMINDERS);
    assert.equal(cardsFrom(after)[0].reminder, true);
    const off = setReminder(after, 'Class:C2A', false);
    assert.deepEqual(of(off, 'Class:C2A', 'Actual').notificationTypes.reminders, NO_REMINDERS);
    assert.equal(cardsFrom(off)[0].reminder, false);
});

test('připomínka chodí vždy jen jedna: zapnutí u jednoho rozvrhu ji u ostatních vypne', async () => {
    const { setReminder, cardsFrom } = await M();
    let list = [entry('Actual'), entry('Next'), teacher('Actual'), teacher('Next')];
    list = setReminder(list, 'Teacher:T1', true);
    list = setReminder(list, 'Class:C2A', true);
    const cards = cardsFrom(list);
    assert.deepEqual(cards.map(c => [c.key, c.reminder]), [['Class:C2A', true], ['Teacher:T1', false]]);
    // vypnutí nechá ostatní rozvrhy být
    const off = setReminder(list, 'Class:C2A', false);
    assert.deepEqual(cardsFrom(off).map(c => c.reminder), [false, false]);
});

test('skupiny: všechny vybrané se uloží jako [] (pak projdou i nově přidané)', async () => {
    const { setGroups, cardsFrom } = await M();
    const all = ['1.sk', '2.sk', 'TVk1', 'TVk2'];
    const only1 = setGroups([entry('Actual'), entry('Next')], 'Class:C2A', ['1.sk', 'TVk1'], all);
    assert.deepEqual(of(only1, 'Class:C2A', 'Actual').groupFilters, ['1.sk', 'TVk1']);
    assert.deepEqual(of(only1, 'Class:C2A', 'Next').groupFilters, ['1.sk', 'TVk1']);
    assert.deepEqual(cardsFrom(only1)[0].groups, ['1.sk', 'TVk1']);
    const back = setGroups(only1, 'Class:C2A', all, all);
    assert.deepEqual(of(back, 'Class:C2A', 'Actual').groupFilters, []);
});

test('skupiny: přepnutí čipu, poslední vybraný nejde odebrat', async () => {
    const { toggleGroup, aggregateGroups, selectedGroups } = await M();
    const agg = aggregateGroups(['1.sk', 'TVk1', '2.sk', 'TVk2', 'TVDi']);
    assert.deepEqual(agg, { '1.': ['1.sk', 'TVk1'], '2.': ['2.sk', 'TVk2'], TVDi: ['TVDi'] });
    assert.deepEqual(selectedGroups([], agg), ['1.', '2.', 'TVDi'], '[] = all groups');
    let r = toggleGroup([], agg, '2.');
    assert.deepEqual(r, { groups: ['1.sk', 'TVk1', 'TVDi'], refused: false });
    r = toggleGroup(r.groups, agg, 'TVDi');
    assert.deepEqual(r.groups, ['1.sk', 'TVk1']);
    assert.deepEqual(toggleGroup(['1.sk', 'TVk1'], agg, '1.'), { groups: ['1.sk', 'TVk1'], refused: true });
    // zpět na všechny → []
    r = toggleGroup(['1.sk', 'TVk1', 'TVDi'], agg, '2.');
    assert.deepEqual(r.groups, []);
});

test('příští týden: vypnout odebere Next, zapnout ho doplní podle tohoto týdne bez připomínek', async () => {
    const { setNextWeek, setReminder, setChange, cardsFrom } = await M();
    let list = setReminder([entry('Actual'), entry('Next')], 'Class:C2A', true);
    list = setNextWeek(list, 'Class:C2A', false);
    assert.deepEqual(list.map(e => e.scheduleType), ['Actual']);
    assert.equal(cardsFrom(list)[0].nextWeek, false);
    list = setChange(list, 'Class:C2A', 'lesson_added', true);
    list = setNextWeek(list, 'Class:C2A', true);
    assert.deepEqual(list.map(e => e.scheduleType), ['Actual', 'Next']);
    const next = of(list, 'Class:C2A', 'Next');
    assert.equal(next.notificationTypes.changes.lesson_added, true, 'copied from this week');
    assert.deepEqual(next.notificationTypes.reminders, NO_REMINDERS);
    // dvakrát zapnout nic nezdvojí
    assert.equal(setNextWeek(list, 'Class:C2A', true).length, 2);
});

test('přidat dvakrát nic nezdvojí; nový rozvrh = oba týdny s výchozími druhy', async () => {
    const { addCard, getDefaultPreferences } = await M();
    const item = { type: 'Teacher', id: 'T1', name: 'Mgr. Jana Ukázková' };
    const once = addCard([], item);
    assert.deepEqual(once.map(e => e.scheduleType), ['Actual', 'Next']);
    assert.deepEqual(once[0], { type: 'Teacher', id: 'T1', name: 'Mgr. Jana Ukázková', scheduleType: 'Actual', groupFilters: [], notificationTypes: getDefaultPreferences() });
    assert.equal(addCard(once, item), once);
    assert.deepEqual(getDefaultPreferences(), { changes: DEFAULT_CHANGES, reminders: NO_REMINDERS });
});

test('odebrat smaže všechny týdny jen toho rozvrhu', async () => {
    const { removeCard } = await M();
    const list = removeCard([entry('Actual'), teacher('Actual'), entry('Next'), entry('Permanent')], 'Class:C2A');
    assert.deepEqual(list.map(e => `${e.id}/${e.scheduleType}`), ['T1/Actual']);
});

// ── převod uložených dat (NAVRH.md, „Převod uložených předvoleb“) ──────────

test('převod: groupFilters [] = všechny skupiny, beze změny', async () => {
    const { cardsFrom, setChange, aggregateGroups, selectedGroups } = await M();
    const [card] = cardsFrom([entry('Actual'), entry('Next')]);
    assert.deepEqual(selectedGroups(card.groups, aggregateGroups(['1.sk', '2.sk'])), ['1.', '2.']);
    const after = setChange([entry('Actual'), entry('Next')], 'Class:C2A', 'substitution', false, { allGroups: ['1.sk', '2.sk'] });
    assert.deepEqual(after.map(e => e.groupFilters), [[], []]);
});

test('převod: všechny skupiny vyjmenované (staré UI) se při první změně karty uloží jako []', async () => {
    const { setChange, cardsFrom, aggregateGroups, selectedGroups } = await M();
    const all = ['1.sk', '2.sk'];
    const stored = [entry('Actual', { groupFilters: all }), entry('Next', { groupFilters: all })];
    assert.deepEqual(selectedGroups(cardsFrom(stored)[0].groups, aggregateGroups(all)), ['1.', '2.']);
    const after = setChange(stored, 'Class:C2A', 'substitution', false, { allGroups: all });
    assert.deepEqual(after.map(e => e.groupFilters), [[], []]);
    // bez známých skupin (načtení selhalo) se nic nehádá
    const unknown = setChange(stored, 'Class:C2A', 'substitution', false);
    assert.deepEqual(unknown.map(e => e.groupFilters), [all, all]);
});

test('převod: „all“ a „celá“ ve skupinách se ukážou jako všechny a při změně zmizí', async () => {
    const { cardsFrom, setChange } = await M();
    const stored = [entry('Actual', { groupFilters: ['all'] }), entry('Next', { groupFilters: ['celá', '1.sk'] })];
    const cards = cardsFrom(stored);
    assert.deepEqual(cards[0].groups, [], 'Actual decides; "all" means every group');
    const after = setChange(stored, 'Class:C2A', 'substitution', false);
    assert.deepEqual(after.map(e => e.groupFilters), [[], []]);
});

test('převod: tento a příští týden nastavené různě → karta podle tohoto týdne, poznámka, změna je sjednotí', async () => {
    const { cardsFrom, setChange } = await M();
    const stored = [
        entry('Actual'),
        entry('Next', { notificationTypes: { changes: { ...DEFAULT_CHANGES, room_change: false, lesson_added: true }, reminders: NO_REMINDERS } }),
    ];
    const [card] = cardsFrom(stored);
    assert.equal(card.mixed, true);
    assert.equal(card.changes.room_change, true, 'Actual decides');
    const after = setChange(stored, 'Class:C2A', 'substitution', false);
    assert.deepEqual(after[0].notificationTypes.changes, after[1].notificationTypes.changes);
    assert.equal(after[1].notificationTypes.changes.lesson_added, false);
    assert.equal(cardsFrom(after)[0].mixed, false);
});

test('převod: jen Actual bez Next → „jen tento týden“, nic se nezapisuje', async () => {
    const { cardsFrom, summary } = await M();
    const [card] = cardsFrom([entry('Actual')]);
    assert.equal(card.nextWeek, false);
    assert.match(summary(card), /jen tento týden$/);
});

test('převod: záznam Permanent patří ke kartě, druhy změn do něj, připomínky ne', async () => {
    const { cardsFrom, setChange, setReminder } = await M();
    let list = [entry('Actual'), entry('Permanent')];
    assert.equal(cardsFrom(list).length, 1);
    list = setChange(list, 'Class:C2A', 'lesson_added', true);
    assert.equal(of(list, 'Class:C2A', 'Permanent').notificationTypes.changes.lesson_added, true);
    list = setReminder(list, 'Class:C2A', true);
    assert.deepEqual(of(list, 'Class:C2A', 'Permanent').notificationTypes.reminders, NO_REMINDERS);
});

test('převod: kterýkoli ze tří klíčů připomínky = připomínka zapnutá; zápis pak všechny tři stejně', async () => {
    const { cardsFrom, setChange } = await M();
    const stored = [entry('Actual', { notificationTypes: { changes: DEFAULT_CHANGES, reminders: { ...NO_REMINDERS, next_lesson_teacher: true } } }), entry('Next')];
    assert.equal(cardsFrom(stored)[0].reminder, true);
    const after = setChange(stored, 'Class:C2A', 'substitution', false);
    assert.deepEqual(of(after, 'Class:C2A', 'Actual').notificationTypes.reminders,
        { next_lesson_room: true, next_lesson_teacher: true, next_lesson_subject: true });
});

test('převod: připomínky u více rozvrhů zůstanou, dokud se jedna nezapne znovu', async () => {
    const { cardsFrom, setChange, setReminder } = await M();
    const on = { changes: DEFAULT_CHANGES, reminders: { next_lesson_room: true, next_lesson_teacher: true, next_lesson_subject: true } };
    let list = [entry('Actual', { notificationTypes: on }), teacher('Actual', { notificationTypes: on })];
    assert.deepEqual(cardsFrom(list).map(c => c.reminder), [true, true]);
    list = setChange(list, 'Class:C2A', 'substitution', false);
    assert.deepEqual(cardsFrom(list).map(c => c.reminder), [true, true], 'an unrelated change keeps both');
    list = setReminder(list, 'Teacher:T1', true);
    assert.deepEqual(cardsFrom(list).map(c => c.reminder), [false, true]);
});

test('převod: záznam Room (starší data) je karta s ikonou dveří', async () => {
    const { cardsFrom, timetableLabel, KIND } = await M();
    const [card] = cardsFrom([entry('Actual', { type: 'Room', id: 'R15', name: 'U15' })]);
    assert.equal(card.key, 'Room:R15');
    assert.equal(timetableLabel(card), 'Učebna U15');
    assert.equal(KIND.Room.icon, 'door-open');
});

test('převod: neznámé klíče v notificationTypes přežijí každou změnu', async () => {
    const { setChange, setReminder, setNextWeek, setGroups } = await M();
    const stored = [entry('Actual', { notificationTypes: { changes: { ...DEFAULT_CHANGES, future_kind: true }, reminders: NO_REMINDERS, systemStatus: true }, extraField: 1 })];
    let list = setChange(stored, 'Class:C2A', 'substitution', false);
    list = setReminder(list, 'Class:C2A', true);
    list = setGroups(list, 'Class:C2A', ['1.sk'], ['1.sk', '2.sk']);
    list = setNextWeek(list, 'Class:C2A', true);
    for (const e of list) {
        assert.equal(e.notificationTypes.changes.future_kind, true, e.scheduleType);
        assert.equal(e.notificationTypes.systemStatus, true, e.scheduleType);
    }
    assert.equal(list[0].extraField, 1);
});

test('převod: záznam bez notificationTypes dostane výchozí druhy až při změně', async () => {
    const { cardsFrom, setChange } = await M();
    const stored = [{ type: 'Class', id: 'C2A', name: '2.A', scheduleType: 'Actual', groupFilters: [] }];
    assert.deepEqual(cardsFrom(stored)[0].changes, DEFAULT_CHANGES);
    const after = setChange(stored, 'Class:C2A', 'lesson_added', true);
    assert.deepEqual(after[0].notificationTypes.changes, { ...DEFAULT_CHANGES, lesson_added: true });
    assert.deepEqual(after[0].notificationTypes.reminders, NO_REMINDERS);
});

// ── shrnutí slovy ─────────────────────────────────────────────────────────

test('shrnutí na kartě: slova jako v rozvrhu', async () => {
    const { cardsFrom, summary, setReminder, setGroups, setNextWeek, setChange, CHANGE_TYPES } = await M();
    const base = [entry('Actual'), entry('Next')];
    assert.equal(summary(cardsFrom(base)[0]), 'Odpadá, suplování, jiná učebna');
    let list = setReminder(base, 'Class:C2A', true);
    assert.equal(summary(cardsFrom(list)[0]), 'Odpadá, suplování, jiná učebna · připomínka před hodinou');
    list = setGroups(list, 'Class:C2A', ['1.sk', 'TVk1'], ['1.sk', '2.sk', 'TVk1', 'TVk2']);
    list = setNextWeek(list, 'Class:C2A', false);
    list = setChange(list, 'Class:C2A', 'lesson_added', true);
    assert.equal(summary(cardsFrom(list)[0]), 'Odpadá, suplování, jiná učebna, přidaná hodina · připomínka před hodinou · jen 1. skupina · jen tento týden');
    let all = base;
    for (const t of CHANGE_TYPES) all = setChange(all, 'Class:C2A', t.key, true);
    assert.equal(summary(cardsFrom(all)[0]), 'Všechny změny');
    let none = base;
    for (const t of CHANGE_TYPES) none = setChange(none, 'Class:C2A', t.key, false);
    assert.equal(summary(cardsFrom(none)[0]), 'Žádné změny');
});

test('shrnutí skupin: víc skupin, skupina bez čísla; všechny vyjmenované se nehlásí, když je známe', async () => {
    const { cardsFrom, summary, aggregateGroups } = await M();
    const two = cardsFrom([entry('Actual', { groupFilters: ['1.sk', '2.sk', 'TVDi'] })])[0];
    assert.match(summary(two), / · jen 1\. a 2\. skupina, TVDi · /);
    const agg = aggregateGroups(['1.sk', '2.sk', 'TVDi']);
    assert.doesNotMatch(summary(two, { aggregated: agg }), /skupin/);
    // vyučující skupiny nemá
    const t = cardsFrom([teacher('Actual', { groupFilters: ['1.sk'] }), teacher('Next', { groupFilters: ['1.sk'] })])[0];
    assert.equal(summary(t), 'Odpadá, suplování, jiná učebna');
});

test('popisky: třída, vyučující, učebna; jméno chybí → z definic, jinak id', async () => {
    const { timetableLabel, groupLabel, countWord } = await M();
    assert.equal(timetableLabel({ type: 'Class', name: '2.A' }), 'Třída 2.A');
    assert.equal(timetableLabel({ type: 'Teacher', name: 'Mgr. Jana Ukázková' }), 'Mgr. Jana Ukázková');
    assert.equal(timetableLabel({ type: 'Class', id: 'C2A' }), 'Třída C2A');
    assert.equal(groupLabel('1.'), '1. skupina');
    assert.equal(groupLabel('TVDi'), 'TVDi');
    assert.deepEqual([1, 2, 4, 5, 0].map(n => countWord(n, 'rozvrh', 'rozvrhy', 'rozvrhů')),
        ['1 rozvrh', '2 rozvrhy', '4 rozvrhy', '5 rozvrhů', '0 rozvrhů']);
});

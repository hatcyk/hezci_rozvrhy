// Můj rozvrh: uložená třída a skupiny, filtr hodin pro přehled
const { test } = require('node:test');
const assert = require('node:assert/strict');
const load = () => import('../public/js/my-timetable.js');

test('parseMyTimetable: platná hodnota, poškozená data, skupiny bez dvojic', async () => {
    const { parseMyTimetable } = await load();
    assert.equal(parseMyTimetable(null), null);
    assert.equal(parseMyTimetable('{'), null);
    assert.equal(parseMyTimetable('{"groups":["1.sk"]}'), null);
    assert.deepEqual(parseMyTimetable('{"id":"4A"}'), { id: '4A', groups: [] });
    const v = parseMyTimetable({ id: '4A', groups: ['1.sk', '1. sk', '', 5, 'celá'] });
    assert.equal(v.groups.length, 1);
});

test('myGroupsFor: filtr jen u mé třídy s vybranou skupinou', async () => {
    const { myGroupsFor } = await load();
    const my = { id: '4A', groups: ['x'] };
    assert.deepEqual(myGroupsFor(my, 'Class', '4A'), ['x']);
    assert.equal(myGroupsFor(my, 'Class', '4B'), null);
    assert.equal(myGroupsFor(my, 'Teacher', '4A'), null);
    assert.equal(myGroupsFor({ id: '4A', groups: [] }, 'Class', '4A'), null);
    assert.equal(myGroupsFor(null, 'Class', '4A'), null);
});

test('filterMyLessons: moje skupina a celá třída zůstanou, druhá půlka dělené hodiny zmizí', async () => {
    const { filterMyLessons, parseMyTimetable, isMyLesson } = await load();
    const groups = parseMyTimetable({ id: '4A', groups: ['1.sk'] }).groups;
    const lessons = [
        { day: 3, hour: 4, subject: 'PRG', group: '1.sk' },
        { day: 3, hour: 4, subject: 'PRX', group: '2.sk' },
        { day: 3, hour: 6, subject: 'ČJ', group: '' },
        { day: 3, hour: 7, subject: 'AJ', group: 'aj1' },
        { day: 3, hour: 7, subject: 'AJ', group: 'aj2' },
    ];
    const out = filterMyLessons(lessons, groups);
    assert.deepEqual(out.map(l => `${l.hour}${l.subject}${l.group}`), ['4PRG1.sk', '6ČJ', '7AJaj1', '7AJaj2'],
        'dělení, kde nemám vybranou žádnou skupinu, zůstává celé');
    assert.equal(filterMyLessons(lessons, null), lessons);
    assert.equal(isMyLesson(lessons[1], groups), false);
    assert.equal(isMyLesson(lessons[2], groups), true);
});

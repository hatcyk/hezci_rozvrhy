'use strict';
// Seed for the HTTP benchmark: node tools/bench/http-seed.js <out.json> [--empty]
// One JSON object { "collection/doc": {fields} } read by both servers (plain JSON only:
// strings, numbers, arrays, objects; no Firestore timestamp types). School-sized:
// 130 timetables x 3 schedules, definitions, the health document and 200 users.
const fs = require('fs');
const path = require('path');

const root = path.join(__dirname, '..', '..');
const [, , out, flag] = process.argv;
if (!out) {
    console.error('usage: http-seed.js <out.json> [--empty]');
    process.exit(2);
}

const docs = {};
if (flag !== '--empty') {
    const { parseTimetablePage } = require(path.join(root, 'backend', 'bakalari-parser'));
    const html = fs.readFileSync(path.join(root, 'test', 'fixtures', 'timetable-embedded.html'), 'utf8');
    const page = parseTimetablePage(html, { now: new Date() });
    const nowIso = new Date(Date.now() - 5 * 60 * 1000).toISOString();

    const entities = [];
    for (let i = 0; i < 30; i++) entities.push({ type: 'Class', id: `C${String(i).padStart(2, '0')}`, name: `${1 + (i % 4)}.${'ABCDEFGH'[i % 8]}` });
    for (let i = 0; i < 60; i++) entities.push({ type: 'Teacher', id: `T${String(i).padStart(2, '0')}`, name: `Učitel ${i}` });
    for (let i = 0; i < 40; i++) entities.push({ type: 'Room', id: `R${String(i).padStart(2, '0')}`, name: `${100 + i}` });

    const classGroups = {};
    for (const e of entities) {
        if (e.type === 'Class') classGroups[e.id] = ['1.sk', '2.sk', 'AJ1', 'AJ2', 'NJ1'];
        for (const scheduleType of ['Actual', 'Permanent', 'Next']) {
            docs[`timetables/${e.type}_${e.id}_${scheduleType}`] = {
                type: e.type,
                id: e.id,
                name: e.name,
                scheduleType,
                weekStart: page.weekStart ?? null,
                daysOff: page.daysOff ?? [],
                data: page.lessons,
                lessonCount: page.lessons.length,
                lastUpdate: nowIso,
            };
        }
    }
    const list = (type) => entities.filter((e) => e.type === type).map(({ id, name }) => ({ id, name }));
    docs['definitions/current'] = {
        classes: list('Class'),
        teachers: list('Teacher'),
        rooms: list('Room'),
        classGroups,
        lastUpdate: nowIso,
    };
    docs['system/health'] = {
        lastRunAt: nowIso,
        lastSuccessAt: nowIso,
        lastStatus: 'ok',
        consecutiveFailures: 0,
        lastError: null,
        updatedAt: nowIso,
    };
    for (let i = 0; i < 200; i++) {
        const hex = i.toString(16).padStart(12, '0');
        docs[`users/anon-0b7f6c1e-8a1d-4c3b-9f2e-${hex}`] = {
            tokens: [`bench-device-${i}`],
            notificationsEnabled: true,
            createdAt: nowIso,
            preferences: {
                watchedTimetables: [
                    { type: 'Class', id: `C${String(i % 30).padStart(2, '0')}`, name: 'třída', scheduleType: 'Actual', groupFilters: ['1.sk'] },
                    { type: 'Teacher', id: `T${String(i % 60).padStart(2, '0')}`, name: 'učitel', scheduleType: 'Actual', groupFilters: [] },
                ],
                favoriteTimetables: [
                    { type: 'Class', id: `C${String(i % 30).padStart(2, '0')}`, name: 'třída' },
                    { type: 'Room', id: `R${String(i % 40).padStart(2, '0')}`, name: 'učebna' },
                ],
                notificationTypes: { systemStatus: false },
            },
        };
    }
}
fs.writeFileSync(out, JSON.stringify(docs));
console.log(JSON.stringify({ documents: Object.keys(docs).length, bytes: fs.statSync(out).size }));

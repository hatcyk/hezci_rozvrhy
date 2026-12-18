'use strict';
// Builds seed.json: the Firestore documents both servers start with.
// Timetables come from the parser run over test/fixtures/*.html (the same
// shape prefetch writes). Times are written as "@now-<seconds>s" markers that
// run.js turns into ISO strings right before it starts the servers, so the
// data never goes stale.
//
// Usage: NODE_PATH=<node_modules> node tools/compare/build-seed.js
const fs = require('node:fs');
const path = require('node:path');
const { parseTimetablePage } = require('../../backend/bakalari-parser');

const ROOT = path.join(__dirname, '..', '..');
const fixture = (n) => fs.readFileSync(path.join(ROOT, 'test', 'fixtures', n), 'utf8');
const legacy = parseTimetablePage(fixture('timetable-sample.html'), { now: new Date('2026-09-08T10:00:00Z') });
const embedded = parseTimetablePage(fixture('timetable-embedded.html'), { now: new Date('2026-09-08T10:00:00Z') });

const ago = (s) => `@now-${s}s`;
const docs = {};

function timetable(type, id, name, scheduleType, page, minutes = 10) {
    docs[`timetables/${type}_${id}_${scheduleType}`] = {
        type, id, name, scheduleType,
        weekStart: scheduleType === 'Permanent' ? null : page.weekStart,
        daysOff: scheduleType === 'Permanent' ? [] : page.daysOff,
        data: page.lessons,
        lessonCount: page.lessons.length,
        lastUpdate: ago(minutes * 60 + 5),
    };
}
// Three schedule types: the legacy fixture (no dates) and the embedded one (dates, days off).
for (const s of ['Actual', 'Next', 'Permanent']) timetable('Class', 'C1', '1.A', s, s === 'Next' ? embedded : legacy);
for (const s of ['Actual', 'Next', 'Permanent']) timetable('Class', 'C2', '2.B', s, embedded);
timetable('Teacher', 'T1', 'Nováková Jana', 'Actual', embedded);
timetable('Teacher', 'T1', 'Nováková Jana', 'Permanent', legacy);
timetable('Room', 'R1', 'A12', 'Actual', legacy);
timetable('Room', 'R1', 'A12', 'Next', embedded);
timetable('Room', 'R2', 'IT1', 'Permanent', legacy);

docs['definitions/current'] = {
    classes: [{ id: 'C1', name: '1.A' }, { id: 'C2', name: '2.B' }, { id: 'C3', name: '3.C' }],
    teachers: [{ id: 'T1', name: 'Nováková Jana' }, { id: 'T2', name: 'Dvořák Petr' }],
    rooms: [{ id: 'R1', name: 'A12' }, { id: 'R2', name: 'IT1' }],
    classGroups: { C1: ['1. sk', '2. sk'], C2: ['TVk1', 'TVk2', 'Aj1'], C3: [] },
    lastUpdate: ago(900),
};

docs['system/health'] = {
    lastRunAt: ago(610), lastSuccessAt: ago(1810), lastStatus: 'ok',
    consecutiveFailures: 0, lastError: null, updatedAt: ago(610),
};
docs['system/prefetchStatus'] = { isHealthy: true, lastSuccess: ago(86400), lastRun: ago(86400), error: null };
docs['system/migrations'] = { watchIndexV1: true, watchIndexV2: true, watchIndexAt: ago(100000) };

const A = 'anon-0b7f6c1e-8a1d-4c3b-9f2e-1a2b3c4d5e6f';
const B = 'anon-1c8e7d2f-9b2e-4d4c-8a3f-2b3c4d5e6f70';
const C = 'anon-2d9f8e30-ac3f-4e5d-9b40-3c4d5e6f7081';
const LEG = 'anonymous-1700000000000';
const LEG2 = 'anonymous-1700000000001';
const watched = (type, id, name, scheduleType, extra = {}) => ({ type, id, name, scheduleType, groupFilters: [], ...extra });
const remindersOn = { reminders: { next_lesson_room: true, next_lesson_teacher: false, next_lesson_subject: true }, changes: true };

docs[`users/${A}`] = {
    tokens: ['tok-A-1'], notificationsEnabled: true,
    preferences: {
        watchedTimetables: [
            watched('Class', 'C1', '1.A', 'Actual', { groupFilters: ['1. sk'], notificationTypes: remindersOn }),
            watched('Teacher', 'T1', 'Nováková Jana', 'Actual'),
        ],
        favoriteTimetables: [{ type: 'Class', id: 'C1', name: '1.A' }, { type: 'Room', id: 'R1' }],
        notificationTypes: { systemStatus: true },
    },
    watchedKeys: ['Class_C1_Actual', 'Teacher_T1_Actual'], hasReminders: true, watchedTypes: ['Class', 'Teacher'],
    createdAt: ago(5000000), lastUpdated: ago(40000),
};
docs[`users/${B}`] = {
    tokens: [], notificationsEnabled: false, preferences: {},
    createdAt: ago(4000000), lastUpdated: ago(30000),
};
docs[`users/${C}`] = {   // older document: no notificationsEnabled flag, no index fields
    tokens: ['tok-C-1', 'tok-C-2'],
    preferences: { watchedTimetables: [watched('Teacher', 'T1', 'Nováková Jana', 'Next')], favoriteTimetables: [] },
    createdAt: ago(3000000), lastUpdated: ago(20000),
};
docs[`users/${LEG}`] = {
    tokens: ['tok-L-1', 'tok-A-1'],
    preferences: { watchedTimetables: [], favoriteTimetables: [{ type: 'Class', id: 'C2' }] },
    createdAt: ago(9000000), lastUpdated: ago(90000),
};
docs[`users/${LEG2}`] = { tokens: [], preferences: {}, createdAt: ago(9000000), lastUpdated: ago(90000) };
docs['userMigrations/anonymous-1700000000099'] = {
    migratedTo: 'anon-4fb1a052-ce51-4a7f-9d62-5e6f70819203', migratedAt: ago(70000), authTime: 1762000000, moved: true,
};

const run = (id, job, trigger, startedAgo, status, counts = {}, error = null, durationMs = 4200) => {
    docs[`runs/${id}`] = {
        job, trigger, startedAt: ago(startedAgo), finishedAt: ago(startedAgo - Math.round(durationMs / 1000)),
        durationMs, status, counts, error,
    };
};
run('run-p1', 'prefetch', 'schedule', 3600, 'ok', { requests: 220, changesDetected: 2, timetablesWritten: 12 });
run('run-p2', 'prefetch', 'dispatch', 2700, 'ok', { requests: 220, changesDetected: 0, timetablesWritten: 0 });
run('run-p3', 'prefetch', 'schedule', 1810, 'ok', { requests: 220, changesDetected: 5, timetablesWritten: 20 }, null, 61000);
run('run-p4', 'prefetch', 'cron', 610, 'network', { requests: 3 }, 'getaddrinfo ENOTFOUND', 1500);
run('run-n1', 'notify', 'http', 3000, 'ok', { processed: 2, sent: 3 });
run('run-n2', 'notify', 'cron', 900, 'ok', { processed: 0, sent: 0 });
run('run-r1', 'reminders', 'http', 300, 'ok', { sent: 1, users: 1, skipped: 0, failed: 0 }, null, 800);
run('run-r2', 'reminders', 'http', 240, 'ok', { sent: 0, users: 1, skipped: 1, failed: 0, reason: 'weekend' }, null, 300);
run('run-c1', 'cleanup', 'http', 80000, 'error', { notificationsDeleted: 0 }, 'boom', 900);
run('run-old', 'prefetch', 'schedule', 40 * 86400, 'ok', { requests: 1 });

const lesson = (o) => ({ day: 1, dayName: 'út', hour: 3, ...o });
docs['changes/chg-pending-1'] = {
    timetable: { type: 'Class', id: 'C1', name: '1.A', scheduleType: 'Actual' }, weekStart: '2026-09-07',
    changes: [
        { type: 'room_change', day: 1, dayName: 'út', hour: 3, lesson: lesson({ subject: 'Matematika', teacher: 'Nováková Jana', room: 'A13' }),
          change: { field: 'room', oldValue: 'A12', newValue: 'A13', type: 'room_change' }, description: 'Změna místnosti: Matematika - A12 → A13' },
        { type: 'lesson_removed', day: 2, dayName: 'st', hour: 2, lesson: lesson({ day: 2, dayName: 'st', hour: 2, subject: 'Fyzika', teacher: 'Dvořák Petr', room: 'A14' }),
          description: 'Odpadla hodina: Fyzika' },
    ],
    timestamp: ago(500), sent: false,
};
docs['changes/chg-pending-2'] = {
    timetable: { type: 'Room', id: 'R1', name: 'A12', scheduleType: 'Next' }, weekStart: '2026-09-14',
    changes: [{ type: 'lesson_added', day: 0, dayName: 'po', hour: 1, lesson: lesson({ day: 0, dayName: 'po', hour: 1, subject: 'Programování', teacher: 'Dvořák Petr', room: 'A12' }),
        description: 'Nová hodina: Programování' }],
    timestamp: ago(400), sent: false,
};
docs['changes/chg-sent-1'] = {
    timetable: { type: 'Teacher', id: 'T1', name: 'Nováková Jana', scheduleType: 'Actual' }, weekStart: '2026-09-07',
    changes: [{ type: 'substitution', day: 3, dayName: 'čt', hour: 4, lesson: lesson({ day: 3, dayName: 'čt', hour: 4, subject: 'Fyzika', teacher: 'Dvořák Petr', room: 'A14' }),
        change: { field: 'teacher', oldValue: 'Novák', newValue: 'Dvořák Petr', type: 'substitution' }, description: 'Suplování: Fyzika' }],
    timestamp: ago(7200), sent: true, sentAt: ago(7000), sentToUsers: 1, sentToDevices: 1,
};
docs['changes/chg-sent-2'] = {
    timetable: { type: 'Class', id: 'C2', name: '2.B', scheduleType: 'Next' }, weekStart: '2026-09-14', changes: [],
    timestamp: ago(9000), sent: true, sentAt: ago(8900), sentToUsers: 0, sentToDevices: 0,
};
docs['changes/chg-sending-1'] = {
    timetable: { type: 'Class', id: 'C3', name: '3.C', scheduleType: 'Actual' }, weekStart: '2026-09-07', changes: [{ type: 'lesson_removed', day: 0, hour: 1 }],
    timestamp: ago(11000), sent: true, sentAt: ago(10900),
};

const audit = (id, agoS, action, target = null, details = null, ipHash = 'a1b2c3d4e5f60718') => {
    docs[`audit/${id}`] = { at: ago(agoS), action, target, details, ipHash };
};
audit('aud-1', 7200, 'view_health');
audit('aud-2', 3600, 'auth_failed', 'GET /health', { failures: 1 });
audit('aud-3', 1800, 'prefetch_dispatch', 'prefetch.yml', { result: 'ok', githubStatus: 204, workflowRunId: null });
audit('aud-old', 100 * 86400, 'view_runs', null, { job: null, limit: 100 });

docs['lesson_notifications_sent/' + A + '_2026-09-08_3'] = { userId: A, date: '2026-09-08', lessonHour: 3, status: 'sent', sentAt: ago(5000) };
docs['lesson_notifications_sent/' + A + '_2026-09-08_4'] = { userId: A, date: '2026-09-08', lessonHour: 4, status: 'sent', sentAt: ago(4900) };
docs['lesson_notifications_sent/' + B + '_2026-09-09_1'] = { userId: B, date: '2026-09-09', lessonHour: 1, status: 'sending', sentAt: ago(4800) };

docs['aggregates/changes_Actual'] = { kind: 'changes', scheduleType: 'Actual', weekStart: '2026-09-07', items: [], generatedAt: ago(700) };
docs['aggregates/freeRooms_Actual'] = { kind: 'freeRooms', scheduleType: 'Actual', weekStart: '2026-09-07', days: [], generatedAt: ago(700) };
docs['aggregates/changes_Next'] = {
    kind: 'changes', scheduleType: 'Next', weekStart: '2026-09-14', generatedAt: { $timestamp: ago(650) },
    items: [{ id: 'chg-1', type: 'room_change', at: { $timestamp: ago(660) }, history: [{ at: { $timestamp: ago(670) } }] }],
};
docs['aggregates/freeRooms_Next'] = {
    kind: 'freeRooms', scheduleType: 'Next', weekStart: '2026-09-14', generatedAt: ago(650),
    days: [{ day: 0, hours: [{ hour: 1, rooms: ['A12', 'IT1'] }, { hour: 2, rooms: [] }] }, { day: 1, hours: [] }],
};
// the stored time is a Firestore Timestamp (the {"$timestamp"} mark), as the prefetch writes it
docs['metadata/lastPrefetch'] = { at: ago(610), status: 'ok', timestamp: { $timestamp: ago(610) } };

fs.writeFileSync(path.join(__dirname, 'seed.json'), JSON.stringify(docs, null, 1) + '\n');
console.log(`seed.json: ${Object.keys(docs).length} documents`);

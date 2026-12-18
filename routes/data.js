/**
 * Data read API (server-rs/STORAGE.md, "Read API"), mounted at /api/data.
 * Read-only: definitions, timetables, aggregates and the time of the last
 * prefetch, for any signed-in user. Nothing is written, no user is created.
 *
 * requireUser is put on each GET route, not on the whole router, so a POST or
 * an unknown path is answered by Express' 404 whatever the token says.
 */

const express = require('express');
const { getFirestore } = require('../backend/firebase-admin-init');
const { requireUser } = require('../backend/auth-middleware');

const router = express.Router();

const TIMETABLE_TYPES = new Set(['Class', 'Teacher', 'Room']);
const TIMETABLE_SCHEDULES = new Set(['Actual', 'Next', 'Permanent']);
const AGGREGATE_IDS = new Set(['changes_Actual', 'changes_Next', 'freeRooms_Actual', 'freeRooms_Next']);
const MAX_ID_LENGTH = 64;
const CONTROL_CHARACTER = /[\u0000-\u001f\u007f]/;

/**
 * Converts Firestore Timestamps and Dates to ISO strings at any depth.
 * Arrays and plain objects are walked; anything else is returned as it is.
 */
function toJsonValue(value) {
    if (value && typeof value.toDate === 'function') return value.toDate().toISOString();
    if (value instanceof Date) return value.toISOString();
    if (Array.isArray(value)) return value.map(toJsonValue);
    if (value && typeof value === 'object') {
        const out = {};
        for (const [key, item] of Object.entries(value)) out[key] = toJsonValue(item);
        return out;
    }
    return value;
}

/** Every 200 of this API: the private no-cache header, then the body as JSON. */
function sendData(res, body) {
    res.set('Cache-Control', 'private, no-cache');
    res.json(toJsonValue(body));
}

const listOrEmpty = (value) => (Array.isArray(value) ? value : []);

/** The id of a timetable: 1 to 64 characters, no "/" and no control character. */
function isValidTimetableId(id) {
    if (typeof id !== 'string' || CONTROL_CHARACTER.test(id) || id.includes('/')) return false;
    // Characters are counted as code points, the same as Rust's chars().
    const length = Array.from(id).length;
    return length > 0 && length <= MAX_ID_LENGTH;
}

function readFailed(res, route, error) {
    console.error(`Data ${route} read error:`, error);
    res.status(500).json({ error: 'Failed to read data' });
}

router.get('/definitions', requireUser, async (req, res) => {
    try {
        const snap = await getFirestore().collection('definitions').doc('current').get();
        if (!snap.exists) return res.status(404).json({ error: 'Definitions not available' });

        const doc = snap.data() || {};
        sendData(res, {
            classes: listOrEmpty(doc.classes),
            teachers: listOrEmpty(doc.teachers),
            rooms: listOrEmpty(doc.rooms),
        });
    } catch (error) {
        readFailed(res, 'definitions', error);
    }
});

router.get('/timetables/:type/:id/:schedule', requireUser, async (req, res) => {
    try {
        const { type, id, schedule } = req.params;
        if (!TIMETABLE_TYPES.has(type) || !TIMETABLE_SCHEDULES.has(schedule) || !isValidTimetableId(id)) {
            return res.status(400).json({ error: 'Invalid timetable' });
        }

        const snap = await getFirestore().collection('timetables').doc(`${type}_${id}_${schedule}`).get();
        if (!snap.exists) return res.status(404).json({ error: 'Timetable not available' });

        const doc = snap.data() || {};
        sendData(res, { data: listOrEmpty(doc.data) });
    } catch (error) {
        readFailed(res, 'timetable', error);
    }
});

router.get('/aggregates/:id', requireUser, async (req, res) => {
    try {
        const { id } = req.params;
        if (!AGGREGATE_IDS.has(id)) return res.status(400).json({ error: 'Invalid aggregate' });

        const snap = await getFirestore().collection('aggregates').doc(id).get();
        if (!snap.exists) return res.status(404).json({ error: 'Aggregate not available' });

        sendData(res, snap.data() || {});
    } catch (error) {
        readFailed(res, 'aggregate', error);
    }
});

router.get('/last-update', requireUser, async (req, res) => {
    try {
        const snap = await getFirestore().collection('metadata').doc('lastPrefetch').get();
        const doc = snap.exists ? (snap.data() || {}) : {};
        const timestamp = doc.timestamp === undefined ? null : doc.timestamp;
        sendData(res, { timestamp });
    } catch (error) {
        readFailed(res, 'last-update', error);
    }
});

module.exports = router;

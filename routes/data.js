/**
 * Data read API (server-rs/STORAGE.md, "Read API"), mounted at /api/data.
 * Read-only: definitions, timetables, aggregates and the time of the last
 * prefetch, for any signed-in user. Nothing is written, no user is created.
 *
 * requireSignedIn is put on each GET route, not on the whole router, so a POST,
 * an unknown path or an empty path segment (Express matches no empty :param) is
 * answered by Express' 404 whatever the token says.
 */

const express = require('express');
const { getFirestore } = require('../backend/firebase-admin-init');
const { requireUser } = require('../backend/auth-middleware');

const router = express.Router();

const TIMETABLE_TYPES = new Set(['Class', 'Teacher', 'Room']);
const TIMETABLE_SCHEDULES = new Set(['Actual', 'Next', 'Permanent']);
const AGGREGATE_IDS = new Set(['changes_Actual', 'changes_Next', 'freeRooms_Actual', 'freeRooms_Next']);
const MAX_ID_LENGTH = 64;
// C0, DEL and C1: the Unicode control characters (general category Cc), as Rust's char::is_control
const CONTROL_CHARACTER = /[\u0000-\u001f\u007f-\u009f]/;

/**
 * requireUser without the body: no route here takes a body (STORAGE.md), so a
 * `userId` in a JSON body sent along with a GET must not turn the read into the
 * 400/403 of requireUser. Only the token decides.
 */
function requireSignedIn(req, res, next) {
    const { body } = req;
    req.body = undefined;
    return requireUser(req, res, (error) => {
        req.body = body;
        next(error);
    });
}

/** `doc[key]` when it is an own property of the stored document, else undefined (nothing inherited). */
function field(doc, key) {
    return doc && typeof doc === 'object' && Object.prototype.hasOwnProperty.call(doc, key) ? doc[key] : undefined;
}

/**
 * Converts Firestore Timestamps and Dates to ISO strings at any depth.
 * Arrays and plain objects are walked; anything else is returned as it is.
 * Copies are made without a prototype: every key of the stored document stays an
 * own key, also `__proto__` (on a `{}` the assignment would set the prototype and
 * the key would vanish from the answer) and `constructor`, `toString`, ...
 */
function toJsonValue(value) {
    if (value && typeof value.toDate === 'function') return value.toDate().toISOString();
    if (value instanceof Date) return value.toISOString();
    if (Array.isArray(value)) return value.map(toJsonValue);
    if (value && typeof value === 'object') {
        const out = Object.create(null);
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

/** The id of a timetable: 1 to 64 characters, no "/" and no control character (C0, DEL, C1). */
function isValidTimetableId(id) {
    if (typeof id !== 'string' || CONTROL_CHARACTER.test(id) || id.includes('/')) return false;
    // Characters are counted as code points (an emoji is one), the same as Rust's chars().
    const length = Array.from(id).length;
    return length > 0 && length <= MAX_ID_LENGTH;
}

function readFailed(res, route, error) {
    console.error(`Data ${route} read error:`, error);
    res.status(500).json({ error: 'Failed to read data' });
}

router.get('/definitions', requireSignedIn, async (req, res) => {
    try {
        const snap = await getFirestore().collection('definitions').doc('current').get();
        if (!snap.exists) return res.status(404).json({ error: 'Definitions not available' });

        const doc = snap.data();
        sendData(res, {
            classes: listOrEmpty(field(doc, 'classes')),
            teachers: listOrEmpty(field(doc, 'teachers')),
            rooms: listOrEmpty(field(doc, 'rooms')),
        });
    } catch (error) {
        readFailed(res, 'definitions', error);
    }
});

router.get('/timetables/:type/:id/:schedule', requireSignedIn, async (req, res) => {
    try {
        const { type, id, schedule } = req.params;
        if (!TIMETABLE_TYPES.has(type) || !TIMETABLE_SCHEDULES.has(schedule) || !isValidTimetableId(id)) {
            return res.status(400).json({ error: 'Invalid timetable' });
        }

        const snap = await getFirestore().collection('timetables').doc(`${type}_${id}_${schedule}`).get();
        if (!snap.exists) return res.status(404).json({ error: 'Timetable not available' });

        sendData(res, { data: listOrEmpty(field(snap.data(), 'data')) });
    } catch (error) {
        readFailed(res, 'timetable', error);
    }
});

router.get('/aggregates/:id', requireSignedIn, async (req, res) => {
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

router.get('/last-update', requireSignedIn, async (req, res) => {
    try {
        const snap = await getFirestore().collection('metadata').doc('lastPrefetch').get();
        const timestamp = snap.exists ? field(snap.data(), 'timestamp') : undefined;
        sendData(res, { timestamp: timestamp === undefined ? null : timestamp });
    } catch (error) {
        readFailed(res, 'last-update', error);
    }
});

module.exports = router;

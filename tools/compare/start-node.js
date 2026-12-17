'use strict';
// Launcher of the Node server for the differential test: the real Express app
// (routes/createApp) on top of the in-memory fake Firestore of the unit tests.
// No dotenv, no .env, no network (test/helpers/no-network.js refuses every
// non-loopback connection).
//
// Env: PORT, SEED_FILE (JSON { "collection/doc": {fields} }), STATIC_DIR.
// Everything else (CRON_SECRET, ADMIN_SECRET, DEBUG, CORS_ORIGINS, ...) is read
// by the app itself from process.env, exactly as in production.
const fs = require('node:fs');
const path = require('node:path');

const ROOT = path.join(__dirname, '..', '..');
require(path.join(ROOT, 'test', 'helpers', 'no-network.js'));
const { createFakeFirestore, stubFirebase } = require(path.join(ROOT, 'test', 'helpers', 'fake-firestore.js'));

/** The Rust seed marks Firestore timestamps as {"$timestamp": "<RFC 3339>"}; Node holds Dates. */
function reviveTimestamps(value) {
    if (Array.isArray(value)) return value.map(reviveTimestamps);
    if (value && typeof value === 'object') {
        const keys = Object.keys(value);
        if (keys.length === 1 && keys[0] === '$timestamp' && typeof value.$timestamp === 'string') return new Date(value.$timestamp);
        return Object.fromEntries(keys.map(k => [k, reviveTimestamps(value[k])]));
    }
    return value;
}

const seed = process.env.SEED_FILE ? reviveTimestamps(JSON.parse(fs.readFileSync(process.env.SEED_FILE, 'utf8'))) : {};
stubFirebase(createFakeFirestore(seed));

// Only now: routes/ load backend/firebase-admin-init.js (the stub).
const { createApp, listenHost } = require(path.join(ROOT, 'routes'));
const staticDir = process.env.STATIC_DIR || path.join(ROOT, 'public');
const app = createApp({ staticDir });
const port = Number(process.env.PORT);
if (!Number.isInteger(port) || port <= 0) throw new Error('PORT is required');
const server = app.listen(port, listenHost(), () => console.log(`compare: node server on ${listenHost()}:${port}`));
for (const sig of ['SIGTERM', 'SIGINT']) process.on(sig, () => server.close(() => process.exit(0)));

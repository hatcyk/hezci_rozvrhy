'use strict';
// Node side of the HTTP benchmark: the real Express app (routes/index.js createApp) on the
// test suite's in-memory Firestore fake, seeded from SEED_FILE. No Firebase, no .env, no
// network; ID tokens are "valid:<uid>" as in the tests.
// Env: PORT, SEED_FILE (optional), STATIC_DIR (optional).
const fs = require('fs');
const path = require('path');

const root = path.join(__dirname, '..', '..');
const { createFakeFirestore, stubFirebase } = require(path.join(root, 'test', 'helpers', 'fake-firestore.js'));

const seed = process.env.SEED_FILE ? JSON.parse(fs.readFileSync(process.env.SEED_FILE, 'utf8')) : {};
stubFirebase(createFakeFirestore(seed));

const { createApp } = require(path.join(root, 'routes'));
const app = createApp({ staticDir: process.env.STATIC_DIR || null });
const server = app.listen(Number(process.env.PORT) || 0, '127.0.0.1', () => {
    console.log(`listening ${server.address().port}`);
});
process.on('SIGTERM', () => process.exit(0));

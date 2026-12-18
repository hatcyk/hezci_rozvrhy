/**
 * Which server a deployment runs.
 *
 * One .env serves two servers: this Node server on Firestore, and the Rust server
 * (server-rs) on its SQLite file. After a deployment has moved (deploy/hestia/rust-switch.sh
 * writes SERVER_IMPL=rust to .env), nothing updates its Firestore any more: a Node server or
 * job started by mistake would show old timetables and send every notification a second
 * time, from old data. `npm start` already starts the right server (deploy/hestia/start.sh);
 * this stops the entry points that somebody runs directly (node index.js, a cron line).
 *
 * The read-only scripts (export-firestore.js, backup-users.js) are not stopped.
 */

function isMoved(env = process.env) {
    return env.SERVER_IMPL === 'rust';
}

/** Ends the process with a message when this deployment runs the Rust server. */
function refuseWhenMoved(what, { env = process.env, exit = process.exit, error = console.error } = {}) {
    if (!isMoved(env)) return false;
    error(`❌ ${what}: this deployment runs the Rust server (SERVER_IMPL=rust in .env) and keeps its data in its SQLite file.\n`
        + '   The Node server and its jobs must not run next to it. To go back to them: deploy/hestia/rust-back.sh');
    exit(1);
    return true;
}

module.exports = { isMoved, refuseWhenMoved };

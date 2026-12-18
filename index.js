require('dotenv').config();
require('./backend/server-impl').refuseWhenMoved('index.js');
// Vercel deploys index.js as the Express app only if this file itself
// requires 'express' (@vercel/express checks the source with a regex), even
// though the app is built in routes/index.js. Without it the build fails with
// "No entrypoint found which imports express".
require('express');
const os = require('os');
const { createApp, listenHost } = require('./routes');
const { createScheduler, isSchedulerEnabled, createReminderScheduler, areRemindersEnabled } = require('./backend/scheduler');

// Debug mode
const DEBUG = process.env.DEBUG === 'true';

// Middleware, static files and API routes are set up in routes/index.js.
const app = createApp();

// Get local IP address
function getLocalIP() {
    const interfaces = os.networkInterfaces();
    for (const name of Object.keys(interfaces)) {
        for (const iface of interfaces[name]) {
            if (iface.family === 'IPv4' && !iface.internal) {
                return iface.address;
            }
        }
    }
    return 'IP not found';
}

// Start server
const PORT = process.env.PORT || 3000;
// 127.0.0.1 by default; HOST=0.0.0.0 for the LAN (e.g. trying it on a phone)
const HOST = listenHost();

// Optional built-in scheduler (RUN_SCHEDULER=1, never on Vercel): runs the
// prefetch in its own child process. SIGTERM stops it and waits for the child.
function startScheduler() {
    if (!isSchedulerEnabled()) return;
    const scheduler = createScheduler();
    console.log('[plánovač] zapnut (RUN_SCHEDULER=1)');
    scheduler.start();
    // Lesson reminders every minute during school hours (RUN_REMINDERS=0 turns them off)
    const reminders = areRemindersEnabled() ? createReminderScheduler() : null;
    if (reminders) {
        console.log('[plánovač] připomínky před hodinou zapnuty (každou minutu Po–Pá 7–17 h)');
        reminders.start();
    }
    process.once('SIGTERM', () => {
        Promise.all([scheduler.stop(), reminders ? reminders.stop() : null]).then(() => process.exit(0));
    });
}

app.listen(PORT, HOST, () => {
    console.log('\n🚀 Server started:');
    console.log(`   http://localhost:${PORT}`);
    if (HOST === '0.0.0.0' || HOST === '::') {
        console.log(`   http://${getLocalIP()}:${PORT}`);
    }

    if (DEBUG) {
        console.log('\n🔧 DEBUG MODE ENABLED');
    }

    startScheduler();
});

/**
 * Express app factory: middleware + all API routes.
 *
 * Kept out of index.js so tests can build the app without starting a server.
 * (Not named app.js in the project root: Vercel picks app.js before index.js
 * as the Express entry point.)
 */

const express = require('express');
const cors = require('cors');
const path = require('path');
const { createSecurityHeaders } = require('../backend/security-headers');

const DEFAULT_CORS_ORIGINS = [
    'http://localhost:3000',
    'http://127.0.0.1:3000',
];

/**
 * Allowed FOREIGN browser origins: CORS_ORIGINS (comma separated) or the
 * defaults. cors() used to answer every origin with "*", so any website could
 * call the API from its visitors' browsers.
 *
 * The app's own pages never need to be listed, whatever domain serves them
 * (*.vercel.app, a custom domain, both at once): their requests are
 * same-origin, the browser applies no CORS check to them, and cors() only
 * adds headers, it never refuses a request. So the server does not need to
 * know its own address and reads neither Host nor X-Forwarded-Host here
 * (Host is whatever a non-browser client sends, X-Forwarded-Host too unless
 * a proxy in front overwrites it).
 */
function parseCorsOrigins(value = process.env.CORS_ORIGINS) {
    if (!value || !value.trim()) return DEFAULT_CORS_ORIGINS.slice();
    return value.split(',').map(s => s.trim().replace(/\/+$/, '')).filter(Boolean);
}

/**
 * Security headers without a new dependency (helmet): nosniff, Referrer-Policy,
 * Permissions-Policy, X-Frame-Options and the report-only CSP for every
 * response, the enforced CSP for the admin page (backend/security-headers.js;
 * vercel.json carries the same values for the CDN).
 */
const securityHeaders = createSecurityHeaders();

/**
 * Address the server listens on: 127.0.0.1 unless HOST says otherwise, so a
 * dev server is not reachable from the school Wi-Fi. HOST=0.0.0.0 opens it
 * to the network (the Docker image sets it inside the container).
 * On Vercel the platform runs the server; it keeps listening as before.
 */
function listenHost(env = process.env) {
    const host = typeof env.HOST === 'string' ? env.HOST.trim() : '';
    if (host) return host;
    return env.VERCEL ? '0.0.0.0' : '127.0.0.1';
}

const IMMUTABLE = 'public, max-age=31536000, immutable';
const ICONS = 'public, max-age=3600, stale-while-revalidate=86400';

/**
 * Cache-Control of public/ on a self-hosted server: the same rules as the
 * "headers" of vercel.json (test/cache-headers.test.js compares them).
 * Long-lived caching only for the bundles requested with their content hash
 * (?v=…); the same file without it, the service worker, the manifest and the
 * source map are always revalidated, so a deploy reaches everybody. Behind a
 * CDN this matters twice: Cloudflare caches .js/.css by default for as long as
 * Cache-Control allows. Everything else keeps express.static's max-age=0.
 */
function staticCacheHeaders(staticDir) {
    const at = (...parts) => path.resolve(staticDir, ...parts);
    const bundles = new Set([at('css', 'app.css'), at('js', 'app.js')]);
    const revalidate = new Set([at('firebase-messaging-sw.js'), at('js', 'app.js.map')]);
    return function setHeaders(res, filePath) {
        const file = path.resolve(filePath);
        if (bundles.has(file)) {
            const query = res.req && res.req.query;
            if (query && query.v !== undefined) res.setHeader('Cache-Control', IMMUTABLE);
        } else if (revalidate.has(file) || file.endsWith('.webmanifest')) {
            res.setHeader('Cache-Control', 'no-cache');
        } else if (/\.(?:png|ico)$/.test(file)) {
            res.setHeader('Cache-Control', ICONS);
        }
    };
}

function createApp({ corsOrigins = parseCorsOrigins(), staticDir = path.join(__dirname, '..', 'public'), adminDeps = {} } = {}) {
    const groupsRoutes = require('./groups');
    const authRoutes = require('./auth');
    const fcmRoutes = require('./fcm');
    const debugRoutes = require('./debug');
    const statusRoutes = require('./status');
    const cronRoutes = require('./cron');
    const favoritesRoutes = require('./favorites');
    const dataRoutes = require('./data');
    const { createAdminRouter } = require('./admin');
    const { createIcalRouter } = require('./ical');
    const { createCspReportRouter } = require('./csp-report');

    const app = express();
    app.disable('x-powered-by');

    app.use(staticDir ? createSecurityHeaders({ indexHtmlPath: path.join(staticDir, 'index.html') }) : securityHeaders);
    app.use(cors({
        origin: corsOrigins,
        allowedHeaders: ['Content-Type', 'Authorization'],
    }));
    app.use(express.json({ limit: '50kb' }));

    // Serve static files (express.static sets the right Content-Type itself).
    // (On Vercel public/ is served by the CDN and this is skipped.)
    if (staticDir) {
        // /admin → the admin page (on Vercel the same is a rewrite in vercel.json).
        // `root` so that only the part below public/ is checked for dot-folders
        // (a checkout inside e.g. .worktrees/ would otherwise answer 404).
        app.get(['/admin', '/admin/'], (req, res) => res.sendFile('admin.html', { root: staticDir }));
        app.use(express.static(staticDir, { setHeaders: staticCacheHeaders(staticDir) }));
    }

    // Mount API routes. The old /api/prefetch/trigger and /api/prefetch/status
    // were unauthenticated and unused by the app; prefetch runs only through
    // the scheduler (/api/cron/prefetch with CRON_SECRET, or the scripts).
    app.use('/api', groupsRoutes);
    app.use('/api', authRoutes);
    app.use('/api', statusRoutes);
    app.use('/api/fcm', fcmRoutes);
    app.use('/api/debug', debugRoutes);
    app.use('/api/cron', cronRoutes);
    app.use('/api', favoritesRoutes);
    app.use('/api/admin', createAdminRouter(adminDeps));
    app.use('/api/data', dataRoutes);
    app.use('/api', createIcalRouter());
    app.use('/api', createCspReportRouter());

    return app;
}

module.exports = {
    DEFAULT_CORS_ORIGINS,
    parseCorsOrigins,
    listenHost,
    securityHeaders,
    createApp,
};

/**
 * Status Routes
 * GET /api/status[?strict=1] — freshness of the timetable data (contract S4).
 *
 * The app always gets 200 and reads `isHealthy` to show its "data may be old"
 * banner. Monitors (check-status.yml, cron-job.org) pass ?strict=1 and get 503
 * when the data is stale, so `curl --fail` turns into an alert.
 */

const express = require('express');
const { getStatus } = require('../backend/cron');
const { isProductionEnv } = require('../backend/auth-middleware');

const router = express.Router();

const isStrict = (req) => ['1', 'true', 'yes'].includes(String(req.query.strict || '').toLowerCase());

// Every answer costs two Firestore reads and every open tab asks every two
// minutes. The CDN may keep it for 30 s: data count as stale after hours, not
// seconds, so the banner and the monitors are at most 30 s late. Browsers
// always ask again (max-age=0; the app fetches with cache: 'no-store').
const CACHE_CONTROL = 'public, max-age=0, s-maxage=30';

// A self-hosted server has no such CDN in front (Cloudflare caches no path
// without a file extension), so in production off Vercel the process keeps
// the status for the same 30 s: one pair of Firestore reads per 30 s however
// many tabs ask. Concurrent requests share one read; a failure is not kept.
const PROCESS_CACHE_MS = 30 * 1000;
let cached = null; // { at, promise }

function cachedStatus(env = process.env, now = Date.now()) {
    if (!isProductionEnv() || env.VERCEL) return getStatus();
    if (cached && now - cached.at < PROCESS_CACHE_MS) return cached.promise;
    const promise = getStatus();
    const entry = { at: now, promise };
    cached = entry;
    promise.catch(() => { if (cached === entry) cached = null; });
    return promise;
}

router.get('/status', async (req, res) => {
    try {
        const status = await cachedStatus();
        res.setHeader('Cache-Control', CACHE_CONTROL);
        res.status(!status.isHealthy && isStrict(req) ? 503 : 200).json(status);
    } catch (error) {
        console.error('Status error:', error.message);
        // Firestore unreachable says nothing about the data: never cached.
        res.setHeader('Cache-Control', 'no-store');
        res.status(isStrict(req) ? 503 : 500).json({
            isHealthy: false,
            error: 'Failed to get status'
        });
    }
});

module.exports = router;
module.exports.cachedStatus = cachedStatus;
module.exports.resetCache = () => { cached = null; };

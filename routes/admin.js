/**
 * Admin API (contract S5) - /api/admin/*
 *
 * Every request needs `Authorization: Bearer <ADMIN_SECRET>` (constant-time
 * comparison). Without a configured secret the API is closed (503), also
 * outside production: a dev server started with HOST=0.0.0.0 is open to the
 * whole LAN.
 * Wrong secrets are rate limited per client and every request - allowed or
 * not - leaves a record in `audit` (with a keyed hash instead of the IP).
 *
 *   GET  /health               system/health, data age, last run of each job
 *   GET  /runs?job=&limit=     newest runs (max 100)
 *   GET  /runs/intervals?days= prefetch runs + gaps between them (chart)
 *   GET  /changes?limit=       detected changes and their delivery
 *   GET  /stats                aggregated counts only (no personal data)
 *   POST /prefetch/dispatch    start prefetch.yml on GitHub (max 1× / 10 min)
 *   GET  /audit?limit=         the audit trail
 */

const net = require('net');
const express = require('express');
const admin = require('../backend/admin');
const { safeEqual, bearerToken, isProductionEnv } = require('../backend/auth-middleware');
const { getFirestore } = require('../backend/firebase-admin-init');
const { isCloudflareIp } = require('../backend/cloudflare-ips');

// openssl rand -base64 32 gives 44 characters; anything this short is guessable.
const MIN_SECRET_LENGTH = 16;

const LOOPBACK_RE = /^(?:127\.\d+\.\d+\.\d+|::1|::ffff:127\.\d+\.\d+\.\d+)$/;

/** The value of a header that holds exactly one IP address, else null. */
function headerIp(value) {
    if (typeof value !== 'string') return null;
    const address = value.trim();
    return net.isIP(address) ? address : null;
}

/**
 * TRUST_PROXY=cloudflare: Cloudflare (proxy) -> a reverse proxy on this
 * machine (nginx, which writes the address it sees into X-Real-IP) -> here.
 *
 * 1. The hop in front of nginx: X-Real-IP, but only when the connection came
 *    from this machine; a direct connection is judged by its own address.
 * 2. When that hop is a Cloudflare node, the visitor is CF-Connecting-IP,
 *    except for Worker subrequests (CF-Worker): a Worker of any account may
 *    send to the server's IP with a CF-Connecting-IP it chose itself.
 *
 * Anybody who goes around Cloudflare straight to the server's IP can forge
 * CF-Connecting-IP and X-Forwarded-For, but not the address nginx sees, so
 * they are counted as themselves. A hop count (the n-th X-Forwarded-For entry
 * from the right) would trust the forged entries in that case. Works also when
 * nginx restores the visitor itself (real_ip) or the proxy is switched off:
 * X-Real-IP then is no Cloudflare address and is taken as it is.
 */
function cloudflareClientIp(req, socketIp) {
    let peer = socketIp;
    if (LOOPBACK_RE.test(socketIp)) peer = headerIp(req.headers['x-real-ip']) || socketIp;
    if (isCloudflareIp(peer) && req.headers['cf-worker'] === undefined) {
        const visitor = headerIp(req.headers['cf-connecting-ip']);
        if (visitor) return visitor;
    }
    return peer;
}

/**
 * Client address for the rate limiter and the audit hash. On Vercel the
 * platform overwrites X-Forwarded-For / X-Real-IP ("do not forward external
 * IPs ... to prevent IP spoofing"); elsewhere these headers are client
 * controlled, so the socket address is used unless TRUST_PROXY says
 * otherwise: '1' = a reverse proxy of our own overwrites X-Real-IP (or
 * X-Forwarded-For), 'cloudflare' = see cloudflareClientIp().
 */
function clientIp(req, env = process.env) {
    const socketIp = (req.socket && req.socket.remoteAddress) || 'unknown';
    if (env.TRUST_PROXY === 'cloudflare') return cloudflareClientIp(req, socketIp);
    const trusted = env.VERCEL === '1' || env.VERCEL === 'true' || env.TRUST_PROXY === '1';
    if (trusted) {
        const real = req.headers['x-real-ip'];
        if (typeof real === 'string' && real.trim()) return real.trim();
        const xff = req.headers['x-forwarded-for'];
        if (typeof xff === 'string' && xff.trim()) return xff.split(',')[0].trim();
    }
    return socketIp;
}

/**
 * Key of a client address for the rate limits: an IPv4 address as is, IPv6
 * by its /64 prefix. One connection gets a whole /64 and may use any address
 * in it, so a limit per IPv6 address would not limit anything (and every new
 * address would write another audit record).
 */
function rateLimitKey(ip) {
    if (typeof ip !== 'string' || !ip) return 'unknown';
    const address = ip.trim().toLowerCase().replace(/%.*$/, '');
    const mapped = address.match(/^::ffff:(\d{1,3}(?:\.\d{1,3}){3})$/);
    if (mapped) return mapped[1];
    if (!net.isIPv6(address)) return address;
    const [head, tail] = address.split('::');
    const groups = (part) => (part ? part.split(':') : []);
    const left = groups(head);
    const right = tail === undefined ? [] : groups(tail);
    const full = [...left, ...Array(8 - left.length - right.length).fill('0'), ...right];
    return `${full.slice(0, 4).map(g => parseInt(g, 16).toString(16)).join(':')}::/64`;
}

/**
 * @param {Object} [deps] - injectable for tests
 * @param {admin.AttemptLimiter} [deps.limiter]
 * @param {() => Object} [deps.getDb]
 * @param {Function} [deps.fetchImpl] - fetch used for the GitHub API
 * @param {() => Date} [deps.now]
 */
function createAdminRouter({
    limiter = new admin.AttemptLimiter(),
    getDb = () => getFirestore(),
    fetchImpl = (...args) => globalThis.fetch(...args),
    now = () => new Date(),
} = {}) {
    const router = express.Router();

    const audit = (req, action, target = null, details = null) => admin.writeAudit({
        db: getDb(), action, target, details, ip: req.adminIp, secret: process.env.ADMIN_SECRET, now: now(),
    });

    // Admin answers must never sit in a shared cache, nor in search results.
    router.use((req, res, next) => {
        res.setHeader('Cache-Control', 'no-store');
        res.setHeader('X-Robots-Tag', 'noindex, nofollow');
        next();
    });

    router.use(async (req, res, next) => {
        const secret = process.env.ADMIN_SECRET;
        if (!secret) {
            console.error('❌ ADMIN_SECRET not set - admin API is closed');
            return res.status(503).json({ error: 'Admin API není nastavené (chybí ADMIN_SECRET).' });
        }
        if (isProductionEnv() && secret.length < MIN_SECRET_LENGTH) {
            console.error('❌ ADMIN_SECRET too short - admin API is closed');
            return res.status(503).json({ error: `ADMIN_SECRET je kratší než ${MIN_SECRET_LENGTH} znaků.` });
        }

        const ip = clientIp(req);
        req.adminIp = ip;
        // Limit (and so the audit of failures) per /64 for IPv6; the audit
        // hash keeps the full address.
        const key = rateLimitKey(ip);
        const state = limiter.status(key);
        if (state.locked) {
            res.setHeader('Retry-After', String(state.retryAfterSec));
            return res.status(429).json({ error: 'Příliš mnoho chybných pokusů, zkuste to později.', retryAfterSec: state.retryAfterSec });
        }

        if (!safeEqual(bearerToken(req) || '', secret)) {
            const result = limiter.fail(key);
            // One record per burst (first failure, lock-out), not one per guess.
            if (result.first || result.lockedNow) {
                await audit(req, result.lockedNow ? 'auth_locked' : 'auth_failed', `${req.method} ${req.path}`, { failures: result.failures });
            }
            if (result.locked) {
                res.setHeader('Retry-After', String(result.retryAfterSec));
                return res.status(429).json({ error: 'Příliš mnoho chybných pokusů, zkuste to později.', retryAfterSec: result.retryAfterSec });
            }
            return res.status(401).json({ error: 'Neplatné nebo chybějící admin tajemství.' });
        }

        limiter.reset(key);
        return next();
    });

    // Wrap a read endpoint: audit it, answer JSON, turn errors into 4xx/500.
    const view = (action, handler) => async (req, res) => {
        try {
            const { body, details } = await handler(req);
            await audit(req, action, null, details || null);
            res.json(body);
        } catch (error) {
            const status = error.status || 500;
            if (status >= 500) console.error(`Admin ${action} error:`, error.message);
            res.status(status).json({ error: status >= 500 ? 'Interní chyba' : error.message });
        }
    };

    router.get('/health', view('view_health', async () => ({
        body: await admin.getHealthOverview({ db: getDb(), now: now() }),
    })));

    router.get('/runs', view('view_runs', async (req) => {
        const job = typeof req.query.job === 'string' && req.query.job !== '' ? req.query.job : null;
        const body = await admin.listRuns({ db: getDb(), job, limit: req.query.limit });
        return { body, details: { job, limit: body.limit } };
    }));

    router.get('/runs/intervals', view('view_intervals', async (req) => {
        const body = await admin.getPrefetchIntervals({ db: getDb(), now: now(), days: req.query.days });
        return { body, details: { days: body.days } };
    }));

    router.get('/changes', view('view_changes', async (req) => {
        const body = await admin.listChanges({ db: getDb(), limit: req.query.limit });
        return { body, details: { limit: body.limit } };
    }));

    router.get('/stats', view('view_stats', async () => ({
        body: await admin.getStats({ db: getDb(), now: now() }),
    })));

    router.get('/audit', view('view_audit', async (req) => {
        const body = await admin.listAudit({ db: getDb(), limit: req.query.limit });
        return { body, details: { limit: body.limit } };
    }));

    router.post('/prefetch/dispatch', async (req, res) => {
        try {
            const outcome = await admin.dispatchPrefetch({ db: getDb(), now: now(), fetchImpl });
            await audit(req, 'prefetch_dispatch', 'prefetch.yml', {
                result: outcome.result,
                githubStatus: outcome.githubStatus ?? null,
                workflowRunId: outcome.workflowRunId ?? null,
                ...(outcome.retryAfterSec ? { retryAfterSec: outcome.retryAfterSec } : {}),
                ...(outcome.missing ? { missing: outcome.missing } : {}),
            });
            if (outcome.retryAfterSec) res.setHeader('Retry-After', String(outcome.retryAfterSec));
            const { httpStatus, ...body } = outcome;
            res.status(httpStatus).json(body);
        } catch (error) {
            console.error('Admin dispatch error:', error.message);
            await audit(req, 'prefetch_dispatch', 'prefetch.yml', { result: 'error' });
            res.status(500).json({ error: 'Interní chyba' });
        }
    });

    return router;
}

module.exports = { createAdminRouter, clientIp, rateLimitKey, MIN_SECRET_LENGTH };

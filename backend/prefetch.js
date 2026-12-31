/**
 * Prefetch Module
 * Downloads all timetable data from Bakalari API and stores in Firebase
 */

const crypto = require('node:crypto');
const axios = require('axios');
const cheerio = require('cheerio');
const { getFirestore } = require('./firebase-admin-init');
const { detectTimetableChanges, selectComparisonBaseline } = require('./change-detector');
const {
    parseTimetablePage, standardizeGroupName, addRemovedLessonsFromPermanent, dayOffIndexes, mondayOf, addDaysIso,
} = require('./bakalari-parser');
const { buildChangesAggregate, buildFreeRoomsAggregate, sameAggregateContent, stableStringify } = require('./aggregates');
const { formatPragueTime } = require('./timezone-manager');

// Configuration
const BAKALARI_BASE_URL = 'https://mot-spsd.bakalari.cz';
// Bakaláři is the school's production server shared with every pupil and teacher;
// 3 parallel requests are gentle on it everywhere (the default used to be 20
// outside Vercel). PREFETCH_CONCURRENCY still overrides it.
const DEFAULT_CONCURRENCY = 3;
const CONCURRENT_REQUESTS = parseInt(process.env.PREFETCH_CONCURRENCY, 10) || DEFAULT_CONCURRENCY;
const MAX_RETRIES = 3; // attempts per page / login, network errors only
const DEFAULT_RETRY_DELAY_MS = process.env.VERCEL ? 2000 : 1000;
const MAX_RETRY_DELAY_MS = 30000;
const SCHEDULE_TYPES = ['Actual', 'Permanent', 'Next'];
const AGGREGATE_COLLECTION = 'aggregates';
// { date: 'YYYY-MM-DD' (Prague) of the last daily re-check of the permanent
//   schedules, checkedAt, pending: [docKey] that failed and are retried }
const PERMANENT_REFRESH_DOC = ['system', 'permanentRefresh'];

// Browser-like by default (unchanged behaviour); an operator can identify the
// bot honestly with BAKALARI_USER_AGENT (see ZMENY.md for the reasoning).
const DEFAULT_USER_AGENT = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36';

// Settings a test can override for one run (prefetchAllData({ retryDelayMs }))
const runtime = { retryDelayMs: DEFAULT_RETRY_DELAY_MS };

// Disable keep-alive in serverless environments
const httpAgent = process.env.VERCEL ? new (require('http').Agent)({ keepAlive: false, timeout: 60000 }) : undefined;
const httpsAgent = process.env.VERCEL ? new (require('https').Agent)({ keepAlive: false, timeout: 60000, rejectUnauthorized: true }) : undefined;

/** Axios config; headers built per request so BAKALARI_USER_AGENT set at runtime is honoured. */
function requestConfig(extraHeaders = {}) {
    return {
        timeout: 60000, // 60 second timeout (slow Bakalari responses)
        headers: {
            'User-Agent': process.env.BAKALARI_USER_AGENT || DEFAULT_USER_AGENT,
            'Accept': 'text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8',
            'Accept-Language': 'cs,en;q=0.9',
            'Connection': 'close', // Force close connections in serverless
            ...extraHeaders,
        },
        httpAgent,
        httpsAgent,
    };
}

/** Rejected credentials / session: retrying will not help (and could lock the account). */
class BakalariLoginError extends Error {
    constructor(message) {
        super(message);
        this.name = 'BakalariLoginError';
        this.code = 'BAKALARI_LOGIN_FAILED';
    }
}

// Cache for session cookie (valid for the duration of prefetch run)
let cachedSessionCookie = null;
// Bumped with every successful login, so a request knows whether the session
// it used is still the current one.
let sessionGeneration = 0;
// The one mid-run re-login of this run (a promise), see renewSession().
let sessionRenewal = null;
// Set when that re-login failed: the run has no session any more and nothing
// else may log in or download until the next run.
let sessionLost = null;

/**
 * Set-Cookie headers → { name: value }. Splits at the FIRST "=" only: session
 * cookies are often base64 with "=" padding, which the old split('=') cut off.
 */
function parseSetCookies(setCookieHeaders) {
    const cookies = {};
    for (const header of [].concat(setCookieHeaders || [])) {
        const [nameValue] = String(header).split(';');
        const eq = nameValue.indexOf('=');
        if (eq <= 0) continue;
        cookies[nameValue.slice(0, eq).trim()] = nameValue.slice(eq + 1).trim();
    }
    return cookies;
}

/** True when an HTML page contains a password field, i.e. it is (again) the login form. */
function looksLikeLoginPage(html) {
    if (typeof html !== 'string' || html === '') return false;
    const $ = cheerio.load(html);
    return $('input[type="password"], input[name="password"]').length > 0;
}

/**
 * Decide whether the POST /login response means "logged in".
 * The old code printed "Login successful" for any status < 400, so wrong
 * credentials only surfaced later as "0 definitions". Failure when:
 *  - the server redirects back to /login,
 *  - it answers with the login form again,
 *  - it does not set any cookie (no session to send with the next requests).
 * @param {{ status: Number, headers: Object, data: any }} response - axios response (maxRedirects: 0)
 * @returns {{ ok: Boolean, reason?: String }}
 */
function assessLoginResponse(response) {
    const headers = (response && response.headers) || {};
    const status = response ? response.status : 0;
    const location = String(headers.location || '');

    if (status >= 300 && status < 400 && /\/login(?:[/?#]|$)/i.test(location)) {
        return { ok: false, reason: `redirected back to ${location}` };
    }
    if (looksLikeLoginPage(response && response.data)) {
        return { ok: false, reason: 'login form returned again (wrong username or password?)' };
    }
    if (Object.keys(parseSetCookies(headers['set-cookie'])).length === 0) {
        return { ok: false, reason: 'no session cookie in the response' };
    }
    return { ok: true };
}

/**
 * Login to Bakalari and get fresh session cookie
 * @returns {Promise<string>} Cookie string for authenticated requests
 */
async function loginToBakalari(retries = MAX_RETRIES) {
    // Return cached cookie if available
    if (cachedSessionCookie) {
        return cachedSessionCookie;
    }

    const username = process.env.BAKALARI_USERNAME;
    const password = process.env.BAKALARI_PASSWORD;

    if (!username || !password) {
        throw new BakalariLoginError('BAKALARI_USERNAME and BAKALARI_PASSWORD must be set in environment');
    }

    for (let attempt = 1; attempt <= retries; attempt++) {
        try {
            console.log(`🔐 Logging in to Bakalari... (attempt ${attempt}/${retries})`);

            // Step 1: GET login page to get CSRF token and initial cookies
            const loginPageResponse = await axios.get(`${BAKALARI_BASE_URL}/login`, {
                ...requestConfig(),
                maxRedirects: 0,
                validateStatus: (status) => status < 400
            });

            const cookies = parseSetCookies(loginPageResponse.headers['set-cookie']);

            // Parse HTML to get CSRF token
            const $ = cheerio.load(String(loginPageResponse.data || ''));
            const csrfToken = $('input[name="__RequestVerificationToken"]').val();

            // Step 2: POST login form
            const loginData = new URLSearchParams({
                'username': username,
                'password': password,
                '__RequestVerificationToken': csrfToken || ''
            });

            const loginResponse = await axios.post(`${BAKALARI_BASE_URL}/login`, loginData, {
                ...requestConfig({
                    'Content-Type': 'application/x-www-form-urlencoded',
                    'Cookie': Object.entries(cookies).map(([k, v]) => `${k}=${v}`).join('; ')
                }),
                maxRedirects: 0,
                validateStatus: (status) => status < 400
            });

            const verdict = assessLoginResponse(loginResponse);
            if (!verdict.ok) {
                throw new BakalariLoginError(`Bakalari login rejected: ${verdict.reason}`);
            }

            Object.assign(cookies, parseSetCookies(loginResponse.headers['set-cookie']));
            const cookieString = Object.entries(cookies)
                .map(([name, value]) => `${name}=${value}`)
                .join('; ');

            console.log('✅ Login successful');

            // Cache the cookie for this prefetch run
            cachedSessionCookie = cookieString;
            sessionGeneration++;

            return cookieString;

        } catch (error) {
            if (error.code === 'BAKALARI_LOGIN_FAILED') {
                console.error(`❌ ${error.message}`);
                throw error;
            }

            const isLastAttempt = attempt === retries;
            const errorMsg = error.code === 'ECONNRESET' ? 'Connection reset by server' : error.message;

            console.error(`❌ Login attempt ${attempt}/${retries} failed: ${errorMsg}`);

            if (isLastAttempt) {
                const wrapped = new Error(`Bakalari login failed after ${retries} attempts: ${error.message}`, { cause: error });
                wrapped.code = error.code;
                throw wrapped;
            }

            const delay = retryDelay(error, attempt);
            console.log(`⏳ Waiting ${delay}ms before retry...`);
            await sleep(delay);
        }
    }
}

/**
 * Sleep utility for throttling
 */
const sleep = (ms) => new Promise(resolve => setTimeout(resolve, ms));

/** Network trouble or an overloaded server may pass; a 4xx answer will not. */
function isRetryable(error) {
    if (!error || error.code === 'BAKALARI_LOGIN_FAILED') return false;
    if (!error.response) return true; // timeout, reset, DNS …
    const status = error.response.status;
    return status === 429 || status >= 500;
}

/** Exponential backoff (base, 2×base, …), honouring Retry-After up to 30 s. */
function retryDelay(error, attempt) {
    const base = runtime.retryDelayMs * 2 ** (attempt - 1);
    const retryAfter = Number(error && error.response && error.response.headers && error.response.headers['retry-after']);
    const wanted = Number.isFinite(retryAfter) && retryAfter > 0 ? Math.max(base, retryAfter * 1000) : base;
    return Math.min(wanted, MAX_RETRY_DELAY_MS);
}

/**
 * GET with retries on network errors, 429 and 5xx (not on other 4xx).
 * @returns {Promise<import('axios').AxiosResponse>}
 */
async function fetchWithRetry(url, options = {}, retries = MAX_RETRIES) {
    for (let attempt = 1; ; attempt++) {
        try {
            return await axios.get(url, options);
        } catch (error) {
            if (attempt >= retries || !isRetryable(error)) throw error;
            const delay = retryDelay(error, attempt);
            console.warn(`Retry ${attempt}/${retries - 1} for ${url} in ${delay} ms: ${error.message}`);
            await sleep(delay);
        }
    }
}

/**
 * The definitions page fetched with our session turned out to be the login form
 * (axios followed a redirect to /login) → the session was not accepted. Without
 * this the run ended as "0 definitions", hiding the real cause.
 */
function isLoginPageResponse(response) {
    let finalPath = '';
    try {
        finalPath = new URL(String(response.request?.res?.responseUrl || ''), BAKALARI_BASE_URL).pathname;
    } catch { /* no usable final URL */ }
    const html = typeof response.data === 'string' ? response.data : '';
    // A page that has the class picker is the right page, whatever else it contains.
    const hasPicker = html.includes('selectedClass');
    return /^\/login(?:\/|$)/i.test(finalPath) || (!hasPicker && looksLikeLoginPage(html));
}

function assertNotLoginPage(response, what) {
    if (isLoginPageResponse(response)) {
        cachedSessionCookie = null;
        throw new BakalariLoginError(`Bakalari returned the login page for ${what} - session not accepted`);
    }
}

/**
 * A timetable page came back as the login form: the session expired in the
 * middle of the run. Log in again - ONCE per run, shared by the requests in
 * flight - so one expiry does not cost the rest of the run, and a server that
 * keeps refusing the session is not hit with a login per page.
 * @param {Number} usedGeneration - sessionGeneration the failed request was sent with
 * @returns {Promise<Boolean>} true when there is a newer session to retry with
 */
async function renewSession(usedGeneration) {
    if (sessionGeneration === usedGeneration) {
        if (!sessionRenewal) {
            console.warn('⚠️  Bakaláři returned the login page mid-run - logging in again (once)');
            cachedSessionCookie = null;
            // A single attempt, without the retries of the first login: the
            // school account must not collect failed logins.
            sessionRenewal = loginToBakalari(1).catch((error) => {
                console.error(`❌ Re-login failed: ${error.message} - giving up on the rest of this run`);
                sessionLost = error;
            });
        }
        await sessionRenewal;
    }
    return sessionGeneration !== usedGeneration;
}

/**
 * The re-login of this run failed. With the cached cookie gone, every further
 * page used to log in on its own (7 logins for 6 pages when Bakaláři refused
 * them, three attempts per page when /login did not answer - on a real run of
 * ~220 pages up to a hundred failed logins every 15 minutes). Now the rest of
 * the run fails right here, without touching the server; the next run starts
 * with a fresh login. The error keeps its kind (rejected login / network), so
 * a run in which nothing was downloaded ends as 'login_failed' or 'network'.
 */
function assertSessionNotLost(what) {
    if (!sessionLost) return;
    const message = `Bakalari session lost and the re-login failed (${sessionLost.message}) - ${what} not downloaded`;
    if (sessionLost.code === 'BAKALARI_LOGIN_FAILED') throw new BakalariLoginError(message);
    const error = new Error(message, { cause: sessionLost });
    error.code = sessionLost.code;
    throw error;
}

const NETWORK_CODES = new Set([
    'ECONNRESET', 'ETIMEDOUT', 'ECONNABORTED', 'ECONNREFUSED', 'ENOTFOUND', 'EAI_AGAIN',
    'ENETUNREACH', 'EHOSTUNREACH', 'EPIPE', 'ERR_NETWORK', 'ERR_SOCKET_CONNECTION_TIMEOUT', 'ERR_BAD_RESPONSE',
]);

/**
 * Map an error to the S4 run status.
 * @returns {'login_failed'|'network'|'error'}
 */
function classifyError(error) {
    if (!error) return 'error';
    if (error.code === 'BAKALARI_LOGIN_FAILED') return 'login_failed';
    const cause = error.cause || error;
    if (NETWORK_CODES.has(error.code) || NETWORK_CODES.has(cause.code)) return 'network';
    const response = cause.response || error.response;
    if (response && (response.status >= 500 || response.status === 429)) return 'network';
    return 'error';
}

// A run in which more than this share of the timetables was not refreshed
// (download errors + empty pages whose old snapshot was kept) is 'partial',
// not 'ok': system/health.lastSuccessAt stays where it was, so /api/status
// reports the data as stale once the age limit passes. A few failing pages are
// everyday noise and must not raise an alarm.
const PARTIAL_FAILURE_RATIO = 0.1;

/**
 * S4 status of a run that got as far as downloading timetables.
 * @param {{ totalRequests: Number, errorCount: Number, emptyGuarded: Number }} stats
 * @param {Error|null} [lastError] - decides the status when every task failed
 * @returns {'ok'|'partial'|'login_failed'|'network'|'error'}
 */
function runStatus({ totalRequests = 0, errorCount = 0, emptyGuarded = 0 }, lastError = null) {
    // Every single timetable failed → an outage, not a successful run.
    if (totalRequests > 0 && errorCount === totalRequests) return classifyError(lastError);
    return errorCount + emptyGuarded > totalRequests * PARTIAL_FAILURE_RATIO ? 'partial' : 'ok';
}

// An empty page is far more often a glitch than a week without lessons, so it
// does not replace a non-empty snapshot (the guard in prefetchAllData). Without
// exceptions a teacher or room with a really empty week kept showing its last
// non-empty one until a week of holidays came (21.-27. 12. 2026: 13 Actual
// timetables all week). The page replaces it when it explains the empty week,
// unless it is an Actual whose stored Next of that week has lessons:
//  - 'days_off': every stored lesson falls on a day the page marks as a day off;
//  - 'week_ended': the stored week is over and the page is about a later week,
//    but not in the first hours of Monday (the new week may not be published
//    yet), and not when many pages do it in one run: on 21. 12. 2026 ~102 of
//    147 Next pages came back empty for 2.5 hours.
const EMPTY_WEEK_GRACE_HOURS = 6;
const EMPTY_WEEK_MASS_MIN = 5;
const EMPTY_WEEK_MASS_PERCENT = 15;

/** Most 'week_ended' pages of one schedule type a run accepts: max(5, 15 % of its tasks of that type). */
function emptyWeekLimit(taskCount) {
    return Math.max(EMPTY_WEEK_MASS_MIN, Math.floor(taskCount * EMPTY_WEEK_MASS_PERCENT / 100));
}

/**
 * Why an empty page may replace the non-empty snapshot `previous` (see above).
 * @param {Object} args
 * @param {'Class'|'Teacher'|'Room'} args.type
 * @param {'Actual'|'Next'|'Permanent'} args.scheduleType
 * @param {{ weekStart: String|null, daysOff: Array }} args.page - the page without lessons
 * @param {{ lessons: Array, weekStart: String|null }} args.previous - stored snapshot with lessons
 * @param {{ lessons: Array, weekStart: String|null }|null} args.previousNext - stored Next of the entity (Actual)
 * @param {String} args.runMonday - Monday of the week of the run, Prague time ('YYYY-MM-DD')
 * @param {Boolean} args.graceOver - at least EMPTY_WEEK_GRACE_HOURS after Monday 0:00 of that week
 * @returns {{ reason: 'days_off' } | { reason: 'week_ended', storedWeek: String, targetWeek: String } | null}
 */
function emptyPageReason({ type, scheduleType, page, previous, previousNext, runMonday, graceOver }) {
    if (scheduleType !== 'Actual' && scheduleType !== 'Next') return null;
    // The Actual of a class is never accepted: its page gets the cancelled
    // lessons of the permanent schedule. Stored empty while the class has no
    // permanent schedule yet, a later empty page would be stored with them and
    // be the baseline of the week: the lessons coming back would be reported
    // as taking place after all.
    if (type === 'Class' && scheduleType === 'Actual') return null;
    // A page without dates is about the week of the run (Next: the week after).
    const targetWeek = page.weekStart || (scheduleType === 'Next' ? addDaysIso(runMonday, 7) : runMonday);
    // The stored Next of that week has lessons: they exist, the empty page is
    // suspect, and the stored snapshot stays the baseline of the week. Stored
    // empty, the Actual would only have this Next to be compared with in the
    // next run (every lesson cancelled, or the changes of the week reported a
    // second time), which nextMayBeBaseline does not allow: the rest of the
    // week would go unreported.
    if (scheduleType === 'Actual' && previousNext && previousNext.weekStart === targetWeek
        && previousNext.lessons.length > 0) return null;
    const storedWeek = typeof previous.weekStart === 'string' && mondayOf(previous.weekStart) ? previous.weekStart : null;
    // The page went back a week: the stored snapshot of the later week stays.
    // Replaced by an empty one of the earlier week, the page of its own week
    // would be compared with the Next again instead of with it.
    if (storedWeek && targetWeek && storedWeek > targetWeek) return null;
    const offDays = dayOffIndexes(page.daysOff);
    if (offDays.size > 0 && previous.lessons.every(lesson => !!lesson && offDays.has(lesson.day))) {
        return { reason: 'days_off' };
    }
    if (!graceOver || !storedWeek || !targetWeek || storedWeek >= targetWeek) return null;
    return { reason: 'week_ended', storedWeek, targetWeek };
}

/**
 * Whether the stored Next may be the baseline of an Actual page of `weekStart`
 * (selectComparisonBaseline turns to it when `previous` has no lessons). Not:
 *  - for an empty page (`emptyPage`: no lessons, not every day off): the rule
 *    of the guard, an empty page reports nothing, holds where the guard has no
 *    snapshot to keep. Compared with the Next, every lesson would be reported
 *    as cancelled (also for a class, whose page gets the cancelled lessons of
 *    the permanent schedule);
 *  - when `previous` is a snapshot without lessons that is not of an earlier
 *    week: of that week, without a week (it may be of that week), or of a
 *    later one (the page went back a week). That week's Actual was compared
 *    with the Next already, or an empty page was stored without it, and the
 *    Next may have become a snapshot of that week with lessons only since
 *    then. Compared with it again, the changes of the week would be reported
 *    a second time, or every lesson as cancelled.
 */
function nextMayBeBaseline(previous, weekStart, emptyPage) {
    if (emptyPage) return false;
    if (!previous || previous.lessons.length > 0) return true;
    const week = typeof previous.weekStart === 'string' ? previous.weekStart : '';
    return week !== '' && typeof weekStart === 'string' && week < weekStart;
}

/**
 * Fetch definitions (classes, teachers, rooms) from Bakalari
 * Same logic as current /api/definitions endpoint
 */
async function fetchDefinitions() {
    try {
        // Get fresh login cookie
        const cookie = await loginToBakalari();

        const url = `${BAKALARI_BASE_URL}/Timetable/Public/Actual/Class/ZL`;
        const response = await fetchWithRetry(url, requestConfig({ Cookie: cookie }));
        assertNotLoginPage(response, 'definitions');

        const $ = cheerio.load(response.data);

        // Extract classes
        const classes = [];
        $('#selectedClass option').each((i, el) => {
            const value = $(el).attr('value');
            const text = $(el).text().trim();
            if (value && text) {
                classes.push({ id: value, name: text });
            }
        });

        // Extract teachers
        const teachers = [];
        $('#selectedTeacher option').each((i, el) => {
            let value = $(el).attr('value');
            const text = $(el).text().trim();
            // If ID is empty but name exists, use name as ID (same as /api/definitions)
            if ((!value || value.trim() === '') && text) {
                value = text;
            }
            if (value && text) {
                teachers.push({ id: value, name: text });
            }
        });

        // Extract rooms
        const rooms = [];
        $('#selectedRoom option').each((i, el) => {
            const value = $(el).attr('value');
            const text = $(el).text().trim();
            if (value && text) {
                rooms.push({ id: value, name: text });
            }
        });

        return { classes, teachers, rooms };
    } catch (error) {
        console.error('Failed to fetch definitions:', error.message);
        throw error;
    }
}

/**
 * Fetch single timetable from Bakalari API
 */
async function fetchTimetableHtml(type, id, scheduleType, date = null) {
    let url = `${BAKALARI_BASE_URL}/Timetable/Public/${scheduleType}/${type}/${id}`;
    if (date) {
        url += `?date=${date}`;
    }

    for (let attempt = 1; ; attempt++) {
        assertSessionNotLost(`${type}/${id}/${scheduleType}`);
        // Get fresh login cookie (cached during prefetch run)
        const cookie = await loginToBakalari();
        const generation = sessionGeneration;

        const response = await fetchWithRetry(url, requestConfig({ Cookie: cookie }));
        // HTTP 200 with the login form parsed as "0 lessons", the single-page
        // guard kept the old snapshot and the run still counted it as a success.
        if (!isLoginPageResponse(response)) return response.data;
        if (attempt > 1 || !(await renewSession(generation))) {
            assertSessionNotLost(`${type}/${id}/${scheduleType}`); // names why the re-login failed
            throw new BakalariLoginError(`Bakalari returned the login page for ${type}/${id}/${scheduleType} - session not accepted`);
        }
    }
}

// Logged once per run so a markup change / unpublished timetable is visible in the log
let emptyPageDiagnosticLogged = false;

/**
 * Download and parse one timetable page.
 * @returns {Promise<{ lessons: Array, weekStart: String|null, allDaysOff: Boolean, hours: Array<Number> }>}
 */
async function fetchTimetablePage(type, id, scheduleType, { now = new Date() } = {}) {
    try {
        const html = await fetchTimetableHtml(type, id, scheduleType);
        const page = parseTimetablePage(html, { now });

        if (scheduleType === 'Permanent') {
            // S2: the permanent schedule is not a particular week (and has no holidays)
            page.weekStart = null;
            page.daysOff = [];
            page.lessons = page.lessons.map(lesson => ({ ...lesson, date: null }));
        }

        if (page.lessons.length === 0 && !emptyPageDiagnosticLogged) {
            emptyPageDiagnosticLogged = true;
            const $ = cheerio.load(html);
            const text = $('body').text().replace(/\s+/g, ' ').trim();
            console.warn(`⚠️  0 lessons parsed for ${type}/${id}/${scheduleType}: ` +
                `${String(html).length} bytes, format=${page.format}, allDaysOff=${page.allDaysOff}, ` +
                `.bk-timetable-row=${$('.bk-timetable-row').length}, ` +
                `.day-item-hover=${$('.day-item-hover').length}, [data-detail]=${$('[data-detail]').length}, ` +
                `title="${$('title').text().trim()}", text="${text.slice(0, 160)}"`);
        }

        return page;
    } catch (error) {
        console.error(`Failed to fetch timetable ${type}/${id}/${scheduleType}:`, error.message);
        throw error;
    }
}

/**
 * Firestore doc → { lessons, weekStart, daysOff } (weekStart undefined → null: saved
 * before S2; daysOff undefined → null: saved before days off were stored).
 */
function snapshotFromDoc(doc) {
    if (!doc.exists) return null;
    const data = doc.data() || {};
    if (!Array.isArray(data.data)) return null;
    return {
        lessons: data.data,
        weekStart: data.weekStart ?? null,
        daysOff: Array.isArray(data.daysOff) ? data.daysOff : null,
        lastUpdate: data.lastUpdate ?? null,
    };
}

/**
 * Deterministic ID of a change document: the timetable + a hash of the
 * baseline snapshot's version (its lastUpdate) and of what changed.
 * Two runs that overlap (a crontab without a lock, a slow Bakaláři) load the
 * same baseline and find the same changes → the same ID, and the second
 * create() fails instead of sending the notification twice. The same change
 * happening again later (on → off → on) starts from another baseline version
 * and gets its own document.
 */
function changeDocId(docKey, baseline, weekStart, changes) {
    const fingerprint = changes.map(c => [
        c.type, c.day, c.hour,
        c.lesson ? [c.lesson.group || '', c.lesson.subject || '', c.lesson.teacher || '', c.lesson.room || ''] : null,
        c.change ? [c.change.oldValue ?? null, c.change.newValue ?? null] : null,
    ]);
    const hash = crypto.createHash('sha1')
        .update(JSON.stringify([baseline.lastUpdate ?? null, baseline.weekStart ?? null, weekStart, fingerprint]))
        .digest('hex')
        .slice(0, 20);
    return `${docKey}_${hash}`;
}

const isAlreadyExists = (error) => !!error && (error.code === 6 || /ALREADY_EXISTS/i.test(String(error.message)));

/**
 * Write the four aggregate documents, each only when its content changed
 * (ignoring generatedAt), so an unchanged week costs 4 reads and 0 writes.
 * @returns {Promise<Number>} number of documents written
 */
async function writeAggregates(db, aggregates) {
    const ids = Object.keys(aggregates);
    const refs = ids.map(id => db.collection(AGGREGATE_COLLECTION).doc(id));
    const existing = await db.getAll(...refs);
    let written = 0;
    for (let i = 0; i < ids.length; i++) {
        const current = existing[i] && existing[i].exists ? existing[i].data() : null;
        if (sameAggregateContent(current, aggregates[ids[i]])) continue;
        await refs[i].set(aggregates[ids[i]]);
        written++;
    }
    return written;
}

/**
 * Main prefetch function - downloads all data and stores in Firebase.
 *
 * Never throws: the outcome is in `status` (S4) —
 * 'ok' | 'partial' | 'guard_no_definitions' | 'guard_no_lessons' | 'login_failed' | 'network' | 'error'.
 *
 * @param {Object} [options]
 * @param {Object} [options.db] - Firestore instance (tests pass a fake)
 * @param {Date} [options.now] - "now" of the run (year of "D.M." dates, September check)
 * @param {Number} [options.retryDelayMs] - base retry delay (tests use 0)
 * @returns {Promise<{ success: Boolean, status: String, totalRequests: Number, successCount: Number,
 *   errorCount: Number, duration: Number, definitionsCount: Number, error?: String, … }>}
 */
async function prefetchAllData(options = {}) {
    console.log('\n🚀 Starting prefetch of all timetable data...');
    const startTime = Date.now();
    const now = options.now instanceof Date ? options.now : new Date();
    const previousRetryDelay = runtime.retryDelayMs;
    if (Number.isFinite(options.retryDelayMs)) runtime.retryDelayMs = options.retryDelayMs;

    // Reset per-run state for a fresh login
    cachedSessionCookie = null;
    sessionRenewal = null;
    sessionLost = null;
    emptyPageDiagnosticLogged = false;

    const stats = {
        totalRequests: 0,
        successCount: 0,
        errorCount: 0,
        timetablesWritten: 0,
        writesSkipped: 0,
        changeDocs: 0,
        changesDetected: 0,
        comparisonsSkipped: 0,
        emptyGuarded: 0,
        emptyAccepted: 0,
        aggregatesWritten: 0,
    };
    const finish = (status, extra = {}) => ({
        success: status === 'ok',
        status,
        ...stats,
        duration: Date.now() - startTime,
        definitionsCount: 0,
        ...extra,
    });

    try {
        const db = options.db || getFirestore();

        // Step 1: Fetch and store definitions
        console.log('\n📋 Fetching definitions...');
        let definitions;
        try {
            definitions = await fetchDefinitions();
        } catch (error) {
            const status = classifyError(error);
            console.error(`❌ Prefetch stopped (${status}): ${error.message}`);
            return finish(status, { error: error.message });
        }

        // Only save definitions if we got valid data (not empty)
        const totalEntitiesFetched = definitions.classes.length + definitions.teachers.length + definitions.rooms.length;
        if (totalEntitiesFetched === 0) {
            console.log('⚠️  WARNING: Fetched 0 definitions - cookie may be expired or API failed');
            console.log('⚠️  Keeping existing definitions in Firebase to prevent data loss');
            console.log('⚠️  Skipping prefetch to avoid overwriting valid data\n');
            return finish('guard_no_definitions', { error: 'No definitions fetched - check cookie validity' });
        }

        // Step 1.5: Extract groups for each class from both Actual and Next schedules
        // (Some groups like TVDi may only appear in Next schedule)
        console.log('\n📦 Extracting groups for each class...');
        const classGroups = {}; // Map: classId -> Set<groupName>

        // Timetables fetched here are exactly the Class/Actual and Class/Next
        // tasks processed below, so keep them and skip the second Bakaláři
        // round-trip for those (~2 requests per class per run).
        const prefetchedPages = new Map(); // docKey -> parsed page
        const groupErrors = [];

        const extractGroupsForClass = async (classEntity) => {
            try {
                // One after the other: with CONCURRENT_REQUESTS classes in flight this
                // keeps Bakaláři at CONCURRENT_REQUESTS parallel requests (Promise.all doubled it).
                const actualPage = await fetchTimetablePage('Class', classEntity.id, 'Actual', { now });
                const nextPage = await fetchTimetablePage('Class', classEntity.id, 'Next', { now });
                prefetchedPages.set(`Class_${classEntity.id}_Actual`, actualPage);
                prefetchedPages.set(`Class_${classEntity.id}_Next`, nextPage);
                const allLessons = [...actualPage.lessons, ...nextPage.lessons];

                const groupsSet = new Set();
                allLessons.forEach(lesson => {
                    if (lesson.group) {
                        // Standardize group name (e.g., "1. skupina" -> "1.sk")
                        const standardized = standardizeGroupName(lesson.group);
                        if (standardized) {
                            groupsSet.add(standardized);
                        }
                    }
                });

                if (groupsSet.size > 0) {
                    classGroups[classEntity.id] = Array.from(groupsSet).sort((a, b) => a.localeCompare(b));
                    console.log(`   ${classEntity.name}: ${classGroups[classEntity.id].join(', ')}`);
                }
            } catch (error) {
                groupErrors.push(error);
                console.error(`   Failed to extract groups for ${classEntity.name}:`, error.message);
            }
        };

        for (let i = 0; i < definitions.classes.length; i += CONCURRENT_REQUESTS) {
            await Promise.all(definitions.classes.slice(i, i + CONCURRENT_REQUESTS).map(extractGroupsForClass));
        }

        // Guard: if not a single lesson was parsed for any class (actual or next
        // week), Bakaláři either has no timetable published or changed its markup.
        // Writing that would wipe the cache (and, in September, the permanent
        // schedules) with empty snapshots, so keep what we have and report it.
        const lessonsSeen = Array.from(prefetchedPages.values()).reduce((sum, page) => sum + page.lessons.length, 0);
        if (definitions.classes.length > 0 && lessonsSeen === 0) {
            if (groupErrors.length === definitions.classes.length) {
                // Every download failed: that is an outage, not an empty timetable.
                const status = classifyError(groupErrors[0]);
                console.log(`⚠️  All class timetables failed to download (${status}) - keeping existing data\n`);
                return finish(status, { totalRequests: groupErrors.length, error: groupErrors[0].message });
            }
            console.log('⚠️  WARNING: 0 lessons parsed across all class timetables');
            console.log('⚠️  Keeping existing timetables and definitions in Firebase\n');
            return finish('guard_no_lessons', {
                totalRequests: prefetchedPages.size,
                error: 'No lessons parsed from Bakaláři - timetable not published or page markup changed',
            });
        }

        await db.collection('definitions').doc('current').set({
            ...definitions,
            classGroups: classGroups,
            lastUpdate: new Date().toISOString(),
        });

        const totalGroupsExtracted = Object.values(classGroups).reduce((sum, groups) => sum + groups.length, 0);
        console.log(`✅ Definitions saved: ${definitions.classes.length} classes, ${definitions.teachers.length} teachers, ${definitions.rooms.length} rooms, ${totalGroupsExtracted} groups`);

        // Step 2: Calculate total possible requests
        const totalEntities = definitions.classes.length + definitions.teachers.length + definitions.rooms.length;
        const totalPossibleRequests = totalEntities * SCHEDULE_TYPES.length;
        console.log(`\n📊 Total entities: ${totalEntities}`);
        console.log(`📊 Maximum possible requests: ${totalPossibleRequests} (${SCHEDULE_TYPES.length} schedule types per entity)`);
        console.log(`📊 Parallel requests: ${CONCURRENT_REQUESTS}`);

        // Step 3: Fetch all timetables in parallel batches
        const entityGroups = [
            { type: 'Class', entities: definitions.classes },
            { type: 'Teacher', entities: definitions.teachers },
            { type: 'Room', entities: definitions.rooms },
        ];

        // Permanent schedules change mostly at the start of the school year, so in
        // September they are fetched in every run. They do change during the year
        // as well (second term, a teacher leaving): a stale copy turned every
        // lesson it no longer matched into a false "Hodina odpadla", week after
        // week until September. So outside September each one is re-checked in
        // the first run of every day (Prague time) - one extra request per
        // timetable and DAY, ~0.5 % on top of the 96 daily runs - and the ones
        // that failed are retried in the following runs.
        const isSeptember = now.getMonth() === 8; // 0-11, where 8 = September
        const today = formatPragueTime(now, 'yyyy-MM-dd');
        const refreshRef = db.collection(PERMANENT_REFRESH_DOC[0]).doc(PERMANENT_REFRESH_DOC[1]);
        let refreshState = null;
        let pendingPermanent = new Set();
        let dailyRefreshDue = false;

        // If not September, fetch existing permanent schedule IDs in one batch
        let existingPermanentIds = new Set();
        if (!isSeptember) {
            const refreshDoc = await refreshRef.get();
            refreshState = refreshDoc.exists ? (refreshDoc.data() || {}) : {};
            dailyRefreshDue = refreshState.date !== today;
            pendingPermanent = new Set(Array.isArray(refreshState.pending) ? refreshState.pending : []);

            const permanentDocs = await db.collection('timetables')
                .where('scheduleType', '==', 'Permanent')
                .select('lessonCount') // Only the count, not the full data
                .get();

            // Only a permanent schedule that actually has lessons counts as cached;
            // empty or legacy (pre-lessonCount) docs are fetched again.
            permanentDocs.forEach(doc => {
                if ((doc.data().lessonCount || 0) > 0) existingPermanentIds.add(doc.id);
            });

            console.log(`📦 Found ${existingPermanentIds.size} existing permanent schedules in cache`);
        }

        // Build task queue
        const tasks = [];
        let skippedPermanentCount = 0;

        for (const group of entityGroups) {
            for (const entity of group.entities) {
                for (const scheduleType of SCHEDULE_TYPES) {
                    // Skip permanent schedules if:
                    // 1. It's not September (new school year)
                    // 2. We already have the data in Firebase
                    // 3. and they were re-checked today (and did not fail then)
                    if (scheduleType === 'Permanent' && !isSeptember && !dailyRefreshDue) {
                        const docKey = `${group.type}_${entity.id}_Permanent`;

                        if (existingPermanentIds.has(docKey) && !pendingPermanent.has(docKey)) {
                            skippedPermanentCount++;
                            continue; // Skip this task
                        }
                    }

                    tasks.push({
                        type: group.type,
                        entity: entity,
                        scheduleType: scheduleType
                    });
                }
            }
        }

        if (skippedPermanentCount > 0) {
            console.log(`⏭️  Skipping ${skippedPermanentCount} permanent schedules (not September, checked today)`);
        }
        if (dailyRefreshDue) console.log('🔄 First run of the day: re-checking the permanent schedules');

        // Permanent first: the class Actual task adds the cancelled lessons from
        // the permanent schedule and must see THIS run's copy. In one mixed batch
        // it used last run's (in September: phantom cancellations for 15 minutes).
        tasks.sort((a, b) => (b.scheduleType === 'Permanent') - (a.scheduleType === 'Permanent'));
        const failedPermanent = [];

        const totalExpectedRequests = tasks.length;

        // Load every snapshot the loop will compare against in a few bulk
        // getAll() calls instead of one get() per task. `previousSnapshots` stays
        // as it was at the start of the run: the Actual task must see LAST run's
        // Next snapshot even if this run's Next task (same batch) is done first.
        // `latestSnapshots` follows the writes (fresh Permanent for later tasks,
        // final state for the aggregates).
        const previousSnapshots = new Map(); // docKey -> { lessons, weekStart } | null
        {
            const wanted = new Set();
            for (const task of tasks) {
                wanted.add(`${task.type}_${task.entity.id}_${task.scheduleType}`);
                if (task.scheduleType === 'Actual') {
                    wanted.add(`${task.type}_${task.entity.id}_Next`);
                    if (task.type === 'Class') wanted.add(`${task.type}_${task.entity.id}_Permanent`);
                }
            }
            const keys = Array.from(wanted);
            const GET_ALL_CHUNK = 50;
            for (let i = 0; i < keys.length; i += GET_ALL_CHUNK) {
                const chunk = keys.slice(i, i + GET_ALL_CHUNK);
                const docs = await db.getAll(...chunk.map((key) => db.collection('timetables').doc(key)));
                docs.forEach((doc, idx) => {
                    previousSnapshots.set(chunk[idx], snapshotFromDoc(doc));
                });
            }
            console.log(`📦 Preloaded ${keys.length} existing snapshots from Firestore`);
        }
        const latestSnapshots = new Map(previousSnapshots);
        let raster = []; // lesson numbers of the Bakaláři hour raster, for freeRooms
        let lastTaskError = null;

        // Empty pages (emptyPageReason): the week of the run in Prague time, and the
        // 'week_ended' pages, which are decided after the last task.
        const runMonday = mondayOf(formatPragueTime(now, 'yyyy-MM-dd'));
        const hoursIntoWeek = (Number(formatPragueTime(now, 'i')) - 1) * 24 + Number(formatPragueTime(now, 'H'));
        const emptyWeekGraceOver = hoursIntoWeek >= EMPTY_WEEK_GRACE_HOURS;
        const endedWeekPages = new Map(); // docKey -> { task, docKey, page, previous, verdict, progress, label }

        console.log(`\n📚 Processing ${totalExpectedRequests} timetables with ${CONCURRENT_REQUESTS} parallel requests...`);
        console.log(`⏱️  Estimated time: ~${Math.ceil(totalExpectedRequests / CONCURRENT_REQUESTS * 0.5 / 60)} minutes\n`);

        /** Week, days off and lessons of a page as they are stored. */
        const preparePage = (task, page) => {
            const weekStart = task.scheduleType === 'Permanent' ? null : (page.weekStart || null);
            const daysOff = task.scheduleType === 'Permanent' ? [] : (page.daysOff || []);
            let timetableData = page.lessons;

            // For Actual schedules of Classes, add removed lessons from Permanent schedule
            // This ensures removed group lessons are displayed with strikethrough.
            let permanentLessons = null;
            if (task.scheduleType === 'Actual' && task.type === 'Class') {
                const permanent = latestSnapshots.get(`${task.type}_${task.entity.id}_Permanent`);
                permanentLessons = permanent && permanent.lessons.length ? permanent.lessons : null;
                if (permanentLessons) {
                    timetableData = addRemovedLessonsFromPermanent(timetableData, permanentLessons, { weekStart, daysOff });
                }
            }
            // The page itself (before the cancelled lessons were added) has no
            // lessons and not every day is a day off (nextMayBeBaseline).
            const emptyPage = page.lessons.length === 0 && !page.allDaysOff;
            return { weekStart, daysOff, timetableData, permanentLessons, emptyPage };
        };

        /**
         * Compare a prepared page with the snapshot of the same week (unless
         * `compare` is false), store the snapshot when its content changed, count
         * and log it.
         */
        const storePage = async (task, prepared, { docKey, previous, progress, label, compare = true }) => {
            const { weekStart, daysOff, timetableData, permanentLessons, emptyPage } = prepared;

            let note = '';
            let changeWrite = null; // { ref, data, count } stored together with the snapshot below
            if (!compare) {
                note = ', not compared: empty page accepted';
            } else {
                // S2: compare only snapshots of the same week
                const { baseline, source, reason } = selectComparisonBaseline({
                    scheduleType: task.scheduleType,
                    newWeekStart: weekStart,
                    previous,
                    previousNext: task.scheduleType === 'Actual' && nextMayBeBaseline(previous, weekStart, emptyPage)
                        ? previousSnapshots.get(`${task.type}_${task.entity.id}_Next`) ?? null
                        : null,
                });

                if (baseline) {
                    const metadata = {
                        type: task.type,
                        id: task.entity.id,
                        name: task.entity.name,
                        scheduleType: task.scheduleType
                    };

                    // The old Next snapshot never got the cancelled lessons from the
                    // permanent schedule; add them the same way so both sides match.
                    // Same week, so the days off of this download apply when the old
                    // snapshot was stored before days off were recorded.
                    const baseLessons = source === 'previousNext' && permanentLessons
                        ? addRemovedLessonsFromPermanent(baseline.lessons, permanentLessons, {
                            weekStart, daysOff: baseline.daysOff || daysOff,
                        })
                        : baseline.lessons;

                    const changes = detectTimetableChanges(baseLessons, timetableData, metadata, {
                        oldWeekStart: baseline.weekStart ?? null,
                        newWeekStart: weekStart,
                    });

                    // Detected changes: written below, in one batch with the snapshot
                    if (changes.length > 0) {
                        changeWrite = {
                            ref: db.collection('changes').doc(changeDocId(docKey, baseline, weekStart, changes)),
                            data: {
                                timetable: metadata,
                                weekStart,
                                changes: changes,
                                timestamp: new Date().toISOString(),
                                sent: false
                            },
                            count: changes.length,
                            vsNext: source === 'previousNext',
                        };
                    }
                } else if (previous && previous.lessons.length > 0) {
                    // e.g. the first run after deploying S2 ('previous_without_week'), or
                    // a new Next week ('week_changed'): nothing comparable, nothing reported.
                    stats.comparisonsSkipped++;
                    note = `, not compared: ${reason}`;
                }
            }

            // Write only if the content differs (lessons or week). Key order
            // independent, since Firestore does not promise to keep it.
            const isDataIdentical = previous
                && (previous.weekStart ?? null) === weekStart
                && stableStringify(previous.daysOff || []) === stableStringify(daysOff)
                && stableStringify(previous.lessons) === stableStringify(timetableData);

            const snapshotRef = db.collection('timetables').doc(docKey);
            const snapshotDoc = isDataIdentical ? null : {
                type: task.type,
                id: task.entity.id,
                name: task.entity.name,
                scheduleType: task.scheduleType,
                weekStart,
                // Holidays of this week ({day, date, name}): the app can label the
                // day and the reminder job skips it.
                daysOff,
                data: timetableData,
                lessonCount: timetableData.length,
                lastUpdate: new Date().toISOString(),
            };

            // The change document and the snapshot it was computed from go in
            // ONE batch: with two separate writes a failed snapshot write left
            // the old snapshot behind and the next run reported (and sent) the
            // same change again. create(): the ID is deterministic, so a change
            // another (overlapping) run already stored is not stored twice.
            if (changeWrite) {
                try {
                    const batch = db.batch();
                    batch.create(changeWrite.ref, changeWrite.data);
                    if (snapshotDoc) batch.set(snapshotRef, snapshotDoc);
                    await batch.commit();
                    stats.changeDocs++;
                    stats.changesDetected += changeWrite.count;
                    console.log(`${progress} 🔔 ${changeWrite.count} changes detected for ${task.entity.name}` +
                        (changeWrite.vsNext ? ' (vs. last run\'s Next of the same week)' : ''));
                } catch (error) {
                    if (!isAlreadyExists(error)) throw error;
                    console.log(`${progress} ⏭️  ${label}: changes already recorded by another run`);
                    if (snapshotDoc) await snapshotRef.set(snapshotDoc);
                }
            } else if (snapshotDoc) {
                await snapshotRef.set(snapshotDoc);
            }

            if (snapshotDoc) {
                latestSnapshots.set(docKey, { lessons: timetableData, weekStart, daysOff });
                stats.timetablesWritten++;
                stats.successCount++;
                console.log(`${progress} ✅ ${label} (Updated${note})`);
            } else {
                stats.writesSkipped++;
                stats.successCount++;
                console.log(`${progress} ⏭️  ${label} (No changes, skipped write${note})`);
            }
        };

        /** The guard: the empty page does not replace the stored snapshot. */
        const keepSnapshot = ({ previous, progress, label }, why = '') => {
            stats.emptyGuarded++;
            stats.successCount++;
            console.warn(`${progress} 🛡️  ${label}: empty page, keeping the previous snapshot ` +
                `(${previous.lessons.length} lessons), no changes reported${why}`);
        };

        /**
         * Store an empty page that `verdict` explains (emptyPageReason), without
         * comparing it: against the snapshot it replaces (days off of the same
         * week) it would report every lesson as cancelled. Only when the stored
         * snapshot gets no lessons: such a snapshot is no comparison baseline, and
         * for the rest of its week neither is the stored Next (nextMayBeBaseline;
         * emptyPageReason does not accept the page while the Next of that week
         * has lessons), so the lessons that come back later are not reported
         * either. The Actual of a class, whose page gets the permanent
         * schedule's lessons as cancelled ones (a baseline: lessons coming back
         * would be reported as taking place after all), is not accepted at all
         * (emptyPageReason); the check below is a second safeguard.
         */
        const acceptEmptyPage = async (entry) => {
            const { task, docKey, page, previous, verdict, progress, label } = entry;
            const why = verdict.reason === 'days_off'
                ? 'days off'
                : `week ${verdict.storedWeek} ended, now ${verdict.targetWeek}`;
            const prepared = preparePage(task, page);
            if (prepared.timetableData.length > 0) {
                keepSnapshot(entry, ` (${why}, but the permanent schedule would fill the week with cancelled lessons)`);
                return;
            }
            console.warn(`${progress} 📭 ${label}: empty page accepted (${why}), replacing the previous snapshot ` +
                `(${previous.lessons.length} lessons), no changes reported`);
            await storePage(task, prepared, { docKey, previous, progress, label, compare: false });
            stats.emptyAccepted++;
        };

        const taskFailed = (task, progress, label, error) => {
            stats.errorCount++;
            lastTaskError = error;
            if (task.scheduleType === 'Permanent') failedPermanent.push(`${task.type}_${task.entity.id}_Permanent`);
            console.error(`${progress} ❌ ${label}: ${error.message}`);
        };

        // Process tasks in parallel batches
        const processBatch = async (batch) => {
            return Promise.all(batch.map(async (task) => {
                stats.totalRequests++;
                const progress = `[${stats.totalRequests}/${totalExpectedRequests}]`;
                const label = `${task.type}/${task.entity.name}/${task.scheduleType}`;

                try {
                    const docKey = `${task.type}_${task.entity.id}_${task.scheduleType}`;

                    // Fetch timetable (or reuse the copy from the group-extraction step)
                    const page = prefetchedPages.has(docKey)
                        ? prefetchedPages.get(docKey)
                        : await fetchTimetablePage(task.type, task.entity.id, task.scheduleType, { now });
                    if (raster.length === 0 && page.hours && page.hours.length) raster = page.hours;

                    const previous = previousSnapshots.get(docKey) ?? null;

                    // Guard for ONE timetable: an empty page replacing a non-empty
                    // snapshot is far more often a glitch (unpublished week, broken
                    // page) than a real "no lessons at all" — unless Bakaláři marks
                    // every day of the week as a day off (holidays), or the page
                    // explains the empty week otherwise (emptyPageReason).
                    if (page.lessons.length === 0 && previous && previous.lessons.length > 0 && !page.allDaysOff) {
                        const verdict = emptyPageReason({
                            type: task.type,
                            scheduleType: task.scheduleType,
                            page,
                            previous,
                            previousNext: task.scheduleType === 'Actual'
                                ? previousSnapshots.get(`${task.type}_${task.entity.id}_Next`) ?? null
                                : null,
                            runMonday,
                            graceOver: emptyWeekGraceOver,
                        });
                        const entry = { task, docKey, page, previous, verdict, progress, label };
                        if (!verdict) keepSnapshot(entry);
                        else if (verdict.reason === 'days_off') await acceptEmptyPage(entry);
                        else endedWeekPages.set(docKey, entry); // decided after the last task
                        return;
                    }

                    await storePage(task, preparePage(task, page), { docKey, previous, progress, label });

                } catch (error) {
                    taskFailed(task, progress, label, error);
                }
            }));
        };

        // Process in batches; the Permanent tasks (sorted first) are finished
        // before the first Actual/Next batch starts.
        const permanentCount = tasks.filter(task => task.scheduleType === 'Permanent').length;
        for (const part of [tasks.slice(0, permanentCount), tasks.slice(permanentCount)]) {
            for (let i = 0; i < part.length; i += CONCURRENT_REQUESTS) {
                await processBatch(part.slice(i, i + CONCURRENT_REQUESTS));
            }
        }

        // The 'week_ended' empty pages, once every page of the run is known: stored
        // (not compared) when few pages of their schedule type are empty after the
        // end of their week, all kept when many are (a glitch of Bakaláři). Before
        // the aggregates, which are built from the stored snapshots.
        for (const scheduleType of ['Actual', 'Next']) {
            const ofType = tasks.filter(task => task.scheduleType === scheduleType);
            const entries = ofType
                .map(task => endedWeekPages.get(`${task.type}_${task.entity.id}_${scheduleType}`))
                .filter(Boolean);
            if (entries.length === 0) continue;
            const limit = emptyWeekLimit(ofType.length);
            const tooMany = entries.length > limit;
            if (tooMany) {
                console.warn(`⚠️  ${entries.length} ${scheduleType} timetables came back empty after their week ended ` +
                    `(limit ${limit}) - keeping the previous snapshots, no changes reported`);
            }
            for (const entry of entries) {
                try {
                    if (tooMany) keepSnapshot(entry);
                    else await acceptEmptyPage(entry);
                } catch (error) {
                    taskFailed(entry.task, entry.progress, entry.label, error);
                }
            }
        }

        // Remember today's re-check and what is left to retry (written only
        // when it changes: once a day, plus after a failure / its recovery).
        if (!isSeptember) {
            const pending = [...new Set(failedPermanent)].sort();
            const before = [...pendingPermanent].sort();
            if (dailyRefreshDue || stableStringify(pending) !== stableStringify(before)) {
                await refreshRef.set({
                    date: today,
                    checkedAt: dailyRefreshDue ? new Date().toISOString() : (refreshState.checkedAt || null),
                    pending,
                });
            }
        }

        // Step 4: aggregates (S3) from the snapshots in memory — no extra Bakaláři request
        let aggregatesError = null;
        try {
            const generatedAt = new Date().toISOString();
            const snapshotsOf = (type, entities, scheduleType) => entities
                .map(entity => {
                    const snap = latestSnapshots.get(`${type}_${entity.id}_${scheduleType}`);
                    return snap ? { id: entity.id, name: entity.name, lessons: snap.lessons, weekStart: snap.weekStart ?? null } : null;
                })
                .filter(Boolean);

            stats.aggregatesWritten = await writeAggregates(db, {
                changes_Actual: buildChangesAggregate(snapshotsOf('Class', definitions.classes, 'Actual'), { generatedAt }),
                changes_Next: buildChangesAggregate(snapshotsOf('Class', definitions.classes, 'Next'), { generatedAt }),
                freeRooms_Actual: buildFreeRoomsAggregate(snapshotsOf('Room', definitions.rooms, 'Actual'), { generatedAt, hours: raster }),
                freeRooms_Next: buildFreeRoomsAggregate(snapshotsOf('Room', definitions.rooms, 'Next'), { generatedAt, hours: raster }),
            });
            console.log(`📊 Aggregates: ${stats.aggregatesWritten} of 4 updated`);
        } catch (error) {
            // The timetables themselves are saved; a failed summary must not hide that.
            aggregatesError = error.message;
            console.error('❌ Failed to write aggregates:', error.message);
        }

        const status = runStatus(stats, lastTaskError);
        const notRefreshed = stats.errorCount + stats.emptyGuarded;
        const runError = status === 'partial'
            ? `${notRefreshed} of ${stats.totalRequests} timetables not refreshed ` +
                `(${stats.errorCount} errors, ${stats.emptyGuarded} empty pages kept)` +
                (lastTaskError ? `; last error: ${lastTaskError.message}` : '')
            : (lastTaskError ? lastTaskError.message : null);

        // Step 5: Update metadata
        await db.collection('metadata').doc('lastPrefetch').set({
            timestamp: new Date().toISOString(),
            status,
            totalRequests: stats.totalRequests,
            successCount: stats.successCount,
            errorCount: stats.errorCount,
            duration: Date.now() - startTime,
        });

        // Summary
        const duration = ((Date.now() - startTime) / 1000 / 60).toFixed(2);
        console.log(`\n${'='.repeat(60)}`);
        console.log(`${status === 'ok' ? '✅' : status === 'partial' ? '⚠️ ' : '❌'} Prefetch finished (${status}) in ${duration} minutes`);
        console.log(`📊 Success: ${stats.successCount}/${stats.totalRequests}`);
        console.log(`❌ Errors: ${stats.errorCount}/${stats.totalRequests}`);
        console.log(`${'='.repeat(60)}\n`);

        return finish(status, {
            definitionsCount: totalEntitiesFetched,
            ...(aggregatesError ? { aggregatesError } : {}),
            ...(status !== 'ok' && runError ? { error: runError } : {}),
        });

    } catch (error) {
        const status = classifyError(error);
        console.error(`\n❌ Prefetch failed (${status}):`, error.message);
        return finish(status, { error: error.message });
    } finally {
        runtime.retryDelayMs = previousRetryDelay;
    }
}

module.exports = {
    prefetchAllData,
    loginToBakalari,
    fetchTimetableHtml,
    // exported for tests
    assessLoginResponse,
    parseSetCookies,
    fetchWithRetry,
    classifyError,
    runStatus,
    PARTIAL_FAILURE_RATIO,
    requestConfig,
    BakalariLoginError,
    DEFAULT_CONCURRENCY,
    CONCURRENT_REQUESTS,
};

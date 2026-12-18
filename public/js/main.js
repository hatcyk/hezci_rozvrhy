import { initSlideThumbs } from './slide-thumb.js';
import { getMyTimetable } from './my-timetable.js';
import { initDOM, dom } from './dom.js';
import { state, updateState } from './state.js';
import { initTheme, initThemeToggle } from './theme.js';
import { initModalListeners } from './modal.js';
import { loadTimetable, populateValueSelect, showLoadingSkeleton, hideLoadingSkeleton, initTimetableFreshness } from './timetable.js';
import { fetchDefinitions, fetchBackendStatus, holdReadsUntil, cachedDefinitions, cachedTimetable } from './api.js';
import { initCustomDropdown, setDropdownValue, getDropdownValue, refreshDropdownHeartIndicator, syncWhoStatic } from './dropdown.js';
import { buildTeacherAbbreviationMap, shouldAutoSwitchToNextWeek, setPressed } from './utils.js';
import { initSunData } from './suntime.js';
import { initializeFirebase, authenticateWithFirebase, getLastUpdateTime, isFirebaseSdkLoaded, FIREBASE_UNAVAILABLE_MESSAGE, withTimeout, isTimeout, STEP_LIMITS, TIMEOUT_MESSAGE } from './firebase-client.js';
import { registerServiceWorker, initializeMessaging, reconcileLessonReminderToken, initNotificationButton } from './notifications.js';
import { initSettings } from './settings.js';
import { initRefresh } from './refresh.js';
import { loadFavorites } from './favorites.js';
import { initFavoritesModal } from './favorites-modal.js';
import { initLayoutSystem, initResizeListener } from './layout-manager.js';
import { initOfflineDetection, outageBannerText } from './offline.js';
import { initUpdateNotice, showUpdateNotice } from './sw-update.js';
import { initSdkRecovery } from './sdk-recovery.js';
import { parseDeepLinkParams, applyDeepLink } from './deeplink.js';
import { debug } from './debug.js';
import { initNextLessonWidget, refreshNextLessonWidget } from './next-lesson.js';
import { initLessonStatusUpdates } from './lesson-status.js';
import { parseRoute } from './view-route.js';
import { initViewRouter, onViewEnter, onViewReselect, showView, getCurrentView, getViewParams } from './view-router.js';
import { initTimetableTools } from './timetable-tools.js';
import { applyLayout } from './layout-manager.js';
import { initShell, syncScreenFromHistory, backToOverview } from './shell.js';
import { showOverviewSkeleton } from './overview.js';
import { applySavedBackground, initSky } from './sky.js';
import { initInputMode } from './input-mode.js';
import { takeArrivalAtStart, startSiteMove } from './site-move-view.js';

/**
 * Register the views behind the navigation. They are imported on first use:
 * the code is in the same bundle, but nothing of it runs for a user who only
 * ever looks at the timetable.
 */
/**
 * Routing of the views. Registered before the start waits for anything, so a
 * link clicked during the start switches the view without a page reload.
 */
function initViewNavigation() {
    onViewEnter('timetable', async (params, { from } = {}) => {
        // Phones: overview or day, as the history entry says (Back from a day)
        syncScreenFromHistory();
        // Back from another view: re-render and catch up on "now" (not at the
        // start: the saved timetable on screen stays as it is)
        if (from && from !== 'timetable' && state.currentTimetableData && state.currentTimetableData.length) {
            await applyLayout();
            refreshNextLessonWidget();
        }
    });
    // Second tap on the "Rozvrh" tab: from a day back to the overview
    onViewReselect('timetable', () => { backToOverview(); });
    onViewEnter('changes', async (params) => (await import('./changes-view.js')).enterChangesView(params));
    onViewEnter('rooms', async (params) => (await import('./rooms-view.js')).enterRoomsView(params));
    onViewEnter('common', async (params) => (await import('./common-view.js')).enterCommonView(params));
    initViewRouter();
    initSlideThumbs();
}

/** Timetable toolbar (the views are wired by initViewNavigation). */
function initViews() {
    initTimetableTools({ applyLayout });
}

/**
 * Hallway screen (?kiosk=changes): only what the board needs - sign-in for
 * the data API and the service worker for offline start. No messaging, no
 * notification prompts, no favourites, no panels.
 */
async function initKiosk() {
    initDOM();
    initOfflineDetection();
    // Dark board on a TV: less glare in a corridor; not saved as the user's theme
    document.documentElement.setAttribute('data-theme', 'dark');
    try {
        await initializeFirebase(window.firebaseConfig);
        try { await authenticateWithFirebase(); } catch (err) { console.warn('Kiosk: auth failed, using cached data', err?.message || err); }
    } catch (err) {
        console.warn('Kiosk: Firebase unavailable, using cached data', err?.message || err);
    }
    registerServiceWorker().catch(err => console.error('Service Worker registration failed:', err));
    const { startKiosk } = await import('./kiosk.js');
    startKiosk();
}

/**
 * Listen for deep-link messages from the service worker (fallback for browsers
 * where client.navigate isn't available on notification click).
 */
function initServiceWorkerMessages() {
    if (!('serviceWorker' in navigator)) return;
    navigator.serviceWorker.addEventListener('message', (event) => {
        const data = event.data;
        if (data && data.kind === 'deep-link' && data.path) {
            const link = parseDeepLinkParams(new URL(data.path, location.origin).search);
            if (link) applyDeepLink(link).catch(err => console.error('Deep link failed:', err));
        }
    });
}

/**
 * Cleanup old Service Workers (especially sw.js)
 * Prevents duplicate notifications from multiple SW
 */
async function cleanupOldServiceWorkers() {
    try {
        if (!('serviceWorker' in navigator)) {
            return;
        }

        const registrations = await navigator.serviceWorker.getRegistrations();
        let cleanedCount = 0;
        const oldSWs = [];

        for (const registration of registrations) {
            const scriptURL = registration.active?.scriptURL || '';

            // Remove any SW that is NOT firebase-messaging-sw.js
            if (scriptURL && !scriptURL.includes('firebase-messaging-sw.js')) {
                console.log(`🗑️ Cleaning up old Service Worker: ${scriptURL}`);
                oldSWs.push(scriptURL);
                await registration.unregister();
                cleanedCount++;
            }
        }

        if (cleanedCount > 0) {
            console.log(`✅ Cleaned up ${cleanedCount} old Service Worker(s):`, oldSWs);
            console.warn('⚠️ Stránka bude obnovena pro dokončení změn...');

            // Force reload after cleanup to ensure SW changes take effect
            setTimeout(() => {
                console.log('🔄 Reloading aplikace...');
                window.location.reload();
            }, 1000);
        }
    } catch (error) {
        console.error('❌ Failed to cleanup Service Workers:', error);
    }
}

/**
 * Show or hide the "data are stale" banner from /api/status (contract S4:
 * isHealthy + dataAgeMin + lastSuccessAt, lastStatus). An older backend without those
 * fields falls back to the metadata/lastPrefetch timestamp of the server (/api/data/last-update).
 */
async function applyBackendStatus(status) {
    if (!dom.outageBanner) return;
    // A partial prefetch keeps the data "fresh" for a while, but a part of the
    // timetables was not refreshed: say so instead of showing nothing.
    if (status.isHealthy && status.lastStatus !== 'partial') {
        if (!dom.outageBanner.classList.contains('hidden')) console.log('✅ Data are fresh again - hiding outage banner');
        dom.outageBanner.classList.add('hidden');
        return;
    }

    let info = status;
    if (status.dataAgeMin === null && !status.lastSuccessAt) {
        try {
            const lastUpdate = await getLastUpdateTime();
            // ISO 8601 text from /api/data/last-update
            if (lastUpdate && !Number.isNaN(Date.parse(lastUpdate))) {
                info = { ...status, lastSuccessAt: new Date(lastUpdate).toISOString() };
            }
        } catch (error) {
            console.error('Failed to get last update time:', error);
        }
    }
    const textElement = document.getElementById('outageBannerText');
    if (textElement) textElement.textContent = outageBannerText(info);
    dom.outageBanner.classList.remove('hidden');
}

// Type buttons (Třídy / Učitelé / Učebny) are gone in design G: the search
// covers all three kinds (dropdown.js).
function updateTypeButtons() {
    setPressed(dom.typeButtons, btn => btn.dataset.type === state.selectedType);
}

// Schedule type button handlers
function updateScheduleTypeButtons() {
    setPressed(dom.scheduleTypeButtons, btn => btn.dataset.schedule === state.selectedScheduleType);
}

function initScheduleTypeButtons() {
    if (!dom.scheduleTypeButtons) return;

    dom.scheduleTypeButtons.forEach(btn => {
        btn.addEventListener('click', () => {
            updateState('selectedScheduleType', btn.dataset.schedule);
            updateScheduleTypeButtons();
            loadTimetable();
        });
    });
}

// Value select handler (now handled by custom dropdown)
// The custom dropdown will call loadTimetable on selection

/**
 * Firebase SDK + sign-in (contract S1). Never rejects: every step has its own
 * time limit (firebase-client.js), and without Firebase the app still runs
 * on the saved copies (offline fallback).
 */
async function startFirebase() {
    try {
        await initializeFirebase(window.firebaseConfig);
        try {
            await authenticateWithFirebase();
            console.log('Firebase ready!');
        } catch (authErr) {
            console.warn('⚠️ Firebase auth failed — offline fallback mode:', authErr?.message || authErr);
        }
    } catch (initErr) {
        console.warn('⚠️ Firebase init failed — offline fallback mode:', initErr?.message || initErr);
    }
}

function savedSelection() {
    // Můj rozvrh (Nastavení): aplikace se otevře na mé třídě, ne na naposledy prohlíženém rozvrhu
    const my = getMyTimetable();
    if (my) return { type: 'Class', value: my.id };
    try {
        return { type: localStorage.getItem('selectedType'), value: localStorage.getItem('selectedValue') };
    } catch {
        return { type: null, value: null };
    }
}

/**
 * Repeat visit: the saved copy of the last timetable goes on screen at once,
 * before the sign-in and the reads; init() refreshes it in place afterwards.
 * First visit (nothing saved): skeleton of the overview and the layout.
 * @returns {Promise<boolean>} whether the saved timetable is on screen
 */
async function paintSavedTimetable() {
    const { type, value } = savedSelection();
    const definitions = type && value ? cachedDefinitions() : null;
    if (!definitions || !cachedTimetable(type, value, state.selectedScheduleType)) {
        showOverviewSkeleton();
        showLoadingSkeleton();
        return false;
    }
    updateState('definitions', definitions);
    updateState('teacherAbbreviationMap', buildTeacherAbbreviationMap(definitions.teachers || []));
    updateState('selectedType', type);
    updateTypeButtons();
    populateValueSelect();
    setDropdownValue(value);
    await loadTimetable({ early: true });
    return true;
}

// Initialize application
async function init() {
    // The deferred SDK scripts have run by now. Missing after a deploy that the
    // previous worker served: reload once the new worker has taken over.
    const route = parseRoute();
    initSdkRecovery({ sdkLoaded: isFirebaseSdkLoaded, showNotice: () => showUpdateNotice(), unattended: Boolean(route.kiosk) });
    if (route.kiosk) {
        try { await initKiosk(); } catch (e) { console.error('Kiosk initialization error:', e); }
        return;
    }
    // Opened by a notification: the timetable it points to comes first, the notice of a moved address stays a banner
    let fromNotification = false;
    try {
        // Initialize DOM references first
        initDOM();

        // Způsob ovládání (dotyk / klávesnice) pro obrys fokusu: data-input na <html>
        initInputMode();

        // Initialize offline detection early so the banner can show during boot
        initOfflineDetection();

        // Initialize theme
        initTheme();
        initThemeToggle();
        // Animované pozadí: the layers pause in a hidden tab
        initSky();

        // Initialize layout system
        initLayoutSystem();
        initResizeListener();

        // Shell: overview / day screens, toolbar, "⋯" menu, titles
        initShell();

        // Initialize Firebase. Both SDK init and auth require network; if they
        // fail (e.g. offline, Firebase SDK script not in SW cache), the app
        // still boots and falls back to localStorage cache. Reads of the data API
        // wait for the sign-in (contract S1); meanwhile the saved timetable is
        // already on screen.
        console.log('Initializing Firebase...');
        const firebaseReady = holdReadsUntil(startFirebase());

        initModalListeners();
        initCustomDropdown(loadTimetable);
        initViewNavigation();
        // Čerstvá kopie rozvrhu na obrazovce se překreslí sama (B3)
        initTimetableFreshness();

        // A notification deep link opens its own timetable and week; otherwise
        // the saved one, on Friday afternoon already the next week
        const deepLink = parseDeepLinkParams();
        fromNotification = Boolean(deepLink);
        let painted = false;
        // /?view=rooms shows at once: its saved copy first, the fresh data when they come (no wait for the start)
        if (!deepLink && route.view === 'rooms') showView('rooms', route.params, { history: 'replace', focus: false });
        if (!deepLink) {
            if (shouldAutoSwitchToNextWeek() && state.selectedScheduleType === 'actual') {
                console.log('Friday afternoon detected - auto-switching to next week');
                updateState('selectedScheduleType', 'next');
                updateScheduleTypeButtons();
            }
            try { painted = await paintSavedTimetable(); } catch (err) { console.warn('Saved timetable not shown:', err?.message || err); }
        }

        // Before any per-user API call (contract S1)
        await firebaseReady;

        // Cleanup old Service Workers before initializing new ones
        await cleanupOldServiceWorkers();

        // Initialize Service Worker and Notifications
        registerServiceWorker().catch(err => console.error('Service Worker registration failed:', err));
        // Offer a reload when a deploy replaces the version this page runs
        initUpdateNotice();
        initializeMessaging().catch(err => console.error('Firebase Messaging initialization failed:', err));

        // Re-sync the FCM token for users who have lesson reminders enabled but
        // lost (or never saved) their token — and flag the case the modal warns
        // about. Non-blocking; runs after messaging init has had a chance to set up.
        reconcileLessonReminderToken().catch(err => console.error('Reminder token reconcile failed:', err));

        // Initialize sun data (async, doesn't block)
        initSunData().catch(err => console.error('Failed to load sun data:', err));

        // Fetch definitions and check data freshness in parallel. Favourites
        // (an API call) must not hold the timetable up when they hang.
        const [definitions, backendStatus] = await Promise.all([
            fetchDefinitions(),
            fetchBackendStatus(),
            withTimeout(loadFavorites(), STEP_LIMITS.read).catch(() => console.warn('Favourites still loading, continuing without them')),
        ]);

        updateState('definitions', definitions);
        // Class and teacher names arrived just now: a board or common free time already on screen shows them again
        const shownView = getCurrentView();
        if (shownView === 'changes' || shownView === 'common') showView(shownView, getViewParams(), { history: 'none', focus: false });
        // Favourites (search, sidebar) now that the names are known
        refreshDropdownHeartIndicator();

        await applyBackendStatus(backendStatus);

        // Periodically check data freshness (every 2 minutes)
        setInterval(async () => {
            if (document.visibilityState === 'hidden') return; // no point polling a hidden tab
            await applyBackendStatus(await fetchBackendStatus({ fresh: true }));
        }, 2 * 60 * 1000); // Check every 2 minutes

        // Expose state and dom to window for debugging (only in debug mode)
        if (typeof window !== 'undefined' && debug.isEnabled()) {
            window.debugState = state;
            window.debugDom = dom;
        }

        // Build teacher abbreviation map with collision detection
        const abbreviationMap = buildTeacherAbbreviationMap(definitions.teachers || []);
        updateState('teacherAbbreviationMap', abbreviationMap);

        // Populate value select
        populateValueSelect();

        // Initialize event listeners
        initScheduleTypeButtons();
        initNotificationButton();
        initSettings();
        initFavoritesModal();
        initRefresh();
        initNextLessonWidget();
        initLessonStatusUpdates();

        // React to deep-link navigations sent by the SW after this page is loaded
        initServiceWorkerMessages();

        // Views (changes, free rooms, common free time) + timetable toolbar
        initViews();

        // If we were opened from a notification deep link (/?type=...&id=...),
        // honor it instead of the saved/default selection.
        if (deepLink) {
            console.log('🔗 Opening from notification deep link:', deepLink);
            await showView('timetable', {}, { history: 'none', focus: false });
            // Clean the URL so a refresh doesn't re-trigger the deep link. Before
            // the link is applied: on phones it adds the history entry of the
            // day, which must keep its state (Back returns to the overview).
            history.replaceState(null, '', location.pathname);
            await applyDeepLink(deepLink);
            return;
        }

        // /?view=changes|rooms|common (manifest shortcuts, shared links): show
        // that view right away; the saved timetable still loads below so the
        // "Rozvrh" tab is ready when the user switches to it.
        if (getCurrentView() === null) await showView(route.view, route.params, { history: route.view === 'timetable' ? 'none' : 'replace', focus: false });

        // Restore saved selection
        const { type: savedType, value: savedValue } = savedSelection();

        if (savedType && savedValue) {
            updateState('selectedType', savedType);
            updateTypeButtons();
            populateValueSelect();
            setDropdownValue(savedValue);
            // The saved copy on screen is replaced in place by the fresh data
            await loadTimetable({ keepShown: painted });
        } else {
            // Default to class ZL
            updateState('selectedType', 'Class');
            updateTypeButtons();
            populateValueSelect();
            setDropdownValue('ZL');
            await loadTimetable();
        }

    } catch (e) {
        console.error('Initialization error:', e);
        if (dom.errorDiv) {
            // Without the Firebase SDK (blocked script, no connection on first
            // visit) say what to do instead of a generic failure
            dom.errorDiv.textContent = !isFirebaseSdkLoaded() ? FIREBASE_UNAVAILABLE_MESSAGE
                : isTimeout(e) ? TIMEOUT_MESSAGE
                    : 'Nepodařilo se načíst rozvrhy. Zkuste to prosím znovu.';
            dom.errorDiv.classList.remove('hidden');
        }
        // No endless "Načítám…" or skeleton next to the error
        if (dom.valueDropdownLabel && !getDropdownValue()) dom.valueDropdownLabel.textContent = 'Nenačteno';
        syncWhoStatic();
        hideLoadingSkeleton();
        const ov = document.getElementById('overview');
        if (ov && ov.querySelector('.ov-hero--skel')) ov.innerHTML = '';
        // Nothing shown yet: the view of the URL shows its own state (saved copy or error) instead of an empty page
        if (getCurrentView() === null && route.view !== 'timetable') {
            try { await showView(route.view, route.params, { history: 'replace', focus: false }); } catch (viewErr) { console.error('View after failed start:', viewErr); }
        }
    } finally {
        // An address that moved says so, the new one welcomes who came from it
        // (site-move-view.js). After the start, whatever its outcome; never on the hallway screen.
        startSiteMove({ quiet: fromNotification });
    }
}

// Mark the requested view on <html> as soon as the bundle runs - before the
// awaits in init() - so CSS hides the timetable controls of a /?view= link
// instead of flashing them. (Not in the inline <head> script: its CSP hash
// lives in vercel.json, see tools/csp-hashes.js.)
(function markInitialView() {
    // A visitor from the old address: its settings are stored before anything below reads them
    takeArrivalAtStart();
    const route = parseRoute();
    document.documentElement.dataset.view = route.view;
    if (route.kiosk) {
        document.documentElement.dataset.kiosk = route.kiosk;
        document.documentElement.setAttribute('data-theme', 'dark');
    }
    // Animované pozadí (Nastavení → Vzhled): the saved choice. The layers fade in, so a first paint
    // with the still sky does not flash; the kiosk never animates (base.css)
    applySavedBackground();
})();

// Start application when DOM is ready
if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
} else {
    init();
}

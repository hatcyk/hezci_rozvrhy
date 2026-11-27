/**
 * Notifications Core Module
 * Handles FCM initialization, permissions, and token management
 */

import { state, updateState } from './state.js';
import { debug } from './debug.js';
import { showToast } from './toast.js';
import { applyDeepLink } from './deeplink.js';
import { apiFetch } from './api.js';
import { apiError } from './api-error.js';
import { isIOSDevice, isApplePushEndpoint } from './platform.js';
import { deliveryStatus } from './notifications-model.js';

export { deliveryStatus };

let messaging = null;
let fcmToken = null;
let foregroundHandlerBound = false;
/**
 * The save of the watched timetables still on its way to the server. The token
 * waits for it (saveTokenToServer): for a user without a document yet, both
 * /update-preferences and /subscribe create the whole document, and the later
 * one would erase what the earlier one stored, the timetables or the token. The
 * panel sends both in one click ("Sledovat třídu 2.A", notifications-modal.js).
 */
let preferencesInFlight = Promise.resolve();

// Web Push VAPID public key (FCM). Single source of truth for token requests.
const VAPID_KEY = 'BA7vbWhWxiPOE6sZtC9k4FMb2wHt2jNOmt5mo1EGtYhHvkbGraSGmkvAgacQO5IBL1Eu1KM-wJGWyY0z_D7yYL0';

/** True if any watched timetable has a lesson reminder type switched on. */
function hasLessonRemindersEnabled(watchedTimetables) {
    return (watchedTimetables || []).some(t => {
        const r = (t.notificationTypes && t.notificationTypes.reminders) || {};
        return r.next_lesson_room || r.next_lesson_teacher || r.next_lesson_subject;
    });
}

/**
 * Handle a push message that arrives while the app is in the foreground.
 * FCM does NOT show a system notification in this case, so we surface it as an
 * in-app toast. For change notifications the toast deep-links to the timetable.
 */
/**
 * True when this device's push subscription is Apple's (WebKit). The service
 * worker then shows every push as a system notification even in the
 * foreground (WebKit revokes subscriptions whose pushes show nothing), so an
 * in-app toast would duplicate it.
 */
async function serviceWorkerShowsForegroundPushes() {
    try {
        if (!('serviceWorker' in navigator)) return false;
        const reg = await navigator.serviceWorker.getRegistration('/firebase-messaging-sw.js');
        const sub = reg && reg.pushManager ? await reg.pushManager.getSubscription() : null;
        return isApplePushEndpoint(sub && sub.endpoint);
    } catch {
        return false;
    }
}

async function handleForegroundMessage(payload) {
    const d = (payload && payload.data) || {};
    debug.log('📩 Foreground message:', d.type || 'unknown');

    if (await serviceWorkerShowsForegroundPushes()) {
        debug.log('System notification shown by the service worker (WebKit) — no toast');
        return;
    }

    const title = d.title || 'Nová notifikace';
    const body = d.body || '';

    if (d.type === 'timetable_change' && d.timetableType && d.timetableId) {
        const link = {
            type: d.timetableType,
            id: d.timetableId,
            schedule: (d.scheduleType || 'Actual').toLowerCase(),
            day: d.day !== undefined && d.day !== '' ? parseInt(d.day, 10) : null,
            highlight: true,
        };
        showToast({
            title,
            body,
            icon: 'repeat-2',
            variant: 'change',
            onClick: () => applyDeepLink(link).catch(err => debug.error('Deep link failed:', err)),
        });
    } else if (d.type === 'lesson_reminder') {
        showToast({ title, body, icon: 'clock', variant: 'reminder' });
    } else {
        showToast({ title, body, icon: 'bell', variant: 'info' });
    }
}

/**
 * Check if push notifications are supported
 */
export function isNotificationSupported() {
    return 'Notification' in window &&
           'serviceWorker' in navigator &&
           'PushManager' in window;
}

/**
 * Check if user is on iOS
 */
export function isIOS() {
    // iPadOS 13+ Safari pretends to be a Mac; isIOSDevice() catches that too
    return isIOSDevice();
}

/**
 * Check if app is running as standalone (added to homescreen)
 */
export function isStandalone() {
    return window.matchMedia('(display-mode: standalone)').matches ||
           window.navigator.standalone === true;
}

/**
 * Delivery status of this browser right now (notifications-model.js
 * deliveryStatus): on, off, blocked, elsewhere, ios-install, unsupported.
 */
export function currentDeliveryStatus() {
    const supported = isNotificationSupported();
    return deliveryStatus({
        ios: isIOS(),
        standalone: isStandalone(),
        supported,
        permission: supported ? Notification.permission : 'default',
        enabled: !!state.notificationsEnabled,
    });
}

/**
 * Initialize Firebase Messaging
 */
export async function initializeMessaging() {
    try {
        if (typeof firebase === 'undefined' || !firebase || !firebase.messaging) {
            debug.error('Firebase Messaging not available');
            return false;
        }

        messaging = firebase.messaging();

        // Show foreground messages as in-app toasts (FCM stays silent otherwise).
        if (!foregroundHandlerBound) {
            try {
                messaging.onMessage(handleForegroundMessage);
                foregroundHandlerBound = true;
            } catch (err) {
                debug.error('Failed to bind foreground message handler:', err);
            }
        }

        debug.log('✅ Firebase Messaging initialized');
        return true;

    } catch (error) {
        debug.error('Failed to initialize Firebase Messaging:', error);
        return false;
    }
}

/**
 * Register service worker and wait for it to be ready
 * Note: Firebase Messaging requires its own service worker
 */
export async function registerServiceWorker() {
    try {
        if (!('serviceWorker' in navigator)) {
            debug.warn('Service Worker not supported');
            return null;
        }

        // Check if service worker is already registered
        let registration = await navigator.serviceWorker.getRegistration('/firebase-messaging-sw.js');

        if (!registration) {
            // Register Firebase Messaging service worker
            debug.log('📝 Registering Firebase Messaging Service Worker...');
            registration = await navigator.serviceWorker.register('/firebase-messaging-sw.js');
            debug.log('✅ Service Worker registered:', registration.scope);
        } else {
            debug.log('✅ Service Worker already registered:', registration.scope);
        }

        // Wait for service worker to be ready
        await navigator.serviceWorker.ready;
        debug.log('✅ Service Worker is ready');

        return registration;

    } catch (error) {
        debug.error('❌ Service Worker registration failed:', error);
        throw error;
    }
}

/**
 * Request notification permission and get FCM token
 */
export async function requestNotificationPermission() {
    try {
        if (!isNotificationSupported()) {
            throw new Error('Push notifications are not supported in this browser');
        }

        // Check if iOS and not standalone
        if (isIOS() && !isStandalone()) {
            throw new Error('IOS_NOT_STANDALONE');
        }

        // Ask for permission FIRST, before anything is awaited.
        //
        // Browsers only show the prompt while the click that started this still
        // counts as user activation, and every await spends it. Registering the
        // service worker here first meant Firefox-based browsers (Zen included)
        // never prompted at all and resolved straight to 'default', which this
        // function then reported as a denial - people saw "permission denied"
        // without ever being asked.
        debug.log('🔔 Requesting notification permission...');
        const permission = await Notification.requestPermission();

        if (permission !== 'granted') {
            // 'denied' = blocked for this site, only the user can undo it in the
            // browser; 'default' = the prompt was dismissed, retrying works.
            throw new Error(permission === 'denied' ? 'PERMISSION_BLOCKED' : 'PERMISSION_DISMISSED');
        }

        debug.log('✅ Notification permission granted');

        // Now the slow part: FCM needs its service worker registered and active
        // before a token can be issued.
        debug.log('🔄 Registering Service Worker...');
        await registerServiceWorker();
        await new Promise(resolve => setTimeout(resolve, 500));

        // Initialize Firebase Messaging
        if (!messaging) {
            debug.log('🔄 Initializing Firebase Messaging...');
            await initializeMessaging();
        }

        // Get FCM token
        debug.log('🔄 Getting FCM token...');
        fcmToken = await messaging.getToken({ vapidKey: VAPID_KEY });

        if (!fcmToken) {
            throw new Error('Failed to get FCM token');
        }

        debug.log('✅ FCM token obtained:', fcmToken.substring(0, 20) + '...');

        // Save token to server
        await saveTokenToServer(fcmToken);

        // Update state
        updateState('notificationsEnabled', true);

        return fcmToken;

    } catch (error) {
        debug.error('❌ Failed to request notification permission:', error);
        throw error;
    }
}

/**
 * Save FCM token to server
 */
async function saveTokenToServer(token) {
    try {
        await preferencesInFlight;
        // Authenticated call (contract S1): the server checks the ID token
        const response = await apiFetch((userId) => ['/api/fcm/subscribe', {
            method: 'POST',
            body: JSON.stringify({ userId, token })
        }]);

        if (!response.ok) {
            throw await apiError(response, 'Server zapnutí upozornění neuložil. Zkuste to prosím znovu.');
        }

        debug.log('✅ FCM token saved to server');

    } catch (error) {
        debug.error('Failed to save token:', error);
        throw error;
    }
}

/**
 * Turn notifications off.
 *
 * The server is always told, even when this browser session never loaded its own
 * FCM token (fcmToken is only set after enabling or a silent re-registration).
 * Skipping that call used to leave the token stored, so the next preference load
 * reported notifications as ON again and they came back by themselves.
 */
export async function disableNotifications() {
    const hasUser = !!localStorage.getItem('userId');

    // Stop this device from receiving pushes at all. Best effort: the token is
    // not always available and deleteToken can fail offline.
    try {
        if (!messaging) await initializeMessaging();
        if (messaging && typeof Notification !== 'undefined' && Notification.permission === 'granted') {
            await messaging.deleteToken();
        }
    } catch (error) {
        debug.warn('Could not delete the FCM token on this device:', error);
    }

    fcmToken = null;
    updateState('notificationsEnabled', false);

    if (!hasUser) return;

    // No token in the body → the server clears every token of this user and
    // records that notifications are off.
    const response = await apiFetch((userId) => ['/api/fcm/unsubscribe', {
        method: 'POST',
        body: JSON.stringify({ userId })
    }]);

    if (!response.ok) {
        throw await apiError(response, `Server vypnutí upozornění neuložil (chyba ${response.status}). Zkuste to prosím znovu.`);
    }

    debug.log('✅ Notifications disabled');
}

/**
 * Load watched timetables and notification state from server
 */
export async function loadNotificationPreferences() {
    try {
        if (!localStorage.getItem('userId')) return null;

        const response = await apiFetch((userId) => [`/api/fcm/preferences/${encodeURIComponent(userId)}`]);

        if (!response.ok) {
            throw await apiError(response, 'Nastavení upozornění se nepodařilo načíst.');
        }

        const data = await response.json();

        // Migrate watchedTimetables: ensure all have groupFilters and notificationTypes
        const watchedTimetables = data.watchedTimetables || [];
        let needsSave = false;

        watchedTimetables.forEach(timetable => {
            // Migrate groupFilters
            if (!timetable.groupFilters) {
                // Migrate from old single groupFilter to array
                const oldFilter = timetable.groupFilter || 'all';
                timetable.groupFilters = [oldFilter];
                needsSave = true;
            }

            // Ensure notificationTypes exist
            if (!timetable.notificationTypes) {
                timetable.notificationTypes = {
                    changes: {
                        lesson_removed: true,
                        substitution: true,
                        room_change: true,
                        lesson_added: false,
                        subject_change: false
                    },
                    reminders: {
                        next_lesson_room: false,
                        next_lesson_teacher: false,
                        next_lesson_subject: false
                    }
                };
                needsSave = true;
            }
        });

        // Save migrated data back to server
        if (needsSave) {
            debug.log('⚙️ Migrating old preferences format...');
            await saveWatchedTimetables(watchedTimetables);
            debug.log('✅ Migration complete');
        }

        // Update state. The switch follows the user's stored choice, not merely
        // whether a token happens to be on file.
        const enabled = data.notificationsEnabled ?? data.hasTokens ?? false;
        updateState('watchedTimetables', watchedTimetables);
        updateState('notificationsEnabled', enabled);

        debug.log(`✅ Loaded preferences - Watched: ${watchedTimetables.length}, Notifications: ${enabled ? 'ON' : 'OFF'}`);

        return data;

    } catch (error) {
        debug.error('Failed to load preferences:', error);
        return null;
    }
}

/**
 * Refresh the FCM token and re-save it to the server WITHOUT prompting.
 * Only runs when permission is already 'granted' (so it never shows a dialog).
 * Used to recover users whose token was never saved or has since expired/been
 * pruned, while they still have notification permission from a previous session.
 * @returns {Promise<{ok: boolean, reason?: string}>}
 */
export async function ensureTokenRegistered() {
    // Never resurrect a subscription the user switched off.
    if (state.notificationsEnabled === false) return { ok: false, reason: 'disabled_by_user' };
    if (!isNotificationSupported()) return { ok: false, reason: 'unsupported' };
    if (isIOS() && !isStandalone()) return { ok: false, reason: 'ios_not_standalone' };
    if (Notification.permission !== 'granted') return { ok: false, reason: 'no_permission' };

    try {
        await registerServiceWorker();
        if (!messaging) await initializeMessaging();

        const token = await messaging.getToken({ vapidKey: VAPID_KEY });
        if (!token) return { ok: false, reason: 'no_token' };

        fcmToken = token;
        await saveTokenToServer(token);
        updateState('notificationsEnabled', true);
        debug.log('✅ FCM token re-registered (silent)');
        return { ok: true };
    } catch (error) {
        debug.error('Silent token re-registration failed:', error);
        return { ok: false, reason: 'error' };
    }
}

let startupPreferences = null;

/**
 * Preferences at app start: the token reconcile and the bell both need them,
 * one request serves both. Later reads (opening the sheet) ask the server again.
 */
export function loadStartupNotificationPreferences() {
    if (!startupPreferences) startupPreferences = loadNotificationPreferences();
    return startupPreferences;
}

/**
 * Boot-time reconcile. A user with notifications on but no token stored on the
 * server gets the token registered again (see below). Beyond that, lesson
 * reminders can be enabled in preferences
 * independently of having a valid FCM token, so a user can have reminders ON
 * with no deliverable token (registration never finished, token expired, or was
 * pruned). This re-syncs the token silently when possible and otherwise flags
 * the mismatch so the notification modal can warn the user.
 *
 * Reads preferences from the server (also refreshes state.watchedTimetables).
 * Safe to call on every app load; no-ops quickly when reminders aren't enabled.
 */
export async function reconcileLessonReminderToken() {
    try {
        const data = await loadStartupNotificationPreferences();
        if (!data) return;

        // The user switched notifications off; leave them off. Reminders staying
        // enabled in preferences is fine - the modal warns they cannot arrive.
        if (!state.notificationsEnabled) {
            updateState('remindersNeedAttention', hasLessonRemindersEnabled(state.watchedTimetables));
            return;
        }

        const remindersOn = hasLessonRemindersEnabled(state.watchedTimetables);
        if (!remindersOn) {
            // Notifications are on, but the server holds no token of any device:
            // it was pruned as dead, or the settings were just moved from a 1.x
            // ID (device tokens are not moved with them). Register this
            // browser's token again - silently, only with permission already
            // granted - so change notifications keep arriving.
            if (data.hasTokens === false) await ensureTokenRegistered();
            updateState('remindersNeedAttention', false);
            return;
        }

        // Reminders are on. If the browser already has permission, silently make
        // sure a fresh token is on the server (recovers tokenless users).
        if (isNotificationSupported() && !(isIOS() && !isStandalone()) &&
            Notification.permission === 'granted') {
            const result = await ensureTokenRegistered();
            updateState('remindersNeedAttention', !result.ok);
            return;
        }

        // Reminders on but we can't deliver (no permission / unsupported / iOS
        // not installed) → surface a warning the user can act on.
        updateState('remindersNeedAttention', true);
        debug.warn('⚠️ Lesson reminders enabled but notifications are not deliverable');
    } catch (error) {
        debug.error('reconcileLessonReminderToken failed:', error);
    }
}

/**
 * Save watched timetables to server. Does not touch state.watchedTimetables:
 * the caller puts the list there first (notifications-modal.js commit()).
 */
export function saveWatchedTimetables(timetables) {
    const request = sendWatchedTimetables(timetables);
    preferencesInFlight = request.catch(() => {});
    return request;
}

async function sendWatchedTimetables(timetables) {
    try {
        const response = await apiFetch((userId) => ['/api/fcm/update-preferences', {
            method: 'POST',
            body: JSON.stringify({ userId, watchedTimetables: timetables })
        }]);

        if (!response.ok) {
            throw await apiError(response, 'Server změnu neuložil. Zkuste to prosím znovu.');
        }

        // The caller already shows the list (the panel saves a moment later); setting
        // it here again would undo a newer change made while this request was out.
        debug.log('✅ Watched timetables saved');

    } catch (error) {
        debug.error('Failed to save watched timetables:', error);
        throw error;
    }
}

/**
 * Toast for a change of the notification settings that did not reach the
 * server (limit, outage, offline). The caller puts the switch back.
 * @param {Error & { status?: number }} error
 */
export function reportUnsavedChange(error) {
    showToast({
        title: 'Změna nastavení upozornění se neuložila.',
        // Our API errors carry a Czech message; a failed fetch says "Failed to fetch"
        body: error && error.status ? error.message : 'Zkontrolujte připojení a zkuste to znovu.',
        icon: 'triangle-alert',
        timeout: 9000,
    });
}


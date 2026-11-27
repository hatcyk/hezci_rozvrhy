/**
 * Notifications Module - Main Entry Point
 * Re-exports all notification functionality from submodules
 */

// Core functionality
export {
    isNotificationSupported,
    initializeMessaging,
    registerServiceWorker,
    requestNotificationPermission,
    disableNotifications,
    loadNotificationPreferences,
    ensureTokenRegistered,
    reconcileLessonReminderToken,
    saveWatchedTimetables
} from './notifications-core.js';

// Panel Upozornění (notifications-modal.js; kroky v notifications-view.js, data v notifications-model.js)
export {
    updateNotificationBellUI,
    showNotificationModal,
    closeNotificationModal,
    initNotificationButton
} from './notifications-modal.js';

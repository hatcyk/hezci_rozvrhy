// DOM element references
export const dom = {
    typeButtons: null,
    scheduleTypeButtons: null,
    valueDropdown: null,
    valueDropdownTrigger: null,
    valueDropdownLabel: null,
    valueDropdownMenu: null,
    timetableGrid: null,
    errorDiv: null,
    offlineBanner: null,
    outageBanner: null,
    daySelector: null,
    themeToggle: null,
    refreshBtn: null,
    lessonModal: null,
    modalClose: null,
    notificationBell: null,
    notificationModal: null,
    notificationModalClose: null
};

// Initialize DOM references
export function initDOM() {
    dom.typeButtons = document.querySelectorAll('.type-btn');
    dom.scheduleTypeButtons = document.querySelectorAll('.schedule-type-btn');
    // Hledání (dropdown.js): pole a výsledky v postranním panelu / v panelu na mobilu
    dom.valueDropdown = document.getElementById('searchBox');
    dom.valueDropdownTrigger = document.getElementById('valueDropdownTrigger');
    dom.valueDropdownLabel = document.getElementById('valueDropdownLabel');
    dom.valueDropdownMenu = document.getElementById('searchResults');
    dom.timetableGrid = document.getElementById('timetable');
    dom.errorDiv = document.getElementById('error');
    dom.offlineBanner = document.getElementById('offlineBanner');
    dom.outageBanner = document.getElementById('outageBanner');
    dom.daySelector = document.getElementById('daySelector');
    dom.themeToggle = document.getElementById('themeToggle');
    dom.refreshBtn = document.getElementById('refreshBtn');
    dom.lessonModal = document.getElementById('lessonModal');
    dom.modalClose = document.getElementById('modalClose');
    dom.notificationBell = document.getElementById('notificationBell');
    dom.notificationModal = document.getElementById('notificationModal');
    dom.notificationModalClose = document.getElementById('notificationModalClose');

    // Check if modal elements exist
    if (!dom.lessonModal || !dom.modalClose) {
        console.error('Modal elements not found!');
    }
}

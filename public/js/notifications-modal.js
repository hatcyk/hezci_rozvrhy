/**
 * Panel Upozornění (návrh G, koncept A z mock-upozorneni/NAVRH.md).
 *
 * Tři kroky v jednom <dialog> (#notificationModal):
 *  - seznam: stav doručení nahoře slovem i ikonou s návodem pro daný problém,
 *    karty sledovaných rozvrhů (jedna karta = tento i příští týden), „Přidat rozvrh“;
 *  - přidat: stejné hledání jako „Vybrat rozvrh“ (komponenta z dropdown.js);
 *  - detail: druhy změn, připomínka 5 minut předem, skupiny, příští týden.
 *
 * Fokus: krok „přidat“ dá fokus do pole, detail na svůj nadpis, Zpět i Esc
 * vrátí fokus na kartu nebo tlačítko, ze kterého uživatel přišel; Esc na
 * seznamu panel zavře (bottom-sheet.js) a fokus se vrátí na spouštěč.
 *
 * Ukládání: změna se ukáže hned a na server jde po chvíli (SAVE_DELAY), takže
 * rychlé přepínání je jeden zápis (limit 60 zápisů za 10 min, routes/fcm.js).
 * Když server změnu neuloží, panel se vrátí k uloženému stavu a toast řekne proč.
 * API serveru se nemění (notifications-model.js).
 */

import { state, updateState } from './state.js';
import { dom } from './dom.js';
import {
    currentDeliveryStatus, isStandalone, requestNotificationPermission, disableNotifications,
    loadNotificationPreferences, loadStartupNotificationPreferences, saveWatchedTimetables,
    reportUnsavedChange, ensureTokenRegistered,
} from './notifications-core.js';
import {
    cardsFrom, timetableKey, addCard, removeCard, setChange, setReminder, setNextWeek, setGroups,
    toggleGroup, summary, timetableLabel, WATCHABLE_TYPES, CHANGE_TYPES,
} from './notifications-model.js';
import {
    listHtml, addHtml, pickRowHtml, detailHtml, reminderExtraHtml, groupsHtml,
    ADD_HINT, ADD_TEXTS, BELL_WORD, MENU_WORD,
} from './notifications-view.js';
import { loadGroups, knownGroups } from './notifications-preferences.js';
import { createTimetableSearch, getDropdownValue, findItem } from './dropdown.js';
import { debug } from './debug.js';
import { openBottomSheet, closeBottomSheet } from './bottom-sheet.js';
import { showToast } from './toast.js';
import { devicePlatform } from './platform.js';
import { esc } from './utils.js';

/** Odložené uložení (ms): rychlé přepínání se sloučí do jednoho zápisu. */
const SAVE_DELAY = 400;

const $ = (id) => document.getElementById(id);
const sheet = () => dom.notificationModal || $('notificationModal');
const isOpen = () => !!sheet()?.open;

/**
 * Error/info messages used to be alert(): it blocks the page, steals focus and
 * on iOS standalone apps looks like a system error. A toast is announced by
 * screen readers (role="status") and does not interrupt.
 */
function notify(title, body = '', icon = 'triangle-alert') {
    showToast({ title, body, icon, variant: 'info', timeout: 9000, returnFocus: toastFocusBack });
}

/**
 * Toast panelu se zavřel s fokusem a prvek, odkud do něj fokus přišel, mezitím
 * zmizel (překreslení): fokus na „Přidat rozvrh“, jinak na nadpis panelu.
 */
function toastFocusBack() {
    return isOpen() ? $('notifAdd') || $('notifPick') || $('notifModalTitle') : null;
}

/* ── stav panelu ───────────────────────────────────────────────────────── */

const view = {
    step: 'list',     // 'list' | 'add' | 'detail'
    key: null,        // karta v detailu
    from: null,       // kam vrátit fokus po návratu na seznam (selektor)
    newKey: null,     // právě přidaná karta (zvýraznění)
};
let busy = '';        // '' | 'enabling' | 'disabling'
let search = null;    // komponenta hledání v kroku „přidat“
let searchOpts = null; // její nastavení: řádky a první skupina podle toho, co se teď sleduje
let searchKeys = '';  // sledované rozvrhy, se kterými se výsledky hledání naposledy vykreslily
let confirmed = null; // seznam, který má (podle posledního úspěchu) uložený server
let saveTimer = null;
let local = null;     // poslední seznam z panelu (commit nebo vrácení po chybě)
let edits = 0;        // počet změn od otevření panelu (načtení ze serveru je nepřepíše)
let loadSeq = 0;

const cardSel = (key) => `.ntf-card[data-key="${CSS.escape(key)}"]`;
const cards = () => cardsFrom(state.watchedTimetables);
const cardOf = (key) => cards().find(c => c.key === key) || null;

/** Rozvrh otevřený v aplikaci, pokud ho panel umí nabídnout ke sledování. */
function openItem() {
    const type = state.selectedType;
    const id = getDropdownValue();
    if (!id || !WATCHABLE_TYPES.includes(type)) return null;
    const item = findItem(type, id);
    return item ? { type, id, name: item.name } : null;
}

/** Jméno rozvrhu: uložené, jinak z definic, jinak id. */
function withName(card) {
    if (card.name) return card;
    const item = findItem(card.type, card.id);
    return item ? { ...card, name: item.name } : card;
}

const allGroupsOf = (key) => {
    const c = cardOf(key);
    const g = c && knownGroups(c.type, c.id);
    return g && g.state === 'ready' ? g.all : null;
};

function announce(text) {
    const live = $('notifLive');
    if (!live) return;
    live.textContent = '';
    setTimeout(() => { live.textContent = text; }, 60);
}

/* ── vykreslení ────────────────────────────────────────────────────────── */

/** Selektor prvku s fokusem, aby ho šlo po překreslení vrátit. */
function focusSelector(el) {
    const root = sheet();
    if (!el || !root || !root.contains(el)) return null;
    if (el.id) return `#${CSS.escape(el.id)}`;
    if (el.dataset.key) return cardSel(el.dataset.key);
    if (el.dataset.group) return `.ntf-chip[data-group="${CSS.escape(el.dataset.group)}"]`;
    if (el.classList.contains('sr-pick')) return `.sr-pick[data-type="${CSS.escape(el.dataset.type)}"][data-id="${CSS.escape(el.dataset.id)}"]`;
    return null;
}

function placeFocus(target, { keepScroll = false, fallback = '#notifModalTitle' } = {}) {
    const root = sheet();
    if (!root) return;
    const el = (target && root.querySelector(target)) || root.querySelector(fallback);
    if (el) el.focus({ preventScroll: keepScroll });
}

/**
 * Překreslí aktuální krok.
 * @param {{ focus?: string|null, keepFocus?: boolean, keepScroll?: boolean, animate?: boolean }} [opts]
 */
function render({ focus = null, keepFocus = false, keepScroll = false, animate = false } = {}) {
    const step = $('notifStep');
    const body = $('notifBody');
    if (!step || !body) return;
    const shown = step.dataset.step;
    const keep = keepFocus ? focusSelector(document.activeElement) : null;
    const scroll = body.scrollTop;
    const status = currentDeliveryStatus();
    const list = cards().map(withName);

    let card = null;
    if (view.step === 'detail') {
        card = list.find(c => c.key === view.key) || null;
        if (!card) { view.step = 'list'; view.key = null; }
    }

    const title = $('notifModalTitle');
    const back = $('notifBack');
    if (title) title.textContent = view.step === 'add' ? 'Přidat rozvrh' : card ? timetableLabel(card) : 'Upozornění';
    if (back) back.hidden = view.step === 'list';
    const extras = $('notifListExtras');
    if (extras) extras.hidden = view.step !== 'list';
    step.dataset.step = view.step;
    step.classList.remove('is-entering');
    if (animate) {
        void step.offsetWidth; // animace nového kroku znovu od začátku
        step.classList.add('is-entering');
    }

    if (view.step === 'list') {
        step.innerHTML = listHtml({
            status, cards: list, openItem: openItem(), newKey: view.newKey, busy,
            permission: typeof Notification !== 'undefined' ? Notification.permission : 'default',
            platform: devicePlatform(), standalone: isStandalone(),
            aggregatedOf: (c) => { const g = knownGroups(c.type, c.id); return g && g.state === 'ready' ? g.aggregated : null; },
        });
        search = null;
    } else if (view.step === 'add') {
        // Překreslení bez přechodu mezi kroky (odpověď serveru, konec zapínání, změna
        // oprávnění) pole nepřestaví: rozepsaný dotaz, kurzor i fokus zůstanou a výsledky
        // se obnoví, jen když se změnilo, co sledujete
        if (shown !== 'add' || !search || !$('notifSearch')) {
            step.innerHTML = addHtml();
            mountSearch();
        } else if (searchKeys !== watchedKeys()) {
            renderSearch();
        }
    } else {
        const others = list.filter(o => o.key !== card.key && o.reminder);
        step.innerHTML = detailHtml(card, { status, others, groups: knownGroups(card.type, card.id) || { state: 'loading' } });
        search = null;
        if (card.type === 'Class') fillGroups(card);
    }

    body.scrollTop = keepScroll ? scroll : 0;
    const target = focus || keep;
    if (target) placeFocus(target, { keepScroll });
    syncChrome(status);
}

/** Skupiny třídy v detailu: načtou se jednou, pak se jen překreslí čipy. */
async function fillGroups(card) {
    if (knownGroups(card.type, card.id)) return;
    const result = await loadGroups(card.type, card.id);
    if (!isOpen() || view.step !== 'detail' || view.key !== card.key) return;
    const box = $('notifGroups');
    if (!box) return;
    const had = focusSelector(document.activeElement);
    const current = cardOf(card.key);
    if (current) box.innerHTML = groupsHtml(current, result);
    if (had) placeFocus(had, { keepScroll: true });
}

/** Shrnutí karet tříd s vybranými skupinami: „všechny vyjmenované“ se pak nehlásí jako omezení. */
async function loadSummaryGroups() {
    const pending = cards().filter(c => c.type === 'Class' && c.groups.length && !knownGroups(c.type, c.id));
    if (!pending.length) return;
    await Promise.all(pending.map(c => loadGroups(c.type, c.id)));
    if (isOpen() && view.step === 'list') render({ keepFocus: true, keepScroll: true });
}

/* ── hledání v kroku „přidat“ ──────────────────────────────────────────── */

const watchedKeys = () => cards().map(c => c.key).join('|');

function mountSearch() {
    const input = $('notifSearch');
    const results = $('notifResults');
    if (!input || !results) return;
    searchOpts = {
        input, results, status: $('notifSearchStatus'),
        types: WATCHABLE_TYPES,
        idPrefix: 'notif-sr-',
        hint: () => ADD_HINT,
        texts: ADD_TEXTS,
    };
    search = createTimetableSearch(searchOpts);
    input.addEventListener('input', renderSearch);
    input.addEventListener('keydown', search.onInputKeydown);
    results.addEventListener('keydown', search.onResultsKeydown);
    renderSearch();
}

/** Výsledky hledání podle toho, co se teď sleduje („sledujete“ u řádku, otevřený rozvrh nahoře). */
function renderSearch() {
    if (!search) return;
    const watched = new Set(cards().map(c => c.key));
    const open = openItem();
    searchKeys = [...watched].join('|');
    // komponenta čte nastavení při každém vykreslení (searchResultsHtml)
    searchOpts.row = (item) => pickRowHtml(item, { watched: watched.has(timetableKey(item)) });
    searchOpts.lead = open && !watched.has(timetableKey(open)) ? [{ id: 'open', title: 'Otevřený rozvrh', items: [open] }] : [];
    search.render();
}

/* ── přechody mezi kroky ───────────────────────────────────────────────── */

function goList({ focus = null } = {}) {
    const from = view.from;
    view.step = 'list';
    view.key = null;
    view.from = null;
    render({ focus: focus || from || '#notifModalTitle', animate: true });
}

function goAdd(from) {
    view.step = 'add';
    view.from = from;
    view.newKey = null;
    render({ focus: '#notifSearch', animate: true });
}

function goDetail(key) {
    view.step = 'detail';
    view.key = key;
    view.from = cardSel(key);
    view.newKey = null;
    render({ focus: '#notifModalTitle', animate: true });
}

/* ── ukládání ──────────────────────────────────────────────────────────── */

/**
 * Nový seznam sledovaných rozvrhů: hned do stavu a na obrazovku, na server po chvíli.
 * @param {Array} next
 * @param {{ delay?: number }} [opts]
 */
function commit(next, { delay = SAVE_DELAY } = {}) {
    if (confirmed === null) confirmed = state.watchedTimetables;
    edits++;
    local = next;
    updateState('watchedTimetables', next);
    clearTimeout(saveTimer);
    saveTimer = setTimeout(flush, delay);
}

async function flush() {
    clearTimeout(saveTimer);
    saveTimer = null;
    const sent = state.watchedTimetables;
    try {
        await saveWatchedTimetables(sent);
        confirmed = sent;
        debug.log('Watched timetables saved:', sent.length);
    } catch (error) {
        debug.error('Failed to save watched timetables:', error);
        reportUnsavedChange(error);
        // Zpět k tomu, co má server, pokud mezitím nepřišla novější změna (ta pošle celý seznam znovu)
        if (state.watchedTimetables !== sent) return;
        local = confirmed || [];
        updateState('watchedTimetables', local);
        if (isOpen()) render({ keepFocus: true, keepScroll: true });
        syncChrome();
    }
}

/* ── zapnutí / vypnutí ─────────────────────────────────────────────────── */

/**
 * Zapne upozornění na tomto zařízení. Volat přímo z kliknutí:
 * requestNotificationPermission() se zeptá na oprávnění ještě před prvním
 * await, jinak Firefox (Zen) dotaz nezobrazí (notifications-core.js).
 * @returns {Promise<boolean>} povedlo se
 */
function enable() {
    if (busy) return Promise.resolve(false);
    busy = 'enabling';
    const asking = requestNotificationPermission();
    if (isOpen()) render({ keepFocus: true, keepScroll: true });
    return asking.then(() => {
        announce('Upozornění zapnuta. Chodí do tohoto prohlížeče.');
        return true;
    }, (error) => {
        if (error.message === 'IOS_NOT_STANDALONE') {
            announce('Na iPhonu fungují upozornění jen z aplikace na ploše. Návod je nahoře v panelu.');
        } else if (error.message === 'PERMISSION_BLOCKED') {
            announce('Prohlížeč upozornění zablokoval. Návod, jak je povolit, je nahoře v panelu.');
        } else if (error.message === 'PERMISSION_DISMISSED') {
            notify('Upozornění nebyla povolena.', 'Zkuste to prosím znovu a v dotazu prohlížeče zvolte Povolit.');
        } else {
            notify('Nepodařilo se zapnout upozornění.', error.message);
        }
        return false;
    }).finally(() => {
        busy = '';
        if (isOpen()) render({ keepFocus: true, keepScroll: true });
        syncChrome();
    });
}

async function disable() {
    if (busy) return;
    busy = 'disabling';
    render({ keepFocus: true, keepScroll: true });
    try {
        await disableNotifications();
        announce('Upozornění vypnuta. Sledované rozvrhy zůstávají.');
    } catch (error) {
        // Vypnuto se ukáže, jen když to server potvrdil; jinak skutečný stav ze serveru
        notify('Nepodařilo se vypnout upozornění.', error.message);
        await loadNotificationPreferences();
    } finally {
        busy = '';
        if (isOpen()) render({ keepFocus: true, keepScroll: true });
        syncChrome();
    }
}

/** Hlášení po kontrole oprávnění („Zkontrolovat znovu“ i změna v nastavení prohlížeče). */
const RECHECK_WORD = {
    blocked: 'Pořád blokováno. Povolte upozornění podle návodu a zkuste to znovu.',
    on: 'Povoleno, upozornění jsou zapnutá.',
    off: 'Povoleno. Upozornění zapnete přepínačem Posílat upozornění.',
    elsewhere: 'Blokování je zrušené. Upozornění povolíte tlačítkem Povolit tady.',
};

/**
 * Povoleno a na serveru zapnuto: token tohoto prohlížeče tiše zaregistrovat.
 * Prohlížeč při odebrání oprávnění odběr ruší, takže starý token na serveru už nedoručí.
 * @returns {Promise<string>} stav doručení potom
 */
async function registerIfOn(why) {
    if (currentDeliveryStatus() !== 'on') return currentDeliveryStatus();
    const result = await ensureTokenRegistered();
    if (!result.ok) debug.warn(`Token not registered after ${why}:`, result.reason);
    return currentDeliveryStatus();
}

/** „Zkontrolovat znovu“ po povolení v nastavení prohlížeče. */
async function recheck() {
    const status = await registerIfOn('recheck');
    const word = RECHECK_WORD[status] || '';
    render({ focus: status === 'blocked' ? '#notifRecheck' : status === 'off' ? '#notifMaster' : status === 'elsewhere' ? '#notifHere' : '#notifModalTitle', keepScroll: status === 'blocked' });
    if (word) announce(word);
}

/**
 * Oprávnění změněné v nastavení prohlížeče, panel otevřený i zavřený (Chrome pošle
 * „change“): stav v panelu i na zvonku hned, a po povolení totéž co „Zkontrolovat
 * znovu“, tedy token na server a hlášení. Fokus se nepřesouvá, uživatel byl jinde.
 */
async function onPermissionChange() {
    syncChrome();
    if (isOpen()) render({ keepFocus: true, keepScroll: true });
    // Zapínání (dotaz z panelu) token ukládá samo
    if (busy || typeof Notification === 'undefined' || Notification.permission !== 'granted') return;
    const status = await registerIfOn('permission change');
    syncChrome();
    if (!isOpen()) return;
    render({ keepFocus: true, keepScroll: true });
    if (status === 'on' || status === 'off') announce(RECHECK_WORD[status]);
}

/* ── akce na kartách ───────────────────────────────────────────────────── */

/**
 * Začít sledovat rozvrh. U prvního rozvrhu se rovnou zapnou upozornění
 * (dotaz na oprávnění musí přijít ve stejném kliknutí).
 */
function addTimetable(item) {
    const key = timetableKey(item);
    if (cardOf(key)) { goDetail(key); return; }
    const status = currentDeliveryStatus();
    const first = !cards().length;
    commit(addCard(state.watchedTimetables, item), { delay: 0 });
    view.step = 'list';
    view.key = null;
    view.from = null;
    view.newKey = key;
    // Bez await mezi kliknutím a dotazem prohlížeče (jinak by se Firefox nezeptal)
    if (first && (status === 'off' || status === 'elsewhere')) enable();
    render({ focus: cardSel(key), animate: true });
    const card = withName(cardOf(key) || { ...item, key });
    const what = card.changes ? summary(card) : '';
    showToast({
        title: `Sledujete: ${timetableLabel(card)}`,
        body: what ? `Hlídáme: ${what.charAt(0).toLocaleLowerCase('cs')}${what.slice(1)}.` : '',
        icon: 'circle-check',
        timeout: 8000,
        returnFocus: toastFocusBack,
        action: {
            label: 'Vrátit',
            onClick: () => {
                commit(removeCard(state.watchedTimetables, key), { delay: 0 });
                view.newKey = null;
                if (isOpen() && view.step === 'list') render({ focus: '#notifAdd, #notifPick' });
                announce(`Vráceno, ${timetableLabel(card)} nesledujete.`);
            },
        },
    });
}

function removeTimetable(key) {
    const card = cardOf(key);
    if (!card) return;
    const removed = card.entries;
    const at = state.watchedTimetables.indexOf(removed[0]);
    const label = timetableLabel(withName(card));
    commit(removeCard(state.watchedTimetables, key), { delay: 0 });
    view.step = 'list';
    view.key = null;
    view.from = null;
    render({ focus: '#notifAdd, #notifPick', animate: true });
    showToast({
        title: `${label} už nesledujete.`,
        icon: 'circle-check',
        timeout: 8000,
        returnFocus: toastFocusBack,
        action: {
            label: 'Vrátit',
            onClick: () => {
                if (cardOf(key)) return;
                const list = [...state.watchedTimetables];
                list.splice(Math.max(0, Math.min(at, list.length)), 0, ...removed);
                commit(list, { delay: 0 });
                if (isOpen() && view.step === 'list') render({ focus: cardSel(key) });
                announce(`Vráceno, ${label} zase sledujete.`);
            },
        },
    });
}

/** Přepínače v detailu: bez překreslení celého kroku (fokus i čtečka zůstanou na místě). */
function onDetailSwitch(input) {
    const key = view.key;
    const card = cardOf(key);
    if (!card) return;
    const opts = { allGroups: allGroupsOf(key) };
    if (input.id === 'notifOptReminder') {
        const others = cards().filter(o => o.key !== key && o.reminder).map(withName);
        commit(setReminder(state.watchedTimetables, key, input.checked, opts));
        const extra = $('notifReminderExtra');
        const now = cardOf(key);
        const stillOn = cards().filter(o => o.key !== key && o.reminder).map(withName);
        if (extra && now) extra.innerHTML = reminderExtraHtml(now, stillOn);
        if (input.checked && others.length) announce(`Připomínky se přesunuly sem z rozvrhu ${others.map(timetableLabel).join(', ')}.`);
    } else if (input.id === 'notifOptNext') {
        commit(setNextWeek(state.watchedTimetables, key, input.checked, opts));
    } else {
        const type = CHANGE_TYPES.find(t => input.id === `notifOpt-${t.key}`);
        if (!type) return;
        commit(setChange(state.watchedTimetables, key, type.key, input.checked, opts));
    }
    $('notifMixedNote')?.remove();
}

function onChip(chip) {
    const key = view.key;
    const card = cardOf(key);
    const groups = card && knownGroups(card.type, card.id);
    if (!groups || groups.state !== 'ready') return;
    const name = chip.dataset.group;
    const { groups: next, refused } = toggleGroup(card.groups, groups.aggregated, name);
    const note = $('notifGroupsNote');
    if (refused) {
        if (note) note.hidden = false;
        announce(note ? note.textContent : 'Aspoň jedna skupina musí zůstat.');
        return;
    }
    if (note) note.hidden = true;
    commit(setGroups(state.watchedTimetables, key, next, groups.all));
    const box = $('notifGroups');
    if (box) box.innerHTML = groupsHtml(cardOf(key), groups);
    placeFocus(`.ntf-chip[data-group="${CSS.escape(name)}"]`, { keepScroll: true });
    $('notifMixedNote')?.remove();
}

/* ── události ──────────────────────────────────────────────────────────── */

function onClick(e) {
    const t = e.target;
    if (!(t instanceof Element)) return;
    if (t.closest('#notifBack')) { goList(); return; }
    if (t.closest('#notificationModalClose')) { closeNotificationModal(); return; }
    const quick = t.closest('#notifQuick');
    if (quick) {
        const item = findItem(quick.dataset.type, quick.dataset.id);
        if (item) addTimetable({ type: quick.dataset.type, id: quick.dataset.id, name: item.name });
        return;
    }
    if (t.closest('#notifAdd')) { goAdd('#notifAdd'); return; }
    if (t.closest('#notifPick')) { goAdd('#notifPick'); return; }
    if (t.closest('#notifHere')) { enable(); return; }
    if (t.closest('#notifRecheck')) { recheck(); return; }
    if (t.closest('#notifRemove')) { removeTimetable(view.key); return; }
    const card = t.closest('.ntf-card');
    if (card) { goDetail(card.dataset.key); return; }
    const pick = t.closest('#notifResults .sr-pick');
    if (pick) {
        const item = findItem(pick.dataset.type, pick.dataset.id);
        if (item) addTimetable({ type: pick.dataset.type, id: pick.dataset.id, name: item.name });
        return;
    }
    const chip = t.closest('.ntf-chip');
    if (chip) onChip(chip);
}

function onChange(e) {
    const t = e.target;
    if (t.id === 'notifMaster') {
        if (busy) { t.checked = !t.checked; return; } // aria-disabled: výsledek ještě nepřišel
        if (t.checked) {
            t.checked = false; // zapnuto ukáže až výsledek
            enable();
        } else {
            t.checked = true;
            disable();
        }
        return;
    }
    if (view.step === 'detail' && t.matches('.g-switch')) onDetailSwitch(t);
}

/** Esc v kroku „přidat“ nebo v detailu = zpět na seznam (na seznamu Esc panel zavře). */
function onKeydown(e) {
    if (e.key !== 'Escape' || view.step === 'list' || e.defaultPrevented) return;
    e.preventDefault();
    e.stopPropagation();
    goList();
}

/** Gesto Zpět (Android) bez klávesy: v kroku jde zpět, ne pryč z panelu. */
function onCancel(e) {
    if (view.step === 'list') return;
    e.preventDefault();
    e.stopImmediatePropagation();
    goList();
}

/* ── zvonek a nabídka „⋯“ ──────────────────────────────────────────────── */

/** Zvonek (počítač) a položka v nabídce „⋯“: stav slovem, ne jen přeškrtnutou ikonou (WCAG 1.4.1). */
function syncChrome(status = currentDeliveryStatus()) {
    const bell = dom.notificationBell || $('notificationBell');
    if (bell) {
        const word = BELL_WORD[status] || BELL_WORD.off;
        bell.classList.toggle('disabled', status !== 'on');
        bell.setAttribute('title', `Upozornění ${word}`);
        bell.setAttribute('aria-label', `Upozornění (${word})`);
    }
    const menu = $('notifMenuText');
    if (menu) menu.textContent = `Upozornění · ${MENU_WORD[status] || MENU_WORD.off}`;
}

export function updateNotificationBellUI() {
    syncChrome();
}

/* ── otevření a zavření ────────────────────────────────────────────────── */

export function showNotificationModal() {
    if (!sheet()) return;
    view.step = 'list';
    view.key = null;
    view.from = null;
    view.newKey = null;
    edits = 0;
    if (confirmed === null) confirmed = state.watchedTimetables;
    updateDebugSectionVisibility();
    render();
    openBottomSheet('notificationModal', { fullHeight: true });
    refreshFromServer();
}

/** Čerstvé nastavení ze serveru; změny udělané mezitím v panelu mají přednost. */
async function refreshFromServer() {
    const seq = ++loadSeq;
    const editsBefore = edits;
    const data = await loadNotificationPreferences();
    if (seq !== loadSeq) return;
    if (data) {
        // Změna v panelu během načítání: platí ta (odejde na server celá), ne načtený stav
        if (edits !== editsBefore) updateState('watchedTimetables', local);
        else confirmed = state.watchedTimetables;
    }
    if (isOpen()) render({ keepFocus: true, keepScroll: true });
    loadSummaryGroups();
}

/** Zavře panel (nevyřízené uložení odejde hned). */
export function closeNotificationModal() {
    if (saveTimer) flush();
    closeBottomSheet('notificationModal');
}

/* ── ladění (jen v DEBUG režimu serveru) ───────────────────────────────── */

/**
 * Populate debug timetable selector
 */
function populateDebugTimetableSelect() {
    const select = document.getElementById('debugTimetableSelect');
    if (!select || !state.definitions) return;

    const scheduleTypes = [
        { value: 'Actual', label: 'Aktuální' },
        { value: 'Next', label: 'Příští' }
    ];
    const groups = [['classes', 'Třídy', 'Class'], ['teachers', 'Učitelé', 'Teacher'], ['rooms', 'Místnosti', 'Room']];

    let html = '<option value="">-- Vyber rozvrh --</option>';
    for (const [defs, label, type] of groups) {
        const items = state.definitions[defs] || [];
        if (!items.length) continue;
        html += `<optgroup label="${label}">`;
        items.forEach(item => {
            scheduleTypes.forEach(schedule => {
                const value = JSON.stringify({ type, id: item.id, name: item.name, scheduleType: schedule.value });
                html += `<option value='${esc(value)}'>${esc(item.name)} - ${schedule.label}</option>`;
            });
        });
        html += '</optgroup>';
    }
    select.innerHTML = html;
}

/**
 * Simulate timetable change (DEBUG only)
 */
async function simulateTimetableChange() {
    const button = document.getElementById('debugSimulateChange');
    const select = document.getElementById('debugTimetableSelect');
    if (!button || !select) return;

    // Get selected timetable from dropdown
    const selectedValue = select.value;
    if (!selectedValue) {
        notify('Nejdřív vyberte rozvrh ze seznamu.', '', 'info');
        return;
    }

    const timetable = JSON.parse(selectedValue);

    button.disabled = true;
    const originalText = button.textContent;
    button.textContent = 'Vytvářím změnu…';

    try {
        const response = await fetch('/api/debug/simulate-change', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({
                timetableType: timetable.type,
                timetableId: timetable.id,
                timetableName: timetable.name,
                scheduleType: timetable.scheduleType
            })
        });

        if (!response.ok) {
            throw new Error('Failed to simulate change');
        }

        const result = await response.json();

        console.log('✅ Simulated change result:', result);

        notify(`Hotovo: změna vytvořena pro ${timetable.name}`,
            `Upozornění poslána: ${result.notificationResult?.sentCount || 0}×, zpracováno změn: ${result.notificationResult?.processedCount || 0}`, 'circle-check');

    } catch (error) {
        console.error('Failed to simulate change:', error);
        notify('Chyba při simulaci změny.', error.message, 'circle-x');
    } finally {
        button.disabled = false;
        button.textContent = originalText;
    }
}

let debugStatusChecked = false;

/**
 * Show/hide debug section based on DEBUG mode. The section lives in this
 * sheet, so the server is asked when the sheet opens for the first time,
 * not at every app start.
 */
function updateDebugSectionVisibility() {
    const debugSection = document.getElementById('debugSimulateSection');
    if (!debugSection || debugStatusChecked) return;
    debugStatusChecked = true;

    // Check if in debug mode by checking debug status endpoint. Any answer
    // other than 200 + JSON (404 without DEBUG, e.g. in production) means
    // debugging is off for this page load: not asked again.
    fetch('/api/debug/status')
        .then(async (response) => {
            const data = response.ok ? await response.json().catch(() => ({})) : {};
            debugSection.hidden = !data.debugMode;
            if (data.debugMode) populateDebugTimetableSelect();
        })
        .catch(() => {
            // Network error - hide debug section, ask again next time
            debugSection.hidden = true;
            debugStatusChecked = false;
        });
}

/* ── start ─────────────────────────────────────────────────────────────── */

/**
 * Posluchače panelu a stav zvonku. Esc a gesto Zpět jsou zaregistrované
 * dřív než obecné zavírání panelu v bottom-sheet.js (to se přidává až při
 * prvním otevření), takže v kroku „přidat“ a v detailu vedou zpět.
 */
export async function initNotificationButton() {
    const modal = sheet();
    if (dom.notificationBell) dom.notificationBell.addEventListener('click', showNotificationModal);
    if (modal && !modal._notifWired) {
        modal._notifWired = true;
        modal.addEventListener('click', onClick);
        modal.addEventListener('change', onChange);
        modal.addEventListener('keydown', onKeydown);
        modal.addEventListener('cancel', onCancel);
    }
    document.getElementById('debugSimulateChange')?.addEventListener('click', simulateTimetableChange);

    // Oprávnění změněné v nastavení prohlížeče: stav v panelu i na zvonku hned, po povolení token
    try {
        const permission = await navigator.permissions?.query({ name: 'notifications' });
        if (permission) permission.addEventListener('change', onPermissionChange);
    } catch { /* Permissions API bez „notifications“ (starší Safari) */ }

    await loadStartupNotificationPreferences();
    confirmed = state.watchedTimetables;
    syncChrome();
}

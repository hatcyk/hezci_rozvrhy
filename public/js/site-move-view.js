/**
 * Moving to another address: what the visitor sees (the rules are in
 * site-move.js).
 *
 * Old address (its /moved.json names where the app moved): a banner under the
 * top bar and a sheet that opens by itself, with the link to the new address.
 * New address (the visitor came with #prenos): a guide with what is left to
 * do there - take the settings over, install, switch notifications on,
 * remove the old icon.
 */
import { state, updateState } from './state.js';
import { esc } from './utils.js';
import { openBottomSheet, closeBottomSheet } from './bottom-sheet.js';
import { devicePlatform } from './platform.js';
import {
    isStandalone, currentDeliveryStatus, disableNotifications,
    loadStartupNotificationPreferences, saveWatchedTimetables,
} from './notifications-core.js';
import { showNotificationModal, updateNotificationBellUI } from './notifications-modal.js';
import { importFavorites } from './favorites.js';
import { showToast } from './toast.js';
import { withTimeout } from './firebase-client.js';
import { czPlural } from './changes-core.js';
import {
    MOVED_URL, STORAGE, movedTarget, moveLink, hostOf, buildPayload, encodePayload, takeArrival,
    readArrivalRecord, writeArrivalRecord, applySettings, mergeFavorites, oldAddressState,
    disablesPushOnMove, settingsTravel, hasSettingsToTake, payloadSummary, arrivalSteps,
} from './site-move.js';

const SHEET = 'moveSheet';
/** The notification of the service worker opens the app with this fragment: show the sheet even after "Teď ne". */
const OPEN_FRAGMENT = '#presun';

/** How long the start waits for /moved.json and for the notification settings. */
const LIMITS = Object.freeze({ config: 5000, preferences: 3000, push: 5000 });

const $ = (id) => document.getElementById(id);
const svg = (name) => `<svg class="i" aria-hidden="true"><use href="icons.svg#${name}"></use></svg>`;

/** localStorage that never throws (private mode, blocked storage). */
const storage = {
    getItem(key) { try { return window.localStorage.getItem(key); } catch { return null; } },
    setItem(key, value) { try { window.localStorage.setItem(key, value); } catch { /* blocked */ } },
    removeItem(key) { try { window.localStorage.removeItem(key); } catch { /* blocked */ } },
};

let mode = null;           // 'old' | 'arrival': what the sheet shows
let render = null;         // draws the open sheet again
let keepOnClose = false;   // the sheet closes for a moment only (the notification panel opens)
let dismissed = false;     // the visitor's "not now" / "done" is already stored for this opening
let installPrompt = null;  // beforeinstallprompt, kept for the button of the guide
let installed = false;

const device = () => ({ platform: devicePlatform(), standalone: isStandalone() });
const dialogOpen = () => !!document.querySelector('dialog[open]');

/* ── start ─────────────────────────────────────────────────────────────── */

/**
 * First thing the bundle does: a visitor from the old address has the
 * fragment taken out of the URL, before anything is drawn or sent. What it
 * carried waits for the guide (showArrival).
 */
export function takeArrivalAtStart() {
    let record = null;
    try {
        record = takeArrival({ location: window.location, history: window.history, storage });
    } catch (error) {
        console.warn('Arrival from the old address not read:', error?.message || error);
    }
    if (record || readArrivalRecord(storage)) listenForInstall();
}

/**
 * The guide offers the install button itself. Only while a guide is pending:
 * everybody else keeps the browser's own offer.
 */
function listenForInstall() {
    window.addEventListener('beforeinstallprompt', (event) => {
        event.preventDefault();
        installPrompt = event;
        if (mode === 'arrival' && render) render();
    });
    window.addEventListener('appinstalled', () => {
        installed = true;
        installPrompt = null;
        if (mode === 'arrival' && render) render();
    });
}

/**
 * After the app has started: the notice of an old address, or the guide of a new one.
 * @param {{ quiet?: boolean }} [options] quiet: the sheet does not open by
 *   itself (the app was opened for something else); the banner still shows
 */
export async function startSiteMove({ quiet = false } = {}) {
    try {
        wireSheet();
        const target = await findTarget();
        if (target) {
            await showOldAddress(target, { quiet });
            return;
        }
        window.addEventListener('hashchange', onArrivalWhileOpen);
        const record = readArrivalRecord(storage);
        if (record) await showArrival(record, { quiet });
    } catch (error) {
        console.warn('Site move:', error?.message || error);
    }
}

/**
 * The link of the old address opened in an app that is already running here
 * (an installed app taking the link over): no page load, only the fragment.
 */
function onArrivalWhileOpen() {
    let record = null;
    try {
        record = takeArrival({ location: window.location, history: window.history, storage });
    } catch (error) {
        console.warn('Arrival from the old address not read:', error?.message || error);
    }
    if (!record) return;
    showArrival(record).catch((error) => console.warn('Site move:', error?.message || error));
}

/**
 * Where this address moved to, from /moved.json. Without a connection the
 * answer of the last start applies, so the notice also shows offline.
 */
async function findTarget() {
    const own = window.location.origin;
    try {
        const response = await withTimeout(fetch(MOVED_URL, { cache: 'no-store' }), LIMITS.config);
        if (response.ok) {
            const target = movedTarget(await response.json(), own);
            if (target) storage.setItem(STORAGE.target, target);
            else storage.removeItem(STORAGE.target);
            return target;
        }
        if (response.status === 404) {
            storage.removeItem(STORAGE.target);
            return null;
        }
    } catch { /* offline, a time limit or not JSON: what the last start learned */ }
    return movedTarget({ movedTo: storage.getItem(STORAGE.target) }, own);
}

/* ── the sheet ─────────────────────────────────────────────────────────── */

function wireSheet() {
    const sheet = $(SHEET);
    if (!sheet || sheet.dataset.wired) return;
    sheet.dataset.wired = 'true';
    $('moveSheetClose')?.addEventListener('click', dismissAndClose);
    $('moveSheetBody')?.addEventListener('click', onSheetClick);
    sheet.addEventListener('close', onSheetClosed);
}

function draw(title, html) {
    const heading = $('moveSheetTitle');
    const body = $('moveSheetBody');
    if (heading) heading.textContent = title;
    if (body) body.innerHTML = html;
}

function open(nextMode, draw_) {
    mode = nextMode;
    render = draw_;
    keepOnClose = false;
    dismissed = false;
    render();
    openBottomSheet(SHEET);
}

/** "Teď ne" on the old address, "Hotovo" on the new one. Once for each opening of the sheet. */
function dismiss() {
    if (dismissed) return;
    dismissed = true;
    if (mode === 'old') storage.setItem(STORAGE.snoozed, String(Date.now()));
    if (mode === 'arrival') writeArrivalRecord(storage, null);
}

/** Stored at the click, not after the closing animation: the app may be closed right after it. */
function dismissAndClose() {
    dismiss();
    closeBottomSheet(SHEET);
}

/** Closed with Esc or a tap outside: the same as the quiet button of the sheet. */
function onSheetClosed() {
    if (keepOnClose) {
        keepOnClose = false;
        return;
    }
    dismiss();
}

function onSheetClick(event) {
    const control = event.target.closest('[data-move]');
    if (!control) return;
    const action = control.dataset.move;
    if (action === 'go') onGo(event, control);
    else if (action === 'copy') copyAddress(control.dataset.address || '');
    else if (action === 'close') dismissAndClose();
    else if (action === 'install') install();
    else if (action === 'push') openNotifications();
    else if (action === 'take') takeSettings();
}

/* ── old address ───────────────────────────────────────────────────────── */

async function showOldAddress(target, { quiet = false } = {}) {
    const banner = $('moveBanner');
    if (banner) {
        banner.classList.remove('hidden');
        $('moveBannerOpen')?.addEventListener('click', () => openOld(target));
    }
    window.addEventListener('hashchange', () => openFromNotification(target));
    retryPushOff();

    const asked = window.location.hash === OPEN_FRAGMENT;
    if (!asked && (quiet || oldAddressState(storage).snoozed)) return;
    // The link carries the watched timetables: give their load a moment
    await withTimeout(loadStartupNotificationPreferences(), LIMITS.preferences).catch(() => {});
    if (asked) dropOpenFragment();
    // Never on top of something the visitor has opened meanwhile; the banner stays
    if (dialogOpen()) return;
    openOld(target);
}

function dropOpenFragment() {
    try { window.history.replaceState(window.history.state, '', window.location.pathname + window.location.search); } catch { /* stays in the URL */ }
}

function openFromNotification(target) {
    if (window.location.hash !== OPEN_FRAGMENT) return;
    dropOpenFragment();
    if (!$(SHEET)?.open) openOld(target);
}

function openOld(target) {
    open('old', () => drawOld(target));
}

/** The link to the new address with what travels along, as it is right now. */
function linkFor(target) {
    const payload = settingsTravel(device()) ? encodePayload(buildPayload({
        storage,
        favorites: state.favoriteTimetables,
        watched: state.watchedTimetables,
        notificationsOn: state.notificationsEnabled === true,
    })) : '';
    return moveLink(target, payload);
}

function drawOld(target) {
    const ctx = device();
    const { started } = oldAddressState(storage);
    const pushOn = state.notificationsEnabled === true;
    const travel = settingsTravel(ctx);
    const link = linkFor(target);
    const host = hostOf(target);

    const notes = [];
    if (started) {
        notes.push(['trash-2', ctx.standalone ? 'Tuhle ikonu můžeš z plochy smazat.' : 'Záložku na tuhle adresu můžeš smazat.']);
    } else {
        notes.push(travel
            ? ['check', 'Oblíbené a nastavení si vezmeš s sebou.']
            : ['smartphone', 'Na nové adrese si aplikaci znovu přidej na plochu a vyber v ní svou třídu.']);
        if (disablesPushOnMove({ notificationsOn: pushOn, ...ctx })) {
            notes.push(['bell', 'Upozornění z téhle adresy se vypnou, aby nechodila dvakrát. Na nové je zapneš znovu.']);
        } else if (pushOn) {
            notes.push(['bell', 'Upozornění si zapni v nové aplikaci. Tahle přestane posílat, až smažeš její ikonu.']);
        }
    }

    draw(started ? 'Tahle adresa je stará' : 'Lepší Rozvrh má novou adresu', `
        <p class="sheet-intro">${started
            ? 'Rozvrh teď najdeš na nové adrese. Tuhle starou už nepotřebuješ.'
            : 'Aplikace se přestěhovala. Tahle stará adresa brzy přestane fungovat.'}</p>
        <p class="move-address">${svg('link')}<span>${esc(host)}</span></p>
        <ul class="move-notes">${notes.map(([icon, text]) => `<li>${svg(icon)}<span>${text}</span></li>`).join('')}</ul>
        <div class="sheet-actions">
            <a class="g-btn g-btn--primary" data-move="go" data-address="${esc(target)}" href="${esc(link)}"${ctx.standalone ? ' target="_blank" rel="noopener"' : ''}>${svg('external-link')}${started ? 'Otevřít novou adresu' : 'Přejít na novou adresu'}</a>
            <button type="button" class="g-btn" data-move="copy" data-address="${esc(target)}">${svg('copy')}Zkopírovat adresu</button>
            <button type="button" class="g-btn g-btn--quiet" data-move="close">${started ? 'Zůstat tady' : 'Teď ne'}</button>
        </div>`);
}

/**
 * "Přejít na novou adresu". An installed app opens the link in the browser
 * and stays open behind it; a browser tab leaves for the new address itself,
 * once the notifications of this one are off.
 */
function onGo(event, link) {
    if (link.getAttribute('aria-disabled') === 'true') {
        event.preventDefault();
        return;
    }
    const ctx = device();
    const pushOff = disablesPushOnMove({ notificationsOn: state.notificationsEnabled === true, ...ctx });
    // Favourites or watched timetables may have loaded since the sheet was drawn
    if (link.dataset.address) link.href = linkFor(link.dataset.address);
    storage.setItem(STORAGE.started, String(Date.now()));

    if (ctx.standalone) {
        if (pushOff) switchPushOff();
        // After the browser has taken the link as it is
        setTimeout(() => { if (mode === 'old' && render) render(); }, 0);
        return;
    }
    if (!pushOff) return; // an ordinary link
    event.preventDefault();
    const href = link.href;
    link.setAttribute('aria-disabled', 'true');
    switchPushOff().finally(() => window.location.assign(href));
}

/** Notifications of the old address off; when it fails now, the next start here tries again. */
async function switchPushOff() {
    storage.setItem(STORAGE.cleanup, '1');
    try {
        await withTimeout(disableNotifications(), LIMITS.push);
        storage.removeItem(STORAGE.cleanup);
        updateNotificationBellUI();
    } catch (error) {
        console.warn('Notifications of the old address stay on for now:', error?.message || error);
    }
}

function retryPushOff() {
    if (storage.getItem(STORAGE.cleanup) && oldAddressState(storage).started) switchPushOff();
}

async function copyAddress(address) {
    try {
        await navigator.clipboard.writeText(address);
        showToast({ title: 'Adresa je zkopírovaná.', body: 'Vlož ji do prohlížeče.', icon: 'copy' });
    } catch {
        showToast({ title: 'Adresu se nepodařilo zkopírovat.', body: hostOf(address), icon: 'triangle-alert', timeout: 12000 });
    }
}

/* ── new address ───────────────────────────────────────────────────────── */

async function showArrival(record, { quiet = false } = {}) {
    let current = record;
    if (current.settingsApplied && !current.synced) current = await syncArrival(current);
    if (quiet) return; // the next start shows the guide
    // Whether notifications are on here already decides a step of the guide
    if (current.payload && current.payload.n.on) {
        await withTimeout(loadStartupNotificationPreferences(), LIMITS.preferences).catch(() => {});
    }
    const drawIt = () => drawArrival(readArrivalRecord(storage) || current);
    if (mode === 'arrival' && $(SHEET)?.open) {
        render = drawIt;
        render();
        return;
    }
    if (dialogOpen()) return;
    open('arrival', drawIt);
}

/**
 * Favourites and watched timetables that came along go to the server under
 * the identity of this address. Watched timetables only when this address
 * has none of its own. A failure is tried again at the next start.
 */
async function syncArrival(record) {
    const payload = record.payload;
    let done = true;
    if (payload && payload.f.length) {
        done = await importFavorites(payload.f, mergeFavorites) && done;
    }
    if (payload && payload.n.w.length) {
        const preferences = await withTimeout(loadStartupNotificationPreferences(), LIMITS.config).catch(() => null);
        if (!preferences) {
            done = false;
        } else if (!state.watchedTimetables.length) {
            try {
                updateState('watchedTimetables', payload.n.w);
                await saveWatchedTimetables(payload.n.w);
                updateNotificationBellUI();
            } catch {
                updateState('watchedTimetables', []);
                done = false;
            }
        }
    }
    if (!done) return record;
    const synced = { ...record, synced: true };
    writeArrivalRecord(storage, synced);
    return synced;
}

const TYPE_WORD = { Class: 'třída', Teacher: 'vyučující', Room: 'učebna' };
const TYPE_LIST = { Class: 'classes', Teacher: 'teachers', Room: 'rooms' };

/** "třída 2.A": the timetable by its name, '' while the names are not loaded or it is not in them. */
function timetableLabel({ type, id }) {
    const list = state.definitions && state.definitions[TYPE_LIST[type]];
    const found = Array.isArray(list) ? list.find((item) => item && item.id === id) : null;
    return found && found.name ? `${TYPE_WORD[type]} ${found.name}` : '';
}

/** What the link brought, as one line: "třída 2.A, vzhled, 2 oblíbené rozvrhy, upozornění pro 1 rozvrh". */
function summaryText(payload) {
    const summary = payloadSummary(payload);
    const parts = [];
    if (summary.selected) parts.push(timetableLabel(summary.selected));
    if (summary.appearance) parts.push('vzhled');
    if (summary.favorites) parts.push(czPlural(summary.favorites, ['oblíbený rozvrh', 'oblíbené rozvrhy', 'oblíbených rozvrhů']));
    if (summary.watched) parts.push(`upozornění pro ${czPlural(summary.watched, ['rozvrh', 'rozvrhy', 'rozvrhů'])}`);
    return parts.filter(Boolean).join(', ');
}

const button = (primary) => `g-btn${primary ? ' g-btn--primary' : ''}`;

/** Each step as HTML; `primary`: its button is the one thing to do now. */
const STEP = {
    take: {
        fresh: (primary, record) => `Převezmi si nastavení ze staré adresy.${noteOf(record)}
            <button type="button" class="${button(primary)}" data-move="take">${svg('check')}Převzít nastavení</button>`,
        known: (primary, record) => `Tady už nastavení máš. Převzetím se přepíše vzhled a vybraný rozvrh, oblíbené se přidají k tvým.${noteOf(record)}
            <button type="button" class="${button(false)}" data-move="take">${svg('check')}Převzít nastavení</button>`,
    },
    install: {
        prompt: (primary) => `Dej si aplikaci na plochu.
            <button type="button" class="${button(primary)}" data-move="install">${svg('download')}Nainstalovat aplikaci</button>`,
        ios: () => `V Safari klepni dole na <span class="ntf-key">${svg('share')}Sdílet</span> a zvol <span class="ntf-key">${svg('plus')}Přidat na plochu</span>.
            <span class="move-step-note">Aplikace na ploše začíná s čistým nastavením: třídu a upozornění si v ní vyber znovu.</span>`,
        android: () => 'V nabídce prohlížeče zvol <span class="ntf-key">Nainstalovat aplikaci</span> nebo <span class="ntf-key">Přidat na plochu</span>.',
        desktop: () => 'Nainstaluj si aplikaci ikonou v adresním řádku, nebo si stránku přidej do záložek.',
    },
    push: {
        button: (primary) => `Zapni si upozornění i tady.
            <button type="button" class="${button(primary)}" data-move="push">${svg('bell-ring')}Zapnout upozornění</button>`,
        'after-install': () => 'Upozornění zapni až v aplikaci na ploše. Na iPhonu jinde nechodí.',
    },
    old: {
        ios: () => 'Starou ikonu z plochy smaž. Vede na starou adresu.',
        android: () => 'Starou ikonu z plochy smaž. Vede na starou adresu.',
        desktop: () => 'Starou záložku nebo nainstalovanou aplikaci smaž. Vede na starou adresu.',
    },
};

function noteOf(record) {
    const text = summaryText(record.payload);
    return text ? `<span class="move-step-note">Přenese se: ${esc(text)}.</span>` : '';
}

/** Steps whose button may be the primary one: the first of them is. */
const LEADS = new Set(['take:fresh', 'install:prompt', 'push:button']);

function drawArrival(record) {
    const ctx = device();
    const payload = record.payload;
    const steps = arrivalSteps({
        platform: ctx.platform,
        standalone: ctx.standalone || installed,
        canPrompt: !!installPrompt,
        wantsPush: !!(payload && payload.n.on),
        delivery: currentDeliveryStatus(),
        toTake: hasSettingsToTake(record),
        known: record.known,
    });
    const lead = steps.find((step) => LEADS.has(`${step.id}:${step.kind}`));
    const brought = record.settingsApplied && payload
        && (Object.keys(payload.s).length > 0 || payload.f.length > 0 || payload.n.w.length > 0);

    draw('Vítej na nové adrese', `
        <p class="sheet-intro">Lepší Rozvrh teď běží tady${brought ? '. Nastavení a oblíbené jsme převzali ze staré adresy' : ''}.</p>
        <p class="move-address">${svg('link')}<span>${esc(window.location.host)}</span></p>
        <h3 class="sheet-group-title">Zbývá</h3>
        <ol class="ntf-steps move-steps">${steps.map((step) => {
            const kinds = STEP[step.id];
            const html = (kinds[step.kind] || Object.values(kinds).pop())(step === lead, record);
            return `<li><span>${html}</span></li>`;
        }).join('')}</ol>
        <div class="sheet-actions">
            <button type="button" class="g-btn" data-move="close">Hotovo</button>
        </div>`);
}

async function install() {
    const prompt = installPrompt;
    if (!prompt) return;
    installPrompt = null;
    try {
        prompt.prompt();
        const choice = await prompt.userChoice;
        if (choice && choice.outcome === 'accepted') installed = true;
    } catch (error) {
        console.warn('Install prompt failed:', error?.message || error);
    }
    if (mode === 'arrival' && render) render();
}

/** The notification panel has the switch and says what to do when the browser refuses. */
function openNotifications() {
    keepOnClose = true; // the guide comes back at the next start with what is left
    closeBottomSheet(SHEET);
    showNotificationModal();
}

/**
 * "Převzít nastavení": the visitor's word that what the link carried is
 * theirs. Only now it is stored; favourites and watched timetables go to the
 * server at the start that follows (syncArrival).
 */
function takeSettings() {
    const record = readArrivalRecord(storage);
    if (!record || !record.payload) return;
    applySettings(storage, record.payload.s);
    writeArrivalRecord(storage, { ...record, settingsApplied: true, synced: false });
    keepOnClose = true;
    // The app runs with the settings it started with: start again with the new ones
    window.location.reload();
}

/**
 * Model panelu Upozornění: čisté funkce bez DOM (test/notifications-model.test.js).
 *
 * Server ukládá sledované rozvrhy jako pole watchedTimetables, jeden záznam na
 * rozvrh a týden: Actual = tento týden, Next = příští, výjimečně Permanent.
 * Panel z nich ukazuje jednu kartu na rozvrh a změna na kartě se zapíše do
 * všech jejích záznamů. Tvar dat i API zůstávají (routes/validation.js).
 *
 * Starší uložená data se nepřevádějí při načtení, ale až při úpravě karty
 * (NAVRH.md, „Převod uložených předvoleb“): úprava zapíše celou kartu
 * sjednoceně, skupiny bez „all“/„celá“ a všechny skupiny jako [], připomínku
 * všemi třemi klíči jen do tohoto týdne. Neznámé klíče se nikdy nemažou.
 *
 * Každá funkce vrací nové pole a nové objekty jen u změněného rozvrhu, nic
 * se nemění na místě: panel podle identity pozná, jestli mezitím nepřišla
 * novější změna (notifications-modal.js, ukládání).
 */

/** Druhy změn: slova a ikony jako stavy v rozvrhu (rozvrh-core.js KINDS). */
export const CHANGE_TYPES = [
    // lesson_removed propustí i lesson_restored a lesson_replaced (backend/fcm.js)
    { key: 'lesson_removed', word: 'Odpadá', short: 'odpadá', icon: 'ban', tone: 'cancel', desc: 'Hodina odpadne, vrátí se do rozvrhu nebo ji nahradí jiná', default: true },
    { key: 'substitution', word: 'Suplování', short: 'suplování', icon: 'repeat-2', tone: 'sub', desc: 'Učí někdo jiný', default: true },
    { key: 'room_change', word: 'Jiná učebna', short: 'jiná učebna', icon: 'door-open', tone: 'room', desc: 'Hodina se přesune do jiné učebny', default: true },
    { key: 'lesson_added', word: 'Přidaná hodina', short: 'přidaná hodina', icon: 'circle-plus', tone: 'extra', desc: 'Do rozvrhu přibude hodina', default: false },
    { key: 'subject_change', word: 'Jiný předmět', short: 'jiný předmět', icon: 'info', tone: 'extra', desc: 'Místo předmětu se učí jiný', default: false },
];

/**
 * Připomínka před hodinou. Backend pošle jednu zprávu „učebna • předmět •
 * vyučující“, je-li zapnutý kterýkoli ze tří klíčů (backend/lesson-reminder.js),
 * proto je v panelu jeden přepínač, který zapisuje všechny tři.
 */
export const REMINDER_KEYS = ['next_lesson_room', 'next_lesson_teacher', 'next_lesson_subject'];
/** Kolik minut předem (backend/schedule-calculator.js). */
export const REMINDER_MINUTES = 5;

/** Druhy rozvrhů, které panel nabízí v hledání (učebny backend umí, panel je zatím nenabízí). */
export const WATCHABLE_TYPES = ['Class', 'Teacher'];

/** Druhy rozvrhů: slovo, ikona, popisek karty. */
export const KIND = {
    Class: { word: 'třída', icon: 'graduation-cap', prefix: 'Třída' },
    Teacher: { word: 'vyučující', icon: 'user', prefix: '' },
    Room: { word: 'učebna', icon: 'door-open', prefix: 'Učebna' },
};

const OLD_ALL = new Set(['all', 'celá', 'cela']);

/** Výchozí předvolby nového rozvrhu (stejné klíče jako dřív, server nic nového nečeká). */
export function getDefaultPreferences() {
    const changes = {};
    for (const t of CHANGE_TYPES) changes[t.key] = t.default;
    const reminders = {};
    for (const k of REMINDER_KEYS) reminders[k] = false;
    return { changes, reminders };
}

/** Klíč karty: rozvrh bez ohledu na týden. */
export const timetableKey = (t) => `${t.type}:${t.id}`;

/** Je u záznamu zapnutý kterýkoli ze tří klíčů připomínky? */
export function hasReminder(entry) {
    const r = (entry && entry.notificationTypes && entry.notificationTypes.reminders) || {};
    return REMINDER_KEYS.some(k => !!r[k]);
}

/** Skupiny bez dřívějších značek „všechny“ („all“, „celá“), bez prázdných a dvojic. */
export function cleanGroups(groupFilters) {
    const out = [];
    for (const g of Array.isArray(groupFilters) ? groupFilters : []) {
        if (typeof g !== 'string' || !g.trim() || OLD_ALL.has(g.trim().toLowerCase())) continue;
        if (!out.includes(g)) out.push(g);
    }
    return out;
}

const knownChanges = (entry) => {
    const stored = (entry && entry.notificationTypes && entry.notificationTypes.changes) || {};
    const out = {};
    for (const t of CHANGE_TYPES) out[t.key] = typeof stored[t.key] === 'boolean' ? stored[t.key] : t.default;
    return out;
};
const signature = (entry) => JSON.stringify([knownChanges(entry), [...cleanGroups(entry.groupFilters)].sort()]);

/**
 * Karty: jedna na rozvrh (type + id), i když jsou uložené dva nebo tři týdny.
 * Rozhoduje tento týden (Actual); `mixed` říká, že se týdny liší.
 * @returns {Array<{ key, type, id, name, entries, changes, reminder, groups, nextWeek, mixed }>}
 */
export function cardsFrom(list) {
    const map = new Map();
    for (const e of Array.isArray(list) ? list : []) {
        if (!e || !e.type || !e.id) continue;
        const key = timetableKey(e);
        if (!map.has(key)) map.set(key, { key, type: e.type, id: e.id, name: e.name || '', entries: [] });
        const card = map.get(key);
        card.entries.push(e);
        if (!card.name && e.name) card.name = e.name;
    }
    return [...map.values()].map((c) => {
        const main = mainEntry(c.entries);
        return {
            ...c,
            changes: knownChanges(main),
            reminder: c.entries.some(hasReminder),
            groups: cleanGroups(main.groupFilters),
            nextWeek: c.entries.some(e => e.scheduleType === 'Next'),
            mixed: new Set(c.entries.map(signature)).size > 1,
        };
    });
}

const mainEntry = (entries) => entries.find(e => e.scheduleType === 'Actual') || entries[0];

/** Všechny skupiny vybrané (a známé) = [] (backend: prázdný seznam = všechny, i nově přidané). */
function normalizedGroups(groups, allGroups) {
    const clean = cleanGroups(groups);
    if (Array.isArray(allGroups) && allGroups.length && allGroups.every(g => clean.includes(g))) return [];
    return clean;
}

function withTypes(entry, changes, remindersOn) {
    const types = entry.notificationTypes || {};
    const reminders = { ...(types.reminders || {}) };
    for (const k of REMINDER_KEYS) reminders[k] = remindersOn;
    return { ...types, changes: { ...(types.changes || {}), ...changes }, reminders };
}

/**
 * Úprava karty: spočítá její stav (podle tohoto týdne), nechá `edit` ho
 * změnit a zapíše ho sjednoceně do všech jejích záznamů.
 * @param {(card: { changes, groups, reminder }) => object} edit
 * @param {{ allGroups?: string[]|null }} [opts] všechny skupiny třídy, pokud jsou známé
 */
function editCard(list, key, edit, { allGroups = null } = {}) {
    const card = cardsFrom(list).find(c => c.key === key);
    if (!card) return list;
    const next = { changes: { ...card.changes }, groups: card.groups, reminder: card.reminder, ...edit(card) };
    const groups = normalizedGroups(next.groups, allGroups);
    return list.map((e) => {
        if (timetableKey(e) !== key) return e;
        return {
            ...e,
            groupFilters: [...groups],
            notificationTypes: withTypes(e, next.changes, next.reminder && e.scheduleType === 'Actual'),
        };
    });
}

/** Jeden přepínač druhu změny zapíše všechny týdny rozvrhu (dřív dvě karty a dva přepínače). */
export function setChange(list, key, typeKey, value, opts) {
    return editCard(list, key, (c) => ({ changes: { ...c.changes, [typeKey]: !!value } }), opts);
}

/**
 * Připomínka před hodinou. Za hodinu přijde vždy jen jedna (backend/lesson-reminder.js
 * claimReminder), proto se zapnutím u jednoho rozvrhu u ostatních vypne.
 * Vypnutí ostatní rozvrhy nechá být (starší data mohou mít zapnuto u víc rozvrhů).
 */
export function setReminder(list, key, on, opts) {
    const edited = editCard(list, key, () => ({ reminder: !!on }), opts);
    if (!on) return edited;
    return edited.map((e) => {
        if (timetableKey(e) === key || !hasReminder(e)) return e;
        return { ...e, notificationTypes: withTypes(e, {}, false) };
    });
}

/** Skupiny třídy (jména podskupin, např. 1.sk, TVk1). allGroups = všechny skupiny třídy. */
export function setGroups(list, key, groups, allGroups) {
    return editCard(list, key, () => ({ groups }), { allGroups });
}

/** Hlídat i příští týden: zapnutí doplní Next podle tohoto týdne (bez připomínky), vypnutí ho odebere. */
export function setNextWeek(list, key, on, opts) {
    const unified = editCard(list, key, () => ({}), opts);
    const mine = unified.filter(e => timetableKey(e) === key);
    if (!mine.length) return list;
    if (!on) return unified.filter(e => !(timetableKey(e) === key && e.scheduleType === 'Next'));
    if (mine.some(e => e.scheduleType === 'Next')) return unified;
    const main = mainEntry(mine);
    const next = { ...main, scheduleType: 'Next', notificationTypes: withTypes(main, {}, false) };
    const at = unified.indexOf(main);
    return [...unified.slice(0, at + 1), next, ...unified.slice(at + 1)];
}

/** Nový rozvrh: tento i příští týden s výchozími druhy. Podruhé se nepřidá nic. */
export function addCard(list, item) {
    if (list.some(e => timetableKey(e) === timetableKey(item))) return list;
    return [...list, ...['Actual', 'Next'].map(scheduleType => ({
        type: item.type, id: item.id, name: item.name, scheduleType,
        groupFilters: [], notificationTypes: getDefaultPreferences(),
    }))];
}

export const removeCard = (list, key) => list.filter(e => timetableKey(e) !== key);

/* ── skupiny ───────────────────────────────────────────────────────────── */

/**
 * Skupiny podle čísla: 1.sk, 1.ak a TVk1 jsou „1.“; skupina bez čísla (TVDi)
 * zůstává sama. Pořadí: čísla vzestupně, pak ostatní podle abecedy.
 * @param {string[]} groups
 * @returns {Record<string, string[]>}
 */
export function aggregateGroups(groups) {
    const out = {};
    for (const g of cleanGroups(groups)) {
        const num = g.match(/^(\d+)\./) || g.match(/^TV[kK](\d+)$/);
        const name = num ? `${num[1]}.` : g;
        (out[name] ||= []).push(g);
    }
    const sorted = {};
    Object.keys(out).sort((a, b) => {
        const an = parseInt(a, 10);
        const bn = parseInt(b, 10);
        if (!isNaN(an) && !isNaN(bn)) return an - bn;
        if (!isNaN(an)) return -1;
        if (!isNaN(bn)) return 1;
        return a.localeCompare(b, 'cs');
    }).forEach((k) => { sorted[k] = out[k].sort(); });
    return sorted;
}

/** „1.“ → „1. skupina“, „TVDi“ zůstává. */
export const groupLabel = (name) => (/^\d+\.$/.test(name) ? `${name} skupina` : name);

/** Které skupiny (podle čísla) jsou vybrané. Uložené [] = všechny. */
export function selectedGroups(stored, aggregated) {
    const names = Object.keys(aggregated || {});
    const clean = cleanGroups(stored);
    if (!clean.length) return names;
    return names.filter(n => aggregated[n].some(g => clean.includes(g)));
}

/**
 * Přepnutí čipu skupiny. Poslední vybranou skupinu nejde odebrat (prázdný
 * seznam by pro server znamenal „všechny“): refused = true a nic se nemění.
 * @returns {{ groups: string[], refused: boolean }}
 */
export function toggleGroup(stored, aggregated, name) {
    const names = Object.keys(aggregated || {});
    const sel = selectedGroups(stored, aggregated);
    if (sel.includes(name) && sel.length === 1) return { groups: cleanGroups(stored), refused: true };
    const next = sel.includes(name) ? sel.filter(n => n !== name) : names.filter(n => n === name || sel.includes(n));
    if (next.length === names.length) return { groups: [], refused: false };
    return { groups: next.flatMap(n => aggregated[n]), refused: false };
}

function groupsPhrase(names) {
    const nums = names.filter(n => /^\d+\.$/.test(n));
    const others = names.filter(n => !/^\d+\.$/.test(n));
    const numPart = !nums.length ? '' : nums.length === 1 ? `${nums[0]} skupina`
        : `${nums.slice(0, -1).join(', ')} a ${nums[nums.length - 1]} skupina`;
    return `jen ${[numPart, ...others].filter(Boolean).join(', ')}`;
}

/* ── slova ─────────────────────────────────────────────────────────────── */

/** „Třída 2.A“, „Mgr. Jana Ukázková“, „Učebna U15“ (bez jména id). */
export function timetableLabel(t) {
    const name = (t && (t.name || t.id)) || '';
    const prefix = (KIND[t && t.type] || {}).prefix;
    return prefix ? `${prefix} ${name}` : name;
}

/** 1 rozvrh, 2–4 rozvrhy, 0 a 5+ rozvrhů. */
export function countWord(n, one, few, many) {
    return `${n} ${n === 1 ? one : n >= 2 && n <= 4 ? few : many}`;
}

const capitalize = (s) => (s ? s[0].toLocaleUpperCase('cs') + s.slice(1) : s);

/**
 * Shrnutí karty slovy, stejnými jako v rozvrhu: „Odpadá, suplování, jiná
 * učebna · připomínka před hodinou · jen 1. skupina · jen tento týden“.
 * @param {{ aggregated?: Record<string,string[]> }} [opts] skupiny třídy, pokud jsou známé
 */
export function summary(card, { aggregated = null } = {}) {
    const on = CHANGE_TYPES.filter(t => card.changes[t.key]);
    const parts = [on.length === CHANGE_TYPES.length ? 'všechny změny' : on.length ? on.map(t => t.short).join(', ') : 'žádné změny'];
    if (card.reminder) parts.push('připomínka před hodinou');
    if (card.type === 'Class' && card.groups.length) {
        const known = aggregated && Object.keys(aggregated).length ? aggregated : null;
        const names = known ? selectedGroups(card.groups, known) : Object.keys(aggregateGroups(card.groups));
        if (names.length && !(known && names.length === Object.keys(known).length)) parts.push(groupsPhrase(names));
    }
    if (!card.nextWeek) parts.push('jen tento týden');
    return capitalize(parts.join(' · '));
}

/* ── stav doručení ─────────────────────────────────────────────────────── */

/**
 * Co uživateli brání dostávat upozornění, jedním slovem (panel k němu dá ikonu):
 *  - ios-install: iPhone/iPad v Safari, upozornění fungují jen z plochy;
 *  - unsupported: prohlížeč Web Push neumí (i iOS starší než 16.4 na ploše);
 *  - blocked: oprávnění je v prohlížeči zamítnuté, nic nepřijde;
 *  - off: vypnuto (uložená volba uživatele);
 *  - elsewhere: na serveru zapnuto, ale tento prohlížeč nemá oprávnění
 *    (odebrané nebo resetované, nastavení přenesené z ID verze 1.x), sem nic nepřijde;
 *  - on: zapnuto a povoleno.
 * @param {{ ios: boolean, standalone: boolean, supported: boolean, permission: string, enabled: boolean }} s
 */
export function deliveryStatus({ ios, standalone, supported, permission, enabled }) {
    if (ios && !standalone) return 'ios-install';
    if (!supported) return 'unsupported';
    if (permission === 'denied') return 'blocked';
    if (!enabled) return 'off';
    if (permission !== 'granted') return 'elsewhere';
    return 'on';
}

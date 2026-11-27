/**
 * Panel Upozornění: šablony HTML (čisté funkce, bez DOM; test/notifications-panel.test.js).
 * Ovládání a stav panelu jsou v notifications-modal.js, data v notifications-model.js.
 *
 * Kroky panelu:
 *  - seznam: stav doručení nahoře (slovem i ikonou, s návodem přesně pro daný
 *    problém), karty sledovaných rozvrhů, „Přidat rozvrh“;
 *  - přidat: stejné hledání jako „Vybrat rozvrh“ (dropdown.js), řádek s „+“;
 *  - detail rozvrhu: druhy změn, připomínka, skupiny, příští týden.
 * Jména z Bakalářů jdou vždy přes esc().
 */
import { esc } from './utils.js';
import {
    CHANGE_TYPES, KIND, REMINDER_MINUTES, countWord, summary, timetableLabel,
    groupLabel, selectedGroups,
} from './notifications-model.js';

const svg = (name, cls = '') => `<svg class="i${cls ? ` ${cls}` : ''}" aria-hidden="true"><use href="icons.svg#${name}"></use></svg>`;

/** Stav slovem pro zvonek („Upozornění (zapnuta)“) a nabídku „⋯“ („Upozornění · zapnuto“). */
export const BELL_WORD = {
    on: 'zapnuta', off: 'vypnuta', blocked: 'blokována prohlížečem', elsewhere: 'v tomto prohlížeči nepovolena',
    'ios-install': 'jen z plochy', unsupported: 'tento prohlížeč je neumí',
};
export const MENU_WORD = {
    on: 'zapnuto', off: 'vypnuto', blocked: 'blokováno', elsewhere: 'nepovoleno',
    'ios-install': 'jen z plochy', unsupported: 'nepodporováno',
};

/* ── stav doručení ─────────────────────────────────────────────────────── */

const KEY_MENU = '<span class="ntf-key"><span aria-hidden="true">⋮</span><span class="vh">nabídku</span></span>';

/** Návod, jak upozornění znovu povolit. Krok = HTML (zvýraznění), druhá verze prostým textem pro „jiné zařízení“. */
const UNBLOCK = {
    ios: {
        name: 'iPhone a iPad (aplikace na ploše)',
        steps: ['Otevřete <b>Nastavení</b> iPhonu.', 'Zvolte <b>Oznámení</b> → <b>Lepší Rozvrh</b>.', 'Zapněte <b>Povolit oznámení</b> a vraťte se sem.'],
    },
    android: {
        name: 'Android (Chrome)',
        steps: [`Klepněte na ${KEY_MENU} vpravo nahoře v Chromu.`, 'Zvolte <b>Nastavení</b> → <b>Nastavení webu</b> → <b>Oznámení</b>.', 'U Lepšího Rozvrhu zvolte <b>Povolit</b> a vraťte se sem.'],
    },
    'android-app': {
        name: 'Android (aplikace na ploše)',
        steps: ['Podržte prst na ikoně Lepšího Rozvrhu na ploše.', 'Zvolte <b>Informace o aplikaci</b> → <b>Oznámení</b>.', 'Oznámení zapněte a vraťte se sem.'],
    },
    desktop: {
        name: 'Počítač (Chrome, Edge, Firefox, Safari)',
        steps: ['Klikněte na ikonu vlevo od adresy stránky (v Safari na <b>Safari</b> → <b>Nastavení pro tento web</b>).', 'U položky <b>Oznámení</b> zvolte <b>Povolit</b>.', 'Vraťte se sem a klikněte na <b>Zkontrolovat znovu</b>.'],
    },
};
const plain = (html) => html.replace(/<span class="vh">[^<]*<\/span>/g, '').replace(/<[^>]+>/g, '');

function head(icon, tone, stateIcon, stateText, extra = '') {
    const tag = extra.includes('id="notifMaster"') ? 'label' : 'div';
    return `<${tag} class="ntf-status-row"${tag === 'label' ? ' for="notifMaster"' : ''}>
        <span class="ntf-status-icon">${svg(icon)}</span>
        <span class="set-row-text">
            <span class="set-row-title" id="notifStatusTitle">Posílat upozornění</span>
            <span class="ntf-state ntf-state--${tone}" id="notifStatusDesc">${svg(stateIcon)}<span>${stateText}</span></span>
        </span>${extra}
    </${tag}>`;
}
// Během zapínání a vypínání aria-disabled, ne disabled: vypnutý prvek by ztratil fokus
const master = (checked, busy) => `<input type="checkbox" role="switch" class="g-switch" id="notifMaster" aria-labelledby="notifStatusTitle" aria-describedby="notifStatusDesc"${checked ? ' checked' : ''}${busy ? ' aria-disabled="true"' : ''}>`;
const section = (cls, inner, busy = false) => `<section class="ntf-status${cls ? ` ${cls}` : ''}" aria-labelledby="notifStatusTitle"${busy ? ' aria-busy="true"' : ''}>${inner}</section>`;
const steps = (list) => `<ol class="ntf-steps">${list.map(s => `<li><span>${s}</span></li>`).join('')}</ol>`;

/**
 * Stavová karta nahoře v panelu.
 * @param {string} status deliveryStatus()
 * @param {{ cards?: number, platform?: 'ios'|'android'|'desktop', standalone?: boolean, busy?: ''|'enabling'|'disabling' }} ctx
 */
export function statusHtml(status, { cards = 0, platform = 'desktop', standalone = false, busy = '' } = {}) {
    if (busy) {
        const text = busy === 'disabling' ? 'Vypínám upozornění…' : 'Zapínám upozornění…';
        return section('', head('bell', 'off', 'refresh-cw', text, master(busy !== 'disabling', true)), true);
    }
    if (status === 'on') {
        const text = cards ? `Zapnuto · hlídáme ${countWord(cards, 'rozvrh', 'rozvrhy', 'rozvrhů')}` : 'Zapnuto · zatím nic nehlídáme';
        return section('ntf-status--on', head('bell-ring', 'on', 'circle-check', text, master(true)));
    }
    if (status === 'off') {
        if (!cards) return section('', head('bell-off', 'off', 'bell-off', 'Vypnuto · nejdřív vyberte rozvrh'));
        return section('', head('bell-off', 'off', 'bell-off', 'Vypnuto · nic vám nepřijde', master(false)));
    }
    if (status === 'elsewhere') {
        return section('', `${head('bell', 'warn', 'triangle-alert', 'Zapnuto, ale sem nepřijdou')}
            <div class="ntf-status-more">
                <p>Upozornění máte zapnutá, ale tento prohlížeč je nemá povolená, takže sem nic nedorazí. Oprávnění se mohlo ztratit při mazání dat prohlížeče.</p>
                <button type="button" class="g-btn g-btn--primary" id="notifHere">${svg('bell-ring')}Povolit tady</button>
            </div>`);
    }
    if (status === 'blocked') {
        const key = platform === 'android' && standalone ? 'android-app' : platform;
        const own = UNBLOCK[key] || UNBLOCK.desktop;
        const others = Object.entries(UNBLOCK).filter(([k]) => k !== key && !(key === 'android-app' && k === 'android') && !(key === 'android' && k === 'android-app'));
        return section('ntf-status--bad', `${head('bell-off', 'bad', 'circle-x', 'Blokováno prohlížečem · nic vám nepřijde')}
            <div class="ntf-status-more">
                <p>Upozornění jste pro tuto stránku dřív zakázali. Aplikace to sama změnit nemůže, povolte je takto:</p>
                ${steps(own.steps)}
                <button type="button" class="g-btn g-btn--primary" id="notifRecheck">${svg('refresh-cw')}Zkontrolovat znovu</button>
                <details class="ntf-other">
                    <summary>${svg('chevron-down', 'ntf-sum-chev')}Návod pro jiné zařízení</summary>
                    <dl>${others.map(([, o]) => `<div><dt>${o.name}</dt><dd>${o.steps.map(plain).join(' ')}</dd></div>`).join('')}</dl>
                </details>
            </div>`);
    }
    if (status === 'ios-install') {
        return section('', `${head('smartphone', 'warn', 'triangle-alert', 'Na iPhonu chodí jen z plochy')}
            <div class="ntf-status-more">
                <p>Na iPhonu a iPadu fungují upozornění jen v aplikaci přidané na plochu.</p>
                ${steps([
                    `Dole v Safari klepněte na <span class="ntf-key">${svg('share')}Sdílet</span>.`,
                    `Zvolte <span class="ntf-key">${svg('plus')}Přidat na plochu</span>.`,
                    'Otevřete Lepší Rozvrh z plochy a rozvrhy vyberte tam.',
                ])}
                <p class="ntf-hint ntf-hint--flush">${svg('info')}<span>Safari a aplikace na ploše si nastavení nepředávají. Co vyberete tady, aplikace na ploše neuvidí.</span></p>
            </div>`);
    }
    // unsupported
    const why = platform === 'ios'
        ? 'Upozornění na iPhonu a iPadu potřebují iOS 16.4 nebo novější. Systém aktualizujete v Nastavení → Obecné → Aktualizace softwaru.'
        : 'Otevřete Lepší Rozvrh v aktuálním Chromu, Edgi, Firefoxu nebo Safari.';
    return section('', `${head('bell-off', 'bad', 'circle-x', 'Tento prohlížeč upozornění neumí')}
        <div class="ntf-status-more"><p>${why}</p></div>`);
}

/* ── seznam ────────────────────────────────────────────────────────────── */

/** Popisek tlačítka „sledovat právě otevřený rozvrh“. */
export function quickLabel(item) {
    if (item.type === 'Class') return `Sledovat třídu ${item.name}`;
    if (item.type === 'Room') return `Sledovat učebnu ${item.name}`;
    return `Sledovat rozvrh: ${item.name}`;
}

/** Karta sledovaného rozvrhu: název je viditelný název + shrnutí (Label in Name). */
export function cardHtml(card, { aggregated = null, isNew = false } = {}) {
    const k = KIND[card.type] || KIND.Class;
    return `<li><button type="button" class="set-row ntf-card${isNew ? ' is-new' : ''}" data-key="${esc(card.key)}">
        ${svg(k.icon, 'set-row-icon')}
        <span class="set-row-text"><span class="set-row-title">${esc(timetableLabel(card))}</span> <span class="set-row-desc">${esc(summary(card, { aggregated }))}</span></span>
        ${svg('chevron-right', 'set-row-chev')}
    </button></li>`;
}

/**
 * Krok „seznam“.
 * @param {{ status: string, cards: Array, openItem?: {type,id,name}|null, permission?: string,
 *   aggregatedOf?: (card) => object|null, newKey?: string|null } & Parameters<typeof statusHtml>[1]} ctx
 */
export function listHtml(ctx) {
    const { status, cards, openItem = null, permission = 'default', aggregatedOf = () => null, newKey = null } = ctx;
    let html = statusHtml(status, { ...ctx, cards: cards.length });
    if (status === 'ios-install' || status === 'unsupported') return html;
    if (!cards.length) {
        // už zapnuto (rozvrhy odebrané) nebo zablokováno: přidáním se nic nezapíná
        const after = status === 'blocked' || status === 'on' ? ''
            : permission === 'granted' ? 'Upozornění se tím zároveň zapnou.'
            : 'Potom vás prohlížeč požádá o povolení upozornění.';
        html += `<div class="ntf-empty">${svg('bell')}<strong>Zatím nic nesledujete</strong><span>Dáme vědět, když hodina odpadne, supluje se nebo se učí v jiné učebně.</span></div>
            <div class="sheet-actions">
                ${openItem ? `<button type="button" class="g-btn g-btn--primary ntf-cta" id="notifQuick" data-type="${esc(openItem.type)}" data-id="${esc(openItem.id)}">${svg('bell-ring')}${esc(quickLabel(openItem))}</button>` : ''}
                <button type="button" class="g-btn${openItem ? '' : ' g-btn--primary ntf-cta'}" id="notifPick">${svg('search')}${openItem ? 'Vybrat jiný rozvrh' : 'Vybrat rozvrh'}</button>
            </div>
            ${after ? `<p class="sheet-hint ntf-center">${after}</p>` : ''}`;
        return html;
    }
    html += `<h3 class="sheet-group-title" id="notifListTitle">Sledované rozvrhy</h3>
        <ul class="set-list ntf-cards" role="list" aria-labelledby="notifListTitle">
            ${cards.map(c => cardHtml(c, { aggregated: aggregatedOf(c), isNew: c.key === newKey })).join('')}
            <li><button type="button" class="set-row ntf-add-row" id="notifAdd">${svg('plus', 'set-row-icon')}<span class="set-row-text"><span class="set-row-title">Přidat rozvrh</span></span></button></li>
        </ul>
        <p class="ntf-hint">${svg('smartphone')}<span>Upozornění chodí jen do jednoho zařízení, do tohoto prohlížeče. Na dalším telefonu nebo počítači je nastavte zvlášť, nastavení se mezi zařízeními nepřenáší.</span></p>`;
    return html;
}

/* ── přidat ────────────────────────────────────────────────────────────── */

/** Krok „přidat“: pole a výsledky (vyplní je komponenta hledání z dropdown.js). */
export function addHtml() {
    return `<div class="ntf-add">
        <div class="search-field">${svg('search')}<input type="search" id="notifSearch" class="search-input" placeholder="Hledat třídu nebo vyučujícího" aria-label="Hledat třídu nebo vyučujícího" aria-describedby="notifSearchStatus" aria-controls="notifResults" autocomplete="off" autocapitalize="off" spellcheck="false" enterkeyhint="go"></div>
        <p class="vh" id="notifSearchStatus" role="status" aria-live="polite"></p>
        <div class="ntf-results" id="notifResults" role="region" aria-label="Rozvrhy k přidání"></div>
    </div>`;
}

/** Tip nad výsledky bez dotazu. */
export const ADD_HINT = `<p class="sr-hint">${svg('search')}<span>Vyučující najdete, když začnete psát. Stačí příjmení bez titulu.</span></p>`;

/** Texty hledání v panelu (vykání jako zbytek panelu). */
export const ADD_TEXTS = {
    empty: (q) => `Nic jsme nenašli pro „${q}“`,
    emptyHint: 'Zkuste jen část jména, třeba příjmení bez titulu.',
    more: (n) => `a další ${n}, upřesněte hledání`,
};

/** Řádek výsledku: rozvrh + „přidat“, u sledovaného „sledujete“ (otevře jeho nastavení). */
export function pickRowHtml(item, { watched = false } = {}) {
    const k = KIND[item.type] || KIND.Class;
    const end = watched
        ? `<span class="ntf-pick-end is-watched">${svg('check')}sledujete</span>`
        : `<span class="ntf-pick-end is-add">${svg('plus')}<span class="vh">přidat ke sledovaným</span></span>`;
    return `<li class="sr-row"><button type="button" class="sr-pick" data-type="${esc(item.type)}" data-id="${esc(item.id)}">
        ${svg(k.icon, 'sr-ico')} <span class="sr-name">${esc(item.name)}</span> <span class="sr-kind">${k.word}</span> ${end}
    </button></li>`;
}

/* ── detail rozvrhu ────────────────────────────────────────────────────── */

function optRow(id, icon, tone, title, desc, checked) {
    return `<label class="set-row ntf-opt" for="${id}">
        ${svg(icon, `ntf-opt-icon tone-${tone}`)}
        <span class="set-row-text"><span class="set-row-title" id="${id}-l">${title}</span> <span class="set-row-desc" id="${id}-d">${desc}</span></span>
        <input type="checkbox" role="switch" class="g-switch" id="${id}" aria-labelledby="${id}-l" aria-describedby="${id}-d"${checked ? ' checked' : ''}>
    </label>`;
}

/**
 * Pod přepínačem připomínky: ukázka zprávy, nebo poznámka, že chodí z jiného rozvrhu.
 * Prázdný řetězec, když není co říct (kontejner se pak skryje přes :empty).
 * @param {object} card
 * @param {object[]} others ostatní karty se zapnutou připomínkou
 */
export function reminderExtraHtml(card, others = []) {
    const names = others.map(o => esc(timetableLabel(o))).join(', ');
    if (card.reminder) {
        const preview = `<p class="ntf-preview-cap" aria-hidden="true">Takhle bude vypadat</p><div class="ntf-preview" role="img" aria-label="Ukázka připomínky: Za ${REMINDER_MINUTES} minut: MAT. U15, MAT, P. Novák">
            <span class="ntf-preview-app">${svg('bell')}</span>
            <span class="ntf-preview-text"><strong>Za ${REMINDER_MINUTES} minut: MAT</strong><span>U15 • MAT • P. Novák</span></span></div>`;
        const both = others.length ? `<p class="ntf-inline-note">${svg('info')}<span>Připomínku máte zapnutou i u rozvrhu ${names}. Před hodinou přijde vždy jen jedna, přednost má třída.</span></p>` : '';
        return preview + both;
    }
    if (others.length) {
        return `<p class="ntf-inline-note">${svg('info')}<span>Připomínky teď chodí z rozvrhu ${names}. Přijde vždy jen jedna, zapnutím je přesunete sem.</span></p>`;
    }
    return '';
}

/**
 * Čipy skupin třídy.
 * @param {object} card
 * @param {{ state: 'loading'|'ready'|'none'|'error', aggregated?: Record<string,string[]> }} groups
 */
export function groupsHtml(card, groups) {
    if (!groups || groups.state === 'loading') return '<p class="sheet-hint ntf-groups-wait">Načítám skupiny třídy…</p>';
    if (groups.state === 'error') return '<p class="sheet-hint ntf-groups-wait">Skupiny se teď nepodařilo načíst. Přijdou změny podle posledního nastavení; zkuste panel otevřít znovu.</p>';
    if (groups.state === 'none' || !Object.keys(groups.aggregated || {}).length) {
        return '<p class="sheet-hint ntf-groups-wait">Třída nemá dělené hodiny, přijdou všechny její změny.</p>';
    }
    const sel = selectedGroups(card.groups, groups.aggregated);
    return Object.keys(groups.aggregated).map((n) => {
        const on = sel.includes(n);
        return `<button type="button" class="cal-chip ntf-chip" data-group="${esc(n)}" aria-pressed="${on}">${svg(on ? 'check' : 'plus')}${esc(groupLabel(n))}</button>`;
    }).join('');
}

/** Poznámka nad detailem, když upozornění teď nechodí. */
const STATUS_NOTE = {
    off: 'Upozornění máte vypnutá, nic z tohoto nastavení vám teď nepřijde. Zapnete je na předchozí obrazovce.',
    blocked: 'Prohlížeč upozornění blokuje, nic z tohoto nastavení vám teď nepřijde. Návod je na předchozí obrazovce.',
    elsewhere: 'Tento prohlížeč nemá povolená upozornění, sem nic nepřijde. Povolíte je na předchozí obrazovce.',
};

/**
 * Krok „detail rozvrhu“.
 * @param {object} card
 * @param {{ status: string, others?: object[], groups?: object }} ctx
 */
export function detailHtml(card, { status, others = [], groups = null } = {}) {
    let html = '';
    if (STATUS_NOTE[status]) html += `<p class="sheet-note sheet-note--warn" id="notifDetailStatus">${svg('triangle-alert')}<span>${STATUS_NOTE[status]}</span></p>`;
    if (card.mixed) html += `<p class="sheet-note sheet-note--warn" id="notifMixedNote">${svg('triangle-alert')}<span>Tento a příští týden máte nastavené jinak. Změnou čehokoli níže je sjednotíte.</span></p>`;
    html += `<h3 class="sheet-group-title" id="notifWhatTitle">Co hlídat</h3>
        <div class="set-list" role="group" aria-labelledby="notifWhatTitle">
            ${CHANGE_TYPES.map(t => optRow(`notifOpt-${t.key}`, t.icon, t.tone, t.word, t.desc, card.changes[t.key])).join('')}
        </div>`;
    const extra = reminderExtraHtml(card, others);
    html += `<h3 class="sheet-group-title" id="notifReminderTitle">Připomínka před hodinou</h3>
        <div class="set-list" role="group" aria-labelledby="notifReminderTitle">
            ${optRow('notifOptReminder', 'clock', 'now', `Připomenout ${REMINDER_MINUTES} minut předem`, 'Před každou hodinou tohoto týdne: kam jít, co a s kým', card.reminder)}
            <div class="ntf-reminder-extra" id="notifReminderExtra">${extra}</div>
        </div>`;
    if (card.type === 'Class') {
        html += `<h3 class="sheet-group-title" id="notifGroupsTitle">Skupiny</h3>
            <p class="sheet-hint ntf-groups-hint">Hodiny celé třídy přijdou vždy. Dělené hodiny jen pro vybrané skupiny:</p>
            <div class="ntf-chips" id="notifGroups" role="group" aria-labelledby="notifGroupsTitle">${groupsHtml(card, groups)}</div>
            <p class="ntf-groups-note" id="notifGroupsNote" hidden>Aspoň jedna skupina musí zůstat. Když nechcete nic, rozvrh přestaňte sledovat.</p>`;
    }
    html += `<h3 class="sheet-group-title" id="notifWeeksTitle">Týdny</h3>
        <div class="set-list" role="group" aria-labelledby="notifWeeksTitle">
            ${optRow('notifOptNext', 'calendar-range', 'tx', 'Hlídat i příští týden', 'Změny, které škola zadá na příští týden dopředu', card.nextWeek)}
        </div>
        <div class="sheet-actions"><button type="button" class="g-btn ntf-danger" id="notifRemove">${svg('trash-2')}Přestat sledovat</button></div>`;
    return html;
}

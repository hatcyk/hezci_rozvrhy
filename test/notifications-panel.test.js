/**
 * Templates of the Upozornění panel (public/js/notifications-view.js): pure
 * functions that return HTML, no DOM. The behaviour (focus, saving) is in the
 * e2e tests (test/e2e/notification-panel.spec.js); here the words and the
 * structure each state of the panel puts on the screen:
 *  - the delivery status on top, in a word and an icon, with instructions for
 *    the exact problem (blocked per device, iPhone without the home screen);
 *  - the cards and the honest note that notifications go to one device only;
 *  - the detail: switches named by their visible title, the reminder, the
 *    group chips and the weeks.
 */
const test = require('node:test');
const assert = require('node:assert/strict');

const V = () => import('../public/js/notifications-view.js');
const M = () => import('../public/js/notifications-model.js');

const CHANGES = { lesson_removed: true, substitution: true, room_change: true, lesson_added: false, subject_change: false };
const NO_REMINDERS = { next_lesson_room: false, next_lesson_teacher: false, next_lesson_subject: false };
const weeks = (t, extra = {}) => ['Actual', 'Next'].map(scheduleType => ({
    ...t, scheduleType, groupFilters: [], notificationTypes: { changes: { ...CHANGES }, reminders: { ...NO_REMINDERS } }, ...extra,
}));
const CLASS = { type: 'Class', id: 'C2A', name: '2.A' };
const TEACHER = { type: 'Teacher', id: 'T1', name: 'Mgr. Jana Ukázková' };

/** Text bez značek (jak ho přečte uživatel), mezery sloučené. */
const text = (html) => html.replace(/<[^>]+>/g, ' ').replace(/\s+/g, ' ').replace(/ ([.,])/g, '$1').trim();
/** id ikony ve stavu doručení (vedle slova). */
const stateIcon = (html) => (html.match(/id="notifStatusDesc">\s*<svg[^>]*><use href="icons\.svg#([^"]+)"/) || [])[1];
const stateWord = (html) => (html.match(/id="notifStatusDesc">\s*<svg.*?<\/svg><span>([^<]*)<\/span>/s) || [])[1];

test('stav doručení: každý stav má slovo i ikonu', async () => {
    const { statusHtml } = await V();
    const cases = [
        ['on', { cards: 2 }, 'Zapnuto · hlídáme 2 rozvrhy', 'circle-check'],
        ['on', { cards: 0 }, 'Zapnuto · zatím nic nehlídáme', 'circle-check'],
        ['off', { cards: 1 }, 'Vypnuto · nic vám nepřijde', 'bell-off'],
        ['off', { cards: 0 }, 'Vypnuto · nejdřív vyberte rozvrh', 'bell-off'],
        ['blocked', {}, 'Blokováno prohlížečem · nic vám nepřijde', 'circle-x'],
        ['elsewhere', {}, 'Zapnuto, ale sem nepřijdou', 'triangle-alert'],
        ['ios-install', { platform: 'ios' }, 'Na iPhonu chodí jen z plochy', 'triangle-alert'],
        ['unsupported', {}, 'Tento prohlížeč upozornění neumí', 'circle-x'],
    ];
    for (const [status, ctx, word, icon] of cases) {
        const html = statusHtml(status, ctx);
        assert.equal(stateWord(html), word, status);
        assert.equal(stateIcon(html), icon, `${status}: ikona`);
        assert.match(html, /<section class="ntf-status[^"]*" aria-labelledby="notifStatusTitle"/, `${status}: oblast s názvem`);
    }
});

test('přepínač „Posílat upozornění“: jen když je co zapnout; název z nadpisu, popis ze stavu', async () => {
    const { statusHtml } = await V();
    const master = (html) => (html.match(/<input[^>]*id="notifMaster"[^>]*>/) || [])[0];
    assert.match(master(statusHtml('on', { cards: 1 })), /role="switch"[^>]*aria-labelledby="notifStatusTitle" aria-describedby="notifStatusDesc" checked/);
    assert.doesNotMatch(master(statusHtml('off', { cards: 1 })), / checked/);
    // bez rozvrhu není co zapnout, zablokované, iPhone bez plochy a „jinde“ mají vlastní tlačítko nebo návod
    for (const [status, ctx] of [['off', { cards: 0 }], ['blocked', {}], ['ios-install', {}], ['elsewhere', {}], ['unsupported', {}]]) {
        assert.equal(master(statusHtml(status, ctx)), undefined, status);
    }
    // řádek s přepínačem je <label>: klepnutí kamkoli na řádek přepne
    assert.match(statusHtml('on', { cards: 1 }), /<label class="ntf-status-row" for="notifMaster">/);
});

test('během zapínání a vypínání: stav slovem, přepínač zůstává v pořadí fokusu (aria-disabled, ne disabled)', async () => {
    const { statusHtml } = await V();
    const on = statusHtml('off', { cards: 1, busy: 'enabling' });
    assert.equal(stateWord(on), 'Zapínám upozornění…');
    assert.match(on, /aria-busy="true"/);
    assert.match(on, /id="notifMaster"[^>]* checked aria-disabled="true"/);
    assert.doesNotMatch(on, /id="notifMaster"[^>]* disabled/);
    const off = statusHtml('on', { cards: 1, busy: 'disabling' });
    assert.equal(stateWord(off), 'Vypínám upozornění…');
    assert.doesNotMatch(off.match(/<input[^>]*>/)[0], / checked/);
});

test('zablokováno: návod pro toto zařízení ve třech krocích, ostatní zařízení pod „Návod pro jiné zařízení“', async () => {
    const { statusHtml } = await V();
    const own = (html) => text(html.match(/<ol class="ntf-steps">.*?<\/ol>/s)[0]);
    const other = (html) => [...html.matchAll(/<dt>([^<]+)<\/dt>/g)].map(m => m[1]);
    const desk = statusHtml('blocked', { platform: 'desktop' });
    assert.equal((desk.match(/<li>/g) || []).length, 3);
    assert.match(own(desk), /^Klikněte na ikonu vlevo od adresy/);
    assert.match(desk, /id="notifRecheck"[^>]*>.*Zkontrolovat znovu/s);
    assert.deepEqual(other(desk), ['iPhone a iPad (aplikace na ploše)', 'Android (Chrome)', 'Android (aplikace na ploše)']);
    const android = statusHtml('blocked', { platform: 'android' });
    assert.match(own(android), /^Klepněte na ⋮ nabídku vpravo nahoře v Chromu\./);
    assert.deepEqual(other(android), ['iPhone a iPad (aplikace na ploše)', 'Počítač (Chrome, Edge, Firefox, Safari)']);
    const app = statusHtml('blocked', { platform: 'android', standalone: true });
    assert.match(own(app), /^Podržte prst na ikoně Lepšího Rozvrhu/);
    const ios = statusHtml('blocked', { platform: 'ios', standalone: true });
    assert.match(own(ios), /^Otevřete Nastavení iPhonu\. Zvolte Oznámení → Lepší Rozvrh\./);
    // návod pro jiné zařízení je prostý text (bez zvýraznění a skrytých slov pro čtečku)
    assert.doesNotMatch(desk.match(/<dl>.*<\/dl>/s)[0], /<b>|class="vh"/);
});

test('iPhone v Safari: tři kroky na plochu, upozornění, že Safari a plocha nastavení nesdílejí; seznam se nenabízí', async () => {
    const { listHtml } = await V();
    const { cardsFrom } = await M();
    const html = listHtml({ status: 'ios-install', cards: cardsFrom(weeks(CLASS)), platform: 'ios', openItem: CLASS });
    assert.equal((html.match(/<li>/g) || []).length, 3);
    assert.match(text(html), /Dole v Safari klepněte na Sdílet\. Zvolte Přidat na plochu\. Otevřete Lepší Rozvrh z plochy/);
    assert.match(text(html), /Safari a aplikace na ploše si nastavení nepředávají/);
    assert.doesNotMatch(html, /ntf-card|notifAdd|notifQuick|notifPick/);
    assert.doesNotMatch(listHtml({ status: 'unsupported', cards: [], openItem: CLASS }), /notifQuick|notifPick/);
});

test('prázdný seznam: „Sledovat třídu 2.A“ pro otevřený rozvrh, „Vybrat jiný rozvrh“, co se stane potom', async () => {
    const { listHtml, quickLabel } = await V();
    const after = (html) => (html.match(/<p class="sheet-hint ntf-center">([^<]*)<\/p>/) || [])[1];
    const off = listHtml({ status: 'off', cards: [], openItem: CLASS, permission: 'default' });
    assert.match(off, /id="notifQuick" data-type="Class" data-id="C2A">.*Sledovat třídu 2\.A<\/button>/s);
    assert.match(off, /class="g-btn" id="notifPick">.*Vybrat jiný rozvrh<\/button>/s);
    assert.equal(after(off), 'Potom vás prohlížeč požádá o povolení upozornění.');
    assert.equal(after(listHtml({ status: 'off', cards: [], openItem: CLASS, permission: 'granted' })), 'Upozornění se tím zároveň zapnou.');
    // už zapnuto (rozvrhy odebrané): nic se nezapíná, věta by mátla
    assert.equal(after(listHtml({ status: 'on', cards: [], openItem: CLASS, permission: 'granted' })), undefined);
    assert.equal(after(listHtml({ status: 'blocked', cards: [], openItem: CLASS, permission: 'denied' })), undefined);
    // bez otevřeného rozvrhu (nebo učebna, kterou panel nenabízí) je hlavní tlačítko „Vybrat rozvrh“
    const none = listHtml({ status: 'off', cards: [], openItem: null });
    assert.doesNotMatch(none, /notifQuick/);
    assert.match(none, /class="g-btn g-btn--primary ntf-cta" id="notifPick">.*Vybrat rozvrh<\/button>/s);
    assert.equal(quickLabel(TEACHER), 'Sledovat rozvrh: Mgr. Jana Ukázková');
    assert.equal(quickLabel({ type: 'Room', name: 'U15' }), 'Sledovat učebnu U15');
});

test('karty: seznam s nadpisem, karta = viditelný název + shrnutí, „Přidat rozvrh“ a poznámka o jednom zařízení', async () => {
    const { listHtml } = await V();
    const { cardsFrom } = await M();
    const cards = cardsFrom([...weeks(TEACHER), ...weeks(CLASS)]);
    const html = listHtml({ status: 'on', cards, newKey: 'Class:C2A' });
    assert.match(html, /<ul class="set-list ntf-cards" role="list" aria-labelledby="notifListTitle">/);
    const buttons = [...html.matchAll(/<button type="button" class="set-row ntf-card([^"]*)" data-key="([^"]+)">(.*?)<\/button>/gs)];
    assert.deepEqual(buttons.map(b => b[2]), ['Teacher:T1', 'Class:C2A']);
    assert.deepEqual(buttons.map(b => text(b[3])), ['Mgr. Jana Ukázková Odpadá, suplování, jiná učebna', 'Třída 2.A Odpadá, suplování, jiná učebna']);
    assert.deepEqual(buttons.map(b => b[1].trim()), ['', 'is-new'], 'právě přidaná karta krátce zazáří');
    assert.match(html, /id="notifAdd">.*Přidat rozvrh/s);
    assert.match(text(html), /Upozornění chodí jen do jednoho zařízení, do tohoto prohlížeče\. Na dalším telefonu nebo počítači je nastavte zvlášť/);
    // shrnutí skupin podle skutečných skupin třídy, pokud jsou známé
    const grouped = cardsFrom(weeks(CLASS, { groupFilters: ['1.sk', '2.sk'] }));
    const agg = { '1.': ['1.sk'], '2.': ['2.sk'] };
    assert.doesNotMatch(listHtml({ status: 'on', cards: grouped, aggregatedOf: () => agg }), /skupin/);
    assert.match(listHtml({ status: 'on', cards: grouped, aggregatedOf: () => ({ ...agg, '3.': ['3.sk'] }) }), /jen 1\. a 2\. skupina/);
});

test('hledání: řádek „přidat“ a „sledujete“; název začíná viditelným jménem (Label in Name)', async () => {
    const { pickRowHtml, addHtml, ADD_TEXTS } = await V();
    const add = pickRowHtml({ type: 'Class', id: 'C1A', name: '1.A' });
    assert.match(add, /<button type="button" class="sr-pick" data-type="Class" data-id="C1A">/);
    assert.equal(text(add), '1.A třída přidat ke sledovaným');
    assert.match(add, /<span class="vh">přidat ke sledovaným<\/span>/);
    assert.equal(text(pickRowHtml({ type: 'Teacher', id: 'T1', name: 'Mgr. Jana Ukázková' }, { watched: true })), 'Mgr. Jana Ukázková vyučující sledujete');
    const field = addHtml();
    assert.match(field, /<input type="search" id="notifSearch"[^>]*aria-label="Hledat třídu nebo vyučujícího"[^>]*aria-describedby="notifSearchStatus"/);
    assert.match(field, /placeholder="Hledat třídu nebo vyučujícího"/, 'placeholder říká totéž co název');
    assert.match(field, /id="notifSearchStatus" role="status"/);
    assert.match(field, /<div class="ntf-results" id="notifResults"/, 'vlastní kontejner, ne .search-results z postranního panelu');
    assert.equal(ADD_TEXTS.empty('xyz'), 'Nic jsme nenašli pro „xyz“');
    assert.equal(ADD_TEXTS.more(3), 'a další 3, upřesněte hledání');
});

test('detail: pět druhů změn slovy z rozvrhu, přepínač pojmenovaný viditelným nadpisem a popsaný řádkem pod ním', async () => {
    const { detailHtml } = await V();
    const { cardsFrom } = await M();
    const card = cardsFrom(weeks(CLASS))[0];
    const html = detailHtml(card, { status: 'on', groups: { state: 'ready', aggregated: { '1.': ['1.sk'], '2.': ['2.sk'] } } });
    const switches = [...html.matchAll(/<input type="checkbox" role="switch" class="g-switch" id="([^"]+)" aria-labelledby="([^"]+)" aria-describedby="([^"]+)"( checked)?>/g)];
    assert.deepEqual(switches.map(s => s[1]), ['notifOpt-lesson_removed', 'notifOpt-substitution', 'notifOpt-room_change', 'notifOpt-lesson_added', 'notifOpt-subject_change', 'notifOptReminder', 'notifOptNext']);
    for (const s of switches) {
        assert.equal(s[2], `${s[1]}-l`);
        assert.equal(s[3], `${s[1]}-d`);
    }
    const title = (id) => html.match(new RegExp(`id="${id}-l">([^<]+)<`))[1];
    assert.deepEqual(switches.map(s => title(s[1])), ['Odpadá', 'Suplování', 'Jiná učebna', 'Přidaná hodina', 'Jiný předmět', 'Připomenout 5 minut předem', 'Hlídat i příští týden']);
    assert.deepEqual(switches.map(s => !!s[4]), [true, true, true, false, false, false, true]);
    // skupiny: čipy s „1. skupina“, stisknuté = vybrané (uloženo [] = všechny)
    assert.deepEqual([...html.matchAll(/class="cal-chip ntf-chip" data-group="([^"]+)" aria-pressed="(true|false)">.*?<\/svg>([^<]+)<\/button>/g)].map(m => [m[1], m[2], m[3]]),
        [['1.', 'true', '1. skupina'], ['2.', 'true', '2. skupina']]);
    assert.match(text(html), /Hodiny celé třídy přijdou vždy\. Dělené hodiny jen pro vybrané skupiny:/);
    assert.match(html, /id="notifRemove">.*Přestat sledovat/s);
    // vyučující skupiny nemá
    assert.doesNotMatch(detailHtml(cardsFrom(weeks(TEACHER))[0], { status: 'on' }), /notifGroups/);
});

test('detail: skupiny se načítají, nejdou načíst, třída je nemá', async () => {
    const { groupsHtml } = await V();
    const { cardsFrom } = await M();
    const card = cardsFrom(weeks(CLASS))[0];
    assert.match(groupsHtml(card, { state: 'loading' }), /Načítám skupiny třídy…/);
    assert.match(groupsHtml(card, null), /Načítám skupiny třídy…/);
    assert.match(groupsHtml(card, { state: 'error' }), /nepodařilo načíst/);
    assert.match(groupsHtml(card, { state: 'none', aggregated: {} }), /nemá dělené hodiny, přijdou všechny její změny/);
    // uloženo jen 2.sk: stisknutý jen druhý čip, nevybraný má „+“
    const two = cardsFrom(weeks(CLASS, { groupFilters: ['2.sk'] }))[0];
    const html = groupsHtml(two, { state: 'ready', aggregated: { '1.': ['1.sk'], '2.': ['2.sk'] } });
    assert.match(html, /data-group="1\." aria-pressed="false"><svg[^>]*><use href="icons\.svg#plus">/);
    assert.match(html, /data-group="2\." aria-pressed="true"><svg[^>]*><use href="icons\.svg#check">/);
});

test('detail: poznámka, když upozornění teď nechodí, a když se týdny liší', async () => {
    const { detailHtml } = await V();
    const { cardsFrom } = await M();
    const card = cardsFrom(weeks(CLASS))[0];
    assert.doesNotMatch(detailHtml(card, { status: 'on' }), /notifDetailStatus/);
    assert.match(detailHtml(card, { status: 'off' }), /id="notifDetailStatus">.*Upozornění máte vypnutá/s);
    assert.match(detailHtml(card, { status: 'blocked' }), /id="notifDetailStatus">.*Prohlížeč upozornění blokuje/s);
    assert.match(detailHtml(card, { status: 'elsewhere' }), /id="notifDetailStatus">.*Tento prohlížeč nemá povolená upozornění/s);
    const mixed = cardsFrom([weeks(CLASS)[0], { ...weeks(CLASS)[1], groupFilters: ['1.sk'] }])[0];
    assert.match(detailHtml(mixed, { status: 'on' }), /id="notifMixedNote">.*Tento a příští týden máte nastavené jinak/s);
});

test('připomínka: ukázka zprávy, když je zapnutá; kde teď chodí, když je zapnutá u jiného rozvrhu', async () => {
    const { reminderExtraHtml } = await V();
    const { cardsFrom, setReminder } = await M();
    const list = [...weeks(CLASS), ...weeks(TEACHER)];
    const [cls, tch] = cardsFrom(setReminder(list, 'Teacher:T1', true));
    assert.equal(reminderExtraHtml(cls, []), '', 'nic k řečení: kontejner se schová (:empty)');
    assert.equal(text(reminderExtraHtml(cls, [tch])), 'Připomínky teď chodí z rozvrhu Mgr. Jana Ukázková. Přijde vždy jen jedna, zapnutím je přesunete sem.');
    const on = reminderExtraHtml(tch, []);
    assert.match(on, /role="img" aria-label="Ukázka připomínky: Za 5 minut: MAT\. U15, MAT, P\. Novák"/);
    assert.match(on, /<p class="ntf-preview-cap" aria-hidden="true">Takhle bude vypadat<\/p>/);
    // starší data: zapnuto u dvou rozvrhů
    assert.match(text(reminderExtraHtml(tch, [cls])), /Připomínku máte zapnutou i u rozvrhu Třída 2\.A\. Před hodinou přijde vždy jen jedna, přednost má třída\./);
});

test('zvonek a nabídka „⋯“: stav slovem pro každý stav doručení', async () => {
    const { BELL_WORD, MENU_WORD } = await V();
    const statuses = ['on', 'off', 'blocked', 'elsewhere', 'ios-install', 'unsupported'];
    for (const s of statuses) {
        assert.ok(BELL_WORD[s], `zvonek: ${s}`);
        assert.ok(MENU_WORD[s], `nabídka: ${s}`);
    }
    assert.equal(BELL_WORD.on, 'zapnuta');
    assert.equal(MENU_WORD.blocked, 'blokováno');
});

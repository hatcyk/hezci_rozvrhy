// WCAG 2.5.3 Label in Name: přístupný název tlačítka hodiny obsahuje text,
// který je na tlačítku vidět (zkratku předmětu, jméno, učebnu, stav), takže
// hlasové ovládání najde tlačítko podle toho, co uživatel vidí. Pravidlo axe
// label-content-name-mismatch je experimentální, proto vlastní kontrola.
const { test, expect } = require('./support/fixtures');

/**
 * U každého tlačítka viditelné kousky textu (text viditelných listových
 * prvků; pás přehledu skládá víc údajů do jednoho prvku, ty se dělí na
 * „DEJ / FYZ“, „A101, U11“ a „2. sk U11“) a název, který čte čtečka.
 */
function lessonLabels(page, selector) {
  return page.locator(selector).evaluateAll((buttons) => buttons.map((btn) => {
    const pieces = [];
    const walker = document.createTreeWalker(btn, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const el = node.parentElement;
      if (el.closest('.sr-only, .vh')) continue;
      if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) continue;
      const text = node.textContent.replace(/\s+/g, ' ').trim();
      if (!text) continue;
      for (const piece of text.split(/\s+\/\s+|,\s+(?=\S+$)|(?<=\bsk)\s+(?=\S+$)/)) {
        // jen oddělovače a zástupná pomlčka nejsou text k vyslovení
        if (/[\p{L}\p{N}]/u.test(piece)) pieces.push(piece.replace(/\.{3}$/, ''));
      }
    }
    return { pieces, visible: btn.innerText.replace(/\s+/g, ' ').trim() };
  }));
}

async function check(page, selector, min) {
  const buttons = page.locator(selector);
  const labels = await lessonLabels(page, selector);
  expect(labels.length, `tlačítek ${selector}`).toBeGreaterThanOrEqual(min);
  const problems = [];
  for (let i = 0; i < labels.length; i++) {
    // název tak, jak ho z obsahu a ARIA skládá prohlížeč pro čtečku
    const name = await buttons.nth(i).evaluate((el) => {
      const hidden = (n) => n.nodeType === 1 && (n.getAttribute('aria-hidden') === 'true');
      const read = (n) => (n.nodeType === 3 ? n.textContent : hidden(n) ? '' : [...n.childNodes].map(read).join(' '));
      return (el.getAttribute('aria-label') || read(el)).replace(/\s+/g, ' ').trim();
    });
    await expect(buttons.nth(i)).toHaveAccessibleName(name.replace(/ ,/g, ','));
    expect(labels[i].pieces.length, `tlačítko ${i} má viditelný text`).toBeGreaterThan(0);
    const lower = name.toLowerCase();
    const missing = labels[i].pieces.filter(p => !lower.includes(p.toLowerCase()));
    if (missing.length) problems.push(`„${labels[i].visible}“: v názvu „${name}“ chybí ${missing.map(m => `„${m}“`).join(', ')}`);
    // věta, ne výčet s opakováním: žádná část se v názvu neopakuje
    const parts = name.split(/[,;:] /).map(s => s.trim().toLowerCase()).filter(s => s.length > 3);
    const repeated = parts.filter((s, k) => parts.indexOf(s) !== k && !/^\d+\. sk$/.test(s));
    if (repeated.length && !name.includes('dělená hodina')) problems.push(`„${name}“ opakuje ${repeated.join(', ')}`);
  }
  expect(problems).toEqual([]);
}

test.describe('Label in Name: tlačítka hodin', () => {
  test('Přehled: pás hodin', async ({ page, app, isMobile }) => {
    test.skip(!isMobile, 'pás hodin je na mobilu');
    await app.open('/');
    await app.timetableReady();
    await check(page, '#ovStrip .ov-h', 5);
    // probíhající hodina ukazuje „Teď“ místo času
    await expect(page.locator('#ovStrip .ov-h.cur .t')).toHaveText('Teď');
    await expect(page.locator('#ovStrip .ov-h.cur')).toHaveAccessibleName(/^1\. hodina, teď, 8:00–8:45, /);
  });

  for (const selected of ['Class:C2A', 'Teacher:T1', 'Room:R11']) {
    test(`Den (${selected.split(':')[0]})`, async ({ page, app, isMobile }) => {
      await app.open('/', { selected, ...(isMobile ? {} : { layout: 'day' }) });
      await expect(page.locator('html')).not.toHaveAttribute('data-loading', 'true');
      await expect(page.locator('.lesson').first()).toBeAttached();
      await app.openDay(isMobile);
      await check(page, '#timetable .lesson', 3);
    });
  }

  test('Týden', async ({ page, app, isMobile }) => {
    test.skip(isMobile, 'Týden je rozvržení počítače');
    await app.open('/');
    await app.timetableReady();
    await check(page, '#timetable .lesson', 20);
    // i úzké sloupce se zkratkami
    await page.setViewportSize({ width: 1100, height: 800 });
    await check(page, '#timetable .lesson', 20);
  });
});

/**
 * Ovládací prvky panelu Upozornění a jejich viditelný popisek: text prvku
 * (bez skrytých slov pro čtečku), u přepínače text prvku, na který ukazuje
 * aria-labelledby. Prvky jen s ikonou (Zpět, Zavřít) se přeskočí.
 */
function panelLabels(page) {
  return page.locator('#notificationModal').evaluate((root) => {
    const visibleText = (el) => {
      let out = '';
      const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
      for (let n = walker.nextNode(); n; n = walker.nextNode()) {
        const p = n.parentElement;
        if (p.closest('.vh, .sr-only, [aria-hidden="true"]')) continue;
        if (!p.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) continue;
        out += ` ${n.textContent}`;
      }
      return out.replace(/\s+/g, ' ').trim();
    };
    const out = [];
    root.querySelectorAll('button, [role="switch"], input[type="search"]').forEach((el, i) => {
      el.dataset.lin = String(i);
      if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true }) || el.closest('#debugSimulateSection')) return;
      let visible = '';
      if (el.getAttribute('aria-labelledby')) visible = visibleText(document.getElementById(el.getAttribute('aria-labelledby')));
      else if (el.matches('input[type="search"]')) visible = el.placeholder;
      else visible = visibleText(el);
      out.push({ i, visible, html: el.outerHTML.slice(0, 80) });
    });
    return out;
  });
}

const reEscape = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

async function checkPanel(page, min) {
  // nový krok přijíždí s průhledností od nuly: počkat, až je vidět
  await page.waitForFunction(() => document.getAnimations().every(a => a.playState !== 'running' || a.effect.getComputedTiming().iterations === Infinity));
  const items = (await panelLabels(page)).filter(x => x.visible);
  expect(items.length, 'prvků s viditelným popiskem').toBeGreaterThanOrEqual(min);
  for (const { i, visible } of items) {
    // název začíná přesně tím, co je vidět (hlasové ovládání: „klepni na Třída 2.A“)
    await expect(page.locator(`#notificationModal [data-lin="${i}"]`), visible).toHaveAccessibleName(new RegExp(`^${reEscape(visible)}`));
  }
}

test.describe('Label in Name: panel Upozornění', () => {
  const entry = (t, scheduleType) => ({ ...t, scheduleType, groupFilters: [], notificationTypes: { changes: { lesson_removed: true, substitution: true, room_change: true }, reminders: {} } });
  const WATCHED = ['Actual', 'Next'].flatMap(w => [entry({ type: 'Teacher', id: 'T1', name: 'Mgr. Jana Ukázková' }, w), entry({ type: 'Class', id: 'C2A', name: '2.A' }, w)]);

  test('seznam, hledání, detail a prázdný stav: název každého prvku začíná jeho viditelným popiskem', async ({ page, app, isMobile }) => {
    let watched = WATCHED;
    await page.route('**/api/fcm/preferences/*', (route) => route.fulfill({ json: { watchedTimetables: watched, notificationsEnabled: true, hasTokens: true } }));
    await page.route('**/api/fcm/update-preferences', (route) => { watched = route.request().postDataJSON().watchedTimetables; return route.fulfill({ json: { success: true } }); });
    await page.route('**/api/groups/*', (route) => route.fulfill({ json: { groups: ['1.sk', '2.sk'] } }));
    await app.open('/', { push: { permission: 'granted' } });
    await app.timetableReady();
    if (isMobile) { await page.click('#moreBtn'); await page.click('#notifMenuBtn'); } else await page.click('#notificationBell');
    const panel = page.locator('#notificationModal');
    await expect(panel.getByRole('button', { name: /^Třída 2\.A / })).toBeVisible();
    // karty: přepínač stavu, dvě karty (název + shrnutí), „Přidat rozvrh“
    await checkPanel(page, 4);
    await expect(panel.getByRole('button', { name: /^Třída 2\.A / })).toHaveAccessibleName('Třída 2.A Odpadá, suplování, jiná učebna');

    await panel.getByRole('button', { name: 'Přidat rozvrh' }).click();
    await expect(panel.locator('#notifResults .sr-pick').first()).toBeVisible();
    // pole hledání a řádky výsledků („1.A třída“ → „1.A třída přidat ke sledovaným“)
    await checkPanel(page, 6);
    await expect(panel.getByRole('button', { name: '1.A třída přidat ke sledovaným' })).toBeVisible();
    await page.keyboard.press('Escape');

    await panel.getByRole('button', { name: /^Třída 2\.A / }).click();
    await expect(panel.locator('.ntf-chip').first()).toBeVisible();
    // sedm přepínačů, dva čipy skupin, „Přestat sledovat“
    await checkPanel(page, 10);
    await expect(panel.getByRole('switch', { name: 'Jiná učebna' })).toBeVisible();

    await panel.getByRole('button', { name: 'Přestat sledovat' }).click();
    await panel.getByRole('button', { name: /^Mgr\. Jana Ukázková / }).click();
    await panel.getByRole('button', { name: 'Přestat sledovat' }).click();
    await expect(panel.getByText('Zatím nic nesledujete')).toBeVisible();
    // „Sledovat třídu 2.A“, „Vybrat jiný rozvrh“
    await checkPanel(page, 3);
  });
});

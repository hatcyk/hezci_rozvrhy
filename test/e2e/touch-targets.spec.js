// Dotykové cíle na telefonu a tabletu: segmentové přepínače (Dnes/Zítra, Stálý/Aktuální/Příští,
// Tento týden…) mají mít aspoň 44 px na výšku. Dřív měly 36–38 px (.g-seg > button), na prstu se špatně trefovaly.
// Počítač (≥ 1080 px) zůstává beze změny; test běží jen v projektu „mobil“.
const { test, expect } = require('./support/fixtures');

const MIN = 44;

/** Výšky viditelných tlačítek pod selektorem, které jsou menší než MIN (text pro hlášku). */
function tooSmall(page, selector) {
  return page.locator(selector).evaluateAll((els, min) => els
    .filter(e => e.offsetParent !== null)
    .map(e => ({ text: e.textContent.trim(), h: Math.round(e.getBoundingClientRect().height) }))
    .filter(x => x.h < min)
    .map(x => `„${x.text}“ ${x.h} px`), MIN);
}

for (const [name, url, opensDay, selector] of [
  ['změny: rychlé dny', '/?view=changes', false, '#changesQuickDays > button'],
  ['společné volno: týden', '/?view=common&with=Teacher:T1,Class:C2A', false, '#commonWeek > button'],
  ['den: stálý, aktuální, příští', '/', true, '.schedule-type-btn'],
]) {
  for (const width of [390, 768]) {
    test(`${name}: aspoň ${MIN} px při šířce ${width}`, async ({ page, app, isMobile }) => {
      test.skip(!isMobile, 'jen telefon a tablet');
      await page.setViewportSize({ width, height: 844 });
      await app.open(url, { reducedMotion: 'reduce' });
      if (opensDay) {
        await app.timetableReady();
        await app.openDay(true);
      }
      await expect(page.locator(selector).first()).toBeVisible();
      expect(await tooSmall(page, selector), `segment menší než ${MIN} px`).toEqual([]);
    });
  }
}

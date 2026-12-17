// Můj rozvrh (Nastavení): třída a skupiny uživatele, start na vlastní třídě, přehled jen s vlastními
// hodinami, dělená hodina v seznamu jako jeden blok. A spodní lišta: kapka vybrané záložky a tah prstem.
const { test, expect, axeViolations } = require('./support/fixtures');

const MINE = JSON.stringify({ id: 'C2A', groups: ['1.sk'] });
const WED_NOON = '2026-11-04T12:10:00+01:00'; // středa před 6. hodinou, která je dělená na skupiny

test.describe('Můj rozvrh', () => {
    test('třída a skupina z Nastavení zúží přehled na moje hodiny', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'přehled je na telefonu');
        await app.open('/', { time: WED_NOON });
        await app.timetableReady();
        await expect(page.locator('.now-big')).toContainText('A102'); // bez nastavení obě skupiny

        await page.click('#settingsToggle');
        await expect(page.locator('#settingsMyGroupsBox')).toBeHidden();
        await page.selectOption('#settingsMyClass', { label: '2.A' });
        const chip = page.locator('#settingsMyGroups label', { hasText: '1.sk' });
        await chip.click();
        await expect(chip.locator('input')).toBeChecked();
        expect(await page.evaluate(() => localStorage.getItem('myTimetable'))).toBe(MINE);
        expect(await axeViolations(page, { include: '#settingsModal' })).toEqual([]);
        await page.click('#settingsModalClose');

        await expect(page.locator('.now-big')).toContainText('U12');
        await expect(page.locator('.now-big')).not.toContainText('A102');
    });

    test('aplikace se otevře na mé třídě, i když byl naposledy otevřený jiný rozvrh', async ({ app }) => {
        await app.open('/', { selected: 'Class:C1A', storage: { myTimetable: MINE } });
        await app.timetableReady('2.A');
    });

    test('odkaz na jiný rozvrh má přednost před mou třídou', async ({ app }) => {
        await app.open('/?type=Class&id=C1A', { storage: { myTimetable: MINE } });
        await app.timetableReady('1.A');
    });

    test('seznam: dělená hodina je jeden blok, cizí skupina ztlumená', async ({ page, app, isMobile }) => {
        test.skip(!isMobile, 'seznam je rozvržení pro telefon');
        await app.open('/?type=Class&id=C2A&day=2', { layout: 'compact-list', time: WED_NOON, storage: { myTimetable: MINE } });
        await app.timetableReady();
        const box = page.locator('.ls-split-box');
        await expect(box).toHaveCount(1);
        await expect(box.locator('.ls-row')).toHaveCount(2);
        await expect(box.locator('.ls-row.is-other-group')).toHaveCount(1);
        await expect(box.locator('.ls-row.is-other-group')).toContainText('2. sk');
        // mimo dělenou hodinu nic ztlumeného
        await expect(page.locator('.ls-item:not(.ls-split) .is-other-group')).toHaveCount(0);
        expect(await axeViolations(page, { include: '.ls' })).toEqual([]);
    });
});

test.describe('spodní lišta', () => {
    test.beforeEach(({ isMobile }) => test.skip(!isMobile, 'spodní lišta je na telefonu'));

    test('kapka stojí pod vybranou záložkou a lišta se nedá označit', async ({ page, app }) => {
        await app.open('/');
        await app.timetableReady();
        const at = () => page.evaluate(() => {
            const pill = document.querySelector('.vn-pill').getBoundingClientRect();
            const on = document.querySelector('#viewNav a[aria-current]').getBoundingClientRect();
            return Math.abs((pill.left + pill.right) / 2 - (on.left + on.right) / 2);
        });
        expect(await at()).toBeLessThan(2);
        await page.click('#viewNav a[data-view="rooms"]');
        await expect(page.locator('#viewNav a[data-view="rooms"]')).toHaveAttribute('aria-current', 'page');
        await expect.poll(at).toBeLessThan(2);
        const css = await page.evaluate(() => {
            const s = getComputedStyle(document.getElementById('viewNav'));
            return [s.userSelect || s.webkitUserSelect, s.touchAction];
        });
        expect(css).toEqual(['none', 'none']);
    });

    test('tah prstem po liště otevře záložku, na které prst skončil; ťuknutí pak funguje dál', async ({ page, app }) => {
        await app.open('/');
        await app.timetableReady();
        await page.evaluate(() => {
            const nav = document.getElementById('viewNav');
            const r = nav.getBoundingClientRect();
            const y = r.top + r.height / 2;
            const ev = (type, x) => nav.dispatchEvent(new PointerEvent(type, { bubbles: true, cancelable: true, pointerId: 7, pointerType: 'touch', isPrimary: true, clientX: x, clientY: y }));
            ev('pointerdown', r.left + r.width * 0.1);
            ev('pointermove', r.left + r.width * 0.4);
            ev('pointermove', r.left + r.width * 0.9);
            window.__dragging = nav.classList.contains('is-dragging') && nav.querySelector('a.is-target').dataset.view;
            ev('pointerup', r.left + r.width * 0.9);
        });
        expect(await page.evaluate(() => window.__dragging)).toBe('common');
        await expect(page.locator('#viewNav a[data-view="common"]')).toHaveAttribute('aria-current', 'page');
        await expect(page.locator('#viewNav')).not.toHaveClass(/is-dragging/);
        await page.locator('#viewNav a[data-view="changes"]').tap();
        await expect(page.locator('#viewNav a[data-view="changes"]')).toHaveAttribute('aria-current', 'page');
    });

    test('dokument je vysoký jako celá obrazovka (iOS jinak pod panelem zmenší viewport)', async ({ page, app }) => {
        await app.open('/');
        await app.timetableReady();
        const [min, h] = await page.evaluate(() => [parseFloat(getComputedStyle(document.documentElement).minHeight), window.innerHeight]);
        expect(min).toBeGreaterThanOrEqual(h);
    });
});

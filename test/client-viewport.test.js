/**
 * Visible area above the on-screen keyboard (public/js/viewport.js).
 * iOS Safari and the installed app do not shrink the layout viewport for the
 * keyboard: it covers the page, and iOS may pan the visible part down to show
 * the focused field. position: fixed counts from the layout viewport, so a
 * bottom sheet ended behind the keyboard or under the status bar (photos
 * 7805, 7807). viewport.js keeps the visible area in CSS variables, flags an
 * open keyboard and locks the page behind a sheet. Fake visualViewport and
 * document, numbers from the iOS 26.5 simulator (iPhone 17, web app).
 */
const test = require('node:test');
const assert = require('node:assert/strict');

const mod = () => import('../public/js/viewport.js');

function fakeRoot(clientHeight) {
    const props = new Map();
    const attrs = new Map();
    return {
        clientHeight,
        props, attrs,
        style: { setProperty: (k, v) => props.set(k, v), removeProperty: (k) => props.delete(k) },
        setAttribute: (k, v) => attrs.set(k, v),
        removeAttribute: (k) => attrs.delete(k),
    };
}

function fakeWindow({ innerHeight, vv }) {
    const visualViewport = Object.assign(new EventTarget(), vv);
    return Object.assign(new EventTarget(), { innerHeight, visualViewport });
}

test('visibleArea: keyboard closed, keyboard open, panned by iOS, pinch zoom, no visualViewport', async () => {
    const { visibleArea } = await mod();
    // web app on the home screen: innerHeight 874, clientHeight 812 (without the status bar)
    assert.deepEqual(visibleArea({ innerHeight: 874, clientHeight: 812, vvHeight: 874, vvTop: 0, scale: 1 }),
        { top: 0, height: 874, keyboard: false });
    assert.deepEqual(visibleArea({ innerHeight: 874, clientHeight: 812, vvHeight: 471, vvTop: 0, scale: 1 }),
        { top: 0, height: 471, keyboard: true }, 'Czech keyboard with the bar above it: 403 px');
    assert.deepEqual(visibleArea({ innerHeight: 874, clientHeight: 812, vvHeight: 471, vvTop: 350, scale: 1 }),
        { top: 350, height: 471, keyboard: true }, 'iOS panned the visible part down (7807)');
    assert.deepEqual(visibleArea({ innerHeight: 844, clientHeight: 844, vvHeight: 780, vvTop: 0, scale: 1 }),
        { top: 0, height: 780, keyboard: false }, 'Safari toolbar or a small change is not a keyboard');
    assert.equal(visibleArea({ innerHeight: 874, clientHeight: 812, vvHeight: 437, vvTop: 120, scale: 2 }), null,
        'pinch zoom (browser tab only: the installed app has it off, base.css display-mode media query, test/client-pwa.test.js): the page keeps its layout');
    assert.equal(visibleArea({ innerHeight: 874, clientHeight: 812, vvHeight: undefined, vvTop: 0, scale: 1 }), null);
});

/** Atrapa okna s visualViewport a řízeným requestAnimationFrame (frame() spustí čekající zápisy). */
function fakeWindowRaf({ innerHeight, vv }) {
    const win = fakeWindow({ innerHeight, vv });
    const queue = [];
    win.requestAnimationFrame = (fn) => { queue.push(fn); return queue.length; };
    win.frame = () => queue.splice(0).forEach((fn) => fn());
    win.pending = () => queue.length;
    return win;
}

/** Atrapa otevřeného panelu: počítá zápisy vlastností (každý zápis = přepočet stylů). */
function fakeSheet() {
    const props = new Map();
    const sheet = { props, writes: 0, style: {
        setProperty: (k, v) => { sheet.writes++; props.set(k, v); },
        removeProperty: (k) => props.delete(k),
    } };
    return sheet;
}

test('watchVisibleArea: proměnné jdou na otevřený panel, data-keyboard na <html>', async () => {
    const { watchVisibleArea } = await mod();
    const root = fakeRoot(812);
    const sheet = fakeSheet();
    const win = fakeWindowRaf({ innerHeight: 874, vv: { height: 874, offsetTop: 0, scale: 1 } });
    const watch = watchVisibleArea(win, root, () => [sheet]);
    assert.equal(sheet.props.has('--vv-h'), false, 'bez klávesnice se proměnné nepíšou (fallback v CSS)');
    assert.equal(sheet.writes, 0, 'otevření bez klávesnice nic nepřepočítá');
    assert.equal(root.props.has('--vv-h'), false, '<html> nedostane proměnné');
    assert.equal(root.attrs.has('data-keyboard'), false);

    win.visualViewport.height = 471;
    win.visualViewport.dispatchEvent(new Event('resize'));
    win.frame();
    assert.equal(sheet.props.get('--vv-h'), '471px');
    assert.equal(root.attrs.has('data-keyboard'), true);

    win.visualViewport.offsetTop = 350;
    win.visualViewport.dispatchEvent(new Event('scroll'));
    win.frame();
    assert.equal(sheet.props.get('--vv-top'), '350px', 'iOS panned the visible part');

    win.visualViewport.height = 874;
    win.visualViewport.offsetTop = 0;
    win.visualViewport.dispatchEvent(new Event('resize'));
    win.frame();
    assert.equal(root.attrs.has('data-keyboard'), false);
    assert.equal(sheet.props.has('--vv-h'), false, 'klávesnice zavřená: proměnné pryč');

    win.visualViewport.height = 471;
    win.visualViewport.dispatchEvent(new Event('resize'));
    win.frame();
    assert.equal(sheet.props.get('--vv-h'), '471px');

    win.visualViewport.scale = 2;
    win.visualViewport.dispatchEvent(new Event('resize'));
    win.frame();
    assert.equal(sheet.props.has('--vv-h'), false, 'pinch zoom drops the variables (CSS falls back to the layout)');
    watch.stop();
});

test('watchVisibleArea: události v jednom snímku = jeden zápis, stejné hodnoty = žádný', async () => {
    const { watchVisibleArea } = await mod();
    const sheet = fakeSheet();
    // klávesnice otevřená (674 z 874): každý krok o 15 px, všechno v jednom snímku
    const win = fakeWindowRaf({ innerHeight: 874, vv: { height: 674, offsetTop: 0, scale: 1 } });
    const watch = watchVisibleArea(win, fakeRoot(812), () => [sheet]);
    const start = sheet.writes;
    for (let i = 0; i < 10; i++) {
        win.visualViewport.height = 674 - 15 * (i + 1);
        win.visualViewport.dispatchEvent(new Event('resize'));
        win.visualViewport.dispatchEvent(new Event('scroll'));
    }
    assert.equal(win.pending(), 1, 'jeden čekající zápis pro celý snímek');
    win.frame();
    assert.equal(sheet.writes - start, 2, 'jeden zápis top a výšky na panel');
    assert.equal(sheet.props.get('--vv-h'), `${674 - 150}px`, 'ukázka poslední hodnoty');

    const before = sheet.writes;
    for (let i = 0; i < 10; i++) win.visualViewport.dispatchEvent(new Event('scroll'));
    win.frame();
    assert.equal(sheet.writes, before, 'stejné hodnoty: žádný zápis');
    watch.stop();
});

test('watchVisibleArea: zavření klávesnice bez události visualViewport (jen window) vrátí výšku a příznak', async () => {
    const { watchVisibleArea } = await mod();
    const root = fakeRoot(812);
    const sheet = fakeSheet();
    const win = fakeWindowRaf({ innerHeight: 874, vv: { height: 874, offsetTop: 0, scale: 1 } });
    const watch = watchVisibleArea(win, root, () => [sheet]);
    win.visualViewport.height = 471;
    win.visualViewport.dispatchEvent(new Event('resize'));
    win.frame();
    assert.equal(root.attrs.has('data-keyboard'), true, 'keyboard open');

    win.innerHeight = 874;
    win.visualViewport.height = 874;
    win.dispatchEvent(new Event('resize'));
    win.frame();
    assert.equal(root.attrs.has('data-keyboard'), false, 'the window resize must count too');
    assert.equal(sheet.props.has('--vv-h'), false, 'the panel is back to the CSS fallback');
    watch.stop();
});

test('watchVisibleArea: refresh zapíše na panel, který přibyl; stop uklidí všechno a dál nic nezapisuje', async () => {
    const { watchVisibleArea } = await mod();
    const root = fakeRoot(812);
    const first = fakeSheet();
    const second = fakeSheet();
    let open = [first];
    const win = fakeWindowRaf({ innerHeight: 874, vv: { height: 471, offsetTop: 0, scale: 1 } });
    const watch = watchVisibleArea(win, root, () => open);
    assert.equal(first.props.get('--vv-h'), '471px');
    open = [first, second];
    watch.refresh();
    assert.equal(second.props.get('--vv-h'), '471px', 'vnořený panel dostane oblast hned');

    watch.stop();
    assert.equal(first.props.has('--vv-h'), false, 'stop vyčistí panely');
    assert.equal(second.props.has('--vv-h'), false);
    assert.equal(root.attrs.has('data-keyboard'), false);
    win.visualViewport.height = 300;
    win.visualViewport.dispatchEvent(new Event('resize'));
    win.frame();
    assert.equal(root.attrs.has('data-keyboard'), false, 'po stop se nic nezapisuje');
});

test('watchVisibleArea: bez visualViewport nic nedělá', async () => {
    const { watchVisibleArea } = await mod();
    const watch = watchVisibleArea({ innerHeight: 800, addEventListener() {}, removeEventListener() {} }, fakeRoot(800), () => [fakeSheet()]);
    assert.equal(typeof watch.stop, 'function');
    watch.refresh();
    watch.stop();
});

test('scroll lock: the page behind a sheet keeps its place and returns to it, nested locks count', async () => {
    const { createScrollLock } = await mod();
    const body = { style: {} };
    const scrolls = [];
    const win = { scrollY: 640, scrollTo: (o) => { scrolls.push(o); win.scrollY = o.top; } };
    const lock = createScrollLock(win, body);
    lock.lock();
    assert.deepEqual({ ...body.style }, { position: 'fixed', top: '-640px', left: '0px', right: '0px' });
    win.scrollY = 0; // a fixed body has nothing to scroll
    lock.lock(); // a second sheet on top
    lock.unlock();
    assert.equal(body.style.position, 'fixed', 'still one sheet open');
    lock.unlock();
    assert.deepEqual({ ...body.style }, { position: '', top: '', left: '', right: '' });
    assert.deepEqual(scrolls, [{ top: 640, left: 0, behavior: 'instant' }]);
    lock.unlock(); // extra unlock is harmless
    assert.equal(scrolls.length, 1);
});

// Prvek pro touchMoveBlocked: posuvník s výškou obsahu a okna, předek přes parentElement.
const node = (tag, overflowY = 'visible', size = null, parent = null) =>
    ({ nodeType: 1, tagName: tag, overflowY, parentElement: parent, scrollTop: 0, scrollHeight: size ? size[0] : 0, clientHeight: size ? size[1] : 0 });

test('touchMoveBlocked: a drag goes only to a list that can still scroll that way, never past the sheet', async () => {
    const { touchMoveBlocked } = await mod();
    const styleOf = (el) => ({ overflowY: el.overflowY });
    const html = node('HTML', 'auto', [2000, 844]); // the page behind could pan (keyboard open)
    const dialog = node('DIALOG', 'hidden', null, html);
    const body = node('DIV', 'visible', null, dialog);
    const list = node('DIV', 'auto', [1200, 300], body);
    const row = node('BUTTON', 'visible', null, list);
    const field = node('INPUT', 'visible', null, body);

    // the list at its top: finger up (content goes down) scrolls it, finger down would pan the page
    assert.equal(touchMoveBlocked(row, -12, styleOf), false, 'list at the top, finger up');
    assert.equal(touchMoveBlocked(row, 12, styleOf), true, 'list at the top, finger down');
    list.scrollTop = 450;
    assert.equal(touchMoveBlocked(row, 12, styleOf), false, 'list in the middle, finger down');
    assert.equal(touchMoveBlocked(row, -12, styleOf), false, 'list in the middle, finger up');
    list.scrollTop = 900; // 900 + 300 = 1200: at the end
    assert.equal(touchMoveBlocked(row, -12, styleOf), true, 'list at the end, finger up');
    assert.equal(touchMoveBlocked(row, 12, styleOf), false, 'list at the end, finger down');
    // the field, the heading and the backdrop (target is the dialog) have nothing to scroll
    assert.equal(touchMoveBlocked(field, 12, styleOf), true, 'field');
    assert.equal(touchMoveBlocked(field, -12, styleOf), true, 'field');
    assert.equal(touchMoveBlocked(dialog, -12, styleOf), true, 'backdrop');
    // a list whose content fits is no scroller
    const short = node('DIV', 'auto', [280, 300], body);
    assert.equal(touchMoveBlocked(node('BUTTON', 'visible', null, short), -12, styleOf), true, 'short list');
    // no movement yet (only sideways): a scroller takes it, elsewhere stopped
    assert.equal(touchMoveBlocked(row, 0, styleOf), false);
    assert.equal(touchMoveBlocked(field, 0, styleOf), true);
    assert.equal(touchMoveBlocked(null, 12, styleOf), true, 'no target');
});

test('scroll lock: stops a drag nothing in the sheet can scroll, only while locked, and leaves two fingers alone', async () => {
    const { createScrollLock } = await mod();
    const listeners = new Map();
    const document = {
        addEventListener: (type, fn, opts) => listeners.set(type, { fn, opts }),
        removeEventListener: (type, fn) => { if (listeners.get(type)?.fn === fn) listeners.delete(type); },
    };
    const win = { scrollY: 0, scrollTo() {}, document, getComputedStyle: (el) => ({ overflowY: el.overflowY }) };
    const lock = createScrollLock(win, { style: {} });
    assert.equal(listeners.size, 0, 'nothing before a sheet opens');
    lock.lock();
    assert.deepEqual(listeners.get('touchmove').opts, { passive: false, capture: true }, 'touchmove may cancel');
    assert.equal(listeners.get('touchstart').opts.passive, true);

    const dialog = node('DIALOG', 'hidden');
    const list = node('DIV', 'auto', [1200, 300], dialog);
    const row = node('BUTTON', 'visible', null, list);
    const drag = (target, from, to, { fingers = 1, cancelable = true } = {}) => {
        const touches = (p) => Array.from({ length: fingers }, () => ({ clientX: p[0], clientY: p[1] }));
        listeners.get('touchstart').fn({ touches: touches(from) });
        let prevented = false;
        listeners.get('touchmove').fn({ touches: touches(to), target, cancelable, preventDefault: () => { prevented = true; } });
        return prevented;
    };
    assert.equal(drag(row, [100, 400], [100, 380]), false, 'finger up on the list: the list scrolls');
    assert.equal(drag(row, [100, 400], [100, 420]), true, 'finger down on the list at its top: stopped');
    assert.equal(drag(dialog, [100, 100], [100, 140]), true, 'on the backdrop: stopped');
    assert.equal(drag(dialog, [100, 100], [160, 110]), false, 'sideways: left alone');
    assert.equal(drag(dialog, [100, 100], [100, 140], { fingers: 2 }), false, 'two fingers (pinch): left alone');
    assert.equal(drag(dialog, [100, 100], [100, 140], { cancelable: false }), false, 'a running scroll: left alone');

    lock.lock(); // a second sheet on top
    lock.unlock();
    assert.ok(listeners.has('touchmove'), 'still one sheet open');
    lock.unlock();
    assert.equal(listeners.size, 0, 'gone with the last sheet');
});

/**
 * Způsob ovládání (public/js/input-mode.js): <html data-input="pointer"> po dotyku,
 * peru nebo myši, "keyboard" po Tab, šipkách, Enter nebo mezerníku mimo textová pole.
 * Obrys fokusu se podle toho kreslí (base.css). Fake document a root.
 */
const test = require('node:test');
const assert = require('node:assert/strict');

const mod = () => import('../public/js/input-mode.js');

function fakeRoot() {
    const attrs = new Map();
    return {
        attrs,
        getAttribute: (k) => (attrs.has(k) ? attrs.get(k) : null),
        setAttribute: (k, v) => attrs.set(k, String(v)),
    };
}

function fakeDoc(activeElement = null) {
    return Object.assign(new EventTarget(), { activeElement });
}

const pointer = (pointerType) => Object.assign(new Event('pointerdown'), { pointerType });
const key = (k) => Object.assign(new Event('keydown'), { key: k });
const TEXT = { tagName: 'INPUT', type: 'search' };
const BUTTON = { tagName: 'BUTTON', type: 'submit' };

test('dotyk, pero a myš nastaví pointer; nic dalšího nemění', async () => {
    const { initInputMode } = await mod();
    for (const pointerType of ['touch', 'pen', 'mouse']) {
        const root = fakeRoot();
        const doc = fakeDoc(BUTTON);
        initInputMode({ root, doc });
        doc.dispatchEvent(pointer(pointerType));
        assert.equal(root.getAttribute('data-input'), 'pointer', pointerType);
    }
});

test('Tab, šipky, Enter a mezerník mimo textová pole nastaví keyboard', async () => {
    const { initInputMode } = await mod();
    for (const k of ['Tab', 'ArrowDown', 'ArrowLeft', 'Enter', ' ']) {
        const root = fakeRoot();
        const doc = fakeDoc(BUTTON);
        initInputMode({ root, doc });
        doc.dispatchEvent(pointer('touch'));
        doc.dispatchEvent(key(k));
        assert.equal(root.getAttribute('data-input'), 'keyboard', `klávesa ${JSON.stringify(k)}`);
    }
});

test('běžné psaní a Enter v textovém poli nic nemění; Tab z pole ano (dál se jde klávesnicí)', async () => {
    const { initInputMode } = await mod();
    const root = fakeRoot();
    const doc = fakeDoc(TEXT);
    initInputMode({ root, doc });
    doc.dispatchEvent(pointer('touch'));
    doc.dispatchEvent(key('a'));
    doc.dispatchEvent(key('Enter'));
    doc.dispatchEvent(key('ArrowLeft'));
    assert.equal(root.getAttribute('data-input'), 'pointer', 'psaní v poli zůstává v pointer');
    doc.dispatchEvent(key('Tab'));
    assert.equal(root.getAttribute('data-input'), 'keyboard');
});

test('ostatní klávesy (písmena, Escape, Shift) režim nemění', async () => {
    const { initInputMode } = await mod();
    const root = fakeRoot();
    const doc = fakeDoc(BUTTON);
    initInputMode({ root, doc });
    doc.dispatchEvent(pointer('mouse'));
    for (const k of ['a', 'Escape', 'Shift', '/']) doc.dispatchEvent(key(k));
    assert.equal(root.getAttribute('data-input'), 'pointer');
});

test('textová pole poznají i contenteditable a textarea; zaškrtávátko ne', async () => {
    const { isTextField } = await mod();
    assert.equal(isTextField({ tagName: 'TEXTAREA' }), true);
    assert.equal(isTextField({ tagName: 'DIV', isContentEditable: true }), true);
    assert.equal(isTextField({ tagName: 'INPUT', type: 'text' }), true);
    assert.equal(isTextField({ tagName: 'INPUT', type: '' }), true, 'bez typu je text');
    assert.equal(isTextField({ tagName: 'INPUT', type: 'checkbox' }), false);
    assert.equal(isTextField({ tagName: 'SELECT' }), false);
    assert.equal(isTextField(null), false);
});

test('stop odstraní obě posluchače', async () => {
    const { initInputMode } = await mod();
    const root = fakeRoot();
    const doc = fakeDoc(BUTTON);
    const stop = initInputMode({ root, doc });
    stop();
    doc.dispatchEvent(pointer('touch'));
    doc.dispatchEvent(key('Tab'));
    assert.equal(root.getAttribute('data-input'), null);
});

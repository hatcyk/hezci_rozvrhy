// Tah prstem po spodní liště: na které záložce je prst
const { test } = require('node:test');
const assert = require('node:assert/strict');

test('tabIndexAt: čtvrtiny lišty a okraje', async () => {
    const { tabIndexAt, DRAG_MIN_PX } = await import('../public/js/nav-drag.js');
    assert.equal(tabIndexAt(10, 0, 400, 4), 0);
    assert.equal(tabIndexAt(110, 0, 400, 4), 1);
    assert.equal(tabIndexAt(399, 0, 400, 4), 3);
    assert.equal(tabIndexAt(250, 100, 200, 4), 3);
    assert.equal(tabIndexAt(-50, 0, 400, 4), 0, 'před lištou = první');
    assert.equal(tabIndexAt(900, 0, 400, 4), 3, 'za lištou = poslední');
    assert.equal(tabIndexAt(10, 0, 0, 4), 0, 'nulová šířka nespadne');
    assert.ok(DRAG_MIN_PX >= 4);
});

// Posuvný podklad vybrané položky: poloha vůči kontejneru
const { test } = require('node:test');
const assert = require('node:assert/strict');

test('thumbBox: odečte okraj kontejneru, přičte vodorovný posun a zaokrouhlí na půl pixelu', async () => {
    const { thumbBox } = await import('../public/js/slide-thumb.js');
    const c = { left: 16, top: 100, borderLeft: 1, borderTop: 1 };
    assert.deepEqual(thumbBox(c, { left: 20, top: 104, width: 54.26, height: 44 }), { x: 3, y: 3, w: 54.5, h: 44 });
    assert.equal(thumbBox({ ...c, scrollLeft: 120 }, { left: -60, top: 104, width: 50, height: 44 }).x, 43);
});

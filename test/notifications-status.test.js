/**
 * Delivery status shown at the top of the Upozornění panel
 * (deliveryStatus in public/js/notifications-model.js, re-exported by
 * notifications-core.js, which feeds it the real browser state): what keeps
 * the user from getting notifications, in one word the panel puts next to an
 * icon. And the platform the "blocked" instructions are written for.
 */
const test = require('node:test');
const assert = require('node:assert/strict');

const base = { ios: false, standalone: false, supported: true, permission: 'granted', enabled: true };

test('matice stavu doručení', async () => {
    const { deliveryStatus } = await import('../public/js/notifications-model.js');
    const cases = [
        [{}, 'on'],
        [{ enabled: false }, 'off'],
        [{ enabled: false, permission: 'default' }, 'off'],
        // zakázané v prohlížeči: nic nepřijde, ať je na serveru zapnuto, nebo ne
        [{ permission: 'denied' }, 'blocked'],
        [{ permission: 'denied', enabled: false }, 'blocked'],
        // na serveru zapnuto, tady bez oprávnění (odebrané, resetované, přenesené ID)
        [{ permission: 'default' }, 'elsewhere'],
        // iPhone v Safari: jen z plochy, ať je cokoli jiného
        [{ ios: true }, 'ios-install'],
        [{ ios: true, supported: false, permission: 'default' }, 'ios-install'],
        [{ ios: true, standalone: true }, 'on'],
        [{ ios: true, standalone: true, permission: 'denied' }, 'blocked'],
        // iOS starší než 16.4 na ploše nebo prohlížeč bez Web Push
        [{ ios: true, standalone: true, supported: false }, 'unsupported'],
        [{ supported: false, permission: 'default' }, 'unsupported'],
    ];
    for (const [over, expected] of cases) {
        assert.equal(deliveryStatus({ ...base, ...over }), expected, JSON.stringify(over));
    }
});

test('notifications-core.js nabízí stav doručení podle skutečného prohlížeče', async () => {
    const store = new Map([['userId', 'anon-x']]);
    globalThis.localStorage = { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, String(v)), removeItem: (k) => store.delete(k) };
    globalThis.window = globalThis;
    globalThis.location = { search: '' };
    globalThis.matchMedia = () => ({ matches: false });
    globalThis.PushManager = function PushManager() {};
    globalThis.Notification = { permission: 'denied' };
    Object.defineProperty(globalThis, 'navigator', { configurable: true, value: { userAgent: 'Mozilla/5.0 (X11; Linux x86_64)', maxTouchPoints: 0, serviceWorker: {} } });
    const core = await import('../public/js/notifications-core.js');
    const { state } = await import('../public/js/state.js');
    state.notificationsEnabled = true;
    assert.equal(core.currentDeliveryStatus(), 'blocked');
    globalThis.Notification = { permission: 'granted' };
    assert.equal(core.currentDeliveryStatus(), 'on');
    state.notificationsEnabled = false;
    assert.equal(core.currentDeliveryStatus(), 'off');
    Object.defineProperty(globalThis, 'navigator', { configurable: true, value: { userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X)', maxTouchPoints: 5, serviceWorker: {} } });
    assert.equal(core.currentDeliveryStatus(), 'ios-install');
    assert.equal(core.deliveryStatus, (await import('../public/js/notifications-model.js')).deliveryStatus);
});

test('návod pro zamítnuté oprávnění: iPhone, Android, počítač', async () => {
    const { devicePlatform } = await import('../public/js/platform.js');
    assert.equal(devicePlatform('Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X)', 5), 'ios');
    assert.equal(devicePlatform('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15', 5), 'ios', 'iPadOS in desktop mode');
    assert.equal(devicePlatform('Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 Chrome/131.0 Mobile', 5), 'android');
    assert.equal(devicePlatform('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/131.0', 0), 'desktop');
    assert.equal(devicePlatform('Mozilla/5.0 (Windows NT 10.0; Win64; x64) Gecko/20100101 Firefox/133.0', 0), 'desktop');
});

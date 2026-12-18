// Atrapa Firebase compat SDK pro prohlížeč (vkládá se přes page.addInitScript).
// Skutečné skripty z gstatic.com test zablokuje, takže aplikace najde tuto
// atrapu na `window.firebase`. Funkce se do stránky přenáší jako text:
// nesmí sahat na nic mimo sebe.

/**
 * @param {{ storage: Record<string, string>, storageByHost?: Record<string, Record<string, string>>, offline: boolean, userId: string,
 *   slow?: Record<string, number|'hang'>, requireSignIn?: boolean }} opts
 *   slow: zpoždění (ms) nebo zaseknutí ('hang') čtení dokumentu (klíč = cesta dokumentu, např. 'definitions/current',
 *   'timetables/Class_C2A_Actual') před odesláním požadavku, nebo přihlášení (klíč 'signIn'); časovače jdou přes
 *   setTimeout, takže je posune page.clock. Čtení: window.__reads (požadované) a window.__readsDone (došla odpověď
 *   jiná než 401 a 5xx), cesty dokumentů jako dřív. Dokumenty a poruchy denied/stalled řeší fixtures.js (HTTP).
 *   requireSignIn: currentUser je null, dokud neproběhne signInWithCustomToken; žádný token = žádné čtení.
 *   push: atrapa Web Push pro panel Upozornění: { permission: 'default'|'granted'|'denied', answer } =
 *   oprávnění prohlížeče a odpověď na dotaz; service worker a Firebase Messaging (token
 *   'e2e-fcm-token') jsou atrapy. Pořadí volání zapisuje do window.__pushLog ('permission', 'sw',
 *   'token', 'deleteToken'), oprávnění jde změnit přes window.__setPermission(p).
 *   S push.events: true vrací navigator.permissions.query({ name: 'notifications' }) atrapu,
 *   které __setPermission i odpověď na dotaz pošlou událost „change“ (Chrome, když uživatel
 *   oprávnění změní v nastavení webu nebo v dotazu). Bez něj se změna neohlásí, jako
 *   v prohlížečích bez té události. S push.remember: true oprávnění přežije obnovení stránky
 *   (jako v prohlížeči); jinak každé načtení začíná znovu na push.permission.
 */
function installFakeFirebase({ storage, storageByHost = null, offline, userId, slow = {}, requireSignIn = false, push = null }) {
  // Dokumenty se čtou přes API (/api/data/*, odpovídá context.route ve fixtures.js). Tady zůstává jen
  // to, co se musí dít ve stránce: zápis do window.__reads / __readsDone a zpoždění řízené hodinami
  // stránky (page.clock), které by route ve Node neposunulo.
  const wait = (key) => {
    const v = slow[key];
    if (v === 'hang') return new Promise(() => {});
    return v ? new Promise((r) => setTimeout(r, v)) : Promise.resolve();
  };
  const docPath = (u) => {
    const parts = u.pathname.replace(/^\/api\/data\//, '').split('/').map(decodeURIComponent);
    if (parts[0] === 'definitions') return 'definitions/current';
    if (parts[0] === 'last-update') return 'metadata/lastPrefetch';
    if (parts[0] === 'timetables') return `timetables/${parts[1]}_${parts[2]}_${parts[3]}`;
    if (parts[0] === 'aggregates') return `aggregates/${parts[1]}`;
    return null;
  };
  const realFetch = window.fetch.bind(window);
  window.fetch = async (input, init) => {
    const raw = typeof input === 'string' ? input : (input && input.url) || String(input);
    const url = new URL(raw, location.href);
    const p = url.origin === location.origin && url.pathname.startsWith('/api/data/') ? docPath(url) : null;
    if (!p) return realFetch(input, init);
    (window.__reads ||= []).push(p);
    const signal = (init && init.signal) || (input && input.signal) || null;
    const aborted = () => Object.assign(new Error('The operation was aborted.'), { name: 'AbortError' });
    if (signal && signal.aborted) throw aborted();
    const delayed = wait(p);
    if (signal) {
      await Promise.race([delayed, new Promise((_, rej) => signal.addEventListener('abort', () => rej(aborted()), { once: true }))]);
    } else {
      await delayed;
    }
    const response = await realFetch(input, init);
    if (response.status !== 401 && response.status < 500) (window.__readsDone ||= []).push(p);
    return response;
  };
  let signedIn = !requireSignIn;
  let tokenSerial = 0;
  const user = { uid: userId, getIdToken: async (force) => (force ? `e2e-id-token-${++tokenSerial}` : (tokenSerial ? `e2e-id-token-${tokenSerial}` : 'e2e-id-token')) };
  const auth = {
    signInWithCustomToken: async () => { await wait('signIn'); signedIn = true; return { user }; },
    get currentUser() { return signedIn ? user : null; },
  };
  window.firebase = {
    initializeApp: () => ({}),
    auth: () => auth,
  };
  if (push) {
    const log = (window.__pushLog = []);
    const REMEMBERED = '__e2ePermission';
    let permission = (push.remember && sessionStorage.getItem(REMEMBERED)) || push.permission || 'default';
    const remember = () => { if (push.remember) sessionStorage.setItem(REMEMBERED, permission); };
    const N = window.Notification;
    Object.defineProperty(N, 'permission', { configurable: true, get: () => permission });
    const permissionStatus = new EventTarget();
    N.requestPermission = () => {
      log.push('permission');
      const before = permission;
      if (permission === 'default') permission = push.answer || 'default';
      remember();
      // odpověď na dotaz ohlásí Chrome taky událostí „change“
      if (push.events && permission !== before) setTimeout(() => permissionStatus.dispatchEvent(new Event('change')), 0);
      return Promise.resolve(permission);
    };
    Object.defineProperty(permissionStatus, 'state', { get: () => (permission === 'default' ? 'prompt' : permission) });
    window.__setPermission = (p) => {
      permission = p;
      remember();
      if (push.events) permissionStatus.dispatchEvent(new Event('change'));
    };
    if (push.events) {
      const real = navigator.permissions;
      const permissions = { query: (d) => (d && d.name === 'notifications' ? Promise.resolve(permissionStatus) : real.query(d)) };
      Object.defineProperty(Navigator.prototype, 'permissions', { configurable: true, get: () => permissions });
    }
    const reg = { scope: `${location.origin}/`, active: null, pushManager: { getSubscription: async () => null } };
    const sw = {
      register: async () => { log.push('sw'); return reg; },
      getRegistration: async () => { log.push('sw'); return reg; },
      getRegistrations: async () => [],
      ready: Promise.resolve(reg),
      controller: null,
      addEventListener() {}, removeEventListener() {},
    };
    Object.defineProperty(Navigator.prototype, 'serviceWorker', { configurable: true, get: () => sw });
    window.firebase.messaging = () => ({
      getToken: async () => { log.push('token'); return 'e2e-fcm-token'; },
      deleteToken: async () => { log.push('deleteToken'); return true; },
      onMessage() {},
    });
  }

  // localStorage se naplní jen při prvním načtení v kartě, aby obnovení stránky
  // nepřepsalo to, co si mezitím uložila aplikace (rozvržení, skryté učebny…)
  if (!sessionStorage.getItem('__e2eSeeded')) {
    sessionStorage.setItem('__e2eSeeded', '1');
    // storageByHost: jiné počáteční nastavení pro danou adresu (testy se dvěma adresami v jedné kartě)
    const seed = (storageByHost && storageByHost[location.hostname]) || storage;
    for (const [k, v] of Object.entries(seed)) localStorage.setItem(k, v);
  }
  if (offline) Object.defineProperty(Navigator.prototype, 'onLine', { configurable: true, get: () => false });
}

module.exports = { installFakeFirebase };

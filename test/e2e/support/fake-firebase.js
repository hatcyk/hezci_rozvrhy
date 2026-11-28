// Atrapa Firebase compat SDK pro prohlížeč (vkládá se přes page.addInitScript).
// Skutečné skripty z gstatic.com test zablokuje, takže aplikace najde tuto
// atrapu na `window.firebase`. Funkce se do stránky přenáší jako text:
// nesmí sahat na nic mimo sebe.

/**
 * @param {{ docs: Record<string, object>, storage: Record<string, string>, offline: boolean, userId: string,
 *   denied?: string[], stalled?: string[], slow?: Record<string, number|'hang'>, requireSignIn?: boolean }} opts
 *   denied: dokumenty, jejichž čtení pravidla odmítnou (permission-denied);
 *   stalled: dokumenty, na které Firestore vůbec neodpoví (zaseknuté spojení);
 *   slow: zpoždění (ms) nebo zaseknutí ('hang') čtení dokumentu (klíč = cesta, např. 'definitions/current')
 *   nebo přihlášení (klíč 'signIn'); časovače jdou přes setTimeout, takže je posune page.clock.
 *   requireSignIn: čtení bez přihlášení selže jako u Firestore s pravidly (permission-denied).
 *   push: atrapa Web Push pro panel Upozornění: { permission: 'default'|'granted'|'denied', answer } =
 *   oprávnění prohlížeče a odpověď na dotaz; service worker a Firebase Messaging (token
 *   'e2e-fcm-token') jsou atrapy. Pořadí volání zapisuje do window.__pushLog ('permission', 'sw',
 *   'token', 'deleteToken'), oprávnění jde změnit přes window.__setPermission(p).
 *   S push.events: true vrací navigator.permissions.query({ name: 'notifications' }) atrapu,
 *   které __setPermission i odpověď na dotaz pošlou událost „change“ (Chrome, když uživatel
 *   oprávnění změní v nastavení webu nebo v dotazu). Bez něj se změna neohlásí, jako
 *   v prohlížečích bez té události.
 */
function installFakeFirebase({ docs, storage, offline, userId, denied = [], stalled = [], slow = {}, requireSignIn = false, push = null }) {
  const store = docs;
  const listeners = {};
  const clone = (v) => (v === undefined ? undefined : JSON.parse(JSON.stringify(v)));
  const snap = (p) => ({ exists: store[p] != null, data: () => clone(store[p]) });
  const wait = (key) => {
    const v = slow[key];
    if (v === 'hang') return new Promise(() => {});
    return v ? new Promise((r) => setTimeout(r, v)) : Promise.resolve();
  };
  const refused = () => Object.assign(new Error('Missing or insufficient permissions.'), { code: 'permission-denied' });
  let signedIn = !requireSignIn;
  const ref = (p) => ({
    get: async () => {
      (window.__reads ||= []).push(p);
      if (stalled.includes(p)) return new Promise(() => {});
      await wait(p);
      if (denied.includes(p) || !signedIn) throw refused();
      (window.__readsDone ||= []).push(p);
      return snap(p);
    },
    onSnapshot(next, error) {
      if (stalled.includes(p)) return () => {};
      if (denied.includes(p)) { setTimeout(() => error && error(refused()), 0); return () => {}; }
      (listeners[p] ||= []).push(next);
      setTimeout(() => next(snap(p)), 0);
      return () => { listeners[p] = listeners[p].filter(f => f !== next); };
    },
  });
  const db = { collection: (c) => ({ doc: (id) => ref(`${c}/${id}`) }) };
  const user = { uid: userId, getIdToken: async () => 'e2e-id-token' };
  const auth = {
    signInWithCustomToken: async () => { await wait('signIn'); signedIn = true; return { user }; },
    get currentUser() { return signedIn ? user : null; },
  };
  window.firebase = {
    initializeApp: () => ({}),
    firestore: () => db,
    auth: () => auth,
  };
  if (push) {
    const log = (window.__pushLog = []);
    let permission = push.permission || 'default';
    const N = window.Notification;
    Object.defineProperty(N, 'permission', { configurable: true, get: () => permission });
    const permissionStatus = new EventTarget();
    N.requestPermission = () => {
      log.push('permission');
      const before = permission;
      if (permission === 'default') permission = push.answer || 'default';
      // odpověď na dotaz ohlásí Chrome taky událostí „change“
      if (push.events && permission !== before) setTimeout(() => permissionStatus.dispatchEvent(new Event('change')), 0);
      return Promise.resolve(permission);
    };
    Object.defineProperty(permissionStatus, 'state', { get: () => (permission === 'default' ? 'prompt' : permission) });
    window.__setPermission = (p) => {
      permission = p;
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

  // Pomocníci pro testy: změna dokumentu „na serveru“ (doručí onSnapshot) a počet odběrů
  window.__fakeSet = (p, data) => { store[p] = data; (listeners[p] || []).forEach(fn => fn(snap(p))); };
  window.__listenerCount = (p) => (listeners[p] || []).length;

  // localStorage se naplní jen při prvním načtení v kartě, aby obnovení stránky
  // nepřepsalo to, co si mezitím uložila aplikace (rozvržení, skryté učebny…)
  if (!sessionStorage.getItem('__e2eSeeded')) {
    sessionStorage.setItem('__e2eSeeded', '1');
    for (const [k, v] of Object.entries(storage)) localStorage.setItem(k, v);
  }
  if (offline) Object.defineProperty(Navigator.prototype, 'onLine', { configurable: true, get: () => false });
}

module.exports = { installFakeFirebase };

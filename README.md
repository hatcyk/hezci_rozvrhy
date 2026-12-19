# Lepší Rozvrh

Alternativní webové rozhraní pro školní rozvrhy SPŠD Motol ze systému
Bakaláři. Rozvrhy tříd, vyučujících a učeben (stálý, aktuální a příští týden)
včetně změn, s upozorněním na suplování a jako instalovatelná PWA.

Produkce: <https://rozvrhy.baratslab.eu> (stará adresa
`spsd-rozvrhy.vercel.app` je od 18. 12. 2026 jen průchod na novou a ukazuje
oznámení o stěhování) · maturitní práce 2026/27 · verze 2.0.0
([changelog](changelog.md))

## Funkce

- **Rozvrh** třídy, vyučujícího nebo učebny pro stálý, aktuální a příští týden.
  Změny (suplování, změna učebny, zrušená hodina, akce/absence) jsou odlišené
  barvou, ikonou i textem. Detail hodiny ukazuje „Proti stálému rozvrhu:
  původně → nyní“.
- **Přehled** (domov rozvrhu na mobilu): právě probíhající nebo další hodina
  s učebnou, věta o dnešních změnách, pás hodin, řádky týdne a dlaždice Změny
  a Volné učebny. Na počítači je stejný „teď“ v postranním panelu.
- **Můj rozvrh** (Nastavení): moje třída a skupiny, podle kterých se rozvrh
  otevře a podle kterých se dělí hodiny rozdělené do skupin.
- **Rozvržení:** na počítači týden nebo den, na mobilu den na časové ose
  (výchozí), seznam a karty. Volba se ukládá v prohlížeči; dřívější „agenda“
  a „denní zobrazení“ se samy převedou na den.
- **Hledání** tříd, vyučujících a učeben bez ohledu na diakritiku (zkratka „/“),
  s nedávnými volbami.
- **Pohledy:** *Změny* (tabule změn celé školy na dnešek, zítřek i oba týdny, filtr
  třídy a vyučujícího), *Volné učebny* (teď, další hodina, libovolný den a hodina),
  *Společné volno* (společné volné hodiny 2–6 vyučujících nebo tříd).
- **Kiosk** `/?kiosk=changes` pro televizi ve vestibulu: živá tabule změn,
  automatické posouvání s pauzou, Wake Lock, noční obnovení.
- **Upozornění (FCM):** na změny ve sledovaných rozvrzích (s filtrem skupin)
  a upomínka pár minut před hodinou (každou minutu Po–Pá 7–17 h posílá
  vestavěný plánovač serveru).
- **Další:** oblíbené rozvrhy, „Jen změny“, sdílení odkazu, tisk týdne na A4,
  „Do kalendáře“ (iCal/webcal), světlý a tmavý režim (ráno a noc) podle systému
  nebo ručně, přepínač „Omezit průhlednost“, volitelné animované pozadí
  (výchozí vypnuto, při omezení pohybu v systému nejde zapnout),
  automatické přepnutí na příští týden v pátek od 14:00 a o víkendu.
- **PWA a offline:** instalace na plochu, při výpadku sítě poslední uložená data
  s informací o jejich stáří; banner, když se data z Bakalářů nedaří aktualizovat.
  Rozvrh se ukáže hned z uložené kopie a obnoví se na pozadí.
- **Přechod na novou adresu:** na staré adrese proužek a panel, že aplikace
  běží jinde; odkaz přenese nastavení, oblíbené a sledované rozvrhy (bez
  identity) a průvodce provede instalací a zapnutím upozornění
  ([DEPLOYMENT.md](DEPLOYMENT.md), 3.4).
- **Administrace** `/admin` (chráněná `ADMIN_SECRET`): stáří dat, běhy úloh
  a jejich rozestupy, změny a doručení, souhrnné statistiky, ruční spuštění
  sběru, auditní záznam.
- **Přístupnost:** cíl WCAG 2.2 AA – ovládání klávesnicí, modální dialogy
  s návratem fokusu, kontrast; automatický audit axe-core v e2e testech.

## Architektura v kostce

```
Bakaláři (mot-spsd.bakalari.cz, HTML stránky rozvrhů)
   │  sběr: přihlášení, stažení ~220–310 stránek, parser, detektor změn
   │  (plánovač vestavěný v serveru: Po–Pá 6:00–17:59 á 15 min, jinak á hodinu)
   ▼
Rust server (server-rs/: axum, tokio, reqwest) ── SQLite, jeden soubor (WAL)
   │         definitions/current, timetables/{Typ}_{id}_{Actual|Next|Permanent},
   │         aggregates/{changes,freeRooms}_{Actual|Next}, changes, users,
   │         runs, system/health, audit
   │  čtecí API /api/data/* (po přihlášení custom tokenem)
   ▼
Prohlížeč (PWA) ◄──► API serveru (/api/*): auth, fcm, favorites, status,
                      ical, admin, cron, data
                          │
                          ▼
                Firebase Cloud Messaging → upozornění na telefon
```

Běží na vlastním hostingu (Hestia, pm2, nginx a Cloudflare před ním) na
`https://rozvrhy.baratslab.eu`. Firebase slouží už jen k přihlášení (anonymní
identita přes vlastní tokeny) a k doručování upozornění (FCM); data jsou
v SQLite na serveru. Přepnutí z Node.js a Firestore na Rust a SQLite proběhlo
19. 12. 2026 ([DEPLOYMENT.md](DEPLOYMENT.md), 4.13), zálohy databáze dělá
denně `deploy/hestia/rust-backup.sh`.

- **Produkční backend** (Rust, `server-rs/`): axum, tokio, `reqwest` s rustls,
  `rusqlite` se zabudovanou SQLite, `scraper`. Chová se navenek stejně jako
  Node server (hlídá to rozdílový test `tools/compare`); co a jak je uložené
  popisuje [server-rs/STORAGE.md](server-rs/STORAGE.md), konvence přepisu
  [server-rs/PORTING.md](server-rs/PORTING.md).
- **Backend v Node.js** (22, CommonJS, Express 5): `backend/` logika (parser,
  prefetch, detektor změn, agregáty, FCM, upomínky, iCal, admin, bezpečnostní
  hlavičky), `routes/` HTTP API, `scripts/` samostatné úlohy. Zůstává v
  repozitáři: běží nad ním testy a je to cesta zpět
  (`deploy/hestia/rust-back.sh --confirm`). Původní provoz na Vercelu a
  GitHub Actions popisují kapitoly 1 až 3 v [DEPLOYMENT.md](DEPLOYMENT.md);
  workflow `prefetch.yml`, `process-notifications.yml` a `cleanup.yml` jsou
  od 19. 12. 2026 vypnuté.
- **Frontend** (vanilla ES moduly bez frameworku): zdroje v `public/js` a
  `public/css/g` (vzhled podle návrhu G „Obloha“, vzorník `/design.html`),
  esbuild z nich skládá `public/js/app.js` a `public/css/app.css`
  (commitnuté, nasazení nic nebuilduje). Data čte přes `/api/data/*`, Firestore
  SDK nenačítá. Service worker `public/firebase-messaging-sw.js`,
  administrace `public/admin.html` + `public/admin/`.
- **Identita:** server přiděluje anonymní `anon-<uuid>` a custom token
  (`POST /api/auth`); volání s uživatelem nesou Firebase ID token.
- Podrobně: [DOKUMENTACE.md](DOKUMENTACE.md).

## Rychlý start lokálně

Potřebuješ Node.js 22 a servisní účet Firebase (bez něj nefunguje přihlášení
`/api/auth`, a tedy ani čtení rozvrhů). Lokálně běží Node server; Rust server
a jeho SQLite popisují [server-rs/STORAGE.md](server-rs/STORAGE.md) a
[DEPLOYMENT.md](DEPLOYMENT.md), 4.13.

```bash
git clone https://github.com/hatcyk/hezci_rozvrhy
cd hezci_rozvrhy
npm ci
cp .env.example .env        # vyplň FIREBASE_SERVICE_ACCOUNT_PATH (a CRON_SECRET)
npm start                   # http://localhost:3000 (jen tento počítač, síť: HOST=0.0.0.0), administrace /admin
```

Po úpravě souborů v `public/js` nebo `public/css` spusť `npm run build`
(sestaví bundle, otiskne `?v=` do `index.html` a service workeru a přepočítá
CSP hashe ve `vercel.json`) a výsledek commitni.

> **Pozor:** projekt má jediný Firebase projekt. `npm run prefetch`,
> `process-notifications`, `lesson-reminders` a `cleanup` pracují s produkčními
> daty (a posílají skutečná upozornění). Lokálně je spouštěj jen vědomě.
> Totéž platí pro `DEBUG=true`: ladicí API (`/api/debug/*`) vypíše tokeny a
> pošle upozornění skutečným uživatelům. Odpovídá jen na `localhost` z tohoto
> počítače, ne přes tunel (ngrok, cloudflared) ani jinou proxy.

## Testy

| Příkaz | Co dělá |
|---|---|
| `npm test` | jednotkové a integrační testy (`node:test`, `test/**/*.test.js`): parser, prefetch, detektor změn, agregáty, API, admin, iCal, klientské moduly. Firebase, Bakaláře a FCM nahrazují atrapy v `test/helpers/`. |
| `npm run test:coverage` | totéž s pokrytím `backend/**` a `routes/**` |
| `cargo test` (v `server-rs/`) | testy Rust serveru, včetně úložiště SQLite a shody s chováním Node serveru |
| `node tools/compare/run.js` | rozdílový test: stejné požadavky na Node a Rust server, porovnání odpovědí ([tools/compare/README.md](tools/compare/README.md)) |
| `npm run test:e2e` | end-to-end testy v Chromiu (Playwright + axe-core), mobil 390×844 a desktop 1440×900, nad `public/` se syntetickými daty, síť a Firebase nahrazené atrapou (`test/e2e/`). Prohlížeč poprvé: `npx playwright install chromium`. Report: `npx playwright show-report`. |

CI: `.github/workflows/test.yml` (Node 22/24 × UTC/Europe/Prague, pokrytí),
`.github/workflows/e2e.yml` (pull request a ruční spuštění, report jako artefakt),
`.github/workflows/rust.yml` (testy a sestavení Rust serveru pro Linux).

## Odkazy

- [DOKUMENTACE.md](DOKUMENTACE.md) – technická dokumentace (architektura, data, API, testy)
- [DEPLOYMENT.md](DEPLOYMENT.md) – nasazení (Vercel, vlastní server, Hestia), přepnutí na Rust a SQLite, proměnné prostředí, kontrolní seznam
- [server-rs/STORAGE.md](server-rs/STORAGE.md) – úložiště SQLite, čtecí API a převod dat z Firestore
- [changelog.md](changelog.md) – historie verzí
- [.env.example](.env.example) – všechny proměnné prostředí s komentáři
- [firestore.rules](firestore.rules), [firestore.indexes.json](firestore.indexes.json) – pravidla a indexy Firestore
- [docs/plans/](docs/plans/) – návrhy funkcí

Autor: Štefan Barát, SPŠD Motol.

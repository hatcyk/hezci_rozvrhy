# Lepší Rozvrh – technická dokumentace

*Verze 2.0.0 (4. 11. 2026), stav k 19. 12. 2026. Popisuje stav kódu v tomto
repozitáři; rychlý přehled je v [README.md](README.md), nasazení
v [DEPLOYMENT.md](DEPLOYMENT.md), úložiště a čtecí API v
[server-rs/STORAGE.md](server-rs/STORAGE.md).*

## 1. Účel

Bakaláři zobrazují rozvrhy SPŠD Motol jako webové stránky, které se na mobilu
špatně čtou a o změnách (suplování, zrušené hodiny, změny učeben) nikoho
neupozorní. Lepší Rozvrh tyto stránky pravidelně stahuje, ukládá je jako
strukturovaná data do databáze (SQLite na serveru) a nad nimi nabízí responzivní PWA s pohledy na
změny, volné učebny a společné volno, push upozornění a export do kalendáře.
Bakaláři nemají veřejné strojové rozhraní pro rozvrhy, proto se čte HTML
veřejných stránek rozvrhu (`/Timetable/Public/…`) po přihlášení školním účtem.

## 2. Technologie

| Část | Technologie |
|---|---|
| Produkční server | Rust (`server-rs/`): axum 0.8, tokio, `reqwest` s rustls, `rusqlite` se zabudovanou SQLite, `scraper`; od 19. 12. 2026 |
| Úložiště | jeden soubor SQLite (režim WAL) na serveru, `server-rs/STORAGE.md` |
| Backend v Node.js | Node.js 22 (`engines: 22.x`), CommonJS, Express 5, `cors`, `dotenv`; nad ním běží testy a je to cesta zpět |
| Stahování a parsování (Node) | `axios`, `cheerio` |
| Čas | `date-fns`, `date-fns-tz` (pásmo Europe/Prague včetně letního času) |
| Přihlášení a upozornění | Firebase: Authentication (vlastní tokeny) a Cloud Messaging; prohlížeč Firebase JS SDK 9.22 (compat) z gstatic.com jen pro přihlášení a push. Firestore používá už jen Node backend (a pro převod dat) |
| Frontend | vanilla JavaScript (ES moduly) a CSS bez frameworku; `esbuild` je skládá do `public/js/app.js` a `public/css/app.css` |
| Vzhled | návrh G „Obloha“: CSS vrstvy (`@layer`), `light-dark()`, `backdrop-filter`, systémové písmo bez webových fontů, ikony Lucide (`lucide-static`, jen při buildu) ve spritu `public/icons.svg` |
| Hosting | sdílený hosting s panelem Hestia (pm2, nginx, Cloudflare) na `https://rozvrhy.baratslab.eu`; dřív Vercel (statické soubory z CDN + Express jako serverless funkce), dnes jen průchod na novou adresu; další možnost je vlastní server (Docker / systemd), vše v DEPLOYMENT.md |
| Plánování | plánovač vestavěný v Rust serveru a dva cron úkoly v panelu Hestie (úklid, záloha); dřív GitHub Actions a cron-job.org |
| Testy | `node:test` (jednotkové a integrační), `cargo test` (Rust), rozdílový test Node × Rust (`tools/compare`), Playwright + axe-core (e2e) |

## 3. Architektura

```
Bakaláři ──(sběr: HTML)──► Rust server ──► SQLite (jeden soubor na serveru)
                              ▲  │ ▲
 prohlížeč (PWA) ◄─ /api/data/* ┘  │ └── plánovač: sběr, změny → upozornění, upomínky
        │   /api/auth, fcm, favorites, status, ical, admin
        └──────────────────────────┴─► FCM ─► zařízení   (Firebase: jen přihlášení a FCM)
```

Do 19. 12. 2026 běžel místo Rust serveru Express (Node.js) na Vercelu nad Cloud
Firestore a sběr spouštěly GitHub Actions. Tento kód v repozitáři zůstává (testy,
cesta zpět), jeho popis v 3.1 až 3.3 platí pro oba servery; změny jsou v 3.4 a 3.5.

### 3.1 Sběr dat (prefetch)

`backend/prefetch.js`, `prefetchAllData()`; spouští `scripts/run-prefetch.js`
(dnes plánovač serveru, dřív GitHub Actions `prefetch.yml`, systémový cron). Rust server
má totéž jako binárku `run_prefetch`. `GET /api/cron/prefetch` je jen
pro trvale běžící server (Docker, vlastní hostitel): běh trvá minuty a na
Vercelu by ho po odeslání odpovědi platforma zmrazila, proto tam bez
`waitUntil` (`@vercel/functions`) odpoví 501. Během rozpracovaného běhu vrací 409.

1. **Přihlášení** do `https://mot-spsd.bakalari.cz/login`
   (`BAKALARI_USERNAME`/`PASSWORD`). `assessLoginResponse` pozná neúspěch
   (přesměrování zpět na `/login`, znovu vrácený formulář, chybějící cookie).
   Špatné údaje se neopakují, síťové chyby až 3× s narůstající prodlevou.
2. **Definice** tříd, vyučujících a učeben + skupiny tříd →
   `definitions/current`.
3. **Rozvrhy** všech tříd, vyučujících a učeben pro `Actual`, `Next` a
   `Permanent` (`/Timetable/Public/{Actual|Next|Permanent}/{Class|Teacher|Room}/{id}`).
   Souběžně nejvýš `PREFETCH_CONCURRENCY` požadavků (výchozí 3), opakování jen
   při síťové chybě, 429 nebo 5xx, s ohledem na `Retry-After`. User-Agent jde
   změnit proměnnou `BAKALARI_USER_AGENT`.
   Stálé rozvrhy se v září stahují v každém běhu, jinak jednou denně (první
   běh pražského dne, `system/permanentRefresh`; nepovedené se zkouší v dalších
   bězích) a zpracují se před `Actual`/`Next`, aby aktuální týden počítal
   s čerstvým stálým rozvrhem. Stránka, která je místo rozvrhu přihlašovacím
   formulářem (vypršelá relace), je chyba: běh se jednou znovu přihlásí.
4. **Parser** (`backend/bakalari-parser.js`, `parseTimetablePage`) vrací
   `{ lessons, weekStart, allDaysOff, daysOff, hours, format }`. Hodina má pole
   `day, dayName, date ('YYYY-MM-DD'|null), hour, subject, teacher, room, group,
   theme, type, changed, changeInfo`; `type` je typ z Bakalářů (např. `atom`,
   `removed` = odpadlá, `absent` = akce/absence; výchozí `normal`).
   Rok data („7.9.“) se odvozuje z data stažení (nejbližší z Y−1, Y, Y+1).
   Dny volna (`daysOff: [{day, date, name}]`) se nevyplňují „odpadlými“ hodinami
   ze stálého rozvrhu.
5. **Pojistky:** prázdný nový snímek nepřepíše neprázdný předchozí (pokud není
   celý týden volno); 0 definic nebo 0 hodin ukončí běh se stavem
   `guard_no_definitions` / `guard_no_lessons`. Od 31. 12. 2026 se prázdná
   stránka aktuálního nebo příštího týdne uloží (bez porovnání, tedy bez
   upozornění) ještě ve dvou případech: všechny uložené hodiny leží na dnech,
   které stránka označuje jako volno; nebo uložený týden už skončil, je aspoň
   6 hodin po pondělní půlnoci a takových stránek je v běhu u daného druhu
   rozvrhu nejvýš max(5, 15 %). V obou případech jen tehdy, když uložený
   příští týden pro ten týden hodiny nemá a stránka není ze staršího týdne
   než uložený snímek. Hromadně prázdné stránky se dál
   berou jako závada Bakalářů a starý snímek zůstane. Aktuální rozvrh třídy
   se takto nepřijímá nikdy (stránce třídy se doplňují odpadlé hodiny ze
   stálého rozvrhu a ty by se staly základem porovnání). Prázdná stránka se
   navíc nikdy neporovnává s uloženým příštím týdnem a po uloženém prázdném
   týdnu se s ním neporovnávají ani další stránky téhož týdne: prázdná
   stránka tedy nikdy nevyvolá upozornění, ani tam, kde stráž nemá co držet
   (po týdnu prázdnin). Cenou je, že změny proti prázdnému stavu se v tom
   týdnu nehlásí. Do té doby rozvrh s opravdu prázdným týdnem ukazoval
   poslední neprázdný (21.–27. 12. 2026 takto 13 rozvrhů).
6. **Zápis** `timetables/{Typ}_{id}_{Actual|Next|Permanent}` =
   `{ type, id, name, scheduleType, weekStart, daysOff, data, lessonCount, lastUpdate }`,
   jen když se obsah změnil.
7. **Detekce změn** (`backend/change-detector.js`): porovnávají se jen snímky
   téhož týdne (`selectComparisonBaseline`: stejný `weekStart`, nebo nový
   `Actual` proti loňskému `Next` téhož týdne). Jinak se nic nehlásí. Hodiny ve
   slotu se párují podle stavu, předmětu a vyučujícího. Typy změn:
   `substitution`, `room_change`, `subject_change` (jiný předmět, stejný
   vyučující), `lesson_replaced` (jiný předmět i vyučující, tedy suplování
   jiným předmětem), `type_change` (hodina odpadla / absence),
   `lesson_restored` (zrušení odvoláno), `lesson_added`, `lesson_removed`.
   Nalezené změny → dokument `changes/{docKey}_{hash}` se `sent: false`,
   zapsaný jednou dávkou spolu se snímkem. ID je hash verze výchozího snímku
   a obsahu změn a zapisuje se přes `create()`, takže dva překryté běhy
   neuloží (a nepošlou) tutéž změnu dvakrát.
8. **Agregáty** (`backend/aggregates.js`) ze snímků v paměti:
   `aggregates/changes_{Actual|Next}` (změny všech tříd po dnech) a
   `aggregates/freeRooms_{Actual|Next}` (volné učebny pro každý den a hodinu).
   Zapisují se jen při změně obsahu.
9. **Výsledek** `{ success, status, …počítadla }`, kde `status` je `ok`,
   `partial`, `login_failed`, `network`, `guard_no_definitions`,
   `guard_no_lessons` nebo `error`. `partial` = neobnovilo se víc než 10 %
   rozvrhů (chyby stažení + prázdné stránky, u kterých zůstal starý snímek;
   přijaté prázdné stránky se počítají zvlášť v `emptyAccepted`);
   `success` je pak `false`. Funkce nevyhazuje výjimky.

### 3.2 Upozornění

- **Na změny** (`backend/fcm.js`, `processPendingChanges`; `scripts/process-notifications.js`
  nebo `GET /api/cron/process-notifications`): neodeslané `changes` → uživatelé,
  kteří daný rozvrh sledují (index `watchedKeys`) → filtr podle typu změny a
  skupin → **jen datová** zpráva FCM (`fitFcmDataPayload` ji udrží pod limitem
  4 KB). Neplatné tokeny se odstraní; `messaging/invalid-argument` token nemaže.
  Přepínače: `type_change` a `lesson_restored` patří pod „Odpadá“
  (`lesson_removed`); `lesson_replaced` projde, je-li zapnuté „Suplování“,
  „Odpadá“ nebo „Jiný předmět“ (`subject_change`). Dokument se před odesláním zabere v transakci
  (`sent: false → true`), po odeslání dostane `sentToUsers`/`sentToDevices`
  (0, když rozvrh nikdo nesleduje). Zprávy mají `Urgency: high` a TTL 3 dny.
- **Upomínky před hodinou** (`backend/lesson-reminder.js`; `scripts/send-lesson-reminders.js`
  nebo `GET /api/cron/lesson-reminders`): okno 6–1 min před začátkem hodiny
  (`LESSON_REMINDER_*`). Hodina musí mít dnešní `date` a den nesmí být volný.
  Každá upomínka se nejdřív „zabere“ (`create()` v `lesson_notifications_sent`),
  takže souběžné běhy ji nepošlou dvakrát. Berou se jen sledované rozvrhy se
  zapnutou připomínkou, třída má přednost. TTL zprávy končí dvě minuty po
  začátku hodiny. HTTP varianta odpoví nejpozději po
  `REMINDER_HTTP_BUDGET_MS` (25 s): 200 s výsledkem, jinak 202.
- **Panel Upozornění** (`public/js/notifications-modal.js`, šablony
  `notifications-view.js`, data `notifications-model.js`): nahoře stav doručení
  slovem i ikonou (zapnuto, vypnuto, blokováno prohlížečem s návodem pro dané
  zařízení, iPhone bez plochy, zapnuto bez oprávnění v tomto prohlížeči), pod ním
  karta na každý sledovaný rozvrh. „Přidat rozvrh“ používá stejné hledání jako
  „Vybrat rozvrh“ (`createTimetableSearch` v `dropdown.js`). Tvar
  `watchedTimetables` ani API se nemění: karta je souhrn záznamů `Actual` a
  `Next` (případně `Permanent`), každá změna na kartě se zapíše do všech jejích
  týdnů. Připomínka je jeden přepínač, který zapíše všechny tři klíče
  `next_lesson_*` jen do `Actual`; zapnutím u jednoho rozvrhu se u ostatních
  vypne (za hodinu stejně přijde jen jedna). Všechny skupiny = `groupFilters: []`.
  Starší data se převádějí až při první změně karty. Změny se na server posílají
  po 400 ms, rychlé přepínání je jeden zápis; když server zápis odmítne, panel
  se vrátí k uloženému stavu a toast řekne proč.
- **Service worker** (`public/firebase-messaging-sw.js`) zobrazí notifikaci se
  značkou `change_<typ>_<id>_<týden>`; na Apple (Web Push přes `*.push.apple.com`)
  zobrazí každý push sám, jinak by WebKit odběr zrušil.

### 3.3 Provozní záznamy a stav

- Každý běh úlohy (`backend/cron.js`, `runJob`) zapíše `runs/{auto}` =
  `{ job, trigger, startedAt, finishedAt, durationMs, status, counts, error }`;
  `trigger` se bere z `GITHUB_EVENT_NAME`, `RUN_TRIGGER` nebo podle terminálu.
- Prefetch navíc aktualizuje `system/health`
  (`lastRunAt, lastSuccessAt, lastStatus, consecutiveFailures, lastError, updatedAt`);
  `lastSuccessAt` se posune jen při `status === 'ok'` (ne při `partial`).
- `GET /api/status` vrací `isHealthy`, `lastSuccessAt`, `dataAgeMin`,
  `maxAgeMin` a další. Data jsou zdravá, když jsou mladší než 120 min (Po–Pá
  6–18 h pražského času), jinak 12 h. S `?strict=1` vrací při nezdravém stavu 503.
  Odpověď smí CDN držet 30 s (`public, max-age=0, s-maxage=30`), prohlížeč se
  ptá vždy znovu; chyba čtení Firestore má `no-store`.
- **Úklid** (`scripts/cleanup.js`, v Rustu binárka `cleanup`, `GET /api/cron/cleanup`): záznamy odeslaných
  upomínek starší 7 dní, zpracované `changes` starší 2 dnů, `runs` starší 30 dní,
  `audit` starší 90 dní.

### 3.4 Plánování

Od 19. 12. 2026 sběr i upozornění spouští **plánovač vestavěný v Rust serveru**:

| Úloha | Kdy |
|---|---|
| Sběr z Bakalářů | Po–Pá 6:00–17:59 každých 15 minut, jinak jednou za hodinu v :07; po sběru se zpracují změny a odešlou upozornění |
| Upomínky před hodinou | každou minutu Po–Pá 7–17 h |
| Úklid (`cleanup`) | cron v panelu Hestie denně 2:17 |
| Záloha databáze (`deploy/hestia/rust-backup.sh`) | cron v panelu Hestie denně 3:20 |
| Kontrola stáří dat | `check-status.yml` → `/api/status?strict=1`, á 10 min |
| Udržení plánovaných workflow | `keepalive.yml`, týdně |

Workflow `prefetch.yml`, `process-notifications.yml` a `cleanup.yml` jsou od
19. 12. 2026 vypnuté, `test.yml`, `e2e.yml`, `rules.yml` a `rust.yml` (testy a
sestavení Rust serveru) běží dál. `/api/cron/*` na Hestii vrací 503, protože
tam `CRON_SECRET` není. Dřívější rozpis pro Vercel (GitHub Actions, cron-job.org,
`flock` v systémovém cronu, `deploy/crontab.example`) je v kapitolách 1 a 2
DEPLOYMENT.md; stejné skripty pouští i Node server s `RUN_SCHEDULER=1` (4.8a tamtéž).

### 3.5 Rust server, SQLite a záloha

- **Rust server** (`server-rs/`) je přepis Node backendu se stejným chováním
  navenek. Vzniklo tak, že se port po modulech ověřoval proti Node serveru;
  rozdílový test `tools/compare/run.js` posílá stejné požadavky na oba servery
  a porovnává odpovědi (k 18. 12. 2 458 požadavků bez neznámého rozdílu).
  Záměrné rozdíly jsou v `server-rs/PORTING.md`.
- **Úložiště:** všechny dokumenty z kapitoly 4 jsou řádky jedné tabulky v souboru
  SQLite (režim WAL). Smlouva, převod z Firestore a export jsou v
  `server-rs/STORAGE.md`. Soubor obsahuje tokeny zařízení, patří mimo git i web.
- **Čtecí API** `/api/data/*` (kap. 5): frontend přes ně čte definice,
  rozvrhy, agregáty a čas poslední aktualizace, místo aby četl Firestore. Stejné
  API má i Node server, takže jeden frontend funguje s oběma.
- **Zálohy:** `deploy/hestia/rust-backup.sh` denně udělá kopii za běhu,
  zkontroluje ji `PRAGMA integrity_check`, zabalí a nechá 14 posledních.
  Obnova ze zálohy je vyzkoušená na kopii (19. 12., všech 10 kolekcí shodných,
  server nad ní odpověděl a prošel kontrolním skriptem), na ostro ne; postup je v
  DEPLOYMENT.md, 4.13.
- **Přepnutí a cesta zpět:** `rust-switch.sh --confirm` (19. 12. 2026, web mimo
  provoz 19 s, všech 3 433 dokumentů shodných s Firestore), zpět `rust-back.sh
  --confirm`. Postup a měření jsou v DEPLOYMENT.md, 4.13.
- **Stará adresa:** `https://spsd-rozvrhy.vercel.app` je od 18. 12. jen průchod
  na novou adresu (Vercel, větev `vercel-proxy`) a ukazuje oznámení o stěhování (6).
- **Paměť:** po startu 19–22 MB, po prvním sběru 78–80 MB; růst na 183 MB způsobil
  alokátor glibc, ne únik, a řeší ho `MALLOC_ARENA_MAX=1`;
  po opravě je paměť kolem 65 MB i po desítkách sběrů (31. 12.: 64,5 MB) a neroste.

## 4. Data

Dokumenty níže jsou od 19. 12. 2026 řádky v SQLite na serveru (`path` je cesta
dokumentu, `data` JSON); Node backend je dál drží ve Firestore. Názvy a tvar
jsou v obou stejné. Zbytek kapitoly mluví o „Firestore“ tam, kde popisuje
pravidla pro původní provoz.

| Kolekce / dokument | Obsah | Zapisuje | Prohlížeč (pravidla) |
|---|---|---|---|
| `definitions/current` | třídy, vyučující, učebny, `classGroups` | prefetch | čte jednotlivé dokumenty (`get`, přihlášený) |
| `timetables/{Typ}_{id}_{Actual\|Next\|Permanent}` | snímek rozvrhu (3.1, bod 6) | prefetch | čte |
| `aggregates/changes_*`, `aggregates/freeRooms_*` | souhrny pro pohledy Změny a Volné učebny | prefetch | čte |
| `metadata/lastPrefetch` | souhrn posledního běhu (záloha pro banner) | prefetch | čte |
| `users/{uid}` | tokeny FCM, sledované rozvrhy a filtry, oblíbené, index `watchedKeys`/`watchedTypes` | API | ne (nastavení vrací API bez tokenů) |
| `changes/*` | zjištěné změny k odeslání | prefetch, notifikace | ne |
| `lesson_notifications_sent/*` | zábory upomínek | upomínky | ne |
| `runs/*`, `system/*` | běhy úloh, stav, migrace, slot ručního spuštění, `system/permanentRefresh` (denní obnova stálých rozvrhů) | úlohy, admin | ne |
| `userMigrations/{anonymous-<ms>}` | na které nové ID se staré převedlo (`migratedTo`, `authTime`) | `/api/auth` | ne |
| `audit/*` | přístupy do administrace (`ipHash` = HMAC) | admin API | ne |

Pravidla jsou v `firestore.rules` (prohlížeč smí jen `get` jednotlivých
dokumentů čtyř veřejných kolekcí, žádný výpis ani dotaz; zápis z prohlížeče
nikde, server zapisuje přes Admin SDK), složený index `runs (job ↑, startedAt ↓)` v
`firestore.indexes.json`.

## 5. HTTP API (`routes/`)

| Endpoint | Ochrana | Účel |
|---|---|---|
| `POST /api/auth` `{ userId? }` | ID token jen k prokázání ID | přidělí nové prázdné `anon-<uuid>` a custom token. Uložené `anon-<uuid>` znovu vydá a starý `anonymous-<ms>` jednorázově převede (`migratedFrom`), **jen když požadavek nese ID token téže identity**: samotné ID není heslo. Převádí se nastavení, ne tokeny zařízení (prohlížeč si token při startu zaregistruje znovu). Opakovaný požadavek téže relace Firebase (ztracená odpověď) dostane totéž nové ID. Identitu vydá vždy, bez limitu: čtení rozvrhů ji potřebuje a celá škola je za jednou IP. |
| `GET /api/status[?strict=1]` | – | stáří dat (3.3) |
| `GET /api/groups/:classId` | – | skupiny třídy |
| `GET /api/data/definitions`, `/api/data/timetables/:type/:id/:schedule`, `/api/data/aggregates/:id`, `/api/data/last-update` | ID token | čtecí API: definice, rozvrh (`Class`/`Teacher`/`Room`, `Actual`/`Next`/`Permanent`), agregáty `changes_*` a `freeRooms_*`, čas poslední aktualizace. Nahrazuje čtení Firestore z prohlížeče; odpovědi a chyby popisuje `server-rs/STORAGE.md` |
| `GET\|POST /api/favorites/:userId` | ID token, vlastní `userId` | oblíbené rozvrhy (max. 50). Zápis, který zakládá dokument `users`, počítá limit nových uživatelů (viz níže). |
| `POST /api/fcm/subscribe`, `unsubscribe`, `update-preferences`, `update-global-preferences`, `GET /api/fcm/preferences/:userId` | ID token, vlastní `userId` | odběr upozornění a nastavení (max. 200 sledovaných rozvrhů). Zápisy nejvýš 60 za 10 min na uživatele, pak 429 s `Retry-After`. `subscribe` ověří token u FCM nanečisto (`send(…, dryRun)`): token, který FCM odmítne, je 400; při výpadku FCM se token přijme a zaloguje. Týž token v jedné dávce s vlastním zápisem odebere ze starých dokumentů 1.x (`anonymous-…`, osiřelé po nepovedeném převodu); dokumenty jiných `anon-…` nemění nikdy (stačila by k tomu znalost cizího tokenu). Zařízení pod dvěma ID proto řeší odesílání: stejnou zprávu (u změny dokument změn a text, u upomínky rozvrh, hodina a text) dostane jeden token nejvýš jednou; různé zprávy odejdou všechny, takže na pořadí dokumentů nezáleží. Zápis, který zakládá dokument `users`, počítá limit nových uživatelů. |
| `POST /api/fcm/process-changes`, `GET /api/cron/{prefetch,process-notifications,lesson-reminders,cleanup}` | `Authorization: Bearer <CRON_SECRET>` | plánované úlohy; bez tajemství v produkci 503 |
| `GET /api/ical/:type/:id.ics?schedule=…&group=…` | – (vypínač `ICAL_ENABLED`) | kalendář iCalendar (RFC 5545), ETag/304 |
| `GET /api/admin/{health,runs,runs/intervals,changes,stats,audit}`, `POST /api/admin/prefetch/dispatch` | `Authorization: Bearer <ADMIN_SECRET>` | administrace (kap. 7) |
| `POST /api/csp-report` | limit 60/min | hlášení porušení CSP do logu |
| `GET /api/debug/*` (`status`, `users`, `simulate-change`, …) | jen `DEBUG=true` mimo produkci (nikdy na Vercelu ani s `NODE_ENV=production`), z `127.0.0.1` s `Host: localhost`, bez přeposílacích hlaviček (tunel ne) a bez cizího `Origin` / `Sec-Fetch-Site`; co něco mění (`simulate-change`, `test-notification-all`, `test-lesson-reminder`, mazání), jen s tělem `application/json`; jinak obyčejná 404 | ladění |

`requireUser` (`backend/auth-middleware.js`) ověří Firebase ID token
(`verifyIdToken`): bez tokenu 401, cizí `userId` v cestě nebo těle 403.
Těla se validují v `routes/validation.js`.

## 6. Frontend (`public/`)

- **Start** (`js/main.js`): přihlášení (`firebase-client.js`) ještě před prvním
  čtením Firestore. Klient počká, až Firebase obnoví uloženou relaci; patří-li
  k uloženému `userId`, server se vůbec neptá. Jinak `/api/auth` (s ID tokenem
  relace, pokud ji má) → `signInWithCustomToken`; pak současně
  definice, `/api/status` a oblíbené; nakonec pohled z adresy (`/?view=…`),
  deeplink z notifikace (`/?type=&id=&schedule=&day=&hl=change`) nebo uložený
  rozvrh. V pátek od 14:00 a o víkendu se sám přepne na příští týden.
- **Data:** čtení přes čtecí API `/api/data/*` (`api.js`; Firestore SDK se
  nenačítá, Firebase JS SDK slouží jen k přihlášení a push), kopie v `localStorage`
  (`cache.js`: definice 7 dní, rozvrhy a agregáty 10 min) a v paměti relace.
  Bez sítě se použije uložená kopie a banner „Režim offline — data aktualizována
  před …“ (`offline.js`); když je server nezdravý, banner říká, z kdy data jsou.
- **Rychlost:** rozvrh se ukáže hned z uložené kopie a obnoví se na pozadí
  (jednou za relaci), oblíbené se přepínají optimisticky a ukládají na pozadí,
  Volné učebny se ukážou hned při startu; souběžné dotazy na týž rozvrh sdílejí
  jedno čtení.
- **Můj rozvrh** (Nastavení): moje třída a skupiny; hodiny rozdělené do
  skupin se ukážou jako jeden blok.
- **Oznámení o nové adrese** (`public/moved.json`, DEPLOYMENT.md 3.4): na staré
  adrese proužek a panel, že aplikace běží jinde; odkaz přenese nastavení,
  oblíbené a sledované rozvrhy (bez identity), nic se neuloží bez klepnutí na
  „Převzít nastavení“. Na nové adrese průvodce: převzít nastavení →
  nainstalovat → zapnout upozornění → smazat starou ikonu. Na skutečných
  telefonech zatím neověřeno.
- **Volání API** s uživatelem jdou přes `apiFetch` s `Authorization: Bearer <ID token>`,
  při 401 se jednou přihlásí znovu.
- **Rám** (`shell.js`): na mobilu (šířka ≤ 1079 px) obrazovky Přehled a Den,
  plovoucí spodní lišta s posuvnou „kapkou“ (pohledy se přepínají i tahem prstem)
  a počtem změn, kulaté tlačítko hledání a
  nabídka „⋯“; na počítači postranní panel (hledání, pohledy, oblíbené, karta
  „teď“) a lišta pohledu (Den / Týden, Stálý / Aktuální / Příští, Dnes, ‹ ›,
  „Jen změny“). Den na mobilu je záznam v historii, systémové Zpět vrátí
  na Přehled.
- **Přehled** (`overview.js`): vždy o „teď“ (aktuální týden, o víkendu příští):
  probíhající nebo další hodina s učebnou, věta o změnách dne, pás hodin,
  řádky týdne, dlaždice Změny a Volné učebny.
- **Hledání** místo rozbalovacího seznamu: skupiny Třídy / Vyučující / Učebny,
  bez ohledu na diakritiku, ovládání klávesnicí a zkratka „/“, nedávné volby,
  hvězdička oblíbených jako samostatné tlačítko.
- **Rozvržení** (`layout-registry.js`, `layout-manager.js`, `layout-renderers.js`,
  `timetable.js`, čisté funkce v `rozvrh-core.js`): `day` (časová osa ve
  skutečném měřítku s čárou „teď“, mobil i počítač), `week-view` (jen počítač,
  výchozí), `compact-list` a `card-view` (jen mobil). Uložené `agenda` a
  `single-day` převede `migrateLayoutId()` na `day`. Stav hodiny je vždy ikona
  a slovo (suplování, jiná učebna, odpadá, akce, přidaná hodina), ne jen barva.
  Detail hodiny je na mobilu spodní panel, na počítači bublina u bloku.
- **Pohledy** (`view-router.js`, skutečné odkazy, History API, fokus na nadpis):
  Změny (`changes-*.js`), Volné učebny (`rooms-*.js`), Společné volno
  (`common-*.js`), kiosk (`kiosk*.js`, `/?kiosk=changes`, `onSnapshot`, Wake Lock).
- **Nástroje rozvrhu** (`timetable-tools.js`, `share.js`, `print.js`,
  `calendar-sheet.js`): „Jen změny“, sdílení (Web Share API, jinak schránka),
  tisk A4 na šířku, odkaz `webcal://…/api/ical/…`.
- **Panely** jsou nativní `<dialog>` + `showModal()` (`bottom-sheet.js`):
  stránka za nimi je inertní, Esc zavře, fokus se vrátí.
- **Vzhled** (`public/css/g/`, pořadí v `tools/build.js`): `tokens.css` deklaruje
  vrstvy `reset, tokens, base, materials, components, shell, views, motion, print`
  a barvy obou režimů přes `light-dark()`. Tři materiály: sklo
  (`backdrop-filter`) jen na navigaci, závoj na obsahu a plná plocha; bez
  podpory `backdrop-filter`, při `prefers-reduced-transparency` nebo s volbou
  „Omezit průhlednost“ (`data-transparency="reduced"`, Safari systémové
  nastavení nepozná) je všude plná plocha. Obloha je pevná vrstva
  `body::before`. S volbou „Animované pozadí“ (Nastavení → Vzhled, `sky.js`,
  `<html data-background="animated">`, výchozí vypnuto) nad ní pomalu „dýchají“
  dvě vrstvy `.g-sky`: obzor (posun přechodu, cyklus 36 s) a modrá vlna vlevo
  dole (48 s). Animuje se jen `transform` a `opacity` v kompozitoru, po krocích
  dvakrát za sekundu, takže se rozostření skla nad oblohou nepřepočítává každý
  snímek. Ve skryté kartě animace stojí (`animation-play-state`); při
  `prefers-reduced-motion` a ve vynucených barvách se nekreslí a přepínač je
  zablokovaný s vysvětlením; kiosk ji nemá a tisk je bez pozadí. Žádné místo
  vrstev není světlejší než `--sky-3`, takže se kontrast textu nemění
  (`g-contrast.test.js`, `test/e2e/sky.spec.js`). WCAG 2.2.2: pohyb delší než
  5 s zastaví stejný přepínač, kterým se zapíná. Ikony jsou `<svg><use href="icons.svg#…">`; sprite skládá
  `tools/icons.js` z balíčku `lucide-static`. Kiosk má vždy noční oblohu bez
  skla a písmo podle výšky obrazovky, tisk bílý papír a stav ikonou a slovem.
  Vzorník `design.html` ukazuje tokeny, materiály, stavy a živý kontrast.
- **Bezpečné vykreslování:** všechna data z Bakalářů procházejí `esc()`
  (`utils.js`), takže HTML v názvu předmětu se zobrazí jako text.
- **PWA:** `manifest.webmanifest` (neprůhledné ikony na noční obloze G včetně
  maskovatelných, kreslí je `tools/app-icons.js`; snímky, zkratky na pohledy), service worker s precache aplikace (navigace network-first) a
  obsluhou push.
- **Administrace** `admin.html` + `admin/*.js`: samostatné moduly bez bundlu,
  tajemství jen v `sessionStorage`, vynucená CSP bez inline skriptů.
- **Build** (`tools/build.js`): esbuild bundle a minifikace, otisk `?v=` v
  `index.html` a ve service workeru, přepočet CSP hashů inline skriptů ve
  `vercel.json` (`tools/csp-hashes.js`). Výstup je deterministický a commitnutý.

## 7. Bezpečnost

- **Identita (S1):** server vydává token jen pro `anon-<uuid v4>`; dřívější
  endpoint podepsal token pro libovolné uid. ID token se ověřuje na každém
  volání s uživatelem. Identitu `/api/auth` vydá vždy (čtení ji potřebuje
  a celá škola je za jednou IP). Omezené je až založení dokumentu `users`
  prvním zápisem (upozornění, jejich nastavení, oblíbené): nejvýš 60 nových
  uživatelů z jedné adresy (IPv6 po /64) za 10 min (`NEW_USERS_PER_IP_LIMIT`,
  `routes/new-users.js`), aby jeden skript nenadělal stovky uživatelů
  s upomínkami. Zápisy existujících uživatelů se nepočítají; uživatel bez
  tokenu zařízení úlohu upomínek nic nestojí (přeskočí ho před čtením rozvrhu).
- **CORS** jen pro cizí původy z `CORS_ORIGINS` (výchozí localhost:3000 a
  127.0.0.1:3000 pro vývoj). Vlastní stránky volají API na svém původu a CORS
  nepotřebují, aplikace proto běží na jakékoli doméně bez změny kódu; `Host`
  ani `X-Forwarded-Host` server pro CORS nečte.
- **Hlavičky** (`backend/security-headers.js` pro Express, `vercel.json` pro CDN):
  `X-Content-Type-Options: nosniff`, `Referrer-Policy`, `Permissions-Policy`,
  `X-Frame-Options: DENY`, `Content-Security-Policy-Report-Only` s hashi tří
  inline skriptů a hlášením na `/api/csp-report`. Administrace má CSP vynucenou.
- **Administrace (S5):** `ADMIN_SECRET` porovnávaný v konstantním čase, bez něj
  503, v produkci minimálně 16 znaků; po 5 chybách z jedné IP (IPv6 z jednoho
  prefixu /64) blokace 15 min a jeden záznam v auditu;
  ruční spuštění sběru nejvýš 1× za 10 min přes GitHub `workflow_dispatch`
  (`GITHUB_DISPATCH_TOKEN`); statistiky jen agregacemi (`count()`, `sum()`), bez
  čtení dokumentů uživatelů; audit s hashovanou IP.
- **Plánované úlohy:** `CRON_SECRET` v konstantním čase; bez něj v produkci 503.
- **Ladění** (`/api/debug/*`, bez přihlášení: vypíše tokeny, pošle upozornění
  všem) jen s `DEBUG=true`, mimo produkci a z adresy soketu `127.0.0.1`/`::1`
  (ne z `X-Forwarded-For`), s hlavičkou `Host` `localhost`/`127.0.0.1`/`[::1]`
  a bez přeposílacích hlaviček (`Forwarded`, `X-Forwarded-*`, `X-Real-IP`,
  `Via`, `Cf-Connecting-Ip`), takže ho neotevře ani tunel (ngrok,
  cloudflared), ani stránka s DNS rebindingem. Proti CSRF z cizí stránky
  otevřené v prohlížeči vývojáře: `Origin` (je-li) jen `localhost`/`127.0.0.1`/
  `[::1]`, `Sec-Fetch-Site` (je-li) jen `same-origin`/`none` a měnící akce
  jen s `Content-Type: application/json`, které cizí stránka bez preflightu
  neodešle (`test-lesson-reminder` je proto POST). Jinak 404 jako neexistující
  cesta. Server
  poslouchá ve výchozím stavu jen na `127.0.0.1`, do sítě až s `HOST=0.0.0.0`
  (nastavuje ho obraz Dockeru uvnitř kontejneru; `deploy/lepsi-rozvrh.service`
  zůstává na `127.0.0.1` za nginx).
- **Firestore:** prohlížeč jen čte veřejná data a vlastní `users/{uid}`. Po
  přepnutí na Rust server Firestore prohlížeč nepoužívá (CSP ho už nepovoluje);
  pravidla `firestore.rules.closed` zakážou všechno čtení i zápis z prohlížeče
  a nasadí se za pár dní po přepnutí (DEPLOYMENT.md, 4.13, krok 8).
- **Databáze na serveru:** soubor SQLite (adresář `0700`, soubor `0600`) i jeho
  zálohy obsahují tokeny zařízení; leží jen tam, kam patří klíč servisního účtu.
- **Tajemství** (`.env`, servisní účet) jsou v `.gitignore`; vzor proměnných je
  `.env.example`.

## 8. Testování

| Sada | Rozsah | Výsledek (15. 11. 2026) |
|---|---|---|
| `npm test` (`node:test`, `test/*.test.js`, 24 souborů) | parser (vč. přelomu roku), prefetch s atrapou Firestore a Bakalářů, detektor změn a přechod týdne, agregáty, auth/S1, API a validace, stav/S4, upomínky, notifikace a limit FCM, admin API a stránka, iCal s vlastním validátorem, bezpečnostní hlavičky, klientské moduly (auth, XSS, SW, PWA, pohledy, tisk, rozvrh návrhu G), kontrast všech dvojic barevných tokenů v obou režimech (`g-contrast.test.js`) | 336/336, 0 todo |
| `npm run test:coverage` | pokrytí `backend/**` a `routes/**` | celkem 85,3 % řádků / 84,1 % větví (15. 11.); po složkách ze 4. 11.: `backend/` 90,7 % / 85,4 %, `routes/` 66,3 % / 76,7 % (nejméně `debug.js`, `groups.js`, `fcm.js`) |
| `npm run test:e2e` (Playwright 1.64, axe-core 4.14, `test/e2e/*.spec.js`) | 93 scénářů × projekty mobil (390×844) a desktop (1440×900): start a vykreslení, Přehled a Den, přepínání týdne a druhu, hledání (diakritika, klávesnice, skupiny), oblíbené, pohledy a historie, rozvržení a převod starých, klávesnice na blocích hodin, dialogy (fokus, Esc), Změny, Volné učebny, Společné volno, kiosk, sdílení, offline, přepnutí na příští týden přes `page.clock`, XSS, vynucená CSP, axe WCAG 2.2 AA ve 27 stavech (13 obrazovek × 2 režimy + kiosk) | 164 prošlo, 22 přeskočeno (scénáře jen pro jeden projekt), axe 0 porušení, CSP 0 porušení |

Stav k 31. 12. 2026: `npm test` 1 023 testů, 1 022 prošlo (jediné selhání, test
licence ve spritu ikon, je známé: v pracovní kopii chybí balík `lucide-static`);
Playwright 910 testů, 747 prošlo, 163 přeskočeno, 0 selhalo (19. 12.); `cargo test`
3 170 testů bez selhání.
Skripty pro hosting (`deploy/hestia/*.sh`) mají vlastní testy s náhradami za pm2,
Firebase a Bakaláře (`test/hestia-rust.test.js`, 20 testů, běží i v CI na Ubuntu).
Rust server navíc hlídá rozdílový test `tools/compare/run.js` (3.5).

E2E testy běží proti statickému serveru nad `public/`; Firebase SDK nahrazuje
atrapa (`test/e2e/support/fake-firebase.js`), `/api/*` odpovídá atrapa v testu a
každý požadavek mimo lokální server se zablokuje. Data jsou syntetická
(smyšlená jména), agregáty z nich skládá skutečný `backend/aggregates.js`. Čas je
pevně nastavený na středu 4. 11. 2026 8:20 (`page.clock`).

CI: `test.yml` (push a PR; Node 22/24 × TZ UTC/Europe/Prague, práh pokrytí 50 %),
`e2e.yml` (PR a ruční spuštění; kontrola, že commitnutý bundle odpovídá zdrojům,
Chromium headless shell, HTML report jako artefakt).

Pravidla Firestore: `npm test` hlídá jen jejich text (`test/firestore-rules.test.js`:
veřejné kolekce jen `get`, každá kolekce, kterou server používá, výslovně
zavřená). Vyhodnocení v emulátoru (`test/rules/firestore-rules.emulator.test.mjs`,
`npm run test:rules`) potřebuje Javu 21 a balíčky instalované bez zápisu do
`package.json` (`npm i --no-save --no-package-lock @firebase/rules-unit-testing@6.0.0
firebase@13.1.0 firebase-tools@15.34.2`); v CI ho pouští `rules.yml` (PR a push
do `main`/`dev` se změnou pravidel nebo testu, ručně přes Run workflow).
Akce ve workflows jsou připnuté na SHA, nové verze navrhuje Dependabot
(`.github/dependabot.yml`, měsíčně).

## 9. Známá omezení

- Data jsou tak čerstvá, jak často běží prefetch; rozvrh v Bakalářích je
  zdrojem pravdy.
- Parser závisí na struktuře stránek Bakalářů; při změně jejich HTML pojistky
  zastaví přepis dat a `/api/status` ohlásí nezdravý stav.
- Sudé a liché týdny stálého rozvrhu parser nerozlišuje; svátky se do týdenní
  řady v iCal nepromítají.
- Upomínka se doručí nejvýš jednou (zábor `failed` se neopakuje).
- Zdrojem pravdy o datech je SQLite na jednom disku jednoho serveru; ochranou
  je denní záloha na tomtéž disku, kterou je potřeba čas od času stáhnout jinam.
  Doručení upozornění z Rust serveru na zařízení zatím nikdo nepotvrdil
  (zpracování běží bez chyby), oznámení o nové adrese ani opravy vzhledu
  z 19. 12. nejsou ověřené na skutečných telefonech.
- Limit pokusů do administrace je pro každou serverless instanci zvlášť
  (na Rust serveru pro jeden proces);
  skutečnou ochranou je dlouhé náhodné tajemství. Stejně tak limity nových
  uživatelů a zápisů upozornění: brzdí jeden skript, ne útok z mnoha adres (na
  to Vercel Firewall nebo Firebase App Check). Kdo limit nových uživatelů ve
  škole vyčerpá, zastaví na 10 min první uložení novým lidem ze stejné sítě;
  čtení rozvrhů ne.
- Automatický audit přístupnosti nenahrazuje ruční test se čtečkou obrazovky a
  zvětšením 200 %; push na iOS a kiosk na televizi je nutné ověřit na zařízení.

---

*Autor: Štefan Barát – SPŠD Motol, obor IT. Maturitní práce 2026/27.*

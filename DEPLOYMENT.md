# Nasazení

Produkce běžela na **Vercelu** (statické soubory z CDN + Express API jako
serverless funkce), sběr dat na **GitHub Actions** a data ve **Firebase**
(projekt `barat-bakalari`). **Od 25. 11. 2026 běží aplikace na hostingu
s HestiaCP na `https://rozvrhy.baratslab.eu` bez Vercelu (kapitola 4) a od
19. 12. 2026 ji obsluhuje server napsaný v Rustu nad SQLite (4.13)**; Firebase
slouží jen k přihlášení a doručování upozornění. Vercel na staré adrese je od
18. 12. jen průchod na novou adresu (4.13, krok 4), dokud se nevypne (4.12).
Kapitoly 1 až 3 popisují původní provoz na Vercelu a Node serveru, který
v repozitáři zůstává pro testy a jako cesta zpět.
Kapitola 1 popisuje přechod na verzi 2.0.0: sekce 1.1–1.7 jednotlivé části,
**postup vydání krok za krokem je v 1.8**, návrat v 1.9. Kapitola 2 popisuje
provoz na vlastním serveru s rootem, kapitola 3 alternativu Vercel + vlastní
doména a přechod uživatelů na nový původ, kapitola 4 skutečné nasazení na
Hestii (uživatelský účet se SSH).

## 1. Nasazení verze 2.0.0 (Vercel)

### 1.1 Proměnné prostředí

Vercel → Project → Settings → Environment Variables (Production). Lokálně
tytéž hodnoty patří do `.env` (vzor s komentáři je `.env.example`).

| Proměnná | Kde | Povinná | Význam |
|---|---|---|---|
| `FIREBASE_SERVICE_ACCOUNT` | Vercel, GitHub secret | ano | celý servisní účet jako JSON na jednom řádku (lokálně místo něj `FIREBASE_SERVICE_ACCOUNT_PATH`) |
| `CRON_SECRET` | Vercel, GitHub secret | ano | `Authorization: Bearer …` pro `/api/cron/*`; bez něj v produkci 503 |
| `BAKALARI_USERNAME`, `BAKALARI_PASSWORD` | GitHub secret | ano | účet pro stahování rozvrhů (prefetch) |
| **`ADMIN_SECRET`** | Vercel | pro `/admin` | heslo administrace (`openssl rand -base64 32`, v produkci min. 16 znaků); bez něj `/api/admin/*` vrací 503 |
| **`GITHUB_DISPATCH_TOKEN`** | Vercel | pro „Spustit sběr“ | fine-grained PAT jen pro tento repozitář, oprávnění **Actions: Read and write** |
| **`GITHUB_REPO`** | Vercel | pro „Spustit sběr“ | `hatcyk/hezci_rozvrhy` |
| `GITHUB_DISPATCH_REF`, `GITHUB_DISPATCH_WORKFLOW` | Vercel | ne | větev a workflow pro ruční sběr (výchozí `main`, `prefetch.yml`) |
| **`CORS_ORIGINS`** | Vercel | ne | **cizí** původy, které smí volat API z prohlížeče, oddělené čárkou, bez lomítka na konci; výchozí jen vývojové `http://localhost:3000,http://127.0.0.1:3000`. Doménu, na které aplikace běží (`*.vercel.app` i vlastní), sem nepiš: stránky volají API na svém původu a ten CORS nepotřebuje (kap. 3). |
| **`ICAL_ENABLED`** | Vercel | ne | `false` vypne `/api/ical/*` (404). Výchozí zapnuto – rozhodnutí o zveřejnění strojově čitelného rozvrhu patří škole. |
| **`SEMESTER_END`** | Vercel | ne | poslední den pololetí pro stálý rozvrh v iCal (`2027-01-31`); výchozí 31. 1. nebo 30. 6. podle data |
| **`PREFETCH_CONCURRENCY`** | `prefetch.yml` | ne | souběžné požadavky na Bakaláře; výchozí i nastavená hodnota **3** (víc jen zatěžuje školní server) |
| **`BAKALARI_USER_AGENT`** | `prefetch.yml` | ne | identifikace robota vůči Bakalářům, např. `LepsiRozvrh/2.0 (+https://spsd-rozvrhy.vercel.app; kontakt)`. Výchozí je prohlížečový řetězec. `prefetch.yml` ji dnes nepředává: doplň do kroku *Run prefetch script* `BAKALARI_USER_AGENT: ${{ vars.BAKALARI_USER_AGENT }}` a nejdřív ověř ručním během, že ji server nefiltruje. |
| `LESSON_REMINDER_*`, `REMINDER_HTTP_BUDGET_MS` | Vercel | ne | upomínky (vypnutí `LESSON_REMINDER_ENABLED=false`, okno, souběžnost, 25s rozpočet odpovědi) |
| `DEBUG` | jen lokálně | ne | na Vercelu nenastavuj (Production ani Preview). `/api/debug/*` odpovídá jen při `DEBUG=true`, mimo Vercel a z 127.0.0.1, jinak 404 |
| `NEW_USERS_PER_IP_LIMIT` | Vercel | ne | kolik nových uživatelů (dokumentů `users`) smí jedna IP (IPv6 po prefixu /64) založit za 10 minut prvním zápisem (upozornění, jejich nastavení, oblíbené), pak 429 s `Retry-After`; výchozí **60** (celá škola je za jednou veřejnou IP). `/api/auth` dál vydá identitu každému, takže čtení rozvrhů limit nikdy nezastaví; zápisy existujících uživatelů se nepočítají. Limit drží každá serverless instance zvlášť. Na vlastním serveru za proxy jen s `TRUST_PROXY=1`, jinak se všichni počítají jako adresa proxy. |
| `TRUST_PROXY`, `RUN_TRIGGER` | jen vlastní server | ne | viz kapitola 2; na Hestii za Cloudflare `TRUST_PROXY=cloudflare` (4.3) |

GitHub → Settings → Secrets and variables → Actions potřebuje secrets
`BAKALARI_USERNAME`, `BAKALARI_PASSWORD`, `FIREBASE_SERVICE_ACCOUNT`,
`CRON_SECRET` a `VERCEL_URL` (adresa produkce bez lomítka na konci, např.
`https://spsd-rozvrhy.vercel.app`; přímo, ne adresa, která přesměrovává:
`check-status.yml` a `prefetch.yml` na přesměrování selžou, kap. 3).

Vercel → Settings → General → Node.js Version: **22.x** (`engines` ji vynucuje).

### 1.2 Backend a frontend najednou

Uživatelská API (`/api/fcm/*`, `/api/favorites/*`) nově vyžadují
`Authorization: Bearer <Firebase ID token>` a `/api/auth` vydává token jen pro
nový formát ID. Starý klient s novým API dostane 401, nový klient se starým
API nefunguje správně. Proto:

1. Všechny změny slouč **jedním merge commitem**. Nic z backendu ani frontendu
   nenasazuj zvlášť ani cherry-pickem a **nikdy nepoužívej squash**: `main` a
   `dev` by se rozešly a příští společné vydání by nešlo.
2. Ten commit pošli **do `main` i do `dev` jedním příkazem**
   `git push --atomic` (1.8, krok 1.3). Vercel nasazuje produkci z produkční
   větve (standardně `main`, ověř v Settings → Git), ale `prefetch.yml`
   (spouštěný z `main`) checkoutuje kód sběru z větve `dev` (`ref: dev`).
   Nový sběr zapisuje `weekStart`, `date`, `daysOff` a agregáty, které nový
   frontend čte. **Nový sběr nesmí běžet dřív než nový web:** starý odesílač
   na Vercelu nezná nové typy změn (`lesson_replaced`, `lesson_restored`) a
   poslal by upozornění s prázdným textem. Opačně (nový web, starý sběr) je
   to v pořádku. Proto se sběr na dobu pushe pozastaví (1.8, krok 1.3). Co
   způsobí, když se povede jen jedna větev, je v 1.9.
3. Bundle frontendu je commitnutý; před sloučením ověř `npm run build` (nesmí
   vzniknout rozdíl), `npm test` a `npm run test:e2e`. E2E v CI běží jen na
   pull requestu (`e2e.yml`), při přímém pushi ne. Proto nejdřív otevři PR a
   nech doběhnout všechny kontroly.
4. Otevřené karty se starou verzí po nasazení hlásí 401 u oblíbených a
   notifikací, dokud se neobnoví; service worker načítá stránku stylem
   „network-first“, takže stačí nové otevření aplikace.

Návrat je v 1.9. Samotný Instant Rollback na Vercelu nestačí, protože nevrací
sběr ve větvi `dev`.

### 1.3 Migrace uživatelů

Nic se nespouští ručně. Při prvním otevření nové verze klient pošle uložené
`localStorage.userId`:

- starý formát `anonymous-<ms>` + ID token relace, kterou k němu založila verze
  1.x (stejné SDK 9.22.0, relace v prohlížeči zůstává) → server v jedné
  transakci zkopíruje nastavení z `users/{starý}` do `users/anon-<uuid>`
  (s `migratedFrom`, `migratedAt`), starý dokument smaže a zapíše
  `userMigrations/{starý}`. **Tokeny zařízení se nepřenáší**: prohlížeč s
  povolenými upozorněními si token po převodu zaregistruje znovu sám. Kdo
  token nikdy nezaregistruje (upozornění zakázaná), nepřijde o nic jiného;
- opakovaný pokus z téže relace Firebase dostane totéž nové ID (záznam v
  `userMigrations`), jiná relace dostane nové prázdné ID;
- bez ID, s neplatným ID nebo s ID, ke kterému volající nemá relaci, vznikne
  nové prázdné `anon-<uuid>`. Kdo starý identifikátor jen zná nebo uhodne,
  nezíská nic.

Prohlížeč, který přišel o přihlášení Firebase, ale ne o `userId`, dostane nové
prázdné ID a starý dokument zůstane. Jakmile na tomto zařízení znovu zapne
upozornění, server token ze starých dokumentů `anonymous-*` odebere, takže
upozornění nechodí dvakrát ani z dokumentu, který už uživatel nevidí. Dokumentů
`anon-*` jiných uživatelů se to nikdy nedotkne.

Migrace starý dokument maže. **Bez zálohy `users` (1.8, krok 0.5) je
nevratná.** Spravovaný export Firestore vyžaduje zapnuté placení, proto je v
repozitáři `scripts/backup-users.js` (export do JSON a obnova chybějících
dokumentů).

Uživatelé, kteří aplikaci neotevřou, zůstávají pod starým ID a upozornění
dostávají dál (odesílání tokeny nemění). Index sledovaných rozvrhů
(`watchedKeys`, `watchedTypes`) doplní starým dokumentům jednorázová migrace
`watchIndexV2` při prvním běhu notifikací.

Kontrola: Firestore → `users`, filtr `migratedFrom` existuje; v `/admin`
statistiky uživatelů. Dokumenty `users/anonymous-*`, které se ani po několika
měsících nepřevedly, můžeš smazat (jejich uživatelé aplikaci neotevírají).

### 1.4 Pravidla a indexy Firestore

Repozitář obsahuje `firestore.rules` a `firestore.indexes.json` (index
`runs: job ↑, startedAt ↓` pro administraci). Prohlížeč smí jen **číst po
jednom dokumentu** (`get`) čtyři veřejné kolekce `definitions`, `timetables`,
`metadata` a `aggregates`, a to jen přihlášený. Dotaz na celou kolekci
(`list`) je zakázaný, aby jeden návštěvník nevyčerpal denní limit čtení.
`users` a všechny serverové kolekce (`userMigrations`, `changes`,
`lesson_notifications_sent`, `runs`, `system`, `audit`) jsou pro prohlížeč
zavřené. Zapisuje jen server přes Admin SDK, na které se pravidla nevztahují.

Pravidla patří **do téhož sezení jako vydání**, hned po ověření nového
klienta (1.8, krok 1.6), ne „někdy potom“. Klient 1.x se přihlašuje a čte jen
jednotlivé dokumenty, takže mu nová pravidla vyhoví. Dokud pravidla
nasazená nejsou, platí to, co je v konzoli, a to nikdo neověřil.

1. Ulož si stávající pravidla a seznam indexů: konzole Firebase → Firestore →
   Rules (zkopírovat do souboru) a Indexes.
2. Test pravidel v emulátoru musí být **zelený před nasazením**:
   GitHub → Actions → *Firestore rules* → Run workflow (spouští se i samo na
   PR, který mění pravidla). Lokálně to jde jen s Javou 21:

   ```bash
   npm i --no-save --no-package-lock @firebase/rules-unit-testing@6.0.0 firebase@13.1.0 firebase-tools@15.34.2
   npm run test:rules
   ```

   Projekt `demo-lepsi-rozvrh` se nikdy nedotkne produkce. Test není součástí
   `npm test`; `npm test` jen hlídá, že pravidla vyjmenovávají všechny
   kolekce, které kód používá.
3. Nasazení pravidel i indexů:

   ```bash
   npx firebase-tools@15.34.2 login
   npx firebase-tools@15.34.2 deploy --only firestore --project barat-bakalari
   ```

   **Nepoužívej `--force`**: smazal by indexy, které nejsou v souboru. Index se
   staví několik minut; do té doby `/admin` ukazuje varování a čte náhradní
   cestou.
4. Ověř v aplikaci, že se načte rozvrh, Změny, Volné učebny a kiosk (živý
   odběr) a že v konzoli prohlížeče není `permission-denied`.
5. Návrat: vložit pravidla uložená v kroku 1. Při návratu webu na 1.x to
   potřeba není, klient 1.x s novými pravidly funguje.

### 1.5 Plánování: cron-job.org → `workflow_dispatch`

Plánovač GitHubu běhy zpožďuje nebo vynechává (medián rozestupu kolem 5 h).
Nová verze přitom ve školní den 6–18 h hlásí data starší než 120 minut jako
zastaralá a `check-status.yml` pak padá každých 10 minut. Úloha **Prefetch**
proto musí běžet **ještě před vydáním** (1.8, krok 0.6). Funguje už s 1.x,
protože stará `prefetch.yml` v `main` `workflow_dispatch` přijímá.
`schedule` v `prefetch.yml` zůstává jako záloha a souběh řeší `concurrency`.

1. Token: GitHub → Settings → Developer settings → Personal access tokens →
   **Fine-grained tokens** → Resource owner `hatcyk`, *Only select repositories*
   → `hezci_rozvrhy`, Repository permissions → **Actions: Read and write**,
   expirace (např. 30. 6. 2027). Může to být jiný token než
   `GITHUB_DISPATCH_TOKEN`, aby šly zrušit zvlášť.
2. cron-job.org, úloha **Prefetch** (před vydáním):
   - `POST https://api.github.com/repos/hatcyk/hezci_rozvrhy/actions/workflows/prefetch.yml/dispatches`
   - hlavičky `Authorization: Bearer <PAT>`, `Accept: application/vnd.github+json`,
     `X-GitHub-Api-Version: 2026-03-10`, `User-Agent: lepsi-rozvrh-cron`,
     `Content-Type: application/json`
   - tělo `{"ref":"main"}`; úspěch = HTTP 200 (`workflow_run_id`, `html_url`)
   - plán každých 15 min, Po–Pá 6–18 h, **časové pásmo Europe/Prague**
     (nastavuje se u úlohy, výchozí je UTC); druhá úloha 1× za hodinu mimo tuto dobu.
3. Úloha **Notifikace** (po vydání): `GET <VERCEL_URL>/api/cron/process-notifications`,
   hlavička `Authorization: Bearer <CRON_SECRET>`, každých 5 min.
4. Úloha **Upomínky** (po vydání): `GET …/api/cron/lesson-reminders`, stejná
   hlavička, každou minutu, Po–Pá 7–17 h, Europe/Prague. cron-job.org čeká
   nejvýš 30 s, endpoint proto odpoví do 25 s (200, nebo 202 a běh pokračuje).
   Aby Vercel práci po odpovědi 202 nezmrazil, lze doinstalovat
   `@vercel/functions` (kód použije `waitUntil` sám).
5. Kontrola: v `runs` mají běhy prefetche `trigger: 'dispatch'`; `/admin` →
   rozestupy běhů za 7 dní.

Po sběru volá `prefetch.yml` zpracování notifikací. Když se `CRON_SECRET` na
Vercelu a v GitHubu liší, krok *Process notifications after prefetch* teď
viditelně selže (401/503) místo toho, aby chybu spolkl. Červený krok znamená
zkontrolovat tajemství.

### 1.6 CSP a skripty třetích stran

Aplikace posílá `Content-Security-Policy-Report-Only` a hlášení zapisuje do
logu (Vercel → Logs, řádky `🛡️ CSP report`). Administrace má CSP vynucenou už
teď. E2E test `test/e2e/csp.spec.js` politiku v prohlížeči vynucuje a hlídá,
že aplikace nic neporuší (ověřuje hashe inline skriptů a zdroje načítané při
startu; skutečné spojení Firebase SDK v testu není).

Skripty z cizích serverů:

- **Firebase SDK** se načítá z `https://www.gstatic.com/firebasejs/9.22.0/`
  s otiskem `integrity` (SRI) a `crossorigin="anonymous"`. Prohlížeč soubor s
  jiným obsahem nespustí, ani když přijde z mezipaměti service workeru (ten
  SDK ukládá a podává v režimu `cors`). CSP povoluje gstatic jen pod cestou
  této verze. Přechod na jinou verzi SDK:
  1. Změnit verzi všude: `public/index.html` (4× `src`),
     `public/firebase-messaging-sw.js` (2× `importScripts` a
     `CROSS_ORIGIN_PRECACHE`), `backend/security-headers.js`
     (`FIREBASE_SDK_BASE`). Shodu hlídá `test/client-sdk-integrity.test.js`.
  2. Spočítat otisky a zapsat je do `integrity="sha384-…"` v `index.html`:

     ```bash
     for f in app auth firestore messaging; do curl -s https://www.gstatic.com/firebasejs/X.Y.Z/firebase-$f-compat.js | openssl dgst -sha384 -binary | openssl base64 -A; echo; done
     ```

     Soubory musí mít hlavičku `Access-Control-Allow-Origin: *`
     (`curl -sI …`), jinak je prohlížeč s `crossorigin` zablokuje.
  3. `npm run build` (CSP do `vercel.json`), `npm test`, `npm run test:e2e`.
  4. Po nasazení zkontrolovat konzoli prohlížeče. Špatný otisk nebo chybějící
     CORS znamená, že prohlížeč SDK zablokuje a aplikace běží jen z uložených
     dat („Nepodařilo se připojit k databázi rozvrhů…“).
- **Vercel Web Analytics a Speed Insights** se načítají z vlastní domény
  (`/_vercel/insights/script.js`, `/_vercel/speed-insights/script.js`) až po
  načtení stránky, ne z jsDelivr. Ty cesty existují, jen když jsou obě služby
  zapnuté v projektu (Vercel → Project → Analytics → Web Analytics, Speed
  Insights) a projekt je potom znovu nasazený. Bez toho vrací 404: aplikace
  běží dál, jen se nic neměří. Stránka si skripty vyžádá, jen když ji podává
  Vercel: po načtení pošle `HEAD /` a pokračuje, jen když odpověď nese
  `x-vercel-id`. Tu Vercel přidává ke každé odpovědi, na `*.vercel.app` i na
  vlastní doméně projektu. Na vlastním serveru (kapitola 4) se na `/_vercel/*`
  neptá vůbec. Podle jména hostitele (`*.vercel.app`) se to nerozhoduje,
  protože by analytika zmizela na vlastní doméně u Vercelu (kapitola 3).
  Nová proměnná prostředí by zase byla další nastavení, na které se dá
  zapomenout. Balíčky z npm/jsDelivr ani `va.vercel-scripts.com` do stránky
  ani do CSP nevracej.

Přechod z Report-Only na vynucenou CSP:

1. Nech Report-Only běžet aspoň 2–3 týdny a sleduj hlášení. Hlášení z
   rozšíření prohlížeče (`chrome-extension://…`) ignoruj.
2. V `backend/security-headers.js` ve funkci `baseHeaders()` přejmenuj klíč
   `Content-Security-Policy-Report-Only` na `Content-Security-Policy`.
3. `node tools/csp-hashes.js --write` – přepíše hlavičky ve `vercel.json`.
4. V `test/security-headers.test.js` uprav test „Express: hlavičky …“
   (čte `content-security-policy-report-only` a očekává, že vynucená chybí).
5. `npm test`, `npm run test:e2e`, nasadit a znovu sledovat logy.

Po každé změně inline skriptu v `public/index.html` spusť `npm run build`
(přepočítá hashe ve `vercel.json`), jinak `npm test` selže.

### 1.7 Kontrolní seznam po nasazení

```bash
URL=https://spsd-rozvrhy.vercel.app            # po přechodu na vlastní doménu https://$DOMENA (kap. 3)
curl -s $URL/api/status                       # po prvním sběru isHealthy: true, čerstvé lastSuccessAt
curl -sI $URL/ | grep -iE 'content-security-policy|x-frame-options|nosniff'
curl -s -X POST -H 'Content-Type: application/json' -d '{}' $URL/api/auth   # userId: anon-…
curl -s -o /dev/null -w '%{http_code}\n' $URL/api/favorites/anon-00000000-0000-4000-8000-000000000000   # 401
curl -s -o /dev/null -w '%{http_code}\n' $URL/api/cron/cleanup                # 401
curl -s -o /dev/null -w '%{http_code}\n' $URL/api/debug/status                # 404 (ladicí API na Vercelu nikdy neběží)
curl -s -o /dev/null -w '%{http_code}\n' $URL/api/admin/health                # 401 (503 = chybí ADMIN_SECRET); počítá se jako 1 chybný pokus
curl -fsS -H "Authorization: Bearer $CRON_SECRET" $URL/api/cron/process-notifications   # 200: tajemství na Vercelu sedí
curl -s -o /dev/null -w '%{http_code}\n' $URL/_vercel/insights/script.js       # na Vercelu 200 (404 = Web Analytics nejsou zapnuté, 1.6); na Hestii 404 a stránka se neptá
```

- [ ] Proměnné z 1.1 nastavené na Vercelu i v GitHubu, Node.js 22.x, `DEBUG`
      nenastavená v Production ani v Preview.
- [ ] `main` i `dev` ukazují na stejný merge commit (`git ls-remote origin main dev`);
      Vercel nasadil `main`.
- [ ] Ruční běh `prefetch.yml` (Actions → Run workflow nebo `/admin` → Spustit
      sběr): v logu „✅ Login successful“, `runs` má záznam `status: ok`.
      **První běh nic nehlásí** („not compared: previous_without_week“) a
      jednorázově přepíše všechny snímky (nově s `date` a `weekStart`).
- [ ] `aggregates/changes_*` a `aggregates/freeRooms_*` existují; pohledy Změny a
      Volné učebny ukazují data.
- [ ] `system/migrations` má `watchIndexV2: true` (po prvním běhu notifikací).
- [ ] Aplikace v prohlížeči: rozvrh se načte, oblíbené se uloží, v konzoli
      nejsou chyby ani 401.
- [ ] Notifikace na testovacím telefonu (Android i iPhone s aplikací na ploše):
      zapnout, sledovat třídu, ověřit doručení při změně a upomínku.
- [ ] Zařízení, kde byla 1.x se zapnutými upozorněními: po otevření má
      `localStorage.userId` tvar `anon-…`, ve Firestore má `users/anon-…`
      `migratedFrom` a znovu zaregistrovaný token, sledované rozvrhy i
      oblíbené sedí.
- [ ] Kiosk na chodbě po nasazení ukazuje dnešní změny (po jednom
      automatickém obnovení); jinak ho obnov ručně.
- [ ] Konzole prohlížeče bez „Failed to find a valid digest“ (otisky SDK, 1.6).
- [ ] `/admin`: přihlášení `ADMIN_SECRET`, semafor stáří dat, běhy, statistiky.
- [ ] Pravidla a indexy Firestore nasazené (1.4), aplikace bez `permission-denied`.
- [ ] cron-job.org: historie úloh hlásí 200/202, `check-status.yml` je zelený.
- [ ] `/api/ical/Class/<id>.ics` vrací kalendář (nebo 404 při `ICAL_ENABLED=false`).
- [ ] Vercel → Logs: hlášení CSP (1.6).

### 1.8 Postup vydání krok za krokem

**Pracuj v čerstvém klonu** (`git clone https://github.com/hatcyk/hezci_rozvrhy`).
Starší lokální checkout může mít historii z doby před jejím přepsáním
(13. 11. 2026). Push z něj by ji vrátil do `main`.

Čas vydání: **mimo výuku** (pátek večer nebo sobota), ne v noci na pondělí.
První běh nového sběru nic neporovnává, takže změny zveřejněné mezi posledním
starým a prvním novým během se nikdy neohlásí.

**Fáze 0: příprava (produkci nemění)**

| # | Co udělat | Jak ověřit | Návrat |
|---|---|---|---|
| 0.1 | `git fetch origin`; `git merge-base --is-ancestor origin/dev origin/main` a `git merge-base --is-ancestor origin/2.0 origin/design-g`; sloučení nanečisto `git merge-tree --write-tree origin/main origin/design-g` | oba příkazy skončí 0, merge-tree bez konfliktu | — |
| 0.2 | Vercel: Production Branch = `main`, Node 22.x, proměnné z 1.1 (nově `ADMIN_SECRET`, `GITHUB_DISPATCH_TOKEN`, `GITHUB_REPO`); `DEBUG` v Production ani Preview nenastavená; zjistit, zda Preview má produkční servisní účet a zda je zapnutá Deployment Protection | výpis proměnných; proměnné platí až pro další nasazení | smazat proměnné |
| 0.3 | Rozhodnout `ICAL_ENABLED` | zapsáno | — |
| 0.4 | Lokálně `npm ci && npm run build && git diff --exit-code && npm test && npm run test:e2e`; otevřít PR `design-g → main` (zatím neslučovat) | `test.yml`, `e2e.yml` a `rules.yml` zelené na PR | zavřít PR |
| 0.5 | Záloha `users` mimo repozitář: `node scripts/backup-users.js export ~/zalohy/users-$(date +%F).json` (s produkčním servisním účtem; obsahuje tokeny zařízení); uložit pravidla a indexy (1.4, krok 1); `git tag v1-last origin/main && git push origin v1-last`; poznamenat ID současného produkčního nasazení na Vercelu | skript vypíše počet dokumentů; `restore` bez `--yes` nad týmž souborem hlásí „0 chybí“; tag na GitHubu | — |
| 0.6 | cron-job.org: PAT a úloha Prefetch (1.5, kroky 1–2) | v Actions běhy `workflow_dispatch` po 15 min, sběr zelený | vypnout úlohu |

**Fáze 1: přepnutí, v jednom sezení (asi 30–45 min)**

| # | Co udělat | Jak ověřit | Návrat |
|---|---|---|---|
| 1.1 | Ručně pustit starý sběr (Actions → Prefetch → Run workflow) a nechat doběhnout upozornění | běh zelený; ve `changes` nic se `sent == false` | — |
| 1.2 | `git checkout -B release origin/main && git merge --no-ff origin/design-g`, pak `npm ci && npm test` | testy zelené, `git diff origin/design-g` prázdný | `git branch -D release` |
| 1.3 | Pozastavit sběr: cron-job.org → úloha Prefetch vypnout, GitHub → Actions → *Prefetch Timetable Data* → *Disable workflow*. Pak `git push --atomic origin release:main release:dev`, počkat na nasazení na Vercelu a teprve potom workflow znovu povolit (*Enable workflow*) | `git ls-remote origin main dev` = stejné SHA; Vercel: nasazení toho SHA „Ready“ na produkční doméně; `test.yml` zelené | 1.9 |
| 1.4 | Kontroly `curl` z 1.7 včetně kladné zkoušky cronu | `/api/auth` → `anon-…`; oblíbené 401; ladění 404; cron s tajemstvím 200; v logu „Watch index backfilled“ | — |
| 1.5 | Ruční nový sběr č. 1, po něm č. 2 | č. 1: „Login successful“, „not compared: previous_without_week“, `runs` `status: ok`, `system/health.lastSuccessAt` čerstvé, existují `aggregates/changes_*` a `freeRooms_*`. Č. 2: porovnává, nových dokumentů `changes` je málo. Pak znovu zapnout úlohu Prefetch na cron-job.org | — |
| 1.6 | Zařízení s 1.x a zapnutými upozorněními: otevřít aplikaci (bod z 1.7); v DevTools nový service worker a jediná mezipaměť `bakalari-shell-…` | `users/anon-…` s `migratedFrom` a tokenem; Změny a Volné učebny mají data; konzole bez chyb a 401 | — |
| 1.7 | Pravidla a indexy (1.4, kroky 3–4) | aplikace bez `permission-denied`; v simulátoru pravidel přihlášený nečte `users/…` ani `list` na `timetables` | vložit uložená pravidla zpět |
| 1.8 | cron-job.org: úlohy Notifikace a Upomínky (1.5, kroky 3–4); `/admin` přihlášení | historie úloh 200/202; semafor stáří dat zelený | vypnout úlohy |

Co se v okamžiku 1.3 stane uživatelům 1.x:

- *Otevřená karta 1.x* čte rozvrh dál přímo z Firestore; ukládání oblíbených a
  nastavení upozornění vrací 401, dokud stránku neobnoví. Nic se neztrácí.
- *Další otevření aplikace:* starý service worker pustí navigaci na síť → nové
  `index.html` a bundle; nový service worker se nainstaluje, převezme stránky a
  smaže starou mezipaměť. Starý worker ale stránce ještě podá SDK Firebase
  bez CORS, které kontrola otisku (1.6) odmítne. Jakmile stránku převezme
  nový worker, aplikace se proto **jednou sama obnoví**, a to do 10 s od
  startu, pokud uživatel ještě nic neudělal. Jinak ukáže lištu „Je k
  dispozici nová verze. Obnovit“. Kiosk (`?kiosk=changes`) se obnoví sám
  kdykoli, jen jednou za relaci karty.
- *Nastavení v prohlížeči* (motiv, vybraný rozvrh, rozvržení) zůstane, stará
  rozvržení se převedou na Den.
- *Nastavení na serveru* se při prvním otevření přesune pod nové ID (1.3).
- *Upozornění:* odběr push i token se nemění; kdo aplikaci neotevře, dostává
  upozornění dál pod starým ID.

### 1.9 Návrat

Pořadí je podstatné:

1. Pozastavit úlohy Notifikace a Prefetch na cron-job.org a v GitHub Actions
   vypnout workflow *Prefetch Timetable Data* a `process-notifications`.
   Starý web s novým sběrem by posílal upozornění s prázdným textem.
2. Vercel → Deployments → nasazení poznamenané v kroku 0.5 → *Instant
   Rollback*. Pozor: Instant Rollback pozastaví automatické přiřazení
   produkční domény a další push do `main` se sám neprojeví, dokud návrat v
   Vercelu nezrušíš.
3. `git revert -m 1 <merge>` a `git push --atomic origin HEAD:main HEAD:dev`
   (ne force-push).
4. Pustit jednou starý sběr. Starý sběr porovnává snímky zapsané novým (jiné
   složení) a může vyrobit falešné změny: dokumenty `changes` se `sent == false`,
   které z něj vzniknou, před obnovením upozornění zkontroluj a případně smaž.
5. Pravidla lze nechat (klient 1.x se přihlašuje). Zůstane-li web na 2.0 a
   vrací se jen sběr (`dev`), smaž `system/health`, jinak aplikace natrvalo
   hlásí zastaralá data, přestože jsou čerstvá.
6. Obnovit úlohy z kroku 1.

Uživatelé převedení na `anon-<uuid>` zůstanou funkční i v 1.x (staré
`/api/auth` podepíše jakékoli ID). Dokumenty smazané migrací vrátí jen záloha
z kroku 0.5: `node scripts/backup-users.js restore <soubor>` vypíše, kolik jich
chybí, a s `--yes` je založí znovu. Existující dokumenty nepřepisuje.

Částečné vydání:

| Stav | Důsledek |
|---|---|
| Sloučen jen `main` | Změny a Volné učebny trvale prázdné (sběr 1.x agregáty nepíše) |
| Sloučeno, cron-job.org nenastaven | pruh „zastaralá data“ většinu dne, e-mail z `check-status` každých 10 min |
| Sloučeno, pravidla nenasazena | platí neověřená pravidla z konzole |
| Vrácen jen sběr (`dev`) | trvalý falešný stav „zastaralá data“ (krok 5) |
| Instant Rollback a pak nový push | nová verze se sama nenasadí (krok 2) |
| Vyměněn klíč servisního účtu před koncem okna pro návrat | Instant Rollback míří na nasazení, které se k Firebase nepřihlásí (1.10) |
| Sloučení přes squash | `main` a `dev` se rozejdou |

### 1.10 Po vydání

Prvních 24–48 h sleduj `check-status`, logy Vercelu (401, 429, hlášení CSP,
řádky „Legacy user“) a přírůstek `users` s `migratedFrom`.

Po uzavření okna pro návrat (např. za týden):

1. **Vyměnit klíč servisního účtu.** Každé starší nasazení na Vercelu (i
   náhledy větví) má vlastní trvalou adresu a proměnné z doby sestavení, tedy
   i produkční servisní účet. Jeho staré `/api/auth` dál podepíše token pro
   libovolné ID, a to i po vydání. Výměna zavře i obchvat limitu nových
   uživatelů: s takovým tokenem pro libovolné `anonymous-<ms>` projde v novém
   `/api/auth` převod starého ID, který se do limitu nepočítá (zápis do
   `userMigrations`, případně nový dokument `users` z převedeného nastavení).
   Postup: konzole Firebase → Project settings
   → Service accounts → *Generate new private key* → nový JSON vlož do
   `FIREBASE_SERVICE_ACCOUNT` na Vercelu a v GitHub secrets → znovu nasadit →
   ověřit 1.7 → Google Cloud → IAM → Service accounts → Keys → **smazat starý
   klíč**. Stažený soubor nenechávej v repozitáři (`.gitignore` zachytí
   výchozí název `*firebase-adminsdk*.json`, i tak ho po vložení smaž).
2. Smazat stará nasazení na Vercelu, nebo zapnout Deployment Protection
   (Vercel Authentication) pro vše mimo produkční doménu.
3. Odebrat adresy náhledů z omezení webového klíče Firebase (Google Cloud →
   Credentials → API key → Website restrictions).
4. Zavřít PR #51, otagovat `v2.0.0`.
5. Ochrana větví `main` a `dev` na GitHubu (žádný force-push, PR s kontrolami).
   S produkčními tajemstvími se spouští kód z `dev`.

Další zpevnění, které repozitář samo neudělá:

- **Pravidlo rate limitu ve Vercel Firewall** pro `/api/auth` a `/api/fcm/*`.
  Limit nových uživatelů (`NEW_USERS_PER_IP_LIMIT`) a zápisů upozornění drží každá
  serverless instance ve vlastní paměti, takže je jen hrubý.
- **Firebase App Check** s vynucením pro Firestore (vyžaduje klíč reCAPTCHA a
  úpravu klienta).
- Rozpočtové upozornění v Google Cloud.
- PR od Dependabotu (akce, měsíčně) slučovat do `main` i `dev`: naplánované
  běhy berou workflow z `main`. Sběr instaluje závislosti s
  `--ignore-scripts`; kdyby nová závislost instalační skript potřebovala,
  sběr selže už při načtení modulu.
- Vynucení CSP (1.6) a smazání nepřevedených `users/anonymous-*` (1.3).

## 2. Vlastní server (Docker nebo systemd)

Aplikace nic na Vercelu nevyžaduje. Firebase (Firestore + notifikace) zůstává,
přesouvá se jen webová část a plánované úlohy.

### 2.1 Co server potřebuje

| Požadavek | Proč |
|---|---|
| Node.js 22 (nebo Docker, obraz `node:22-alpine`) | běh aplikace |
| Odchozí přístup na `mot-spsd.bakalari.cz` | stahování rozvrhů |
| Odchozí přístup na `*.googleapis.com` | Firestore a odesílání notifikací |
| **HTTPS s platným certifikátem** | bez něj nefungují notifikace ani instalace PWA |
| Pásmo serveru `Europe/Prague` (`timedatectl`) | cron čte plán v systémovém pásmu |
| ~300 MB RAM, ~500 MB disku | Node proces a závislosti |

Service worker, push i instalace fungují jen v zabezpečeném kontextu
(`https://` nebo `http://localhost`). Certifikát může být z Let's Encryptu nebo
školní CA, kterou mají žáci v zařízeních.

### 2.2 Konfigurace

`cp .env.example .env` a vyplň proměnné z 1.1 (místo `FIREBASE_SERVICE_ACCOUNT`
lze `FIREBASE_SERVICE_ACCOUNT_PATH`). Navíc:

| Proměnná | Význam |
|---|---|
| `PORT` | port aplikace (výchozí 3000) |
| `HOST` | adresa, na které server poslouchá: výchozí `127.0.0.1` (jen tento počítač), `0.0.0.0` = celá síť. Obraz Dockeru nastavuje `0.0.0.0` (uvnitř kontejneru; ven jen `127.0.0.1:3000` podle `docker-compose.yml`), `deploy/lepsi-rozvrh.service` `127.0.0.1` (nginx na stejném stroji) |
| `CORS_ORIGINS` | jen cizí původy, které volají API z prohlížeče; doménu serveru (např. `https://rozvrh.skola.cz`) sem psát nemusíš, stránky z ní volají API na svém původu (kap. 3) |
| `TRUST_PROXY=1` / `cloudflare` | `cloudflare` = Cloudflare (proxy) → nginx na stejném stroji → aplikace, jako na Hestii (4.3): návštěvník z `CF-Connecting-IP`, ale jen když nginx v `X-Real-IP` hlásí adresu z rozsahů Cloudflare. `1` = jen za vlastní reverzní proxy: IP klienta z `X-Real-IP` (případně `X-Forwarded-For`) pro limity (administrace, noví uživatelé) a audit. `docker-compose.yml` i `deploy/lepsi-rozvrh.service` ho nastavují, protože obě varianty stojí za nginx (`deploy/nginx.conf.example` obě hlavičky přepíše na adresu, kterou vidí). **Bez proxy (port vystavený přímo) ho nastavit nesmíš:** hlavičky by si poslal kdokoli sám a obešel by limity. Jiná proxy musí `X-Real-IP` přepisovat, ne jen předávat (Apache `mod_proxy`, HAProxy `option forwardfor` ani Caddy to samy nedělají) |
| `RUN_TRIGGER=cron` | označení běhů v `runs` (nastavuje ho `deploy/crontab.example`) |

`.env` ani servisní účet nikdy necommituj (jsou v `.gitignore`).

### 2.3 Varianta A: Docker (doporučeno)

```bash
git clone https://github.com/hatcyk/hezci_rozvrhy /srv/lepsi-rozvrh
cd /srv/lepsi-rozvrh
cp .env.example .env && $EDITOR .env
docker compose up -d --build
```

Kontejner poslouchá na `127.0.0.1:3000`, před něj patří reverzní proxy s TLS
(vzor `deploy/nginx.conf.example`). Obraz má healthcheck na `/api/status`.
`docker-compose.yml` nastavuje `TRUST_PROXY=1`: IP klienta pro limity bere
z hlavičky proxy. Když port vystavíš přímo (`"3000:3000"`, bez proxy),
`TRUST_PROXY` odstraň, jinak by si kdokoli poslal vlastní adresu.
Při použití souboru se servisním účtem nech v `docker-compose.yml`
odkomentovaný volume, jinak ho smaž a vyplň `FIREBASE_SERVICE_ACCOUNT`.

### 2.4 Varianta B: Node přímo + systemd

```bash
sudo useradd --system --home /srv/lepsi-rozvrh rozvrh
git clone https://github.com/hatcyk/hezci_rozvrhy /srv/lepsi-rozvrh
cd /srv/lepsi-rozvrh
npm ci --omit=dev
cp .env.example .env && $EDITOR .env
sudo chown -R rozvrh:rozvrh /srv/lepsi-rozvrh
sudo cp deploy/lepsi-rozvrh.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now lepsi-rozvrh
```

Služba poslouchá jen na `127.0.0.1:3000` s `TRUST_PROXY=1`; před ni patří
nginx na stejném stroji podle `deploy/nginx.conf.example`. Bez proxy (port
vystavený přímo, `HOST=0.0.0.0`) `TRUST_PROXY` nastavit nesmíš.

### 2.5 Plánované úlohy

Server ve školní síti z internetu většinou dostupný není, úlohy proto běží
lokálně přes cron (vzor `deploy/crontab.example`, `CRON_SECRET` pak není třeba):

| Úloha | Interval | Příkaz |
|---|---|---|
| Stažení rozvrhů a detekce změn | 15 min | `node scripts/run-prefetch.js` (`npm run prefetch`) |
| Odeslání notifikací o změnách | 5 min | `node scripts/process-notifications.js` |
| Upomínky před hodinou | 1 min, Po–Pá 7–17 h | `node scripts/send-lesson-reminders.js` |
| Úklid starých záznamů | denně | `node scripts/cleanup.js` |

V Dockeru předřaď `docker compose exec -T app`.

**Pozor:** když zároveň poběží GitHub Actions / cron-job.org proti Vercelu,
obě instance zapisují do stejného Firestore a notifikace mohou přijít dvakrát.
Po přechodu workflow i úlohy na cron-job.org vypni.

### 2.6 Aktualizace

```bash
cd /srv/lepsi-rozvrh && git pull
docker compose up -d --build                              # Docker
npm ci --omit=dev && sudo systemctl restart lepsi-rozvrh  # systemd
```

Frontend je předsestavený a commitnutý (`public/css/app.css`,
`public/js/app.js`), na serveru se nic nebuilduje.

### 2.7 Ověření

```bash
curl -s https://rozvrh.skola.cz/api/status          # isHealthy: true
npm run prefetch                                    # ruční sběr (produkční data!)
```

V prohlížeči zkontroluj, že se rozvrh načte, že jdou zapnout notifikace (bez
HTTPS selže) a že v konzoli není chyba service workeru. Dál platí kontrolní
seznam 1.7.

## 3. Vlastní doména

> **Rozhodnutí studenta (25. 11. 2026): hosting Hestia, ne Vercel.**
> `https://rozvrhy.baratslab.eu` běží na hostingu s HestiaCP podle
> kapitoly 4. Záznam `rozvrhy` v Cloudflare proto zůstává `A` přes proxy na
> server s Hestií a postup 3.1 (CNAME na Vercel, doména ve Vercelu) se
> **nedělá**. Kapitola zůstává jako alternativa, kdyby se aplikace na Vercel
> vracela s vlastní doménou. Na Hestii platí beze změny úvod kapitoly
> (aplikace na doméně nezávisí), krok 4 z 3.1 (omezení klíče Firebase, 4.7),
> krok 8 (iCal) a celá 3.2 (přechod uživatelů na nový původ, 4.12).

Aplikace na doméně nezávisí a na nové adrese běží bez změny kódu:

- klient volá jen relativní adresy (`/api/…`, `/firebase-messaging-sw.js`) a
  odkazy skládá z `location.origin` (sdílení, odběr iCal, deep linky z
  upozornění v service workeru přes `self.location.origin`);
- manifest má `id`, `start_url` i `scope` relativní (`/`), CSP povoluje
  `'self'`, iCal má `PRODID` a `UID` bez domény (`…@lepsi-rozvrh`), takže
  tentýž rozvrh z obou domén má stejné události;
- adresa nasazení je jen v nastavení: GitHub secret `VERCEL_URL`, úlohy na
  cron-job.org, omezení klíče Firebase a tento dokument. Hlídají to
  `test/domain.test.js` (žádná adresa nasazení v kódu, `vercel.json`,
  workflow ani `deploy/`; přesměrování shodí úlohy) a
  `test/e2e/domain.spec.js` (aplikace na cizí doméně se přihlásí, sdílí a
  nabízí kalendář s adresou té domény).

**CORS se kvůli doméně nemění.** Prohlížeč posílá `Origin` i u požadavků na
vlastní původ (u každého POST, PUT a DELETE), ale na stejný původ CORS
neuplatňuje a `cors()` požadavek nikdy neodmítne, jen nepřidá hlavičky.
Server proto svou adresu znát nemusí a `Host` ani `X-Forwarded-Host` pro CORS
nečte. Obojí si klient mimo prohlížeč pošle, jaké chce; `X-Forwarded-Host`
Vercel nastavuje shodně s `host` (doména, kterou návštěvník otevřel), ale
vlastní server bez proxy ho nepřepisuje. Porovnávat `Origin` s nimi by nic
nepřidalo (stejný původ CORS nepotřebuje) a rozhodnutí by záviselo na
hlavičkách, které server neřídí. Test v
`test/routes.test.js`: stránka na libovolné doméně (Origin = její Host)
projde bez `CORS_ORIGINS`, cizí původ povolení nedostane ani s podvrženým
`Host` nebo `X-Forwarded-Host`.

### 3.1 Postup

Název domény je v celé kapitole jen v proměnné níže. Pro jiný název změň
tento řádek a hodnoty, které podle něj vyplníš v administracích:

```bash
DOMENA=rozvrhy.baratslab.eu
STARA=spsd-rozvrhy.vercel.app
```

Kroky 1–4 zprovozní doménu vedle staré a nic nerozbijí. Kroky 5–6 přepnou
plánované úlohy, zbytek jsou kontroly. Stará adresa po celou dobu běží dál
(varianta A ve 3.2).

0. **Před začátkem:** jméno je v zóně volné a certifikát půjde vydat.
   ```bash
   dig +short $DOMENA                      # prázdné: žádný starý záznam ani zástupný *
   dig CAA $DOMENA +noall +answer; dig CAA baratslab.eu +noall +answer
   ```
   Žádný záznam CAA je v pořádku. Pokud nějaký je, musí obsahovat
   `0 issue "letsencrypt.org"`: Vercel vydává certifikát Let's Encrypt
   výzvou HTTP-01.
1. **Vercel** → projekt → Settings → **Domains** → **Add Existing** →
   `rozvrhy.baratslab.eu`. Prostředí Production a **žádné** „Redirect to“.
   Vercel ukáže záznam `CNAME`, jehož hodnota je jedinečná pro projekt
   (např. `d1d4fc829fe7bc7c.vercel-dns-017.com.`). Zkopíruj ji přesně,
   i s případnou tečkou na konci, ne hodnotu z jiného návodu. Když Vercel místo toho chce ověření záznamem `TXT` na
   `_vercel.baratslab.eu`, doménu už používá jiný účet nebo tým Vercelu
   (třeba kvůli `odjezdy`). Ten záznam pak přidej v kroku 2 také.
   *Ověření:* v Domains je `rozvrhy.baratslab.eu` (čeká na DNS) a
   `spsd-rozvrhy.vercel.app` beze změny.
2. **Cloudflare** → zóna `baratslab.eu` → DNS → Records. Existující záznam
   pro `rozvrhy` (25. 11. 2026 tam byl `A` přes proxy na hosting Hestia, který
   vrací 502) nejdřív **smaž**. Pak **Add record**:
   Type `CNAME`, Name `rozvrhy`, Target = hodnota z Vercelu, **Proxy status
   vypnutý (DNS only, šedý mráček)**, TTL Auto → Save. Záznam `AAAA`
   nepřidávej, Vercel IPv6 nepodporuje. Proč ne proxy, je pod tímto
   postupem.
   *Ověření:*
   ```bash
   dig +short CNAME $DOMENA @karsyn.ns.cloudflare.com   # hodnota z Vercelu
   dig +short $DOMENA          # adresy Vercelu, ne Cloudflare (104.x, 172.64–71.x, 188.114.x)
   curl -sS -D - -o /dev/null http://$DOMENA/.well-known/acme-challenge/test-token   # 404 a server: Vercel
   ```
   Ve Vercelu u domény **Valid Configuration** a vydaný certifikát (obvykle
   během minut).
3. **HTTPS a aplikace na nové adrese.**
   *Ověření:*
   ```bash
   openssl s_client -connect $DOMENA:443 -servername $DOMENA </dev/null 2>/dev/null \
     | openssl x509 -noout -subject -issuer          # CN = rozvrhy.baratslab.eu, vydavatel Let's Encrypt
   curl -sI https://$DOMENA/ | grep -iE '^(server|x-vercel-id|cf-ray)'   # server: Vercel, x-vercel-id, žádné cf-ray
   ```
   Pak kontrolní seznam 1.7 s `URL=https://$DOMENA`.
4. **Klíč Firebase (omezení na weby).** Google Cloud Console, projekt
   `barat-bakalari` → APIs & Services → **Credentials** → API keys → klíč,
   jehož hodnota je `apiKey` v `public/index.html` (obvykle „Browser key
   (auto created by Firebase)“) → Application restrictions: **Websites** →
   **Add** → `https://rozvrhy.baratslab.eu/*` → Done → **Save**. Stávající
   položky nemaž: stará doména musí fungovat dál a
   `tools/e2e-notifications.js` posílá ve výchozím stavu `Referer` staré
   domény (jiný nastavíš přes `E2E_REFERER`). Podle tohoto nástroje je klíč
   omezený na web aplikace. Bez nové položky by na nové doméně selhalo
   přihlášení Firebase, čtení rozvrhů z Firestore i registrace upozornění.
   *Ověření* (bez vedlejších účinků, s neplatným tokenem):
   ```bash
   KEY=$(grep -o 'apiKey: "[^"]*"' public/index.html | cut -d'"' -f2)
   curl -s -H "Referer: https://$DOMENA/" -H 'Content-Type: application/json' -d '{"idToken":"x"}' \
     "https://identitytoolkit.googleapis.com/v1/accounts:lookup?key=$KEY" | grep -o '"message": *"[^"]*"'
   ```
   `INVALID_ID_TOKEN` znamená, že klíč z nové domény projde.
   `Requests from referer … are blocked.` (`API_KEY_HTTP_REFERRER_BLOCKED`)
   znamená, že položka chybí nebo se ještě neprojevila (může to trvat
   několik minut). Pak otevři `https://$DOMENA` v anonymním okně: rozvrh se
   načte, v DevTools → Network nejsou 403 u `*.googleapis.com`, `/api/auth`
   vrátí 200 a Application → Local Storage má `userId` = `anon-…`.
   Volitelně Firebase Console → Authentication → Settings → **Authorized
   domains** → Add domain. Autorizované domény se týkají přihlašování
   přesměrováním nebo oknem (OAuth). Aplikace se přihlašuje vlastním
   tokenem, takže je nepotřebuje; přidání neuškodí.
5. **GitHub** → Settings → Secrets and variables → Actions → `VERCEL_URL` →
   Update → `https://rozvrhy.baratslab.eu` (bez lomítka na konci). Tentýž
   secret berou `check-status.yml`, `prefetch.yml`, `process-notifications.yml`,
   `cleanup.yml` a `lesson-reminders.yml`.
   *Ověření:* Actions → *Check API Status* → Run workflow: zelený běh a
   v logu `HTTP Status: 200` (adresa je v logu jako `***`, je to secret).
   Po dalším sběru je zelený i krok *Process notifications after prefetch*.
   Kdyby `VERCEL_URL` mířil na adresu, která přesměrovává, oba kroky skončí
   `curl: (47) Maximum (0) redirects followed`. Dřív takový běh prošel
   zeleně a nic neudělal. `lesson-reminders.yml` neselže nikdy, u něj
   zkontroluj v logu `HTTP 200`.
6. **cron-job.org:** úlohy Notifikace a Upomínky (1.5, kroky 3–4) → Edit →
   URL `https://rozvrhy.baratslab.eu/api/cron/process-notifications` a
   `https://rozvrhy.baratslab.eu/api/cron/lesson-reminders`. Hlavička
   `Authorization: Bearer <CRON_SECRET>` zůstává. Úloha Prefetch volá GitHub
   API a nemění se. Na přesměrování ze staré adresy nespoléhej: při
   přesměrování na jiný host se `Authorization` nepředá (curl ji zahodí;
   jak se chová cron-job.org, jsem neověřil).
   *Ověření:* historie obou úloh hlásí 200/202 s časy po změně.
7. **`CORS_ORIGINS`:** nic nenastavuj. Je-li na Vercelu nastavená, nech v ní
   jen cizí původy, které opravdu volají API z prohlížeče (dnes žádné).
   *Ověření:*
   ```bash
   curl -s -o /dev/null -D - -H 'Origin: https://evil.example' https://$DOMENA/api/status \
     | grep -i '^access-control-allow-origin' || echo 'OK: cizí původ bez povolení'
   ```
   Aplikace na nové doméně přitom funguje (krok 4).
8. **Uživatelé s odběrem iCal:** odebíraný kalendář má v adrese doménu, ze
   které ho uživatel přidal (`webcal://spsd-rozvrhy.vercel.app/api/ical/…`).
   Dokud stará adresa běží (varianta A), funguje dál beze změny. Nové odběry
   dostanou novou adresu. Kalendářové aplikace ale berou dvě adresy jako dva
   kalendáře: kdo kalendář přidá znovu z nové domény, má starý odebrat, jinak
   uvidí hodiny dvakrát. Adresu existujícího odběru většina aplikací upravit
   nedovolí. Proto `/api/ical/*` na staré doméně nikdy nepřesměrovávej (3.2,
   varianta C).
   *Ověření* (stejné události z obou domén; `DTSTAMP` se liší, `UID` ne):
   ```bash
   diff <(curl -s "https://$STARA/api/ical/Class/<id>.ics" | grep '^UID') \
        <(curl -s "https://$DOMENA/api/ical/Class/<id>.ics" | grep '^UID') && echo 'stejné UID'
   ```
9. **Google Search Console** není potřeba. Aplikace nemá `sitemap.xml`,
   `robots.txt`, `canonical` ani `og:url` a přes vyhledávač se nehledá.
10. **Až je nová adresa hlavní:** odkaz *Produkce* v `README.md`, `URL=` v
    1.7, `E2E_REFERER` pro `npm run test:e2e-notifications`, QR kódy a
    plakáty. `/admin` chce na nové doméně heslo znovu, protože je v
    `sessionStorage` původu.

**Návrat:** smazat záznam `CNAME` v Cloudflare a doménu ve Vercelu, vrátit
`VERCEL_URL` a adresy úloh na `https://$STARA`. Stará adresa mezitím
nepřestala fungovat.

#### Proč „DNS only“, a ne proxy Cloudflare

`odjezdy.baratslab.eu` jde přes proxy Cloudflare (`server: cloudflare`, IP
`188.114.96.9` a `.97.9`). Pro tuto aplikaci proxy nedoporučuji:

- Vercel proxy před sebou nedoporučuje. Jeho firewall a ochrana proti DDoS
  ztratí přehled o provozu a funkce může dostat adresu proxy místo adresy
  návštěvníka. Zachování adresy slibuje jen „Verified Proxy Advanced“ na
  plánu Enterprise. Aplikace přitom z adresy klienta počítá limity: 5
  chybných hesel do administrace a 60 nových uživatelů za 10 minut
  (`NEW_USERS_PER_IP_LIMIT`). Za proxy by se mohli sčítat všichni uživatelé
  jednoho uzlu Cloudflare, nebo by někdo cizí zablokoval administraci. Co
  přesně funkce za Cloudflare na plánu Hobby v `x-real-ip` dostane,
  dokumentace neuvádí (neověřeno).
- Dvojí mezipaměť: nasazení na Vercelu mezipaměť Cloudflare neobnoví. Hrozí
  zastaralé `index.html` nebo service worker proti novým bundlům.
- Úpravy stránky na Cloudflare (Rocket Loader) přepisují načítání skriptů.
  Podle Cloudflare je pak potřeba upravit CSP, což by rozbilo hashe inline
  skriptů a otisky SRI (1.6).
- Vercel vydává a obnovuje certifikát výzvou na
  `http://…/.well-known/acme-challenge/*`. Ta musí projít na port 80 bez
  přesměrování, mezipaměti a výzev proti botům.
- Proxy nic nepřidá: Vercel sám je CDN s TLS a ochranou proti DDoS.

Kdyby proxy přesto byla potřeba:

- SSL/TLS → Overview → **Full (strict)**. Ne Flexible: Cloudflare by k
  Vercelu šel přes HTTP, Vercel přesměruje na HTTPS a vznikne smyčka
  `ERR_TOO_MANY_REDIRECTS`. Full bez „strict“ certifikát neověřuje.
- `http://$DOMENA/.well-known/acme-challenge/*` bez přesměrování na HTTPS a
  bez WAF a výzev proti botům; `https://$DOMENA/.well-known/vercel/*` nikdy
  necachovat.
- Necachovat HTML ani `firebase-messaging-sw.js` a vypnout Rocket Loader.
- Ověřit limity podle IP: počítat s 429, když se přihlásí celá třída
  najednou.

Zdroje (ověřeno 19. 11. 2026):
[Vercel: Adding & Configuring a Custom Domain](https://vercel.com/docs/domains/working-with-domains/add-a-domain),
[Vercel: Troubleshooting domains](https://vercel.com/docs/domains/troubleshooting) (CAA, HTTP-01, `dig`, „for Cloudflare, use DNS only“),
[Vercel: Using Cloudflare and other reverse proxies](https://vercel.com/kb/guide/can-i-use-a-proxy-on-top-of-my-vercel-deployment),
[Vercel: Reverse Proxy Servers and Vercel](https://vercel.com/docs/security/reverse-proxy) (Full (strict), smyčka u Flexible, `/.well-known`),
[Vercel: Request headers](https://vercel.com/docs/headers/request-headers) (`host`, `x-forwarded-host`, `x-forwarded-for`),
[Vercel: Deploying & Redirecting Domains](https://vercel.com/docs/domains/working-with-domains/deploying-and-redirecting),
[Vercel: vercel.json – redirects, `has`](https://vercel.com/docs/project-configuration/vercel-json),
[Cloudflare: Proxy status](https://developers.cloudflare.com/dns/proxy-status/),
[Cloudflare: Create DNS records](https://developers.cloudflare.com/dns/manage-dns-records/how-to/create-dns-records/),
[Cloudflare: Full (strict)](https://developers.cloudflare.com/ssl/origin-configuration/ssl-modes/full-strict/),
[Cloudflare: Rocket Loader](https://developers.cloudflare.com/speed/optimization/content/rocket-loader/),
[Google Cloud: API keys – website restrictions](https://docs.cloud.google.com/docs/authentication/api-keys).

### 3.2 Přechod uživatelů na nový původ

Prohlížeč drží všechno po **původech** (schéma + host + port). Pro něj je
`https://rozvrhy.baratslab.eu` jiná aplikace než `https://spsd-rozvrhy.vercel.app`:

| Co | Kde to je | Na novém původu |
|---|---|---|
| `localStorage`: `userId`, motiv, rozvržení, vybraný rozvrh, skryté učebny, poslední rozvrhy, mezipaměť dat | prohlížeč, po původech | prázdné |
| relace Firebase (IndexedDB `firebaseLocalStorageDb`), jediný důkaz, že `userId` patří tomuto prohlížeči | prohlížeč, po původech | žádná; `/api/auth` bez důkazu vydá nové prázdné `anon-…` (záměrně, 1.3) |
| oblíbené, sledované rozvrhy, typy upozornění | Firestore `users/{userId}` | nedosažitelné (nové ID) |
| service worker a mezipaměť `bakalari-shell-…` | prohlížeč, po původech | instaluje se znovu |
| povolení upozornění, odběr push, token FCM | prohlížeč po původech, `users/{userId}.tokens` (jeden token na uživatele) | nové povolení a nový token; **starý token dostává upozornění dál**, push nepotřebuje otevřenou stránku |
| nainstalovaná PWA | identita = původ + `id` z manifestu | jiná aplikace; stará ikona otevírá starou adresu |
| odběr iCal | adresa v kalendáři | beze změny, pořád stará adresa |
| heslo `/admin` | `sessionStorage` | přihlásit znovu |

Na iPhonu má navíc aplikace přidaná na plochu vlastní úložiště, oddělené od
Safari i na stejném původu (ověřit na zařízení).

Přesměrování starého původu proto uživatele „odpojí“: na nové adrese je to
nová identita bez nastavení, zatímco jeho starý token dál dostává upozornění
k nastavení, které už nevidí ani nevypne. Když na nové adrese upozornění
zapne, chodí mu dvakrát.

**Varianta A: obě domény souběžně, nová jen pro nové uživatele.** Obě adresy
jsou ve Vercelu přiřazené k produkci (3.1, krok 1 bez přesměrování). Všechny
nové odkazy, QR kódy a README vedou na novou doménu, kdo má starou, používá
ji dál.

- Práce: jen 3.1, žádný kód. Návrat: kdykoli (smazat doménu).
- Rizika: dvě adresy dlouhodobě; kdo otevře obě a na obou zapne upozornění,
  má dvě identity a upozornění dvakrát (nic je nespáruje); stará adresa
  závisí na názvu projektu na Vercelu (přejmenování projektu ji změní).
  Upozornění, odběry iCal, nainstalované PWA i otevřené karty fungují dál.

**Varianta B: jednorázový bezpečný převod.** Starý původ si s ID tokenem
vyžádá krátkodobý jednorázový kód, nový původ ho vymění za přihlášení k
téže identitě, stará zařízení se odhlásí z odběru. Uživatel si nastavení i
upozornění odnese. Návrh je ve 3.3 (neimplementováno).

- Práce: dva endpointy, klientská část na obou původech, testy a zkouška na
  telefonech (Android, iPhone se zvláštním úložištěm aplikace na ploše).
- Rizika: kód je na pár desítek sekund plnohodnotné přihlášení (únik,
  podvržený kód), viz 3.3; na iPhonu automatický převod do aplikace na
  ploše nedojde, je potřeba opsat kód.

**Varianta C: tvrdé přesměrování.** Vercel → Domains → `spsd-rozvrhy.vercel.app`
→ Edit → Redirect to `rozvrhy.baratslab.eu` (přesměruje všechny cesty; zda
Vercel tuto volbu nabízí i u domény `*.vercel.app`, jsem neověřil, jinak
redirect ve `vercel.json`).

- Každý stávající uživatel je na nové adrese nový a prázdný (oblíbené,
  sledované rozvrhy a nastavení zůstanou ve Firestore pod ID, ke kterému se
  už nikdo nepřihlásí).
- Starý service worker a odběr push běží dál: upozornění chodí podle starého
  nastavení, klepnutí otevře starou adresu a přesměruje na novou jako
  cizího. Vypnout je jde jen v nastavení prohlížeče (oprávnění staré
  domény). Zapnutím na nové adrese chodí dvakrát.
- Otevřené karty: volání `/api/*` dostanou 308 na jiný původ, prohlížeč při
  tom podle specifikace Fetch zahodí `Authorization` a požadavek je navíc
  cross-origin, takže 401 nebo chyba CORS.
- Nainstalovaná PWA otevře starou adresu a přesměrování ji vyvede mimo svůj
  rozsah (otevře se v prohlížeči); nainstalovat znovu.
- Odběry iCal dostanou 308. Zda je kalendářová aplikace následuje, závisí na
  aplikaci (neověřeno). Hrozí, že se kalendář tiše přestane aktualizovat.
- Úlohy se starou adresou selžou (od této opravy viditelně, 3.1, krok 5).
- Mírnější podoba: přesměrovat jen navigace, ne `/api/*` (redirect ve
  `vercel.json` s podmínkou `has` na `host`; to dá adresu do
  `vercel.json` a `test/domain.test.js` to záměrně odhalí). Identity ale
  osiří stejně.

**Co je připravené (prosinec 2026):** stará adresa se stane průchodem na
nový server (4.13, krok 4), takže stávající uživatelé fungují dál jako ve
variantě A, a aplikace je na ní sama vede na novou adresu a přenese jim
nastavení (3.4). Úvaha níže zůstává jako podklad rozhodnutí.

**Doporučení: A.** Nic nemění pro stávající uživatele (upozornění, iCal,
PWA, otevřené karty), nepotřebuje kód a jde kdykoli vrátit. B má smysl, až
by se stará adresa měla opravdu zrušit, jako samostatná změna s vlastními
testy a zkouškou na telefonech. C jen po B, až většina uživatelů přejde, a
i pak bez `/api/*`. Rozhoduje student.

### 3.3 Návrh varianty B (jednorázový převod, neimplementováno)

Převádí se identita, ne data: oblíbené a nastavení upozornění jsou ve
Firestore pod uid a s identitou přejdou samy; `settings` nese jen místní
nastavení z `localStorage`. Cílová adresa je jen v proměnné prostředí
`TRANSFER_TARGET_ORIGIN` (např. `https://rozvrhy.baratslab.eu`). Bez ní je
převod vypnutý (404). Klient ji dostane od serveru a nikdy ji nebere z adresy
stránky, takže nevznikne otevřené přesměrování.

**Tok (prohlížečová karta, Android):**

1. Nový původ si vyrobí náhodný `state` (32 bajtů, `sessionStorage`) a pošle
   uživatele na `https://<starý>/#prevod-start=<state>`. Když uživatel přijde
   na starou adresu sám (záložka, stará PWA), stará stránka ho po klepnutí
   na „Přejít na novou adresu“ nejdřív pošle na nový původ pro `state`.
2. Stará stránka (vlastní `userId` i relaci) zavolá
   `POST /api/transfer` s `Authorization: Bearer <ID token>` a tělem
   `{ userId, stateHash, settings }`.
3. Stará stránka si uloží `localStorage.movedTo = <cíl>` a přejde na
   `https://<nový>/#prevod=<kód>`. Kód je ve fragmentu: neposílá se na
   server, není v logu Vercelu ani v `Referer`. Nic dalšího nemaže: když
   výměna neproběhne (kód vyprší, karta se zavře), stará relace platí dál a
   převod jde zopakovat. Stará zařízení odpojí server při výměně (krok 5).
4. Nový původ hned `history.replaceState` (kód zmizí z adresního řádku i ze
   záznamu historie) a zavolá `POST /api/transfer/redeem { code, state }`.
5. Server kód spotřebuje, vyprázdní `tokens` starých zařízení, zneplatní
   staré relace (pořadí v odstavci „TTL a vazba“) a vrátí vlastní token pro
   tutéž identitu a nastavení. Nový původ se přihlásí
   (`signInWithCustomToken`), uloží `userId` a nastavení. Má-li uživatel
   `notificationsEnabled`, nabídne „Zapnout upozornění na této adrese“
   (povolení je po původech a iPhone ho chce z klepnutí).
6. Další otevření staré adresy (i staré PWA) uvidí `movedTo`. Když stará
   relace už neplatí (výměna proběhla), smaže `userId`, odhlásí se z FCM
   (`deleteToken`) i z Firebase a přejde na novou adresu. Když platí,
   nabídne převod znovu.

**Tok s opsaným kódem (iPhone, jiné zařízení):** stará aplikace ukáže kód
o 10 znacích (Crockford base32, 50 bitů, platnost 5 min), nová ho přijme v
poli „Mám kód z původní adresy“. Je to totéž `redeem`, jen bez `state`.

**Endpointy:**

| Endpoint | Ochrana | Odpověď |
|---|---|---|
| `POST /api/transfer` `{ userId, stateHash?, settings }` | `requireUser` (uid tokenu = `userId`), `limitWrites`; nejvýš 3 nevyužité kódy na uid | 200 `{ code, expiresIn, target }`; 401/403/429; 404 bez `TRANSFER_TARGET_ORIGIN` |
| `POST /api/transfer/redeem` `{ code, state? }` | `Origin` = `TRANSFER_TARGET_ORIGIN`; limit pokusů na IP (celá škola je za jednou IP: kolem 100 za 10 min, proto dlouhé kódy) | 200 `{ token, userId, settings }`; jakákoli chyba jednotně 400 „Kód převodu je neplatný nebo vypršel.“ (bez rozlišení, co nesedí); 429 |

Firestore `transfers/{sha256(kód)}`: `{ uid, stateHash, settings, createdAt,
expiresAt, usedAt }`. Uložený je jen otisk kódu, ne kód. Klientům kolekci
zakazuje už pravidlo „vše ostatní“ ve `firestore.rules`. Prošlé záznamy maže
`scripts/cleanup.js` (nebo zásada TTL na `expiresAt`). `settings` jen
z výčtu klíčů (`theme`, `layoutMode`, `layoutPreferences`, `transparency`,
`background`, `selectedType`, `selectedValue`, `hiddenRooms`, `recentTimetables`),
s ověřenými hodnotami a nejvýš 4 kB.

**TTL a vazba:** kód ve fragmentu platí 120 s (přechod trvá sekundy, rezerva
pro pomalý telefon), opsaný 5 min. Kód je vázaný na uid z ověřeného ID tokenu
(ne z těla), na `state` nového původu (otisk), na cílový původ (`Origin`) a
je jednorázový: `redeem` v jedné transakci ověří platnost, zapíše `usedAt`,
v `users/{uid}` vyprázdní `tokens` (stará zařízení přestanou dostávat
upozornění hned, i když je uživatel na nové adrese nezapne) a teprve potom
zavolá `revokeRefreshTokens(uid)` a vydá nový vlastní token (selže-li
revokace, 500 a převod od začátku; stará relace pak pořád platí). Pořadí je
podstatné: revokace zneplatní všechny dřívější relace té identity, i tu,
kterou by si útočník s podvrženým kódem nechal, a nová relace vznikne až po
ní. `/api/auth` pak musí ověřovat s `checkRevoked`, jinak by si stará relace
s ještě platným ID tokenem (do 1 h) vyžádala nový vlastní token. Ostatní API
revokaci nekontrolují, starý ID token tam platí nejvýš hodinu. Vlastní token
platí 1 h. Nový původ ho drží v `sessionStorage` pro opakování, kdyby
přihlášení selhalo (například chybí omezení klíče z 3.1, krok 4; to musí být
hotové dřív, než se převod zapne).

**Bezpečnostní rizika:**

- *Únik kódu* (historie prohlížeče, synchronizované karty, snímek obrazovky,
  rozšíření): jednorázový, krátký TTL, otisk v databázi,
  `replaceState` hned po načtení, fragment místo query.
- *Podvržený kód (login CSRF, fixace relace):* útočník pošle oběti odkaz se
  svým kódem a oběť pak nastavuje upozornění pod jeho identitou. Brání tomu
  vazba na `state` z `sessionStorage` nového původu (kód z cizího prohlížeče
  nesedí) a revokace relací útočníka při výměně. U opsaného kódu zbývá jen
  sociální inženýrství.
- *Hádání kódu:* 256 bitů ve fragmentu, 50 bitů u opsaného. Platnost 5 min a
  limit pokusů na IP dělají hádání bezcenným i při volném limitu kvůli
  sdílené školní IP.
- *Souběh a opakování:* dvě současné výměny téhož kódu, uspěje jen jedna
  (transakce, `usedAt`).
- *Obsah `settings`:* jen povolené klíče a hodnoty; vykreslují se stávajícími
  cestami přes `esc()`.
- *Dostupnost:* když výměna proběhne a přihlášení na nové adrese selže,
  stará relace už je zneplatněná. Proto token v `sessionStorage` pro
  opakování a hotový krok 4 z 3.1 před zapnutím.

**Testy (před nasazením B):**

- Unit (`test/transfer.test.js`, falešný Firestore a Firebase jako
  `routes.test.js`):
  - `transfer`: bez tokenu 401, za cizí uid 403; kód má dost entropie a ve
    Firestore není (jen otisk); neznámé klíče `settings` se zahodí, nad 4 kB
    400; bez `TRANSFER_TARGET_ORIGIN` 404; čtvrtý nevyužitý kód 429.
  - `redeem`: platný kód vrátí token pro totéž uid a nastavení; druhé použití
    400; prošlý (posunutý čas) 400; špatný `state` nebo `Origin` 400 se
    stejným tělem jako neznámý kód; dvě současné výměny dají právě jednu
    200; `tokens` vyprázdněné; `revokeRefreshTokens` před `createCustomToken`.
  - `/api/auth`: s ID tokenem relace zneplatněné výměnou nevydá převedené
    uid; limit pokusů 429.
- Pravidla (emulátor): `transfers` klient nečte ani nezapíše.
- E2E: dva původy stejnou technikou jako `test/e2e/domain.spec.js` (např.
  `https://stara.test` a `https://nova.test`). Nový původ skončí se stejným
  `userId` a nastavením; `location.hash` je prázdný; starý původ má `movedTo`
  a nemá `userId`; prošlý nebo použitý kód ukáže chybu a ponechá vlastní
  identitu.
- Ručně na zařízení:
  - Android Chrome: karta i nainstalovaná PWA;
  - iPhone: Safari i aplikace na ploše (opsaný kód);
  - počítač: Chrome a Firefox;
  - upozornění po převodu chodí jednou, stará ikona přejde na novou adresu.

### 3.4 Oznámení o nové adrese (implementováno)

Aplikace na staré adrese sama řekne, že se přestěhovala, a provede uživatele
instalací z nové. Je to jen klientská část (`public/js/site-move.js` pravidla,
`public/js/site-move-view.js` panel, kus `public/firebase-messaging-sw.js`),
server se nemění, v Node ani v Rustu. Převádí se **nastavení, ne identita**:
na nové adrese vznikne nová identita (1.3) a oblíbené a sledované rozvrhy se
pod ni zapíšou běžným API. Převod identity (3.3) implementovaný není.

**Zapnutí.** Každá adresa podává soubor `/moved.json`:

| Kde | Obsah | Výsledek |
|---|---|---|
| tento repozitář (`public/moved.json`) | `{ "movedTo": null }` | nic se neukáže |
| větev `vercel-proxy` (`public/moved.json`) | `{ "movedTo": "https://rozvrhy.baratslab.eu" }` | adresa, kterou ta větev obsluhuje, je „stará“ |

Průchod (4.13, krok 4) předává na Hestii všechno kromě souborů, které má
nasazení samo, takže stará adresa vrátí svůj `moved.json` a nová ten
z repozitáře. Adresa tak není v kódu (`test/domain.test.js`) a oznámení se
ukáže právě tam, kde běží průchod: **až je Production Branch Vercelu
`vercel-proxy`**, ne dokud Vercel staví `main`. Platí jen čistý původ
`https://…` jiný než vlastní; cokoli jiného se bere jako „nestěhuje se“.
Vypnutí: `movedTo` zpět na `null` (nebo Production Branch zpět na `main`).

**Stará adresa.** Po spuštění aplikace:

1. Pod horní lištou zůstane proužek „Lepší Rozvrh má novou adresu.“ s
   tlačítkem *Přejít*.
2. Sám se otevře panel s novou adresou a tlačítky *Přejít na novou adresu*,
   *Zkopírovat adresu* a *Teď ne*. *Teď ne* (i křížek a Esc) dá panelu osm
   hodin pokoj, proužek zůstává. Panel se sám neotevře, když aplikaci otevřelo
   upozornění na změnu rozvrhu nebo je otevřený jiný panel, a nikdy v kiosku.
3. *Přejít na novou adresu* je odkaz `https://nová/#prenos=<data>`. Data jsou
   v části za `#`, kterou prohlížeč na server neposílá: motiv, rozvržení,
   vybraný rozvrh, „můj rozvrh“, skryté učebny, poslední rozvrhy, oblíbené a
   sledované rozvrhy s typy upozornění. Žádné `userId`, token ani heslo:
   kdo odkaz uvidí, dozví se nejvýš, jakou třídu si kdo vybral.
4. Před odchodem stará adresa vypne svá upozornění (odhlásí token), aby po
   zapnutí na nové nechodila dvakrát. Když se to nepovede (bez spojení),
   zkusí to při příštím spuštění staré adresy znovu. Výjimka je aplikace na
   ploše iPhonu: tam se nic nevypíná, protože nastavení se z ní přenést nedá
   (viz omezení) a uživatel by zůstal bez upozornění.
5. Kdo už přešel a starou adresu otevře znovu, uvidí „Tahle adresa je stará“
   s odkazem a radou smazat starou ikonu.

Bez spojení platí, co `moved.json` řekl při minulém spuštění.

**Upozornění.** Service worker staré adresy přidá k upozornění na změnu
rozvrhu nejvýš jednou týdně druhé: „Lepší Rozvrh má novou adresu“. Jen když
`/moved.json` adresu opravdu uvádí a aplikace není právě vidět (jinak stačí
proužek). Klepnutí otevře aplikaci rovnou s panelem (`/#presun`). Server kvůli
tomu nic neposílá a kdo upozornění zapnutá nemá, žádné nedostane. Selhání
(bez spojení, soubor chybí) upozornění na změnu nijak neovlivní.

**Nová adresa.** Kdo přijde odkazem:

1. Část za `#` zmizí z adresního řádku dřív, než se cokoli vykreslí.
2. Otevře se průvodce „Vítej na nové adrese“. **Z odkazu se samo neuloží
   nic**, ani v prohlížeči, který novou adresu vidí poprvé. Odkaz může
   poslat kdokoli, třeba s cizí třídou; proto průvodce nejdřív řekne, co
   odkaz nese („třída 1.A, vzhled, 2 oblíbené rozvrhy, upozornění pro
   1 rozvrh“), a uloží to až po klepnutí na *Převzít nastavení*. Aplikace se
   pak načte znovu se stejným rozvrhem a vzhledem a oblíbené a sledované
   rozvrhy zapíše na server pod novou identitou. Kdo tu už nastavení má,
   tomu průvodce řekne, že se přepíše; oblíbené se sloučí.
3. Dál průvodce ukazuje, co zbývá: nainstalovat (tlačítko, když prohlížeč
   instalaci nabízí; jinak postup pro iPhone, Android nebo počítač), zapnout
   upozornění (otevře panel Upozornění; sledované rozvrhy už v něm jsou,
   stačí jeden přepínač a povolení prohlížeče) a smazat starou ikonu. Hotové
   kroky se neukazují. Průvodce se vrací při dalším spuštění, dokud ho
   uživatel nezavře.

Všechno z odkazu se kontroluje stejnými pravidly jako na serveru
(`routes/validation.js`), při příchodu i znovu před uložením; neznámé klíče
a hodnoty se zahodí. Podvržený odkaz tak ani po potvrzení neuloží nic jiného
než platné nastavení, a bez potvrzení nic.

**Omezení.**

- **iPhone.** Aplikace na ploše má vlastní úložiště oddělené od Safari, i na
  stejné adrese. Odkaz ze staré aplikace na ploše proto nastavení nenese a
  nová aplikace na ploše začíná prázdná: třídu a upozornění si v ní uživatel
  vybere znovu. Průvodce to říká. Jak přesně iOS otevře odkaz z aplikace na
  ploše (Safari, nebo vložený prohlížeč bez „Přidat na plochu“), je potřeba
  **vyzkoušet na zařízení**; pro ten případ je v panelu *Zkopírovat adresu*.
- **Android.** Zda se odkaz z nainstalované aplikace otevře v Chromu, nebo
  ve vložené kartě, kde instalace nejde, je potřeba **vyzkoušet na
  zařízení**. Nastavení se přenese v obou případech (stejné úložiště).
- Upozornění se nepřenášejí: povolení prohlížeče a token patří původu (3.2).
  Uživatel je na nové adrese zapíná sám, jedním přepínačem.
- Odběr iCal zůstává na staré adrese a přes průchod funguje dál.
- Identita se nepřevádí: uživatel staré adresy zůstane v databázi i se svými
  oblíbenými, jen bez tokenu (tokeny viz 4.12, krok 4).

**Testy.** `test/client-site-move.test.js` (pravidla, kontrola dat z odkazu
proti `routes/validation.js`, service worker), `test/e2e/site-move.spec.js`
(dvě adresy `https://stara.test` a `https://nova.test`: panel, odkaz, přechod,
průvodce a převzetí nastavení, „Teď ne“, podvržený odkaz).

## 4. Hestia (uživatelský účet se SSH)

Aplikace běží od 25. 11. 2026 (8:39) na hostingu s HestiaCP (Alatyr) na
`https://rozvrhy.baratslab.eu`, bez Vercelu. Student má na serveru jen
uživatelský účet se SSH (bez rootu), DNS spravuje Cloudflare se zapnutou
proxy (oranžový mráček). Firebase zůstává (od 19. 12. 2026 jen přihlášení a
FCM, data jsou v SQLite, 4.13), Vercel na staré adrese je jen průchod (4.12). Kapitola popisuje skutečný stav a každý krok
tak, aby šel zopakovat. Kroky jsou označené **SSH**, nebo **FM**, pokud jdou
i ve Správci souborů (File Manager) Hestie. Git jde jen přes SSH.

**Stav serveru** (zjištěno přes SSH, jen čtení, 25. 11. 2026):

| Co | Stav |
|---|---|
| Systém | Ubuntu 24.04, pásmo Europe/Prague |
| Node | systémový 18 (nestačí); hosting má `/opt/nodejs/22/bin` (v22.23.x) a `/opt/nodejs/24/bin` (v24.22.1) |
| Aplikace | `~/web/rozvrhy.baratslab.eu/private/nodeapp/` z „Quick Install App → NodeJs“ v Hestii, teď git checkout `origin/dev` (`7caee4b`); zástupné soubory hostingu v `private/zastupna-aplikace-zaloha/` |
| Proces | pm2 proces `rozvrhy.baratslab.eu` podle `ecosystem.config.js` hostingu: `script: .hestia/start.sh`, `NODE_ENV=production`, `PORT=3002`, `HOST=127.0.0.1`, `PATH=/opt/nodejs/24/bin:…`, `watch: ['restart.txt']` |
| Spuštění | `.hestia/start.sh` hostingu: při prvním startu nebo když je `restart.txt` novější než `.hestia/deployed` spustí `npm ci --include=dev --no-audit --no-fund`, pak `npm run build` a `exec npm start`; při chybě vypíše „deploy FAILED“, po 30 s skončí a pm2 ho spustí znovu |
| Logy | `private/logs/nodejs-out.log` a `nodejs-error.log` (pm2), úlohy cronu `private/logs/cron-*.log` (4.8) |
| nginx | `proxy_pass http://127.0.0.1:3002`; `X-Real-IP $remote_addr`, `X-Forwarded-For $proxy_add_x_forwarded_for`, `X-Forwarded-Proto`, `X-Forwarded-Host`; **bez `real_ip` pro Cloudflare**, takže `$remote_addr` je adresa uzlu Cloudflare |
| Certifikát | Let's Encrypt v Hestii (`~/conf/web/rozvrhy.baratslab.eu/ssl/`) |
| Sousedé | na serveru běží další aplikace (mimo jiné `odjezdy`); port 3002 ani jméno procesu nesmí sdílet |

**Ověřeno lokálně** (25. 11. 2026, celý postup 4.2 a 4.4 proti kopii
repozitáře ve scratchpadu, se zablokovanou sítí a balíčky z mezipaměti npm;
pm2 lokálně není, start skript hostingu byl napodobený podle popisu výše):

- `npm ci --include=dev` nainstaluje 309 balíčků a nic nestahuje mimo
  registr npm. Playwright nemá instalační skript, prohlížeče stáhne jen
  `npx playwright install`, které se na serveru nespouští. Instalační skripty
  `esbuild`, `protobufjs` a `@firebase/util` se sítě nedotkly; `esbuild` by
  binárku stahoval jen tehdy, kdyby chyběl volitelný balíček
  `@esbuild/<platforma>`. `node_modules` má 193 MB (macOS arm64, na Linuxu
  x64 je binárka esbuild podobně velká). Na serveru je volných 48 GB.
- `npm run build` vyrobí bajtově stejné soubory, jaké jsou v commitu:
  `git status --porcelain` je po buildu prázdný, takže další `git pull`
  nenarazí na změněné soubory. Na Linuxu totéž hlídá `e2e.yml` (`npm run
  build` a `git diff --exit-code -- public vercel.json` na `ubuntu-latest`).
  Na serveru to ověř po každém nasazení posledním příkazem ze 4.4.
- `git pull --ff-only` + změna `restart.txt` nasadí novou verzi a strom
  zůstane čistý.

### 4.1 Node

**Doporučení: Node 22 z `/opt/nodejs/22` pro web i pro cron.** nvm ani
vlastní instalace nejsou potřeba.

- `package.json` má `"engines": { "node": "22.x" }`. Na Node 22 běží Vercel,
  e2e testy, sběr a test pravidel v CI. Unit testy běží v CI i na 24
  (`test.yml`), takže aplikace na 24 funguje, ale `npm ci` tam hlásí
  `EBADENGINE`.
- Web a úlohy cronu sdílejí `node_modules`, mají proto běžet na stejné verzi.
  Úlohy v `deploy/hestia/crontab.hestia` volají `/opt/nodejs/22/bin/node`.
  Test `test/hestia-deploy.test.js` hlídá, že to je verze z `engines`.
- Přesun na hosting nemá zároveň měnit běhové prostředí. Podpora Node 22
  ale končí 30. 4. 2027, tedy před obhajobou. Přechod na 24 proto udělej
  jako samostatnou změnu do té doby: `engines`, workflow, Vercel, `PATH`
  v `ecosystem.config.js` a `crontab.hestia`.

Dnes běží web na 24 z `PATH` hostingu. **SSH**, přepnutí na 22:

```bash
cd ~/web/rozvrhy.baratslab.eu/private/nodeapp
cp ecosystem.config.js ../ecosystem.config.js.zaloha
sed -i 's#/opt/nodejs/24/bin#/opt/nodejs/22/bin#g' ecosystem.config.js
grep -n 'nodejs' ecosystem.config.js       # jen /opt/nodejs/22/bin
pm2 delete rozvrhy.baratslab.eu && pm2 start ecosystem.config.js
pm2 save                                   # jen pokud hosting obnovuje procesy z ~/.pm2/dump.pm2
```

Proměnné z ecosystem souboru se použijí při `pm2 start`, proces spuštěný
dřív si drží staré (podle dokumentace pm2 ho smaž a spusť znovu).
`ecosystem.config.js` generuje hosting. Při přeinstalaci aplikace v Hestii se
vrátí `PATH` na 24, což nic nerozbije, jen se verze rozejdou s cronem.

*Ověření:*
```bash
for p in $(pgrep -u "$USER" -f 'node index.js'); do echo "$p $(readlink /proc/$p/cwd) $(readlink /proc/$p/exe)"; done
# …/private/nodeapp /opt/nodejs/22/bin/node   (procesy jiných aplikací mají jiné cwd)
pm2 ls                                      # rozvrhy.baratslab.eu online, bez stále rostoucího počtu restartů
```

### 4.2 Repozitář v `nodeapp`

Stav: hotovo 25. 11. 2026, `nodeapp` je git checkout `origin/dev`. Postup
pro zopakování (**SSH**). `git clone` nejde, protože adresář není prázdný a
soubory hostingu v něm musí zůstat:

```bash
cd ~/web/rozvrhy.baratslab.eu/private/nodeapp
Z=../zastupna-aplikace-zaloha
mkdir "$Z" && mv package.json package-lock.json server.js "$Z"/
[ -d node_modules ] && mv node_modules "$Z"/        # závislosti zástupné aplikace
git init -q
git remote add origin https://github.com/hatcyk/hezci_rozvrhy.git
git fetch origin main
git checkout -t origin/main
printf '%s\n' .hestia/ ecosystem.config.js restart.txt >> .git/info/exclude
git status --short                                    # prázdné
```

`.env` hostingu nechává stranou už `.gitignore` repozitáře.
`.hestia/`, `ecosystem.config.js` a `restart.txt` jsou v
`.git/info/exclude`, takže git o nich neví a `git pull` je nikdy nepřepíše.
Repozitář je veřejný a čte se přes HTTPS bez přihlášení. Na serveru proto
není žádný klíč ke GitHubu a odtud se nedá nic pushnout.

**Větev:** na serveru je dnes `dev`. Produkce má sledovat `main`, tak jako
dřív Vercel. Až student sloučí `dev → main`: `git fetch origin main &&
git checkout -t origin/main`, pak `date > restart.txt`.

*Ověření:* `git status --short` prázdné, `git branch -vv` ukazuje sledovanou
větev, `git log --oneline -1` je commit, který má běžet.

### 4.3 `.env` a klíč servisního účtu

1. **Klíč (FM nebo SSH).** Konzole Firebase → Project settings → Service
   accounts → *Generate new private key*. Vznikne **nový** klíč, ne kopie
   toho z Vercelu. Soubor nahraj jako
   `private/firebase-service-account.json` a nastav `chmod 600`. Leží mimo
   checkout, takže se nedostane do gitu, a mimo `public_html`, takže není
   dostupný z webu. Stažený soubor na svém počítači pak smaž. Stav
   25. 11.: hotovo.
   Starý klíč (secret `FIREBASE_SERVICE_ACCOUNT` na Vercelu a v GitHubu)
   zatím zůstává, Vercel ho potřebuje. Smaže se při vypnutí Vercelu (4.12):
   Google Cloud → IAM → Service accounts → Keys.
2. **`.env` (FM nebo SSH).** Do `.env`, který vytvořil hosting, **přidej**
   řádky z `deploy/hestia/env.example` a vyplň je. Řádky hostingu nech.
   `NODE_ENV`, `HOST` a `PORT` nastavuje `ecosystem.config.js` a dotenv
   nastavenou proměnnou nepřepíše. Pak `chmod 600 .env`.
   Stav 25. 11.: přidané `FIREBASE_SERVICE_ACCOUNT_PATH=../firebase-service-account.json`
   a dočasně `TRUST_PROXY=1`. Cesta je relativní k `nodeapp`, kde startuje
   pm2 i cron.
3. **`TRUST_PROXY=cloudflare`** (kritické, platí až s kódem z commitu
   `5965dd2`). Se starým kódem by hodnota `cloudflare` znamenala adresu
   spojení, tedy 127.0.0.1 pro všechny. Proto ji změň **v témže nasazení**
   jako `git pull` (4.4):

   ```bash
   sed -i 's/^TRUST_PROXY=.*/TRUST_PROXY=cloudflare/' .env
   grep -c '^TRUST_PROXY=cloudflare$' .env     # 1
   ```

*Ověření (SSH), bez vypsání tajemství:*
```bash
stat -c '%a %n' .env ../firebase-service-account.json    # 600 u obou
grep -oE '^[A-Z_]+=' .env | sort                          # jen názvy proměnných
curl -s -o /dev/null -w '%{http_code}\n' https://rozvrhy.baratslab.eu/firebase-service-account.json   # 404
/opt/nodejs/22/bin/node -e "require('dotenv').config({ quiet: true }); const { clientIp } = require('./routes/admin');
  console.log(process.env.TRUST_PROXY, clientIp({ headers: { 'x-real-ip': '162.158.10.1', 'cf-connecting-ip': '203.0.113.7' }, socket: { remoteAddress: '127.0.0.1' } }))"
# cloudflare 203.0.113.7 = návštěvník za uzlem Cloudflare (s TRUST_PROXY=1 by vyšlo 162.158.10.1)
```

Poslední příkaz spusť v `nodeapp`. Načte `.env` stejně jako aplikace a
vyzkouší nasazený kód na smyšlených adresách, nikam se nepřipojuje.

**Proč `cloudflare`, a ne `1`.** Limit nových uživatelů (60 za 10 minut)
i limit chybných hesel do `/admin` se počítají po adrese klienta. Cesta na
Hestii je Cloudflare → nginx → aplikace a nginx nemá `real_ip`, takže
`X-Real-IP` je adresa uzlu Cloudflare. Přes jeden uzel v Praze jdou stovky
návštěvníků. S `TRUST_PROXY=1` by se všichni počítali jako několik adres
Cloudflare: ráno by se část školy nepřihlásila k upozorněním (429) a kdokoli
by pěti špatnými hesly zamkl `/admin` všem. `TRUST_PROXY=cloudflare`
(`routes/admin.js`, `clientIp`) postupuje takto:

1. Uzel před nginx bere z `X-Real-IP`, ale jen když spojení přišlo z tohoto
   stroje (od nginx). Přímé spojení se posuzuje podle vlastní adresy.
2. Je-li ten uzel z rozsahů Cloudflare (`backend/cloudflare-ips.js`, podle
   cloudflare.com/ips k 25. 11. 2026), návštěvník je `CF-Connecting-IP`.
   Výjimka je požadavek z Workeru (hlavička `CF-Worker`), protože Worker
   jakéhokoli účtu může `CF-Connecting-IP` nastavit sám.
3. Jinak platí adresa uzlu.

Kdo obejde Cloudflare a jde přímo na IP serveru, si `CF-Connecting-IP` i
`X-Forwarded-For` podvrhne. Adresu, kterou vidí nginx, ale ne, takže se
počítá sám za sebe. Proto ne počet hopů (`TRUST_PROXY=2`, druhá položka
`X-Forwarded-For` zprava): při přímém přístupu by na důvěryhodném místě byla
podvržená hodnota. Když Cloudflare přidá nový rozsah, návštěvníci přes něj se
počítají jako jeho uzel (přísnější sdílený limit), nikdy jako adresa, kterou
si zvolili. Totéž nastavení funguje i s `real_ip` v nginx a s vypnutou
proxy, protože `X-Real-IP` pak není adresa Cloudflare a bere se, jak je.
Zbývající rizika jsou dvě. Jiný uživatel téhož hostingu se může připojit na
`127.0.0.1:3002` a `X-Real-IP` si poslat sám. A požadavek přímo na IP
serveru, který přijde z Cloudflare (Worker), se počítá jako uzel Cloudflare.
Obojí zavře jen Authenticated Origin Pulls (žádost ve 4.5). V Cloudflare
nech vypnuté *Pseudo IPv4* (Network) a Managed Transform *Remove visitor IP
headers*, jinak by `CF-Connecting-IP` nenesl skutečnou adresu.
Testy: `test/admin.test.js` (rozsahy, obejití, Worker, nesmyslné hlavičky)
a `test/routes.test.js` (dva návštěvníci za stejným uzlem mají každý svůj
limit, podvržená hlavička mimo Cloudflare nepomůže).

### 4.4 pm2 a nasazení nové verze

Proces spravuje pm2 podle `ecosystem.config.js` hostingu. Vlastní konfiguraci
pm2 ani jiný port nepřidávej. Port 3002 a jméno `rozvrhy.baratslab.eu`
patří jen této doméně.

**Nová verze (SSH):**
```bash
cd ~/web/rozvrhy.baratslab.eu/private/nodeapp
git status --short                  # prázdné; jinak nejdřív zjistit proč, nic nemazat
git pull --ff-only                  # nikdy reset ani force; selže = na serveru je cizí změna
date > restart.txt                  # JEDNA změna = jeden restart (pm2 hlídá tento soubor)
tail -f ../logs/nodejs-out.log      # npm ci → build → „🚀 Server started“ (1–2 min), pak Ctrl+C
curl -fsS http://127.0.0.1:3002/api/status | head -c 200; echo
git status --short                  # prázdné i po buildu (4. úvod)
```

Bez SSH jde jen restart: **FM** → `private/nodeapp/restart.txt` → upravit a
uložit. Logy jsou v `private/logs` a zobrazí se i ve **FM**.

- **Během `npm ci` nesahej na `restart.txt` ani na `pm2 restart`.** pm2 by
  start skript zabil uprostřed instalace, jako se to stalo 25. 11. Když se to
  stane, změň `restart.txt` ještě jednou a nech instalaci doběhnout. Start
  skript ji spustí znovu, protože `restart.txt` je novější než
  `.hestia/deployed` (ověř `ls -l --time-style=full-iso restart.txt .hestia/deployed`).
- Restart trvá 1–2 minuty (`npm ci` z registru npm a build). Mezitím nginx
  vrací 502 a Cloudflare ukáže svou chybovou stránku. Kdo aplikaci už má,
  dostane od service workeru uloženou verzi, protože ten při odpovědi 5xx
  podá uloženou kostru. Úloha cronu spuštěná během `npm ci` selže (chybí
  `node_modules`) a příště proběhne normálně. Nasazuj mimo výuku.
- **Místo `pm2 stop` + `pm2 restart` použij `pm2 delete` + `pm2 start
  ecosystem.config.js --only rozvrhy.baratslab.eu`.** `pm2 stop` vypne
  hlídání `restart.txt` a restart ho nezapne, takže další nasazení by změnilo
  soubory, ale server by běžel dál starý (stalo se 19. 12., 4.13).
- `git pull` mění soubory pod běžícím procesem. `index.html` a balíky
  s `?v=` se ale změní najednou, takže mezi pull a restartem běží staré API
  s novým klientem jen chvíli. Restartuj hned.
- Logy rostou, nejvíc `cron-reminders.log` (každou minutu několik řádků,
  řádově stovky kB za školní den, odhad). Občas je vyprázdni
  (`: > ../logs/cron-reminders.log`) nebo nainstaluj modul `pm2 install
  pm2-logrotate` pro logy pm2.

### 4.5 Proxy šablona v nginx

Šablonu pro tuto doménu nastavil hosting při instalaci aplikace NodeJs v
Hestii: `proxy_pass http://127.0.0.1:3002` s hlavičkami z tabulky výše.
Odjezdy mají vlastní port. Správce proto nemusí kopírovat šablonu a nic
dalšího se nastavovat nemusí.
Aplikace z hlaviček potřebuje `X-Real-IP $remote_addr` (IP klienta, 4.3) a
`X-Forwarded-Proto` (HSTS jen pro HTTPS, 4.6).

*Ověření (SSH):*
```bash
ss -ltnp | grep ':3002 '             # jen 127.0.0.1:3002, proces node tohoto uživatele
curl -sI http://127.0.0.1:3002/ | head -1       # HTTP/1.1 200 OK
curl -sI https://rozvrhy.baratslab.eu/ | grep -i '^strict-transport'   # je tu = X-Forwarded-Proto došel
```

Kdyby šablona někdy přišla o port nebo o tyto hlavičky (přeinstalace,
změna u hostingu), nebo kdyby bylo potřeba zpevnění, napiš správci:

> Dobrý den, na účtu <uživatel> běží na doméně rozvrhy.baratslab.eu aplikace
> NodeJs (pm2 proces „rozvrhy.baratslab.eu“, port 3002, za proxy Cloudflare).
> Prosím o:
> 1. potvrzení, že port 3002 je vyhrazený jen pro tuto doménu, a informaci,
>    jak se procesy pm2 tohoto účtu spustí po restartu serveru (cron
>    v panelu `@reboot` nepřijme);
> 2. aby proxy šablona domény dál posílala `proxy_set_header X-Real-IP
>    $remote_addr;` a `proxy_set_header X-Forwarded-Proto $scheme;` a
>    ponechala `include` souborů `nginx.conf_*` / `nginx.ssl.conf_*` kvůli
>    obnově certifikátu Let's Encrypt;
> 3. volitelně Authenticated Origin Pulls pro tuto doménu
>    (`ssl_client_certificate` s CA Cloudflare pro origin pull a
>    `ssl_verify_client on;` v bloku 443), aby se na doménu přes HTTPS dalo
>    připojit jen z Cloudflare.
>
> Děkuji.

### 4.6 SSL a Cloudflare

**Certifikát.** Certifikát Let's Encrypt v Hestii už existuje. Hestia ho sama
obnovuje (systémový cron serveru), uživatel nic nespouští.

**Režim Cloudflare: SSL/TLS → Overview → Full (strict).** Cloudflare pak
ověřuje certifikát serveru: musí být platný, od veřejné CA a pro tento
hostname, jinak vrací 526. Flexible nepoužívat: Cloudflare by se k serveru
připojoval přes HTTP. Nastavení platí pro celou zónu `baratslab.eu`,
tedy i pro `odjezdy`. Než ho změníš, ověř stejným příkazem níže, že i
`odjezdy` má na serveru platný certifikát. Jinak zúž nastavení jen na
`rozvrhy` pravidlem Rules → Configuration Rules (hostname equals
`rozvrhy.baratslab.eu` → SSL: Full (strict)).

*Ověření:*
```bash
curl -sS -o /dev/null -w '%{http_code}\n' https://rozvrhy.baratslab.eu/    # 200 (525/526 = TLS mezi Cloudflare a serverem)
# certifikát serveru přímo, mimo Cloudflare (IP serveru je v záznamu A v Cloudflare):
openssl s_client -connect <IP serveru>:443 -servername rozvrhy.baratslab.eu </dev/null 2>/dev/null \
  | openssl x509 -noout -subject -issuer -enddate     # CN rozvrhy.baratslab.eu, Let's Encrypt, notAfter v budoucnu
```

**Vydání a obnova certifikátu přes proxy.** Let's Encrypt ověřuje doménu
výzvou HTTP-01 na `http://rozvrhy.baratslab.eu/.well-known/acme-challenge/<token>`,
jen přes port 80. Přesměrování sleduje (nejvýš 10, jen http/https a porty
80/443) a u HTTPS certifikát nekontroluje. Cloudflare v režimu Full jde na
server stejným schématem jako návštěvník. Hestia odpovídá na tuto cestu sama
v nginx (`nginx.conf_letsencrypt` pro HTTP, odkaz `nginx.ssl.conf_letsencrypt`
pro HTTPS), dřív než požadavek předá aplikaci. Obnova přes proxy proto
projde, dokud je současný certifikát platný: i po přesměrování na HTTPS
Cloudflare certifikát serveru přijme. *Ověření, že výzva projde přes proxy:*
```bash
curl -sS -L -o /dev/null -w '%{http_code} %{url_effective}\n' http://rozvrhy.baratslab.eu/.well-known/acme-challenge/kontrola
curl -sS -L http://rozvrhy.baratslab.eu/.well-known/acme-challenge/kontrola | head -c 120; echo
```
- `200` s textem `kontrola.<otisk>`: odpovídá nginx Hestie, v pořádku.
- `404` s `Cannot GET /.well-known/…`: požadavek prošel až do aplikace a
  šabloně chybí `include` pro Let's Encrypt (bod 2 žádosti ve 4.5). Pokud
  soubor `nginx.conf_letsencrypt` po vydání certifikátu zmizel, je to jen
  znamení, že cesta vede na server. Obnova pak ukáže, jestli projde.
- `403`/`503` s hlavičkou `cf-mitigated: challenge`: výzvu zastavila
  ochrana Cloudflare proti botům. V Security → WAF přidej výjimku pro cestu
  `/.well-known/acme-challenge/`.
- `526` po přesměrování: certifikát serveru neplatí, typicky při úplně
  prvním vydání. Postupuj podle dokumentace Hestie: záznam `rozvrhy`
  přepni na DNS only (šedý mráček), počkej aspoň 5 minut, v Hestii vydej
  certifikát (Edit Web Domain → SSL → Let's Encrypt), vrať proxy a
  Full (strict).

**HTTPS a HSTS.** Přesměrování HTTP → HTTPS zapni u domény v Hestii (Edit Web
Domain → *Enable automatic HTTPS redirection*), ne zónovým *Always Use HTTPS*
v Cloudflare, které by se týkalo i odjezdů. Hlavičku
`Strict-Transport-Security: max-age=63072000` posílá od commitu `9c30380`
aplikace sama (v produkci, jen na HTTPS, stejně jako Vercel). Volbu HSTS
v Hestii ani v Cloudflare proto nezapínej.
*Ověření:* `curl -sI http://rozvrhy.baratslab.eu/ | grep -iE '^(HTTP|location)'`
vrátí 301 na `https://…` a `curl -sI https://rozvrhy.baratslab.eu/ | grep -i strict-transport`
vrátí `max-age=63072000`.

**Mezipaměť Cloudflare.** Měřeno 25. 11.: `/firebase-messaging-sw.js` přišel
s `cache-control: max-age=14400`, přestože ho aplikace posílá s `no-cache`
(ověřeno lokálně na `7caee4b`). Je to *Browser Cache TTL* Cloudflare,
výchozí 4 h. U souborů s příponou, kterou Cloudflare ukládá (`.js`, `.css`,
`.png`, `.ico`, `.svg` …), zvyšuje dobu platnosti v prohlížeči, když je
hodnota serveru kratší. HTML (`/`) a manifest nemění. Na samotný service
worker to vliv nemá: prohlížeč jeho skript při kontrole aktualizace bere
mimo HTTP mezipaměť (výchozí `updateViaCache: 'imports'`, aplikace ho
nemění). Ikony a `icons.svg` by ale po nasazení zůstaly až 4 h staré.
Nastav:

1. Caching → Configuration → **Browser Cache TTL: Respect Existing Headers**.
   Platí pro celou zónu. Odjezdům tím začnou platit jejich vlastní hlavičky,
   ukládání v prohlížeči se může jen zkrátit a nic se nerozbije. Jen pro
   `rozvrhy` jde totéž pravidlem v Caching → Cache Rules: hostname equals
   `rozvrhy.baratslab.eu` → *Eligible for cache*, Edge TTL *Use
   cache-control header if present, bypass cache if not*, Browser TTL
   *Respect origin*.
2. Caching → Cache Rules → pravidlo **Bypass cache** pro hostname
   `rozvrhy.baratslab.eu` a (URI Path equals `/firebase-messaging-sw.js`
   nebo starts with `/api/`). Bez pravidel je Cloudflare na hraně neukládá
   ani teď (`no-cache`, `max-age=0`, cesty `/api/` bez přípony). Pravidlo
   brání tomu, aby je pozdější pravidlo pro celou zónu začalo ukládat.
   `/api/status` drží 30 s sama aplikace (commit `246c868`, náhrada
   `s-maxage=30` z CDN Vercelu).
3. **Jednou vyčistit:** Caching → Configuration → Purge Cache → *Custom
   Purge* → *Hostname* `rozvrhy.baratslab.eu`. Jde to i na plánu Free a
   odjezdů se to netkne. Nasazení z 25. 11. posílalo `/js/app.js` bez
   otisku jako `immutable` na rok. Pozdější nasazení čištění nepotřebují:
   balíky mají v adrese nový otisk (`?v=`) a HTML ani service worker se na
   hraně neukládají.

*Ověření:*
```bash
curl -sI https://rozvrhy.baratslab.eu/firebase-messaging-sw.js | grep -iE '^(cache-control|cf-cache-status)'
# cache-control: no-cache; cf-cache-status: DYNAMIC nebo BYPASS (nikdy HIT; MISS by znamenal ukládání na hraně)
curl -sI https://rozvrhy.baratslab.eu/js/app.js | grep -iE '^(cache-control|cf-cache-status)'      # public, max-age=0, ne HIT
curl -sI https://rozvrhy.baratslab.eu/icons.svg | grep -i '^cache-control'                          # public, max-age=0 (ne 14400)
```

**Ostatní nastavení zóny**, která by aplikaci tiše změnila: *Rocket Loader*
vypnout (přepisuje načítání skriptů a rozbije SRI a CSP, 1.6), *Cloudflare
Web Analytics* bez automatického vložení skriptu (porušil by CSP), *Email
Address Obfuscation* nevadí (`index.html` žádnou adresu nemá). Pseudo IPv4 a
odstranění hlaviček IP viz 4.3.

### 4.7 Omezení klíče Firebase (krok pro studenta)

Webový klíč Firebase dnes tuto doménu blokuje (25. 11.: 403
`API_KEY_HTTP_REFERRER_BLOCKED`). Bez toho se na nové adrese nepřihlásí
Firebase, nenačtou rozvrhy z Firestore a nezaregistrují upozornění.
Google Cloud Console, projekt `barat-bakalari` → APIs & Services →
Credentials → klíč, jehož hodnota je `apiKey` v `public/index.html` →
Application restrictions: Websites → **Add** `https://rozvrhy.baratslab.eu/*`
→ Done → **Save**. Stávající položky nech, dokud běží Vercel (4.12).
*Ověření:* stejný `curl` jako ve 3.1, kroku 4, s `DOMENA=rozvrhy.baratslab.eu`.
`INVALID_ID_TOKEN` znamená, že klíč z domény projde (projevení trvá i několik
minut). Pak `https://rozvrhy.baratslab.eu` v anonymním okně: rozvrh se
načte, v DevTools → Network nejsou 403 u `*.googleapis.com`.

### 4.8 Cron

Úlohy přidej v panelu Hestie: **CRON → Add job**, pro každý řádek jedna
úloha. Minute / Hour / Day / Month / Day of week jsou prvních pět polí,
Command je zbytek řádku. **Ne `crontab -e`:** Hestia píše uživatelský crontab
ze svého seznamu úloh a řádky, které nezná, při další změně v panelu zahodí
(`sync_cron_jobs` ve zdrojích Hestie). Panel nepřijme ani řádky s
proměnnými (`CRON_TZ=`, `PATH=`) a `@reboot` (schéma pole smí obsahovat jen
`0-9 * / , -`). Každý příkaz proto nese plné cesty.

Řádky jsou v `deploy/hestia/crontab.hestia`. `UZIVATEL` nahraď uživatelem
hostingu. Na serveru je s domovskou složkou vypíše
`sed "s#/home/UZIVATEL#$HOME#" deploy/hestia/crontab.hestia | grep -v '^#'`:

```
*/15 6-17 * * 1-5 cd /home/UZIVATEL/web/rozvrhy.baratslab.eu/private/nodeapp && RUN_TRIGGER=cron /usr/bin/flock -n ../cron-prefetch.lock /opt/nodejs/22/bin/node scripts/run-prefetch.js >> ../logs/cron-prefetch.log 2>&1
7 0-5,18-23 * * 1-5 cd /home/UZIVATEL/web/rozvrhy.baratslab.eu/private/nodeapp && RUN_TRIGGER=cron /usr/bin/flock -n ../cron-prefetch.lock /opt/nodejs/22/bin/node scripts/run-prefetch.js >> ../logs/cron-prefetch.log 2>&1
7 * * * 0,6 cd /home/UZIVATEL/web/rozvrhy.baratslab.eu/private/nodeapp && RUN_TRIGGER=cron /usr/bin/flock -n ../cron-prefetch.lock /opt/nodejs/22/bin/node scripts/run-prefetch.js >> ../logs/cron-prefetch.log 2>&1
*/5 * * * * cd /home/UZIVATEL/web/rozvrhy.baratslab.eu/private/nodeapp && RUN_TRIGGER=cron /usr/bin/flock -n ../cron-notifications.lock /opt/nodejs/22/bin/node scripts/process-notifications.js >> ../logs/cron-notifications.log 2>&1
* 7-17 * * 1-5 cd /home/UZIVATEL/web/rozvrhy.baratslab.eu/private/nodeapp && RUN_TRIGGER=cron /usr/bin/flock -n ../cron-reminders.lock /opt/nodejs/22/bin/node scripts/send-lesson-reminders.js >> ../logs/cron-reminders.log 2>&1
17 2 * * * cd /home/UZIVATEL/web/rozvrhy.baratslab.eu/private/nodeapp && RUN_TRIGGER=cron /usr/bin/flock -n ../cron-cleanup.lock /opt/nodejs/22/bin/node scripts/cleanup.js >> ../logs/cron-cleanup.log 2>&1
```

| Úloha | Kdy | Proč |
|---|---|---|
| Sběr (`run-prefetch.js`) | každých 15 min Po–Pá 6:00–17:59, jinak v :07 každou hodinu | `/api/status` ve školní hodiny (6–18 h) hlásí data starší než 120 min jako zastaralá, jindy až po 12 h |
| Notifikace (`process-notifications.js`) | každých 5 min | odešle změny nalezené sběrem |
| Upomínky (`send-lesson-reminders.js`) | každou minutu Po–Pá 7–17 h | okna od 7:04 (0. hodina) do 17:39 (12. hodina) |
| Úklid (`cleanup.js`) | denně ve 2:17 | upomínky po 7 dnech, změny po 2, běhy po 30, audit po 90 |

- **Pásmo:** server běží v Europe/Prague (`timedatectl`), takže časy v řádcích
  jsou pražské i se střídáním letního času. `CRON_TZ` proto není potřeba a
  panel by ho stejně nepřijal. Aplikace si pražský čas počítá sama, na pásmu
  závisí jen to, kdy cron úlohu spustí.
- **`flock -n`:** když předchozí běh téže úlohy ještě drží zámek, další se
  přeskočí. Pomalí Bakaláři můžou sběr protáhnout přes 15 minut. Zámky jsou
  v `private/`, ne ve sdíleném `/tmp`.
- `RUN_TRIGGER=cron` označí běhy v `runs` a v `/admin`. `.env` načtou
  skripty samy (dotenv), protože startují v `nodeapp`.
- Pořadí: **nejdřív vypni úlohy na GitHubu a cron-job.org (4.9), pak přidej
  tyto.** Jinak poběží sběr dvakrát a upozornění přijdou dvakrát. Pro vestavěný
  plánovač platí jiné pořadí, viz 4.8a.
- Ruční sběr (**SSH**), například místo tlačítka „Spustit sběr“ v `/admin`,
  které spouští workflow na GitHubu: první řádek bez prvních pěti polí.

Test `test/hestia-deploy.test.js` hlídá, že řádky spouštějí existující
skripty z `scripts/` s Node z `engines`, že sedí rozpis hodin, že v nich
nejsou `%` ani zpětné apostrofy a že jsou stejné jako výpis výše. Jeden
řádek také spustí v `sh` proti dočasné kopii.

*Ověření:* `crontab -l` ukazuje šest úloh. Po čtvrthodině je v
`../logs/cron-prefetch.log` „✅ Login successful“ a v `/admin` běhy
s `trigger: cron`. `curl -s https://rozvrhy.baratslab.eu/api/status` má
čerstvé `lastSuccessAt`.

#### 4.8a Vestavěný plánovač (místo cronu)

Server umí sběr a notifikace spouštět sám, bez úloh v panelu Hestie. Zapíná se
proměnnou `RUN_SCHEDULER=1` v `.env`, a to jen mimo Vercel. Rozpis je stejný
jako v `deploy/hestia/crontab.hestia`: sběr (`scripts/run-prefetch.js`) každých
15 min Po–Pá 6:00–17:59, jinak v :07 každou hodinu. Po úspěšném sběru spustí
`scripts/process-notifications.js`, takže notifikace se zpracují po každém
sběru, ne každých 5 min. Sběr běží jako samostatný podproces, ne v procesu
webu, takže pomalý sběr neblokuje stránky.

Se zapnutým plánovačem běží i připomínky před hodinou
(`scripts/send-lesson-reminders.js`): každou minutu Po–Pá 7:00–17:59, vždy jen
jeden běh najednou, do logu se píše jen chyba nebo překročení času. Bez nich
připomínky závisely na vnějším cronu a server bez něj neposlal žádnou. Odeslání
si připomínka nejdřív zapíše do Firestore, takže souběžný vnější cron ji
neodešle podruhé. Vypnout jdou samostatně proměnnou `RUN_REMINDERS=0`.

Úklid (`cleanup.js`) zůstává, kde je (cron v panelu Hestie nebo GitHub, 4.8 a 4.9).

**Postup (pořadí je důležité):**

1. **Doplnit `.env`** v `private/nodeapp/.env` (šablona `deploy/hestia/env.example`,
   4.3). `BAKALARI_USERNAME` a `BAKALARI_PASSWORD` na serveru zatím nejsou, doplň
   je. `FIREBASE_SERVICE_ACCOUNT_PATH` už tam je. Přidej `RUN_SCHEDULER=1`.
   Pak `chmod 600 .env`.
2. **Restartovat web** v pm2 (4.4). Po restartu plánovač čeká na nejbližší slot:
   nejdéle 15 min, mimo školní dobu až hodinu.
3. **Zkontrolovat log** webu: `[plánovač] zapnut (RUN_SCHEDULER=1)`, pak
   `[plánovač] další běh v …`. Až proběhne první běh, v logu jsou řádky
   `[plánovač] spouštím sběr z Bakalářů`, `[plánovač] run-prefetch.js: …` a
   `[plánovač] run-prefetch.js skončil (kód 0)`. Pak `curl -s
   https://rozvrhy.baratslab.eu/api/status` ukazuje čerstvé `lastSuccessAt`
   a v `/admin` je běh s `trigger: cron`.
4. **Až je první běh ověřený**, vypnout dvojí sběr:
   - v `prefetch.yml` smazat jen blok `schedule` (cron). Nechat `workflow_dispatch`.
     **Netlačit „Disable workflow“**: to by vypnulo i ruční spuštění.
   - na cron-job.org vypnout úlohy *Prefetch* a *Notifikace*.
   - v panelu Hestie smazat tři řádky sběru (`*/15 6-17`, `7 0-5,18-23` a `7 * * * 0,6`)
     a řádek notifikací (`*/5`) i řádek upomínek (`* 7-17`). Úklid nechat.

Do kroku 4 sběr běží dvakrát (plánovač a GitHub). Neškodí, jen je to zbytečné.

### 4.9 GitHub Actions a cron-job.org

Na Hestii běží úlohy z cronu (4.8). Stejné úlohy na GitHubu by běžely
podruhé: dvojí sběr, každé upozornění dvakrát.

1. **Nejdřív sloučit opravu `keepalive.yml` (commit `731160c`) do `main`.**
   Plánované workflow běží z výchozí větve. Stará `keepalive.yml` každé
   pondělí ve 3:00 UTC zapínala všechny plánované workflow, tedy i ručně
   vypnuté. Nová zapíná jen `active` a `disabled_inactivity`.
2. GitHub → Actions → workflow → ⋯ → **Disable workflow** u
   `process-notifications.yml`, `lesson-reminders.yml` a `cleanup.yml`.
   `prefetch.yml` (*Prefetch Timetable Data*) tlačítkem nevypínej, viz 4.8a.
3. **Nechat `check-status.yml`** jako nezávislý dohled z jiné infrastruktury.
   Secret `VERCEL_URL` = `https://rozvrhy.baratslab.eu` (bez lomítka, přímo,
   ne adresa, která přesměrovává). Nechat i `keepalive.yml`, aby GitHub po
   60 dnech bez commitu nevypnul `check-status`.
4. **cron-job.org** (1.5): vypnout úlohy *Prefetch* (spouští `prefetch.yml`),
   *Notifikace* (pokud plánovač běží, 4.8a) a *Upomínky*. Ty volají `/api/cron/*` na Vercelu, který by
   upozornění posílal souběžně s Hestií.
5. V `.env` na Hestii nejsou `CRON_SECRET` ani `GITHUB_DISPATCH_TOKEN`
   (`deploy/hestia/env.example`). `/api/cron/*` tam proto vrací 503 a tlačítko
   „Spustit sběr“ v `/admin` hlásí chybějící nastavení. Ruční sběr jde přes
   SSH (4.8).

*Ověření:* v Actions mají čtyři workflow štítek *Disabled*. Ruční běh
*Check API Status* je zelený s `HTTP Status: 200`. Kdyby skončil 403 nebo 503
s `cf-mitigated`, zastavila běžce GitHubu ochrana Cloudflare proti botům.
Příští pondělí má log `keepalive` řádky `skipped prefetch.yml
(disabled_manually)`. V `runs` mají nové běhy jen `trigger: cron`, žádné
`schedule` ani `http`.

### 4.10 Ověřovací `curl`

```bash
URL=https://rozvrhy.baratslab.eu
curl -s $URL/api/status | head -c 300; echo                                   # isHealthy: true, čerstvé lastSuccessAt
curl -sI $URL/ | grep -iE '^(server|cf-ray|strict-transport-security|content-security-policy-report-only|x-frame-options|x-content-type-options|referrer-policy|permissions-policy)'
V=$(curl -s $URL/ | grep -o 'js/app.js?v=[a-f0-9]*' | cut -d= -f2)
curl -sI "$URL/js/app.js?v=$V" | grep -i '^cache-control'                     # public, max-age=31536000, immutable
curl -sI $URL/js/app.js | grep -i '^cache-control'                            # public, max-age=0 (bez otisku nic dlouhodobě)
curl -sI $URL/firebase-messaging-sw.js | grep -iE '^(cache-control|cf-cache-status)'   # no-cache, ne HIT (4.6)
curl -sI $URL/manifest.webmanifest | grep -i '^cache-control'                 # no-cache
curl -sI $URL/icon-g-192.png | grep -i '^cache-control'                         # public, max-age=3600, stale-while-revalidate=86400
curl -sI $URL/admin | grep -iE '^(content-security-policy|x-robots-tag|cache-control)'   # vynucená CSP, noindex, no-cache
curl -s -X POST -H 'Content-Type: application/json' -d '{}' $URL/api/auth | head -c 60; echo   # "token"…, userId anon-…
curl -s -o /dev/null -w '%{http_code}\n' $URL/api/favorites/anon-00000000-0000-4000-8000-000000000000   # 401
curl -s -o /dev/null -w '%{http_code}\n' $URL/api/cron/cleanup                # 503 (CRON_SECRET tu záměrně není)
curl -s -o /dev/null -w '%{http_code}\n' $URL/api/debug/status                # 404
curl -s -o /dev/null -w '%{http_code}\n' $URL/api/admin/health                # 401 (503 = chybí ADMIN_SECRET); 1 chybný pokus
curl -s -o /dev/null -w '%{http_code}\n' $URL/firebase-service-account.json   # 404
```

Hodnoty odpovídají `vercel.json`: Express pro vlastní server posílá stejné
hlavičky jako CDN Vercelu (`test/cache-headers.test.js`,
`test/security-headers.test.js`). V prohlížeči (po 4.7): rozvrh se načte,
v DevTools → Network není žádný požadavek na `/_vercel/*` (Vercel Analytics
se načítají jen tam, kde odpověď nese `x-vercel-id`, viz 1.6), v konzoli nejsou
chyby ani hlášení CSP, Application → Service Workers ukazuje
`firebase-messaging-sw.js` aktivní. Na testovacím telefonu zapnout
upozornění a ověřit doručení a upomínku. Dál platí kontrolní seznam 1.7 bez
bodů o Vercelu a cron-job.org.

### 4.11 Návrat

- **Chybná verze na Hestii:** `git log --oneline -5`, pak `git checkout
  <předchozí-sha>` (odpojená HEAD, žádný reset) a `date > restart.txt`. Po
  opravě `git checkout dev` (nebo `main`), `git pull --ff-only` a znovu
  `restart.txt`.
- **Zpět na Vercel, dokud běží:**
  1. V panelu Hestie úlohy cronu pozastavit (Suspend) a `pm2 stop
     rozvrhy.baratslab.eu`. Až ho budeš znovu spouštět, tak přes `pm2
     delete` a `pm2 start ecosystem.config.js --only …` (4.4), jinak
     přestane fungovat `restart.txt`.
  2. Teprve potom na GitHubu znovu povolit čtyři workflow a na cron-job.org
     úlohy. Obráceně by úlohy chvíli běžely dvakrát.
  3. `VERCEL_URL` vrátit na `https://spsd-rozvrhy.vercel.app`.
  4. Záznam `rozvrhy` v Cloudflare nech, jen nebude nic podávat (502), nebo
     postupuj podle kapitoly 3 (CNAME na Vercel).
  Kdo mezitím používal novou adresu, má na ní vlastní identitu a nastavení
  (3.2). Po návratu na starou adresu je tam nemá.
- `TRUST_PROXY=1` místo `cloudflare` návrat neumožňuje, jen vrátí sdílený limit.
  Při potížích s limity je bezpečnější dočasně zvýšit `NEW_USERS_PER_IP_LIMIT`.

### 4.12 Vypnutí Vercelu

Stará a nová adresa jsou pro prohlížeč dvě různé aplikace. Úložiště, relace
Firebase, service worker, odběr push a instalace PWA patří původu (3.2).
Vypnutí Vercelu proto uživatele staré adresy zasáhne stejně jako tvrdé
přesměrování (3.2, varianta C), a ještě víc. Stará ikona na ploše a odběry
iCal `webcal://spsd-rozvrhy.vercel.app/…` přestanou fungovat. Odběr push
starého původu ale dál dostává upozornění, protože tokeny jsou ve Firestore
a Hestia na ně posílá. Klepnutí pak otevře adresu, která už neexistuje.

Navržený postup:

1. **Oznámení (hned):** školní kanály, QR kódy, plakáty a odkaz *Produkce*
   v `README.md` vedou na `https://rozvrhy.baratslab.eu`. Text: „Aplikace se
   přestěhovala. Otevřete novou adresu, znovu si vyberte rozvrh, oblíbené a
   zapněte upozornění. Na staré adrese upozornění vypněte (Nastavení →
   Upozornění) a odeberte starý kalendář.“ Aplikace na staré adrese to
   říká sama, jakmile tam běží průchod: proužek, panel a jednou týdně
   upozornění, s odkazem, který přenese nastavení (3.4).
2. **Přechodné období (aspoň do konce pololetí, 31. 1. 2027):** obě adresy
   obsluhuje Hestia (stará přes průchod, 4.13 krok 4) a sdílejí jedno
   uložiště identity ve Firebase. Úlohy běží jen na Hestii (4.8a, 4.9).
   Klíč Firebase má obě domény (4.7). Sleduj
   v `/admin` přírůstek nových uživatelů. Upozornění pro starou adresu
   chodí a otevírají starou adresu, která ještě funguje.
3. **Vypnutí (po přechodném období; adresu v textu maturitní práce a v
   prezentaci k obhajobě předtím přepsat na novou):**
   1. Vercel → Settings → Environment Variables: smazat
      `FIREBASE_SERVICE_ACCOUNT`, `CRON_SECRET`, `ADMIN_SECRET` a
      `GITHUB_DISPATCH_TOKEN`; na GitHubu ten PAT zrušit (Settings →
      Developer settings → Fine-grained tokens).
   2. Vercel → Settings → General → **Delete Project**. Zmizí i stará
      nasazení náhledů s produkčním servisním účtem (N21).
   3. Google Cloud → IAM → Service accounts → Keys: **smazat starý klíč**.
      Na Hestii zůstane jen nový (4.3). Na GitHubu smazat secrets
      `FIREBASE_SERVICE_ACCOUNT`, `CRON_SECRET`, `BAKALARI_USERNAME` a
      `BAKALARI_PASSWORD`. Vypnuté workflow je nepotřebují a návrat (4.11)
      by je nastavil znovu, s novým klíčem. Zůstane `VERCEL_URL` pro
      `check-status`.
   4. Klíč Firebase: odebrat `https://spsd-rozvrhy.vercel.app/*` a adresy
      náhledů.
   5. cron-job.org: smazat vypnuté úlohy a PAT pro dispatch.
4. **Tokeny starých zařízení** zůstanou ve `users`. FCM je zneplatní až
   tehdy, když uživatel v prohlížeči odebere oprávnění nebo data webu.
   Smazat je jednorázově (např. dokumenty bez zápisu od začátku přechodu)
   může jen skript, který zatím není. Rozhoduje student.

Varianta B (jednorázový převod identity na nový původ, 3.3) by uživatelům
nastavení i upozornění přenesla. Musela by být hotová a vyzkoušená na
telefonech dřív, než se Vercel vypne, protože potřebuje oba původy zároveň.

### 4.13 Rust server se SQLite: přepnutí

Backend existuje i v Rustu (`server-rs/`). Chová se navenek stejně jako Node
server, ale data drží v jednom souboru SQLite na serveru místo Firestore.
Firebase zůstává jen pro přihlášení (vlastní tokeny) a doručování upozornění
(FCM). Smlouva o datech a převod jsou v `server-rs/STORAGE.md`.

**Stav 19. 12. 2026: přepnuto.** Hestia běží od 19. 12. 0:47 na Rust serveru
se SQLite (sestavení z `9a6cc6a`, od té doby se měnil jen frontend). Kroky
1–7 jsou hotové (cron v panelu 19. 12.), zbývají pravidla Firestore (8).

Přepnutí (`rust-switch.sh --confirm`, kód 0, web mimo provoz 19 s, 0:46:55–0:47:14):

| Co | Výsledek |
|---|---|
| export a import | 3 433 dokumentů (64 uživatelů, 441 rozvrhů, 135 změn, 2 730 záznamů běhů) |
| porovnání s Firestore čteným Rustem | všech 3 433 shodných |
| sběr z Bakalářů Rustem | `ok` za 13,1 s, 220 požadavků, 0 chyb |
| stránka, balík, data bez přihlášení | 200, 200, 401 |
| přihlášení nového návštěvníka | Google přijal token serveru, server přijal token Googlu |
| zvenku po přepnutí | obě adresy 200, `/api/cron/*` bez tajemství 503, soubory shodné s repozitářem |
| první samostatný běh plánovače (1:07) | sběr `ok` za 14 s, zpracování upozornění s kódem 0 |
| první záloha (`rust-backup.sh` ručně v 1:07) | 3 437 dokumentů, 376 kB |
| první nasazení po přepnutí (1:18, oprava vzhledu) | soubory se podávaly hned po `git merge`, ale změna `restart.txt` server nerestartovala |
| po opravě hlídání (1:26, viz níže) | změna `restart.txt` → nový server odpovídá za 6 s, plánovač znovu zapnutý |
| běh plánovače ve 2:07 (už po restartech) | sběr `ok` za 14 s, zpracování upozornění s kódem 0, v logu žádná chyba serveru |
| zkouška obnovy ze zálohy (14:32, na kopii, produkce nedotčena) | čerstvá záloha (3 463 dokumentů, 376 kB, 0,12 s) → rozbalení (0,02 s, 3,9 MB) → `PRAGMA integrity_check` ok → všech 10 kolekcí shodných s běžící databází dokument po dokumentu → Rust server nad obnoveným souborem na jiném portu s vypnutým plánovačem odpověděl za 0,26 s, `/api/status` zdravý, `rust-smoke.sh` prošel. Obnova na ostro vyzkoušena není (viz „Obnova ze zálohy“) |
| paměť procesu Rust serveru (RSS) | 19–22 MB po startu, 78–80 MB po prvním sběru. Bez zásahu rostla na 171 MB po 10 sběrech a 183 MB po 11. Není to únik: 120 celých cyklů zopakovaných lokálně drží živou haldu rovnou. Paměť ležela ve čtyřech oblastech po 26–40 MB, protože alokátor glibc dává každému vláknu vlastní arénu a uvolněnou paměť systému nevrací. Od 19. 12. 12:08 startovací skript nastavuje `MALLOC_ARENA_MAX=1` (`e5533a8`). Po opravě je paměť po čtyřech sběrech 65–68 MB (66,8 → 65,3 → 66,3 → 68,0 MB), vše v jednom bloku haldy, a 31. 12. po zhruba 50 sběrech od posledního startu 64,5 MB: neroste |
| provoz 19.–31. 12. (čteno z logu a ze serveru 31. 12.) | 579 sběrů a 579 běhů upozornění, žádný neselhal, žádný řádek ERROR; v pracovní dny 60 sběrů denně, jinak 24. Cron z panelu: záloha každou noc ve 3:20 (12 za sebou, poslední 792 kB), úklid každou noc ve 2:17. Hosting 25. 12. v 6:37 a 30. 12. v 6:28 restartoval pm2 se všemi aplikacemi: server naběhl sám, s hlídáním `restart.txt` i s jednou arénou, žádný sběr nevypadl. Od přepnutí nepřišlo žádné volání úloh z cron-job.org |
| nasazení opravy stráže proti prázdným stránkám (31. 12. 18:40, sestavení `306c4b9`) | sestavení z GitHubu → `rust-install.sh` (kontrolní součet, zkouška spuštění, odkaz `current`) → `date > restart.txt`: nový proces za 6 s, binárka z nového sestavení, jedna aréna zůstala nastavená, `rust-smoke.sh` prošel, obě adresy 200, podávané soubory shodné s repozitářem. Restart mezi dvěma sběry (18:07 a 19:07), žádný běh nepřerušil. Předchozí sestavení z 18. 12. zůstalo pro návrat (`ln -sfn releases/… current` a restart) |

**Co přepnutí rozbilo a jak je to opravené.** `rust-switch.sh` tehdy server
zastavil přes `pm2 stop` a spustil přes `pm2 restart`. `pm2 stop` ale vypne
hlídání souborů (`watch: ['restart.txt']` z konfigurace hostingu) a žádný
restart ho nezapne, ani `pm2 restart ecosystem.config.js --only …`: ten
hodnotu do výpisu vrátí, ale soubor dál nikdo nehlídá. Hlídá jen proces,
který pm2 z konfigurace nově vytvoří. Projevilo se to až při prvním
nasazení: `restart.txt` se změnil a běžel dál starý proces. Oprava na
serveru 19. 12. v 1:26 (web mimo provoz třikrát po 4–6 s):

```bash
pm2 delete rozvrhy.baratslab.eu
pm2 start ecosystem.config.js --only rozvrhy.baratslab.eu   # v private/nodeapp
```

`rust-switch.sh` i `rust-back.sh` to od té doby dělají samy (`start_process`
v `rust-lib.sh`) a test s náhradou pm2, která se chová stejně, to hlídá.
Ostatních procesů pm2 na účtu se to netýká, `--only` bere jen tento.

Workflow `prefetch.yml`, `process-notifications.yml` a `cleanup.yml` jsou na
GitHubu vypnuté od 19. 12. 0:46 (krok 5). Poslední dvě od zavedení průchodu
stejně jen volaly `/api/cron/*` na Hestii a dostávaly 503.

Zkouška nanečisto den předtím (18. 12. v 11:31, 21 s, kód 0):

| Co | Výsledek |
|---|---|
| export a import | 2 970 dokumentů (64 uživatelů, 441 rozvrhů, 2 273 záznamů běhů) |
| porovnání s Firestore čteným Rustem | všech 2 970 shodných |
| sběr z Bakalářů Rustem | `ok` za 13,4 s, 220 požadavků, 0 chyb |
| rozvrhy proti těm, které uložil Node | všech 441 shodných, liší se jen čas v `definitions/current` |
| přihlášení nového návštěvníka (port 3902) | Google přijal token serveru, server přijal token Googlu |
| upozornění přes FCM (`validate_only`) | přijato 11 z 11 uložených zařízení |

Stará adresa je od 18. 12. odpoledne průchod (krok 4, Production Branch =
`vercel-proxy`). Ověřeno v 16:45: `/moved.json` staré adresy uvádí novou,
stránka i `/api/status` jdou přes ni z Hestie, požadavek s tělem bez
přihlášení dostane 401 stejně jako na nové adrese. Tím se na staré adrese
zapnulo i oznámení o stěhování (3.4). `/api/cron/*` přes starou adresu teď
vrací 503, protože Hestia `CRON_SECRET` nemá a úlohy si pouští sama (4.8a):
úloha na cron-job.org, která tu adresu volá, začne hlásit chybu a jde
vypnout hned, ne až v kroku 5. Skripty jsou navíc vyzkoušené na kopii
rozložení hostingu s náhradami za pm2, Firebase a Bakaláře
(`test/hestia-rust.test.js`, i na Ubuntu 24.04 v CI).

Proč: Node server zabíral na Hestii 181 MB ve dvou procesech (`npm start`
68 MB, `node index.js` 113 MB; změřeno 18. 12.). Rust server v produkci má
po startu 19–22 MB a po prvním sběru 78–80 MB (viz tabulka výše). Údaj
„16 MB, start za 30 ms místo 400 ms“ je lokální měření bez sběru
(`tools/bench/results/http.md`), ne produkce.
Čtení i zápisy jdou na místní disk, takže odpadá denní limit čtení Firestore.

**Co kde je** (`APP` = `~/web/rozvrhy.baratslab.eu/private/nodeapp`):

| Cesta | Co |
|---|---|
| `APP/.env` | nastavení obou serverů; řádek `SERVER_IMPL=rust` rozhoduje, který běží |
| `APP/../rust/releases/<čas>-<commit>/` | nainstalovaná sestavení (tři poslední) |
| `APP/../rust/current` | odkaz na sestavení, které se spouští |
| `APP/../data/lepsi-rozvrh.db` | databáze (adresář `0700`, soubor `0600`); obsahuje tokeny zařízení |
| `APP/../backups/` | zálohy databáze (`rust-backup.sh`) |
| `APP/../logs/rust-*.log` | záznamy zkoušky, přepnutí a záloh |

Všechno mimo `APP` je mimo git i mimo web.

**Jak se vybírá server.** `npm start` spouští `deploy/hestia/start.sh`. Ten
pustí Rust server, když poslední řádek `SERVER_IMPL=` v `.env` říká `rust`,
jinak `node index.js`. Start skript hostingu, `ecosystem.config.js` ani pm2
se nemění, takže po restartu serveru i po přeinstalaci aplikace nastartuje
správný server. Na přepnutém nasazení se Node server ani jeho úlohy
(`scripts/run-prefetch.js` a další) odmítnou spustit: Firestore už nikdo
neaktualizuje, druhý server by ukazoval staré rozvrhy a posílal každé
upozornění podruhé.

**Postup.** Kroky 1–4 nic nemění pro uživatele a jdou kdykoli. Kroky 5 a 6
patří k sobě, dělej je hned po sobě mimo výuku.

1. **Nasadit verzi s Rustem, Node běží dál.** Sloučit `rust` do `dev`
   (a `main`) a nasadit podle 4.4. Nový frontend už nečte Firestore
   z prohlížeče, ale přes `/api/data`, zatím z Node serveru.
   **Mezi tímto krokem a přepnutím nech pár dní.** Kdo má v prohlížeči ještě
   starý frontend, čte Firestore přímo a po přepnutí by viděl zamrzlá data.
   Zda už starý frontend nikdo nepoužívá, ukáže Firebase konzole →
   Firestore → Usage: čtení klesnou na čtení serveru.
2. **Nainstalovat sestavení.** Sestavuje ho GitHub (workflow *Rust server*,
   Ubuntu 24.04 jako na Hestii, s testy), na serveru Rust není potřeba.
   ```bash
   # na počítači: sestavení commitu, který je nasazený
   gh run download <číslo běhu> -n lepsi-rozvrh-server-linux-x86_64 -D /tmp/rust-build
   scp /tmp/rust-build/lepsi-rozvrh-server-linux-x86_64.tar.gz* UZIVATEL@SERVER:
   # na serveru
   cd ~/web/rozvrhy.baratslab.eu/private/nodeapp
   deploy/hestia/rust-install.sh ~/lepsi-rozvrh-server-linux-x86_64.tar.gz
   ```
   Instalace ověří kontrolní součet, vyzkouší, že se binárka na serveru
   spustí, a přepne odkaz `current`. Běžícího serveru se nedotkne.
3. **Zkouška nanečisto.** `deploy/hestia/rust-rehearsal.sh`
   Udělá totéž co přepnutí, ale do pomocné databáze a na volném portu 3902,
   starý server běží dál:
   export Firestore (jen čtení) → import → porovnání s Firestore čteným
   Rustem → jeden sběr z Bakalářů Rustem a porovnání rozvrhů s těmi, které
   uložil Node → Rust server na portu 3902 bez plánovače a přihlášení nového
   návštěvníka přes skutečný Firebase → dotaz na FCM, zda by upozornění
   přijal (`validate_only`, nic se nedoručí).
   Vedlejší účinky: jedno kolo stahování stránek z Bakalářů navíc a jeden
   prázdný uživatel ve Firebase Auth. Pomocný adresář s tokeny se na konci
   smaže. Kód 0 = prošlo, 3 = prošlo s poznámkami (řádky `NOTE`), 1 = chyba.
   Poznámky čti takto: pár rozdílů v `runs`, `system`, `changes` nebo
   u uživatele, který právě něco změnil, je v pořádku (starý server mezitím
   zapisoval). Stejné pole lišící se u mnoha rozvrhů znamená, že oba servery
   čtou Bakaláře jinak. S tím nepřepínej, po přepnutí by to rozeslalo
   upozornění na změny, které nejsou.
4. **Stará adresa na Vercelu: průchod.** Vercel má vlastní Node server nad
   Firestore. Po přepnutí by podával staré rozvrhy a nastavení, která se do
   SQLite nedostanou. Přesměrování uživatele odpojí (3.2, varianta C).
   Připravená je třetí cesta: větev `vercel-proxy` obsahuje jen
   `vercel.json`, který každý požadavek na starou adresu předá na
   `rozvrhy.baratslab.eu`. Prohlížeč zůstává na staré adrese se svou
   identitou, upozorněními i nainstalovanou aplikací, ale obsluhuje ho
   Hestia. Identita tam platí, protože oba původy používají stejný projekt
   Firebase a stejné uživatele.
   **Udělej to před přepnutím.** Na Rustu to nezávisí, funguje to už s Node
   serverem na Hestii, a co by uživatelé staré adresy zapsali přes Vercel
   mezi exportem a zavedením průchodu, v SQLite by chybělo.
   - Pushnutí větve vytvoří na Vercelu jen náhled. Náhledy chrání přihlášení
     do Vercelu, `curl` dostane jen přesměrování na přihlášení. Otevři proto
     `https://bakalari-git-vercel-proxy-hatcyks-projects.vercel.app/api/status`
     v prohlížeči, kde jsi do Vercelu přihlášený: má ukázat stav z Hestie
     (JSON s `isHealthy`), ne chybu Vercelu ani stránku Cloudflare. Pak
     otevři tutéž adresu bez `/api/status`: aplikace se načte a ukáže rozvrh.
   - Teprve potom Vercel → Settings → Git → **Production Branch** =
     `vercel-proxy` a Redeploy. Návrat: Production Branch zpět na `main`.
   - Větev nese i `public/moved.json` s novou adresou. Tím se na staré
     adrese zapne oznámení o stěhování (3.4): proužek, panel s odkazem a
     jednou týdně upozornění. V náhledu ho uvidíš taky. Kdo ho zatím nechce,
     dá do souboru `{ "movedTo": null }`.
   - Hestia vidí u těchto požadavků adresu uzlu Vercelu, ne návštěvníka.
     Týká se to jen limitu nových uživatelů na adresu (`NEW_USERS_PER_IP_LIMIT`)
     a přihlášení do `/admin`; do administrace choď přes novou adresu.
   - Proměnné Vercelu se servisním účtem (4.12, krok 3) pak už nejsou
     potřeba a jdou smazat.
5. **Vypnout úlohy mimo Hestii.** Na GitHubu z větve `main` dál běží
   plánovaný sběr, upozornění a úklid proti Firestore. Dnes nevadí, obě
   strany si odeslání hlídají ve stejné databázi. Po přepnutí by GitHub
   posílal upozornění ze starých dat ve Firestore a Hestia z SQLite, tedy
   každé dvakrát.
   ```bash
   gh workflow disable prefetch.yml
   gh workflow disable process-notifications.yml
   gh workflow disable cleanup.yml
   ```
   Na cron-job.org vypnout úlohy, které volají `prefetch.yml` a `/api/cron/*`
   na Vercelu. `check-status.yml` a `keepalive.yml` nech (`keepalive` ručně
   vypnuté workflow nezapíná, 4.9). Do přepnutí všechno dál dělá plánovač
   Node serveru na Hestii, takže nevznikne mezera.
6. **Přepnout.** `deploy/hestia/rust-switch.sh --confirm`
   1. zastaví starý server (i jeho plánovač), od teď je web asi minutu mimo
      provoz; kdo aplikaci má, dostane uloženou kopii,
   2. exportuje Firestore do souboru,
   3. importuje ho do `../data/lepsi-rozvrh.db`,
   4. porovná databázi s Firestore (musí být stejné),
   5. spustí jeden sběr Rustem (musí skončit `ok`),
   6. připíše do `.env` `DATABASE_PATH` a `SERVER_IMPL=rust` a proces
      v pm2 smaže a znovu vytvoří z `ecosystem.config.js` hostingu (jen tak
      po `pm2 stop` z bodu 1 dál funguje `restart.txt`),
   7. ověří stránku, balík a celé přihlášení nového návštěvníka,
   8. smaže exportní soubor (obsahuje tokeny zařízení).

   **Když kterýkoli krok selže, skript všechno vrátí:** obnoví `.env`,
   novou databázi odloží do `../data/failed-<čas>/` a spustí znovu Node
   server. Do Firestore se nikdy nezapisuje. Záznam je v
   `../logs/rust-switch-<čas>.log`. Skript doběhne i tehdy, když spadne
   spojení SSH, výsledek je pak v záznamu.
   `--accept-differences` pokračuje přes rozdíly z kroku 4 (jen pokud je
   znáš ze zkoušky), `--allow-prefetch-failure` přes neúspěšný sběr (výpadek
   Bakalářů).
7. **Cron v panelu Hestie** (CRON → Add job, 4.8): **hotovo 19. 12. 2026**,
   obě úlohy od noci na 20. 12. běží každou noc (ověřeno 31. 12.: 12 záloh
   za sebou, úklid denně). Úklid dosud běžel jen na
   GitHubu proti Firestore, teď musí běžet tady proti SQLite. Zálohy jsou
   nové: databáze je jeden soubor na jednom disku.
   ```
   17 2 * * * cd /home/UZIVATEL/web/rozvrhy.baratslab.eu/private/nodeapp && RUN_TRIGGER=cron /usr/bin/flock -n ../cron-cleanup.lock ../rust/current/cleanup >> ../logs/cron-cleanup.log 2>&1
   20 3 * * * cd /home/UZIVATEL/web/rozvrhy.baratslab.eu/private/nodeapp && /usr/bin/flock -n ../cron-backup.lock deploy/hestia/rust-backup.sh >> ../logs/rust-backup.log 2>&1
   ```
   Záloha je kopie za běhu (`sqlite3` z Pythonu, CLI `sqlite3` na serveru
   není), zkontrolovaná `PRAGMA integrity_check`, zabalená, 14 posledních.
   Leží na stejném disku jako databáze: jednou za čas si poslední stáhni
   (`scp`), obsahuje tokeny zařízení, takže patří jen tam, kam klíč
   servisního účtu.
8. **Zavřít Firestore pro prohlížeče.** Až je přepnuto a starý frontend
   nikdo nepoužívá (krok 1), nasaď `firestore.rules.closed` (Firebase
   konzole → Firestore → Rules, nebo `firebase deploy --only
   firestore:rules` s tímto souborem). Zakáže všechno čtení i zápis
   z prohlížeče. Server pravidla obchází, export pro kontrolu funguje dál.
   Data ve Firestore nemaž, jsou záloha stavu ke dni přepnutí.

**Po přepnutí.**

- Nová verze: `git pull --ff-only` a `date > restart.txt` jako dřív (4.4).
  Když se změnil `server-rs/`, nejdřív nainstaluj nové sestavení (krok 2).
  `../rust/current/server --version` vypíše commit, ze kterého je.
- Restart přes `restart.txt` pořád spouští `npm ci` a build, protože to dělá
  start skript hostingu. 19. 12. to s plnou mezipamětí npm trvalo 6 s, bez
  ní počítej s 1–2 minutami. `pm2 restart rozvrhy.baratslab.eu` je hotový
  za vteřinu, ale `npm ci` ani build nespustí.
- Statické soubory z `public/` čte Rust server z disku při každém
  požadavku, takže nový frontend se podává hned po `git pull`. Restart je
  potřeba kvůli kódu serveru a kvůli otiskům vložených skriptů v CSP, které
  si server z `index.html` spočítá při startu.
- **Po každém `pm2 stop` hlídání `restart.txt` nefunguje** a obyčejný
  restart ho nevrátí (viz „Co přepnutí rozbilo“ výše). Poznáš to tak, že po
  změně `restart.txt` má proces na portu pořád stejné PID a v logu není nový
  řádek „🚀 Server started“. Oprava: `pm2 delete rozvrhy.baratslab.eu` a
  `pm2 start ecosystem.config.js --only rozvrhy.baratslab.eu`.
- Ruční sběr: `cd` do `nodeapp`, `RUN_TRIGGER=manual ../rust/current/run_prefetch`.
- Log serveru je dál `../logs/nodejs-out.log`, `/admin` funguje stejně.

**Návrat.** `deploy/hestia/rust-back.sh --confirm` zastaví Rust server,
odebere `SERVER_IMPL` z `.env` a spustí Node server nad Firestore (proces
v pm2 vytvoří znovu z konfigurace hostingu, stejně jako přepnutí). Vrátí se
stav ke dni přepnutí: co uživatelé od té doby změnili (oblíbené, upozornění,
noví uživatelé), zůstane jen v souboru SQLite. Potom znovu zapni workflow
z kroku 5 (`gh workflow enable …`) a vrať pravidla Firestore
(`firestore.rules`). Průchod na Vercelu může zůstat, Node server na Hestii
obslouží obě adresy.

**Obnova ze zálohy.** Zálohy jsou v `APP/../backups/` jako
`lepsi-rozvrh-<čas>.db.gz` (práva 600). Obnova nahradí soubor databáze
vybranou zálohou; co se od ní změnilo (oblíbené, noví uživatelé, běhy), se
ztratí. Postup, `APP` = `~/web/rozvrhy.baratslab.eu/private/nodeapp`:

1. Vyber zálohu: `ls -1t ../backups/` (nejnovější je první).
2. Zastav server tak, aby dál fungovalo hlídání `restart.txt`. Obyčejný
   `pm2 stop` ho vypne (viz „Co přepnutí rozbilo“), proto proces smaž a po
   obnově ho z konfigurace hostingu vytvoř znovu:
   ```bash
   cd ~/web/rozvrhy.baratslab.eu/private/nodeapp
   pm2 delete rozvrhy.baratslab.eu
   ```
3. Odlož stávající databázi i s přidruženými soubory (`-wal` a `-shm`), nic
   nemaž:
   ```bash
   mkdir -p ../data/odlozeno && chmod 700 ../data/odlozeno
   for f in ../data/lepsi-rozvrh.db ../data/lepsi-rozvrh.db-wal ../data/lepsi-rozvrh.db-shm; do
     [ -e "$f" ] && mv "$f" ../data/odlozeno/
   done
   ```
4. Rozbal vybranou zálohu na místo databáze s právy 600:
   ```bash
   umask 077
   gunzip -c ../backups/lepsi-rozvrh-<čas>.db.gz > ../data/lepsi-rozvrh.db
   chmod 600 ../data/lepsi-rozvrh.db
   ```
5. Spusť server z konfigurace hostingu:
   `pm2 start ecosystem.config.js --only rozvrhy.baratslab.eu`.
6. Ověř: `deploy/hestia/rust-smoke.sh http://127.0.0.1:<PORT>` (`PORT` je
   řádek v `.env`), potom `curl -s https://rozvrhy.baratslab.eu/api/status`
   a v `/admin` běh plánovače. Odložené soubory z kroku 3 smaž, až je jasné,
   že obnova drží.

**Co je vyzkoušené.** Jen zkouška na kopii, 19. 12. ve 14:32 (řádek v
tabulce výše): záloha vytvořená `rust-backup.sh` se rozbalila do pomocné
složky, prošla `PRAGMA integrity_check`, všech 10 kolekcí bylo shodných s
běžící databází a Rust server nad ní na jiném portu s vypnutým plánovačem
odpověděl za 0,26 s a prošel `rust-smoke.sh`; pomocná složka se smazala a
produkce zůstala nedotčená. **Postup obnovy na ostro (zastavit server,
nahradit soubor databáze, spustit) vyzkoušen není**, ověřená je jen tato
zkouška na kopii.

**Volitelně: start bez npm.** Po přepnutí proces dál startuje přes
`npm start`, takže vedle Rust serveru zůstává asi 68 MB proces npm. Zbavit se
ho jde úpravou `ecosystem.config.js` hostingu (`script:` na
`…/nodeapp/deploy/hestia/start-rust.sh`, potom `pm2 delete
rozvrhy.baratslab.eu`, `pm2 start ecosystem.config.js` a `pm2 save`).
Frontend je v repozitáři sestavený, `npm ci` ani build Rust server
nepotřebuje. Soubor ale patří hostingu a přeinstalace aplikace v panelu ho
přepíše, proto to není součást přepnutí.

**Co zkouška neověří.** Chování pod skutečným provozem ve špičce, doručení
upozornění až na zařízení (FCM jen potvrdí, že by zprávu přijal) a
plánovač Rust serveru v ostrém běhu. První školní den po přepnutí sleduj
`/admin` (běhy s `trigger: cron`) a `curl -s
https://rozvrhy.baratslab.eu/api/status`.

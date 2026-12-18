# Lepší Rozvrh: stará adresa jako průchod

Tato větev neobsahuje aplikaci. Je to nastavení pro Vercel, se kterým stará
adresa (`*.vercel.app`) každý požadavek předá serveru na
`https://rozvrhy.baratslab.eu` a odpověď vrátí beze změny. Aplikace sama je ve
větvích `main` a `dev`, postup v `DEPLOYMENT.md`, kapitola 4.13, krok 4.

## Proč průchod, a ne přesměrování

Prohlížeč drží identitu, nastavení, odběr upozornění i nainstalovanou aplikaci
po adresách. Přesměrování by z každého uživatele staré adresy udělalo na nové
adrese nového, prázdného uživatele, a upozornění by mu dál chodila podle
nastavení, ke kterému se už nedostane. S průchodem zůstává na staré adrese se
vším, co tam má, jen ho obsluhuje nový server se svou databází. Jeho identita
tam platí, protože obě adresy používají stejný projekt Firebase.

## Co je tu

| Soubor | K čemu |
|---|---|
| `vercel.json` | předá všechny cesty na novou adresu; Vercel nic neinstaluje ani nesestavuje a odpovědi neukládá do mezipaměti |
| `public/vercel-proxy.txt` | soubor, který Vercel podává sám, aby nasazení nebylo prázdné |
| `public/moved.json` | říká aplikaci, že tahle adresa je stará a kam se přestěhovala; Vercel ho podává sám, ostatní cesty jdou průchodem |

## Oznámení o nové adrese

Aplikace si při spuštění přečte `/moved.json`. Na nové adrese v něm je
`{ "movedTo": null }` a nic se neděje. Tady v něm je nová adresa, takže
aplikace na staré adrese:

- ukáže proužek a sama otevře panel „Lepší Rozvrh má novou adresu“ s odkazem,
  který na novou adresu přenese nastavení, oblíbené a sledované rozvrhy,
- k upozornění na změnu rozvrhu přidá nejvýš jednou týdně upozornění, že se
  aplikace přestěhovala,
- na nové adrese pak uživatele provede instalací a zapnutím upozornění.

Podrobně `DEPLOYMENT.md`, kapitola 3.4. Vypnutí: do souboru dát
`{ "movedTo": null }`.

## Nasazení

Na přepisu serveru to nezávisí: průchod funguje s jakýmkoli serverem na nové
adrese a patří před přepnutí serveru na vlastní databázi.

1. Pushnutí této větve vytvoří na Vercelu **náhled**, staré adresy se
   nedotkne. Náhledy chrání přihlášení do Vercelu, proto ho otevři
   v prohlížeči, kde jsi do Vercelu přihlášený (adresa náhledu je u větve
   v Deployments):
   - `https://<náhled>/api/status` ukáže stav serveru (JSON s `isHealthy`),
     ne chybu Vercelu ani stránku Cloudflare,
   - `https://<náhled>/` načte aplikaci, přihlásí se a ukáže rozvrh,
   - `https://<náhled>/moved.json` ukáže novou adresu a aplikace na náhledu
     otevře panel o stěhování.
2. Vercel → Settings → Git → **Production Branch** = `vercel-proxy`, potom
   Deployments → Redeploy poslední nasazení této větve do produkce.
3. Na staré adrese ověř totéž co na náhledu, na telefonu navíc, že
   nainstalovaná aplikace zůstala přihlášená, má své oblíbené a nabídne
   přechod na novou adresu.

Návrat: Production Branch zpět na `main` a Redeploy.

## Co se tím mění

- Server vidí u těchto požadavků adresu uzlu Vercelu, ne návštěvníka. Týká se
  to jen limitu nových uživatelů na adresu a přihlášení do administrace; do
  administrace choď přes novou adresu.
- Proměnné prostředí projektu na Vercelu (servisní účet a další) už nasazení
  nepoužívá a jdou smazat.
- Když se doména serveru změní, změní se tady jen `destination` ve
  `vercel.json`.

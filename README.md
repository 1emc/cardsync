# galcard

galcard ist ein experimenteller Privacy-First GAL-to-CardDAV Dienst in Rust. Der Dienst liest GAL-ähnliche Benutzerinformationen aus Microsoft 365 über Microsoft Graph, cached sie mandantenfähig in PostgreSQL und stellt sie iOS/iPadOS als read-only CardDAV-Adressbuch bereit.

> **Direkt loslegen:** [Installation](#installation) – Schritt für Schritt mit Copy-&-Paste-Befehlen.

## Was ist galcard?

Der MVP bildet diesen technischen Flow ab:

```text
Microsoft 365 Tenant
    -> Microsoft Graph Full Sync /users
Lokale PostgreSQL-Datenbank
    -> vCard 3.0 Generierung
Read-only CardDAV Endpoint
    -> Basic Auth / App Password
iOS Kontakte App
```

## Status

- MVP / experimental
- read-only CardDAV
- not production ready yet
- kein Admin-Portal, kein Billing, kein LDAP, keine Kontaktfotos
- CardDAV-Discovery (`/.well-known/carddav`, Principal, Address-Book-Home) und Sync sind automatisiert getestet (nachgestellte iOS-Request-Folge, `vdirsyncer`) und **auf einem echten iPhone mit iOS 27.3 verifiziert**: Einrichtung nur mit Servername, Benutzer und E-Mail-Kontakte aus Microsoft 365, Änderungen per Sync

## Architektur

Das Repository ist als Rust Workspace getrennt nach Verantwortlichkeiten aufgebaut:

- `crates/api`: axum HTTP API, Konfiguration, Admin-Endpunkte und CardDAV-Routing.
- `crates/domain`: Mandanten-, Kontakt-, CardDAV-User- und Privacy-Domänenmodelle.
- `crates/graph`: Microsoft Graph Client-Credentials-Auth und Full Sync für `/users`.
- `crates/carddav`: CardDAV-Hilfsfunktionen, Basic Auth, Argon2id-Passwort-Hashing und XML-Antworten.
- `crates/vcard`: vCard-3.0-Builder (RFC 2426), Escaping und ETag-Erzeugung.
- `crates/privacy`: E-Mail-Normalisierung, HMAC-SHA256-Suppression und konstante Vergleiche.

## Features in Version 0.1

- `GET /health` (Liveness) und `GET /health/ready` (Readiness inkl. Datenbank) ohne Authentifizierung.
- Statusseite im Browser unter `/`: zeigt, ob Dienst, Datenbank und HTTPS-Adresse passen, und wie das iPhone eingerichtet wird – ohne Mandanten-, Benutzer- oder Kontaktdaten.
- Admin API mit statischem Bearer Token aus `ADMIN_API_TOKEN`.
- Mandanten anlegen und auflisten.
- CardDAV-User anlegen, deaktivieren und Passwort rotieren; Klartextpasswort wird nur einmal zurückgegeben.
- Audit-Log aller schreibenden Admin-Aktionen (ohne personenbezogene Daten), abrufbar pro Tenant.
- Testkontakte anlegen.
- Microsoft Graph Full Sync über Client Credentials, wenn `MICROSOFT_*` gesetzt ist – manuell per Admin API
  oder regelmäßig im Hintergrund (`SYNC_INTERVAL_MINUTES`), mit Statusabfrage und gespeicherter Fehlerursache.
- Quellen: Entra-Benutzer und **Organisationskontakte** (Exchange-Online-E-Mail-Kontakte, Graph `orgContact`).
  Kontakte werden nur synchronisiert, wenn die App die Berechtigung `OrgContact.Read.All` hat.
- PostgreSQL-Migrationen für Tenants, Connections, Contacts, CardDAV Users, Sync State, Suppression und Audit Log.
- Read-only CardDAV mit `OPTIONS`, `PROPFIND`, `REPORT` (`addressbook-multiget`, `addressbook-query`), `GET`/`HEAD`.
- CardDAV-Discovery nach RFC 6764/6352: `/.well-known/carddav`, `current-user-principal`, `addressbook-home-set`, `CS:getctag`.
- Blockierung von `PUT`, `DELETE`, `MKCOL`, `PROPPATCH`, `MOVE`, `COPY`, `LOCK`, `UNLOCK` mit `403 Forbidden`.
- Privacy Suppression per HMAC-SHA256 statt Klartext-E-Mail-Speicherung.

## Privacy by Design

- Es werden keine Kontaktfotos synchronisiert.
- Es werden keine E-Mails, Kalender, Teams-Chats, Dateien, OneDrive-Inhalte oder Mailbox-Kontakte gelesen.
- Der Graph Request nutzt `$select` und beschränkt sich auf die im MVP benötigten Felder.
- Mobilnummern können gespeichert werden, werden im MVP aber standardmäßig nicht in vCards ausgegeben.
- Suppressed und gelöschte Kontakte werden nicht über CardDAV ausgeliefert.
- Organisationskontakte (E-Mail-Kontakte) werden nur gelesen, wenn `OrgContact.Read.All` erteilt ist – ohne diese
  Berechtigung bleiben sie außen vor. Graph liefert für Kontakte nicht, ob sie in Exchange aus der Adressliste
  ausgeblendet sind (`HiddenFromAddressListsEnabled`); solche Kontakte per Suppression ausschließen.
- Gastkonten (B2B, `userType` = `Guest`) und deaktivierte Konten werden nicht synchronisiert. Bereits übernommene Gäste werden beim nächsten Sync automatisch als gelöscht markiert und nicht mehr ausgeliefert.
- Logs dürfen keine Namen, E-Mail-Adressen, Telefonnummern, Tokens, Authorization Header, Graph Response Bodies oder vCards enthalten.
- Suppression speichert nur HMAC-SHA256 mit serverseitigem Secret/Pepper. Das ist Pseudonymisierung, keine vollständige Anonymisierung.

## Microsoft App Registration und externe Anforderungen

### Entra App Registration für lokale Entwicklung

Für Microsoft 365 Sync wird eine Microsoft Entra App Registration benötigt. Für lokale MVP-Tests wird Client Credentials Flow unterstützt:

1. Entra Admin Center öffnen.
2. App Registration erstellen.
3. Single Tenant oder Multi Tenant je nach Testszenario wählen.
4. Client Secret erzeugen.
5. API Permissions hinzufügen.
6. Application Permission `User.Read.All` hinzufügen, optional `OrgContact.Read.All` für E-Mail-Kontakte.
7. Admin Consent erteilen.
8. Tenant ID, Client ID und Client Secret in `.env` eintragen.

### Graph Permissions

MVP:

```text
User.Read.All
OrgContact.Read.All   (optional: Exchange-E-Mail-Kontakte)
```

Optional später:

```text
Group.Read.All
Contacts.Read
Directory.Read.All
```

- `User.Read.All`: Benutzerprofile lesen; für den MVP ausreichend.
- `OrgContact.Read.All`: Organisationskontakte lesen (E-Mail-Kontakte aus Exchange Online, Entra „Kontakte“).
  Optional: Fehlt sie, synchronisiert galcard nur Benutzer und meldet den Grund im Sync-Status.
- `Group.Read.All`: Gruppen und Mitgliedschaften für spätere Filter.
- `Contacts.Read`: Outlook/Exchange-Kontakte, falls später relevant.
- `Directory.Read.All`: deutlich weitreichender und sollte vermieden werden, solange `User.Read.All` ausreicht.

### Admin Consent

Application Permissions erfordern Admin Consent. Kunden müssen nachvollziehen können, welche Graph Permissions angefordert werden und welche Daten gelesen werden.

### Multi-Tenant SaaS Hinweise

Für echten SaaS-Betrieb sind erforderlich:

- Multi-Tenant App Registration.
- Admin Consent Flow.
- Redirect URI für ein späteres Admin Portal.
- Publisher Verification empfohlen.
- Transparente Darstellung der angeforderten Graph Permissions.
- Minimal notwendige Berechtigungen.
- Terms of Service und Privacy Policy URLs.
- Verschlüsselte Speicherung von Secrets und Tokens.

### Warum kein EWS?

Für Exchange Online soll EWS nicht als neue technische Basis verwendet werden. Microsoft hat die Deaktivierung von EWS in Exchange Online angekündigt. galcard verwendet für Microsoft 365 Microsoft Graph. Exchange OnPrem kann später separat über LDAP/LDAPS oder einen OnPrem Connector angebunden werden.

### Warum Microsoft Graph?

Microsoft Graph ist die moderne API-Oberfläche für Microsoft 365. Der MVP liest ausschließlich `/users` mit gezieltem `$select` und schreibt keine Daten nach Microsoft 365 zurück.

### Rate Limits und Delta Sync

Der MVP nutzt Full Sync. Der Code und das Datenmodell enthalten bereits `sync_state.delta_link`, damit eine spätere Version `/users/delta` verwenden kann. Delta Sync reduziert Datenverkehr und Rate-Limit-Risiko. Das Graph-Modul beachtet rudimentär `Retry-After` bei `429` und nutzt begrenzte Backoff-Retries bei `5xx`.

## iOS / MDM CardDAV Anforderungen

- iOS CardDAV benötigt für echte Geräte einen erreichbaren HTTPS-Endpunkt.
- Produktiv ist ein gültiges TLS-Zertifikat erforderlich.
- Selbstsignierte Zertifikate sind für produktive iOS/MDM-Verteilung nur eingeschränkt sinnvoll.
- Basic Auth Benutzername und App-Passwort werden im MDM-Profil hinterlegt.
- CardDAV Payload Type: `com.apple.carddav.account`.
- Server URL Beispiel: `https://carddav.example.com/carddav/demo/default/`.
- Port: `443`.
- SSL: aktivieren.

### Wie ein CardDAV-Client das Adressbuch findet

iOS (und andere Clients wie DAVx⁵ oder vdirsyncer) brauchen nur Server, Benutzername
und Passwort. galcard stellt dafür folgende Ressourcen bereit (alle read-only):

| URL | Ressource |
|---|---|
| `/.well-known/carddav` | `301`-Weiterleitung auf `/carddav/` (RFC 6764); `PROPFIND /` wird ebenfalls dorthin umgeleitet |
| `/carddav/` | Einstieg; liefert `current-user-principal` des angemeldeten Zugangs |
| `/carddav/_principals/<id>/` | Principal des Zugangs; liefert `addressbook-home-set` und `principal-URL` |
| `/carddav/<tenant>/` | Address-Book-Home; listet bei `Depth: 1` das Adressbuch |
| `/carddav/<tenant>/<adressbuch>/` | Adressbuch (`resourcetype` = `collection` + `addressbook`, `CS:getctag`, `supported-report-set`) |
| `/carddav/<tenant>/<adressbuch>/<uuid>.vcf` | einzelne vCard (`getetag`, `GET`) |

- `PROPFIND` beantwortet genau die angefragten Properties; unbekannte Properties
  stehen mit `404 Not Found` im selben `207 Multi-Status`. `Depth: 0` und `1` werden
  unterstützt, `Depth: infinity` wird mit `403` abgelehnt.
- `CS:getctag` ändert sich, sobald ein ausgeliefertes Kontakt-Objekt hinzukommt, sich
  ändert oder wegfällt (gelöscht oder unterdrückt). Ein Client lädt dann per
  `PROPFIND Depth: 1` die ETags und per `REPORT addressbook-multiget` nur die
  geänderten vCards.
- `REPORT addressbook-query` liefert immer alle Kontakte des Adressbuchs; Filter und
  `limit` werden ignoriert. `sync-collection`/`sync-token` ist nicht implementiert und
  wird daher auch nicht angeboten.
- Die vCards werden als vCard 3.0 (RFC 2426) ausgeliefert – die Version, die RFC 6352
  von CardDAV-Servern verlangt und die iOS nativ verwendet. Eine in `address-data`
  angefragte andere Version wird nicht ausgehandelt. Abteilung steht als zweite
  Komponente in `ORG`, der Bürostandort (`officeLocation`) als Straße in `ADR;TYPE=WORK`.
- Es gibt keine Obergrenze für die Zahl der Kontakte: `PROPFIND Depth: 1`,
  `addressbook-query` und `addressbook-multiget` lesen die Kontakte seitenweise
  (500 pro Seite) und streamen die Antwort, sodass der Speicherbedarf pro Anfrage
  begrenzt bleibt. Ein einzelner `addressbook-multiget` ist nur durch die maximale
  Request-Größe von 1 MiB begrenzt (gut 10.000 Hrefs); iOS fragt ohnehin in kleineren
  Paketen ab.

**Benutzername in mehreren Mandanten:** CardDAV-Benutzernamen sind nur pro Tenant
eindeutig. Bei der automatischen Erkennung (nur Server, Benutzer, Passwort) sucht galcard
den Benutzernamen über alle Tenants. Ist derselbe Benutzername in mehr als einem Tenant
aktiv, antwortet galcard dort mit `401`, ohne zu verraten, welche Tenants es gibt. In
diesem Fall muss im Client die vollständige Account-URL
`https://<host>/carddav/<tenant>/<adressbuch>/` eingetragen werden (iOS: **Erweiterte
Einstellungen → Account-URL**); ab dort funktioniert die Erkennung wieder normal.
Am einfachsten vermeidest du das mit eindeutigen Benutzernamen.

Beispielwerte für eine spätere MDM-Verteilung:

```text
AccountDescription: Company GAL
HostName: carddav.example.com
Port: 443
PrincipalURL: /carddav/demo/default/
Username: ios-demo
Password: generated-app-password
UseSSL: true
```

## Installation

Diese Anleitung bringt galcard auf einem frischen Linux-Server (Ubuntu 22.04/24.04
oder Debian 12) zum Laufen. **Jeder Block lässt sich unverändert kopieren und im
Terminal einfügen** – nur an den markierten Stellen trägst du eigene Werte ein.

| Weg | Für wen | Benötigt |
|---|---|---|
| [A: Docker (empfohlen)](#a-installation-mit-docker-empfohlen) | Testen und Betrieb auf einem Server | nur Docker |
| [B: Lokale Entwicklung](#b-lokale-entwicklung-mit-rust) | Entwickler, die am Code arbeiten | Docker + Rust |

> Auf macOS funktioniert Weg A ebenfalls mit [Docker Desktop](https://docs.docker.com/desktop/).
> Lass dort in allen Befehlen das `sudo` vor `docker` weg und überspringe Schritt A1.
> Arbeitest du als `root` ohne installiertes `sudo`, lass `sudo` ebenfalls weg.
> Unter **Windows mit WSL 2** (Ubuntu) funktioniert Weg A wie beschrieben; die
> WSL-Warnung des Docker-Installationsskripts kannst du ignorieren. Alternativ
> Docker Desktop mit WSL-Integration nutzen und Schritt A1 überspringen.

### A: Installation mit Docker (empfohlen)

#### A1. Werkzeuge und Docker installieren

```bash
sudo apt-get update && sudo apt-get install -y git curl jq openssl ca-certificates
```

Docker mit dem offiziellen Installationsskript einrichten (überspringen, wenn
`sudo docker compose version` bereits funktioniert):

```bash
curl -fsSL https://get.docker.com | sudo sh
```

Prüfen, ob alles da ist:

```bash
sudo docker compose version && jq --version && openssl version
```

#### A2. galcard herunterladen

Der Block lädt galcard nach `~/cardsync` herunter. Ist das Verzeichnis schon
vorhanden (z. B. von einem früheren Versuch), wird es stattdessen auf den neuesten
Stand gebracht:

```bash
if [ -d ~/cardsync/.git ]; then
  git -C ~/cardsync checkout main && git -C ~/cardsync pull --ff-only
else
  git clone https://github.com/1emc/cardsync.git ~/cardsync
fi
```

```bash
cd ~/cardsync
```

> Alle weiteren Befehle laufen im Verzeichnis `~/cardsync`. Öffnest du später
> ein neues Terminal, wechsle zuerst wieder mit `cd ~/cardsync` dorthin.

#### A3. Konfiguration mit sicheren Zufalls-Secrets anlegen

Der folgende Block erzeugt die Datei `.env` mit zufälligen Passwörtern und
Tokens. Eine bereits vorhandene `.env` wird **nicht** überschrieben.

```bash
if [ -e .env ]; then
  echo ".env existiert bereits und wird NICHT überschrieben."
else
  PG_PASSWORD="$(openssl rand -hex 16)"
  cat > .env <<EOF
BIND_ADDR=127.0.0.1:3000
PUBLIC_BASE_URL=http://localhost:3000
POSTGRES_PASSWORD=${PG_PASSWORD}
DATABASE_URL=postgres://galcard:${PG_PASSWORD}@localhost:5432/galcard
ADMIN_API_TOKEN=$(openssl rand -hex 32)
SUPPRESSION_SECRET=$(openssl rand -hex 32)
MICROSOFT_TENANT_ID=
MICROSOFT_CLIENT_ID=
MICROSOFT_CLIENT_SECRET=
SYNC_INTERVAL_MINUTES=
GALCARD_DOMAIN=
RUST_LOG=info
EOF
  chmod 600 .env
  echo ".env mit zufälligen Secrets angelegt."
fi
```

> **Sichere die Datei `.env`** (z. B. im Passwort-Manager). `SUPPRESSION_SECRET`
> darf sich nie ändern, sonst greifen gespeicherte Opt-outs nicht mehr, und
> `POSTGRES_PASSWORD` wird beim ersten Start fest in die Datenbank übernommen.

#### A4. galcard bauen und starten

Der erste Build dauert je nach Server 3–10 Minuten. Dabei prüft `cargo audit`
alle Abhängigkeiten auf bekannte Sicherheitslücken.

```bash
sudo docker compose --profile api up -d --build
```

Warten, bis der Dienst antwortet (gibt `{"status":"ok"}` aus):

```bash
for i in $(seq 1 60); do curl -fs http://localhost:3000/health && break; sleep 2; done; echo
```

Status der Container ansehen:

```bash
sudo docker compose --profile api ps
```

Datenbank und API lauschen bewusst nur auf `127.0.0.1`. Von außen (z. B. vom
iPhone) ist galcard erst über HTTPS erreichbar, siehe [A7](#a7-https-mit-eigener-domain-für-iphone-und-ipad).

#### A5. Ausprobieren ohne Microsoft 365

Zuerst Admin-Token und Adresse in die Shell laden. **Diesen Block in jedem neuen
Terminal einmal ausführen**, bevor du die übrigen API-Befehle nutzt:

```bash
cd ~/cardsync
ADMIN_TOKEN="$(grep '^ADMIN_API_TOKEN=' .env | cut -d= -f2-)"
BASE="http://localhost:3000"
```

> **Die folgenden Blöcke bauen aufeinander auf** (sie merken sich `TENANT_ID` und
> `CARDDAV_PASSWORD` in der Shell). Führe sie der Reihe nach im selben Terminal aus.

Einen Mandanten (Tenant) mit dem Kürzel `demo` anlegen und seine ID merken. Gibt es
ihn schon, wird der vorhandene verwendet:

```bash
TENANT_ID="$(curl -sS "$BASE/admin/tenants" -H "Authorization: Bearer $ADMIN_TOKEN" | jq -r '.[]? | select(.slug=="demo") | .id')"
if [ -z "$TENANT_ID" ]; then
  RESPONSE="$(curl -sS -X POST "$BASE/admin/tenants" \
    -H "Authorization: Bearer $ADMIN_TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"slug":"demo","display_name":"Demo GmbH"}')"
  TENANT_ID="$(echo "$RESPONSE" | jq -r '.id // empty')"
fi
if [ -n "$TENANT_ID" ]; then echo "Tenant-ID: $TENANT_ID"; else echo "FEHLER: ${RESPONSE:-Admin-Token prüfen}"; fi
```

Einen Testkontakt anlegen:

```bash
curl -sS --fail-with-body -X POST "$BASE/admin/tenants/${TENANT_ID:?zuerst den Tenant-Block ausführen}/test-contacts" \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"display_name":"Max Mustermann","given_name":"Max","surname":"Mustermann","email":"max.mustermann@example.com","business_phone":"+49 30 1234567","company_name":"Demo GmbH","job_title":"IT-Leitung"}' | jq .
```

Einen CardDAV-Zugang anlegen. **Das Passwort wird nur dieses eine Mal angezeigt** –
notiere es. Meldet der Block `username already exists for this tenant`, gibt es den Benutzernamen schon:
dann in der ersten Zeile einen anderen Namen eintragen (z. B. `iphone2`) und erneut ausführen.

```bash
CARDDAV_USER="iphone"
RESPONSE="$(curl -sS -X POST "$BASE/admin/tenants/${TENANT_ID:?zuerst den Tenant-Block ausführen}/carddav-users" \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"$CARDDAV_USER\",\"addressbook_slug\":\"default\"}")"
CARDDAV_PASSWORD="$(echo "$RESPONSE" | jq -r '.password // empty')"
if [ -n "$CARDDAV_PASSWORD" ]; then
  echo "Benutzer: $CARDDAV_USER"
  echo "Passwort: $CARDDAV_PASSWORD"
else
  echo "FEHLER: $RESPONSE"
fi
```

Das Adressbuch per CardDAV abrufen – die Ausgabe enthält die vCard von Max Mustermann:

```bash
curl -sS --fail-with-body -X REPORT -u "$CARDDAV_USER:${CARDDAV_PASSWORD:?zuerst den CardDAV-Zugang anlegen}" "$BASE/carddav/demo/default/"; echo
```

> Den Slug `demo` und den Benutzernamen `iphone` kannst du frei wählen (Slug:
> nur Kleinbuchstaben, Ziffern und `-`). Ein Slug kann nur einmal vergeben werden.

#### A6. Microsoft 365 anbinden (optional)

1. App Registration in Microsoft Entra anlegen, wie im Abschnitt
   [Microsoft App Registration](#microsoft-app-registration-und-externe-anforderungen)
   beschrieben (Application Permission `User.Read.All` plus Admin Consent). Sollen auch
   E-Mail-Kontakte aus Exchange Online im Adressbuch erscheinen, zusätzlich
   `OrgContact.Read.All` hinzufügen und erneut Admin Consent erteilen.
2. **Alle drei** Werte in `.env` eintragen (nur die Tenant ID reicht nicht) – **ersetze die Platzhalter** in diesem Block
   durch deine Werte, bevor du ihn ausführst:

```bash
sed -i \
  -e 's|^MICROSOFT_TENANT_ID=.*|MICROSOFT_TENANT_ID=DEINE-TENANT-ID|' \
  -e 's|^MICROSOFT_CLIENT_ID=.*|MICROSOFT_CLIENT_ID=DEINE-CLIENT-ID|' \
  -e 's|^MICROSOFT_CLIENT_SECRET=.*|MICROSOFT_CLIENT_SECRET=DEIN-CLIENT-SECRET|' \
  .env
```

3. galcard mit der neuen Konfiguration neu starten:

```bash
sudo docker compose --profile api up -d
```

4. Synchronisation für den Tenant starten (vorher den Block mit `ADMIN_TOKEN`
   aus A5 ausführen). Die Tenant-ID ermittelt der Befehl selbst über den Slug `demo`:

```bash
TENANT_ID="$(curl -sS "$BASE/admin/tenants" -H "Authorization: Bearer $ADMIN_TOKEN" | jq -r '.[]? | select(.slug=="demo") | .id')"
if [ -z "$TENANT_ID" ]; then
  echo "FEHLER: Tenant 'demo' nicht gefunden – zuerst den Tenant-Block aus A5 ausführen."
else
  curl -sS --fail-with-body -X POST "$BASE/admin/tenants/$TENANT_ID/sync" -H "Authorization: Bearer $ADMIN_TOKEN" | jq .
fi
```

Erfolgreich sieht die Antwort so aus:
`{"synced": 42, "suppressed": 0, "source": "microsoft_graph_users", "created": 42, "changed": 0, "deleted": 0, "org_contacts": {"synced": 3, "suppressed": 0, "created": 3, "changed": 0, "deleted": 0}}`.
Die Felder oben zählen die Benutzer, `org_contacts` die E-Mail-Kontakte. Fehlt `OrgContact.Read.All`,
steht dort `"org_contacts": null` und `org_contacts_error` nennt den Grund – die Benutzer werden trotzdem
synchronisiert, bereits übernommene Kontakte bleiben dann unverändert.
`synced` zählt nur aktivierte Konten des Tenants. `created`/`changed`/`deleted` zählen neue,
geänderte und als gelöscht markierte Kontakte. Unveränderte Kontakte behalten ihr ETag, sodass
iPhones nach einem Sync nur Änderungen neu laden. **Gastkonten (B2B-Gäste, `userType` = `Guest`)
werden nicht synchronisiert**; bereits früher übernommene Gäste werden beim nächsten Sync als
gelöscht markiert und verschwinden aus dem Adressbuch.

Bei einem Fehler steht der Grund im Feld `error`. Probleme bei Microsoft meldet galcard mit
HTTP `502` und einem konkreten Hinweis, z. B.:

| Meldung (Auszug) | Bedeutung |
|---|---|
| `the client secret is invalid` (AADSTS7000215) | Falscher Wert in `MICROSOFT_CLIENT_SECRET` – oft wurde die Secret-**ID** statt des Secret-**Werts** kopiert |
| `the client secret has expired` (AADSTS7000222) | Neues Secret in der App Registration anlegen |
| `the tenant was not found` (AADSTS90002/900023) | `MICROSOFT_TENANT_ID` prüfen |
| `409` `this tenant is linked to a different Microsoft tenant …` | `microsoft_tenant_id` des Tenants passt nicht zu `MICROSOFT_TENANT_ID`; per `PATCH` korrigieren oder auf `null` setzen |
| `not a valid application ID` / `application was not found` | `MICROSOFT_CLIENT_ID` prüfen |
| `Microsoft Graph denied access` | Application Permission `User.Read.All` und Admin Consent fehlen |
| `org_contacts_error`: `… OrgContact.Read.All …` | E-Mail-Kontakte übersprungen (Benutzer laufen normal). Nur nötig, wenn Kontakte gewünscht sind: Permission `OrgContact.Read.All` hinzufügen und Admin Consent erteilen |
| `blocked by a Conditional Access policy` | Eine Richtlinie im Tenant blockiert die App |
| `throttling requests` / `unreachable or unavailable` | Später erneut versuchen |

Läuft für denselben Tenant gerade schon ein Sync (z. B. der automatische), antwortet
galcard mit HTTP `409` und `sync already running for this tenant` – einfach etwas später
erneut ausführen.

5. **Regelmäßigen Sync einschalten** (optional). galcard synchronisiert dann im
   Hintergrund alle Tenants, deren `microsoft_tenant_id` mit `MICROSOFT_TENANT_ID`
   übereinstimmt, nacheinander
   im angegebenen Abstand (in Minuten, mindestens `5`; leer oder `0` = aus). Der erste
   Lauf startet etwa 30 Sekunden nach dem Start von galcard. Dieser Block setzt
   60 Minuten und startet galcard neu:

```bash
if grep -q '^SYNC_INTERVAL_MINUTES=' .env; then
  sed -i 's|^SYNC_INTERVAL_MINUTES=.*|SYNC_INTERVAL_MINUTES=60|' .env
else
  echo 'SYNC_INTERVAL_MINUTES=60' >> .env
fi
sudo docker compose --profile api up -d
```

   Anschließend den Tenant für den automatischen Sync freischalten, indem du seine
   `microsoft_tenant_id` setzt. Der Block übernimmt dafür die Tenant ID aus `.env`
   (erlaubt sind eine GUID oder eine Domain wie `contoso.onmicrosoft.com`):

```bash
MS_TENANT_ID="$(grep '^MICROSOFT_TENANT_ID=' .env | cut -d= -f2-)"
curl -sS --fail-with-body -X PATCH "$BASE/admin/tenants/${TENANT_ID:?zuerst den Sync-Block aus Schritt 4 ausführen}" \
  -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d "{\"microsoft_tenant_id\":\"${MS_TENANT_ID:?MICROSOFT_TENANT_ID fehlt in .env}\"}" | jq .
```

   Zum Abschalten für diesen Tenant `-d '{"microsoft_tenant_id":null}'` senden. Mit
   demselben Endpunkt lässt sich auch `display_name` ändern.

   > Die Microsoft-Zugangsdaten (`MICROSOFT_*`) gelten derzeit für die ganze
   > Installation; abgefragt wird immer der Tenant aus `MICROSOFT_TENANT_ID`. Damit
   > nie das Verzeichnis einer fremden Organisation in einen Tenant kopiert wird,
   > synchronisiert galcard nur Tenants ohne `microsoft_tenant_id` (nur manuell) oder
   > mit genau dieser ID. Ist ein Tenant mit einer anderen ID verknüpft, lehnt der
   > Sync mit HTTP `409` ab, und der automatische Sync überspringt ihn.

6. **Status abfragen.** Zeigt, wann der letzte Sync erfolgreich war, wann und warum
   der letzte fehlgeschlagen ist (gleiche Meldungen wie in der Tabelle oben) und ob
   gerade ein Sync läuft (`running`):

```bash
curl -sS --fail-with-body "$BASE/admin/tenants/${TENANT_ID:?zuerst den Sync-Block aus Schritt 4 ausführen}/sync" -H "Authorization: Bearer $ADMIN_TOKEN" | jq .
```

   Beispiel:

```json
{
  "tenant_id": "…",
  "sources": [
    {
      "source": "microsoft_graph_org_contacts",
      "running": false,
      "last_success_at": "2026-01-01T08:00:02Z",
      "last_error_at": null,
      "last_error_message": null
    },
    {
      "source": "microsoft_graph_users",
      "running": false,
      "last_success_at": "2026-01-01T08:00:02Z",
      "last_error_at": null,
      "last_error_message": null
    }
  ]
}
```

   Ein erfolgreicher Sync löscht `last_error_at` und `last_error_message` wieder. Fehler des
   automatischen Syncs stehen außerdem im Log (`error_code=…`):
   `sudo docker compose --profile api logs api | grep -i sync`

#### A7. HTTPS mit eigener Domain (für iPhone und iPad)

iOS verlangt für CardDAV eine HTTPS-Verbindung mit gültigem Zertifikat. Dafür ist
[Caddy](https://caddyserver.com/) bereits vorkonfiguriert und holt das Zertifikat
automatisch bei Let's Encrypt.

Voraussetzungen:

- Ein DNS-Eintrag (A/AAAA), z. B. `carddav.example.com`, zeigt auf diesen Server.
- Die Ports **80** und **443** sind aus dem Internet erreichbar.

Domain eintragen – **ersetze `carddav.example.com`** durch deine Domain:

```bash
sed -i 's|^GALCARD_DOMAIN=.*|GALCARD_DOMAIN=carddav.example.com|' .env
```

Falls die Firewall `ufw` aktiv ist, die Ports freigeben:

```bash
sudo ufw allow 80/tcp && sudo ufw allow 443/tcp
```

galcard sieht hinter Caddy jede Anfrage von der Adresse des Caddy-Containers. Damit
Rate Limits und die Sperre nach falschen Passwörtern pro Client gelten (und nicht ein
falsches Passwort alle Nutzer sperrt), die echte Client-IP aus `X-Forwarded-For`
übernehmen:

```bash
grep -q '^TRUST_FORWARDED_FOR=' .env \
  && sed -i 's|^TRUST_FORWARDED_FOR=.*|TRUST_FORWARDED_FOR=true|' .env \
  || echo 'TRUST_FORWARDED_FOR=true' >> .env
```

Das ist hier sicher, weil die API (Port 3000) nur auf `127.0.0.1` lauscht und damit
von außen ausschließlich über Caddy erreichbar ist; Caddy ersetzt einen vom Client
mitgeschickten `X-Forwarded-For`-Header durch die echte Adresse. galcard wertet den
Header außerdem nur aus, wenn die Verbindung von einer privaten oder Loopback-Adresse
kommt. **Ohne vorgeschalteten Proxy `TRUST_FORWARDED_FOR` nicht setzen**, sonst
könnten Clients ihre Adresse fälschen.

HTTPS-Proxy zusätzlich starten:

```bash
sudo docker compose --profile api --profile https up -d
```

Prüfen – das erste Zertifikat kann bis zu einer Minute dauern (gibt `{"status":"ok"}` aus):

```bash
for i in $(seq 1 30); do curl -fs "https://$(grep '^GALCARD_DOMAIN=' .env | cut -d= -f2-)/health" && break; sleep 3; done; echo
```

> Ab jetzt bei allen `docker compose`-Befehlen `--profile api --profile https`
> angeben, damit Caddy mitläuft.

##### Eigenes Zertifikat (PFX) statt Let's Encrypt

Für interne Test- oder Kundenumgebungen, die aus dem Internet nicht erreichbar sind, kann
Caddy ein vorhandenes Zertifikat verwenden. Die Dateien im Repository bleiben unverändert:
du legst einen eigenen Caddyfile und eine `docker-compose.override.yml` daneben (Docker
Compose liest sie automatisch, `git pull` stört sich nicht daran; beide stehen in
`.gitignore`). Die Blöcke erwarten die PFX-Datei unter `~/galcard.pfx` und
`GALCARD_DOMAIN` in `.env`. Port 80 muss dann nicht aus dem Internet erreichbar sein.

PFX in Zertifikat (mit Zwischenzertifikaten) und Schlüssel zerlegen – `openssl` fragt
nach dem PFX-Passwort. Bei `unsupported`/`RC2`-Fehlern (altes PFX-Format) jeden
`openssl pkcs12`-Befehl zusätzlich mit `-legacy` ausführen:

```bash
cd ~/cardsync && mkdir -p certs && chmod 700 certs
```

```bash
openssl pkcs12 -in ~/galcard.pfx -clcerts -nokeys -out certs/cert-only.pem \
&& openssl pkcs12 -in ~/galcard.pfx -cacerts -nokeys -out certs/chain.pem \
&& openssl pkcs12 -in ~/galcard.pfx -nocerts -nodes -out certs/key.pem \
&& cat certs/cert-only.pem certs/chain.pem > certs/fullchain.pem \
&& chmod 600 certs/*.pem && ls -l certs
```

Prüfen, ob Domain, Laufzeit und Schlüssel passen (die Domain muss unter
`subjectAltName` stehen, direkt oder per Wildcard):

```bash
DOMAIN="$(grep '^GALCARD_DOMAIN=' .env | cut -d= -f2-)"; echo "Domain: ${DOMAIN:?GALCARD_DOMAIN fehlt in .env}"
```

```bash
openssl x509 -in certs/cert-only.pem -noout -subject -enddate -ext subjectAltName
```

```bash
[ "$(openssl x509 -in certs/cert-only.pem -noout -pubkey)" = "$(openssl pkey -in certs/key.pem -pubout)" ] && echo "Schlüssel passt" || echo "FEHLER: Schlüssel passt nicht zum Zertifikat"
```

Eigenen Caddyfile und Compose-Override anlegen:

```bash
cat > Caddyfile.local <<'CADDY'
{$GALCARD_DOMAIN} {
	tls /certs/fullchain.pem /certs/key.pem
	encode gzip
	request_body {
		max_size 1MB
	}
	reverse_proxy api:3000
}
CADDY
```

```bash
cat > docker-compose.override.yml <<'OVERRIDE'
services:
  caddy:
    volumes:
      - ./Caddyfile.local:/etc/caddy/Caddyfile:ro
      - ./certs:/certs:ro
OVERRIDE
```

`PUBLIC_BASE_URL` auf die HTTPS-Adresse setzen (`TRUST_FORWARDED_FOR=true` wie oben) und starten:

```bash
grep -q '^PUBLIC_BASE_URL=' .env && sed -i "s|^PUBLIC_BASE_URL=.*|PUBLIC_BASE_URL=https://$DOMAIN|" .env || echo "PUBLIC_BASE_URL=https://$DOMAIN" >> .env
```

```bash
sudo docker compose --profile api --profile https up -d && sudo docker compose logs caddy --tail 30
```

Vom Server aus prüfen (umgeht DNS; erwartet `{"status":"ok"}`, danach `301` auf `/carddav/`):

```bash
curl -sS --resolve "$DOMAIN:443:127.0.0.1" "https://$DOMAIN/health" && echo && curl -sS -o /dev/null -w '%{http_code} %{redirect_url}\n' --resolve "$DOMAIN:443:127.0.0.1" "https://$DOMAIN/.well-known/carddav"
```

Damit das iPhone sich verbindet:

- Die Domain muss im Netz des iPhones auf die interne IP des Servers auflösen (interner
  DNS). Eine IP-Adresse als Server funktioniert nicht, weil sie nicht zum Zertifikat passt.
- Stammt das Zertifikat von einer **internen CA**, deren Root-Zertifikat auf dem iPhone
  installieren (MDM-Profil oder AirDrop/Mail) und unter **Einstellungen → Allgemein → Info →
  Zertifikatsvertrauenseinstellungen** das volle Vertrauen einschalten. Ohne diesen Schritt
  lehnt iOS die Verbindung ab. Bei Zertifikaten öffentlicher CAs ist nichts zu tun.
- `certs/key.pem` ist der private Schlüssel ohne Passwort: nur auf dem Server lassen, die
  PFX-Datei danach löschen. Bei einem neuen Zertifikat die Schritte oben wiederholen und
  `sudo docker compose --profile api --profile https restart caddy` ausführen.

#### A8. Adressbuch auf dem iPhone einrichten

Auf dem iPhone/iPad: **Einstellungen → Apps → Kontakte → Accounts → Account
hinzufügen → Andere → CardDAV-Account hinzufügen** (bei älteren iOS-Versionen
**Einstellungen → Kontakte → Accounts**).

| Feld | Wert |
|---|---|
| Server | deine Domain, z. B. `carddav.example.com` |
| Benutzername | `iphone` (aus A5) |
| Passwort | das Passwort aus A5 |
| Beschreibung | z. B. `Firmenadressbuch` |

iOS findet das Adressbuch automatisch über `/.well-known/carddav` (siehe
[Wie ein CardDAV-Client das Adressbuch findet](#wie-ein-carddav-client-das-adressbuch-findet)).
Nach dem Sichern erscheint unter **Kontakte → Listen** ein Adressbuch mit dem Namen des
Tenants (z. B. `Demo GmbH`); es ist schreibgeschützt.

Klappt die automatische Erkennung nicht – oder gibt es denselben Benutzernamen in
mehreren Tenants –, unter **Erweiterte Einstellungen** die Account-URL
`https://carddav.example.com/carddav/demo/default/` eintragen.

Optional vorab prüfen, ob die Erkennung funktioniert (ersetze Domain, Benutzer und
Passwort); die Ausgabe enthält `<D:current-user-principal>`:

```bash
curl -sS -L -X PROPFIND -H "Depth: 0" -u "iphone:PASSWORT" https://carddav.example.com/.well-known/carddav; echo
```

> Hinweis: galcard ist ein MVP. Discovery und Sync sind automatisiert gegen die
> nachgestellte Request-Folge der iOS-Kontakte-App und gegen `vdirsyncer` getestet
> und auf einem echten iPhone mit iOS 27.3 verifiziert (siehe [Status](#status)).

#### Betrieb: Logs, Update, Backup, Deinstallation

Wenn du HTTPS (A7) nutzt, hänge bei den folgenden Befehlen zusätzlich
`--profile https` an.

Logs ansehen (beenden mit `Strg+C`):

```bash
sudo docker compose --profile api logs -f api
```

Auf die neueste Version aktualisieren:

```bash
cd ~/cardsync && git pull && sudo docker compose --profile api up -d --build
```

Datenbank sichern (erzeugt eine Datei mit Datum im Namen). Die Sicherung enthält
personenbezogene Kontaktdaten – geschützt aufbewahren und zusammen mit `.env` sichern:

```bash
sudo docker compose exec -T postgres pg_dump -U galcard galcard > "galcard-backup-$(date +%F).sql"
```

Sicherung zurückspielen – **ersetzt den aktuellen Datenbestand komplett**. Zuerst
den Dateinamen der Sicherung setzen (anpassen):

```bash
BACKUP_FILE="galcard-backup-JJJJ-MM-TT.sql"
```

Dann API stoppen, Datenbank leeren, Sicherung einspielen und wieder starten:

```bash
sudo docker compose --profile api stop api
sudo docker compose exec -T postgres psql -U galcard -d postgres -c "DROP DATABASE galcard" -c "CREATE DATABASE galcard OWNER galcard"
sudo docker compose exec -T postgres psql -q -v ON_ERROR_STOP=1 -U galcard galcard < "$BACKUP_FILE"
sudo docker compose --profile api up -d
```

Stoppen (Daten bleiben erhalten):

```bash
sudo docker compose --profile api --profile https down
```

Komplett entfernen – **löscht alle Daten unwiderruflich**:

```bash
sudo docker compose --profile api --profile https down -v
```

#### Fehlerbehebung

| Problem | Lösung |
|---|---|
| `permission denied ... docker.sock` | Befehl mit `sudo` ausführen. |
| Build bricht bei `RUN cargo audit` ab (z. B. mit `quick-xml 0.36.2`) | Der Code ist veraltet. Block aus [A2](#a2-galcard-herunterladen) erneut ausführen und neu bauen. |
| `port is already allocated` bzw. `address already in use` (3000 oder 5432) | Ein anderer Dienst belegt den Port, z. B. ein laufendes `cargo run` oder ein PostgreSQL-Container aus einem anderen Verzeichnis. Anzeigen mit `sudo ss -tlpn \| grep -E ':3000\|:5432'` und `sudo docker ps`, dann beenden. |
| Health-Check meldet `ok`, aber `docker compose ps` ist leer | Auf Port 3000 antwortet ein anderer galcard-Prozess (z. B. `cargo run`). Den beenden: `pkill -f target/debug/api` |
| `ADMIN_API_TOKEN fehlt in .env` | Schritt A3 im Verzeichnis `~/cardsync` ausführen. |
| `curl: (7) Failed to connect to localhost port 3000` | Dienst startet noch oder ist abgestürzt: `sudo docker compose --profile api logs api` |
| `401 Unauthorized` bei Admin-Befehlen | Block mit `ADMIN_TOKEN` aus A5 im aktuellen Terminal erneut ausführen. |
| `401 Unauthorized` bei CardDAV | Benutzername/Passwort prüfen; neues Passwort per `rotate-password` (siehe [API Beispiele](#api-beispiele)). Gibt es den Benutzernamen in mehreren Tenants, schlägt nur die automatische Erkennung fehl: vollständige Account-URL eintragen (siehe [A8](#a8-adressbuch-auf-dem-iphone-einrichten)). |
| `TENANT_ID: zuerst den Tenant-Block ausführen` | Den Tenant-Block aus A5 im selben Terminal ausführen. Shell-Variablen gehen in einem neuen Terminal verloren. |
| Sync meldet `Microsoft Graph credentials are not configured` | In `.env` fehlt mindestens einer der drei `MICROSOFT_*`-Werte. Ergänzen und `sudo docker compose --profile api up -d` ausführen. |
| Datenbank-Login schlägt nach Änderung von `POSTGRES_PASSWORD` fehl | Das Passwort wird nur beim allerersten Start übernommen. Alten Wert in `.env` wiederherstellen. |
| Sync liefert `502` mit „Microsoft sign-in failed …“ oder „Microsoft Graph …“ | Die Meldung nennt die Ursache, siehe Tabelle in [A6](#a6-microsoft-365-anbinden-optional). Nach Änderungen an `.env`: `sudo docker compose --profile api up -d` |
| Sync liefert `500 Internal Server Error` | Unerwarteter interner Fehler; Details im Log: `sudo docker compose --profile api logs api` |
| Sync liefert `409` mit `sync already running for this tenant` | Für diesen Tenant läuft bereits ein Sync (manuell oder automatisch). Warten und erneut versuchen; `running` im Status (siehe [A6](#a6-microsoft-365-anbinden-optional), Schritt 6) zeigt, ob er noch läuft. |
| galcard startet nicht: `SYNC_INTERVAL_MINUTES must be 0 (disabled) or between 5 and 10080` | In `.env` eine ganze Zahl von `5` bis `10080` (Minuten) eintragen oder den Wert leer lassen. |
| Automatischer Sync läuft nicht | `SYNC_INTERVAL_MINUTES` gesetzt? Alle drei `MICROSOFT_*`-Werte gesetzt (sonst steht `scheduled sync disabled` im Log)? Ist beim Tenant `microsoft_tenant_id` gesetzt (`curl -sS "$BASE/admin/tenants" -H "Authorization: Bearer $ADMIN_TOKEN" \| jq .`)? |
| Caddy bekommt kein Zertifikat | DNS-Eintrag und offene Ports 80/443 prüfen: `sudo docker compose --profile https logs caddy` |

### B: Lokale Entwicklung mit Rust

Für die Arbeit am Code läuft nur PostgreSQL im Container, die API direkt mit `cargo`.

#### B1. Rust installieren (rustup)

Rust über `rustup` installieren, **nicht** über die Distro-Pakete (`apt install
cargo` liefert je nach Distribution ein zu altes `rustc`). Benötigt wird
mindestens rustc 1.85.

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
```

```bash
source "$HOME/.cargo/env" && rustc --version
```

Außerdem werden Docker, `git`, `jq` und `openssl` benötigt – siehe Schritte
[A1](#a1-werkzeuge-und-docker-installieren) bis [A3](#a3-konfiguration-mit-sicheren-zufalls-secrets-anlegen)
(Repository klonen und `.env` anlegen).

#### B2. Datenbank starten und API ausführen

```bash
cd ~/cardsync && sudo docker compose up -d postgres
```

```bash
cargo run -p api
```

Die Migrationen laufen beim Start automatisch. Sobald `starting galcard api` im
Log steht, läuft der Dienst auf `127.0.0.1:3000`. Der Prozess läuft im
Vordergrund – für die Befehle aus [A5](#a5-ausprobieren-ohne-microsoft-365) ein
zweites Terminal öffnen.

#### B3. Tests und Sicherheitsprüfung

```bash
cargo test --workspace
```

```bash
cargo install cargo-audit --locked && cargo audit
```

`cargo audit` liest Ausnahmen aus `.cargo/audit.toml`. Dort sind nur Advisories
für Crates eingetragen, die lediglich in `Cargo.lock` stehen, aber nie kompiliert
werden (Begründung in der Datei).

## Konfiguration

Alle Secrets kommen aus Umgebungsvariablen:

| Variable | Pflicht | Bedeutung |
|---|---|---|
| `DATABASE_URL` | ja | PostgreSQL-Verbindung (für `cargo run`; im Container setzt `docker-compose.yml` sie selbst) |
| `POSTGRES_PASSWORD` | Docker | Passwort der Datenbank in `docker-compose.yml`, muss zu `DATABASE_URL` passen |
| `ADMIN_API_TOKEN` | ja | Bearer-Token für die Admin API, mindestens 32 Zeichen |
| `SUPPRESSION_SECRET` | ja | HMAC-Secret für Opt-outs, mindestens 32 Zeichen, darf sich nie ändern |
| `MICROSOFT_TENANT_ID` | für Sync | Entra Tenant ID |
| `MICROSOFT_CLIENT_ID` | für Sync | Application (Client) ID der App Registration |
| `MICROSOFT_CLIENT_SECRET` | für Sync | Client Secret der App Registration |
| `SYNC_INTERVAL_MINUTES` | nein | Abstand des automatischen Syncs in Minuten (`5` bis `10080`). Leer oder `0` = aus (Standard). Synchronisiert alle Tenants, deren `microsoft_tenant_id` gleich `MICROSOFT_TENANT_ID` ist; braucht alle drei `MICROSOFT_*`-Werte |
| `GALCARD_DOMAIN` | für HTTPS | Domain für Caddy (`--profile https`) |
| `BIND_ADDR` | nein | Listen-Adresse, Standard `127.0.0.1:3000` |
| `PUBLIC_BASE_URL` | nein | Öffentliche Basis-URL, Standard `http://localhost:3000` |
| `RUST_LOG` | nein | Log-Level, z. B. `info` |
| `TRUST_FORWARDED_FOR` | hinter Proxy | `true`: Client-IP aus `X-Forwarded-For` lesen (nur von Proxys mit privater/Loopback-Adresse), Standard `false` |
| `RATE_LIMIT_PER_SECOND` | nein | Dauerhafte Anfragen pro Sekunde und Client-IP, Standard `20` |
| `RATE_LIMIT_BURST` | nein | Anfragen, die eine Client-IP auf einmal senden darf, Standard `100` |
| `AUTH_FAILURE_LIMIT` | nein | Fehlgeschlagene Anmeldungen pro Client-IP bis zur Sperre, Standard `10` |
| `AUTH_FAILURE_WINDOW_SECS` | nein | Zeitfenster und Sperrdauer für fehlgeschlagene Anmeldungen in Sekunden, Standard `900` |

Siehe `.env.example`. Dort stehen nur Entwicklungsplatzhalter, keine echten Secrets.
Die Anleitung in [A3](#a3-konfiguration-mit-sicheren-zufalls-secrets-anlegen) erzeugt
eine `.env` mit starken Zufallswerten.

## Datenbank Migrationen

Migrationen liegen in `migrations/`:

- `0001_init.sql`: Tenants, Connections, Contacts, Sync State, Audit Log.
- `0002_carddav_users.sql`: lokale CardDAV App-User mit Argon2id-Hash.
- `0003_privacy_suppression.sql`: Suppression HMAC-Liste.

Die API führt Migrationen beim Start per `sqlx::migrate!` aus. Alternativ können sie mit `sqlx-cli` angewendet werden.

## API Beispiele

### Tenant anlegen

```bash
curl -X POST http://localhost:3000/admin/tenants \
  -H "Authorization: Bearer dev-admin-token-change-me-to-32plus-chars" \
  -H "Content-Type: application/json" \
  -d '{
    "slug": "demo",
    "display_name": "Demo Tenant",
    "microsoft_tenant_id": "00000000-0000-0000-0000-000000000000"
  }'
```

### Tenant ändern

Fehlende Felder bleiben unverändert; `"microsoft_tenant_id": null` entfernt den Wert
(der Tenant wird dann nicht mehr automatisch synchronisiert).

```bash
curl -X PATCH http://localhost:3000/admin/tenants/{tenant_id} \
  -H "Authorization: Bearer dev-admin-token-change-me-to-32plus-chars" \
  -H "Content-Type: application/json" \
  -d '{
    "display_name": "Demo GmbH",
    "microsoft_tenant_id": "contoso.onmicrosoft.com"
  }'
```

### Sync starten

```bash
curl -X POST http://localhost:3000/admin/tenants/{tenant_id}/sync \
  -H "Authorization: Bearer dev-admin-token-change-me-to-32plus-chars"
```

Antwortet mit `409 Conflict`, wenn für den Tenant bereits ein Sync läuft.

### Sync-Status abfragen

```bash
curl http://localhost:3000/admin/tenants/{tenant_id}/sync \
  -H "Authorization: Bearer dev-admin-token-change-me-to-32plus-chars"
```

### Audit-Log abfragen

Jede schreibende Admin-Aktion wird im Audit-Log festgehalten: Tenant anlegen/ändern,
CardDAV-User anlegen/deaktivieren/aktivieren, Passwort rotieren, Testkontakt anlegen,
Suppression anlegen/löschen sowie Start und Ergebnis eines manuellen Syncs. Gespeichert
werden Akteur (derzeit immer `api_key`/`admin-token`), Aktion, Tenant, Ziel-ID und
wenige Zusatzangaben (z. B. geänderte Felder, Anzahl synchronisierter Kontakte,
Fehlercode). **Namen, E-Mail-Adressen, Telefonnummern, Benutzernamen, Passwörter und
Freitext-Begründungen werden nie gespeichert**, bei Suppressions nur der HMAC-Hash.

```bash
curl "http://localhost:3000/admin/tenants/{tenant_id}/audit?limit=50" \
  -H "Authorization: Bearer dev-admin-token-change-me-to-32plus-chars"
```

Neueste Einträge zuerst. `limit` ist optional (Standard `50`, höchstens `500`).
Globale Suppressions gehören zu keinem Tenant und erscheinen deshalb nicht in
dieser Liste (sie stehen mit leerer `tenant_id` in der Tabelle `audit_log`).
Beispiel-Eintrag:

```json
{
  "id": "…",
  "tenant_id": "…",
  "actor_type": "api_key",
  "actor_id": "admin-token",
  "action": "sync.success",
  "target_type": "sync",
  "target_id": "microsoft_graph_users",
  "metadata": {"duration_ms": 1830, "synced": 42, "suppressed": 0, "created": 0, "changed": 2, "deleted": 1},
  "created_at": "2026-01-01T08:00:02Z"
}
```

### Health und Readiness

Im Browser zeigt `https://<GALCARD_DOMAIN>/` eine kurze Statusseite (Deutsch oder Englisch je nach
Browsersprache): Dienst läuft, Datenbank erreichbar, `PUBLIC_BASE_URL` nutzt HTTPS, plus die Angaben für die
iPhone-Einrichtung. Ist die Datenbank nicht erreichbar, antwortet die Seite mit `503`. CardDAV-Clients sind davon
nicht betroffen – sie fragen `/` per `PROPFIND` an und werden weiter auf `/carddav/` umgeleitet.

```bash
curl http://localhost:3000/health        # Liveness: Prozess läuft
curl http://localhost:3000/health/ready  # Readiness: Datenbank antwortet (sonst 503)
```

`/health/ready` wartet höchstens 2 Sekunden auf die Datenbank und antwortet sonst mit
`503` und `{"status":"unavailable"}`. Der Healthcheck des `api`-Containers in
`docker-compose.yml` nutzt diesen Endpunkt; `sudo docker compose --profile api ps`
zeigt dann `healthy`.

### Testkontakt anlegen

```bash
curl -X POST http://localhost:3000/admin/tenants/{tenant_id}/test-contacts \
  -H "Authorization: Bearer dev-admin-token-change-me-to-32plus-chars" \
  -H "Content-Type: application/json" \
  -d '{
    "display_name": "Max Mustermann",
    "given_name": "Max",
    "surname": "Mustermann",
    "email": "max.mustermann@example.com",
    "business_phone": "+49 1234 56789",
    "company_name": "Example GmbH",
    "job_title": "IT Administrator"
  }'
```

### CardDAV User erstellen

```bash
curl -X POST http://localhost:3000/admin/tenants/{tenant_id}/carddav-users \
  -H "Authorization: Bearer dev-admin-token-change-me-to-32plus-chars" \
  -H "Content-Type: application/json" \
  -d '{
    "username": "ios-demo",
    "addressbook_slug": "default"
  }'
```

Antwort enthält das Passwort nur einmal:

```json
{
  "id": "...",
  "username": "ios-demo",
  "password": "generated-password-show-once"
}
```

### CardDAV User deaktivieren oder wieder aktivieren

Ein deaktivierter User kann sich nicht mehr anmelden; das Passwort bleibt erhalten.

```bash
curl -X PATCH http://localhost:3000/admin/tenants/{tenant_id}/carddav-users/{user_id} \
  -H "Authorization: Bearer dev-admin-token-change-me-to-32plus-chars" \
  -H "Content-Type: application/json" \
  -d '{"is_active": false}'
```

### Suppression anlegen

```bash
curl -X POST http://localhost:3000/admin/privacy/suppressions \
  -H "Authorization: Bearer dev-admin-token-change-me-to-32plus-chars" \
  -H "Content-Type: application/json" \
  -d '{
    "email": "max.mustermann@example.com",
    "scope_type": "global",
    "reason": "manual_opt_out"
  }'
```

Die Klartext-E-Mail wird nicht gespeichert und nicht zurückgegeben.

Optionale Felder:

- `scope_type`: `global` (alle Tenants) oder `tenant`.
- `scope_value`: bei `scope_type=tenant` die betroffene Tenant-ID.
- `expires_at`: RFC-3339-Zeitstempel (z. B. `2026-12-31T23:59:59Z`); nach Ablauf
  greift die Suppression nicht mehr. Ohne Angabe gilt sie unbefristet.

## CardDAV Beispiele

### vCard abrufen

```bash
curl -u ios-demo:generated-password \
  http://localhost:3000/carddav/demo/default/{contact_id}.vcf
```

### Discovery

```bash
curl -L -X PROPFIND -u ios-demo:generated-password \
  -H "Depth: 0" \
  --data '<propfind xmlns="DAV:"><prop><current-user-principal/></prop></propfind>' \
  http://localhost:3000/.well-known/carddav
```

### PROPFIND

```bash
curl -X PROPFIND -u ios-demo:generated-password \
  -H "Depth: 1" \
  --data '<propfind xmlns="DAV:" xmlns:CS="http://calendarserver.org/ns/"><prop><resourcetype/><getetag/><CS:getctag/></prop></propfind>' \
  http://localhost:3000/carddav/demo/default/
```

Ohne Request-Body wird `allprop` angenommen.

### REPORT

`addressbook-multiget` liefert genau die angefragten vCards (unbekannte Hrefs mit `404`):

```bash
curl -X REPORT -u ios-demo:generated-password \
  -H "Content-Type: application/xml" \
  --data '<C:addressbook-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav"><D:prop><D:getetag/><C:address-data/></D:prop><D:href>/carddav/demo/default/{contact_id}.vcf</D:href></C:addressbook-multiget>' \
  http://localhost:3000/carddav/demo/default/
```

`addressbook-query` liefert alle Kontakte (Filter werden ignoriert); ein `REPORT` ohne Body
wird genauso behandelt:

```bash
curl -X REPORT -u ios-demo:generated-password \
  -H "Content-Type: application/xml" \
  --data '<C:addressbook-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav"><D:prop><D:getetag/><C:address-data/></D:prop></C:addressbook-query>' \
  http://localhost:3000/carddav/demo/default/
```

### Ende-zu-Ende-Test

Der Test `ios_discovery_and_sync_flow` spielt die Request-Folge der iOS-Kontakte-App
gegen eine echte PostgreSQL-Datenbank nach (Discovery, Principal, Home, `getctag`,
ETags, `addressbook-multiget`) und prüft Änderungserkennung, Mandantentrennung und
Read-only. Ohne `GALCARD_TEST_DATABASE_URL` wird er übersprungen. Nur gegen eine
Wegwerf-Datenbank ausführen:

```bash
GALCARD_TEST_DATABASE_URL=postgres://galcard:galcard@127.0.0.1:5432/galcard \
  cargo test -p api ios_discovery_and_sync_flow
```

## Infrastruktur

MVP benötigt:

```text
Linux Server
Docker oder native Rust Runtime
PostgreSQL
öffentliche HTTPS URL für iOS Tests
Microsoft 365 Tenant mit Admin Consent
```

### Reverse Proxy

Für den Docker-Betrieb ist Caddy bereits enthalten (`docker compose --profile https`,
siehe [A7](#a7-https-mit-eigener-domain-für-iphone-und-ipad)). Allgemein empfohlen sind Caddy, nginx oder Traefik für:

- TLS-Terminierung.
- Forwarded Headers.
- kleine Request Body Limits.
- nur notwendige Ports öffnen.
- Weiterreichen der Client-IP in `X-Forwarded-For` (bei galcard dann
  `TRUST_FORWARDED_FOR=true` setzen, siehe [Rate Limiting](#rate-limiting)).

### Rate Limiting

galcard begrenzt Anfragen **pro Client-IP** (Token Bucket, Standard: 100 Anfragen
auf einmal, danach 20 pro Sekunde; IPv6 pro /64-Netz). Zusätzlich zählt galcard
fehlgeschlagene Anmeldungen (falsches CardDAV-Passwort oder falsches Admin-Token,
also `401` trotz mitgeschickter Zugangsdaten): Nach 10 Fehlversuchen innerhalb von
15 Minuten ist die IP bis zum Ende dieses Zeitfensters gesperrt. Die normale
`401`-Aufforderung ohne Zugangsdaten, mit der jeder CardDAV-Client beginnt, zählt
nicht. Abgelehnte Anfragen erhalten `429 Too Many Requests` mit `Retry-After`;
`/health` ist ausgenommen. Werte siehe [Konfiguration](#konfiguration).

Ohne `TRUST_FORWARDED_FOR=true` gilt die Adresse der TCP-Verbindung. Hinter einem
Reverse Proxy wäre das für alle Clients die Proxy-Adresse, also ein gemeinsames
Limit und eine gemeinsame Sperre. Mit `TRUST_FORWARDED_FOR=true` nutzt galcard den
letzten Eintrag in `X-Forwarded-For` (den der Proxy selbst anhängt), aber nur, wenn
die Verbindung von einer Loopback- oder privaten Adresse kommt.

Hinweis: Viele Geräte hinter einem gemeinsamen Firmen-NAT teilen sich eine IP und
damit Limit und Sperre. Bei Bedarf `RATE_LIMIT_*` bzw. `AUTH_FAILURE_LIMIT` erhöhen.
Die Logs enthalten bei einer Sperre keine IP-Adresse.

## Datenschutzgrenzen

- galcard speichert GAL-Daten lokal in PostgreSQL.
- galcard ist read-only gegenüber iOS und schreibt nicht nach Microsoft 365 zurück.
- galcard liest keine E-Mails, Kalender, Teams Chats oder Dateien.
- Opt-Out/Suppression speichert keine Klartext-E-Mail, sondern HMAC-SHA256.
- HMAC ist Pseudonymisierung, keine vollständige Anonymisierung.
- Logs sollen keine personenbezogenen Kontaktinformationen enthalten.
- Fotos sind im MVP deaktiviert.
- Audit-Metadaten dürfen keine E-Mail-Adressen, Telefonnummern, Tokens oder vCards enthalten.

## Security Hinweise

- Admin API nutzt im MVP ein statisches Bearer Token aus `ADMIN_API_TOKEN`.
- `ADMIN_API_TOKEN` und `SUPPRESSION_SECRET` müssen jeweils mindestens 32 Zeichen lang sein.
- Token- und Passwortvergleiche erfolgen in konstanter Zeit (kein Timing-Leak).
- CardDAV nutzt Basic Auth mit lokalen App-Passwörtern.
- Passwörter werden nur als Argon2id Hash gespeichert.
- Damit nicht jede CardDAV-Anfrage Argon2 rechnet, merkt sich der Dienst erfolgreiche
  Prüfungen bis zu 5 Minuten im Arbeitsspeicher (höchstens 10.000 Einträge). Schlüssel
  ist ein HMAC-SHA256 über Benutzer-ID, gespeicherten Passwort-Hash und Passwort mit
  einem zufälligen, nur im Prozess gehaltenen Schlüssel – kein Klartextpasswort. Passwort-Rotation
  und Deaktivierung wirken trotzdem sofort, weil Benutzer und aktueller Hash bei jeder
  Anfrage aus der Datenbank gelesen werden. Fehlversuche werden nie gecacht.
- App-Passwörter werden nur bei Erstellung oder Rotation im Klartext angezeigt.
- `SUPPRESSION_SECRET` muss stabil und geheim bleiben; ein Wechsel erzeugt andere HMAC-Werte.
- Produktiv müssen Tokens und Secrets verschlüsselt gespeichert werden.
- Produktiv ist HTTPS zwingend erforderlich.

## Nicht im MVP enthalten

- vollständiges SaaS Admin Portal
- Billing
- LDAP/LDAPS OnPrem Connector
- Exchange OnPrem
- EWS
- Kontaktfotos
- Schreibzugriff per CardDAV
- Benutzer-Self-Service-Portal
- automatische MDM-Profilgenerierung
- vollständige CalDAV/WebDAV Suite
- vollständige Microsoft OAuth Admin Consent UI

## Roadmap

### 0.1 MVP

- Microsoft Graph Full Sync
- PostgreSQL Cache
- Read-only CardDAV
- Basic Auth CardDAV User
- Privacy Suppression HMAC

### 0.2

- Delta Sync
- Gruppenfilter
- Feldfilter pro Tenant
- MDM Profil Generator
- bessere iOS Kompatibilitätstests

### 0.3

- Admin Web UI
- Microsoft Admin Consent Flow
- Token Verschlüsselung produktiv
- Tenant Self-Service

### 0.4

- OnPrem LDAP Connector
- Exchange Hybrid Szenarien
- Audit Dashboard
- Lösch- und Exportfunktionen

### 1.0

- SaaS-fähig
- Produktiver Betrieb
- AVV/DSGVO Dokumentation
- Regionale Datenhaltung

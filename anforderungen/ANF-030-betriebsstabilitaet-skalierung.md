# ANF-030: Betriebsstabilität und Skalierung

| Feld          | Wert                                              |
|---------------|---------------------------------------------------|
| **Nummer**    | ANF-030                                           |
| **Status**    | In Umsetzung                                      |
| **Priorität** | Muss                                              |
| **Typ**       | Nicht-funktional                                  |
| **Modul**     | Betrieb                                           |
| **Autor**     | Hatem Ben Belgacem                                |
| **Erstellt**  | 2026-11-30                                        |
| **Geändert**  | 2026-11-30                                        |

## 1. Beschreibung

Das ERP läuft heute stabil mit wenigen Mandanten auf **einer** Server-Instanz (ANF-008, ANF-026). Eine
Prüfung des Aufbaus hat gezeigt: Die Fachlogik ist sauber getrennt, aber einige Annahmen im **Betrieb**
setzen dem Wachstum Grenzen:

| Befund | Stelle | Folge |
|--------|--------|-------|
| Das Passwort der Rolle `uniqwork_erp` wird bei jedem Start neu gesetzt | `src/db.rs` (`connect`) | Nur eine Instanz möglich; bei jeder Bereitstellung kann die alte Instanz kurz keine Verbindungen mehr öffnen |
| Portal-Pool mit 5 Verbindungen für die Sitzungsprüfung jeder Anfrage | `src/db.rs` | Erster Engpass bei mehr gleichzeitigen Benutzern |
| 3 Verbindungen je Mandant, Anzahl der Pools ohne Obergrenze | `TenantPools` in `src/db.rs` | Ab ca. 30 aktiven Mandanten ist das Verbindungslimit von PostgreSQL (meist 100) erreicht |
| Migrationen aller Mandanten beim Start nacheinander; ein Fehler beendet den Start | `provision::startup` | Startzeit wächst mit jedem Mandanten; ein defekter Mandant legt alle lahm |
| Zwei Datenbankabfragen in der Middleware vor jeder Anfrage | `auth/middleware.rs` | Zusätzliche Last und Wartezeit bei jeder Server-Funktion |
| Keine automatische Prüfung (`fmt`, `clippy`, Tests) bei Änderungen | – | Fehler gelangen unbemerkt auf `main` und damit auf Railway |
| Keine Tests gegen eine echte Datenbank; SQL wird erst zur Laufzeit geprüft | `repository.rs` aller Module | SQL-Fehler fallen erst im Betrieb auf |
| Kein Endpunkt für die Zustandsprüfung, kein geordnetes Herunterfahren | `src/main.rs` | Railway erkennt nicht, wann der Server bereit ist; laufende Anfragen brechen ab |
| Keine Zeitlimits für Anfragen und SQL-Befehle | `src/main.rs`, Pools | Eine lange Abfrage belegt eine der wenigen Verbindungen des Mandanten |
| Protokoll ohne Anfrage-Kennung, Dauer und Statuscode | `leptos::logging` | Fehler im Betrieb lassen sich schwer nachverfolgen |
| Antworten werden nicht komprimiert | `src/main.rs` | Langsamer erster Seitenaufbau (grosse WebAssembly-Datei) |

Diese Anforderung beseitigt die Befunde in **drei Stufen**. Jede Stufe ist für sich nutzbar und kann
einzeln freigegeben werden:

1. **Absichern:** automatische Prüfung, Zustandsprüfung, geordnetes Herunterfahren, einstellbare Pools.
2. **Mehrere Instanzen ermöglichen:** festes Passwort der ERP-Rolle, robuster Start, Zwischenspeicher
   in der Middleware.
3. **Beobachten und begrenzen:** Protokoll, Zeitlimits, Komprimierung, Tests gegen die Datenbank.

```
               Railway (1 … n Instanzen)
  Anfrage ──► Komprimierung ─► Zeitlimit ─► Protokoll (Anfrage-Kennung) ─► Zugangsschutz
                                                                                 │ Zwischenspeicher
                                                                                 ▼ (Sitzung, Benutzer)
                                                              Portal-Pool ◄──────┴──────► Mandanten-Pools
                                                                   │      Obergrenze gesamt      │
                                                                   ▼                             ▼
                                                              PostgreSQL (statement_timeout je Rolle)
  /gesund ──► „bereit“ erst nach Start und Migrationen
```

## 2. Benutzergeschichte

> Als **Betreiber** möchte ich **das ERP mit mehreren Instanzen und vielen Mandanten betreiben**, damit
> **es bei wachsender Nutzung schnell und erreichbar bleibt**.

> Als **Entwickler** möchte ich **dass jede Änderung automatisch geprüft wird**, damit **keine Fehler
> unbemerkt in den Betrieb gelangen**.

> Als **Benutzer** möchte ich **dass das ERP auch während einer Bereitstellung weiterläuft**, damit
> **meine Eingaben nicht verloren gehen**.

## 3. Akzeptanzkriterien

### Stufe 1 – Absichern

**Automatische Prüfung**
- [ ] **AK-1:** Gegeben ein Pull Request oder ein neuer Stand auf `main`, dann läuft auf GitHub Actions
  automatisch: `cargo fmt --check`, `cargo clippy --features ssr` (mit `RUSTFLAGS="--cfg erase_components"`),
  `cargo clippy --lib --features hydrate --target wasm32-unknown-unknown` und `cargo test --features ssr`.
  Die Datei liegt unter `.github/workflows/`.
- [ ] **AK-2:** Clippy-Warnungen gelten in der automatischen Prüfung als Fehler (`-D warnings`).
- [ ] **AK-3:** Die Abhängigkeiten werden zwischengespeichert, sodass ein Lauf ohne geänderte
  `Cargo.lock` deutlich schneller ist als der erste.

**Zustandsprüfung**
- [x] **AK-4:** Es gibt den Endpunkt `GET /gesund`. Er ist ohne Anmeldung erreichbar und gibt keine
  vertraulichen Angaben preis.
- [x] **AK-5:** `/gesund` antwortet mit `200`, wenn der Server gestartet ist und die Portal-Datenbank mit
  `SELECT 1` antwortet; sonst mit `503`.
- [ ] **AK-6:** In `railway.toml` ist `/gesund` als `healthcheckPath` eingetragen. Railway leitet erst
  Anfragen an eine neue Instanz, wenn sie bereit ist.

**Geordnetes Herunterfahren**
- [x] **AK-7:** Gegeben ein laufender Server, wenn er das Signal `SIGTERM` (Railway) oder `Ctrl+C` erhält,
  dann nimmt er keine neuen Verbindungen mehr an, beendet laufende Anfragen (höchstens 30 Sekunden) und
  schliesst danach die Datenbank-Pools.
- [x] **AK-8:** Eine laufende Erstellung einer Mandanten-Datenbank (ANF-026) wird beim Herunterfahren
  abgewartet oder beim nächsten Start wie bisher aufgeräumt (ANF-026 AK-24).
  *Umsetzung:* Die Anfrage „Datenbank erstellen“ wird wie jede laufende Anfrage höchstens 30 s abgewartet. Während
  der Erstellung hält der Server eine Sperre in der Portal-Datenbank; ein anderer startender Server räumt nur
  Erstellungen auf, deren Sperre nicht mehr gehalten wird.

**Einstellbare Verbindungs-Pools**
- [x] **AK-9:** Die Grösse der Pools ist über Umgebungsvariablen einstellbar: `POOL_PORTAL_MAX`
  (Vorgabe 10) und `POOL_MANDANT_MAX` (Vorgabe 3). Ungültige Werte führen zur Vorgabe und zu einer
  Warnung im Protokoll.
- [x] **AK-10:** Wartet eine Anfrage länger als `POOL_WARTEZEIT_SEKUNDEN` (Vorgabe 5) auf eine Verbindung,
  bricht sie mit einer verständlichen Meldung ab („Der Server ist gerade ausgelastet. Bitte erneut
  versuchen.“) statt bis zu 30 Sekunden zu hängen.
- [x] **AK-11:** Die Summe aller Mandanten-Verbindungen ist durch `POOL_GESAMT_MAX` (Vorgabe 60) begrenzt.
  Ist die Grenze erreicht, werden die Pools der am längsten unbenutzten Mandanten geschlossen, bevor ein
  neuer Pool entsteht.

### Stufe 2 – Mehrere Instanzen ermöglichen

**Festes Passwort der ERP-Rolle**
- [x] **AK-12:** Gegeben die Umgebungsvariable `ERP_ROLLE_PASSWORT`, dann verwendet der Server dieses
  Passwort für die Rolle `uniqwork_erp` und ändert es beim Start **nicht**. Mehrere Instanzen können
  gleichzeitig laufen. *Umsetzung:* Erlaubt sind mindestens 32 Zeichen aus Buchstaben, Ziffern, `-` und `_`
  (das Passwort steht im SQL-Text von `ALTER ROLE`); ein ungültiger Wert beendet den Start mit einer Meldung ohne
  das Passwort. Der Start setzt die Rolle auf genau dieses Passwort (gleicher Wert, keine Änderung).
- [x] **AK-13:** Fehlt `ERP_ROLLE_PASSWORT`, verhält sich der Server wie bisher (neues Zufallspasswort,
  nur eine Instanz) und meldet das beim Start als Warnung im Protokoll. Die lokale Entwicklung bleibt
  ohne zusätzliche Einstellung lauffähig.
- [x] **AK-14:** Das Passwort erscheint nie im Protokoll, im Code oder im Projektarchiv.
- [x] **AK-15:** In `railway.toml` bzw. in der Beschreibung des Betriebs (`CLAUDE.md`, `system-design.md`)
  ist festgehalten, wann mehr als eine Instanz erlaubt ist.

**Robuster Start**
- [x] **AK-16:** Beim Start werden die Migrationen der Mandanten **gleichzeitig** ausgeführt, höchstens
  `MIGRATION_PARALLEL` (Vorgabe 4) auf einmal.
- [x] **AK-17:** Schlägt die Migration eines Mandanten fehl, startet der Server trotzdem. Der Mandant
  erhält den Status „gesperrt“ mit der Fehlermeldung; seine Benutzer sehen im Portal (ANF-026) den Hinweis,
  dass der Mandant vorübergehend nicht verfügbar ist. Alle anderen Mandanten arbeiten normal.
- [x] **AK-18:** Ein gesperrter Mandant wird beim nächsten Start erneut migriert und bei Erfolg wieder
  „bereit“.
- [x] **AK-19:** Starten mehrere Instanzen gleichzeitig, läuft die Migration einer Datenbank trotzdem nur
  einmal (Sperre über `pg_advisory_lock`, wie sie sqlx bereits verwendet, für alle Schritte inklusive
  Rechtevergabe).
- [x] **AK-20:** Die Portal-Datenbank muss für den Start weiterhin erreichbar sein; ohne sie beendet sich
  der Server mit einer klaren Meldung (wie bisher).

**Zwischenspeicher in der Middleware**
- [x] **AK-21:** Die Kennung des Benutzers in der Mandanten-Datenbank (`benutzer_id`) wird je Zugang und
  Mandant höchstens 60 Sekunden zwischengespeichert. Innerhalb dieser Zeit braucht eine Anfrage keine
  Abfrage in der Mandanten-Datenbank.
- [x] **AK-22:** Abmelden, Passwort ändern und das Sperren eines Zugangs wirken weiterhin **sofort**: Die
  Sitzung selbst wird nicht zwischengespeichert, oder der Eintrag wird bei diesen Aktionen entfernt.
- [x] **AK-23:** Der Zwischenspeicher hat eine feste Obergrenze an Einträgen und wächst nicht unbegrenzt.

### Stufe 3 – Beobachten und begrenzen

**Protokoll**
- [x] **AK-24:** Jede Anfrage erhält eine Anfrage-Kennung. Sie steht in der Antwort-Kopfzeile
  `x-request-id` und in jeder Protokollzeile dieser Anfrage.
- [x] **AK-25:** Pro Anfrage wird eine Zeile mit Methode, Pfad (ohne Abfrage-Parameter), Statuscode,
  Dauer in Millisekunden und Mandant (Kennung, nicht Firmenname) protokolliert. Sitzungs-Merkmale,
  Passwörter und Formularinhalte erscheinen nie im Protokoll.
- [x] **AK-26:** Die Ausführlichkeit ist über `RUST_LOG` einstellbar (Vorgabe `info`). Auf Railway kann das
  Protokoll im JSON-Format ausgegeben werden (`PROTOKOLL_FORMAT=json`).
- [x] **AK-27:** Bestehende Ausgaben über `leptos::logging` werden auf dasselbe Protokoll umgestellt.

**Zeitlimits**
- [x] **AK-28:** Eine Anfrage, die länger als 30 Sekunden dauert, wird mit `503` und einer verständlichen
  Meldung beendet. Ausgenommen sind ausdrücklich lange Vorgänge (Erstellen einer Mandanten-Datenbank,
  CSV-Download der Auswertungen).
- [x] **AK-29:** Für die Rolle `uniqwork_erp` gilt ein `statement_timeout` von 15 Sekunden. Ein zu langer
  SQL-Befehl wird abgebrochen und als „Die Abfrage hat zu lange gedauert.“ gemeldet; die Verbindung ist
  danach wieder frei.

**Komprimierung**
- [x] **AK-30:** Antworten (HTML, CSS, JavaScript, WebAssembly, JSON) werden mit gzip oder brotli
  komprimiert, wenn der Browser es anbietet. Die übertragene Grösse der WebAssembly-Datei ist messbar
  kleiner als vorher (Wert vorher/nachher in `task.md` festhalten).
  *Messung 2026-11-30* (über den Server, Profil `wasm-release`, WebAssembly vor `wasm-bindgen`):
  ohne Komprimierung 15 336 284 B, gzip 2 087 441 B, brotli 2 044 824 B (rund 87 % kleiner).
- [x] **AK-31:** Dateien unter `/pkg/` werden mit einer langen Gültigkeit im Browser zwischengespeichert,
  wenn ihr Name sich bei jeder Änderung ändert; sonst mit `no-cache` und Prüfung über `ETag`.
  *Umsetzung:* Die Namen bleiben gleich (`uniqwork.wasm`, `uniqwork.css`), deshalb `no-cache`. Die Prüfung läuft
  über `Last-Modified`/`If-Modified-Since` (Antwort `304`), weil `ServeDir` kein `ETag` setzt. `/pkg/…` wird dafür
  direkt mit `ServeDir` ausgeliefert: Die Rückfallroute von Leptos gibt `If-Modified-Since` nicht weiter.

**Tests gegen die Datenbank**
- [x] **AK-32:** Es gibt Integrationstests mit `#[sqlx::test]`, die gegen eine echte PostgreSQL-Datenbank
  laufen (alle Migrationen aus `migrations/` angewendet). Mindestens je Modul eine Liste, ein Anlegen und
  ein Löschen mit Fremdschlüssel-Fehler.
  *Umsetzung:* statt `#[sqlx::test]` eine eigene Hilfe (`tests/common`), die je Test eine frisch migrierte Datenbank
  anlegt und wieder löscht. `#[sqlx::test]` bricht ohne `DATABASE_URL` ab und würde die Entwicklungsdatenbank aus
  `.env` verwenden. Abgedeckt: Adressen, Projekte, Einkauf, Benutzer, Aufgaben, Kontenplan (`tests/datenbank_module.rs`).
- [x] **AK-33:** Die automatische Prüfung (AK-1) startet dafür einen PostgreSQL-Dienst. Lokal laufen die
  Integrationstests nur, wenn `DATABASE_URL` gesetzt ist; `cargo test --features ssr` ohne Datenbank
  bleibt grün. *Umsetzung:* Variable `TEST_DATABASE_URL` statt `DATABASE_URL`, damit kein Test aus Versehen die
  Entwicklungsdatenbank verändert (der Test der Mandanten-Einrichtung setzt das Passwort der ERP-Rolle).
- [x] **AK-34:** Ein Test prüft die Mandanten-Einrichtung (ANF-026): Datenbank anlegen, migrieren,
  Rechte der Rolle `uniqwork_erp`, Daten lesen und schreiben, Tabelle anlegen verboten.
  *Umsetzung:* `tests/datenbank_mandanten.rs` prüft zusätzlich `TRUNCATE` und `_sqlx_migrations` (verboten),
  `statement_timeout` (AK-29), das Sperren und Freigeben beim Start (AK-17, AK-18), zwei gleichzeitige Starts
  (AK-19) und die Sperre einer laufenden Erstellung (AK-8).

**Lasttest**
- [x] **AK-35:** Mit einem einfachen Lasttest (z. B. `oha` oder `k6`, Skript im Projektarchiv) werden
  50 gleichzeitige Benutzer auf 10 Mandanten simuliert (Liste der Adressen und Projekte öffnen). Die
  Antwortzeit im 95. Perzentil liegt unter 500 ms, es gibt keine Fehler. Ergebnis in `task.md` festhalten.
  *Ergebnis 2026-11-30* (`lasttest/lasttest.sh`, Release-Build, PostgreSQL 16 lokal, 4 Prozessorkerne, 30 s):
  24 054 Anfragen, 0 Fehler, p95 je Lauf 71–138 ms. Beim Kaltstart dauert der erste Verbindungsaufbau der
  Mandanten-Pools 2–4 s (Anmeldung der Rolle bei PostgreSQL); danach werden die Verbindungen wiederverwendet.

## 4. Daten / Felder

Neue Umgebungsvariablen (alle optional, Vorgaben in Klammern):

| Variable | Typ | Pflicht | Bemerkung |
|----------|-----|---------|-----------|
| `ERP_ROLLE_PASSWORT` | Text | Nein (auf Railway: ja) | Festes Passwort der Rolle `uniqwork_erp` (AK-12); als Geheimnis in Railway hinterlegen |
| `POOL_PORTAL_MAX` | Zahl | Nein (10) | Verbindungen zur Portal-Datenbank (AK-9) |
| `POOL_MANDANT_MAX` | Zahl | Nein (3) | Verbindungen je Mandant (AK-9) |
| `POOL_GESAMT_MAX` | Zahl | Nein (60) | Obergrenze aller Mandanten-Verbindungen (AK-11) |
| `POOL_WARTEZEIT_SEKUNDEN` | Zahl | Nein (5) | Wartezeit auf eine freie Verbindung (AK-10) |
| `MIGRATION_PARALLEL` | Zahl | Nein (4) | Gleichzeitige Migrationen beim Start (AK-16) |
| `PROTOKOLL_FORMAT` | `text` / `json` | Nein (`text`) | Format des Protokolls (AK-26) |

Portal-Datenbank (neue Migration in `migrations_portal/`):

| Feld | Typ | Pflicht | Bemerkung |
|------|-----|---------|-----------|
| `mandant.status` | Text | Ja | Neuer Wert `gesperrt` (AK-17) |
| `mandant.fehlermeldung` | Text | Nein | Letzte Fehlermeldung der Migration (AK-17) |

## 5. Abhängigkeiten

- Hängt ab von: ANF-007 (Anmeldung), ANF-008 (Docker und Railway), ANF-026 (Mandanten-Datenbanken)
- Wird benötigt von: Betrieb mit mehreren Kunden; ANF-021 AK-10 (Laufzeit der Auswertungen)

## 6. Nicht im Umfang

- Verbindungs-Pooler vor PostgreSQL (z. B. PgBouncer). Wird nötig, wenn die Obergrenze aus AK-11 nicht
  mehr reicht; dafür eine eigene Anforderung.
- Mandanten auf mehrere PostgreSQL-Dienste verteilen.
- Messwerte-Endpunkt (z. B. Prometheus) und Alarmierung.
- Begrenzung der Anfragen je IP-Adresse (über die bestehende Sperre bei Fehlversuchen hinaus).
- Datensicherung und Wiederherstellung je Mandant (eigene Anforderung, siehe offene Fragen).
- Schnellere Suche mit `pg_trgm`-Index und seitenweises Lesen in Aufgaben und Geländeplan: erst bei
  messbarem Bedarf, je Modul in dessen Anforderung.

## 7. Offene Fragen

- [ ] Wie viele Mandanten und gleichzeitige Benutzer sind im ersten Jahr zu erwarten? Davon hängen die
  Vorgaben in Abschnitt 4 ab. (Umgesetzt mit den Vorgaben aus Abschnitt 4; über Umgebungsvariablen anpassbar.)
- [ ] Welches Verbindungslimit hat der PostgreSQL-Dienst auf Railway (`max_connections`)?
- [ ] Soll `ERP_ROLLE_PASSWORT` auf Railway Pflicht sein (Start verweigern, wenn `LEPTOS_ENV=PROD` und es
  fehlt)? (Umgesetzt wie AK-13: freiwillig, mit Warnung im Protokoll.)
- [ ] Wie werden die Mandanten-Datenbanken gesichert und einzeln wiederhergestellt? (eigene Anforderung)
- [ ] Ist ein Lasttest gegen die Railway-Umgebung erlaubt, oder nur lokal?
- [ ] Reihenfolge: Stufe 1 sofort, Stufen 2 und 3 vor dem ersten zahlenden Kunden?

## 8. Änderungshistorie

| Datum      | Autor | Änderung        |
|------------|-------|-----------------|
| 2026-11-30 | Hatem Ben Belgacem | Erstellt nach Prüfung des Aufbaus auf Stabilität und Skalierbarkeit |
| 2026-11-30 | Hatem Ben Belgacem | Umgesetzt (Stufen 1 bis 3); Abweichungen bei AK-8, AK-11, AK-12, AK-31 bis AK-34 im Text vermerkt |

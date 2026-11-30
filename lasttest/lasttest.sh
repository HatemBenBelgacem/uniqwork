#!/usr/bin/env bash
# ANF-030 AK-35: Lasttest – 50 gleichzeitige Benutzer auf 10 Mandanten (Adress- und Projektliste öffnen).
#
# Voraussetzungen:
#   - laufender Server (z. B. `cargo leptos watch` oder Docker-Image) mit gesetztem ERP_ROLLE_PASSWORT
#   - dieselben Variablen in dieser Shell: DATABASE_URL (bzw. PORTAL_DATABASE_URL), ERP_ROLLE_PASSWORT
#   - Werkzeug `oha` (cargo install oha) und python3
#
# Aufruf:  lasttest/lasttest.sh [Webadresse] [Dauer]
#          lasttest/lasttest.sh http://127.0.0.1:3002 30s
#
# Nie gegen den Betrieb ausführen: Das Skript legt Zugänge und Datenbanken an und entfernt sie danach.
set -euo pipefail

BASIS="${1:-http://127.0.0.1:3002}"
DAUER="${2:-30s}"
MANDANTEN="${LASTTEST_MANDANTEN:-10}"
ZIEL_P95_MS=500
ORDNER="$(mktemp -d)"
export LASTTEST_MANDANTEN="$MANDANTEN" LASTTEST_AUSGABE="$ORDNER/sitzungen.txt"
HIER="$(cd "$(dirname "$0")/.." && pwd)"
# Wie im Dockerfile (Linux); sonst wird bei jedem Aufruf neu übersetzt
export RUSTFLAGS="${RUSTFLAGS:---cfg erase_components}"

aufraeumen() {
  (cd "$HIER" && cargo test --features ssr --test lasttest -- --ignored lasttest_aufraeumen --nocapture) || true
  if [ -n "${LASTTEST_BEHALTEN:-}" ]; then echo "Ergebnisse in $ORDNER"; else rm -rf "$ORDNER"; fi
}
trap aufraeumen EXIT

command -v oha >/dev/null || { echo "oha fehlt: cargo install oha"; exit 1; }
curl -fsS "$BASIS/gesund" >/dev/null || { echo "Server unter $BASIS nicht bereit"; exit 1; }

echo "== Vorbereiten: $MANDANTEN Mandanten mit Testdaten"
(cd "$HIER" && cargo test --features ssr --test lasttest -- --ignored lasttest_vorbereiten --nocapture)
PFAD_ADRESSEN="$(cat "$LASTTEST_AUSGABE.pfad")"

echo "== Last: je Mandant 5 gleichzeitige Benutzer, $DAUER"
i=0
while read -r COOKIE; do
  [ -z "$COOKIE" ] && continue
  # 2 Benutzer öffnen die Adressliste, 2 die Projektliste (ganze Seite), 1 blättert in den Adressen
  oha -z "$DAUER" -w -c 2 --no-tui --output-format json -H "Cookie: $COOKIE" \
    "$BASIS/adressen" > "$ORDNER/m$i-adressen.json" &
  oha -z "$DAUER" -w -c 2 --no-tui --output-format json -H "Cookie: $COOKIE" \
    "$BASIS/projekte" > "$ORDNER/m$i-projekte.json" &
  oha -z "$DAUER" -w -c 1 --no-tui --output-format json -H "Cookie: $COOKIE" -m POST \
    -T "application/x-www-form-urlencoded" -d "suche=&sortierung=name&richtung=auf&seite=2" \
    "$BASIS$PFAD_ADRESSEN" > "$ORDNER/m$i-api.json" &
  i=$((i + 1))
done < "$LASTTEST_AUSGABE"
wait

echo "== Ergebnis"
python3 - "$ORDNER" "$ZIEL_P95_MS" <<'PY'
import json, pathlib, sys
ordner, ziel = pathlib.Path(sys.argv[1]), float(sys.argv[2])
anfragen = fehler = 0
p95 = []
for f in sorted(ordner.glob("m*.json")):
    d = json.loads(f.read_text())
    codes = {int(k): v for k, v in d.get("statusCodeDistribution", {}).items()}
    n = sum(codes.values())
    anfragen += n
    fehler += sum(v for k, v in codes.items() if k >= 400) + sum(d.get("errorDistribution", {}).values())
    p95.append(d["latencyPercentiles"]["p95"] * 1000)
schlechtester = max(p95) if p95 else float("nan")
print(f"Anfragen: {anfragen}, Fehler: {fehler}")
arten = {}
for f in ordner.glob("m*.json"):
    d = json.loads(f.read_text())
    for k, v in d.get("statusCodeDistribution", {}).items():
        if int(k) >= 400:
            arten[f"HTTP {k}"] = arten.get(f"HTTP {k}", 0) + v
    for k, v in d.get("errorDistribution", {}).items():
        arten[k] = arten.get(k, 0) + v
for k, v in sorted(arten.items()):
    print(f"  {k}: {v}")
print(f"p95 je Lauf: min {min(p95):.0f} ms, max {schlechtester:.0f} ms (Ziel < {ziel:.0f} ms)")
ok = fehler == 0 and schlechtester < ziel
print("BESTANDEN" if ok else "NICHT BESTANDEN")
sys.exit(0 if ok else 1)
PY

# merge-tracks

**merge-tracks** ist ein in Rust entwickeltes Werkzeug für **Ubuntu 26.04 LTS (64-bit, Wayland)**, mit dem einzelne Hörbuch-MP3-Dateien (`track{i}.mp3`) automatisiert und kontextsensibel zu einem fertigen Kapitel-Track zusammengeführt werden – inklusive natürlicher Pausen **zwischen und innerhalb** der MP3-Dateien, eingebettetem Cover-Art und vollständigen ID3v2.3-Metadaten.

> **Projektstatus:** Milestones **M1** (T1–T3: [Issue #3](https://github.com/longliveenduro/merge-tracks/issues/3), [Issue #4](https://github.com/longliveenduro/merge-tracks/issues/4), [Issue #5](https://github.com/longliveenduro/merge-tracks/issues/5)), **M2** (T4–T6: [Issue #6](https://github.com/longliveenduro/merge-tracks/issues/6), [Issue #7](https://github.com/longliveenduro/merge-tracks/issues/7), [Issue #8](https://github.com/longliveenduro/merge-tracks/issues/8)), **M3** (T7–T8: [Issue #9](https://github.com/longliveenduro/merge-tracks/issues/9), [Issue #10](https://github.com/longliveenduro/merge-tracks/issues/10)) und **M4** (T9–T10: [Issue #11](https://github.com/longliveenduro/merge-tracks/issues/11), [Issue #12](https://github.com/longliveenduro/merge-tracks/issues/12) – End-to-End-Pipeline, `--dry-run`, `--auto`, interaktiver Review- & Editier-Modus, Plan-Import/Export) sind abgeschlossen. In Milestone **M5** sind das native Wayland-GUI-Grundgerüst mit GTK4, Libadwaita und Relm4 ([Issue #13](https://github.com/longliveenduro/merge-tracks/issues/13) / T11), die sichere API-Key-Speicherung im System-Keyring ([Issue #31](https://github.com/longliveenduro/merge-tracks/issues/31)), der interaktive GUI-Review-Editor mit Pausen-/Metadaten-Bearbeitung und `±3 s`-Audio-Vorschau ([Issue #14](https://github.com/longliveenduro/merge-tracks/issues/14) / T12) sowie die Ubuntu-26.04-Desktop-Integration, Benachrichtigungen und `.deb`-Paketierung ([Issue #15](https://github.com/longliveenduro/merge-tracks/issues/15) / T13) samt AppStream-Screenshots und GNOME-Software-Feinschliff ([Issue #38](https://github.com/longliveenduro/merge-tracks/issues/38)), dem automatisierten GitHub-Release-Workflow ([Issue #39](https://github.com/longliveenduro/merge-tracks/issues/39)), dem GUI-Markup-Bugfix ([Issue #47](https://github.com/longliveenduro/merge-tracks/issues/47)), Release `v0.2.0` ([Issue #49](https://github.com/longliveenduro/merge-tracks/issues/49)) sowie Supply-Chain-Build-Provenance-Attestations für Release-`.deb`-Pakete ([Issue #50](https://github.com/longliveenduro/merge-tracks/issues/50)) sowie Release `v0.2.1` inkl. Live-Verifikation der Build-Provenance-Attestation ([Issue #54](https://github.com/longliveenduro/merge-tracks/issues/54)), die Supply-Chain-Härtung der CI- und Release-Workflows mit Commit-SHA-Pinning und Dependabot ([Issue #55](https://github.com/longliveenduro/merge-tracks/issues/55)), die Aktivierung der Repository-weiten Schutzmaßnahmen (`sha_pinning_required`, Dependabot Vulnerability Alerts & Automated Security Updates, [Issue #58](https://github.com/longliveenduro/merge-tracks/issues/58)), die Versionsanzeige in GUI, About-Dialog und `--version` ([Issue #60](https://github.com/longliveenduro/merge-tracks/issues/60)) sowie der OAuth2-Loopback-Flow für private Google Docs ([Issue #16](https://github.com/longliveenduro/merge-tracks/issues/16) / T14a) samt nativer Wayland-GUI-Verwaltung ([Issue #64](https://github.com/longliveenduro/merge-tracks/issues/64) / T14a-GUI) und optionalem datensparsamerem Google-Docs-API-v1-Scope (`documents.readonly` inkl. Multi-Tab & Dokumenten > 10 MB, [Issue #65](https://github.com/longliveenduro/merge-tracks/issues/65) / T14a-DocsAPI) sowie der Buchtitel-Erkennung für mehrteilige Bücher inkl. Zieldateinamen ohne Buch-Untertitel und vollständigem `album`-Tag ([Issue #67](https://github.com/longliveenduro/merge-tracks/issues/67)), Release `v0.2.2`, das rotierende, redigierte Logfile inkl. „Log-Ordner öffnen“ ([Issue #70](https://github.com/longliveenduro/merge-tracks/issues/70)), die MSRV-Korrektur ([Issue #74](https://github.com/longliveenduro/merge-tracks/issues/74)), das Komplexitäts-Refactoring inkl. verschärfter CI-Gates (`lizard CCN <= 7`, `clippy.toml` `13 / 70 / 5`, [Issue #71](https://github.com/longliveenduro/merge-tracks/issues/71)), das anschließende vollständige Pinning von `rust-toolchain.toml`, MSRV, CI- und Release-Workflows auf Rust `1.101.0` samt `Cargo.lock`-Update und Nachschärfung von `clippy.toml` auf `11 / 68 / 5` ([Issue #76](https://github.com/longliveenduro/merge-tracks/issues/76)), die Release-Härtung mit Cargo `trim-paths = "object"` ([Issue #79](https://github.com/longliveenduro/merge-tracks/issues/79)), Release `v0.3.0` ([Issue #72](https://github.com/longliveenduro/merge-tracks/issues/72)) sowie die Major-Updates für `base64`, `getrandom`, `oo7`, `relm4`, `reqwest` und `sha2` ([Issue #80](https://github.com/longliveenduro/merge-tracks/issues/80)) umgesetzt. Als Nächstes stehen optionale weitere `LlmAnalyzer`-Backends ([Issue #62](https://github.com/longliveenduro/merge-tracks/issues/62) / T14b) an.

## Kernfunktionen (geplant)

- **Multimodale Audio- & Transcript-Analyse:** Analyse der MP3-Tracks zusammen mit dem zugehörigen Kapitel-Ausschnitt aus einem Google Doc oder einer lokalen Textdatei über die Gemini API (Files API + Structured JSON Output).
- **Austauschbares LLM-Backend:** Provider-agnostisches `LlmAnalyzer`-Trait für spätere Erweiterungen (weitere APIs oder lokales Alignment).
- **Konfigurierbare Prompt-Templates:** Das Standard-Prompt aus Issue #1 ist vollständig über Konfigurationsdateien (TOML), CLI-Flags und später die GUI anpassbar.
- **Exaktes Einrasten an Sprechpausen:** Lokale Audio-Inspektion (`ffprobe`) und Stille-Erkennung (`ffmpeg silencedetect`) rasten vom LLM vorgeschlagene Schnittpunkte exakt auf echte Stille-Täler ein; unsichere Stellen werden im Review markiert.
  Pausenwerte sind Gesamtpausen: Vorhandene Stille zählt mit, eingefügt wird nur der fehlende Rest.
- **Review- & Editier-Workflow + Vollautomatik:** Vor dem Rendern werden Track-Reihenfolge, interne/externe Pausen, ID3-Tags, Zieldateiname und der generierte `ffmpeg`-Befehl geprüft und bei Bedarf angepasst (`--auto` und `--dry-run` stehen ebenfalls bereit).
- **Generalisierte `ffmpeg`-Pipeline:** Beliebig viele Tracks und beliebig viele interne Schnittpunkte mit variablen Pausenlängen, Mikro-Fades gegen Klickgeräusche, `cover.png`/`cover.jpg` als `attached_pic`, `libmp3lame` (320 kbit/s, `-write_xing 0`, `-id3v2_version 3`) sowie automatischem Track-Offset (z. B. `n+1`, wenn ein Vorwort Track 1 belegt).
- **Architektur für CLI & Wayland-GUI:** Gemeinsame Rust-Core-Library (`merge-tracks-core`), schnelles CLI-MVP (`merge-tracks-cli`) und native Ubuntu-26.04-Wayland-GUI (`merge-tracks-gui` mit GTK4, Libadwaita und Relm4).

## Systemvoraussetzungen (Ubuntu 26.04 LTS, 64-bit, Wayland)

Basis (Core & CLI):

- `rustc` und `cargo` (Rust Edition 2024, gepinnt auf Rust `1.101.0` via `rust-toolchain.toml`, MSRV `1.101.0`; getestet auf Ubuntu 26.04 mit Rust `1.101.0`)
- `ffmpeg` und `ffprobe` mit `libmp3lame`-Unterstützung (Ubuntu 26.04 liefert FFmpeg `8.0.1`)
- API-Schlüssel für die Google Gemini API (über `GEMINI_API_KEY` oder sicher im System-Keyring via `oo7` / Freedesktop Secret Service & XDG Secret Portal – kein `libsecret-1-dev` erforderlich)

Zusätzlich für den Bau der nativen Wayland-GUI (`merge-tracks-gui`):

- `libgtk-4-dev`
- `libadwaita-1-dev`
- `pkg-config`

```bash
sudo apt-get update && sudo apt-get install -y ffmpeg libgtk-4-dev libadwaita-1-dev pkg-config
```

## Installation auf Ubuntu 26.04 LTS (.deb-Paket & GNOME-Starter)

Das kombinierte `.deb`-Paket **`merge-tracks`** enthält CLI (`/usr/bin/merge-tracks`), native Wayland-GUI (`/usr/bin/merge-tracks-gui`), `.desktop`-Starter, SVG-Icons (scalable & symbolic) sowie AppStream-Metadaten (Details in [`docs/PACKAGING.md`](docs/PACKAGING.md)).

### Fertiges Release herunterladen & prüfen (empfohlen)

Vorgebaute `.deb`-Pakete inklusive `.sha256`-Prüfsumme und GitHub Build-Provenance-Attestation (SLSA) stehen über die [GitHub Releases](https://github.com/longliveenduro/merge-tracks/releases) bereit (automatisch erzeugt per `.github/workflows/release.yml` bei neuen Versions-Tags):

```bash
sha256sum -c merge-tracks_<version>-1_amd64.deb.sha256
# Optional (benötigt GitHub CLI "gh"): kryptografische Build-Herkunft prüfen (ab v0.2.1)
gh attestation verify merge-tracks_<version>-1_amd64.deb -R longliveenduro/merge-tracks
sudo apt install ./merge-tracks_<version>-1_amd64.deb
```

*(Für eine strengere Prüfung inkl. `--signer-workflow` siehe [`docs/PACKAGING.md`](docs/PACKAGING.md#strengere-workflow-prüfung-optional).)*

### Über `.deb`-Paket lokal bauen & installieren

```bash
# Build-Abhängigkeiten & cargo-deb installieren
sudo apt-get update && sudo apt-get install -y ffmpeg libgtk-4-dev libadwaita-1-dev pkg-config desktop-file-utils appstream
cargo install cargo-deb

# Metadaten validieren, Release-Binaries bauen und .deb erzeugen
./scripts/build-deb.sh

# Paket inkl. Abhängigkeiten (ffmpeg, libgtk-4-1, libadwaita-1-0) & Empfehlungen (gnome-keyring) installieren
sudo apt install ./target/debian/merge-tracks_0.3.0-1_amd64.deb
```

*(Alternativ lässt sich das fertige `.deb`-Artefakt `merge-tracks-deb-ubuntu` direkt aus dem CI-Job `packaging` herunterladen.)*

### Benutzer-lokale Entwicklerinstallation (ohne `sudo`)

```bash
# Installiert CLI, GUI, .desktop-Datei, Icons & Metainfo nach ~/.local/
./scripts/install-desktop.sh

# Wieder entfernen
./scripts/uninstall-desktop.sh
```

Danach steht **merge-tracks** mit eigenem App-Icon direkt im GNOME-Anwendungsstarter und Dock unter Ubuntu 26.04 Wayland zur Verfügung; API-Schlüssel werden über den GNOME Keyring (`oo7` / Freedesktop Secret Service, Fallback `GEMINI_API_KEY`) verwaltet.

## Visuelle Vorschau (Ubuntu 26.04 Wayland)

| Tab „Vorbereitung“ | Tab „Review & Export“ |
|---|---|
| <picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/setup-dark.png"><source media="(prefers-color-scheme: light)" srcset="docs/screenshots/setup-light.png"><img alt="Tab Vorbereitung mit Audio-Ordner, Transcript und API-Key-Status" src="docs/screenshots/setup-light.png"></picture> | <picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/review-dark.png"><source media="(prefers-color-scheme: light)" srcset="docs/screenshots/review-light.png"><img alt="Tab Review &amp; Export mit Pausen, Warnungs-Badge und Vorschau" src="docs/screenshots/review-light.png"></picture> |
| Drop-Zone, Ordner-Vorschau, Transcript, Cover, Zielpfad und API-Key-Status | MergePlan-Übersicht, Warnungs-Badge, externe Pausen (`Original → Gesamt`) und Audio-Vorschau |

## GUI-Nutzung (Ubuntu 26.04 Wayland)

```bash
# Start mit API-Key aus der Umgebung
GEMINI_API_KEY=... cargo run -p merge-tracks-gui

# Start ohne Umgebungsvariable (liest aus System-Keyring; ansonsten optional im RAM-Sitzungsfeld eingeben)
cargo run -p merge-tracks-gui
```

- **API-Key-Verwaltung (System-Keyring):** Priorität ist `GEMINI_API_KEY` > GUI-Sitzungsfeld (nur RAM) > System-Keyring. Das Passwortfeld bleibt bei gespeichertem Key leer; über **„Im Keyring speichern“** wird eine Eingabe validiert, dauerhaft gespeichert und danach aus Feld und RAM geleert, über **„Aus Keyring löschen“** wird der Eintrag entfernt.
- **Google Docs OAuth2 (private Dokumente):** Öffentliche Google Docs und lokale Dateien benötigen keine Anmeldung. Im Tab **„Vorbereitung“ → „Google Docs OAuth2“** lassen sich passiver Keyring-Status (inkl. **„Entsperren“** bei gesperrtem Keyring), maskierte Client-ID, **Zugriffs-Scope** (`drive.readonly` Standard bis 10 MB oder `documents.readonly` für Google Docs API v1 & Dokumente > 10 MB) und Token-Status prüfen; Anmeldung über `client_secret_*.json` (nativer `xdg-desktop-portal`-Dialog, asynchroner Loopback-Flow mit **„Abbrechen“** und kopierbarer Login-URL bei Browser-Problemen), Re-Login ohne erneute Dateiauswahl (**„Erneut anmelden“**) und **„Abmelden“** (inkl. Bestätigung, Remote-Widerruf & Keyring-Löschung) laufen vollständig in der GUI (siehe [`docs/GOOGLE_OAUTH2.md`](docs/GOOGLE_OAUTH2.md)). Keine Speicherung in `last-inputs.toml`.
- **Pausen-Defaults:** Standard sind 1,5 s nach Titel/Kapitelansage, 0,9 s zwischen Abschnitten, 1,0 s zwischen Tracks, 1,5 s vor Bonus-Abschnitten sowie 0,3 s Minimum und 1,5 s Maximum. Änderungen im GUI werden sofort im Abschnitt `[pause_policy]` von `~/.config/merge-tracks/config.toml` gespeichert, überstehen Neustarts und Paket-Updates und gelten damit auch für die CLI. Kommentare und übrige Abschnitte bleiben erhalten, **„Zurücksetzen“** entfernt die gespeicherten Werte. Eine `.merge-tracks.toml` im Audio-Ordner hat weiterhin Vorrang.
- **Zuletzt verwendete Eingaben:** Audio-Ordner, Transcript, Cover, Zielordner und „Überschreiben“ werden sofort in `~/.local/state/merge-tracks/last-inputs.toml` (bzw. unter `$XDG_STATE_HOME`) gemerkt und beim nächsten Start wieder eingetragen. Nicht mehr vorhandene Ordner und Cover bleiben leer (mit Hinweis), das Transcript-Feld wird unverändert übernommen. Vom Ziel wird nur der Ordner gemerkt – sowohl über Neustarts hinweg als auch beim Wechsel des Audio-Ordners –, damit das nächste Kapitel nicht unter dem alten Dateinamen landet. Prompt-Template und Gemini-Modell werden wie die Pausen in `~/.config/merge-tracks/config.toml` gespeichert (gelten damit auch für die CLI; Standardwerte werden nicht eingetragen). Setzt die `.merge-tracks.toml` im Audio-Ordner Prompt oder Modell, gelten Änderungen daran nur für die Sitzung. API-Keys landen nie in diesen Dateien.
- **Drag & Drop:** Audio-Ordner, `track{i}.mp3`-Dateien (aus demselben Ordner), Cover-Bilder (`.png`/`.jpg`/`.jpeg`), Transcript-Dateien (`.txt`/`.md`) und gespeicherte `MergePlan`-Dateien (`.json`/`.toml`) direkt auf das Fenster ziehen.
- **Native Portal-Dialoge:** Ordner-, Transcript-, Cover-, Ausgabedatei- sowie Plan-Laden-/Speichern-Dialoge laufen nativ über `xdg-desktop-portal` (`gtk::FileDialog`).
- **Desktop-Benachrichtigungen:** Nach abgeschlossenem Export erscheint eine native GNOME-Benachrichtigung (inkl. Button **„Zielordner öffnen“**), sobald das Fenster nicht aktiv ist oder der Export mindestens **10 s** gedauert hat. Bei installierter `.desktop`-Datei oder in Sandboxen wird `gio::Notification` (XDG Notification Portal / `org.gtk.Notifications`) genutzt, bei direktem `cargo run` unter GNOME ohne Starter automatisch `notify-send`.
- **Zweistufiger Workflow & Review-Editor (T12):** „Analysieren“ (oder „Plan laden…“) wechselt automatisch in den Tab **„Review & Export“**. Dort lassen sich alle Tracks, externen Pausen und internen Schnittpunkte ein-/ausschalten, per Slider/SpinButton anpassen, feinjustieren (`−0,5`/`−0,1`/`+0,1`/`+0,5 s` + „Einrasten“ auf Stille-Täler), hinzufügen/löschen und per **Audio-Vorschau (±3 s mit simulierter Pause)** direkt vorhören. ID3v2.3-Felder (`title`, `album`, `artist`, `album_artist`, `description`, `track`), Zieldateiname und `cover.png`/`cover.jpg` sind direkt editierbar; jede Änderung wird sofort im `MergePlan` übernommen, re-validiert und aktualisiert die Live-`ffmpeg`-Vorschau. Nach dem Export öffnet ein Bestätigungsdialog auf Wunsch direkt den Zielordner.
- **Versionsanzeige & „Über merge-tracks“:** Die aktuelle Version steht dauerhaft in einer dezenten, klickbaren Fußzeile (`merge-tracks v…`) sowie im Primärmenü (`☰` → **„Über merge-tracks“**). Beide öffnen den nativen `AdwAboutDialog` mit Version, Lizenz, Projekt-/Issue-Links und kopierbaren Systeminfos; auf der Kommandozeile funktioniert `merge-tracks-gui --version` / `-V` auch ohne Display.
- **Protokolle:** `☰` → **„Log-Ordner öffnen“** zeigt die Logdatei, siehe [Protokolle](#protokolle-logfile--journalctl).

## CLI-Nutzung (MVP)

```bash
# Version anzeigen
cargo run -p merge-tracks-cli -- --version

# Gemini-API-Key sicher im System-Keyring verwalten (Priorität: GEMINI_API_KEY > System-Keyring)
cargo run -p merge-tracks-cli -- api-key set
echo "$GEMINI_API_KEY" | cargo run -p merge-tracks-cli -- api-key set --stdin
cargo run -p merge-tracks-cli -- api-key status
cargo run -p merge-tracks-cli -- api-key delete

# Optional: OAuth2-Anmeldung für private Google Docs im System-Keyring (siehe docs/GOOGLE_OAUTH2.md)
cargo run -p merge-tracks-cli -- google-auth login --credentials ~/Downloads/client_secret.json
cargo run -p merge-tracks-cli -- google-auth login --credentials ~/Downloads/client_secret.json --scope documents.readonly
cargo run -p merge-tracks-cli -- google-auth status
cargo run -p merge-tracks-cli -- google-auth logout

# Interaktiver Standardmodus (Analyse -> Review/Editieren -> Export)
GEMINI_API_KEY=... cargo run -p merge-tracks-cli -- \
  -- --dir ~/Downloads --doc "https://docs.google.com/document/d/<DOC_ID>/edit"

# Analyse ohne Schreibzugriff (vollständiger Plan + reproduzierbarer ffmpeg-Befehl)
GEMINI_API_KEY=... cargo run -p merge-tracks-cli -- \
  -- --dir ~/Downloads --doc "https://docs.google.com/document/d/<DOC_ID>/edit" --dry-run

# Analyse inkl. Plan-Export und direktem Export (bricht bei Confidence::Low ab)
GEMINI_API_KEY=... cargo run -p merge-tracks-cli -- \
  -- --dir ~/Downloads --transcript-file ./buch.txt --export-plan ./plan.json --auto

# Deterministischer Export aus gespeichertem Plan (ohne LLM-Aufruf / ohne API-Key)
cargo run -p merge-tracks-cli -- --from-plan ./plan.json --output ./ausgabe.mp3

# Gespeicherten Plan vor dem Export erneut interaktiv prüfen und anpassen
cargo run -p merge-tracks-cli -- --from-plan ./plan.json --review --output ./ausgabe.mp3
```

## Protokolle (Logfile & journalctl)

CLI und GUI schreiben zusätzlich zur Konsole in eine rotierende Logdatei:

```text
~/.local/state/merge-tracks/logs/merge-tracks.log
# bzw. $XDG_STATE_HOME/merge-tracks/logs/merge-tracks.log
```

- **Öffnen:** In der GUI über `☰` → **„Log-Ordner öffnen“** oder direkt in der Fehlerkarte.
- **Inhalt:** `INFO`/`WARN`/`ERROR` von merge-tracks (inkl. Panics) sowie `WARN`/`ERROR` der Bibliotheken, unabhängig von `RUST_LOG` und `-v`. Zeitstempel sind UTC.
- **Rotation:** ab 1 MiB; vier ältere Dateien (`merge-tracks.log.1` … `.4`) bleiben erhalten, zusammen höchstens ca. 5 MiB. Ordner `0700`, Dateien `0600`.
- **Geheimnisse:** API-Keys, OAuth2-Tokens, Client-Secrets, Autorisierungscodes und Login-URLs werden vor dem Schreiben durch `[REDACTED]` ersetzt. Dateipfade, Buch- und Kapiteltitel (und ggf. Google-Doc-URLs aus Fehlermeldungen) stehen dagegen im Log – vor dem Weitergeben kurz durchsehen.

Unter GNOME landet die Konsolenausgabe (`stderr`) der aus dem Starter geöffneten GUI außerdem im systemd-Journal:

```bash
journalctl --user -b -g merge_tracks   # seit dem letzten Systemstart
journalctl --user -f -g merge_tracks   # live mitlesen
```

Mehrzeilige Fehlerdetails zeigt `-g` nur mit der ersten Zeile; vollständig stehen sie in der Logdatei.

## Dokumentation

- [Architektur- und Umsetzungsplan (`docs/PLAN.md`)](docs/PLAN.md) – Technische Architektur, Datenfluss, `ffmpeg`-Filter-Graph-Konzept, Gemini-Integration, Sicherheits- & Teststrategie sowie Komplexitäts-Gates.
- [Milestones, Roadmap und Abhängigkeiten (`docs/ROADMAP.md`)](docs/ROADMAP.md) – Übersicht der 5 Milestones (M1–M5), der 14 Folgetickets (T1–T14), Muss-/Sollte-Abhängigkeitsgraph und empfohlene Abarbeitungsreihenfolge.
- [Google Docs OAuth2 (`docs/GOOGLE_OAUTH2.md`)](docs/GOOGLE_OAUTH2.md) – Einrichtung, Scopes (`drive.readonly` & `documents.readonly`), Wayland-GUI-Verwaltung & CLI-Befehle (`google-auth`), Keyring-Speicherung und Datenschutzhinweise für private Google Docs.
- [Paketierung & Desktop-Integration (`docs/PACKAGING.md`)](docs/PACKAGING.md) – `.deb`-Paketaufbau (`cargo-deb`), Abhängigkeiten, GNOME-Keyring-Integration, Benachrichtigungen und Installation auf Ubuntu 26.04 LTS.

## Entwicklung & Qualitätsprüfung

Alle Checks aus `.github/workflows/ci.yml` lassen sich lokal ausführen:

```bash
# Vollständiger Workspace (inkl. installierter GTK4-/Libadwaita-Dev-Pakete)
cargo build --workspace --all-targets
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -D clippy::cognitive_complexity
cargo +1.101.0 check --locked --workspace --all-targets
lizard -l rust -C 7 crates/
cargo llvm-cov --package merge-tracks-core

# Desktop-Metadaten & Packaging prüfen
desktop-file-validate data/io.github.longliveenduro.mergetracks.desktop
appstreamcli validate --pedantic --strict --no-net data/io.github.longliveenduro.mergetracks.metainfo.xml
./scripts/build-deb.sh

# Headless-Prüfung nur für Core & CLI (ohne libgtk-4-dev / libadwaita-1-dev)
cargo clippy --workspace --exclude merge-tracks-gui --all-targets -- -D warnings -D clippy::cognitive_complexity
cargo test --workspace --exclude merge-tracks-gui
```

*(Hinweis: In `.github/workflows/ci.yml` prüfen die Headless-Jobs `clippy` und `test` Core & CLI per `--exclude merge-tracks-gui`, der Job `gui` installiert `libgtk-4-dev` und `libadwaita-1-dev` und lintet, baut und testet `merge-tracks-gui` headless, und der Job `msrv` prüft den gesamten Workspace gegen Rust `1.101.0`. Alle CI- und Release-Jobs sind konsistent zu `rust-toolchain.toml` und `Cargo.toml` auf Rust `1.101.0` gepinnt.)*

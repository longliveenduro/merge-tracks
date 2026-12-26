# merge-tracks

**merge-tracks** ist ein in Rust entwickeltes Werkzeug für **Ubuntu 26.04 LTS (64-bit, Wayland)**, mit dem einzelne Hörbuch-MP3-Dateien (`track{i}.mp3`) automatisiert und kontextsensibel zu einem fertigen Kapitel-Track zusammengeführt werden – inklusive natürlicher Pausen **zwischen und innerhalb** der MP3-Dateien, eingebettetem Cover-Art und vollständigen ID3v2.3-Metadaten.

> **Projektstatus:** Milestones **M1** (T1–T3: [Issue #3](https://github.com/longliveenduro/merge-tracks/issues/3), [Issue #4](https://github.com/longliveenduro/merge-tracks/issues/4), [Issue #5](https://github.com/longliveenduro/merge-tracks/issues/5)), **M2** (T4–T6: [Issue #6](https://github.com/longliveenduro/merge-tracks/issues/6), [Issue #7](https://github.com/longliveenduro/merge-tracks/issues/7), [Issue #8](https://github.com/longliveenduro/merge-tracks/issues/8)), **M3** (T7–T8: [Issue #9](https://github.com/longliveenduro/merge-tracks/issues/9), [Issue #10](https://github.com/longliveenduro/merge-tracks/issues/10)) und **M4** (T9–T10: [Issue #11](https://github.com/longliveenduro/merge-tracks/issues/11), [Issue #12](https://github.com/longliveenduro/merge-tracks/issues/12) – End-to-End-Pipeline, `--dry-run`, `--auto`, interaktiver Review- & Editier-Modus, Plan-Import/Export) sind abgeschlossen. In Milestone **M5** sind das native Wayland-GUI-Grundgerüst mit GTK4, Libadwaita und Relm4 ([Issue #13](https://github.com/longliveenduro/merge-tracks/issues/13) / T11), die sichere API-Key-Speicherung im System-Keyring ([Issue #31](https://github.com/longliveenduro/merge-tracks/issues/31)) sowie der interaktive GUI-Review-Editor mit Pausen-/Metadaten-Bearbeitung und `±3 s`-Audio-Vorschau ([Issue #14](https://github.com/longliveenduro/merge-tracks/issues/14) / T12) umgesetzt. Als Nächstes folgen Desktop-Integration & Packaging ([Issue #15](https://github.com/longliveenduro/merge-tracks/issues/15) / T13).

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

- `rustc` und `cargo` (Rust Edition 2024; getestet auf Ubuntu 26.04 mit Rust `1.100.1`)
- `ffmpeg` und `ffprobe` mit `libmp3lame`-Unterstützung (Ubuntu 26.04 liefert FFmpeg `8.0.1`)
- API-Schlüssel für die Google Gemini API (über `GEMINI_API_KEY` oder sicher im System-Keyring via `oo7` / Freedesktop Secret Service & XDG Secret Portal – kein `libsecret-1-dev` erforderlich)

Zusätzlich für den Bau der nativen Wayland-GUI (`merge-tracks-gui`):

- `libgtk-4-dev`
- `libadwaita-1-dev`
- `pkg-config`

```bash
sudo apt-get update && sudo apt-get install -y ffmpeg libgtk-4-dev libadwaita-1-dev pkg-config
```

## GUI-Nutzung (Ubuntu 26.04 Wayland)

```bash
# Start mit API-Key aus der Umgebung
GEMINI_API_KEY=... cargo run -p merge-tracks-gui

# Start ohne Umgebungsvariable (liest aus System-Keyring; ansonsten optional im RAM-Sitzungsfeld eingeben)
cargo run -p merge-tracks-gui
```

- **API-Key-Verwaltung (System-Keyring):** Priorität ist `GEMINI_API_KEY` > GUI-Sitzungsfeld (nur RAM) > System-Keyring. Das Passwortfeld bleibt bei gespeichertem Key leer; über **„Im Keyring speichern“** wird eine Eingabe validiert, dauerhaft gespeichert und danach aus Feld und RAM geleert, über **„Aus Keyring löschen“** wird der Eintrag entfernt.
- **Drag & Drop:** Audio-Ordner, `track{i}.mp3`-Dateien (aus demselben Ordner), Cover-Bilder (`.png`/`.jpg`/`.jpeg`), Transcript-Dateien (`.txt`/`.md`) und gespeicherte `MergePlan`-Dateien (`.json`/`.toml`) direkt auf das Fenster ziehen.
- **Native Portal-Dialoge:** Ordner-, Transcript-, Cover-, Ausgabedatei- sowie Plan-Laden-/Speichern-Dialoge laufen nativ über `xdg-desktop-portal` (`gtk::FileDialog`).
- **Zweistufiger Workflow & Review-Editor (T12):** „Analysieren“ (oder „Plan laden…“) wechselt automatisch in den Tab **„Review & Export“**. Dort lassen sich alle Tracks, externen Pausen und internen Schnittpunkte ein-/ausschalten, per Slider/SpinButton anpassen, feinjustieren (`−0,5`/`−0,1`/`+0,1`/`+0,5 s` + „Einrasten“ auf Stille-Täler), hinzufügen/löschen und per **Audio-Vorschau (±3 s mit simulierter Pause)** direkt vorhören. ID3v2.3-Felder (`title`, `album`, `artist`, `album_artist`, `description`, `track`), Zieldateiname und `cover.png`/`cover.jpg` sind direkt editierbar; jede Änderung wird sofort im `MergePlan` übernommen, re-validiert und aktualisiert die Live-`ffmpeg`-Vorschau. Nach dem Export öffnet ein Bestätigungsdialog auf Wunsch direkt den Zielordner.

## CLI-Nutzung (MVP)

```bash
# Gemini-API-Key sicher im System-Keyring verwalten (Priorität: GEMINI_API_KEY > System-Keyring)
cargo run -p merge-tracks-cli -- api-key set
echo "$GEMINI_API_KEY" | cargo run -p merge-tracks-cli -- api-key set --stdin
cargo run -p merge-tracks-cli -- api-key status
cargo run -p merge-tracks-cli -- api-key delete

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

## Dokumentation

- [Architektur- und Umsetzungsplan (`docs/PLAN.md`)](docs/PLAN.md) – Technische Architektur, Datenfluss, `ffmpeg`-Filter-Graph-Konzept, Gemini-Integration, Sicherheits- & Teststrategie sowie Komplexitäts-Gates.
- [Milestones, Roadmap und Abhängigkeiten (`docs/ROADMAP.md`)](docs/ROADMAP.md) – Übersicht der 5 Milestones (M1–M5), der 14 Folgetickets (T1–T14), Muss-/Sollte-Abhängigkeitsgraph und empfohlene Abarbeitungsreihenfolge.

## Entwicklung & Qualitätsprüfung

Alle Checks aus `.github/workflows/ci.yml` lassen sich lokal ausführen:

```bash
# Vollständiger Workspace (inkl. installierter GTK4-/Libadwaita-Dev-Pakete)
cargo build --workspace --all-targets
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -D clippy::cognitive_complexity
lizard -l rust -C 8 crates/
cargo llvm-cov --package merge-tracks-core

# Headless-Prüfung nur für Core & CLI (ohne libgtk-4-dev / libadwaita-1-dev)
cargo clippy --workspace --exclude merge-tracks-gui --all-targets -- -D warnings -D clippy::cognitive_complexity
cargo test --workspace --exclude merge-tracks-gui
```

*(Hinweis: In `.github/workflows/ci.yml` prüfen die Headless-Jobs `clippy` und `test` Core & CLI per `--exclude merge-tracks-gui`, während der eigene Job `gui` `libgtk-4-dev` und `libadwaita-1-dev` installiert und `merge-tracks-gui` vollständig lintet, baut und headless testet.)*

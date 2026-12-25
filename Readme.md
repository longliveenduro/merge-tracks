# merge-tracks

**merge-tracks** ist ein in Rust entwickeltes Werkzeug für **Ubuntu 26.04 LTS (64-bit, Wayland)**, mit dem einzelne Hörbuch-MP3-Dateien (`track{i}.mp3`) automatisiert und kontextsensibel zu einem fertigen Kapitel-Track zusammengeführt werden – inklusive natürlicher Pausen **zwischen und innerhalb** der MP3-Dateien, eingebettetem Cover-Art und vollständigen ID3v2.3-Metadaten.

> **Projektstatus:** Milestones **M1** (T1–T3: [Issue #3](https://github.com/longliveenduro/merge-tracks/issues/3), [Issue #4](https://github.com/longliveenduro/merge-tracks/issues/4), [Issue #5](https://github.com/longliveenduro/merge-tracks/issues/5)), **M2** (T4–T6: [Issue #6](https://github.com/longliveenduro/merge-tracks/issues/6), [Issue #7](https://github.com/longliveenduro/merge-tracks/issues/7), [Issue #8](https://github.com/longliveenduro/merge-tracks/issues/8)), **M3** (T7–T8: [Issue #9](https://github.com/longliveenduro/merge-tracks/issues/9), [Issue #10](https://github.com/longliveenduro/merge-tracks/issues/10)) und **M4** (T9–T10: [Issue #11](https://github.com/longliveenduro/merge-tracks/issues/11), [Issue #12](https://github.com/longliveenduro/merge-tracks/issues/12) – End-to-End-Pipeline, `--dry-run`, `--auto`, interaktiver Review- & Editier-Modus, Plan-Import/Export) sind abgeschlossen. Als Nächstes folgt Milestone **M5** mit dem nativen Wayland-GUI-Grundgerüst ([Issue #13](https://github.com/longliveenduro/merge-tracks/issues/13) / T11).

## Kernfunktionen (geplant)

- **Multimodale Audio- & Transcript-Analyse:** Analyse der MP3-Tracks zusammen mit dem zugehörigen Kapitel-Ausschnitt aus einem Google Doc oder einer lokalen Textdatei über die Gemini API (Files API + Structured JSON Output).
- **Austauschbares LLM-Backend:** Provider-agnostisches `LlmAnalyzer`-Trait für spätere Erweiterungen (weitere APIs oder lokales Alignment).
- **Konfigurierbare Prompt-Templates:** Das Standard-Prompt aus Issue #1 ist vollständig über Konfigurationsdateien (TOML), CLI-Flags und später die GUI anpassbar.
- **Exaktes Einrasten an Sprechpausen:** Lokale Audio-Inspektion (`ffprobe`) und Stille-Erkennung (`ffmpeg silencedetect`) rasten vom LLM vorgeschlagene Schnittpunkte exakt auf echte Stille-Täler ein; unsichere Stellen werden im Review markiert.
- **Review- & Editier-Workflow + Vollautomatik:** Vor dem Rendern werden Track-Reihenfolge, interne/externe Pausen, ID3-Tags, Zieldateiname und der generierte `ffmpeg`-Befehl geprüft und bei Bedarf angepasst (`--auto` und `--dry-run` stehen ebenfalls bereit).
- **Generalisierte `ffmpeg`-Pipeline:** Beliebig viele Tracks und beliebig viele interne Schnittpunkte mit variablen Pausenlängen, Mikro-Fades gegen Klickgeräusche, `cover.png`/`cover.jpg` als `attached_pic`, `libmp3lame` (320 kbit/s, `-write_xing 0`, `-id3v2_version 3`) sowie automatischem Track-Offset (z. B. `n+1`, wenn ein Vorwort Track 1 belegt).
- **Architektur für CLI & Wayland-GUI:** Gemeinsame Rust-Core-Library (`merge-tracks-core`), schnelles CLI-MVP (`merge-tracks-cli`) und native Ubuntu-26.04-Wayland-GUI (`merge-tracks-gui` mit GTK4, Libadwaita und Relm4).

## Systemvoraussetzungen (Ubuntu 26.04 LTS, 64-bit, Wayland)

Basis (Core & CLI):

- `rustc` und `cargo` (Rust Edition 2024; getestet auf Ubuntu 26.04 mit Rust `1.100.1`)
- `ffmpeg` und `ffprobe` mit `libmp3lame`-Unterstützung (Ubuntu 26.04 liefert FFmpeg `8.0.1`)
- API-Schlüssel für die Google Gemini API (`GEMINI_API_KEY`)

Zusätzlich für den späteren Bau der nativen Wayland-GUI (ab Milestone M5):

- `libgtk-4-dev`
- `libadwaita-1-dev`
- `pkg-config`

## CLI-Nutzung (MVP)

```bash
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
cargo build --workspace
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -D clippy::cognitive_complexity
lizard -l rust -C 8 crates/
cargo llvm-cov --package merge-tracks-core
```

*(Hinweis: `crates/merge-tracks-gui` ist im Basis-Build ein Minimal-Stub ohne `libgtk-4-dev`-Abhängigkeit; die native GTK4/Libadwaita/Relm4-Oberfläche folgt ab Milestone **M5** / Issue #13.)*

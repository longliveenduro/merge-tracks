# Milestones, Roadmap und Abhängigkeiten

Diese Roadmap zerlegt die Umsetzung von [`docs/PLAN.md`](PLAN.md) (basierend auf [Issue #1](https://github.com/longliveenduro/merge-tracks/issues/1)) in **5 Milestones (M1–M5)** und **14 Folgetickets (T1–T14)**.

---

## Milestones

| Milestone | Titel | Zugeordnete Tickets | Ziel |
|---|---|---|---|
| **M1** | Projektfundament, Core-Datenmodell & Qualitätssicherung | T1, T2, T3 | Lauffähiger Rust-Workspace mit CI & Komplexitäts-Gates, TOML-Konfiguration, Prompt-Templates, Discovery & `MergePlan` |
| **M2** | Audio-Analyse & FFmpeg-Merge-Engine | T4, T5, T6 | Deterministische Audio-Pipeline: `ffprobe`, `silencedetect`, Silence-Snapper und generalisierter `ffmpeg`-Exporter |
| **M3** | Transcript-Verarbeitung & Multimodale LLM-Integration | T7, T8 | Google-Doc-/Datei-Parser mit Offset-Erkennung sowie `LlmAnalyzer`-Trait mit Gemini Files API & Structured Output |
| **M4** | CLI-MVP mit interaktivem Review- & Auto-Modus | T9, T10 | Vollständig nutzbares End-to-End-CLI (`--dry-run`, `--auto`, interaktiver Review-/Editier-Modus, Plan-Export/-Import) |
| **M5** | Native Ubuntu 26.04 Wayland GUI & Ausbau | T11, T12, T13, T14 | Native GTK4/Libadwaita/Relm4-Oberfläche, Audio-Vorschau, GNOME-Keyring/Packaging und optionale Backend-Erweiterungen |

---

## Abhängigkeitsgraph (Muss vs. Sollte)

Legende:
- **Durchgezogener Pfeil (`-->`)**: **Muss**-Vorbedingung (technisch zwingend vor Beginn)
- **Gestrichelter Pfeil (`-.->`)**: **Sollte**-Vorbedingung (inhaltlich/architektonisch empfohlen für konsistente Schnittstellen)

*(Hinweis für GitHub-Issues: Im erzeugten `gh`-Skript wird das native GitHub-`blocked-by` für **beide** Arten – „Muss“ und „Sollte“ – gesetzt, und jedes abhängige Ticket listet seine Vorbedingungen zusätzlich direkt am Anfang unter `## Vorbedingung(en)` auf.)*

```mermaid
flowchart TD
    T1["T1: Workspace, CI & Komplexitäts-Gates"]
    T2["T2: TOML-Config & Prompt-Templates"]
    T3["T3: Discovery & MergePlan-Modell"]
    T4["T4: ffprobe & silencedetect"]
    T5["T5: Silence-Snapper & Validierung"]
    T6["T6: FFmpeg Filter-Graph & Exporter"]
    T7["T7: Transcript-Fetcher & Offset-Parser"]
    T8["T8: LlmAnalyzer & Gemini-Client"]
    T9["T9: Orchestrierung & CLI-MVP"]
    T10["T10: Interaktives CLI-Review & Edit"]
    T11["T11: Wayland-GUI-Grundgerüst (GTK4/Relm4)"]
    T12["T12: GUI-Review-Editor & Audio-Vorschau"]
    T13["T13: Ubuntu-Integration, Keyring & Paket"]
    T14["T14: OAuth2 & weitere Backends"]

    T1 --> T2
    T1 --> T3
    T2 -.-> T3
    T3 --> T4
    T4 --> T5
    T4 --> T6
    T5 -.-> T6
    T2 --> T7
    T3 -.-> T7
    T3 --> T8
    T7 --> T8
    T4 -.-> T8
    T5 --> T9
    T6 --> T9
    T8 --> T9
    T9 --> T10
    T9 --> T11
    T10 -.-> T11
    T11 --> T12
    T11 --> T13
    T12 -.-> T13
    T7 --> T14
    T8 --> T14
    T9 -.-> T14
```

---

## Übersicht aller Folgetickets (T1–T14)

| ID | Milestone | Titel | Muss-Vorbedingungen | Sollte-Vorbedingungen | Kerninhalt / Akzeptanzkriterien |
|---|---|---|---|---|---|
| **T1** | M1 | Rust-Workspace, CI-Pipeline & Komplexitäts-Gates einrichten | *(PR zu Issue #1)* | – | 3-Crate-Workspace (`core`, `cli`, `gui`-Stub oder Feature-Gate), `clippy.toml` (kognitive Komplexität ≤ 15), GitHub Actions CI (`fmt`, `clippy`, `test`, `lizard` CCN ≤ 10, `llvm-cov`) |
| **T2** | M1 | Konfigurationssystem (TOML) & konfigurierbare Prompt-Templates | T1 | – | Merge-Hierarchie (Defaults < User < Ordner < Override), exaktes Standard-Prompt aus Issue #1, Platzhalter-Renderer mit Validierung, Unit-Tests |
| **T3** | M1 | Track-/Cover-Erkennung & `MergePlan`-Domänenmodell | T1 | T2 | Numerische Sortierung von `track{i}.mp3` (inkl. führender Nullen), optionale Cover-Erkennung, Lückenwarnung, `MergePlan`-Structs mit JSON/TOML-Serde & Dateinamen-Sanitizer |
| **T4** | M2 | Audio-Inspektion (`ffprobe`) & Stille-Erkennung (`silencedetect`) | T3 | – | Asynchrone `ffprobe`-JSON-Auswertung, `silencedetect`-Runner & Regex-/Zeilen-Parser, Integrationstests mit synthetischen `ffmpeg`-Testdateien |
| **T5** | M2 | Silence-Snapper & Validierung interner Schnitt-/Pausenpunkte | T4 | – | Einrasten von LLM-Timestamps auf Stille-Täler im Fenster `±snap_window_sec`, Confidence-/Warnungs-Markierung, Überlappungs-/Grenzen-Prüfung, Unit-Tests |
| **T6** | M2 | Generalisierter FFmpeg-Filter-Graph-Builder & Audio-Exporter | T4 | T5 | `1..N` Tracks & `0..M` interne Splits, `atrim` + Mikro-Fades + `anullsrc` + `concat`, `-filter_complex_script`-Fallback, ID3v2.3/`attached_pic`/`libmp3lame` 320k/`-write_xing 0`, `-progress`-Parsing |
| **T7** | M3 | Transcript-Fetcher (Google Docs & lokal) & Kapitel-/Offset-Parser | T2 | T3 | Export-URL-Umwandlung für Google Docs, lokale Datei-Unterstützung, Prompt-Block-Filter, toleranter Kapitel-/Inhaltsverzeichnis-Parser, automatische Offset-Berechnung (`n+1`), Kapitel-Extraktion |
| **T8** | M3 | `LlmAnalyzer`-Trait & multimodaler Gemini-API-Client | T3, T7 | T4 | Provider-agnostisches Trait, Gemini Files API Upload + garantiertes Cleanup, Structured Outputs (JSON Schema), 2-Schritt-Analyse (Kapitel-ID → Detailplan), Retries/Timeouts & `MockLlmAnalyzer` |
| **T9** | M4 | End-to-End Orchestrierung & CLI-MVP (`--dry-run`, `--auto`) | T5, T6, T8 | – | Pipeline-Service in `core`, vollständiges `merge-tracks-cli` mit Flags (`--dir`, `--doc`, `--prompt`, `--cover`, `--overwrite`, `--auto`, `--dry-run`, `--export-plan`, `--from-plan`), E2E-Test mit Mock-LLM |
| **T10** | M4 | Interaktiver CLI-Review- & Editier-Modus (Plan-Import/Export) | T9 | – | Tabellarische Anzeige von Tracks, Pausen/Warnungen, ID3-Tags, Zieldateiname & `ffmpeg`-Vorschau; Bestätigen, Schnell-Edits, Bearbeiten im `$EDITOR`, Speichern/Laden von `MergePlan`-Dateien |
| **T11** | M5 | Native Wayland-GUI-Grundgerüst (GTK4/Libadwaita/Relm4) | T9 | T10 | Natives Wayland-Hauptfenster mit Drag & Drop, `xdg-desktop-portal`-Dateidialogen, URL-/Prompt-/Einstellungs-Eingabe, asynchroner Worker-Anbindung an `merge-tracks-core` & Live-Fortschritt |
| **T12** | M5 | GUI-Review-Editor für Pausen, ID3-Tags & Audio-Vorschau | T11 | – | Interaktive Pausen-/Split-Liste mit Warnungs-Badges, Feinjustierung der Timestamps, ID3- & Dateinamen-Editor, kurze Audio-Ausschnitt-Vorschau (±3 s um Schnittpunkte) |
| **T13** | M5 | Ubuntu-26.04-Desktop-Integration, GNOME-Keyring & Packaging | T11 | T12 | Sichere API-Key-Speicherung via `libsecret`/GNOME Keyring, `.desktop`-Datei & Icon, AppStream-Metadaten, `.deb`- bzw. Installations-Dokumentation für Ubuntu 26.04 Wayland |
| **T14** | M5 | Erweiterbarkeit: OAuth2 für private Google Docs & weitere Backends | T7, T8 | T9 | Aufgeteilt in **T14a (`#16`, `#64`, `#65`)**: OAuth2-Loopback-Flow (`PKCE S256`) für private Google Docs via Drive Export-API (`drive.readonly`) oder Google Docs API v1 (`documents.readonly`, > 10 MB & Multi-Tab) + System-Keyring (`oo7`) & Wayland-GUI-Verwaltung sowie **T14b (`#62`)**: alternative `LlmAnalyzer`-Backends (z. B. lokales Whisper-Alignment + Text-LLM / OpenAI / Anthropic / Ollama) |

---

## Empfohlene Abarbeitungsreihenfolge

1. **Sequenzieller Start (M1):** `T1` → `T2` → `T3`
2. **Parallelisierbare Stränge (M2 & M3):** Nach `T3` können der **Audio-Strang** (`T4` → `T5` → `T6`) und der **Transcript-Strang** (`T7`) parallel bearbeitet werden. Danach folgt `T8` (benötigt `T3` und `T7`, idealerweise nach `T4`).
3. **CLI-MVP (M4):** `T9` → `T10`
4. **Native Wayland-GUI & Ausbau (M5):** `T11` → `T12` → `T13`; unabhängig davon ab `T9` ist `T14` einplanbar.

### Direkt nach Merge dieses PRs anzugehendes Ticket

**Empfehlung: `T1` – Rust-Workspace, CI-Pipeline & Komplexitäts-Gates einrichten.**

`T1` ist die einzige Wurzel ohne offene Vorbedingung im Code-Repository, legt den 3-Crate-Workspace (`core`, `cli`, `gui`) fest und aktiviert von der ersten Codezeile an alle automatisierten Qualitäts- und Komplexitäts-Gates (`cargo fmt`, `clippy::cognitive_complexity`, `lizard`, Tests und Coverage).

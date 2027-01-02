# Architektur- und Umsetzungsplan: `merge-tracks`

Dieses Dokument beschreibt den technischen Gesamtplan zur Umsetzung von [Issue #1](https://github.com/longliveenduro/merge-tracks/issues/1): ein in Rust geschriebenes Werkzeug für **Ubuntu 26.04 LTS (64-bit, Wayland)** zum Zusammenführen einzelner Hörbuch-MP3-Dateien (`track{i}.mp3`) zu einem fertigen Kapitel-Track mithilfe eines multimodalen LLMs und `ffmpeg`.

---

## 1. Zielsetzung & Ausgangssituation

### 1.1 Problembeschreibung

Einzelne Kapitel eines Hörbuchs liegen als durchnummerierte MP3-Dateien (`track1.mp3`, `track2.mp3`, …) vor. Ein Sprecher liest darin den Text eines Kapitels bzw. von Unterabschnitten vor; am Anfang von `track1.mp3` werden Buchtitel sowie Kapitelnummer/-name genannt.

Bisher wurden die `ffmpeg`-Befehle manuell erzeugt – beispielhaft für 2 bis 5 Tracks mit pauschalen 1-s- bzw. 3-s-Pausen, eingebettetem `cover.png`, `libmp3lame`-Re-Encoding (`320k`, `-write_xing 0`, `-id3v2_version 3`), ID3-Metadaten (`title`, `album`, `artist`, `album_artist`, `description`, `track`) und Track-Offset `n+1` (da das Vorwort `track=1` belegt):

```bash
ffmpeg -i track1.mp3 -i track2.mp3 -f lavfi -t 1 -i anullsrc=r=44100:cl=stereo -i cover.png \
  -filter_complex "[0:a][2:a][1:a]concat=n=3:v=0:a=1[out]" \
  -map "[out]" -map 3:v -map_metadata 0 \
  -metadata title="Kapitel 58" \
  -metadata album="Der Antichrist" \
  -metadata artist="Friedrich Nietzsche" \
  -metadata album_artist="Friedrich Nietzsche" \
  -metadata description="Der Antichrist - Kapitel 58" \
  -metadata track="59" \
  -c:v copy -disposition:v attached_pic \
  -c:a libmp3lame -b:a 320k -write_xing 0 -id3v2_version 3 \
  "Der Antichrist - Fluch auf das Christenthum - Kapitel 58.mp3"
```

Das manuelle Vorgehen weist zwei wesentliche Lücken auf:

1. **Keine Pausen innerhalb einzelner MP3s:** Abschnittswechsel (z. B. nach der Kapitelansage, zwischen Absätzen oder vor einem Bonus-Abschnitt) kommen ohne natürliche Atempause zu gedrängt hintereinander.
2. **Hoher manueller Aufwand:** Track-Anzahl, variable Pausenlängen, Kapitel-Erkennung, Offset-Berechnung (`n+1`), Zieldateiname und ID3-Metadaten müssen jedes Mal per Hand gepflegt werden.

### 1.2 Erkenntnisse aus dem Referenz-Google-Doc

Die Analyse des in Issue #1 verlinkten Google Docs (*Der Antichrist - Fluch auf das Christenthum*, URL `https://docs.google.com/document/d/1xr7KMpGAGlcEtH3wc_zHPWM57IRL-wQ7-IqC54_mR1Y/edit?usp=sharing`) lieferte wichtige Design-Vorgaben:

- **Umfang:** rund **1,19 MB** (`1.193.374` Zeichen, `4.346` Zeilen) – ungeeignet für naives Einfügen des gesamten Dokuments in jeden Analyse-Prompt.
- **Struktur:** enthält `Vorwort` sowie `Kapitel 1` bis `Kapitel 58`, jeweils mit den Abschnitten der Nacherzählung und `Freie Gedanken der künstlichen Intelligenz`, dazu zwischen den Kapiteln abgelegte Arbeitsblöcke (`Prompt 1:`, `Prompt 2:`).
- **Toleranz gegenüber Unregelmäßigkeiten:** Einzelne Überschriften enthalten Zusätze (z. B. `Kapitel 15 (Default)` oder Buchtitel-Zeilen mit Klammerbemerkung vor `Kapitel 28`) bzw. Wiederholungen (z. B. `Kapitel 25`). Der Parser muss daher fehlertolerant arbeiten und Prompt-Blöcke zuverlässig herausfiltern.
- **Track-Offset-Ableitung:** Da das `Vorwort` als erster Eintrag (`track = 1`) vor `Kapitel 1` steht, folgt für die Hauptkapitel automatisch `track = n + 1` (Kapitel 58 → `track = 59`).

---

## 2. Zielplattform & Technologie-Stack (Ubuntu 26.04 LTS, Wayland, 64-bit)

### 2.1 Kern-Stack

| Bereich | Auswahl | Begründung |
|---|---|---|
| Sprache & Build | Rust (Edition 2024, Cargo Workspace) | Typsicherheit, gute Parallelisierbarkeit, einheitliches Artefakt für CLI & GUI |
| Async-Laufzeit | `tokio` | Asynchrone HTTP-/File-Uploads zur Gemini API und nicht-blockierende `ffmpeg`-Aufrufe |
| CLI | `clap` (derive) | Typsichere Subcommands, Flags, Shell-Completions und klare Hilfetexte |
| HTTP & API | `reqwest` (mit `rustls`) | Keine OpenSSL-Abhängigkeit, gute Streaming-/Multipart-Unterstützung für Files API |
| Serialisierung & Schema | `serde`, `serde_json`, `schemars`, `toml` | Deterministisches JSON-Schema für Gemini Structured Outputs, JSON/TOML-Planexport und TOML-Konfiguration |
| Fehler & Logging | `thiserror` (Core), `anyhow` (Apps), `tracing` | Saubere Domänenfehler in der Library, aussagekräftige CLI-/GUI-Diagnosen |
| Medien-Backend | `ffmpeg` & `ffprobe` (System-Paket, Ubuntu 26.04: `8.0.1`) | Reife Filter-Engine (`silencedetect`, `atrim`, `afade`, `anullsrc`, `concat`), `libmp3lame` und exaktes ID3v2.3-Tagging |

*(Hinweis: Auf dem Zielsystem sind `rustc 1.101.0`, `cargo 1.101.0`, `ffmpeg 8.0.1` und `gh 2.108.0` bestätigt.)*

### 2.2 Entscheidung zur Wayland-GUI: GTK4 + Libadwaita + Relm4

Für die native Ubuntu-26.04-Wayland-GUI (`merge-tracks-gui`) wird **GTK4 + Libadwaita + Relm4** gewählt:

- **Native Wayland- & GNOME-Integration:** Sauberes Fractional Scaling / HiDPI, System-Theme (Hell/Dunkel), Accessibility (Screenreader), IME-Eingabemethoden, native `xdg-desktop-portal`-Dateidialoge und Drag & Drop direkt aus Nautilus.
- **Relm4 (MVU / Elm-Architektur):** Reduziert GTK4-Boilerplate und GObject-Mutabilität durch einen klaren `Model -> View -> Update`-Fluss. Das hält die kognitive Komplexität der GUI-Module niedrig.
- **System-Build-Abhängigkeiten auf Ubuntu 26.04:** `libgtk-4-dev`, `libadwaita-1-dev`, `pkg-config`.

**Evaluierte Alternative – `iced`:** Reine Rust-Lösung auf Basis von `wgpu`/`winit` ohne C-GUI-Bibliotheken und mit hoher Portabilität, jedoch ohne automatische GNOME-/GTK-Theme-Integration und mit zusätzlichem Aufwand für barrierefreie Standard-Dialoge auf Ubuntu Wayland. Dank der strikten Trennung in `merge-tracks-core` bleibt `iced` jederzeit als alternatives Frontend möglich, falls später plattformübergreifende Builds gewünscht werden.

---

## 3. System- & Workspace-Architektur

### 3.1 Cargo-Workspace-Struktur

```text
merge-tracks/
├── Cargo.toml                  # Workspace-Manifest (shared dependencies, lints)
├── clippy.toml                 # Komplexitäts- & Größen-Grenzwerte
├── .github/workflows/ci.yml    # fmt, clippy, test, lizard, coverage
├── crates/
│   ├── merge-tracks-core/      # Reine Domänen- & Pipeline-Logik (keine GUI-Abhängigkeiten)
│   │   └── src/
│   │       ├── config.rs       # TOML-Konfiguration & Prompt-Template-Rendering
│   │       ├── discovery.rs    # Natürliche Erkennung von track{i}.mp3 & Cover
│   │       ├── model.rs        # MergePlan, InternalSplit, AudioMetadata, EncodingProfile
│   │       ├── transcript.rs   # Google-Doc-/Datei-Fetcher, Prompt-Filter, Kapitel-/Offset-Parser
│   │       ├── audio.rs        # ffprobe-Inspektion & ffmpeg-silencedetect-Parser
│   │       ├── snapper.rs      # Silence-Snapper & Validierung interner Schnittpunkte
│   │       ├── llm/            # LlmAnalyzer-Trait, Gemini-Client (Files API + Schema), Mock
│   │       ├── ffmpeg.rs       # Generalisierter Filter-Graph-Builder, Runner & Fortschritts-Parser
│   │       ├── sanitize.rs     # Sichere Dateinamen-Bereinigung (ohne Path-Traversal)
│   │       └── pipeline.rs     # End-to-End Orchestrierung (Analyse -> Plan -> Export)
│   ├── merge-tracks-cli/       # Schnelles MVP-CLI inkl. Review-Modus, --auto, --dry-run
│   │   └── src/
│   │       ├── main.rs
│   │       ├── args.rs
│   │       └── review.rs       # Interaktive Terminal-Tabelle, Inline-Edit & $EDITOR-Hook
│   └── merge-tracks-gui/       # Native Wayland-GUI (GTK4 + Libadwaita + Relm4)
│       └── src/
│           ├── app.rs          # Hauptfenster, Drag & Drop, Einstellungen
│           ├── review.rs       # Editierbare Pausen-/Schnittliste, ID3-Editor, Audio-Vorschau
│           └── worker.rs       # Asynchrone Pipeline-Ausführung & Live-Fortschritt
└── docs/
    ├── PLAN.md
    └── ROADMAP.md
```

### 3.2 Verarbeitungs-Pipeline

```mermaid
flowchart LR
    Inputs["Eingaben: track{i}.mp3, cover.png, Transcript-URL/Datei, Config"] --> Discovery["Discovery & Sortierung"]
    Discovery --> AudioProbe["Audio-Inspektion (ffprobe + silencedetect)"]
    Inputs --> Transcript["Transcript-Fetcher & Kapitel-/Offset-Parser"]
    AudioProbe --> Llm["LlmAnalyzer (Gemini Multimodal + JSON Schema)"]
    Transcript --> Llm
    Llm --> Snapper["Silence-Snapper & Validator"]
    AudioProbe --> Snapper
    Snapper --> Plan["MergePlan (serialisierbar als JSON/TOML)"]
    Plan --> Review["Review & Edit (CLI / GUI) oder --auto"]
    Review --> Builder["FFmpeg Filter-Graph-Builder"]
    Builder --> Export["FFmpeg Export (libmp3lame 320k, ID3v2.3, Cover)"]
    Export --> Output["Ausgabe-MP3 (z. B. Buch - Kapitel 58.mp3)"]
```

---

## 4. Detaillierter Datenfluss & Modul-Design

### 4.1 Konfiguration & konfigurierbare Prompt-Templates

Vorrangsreihenfolge (später überschreibt früher):

1. Eingebaute Defaults
2. Benutzerkonfiguration: `~/.config/merge-tracks/config.toml`
3. Projekt-/Ordnerkonfiguration: `.merge-tracks.toml` im Audio-Ordner
4. CLI-Flags bzw. GUI-Overrides

Im GUI geänderte Pausen-Defaults werden in die Benutzerkonfiguration geschrieben (Issue #40): nur `[pause_policy]`, formaterhaltend und atomar. Werte aus der Ordnerkonfiguration werden dabei nicht übernommen. Ebenso werden `prompt.template` und `llm.model` gespeichert (Issue #41; Standardwerte entfernen den Eintrag). Setzt die Ordnerkonfiguration Prompt oder Modell, gelten Änderungen daran nur für die Sitzung. Reine Formulareingaben (Audio-Ordner, Transcript, Cover, Zielordner, Überschreiben) sind Anwendungszustand und liegen in `$XDG_STATE_HOME/merge-tracks/last-inputs.toml`.

Das Standard-Prompt-Template entspricht wörtlich dem Wunsch aus Issue #1 und unterstützt Platzhalter, die vor dem API-Aufruf ersetzt werden:

```toml
[prompt]
template = """
Führe diese MP3s in der Nummerierung ihrer Tracks zusammen und füge zwischen jedem Abschnitt (auch innerhalb der MP3s) eine passende Pause ein, um das Erzähltempo nicht zu gezwungen schnell zu machen.

Du findest das Transcript in diesem Doc. Das erste MP3 enthält am Anfang den Namen des Buches und die Kapitelnummer/-name:

{{transcript_url}}

Extrahierter Kapiteltext:
{{transcript_excerpt}}

Verfügbare Tracks (Dauer in Sekunden):
{{track_list}}

Erkannte Stille-Kandidaten (Sekunden):
{{silence_candidates}}

Pausen-Richtlinien:
{{pause_policy}}
"""

[pause_policy]
# Gesamtpausen inkl. vorhandener Stille (siehe 4.4); eingefügt wird nur der fehlende Rest.
after_title_sec = 1.5
between_sections_sec = 0.9
between_tracks_sec = 1.0
before_bonus_sec = 1.5
min_pause_sec = 0.3
max_pause_sec = 1.5

[metadata_defaults]
album = ""
artist = ""
album_artist = ""
track_offset_override = -1 # -1 = automatisch aus Transcript ableiten

[encoding]
bitrate = "320k"
sample_rate = 44100
channel_layout = "stereo"
write_xing = false
id3v2_version = 3
micro_fade_ms = 10

[silence]
noise_db = -35.0
min_duration_sec = 0.25
snap_window_sec = 2.0
```

Unterstützte Platzhalter: `{{transcript_url}}`, `{{transcript_excerpt}}`, `{{track_list}}`, `{{silence_candidates}}`, `{{pause_policy}}`. Unbekannte Platzhalter lösen eine klare Validierungswarnung bzw. einen Fehler aus.

### 4.2 Track- & Cover-Erkennung (`discovery.rs`)

- Erkennt Dateien nach dem Muster `track{i}.mp3` (case-insensitiv, mit oder ohne führende Nullen wie `track01.mp3`, `track2.mp3`, `track10.mp3`) und sortiert **numerisch** statt lexikografisch.
- Erkennt optional ein Cover-Bild (`cover.png`, `cover.jpg`, `cover.jpeg` oder explizit über `--cover` gesetzt). Fehlt ein Cover, läuft der Export ohne `-map <cover>:v` sauber weiter.
- Meldet Lücken in der Nummerierung (z. B. `track1.mp3`, `track3.mp3` ohne `track2.mp3`) als Warnung im Review-Schritt.

### 4.3 Transcript-Fetcher & Kapitel-/Offset-Parser (`transcript.rs`)

- **Quellen:**
  - Google-Doc-URLs (`https://docs.google.com/document/d/<DOC_ID>/...`): Umwandlung in `https://docs.google.com/document/d/<DOC_ID>/export?format=txt` (MVP für öffentlich per Link geteilte Dokumente).
  - Lokale `.txt`- oder `.md`-Dateien als Offline-Alternative.
  - Private Google Docs werden über den optionalen OAuth2-Loopback-Flow (`PKCE S256`, `google_oauth.rs`) mit ausschließlicher Token-Speicherung im System-Keyring (`oo7`) unterstützt („öffentlich zuerst“, OAuth2 als automatischer Fallback bei `AuthenticationRequired`; siehe [`docs/GOOGLE_OAUTH2.md`](GOOGLE_OAUTH2.md)). Unterstützt werden sowohl `drive.readonly` (Standard, Drive Export-API `files.export?mimeType=text/plain` bis 10 MB) als auch der datensparsamere Scope `documents.readonly` (Google Docs API v1 `documents.get?includeTabsContent=true` inkl. `google_docs_api.rs`-Text-Extractor für Multi-Tab-Dokumente und Dokumente > 10 MB).
- **Bereinigung & Inhaltsverzeichnis:**
  - Entfernt UTF-8-BOM, normalisiert Zeilenenden (`\r\n` → `\n`).
  - Filtert abgelegte Prompt-Blöcke (`Prompt 1:`, `Prompt 2:`, `Gesprächsverlauf bisher ...`) zuverlässig aus, damit das LLM keinen Prompt-Text als Vorlese-Inhalt fehlinterpretiert.
  - Erstellt ein kompaktes Inhaltsverzeichnis aller gefundenen Teile (`Vorwort`, `Kapitel 1`, …, `Kapitel 58`), tolerant gegenüber Klammerzusätzen (wie `Kapitel 15 (Default)`).
- **Offset-Ableitung & Kapitel-Extraktion:**
  - Zählt geordnete Buchabschnitte ab `1`: Wenn `Vorwort` vor `Kapitel 1` existiert, ergibt sich `Vorwort -> track 1`, `Kapitel 1 -> track 2`, …, `Kapitel n -> track (n + 1)`.
  - Liefert zu einem erkannten Kapitel gezielt nur den dazugehörigen Textabschnitt (inkl. angehängter `Freie Gedanken der künstlichen Intelligenz`, sofern vorhanden), sodass Größe und Token-Kosten unabhängig von der Gesamtlänge des Buches bleiben.

### 4.4 Audio-Inspektion & Silence-Snapping (`audio.rs`, `snapper.rs`)

1. **`ffprobe`-Inspektion:**
   ```bash
   ffprobe -v quiet -print_format json -show_format -show_streams track1.mp3
   ```
   Liefert exakte Dauer, Sample-Rate, Kanalanzahl/-layout, Codec, Bitrate und vorhandene Tags. Falls Tracks unterschiedliche Sample-Rates oder Kanal-Layouts haben, normalisiert der Filter-Graph auf den Zielwert (Default `44100 Hz`, `stereo`).

2. **Lokale Stille-Erkennung (`silencedetect`):**
   ```bash
   ffmpeg -hide_banner -i track1.mp3 -af silencedetect=noise=-35dB:d=0.25 -f null -
   ```
   Extrahiert aus `stderr` alle Intervalle `[silence_start, silence_end]` und berechnet jeweils `mid = (start + end) / 2` sowie `duration = end - start`.

3. **Silence-Snapper:**
   - Multimodale LLM-Zeitstempel sind semantisch treffend, können aber um einige hundert Millisekunden bis ~1,5 s driften.
   - Für jeden vorgeschlagenen internen Schnittpunkt `llm_timestamp_sec` sucht der Snapper im Fenster `±snap_window_sec` (Default `±2.0 s`) das beste Stille-Intervall (gewichtetes Optimum aus Nähe und Stille-Dauer).
   - **Treffer im Fenster:** `snapped_timestamp_sec = mid`, `confidence = High` (bzw. `Medium` bei sehr kurzer Pause).
   - **Pausenlänge (Issue #34):** Der Vorschlag nennt die gewünschte *Gesamtpause* (auf `[min_pause_sec, max_pause_sec]` begrenzt). Im `MergePlan` steht nur `max(0, Gesamtpause − vorhandene Stille)`; vorhandene Stille wird nie gekürzt. Zwischen Tracks zählen die Stille am Ende des vorherigen und am Anfang des nächsten Tracks mit.
   - **Kein Treffer im Fenster:** Originalzeitstempel bleibt als Vorschlag stehen, jedoch mit `confidence = Low` und einer expliziten Warnung für den Review-Schritt; bei Überlappungen, doppelten Splits (Mindestabstand konfigurierbar) oder Timestamps außerhalb `[0, track_duration]` wird der Split abgelehnt bzw. zur Korrektur markiert.

### 4.5 LLM-Integration (`LlmAnalyzer`-Trait & Gemini API)

Um die LLM-Anbindung austauschbar zu halten, definiert `merge-tracks-core` ein schlankes Trait:

```rust
#[async_trait::async_trait]
pub trait LlmAnalyzer: Send + Sync {
    async fn identify_chapter(
        &self,
        first_track: &AudioInput,
        toc: &[ChapterEntry],
    ) -> Result<ChapterIdentification, LlmError>;

    async fn analyze_merge_plan(
        &self,
        request: &AnalysisRequest,
    ) -> Result<RawMergeSuggestion, LlmError>;
}
```

**Erste Implementierung: `GeminiAnalyzer`**

- **Zwei-Schritt-Analyse für große Dokumente:**
  1. Upload der MP3-Tracks über die **Gemini Files API** (vermeidet Inline-Base64-Payload-Grenzen) und Abwarten des `ACTIVE`-Status.
  2. *Schritt A (Kapitel-Erkennung):* Erster Track + kompaktes Inhaltsverzeichnis (`toc`) → ermittelt `book_title`, `chapter_number`, `chapter_title`, `output_basename` und `matched_toc_index`.
  3. *Schritt B (Vollanalyse):* Alle Tracks + extrahierter Kapiteltext + `ffprobe`-Dauern + Stille-Kandidaten + gerendertes Prompt-Template → liefert über **Structured Outputs** (`response_mime_type: "application/json"`, `response_schema`) die empfohlene Track-Reihenfolge, Pausen zwischen Tracks, interne Schnittpunkte (`track_index`, `timestamp_sec`, `pause_duration_sec`, `anchor_before`, `anchor_after`, `reason`) sowie ID3-Metadaten.
- **Zuverlässiges Cleanup:** Alle über die Files API hochgeladenen Dateien werden nach Abschluss – auch im Fehler- oder Abbruchfall – wieder gelöscht.
- **Robustheit:** Konfigurierbare Timeouts, exponentielles Backoff bei HTTP `429`/`5xx` und ein `MockLlmAnalyzer` für schnelle, deterministische CI-Tests.

### 4.6 Domänenmodell `MergePlan` (`model.rs`)

Der `MergePlan` ist die zentrale, vollständig über `serde` (JSON/TOML) serialisierbare Schnittstelle zwischen Analyse, Review (CLI/GUI), Export und Reproduzierbarkeit:

- `schema_version`: Versionierung des Dateiformats (`1`)
- `tracks`: Geordnete Liste der Eingabe-Tracks (`index`, `path`, `duration_sec`, `sample_rate`, `channel_layout`, `silence_intervals`)
- `between_track_pauses`: Pausen zwischen aufeinanderfolgenden Tracks (`after_track_index`, `duration_sec` = zusätzlich eingefügte Stille, `reason`)
- `internal_splits`: Interne Schnitt- und Pausenpunkte:
  - `track_index`
  - `llm_timestamp_sec`
  - `snapped_timestamp_sec`
  - `pause_duration_sec` (zusätzlich eingefügte Stille; `0.0` = Originalpause bleibt)
  - `anchor_before` / `anchor_after` (kurze Textanker zur schnellen Prüfung im Review)
  - `reason` (z. B. „Nach Kapitelansage“, „Übergang zu Freie Gedanken“)
  - `confidence` (`High` | `Medium` | `Low`)
  - `warning` (optional, z. B. kein Stille-Tal im Snap-Fenster)
- `metadata`: `title`, `album`, `artist`, `album_artist`, `description`, `track_number`, `output_filename`
- `encoding`: `bitrate` (`320k`), `sample_rate` (`44100`), `channel_layout` (`stereo`), `write_xing` (`false`), `id3v2_version` (`3`), `cover_path` (`Option<PathBuf>`), `micro_fade_ms` (`10`)

### 4.7 Generalisierter `ffmpeg`-Filter-Graph-Builder & Exporter (`ffmpeg.rs`)

Der Builder erzeugt für **beliebig viele Tracks (`1..N`)** und **beliebig viele interne Schnittpunkte (`0..M`)** mit jeweils eigener Pausenlänge einen gültigen Filter-Graph:

1. **Einheitliches Zielformat:** Alle Audio-Segmente werden bei Bedarf über `aformat=sample_rates=<rate>:channel_layouts=<layout>` vereinheitlicht.
2. **Interne Splits ohne Klickgeräusche:**
   - Hat ein Track `k` interne Schnittpunkte, entstehen `k + 1` Segmente via `asplit=(k+1)`.
   - Jedes Segment erhält `atrim=start=<s>:end=<e>,asetpts=PTS-STARTPTS`.
   - An neu erzeugten Schnittkanten werden kurze Mikro-Fades (`afade=t=in:st=0:d=0.01`, `afade=t=out:st=<seg_dur-0.01>:d=0.01`) angelegt, sofern `micro_fade_ms > 0` und das Segment lang genug ist.
3. **Variable Pausen:**
   - Für jede Pause mit Dauer `d > 0` wird ein eigenes Stille-Segment erzeugt: `anullsrc=r=<rate>:cl=<layout>,atrim=duration=<d>,asetpts=PTS-STARTPTS` (oder `asplit` für identische Längen). Dadurch sind beliebige Pausenlängen (z. B. 0,8 s, 1,5 s, 3,0 s) exakt realisierbar.
4. **Verkettung:**
   - Alle Sprach- und Pausen-Segmente werden in der Reihenfolge des `MergePlan` durch `concat=n=<K>:v=0:a=1[out]` verbunden.
5. **Große Filter-Graphen:**
   - Überschreitet der Filter-Graph eine Schwelle (z. B. 4 KiB), übergibt der Runner ihn über `-filter_complex_script <tempfile>`, um Kommandozeilen-Limits zu vermeiden.
6. **Encoding-, Cover- & ID3-Flags (paritätisch zu Issue #1):**
   - `-map "[out]"`
   - Falls Cover vorhanden: `-map <cover_idx>:v -c:v copy -disposition:v attached_pic`
   - `-map_metadata 0`
   - `-metadata title=...`, `album=...`, `artist=...`, `album_artist=...`, `description=...`, `track=...`
   - `-c:a libmp3lame -b:a 320k -write_xing 0 -id3v2_version 3`
7. **Sichere Ausführung & Fortschritt:**
   - Direkte Argumentliste über `tokio::process::Command::new("ffmpeg").args(...)` – **keine Shell-Interpolation** (`sh -c`).
   - Auslesen von `-progress pipe:1` (`out_time_us`) zur Anzeige des Fortschritts gegen die berechnete Gesamtdauer.
   - Atomarer Schreibvorgang über temporäre Zieldatei im selben Verzeichnis (optional mit `--overwrite`-Schutz).
   - **Dateinamen-Sanitization (`sanitize.rs`):** Bereinigt den abgeleiteten Zieldateinamen (z. B. `Der Antichrist - Fluch auf das Christenthum - Kapitel 58.mp3`) von Pfadtrennern (`/`, `..`), Steuerzeichen und problematischen Dateisystemzeichen.

### 4.8 Review- & Editier-Workflow (CLI & GUI)

- **CLI (`merge-tracks-cli`):**
  - Standardmodus: Analyse → kompakte tabellarische Übersicht (Track-Reihenfolge, interne/externe Pausen inkl. Warnungen, ID3-Metadaten, Zieldateiname, lesbare `ffmpeg`-Vorschau).
  - Interaktive Optionen: `[j] Export starten`, `[e] Plan im $EDITOR (JSON/TOML) bearbeiten`, `[p] Pausen/Metadaten schnell anpassen`, `[s] Plan speichern`, `[a] Abbrechen`.
  - Automatisierungs-Flags: `--auto` (ohne Rückfrage rendern), `--dry-run` (nur Plan und `ffmpeg`-Befehl ausgeben), `--export-plan <path>`, `--from-plan <path>` (Re-Export ohne erneuten LLM-Aufruf).
- **GUI (`merge-tracks-gui`, ab M5):**
  - Drag & Drop für Ordner/MP3s/Cover, Eingabefeld für Google-Doc-URL/Datei und editierbares Prompt-Template.
  - Übersichtliche Review-Liste/Timeline: Pausen ein-/ausschalten, Dauer per SpinButton/Slider ändern, Split-Zeitstempel feinjustieren, Warnungen hervorgehoben, ID3-Felder & Zieldateiname direkt editierbar.
  - Kurze **Audio-Vorschau (±3 s um den Schnittpunkt)** mit simulierter Pause zum schnellen Gegenhören.
  - Live-Fortschrittsbalken während Upload, Analyse und `ffmpeg`-Export sowie direkte Öffnung des Zielordners.

---

## 5. Sicherheit, Datenschutz & Fehlerbehandlung

- **API-Schlüssel:** Im MVP ausschließlich über Umgebungsvariable `GEMINI_API_KEY`; in M5 optional über **GNOME Keyring / `libsecret`**. Niemals in Git, Config-Defaults oder Logs ausgeben.
- **Logfile (Issue #70):** `$XDG_STATE_HOME/merge-tracks/logs/merge-tracks.log`, größenrotiert, nur für den Nutzer lesbar, unabhängig von `RUST_LOG`; jeder Datensatz wird vor dem Schreiben redigiert.
- **Files-API-Hygiene:** Hochgeladene MP3s werden nach der Analyse automatisch gelöscht (inkl. Fehler-/Abbruchpfad); Nutzerhinweis, dass Audioinhalte an die konfigurierte Gemini API übertragen werden.
- **Keine Command-Injection:** `ffmpeg`/`ffprobe` werden strikt über Argument-Arrays gestartet; Zieldateinamen werden gegen Path-Traversal sanitisiert.
- **Klare Fehlerbilder:** Präzise Meldungen bei fehlendem `ffmpeg`/`ffprobe` oder fehlendem `libmp3lame`, nicht öffentlich zugänglichem Google Doc (HTTP `401`/`403`/Redirect auf Login), API-Rate-Limits, unplausiblen LLM-Antworten oder bereits existierender Zieldatei ohne `--overwrite`.

---

## 6. Test- & Qualitätssicherungsstrategie (inkl. Komplexitäts-Gates)

### 6.1 Testebenen

- **Unit-Tests:** Config-Merge & Template-Rendering, natürliche Track-Sortierung, Transcript-Bereinigung/Offset-Berechnung, `silencedetect`-Parser, Silence-Snapper (Treffer, Kein-Treffer, Randfälle, Überlappung), Filter-Graph-Builder (1 Track, 2–5 Tracks, gemischte interne Splits & Pausenlängen, mit/ohne Cover), Dateinamen-Sanitization.
- **Integrationstests (offline, CI-tauglich):** Mit `ffmpeg` synthetisch erzeugte Kurz-MP3s (Sinustöne + definierte Stille-Blöcke) und `MockLlmAnalyzer`. Prüft Ende-zu-Ende:
  - Erwartete Gesamtdauer (Originaldauer + Summe aller Pausen innerhalb enger Toleranz)
  - Vorhandene ID3v2.3-Tags (`title`, `album`, `artist`, `album_artist`, `description`, `track`)
  - Eingebettetes Cover (`attached_pic`) und Bitrate (`320k`)
  - Klickfreie Segmentübergänge an internen Splits

### 6.2 Automatisierte Komplexitäts- & Qualitäts-Gates (ab Ticket T1)

Da das Repository in der Planungsphase noch keinen Produktivcode enthält, existiert aktuell **noch kein aktiver Komplexitätstest**. Mit Ticket **T1** werden folgende verbindliche Gates in CI (`.github/workflows/ci.yml`) verankert:

- **Formatierung:** `cargo fmt --all -- --check`
- **Rust-Linting & Kognitive Komplexität:**
  - `clippy.toml`: `cognitive-complexity-threshold = 15`, `too-many-lines-threshold = 80`, `too-many-arguments-threshold = 7`
  - CI-Lauf: `cargo clippy --workspace --all-targets -- -D warnings -D clippy::cognitive_complexity`
- **Zyklomatische Komplexität:** `lizard` auf `crates/` mit Start-Grenzwert **CCN ≤ 10** (nach Refactorings in Folgetickets schrittweise verschärfbar)
- **Testabdeckung:** `cargo llvm-cov` zur Verfolgung der Coverage im `merge-tracks-core`

Sobald ein Refactoring in späteren PRs die tatsächliche maximale Komplexität senkt, werden die Schwellenwerte in `clippy.toml` bzw. dem `lizard`-Check gezielt nachgezogen. *(Stand Issue #71: `lizard CCN <= 7` sowie `clippy.toml` `13 / 70 / 5`; Stand Issue #76: `clippy.toml` weiter auf `cognitive-complexity-threshold = 11`, `too-many-lines-threshold = 68`, `too-many-arguments-threshold = 5` verschärft.)*

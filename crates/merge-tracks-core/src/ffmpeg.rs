//! Generalisierter `ffmpeg`-Filter-Graph-Builder und sicherer Audio-Exporter.
//!
//! Unterstützt beliebige Track-Anzahlen (`1..N`), beliebige interne Schnitt- und
//! Pausenpunkte (`0..M`) mit variablen Pausenlängen, Mikro-Fades gegen
//! Klickgeräusche, Format-Normalisierung (`aformat`), optionales Cover-Art
//! (`attached_pic`), ID3v2.3-Tags sowie `libmp3lame`-Export (`320k`,
//! `-write_xing 0`).
//!
//! Die Ausführung erfolgt strikt ohne Shell (`sh -c`) über
//! [`tokio::process::Command`] mit automatischem Fallback auf
//! `-filter_complex_script`, Fortschritts-Parsing via `-progress pipe:1`,
//! atomarem Schreiben über eine temporäre Datei im Zielverzeichnis und
//! Überschreibschutz.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tempfile::{NamedTempFile, PersistError};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};

use crate::audio::{DEFAULT_FFMPEG_BIN, REQUIRED_MP3_ENCODER};
use crate::model::{
    AudioMetadata, EncodingProfile, InternalSplit, MergePlan, ModelError, TrackInfo,
};
use crate::sanitize::{SanitizeError, safe_output_path};

/// Standard-Schwellengröße (in Bytes) für den Wechsel auf `-filter_complex_script`.
pub const DEFAULT_FILTER_SCRIPT_THRESHOLD_BYTES: usize = 4 * 1024;

/// Standard-Audio-Encoder für den MP3-Export.
pub const DEFAULT_AUDIO_ENCODER: &str = REQUIRED_MP3_ENCODER;

const FILTER_SCRIPT_PLACEHOLDER: &str = "<filter_graph_script>";
const MIN_SPLIT_SEPARATION_SEC: f64 = 1e-6;
const MAX_STDERR_SNIPPET_CHARS: usize = 500;

/// Fehler beim Erstellen des `ffmpeg`-Befehls oder beim Ausführen des Audio-Exports.
#[derive(Debug, thiserror::Error)]
pub enum FfmpegError {
    /// Der übergebene [`MergePlan`] verletzt Domäneninvarianten.
    #[error(transparent)]
    InvalidPlan(#[from] ModelError),

    /// Der Plan enthält keine Eingabe-Tracks.
    #[error("Der MergePlan enthält keine Audio-Tracks für den Export")]
    NoTracks,

    /// Ein Encoding-Parameter ist für den `ffmpeg`-Filter-Graph oder Encoder ungültig.
    #[error("Ungültiger Encoding-Parameter '{field}': {reason}")]
    InvalidEncodingParameter {
        /// Betroffener Parametername.
        field: &'static str,
        /// Verständliche Fehlerbeschreibung.
        reason: String,
    },

    /// Für denselben Track existieren mehrere Zwischen-Track-Pausen.
    #[error("Mehrere Zwischen-Track-Pausen nach Track {after_track_index} definiert")]
    DuplicateBetweenTrackPause {
        /// Doppelt referenzierter Track-Index.
        after_track_index: u32,
    },

    /// Ein interner Split liegt nicht strikt innerhalb des Tracks.
    #[error(
        "Ungültiger Split-Zeitstempel {timestamp_sec:.3} s in Track {track_index} (muss strikt zwischen 0 und {track_duration_sec:.3} s liegen)"
    )]
    InvalidSplitTimestamp {
        /// Betroffener Track-Index.
        track_index: u32,
        /// Ungültiger Zeitstempel in Sekunden.
        timestamp_sec: f64,
        /// Gesamtdauer des Tracks in Sekunden.
        track_duration_sec: f64,
    },

    /// Zwei aktive interne Splits im selben Track fallen zusammen oder überlappen.
    #[error(
        "Doppelter oder überlappender Split in Track {track_index} bei {first_timestamp_sec:.3} s und {second_timestamp_sec:.3} s"
    )]
    DuplicateOrOverlappingSplit {
        /// Betroffener Track-Index.
        track_index: u32,
        /// Erster Zeitstempel in Sekunden.
        first_timestamp_sec: f64,
        /// Zweiter Zeitstempel in Sekunden.
        second_timestamp_sec: f64,
    },

    /// Eine Eingabedatei (Track oder Cover) fehlt oder ist keine reguläre Datei.
    #[error("Eingabedatei ({role}) '{}' wurde nicht gefunden oder ist keine reguläre Datei", path.display())]
    InputFileNotFound {
        /// Rolle der Datei (z. B. `"Track"` oder `"Cover"`).
        role: &'static str,
        /// Gesuchter Pfad.
        path: PathBuf,
    },

    /// Der gewünschte Ausgabepfad ist ungültig (z. B. ein Verzeichnis oder ohne Dateinamen).
    #[error("Ungültiger Ausgabepfad '{}': {reason}", path.display())]
    InvalidOutputPath {
        /// Betroffener Ausgabepfad.
        path: PathBuf,
        /// Verständliche Begründung.
        reason: String,
    },

    /// Das Zielverzeichnis der Ausgabedatei existiert nicht.
    #[error("Zielverzeichnis '{}' existiert nicht", path.display())]
    OutputDirectoryNotFound {
        /// Fehlendes Zielverzeichnis.
        path: PathBuf,
    },

    /// Die Zieldatei existiert bereits und `overwrite` ist deaktiviert.
    #[error(
        "Zieldatei '{}' existiert bereits. Zum Überschreiben Option --overwrite aktivieren",
        path.display()
    )]
    OutputAlreadyExists {
        /// Bereits vorhandene Zieldatei.
        path: PathBuf,
    },

    /// Eine temporäre Datei konnte nicht erstellt werden.
    #[error("Temporäre Datei in '{}' konnte nicht erstellt werden: {source}", dir.display())]
    TempFileFailed {
        /// Verzeichnis der temporären Datei.
        dir: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Die fertig geschriebene temporäre Ausgabedatei konnte nicht atomar verschoben werden.
    #[error(
        "Temporäre Datei '{}' konnte nicht nach '{}' verschoben werden: {source}",
        temp_path.display(),
        output_path.display()
    )]
    AtomicPersistFailed {
        /// Pfad der temporären Datei.
        temp_path: PathBuf,
        /// Gewünschter Zielpfad.
        output_path: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Das `ffmpeg`-Programm wurde nicht gefunden.
    #[error(
        "Hilfsprogramm 'ffmpeg' ('{}') wurde nicht gefunden. Bitte unter Ubuntu installieren: sudo apt install ffmpeg",
        binary.display()
    )]
    ToolNotFound {
        /// Konfigurierter Programmname bzw. -pfad.
        binary: PathBuf,
    },

    /// `ffmpeg` konnte aus einem anderen Grund nicht gestartet werden.
    #[error("Hilfsprogramm 'ffmpeg' ('{}') konnte nicht gestartet werden: {source}", binary.display())]
    ToolSpawnFailed {
        /// Konfigurierter Programmname bzw. -pfad.
        binary: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// `ffmpeg` wurde mit einem Exit-Code ungleich `0` beendet.
    #[error("Aufruf von 'ffmpeg' fehlgeschlagen ({}): {stderr}", format_exit_status(*status_code))]
    CommandFailed {
        /// Exit-Code (falls nicht durch ein Signal beendet).
        status_code: Option<i32>,
        /// Getrimmter und ggf. gekürzter Ausschnitt aus `stderr`.
        stderr: String,
    },

    /// Allgemeiner I/O-Fehler während des Exports.
    #[error("I/O-Fehler beim FFmpeg-Export: {0}")]
    Io(#[from] std::io::Error),

    /// Der abgeleitete Zieldateiname konnte nicht sicher bereinigt werden.
    #[error(transparent)]
    Sanitize(#[from] SanitizeError),

    /// Das Ziel einer Audio-Vorschau ist ungültig (z. B. unbekannter Track oder fehlender Folgetrack).
    #[error("Ungültiges Vorschau-Ziel: {reason}")]
    InvalidPreviewTarget {
        /// Verständliche Begründung.
        reason: String,
    },
}

/// Laufzeitoptionen für die Befehlserstellung und den Audio-Export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOptions {
    /// Programmname oder Pfad zu `ffmpeg`.
    pub ffmpeg_bin: PathBuf,
    /// Ob eine bereits vorhandene Zieldatei überschrieben werden darf.
    pub overwrite: bool,
    /// Byte-Schwelle, ab der `-filter_complex_script` statt `-filter_complex` genutzt wird.
    pub filter_script_threshold_bytes: usize,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            ffmpeg_bin: PathBuf::from(DEFAULT_FFMPEG_BIN),
            overwrite: false,
            filter_script_threshold_bytes: DEFAULT_FILTER_SCRIPT_THRESHOLD_BYTES,
        }
    }
}

impl ExportOptions {
    /// Setzt einen expliziten Pfad oder Programmnamen für `ffmpeg`.
    #[must_use]
    pub fn with_ffmpeg_bin(mut self, binary: impl Into<PathBuf>) -> Self {
        self.ffmpeg_bin = binary.into();
        self
    }

    /// Aktiviert oder deaktiviert das Überschreiben bestehender Zieldateien.
    #[must_use]
    pub fn with_overwrite(mut self, overwrite: bool) -> Self {
        self.overwrite = overwrite;
        self
    }

    /// Setzt die Byte-Schwelle für den Wechsel auf `-filter_complex_script`.
    #[must_use]
    pub fn with_filter_script_threshold_bytes(mut self, threshold_bytes: usize) -> Self {
        self.filter_script_threshold_bytes = threshold_bytes;
        self
    }
}

/// Erzeugter `ffmpeg`-Filter-Graph samt Strukturkennzahlen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterGraph {
    /// Vollständiger Filter-Graph-String für `-filter_complex` oder Script-Datei.
    pub script: String,
    /// Gesamtzahl aller an `concat` übergebenen Audio-Segmente (Sprache + Pausen).
    pub concat_segments: usize,
    /// Anzahl erzeugter Stille-Segmente (`anullsrc`).
    pub pause_segments: usize,
    /// Anzahl aktiv angewandter interner Splits (mit Pause > 0).
    pub applied_internal_splits: usize,
}

impl FilterGraph {
    /// Gibt `true` zurück, wenn der Filter-Graph die angegebene Byte-Schwelle überschreitet.
    #[must_use]
    pub fn exceeds_threshold(&self, threshold_bytes: usize) -> bool {
        self.script.len() > threshold_bytes
    }
}

/// Vollständig vorbereitete `ffmpeg`-Befehlsspezifikation inkl. lesbarer Vorschau.
#[derive(Debug, Clone, PartialEq)]
pub struct FfmpegCommandSpec {
    /// Programmname oder Pfad zu `ffmpeg`.
    pub binary: PathBuf,
    /// Argumentliste für die Vorschau (mit echtem `output_path`, ohne `-progress`).
    pub preview_args: Vec<OsString>,
    /// Gebauter Filter-Graph.
    pub filter_graph: FilterGraph,
    /// Gibt an, ob bei der Ausführung `-filter_complex_script` genutzt wird.
    pub uses_filter_script: bool,
    /// Erwartete Gesamtdauer der Ausgabedatei in Sekunden.
    pub expected_duration_sec: f64,
    /// Zielpfad der Ausgabedatei.
    pub output_path: PathBuf,
    /// Ob eine bestehende Zieldatei überschrieben werden darf.
    pub overwrite: bool,
}

impl FfmpegCommandSpec {
    /// Formatiert den Befehl einzeilig und sicher gequotet für `--dry-run` / Review.
    #[must_use]
    pub fn format_shell_preview(&self) -> String {
        let mut parts = Vec::with_capacity(self.preview_args.len() + 1);
        parts.push(shell_escape_os(self.binary.as_os_str()));
        for arg in &self.preview_args {
            parts.push(shell_escape_os(arg));
        }
        parts.join(" ")
    }

    /// Formatiert den Befehl lesbar über mehrere Zeilen mit `\`-Fortsetzungen.
    #[must_use]
    pub fn format_multiline_preview(&self) -> String {
        let mut lines = Vec::new();
        lines.push(shell_escape_os(self.binary.as_os_str()));
        let mut idx = 0;
        while idx < self.preview_args.len() {
            let current = shell_escape_os(&self.preview_args[idx]);
            let pair_next = should_pair_with_next(&self.preview_args, idx);
            if pair_next {
                let next = shell_escape_os(&self.preview_args[idx + 1]);
                lines.push(format!("  {current} {next}"));
                idx += 2;
            } else {
                lines.push(format!("  {current}"));
                idx += 1;
            }
        }
        lines.join(" \\\n")
    }
}

/// Einzelner Fortschrittsbericht aus `ffmpeg -progress pipe:1`.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportProgress {
    /// Bereits kodierte Ausgabedauer in Sekunden (monoton nicht-fallend).
    pub out_time_sec: f64,
    /// Erwartete Gesamtdauer in Sekunden.
    pub total_duration_sec: f64,
    /// Fortschritt im Bereich `[0.0, 1.0]`, falls `total_duration_sec > 0.0`.
    pub fraction: Option<f64>,
    /// Kodiergeschwindigkeit als Faktor (z. B. `112.0` für `112x`).
    pub speed: Option<f64>,
    /// Bisher geschriebene Ausgabedateigröße in Bytes.
    pub total_size_bytes: Option<u64>,
    /// `true`, sobald `ffmpeg` `progress=end` gemeldet hat.
    pub finished: bool,
}

/// Zustandsbehafteter Zeilen-Parser für `ffmpeg -progress pipe:1`.
///
/// Berücksichtigt die Besonderheit von FFmpeg bei eingebetteten Covern
/// (`attached_pic`), bei der der finale `progress=end`-Block den 1-Frame-Zeitstempel
/// des Bildes (z. B. `40 ms`) statt der Audio-Gesamtdauer meldet.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressParser {
    total_duration_sec: f64,
    max_out_time_sec: f64,
    pending_out_time_us: Option<f64>,
    pending_out_time_ms: Option<f64>,
    pending_out_time_str: Option<f64>,
    pending_speed: Option<f64>,
    pending_total_size: Option<u64>,
}

impl ProgressParser {
    /// Erstellt einen neuen Parser für eine erwartete Gesamtdauer in Sekunden.
    #[must_use]
    pub fn new(total_duration_sec: f64) -> Self {
        let sanitized = if total_duration_sec.is_finite() && total_duration_sec > 0.0 {
            total_duration_sec
        } else {
            0.0
        };
        Self {
            total_duration_sec: sanitized,
            max_out_time_sec: 0.0,
            pending_out_time_us: None,
            pending_out_time_ms: None,
            pending_out_time_str: None,
            pending_speed: None,
            pending_total_size: None,
        }
    }

    /// Verarbeitet eine einzelne Zeile aus `pipe:1` und liefert bei Blockende ein [`ExportProgress`].
    pub fn feed_line(&mut self, line: &str) -> Option<ExportProgress> {
        let (raw_key, raw_value) = line.trim().split_once('=')?;
        let key = raw_key.trim();
        let value = raw_value.trim();
        if key == "progress" {
            return self.finalize_block(value);
        }
        self.apply_progress_field(key, value);
        None
    }

    fn apply_progress_field(&mut self, key: &str, value: &str) {
        match key {
            "out_time_us" => self.pending_out_time_us = parse_microseconds_to_sec(value),
            "out_time_ms" => self.pending_out_time_ms = parse_microseconds_to_sec(value),
            "out_time" => self.pending_out_time_str = parse_clock_time_sec(value),
            "speed" => self.pending_speed = parse_speed(value),
            "total_size" => self.pending_total_size = value.parse::<u64>().ok(),
            _ => {}
        }
    }

    fn finalize_block(&mut self, status: &str) -> Option<ExportProgress> {
        let us = self.pending_out_time_us.take();
        let ms = self.pending_out_time_ms.take();
        let clock = self.pending_out_time_str.take();
        let speed = self.pending_speed.take();
        let total_size_bytes = self.pending_total_size.take();

        let finished = match status {
            "continue" => false,
            "end" => true,
            _ => return None,
        };
        let candidate_sec = us.or(ms).or(clock).unwrap_or(self.max_out_time_sec);
        let out_time_sec = if finished {
            self.total_duration_sec.max(self.max_out_time_sec)
        } else {
            candidate_sec.max(self.max_out_time_sec)
        };
        self.max_out_time_sec = out_time_sec;

        let fraction = compute_fraction(out_time_sec, self.total_duration_sec, finished);
        Some(ExportProgress {
            out_time_sec,
            total_duration_sec: self.total_duration_sec,
            fraction,
            speed,
            total_size_bytes,
            finished,
        })
    }
}

/// Ergebnis eines erfolgreich abgeschlossenen Audio-Exports.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportResult {
    /// Endgültiger Pfad der atomar geschriebenen Ausgabedatei.
    pub output_path: PathBuf,
    /// Erwartete Gesamtdauer gemäß [`MergePlan`].
    pub expected_duration_sec: f64,
    /// Gibt an, ob `-filter_complex_script` eingesetzt wurde.
    pub used_filter_script: bool,
    /// Verwendeter Filter-Graph.
    pub filter_graph: FilterGraph,
    /// Letzter gemeldeter Fortschrittseintrag (falls von `ffmpeg` geliefert).
    pub last_progress: Option<ExportProgress>,
}

/// Berechnet einen sicheren Zielpfad aus `output_dir` und `plan.metadata.output_filename`.
pub fn resolve_plan_output_path(
    output_dir: &Path,
    plan: &MergePlan,
) -> Result<PathBuf, FfmpegError> {
    Ok(safe_output_path(
        output_dir,
        &plan.metadata.output_filename,
    )?)
}

/// Parst eine vollständige `-progress pipe:1`-Ausgabe in eine Liste von Fortschrittseinträgen.
#[must_use]
pub fn parse_progress_output(stdout: &str, total_duration_sec: f64) -> Vec<ExportProgress> {
    let mut parser = ProgressParser::new(total_duration_sec);
    stdout
        .lines()
        .filter_map(|line| parser.feed_line(line))
        .collect()
}

/// Erstellt einen validierten, generalisierten `ffmpeg`-Filter-Graph für den gegebenen [`MergePlan`].
pub fn build_filter_graph(plan: &MergePlan) -> Result<FilterGraph, FfmpegError> {
    validate_plan_for_graph(plan)?;
    let between_pauses = index_between_track_pauses(plan)?;
    let splits_by_track = group_and_sort_splits(plan)?;

    let mut builder = GraphBuilder::new(&plan.encoding);
    for (input_idx, track) in plan.tracks.iter().enumerate() {
        let track_splits = splits_by_track
            .get(&track.index)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        builder.append_track(input_idx, track, track_splits)?;
        if let Some(&pause_sec) = between_pauses.get(&track.index) {
            builder.append_pause_if_positive(pause_sec);
        }
    }
    Ok(builder.finish())
}

fn validate_plan_for_graph(plan: &MergePlan) -> Result<(), FfmpegError> {
    plan.validate()?;
    if plan.tracks.is_empty() {
        return Err(FfmpegError::NoTracks);
    }
    validate_encoding_for_ffmpeg(&plan.encoding)
}

/// Erzeugt eine vollständige [`FfmpegCommandSpec`] inkl. Vorschau-Argumentliste.
pub fn build_ffmpeg_command(
    plan: &MergePlan,
    output_path: &Path,
    options: &ExportOptions,
) -> Result<FfmpegCommandSpec, FfmpegError> {
    let filter_graph = build_filter_graph(plan)?;
    let uses_filter_script = filter_graph.exceeds_threshold(options.filter_script_threshold_bytes);
    let filter_arg = if uses_filter_script {
        FilterArg::Script(Path::new(FILTER_SCRIPT_PLACEHOLDER))
    } else {
        FilterArg::Inline(&filter_graph.script)
    };
    let mut preview_args = Vec::new();
    if options.overwrite {
        preview_args.push(OsString::from("-y"));
    }
    preview_args.push(OsString::from("-hide_banner"));
    push_common_args(&mut preview_args, plan, filter_arg, output_path);

    Ok(FfmpegCommandSpec {
        binary: options.ffmpeg_bin.clone(),
        preview_args,
        filter_graph,
        uses_filter_script,
        expected_duration_sec: plan.total_duration_sec(),
        output_path: output_path.to_path_buf(),
        overwrite: options.overwrite,
    })
}

/// Führt den Audio-Export eines [`MergePlan`] atomar und ohne Fortschritts-Callback aus.
pub async fn export_merge_plan(
    plan: &MergePlan,
    output_path: &Path,
    options: &ExportOptions,
) -> Result<ExportResult, FfmpegError> {
    export_merge_plan_with_progress(plan, output_path, options, |_| {}).await
}

/// Führt den Audio-Export eines [`MergePlan`] atomar aus und meldet Fortschritt via `on_progress`.
pub async fn export_merge_plan_with_progress<F>(
    plan: &MergePlan,
    output_path: &Path,
    options: &ExportOptions,
    mut on_progress: F,
) -> Result<ExportResult, FfmpegError>
where
    F: FnMut(ExportProgress),
{
    let (spec, parent_dir) = prepare_export(plan, output_path, options)?;
    let last_progress = execute_and_persist(plan, &spec, parent_dir, &mut on_progress).await?;

    Ok(ExportResult {
        output_path: output_path.to_path_buf(),
        expected_duration_sec: spec.expected_duration_sec,
        used_filter_script: spec.uses_filter_script,
        filter_graph: spec.filter_graph,
        last_progress,
    })
}

fn prepare_export<'a>(
    plan: &MergePlan,
    output_path: &'a Path,
    options: &ExportOptions,
) -> Result<(FfmpegCommandSpec, &'a Path), FfmpegError> {
    let spec = build_ffmpeg_command(plan, output_path, options)?;
    validate_input_files(plan)?;
    let parent_dir = validate_output_path(output_path, options.overwrite)?;
    Ok((spec, parent_dir))
}

async fn execute_and_persist<F>(
    plan: &MergePlan,
    spec: &FfmpegCommandSpec,
    parent_dir: &Path,
    on_progress: &mut F,
) -> Result<Option<ExportProgress>, FfmpegError>
where
    F: FnMut(ExportProgress),
{
    let temp_script = create_filter_script_if_needed(spec)?;
    let temp_output = create_temp_output(parent_dir)?;
    let exec_args = build_exec_args(plan, spec, temp_script.as_ref(), temp_output.path());

    let mut child = spawn_ffmpeg(&spec.binary, &exec_args)?;
    let last_progress =
        wait_for_ffmpeg(&mut child, spec.expected_duration_sec, on_progress).await?;
    persist_temp_output(temp_output, &spec.output_path, spec.overwrite)?;
    drop(temp_script);
    Ok(last_progress)
}

enum FilterArg<'a> {
    Inline(&'a str),
    Script(&'a Path),
}

struct GraphBuilder<'a> {
    encoding: &'a EncodingProfile,
    fade_sec: f64,
    chains: Vec<String>,
    concat_inputs: Vec<String>,
    next_segment_idx: usize,
    next_pause_idx: usize,
    applied_internal_splits: usize,
}

impl<'a> GraphBuilder<'a> {
    fn new(encoding: &'a EncodingProfile) -> Self {
        Self {
            encoding,
            fade_sec: f64::from(encoding.micro_fade_ms) / 1000.0,
            chains: Vec::new(),
            concat_inputs: Vec::new(),
            next_segment_idx: 0,
            next_pause_idx: 0,
            applied_internal_splits: 0,
        }
    }

    fn append_track(
        &mut self,
        input_idx: usize,
        track: &TrackInfo,
        splits: &[&InternalSplit],
    ) -> Result<(), FfmpegError> {
        let active = collect_active_splits(track, splits)?;
        if active.is_empty() {
            self.append_whole_track(input_idx);
            return Ok(());
        }
        self.append_split_track(input_idx, track.duration_sec, &active);
        Ok(())
    }

    fn append_whole_track(&mut self, input_idx: usize) {
        let label = self.alloc_segment_label();
        let chain = format!(
            "[{input_idx}:a]aformat=sample_rates={}:channel_layouts={},asetpts=PTS-STARTPTS[{label}]",
            self.encoding.sample_rate, self.encoding.channel_layout
        );
        self.chains.push(chain);
        self.concat_inputs.push(format!("[{label}]"));
    }

    fn append_split_track(
        &mut self,
        input_idx: usize,
        track_duration_sec: f64,
        active: &[&InternalSplit],
    ) {
        let split_count = active.len() + 1;
        let in_labels: Vec<String> = (0..split_count)
            .map(|pos| format!("t{input_idx}_in{pos}"))
            .collect();
        let in_brackets: String = in_labels.iter().map(|lbl| format!("[{lbl}]")).collect();
        self.chains.push(format!(
            "[{input_idx}:a]aformat=sample_rates={}:channel_layouts={},asplit={split_count}{in_brackets}",
            self.encoding.sample_rate, self.encoding.channel_layout
        ));

        for (pos, in_label) in in_labels.iter().enumerate() {
            let start = (pos > 0).then(|| active[pos - 1].snapped_timestamp_sec);
            let end = (pos < active.len()).then(|| active[pos].snapped_timestamp_sec);
            self.append_trimmed_segment(in_label, track_duration_sec, start, end);
            if pos < active.len() {
                self.append_pause_if_positive(active[pos].pause_duration_sec);
                self.applied_internal_splits += 1;
            }
        }
    }

    fn append_trimmed_segment(
        &mut self,
        in_label: &str,
        track_duration_sec: f64,
        start: Option<f64>,
        end: Option<f64>,
    ) {
        let trim = format_atrim_filter(start, end);
        let est_duration = end.unwrap_or(track_duration_sec) - start.unwrap_or(0.0);
        let fade_suffix =
            format_micro_fades(self.fade_sec, est_duration, start.is_some(), end.is_some());
        let out_label = self.alloc_segment_label();
        self.chains.push(format!(
            "[{in_label}]{trim},asetpts=PTS-STARTPTS{fade_suffix}[{out_label}]"
        ));
        self.concat_inputs.push(format!("[{out_label}]"));
    }

    fn append_pause_if_positive(&mut self, duration_sec: f64) {
        if duration_sec <= 0.0 {
            return;
        }
        let label = format!("p{}", self.next_pause_idx);
        self.next_pause_idx += 1;
        let chain = format!(
            "anullsrc=r={}:cl={},atrim=duration={},asetpts=PTS-STARTPTS[{label}]",
            self.encoding.sample_rate,
            self.encoding.channel_layout,
            format_ffmpeg_seconds(duration_sec)
        );
        self.chains.push(chain);
        self.concat_inputs.push(format!("[{label}]"));
    }

    fn alloc_segment_label(&mut self) -> String {
        let label = format!("seg{}", self.next_segment_idx);
        self.next_segment_idx += 1;
        label
    }

    fn finish(mut self) -> FilterGraph {
        let concat_segments = self.concat_inputs.len();
        let inputs = self.concat_inputs.join("");
        self.chains
            .push(format!("{inputs}concat=n={concat_segments}:v=0:a=1[out]"));
        FilterGraph {
            script: self.chains.join(";"),
            concat_segments,
            pause_segments: self.next_pause_idx,
            applied_internal_splits: self.applied_internal_splits,
        }
    }
}

pub(crate) fn validate_encoding_for_ffmpeg(encoding: &EncodingProfile) -> Result<(), FfmpegError> {
    if !is_valid_channel_layout(&encoding.channel_layout) {
        return Err(FfmpegError::InvalidEncodingParameter {
            field: "encoding.channel_layout",
            reason: format!("enthält unzulässige Zeichen: '{}'", encoding.channel_layout),
        });
    }
    if !is_valid_bitrate(&encoding.bitrate) {
        return Err(FfmpegError::InvalidEncodingParameter {
            field: "encoding.bitrate",
            reason: format!("muss rein alphanumerisch sein: '{}'", encoding.bitrate),
        });
    }
    Ok(())
}

fn is_valid_channel_layout(layout: &str) -> bool {
    !layout.is_empty()
        && layout
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'-'))
}

fn is_valid_bitrate(bitrate: &str) -> bool {
    !bitrate.is_empty() && bitrate.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn index_between_track_pauses(plan: &MergePlan) -> Result<HashMap<u32, f64>, FfmpegError> {
    let mut map = HashMap::with_capacity(plan.between_track_pauses.len());
    for pause in &plan.between_track_pauses {
        if map
            .insert(pause.after_track_index, pause.duration_sec)
            .is_some()
        {
            return Err(FfmpegError::DuplicateBetweenTrackPause {
                after_track_index: pause.after_track_index,
            });
        }
    }
    Ok(map)
}

fn group_and_sort_splits(
    plan: &MergePlan,
) -> Result<HashMap<u32, Vec<&InternalSplit>>, FfmpegError> {
    let mut grouped: HashMap<u32, Vec<&InternalSplit>> = HashMap::new();
    for split in &plan.internal_splits {
        grouped.entry(split.track_index).or_default().push(split);
    }
    for splits in grouped.values_mut() {
        splits.sort_by(|a, b| a.snapped_timestamp_sec.total_cmp(&b.snapped_timestamp_sec));
    }
    Ok(grouped)
}

fn collect_active_splits<'a>(
    track: &TrackInfo,
    splits: &[&'a InternalSplit],
) -> Result<Vec<&'a InternalSplit>, FfmpegError> {
    let mut active: Vec<&'a InternalSplit> = Vec::new();
    for &split in splits {
        let ts = split.snapped_timestamp_sec;
        validate_split_bounds(track, ts)?;
        if split.pause_duration_sec <= 0.0 {
            continue;
        }
        ensure_split_separated(track.index, active.last().copied(), ts)?;
        active.push(split);
    }
    Ok(active)
}

fn validate_split_bounds(track: &TrackInfo, ts: f64) -> Result<(), FfmpegError> {
    if !ts.is_finite() || ts <= 0.0 || ts >= track.duration_sec {
        return Err(FfmpegError::InvalidSplitTimestamp {
            track_index: track.index,
            timestamp_sec: ts,
            track_duration_sec: track.duration_sec,
        });
    }
    Ok(())
}

fn ensure_split_separated(
    track_index: u32,
    prev: Option<&InternalSplit>,
    ts: f64,
) -> Result<(), FfmpegError> {
    if let Some(prev) = prev
        && (ts - prev.snapped_timestamp_sec).abs() <= MIN_SPLIT_SEPARATION_SEC
    {
        return Err(FfmpegError::DuplicateOrOverlappingSplit {
            track_index,
            first_timestamp_sec: prev.snapped_timestamp_sec,
            second_timestamp_sec: ts,
        });
    }
    Ok(())
}

fn format_atrim_filter(start: Option<f64>, end: Option<f64>) -> String {
    match (start, end) {
        (None, Some(end_sec)) => format!("atrim=start=0:end={}", format_ffmpeg_seconds(end_sec)),
        (Some(start_sec), Some(end_sec)) => format!(
            "atrim=start={}:end={}",
            format_ffmpeg_seconds(start_sec),
            format_ffmpeg_seconds(end_sec)
        ),
        (Some(start_sec), None) => format!("atrim=start={}", format_ffmpeg_seconds(start_sec)),
        (None, None) => "atrim=start=0".to_owned(),
    }
}

pub(crate) fn format_micro_fades(
    fade_sec: f64,
    seg_duration_sec: f64,
    fade_in: bool,
    fade_out: bool,
) -> String {
    if fade_sec <= 0.0 || seg_duration_sec < 2.0 * fade_sec {
        return String::new();
    }
    let fade_str = format_ffmpeg_seconds(fade_sec);
    let mut suffix = String::new();
    if fade_in {
        suffix.push_str(&format!(",afade=t=in:st=0:d={fade_str}"));
    }
    if fade_out {
        let out_start = format_ffmpeg_seconds((seg_duration_sec - fade_sec).max(0.0));
        suffix.push_str(&format!(",afade=t=out:st={out_start}:d={fade_str}"));
    }
    suffix
}

pub(crate) fn format_ffmpeg_seconds(value: f64) -> String {
    let normalized = if value == 0.0 { 0.0 } else { value };
    let formatted = format!("{normalized:.6}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn push_common_args(
    args: &mut Vec<OsString>,
    plan: &MergePlan,
    filter_arg: FilterArg<'_>,
    target_path: &Path,
) {
    for track in &plan.tracks {
        push_pair(args, "-i", track.path.as_os_str());
    }
    if let Some(cover_path) = &plan.encoding.cover_path {
        push_pair(args, "-i", cover_path.as_os_str());
    }
    match filter_arg {
        FilterArg::Inline(script) => push_pair(args, "-filter_complex", OsStr::new(script)),
        FilterArg::Script(path) => push_pair(args, "-filter_complex_script", path.as_os_str()),
    }
    push_pair(args, "-map", OsStr::new("[out]"));
    if plan.encoding.cover_path.is_some() {
        push_pair(
            args,
            "-map",
            OsStr::new(&format!("{}:v", plan.tracks.len())),
        );
    }
    push_pair(args, "-map_metadata", OsStr::new("0"));
    push_metadata_args(args, &plan.metadata);
    if plan.encoding.cover_path.is_some() {
        push_pair(args, "-c:v", OsStr::new("copy"));
        push_pair(args, "-disposition:v", OsStr::new("attached_pic"));
    }
    push_encoding_args(args, &plan.encoding);
    args.push(target_path.as_os_str().to_os_string());
}

fn push_metadata_args(args: &mut Vec<OsString>, metadata: &AudioMetadata) {
    let text_fields = [
        ("title", metadata.title.as_str()),
        ("album", metadata.album.as_str()),
        ("artist", metadata.artist.as_str()),
        ("album_artist", metadata.album_artist.as_str()),
        ("description", metadata.description.as_str()),
    ];
    for (key, value) in text_fields {
        if !value.is_empty() {
            push_pair(args, "-metadata", OsStr::new(&format!("{key}={value}")));
        }
    }
    if let Some(track_number) = metadata.track_number {
        push_pair(
            args,
            "-metadata",
            OsStr::new(&format!("track={track_number}")),
        );
    }
}

fn push_encoding_args(args: &mut Vec<OsString>, encoding: &EncodingProfile) {
    push_pair(args, "-c:a", OsStr::new(DEFAULT_AUDIO_ENCODER));
    push_pair(args, "-b:a", OsStr::new(&encoding.bitrate));
    push_pair(
        args,
        "-write_xing",
        OsStr::new(if encoding.write_xing { "1" } else { "0" }),
    );
    push_pair(
        args,
        "-id3v2_version",
        OsStr::new(&encoding.id3v2_version.to_string()),
    );
    push_pair(args, "-f", OsStr::new("mp3"));
}

fn push_pair(args: &mut Vec<OsString>, flag: &str, value: &OsStr) {
    args.push(OsString::from(flag));
    args.push(value.to_os_string());
}

fn build_exec_args(
    plan: &MergePlan,
    spec: &FfmpegCommandSpec,
    temp_script: Option<&NamedTempFile>,
    temp_output_path: &Path,
) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("-y"),
        OsString::from("-hide_banner"),
        OsString::from("-nostats"),
        OsString::from("-loglevel"),
        OsString::from("error"),
        OsString::from("-progress"),
        OsString::from("pipe:1"),
    ];
    let filter_arg = match temp_script {
        Some(script_file) => FilterArg::Script(script_file.path()),
        None => FilterArg::Inline(&spec.filter_graph.script),
    };
    push_common_args(&mut args, plan, filter_arg, temp_output_path);
    args
}

fn validate_input_files(plan: &MergePlan) -> Result<(), FfmpegError> {
    for track in &plan.tracks {
        if !track.path.is_file() {
            return Err(FfmpegError::InputFileNotFound {
                role: "Track",
                path: track.path.clone(),
            });
        }
    }
    if let Some(cover_path) = &plan.encoding.cover_path
        && !cover_path.is_file()
    {
        return Err(FfmpegError::InputFileNotFound {
            role: "Cover",
            path: cover_path.clone(),
        });
    }
    Ok(())
}

fn validate_output_path(output_path: &Path, overwrite: bool) -> Result<&Path, FfmpegError> {
    if output_path.as_os_str().is_empty() || output_path.file_name().is_none() {
        return Err(FfmpegError::InvalidOutputPath {
            path: output_path.to_path_buf(),
            reason: "Pfad enthält keinen Dateinamen".to_owned(),
        });
    }
    if output_path.is_dir() {
        return Err(FfmpegError::InvalidOutputPath {
            path: output_path.to_path_buf(),
            reason: "Pfad verweist auf ein Verzeichnis".to_owned(),
        });
    }
    let parent_dir = resolve_parent_dir(output_path);
    if !parent_dir.is_dir() {
        return Err(FfmpegError::OutputDirectoryNotFound {
            path: parent_dir.to_path_buf(),
        });
    }
    if !overwrite && output_path.exists() {
        return Err(FfmpegError::OutputAlreadyExists {
            path: output_path.to_path_buf(),
        });
    }
    Ok(parent_dir)
}

fn resolve_parent_dir(output_path: &Path) -> &Path {
    match output_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn create_filter_script_if_needed(
    spec: &FfmpegCommandSpec,
) -> Result<Option<NamedTempFile>, FfmpegError> {
    if !spec.uses_filter_script {
        return Ok(None);
    }
    let mut script_file = tempfile::Builder::new()
        .prefix(".merge-tracks-filter-")
        .suffix(".ffmpeg")
        .tempfile()
        .map_err(|source| FfmpegError::TempFileFailed {
            dir: std::env::temp_dir(),
            source,
        })?;
    script_file.write_all(spec.filter_graph.script.as_bytes())?;
    script_file.flush()?;
    Ok(Some(script_file))
}

fn create_temp_output(parent_dir: &Path) -> Result<NamedTempFile, FfmpegError> {
    tempfile::Builder::new()
        .prefix(".merge-tracks-")
        .suffix(".tmp.mp3")
        .tempfile_in(parent_dir)
        .map_err(|source| FfmpegError::TempFileFailed {
            dir: parent_dir.to_path_buf(),
            source,
        })
}

fn spawn_ffmpeg(binary: &Path, args: &[OsString]) -> Result<Child, FfmpegError> {
    Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| map_spawn_error(binary, source))
}

pub(crate) fn map_spawn_error(binary: &Path, source: std::io::Error) -> FfmpegError {
    if source.kind() == ErrorKind::NotFound {
        return FfmpegError::ToolNotFound {
            binary: binary.to_path_buf(),
        };
    }
    FfmpegError::ToolSpawnFailed {
        binary: binary.to_path_buf(),
        source,
    }
}

async fn wait_for_ffmpeg<F>(
    child: &mut Child,
    expected_duration_sec: f64,
    on_progress: &mut F,
) -> Result<Option<ExportProgress>, FfmpegError>
where
    F: FnMut(ExportProgress),
{
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (stdout_res, stderr_res) = tokio::join!(
        read_progress_stream(stdout, expected_duration_sec, on_progress),
        read_stderr_stream(stderr)
    );
    let status = child.wait().await?;
    let last_progress = stdout_res?;
    let stderr_bytes = stderr_res?;

    if !status.success() {
        return Err(FfmpegError::CommandFailed {
            status_code: status.code(),
            stderr: truncate_stderr(&stderr_bytes),
        });
    }
    Ok(last_progress)
}

async fn read_progress_stream<F>(
    stdout: Option<ChildStdout>,
    expected_duration_sec: f64,
    on_progress: &mut F,
) -> Result<Option<ExportProgress>, std::io::Error>
where
    F: FnMut(ExportProgress),
{
    let Some(pipe) = stdout else {
        return Ok(None);
    };
    let mut lines = BufReader::new(pipe).lines();
    let mut parser = ProgressParser::new(expected_duration_sec);
    let mut last_progress = None;
    while let Some(line) = lines.next_line().await? {
        if let Some(progress) = parser.feed_line(&line) {
            last_progress = Some(progress.clone());
            on_progress(progress);
        }
    }
    Ok(last_progress)
}

async fn read_stderr_stream(stderr: Option<ChildStderr>) -> Result<Vec<u8>, std::io::Error> {
    let Some(mut pipe) = stderr else {
        return Ok(Vec::new());
    };
    let mut buffer = Vec::new();
    pipe.read_to_end(&mut buffer).await?;
    Ok(buffer)
}

fn persist_temp_output(
    temp_output: NamedTempFile,
    output_path: &Path,
    overwrite: bool,
) -> Result<(), FfmpegError> {
    let result = if overwrite {
        temp_output.persist(output_path)
    } else {
        temp_output.persist_noclobber(output_path)
    };
    result
        .map(|_| ())
        .map_err(|err| map_persist_error(err, output_path, overwrite))
}

fn map_persist_error(err: PersistError, output_path: &Path, overwrite: bool) -> FfmpegError {
    if !overwrite && err.error.kind() == ErrorKind::AlreadyExists {
        return FfmpegError::OutputAlreadyExists {
            path: output_path.to_path_buf(),
        };
    }
    FfmpegError::AtomicPersistFailed {
        temp_path: err.file.path().to_path_buf(),
        output_path: output_path.to_path_buf(),
        source: err.error,
    }
}

fn parse_microseconds_to_sec(raw: &str) -> Option<f64> {
    if raw.eq_ignore_ascii_case("N/A") {
        return None;
    }
    let value = raw.parse::<i64>().ok()?;
    (value >= 0).then_some(value as f64 / 1_000_000.0)
}

fn parse_clock_time_sec(raw: &str) -> Option<f64> {
    if raw.eq_ignore_ascii_case("N/A") || raw.starts_with('-') {
        return None;
    }
    let [hours_raw, minutes_raw, seconds_raw] = split_hms_parts(raw)?;
    let hours = hours_raw.parse::<u64>().ok()?;
    let minutes = minutes_raw.parse::<u64>().ok()?;
    let seconds = parse_non_negative_f64(seconds_raw)?;
    Some((hours as f64) * 3600.0 + (minutes as f64) * 60.0 + seconds)
}

fn split_hms_parts(raw: &str) -> Option<[&str; 3]> {
    let mut parts = raw.split(':');
    let h = parts.next()?;
    let m = parts.next()?;
    let s = parts.next()?;
    parts.next().is_none().then_some([h, m, s])
}

fn parse_non_negative_f64(raw: &str) -> Option<f64> {
    let value = raw.parse::<f64>().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn parse_speed(raw: &str) -> Option<f64> {
    let trimmed = raw.trim().trim_end_matches(['x', 'X']).trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("N/A") {
        return None;
    }
    let speed = trimmed.parse::<f64>().ok()?;
    (speed.is_finite() && speed >= 0.0).then_some(speed)
}

fn compute_fraction(out_time_sec: f64, total_duration_sec: f64, finished: bool) -> Option<f64> {
    if total_duration_sec <= 0.0 {
        return None;
    }
    if finished {
        return Some(1.0);
    }
    Some((out_time_sec / total_duration_sec).clamp(0.0, 1.0))
}

fn should_pair_with_next(args: &[OsString], idx: usize) -> bool {
    let Some(next) = args.get(idx + 1) else {
        return false;
    };
    let current_text = args[idx].to_string_lossy();
    let next_text = next.to_string_lossy();
    current_text.starts_with('-') && !next_text.starts_with('-')
}

fn shell_escape_os(value: &OsStr) -> String {
    let text = value.to_string_lossy();
    shell_escape(&text)
}

fn shell_escape(text: &str) -> String {
    if text.is_empty() {
        return "''".to_owned();
    }
    if text.bytes().all(is_shell_safe_byte) {
        return text.to_owned();
    }
    let escaped = text.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn is_shell_safe_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'_' | b'-' | b'.' | b'/' | b':' | b'=' | b'@' | b'+' | b','
        )
}

pub(crate) fn truncate_stderr(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_STDERR_SNIPPET_CHARS {
        return trimmed.to_owned();
    }
    let truncated: String = trimmed.chars().take(MAX_STDERR_SNIPPET_CHARS).collect();
    format!("{truncated}...")
}

fn format_exit_status(code: Option<i32>) -> String {
    match code {
        Some(value) => format!("Exit-Code {value}"),
        None => "durch Signal beendet".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BetweenTrackPause, Confidence};

    fn sample_track(index: u32, duration_sec: f64) -> TrackInfo {
        TrackInfo {
            index,
            path: PathBuf::from(format!("track{index}.mp3")),
            duration_sec,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(320_000),
            silence_intervals: Vec::new(),
        }
    }

    fn sample_split(track_index: u32, ts: f64, pause: f64) -> InternalSplit {
        InternalSplit {
            track_index,
            llm_timestamp_sec: ts,
            snapped_timestamp_sec: ts,
            pause_duration_sec: pause,
            anchor_before: String::new(),
            anchor_after: String::new(),
            reason: String::new(),
            confidence: Confidence::High,
            warning: None,
        }
    }

    fn reference_metadata() -> AudioMetadata {
        AudioMetadata {
            title: "Kapitel 58".to_owned(),
            album: "Der Antichrist".to_owned(),
            artist: "Friedrich Nietzsche".to_owned(),
            album_artist: "Friedrich Nietzsche".to_owned(),
            description: "Der Antichrist - Kapitel 58".to_owned(),
            track_number: Some(59),
            output_filename: "Der Antichrist - Fluch auf das Christenthum - Kapitel 58.mp3"
                .to_owned(),
        }
    }

    #[test]
    fn single_track_without_splits_or_cover() {
        let plan = MergePlan::new(
            vec![sample_track(1, 5.0)],
            AudioMetadata::default(),
            EncodingProfile::default(),
        );
        let graph = build_filter_graph(&plan).expect("graph should build");
        assert_eq!(graph.concat_segments, 1);
        assert_eq!(graph.pause_segments, 0);
        assert_eq!(graph.applied_internal_splits, 0);
        assert_eq!(
            graph.script,
            "[0:a]aformat=sample_rates=44100:channel_layouts=stereo,asetpts=PTS-STARTPTS[seg0];\
             [seg0]concat=n=1:v=0:a=1[out]"
        );

        let spec = build_ffmpeg_command(&plan, Path::new("out.mp3"), &ExportOptions::default())
            .expect("command should build");
        assert!(!spec.uses_filter_script);
        let args: Vec<String> = spec
            .preview_args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|arg| arg == "attached_pic"));
        assert!(!args.iter().any(|arg| arg == "-metadata"));
        assert!(args.windows(2).any(|w| w == ["-c:a", "libmp3lame"]));
        assert!(args.windows(2).any(|w| w == ["-b:a", "320k"]));
        assert!(args.windows(2).any(|w| w == ["-write_xing", "0"]));
        assert!(args.windows(2).any(|w| w == ["-id3v2_version", "3"]));
    }

    #[test]
    fn two_tracks_with_pause_cover_and_all_id3_tags() {
        let encoding = EncodingProfile {
            cover_path: Some(PathBuf::from("cover.png")),
            ..EncodingProfile::default()
        };
        let mut plan = MergePlan::new(
            vec![sample_track(1, 3.0), sample_track(2, 4.0)],
            reference_metadata(),
            encoding,
        );
        plan.between_track_pauses.push(BetweenTrackPause {
            after_track_index: 1,
            duration_sec: 1.5,
            reason: "Kapitelwechsel".to_owned(),
        });

        let options = ExportOptions::default().with_overwrite(true);
        let spec = build_ffmpeg_command(
            &plan,
            Path::new("Der Antichrist - Kapitel 58.mp3"),
            &options,
        )
        .expect("command should build");
        assert_eq!(spec.filter_graph.concat_segments, 3);
        assert_eq!(spec.filter_graph.pause_segments, 1);
        assert_eq!(spec.expected_duration_sec, 8.5);

        let args: Vec<String> = spec
            .preview_args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "-y");
        assert!(args.windows(2).any(|w| w == ["-map", "[out]"]));
        assert!(args.windows(2).any(|w| w == ["-map", "2:v"]));
        assert!(args.windows(2).any(|w| w == ["-map_metadata", "0"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["-disposition:v", "attached_pic"])
        );
        for expected in [
            "title=Kapitel 58",
            "album=Der Antichrist",
            "artist=Friedrich Nietzsche",
            "album_artist=Friedrich Nietzsche",
            "description=Der Antichrist - Kapitel 58",
            "track=59",
        ] {
            assert!(
                args.windows(2).any(|w| w == ["-metadata", expected]),
                "fehlendes Metadata-Flag: {expected}"
            );
        }
    }

    #[test]
    fn six_tracks_with_mixed_splits_fades_and_zero_pause_handling() {
        let tracks = (1..=6).map(|idx| sample_track(idx, 10.0)).collect();
        let mut plan = MergePlan::new(tracks, AudioMetadata::default(), EncodingProfile::default());
        plan.between_track_pauses = vec![
            BetweenTrackPause {
                after_track_index: 1,
                duration_sec: 1.0,
                reason: String::new(),
            },
            BetweenTrackPause {
                after_track_index: 3,
                duration_sec: 2.0,
                reason: String::new(),
            },
            BetweenTrackPause {
                after_track_index: 4,
                duration_sec: 0.0,
                reason: String::new(),
            },
        ];
        // Absichtlich unsortiert; Track 2 hat 1 Split, Track 5 hat 3 Splits + 1 Pause=0.0
        plan.internal_splits = vec![
            sample_split(5, 8.0, 2.5),
            sample_split(5, 2.0, 0.8),
            sample_split(5, 5.0, 1.2),
            sample_split(5, 6.5, 0.0),
            sample_split(2, 4.0, 1.5),
        ];

        let graph = build_filter_graph(&plan).expect("graph should build");
        assert_eq!(graph.applied_internal_splits, 4);
        assert_eq!(graph.pause_segments, 6);
        assert_eq!(graph.concat_segments, 16);
        assert!(graph.script.contains("asplit=2[t1_in0][t1_in1]"));
        assert!(
            graph
                .script
                .contains("asplit=4[t4_in0][t4_in1][t4_in2][t4_in3]")
        );
        assert!(graph.script.contains("afade=t=out:st=3.99:d=0.01"));
        assert!(graph.script.contains("afade=t=in:st=0:d=0.01"));
        assert!(graph.script.contains("atrim=start=8,asetpts=PTS-STARTPTS"));
        assert!(!graph.script.contains("6.5"));
        assert!(graph.script.contains("concat=n=16:v=0:a=1[out]"));
    }

    #[test]
    fn micro_fade_disabled_and_short_segment_skip_afade() {
        let mut plan = MergePlan::new(
            vec![sample_track(1, 1.0)],
            AudioMetadata::default(),
            EncodingProfile {
                micro_fade_ms: 0,
                ..EncodingProfile::default()
            },
        );
        plan.internal_splits.push(sample_split(1, 0.5, 1.0));
        let no_fade_graph = build_filter_graph(&plan).expect("no-fade graph");
        assert!(!no_fade_graph.script.contains("afade="));

        plan.encoding.micro_fade_ms = 100;
        plan.internal_splits = vec![sample_split(1, 0.15, 1.0)];
        let short_seg_graph = build_filter_graph(&plan).expect("short-segment graph");
        // Erstes Segment (0.15 s < 2 * 0.10 s) ohne Fade, zweites Segment (0.85 s) mit Fade-In
        assert!(!short_seg_graph.script.contains("afade=t=out"));
        assert!(short_seg_graph.script.contains("afade=t=in:st=0:d=0.1"));
    }

    #[test]
    fn encoding_flags_respect_write_xing_and_id3v2_version() {
        let plan = MergePlan::new(
            vec![sample_track(1, 2.0)],
            AudioMetadata::default(),
            EncodingProfile {
                bitrate: "192k".to_owned(),
                write_xing: true,
                id3v2_version: 4,
                ..EncodingProfile::default()
            },
        );
        let spec = build_ffmpeg_command(&plan, Path::new("out.mp3"), &ExportOptions::default())
            .expect("command should build");
        let args: Vec<String> = spec
            .preview_args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|w| w == ["-b:a", "192k"]));
        assert!(args.windows(2).any(|w| w == ["-write_xing", "1"]));
        assert!(args.windows(2).any(|w| w == ["-id3v2_version", "4"]));
    }

    #[test]
    fn filter_graph_rejects_empty_tracks_and_invalid_encoding() {
        let empty = MergePlan::new(
            Vec::new(),
            AudioMetadata::default(),
            EncodingProfile::default(),
        );
        assert!(matches!(
            build_filter_graph(&empty),
            Err(FfmpegError::NoTracks)
        ));

        let mut bad_layout = MergePlan::new(
            vec![sample_track(1, 5.0)],
            AudioMetadata::default(),
            EncodingProfile {
                channel_layout: "stereo;evil".to_owned(),
                ..EncodingProfile::default()
            },
        );
        assert!(matches!(
            build_filter_graph(&bad_layout),
            Err(FfmpegError::InvalidEncodingParameter {
                field: "encoding.channel_layout",
                ..
            })
        ));
        bad_layout.encoding.channel_layout = "stereo".to_owned();
        bad_layout.encoding.bitrate = "320k;bad".to_owned();
        assert!(matches!(
            build_filter_graph(&bad_layout),
            Err(FfmpegError::InvalidEncodingParameter {
                field: "encoding.bitrate",
                ..
            })
        ));
    }

    #[test]
    fn filter_graph_rejects_duplicate_pauses_and_invalid_splits() {
        let mut dup_pause = MergePlan::new(
            vec![sample_track(1, 5.0), sample_track(2, 5.0)],
            AudioMetadata::default(),
            EncodingProfile::default(),
        );
        dup_pause.between_track_pauses = vec![
            BetweenTrackPause {
                after_track_index: 1,
                duration_sec: 1.0,
                reason: String::new(),
            },
            BetweenTrackPause {
                after_track_index: 1,
                duration_sec: 2.0,
                reason: String::new(),
            },
        ];
        assert!(matches!(
            build_filter_graph(&dup_pause),
            Err(FfmpegError::DuplicateBetweenTrackPause {
                after_track_index: 1
            })
        ));

        let mut bad_ts = MergePlan::new(
            vec![sample_track(1, 5.0)],
            AudioMetadata::default(),
            EncodingProfile::default(),
        );
        for ts in [0.0, 5.0, 6.0] {
            bad_ts.internal_splits = vec![sample_split(1, ts, 1.0)];
            assert!(matches!(
                build_filter_graph(&bad_ts),
                Err(FfmpegError::InvalidSplitTimestamp { .. })
            ));
        }

        bad_ts.internal_splits = vec![sample_split(1, 2.0, 1.0), sample_split(1, 2.0 + 1e-7, 1.0)];
        assert!(matches!(
            build_filter_graph(&bad_ts),
            Err(FfmpegError::DuplicateOrOverlappingSplit { track_index: 1, .. })
        ));
    }

    #[test]
    fn filter_script_threshold_and_preview_escaping() {
        let mut plan = MergePlan::new(
            vec![sample_track(1, 5.0)],
            AudioMetadata {
                title: "Kapitel (58) 'Test'".to_owned(),
                ..AudioMetadata::default()
            },
            EncodingProfile::default(),
        );
        plan.tracks[0].path = PathBuf::from("dir with spaces/track 1.mp3");

        let inline_spec = build_ffmpeg_command(
            &plan,
            Path::new("out (final).mp3"),
            &ExportOptions::default(),
        )
        .expect("inline spec");
        assert!(!inline_spec.uses_filter_script);
        let one_line = inline_spec.format_shell_preview();
        assert!(one_line.contains("'dir with spaces/track 1.mp3'"));
        assert!(one_line.contains("'title=Kapitel (58) '\\''Test'\\'''"));
        assert!(one_line.contains("'out (final).mp3'"));
        assert!(one_line.contains("-filter_complex "));

        let script_options = ExportOptions::default().with_filter_script_threshold_bytes(10);
        let script_spec = build_ffmpeg_command(&plan, Path::new("out.mp3"), &script_options)
            .expect("script spec");
        assert!(script_spec.uses_filter_script);
        let multi = script_spec.format_multiline_preview();
        assert!(multi.contains("  -filter_complex_script '<filter_graph_script>'"));
        assert!(multi.contains(" \\\n"));
    }

    #[test]
    fn progress_parser_handles_fallbacks_and_monotonicity() {
        let sample = "\
out_time_us=N/A
out_time_ms=-5
out_time=N/A
speed=N/A
progress=continue
out_time_us=2500000
speed=50.5x
total_size=1024
progress=continue
out_time_ms=1000000
speed=40x
progress=continue
out_time=00:00:06.000000
progress=continue
";
        let events = parse_progress_output(sample, 10.0);
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].out_time_sec, 0.0);
        assert_eq!(events[0].fraction, Some(0.0));
        assert_eq!(events[1].out_time_sec, 2.5);
        assert_eq!(events[1].fraction, Some(0.25));
        assert_eq!(events[1].speed, Some(50.5));
        assert_eq!(events[1].total_size_bytes, Some(1024));
        // Monotonie: 1.0 s wird nicht zurückgesetzt
        assert_eq!(events[2].out_time_sec, 2.5);
        // out_time-Fallback (HH:MM:SS.ffffff)
        assert_eq!(events[3].out_time_sec, 6.0);
        assert_eq!(events[3].fraction, Some(0.6));
    }

    #[test]
    fn progress_parser_handles_cover_end_quirk_and_zero_total() {
        let sample = "\
out_time_us=6000000
progress=continue
out_time_us=40000
speed=0.2x
progress=end
";
        let events = parse_progress_output(sample, 10.0);
        assert_eq!(events.len(), 2);
        // FFmpeg attached_pic-Quirk (40 ms bei progress=end) wird auf Gesamtdauer abgeschlossen
        assert_eq!(events[1].out_time_sec, 10.0);
        assert_eq!(events[1].fraction, Some(1.0));
        assert!(events[1].finished);

        let no_total = parse_progress_output("out_time_us=500000\nprogress=end\n", 0.0);
        assert_eq!(no_total[0].fraction, None);
        assert!(no_total[0].finished);
    }

    #[test]
    fn resolve_plan_output_path_sanitizes_traversal() {
        let mut plan = MergePlan::new(
            vec![sample_track(1, 2.0)],
            AudioMetadata {
                output_filename: "../../Kapitel: 58".to_owned(),
                ..AudioMetadata::default()
            },
            EncodingProfile::default(),
        );
        let path = resolve_plan_output_path(Path::new("/tmp/out"), &plan).expect("safe path");
        assert_eq!(path, PathBuf::from("/tmp/out/Kapitel - 58.mp3"));

        plan.metadata.output_filename = "...".to_owned();
        assert!(matches!(
            resolve_plan_output_path(Path::new("/tmp/out"), &plan),
            Err(FfmpegError::Sanitize(_))
        ));
    }

    #[tokio::test]
    async fn export_reports_missing_tool_and_overwrite_protection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let input = dir.path().join("track1.mp3");
        std::fs::write(&input, b"dummy").expect("write input");
        let output = dir.path().join("existing.mp3");
        std::fs::write(&output, b"keep-me").expect("write existing output");

        let mut track = sample_track(1, 1.0);
        track.path = input;
        let plan = MergePlan::new(
            vec![track],
            AudioMetadata::default(),
            EncodingProfile::default(),
        );

        let exists_err = export_merge_plan(&plan, &output, &ExportOptions::default())
            .await
            .expect_err("existing output must fail without overwrite");
        assert!(matches!(
            exists_err,
            FfmpegError::OutputAlreadyExists { .. }
        ));
        assert_eq!(std::fs::read(&output).expect("read output"), b"keep-me");

        let missing_bin_options = ExportOptions::default()
            .with_ffmpeg_bin("/nonexistent/merge-tracks-ffmpeg-binary")
            .with_overwrite(true);
        let tool_err = export_merge_plan(&plan, &output, &missing_bin_options)
            .await
            .expect_err("missing ffmpeg binary must fail");
        assert!(matches!(tool_err, FfmpegError::ToolNotFound { .. }));
        assert!(tool_err.to_string().contains("sudo apt install ffmpeg"));
    }
}

//! Asynchrone Audio-Inspektion (`ffprobe`) und Stille-Erkennung (`ffmpeg silencedetect`).
//!
//! Alle externen Prozesse werden strikt ohne Shell (`sh -c`) über
//! [`tokio::process::Command`] mit expliziten Argument-Arrays ausgeführt.
//! Die Parser- und Format-Prüffunktionen sind rein funktional und ohne
//! Subprozess-Aufrufe unit-testbar.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use serde::Deserialize;
use tokio::process::Command;

use crate::config::{ConfigError, EncodingConfig, SilenceConfig};
use crate::discovery::DiscoveredTrack;
use crate::model::{ModelError, SilenceInterval, TrackInfo};

/// Standard-Aufrufname für `ffmpeg`.
pub const DEFAULT_FFMPEG_BIN: &str = "ffmpeg";

/// Standard-Aufrufname für `ffprobe`.
pub const DEFAULT_FFPROBE_BIN: &str = "ffprobe";

/// Für den MP3-Export zwingend benötigter `ffmpeg`-Audio-Encoder.
pub const REQUIRED_MP3_ENCODER: &str = "libmp3lame";

const MAX_STDERR_SNIPPET_CHARS: usize = 500;
const SILENCE_START_MARKER: &str = "silence_start:";
const SILENCE_END_MARKER: &str = "silence_end:";
const SILENCE_DURATION_MARKER: &str = "silence_duration:";
const HEADER_DURATION_MARKER: &str = "Duration:";

/// Fehler bei der Werkzeugprüfung, `ffprobe`-Analyse oder `silencedetect`-Ausführung.
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    /// Ein benötigtes Hilfsprogramm (`ffmpeg` oder `ffprobe`) wurde nicht gefunden.
    #[error(
        "Hilfsprogramm '{tool}' ('{}') wurde nicht gefunden. Bitte unter Ubuntu installieren: sudo apt install ffmpeg",
        binary.display()
    )]
    ToolNotFound {
        /// Logischer Werkzeugname (`"ffmpeg"` oder `"ffprobe"`).
        tool: &'static str,
        /// Konfigurierter Programmname bzw. -pfad.
        binary: PathBuf,
    },

    /// Ein Hilfsprogramm konnte aus einem anderen Grund nicht gestartet werden.
    #[error(
        "Hilfsprogramm '{tool}' ('{}') konnte nicht gestartet werden: {source}",
        binary.display()
    )]
    ToolSpawnFailed {
        /// Logischer Werkzeugname.
        tool: &'static str,
        /// Konfigurierter Programmname bzw. -pfad.
        binary: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Ein Hilfsprogramm wurde mit einem Exit-Code ungleich `0` beendet.
    #[error(
        "Aufruf von '{tool}' fehlgeschlagen ({}): {stderr}",
        format_exit_status(*status_code)
    )]
    CommandFailed {
        /// Logischer Werkzeugname.
        tool: &'static str,
        /// Exit-Code (falls nicht durch ein Signal beendet).
        status_code: Option<i32>,
        /// Getrimmter und ggf. gekürzter Ausschnitt aus `stderr`.
        stderr: String,
    },

    /// Der benötigte Audio-Encoder fehlt in der installierten `ffmpeg`-Version.
    #[error(
        "FFmpeg wurde ohne den erforderlichen Audio-Encoder '{encoder}' erstellt. Bitte unter Ubuntu installieren: sudo apt install ffmpeg"
    )]
    MissingEncoder {
        /// Name des fehlenden Encoders (z. B. `"libmp3lame"`).
        encoder: &'static str,
    },

    /// Die angegebene Audiodatei existiert nicht oder ist keine reguläre Datei.
    #[error("Audiodatei '{}' wurde nicht gefunden oder ist keine reguläre Datei", path.display())]
    FileNotFound {
        /// Gesuchter Dateipfad.
        path: PathBuf,
    },

    /// Die übergebene `SilenceConfig` ist ungültig.
    #[error(transparent)]
    InvalidSilenceConfig(#[from] ConfigError),

    /// Die JSON-Ausgabe von `ffprobe` konnte nicht geparst werden.
    #[error("Ausgabe von ffprobe konnte nicht als JSON geparst werden: {source}")]
    ParseFfprobeJson {
        /// Ursprünglicher JSON-Fehler.
        #[source]
        source: serde_json::Error,
    },

    /// `ffprobe` hat keinen Audio-Stream in der Datei gefunden.
    #[error("In der Mediendatei wurde kein Audio-Stream gefunden")]
    NoAudioStream,

    /// Ein erforderliches Feld in der `ffprobe`-Ausgabe fehlt oder ist ungültig.
    #[error("Ungültiges oder fehlendes ffprobe-Feld '{field}': {reason}")]
    InvalidProbeField {
        /// Name des betroffenen Felds.
        field: &'static str,
        /// Verständliche Fehlerbeschreibung.
        reason: String,
    },

    /// Die `silencedetect`-Ausgabe auf `stderr` konnte nicht interpretiert werden.
    #[error("Ungültige silencedetect-Ausgabe in Zeile '{line}': {reason}")]
    ParseSilenceDetect {
        /// Betroffene Zeile (oder `"EOF"` bei unvollständigem Abschluss).
        line: String,
        /// Verständliche Fehlerbeschreibung.
        reason: String,
    },

    /// Ein erzeugtes Domänenobjekt (z. B. [`SilenceInterval`] oder [`TrackInfo`]) ist ungültig.
    #[error(transparent)]
    InvalidModel(#[from] ModelError),
}

/// Konfigurierbare Programm-Pfade für `ffmpeg` und `ffprobe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTools {
    /// Programmname oder Pfad zu `ffmpeg`.
    pub ffmpeg_bin: PathBuf,
    /// Programmname oder Pfad zu `ffprobe`.
    pub ffprobe_bin: PathBuf,
}

impl Default for AudioTools {
    fn default() -> Self {
        Self {
            ffmpeg_bin: PathBuf::from(DEFAULT_FFMPEG_BIN),
            ffprobe_bin: PathBuf::from(DEFAULT_FFPROBE_BIN),
        }
    }
}

impl AudioTools {
    /// Erstellt eine neue [`AudioTools`]-Instanz mit expliziten Pfaden (u. a. für Tests).
    #[must_use]
    pub fn new(ffmpeg_bin: impl Into<PathBuf>, ffprobe_bin: impl Into<PathBuf>) -> Self {
        Self {
            ffmpeg_bin: ffmpeg_bin.into(),
            ffprobe_bin: ffprobe_bin.into(),
        }
    }

    /// Prüft Verfügbarkeit von `ffmpeg`, `ffprobe` sowie des Audio-Encoders `libmp3lame`.
    pub async fn check_availability(&self) -> Result<AudioToolchainInfo, AudioError> {
        let version_arg = [OsString::from("-version")];
        let ffmpeg_out = run_command("ffmpeg", &self.ffmpeg_bin, &version_arg).await?;
        let ffprobe_out = run_command("ffprobe", &self.ffprobe_bin, &version_arg).await?;

        let encoder_args = [OsString::from("-hide_banner"), OsString::from("-encoders")];
        let encoders_out = run_command("ffmpeg", &self.ffmpeg_bin, &encoder_args).await?;
        let encoders_stdout = String::from_utf8_lossy(&encoders_out.stdout);
        let has_libmp3lame = has_audio_encoder(&encoders_stdout, REQUIRED_MP3_ENCODER);
        if !has_libmp3lame {
            return Err(AudioError::MissingEncoder {
                encoder: REQUIRED_MP3_ENCODER,
            });
        }

        Ok(AudioToolchainInfo {
            ffmpeg_version: first_non_empty_line(&String::from_utf8_lossy(&ffmpeg_out.stdout)),
            ffprobe_version: first_non_empty_line(&String::from_utf8_lossy(&ffprobe_out.stdout)),
            has_libmp3lame,
        })
    }

    /// Ermittelt technische Audiodaten und Tags einer Datei asynchron über `ffprobe`.
    pub async fn probe_audio(&self, path: &Path) -> Result<AudioProbe, AudioError> {
        ensure_file_exists(path)?;
        let args = build_ffprobe_args(path);
        let output = run_command("ffprobe", &self.ffprobe_bin, &args).await?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_ffprobe_json(&stdout)
    }

    /// Erkennt Stille-Intervalle in einer Audiodatei über `ffmpeg silencedetect`.
    pub async fn detect_silence(
        &self,
        path: &Path,
        config: &SilenceConfig,
    ) -> Result<Vec<SilenceInterval>, AudioError> {
        self.detect_silence_with_duration(path, config, None).await
    }

    /// Erkennt Stille-Intervalle und nutzt optional `duration_sec` für „Stille bis Dateiende“.
    pub async fn detect_silence_with_duration(
        &self,
        path: &Path,
        config: &SilenceConfig,
        duration_sec: Option<f64>,
    ) -> Result<Vec<SilenceInterval>, AudioError> {
        config.validate()?;
        ensure_file_exists(path)?;
        let args = build_silencedetect_args(path, config);
        let output = run_command("ffmpeg", &self.ffmpeg_bin, &args).await?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        parse_silencedetect_output(&stderr, duration_sec)
    }

    /// Führt `ffprobe` und `silencedetect` für einen Track aus und liefert das validierte Ergebnis.
    pub async fn inspect_track(
        &self,
        index: u32,
        path: &Path,
        silence_config: &SilenceConfig,
    ) -> Result<InspectedTrack, AudioError> {
        let probe = self.probe_audio(path).await?;
        let silence_intervals = self
            .detect_silence_with_duration(path, silence_config, Some(probe.duration_sec))
            .await?;
        let track_info = probe.to_track_info(index, path.to_path_buf(), silence_intervals);
        track_info.validate()?;
        Ok(InspectedTrack { track_info, probe })
    }

    /// Inspiziert mehrere erkannte Tracks und erstellt einen Bericht zu Format-Unterschieden.
    pub async fn inspect_tracks(
        &self,
        tracks: &[DiscoveredTrack],
        silence_config: &SilenceConfig,
    ) -> Result<TrackInspectionResult, AudioError> {
        silence_config.validate()?;
        let mut inspected = Vec::with_capacity(tracks.len());
        for track in tracks {
            inspected.push(
                self.inspect_track(track.index, &track.path, silence_config)
                    .await?,
            );
        }
        let format_report = AudioFormatReport::from_pairs(
            inspected
                .iter()
                .map(|item| (item.probe.sample_rate, item.probe.channel_layout.as_str())),
        );
        Ok(TrackInspectionResult {
            tracks: inspected,
            format_report,
        })
    }
}

/// Ergebnis der lokalen Werkzeug-Verfügbarkeitsprüfung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioToolchainInfo {
    /// Erste Versionszeile von `ffmpeg -version`.
    pub ffmpeg_version: String,
    /// Erste Versionszeile von `ffprobe -version`.
    pub ffprobe_version: String,
    /// Gibt an, ob der Encoder `libmp3lame` verfügbar ist.
    pub has_libmp3lame: bool,
}

/// Durch `ffprobe` ermittelte technische Metadaten und Tags eines Audio-Tracks.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioProbe {
    /// Dauer in Sekunden.
    pub duration_sec: f64,
    /// Abtastrate in Hz.
    pub sample_rate: u32,
    /// Anzahl der Audiokanäle.
    pub channels: u32,
    /// Kanal-Layout (z. B. `"mono"`, `"stereo"`).
    pub channel_layout: String,
    /// Erkannter Audio-Codec (z. B. `"mp3"`).
    pub codec: String,
    /// Optionale Bitrate in Bit pro Sekunde.
    pub bitrate_bps: Option<u64>,
    /// Vorhandene Container- und Stream-Tags (Format-Tags überschreiben Stream-Tags).
    pub tags: BTreeMap<String, String>,
}

impl AudioProbe {
    /// Sucht ein Tag exakt und bei Nicht-Treffer ASCII-case-insensitiv.
    #[must_use]
    pub fn tag(&self, key: &str) -> Option<&str> {
        if let Some(value) = self.tags.get(key) {
            return Some(value.as_str());
        }
        self.tags
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    /// Überführt die `ffprobe`-Daten durch Klonen in ein [`TrackInfo`].
    #[must_use]
    pub fn to_track_info(
        &self,
        index: u32,
        path: PathBuf,
        silence_intervals: Vec<SilenceInterval>,
    ) -> TrackInfo {
        TrackInfo {
            index,
            path,
            duration_sec: self.duration_sec,
            sample_rate: self.sample_rate,
            channel_layout: self.channel_layout.clone(),
            codec: Some(self.codec.clone()),
            bitrate_bps: self.bitrate_bps,
            silence_intervals,
        }
    }

    /// Überführt die `ffprobe`-Daten ohne zusätzliche Kopien in ein [`TrackInfo`].
    #[must_use]
    pub fn into_track_info(
        self,
        index: u32,
        path: PathBuf,
        silence_intervals: Vec<SilenceInterval>,
    ) -> TrackInfo {
        TrackInfo {
            index,
            path,
            duration_sec: self.duration_sec,
            sample_rate: self.sample_rate,
            channel_layout: self.channel_layout,
            codec: Some(self.codec),
            bitrate_bps: self.bitrate_bps,
            silence_intervals,
        }
    }
}

/// Übersicht über vorgefundene Sample-Rates und Kanal-Layouts mehrerer Tracks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AudioFormatReport {
    /// Alle erkannten Sample-Rates (sortiert und eindeutig).
    pub sample_rates: BTreeSet<u32>,
    /// Alle erkannten Kanal-Layouts (sortiert und eindeutig).
    pub channel_layouts: BTreeSet<String>,
    /// `true`, wenn mehr als eine Sample-Rate vorkommt.
    pub heterogeneous_sample_rates: bool,
    /// `true`, wenn mehr als ein Kanal-Layout vorkommt.
    pub heterogeneous_channel_layouts: bool,
}

impl AudioFormatReport {
    /// Erstellt einen Format-Bericht aus einer Liste von [`TrackInfo`]-Einträgen.
    #[must_use]
    pub fn from_tracks(tracks: &[TrackInfo]) -> Self {
        Self::from_pairs(
            tracks
                .iter()
                .map(|track| (track.sample_rate, track.channel_layout.as_str())),
        )
    }

    /// Erstellt einen Format-Bericht aus einer Liste von [`AudioProbe`]-Einträgen.
    #[must_use]
    pub fn from_probes(probes: &[AudioProbe]) -> Self {
        Self::from_pairs(
            probes
                .iter()
                .map(|probe| (probe.sample_rate, probe.channel_layout.as_str())),
        )
    }

    fn from_pairs<'a>(pairs: impl Iterator<Item = (u32, &'a str)>) -> Self {
        let mut sample_rates = BTreeSet::new();
        let mut channel_layouts = BTreeSet::new();
        for (rate, layout) in pairs {
            sample_rates.insert(rate);
            channel_layouts.insert(layout.to_owned());
        }
        Self {
            heterogeneous_sample_rates: sample_rates.len() > 1,
            heterogeneous_channel_layouts: channel_layouts.len() > 1,
            sample_rates,
            channel_layouts,
        }
    }

    /// Gibt `true` zurück, wenn Sample-Rates oder Kanal-Layouts uneinheitlich sind.
    #[must_use]
    pub fn is_heterogeneous(&self) -> bool {
        self.heterogeneous_sample_rates || self.heterogeneous_channel_layouts
    }

    /// Gibt `true` zurück, wenn die Eingabe-Tracks auf `target` normalisiert werden müssen.
    #[must_use]
    pub fn needs_normalization(&self, target: &EncodingConfig) -> bool {
        let rate_mismatch = self
            .sample_rates
            .iter()
            .any(|rate| *rate != target.sample_rate);
        let layout_mismatch = self
            .channel_layouts
            .iter()
            .any(|layout| !layout.eq_ignore_ascii_case(&target.channel_layout));
        self.is_heterogeneous() || rate_mismatch || layout_mismatch
    }

    /// Liefert verständliche Warnmeldungen zu heterogenen Formaten für Review und Logging.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut messages = Vec::new();
        if self.heterogeneous_sample_rates {
            let rates = self
                .sample_rates
                .iter()
                .map(|rate| format!("{rate} Hz"))
                .collect::<Vec<_>>()
                .join(", ");
            messages.push(format!(
                "Unterschiedliche Sample-Rates erkannt ({rates}); Normalisierung auf Zielformat erforderlich."
            ));
        }
        if self.heterogeneous_channel_layouts {
            let layouts = self
                .channel_layouts
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            messages.push(format!(
                "Unterschiedliche Kanal-Layouts erkannt ({layouts}); Normalisierung auf Zielformat erforderlich."
            ));
        }
        messages
    }
}

/// Kombiniertes Inspektionsergebnis eines einzelnen Tracks.
#[derive(Debug, Clone, PartialEq)]
pub struct InspectedTrack {
    /// Für den `MergePlan` vorbereitetes Track-Modell inkl. Stille-Intervallen.
    pub track_info: TrackInfo,
    /// Roh-Ergebnis aus `ffprobe` inkl. aller Tags und Kanalanzahl.
    pub probe: AudioProbe,
}

/// Gesamtergebnis der Inspektion mehrerer Tracks inkl. Format-Homogenitätsbericht.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackInspectionResult {
    /// Alle inspizierten Tracks in Eingabereihenfolge.
    pub tracks: Vec<InspectedTrack>,
    /// Zusammenfassung erkannter Sample-Rates und Kanal-Layouts.
    pub format_report: AudioFormatReport,
}

impl TrackInspectionResult {
    /// Extrahiert die [`TrackInfo`]-Einträge in derselben Reihenfolge.
    #[must_use]
    pub fn into_track_infos(self) -> Vec<TrackInfo> {
        self.tracks
            .into_iter()
            .map(|item| item.track_info)
            .collect()
    }
}

/// Prüft Verfügbarkeit von `ffmpeg`, `ffprobe` und `libmp3lame` über Standard-Pfade.
pub async fn check_audio_tools() -> Result<AudioToolchainInfo, AudioError> {
    AudioTools::default().check_availability().await
}

/// Ermittelt technische Audiodaten und Tags über das Standard-`ffprobe`.
pub async fn probe_audio(path: &Path) -> Result<AudioProbe, AudioError> {
    AudioTools::default().probe_audio(path).await
}

/// Erkennt Stille-Intervalle über das Standard-`ffmpeg`.
pub async fn detect_silence(
    path: &Path,
    config: &SilenceConfig,
) -> Result<Vec<SilenceInterval>, AudioError> {
    AudioTools::default().detect_silence(path, config).await
}

/// Erkennt Stille-Intervalle mit optionaler Gesamtdauer für „Stille bis Dateiende“.
pub async fn detect_silence_with_duration(
    path: &Path,
    config: &SilenceConfig,
    duration_sec: Option<f64>,
) -> Result<Vec<SilenceInterval>, AudioError> {
    AudioTools::default()
        .detect_silence_with_duration(path, config, duration_sec)
        .await
}

/// Inspiziert einen einzelnen Track über Standard-`ffmpeg`/`ffprobe`.
pub async fn inspect_track(
    index: u32,
    path: &Path,
    silence_config: &SilenceConfig,
) -> Result<InspectedTrack, AudioError> {
    AudioTools::default()
        .inspect_track(index, path, silence_config)
        .await
}

/// Inspiziert mehrere Tracks über Standard-`ffmpeg`/`ffprobe`.
pub async fn inspect_tracks(
    tracks: &[DiscoveredTrack],
    silence_config: &SilenceConfig,
) -> Result<TrackInspectionResult, AudioError> {
    AudioTools::default()
        .inspect_tracks(tracks, silence_config)
        .await
}

/// Prüft, ob die Ausgabe von `ffmpeg -hide_banner -encoders` einen bestimmten Audio-Encoder enthält.
#[must_use]
pub fn has_audio_encoder(encoders_stdout: &str, encoder_name: &str) -> bool {
    if encoder_name.is_empty() || encoder_name == "=" {
        return false;
    }
    encoders_stdout
        .lines()
        .any(|line| is_audio_encoder_line(line, encoder_name))
}

/// Formatiert den `silencedetect`-Filterstring für `ffmpeg -af`.
#[must_use]
pub fn format_silencedetect_filter(config: &SilenceConfig) -> String {
    let noise_db = normalize_signed_zero(config.noise_db);
    let min_duration = normalize_signed_zero(config.min_duration_sec);
    format!("silencedetect=noise={noise_db}dB:d={min_duration}")
}

/// Parst die JSON-Ausgabe von `ffprobe -show_format -show_streams` in ein [`AudioProbe`].
pub fn parse_ffprobe_json(json: &str) -> Result<AudioProbe, AudioError> {
    let raw: RawFfprobeOutput =
        serde_json::from_str(json).map_err(|source| AudioError::ParseFfprobeJson { source })?;
    let stream = raw
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"))
        .ok_or(AudioError::NoAudioStream)?;
    parse_audio_stream_probe(stream, raw.format.as_ref())
}

fn parse_audio_stream_probe(
    stream: &RawFfprobeStream,
    format: Option<&RawFfprobeFormat>,
) -> Result<AudioProbe, AudioError> {
    let codec = parse_required_non_empty("streams.codec_name", stream.codec_name.as_deref())?;
    let sample_rate = parse_sample_rate(stream.sample_rate.as_deref())?;
    let (channels, channel_layout) =
        resolve_channels_and_layout(stream.channels, stream.channel_layout.as_deref())?;
    let duration_sec = parse_duration(
        format.and_then(|f| f.duration.as_deref()),
        stream.duration.as_deref(),
    )?;
    let bitrate_bps = parse_bitrate(
        stream.bit_rate.as_deref(),
        format.and_then(|f| f.bit_rate.as_deref()),
    )?;
    let tags = merge_tags(stream.tags.as_ref(), format.and_then(|f| f.tags.as_ref()));

    Ok(AudioProbe {
        duration_sec,
        sample_rate,
        channels,
        channel_layout,
        codec,
        bitrate_bps,
        tags,
    })
}

/// Parst `stderr`-Ausgaben von `ffmpeg silencedetect` in strukturierte [`SilenceInterval`]-Einträge.
///
/// Unterstützt auch `\r`-getrennte Fortschrittszeilen sowie den Sonderfall
/// „Stille bis Dateiende“ (über `total_duration_sec`, `time=` oder `Duration:`).
pub fn parse_silencedetect_output(
    stderr: &str,
    total_duration_sec: Option<f64>,
) -> Result<Vec<SilenceInterval>, AudioError> {
    validate_total_duration(total_duration_sec)?;
    let mut state = SilenceParseState::default();
    for raw_line in stderr.split(['\n', '\r']) {
        let line = raw_line.trim();
        if !line.is_empty() {
            state.process_line(line)?;
        }
    }
    state.finish(total_duration_sec)
}

#[derive(Debug, Deserialize)]
struct RawFfprobeOutput {
    #[serde(default)]
    streams: Vec<RawFfprobeStream>,
    format: Option<RawFfprobeFormat>,
}

#[derive(Debug, Deserialize)]
struct RawFfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    sample_rate: Option<String>,
    channels: Option<u32>,
    channel_layout: Option<String>,
    duration: Option<String>,
    bit_rate: Option<String>,
    tags: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize)]
struct RawFfprobeFormat {
    duration: Option<String>,
    bit_rate: Option<String>,
    tags: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Default)]
struct SilenceParseState {
    intervals: Vec<SilenceInterval>,
    pending_start: Option<f64>,
    header_duration: Option<f64>,
    last_progress_time: Option<f64>,
}

impl SilenceParseState {
    fn process_line(&mut self, line: &str) -> Result<(), AudioError> {
        if let Some(dur) = extract_header_duration(line) {
            self.header_duration = Some(dur);
        }
        if let Some(progress) = extract_progress_time(line) {
            self.last_progress_time = Some(progress);
        }
        if let Some(start_raw) = find_value_token(line, SILENCE_START_MARKER) {
            let start = parse_finite_f64(start_raw, line, "silence_start")?;
            self.pending_start = Some(start.max(0.0));
        }
        if let Some(end_raw) = find_value_token(line, SILENCE_END_MARKER) {
            self.handle_silence_end(line, end_raw)?;
        }
        Ok(())
    }

    fn handle_silence_end(&mut self, line: &str, end_raw: &str) -> Result<(), AudioError> {
        let end = parse_finite_f64(end_raw, line, "silence_end")?.max(0.0);
        let parsed_duration = match find_value_token(line, SILENCE_DURATION_MARKER) {
            Some(dur_raw) => Some(parse_non_negative_f64(dur_raw, line, "silence_duration")?),
            None => None,
        };
        let start = resolve_silence_start(self.pending_start.take(), end, parsed_duration, line)?;
        let interval = SilenceInterval::from_bounds(start, end.max(start))?;
        self.intervals.push(interval);
        Ok(())
    }

    fn finish(
        mut self,
        total_duration_sec: Option<f64>,
    ) -> Result<Vec<SilenceInterval>, AudioError> {
        if let Some(start) = self.pending_start {
            let end = total_duration_sec
                .or(self.last_progress_time)
                .or(self.header_duration)
                .ok_or_else(|| AudioError::ParseSilenceDetect {
                    line: "EOF".to_owned(),
                    reason: "Stille bis Dateiende erkannt, aber keine Gesamtdauer bekannt"
                        .to_owned(),
                })?;
            let interval = SilenceInterval::from_bounds(start, end.max(start))?;
            self.intervals.push(interval);
        }
        Ok(self.intervals)
    }
}

fn build_ffprobe_args(path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("-v"),
        OsString::from("quiet"),
        OsString::from("-print_format"),
        OsString::from("json"),
        OsString::from("-show_format"),
        OsString::from("-show_streams"),
        OsString::from("-i"),
        path.as_os_str().to_os_string(),
    ]
}

fn build_silencedetect_args(path: &Path, config: &SilenceConfig) -> Vec<OsString> {
    vec![
        OsString::from("-hide_banner"),
        OsString::from("-i"),
        path.as_os_str().to_os_string(),
        OsString::from("-af"),
        OsString::from(format_silencedetect_filter(config)),
        OsString::from("-f"),
        OsString::from("null"),
        OsString::from("-"),
    ]
}

async fn run_command(
    tool: &'static str,
    binary: &Path,
    args: &[OsString],
) -> Result<Output, AudioError> {
    let output = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|source| map_spawn_error(tool, binary, source))?;

    if !output.status.success() {
        return Err(AudioError::CommandFailed {
            tool,
            status_code: output.status.code(),
            stderr: truncate_stderr(&output.stderr),
        });
    }
    Ok(output)
}

fn map_spawn_error(tool: &'static str, binary: &Path, source: std::io::Error) -> AudioError {
    if source.kind() == ErrorKind::NotFound {
        return AudioError::ToolNotFound {
            tool,
            binary: binary.to_path_buf(),
        };
    }
    AudioError::ToolSpawnFailed {
        tool,
        binary: binary.to_path_buf(),
        source,
    }
}

fn ensure_file_exists(path: &Path) -> Result<(), AudioError> {
    if !path.is_file() {
        return Err(AudioError::FileNotFound {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn is_audio_encoder_line(line: &str, encoder_name: &str) -> bool {
    let mut tokens = line.split_whitespace();
    let Some(flags) = tokens.next() else {
        return false;
    };
    let Some(name) = tokens.next() else {
        return false;
    };
    is_audio_encoder_flags(flags) && name == encoder_name
}

fn is_audio_encoder_flags(flags: &str) -> bool {
    flags.len() >= 2
        && flags.starts_with('A')
        && flags
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte == b'.')
}

fn normalize_signed_zero(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}

fn first_non_empty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn truncate_stderr(bytes: &[u8]) -> String {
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

fn parse_required_non_empty(field: &'static str, raw: Option<&str>) -> Result<String, AudioError> {
    let value = raw.map(str::trim).unwrap_or_default();
    if value.is_empty() {
        return Err(AudioError::InvalidProbeField {
            field,
            reason: "Wert fehlt oder ist leer".to_owned(),
        });
    }
    Ok(value.to_owned())
}

fn parse_sample_rate(raw: Option<&str>) -> Result<u32, AudioError> {
    let text = parse_required_non_empty("streams.sample_rate", raw)?;
    let rate = text
        .parse::<u32>()
        .map_err(|_| AudioError::InvalidProbeField {
            field: "streams.sample_rate",
            reason: format!("keine gültige Ganzzahl: '{text}'"),
        })?;
    if rate == 0 {
        return Err(AudioError::InvalidProbeField {
            field: "streams.sample_rate",
            reason: "muss größer als 0 sein".to_owned(),
        });
    }
    Ok(rate)
}

fn resolve_channels_and_layout(
    channels: Option<u32>,
    raw_layout: Option<&str>,
) -> Result<(u32, String), AudioError> {
    let layout = raw_layout
        .map(str::trim)
        .filter(|val| !val.is_empty() && !val.eq_ignore_ascii_case("unknown"));

    match (channels, layout) {
        (Some(0), _) => Err(AudioError::InvalidProbeField {
            field: "streams.channels",
            reason: "muss größer als 0 sein".to_owned(),
        }),
        (Some(count), Some(name)) => Ok((count, name.to_owned())),
        (Some(count), None) => Ok((count, infer_channel_layout(count))),
        (None, Some(name)) => Ok((infer_channel_count(name)?, name.to_owned())),
        (None, None) => Err(AudioError::InvalidProbeField {
            field: "streams.channels",
            reason: "weder channels noch channel_layout vorhanden".to_owned(),
        }),
    }
}

fn infer_channel_layout(channels: u32) -> String {
    match channels {
        1 => "mono".to_owned(),
        2 => "stereo".to_owned(),
        count => format!("{count}c"),
    }
}

fn infer_channel_count(layout: &str) -> Result<u32, AudioError> {
    if layout.eq_ignore_ascii_case("mono") {
        return Ok(1);
    }
    if layout.eq_ignore_ascii_case("stereo") {
        return Ok(2);
    }
    Err(AudioError::InvalidProbeField {
        field: "streams.channels",
        reason: format!("Kanalanzahl konnte aus Layout '{layout}' nicht abgeleitet werden"),
    })
}

fn parse_duration(
    format_duration: Option<&str>,
    stream_duration: Option<&str>,
) -> Result<f64, AudioError> {
    if let Some(value) = parse_optional_f64_field("format.duration", format_duration)? {
        return Ok(value);
    }
    if let Some(value) = parse_optional_f64_field("streams.duration", stream_duration)? {
        return Ok(value);
    }
    Err(AudioError::InvalidProbeField {
        field: "duration",
        reason: "weder format.duration noch streams.duration vorhanden".to_owned(),
    })
}

fn parse_optional_f64_field(
    field: &'static str,
    raw: Option<&str>,
) -> Result<Option<f64>, AudioError> {
    let Some(text) = clean_optional_ffprobe_value(raw) else {
        return Ok(None);
    };
    let value = text
        .parse::<f64>()
        .map_err(|_| AudioError::InvalidProbeField {
            field,
            reason: format!("keine gültige Zahl: '{text}'"),
        })?;
    if !value.is_finite() || value < 0.0 {
        return Err(AudioError::InvalidProbeField {
            field,
            reason: format!("muss endlich und >= 0 sein (gefunden: {value})"),
        });
    }
    Ok(Some(value))
}

fn parse_bitrate(
    stream_bitrate: Option<&str>,
    format_bitrate: Option<&str>,
) -> Result<Option<u64>, AudioError> {
    if let Some(value) = parse_optional_u64_field("streams.bit_rate", stream_bitrate)? {
        return Ok(Some(value));
    }
    parse_optional_u64_field("format.bit_rate", format_bitrate)
}

fn parse_optional_u64_field(
    field: &'static str,
    raw: Option<&str>,
) -> Result<Option<u64>, AudioError> {
    let Some(text) = clean_optional_ffprobe_value(raw) else {
        return Ok(None);
    };
    let value = text
        .parse::<u64>()
        .map_err(|_| AudioError::InvalidProbeField {
            field,
            reason: format!("keine gültige positive Ganzzahl: '{text}'"),
        })?;
    Ok((value > 0).then_some(value))
}

fn clean_optional_ffprobe_value(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim)
        .filter(|val| !val.is_empty() && !val.eq_ignore_ascii_case("N/A"))
}

fn merge_tags(
    stream_tags: Option<&BTreeMap<String, String>>,
    format_tags: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    if let Some(tags) = stream_tags {
        merged.extend(tags.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    if let Some(tags) = format_tags {
        merged.extend(tags.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    merged
}

fn validate_total_duration(total_duration_sec: Option<f64>) -> Result<(), AudioError> {
    if let Some(duration) = total_duration_sec
        && (!duration.is_finite() || duration < 0.0)
    {
        return Err(AudioError::ParseSilenceDetect {
            line: "EOF".to_owned(),
            reason: format!("Gesamtdauer muss endlich und >= 0 sein (gefunden: {duration})"),
        });
    }
    Ok(())
}

fn find_value_token<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    let idx = line.find(marker)?;
    let after = line[idx + marker.len()..].trim_start();
    let token = after
        .split(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '|' | ',' | ';'))
        .next()?;
    (!token.is_empty()).then_some(token)
}

fn parse_finite_f64(raw: &str, line: &str, label: &str) -> Result<f64, AudioError> {
    let value = raw
        .parse::<f64>()
        .map_err(|_| AudioError::ParseSilenceDetect {
            line: line.to_owned(),
            reason: format!("Ungültiger Wert für {label}: '{raw}'"),
        })?;
    if !value.is_finite() {
        return Err(AudioError::ParseSilenceDetect {
            line: line.to_owned(),
            reason: format!("Nicht-endlicher Wert für {label}: '{raw}'"),
        });
    }
    Ok(value)
}

fn parse_non_negative_f64(raw: &str, line: &str, label: &str) -> Result<f64, AudioError> {
    let value = parse_finite_f64(raw, line, label)?;
    if value < 0.0 {
        return Err(AudioError::ParseSilenceDetect {
            line: line.to_owned(),
            reason: format!("Negativer Wert für {label} nicht erlaubt: {value}"),
        });
    }
    Ok(value)
}

fn resolve_silence_start(
    pending_start: Option<f64>,
    end: f64,
    parsed_duration: Option<f64>,
    line: &str,
) -> Result<f64, AudioError> {
    if let Some(start) = pending_start {
        return Ok(start);
    }
    if let Some(duration) = parsed_duration {
        return Ok((end - duration).max(0.0));
    }
    Err(AudioError::ParseSilenceDetect {
        line: line.to_owned(),
        reason: "silence_end ohne vorheriges silence_start oder silence_duration".to_owned(),
    })
}

fn extract_header_duration(line: &str) -> Option<f64> {
    let token = find_value_token(line, HEADER_DURATION_MARKER)?;
    parse_hms_timestamp(token)
}

fn extract_progress_time(line: &str) -> Option<f64> {
    line.split_whitespace()
        .filter_map(|token| token.strip_prefix("time="))
        .filter_map(parse_hms_timestamp)
        .next_back()
}

fn parse_hms_timestamp(raw: &str) -> Option<f64> {
    let trimmed = raw.trim().trim_end_matches(',');
    if is_missing_hms(trimmed) {
        return None;
    }
    let (hours_raw, minutes_raw, seconds_raw) = split_hms_parts(trimmed)?;
    let (hours, minutes) = parse_hours_and_minutes(hours_raw, minutes_raw)?;
    let seconds = parse_hms_seconds(seconds_raw)?;
    Some(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds)
}

fn is_missing_hms(trimmed: &str) -> bool {
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("N/A") || trimmed.starts_with('-')
}

fn split_hms_parts(trimmed: &str) -> Option<(&str, &str, &str)> {
    let mut parts = trimmed.split(':');
    let hours = parts.next()?;
    let minutes = parts.next()?;
    let seconds = parts.next()?;
    parts.next().is_none().then_some((hours, minutes, seconds))
}

fn parse_hours_and_minutes(hours_raw: &str, minutes_raw: &str) -> Option<(u64, u64)> {
    Some((
        hours_raw.parse::<u64>().ok()?,
        minutes_raw.parse::<u64>().ok()?,
    ))
}

fn parse_hms_seconds(seconds_raw: &str) -> Option<f64> {
    let seconds = seconds_raw.parse::<f64>().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_ENCODERS: &str = "\
Encoders:
 V..... = Video
 A..... = Audio
 ------
 V....D libx264              H.264
 A....D libmp3lame           libmp3lame MP3 (MPEG audio layer 3) (codec mp3)
 A....D libmp3lame_extra     hypothetical encoder
";

    const FULL_FFPROBE_JSON: &str = r#"{
        "streams": [
            {
                "index": 0,
                "codec_type": "video",
                "codec_name": "png",
                "disposition": { "attached_pic": 1 }
            },
            {
                "index": 1,
                "codec_type": "audio",
                "codec_name": "mp3",
                "sample_rate": "44100",
                "channels": 2,
                "channel_layout": "stereo",
                "duration": "12.300000",
                "bit_rate": "320000",
                "tags": { "artist": "Stream Artist", "encoder": "Lavc" }
            }
        ],
        "format": {
            "duration": "12.500000",
            "bit_rate": "345000",
            "tags": { "TITLE": "Kapitel 58", "artist": "Friedrich Nietzsche" }
        }
    }"#;

    #[test]
    fn has_audio_encoder_matches_exact_audio_entries_only() {
        assert!(has_audio_encoder(SAMPLE_ENCODERS, "libmp3lame"));
        assert!(!has_audio_encoder(SAMPLE_ENCODERS, "libx264"));
        assert!(!has_audio_encoder(SAMPLE_ENCODERS, "libmp3"));
        assert!(!has_audio_encoder(SAMPLE_ENCODERS, "="));
        assert!(!has_audio_encoder(SAMPLE_ENCODERS, ""));
    }

    #[test]
    fn format_silencedetect_filter_normalizes_negative_zero() {
        let default_cfg = SilenceConfig::default();
        assert_eq!(
            format_silencedetect_filter(&default_cfg),
            "silencedetect=noise=-35dB:d=0.25"
        );
        let zero_cfg = SilenceConfig {
            noise_db: -0.0,
            min_duration_sec: 0.5,
            snap_window_sec: 2.0,
            ..SilenceConfig::default()
        };
        assert_eq!(
            format_silencedetect_filter(&zero_cfg),
            "silencedetect=noise=0dB:d=0.5"
        );
    }

    #[test]
    fn parse_ffprobe_json_skips_cover_stream_and_merges_tags() {
        let probe = parse_ffprobe_json(FULL_FFPROBE_JSON).expect("valid ffprobe json");
        assert_eq!(probe.codec, "mp3");
        assert_eq!(probe.sample_rate, 44_100);
        assert_eq!(probe.channels, 2);
        assert_eq!(probe.channel_layout, "stereo");
        assert!((probe.duration_sec - 12.5).abs() < 1e-9);
        assert_eq!(probe.bitrate_bps, Some(320_000));
        assert_eq!(probe.tag("TITLE"), Some("Kapitel 58"));
        assert_eq!(probe.tag("title"), Some("Kapitel 58"));
        assert_eq!(probe.tag("artist"), Some("Friedrich Nietzsche"));
        assert_eq!(probe.tag("encoder"), Some("Lavc"));
        assert_eq!(probe.tag("missing"), None);

        let info = probe
            .clone()
            .into_track_info(1, PathBuf::from("track1.mp3"), Vec::new());
        assert_eq!(
            info,
            probe.to_track_info(1, PathBuf::from("track1.mp3"), Vec::new())
        );
    }

    #[test]
    fn parse_ffprobe_json_handles_fallbacks_and_layout_inference() {
        let json = r#"{
            "streams": [{
                "codec_type": "audio",
                "codec_name": "mp3",
                "sample_rate": "22050",
                "channels": 1,
                "channel_layout": "unknown",
                "duration": "4.25",
                "bit_rate": "N/A"
            }],
            "format": {
                "duration": "N/A",
                "bit_rate": "128000"
            }
        }"#;
        let probe = parse_ffprobe_json(json).expect("fallback ffprobe json");
        assert_eq!(probe.channel_layout, "mono");
        assert!((probe.duration_sec - 4.25).abs() < 1e-9);
        assert_eq!(probe.bitrate_bps, Some(128_000));

        let stereo_only = r#"{
            "streams": [{
                "codec_type": "audio",
                "codec_name": "mp3",
                "sample_rate": "44100",
                "channel_layout": "stereo"
            }],
            "format": { "duration": "2.0" }
        }"#;
        let stereo_probe = parse_ffprobe_json(stereo_only).expect("inferred channels");
        assert_eq!(stereo_probe.channels, 2);
        assert_eq!(stereo_probe.bitrate_bps, None);
    }

    #[test]
    fn parse_ffprobe_json_rejects_invalid_inputs() {
        assert!(matches!(
            parse_ffprobe_json("not json"),
            Err(AudioError::ParseFfprobeJson { .. })
        ));
        assert!(matches!(
            parse_ffprobe_json(r#"{"streams": [{"codec_type": "video", "codec_name": "png"}]}"#),
            Err(AudioError::NoAudioStream)
        ));
        assert!(matches!(
            parse_ffprobe_json(
                r#"{"streams": [{"codec_type": "audio", "codec_name": "mp3", "sample_rate": "0", "channels": 2}], "format": {"duration": "1.0"}}"#
            ),
            Err(AudioError::InvalidProbeField {
                field: "streams.sample_rate",
                ..
            })
        ));
        assert!(matches!(
            parse_ffprobe_json(
                r#"{"streams": [{"codec_type": "audio", "codec_name": "mp3", "sample_rate": "44100", "channels": 2}]}"#
            ),
            Err(AudioError::InvalidProbeField {
                field: "duration",
                ..
            })
        ));
    }

    #[test]
    fn parse_silencedetect_parses_multiple_intervals_cr_and_scientific_notation() {
        let stderr = "\
[silencedetect @ 0x1] silence_start: -0.0002\r
[silencedetect @ 0x1] silence_end: 0.60 | silence_duration: 0.60\n
size=N/A time=00:00:02.00 bitrate=N/A\r[silencedetect @ 0x1] silence_start: 1.5e+00\r
[silencedetect @ 0x1] silence_end: 2.5 | silence_duration: 1.0\n";
        let intervals = parse_silencedetect_output(stderr, None).expect("valid silencedetect");
        assert_eq!(intervals.len(), 2);
        assert_eq!(intervals[0].start_sec, 0.0);
        assert!((intervals[0].end_sec - 0.6).abs() < 1e-9);
        assert!((intervals[0].mid_sec - 0.3).abs() < 1e-9);
        assert!((intervals[0].duration_sec - 0.6).abs() < 1e-9);
        assert!((intervals[1].start_sec - 1.5).abs() < 1e-9);
        assert!((intervals[1].end_sec - 2.5).abs() < 1e-9);
    }

    #[test]
    fn parse_silencedetect_handles_silence_to_eof_fallbacks() {
        let stderr_open = "[silencedetect @ 0x1] silence_start: 3.2\n";
        let explicit =
            parse_silencedetect_output(stderr_open, Some(4.0)).expect("explicit duration");
        assert_eq!(explicit.len(), 1);
        assert!((explicit[0].start_sec - 3.2).abs() < 1e-9);
        assert!((explicit[0].end_sec - 4.0).abs() < 1e-9);
        assert!((explicit[0].mid_sec - 3.6).abs() < 1e-9);

        let stderr_progress = "size=N/A start_time=00:00:00.00 time=00:00:04.50\r[silencedetect @ 0x1] silence_start: 3.5\n";
        let from_progress = parse_silencedetect_output(stderr_progress, None).expect("progress");
        assert!((from_progress[0].end_sec - 4.5).abs() < 1e-9);

        let stderr_header =
            "  Duration: 00:00:05.25, start: 0.000000\n[silencedetect @ 0x1] silence_start: 4.25\n";
        let from_header = parse_silencedetect_output(stderr_header, None).expect("header");
        assert!((from_header[0].end_sec - 5.25).abs() < 1e-9);

        assert!(matches!(
            parse_silencedetect_output(stderr_open, None),
            Err(AudioError::ParseSilenceDetect { .. })
        ));
    }

    #[test]
    fn parse_silencedetect_handles_orphan_end_empty_and_errors() {
        assert!(
            parse_silencedetect_output("", None)
                .expect("empty output")
                .is_empty()
        );
        let orphan = "[silencedetect @ 0x1] silence_end: 1.5 | silence_duration: 0.5\n";
        let parsed = parse_silencedetect_output(orphan, None).expect("reconstructed start");
        assert!((parsed[0].start_sec - 1.0).abs() < 1e-9);
        assert!((parsed[0].duration_sec - 0.5).abs() < 1e-9);

        assert!(matches!(
            parse_silencedetect_output("[silencedetect @ 0x1] silence_end: 1.5\n", None),
            Err(AudioError::ParseSilenceDetect { .. })
        ));
        assert!(matches!(
            parse_silencedetect_output("[silencedetect @ 0x1] silence_start: abc\n", None),
            Err(AudioError::ParseSilenceDetect { .. })
        ));
        assert!(matches!(
            parse_silencedetect_output("", Some(f64::NAN)),
            Err(AudioError::ParseSilenceDetect { .. })
        ));
    }

    #[test]
    fn audio_format_report_detects_heterogeneity_and_normalization() {
        let target = EncodingConfig::default();
        let probe_44k = AudioProbe {
            duration_sec: 1.0,
            sample_rate: 44_100,
            channels: 2,
            channel_layout: "stereo".to_owned(),
            codec: "mp3".to_owned(),
            bitrate_bps: Some(320_000),
            tags: BTreeMap::new(),
        };
        let uniform = AudioFormatReport::from_probes(std::slice::from_ref(&probe_44k));
        assert!(!uniform.is_heterogeneous());
        assert!(!uniform.needs_normalization(&target));
        assert!(uniform.warnings().is_empty());

        let probe_22k = AudioProbe {
            sample_rate: 22_050,
            channels: 1,
            channel_layout: "mono".to_owned(),
            ..probe_44k.clone()
        };
        let mismatch = AudioFormatReport::from_probes(std::slice::from_ref(&probe_22k));
        assert!(!mismatch.is_heterogeneous());
        assert!(mismatch.needs_normalization(&target));

        let mixed = AudioFormatReport::from_tracks(&[
            probe_44k.to_track_info(1, PathBuf::from("track1.mp3"), Vec::new()),
            probe_22k.to_track_info(2, PathBuf::from("track2.mp3"), Vec::new()),
        ]);
        assert!(mixed.heterogeneous_sample_rates);
        assert!(mixed.heterogeneous_channel_layouts);
        assert!(mixed.needs_normalization(&target));
        assert_eq!(mixed.warnings().len(), 2);
    }

    #[tokio::test]
    async fn async_error_paths_report_missing_tools_files_and_bad_config() {
        let missing = AudioTools::new(
            "definitely-missing-ffmpeg-xyz",
            "definitely-missing-ffprobe-xyz",
        );
        assert!(matches!(
            missing.check_availability().await,
            Err(AudioError::ToolNotFound { tool: "ffmpeg", .. })
        ));

        let dir = tempfile::tempdir().expect("tempdir");
        let missing_file = dir.path().join("nope.mp3");
        assert!(matches!(
            AudioTools::default().probe_audio(&missing_file).await,
            Err(AudioError::FileNotFound { .. })
        ));
        let bad_silence = SilenceConfig {
            noise_db: 5.0,
            ..SilenceConfig::default()
        };
        assert!(matches!(
            AudioTools::default()
                .detect_silence(&missing_file, &bad_silence)
                .await,
            Err(AudioError::InvalidSilenceConfig(_))
        ));
    }

    #[cfg(unix)]
    fn write_executable_script(path: &Path, body: &str) {
        let status = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 0755 \"$2\"",
                "sh",
                body,
            ])
            .arg(path)
            .status()
            .expect("spawn /bin/sh to write mock script");
        assert!(status.success(), "writing mock script failed: {status}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn check_availability_reports_missing_ffprobe_and_missing_encoder() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake_ffmpeg = dir.path().join("fake-ffmpeg");
        write_executable_script(
            &fake_ffmpeg,
            "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then echo 'ffmpeg version mock'; else echo ' A....D aac AAC'; fi\n",
        );

        let tools_no_ffprobe = AudioTools::new(&fake_ffmpeg, "definitely-missing-ffprobe-xyz");
        let res_no_ffprobe = tools_no_ffprobe.check_availability().await;
        assert!(
            matches!(
                res_no_ffprobe,
                Err(AudioError::ToolNotFound {
                    tool: "ffprobe",
                    ..
                })
            ),
            "erwartet ToolNotFound für ffprobe, erhalten: {res_no_ffprobe:?}"
        );

        let tools_no_encoder = AudioTools::new(&fake_ffmpeg, &fake_ffmpeg);
        let res_no_encoder = tools_no_encoder.check_availability().await;
        assert!(
            matches!(
                res_no_encoder,
                Err(AudioError::MissingEncoder {
                    encoder: "libmp3lame"
                })
            ),
            "erwartet MissingEncoder für libmp3lame, erhalten: {res_no_encoder:?}"
        );
    }
}

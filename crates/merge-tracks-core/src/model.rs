//! Serialisierbares Domänenmodell für [`MergePlan`] und zugehörige Audiodaten.
//!
//! Der [`MergePlan`] bildet die zentrale, versionierte Schnittstelle zwischen
//! Analyse (Discovery, `ffprobe`/`silencedetect`, LLM, Snapper), Review
//! (CLI/GUI) und `ffmpeg`-Export. Er lässt sich verlustfrei als JSON und TOML
//! serialisieren sowie über `schemars` als JSON-Schema exportieren.
//!
//! Hinweis zur TOML-Serialisierung: Skalar-Felder stehen in jedem Struct vor
//! verschachtelten Struct-Tabellen und `Vec<...>`-Arrays, damit `toml` gültige
//! Dokumente ohne `ValueAfterTable`-Fehler erzeugt.

use std::collections::HashSet;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{EncodingConfig, MetadataDefaults};

/// Aktuell unterstützte Schema-Version des [`MergePlan`]-Dateiformats.
pub const MERGE_PLAN_SCHEMA_VERSION: u32 = 1;

const MIDPOINT_TOLERANCE_SEC: f64 = 1e-6;

/// Abstand zum Track-Rand, bis zu dem eine Stille noch als Rand-Stille zählt.
const TRACK_EDGE_TOLERANCE_SEC: f64 = 0.05;

/// Fehler beim Parsen, Serialisieren oder Validieren eines [`MergePlan`].
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// JSON konnte nicht in einen `MergePlan` deserialisiert werden.
    #[error("MergePlan konnte nicht aus JSON geparst werden: {0}")]
    ParseJson(#[from] serde_json::Error),

    /// `MergePlan` konnte nicht als JSON serialisiert werden.
    #[error("MergePlan konnte nicht als JSON serialisiert werden: {0}")]
    SerializeJson(serde_json::Error),

    /// TOML konnte nicht in einen `MergePlan` deserialisiert werden.
    #[error("MergePlan konnte nicht aus TOML geparst werden: {0}")]
    ParseToml(#[from] toml::de::Error),

    /// `MergePlan` konnte nicht als TOML serialisiert werden.
    #[error("MergePlan konnte nicht als TOML serialisiert werden: {0}")]
    SerializeToml(#[from] toml::ser::Error),

    /// Die gelesene Schema-Version wird nicht unterstützt.
    #[error("Nicht unterstützte MergePlan-Schema-Version {found} (erwartet: {supported})")]
    UnsupportedSchemaVersion {
        /// Vorgefundene Schema-Version.
        found: u32,
        /// Unterstützte Schema-Version.
        supported: u32,
    },

    /// Ein Feld verletzt eine Domäneninvariante.
    #[error("Ungültiger Wert für '{field}': {reason}")]
    InvalidValue {
        /// Feldpfad innerhalb des Modells.
        field: &'static str,
        /// Verständliche Begründung.
        reason: String,
    },

    /// Zwei Tracks teilen sich denselben Index.
    #[error("Doppelter Track-Index {index} im MergePlan")]
    DuplicateTrackIndex {
        /// Der mehrfach vorkommende Track-Index.
        index: u32,
    },

    /// Eine Pause oder ein interner Split verweist auf einen nicht vorhandenen Track.
    #[error("'{field}' verweist auf unbekannten Track-Index {track_index}")]
    UnknownTrackReference {
        /// Name des verweisenden Felds.
        field: &'static str,
        /// Referenzierter Track-Index.
        track_index: u32,
    },
}

/// Erkanntes Stille-Intervall innerhalb eines Audio-Tracks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SilenceInterval {
    /// Beginn der Stille in Sekunden.
    pub start_sec: f64,
    /// Ende der Stille in Sekunden.
    pub end_sec: f64,
    /// Mittelpunkt des Intervalls (`(start_sec + end_sec) / 2.0`).
    pub mid_sec: f64,
    /// Gesamtdauer des Intervalls in Sekunden (`end_sec - start_sec`).
    pub duration_sec: f64,
}

impl SilenceInterval {
    /// Konstruiert ein validiertes [`SilenceInterval`] aus Start- und Endzeitpunkt.
    pub fn from_bounds(start_sec: f64, end_sec: f64) -> Result<Self, ModelError> {
        ensure_non_negative_finite("silence_interval.start_sec", start_sec)?;
        ensure_non_negative_finite("silence_interval.end_sec", end_sec)?;
        if end_sec < start_sec {
            return Err(ModelError::InvalidValue {
                field: "silence_interval.end_sec",
                reason: format!("darf nicht kleiner als start_sec sein ({end_sec} < {start_sec})"),
            });
        }
        Ok(Self {
            start_sec,
            end_sec,
            mid_sec: (start_sec + end_sec) / 2.0,
            duration_sec: end_sec - start_sec,
        })
    }

    /// Prüft Endlichkeit, Nicht-Negativität, Reihenfolge und Plausibilität von `mid_sec`.
    pub fn validate(&self) -> Result<(), ModelError> {
        for (field, value) in [
            ("silence_interval.start_sec", self.start_sec),
            ("silence_interval.end_sec", self.end_sec),
            ("silence_interval.mid_sec", self.mid_sec),
            ("silence_interval.duration_sec", self.duration_sec),
        ] {
            ensure_non_negative_finite(field, value)?;
        }
        if self.end_sec < self.start_sec {
            return Err(ModelError::InvalidValue {
                field: "silence_interval.end_sec",
                reason: format!(
                    "darf nicht kleiner als start_sec sein ({} < {})",
                    self.end_sec, self.start_sec
                ),
            });
        }
        let lower = self.start_sec - MIDPOINT_TOLERANCE_SEC;
        let upper = self.end_sec + MIDPOINT_TOLERANCE_SEC;
        if self.mid_sec < lower || self.mid_sec > upper {
            return Err(ModelError::InvalidValue {
                field: "silence_interval.mid_sec",
                reason: format!(
                    "muss zwischen start_sec ({}) und end_sec ({}) liegen (gefunden: {})",
                    self.start_sec, self.end_sec, self.mid_sec
                ),
            });
        }
        Ok(())
    }
}

/// Technische Beschreibung und Stille-Kandidaten einer einzelnen Eingabe-MP3-Datei.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackInfo {
    /// Numerischer Track-Index aus dem Dateinamen (z. B. `1` für `track1.mp3`).
    pub index: u32,
    /// Dateipfad zur Eingabe-Audiodatei.
    pub path: PathBuf,
    /// Dauer des Tracks in Sekunden.
    pub duration_sec: f64,
    /// Abtastrate in Hz.
    pub sample_rate: u32,
    /// Kanallayout (z. B. `"stereo"`, `"mono"`).
    pub channel_layout: String,
    /// Optional erkannter Audio-Codec (z. B. `"mp3"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    /// Optionale Bitrate in Bit pro Sekunde.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
    /// Erkannte Stille-Intervalle innerhalb dieses Tracks.
    #[serde(default)]
    pub silence_intervals: Vec<SilenceInterval>,
}

impl TrackInfo {
    /// Länge des erkannten Stille-Intervalls, das `timestamp_sec` enthält (sonst `0.0`).
    #[must_use]
    pub fn silence_at(&self, timestamp_sec: f64) -> f64 {
        self.silence_intervals
            .iter()
            .find(|iv| iv.start_sec <= timestamp_sec && timestamp_sec <= iv.end_sec)
            .map_or(0.0, |iv| iv.duration_sec)
    }

    /// Länge der Stille direkt am Track-Anfang (`0.0`, falls keine erkannt wurde).
    #[must_use]
    pub fn leading_silence_sec(&self) -> f64 {
        self.silence_intervals
            .first()
            .filter(|iv| iv.start_sec <= TRACK_EDGE_TOLERANCE_SEC)
            .map_or(0.0, |iv| iv.duration_sec)
    }

    /// Länge der Stille direkt am Track-Ende (`0.0`, falls keine erkannt wurde).
    #[must_use]
    pub fn trailing_silence_sec(&self) -> f64 {
        self.silence_intervals
            .last()
            .filter(|iv| iv.end_sec >= self.duration_sec - TRACK_EDGE_TOLERANCE_SEC)
            .map_or(0.0, |iv| iv.duration_sec)
    }

    /// Prüft Dauer, Sample-Rate, Kanal-Layout und alle Stille-Intervalle.
    pub fn validate(&self) -> Result<(), ModelError> {
        ensure_non_negative_finite("tracks.duration_sec", self.duration_sec)?;
        if self.sample_rate == 0 {
            return Err(ModelError::InvalidValue {
                field: "tracks.sample_rate",
                reason: "muss größer als 0 sein".to_owned(),
            });
        }
        ensure_non_empty("tracks.channel_layout", &self.channel_layout)?;
        for interval in &self.silence_intervals {
            interval.validate()?;
        }
        Ok(())
    }
}

/// Pause zwischen zwei aufeinanderfolgenden Eingabe-Tracks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BetweenTrackPause {
    /// Index des Tracks, nach dem diese Pause eingefügt wird.
    pub after_track_index: u32,
    /// Im LLM-Vorschlag die gewünschte Gesamtpause, im [`MergePlan`] die
    /// zusätzlich zur vorhandenen Stille einzufügende Dauer in Sekunden.
    pub duration_sec: f64,
    /// Kurze Begründung für den Review-Schritt.
    #[serde(default)]
    pub reason: String,
}

impl BetweenTrackPause {
    /// Prüft, ob die Pausendauer endlich und nicht negativ ist.
    pub fn validate(&self) -> Result<(), ModelError> {
        ensure_non_negative_finite("between_track_pauses.duration_sec", self.duration_sec)
    }
}

/// Verlässlichkeitsstufe eines eingerasteten internen Schnittpunkts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Confidence {
    /// Schnittpunkt liegt sicher in einem deutlichen Stille-Tal.
    #[serde(alias = "high")]
    High,
    /// Schnittpunkt liegt in einem kurzen oder leicht versetzten Stille-Tal.
    #[serde(alias = "medium")]
    Medium,
    /// Kein passendes Stille-Tal im Snap-Fenster; manuelle Prüfung empfohlen.
    #[serde(alias = "low")]
    Low,
}

/// Kompakte Anzeige einer Pause für Review und Zusammenfassungen,
/// z. B. `+0.56 s (Original 1.44 s)`.
#[must_use]
pub fn format_pause_with_original(added_sec: f64, original_sec: f64) -> String {
    format!("+{added_sec:.2} s (Original {original_sec:.2} s)")
}

/// Interner Schnitt- und Pausenpunkt innerhalb eines einzelnen Tracks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InternalSplit {
    /// Index des betroffenen Tracks.
    pub track_index: u32,
    /// Ursprünglicher Zeitstempel aus der LLM-Analyse in Sekunden.
    pub llm_timestamp_sec: f64,
    /// Auf ein Stille-Tal eingerasteter Zielzeitstempel in Sekunden.
    pub snapped_timestamp_sec: f64,
    /// Zusätzlich zur vorhandenen Stille einzufügende Dauer in Sekunden
    /// (`0.0`: die Originalpause bleibt unverändert).
    pub pause_duration_sec: f64,
    /// Kurzer Textanker unmittelbar vor der Pause.
    #[serde(default)]
    pub anchor_before: String,
    /// Kurzer Textanker unmittelbar nach der Pause.
    #[serde(default)]
    pub anchor_after: String,
    /// Inhaltliche Begründung (z. B. „Nach Kapitelansage“).
    #[serde(default)]
    pub reason: String,
    /// Verlässlichkeitsstufe des Snapping-Ergebnisses.
    pub confidence: Confidence,
    /// Optionale Warnmeldung für den Review-Schritt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl InternalSplit {
    /// Prüft, ob alle Zeitstempel und die Pausendauer endlich und nicht negativ sind.
    pub fn validate(&self) -> Result<(), ModelError> {
        ensure_non_negative_finite("internal_splits.llm_timestamp_sec", self.llm_timestamp_sec)?;
        ensure_non_negative_finite(
            "internal_splits.snapped_timestamp_sec",
            self.snapped_timestamp_sec,
        )?;
        ensure_non_negative_finite(
            "internal_splits.pause_duration_sec",
            self.pause_duration_sec,
        )
    }
}

/// ID3-Metadaten und abgeleiteter Zieldateiname für das exportierte Kapitel-MP3.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AudioMetadata {
    /// ID3-Tag `title` (z. B. `"Kapitel 58"`).
    pub title: String,
    /// ID3-Tag `album` (z. B. `"Der Antichrist"`).
    pub album: String,
    /// ID3-Tag `artist` (z. B. `"Friedrich Nietzsche"`).
    pub artist: String,
    /// ID3-Tag `album_artist`.
    pub album_artist: String,
    /// ID3-Tag `description`.
    pub description: String,
    /// Optionale 1-basierte ID3-Tracknummer (z. B. `59` bei Offset `n + 1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_number: Option<u32>,
    /// Zieldateiname (vor/nach Sanitization).
    pub output_filename: String,
}

impl AudioMetadata {
    /// Initialisiert Metadaten aus den konfigurierten Standardwerten.
    #[must_use]
    pub fn from_defaults(defaults: &MetadataDefaults) -> Self {
        Self {
            album: defaults.album.clone(),
            artist: defaults.artist.clone(),
            album_artist: defaults.album_artist.clone(),
            ..Self::default()
        }
    }

    /// Prüft, ob eine gesetzte Tracknummer mindestens `1` ist.
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.track_number == Some(0) {
            return Err(ModelError::InvalidValue {
                field: "metadata.track_number",
                reason: "muss >= 1 sein (ID3-Tracknummern sind 1-basiert)".to_owned(),
            });
        }
        Ok(())
    }
}

/// Encoding-, Cover- und ID3-Einstellungen für den `ffmpeg`-Export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct EncodingProfile {
    /// Ziel-Bitrate für `libmp3lame` (z. B. `"320k"`).
    pub bitrate: String,
    /// Ziel-Abtastrate in Hz.
    pub sample_rate: u32,
    /// Ziel-Kanallayout (z. B. `"stereo"`).
    pub channel_layout: String,
    /// Ob ein Xing-VBR-Header geschrieben werden soll.
    pub write_xing: bool,
    /// ID3v2-Versionsnummer (`3` oder `4`).
    pub id3v2_version: u8,
    /// Optionaler Pfad zu einem eingebetteten Cover-Bild (`attached_pic`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_path: Option<PathBuf>,
    /// Kurzer Mikro-Fade an neu erzeugten Schnittkanten in Millisekunden.
    pub micro_fade_ms: u32,
}

impl Default for EncodingProfile {
    fn default() -> Self {
        Self::from_config(&EncodingConfig::default(), None)
    }
}

impl From<&EncodingConfig> for EncodingProfile {
    fn from(config: &EncodingConfig) -> Self {
        Self::from_config(config, None)
    }
}

impl EncodingProfile {
    /// Erzeugt ein [`EncodingProfile`] aus einer [`EncodingConfig`] und optionalem Cover-Pfad.
    #[must_use]
    pub fn from_config(config: &EncodingConfig, cover_path: Option<PathBuf>) -> Self {
        Self {
            bitrate: config.bitrate.clone(),
            sample_rate: config.sample_rate,
            channel_layout: config.channel_layout.clone(),
            write_xing: config.write_xing,
            id3v2_version: config.id3v2_version,
            cover_path,
            micro_fade_ms: config.micro_fade_ms,
        }
    }

    /// Prüft die Encoding-Parameter auf Plausibilität.
    pub fn validate(&self) -> Result<(), ModelError> {
        ensure_non_empty("encoding.bitrate", &self.bitrate)?;
        if self.sample_rate == 0 {
            return Err(ModelError::InvalidValue {
                field: "encoding.sample_rate",
                reason: "muss größer als 0 sein".to_owned(),
            });
        }
        ensure_non_empty("encoding.channel_layout", &self.channel_layout)?;
        if self.id3v2_version != 3 && self.id3v2_version != 4 {
            return Err(ModelError::InvalidValue {
                field: "encoding.id3v2_version",
                reason: format!("muss 3 oder 4 sein (gefunden: {})", self.id3v2_version),
            });
        }
        Ok(())
    }
}

/// Vollständiger, serialisierbarer Zusammenführungsplan für ein Hörbuch-Kapitel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MergePlan {
    /// Version des Plan-Schemas (aktuell [`MERGE_PLAN_SCHEMA_VERSION`]).
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// ID3-Metadaten und Zieldateiname.
    #[serde(default)]
    pub metadata: AudioMetadata,
    /// Encoding-, Cover- und ID3-Profil.
    #[serde(default)]
    pub encoding: EncodingProfile,
    /// Geordnete Liste der Eingabe-Tracks.
    #[serde(default)]
    pub tracks: Vec<TrackInfo>,
    /// Pausen zwischen aufeinanderfolgenden Tracks.
    #[serde(default)]
    pub between_track_pauses: Vec<BetweenTrackPause>,
    /// Interne Schnitt- und Pausenpunkte innerhalb einzelner Tracks.
    #[serde(default)]
    pub internal_splits: Vec<InternalSplit>,
}

impl MergePlan {
    /// Erstellt einen neuen [`MergePlan`] mit aktueller Schema-Version.
    #[must_use]
    pub fn new(tracks: Vec<TrackInfo>, metadata: AudioMetadata, encoding: EncodingProfile) -> Self {
        Self {
            schema_version: MERGE_PLAN_SCHEMA_VERSION,
            metadata,
            encoding,
            tracks,
            between_track_pauses: Vec::new(),
            internal_splits: Vec::new(),
        }
    }

    /// Validiert Schema-Version, Felder, Track-Eindeutigkeit und alle Referenzen.
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.schema_version != MERGE_PLAN_SCHEMA_VERSION {
            return Err(ModelError::UnsupportedSchemaVersion {
                found: self.schema_version,
                supported: MERGE_PLAN_SCHEMA_VERSION,
            });
        }
        self.metadata.validate()?;
        self.encoding.validate()?;
        let track_indices = validate_tracks(&self.tracks)?;
        validate_between_track_pauses(&self.between_track_pauses, &track_indices)?;
        validate_internal_splits(&self.internal_splits, &track_indices)?;
        Ok(())
    }

    /// Stille, die im Original bereits am Schnittpunkt von `split` vorhanden ist.
    #[must_use]
    pub fn existing_silence_at_split(&self, split: &InternalSplit) -> f64 {
        self.tracks
            .iter()
            .find(|t| t.index == split.track_index)
            .map_or(0.0, |t| t.silence_at(split.snapped_timestamp_sec))
    }

    /// Stille, die im Original bereits an der Grenze nach `after_track_index` liegt
    /// (Ende dieses Tracks plus Anfang des in Plan-Reihenfolge nächsten).
    #[must_use]
    pub fn existing_silence_after_track(&self, after_track_index: u32) -> f64 {
        let mut tracks = self
            .tracks
            .iter()
            .skip_while(|t| t.index != after_track_index);
        match (tracks.next(), tracks.next()) {
            (Some(current), Some(next)) => {
                current.trailing_silence_sec() + next.leading_silence_sec()
            }
            _ => 0.0,
        }
    }

    /// Berechnet die erwartete Gesamtdauer aus Tracks, externen und internen Pausen.
    #[must_use]
    pub fn total_duration_sec(&self) -> f64 {
        let tracks_sum: f64 = self.tracks.iter().map(|t| t.duration_sec).sum();
        let between_sum: f64 = self
            .between_track_pauses
            .iter()
            .map(|p| p.duration_sec)
            .sum();
        let splits_sum: f64 = self
            .internal_splits
            .iter()
            .map(|s| s.pause_duration_sec)
            .sum();
        tracks_sum + between_sum + splits_sum
    }

    /// Serialisiert den Plan als lesbares JSON.
    pub fn to_json_pretty(&self) -> Result<String, ModelError> {
        serde_json::to_string_pretty(self).map_err(ModelError::SerializeJson)
    }

    /// Parst und validiert einen `MergePlan` aus JSON.
    pub fn from_json_str(input: &str) -> Result<Self, ModelError> {
        let plan: Self = serde_json::from_str(input)?;
        plan.validate()?;
        Ok(plan)
    }

    /// Serialisiert den Plan als lesbares TOML.
    pub fn to_toml_pretty(&self) -> Result<String, ModelError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Parst und validiert einen `MergePlan` aus TOML.
    pub fn from_toml_str(input: &str) -> Result<Self, ModelError> {
        let plan: Self = toml::from_str(input)?;
        plan.validate()?;
        Ok(plan)
    }

    /// Erzeugt das JSON-Schema für [`MergePlan`] via `schemars`.
    #[must_use]
    pub fn json_schema() -> schemars::Schema {
        schemars::schema_for!(Self)
    }
}

fn default_schema_version() -> u32 {
    MERGE_PLAN_SCHEMA_VERSION
}

fn ensure_non_empty(field: &'static str, value: &str) -> Result<(), ModelError> {
    if value.trim().is_empty() {
        return Err(ModelError::InvalidValue {
            field,
            reason: "darf nicht leer sein".to_owned(),
        });
    }
    Ok(())
}

fn ensure_non_negative_finite(field: &'static str, value: f64) -> Result<(), ModelError> {
    if !value.is_finite() || value < 0.0 {
        return Err(ModelError::InvalidValue {
            field,
            reason: format!("muss eine endliche Zahl >= 0 sein (gefunden: {value})"),
        });
    }
    Ok(())
}

fn validate_tracks(tracks: &[TrackInfo]) -> Result<HashSet<u32>, ModelError> {
    let mut indices = HashSet::with_capacity(tracks.len());
    for track in tracks {
        track.validate()?;
        if !indices.insert(track.index) {
            return Err(ModelError::DuplicateTrackIndex { index: track.index });
        }
    }
    Ok(indices)
}

fn validate_between_track_pauses(
    pauses: &[BetweenTrackPause],
    track_indices: &HashSet<u32>,
) -> Result<(), ModelError> {
    for pause in pauses {
        pause.validate()?;
        if !track_indices.contains(&pause.after_track_index) {
            return Err(ModelError::UnknownTrackReference {
                field: "between_track_pauses.after_track_index",
                track_index: pause.after_track_index,
            });
        }
    }
    Ok(())
}

fn validate_internal_splits(
    splits: &[InternalSplit],
    track_indices: &HashSet<u32>,
) -> Result<(), ModelError> {
    for split in splits {
        split.validate()?;
        if !track_indices.contains(&split.track_index) {
            return Err(ModelError::UnknownTrackReference {
                field: "internal_splits.track_index",
                track_index: split.track_index,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn sample_track(index: u32, duration_sec: f64, silence: Vec<SilenceInterval>) -> TrackInfo {
        TrackInfo {
            index,
            path: PathBuf::from(format!("track{index}.mp3")),
            duration_sec,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(320_000),
            silence_intervals: silence,
        }
    }

    fn sample_full_plan() -> MergePlan {
        let silence = SilenceInterval::from_bounds(4.0, 5.2).expect("valid silence");
        let tracks = vec![
            sample_track(1, 30.5, vec![silence]),
            sample_track(2, 42.0, Vec::new()),
        ];
        let metadata = AudioMetadata {
            title: "Kapitel 58".to_owned(),
            album: "Der Antichrist".to_owned(),
            artist: "Friedrich Nietzsche".to_owned(),
            album_artist: "Friedrich Nietzsche".to_owned(),
            description: "Der Antichrist - Kapitel 58".to_owned(),
            track_number: Some(59),
            output_filename: "Der Antichrist - Fluch auf das Christenthum - Kapitel 58.mp3"
                .to_owned(),
        };
        let encoding = EncodingProfile {
            cover_path: Some(PathBuf::from("cover.png")),
            ..EncodingProfile::default()
        };
        let mut plan = MergePlan::new(tracks, metadata, encoding);
        plan.between_track_pauses.push(BetweenTrackPause {
            after_track_index: 1,
            duration_sec: 1.5,
            reason: "Übergang zwischen Tracks".to_owned(),
        });
        plan.internal_splits = vec![
            InternalSplit {
                track_index: 1,
                llm_timestamp_sec: 4.8,
                snapped_timestamp_sec: 4.6,
                pause_duration_sec: 2.0,
                anchor_before: "Kapitel 58.".to_owned(),
                anchor_after: "Es ist nicht".to_owned(),
                reason: "Nach Kapitelansage".to_owned(),
                confidence: Confidence::High,
                warning: None,
            },
            InternalSplit {
                track_index: 1,
                llm_timestamp_sec: 15.0,
                snapped_timestamp_sec: 15.1,
                pause_duration_sec: 1.0,
                anchor_before: "Absatzende.".to_owned(),
                anchor_after: "Weiter geht es.".to_owned(),
                reason: "Kurze Pause".to_owned(),
                confidence: Confidence::Medium,
                warning: None,
            },
            InternalSplit {
                track_index: 2,
                llm_timestamp_sec: 20.0,
                snapped_timestamp_sec: 20.0,
                pause_duration_sec: 3.0,
                anchor_before: "Ende Teil eins.".to_owned(),
                anchor_after: "Freie Gedanken".to_owned(),
                reason: "Vor Bonus-Abschnitt".to_owned(),
                confidence: Confidence::Low,
                warning: Some("Kein Stille-Tal im Snap-Fenster gefunden".to_owned()),
            },
        ];
        plan
    }

    #[test]
    fn json_and_toml_roundtrip_preserve_full_plan() {
        let plan = sample_full_plan();

        let json = plan.to_json_pretty().expect("json serialize should work");
        let from_json = MergePlan::from_json_str(&json).expect("json parse should work");
        assert_eq!(from_json, plan);

        let toml_text = plan.to_toml_pretty().expect("toml serialize should work");
        let from_toml = MergePlan::from_toml_str(&toml_text).expect("toml parse should work");
        assert_eq!(from_toml, plan);
    }

    #[test]
    fn json_and_toml_roundtrip_preserve_minimal_plan() {
        let plan = MergePlan::new(
            Vec::new(),
            AudioMetadata::default(),
            EncodingProfile::default(),
        );
        assert_eq!(plan.encoding.cover_path, None);
        assert_eq!(plan.metadata.track_number, None);

        let json = plan.to_json_pretty().expect("json serialize");
        assert_eq!(MergePlan::from_json_str(&json).expect("json parse"), plan);

        let toml_text = plan.to_toml_pretty().expect("toml serialize");
        assert_eq!(
            MergePlan::from_toml_str(&toml_text).expect("toml parse"),
            plan
        );
    }

    #[test]
    fn confidence_accepts_pascal_and_lowercase_values() {
        let high: Confidence = serde_json::from_str("\"High\"").expect("High");
        let high_lower: Confidence = serde_json::from_str("\"high\"").expect("high");
        let medium_lower: Confidence = serde_json::from_str("\"medium\"").expect("medium");
        let low_lower: Confidence = serde_json::from_str("\"low\"").expect("low");

        assert_eq!(high, Confidence::High);
        assert_eq!(high_lower, Confidence::High);
        assert_eq!(medium_lower, Confidence::Medium);
        assert_eq!(low_lower, Confidence::Low);
    }

    #[test]
    fn json_schema_contains_expected_properties() {
        let schema = MergePlan::json_schema();
        let value = serde_json::to_value(&schema).expect("schema to json");
        let props = value
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .expect("schema must contain properties");
        for key in [
            "schema_version",
            "metadata",
            "encoding",
            "tracks",
            "between_track_pauses",
            "internal_splits",
        ] {
            assert!(props.contains_key(key), "missing schema property: {key}");
        }
    }

    #[test]
    fn total_duration_sums_tracks_and_all_pauses() {
        let plan = sample_full_plan();
        // Tracks: 30.5 + 42.0 = 72.5; Zwischen-Track: 1.5; Splits: 2.0 + 1.0 + 3.0 = 6.0
        let expected = 80.0;
        assert!((plan.total_duration_sec() - expected).abs() < 1e-9);
    }

    #[test]
    fn config_adapters_copy_expected_fields() {
        let mut cfg = Config::default();
        cfg.metadata_defaults.album = "Album".to_owned();
        cfg.metadata_defaults.artist = "Autor".to_owned();
        cfg.metadata_defaults.album_artist = "Album-Autor".to_owned();
        cfg.encoding.bitrate = "256k".to_owned();
        cfg.encoding.sample_rate = 48_000;

        let metadata = AudioMetadata::from_defaults(&cfg.metadata_defaults);
        assert_eq!(metadata.album, "Album");
        assert_eq!(metadata.artist, "Autor");
        assert_eq!(metadata.album_artist, "Album-Autor");
        assert_eq!(metadata.track_number, None);

        let profile = EncodingProfile::from_config(&cfg.encoding, Some(PathBuf::from("c.jpg")));
        assert_eq!(profile.bitrate, "256k");
        assert_eq!(profile.sample_rate, 48_000);
        assert_eq!(profile.cover_path, Some(PathBuf::from("c.jpg")));
        assert_eq!(EncodingProfile::from(&cfg.encoding).cover_path, None);
    }

    #[test]
    fn validate_rejects_bad_schema_version_and_duplicate_tracks() {
        let mut plan = sample_full_plan();
        plan.schema_version = 2;
        assert!(matches!(
            plan.validate(),
            Err(ModelError::UnsupportedSchemaVersion {
                found: 2,
                supported: 1
            })
        ));

        let mut dup = sample_full_plan();
        dup.tracks.push(sample_track(1, 5.0, Vec::new()));
        assert!(matches!(
            dup.validate(),
            Err(ModelError::DuplicateTrackIndex { index: 1 })
        ));
    }

    #[test]
    fn validate_rejects_invalid_silence_interval_bounds_and_nan() {
        assert!(matches!(
            SilenceInterval::from_bounds(5.0, 2.0),
            Err(ModelError::InvalidValue { .. })
        ));
        assert!(matches!(
            SilenceInterval::from_bounds(f64::NAN, 1.0),
            Err(ModelError::InvalidValue { .. })
        ));
        let mut bad_mid = SilenceInterval::from_bounds(1.0, 3.0).expect("valid");
        bad_mid.mid_sec = 9.0;
        assert!(matches!(
            bad_mid.validate(),
            Err(ModelError::InvalidValue { .. })
        ));
    }

    #[test]
    fn existing_silence_is_reported_for_splits_and_track_boundaries() {
        // sample_full_plan: Stille 4,0–5,2 s in Track 1, Split #1 bei 4,6 s.
        let plan = sample_full_plan();
        let split = plan.internal_splits[0].clone();
        assert!((plan.existing_silence_at_split(&split) - 1.2).abs() < 1e-9);
        assert_eq!(plan.tracks[0].silence_at(9.0), 0.0);
        assert_eq!(plan.existing_silence_after_track(99), 0.0);
        assert_eq!(
            format_pause_with_original(0.56, 1.44),
            "+0.56 s (Original 1.44 s)"
        );
    }

    #[test]
    fn validate_rejects_unknown_track_references() {
        let mut bad_pause = sample_full_plan();
        bad_pause.between_track_pauses.push(BetweenTrackPause {
            after_track_index: 99,
            duration_sec: 1.0,
            reason: String::new(),
        });
        assert!(matches!(
            bad_pause.validate(),
            Err(ModelError::UnknownTrackReference {
                track_index: 99,
                ..
            })
        ));

        let mut bad_split = sample_full_plan();
        bad_split.internal_splits[0].track_index = 42;
        assert!(matches!(
            bad_split.validate(),
            Err(ModelError::UnknownTrackReference {
                track_index: 42,
                ..
            })
        ));
    }

    #[test]
    fn validate_rejects_invalid_metadata_and_encoding_profile() {
        let mut bad_meta = sample_full_plan();
        bad_meta.metadata.track_number = Some(0);
        assert!(matches!(
            bad_meta.validate(),
            Err(ModelError::InvalidValue { .. })
        ));

        let mut bad_id3 = sample_full_plan();
        bad_id3.encoding.id3v2_version = 2;
        assert!(matches!(
            bad_id3.validate(),
            Err(ModelError::InvalidValue { .. })
        ));

        let mut bad_rate = sample_full_plan();
        bad_rate.encoding.sample_rate = 0;
        assert!(matches!(
            bad_rate.validate(),
            Err(ModelError::InvalidValue { .. })
        ));
    }

    #[test]
    fn deserialization_rejects_unknown_fields() {
        let json = r#"{"schema_version": 1, "unbekannt": true}"#;
        assert!(matches!(
            MergePlan::from_json_str(json),
            Err(ModelError::ParseJson(_))
        ));

        let toml_text = "schema_version = 1\nunbekannt = true\n";
        assert!(matches!(
            MergePlan::from_toml_str(toml_text),
            Err(ModelError::ParseToml(_))
        ));
    }
}

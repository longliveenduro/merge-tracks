//! Silence-Snapper und Validierung interner Schnitt- und Pausenpunkte.
//!
//! Rastet vom LLM vorgeschlagene interne Zeitstempel (`llm_timestamp_sec`)
//! deterministisch an realen Stille-Tälern innerhalb von `±snap_window_sec`
//! ein, vergibt eine [`Confidence`]-Einstufung samt verständlicher Warnungen
//! und prüft Grenzen, Track-Ränder, Mindestabstände, Überlappungen sowie
//! Pausenlängen gegen die konfigurierte Richtlinie.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{Config, PausePolicy, SilenceConfig};
use crate::model::{
    BetweenTrackPause, Confidence, InternalSplit, MergePlan, ModelError, SilenceInterval, TrackInfo,
};

/// Standard-Mindestabstand zwischen zwei internen Splits im selben Track (in Sekunden).
pub const DEFAULT_MIN_SPLIT_DISTANCE_SEC: f64 = 1.0;

/// Standard-Mindestabstand eines internen Splits zu Track-Anfang und -Ende (in Sekunden).
pub const DEFAULT_MIN_EDGE_DISTANCE_SEC: f64 = 0.25;

/// Standard-Gewicht der zeitlichen Nähe beim Scoring von Stille-Kandidaten.
pub const DEFAULT_DISTANCE_WEIGHT: f64 = 0.65;

/// Standard-Gewicht der Stille-Dauer beim Scoring von Stille-Kandidaten.
pub const DEFAULT_DURATION_WEIGHT: f64 = 0.35;

/// Sättigungsdauer für das Dauer-Scoring (in Sekunden): längere Täler erhalten den Maximalscore `1.0`.
pub const DEFAULT_DURATION_SATURATION_SEC: f64 = 1.5;

/// Mindestdauer eines Stille-Tals für `Confidence::High` (in Sekunden).
pub const DEFAULT_HIGH_CONFIDENCE_MIN_SILENCE_SEC: f64 = 0.5;

/// Maximaler Drift außerhalb eines Stille-Intervalls für `Confidence::High` (in Sekunden).
pub const DEFAULT_HIGH_CONFIDENCE_MAX_DRIFT_SEC: f64 = 1.0;

const EPSILON_SEC: f64 = 1e-9;
const SCORE_TIE_EPSILON: f64 = 1e-12;

/// Fehler beim Konfigurieren, Snappen oder Validieren von Schnitt- und Pausenpunkten.
#[derive(Debug, thiserror::Error)]
pub enum SnapperError {
    /// Die übergebene [`SnapperConfig`] enthält ungültige Werte.
    #[error("Ungültige Snapper-Konfiguration für '{field}': {reason}")]
    InvalidConfig {
        /// Betroffenes Konfigurationsfeld.
        field: &'static str,
        /// Verständliche Fehlerbeschreibung.
        reason: String,
    },

    /// Ein übergebenes Domänenmodell ([`TrackInfo`], [`SilenceInterval`], [`MergePlan`]) ist ungültig.
    #[error(transparent)]
    InvalidModel(#[from] ModelError),

    /// Die Validierung der Splits oder Pausen in einem [`MergePlan`] hat Probleme festgestellt.
    #[error("{}", format_plan_validation_error(.issues))]
    PlanValidationFailed {
        /// Liste aller gefundenen Validierungsprobleme.
        issues: Vec<PlanValidationIssue>,
    },
}

/// Konfigurationsparameter für das Einrasten und Validieren interner Schnittpunkte.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapperConfig {
    /// Suchfenster `±snap_window_sec` um einen LLM-Zeitstempel in Sekunden.
    pub snap_window_sec: f64,
    /// Mindestabstand zwischen zwei akzeptierten Splits im selben Track in Sekunden.
    pub min_split_distance_sec: f64,
    /// Mindestabstand zu Track-Anfang (`0.0`) und Track-Ende (`track_duration`) in Sekunden.
    pub min_edge_distance_sec: f64,
    /// Untere Grenze für Gesamtpausen in Sekunden.
    pub min_pause_sec: f64,
    /// Obere Grenze für Gesamtpausen und eingefügte Stille in Sekunden.
    pub max_pause_sec: f64,
    /// Gewicht der zeitlichen Distanz zwischen LLM-Zeitstempel und Stille-Tal.
    pub distance_weight: f64,
    /// Gewicht der Dauer des Stille-Tals.
    pub duration_weight: f64,
    /// Stille-Dauer in Sekunden, ab der das Dauer-Scoring `1.0` erreicht.
    pub duration_saturation_sec: f64,
    /// Mindestdauer des Stille-Tals für `Confidence::High` in Sekunden.
    pub high_confidence_min_silence_sec: f64,
    /// Maximaler Abstand vom LLM-Zeitstempel zum Mittelpunkt für `Confidence::High` in Sekunden.
    pub high_confidence_max_drift_sec: f64,
}

impl Default for SnapperConfig {
    fn default() -> Self {
        Self::from_parts(&SilenceConfig::default(), &PausePolicy::default())
    }
}

impl SnapperConfig {
    /// Erzeugt eine [`SnapperConfig`] aus der Gesamtkonfiguration.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self::from_parts(&config.silence, &config.pause_policy)
    }

    /// Erzeugt eine [`SnapperConfig`] aus [`SilenceConfig`] und [`PausePolicy`].
    #[must_use]
    pub fn from_parts(silence: &SilenceConfig, pause_policy: &PausePolicy) -> Self {
        Self {
            snap_window_sec: silence.snap_window_sec,
            min_split_distance_sec: silence.min_split_distance_sec,
            min_edge_distance_sec: silence.min_edge_distance_sec,
            min_pause_sec: pause_policy.min_pause_sec,
            max_pause_sec: pause_policy.max_pause_sec,
            distance_weight: DEFAULT_DISTANCE_WEIGHT,
            duration_weight: DEFAULT_DURATION_WEIGHT,
            duration_saturation_sec: DEFAULT_DURATION_SATURATION_SEC,
            high_confidence_min_silence_sec: DEFAULT_HIGH_CONFIDENCE_MIN_SILENCE_SEC,
            high_confidence_max_drift_sec: DEFAULT_HIGH_CONFIDENCE_MAX_DRIFT_SEC,
        }
    }

    /// Prüft alle Parameter auf Endlichkeit, zulässige Bereiche und konsistente Grenzen.
    pub fn validate(&self) -> Result<(), SnapperError> {
        let non_negative = [
            ("snap_window_sec", self.snap_window_sec),
            ("min_split_distance_sec", self.min_split_distance_sec),
            ("min_edge_distance_sec", self.min_edge_distance_sec),
            ("min_pause_sec", self.min_pause_sec),
            ("max_pause_sec", self.max_pause_sec),
            ("distance_weight", self.distance_weight),
            ("duration_weight", self.duration_weight),
            ("duration_saturation_sec", self.duration_saturation_sec),
            (
                "high_confidence_min_silence_sec",
                self.high_confidence_min_silence_sec,
            ),
            (
                "high_confidence_max_drift_sec",
                self.high_confidence_max_drift_sec,
            ),
        ];
        for (field, value) in non_negative {
            ensure_non_negative_finite(field, value)?;
        }
        self.validate_relations()
    }

    fn validate_relations(&self) -> Result<(), SnapperError> {
        if self.min_pause_sec > self.max_pause_sec {
            return Err(SnapperError::InvalidConfig {
                field: "min_pause_sec",
                reason: format!(
                    "darf nicht größer als max_pause_sec sein ({} > {})",
                    self.min_pause_sec, self.max_pause_sec
                ),
            });
        }
        if self.duration_saturation_sec <= 0.0 {
            return Err(SnapperError::InvalidConfig {
                field: "duration_saturation_sec",
                reason: format!(
                    "muss größer als 0 sein (gefunden: {})",
                    self.duration_saturation_sec
                ),
            });
        }
        if self.distance_weight + self.duration_weight <= 0.0 {
            return Err(SnapperError::InvalidConfig {
                field: "distance_weight",
                reason: "Summe aus distance_weight und duration_weight muss größer als 0 sein"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

/// Rohvorschlag eines internen Schnitt- und Pausenpunkts (z. B. vom LLM).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SplitProposal {
    /// Index des Ziel-Tracks.
    pub track_index: u32,
    /// Vom LLM vorgeschlagener Zeitstempel in Sekunden.
    pub llm_timestamp_sec: f64,
    /// Gewünschte Gesamtpause in Sekunden, inklusive der bereits vorhandenen Stille.
    pub pause_duration_sec: f64,
    /// Kurzer Textanker unmittelbar vor der Pause.
    #[serde(default)]
    pub anchor_before: String,
    /// Kurzer Textanker unmittelbar nach der Pause.
    #[serde(default)]
    pub anchor_after: String,
    /// Inhaltliche Begründung des Schnittpunkts.
    #[serde(default)]
    pub reason: String,
}

impl SplitProposal {
    /// Erstellt einen minimalen [`SplitProposal`] ohne Textanker oder Begründung.
    #[must_use]
    pub fn new(track_index: u32, llm_timestamp_sec: f64, pause_duration_sec: f64) -> Self {
        Self {
            track_index,
            llm_timestamp_sec,
            pause_duration_sec,
            anchor_before: String::new(),
            anchor_after: String::new(),
            reason: String::new(),
        }
    }
}

/// Ergebnis einer erfolgreichen Stille-Tal-Suche für einen einzelnen Zeitstempel.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapMatch {
    /// Ausgewähltes Stille-Intervall.
    pub interval: SilenceInterval,
    /// Position des Intervalls in der übergebenen Stille-Liste.
    pub interval_index: usize,
    /// Eingerasteter Zeitstempel (`interval.mid_sec`).
    pub snapped_timestamp_sec: f64,
    /// Absoluter Abstand zwischen `interval.mid_sec` und `llm_timestamp_sec`.
    pub drift_sec: f64,
    /// Gewichteter Qualitäts-Score im Bereich `[0.0, 1.0]`.
    pub score: f64,
    /// Abgeleitete Verlässlichkeitsstufe (`High` oder `Medium`).
    pub confidence: Confidence,
}

/// Grund für die Ablehnung eines vorgeschlagenen internen Splits.
#[derive(Debug, Clone, PartialEq)]
pub enum SplitRejectionReason {
    /// Der referenzierte Track ist nicht vorhanden.
    UnknownTrack {
        /// Gesuchter Track-Index.
        track_index: u32,
    },
    /// Der vorgeschlagene Zeitstempel ist `NaN` oder unendlich.
    NonFiniteTimestamp {
        /// Ungültiger Zeitstempel.
        timestamp_sec: f64,
    },
    /// Der Track hat eine Dauer von `0.0` Sekunden.
    EmptyTrack {
        /// Track-Dauer in Sekunden.
        track_duration_sec: f64,
    },
    /// Der Zeitstempel liegt außerhalb `[0.0, track_duration_sec]`.
    OutOfBounds {
        /// Vorgeschlagener Zeitstempel in Sekunden.
        timestamp_sec: f64,
        /// Dauer des Tracks in Sekunden.
        track_duration_sec: f64,
    },
    /// Der Zeitstempel liegt zu nah am Track-Anfang oder Track-Ende.
    TooCloseToBoundary {
        /// Vorgeschlagener Zeitstempel in Sekunden.
        timestamp_sec: f64,
        /// Dauer des Tracks in Sekunden.
        track_duration_sec: f64,
        /// Geforderter Mindestabstand zum Rand in Sekunden.
        min_edge_distance_sec: f64,
    },
    /// Die vorgeschlagene Pausendauer ist nicht endlich oder nicht positiv.
    InvalidPauseDuration {
        /// Ungültige Pausendauer in Sekunden.
        pause_duration_sec: f64,
    },
    /// Ein höher priorisierter Split nutzt bereits dasselbe oder ein überlappendes Stille-Tal.
    DuplicateSilenceInterval {
        /// Verworfener eingerasteter Zeitstempel in Sekunden.
        snapped_timestamp_sec: f64,
        /// Bereits akzeptierter Zeitstempel in Sekunden.
        existing_timestamp_sec: f64,
        /// Beginn des kollidierenden Stille-Intervalls in Sekunden.
        silence_start_sec: f64,
        /// Ende des kollidierenden Stille-Intervalls in Sekunden.
        silence_end_sec: f64,
    },
    /// Der Abstand zu einem bereits akzeptierten Split unterschreitet `min_split_distance_sec`.
    TooCloseToExistingSplit {
        /// Verworfener eingerasteter Zeitstempel in Sekunden.
        snapped_timestamp_sec: f64,
        /// Bereits akzeptierter Zeitstempel in Sekunden.
        existing_timestamp_sec: f64,
        /// Gemessener Abstand in Sekunden.
        distance_sec: f64,
        /// Geforderter Mindestabstand in Sekunden.
        min_split_distance_sec: f64,
    },
}

impl SplitRejectionReason {
    fn fmt_bounds_or_conflict(&self, f: &mut fmt::Formatter<'_>) -> Option<fmt::Result> {
        match self {
            Self::OutOfBounds {
                timestamp_sec,
                track_duration_sec,
            } => Some(write!(
                f,
                "Zeitstempel {timestamp_sec:.3} s liegt außerhalb [0.000 s, {track_duration_sec:.3} s]"
            )),
            Self::TooCloseToBoundary {
                timestamp_sec,
                track_duration_sec,
                min_edge_distance_sec,
            } => Some(write!(
                f,
                "Zeitstempel {timestamp_sec:.3} s liegt zu nah am Track-Rand (Dauer {track_duration_sec:.3} s, Mindestabstand {min_edge_distance_sec:.3} s)"
            )),
            Self::DuplicateSilenceInterval {
                snapped_timestamp_sec,
                existing_timestamp_sec,
                silence_start_sec,
                silence_end_sec,
            } => Some(write!(
                f,
                "Split bei {snapped_timestamp_sec:.3} s kollidiert mit Split bei {existing_timestamp_sec:.3} s im selben/überlappenden Stille-Tal [{silence_start_sec:.3} s, {silence_end_sec:.3} s]"
            )),
            Self::TooCloseToExistingSplit {
                snapped_timestamp_sec,
                existing_timestamp_sec,
                distance_sec,
                min_split_distance_sec,
            } => Some(write!(
                f,
                "Split bei {snapped_timestamp_sec:.3} s liegt nur {distance_sec:.3} s entfernt von Split bei {existing_timestamp_sec:.3} s (Mindestabstand {min_split_distance_sec:.3} s)"
            )),
            _ => None,
        }
    }
}

impl fmt::Display for SplitRejectionReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(result) = self.fmt_bounds_or_conflict(f) {
            return result;
        }
        match self {
            Self::UnknownTrack { track_index } => {
                write!(f, "Unbekannter Track-Index {track_index}")
            }
            Self::NonFiniteTimestamp { timestamp_sec } => {
                write!(f, "Zeitstempel {timestamp_sec} ist keine endliche Zahl")
            }
            Self::EmptyTrack { track_duration_sec } => {
                write!(
                    f,
                    "Track hat keine nutzbare Dauer ({track_duration_sec:.3} s)"
                )
            }
            Self::InvalidPauseDuration { pause_duration_sec } => write!(
                f,
                "Pausendauer {pause_duration_sec} s muss endlich und größer als 0 sein"
            ),
            Self::OutOfBounds { .. }
            | Self::TooCloseToBoundary { .. }
            | Self::DuplicateSilenceInterval { .. }
            | Self::TooCloseToExistingSplit { .. } => {
                unreachable!("handled in fmt_bounds_or_conflict")
            }
        }
    }
}

/// Ein bei der Validierung oder Konfliktauflösung abgelehnter Split-Vorschlag.
#[derive(Debug, Clone, PartialEq)]
pub struct RejectedSplit {
    /// Ursprüngliche Position in der Eingabeliste.
    pub proposal_index: usize,
    /// Abgelehnter Vorschlag.
    pub proposal: SplitProposal,
    /// Ablehnungsgrund.
    pub reason: SplitRejectionReason,
}

/// Nicht-fataler Hinweis aus dem Snapping- oder Pausen-Normalisierungsschritt.
#[derive(Debug, Clone, PartialEq)]
pub enum SnapWarning {
    /// Im Snap-Fenster wurde kein geeignetes Stille-Tal gefunden.
    NoSilenceInWindow {
        /// Betroffener Track-Index.
        track_index: u32,
        /// Ursprünglicher LLM-Zeitstempel in Sekunden.
        llm_timestamp_sec: f64,
        /// Verwendetes Snap-Fenster in Sekunden.
        snap_window_sec: f64,
    },
    /// Eine interne Pausendauer wurde auf `[min_pause_sec, max_pause_sec]` begrenzt.
    PauseClamped {
        /// Betroffener Track-Index.
        track_index: u32,
        /// Eingerasteter Zeitstempel in Sekunden.
        timestamp_sec: f64,
        /// Ursprünglich gewünschte Pausendauer in Sekunden.
        requested_sec: f64,
        /// Begrenzte Pausendauer in Sekunden.
        clamped_sec: f64,
        /// Untere Grenze in Sekunden.
        min_pause_sec: f64,
        /// Obere Grenze in Sekunden.
        max_pause_sec: f64,
    },
    /// Eine Pause zwischen zwei Tracks wurde auf `[min_pause_sec, max_pause_sec]` begrenzt.
    BetweenTrackPauseClamped {
        /// Track-Index vor der Pause.
        after_track_index: u32,
        /// Ursprünglich gewünschte Pausendauer in Sekunden.
        requested_sec: f64,
        /// Begrenzte Pausendauer in Sekunden.
        clamped_sec: f64,
        /// Untere Grenze in Sekunden.
        min_pause_sec: f64,
        /// Obere Grenze in Sekunden.
        max_pause_sec: f64,
    },
}

impl fmt::Display for SnapWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSilenceInWindow {
                track_index,
                llm_timestamp_sec,
                snap_window_sec,
            } => write!(
                f,
                "Track {track_index}: Kein Stille-Tal im Fenster ±{snap_window_sec:.2} s um {llm_timestamp_sec:.3} s gefunden; manuelle Prüfung erforderlich"
            ),
            Self::PauseClamped {
                track_index,
                timestamp_sec,
                requested_sec,
                clamped_sec,
                min_pause_sec,
                max_pause_sec,
            } => write!(
                f,
                "Track {track_index} bei {timestamp_sec:.3} s: Gesamtpause von {requested_sec:.3} s auf {clamped_sec:.3} s begrenzt (erlaubt: {min_pause_sec:.3}–{max_pause_sec:.3} s)"
            ),
            Self::BetweenTrackPauseClamped {
                after_track_index,
                requested_sec,
                clamped_sec,
                min_pause_sec,
                max_pause_sec,
            } => write!(
                f,
                "Nach Track {after_track_index}: Gesamtpause von {requested_sec:.3} s auf {clamped_sec:.3} s begrenzt (erlaubt: {min_pause_sec:.3}–{max_pause_sec:.3} s)"
            ),
        }
    }
}

/// Gesamtergebnis des Batch-Snappings.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapResult {
    /// Akzeptierte Splits, deterministisch nach `(track_index, snapped_timestamp_sec)` sortiert.
    pub splits: Vec<InternalSplit>,
    /// Abgelehnte Vorschläge, deterministisch nach `proposal_index` sortiert.
    pub rejected: Vec<RejectedSplit>,
    /// Warnungen für den Review-Schritt.
    pub warnings: Vec<SnapWarning>,
}

impl SnapResult {
    /// Anzahl der akzeptierten Splits mit `Confidence::Low`.
    #[must_use]
    pub fn low_confidence_count(&self) -> usize {
        self.splits
            .iter()
            .filter(|split| split.confidence == Confidence::Low)
            .count()
    }

    /// Gibt `true` zurück, wenn Ablehnungen, Warnungen oder unsichere Splits vorliegen.
    #[must_use]
    pub fn has_issues(&self) -> bool {
        !self.rejected.is_empty() || !self.warnings.is_empty() || self.low_confidence_count() > 0
    }

    /// Gibt `true` zurück, wenn das Ergebnis vor dem Export geprüft werden sollte.
    #[must_use]
    pub fn requires_review(&self) -> bool {
        self.has_issues()
    }
}

/// Modus für die Prüfung von `Confidence::Low` in [`validate_merge_plan_splits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitValidationMode {
    /// Lässt `Confidence::Low`-Splits nach bewusster Review-Prüfung zu.
    AllowLowConfidence,
    /// Lehnt `Confidence::Low`-Splits ab (z. B. für den unbeaufsichtigten `--auto`-Export).
    RejectLowConfidence,
}

/// Einzelnes Validierungsproblem innerhalb eines [`MergePlan`].
#[derive(Debug, Clone, PartialEq)]
pub enum PlanValidationIssue {
    /// Der ursprüngliche LLM-Zeitstempel liegt außerhalb `[0.0, track_duration_sec]`.
    LlmTimestampOutOfBounds {
        /// Index in `plan.internal_splits`.
        split_index: usize,
        /// Betroffener Track-Index.
        track_index: u32,
        /// Ungültiger LLM-Zeitstempel in Sekunden.
        timestamp_sec: f64,
        /// Track-Dauer in Sekunden.
        track_duration_sec: f64,
    },
    /// Der eingerastete Zeitstempel liegt zu nah am Track-Anfang oder -Ende.
    SnappedTimestampTooCloseToBoundary {
        /// Index in `plan.internal_splits`.
        split_index: usize,
        /// Betroffener Track-Index.
        track_index: u32,
        /// Eingerasteter Zeitstempel in Sekunden.
        timestamp_sec: f64,
        /// Track-Dauer in Sekunden.
        track_duration_sec: f64,
        /// Mindestabstand zum Rand in Sekunden.
        min_edge_distance_sec: f64,
    },
    /// Die eingefügte Stille eines internen Splits überschreitet `max_pause_sec`.
    SplitPauseOutOfRange {
        /// Index in `plan.internal_splits`.
        split_index: usize,
        /// Betroffener Track-Index.
        track_index: u32,
        /// Gefundene Pausendauer in Sekunden.
        pause_duration_sec: f64,
        /// Obere Grenze in Sekunden.
        max_pause_sec: f64,
    },
    /// Die eingefügte Stille zwischen zwei Tracks überschreitet `max_pause_sec`.
    BetweenTrackPauseOutOfRange {
        /// Index in `plan.between_track_pauses`.
        pause_index: usize,
        /// Track-Index vor der Pause.
        after_track_index: u32,
        /// Gefundene Pausendauer in Sekunden.
        pause_duration_sec: f64,
        /// Obere Grenze in Sekunden.
        max_pause_sec: f64,
    },
    /// Zwei interne Splits im selben Track überlappen oder liegen zu dicht beieinander.
    SplitsTooCloseOrOverlapping {
        /// Betroffener Track-Index.
        track_index: u32,
        /// Erster Zeitstempel in Sekunden.
        first_timestamp_sec: f64,
        /// Zweiter Zeitstempel in Sekunden.
        second_timestamp_sec: f64,
        /// Gemessener Abstand in Sekunden.
        distance_sec: f64,
        /// Mindestabstand in Sekunden.
        min_split_distance_sec: f64,
    },
    /// Ein Split hat `Confidence::Low` im Modus [`SplitValidationMode::RejectLowConfidence`].
    UnverifiedLowConfidence {
        /// Index in `plan.internal_splits`.
        split_index: usize,
        /// Betroffener Track-Index.
        track_index: u32,
        /// Eingerasteter Zeitstempel in Sekunden.
        timestamp_sec: f64,
    },
}

impl fmt::Display for PlanValidationIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LlmTimestampOutOfBounds {
                split_index,
                track_index,
                timestamp_sec,
                track_duration_sec,
            } => write!(
                f,
                "Split #{split_index} (Track {track_index}): LLM-Zeitstempel {timestamp_sec:.3} s liegt außerhalb [0.000 s, {track_duration_sec:.3} s]"
            ),
            Self::SnappedTimestampTooCloseToBoundary {
                split_index,
                track_index,
                timestamp_sec,
                track_duration_sec,
                min_edge_distance_sec,
            } => write!(
                f,
                "Split #{split_index} (Track {track_index}): Schnittpunkt {timestamp_sec:.3} s liegt zu nah am Rand (Dauer {track_duration_sec:.3} s, Mindestabstand {min_edge_distance_sec:.3} s)"
            ),
            Self::SplitPauseOutOfRange {
                split_index,
                track_index,
                pause_duration_sec,
                max_pause_sec,
            } => write!(
                f,
                "Split #{split_index} (Track {track_index}): Pause {pause_duration_sec:.3} s überschreitet {max_pause_sec:.3} s"
            ),
            Self::BetweenTrackPauseOutOfRange {
                pause_index,
                after_track_index,
                pause_duration_sec,
                max_pause_sec,
            } => write!(
                f,
                "Zwischen-Track-Pause #{pause_index} (nach Track {after_track_index}): Pause {pause_duration_sec:.3} s überschreitet {max_pause_sec:.3} s"
            ),
            Self::SplitsTooCloseOrOverlapping {
                track_index,
                first_timestamp_sec,
                second_timestamp_sec,
                distance_sec,
                min_split_distance_sec,
            } => write!(
                f,
                "Track {track_index}: Splits bei {first_timestamp_sec:.3} s und {second_timestamp_sec:.3} s liegen nur {distance_sec:.3} s auseinander (Mindestabstand {min_split_distance_sec:.3} s)"
            ),
            Self::UnverifiedLowConfidence {
                split_index,
                track_index,
                timestamp_sec,
            } => write!(
                f,
                "Split #{split_index} (Track {track_index}, {timestamp_sec:.3} s) hat Confidence::Low und erfordert manuelle Prüfung"
            ),
        }
    }
}

/// Sucht im Fenster `±snap_window_sec` das optimale gültige Stille-Intervall.
///
/// Ein Intervall kommt nur infrage, wenn sein Mittelpunkt streng innerhalb des
/// Track-Inneren (unter Beachtung von `min_edge_distance_sec`) liegt und der
/// Zeitstempel entweder im Intervall selbst oder innerhalb von `snap_window_sec`
/// vom Mittelpunkt entfernt liegt.
pub fn find_best_silence_match(
    llm_timestamp_sec: f64,
    track_duration_sec: f64,
    silences: &[SilenceInterval],
    config: &SnapperConfig,
) -> Result<Option<SnapMatch>, SnapperError> {
    config.validate()?;
    validate_silences(silences)?;
    if !is_searchable_input(llm_timestamp_sec, track_duration_sec) {
        return Ok(None);
    }
    Ok(select_best_silence(
        llm_timestamp_sec,
        track_duration_sec,
        silences,
        config,
    ))
}

/// Rastet eine Liste von Split-Vorschlägen deterministisch an den Tracks ein und validiert sie.
pub fn snap_proposals(
    tracks: &[TrackInfo],
    proposals: &[SplitProposal],
    config: &SnapperConfig,
) -> Result<SnapResult, SnapperError> {
    config.validate()?;
    let track_map = index_and_validate_tracks(tracks)?;

    let mut grouped: BTreeMap<u32, Vec<SnapCandidate>> = BTreeMap::new();
    let mut rejected = Vec::new();
    for (proposal_index, proposal) in proposals.iter().enumerate() {
        match prepare_candidate(proposal_index, proposal, &track_map, config)? {
            CandidateOutcome::Ready(candidate) => {
                grouped
                    .entry(candidate.proposal.track_index)
                    .or_default()
                    .push(candidate);
            }
            CandidateOutcome::Rejected(rejection) => rejected.push(rejection),
        }
    }

    let mut splits = Vec::new();
    let mut warnings = Vec::new();
    for candidates in grouped.into_values() {
        let (track_splits, track_rejected, track_warnings) =
            resolve_track_candidates(candidates, config);
        splits.extend(track_splits);
        rejected.extend(track_rejected);
        warnings.extend(track_warnings);
    }
    rejected.sort_by_key(|item| item.proposal_index);

    Ok(SnapResult {
        splits,
        rejected,
        warnings,
    })
}

/// Begrenzt alle Pausen zwischen Tracks auf `[min_pause_sec, max_pause_sec]`.
pub fn normalize_between_track_pauses(
    pauses: &[BetweenTrackPause],
    config: &SnapperConfig,
) -> Result<(Vec<BetweenTrackPause>, Vec<SnapWarning>), SnapperError> {
    config.validate()?;
    let mut normalized = Vec::with_capacity(pauses.len());
    let mut warnings = Vec::new();
    for pause in pauses {
        pause.validate()?;
        let requested = pause.duration_sec;
        let clamped = requested.clamp(config.min_pause_sec, config.max_pause_sec);
        let mut updated = pause.clone();
        updated.duration_sec = clamped;
        if (clamped - requested).abs() > EPSILON_SEC {
            warnings.push(SnapWarning::BetweenTrackPauseClamped {
                after_track_index: pause.after_track_index,
                requested_sec: requested,
                clamped_sec: clamped,
                min_pause_sec: config.min_pause_sec,
                max_pause_sec: config.max_pause_sec,
            });
        }
        normalized.push(updated);
    }
    Ok((normalized, warnings))
}

/// Wendet Snapping und Pausen-Begrenzung direkt auf einen [`MergePlan`] an und validiert ihn.
///
/// `proposals` und `plan.between_track_pauses` müssen Gesamtpausen enthalten (LLM-Vorschlag).
/// Danach steht im Plan nur noch die im Original fehlende Stille; die Funktion darf
/// deshalb nicht ein zweites Mal auf denselben Plan angewendet werden.
pub fn apply_to_merge_plan(
    plan: &mut MergePlan,
    proposals: &[SplitProposal],
    config: &SnapperConfig,
) -> Result<SnapResult, SnapperError> {
    let mut result = snap_proposals(&plan.tracks, proposals, config)?;
    let (mut normalized_pauses, pause_warnings) =
        normalize_between_track_pauses(&plan.between_track_pauses, config)?;
    for pause in &mut normalized_pauses {
        let existing = plan.existing_silence_after_track(pause.after_track_index);
        pause.duration_sec = missing_silence_sec(pause.duration_sec, existing);
    }
    plan.internal_splits = result.splits.clone();
    plan.between_track_pauses = normalized_pauses;
    result.warnings.extend(pause_warnings);
    plan.validate()?;
    Ok(result)
}

/// Validiert alle internen Splits und Zwischen-Track-Pausen eines bestehenden [`MergePlan`].
pub fn validate_merge_plan_splits(
    plan: &MergePlan,
    config: &SnapperConfig,
    mode: SplitValidationMode,
) -> Result<(), SnapperError> {
    config.validate()?;
    plan.validate()?;

    let track_map: HashMap<u32, &TrackInfo> = plan.tracks.iter().map(|t| (t.index, t)).collect();
    let mut issues = Vec::new();
    let mut by_track: BTreeMap<u32, Vec<f64>> = BTreeMap::new();

    let ctx = SplitValidationCtx { config, mode };
    for (split_index, split) in plan.internal_splits.iter().enumerate() {
        let Some(track) = track_map.get(&split.track_index) else {
            continue;
        };
        collect_split_issues(split_index, split, track, ctx, &mut issues);
        by_track
            .entry(split.track_index)
            .or_default()
            .push(split.snapped_timestamp_sec);
    }
    collect_between_track_pause_issues(&plan.between_track_pauses, config, &mut issues);
    collect_spacing_issues(by_track, config.min_split_distance_sec, &mut issues);

    if issues.is_empty() {
        Ok(())
    } else {
        Err(SnapperError::PlanValidationFailed { issues })
    }
}

struct SnapCandidate {
    proposal_index: usize,
    proposal: SplitProposal,
    snapped_timestamp_sec: f64,
    drift_sec: f64,
    snap_score: f64,
    confidence: Confidence,
    matched_silence: Option<(usize, SilenceInterval)>,
}

enum CandidateOutcome {
    Ready(SnapCandidate),
    Rejected(RejectedSplit),
}

fn ensure_non_negative_finite(field: &'static str, value: f64) -> Result<(), SnapperError> {
    if !value.is_finite() || value < 0.0 {
        return Err(SnapperError::InvalidConfig {
            field,
            reason: format!("muss eine endliche Zahl >= 0 sein (gefunden: {value})"),
        });
    }
    Ok(())
}

fn format_plan_validation_error(issues: &[PlanValidationIssue]) -> String {
    let details = issues
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "MergePlan enthält {} Validierungsproblem(e): {details}",
        issues.len()
    )
}

fn is_within_track_interior(
    timestamp_sec: f64,
    track_duration_sec: f64,
    min_edge_distance_sec: f64,
) -> bool {
    if track_duration_sec <= 0.0 {
        return false;
    }
    let strictly_inside =
        timestamp_sec > EPSILON_SEC && timestamp_sec < track_duration_sec - EPSILON_SEC;
    let respects_edges = timestamp_sec >= min_edge_distance_sec - EPSILON_SEC
        && timestamp_sec <= track_duration_sec - min_edge_distance_sec + EPSILON_SEC;
    strictly_inside && respects_edges
}

fn validate_silences(silences: &[SilenceInterval]) -> Result<(), ModelError> {
    for interval in silences {
        interval.validate()?;
    }
    Ok(())
}

fn is_searchable_input(llm_timestamp_sec: f64, track_duration_sec: f64) -> bool {
    llm_timestamp_sec.is_finite() && track_duration_sec.is_finite() && track_duration_sec > 0.0
}

fn select_best_silence(
    llm_timestamp_sec: f64,
    track_duration_sec: f64,
    silences: &[SilenceInterval],
    config: &SnapperConfig,
) -> Option<SnapMatch> {
    let mut best: Option<SnapMatch> = None;
    for (interval_index, interval) in silences.iter().enumerate() {
        let Some(candidate) = evaluate_silence_candidate(
            llm_timestamp_sec,
            track_duration_sec,
            interval_index,
            interval,
            config,
        ) else {
            continue;
        };
        let replace = best
            .as_ref()
            .is_none_or(|current| is_better_match(&candidate, current));
        if replace {
            best = Some(candidate);
        }
    }
    best
}

fn evaluate_silence_candidate(
    llm_timestamp_sec: f64,
    track_duration_sec: f64,
    interval_index: usize,
    interval: &SilenceInterval,
    config: &SnapperConfig,
) -> Option<SnapMatch> {
    if !is_within_track_interior(
        interval.mid_sec,
        track_duration_sec,
        config.min_edge_distance_sec,
    ) {
        return None;
    }
    let inside_interval = llm_timestamp_sec >= interval.start_sec - EPSILON_SEC
        && llm_timestamp_sec <= interval.end_sec + EPSILON_SEC;
    let mid_drift = (interval.mid_sec - llm_timestamp_sec).abs();
    if !inside_interval && mid_drift > config.snap_window_sec + EPSILON_SEC {
        return None;
    }
    let effective_dist = if inside_interval { 0.0 } else { mid_drift };
    let score = compute_silence_score(effective_dist, interval.duration_sec, config);
    let confidence = classify_confidence(inside_interval, mid_drift, interval.duration_sec, config);
    Some(SnapMatch {
        interval: interval.clone(),
        interval_index,
        snapped_timestamp_sec: interval.mid_sec,
        drift_sec: mid_drift,
        score,
        confidence,
    })
}

fn compute_silence_score(effective_dist: f64, duration_sec: f64, config: &SnapperConfig) -> f64 {
    let proximity = if config.snap_window_sec > 0.0 {
        (1.0 - (effective_dist / config.snap_window_sec).min(1.0)).max(0.0)
    } else if effective_dist <= EPSILON_SEC {
        1.0
    } else {
        0.0
    };
    let duration_score = (duration_sec / config.duration_saturation_sec).clamp(0.0, 1.0);
    let weight_sum = config.distance_weight + config.duration_weight;
    (config.distance_weight * proximity + config.duration_weight * duration_score) / weight_sum
}

fn classify_confidence(
    inside_interval: bool,
    mid_drift: f64,
    duration_sec: f64,
    config: &SnapperConfig,
) -> Confidence {
    let long_enough = duration_sec + EPSILON_SEC >= config.high_confidence_min_silence_sec;
    let close_enough =
        inside_interval || mid_drift <= config.high_confidence_max_drift_sec + EPSILON_SEC;
    if long_enough && close_enough {
        Confidence::High
    } else {
        Confidence::Medium
    }
}

fn is_better_match(candidate: &SnapMatch, current: &SnapMatch) -> bool {
    if (candidate.score - current.score).abs() > SCORE_TIE_EPSILON {
        return candidate.score > current.score;
    }
    if (candidate.drift_sec - current.drift_sec).abs() > EPSILON_SEC {
        return candidate.drift_sec < current.drift_sec;
    }
    if (candidate.interval.duration_sec - current.interval.duration_sec).abs() > EPSILON_SEC {
        return candidate.interval.duration_sec > current.interval.duration_sec;
    }
    candidate.interval.mid_sec < current.interval.mid_sec
}

fn index_and_validate_tracks(tracks: &[TrackInfo]) -> Result<HashMap<u32, &TrackInfo>, ModelError> {
    let mut seen = HashSet::with_capacity(tracks.len());
    let mut map = HashMap::with_capacity(tracks.len());
    for track in tracks {
        track.validate()?;
        if !seen.insert(track.index) {
            return Err(ModelError::DuplicateTrackIndex { index: track.index });
        }
        map.insert(track.index, track);
    }
    Ok(map)
}

fn reject(
    proposal_index: usize,
    proposal: &SplitProposal,
    reason: SplitRejectionReason,
) -> CandidateOutcome {
    CandidateOutcome::Rejected(RejectedSplit {
        proposal_index,
        proposal: proposal.clone(),
        reason,
    })
}

fn prepare_candidate(
    proposal_index: usize,
    proposal: &SplitProposal,
    track_map: &HashMap<u32, &TrackInfo>,
    config: &SnapperConfig,
) -> Result<CandidateOutcome, SnapperError> {
    let Some(track) = track_map.get(&proposal.track_index) else {
        return Ok(reject(
            proposal_index,
            proposal,
            SplitRejectionReason::UnknownTrack {
                track_index: proposal.track_index,
            },
        ));
    };
    if let Some(reason) = validate_proposal_basics(proposal, track.duration_sec) {
        return Ok(reject(proposal_index, proposal, reason));
    }
    build_snapped_candidate(proposal_index, proposal, track, config)
}

fn validate_proposal_basics(
    proposal: &SplitProposal,
    track_duration_sec: f64,
) -> Option<SplitRejectionReason> {
    let ts = proposal.llm_timestamp_sec;
    if !ts.is_finite() {
        return Some(SplitRejectionReason::NonFiniteTimestamp { timestamp_sec: ts });
    }
    if !proposal.pause_duration_sec.is_finite() || proposal.pause_duration_sec <= 0.0 {
        return Some(SplitRejectionReason::InvalidPauseDuration {
            pause_duration_sec: proposal.pause_duration_sec,
        });
    }
    if track_duration_sec <= 0.0 {
        return Some(SplitRejectionReason::EmptyTrack { track_duration_sec });
    }
    if ts < 0.0 || ts > track_duration_sec {
        return Some(SplitRejectionReason::OutOfBounds {
            timestamp_sec: ts,
            track_duration_sec,
        });
    }
    None
}

fn build_snapped_candidate(
    proposal_index: usize,
    proposal: &SplitProposal,
    track: &TrackInfo,
    config: &SnapperConfig,
) -> Result<CandidateOutcome, SnapperError> {
    if !is_within_track_interior(proposal.llm_timestamp_sec, track.duration_sec, 0.0) {
        return Ok(reject(
            proposal_index,
            proposal,
            SplitRejectionReason::TooCloseToBoundary {
                timestamp_sec: proposal.llm_timestamp_sec,
                track_duration_sec: track.duration_sec,
                min_edge_distance_sec: config.min_edge_distance_sec,
            },
        ));
    }
    let matched = find_best_silence_match(
        proposal.llm_timestamp_sec,
        track.duration_sec,
        &track.silence_intervals,
        config,
    )?;
    if let Some(found) = matched {
        return Ok(CandidateOutcome::Ready(SnapCandidate {
            proposal_index,
            proposal: proposal.clone(),
            snapped_timestamp_sec: found.snapped_timestamp_sec,
            drift_sec: found.drift_sec,
            snap_score: found.score,
            confidence: found.confidence,
            matched_silence: Some((found.interval_index, found.interval)),
        }));
    }
    if !is_within_track_interior(
        proposal.llm_timestamp_sec,
        track.duration_sec,
        config.min_edge_distance_sec,
    ) {
        return Ok(reject(
            proposal_index,
            proposal,
            SplitRejectionReason::TooCloseToBoundary {
                timestamp_sec: proposal.llm_timestamp_sec,
                track_duration_sec: track.duration_sec,
                min_edge_distance_sec: config.min_edge_distance_sec,
            },
        ));
    }
    Ok(CandidateOutcome::Ready(SnapCandidate {
        proposal_index,
        proposal: proposal.clone(),
        snapped_timestamp_sec: proposal.llm_timestamp_sec,
        drift_sec: f64::INFINITY,
        snap_score: 0.0,
        confidence: Confidence::Low,
        matched_silence: None,
    }))
}

fn confidence_rank(confidence: Confidence) -> u8 {
    match confidence {
        Confidence::High => 2,
        Confidence::Medium => 1,
        Confidence::Low => 0,
    }
}

fn compare_candidate_priority(a: &SnapCandidate, b: &SnapCandidate) -> std::cmp::Ordering {
    confidence_rank(b.confidence)
        .cmp(&confidence_rank(a.confidence))
        .then_with(|| b.snap_score.total_cmp(&a.snap_score))
        .then_with(|| a.drift_sec.total_cmp(&b.drift_sec))
        .then_with(|| a.proposal_index.cmp(&b.proposal_index))
}

fn intervals_overlap(a: &SilenceInterval, b: &SilenceInterval) -> bool {
    a.start_sec < b.end_sec - EPSILON_SEC && b.start_sec < a.end_sec - EPSILON_SEC
}

fn detect_conflict(
    candidate: &SnapCandidate,
    accepted: &[SnapCandidate],
    min_split_distance_sec: f64,
) -> Option<SplitRejectionReason> {
    for existing in accepted {
        if let Some(reason) = check_silence_conflict(candidate, existing) {
            return Some(reason);
        }
        let dist = (candidate.snapped_timestamp_sec - existing.snapped_timestamp_sec).abs();
        if dist <= EPSILON_SEC || dist < min_split_distance_sec - EPSILON_SEC {
            return Some(SplitRejectionReason::TooCloseToExistingSplit {
                snapped_timestamp_sec: candidate.snapped_timestamp_sec,
                existing_timestamp_sec: existing.snapped_timestamp_sec,
                distance_sec: dist,
                min_split_distance_sec,
            });
        }
    }
    None
}

fn check_silence_conflict(
    candidate: &SnapCandidate,
    existing: &SnapCandidate,
) -> Option<SplitRejectionReason> {
    let (Some((cand_idx, cand_iv)), Some((exist_idx, exist_iv))) =
        (&candidate.matched_silence, &existing.matched_silence)
    else {
        return None;
    };
    if cand_idx == exist_idx || intervals_overlap(cand_iv, exist_iv) {
        return Some(SplitRejectionReason::DuplicateSilenceInterval {
            snapped_timestamp_sec: candidate.snapped_timestamp_sec,
            existing_timestamp_sec: existing.snapped_timestamp_sec,
            silence_start_sec: cand_iv.start_sec,
            silence_end_sec: cand_iv.end_sec,
        });
    }
    None
}

fn resolve_track_candidates(
    mut candidates: Vec<SnapCandidate>,
    config: &SnapperConfig,
) -> (Vec<InternalSplit>, Vec<RejectedSplit>, Vec<SnapWarning>) {
    candidates.sort_by(compare_candidate_priority);
    let mut accepted: Vec<SnapCandidate> = Vec::new();
    let mut rejected = Vec::new();

    for candidate in candidates {
        if let Some(reason) = detect_conflict(&candidate, &accepted, config.min_split_distance_sec)
        {
            rejected.push(RejectedSplit {
                proposal_index: candidate.proposal_index,
                proposal: candidate.proposal,
                reason,
            });
        } else {
            accepted.push(candidate);
        }
    }

    accepted.sort_by(|a, b| {
        a.snapped_timestamp_sec
            .total_cmp(&b.snapped_timestamp_sec)
            .then_with(|| a.proposal_index.cmp(&b.proposal_index))
    });

    let mut splits = Vec::with_capacity(accepted.len());
    let mut warnings = Vec::new();
    for candidate in accepted {
        let (split, split_warnings) = finalize_split(candidate, config);
        splits.push(split);
        warnings.extend(split_warnings);
    }
    (splits, rejected, warnings)
}

fn finalize_split(
    candidate: SnapCandidate,
    config: &SnapperConfig,
) -> (InternalSplit, Vec<SnapWarning>) {
    let mut warnings = Vec::new();
    let mut messages = Vec::new();

    if candidate.confidence == Confidence::Low {
        let warn = SnapWarning::NoSilenceInWindow {
            track_index: candidate.proposal.track_index,
            llm_timestamp_sec: candidate.proposal.llm_timestamp_sec,
            snap_window_sec: config.snap_window_sec,
        };
        messages.push(warn.to_string());
        warnings.push(warn);
    }

    let requested = candidate.proposal.pause_duration_sec;
    let clamped = requested.clamp(config.min_pause_sec, config.max_pause_sec);
    if (clamped - requested).abs() > EPSILON_SEC {
        let warn = SnapWarning::PauseClamped {
            track_index: candidate.proposal.track_index,
            timestamp_sec: candidate.snapped_timestamp_sec,
            requested_sec: requested,
            clamped_sec: clamped,
            min_pause_sec: config.min_pause_sec,
            max_pause_sec: config.max_pause_sec,
        };
        messages.push(warn.to_string());
        warnings.push(warn);
    }

    let warning = if messages.is_empty() {
        None
    } else {
        Some(messages.join("; "))
    };
    let existing = candidate
        .matched_silence
        .as_ref()
        .map_or(0.0, |(_, interval)| interval.duration_sec);
    let split = InternalSplit {
        track_index: candidate.proposal.track_index,
        llm_timestamp_sec: candidate.proposal.llm_timestamp_sec,
        snapped_timestamp_sec: candidate.snapped_timestamp_sec,
        pause_duration_sec: missing_silence_sec(clamped, existing),
        anchor_before: candidate.proposal.anchor_before,
        anchor_after: candidate.proposal.anchor_after,
        reason: candidate.proposal.reason,
        confidence: candidate.confidence,
        warning,
    };
    (split, warnings)
}

/// Stille, die noch fehlt, damit an einer Stelle insgesamt `target_sec` zu hören sind.
/// Vorhandene Stille wird nie gekürzt; gerundet auf Millisekunden.
fn missing_silence_sec(target_sec: f64, existing_sec: f64) -> f64 {
    ((target_sec - existing_sec).max(0.0) * 1000.0).round() / 1000.0
}

/// Negative und nicht endliche Werte weist bereits [`MergePlan::validate`] ab.
fn is_pause_in_range(pause_sec: f64, config: &SnapperConfig) -> bool {
    pause_sec <= config.max_pause_sec + EPSILON_SEC
}

#[derive(Clone, Copy)]
struct SplitValidationCtx<'a> {
    config: &'a SnapperConfig,
    mode: SplitValidationMode,
}

fn collect_split_issues(
    split_index: usize,
    split: &InternalSplit,
    track: &TrackInfo,
    ctx: SplitValidationCtx<'_>,
    issues: &mut Vec<PlanValidationIssue>,
) {
    let config = ctx.config;
    if split.llm_timestamp_sec > track.duration_sec + EPSILON_SEC {
        issues.push(PlanValidationIssue::LlmTimestampOutOfBounds {
            split_index,
            track_index: split.track_index,
            timestamp_sec: split.llm_timestamp_sec,
            track_duration_sec: track.duration_sec,
        });
    }
    if !is_within_track_interior(
        split.snapped_timestamp_sec,
        track.duration_sec,
        config.min_edge_distance_sec,
    ) {
        issues.push(PlanValidationIssue::SnappedTimestampTooCloseToBoundary {
            split_index,
            track_index: split.track_index,
            timestamp_sec: split.snapped_timestamp_sec,
            track_duration_sec: track.duration_sec,
            min_edge_distance_sec: config.min_edge_distance_sec,
        });
    }
    if !is_pause_in_range(split.pause_duration_sec, config) {
        issues.push(PlanValidationIssue::SplitPauseOutOfRange {
            split_index,
            track_index: split.track_index,
            pause_duration_sec: split.pause_duration_sec,
            max_pause_sec: config.max_pause_sec,
        });
    }
    if ctx.mode == SplitValidationMode::RejectLowConfidence && split.confidence == Confidence::Low {
        issues.push(PlanValidationIssue::UnverifiedLowConfidence {
            split_index,
            track_index: split.track_index,
            timestamp_sec: split.snapped_timestamp_sec,
        });
    }
}

fn collect_between_track_pause_issues(
    pauses: &[BetweenTrackPause],
    config: &SnapperConfig,
    issues: &mut Vec<PlanValidationIssue>,
) {
    for (pause_index, pause) in pauses.iter().enumerate() {
        if !is_pause_in_range(pause.duration_sec, config) {
            issues.push(PlanValidationIssue::BetweenTrackPauseOutOfRange {
                pause_index,
                after_track_index: pause.after_track_index,
                pause_duration_sec: pause.duration_sec,
                max_pause_sec: config.max_pause_sec,
            });
        }
    }
}

fn collect_spacing_issues(
    by_track: BTreeMap<u32, Vec<f64>>,
    min_split_distance_sec: f64,
    issues: &mut Vec<PlanValidationIssue>,
) {
    for (track_index, mut timestamps) in by_track {
        timestamps.sort_by(f64::total_cmp);
        for pair in timestamps.windows(2) {
            let first = pair[0];
            let second = pair[1];
            let distance = second - first;
            if distance <= EPSILON_SEC || distance < min_split_distance_sec - EPSILON_SEC {
                issues.push(PlanValidationIssue::SplitsTooCloseOrOverlapping {
                    track_index,
                    first_timestamp_sec: first,
                    second_timestamp_sec: second,
                    distance_sec: distance,
                    min_split_distance_sec,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AudioMetadata, EncodingProfile};
    use std::path::PathBuf;

    fn silence(start_sec: f64, end_sec: f64) -> SilenceInterval {
        SilenceInterval::from_bounds(start_sec, end_sec).expect("valid silence interval")
    }

    fn track(index: u32, duration_sec: f64, silence_intervals: Vec<SilenceInterval>) -> TrackInfo {
        TrackInfo {
            index,
            path: PathBuf::from(format!("track{index}.mp3")),
            duration_sec,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(320_000),
            silence_intervals,
        }
    }

    fn approx_eq(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn exact_hit_and_inside_long_interval_snap_to_midpoint_with_high_confidence() {
        let cfg = SnapperConfig::default();
        let silences = vec![silence(4.0, 5.2), silence(10.0, 18.0)];

        let exact = find_best_silence_match(4.6, 30.0, &silences, &cfg)
            .expect("valid call")
            .expect("should match midpoint");
        assert!(approx_eq(exact.snapped_timestamp_sec, 4.6));
        assert_eq!(exact.confidence, Confidence::High);
        assert!(approx_eq(exact.drift_sec, 0.0));

        // Sehr langes Intervall: llm liegt im Intervall, aber > 2s vom Mittelpunkt entfernt.
        let inside_long = find_best_silence_match(10.5, 30.0, &silences, &cfg)
            .expect("valid call")
            .expect("should match long enclosing interval");
        assert!(approx_eq(inside_long.snapped_timestamp_sec, 14.0));
        assert_eq!(inside_long.confidence, Confidence::High);
        assert!(approx_eq(inside_long.drift_sec, 3.5));
    }

    #[test]
    fn drift_within_window_classifies_high_and_medium_confidence() {
        let cfg = SnapperConfig::default();
        let silences = vec![
            silence(5.0, 6.0),   // mid 5.5, dur 1.0
            silence(12.0, 12.3), // mid 12.15, dur 0.3 (kurz)
            silence(20.0, 21.0), // mid 20.5, dur 1.0
        ];

        let high = find_best_silence_match(4.8, 30.0, &silences, &cfg)
            .expect("valid")
            .expect("match");
        assert!(approx_eq(high.snapped_timestamp_sec, 5.5));
        assert_eq!(high.confidence, Confidence::High);

        let short_med = find_best_silence_match(12.0, 30.0, &silences, &cfg)
            .expect("valid")
            .expect("match");
        assert!(approx_eq(short_med.snapped_timestamp_sec, 12.15));
        assert_eq!(short_med.confidence, Confidence::Medium);

        let far_med = find_best_silence_match(18.7, 30.0, &silences, &cfg)
            .expect("valid")
            .expect("match");
        assert!(approx_eq(far_med.snapped_timestamp_sec, 20.5));
        assert_eq!(far_med.confidence, Confidence::Medium);
    }

    #[test]
    fn snap_window_boundary_and_zero_window_behave_deterministically() {
        let cfg = SnapperConfig::default();
        let silences = vec![silence(9.5, 10.5)]; // mid 10.0

        assert!(
            find_best_silence_match(8.0, 30.0, &silences, &cfg)
                .expect("valid")
                .is_some()
        );
        assert!(
            find_best_silence_match(7.99, 30.0, &silences, &cfg)
                .expect("valid")
                .is_none()
        );

        let zero_cfg = SnapperConfig {
            snap_window_sec: 0.0,
            ..SnapperConfig::default()
        };
        assert!(
            find_best_silence_match(10.0, 30.0, &silences, &zero_cfg)
                .expect("valid")
                .is_some()
        );
        assert!(
            find_best_silence_match(9.6, 30.0, &silences, &zero_cfg)
                .expect("valid")
                .is_some()
        );
        assert!(
            find_best_silence_match(9.49, 30.0, &silences, &zero_cfg)
                .expect("valid")
                .is_none()
        );
    }

    #[test]
    fn weighted_scoring_balances_distance_and_duration_with_stable_tie_breaking() {
        let cfg = SnapperConfig::default();

        // Gleiche Dauer -> näheres Tal gewinnt.
        let equal_dur = vec![silence(8.5, 9.1), silence(10.0, 10.6)];
        let nearer = find_best_silence_match(9.9, 30.0, &equal_dur, &cfg)
            .expect("valid")
            .expect("match");
        assert!(approx_eq(nearer.snapped_timestamp_sec, 10.3));

        // Gleiche Distanz -> längeres Tal gewinnt.
        let equal_dist = vec![silence(9.1, 9.5), silence(10.3, 11.1)]; // mids 9.3 (-0.7) vs 10.7 (+0.7)
        let longer = find_best_silence_match(10.0, 30.0, &equal_dist, &cfg)
            .expect("valid")
            .expect("match");
        assert!(approx_eq(longer.snapped_timestamp_sec, 10.7));

        // Klares 1.2s-Tal leicht weiter entfernt schlägt 0.3s-Atempause leicht näher.
        let breath_vs_valley = vec![silence(9.6, 9.9), silence(10.1, 11.3)];
        let valley = find_best_silence_match(9.95, 30.0, &breath_vs_valley, &cfg)
            .expect("valid")
            .expect("match");
        assert!(approx_eq(valley.snapped_timestamp_sec, 10.7));

        // Weit entferntes langes Tal schlägt keinen exakten Treffer.
        let exact_vs_far = vec![silence(9.7, 10.0), silence(11.0, 12.2)];
        let exact_win = find_best_silence_match(9.85, 30.0, &exact_vs_far, &cfg)
            .expect("valid")
            .expect("match");
        assert!(approx_eq(exact_win.snapped_timestamp_sec, 9.85));

        // Identische Kandidaten in umgekehrter Reihenfolge liefern immer das kleinere mid.
        let tied = vec![silence(10.7, 11.3), silence(8.7, 9.3)]; // mids 11.0 (+1.0) vs 9.0 (-1.0)
        let tie_match = find_best_silence_match(10.0, 30.0, &tied, &cfg)
            .expect("valid")
            .expect("match");
        assert!(approx_eq(tie_match.snapped_timestamp_sec, 9.0));
    }

    #[test]
    fn outside_window_and_empty_silence_list_keep_original_with_low_confidence() {
        let cfg = SnapperConfig::default();
        let tracks = vec![
            track(1, 30.0, vec![silence(3.0, 4.0)]),
            track(2, 20.0, Vec::new()),
        ];
        let proposals = vec![
            SplitProposal::new(1, 15.0, 1.5),
            SplitProposal::new(2, 8.0, 2.0),
        ];

        let result = snap_proposals(&tracks, &proposals, &cfg).expect("snap should succeed");
        assert!(result.rejected.is_empty());
        assert_eq!(result.splits.len(), 2);
        assert_eq!(result.low_confidence_count(), 2);
        assert!(result.requires_review());
        assert!(result.has_issues());

        for (split, expected_ts) in result.splits.iter().zip([15.0, 8.0]) {
            assert!(approx_eq(split.snapped_timestamp_sec, expected_ts));
            assert_eq!(split.confidence, Confidence::Low);
            let warn = split.warning.as_deref().expect("warning expected");
            assert!(warn.contains("Kein Stille-Tal"));
        }
    }

    #[test]
    fn duplicate_and_overlapping_silences_keep_best_proposal_regardless_of_order() {
        let cfg = SnapperConfig::default();
        let tracks = vec![track(
            1,
            40.0,
            vec![
                silence(9.4, 10.6),  // idx 0, mid 10.0
                silence(20.0, 21.0), // idx 1, überlappt idx 2
                silence(20.6, 21.6), // idx 2, überlappt idx 1
            ],
        )];
        let forward = vec![
            SplitProposal::new(1, 10.0, 1.5),
            SplitProposal::new(1, 11.4, 1.5),
            SplitProposal::new(1, 20.5, 1.5),
            SplitProposal::new(1, 21.8, 1.5),
        ];
        let reversed: Vec<SplitProposal> = forward.iter().rev().cloned().collect();

        let res_fwd = snap_proposals(&tracks, &forward, &cfg).expect("fwd");
        let res_rev = snap_proposals(&tracks, &reversed, &cfg).expect("rev");

        assert_eq!(res_fwd.splits, res_rev.splits);
        assert_eq!(res_fwd.splits.len(), 2);
        assert!(approx_eq(res_fwd.splits[0].snapped_timestamp_sec, 10.0));
        assert!(approx_eq(res_fwd.splits[0].llm_timestamp_sec, 10.0));
        assert!(approx_eq(res_fwd.splits[1].snapped_timestamp_sec, 20.5));
        assert_eq!(res_fwd.rejected.len(), 2);
        assert!(res_fwd.rejected.iter().all(|rej| matches!(
            rej.reason,
            SplitRejectionReason::DuplicateSilenceInterval { .. }
        )));
    }

    #[test]
    fn close_splits_are_rejected_and_multi_track_output_is_sorted() {
        let cfg = SnapperConfig {
            min_split_distance_sec: 2.0,
            ..SnapperConfig::default()
        };
        let tracks = vec![
            track(2, 30.0, vec![silence(12.0, 12.6), silence(4.0, 4.8)]),
            track(1, 30.0, vec![silence(9.5, 10.5), silence(10.8, 11.8)]),
        ];
        let proposals = vec![
            SplitProposal::new(2, 12.3, 1.0),
            SplitProposal::new(1, 11.3, 1.5),
            SplitProposal::new(1, 10.0, 1.5),
            SplitProposal::new(2, 4.4, 2.0),
        ];

        let res = snap_proposals(&tracks, &proposals, &cfg).expect("snap");
        assert_eq!(res.splits.len(), 3);
        assert_eq!(res.splits[0].track_index, 1);
        assert!(approx_eq(res.splits[0].snapped_timestamp_sec, 11.3));
        assert_eq!(res.splits[1].track_index, 2);
        assert!(approx_eq(res.splits[1].snapped_timestamp_sec, 4.4));
        assert_eq!(res.splits[2].track_index, 2);
        assert!(approx_eq(res.splits[2].snapped_timestamp_sec, 12.3));

        assert_eq!(res.rejected.len(), 1);
        assert_eq!(res.rejected[0].proposal_index, 2);
        assert!(matches!(
            res.rejected[0].reason,
            SplitRejectionReason::TooCloseToExistingSplit { .. }
        ));
    }

    #[test]
    fn edge_cases_reject_unknown_non_finite_and_empty_tracks() {
        let cfg = SnapperConfig::default();
        let tracks = vec![track(1, 10.0, Vec::new()), track(2, 0.0, Vec::new())];
        let proposals = vec![
            SplitProposal::new(99, 5.0, 1.0),
            SplitProposal::new(1, f64::NAN, 1.0),
            SplitProposal::new(1, f64::INFINITY, 1.0),
            SplitProposal::new(2, 0.0, 1.0),
        ];

        let res = snap_proposals(&tracks, &proposals, &cfg).expect("snap");
        assert!(res.splits.is_empty());
        assert_eq!(res.rejected.len(), proposals.len());
        assert!(matches!(
            res.rejected[0].reason,
            SplitRejectionReason::UnknownTrack { track_index: 99 }
        ));
        assert!(matches!(
            res.rejected[1].reason,
            SplitRejectionReason::NonFiniteTimestamp { .. }
        ));
        assert!(matches!(
            res.rejected[2].reason,
            SplitRejectionReason::NonFiniteTimestamp { .. }
        ));
        assert!(matches!(
            res.rejected[3].reason,
            SplitRejectionReason::EmptyTrack { .. }
        ));
    }

    #[test]
    fn edge_cases_reject_out_of_bounds_and_boundary_timestamps() {
        let cfg = SnapperConfig {
            min_edge_distance_sec: 0.0,
            ..SnapperConfig::default()
        };
        let tracks = vec![track(1, 10.0, vec![silence(0.0, 0.2), silence(9.8, 10.0)])];
        let proposals = vec![
            SplitProposal::new(1, -0.1, 1.0),
            SplitProposal::new(1, 10.1, 1.0),
            SplitProposal::new(1, 0.0, 1.0),
            SplitProposal::new(1, 10.0, 1.0),
        ];

        let res = snap_proposals(&tracks, &proposals, &cfg).expect("snap");
        assert!(res.splits.is_empty());
        assert_eq!(res.rejected.len(), proposals.len());
        assert!(matches!(
            res.rejected[0].reason,
            SplitRejectionReason::OutOfBounds { .. }
        ));
        assert!(matches!(
            res.rejected[1].reason,
            SplitRejectionReason::OutOfBounds { .. }
        ));
        assert!(matches!(
            res.rejected[2].reason,
            SplitRejectionReason::TooCloseToBoundary { .. }
        ));
        assert!(matches!(
            res.rejected[3].reason,
            SplitRejectionReason::TooCloseToBoundary { .. }
        ));
    }

    #[test]
    fn edge_silence_is_skipped_when_interior_valley_exists_and_rejected_otherwise() {
        let cfg = SnapperConfig {
            min_edge_distance_sec: 1.0,
            snap_window_sec: 2.0,
            ..SnapperConfig::default()
        };
        let with_interior = vec![track(1, 20.0, vec![silence(0.0, 1.0), silence(2.0, 3.0)])];
        let res =
            snap_proposals(&with_interior, &[SplitProposal::new(1, 1.2, 1.0)], &cfg).expect("snap");
        assert_eq!(res.splits.len(), 1);
        assert!(approx_eq(res.splits[0].snapped_timestamp_sec, 2.5));

        let edge_only = vec![track(1, 20.0, vec![silence(0.0, 1.0), silence(19.0, 20.0)])];
        let res_edge = snap_proposals(
            &edge_only,
            &[
                SplitProposal::new(1, 0.5, 1.0),
                SplitProposal::new(1, 19.5, 1.0),
            ],
            &cfg,
        )
        .expect("snap");
        assert!(res_edge.splits.is_empty());
        assert_eq!(res_edge.rejected.len(), 2);
        assert!(
            res_edge
                .rejected
                .iter()
                .all(|rej| matches!(rej.reason, SplitRejectionReason::TooCloseToBoundary { .. }))
        );
    }

    #[test]
    fn pause_clamping_and_invalid_pause_durations_are_handled() {
        let cfg = SnapperConfig {
            min_pause_sec: 0.5,
            max_pause_sec: 3.0,
            ..SnapperConfig::default()
        };
        let tracks = vec![track(1, 30.0, vec![silence(5.0, 6.0)])];
        let proposals = vec![
            SplitProposal::new(1, 5.5, 0.1),  // unter min -> 0.5
            SplitProposal::new(1, 18.0, 9.0), // kein Tal + über max -> 3.0
            SplitProposal::new(1, 10.0, 0.0),
            SplitProposal::new(1, 11.0, -1.0),
            SplitProposal::new(1, 12.0, f64::NAN),
            SplitProposal::new(1, 13.0, f64::INFINITY),
        ];

        let res = snap_proposals(&tracks, &proposals, &cfg).expect("snap");
        assert_eq!(res.splits.len(), 2);
        // 0,1 s wird auf 0,5 s begrenzt; das 1,0-s-Tal deckt das bereits ab.
        assert!(approx_eq(res.splits[0].pause_duration_sec, 0.0));
        let clamp_warn = res.splits[0].warning.as_deref().expect("clamp warning");
        assert!(clamp_warn.contains("begrenzt"));
        assert!(approx_eq(res.splits[1].pause_duration_sec, 3.0));
        let combined_warn = res.splits[1].warning.as_deref().expect("combined warning");
        assert!(combined_warn.contains("Kein Stille-Tal"));
        assert!(combined_warn.contains("begrenzt"));
        assert_eq!(res.rejected.len(), 4);
        assert!(res.rejected.iter().all(|rej| matches!(
            rej.reason,
            SplitRejectionReason::InvalidPauseDuration { .. }
        )));

        let between = vec![
            BetweenTrackPause {
                after_track_index: 1,
                duration_sec: 0.1,
                reason: "kurz".to_owned(),
            },
            BetweenTrackPause {
                after_track_index: 2,
                duration_sec: 5.0,
                reason: "lang".to_owned(),
            },
        ];
        let (normalized, warnings) =
            normalize_between_track_pauses(&between, &cfg).expect("normalize");
        assert!(approx_eq(normalized[0].duration_sec, 0.5));
        assert!(approx_eq(normalized[1].duration_sec, 3.0));
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings
                .iter()
                .all(|w| matches!(w, SnapWarning::BetweenTrackPauseClamped { .. }))
        );
    }

    fn build_applied_sample_plan(cfg: &SnapperConfig) -> (MergePlan, SnapResult) {
        let tracks = vec![
            track(1, 30.0, vec![silence(5.0, 6.0)]),
            track(2, 25.0, Vec::new()),
        ];
        let mut plan = MergePlan::new(tracks, AudioMetadata::default(), EncodingProfile::default());
        plan.between_track_pauses.push(BetweenTrackPause {
            after_track_index: 1,
            duration_sec: 8.0,
            reason: "zu lang".to_owned(),
        });
        let proposals = vec![
            SplitProposal::new(1, 5.4, 2.0),
            SplitProposal::new(2, 10.0, 1.5),
        ];
        let res = apply_to_merge_plan(&mut plan, &proposals, cfg).expect("apply");
        (plan, res)
    }

    #[test]
    fn apply_to_merge_plan_clamps_pauses_and_strict_mode_blocks_low_confidence() {
        let cfg = SnapperConfig::default();
        let (plan, res) = build_applied_sample_plan(&cfg);
        assert_eq!(plan.internal_splits.len(), 2);
        assert!(approx_eq(plan.between_track_pauses[0].duration_sec, 1.5));
        assert!(
            res.warnings
                .iter()
                .any(|w| matches!(w, SnapWarning::BetweenTrackPauseClamped { .. }))
        );
        assert!(
            validate_merge_plan_splits(&plan, &cfg, SplitValidationMode::AllowLowConfidence)
                .is_ok()
        );
        let auto_err =
            validate_merge_plan_splits(&plan, &cfg, SplitValidationMode::RejectLowConfidence)
                .expect_err("low confidence must fail in strict mode");
        assert!(matches!(
            auto_err,
            SnapperError::PlanValidationFailed { ref issues }
                if issues.iter().any(|i| matches!(i, PlanValidationIssue::UnverifiedLowConfidence { .. }))
        ));
    }

    #[test]
    fn validate_merge_plan_splits_reports_all_invariant_violations() {
        let cfg = SnapperConfig::default();
        let (mut plan, _) = build_applied_sample_plan(&cfg);
        plan.internal_splits[0].llm_timestamp_sec = 40.0;
        plan.internal_splits[0].snapped_timestamp_sec = 0.05;
        plan.internal_splits[0].pause_duration_sec = 9.0;
        plan.internal_splits[1].confidence = Confidence::High;
        plan.internal_splits.push(InternalSplit {
            track_index: 1,
            llm_timestamp_sec: 0.5,
            snapped_timestamp_sec: 0.5,
            pause_duration_sec: 1.5,
            anchor_before: String::new(),
            anchor_after: String::new(),
            reason: "zu nah".to_owned(),
            confidence: Confidence::High,
            warning: None,
        });
        plan.between_track_pauses[0].duration_sec = 5.5;

        let err = validate_merge_plan_splits(&plan, &cfg, SplitValidationMode::AllowLowConfidence)
            .expect_err("broken plan must fail");
        let SnapperError::PlanValidationFailed { issues } = err else {
            panic!("expected PlanValidationFailed, got {err:?}");
        };
        assert!(
            issues
                .iter()
                .any(|i| matches!(i, PlanValidationIssue::LlmTimestampOutOfBounds { .. }))
        );
        assert!(issues.iter().any(|i| matches!(
            i,
            PlanValidationIssue::SnappedTimestampTooCloseToBoundary { .. }
        )));
        assert!(
            issues
                .iter()
                .any(|i| matches!(i, PlanValidationIssue::SplitPauseOutOfRange { .. }))
        );
        assert!(
            issues
                .iter()
                .any(|i| matches!(i, PlanValidationIssue::BetweenTrackPauseOutOfRange { .. }))
        );
        assert!(
            issues
                .iter()
                .any(|i| matches!(i, PlanValidationIssue::SplitsTooCloseOrOverlapping { .. }))
        );
    }

    #[test]
    fn config_validation_rejects_invalid_snapper_parameters() {
        let invalid_cases = [
            SnapperConfig {
                min_pause_sec: 4.0,
                max_pause_sec: 2.0,
                ..SnapperConfig::default()
            },
            SnapperConfig {
                snap_window_sec: -1.0,
                ..SnapperConfig::default()
            },
            SnapperConfig {
                duration_saturation_sec: 0.0,
                ..SnapperConfig::default()
            },
            SnapperConfig {
                distance_weight: 0.0,
                duration_weight: 0.0,
                ..SnapperConfig::default()
            },
            SnapperConfig {
                min_split_distance_sec: f64::NAN,
                ..SnapperConfig::default()
            },
        ];

        for invalid in invalid_cases {
            assert!(matches!(
                invalid.validate(),
                Err(SnapperError::InvalidConfig { .. })
            ));
        }

        let dup_tracks = vec![track(1, 10.0, Vec::new()), track(1, 12.0, Vec::new())];
        assert!(matches!(
            snap_proposals(&dup_tracks, &[], &SnapperConfig::default()),
            Err(SnapperError::InvalidModel(
                ModelError::DuplicateTrackIndex { index: 1 }
            ))
        ));
    }

    #[test]
    fn pause_values_are_totals_so_only_missing_silence_is_inserted() {
        // Gemessene Stille-Längen aus Issue #34 (#1, #2, #17, #18) und ein Punkt ohne Stille.
        let tracks = vec![track(
            1,
            100.0,
            vec![
                silence(9.28, 10.72),
                silence(29.195, 30.805),
                silence(49.13, 50.87),
                silence(69.54, 70.46),
            ],
        )];
        let proposals = vec![
            SplitProposal::new(1, 10.0, 2.0),
            SplitProposal::new(1, 30.0, 3.0),
            SplitProposal::new(1, 50.0, 0.9),
            SplitProposal::new(1, 70.0, 0.9),
            SplitProposal::new(1, 90.0, 0.9),
        ];

        // Obergrenze bewusst weit: Hier zählt nur die Gesamtpausen-Rechnung, nicht das Begrenzen.
        let cfg = SnapperConfig {
            max_pause_sec: 5.0,
            ..SnapperConfig::default()
        };
        let result = snap_proposals(&tracks, &proposals, &cfg).expect("snap");

        let inserted: Vec<f64> = result.splits.iter().map(|s| s.pause_duration_sec).collect();
        assert_eq!(inserted, vec![0.56, 1.39, 0.0, 0.0, 0.9]);
    }

    #[test]
    fn between_track_pauses_count_trailing_and_leading_silence() {
        let cfg = SnapperConfig::default();
        let tracks = vec![
            track(1, 30.0, vec![silence(29.71, 30.0)]),
            track(2, 25.0, vec![silence(0.0, 0.4)]),
            track(3, 25.0, vec![silence(22.0, 25.0)]),
            track(4, 25.0, Vec::new()),
        ];
        let mut plan = MergePlan::new(tracks, AudioMetadata::default(), EncodingProfile::default());
        for after_track_index in 1..=3 {
            plan.between_track_pauses.push(BetweenTrackPause {
                after_track_index,
                duration_sec: 1.5,
                reason: String::new(),
            });
        }

        apply_to_merge_plan(&mut plan, &[], &cfg).expect("apply");

        let inserted: Vec<f64> = plan
            .between_track_pauses
            .iter()
            .map(|p| p.duration_sec)
            .collect();
        assert_eq!(inserted, vec![0.81, 1.5, 0.0]);
        validate_merge_plan_splits(&plan, &cfg, SplitValidationMode::RejectLowConfidence)
            .expect("0.0 s (Originalpause behalten) ist zulässig");
    }
}

//! Headless-testbare Review- und Editier-Domänenlogik für den GUI-Review-Editor (Issue #14).
//!
//! Sämtliche Typen und Methoden in diesem Modul arbeiten ohne GTK-Initialisierung.
//! Jede Bearbeitung übernimmt Änderungen sofort in den [`MergePlan`], hält stabile
//! Zeilen-IDs für GTK-Widgets und führt eine sofortige Re-Validierung samt
//! aktualisierter `ffmpeg`-Befehlsvorschau durch.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use merge_tracks_core::{
    AnalysisOutcome, BetweenTrackPause, Confidence, Config, ConfigOverrides,
    DEFAULT_HIGH_CONFIDENCE_MIN_SILENCE_SEC, ExportOptions, FfmpegCommandSpec, InternalSplit,
    MergePlan, PipelineWarning, SnapperConfig, SplitValidationMode, TrackInfo, UserConfigSource,
    find_best_silence_match, load_pipeline_config, prepare_plan_export, sanitize_mp3_filename,
    validate_merge_plan_splits,
};

const MIN_RESTORE_PAUSE_SEC: f64 = 0.5;
const EPSILON_SEC: f64 = 1e-6;

/// Eindeutiger Schlüssel für eine Audio-Vorschau im Review-Editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreviewKey {
    /// Externe Pause nach dem Track mit diesem `after_track_index`.
    BetweenTrack(u32),
    /// Interner Schnittpunkt mit dieser stabilen Review-Zeilen-ID.
    InternalSplit(u64),
}

/// Sichtbarer Status der Audio-Vorschau-Leiste.
#[derive(Debug, Clone, PartialEq)]
pub enum PreviewUiState {
    /// Keine Vorschau aktiv.
    Idle,
    /// `ffmpeg` rendert gerade die temporäre WAV-Datei.
    Rendering {
        /// Ziel-Schlüssel.
        key: PreviewKey,
        /// Kurze Beschreibung für die Vorschau-Leiste.
        label: String,
    },
    /// Die Vorschau wird aktuell wiedergegeben.
    Playing {
        /// Ziel-Schlüssel.
        key: PreviewKey,
        /// Kurze Beschreibung für die Vorschau-Leiste.
        label: String,
        /// Gesamtdauer des Clips in Sekunden.
        duration_sec: f64,
    },
    /// Die Vorschau liegt bereit (z. B. nach Wiedergabeende oder Pause).
    Ready {
        /// Ziel-Schlüssel.
        key: PreviewKey,
        /// Kurze Beschreibung für die Vorschau-Leiste.
        label: String,
        /// Gesamtdauer des Clips in Sekunden.
        duration_sec: f64,
    },
}

impl PreviewUiState {
    /// Liefert den zugehörigen [`PreviewKey`], sofern eine Vorschau geladen/aktiv ist.
    #[must_use]
    pub const fn key(&self) -> Option<PreviewKey> {
        match self {
            Self::Idle => None,
            Self::Rendering { key, .. } | Self::Playing { key, .. } | Self::Ready { key, .. } => {
                Some(*key)
            }
        }
    }

    /// Prüft, ob genau dieser Schlüssel gerade gerendert oder abgespielt wird.
    #[must_use]
    pub fn is_active_for(&self, target: PreviewKey) -> bool {
        matches!(
            self,
            Self::Rendering { key, .. } | Self::Playing { key, .. } if *key == target
        )
    }
}

/// Editierbare ID3v2.3-Metadatenfelder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataField {
    /// ID3-Tag `title`.
    Title,
    /// ID3-Tag `album`.
    Album,
    /// ID3-Tag `artist`.
    Artist,
    /// ID3-Tag `album_artist`.
    AlbumArtist,
    /// ID3-Tag `description`.
    Description,
    /// ID3-Tag `track` (1-basierte Ganzzahl oder leer).
    TrackNumber,
}

/// Entwurf zum Anlegen eines neuen internen Schnittpunkts.
#[derive(Debug, Clone, PartialEq)]
pub struct NewSplitDraft {
    /// Index des Ziel-Tracks.
    pub track_index: u32,
    /// Gewünschter Zeitstempel in Sekunden.
    pub timestamp_sec: f64,
    /// Zusätzliche Pausendauer in Sekunden.
    pub pause_duration_sec: f64,
    /// Optionale Begründung.
    pub reason: String,
    /// Ob der Zeitstempel automatisch auf das nächste Stille-Tal eingerastet werden soll.
    pub snap_to_silence: bool,
}

/// Aufbereitete Daten einer externen Pausen-Zeile für die GUI.
#[derive(Debug, Clone, PartialEq)]
pub struct BetweenPauseRowView {
    /// Track-Index vor der Grenze.
    pub after_track_index: u32,
    /// Track-Index nach der Grenze.
    pub next_track_index: u32,
    /// `true`, wenn eine zusätzliche Pause (> 0 s) eingefügt wird.
    pub enabled: bool,
    /// Zusätzlich eingefügte Pausendauer in Sekunden.
    pub added_sec: f64,
    /// Bereits vorhandene Stille an der Track-Grenze in Sekunden.
    pub original_silence_sec: f64,
    /// Resultierende Gesamtpause (`added_sec + original_silence_sec`).
    pub total_pause_sec: f64,
    /// Begründung der Pause.
    pub reason: String,
}

/// Aufbereitete Daten einer internen Split-Zeile für die GUI.
#[derive(Debug, Clone, PartialEq)]
pub struct InternalSplitRowView {
    /// Stabile Review-ID der Zeile.
    pub id: u64,
    /// Index des betroffenen Tracks.
    pub track_index: u32,
    /// Gesamtdauer des Tracks in Sekunden.
    pub track_duration_sec: f64,
    /// Ursprünglicher LLM-Zeitstempel in Sekunden.
    pub llm_timestamp_sec: f64,
    /// Aktueller Schnittzeitstempel in Sekunden.
    pub snapped_timestamp_sec: f64,
    /// `true`, wenn eine zusätzliche Pause (> 0 s) eingefügt wird.
    pub enabled: bool,
    /// Zusätzlich eingefügte Pausendauer in Sekunden.
    pub added_sec: f64,
    /// Bereits vorhandene Stille am Schnittpunkt in Sekunden.
    pub original_silence_sec: f64,
    /// Resultierende Gesamtpause (`added_sec + original_silence_sec`).
    pub total_pause_sec: f64,
    /// Textanker vor der Pause.
    pub anchor_before: String,
    /// Textanker nach der Pause.
    pub anchor_after: String,
    /// Begründung der Pause.
    pub reason: String,
    /// Verlässlichkeitsstufe.
    pub confidence: Confidence,
    /// Optionale Warnung für diese Zeile.
    pub warning: Option<String>,
}

/// Zusammenfassung für den Export-Bestätigungsdialog.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportDialogInfo {
    /// Berechneter Zielpfad der Ausgabedatei.
    pub output_path: PathBuf,
    /// Erwartete Gesamtdauer in Sekunden.
    pub expected_duration_sec: f64,
    /// Anzahl der Tracks.
    pub track_count: usize,
    /// Anzahl aktiver interner Splits (Pause > 0 s).
    pub active_split_count: usize,
    /// Ob bestehende Zieldateien überschrieben werden dürfen.
    pub overwrite: bool,
    /// `true`, wenn am Zielpfad bereits eine Datei existiert.
    pub target_exists: bool,
    /// Details zu allen Splits mit `Confidence::Low`.
    pub low_confidence_details: Vec<String>,
}

/// Vollständiger editierbarer Zustand des GUI-Review-Editors.
#[derive(Debug, Clone)]
pub struct ReviewState {
    /// Aktueller `MergePlan`.
    pub plan: MergePlan,
    /// Effektive Konfiguration (für `pause_policy` und Split-Validierung).
    pub config: Config,
    /// Zielverzeichnis für die Ausgabedatei.
    pub default_output_dir: PathBuf,
    /// Ob bestehende Zieldateien überschrieben werden dürfen.
    pub overwrite: bool,
    /// Beschreibung der Herkunft (Analyse oder geladene Plan-Datei).
    pub source_label: String,
    /// Optionale Transcript-Bezeichnung.
    pub transcript_label: Option<String>,
    /// Pipeline-Warnungen aus der Analyse.
    pub analysis_warnings: Vec<PipelineWarning>,
    /// Optionale LLM-Hinweise.
    pub llm_notes: Vec<String>,
    /// Rohtext im Tracknummern-Eingabefeld.
    pub track_number_input: String,
    /// Rohtext im Dateinamen-Eingabefeld.
    pub output_filename_input: String,
    /// Hinweis, falls `output_filename_input` bei der Sanitization angepasst wird.
    pub sanitized_filename_notice: Option<String>,
    /// Aufgelöster Ausgabepfad.
    pub resolved_output_path: Option<PathBuf>,
    /// Aktuelle `ffmpeg`-Befehlsspezifikation (nur wenn Plan gültig ist).
    pub command_spec: Option<FfmpegCommandSpec>,
    /// Aktuelle Validierungsfehler, die den Export blockieren.
    pub validation_errors: Vec<String>,
    /// Formatierte Liste unsicherer Splits (`Confidence::Low`).
    pub low_confidence_details: Vec<String>,
    split_ids: Vec<u64>,
    next_split_id: u64,
    remembered_between_pauses: HashMap<u32, f64>,
    remembered_split_pauses: HashMap<u64, f64>,
}

impl ReviewState {
    /// Erzeugt einen [`ReviewState`] aus einem abgeschlossenen [`AnalysisOutcome`].
    #[must_use]
    pub fn from_analysis(
        mut outcome: AnalysisOutcome,
        fallback_output_dir: PathBuf,
        overwrite: bool,
    ) -> Self {
        let default_output_dir = outcome
            .output_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map_or(fallback_output_dir, Path::to_path_buf);
        if let Some(name) = outcome.output_path.file_name().and_then(|n| n.to_str()) {
            outcome.plan.metadata.output_filename = name.to_owned();
        }
        let source_label = "Aktuelle Analyse".to_owned();
        let mut state = Self::init_common(
            outcome.plan,
            outcome.config,
            default_output_dir,
            overwrite,
            source_label,
        );
        state.transcript_label = outcome.transcript_source_label;
        state.analysis_warnings = outcome.warnings;
        state.llm_notes = outcome.llm_notes;
        state.revalidate();
        state
    }

    /// Erzeugt einen [`ReviewState`] aus einer geladenen `MergePlan`-Datei.
    #[must_use]
    pub fn from_loaded_plan(
        plan: MergePlan,
        plan_path: &Path,
        user_config: &UserConfigSource,
        overwrite: bool,
    ) -> Self {
        let default_output_dir = derive_loaded_plan_dir(&plan, plan_path);
        let config = load_pipeline_config(
            Some(&default_output_dir),
            user_config,
            ConfigOverrides::default(),
        )
        .unwrap_or_default();
        let source_label = format!("Geladener Plan: {}", plan_path.display());
        let mut state =
            Self::init_common(plan, config, default_output_dir, overwrite, source_label);
        state.revalidate();
        state
    }

    fn init_common(
        mut plan: MergePlan,
        config: Config,
        default_output_dir: PathBuf,
        overwrite: bool,
        source_label: String,
    ) -> Self {
        plan.between_track_pauses
            .sort_by_key(|pause| pause.after_track_index);
        plan.internal_splits.sort_by(|a, b| {
            a.track_index
                .cmp(&b.track_index)
                .then_with(|| a.snapped_timestamp_sec.total_cmp(&b.snapped_timestamp_sec))
        });

        let mut remembered_between_pauses = HashMap::new();
        for pause in &plan.between_track_pauses {
            if pause.duration_sec > 0.0 {
                remembered_between_pauses.insert(pause.after_track_index, pause.duration_sec);
            }
        }
        let mut split_ids = Vec::with_capacity(plan.internal_splits.len());
        let mut remembered_split_pauses = HashMap::new();
        let mut next_split_id = 1u64;
        for split in &plan.internal_splits {
            let id = next_split_id;
            next_split_id = next_split_id.saturating_add(1);
            split_ids.push(id);
            if split.pause_duration_sec > 0.0 {
                remembered_split_pauses.insert(id, split.pause_duration_sec);
            }
        }

        let track_number_input = plan
            .metadata
            .track_number
            .map_or_else(String::new, |num| num.to_string());
        let output_filename_input = plan.metadata.output_filename.clone();

        Self {
            plan,
            config,
            default_output_dir,
            overwrite,
            source_label,
            transcript_label: None,
            analysis_warnings: Vec::new(),
            llm_notes: Vec::new(),
            track_number_input,
            output_filename_input,
            sanitized_filename_notice: None,
            resolved_output_path: None,
            command_spec: None,
            validation_errors: Vec::new(),
            low_confidence_details: Vec::new(),
            split_ids,
            next_split_id,
            remembered_between_pauses,
            remembered_split_pauses,
        }
    }

    /// Schaltet eine Pause zwischen Tracks ein oder aus und merkt sich die letzte positive Dauer.
    pub fn set_between_pause_enabled(&mut self, after_track_index: u32, enabled: bool) {
        if !enabled {
            self.disable_between_pause(after_track_index);
        } else {
            self.enable_between_pause(after_track_index);
        }
        self.revalidate();
    }

    fn disable_between_pause(&mut self, after_track_index: u32) {
        if let Some(entry) = self
            .plan
            .between_track_pauses
            .iter_mut()
            .find(|p| p.after_track_index == after_track_index)
        {
            if entry.duration_sec > 0.0 {
                self.remembered_between_pauses
                    .insert(after_track_index, entry.duration_sec);
            }
            entry.duration_sec = 0.0;
        }
    }

    fn enable_between_pause(&mut self, after_track_index: u32) {
        let restore = self
            .remembered_between_pauses
            .get(&after_track_index)
            .copied()
            .unwrap_or_else(|| self.default_between_pause_sec(after_track_index));
        let duration_sec = round_centiseconds(restore.max(0.0));
        self.upsert_between_pause_duration(after_track_index, duration_sec);
    }

    fn default_between_pause_sec(&self, after_track_index: u32) -> f64 {
        let original = self.plan.existing_silence_after_track(after_track_index);
        let policy = &self.config.pause_policy;
        let suggested = (policy.between_tracks_sec - original).max(MIN_RESTORE_PAUSE_SEC);
        suggested.min(policy.max_pause_sec)
    }

    /// Setzt die zusätzliche Dauer einer Pause zwischen Tracks.
    pub fn set_between_pause_duration(&mut self, after_track_index: u32, duration_sec: f64) {
        let value = round_centiseconds(duration_sec.max(0.0));
        if value > 0.0 {
            self.remembered_between_pauses
                .insert(after_track_index, value);
        }
        self.upsert_between_pause_duration(after_track_index, value);
        self.revalidate();
    }

    fn upsert_between_pause_duration(&mut self, after_track_index: u32, duration_sec: f64) {
        if let Some(entry) = self
            .plan
            .between_track_pauses
            .iter_mut()
            .find(|p| p.after_track_index == after_track_index)
        {
            entry.duration_sec = duration_sec;
            return;
        }
        self.plan.between_track_pauses.push(BetweenTrackPause {
            after_track_index,
            duration_sec,
            reason: "Übergang zwischen Tracks".to_owned(),
        });
        self.plan
            .between_track_pauses
            .sort_by_key(|p| p.after_track_index);
    }

    /// Aktualisiert die Begründung einer Pause zwischen Tracks.
    pub fn set_between_pause_reason(&mut self, after_track_index: u32, reason: String) {
        if let Some(entry) = self
            .plan
            .between_track_pauses
            .iter_mut()
            .find(|p| p.after_track_index == after_track_index)
        {
            entry.reason = reason;
        } else {
            self.plan.between_track_pauses.push(BetweenTrackPause {
                after_track_index,
                duration_sec: 0.0,
                reason,
            });
            self.plan
                .between_track_pauses
                .sort_by_key(|p| p.after_track_index);
        }
        self.revalidate();
    }

    /// Schaltet einen internen Split ein oder aus (Dauer `0.0` = unverändert).
    pub fn set_split_enabled(&mut self, split_id: u64, enabled: bool) {
        let Some(pos) = self.split_position(split_id) else {
            return;
        };
        if !enabled {
            let current = self.plan.internal_splits[pos].pause_duration_sec;
            if current > 0.0 {
                self.remembered_split_pauses.insert(split_id, current);
            }
            self.plan.internal_splits[pos].pause_duration_sec = 0.0;
        } else {
            let restore = self
                .remembered_split_pauses
                .get(&split_id)
                .copied()
                .unwrap_or_else(|| self.default_split_pause_sec());
            self.plan.internal_splits[pos].pause_duration_sec =
                round_centiseconds(restore.max(0.0));
        }
        self.revalidate();
    }

    fn default_split_pause_sec(&self) -> f64 {
        let policy = &self.config.pause_policy;
        // Kein `clamp`: Das panikt, sobald `max_pause_sec` unter der Untergrenze liegt.
        policy
            .between_sections_sec
            .max(MIN_RESTORE_PAUSE_SEC)
            .min(policy.max_pause_sec)
    }

    /// Setzt die zusätzliche Pausendauer eines internen Splits.
    pub fn set_split_pause_duration(&mut self, split_id: u64, duration_sec: f64) {
        let Some(pos) = self.split_position(split_id) else {
            return;
        };
        let value = round_centiseconds(duration_sec.max(0.0));
        if value > 0.0 {
            self.remembered_split_pauses.insert(split_id, value);
        }
        self.plan.internal_splits[pos].pause_duration_sec = value;
        self.revalidate();
    }

    /// Setzt den Schnittzeitstempel eines internen Splits und re-klassifiziert bei Bedarf.
    pub fn set_split_timestamp(&mut self, split_id: u64, timestamp_sec: f64) {
        let Some(pos) = self.split_position(split_id) else {
            return;
        };
        let rounded = round_centiseconds(timestamp_sec.max(0.0));
        let track_index = self.plan.internal_splits[pos].track_index;
        let confidence = self.classify_manual_timestamp(track_index, rounded);
        let split = &mut self.plan.internal_splits[pos];
        if (split.snapped_timestamp_sec - rounded).abs() > EPSILON_SEC {
            split.snapped_timestamp_sec = rounded;
            split.confidence = confidence;
            split.warning = None;
        }
        self.sort_splits_preserving_ids();
        self.revalidate();
    }

    /// Verschiebt einen Split-Zeitstempel um `delta_sec`, begrenzt auf den erlaubten Track-Bereich.
    pub fn nudge_split_timestamp(&mut self, split_id: u64, delta_sec: f64) {
        let Some(pos) = self.split_position(split_id) else {
            return;
        };
        let split = &self.plan.internal_splits[pos];
        let Some(track) = self.find_track(split.track_index) else {
            return;
        };
        let edge = self.config.silence.min_edge_distance_sec;
        let lower = edge.min(track.duration_sec * 0.5);
        let upper = (track.duration_sec - edge).max(lower);
        let next = (split.snapped_timestamp_sec + delta_sec).clamp(lower, upper);
        self.set_split_timestamp(split_id, next);
    }

    /// Rastet einen internen Split auf das beste Stille-Tal im Snap-Fenster ein.
    pub fn snap_split_to_silence(&mut self, split_id: u64) -> Result<f64, String> {
        let Some(pos) = self.split_position(split_id) else {
            return Err("Schnittpunkt wurde nicht gefunden.".to_owned());
        };
        let track_index = self.plan.internal_splits[pos].track_index;
        let current_ts = self.plan.internal_splits[pos].snapped_timestamp_sec;
        let Some(track) = self.find_track(track_index) else {
            return Err(format!("Track {track_index} ist nicht vorhanden."));
        };
        let snapper_cfg = SnapperConfig::from_config(&self.config);
        let matched = find_best_silence_match(
            current_ts,
            track.duration_sec,
            &track.silence_intervals,
            &snapper_cfg,
        )
        .map_err(|err| err.to_string())?;
        let Some(found) = matched else {
            return Err("Kein Stille-Tal im konfigurierten Snap-Fenster gefunden.".to_owned());
        };
        let split = &mut self.plan.internal_splits[pos];
        split.snapped_timestamp_sec = round_centiseconds(found.snapped_timestamp_sec);
        split.confidence = found.confidence;
        split.warning = None;
        let snapped = split.snapped_timestamp_sec;
        self.sort_splits_preserving_ids();
        self.revalidate();
        Ok(snapped)
    }

    /// Aktualisiert die Begründung eines internen Splits.
    pub fn set_split_reason(&mut self, split_id: u64, reason: String) {
        let Some(pos) = self.split_position(split_id) else {
            return;
        };
        self.plan.internal_splits[pos].reason = reason;
        self.revalidate();
    }

    /// Fügt einen neuen internen Schnittpunkt hinzu (optional eingerastet auf Stille).
    pub fn add_internal_split(&mut self, draft: &NewSplitDraft) -> Result<u64, String> {
        let Some(track) = self.find_track(draft.track_index) else {
            return Err(format!("Track {} ist nicht vorhanden.", draft.track_index));
        };
        if !draft.timestamp_sec.is_finite()
            || draft.timestamp_sec <= 0.0
            || draft.timestamp_sec >= track.duration_sec
        {
            return Err(format!(
                "Zeitstempel muss strikt zwischen 0 und {:.2} s liegen.",
                track.duration_sec
            ));
        }
        let (ts, confidence) = self.resolve_new_split_position(track, draft);
        let pause_sec = round_centiseconds(draft.pause_duration_sec.max(0.0));
        let reason = if draft.reason.trim().is_empty() {
            "Manuell hinzugefügt".to_owned()
        } else {
            draft.reason.trim().to_owned()
        };
        let id = self.alloc_split_id();
        self.plan.internal_splits.push(InternalSplit {
            track_index: draft.track_index,
            llm_timestamp_sec: round_centiseconds(draft.timestamp_sec),
            snapped_timestamp_sec: round_centiseconds(ts),
            pause_duration_sec: pause_sec,
            anchor_before: String::new(),
            anchor_after: String::new(),
            reason,
            confidence,
            warning: None,
        });
        if pause_sec > 0.0 {
            self.remembered_split_pauses.insert(id, pause_sec);
        }
        self.split_ids.push(id);
        self.sort_splits_preserving_ids();
        self.revalidate();
        Ok(id)
    }

    fn resolve_new_split_position(
        &self,
        track: &TrackInfo,
        draft: &NewSplitDraft,
    ) -> (f64, Confidence) {
        if draft.snap_to_silence {
            let snapper_cfg = SnapperConfig::from_config(&self.config);
            if let Ok(Some(found)) = find_best_silence_match(
                draft.timestamp_sec,
                track.duration_sec,
                &track.silence_intervals,
                &snapper_cfg,
            ) {
                return (found.snapped_timestamp_sec, found.confidence);
            }
        }
        (
            draft.timestamp_sec,
            self.classify_manual_timestamp(draft.track_index, draft.timestamp_sec),
        )
    }

    /// Löscht einen internen Schnittpunkt anhand seiner stabilen Review-ID.
    pub fn delete_internal_split(&mut self, split_id: u64) {
        let Some(pos) = self.split_position(split_id) else {
            return;
        };
        self.plan.internal_splits.remove(pos);
        self.split_ids.remove(pos);
        self.remembered_split_pauses.remove(&split_id);
        self.revalidate();
    }

    /// Aktualisiert ein einzelnes ID3v2.3-Metadatenfeld und re-validiert sofort.
    pub fn set_metadata_field(&mut self, field: MetadataField, value: String) {
        let metadata = &mut self.plan.metadata;
        match field {
            MetadataField::Title => metadata.title = value,
            MetadataField::Album => metadata.album = value,
            MetadataField::Artist => metadata.artist = value,
            MetadataField::AlbumArtist => metadata.album_artist = value,
            MetadataField::Description => metadata.description = value,
            MetadataField::TrackNumber => {
                self.track_number_input = value;
                if let Ok(parsed) = parse_track_number_input(&self.track_number_input) {
                    metadata.track_number = parsed;
                }
            }
        }
        self.revalidate();
    }

    /// Aktualisiert den gewünschten Zieldateinamen (inkl. Live-Sanitization-Prüfung).
    pub fn set_output_filename(&mut self, raw: String) {
        self.output_filename_input = raw.clone();
        self.plan.metadata.output_filename = raw;
        self.revalidate();
    }

    /// Setzt oder entfernt das eingebettete Cover-Bild.
    pub fn set_cover_path(&mut self, cover: Option<PathBuf>) {
        self.plan.encoding.cover_path = cover;
        self.revalidate();
    }

    /// Übernimmt einen explizit gewählten Ausgabepfad (Datei oder Ordner) konsistent.
    pub fn set_output_path_override(&mut self, path: PathBuf) {
        if path.is_dir() {
            self.default_output_dir = path;
        } else {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                self.default_output_dir = parent.to_path_buf();
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                self.output_filename_input = name.to_owned();
                self.plan.metadata.output_filename = name.to_owned();
            }
        }
        self.revalidate();
    }

    /// Aktiviert oder deaktiviert das Überschreiben bestehender Zieldateien.
    pub fn set_overwrite(&mut self, overwrite: bool) {
        self.overwrite = overwrite;
        self.revalidate();
    }

    /// Liefert alle Zeilen für die Grenzen zwischen aufeinanderfolgenden Tracks.
    #[must_use]
    pub fn between_pause_rows(&self) -> Vec<BetweenPauseRowView> {
        self.plan
            .tracks
            .windows(2)
            .map(|pair| {
                let current = &pair[0];
                let next = &pair[1];
                let entry = self
                    .plan
                    .between_track_pauses
                    .iter()
                    .find(|p| p.after_track_index == current.index);
                let added_sec = entry.map_or(0.0, |p| p.duration_sec);
                let original_silence_sec = self.plan.existing_silence_after_track(current.index);
                BetweenPauseRowView {
                    after_track_index: current.index,
                    next_track_index: next.index,
                    enabled: added_sec > 0.0,
                    added_sec,
                    original_silence_sec,
                    total_pause_sec: added_sec + original_silence_sec,
                    reason: entry.map_or_else(String::new, |p| p.reason.clone()),
                }
            })
            .collect()
    }

    /// Liefert alle aufbereiteten Zeilen für interne Schnitt- und Pausenpunkte.
    #[must_use]
    pub fn internal_split_rows(&self) -> Vec<InternalSplitRowView> {
        self.plan
            .internal_splits
            .iter()
            .zip(self.split_ids.iter().copied())
            .map(|(split, id)| {
                let track_duration_sec = self
                    .find_track(split.track_index)
                    .map_or(0.0, |t| t.duration_sec);
                let original_silence_sec = self.plan.existing_silence_at_split(split);
                InternalSplitRowView {
                    id,
                    track_index: split.track_index,
                    track_duration_sec,
                    llm_timestamp_sec: split.llm_timestamp_sec,
                    snapped_timestamp_sec: split.snapped_timestamp_sec,
                    enabled: split.pause_duration_sec > 0.0,
                    added_sec: split.pause_duration_sec,
                    original_silence_sec,
                    total_pause_sec: split.pause_duration_sec + original_silence_sec,
                    anchor_before: split.anchor_before.clone(),
                    anchor_after: split.anchor_after.clone(),
                    reason: split.reason.clone(),
                    confidence: split.confidence,
                    warning: split.warning.clone(),
                }
            })
            .collect()
    }

    /// Liefert die geordneten Track-Indizes für die Neu-Hinzufügen-Auswahl.
    #[must_use]
    pub fn track_indices(&self) -> Vec<u32> {
        self.plan.tracks.iter().map(|t| t.index).collect()
    }

    /// Liefert die maximale erlaubte zusätzliche Pause gemäß Konfiguration.
    #[must_use]
    pub fn max_pause_sec(&self) -> f64 {
        self.config.pause_policy.max_pause_sec.max(0.5)
    }

    /// Prüft, ob der aktuelle Plan fehlerfrei exportiert werden kann.
    #[must_use]
    pub fn can_export(&self) -> bool {
        self.validation_errors.is_empty()
            && self.resolved_output_path.is_some()
            && self.command_spec.is_some()
    }

    /// Liefert die Überschrift für die Review-Kopfzeile.
    #[must_use]
    pub fn headline(&self) -> String {
        let name = self
            .resolved_output_path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or(&self.output_filename_input);
        format!("{name} ({:.2} s erwartet)", self.plan.total_duration_sec())
    }

    /// Liefert die kompakte Kennzahlenzeile.
    #[must_use]
    pub fn stats_line(&self) -> String {
        let cover_text = self
            .plan
            .encoding
            .cover_path
            .as_deref()
            .map_or("ohne Cover", |_| "mit Cover");
        let active_between = self
            .plan
            .between_track_pauses
            .iter()
            .filter(|p| p.duration_sec > 0.0)
            .count();
        let active_splits = self
            .plan
            .internal_splits
            .iter()
            .filter(|s| s.pause_duration_sec > 0.0)
            .count();
        format!(
            "{} Track(s) • {active_between} aktive Track-Pause(n) • {active_splits}/{} aktive interne Split(s) • {cover_text}",
            self.plan.tracks.len(),
            self.plan.internal_splits.len()
        )
    }

    /// Anzahl der für den Tab-Badge relevanten Hinweise (`Low`-Splits + Fehler).
    #[must_use]
    pub fn attention_count(&self) -> usize {
        self.low_confidence_details.len() + self.validation_errors.len()
    }

    /// Liefert die Daten für den Export-Bestätigungsdialog.
    #[must_use]
    pub fn export_dialog_info(&self) -> Option<ExportDialogInfo> {
        let output_path = self.resolved_output_path.clone()?;
        let active_split_count = self
            .plan
            .internal_splits
            .iter()
            .filter(|s| s.pause_duration_sec > 0.0)
            .count();
        Some(ExportDialogInfo {
            target_exists: output_path.exists(),
            output_path,
            expected_duration_sec: self.plan.total_duration_sec(),
            track_count: self.plan.tracks.len(),
            active_split_count,
            overwrite: self.overwrite,
            low_confidence_details: self.low_confidence_details.clone(),
        })
    }

    /// Liefert den Vorschlag für den Dateinamen beim Speichern des `MergePlan`.
    #[must_use]
    pub fn suggested_plan_filename(&self) -> String {
        let stem = self
            .resolved_output_path
            .as_deref()
            .and_then(Path::file_stem)
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("merge-plan");
        format!("{stem}.plan.json")
    }

    /// Formatiert die aktuelle `ffmpeg`-Vorschau oder einen Hinweis bei Validierungsfehlern.
    #[must_use]
    pub fn format_ffmpeg_preview(&self) -> String {
        match &self.command_spec {
            Some(spec) => spec.format_multiline_preview(),
            None => "FFmpeg-Befehl erst verfügbar, sobald alle Validierungsfehler behoben sind."
                .to_owned(),
        }
    }

    /// Baut das Vorschau-Ziel (`±3 s`) für eine Zeile im Review-Editor.
    pub fn build_preview_target(
        &self,
        key: PreviewKey,
    ) -> Result<(merge_tracks_core::PreviewTarget, String), String> {
        match key {
            PreviewKey::BetweenTrack(after_idx) => self.build_between_preview_target(after_idx),
            PreviewKey::InternalSplit(split_id) => self.build_split_preview_target(split_id),
        }
    }

    fn build_between_preview_target(
        &self,
        after_track_index: u32,
    ) -> Result<(merge_tracks_core::PreviewTarget, String), String> {
        let pos = self
            .plan
            .tracks
            .iter()
            .position(|t| t.index == after_track_index)
            .ok_or_else(|| format!("Track {after_track_index} ist nicht vorhanden."))?;
        let next =
            self.plan.tracks.get(pos + 1).ok_or_else(|| {
                format!("Nach Track {after_track_index} folgt kein weiterer Track.")
            })?;
        let pause_duration_sec = self
            .plan
            .between_track_pauses
            .iter()
            .find(|p| p.after_track_index == after_track_index)
            .map_or(0.0, |p| p.duration_sec);
        let original = self.plan.existing_silence_after_track(after_track_index);
        let label = format!(
            "Track {after_track_index} → Track {} (+{pause_duration_sec:.2} s, Original {original:.2} s)",
            next.index
        );
        Ok((
            merge_tracks_core::PreviewTarget::BetweenTracks {
                after_track_index,
                pause_duration_sec,
            },
            label,
        ))
    }

    fn build_split_preview_target(
        &self,
        split_id: u64,
    ) -> Result<(merge_tracks_core::PreviewTarget, String), String> {
        let pos = self
            .split_position(split_id)
            .ok_or_else(|| "Schnittpunkt wurde nicht gefunden.".to_owned())?;
        let split = &self.plan.internal_splits[pos];
        let original = self.plan.existing_silence_at_split(split);
        let label = format!(
            "Track {} @ {:.2} s (+{:.2} s, Original {original:.2} s)",
            split.track_index, split.snapped_timestamp_sec, split.pause_duration_sec
        );
        Ok((
            merge_tracks_core::PreviewTarget::InternalSplit {
                track_index: split.track_index,
                timestamp_sec: split.snapped_timestamp_sec,
                pause_duration_sec: split.pause_duration_sec,
            },
            label,
        ))
    }

    /// Liefert einen bereinigten, validierten [`MergePlan`] für Export oder Speichern.
    pub fn sanitized_plan_for_io(&self) -> Result<MergePlan, String> {
        if !self.validation_errors.is_empty() {
            return Err(self.validation_errors.join("\n"));
        }
        let mut clone = self.plan.clone();
        clone.metadata.output_filename =
            sanitize_mp3_filename(&self.output_filename_input).map_err(|err| err.to_string())?;
        clone.metadata.track_number = parse_track_number_input(&self.track_number_input)?;
        clone.validate().map_err(|err| err.to_string())?;
        Ok(clone)
    }

    /// Validiert den aktuellen Zustand vollständig neu und aktualisiert `ffmpeg`-Befehl & Warnungen.
    pub fn revalidate(&mut self) {
        self.validation_errors.clear();
        self.sanitized_filename_notice = None;
        self.command_spec = None;
        self.resolved_output_path = None;
        self.low_confidence_details = collect_low_confidence_details(&self.plan);

        let mut candidate = self.plan.clone();
        self.validate_track_number(&mut candidate);
        let sanitized_name = self.validate_filename(&mut candidate);
        self.validate_plan_and_splits(&candidate);
        self.validate_input_files(&candidate);

        if let Some(name) = sanitized_name {
            self.resolved_output_path = Some(self.default_output_dir.join(&name));
        }
        if self.validation_errors.is_empty() && !candidate.tracks.is_empty() {
            let options = ExportOptions::default().with_overwrite(self.overwrite);
            match prepare_plan_export(&candidate, &self.default_output_dir, None, &options) {
                Ok((output_path, spec)) => {
                    self.resolved_output_path = Some(output_path);
                    self.command_spec = Some(spec);
                }
                Err(err) => self.validation_errors.push(err.to_string()),
            }
        }
    }

    fn validate_track_number(&mut self, candidate: &mut MergePlan) {
        match parse_track_number_input(&self.track_number_input) {
            Ok(parsed) => candidate.metadata.track_number = parsed,
            Err(err) => self.validation_errors.push(err),
        }
    }

    fn validate_filename(&mut self, candidate: &mut MergePlan) -> Option<String> {
        match sanitize_mp3_filename(&self.output_filename_input) {
            Ok(clean) => {
                if clean != self.output_filename_input {
                    self.sanitized_filename_notice =
                        Some(format!("Wird beim Export bereinigt zu: {clean}"));
                }
                candidate.metadata.output_filename = clean.clone();
                Some(clean)
            }
            Err(err) => {
                self.validation_errors
                    .push(format!("Ungültiger Zieldateiname: {err}"));
                None
            }
        }
    }

    fn validate_plan_and_splits(&mut self, candidate: &MergePlan) {
        if let Err(err) = candidate.validate() {
            self.validation_errors.push(err.to_string());
            return;
        }
        let snapper_cfg = SnapperConfig::from_config(&self.config);
        if let Err(err) = validate_merge_plan_splits(
            candidate,
            &snapper_cfg,
            SplitValidationMode::AllowLowConfidence,
        ) {
            self.validation_errors.push(err.to_string());
        }
    }

    fn validate_input_files(&mut self, candidate: &MergePlan) {
        for track in &candidate.tracks {
            if !track.path.is_file() {
                self.validation_errors.push(format!(
                    "Eingabedatei für Track {} wurde nicht gefunden: '{}'",
                    track.index,
                    track.path.display()
                ));
            }
        }
        if let Some(cover) = &candidate.encoding.cover_path
            && !cover.is_file()
        {
            self.validation_errors.push(format!(
                "Cover-Datei wurde nicht gefunden: '{}'",
                cover.display()
            ));
        }
    }

    fn split_position(&self, split_id: u64) -> Option<usize> {
        self.split_ids.iter().position(|id| *id == split_id)
    }

    fn alloc_split_id(&mut self) -> u64 {
        let id = self.next_split_id;
        self.next_split_id = self.next_split_id.saturating_add(1);
        id
    }

    fn find_track(&self, track_index: u32) -> Option<&TrackInfo> {
        self.plan.tracks.iter().find(|t| t.index == track_index)
    }

    fn classify_manual_timestamp(&self, track_index: u32, timestamp_sec: f64) -> Confidence {
        let Some(track) = self.find_track(track_index) else {
            return Confidence::Medium;
        };
        let silence = track.silence_at(timestamp_sec);
        if silence >= DEFAULT_HIGH_CONFIDENCE_MIN_SILENCE_SEC {
            Confidence::High
        } else {
            Confidence::Medium
        }
    }

    fn sort_splits_preserving_ids(&mut self) {
        let mut pairs: Vec<(u64, InternalSplit)> = self
            .split_ids
            .drain(..)
            .zip(self.plan.internal_splits.drain(..))
            .collect();
        pairs.sort_by(|(_, a), (_, b)| {
            a.track_index
                .cmp(&b.track_index)
                .then_with(|| a.snapped_timestamp_sec.total_cmp(&b.snapped_timestamp_sec))
        });
        for (id, split) in pairs {
            self.split_ids.push(id);
            self.plan.internal_splits.push(split);
        }
    }
}

fn derive_loaded_plan_dir(plan: &MergePlan, plan_path: &Path) -> PathBuf {
    plan.tracks
        .first()
        .and_then(|t| t.path.parent())
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_dir())
        .or_else(|| plan_path.parent().filter(|dir| !dir.as_os_str().is_empty()))
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

fn parse_track_number_input(raw: &str) -> Result<Option<u32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let num: u32 = trimmed.parse().map_err(|_| {
        format!("Tracknummer muss eine positive Ganzzahl sein (gefunden: '{trimmed}').")
    })?;
    if num == 0 {
        return Err(
            "Tracknummer muss mindestens 1 sein (ID3-Tracknummern sind 1-basiert).".to_owned(),
        );
    }
    Ok(Some(num))
}

fn collect_low_confidence_details(plan: &MergePlan) -> Vec<String> {
    plan.internal_splits
        .iter()
        .filter(|split| split.confidence == Confidence::Low)
        .map(|split| {
            let reason = if split.reason.trim().is_empty() {
                "ohne Begründung"
            } else {
                split.reason.as_str()
            };
            format!(
                "Track {} @ {:.2} s (+{:.2} s) – {reason}",
                split.track_index, split.snapped_timestamp_sec, split.pause_duration_sec
            )
        })
        .collect()
}

fn round_centiseconds(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_tracks_core::{AudioMetadata, EncodingProfile, SilenceInterval};
    use std::fs;
    use tempfile::tempdir;

    fn make_real_tracks_and_cover(dir: &Path) -> (Vec<TrackInfo>, PathBuf) {
        let t1 = dir.join("track1.mp3");
        let t2 = dir.join("track2.mp3");
        let cover = dir.join("cover.png");
        fs::write(&t1, "a").expect("t1");
        fs::write(&t2, "b").expect("t2");
        fs::write(&cover, "c").expect("cover");

        let tracks = vec![
            TrackInfo {
                index: 1,
                path: t1,
                duration_sec: 20.0,
                sample_rate: 44_100,
                channel_layout: "stereo".to_owned(),
                codec: Some("mp3".to_owned()),
                bitrate_bps: Some(320_000),
                silence_intervals: vec![
                    SilenceInterval::from_bounds(4.0, 5.2).expect("s1"),
                    SilenceInterval::from_bounds(19.3, 20.0).expect("s_end"),
                ],
            },
            TrackInfo {
                index: 2,
                path: t2,
                duration_sec: 15.0,
                sample_rate: 44_100,
                channel_layout: "stereo".to_owned(),
                codec: Some("mp3".to_owned()),
                bitrate_bps: Some(320_000),
                silence_intervals: vec![SilenceInterval::from_bounds(0.0, 0.3).expect("s_start")],
            },
        ];
        (tracks, cover)
    }

    fn make_real_state(dir: &Path) -> ReviewState {
        let (tracks, cover) = make_real_tracks_and_cover(dir);
        let metadata = AudioMetadata {
            title: "Kapitel 1".to_owned(),
            album: "Buch".to_owned(),
            artist: "Autor".to_owned(),
            album_artist: "Autor".to_owned(),
            description: "Buch - Kapitel 1".to_owned(),
            track_number: Some(2),
            output_filename: "Buch - Kapitel 1.mp3".to_owned(),
        };
        let encoding = EncodingProfile {
            cover_path: Some(cover),
            ..EncodingProfile::default()
        };
        let mut plan = MergePlan::new(tracks, metadata, encoding);
        plan.between_track_pauses.push(BetweenTrackPause {
            after_track_index: 1,
            duration_sec: 0.5,
            reason: "Übergang".to_owned(),
        });
        plan.internal_splits.push(InternalSplit {
            track_index: 1,
            llm_timestamp_sec: 4.9,
            snapped_timestamp_sec: 4.6,
            pause_duration_sec: 0.8,
            anchor_before: "Titel.".to_owned(),
            anchor_after: "Text.".to_owned(),
            reason: "Nach Titel".to_owned(),
            confidence: Confidence::High,
            warning: None,
        });
        plan.internal_splits.push(InternalSplit {
            track_index: 1,
            llm_timestamp_sec: 10.0,
            snapped_timestamp_sec: 10.0,
            pause_duration_sec: 1.0,
            anchor_before: "A".to_owned(),
            anchor_after: "B".to_owned(),
            reason: "Unsicher".to_owned(),
            confidence: Confidence::Low,
            warning: Some("Kein Stille-Tal".to_owned()),
        });
        ReviewState::from_loaded_plan(
            plan,
            &dir.join("plan.json"),
            &UserConfigSource::Disabled,
            false,
        )
    }

    #[test]
    fn toggle_between_and_split_pauses_remembers_previous_duration() {
        let dir = tempdir().expect("tempdir");
        let mut state = make_real_state(dir.path());
        assert!(state.can_export());
        assert_eq!(state.low_confidence_details.len(), 1);

        let before = state.between_pause_rows();
        assert_eq!(before.len(), 1);
        assert!(before[0].enabled);
        assert!((before[0].original_silence_sec - 1.0).abs() < 1e-6);
        assert!((before[0].total_pause_sec - 1.5).abs() < 1e-6);

        state.set_between_pause_enabled(1, false);
        assert!(!state.between_pause_rows()[0].enabled);
        assert!((state.between_pause_rows()[0].added_sec - 0.0).abs() < 1e-6);
        assert!(state.can_export());

        state.set_between_pause_enabled(1, true);
        assert!((state.between_pause_rows()[0].added_sec - 0.5).abs() < 1e-6);

        let split_id = state.internal_split_rows()[0].id;
        state.set_split_enabled(split_id, false);
        assert!(!state.internal_split_rows()[0].enabled);
        state.set_split_enabled(split_id, true);
        assert!((state.internal_split_rows()[0].added_sec - 0.8).abs() < 1e-6);
    }

    #[test]
    fn enabling_split_with_tiny_max_pause_does_not_panic() {
        let dir = tempdir().expect("tempdir");
        let mut state = make_real_state(dir.path());
        state.config.pause_policy.max_pause_sec = 0.4;
        // Ohne gemerkte Dauer greift der Standardwert aus der Pausen-Richtlinie.
        state.remembered_split_pauses.clear();
        let split_id = state.internal_split_rows()[0].id;

        state.set_split_enabled(split_id, true);

        assert!((state.internal_split_rows()[0].added_sec - 0.4).abs() < 1e-6);
    }

    #[test]
    fn nudge_snap_add_and_delete_splits_keep_ids_stable_and_revalidate() {
        let dir = tempdir().expect("tempdir");
        let mut state = make_real_state(dir.path());

        let first_id = state.internal_split_rows()[0].id;
        state.nudge_split_timestamp(first_id, -0.35);
        assert!((state.internal_split_rows()[0].snapped_timestamp_sec - 4.25).abs() < 1e-6);

        let snapped = state.snap_split_to_silence(first_id).expect("snap");
        assert!((snapped - 4.6).abs() < 1e-6);
        assert_eq!(state.internal_split_rows()[0].confidence, Confidence::High);

        let added_id = state
            .add_internal_split(&NewSplitDraft {
                track_index: 2,
                timestamp_sec: 7.123,
                pause_duration_sec: 1.256,
                reason: "Bonus".to_owned(),
                snap_to_silence: false,
            })
            .expect("add split");
        assert_eq!(state.internal_split_rows().len(), 3);
        let added = state
            .internal_split_rows()
            .into_iter()
            .find(|r| r.id == added_id)
            .expect("added row");
        assert!((added.snapped_timestamp_sec - 7.12).abs() < 1e-6);
        assert!((added.added_sec - 1.26).abs() < 1e-6);

        state.delete_internal_split(added_id);
        assert_eq!(state.internal_split_rows().len(), 2);
        assert!(state.can_export());
    }

    #[test]
    fn metadata_filename_and_output_override_validation() {
        let dir = tempdir().expect("tempdir");
        let mut state = make_real_state(dir.path());

        state.set_metadata_field(MetadataField::TrackNumber, "0".to_owned());
        assert!(!state.can_export());
        state.set_metadata_field(MetadataField::TrackNumber, "abc".to_owned());
        assert!(!state.can_export());
        state.set_metadata_field(MetadataField::TrackNumber, "59".to_owned());
        assert!(state.can_export());
        assert_eq!(state.plan.metadata.track_number, Some(59));

        state.set_output_filename("Buch – Teil 1/2.mp3".to_owned());
        assert!(state.can_export());
        assert!(state.sanitized_filename_notice.is_some());
        assert_eq!(
            state.resolved_output_path.as_deref(),
            Some(dir.path().join("Buch - Teil 1-2.mp3").as_path())
        );

        let alt_dir = tempdir().expect("alt");
        let alt_file = alt_dir.path().join("Neu.mp3");
        state.set_output_path_override(alt_file.clone());
        assert_eq!(state.default_output_dir, alt_dir.path());
        assert_eq!(state.output_filename_input, "Neu.mp3");
        assert_eq!(
            state.resolved_output_path.as_deref(),
            Some(alt_file.as_path())
        );
    }

    #[test]
    fn build_preview_targets_and_missing_files_behave_as_expected() {
        let dir = tempdir().expect("tempdir");
        let mut state = make_real_state(dir.path());

        let split_id = state.internal_split_rows()[0].id;
        let (target, label) = state
            .build_preview_target(PreviewKey::InternalSplit(split_id))
            .expect("split target");
        assert!(matches!(
            target,
            merge_tracks_core::PreviewTarget::InternalSplit { track_index: 1, .. }
        ));
        assert!(label.contains("Original"));

        let (bt_target, bt_label) = state
            .build_preview_target(PreviewKey::BetweenTrack(1))
            .expect("between target");
        assert!(matches!(
            bt_target,
            merge_tracks_core::PreviewTarget::BetweenTracks {
                after_track_index: 1,
                ..
            }
        ));
        assert!(bt_label.contains("Track 1 → Track 2"));

        fs::remove_file(dir.path().join("track1.mp3")).expect("remove");
        state.revalidate();
        assert!(!state.can_export());
        assert!(
            state
                .validation_errors
                .iter()
                .any(|e| e.contains("nicht gefunden"))
        );
    }
}

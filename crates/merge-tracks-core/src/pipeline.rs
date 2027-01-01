//! End-to-End-Orchestrierung der gesamten `merge-tracks`-Verarbeitungspipeline.
//!
//! Verbindet Konfiguration, Werkzeugprüfung, Track-/Cover-Discovery,
//! `ffprobe`/`silencedetect`, Transcript-Abruf und -Parsing, [`LlmAnalyzer`],
//! Silence-Snapping, [`MergePlan`]-Erstellung/-Serialisierung und den atomaren
//! `ffmpeg`-Export über einen gemeinsamen Fortschrittsstrom ([`PipelineEvent`])
//! für CLI und zukünftige GUI.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};

use crate::audio::{AudioError, AudioFormatReport, AudioTools};
use crate::config::{
    Config, ConfigError, ConfigOverrides, MetadataDefaults, PromptContext, default_user_config_path,
};
use crate::discovery::{DiscoveryError, DiscoveryResult, discover_directory};
use crate::ffmpeg::{
    ExportOptions, ExportProgress, ExportResult, FfmpegCommandSpec, FfmpegError,
    build_ffmpeg_command, export_merge_plan_with_progress,
};
use crate::llm::{
    AnalysisRequest, AudioInput, ChapterIdentification, LlmAnalyzer, LlmError, RawMergeSuggestion,
    format_silence_candidates_for_prompt, format_track_list_for_prompt,
};
use crate::model::{AudioMetadata, EncodingProfile, MergePlan, ModelError, TrackInfo};
use crate::sanitize::{
    SanitizeError, is_typographic_dash, safe_output_path, sanitize_mp3_filename,
};
use crate::snapper::{
    PlanValidationIssue, RejectedSplit, SnapResult, SnapperConfig, SnapperError,
    SplitValidationMode, apply_to_merge_plan, validate_merge_plan_splits,
};
use crate::transcript::{
    ChapterEntry, ChapterSection, FetchOptions, GoogleDocAuth, TranscriptDocument, TranscriptError,
    TranscriptParseOptions, TranscriptSource, fetch_and_parse_transcript_with_oauth,
    load_local_transcript_with_limit, parse_transcript,
};

/// Logische Phase innerhalb der Verarbeitungspipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PipelineStage {
    /// Laden und Validieren der geschichteten TOML-Konfiguration.
    ConfigLoading,
    /// Verfügbarkeitsprüfung von `ffmpeg`, `ffprobe` und `libmp3lame`.
    ToolCheck,
    /// Erkennung von `track{i}.mp3`-Dateien und optionalem Cover.
    Discovery,
    /// Technische Inspektion (`ffprobe`) und Stille-Erkennung (`silencedetect`).
    AudioInspection,
    /// Abrufen und Parsen eines Transcripts (Google Doc oder lokale Datei).
    TranscriptFetch,
    /// LLM-Schritt A: Erkennung von Buchtitel, Kapitel und TOC-Zuordnung.
    LlmChapterIdentification,
    /// LLM-Schritt B: Vollanalyse aller Tracks und Pausenvorschläge.
    LlmMergeAnalysis,
    /// Einrasten und Validieren interner Schnittpunkte an Stille-Tälern.
    SilenceSnapping,
    /// Zusammenbau von [`MergePlan`], Zielpfad und `ffmpeg`-Befehlsspezifikation.
    PlanBuild,
    /// Laden und Validieren eines gespeicherten [`MergePlan`].
    PlanLoad,
    /// Atomarer `ffmpeg`-Audio-Export.
    Export,
}

impl PipelineStage {
    /// Liefert den deutschen Anzeigenamen dieser Pipeline-Phase.
    #[must_use]
    pub const fn label(self) -> &'static str {
        const LABELS: [&str; 11] = [
            "Konfiguration",
            "Werkzeugprüfung",
            "Track-Erkennung",
            "Audio-Analyse",
            "Transcript",
            "Kapitel-Erkennung",
            "Merge-Analyse",
            "Silence-Snapping",
            "Plan-Erstellung",
            "Plan-Import",
            "FFmpeg-Export",
        ];
        LABELS[self as usize]
    }
}

impl fmt::Display for PipelineStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Strukturierte Fortschritts- und Statusereignisse für CLI und zukünftige GUI.
#[derive(Debug, Clone, PartialEq)]
pub enum PipelineEvent {
    /// Eine Pipeline-Phase beginnt.
    StageStarted {
        /// Betroffene Phase.
        stage: PipelineStage,
        /// Kurze, nutzerfreundliche Beschreibung.
        message: String,
    },
    /// Zwischenfortschritt innerhalb einer Phase (z. B. Track `i` von `n`).
    StageProgress {
        /// Betroffene Phase.
        stage: PipelineStage,
        /// Aktuell abgeschlossener/laufender Schritt (1-basiert).
        current: usize,
        /// Gesamtzahl der Schritte in dieser Phase.
        total: usize,
        /// Kurzes Detail zum aktuellen Element.
        detail: String,
    },
    /// Eine Pipeline-Phase wurde erfolgreich abgeschlossen.
    StageCompleted {
        /// Betroffene Phase.
        stage: PipelineStage,
        /// Zusammenfassende Statusmeldung.
        message: String,
    },
    /// Nicht-fataler Hinweis für Review und Protokollierung.
    Warning {
        /// Phase, in der die Warnung entstand.
        stage: PipelineStage,
        /// Verständliche Warnmeldung.
        message: String,
    },
    /// Laufender Export-Fortschritt aus `ffmpeg -progress pipe:1`.
    ExportProgress(ExportProgress),
}

/// Gesammelte nicht-fatale Warnung aus einem Pipeline-Durchlauf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineWarning {
    /// Ursprungsphase der Warnung.
    pub stage: PipelineStage,
    /// Verständlicher Warnungstext.
    pub message: String,
}

impl fmt::Display for PipelineWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.stage, self.message)
    }
}

/// Herkunft der globalen Benutzerkonfigurationsdatei.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UserConfigSource {
    /// Standardpfad (`$XDG_CONFIG_HOME/merge-tracks/config.toml` bzw. `~/.config/...`).
    #[default]
    SystemDefault,
    /// Expliziter Pfad zu einer Benutzerkonfigurationsdatei.
    Custom(PathBuf),
    /// Keine Benutzerkonfiguration laden (nützlich für isolierte Tests).
    Disabled,
}

impl UserConfigSource {
    /// Pfad der Benutzerkonfigurationsdatei (`None`, wenn keine verwendet wird
    /// oder weder `XDG_CONFIG_HOME` noch `HOME` gesetzt sind).
    #[must_use]
    pub fn path(&self) -> Option<PathBuf> {
        match self {
            Self::SystemDefault => default_user_config_path(),
            Self::Custom(path) => Some(path.clone()),
            Self::Disabled => None,
        }
    }
}

/// Eingabequelle für ein optionales Transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptInput {
    /// Google-Doc-URL oder Dateipfad (delegiert an [`crate::transcript::fetch_transcript`]).
    UrlOrPath(String),
    /// Explizit lokale `.txt`- oder `.md`-Datei.
    LocalFile(PathBuf),
}

/// Unterstützte Serialisierungsformate für gespeicherte [`MergePlan`]-Dateien.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanFormat {
    /// JSON-Format (Standard).
    Json,
    /// TOML-Format.
    Toml,
}

impl PlanFormat {
    /// Leitet das Plan-Format aus der Dateiendung ab (ASCII-case-insensitiv).
    #[must_use]
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("toml") {
            Some(Self::Toml)
        } else if ext.eq_ignore_ascii_case("json") {
            Some(Self::Json)
        } else {
            None
        }
    }
}

/// Eingabeparameter für die End-to-End-Analyse und Plan-Erstellung.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalyzeRequest {
    /// Verzeichnis mit den `track{i}.mp3`-Dateien.
    pub audio_dir: PathBuf,
    /// Optionale Transcript-Quelle (`None` = Audio-Only-Analyse).
    pub transcript: Option<TranscriptInput>,
    /// Optional expliziter Pfad zu einem Cover-Bild.
    pub explicit_cover: Option<PathBuf>,
    /// Optional expliziter Ausgabepfad (Datei oder Zielverzeichnis).
    pub output_override: Option<PathBuf>,
    /// Laufzeit-Überschreibungen für die TOML-Konfiguration.
    pub config_overrides: ConfigOverrides,
    /// Quelle der Benutzerkonfiguration.
    pub user_config_source: UserConfigSource,
    /// HTTP- und Größenlimits für den Transcript-Abruf.
    pub fetch_options: FetchOptions,
    /// Pfade zu `ffmpeg` und `ffprobe`.
    pub audio_tools: AudioTools,
    /// Optionen für die `ffmpeg`-Befehlsspezifikation.
    pub export_options: ExportOptions,
}

impl AnalyzeRequest {
    /// Erzeugt eine neue [`AnalyzeRequest`] mit sinnvollen Standardwerten.
    #[must_use]
    pub fn new(audio_dir: impl Into<PathBuf>) -> Self {
        Self {
            audio_dir: audio_dir.into(),
            transcript: None,
            explicit_cover: None,
            output_override: None,
            config_overrides: ConfigOverrides::default(),
            user_config_source: UserConfigSource::default(),
            fetch_options: FetchOptions::default(),
            audio_tools: AudioTools::default(),
            export_options: ExportOptions::default(),
        }
    }
}

/// Vollständiges Ergebnis einer Analyse vor dem eigentlichen Audio-Export.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisOutcome {
    /// Effektive, validierte Gesamtkonfiguration.
    pub config: Config,
    /// Fertig eingerasteter und validierter [`MergePlan`].
    pub plan: MergePlan,
    /// Berechneter Zielpfad für die Ausgabe-MP3.
    pub output_path: PathBuf,
    /// Reproduzierbare `ffmpeg`-Befehlsspezifikation.
    pub command_spec: FfmpegCommandSpec,
    /// Ergebnis von LLM-Schritt A (Kapitel-Erkennung).
    pub chapter: ChapterIdentification,
    /// Ergebnis des Silence-Snappings (inkl. Warnungen und Ablehnungen).
    pub snap_result: SnapResult,
    /// Alle während der Analyse gesammelten Warnungen.
    pub warnings: Vec<PipelineWarning>,
    /// Optionale Hinweise aus der LLM-Antwort.
    pub llm_notes: Vec<String>,
    /// `true`, wenn ein Transcript erfolgreich geladen und geparst wurde.
    pub used_transcript: bool,
    /// Lesbare Bezeichnung der verwendeten Transcript-Quelle.
    pub transcript_source_label: Option<String>,
}

/// Parameter für den validierten Audio-Export eines [`MergePlan`].
#[derive(Debug, Clone, PartialEq)]
pub struct RunExportRequest {
    /// Zu exportierender [`MergePlan`].
    pub plan: MergePlan,
    /// Zielpfad der Ausgabedatei.
    pub output_path: PathBuf,
    /// Aktive Konfiguration (relevant für `--auto`-Validierungsgrenzen).
    pub config: Config,
    /// Laufzeitoptionen für `ffmpeg` (Pfad, `--overwrite`, Script-Schwelle).
    pub export_options: ExportOptions,
    /// Validierungsmodus für `Confidence::Low`-Splits.
    pub split_validation_mode: SplitValidationMode,
}

/// Gesamtfehlertyp der Orchestrierungs-Pipeline.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// Fehler beim Laden, Validieren oder Rendern der Konfiguration.
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// Fehler bei der Track- oder Cover-Erkennung.
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),

    /// Fehler bei Werkzeugprüfung, `ffprobe` oder `silencedetect`.
    #[error(transparent)]
    Audio(#[from] AudioError),

    /// Fehler beim Abrufen oder Parsen des Transcripts.
    #[error(transparent)]
    Transcript(#[from] TranscriptError),

    /// Fehler bei der LLM-Analyse.
    #[error(transparent)]
    Llm(#[from] LlmError),

    /// Fehler beim Einrasten oder Validieren interner Splits.
    #[error(transparent)]
    Snapper(#[from] SnapperError),

    /// Fehler im [`MergePlan`]-Modell.
    #[error(transparent)]
    Model(#[from] ModelError),

    /// Fehler beim Erstellen oder Ausführen des `ffmpeg`-Befehls.
    #[error(transparent)]
    Ffmpeg(#[from] FfmpegError),

    /// Fehler bei der Dateinamen-Bereinigung.
    #[error(transparent)]
    Sanitize(#[from] SanitizeError),

    /// `--auto`-Export wegen unsicherer (`Confidence::Low`) Splits gestoppt.
    #[error(
        "Automatischer Export (--auto) abgebrochen: {count} unsichere(r) Schnittpunkt(e) mit Confidence::Low gefunden.\n{}\nBitte ohne --auto im interaktiven Review prüfen/anpassen oder den Plan mit --export-plan speichern und per --from-plan --review öffnen.",
        format_low_confidence_details(.details)
    )]
    LowConfidenceSplitsBlocked {
        /// Anzahl der unsicheren Schnittpunkte.
        count: usize,
        /// Formatierte Einzeldetails der betroffenen Splits.
        details: Vec<String>,
    },

    /// Eine gespeicherte Plan-Datei konnte nicht gelesen werden.
    #[error("MergePlan-Datei '{}' konnte nicht gelesen werden: {source}", path.display())]
    PlanReadFailed {
        /// Betroffener Dateipfad.
        path: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Eine Plan-Datei konnte nicht geschrieben werden.
    #[error("MergePlan-Datei '{}' konnte nicht geschrieben werden: {source}", path.display())]
    PlanWriteFailed {
        /// Betroffener Dateipfad.
        path: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Eine Plan-Datei konnte weder als JSON noch als TOML gültig geparst werden.
    #[error("MergePlan-Datei '{}' konnte nicht geparst werden: {reason}", path.display())]
    PlanParseFailed {
        /// Betroffener Dateipfad.
        path: PathBuf,
        /// Verständliche Fehlerbeschreibung.
        reason: String,
    },
}

/// Lädt die geschichtete Konfiguration gemäß [`UserConfigSource`], Audio-Ordner und Overrides.
pub fn load_pipeline_config(
    audio_dir: Option<&Path>,
    user_config: &UserConfigSource,
    overrides: ConfigOverrides,
) -> Result<Config, PipelineError> {
    let config = match user_config {
        UserConfigSource::SystemDefault => Config::load(audio_dir, overrides)?,
        UserConfigSource::Custom(path) => {
            Config::load_with_paths(Some(path.as_path()), audio_dir, overrides)?
        }
        UserConfigSource::Disabled => Config::load_with_paths(None, audio_dir, overrides)?,
    };
    Ok(config)
}

/// Lädt die Konfiguration und führt die komplette Analyse bis zum validierten [`MergePlan`] aus.
pub async fn analyze_and_build_plan<F>(
    request: &AnalyzeRequest,
    analyzer: &dyn LlmAnalyzer,
    on_event: F,
) -> Result<AnalysisOutcome, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    analyze_and_build_plan_with_oauth(request, analyzer, None, on_event).await
}

/// Lädt die Konfiguration und führt die Analyse inkl. optionalem OAuth2-Fallback für private Google Docs aus.
pub async fn analyze_and_build_plan_with_oauth<F>(
    request: &AnalyzeRequest,
    analyzer: &dyn LlmAnalyzer,
    google_oauth: Option<&GoogleDocAuth<'_>>,
    mut on_event: F,
) -> Result<AnalysisOutcome, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    emit_stage_started(
        &mut on_event,
        PipelineStage::ConfigLoading,
        "Lade Konfiguration",
    );
    let config = load_pipeline_config(
        Some(&request.audio_dir),
        &request.user_config_source,
        request.config_overrides.clone(),
    )?;
    emit_stage_completed(
        &mut on_event,
        PipelineStage::ConfigLoading,
        format!("Konfiguration geladen (Modell: {})", config.llm.model),
    );
    analyze_with_config_with_oauth(config, request, analyzer, google_oauth, on_event).await
}

/// Führt die Analyse-Pipeline mit einer bereits geladenen [`Config`] aus.
pub async fn analyze_with_config<F>(
    config: Config,
    request: &AnalyzeRequest,
    analyzer: &dyn LlmAnalyzer,
    on_event: F,
) -> Result<AnalysisOutcome, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    analyze_with_config_with_oauth(config, request, analyzer, None, on_event).await
}

/// Führt die Analyse-Pipeline mit geladener [`Config`] und optionalem OAuth2-Fallback aus.
pub async fn analyze_with_config_with_oauth<F>(
    config: Config,
    request: &AnalyzeRequest,
    analyzer: &dyn LlmAnalyzer,
    google_oauth: Option<&GoogleDocAuth<'_>>,
    mut on_event: F,
) -> Result<AnalysisOutcome, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    let mut warnings = Vec::new();
    let (discovery, inspected_tracks, transcript_doc) =
        prepare_analysis_inputs(&config, request, google_oauth, &mut warnings, &mut on_event)
            .await?;
    let audio_inputs: Vec<AudioInput> = inspected_tracks
        .iter()
        .map(AudioInput::from_track_info)
        .collect();
    let llm_input = LlmStageInput {
        config: &config,
        audio_inputs: &audio_inputs,
        transcript_doc: transcript_doc.as_ref(),
    };
    let (chapter, matched_section, suggestion) =
        run_llm_stages(analyzer, &llm_input, &mut warnings, &mut on_event).await?;

    let context = PlanBuildContext {
        config: &config,
        request,
        discovery: &discovery,
        tracks: inspected_tracks,
        transcript_doc: transcript_doc.as_ref(),
        chapter: &chapter,
        matched_section,
        suggestion,
    };
    build_outcome_from_suggestion(context, warnings, &mut on_event)
}

async fn prepare_analysis_inputs<F>(
    config: &Config,
    request: &AnalyzeRequest,
    google_oauth: Option<&GoogleDocAuth<'_>>,
    warnings: &mut Vec<PipelineWarning>,
    on_event: &mut F,
) -> Result<(DiscoveryResult, Vec<TrackInfo>, Option<TranscriptDocument>), PipelineError>
where
    F: FnMut(PipelineEvent),
{
    check_tools_stage(&request.audio_tools, on_event).await?;
    let discovery = discovery_stage(request, warnings, on_event)?;
    let tracks = inspect_audio_stage(request, &discovery, config, warnings, on_event).await?;
    let transcript =
        fetch_transcript_stage(request, config, google_oauth, warnings, on_event).await?;
    Ok((discovery, tracks, transcript))
}

struct LlmStageInput<'a> {
    config: &'a Config,
    audio_inputs: &'a [AudioInput],
    transcript_doc: Option<&'a TranscriptDocument>,
}

async fn run_llm_stages<'a, F>(
    analyzer: &dyn LlmAnalyzer,
    input: &LlmStageInput<'a>,
    warnings: &mut Vec<PipelineWarning>,
    on_event: &mut F,
) -> Result<
    (
        ChapterIdentification,
        Option<&'a ChapterSection>,
        RawMergeSuggestion,
    ),
    PipelineError,
>
where
    F: FnMut(PipelineEvent),
{
    let chapter = identify_chapter_stage(
        analyzer,
        &input.audio_inputs[0],
        input.transcript_doc,
        on_event,
    )
    .await?;
    let matched_section =
        match_transcript_section(input.transcript_doc, &chapter, warnings, on_event);
    let stage_input = MergeStageInput {
        config: input.config,
        audio_inputs: input.audio_inputs,
        transcript_doc: input.transcript_doc,
        chapter: &chapter,
        matched_section,
    };
    let suggestion = analyze_merge_stage(analyzer, &stage_input, on_event).await?;
    Ok((chapter, matched_section, suggestion))
}

struct MergeStageInput<'a> {
    config: &'a Config,
    audio_inputs: &'a [AudioInput],
    transcript_doc: Option<&'a TranscriptDocument>,
    chapter: &'a ChapterIdentification,
    matched_section: Option<&'a ChapterSection>,
}

/// Bestimmt einen sicheren Zielpfad aus Standardverzeichnis, optionalem `--output` und Plan.
pub fn resolve_output_path(
    default_dir: &Path,
    output_override: Option<&Path>,
    plan: &MergePlan,
) -> Result<PathBuf, PipelineError> {
    let Some(override_path) = output_override else {
        return Ok(safe_output_path(
            default_dir,
            &plan.metadata.output_filename,
        )?);
    };
    if is_directory_target(override_path) {
        return Ok(safe_output_path(
            override_path,
            &plan.metadata.output_filename,
        )?);
    }
    if override_path.as_os_str().is_empty() || override_path.file_name().is_none() {
        return Err(PipelineError::Ffmpeg(FfmpegError::InvalidOutputPath {
            path: override_path.to_path_buf(),
            reason: "Ausgabepfad enthält keinen Dateinamen".to_owned(),
        }));
    }
    Ok(override_path.to_path_buf())
}

/// Validiert und speichert einen [`MergePlan`] als JSON (Standard) oder TOML (`.toml`).
pub fn save_merge_plan(plan: &MergePlan, path: &Path) -> Result<PlanFormat, PipelineError> {
    plan.validate()?;
    let format = PlanFormat::from_path(path).unwrap_or(PlanFormat::Json);
    let serialized = match format {
        PlanFormat::Json => plan.to_json_pretty()?,
        PlanFormat::Toml => plan.to_toml_pretty()?,
    };
    fs::write(path, serialized).map_err(|source| PipelineError::PlanWriteFailed {
        path: path.to_path_buf(),
        source,
    })?;
    info!(path = %path.display(), ?format, "MergePlan gespeichert");
    Ok(format)
}

/// Lädt, parst und validiert einen [`MergePlan`] aus einer JSON- oder TOML-Datei.
pub fn load_merge_plan(path: &Path) -> Result<MergePlan, PipelineError> {
    let content = fs::read_to_string(path).map_err(|source| PipelineError::PlanReadFailed {
        path: path.to_path_buf(),
        source,
    })?;
    let plan = parse_plan_content(path, &content)?;
    info!(path = %path.display(), tracks = plan.tracks.len(), "MergePlan geladen");
    Ok(plan)
}

/// Bereitet Zielpfad und `ffmpeg`-Befehl für einen bereits vorhandenen [`MergePlan`] vor.
pub fn prepare_plan_export(
    plan: &MergePlan,
    default_output_dir: &Path,
    output_override: Option<&Path>,
    export_options: &ExportOptions,
) -> Result<(PathBuf, FfmpegCommandSpec), PipelineError> {
    plan.validate()?;
    let output_path = resolve_output_path(default_output_dir, output_override, plan)?;
    let command_spec = build_ffmpeg_command(plan, &output_path, export_options)?;
    Ok((output_path, command_spec))
}

/// Prüft einen [`MergePlan`] streng für den unbeaufsichtigten `--auto`-Export.
///
/// Blockiert Pläne mit `Confidence::Low`-Splits per [`PipelineError::LowConfidenceSplitsBlocked`].
pub fn validate_plan_for_auto_export(
    plan: &MergePlan,
    config: &Config,
) -> Result<(), PipelineError> {
    let snapper_config = SnapperConfig::from_config(config);
    let Err(err) = validate_merge_plan_splits(
        plan,
        &snapper_config,
        SplitValidationMode::RejectLowConfidence,
    ) else {
        return Ok(());
    };
    map_auto_validation_error(err)
}

/// Validiert einen [`MergePlan`] gemäß [`RunExportRequest::split_validation_mode`] und exportiert ihn.
pub async fn export_validated_plan<F>(
    request: &RunExportRequest,
    mut on_event: F,
) -> Result<ExportResult, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    match request.split_validation_mode {
        SplitValidationMode::RejectLowConfidence => {
            validate_plan_for_auto_export(&request.plan, &request.config)?;
        }
        SplitValidationMode::AllowLowConfidence => {
            request.plan.validate()?;
        }
    }
    emit_stage_started(
        &mut on_event,
        PipelineStage::Export,
        format!("Starte Export nach '{}'", request.output_path.display()),
    );
    let result = export_merge_plan_with_progress(
        &request.plan,
        &request.output_path,
        &request.export_options,
        |progress| on_event(PipelineEvent::ExportProgress(progress)),
    )
    .await?;
    emit_stage_completed(
        &mut on_event,
        PipelineStage::Export,
        format!("Export abgeschlossen: '{}'", result.output_path.display()),
    );
    Ok(result)
}

struct PlanBuildContext<'a> {
    config: &'a Config,
    request: &'a AnalyzeRequest,
    discovery: &'a DiscoveryResult,
    tracks: Vec<TrackInfo>,
    transcript_doc: Option<&'a TranscriptDocument>,
    chapter: &'a ChapterIdentification,
    matched_section: Option<&'a ChapterSection>,
    suggestion: RawMergeSuggestion,
}

async fn check_tools_stage<F>(tools: &AudioTools, on_event: &mut F) -> Result<(), PipelineError>
where
    F: FnMut(PipelineEvent),
{
    emit_stage_started(
        on_event,
        PipelineStage::ToolCheck,
        "Prüfe ffmpeg, ffprobe und libmp3lame",
    );
    let info = tools.check_availability().await?;
    emit_stage_completed(
        on_event,
        PipelineStage::ToolCheck,
        format!("{} verfügbar", info.ffmpeg_version),
    );
    Ok(())
}

fn discovery_stage<F>(
    request: &AnalyzeRequest,
    warnings: &mut Vec<PipelineWarning>,
    on_event: &mut F,
) -> Result<DiscoveryResult, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    emit_stage_started(
        on_event,
        PipelineStage::Discovery,
        format!("Durchsuche '{}'", request.audio_dir.display()),
    );
    let discovery = discover_directory(&request.audio_dir, request.explicit_cover.as_deref())?;
    for warning in &discovery.warnings {
        record_warning(
            warnings,
            on_event,
            PipelineStage::Discovery,
            warning.to_string(),
        );
    }
    let cover_info = if discovery.cover_path.is_some() {
        "inkl. Cover"
    } else {
        "ohne Cover"
    };
    emit_stage_completed(
        on_event,
        PipelineStage::Discovery,
        format!("{} Track(s) erkannt ({cover_info})", discovery.tracks.len()),
    );
    Ok(discovery)
}

async fn inspect_audio_stage<F>(
    request: &AnalyzeRequest,
    discovery: &DiscoveryResult,
    config: &Config,
    warnings: &mut Vec<PipelineWarning>,
    on_event: &mut F,
) -> Result<Vec<TrackInfo>, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    let total = discovery.tracks.len();
    emit_stage_started(
        on_event,
        PipelineStage::AudioInspection,
        format!("Analysiere {total} Track(s) mit ffprobe und silencedetect"),
    );
    let mut track_infos = Vec::with_capacity(total);
    for (idx, discovered) in discovery.tracks.iter().enumerate() {
        let detail = track_display_label(&discovered.path);
        on_event(PipelineEvent::StageProgress {
            stage: PipelineStage::AudioInspection,
            current: idx + 1,
            total,
            detail,
        });
        let inspected = request
            .audio_tools
            .inspect_track(discovered.index, &discovered.path, &config.silence)
            .await?;
        track_infos.push(inspected.track_info);
    }
    let format_report = AudioFormatReport::from_tracks(&track_infos);
    for message in format_report.warnings() {
        record_warning(warnings, on_event, PipelineStage::AudioInspection, message);
    }
    let total_silences: usize = track_infos.iter().map(|t| t.silence_intervals.len()).sum();
    emit_stage_completed(
        on_event,
        PipelineStage::AudioInspection,
        format!("{total} Track(s) geprüft, {total_silences} Stille-Kandidat(en) gefunden"),
    );
    Ok(track_infos)
}

async fn fetch_transcript_stage<F>(
    request: &AnalyzeRequest,
    config: &Config,
    google_oauth: Option<&GoogleDocAuth<'_>>,
    warnings: &mut Vec<PipelineWarning>,
    on_event: &mut F,
) -> Result<Option<TranscriptDocument>, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    let Some(source) = &request.transcript else {
        record_warning(
            warnings,
            on_event,
            PipelineStage::TranscriptFetch,
            "Keine Transcript-Quelle angegeben; führe Audio-Only-Analyse durch.".to_owned(),
        );
        return Ok(None);
    };
    emit_stage_started(
        on_event,
        PipelineStage::TranscriptFetch,
        "Lade und parse Transcript",
    );
    let parse_options = TranscriptParseOptions::from_config(config);
    let document =
        load_and_parse_transcript(source, &request.fetch_options, &parse_options, google_oauth)
            .await?;
    for warning in &document.warnings {
        record_warning(
            warnings,
            on_event,
            PipelineStage::TranscriptFetch,
            warning.to_string(),
        );
    }
    emit_stage_completed(
        on_event,
        PipelineStage::TranscriptFetch,
        format!(
            "{} Abschnitt/Abschnitte erkannt (Track-Offset: {})",
            document.chapters.len(),
            document.effective_track_offset
        ),
    );
    Ok(Some(document))
}

async fn load_and_parse_transcript(
    source: &TranscriptInput,
    fetch_options: &FetchOptions,
    parse_options: &TranscriptParseOptions,
    google_oauth: Option<&GoogleDocAuth<'_>>,
) -> Result<TranscriptDocument, PipelineError> {
    match source {
        TranscriptInput::UrlOrPath(raw) => Ok(fetch_and_parse_transcript_with_oauth(
            raw,
            fetch_options,
            parse_options,
            google_oauth,
        )
        .await?),
        TranscriptInput::LocalFile(path) => {
            let raw = load_local_transcript_with_limit(path, fetch_options.max_bytes)?;
            Ok(parse_transcript(&raw, parse_options)?)
        }
    }
}

async fn identify_chapter_stage<F>(
    analyzer: &dyn LlmAnalyzer,
    first_track: &AudioInput,
    transcript_doc: Option<&TranscriptDocument>,
    on_event: &mut F,
) -> Result<ChapterIdentification, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    let toc: Vec<ChapterEntry> = transcript_doc
        .map(TranscriptDocument::toc)
        .unwrap_or_default();
    emit_stage_started(
        on_event,
        PipelineStage::LlmChapterIdentification,
        format!(
            "Erkenne Buch & Kapitel über Provider '{}'",
            analyzer.provider_name()
        ),
    );
    let chapter = analyzer.identify_chapter(first_track, &toc).await?;
    emit_stage_completed(
        on_event,
        PipelineStage::LlmChapterIdentification,
        format!(
            "Erkannt: {} – {}",
            chapter.book_title, chapter.chapter_title
        ),
    );
    Ok(chapter)
}

fn match_transcript_section<'a, F>(
    transcript_doc: Option<&'a TranscriptDocument>,
    chapter: &ChapterIdentification,
    warnings: &mut Vec<PipelineWarning>,
    on_event: &mut F,
) -> Option<&'a ChapterSection>
where
    F: FnMut(PipelineEvent),
{
    let doc = transcript_doc?;
    let matched = chapter
        .matched_toc_index
        .and_then(|idx| doc.chapter_by_toc_index(idx))
        .or_else(|| find_section_by_canonical_title(doc, &chapter.chapter_title))
        .or_else(|| {
            chapter
                .chapter_number
                .and_then(|num| doc.chapter_by_number(num))
        });
    if matched.is_some() {
        return matched;
    }
    record_warning(
        warnings,
        on_event,
        PipelineStage::LlmChapterIdentification,
        format!(
            "Kapitel '{}' konnte keinem Eintrag im Transcript-Inhaltsverzeichnis zugeordnet werden.",
            chapter.chapter_title
        ),
    );
    None
}

fn find_section_by_canonical_title<'a>(
    doc: &'a TranscriptDocument,
    chapter_title: &str,
) -> Option<&'a ChapterSection> {
    let target = normalize_for_prefix_match(chapter_title);
    if target.is_empty() {
        return None;
    }
    doc.chapters
        .iter()
        .find(|section| normalize_for_prefix_match(&section.entry.canonical_title) == target)
}

async fn analyze_merge_stage<F>(
    analyzer: &dyn LlmAnalyzer,
    input: &MergeStageInput<'_>,
    on_event: &mut F,
) -> Result<RawMergeSuggestion, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    emit_stage_started(
        on_event,
        PipelineStage::LlmMergeAnalysis,
        format!(
            "Analysiere {} Track(s) über Provider '{}'",
            input.audio_inputs.len(),
            analyzer.provider_name()
        ),
    );
    let transcript_excerpt = format_transcript_excerpt(input.transcript_doc, input.matched_section);
    let transcript_label = input
        .transcript_doc
        .map(transcript_source_label)
        .unwrap_or_default();
    let prompt_context = PromptContext {
        transcript_url: transcript_label,
        transcript_excerpt: transcript_excerpt.clone().unwrap_or_default(),
        track_list: format_track_list_for_prompt(input.audio_inputs),
        silence_candidates: format_silence_candidates_for_prompt(input.audio_inputs),
        pause_policy: input.config.pause_policy.format_for_prompt(),
    };
    let rendered_prompt = input.config.render_prompt(&prompt_context)?;
    let request = AnalysisRequest {
        tracks: input.audio_inputs.to_vec(),
        rendered_prompt,
        chapter: Some(input.chapter.clone()),
        transcript_excerpt,
        pause_policy: input.config.pause_policy.clone(),
    };
    let suggestion = analyzer.analyze_merge_plan(&request).await?;
    let expected_indices: Vec<u32> = input.audio_inputs.iter().map(|t| t.track_index).collect();
    suggestion.validate(&expected_indices)?;
    emit_stage_completed(
        on_event,
        PipelineStage::LlmMergeAnalysis,
        format!(
            "{} interne(r) Schnittvorschlag/-vorschläge erhalten",
            suggestion.internal_splits.len()
        ),
    );
    Ok(suggestion)
}

fn build_outcome_from_suggestion<F>(
    ctx: PlanBuildContext<'_>,
    mut warnings: Vec<PipelineWarning>,
    on_event: &mut F,
) -> Result<AnalysisOutcome, PipelineError>
where
    F: FnMut(PipelineEvent),
{
    emit_stage_started(
        on_event,
        PipelineStage::SilenceSnapping,
        "Raste Schnittpunkte auf Stille-Täler ein",
    );
    let ordered_tracks = order_tracks(ctx.tracks, &ctx.suggestion.track_order);
    let metadata = resolve_audio_metadata(
        ctx.suggestion.metadata,
        ctx.config,
        ctx.transcript_doc,
        ctx.chapter,
        ctx.matched_section,
    )?;
    let encoding =
        EncodingProfile::from_config(&ctx.config.encoding, ctx.discovery.cover_path.clone());
    let mut plan = MergePlan::new(ordered_tracks, metadata, encoding);
    plan.between_track_pauses = ctx.suggestion.between_track_pauses;

    let snapper_config = SnapperConfig::from_config(ctx.config);
    let snap_result =
        apply_to_merge_plan(&mut plan, &ctx.suggestion.internal_splits, &snapper_config)?;
    record_snap_warnings(&snap_result, &mut warnings, on_event);
    emit_stage_completed(
        on_event,
        PipelineStage::SilenceSnapping,
        format!(
            "{} Split(s) übernommen ({} abgelehnt, {} mit niedriger Sicherheit)",
            snap_result.splits.len(),
            snap_result.rejected.len(),
            snap_result.low_confidence_count()
        ),
    );

    emit_stage_started(
        on_event,
        PipelineStage::PlanBuild,
        "Erzeuge MergePlan und FFmpeg-Befehl",
    );
    let output_path = resolve_output_path(
        &ctx.request.audio_dir,
        ctx.request.output_override.as_deref(),
        &plan,
    )?;
    let command_spec = build_ffmpeg_command(&plan, &output_path, &ctx.request.export_options)?;
    emit_stage_completed(
        on_event,
        PipelineStage::PlanBuild,
        format!(
            "Ziel: '{}' ({:.2} s erwartet)",
            output_path.display(),
            plan.total_duration_sec()
        ),
    );

    let source_label = ctx.transcript_doc.map(transcript_source_label);
    Ok(AnalysisOutcome {
        config: ctx.config.clone(),
        plan,
        output_path,
        command_spec,
        chapter: ctx.chapter.clone(),
        snap_result,
        warnings,
        llm_notes: ctx.suggestion.notes,
        used_transcript: ctx.transcript_doc.is_some(),
        transcript_source_label: source_label,
    })
}

fn order_tracks(tracks: Vec<TrackInfo>, track_order: &[u32]) -> Vec<TrackInfo> {
    let mut by_index: HashMap<u32, TrackInfo> = tracks
        .into_iter()
        .map(|track| (track.index, track))
        .collect();
    let mut ordered = Vec::with_capacity(track_order.len());
    for index in track_order {
        if let Some(track) = by_index.remove(index) {
            ordered.push(track);
        }
    }
    ordered
}

fn resolve_audio_metadata(
    suggested: crate::llm::SuggestedMetadata,
    config: &Config,
    transcript_doc: Option<&TranscriptDocument>,
    chapter: &ChapterIdentification,
    matched_section: Option<&ChapterSection>,
) -> Result<AudioMetadata, PipelineError> {
    let fallback_track = matched_section
        .map(|section| section.entry.track_number)
        .or_else(|| chapter.chapter_number.map(|num| num.max(1)));
    let suggested_track = suggested.track_number;
    let mut metadata = suggested.into_audio_metadata(&config.metadata_defaults, fallback_track);

    metadata.track_number = resolve_track_number(suggested_track, config, chapter, matched_section);
    apply_metadata_fallbacks(
        &mut metadata,
        &config.metadata_defaults,
        transcript_doc,
        chapter,
        matched_section,
    );
    metadata.output_filename = resolve_output_filename(
        &metadata,
        &config.metadata_defaults,
        transcript_doc,
        chapter,
        matched_section,
    )?;
    Ok(metadata)
}

fn resolve_track_number(
    suggested_track: Option<u32>,
    config: &Config,
    chapter: &ChapterIdentification,
    matched_section: Option<&ChapterSection>,
) -> Option<u32> {
    let Some(section) = matched_section else {
        return suggested_track.or_else(|| chapter.chapter_number.map(|num| num.max(1)));
    };
    let expected = section.entry.track_number;
    if config.metadata_defaults.resolved_track_offset().is_some() {
        return Some(expected);
    }
    if chapter
        .chapter_number
        .is_some_and(|num| num != expected && suggested_track == Some(num))
    {
        return Some(expected);
    }
    suggested_track.or(Some(expected))
}

fn apply_metadata_fallbacks(
    metadata: &mut AudioMetadata,
    defaults: &MetadataDefaults,
    transcript_doc: Option<&TranscriptDocument>,
    chapter: &ChapterIdentification,
    matched_section: Option<&ChapterSection>,
) {
    resolve_metadata_title(metadata, chapter, matched_section);
    resolve_metadata_album(metadata, defaults, transcript_doc, chapter, matched_section);
    if metadata.album_artist.trim().is_empty() && !metadata.artist.trim().is_empty() {
        metadata.album_artist = metadata.artist.clone();
    }
    if metadata.description.trim().is_empty() {
        metadata.description = format_default_description(&metadata.album, &metadata.title);
    }
}

fn resolve_metadata_title(
    metadata: &mut AudioMetadata,
    chapter: &ChapterIdentification,
    matched_section: Option<&ChapterSection>,
) {
    if metadata.title.trim().is_empty() {
        metadata.title = matched_section
            .map(|section| section.entry.canonical_title.clone())
            .unwrap_or_else(|| chapter.chapter_title.clone());
        return;
    }
    if let Some(section) = matched_section
        && let Some(part) = section.entry.part_title.as_deref()
    {
        let norm_title = normalize_for_prefix_match(&metadata.title);
        let norm_part = normalize_for_prefix_match(part);
        if !norm_part.is_empty() && !norm_title.contains(&norm_part) {
            metadata.title = section.entry.canonical_title.clone();
        }
    }
}

fn resolve_metadata_album(
    metadata: &mut AudioMetadata,
    defaults: &MetadataDefaults,
    transcript_doc: Option<&TranscriptDocument>,
    chapter: &ChapterIdentification,
    matched_section: Option<&ChapterSection>,
) {
    if let Some(explicit) = non_empty_trimmed(Some(defaults.album.as_str())) {
        metadata.album = explicit.to_owned();
        return;
    }
    if let Some(full_title) = resolve_transcript_book_title(transcript_doc, matched_section) {
        metadata.album = full_title.to_owned();
        return;
    }
    if is_weak_book_title(&metadata.album) {
        metadata.album = resolve_fallback_album(transcript_doc, chapter, &metadata.album);
    }
}

fn resolve_fallback_album(
    transcript_doc: Option<&TranscriptDocument>,
    chapter: &ChapterIdentification,
    current_album: &str,
) -> String {
    pick_strong_book_title(&chapter.book_title, current_album)
        .or_else(|| transcript_doc.and_then(|doc| non_empty_trimmed(doc.book_title.as_deref())))
        .or_else(|| non_empty_trimmed(Some(chapter.book_title.as_str())))
        .or_else(|| non_empty_trimmed(Some(current_album)))
        .unwrap_or_default()
        .to_owned()
}

fn format_default_description(album: &str, title: &str) -> String {
    match (album.trim().is_empty(), title.trim().is_empty()) {
        (false, false) => format!("{album} - {title}"),
        (false, true) => album.to_owned(),
        (true, false) => title.to_owned(),
        (true, true) => String::new(),
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn resolve_transcript_book_title<'a>(
    transcript_doc: Option<&'a TranscriptDocument>,
    matched_section: Option<&'a ChapterSection>,
) -> Option<&'a str> {
    matched_section
        .and_then(|section| non_empty_trimmed(section.entry.book_title.as_deref()))
        .or_else(|| transcript_doc.and_then(|doc| non_empty_trimmed(doc.book_title.as_deref())))
}

fn format_transcript_excerpt(
    transcript_doc: Option<&TranscriptDocument>,
    matched_section: Option<&ChapterSection>,
) -> Option<String> {
    let section = matched_section?;
    let text = section.full_text();
    let Some(book_title) = resolve_transcript_book_title(transcript_doc, Some(section)) else {
        return Some(text);
    };
    if text.starts_with(book_title) {
        Some(text)
    } else {
        Some(format!("{book_title}\n{text}"))
    }
}

const BOOK_SUBTITLE_SEPARATORS: &[&str] = &[" - ", " – ", " — ", " ‒ ", " ― ", " − ", ": ", " | "];

const TITLE_ABBREVIATIONS: &[&str] = &["prof", "phil", "arch", "teil", "band", "kap", "abs", "nr"];

const WEAK_BOOK_TITLES: &[&str] = &["unbekannt", "unbekanntes buch", "unknown", "unknown book"];

fn is_weak_book_title(title: &str) -> bool {
    let trimmed = title.trim();
    trimmed.is_empty()
        || WEAK_BOOK_TITLES.contains(&trimmed.to_lowercase().as_str())
        || crate::transcript::is_part_heading_line(trimmed)
}

fn pick_strong_book_title<'a>(primary: &'a str, secondary: &'a str) -> Option<&'a str> {
    non_empty_trimmed(Some(primary))
        .filter(|title| !is_weak_book_title(title))
        .or_else(|| non_empty_trimmed(Some(secondary)).filter(|title| !is_weak_book_title(title)))
}

fn strip_book_subtitle(title: &str) -> &str {
    let trimmed = trim_join_edges(title);
    if let Some(split_idx) = find_earliest_subtitle_separator(trimmed) {
        return trim_join_edges(&trimmed[..split_idx]);
    }
    if let Some(dot_idx) = find_sentence_subtitle_dot(trimmed) {
        return trim_join_edges(&trimmed[..dot_idx]);
    }
    trimmed
}

fn find_earliest_subtitle_separator(text: &str) -> Option<usize> {
    BOOK_SUBTITLE_SEPARATORS
        .iter()
        .filter_map(|sep| text.find(sep))
        .filter(|&idx| !trim_join_edges(&text[..idx]).is_empty())
        .min()
}

fn find_sentence_subtitle_dot(text: &str) -> Option<usize> {
    let dot_idx = text.find(". ")?;
    let before = trim_join_edges(&text[..dot_idx]);
    let last_word = before.split_whitespace().next_back()?;
    let valid_word = last_word.chars().count() >= 4
        && !last_word.contains('.')
        && !TITLE_ABBREVIATIONS.contains(&last_word.to_lowercase().as_str());
    valid_word.then_some(dot_idx)
}

fn resolve_filename_book_title<'a>(
    metadata: &'a AudioMetadata,
    defaults: &'a MetadataDefaults,
    transcript_doc: Option<&'a TranscriptDocument>,
    chapter: &'a ChapterIdentification,
    matched_section: Option<&'a ChapterSection>,
) -> Option<&'a str> {
    if let Some(explicit) = non_empty_trimmed(Some(defaults.album.as_str())) {
        return Some(explicit);
    }
    let raw = resolve_transcript_book_title(transcript_doc, matched_section)
        .or_else(|| pick_strong_book_title(&chapter.book_title, &metadata.album))
        .or_else(|| non_empty_trimmed(Some(chapter.book_title.as_str())))
        .or_else(|| non_empty_trimmed(Some(metadata.album.as_str())))?;
    non_empty_trimmed(Some(strip_book_subtitle(raw)))
}

fn resolve_filename_chapter_title<'a>(
    metadata: &'a AudioMetadata,
    chapter: &'a ChapterIdentification,
    matched_section: Option<&'a ChapterSection>,
) -> Option<&'a str> {
    matched_section
        .and_then(|section| non_empty_trimmed(Some(section.entry.canonical_title.as_str())))
        .or_else(|| non_empty_trimmed(Some(metadata.title.as_str())))
        .or_else(|| non_empty_trimmed(Some(chapter.chapter_title.as_str())))
}

fn is_join_edge_char(ch: char) -> bool {
    ch.is_whitespace() || ch == '-' || is_typographic_dash(ch)
}

fn trim_join_edges(value: &str) -> &str {
    value.trim_matches(is_join_edge_char)
}

fn normalize_for_prefix_match(text: &str) -> String {
    let normalized_dashes: String = text
        .to_lowercase()
        .chars()
        .map(|ch| if is_typographic_dash(ch) { '-' } else { ch })
        .collect();
    normalized_dashes
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn chapter_has_book_prefix(book: &str, chapter: &str) -> bool {
    let norm_book = normalize_for_prefix_match(book);
    if norm_book.is_empty() {
        return false;
    }
    let norm_chapter = normalize_for_prefix_match(chapter);
    let Some(rest) = norm_chapter.strip_prefix(&norm_book) else {
        return false;
    };
    rest.is_empty() || matches!(rest.chars().next(), Some(' ' | '-' | ':' | '|'))
}

fn compose_deterministic_filename_stem(
    book_title: Option<&str>,
    chapter_title: Option<&str>,
) -> Option<String> {
    let book = book_title.map(trim_join_edges).filter(|s| !s.is_empty());
    let chap = chapter_title.map(trim_join_edges).filter(|s| !s.is_empty());
    match (book, chap) {
        (Some(book), Some(chap)) if chapter_has_book_prefix(book, chap) => Some(chap.to_owned()),
        (Some(book), Some(chap)) => Some(format!("{book} - {chap}")),
        (Some(book), None) => Some(book.to_owned()),
        (None, Some(chap)) => Some(chap.to_owned()),
        (None, None) => None,
    }
}

fn resolve_output_filename(
    metadata: &AudioMetadata,
    defaults: &MetadataDefaults,
    transcript_doc: Option<&TranscriptDocument>,
    chapter: &ChapterIdentification,
    matched_section: Option<&ChapterSection>,
) -> Result<String, SanitizeError> {
    let book =
        resolve_filename_book_title(metadata, defaults, transcript_doc, chapter, matched_section);
    let chap = resolve_filename_chapter_title(metadata, chapter, matched_section);
    if let Some(stem) = compose_deterministic_filename_stem(book, chap)
        && let Ok(filename) = sanitize_mp3_filename(&stem)
    {
        return Ok(filename);
    }
    let fallback = if !metadata.output_filename.trim().is_empty() {
        metadata.output_filename.as_str()
    } else if !chapter.output_basename.trim().is_empty() {
        chapter.output_basename.as_str()
    } else {
        ""
    };
    sanitize_mp3_filename(fallback)
}

fn record_snap_warnings<F>(
    snap_result: &SnapResult,
    warnings: &mut Vec<PipelineWarning>,
    on_event: &mut F,
) where
    F: FnMut(PipelineEvent),
{
    for warning in &snap_result.warnings {
        record_warning(
            warnings,
            on_event,
            PipelineStage::SilenceSnapping,
            warning.to_string(),
        );
    }
    for rejected in &snap_result.rejected {
        record_warning(
            warnings,
            on_event,
            PipelineStage::SilenceSnapping,
            format_rejected_split(rejected),
        );
    }
}

fn format_rejected_split(rejected: &RejectedSplit) -> String {
    format!(
        "Split-Vorschlag #{} (Track {}, {:.3} s) verworfen: {}",
        rejected.proposal_index,
        rejected.proposal.track_index,
        rejected.proposal.llm_timestamp_sec,
        rejected.reason
    )
}

fn map_auto_validation_error(err: SnapperError) -> Result<(), PipelineError> {
    let SnapperError::PlanValidationFailed { issues } = err else {
        return Err(PipelineError::Snapper(err));
    };
    let mut low_conf = Vec::new();
    let mut has_other = false;
    for issue in &issues {
        if let PlanValidationIssue::UnverifiedLowConfidence { .. } = issue {
            low_conf.push(issue.to_string());
        } else {
            has_other = true;
        }
    }
    if has_other || low_conf.is_empty() {
        return Err(PipelineError::Snapper(SnapperError::PlanValidationFailed {
            issues,
        }));
    }
    Err(PipelineError::LowConfidenceSplitsBlocked {
        count: low_conf.len(),
        details: low_conf,
    })
}

fn format_low_confidence_details(details: &[String]) -> String {
    details
        .iter()
        .map(|line| format!("  - {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_plan_content(path: &Path, content: &str) -> Result<MergePlan, PipelineError> {
    match PlanFormat::from_path(path) {
        Some(PlanFormat::Json) => {
            MergePlan::from_json_str(content).map_err(|err| PipelineError::PlanParseFailed {
                path: path.to_path_buf(),
                reason: err.to_string(),
            })
        }
        Some(PlanFormat::Toml) => {
            MergePlan::from_toml_str(content).map_err(|err| PipelineError::PlanParseFailed {
                path: path.to_path_buf(),
                reason: err.to_string(),
            })
        }
        None => parse_plan_auto_format(path, content),
    }
}

fn parse_plan_auto_format(path: &Path, content: &str) -> Result<MergePlan, PipelineError> {
    let json_err = match MergePlan::from_json_str(content) {
        Ok(plan) => return Ok(plan),
        Err(err) => err,
    };
    match MergePlan::from_toml_str(content) {
        Ok(plan) => Ok(plan),
        Err(toml_err) => Err(PipelineError::PlanParseFailed {
            path: path.to_path_buf(),
            reason: format!("weder gültiges JSON ({json_err}) noch gültiges TOML ({toml_err})"),
        }),
    }
}

fn is_directory_target(path: &Path) -> bool {
    if path.is_dir() {
        return true;
    }
    let raw = path.to_string_lossy();
    raw.ends_with('/') || raw.ends_with(std::path::MAIN_SEPARATOR)
}

fn transcript_source_label(doc: &TranscriptDocument) -> String {
    match &doc.source {
        TranscriptSource::GoogleDoc(doc_ref) => doc_ref.original_url.clone(),
        TranscriptSource::LocalFile { path } => path.display().to_string(),
        TranscriptSource::Inline => "inline".to_owned(),
    }
}

fn track_display_label(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

fn emit_stage_started<F>(on_event: &mut F, stage: PipelineStage, message: impl Into<String>)
where
    F: FnMut(PipelineEvent),
{
    let message = message.into();
    debug!(%stage, %message, "Pipeline-Phase gestartet");
    on_event(PipelineEvent::StageStarted { stage, message });
}

fn emit_stage_completed<F>(on_event: &mut F, stage: PipelineStage, message: impl Into<String>)
where
    F: FnMut(PipelineEvent),
{
    let message = message.into();
    info!(%stage, %message, "Pipeline-Phase abgeschlossen");
    on_event(PipelineEvent::StageCompleted { stage, message });
}

fn record_warning<F>(
    warnings: &mut Vec<PipelineWarning>,
    on_event: &mut F,
    stage: PipelineStage,
    message: String,
) where
    F: FnMut(PipelineEvent),
{
    warn!(%stage, %message, "Pipeline-Warnung");
    warnings.push(PipelineWarning {
        stage,
        message: message.clone(),
    });
    on_event(PipelineEvent::Warning { stage, message });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Confidence, InternalSplit, SilenceInterval};
    use crate::transcript::ChapterKind;
    use tempfile::tempdir;

    fn sample_plan(confidence: Confidence) -> MergePlan {
        let track = TrackInfo {
            index: 1,
            path: PathBuf::from("track1.mp3"),
            duration_sec: 12.0,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(320_000),
            silence_intervals: vec![SilenceInterval::from_bounds(4.0, 5.0).expect("silence")],
        };
        let metadata = AudioMetadata {
            title: "Kapitel 58".to_owned(),
            album: "Der Antichrist".to_owned(),
            artist: "Friedrich Nietzsche".to_owned(),
            album_artist: "Friedrich Nietzsche".to_owned(),
            description: "Der Antichrist - Kapitel 58".to_owned(),
            track_number: Some(59),
            output_filename: "Kapitel 58.mp3".to_owned(),
        };
        let mut plan = MergePlan::new(vec![track], metadata, EncodingProfile::default());
        plan.internal_splits.push(InternalSplit {
            track_index: 1,
            llm_timestamp_sec: 4.5,
            snapped_timestamp_sec: 4.5,
            pause_duration_sec: 1.5,
            anchor_before: "Vorher.".to_owned(),
            anchor_after: "Nachher.".to_owned(),
            reason: "Abschnitt".to_owned(),
            confidence,
            warning: None,
        });
        plan
    }

    fn sample_chapter_entry(track_number: u32) -> ChapterEntry {
        ChapterEntry {
            toc_index: 1,
            kind: ChapterKind::Chapter(58),
            chapter_number: Some(58),
            heading: "Kapitel 58".to_owned(),
            canonical_title: "Kapitel 58".to_owned(),
            subtitle: None,
            annotation: None,
            book_title: Some("Der Antichrist".to_owned()),
            part_title: None,
            track_number,
            has_bonus_section: false,
            bonus_heading: None,
            alternative_count: 0,
        }
    }

    #[test]
    fn plan_format_detects_json_and_toml_case_insensitively() {
        assert_eq!(
            PlanFormat::from_path(Path::new("p.json")),
            Some(PlanFormat::Json)
        );
        assert_eq!(
            PlanFormat::from_path(Path::new("p.JSON")),
            Some(PlanFormat::Json)
        );
        assert_eq!(
            PlanFormat::from_path(Path::new("p.toml")),
            Some(PlanFormat::Toml)
        );
        assert_eq!(
            PlanFormat::from_path(Path::new("p.TOML")),
            Some(PlanFormat::Toml)
        );
        assert_eq!(PlanFormat::from_path(Path::new("p.plan")), None);
        assert_eq!(PlanFormat::from_path(Path::new("plan")), None);
    }

    #[test]
    fn save_and_load_merge_plan_roundtrips_json_toml_and_unknown_ext() {
        let dir = tempdir().expect("tempdir");
        let plan = sample_plan(Confidence::High);

        let json_path = dir.path().join("plan.json");
        assert_eq!(
            save_merge_plan(&plan, &json_path).expect("save json"),
            PlanFormat::Json
        );
        assert_eq!(load_merge_plan(&json_path).expect("load json"), plan);

        let toml_path = dir.path().join("plan.toml");
        assert_eq!(
            save_merge_plan(&plan, &toml_path).expect("save toml"),
            PlanFormat::Toml
        );
        assert_eq!(load_merge_plan(&toml_path).expect("load toml"), plan);

        let unknown_path = dir.path().join("plan.data");
        assert_eq!(
            save_merge_plan(&plan, &unknown_path).expect("save unknown"),
            PlanFormat::Json
        );
        assert_eq!(load_merge_plan(&unknown_path).expect("load unknown"), plan);

        let toml_unknown = dir.path().join("plan-toml.data");
        fs::write(&toml_unknown, plan.to_toml_pretty().expect("toml")).expect("write");
        assert_eq!(
            load_merge_plan(&toml_unknown).expect("load toml unknown"),
            plan
        );
    }

    #[test]
    fn load_merge_plan_reports_read_and_parse_errors() {
        let dir = tempdir().expect("tempdir");
        let missing = dir.path().join("missing.json");
        assert!(matches!(
            load_merge_plan(&missing),
            Err(PipelineError::PlanReadFailed { .. })
        ));

        let bad_json = dir.path().join("bad.json");
        fs::write(&bad_json, "{not-json").expect("write bad json");
        assert!(matches!(
            load_merge_plan(&bad_json),
            Err(PipelineError::PlanParseFailed { .. })
        ));

        let bad_unknown = dir.path().join("bad.data");
        fs::write(&bad_unknown, ":::broken:::").expect("write bad unknown");
        assert!(matches!(
            load_merge_plan(&bad_unknown),
            Err(PipelineError::PlanParseFailed { .. })
        ));
    }

    #[test]
    fn resolve_output_path_handles_dirs_files_and_traversal() {
        let dir = tempdir().expect("tempdir");
        let mut plan = sample_plan(Confidence::High);
        plan.metadata.output_filename = "../../etc/passwd".to_owned();

        let default_path = resolve_output_path(dir.path(), None, &plan).expect("default");
        assert_eq!(default_path, dir.path().join("etc-passwd.mp3"));

        let existing_dir = resolve_output_path(dir.path(), Some(dir.path()), &plan).expect("dir");
        assert_eq!(existing_dir, dir.path().join("etc-passwd.mp3"));

        let trailing_slash = dir.path().join("nested");
        let slash_path = PathBuf::from(format!("{}/", trailing_slash.display()));
        let nested_out =
            resolve_output_path(dir.path(), Some(&slash_path), &plan).expect("trailing slash");
        assert_eq!(nested_out, trailing_slash.join("etc-passwd.mp3"));

        let explicit = dir.path().join("custom.mp3");
        assert_eq!(
            resolve_output_path(dir.path(), Some(&explicit), &plan).expect("explicit"),
            explicit
        );

        assert!(matches!(
            resolve_output_path(dir.path(), Some(Path::new("")), &plan),
            Err(PipelineError::Ffmpeg(FfmpegError::InvalidOutputPath { .. }))
        ));
    }

    #[test]
    fn resolve_track_number_applies_preface_offset_and_override() {
        let section = ChapterSection {
            entry: sample_chapter_entry(59),
            body: "Text".to_owned(),
            bonus_heading: None,
            bonus_text: None,
            alternatives: Vec::new(),
        };
        let chapter = ChapterIdentification {
            book_title: "Der Antichrist".to_owned(),
            chapter_number: Some(58),
            chapter_title: "Kapitel 58".to_owned(),
            output_basename: "Der Antichrist - Kapitel 58".to_owned(),
            matched_toc_index: Some(1),
            reasoning: String::new(),
        };

        let cfg = Config::default();
        assert_eq!(
            resolve_track_number(Some(58), &cfg, &chapter, Some(&section)),
            Some(59)
        );
        assert_eq!(
            resolve_track_number(Some(62), &cfg, &chapter, Some(&section)),
            Some(62)
        );
        assert_eq!(
            resolve_track_number(None, &cfg, &chapter, Some(&section)),
            Some(59)
        );

        let mut override_cfg = Config::default();
        override_cfg.metadata_defaults.track_offset_override = 2;
        assert_eq!(
            resolve_track_number(Some(58), &override_cfg, &chapter, Some(&section)),
            Some(59)
        );
    }

    #[test]
    fn validate_plan_for_auto_export_blocks_low_confidence_and_reports_other_issues() {
        let cfg = Config::default();
        let high_plan = sample_plan(Confidence::High);
        validate_plan_for_auto_export(&high_plan, &cfg).expect("high confidence must pass");

        let low_plan = sample_plan(Confidence::Low);
        let err = validate_plan_for_auto_export(&low_plan, &cfg)
            .expect_err("low confidence must be blocked");
        assert!(matches!(
            err,
            PipelineError::LowConfidenceSplitsBlocked { count: 1, .. }
        ));
        assert!(err.to_string().contains("--export-plan"));
        assert!(err.to_string().contains("--from-plan --review"));
        assert!(err.to_string().contains("interaktiven Review"));

        let mut invalid_and_low = sample_plan(Confidence::Low);
        invalid_and_low.internal_splits[0].pause_duration_sec = 99.0;
        let other_err = validate_plan_for_auto_export(&invalid_and_low, &cfg)
            .expect_err("pause out of range must report snapper validation error");
        assert!(matches!(
            other_err,
            PipelineError::Snapper(SnapperError::PlanValidationFailed { .. })
        ));
    }

    #[test]
    fn load_pipeline_config_respects_disabled_and_custom_user_config() {
        let dir = tempdir().expect("tempdir");
        let user_cfg = dir.path().join("user.toml");
        fs::write(&user_cfg, "[llm]\nmodel = \"gemini-custom\"\n").expect("write user cfg");

        let disabled = load_pipeline_config(
            None,
            &UserConfigSource::Disabled,
            ConfigOverrides::default(),
        )
        .expect("disabled config");
        assert_eq!(disabled.llm.model, crate::config::DEFAULT_LLM_MODEL);

        let custom = load_pipeline_config(
            None,
            &UserConfigSource::Custom(user_cfg),
            ConfigOverrides::default(),
        )
        .expect("custom config");
        assert_eq!(custom.llm.model, "gemini-custom");
    }

    #[test]
    fn pipeline_stage_and_warning_display_are_readable() {
        let warning = PipelineWarning {
            stage: PipelineStage::TranscriptFetch,
            message: "Kein Transcript".to_owned(),
        };
        assert_eq!(warning.to_string(), "[Transcript] Kein Transcript");
        let expected = [
            (PipelineStage::ConfigLoading, "Konfiguration"),
            (PipelineStage::ToolCheck, "Werkzeugprüfung"),
            (PipelineStage::Discovery, "Track-Erkennung"),
            (PipelineStage::AudioInspection, "Audio-Analyse"),
            (PipelineStage::TranscriptFetch, "Transcript"),
            (PipelineStage::LlmChapterIdentification, "Kapitel-Erkennung"),
            (PipelineStage::LlmMergeAnalysis, "Merge-Analyse"),
            (PipelineStage::SilenceSnapping, "Silence-Snapping"),
            (PipelineStage::PlanBuild, "Plan-Erstellung"),
            (PipelineStage::PlanLoad, "Plan-Import"),
            (PipelineStage::Export, "FFmpeg-Export"),
        ];
        for (stage, label) in expected {
            assert_eq!(stage.to_string(), label);
        }
    }

    fn make_section(
        book_title: Option<&str>,
        heading: &str,
        canonical_title: &str,
        body: &str,
    ) -> ChapterSection {
        ChapterSection {
            entry: ChapterEntry {
                toc_index: 0,
                kind: ChapterKind::Chapter(59),
                chapter_number: Some(59),
                heading: heading.to_owned(),
                canonical_title: canonical_title.to_owned(),
                subtitle: None,
                annotation: None,
                book_title: book_title.map(str::to_owned),
                part_title: None,
                track_number: 60,
                has_bonus_section: false,
                bonus_heading: None,
                alternative_count: 0,
            },
            body: body.to_owned(),
            bonus_heading: None,
            bonus_text: None,
            alternatives: Vec::new(),
        }
    }

    fn make_doc(book_title: Option<&str>, section: ChapterSection) -> TranscriptDocument {
        TranscriptDocument {
            source: TranscriptSource::Inline,
            book_title: book_title.map(str::to_owned),
            chapters: vec![section],
            derived_track_offset: 1,
            effective_track_offset: 1,
            removed_prompt_blocks: 0,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn resolve_audio_metadata_strips_subtitle_in_filename_and_keeps_full_album() {
        let section = make_section(
            Some("Der Antichrist - Fluch auf das Christenthum"),
            "Kapitel 59",
            "Kapitel 59",
            "Text.",
        );
        let doc = make_doc(
            Some("Der Antichrist - Fluch auf das Christenthum"),
            section.clone(),
        );
        let chapter = ChapterIdentification {
            book_title: "Der Antichrist - Fluch auf das Christentum".to_owned(),
            chapter_number: Some(59),
            chapter_title: "Kapitel 59".to_owned(),
            output_basename: "der_antichrist_kapitel_59".to_owned(),
            matched_toc_index: Some(0),
            reasoning: String::new(),
        };
        let suggested = crate::llm::SuggestedMetadata {
            title: "Kapitel 59".to_owned(),
            album: "Der Antichrist – Fluch auf das Christentum".to_owned(),
            artist: "Friedrich Nietzsche".to_owned(),
            album_artist: "Friedrich Nietzsche".to_owned(),
            description: "Beschreibung".to_owned(),
            track_number: Some(59),
            output_filename: "der_antichrist_kapitel_59.mp3".to_owned(),
        };

        let cfg = Config::default();
        let metadata = resolve_audio_metadata(
            suggested.clone(),
            &cfg,
            Some(&doc),
            &chapter,
            Some(&section),
        )
        .expect("resolve metadata");

        assert_eq!(metadata.output_filename, "Der Antichrist - Kapitel 59.mp3");
        assert_eq!(
            metadata.album,
            "Der Antichrist - Fluch auf das Christenthum"
        );

        // Explizites metadata_defaults.album bleibt unverändert (auch mit Trennstrich).
        let mut override_cfg = Config::default();
        override_cfg.metadata_defaults.album = "Mein Buch - Sonderausgabe".to_owned();
        let overridden = resolve_audio_metadata(
            suggested,
            &override_cfg,
            Some(&doc),
            &chapter,
            Some(&section),
        )
        .expect("resolve overridden");
        assert_eq!(
            overridden.output_filename,
            "Mein Buch - Sonderausgabe - Kapitel 59.mp3"
        );
        assert_eq!(overridden.album, "Mein Buch - Sonderausgabe");
    }

    #[test]
    fn resolve_audio_metadata_handles_morgenroethe_parts_and_weak_titles() {
        let mut section = make_section(
            Some("Morgenröthe - Gedanken über die moralischen Vorurtheile"),
            "Vorrede - Kapitel 1",
            "Vorrede - Kapitel 1",
            "Text.",
        );
        section.entry.chapter_number = Some(1);
        section.entry.part_title = Some("Vorrede".to_owned());
        section.entry.track_number = 1;
        let doc = make_doc(
            Some("Morgenröthe - Gedanken über die moralischen Vorurtheile"),
            section.clone(),
        );
        let chapter = ChapterIdentification {
            book_title: "Vorrede".to_owned(),
            chapter_number: Some(1),
            chapter_title: "Vorrede - Kapitel 1".to_owned(),
            output_basename: "vorrede_kapitel_1".to_owned(),
            matched_toc_index: Some(0),
            reasoning: String::new(),
        };
        let suggested = crate::llm::SuggestedMetadata {
            title: "Kapitel 1".to_owned(),
            album: "Morgenröte".to_owned(),
            artist: "Friedrich Nietzsche".to_owned(),
            album_artist: "Friedrich Nietzsche".to_owned(),
            description: String::new(),
            track_number: Some(1),
            output_filename: "Vorrede - Kapitel 1.mp3".to_owned(),
        };
        let metadata = resolve_audio_metadata(
            suggested,
            &Config::default(),
            Some(&doc),
            &chapter,
            Some(&section),
        )
        .expect("morgenroethe metadata");

        assert_eq!(
            metadata.output_filename,
            "Morgenröthe - Vorrede - Kapitel 1.mp3"
        );
        assert_eq!(metadata.title, "Vorrede - Kapitel 1");
        assert_eq!(
            metadata.album,
            "Morgenröthe - Gedanken über die moralischen Vorurtheile"
        );
        assert_eq!(
            metadata.description,
            "Morgenröthe - Gedanken über die moralischen Vorurtheile - Vorrede - Kapitel 1"
        );
    }

    #[test]
    fn strip_book_subtitle_handles_separators_dots_and_abbreviations() {
        assert_eq!(
            strip_book_subtitle("Morgenröthe - Gedanken über die moralischen Vorurtheile"),
            "Morgenröthe"
        );
        assert_eq!(
            strip_book_subtitle("Der Antichrist – Fluch auf das Christenthum"),
            "Der Antichrist"
        );
        assert_eq!(
            strip_book_subtitle("Also sprach Zarathustra: Ein Buch für Alle"),
            "Also sprach Zarathustra"
        );
        assert_eq!(
            strip_book_subtitle("Morgenröthe. Gedanken über die moralischen Vorurtheile"),
            "Morgenröthe"
        );
        assert_eq!(strip_book_subtitle("Götzen-Dämmerung"), "Götzen-Dämmerung");
        assert_eq!(
            strip_book_subtitle("Dr. Jekyll und Mr. Hyde"),
            "Dr. Jekyll und Mr. Hyde"
        );
        assert_eq!(strip_book_subtitle("Prof. Unrat"), "Prof. Unrat");
        assert_eq!(strip_book_subtitle("St. Elmo - Ein Roman"), "St. Elmo");
    }

    #[test]
    fn resolve_output_filename_handles_doc_fallback_and_audio_only() {
        let defaults_empty = MetadataDefaults::default();
        let defaults_album = MetadataDefaults {
            album: "Konfiguriertes Album - Extra".to_owned(),
            ..MetadataDefaults::default()
        };

        // Fallback auf transcript_doc.book_title, wenn section.entry.book_title fehlt (z. B. Vorwort).
        let preface = make_section(None, "Vorwort", "Vorwort", "Einleitung.");
        let doc = make_doc(
            Some("Der Antichrist - Fluch auf das Christenthum"),
            preface.clone(),
        );
        let chapter_empty = ChapterIdentification {
            book_title: "Falsch".to_owned(),
            chapter_number: None,
            chapter_title: "Vorwort".to_owned(),
            output_basename: "vorwort_snake".to_owned(),
            matched_toc_index: Some(0),
            reasoning: String::new(),
        };
        let meta = AudioMetadata {
            title: "Vorwort".to_owned(),
            output_filename: "vorwort_snake.mp3".to_owned(),
            ..AudioMetadata::default()
        };
        assert_eq!(
            resolve_output_filename(
                &meta,
                &defaults_empty,
                Some(&doc),
                &chapter_empty,
                Some(&preface)
            )
            .expect("doc fallback"),
            "Der Antichrist - Vorwort.mp3"
        );
        assert_eq!(
            resolve_output_filename(
                &meta,
                &defaults_album,
                Some(&doc),
                &chapter_empty,
                Some(&preface)
            )
            .expect("explicit album stays unchanged"),
            "Konfiguriertes Album - Extra - Vorwort.mp3"
        );

        // Audio-Only ohne metadata_defaults.album: nutzt chapter.book_title (ohne Untertitel).
        let audio_chapter = ChapterIdentification {
            book_title: "Der Antichrist – Fluch".to_owned(),
            chapter_number: Some(59),
            chapter_title: "Kapitel 59".to_owned(),
            output_basename: "der_antichrist_59".to_owned(),
            matched_toc_index: None,
            reasoning: String::new(),
        };
        let audio_meta = AudioMetadata {
            title: "Kapitel 59".to_owned(),
            output_filename: "der_antichrist_59.mp3".to_owned(),
            ..AudioMetadata::default()
        };
        assert_eq!(
            resolve_output_filename(&audio_meta, &defaults_empty, None, &audio_chapter, None)
                .expect("audio-only without default"),
            "Der Antichrist - Kapitel 59.mp3"
        );
    }

    #[test]
    fn resolve_output_filename_prefers_album_over_weak_chapter_book_title() {
        let defaults_empty = MetadataDefaults::default();
        let weak_chapter = ChapterIdentification {
            book_title: "Vorrede".to_owned(),
            chapter_number: Some(1),
            chapter_title: "Vorrede - Kapitel 1".to_owned(),
            output_basename: "vorrede_1".to_owned(),
            matched_toc_index: None,
            reasoning: String::new(),
        };
        let weak_meta = AudioMetadata {
            title: "Vorrede - Kapitel 1".to_owned(),
            album: "Morgenröthe - Gedanken".to_owned(),
            ..AudioMetadata::default()
        };
        assert_eq!(
            resolve_output_filename(&weak_meta, &defaults_empty, None, &weak_chapter, None)
                .expect("weak book title fallback"),
            "Morgenröthe - Vorrede - Kapitel 1.mp3"
        );
    }

    #[test]
    fn match_section_and_track_number_disambiguate_multipart_chapters() {
        let mut vorrede = make_section(
            Some("Morgenröthe - Gedanken über die moralischen Vorurtheile"),
            "Vorrede - Kapitel 1",
            "Vorrede - Kapitel 1",
            "V.",
        );
        vorrede.entry.toc_index = 0;
        vorrede.entry.chapter_number = Some(1);
        vorrede.entry.part_title = Some("Vorrede".to_owned());
        vorrede.entry.track_number = 1;

        let mut buch1 = make_section(
            Some("Morgenröthe - Gedanken über die moralischen Vorurtheile"),
            "Buch 1 - Kapitel 1",
            "Buch 1 - Kapitel 1",
            "B1.",
        );
        buch1.entry.toc_index = 1;
        buch1.entry.chapter_number = Some(1);
        buch1.entry.part_title = Some("Buch 1".to_owned());
        buch1.entry.track_number = 6;

        let doc = TranscriptDocument {
            source: TranscriptSource::Inline,
            book_title: Some("Morgenröthe - Gedanken über die moralischen Vorurtheile".to_owned()),
            chapters: vec![vorrede, buch1.clone()],
            derived_track_offset: 0,
            effective_track_offset: 0,
            removed_prompt_blocks: 0,
            warnings: Vec::new(),
        };
        let chapter = ChapterIdentification {
            book_title: "Morgenröthe".to_owned(),
            chapter_number: Some(1),
            chapter_title: "Buch 1 – Kapitel 1".to_owned(),
            output_basename: "Morgenröthe - Buch 1 - Kapitel 1".to_owned(),
            matched_toc_index: None,
            reasoning: String::new(),
        };
        let mut warnings = Vec::new();
        let matched = match_transcript_section(Some(&doc), &chapter, &mut warnings, &mut |_| {})
            .expect("must match Buch 1");
        assert_eq!(matched.entry.toc_index, 1);
        assert_eq!(
            resolve_track_number(Some(1), &Config::default(), &chapter, Some(&buch1)),
            Some(6)
        );
    }

    #[test]
    fn resolve_output_filename_deduplicates_prefix_and_uses_fallbacks() {
        let defaults_empty = MetadataDefaults::default();

        // Vermeidung doppelter Buchtitel-Präfixe, aber kein False-Positive bei Wortanfängen.
        assert_eq!(
            compose_deterministic_filename_stem(
                Some("Der Antichrist"),
                Some("Der Antichrist – Kapitel 59")
            )
            .as_deref(),
            Some("Der Antichrist – Kapitel 59")
        );
        assert_eq!(
            compose_deterministic_filename_stem(Some("Test"), Some("Testament")).as_deref(),
            Some("Test - Testament")
        );

        // Fallback auf output_filename / output_basename, wenn weder Buch- noch Kapiteltitel da ist.
        let blank_chapter = ChapterIdentification {
            book_title: "  ".to_owned(),
            chapter_number: None,
            chapter_title: "  ".to_owned(),
            output_basename: "Fallback Basename".to_owned(),
            matched_toc_index: None,
            reasoning: String::new(),
        };
        let blank_meta = AudioMetadata {
            output_filename: "Fallback Datei.mp3".to_owned(),
            ..AudioMetadata::default()
        };
        assert_eq!(
            resolve_output_filename(&blank_meta, &defaults_empty, None, &blank_chapter, None)
                .expect("output_filename fallback"),
            "Fallback Datei.mp3"
        );
        let blank_meta_no_file = AudioMetadata::default();
        assert_eq!(
            resolve_output_filename(
                &blank_meta_no_file,
                &defaults_empty,
                None,
                &blank_chapter,
                None
            )
            .expect("output_basename fallback"),
            "Fallback Basename.mp3"
        );
    }

    #[test]
    fn format_transcript_excerpt_prepends_book_title_only_when_missing() {
        let plain = make_section(
            Some("Der Antichrist - Fluch auf das Christenthum"),
            "Kapitel 59",
            "Kapitel 59",
            "Inhalt.",
        );
        let doc_plain = make_doc(
            Some("Der Antichrist - Fluch auf das Christenthum"),
            plain.clone(),
        );
        let excerpt_plain =
            format_transcript_excerpt(Some(&doc_plain), Some(&plain)).expect("plain excerpt");
        assert!(
            excerpt_plain.starts_with("Der Antichrist - Fluch auf das Christenthum\nKapitel 59\n")
        );

        let combined = make_section(
            Some("Der Antichrist - Fluch auf das Christenthum"),
            "Der Antichrist - Fluch auf das Christenthum - Kapitel 25",
            "Kapitel 25",
            "Inhalt.",
        );
        let doc_combined = make_doc(
            Some("Der Antichrist - Fluch auf das Christenthum"),
            combined.clone(),
        );
        let excerpt_combined = format_transcript_excerpt(Some(&doc_combined), Some(&combined))
            .expect("combined excerpt");
        assert_eq!(
            excerpt_combined
                .matches("Der Antichrist - Fluch auf das Christenthum")
                .count(),
            1
        );
        assert_eq!(format_transcript_excerpt(Some(&doc_combined), None), None);
    }
}

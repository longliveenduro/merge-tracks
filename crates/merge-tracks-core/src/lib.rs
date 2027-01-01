//! Kernbibliothek für `merge-tracks`.
//!
//! Enthält die gemeinsame Domänen- und Pipeline-Logik für CLI und GUI
//! (Konfiguration, Track-Discovery, Transcript-Parsing, Audio-Analyse,
//! Silence-Snapping, LLM-Integration und `ffmpeg`-Export).

pub mod audio;
pub mod config;
pub mod discovery;
pub mod ffmpeg;
pub mod google_docs_api;
pub mod google_oauth;
pub mod keyring;
pub mod last_inputs;
pub mod llm;
pub mod logging;
pub mod model;
pub mod pipeline;
pub mod preview;
pub mod sanitize;
pub mod snapper;
pub mod transcript;
pub mod user_config;

pub use audio::{
    AudioError, AudioFormatReport, AudioProbe, AudioToolchainInfo, AudioTools, DEFAULT_FFMPEG_BIN,
    DEFAULT_FFPROBE_BIN, InspectedTrack, REQUIRED_MP3_ENCODER, TrackInspectionResult,
    check_audio_tools, detect_silence, detect_silence_with_duration, format_silencedetect_filter,
    has_audio_encoder, inspect_track, inspect_tracks, parse_ffprobe_json,
    parse_silencedetect_output, probe_audio,
};
pub use config::{
    Config, ConfigError, ConfigOverrides, DEFAULT_LLM_MODEL, LlmConfig, LlmOverrides, PromptContext,
};
pub use discovery::{
    DiscoveredTrack, DiscoveryError, DiscoveryResult, DiscoveryWarning, discover_cover,
    discover_directory, parse_track_filename,
};
pub use ffmpeg::{
    DEFAULT_AUDIO_ENCODER, DEFAULT_FILTER_SCRIPT_THRESHOLD_BYTES, ExportOptions, ExportProgress,
    ExportResult, FfmpegCommandSpec, FfmpegError, FilterGraph, ProgressParser,
    build_ffmpeg_command, build_filter_graph, export_merge_plan, export_merge_plan_with_progress,
    parse_progress_output, resolve_plan_output_path,
};
pub use google_docs_api::{GOOGLE_DOCS_API_JSON_SIZE_FACTOR, extract_text_from_google_docs_json};
pub use google_oauth::{
    AuthorizationCallback, DEFAULT_OAUTH_CALLBACK_TIMEOUT_SECS, DEFAULT_OAUTH_HTTP_TIMEOUT_SECS,
    DEFAULT_TOKEN_EXPIRY_LEEWAY_SECS, GOOGLE_DOCS_API_BASE_URL, GOOGLE_DOCS_READONLY_SCOPE,
    GOOGLE_DRIVE_EXPORT_BASE_URL, GOOGLE_DRIVE_READONLY_SCOPE, GOOGLE_OAUTH_AUTH_URL,
    GOOGLE_OAUTH_CLIENT_ID_ENV, GOOGLE_OAUTH_CLIENT_SECRET_ENV, GOOGLE_OAUTH_REVOKE_URL,
    GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION, GOOGLE_OAUTH_TOKEN_URL, GoogleOAuthClientCredentials,
    GoogleOAuthEndpoints, GoogleOAuthError, GoogleOAuthLoginOptions, GoogleOAuthScope,
    GoogleOAuthStore, GoogleOAuthTokenSummary, InMemoryGoogleOAuthStore,
    LoopbackAuthorizationSession, PkcePair, StoredGoogleOAuth, build_docs_api_url,
    build_drive_export_url, complete_loopback_login, complete_loopback_login_with_options,
    current_unix_secs, exchange_authorization_code, exchange_authorization_code_with_scope,
    generate_oauth_state, probe_google_oauth_availability,
    read_env_google_oauth_client_credentials, refresh_access_token, resolve_valid_access_token,
    revoke_google_oauth_token,
};
pub use keyring::{
    ApiKeyResolutionError, ApiKeySource, ApiKeyStore, GEMINI_API_KEY_ACCOUNT, GEMINI_API_KEY_LABEL,
    GOOGLE_OAUTH_ACCOUNT, GOOGLE_OAUTH_LABEL, InMemoryApiKeyStore, KEYRING_APPLICATION,
    KEYRING_SCHEMA, KeyringAvailability, KeyringError, ResolvedApiKey, SimulatedKeyringFailure,
    SystemKeyring, gemini_attributes, google_oauth_attributes, probe_keyring_availability,
    read_env_api_key, resolve_gemini_api_key,
};
pub use last_inputs::{
    LAST_INPUTS_FILENAME, LastInputs, default_last_inputs_path, load_last_inputs, save_last_inputs,
};
pub use llm::{
    AnalysisRequest, ApiKey, AudioInput, ChapterIdentification, DEFAULT_AUDIO_MIME_TYPE,
    DEFAULT_GEMINI_API_BASE_URL, DEFAULT_GEMINI_MODEL, GEMINI_API_KEY_ENV, GEMINI_API_VERSION,
    GeminiAnalyzer, GeminiConfig, LlmAnalyzer, LlmError, MockLlmAnalyzer, RawMergeSuggestion,
    SuggestedMetadata, chapter_identification_response_schema,
    format_silence_candidates_for_prompt, format_toc_entries_for_prompt,
    format_track_list_for_prompt, merge_suggestion_response_schema,
};
pub use logging::{
    LOG_FILE_ONLY_TARGET, console_log_filter, default_log_path, log_file_layer, redact_log_text,
    start_log_session,
};
pub use model::{
    AudioMetadata, BetweenTrackPause, Confidence, EncodingProfile, InternalSplit,
    MERGE_PLAN_SCHEMA_VERSION, MergePlan, ModelError, SilenceInterval, TrackInfo,
    format_pause_with_original,
};
pub use pipeline::{
    AnalysisOutcome, AnalyzeRequest, PipelineError, PipelineEvent, PipelineStage, PipelineWarning,
    PlanFormat, RunExportRequest, TranscriptInput, UserConfigSource, analyze_and_build_plan,
    analyze_and_build_plan_with_oauth, analyze_with_config, analyze_with_config_with_oauth,
    export_validated_plan, load_merge_plan, load_pipeline_config, prepare_plan_export,
    resolve_output_path, save_merge_plan, validate_plan_for_auto_export,
};
pub use preview::{
    DEFAULT_PREVIEW_WINDOW_SEC, PreviewClip, PreviewOptions, PreviewSpec, PreviewTarget,
    build_preview_spec, render_preview_clip,
};
pub use sanitize::{
    MAX_FILENAME_BYTES, SanitizeError, is_safe_filename, safe_output_path, sanitize_filename,
    sanitize_mp3_filename,
};
pub use snapper::{
    DEFAULT_DISTANCE_WEIGHT, DEFAULT_DURATION_SATURATION_SEC, DEFAULT_DURATION_WEIGHT,
    DEFAULT_HIGH_CONFIDENCE_MAX_DRIFT_SEC, DEFAULT_HIGH_CONFIDENCE_MIN_SILENCE_SEC,
    DEFAULT_MIN_EDGE_DISTANCE_SEC, DEFAULT_MIN_SPLIT_DISTANCE_SEC, PlanValidationIssue,
    RejectedSplit, SnapMatch, SnapResult, SnapWarning, SnapperConfig, SnapperError, SplitProposal,
    SplitRejectionReason, SplitValidationMode, apply_to_merge_plan, find_best_silence_match,
    normalize_between_track_pauses, snap_proposals, validate_merge_plan_splits,
};
pub use transcript::{
    ChapterAlternative, ChapterEntry, ChapterKind, ChapterSection, DEFAULT_BONUS_HEADINGS,
    DEFAULT_HTTP_TIMEOUT_SECS, DEFAULT_MAX_REDIRECTS, DEFAULT_MAX_TRANSCRIPT_BYTES, FetchOptions,
    GOOGLE_DOCS_HOST, GoogleDocAuth, GoogleDocRef, RawTranscript, SUPPORTED_LOCAL_EXTENSIONS,
    TranscriptDocument, TranscriptError, TranscriptParseOptions, TranscriptSource,
    TranscriptSourceSpec, TranscriptWarning, classify_transcript_source,
    fetch_and_parse_transcript, fetch_and_parse_transcript_with_oauth, fetch_google_doc,
    fetch_google_doc_with_oauth, fetch_transcript, fetch_transcript_with_oauth, is_google_doc_url,
    load_local_transcript, load_local_transcript_with_limit, normalize_transcript_text,
    parse_google_doc_url, parse_transcript, parse_transcript_str, strip_prompt_blocks,
};

pub use user_config::{
    reset_user_pause_policy, save_user_llm_model, save_user_pause_policy, save_user_prompt_template,
};

/// Anwendungsname für CLI, GUI und Logging.
pub const APP_NAME: &str = "merge-tracks";

/// Aktuelle Crate-Version aus `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Basis-Fehlertyp der Kernbibliothek.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// Fehler bei der Audio-Werkzeugprüfung, `ffprobe`-Inspektion oder Stille-Erkennung.
    #[error(transparent)]
    Audio(#[from] audio::AudioError),

    /// Fehler beim Laden, Validieren oder Rendern der Konfiguration.
    #[error(transparent)]
    Config(#[from] config::ConfigError),

    /// Fehler bei der Track- oder Cover-Erkennung.
    #[error(transparent)]
    Discovery(#[from] discovery::DiscoveryError),

    /// Fehler beim Erstellen des `ffmpeg`-Filter-Graphs oder beim Audio-Export.
    #[error(transparent)]
    Ffmpeg(#[from] ffmpeg::FfmpegError),

    /// Fehler bei Google-Docs-OAuth2-Anmeldung, Token-Refresh oder Widerruf.
    #[error(transparent)]
    GoogleOAuth(#[from] google_oauth::GoogleOAuthError),

    /// Fehler beim Zugriff auf den System-Keyring.
    #[error(transparent)]
    Keyring(#[from] keyring::KeyringError),

    /// Fehler bei der multimodalen LLM-Analyse oder der Provider-API.
    #[error(transparent)]
    Llm(#[from] llm::LlmError),

    /// Fehler beim Parsen, Serialisieren oder Validieren eines `MergePlan`.
    #[error(transparent)]
    Model(#[from] model::ModelError),

    /// Fehler in der End-to-End-Orchestrierungs-Pipeline.
    #[error(transparent)]
    Pipeline(#[from] pipeline::PipelineError),

    /// Fehler bei der Bereinigung eines Zieldateinamens.
    #[error(transparent)]
    Sanitize(#[from] sanitize::SanitizeError),

    /// Fehler beim Einrasten oder Validieren interner Schnitt- und Pausenpunkte.
    #[error(transparent)]
    Snapper(#[from] snapper::SnapperError),

    /// Fehler beim Abrufen, Bereinigen oder Parsen eines Transcripts.
    #[error(transparent)]
    Transcript(#[from] transcript::TranscriptError),

    /// Platzhalterfehler für noch nicht umgesetzte Module.
    #[error("Funktion noch nicht implementiert: {0}")]
    NotImplemented(&'static str),
}

/// Gibt den formatierten Anwendungsbanner zurück.
#[must_use]
pub fn app_banner() -> String {
    format!("{APP_NAME} v{VERSION}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_are_populated() {
        assert_eq!(APP_NAME, "merge-tracks");
        assert!(!VERSION.is_empty());
    }

    #[test]
    fn app_banner_contains_name_and_version() {
        assert_eq!(app_banner(), format!("merge-tracks v{VERSION}"));
    }

    #[test]
    fn not_implemented_error_formats_message() {
        let err = CoreError::NotImplemented("pipeline");
        assert_eq!(
            err.to_string(),
            "Funktion noch nicht implementiert: pipeline"
        );
    }

    #[test]
    fn audio_error_converts_into_core_error() {
        let audio_err = AudioError::NoAudioStream;
        let expected = audio_err.to_string();
        let core_err = CoreError::from(audio_err);
        assert!(matches!(core_err, CoreError::Audio(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn config_error_converts_into_core_error() {
        let config_err = ConfigError::EmptyPlaceholder;
        let expected = config_err.to_string();
        let core_err = CoreError::from(config_err);
        assert!(matches!(core_err, CoreError::Config(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn discovery_error_converts_into_core_error() {
        let discovery_err = DiscoveryError::NoTracksFound {
            dir: std::path::PathBuf::from("audio"),
        };
        let expected = discovery_err.to_string();
        let core_err = CoreError::from(discovery_err);
        assert!(matches!(core_err, CoreError::Discovery(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn ffmpeg_error_converts_into_core_error() {
        let ffmpeg_err = FfmpegError::NoTracks;
        let expected = ffmpeg_err.to_string();
        let core_err = CoreError::from(ffmpeg_err);
        assert!(matches!(core_err, CoreError::Ffmpeg(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn google_oauth_error_converts_into_core_error() {
        let oauth_err = GoogleOAuthError::StateMismatch;
        let expected = oauth_err.to_string();
        let core_err = CoreError::from(oauth_err);
        assert!(matches!(core_err, CoreError::GoogleOAuth(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn keyring_error_converts_into_core_error() {
        let keyring_err = KeyringError::Dismissed;
        let expected = keyring_err.to_string();
        let core_err = CoreError::from(keyring_err);
        assert!(matches!(core_err, CoreError::Keyring(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn llm_error_converts_into_core_error() {
        let llm_err = LlmError::MissingApiKey {
            env_var: GEMINI_API_KEY_ENV,
        };
        let expected = llm_err.to_string();
        let core_err = CoreError::from(llm_err);
        assert!(matches!(core_err, CoreError::Llm(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn model_error_converts_into_core_error() {
        let model_err = ModelError::UnsupportedSchemaVersion {
            found: 99,
            supported: MERGE_PLAN_SCHEMA_VERSION,
        };
        let expected = model_err.to_string();
        let core_err = CoreError::from(model_err);
        assert!(matches!(core_err, CoreError::Model(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn pipeline_error_converts_into_core_error() {
        let pipeline_err = PipelineError::LowConfidenceSplitsBlocked {
            count: 1,
            details: vec!["Track 1".to_owned()],
        };
        let expected = pipeline_err.to_string();
        let core_err = CoreError::from(pipeline_err);
        assert!(matches!(core_err, CoreError::Pipeline(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn sanitize_error_converts_into_core_error() {
        let sanitize_err = SanitizeError::EmptyFilename;
        let expected = sanitize_err.to_string();
        let core_err = CoreError::from(sanitize_err);
        assert!(matches!(core_err, CoreError::Sanitize(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn snapper_error_converts_into_core_error() {
        let snapper_err = SnapperError::InvalidConfig {
            field: "snap_window_sec",
            reason: "negativ".to_owned(),
        };
        let expected = snapper_err.to_string();
        let core_err = CoreError::from(snapper_err);
        assert!(matches!(core_err, CoreError::Snapper(_)));
        assert_eq!(core_err.to_string(), expected);
    }

    #[test]
    fn transcript_error_converts_into_core_error() {
        let transcript_err = TranscriptError::EmptyTranscript;
        let expected = transcript_err.to_string();
        let core_err = CoreError::from(transcript_err);
        assert!(matches!(core_err, CoreError::Transcript(_)));
        assert_eq!(core_err.to_string(), expected);
    }
}

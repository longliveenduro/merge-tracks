//! Asynchroner Hintergrund-Worker für nicht-blockierende Analyse und Export.
//!
//! [`WorkerEngine`] führt `merge-tracks-core`-Futures auf einer eigenen
//! Tokio-Runtime per `spawn` aus, sodass [`WorkerInput::Cancel`] den laufenden
//! Task sofort via `JoinHandle::abort` beenden kann. Kindprozesse (`ffmpeg`,
//! `ffprobe`) werden durch `kill_on_drop(true)` gestoppt; hochgeladene
//! Gemini-Dateien bereinigt der `Drop`-Guard in `GeminiAnalyzer`.

use std::fmt;
use std::sync::Arc;

use merge_tracks_core::{
    AnalysisOutcome, AnalyzeRequest, ApiKey, ApiKeyStore, Config, ExportResult, GeminiAnalyzer,
    GeminiConfig, GoogleDocAuth, GoogleOAuthStore, KeyringAvailability, KeyringError, LlmAnalyzer,
    MergePlan, PipelineEvent, PreviewClip, PreviewOptions, PreviewTarget, RunExportRequest,
    SystemKeyring, analyze_with_config_with_oauth, export_validated_plan,
    probe_keyring_availability, render_preview_clip,
};
use relm4::{ComponentSender, Worker};
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinHandle;
use tracing::{debug, info};

use crate::review_state::PreviewKey;
use crate::state::{AnalysisApiKeyInput, format_pipeline_error};

/// Vollständig parametrisierter Analyse-Auftrag für den Hintergrund-Worker.
pub struct AnalysisJob {
    /// Eindeutige Job-ID zum Filtern verspäteter Events nach einem Abbruch.
    pub job_id: u64,
    /// Effektive, validierte Konfiguration.
    pub config: Config,
    /// Vorbereiteter Analyse-Request.
    pub request: AnalyzeRequest,
    /// Direkt gesetzter API-Key oder Auftrag zum Laden aus dem System-Keyring.
    pub api_key: AnalysisApiKeyInput,
}

impl fmt::Debug for AnalysisJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnalysisJob")
            .field("job_id", &self.job_id)
            .field("model", &self.config.llm.model)
            .field("audio_dir", &self.request.audio_dir)
            .field("api_key", &self.api_key)
            .finish()
    }
}

/// Vollständig parametrisierter Export-Auftrag für den Hintergrund-Worker.
#[derive(Debug)]
pub struct ExportJob {
    /// Eindeutige Job-ID zum Filtern verspäteter Events nach einem Abbruch.
    pub job_id: u64,
    /// Validierter Export-Request.
    pub request: RunExportRequest,
}

/// Auftrag zum Rendern einer temporären `±3 s`-Audio-Vorschau.
#[derive(Debug)]
pub struct PreviewJob {
    /// Eindeutige Anfrage-ID zum Verwerfen veralteter Ergebnisse.
    pub request_id: u64,
    /// Zugehöriger Schlüssel im Review-Editor.
    pub key: PreviewKey,
    /// Schnappschuss des aktuellen `MergePlan`.
    pub plan: MergePlan,
    /// Gewähltes Vorschau-Ziel (interner Split oder Track-Grenze).
    pub target: PreviewTarget,
    /// Laufzeitoptionen für die Vorschau.
    pub options: PreviewOptions,
}

/// Eingaben an den asynchronen Hintergrund-Worker.
#[derive(Debug)]
pub enum WorkerInput {
    /// Startet eine neue Analyse-Pipeline.
    StartAnalysis(Box<AnalysisJob>),
    /// Startet einen `ffmpeg`-Audio-Export.
    StartExport(Box<ExportJob>),
    /// Bricht den aktuell laufenden Task sofort ab.
    Cancel,
    /// Rendert eine temporäre Audio-Vorschau (bricht eine vorherige Vorschau ab).
    RenderPreview(Box<PreviewJob>),
    /// Bricht das laufende Vorschau-Rendering ab.
    CancelPreview,
    /// Prüft passiv den Status des System-Keyrings (ohne Entsperr-Dialog).
    CheckKeyring,
    /// Speichert den übergebenen API-Key im System-Keyring.
    SaveApiKeyToKeyring(ApiKey),
    /// Löscht den gespeicherten API-Key aus dem System-Keyring.
    DeleteApiKeyFromKeyring,
}

/// Rückmeldungen des Hintergrund-Workers an die Relm4-GUI.
#[derive(Debug)]
pub enum WorkerOutput {
    /// Laufendes Fortschritts- oder Warnungsereignis aus `merge-tracks-core`.
    PipelineEvent {
        /// Zugehörige Job-ID.
        job_id: u64,
        /// Ursprüngliches Pipeline-Event.
        event: PipelineEvent,
    },
    /// Analyse wurde erfolgreich abgeschlossen.
    AnalysisCompleted {
        /// Zugehörige Job-ID.
        job_id: u64,
        /// Vollständiges Analyse-Ergebnis.
        outcome: Box<AnalysisOutcome>,
    },
    /// Export wurde erfolgreich abgeschlossen.
    ExportCompleted {
        /// Zugehörige Job-ID.
        job_id: u64,
        /// Ergebnis inkl. Zielpfad.
        result: ExportResult,
    },
    /// Laufender Auftrag wurde auf Wunsch abgebrochen.
    Cancelled {
        /// Abgebrochene Job-ID.
        job_id: u64,
    },
    /// Auftrag schlug mit verständlicher Fehlermeldung fehl.
    Failed {
        /// Betroffene Job-ID.
        job_id: u64,
        /// Kurzer deutscher Fehlertitel.
        title: String,
        /// Ausführliche Fehlerbeschreibung inkl. Lösungshinweis.
        detail: String,
    },
    /// Ergebnis der passiven Keyring-Statusprüfung.
    KeyringChecked(KeyringAvailability),
    /// API-Key wurde erfolgreich im System-Keyring gespeichert.
    KeyringSaved,
    /// Löschvorgang im System-Keyring wurde abgeschlossen.
    KeyringDeleted {
        /// Gibt an, ob ein vorhandener Eintrag entfernt wurde.
        removed: bool,
    },
    /// Eine Keyring-Schreib- oder Löschoperation schlug fehl.
    KeyringFailed {
        /// Kurzer deutscher Fehlertitel.
        title: String,
        /// Ausführliche Fehlerbeschreibung.
        detail: String,
        /// Optional aktualisierter Keyring-Verfügbarkeitsstatus.
        availability: Option<KeyringAvailability>,
    },
    /// Eine temporäre Audio-Vorschau wurde fertig gerendert.
    PreviewReady {
        /// Zugehörige Anfrage-ID.
        request_id: u64,
        /// Zugehöriger Schlüssel im Review-Editor.
        key: PreviewKey,
        /// Temporärer Vorschau-Clip (WAV).
        clip: Box<PreviewClip>,
    },
    /// Das Rendern der Audio-Vorschau schlug fehl.
    PreviewFailed {
        /// Zugehörige Anfrage-ID.
        request_id: u64,
        /// Verständliche Fehlerbeschreibung.
        detail: String,
    },
}

struct ActiveTask {
    job_id: u64,
    handle: JoinHandle<()>,
}

/// Display-unabhängige Laufzeit-Engine für [`PipelineWorker`].
pub struct WorkerEngine {
    runtime: Runtime,
    active_task: Option<ActiveTask>,
    active_preview_task: Option<ActiveTask>,
    analyzer_override: Option<Arc<dyn LlmAnalyzer>>,
    api_key_store: Arc<dyn ApiKeyStore>,
    google_oauth_store: Arc<dyn GoogleOAuthStore>,
}

impl fmt::Debug for WorkerEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerEngine")
            .field("has_active_task", &self.active_task.is_some())
            .field("has_active_preview", &self.active_preview_task.is_some())
            .field("has_analyzer_override", &self.analyzer_override.is_some())
            .field("api_key_store", &self.api_key_store)
            .field("google_oauth_store", &self.google_oauth_store)
            .finish()
    }
}

impl WorkerEngine {
    /// Erstellt eine neue Engine mit dedizierter Tokio-Runtime und [`SystemKeyring`].
    pub fn new(analyzer_override: Option<Arc<dyn LlmAnalyzer>>) -> Self {
        Self::with_api_key_store(analyzer_override, Arc::new(SystemKeyring::new()))
    }

    /// Erstellt eine Engine mit explizitem [`ApiKeyStore`] (z. B. für headless Tests).
    pub fn with_api_key_store(
        analyzer_override: Option<Arc<dyn LlmAnalyzer>>,
        api_key_store: Arc<dyn ApiKeyStore>,
    ) -> Self {
        Self::with_stores(
            analyzer_override,
            api_key_store,
            Arc::new(SystemKeyring::new()),
        )
    }

    /// Erstellt eine Engine mit expliziten Stores für API-Key und Google-OAuth2-Tokens.
    pub fn with_stores(
        analyzer_override: Option<Arc<dyn LlmAnalyzer>>,
        api_key_store: Arc<dyn ApiKeyStore>,
        google_oauth_store: Arc<dyn GoogleOAuthStore>,
    ) -> Self {
        let runtime = build_tokio_runtime();
        Self {
            runtime,
            active_task: None,
            active_preview_task: None,
            analyzer_override,
            api_key_store,
            google_oauth_store,
        }
    }

    /// Verarbeitet eine [`WorkerInput`]-Nachricht nicht-blockierend.
    pub fn handle_input<F>(&mut self, input: WorkerInput, emit: F)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        let emit = Arc::new(emit);
        match input {
            WorkerInput::StartAnalysis(job) => self.start_analysis(*job, emit),
            WorkerInput::StartExport(job) => self.start_export(*job, emit),
            WorkerInput::Cancel => self.cancel_active(emit),
            WorkerInput::RenderPreview(job) => self.start_preview(*job, emit),
            WorkerInput::CancelPreview => self.cancel_preview(),
            other => self.handle_keyring_input(other, emit),
        }
    }

    fn handle_keyring_input<F>(&self, input: WorkerInput, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        match input {
            WorkerInput::CheckKeyring => self.spawn_check_keyring(emit),
            WorkerInput::SaveApiKeyToKeyring(key) => self.spawn_save_keyring(key, emit),
            WorkerInput::DeleteApiKeyFromKeyring => self.spawn_delete_keyring(emit),
            _ => {}
        }
    }

    fn start_analysis<F>(&mut self, job: AnalysisJob, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        self.abort_existing_silently();
        let job_id = job.job_id;
        let analyzer_override = self.analyzer_override.clone();
        let api_key_store = Arc::clone(&self.api_key_store);
        let google_oauth_store = Arc::clone(&self.google_oauth_store);
        info!(job_id, model = %job.config.llm.model, "Starte Analyse-Task");
        let handle = self.runtime.spawn(async move {
            run_analysis_task(
                job,
                analyzer_override,
                api_key_store,
                google_oauth_store,
                emit,
            )
            .await;
        });
        self.active_task = Some(ActiveTask { job_id, handle });
    }

    fn spawn_check_keyring<F>(&self, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        let store = Arc::clone(&self.api_key_store);
        self.runtime.spawn(async move {
            let availability = probe_keyring_availability(store.as_ref()).await;
            emit(WorkerOutput::KeyringChecked(availability));
        });
    }

    fn spawn_save_keyring<F>(&self, api_key: ApiKey, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        let store = Arc::clone(&self.api_key_store);
        self.runtime.spawn(async move {
            match store.save_gemini_api_key(&api_key).await {
                Ok(()) => emit(WorkerOutput::KeyringSaved),
                Err(err) => emit(WorkerOutput::KeyringFailed {
                    title: "API-Key konnte nicht gespeichert werden".to_owned(),
                    detail: err.to_string(),
                    availability: keyring_error_to_availability(&err),
                }),
            }
        });
    }

    fn spawn_delete_keyring<F>(&self, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        let store = Arc::clone(&self.api_key_store);
        self.runtime.spawn(async move {
            match store.delete_gemini_api_key().await {
                Ok(removed) => emit(WorkerOutput::KeyringDeleted { removed }),
                Err(err) => emit(WorkerOutput::KeyringFailed {
                    title: "API-Key konnte nicht gelöscht werden".to_owned(),
                    detail: err.to_string(),
                    availability: keyring_error_to_availability(&err),
                }),
            }
        });
    }

    fn start_export<F>(&mut self, job: ExportJob, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        self.abort_existing_silently();
        let job_id = job.job_id;
        info!(job_id, output = %job.request.output_path.display(), "Starte Export-Task");
        let handle = self.runtime.spawn(async move {
            run_export_task(job, emit).await;
        });
        self.active_task = Some(ActiveTask { job_id, handle });
    }

    fn cancel_active<F>(&mut self, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        let Some(task) = self.active_task.take() else {
            return;
        };
        info!(job_id = task.job_id, "Breche laufenden Worker-Task ab");
        task.handle.abort();
        emit(WorkerOutput::Cancelled {
            job_id: task.job_id,
        });
    }

    fn abort_existing_silently(&mut self) {
        if let Some(previous) = self.active_task.take() {
            debug!(job_id = previous.job_id, "Ersetze vorherigen Worker-Task");
            previous.handle.abort();
        }
    }

    fn start_preview<F>(&mut self, job: PreviewJob, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        self.cancel_preview();
        let request_id = job.request_id;
        let handle = self.runtime.spawn(async move {
            run_preview_task(job, emit).await;
        });
        self.active_preview_task = Some(ActiveTask {
            job_id: request_id,
            handle,
        });
    }

    fn cancel_preview(&mut self) {
        if let Some(previous) = self.active_preview_task.take() {
            debug!(request_id = previous.job_id, "Breche Vorschau-Task ab");
            previous.handle.abort();
        }
    }
}

impl Drop for WorkerEngine {
    fn drop(&mut self) {
        self.abort_existing_silently();
        self.cancel_preview();
    }
}

/// Relm4-Worker-Wrapper um [`WorkerEngine`].
#[derive(Debug)]
pub struct PipelineWorker {
    engine: WorkerEngine,
}

impl Worker for PipelineWorker {
    type Init = ();
    type Input = WorkerInput;
    type Output = WorkerOutput;

    fn init(_init: Self::Init, _sender: ComponentSender<Self>) -> Self {
        Self {
            engine: WorkerEngine::new(None),
        }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>) {
        let output = sender.output_sender().clone();
        self.engine.handle_input(msg, move |event| {
            let _ = output.send(event);
        });
    }
}

fn build_tokio_runtime() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("merge-tracks-worker")
        .enable_all()
        .build()
        .or_else(|_| Builder::new_current_thread().enable_all().build())
        .expect("Tokio-Runtime für den Hintergrund-Worker konnte nicht erzeugt werden")
}

async fn run_analysis_task<F>(
    job: AnalysisJob,
    analyzer_override: Option<Arc<dyn LlmAnalyzer>>,
    api_key_store: Arc<dyn ApiKeyStore>,
    google_oauth_store: Arc<dyn GoogleOAuthStore>,
    emit: Arc<F>,
) where
    F: Fn(WorkerOutput) + Send + Sync + 'static,
{
    let job_id = job.job_id;
    let api_key = match resolve_job_api_key(job.api_key, api_key_store.as_ref()).await {
        Ok(key) => key,
        Err((title, detail)) => {
            emit(WorkerOutput::Failed {
                job_id,
                title,
                detail,
            });
            return;
        }
    };
    let analyzer = match resolve_analyzer(&job.config, api_key, analyzer_override) {
        Ok(analyzer) => analyzer,
        Err((title, detail)) => {
            emit(WorkerOutput::Failed {
                job_id,
                title,
                detail,
            });
            return;
        }
    };

    let emit_events = Arc::clone(&emit);
    let google_oauth = GoogleDocAuth::new(google_oauth_store.as_ref());
    let result = analyze_with_config_with_oauth(
        job.config,
        &job.request,
        analyzer.as_ref(),
        Some(&google_oauth),
        move |event| {
            emit_events(WorkerOutput::PipelineEvent { job_id, event });
        },
    )
    .await;

    match result {
        Ok(outcome) => emit(WorkerOutput::AnalysisCompleted {
            job_id,
            outcome: Box::new(outcome),
        }),
        Err(err) => {
            let (title, detail) = format_pipeline_error(&err);
            emit(WorkerOutput::Failed {
                job_id,
                title,
                detail,
            });
        }
    }
}

async fn resolve_job_api_key(
    input: AnalysisApiKeyInput,
    store: &dyn ApiKeyStore,
) -> Result<ApiKey, (String, String)> {
    match input {
        AnalysisApiKeyInput::Direct(key) => Ok(key),
        AnalysisApiKeyInput::FromKeyring => match store.load_gemini_api_key().await {
            Ok(Some(key)) => Ok(key),
            Ok(None) => Err((
                "API-Key fehlt".to_owned(),
                "Im System-Keyring wurde kein Gemini-API-Key gefunden.".to_owned(),
            )),
            Err(err) => Err(("Keyring-Zugriff fehlgeschlagen".to_owned(), err.to_string())),
        },
    }
}

fn keyring_error_to_availability(err: &KeyringError) -> Option<KeyringAvailability> {
    match err {
        KeyringError::Locked { .. } => Some(KeyringAvailability::Locked),
        KeyringError::Unavailable { reason } => {
            Some(KeyringAvailability::Unavailable(reason.clone()))
        }
        KeyringError::Dismissed
        | KeyringError::InvalidSecret { .. }
        | KeyringError::Backend { .. } => None,
    }
}

async fn run_export_task<F>(job: ExportJob, emit: Arc<F>)
where
    F: Fn(WorkerOutput) + Send + Sync + 'static,
{
    let job_id = job.job_id;
    let emit_events = Arc::clone(&emit);
    let result = export_validated_plan(&job.request, move |event| {
        emit_events(WorkerOutput::PipelineEvent { job_id, event });
    })
    .await;

    match result {
        Ok(export_result) => emit(WorkerOutput::ExportCompleted {
            job_id,
            result: export_result,
        }),
        Err(err) => {
            let (title, detail) = format_pipeline_error(&err);
            emit(WorkerOutput::Failed {
                job_id,
                title,
                detail,
            });
        }
    }
}

async fn run_preview_task<F>(job: PreviewJob, emit: Arc<F>)
where
    F: Fn(WorkerOutput) + Send + Sync + 'static,
{
    match render_preview_clip(&job.plan, &job.target, &job.options).await {
        Ok(clip) => emit(WorkerOutput::PreviewReady {
            request_id: job.request_id,
            key: job.key,
            clip: Box::new(clip),
        }),
        Err(err) => emit(WorkerOutput::PreviewFailed {
            request_id: job.request_id,
            detail: err.to_string(),
        }),
    }
}

fn resolve_analyzer(
    config: &Config,
    api_key: ApiKey,
    analyzer_override: Option<Arc<dyn LlmAnalyzer>>,
) -> Result<Arc<dyn LlmAnalyzer>, (String, String)> {
    if let Some(mock) = analyzer_override {
        return Ok(mock);
    }
    let gemini = GeminiAnalyzer::new(api_key, GeminiConfig::from_config(config))
        .map_err(|err| format_pipeline_error(&err.into()))?;
    Ok(Arc::new(gemini))
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_tracks_core::{
        AudioInput, ChapterIdentification, InMemoryApiKeyStore, MockLlmAnalyzer,
        RawMergeSuggestion, SimulatedKeyringFailure, SplitValidationMode, TranscriptInput,
        UserConfigSource,
    };
    use std::path::Path;
    use std::process::Stdio;
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;
    use tokio::process::Command;

    struct SlowCancelAnalyzer;

    #[async_trait::async_trait]
    impl LlmAnalyzer for SlowCancelAnalyzer {
        fn provider_name(&self) -> &'static str {
            "slow-test"
        }

        async fn identify_chapter(
            &self,
            _first_track: &AudioInput,
            _toc: &[merge_tracks_core::ChapterEntry],
        ) -> Result<ChapterIdentification, merge_tracks_core::LlmError> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            unreachable!("sollte vorher abgebrochen werden")
        }

        async fn analyze_merge_plan(
            &self,
            _request: &merge_tracks_core::AnalysisRequest,
        ) -> Result<RawMergeSuggestion, merge_tracks_core::LlmError> {
            unreachable!()
        }
    }

    fn channel_emitter() -> (
        impl Fn(WorkerOutput) + Send + Sync + 'static,
        mpsc::Receiver<WorkerOutput>,
    ) {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Mutex::new(tx));
        let emit = move |msg| {
            if let Ok(guard) = shared.lock() {
                let _ = guard.send(msg);
            }
        };
        (emit, rx)
    }

    fn create_synthetic_track(dir: &Path) {
        let rt = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let output = Command::new("ffmpeg")
                .args([
                    "-y",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=44100:duration=2.0",
                    "-c:a",
                    "libmp3lame",
                    "-b:a",
                    "128k",
                    dir.join("track1.mp3").to_str().expect("utf-8"),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
                .expect("ffmpeg");
            assert!(output.status.success());
        });
    }

    fn test_analysis_job(
        job_id: u64,
        dir: &Path,
        transcript: Option<TranscriptInput>,
    ) -> AnalysisJob {
        let mut request = AnalyzeRequest::new(dir);
        request.transcript = transcript;
        request.user_config_source = UserConfigSource::Disabled;
        AnalysisJob {
            job_id,
            config: Config::default(),
            request,
            api_key: AnalysisApiKeyInput::Direct(ApiKey::new("test-key").expect("key")),
        }
    }

    fn wait_for_terminal(rx: &mpsc::Receiver<WorkerOutput>) -> (Vec<WorkerOutput>, WorkerOutput) {
        let mut events = Vec::new();
        loop {
            let msg = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("worker event");
            let is_terminal = matches!(
                msg,
                WorkerOutput::AnalysisCompleted { .. }
                    | WorkerOutput::ExportCompleted { .. }
                    | WorkerOutput::Cancelled { .. }
                    | WorkerOutput::Failed { .. }
            );
            if is_terminal {
                return (events, msg);
            }
            events.push(msg);
        }
    }

    #[test]
    fn worker_runs_analysis_and_export_with_mock_analyzer() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_track(dir.path());
        let transcript_path = dir.path().join("book.txt");
        std::fs::write(&transcript_path, "Vorwort\nHallo.\n\nKapitel 1\nText.\n").expect("write");

        let mock = Arc::new(MockLlmAnalyzer::deterministic());
        let mut engine = WorkerEngine::new(Some(mock));
        let (emit, rx) = channel_emitter();
        let job = test_analysis_job(
            1,
            dir.path(),
            Some(TranscriptInput::LocalFile(transcript_path)),
        );
        engine.handle_input(WorkerInput::StartAnalysis(Box::new(job)), emit);

        let (events, terminal) = wait_for_terminal(&rx);
        assert!(
            !events.is_empty(),
            "erwartet Pipeline-Fortschrittsereignisse"
        );
        let WorkerOutput::AnalysisCompleted { job_id, outcome } = terminal else {
            panic!("AnalysisCompleted erwartet, erhalten: {terminal:?}");
        };
        assert_eq!(job_id, 1);

        let (emit2, rx2) = channel_emitter();
        let out_path = dir.path().join("exported.mp3");
        let export_job = ExportJob {
            job_id: 2,
            request: RunExportRequest {
                plan: outcome.plan,
                output_path: out_path.clone(),
                config: outcome.config,
                export_options: merge_tracks_core::ExportOptions::default(),
                split_validation_mode: SplitValidationMode::AllowLowConfidence,
            },
        };
        engine.handle_input(WorkerInput::StartExport(Box::new(export_job)), emit2);
        let (_, export_terminal) = wait_for_terminal(&rx2);
        assert!(matches!(
            export_terminal,
            WorkerOutput::ExportCompleted { job_id: 2, .. }
        ));
        assert!(out_path.is_file());
    }

    #[test]
    fn worker_cancels_slow_task_immediately() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_track(dir.path());
        let mut engine = WorkerEngine::new(Some(Arc::new(SlowCancelAnalyzer)));
        let (emit, rx) = channel_emitter();
        let job = test_analysis_job(7, dir.path(), None);
        engine.handle_input(WorkerInput::StartAnalysis(Box::new(job)), emit);

        // Kurz auf Task-Start warten und dann abbrechen.
        let _ = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first event");
        let (cancel_emit, cancel_rx) = channel_emitter();
        engine.handle_input(WorkerInput::Cancel, cancel_emit);
        let msg = cancel_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cancel confirmation");
        assert!(matches!(msg, WorkerOutput::Cancelled { job_id: 7 }));
    }

    #[test]
    fn worker_reports_failure_for_empty_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mock = Arc::new(MockLlmAnalyzer::deterministic());
        let mut engine = WorkerEngine::new(Some(mock));
        let (emit, rx) = channel_emitter();
        engine.handle_input(
            WorkerInput::StartAnalysis(Box::new(test_analysis_job(3, dir.path(), None))),
            emit,
        );
        let (_, terminal) = wait_for_terminal(&rx);
        assert!(matches!(terminal, WorkerOutput::Failed { job_id: 3, .. }));
    }

    #[test]
    fn worker_keyring_roundtrip_and_from_keyring_analysis() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_track(dir.path());
        let store = Arc::new(InMemoryApiKeyStore::empty());
        let mock = Arc::new(MockLlmAnalyzer::deterministic());
        let mut engine = WorkerEngine::with_api_key_store(Some(mock), store);

        // Initial leer
        let (emit, rx) = channel_emitter();
        engine.handle_input(WorkerInput::CheckKeyring, emit);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("checked"),
            WorkerOutput::KeyringChecked(KeyringAvailability::Empty)
        ));

        // Speichern & prüfen
        let (emit, rx) = channel_emitter();
        engine.handle_input(
            WorkerInput::SaveApiKeyToKeyring(ApiKey::new("gm-worker-secret").expect("key")),
            emit,
        );
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("saved"),
            WorkerOutput::KeyringSaved
        ));
        let (emit, rx) = channel_emitter();
        engine.handle_input(WorkerInput::CheckKeyring, emit);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("stored"),
            WorkerOutput::KeyringChecked(KeyringAvailability::Stored)
        ));

        // Analyse mit FromKeyring läuft erfolgreich durch
        let mut job = test_analysis_job(11, dir.path(), None);
        job.api_key = AnalysisApiKeyInput::FromKeyring;
        let (emit, rx) = channel_emitter();
        engine.handle_input(WorkerInput::StartAnalysis(Box::new(job)), emit);
        let (_, terminal) = wait_for_terminal(&rx);
        assert!(matches!(
            terminal,
            WorkerOutput::AnalysisCompleted { job_id: 11, .. }
        ));

        // Löschen & prüfen
        let (emit, rx) = channel_emitter();
        engine.handle_input(WorkerInput::DeleteApiKeyFromKeyring, emit);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("deleted"),
            WorkerOutput::KeyringDeleted { removed: true }
        ));

        // Analyse mit leerem Keyring schlägt sauber fehl
        let mut missing_job = test_analysis_job(12, dir.path(), None);
        missing_job.api_key = AnalysisApiKeyInput::FromKeyring;
        let (emit, rx) = channel_emitter();
        engine.handle_input(WorkerInput::StartAnalysis(Box::new(missing_job)), emit);
        let (_, missing_terminal) = wait_for_terminal(&rx);
        assert!(matches!(
            missing_terminal,
            WorkerOutput::Failed { job_id: 12, .. }
        ));

        // Nicht verfügbarer Store meldet KeyringFailed mit Availability
        let failing_store = Arc::new(InMemoryApiKeyStore::failing(
            SimulatedKeyringFailure::Unavailable("kein Daemon".to_owned()),
        ));
        let mut failing_engine = WorkerEngine::with_api_key_store(None, failing_store);
        let (emit, rx) = channel_emitter();
        failing_engine.handle_input(
            WorkerInput::SaveApiKeyToKeyring(ApiKey::new("gm-fail").expect("key")),
            emit,
        );
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("failed"),
            WorkerOutput::KeyringFailed {
                availability: Some(KeyringAvailability::Unavailable(_)),
                ..
            }
        ));
    }

    #[test]
    fn worker_renders_audio_preview_clip_for_split_and_between_tracks() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_track(dir.path());
        let mock = Arc::new(MockLlmAnalyzer::deterministic());
        let mut engine = WorkerEngine::new(Some(mock));
        let (emit, rx) = channel_emitter();
        engine.handle_input(
            WorkerInput::StartAnalysis(Box::new(test_analysis_job(21, dir.path(), None))),
            emit,
        );
        let (_, terminal) = wait_for_terminal(&rx);
        let WorkerOutput::AnalysisCompleted { outcome, .. } = terminal else {
            panic!("AnalysisCompleted erwartet, erhalten: {terminal:?}");
        };

        let (p_emit, p_rx) = channel_emitter();
        let preview_job = PreviewJob {
            request_id: 99,
            key: PreviewKey::InternalSplit(1),
            plan: outcome.plan,
            target: PreviewTarget::InternalSplit {
                track_index: 1,
                timestamp_sec: 1.0,
                pause_duration_sec: 0.5,
            },
            options: PreviewOptions::default().with_window_sec(0.8),
        };
        engine.handle_input(WorkerInput::RenderPreview(Box::new(preview_job)), p_emit);
        let msg = p_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("preview result");
        let WorkerOutput::PreviewReady {
            request_id: 99,
            key: PreviewKey::InternalSplit(1),
            clip,
        } = msg
        else {
            panic!("PreviewReady erwartet, erhalten: {msg:?}");
        };
        assert!(clip.path().is_file());
    }
}

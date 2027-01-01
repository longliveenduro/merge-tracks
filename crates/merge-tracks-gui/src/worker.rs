//! Asynchroner Hintergrund-Worker für nicht-blockierende Analyse und Export.
//!
//! [`WorkerEngine`] führt `merge-tracks-core`-Futures auf einer eigenen
//! Tokio-Runtime per `spawn` aus, sodass [`WorkerInput::Cancel`] den laufenden
//! Task sofort via `JoinHandle::abort` beenden kann. Kindprozesse (`ffmpeg`,
//! `ffprobe`) werden durch `kill_on_drop(true)` gestoppt; hochgeladene
//! Gemini-Dateien bereinigt der `Drop`-Guard in `GeminiAnalyzer`.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use merge_tracks_core::{
    AnalysisOutcome, AnalyzeRequest, ApiKey, ApiKeyStore, Config,
    DEFAULT_OAUTH_CALLBACK_TIMEOUT_SECS, DEFAULT_OAUTH_HTTP_TIMEOUT_SECS, ExportResult,
    GeminiAnalyzer, GeminiConfig, GoogleDocAuth, GoogleOAuthClientCredentials,
    GoogleOAuthEndpoints, GoogleOAuthError, GoogleOAuthLoginOptions, GoogleOAuthScope,
    GoogleOAuthStore, GoogleOAuthTokenSummary, KeyringAvailability, KeyringError, LlmAnalyzer,
    MergePlan, PipelineEvent, PreviewClip, PreviewOptions, PreviewTarget, RunExportRequest,
    StoredGoogleOAuth, SystemKeyring, analyze_with_config_with_oauth,
    complete_loopback_login_with_options, current_unix_secs, export_validated_plan,
    probe_google_oauth_availability, probe_keyring_availability,
    read_env_google_oauth_client_credentials, render_preview_clip, revoke_google_oauth_token,
};
use relm4::{ComponentSender, Worker};
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinHandle;
use tracing::{debug, info};

use crate::google_oauth_state::{GoogleOAuthLoginSource, OAuthLoginUrl, format_google_oauth_error};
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

/// Auftrag für einen interaktiven Google-Docs-OAuth2-Loopback-Login.
#[derive(Debug)]
pub struct GoogleOAuthLoginJob {
    /// Eindeutige Anfrage-ID zum Verwerfen veralteter Worker-Antworten.
    pub request_id: u64,
    /// Credentials-Quelle (JSON-Datei oder gespeicherte/Env-Credentials).
    pub source: GoogleOAuthLoginSource,
    /// Anzufordernder OAuth2-Scope (`drive.readonly` oder `documents.readonly`).
    pub scope: GoogleOAuthScope,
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
    /// Prüft passiv den Google-OAuth2-Status (ohne Entsperr-Dialog).
    CheckGoogleOAuth,
    /// Entsperrt den System-Keyring explizit auf Nutzerwunsch und lädt den OAuth2-Status.
    UnlockAndLoadGoogleOAuth,
    /// Startet einen asynchronen OAuth2-Loopback-Login.
    StartGoogleOAuthLogin(Box<GoogleOAuthLoginJob>),
    /// Bricht einen laufenden OAuth2-Loopback-Login sofort ab.
    CancelGoogleOAuthLogin,
    /// Widerruft das Google-OAuth2-Token und löscht den Eintrag aus dem Keyring.
    LogoutGoogleOAuth,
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
    /// Ergebnis der passiven Google-OAuth2-Statusprüfung bzw. nach explizitem Entsperren.
    GoogleOAuthChecked {
        /// Aktuelle Keyring-Verfügbarkeit.
        availability: KeyringAvailability,
        /// Maskierte Token-Zusammenfassung (nur bei entsperrtem, gültigem Eintrag).
        summary: Option<GoogleOAuthTokenSummary>,
        /// Hinweis bei beschädigtem Keyring-Eintrag.
        corrupt_note: Option<String>,
    },
    /// Der Benutzer hat den expliziten Entsperr-Dialog für Google-OAuth2 abgebrochen.
    GoogleOAuthUnlockDismissed,
    /// Die lokale Loopback-Session steht bereit und liefert die Browser-Login-URL.
    GoogleOAuthAuthUrl {
        /// Zugehörige Anfrage-ID.
        request_id: u64,
        /// Redigierbare Login-URL.
        url: OAuthLoginUrl,
    },
    /// Der OAuth2-Loopback-Login wurde abgeschlossen und gespeichert.
    GoogleOAuthLoggedIn {
        /// Zugehörige Anfrage-ID.
        request_id: u64,
        /// Maskierte Token-Zusammenfassung.
        summary: GoogleOAuthTokenSummary,
    },
    /// Der laufende OAuth2-Loopback-Login wurde abgebrochen.
    GoogleOAuthLoginCancelled {
        /// Zugehörige Anfrage-ID.
        request_id: u64,
    },
    /// Abmeldung aus dem System-Keyring wurde abgeschlossen.
    GoogleOAuthLoggedOut {
        /// Gibt an, ob ein Eintrag aus dem Keyring entfernt wurde.
        removed: bool,
        /// Gibt an, ob der Remote-Widerruf bei Google erfolgreich war.
        remote_revoked: bool,
        /// Optionale Warnung, falls der Remote-Widerruf fehlschlug.
        remote_warning: Option<String>,
    },
    /// Eine Google-OAuth2-Operation schlug fehl.
    GoogleOAuthFailed {
        /// Zugehörige Login-Anfrage-ID (`None` bei Entsperren/Logout).
        request_id: Option<u64>,
        /// Kurzer deutscher Fehlertitel.
        title: String,
        /// Verständliche Fehlerbeschreibung.
        detail: String,
        /// Optional aktualisierte Keyring-Verfügbarkeit.
        availability: Option<KeyringAvailability>,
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
    active_oauth_task: Option<ActiveTask>,
    analyzer_override: Option<Arc<dyn LlmAnalyzer>>,
    api_key_store: Arc<dyn ApiKeyStore>,
    google_oauth_store: Arc<dyn GoogleOAuthStore>,
    google_oauth_endpoints: GoogleOAuthEndpoints,
    oauth_callback_timeout: Duration,
    oauth_http_timeout: Duration,
    env_oauth_creds_override: Option<Option<GoogleOAuthClientCredentials>>,
}

impl fmt::Debug for WorkerEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerEngine")
            .field("has_active_task", &self.active_task.is_some())
            .field("has_active_preview", &self.active_preview_task.is_some())
            .field("has_active_oauth_task", &self.active_oauth_task.is_some())
            .field("has_analyzer_override", &self.analyzer_override.is_some())
            .field("api_key_store", &self.api_key_store)
            .field("google_oauth_store", &self.google_oauth_store)
            .field("google_oauth_endpoints", &self.google_oauth_endpoints)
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
            active_oauth_task: None,
            analyzer_override,
            api_key_store,
            google_oauth_store,
            google_oauth_endpoints: GoogleOAuthEndpoints::default(),
            oauth_callback_timeout: Duration::from_secs(DEFAULT_OAUTH_CALLBACK_TIMEOUT_SECS),
            oauth_http_timeout: Duration::from_secs(DEFAULT_OAUTH_HTTP_TIMEOUT_SECS),
            env_oauth_creds_override: None,
        }
    }

    /// Überschreibt die Google-OAuth2-Endpunkte (z. B. für Offline-Tests mit `wiremock`).
    #[cfg(test)]
    #[must_use]
    pub fn with_google_oauth_endpoints(mut self, endpoints: GoogleOAuthEndpoints) -> Self {
        self.google_oauth_endpoints = endpoints;
        self
    }

    /// Überschreibt Callback- und HTTP-Timeouts für OAuth2-Operationen.
    #[cfg(test)]
    #[must_use]
    pub fn with_google_oauth_timeouts(
        mut self,
        callback_timeout: Duration,
        http_timeout: Duration,
    ) -> Self {
        self.oauth_callback_timeout = callback_timeout;
        self.oauth_http_timeout = http_timeout;
        self
    }

    /// Überschreibt optionale Env-Client-Credentials (für deterministische Tests).
    #[cfg(test)]
    #[must_use]
    pub fn with_env_google_oauth_credentials(
        mut self,
        creds: Option<GoogleOAuthClientCredentials>,
    ) -> Self {
        self.env_oauth_creds_override = Some(creds);
        self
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

    fn handle_keyring_input<F>(&mut self, input: WorkerInput, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        match input {
            WorkerInput::CheckKeyring => self.spawn_check_keyring(emit),
            WorkerInput::SaveApiKeyToKeyring(key) => self.spawn_save_keyring(key, emit),
            WorkerInput::DeleteApiKeyFromKeyring => self.spawn_delete_keyring(emit),
            other => self.handle_google_oauth_input(other, emit),
        }
    }

    fn handle_google_oauth_input<F>(&mut self, input: WorkerInput, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        match input {
            WorkerInput::CheckGoogleOAuth => self.spawn_check_google_oauth(emit),
            WorkerInput::UnlockAndLoadGoogleOAuth => self.spawn_unlock_google_oauth(emit),
            WorkerInput::StartGoogleOAuthLogin(job) => self.start_google_oauth_login(*job, emit),
            WorkerInput::CancelGoogleOAuthLogin => self.cancel_google_oauth_login(emit),
            WorkerInput::LogoutGoogleOAuth => self.spawn_logout_google_oauth(emit),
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

    fn spawn_check_google_oauth<F>(&self, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        let store = Arc::clone(&self.google_oauth_store);
        self.runtime.spawn(async move {
            emit(check_google_oauth_status(store.as_ref()).await);
        });
    }

    fn spawn_unlock_google_oauth<F>(&self, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        let store = Arc::clone(&self.google_oauth_store);
        self.runtime.spawn(async move {
            emit(unlock_google_oauth_status(store.as_ref()).await);
        });
    }

    fn start_google_oauth_login<F>(&mut self, job: GoogleOAuthLoginJob, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        self.abort_oauth_silently();
        let request_id = job.request_id;
        let ctx = OAuthLoginTaskContext {
            store: Arc::clone(&self.google_oauth_store),
            endpoints: self.google_oauth_endpoints.clone(),
            callback_timeout: self.oauth_callback_timeout,
            http_timeout: self.oauth_http_timeout,
            env_creds_override: self.env_oauth_creds_override.clone(),
        };
        info!(request_id, "Starte Google-OAuth2-Loopback-Login");
        let handle = self.runtime.spawn(async move {
            run_google_oauth_login_task(job, ctx, emit).await;
        });
        self.active_oauth_task = Some(ActiveTask {
            job_id: request_id,
            handle,
        });
    }

    fn cancel_google_oauth_login<F>(&mut self, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        let Some(task) = self.active_oauth_task.take() else {
            return;
        };
        info!(
            request_id = task.job_id,
            "Breche laufenden Google-OAuth2-Login ab"
        );
        task.handle.abort();
        emit(WorkerOutput::GoogleOAuthLoginCancelled {
            request_id: task.job_id,
        });
    }

    fn abort_oauth_silently(&mut self) {
        if let Some(previous) = self.active_oauth_task.take() {
            debug!(
                request_id = previous.job_id,
                "Ersetze vorherigen Google-OAuth2-Login"
            );
            previous.handle.abort();
        }
    }

    fn spawn_logout_google_oauth<F>(&self, emit: Arc<F>)
    where
        F: Fn(WorkerOutput) + Send + Sync + 'static,
    {
        let store = Arc::clone(&self.google_oauth_store);
        let endpoints = self.google_oauth_endpoints.clone();
        let timeout = self.oauth_http_timeout;
        self.runtime.spawn(async move {
            emit(run_google_oauth_logout(store.as_ref(), &endpoints, timeout).await);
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
        self.abort_oauth_silently();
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

struct OAuthLoginTaskContext {
    store: Arc<dyn GoogleOAuthStore>,
    endpoints: GoogleOAuthEndpoints,
    callback_timeout: Duration,
    http_timeout: Duration,
    env_creds_override: Option<Option<GoogleOAuthClientCredentials>>,
}

async fn check_google_oauth_status(store: &dyn GoogleOAuthStore) -> WorkerOutput {
    let availability = probe_google_oauth_availability(store).await;
    if !matches!(availability, KeyringAvailability::Stored) {
        return WorkerOutput::GoogleOAuthChecked {
            availability,
            summary: None,
            corrupt_note: None,
        };
    }
    map_loaded_oauth_to_checked(store.load_google_oauth().await)
}

async fn unlock_google_oauth_status(store: &dyn GoogleOAuthStore) -> WorkerOutput {
    match store.load_google_oauth().await {
        Ok(Some(stored)) => WorkerOutput::GoogleOAuthChecked {
            availability: KeyringAvailability::Stored,
            summary: Some(stored.status_summary(current_unix_secs())),
            corrupt_note: None,
        },
        Ok(None) => WorkerOutput::GoogleOAuthChecked {
            availability: KeyringAvailability::Empty,
            summary: None,
            corrupt_note: None,
        },
        Err(KeyringError::Dismissed) => WorkerOutput::GoogleOAuthUnlockDismissed,
        Err(KeyringError::InvalidSecret { reason }) => WorkerOutput::GoogleOAuthChecked {
            availability: KeyringAvailability::Stored,
            summary: None,
            corrupt_note: Some(reason),
        },
        Err(err) => WorkerOutput::GoogleOAuthFailed {
            request_id: None,
            title: "Keyring konnte nicht entsperrt werden".to_owned(),
            detail: err.to_string(),
            availability: keyring_error_to_availability(&err),
        },
    }
}

fn map_loaded_oauth_to_checked(
    result: Result<Option<StoredGoogleOAuth>, KeyringError>,
) -> WorkerOutput {
    match result {
        Ok(Some(stored)) => WorkerOutput::GoogleOAuthChecked {
            availability: KeyringAvailability::Stored,
            summary: Some(stored.status_summary(current_unix_secs())),
            corrupt_note: None,
        },
        Ok(None) => WorkerOutput::GoogleOAuthChecked {
            availability: KeyringAvailability::Empty,
            summary: None,
            corrupt_note: None,
        },
        Err(KeyringError::Locked { .. }) => WorkerOutput::GoogleOAuthChecked {
            availability: KeyringAvailability::Locked,
            summary: None,
            corrupt_note: None,
        },
        Err(KeyringError::InvalidSecret { reason }) => WorkerOutput::GoogleOAuthChecked {
            availability: KeyringAvailability::Stored,
            summary: None,
            corrupt_note: Some(reason),
        },
        Err(err) => WorkerOutput::GoogleOAuthChecked {
            availability: keyring_error_to_availability(&err)
                .unwrap_or(KeyringAvailability::Stored),
            summary: None,
            corrupt_note: Some(err.to_string()),
        },
    }
}

async fn run_google_oauth_login_task<F>(
    job: GoogleOAuthLoginJob,
    ctx: OAuthLoginTaskContext,
    emit: Arc<F>,
) where
    F: Fn(WorkerOutput) + Send + Sync + 'static,
{
    let request_id = job.request_id;
    if let KeyringAvailability::Unavailable(reason) =
        probe_google_oauth_availability(ctx.store.as_ref()).await
    {
        emit(WorkerOutput::GoogleOAuthFailed {
            request_id: Some(request_id),
            title: "System-Keyring nicht verfügbar".to_owned(),
            detail: format!(
                "OAuth2-Tokens werden ausschließlich im System-Keyring gespeichert ({reason}). \
                 Öffentliche Google Docs und lokale Dateien funktionieren weiterhin ohne Anmeldung."
            ),
            availability: Some(KeyringAvailability::Unavailable(reason)),
        });
        return;
    }

    let creds = match resolve_gui_oauth_credentials(
        &job.source,
        ctx.store.as_ref(),
        ctx.env_creds_override.as_ref(),
    )
    .await
    {
        Ok(creds) => creds,
        Err((title, detail, availability)) => {
            emit(WorkerOutput::GoogleOAuthFailed {
                request_id: Some(request_id),
                title,
                detail,
                availability,
            });
            return;
        }
    };

    let emit_url = Arc::clone(&emit);
    let options = GoogleOAuthLoginOptions {
        scope: job.scope,
        endpoints: ctx.endpoints,
        callback_timeout: ctx.callback_timeout,
        http_timeout: ctx.http_timeout,
    };
    let result = complete_loopback_login_with_options(
        &creds,
        ctx.store.as_ref(),
        &options,
        move |auth_url| {
            emit_url(WorkerOutput::GoogleOAuthAuthUrl {
                request_id,
                url: OAuthLoginUrl::new(auth_url.to_owned()),
            });
        },
    )
    .await;

    emit(map_login_result(request_id, result));
}

fn map_login_result(
    request_id: u64,
    result: Result<GoogleOAuthTokenSummary, GoogleOAuthError>,
) -> WorkerOutput {
    match result {
        Ok(summary) => WorkerOutput::GoogleOAuthLoggedIn {
            request_id,
            summary,
        },
        Err(err) => {
            let (title, detail, availability) = format_google_oauth_error(&err);
            WorkerOutput::GoogleOAuthFailed {
                request_id: Some(request_id),
                title,
                detail,
                availability,
            }
        }
    }
}

async fn resolve_gui_oauth_credentials(
    source: &GoogleOAuthLoginSource,
    store: &dyn GoogleOAuthStore,
    env_override: Option<&Option<GoogleOAuthClientCredentials>>,
) -> Result<GoogleOAuthClientCredentials, (String, String, Option<KeyringAvailability>)> {
    match source {
        GoogleOAuthLoginSource::CredentialsFile(path) => {
            GoogleOAuthClientCredentials::from_credentials_file(path)
                .map_err(|err| format_google_oauth_error(&err))
        }
        GoogleOAuthLoginSource::StoredOrEnv => {
            resolve_stored_or_env_credentials(store, env_override).await
        }
    }
}

async fn resolve_stored_or_env_credentials(
    store: &dyn GoogleOAuthStore,
    env_override: Option<&Option<GoogleOAuthClientCredentials>>,
) -> Result<GoogleOAuthClientCredentials, (String, String, Option<KeyringAvailability>)> {
    match store.load_google_oauth().await {
        Ok(Some(stored)) => {
            return stored
                .client_credentials()
                .map_err(|err| format_google_oauth_error(&err));
        }
        Ok(None) | Err(KeyringError::InvalidSecret { .. }) => {}
        Err(err) => {
            return Err((
                "Keyring-Zugriff fehlgeschlagen".to_owned(),
                err.to_string(),
                keyring_error_to_availability(&err),
            ));
        }
    }
    let env_creds = match env_override {
        Some(override_val) => override_val.clone(),
        None => read_env_google_oauth_client_credentials()
            .map_err(|err| format_google_oauth_error(&err))?,
    };
    env_creds.ok_or_else(|| {
        (
            "Keine OAuth2-Client-Konfiguration gefunden".to_owned(),
            "Bitte eine Desktop-App-JSON (`client_secret_*.json`) über „Anmelden…“ bzw. „JSON wählen…“ auswählen.".to_owned(),
            None,
        )
    })
}

async fn run_google_oauth_logout(
    store: &dyn GoogleOAuthStore,
    endpoints: &GoogleOAuthEndpoints,
    timeout: Duration,
) -> WorkerOutput {
    let (stored, load_warning) = match store.load_google_oauth().await {
        Ok(entry) => (entry, None),
        Err(KeyringError::InvalidSecret { reason }) => (
            None,
            Some(format!(
                "Gespeicherter Eintrag war beschädigt und konnte nicht remote widerrufen werden: {reason}"
            )),
        ),
        Err(err) => {
            return WorkerOutput::GoogleOAuthFailed {
                request_id: None,
                title: "Abmeldung fehlgeschlagen".to_owned(),
                detail: err.to_string(),
                availability: keyring_error_to_availability(&err),
            };
        }
    };
    let (remote_revoked, remote_warning) = match stored.as_ref() {
        Some(entry) => attempt_remote_revoke(entry, endpoints, timeout).await,
        None => (false, load_warning),
    };
    delete_local_oauth_after_revoke(store, remote_revoked, remote_warning).await
}

async fn attempt_remote_revoke(
    entry: &StoredGoogleOAuth,
    endpoints: &GoogleOAuthEndpoints,
    timeout: Duration,
) -> (bool, Option<String>) {
    match revoke_google_oauth_token(entry, endpoints, timeout).await {
        Ok(()) => (true, None),
        Err(err) => (false, Some(err.to_string())),
    }
}

async fn delete_local_oauth_after_revoke(
    store: &dyn GoogleOAuthStore,
    remote_revoked: bool,
    remote_warning: Option<String>,
) -> WorkerOutput {
    match store.delete_google_oauth().await {
        Ok(removed) => WorkerOutput::GoogleOAuthLoggedOut {
            removed,
            remote_revoked,
            remote_warning,
        },
        Err(err) => WorkerOutput::GoogleOAuthFailed {
            request_id: None,
            title: "Lokaler Keyring-Eintrag konnte nicht entfernt werden".to_owned(),
            detail: err.to_string(),
            availability: keyring_error_to_availability(&err),
        },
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
    }

    #[test]
    fn worker_keyring_unavailable_reports_failed_with_availability() {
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

    fn sample_stored_oauth(expires_at_unix: u64) -> StoredGoogleOAuth {
        StoredGoogleOAuth {
            schema_version: merge_tracks_core::GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION,
            client_id: "123456-test.apps.googleusercontent.com".to_owned(),
            client_secret: Some("client-secret-test".to_owned()),
            access_token: "ya29.test-access".to_owned(),
            refresh_token: Some("1//test-refresh".to_owned()),
            expires_at_unix,
            scope: merge_tracks_core::GOOGLE_DRIVE_READONLY_SCOPE.to_owned(),
        }
    }

    fn test_oauth_engine(
        oauth_store: Arc<merge_tracks_core::InMemoryGoogleOAuthStore>,
        endpoints: GoogleOAuthEndpoints,
    ) -> WorkerEngine {
        WorkerEngine::with_stores(None, Arc::new(InMemoryApiKeyStore::empty()), oauth_store)
            .with_google_oauth_endpoints(endpoints)
            .with_google_oauth_timeouts(Duration::from_secs(10), Duration::from_secs(5))
            .with_env_google_oauth_credentials(None)
    }

    fn trigger_loopback_callback(auth_url: &str, code: &str) {
        let parsed = reqwest::Url::parse(auth_url).expect("auth url");
        let redirect = parsed
            .query_pairs()
            .find(|(k, _)| k == "redirect_uri")
            .expect("redirect_uri")
            .1
            .into_owned();
        let state = parsed
            .query_pairs()
            .find(|(k, _)| k == "state")
            .expect("state")
            .1
            .into_owned();
        let callback = format!("{redirect}?code={code}&state={state}");
        std::thread::spawn(move || {
            let rt = Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rt");
            rt.block_on(async move {
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .expect("client");
                let _ = client.get(&callback).send().await;
            });
        });
    }

    fn write_desktop_credentials_json(dir: &Path, client_id: &str) -> std::path::PathBuf {
        let path = dir.join("client_secret_test.json");
        let json = serde_json::json!({
            "installed": {
                "client_id": client_id,
                "client_secret": "desktop-secret"
            }
        });
        std::fs::write(&path, json.to_string()).expect("write json");
        path
    }

    #[test]
    fn worker_google_oauth_passive_check_and_unlock_transitions() {
        let store = Arc::new(merge_tracks_core::InMemoryGoogleOAuthStore::empty());
        let mut engine = test_oauth_engine(Arc::clone(&store), GoogleOAuthEndpoints::default());

        let (emit, rx) = channel_emitter();
        engine.handle_input(WorkerInput::CheckGoogleOAuth, emit);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("checked"),
            WorkerOutput::GoogleOAuthChecked {
                availability: KeyringAvailability::Empty,
                summary: None,
                corrupt_note: None,
            }
        ));
        assert_eq!(store.access_count(), 1, "Empty darf load nicht aufrufen");

        store.set_failure(Some(SimulatedKeyringFailure::Locked("gesperrt".to_owned())));
        let (emit, rx) = channel_emitter();
        engine.handle_input(WorkerInput::CheckGoogleOAuth, emit);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("locked"),
            WorkerOutput::GoogleOAuthChecked {
                availability: KeyringAvailability::Locked,
                summary: None,
                corrupt_note: None,
            }
        ));
        assert_eq!(store.access_count(), 2, "Locked darf load nicht aufrufen");

        store.set_failure(Some(SimulatedKeyringFailure::Dismissed));
        let (emit, rx) = channel_emitter();
        engine.handle_input(WorkerInput::UnlockAndLoadGoogleOAuth, emit);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("dismissed"),
            WorkerOutput::GoogleOAuthUnlockDismissed
        ));

        let stored_store = Arc::new(merge_tracks_core::InMemoryGoogleOAuthStore::with_stored(
            sample_stored_oauth(current_unix_secs() + 3_600),
        ));
        let mut stored_engine =
            test_oauth_engine(Arc::clone(&stored_store), GoogleOAuthEndpoints::default());
        let (emit, rx) = channel_emitter();
        stored_engine.handle_input(WorkerInput::CheckGoogleOAuth, emit);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("stored"),
            WorkerOutput::GoogleOAuthChecked {
                availability: KeyringAvailability::Stored,
                summary: Some(_),
                corrupt_note: None,
            }
        ));

        stored_store.set_failure(Some(SimulatedKeyringFailure::Unavailable(
            "kein Secret Service".to_owned(),
        )));
        let (emit, rx) = channel_emitter();
        stored_engine.handle_input(WorkerInput::CheckGoogleOAuth, emit);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).expect("unavail"),
            WorkerOutput::GoogleOAuthChecked {
                availability: KeyringAvailability::Unavailable(_),
                summary: None,
                corrupt_note: None,
            }
        ));
    }

    fn run_login_expect_ok(
        engine: &mut WorkerEngine,
        request_id: u64,
        source: GoogleOAuthLoginSource,
        scope: GoogleOAuthScope,
        code: &str,
    ) {
        let (emit, rx) = channel_emitter();
        engine.handle_input(
            WorkerInput::StartGoogleOAuthLogin(Box::new(GoogleOAuthLoginJob {
                request_id,
                source,
                scope,
            })),
            emit,
        );
        let url_msg = rx.recv_timeout(Duration::from_secs(5)).expect("auth url");
        let WorkerOutput::GoogleOAuthAuthUrl {
            request_id: got_id,
            url,
        } = url_msg
        else {
            panic!("GoogleOAuthAuthUrl erwartet, erhalten: {url_msg:?}");
        };
        assert_eq!(got_id, request_id);
        let parsed = reqwest::Url::parse(url.as_str()).expect("auth url");
        let got_scope = parsed
            .query_pairs()
            .find(|(k, _)| k == "scope")
            .expect("scope query param")
            .1;
        assert_eq!(got_scope, scope.as_scope_url());
        trigger_loopback_callback(url.as_str(), code);
        let logged_in = rx.recv_timeout(Duration::from_secs(5)).expect("logged in");
        assert!(matches!(
            logged_in,
            WorkerOutput::GoogleOAuthLoggedIn {
                request_id: got, ..
            } if got == request_id
        ));
    }

    #[test]
    fn worker_google_oauth_login_relogin_and_cancel_work_offline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let creds_path =
            write_desktop_credentials_json(dir.path(), "9999-gui.apps.googleusercontent.com");
        let rt = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let server = rt.block_on(wiremock::MockServer::start());
        rt.block_on(
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/token"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "access_token": "ya29.gui-login",
                        "refresh_token": "1//gui-refresh",
                        "expires_in": 3600
                    }),
                ))
                .mount(&server),
        );
        let endpoints = GoogleOAuthEndpoints {
            auth_url: format!("{}/auth", server.uri()),
            token_url: format!("{}/token", server.uri()),
            revoke_url: format!("{}/revoke", server.uri()),
            drive_export_base_url: format!("{}/drive", server.uri()),
            docs_api_base_url: format!("{}/docs", server.uri()),
        };

        let store = Arc::new(merge_tracks_core::InMemoryGoogleOAuthStore::empty());
        let mut engine = test_oauth_engine(Arc::clone(&store), endpoints);

        run_login_expect_ok(
            &mut engine,
            1,
            GoogleOAuthLoginSource::CredentialsFile(creds_path),
            GoogleOAuthScope::DriveReadonly,
            "gui-code-1",
        );
        assert!(store.has_stored_cached());
        run_login_expect_ok(
            &mut engine,
            2,
            GoogleOAuthLoginSource::StoredOrEnv,
            GoogleOAuthScope::DocumentsReadonly,
            "gui-code-2",
        );
        let stored_summary = store
            .snapshot_summary(current_unix_secs())
            .expect("summary stored");
        assert_eq!(
            stored_summary.scope,
            merge_tracks_core::GOOGLE_DOCS_READONLY_SCOPE
        );

        let (emit, rx) = channel_emitter();
        engine.handle_input(
            WorkerInput::StartGoogleOAuthLogin(Box::new(GoogleOAuthLoginJob {
                request_id: 3,
                source: GoogleOAuthLoginSource::StoredOrEnv,
                scope: GoogleOAuthScope::DriveReadonly,
            })),
            emit,
        );
        let _ = rx.recv_timeout(Duration::from_secs(5)).expect("auth url 3");
        let (c_emit, c_rx) = channel_emitter();
        engine.handle_input(WorkerInput::CancelGoogleOAuthLogin, c_emit);
        assert!(matches!(
            c_rx.recv_timeout(Duration::from_secs(2))
                .expect("cancelled"),
            WorkerOutput::GoogleOAuthLoginCancelled { request_id: 3 }
        ));
    }

    #[test]
    fn worker_google_oauth_rejects_unavailable_keyring_and_web_client_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let web_json = dir.path().join("web_client.json");
        std::fs::write(&web_json, r#"{"web":{"client_id":"abc"}}"#).expect("write web json");

        let unavail_store = Arc::new(merge_tracks_core::InMemoryGoogleOAuthStore::failing(
            SimulatedKeyringFailure::Unavailable("kein Keyring".to_owned()),
        ));
        let mut unavail_engine = test_oauth_engine(unavail_store, GoogleOAuthEndpoints::default());
        let (emit, rx) = channel_emitter();
        unavail_engine.handle_input(
            WorkerInput::StartGoogleOAuthLogin(Box::new(GoogleOAuthLoginJob {
                request_id: 4,
                source: GoogleOAuthLoginSource::CredentialsFile(web_json.clone()),
                scope: GoogleOAuthScope::DriveReadonly,
            })),
            emit,
        );
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("unavail fail"),
            WorkerOutput::GoogleOAuthFailed {
                request_id: Some(4),
                availability: Some(KeyringAvailability::Unavailable(_)),
                ..
            }
        ));

        let empty_store = Arc::new(merge_tracks_core::InMemoryGoogleOAuthStore::empty());
        let mut empty_engine = test_oauth_engine(empty_store, GoogleOAuthEndpoints::default());
        let (emit, rx) = channel_emitter();
        empty_engine.handle_input(
            WorkerInput::StartGoogleOAuthLogin(Box::new(GoogleOAuthLoginJob {
                request_id: 5,
                source: GoogleOAuthLoginSource::CredentialsFile(web_json),
                scope: GoogleOAuthScope::DriveReadonly,
            })),
            emit,
        );
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("web json fail"),
            WorkerOutput::GoogleOAuthFailed {
                request_id: Some(5),
                ..
            }
        ));
    }

    fn run_logout_with_status(status: u16) -> (WorkerOutput, bool) {
        let rt = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let server = rt.block_on(wiremock::MockServer::start());
        rt.block_on(
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/revoke"))
                .respond_with(wiremock::ResponseTemplate::new(status))
                .mount(&server),
        );
        let store = Arc::new(merge_tracks_core::InMemoryGoogleOAuthStore::with_stored(
            sample_stored_oauth(current_unix_secs() + 3_600),
        ));
        let mut engine = test_oauth_engine(
            Arc::clone(&store),
            GoogleOAuthEndpoints {
                revoke_url: format!("{}/revoke", server.uri()),
                ..GoogleOAuthEndpoints::default()
            },
        );
        let (emit, rx) = channel_emitter();
        engine.handle_input(WorkerInput::LogoutGoogleOAuth, emit);
        let msg = rx.recv_timeout(Duration::from_secs(5)).expect("logout");
        (msg, store.has_stored_cached())
    }

    #[test]
    fn worker_google_oauth_logout_removes_local_entry_even_if_revoke_fails() {
        let (ok_msg, ok_still_stored) = run_logout_with_status(200);
        assert!(matches!(
            ok_msg,
            WorkerOutput::GoogleOAuthLoggedOut {
                removed: true,
                remote_revoked: true,
                remote_warning: None,
            }
        ));
        assert!(!ok_still_stored);

        let (fail_msg, fail_still_stored) = run_logout_with_status(500);
        assert!(matches!(
            fail_msg,
            WorkerOutput::GoogleOAuthLoggedOut {
                removed: true,
                remote_revoked: false,
                remote_warning: Some(_),
            }
        ));
        assert!(!fail_still_stored);
    }
}

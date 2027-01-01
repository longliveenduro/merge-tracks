//! Multimodaler Google-Gemini-REST-Client (`Files API` + `Structured Outputs`).
//!
//! Implementiert [`LlmAnalyzer`] mit:
//! - Authentifizierung ausschließlich über den HTTP-Header `x-goog-api-key`
//!   (niemals als URL-Query-Parameter, niemals in Logs oder Fehlern),
//! - Resumable-Upload über die Gemini Files API, Polling bis `ACTIVE` und
//!   zweistufigem Cleanup-Schutz (explizites `cleanup().await` + `Drop`-Guard),
//! - 2-Schritt-Analyse (`identify_chapter` -> `analyze_merge_plan`) mit
//!   deterministischen OpenAPI-3.0-`responseSchema`-Vorgaben,
//! - Timeouts und exponentiellem Backoff bei HTTP `429`/`5xx` sowie transienten
//!   Transportfehlern.

use std::fmt::{self, Write as _};
use std::path::Path;
use std::time::Duration;

use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, RETRY_AFTER};
use reqwest::redirect::Policy;
use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};
use tracing::{debug, info, warn};
use url::Url;

use crate::config::{
    Config, DEFAULT_LLM_FILE_PROCESSING_TIMEOUT_SECS, DEFAULT_LLM_INITIAL_BACKOFF_MS,
    DEFAULT_LLM_MAX_BACKOFF_MS, DEFAULT_LLM_MAX_RETRIES, DEFAULT_LLM_MODEL,
    DEFAULT_LLM_POLL_INTERVAL_MS, DEFAULT_LLM_TIMEOUT_SECS, DEFAULT_LLM_UPLOAD_TIMEOUT_SECS,
    LlmConfig,
};
use crate::llm::{
    AnalysisRequest, ApiKey, AudioInput, ChapterIdentification, LlmAnalyzer, LlmError,
    REDACTED_MARKER, RawMergeSuggestion, format_toc_entries_for_prompt, redact_secret,
};
use crate::transcript::ChapterEntry;

/// Name der Umgebungsvariable für den Gemini-API-Schlüssel.
pub const GEMINI_API_KEY_ENV: &str = "GEMINI_API_KEY";

/// Standard-Basis-URL der Gemini-REST-API.
pub const DEFAULT_GEMINI_API_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// Verwendete Gemini-API-Version.
pub const GEMINI_API_VERSION: &str = "v1beta";

/// Standard-Modellbezeichner für [`GeminiAnalyzer`].
pub const DEFAULT_GEMINI_MODEL: &str = DEFAULT_LLM_MODEL;

const API_KEY_HEADER: &str = "x-goog-api-key";
const UPLOAD_URL_HEADER: &str = "x-goog-upload-url";
const MAX_ERROR_BODY_CHARS: usize = 500;
const USER_AGENT: &str = concat!("merge-tracks/", env!("CARGO_PKG_VERSION"));

const STEP_A_SYSTEM_INSTRUCTION: &str = "\
Du analysierst den ersten Audio-Track eines Hörbuch-Kapitels zusammen mit einem \
kompakten Inhaltsverzeichnis. Bestimme Buchtitel (`book_title`, niemals ein Buchteil wie \
'Vorrede' oder 'Buch 1'), Kapitelnummer (falls vorhanden), Kapiteltitel (`chapter_title`, \
inkl. ggf. Buchteil wie 'Vorrede - Kapitel 1' oder 'Buch 1 - Kapitel 5'), einen passenden \
Ausgabedateinamen ohne Dateiendung (`output_basename`) im Format \
'<Haupt-Buchtitel> - <Kapiteltitel>' ohne Buch-Untertitel (Leerzeichen, normaler \
ASCII-Bindestrich '-', Original-Groß-/Kleinschreibung, kein snake_case) und den nullbasierten \
`matched_toc_index` aus dem Inhaltsverzeichnis (oder null, falls kein Eintrag passt). \
Wenn im Prompt ein 'Buchtitel laut Transcript' angegeben ist, übernimm dessen Schreibweise exakt. \
Antworte ausschließlich im geforderten JSON-Schema.";

const STEP_B_SYSTEM_INSTRUCTION: &str = "\
Du analysierst alle Audio-Tracks eines Hörbuch-Kapitels zusammen mit dem Transcript und \
den Pausen-Richtlinien. Bestimme die korrekte Track-Reihenfolge (`track_order`), sinnvolle \
Pausen zwischen Tracks (`between_track_pauses`), natürliche interne Schnitt- und Pausenpunkte \
(`internal_splits`) mit Zeitstempel in Sekunden sowie ID3-Metadaten (`metadata`). \
Pausenwerte (`pause_duration_sec`, `duration_sec`) sind die gesamte hörbare Pause an dieser Stelle \
inklusive der bereits vorhandenen Stille; ergänzt wird nur der fehlende Rest. Verwende die Werte \
der Pausen-Richtlinien. Nur wo eine Stelle deutlich nachklingen soll (z. B. nach einer Folge \
rhetorischer Fragen), wähle den Wert „Vor Bonus-Abschnitt“. \
Übernimm bei Buchtitel und Kapiteltitel die exakte Schreibweise aus dem Transcript, sofern vorhanden. \
Setze `metadata.album` auf den vollständigen Buchtitel inkl. Untertitel in Transcript-Schreibweise \
(z. B. 'Morgenröthe - Gedanken über die moralischen Vorurtheile'), `metadata.title` auf den \
Kapiteltitel inkl. ggf. Buchteil (z. B. 'Vorrede - Kapitel 1') und `metadata.description` mit dem \
vollständigen Buchtitel inkl. Untertitel in exakter Transcript-Schreibweise. \
Formatiere `metadata.output_filename` im Format '<Haupt-Buchtitel> - <Kapiteltitel>.mp3' ohne \
Buch-Untertitel mit normalem ASCII-Bindestrich '-', Leerzeichen und Original-Groß-/Kleinschreibung \
(z. B. 'Morgenröthe - Vorrede - Kapitel 1.mp3', kein snake_case). \
Antworte ausschließlich im geforderten JSON-Schema.";

/// Laufzeitkonfiguration für [`GeminiAnalyzer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiConfig {
    /// Basis-URL der API (ohne abschließenden Slash; in Tests auf Mock-Server zeigbar).
    pub base_url: String,
    /// Modellbezeichner (z. B. `"gemini-3.8-flash"`).
    pub model: String,
    /// Timeout für `generateContent`-, Polling- und Delete-Anfragen.
    pub request_timeout: Duration,
    /// Timeout für Start- und Daten-Upload in der Files API.
    pub upload_timeout: Duration,
    /// Maximale Wiederholungsversuche bei HTTP `429`/`5xx` und transienten Transportfehlern.
    pub max_retries: u32,
    /// Initiale Wartezeit für exponentielles Backoff.
    pub initial_backoff: Duration,
    /// Obergrenze für Backoff- und `Retry-After`-Wartezeiten.
    pub max_backoff: Duration,
    /// Intervall zwischen Statusabfragen beim Warten auf `ACTIVE`.
    pub poll_interval: Duration,
    /// Gesamttimeout beim Warten auf den `ACTIVE`-Status einer Datei.
    pub file_processing_timeout: Duration,
}

impl Default for GeminiConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_GEMINI_API_BASE_URL.to_owned(),
            model: DEFAULT_GEMINI_MODEL.to_owned(),
            request_timeout: Duration::from_secs(DEFAULT_LLM_TIMEOUT_SECS),
            upload_timeout: Duration::from_secs(DEFAULT_LLM_UPLOAD_TIMEOUT_SECS),
            max_retries: DEFAULT_LLM_MAX_RETRIES,
            initial_backoff: Duration::from_millis(DEFAULT_LLM_INITIAL_BACKOFF_MS),
            max_backoff: Duration::from_millis(DEFAULT_LLM_MAX_BACKOFF_MS),
            poll_interval: Duration::from_millis(DEFAULT_LLM_POLL_INTERVAL_MS),
            file_processing_timeout: Duration::from_secs(DEFAULT_LLM_FILE_PROCESSING_TIMEOUT_SECS),
        }
    }
}

impl GeminiConfig {
    /// Übernimmt Modell, Timeouts, Retry- und Polling-Parameter aus [`LlmConfig`].
    #[must_use]
    pub fn from_llm_config(llm: &LlmConfig) -> Self {
        Self {
            base_url: DEFAULT_GEMINI_API_BASE_URL.to_owned(),
            model: llm.model.clone(),
            request_timeout: Duration::from_secs(llm.timeout_secs),
            upload_timeout: Duration::from_secs(llm.upload_timeout_secs),
            max_retries: llm.max_retries,
            initial_backoff: Duration::from_millis(llm.initial_backoff_ms),
            max_backoff: Duration::from_millis(llm.max_backoff_ms),
            poll_interval: Duration::from_millis(llm.poll_interval_ms),
            file_processing_timeout: Duration::from_secs(llm.file_processing_timeout_secs),
        }
    }

    /// Erzeugt eine [`GeminiConfig`] aus der Gesamtkonfiguration.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self::from_llm_config(&config.llm)
    }

    /// Prüft Basis-URL, Modellname und alle Zeit-/Backoff-Grenzen.
    pub fn validate(&self) -> Result<(), LlmError> {
        parse_http_base_url(&self.base_url)?;
        validate_model_name(&self.model)?;
        for (field, duration) in [
            ("request_timeout", self.request_timeout),
            ("upload_timeout", self.upload_timeout),
            ("initial_backoff", self.initial_backoff),
            ("poll_interval", self.poll_interval),
            ("file_processing_timeout", self.file_processing_timeout),
        ] {
            ensure_positive_duration(field, duration)?;
        }
        if self.max_backoff < self.initial_backoff {
            return Err(LlmError::InvalidConfig {
                field: "max_backoff",
                reason: "darf nicht kleiner als initial_backoff sein".to_owned(),
            });
        }
        Ok(())
    }
}

/// Asynchroner Gemini-Client für die multimodale 2-Schritt-Analyse.
pub struct GeminiAnalyzer {
    client: Client,
    api_key: ApiKey,
    config: GeminiConfig,
    base_url: Url,
}

impl fmt::Debug for GeminiAnalyzer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiAnalyzer")
            .field("api_key", &REDACTED_MARKER)
            .field("config", &self.config)
            .finish()
    }
}

impl GeminiAnalyzer {
    /// Erstellt einen neuen Client aus explizitem [`ApiKey`] und [`GeminiConfig`].
    pub fn new(api_key: ApiKey, config: GeminiConfig) -> Result<Self, LlmError> {
        config.validate()?;
        let base_url = parse_http_base_url(&config.base_url)?;
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .redirect(Policy::none())
            .build()
            .map_err(|err| LlmError::InvalidConfig {
                field: "http_client",
                reason: redact_secret(&err.to_string(), api_key.expose()),
            })?;
        Ok(Self {
            client,
            api_key,
            config,
            base_url,
        })
    }

    /// Liest den API-Schlüssel aus `GEMINI_API_KEY` und erstellt einen Client.
    pub fn from_env(config: GeminiConfig) -> Result<Self, LlmError> {
        let raw_key = std::env::var(GEMINI_API_KEY_ENV).map_err(|_| LlmError::MissingApiKey {
            env_var: GEMINI_API_KEY_ENV,
        })?;
        Self::new(ApiKey::new(raw_key)?, config)
    }

    /// Erstellt einen Client aus der Gesamtkonfiguration und `GEMINI_API_KEY`.
    pub fn from_app_config(config: &Config) -> Result<Self, LlmError> {
        Self::from_env(GeminiConfig::from_config(config))
    }

    fn new_cleanup_guard(&self) -> UploadedFilesGuard {
        UploadedFilesGuard {
            client: self.client.clone(),
            api_key: self.api_key.clone(),
            base_origin: self.base_origin(),
            request_timeout: self.config.request_timeout,
            files: Vec::new(),
        }
    }

    fn base_origin(&self) -> String {
        self.config.base_url.trim_end_matches('/').to_owned()
    }

    fn upload_start_url(&self) -> String {
        format!("{}/upload/{GEMINI_API_VERSION}/files", self.base_origin())
    }

    fn file_resource_url(&self, file_name: &str) -> String {
        format!("{}/{GEMINI_API_VERSION}/{file_name}", self.base_origin())
    }

    fn generate_content_url(&self) -> String {
        format!(
            "{}/{GEMINI_API_VERSION}/models/{}:generateContent",
            self.base_origin(),
            self.config.model
        )
    }

    async fn identify_chapter_with_guard(
        &self,
        first_track: &AudioInput,
        toc: &[ChapterEntry],
        guard: &mut UploadedFilesGuard,
    ) -> Result<ChapterIdentification, LlmError> {
        let uploaded = self.upload_and_wait_active(first_track, guard).await?;
        let prompt = build_step_a_prompt(first_track, toc);
        let payload = build_generate_request(
            STEP_A_SYSTEM_INSTRUCTION,
            vec![
                file_data_part(&uploaded.mime_type, &uploaded.uri),
                text_part(prompt),
            ],
            chapter_identification_response_schema(),
        );
        let json_text = self
            .generate_structured_json("identify_chapter", &payload)
            .await?;
        let result: ChapterIdentification =
            serde_json::from_str(&json_text).map_err(|err| LlmError::InvalidResponse {
                operation: "identify_chapter",
                reason: format!("JSON passt nicht zu ChapterIdentification: {err}"),
            })?;
        result.validate(toc.len())?;
        Ok(result)
    }

    async fn analyze_merge_plan_with_guard(
        &self,
        request: &AnalysisRequest,
        guard: &mut UploadedFilesGuard,
    ) -> Result<RawMergeSuggestion, LlmError> {
        let mut uploaded_tracks = Vec::with_capacity(request.tracks.len());
        for track in &request.tracks {
            let remote = self.upload_and_wait_active(track, guard).await?;
            uploaded_tracks.push((track, remote));
        }
        let parts = build_step_b_parts(request, &uploaded_tracks);
        let payload = build_generate_request(
            STEP_B_SYSTEM_INSTRUCTION,
            parts,
            merge_suggestion_response_schema(),
        );
        let json_text = self
            .generate_structured_json("analyze_merge_plan", &payload)
            .await?;
        let suggestion: RawMergeSuggestion =
            serde_json::from_str(&json_text).map_err(|err| LlmError::InvalidResponse {
                operation: "analyze_merge_plan",
                reason: format!("JSON passt nicht zu RawMergeSuggestion: {err}"),
            })?;
        suggestion.validate(&request.track_indices())?;
        Ok(suggestion)
    }

    async fn upload_and_wait_active(
        &self,
        input: &AudioInput,
        guard: &mut UploadedFilesGuard,
    ) -> Result<UploadedFile, LlmError> {
        let bytes = tokio::fs::read(&input.path)
            .await
            .map_err(|source| LlmError::AudioRead {
                path: input.path.clone(),
                source,
            })?;
        let display_name = upload_display_name(input);
        let upload_url = self
            .start_resumable_upload(&input.path, &display_name, &input.mime_type, bytes.len())
            .await?;
        let file = self
            .finalize_resumable_upload(&input.path, &upload_url, &input.mime_type, bytes)
            .await?;
        let remote_name = file.name.clone();
        // Sofort registrieren, damit selbst bei Polling-Fehler/Abbruch gelöscht wird.
        guard.push(remote_name);
        self.poll_file_until_active(file).await
    }

    async fn start_resumable_upload(
        &self,
        path: &Path,
        display_name: &str,
        mime_type: &str,
        content_len: usize,
    ) -> Result<Url, LlmError> {
        let url = self.upload_start_url();
        let body = json!({ "file": { "display_name": display_name } });
        let content_len_str = content_len.to_string();
        let response = self
            .execute_with_retry("files_upload_start", self.config.upload_timeout, || {
                self.client
                    .post(&url)
                    .header(API_KEY_HEADER, self.api_key.expose())
                    .header(CONTENT_TYPE, "application/json")
                    .header("X-Goog-Upload-Protocol", "resumable")
                    .header("X-Goog-Upload-Command", "start")
                    .header("X-Goog-Upload-Header-Content-Length", &content_len_str)
                    .header("X-Goog-Upload-Header-Content-Type", mime_type)
                    .json(&body)
            })
            .await?;
        extract_upload_url(path, response.headers(), self.api_key.expose())
    }

    async fn finalize_resumable_upload(
        &self,
        path: &Path,
        upload_url: &Url,
        mime_type: &str,
        bytes: Vec<u8>,
    ) -> Result<FileResource, LlmError> {
        let same_origin = upload_url.origin() == self.base_url.origin();
        let content_len_str = bytes.len().to_string();
        let response = self
            .execute_with_retry("files_upload_finalize", self.config.upload_timeout, || {
                let mut req = self
                    .client
                    .post(upload_url.as_str())
                    .header(CONTENT_LENGTH, &content_len_str)
                    .header(CONTENT_TYPE, mime_type)
                    .header("X-Goog-Upload-Offset", "0")
                    .header("X-Goog-Upload-Command", "upload, finalize");
                if same_origin {
                    req = req.header(API_KEY_HEADER, self.api_key.expose());
                }
                req.body(bytes.clone())
            })
            .await?;
        let text =
            read_response_text(response, "files_upload_finalize", self.api_key.expose()).await?;
        let resource = parse_file_resource("files_upload_finalize", &text, path)?;
        info!(file_name = %resource.name, "Audio-Datei zur Gemini Files API hochgeladen");
        Ok(resource)
    }

    async fn poll_file_until_active(
        &self,
        initial: FileResource,
    ) -> Result<UploadedFile, LlmError> {
        let deadline = Instant::now() + self.config.file_processing_timeout;
        let mut current = initial;
        loop {
            match evaluate_file_state(&current, self.api_key.expose())? {
                FilePollStep::Ready(uploaded) => return Ok(uploaded),
                FilePollStep::Pending => {
                    if Instant::now() >= deadline {
                        return Err(LlmError::FileProcessingTimeout {
                            file_name: current.name,
                            timeout_secs: self.config.file_processing_timeout.as_secs(),
                        });
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    sleep(self.config.poll_interval.min(remaining)).await;
                    current = self.fetch_file_status(&current.name).await?;
                }
            }
        }
    }

    async fn fetch_file_status(&self, file_name: &str) -> Result<FileResource, LlmError> {
        let url = self.file_resource_url(file_name);
        let response = self
            .execute_with_retry("files_get", self.config.request_timeout, || {
                self.client
                    .get(&url)
                    .header(API_KEY_HEADER, self.api_key.expose())
            })
            .await?;
        let text = read_response_text(response, "files_get", self.api_key.expose()).await?;
        parse_file_resource("files_get", &text, Path::new(file_name))
    }

    async fn generate_structured_json(
        &self,
        operation: &'static str,
        payload: &Value,
    ) -> Result<String, LlmError> {
        let url = self.generate_content_url();
        let response = self
            .execute_with_retry(operation, self.config.request_timeout, || {
                self.client
                    .post(&url)
                    .header(API_KEY_HEADER, self.api_key.expose())
                    .json(payload)
            })
            .await?;
        let body = read_response_text(response, operation, self.api_key.expose()).await?;
        let parsed: GenerateContentResponse =
            serde_json::from_str(&body).map_err(|err| LlmError::InvalidResponse {
                operation,
                reason: format!("generateContent-Antwort konnte nicht geparst werden: {err}"),
            })?;
        extract_candidate_json_text(operation, &parsed)
    }

    async fn execute_with_retry<F>(
        &self,
        operation: &'static str,
        attempt_timeout: Duration,
        build_request: F,
    ) -> Result<Response, LlmError>
    where
        F: Fn() -> reqwest::RequestBuilder,
    {
        let max_attempts = self.config.max_retries.saturating_add(1);
        for attempt in 0..max_attempts {
            let outcome = send_once(&build_request, attempt_timeout, self.api_key.expose()).await;
            let ctx = RetryAttemptContext {
                operation,
                attempt_timeout,
                attempt,
                max_attempts,
            };
            match self.classify_attempt(ctx, outcome).await? {
                AttemptAction::Return(response) => return Ok(response),
                AttemptAction::Retry(delay) => {
                    debug!(
                        operation,
                        attempt = attempt + 1,
                        max_attempts,
                        delay_ms = delay.as_millis(),
                        "Wiederhole API-Aufruf nach transientem Fehler"
                    );
                    sleep(delay).await;
                }
            }
        }
        Err(LlmError::HttpTransport {
            operation,
            reason: "Keine weiteren Wiederholungsversuche verfügbar".to_owned(),
        })
    }

    async fn classify_attempt(
        &self,
        ctx: RetryAttemptContext,
        outcome: SendOutcome,
    ) -> Result<AttemptAction, LlmError> {
        let can_retry = ctx.can_retry();
        match outcome {
            SendOutcome::Response(response) => self.classify_response(ctx, response).await,
            SendOutcome::Timeout => {
                if can_retry {
                    Ok(AttemptAction::Retry(self.backoff_for_attempt(ctx.attempt)))
                } else {
                    Err(LlmError::Timeout {
                        operation: ctx.operation,
                        timeout_secs: ctx.attempt_timeout.as_secs(),
                    })
                }
            }
            SendOutcome::Transport { reason, retryable } => {
                if retryable && can_retry {
                    Ok(AttemptAction::Retry(self.backoff_for_attempt(ctx.attempt)))
                } else {
                    Err(LlmError::HttpTransport {
                        operation: ctx.operation,
                        reason,
                    })
                }
            }
        }
    }

    async fn classify_response(
        &self,
        ctx: RetryAttemptContext,
        response: Response,
    ) -> Result<AttemptAction, LlmError> {
        let can_retry = ctx.can_retry();
        let status = response.status();
        if status.is_success() {
            return Ok(AttemptAction::Return(response));
        }
        let retry_after = parse_retry_after_header(response.headers());
        let message = read_sanitized_error_body(response, self.api_key.expose()).await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            if can_retry {
                let delay = retry_after
                    .map(|d| d.min(self.config.max_backoff))
                    .unwrap_or_else(|| self.backoff_for_attempt(ctx.attempt));
                return Ok(AttemptAction::Retry(delay));
            }
            return Err(LlmError::RateLimited {
                operation: ctx.operation,
                attempts: ctx.max_attempts,
                message,
            });
        }
        if status.is_server_error() && can_retry {
            let delay = retry_after
                .map(|d| d.min(self.config.max_backoff))
                .unwrap_or_else(|| self.backoff_for_attempt(ctx.attempt));
            return Ok(AttemptAction::Retry(delay));
        }
        Err(LlmError::ApiHttpStatus {
            operation: ctx.operation,
            status: status.as_u16(),
            message,
        })
    }

    fn backoff_for_attempt(&self, attempt: u32) -> Duration {
        compute_exponential_backoff(
            self.config.initial_backoff,
            self.config.max_backoff,
            attempt,
        )
    }
}

#[async_trait::async_trait]
impl LlmAnalyzer for GeminiAnalyzer {
    fn provider_name(&self) -> &'static str {
        "gemini"
    }

    async fn identify_chapter(
        &self,
        first_track: &AudioInput,
        toc: &[ChapterEntry],
    ) -> Result<ChapterIdentification, LlmError> {
        first_track.validate()?;
        let mut guard = self.new_cleanup_guard();
        let result = self
            .identify_chapter_with_guard(first_track, toc, &mut guard)
            .await;
        guard.cleanup().await;
        result
    }

    async fn analyze_merge_plan(
        &self,
        request: &AnalysisRequest,
    ) -> Result<RawMergeSuggestion, LlmError> {
        request.validate()?;
        let mut guard = self.new_cleanup_guard();
        let result = self
            .analyze_merge_plan_with_guard(request, &mut guard)
            .await;
        guard.cleanup().await;
        result
    }
}

/// Zweistufiger Cleanup-Guard für Dateien in der Gemini Files API.
///
/// Auf regulären Erfolgs- und Fehlerpfaden wird [`Self::cleanup`] direkt
/// abgewartet. Wird die Future unerwartet abgebrochen, übernimmt `Drop` das
/// Best-Effort-Löschen im aktuellen Tokio-Runtime-Kontext.
struct UploadedFilesGuard {
    client: Client,
    api_key: ApiKey,
    base_origin: String,
    request_timeout: Duration,
    files: Vec<String>,
}

impl UploadedFilesGuard {
    fn push(&mut self, file_name: String) {
        self.files.push(file_name);
    }

    async fn cleanup(&mut self) {
        let pending = std::mem::take(&mut self.files);
        let ctx = FileDeleteContext {
            client: &self.client,
            api_key: &self.api_key,
            base_origin: &self.base_origin,
            request_timeout: self.request_timeout,
        };
        delete_files_reverse(&ctx, pending).await;
    }
}

impl Drop for UploadedFilesGuard {
    fn drop(&mut self) {
        if self.files.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.files);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!(
                count = pending.len(),
                "Kein aktiver Tokio-Runtime-Handle für Drop-Cleanup der Gemini-Dateien"
            );
            return;
        };
        let client = self.client.clone();
        let api_key = self.api_key.clone();
        let base_origin = self.base_origin.clone();
        let request_timeout = self.request_timeout;
        handle.spawn(async move {
            let ctx = FileDeleteContext {
                client: &client,
                api_key: &api_key,
                base_origin: &base_origin,
                request_timeout,
            };
            delete_files_reverse(&ctx, pending).await;
        });
    }
}

struct FileDeleteContext<'a> {
    client: &'a Client,
    api_key: &'a ApiKey,
    base_origin: &'a str,
    request_timeout: Duration,
}

async fn delete_files_reverse(ctx: &FileDeleteContext<'_>, files: Vec<String>) {
    for file_name in files.into_iter().rev() {
        delete_single_file(ctx, &file_name).await;
    }
}

async fn delete_single_file(ctx: &FileDeleteContext<'_>, file_name: &str) {
    let url = format!("{}/{GEMINI_API_VERSION}/{file_name}", ctx.base_origin);
    let result = timeout(
        ctx.request_timeout,
        ctx.client
            .delete(&url)
            .header(API_KEY_HEADER, ctx.api_key.expose())
            .send(),
    )
    .await;
    log_delete_outcome(file_name, ctx.api_key.expose(), result);
}

fn log_delete_outcome(
    file_name: &str,
    secret: &str,
    result: Result<Result<Response, reqwest::Error>, tokio::time::error::Elapsed>,
) {
    match result {
        Ok(Ok(response)) => log_delete_response_status(file_name, response.status()),
        Ok(Err(err)) => {
            let reason = redact_secret(&err.to_string(), secret);
            warn!(
                file_name = %file_name,
                reason = %reason,
                "Transportfehler beim Löschen der Gemini-Datei"
            );
        }
        Err(_) => {
            warn!(
                file_name = %file_name,
                "Timeout beim Löschen der hochgeladenen Gemini-Datei"
            );
        }
    }
}

fn log_delete_response_status(file_name: &str, status: StatusCode) {
    if status.is_success() {
        debug!(file_name = %file_name, "Hochgeladene Gemini-Datei gelöscht");
    } else if status == StatusCode::NOT_FOUND {
        debug!(file_name = %file_name, "Gemini-Datei war bereits gelöscht (HTTP 404)");
    } else {
        warn!(
            file_name = %file_name,
            status = status.as_u16(),
            "Löschen der hochgeladenen Gemini-Datei fehlgeschlagen"
        );
    }
}

#[derive(Clone, Copy)]
struct RetryAttemptContext {
    operation: &'static str,
    attempt_timeout: Duration,
    attempt: u32,
    max_attempts: u32,
}

impl RetryAttemptContext {
    const fn can_retry(self) -> bool {
        self.attempt + 1 < self.max_attempts
    }
}

enum SendOutcome {
    Response(Response),
    Timeout,
    Transport { reason: String, retryable: bool },
}

enum AttemptAction {
    Return(Response),
    Retry(Duration),
}

enum FilePollStep {
    Ready(UploadedFile),
    Pending,
}

#[derive(Debug)]
struct UploadedFile {
    uri: String,
    mime_type: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FileEnvelope {
    Wrapped { file: FileResource },
    Direct(FileResource),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileResource {
    name: String,
    #[serde(default)]
    uri: String,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<FileProcessingErrorDetail>,
}

#[derive(Debug, Deserialize)]
struct FileProcessingErrorDetail {
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenerateContentResponse {
    #[serde(default)]
    candidates: Vec<Candidate>,
    #[serde(default)]
    prompt_feedback: Option<PromptFeedback>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptFeedback {
    #[serde(default)]
    block_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    #[serde(default)]
    content: Option<CandidateContent>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CandidateContent {
    #[serde(default)]
    parts: Vec<CandidatePart>,
}

#[derive(Debug, Deserialize)]
struct CandidatePart {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thought: Option<bool>,
}

async fn send_once<F>(build_request: &F, attempt_timeout: Duration, secret: &str) -> SendOutcome
where
    F: Fn() -> reqwest::RequestBuilder,
{
    match timeout(attempt_timeout, build_request().send()).await {
        Ok(Ok(response)) => SendOutcome::Response(response),
        Ok(Err(err)) => SendOutcome::Transport {
            retryable: err.is_timeout() || err.is_connect(),
            reason: redact_secret(&err.to_string(), secret),
        },
        Err(_) => SendOutcome::Timeout,
    }
}

fn parse_http_base_url(raw: &str) -> Result<Url, LlmError> {
    let parsed = Url::parse(raw.trim()).map_err(|err| LlmError::InvalidConfig {
        field: "base_url",
        reason: err.to_string(),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(LlmError::InvalidConfig {
            field: "base_url",
            reason: "muss http:// oder https:// verwenden".to_owned(),
        });
    }
    if parsed.host_str().is_none() {
        return Err(LlmError::InvalidConfig {
            field: "base_url",
            reason: "Hostname fehlt".to_owned(),
        });
    }
    Ok(parsed)
}

fn validate_model_name(model: &str) -> Result<(), LlmError> {
    let invalid = model.trim().is_empty()
        || model.chars().any(char::is_whitespace)
        || ['/', '?', '#', '&'].iter().any(|ch| model.contains(*ch))
        || model.contains("..");
    if invalid {
        return Err(LlmError::InvalidConfig {
            field: "model",
            reason: format!("ungültiger Modellbezeichner '{model}'"),
        });
    }
    Ok(())
}

fn ensure_positive_duration(field: &'static str, duration: Duration) -> Result<(), LlmError> {
    if duration.is_zero() {
        return Err(LlmError::InvalidConfig {
            field,
            reason: "muss größer als 0 sein".to_owned(),
        });
    }
    Ok(())
}

fn upload_display_name(input: &AudioInput) -> String {
    input
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .map_or_else(
            || format!("track{}.mp3", input.track_index),
            ToOwned::to_owned,
        )
}

fn extract_upload_url(path: &Path, headers: &HeaderMap, secret: &str) -> Result<Url, LlmError> {
    let raw = headers
        .get(UPLOAD_URL_HEADER)
        .ok_or_else(|| LlmError::FileUploadFailed {
            path: path.to_path_buf(),
            reason: format!("Antwort-Header '{UPLOAD_URL_HEADER}' fehlt"),
        })?
        .to_str()
        .map_err(|_| LlmError::FileUploadFailed {
            path: path.to_path_buf(),
            reason: format!("Header '{UPLOAD_URL_HEADER}' enthält ungültige Zeichen"),
        })?;
    let parsed = Url::parse(raw).map_err(|err| LlmError::FileUploadFailed {
        path: path.to_path_buf(),
        reason: redact_secret(&format!("Ungültige Upload-URL: {err}"), secret),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(LlmError::FileUploadFailed {
            path: path.to_path_buf(),
            reason: "Upload-URL muss http:// oder https:// verwenden".to_owned(),
        });
    }
    Ok(parsed)
}

fn parse_file_resource(
    operation: &'static str,
    body: &str,
    path: &Path,
) -> Result<FileResource, LlmError> {
    let envelope: FileEnvelope =
        serde_json::from_str(body).map_err(|err| LlmError::InvalidResponse {
            operation,
            reason: format!("File-Antwort konnte nicht geparst werden: {err}"),
        })?;
    let resource = match envelope {
        FileEnvelope::Wrapped { file } => file,
        FileEnvelope::Direct(file) => file,
    };
    validate_remote_file_name(&resource.name, path)?;
    Ok(resource)
}

fn validate_remote_file_name(name: &str, path: &Path) -> Result<(), LlmError> {
    let Some(suffix) = name.strip_prefix("files/") else {
        return Err(LlmError::FileUploadFailed {
            path: path.to_path_buf(),
            reason: format!("Unerwarteter Remote-Dateiname '{name}' (erwartet 'files/...')"),
        });
    };
    if !is_valid_remote_file_id(suffix) {
        return Err(LlmError::FileUploadFailed {
            path: path.to_path_buf(),
            reason: format!("Ungültige Remote-Datei-ID in '{name}'"),
        });
    }
    Ok(())
}

fn is_valid_remote_file_id(suffix: &str) -> bool {
    const FORBIDDEN: &[char] = &['/', '\\', '?', '#'];
    !suffix.is_empty()
        && !suffix.contains("..")
        && !suffix
            .chars()
            .any(|ch| ch.is_whitespace() || FORBIDDEN.contains(&ch))
}

fn evaluate_file_state(resource: &FileResource, secret: &str) -> Result<FilePollStep, LlmError> {
    match resource.state.as_deref() {
        Some("ACTIVE") => {
            if resource.uri.trim().is_empty() {
                return Err(LlmError::InvalidResponse {
                    operation: "files_get",
                    reason: format!("Datei '{}' ist ACTIVE, aber 'uri' fehlt", resource.name),
                });
            }
            Ok(FilePollStep::Ready(UploadedFile {
                uri: resource.uri.clone(),
                mime_type: resource
                    .mime_type
                    .clone()
                    .filter(|mime| !mime.trim().is_empty())
                    .unwrap_or_else(|| crate::llm::DEFAULT_AUDIO_MIME_TYPE.to_owned()),
            }))
        }
        Some("FAILED") => {
            let detail = resource
                .error
                .as_ref()
                .and_then(|err| err.message.as_deref())
                .unwrap_or("Unbekannter Verarbeitungsfehler");
            Err(LlmError::FileProcessingFailed {
                file_name: resource.name.clone(),
                reason: redact_secret(detail, secret),
            })
        }
        Some("PROCESSING") | Some("STATE_UNSPECIFIED") | None => Ok(FilePollStep::Pending),
        Some(other) => Err(LlmError::FileProcessingFailed {
            file_name: resource.name.clone(),
            reason: format!("Unbekannter Dateistatus '{other}'"),
        }),
    }
}

async fn read_response_text(
    response: Response,
    operation: &'static str,
    secret: &str,
) -> Result<String, LlmError> {
    response
        .text()
        .await
        .map_err(|err| LlmError::HttpTransport {
            operation,
            reason: redact_secret(&err.to_string(), secret),
        })
}

async fn read_sanitized_error_body(response: Response, secret: &str) -> String {
    let raw = response.text().await.unwrap_or_default();
    let redacted = redact_secret(raw.trim(), secret);
    if redacted.is_empty() {
        return "keine Fehlerbeschreibung im Antwortbody".to_owned();
    }
    truncate_chars(&redacted, MAX_ERROR_BODY_CHARS)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn parse_retry_after_header(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    let seconds = value.parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds))
}

fn compute_exponential_backoff(initial: Duration, max: Duration, attempt: u32) -> Duration {
    let shift = attempt.min(30);
    let factor = 1u32 << shift;
    initial.saturating_mul(factor).min(max)
}

fn unique_toc_book_titles(toc: &[ChapterEntry]) -> Vec<&str> {
    let mut titles = Vec::new();
    for entry in toc {
        let Some(title) = entry
            .book_title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        if !titles.contains(&title) {
            titles.push(title);
        }
    }
    titles
}

fn build_step_a_prompt(first_track: &AudioInput, toc: &[ChapterEntry]) -> String {
    let mut prompt = String::new();
    let _ = writeln!(
        prompt,
        "Erster Audio-Track: Track {} ({}).",
        first_track.track_index,
        upload_display_name(first_track)
    );
    let book_titles = unique_toc_book_titles(toc);
    if !book_titles.is_empty() {
        let _ = writeln!(
            prompt,
            "\nBuchtitel laut Transcript (Schreibweise exakt beibehalten): {}",
            book_titles.join(" | ")
        );
    }
    prompt.push_str("\nInhaltsverzeichnis:\n");
    if toc.is_empty() {
        prompt.push_str("(leer – setze matched_toc_index auf null)");
    } else {
        prompt.push_str(&format_toc_entries_for_prompt(toc));
    }
    prompt
}

fn build_step_b_parts(
    request: &AnalysisRequest,
    uploaded_tracks: &[(&AudioInput, UploadedFile)],
) -> Vec<Value> {
    let mut parts = Vec::with_capacity(uploaded_tracks.len() * 2 + 2);
    for (track, remote) in uploaded_tracks {
        parts.push(text_part(format_uploaded_track_label(track)));
        parts.push(file_data_part(&remote.mime_type, &remote.uri));
    }
    parts.push(text_part(build_step_b_prompt_text(request)));
    parts
}

fn format_uploaded_track_label(track: &AudioInput) -> String {
    let name = upload_display_name(track);
    match track.duration_sec {
        Some(duration) => format!(
            "Audio-Track {} ({name}, Dauer: {duration:.2} s)",
            track.track_index
        ),
        None => format!("Audio-Track {} ({name})", track.track_index),
    }
}

fn build_step_b_prompt_text(request: &AnalysisRequest) -> String {
    let mut prompt = request.rendered_prompt.clone();
    if let Some(chapter) = &request.chapter {
        let _ = write!(
            prompt,
            "\n\nErkanntes Kapitel (Schritt A): {} – {}",
            chapter.book_title, chapter.chapter_title
        );
        if let Some(number) = chapter.chapter_number {
            let _ = write!(prompt, " (Kapitelnummer: {number})");
        }
        if let Some(toc_index) = chapter.matched_toc_index {
            let _ = write!(prompt, " [TOC-Index: {toc_index}]");
        }
    }
    if let Some(excerpt) = request.transcript_excerpt.as_deref() {
        let trimmed = excerpt.trim();
        if !trimmed.is_empty() && !request.rendered_prompt.contains(trimmed) {
            let _ = write!(prompt, "\n\nExtrahierter Kapiteltext:\n{trimmed}");
        }
    }
    prompt
}

fn text_part(text: impl Into<String>) -> Value {
    json!({ "text": text.into() })
}

fn file_data_part(mime_type: &str, file_uri: &str) -> Value {
    json!({
        "fileData": {
            "mimeType": mime_type,
            "fileUri": file_uri
        }
    })
}

fn build_generate_request(
    system_instruction: &str,
    parts: Vec<Value>,
    response_schema: Value,
) -> Value {
    json!({
        "systemInstruction": {
            "parts": [text_part(system_instruction)]
        },
        "contents": [{
            "role": "user",
            "parts": parts
        }],
        "generationConfig": {
            "responseMimeType": "application/json",
            "responseSchema": response_schema
        }
    })
}

fn extract_candidate_json_text(
    operation: &'static str,
    response: &GenerateContentResponse,
) -> Result<String, LlmError> {
    let Some(candidate) = response.candidates.first() else {
        let block_reason = response
            .prompt_feedback
            .as_ref()
            .and_then(|feedback| feedback.block_reason.clone());
        return Err(LlmError::EmptyResponse {
            operation,
            finish_reason: block_reason,
        });
    };
    let mut combined = String::new();
    if let Some(content) = &candidate.content {
        for part in &content.parts {
            if part.thought == Some(true) {
                continue;
            }
            if let Some(text) = &part.text {
                combined.push_str(text);
            }
        }
    }
    let cleaned = strip_json_code_fence(&combined);
    if cleaned.is_empty() {
        return Err(LlmError::EmptyResponse {
            operation,
            finish_reason: candidate.finish_reason.clone(),
        });
    }
    Ok(cleaned.to_owned())
}

fn strip_json_code_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(after_open) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let Some(body_start) = after_open.find('\n') else {
        return trimmed;
    };
    let body = &after_open[body_start + 1..];
    body.strip_suffix("```").map_or(trimmed, str::trim)
}

/// Flaches OpenAPI-3.0-`responseSchema` für Schritt A ([`ChapterIdentification`]).
#[must_use]
pub fn chapter_identification_response_schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "book_title": { "type": "STRING", "description": "Name des Buches inkl. ggf. Untertitel (exakte Schreibweise aus dem Transcript; niemals ein Buchteil wie 'Vorrede' oder 'Buch 1')." },
            "chapter_number": { "type": "INTEGER", "nullable": true, "description": "Kapitelnummer, falls erkennbar." },
            "chapter_title": { "type": "STRING", "description": "Name bzw. Überschrift des Kapitels inkl. ggf. Buchteil (z. B. 'Vorrede - Kapitel 1')." },
            "output_basename": { "type": "STRING", "description": "Zieldateiname ohne .mp3-Endung im Format '<Haupt-Buchtitel> - <Kapiteltitel>' ohne Buch-Untertitel mit Leerzeichen und ASCII-Bindestrich '-' (kein snake_case)." },
            "matched_toc_index": { "type": "INTEGER", "nullable": true, "description": "Nullbasierter Index im Inhaltsverzeichnis." },
            "reasoning": { "type": "STRING", "description": "Kurze Begründung der Zuordnung." }
        },
        "required": ["book_title", "chapter_title", "output_basename", "reasoning"]
    })
}

/// Flaches OpenAPI-3.0-`responseSchema` für Schritt B ([`RawMergeSuggestion`]).
#[must_use]
pub fn merge_suggestion_response_schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "track_order": {
                "type": "ARRAY",
                "items": { "type": "INTEGER" },
                "description": "Reihenfolge der Track-Indizes."
            },
            "between_track_pauses": between_track_pauses_schema(),
            "internal_splits": internal_splits_schema(),
            "metadata": suggested_metadata_schema(),
            "notes": {
                "type": "ARRAY",
                "items": { "type": "STRING" },
                "description": "Optionale Hinweise für den Review-Schritt."
            }
        },
        "required": ["track_order", "between_track_pauses", "internal_splits", "metadata", "notes"]
    })
}

fn total_pause_schema() -> Value {
    json!({
        "type": "NUMBER",
        "description": "Gesamte hörbare Pause in Sekunden inklusive vorhandener Stille."
    })
}

fn between_track_pauses_schema() -> Value {
    json!({
        "type": "ARRAY",
        "items": {
            "type": "OBJECT",
            "properties": {
                "after_track_index": { "type": "INTEGER" },
                "duration_sec": total_pause_schema(),
                "reason": { "type": "STRING" }
            },
            "required": ["after_track_index", "duration_sec", "reason"]
        }
    })
}

fn internal_splits_schema() -> Value {
    json!({
        "type": "ARRAY",
        "items": {
            "type": "OBJECT",
            "properties": {
                "track_index": { "type": "INTEGER" },
                "llm_timestamp_sec": { "type": "NUMBER" },
                "pause_duration_sec": total_pause_schema(),
                "anchor_before": { "type": "STRING" },
                "anchor_after": { "type": "STRING" },
                "reason": { "type": "STRING" }
            },
            "required": [
                "track_index",
                "llm_timestamp_sec",
                "pause_duration_sec",
                "anchor_before",
                "anchor_after",
                "reason"
            ]
        }
    })
}

fn suggested_metadata_schema() -> Value {
    json!({
        "type": "OBJECT",
        "properties": {
            "title": { "type": "STRING", "description": "Kapiteltitel inkl. ggf. Buchteil (z. B. 'Vorrede - Kapitel 1')." },
            "album": { "type": "STRING", "description": "Vollständiger Buchtitel inkl. Untertitel in exakter Transcript-Schreibweise." },
            "artist": { "type": "STRING" },
            "album_artist": { "type": "STRING" },
            "description": { "type": "STRING", "description": "Ausführliche Beschreibung mit vollständigem Buchtitel inkl. Untertitel in exakter Transcript-Schreibweise." },
            "track_number": { "type": "INTEGER", "nullable": true },
            "output_filename": {
                "type": "STRING",
                "description": "Zieldateiname im Format '<Haupt-Buchtitel> - <Kapiteltitel>.mp3' ohne Buch-Untertitel mit Leerzeichen und ASCII-Bindestrich '-' (kein snake_case)."
            }
        },
        "required": ["title", "album", "artist", "album_artist", "description", "output_filename"]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_config_validation_rejects_bad_urls_models_and_backoff() {
        let valid = GeminiConfig::default();
        assert_eq!(valid.model, "gemini-3.8-flash");
        assert!(valid.validate().is_ok());

        let mut bad_url = valid.clone();
        bad_url.base_url = "ftp://example.com".to_owned();
        assert!(matches!(
            bad_url.validate(),
            Err(LlmError::InvalidConfig {
                field: "base_url",
                ..
            })
        ));

        let mut bad_model = valid.clone();
        bad_model.model = "models/gemini".to_owned();
        assert!(matches!(
            bad_model.validate(),
            Err(LlmError::InvalidConfig { field: "model", .. })
        ));

        let mut bad_backoff = valid;
        bad_backoff.initial_backoff = Duration::from_secs(5);
        bad_backoff.max_backoff = Duration::from_secs(1);
        assert!(matches!(
            bad_backoff.validate(),
            Err(LlmError::InvalidConfig {
                field: "max_backoff",
                ..
            })
        ));
    }

    #[test]
    fn exponential_backoff_clamps_and_handles_large_attempts() {
        let initial = Duration::from_millis(200);
        let max = Duration::from_millis(1_000);
        assert_eq!(
            compute_exponential_backoff(initial, max, 0),
            Duration::from_millis(200)
        );
        assert_eq!(
            compute_exponential_backoff(initial, max, 1),
            Duration::from_millis(400)
        );
        assert_eq!(
            compute_exponential_backoff(initial, max, 2),
            Duration::from_millis(800)
        );
        assert_eq!(compute_exponential_backoff(initial, max, 3), max);
        assert_eq!(compute_exponential_backoff(initial, max, 100), max);
    }

    #[test]
    fn strip_json_code_fence_handles_plain_and_fenced_json() {
        assert_eq!(strip_json_code_fence(r#" {"a":1} "#), r#"{"a":1}"#);
        assert_eq!(
            strip_json_code_fence("```json\n{\"a\":1}\n```"),
            r#"{"a":1}"#
        );
        assert_eq!(strip_json_code_fence("```\n{\"a\":1}\n```"), r#"{"a":1}"#);
    }

    #[test]
    fn response_schemas_use_flat_openapi_uppercase_types_without_refs() {
        for schema in [
            chapter_identification_response_schema(),
            merge_suggestion_response_schema(),
        ] {
            let serialized = schema.to_string();
            assert!(!serialized.contains("$ref"), "schema must not use $ref");
            assert_eq!(schema["type"], "OBJECT");
        }
    }

    #[test]
    fn remote_file_name_validation_rejects_traversal_and_queries() {
        assert!(validate_remote_file_name("files/abc-123", Path::new("t.mp3")).is_ok());
        for bad in [
            "other/abc",
            "files/",
            "files/../secret",
            "files/a?key=1",
            "files/a/b",
        ] {
            assert!(
                validate_remote_file_name(bad, Path::new("t.mp3")).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    fn toc_entry_with_book(toc_index: usize, book_title: Option<&str>) -> ChapterEntry {
        ChapterEntry {
            toc_index,
            kind: crate::transcript::ChapterKind::Chapter(toc_index as u32 + 1),
            chapter_number: Some(toc_index as u32 + 1),
            heading: format!("Kapitel {}", toc_index + 1),
            canonical_title: format!("Kapitel {}", toc_index + 1),
            subtitle: None,
            annotation: None,
            book_title: book_title.map(str::to_owned),
            part_title: None,
            track_number: toc_index as u32 + 1,
            has_bonus_section: false,
            bonus_heading: None,
            alternative_count: 0,
        }
    }

    #[test]
    fn step_a_prompt_includes_deduplicated_transcript_book_title() {
        let track = AudioInput::from_path(1, "track1.mp3");

        let single = vec![
            toc_entry_with_book(0, Some("Der Antichrist - Fluch auf das Christenthum")),
            toc_entry_with_book(1, Some("  Der Antichrist - Fluch auf das Christenthum  ")),
        ];
        let single_prompt = build_step_a_prompt(&track, &single);
        assert_eq!(
            single_prompt
                .matches("Buchtitel laut Transcript (Schreibweise exakt beibehalten): Der Antichrist - Fluch auf das Christenthum")
                .count(),
            1
        );
        assert!(!single_prompt.contains(" | "));

        let multi = vec![
            toc_entry_with_book(0, Some("Buch A")),
            toc_entry_with_book(1, Some("Buch B")),
            toc_entry_with_book(2, Some("Buch A")),
        ];
        let multi_prompt = build_step_a_prompt(&track, &multi);
        assert!(multi_prompt.contains(
            "Buchtitel laut Transcript (Schreibweise exakt beibehalten): Buch A | Buch B"
        ));

        let empty_titles = vec![
            toc_entry_with_book(0, None),
            toc_entry_with_book(1, Some("   ")),
        ];
        let empty_prompt = build_step_a_prompt(&track, &empty_titles);
        assert!(!empty_prompt.contains("Buchtitel laut Transcript"));
    }

    #[test]
    fn response_schemas_describe_expected_filename_format() {
        let step_a = chapter_identification_response_schema();
        let step_a_desc = step_a["properties"]["output_basename"]["description"]
            .as_str()
            .expect("output_basename description");
        assert!(step_a_desc.contains("<Haupt-Buchtitel> - <Kapiteltitel>"));
        assert!(step_a_desc.contains("ohne Buch-Untertitel"));
        assert!(step_a_desc.contains("snake_case"));

        let step_b = merge_suggestion_response_schema();
        let step_b_desc =
            step_b["properties"]["metadata"]["properties"]["output_filename"]["description"]
                .as_str()
                .expect("output_filename description");
        assert!(step_b_desc.contains("<Haupt-Buchtitel> - <Kapiteltitel>.mp3"));
        assert!(step_b_desc.contains("ohne Buch-Untertitel"));
        assert!(step_b_desc.contains("snake_case"));
    }
}

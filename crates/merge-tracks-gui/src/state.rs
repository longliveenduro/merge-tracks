//! Headless-testbare Domänenlogik für die native Wayland-GUI (`merge-tracks-gui`).
//!
//! Sämtliche Typen und Helfer in diesem Modul arbeiten ohne GTK-Initialisierung
//! und decken API-Key-Auflösung, Konfiguration, Drag-&-Drop-Klassifizierung,
//! Live-Discovery-Vorschau, Fortschrittstracking, Plan-Zusammenfassung und
//! verständliche deutsche Fehlermeldungen ab.

use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use merge_tracks_core::config::{
    DEFAULT_LLM_MODEL, DEFAULT_PROMPT_TEMPLATE, PausePolicy, PausePolicyOverrides, PromptOverrides,
    validate_prompt_template,
};
use merge_tracks_core::{
    AnalysisOutcome, AnalyzeRequest, ApiKey, AudioMetadata, Confidence, Config, ConfigOverrides,
    DiscoveryWarning, ExportProgress, GEMINI_API_KEY_ENV, InternalSplit, KeyringAvailability,
    LlmConfig, LlmOverrides, MergePlan, PipelineError, PipelineEvent, PipelineStage,
    PipelineWarning, TrackInfo, TranscriptInput, UserConfigSource, discover_directory,
    format_pause_with_original, is_google_doc_url, load_pipeline_config, parse_track_filename,
    reset_user_pause_policy, save_user_llm_model, save_user_pause_policy,
    save_user_prompt_template,
};

pub use merge_tracks_core::read_env_api_key;

use crate::input_memory::output_folder;

const REDACTED_MARKER: &str = "[REDACTED]";
const COVER_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg"];
const TRANSCRIPT_EXTENSIONS: &[&str] = &["txt", "md"];
const PLAN_EXTENSIONS: &[&str] = &["json", "toml"];

/// Herkunft bzw. Verfügbarkeit des Gemini-API-Schlüssels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKeyStatus {
    /// Schlüssel stammt aus der Umgebungsvariable `GEMINI_API_KEY`.
    FromEnvironment,
    /// Schlüssel wurde manuell für die laufende Sitzung eingegeben (nur RAM).
    FromSessionInput,
    /// Schlüssel ist im System-Keyring gespeichert.
    FromKeyring,
    /// System-Keyring ist gesperrt und wird erst beim Analysestart entsperrt.
    KeyringLocked,
    /// System-Keyring wird beim Start noch asynchron geprüft.
    CheckingKeyring,
    /// Keine Quelle liefert aktuell einen API-Key.
    Missing,
}

impl ApiKeyStatus {
    /// Liefert eine kurze, nutzerfreundliche Statusbeschreibung.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::FromEnvironment => "API-Key über GEMINI_API_KEY erkannt",
            Self::FromSessionInput => "Sitzungs-API-Key aktiv (nur im RAM, nicht gespeichert)",
            Self::FromKeyring => "API-Key im System-Keyring gespeichert",
            Self::KeyringLocked => "System-Keyring gesperrt (wird bei Bedarf entsperrt)",
            Self::CheckingKeyring => "Prüfe System-Keyring…",
            Self::Missing => "Kein API-Key gefunden (GEMINI_API_KEY, Sitzungsfeld oder Keyring)",
        }
    }
}

/// Beschreibt, wie der Worker beim Start einer Analyse den API-Key bezieht.
#[derive(Clone, PartialEq, Eq)]
pub enum AnalysisApiKeyInput {
    /// Direkt aufgelöster Schlüssel (aus `GEMINI_API_KEY` oder Sitzungsfeld).
    Direct(ApiKey),
    /// Schlüssel asynchron im Worker aus dem System-Keyring laden (ggf. entsperren).
    FromKeyring,
}

impl fmt::Debug for AnalysisApiKeyInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct(key) => f.debug_tuple("Direct").field(key).finish(),
            Self::FromKeyring => f.write_str("FromKeyring"),
        }
    }
}

/// Bestimmt den API-Key-Status mit Priorität `GEMINI_API_KEY` > Sitzungsfeld > System-Keyring.
#[must_use]
pub fn resolve_api_key_status(
    env_key: Option<&str>,
    session_key: &str,
    keyring: Option<&KeyringAvailability>,
) -> ApiKeyStatus {
    if has_non_empty(env_key) {
        return ApiKeyStatus::FromEnvironment;
    }
    if !session_key.trim().is_empty() {
        return ApiKeyStatus::FromSessionInput;
    }
    match keyring {
        Some(KeyringAvailability::Stored) => ApiKeyStatus::FromKeyring,
        Some(KeyringAvailability::Locked) => ApiKeyStatus::KeyringLocked,
        None => ApiKeyStatus::CheckingKeyring,
        Some(KeyringAvailability::Empty | KeyringAvailability::Unavailable(_)) => {
            ApiKeyStatus::Missing
        }
    }
}

/// Formatiert den Untertitel der Statuszeile inkl. Hinweis auf Keyring-Zustand.
#[must_use]
pub fn format_api_key_status_subtitle(
    status: ApiKeyStatus,
    keyring: Option<&KeyringAvailability>,
) -> String {
    match (status, keyring) {
        (ApiKeyStatus::FromEnvironment, Some(KeyringAvailability::Stored)) => {
            "API-Key über GEMINI_API_KEY erkannt (Keyring ebenfalls gespeichert)".to_owned()
        }
        (ApiKeyStatus::Missing, Some(KeyringAvailability::Unavailable(_))) => {
            "Kein API-Key gefunden – System-Keyring nicht verfügbar".to_owned()
        }
        _ => status.label().to_owned(),
    }
}

/// Löst den API-Key-Input für den Analyse-Worker auf (`GEMINI_API_KEY` > Sitzungsfeld > Keyring).
pub fn resolve_analysis_api_key_input(
    env_key: Option<&str>,
    session_key: &str,
    keyring: Option<&KeyringAvailability>,
) -> Result<AnalysisApiKeyInput, String> {
    if let Some(raw) = env_key.filter(|val| !val.trim().is_empty()) {
        return ApiKey::new(raw)
            .map(AnalysisApiKeyInput::Direct)
            .map_err(|err| err.to_string());
    }
    if !session_key.trim().is_empty() {
        return ApiKey::new(session_key)
            .map(AnalysisApiKeyInput::Direct)
            .map_err(|err| err.to_string());
    }
    if matches!(
        keyring,
        Some(KeyringAvailability::Stored | KeyringAvailability::Locked)
    ) {
        return Ok(AnalysisApiKeyInput::FromKeyring);
    }
    Err(format!(
        "Kein Gemini-API-Key verfügbar. Bitte Umgebungsvariable {GEMINI_API_KEY_ENV} setzen, \
         einen Schlüssel im Sitzungsfeld eintragen oder im System-Keyring speichern."
    ))
}

/// Auswahl eines der sechs Pausen-Default-Felder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseField {
    /// Pause nach Buchtitel / Kapitelansage.
    AfterTitle,
    /// Pause zwischen inhaltlichen Abschnitten.
    BetweenSections,
    /// Standardpause zwischen zwei MP3-Tracks.
    BetweenTracks,
    /// Pause vor einem Bonus-Abschnitt.
    BeforeBonus,
    /// Untere Grenze für erzeugte Pausen.
    MinPause,
    /// Obere Grenze für erzeugte Pausen.
    MaxPause,
}

impl PauseField {
    fn assign(self, policy: &mut PausePolicy, value: f64) {
        let target = match self {
            Self::AfterTitle => &mut policy.after_title_sec,
            Self::BetweenSections => &mut policy.between_sections_sec,
            Self::BetweenTracks => &mut policy.between_tracks_sec,
            Self::BeforeBonus => &mut policy.before_bonus_sec,
            Self::MinPause => &mut policy.min_pause_sec,
            Self::MaxPause => &mut policy.max_pause_sec,
        };
        *target = value;
    }
}

/// Editierbarer Formular- und Konfigurationszustand des Hauptfensters.
#[derive(Clone, PartialEq)]
pub struct GuiSettings {
    /// Ausgewählter Audio-Ordner mit `track{i}.mp3`-Dateien.
    pub audio_dir: Option<PathBuf>,
    /// Google-Doc-URL oder Pfad zu einer lokalen Transcript-Datei.
    pub transcript_source: String,
    /// Optional explizit gewähltes Cover-Bild.
    pub explicit_cover: Option<PathBuf>,
    /// Optional expliziter Zielpfad (Datei oder Verzeichnis).
    pub output_override: Option<PathBuf>,
    /// Ob eine bestehende Zieldatei überschrieben werden darf.
    pub overwrite: bool,
    /// Konfigurierbares Prompt-Template.
    pub prompt_template: String,
    /// Konfigurierbare Pausen-Defaults in Sekunden.
    pub pause_policy: PausePolicy,
    /// Dauerhaft zu speichernde Pausen-Defaults ohne Ordnerkonfiguration (Issue #40).
    pub user_pause_policy: PausePolicy,
    /// Konfigurierter Gemini-Modellname.
    pub llm_model: String,
    /// Optionaler Sitzungs-API-Schlüssel (ausschließlich im RAM, nie gespeichert/geloggt).
    pub session_api_key: String,
    /// Die Ordnerkonfiguration setzt Prompt bzw. Modell abweichend vom Benutzerwert.
    folder_sets_prompt: bool,
    folder_sets_model: bool,
}

impl fmt::Debug for GuiSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuiSettings")
            .field("audio_dir", &self.audio_dir)
            .field("transcript_source", &self.transcript_source)
            .field("explicit_cover", &self.explicit_cover)
            .field("output_override", &self.output_override)
            .field("overwrite", &self.overwrite)
            .field("prompt_template", &self.prompt_template)
            .field("pause_policy", &self.pause_policy)
            .field("user_pause_policy", &self.user_pause_policy)
            .field("llm_model", &self.llm_model)
            .field("session_api_key", &REDACTED_MARKER)
            .finish()
    }
}

impl GuiSettings {
    /// Erzeugt initiale Einstellungen aus Defaults und optionaler Benutzerkonfiguration.
    #[must_use]
    pub fn load_initial(user_config: &UserConfigSource) -> (Self, Option<String>) {
        match load_pipeline_config(None, user_config, ConfigOverrides::default()) {
            Ok(config) => (Self::from_config(&config), None),
            Err(err) => (
                Self::from_config(&Config::default()),
                Some(format!(
                    "Benutzerkonfiguration konnte nicht geladen werden (nutze Defaults): {err}"
                )),
            ),
        }
    }

    /// Übernimmt Prompt-, Pausen- und Modell-Defaults aus der übergebenen [`Config`].
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            audio_dir: None,
            transcript_source: String::new(),
            explicit_cover: None,
            output_override: None,
            overwrite: false,
            prompt_template: config.prompt.template.clone(),
            pause_policy: config.pause_policy.clone(),
            user_pause_policy: config.pause_policy.clone(),
            llm_model: config.llm.model.clone(),
            session_api_key: String::new(),
            folder_sets_prompt: false,
            folder_sets_model: false,
        }
    }

    /// Lädt Defaults inklusive optionaler `.merge-tracks.toml` aus `dir`.
    pub fn apply_folder_defaults(
        &mut self,
        dir: &Path,
        user_config: &UserConfigSource,
    ) -> Result<(), String> {
        let config = load_pipeline_config(Some(dir), user_config, ConfigOverrides::default())
            .map_err(|err| err.to_string())?;
        // Ohne Ordnerschicht neu lesen: Nur diese Werte werden später gespeichert.
        if let Ok(user_level) = load_pipeline_config(None, user_config, ConfigOverrides::default())
        {
            self.folder_sets_prompt = config.prompt.template != user_level.prompt.template;
            self.folder_sets_model = config.llm.model != user_level.llm.model;
            self.user_pause_policy = user_level.pause_policy;
        }
        self.prompt_template = config.prompt.template;
        self.pause_policy = config.pause_policy;
        self.llm_model = config.llm.model;
        Ok(())
    }

    /// Wechselt den Audio-Ordner, lädt dessen Ordner-Defaults und reduziert eine
    /// zuvor gewählte Zieldatei auf ihren Ordner (bzw. „automatisch“ im Audio-Ordner).
    pub fn select_audio_dir(
        &mut self,
        dir: PathBuf,
        user_config: &UserConfigSource,
    ) -> Result<(), String> {
        let folder_result = self.apply_folder_defaults(&dir, user_config);
        if self.audio_dir.as_deref() != Some(dir.as_path()) {
            self.output_override = self
                .output_override
                .as_deref()
                .and_then(|target| output_folder(target, self.audio_dir.as_deref()))
                .filter(|folder| folder.as_path() != dir.as_path());
        }
        self.audio_dir = Some(dir);
        folder_result
    }

    /// Setzt das Prompt-Template auf den Standard aus `merge-tracks-core` zurück.
    pub fn reset_prompt_default(&mut self) {
        self.prompt_template = DEFAULT_PROMPT_TEMPLATE.to_owned();
    }

    /// Übernimmt einen im Formular geänderten Pausenwert (auf 10 ms gerundet).
    pub fn set_pause_default(&mut self, field: PauseField, value: f64) {
        let rounded = (value * 100.0).round() / 100.0;
        field.assign(&mut self.pause_policy, rounded);
        field.assign(&mut self.user_pause_policy, rounded);
    }

    /// Speichert die Pausen-Defaults in der Benutzerkonfiguration.
    pub fn persist_pause_defaults(&self, user_config: &UserConfigSource) -> Result<(), String> {
        let path = user_config_target(user_config)?;
        save_user_pause_policy(&path, &self.user_pause_policy).map_err(|err| err.to_string())
    }

    /// Setzt alle Pausen-Defaults zurück und entfernt sie aus der Benutzerkonfiguration.
    pub fn reset_pause_defaults(&mut self, user_config: &UserConfigSource) -> Result<(), String> {
        self.pause_policy = PausePolicy::default();
        self.user_pause_policy = PausePolicy::default();
        let path = user_config_target(user_config)?;
        reset_user_pause_policy(&path).map_err(|err| err.to_string())
    }

    /// Speichert ein gültiges Prompt-Template in der Benutzerkonfiguration.
    ///
    /// Setzt die Ordnerkonfiguration den Prompt, gelten Änderungen nur für die
    /// Sitzung; das Zurücksetzen auf den Standard wirkt immer.
    pub fn persist_prompt_template(&self, user_config: &UserConfigSource) -> Result<(), String> {
        let is_reset = self.prompt_template == DEFAULT_PROMPT_TEMPLATE;
        // Ungültige Zwischenstände beim Tippen zeigt die Live-Prüfung an.
        if !is_reset
            && (self.folder_sets_prompt || validate_prompt_live(&self.prompt_template).is_err())
        {
            return Ok(());
        }
        let path = user_config_target(user_config)?;
        save_user_prompt_template(&path, &self.prompt_template).map_err(|err| err.to_string())
    }

    /// Speichert den Gemini-Modellnamen in der Benutzerkonfiguration.
    ///
    /// Für Ordnerkonfigurationen gilt dasselbe wie beim Prompt.
    pub fn persist_llm_model(&self, user_config: &UserConfigSource) -> Result<(), String> {
        let model = self.llm_model.trim();
        let is_reset = model.is_empty() || model == DEFAULT_LLM_MODEL;
        let candidate = LlmConfig {
            model: model.to_owned(),
            ..LlmConfig::default()
        };
        // Ungültige Namen meldet erst die Analyse.
        if !is_reset && (self.folder_sets_model || candidate.validate().is_err()) {
            return Ok(());
        }
        let path = user_config_target(user_config)?;
        save_user_llm_model(&path, model).map_err(|err| err.to_string())
    }

    /// Liefert die klassifizierte Transcript-Quelle oder `None` bei leerem Feld.
    #[must_use]
    pub fn transcript_input(&self) -> Option<TranscriptInput> {
        let trimmed = self.transcript_source.trim();
        if trimmed.is_empty() {
            return None;
        }
        if is_google_doc_url(trimmed)
            || trimmed.starts_with("https://")
            || trimmed.starts_with("http://")
        {
            return Some(TranscriptInput::UrlOrPath(trimmed.to_owned()));
        }
        Some(TranscriptInput::LocalFile(PathBuf::from(trimmed)))
    }

    /// Baut partielle [`ConfigOverrides`] aus den GUI-Formularfeldern.
    #[must_use]
    pub fn build_config_overrides(&self) -> ConfigOverrides {
        ConfigOverrides {
            prompt: PromptOverrides {
                template: Some(self.prompt_template.clone()),
            },
            pause_policy: PausePolicyOverrides {
                after_title_sec: Some(self.pause_policy.after_title_sec),
                between_sections_sec: Some(self.pause_policy.between_sections_sec),
                between_tracks_sec: Some(self.pause_policy.between_tracks_sec),
                before_bonus_sec: Some(self.pause_policy.before_bonus_sec),
                min_pause_sec: Some(self.pause_policy.min_pause_sec),
                max_pause_sec: Some(self.pause_policy.max_pause_sec),
            },
            llm: LlmOverrides {
                model: Some(self.llm_model.trim().to_owned()),
                ..LlmOverrides::default()
            },
            ..ConfigOverrides::default()
        }
    }

    /// Validiert Eingaben und erzeugt die effektive [`Config`] samt [`AnalyzeRequest`].
    pub fn build_analyze_request(
        &self,
        user_config: UserConfigSource,
    ) -> Result<(Config, AnalyzeRequest), String> {
        let audio_dir = self.validated_audio_dir()?;
        let overrides = self.build_config_overrides();
        let config = load_pipeline_config(Some(&audio_dir), &user_config, overrides.clone())
            .map_err(|err| format_config_load_error(&err))?;

        let mut request = AnalyzeRequest::new(audio_dir);
        request.transcript = self.transcript_input();
        request.explicit_cover = self.explicit_cover.clone();
        request.output_override = self.output_override.clone();
        request.config_overrides = overrides;
        request.user_config_source = user_config;
        request.export_options = request.export_options.with_overwrite(self.overwrite);
        Ok((config, request))
    }

    fn validated_audio_dir(&self) -> Result<PathBuf, String> {
        let Some(dir) = &self.audio_dir else {
            return Err("Bitte zuerst einen Audio-Ordner mit track{i}.mp3-Dateien wählen.".into());
        };
        if !dir.is_dir() {
            return Err(format!(
                "Der gewählte Audio-Ordner existiert nicht oder ist kein Verzeichnis: '{}'",
                dir.display()
            ));
        }
        Ok(dir.clone())
    }
}

fn user_config_target(user_config: &UserConfigSource) -> Result<PathBuf, String> {
    user_config.path().ok_or_else(|| {
        "Kein Speicherort für die Benutzerkonfiguration (HOME bzw. XDG_CONFIG_HOME fehlt)."
            .to_owned()
    })
}

/// Prüft ein Prompt-Template sofort für Live-Feedback im Editor.
pub fn validate_prompt_live(template: &str) -> Result<(), String> {
    if template.trim().is_empty() {
        return Err("Prompt-Template darf nicht leer sein.".to_owned());
    }
    validate_prompt_template(template).map_err(|err| err.to_string())
}

/// Ergebnis der Klassifizierung einer Drag-&-Drop-Dateiliste.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DropOutcome {
    /// Übernommener Audio-Ordner (explizit gedroppt oder aus `track{i}.mp3` abgeleitet).
    pub audio_dir: Option<PathBuf>,
    /// Übernommene explizite Cover-Datei.
    pub cover_path: Option<PathBuf>,
    /// Übernommene lokale Transcript-Datei.
    pub transcript_path: Option<PathBuf>,
    /// Übernommene `MergePlan`-Datei (`.json`/`.toml`).
    pub plan_path: Option<PathBuf>,
    /// Verständliche Hinweise oder Warnungen zu abgelehnten/mehrdeutigen Einträgen.
    pub notices: Vec<String>,
}

/// Klassifiziert per Drag & Drop abgelegte Pfade (Ordner, MP3-Tracks, Cover, Transcript, Plan).
#[must_use]
pub fn classify_dropped_paths(paths: &[PathBuf]) -> DropOutcome {
    let mut outcome = DropOutcome::default();
    let mut dirs = Vec::new();
    let mut mp3s = Vec::new();
    let mut covers = Vec::new();
    let mut transcripts = Vec::new();
    let mut plans = Vec::new();

    for path in paths {
        sort_dropped_path(
            path,
            &mut DroppedBuckets {
                dirs: &mut dirs,
                mp3s: &mut mp3s,
                covers: &mut covers,
                transcripts: &mut transcripts,
                plans: &mut plans,
            },
            &mut outcome.notices,
        );
    }

    apply_dropped_audio_dir(&dirs, &mp3s, &mut outcome);
    apply_single_selection(
        &covers,
        "Cover-Dateien",
        &mut outcome.cover_path,
        &mut outcome.notices,
    );
    apply_single_selection(
        &transcripts,
        "Transcript-Dateien",
        &mut outcome.transcript_path,
        &mut outcome.notices,
    );
    apply_single_selection(
        &plans,
        "MergePlan-Dateien",
        &mut outcome.plan_path,
        &mut outcome.notices,
    );
    outcome
}

struct DroppedBuckets<'a> {
    dirs: &'a mut Vec<PathBuf>,
    mp3s: &'a mut Vec<PathBuf>,
    covers: &'a mut Vec<PathBuf>,
    transcripts: &'a mut Vec<PathBuf>,
    plans: &'a mut Vec<PathBuf>,
}

fn sort_dropped_path(path: &Path, buckets: &mut DroppedBuckets<'_>, notices: &mut Vec<String>) {
    if path.is_dir() {
        buckets.dirs.push(path.to_path_buf());
        return;
    }
    let ext = lowercase_extension(path);
    match classify_extension(ext.as_deref()) {
        DroppedKind::Audio => buckets.mp3s.push(path.to_path_buf()),
        DroppedKind::Cover => buckets.covers.push(path.to_path_buf()),
        DroppedKind::Transcript => buckets.transcripts.push(path.to_path_buf()),
        DroppedKind::Plan => buckets.plans.push(path.to_path_buf()),
        DroppedKind::Unsupported => notices.push(format!(
            "Nicht unterstützt und ignoriert: '{}'",
            display_name(path)
        )),
    }
}

enum DroppedKind {
    Audio,
    Cover,
    Transcript,
    Plan,
    Unsupported,
}

fn classify_extension(ext: Option<&str>) -> DroppedKind {
    let Some(ext) = ext else {
        return DroppedKind::Unsupported;
    };
    if ext == "mp3" {
        return DroppedKind::Audio;
    }
    if COVER_EXTENSIONS.contains(&ext) {
        return DroppedKind::Cover;
    }
    if TRANSCRIPT_EXTENSIONS.contains(&ext) {
        return DroppedKind::Transcript;
    }
    if PLAN_EXTENSIONS.contains(&ext) {
        return DroppedKind::Plan;
    }
    DroppedKind::Unsupported
}

fn apply_dropped_audio_dir(dirs: &[PathBuf], mp3s: &[PathBuf], outcome: &mut DropOutcome) {
    if let Some(first_dir) = dirs.first() {
        outcome.audio_dir = Some(first_dir.clone());
        if dirs.len() > 1 {
            outcome.notices.push(format!(
                "Mehrere Ordner abgelegt; verwende '{}'.",
                first_dir.display()
            ));
        }
        return;
    }
    if mp3s.is_empty() {
        return;
    }
    resolve_mp3_parent_dir(mp3s, outcome);
}

fn resolve_mp3_parent_dir(mp3s: &[PathBuf], outcome: &mut DropOutcome) {
    warn_invalid_track_names(mp3s, &mut outcome.notices);
    let parents = collect_parent_dirs(mp3s);
    if parents.len() > 1 {
        outcome.notices.push(
            "Abgelegte MP3-Dateien stammen aus unterschiedlichen Ordnern. Bitte Dateien aus einem einzelnen Kapitel-Ordner ablegen."
                .to_owned(),
        );
        return;
    }
    if let Some(parent) = parents.into_iter().next() {
        outcome.audio_dir = Some(parent);
    }
}

fn warn_invalid_track_names(mp3s: &[PathBuf], notices: &mut Vec<String>) {
    let invalid: Vec<String> = mp3s
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(parse_track_filename)
                .is_none()
        })
        .map(|path| display_name(path))
        .collect();
    if !invalid.is_empty() {
        notices.push(format!(
            "Abweichendes Dateinamensmuster erkannt (erwartet track{{i}}.mp3): {}",
            invalid.join(", ")
        ));
    }
}

fn collect_parent_dirs(paths: &[PathBuf]) -> BTreeSet<PathBuf> {
    paths
        .iter()
        .filter_map(|path| path.parent().filter(|p| !p.as_os_str().is_empty()))
        .map(Path::to_path_buf)
        .collect()
}

fn apply_single_selection(
    items: &[PathBuf],
    label: &str,
    target: &mut Option<PathBuf>,
    notices: &mut Vec<String>,
) {
    if let Some(first) = items.first() {
        *target = Some(first.clone());
        if items.len() > 1 {
            notices.push(format!(
                "Mehrere {label} abgelegt; verwende '{}'.",
                display_name(first)
            ));
        }
    }
}

/// Aufbereitete Live-Vorschau des aktuell ausgewählten Audio-Ordners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryPreview {
    /// Kurze Hauptzeile für die UI-Anzeige.
    pub summary: String,
    /// Detailzeile (Cover-Status und Warnungen bzw. Fehler).
    pub detail: String,
    /// `true`, wenn gültige Tracks gefunden wurden.
    pub ok: bool,
    /// `true`, wenn Warnungen oder Fehler vorliegen.
    pub has_warnings: bool,
}

/// Führt eine schnelle Track-/Cover-Erkennung für die Live-Vorschau aus.
#[must_use]
pub fn inspect_selected_directory(dir: &Path, explicit_cover: Option<&Path>) -> DiscoveryPreview {
    match discover_directory(dir, explicit_cover) {
        Ok(result) => {
            let track_names = format_compact_track_names(&result.tracks);
            let cover_text = format_cover_status(result.cover_path.as_deref(), explicit_cover);
            let warnings: Vec<String> = result
                .warnings
                .iter()
                .map(DiscoveryWarning::to_string)
                .collect();
            let detail = join_cover_and_warnings(&cover_text, &warnings);
            DiscoveryPreview {
                summary: format!("{} Track(s) erkannt: {track_names}", result.tracks.len()),
                detail,
                ok: true,
                has_warnings: !warnings.is_empty(),
            }
        }
        Err(err) => DiscoveryPreview {
            summary: "Ordner enthält keine gültigen Tracks".to_owned(),
            detail: err.to_string(),
            ok: false,
            has_warnings: true,
        },
    }
}

fn format_compact_track_names(tracks: &[merge_tracks_core::DiscoveredTrack]) -> String {
    let limit = 6;
    let mut names: Vec<String> = tracks
        .iter()
        .take(limit)
        .map(|track| display_name(&track.path))
        .collect();
    if tracks.len() > limit {
        names.push(format!("… (+{} weitere)", tracks.len() - limit));
    }
    names.join(", ")
}

fn format_cover_status(detected: Option<&Path>, explicit: Option<&Path>) -> String {
    match (detected, explicit) {
        (Some(path), Some(_)) => format!("Cover (explizit): {}", display_name(path)),
        (Some(path), None) => format!("Cover (automatisch): {}", display_name(path)),
        (None, _) => "Cover: keins".to_owned(),
    }
}

fn join_cover_and_warnings(cover_text: &str, warnings: &[String]) -> String {
    if warnings.is_empty() {
        return cover_text.to_owned();
    }
    format!("{cover_text} • Hinweis: {}", warnings.join(" | "))
}

/// Art einer aktuell laufenden Hintergrundaufgabe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationKind {
    /// Analyse-Pipeline (Werkzeugprüfung, Inspektion, LLM, Snapping, Plan).
    Analysis,
    /// `ffmpeg`-Audio-Export.
    Export,
}

impl OperationKind {
    /// Liefert den deutschen Anzeigenamen.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Analysis => "Analyse",
            Self::Export => "Export",
        }
    }
}

/// Aktueller Zustand der Fortschrittsanzeige.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressState {
    /// Aktive Operation (`None`, wenn im Leerlauf).
    pub active: Option<OperationKind>,
    /// Überschrift der aktuellen Phase.
    pub phase_label: String,
    /// Kurze Detailzeile zum aktuellen Schritt.
    pub detail: String,
    /// Deterministischer Fortschritt (`0.0..=1.0`) oder `None` für Pulse-Modus.
    pub fraction: Option<f64>,
    /// Gesammelte Warnungen des letzten Durchlaufs.
    pub warnings: Vec<String>,
}

impl Default for ProgressState {
    fn default() -> Self {
        Self {
            active: None,
            phase_label: "Bereit".to_owned(),
            detail: "Audio-Ordner wählen oder per Drag & Drop ablegen.".to_owned(),
            fraction: Some(0.0),
            warnings: Vec::new(),
        }
    }
}

impl ProgressState {
    /// Initialisiert einen neuen Lauf im Pulse-Modus.
    #[must_use]
    pub fn starting(kind: OperationKind) -> Self {
        Self {
            active: Some(kind),
            phase_label: format!("{} läuft…", kind.label()),
            detail: "Starte Hintergrund-Worker…".to_owned(),
            fraction: None,
            warnings: Vec::new(),
        }
    }

    /// Aktualisiert den Zustand anhand eines eingehenden [`PipelineEvent`].
    pub fn apply_event(&mut self, event: &PipelineEvent) {
        match event {
            PipelineEvent::StageStarted { stage, message } => {
                self.phase_label = stage.label().to_owned();
                self.detail = message.clone();
                self.fraction = stage_initial_fraction(*stage);
            }
            PipelineEvent::StageProgress {
                stage,
                current,
                total,
                detail,
            } => {
                self.phase_label = format!("{} ({current}/{total})", stage.label());
                self.detail = detail.clone();
                self.fraction = Some(compute_step_fraction(*current, *total));
            }
            PipelineEvent::StageCompleted { stage, message } => {
                self.phase_label = format!("{}: fertig", stage.label());
                self.detail = message.clone();
            }
            PipelineEvent::Warning { stage, message } => {
                self.warnings.push(format!("[{stage}] {message}"));
            }
            PipelineEvent::ExportProgress(progress) => self.apply_export_progress(progress),
        }
    }

    /// Markiert einen abgeschlossenen Durchlauf.
    pub fn mark_completed(&mut self, phase_label: impl Into<String>, detail: impl Into<String>) {
        self.active = None;
        self.phase_label = phase_label.into();
        self.detail = detail.into();
        self.fraction = Some(1.0);
    }

    /// Markiert einen abgebrochenen Durchlauf.
    pub fn mark_cancelled(&mut self) {
        self.active = None;
        self.phase_label = "Abgebrochen".to_owned();
        self.detail = "Laufender Vorgang wurde auf Wunsch gestoppt.".to_owned();
        self.fraction = Some(0.0);
    }

    /// Markiert einen fehlgeschlagenen Durchlauf.
    pub fn mark_failed(&mut self, title: &str) {
        self.active = None;
        self.phase_label = "Fehler".to_owned();
        self.detail = title.to_owned();
        self.fraction = Some(0.0);
    }

    fn apply_export_progress(&mut self, progress: &ExportProgress) {
        self.phase_label = PipelineStage::Export.label().to_owned();
        self.fraction = if progress.finished {
            Some(1.0)
        } else {
            progress.fraction.map(|f| f.clamp(0.0, 1.0))
        };
        let speed = progress
            .speed
            .map_or_else(String::new, |s| format!(" • {s:.1}x"));
        self.detail = format!(
            "{:.1} s / {:.1} s{speed}",
            progress.out_time_sec, progress.total_duration_sec
        );
    }
}

fn stage_initial_fraction(stage: PipelineStage) -> Option<f64> {
    match stage {
        PipelineStage::AudioInspection | PipelineStage::Export => Some(0.0),
        _ => None,
    }
}

fn compute_step_fraction(current: usize, total: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    (current as f64 / total as f64).clamp(0.0, 1.0)
}

/// Schreibgeschützte Ansicht einer fertigen Analyse für das T11-Grundgerüst.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanSummaryView {
    /// Kurze Kennzahlen-Überschrift (z. B. Zielpfad & Dauer).
    pub headline: String,
    /// Kompakte Unterzeile (Tracks, Pausen, Splits, Cover).
    pub stats_line: String,
    /// Anzahl unsicherer Splits (`Confidence::Low`).
    pub low_confidence_count: usize,
    /// Details aller unsicheren Splits für den Bestätigungsdialog.
    pub low_confidence_details: Vec<String>,
    /// Vollständiger schreibgeschützter Vorschautext inkl. `ffmpeg`-Befehl.
    pub details_text: String,
}

/// Baut die kompakte und ausführliche Vorschau aus einem [`AnalysisOutcome`].
#[must_use]
pub fn build_plan_summary(outcome: &AnalysisOutcome) -> PlanSummaryView {
    let plan = &outcome.plan;
    let low_details: Vec<String> = plan
        .internal_splits
        .iter()
        .filter(|split| split.confidence == Confidence::Low)
        .map(format_low_confidence_item)
        .collect();
    let cover_text = plan
        .encoding
        .cover_path
        .as_deref()
        .map_or("ohne Cover", |_| "mit Cover");
    let headline = format!(
        "{} ({:.2} s erwartet)",
        display_name(&outcome.output_path),
        plan.total_duration_sec()
    );
    let stats_line = format!(
        "{} Track(s) • {} Track-Pause(n) • {} interne(r) Split(s) • {cover_text}",
        plan.tracks.len(),
        plan.between_track_pauses.len(),
        plan.internal_splits.len(),
    );
    let details_text = format_plan_details(outcome);

    PlanSummaryView {
        headline,
        stats_line,
        low_confidence_count: low_details.len(),
        low_confidence_details: low_details,
        details_text,
    }
}

fn format_low_confidence_item(split: &InternalSplit) -> String {
    let reason = if split.reason.trim().is_empty() {
        "ohne Begründung"
    } else {
        split.reason.as_str()
    };
    format!(
        "Track {} @ {:.2} s (+{:.2} s) – {reason}",
        split.track_index, split.snapped_timestamp_sec, split.pause_duration_sec
    )
}

fn format_plan_details(outcome: &AnalysisOutcome) -> String {
    let mut out = String::new();
    if let Some(label) = &outcome.transcript_source_label {
        let _ = writeln!(out, "Transcript: {label}");
    }
    let _ = writeln!(out, "Zieldatei: {}", outcome.output_path.display());
    write_tracks_block(&mut out, &outcome.plan.tracks);
    write_between_pauses_block(&mut out, &outcome.plan);
    write_splits_block(&mut out, &outcome.plan);
    write_metadata_block(&mut out, &outcome.plan.metadata);
    write_warnings_block(&mut out, &outcome.warnings);
    let _ = writeln!(out, "\nFFmpeg-Befehl:");
    let _ = writeln!(out, "{}", outcome.command_spec.format_multiline_preview());
    out
}

fn write_tracks_block(out: &mut String, tracks: &[TrackInfo]) {
    let _ = writeln!(out, "\nTracks ({}):", tracks.len());
    for track in tracks {
        let _ = writeln!(
            out,
            "  - Track {}: {} ({:.2} s, {} Hz, {}, {} Stille-Kandidat(en))",
            track.index,
            display_name(&track.path),
            track.duration_sec,
            track.sample_rate,
            track.channel_layout,
            track.silence_intervals.len()
        );
    }
}

fn write_between_pauses_block(out: &mut String, plan: &MergePlan) {
    let pauses = &plan.between_track_pauses;
    let _ = writeln!(out, "\nPausen zwischen Tracks ({}):", pauses.len());
    if pauses.is_empty() {
        let _ = writeln!(out, "  (keine)");
        return;
    }
    for pause in pauses {
        let original = plan.existing_silence_after_track(pause.after_track_index);
        let _ = writeln!(
            out,
            "  - Nach Track {}: {} – {}",
            pause.after_track_index,
            format_pause_with_original(pause.duration_sec, original),
            optional_dash(&pause.reason)
        );
    }
}

fn write_splits_block(out: &mut String, plan: &MergePlan) {
    let splits = &plan.internal_splits;
    let _ = writeln!(out, "\nInterne Schnitt-/Pausenpunkte ({}):", splits.len());
    if splits.is_empty() {
        let _ = writeln!(out, "  (keine)");
        return;
    }
    for split in splits {
        let _ = writeln!(
            out,
            "  - Track {} @ {:.2} s (LLM {:.2} s): {} [{}] – {}",
            split.track_index,
            split.snapped_timestamp_sec,
            split.llm_timestamp_sec,
            format_pause_with_original(
                split.pause_duration_sec,
                plan.existing_silence_at_split(split)
            ),
            confidence_label(split.confidence),
            optional_dash(&split.reason)
        );
        if let Some(warning) = &split.warning {
            let _ = writeln!(out, "      WARNUNG: {warning}");
        }
    }
}

fn write_metadata_block(out: &mut String, metadata: &AudioMetadata) {
    let _ = writeln!(out, "\nID3v2.3-Metadaten:");
    let _ = writeln!(out, "  title: {}", optional_dash(&metadata.title));
    let _ = writeln!(out, "  album: {}", optional_dash(&metadata.album));
    let _ = writeln!(out, "  artist: {}", optional_dash(&metadata.artist));
    let _ = writeln!(
        out,
        "  album_artist: {}",
        optional_dash(&metadata.album_artist)
    );
    let _ = writeln!(
        out,
        "  description: {}",
        optional_dash(&metadata.description)
    );
    let track = metadata
        .track_number
        .map_or_else(|| "–".to_owned(), |num| num.to_string());
    let _ = writeln!(out, "  track: {track}");
    let _ = writeln!(out, "  output_filename: {}", metadata.output_filename);
}

fn write_warnings_block(out: &mut String, warnings: &[PipelineWarning]) {
    if warnings.is_empty() {
        return;
    }
    let _ = writeln!(out, "\nWarnungen ({}):", warnings.len());
    for warning in warnings {
        let _ = writeln!(out, "  - {warning}");
    }
}

/// Formatiert einen [`PipelineError`] in Titel und verständlichen Lösungshinweis.
#[must_use]
pub fn format_pipeline_error(err: &PipelineError) -> (String, String) {
    match err {
        PipelineError::Config(_) => ("Ungültige Konfiguration".to_owned(), err.to_string()),
        PipelineError::Discovery(_) => (
            "Audio-Ordner konnte nicht ausgewertet werden".to_owned(),
            err.to_string(),
        ),
        PipelineError::Audio(_) => (
            "Audio-Analyse fehlgeschlagen".to_owned(),
            format!(
                "{err}\nBitte prüfen, ob `ffmpeg`, `ffprobe` und `libmp3lame` installiert sind."
            ),
        ),
        PipelineError::Transcript(_) => (
            "Transcript konnte nicht geladen werden".to_owned(),
            format!(
                "{err}\nFür öffentliche Google Docs reicht eine Link-Freigabe; für private Google Docs bitte im Tab „Vorbereitung“ unter „Google Docs OAuth2“ anmelden (oder per `merge-tracks google-auth login`, siehe docs/GOOGLE_OAUTH2.md) bzw. eine lokale .txt-/.md-Datei verwenden."
            ),
        ),
        PipelineError::Llm(_) => (
            "LLM-Analyse fehlgeschlagen".to_owned(),
            format!("{err}\nBitte API-Key, Modellname und Netzwerkverbindung prüfen."),
        ),
        PipelineError::Ffmpeg(_) => ("FFmpeg-Export fehlgeschlagen".to_owned(), err.to_string()),
        _ => ("Verarbeitung fehlgeschlagen".to_owned(), err.to_string()),
    }
}

fn format_config_load_error(err: &PipelineError) -> String {
    format!("Konfiguration ungültig: {err}")
}

fn confidence_label(confidence: Confidence) -> &'static str {
    match confidence {
        Confidence::High => "hoch",
        Confidence::Medium => "mittel",
        Confidence::Low => "NIEDRIG",
    }
}

fn optional_dash(value: &str) -> &str {
    if value.trim().is_empty() {
        "–"
    } else {
        value
    }
}

fn has_non_empty(value: Option<&str>) -> bool {
    value.is_some_and(|text| !text.trim().is_empty())
}

fn lowercase_extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_tracks_core::{
        ChapterIdentification, EncodingProfile, ExportOptions, FfmpegCommandSpec, FilterGraph,
        MergePlan, SilenceInterval, SnapResult,
    };
    use std::fs;
    use tempfile::tempdir;

    fn sample_command_spec() -> FfmpegCommandSpec {
        FfmpegCommandSpec {
            binary: PathBuf::from("ffmpeg"),
            preview_args: Vec::new(),
            filter_graph: FilterGraph {
                script: "[0:a]concat=n=1:v=0:a=1[out]".to_owned(),
                concat_segments: 1,
                pause_segments: 0,
                applied_internal_splits: 1,
            },
            uses_filter_script: false,
            expected_duration_sec: 11.5,
            output_path: PathBuf::from("/tmp/Buch - Kapitel 1.mp3"),
            overwrite: false,
        }
    }

    fn sample_outcome(confidence: Confidence) -> AnalysisOutcome {
        let track = TrackInfo {
            index: 1,
            path: PathBuf::from("/tmp/track1.mp3"),
            duration_sec: 10.0,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(320_000),
            silence_intervals: vec![SilenceInterval::from_bounds(3.0, 4.0).expect("silence")],
        };
        let metadata = AudioMetadata {
            title: "Kapitel 1".to_owned(),
            album: "Buch".to_owned(),
            artist: "Autor".to_owned(),
            album_artist: "Autor".to_owned(),
            description: "Buch - Kapitel 1".to_owned(),
            track_number: Some(2),
            output_filename: "Buch - Kapitel 1.mp3".to_owned(),
        };
        let mut plan = MergePlan::new(vec![track], metadata, EncodingProfile::default());
        plan.internal_splits.push(InternalSplit {
            track_index: 1,
            llm_timestamp_sec: 3.5,
            snapped_timestamp_sec: 3.5,
            pause_duration_sec: 1.5,
            anchor_before: "Vorher".to_owned(),
            anchor_after: "Nachher".to_owned(),
            reason: "Abschnitt".to_owned(),
            confidence,
            warning: None,
        });
        AnalysisOutcome {
            config: Config::default(),
            plan,
            output_path: PathBuf::from("/tmp/Buch - Kapitel 1.mp3"),
            command_spec: sample_command_spec(),
            chapter: ChapterIdentification {
                book_title: "Buch".to_owned(),
                chapter_number: Some(1),
                chapter_title: "Kapitel 1".to_owned(),
                output_basename: "Buch - Kapitel 1".to_owned(),
                matched_toc_index: Some(0),
                reasoning: String::new(),
            },
            snap_result: SnapResult {
                splits: Vec::new(),
                warnings: Vec::new(),
                rejected: Vec::new(),
            },
            warnings: vec![PipelineWarning {
                stage: PipelineStage::Discovery,
                message: "Hinweis".to_owned(),
            }],
            llm_notes: Vec::new(),
            used_transcript: false,
            transcript_source_label: None,
        }
    }

    #[test]
    fn api_key_status_prefers_env_then_session_then_keyring() {
        assert_eq!(
            resolve_api_key_status(None, "", None),
            ApiKeyStatus::CheckingKeyring
        );
        assert_eq!(
            resolve_api_key_status(None, "", Some(&KeyringAvailability::Empty)),
            ApiKeyStatus::Missing
        );
        assert_eq!(
            resolve_api_key_status(None, "", Some(&KeyringAvailability::Locked)),
            ApiKeyStatus::KeyringLocked
        );
        assert_eq!(
            resolve_api_key_status(None, "", Some(&KeyringAvailability::Stored)),
            ApiKeyStatus::FromKeyring
        );
        assert_eq!(
            resolve_api_key_status(None, "session-secret", Some(&KeyringAvailability::Stored)),
            ApiKeyStatus::FromSessionInput
        );
        assert_eq!(
            resolve_api_key_status(
                Some("env-secret"),
                "session-secret",
                Some(&KeyringAvailability::Stored)
            ),
            ApiKeyStatus::FromEnvironment
        );
        let env_plus_kr = format_api_key_status_subtitle(
            ApiKeyStatus::FromEnvironment,
            Some(&KeyringAvailability::Stored),
        );
        assert!(env_plus_kr.contains("GEMINI_API_KEY") && env_plus_kr.contains("Keyring"));
        let missing_unavail = format_api_key_status_subtitle(
            ApiKeyStatus::Missing,
            Some(&KeyringAvailability::Unavailable("offline".to_owned())),
        );
        assert!(missing_unavail.contains("nicht verfügbar"));
    }

    #[test]
    fn api_key_input_resolution_and_debug_redaction() {
        assert!(
            resolve_analysis_api_key_input(None, "  ", Some(&KeyringAvailability::Empty)).is_err()
        );
        assert_eq!(
            resolve_analysis_api_key_input(None, "", Some(&KeyringAvailability::Stored)),
            Ok(AnalysisApiKeyInput::FromKeyring)
        );
        assert_eq!(
            resolve_analysis_api_key_input(None, "", Some(&KeyringAvailability::Locked)),
            Ok(AnalysisApiKeyInput::FromKeyring)
        );
        assert!(matches!(
            resolve_analysis_api_key_input(Some("env-key"), "", Some(&KeyringAvailability::Stored)),
            Ok(AnalysisApiKeyInput::Direct(_))
        ));
        assert!(resolve_analysis_api_key_input(None, "bad\nkey", None).is_err());

        let direct_dbg = format!(
            "{:?}",
            AnalysisApiKeyInput::Direct(ApiKey::new("super-secret-direct").expect("key"))
        );
        assert!(
            !direct_dbg.contains("super-secret-direct") && direct_dbg.contains(REDACTED_MARKER)
        );

        let (mut settings, warning) = GuiSettings::load_initial(&UserConfigSource::Disabled);
        assert!(warning.is_none());
        settings.session_api_key = "super-secret-value".to_owned();
        let debug_text = format!("{settings:?}");
        assert!(!debug_text.contains("super-secret-value") && debug_text.contains(REDACTED_MARKER));
    }

    #[test]
    fn settings_apply_folder_defaults_and_build_analyze_request() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join(".merge-tracks.toml"),
            "[pause_policy]\nbetween_tracks_sec = 2.5\n[llm]\nmodel = \"gemini-folder\"\n",
        )
        .expect("write project config");

        let (mut settings, _) = GuiSettings::load_initial(&UserConfigSource::Disabled);
        settings
            .apply_folder_defaults(dir.path(), &UserConfigSource::Disabled)
            .expect("folder defaults");
        assert!((settings.pause_policy.between_tracks_sec - 2.5).abs() < 1e-9);
        assert_eq!(settings.llm_model, "gemini-folder");

        settings.audio_dir = Some(dir.path().to_path_buf());
        settings.transcript_source = "https://docs.google.com/document/d/abc/edit".to_owned();
        let (cfg, req) = settings
            .build_analyze_request(UserConfigSource::Disabled)
            .expect("valid request");
        assert_eq!(cfg.llm.model, "gemini-folder");
        assert!(matches!(
            req.transcript,
            Some(TranscriptInput::UrlOrPath(_))
        ));
        assert_eq!(req.export_options, ExportOptions::default());

        settings.prompt_template = "Ungültig {{foo}}".to_owned();
        assert!(validate_prompt_live(&settings.prompt_template).is_err());
        assert!(
            settings
                .build_analyze_request(UserConfigSource::Disabled)
                .is_err()
        );
    }

    fn restart(user_config: &UserConfigSource) -> PausePolicy {
        let (settings, warning) = GuiSettings::load_initial(user_config);
        assert_eq!(warning, None);
        settings.pause_policy
    }

    #[test]
    fn pause_defaults_survive_restart_until_reset() {
        let home = tempdir().expect("tempdir");
        let user_config = UserConfigSource::Custom(home.path().join("merge-tracks/config.toml"));
        assert_eq!(restart(&user_config), PausePolicy::default());

        let (mut settings, _) = GuiSettings::load_initial(&user_config);
        settings.set_pause_default(PauseField::BetweenTracks, 1.200_000_000_000_000_2);
        settings.persist_pause_defaults(&user_config).expect("save");
        assert_eq!(restart(&user_config).between_tracks_sec, 1.2);
        assert_eq!(restart(&user_config), settings.pause_policy);

        settings.reset_pause_defaults(&user_config).expect("reset");
        assert_eq!(restart(&user_config), PausePolicy::default());
    }

    #[test]
    fn prompt_and_model_survive_restart_but_not_half_typed_values() {
        let home = tempdir().expect("tempdir");
        let user_config = UserConfigSource::Custom(home.path().join("config.toml"));
        let (mut settings, _) = GuiSettings::load_initial(&user_config);

        settings.prompt_template = "Eigener Prompt {{track_list}}".to_owned();
        settings.llm_model = "gemini-neu".to_owned();
        settings
            .persist_prompt_template(&user_config)
            .expect("prompt");
        settings.persist_llm_model(&user_config).expect("model");

        settings.prompt_template = "Eigener Prompt {{".to_owned();
        settings.llm_model = "gemini neu".to_owned();
        settings
            .persist_prompt_template(&user_config)
            .expect("skipped");
        settings.persist_llm_model(&user_config).expect("skipped");

        let (restarted, warning) = GuiSettings::load_initial(&user_config);
        assert_eq!(warning, None);
        assert_eq!(restarted.prompt_template, "Eigener Prompt {{track_list}}");
        assert_eq!(restarted.llm_model, "gemini-neu");
    }

    #[test]
    fn edits_of_folder_prompt_and_model_stay_in_the_session() {
        let home = tempdir().expect("tempdir");
        let path = home.path().join("config.toml");
        fs::write(&path, "[prompt]\ntemplate = \"Mein Prompt\"\n").expect("user config");
        let user_config = UserConfigSource::Custom(path);
        let chapter = tempdir().expect("chapter");
        fs::write(
            chapter.path().join(".merge-tracks.toml"),
            "[prompt]\ntemplate = \"Ordner\"\n[llm]\nmodel = \"gemini-ordner\"\n",
        )
        .expect("folder config");
        let (mut settings, _) = GuiSettings::load_initial(&user_config);
        settings
            .apply_folder_defaults(chapter.path(), &user_config)
            .expect("folder defaults");

        settings.prompt_template.push_str(" geändert");
        settings.llm_model.push_str("-geändert");
        settings
            .persist_prompt_template(&user_config)
            .expect("prompt");
        settings.persist_llm_model(&user_config).expect("model");
        let (restarted, _) = GuiSettings::load_initial(&user_config);
        assert_eq!(restarted.prompt_template, "Mein Prompt");
        assert_eq!(restarted.llm_model, DEFAULT_LLM_MODEL);

        settings.reset_prompt_default();
        settings
            .persist_prompt_template(&user_config)
            .expect("reset");
        let (restarted, _) = GuiSettings::load_initial(&user_config);
        assert_eq!(restarted.prompt_template, DEFAULT_PROMPT_TEMPLATE);
    }

    #[test]
    fn folder_overrides_are_not_persisted_as_user_defaults() {
        let home = tempdir().expect("tempdir");
        let user_config = UserConfigSource::Custom(home.path().join("config.toml"));
        let chapter = tempdir().expect("chapter");
        fs::write(
            chapter.path().join(".merge-tracks.toml"),
            "[pause_policy]\nbetween_tracks_sec = 1.4\n",
        )
        .expect("write project config");

        let (mut settings, _) = GuiSettings::load_initial(&user_config);
        settings
            .apply_folder_defaults(chapter.path(), &user_config)
            .expect("folder defaults");
        settings.set_pause_default(PauseField::AfterTitle, 1.8);
        settings.persist_pause_defaults(&user_config).expect("save");

        assert_eq!(settings.pause_policy.between_tracks_sec, 1.4);
        assert_eq!(restart(&user_config).after_title_sec, 1.8);
        assert_eq!(restart(&user_config).between_tracks_sec, 1.0);
    }

    #[test]
    fn invalid_pause_range_is_reported_and_saved_once_fixed() {
        let home = tempdir().expect("tempdir");
        let path = home.path().join("config.toml");
        let user_config = UserConfigSource::Custom(path.clone());
        let (mut settings, _) = GuiSettings::load_initial(&user_config);

        settings.set_pause_default(PauseField::MaxPause, 0.2);
        let err = settings
            .persist_pause_defaults(&user_config)
            .expect_err("max < min");
        assert!(err.contains("max_pause_sec"), "{err}");
        assert!(!path.exists());

        settings.set_pause_default(PauseField::MinPause, 0.1);
        settings
            .persist_pause_defaults(&user_config)
            .expect("valid");
        assert_eq!(restart(&user_config), settings.pause_policy);

        assert!(
            settings
                .persist_pause_defaults(&UserConfigSource::Disabled)
                .is_err()
        );
    }

    #[test]
    fn classify_dropped_paths_handles_valid_mixed_and_conflicting_drops() {
        let dir_a = tempdir().expect("dir_a");
        let dir_b = tempdir().expect("dir_b");
        let t1 = dir_a.path().join("track1.mp3");
        let t2 = dir_a.path().join("track2.mp3");
        let cover = dir_a.path().join("cover.png");
        let txt = dir_a.path().join("book.txt");
        let other = dir_a.path().join("notes.pdf");
        for path in [&t1, &t2, &cover, &txt, &other] {
            fs::write(path, "x").expect("write");
        }

        let mixed = classify_dropped_paths(&[t1.clone(), t2, cover.clone(), txt.clone(), other]);
        assert_eq!(mixed.audio_dir.as_deref(), Some(dir_a.path()));
        assert_eq!(mixed.cover_path.as_deref(), Some(cover.as_path()));
        assert_eq!(mixed.transcript_path.as_deref(), Some(txt.as_path()));
        assert_eq!(mixed.notices.len(), 1);

        let foreign = dir_b.path().join("bonus.mp3");
        fs::write(&foreign, "x").expect("write");
        let conflict = classify_dropped_paths(&[t1, foreign]);
        assert!(conflict.audio_dir.is_none());
        assert!(
            conflict
                .notices
                .iter()
                .any(|n| n.contains("Abweichendes Dateinamensmuster"))
        );
        assert!(
            conflict
                .notices
                .iter()
                .any(|n| n.contains("unterschiedlichen Ordnern"))
        );

        let plan_json = dir_a.path().join("merge-plan.json");
        let plan_toml = dir_a.path().join("merge-plan.toml");
        fs::write(&plan_json, "{}").expect("json");
        fs::write(&plan_toml, "").expect("toml");
        let dropped_plans = classify_dropped_paths(&[plan_json.clone(), plan_toml]);
        assert_eq!(
            dropped_plans.plan_path.as_deref(),
            Some(plan_json.as_path())
        );
        assert!(
            dropped_plans
                .notices
                .iter()
                .any(|n| n.contains("MergePlan-Dateien"))
        );
    }

    #[test]
    fn inspect_directory_and_progress_tracker_report_expected_state() {
        let dir = tempdir().expect("tempdir");
        fs::write(dir.path().join("track1.mp3"), "a").expect("t1");
        fs::write(dir.path().join("track3.mp3"), "a").expect("t3");
        let preview = inspect_selected_directory(dir.path(), None);
        assert!(preview.ok);
        assert!(preview.has_warnings);
        assert!(preview.summary.contains("2 Track(s)"));

        let empty = tempdir().expect("empty");
        let err_preview = inspect_selected_directory(empty.path(), None);
        assert!(!err_preview.ok);

        let mut progress = ProgressState::starting(OperationKind::Analysis);
        assert!(progress.fraction.is_none());
        progress.apply_event(&PipelineEvent::StageProgress {
            stage: PipelineStage::AudioInspection,
            current: 1,
            total: 2,
            detail: "track1.mp3".to_owned(),
        });
        assert_eq!(progress.fraction, Some(0.5));
        progress.apply_event(&PipelineEvent::Warning {
            stage: PipelineStage::Discovery,
            message: "Test".to_owned(),
        });
        assert_eq!(progress.warnings.len(), 1);
        progress.apply_event(&PipelineEvent::ExportProgress(ExportProgress {
            out_time_sec: 5.0,
            total_duration_sec: 10.0,
            fraction: Some(0.5),
            speed: Some(12.0),
            total_size_bytes: None,
            finished: false,
        }));
        assert!(progress.detail.contains("12.0x"));
        progress.mark_cancelled();
        assert!(progress.active.is_none());
    }

    #[test]
    fn plan_summary_and_error_formatting_expose_low_confidence_details() {
        let outcome = sample_outcome(Confidence::Low);
        let summary = build_plan_summary(&outcome);
        assert_eq!(summary.low_confidence_count, 1);
        assert!(summary.details_text.contains("NIEDRIG"));
        assert!(summary.details_text.contains("FFmpeg-Befehl:"));

        let (title, detail) = format_pipeline_error(&PipelineError::Llm(
            merge_tracks_core::LlmError::MissingApiKey {
                env_var: GEMINI_API_KEY_ENV,
            },
        ));
        assert!(title.contains("LLM-Analyse"));
        assert!(detail.contains("API-Key"));

        let (t_title, t_detail) = format_pipeline_error(&PipelineError::Transcript(
            merge_tracks_core::TranscriptError::AuthenticationRequired {
                url: "https://docs.google.com/document/d/private/edit".to_owned(),
                reason: "HTTP 403".to_owned(),
            },
        ));
        assert!(t_title.contains("Transcript"));
        assert!(t_detail.contains("Google Docs OAuth2"));
        assert!(t_detail.contains("google-auth login"));
        assert!(t_detail.contains("docs/GOOGLE_OAUTH2.md"));
    }

    fn review_for_chapter(
        settings: &GuiSettings,
        filename: &str,
    ) -> crate::review_state::ReviewState {
        let (_, req) = settings
            .build_analyze_request(UserConfigSource::Disabled)
            .expect("analyze request");
        let mut outcome = sample_outcome(Confidence::High);
        outcome.plan.metadata.output_filename = filename.to_owned();
        outcome.output_path = merge_tracks_core::resolve_output_path(
            &req.audio_dir,
            req.output_override.as_deref(),
            &outcome.plan,
        )
        .expect("resolve output path");
        crate::review_state::ReviewState::from_analysis(outcome, req.audio_dir, settings.overwrite)
    }

    #[test]
    fn select_audio_dir_reduces_output_file_and_lets_next_analysis_name_the_file() {
        let root = tempdir().expect("tempdir");
        let ch58 = root.path().join("Kapitel 58");
        let ch59 = root.path().join("Kapitel 59");
        let target = root.path().join("fertig");
        for dir in [&ch58, &ch59, &target] {
            fs::create_dir(dir).expect("create dir");
        }
        let ch58_track = ch58.join("track1.mp3");
        fs::write(&ch58_track, "a").expect("track");

        let (mut settings, _) = GuiSettings::load_initial(&UserConfigSource::Disabled);
        settings
            .select_audio_dir(ch58.clone(), &UserConfigSource::Disabled)
            .expect("select ch58");
        settings.output_override = Some(ch58.join("Kapitel 58.mp3"));

        settings
            .select_audio_dir(ch59.clone(), &UserConfigSource::Disabled)
            .expect("select ch59");
        assert_eq!(settings.audio_dir.as_deref(), Some(ch59.as_path()));
        assert_eq!(settings.output_override, None);
        let review = review_for_chapter(&settings, "Buch - Kapitel 59.mp3");
        assert_eq!(review.default_output_dir, ch59);
        assert_eq!(review.output_filename_input, "Buch - Kapitel 59.mp3");
        assert_eq!(
            review.resolved_output_path,
            Some(ch59.join("Buch - Kapitel 59.mp3"))
        );

        settings.output_override = Some(target.join("Kapitel 59.mp3"));
        let dropped_dir = classify_dropped_paths(&[ch58_track])
            .audio_dir
            .expect("dropped track dir");
        settings
            .select_audio_dir(dropped_dir, &UserConfigSource::Disabled)
            .expect("drop ch58 track");
        assert_eq!(settings.output_override.as_deref(), Some(target.as_path()));
        let review = review_for_chapter(&settings, "Buch - Kapitel 58.mp3");
        assert_eq!(review.default_output_dir, target);
        assert_eq!(review.output_filename_input, "Buch - Kapitel 58.mp3");
        assert_eq!(
            review.resolved_output_path,
            Some(target.join("Buch - Kapitel 58.mp3"))
        );

        let dropped_folder = classify_dropped_paths(std::slice::from_ref(&ch59))
            .audio_dir
            .expect("dropped folder");
        settings
            .select_audio_dir(dropped_folder, &UserConfigSource::Disabled)
            .expect("drop ch59 folder");
        assert_eq!(settings.audio_dir.as_deref(), Some(ch59.as_path()));
        assert_eq!(settings.output_override.as_deref(), Some(target.as_path()));
    }

    #[test]
    fn select_audio_dir_handles_same_folder_new_folder_target_and_broken_config() {
        let root = tempdir().expect("tempdir");
        let ch58 = root.path().join("Kapitel 58");
        let ch59 = root.path().join("Kapitel 59");
        let target = root.path().join("fertig");
        for dir in [&ch58, &ch59, &target] {
            fs::create_dir(dir).expect("create dir");
        }

        let (mut settings, _) = GuiSettings::load_initial(&UserConfigSource::Disabled);
        settings
            .select_audio_dir(ch58.clone(), &UserConfigSource::Disabled)
            .expect("select ch58");

        let custom_in_ch58 = ch58.join("custom.mp3");
        settings.output_override = Some(custom_in_ch58.clone());
        settings
            .select_audio_dir(ch58.clone(), &UserConfigSource::Disabled)
            .expect("reselect ch58");
        assert_eq!(settings.output_override.as_ref(), Some(&custom_in_ch58));

        let custom_in_target = target.join("custom.mp3");
        settings.output_override = Some(custom_in_target.clone());
        settings
            .select_audio_dir(ch58.clone(), &UserConfigSource::Disabled)
            .expect("reselect ch58 with external target");
        assert_eq!(settings.output_override.as_ref(), Some(&custom_in_target));

        settings.output_override = Some(ch59.join("alt.mp3"));
        settings
            .select_audio_dir(ch59.clone(), &UserConfigSource::Disabled)
            .expect("switch to ch59 with file inside ch59");
        assert_eq!(settings.output_override, None);

        settings
            .select_audio_dir(ch58, &UserConfigSource::Disabled)
            .expect("back to ch58");
        settings.output_override = Some(ch59.clone());
        fs::write(ch59.join(".merge-tracks.toml"), "[pause_policy\n").expect("broken config");
        assert!(
            settings
                .select_audio_dir(ch59.clone(), &UserConfigSource::Disabled)
                .is_err()
        );
        assert_eq!(settings.audio_dir.as_deref(), Some(ch59.as_path()));
        assert_eq!(settings.output_override, None);
    }
}

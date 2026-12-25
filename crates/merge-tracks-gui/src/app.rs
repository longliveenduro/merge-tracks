//! Hauptfenster (`AdwApplicationWindow`) und Relm4-MVU-Steuerung für `merge-tracks`.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use merge_tracks_core::{
    AnalysisOutcome, ApiKey, KeyringAvailability, RunExportRequest, SplitValidationMode,
    UserConfigSource, save_merge_plan,
};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gdk, glib};
use relm4::{
    Component, ComponentParts, ComponentSender, RelmWidgetExt, SimpleComponent, WorkerController,
};

use crate::dialogs;
use crate::state::{
    ApiKeyStatus, DiscoveryPreview, GuiSettings, OperationKind, PlanSummaryView, ProgressState,
    build_plan_summary, classify_dropped_paths, inspect_selected_directory, read_env_api_key,
    resolve_analysis_api_key_input, resolve_api_key_status, validate_prompt_live,
};
use crate::ui_sections::{APP_CSS, GuiSections, LlmViewState, PauseField};
use crate::worker::{AnalysisJob, ExportJob, PipelineWorker, WorkerInput, WorkerOutput};

/// Nachrichten zum Öffnen nativer `xdg-desktop-portal`-Dialoge.
#[derive(Debug, Clone)]
pub enum DialogMsg {
    /// Öffnet die Ordnerauswahl.
    Folder,
    /// Öffnet die Transcript-Dateiauswahl.
    Transcript,
    /// Öffnet die Cover-Dateiauswahl.
    Cover,
    /// Öffnet die Ausgabedatei-Auswahl.
    Output,
    /// Öffnet den Speichern-Dialog für den `MergePlan`.
    SavePlan,
}

/// Nachrichten für Quell- und Zielpfade.
#[derive(Debug, Clone)]
pub enum SourceMsg {
    /// Neuer Audio-Ordner wurde per Dialog gewählt.
    FolderSelected(PathBuf),
    /// Lokale Transcript-Datei wurde gewählt.
    TranscriptFileSelected(PathBuf),
    /// Transcript-Textfeld wurde bearbeitet.
    TranscriptChanged(String),
    /// Transcript-Feld wird geleert.
    ClearTranscript,
    /// Explizites Cover-Bild wurde gewählt.
    CoverSelected(PathBuf),
    /// Explizites Cover wird zurückgesetzt.
    ClearCover,
}

/// Nachrichten für Ausgabepfad, LLM-Optionen, Prompt und Pausen-Defaults.
#[derive(Debug, Clone)]
pub enum ConfigMsg {
    /// Expliziter Ausgabepfad wurde gewählt.
    OutputPathSelected(PathBuf),
    /// Ausgabepfad wird zurückgesetzt.
    ClearOutput,
    /// Überschreib-Schalter wurde umgestellt.
    SetOverwrite(bool),
    /// Sitzungs-API-Key wurde geändert (nur RAM).
    SessionApiKeyChanged(String),
    /// Speichert den eingegebenen API-Key im System-Keyring.
    SaveApiKeyToKeyring,
    /// Entfernt den gespeicherten API-Key aus dem System-Keyring.
    DeleteApiKeyFromKeyring,
    /// Gemini-Modellname wurde geändert.
    ModelChanged(String),
    /// Prompt-Template wurde bearbeitet.
    PromptChanged(String),
    /// Prompt-Template wird auf den Standard zurückgesetzt.
    ResetPromptDefault,
    /// Ein einzelner Pausen-Default wurde angepasst.
    PauseChanged(PauseField, f64),
    /// Alle Pausen-Defaults werden zurückgesetzt.
    ResetPauseDefaults,
}

/// Nachrichten für Drag-&-Drop-Interaktionen.
#[derive(Debug, Clone)]
pub enum DropMsg {
    /// Dateien oder Ordner wurden per Drag & Drop abgelegt.
    FilesDropped(Vec<PathBuf>),
    /// Drag-Hover-Status über dem Fenster hat sich geändert.
    Hover(bool),
}

/// Nachrichten für Formular-, Dateiauswahl- und Drag-&-Drop-Änderungen.
#[derive(Debug, Clone)]
pub enum InputMsg {
    /// Quellpfad-Änderung.
    Source(SourceMsg),
    /// Ziel-, API- oder Prompt-/Pausen-Änderung.
    Config(ConfigMsg),
    /// Drag-&-Drop-Änderung.
    Drop(DropMsg),
}

/// Nachrichten für Pipeline-Aktionen.
#[derive(Debug, Clone)]
pub enum JobAction {
    /// Startet die Analyse-Pipeline.
    StartAnalysis,
    /// Fordert den Export des aktuellen Plans an (prüft `Confidence::Low`).
    RequestExport,
    /// Nutzer hat den Export trotz `Confidence::Low` ausdrücklich bestätigt.
    ConfirmLowConfidenceExport,
    /// Zielpfad für das Speichern des `MergePlan` wurde gewählt.
    SavePlanPathSelected(PathBuf),
    /// Bricht den laufenden Hintergrund-Task sofort ab.
    CancelJob,
}

/// Nachrichten für Fehlerkarte und Toasts.
#[derive(Debug, Clone)]
pub enum NoticeMsg {
    /// Blendet die aktuelle Fehlerkarte aus.
    DismissError,
    /// Zeigt eine kurze Toast-Meldung an.
    Toast(String),
    /// Zeigt einen Fehler in der Fehlerkarte an.
    Error {
        /// Kurzer Titel.
        title: String,
        /// Beschreibung.
        detail: String,
    },
}

/// Gebündelte Aktions- und Benachrichtigungs-Events.
#[derive(Debug, Clone)]
pub enum ActionMsg {
    /// Pipeline-Steuerung.
    Job(JobAction),
    /// Fehler- oder Toast-Hinweis.
    Notice(NoticeMsg),
}

/// Oberste MVU-Nachricht des Hauptfensters.
#[derive(Debug)]
pub enum AppMsg {
    /// Dialog öffnen.
    Dialog(DialogMsg),
    /// Eingabe- oder Drop-Änderung.
    Input(InputMsg),
    /// Benutzeraktion oder Benachrichtigung.
    Action(ActionMsg),
    /// Rückmeldung aus dem asynchronen Hintergrund-Worker.
    Worker(WorkerOutput),
}

/// Hauptmodell der GTK4/Libadwaita/Relm4-Anwendung.
#[derive(Debug)]
pub struct App {
    window: adw::ApplicationWindow,
    toast_overlay: adw::ToastOverlay,
    sections: GuiSections,
    syncing: Rc<Cell<bool>>,
    pulsing: Rc<Cell<bool>>,
    pulse_timer_active: Rc<Cell<bool>>,
    worker: WorkerController<PipelineWorker>,
    settings: GuiSettings,
    discovery_preview: Option<DiscoveryPreview>,
    prompt_error: Option<String>,
    progress: ProgressState,
    active_job_id: Option<u64>,
    next_job_id: u64,
    last_outcome: Option<AnalysisOutcome>,
    last_summary: Option<PlanSummaryView>,
    last_error: Option<(String, String)>,
    drag_active: bool,
    keyring_availability: Option<KeyringAvailability>,
    keyring_busy: bool,
}

#[relm4::component(pub)]
impl SimpleComponent for App {
    type Init = ();
    type Input = AppMsg;
    type Output = ();

    view! {
        #[name = "window"]
        adw::ApplicationWindow {
            set_default_width: 960,
            set_default_height: 780,
            set_title: Some("merge-tracks"),
            #[watch]
            set_class_active: ("drop-active", model.drag_active),

            #[name = "toast_overlay"]
            adw::ToastOverlay {
                adw::ToolbarView {
                    add_top_bar = &adw::HeaderBar {
                        #[wrap(Some)]
                        set_title_widget = &adw::WindowTitle::new(
                            "merge-tracks",
                            "Hörbuch-MP3s zusammenführen",
                        ),
                        pack_start = &gtk::Button {
                            set_label: "Analysieren",
                            add_css_class: "suggested-action",
                            #[watch]
                            set_sensitive: model.can_start_analysis(),
                            connect_clicked => AppMsg::Action(ActionMsg::Job(JobAction::StartAnalysis)),
                        },
                        pack_end = &gtk::Button {
                            set_label: "Abbrechen",
                            add_css_class: "destructive-action",
                            #[watch]
                            set_visible: model.is_busy(),
                            connect_clicked => AppMsg::Action(ActionMsg::Job(JobAction::CancelJob)),
                        },
                        pack_end = &gtk::Button {
                            set_label: "Exportieren",
                            #[watch]
                            set_sensitive: model.can_export(),
                            connect_clicked => AppMsg::Action(ActionMsg::Job(JobAction::RequestExport)),
                        },
                    },

                    #[wrap(Some)]
                    set_content = &gtk::ScrolledWindow {
                        set_hscrollbar_policy: gtk::PolicyType::Never,
                        adw::Clamp {
                            set_maximum_size: 860,
                            set_tightening_threshold: 640,
                            #[name = "content_box"]
                            gtk::Box {
                                set_orientation: gtk::Orientation::Vertical,
                                set_spacing: 20,
                                set_margin_all: 20,
                            }
                        }
                    }
                }
            }
        }
    }

    fn init(
        _init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        relm4::set_global_css(APP_CSS);
        let (settings, config_warning) =
            GuiSettings::load_initial(&UserConfigSource::SystemDefault);
        let syncing = Rc::new(Cell::new(false));
        let sections = GuiSections::build(&sender, &syncing);
        let worker = PipelineWorker::builder()
            .detach_worker(())
            .forward(sender.input_sender(), AppMsg::Worker);

        let mut model = Self::new(root.clone(), sections, syncing, worker, settings);
        model.last_error =
            config_warning.map(|detail| ("Hinweis zur Konfiguration".to_owned(), detail));
        model.prompt_error = validate_prompt_live(&model.settings.prompt_template).err();

        let widgets = view_output!();
        model.toast_overlay = widgets.toast_overlay.clone();
        model.sections.append_to(&widgets.content_box);
        attach_drop_target(&root, &sender);
        model.worker.emit(WorkerInput::CheckKeyring);
        model.sync_all_sections();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>) {
        match msg {
            AppMsg::Dialog(dialog_msg) => self.handle_dialog(dialog_msg, sender),
            AppMsg::Input(input_msg) => self.handle_input(input_msg),
            AppMsg::Action(action_msg) => self.handle_action(action_msg, sender),
            AppMsg::Worker(output) => self.handle_worker_output(output),
        }
        self.sync_all_sections();
        self.ensure_pulse_timer();
    }
}

impl App {
    fn new(
        window: adw::ApplicationWindow,
        sections: GuiSections,
        syncing: Rc<Cell<bool>>,
        worker: WorkerController<PipelineWorker>,
        settings: GuiSettings,
    ) -> Self {
        Self {
            window,
            toast_overlay: adw::ToastOverlay::new(),
            sections,
            syncing,
            pulsing: Rc::new(Cell::new(false)),
            pulse_timer_active: Rc::new(Cell::new(false)),
            worker,
            settings,
            discovery_preview: None,
            prompt_error: None,
            progress: ProgressState::default(),
            active_job_id: None,
            next_job_id: 1,
            last_outcome: None,
            last_summary: None,
            last_error: None,
            drag_active: false,
            keyring_availability: None,
            keyring_busy: false,
        }
    }

    fn is_busy(&self) -> bool {
        self.progress.active.is_some()
    }

    fn can_start_analysis(&self) -> bool {
        !self.is_busy() && !self.keyring_busy && self.settings.audio_dir.is_some()
    }

    fn can_export(&self) -> bool {
        !self.is_busy() && self.last_outcome.is_some()
    }

    fn current_api_key_status(&self) -> ApiKeyStatus {
        let env_key = read_env_api_key();
        resolve_api_key_status(
            env_key.as_deref(),
            &self.settings.session_api_key,
            self.keyring_availability.as_ref(),
        )
    }

    fn handle_dialog(&self, msg: DialogMsg, sender: ComponentSender<Self>) {
        let initial_dir = self.settings.audio_dir.as_deref();
        match msg {
            DialogMsg::Folder => dialogs::choose_audio_folder(&self.window, initial_dir, sender),
            DialogMsg::Transcript => {
                dialogs::choose_transcript_file(&self.window, initial_dir, sender);
            }
            DialogMsg::Cover => dialogs::choose_cover_file(&self.window, initial_dir, sender),
            DialogMsg::Output => {
                let name = self.suggested_output_filename();
                dialogs::choose_output_file(&self.window, initial_dir, &name, sender);
            }
            DialogMsg::SavePlan => {
                dialogs::choose_save_plan_file(
                    &self.window,
                    initial_dir,
                    "merge-plan.json",
                    sender,
                );
            }
        }
    }

    fn handle_input(&mut self, msg: InputMsg) {
        match msg {
            InputMsg::Source(source_msg) => self.handle_source_msg(source_msg),
            InputMsg::Config(config_msg) => self.handle_config_msg(config_msg),
            InputMsg::Drop(drop_msg) => self.handle_drop_msg(drop_msg),
        }
    }

    fn handle_source_msg(&mut self, msg: SourceMsg) {
        match msg {
            SourceMsg::FolderSelected(dir) => self.select_audio_dir(dir),
            SourceMsg::TranscriptFileSelected(path) => {
                self.settings.transcript_source = path.display().to_string();
            }
            SourceMsg::TranscriptChanged(text) => self.settings.transcript_source = text,
            SourceMsg::ClearTranscript => self.settings.transcript_source.clear(),
            SourceMsg::CoverSelected(path) => {
                self.settings.explicit_cover = Some(path);
                self.refresh_discovery();
            }
            SourceMsg::ClearCover => {
                self.settings.explicit_cover = None;
                self.refresh_discovery();
            }
        }
    }

    fn handle_config_msg(&mut self, msg: ConfigMsg) {
        match msg {
            ConfigMsg::OutputPathSelected(path) => self.settings.output_override = Some(path),
            ConfigMsg::ClearOutput => self.settings.output_override = None,
            ConfigMsg::SetOverwrite(flag) => self.settings.overwrite = flag,
            ConfigMsg::SessionApiKeyChanged(value) => self.settings.session_api_key = value,
            ConfigMsg::ModelChanged(model) => self.settings.llm_model = model,
            other => self.handle_keyring_or_template_msg(other),
        }
    }

    fn handle_keyring_or_template_msg(&mut self, msg: ConfigMsg) {
        match msg {
            ConfigMsg::SaveApiKeyToKeyring => self.save_api_key_to_keyring(),
            ConfigMsg::DeleteApiKeyFromKeyring => self.delete_api_key_from_keyring(),
            ConfigMsg::PromptChanged(template) => self.set_prompt(template),
            ConfigMsg::ResetPromptDefault => {
                self.settings.reset_prompt_default();
                self.prompt_error = validate_prompt_live(&self.settings.prompt_template).err();
            }
            ConfigMsg::PauseChanged(field, value) => self.set_pause_field(field, value),
            ConfigMsg::ResetPauseDefaults => self.settings.reset_pause_defaults(),
            _ => {}
        }
    }

    fn handle_drop_msg(&mut self, msg: DropMsg) {
        match msg {
            DropMsg::FilesDropped(paths) => self.handle_dropped_paths(&paths),
            DropMsg::Hover(active) => self.drag_active = active,
        }
    }

    fn handle_action(&mut self, msg: ActionMsg, sender: ComponentSender<Self>) {
        match msg {
            ActionMsg::Job(job_action) => self.handle_job_action(job_action, sender),
            ActionMsg::Notice(notice_msg) => self.handle_notice(notice_msg),
        }
    }

    fn handle_job_action(&mut self, action: JobAction, sender: ComponentSender<Self>) {
        match action {
            JobAction::StartAnalysis => self.start_analysis(),
            JobAction::RequestExport => self.request_export(sender),
            JobAction::ConfirmLowConfidenceExport => self.start_export(),
            JobAction::SavePlanPathSelected(path) => self.save_current_plan(&path),
            JobAction::CancelJob => self.cancel_job(),
        }
    }

    fn handle_notice(&mut self, msg: NoticeMsg) {
        match msg {
            NoticeMsg::DismissError => self.last_error = None,
            NoticeMsg::Toast(text) => self.show_toast(&text),
            NoticeMsg::Error { title, detail } => self.last_error = Some((title, detail)),
        }
    }

    fn handle_worker_output(&mut self, output: WorkerOutput) {
        if self.handle_keyring_output(&output) {
            return;
        }
        if worker_output_job_id(&output) != self.active_job_id || self.active_job_id.is_none() {
            return;
        }
        self.dispatch_job_output(output);
    }

    fn dispatch_job_output(&mut self, output: WorkerOutput) {
        match output {
            WorkerOutput::PipelineEvent { event, .. } => self.progress.apply_event(&event),
            WorkerOutput::AnalysisCompleted { outcome, .. } => self.finish_analysis(*outcome),
            WorkerOutput::ExportCompleted { result, .. } => self.finish_export(result),
            WorkerOutput::Cancelled { .. } => self.finish_cancelled(),
            WorkerOutput::Failed { title, detail, .. } => self.finish_failed(title, detail),
            _ => {}
        }
    }

    fn handle_keyring_output(&mut self, output: &WorkerOutput) -> bool {
        match output {
            WorkerOutput::KeyringChecked(availability) => {
                self.keyring_availability = Some(availability.clone());
            }
            WorkerOutput::KeyringSaved => self.finish_keyring_saved(),
            WorkerOutput::KeyringDeleted { removed } => self.finish_keyring_deleted(*removed),
            WorkerOutput::KeyringFailed {
                title,
                detail,
                availability,
            } => {
                self.keyring_busy = false;
                if let Some(updated) = availability {
                    self.keyring_availability = Some(updated.clone());
                }
                self.last_error = Some((title.clone(), detail.clone()));
            }
            _ => return false,
        }
        true
    }

    fn finish_keyring_saved(&mut self) {
        self.keyring_busy = false;
        self.settings.session_api_key.clear();
        self.keyring_availability = Some(KeyringAvailability::Stored);
        let env_set = read_env_api_key().is_some_and(|val| !val.trim().is_empty());
        let msg = if env_set {
            "API-Key im System-Keyring gespeichert (GEMINI_API_KEY hat aktuell Vorrang)."
        } else {
            "API-Key sicher im System-Keyring gespeichert."
        };
        self.show_toast(msg);
    }

    fn finish_keyring_deleted(&mut self, removed: bool) {
        self.keyring_busy = false;
        self.keyring_availability = Some(KeyringAvailability::Empty);
        let msg = if removed {
            "API-Key aus dem System-Keyring entfernt."
        } else {
            "Im System-Keyring war kein API-Key gespeichert."
        };
        self.show_toast(msg);
    }

    fn save_api_key_to_keyring(&mut self) {
        let key = match ApiKey::new(&self.settings.session_api_key) {
            Ok(key) => key,
            Err(err) => {
                self.last_error = Some(("Ungültiger API-Key".to_owned(), err.to_string()));
                return;
            }
        };
        self.keyring_busy = true;
        self.last_error = None;
        self.worker.emit(WorkerInput::SaveApiKeyToKeyring(key));
    }

    fn delete_api_key_from_keyring(&mut self) {
        self.keyring_busy = true;
        self.last_error = None;
        self.worker.emit(WorkerInput::DeleteApiKeyFromKeyring);
    }

    fn select_audio_dir(&mut self, dir: PathBuf) {
        if let Err(err) = self
            .settings
            .apply_folder_defaults(&dir, &UserConfigSource::SystemDefault)
        {
            self.last_error = Some(("Ordner-Konfiguration fehlerhaft".to_owned(), err));
        }
        self.settings.audio_dir = Some(dir);
        self.prompt_error = validate_prompt_live(&self.settings.prompt_template).err();
        self.refresh_discovery();
    }

    fn handle_dropped_paths(&mut self, paths: &[PathBuf]) {
        self.drag_active = false;
        let outcome = classify_dropped_paths(paths);
        if let Some(dir) = outcome.audio_dir {
            self.select_audio_dir(dir);
        }
        if let Some(cover) = outcome.cover_path {
            self.settings.explicit_cover = Some(cover);
            self.refresh_discovery();
        }
        if let Some(transcript) = outcome.transcript_path {
            self.settings.transcript_source = transcript.display().to_string();
        }
        for notice in outcome.notices {
            self.show_toast(&notice);
        }
    }

    fn refresh_discovery(&mut self) {
        self.discovery_preview =
            self.settings.audio_dir.as_deref().map(|dir| {
                inspect_selected_directory(dir, self.settings.explicit_cover.as_deref())
            });
    }

    fn set_prompt(&mut self, template: String) {
        self.prompt_error = validate_prompt_live(&template).err();
        self.settings.prompt_template = template;
    }

    fn set_pause_field(&mut self, field: PauseField, value: f64) {
        let policy = &mut self.settings.pause_policy;
        match field {
            PauseField::AfterTitle => policy.after_title_sec = value,
            PauseField::BetweenSections => policy.between_sections_sec = value,
            PauseField::BetweenTracks => policy.between_tracks_sec = value,
            PauseField::BeforeBonus => policy.before_bonus_sec = value,
            PauseField::MinPause => policy.min_pause_sec = value,
            PauseField::MaxPause => policy.max_pause_sec = value,
        }
    }

    fn start_analysis(&mut self) {
        let env_key = read_env_api_key();
        let api_key = match resolve_analysis_api_key_input(
            env_key.as_deref(),
            &self.settings.session_api_key,
            self.keyring_availability.as_ref(),
        ) {
            Ok(key) => key,
            Err(detail) => {
                self.last_error = Some(("API-Key fehlt".to_owned(), detail));
                return;
            }
        };
        let (config, request) = match self
            .settings
            .build_analyze_request(UserConfigSource::SystemDefault)
        {
            Ok(pair) => pair,
            Err(detail) => {
                self.last_error = Some(("Eingaben unvollständig oder ungültig".to_owned(), detail));
                return;
            }
        };
        let job_id = self.allocate_job_id(OperationKind::Analysis);
        let job = AnalysisJob {
            job_id,
            config,
            request,
            api_key,
        };
        self.worker.emit(WorkerInput::StartAnalysis(Box::new(job)));
    }

    fn request_export(&mut self, sender: ComponentSender<Self>) {
        let Some(summary) = &self.last_summary else {
            return;
        };
        if summary.low_confidence_count > 0 {
            dialogs::confirm_low_confidence_export(
                &self.window,
                summary.low_confidence_count,
                &summary.low_confidence_details,
                sender,
            );
            return;
        }
        self.start_export();
    }

    fn start_export(&mut self) {
        let Some(outcome) = &self.last_outcome else {
            return;
        };
        let mut export_options = merge_tracks_core::ExportOptions::default();
        export_options = export_options.with_overwrite(self.settings.overwrite);
        let output_path = self
            .settings
            .output_override
            .clone()
            .filter(|path| !path.is_dir())
            .unwrap_or_else(|| outcome.output_path.clone());
        let request = RunExportRequest {
            plan: outcome.plan.clone(),
            output_path,
            config: outcome.config.clone(),
            export_options,
            split_validation_mode: SplitValidationMode::AllowLowConfidence,
        };
        let job_id = self.allocate_job_id(OperationKind::Export);
        let job = ExportJob { job_id, request };
        self.worker.emit(WorkerInput::StartExport(Box::new(job)));
    }

    fn save_current_plan(&mut self, path: &std::path::Path) {
        let Some(outcome) = &self.last_outcome else {
            return;
        };
        match save_merge_plan(&outcome.plan, path) {
            Ok(format) => self.show_toast(&format!(
                "MergePlan ({format:?}) gespeichert: {}",
                path.display()
            )),
            Err(err) => {
                self.last_error = Some((
                    "Plan konnte nicht gespeichert werden".to_owned(),
                    err.to_string(),
                ));
            }
        }
    }

    fn cancel_job(&mut self) {
        if self.active_job_id.is_some() {
            self.worker.emit(WorkerInput::Cancel);
        }
    }

    fn allocate_job_id(&mut self, kind: OperationKind) -> u64 {
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        self.active_job_id = Some(job_id);
        self.last_error = None;
        self.progress = ProgressState::starting(kind);
        job_id
    }

    fn finish_analysis(&mut self, outcome: AnalysisOutcome) {
        self.active_job_id = None;
        let summary = build_plan_summary(&outcome);
        self.progress
            .mark_completed("Analyse abgeschlossen", summary.headline.clone());
        self.last_summary = Some(summary);
        self.last_outcome = Some(outcome);
        self.show_toast("MergePlan erstellt – bereit zur Prüfung & zum Export.");
    }

    fn finish_export(&mut self, result: merge_tracks_core::ExportResult) {
        self.active_job_id = None;
        let target = result.output_path.display().to_string();
        self.progress
            .mark_completed("Export abgeschlossen", target.clone());
        self.show_toast(&format!("Audio exportiert: {target}"));
    }

    fn finish_cancelled(&mut self) {
        self.active_job_id = None;
        self.progress.mark_cancelled();
        self.show_toast("Vorgang abgebrochen.");
    }

    fn finish_failed(&mut self, title: String, detail: String) {
        self.active_job_id = None;
        self.progress.mark_failed(&title);
        self.last_error = Some((title, detail));
    }

    fn suggested_output_filename(&self) -> String {
        self.last_outcome
            .as_ref()
            .and_then(|outcome| outcome.output_path.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("kapitel.mp3")
            .to_owned()
    }

    fn sync_all_sections(&self) {
        let busy = self.is_busy();
        self.sections.inputs.sync(
            &self.settings,
            self.discovery_preview.as_ref(),
            busy,
            &self.syncing,
        );
        self.sections.llm.sync(
            &LlmViewState {
                key_status: self.current_api_key_status(),
                keyring: self.keyring_availability.as_ref(),
                session_api_key: &self.settings.session_api_key,
                model: &self.settings.llm_model,
                busy,
                keyring_busy: self.keyring_busy,
            },
            &self.syncing,
        );
        self.sections.config.sync(
            &self.settings,
            self.prompt_error.as_deref(),
            busy,
            &self.syncing,
        );
        self.sections.execution.sync(
            &self.progress,
            self.last_error.as_ref(),
            self.last_summary.as_ref(),
        );
    }

    fn ensure_pulse_timer(&self) {
        let should_pulse = self.progress.active.is_some() && self.progress.fraction.is_none();
        self.pulsing.set(should_pulse);
        if !should_pulse || self.pulse_timer_active.get() {
            return;
        }
        self.pulse_timer_active.set(true);
        let pulsing = Rc::clone(&self.pulsing);
        let timer_active = Rc::clone(&self.pulse_timer_active);
        let bar = self.sections.execution.progress_bar.clone();
        glib::timeout_add_local(Duration::from_millis(120), move || {
            if !pulsing.get() {
                timer_active.set(false);
                return glib::ControlFlow::Break;
            }
            bar.pulse();
            glib::ControlFlow::Continue
        });
    }

    fn show_toast(&self, text: &str) {
        self.toast_overlay.add_toast(build_toast(text));
    }
}

fn attach_drop_target(window: &adw::ApplicationWindow, sender: &ComponentSender<App>) {
    let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    let hover_enter = sender.clone();
    target.connect_enter(move |_, _, _| {
        hover_enter.input(AppMsg::Input(InputMsg::Drop(DropMsg::Hover(true))));
        gdk::DragAction::COPY
    });
    let hover_leave = sender.clone();
    target.connect_leave(move |_| {
        hover_leave.input(AppMsg::Input(InputMsg::Drop(DropMsg::Hover(false))));
    });
    let drop_tx = sender.clone();
    target.connect_drop(move |_, value, _, _| {
        let Ok(file_list) = value.get::<gdk::FileList>() else {
            return false;
        };
        let paths: Vec<PathBuf> = file_list
            .files()
            .into_iter()
            .filter_map(|file| file.path())
            .collect();
        if paths.is_empty() {
            return false;
        }
        drop_tx.input(AppMsg::Input(InputMsg::Drop(DropMsg::FilesDropped(paths))));
        true
    });
    window.add_controller(target);
}

fn build_toast(text: &str) -> adw::Toast {
    adw::Toast::builder().title(text).use_markup(false).build()
}

fn worker_output_job_id(output: &WorkerOutput) -> Option<u64> {
    match output {
        WorkerOutput::PipelineEvent { job_id, .. }
        | WorkerOutput::AnalysisCompleted { job_id, .. }
        | WorkerOutput::ExportCompleted { job_id, .. }
        | WorkerOutput::Cancelled { job_id }
        | WorkerOutput::Failed { job_id, .. } => Some(*job_id),
        WorkerOutput::KeyringChecked(_)
        | WorkerOutput::KeyringSaved
        | WorkerOutput::KeyringDeleted { .. }
        | WorkerOutput::KeyringFailed { .. } => None,
    }
}

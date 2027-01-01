//! Hauptfenster (`AdwApplicationWindow`) und Relm4-MVU-Steuerung für `merge-tracks`.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use merge_tracks_core::{
    AnalysisOutcome, ApiKey, KeyringAvailability, PreviewOptions, RunExportRequest,
    SplitValidationMode, UserConfigSource, default_last_inputs_path, default_log_path,
    load_merge_plan, redact_log_text, save_merge_plan,
};
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gdk, glib};
use relm4::{
    Component, ComponentParts, ComponentSender, RelmWidgetExt, SimpleComponent, WorkerController,
};
use tracing::error;

use crate::about;
use crate::audio_preview::AudioPreviewPlayer;
use crate::dialogs;
use crate::google_oauth_state::{
    GoogleOAuthLoginSource, GoogleOAuthState, OAuthLoginUrl, read_env_masked_client_id,
};
use crate::input_memory::InputMemory;
use crate::notifications;
use crate::review_state::{MetadataField, NewSplitDraft, PreviewKey, PreviewUiState, ReviewState};
use crate::review_ui::{ReviewSectionWidgets, ReviewViewContext};
use crate::state::{
    ApiKeyStatus, DiscoveryPreview, GuiSettings, OperationKind, PauseField, PlanSummaryView,
    ProgressState, build_plan_summary, classify_dropped_paths, inspect_selected_directory,
    read_env_api_key, resolve_analysis_api_key_input, resolve_api_key_status, validate_prompt_live,
};
use crate::ui_sections::{APP_CSS, ConfigViewState, GuiSections, LlmViewState};
use crate::worker::{
    AnalysisJob, ExportJob, GoogleOAuthLoginJob, PipelineWorker, PreviewJob, WorkerInput,
    WorkerOutput,
};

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
    /// Öffnet den Laden-Dialog für eine gespeicherte `MergePlan`-Datei.
    LoadPlan,
    /// Öffnet die Cover-Auswahl für den aktiven Review-Plan.
    ReviewCover,
    /// Öffnet die JSON-Dateiauswahl für Google-Docs-OAuth2-Client-Credentials.
    GoogleOAuthCredentials,
    /// Öffnet den „Über merge-tracks“-Dialog (Version, Lizenz, Links, Debug-Infos).
    About,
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
    /// Fordert den Export des aktuellen Plans an (öffnet Bestätigungsdialog).
    RequestExport,
    /// Nutzer hat den Export im Bestätigungsdialog freigegeben.
    ConfirmExport,
    /// Zielpfad für das Speichern des `MergePlan` wurde gewählt.
    SavePlanPathSelected(PathBuf),
    /// Pfad einer zu ladenden `MergePlan`-Datei wurde gewählt.
    LoadPlanPathSelected(PathBuf),
    /// Wechselt auf den Tab „Review & Export“.
    OpenReviewTab,
    /// Wechselt auf den Tab „Vorbereitung“.
    OpenSetupTab,
    /// Öffnet den Zielordner für einen konkreten Dateipfad.
    OpenOutputFolder(PathBuf),
    /// Öffnet den Zielordner des zuletzt exportierten Kapitels.
    OpenLastOutputFolder,
    /// Öffnet den Ordner mit dem persistenten Logfile.
    OpenLogFolder,
    /// Bricht den laufenden Hintergrund-Task sofort ab.
    CancelJob,
}

/// Nachrichten für den interaktiven GUI-Review-Editor.
#[derive(Debug, Clone)]
pub enum ReviewMsg {
    /// Pause zwischen Tracks ein-/ausschalten.
    ToggleBetweenPause(u32, bool),
    /// Zusätzliche Dauer einer Pause zwischen Tracks setzen.
    SetBetweenPauseDuration(u32, f64),
    /// Begründung einer Pause zwischen Tracks aktualisieren.
    SetBetweenPauseReason(u32, String),
    /// Interne Split-Pause ein-/ausschalten.
    ToggleSplit(u64, bool),
    /// Zusätzliche Dauer eines internen Splits setzen.
    SetSplitPauseDuration(u64, f64),
    /// Zeitstempel eines internen Splits feinjustieren.
    SetSplitTimestamp(u64, f64),
    /// Zeitstempel eines internen Splits relativ verschieben.
    NudgeSplitTimestamp(u64, f64),
    /// Internen Split auf das beste Stille-Tal einrasten.
    SnapSplitToSilence(u64),
    /// Begründung eines internen Splits aktualisieren.
    SetSplitReason(u64, String),
    /// Neuen internen Split hinzufügen.
    AddSplit(NewSplitDraft),
    /// Internen Split löschen.
    DeleteSplit(u64),
    /// Ein ID3v2.3-Metadatenfeld ändern.
    SetMetadata(MetadataField, String),
    /// Zieldateinamen bearbeiten.
    SetOutputFilename(String),
    /// Cover-Bild im Review-Editor setzen.
    CoverSelected(PathBuf),
    /// Cover-Bild im Review-Editor entfernen.
    ClearCover,
    /// Überschreib-Schalter im Review-Editor umschalten.
    SetOverwrite(bool),
    /// Audio-Vorschau starten oder stoppen.
    TogglePreview(PreviewKey),
    /// Laufende/aktive Audio-Vorschau stoppen und schließen.
    StopPreview,
    /// Wiedergabe der aktiven Audio-Vorschau ist beendet.
    PreviewEnded(u64),
    /// Wiedergabefehler im `gtk::MediaFile`-Stream.
    PreviewPlaybackError {
        /// Zugehörige Anfrage-ID.
        request_id: u64,
        /// Fehlermeldung des Media-Backends.
        detail: String,
    },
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

/// Nachrichten für die optionale Google-Docs-OAuth2-Verwaltung.
#[derive(Debug, Clone)]
pub enum GoogleOAuthMsg {
    /// Fragt den passiven Keyring-Status erneut ab (ohne Entsperr-Dialog).
    RefreshStatus,
    /// Entsperrt den System-Keyring auf ausdrücklichen Nutzerwunsch und lädt die Zusammenfassung.
    UnlockAndLoadStatus,
    /// Startet Re-Login (bei gespeicherten/Env-Credentials) oder öffnet die JSON-Auswahl.
    StartPrimaryLogin,
    /// Aktualisiert den für den nächsten Login gewählten OAuth2-Scope.
    SelectScope(merge_tracks_core::GoogleOAuthScope),
    /// Vom Nutzer gewählte `client_secret_*.json`-Datei.
    CredentialsFileSelected(PathBuf),
    /// Bricht einen laufenden Loopback-Login sofort ab.
    CancelLogin,
    /// Öffnet die laufende Login-URL erneut über das Desktop-Portal.
    OpenPendingUrlInBrowser,
    /// Kopiert die laufende Login-URL in die Zwischenablage.
    CopyPendingUrl,
    /// Das Desktop-Portal konnte die Login-URL nicht automatisch öffnen.
    BrowserLaunchFailed {
        /// Zugehörige Anfrage-ID.
        request_id: u64,
        /// Fehlermeldung.
        detail: String,
    },
    /// Öffnet den Bestätigungsdialog zum Abmelden.
    RequestLogout,
    /// Nutzer hat die Abmeldung bestätigt.
    ConfirmLogout,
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
    /// Bearbeitung oder Audio-Vorschau im Review-Editor.
    Review(ReviewMsg),
    /// Google-Docs-OAuth2-Steuerung (Login, Status, Logout).
    GoogleOAuth(GoogleOAuthMsg),
    /// Rückmeldung aus dem asynchronen Hintergrund-Worker.
    Worker(WorkerOutput),
}

/// Hauptmodell der GTK4/Libadwaita/Relm4-Anwendung.
#[derive(Debug)]
pub struct App {
    window: adw::ApplicationWindow,
    toast_overlay: adw::ToastOverlay,
    view_stack: adw::ViewStack,
    review_page: adw::ViewStackPage,
    sections: GuiSections,
    review_widgets: ReviewSectionWidgets,
    banner_bar: gtk::Box,
    banner_label: gtk::Label,
    banner_progress: gtk::ProgressBar,
    syncing: Rc<Cell<bool>>,
    pulsing: Rc<Cell<bool>>,
    pulse_timer_active: Rc<Cell<bool>>,
    worker: WorkerController<PipelineWorker>,
    settings: GuiSettings,
    memory: InputMemory,
    discovery_preview: Option<DiscoveryPreview>,
    prompt_error: Option<String>,
    pause_save_error: Option<String>,
    progress: ProgressState,
    active_job_id: Option<u64>,
    next_job_id: u64,
    review_state: Option<ReviewState>,
    last_summary: Option<PlanSummaryView>,
    last_error: Option<(String, String)>,
    last_exported_path: Option<PathBuf>,
    active_export_started_at: Option<Instant>,
    preview_player: AudioPreviewPlayer,
    preview_ui: PreviewUiState,
    active_preview_id: Option<u64>,
    next_preview_id: u64,
    drag_active: bool,
    keyring_availability: Option<KeyringAvailability>,
    keyring_busy: bool,
    google_oauth: GoogleOAuthState,
}

#[relm4::component(pub)]
impl SimpleComponent for App {
    type Init = ();
    type Input = AppMsg;
    type Output = ();

    view! {
        #[name = "window"]
        adw::ApplicationWindow {
            set_default_width: 1040,
            set_default_height: 820,
            set_title: Some("merge-tracks"),
            #[watch]
            set_class_active: ("drop-active", model.drag_active),

            #[name = "toast_overlay"]
            adw::ToastOverlay {
                adw::ToolbarView {
                    add_top_bar = &adw::HeaderBar {
                        #[name = "view_switcher"]
                        #[wrap(Some)]
                        set_title_widget = &adw::ViewSwitcher {
                            set_policy: adw::ViewSwitcherPolicy::Wide,
                        },
                        pack_start = &gtk::Button {
                            set_label: "Analysieren",
                            add_css_class: "suggested-action",
                            #[watch]
                            set_sensitive: model.can_start_analysis(),
                            connect_clicked => AppMsg::Action(ActionMsg::Job(JobAction::StartAnalysis)),
                        },
                        pack_start = &gtk::Button {
                            set_label: "Plan laden…",
                            #[watch]
                            set_sensitive: !model.is_busy(),
                            connect_clicked => AppMsg::Dialog(DialogMsg::LoadPlan),
                        },
                        pack_end: &primary_menu_button,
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
                    set_content = &gtk::Box {
                        set_orientation: gtk::Orientation::Vertical,

                        #[name = "banner_bar"]
                        gtk::Box {
                            set_orientation: gtk::Orientation::Horizontal,
                            set_spacing: 12,
                            set_margin_top: 8,
                            set_margin_bottom: 8,
                            set_margin_start: 16,
                            set_margin_end: 16,
                            set_visible: false,
                            #[name = "banner_label"]
                            gtk::Label {
                                set_halign: gtk::Align::Start,
                                set_hexpand: true,
                                set_ellipsize: gtk::pango::EllipsizeMode::End,
                            },
                            #[name = "banner_progress"]
                            gtk::ProgressBar {
                                set_width_request: 220,
                                set_valign: gtk::Align::Center,
                                set_show_text: true,
                            },
                        },

                        #[name = "view_stack"]
                        adw::ViewStack {
                            set_vexpand: true,
                        }
                    },

                    add_bottom_bar: &version_footer,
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
        gtk::Window::set_default_icon_name(crate::APP_ID);
        let (mut settings, config_warning) =
            GuiSettings::load_initial(&UserConfigSource::SystemDefault);
        let (memory, restored) = InputMemory::restore(
            default_last_inputs_path(),
            &mut settings,
            &UserConfigSource::SystemDefault,
        );
        let syncing = Rc::new(Cell::new(false));
        let sections = GuiSections::build(&sender, &syncing);
        let review_widgets = ReviewSectionWidgets::build(&sender, &syncing);
        let worker = PipelineWorker::builder()
            .detach_worker(())
            .forward(sender.input_sender(), AppMsg::Worker);

        let mut model = Self::new(AppInitParts {
            window: root.clone(),
            sections,
            review_widgets,
            syncing,
            worker,
            settings,
        });
        model.memory = memory;
        model.refresh_discovery();
        model.last_error = restored.problem.clone().or_else(|| {
            config_warning.map(|detail| ("Hinweis zur Konfiguration".to_owned(), detail))
        });
        log_new_error(None, model.last_error.as_ref());
        model.prompt_error = validate_prompt_live(&model.settings.prompt_template).err();

        let primary_menu_button = about::build_primary_menu_button();
        let version_footer = about::build_version_footer(&sender);
        let widgets = view_output!();
        model.toast_overlay = widgets.toast_overlay.clone();
        model.view_stack = widgets.view_stack.clone();
        model.banner_bar = widgets.banner_bar.clone();
        model.banner_label = widgets.banner_label.clone();
        model.banner_progress = widgets.banner_progress.clone();
        model.review_page = configure_view_stack(&widgets, &model.sections, &model.review_widgets);
        attach_drop_target(&root, &sender);
        about::register_window_actions(&root, sender.clone());
        notifications::register_desktop_integration(
            &relm4::main_application(),
            &root,
            sender.clone(),
        );
        if let Some(notice) = restored.notice() {
            model.show_toast(&notice);
        }
        model.worker.emit(WorkerInput::CheckKeyring);
        model.worker.emit(WorkerInput::CheckGoogleOAuth);
        model.sync_all_sections(&sender);
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>) {
        let shown_error = self.last_error.clone();
        match msg {
            AppMsg::Dialog(dialog_msg) => self.handle_dialog(dialog_msg, sender.clone()),
            AppMsg::Input(input_msg) => self.handle_input(input_msg),
            AppMsg::Action(action_msg) => self.handle_action(action_msg, sender.clone()),
            AppMsg::Review(review_msg) => self.handle_review_msg(review_msg),
            AppMsg::GoogleOAuth(oauth_msg) => {
                self.handle_google_oauth_msg(oauth_msg, sender.clone())
            }
            AppMsg::Worker(output) => self.handle_worker_output(output, &sender),
        }
        self.remember_inputs();
        log_new_error(shown_error.as_ref(), self.last_error.as_ref());
        self.sync_all_sections(&sender);
        self.ensure_pulse_timer();
    }
}

struct AppInitParts {
    window: adw::ApplicationWindow,
    sections: GuiSections,
    review_widgets: ReviewSectionWidgets,
    syncing: Rc<Cell<bool>>,
    worker: WorkerController<PipelineWorker>,
    settings: GuiSettings,
}

impl App {
    fn new(parts: AppInitParts) -> Self {
        let view_stack = adw::ViewStack::new();
        let placeholder = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let review_page = view_stack.add_titled(&placeholder, Some("placeholder"), "Review");
        Self {
            window: parts.window,
            toast_overlay: adw::ToastOverlay::new(),
            view_stack,
            review_page,
            sections: parts.sections,
            review_widgets: parts.review_widgets,
            banner_bar: gtk::Box::new(gtk::Orientation::Horizontal, 8),
            banner_label: gtk::Label::new(None),
            banner_progress: gtk::ProgressBar::new(),
            syncing: parts.syncing,
            pulsing: Rc::new(Cell::new(false)),
            pulse_timer_active: Rc::new(Cell::new(false)),
            worker: parts.worker,
            settings: parts.settings,
            memory: InputMemory::default(),
            discovery_preview: None,
            prompt_error: None,
            pause_save_error: None,
            progress: ProgressState::default(),
            active_job_id: None,
            next_job_id: 1,
            review_state: None,
            last_summary: None,
            last_error: None,
            last_exported_path: None,
            active_export_started_at: None,
            preview_player: AudioPreviewPlayer::default(),
            preview_ui: PreviewUiState::Idle,
            active_preview_id: None,
            next_preview_id: 1,
            drag_active: false,
            keyring_availability: None,
            keyring_busy: false,
            google_oauth: GoogleOAuthState::new(read_env_masked_client_id()),
        }
    }

    fn is_busy(&self) -> bool {
        self.progress.active.is_some()
    }

    fn can_start_analysis(&self) -> bool {
        !self.is_busy()
            && !self.keyring_busy
            && !self.google_oauth.is_busy()
            && self.settings.audio_dir.is_some()
    }

    fn can_export(&self) -> bool {
        !self.is_busy()
            && self
                .review_state
                .as_ref()
                .is_some_and(ReviewState::can_export)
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
        let initial_dir = self
            .review_state
            .as_ref()
            .map(|r| r.default_output_dir.as_path())
            .or(self.settings.audio_dir.as_deref());
        match msg {
            DialogMsg::About => about::show_about_dialog(&self.window),
            DialogMsg::Folder => {
                dialogs::choose_audio_folder(
                    &self.window,
                    self.settings.audio_dir.as_deref(),
                    sender,
                );
            }
            DialogMsg::Transcript => {
                dialogs::choose_transcript_file(&self.window, initial_dir, sender);
            }
            DialogMsg::Cover => dialogs::choose_cover_file(&self.window, initial_dir, sender),
            DialogMsg::Output => {
                let name = self.suggested_output_filename();
                dialogs::choose_output_file(&self.window, initial_dir, &name, sender);
            }
            other => self.handle_plan_or_review_dialog(other, initial_dir, sender),
        }
    }

    fn handle_plan_or_review_dialog(
        &self,
        msg: DialogMsg,
        initial_dir: Option<&std::path::Path>,
        sender: ComponentSender<Self>,
    ) {
        match msg {
            DialogMsg::SavePlan => {
                let name = self.review_state.as_ref().map_or_else(
                    || "merge-plan.json".to_owned(),
                    ReviewState::suggested_plan_filename,
                );
                dialogs::choose_save_plan_file(&self.window, initial_dir, &name, sender);
            }
            DialogMsg::LoadPlan => {
                dialogs::choose_load_plan_file(&self.window, initial_dir, sender)
            }
            DialogMsg::ReviewCover => {
                dialogs::choose_review_cover_file(&self.window, initial_dir, sender);
            }
            DialogMsg::GoogleOAuthCredentials => {
                dialogs::choose_google_oauth_credentials_file(&self.window, initial_dir, sender);
            }
            _ => {}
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
            ConfigMsg::OutputPathSelected(path) => self.apply_output_override(path),
            ConfigMsg::ClearOutput => self.settings.output_override = None,
            ConfigMsg::SetOverwrite(flag) => self.apply_overwrite(flag),
            ConfigMsg::SessionApiKeyChanged(value) => self.settings.session_api_key = value,
            ConfigMsg::ModelChanged(model) => self.set_model(model),
            other => self.handle_keyring_or_template_msg(other),
        }
    }

    fn apply_output_override(&mut self, path: PathBuf) {
        self.settings.output_override = Some(path.clone());
        if let Some(review) = &mut self.review_state {
            review.set_output_path_override(path);
        }
    }

    fn apply_overwrite(&mut self, flag: bool) {
        self.settings.overwrite = flag;
        if let Some(review) = &mut self.review_state {
            review.set_overwrite(flag);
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
                self.persist_prompt();
            }
            ConfigMsg::PauseChanged(field, value) => self.set_pause_field(field, value),
            ConfigMsg::ResetPauseDefaults => self.reset_pause_fields(),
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
            JobAction::ConfirmExport => self.start_export(),
            JobAction::SavePlanPathSelected(path) => self.save_current_plan(&path),
            JobAction::LoadPlanPathSelected(path) => self.load_plan_from_path(&path),
            other => self.handle_navigation_or_cancel(other, sender),
        }
    }

    fn handle_navigation_or_cancel(&mut self, action: JobAction, sender: ComponentSender<Self>) {
        match action {
            JobAction::OpenReviewTab => self.view_stack.set_visible_child_name("review"),
            JobAction::OpenSetupTab => self.view_stack.set_visible_child_name("setup"),
            JobAction::OpenOutputFolder(path) => {
                dialogs::open_containing_folder(&self.window, &path, sender);
            }
            JobAction::OpenLastOutputFolder => self.open_last_output_folder(sender),
            JobAction::OpenLogFolder => self.open_log_folder(sender),
            JobAction::CancelJob => self.cancel_job(),
            _ => {}
        }
    }

    fn open_last_output_folder(&self, sender: ComponentSender<Self>) {
        if let Some(path) = self.last_exported_path.clone() {
            dialogs::open_containing_folder(&self.window, &path, sender);
        }
    }

    fn open_log_folder(&self, sender: ComponentSender<Self>) {
        match default_log_path() {
            Some(log_file) => dialogs::open_log_folder(&self.window, &log_file, sender),
            None => self.show_toast("Kein Log-Ordner: XDG_STATE_HOME bzw. HOME fehlt."),
        }
    }

    fn handle_notice(&mut self, msg: NoticeMsg) {
        match msg {
            NoticeMsg::DismissError => self.last_error = None,
            NoticeMsg::Toast(text) => self.show_toast(&text),
            NoticeMsg::Error { title, detail } => self.last_error = Some((title, detail)),
        }
    }

    fn handle_review_msg(&mut self, msg: ReviewMsg) {
        if self.handle_preview_msg(&msg) {
            return;
        }
        let outcome = self.apply_review_edit(msg);
        self.apply_review_outcome(outcome);
    }

    fn apply_review_edit(&mut self, msg: ReviewMsg) -> ReviewEditOutcome {
        let Some(review) = &mut self.review_state else {
            return ReviewEditOutcome::default();
        };
        let mut out = ReviewEditOutcome::default();
        match msg {
            ReviewMsg::ToggleBetweenPause(idx, enabled) => {
                review.set_between_pause_enabled(idx, enabled);
                out.stop_key = Some(PreviewKey::BetweenTrack(idx));
            }
            ReviewMsg::SetBetweenPauseDuration(idx, dur) => {
                review.set_between_pause_duration(idx, dur);
                out.stop_key = Some(PreviewKey::BetweenTrack(idx));
            }
            ReviewMsg::SetBetweenPauseReason(idx, reason) => {
                review.set_between_pause_reason(idx, reason);
            }
            other => apply_split_or_meta_edit(review, other, &mut out, &mut self.settings),
        }
        out
    }

    fn apply_review_outcome(&mut self, outcome: ReviewEditOutcome) {
        if let Some(key) = outcome.stop_key
            && self.preview_ui.key() == Some(key)
        {
            self.stop_preview();
        }
        if let Some(text) = outcome.toast {
            self.show_toast(&text);
        }
        if let Some(err) = outcome.error {
            self.last_error = Some(err);
        }
    }

    fn handle_preview_msg(&mut self, msg: &ReviewMsg) -> bool {
        match msg {
            ReviewMsg::TogglePreview(key) => self.toggle_preview(*key),
            ReviewMsg::StopPreview => self.stop_preview(),
            ReviewMsg::PreviewEnded(request_id) => self.mark_preview_ended(*request_id),
            ReviewMsg::PreviewPlaybackError { request_id, detail } => {
                self.mark_preview_error(*request_id, detail);
            }
            _ => return false,
        }
        true
    }

    fn mark_preview_ended(&mut self, request_id: u64) {
        if self.active_preview_id != Some(request_id) {
            return;
        }
        if let PreviewUiState::Playing {
            key,
            label,
            duration_sec,
        } = self.preview_ui.clone()
        {
            self.preview_ui = PreviewUiState::Ready {
                key,
                label,
                duration_sec,
            };
        }
    }

    fn mark_preview_error(&mut self, request_id: u64, detail: &str) {
        if self.active_preview_id != Some(request_id) {
            return;
        }
        self.stop_preview();
        self.last_error = Some((
            "Audio-Vorschau konnte nicht abgespielt werden".to_owned(),
            detail.to_owned(),
        ));
    }

    fn toggle_preview(&mut self, key: PreviewKey) {
        if self.preview_ui.is_active_for(key) {
            self.stop_preview();
            return;
        }
        let Some(review) = &self.review_state else {
            return;
        };
        let (target, label) = match review.build_preview_target(key) {
            Ok(pair) => pair,
            Err(detail) => {
                self.last_error = Some(("Audio-Vorschau nicht möglich".to_owned(), detail));
                return;
            }
        };
        let plan = review.plan.clone();
        let options = PreviewOptions::from_encoding(&review.plan.encoding);
        self.stop_preview();
        let request_id = self.next_preview_id;
        self.next_preview_id = self.next_preview_id.saturating_add(1);
        self.active_preview_id = Some(request_id);
        self.preview_ui = PreviewUiState::Rendering { key, label };
        self.worker
            .emit(WorkerInput::RenderPreview(Box::new(PreviewJob {
                request_id,
                key,
                plan,
                target,
                options,
            })));
    }

    fn stop_preview(&mut self) {
        self.active_preview_id = None;
        self.preview_ui = PreviewUiState::Idle;
        self.worker.emit(WorkerInput::CancelPreview);
        self.preview_player.stop();
        self.review_widgets.attach_media_stream(None);
    }

    fn handle_worker_output(&mut self, output: WorkerOutput, sender: &ComponentSender<App>) {
        if self.handle_credential_output(&output, sender) {
            return;
        }
        match output {
            WorkerOutput::PreviewReady {
                request_id,
                key,
                clip,
            } => {
                self.finish_preview_ready(request_id, key, *clip, sender);
                return;
            }
            WorkerOutput::PreviewFailed {
                request_id, detail, ..
            } => {
                if self.active_preview_id == Some(request_id) {
                    self.stop_preview();
                    self.last_error = Some(("Audio-Vorschau fehlgeschlagen".to_owned(), detail));
                }
                return;
            }
            _ => {}
        }
        if worker_output_job_id(&output) != self.active_job_id || self.active_job_id.is_none() {
            return;
        }
        self.dispatch_job_output(output, sender);
    }

    fn finish_preview_ready(
        &mut self,
        request_id: u64,
        key: PreviewKey,
        clip: merge_tracks_core::PreviewClip,
        sender: &ComponentSender<App>,
    ) {
        if self.active_preview_id != Some(request_id) {
            return;
        }
        let duration_sec = clip.total_duration_sec();
        let label = match &self.preview_ui {
            PreviewUiState::Rendering { label, .. } => label.clone(),
            _ => String::new(),
        };
        let media = self.preview_player.play(request_id, clip, sender);
        self.review_widgets.attach_media_stream(Some(&media));
        self.preview_ui = PreviewUiState::Playing {
            key,
            label,
            duration_sec,
        };
    }

    fn dispatch_job_output(&mut self, output: WorkerOutput, sender: &ComponentSender<App>) {
        match output {
            WorkerOutput::PipelineEvent { event, .. } => self.progress.apply_event(&event),
            WorkerOutput::AnalysisCompleted { outcome, .. } => self.finish_analysis(*outcome),
            WorkerOutput::ExportCompleted { result, .. } => self.finish_export(result, sender),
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

    fn handle_credential_output(
        &mut self,
        output: &WorkerOutput,
        sender: &ComponentSender<App>,
    ) -> bool {
        self.handle_keyring_output(output) || self.handle_google_oauth_output(output, sender)
    }

    fn handle_google_oauth_msg(&mut self, msg: GoogleOAuthMsg, sender: ComponentSender<Self>) {
        match msg {
            GoogleOAuthMsg::RefreshStatus => self.worker.emit(WorkerInput::CheckGoogleOAuth),
            GoogleOAuthMsg::UnlockAndLoadStatus => {
                self.worker.emit(WorkerInput::UnlockAndLoadGoogleOAuth);
            }
            GoogleOAuthMsg::StartPrimaryLogin => self.handle_oauth_primary_login(sender),
            GoogleOAuthMsg::CredentialsFileSelected(path) => {
                self.start_google_oauth_login(GoogleOAuthLoginSource::CredentialsFile(path));
            }
            GoogleOAuthMsg::CancelLogin => self.worker.emit(WorkerInput::CancelGoogleOAuthLogin),
            other => self.handle_oauth_url_or_logout_msg(other, sender),
        }
    }

    fn handle_oauth_url_or_logout_msg(
        &mut self,
        msg: GoogleOAuthMsg,
        sender: ComponentSender<Self>,
    ) {
        match msg {
            GoogleOAuthMsg::SelectScope(scope) => self.google_oauth.select_scope(scope),
            GoogleOAuthMsg::OpenPendingUrlInBrowser => self.open_pending_oauth_url(sender),
            GoogleOAuthMsg::CopyPendingUrl => self.copy_pending_oauth_url(),
            GoogleOAuthMsg::BrowserLaunchFailed { request_id, detail } => {
                let _ = self
                    .google_oauth
                    .set_browser_launch_error(request_id, detail);
            }
            GoogleOAuthMsg::RequestLogout => self.request_google_oauth_logout(sender),
            GoogleOAuthMsg::ConfirmLogout => self.start_google_oauth_logout(),
            _ => {}
        }
    }

    fn handle_oauth_primary_login(&mut self, sender: ComponentSender<Self>) {
        if self.google_oauth.can_relogin_without_file() {
            self.start_google_oauth_login(GoogleOAuthLoginSource::StoredOrEnv);
        } else {
            self.handle_dialog(DialogMsg::GoogleOAuthCredentials, sender);
        }
    }

    fn start_google_oauth_login(&mut self, source: GoogleOAuthLoginSource) {
        if !self.google_oauth.can_start_login(self.is_busy()) {
            return;
        }
        let request_id = self.google_oauth.begin_login();
        let scope = self.google_oauth.selected_scope;
        self.last_error = None;
        self.worker
            .emit(WorkerInput::StartGoogleOAuthLogin(Box::new(
                GoogleOAuthLoginJob {
                    request_id,
                    source,
                    scope,
                },
            )));
    }

    fn open_pending_oauth_url(&mut self, sender: ComponentSender<Self>) {
        let Some(request_id) = self.google_oauth.active_login_request_id() else {
            return;
        };
        let Some(url) = self.google_oauth.active_auth_url().map(str::to_owned) else {
            return;
        };
        dialogs::open_external_uri(&self.window, &url, request_id, sender);
    }

    fn copy_pending_oauth_url(&self) {
        if let Some(url) = self.google_oauth.active_auth_url() {
            self.window.clipboard().set_text(url);
            self.show_toast("Login-URL in die Zwischenablage kopiert.");
        }
    }

    fn request_google_oauth_logout(&self, sender: ComponentSender<Self>) {
        if !self.google_oauth.can_logout(self.is_busy()) {
            return;
        }
        let masked_id = self
            .google_oauth
            .summary
            .as_ref()
            .map(|summary| summary.masked_client_id.as_str());
        dialogs::confirm_google_oauth_logout_dialog(&self.window, masked_id, sender);
    }

    fn start_google_oauth_logout(&mut self) {
        if !self.google_oauth.can_logout(self.is_busy()) {
            return;
        }
        self.google_oauth.begin_logout();
        self.last_error = None;
        self.worker.emit(WorkerInput::LogoutGoogleOAuth);
    }

    fn handle_google_oauth_output(
        &mut self,
        output: &WorkerOutput,
        sender: &ComponentSender<App>,
    ) -> bool {
        match output {
            WorkerOutput::GoogleOAuthChecked {
                availability,
                summary,
                corrupt_note,
            } => self.finish_oauth_checked(
                availability.clone(),
                summary.clone(),
                corrupt_note.clone(),
            ),
            WorkerOutput::GoogleOAuthUnlockDismissed => {
                self.show_toast("Keyring-Entsperren abgebrochen.");
            }
            WorkerOutput::GoogleOAuthAuthUrl { request_id, url } => {
                self.finish_oauth_auth_url(*request_id, url, sender);
            }
            WorkerOutput::GoogleOAuthLoggedIn {
                request_id,
                summary,
            } => self.finish_oauth_logged_in(*request_id, summary.clone()),
            other => return self.handle_google_oauth_terminal_output(other),
        }
        true
    }

    fn handle_google_oauth_terminal_output(&mut self, output: &WorkerOutput) -> bool {
        match output {
            WorkerOutput::GoogleOAuthLoginCancelled { request_id } => {
                if self.google_oauth.finish_login_cancelled(*request_id) {
                    self.show_toast("Google-OAuth2-Anmeldung abgebrochen.");
                }
            }
            WorkerOutput::GoogleOAuthLoggedOut {
                removed,
                remote_revoked,
                remote_warning,
            } => self.finish_oauth_logged_out(*removed, *remote_revoked, remote_warning.as_deref()),
            WorkerOutput::GoogleOAuthFailed {
                request_id,
                title,
                detail,
                availability,
            } => self.finish_oauth_failed(*request_id, title, detail, availability.clone()),
            _ => return false,
        }
        true
    }

    fn finish_oauth_checked(
        &mut self,
        availability: KeyringAvailability,
        summary: Option<merge_tracks_core::GoogleOAuthTokenSummary>,
        corrupt_note: Option<String>,
    ) {
        let was_locked = matches!(
            self.google_oauth.availability,
            Some(KeyringAvailability::Locked)
        );
        let now_unlocked = matches!(
            availability,
            KeyringAvailability::Stored | KeyringAvailability::Empty
        );
        self.google_oauth
            .apply_checked(availability, summary, corrupt_note);
        if was_locked && now_unlocked {
            self.worker.emit(WorkerInput::CheckKeyring);
        }
    }

    fn finish_oauth_auth_url(
        &mut self,
        request_id: u64,
        url: &OAuthLoginUrl,
        sender: &ComponentSender<App>,
    ) {
        if self.google_oauth.set_auth_url(request_id, url.clone()) {
            dialogs::open_external_uri(&self.window, url.as_str(), request_id, sender.clone());
        }
    }

    fn finish_oauth_logged_in(
        &mut self,
        request_id: u64,
        summary: merge_tracks_core::GoogleOAuthTokenSummary,
    ) {
        if self.google_oauth.finish_login_success(request_id, summary) {
            self.worker.emit(WorkerInput::CheckKeyring);
            self.show_toast("Google-OAuth2-Anmeldung sicher im System-Keyring gespeichert.");
        }
    }

    fn finish_oauth_logged_out(
        &mut self,
        removed: bool,
        remote_revoked: bool,
        remote_warning: Option<&str>,
    ) {
        self.google_oauth.finish_logout_success();
        if let Some(warning) = remote_warning {
            self.last_error = Some((
                "Abmeldung nur lokal abgeschlossen".to_owned(),
                format!(
                    "Der Remote-Widerruf bei Google schlug fehl ({warning}). \
                     Der lokale Eintrag wurde dennoch aus dem System-Keyring entfernt."
                ),
            ));
            self.show_toast("Aus dem System-Keyring entfernt.");
            return;
        }
        let message = match (removed, remote_revoked) {
            (true, true) => {
                "Google-OAuth2-Anmeldung widerrufen und aus dem System-Keyring entfernt."
            }
            (true, false) => "Google-OAuth2-Anmeldung aus dem System-Keyring entfernt.",
            (false, _) => "Im System-Keyring war keine Google-OAuth2-Anmeldung gespeichert.",
        };
        self.show_toast(message);
    }

    fn finish_oauth_failed(
        &mut self,
        request_id: Option<u64>,
        title: &str,
        detail: &str,
        availability: Option<KeyringAvailability>,
    ) {
        let applied = if request_id.is_some() {
            self.google_oauth
                .finish_login_failed(request_id, availability)
        } else {
            self.google_oauth.finish_logout_failed(availability);
            true
        };
        if applied {
            self.last_error = Some((title.to_owned(), detail.to_owned()));
        }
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
        match self
            .settings
            .select_audio_dir(dir, &UserConfigSource::SystemDefault)
        {
            Ok(()) => self.pause_save_error = None,
            Err(err) => {
                self.last_error = Some(("Ordner-Konfiguration fehlerhaft".to_owned(), err));
            }
        }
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
        if let Some(plan_path) = outcome.plan_path {
            self.load_plan_from_path(&plan_path);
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
        self.persist_prompt();
    }

    fn persist_prompt(&mut self) {
        let result = self
            .settings
            .persist_prompt_template(&UserConfigSource::SystemDefault);
        self.report_save_error(result);
    }

    fn set_model(&mut self, model: String) {
        self.settings.llm_model = model;
        let result = self
            .settings
            .persist_llm_model(&UserConfigSource::SystemDefault);
        self.report_save_error(result);
    }

    /// Speichert geänderte Eingabefelder für den nächsten Start.
    fn remember_inputs(&mut self) {
        let result = self.memory.remember(&self.settings);
        self.report_save_error(result);
    }

    fn report_save_error(&mut self, result: Result<(), String>) {
        if let Err(detail) = result {
            self.last_error = Some(("Einstellung nicht gespeichert".to_owned(), detail));
        }
    }

    fn set_pause_field(&mut self, field: PauseField, value: f64) {
        self.settings.set_pause_default(field, value);
        self.pause_save_error = self
            .settings
            .persist_pause_defaults(&UserConfigSource::SystemDefault)
            .err();
    }

    fn reset_pause_fields(&mut self) {
        self.pause_save_error = self
            .settings
            .reset_pause_defaults(&UserConfigSource::SystemDefault)
            .err();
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
        let Some(review) = &self.review_state else {
            return;
        };
        if !review.can_export() {
            self.last_error = Some((
                "Export nicht möglich".to_owned(),
                review.validation_errors.join("\n"),
            ));
            return;
        }
        if let Some(info) = review.export_dialog_info() {
            dialogs::confirm_export_dialog(&self.window, &info, sender);
        }
    }

    fn start_export(&mut self) {
        let Some(review) = &self.review_state else {
            return;
        };
        let plan = match review.sanitized_plan_for_io() {
            Ok(plan) => plan,
            Err(detail) => {
                self.last_error = Some(("Export nicht möglich".to_owned(), detail));
                return;
            }
        };
        let Some(output_path) = review.resolved_output_path.clone() else {
            self.last_error = Some((
                "Export nicht möglich".to_owned(),
                "Es konnte kein gültiger Ausgabepfad ermittelt werden.".to_owned(),
            ));
            return;
        };
        let overwrite = review.overwrite;
        let config = review.config.clone();
        self.stop_preview();
        let export_options = merge_tracks_core::ExportOptions::default().with_overwrite(overwrite);
        let request = RunExportRequest {
            plan,
            output_path,
            config,
            export_options,
            split_validation_mode: SplitValidationMode::AllowLowConfidence,
        };
        let job_id = self.allocate_job_id(OperationKind::Export);
        self.active_export_started_at = Some(Instant::now());
        notifications::withdraw_export_notification(&relm4::main_application());
        let job = ExportJob { job_id, request };
        self.worker.emit(WorkerInput::StartExport(Box::new(job)));
    }

    fn save_current_plan(&mut self, path: &std::path::Path) {
        let Some(review) = &self.review_state else {
            return;
        };
        let plan = match review.sanitized_plan_for_io() {
            Ok(plan) => plan,
            Err(detail) => {
                self.last_error = Some(("Plan konnte nicht gespeichert werden".to_owned(), detail));
                return;
            }
        };
        match save_merge_plan(&plan, path) {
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

    fn load_plan_from_path(&mut self, path: &std::path::Path) {
        match load_merge_plan(path) {
            Ok(plan) => {
                self.stop_preview();
                let review = ReviewState::from_loaded_plan(
                    plan,
                    path,
                    &UserConfigSource::SystemDefault,
                    self.settings.overwrite,
                );
                self.last_exported_path = None;
                self.active_export_started_at = None;
                notifications::withdraw_export_notification(&relm4::main_application());
                self.last_error = None;
                self.review_state = Some(review);
                self.view_stack.set_visible_child_name("review");
                self.show_toast(&format!("MergePlan geladen: {}", path.display()));
            }
            Err(err) => {
                self.last_error = Some((
                    "MergePlan konnte nicht geladen werden".to_owned(),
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
        self.stop_preview();
        let summary = build_plan_summary(&outcome);
        let fallback_dir = self
            .settings
            .audio_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        let review = ReviewState::from_analysis(outcome, fallback_dir, self.settings.overwrite);
        self.progress
            .mark_completed("Analyse abgeschlossen", summary.headline.clone());
        self.last_summary = Some(summary);
        self.last_exported_path = None;
        self.active_export_started_at = None;
        notifications::withdraw_export_notification(&relm4::main_application());
        self.review_state = Some(review);
        self.view_stack.set_visible_child_name("review");
        self.worker.emit(WorkerInput::CheckGoogleOAuth);
        self.show_toast("MergePlan erstellt – im Review-Editor prüfen & exportieren.");
    }

    fn finish_export(
        &mut self,
        result: merge_tracks_core::ExportResult,
        sender: &ComponentSender<App>,
    ) {
        self.active_job_id = None;
        let elapsed = self
            .active_export_started_at
            .take()
            .map_or(Duration::ZERO, |started| started.elapsed());
        let target = result.output_path.display().to_string();
        self.progress
            .mark_completed("Export abgeschlossen", target.clone());
        self.last_exported_path = Some(result.output_path.clone());
        self.show_toast(&format!("Audio exportiert: {target}"));
        if notifications::should_send_export_notification(self.window.is_active(), elapsed) {
            let content = notifications::build_export_notification_content(
                &result.output_path,
                result.expected_duration_sec,
                elapsed,
            );
            notifications::send_export_completed_notification(&relm4::main_application(), &content);
        }
        dialogs::show_export_completed_dialog(
            &self.window,
            &result.output_path,
            result.expected_duration_sec,
            sender.clone(),
        );
    }

    fn finish_cancelled(&mut self) {
        self.active_job_id = None;
        self.active_export_started_at = None;
        self.progress.mark_cancelled();
        self.show_toast("Vorgang abgebrochen.");
    }

    fn finish_failed(&mut self, title: String, detail: String) {
        self.active_job_id = None;
        self.active_export_started_at = None;
        self.progress.mark_failed(&title);
        self.last_error = Some((title, detail));
        self.worker.emit(WorkerInput::CheckGoogleOAuth);
    }

    fn suggested_output_filename(&self) -> String {
        self.review_state
            .as_ref()
            .and_then(|review| review.resolved_output_path.as_deref())
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("kapitel.mp3")
            .to_owned()
    }

    fn sync_all_sections(&self, sender: &ComponentSender<App>) {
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
        self.sections
            .google_oauth
            .sync(&self.google_oauth, busy, &self.syncing);
        self.sections.config.sync(
            &ConfigViewState {
                settings: &self.settings,
                prompt_error: self.prompt_error.as_deref(),
                pause_save_error: self.pause_save_error.as_deref(),
                busy,
            },
            &self.syncing,
        );
        self.sections.execution.sync(
            &self.progress,
            self.last_error.as_ref(),
            self.last_summary.as_ref(),
        );
        self.review_widgets.sync(
            &ReviewViewContext {
                state: self.review_state.as_ref(),
                preview_ui: &self.preview_ui,
                last_exported_path: self.last_exported_path.as_deref(),
                busy,
            },
            &self.syncing,
            sender,
        );
        self.sync_banner_and_badge();
    }

    fn sync_banner_and_badge(&self) {
        let show_banner = self.progress.active.is_some();
        self.banner_bar.set_visible(show_banner);
        if show_banner {
            self.banner_label.set_label(&format!(
                "{} – {}",
                self.progress.phase_label, self.progress.detail
            ));
            if let Some(fraction) = self.progress.fraction {
                let clamped = fraction.clamp(0.0, 1.0);
                self.banner_progress.set_fraction(clamped);
                self.banner_progress
                    .set_text(Some(&format!("{:.0} %", clamped * 100.0)));
            } else {
                self.banner_progress.set_text(Some("Arbeite…"));
            }
        }
        let attention = self
            .review_state
            .as_ref()
            .map_or(0, ReviewState::attention_count);
        self.review_page.set_badge_number(attention as u32);
        self.review_page.set_needs_attention(attention > 0);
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
        let banner_bar = self.banner_progress.clone();
        glib::timeout_add_local(Duration::from_millis(120), move || {
            if !pulsing.get() {
                timer_active.set(false);
                return glib::ControlFlow::Break;
            }
            bar.pulse();
            banner_bar.pulse();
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

/// Protokolliert jeden neu in der Fehlerkarte angezeigten Fehler (Journal und Logfile).
fn log_new_error(before: Option<&(String, String)>, after: Option<&(String, String)>) {
    if let Some((title, detail)) = after.filter(|_| before != after) {
        error!("{title}: {}", redact_log_text(detail));
    }
}

fn build_toast(text: &str) -> adw::Toast {
    adw::Toast::builder().title(text).use_markup(false).build()
}

#[derive(Default)]
struct ReviewEditOutcome {
    stop_key: Option<PreviewKey>,
    toast: Option<String>,
    error: Option<(String, String)>,
}

fn apply_split_or_meta_edit(
    review: &mut ReviewState,
    msg: ReviewMsg,
    out: &mut ReviewEditOutcome,
    settings: &mut GuiSettings,
) {
    match msg {
        ReviewMsg::ToggleSplit(id, enabled) => {
            review.set_split_enabled(id, enabled);
            out.stop_key = Some(PreviewKey::InternalSplit(id));
        }
        ReviewMsg::SetSplitPauseDuration(id, dur) => {
            review.set_split_pause_duration(id, dur);
            out.stop_key = Some(PreviewKey::InternalSplit(id));
        }
        ReviewMsg::SetSplitTimestamp(id, ts) => {
            review.set_split_timestamp(id, ts);
            out.stop_key = Some(PreviewKey::InternalSplit(id));
        }
        ReviewMsg::NudgeSplitTimestamp(id, delta) => {
            review.nudge_split_timestamp(id, delta);
            out.stop_key = Some(PreviewKey::InternalSplit(id));
        }
        ReviewMsg::SnapSplitToSilence(id) => apply_snap_split(review, id, out),
        other => apply_misc_review_edit(review, other, out, settings),
    }
}

fn apply_snap_split(review: &mut ReviewState, id: u64, out: &mut ReviewEditOutcome) {
    match review.snap_split_to_silence(id) {
        Ok(ts) => {
            out.toast = Some(format!("Auf Stille-Tal bei {ts:.2} s eingerastet."));
            out.stop_key = Some(PreviewKey::InternalSplit(id));
        }
        Err(msg) => out.toast = Some(msg),
    }
}

fn apply_misc_review_edit(
    review: &mut ReviewState,
    msg: ReviewMsg,
    out: &mut ReviewEditOutcome,
    settings: &mut GuiSettings,
) {
    match msg {
        ReviewMsg::SetSplitReason(id, reason) => review.set_split_reason(id, reason),
        ReviewMsg::AddSplit(draft) => apply_add_split(review, &draft, out),
        ReviewMsg::DeleteSplit(id) => {
            review.delete_internal_split(id);
            out.stop_key = Some(PreviewKey::InternalSplit(id));
        }
        other => apply_metadata_or_cover_edit(review, other, settings),
    }
}

fn apply_metadata_or_cover_edit(
    review: &mut ReviewState,
    msg: ReviewMsg,
    settings: &mut GuiSettings,
) {
    match msg {
        ReviewMsg::SetMetadata(field, value) => review.set_metadata_field(field, value),
        ReviewMsg::SetOutputFilename(name) => review.set_output_filename(name),
        ReviewMsg::CoverSelected(path) => review.set_cover_path(Some(path)),
        ReviewMsg::ClearCover => review.set_cover_path(None),
        ReviewMsg::SetOverwrite(flag) => {
            review.set_overwrite(flag);
            settings.overwrite = flag;
        }
        _ => {}
    }
}

fn apply_add_split(review: &mut ReviewState, draft: &NewSplitDraft, out: &mut ReviewEditOutcome) {
    match review.add_internal_split(draft) {
        Ok(_) => out.toast = Some("Neuer interner Schnittpunkt hinzugefügt.".to_owned()),
        Err(detail) => out.error = Some(("Schnittpunkt ungültig".to_owned(), detail)),
    }
}

fn configure_view_stack(
    widgets: &AppWidgets,
    sections: &GuiSections,
    review_widgets: &ReviewSectionWidgets,
) -> adw::ViewStackPage {
    let content_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(20)
        .margin_top(20)
        .margin_bottom(20)
        .margin_start(20)
        .margin_end(20)
        .build();
    sections.append_to(&content_box);
    let setup_scroll = build_clamped_scroll(&content_box, 860, 640);
    let setup_page = widgets.view_stack.add_titled_with_icon(
        &setup_scroll,
        Some("setup"),
        "Vorbereitung",
        "document-properties-symbolic",
    );
    setup_page.set_use_underline(false);

    let review_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .margin_top(20)
        .margin_bottom(20)
        .margin_start(20)
        .margin_end(20)
        .build();
    review_box.append(&review_widgets.root);
    let review_scroll = build_clamped_scroll(&review_box, 960, 680);
    let review_page = widgets.view_stack.add_titled_with_icon(
        &review_scroll,
        Some("review"),
        "Review & Export",
        "document-edit-symbolic",
    );
    review_page.set_use_underline(false);
    widgets.view_switcher.set_stack(Some(&widgets.view_stack));
    widgets.view_stack.set_visible_child_name("setup");
    review_page
}

fn build_clamped_scroll(
    content: &gtk::Box,
    maximum_size: i32,
    tightening_threshold: i32,
) -> gtk::ScrolledWindow {
    let clamp = adw::Clamp::builder()
        .maximum_size(maximum_size)
        .tightening_threshold(tightening_threshold)
        .child(content)
        .build();
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .build()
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
        | WorkerOutput::KeyringFailed { .. }
        | WorkerOutput::GoogleOAuthChecked { .. }
        | WorkerOutput::GoogleOAuthUnlockDismissed
        | WorkerOutput::GoogleOAuthAuthUrl { .. }
        | WorkerOutput::GoogleOAuthLoggedIn { .. }
        | WorkerOutput::GoogleOAuthLoginCancelled { .. }
        | WorkerOutput::GoogleOAuthLoggedOut { .. }
        | WorkerOutput::GoogleOAuthFailed { .. }
        | WorkerOutput::PreviewReady { .. }
        | WorkerOutput::PreviewFailed { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn new_errors_are_logged_once_and_redacted() {
        let log = tempfile::NamedTempFile::new().expect("tempfile");
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Arc::new(log.reopen().expect("reopen")))
            .finish();
        let shown = (
            "Export fehlgeschlagen".to_owned(),
            format!("GET /v1?key=AIza{}", "x".repeat(35)),
        );

        tracing::subscriber::with_default(subscriber, || {
            log_new_error(None, Some(&shown));
            log_new_error(Some(&shown), Some(&shown));
            log_new_error(Some(&shown), None);
        });

        let text = std::fs::read_to_string(log.path()).expect("read");
        assert_eq!(text.matches("Export fehlgeschlagen").count(), 1, "{text}");
        assert!(text.contains("?key=[REDACTED]"), "{text}");
    }
}

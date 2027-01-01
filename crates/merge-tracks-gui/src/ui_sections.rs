//! Modulare Libadwaita-UI-Sektionen für das `merge-tracks`-Hauptfenster.
//!
//! Hält die Widget-Erstellung in kleinen Builder-Funktionen außerhalb des
//! `view!`-Makros, damit die kognitive und zyklomatische Komplexität niedrig bleibt.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use merge_tracks_core::KeyringAvailability;
use relm4::ComponentSender;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, glib};

use crate::app::{
    ActionMsg, App, AppMsg, ConfigMsg, DialogMsg, InputMsg, JobAction, NoticeMsg, SourceMsg,
};
use crate::google_oauth_ui::GoogleOAuthSectionWidgets;
use crate::state::{
    ApiKeyStatus, DiscoveryPreview, GuiSettings, PauseField, PlanSummaryView, ProgressState,
    format_api_key_status_subtitle,
};

const PAUSE_SUBTITLE: &str =
    "Gesamtpausen inkl. vorhandener Stille: Titel, Abschnitte, Tracks, Bonus, Min/Max";

/// Globales, Libadwaita-Theme-kompatibles CSS für Drop-Zone und Fehlerkarte.
pub const APP_CSS: &str = r#"
.drop-zone {
    border: 2px dashed alpha(@window_fg_color, 0.25);
    border-radius: 12px;
    padding: 20px;
    background-color: alpha(@card_bg_color, 0.6);
}
.drop-active .drop-zone {
    border-color: @accent_color;
    background-color: alpha(@accent_color, 0.12);
}
.error-card {
    border: 1px solid alpha(@error_color, 0.45);
    border-radius: 10px;
    padding: 12px;
    background-color: alpha(@error_color, 0.08);
}
.result-card {
    border: 1px solid alpha(@window_fg_color, 0.14);
    border-radius: 10px;
    padding: 12px;
    background-color: @card_bg_color;
}
.warning-badge {
    color: @warning_color;
}
.confidence-badge {
    border-radius: 999px;
    padding: 2px 8px;
    font-weight: 700;
    font-size: 0.85em;
}
.confidence-high {
    color: @success_color;
    background-color: alpha(@success_color, 0.14);
}
.confidence-medium {
    color: @warning_color;
    background-color: alpha(@warning_color, 0.16);
}
.confidence-low {
    color: @error_color;
    background-color: alpha(@error_color, 0.18);
}
.split-row-low {
    border-left: 3px solid @error_color;
}
.validation-card {
    border: 1px solid alpha(@error_color, 0.45);
    border-radius: 10px;
    padding: 12px;
    background-color: alpha(@error_color, 0.08);
}
.preview-bar {
    border: 1px solid alpha(@accent_color, 0.35);
    border-radius: 10px;
    padding: 10px 12px;
    background-color: alpha(@accent_color, 0.08);
}
.oauth-login-box {
    border: 1px solid alpha(@accent_color, 0.35);
    border-radius: 10px;
    padding: 12px;
    background-color: alpha(@accent_color, 0.08);
}
.cover-frame {
    border: 1px solid alpha(@window_fg_color, 0.16);
    border-radius: 8px;
    background-color: alpha(@card_bg_color, 0.7);
}
.version-footer {
    border-top: 1px solid alpha(@window_fg_color, 0.08);
    padding: 2px 10px;
}
.version-footer-button {
    min-height: 24px;
    padding: 2px 8px;
}
"#;

/// Gebündelte Widget-Handles für alle Hauptsektionen des Tabs „Vorbereitung“.
#[derive(Debug)]
pub struct GuiSections {
    /// Eingaben (Drag & Drop, Ordner, Transcript, Cover, Zielpfad).
    pub inputs: InputSectionWidgets,
    /// Gemini-API-Key-Status, Sitzungsfeld und Modellname.
    pub llm: LlmSectionWidgets,
    /// Optionale Google-Docs-OAuth2-Verwaltung (Status, Login & Logout).
    pub google_oauth: GoogleOAuthSectionWidgets,
    /// Prompt-Template und Pausen-Defaults.
    pub config: ConfigSectionWidgets,
    /// Fortschrittsanzeige, Abbruch, Fehlerkarte und Plan-Vorschau.
    pub execution: ExecutionSectionWidgets,
}

impl GuiSections {
    /// Erzeugt alle Sektionen und verbindet ihre Signale mit `sender`.
    pub fn build(sender: &ComponentSender<App>, syncing: &Rc<Cell<bool>>) -> Self {
        Self {
            inputs: build_input_section(sender, syncing),
            llm: build_llm_section(sender, syncing),
            google_oauth: GoogleOAuthSectionWidgets::build(sender, syncing),
            config: build_config_section(sender, syncing),
            execution: build_execution_section(sender),
        }
    }

    /// Hängt Drop-Zone und alle Sektionsgruppen in definierter Reihenfolge an `container` an.
    pub fn append_to(&self, container: &gtk::Box) {
        container.append(&self.inputs.drop_zone);
        container.append(&self.inputs.group);
        container.append(&self.llm.group);
        container.append(&self.google_oauth.group);
        container.append(&self.config.group);
        container.append(&self.execution.group);
    }
}

/// Widget-Handles der Eingabe-Sektion.
#[derive(Debug)]
pub struct InputSectionWidgets {
    /// Drop-Zone-Karte oberhalb der Eingabe-Zeilen.
    pub drop_zone: gtk::Box,
    /// Übergeordnete `PreferencesGroup`.
    pub group: adw::PreferencesGroup,
    audio_dir_row: adw::ActionRow,
    discovery_row: adw::ActionRow,
    discovery_icon: gtk::Image,
    transcript_entry: adw::EntryRow,
    cover_row: adw::ActionRow,
    cover_clear_btn: gtk::Button,
    output_row: adw::ActionRow,
    output_clear_btn: gtk::Button,
    overwrite_row: adw::SwitchRow,
}

impl InputSectionWidgets {
    /// Synchronisiert Eingabe-Anzeigen mit den aktuellen [`GuiSettings`] und der Ordner-Vorschau.
    pub fn sync(
        &self,
        settings: &GuiSettings,
        preview: Option<&DiscoveryPreview>,
        busy: bool,
        syncing: &Rc<Cell<bool>>,
    ) {
        let dir_text = path_or_fallback(settings.audio_dir.as_deref(), "Kein Ordner gewählt");
        self.audio_dir_row.set_subtitle(&dir_text);
        self.sync_discovery(preview);
        self.sync_optional_path_row(
            &self.cover_row,
            &self.cover_clear_btn,
            settings.explicit_cover.as_deref(),
            "Automatisch erkennen (cover.png/.jpg/.jpeg)",
        );
        self.sync_optional_path_row(
            &self.output_row,
            &self.output_clear_btn,
            settings.output_override.as_deref(),
            "Automatisch im Audio-Ordner",
        );
        with_sync_guard(syncing, || {
            if self.transcript_entry.text().as_str() != settings.transcript_source {
                self.transcript_entry.set_text(&settings.transcript_source);
            }
            if self.overwrite_row.is_active() != settings.overwrite {
                self.overwrite_row.set_active(settings.overwrite);
            }
        });
        self.drop_zone.set_sensitive(!busy);
        self.group.set_sensitive(!busy);
    }

    fn sync_discovery(&self, preview: Option<&DiscoveryPreview>) {
        let Some(info) = preview else {
            self.discovery_row.set_visible(false);
            return;
        };
        self.discovery_row.set_visible(true);
        self.discovery_row.set_title(&info.summary);
        self.discovery_row.set_subtitle(&info.detail);
        let icon = if info.ok && !info.has_warnings {
            "emblem-ok-symbolic"
        } else {
            "dialog-warning-symbolic"
        };
        self.discovery_icon.set_icon_name(Some(icon));
    }

    fn sync_optional_path_row(
        &self,
        row: &adw::ActionRow,
        clear_btn: &gtk::Button,
        path: Option<&Path>,
        fallback: &str,
    ) {
        row.set_subtitle(&path_or_fallback(path, fallback));
        clear_btn.set_visible(path.is_some());
    }
}

/// Anzeigestatus für die Sektion „Prompt & Pausen-Defaults“.
#[derive(Debug)]
pub struct ConfigViewState<'a> {
    /// Formularzustand mit Prompt-Template und Pausenwerten.
    pub settings: &'a GuiSettings,
    /// Fehler der Live-Validierung des Prompt-Templates.
    pub prompt_error: Option<&'a str>,
    /// Grund, warum die Pausen-Defaults nicht gespeichert werden konnten.
    pub pause_save_error: Option<&'a str>,
    /// `true`, während Analyse oder Export laufen.
    pub busy: bool,
}

/// Anzeigestatus für die Gemini-API-Sektion.
#[derive(Debug)]
pub struct LlmViewState<'a> {
    /// Aufgelöster Status des API-Keys.
    pub key_status: ApiKeyStatus,
    /// Passiver Zustand des System-Keyrings (`None` während der initialen Prüfung).
    pub keyring: Option<&'a KeyringAvailability>,
    /// Aktueller Inhalt des RAM-Passwortfelds.
    pub session_api_key: &'a str,
    /// Konfigurierter Modellname.
    pub model: &'a str,
    /// Ob gerade Analyse oder Export läuft.
    pub busy: bool,
    /// Ob gerade eine Keyring-Schreib- oder Löschoperation läuft.
    pub keyring_busy: bool,
}

/// Widget-Handles der Gemini-API-Sektion.
#[derive(Debug)]
pub struct LlmSectionWidgets {
    /// Übergeordnete `PreferencesGroup`.
    pub group: adw::PreferencesGroup,
    status_row: adw::ActionRow,
    status_icon: gtk::Image,
    delete_keyring_btn: gtk::Button,
    session_key_entry: adw::PasswordEntryRow,
    save_keyring_btn: gtk::Button,
    model_entry: adw::EntryRow,
}

impl LlmSectionWidgets {
    /// Synchronisiert API-Key-Status, Keyring-Buttons, Passwortfeld und Modellname.
    pub fn sync(&self, view: &LlmViewState<'_>, syncing: &Rc<Cell<bool>>) {
        let subtitle = format_api_key_status_subtitle(view.key_status, view.keyring);
        self.status_row.set_subtitle(&subtitle);
        self.status_icon
            .set_icon_name(Some(status_icon_name(view.key_status)));
        self.sync_keyring_buttons(view);
        with_sync_guard(syncing, || {
            if self.session_key_entry.text().as_str() != view.session_api_key {
                self.session_key_entry.set_text(view.session_api_key);
            }
            if self.model_entry.text().as_str() != view.model {
                self.model_entry.set_text(view.model);
            }
        });
        self.group.set_sensitive(!view.busy);
    }

    fn sync_keyring_buttons(&self, view: &LlmViewState<'_>) {
        let keyring_stored = matches!(view.keyring, Some(KeyringAvailability::Stored));
        self.delete_keyring_btn.set_visible(keyring_stored);
        self.delete_keyring_btn
            .set_sensitive(!view.busy && !view.keyring_busy);

        let keyring_unavailable = matches!(
            view.keyring,
            None | Some(KeyringAvailability::Unavailable(_))
        );
        let can_save = !view.busy
            && !view.keyring_busy
            && !view.session_api_key.trim().is_empty()
            && !keyring_unavailable;
        self.save_keyring_btn.set_sensitive(can_save);
        let save_tooltip = match view.keyring {
            Some(KeyringAvailability::Unavailable(reason)) => {
                format!("System-Keyring nicht verfügbar: {reason}")
            }
            None => "System-Keyring wird noch geprüft…".to_owned(),
            _ => "API-Key dauerhaft im System-Keyring speichern".to_owned(),
        };
        self.save_keyring_btn.set_tooltip_text(Some(&save_tooltip));
    }
}

fn status_icon_name(status: ApiKeyStatus) -> &'static str {
    match status {
        ApiKeyStatus::FromEnvironment
        | ApiKeyStatus::FromSessionInput
        | ApiKeyStatus::FromKeyring => "emblem-ok-symbolic",
        ApiKeyStatus::KeyringLocked => "changes-prevent-symbolic",
        ApiKeyStatus::CheckingKeyring => "dialog-information-symbolic",
        ApiKeyStatus::Missing => "dialog-warning-symbolic",
    }
}

/// Widget-Handles der Prompt- und Pausen-Konfigurationssektion.
#[derive(Debug)]
pub struct ConfigSectionWidgets {
    /// Übergeordnete `PreferencesGroup`.
    pub group: adw::PreferencesGroup,
    prompt_buffer: gtk::TextBuffer,
    prompt_status_label: gtk::Label,
    pause_expander: adw::ExpanderRow,
    pause_rows: [adw::SpinRow; 6],
}

impl ConfigSectionWidgets {
    /// Synchronisiert Prompt-Editor, Validierungsstatus und alle sechs Pausen-SpinRows.
    pub fn sync(&self, view: &ConfigViewState<'_>, syncing: &Rc<Cell<bool>>) {
        let settings = view.settings;
        with_sync_guard(syncing, || {
            let current = read_buffer_text(&self.prompt_buffer);
            if current != settings.prompt_template {
                self.prompt_buffer.set_text(&settings.prompt_template);
            }
            let values = pause_values(settings);
            for (row, value) in self.pause_rows.iter().zip(values) {
                if (row.value() - value).abs() > 1e-6 {
                    row.set_value(value);
                }
            }
        });
        let pause_subtitle = view.pause_save_error.map_or_else(
            || PAUSE_SUBTITLE.to_owned(),
            |err| format!("⚠ Nicht gespeichert: {err}"),
        );
        self.pause_expander.set_subtitle(&pause_subtitle);
        match view.prompt_error {
            Some(err) => {
                self.prompt_status_label.set_label(err);
                self.prompt_status_label.add_css_class("warning-badge");
            }
            None => {
                self.prompt_status_label.set_label(
                    "Platzhalter gültig ({{transcript_url}}, {{transcript_excerpt}}, {{track_list}}, {{silence_candidates}}, {{pause_policy}})",
                );
                self.prompt_status_label.remove_css_class("warning-badge");
            }
        }
        self.group.set_sensitive(!view.busy);
    }
}

/// Widget-Handles für Fortschrittsanzeige, Fehlerkarte und Ergebnis-Vorschau.
#[derive(Debug)]
pub struct ExecutionSectionWidgets {
    /// Übergeordnete `PreferencesGroup`.
    pub group: adw::PreferencesGroup,
    phase_label: gtk::Label,
    detail_label: gtk::Label,
    /// Fortschrittsbalken (für den Pulse-Timer im `App`-Modell exponiert).
    pub progress_bar: gtk::ProgressBar,
    cancel_button: gtk::Button,
    error_box: gtk::Box,
    error_title_label: gtk::Label,
    error_detail_label: gtk::Label,
    result_box: gtk::Box,
    result_headline_label: gtk::Label,
    result_stats_label: gtk::Label,
    result_warning_label: gtk::Label,
    result_buffer: gtk::TextBuffer,
}

impl ExecutionSectionWidgets {
    /// Synchronisiert Fortschritt, Fehleranzeige und optionale Ergebnis-Zusammenfassung.
    pub fn sync(
        &self,
        progress: &ProgressState,
        error: Option<&(String, String)>,
        summary: Option<&PlanSummaryView>,
    ) {
        self.sync_progress(progress);
        self.sync_error(error);
        self.sync_summary(summary, progress.active.is_some());
    }

    fn sync_progress(&self, progress: &ProgressState) {
        self.phase_label.set_label(&progress.phase_label);
        self.detail_label.set_label(&progress.detail);
        self.cancel_button.set_visible(progress.active.is_some());
        if let Some(fraction) = progress.fraction {
            let clamped = fraction.clamp(0.0, 1.0);
            self.progress_bar.set_fraction(clamped);
            self.progress_bar
                .set_text(Some(&format!("{:.0} %", clamped * 100.0)));
        } else {
            self.progress_bar.set_text(Some("Arbeite…"));
        }
    }

    fn sync_error(&self, error: Option<&(String, String)>) {
        let Some((title, detail)) = error else {
            self.error_box.set_visible(false);
            return;
        };
        self.error_box.set_visible(true);
        self.error_title_label.set_label(title);
        self.error_detail_label.set_label(detail);
    }

    fn sync_summary(&self, summary: Option<&PlanSummaryView>, busy: bool) {
        let Some(view) = summary else {
            self.result_box.set_visible(false);
            return;
        };
        self.result_box.set_visible(true);
        self.result_headline_label.set_label(&view.headline);
        self.result_stats_label.set_label(&view.stats_line);
        if view.low_confidence_count > 0 {
            self.result_warning_label.set_visible(true);
            self.result_warning_label.set_label(&format!(
                "Hinweis: {} unsichere(r) Schnittpunkt(e) (Confidence::Low) – Export fragt vorher nach.",
                view.low_confidence_count
            ));
        } else {
            self.result_warning_label.set_visible(false);
        }
        let current_text = read_buffer_text(&self.result_buffer);
        if current_text != view.details_text {
            self.result_buffer.set_text(&view.details_text);
        }
        self.result_box.set_sensitive(!busy);
    }
}

fn build_input_section(
    sender: &ComponentSender<App>,
    syncing: &Rc<Cell<bool>>,
) -> InputSectionWidgets {
    let group = build_preferences_group("Eingaben & Ziel");
    let drop_zone = build_drop_zone();

    let audio_dir_row = build_path_row(
        "Audio-Ordner",
        "Kein Ordner gewählt",
        "Ordner wählen…",
        sender.clone(),
        || AppMsg::Dialog(DialogMsg::Folder),
    );
    let discovery_icon = gtk::Image::from_icon_name("dialog-information-symbolic");
    let discovery_row = build_plain_action_row("Ordner-Vorschau", None);
    discovery_row.set_visible(false);
    discovery_row.add_prefix(&discovery_icon);
    let transcript_entry = build_transcript_row(sender, syncing);
    let (cover_row, cover_clear_btn) = build_clearable_path_row(
        "Cover-Bild (optional)",
        "Cover wählen…",
        sender,
        || AppMsg::Dialog(DialogMsg::Cover),
        || AppMsg::Input(InputMsg::Source(SourceMsg::ClearCover)),
    );
    let (output_row, output_clear_btn) = build_clearable_path_row(
        "Zieldatei / Zielordner (optional)",
        "Ziel wählen…",
        sender,
        || AppMsg::Dialog(DialogMsg::Output),
        || AppMsg::Input(InputMsg::Config(ConfigMsg::ClearOutput)),
    );
    let overwrite_row = build_overwrite_row(sender, syncing);

    group.add(&audio_dir_row);
    group.add(&discovery_row);
    group.add(&transcript_entry);
    group.add(&cover_row);
    group.add(&output_row);
    group.add(&overwrite_row);

    InputSectionWidgets {
        drop_zone,
        group,
        audio_dir_row,
        discovery_row,
        discovery_icon,
        transcript_entry,
        cover_row,
        cover_clear_btn,
        output_row,
        output_clear_btn,
        overwrite_row,
    }
}

fn build_drop_zone() -> gtk::Box {
    let box_widget = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .halign(gtk::Align::Fill)
        .css_classes(["drop-zone"])
        .build();
    let icon = gtk::Image::from_icon_name("folder-music-symbolic");
    icon.set_pixel_size(32);
    let title = gtk::Label::builder()
        .label("Audio-Ordner, track{i}.mp3, Cover, Transcript oder MergePlan (.json/.toml) hierher ziehen")
        .css_classes(["heading"])
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    let subtitle = gtk::Label::builder()
        .label("Oder unten über die nativen Portal-Dialoge auswählen")
        .css_classes(["dim-label", "caption"])
        .wrap(true)
        .justify(gtk::Justification::Center)
        .build();
    box_widget.append(&icon);
    box_widget.append(&title);
    box_widget.append(&subtitle);
    box_widget
}

fn build_transcript_row(sender: &ComponentSender<App>, syncing: &Rc<Cell<bool>>) -> adw::EntryRow {
    let entry = adw::EntryRow::builder().use_markup(false).build();
    entry.set_title("Transcript (Google-Doc-URL oder lokaler Pfad)");
    let open_btn = suffix_button("Datei wählen…", sender.clone(), || {
        AppMsg::Dialog(DialogMsg::Transcript)
    });
    let clear_btn = clear_icon_button(sender.clone(), || {
        AppMsg::Input(InputMsg::Source(SourceMsg::ClearTranscript))
    });
    entry.add_suffix(&open_btn);
    entry.add_suffix(&clear_btn);

    let tx = sender.clone();
    let guard = Rc::clone(syncing);
    entry.connect_changed(move |row| {
        if !guard.get() {
            tx.input(AppMsg::Input(InputMsg::Source(
                SourceMsg::TranscriptChanged(row.text().to_string()),
            )));
        }
    });
    entry
}

fn build_overwrite_row(sender: &ComponentSender<App>, syncing: &Rc<Cell<bool>>) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder().use_markup(false).build();
    row.set_title("Bestehende Zieldatei überschreiben");
    row.set_subtitle("Entspricht dem CLI-Flag --overwrite");
    let tx = sender.clone();
    let guard = Rc::clone(syncing);
    row.connect_active_notify(move |switch| {
        if !guard.get() {
            tx.input(AppMsg::Input(InputMsg::Config(ConfigMsg::SetOverwrite(
                switch.is_active(),
            ))));
        }
    });
    row
}

fn build_llm_section(sender: &ComponentSender<App>, syncing: &Rc<Cell<bool>>) -> LlmSectionWidgets {
    let group = build_preferences_group("Gemini API");
    let status_icon = gtk::Image::from_icon_name("dialog-information-symbolic");
    let status_row = build_plain_action_row(
        "API-Key-Status",
        Some(ApiKeyStatus::CheckingKeyring.label()),
    );
    status_row.add_prefix(&status_icon);
    let delete_keyring_btn = suffix_button("Aus Keyring löschen", sender.clone(), || {
        AppMsg::Input(InputMsg::Config(ConfigMsg::DeleteApiKeyFromKeyring))
    });
    delete_keyring_btn.add_css_class("destructive-action");
    delete_keyring_btn.set_tooltip_text(Some(
        "Gespeicherten API-Key aus dem System-Keyring entfernen",
    ));
    delete_keyring_btn.set_visible(false);
    status_row.add_suffix(&delete_keyring_btn);

    let session_key_entry = adw::PasswordEntryRow::builder().use_markup(false).build();
    session_key_entry.set_title("API-Key (Sitzung im RAM oder im Keyring speichern)");
    let save_keyring_btn = suffix_button("Im Keyring speichern", sender.clone(), || {
        AppMsg::Input(InputMsg::Config(ConfigMsg::SaveApiKeyToKeyring))
    });
    save_keyring_btn.set_sensitive(false);
    session_key_entry.add_suffix(&save_keyring_btn);
    let key_tx = sender.clone();
    let key_guard = Rc::clone(syncing);
    session_key_entry.connect_changed(move |row| {
        if !key_guard.get() {
            key_tx.input(AppMsg::Input(InputMsg::Config(
                ConfigMsg::SessionApiKeyChanged(row.text().to_string()),
            )));
        }
    });
    let model_entry = adw::EntryRow::builder().use_markup(false).build();
    model_entry.set_title("Gemini-Modell");
    let model_tx = sender.clone();
    let guard = Rc::clone(syncing);
    model_entry.connect_changed(move |row| {
        if !guard.get() {
            model_tx.input(AppMsg::Input(InputMsg::Config(ConfigMsg::ModelChanged(
                row.text().to_string(),
            ))));
        }
    });

    group.add(&status_row);
    group.add(&session_key_entry);
    group.add(&model_entry);
    LlmSectionWidgets {
        group,
        status_row,
        status_icon,
        delete_keyring_btn,
        session_key_entry,
        save_keyring_btn,
        model_entry,
    }
}

fn build_config_section(
    sender: &ComponentSender<App>,
    syncing: &Rc<Cell<bool>>,
) -> ConfigSectionWidgets {
    let group = build_preferences_group("Prompt & Pausen-Defaults");
    let (prompt_expander, prompt_buffer, prompt_status_label) =
        build_prompt_expander(sender, syncing);
    let (pause_expander, pause_rows) = build_pause_expander(sender, syncing);
    group.add(&prompt_expander);
    group.add(&pause_expander);
    ConfigSectionWidgets {
        group,
        prompt_buffer,
        prompt_status_label,
        pause_expander,
        pause_rows,
    }
}

fn build_prompt_expander(
    sender: &ComponentSender<App>,
    syncing: &Rc<Cell<bool>>,
) -> (adw::ExpanderRow, gtk::TextBuffer, gtk::Label) {
    let expander = build_plain_expander_row(
        "Prompt-Template",
        Some("Konfigurierbares Template mit {{platzhaltern}}"),
    );
    let buffer = gtk::TextBuffer::new(None);
    let text_view = gtk::TextView::builder()
        .buffer(&buffer)
        .wrap_mode(gtk::WrapMode::WordChar)
        .monospace(true)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .min_content_height(180)
        .child(&text_view)
        .build();
    let status = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .css_classes(["caption"])
        .build();
    let reset_btn = suffix_button("Standard-Prompt wiederherstellen", sender.clone(), || {
        AppMsg::Input(InputMsg::Config(ConfigMsg::ResetPromptDefault))
    });
    reset_btn.set_halign(gtk::Align::Start);

    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(8)
        .margin_bottom(8)
        .margin_start(12)
        .margin_end(12)
        .build();
    container.append(&scroller);
    container.append(&status);
    container.append(&reset_btn);
    expander.add_row(&container);

    let tx = sender.clone();
    let guard = Rc::clone(syncing);
    buffer.connect_changed(move |buf| {
        if !guard.get() {
            tx.input(AppMsg::Input(InputMsg::Config(ConfigMsg::PromptChanged(
                read_buffer_text(buf),
            ))));
        }
    });
    (expander, buffer, status)
}

fn build_pause_expander(
    sender: &ComponentSender<App>,
    syncing: &Rc<Cell<bool>>,
) -> (adw::ExpanderRow, [adw::SpinRow; 6]) {
    let expander = build_plain_expander_row("Pausen-Defaults (Sekunden)", Some(PAUSE_SUBTITLE));
    let rows = [
        build_pause_spin_row(
            "Nach Titel / Kapitelansage",
            PauseField::AfterTitle,
            sender,
            syncing,
        ),
        build_pause_spin_row(
            "Zwischen Abschnitten",
            PauseField::BetweenSections,
            sender,
            syncing,
        ),
        build_pause_spin_row(
            "Zwischen Tracks",
            PauseField::BetweenTracks,
            sender,
            syncing,
        ),
        build_pause_spin_row(
            "Vor Bonus-Abschnitt",
            PauseField::BeforeBonus,
            sender,
            syncing,
        ),
        build_pause_spin_row("Minimale Pause", PauseField::MinPause, sender, syncing),
        build_pause_spin_row("Maximale Pause", PauseField::MaxPause, sender, syncing),
    ];
    for row in &rows {
        expander.add_row(row);
    }
    let reset_row = build_plain_action_row("Standardwerte wiederherstellen", None);
    reset_row.add_suffix(&suffix_button("Zurücksetzen", sender.clone(), || {
        AppMsg::Input(InputMsg::Config(ConfigMsg::ResetPauseDefaults))
    }));
    expander.add_row(&reset_row);
    (expander, rows)
}

fn build_pause_spin_row(
    title: &str,
    field: PauseField,
    sender: &ComponentSender<App>,
    syncing: &Rc<Cell<bool>>,
) -> adw::SpinRow {
    let adj = gtk::Adjustment::new(1.5, 0.0, 60.0, 0.1, 0.5, 0.0);
    let row = adw::SpinRow::builder()
        .adjustment(&adj)
        .digits(1)
        .use_markup(false)
        .build();
    row.set_title(title);
    let tx = sender.clone();
    let guard = Rc::clone(syncing);
    row.connect_value_notify(move |spin| {
        if !guard.get() {
            tx.input(AppMsg::Input(InputMsg::Config(ConfigMsg::PauseChanged(
                field,
                spin.value(),
            ))));
        }
    });
    row
}

fn build_execution_section(sender: &ComponentSender<App>) -> ExecutionSectionWidgets {
    let group = build_preferences_group("Ausführung & Ergebnis");
    let (progress_box, phase_label, detail_label, progress_bar, cancel_button) =
        build_progress_box(sender);
    let (error_box, error_title_label, error_detail_label) = build_error_box(sender);
    let (
        result_box,
        result_headline_label,
        result_stats_label,
        result_warning_label,
        result_buffer,
    ) = build_result_box(sender);

    group.add(&progress_box);
    group.add(&error_box);
    group.add(&result_box);
    ExecutionSectionWidgets {
        group,
        phase_label,
        detail_label,
        progress_bar,
        cancel_button,
        error_box,
        error_title_label,
        error_detail_label,
        result_box,
        result_headline_label,
        result_stats_label,
        result_warning_label,
        result_buffer,
    }
}

fn build_progress_box(
    sender: &ComponentSender<App>,
) -> (
    gtk::Box,
    gtk::Label,
    gtk::Label,
    gtk::ProgressBar,
    gtk::Button,
) {
    let header_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let phase_label = gtk::Label::builder()
        .label("Bereit")
        .halign(gtk::Align::Start)
        .hexpand(true)
        .css_classes(["heading"])
        .build();
    let cancel_button = gtk::Button::builder()
        .label("Abbrechen")
        .visible(false)
        .build();
    cancel_button.add_css_class("destructive-action");
    let tx = sender.clone();
    cancel_button.connect_clicked(move |_| {
        tx.input(AppMsg::Action(ActionMsg::Job(JobAction::CancelJob)));
    });
    header_row.append(&phase_label);
    header_row.append(&cancel_button);

    let detail_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .css_classes(["dim-label"])
        .build();
    let progress_bar = gtk::ProgressBar::builder().show_text(true).build();
    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_bottom(10)
        .build();
    container.append(&header_row);
    container.append(&detail_label);
    container.append(&progress_bar);
    (
        container,
        phase_label,
        detail_label,
        progress_bar,
        cancel_button,
    )
}

fn build_error_box(sender: &ComponentSender<App>) -> (gtk::Box, gtk::Label, gtk::Label) {
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let title = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .hexpand(true)
        .css_classes(["heading", "error"])
        .build();
    let log_btn = suffix_button("Log-Ordner öffnen", sender.clone(), || {
        AppMsg::Action(ActionMsg::Job(JobAction::OpenLogFolder))
    });
    let close_btn = suffix_button("Schließen", sender.clone(), || {
        AppMsg::Action(ActionMsg::Notice(NoticeMsg::DismissError))
    });
    header.append(&title);
    header.append(&log_btn);
    header.append(&close_btn);

    let detail = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .selectable(true)
        .build();
    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_bottom(10)
        .visible(false)
        .css_classes(["error-card"])
        .build();
    container.append(&header);
    container.append(&detail);
    (container, title, detail)
}

fn build_result_box(
    sender: &ComponentSender<App>,
) -> (
    gtk::Box,
    gtk::Label,
    gtk::Label,
    gtk::Label,
    gtk::TextBuffer,
) {
    let headline = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .css_classes(["heading"])
        .build();
    let stats = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .css_classes(["dim-label"])
        .build();
    let warning = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .visible(false)
        .css_classes(["warning-badge"])
        .build();
    let buttons = build_result_buttons(sender);
    let (details_list, buffer) = build_details_expander();

    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .visible(false)
        .css_classes(["result-card"])
        .build();
    container.append(&headline);
    container.append(&stats);
    container.append(&warning);
    container.append(&buttons);
    container.append(&details_list);
    (container, headline, stats, warning, buffer)
}

fn build_result_buttons(sender: &ComponentSender<App>) -> gtk::Box {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let review_btn = suffix_button("Im Review-Editor öffnen", sender.clone(), || {
        AppMsg::Action(ActionMsg::Job(JobAction::OpenReviewTab))
    });
    let save_btn = suffix_button("Plan speichern…", sender.clone(), || {
        AppMsg::Dialog(DialogMsg::SavePlan)
    });
    let export_btn = suffix_button("Audio exportieren", sender.clone(), || {
        AppMsg::Action(ActionMsg::Job(JobAction::RequestExport))
    });
    export_btn.add_css_class("suggested-action");
    row.append(&review_btn);
    row.append(&save_btn);
    row.append(&export_btn);
    row
}

fn build_details_expander() -> (gtk::ListBox, gtk::TextBuffer) {
    let buffer = gtk::TextBuffer::new(None);
    let view = gtk::TextView::builder()
        .buffer(&buffer)
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .min_content_height(220)
        .child(&view)
        .build();
    let expander = build_plain_expander_row(
        "Plan-Details & FFmpeg-Befehl",
        Some("Vollständig bearbeitbar im Tab „Review & Export“"),
    );
    expander.add_row(&scroller);
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    list.append(&expander);
    (list, buffer)
}

fn build_path_row(
    title: &str,
    subtitle: &str,
    button_label: &str,
    sender: ComponentSender<App>,
    make_msg: impl Fn() -> AppMsg + 'static,
) -> adw::ActionRow {
    let row = build_plain_action_row(title, Some(subtitle));
    row.add_suffix(&suffix_button(button_label, sender, make_msg));
    row
}

fn build_clearable_path_row(
    title: &str,
    button_label: &str,
    sender: &ComponentSender<App>,
    make_open_msg: impl Fn() -> AppMsg + 'static,
    make_clear_msg: impl Fn() -> AppMsg + 'static,
) -> (adw::ActionRow, gtk::Button) {
    let row = build_plain_action_row(title, None);
    let clear_btn = clear_icon_button(sender.clone(), make_clear_msg);
    clear_btn.set_visible(false);
    row.add_suffix(&suffix_button(button_label, sender.clone(), make_open_msg));
    row.add_suffix(&clear_btn);
    (row, clear_btn)
}

pub(crate) fn suffix_button(
    label: &str,
    sender: ComponentSender<App>,
    make_msg: impl Fn() -> AppMsg + 'static,
) -> gtk::Button {
    let button = gtk::Button::builder()
        .label(label)
        .valign(gtk::Align::Center)
        .build();
    button.connect_clicked(move |_| {
        sender.input(make_msg());
    });
    button
}

fn clear_icon_button(
    sender: ComponentSender<App>,
    make_msg: impl Fn() -> AppMsg + 'static,
) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name("edit-clear-symbolic")
        .tooltip_text("Zurücksetzen")
        .valign(gtk::Align::Center)
        .build();
    button.add_css_class("flat");
    button.connect_clicked(move |_| {
        sender.input(make_msg());
    });
    button
}

fn pause_values(settings: &GuiSettings) -> [f64; 6] {
    let policy = &settings.pause_policy;
    [
        policy.after_title_sec,
        policy.between_sections_sec,
        policy.between_tracks_sec,
        policy.before_bonus_sec,
        policy.min_pause_sec,
        policy.max_pause_sec,
    ]
}

fn path_or_fallback(path: Option<&Path>, fallback: &str) -> String {
    path.map_or_else(|| fallback.to_owned(), |p| p.display().to_string())
}

pub(crate) fn read_buffer_text(buffer: &gtk::TextBuffer) -> String {
    buffer
        .text(&buffer.start_iter(), &buffer.end_iter(), false)
        .to_string()
}

pub(crate) fn with_sync_guard(guard: &Rc<Cell<bool>>, update: impl FnOnce()) {
    guard.set(true);
    update();
    guard.set(false);
}

pub(crate) fn escape_markup_text(text: &str) -> String {
    glib::markup_escape_text(text).to_string()
}

/// Erzeugt eine `adw::ExpanderRow` mit deaktiviertem Pango-Markup.
///
/// `use_markup(false)` muss vor `set_title`/`set_subtitle` abgeschlossen sein,
/// weil Libadwaita `use-markup` per `GBinding` an die interne Header-`ActionRow`
/// weitergibt und `.subtitle(...)` während `g_object_new` (bei eingefrorener
/// Notify-Queue) noch mit aktivem Markup geparst würde.
pub(crate) fn build_plain_expander_row(title: &str, subtitle: Option<&str>) -> adw::ExpanderRow {
    let row = adw::ExpanderRow::builder().use_markup(false).build();
    row.set_title(title);
    if let Some(subtitle) = subtitle {
        row.set_subtitle(subtitle);
    }
    row
}

/// Erzeugt eine `adw::ActionRow` mit deaktiviertem Pango-Markup.
///
/// Setzt `title` und optional `subtitle` erst nach dem Bau mit `use_markup(false)`,
/// damit Sonderzeichen wie `&`, `<` oder `>` beim Erzeugen keine `Gtk-WARNING`
/// auslösen.
pub(crate) fn build_plain_action_row(title: &str, subtitle: Option<&str>) -> adw::ActionRow {
    let row = adw::ActionRow::builder().use_markup(false).build();
    row.set_title(title);
    if let Some(subtitle) = subtitle {
        row.set_subtitle(subtitle);
    }
    row
}

/// Erzeugt eine `adw::ComboRow` mit deaktiviertem Pango-Markup.
///
/// Setzt `title` und optional `subtitle` erst nach dem Bau mit `use_markup(false)`,
/// damit Sonderzeichen wie `&`, `<` oder `>` beim Erzeugen keine `Gtk-WARNING`
/// auslösen.
pub(crate) fn build_plain_combo_row(title: &str, subtitle: Option<&str>) -> adw::ComboRow {
    let row = adw::ComboRow::builder().use_markup(false).build();
    row.set_title(title);
    if let Some(subtitle) = subtitle {
        row.set_subtitle(subtitle);
    }
    row
}

pub(crate) fn build_preferences_group(title: &str) -> adw::PreferencesGroup {
    adw::PreferencesGroup::builder()
        .title(escape_markup_text(title))
        .build()
}

#[cfg(test)]
mod tests {
    use super::escape_markup_text;

    fn find_unsafe_row_builders(source: &str) -> Vec<String> {
        const BUILDERS: &[&str] = &[
            "adw::ExpanderRow::builder()",
            "adw::ActionRow::builder()",
            "adw::ComboRow::builder()",
            "adw::SwitchRow::builder()",
            "adw::SpinRow::builder()",
            "adw::EntryRow::builder()",
            "adw::PasswordEntryRow::builder()",
        ];
        let code = source.split("\n#[cfg(test)]").next().unwrap_or(source);
        let mut hits = Vec::new();
        for builder in BUILDERS {
            for (idx, matched) in code.match_indices(builder) {
                let rest = &code[idx + matched.len()..];
                let chain = rest.split(".build()").next().unwrap_or(rest);
                if chain.contains(".title(") || chain.contains(".subtitle(") {
                    hits.push(format!("{builder}: {chain}"));
                }
            }
        }
        hits
    }

    #[test]
    fn escape_markup_text_escapes_group_titles_and_special_chars() {
        assert_eq!(escape_markup_text("Eingaben & Ziel"), "Eingaben &amp; Ziel");
        assert_eq!(
            escape_markup_text("Prompt & Pausen-Defaults"),
            "Prompt &amp; Pausen-Defaults"
        );
        assert_eq!(
            escape_markup_text("Ausführung & Ergebnis"),
            "Ausführung &amp; Ergebnis"
        );
        assert_eq!(escape_markup_text("<a & b>"), "&lt;a &amp; b&gt;");
        assert_eq!(escape_markup_text("Gemini API"), "Gemini API");
    }

    #[test]
    fn row_builders_defer_title_and_subtitle_until_after_build() {
        let unsafe_snippet = r#"adw::ExpanderRow::builder().title("Plan-Details & FFmpeg-Befehl").subtitle("Vollständig bearbeitbar im Tab „Review & Export“").use_markup(false).build()"#;
        assert_eq!(find_unsafe_row_builders(unsafe_snippet).len(), 1);

        let safe_snippet = r#"let row = adw::ExpanderRow::builder().use_markup(false).build(); row.set_title("Plan-Details & FFmpeg-Befehl"); row.set_subtitle("Vollständig bearbeitbar im Tab „Review & Export“");"#;
        assert!(find_unsafe_row_builders(safe_snippet).is_empty());

        let ui_hits = find_unsafe_row_builders(include_str!("ui_sections.rs"));
        assert!(
            ui_hits.is_empty(),
            "unsichere Row-Builder in ui_sections.rs: {ui_hits:?}"
        );

        let review_hits = find_unsafe_row_builders(include_str!("review_ui.rs"));
        assert!(
            review_hits.is_empty(),
            "unsichere Row-Builder in review_ui.rs: {review_hits:?}"
        );

        let oauth_hits = find_unsafe_row_builders(include_str!("google_oauth_ui.rs"));
        assert!(
            oauth_hits.is_empty(),
            "unsichere Row-Builder in google_oauth_ui.rs: {oauth_hits:?}"
        );
    }
}

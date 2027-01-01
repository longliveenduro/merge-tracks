//! Native `xdg-desktop-portal`-Dateidialoge (`gtk::FileDialog`) und Bestätigungsdialoge.

use std::path::{Path, PathBuf};

use relm4::ComponentSender;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gio};

use crate::app::{
    ActionMsg, App, AppMsg, ConfigMsg, DialogMsg, GoogleOAuthMsg, InputMsg, JobAction, NoticeMsg,
    ReviewMsg, SourceMsg,
};
use crate::review_state::ExportDialogInfo;

/// Öffnet den nativen Ordnerauswahl-Dialog für das Audio-Verzeichnis.
pub fn choose_audio_folder(
    parent: &adw::ApplicationWindow,
    initial_dir: Option<&Path>,
    sender: ComponentSender<App>,
) {
    let dialog = build_dialog("Audio-Ordner wählen", initial_dir);
    dialog.select_folder(Some(parent), gio::Cancellable::NONE, move |result| {
        handle_file_result(result, &sender, |path| {
            AppMsg::Input(InputMsg::Source(SourceMsg::FolderSelected(path)))
        });
    });
}

/// Öffnet den nativen Dateidialog für lokale Transcript-Dateien (`.txt`, `.md`).
pub fn choose_transcript_file(
    parent: &adw::ApplicationWindow,
    initial_dir: Option<&Path>,
    sender: ComponentSender<App>,
) {
    let dialog = build_dialog("Transcript-Datei wählen", initial_dir);
    apply_suffix_filters(&dialog, "Transcript-Dateien", &["txt", "md"]);
    dialog.open(Some(parent), gio::Cancellable::NONE, move |result| {
        handle_file_result(result, &sender, |path| {
            AppMsg::Input(InputMsg::Source(SourceMsg::TranscriptFileSelected(path)))
        });
    });
}

/// Öffnet den nativen Dateidialog für ein optionales Cover-Bild.
pub fn choose_cover_file(
    parent: &adw::ApplicationWindow,
    initial_dir: Option<&Path>,
    sender: ComponentSender<App>,
) {
    let dialog = build_dialog("Cover-Bild wählen", initial_dir);
    apply_suffix_filters(&dialog, "Cover-Bilder", &["png", "jpg", "jpeg"]);
    dialog.open(Some(parent), gio::Cancellable::NONE, move |result| {
        handle_file_result(result, &sender, |path| {
            AppMsg::Input(InputMsg::Source(SourceMsg::CoverSelected(path)))
        });
    });
}

/// Öffnet den nativen Speichern-Dialog für den Audio-Ausgabepfad.
pub fn choose_output_file(
    parent: &adw::ApplicationWindow,
    initial_dir: Option<&Path>,
    suggested_name: &str,
    sender: ComponentSender<App>,
) {
    let dialog = build_dialog("Ausgabe-MP3 wählen", initial_dir);
    dialog.set_initial_name(Some(suggested_name));
    apply_suffix_filters(&dialog, "MP3-Dateien", &["mp3"]);
    dialog.save(Some(parent), gio::Cancellable::NONE, move |result| {
        handle_file_result(result, &sender, |path| {
            AppMsg::Input(InputMsg::Config(ConfigMsg::OutputPathSelected(path)))
        });
    });
}

/// Öffnet den nativen Speichern-Dialog für den Export eines `MergePlan` (JSON/TOML).
pub fn choose_save_plan_file(
    parent: &adw::ApplicationWindow,
    initial_dir: Option<&Path>,
    suggested_name: &str,
    sender: ComponentSender<App>,
) {
    let dialog = build_dialog("MergePlan speichern", initial_dir);
    dialog.set_initial_name(Some(suggested_name));
    apply_suffix_filters(&dialog, "MergePlan (JSON/TOML)", &["json", "toml"]);
    dialog.save(Some(parent), gio::Cancellable::NONE, move |result| {
        handle_file_result(result, &sender, |path| {
            AppMsg::Action(ActionMsg::Job(JobAction::SavePlanPathSelected(path)))
        });
    });
}

/// Öffnet den nativen Öffnen-Dialog für einen gespeicherten `MergePlan` (JSON/TOML).
pub fn choose_load_plan_file(
    parent: &adw::ApplicationWindow,
    initial_dir: Option<&Path>,
    sender: ComponentSender<App>,
) {
    let dialog = build_dialog("MergePlan laden", initial_dir);
    apply_suffix_filters(&dialog, "MergePlan (JSON/TOML)", &["json", "toml"]);
    dialog.open(Some(parent), gio::Cancellable::NONE, move |result| {
        handle_file_result(result, &sender, |path| {
            AppMsg::Action(ActionMsg::Job(JobAction::LoadPlanPathSelected(path)))
        });
    });
}

/// Öffnet den nativen Dateidialog zum Ändern des Cover-Bilds im Review-Editor.
pub fn choose_review_cover_file(
    parent: &adw::ApplicationWindow,
    initial_dir: Option<&Path>,
    sender: ComponentSender<App>,
) {
    let dialog = build_dialog("Cover-Bild für Export wählen", initial_dir);
    apply_suffix_filters(&dialog, "Cover-Bilder", &["png", "jpg", "jpeg"]);
    dialog.open(Some(parent), gio::Cancellable::NONE, move |result| {
        handle_file_result(result, &sender, |path| {
            AppMsg::Review(ReviewMsg::CoverSelected(path))
        });
    });
}

/// Öffnet den nativen Dateidialog zur Auswahl einer Google-Desktop-App-`client_secret_*.json`.
pub fn choose_google_oauth_credentials_file(
    parent: &adw::ApplicationWindow,
    initial_dir: Option<&Path>,
    sender: ComponentSender<App>,
) {
    let dialog = build_dialog(
        "Google-OAuth2-Credentials (client_secret_*.json) wählen",
        initial_dir,
    );
    apply_suffix_filters(&dialog, "Google OAuth2 Credentials (JSON)", &["json"]);
    dialog.open(Some(parent), gio::Cancellable::NONE, move |result| {
        handle_file_result(result, &sender, |path| {
            AppMsg::GoogleOAuth(GoogleOAuthMsg::CredentialsFileSelected(path))
        });
    });
}

/// Öffnet eine HTTP(S)-Autorisierungs-URL über das native Desktop-Portal (`gtk::UriLauncher`).
pub fn open_external_uri(
    parent: &adw::ApplicationWindow,
    url: &str,
    request_id: u64,
    sender: ComponentSender<App>,
) {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        sender.input(AppMsg::GoogleOAuth(GoogleOAuthMsg::BrowserLaunchFailed {
            request_id,
            detail: "Nur HTTP(S)-URLs dürfen im Browser geöffnet werden.".to_owned(),
        }));
        return;
    }
    let launcher = gtk::UriLauncher::new(url);
    launcher.launch(Some(parent), gio::Cancellable::NONE, move |result| {
        if let Err(err) = result {
            sender.input(AppMsg::GoogleOAuth(GoogleOAuthMsg::BrowserLaunchFailed {
                request_id,
                detail: err.to_string(),
            }));
        }
    });
}

/// Zeigt einen Bestätigungsdialog vor dem Widerrufen und Entfernen der Google-OAuth2-Anmeldung.
pub fn confirm_google_oauth_logout_dialog(
    parent: &adw::ApplicationWindow,
    masked_client_id: Option<&str>,
    sender: ComponentSender<App>,
) {
    let client_line =
        masked_client_id.map_or_else(String::new, |id| format!("Client-ID: {id}\n\n"));
    let body = format!(
        "{client_line}Das gespeicherte Token wird bei Google widerrufen und aus dem System-Keyring entfernt.\n\n\
         Öffentliche Google Docs und lokale Transcript-Dateien bleiben unverändert nutzbar."
    );
    let dialog = adw::AlertDialog::new(Some("Von Google Docs abmelden?"), Some(&body));
    dialog.add_response("cancel", "Abbrechen");
    dialog.add_response("logout", "Abmelden");
    dialog.set_response_appearance("logout", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.choose(Some(parent), gio::Cancellable::NONE, move |response| {
        if response == "logout" {
            sender.input(AppMsg::GoogleOAuth(GoogleOAuthMsg::ConfirmLogout));
        }
    });
}

/// Zeigt den optionalen Export-Bestätigungsdialog (inkl. Warnung bei `Confidence::Low`).
pub fn confirm_export_dialog(
    parent: &adw::ApplicationWindow,
    info: &ExportDialogInfo,
    sender: ComponentSender<App>,
) {
    let body = format_export_dialog_body(info);
    let has_low = !info.low_confidence_details.is_empty();
    let heading = if has_low {
        "Unsichere Schnittpunkte & Export bestätigen"
    } else {
        "Audio-Export starten?"
    };
    let export_label = if has_low {
        "Trotzdem exportieren"
    } else {
        "Export starten"
    };
    let dialog = adw::AlertDialog::new(Some(heading), Some(&body));
    dialog.add_response("cancel", "Abbrechen");
    dialog.add_response("change_output", "Ziel ändern…");
    dialog.add_response("export", export_label);
    let appearance = if has_low {
        adw::ResponseAppearance::Destructive
    } else {
        adw::ResponseAppearance::Suggested
    };
    dialog.set_response_appearance("export", appearance);
    dialog.set_default_response(Some(if has_low { "cancel" } else { "export" }));
    dialog.set_close_response("cancel");
    dialog.choose(
        Some(parent),
        gio::Cancellable::NONE,
        move |response| match response.as_str() {
            "export" => sender.input(AppMsg::Action(ActionMsg::Job(JobAction::ConfirmExport))),
            "change_output" => sender.input(AppMsg::Dialog(DialogMsg::Output)),
            _ => {}
        },
    );
}

/// Zeigt nach abgeschlossenem Export einen Dialog mit Direktlink zum Zielordner.
pub fn show_export_completed_dialog(
    parent: &adw::ApplicationWindow,
    output_path: &Path,
    expected_duration_sec: f64,
    sender: ComponentSender<App>,
) {
    let filename = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ausgabe.mp3");
    let folder = output_path
        .parent()
        .map_or_else(|| ".".to_owned(), |dir| dir.display().to_string());
    let body = format!(
        "Datei: {filename}\nOrdner: {folder}\nErwartete Gesamtdauer: {expected_duration_sec:.2} s"
    );
    let dialog = adw::AlertDialog::new(Some("Export abgeschlossen"), Some(&body));
    dialog.add_response("close", "Schließen");
    dialog.add_response("open_folder", "Zielordner öffnen");
    dialog.set_response_appearance("open_folder", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("open_folder"));
    dialog.set_close_response("close");
    let target = output_path.to_path_buf();
    dialog.choose(Some(parent), gio::Cancellable::NONE, move |response| {
        if response == "open_folder" {
            sender.input(AppMsg::Action(ActionMsg::Job(JobAction::OpenOutputFolder(
                target.clone(),
            ))));
        }
    });
}

/// Öffnet den Zielordner (mit Vorauswahl der Datei) über das native Desktop-Portal.
pub fn open_containing_folder(
    parent: &adw::ApplicationWindow,
    file_path: &Path,
    sender: ComponentSender<App>,
) {
    let title = "Zielordner konnte nicht geöffnet werden";
    reveal_file(parent, file_path, title, sender);
}

/// Öffnet den Log-Ordner (mit Vorauswahl der Logdatei) über das native Desktop-Portal.
pub fn open_log_folder(
    parent: &adw::ApplicationWindow,
    log_file: &Path,
    sender: ComponentSender<App>,
) {
    let title = "Log-Ordner konnte nicht geöffnet werden";
    reveal_file(parent, log_file, title, sender);
}

fn reveal_file(
    parent: &adw::ApplicationWindow,
    file_path: &Path,
    failure_title: &'static str,
    sender: ComponentSender<App>,
) {
    let path = file_path.display().to_string();
    let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(file_path)));
    launcher.open_containing_folder(Some(parent), gio::Cancellable::NONE, move |result| {
        if let Err(err) = result {
            sender.input(AppMsg::Action(ActionMsg::Notice(NoticeMsg::Error {
                title: failure_title.to_owned(),
                detail: format!("{err}\nPfad: {path}"),
            })));
        }
    });
}

fn format_export_dialog_body(info: &ExportDialogInfo) -> String {
    let mut lines = vec![
        format!("Ziel: {}", info.output_path.display()),
        format!(
            "Umfang: {} Track(s) • {} aktive interne Split(s) • {:.2} s erwartet",
            info.track_count, info.active_split_count, info.expected_duration_sec
        ),
    ];
    if info.target_exists && !info.overwrite {
        lines.push(
            "\nHinweis: Die Zieldatei existiert bereits und „Überschreiben“ ist deaktiviert."
                .to_owned(),
        );
    } else if info.target_exists {
        lines.push("\nHinweis: Die bestehende Zieldatei wird überschrieben.".to_owned());
    }
    if !info.low_confidence_details.is_empty() {
        lines.push(format!(
            "\nAchtung: {} unsichere(r) Schnittpunkt(e) (Confidence::Low):",
            info.low_confidence_details.len()
        ));
        for item in &info.low_confidence_details {
            lines.push(format!("• {item}"));
        }
    }
    lines.join("\n")
}

fn build_dialog(title: &str, initial_dir: Option<&Path>) -> gtk::FileDialog {
    let dialog = gtk::FileDialog::builder().title(title).modal(true).build();
    if let Some(dir) = initial_dir.filter(|path| path.is_dir()) {
        dialog.set_initial_folder(Some(&gio::File::for_path(dir)));
    }
    dialog
}

fn apply_suffix_filters(dialog: &gtk::FileDialog, label: &str, suffixes: &[&str]) {
    let primary = gtk::FileFilter::new();
    primary.set_name(Some(label));
    for suffix in suffixes {
        primary.add_suffix(suffix);
    }
    let all = gtk::FileFilter::new();
    all.set_name(Some("Alle Dateien"));
    all.add_pattern("*");

    let store = gio::ListStore::new::<gtk::FileFilter>();
    store.append(&primary);
    store.append(&all);
    dialog.set_filters(Some(&store));
    dialog.set_default_filter(Some(&primary));
}

fn handle_file_result<F>(
    result: Result<gio::File, gtk::glib::Error>,
    sender: &ComponentSender<App>,
    map_msg: F,
) where
    F: FnOnce(PathBuf) -> AppMsg,
{
    match result {
        Ok(file) => {
            if let Some(path) = file.path() {
                sender.input(map_msg(path));
            } else {
                sender.input(AppMsg::Action(ActionMsg::Notice(NoticeMsg::Toast(
                    "Ausgewählte Datei bietet keinen lokalen Dateipfad.".to_owned(),
                ))));
            }
        }
        Err(err) => {
            if !err.matches(gtk::DialogError::Dismissed) {
                sender.input(AppMsg::Action(ActionMsg::Notice(NoticeMsg::Error {
                    title: "Dateidialog fehlgeschlagen".to_owned(),
                    detail: err.to_string(),
                })));
            }
        }
    }
}

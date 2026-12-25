//! Native `xdg-desktop-portal`-Dateidialoge (`gtk::FileDialog`) und Bestätigungsdialoge.

use std::path::{Path, PathBuf};

use relm4::ComponentSender;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gio};

use crate::app::{ActionMsg, App, AppMsg, ConfigMsg, InputMsg, JobAction, NoticeMsg, SourceMsg};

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

/// Fragt bei unsicheren (`Confidence::Low`) Schnittpunkten vor dem Export ausdrücklich nach.
pub fn confirm_low_confidence_export(
    parent: &adw::ApplicationWindow,
    count: usize,
    details: &[String],
    sender: ComponentSender<App>,
) {
    let list = details
        .iter()
        .map(|line| format!("• {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let body = format!(
        "Es wurden {count} unsichere Schnittpunkt(e) ohne klares Stille-Tal gefunden:\n\n{list}\n\n\
        Der interaktive Review-Editor folgt in Issue #14. Möchtest du den Export trotzdem starten?"
    );
    let dialog = adw::AlertDialog::new(Some("Unsichere Schnittpunkte prüfen"), Some(&body));
    dialog.add_response("cancel", "Abbrechen");
    dialog.add_response("export", "Trotzdem exportieren");
    dialog.set_response_appearance("export", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.choose(Some(parent), gio::Cancellable::NONE, move |response| {
        if response == "export" {
            sender.input(AppMsg::Action(ActionMsg::Job(
                JobAction::ConfirmLowConfidenceExport,
            )));
        }
    });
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

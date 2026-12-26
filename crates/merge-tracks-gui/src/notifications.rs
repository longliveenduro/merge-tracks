//! Native Desktop-Benachrichtigungen und GNOME-/Wayland-Fensterintegration.
//!
//! Nutzt primär `gio::Notification` über `gtk::Application` (in Sandboxen über
//! das XDG Notification Portal, bei installierter `.desktop`-Datei nativ über
//! `org.gtk.Notifications` inkl. App-Icon und Button „Zielordner öffnen“).
//!
//! Läuft die GUI unter GNOME ohne installierte `.desktop`-Datei (z. B. direkt
//! via `cargo run`), verwirft GNOME Shell `org.gtk.Notifications` still. In
//! diesem Fall wird automatisch asynchron auf `notify-send` ausgewichen.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use relm4::ComponentSender;
use relm4::adw;
use relm4::gtk::{self, gio, prelude::*};
use tracing::debug;

use crate::app::{ActionMsg, App, AppMsg, JobAction};

/// Ab dieser Exportdauer wird auch bei aktivem Fenster eine Benachrichtigung gesendet.
pub const LONG_EXPORT_THRESHOLD: Duration = Duration::from_secs(10);

/// Feste Benachrichtigungs-ID, damit neuere Exporte ältere Hinweise ersetzen.
pub const EXPORT_NOTIFICATION_ID: &str = "export-completed";

/// Anwendungs-Aktion zum Fokussieren des bestehenden Hauptfensters.
pub const ACTION_PRESENT_WINDOW: &str = "present-window";

/// Anwendungs-Aktion zum Öffnen des zuletzt exportierten Zielordners.
pub const ACTION_OPEN_EXPORTED_FOLDER: &str = "open-exported-folder";

const DEFAULT_XDG_DATA_DIRS: &str = "/usr/local/share:/usr/share";

/// Inhalt einer Export-Abschlussbenachrichtigung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportNotificationContent {
    /// Kurzer Benachrichtigungstitel.
    pub title: String,
    /// Detailzeile mit Dateiname, Zieldauer und Exportlaufzeit.
    pub body: String,
    /// Pfad der erzeugten Ausgabedatei.
    pub output_path: PathBuf,
}

/// Gewählter Auslieferungsweg für Desktop-Benachrichtigungen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationBackend {
    /// Natives `gio::Notification`-API (Portal bzw. `org.gtk.Notifications` / Freedesktop).
    GioApplication,
    /// Asynchroner Fallback via `notify-send` (GNOME ohne installierte `.desktop`-Datei).
    NotifySendFallback,
}

/// Entscheidet, ob nach einem abgeschlossenen Export benachrichtigt werden soll.
///
/// Benachrichtigt wird, wenn das Fenster nicht aktiv ist oder der Export
/// mindestens [`LONG_EXPORT_THRESHOLD`] gedauert hat.
#[must_use]
pub fn should_send_export_notification(window_active: bool, elapsed: Duration) -> bool {
    !window_active || elapsed >= LONG_EXPORT_THRESHOLD
}

/// Formatiert eine Audio-Dauer in Sekunden kompakt für Menschen (`45 s`, `12:34`, `1:05:12`).
#[must_use]
pub fn format_duration_human(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "0 s".to_owned();
    }
    let total = seconds.round() as u64;
    let hours = total / 3600;
    let mins = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else if mins > 0 {
        format!("{mins}:{secs:02}")
    } else {
        format!("{secs} s")
    }
}

/// Formatiert die verstrichene Exportdauer (`< 1 s`, `14 s`, `1 min 12 s`).
#[must_use]
pub fn format_elapsed_human(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    if total == 0 {
        return "< 1 s".to_owned();
    }
    let mins = total / 60;
    let secs = total % 60;
    if mins == 0 {
        format!("{secs} s")
    } else if secs == 0 {
        format!("{mins} min")
    } else {
        format!("{mins} min {secs} s")
    }
}

/// Erstellt Titel und Body der Desktop-Benachrichtigung für eine exportierte MP3-Datei.
#[must_use]
pub fn build_export_notification_content(
    output_path: &Path,
    expected_duration_sec: f64,
    elapsed: Duration,
) -> ExportNotificationContent {
    let filename = output_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("ausgabe.mp3");
    let audio_len = format_duration_human(expected_duration_sec);
    let elapsed_text = format_elapsed_human(elapsed);
    ExportNotificationContent {
        title: "Export abgeschlossen".to_owned(),
        body: format!("{filename} ({audio_len} Audio, in {elapsed_text})"),
        output_path: output_path.to_path_buf(),
    }
}

/// Parst `XDG_DATA_HOME`, `HOME` und `XDG_DATA_DIRS` gemäß XDG-Base-Directory-Spezifikation.
#[must_use]
pub fn parse_xdg_data_dirs(
    xdg_data_home: Option<&str>,
    home: Option<&str>,
    xdg_data_dirs: Option<&str>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home_data) = resolve_xdg_data_home(xdg_data_home, home) {
        dirs.push(home_data);
    }
    let raw_system = xdg_data_dirs
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_XDG_DATA_DIRS);
    for entry in raw_system.split(':').filter(|part| !part.is_empty()) {
        dirs.push(PathBuf::from(entry));
    }
    dirs
}

fn resolve_xdg_data_home(xdg_data_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = xdg_data_home.filter(|value| !value.trim().is_empty()) {
        return Some(PathBuf::from(path));
    }
    home.filter(|value| !value.trim().is_empty())
        .map(|dir| PathBuf::from(dir).join(".local").join("share"))
}

/// Prüft, ob `<dir>/applications/<app_id>.desktop` in einem der XDG-Verzeichnisse existiert.
#[must_use]
pub fn has_desktop_entry_in_dirs(app_id: &str, data_dirs: &[PathBuf]) -> bool {
    let desktop_name = format!("{app_id}.desktop");
    data_dirs
        .iter()
        .any(|dir| dir.join("applications").join(&desktop_name).is_file())
}

/// Erkennt anhand von `XDG_CURRENT_DESKTOP`, ob eine GNOME-Sitzung läuft.
#[must_use]
pub fn is_gnome_desktop(xdg_current_desktop: Option<&str>) -> bool {
    xdg_current_desktop.is_some_and(|value| {
        value
            .split(':')
            .any(|part| part.eq_ignore_ascii_case("GNOME"))
    })
}

/// Wählt das geeignete Benachrichtigungs-Backend für die aktuelle Desktop-Umgebung.
#[must_use]
pub fn select_notification_backend(
    is_sandboxed: bool,
    xdg_current_desktop: Option<&str>,
    has_desktop_entry: bool,
) -> NotificationBackend {
    if is_sandboxed || has_desktop_entry {
        return NotificationBackend::GioApplication;
    }
    if is_gnome_desktop(xdg_current_desktop) {
        return NotificationBackend::NotifySendFallback;
    }
    NotificationBackend::GioApplication
}

/// Registriert Anwendungs-Aktionen und Dock-/Starter-Aktivierung für das Hauptfenster.
pub fn register_desktop_integration(
    app: &gtk::Application,
    window: &adw::ApplicationWindow,
    sender: ComponentSender<App>,
) {
    let present_action = gio::SimpleAction::new(ACTION_PRESENT_WINDOW, None);
    let weak_present = window.downgrade();
    present_action.connect_activate(move |_, _| {
        if let Some(win) = weak_present.upgrade() {
            win.present();
        }
    });
    app.add_action(&present_action);

    let open_folder_action = gio::SimpleAction::new(ACTION_OPEN_EXPORTED_FOLDER, None);
    let weak_folder = window.downgrade();
    open_folder_action.connect_activate(move |_, _| {
        if let Some(win) = weak_folder.upgrade() {
            win.present();
        }
        sender.input(AppMsg::Action(ActionMsg::Job(
            JobAction::OpenLastOutputFolder,
        )));
    });
    app.add_action(&open_folder_action);

    let weak_activate = window.downgrade();
    app.connect_activate(move |_| {
        if let Some(win) = weak_activate.upgrade() {
            win.present();
        }
    });
}

/// Baut eine `gio::Notification` mit App-Icon, Klick-Aktion und „Zielordner öffnen“-Button.
#[must_use]
pub fn build_gio_notification(content: &ExportNotificationContent) -> gio::Notification {
    let notification = gio::Notification::new(&content.title);
    notification.set_body(Some(&content.body));
    let icon = gio::ThemedIcon::new(crate::APP_ID);
    notification.set_icon(&icon);
    notification.set_priority(gio::NotificationPriority::Normal);
    notification.set_default_action(&format!("app.{ACTION_PRESENT_WINDOW}"));
    notification.add_button(
        "Zielordner öffnen",
        &format!("app.{ACTION_OPEN_EXPORTED_FOLDER}"),
    );
    notification
}

/// Sendet die Abschlussbenachrichtigung über das passende Backend (nicht-blockierend).
pub fn send_export_completed_notification(
    app: &gtk::Application,
    content: &ExportNotificationContent,
) {
    match detect_current_backend() {
        NotificationBackend::GioApplication => {
            let notification = build_gio_notification(content);
            app.send_notification(Some(EXPORT_NOTIFICATION_ID), &notification);
        }
        NotificationBackend::NotifySendFallback => {
            let title = content.title.clone();
            let body = content.body.clone();
            spawn_notify_send_fallback(title, body);
        }
    }
}

/// Zieht eine ggf. noch sichtbare Export-Benachrichtigung zurück.
pub fn withdraw_export_notification(app: &gtk::Application) {
    app.withdraw_notification(EXPORT_NOTIFICATION_ID);
}

fn detect_current_backend() -> NotificationBackend {
    let data_home = std::env::var("XDG_DATA_HOME").ok();
    let home = std::env::var("HOME").ok();
    let data_dirs = std::env::var("XDG_DATA_DIRS").ok();
    let parsed_dirs =
        parse_xdg_data_dirs(data_home.as_deref(), home.as_deref(), data_dirs.as_deref());
    let has_entry = has_desktop_entry_in_dirs(crate::APP_ID, &parsed_dirs);
    let current_desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    select_notification_backend(
        is_sandboxed_runtime(),
        current_desktop.as_deref(),
        has_entry,
    )
}

fn is_sandboxed_runtime() -> bool {
    Path::new("/.flatpak-info").exists()
        || env_is_non_empty("FLATPAK_ID")
        || env_is_non_empty("SNAP")
}

fn env_is_non_empty(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

fn spawn_notify_send_fallback(title: String, body: String) {
    relm4::spawn(async move {
        let status = tokio::process::Command::new("notify-send")
            .args([
                "--app-name=merge-tracks",
                "--icon",
                crate::APP_ID,
                "--category=transfer.complete",
                &title,
                &body,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await;
        match status {
            Ok(code) if !code.success() => {
                debug!(%code, "notify-send beendet mit Fehlercode");
            }
            Err(err) => debug!(%err, "notify-send nicht verfügbar"),
            Ok(_) => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn should_send_export_notification_matches_focus_and_duration_rules() {
        assert!(!should_send_export_notification(
            true,
            Duration::from_secs(0)
        ));
        assert!(!should_send_export_notification(
            true,
            Duration::from_secs(9)
        ));
        assert!(should_send_export_notification(
            true,
            Duration::from_secs(10)
        ));
        assert!(should_send_export_notification(
            true,
            Duration::from_secs(120)
        ));
        assert!(should_send_export_notification(
            false,
            Duration::from_secs(0)
        ));
        assert!(should_send_export_notification(
            false,
            Duration::from_secs(3)
        ));
    }

    #[test]
    fn format_duration_and_elapsed_cover_edge_cases() {
        assert_eq!(format_duration_human(-5.0), "0 s");
        assert_eq!(format_duration_human(f64::NAN), "0 s");
        assert_eq!(format_duration_human(45.4), "45 s");
        assert_eq!(format_duration_human(75.0), "1:15");
        assert_eq!(format_duration_human(3912.0), "1:05:12");

        assert_eq!(format_elapsed_human(Duration::from_millis(800)), "< 1 s");
        assert_eq!(format_elapsed_human(Duration::from_secs(14)), "14 s");
        assert_eq!(format_elapsed_human(Duration::from_secs(60)), "1 min");
        assert_eq!(format_elapsed_human(Duration::from_secs(72)), "1 min 12 s");
    }

    #[test]
    fn build_export_notification_content_formats_filename_and_durations() {
        let content = build_export_notification_content(
            Path::new("/tmp/buch/Der Antichrist - Kapitel 58.mp3"),
            312.0,
            Duration::from_secs(18),
        );
        assert_eq!(content.title, "Export abgeschlossen");
        assert_eq!(
            content.body,
            "Der Antichrist - Kapitel 58.mp3 (5:12 Audio, in 18 s)"
        );
        assert_eq!(
            content.output_path,
            PathBuf::from("/tmp/buch/Der Antichrist - Kapitel 58.mp3")
        );
    }

    #[test]
    fn xdg_data_dirs_and_desktop_entry_detection_work_offline() {
        let dir = tempdir().expect("tempdir");
        let apps_dir = dir.path().join("applications");
        fs::create_dir_all(&apps_dir).expect("mkdir");
        let entry = apps_dir.join(format!("{}.desktop", crate::APP_ID));
        fs::write(&entry, "[Desktop Entry]\nName=merge-tracks\n").expect("write desktop");

        let data_home = dir.path().to_str().expect("utf8");
        let parsed = parse_xdg_data_dirs(Some(data_home), Some("/home/test"), Some(""));
        assert_eq!(parsed[0], dir.path());
        assert_eq!(parsed[1], PathBuf::from("/usr/local/share"));
        assert_eq!(parsed[2], PathBuf::from("/usr/share"));
        assert!(has_desktop_entry_in_dirs(crate::APP_ID, &parsed));
        assert!(!has_desktop_entry_in_dirs("other.App", &parsed));

        let fallback_home =
            parse_xdg_data_dirs(None, Some("/home/alice"), Some("/opt/share:/usr/share"));
        assert_eq!(fallback_home[0], PathBuf::from("/home/alice/.local/share"));
        assert_eq!(fallback_home[1], PathBuf::from("/opt/share"));
        assert_eq!(fallback_home[2], PathBuf::from("/usr/share"));
    }

    #[test]
    fn select_notification_backend_picks_expected_delivery_path() {
        assert!(is_gnome_desktop(Some("ubuntu:GNOME")));
        assert!(is_gnome_desktop(Some("gnome")));
        assert!(!is_gnome_desktop(Some("KDE")));
        assert!(!is_gnome_desktop(None));

        assert_eq!(
            select_notification_backend(true, Some("ubuntu:GNOME"), false),
            NotificationBackend::GioApplication
        );
        assert_eq!(
            select_notification_backend(false, Some("ubuntu:GNOME"), true),
            NotificationBackend::GioApplication
        );
        assert_eq!(
            select_notification_backend(false, Some("ubuntu:GNOME"), false),
            NotificationBackend::NotifySendFallback
        );
        assert_eq!(
            select_notification_backend(false, Some("KDE"), false),
            NotificationBackend::GioApplication
        );
    }
}

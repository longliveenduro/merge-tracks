//! Versionsanzeige, Primärmenü (inkl. Log-Ordner), `AdwAboutDialog` und `--version`-Startflag.

use std::path::Path;

use merge_tracks_core::{APP_NAME, VERSION, app_banner};
use relm4::ComponentSender;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gio};

use crate::app::{ActionMsg, App, AppMsg, DialogMsg, JobAction};

/// Name des GUI-Binaries für `--version` / `-V`.
pub const GUI_BIN_NAME: &str = "merge-tracks-gui";

/// Name der Fenster-Aktion für den „Über merge-tracks“-Dialog.
pub const ACTION_ABOUT: &str = "about";

/// Name der Fenster-Aktion für „Log-Ordner öffnen“.
pub const ACTION_OPEN_LOG_FOLDER: &str = "open-log-folder";

/// Entwicklername für den `AdwAboutDialog`.
pub const DEVELOPER_NAME: &str = "Chris Wewerka";

/// Copyright-Hinweis für den `AdwAboutDialog`.
pub const COPYRIGHT: &str = "© 2026 Chris Wewerka";

/// Repository-URL aus `Cargo.toml`.
pub const REPOSITORY_URL: &str = env!("CARGO_PKG_REPOSITORY");

/// URL zum GitHub-Issue-Tracker.
pub const ISSUE_URL: &str = "https://github.com/longliveenduro/merge-tracks/issues";

/// Support-/Hilfe-URL (README auf GitHub).
pub const SUPPORT_URL: &str = "https://github.com/longliveenduro/merge-tracks#readme";

/// Kurzbeschreibung der Anwendung für den `AdwAboutDialog`.
pub const APP_SUMMARY: &str = "Führt einzelne Hörbuch-MP3-Dateien (track{i}.mp3) kontextsensibel zu einem fertigen Kapitel-Track zusammen – inklusive natürlicher Pausen, Cover-Art und ID3v2.3-Metadaten.";

/// Ergebnis der frühen Kommandozeilen-Auswertung vor GTK-Initialisierung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuiStartupAction {
    /// Regulären GUI-Start (inkl. GTK-Optionen wie `--help`) fortsetzen.
    RunGui,
    /// Versionszeile auf `stdout` ausgeben und Prozess mit Exit-Code `0` beenden.
    PrintVersion(String),
}

/// Lokale Laufzeit- und Plattforminformationen für den Bereich „Systeminformationen“.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AboutDebugInfo {
    /// Paketversion aus `Cargo.toml`.
    pub app_version: String,
    /// Eindeutige Application-ID.
    pub app_id: String,
    /// Verwendete GTK4-Laufzeitversion.
    pub gtk_version: String,
    /// Verwendete Libadwaita-Laufzeitversion.
    pub libadwaita_version: String,
    /// Betriebssystem (`std::env::consts::OS`).
    pub os: String,
    /// CPU-Architektur (`std::env::consts::ARCH`).
    pub arch: String,
    /// Sitzungstyp (`XDG_SESSION_TYPE`, z. B. `wayland`).
    pub session_type: Option<String>,
    /// Desktop-Umgebung (`XDG_CURRENT_DESKTOP`, z. B. `ubuntu:GNOME`).
    pub current_desktop: Option<String>,
    /// Erkannte Sandbox-Umgebung (z. B. `Flatpak`, `Snap`).
    pub sandbox: Option<String>,
}

/// Liefert die einzeilige Versionsausgabe für `merge-tracks-gui --version` / `-V`.
#[must_use]
pub fn gui_version_line() -> String {
    format!("{GUI_BIN_NAME} {VERSION}")
}

/// Liefert das sichtbare Versionslabel für die dezente Fußzeile im Hauptfenster.
#[must_use]
pub fn footer_version_label() -> String {
    app_banner()
}

/// Wertet Kommandozeilenargumente vor GTK-/Wayland-/D-Bus-Initialisierung aus.
///
/// `--help` und `-h` haben Vorrang vor `--version`/`-V`, damit GTK die reguläre
/// Hilfe ausgibt. Argumente nach `--` werden ignoriert.
#[must_use]
pub fn parse_startup_action<I, S>(args: I) -> GuiStartupAction
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut wants_version = false;
    for arg in args {
        match arg.as_ref() {
            "--" => break,
            "-h" | "--help" => return GuiStartupAction::RunGui,
            "-V" | "--version" => wants_version = true,
            _ => {}
        }
    }
    if wants_version {
        GuiStartupAction::PrintVersion(gui_version_line())
    } else {
        GuiStartupAction::RunGui
    }
}

/// Erkennt eine Flatpak- oder Snap-Sandbox anhand von Markerdatei und Umgebung.
#[must_use]
pub fn detect_sandbox(
    has_flatpak_info: bool,
    flatpak_id: Option<&str>,
    snap: Option<&str>,
) -> Option<String> {
    if let Some(id) = non_empty(flatpak_id) {
        return Some(format!("Flatpak ({id})"));
    }
    if has_flatpak_info {
        return Some("Flatpak".to_owned());
    }
    if non_empty(snap).is_some() {
        return Some("Snap".to_owned());
    }
    None
}

/// Formatiert die gesammelten Debug- und Systeminformationen deterministisch.
#[must_use]
pub fn format_debug_info(info: &AboutDebugInfo) -> String {
    let app_version = or_unknown(&info.app_version);
    let app_id = or_unknown(&info.app_id);
    let os = or_unknown(&info.os);
    let arch = or_unknown(&info.arch);
    let gtk_version = or_unknown(&info.gtk_version);
    let libadwaita_version = or_unknown(&info.libadwaita_version);
    let session = format_session(
        info.session_type.as_deref(),
        info.current_desktop.as_deref(),
    );
    let sandbox = non_empty(info.sandbox.as_deref()).unwrap_or("keine");
    format!(
        "Anwendung: {APP_NAME} {app_version} ({app_id})\n\
         Plattform: {os} ({arch})\n\
         GTK: {gtk_version}\n\
         Libadwaita: {libadwaita_version}\n\
         Sitzung: {session}\n\
         Sandbox: {sandbox}"
    )
}

/// Sammelt die lokalen Laufzeit- und Plattforminformationen ohne Netzwerkzugriff.
#[must_use]
pub fn collect_runtime_debug_info() -> AboutDebugInfo {
    let gtk_version = format!(
        "{}.{}.{}",
        gtk::major_version(),
        gtk::minor_version(),
        gtk::micro_version()
    );
    let libadwaita_version = format!(
        "{}.{}.{}",
        adw::major_version(),
        adw::minor_version(),
        adw::micro_version()
    );
    let flatpak_id = read_env_opt("FLATPAK_ID");
    let snap = read_env_opt("SNAP");
    let sandbox = detect_sandbox(
        Path::new("/.flatpak-info").exists(),
        flatpak_id.as_deref(),
        snap.as_deref(),
    );
    AboutDebugInfo {
        app_version: VERSION.to_owned(),
        app_id: crate::APP_ID.to_owned(),
        gtk_version,
        libadwaita_version,
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        session_type: read_env_opt("XDG_SESSION_TYPE"),
        current_desktop: read_env_opt("XDG_CURRENT_DESKTOP"),
        sandbox,
    }
}

/// Erstellt das GNOME-Primärmenü (`☰`) mit „Log-Ordner öffnen“ und „Über merge-tracks“.
#[must_use]
pub fn build_primary_menu() -> gio::Menu {
    let menu = gio::Menu::new();
    menu.append(
        Some("Log-Ordner öffnen"),
        Some(&format!("win.{ACTION_OPEN_LOG_FOLDER}")),
    );
    menu.append(
        Some("Über merge-tracks"),
        Some(&format!("win.{ACTION_ABOUT}")),
    );
    menu
}

/// Erstellt den Primärmenü-Button (`open-menu-symbolic`, über `F10` erreichbar).
#[must_use]
pub fn build_primary_menu_button() -> gtk::MenuButton {
    let menu = build_primary_menu();
    gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("Hauptmenü")
        .primary(true)
        .menu_model(&menu)
        .build()
}

/// Erstellt die dezente, klickbare Versions-Fußzeile für die `ToolbarView`-Bottom-Bar.
#[must_use]
pub fn build_version_footer(sender: &ComponentSender<App>) -> gtk::Box {
    let bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .css_classes(["version-footer"])
        .build();
    let button = gtk::Button::builder()
        .label(footer_version_label())
        .halign(gtk::Align::End)
        .hexpand(true)
        .tooltip_text("Über merge-tracks anzeigen")
        .css_classes(["flat", "dim-label", "caption", "version-footer-button"])
        .build();
    let tx = sender.clone();
    button.connect_clicked(move |_| {
        tx.input(AppMsg::Dialog(DialogMsg::About));
    });
    bar.append(&button);
    bar
}

/// Registriert die Fenster-Aktionen `win.open-log-folder` und `win.about`.
pub fn register_window_actions(window: &adw::ApplicationWindow, sender: ComponentSender<App>) {
    add_window_action(window, ACTION_OPEN_LOG_FOLDER, &sender, || {
        AppMsg::Action(ActionMsg::Job(JobAction::OpenLogFolder))
    });
    add_window_action(window, ACTION_ABOUT, &sender, || {
        AppMsg::Dialog(DialogMsg::About)
    });
}

fn add_window_action(
    window: &adw::ApplicationWindow,
    name: &str,
    sender: &ComponentSender<App>,
    message: fn() -> AppMsg,
) {
    let action = gio::SimpleAction::new(name, None);
    let sender = sender.clone();
    action.connect_activate(move |_, _| sender.input(message()));
    window.add_action(&action);
}

/// Zeigt den nativen `AdwAboutDialog` mit Version, Lizenz, Links und Debug-Infos an.
pub fn show_about_dialog(parent: &adw::ApplicationWindow) {
    let debug_info = format_debug_info(&collect_runtime_debug_info());
    let dialog = adw::AboutDialog::builder()
        .application_name(APP_NAME)
        .application_icon(crate::APP_ID)
        .version(VERSION)
        .developer_name(DEVELOPER_NAME)
        .developers([DEVELOPER_NAME])
        .copyright(COPYRIGHT)
        .license_type(gtk::License::MitX11)
        .comments(APP_SUMMARY)
        .website(REPOSITORY_URL)
        .issue_url(ISSUE_URL)
        .support_url(SUPPORT_URL)
        .debug_info(debug_info)
        .debug_info_filename("merge-tracks-debug-info.txt")
        .build();
    dialog.present(Some(parent));
}

fn format_session(session_type: Option<&str>, current_desktop: Option<&str>) -> String {
    match (non_empty(session_type), non_empty(current_desktop)) {
        (Some(session), Some(desktop)) => format!("{session} ({desktop})"),
        (Some(session), None) => session.to_owned(),
        (None, Some(desktop)) => desktop.to_owned(),
        (None, None) => "unbekannt".to_owned(),
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn or_unknown(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        "unbekannt"
    } else {
        trimmed
    }
}

fn read_env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_startup_action_handles_version_help_separator_and_passthrough() {
        let expected = GuiStartupAction::PrintVersion(gui_version_line());
        assert_eq!(parse_startup_action(["--version"]), expected);
        assert_eq!(parse_startup_action(["-V"]), expected);
        assert_eq!(
            parse_startup_action(["--gapplication-service", "-V"]),
            expected
        );
        assert_eq!(
            parse_startup_action(["--version", "--help"]),
            GuiStartupAction::RunGui
        );
        assert_eq!(
            parse_startup_action(["-h", "--version"]),
            GuiStartupAction::RunGui
        );
        assert_eq!(
            parse_startup_action(["--", "--version"]),
            GuiStartupAction::RunGui
        );
        assert_eq!(parse_startup_action(["--", "-V"]), GuiStartupAction::RunGui);
        assert_eq!(
            parse_startup_action([] as [&str; 0]),
            GuiStartupAction::RunGui
        );
        assert_eq!(
            parse_startup_action(["--gapplication-service"]),
            GuiStartupAction::RunGui
        );
    }

    #[test]
    fn version_labels_and_metadata_match_workspace_package() {
        assert_eq!(gui_version_line(), format!("merge-tracks-gui {VERSION}"));
        assert_eq!(footer_version_label(), format!("merge-tracks v{VERSION}"));
        assert_eq!(ACTION_ABOUT, "about");
        assert_eq!(DEVELOPER_NAME, "Chris Wewerka");
        assert!(COPYRIGHT.contains("2026"));
        assert!(REPOSITORY_URL.starts_with("https://github.com/"));
        assert!(ISSUE_URL.ends_with("/issues"));
        assert!(SUPPORT_URL.ends_with("#readme"));
    }

    #[test]
    fn primary_menu_offers_log_folder_before_about() {
        let menu = build_primary_menu();
        let action = |index| {
            menu.item_attribute_value(index, gio::MENU_ATTRIBUTE_ACTION, None)
                .and_then(|value| value.get::<String>())
        };
        assert_eq!(menu.n_items(), 2);
        assert_eq!(action(0).as_deref(), Some("win.open-log-folder"));
        assert_eq!(action(1).as_deref(), Some("win.about"));
    }

    #[test]
    fn detect_sandbox_identifies_flatpak_snap_and_native() {
        assert_eq!(detect_sandbox(false, None, None), None);
        assert_eq!(detect_sandbox(false, Some("  "), Some("")), None);
        assert_eq!(
            detect_sandbox(true, Some("io.github.longliveenduro.mergetracks"), None),
            Some("Flatpak (io.github.longliveenduro.mergetracks)".to_owned())
        );
        assert_eq!(detect_sandbox(true, None, None), Some("Flatpak".to_owned()));
        assert_eq!(
            detect_sandbox(false, None, Some("/snap/merge-tracks/1")),
            Some("Snap".to_owned())
        );
    }

    #[test]
    fn format_debug_info_formats_all_fields_and_fallbacks() {
        let full = AboutDebugInfo {
            app_version: "0.2.1".to_owned(),
            app_id: "io.github.longliveenduro.mergetracks".to_owned(),
            gtk_version: "4.22.4".to_owned(),
            libadwaita_version: "1.9.1".to_owned(),
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            session_type: Some("wayland".to_owned()),
            current_desktop: Some("ubuntu:GNOME".to_owned()),
            sandbox: Some("Flatpak".to_owned()),
        };
        assert_eq!(
            format_debug_info(&full),
            "Anwendung: merge-tracks 0.2.1 (io.github.longliveenduro.mergetracks)\n\
             Plattform: linux (x86_64)\n\
             GTK: 4.22.4\n\
             Libadwaita: 1.9.1\n\
             Sitzung: wayland (ubuntu:GNOME)\n\
             Sandbox: Flatpak"
        );

        let sparse = AboutDebugInfo {
            app_version: String::new(),
            app_id: " ".to_owned(),
            gtk_version: String::new(),
            libadwaita_version: String::new(),
            os: String::new(),
            arch: String::new(),
            session_type: Some("wayland".to_owned()),
            current_desktop: None,
            sandbox: None,
        };
        let formatted = format_debug_info(&sparse);
        assert!(formatted.contains("Anwendung: merge-tracks unbekannt (unbekannt)"));
        assert!(formatted.contains("Plattform: unbekannt (unbekannt)"));
        assert!(formatted.contains("GTK: unbekannt"));
        assert!(formatted.contains("Libadwaita: unbekannt"));
        assert!(formatted.contains("Sitzung: wayland\n"));
        assert!(formatted.contains("Sandbox: keine"));

        let no_session = AboutDebugInfo {
            session_type: None,
            current_desktop: Some("  ".to_owned()),
            ..sparse
        };
        assert!(format_debug_info(&no_session).contains("Sitzung: unbekannt\n"));
    }
}

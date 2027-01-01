//! Native Ubuntu-26.04-Wayland-GUI für `merge-tracks` (GTK4 + Libadwaita + Relm4).

mod about;
mod app;
mod audio_preview;
mod dialogs;
mod google_oauth_state;
mod google_oauth_ui;
mod input_memory;
mod notifications;
mod review_state;
mod review_ui;
mod state;
mod ui_sections;
mod worker;

use merge_tracks_core::{console_log_filter, log_file_layer, start_log_session};
use relm4::RelmApp;
use relm4::gtk::{glib, prelude::ApplicationExt};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

/// Eindeutige Application-ID für Wayland/GNOME-Desktop-Integration.
pub const APP_ID: &str = "io.github.longliveenduro.mergetracks";

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("merge_tracks_gui=info,merge_tracks_core=info"));
    let console = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(console_log_filter(filter));
    let _ = tracing_subscriber::registry()
        .with(console)
        .with(log_file_layer())
        .try_init();
    start_log_session(about::GUI_BIN_NAME);
}

fn main() {
    if let about::GuiStartupAction::PrintVersion(line) =
        about::parse_startup_action(std::env::args().skip(1))
    {
        println!("{line}");
        return;
    }
    init_tracing();
    relm4::gtk::glib::set_application_name("merge-tracks");
    let app = RelmApp::new(APP_ID);
    relm4::main_application().add_main_option(
        "version",
        glib::Char::from(b'V'),
        glib::OptionFlags::NONE,
        glib::OptionArg::None,
        "Versionsnummer anzeigen und beenden",
        None,
    );
    app.run::<app::App>(());
}

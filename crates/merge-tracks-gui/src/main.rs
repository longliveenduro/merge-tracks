//! Native Ubuntu-26.04-Wayland-GUI für `merge-tracks` (GTK4 + Libadwaita + Relm4).

mod app;
mod audio_preview;
mod dialogs;
mod input_memory;
mod notifications;
mod review_state;
mod review_ui;
mod state;
mod ui_sections;
mod worker;

use relm4::RelmApp;
use tracing_subscriber::EnvFilter;

/// Eindeutige Application-ID für Wayland/GNOME-Desktop-Integration.
pub const APP_ID: &str = "io.github.longliveenduro.MergeTracks";

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("merge_tracks_gui=info,merge_tracks_core=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn main() {
    init_tracing();
    relm4::gtk::glib::set_application_name("merge-tracks");
    let app = RelmApp::new(APP_ID);
    app.run::<app::App>(());
}

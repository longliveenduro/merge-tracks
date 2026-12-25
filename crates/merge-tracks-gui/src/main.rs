//! Minimal-Stub für die native Ubuntu-26.04-Wayland-GUI (`merge-tracks-gui`).
//!
//! Dieser Stub benötigt im Basis-Build bewusst keine `libgtk-4-dev`-Abhängigkeiten.
//! Die Implementierung mit GTK4, Libadwaita und Relm4 folgt ab Milestone M5 (Issue #13).

fn startup_notice() -> String {
    format!(
        "{} GUI – Stub (GTK4/Libadwaita/Relm4 folgt ab Milestone M5).",
        merge_tracks_core::app_banner()
    )
}

fn main() {
    println!("{}", startup_notice());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_notice_contains_app_banner() {
        let notice = startup_notice();
        assert!(notice.contains(&merge_tracks_core::app_banner()));
        assert!(notice.contains("M5"));
    }
}

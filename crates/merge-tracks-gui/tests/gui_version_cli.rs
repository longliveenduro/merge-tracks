//! Headless-Subprozess-Integrationstests für `merge-tracks-gui --version` und `-V`.

use std::process::Command;

use merge_tracks_core::VERSION;

fn headless_gui_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_merge-tracks-gui"));
    cmd.env_remove("DISPLAY");
    cmd.env_remove("WAYLAND_DISPLAY");
    cmd.env(
        "DBUS_SESSION_BUS_ADDRESS",
        "unix:path=/nonexistent/merge-tracks-no-dbus",
    );
    cmd
}

#[test]
fn version_flag_prints_gui_name_and_version_without_display() {
    let expected = format!("merge-tracks-gui {VERSION}\n");
    for flag in ["--version", "-V"] {
        let output = headless_gui_cmd()
            .arg(flag)
            .output()
            .expect("merge-tracks-gui binary must be runnable");
        assert!(
            output.status.success(),
            "flag {flag} failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        assert!(
            output.stderr.is_empty(),
            "unexpected stderr for {flag}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

//! Subprozess-Integrationstests für das kompilierte `merge-tracks`-CLI-Binary.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use merge_tracks_core::{
    AudioMetadata, BetweenTrackPause, Confidence, EncodingProfile, InternalSplit, MergePlan,
    TrackInfo, save_merge_plan,
};

fn cli_cmd(home_dir: &Path, xdg_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_merge-tracks"));
    cmd.env("HOME", home_dir);
    cmd.env("XDG_CONFIG_HOME", xdg_dir);
    cmd.env("XDG_RUNTIME_DIR", xdg_dir);
    cmd.env("XDG_DATA_HOME", xdg_dir);
    // Logfile und Zustand landen so unterhalb des temporären `HOME`.
    cmd.env_remove("XDG_STATE_HOME");
    cmd.env(
        "DBUS_SESSION_BUS_ADDRESS",
        "unix:path=/nonexistent/merge-tracks-no-dbus",
    );
    cmd.env_remove("GEMINI_API_KEY");
    cmd.env_remove("RUST_LOG");
    cmd.env_remove("SNAP");
    cmd.env_remove("SNAP_NAME");
    cmd.env_remove("FLATPAK_ID");
    cmd
}

fn generate_sine_mp3(path: &Path, duration_sec: f64) {
    let src = format!("sine=frequency=440:sample_rate=44100:duration={duration_sec}");
    let out = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &src,
            "-af",
            "aformat=channel_layouts=stereo",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
            path.to_str().expect("utf-8"),
        ])
        .output()
        .expect("ffmpeg must be runnable");
    assert!(out.status.success(), "ffmpeg failed: {:?}", out.stderr);
}

fn generate_cover(path: &Path) {
    let out = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=16x16:d=1",
            "-frames:v",
            "1",
            path.to_str().expect("utf-8"),
        ])
        .output()
        .expect("ffmpeg must be runnable");
    assert!(
        out.status.success(),
        "ffmpeg cover failed: {:?}",
        out.stderr
    );
}

fn ffprobe_json(path: &Path) -> serde_json::Value {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            path.to_str().expect("utf-8"),
        ])
        .output()
        .expect("ffprobe must be runnable");
    assert!(out.status.success());
    serde_json::from_slice(&out.stdout).expect("valid ffprobe json")
}

fn build_fixture_plan(dir: &Path) -> MergePlan {
    let t1 = dir.join("track1.mp3");
    let t2 = dir.join("track2.mp3");
    let cover = dir.join("cover.png");
    generate_sine_mp3(&t1, 2.0);
    generate_sine_mp3(&t2, 1.5);
    generate_cover(&cover);

    let mut plan = MergePlan::new(
        vec![
            TrackInfo {
                index: 1,
                path: t1,
                duration_sec: 2.0,
                sample_rate: 44_100,
                channel_layout: "stereo".to_owned(),
                codec: Some("mp3".to_owned()),
                bitrate_bps: Some(192_000),
                silence_intervals: Vec::new(),
            },
            TrackInfo {
                index: 2,
                path: t2,
                duration_sec: 1.5,
                sample_rate: 44_100,
                channel_layout: "stereo".to_owned(),
                codec: Some("mp3".to_owned()),
                bitrate_bps: Some(192_000),
                silence_intervals: Vec::new(),
            },
        ],
        AudioMetadata {
            title: "Kapitel 58".to_owned(),
            album: "Der Antichrist".to_owned(),
            artist: "Friedrich Nietzsche".to_owned(),
            album_artist: "Friedrich Nietzsche".to_owned(),
            description: "Der Antichrist - Kapitel 58".to_owned(),
            track_number: Some(59),
            output_filename: "Kapitel 58.mp3".to_owned(),
        },
        EncodingProfile {
            cover_path: Some(cover),
            ..EncodingProfile::default()
        },
    );
    plan.between_track_pauses.push(BetweenTrackPause {
        after_track_index: 1,
        duration_sec: 1.0,
        reason: "Pause".to_owned(),
    });
    plan.internal_splits.push(InternalSplit {
        track_index: 1,
        llm_timestamp_sec: 1.0,
        snapped_timestamp_sec: 1.0,
        pause_duration_sec: 0.5,
        anchor_before: "Vor.".to_owned(),
        anchor_after: "Nach.".to_owned(),
        reason: "Split".to_owned(),
        confidence: Confidence::High,
        warning: None,
    });
    plan
}

fn stdout_str(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_str(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn help_lists_all_required_flags() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let output = cli_cmd(tmp.path(), tmp.path())
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(output.status.success());
    let text = stdout_str(&output);
    for flag in [
        "--dir",
        "--doc",
        "--transcript-file",
        "--prompt",
        "--prompt-file",
        "--cover",
        "--output",
        "--overwrite",
        "--auto",
        "--dry-run",
        "--review",
        "--export-plan",
        "--from-plan",
        "--model",
        "--verbose",
    ] {
        assert!(text.contains(flag), "missing flag {flag} in --help output");
    }
}

#[test]
fn version_flag_prints_app_name_and_workspace_version() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let expected = format!("merge-tracks {}\n", merge_tracks_core::VERSION);
    for flag in ["--version", "-V"] {
        let output = cli_cmd(tmp.path(), tmp.path())
            .arg(flag)
            .output()
            .expect("run version flag");
        assert!(
            output.status.success(),
            "flag {flag} failed: stderr={}",
            stderr_str(&output)
        );
        assert_eq!(stdout_str(&output), expected);
        assert!(
            output.stderr.is_empty(),
            "unexpected stderr for {flag}: {}",
            stderr_str(&output)
        );
    }
}

fn assert_exported_chapter58_mp3(output_mp3: &Path) {
    let probe = ffprobe_json(output_mp3);
    let duration: f64 = probe["format"]["duration"]
        .as_str()
        .expect("duration")
        .parse()
        .expect("f64");
    assert!(
        (duration - 5.0).abs() < 0.35,
        "unexpected duration: {duration}"
    );
    assert_eq!(probe["format"]["tags"]["track"], "59");
    assert_eq!(probe["format"]["tags"]["title"], "Kapitel 58");
    let has_cover = probe["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .any(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] == 1);
    assert!(has_cover, "expected attached cover");
}

#[test]
fn from_plan_dry_run_and_export_and_overwrite_protection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let audio_dir = tmp.path().join("audio");
    fs::create_dir_all(&audio_dir).expect("mkdir audio");

    let plan = build_fixture_plan(&audio_dir);
    let plan_path = tmp.path().join("plan.json");
    save_merge_plan(&plan, &plan_path).expect("save plan");
    let output_mp3 = tmp.path().join("out.mp3");

    // 1. Dry-run ohne Schreibzugriff.
    let dry = cli_cmd(&home, &xdg)
        .args([
            "--from-plan",
            plan_path.to_str().expect("utf-8"),
            "--output",
            output_mp3.to_str().expect("utf-8"),
            "--dry-run",
        ])
        .output()
        .expect("run dry-run");
    assert!(dry.status.success(), "stderr: {}", stderr_str(&dry));
    assert!(stdout_str(&dry).contains("ffmpeg"));
    assert!(!output_mp3.exists());

    // 2. Deterministischer Export ohne GEMINI_API_KEY.
    let export = cli_cmd(&home, &xdg)
        .args([
            "--from-plan",
            plan_path.to_str().expect("utf-8"),
            "--output",
            output_mp3.to_str().expect("utf-8"),
        ])
        .output()
        .expect("run from-plan export");
    assert!(export.status.success(), "stderr: {}", stderr_str(&export));
    assert!(output_mp3.is_file());
    assert_exported_chapter58_mp3(&output_mp3);

    // 3. Überschreibschutz ohne --overwrite.
    let blocked = cli_cmd(&home, &xdg)
        .args([
            "--from-plan",
            plan_path.to_str().expect("utf-8"),
            "--output",
            output_mp3.to_str().expect("utf-8"),
        ])
        .output()
        .expect("run overwrite blocked");
    assert!(!blocked.status.success());
    assert!(stderr_str(&blocked).contains("--overwrite"));

    // 4. Mit --overwrite funktioniert der Export erneut.
    let overwritten = cli_cmd(&home, &xdg)
        .args([
            "--from-plan",
            plan_path.to_str().expect("utf-8"),
            "--output",
            output_mp3.to_str().expect("utf-8"),
            "--overwrite",
        ])
        .output()
        .expect("run overwrite allowed");
    assert!(
        overwritten.status.success(),
        "stderr: {}",
        stderr_str(&overwritten)
    );
}

#[test]
fn from_plan_review_with_non_tty_stdin_reports_clear_hint() {
    use std::process::Stdio;

    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let audio_dir = tmp.path().join("audio");
    fs::create_dir_all(&audio_dir).expect("mkdir audio");

    let plan = build_fixture_plan(&audio_dir);
    let plan_path = tmp.path().join("plan.json");
    save_merge_plan(&plan, &plan_path).expect("save plan");
    let output_mp3 = tmp.path().join("reviewed-non-tty.mp3");

    let out = cli_cmd(&home, &xdg)
        .args([
            "--from-plan",
            plan_path.to_str().expect("utf-8"),
            "--review",
            "--output",
            output_mp3.to_str().expect("utf-8"),
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run --from-plan --review with non-tty stdin");
    assert!(!out.status.success());
    let stdout = stdout_str(&out);
    let stderr = stderr_str(&out);
    assert!(stdout.contains("Merge-Plan (Review)"));
    assert!(stdout.contains("ffmpeg"));
    assert!(stderr.contains("--auto"));
    assert!(stderr.contains("--dry-run"));
    assert!(!output_mp3.exists());
}

#[test]
fn missing_api_key_and_conflicting_flags_report_clear_errors() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");

    let missing_key = cli_cmd(&home, &xdg)
        .args(["--dir", tmp.path().to_str().expect("utf-8"), "--dry-run"])
        .output()
        .expect("run missing key");
    assert!(!missing_key.status.success());
    assert!(stderr_str(&missing_key).contains("GEMINI_API_KEY"));

    let conflict = cli_cmd(&home, &xdg)
        .args([
            "--dir",
            tmp.path().to_str().expect("utf-8"),
            "--auto",
            "--dry-run",
        ])
        .output()
        .expect("run conflict");
    assert!(!conflict.status.success());
    assert!(stderr_str(&conflict).contains("--auto"));
}

#[test]
fn api_key_status_and_non_tty_set_behave_cleanly_without_dbus() {
    use std::process::Stdio;

    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");

    let status = cli_cmd(&home, &xdg)
        .args(["api-key", "status"])
        .output()
        .expect("run api-key status");
    assert!(status.status.success(), "stderr: {}", stderr_str(&status));
    let status_out = stdout_str(&status);
    assert!(status_out.contains("GEMINI_API_KEY: nicht gesetzt"));
    assert!(status_out.contains("nicht verfügbar"));

    let set_non_tty = cli_cmd(&home, &xdg)
        .args(["api-key", "set"])
        .stdin(Stdio::null())
        .output()
        .expect("run api-key set non-tty");
    assert!(!set_non_tty.status.success());
    assert!(stderr_str(&set_non_tty).contains("--stdin"));
}

#[test]
fn google_auth_help_status_and_login_behave_cleanly_without_dbus() {
    use std::process::Stdio;

    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");

    let help = cli_cmd(&home, &xdg)
        .args(["google-auth", "--help"])
        .output()
        .expect("run google-auth --help");
    assert!(help.status.success(), "stderr: {}", stderr_str(&help));
    let help_out = stdout_str(&help);
    for cmd in ["login", "status", "logout"] {
        assert!(help_out.contains(cmd), "missing {cmd} in help");
    }

    let login_help = cli_cmd(&home, &xdg)
        .args(["google-auth", "login", "--help"])
        .output()
        .expect("run google-auth login --help");
    assert!(
        login_help.status.success(),
        "stderr: {}",
        stderr_str(&login_help)
    );
    let login_help_out = stdout_str(&login_help);
    for token in ["--scope", "drive.readonly", "documents.readonly"] {
        assert!(
            login_help_out.contains(token),
            "missing {token} in login --help"
        );
    }

    let status = cli_cmd(&home, &xdg)
        .args(["google-auth", "status"])
        .env_remove("MERGE_TRACKS_GOOGLE_CLIENT_ID")
        .env_remove("MERGE_TRACKS_GOOGLE_CLIENT_SECRET")
        .output()
        .expect("run google-auth status");
    assert!(status.status.success(), "stderr: {}", stderr_str(&status));
    let status_out = stdout_str(&status);
    assert!(status_out.contains("MERGE_TRACKS_GOOGLE_CLIENT_ID: nicht gesetzt"));
    assert!(status_out.contains("nicht verfügbar"));

    let login = cli_cmd(&home, &xdg)
        .args(["google-auth", "login", "--no-browser"])
        .env_remove("MERGE_TRACKS_GOOGLE_CLIENT_ID")
        .env_remove("MERGE_TRACKS_GOOGLE_CLIENT_SECRET")
        .stdin(Stdio::null())
        .output()
        .expect("run google-auth login without dbus");
    assert!(!login.status.success());
    let login_err = stderr_str(&login);
    assert!(login_err.contains("System-Keyring"));
    assert!(login_err.contains("lokale .txt-/.md-Datei"));
}

#[test]
fn failures_are_written_to_the_logfile_without_secrets() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Zur Laufzeit zusammengesetzt, damit Secret-Scanner nicht anschlagen.
    let auth_key = format!("AQ.Ab{}", "k".repeat(40));
    let env_key = "eigenes-format-0123456789";
    let missing_plan = dir.path().join(format!("{auth_key}_{env_key}.json"));

    let output = cli_cmd(dir.path(), dir.path())
        .env("GEMINI_API_KEY", env_key)
        .arg("--from-plan")
        .arg(&missing_plan)
        .output()
        .expect("spawn");
    assert!(!output.status.success());

    let log_path = dir
        .path()
        .join(".local/state/merge-tracks/logs/merge-tracks.log");
    let log = fs::read_to_string(log_path).expect("logfile");
    assert!(log.contains("Programmstart"), "{log}");
    assert!(
        log.contains("ERROR merge_tracks::logfile: Abbruch"),
        "{log}"
    );
    assert!(log.contains("[REDACTED]"), "{log}");
    assert!(!log.contains(&auth_key) && !log.contains(env_key), "{log}");

    // Reine Logfile-Einträge erscheinen nicht zusätzlich auf der Konsole.
    let stderr = stderr_str(&output);
    assert!(!stderr.contains("Programmstart"), "{stderr}");
    assert!(!stderr.contains("merge_tracks::logfile"), "{stderr}");
}

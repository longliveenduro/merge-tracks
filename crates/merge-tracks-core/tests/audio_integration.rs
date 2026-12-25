//! Integrationstests für `merge_tracks_core::audio` mit synthetischen `ffmpeg`-Testdateien.

use std::path::Path;
use std::process::Stdio;

use merge_tracks_core::config::{EncodingConfig, SilenceConfig};
use merge_tracks_core::{
    AudioMetadata, EncodingProfile, MergePlan, check_audio_tools, detect_silence_with_duration,
    discover_directory, inspect_tracks, probe_audio,
};
use tokio::process::Command;

const TOLERANCE_SEC: f64 = 0.15;

async fn run_ffmpeg(args: &[&str]) {
    let output = Command::new("ffmpeg")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("ffmpeg must be installed and runnable");
    assert!(
        output.status.success(),
        "ffmpeg failed ({:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_close(actual: f64, expected: f64, tolerance: f64, label: &str) {
    let diff = (actual - expected).abs();
    assert!(
        diff <= tolerance,
        "{label}: erwartet {expected:.3} s ± {tolerance:.3} s, erhalten {actual:.3} s (Diff {diff:.3} s)"
    );
}

async fn generate_mp3_with_silences(output_path: &Path) {
    let filter = concat!(
        "sine=f=440:r=44100:d=1.0,aformat=channel_layouts=stereo[a];",
        "anullsrc=r=44100:cl=stereo:d=1.2[s1];",
        "sine=f=660:r=44100:d=1.0,aformat=channel_layouts=stereo[b];",
        "anullsrc=r=44100:cl=stereo:d=0.8[s2];",
        "[a][s1][b][s2]concat=n=4:v=0:a=1[out]"
    );
    let out_str = output_path.to_str().expect("utf-8 temp path");
    run_ffmpeg(&[
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=44100:cl=stereo:d=0.1",
        "-filter_complex",
        filter,
        "-map",
        "[out]",
        "-metadata",
        "title=Kapitel 58",
        "-metadata",
        "artist=Friedrich Nietzsche",
        "-metadata",
        "album=Der Antichrist",
        "-metadata",
        "track=59",
        "-c:a",
        "libmp3lame",
        "-b:a",
        "192k",
        "-id3v2_version",
        "3",
        out_str,
    ])
    .await;
}

async fn generate_mono_mp3(output_path: &Path) {
    let out_str = output_path.to_str().expect("utf-8 temp path");
    run_ffmpeg(&[
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=520:sample_rate=22050:duration=1.2",
        "-c:a",
        "libmp3lame",
        "-b:a",
        "128k",
        out_str,
    ])
    .await;
}

#[tokio::test]
async fn check_audio_tools_succeeds_with_system_ffmpeg() {
    let info = check_audio_tools()
        .await
        .expect("system ffmpeg, ffprobe, and libmp3lame should be available");
    assert!(info.has_libmp3lame);
    assert!(info.ffmpeg_version.to_ascii_lowercase().contains("ffmpeg"));
    assert!(
        info.ffprobe_version
            .to_ascii_lowercase()
            .contains("ffprobe")
    );
}

#[tokio::test]
async fn probe_and_silencedetect_detect_tags_and_trailing_silence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mp3_path = dir.path().join("track1.mp3");
    generate_mp3_with_silences(&mp3_path).await;

    let probe = probe_audio(&mp3_path).await.expect("probe should succeed");
    assert_eq!(probe.codec, "mp3");
    assert_eq!(probe.sample_rate, 44_100);
    assert_eq!(probe.channels, 2);
    assert_eq!(probe.channel_layout, "stereo");
    assert_eq!(probe.bitrate_bps, Some(192_000));
    assert_close(probe.duration_sec, 4.0, TOLERANCE_SEC, "Gesamtdauer");
    assert_eq!(probe.tag("title"), Some("Kapitel 58"));
    assert_eq!(probe.tag("artist"), Some("Friedrich Nietzsche"));
    assert_eq!(probe.tag("album"), Some("Der Antichrist"));
    assert_eq!(probe.tag("track"), Some("59"));

    let intervals = detect_silence_with_duration(
        &mp3_path,
        &SilenceConfig::default(),
        Some(probe.duration_sec),
    )
    .await
    .expect("silencedetect should succeed");
    assert_eq!(
        intervals.len(),
        2,
        "erwartet 2 Stille-Intervalle, erhalten: {intervals:?}"
    );
    for interval in &intervals {
        interval.validate().expect("interval must be valid");
    }
    assert_close(intervals[0].start_sec, 1.0, TOLERANCE_SEC, "Stille 1 Start");
    assert_close(intervals[0].end_sec, 2.2, TOLERANCE_SEC, "Stille 1 Ende");
    assert_close(intervals[0].mid_sec, 1.6, TOLERANCE_SEC, "Stille 1 Mitte");
    assert_close(intervals[1].start_sec, 3.2, TOLERANCE_SEC, "Stille 2 Start");
    assert_close(intervals[1].end_sec, 4.0, TOLERANCE_SEC, "Stille 2 Ende");
    assert_close(intervals[1].mid_sec, 3.6, TOLERANCE_SEC, "Stille 2 Mitte");
}

#[tokio::test]
async fn inspect_tracks_reports_heterogeneous_formats_and_builds_valid_plan() {
    let dir = tempfile::tempdir().expect("tempdir");
    generate_mp3_with_silences(&dir.path().join("track1.mp3")).await;
    generate_mono_mp3(&dir.path().join("track2.mp3")).await;

    let discovered = discover_directory(dir.path(), None).expect("discovery should succeed");
    assert_eq!(discovered.tracks.len(), 2);

    let result = inspect_tracks(&discovered.tracks, &SilenceConfig::default())
        .await
        .expect("inspect_tracks should succeed");
    assert!(result.format_report.heterogeneous_sample_rates);
    assert!(result.format_report.heterogeneous_channel_layouts);
    assert!(
        result
            .format_report
            .needs_normalization(&EncodingConfig::default())
    );
    assert_eq!(result.format_report.warnings().len(), 2);

    let plan = MergePlan::new(
        result.into_track_infos(),
        AudioMetadata::default(),
        EncodingProfile::default(),
    );
    plan.validate().expect("resulting MergePlan must be valid");
    assert_eq!(plan.tracks[0].silence_intervals.len(), 2);
    assert!(plan.tracks[1].silence_intervals.is_empty());
}

#[tokio::test]
async fn probe_audio_skips_attached_cover_stream() {
    let dir = tempfile::tempdir().expect("tempdir");
    let raw_mp3 = dir.path().join("raw.mp3");
    let cover_png = dir.path().join("cover.png");
    let tagged_mp3 = dir.path().join("with_cover.mp3");

    generate_mono_mp3(&raw_mp3).await;
    run_ffmpeg(&[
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
        cover_png.to_str().expect("utf-8 cover path"),
    ])
    .await;
    run_ffmpeg(&[
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        raw_mp3.to_str().expect("utf-8 raw mp3 path"),
        "-i",
        cover_png.to_str().expect("utf-8 cover path"),
        "-map",
        "0:a",
        "-map",
        "1:v",
        "-c",
        "copy",
        "-disposition:v",
        "attached_pic",
        "-id3v2_version",
        "3",
        tagged_mp3.to_str().expect("utf-8 tagged mp3 path"),
    ])
    .await;

    let probe = probe_audio(&tagged_mp3)
        .await
        .expect("probe with attached cover should succeed");
    assert_eq!(probe.codec, "mp3");
    assert_eq!(probe.sample_rate, 22_050);
    assert_eq!(probe.channels, 1);
    assert_eq!(probe.channel_layout, "mono");
    assert_eq!(probe.bitrate_bps, Some(128_000));
}

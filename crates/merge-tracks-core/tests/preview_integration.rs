//! End-to-End-Integrationstests für die temporäre `±3 s`-Audio-Vorschau (`preview.rs`).

use std::path::Path;
use std::process::Stdio;

use merge_tracks_core::{
    AudioMetadata, EncodingProfile, FfmpegError, MergePlan, PreviewOptions, PreviewTarget,
    TrackInfo, probe_audio, render_preview_clip,
};
use tokio::process::Command;

async fn generate_sine_mp3(path: &Path, freq_hz: u32, duration_sec: f64) {
    let input = format!("sine=frequency={freq_hz}:sample_rate=44100:duration={duration_sec}");
    let output = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &input,
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            path.to_str().expect("utf-8"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn make_plan(track1: &Path, dur1: f64, track2: &Path, dur2: f64) -> MergePlan {
    let tracks = vec![
        TrackInfo {
            index: 1,
            path: track1.to_path_buf(),
            duration_sec: dur1,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(128_000),
            silence_intervals: Vec::new(),
        },
        TrackInfo {
            index: 2,
            path: track2.to_path_buf(),
            duration_sec: dur2,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(128_000),
            silence_intervals: Vec::new(),
        },
    ];
    MergePlan::new(tracks, AudioMetadata::default(), EncodingProfile::default())
}

fn assert_duration_close(actual: f64, expected: f64, label: &str) {
    assert!(
        (actual - expected).abs() < 0.15,
        "{label}: erwartete Dauer {expected:.2} s, erhalten {actual:.2} s"
    );
}

#[tokio::test]
async fn renders_internal_split_previews_and_cleans_temp_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let t1 = dir.path().join("track1.mp3");
    let t2 = dir.path().join("track2.mp3");
    generate_sine_mp3(&t1, 440, 10.0).await;
    generate_sine_mp3(&t2, 660, 5.0).await;
    let plan = make_plan(&t1, 10.0, &t2, 5.0);
    let options = PreviewOptions::default();

    let clip_paused = render_preview_clip(
        &plan,
        &PreviewTarget::InternalSplit {
            track_index: 1,
            timestamp_sec: 5.0,
            pause_duration_sec: 1.5,
        },
        &options,
    )
    .await
    .expect("paused clip");
    let clip_path = clip_paused.path().to_path_buf();
    assert!(clip_path.is_file());
    let probed = probe_audio(&clip_path).await.expect("probe wav");
    assert_duration_close(probed.duration_sec, 7.5, "internal split +1.5s");
    drop(clip_paused);
    assert!(
        !clip_path.exists(),
        "temp preview wav must be removed on drop"
    );

    let clip_continuous = render_preview_clip(
        &plan,
        &PreviewTarget::InternalSplit {
            track_index: 1,
            timestamp_sec: 5.0,
            pause_duration_sec: 0.0,
        },
        &options,
    )
    .await
    .expect("continuous clip");
    let probed_cont = probe_audio(clip_continuous.path())
        .await
        .expect("probe continuous");
    assert_duration_close(probed_cont.duration_sec, 6.0, "internal split +0.0s");

    let clip_edge = render_preview_clip(
        &plan,
        &PreviewTarget::InternalSplit {
            track_index: 1,
            timestamp_sec: 1.0,
            pause_duration_sec: 0.5,
        },
        &options,
    )
    .await
    .expect("edge clip");
    let probed_edge = probe_audio(clip_edge.path()).await.expect("probe edge");
    assert_duration_close(probed_edge.duration_sec, 4.5, "internal split near start");
}

#[tokio::test]
async fn renders_between_track_previews_and_rejects_missing_input() {
    let dir = tempfile::tempdir().expect("tempdir");
    let t1 = dir.path().join("track1.mp3");
    let t2 = dir.path().join("track2.mp3");
    generate_sine_mp3(&t1, 440, 6.0).await;
    generate_sine_mp3(&t2, 660, 4.0).await;
    let plan = make_plan(&t1, 6.0, &t2, 4.0);
    let options = PreviewOptions::default();

    let paused = render_preview_clip(
        &plan,
        &PreviewTarget::BetweenTracks {
            after_track_index: 1,
            pause_duration_sec: 2.0,
        },
        &options,
    )
    .await
    .expect("between paused");
    let probed_paused = probe_audio(paused.path()).await.expect("probe paused");
    assert_duration_close(probed_paused.duration_sec, 8.0, "between tracks +2.0s");

    let unpaused = render_preview_clip(
        &plan,
        &PreviewTarget::BetweenTracks {
            after_track_index: 1,
            pause_duration_sec: 0.0,
        },
        &options,
    )
    .await
    .expect("between unpaused");
    let probed_unpaused = probe_audio(unpaused.path()).await.expect("probe unpaused");
    assert_duration_close(probed_unpaused.duration_sec, 6.0, "between tracks +0.0s");

    let missing_plan = make_plan(&dir.path().join("missing.mp3"), 6.0, &t2, 4.0);
    let err = render_preview_clip(
        &missing_plan,
        &PreviewTarget::BetweenTracks {
            after_track_index: 1,
            pause_duration_sec: 1.0,
        },
        &options,
    )
    .await
    .expect_err("missing input should fail");
    assert!(matches!(err, FfmpegError::InputFileNotFound { .. }));
}

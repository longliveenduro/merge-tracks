//! Integrationstests für `merge_tracks_core::ffmpeg` mit synthetischen `ffmpeg`-Testdateien.

use std::path::Path;
use std::process::Stdio;

use merge_tracks_core::{
    AudioMetadata, BetweenTrackPause, Confidence, EncodingProfile, ExportOptions, FfmpegError,
    InternalSplit, MergePlan, TrackInfo, export_merge_plan, export_merge_plan_with_progress,
    probe_audio,
};
use serde_json::Value;
use tokio::process::Command;

const DURATION_TOLERANCE_SEC: f64 = 0.25;

async fn run_command(binary: &str, args: &[&str]) -> String {
    let output = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("system ffmpeg/ffprobe must be runnable");
    assert!(
        output.status.success(),
        "{binary} failed ({:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn assert_close(actual: f64, expected: f64, tolerance: f64, label: &str) {
    let diff = (actual - expected).abs();
    assert!(
        diff <= tolerance,
        "{label}: erwartet {expected:.3} s ± {tolerance:.3} s, erhalten {actual:.3} s (Diff {diff:.3} s)"
    );
}

async fn generate_stereo_mp3(path: &Path, duration_sec: f64) {
    let source = format!("sine=frequency=440:sample_rate=44100:duration={duration_sec}");
    run_command(
        "ffmpeg",
        &[
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &source,
            "-af",
            "aformat=channel_layouts=stereo",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
            path.to_str().expect("utf-8 path"),
        ],
    )
    .await;
}

async fn generate_mono_mp3(path: &Path, duration_sec: f64) {
    let source = format!("sine=frequency=660:sample_rate=22050:duration={duration_sec}");
    run_command(
        "ffmpeg",
        &[
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &source,
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            path.to_str().expect("utf-8 path"),
        ],
    )
    .await;
}

async fn generate_cover_png(path: &Path) {
    run_command(
        "ffmpeg",
        &[
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=navy:s=16x16:d=1",
            "-frames:v",
            "1",
            path.to_str().expect("utf-8 path"),
        ],
    )
    .await;
}

async fn ffprobe_json(path: &Path) -> Value {
    let stdout = run_command(
        "ffprobe",
        &[
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            path.to_str().expect("utf-8 path"),
        ],
    )
    .await;
    serde_json::from_str(&stdout).expect("valid ffprobe json")
}

fn id3v2_payload_offset(raw: &[u8]) -> usize {
    assert!(raw.len() >= 10, "MP3 zu kurz für ID3v2-Header");
    assert_eq!(&raw[0..6], b"ID3\x03\x00\x00", "erwartet ID3v2.3-Header");
    let tag_size = ((raw[6] as usize & 0x7f) << 21)
        | ((raw[7] as usize & 0x7f) << 14)
        | ((raw[8] as usize & 0x7f) << 7)
        | (raw[9] as usize & 0x7f);
    10 + tag_size
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn count_temp_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".merge-tracks-")
        })
        .count()
}

fn make_split(track_index: u32, ts: f64, pause: f64) -> InternalSplit {
    InternalSplit {
        track_index,
        llm_timestamp_sec: ts,
        snapped_timestamp_sec: ts,
        pause_duration_sec: pause,
        anchor_before: String::new(),
        anchor_after: String::new(),
        reason: "Test-Split".to_owned(),
        confidence: Confidence::High,
        warning: None,
    }
}

async fn build_multitrack_fixture_plan(dir: &Path) -> MergePlan {
    let track1_path = dir.join("track1.mp3");
    let track2_path = dir.join("track2.mp3");
    let cover_path = dir.join("cover.png");

    generate_stereo_mp3(&track1_path, 3.0).await;
    generate_mono_mp3(&track2_path, 2.0).await;
    generate_cover_png(&cover_path).await;

    let probe1 = probe_audio(&track1_path).await.expect("probe track1");
    let probe2 = probe_audio(&track2_path).await.expect("probe track2");

    let metadata = AudioMetadata {
        title: "Kapitel 58".to_owned(),
        album: "Der Antichrist".to_owned(),
        artist: "Friedrich Nietzsche".to_owned(),
        album_artist: "Friedrich Nietzsche".to_owned(),
        description: "Der Antichrist - Kapitel 58".to_owned(),
        track_number: Some(59),
        output_filename: "chapter58.mp3".to_owned(),
    };
    let encoding = EncodingProfile {
        cover_path: Some(cover_path),
        micro_fade_ms: 10,
        ..EncodingProfile::default()
    };
    let mut plan = MergePlan::new(
        vec![
            TrackInfo {
                index: 1,
                path: track1_path,
                duration_sec: probe1.duration_sec,
                sample_rate: probe1.sample_rate,
                channel_layout: probe1.channel_layout,
                codec: Some(probe1.codec),
                bitrate_bps: probe1.bitrate_bps,
                silence_intervals: Vec::new(),
            },
            TrackInfo {
                index: 2,
                path: track2_path,
                duration_sec: probe2.duration_sec,
                sample_rate: probe2.sample_rate,
                channel_layout: probe2.channel_layout,
                codec: Some(probe2.codec),
                bitrate_bps: probe2.bitrate_bps,
                silence_intervals: Vec::new(),
            },
        ],
        metadata,
        encoding,
    );
    plan.between_track_pauses.push(BetweenTrackPause {
        after_track_index: 1,
        duration_sec: 1.5,
        reason: "Track-Übergang".to_owned(),
    });
    plan.internal_splits = vec![
        make_split(1, 1.0, 0.8),
        make_split(1, 2.0, 1.2),
        make_split(2, 1.0, 0.5),
    ];
    plan
}

async fn assert_exported_cover_and_no_xing(output_path: &Path) {
    let json = ffprobe_json(output_path).await;
    let video_stream = json["streams"]
        .as_array()
        .expect("streams array")
        .iter()
        .find(|s| s["codec_type"] == "video")
        .expect("attached cover video stream");
    assert_eq!(video_stream["codec_name"], "png");
    assert_eq!(video_stream["disposition"]["attached_pic"], 1);

    let raw = std::fs::read(output_path).expect("read exported mp3");
    let audio_start = id3v2_payload_offset(&raw);
    let header_window_end = (audio_start + 4096).min(raw.len());
    let audio_head = &raw[audio_start..header_window_end];
    assert!(!contains_subslice(audio_head, b"Xing"));
    assert!(!contains_subslice(audio_head, b"Info"));
}

#[tokio::test]
async fn exports_multitrack_plan_with_splits_cover_id3v23_and_no_xing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let output_path = dir.path().join("chapter58.mp3");
    let plan = build_multitrack_fixture_plan(dir.path()).await;

    let mut progress_events = Vec::new();
    let result =
        export_merge_plan_with_progress(&plan, &output_path, &ExportOptions::default(), |event| {
            progress_events.push(event)
        })
        .await
        .expect("export should succeed");

    assert!(!result.used_filter_script);
    assert_eq!(result.filter_graph.applied_internal_splits, 3);
    assert_eq!(result.filter_graph.pause_segments, 4);
    assert_eq!(count_temp_files(dir.path()), 0);

    let last = result.last_progress.expect("expected final progress event");
    assert!(last.finished);
    assert_eq!(last.fraction, Some(1.0));
    assert!(!progress_events.is_empty());

    let out_probe = probe_audio(&output_path).await.expect("probe output");
    assert_eq!(out_probe.codec, "mp3");
    assert_eq!(out_probe.sample_rate, 44_100);
    assert_eq!(out_probe.channels, 2);
    assert_eq!(out_probe.channel_layout, "stereo");
    assert_eq!(out_probe.bitrate_bps, Some(320_000));
    assert_close(
        out_probe.duration_sec,
        plan.total_duration_sec(),
        DURATION_TOLERANCE_SEC,
        "Gesamtdauer",
    );
    assert_eq!(out_probe.tag("title"), Some("Kapitel 58"));
    assert_eq!(out_probe.tag("album"), Some("Der Antichrist"));
    assert_eq!(out_probe.tag("artist"), Some("Friedrich Nietzsche"));
    assert_eq!(out_probe.tag("album_artist"), Some("Friedrich Nietzsche"));
    assert_eq!(
        out_probe.tag("description"),
        Some("Der Antichrist - Kapitel 58")
    );
    assert_eq!(out_probe.tag("track"), Some("59"));

    assert_exported_cover_and_no_xing(&output_path).await;
}

#[tokio::test]
async fn exports_single_track_without_cover_using_filter_script() {
    let dir = tempfile::tempdir().expect("tempdir");
    let track1_path = dir.path().join("track1.mp3");
    let output_path = dir.path().join("single.mp3");
    generate_mono_mp3(&track1_path, 1.5).await;
    let probe1 = probe_audio(&track1_path).await.expect("probe track1");

    let plan = MergePlan::new(
        vec![TrackInfo {
            index: 1,
            path: track1_path,
            duration_sec: probe1.duration_sec,
            sample_rate: probe1.sample_rate,
            channel_layout: probe1.channel_layout,
            codec: Some(probe1.codec),
            bitrate_bps: probe1.bitrate_bps,
            silence_intervals: Vec::new(),
        }],
        AudioMetadata::default(),
        EncodingProfile::default(),
    );

    let options = ExportOptions::default().with_filter_script_threshold_bytes(16);
    let result = export_merge_plan(&plan, &output_path, &options)
        .await
        .expect("script export should succeed");
    assert!(result.used_filter_script);
    assert_eq!(count_temp_files(dir.path()), 0);

    let out_probe = probe_audio(&output_path).await.expect("probe output");
    assert_eq!(out_probe.bitrate_bps, Some(320_000));
    assert_eq!(out_probe.sample_rate, 44_100);
    assert_eq!(out_probe.channel_layout, "stereo");
    assert_close(
        out_probe.duration_sec,
        plan.total_duration_sec(),
        DURATION_TOLERANCE_SEC,
        "Single-Track-Dauer",
    );

    let json = ffprobe_json(&output_path).await;
    let has_video = json["streams"]
        .as_array()
        .expect("streams array")
        .iter()
        .any(|s| s["codec_type"] == "video");
    assert!(!has_video);
}

#[tokio::test]
async fn atomic_overwrite_and_failure_cleanup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let track1_path = dir.path().join("track1.mp3");
    let corrupt_path = dir.path().join("corrupt.mp3");
    let output_path = dir.path().join("target.mp3");

    generate_mono_mp3(&track1_path, 1.0).await;
    let probe1 = probe_audio(&track1_path).await.expect("probe track1");
    std::fs::write(&output_path, b"original-content").expect("write original target");
    std::fs::write(&corrupt_path, b"not-a-valid-mp3-stream").expect("write corrupt input");

    let valid_plan = MergePlan::new(
        vec![TrackInfo {
            index: 1,
            path: track1_path,
            duration_sec: probe1.duration_sec,
            sample_rate: probe1.sample_rate,
            channel_layout: probe1.channel_layout,
            codec: Some(probe1.codec),
            bitrate_bps: probe1.bitrate_bps,
            silence_intervals: Vec::new(),
        }],
        AudioMetadata::default(),
        EncodingProfile::default(),
    );

    let blocked = export_merge_plan(&valid_plan, &output_path, &ExportOptions::default())
        .await
        .expect_err("overwrite=false must reject existing output");
    assert!(matches!(blocked, FfmpegError::OutputAlreadyExists { .. }));
    assert_eq!(
        std::fs::read(&output_path).expect("read original"),
        b"original-content"
    );

    export_merge_plan(
        &valid_plan,
        &output_path,
        &ExportOptions::default().with_overwrite(true),
    )
    .await
    .expect("overwrite=true must replace output");
    let replaced_probe = probe_audio(&output_path)
        .await
        .expect("probe replaced output");
    assert_eq!(replaced_probe.codec, "mp3");
    assert_eq!(count_temp_files(dir.path()), 0);

    let fail_output = dir.path().join("should-not-exist.mp3");
    let corrupt_plan = MergePlan::new(
        vec![TrackInfo {
            index: 1,
            path: corrupt_path,
            duration_sec: 1.0,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(128_000),
            silence_intervals: Vec::new(),
        }],
        AudioMetadata::default(),
        EncodingProfile::default(),
    );
    let err = export_merge_plan(&corrupt_plan, &fail_output, &ExportOptions::default())
        .await
        .expect_err("corrupt input must fail");
    assert!(matches!(err, FfmpegError::CommandFailed { .. }));
    assert!(!fail_output.exists());
    assert_eq!(count_temp_files(dir.path()), 0);
}

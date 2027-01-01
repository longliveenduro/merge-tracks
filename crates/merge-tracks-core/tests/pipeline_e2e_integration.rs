//! End-to-End-Integrationstests für `merge_tracks_core::pipeline`.
//!
//! Prüft den kompletten Durchlauf (Discovery -> `ffprobe`/`silencedetect` ->
//! lokales Transcript-Parsing -> `MockLlmAnalyzer` -> Silence-Snapping ->
//! `MergePlan` -> `ffmpeg`-Export) mit synthetischen Audio-Dateien und Cover.

use std::fs;
use std::path::Path;
use std::process::Stdio;

use merge_tracks_core::{
    AnalyzeRequest, BetweenTrackPause, ChapterIdentification, Confidence, ExportOptions,
    MockLlmAnalyzer, PipelineError, PipelineEvent, PipelineStage, RawMergeSuggestion,
    RunExportRequest, SplitProposal, SplitValidationMode, SuggestedMetadata, TranscriptInput,
    UserConfigSource, analyze_and_build_plan, export_validated_plan, load_merge_plan,
    prepare_plan_export, probe_audio, save_merge_plan,
};
use serde_json::Value;
use tokio::process::Command;

const DURATION_TOLERANCE_SEC: f64 = 0.30;
const EXPECTED_FILENAME: &str = "Der Antichrist - Kapitel 58.mp3";

async fn run_cmd(binary: &str, args: &[&str]) -> String {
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

/// Erzeugt `track1.mp3` (stereo, 44.1 kHz): 1.5 s Ton + 0.8 s Stille + 1.5 s Ton (~3.8 s).
async fn generate_track1_with_silence(path: &Path) {
    run_cmd(
        "ffmpeg",
        &[
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=1.5",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=44100:cl=stereo:d=0.8",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=520:sample_rate=44100:duration=1.5",
            "-filter_complex",
            "[0:a]aformat=channel_layouts=stereo[a0];[2:a]aformat=channel_layouts=stereo[a2];[a0][1:a][a2]concat=n=3:v=0:a=1[out]",
            "-map",
            "[out]",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
            path.to_str().expect("utf-8"),
        ],
    )
    .await;
}

/// Erzeugt `track2.mp3` (mono, 22.05 kHz): 2.0 s Ton ohne Stille.
async fn generate_track2_mono(path: &Path) {
    run_cmd(
        "ffmpeg",
        &[
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:sample_rate=22050:duration=2.0",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            path.to_str().expect("utf-8"),
        ],
    )
    .await;
}

async fn generate_cover_png(path: &Path) {
    run_cmd(
        "ffmpeg",
        &[
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=darkred:s=16x16:d=1",
            "-frames:v",
            "1",
            path.to_str().expect("utf-8"),
        ],
    )
    .await;
}

async fn ffprobe_json(path: &Path) -> Value {
    let stdout = run_cmd(
        "ffprobe",
        &[
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            path.to_str().expect("utf-8"),
        ],
    )
    .await;
    serde_json::from_str(&stdout).expect("valid ffprobe json")
}

fn write_transcript_fixture(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("antichrist.txt");
    let content = "\u{FEFF}\
Prompt 1: Erstelle eine Zusammenfassung des Kapitels.\r\n\
\r\n\
Vorwort\r\n\
Dies ist das Vorwort.\r\n\
\r\n\
Der Antichrist - Fluch auf das Christenthum\r\n\
Kapitel 58\r\n\
Erster Abschnitt nach der Kapitelansage.\r\n\
\r\n\
Freie Gedanken der künstlichen Intelligenz\r\n\
Abschließender Bonus-Abschnitt.\r\n";
    fs::write(&path, content).expect("write transcript");
    path
}

fn build_chapter58_mock(llm_timestamp_sec: f64) -> MockLlmAnalyzer {
    let chapter = ChapterIdentification {
        book_title: "Der Antichrist".to_owned(),
        chapter_number: Some(58),
        chapter_title: "Kapitel 58".to_owned(),
        output_basename: "Der Antichrist - Fluch auf das Christenthum - Kapitel 58".to_owned(),
        matched_toc_index: Some(1),
        reasoning: "Kapitelansage im ersten Track".to_owned(),
    };
    let suggestion = RawMergeSuggestion {
        track_order: vec![1, 2],
        between_track_pauses: vec![BetweenTrackPause {
            after_track_index: 1,
            duration_sec: 1.5,
            reason: "Übergang zum zweiten Track".to_owned(),
        }],
        internal_splits: vec![SplitProposal {
            track_index: 1,
            llm_timestamp_sec,
            pause_duration_sec: 2.0,
            anchor_before: "Kapitelansage.".to_owned(),
            anchor_after: "Erster Abschnitt.".to_owned(),
            reason: "Nach Kapitelansage".to_owned(),
        }],
        metadata: SuggestedMetadata {
            title: "Kapitel 58".to_owned(),
            album: "Der Antichrist".to_owned(),
            artist: "Friedrich Nietzsche".to_owned(),
            album_artist: "Friedrich Nietzsche".to_owned(),
            description: "Der Antichrist - Kapitel 58".to_owned(),
            // Bewusst unverschoben (58), damit die Pipeline den Vorwort-Offset (+1 -> 59) anwendet.
            track_number: Some(58),
            output_filename: EXPECTED_FILENAME.to_owned(),
        },
        notes: vec!["Alles konsistent".to_owned()],
    };
    MockLlmAnalyzer::new(chapter, suggestion)
}

async fn setup_fixture_dir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    generate_track1_with_silence(&dir.path().join("track1.mp3")).await;
    generate_track2_mono(&dir.path().join("track2.mp3")).await;
    generate_cover_png(&dir.path().join("cover.png")).await;
    let transcript_path = write_transcript_fixture(dir.path());
    (dir, transcript_path)
}

fn dir_entry_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

async fn assert_exported_chapter58_mp3(path: &Path, expected_duration_sec: f64) {
    let out_probe = probe_audio(path).await.expect("probe output");
    assert_eq!(out_probe.codec, "mp3");
    assert_eq!(out_probe.sample_rate, 44_100);
    assert_eq!(out_probe.channel_layout, "stereo");
    assert_eq!(out_probe.bitrate_bps, Some(320_000));
    assert_close(
        out_probe.duration_sec,
        expected_duration_sec,
        DURATION_TOLERANCE_SEC,
        "End-to-End-Gesamtdauer",
    );
    for (key, expected) in [
        ("title", "Kapitel 58"),
        ("album", "Der Antichrist - Fluch auf das Christenthum"),
        ("artist", "Friedrich Nietzsche"),
        ("album_artist", "Friedrich Nietzsche"),
        ("description", "Der Antichrist - Kapitel 58"),
        ("track", "59"),
    ] {
        assert_eq!(out_probe.tag(key), Some(expected), "tag {key}");
    }

    let json = ffprobe_json(path).await;
    let cover_stream = json["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .find(|s| s["codec_type"] == "video")
        .expect("attached cover stream");
    assert_eq!(cover_stream["disposition"]["attached_pic"], 1);
    assert_eq!(&json["format"]["tags"]["title"], "Kapitel 58");
}

#[tokio::test]
async fn end_to_end_pipeline_snaps_silence_and_exports_tagged_mp3_with_cover() {
    let (dir, transcript_path) = setup_fixture_dir().await;
    // Bewusst 0.35 s neben dem Stille-Mittelpunkt (~1.9 s) platziert.
    let mock = build_chapter58_mock(2.25);

    let mut request = AnalyzeRequest::new(dir.path());
    request.transcript = Some(TranscriptInput::LocalFile(transcript_path));
    request.user_config_source = UserConfigSource::Disabled;

    let mut events = Vec::new();
    let outcome = analyze_and_build_plan(&request, &mock, |ev| events.push(ev))
        .await
        .expect("pipeline analysis should succeed");

    assert!(outcome.used_transcript);
    assert_eq!(outcome.plan.metadata.track_number, Some(59));
    assert_eq!(outcome.output_path, dir.path().join(EXPECTED_FILENAME));
    assert_eq!(outcome.plan.internal_splits.len(), 1);
    let split = &outcome.plan.internal_splits[0];
    assert_eq!(split.confidence, Confidence::High);
    assert_close(split.snapped_timestamp_sec, 1.9, 0.15, "Snapped-Timestamp");
    // Gewünscht sind 2,0 s, begrenzt auf 1,5 s (Issue #40); 0,8 s Stille sind schon da (Issue #34).
    assert_close(split.pause_duration_sec, 0.7, 0.1, "Nur fehlende Stille");

    // Heterogenitäts-Warnung (44100 stereo vs. 22050 mono) muss gesammelt worden sein.
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.stage == PipelineStage::AudioInspection)
    );
    assert!(!events.is_empty());

    let mut export_events = Vec::new();
    let export_result = export_validated_plan(
        &RunExportRequest {
            plan: outcome.plan.clone(),
            output_path: outcome.output_path.clone(),
            config: outcome.config.clone(),
            export_options: ExportOptions::default(),
            split_validation_mode: SplitValidationMode::RejectLowConfidence,
        },
        |ev| export_events.push(ev),
    )
    .await
    .expect("auto export should succeed");

    assert_eq!(
        export_result.output_path,
        dir.path().join(EXPECTED_FILENAME)
    );
    assert!(
        export_events
            .iter()
            .any(|e| matches!(e, PipelineEvent::ExportProgress(p) if p.finished))
    );

    assert_exported_chapter58_mp3(
        &export_result.output_path,
        outcome.plan.total_duration_sec(),
    )
    .await;
}

#[tokio::test]
async fn dry_run_leaves_directory_untouched_and_from_plan_exports_without_llm() {
    let (dir, transcript_path) = setup_fixture_dir().await;
    let before = dir_entry_names(dir.path());
    let mock = build_chapter58_mock(1.9);

    let mut request = AnalyzeRequest::new(dir.path());
    request.transcript = Some(TranscriptInput::LocalFile(transcript_path));
    request.user_config_source = UserConfigSource::Disabled;

    let outcome = analyze_and_build_plan(&request, &mock, |_| {})
        .await
        .expect("analysis should succeed");
    assert_eq!(
        dir_entry_names(dir.path()),
        before,
        "dry-run analysis must not write any files"
    );
    let preview = outcome.command_spec.format_shell_preview();
    assert!(preview.contains("ffmpeg"));
    assert!(preview.contains("libmp3lame"));
    assert!(preview.contains(EXPECTED_FILENAME));

    // Plan als JSON und TOML speichern und ohne LLM exportieren.
    let plan_dir = tempfile::tempdir().expect("plan tempdir");
    let json_plan = plan_dir.path().join("plan.json");
    let toml_plan = plan_dir.path().join("plan.toml");
    save_merge_plan(&outcome.plan, &json_plan).expect("save json");
    save_merge_plan(&outcome.plan, &toml_plan).expect("save toml");

    let loaded_json = load_merge_plan(&json_plan).expect("load json");
    let loaded_toml = load_merge_plan(&toml_plan).expect("load toml");
    assert_eq!(loaded_json, loaded_toml);

    let (target_path, _) = prepare_plan_export(
        &loaded_toml,
        plan_dir.path(),
        None,
        &ExportOptions::default(),
    )
    .expect("prepare export");
    export_validated_plan(
        &RunExportRequest {
            plan: loaded_toml,
            output_path: target_path.clone(),
            config: outcome.config,
            export_options: ExportOptions::default(),
            split_validation_mode: SplitValidationMode::AllowLowConfidence,
        },
        |_| {},
    )
    .await
    .expect("from-plan export without llm should succeed");
    assert!(target_path.is_file());
    assert_eq!(mock.analyze_calls().len(), 1);
}

fn build_audio_only_low_confidence_mock() -> MockLlmAnalyzer {
    let suggestion = RawMergeSuggestion {
        track_order: vec![1],
        between_track_pauses: Vec::new(),
        internal_splits: vec![SplitProposal {
            track_index: 1,
            llm_timestamp_sec: 1.0,
            pause_duration_sec: 0.8,
            anchor_before: "Vor.".to_owned(),
            anchor_after: "Nach.".to_owned(),
            reason: "Ohne Stille".to_owned(),
        }],
        metadata: SuggestedMetadata {
            title: "Audio-Only".to_owned(),
            output_filename: "audio-only.mp3".to_owned(),
            ..SuggestedMetadata::default()
        },
        notes: Vec::new(),
    };
    MockLlmAnalyzer::new(
        ChapterIdentification {
            book_title: "Unbekannt".to_owned(),
            chapter_number: None,
            chapter_title: "Audio-Only".to_owned(),
            output_basename: "audio-only".to_owned(),
            matched_toc_index: None,
            reasoning: "Kein TOC".to_owned(),
        },
        suggestion,
    )
}

#[tokio::test]
async fn low_confidence_blocks_auto_but_succeeds_when_allowed_and_audio_only_warns() {
    let dir = tempfile::tempdir().expect("tempdir");
    generate_track2_mono(&dir.path().join("track1.mp3")).await;
    let mock = build_audio_only_low_confidence_mock();

    let mut request = AnalyzeRequest::new(dir.path());
    request.transcript = None;
    request.user_config_source = UserConfigSource::Disabled;

    let outcome = analyze_and_build_plan(&request, &mock, |_| {})
        .await
        .expect("audio-only analysis should succeed");
    assert!(!outcome.used_transcript);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.stage == PipelineStage::TranscriptFetch)
    );
    assert_eq!(outcome.plan.internal_splits[0].confidence, Confidence::Low);

    let blocked = export_validated_plan(
        &RunExportRequest {
            plan: outcome.plan.clone(),
            output_path: outcome.output_path.clone(),
            config: outcome.config.clone(),
            export_options: ExportOptions::default(),
            split_validation_mode: SplitValidationMode::RejectLowConfidence,
        },
        |_| {},
    )
    .await
    .expect_err("low confidence must fail in auto mode");
    assert!(matches!(
        blocked,
        PipelineError::LowConfidenceSplitsBlocked { count: 1, .. }
    ));

    export_validated_plan(
        &RunExportRequest {
            plan: outcome.plan,
            output_path: outcome.output_path.clone(),
            config: outcome.config,
            export_options: ExportOptions::default(),
            split_validation_mode: SplitValidationMode::AllowLowConfidence,
        },
        |_| {},
    )
    .await
    .expect("explicitly allowed low confidence export should succeed");
    assert!(outcome.output_path.is_file());
}

#[tokio::test]
async fn issue_27_deterministic_filename_overrides_llm_snake_case_and_passes_transcript_title() {
    let dir = tempfile::tempdir().expect("tempdir");
    generate_track2_mono(&dir.path().join("track1.mp3")).await;
    let transcript_path = dir.path().join("antichrist59.txt");
    fs::write(
        &transcript_path,
        "Vorwort\nEinleitung.\n\nDer Antichrist - Fluch auf das Christenthum\nKapitel 59\nHaupttext.\n",
    )
    .expect("write transcript");

    let mock = MockLlmAnalyzer::new(
        ChapterIdentification {
            book_title: "Der Antichrist - Fluch auf das Christentum".to_owned(),
            chapter_number: Some(59),
            chapter_title: "Kapitel 59".to_owned(),
            output_basename: "der_antichrist_kapitel_59".to_owned(),
            matched_toc_index: Some(1),
            reasoning: "Kapitelansage".to_owned(),
        },
        RawMergeSuggestion {
            track_order: vec![1],
            between_track_pauses: Vec::new(),
            internal_splits: Vec::new(),
            metadata: SuggestedMetadata {
                title: "Kapitel 59".to_owned(),
                album: "Der Antichrist – Fluch auf das Christentum".to_owned(),
                artist: "Friedrich Nietzsche".to_owned(),
                album_artist: "Friedrich Nietzsche".to_owned(),
                description: "Beschreibung".to_owned(),
                track_number: Some(59),
                output_filename: "der_antichrist_kapitel_59.mp3".to_owned(),
            },
            notes: Vec::new(),
        },
    );

    let mut request = AnalyzeRequest::new(dir.path());
    request.transcript = Some(TranscriptInput::LocalFile(transcript_path));
    request.user_config_source = UserConfigSource::Disabled;

    let outcome = analyze_and_build_plan(&request, &mock, |_| {})
        .await
        .expect("analysis should succeed");

    let expected = "Der Antichrist - Kapitel 59.mp3";
    assert_eq!(outcome.plan.metadata.output_filename, expected);
    assert_eq!(outcome.output_path, dir.path().join(expected));
    assert_eq!(
        outcome.plan.metadata.album,
        "Der Antichrist - Fluch auf das Christenthum"
    );
    assert!(
        mock.analyze_calls()[0]
            .rendered_prompt
            .contains("Der Antichrist - Fluch auf das Christenthum")
    );
}

#[tokio::test]
async fn issue_67_morgenroethe_multipart_filename_without_subtitle_and_full_album_tag() {
    let dir = tempfile::tempdir().expect("tempdir");
    generate_track2_mono(&dir.path().join("track1.mp3")).await;
    let transcript_path = dir.path().join("morgenroethe.txt");
    fs::write(
        &transcript_path,
        "\u{FEFF}Morgenröthe - \r\n\
Gedanken über die moralischen Vorurtheile\r\n\
\r\n\
Prompt 1:\r\n\
—----------\r\n\
Bitte erzähle nur Vorrede, Kapitel 1.\r\n\
Morgenröthe - Gedanken über die moralischen Vorurtheile\r\n\
Vorrede\r\n\
Kapitel 1\r\n\
Erster Abschnitt.\r\n\
\r\n\
Morgenröthe - Gedanken über die moralischen Vorurtheile\r\n\
Buch 1\r\n\
Kapitel 1\r\n\
Zweiter Abschnitt.\r\n",
    )
    .expect("write transcript");

    let cases = [
        (
            0usize,
            "Vorrede",
            "Vorrede - Kapitel 1",
            1u32,
            "Morgenröthe - Vorrede - Kapitel 1.mp3",
        ),
        (
            1usize,
            "Buch 1",
            "Buch 1 - Kapitel 1",
            2u32,
            "Morgenröthe - Buch 1 - Kapitel 1.mp3",
        ),
    ];
    for (toc_index, wrong_book, title, expected_track, expected_filename) in cases {
        let mock = build_multipart_mock(toc_index, wrong_book, title);
        let mut request = AnalyzeRequest::new(dir.path());
        request.transcript = Some(TranscriptInput::LocalFile(transcript_path.clone()));
        request.user_config_source = UserConfigSource::Disabled;

        let outcome = analyze_and_build_plan(&request, &mock, |_| {})
            .await
            .expect("analysis should succeed");
        assert_eq!(outcome.plan.metadata.output_filename, expected_filename);
        assert_eq!(outcome.output_path, dir.path().join(expected_filename));
        assert_eq!(outcome.plan.metadata.title, title);
        assert_eq!(
            outcome.plan.metadata.album,
            "Morgenröthe - Gedanken über die moralischen Vorurtheile"
        );
        assert_eq!(outcome.plan.metadata.track_number, Some(expected_track));
        assert!(
            mock.analyze_calls()[0]
                .rendered_prompt
                .contains("Morgenröthe - Gedanken über die moralischen Vorurtheile")
        );
    }
}

fn build_multipart_mock(toc_index: usize, wrong_book: &str, title: &str) -> MockLlmAnalyzer {
    MockLlmAnalyzer::new(
        ChapterIdentification {
            book_title: wrong_book.to_owned(),
            chapter_number: Some(1),
            chapter_title: title.to_owned(),
            output_basename: title.to_owned(),
            matched_toc_index: Some(toc_index),
            reasoning: "Test".to_owned(),
        },
        RawMergeSuggestion {
            track_order: vec![1],
            between_track_pauses: Vec::new(),
            internal_splits: Vec::new(),
            metadata: SuggestedMetadata {
                title: "Kapitel 1".to_owned(),
                album: "Morgenröte".to_owned(),
                artist: "Friedrich Nietzsche".to_owned(),
                album_artist: "Friedrich Nietzsche".to_owned(),
                description:
                    "Friedrich Nietzsche: Morgenröthe - Gedanken über die moralischen Vorurtheile"
                        .to_owned(),
                track_number: Some(1),
                output_filename: format!("{title}.mp3"),
            },
            notes: Vec::new(),
        },
    )
}

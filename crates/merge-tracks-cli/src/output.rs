//! Formatierung von Plan-Zusammenfassungen und Fortschrittsereignissen für das Terminal.

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use merge_tracks_core::{
    AudioMetadata, Confidence, ExportProgress, FfmpegCommandSpec, InternalSplit, MergePlan,
    PipelineEvent, PipelineWarning, TrackInfo, format_pause_with_original,
};

/// Daten zur Anzeige einer vollständigen Plan-Zusammenfassung auf `stdout`.
#[derive(Debug)]
pub struct SummaryContext<'a> {
    /// Der anzuzeigende `MergePlan`.
    pub plan: &'a MergePlan,
    /// Aufgelöster Ausgabepfad.
    pub output_path: &'a Path,
    /// Vorbereitete `ffmpeg`-Befehlsspezifikation.
    pub command_spec: &'a FfmpegCommandSpec,
    /// Gesammelte Pipeline-Warnungen.
    pub warnings: &'a [PipelineWarning],
    /// Optionale Hinweise der LLM-Analyse.
    pub llm_notes: &'a [String],
    /// Optionale Bezeichnung der genutzten Transcript-Quelle.
    pub transcript_label: Option<&'a str>,
}

/// Formatiert den vollständigen Plan samt Metadaten, Warnungen und `ffmpeg`-Befehl.
#[must_use]
pub fn format_plan_summary(ctx: &SummaryContext<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== Merge-Plan ===");
    if let Some(label) = ctx.transcript_label {
        let _ = writeln!(out, "Transcript: {label}");
    }
    let _ = writeln!(out, "Zieldatei: {}", ctx.output_path.display());
    let _ = writeln!(
        out,
        "Gesamtdauer (erwartet): {:.2} s",
        ctx.plan.total_duration_sec()
    );
    write_cover_line(&mut out, ctx.plan);
    write_tracks_section(&mut out, &ctx.plan.tracks);
    write_between_pauses_section(&mut out, ctx.plan);
    write_internal_splits_section(&mut out, ctx.plan);
    write_metadata_section(&mut out, &ctx.plan.metadata);
    write_notes_and_warnings(&mut out, ctx.llm_notes, ctx.warnings);
    let _ = writeln!(out, "\nFFmpeg-Befehl:");
    let _ = writeln!(out, "{}", ctx.command_spec.format_multiline_preview());
    out
}

/// Schreibt strukturierte Pipeline-Fortschrittsmeldungen kompakt nach `stderr`.
#[derive(Debug)]
pub struct ProgressPrinter<'a, W: Write> {
    writer: &'a mut W,
    last_percent_bucket: Option<u8>,
}

impl<'a, W: Write> ProgressPrinter<'a, W> {
    /// Erzeugt einen neuen [`ProgressPrinter`] für den angegebenen Writer.
    pub fn new(writer: &'a mut W) -> Self {
        Self {
            writer,
            last_percent_bucket: None,
        }
    }

    /// Formatiert und schreibt ein einzelnes [`PipelineEvent`], sofern darstellbar.
    pub fn handle_event(&mut self, event: &PipelineEvent) {
        if let Some(line) = self.format_event(event) {
            let _ = writeln!(self.writer, "{line}");
        }
    }

    fn format_event(&mut self, event: &PipelineEvent) -> Option<String> {
        match event {
            PipelineEvent::StageStarted { stage, message } => Some(format!("[{stage}] {message}")),
            PipelineEvent::StageProgress {
                stage,
                current,
                total,
                detail,
            } => Some(format!("[{stage}] ({current}/{total}) {detail}")),
            PipelineEvent::StageCompleted { stage, message } => {
                Some(format!("[{stage}] Fertig: {message}"))
            }
            PipelineEvent::Warning { stage, message } => {
                Some(format!("[WARNUNG:{stage}] {message}"))
            }
            PipelineEvent::ExportProgress(progress) => self.format_export_progress(progress),
        }
    }

    fn format_export_progress(&mut self, progress: &ExportProgress) -> Option<String> {
        if progress.finished {
            self.last_percent_bucket = Some(100);
            return Some(format!(
                "[FFmpeg-Export] 100% ({:.2} s / {:.2} s)",
                progress.out_time_sec, progress.total_duration_sec
            ));
        }
        let fraction = progress.fraction?;
        let percent = (fraction.clamp(0.0, 1.0) * 100.0).floor() as u8;
        let bucket = (percent / 10) * 10;
        if self.last_percent_bucket == Some(bucket) {
            return None;
        }
        self.last_percent_bucket = Some(bucket);
        let speed_suffix = progress
            .speed
            .map_or_else(String::new, |speed| format!(" ({speed:.1}x)"));
        Some(format!(
            "[FFmpeg-Export] {percent}% ({:.2} s / {:.2} s){speed_suffix}",
            progress.out_time_sec, progress.total_duration_sec
        ))
    }
}

pub(crate) fn write_cover_line(out: &mut String, plan: &MergePlan) {
    match &plan.encoding.cover_path {
        Some(path) => {
            let _ = writeln!(out, "Cover: {}", path.display());
        }
        None => {
            let _ = writeln!(out, "Cover: (keins)");
        }
    }
}

fn write_tracks_section(out: &mut String, tracks: &[TrackInfo]) {
    let _ = writeln!(out, "\nTracks ({}):", tracks.len());
    for track in tracks {
        let name = track
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?");
        let _ = writeln!(
            out,
            "  - Track {}: {} ({:.2} s, {} Hz, {}, {} Stille-Kandidat(en))",
            track.index,
            name,
            track.duration_sec,
            track.sample_rate,
            track.channel_layout,
            track.silence_intervals.len()
        );
    }
}

fn write_between_pauses_section(out: &mut String, plan: &MergePlan) {
    let pauses = &plan.between_track_pauses;
    let _ = writeln!(out, "\nPausen zwischen Tracks ({}):", pauses.len());
    if pauses.is_empty() {
        let _ = writeln!(out, "  (keine)");
        return;
    }
    for pause in pauses {
        let reason = optional_dash(&pause.reason);
        let original = plan.existing_silence_after_track(pause.after_track_index);
        let _ = writeln!(
            out,
            "  - Nach Track {}: {} – {reason}",
            pause.after_track_index,
            format_pause_with_original(pause.duration_sec, original)
        );
    }
}

fn write_internal_splits_section(out: &mut String, plan: &MergePlan) {
    let splits = &plan.internal_splits;
    let _ = writeln!(out, "\nInterne Schnitt-/Pausenpunkte ({}):", splits.len());
    if splits.is_empty() {
        let _ = writeln!(out, "  (keine)");
        return;
    }
    for split in splits {
        let confidence = format_confidence(split.confidence);
        let _ = writeln!(
            out,
            "  - Track {} @ {:.2} s (LLM {:.2} s): {} [{confidence}] – {}",
            split.track_index,
            split.snapped_timestamp_sec,
            split.llm_timestamp_sec,
            format_pause_with_original(
                split.pause_duration_sec,
                plan.existing_silence_at_split(split)
            ),
            optional_dash(&split.reason)
        );
        write_split_details(out, split);
    }
}

fn write_split_details(out: &mut String, split: &InternalSplit) {
    if !split.anchor_before.is_empty() || !split.anchor_after.is_empty() {
        let _ = writeln!(
            out,
            "      Anker: \"{}\" | \"{}\"",
            split.anchor_before, split.anchor_after
        );
    }
    if let Some(warning) = &split.warning {
        let _ = writeln!(out, "      WARNUNG: {warning}");
    }
}

pub(crate) fn write_metadata_section(out: &mut String, metadata: &AudioMetadata) {
    let _ = writeln!(out, "\nID3v2.3-Metadaten:");
    let _ = writeln!(out, "  title: {}", optional_dash(&metadata.title));
    let _ = writeln!(out, "  album: {}", optional_dash(&metadata.album));
    let _ = writeln!(out, "  artist: {}", optional_dash(&metadata.artist));
    let _ = writeln!(
        out,
        "  album_artist: {}",
        optional_dash(&metadata.album_artist)
    );
    let _ = writeln!(
        out,
        "  description: {}",
        optional_dash(&metadata.description)
    );
    let track_str = metadata
        .track_number
        .map_or_else(|| "–".to_owned(), |num| num.to_string());
    let _ = writeln!(out, "  track: {track_str}");
    let _ = writeln!(out, "  output_filename: {}", metadata.output_filename);
}

fn write_notes_and_warnings(out: &mut String, notes: &[String], warnings: &[PipelineWarning]) {
    if !notes.is_empty() {
        let _ = writeln!(out, "\nLLM-Hinweise ({}):", notes.len());
        for note in notes {
            let _ = writeln!(out, "  - {note}");
        }
    }
    if !warnings.is_empty() {
        let _ = writeln!(out, "\nWarnungen ({}):", warnings.len());
        for warning in warnings {
            let _ = writeln!(out, "  - {warning}");
        }
    }
}

pub(crate) fn format_confidence(confidence: Confidence) -> &'static str {
    match confidence {
        Confidence::High => "hoch",
        Confidence::Medium => "mittel",
        Confidence::Low => "NIEDRIG",
    }
}

pub(crate) fn optional_dash(value: &str) -> &str {
    if value.trim().is_empty() {
        "–"
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_tracks_core::{ExportOptions, PipelineStage, build_ffmpeg_command};
    use std::path::PathBuf;

    #[test]
    fn progress_printer_throttles_export_progress_buckets() {
        let mut buf = Vec::new();
        let mut printer = ProgressPrinter::new(&mut buf);
        for (sec, finished) in [(0.5, false), (0.56, false), (1.5, false), (2.0, true)] {
            printer.handle_event(&PipelineEvent::ExportProgress(ExportProgress {
                out_time_sec: sec,
                total_duration_sec: 2.0,
                fraction: Some(sec / 2.0),
                speed: Some(10.0),
                total_size_bytes: None,
                finished,
            }));
        }
        printer.handle_event(&PipelineEvent::Warning {
            stage: PipelineStage::Discovery,
            message: "Lücke erkannt".to_owned(),
        });

        let text = String::from_utf8(buf).expect("utf-8");
        assert!(text.contains("25%"));
        assert!(!text.contains("28%"), "same 10% bucket must wait");
        assert!(text.contains("75%"));
        assert!(text.contains("100%"));
        assert!(text.contains("[WARNUNG:Track-Erkennung] Lücke erkannt"));
    }

    #[test]
    fn format_plan_summary_includes_splits_metadata_warnings_and_command() {
        let track = TrackInfo {
            index: 1,
            path: PathBuf::from("track1.mp3"),
            duration_sec: 5.0,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(320_000),
            silence_intervals: Vec::new(),
        };
        let mut plan = MergePlan::new(
            vec![track],
            AudioMetadata {
                title: "Kapitel 1".to_owned(),
                album: "Buch".to_owned(),
                artist: "Autor".to_owned(),
                album_artist: "Autor".to_owned(),
                description: "Buch - Kapitel 1".to_owned(),
                track_number: Some(2),
                output_filename: "Buch - Kapitel 1.mp3".to_owned(),
            },
            merge_tracks_core::EncodingProfile::default(),
        );
        plan.internal_splits.push(InternalSplit {
            track_index: 1,
            llm_timestamp_sec: 2.4,
            snapped_timestamp_sec: 2.1,
            pause_duration_sec: 1.5,
            anchor_before: "Ende.".to_owned(),
            anchor_after: "Anfang.".to_owned(),
            reason: "Absatz".to_owned(),
            confidence: Confidence::Low,
            warning: Some("Kein Stille-Tal".to_owned()),
        });
        let out_path = PathBuf::from("out/Buch - Kapitel 1.mp3");
        let spec = build_ffmpeg_command(&plan, &out_path, &ExportOptions::default())
            .expect("command spec");
        let warnings = vec![PipelineWarning {
            stage: PipelineStage::TranscriptFetch,
            message: "Hinweis".to_owned(),
        }];
        let notes = vec!["LLM-Notiz".to_owned()];

        let summary = format_plan_summary(&SummaryContext {
            plan: &plan,
            output_path: &out_path,
            command_spec: &spec,
            warnings: &warnings,
            llm_notes: &notes,
            transcript_label: Some("book.txt"),
        });
        assert!(summary.contains("Transcript: book.txt"));
        assert!(summary.contains("NIEDRIG"));
        assert!(summary.contains("WARNUNG: Kein Stille-Tal"));
        assert!(summary.contains("LLM-Notiz"));
        assert!(summary.contains("ffmpeg"));
    }
}

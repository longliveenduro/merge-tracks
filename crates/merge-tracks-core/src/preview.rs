//! Audio-Vorschau (±3 s um einen Schnittpunkt) mit simulierter Pause via `ffmpeg`.
//!
//! Erzeugt eine temporäre PCM-WAV-Datei für das schnelle, direkte Gegenhören
//! einzelner interner Splits oder externer Pausen zwischen Tracks in der GUI.
//! [`PreviewClip`] besitzt die zugrunde liegende [`NamedTempFile`], sodass die
//! temporäre Datei beim `Drop` automatisch bereinigt wird.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tempfile::NamedTempFile;
use tokio::process::Command;

use crate::audio::DEFAULT_FFMPEG_BIN;
use crate::ffmpeg::{
    FfmpegError, format_ffmpeg_seconds, format_micro_fades, map_spawn_error, truncate_stderr,
    validate_encoding_for_ffmpeg,
};
use crate::model::{EncodingProfile, MergePlan, TrackInfo};

/// Standard-Vorschaufenster vor und nach dem Schnittpunkt (in Sekunden).
pub const DEFAULT_PREVIEW_WINDOW_SEC: f64 = 3.0;

/// Zielposition für die Audio-Vorschau innerhalb eines [`MergePlan`].
#[derive(Debug, Clone, PartialEq)]
pub enum PreviewTarget {
    /// Interner Schnittpunkt innerhalb eines einzelnen Tracks.
    InternalSplit {
        /// Index des betroffenen Tracks.
        track_index: u32,
        /// Zielzeitstempel innerhalb des Tracks in Sekunden.
        timestamp_sec: f64,
        /// Zusätzlich eingefügte Pause in Sekunden (`0.0` = unverändert).
        pause_duration_sec: f64,
    },
    /// Übergang zwischen einem Track und dem in Plan-Reihenfolge nächsten Track.
    BetweenTracks {
        /// Index des vorangehenden Tracks.
        after_track_index: u32,
        /// Zusätzlich eingefügte Pause in Sekunden (`0.0` = unverändert).
        pause_duration_sec: f64,
    },
}

/// Laufzeitoptionen für die Erzeugung eines Vorschau-Clips.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewOptions {
    /// Programmname oder Pfad zu `ffmpeg`.
    pub ffmpeg_bin: PathBuf,
    /// Zeitfenster jeweils vor und nach dem Schnittpunkt in Sekunden.
    pub window_sec: f64,
    /// Mikro-Fade an neu erzeugten Schnittkanten in Millisekunden.
    pub micro_fade_ms: u32,
}

impl Default for PreviewOptions {
    fn default() -> Self {
        Self {
            ffmpeg_bin: PathBuf::from(DEFAULT_FFMPEG_BIN),
            window_sec: DEFAULT_PREVIEW_WINDOW_SEC,
            micro_fade_ms: 10,
        }
    }
}

impl PreviewOptions {
    /// Übernimmt den Mikro-Fade-Wert aus einem [`EncodingProfile`].
    #[must_use]
    pub fn from_encoding(encoding: &EncodingProfile) -> Self {
        Self {
            micro_fade_ms: encoding.micro_fade_ms,
            ..Self::default()
        }
    }

    /// Setzt einen expliziten Pfad oder Programmnamen für `ffmpeg`.
    #[must_use]
    pub fn with_ffmpeg_bin(mut self, binary: impl Into<PathBuf>) -> Self {
        self.ffmpeg_bin = binary.into();
        self
    }

    /// Setzt das Zeitfenster vor und nach dem Schnittpunkt in Sekunden.
    #[must_use]
    pub fn with_window_sec(mut self, window_sec: f64) -> Self {
        self.window_sec = window_sec;
        self
    }

    /// Setzt den Mikro-Fade an neu erzeugten Schnittkanten in Millisekunden.
    #[must_use]
    pub fn with_micro_fade_ms(mut self, micro_fade_ms: u32) -> Self {
        self.micro_fade_ms = micro_fade_ms;
        self
    }
}

/// Vollständig berechnete Spezifikation für den `ffmpeg`-Vorschau-Render.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewSpec {
    /// Geordnete Liste der Eingabe-Audiodateien (1 für internen Split, 2 für Track-Grenze).
    pub input_paths: Vec<PathBuf>,
    /// Gebauter `ffmpeg`-Filter-Graph mit Ausgang `[out]`.
    pub filter_graph: String,
    /// Dauer des Ausschnitts vor der Pause in Sekunden.
    pub pre_duration_sec: f64,
    /// Eingefügte zusätzliche Pausendauer in Sekunden.
    pub pause_duration_sec: f64,
    /// Dauer des Ausschnitts nach der Pause in Sekunden.
    pub post_duration_sec: f64,
    /// Erwartete Gesamtdauer der Vorschau-Datei in Sekunden.
    pub total_duration_sec: f64,
    /// Ziel-Abtastrate in Hz.
    pub sample_rate: u32,
    /// Ziel-Kanallayout (z. B. `"stereo"`).
    pub channel_layout: String,
}

/// Gerenderter, temporärer Audio-Vorschau-Clip (WAV/PCM).
///
/// Beim Verlassen des Gültigkeitsbereichs wird die temporäre WAV-Datei gelöscht.
#[derive(Debug)]
pub struct PreviewClip {
    file: NamedTempFile,
    /// Spezifikation, mit der dieser Clip gerendert wurde.
    pub spec: PreviewSpec,
}

impl PreviewClip {
    /// Pfad zur gerenderten temporären WAV-Datei.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.file.path()
    }

    /// Erwartete Gesamtdauer des Vorschau-Clips in Sekunden.
    #[must_use]
    pub fn total_duration_sec(&self) -> f64 {
        self.spec.total_duration_sec
    }
}

/// Baut die [`PreviewSpec`] für einen internen Split oder eine Track-Grenze.
pub fn build_preview_spec(
    plan: &MergePlan,
    target: &PreviewTarget,
    options: &PreviewOptions,
) -> Result<PreviewSpec, FfmpegError> {
    plan.validate()?;
    validate_encoding_for_ffmpeg(&plan.encoding)?;
    validate_window_sec(options.window_sec)?;

    match target {
        PreviewTarget::InternalSplit {
            track_index,
            timestamp_sec,
            pause_duration_sec,
        } => build_internal_split_spec(
            plan,
            *track_index,
            *timestamp_sec,
            *pause_duration_sec,
            options,
        ),
        PreviewTarget::BetweenTracks {
            after_track_index,
            pause_duration_sec,
        } => build_between_tracks_spec(plan, *after_track_index, *pause_duration_sec, options),
    }
}

/// Rendert einen Vorschau-Clip als temporäre PCM-WAV-Datei via `ffmpeg`.
pub async fn render_preview_clip(
    plan: &MergePlan,
    target: &PreviewTarget,
    options: &PreviewOptions,
) -> Result<PreviewClip, FfmpegError> {
    let spec = build_preview_spec(plan, target, options)?;
    validate_preview_inputs(&spec.input_paths)?;
    let temp_wav = create_temp_wav()?;
    let args = build_preview_args(&spec, temp_wav.path());

    let output = Command::new(&options.ffmpeg_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|source| map_spawn_error(&options.ffmpeg_bin, source))?;

    if !output.status.success() {
        return Err(FfmpegError::CommandFailed {
            status_code: output.status.code(),
            stderr: truncate_stderr(&output.stderr),
        });
    }
    Ok(PreviewClip {
        file: temp_wav,
        spec,
    })
}

fn validate_window_sec(window_sec: f64) -> Result<(), FfmpegError> {
    if !window_sec.is_finite() || window_sec <= 0.0 {
        return Err(FfmpegError::InvalidPreviewTarget {
            reason: format!("Vorschaufenster muss endlich und > 0 s sein (gefunden: {window_sec})"),
        });
    }
    Ok(())
}

fn validate_pause_duration(pause_duration_sec: f64) -> Result<(), FfmpegError> {
    if !pause_duration_sec.is_finite() || pause_duration_sec < 0.0 {
        return Err(FfmpegError::InvalidPreviewTarget {
            reason: format!(
                "Pausendauer muss endlich und >= 0 s sein (gefunden: {pause_duration_sec})"
            ),
        });
    }
    Ok(())
}

fn build_internal_split_spec(
    plan: &MergePlan,
    track_index: u32,
    timestamp_sec: f64,
    pause_duration_sec: f64,
    options: &PreviewOptions,
) -> Result<PreviewSpec, FfmpegError> {
    validate_pause_duration(pause_duration_sec)?;
    let track = find_track(plan, track_index)?;
    validate_split_timestamp(track, timestamp_sec)?;

    let pre_start = (timestamp_sec - options.window_sec).max(0.0);
    let pre_duration_sec = timestamp_sec - pre_start;
    let post_end = (timestamp_sec + options.window_sec).min(track.duration_sec);
    let post_duration_sec = post_end - timestamp_sec;
    let filter_graph = if pause_duration_sec <= 0.0 {
        format_continuous_split_graph(&plan.encoding, pre_start, post_end)
    } else {
        let fade_sec = f64::from(options.micro_fade_ms) / 1000.0;
        let bounds = SplitGraphBounds {
            pre_start,
            timestamp_sec,
            post_end,
            pre_duration_sec,
            post_duration_sec,
            pause_duration_sec,
            fade_sec,
        };
        format_paused_split_graph(&plan.encoding, &bounds)
    };

    Ok(PreviewSpec {
        input_paths: vec![track.path.clone()],
        filter_graph,
        pre_duration_sec,
        pause_duration_sec,
        post_duration_sec,
        total_duration_sec: pre_duration_sec + pause_duration_sec + post_duration_sec,
        sample_rate: plan.encoding.sample_rate,
        channel_layout: plan.encoding.channel_layout.clone(),
    })
}

fn build_between_tracks_spec(
    plan: &MergePlan,
    after_track_index: u32,
    pause_duration_sec: f64,
    options: &PreviewOptions,
) -> Result<PreviewSpec, FfmpegError> {
    validate_pause_duration(pause_duration_sec)?;
    let (current, next) = find_adjacent_tracks(plan, after_track_index)?;

    let pre_start = (current.duration_sec - options.window_sec).max(0.0);
    let pre_duration_sec = current.duration_sec - pre_start;
    let post_end = options.window_sec.min(next.duration_sec);
    let post_duration_sec = post_end;
    let filter_graph =
        format_between_tracks_graph(&plan.encoding, pre_start, post_end, pause_duration_sec);

    Ok(PreviewSpec {
        input_paths: vec![current.path.clone(), next.path.clone()],
        filter_graph,
        pre_duration_sec,
        pause_duration_sec,
        post_duration_sec,
        total_duration_sec: pre_duration_sec + pause_duration_sec + post_duration_sec,
        sample_rate: plan.encoding.sample_rate,
        channel_layout: plan.encoding.channel_layout.clone(),
    })
}

fn find_track(plan: &MergePlan, track_index: u32) -> Result<&TrackInfo, FfmpegError> {
    plan.tracks
        .iter()
        .find(|track| track.index == track_index)
        .ok_or_else(|| FfmpegError::InvalidPreviewTarget {
            reason: format!("Track {track_index} ist im MergePlan nicht vorhanden"),
        })
}

fn find_adjacent_tracks(
    plan: &MergePlan,
    after_track_index: u32,
) -> Result<(&TrackInfo, &TrackInfo), FfmpegError> {
    let Some(pos) = plan
        .tracks
        .iter()
        .position(|track| track.index == after_track_index)
    else {
        return Err(FfmpegError::InvalidPreviewTarget {
            reason: format!("Track {after_track_index} ist im MergePlan nicht vorhanden"),
        });
    };
    let Some(next) = plan.tracks.get(pos + 1) else {
        return Err(FfmpegError::InvalidPreviewTarget {
            reason: format!("Nach Track {after_track_index} folgt kein weiterer Track"),
        });
    };
    Ok((&plan.tracks[pos], next))
}

fn validate_split_timestamp(track: &TrackInfo, timestamp_sec: f64) -> Result<(), FfmpegError> {
    if !timestamp_sec.is_finite() || timestamp_sec <= 0.0 || timestamp_sec >= track.duration_sec {
        return Err(FfmpegError::InvalidSplitTimestamp {
            track_index: track.index,
            timestamp_sec,
            track_duration_sec: track.duration_sec,
        });
    }
    Ok(())
}

struct SplitGraphBounds {
    pre_start: f64,
    timestamp_sec: f64,
    post_end: f64,
    pre_duration_sec: f64,
    post_duration_sec: f64,
    pause_duration_sec: f64,
    fade_sec: f64,
}

fn format_continuous_split_graph(
    encoding: &EncodingProfile,
    pre_start: f64,
    post_end: f64,
) -> String {
    format!(
        "[0:a]aformat=sample_rates={}:channel_layouts={},atrim=start={}:end={},asetpts=PTS-STARTPTS[out]",
        encoding.sample_rate,
        encoding.channel_layout,
        format_ffmpeg_seconds(pre_start),
        format_ffmpeg_seconds(post_end),
    )
}

fn format_paused_split_graph(encoding: &EncodingProfile, bounds: &SplitGraphBounds) -> String {
    let pre_fade = format_micro_fades(bounds.fade_sec, bounds.pre_duration_sec, false, true);
    let post_fade = format_micro_fades(bounds.fade_sec, bounds.post_duration_sec, true, false);
    let format_chain = format!(
        "[0:a]aformat=sample_rates={}:channel_layouts={},asplit=2[in0][in1]",
        encoding.sample_rate, encoding.channel_layout
    );
    let pre_chain = format!(
        "[in0]atrim=start={}:end={},asetpts=PTS-STARTPTS{pre_fade}[pre]",
        format_ffmpeg_seconds(bounds.pre_start),
        format_ffmpeg_seconds(bounds.timestamp_sec),
    );
    let pause_chain = format_pause_chain(encoding, bounds.pause_duration_sec);
    let post_chain = format!(
        "[in1]atrim=start={}:end={},asetpts=PTS-STARTPTS{post_fade}[post]",
        format_ffmpeg_seconds(bounds.timestamp_sec),
        format_ffmpeg_seconds(bounds.post_end),
    );
    format!(
        "{format_chain};{pre_chain};{pause_chain};{post_chain};[pre][pause][post]concat=n=3:v=0:a=1[out]"
    )
}

fn format_between_tracks_graph(
    encoding: &EncodingProfile,
    pre_start: f64,
    post_end: f64,
    pause_duration_sec: f64,
) -> String {
    let pre_chain = format!(
        "[0:a]aformat=sample_rates={}:channel_layouts={},atrim=start={},asetpts=PTS-STARTPTS[pre]",
        encoding.sample_rate,
        encoding.channel_layout,
        format_ffmpeg_seconds(pre_start),
    );
    let post_chain = format!(
        "[1:a]aformat=sample_rates={}:channel_layouts={},atrim=start=0:end={},asetpts=PTS-STARTPTS[post]",
        encoding.sample_rate,
        encoding.channel_layout,
        format_ffmpeg_seconds(post_end),
    );
    if pause_duration_sec <= 0.0 {
        return format!("{pre_chain};{post_chain};[pre][post]concat=n=2:v=0:a=1[out]");
    }
    let pause_chain = format_pause_chain(encoding, pause_duration_sec);
    format!("{pre_chain};{pause_chain};{post_chain};[pre][pause][post]concat=n=3:v=0:a=1[out]")
}

fn format_pause_chain(encoding: &EncodingProfile, pause_duration_sec: f64) -> String {
    format!(
        "anullsrc=r={}:cl={},atrim=duration={},asetpts=PTS-STARTPTS[pause]",
        encoding.sample_rate,
        encoding.channel_layout,
        format_ffmpeg_seconds(pause_duration_sec),
    )
}

fn validate_preview_inputs(paths: &[PathBuf]) -> Result<(), FfmpegError> {
    for path in paths {
        if !path.is_file() {
            return Err(FfmpegError::InputFileNotFound {
                role: "Track",
                path: path.clone(),
            });
        }
    }
    Ok(())
}

fn create_temp_wav() -> Result<NamedTempFile, FfmpegError> {
    tempfile::Builder::new()
        .prefix(".merge-tracks-preview-")
        .suffix(".wav")
        .tempfile()
        .map_err(|source| FfmpegError::TempFileFailed {
            dir: std::env::temp_dir(),
            source,
        })
}

fn build_preview_args(spec: &PreviewSpec, output_path: &Path) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("-y"),
        OsString::from("-hide_banner"),
        OsString::from("-nostats"),
        OsString::from("-loglevel"),
        OsString::from("error"),
    ];
    for input in &spec.input_paths {
        args.push(OsString::from("-i"));
        args.push(input.as_os_str().to_os_string());
    }
    args.push(OsString::from("-filter_complex"));
    args.push(OsString::from(&spec.filter_graph));
    args.push(OsString::from("-map"));
    args.push(OsString::from("[out]"));
    args.push(OsString::from("-c:a"));
    args.push(OsString::from("pcm_s16le"));
    args.push(OsString::from("-f"));
    args.push(OsString::from("wav"));
    args.push(output_path.as_os_str().to_os_string());
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AudioMetadata;

    fn sample_plan() -> MergePlan {
        let tracks = vec![
            TrackInfo {
                index: 1,
                path: PathBuf::from("track1.mp3"),
                duration_sec: 12.0,
                sample_rate: 44_100,
                channel_layout: "stereo".to_owned(),
                codec: Some("mp3".to_owned()),
                bitrate_bps: Some(320_000),
                silence_intervals: Vec::new(),
            },
            TrackInfo {
                index: 2,
                path: PathBuf::from("track2.mp3"),
                duration_sec: 2.0,
                sample_rate: 22_050,
                channel_layout: "mono".to_owned(),
                codec: Some("mp3".to_owned()),
                bitrate_bps: Some(128_000),
                silence_intervals: Vec::new(),
            },
        ];
        MergePlan::new(tracks, AudioMetadata::default(), EncodingProfile::default())
    }

    #[test]
    fn internal_split_spec_builds_paused_and_continuous_graphs() {
        let plan = sample_plan();
        let options = PreviewOptions::default();

        let paused = build_preview_spec(
            &plan,
            &PreviewTarget::InternalSplit {
                track_index: 1,
                timestamp_sec: 6.0,
                pause_duration_sec: 1.5,
            },
            &options,
        )
        .expect("paused spec");
        assert_eq!(paused.input_paths.len(), 1);
        assert!((paused.pre_duration_sec - 3.0).abs() < 1e-9);
        assert!((paused.pause_duration_sec - 1.5).abs() < 1e-9);
        assert!((paused.post_duration_sec - 3.0).abs() < 1e-9);
        assert!((paused.total_duration_sec - 7.5).abs() < 1e-9);
        for expected in [
            "asplit=2",
            "anullsrc=r=44100:cl=stereo",
            "afade=t=out",
            "afade=t=in",
            "concat=n=3:v=0:a=1[out]",
        ] {
            assert!(
                paused.filter_graph.contains(expected),
                "missing {expected} in {}",
                paused.filter_graph
            );
        }

        let continuous = build_preview_spec(
            &plan,
            &PreviewTarget::InternalSplit {
                track_index: 1,
                timestamp_sec: 6.0,
                pause_duration_sec: 0.0,
            },
            &options,
        )
        .expect("continuous spec");
        assert!((continuous.total_duration_sec - 6.0).abs() < 1e-9);
        assert!(!continuous.filter_graph.contains("anullsrc"));
        assert!(continuous.filter_graph.contains("atrim=start=3:end=9"));
    }

    #[test]
    fn internal_split_spec_clamps_to_track_edges() {
        let plan = sample_plan();
        let options = PreviewOptions::default();

        let near_start = build_preview_spec(
            &plan,
            &PreviewTarget::InternalSplit {
                track_index: 1,
                timestamp_sec: 1.0,
                pause_duration_sec: 0.5,
            },
            &options,
        )
        .expect("near start");
        assert!((near_start.pre_duration_sec - 1.0).abs() < 1e-9);
        assert!((near_start.post_duration_sec - 3.0).abs() < 1e-9);
        assert!((near_start.total_duration_sec - 4.5).abs() < 1e-9);

        let near_end = build_preview_spec(
            &plan,
            &PreviewTarget::InternalSplit {
                track_index: 1,
                timestamp_sec: 11.2,
                pause_duration_sec: 0.0,
            },
            &options,
        )
        .expect("near end");
        assert!((near_end.pre_duration_sec - 3.0).abs() < 1e-9);
        assert!((near_end.post_duration_sec - 0.8).abs() < 1e-9);
        assert!((near_end.total_duration_sec - 3.8).abs() < 1e-9);
    }

    #[test]
    fn between_tracks_spec_handles_pause_zero_and_short_next_track() {
        let plan = sample_plan();
        let options = PreviewOptions::default();

        let paused = build_preview_spec(
            &plan,
            &PreviewTarget::BetweenTracks {
                after_track_index: 1,
                pause_duration_sec: 2.0,
            },
            &options,
        )
        .expect("between paused");
        assert_eq!(paused.input_paths.len(), 2);
        assert!((paused.pre_duration_sec - 3.0).abs() < 1e-9);
        assert!((paused.post_duration_sec - 2.0).abs() < 1e-9);
        assert!((paused.total_duration_sec - 7.0).abs() < 1e-9);
        assert!(paused.filter_graph.contains("concat=n=3:v=0:a=1[out]"));

        let unpaused = build_preview_spec(
            &plan,
            &PreviewTarget::BetweenTracks {
                after_track_index: 1,
                pause_duration_sec: 0.0,
            },
            &options,
        )
        .expect("between unpaused");
        assert!((unpaused.total_duration_sec - 5.0).abs() < 1e-9);
        assert!(unpaused.filter_graph.contains("concat=n=2:v=0:a=1[out]"));
        assert!(!unpaused.filter_graph.contains("anullsrc"));
    }

    #[test]
    fn build_preview_spec_rejects_invalid_targets_and_options() {
        let plan = sample_plan();
        let options = PreviewOptions::default();

        assert!(matches!(
            build_preview_spec(
                &plan,
                &PreviewTarget::InternalSplit {
                    track_index: 99,
                    timestamp_sec: 1.0,
                    pause_duration_sec: 1.0,
                },
                &options,
            ),
            Err(FfmpegError::InvalidPreviewTarget { .. })
        ));
        assert!(matches!(
            build_preview_spec(
                &plan,
                &PreviewTarget::InternalSplit {
                    track_index: 1,
                    timestamp_sec: 0.0,
                    pause_duration_sec: 1.0,
                },
                &options,
            ),
            Err(FfmpegError::InvalidSplitTimestamp { .. })
        ));
        assert!(matches!(
            build_preview_spec(
                &plan,
                &PreviewTarget::BetweenTracks {
                    after_track_index: 2,
                    pause_duration_sec: 1.0,
                },
                &options,
            ),
            Err(FfmpegError::InvalidPreviewTarget { .. })
        ));
        assert!(matches!(
            build_preview_spec(
                &plan,
                &PreviewTarget::BetweenTracks {
                    after_track_index: 1,
                    pause_duration_sec: -0.5,
                },
                &options,
            ),
            Err(FfmpegError::InvalidPreviewTarget { .. })
        ));
        assert!(matches!(
            build_preview_spec(
                &plan,
                &PreviewTarget::BetweenTracks {
                    after_track_index: 1,
                    pause_duration_sec: 1.0,
                },
                &PreviewOptions::default().with_window_sec(0.0),
            ),
            Err(FfmpegError::InvalidPreviewTarget { .. })
        ));
    }
}

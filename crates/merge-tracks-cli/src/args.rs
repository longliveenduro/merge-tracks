//! Befehlszeilenargumente für `merge-tracks` via `clap`.

use std::path::PathBuf;

use clap::{ArgAction, Parser};
use merge_tracks_core::{APP_NAME, VERSION};

/// Befehlszeilenargumente für `merge-tracks`.
#[derive(Debug, Parser)]
#[command(
    name = APP_NAME,
    version = VERSION,
    about = "Führt Hörbuch-MP3-Tracks mit kontextsensiblen Pausen und Metadaten zusammen"
)]
pub struct Cli {
    /// Verzeichnis mit den durchnummerierten `track{i}.mp3`-Dateien.
    #[arg(long, value_name = "DIR", required_unless_present = "from_plan")]
    pub dir: Option<PathBuf>,

    /// Google-Doc-URL (öffentlich geteilt) oder Pfad zu einem Transcript.
    #[arg(
        long,
        value_name = "URL",
        conflicts_with_all = ["transcript_file", "from_plan"]
    )]
    pub doc: Option<String>,

    /// Pfad zu einer lokalen Transcript-Datei (`.txt`, `.md`, `.markdown`).
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["doc", "from_plan"]
    )]
    pub transcript_file: Option<PathBuf>,

    /// Inline-Prompt-Template (überschreibt Konfiguration).
    #[arg(
        long,
        value_name = "TEXT",
        conflicts_with_all = ["prompt_file", "from_plan"]
    )]
    pub prompt: Option<String>,

    /// Datei mit benutzerdefiniertem Prompt-Template.
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["prompt", "from_plan"]
    )]
    pub prompt_file: Option<PathBuf>,

    /// Expliziter Pfad zu einem Cover-Bild (`cover.png` / `cover.jpg`).
    #[arg(long, value_name = "FILE", conflicts_with = "from_plan")]
    pub cover: Option<PathBuf>,

    /// Ausgabepfad (Zieldatei oder Zielverzeichnis).
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Vorhandene Zieldatei überschreiben.
    #[arg(long)]
    pub overwrite: bool,

    /// Export ohne Rückfrage direkt starten (bricht bei `Confidence::Low` ab).
    #[arg(long, conflicts_with = "dry_run")]
    pub auto: bool,

    /// Nur Plan und reproduzierbaren `ffmpeg`-Befehl ausgeben (ohne Audio-Export).
    #[arg(long, conflicts_with = "auto")]
    pub dry_run: bool,

    /// Erzeugten (oder geladenen) `MergePlan` als JSON/TOML speichern.
    #[arg(long, value_name = "FILE")]
    pub export_plan: Option<PathBuf>,

    /// Gespeicherten `MergePlan` deterministisch ohne LLM-Aufruf exportieren.
    #[arg(long, value_name = "FILE")]
    pub from_plan: Option<PathBuf>,

    /// LLM-Modellbezeichner überschreiben (z. B. `gemini-3.8-flash`).
    #[arg(long, value_name = "MODEL", conflicts_with = "from_plan")]
    pub model: Option<String>,

    /// Ausführlichere Log-Ausgaben auf `stderr` (`-v` Debug, `-vv` Trace).
    #[arg(short, long, action = ArgAction::Count)]
    pub verbose: u8,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_full_analysis_flags() {
        let cli = Cli::try_parse_from([
            "merge-tracks",
            "--dir",
            "audio",
            "--transcript-file",
            "book.txt",
            "--prompt",
            "Prompt {{track_list}}",
            "--cover",
            "cover.png",
            "--output",
            "out/",
            "--overwrite",
            "--auto",
            "--export-plan",
            "plan.json",
            "--model",
            "gemini-3.8-flash",
            "-vv",
        ])
        .expect("valid analysis args");
        assert_eq!(cli.dir, Some(PathBuf::from("audio")));
        assert_eq!(cli.transcript_file, Some(PathBuf::from("book.txt")));
        assert!(cli.overwrite);
        assert!(cli.auto);
        assert!(!cli.dry_run);
        assert_eq!(cli.verbose, 2);
    }

    #[test]
    fn parses_from_plan_without_dir() {
        let cli = Cli::try_parse_from([
            "merge-tracks",
            "--from-plan",
            "plan.toml",
            "--dry-run",
            "--output",
            "out.mp3",
        ])
        .expect("valid from-plan args");
        assert_eq!(cli.dir, None);
        assert_eq!(cli.from_plan, Some(PathBuf::from("plan.toml")));
        assert!(cli.dry_run);
    }

    #[test]
    fn rejects_conflicting_and_incomplete_flags() {
        let cases: &[&[&str]] = &[
            &["merge-tracks"],
            &["merge-tracks", "--dir", "audio", "--auto", "--dry-run"],
            &[
                "merge-tracks",
                "--dir",
                "audio",
                "--doc",
                "https://docs.google.com/document/d/abc/edit",
                "--transcript-file",
                "book.txt",
            ],
            &[
                "merge-tracks",
                "--dir",
                "audio",
                "--prompt",
                "a",
                "--prompt-file",
                "b.txt",
            ],
            &[
                "merge-tracks",
                "--from-plan",
                "plan.json",
                "--model",
                "other",
            ],
        ];
        for args in cases {
            assert!(
                Cli::try_parse_from(*args).is_err(),
                "expected clap rejection for {args:?}"
            );
        }
    }
}

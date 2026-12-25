//! Kommandozeilen-Einstiegspunkt für `merge-tracks`.

mod args;
mod logging;
mod output;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use merge_tracks_core::{
    AnalyzeRequest, Config, ConfigOverrides, ExportOptions, GeminiAnalyzer, LlmAnalyzer,
    LlmOverrides, MergePlan, RunExportRequest, SplitValidationMode, TranscriptInput,
    UserConfigSource, analyze_with_config, export_validated_plan, load_merge_plan,
    load_pipeline_config, prepare_plan_export, save_merge_plan,
};

use args::Cli;
use output::{ProgressPrinter, SummaryContext, format_plan_summary};

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    logging::init_tracing(cli.verbose);
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    run_cli_with_analyzer(
        &cli,
        None,
        UserConfigSource::SystemDefault,
        &mut stdout,
        &mut stderr,
    )
    .await
}

/// Führt den CLI-Workflow testbar mit optionalem [`LlmAnalyzer`] und Custom-Streams aus.
pub async fn run_cli_with_analyzer<W1, W2>(
    cli: &Cli,
    analyzer: Option<&dyn LlmAnalyzer>,
    user_config: UserConfigSource,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<()>
where
    W1: Write,
    W2: Write,
{
    let export_options = ExportOptions::default().with_overwrite(cli.overwrite);
    if let Some(plan_path) = &cli.from_plan {
        return run_from_plan(cli, plan_path, export_options, stdout, stderr).await;
    }
    run_analysis(cli, analyzer, user_config, export_options, stdout, stderr).await
}

async fn run_from_plan<W1, W2>(
    cli: &Cli,
    plan_path: &Path,
    export_options: ExportOptions,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<()>
where
    W1: Write,
    W2: Write,
{
    let plan = load_merge_plan(plan_path)?;
    let default_dir = resolve_plan_default_dir(cli.dir.as_deref(), plan_path);
    let (output_path, command_spec) =
        prepare_plan_export(&plan, &default_dir, cli.output.as_deref(), &export_options)?;

    write_summary_and_maybe_export(
        cli.export_plan.as_deref(),
        &SummaryContext {
            plan: &plan,
            output_path: &output_path,
            command_spec: &command_spec,
            warnings: &[],
            llm_notes: &[],
            transcript_label: None,
        },
        stdout,
    )?;

    if cli.dry_run {
        return write_dry_run_notice(stdout);
    }

    let export_req = RunExportRequest {
        plan,
        output_path,
        config: Config::default(),
        export_options,
        split_validation_mode: SplitValidationMode::AllowLowConfidence,
    };
    execute_export(&export_req, stdout, stderr).await
}

async fn run_analysis<W1, W2>(
    cli: &Cli,
    injected_analyzer: Option<&dyn LlmAnalyzer>,
    user_config: UserConfigSource,
    export_options: ExportOptions,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<()>
where
    W1: Write,
    W2: Write,
{
    let audio_dir = cli
        .dir
        .clone()
        .context("Argument --dir ist im Analyse-Modus erforderlich")?;
    let overrides = build_config_overrides(cli)?;
    let config = load_pipeline_config(Some(&audio_dir), &user_config, overrides.clone())?;
    let owned_gemini = init_gemini_if_needed(injected_analyzer, &config)?;
    let active_analyzer = select_analyzer(injected_analyzer, owned_gemini.as_ref());

    let request = build_analyze_request(
        cli,
        audio_dir,
        overrides,
        user_config,
        export_options.clone(),
    );
    let outcome = run_analysis_with_progress(config, &request, active_analyzer, stderr).await?;
    write_summary_and_maybe_export(
        cli.export_plan.as_deref(),
        &SummaryContext {
            plan: &outcome.plan,
            output_path: &outcome.output_path,
            command_spec: &outcome.command_spec,
            warnings: &outcome.warnings,
            llm_notes: &outcome.llm_notes,
            transcript_label: outcome.transcript_source_label.as_deref(),
        },
        stdout,
    )?;
    dispatch_analysis_mode(cli, outcome, export_options, stdout, stderr).await
}

fn init_gemini_if_needed(
    injected_analyzer: Option<&dyn LlmAnalyzer>,
    config: &Config,
) -> Result<Option<GeminiAnalyzer>> {
    if injected_analyzer.is_some() {
        return Ok(None);
    }
    Ok(Some(GeminiAnalyzer::from_app_config(config)?))
}

fn select_analyzer<'a>(
    injected: Option<&'a dyn LlmAnalyzer>,
    owned: Option<&'a GeminiAnalyzer>,
) -> &'a dyn LlmAnalyzer {
    if let Some(mock) = injected {
        return mock;
    }
    owned.expect("GeminiAnalyzer wird initialisiert, wenn kein Mock übergeben ist")
}

async fn run_analysis_with_progress<W: Write>(
    config: Config,
    request: &AnalyzeRequest,
    analyzer: &dyn LlmAnalyzer,
    stderr: &mut W,
) -> Result<merge_tracks_core::AnalysisOutcome> {
    let mut printer = ProgressPrinter::new(stderr);
    Ok(analyze_with_config(config, request, analyzer, |event| {
        printer.handle_event(&event);
    })
    .await?)
}

fn write_summary_and_maybe_export<W: Write>(
    export_path: Option<&Path>,
    summary_ctx: &SummaryContext<'_>,
    stdout: &mut W,
) -> Result<()> {
    writeln!(stdout, "{}", format_plan_summary(summary_ctx))?;
    maybe_export_plan(export_path, summary_ctx.plan, stdout)
}

fn write_dry_run_notice<W: Write>(stdout: &mut W) -> Result<()> {
    writeln!(
        stdout,
        "Dry-Run abgeschlossen: Es wurde keine Audiodatei exportiert."
    )?;
    Ok(())
}

async fn dispatch_analysis_mode<W1, W2>(
    cli: &Cli,
    outcome: merge_tracks_core::AnalysisOutcome,
    export_options: ExportOptions,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<()>
where
    W1: Write,
    W2: Write,
{
    if cli.dry_run {
        return write_dry_run_notice(stdout);
    }
    if !cli.auto {
        writeln!(
            stdout,
            "Hinweis: Kein Audio-Export gestartet. Verwende --auto für den direkten Export oder --export-plan / --from-plan zur vorherigen Prüfung (interaktiver Review-Modus folgt in Issue #12)."
        )?;
        return Ok(());
    }
    let export_req = RunExportRequest {
        plan: outcome.plan,
        output_path: outcome.output_path,
        config: outcome.config,
        export_options,
        split_validation_mode: SplitValidationMode::RejectLowConfidence,
    };
    execute_export(&export_req, stdout, stderr).await
}

async fn execute_export<W1, W2>(
    request: &RunExportRequest,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<()>
where
    W1: Write,
    W2: Write,
{
    let result = {
        let mut printer = ProgressPrinter::new(stderr);
        export_validated_plan(request, |event| printer.handle_event(&event)).await?
    };
    writeln!(
        stdout,
        "Export erfolgreich abgeschlossen: {}",
        result.output_path.display()
    )?;
    Ok(())
}

fn maybe_export_plan<W: Write>(
    export_path: Option<&Path>,
    plan: &MergePlan,
    stdout: &mut W,
) -> Result<()> {
    let Some(path) = export_path else {
        return Ok(());
    };
    let format = save_merge_plan(plan, path)?;
    writeln!(
        stdout,
        "MergePlan ({format:?}) gespeichert unter: {}",
        path.display()
    )?;
    Ok(())
}

fn build_config_overrides(cli: &Cli) -> Result<ConfigOverrides> {
    let mut overrides = ConfigOverrides::default();
    if let Some(prompt) = &cli.prompt {
        overrides.prompt.template = Some(prompt.clone());
    } else if let Some(prompt_path) = &cli.prompt_file {
        let template = fs::read_to_string(prompt_path).with_context(|| {
            format!(
                "Prompt-Datei '{}' konnte nicht gelesen werden",
                prompt_path.display()
            )
        })?;
        overrides.prompt.template = Some(template);
    }
    if let Some(model) = &cli.model {
        overrides.llm = LlmOverrides {
            model: Some(model.clone()),
            ..LlmOverrides::default()
        };
    }
    Ok(overrides)
}

fn build_analyze_request(
    cli: &Cli,
    audio_dir: PathBuf,
    config_overrides: ConfigOverrides,
    user_config_source: UserConfigSource,
    export_options: ExportOptions,
) -> AnalyzeRequest {
    let mut request = AnalyzeRequest::new(audio_dir);
    request.transcript = match (&cli.doc, &cli.transcript_file) {
        (Some(url), _) => Some(TranscriptInput::UrlOrPath(url.clone())),
        (_, Some(path)) => Some(TranscriptInput::LocalFile(path.clone())),
        (None, None) => None,
    };
    request.explicit_cover = cli.cover.clone();
    request.output_override = cli.output.clone();
    request.config_overrides = config_overrides;
    request.user_config_source = user_config_source;
    request.export_options = export_options;
    request
}

fn resolve_plan_default_dir(cli_dir: Option<&Path>, plan_path: &Path) -> PathBuf {
    if let Some(dir) = cli_dir {
        return dir.to_path_buf();
    }
    plan_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_tracks_core::{MockLlmAnalyzer, RawMergeSuggestion, SuggestedMetadata};
    use std::process::Stdio;
    use tokio::process::Command;

    async fn create_synthetic_dir(dir: &Path) {
        let track1 = dir.join("track1.mp3");
        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=2.5",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "128k",
                track1.to_str().expect("utf-8 path"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .expect("ffmpeg must be installed");
        assert!(output.status.success(), "ffmpeg failed");
    }

    #[tokio::test]
    async fn dry_run_and_default_preview_do_not_write_audio_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_dir(dir.path()).await;
        let transcript = dir.path().join("book.txt");
        fs::write(&transcript, "Vorwort\nHallo.\n\nKapitel 1\nText.\n").expect("write transcript");
        let mock = MockLlmAnalyzer::deterministic();

        let dry_cli = Cli::parse_from([
            "merge-tracks",
            "--dir",
            dir.path().to_str().expect("utf-8"),
            "--transcript-file",
            transcript.to_str().expect("utf-8"),
            "--dry-run",
        ]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_cli_with_analyzer(
            &dry_cli,
            Some(&mock),
            UserConfigSource::Disabled,
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("dry-run should succeed");
        let out_str = String::from_utf8(stdout).expect("utf-8 stdout");
        assert!(out_str.contains("FFmpeg-Befehl:"));
        assert!(out_str.contains("Dry-Run abgeschlossen"));
        let mp3_count = fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("mp3"))
            .count();
        assert_eq!(mp3_count, 1);

        let preview_cli = Cli::parse_from([
            "merge-tracks",
            "--dir",
            dir.path().to_str().expect("utf-8"),
            "--transcript-file",
            transcript.to_str().expect("utf-8"),
        ]);
        let mut stdout2 = Vec::new();
        let mut stderr2 = Vec::new();
        run_cli_with_analyzer(
            &preview_cli,
            Some(&mock),
            UserConfigSource::Disabled,
            &mut stdout2,
            &mut stderr2,
        )
        .await
        .expect("default preview should succeed");
        let out2 = String::from_utf8(stdout2).expect("utf-8");
        assert!(out2.contains("--auto"));
        assert!(out2.contains("#12"));
    }

    #[tokio::test]
    async fn auto_blocks_low_confidence_but_still_saves_export_plan() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_dir(dir.path()).await;
        let plan_path = dir.path().join("saved-plan.json");

        let suggestion = RawMergeSuggestion {
            track_order: vec![1],
            between_track_pauses: Vec::new(),
            internal_splits: vec![merge_tracks_core::SplitProposal {
                track_index: 1,
                llm_timestamp_sec: 1.2,
                pause_duration_sec: 1.0,
                anchor_before: "Eins.".to_owned(),
                anchor_after: "Zwei.".to_owned(),
                reason: "Ohne Stille".to_owned(),
            }],
            metadata: SuggestedMetadata {
                title: "Test".to_owned(),
                output_filename: "exported.mp3".to_owned(),
                ..SuggestedMetadata::default()
            },
            notes: Vec::new(),
        };
        let mock = MockLlmAnalyzer::deterministic().with_suggestion(suggestion);
        let cli = Cli::parse_from([
            "merge-tracks",
            "--dir",
            dir.path().to_str().expect("utf-8"),
            "--auto",
            "--export-plan",
            plan_path.to_str().expect("utf-8"),
        ]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = run_cli_with_analyzer(
            &cli,
            Some(&mock),
            UserConfigSource::Disabled,
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("low confidence must block --auto");
        assert!(err.to_string().contains("Confidence::Low"));
        assert!(plan_path.is_file(), "plan must be exported before abort");
        assert!(!dir.path().join("exported.mp3").exists());
    }

    #[tokio::test]
    async fn auto_with_prompt_file_and_model_exports_tagged_mp3() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_dir(dir.path()).await;
        let prompt_file = dir.path().join("prompt.txt");
        fs::write(
            &prompt_file,
            "Custom Prompt\n{{track_list}}\n{{pause_policy}}\n",
        )
        .expect("write prompt");
        let plan_path = dir.path().join("exported.toml");
        let out_file = dir.path().join("result.mp3");

        let mock = MockLlmAnalyzer::deterministic();
        let cli = Cli::parse_from([
            "merge-tracks",
            "--dir",
            dir.path().to_str().expect("utf-8"),
            "--prompt-file",
            prompt_file.to_str().expect("utf-8"),
            "--model",
            "gemini-test-model",
            "--output",
            out_file.to_str().expect("utf-8"),
            "--export-plan",
            plan_path.to_str().expect("utf-8"),
            "--auto",
        ]);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_cli_with_analyzer(
            &cli,
            Some(&mock),
            UserConfigSource::Disabled,
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("auto export should succeed");

        assert!(out_file.is_file());
        assert!(plan_path.is_file());
        let calls = mock.analyze_calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].rendered_prompt.starts_with("Custom Prompt"));
        let stdout_text = String::from_utf8(stdout).expect("utf-8");
        assert!(stdout_text.contains("Export erfolgreich abgeschlossen"));
    }
}

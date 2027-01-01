//! Kommandozeilen-Einstiegspunkt für `merge-tracks`.

mod args;
mod google_auth_cmd;
mod keyring_cmd;
mod logging;
mod output;
mod review;

use std::fmt;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use merge_tracks_core::{
    AnalyzeRequest, ApiKeyStore, Config, ConfigOverrides, ExportOptions, FfmpegCommandSpec,
    GeminiAnalyzer, GeminiConfig, GoogleDocAuth, GoogleOAuthEndpoints, GoogleOAuthStore,
    LOG_FILE_ONLY_TARGET, LlmAnalyzer, LlmOverrides, MergePlan, PipelineWarning, RunExportRequest,
    SplitValidationMode, SystemKeyring, TranscriptInput, UserConfigSource,
    analyze_with_config_with_oauth, export_validated_plan, load_merge_plan, load_pipeline_config,
    prepare_plan_export, read_env_api_key, read_env_google_oauth_client_credentials,
    resolve_gemini_api_key, save_merge_plan,
};
use tracing::{debug, error};

use args::{Cli, CliCommand};
use google_auth_cmd::{
    BrowserOpener, GoogleAuthCommandIo, SystemBrowserOpener, run_google_auth_command,
};
use keyring_cmd::{ApiKeyCommandIo, SecretPrompt, TerminalSecretPrompt, run_api_key_command};
use output::{ProgressPrinter, SummaryContext, format_plan_summary};
use review::{
    EditorRunner, ReviewDecision, ReviewSessionInput, SystemEditorRunner, ValidatedPlanState,
    ValidationContext, ensure_interactive_stdin, format_review_summary, run_review_session,
    should_use_color,
};

/// Gebündelte Ein-/Ausgabekanäle für den testbaren CLI-Ablauf.
pub struct CliIo<'a, R, W1, W2> {
    /// Eingabestream für interaktive Review-Rückfragen.
    pub reader: &'a mut R,
    /// Standardausgabe für Zusammenfassung, Befehle und Hinweise.
    pub stdout: &'a mut W1,
    /// Fehlerausgabe für Logs und Fortschritt.
    pub stderr: &'a mut W2,
    /// Gibt an, ob `stdin` mit einem interaktiven Terminal verbunden ist.
    pub stdin_is_tty: bool,
    /// Gibt an, ob `stdout` mit einem interaktiven Terminal verbunden ist.
    pub stdout_is_tty: bool,
    /// Austauschbarer Editor-Runner für den `[e]`-Menüpunkt im Review.
    pub editor: &'a mut dyn EditorRunner,
    /// Austauschbarer API-Key-Store (produktiv: System-Keyring via `oo7`).
    pub api_key_store: &'a dyn ApiKeyStore,
    /// Austauschbarer Google-OAuth2-Store (produktiv: System-Keyring via `oo7`).
    pub google_oauth_store: &'a dyn GoogleOAuthStore,
    /// Austauschbare verdeckte Passworteingabe für `api-key set` / `google-auth login`.
    pub secret_prompt: &'a mut dyn SecretPrompt,
    /// Austauschbarer Browser-Starter für `google-auth login`.
    pub browser_opener: &'a mut dyn BrowserOpener,
}

impl<R, W1, W2> fmt::Debug for CliIo<'_, R, W1, W2> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CliIo")
            .field("stdin_is_tty", &self.stdin_is_tty)
            .field("stdout_is_tty", &self.stdout_is_tty)
            .field("editor", &self.editor)
            .field("api_key_store", &self.api_key_store)
            .field("google_oauth_store", &self.google_oauth_store)
            .field("secret_prompt", &self.secret_prompt)
            .field("browser_opener", &self.browser_opener)
            .finish_non_exhaustive()
    }
}

struct ReviewDispatch<'a> {
    initial_state: ValidatedPlanState,
    default_output_dir: &'a Path,
    config: Config,
    warnings: &'a [PipelineWarning],
    llm_notes: &'a [String],
    transcript_label: Option<&'a str>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    logging::init_tracing(cli.verbose);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stdin_is_tty = stdin.is_terminal();
    let stdout_is_tty = stdout.is_terminal();
    let mut reader = stdin.lock();
    let mut stdout_lock = stdout.lock();
    let mut stderr = io::stderr();
    let mut editor = SystemEditorRunner;
    let api_key_store = SystemKeyring::new();
    let google_oauth_store = SystemKeyring::new();
    let mut secret_prompt = TerminalSecretPrompt;
    let mut browser_opener = SystemBrowserOpener;
    let mut cli_io = CliIo {
        reader: &mut reader,
        stdout: &mut stdout_lock,
        stderr: &mut stderr,
        stdin_is_tty,
        stdout_is_tty,
        editor: &mut editor,
        api_key_store: &api_key_store,
        google_oauth_store: &google_oauth_store,
        secret_prompt: &mut secret_prompt,
        browser_opener: &mut browser_opener,
    };
    let result = run_cli_with_io(&cli, None, UserConfigSource::SystemDefault, &mut cli_io).await;
    if let Err(err) = &result {
        // Auf `stderr` meldet `anyhow` den Fehler bereits; hier nur für das Logfile.
        error!(target: LOG_FILE_ONLY_TARGET, error = %format!("{err:#}"), "Abbruch");
    }
    result
}

/// Führt den CLI-Workflow testbar mit optionalem [`LlmAnalyzer`] und Custom-Streams aus.
pub async fn run_cli_with_io<R, W1, W2>(
    cli: &Cli,
    analyzer: Option<&dyn LlmAnalyzer>,
    user_config: UserConfigSource,
    io: &mut CliIo<'_, R, W1, W2>,
) -> Result<()>
where
    R: BufRead,
    W1: Write,
    W2: Write,
{
    if let Some(CliCommand::ApiKey { action }) = &cli.command {
        let env_key = read_env_api_key();
        let mut cmd_io = ApiKeyCommandIo {
            reader: io.reader,
            stdout: io.stdout,
            stdin_is_tty: io.stdin_is_tty,
            secret_prompt: io.secret_prompt,
        };
        return run_api_key_command(action, io.api_key_store, env_key.as_deref(), &mut cmd_io)
            .await;
    }
    if let Some(CliCommand::GoogleAuth { action }) = &cli.command {
        let env_creds = read_env_google_oauth_client_credentials()?;
        let mut cmd_io = GoogleAuthCommandIo {
            reader: io.reader,
            stdout: io.stdout,
            stdin_is_tty: io.stdin_is_tty,
            secret_prompt: io.secret_prompt,
            browser_opener: io.browser_opener,
            endpoints: GoogleOAuthEndpoints::default(),
        };
        return run_google_auth_command(
            action,
            io.google_oauth_store,
            env_creds.as_ref(),
            &mut cmd_io,
        )
        .await;
    }
    let export_options = ExportOptions::default().with_overwrite(cli.overwrite);
    if let Some(plan_path) = &cli.from_plan {
        return run_from_plan(cli, plan_path, user_config, export_options, io).await;
    }
    let ctx = AnalysisRunCtx {
        cli,
        injected_analyzer: analyzer,
        user_config,
        export_options,
    };
    run_analysis(ctx, io).await
}

struct AnalysisRunCtx<'a> {
    cli: &'a Cli,
    injected_analyzer: Option<&'a dyn LlmAnalyzer>,
    user_config: UserConfigSource,
    export_options: ExportOptions,
}

async fn run_from_plan<R, W1, W2>(
    cli: &Cli,
    plan_path: &Path,
    user_config: UserConfigSource,
    export_options: ExportOptions,
    io: &mut CliIo<'_, R, W1, W2>,
) -> Result<()>
where
    R: BufRead,
    W1: Write,
    W2: Write,
{
    let plan = load_merge_plan(plan_path)?;
    let default_dir = resolve_plan_default_dir(cli.dir.as_deref(), plan_path);
    let (output_path, command_spec) =
        prepare_plan_export(&plan, &default_dir, cli.output.as_deref(), &export_options)?;
    let state = make_initial_state(plan, output_path, command_spec);
    if cli.dry_run {
        return finish_from_plan_dry_run(cli.export_plan.as_deref(), &state, io.stdout);
    }
    if cli.review {
        return run_from_plan_review(cli, state, &default_dir, user_config, export_options, io)
            .await;
    }
    finish_from_plan_direct(cli.export_plan.as_deref(), state, export_options, io).await
}

fn finish_from_plan_dry_run<W: Write>(
    export_path: Option<&Path>,
    state: &ValidatedPlanState,
    stdout: &mut W,
) -> Result<()> {
    write_summary_and_maybe_export(export_path, &plain_plan_summary(state), stdout)?;
    write_dry_run_notice(stdout)
}

async fn run_from_plan_review<R, W1, W2>(
    cli: &Cli,
    state: ValidatedPlanState,
    default_dir: &Path,
    user_config: UserConfigSource,
    export_options: ExportOptions,
    io: &mut CliIo<'_, R, W1, W2>,
) -> Result<()>
where
    R: BufRead,
    W1: Write,
    W2: Write,
{
    let config = load_pipeline_config(Some(default_dir), &user_config, ConfigOverrides::default())?;
    let dispatch = ReviewDispatch {
        initial_state: state,
        default_output_dir: default_dir,
        config,
        warnings: &[],
        llm_notes: &[],
        transcript_label: None,
    };
    run_interactive_review_and_export(cli, dispatch, export_options, io).await
}

async fn finish_from_plan_direct<R, W1, W2>(
    export_path: Option<&Path>,
    state: ValidatedPlanState,
    export_options: ExportOptions,
    io: &mut CliIo<'_, R, W1, W2>,
) -> Result<()>
where
    R: BufRead,
    W1: Write,
    W2: Write,
{
    write_summary_and_maybe_export(export_path, &plain_plan_summary(&state), io.stdout)?;
    let export_req = RunExportRequest {
        plan: state.plan,
        output_path: state.output_path,
        config: Config::default(),
        export_options,
        split_validation_mode: SplitValidationMode::AllowLowConfidence,
    };
    execute_export(&export_req, io.stdout, io.stderr).await
}

fn plain_plan_summary(state: &ValidatedPlanState) -> SummaryContext<'_> {
    SummaryContext {
        plan: &state.plan,
        output_path: &state.output_path,
        command_spec: &state.command_spec,
        warnings: &[],
        llm_notes: &[],
        transcript_label: None,
    }
}

async fn run_analysis<R, W1, W2>(
    ctx: AnalysisRunCtx<'_>,
    io: &mut CliIo<'_, R, W1, W2>,
) -> Result<()>
where
    R: BufRead,
    W1: Write,
    W2: Write,
{
    let audio_dir = ctx
        .cli
        .dir
        .clone()
        .context("Argument --dir ist im Analyse-Modus erforderlich")?;
    let overrides = build_config_overrides(ctx.cli)?;
    let config = load_pipeline_config(Some(&audio_dir), &ctx.user_config, overrides.clone())?;
    let owned_gemini = init_gemini_if_needed(
        ctx.injected_analyzer,
        &config,
        read_env_api_key().as_deref(),
        io.api_key_store,
    )
    .await?;
    let active_analyzer = select_analyzer(ctx.injected_analyzer, owned_gemini.as_ref());

    let request = build_analyze_request(
        ctx.cli,
        audio_dir.clone(),
        overrides,
        ctx.user_config,
        ctx.export_options.clone(),
    );
    let google_oauth = GoogleDocAuth::new(io.google_oauth_store);
    let outcome = run_analysis_with_progress(
        config,
        &request,
        active_analyzer,
        Some(&google_oauth),
        io.stderr,
    )
    .await?;
    dispatch_analysis_mode(ctx.cli, &audio_dir, outcome, ctx.export_options, io).await
}

async fn init_gemini_if_needed(
    injected_analyzer: Option<&dyn LlmAnalyzer>,
    config: &Config,
    env_key: Option<&str>,
    api_key_store: &dyn ApiKeyStore,
) -> Result<Option<GeminiAnalyzer>> {
    if injected_analyzer.is_some() {
        return Ok(None);
    }
    let resolved = resolve_gemini_api_key(env_key, None, api_key_store).await?;
    debug!(source = ?resolved.source, "Gemini-API-Key aufgelöst");
    Ok(Some(GeminiAnalyzer::new(
        resolved.api_key,
        GeminiConfig::from_config(config),
    )?))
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
    google_oauth: Option<&GoogleDocAuth<'_>>,
    stderr: &mut W,
) -> Result<merge_tracks_core::AnalysisOutcome> {
    let mut printer = ProgressPrinter::new(stderr);
    Ok(
        analyze_with_config_with_oauth(config, request, analyzer, google_oauth, |event| {
            printer.handle_event(&event);
        })
        .await?,
    )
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

async fn dispatch_analysis_mode<R, W1, W2>(
    cli: &Cli,
    audio_dir: &Path,
    outcome: merge_tracks_core::AnalysisOutcome,
    export_options: ExportOptions,
    io: &mut CliIo<'_, R, W1, W2>,
) -> Result<()>
where
    R: BufRead,
    W1: Write,
    W2: Write,
{
    if cli.dry_run || cli.auto {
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
            io.stdout,
        )?;
        if cli.dry_run {
            return write_dry_run_notice(io.stdout);
        }
        let export_req = RunExportRequest {
            plan: outcome.plan,
            output_path: outcome.output_path,
            config: outcome.config,
            export_options,
            split_validation_mode: SplitValidationMode::RejectLowConfidence,
        };
        return execute_export(&export_req, io.stdout, io.stderr).await;
    }

    let dispatch = ReviewDispatch {
        initial_state: make_initial_state(outcome.plan, outcome.output_path, outcome.command_spec),
        default_output_dir: audio_dir,
        config: outcome.config,
        warnings: &outcome.warnings,
        llm_notes: &outcome.llm_notes,
        transcript_label: outcome.transcript_source_label.as_deref(),
    };
    run_interactive_review_and_export(cli, dispatch, export_options, io).await
}

fn make_initial_state(
    plan: MergePlan,
    output_path: PathBuf,
    command_spec: FfmpegCommandSpec,
) -> ValidatedPlanState {
    ValidatedPlanState {
        plan,
        output_path,
        command_spec,
        sanitization_notice: None,
    }
}

async fn run_interactive_review_and_export<R, W1, W2>(
    cli: &Cli,
    dispatch: ReviewDispatch<'_>,
    export_options: ExportOptions,
    io: &mut CliIo<'_, R, W1, W2>,
) -> Result<()>
where
    R: BufRead,
    W1: Write,
    W2: Write,
{
    let use_color = should_use_color(io.stdout_is_tty);
    print_initial_review_and_save(cli.export_plan.as_deref(), &dispatch, use_color, io.stdout)?;
    ensure_interactive_stdin(io.stdin_is_tty)?;

    let initial_snapshot = dispatch.initial_state.plan.clone();
    let ReviewDispatch {
        initial_state,
        default_output_dir,
        config,
        warnings,
        llm_notes,
        transcript_label,
    } = dispatch;
    let session_input = ReviewSessionInput {
        initial_state,
        validation: ValidationContext {
            default_output_dir,
            output_override: cli.output.as_deref(),
            config: &config,
            export_options: &export_options,
        },
        warnings,
        llm_notes,
        transcript_label,
        use_color,
    };
    let decision = run_review_session(session_input, io.reader, io.stdout, io.editor)?;
    finalize_reviewed_export(
        cli.export_plan.as_deref(),
        decision,
        &initial_snapshot,
        config,
        export_options,
        io,
    )
    .await
}

fn print_initial_review_and_save<W: Write>(
    export_path: Option<&Path>,
    dispatch: &ReviewDispatch<'_>,
    use_color: bool,
    stdout: &mut W,
) -> Result<()> {
    let summary = format_review_summary(
        &SummaryContext {
            plan: &dispatch.initial_state.plan,
            output_path: &dispatch.initial_state.output_path,
            command_spec: &dispatch.initial_state.command_spec,
            warnings: dispatch.warnings,
            llm_notes: dispatch.llm_notes,
            transcript_label: dispatch.transcript_label,
        },
        use_color,
    );
    writeln!(stdout, "{summary}")?;
    maybe_export_plan(export_path, &dispatch.initial_state.plan, stdout)
}

async fn finalize_reviewed_export<R, W1, W2>(
    export_path: Option<&Path>,
    decision: ReviewDecision,
    initial_snapshot: &MergePlan,
    config: Config,
    export_options: ExportOptions,
    io: &mut CliIo<'_, R, W1, W2>,
) -> Result<()>
where
    R: BufRead,
    W1: Write,
    W2: Write,
{
    let ReviewDecision::Export(final_state) = decision else {
        return Ok(());
    };
    if &final_state.plan != initial_snapshot {
        maybe_export_plan(export_path, &final_state.plan, io.stdout)?;
    }
    let export_req = RunExportRequest {
        plan: final_state.plan,
        output_path: final_state.output_path,
        config,
        export_options,
        split_validation_mode: SplitValidationMode::AllowLowConfidence,
    };
    execute_export(&export_req, io.stdout, io.stderr).await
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
    use merge_tracks_core::{
        ApiKey, InMemoryApiKeyStore, InMemoryGoogleOAuthStore, MockLlmAnalyzer, RawMergeSuggestion,
        SuggestedMetadata,
    };
    use std::io::Cursor;
    use std::process::Stdio;
    use tokio::process::Command;

    #[derive(Debug, Default)]
    struct NoopBrowserOpener;

    impl BrowserOpener for NoopBrowserOpener {
        fn open_url(&mut self, _url: &str) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct MockPrompt {
        secret: String,
    }

    impl SecretPrompt for MockPrompt {
        fn prompt_secret(&mut self, _prompt: &str) -> Result<String> {
            Ok(self.secret.clone())
        }
    }

    #[derive(Debug)]
    struct MockEditor {
        new_title: Option<String>,
    }

    impl EditorRunner for MockEditor {
        fn edit_file(&mut self, path: &Path) -> Result<()> {
            if let Some(title) = &self.new_title {
                let raw = fs::read_to_string(path)?;
                let mut plan = MergePlan::from_toml_str(&raw)?;
                plan.metadata.title = title.clone();
                fs::write(path, plan.to_toml_pretty()?)?;
            }
            Ok(())
        }
    }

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

    fn count_mp3_files(dir: &Path) -> usize {
        fs::read_dir(dir)
            .expect("read_dir")
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("mp3"))
            .count()
    }

    #[tokio::test]
    async fn dry_run_skips_review_and_default_non_tty_reports_clear_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_dir(dir.path()).await;
        let transcript = dir.path().join("book.txt");
        let plan_path = dir.path().join("preview-plan.json");
        fs::write(&transcript, "Vorwort\nHallo.\n\nKapitel 1\nText.\n").expect("write transcript");
        let mock = MockLlmAnalyzer::deterministic();
        let mut editor = MockEditor { new_title: None };

        let dry_cli = Cli::parse_from([
            "merge-tracks",
            "--dir",
            dir.path().to_str().expect("utf-8"),
            "--transcript-file",
            transcript.to_str().expect("utf-8"),
            "--dry-run",
        ]);
        let (out_str, _) = run_test_cli(&dry_cli, Some(&mock), b"", false, &mut editor)
            .await
            .expect("dry-run should succeed");
        assert!(out_str.contains("FFmpeg-Befehl:"));
        assert!(out_str.contains("Dry-Run abgeschlossen"));
        assert_eq!(count_mp3_files(dir.path()), 1);

        let review_cli = Cli::parse_from([
            "merge-tracks",
            "--dir",
            dir.path().to_str().expect("utf-8"),
            "--transcript-file",
            transcript.to_str().expect("utf-8"),
            "--export-plan",
            plan_path.to_str().expect("utf-8"),
        ]);
        let err = run_test_cli(&review_cli, Some(&mock), b"", false, &mut editor)
            .await
            .expect_err("non-tty review must fail with hint");
        assert!(err.to_string().contains("--auto"));
        assert!(err.to_string().contains("--dry-run"));
        assert!(plan_path.is_file(), "plan saved before non-tty abort");
        assert_eq!(count_mp3_files(dir.path()), 1);
    }

    #[tokio::test]
    async fn interactive_analysis_edits_metadata_exports_and_supports_cancel() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_dir(dir.path()).await;
        let out_file = dir.path().join("reviewed.mp3");
        let plan_path = dir.path().join("reviewed-plan.json");
        let mock = MockLlmAnalyzer::deterministic();

        let cli = Cli::parse_from([
            "merge-tracks",
            "--dir",
            dir.path().to_str().expect("utf-8"),
            "--output",
            out_file.to_str().expect("utf-8"),
            "--export-plan",
            plan_path.to_str().expect("utf-8"),
        ]);
        let mut reader = Cursor::new(b"p\n3\nGepruefter Titel\n\n\n\n\n\n\nz\nj\n");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut editor = MockEditor { new_title: None };
        let store = InMemoryApiKeyStore::empty();
        let oauth_store = InMemoryGoogleOAuthStore::empty();
        let mut prompt = MockPrompt {
            secret: String::new(),
        };
        let mut browser = NoopBrowserOpener;
        let mut cli_io = CliIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdin_is_tty: true,
            stdout_is_tty: false,
            editor: &mut editor,
            api_key_store: &store,
            google_oauth_store: &oauth_store,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
        };
        run_cli_with_io(&cli, Some(&mock), UserConfigSource::Disabled, &mut cli_io)
            .await
            .expect("interactive export should succeed");
        assert!(out_file.is_file());
        let saved = load_merge_plan(&plan_path).expect("saved plan updated");
        assert_eq!(saved.metadata.title, "Gepruefter Titel");

        let canceled_out = dir.path().join("canceled.mp3");
        let cancel_cli = Cli::parse_from([
            "merge-tracks",
            "--dir",
            dir.path().to_str().expect("utf-8"),
            "--output",
            canceled_out.to_str().expect("utf-8"),
        ]);
        let mut reader2 = Cursor::new(b"a\n");
        let mut stdout2 = Vec::new();
        let mut stderr2 = Vec::new();
        let mut cli_io2 = CliIo {
            reader: &mut reader2,
            stdout: &mut stdout2,
            stderr: &mut stderr2,
            stdin_is_tty: true,
            stdout_is_tty: false,
            editor: &mut editor,
            api_key_store: &store,
            google_oauth_store: &oauth_store,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
        };
        run_cli_with_io(
            &cancel_cli,
            Some(&mock),
            UserConfigSource::Disabled,
            &mut cli_io2,
        )
        .await
        .expect("cancel returns ok");
        assert!(!canceled_out.exists());
    }

    async fn run_test_cli(
        cli: &Cli,
        analyzer: Option<&dyn LlmAnalyzer>,
        input_bytes: &[u8],
        stdin_is_tty: bool,
        editor: &mut MockEditor,
    ) -> Result<(String, String)> {
        let mut reader = Cursor::new(input_bytes);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let store = InMemoryApiKeyStore::empty();
        let oauth_store = InMemoryGoogleOAuthStore::empty();
        let mut prompt = MockPrompt {
            secret: String::new(),
        };
        let mut browser = NoopBrowserOpener;
        let mut cli_io = CliIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdin_is_tty,
            stdout_is_tty: false,
            editor,
            api_key_store: &store,
            google_oauth_store: &oauth_store,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
        };
        run_cli_with_io(cli, analyzer, UserConfigSource::Disabled, &mut cli_io).await?;
        Ok((
            String::from_utf8(stdout).expect("utf-8 stdout"),
            String::from_utf8(stderr).expect("utf-8 stderr"),
        ))
    }

    #[tokio::test]
    async fn from_plan_review_supports_editor_and_blocks_non_tty() {
        let dir = tempfile::tempdir().expect("tempdir");
        create_synthetic_dir(dir.path()).await;
        let plan_path = dir.path().join("input.json");
        let out_file = dir.path().join("from-review.mp3");
        let mock = MockLlmAnalyzer::deterministic();

        let export_plan_cli = Cli::parse_from([
            "merge-tracks",
            "--dir",
            dir.path().to_str().expect("utf-8"),
            "--dry-run",
            "--export-plan",
            plan_path.to_str().expect("utf-8"),
        ]);
        let mut noop_editor = MockEditor { new_title: None };
        run_test_cli(&export_plan_cli, Some(&mock), b"", false, &mut noop_editor)
            .await
            .expect("create plan via dry-run");

        let review_cli = Cli::parse_from([
            "merge-tracks",
            "--from-plan",
            plan_path.to_str().expect("utf-8"),
            "--review",
            "--output",
            out_file.to_str().expect("utf-8"),
        ]);
        let err = run_test_cli(&review_cli, None, b"", false, &mut noop_editor)
            .await
            .expect_err("non-tty --from-plan --review must fail");
        assert!(err.to_string().contains("--auto"));
        assert!(!out_file.exists());

        let mut editing = MockEditor {
            new_title: Some("Edited In Review".to_owned()),
        };
        let (out_tty, _) = run_test_cli(&review_cli, None, b"e\n\nj\n", true, &mut editing)
            .await
            .expect("interactive --from-plan --review should succeed");
        assert!(out_file.is_file());
        assert!(out_tty.contains("Edited In Review"));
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
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut editor = MockEditor { new_title: None };
        let store = InMemoryApiKeyStore::empty();
        let oauth_store = InMemoryGoogleOAuthStore::empty();
        let mut prompt = MockPrompt {
            secret: String::new(),
        };
        let mut browser = NoopBrowserOpener;
        let mut cli_io = CliIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdin_is_tty: false,
            stdout_is_tty: false,
            editor: &mut editor,
            api_key_store: &store,
            google_oauth_store: &oauth_store,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
        };
        let err = run_cli_with_io(&cli, Some(&mock), UserConfigSource::Disabled, &mut cli_io)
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
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut editor = MockEditor { new_title: None };
        let store = InMemoryApiKeyStore::empty();
        let oauth_store = InMemoryGoogleOAuthStore::empty();
        let mut prompt = MockPrompt {
            secret: String::new(),
        };
        let mut browser = NoopBrowserOpener;
        let mut cli_io = CliIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdin_is_tty: false,
            stdout_is_tty: false,
            editor: &mut editor,
            api_key_store: &store,
            google_oauth_store: &oauth_store,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
        };
        run_cli_with_io(&cli, Some(&mock), UserConfigSource::Disabled, &mut cli_io)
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

    #[tokio::test]
    async fn api_key_subcommand_routes_and_gemini_init_uses_keyring_fallback() {
        let store = InMemoryApiKeyStore::empty();
        let oauth_store = InMemoryGoogleOAuthStore::empty();
        let mut editor = MockEditor { new_title: None };
        let mut prompt = MockPrompt {
            secret: "gm-routed-secret".to_owned(),
        };
        let mut browser = NoopBrowserOpener;
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let set_cli = Cli::parse_from(["merge-tracks", "api-key", "set"]);
        let mut cli_io = CliIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdin_is_tty: true,
            stdout_is_tty: false,
            editor: &mut editor,
            api_key_store: &store,
            google_oauth_store: &oauth_store,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
        };
        run_cli_with_io(&set_cli, None, UserConfigSource::Disabled, &mut cli_io)
            .await
            .expect("api-key set routed");
        assert!(store.has_key_cached());
        assert!(
            !String::from_utf8(stdout)
                .expect("utf-8")
                .contains("gm-routed-secret")
        );

        let cfg = Config::default();
        let analyzer = init_gemini_if_needed(None, &cfg, None, &store)
            .await
            .expect("init gemini from keyring");
        assert!(analyzer.is_some());
        assert!(
            !format!("{analyzer:?}").contains("gm-routed-secret"),
            "Debug darf keinen API-Key enthalten"
        );

        let empty_store = InMemoryApiKeyStore::empty();
        let err = init_gemini_if_needed(None, &cfg, None, &empty_store)
            .await
            .expect_err("missing key without env and keyring");
        assert!(err.to_string().contains("GEMINI_API_KEY"));

        // Keyring direkt auf vorbefüllten Key prüfen
        let prefilled = InMemoryApiKeyStore::with_key(ApiKey::new("gm-prefilled").expect("key"));
        assert!(
            init_gemini_if_needed(None, &cfg, None, &prefilled)
                .await
                .expect("prefilled works")
                .is_some()
        );
    }
}

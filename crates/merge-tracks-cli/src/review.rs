//! Interaktiver Terminal-Review- und Editier-Modus vor dem finalen `ffmpeg`-Export.

use std::env;
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use merge_tracks_core::{
    AudioMetadata, BetweenTrackPause, Confidence, Config, ExportOptions, FfmpegCommandSpec,
    InternalSplit, MergePlan, PipelineWarning, PlanFormat, SnapperConfig, SplitValidationMode,
    TrackInfo, format_pause_with_original, prepare_plan_export, sanitize_mp3_filename,
    save_merge_plan, validate_merge_plan_splits,
};
use tempfile::Builder as TempFileBuilder;

use crate::output::{
    SummaryContext, format_confidence, optional_dash, write_cover_line, write_metadata_section,
};

const ANSI_RED_BOLD: &str = "\x1b[1;31m";
const ANSI_YELLOW_BOLD: &str = "\x1b[1;33m";
const ANSI_GREEN: &str = "\x1b[32m";
const ANSI_RESET: &str = "\x1b[0m";

/// Validierter Zustand eines [`MergePlan`] inkl. abgeleitetem Zielpfad und `ffmpeg`-Befehl.
#[derive(Debug, Clone)]
pub struct ValidatedPlanState {
    /// Aktueller, validierter `MergePlan`.
    pub plan: MergePlan,
    /// Aufgelöster Ausgabepfad.
    pub output_path: PathBuf,
    /// Neu erzeugte `ffmpeg`-Befehlsspezifikation.
    pub command_spec: FfmpegCommandSpec,
    /// Optionaler Hinweis, falls `output_filename` bereinigt wurde.
    pub sanitization_notice: Option<String>,
}

/// Kontextparameter für die Re-Validierung eines bearbeiteten [`MergePlan`].
#[derive(Debug)]
pub struct ValidationContext<'a> {
    /// Standard-Zielverzeichnis für die Ausgabedatei.
    pub default_output_dir: &'a Path,
    /// Optionales `--output`-Override aus dem CLI.
    pub output_override: Option<&'a Path>,
    /// Aktive Konfiguration (für `pause_policy` und Split-Grenzen).
    pub config: &'a Config,
    /// Laufzeitoptionen für `ffmpeg` (z. B. `--overwrite`).
    pub export_options: &'a ExportOptions,
}

/// Eingabedaten für eine interaktive Review-Sitzung.
#[derive(Debug)]
pub struct ReviewSessionInput<'a> {
    /// Initialer, bereits validierter Plan-Zustand.
    pub initial_state: ValidatedPlanState,
    /// Kontext für die Re-Validierung nach Bearbeitungen.
    pub validation: ValidationContext<'a>,
    /// Gesammelte Pipeline-Warnungen aus der Analyse.
    pub warnings: &'a [PipelineWarning],
    /// Optionale Hinweise aus der LLM-Analyse.
    pub llm_notes: &'a [String],
    /// Optionale Bezeichnung der verwendeten Transcript-Quelle.
    pub transcript_label: Option<&'a str>,
    /// Ob ANSI-Farben in der Review-Ausgabe verwendet werden sollen.
    pub use_color: bool,
}

/// Ergebnis einer abgeschlossenen Review-Sitzung.
#[derive(Debug)]
pub enum ReviewDecision {
    /// Der Nutzer hat den Export mit dem (ggf. bearbeiteten) Plan bestätigt.
    Export(Box<ValidatedPlanState>),
    /// Der Nutzer hat den Workflow abgebrochen (kein Export).
    Cancel,
}

/// Austauschbare Schnittstelle zum Öffnen einer temporären Plan-Datei im Editor.
pub trait EditorRunner: fmt::Debug {
    /// Öffnet `path` in einem Editor und wartet bis zum Beenden.
    fn edit_file(&mut self, path: &Path) -> Result<()>;
}

/// Standard-Implementierung, die `$VISUAL`, `$EDITOR`, `nano` oder `vi` ohne Shell aufruft.
#[derive(Debug, Default)]
pub struct SystemEditorRunner;

impl EditorRunner for SystemEditorRunner {
    fn edit_file(&mut self, path: &Path) -> Result<()> {
        let cmd_parts = resolve_editor_command()?;
        let program = &cmd_parts[0];
        let args = &cmd_parts[1..];
        let status = Command::new(program)
            .args(args)
            .arg(path)
            .status()
            .with_context(|| format!("Editor '{program}' konnte nicht gestartet werden"))?;
        if !status.success() {
            let code = status
                .code()
                .map_or_else(|| "Signal".to_owned(), |c| c.to_string());
            bail!("Editor '{program}' wurde mit Fehlerstatus beendet ({code})");
        }
        Ok(())
    }
}

/// Prüft, ob ANSI-Farben verwendet werden sollen (respektiert `NO_COLOR`).
#[must_use]
pub fn should_use_color(stdout_is_tty: bool) -> bool {
    let no_color = env::var_os("NO_COLOR");
    should_use_color_with_env(stdout_is_tty, no_color.as_deref())
}

fn should_use_color_with_env(stdout_is_tty: bool, no_color: Option<&OsStr>) -> bool {
    stdout_is_tty && no_color.is_none_or(OsStr::is_empty)
}

/// Stellt sicher, dass `stdin` interaktiv ist, oder liefert einen klaren Hinweis.
pub fn ensure_interactive_stdin(stdin_is_tty: bool) -> Result<()> {
    if stdin_is_tty {
        return Ok(());
    }
    bail!(
        "Interaktives Review nicht möglich: stdin ist kein Terminal (nicht-interaktive Eingabe). \
         Verwende --auto für den direkten Export oder --dry-run, um nur Plan und ffmpeg-Befehl auszugeben."
    );
}

/// Formatiert die vollständige, übersichtliche Review-Ansicht inkl. Warnungs-Hervorhebung.
#[must_use]
pub fn format_review_summary(ctx: &SummaryContext<'_>, use_color: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== Merge-Plan (Review) ===");
    write_review_banner(&mut out, ctx.plan, ctx.warnings, use_color);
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
    write_tracks_table(&mut out, &ctx.plan.tracks);
    write_between_pauses_table(&mut out, ctx.plan);
    write_internal_splits_table(&mut out, ctx.plan, use_color);
    write_metadata_section(&mut out, &ctx.plan.metadata);
    write_review_notes_and_warnings(&mut out, ctx.llm_notes, ctx.warnings, use_color);
    let _ = writeln!(out, "\nFFmpeg-Befehl:");
    let _ = writeln!(out, "{}", ctx.command_spec.format_multiline_preview());
    out
}

/// Bereinigt, sortiert und re-validiert einen [`MergePlan`] strikt gegen `pause_policy` und Grenzen.
pub fn revalidate_plan(
    mut plan: MergePlan,
    ctx: &ValidationContext<'_>,
) -> Result<ValidatedPlanState> {
    plan.validate().context("MergePlan-Struktur ist ungültig")?;
    let sanitization_notice = sanitize_plan_filename(&mut plan)?;
    sort_plan_entries(&mut plan);
    let snapper_config = SnapperConfig::from_config(ctx.config);
    validate_merge_plan_splits(
        &plan,
        &snapper_config,
        SplitValidationMode::AllowLowConfidence,
    )
    .context("MergePlan verletzt Pausen- oder Schnittgrenzen")?;
    let (output_path, command_spec) = prepare_plan_export(
        &plan,
        ctx.default_output_dir,
        ctx.output_override,
        ctx.export_options,
    )
    .context("FFmpeg-Befehl konnte nicht erzeugt werden")?;
    Ok(ValidatedPlanState {
        plan,
        output_path,
        command_spec,
        sanitization_notice,
    })
}

struct ReviewDisplayMeta<'a> {
    warnings: &'a [PipelineWarning],
    llm_notes: &'a [String],
    transcript_label: Option<&'a str>,
    use_color: bool,
}

struct SessionCtx<'a, R, W> {
    state: ValidatedPlanState,
    validation: ValidationContext<'a>,
    display: ReviewDisplayMeta<'a>,
    reader: &'a mut R,
    writer: &'a mut W,
    editor: &'a mut dyn EditorRunner,
}

/// Führt die interaktive Review- und Bearbeitungs-Schleife aus.
pub fn run_review_session<R, W>(
    input: ReviewSessionInput<'_>,
    reader: &mut R,
    writer: &mut W,
    editor: &mut dyn EditorRunner,
) -> Result<ReviewDecision>
where
    R: BufRead,
    W: Write,
{
    let mut ctx = SessionCtx {
        state: input.initial_state,
        validation: input.validation,
        display: ReviewDisplayMeta {
            warnings: input.warnings,
            llm_notes: input.llm_notes,
            transcript_label: input.transcript_label,
            use_color: input.use_color,
        },
        reader,
        writer,
        editor,
    };
    loop {
        if let Some(decision) = step_review_loop(&mut ctx)? {
            return Ok(decision);
        }
    }
}

fn step_review_loop<R: BufRead, W: Write>(
    ctx: &mut SessionCtx<'_, R, W>,
) -> Result<Option<ReviewDecision>> {
    write_main_menu(ctx.writer)?;
    let Some(choice) = prompt_line(ctx.reader, ctx.writer, "Auswahl [j/p/e/s/a]: ")? else {
        writeln!(ctx.writer, "\nEingabe beendet (EOF) – Review abgebrochen.")?;
        return Ok(Some(ReviewDecision::Cancel));
    };
    dispatch_main_action(&choice, ctx)
}

fn dispatch_main_action<R: BufRead, W: Write>(
    choice: &str,
    ctx: &mut SessionCtx<'_, R, W>,
) -> Result<Option<ReviewDecision>> {
    match parse_main_choice(choice) {
        Some(MainAction::Export) => Ok(Some(ReviewDecision::Export(Box::new(ctx.state.clone())))),
        Some(MainAction::QuickEdit) => run_quick_edit_main_action(ctx),
        Some(MainAction::Editor) => run_editor_main_action(ctx),
        Some(MainAction::Save) => run_save_main_action(ctx),
        Some(MainAction::Cancel) => run_cancel_main_action(ctx.writer),
        None => {
            writeln!(
                ctx.writer,
                "Unbekannte Auswahl '{choice}'. Bitte j, p, e, s oder a eingeben."
            )?;
            Ok(None)
        }
    }
}

fn run_quick_edit_main_action<R: BufRead, W: Write>(
    ctx: &mut SessionCtx<'_, R, W>,
) -> Result<Option<ReviewDecision>> {
    handle_quick_edit_menu(&mut ctx.state, &ctx.validation, ctx.reader, ctx.writer)?;
    print_current_review(ctx.writer, &ctx.state, &ctx.display)?;
    Ok(None)
}

fn run_save_main_action<R: BufRead, W: Write>(
    ctx: &mut SessionCtx<'_, R, W>,
) -> Result<Option<ReviewDecision>> {
    handle_save_plan(
        &ctx.state.plan,
        ctx.validation.default_output_dir,
        ctx.reader,
        ctx.writer,
    )?;
    Ok(None)
}

fn run_cancel_main_action<W: Write>(writer: &mut W) -> Result<Option<ReviewDecision>> {
    writeln!(
        writer,
        "Review abgebrochen – es wurde keine Audiodatei exportiert."
    )?;
    Ok(Some(ReviewDecision::Cancel))
}

fn run_editor_main_action<R: BufRead, W: Write>(
    ctx: &mut SessionCtx<'_, R, W>,
) -> Result<Option<ReviewDecision>> {
    if handle_editor_workflow(
        &mut ctx.state,
        &ctx.validation,
        ctx.reader,
        ctx.writer,
        ctx.editor,
    )? {
        print_current_review(ctx.writer, &ctx.state, &ctx.display)?;
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainAction {
    Export,
    QuickEdit,
    Editor,
    Save,
    Cancel,
}

fn parse_main_choice(input: &str) -> Option<MainAction> {
    match input.trim().to_ascii_lowercase().as_str() {
        "j" | "ja" | "y" | "yes" => Some(MainAction::Export),
        "p" | "pause" | "pausen" | "meta" => Some(MainAction::QuickEdit),
        "e" | "edit" | "editor" => Some(MainAction::Editor),
        "s" | "save" | "speichern" => Some(MainAction::Save),
        "a" | "abbrechen" | "q" | "quit" | "n" | "nein" => Some(MainAction::Cancel),
        _ => None,
    }
}

fn write_main_menu<W: Write>(writer: &mut W) -> Result<()> {
    write!(
        writer,
        "\nAktionen:\n  [j] Export starten\n  [p] Pausen/Metadaten schnell anpassen\n  [e] MergePlan im $EDITOR (JSON/TOML) bearbeiten\n  [s] Plan speichern\n  [a] Abbrechen\n"
    )?;
    Ok(())
}

fn print_current_review<W: Write>(
    writer: &mut W,
    state: &ValidatedPlanState,
    display: &ReviewDisplayMeta<'_>,
) -> Result<()> {
    let summary = format_review_summary(
        &SummaryContext {
            plan: &state.plan,
            output_path: &state.output_path,
            command_spec: &state.command_spec,
            warnings: display.warnings,
            llm_notes: display.llm_notes,
            transcript_label: display.transcript_label,
        },
        display.use_color,
    );
    writeln!(writer, "\n{summary}")?;
    Ok(())
}

fn write_review_banner(
    out: &mut String,
    plan: &MergePlan,
    warnings: &[PipelineWarning],
    use_color: bool,
) {
    let low_count = plan
        .internal_splits
        .iter()
        .filter(|s| s.confidence == Confidence::Low)
        .count();
    if low_count == 0 && warnings.is_empty() {
        return;
    }
    let msg = format!(
        "ACHTUNG: {low_count} Schnittpunkt(e) mit niedriger Sicherheit, {} Pipeline-Warnung(en). Bitte vor dem Export prüfen!",
        warnings.len()
    );
    let _ = writeln!(out, "{}", style_text(&msg, ANSI_YELLOW_BOLD, use_color));
}

fn write_tracks_table(out: &mut String, tracks: &[TrackInfo]) {
    let _ = writeln!(out, "\nTracks ({}):", tracks.len());
    let _ = writeln!(
        out,
        "  {:<5} {:<26} {:>9} {:>9} {:<8} {:>6}",
        "Idx", "Datei", "Dauer", "Rate", "Kanäle", "Stille"
    );
    for track in tracks {
        let name = track
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?");
        let _ = writeln!(
            out,
            "  {:<5} {:<26} {:>7.2} s {:>6} Hz {:<8} {:>6}",
            track.index,
            name,
            track.duration_sec,
            track.sample_rate,
            track.channel_layout,
            track.silence_intervals.len()
        );
    }
}

fn write_between_pauses_table(out: &mut String, plan: &MergePlan) {
    let pauses = &plan.between_track_pauses;
    let _ = writeln!(out, "\nExterne Pausen zwischen Tracks ({}):", pauses.len());
    if pauses.is_empty() {
        let _ = writeln!(out, "  (keine)");
        return;
    }
    for (idx, pause) in pauses.iter().enumerate() {
        let original = plan.existing_silence_after_track(pause.after_track_index);
        let _ = writeln!(
            out,
            "  [#{:>2}] Nach Track {}: {} – {}",
            idx + 1,
            pause.after_track_index,
            format_pause_with_original(pause.duration_sec, original),
            optional_dash(&pause.reason)
        );
    }
}

fn write_internal_splits_table(out: &mut String, plan: &MergePlan, use_color: bool) {
    let splits = &plan.internal_splits;
    let _ = writeln!(out, "\nInterne Schnitt-/Pausenpunkte ({}):", splits.len());
    if splits.is_empty() {
        let _ = writeln!(out, "  (keine)");
        return;
    }
    for (idx, split) in splits.iter().enumerate() {
        let pause = format_pause_with_original(
            split.pause_duration_sec,
            plan.existing_silence_at_split(split),
        );
        write_split_row(out, idx + 1, split, &pause, use_color);
    }
}

fn write_split_row(
    out: &mut String,
    number: usize,
    split: &InternalSplit,
    pause: &str,
    use_color: bool,
) {
    let conf_badge = style_confidence(split.confidence, use_color);
    let _ = writeln!(
        out,
        "  [#{number:>2}] Track {} @ {:>6.2} s (LLM {:>6.2} s) | {pause} | {conf_badge} | {}",
        split.track_index,
        split.snapped_timestamp_sec,
        split.llm_timestamp_sec,
        optional_dash(&split.reason)
    );
    if !split.anchor_before.is_empty() || !split.anchor_after.is_empty() {
        let _ = writeln!(
            out,
            "        Anker: \"{}\" | \"{}\"",
            split.anchor_before, split.anchor_after
        );
    }
    if let Some(warning) = &split.warning {
        let line = format!("        WARNUNG: {warning}");
        let _ = writeln!(out, "{}", style_text(&line, ANSI_RED_BOLD, use_color));
    }
}

fn write_review_notes_and_warnings(
    out: &mut String,
    notes: &[String],
    warnings: &[PipelineWarning],
    use_color: bool,
) {
    if !notes.is_empty() {
        let _ = writeln!(out, "\nLLM-Hinweise ({}):", notes.len());
        for note in notes {
            let _ = writeln!(out, "  - {note}");
        }
    }
    if !warnings.is_empty() {
        let _ = writeln!(out, "\nWarnungen ({}):", warnings.len());
        for warning in warnings {
            let line = format!("  - WARNUNG: {warning}");
            let _ = writeln!(out, "{}", style_text(&line, ANSI_YELLOW_BOLD, use_color));
        }
    }
}

fn style_confidence(confidence: Confidence, use_color: bool) -> String {
    let base = format_confidence(confidence);
    match confidence {
        Confidence::High => style_text(base, ANSI_GREEN, use_color),
        Confidence::Medium => style_text(base, ANSI_YELLOW_BOLD, use_color),
        Confidence::Low => style_text(&format!("[! {base} !]"), ANSI_RED_BOLD, use_color),
    }
}

fn style_text(text: &str, ansi_code: &str, use_color: bool) -> String {
    if use_color {
        format!("{ansi_code}{text}{ANSI_RESET}")
    } else {
        text.to_owned()
    }
}

fn sanitize_plan_filename(plan: &mut MergePlan) -> Result<Option<String>> {
    let raw = plan.metadata.output_filename.clone();
    let sanitized = sanitize_mp3_filename(&raw)
        .context("Ungültiger Zieldateiname in metadata.output_filename")?;
    let notice = if sanitized != raw {
        Some(format!(
            "Dateiname wurde bereinigt: '{raw}' -> '{sanitized}'"
        ))
    } else {
        None
    };
    plan.metadata.output_filename = sanitized;
    Ok(notice)
}

fn sort_plan_entries(plan: &mut MergePlan) {
    plan.between_track_pauses
        .sort_by_key(|pause| pause.after_track_index);
    plan.internal_splits.sort_by(|a, b| {
        a.track_index
            .cmp(&b.track_index)
            .then_with(|| a.snapped_timestamp_sec.total_cmp(&b.snapped_timestamp_sec))
    });
}

fn resolve_editor_command() -> Result<Vec<String>> {
    let visual = env::var_os("VISUAL");
    let editor = env::var_os("EDITOR");
    let fallback = find_fallback_editor();
    resolve_editor_spec(visual.as_deref(), editor.as_deref(), fallback)
}

fn resolve_editor_spec(
    visual: Option<&OsStr>,
    editor: Option<&OsStr>,
    fallback: &str,
) -> Result<Vec<String>> {
    let raw = visual
        .and_then(non_empty_utf8)
        .or_else(|| editor.and_then(non_empty_utf8))
        .unwrap_or(fallback);
    split_editor_command(raw)
}

fn non_empty_utf8(value: &OsStr) -> Option<&str> {
    let text = value.to_str()?.trim();
    if text.is_empty() { None } else { Some(text) }
}

fn find_fallback_editor() -> &'static str {
    if executable_in_path("nano") {
        "nano"
    } else {
        "vi"
    }
}

fn executable_in_path(name: &str) -> bool {
    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|dir| dir.join(name).is_file())
}

#[derive(Debug, Default)]
struct CommandSplitter {
    args: Vec<String>,
    current: String,
    in_arg: bool,
    quote: Option<char>,
    escaped: bool,
}

impl CommandSplitter {
    fn feed(&mut self, ch: char) {
        if self.escaped {
            self.current.push(ch);
            self.escaped = false;
            self.in_arg = true;
            return;
        }
        match self.quote {
            Some('\'') => self.feed_single_quoted(ch),
            Some('"') => self.feed_double_quoted(ch),
            _ => self.feed_unquoted(ch),
        }
    }

    fn feed_single_quoted(&mut self, ch: char) {
        if ch == '\'' {
            self.quote = None;
        } else {
            self.current.push(ch);
        }
    }

    fn feed_double_quoted(&mut self, ch: char) {
        match ch {
            '"' => self.quote = None,
            '\\' => self.escaped = true,
            other => self.current.push(other),
        }
    }

    fn feed_unquoted(&mut self, ch: char) {
        match ch {
            '\'' | '"' => {
                self.quote = Some(ch);
                self.in_arg = true;
            }
            '\\' => {
                self.escaped = true;
                self.in_arg = true;
            }
            c if c.is_whitespace() => self.flush_current(),
            other => {
                self.current.push(other);
                self.in_arg = true;
            }
        }
    }

    fn flush_current(&mut self) {
        if self.in_arg {
            self.args.push(std::mem::take(&mut self.current));
            self.in_arg = false;
        }
    }

    fn finish(mut self) -> Result<Vec<String>> {
        if self.escaped {
            bail!("Editor-Befehl endet mit unvollständigem Backslash-Escape");
        }
        if let Some(q) = self.quote {
            bail!("Editor-Befehl enthält ein nicht geschlossenes Anführungszeichen ({q})");
        }
        self.flush_current();
        if self.args.is_empty() {
            bail!("Editor-Befehl ist leer");
        }
        Ok(self.args)
    }
}

fn split_editor_command(raw: &str) -> Result<Vec<String>> {
    let mut splitter = CommandSplitter::default();
    for ch in raw.chars() {
        splitter.feed(ch);
    }
    splitter.finish()
}

fn prompt_line<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
) -> Result<Option<String>> {
    write!(writer, "{prompt}")?;
    writer.flush()?;
    let mut buf = String::new();
    let bytes = reader.read_line(&mut buf)?;
    if bytes == 0 {
        return Ok(None);
    }
    Ok(Some(buf.trim_end_matches(['\r', '\n']).to_owned()))
}

fn parse_decimal_sec(raw: &str) -> Result<f64> {
    let normalized = raw.trim().replace(',', ".");
    let value: f64 = normalized
        .parse()
        .with_context(|| format!("Ungültige Zahl '{raw}' (Beispiel: 1.5 oder 1,5)"))?;
    if !value.is_finite() || value < 0.0 {
        bail!("Wert muss eine endliche Zahl >= 0 sein (gefunden: '{raw}')");
    }
    Ok(value)
}

fn is_delete_token(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "l" | "del" | "delete" | "rm"
    )
}

fn try_apply_candidate_plan<W: Write>(
    candidate: MergePlan,
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    writer: &mut W,
) -> Result<bool> {
    match revalidate_plan(candidate, validation) {
        Ok(updated) => {
            if let Some(notice) = &updated.sanitization_notice {
                writeln!(writer, "Hinweis: {notice}")?;
            }
            *state = updated;
            Ok(true)
        }
        Err(err) => {
            writeln!(writer, "Fehler – Änderung nicht übernommen: {err:#}")?;
            Ok(false)
        }
    }
}

fn handle_quick_edit_menu<R: BufRead, W: Write>(
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    loop {
        write_quick_edit_menu(writer)?;
        let Some(choice) = prompt_line(reader, writer, "Bereich [1/2/3/z]: ")? else {
            return Ok(());
        };
        if dispatch_quick_edit_choice(&choice, state, validation, reader, writer)? {
            return Ok(());
        }
    }
}

fn write_quick_edit_menu<W: Write>(writer: &mut W) -> Result<()> {
    writeln!(writer)?;
    writeln!(writer, "Schnell-Bearbeitung:")?;
    writeln!(writer, "  [1] Pausen zwischen Tracks")?;
    writeln!(writer, "  [2] Interne Schnitt-/Pausenpunkte")?;
    writeln!(writer, "  [3] ID3v2.3-Metadaten & Zieldateiname")?;
    writeln!(writer, "  [z] Zurück zur Übersicht")?;
    Ok(())
}

enum QuickEditChoice {
    Between,
    Splits,
    Metadata,
    Back,
    Unknown,
}

fn parse_quick_edit_choice(raw: &str) -> QuickEditChoice {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" => QuickEditChoice::Between,
        "2" => QuickEditChoice::Splits,
        "3" => QuickEditChoice::Metadata,
        "z" | "q" | "" => QuickEditChoice::Back,
        _ => QuickEditChoice::Unknown,
    }
}

fn dispatch_quick_edit_choice<R: BufRead, W: Write>(
    choice: &str,
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<bool> {
    let parsed = parse_quick_edit_choice(choice);
    if matches!(parsed, QuickEditChoice::Back) {
        return Ok(true);
    }
    let result = match parsed {
        QuickEditChoice::Between => edit_between_pauses_menu(state, validation, reader, writer),
        QuickEditChoice::Splits => edit_internal_splits_menu(state, validation, reader, writer),
        QuickEditChoice::Metadata => edit_metadata_menu(state, validation, reader, writer),
        QuickEditChoice::Unknown => report_unknown_quick_edit(choice, writer),
        QuickEditChoice::Back => Ok(()),
    };
    result?;
    Ok(false)
}

fn report_unknown_quick_edit<W: Write>(choice: &str, writer: &mut W) -> Result<()> {
    writeln!(
        writer,
        "Unbekannte Option '{choice}'. Bitte 1, 2, 3 oder z eingeben."
    )?;
    Ok(())
}

fn edit_between_pauses_menu<R: BufRead, W: Write>(
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    if state.plan.tracks.len() < 2 {
        writeln!(
            writer,
            "Es werden mindestens 2 Tracks benötigt, um eine Pause zwischen Tracks anzupassen."
        )?;
        return Ok(());
    }
    print_between_pauses_help(writer, &state.plan)?;
    let Some(after_idx) = prompt_between_track_index(&state.plan.tracks, reader, writer)? else {
        return Ok(());
    };
    apply_between_pause_prompt(after_idx, state, validation, reader, writer)
}

fn print_between_pauses_help<W: Write>(writer: &mut W, plan: &MergePlan) -> Result<()> {
    let mut table = String::new();
    write_between_pauses_table(&mut table, plan);
    write!(writer, "{table}")?;
    writeln!(
        writer,
        "Gültige Track-Indizes: {} (0 oder 'l' entfernt eine Pause)",
        format_between_track_indices(&plan.tracks)
    )?;
    Ok(())
}

fn prompt_between_track_index<R: BufRead, W: Write>(
    tracks: &[TrackInfo],
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<u32>> {
    let Some(track_raw) = prompt_line(reader, writer, "Nach welchem Track (Enter = zurück)? ")?
    else {
        return Ok(None);
    };
    if track_raw.trim().is_empty() {
        return Ok(None);
    }
    let idx = parse_between_track_index(&track_raw, tracks);
    if idx.is_none() {
        writeln!(writer, "Ungültiger Track-Index '{track_raw}'.")?;
    }
    Ok(idx)
}

fn parse_between_track_index(raw: &str, tracks: &[TrackInfo]) -> Option<u32> {
    let idx = raw.trim().parse::<u32>().ok()?;
    tracks
        .iter()
        .take(tracks.len().saturating_sub(1))
        .any(|t| t.index == idx)
        .then_some(idx)
}

fn format_between_track_indices(tracks: &[TrackInfo]) -> String {
    tracks
        .iter()
        .take(tracks.len().saturating_sub(1))
        .map(|t| t.index.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn prompt_decimal_value<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
) -> Result<Option<f64>> {
    let Some(raw) = prompt_line(reader, writer, prompt)? else {
        return Ok(None);
    };
    match parse_decimal_sec(&raw) {
        Ok(value) => Ok(Some(value)),
        Err(err) => {
            writeln!(writer, "Fehler: {err:#}")?;
            Ok(None)
        }
    }
}

enum PauseAction {
    Cancel,
    Remove,
    Set(f64),
}

fn prompt_between_pause_action<R: BufRead, W: Write>(
    policy: &merge_tracks_core::config::PausePolicy,
    reader: &mut R,
    writer: &mut W,
) -> Result<PauseAction> {
    let prompt = format!(
        "Neue zusätzliche Pause in s (max. {:.2}, 0/'l' = entfernen): ",
        policy.max_pause_sec
    );
    let Some(dur_raw) = prompt_line(reader, writer, &prompt)? else {
        return Ok(PauseAction::Cancel);
    };
    if is_delete_token(&dur_raw) {
        return Ok(PauseAction::Remove);
    }
    match parse_decimal_sec(&dur_raw) {
        Ok(0.0) => Ok(PauseAction::Remove),
        Ok(secs) => Ok(PauseAction::Set(secs)),
        Err(err) => {
            writeln!(writer, "Fehler: {err:#}")?;
            Ok(PauseAction::Cancel)
        }
    }
}

fn apply_between_pause_prompt<R: BufRead, W: Write>(
    after_track_index: u32,
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    let action = prompt_between_pause_action(&validation.config.pause_policy, reader, writer)?;
    let Some(candidate) =
        build_between_pause_candidate(&state.plan, after_track_index, action, reader, writer)?
    else {
        return Ok(());
    };
    if try_apply_candidate_plan(candidate, state, validation, writer)? {
        writeln!(writer, "Pause nach Track {after_track_index} aktualisiert.")?;
    }
    Ok(())
}

fn build_between_pause_candidate<R: BufRead, W: Write>(
    plan: &MergePlan,
    after_track_index: u32,
    action: PauseAction,
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<MergePlan>> {
    let mut candidate = plan.clone();
    let changed = match action {
        PauseAction::Cancel => false,
        PauseAction::Remove => {
            remove_between_pause(&mut candidate, after_track_index);
            true
        }
        PauseAction::Set(secs) => {
            apply_set_between_pause(after_track_index, secs, &mut candidate, reader, writer)?
        }
    };
    Ok(changed.then_some(candidate))
}

fn apply_set_between_pause<R: BufRead, W: Write>(
    after_track_index: u32,
    secs: f64,
    candidate: &mut MergePlan,
    reader: &mut R,
    writer: &mut W,
) -> Result<bool> {
    let Some(reason_raw) = prompt_line(reader, writer, "Begründung (Enter = beibehalten): ")?
    else {
        return Ok(false);
    };
    upsert_between_pause(candidate, after_track_index, secs, &reason_raw);
    Ok(true)
}

fn remove_between_pause(plan: &mut MergePlan, after_track_index: u32) {
    plan.between_track_pauses
        .retain(|p| p.after_track_index != after_track_index);
}

fn upsert_between_pause(
    plan: &mut MergePlan,
    after_track_index: u32,
    duration_sec: f64,
    reason_input: &str,
) {
    if let Some(existing) = plan
        .between_track_pauses
        .iter_mut()
        .find(|p| p.after_track_index == after_track_index)
    {
        existing.duration_sec = duration_sec;
        if !reason_input.trim().is_empty() {
            existing.reason = reason_input.trim().to_owned();
        }
        return;
    }
    let reason = if reason_input.trim().is_empty() {
        "Manuell hinzugefügt".to_owned()
    } else {
        reason_input.trim().to_owned()
    };
    plan.between_track_pauses.push(BetweenTrackPause {
        after_track_index,
        duration_sec,
        reason,
    });
}

enum SplitSelection {
    Back,
    AddNew,
    Edit(usize),
}

fn edit_internal_splits_menu<R: BufRead, W: Write>(
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    let mut table = String::new();
    write_internal_splits_table(&mut table, &state.plan, false);
    write!(writer, "{table}")?;
    match prompt_split_selection(state.plan.internal_splits.len(), reader, writer)? {
        SplitSelection::Back => Ok(()),
        SplitSelection::AddNew => add_new_split(state, validation, reader, writer),
        SplitSelection::Edit(index) => {
            edit_existing_split(index, state, validation, reader, writer)
        }
    }
}

fn prompt_split_selection<R: BufRead, W: Write>(
    split_count: usize,
    reader: &mut R,
    writer: &mut W,
) -> Result<SplitSelection> {
    let Some(sel_raw) = prompt_line(
        reader,
        writer,
        "Split-Nummer bearbeiten, '+' für neu (Enter = zurück): ",
    )?
    else {
        return Ok(SplitSelection::Back);
    };
    parse_split_selection(&sel_raw, split_count, writer)
}

fn parse_split_selection<W: Write>(
    raw: &str,
    split_count: usize,
    writer: &mut W,
) -> Result<SplitSelection> {
    let sel = raw.trim();
    if sel.is_empty() {
        return Ok(SplitSelection::Back);
    }
    if sel == "+" {
        return Ok(SplitSelection::AddNew);
    }
    parse_split_number(sel, split_count, writer)
}

fn parse_split_number<W: Write>(
    sel: &str,
    split_count: usize,
    writer: &mut W,
) -> Result<SplitSelection> {
    let Ok(num) = sel.parse::<usize>() else {
        writeln!(writer, "Ungültige Auswahl '{sel}'.")?;
        return Ok(SplitSelection::Back);
    };
    if num >= 1 && num <= split_count {
        return Ok(SplitSelection::Edit(num - 1));
    }
    writeln!(writer, "Split #{num} existiert nicht.")?;
    Ok(SplitSelection::Back)
}

fn edit_existing_split<R: BufRead, W: Write>(
    index: usize,
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    let current = state.plan.internal_splits[index].clone();
    let outcome = prompt_split_fields(current, validation, reader, writer)?;
    apply_split_field_outcome(index, outcome, state, validation, writer)
}

fn apply_split_field_outcome<W: Write>(
    index: usize,
    outcome: SplitFieldOutcome,
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    writer: &mut W,
) -> Result<()> {
    let mut candidate = state.plan.clone();
    let msg = match outcome {
        SplitFieldOutcome::Keep => return Ok(()),
        SplitFieldOutcome::Delete => {
            candidate.internal_splits.remove(index);
            format!("Split #{} entfernt.", index + 1)
        }
        SplitFieldOutcome::Update(split) => {
            candidate.internal_splits[index] = split;
            "Split aktualisiert.".to_owned()
        }
    };
    if try_apply_candidate_plan(candidate, state, validation, writer)? {
        writeln!(writer, "{msg}")?;
    }
    Ok(())
}

enum SplitFieldOutcome {
    Update(InternalSplit),
    Delete,
    Keep,
}

fn prompt_split_fields<R: BufRead, W: Write>(
    mut split: InternalSplit,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<SplitFieldOutcome> {
    match prompt_split_timestamp(&mut split, reader, writer)? {
        SplitFieldOutcome::Keep => return Ok(SplitFieldOutcome::Keep),
        SplitFieldOutcome::Delete => return Ok(SplitFieldOutcome::Delete),
        SplitFieldOutcome::Update(_) => {}
    }
    match prompt_split_pause(&mut split, &validation.config.pause_policy, reader, writer)? {
        SplitFieldOutcome::Keep => return Ok(SplitFieldOutcome::Keep),
        SplitFieldOutcome::Delete => return Ok(SplitFieldOutcome::Delete),
        SplitFieldOutcome::Update(_) => {}
    }
    prompt_split_reason(split, reader, writer)
}

fn prompt_split_timestamp<R: BufRead, W: Write>(
    split: &mut InternalSplit,
    reader: &mut R,
    writer: &mut W,
) -> Result<SplitFieldOutcome> {
    let prompt = format!(
        "Zeitstempel in s (aktuell {:.2}, Enter = behalten, 'l' = löschen): ",
        split.snapped_timestamp_sec
    );
    let Some(ts_raw) = prompt_line(reader, writer, &prompt)? else {
        return Ok(SplitFieldOutcome::Keep);
    };
    if is_delete_token(&ts_raw) {
        return Ok(SplitFieldOutcome::Delete);
    }
    apply_optional_timestamp(split, &ts_raw, writer)
}

fn apply_optional_timestamp<W: Write>(
    split: &mut InternalSplit,
    raw: &str,
    writer: &mut W,
) -> Result<SplitFieldOutcome> {
    if raw.trim().is_empty() {
        return Ok(SplitFieldOutcome::Update(split.clone()));
    }
    let new_ts = match parse_decimal_sec(raw) {
        Ok(v) => v,
        Err(err) => {
            writeln!(writer, "Fehler: {err:#}")?;
            return Ok(SplitFieldOutcome::Keep);
        }
    };
    if (new_ts - split.snapped_timestamp_sec).abs() > f64::EPSILON {
        split.snapped_timestamp_sec = new_ts;
        split.warning = None;
    }
    Ok(SplitFieldOutcome::Update(split.clone()))
}

fn prompt_split_pause<R: BufRead, W: Write>(
    split: &mut InternalSplit,
    policy: &merge_tracks_core::config::PausePolicy,
    reader: &mut R,
    writer: &mut W,
) -> Result<SplitFieldOutcome> {
    let prompt = format!(
        "Zusätzliche Pause in s (aktuell {:.2}, max. {:.2}, 0/'l' = löschen, Enter = behalten): ",
        split.pause_duration_sec, policy.max_pause_sec
    );
    let Some(pause_raw) = prompt_line(reader, writer, &prompt)? else {
        return Ok(SplitFieldOutcome::Keep);
    };
    if is_delete_token(&pause_raw) {
        return Ok(SplitFieldOutcome::Delete);
    }
    apply_optional_pause(split, &pause_raw, writer)
}

fn apply_optional_pause<W: Write>(
    split: &mut InternalSplit,
    raw: &str,
    writer: &mut W,
) -> Result<SplitFieldOutcome> {
    if raw.trim().is_empty() {
        return Ok(SplitFieldOutcome::Update(split.clone()));
    }
    match parse_decimal_sec(raw) {
        Ok(0.0) => Ok(SplitFieldOutcome::Delete),
        Ok(v) => {
            split.pause_duration_sec = v;
            Ok(SplitFieldOutcome::Update(split.clone()))
        }
        Err(err) => {
            writeln!(writer, "Fehler: {err:#}")?;
            Ok(SplitFieldOutcome::Keep)
        }
    }
}

fn prompt_split_reason<R: BufRead, W: Write>(
    mut split: InternalSplit,
    reader: &mut R,
    writer: &mut W,
) -> Result<SplitFieldOutcome> {
    let prompt = format!(
        "Begründung (aktuell '{}', Enter = behalten): ",
        optional_dash(&split.reason)
    );
    let Some(reason_raw) = prompt_line(reader, writer, &prompt)? else {
        return Ok(SplitFieldOutcome::Keep);
    };
    if !reason_raw.trim().is_empty() {
        split.reason = reason_raw.trim().to_owned();
    }
    Ok(SplitFieldOutcome::Update(split))
}

fn add_new_split<R: BufRead, W: Write>(
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    let Some(split) = prompt_new_split(
        &state.plan.tracks,
        &validation.config.pause_policy,
        reader,
        writer,
    )?
    else {
        return Ok(());
    };
    let mut candidate = state.plan.clone();
    candidate.internal_splits.push(split);
    if try_apply_candidate_plan(candidate, state, validation, writer)? {
        writeln!(writer, "Neuer Split hinzugefügt.")?;
    }
    Ok(())
}

fn prompt_new_split<R: BufRead, W: Write>(
    tracks: &[TrackInfo],
    policy: &merge_tracks_core::config::PausePolicy,
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<InternalSplit>> {
    let Some(track) = choose_track_for_split(tracks, reader, writer)? else {
        return Ok(None);
    };
    let Some((ts, dur)) = read_split_timing(policy, reader, writer)? else {
        return Ok(None);
    };
    let Some(reason_raw) = prompt_line(reader, writer, "Begründung (optional): ")? else {
        return Ok(None);
    };
    Ok(Some(build_manual_split(track.index, ts, dur, &reason_raw)))
}

fn read_split_timing<R: BufRead, W: Write>(
    policy: &merge_tracks_core::config::PausePolicy,
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<(f64, f64)>> {
    let Some(ts) = prompt_decimal_value(reader, writer, "Zeitstempel in s: ")? else {
        return Ok(None);
    };
    let pause_prompt = format!(
        "Zusätzliche Pause in s (max. {:.2}): ",
        policy.max_pause_sec
    );
    let Some(dur) = prompt_decimal_value(reader, writer, &pause_prompt)? else {
        return Ok(None);
    };
    Ok(Some((ts, dur)))
}

fn build_manual_split(
    track_index: u32,
    ts: f64,
    pause_sec: f64,
    reason_raw: &str,
) -> InternalSplit {
    let reason = if reason_raw.trim().is_empty() {
        "Manuell hinzugefügt".to_owned()
    } else {
        reason_raw.trim().to_owned()
    };
    InternalSplit {
        track_index,
        llm_timestamp_sec: ts,
        snapped_timestamp_sec: ts,
        pause_duration_sec: pause_sec,
        anchor_before: String::new(),
        anchor_after: String::new(),
        reason,
        confidence: Confidence::Medium,
        warning: None,
    }
}

fn choose_track_for_split<'a, R: BufRead, W: Write>(
    tracks: &'a [TrackInfo],
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<&'a TrackInfo>> {
    if tracks.is_empty() {
        writeln!(writer, "Keine Tracks vorhanden.")?;
        return Ok(None);
    }
    let ids = tracks
        .iter()
        .map(|t| t.index.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let Some(raw) = prompt_line(reader, writer, &format!("Track-Index ({ids}): "))? else {
        return Ok(None);
    };
    find_track_by_input(&raw, tracks, writer)
}

fn find_track_by_input<'a, W: Write>(
    raw: &str,
    tracks: &'a [TrackInfo],
    writer: &mut W,
) -> Result<Option<&'a TrackInfo>> {
    let Ok(idx) = raw.trim().parse::<u32>() else {
        writeln!(writer, "Ungültiger Track-Index '{raw}'.")?;
        return Ok(None);
    };
    let found = tracks.iter().find(|t| t.index == idx);
    match found {
        Some(track) => {
            writeln!(
                writer,
                "Track {}: Dauer {:.2} s, {} Stille-Kandidat(en).",
                track.index,
                track.duration_sec,
                track.silence_intervals.len()
            )?;
        }
        None => writeln!(writer, "Track {idx} nicht gefunden.")?,
    }
    Ok(found)
}

fn edit_metadata_menu<R: BufRead, W: Write>(
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    writeln!(
        writer,
        "Metadaten anpassen (Enter = aktuellen Wert behalten):"
    )?;
    let mut candidate = state.plan.clone();
    if !read_metadata_fields(&mut candidate.metadata, reader, writer)? {
        return Ok(());
    }
    if try_apply_candidate_plan(candidate, state, validation, writer)? {
        writeln!(writer, "Metadaten aktualisiert.")?;
    }
    Ok(())
}

fn read_metadata_fields<R: BufRead, W: Write>(
    meta: &mut AudioMetadata,
    reader: &mut R,
    writer: &mut W,
) -> Result<bool> {
    let fields = [
        ("title", &mut meta.title),
        ("album", &mut meta.album),
        ("artist", &mut meta.artist),
        ("album_artist", &mut meta.album_artist),
        ("description", &mut meta.description),
    ];
    for (label, value) in fields {
        if !prompt_string_field(label, value, reader, writer)? {
            return Ok(false);
        }
    }
    if !prompt_track_number_field(&mut meta.track_number, reader, writer)? {
        return Ok(false);
    }
    prompt_string_field("output_filename", &mut meta.output_filename, reader, writer)
}

fn prompt_string_field<R: BufRead, W: Write>(
    label: &str,
    value: &mut String,
    reader: &mut R,
    writer: &mut W,
) -> Result<bool> {
    let prompt = format!("  {label} [{}]: ", optional_dash(value));
    let Some(input) = prompt_line(reader, writer, &prompt)? else {
        return Ok(false);
    };
    if !input.trim().is_empty() {
        *value = input.trim().to_owned();
    }
    Ok(true)
}

fn prompt_track_number_field<R: BufRead, W: Write>(
    track_number: &mut Option<u32>,
    reader: &mut R,
    writer: &mut W,
) -> Result<bool> {
    let current = track_number.map_or_else(|| "–".to_owned(), |n| n.to_string());
    let prompt = format!("  track [{current}] ('-' = leeren): ");
    let Some(input) = prompt_line(reader, writer, &prompt)? else {
        return Ok(false);
    };
    match parse_track_number_input(&input) {
        TrackNumberEdit::Keep => Ok(true),
        TrackNumberEdit::Set(val) => {
            *track_number = val;
            Ok(true)
        }
        TrackNumberEdit::Invalid(msg) => {
            writeln!(writer, "Fehler: {msg}")?;
            Ok(false)
        }
    }
}

enum TrackNumberEdit {
    Keep,
    Set(Option<u32>),
    Invalid(String),
}

fn parse_track_number_input(raw: &str) -> TrackNumberEdit {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return TrackNumberEdit::Keep;
    }
    if trimmed == "-" {
        return TrackNumberEdit::Set(None);
    }
    match trimmed.parse::<u32>() {
        Ok(num) if num >= 1 => TrackNumberEdit::Set(Some(num)),
        Ok(_) => TrackNumberEdit::Invalid("ID3-Tracknummer muss >= 1 sein".to_owned()),
        Err(_) => TrackNumberEdit::Invalid(format!("Ungültige Tracknummer '{trimmed}'")),
    }
}

fn handle_editor_workflow<R: BufRead, W: Write>(
    state: &mut ValidatedPlanState,
    validation: &ValidationContext<'_>,
    reader: &mut R,
    writer: &mut W,
    editor: &mut dyn EditorRunner,
) -> Result<bool> {
    let Some(format) = choose_editor_format(reader, writer)? else {
        return Ok(false);
    };
    let temp = write_temp_plan(&state.plan, format)?;
    let mut ctx = EditorLoopCtx {
        path: temp.path(),
        format,
        validation,
        reader,
        writer,
        editor,
    };
    run_editor_retry_loop(&mut ctx, state)
}

fn write_temp_plan(plan: &MergePlan, format: PlanFormat) -> Result<tempfile::NamedTempFile> {
    let serialized = serialize_plan(plan, format)?;
    let suffix = match format {
        PlanFormat::Toml => ".toml",
        PlanFormat::Json => ".json",
    };
    let mut temp = TempFileBuilder::new()
        .prefix("merge-tracks-plan-")
        .suffix(suffix)
        .tempfile()
        .context("Temporäre Plan-Datei konnte nicht angelegt werden")?;
    temp.write_all(serialized.as_bytes())?;
    temp.flush()?;
    Ok(temp)
}

fn choose_editor_format<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<PlanFormat>> {
    loop {
        let Some(raw) = prompt_line(
            reader,
            writer,
            "Format für $EDITOR: [t] TOML (Standard) / [j] JSON [t]: ",
        )?
        else {
            return Ok(None);
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "t" | "toml" => return Ok(Some(PlanFormat::Toml)),
            "j" | "json" => return Ok(Some(PlanFormat::Json)),
            other => writeln!(
                writer,
                "Unbekanntes Format '{other}'. Bitte t oder j wählen."
            )?,
        }
    }
}

fn serialize_plan(plan: &MergePlan, format: PlanFormat) -> Result<String> {
    match format {
        PlanFormat::Toml => plan
            .to_toml_pretty()
            .context("MergePlan konnte nicht als TOML serialisiert werden"),
        PlanFormat::Json => plan
            .to_json_pretty()
            .context("MergePlan konnte nicht als JSON serialisiert werden"),
    }
}

fn parse_edited_plan(content: &str, format: PlanFormat) -> Result<MergePlan> {
    match format {
        PlanFormat::Toml => {
            MergePlan::from_toml_str(content).context("Ungültiges TOML im bearbeiteten MergePlan")
        }
        PlanFormat::Json => {
            MergePlan::from_json_str(content).context("Ungültiges JSON im bearbeiteten MergePlan")
        }
    }
}

struct EditorLoopCtx<'a, R, W> {
    path: &'a Path,
    format: PlanFormat,
    validation: &'a ValidationContext<'a>,
    reader: &'a mut R,
    writer: &'a mut W,
    editor: &'a mut dyn EditorRunner,
}

fn run_editor_retry_loop<R: BufRead, W: Write>(
    ctx: &mut EditorLoopCtx<'_, R, W>,
    state: &mut ValidatedPlanState,
) -> Result<bool> {
    loop {
        let pass = run_single_editor_pass(ctx.path, ctx.format, ctx.validation, ctx.editor);
        if let Some(accepted) = handle_editor_pass_result(pass, state, ctx.reader, ctx.writer)? {
            return Ok(accepted);
        }
    }
}

fn handle_editor_pass_result<R: BufRead, W: Write>(
    pass: Result<ValidatedPlanState>,
    state: &mut ValidatedPlanState,
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<bool>> {
    match pass {
        Ok(updated) => apply_accepted_editor_plan(updated, state, writer),
        Err(err) => handle_editor_error(err, reader, writer),
    }
}

fn apply_accepted_editor_plan<W: Write>(
    updated: ValidatedPlanState,
    state: &mut ValidatedPlanState,
    writer: &mut W,
) -> Result<Option<bool>> {
    if let Some(notice) = &updated.sanitization_notice {
        writeln!(writer, "Hinweis: {notice}")?;
    }
    *state = updated;
    writeln!(writer, "Bearbeiteter MergePlan übernommen.")?;
    Ok(Some(true))
}

fn handle_editor_error<R: BufRead, W: Write>(
    err: anyhow::Error,
    reader: &mut R,
    writer: &mut W,
) -> Result<Option<bool>> {
    writeln!(writer, "Fehler beim Übernehmen des Plans: {err:#}")?;
    if prompt_editor_retry(reader, writer)? {
        return Ok(None);
    }
    writeln!(
        writer,
        "Änderungen verworfen; vorheriger Plan bleibt aktiv."
    )?;
    Ok(Some(false))
}

fn run_single_editor_pass(
    path: &Path,
    format: PlanFormat,
    validation: &ValidationContext<'_>,
    editor: &mut dyn EditorRunner,
) -> Result<ValidatedPlanState> {
    editor.edit_file(path)?;
    let content =
        fs::read_to_string(path).context("Bearbeitete Plan-Datei konnte nicht gelesen werden")?;
    let plan = parse_edited_plan(&content, format)?;
    revalidate_plan(plan, validation)
}

fn prompt_editor_retry<R: BufRead, W: Write>(reader: &mut R, writer: &mut W) -> Result<bool> {
    loop {
        let Some(raw) = prompt_line(
            reader,
            writer,
            "[w] Weiter im Editor korrigieren / [v] Änderungen verwerfen [w]: ",
        )?
        else {
            return Ok(false);
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "w" | "weiter" => return Ok(true),
            "v" | "verwerfen" | "a" | "abbrechen" => return Ok(false),
            other => writeln!(
                writer,
                "Unbekannte Auswahl '{other}'. Bitte w oder v eingeben."
            )?,
        }
    }
}

fn handle_save_plan<R: BufRead, W: Write>(
    plan: &MergePlan,
    default_dir: &Path,
    reader: &mut R,
    writer: &mut W,
) -> Result<()> {
    let default_path = default_dir.join("merge-plan.json");
    let prompt = format!("Zielpfad [{}]: ", default_path.display());
    let Some(raw) = prompt_line(reader, writer, &prompt)? else {
        return Ok(());
    };
    let target = if raw.trim().is_empty() {
        default_path
    } else {
        PathBuf::from(raw.trim())
    };
    match save_merge_plan(plan, &target) {
        Ok(format) => {
            writeln!(
                writer,
                "MergePlan ({format:?}) gespeichert unter: {}",
                target.display()
            )?;
        }
        Err(err) => {
            writeln!(writer, "Plan konnte nicht gespeichert werden: {err}")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_tracks_core::{
        EncodingProfile, PipelineStage, SilenceInterval, build_ffmpeg_command,
    };
    use std::io::Cursor;

    type EditorAction = Box<dyn FnMut(&Path) -> Result<()>>;

    struct ScriptedEditor {
        actions: Vec<EditorAction>,
        call_count: usize,
        paths: Vec<PathBuf>,
    }

    impl fmt::Debug for ScriptedEditor {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("ScriptedEditor")
                .field("call_count", &self.call_count)
                .field("paths", &self.paths)
                .finish_non_exhaustive()
        }
    }

    impl ScriptedEditor {
        fn new(actions: Vec<EditorAction>) -> Self {
            Self {
                actions,
                call_count: 0,
                paths: Vec::new(),
            }
        }
    }

    impl EditorRunner for ScriptedEditor {
        fn edit_file(&mut self, path: &Path) -> Result<()> {
            self.paths.push(path.to_path_buf());
            let idx = self.call_count;
            self.call_count += 1;
            if let Some(action) = self.actions.get_mut(idx) {
                action(path)
            } else {
                Ok(())
            }
        }
    }

    fn sample_plan() -> MergePlan {
        let mut plan = MergePlan::new(
            vec![
                TrackInfo {
                    index: 1,
                    path: PathBuf::from("track1.mp3"),
                    duration_sec: 10.0,
                    sample_rate: 44_100,
                    channel_layout: "stereo".to_owned(),
                    codec: Some("mp3".to_owned()),
                    bitrate_bps: Some(320_000),
                    silence_intervals: vec![
                        SilenceInterval::from_bounds(3.0, 4.0).expect("silence"),
                    ],
                },
                TrackInfo {
                    index: 2,
                    path: PathBuf::from("track2.mp3"),
                    duration_sec: 8.0,
                    sample_rate: 44_100,
                    channel_layout: "stereo".to_owned(),
                    codec: Some("mp3".to_owned()),
                    bitrate_bps: Some(320_000),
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
            EncodingProfile::default(),
        );
        plan.between_track_pauses.push(BetweenTrackPause {
            after_track_index: 1,
            duration_sec: 1.5,
            reason: "Übergang".to_owned(),
        });
        plan.internal_splits.push(InternalSplit {
            track_index: 1,
            llm_timestamp_sec: 3.4,
            snapped_timestamp_sec: 3.5,
            pause_duration_sec: 2.0,
            anchor_before: "Vorher.".to_owned(),
            anchor_after: "Nachher.".to_owned(),
            reason: "Ansage".to_owned(),
            confidence: Confidence::Low,
            warning: Some("Kein Stille-Tal".to_owned()),
        });
        plan
    }

    /// Weite Obergrenze: Diese Tests prüfen den Editor-Ablauf, nicht die Pausen-Defaults.
    fn test_config() -> Config {
        let mut config = Config::default();
        config.pause_policy.max_pause_sec = 5.0;
        config
    }

    fn build_state(plan: MergePlan, dir: &Path, cfg: &Config) -> ValidatedPlanState {
        let ctx = ValidationContext {
            default_output_dir: dir,
            output_override: None,
            config: cfg,
            export_options: &ExportOptions::default(),
        };
        revalidate_plan(plan, &ctx).expect("valid initial state")
    }

    #[test]
    fn color_detection_respects_tty_and_no_color() {
        assert!(!should_use_color_with_env(false, None));
        assert!(should_use_color_with_env(true, None));
        assert!(should_use_color_with_env(true, Some(OsStr::new(""))));
        assert!(!should_use_color_with_env(true, Some(OsStr::new("1"))));
    }

    #[test]
    fn ensure_interactive_stdin_points_to_auto_and_dry_run() {
        ensure_interactive_stdin(true).expect("tty allowed");
        let err = ensure_interactive_stdin(false).expect_err("non-tty blocked");
        let msg = err.to_string();
        assert!(msg.contains("--auto"));
        assert!(msg.contains("--dry-run"));
    }

    #[test]
    fn split_and_resolve_editor_command_handle_quotes_and_fallbacks() {
        assert_eq!(
            split_editor_command("code --wait").expect("flags"),
            vec!["code", "--wait"]
        );
        assert_eq!(
            split_editor_command("\"/opt/my editor/bin\" -n --wait").expect("quoted"),
            vec!["/opt/my editor/bin", "-n", "--wait"]
        );
        assert_eq!(
            split_editor_command("sh\\ -x 'a b'").expect("escape"),
            vec!["sh -x", "a b"]
        );
        assert!(split_editor_command("  ").is_err());
        assert!(split_editor_command("\"unclosed").is_err());
        assert!(split_editor_command("trailing\\").is_err());

        assert_eq!(
            resolve_editor_spec(Some(OsStr::new("nvim")), Some(OsStr::new("nano")), "vi")
                .expect("visual wins"),
            vec!["nvim"]
        );
        assert_eq!(
            resolve_editor_spec(Some(OsStr::new("  ")), Some(OsStr::new("nano")), "vi")
                .expect("editor fallback"),
            vec!["nano"]
        );
        assert_eq!(
            resolve_editor_spec(None, None, "vi").expect("default fallback"),
            vec!["vi"]
        );
    }

    #[test]
    fn format_review_summary_supports_plain_and_colored_output() {
        let plan = sample_plan();
        let out_path = PathBuf::from("out/Kapitel 58.mp3");
        let spec = build_ffmpeg_command(&plan, &out_path, &ExportOptions::default()).expect("spec");
        let warnings = vec![PipelineWarning {
            stage: PipelineStage::Discovery,
            message: "Lücke erkannt".to_owned(),
        }];
        let notes = vec!["LLM-Notiz".to_owned()];
        let ctx = SummaryContext {
            plan: &plan,
            output_path: &out_path,
            command_spec: &spec,
            warnings: &warnings,
            llm_notes: &notes,
            transcript_label: Some("buch.txt"),
        };

        let plain = format_review_summary(&ctx, false);
        assert!(!plain.contains("\x1b["));
        assert!(plain.contains("=== Merge-Plan (Review) ==="));
        assert!(plain.contains("track1.mp3"));
        assert!(plain.contains("track2.mp3"));
        assert!(plain.contains("Nach Track 1"));
        assert!(plain.contains("Anker: \"Vorher.\" | \"Nachher.\""));
        assert!(plain.contains("[! NIEDRIG !]"));
        assert!(plain.contains("WARNUNG: Kein Stille-Tal"));
        assert!(plain.contains("WARNUNG: [Track-Erkennung] Lücke erkannt"));
        assert!(plain.contains("Kapitel 58.mp3"));
        assert!(plain.contains("ffmpeg"));

        let colored = format_review_summary(&ctx, true);
        assert!(colored.contains("\x1b[1;31m"));
        assert!(colored.contains("\x1b[1;33m"));
        assert!(colored.contains(ANSI_RESET));
    }

    #[test]
    fn revalidate_plan_sanitizes_sorts_and_rejects_invalid_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = test_config();
        let export_opts = ExportOptions::default();
        let ctx = ValidationContext {
            default_output_dir: dir.path(),
            output_override: None,
            config: &cfg,
            export_options: &export_opts,
        };

        let mut plan = sample_plan();
        plan.metadata.output_filename = "../Kapitel: 58".to_owned();
        plan.internal_splits.push(InternalSplit {
            track_index: 1,
            llm_timestamp_sec: 1.5,
            snapped_timestamp_sec: 1.5,
            pause_duration_sec: 1.0,
            anchor_before: String::new(),
            anchor_after: String::new(),
            reason: "Spät eingefügt".to_owned(),
            confidence: Confidence::High,
            warning: None,
        });
        let valid = revalidate_plan(plan, &ctx).expect("should sanitize and sort");
        assert_eq!(valid.plan.metadata.output_filename, "Kapitel - 58.mp3");
        assert!(valid.sanitization_notice.is_some());
        assert_eq!(valid.plan.internal_splits[0].snapped_timestamp_sec, 1.5);
        assert_eq!(valid.plan.internal_splits[1].snapped_timestamp_sec, 3.5);

        // Policy-Verstoß (Pause > 5.0 s)
        let mut too_long = sample_plan();
        too_long.between_track_pauses[0].duration_sec = 9.0;
        assert!(revalidate_plan(too_long, &ctx).is_err());

        // Split außerhalb der Track-Dauer
        let mut oob = sample_plan();
        oob.internal_splits[0].snapped_timestamp_sec = 12.0;
        assert!(revalidate_plan(oob, &ctx).is_err());

        // Zu enge Splits
        let mut too_close = sample_plan();
        too_close.internal_splits.push(InternalSplit {
            track_index: 1,
            llm_timestamp_sec: 3.8,
            snapped_timestamp_sec: 3.8,
            pause_duration_sec: 1.0,
            anchor_before: String::new(),
            anchor_after: String::new(),
            reason: String::new(),
            confidence: Confidence::High,
            warning: None,
        });
        assert!(revalidate_plan(too_close, &ctx).is_err());

        // Ungültiger Dateiname / Tracknummer 0
        let mut bad_name = sample_plan();
        bad_name.metadata.output_filename = "..".to_owned();
        assert!(revalidate_plan(bad_name, &ctx).is_err());

        let mut bad_track_num = sample_plan();
        bad_track_num.metadata.track_number = Some(0);
        assert!(revalidate_plan(bad_track_num, &ctx).is_err());

        // Doppelte Zwischen-Track-Pause
        let mut dup_pause = sample_plan();
        dup_pause.between_track_pauses.push(BetweenTrackPause {
            after_track_index: 1,
            duration_sec: 1.0,
            reason: "Dup".to_owned(),
        });
        assert!(revalidate_plan(dup_pause, &ctx).is_err());
    }

    #[test]
    fn review_session_handles_export_cancel_eof_and_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = test_config();
        let export_opts = ExportOptions::default();
        let plan_save_path = dir.path().join("saved.json");
        let mut editor = ScriptedEditor::new(Vec::new());

        // Invalid input -> save -> export
        let input_str = format!("x\ns\n{}\nj\n", plan_save_path.display());
        let mut reader = Cursor::new(input_str.as_bytes());
        let mut writer = Vec::new();
        let decision = run_review_session(
            ReviewSessionInput {
                initial_state: build_state(sample_plan(), dir.path(), &cfg),
                validation: ValidationContext {
                    default_output_dir: dir.path(),
                    output_override: None,
                    config: &cfg,
                    export_options: &export_opts,
                },
                warnings: &[],
                llm_notes: &[],
                transcript_label: None,
                use_color: false,
            },
            &mut reader,
            &mut writer,
            &mut editor,
        )
        .expect("session ok");
        assert!(matches!(decision, ReviewDecision::Export(_)));
        assert!(plan_save_path.is_file());
        let text = String::from_utf8(writer).expect("utf-8");
        assert!(text.contains("Unbekannte Auswahl 'x'"));

        // Explicit cancel
        let mut reader = Cursor::new(b"a\n");
        let mut writer = Vec::new();
        let cancel = run_review_session(
            ReviewSessionInput {
                initial_state: build_state(sample_plan(), dir.path(), &cfg),
                validation: ValidationContext {
                    default_output_dir: dir.path(),
                    output_override: None,
                    config: &cfg,
                    export_options: &export_opts,
                },
                warnings: &[],
                llm_notes: &[],
                transcript_label: None,
                use_color: false,
            },
            &mut reader,
            &mut writer,
            &mut editor,
        )
        .expect("cancel ok");
        assert!(matches!(cancel, ReviewDecision::Cancel));

        // EOF cancel
        let mut reader = Cursor::new(b"");
        let mut writer = Vec::new();
        let eof = run_review_session(
            ReviewSessionInput {
                initial_state: build_state(sample_plan(), dir.path(), &cfg),
                validation: ValidationContext {
                    default_output_dir: dir.path(),
                    output_override: None,
                    config: &cfg,
                    export_options: &export_opts,
                },
                warnings: &[],
                llm_notes: &[],
                transcript_label: None,
                use_color: false,
            },
            &mut reader,
            &mut writer,
            &mut editor,
        )
        .expect("eof ok");
        assert!(matches!(eof, ReviewDecision::Cancel));
    }

    #[test]
    fn quick_edit_modifies_pauses_splits_and_metadata_with_validation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = test_config();
        let export_opts = ExportOptions::default();
        let mut editor = ScriptedEditor::new(Vec::new());

        // [p] -> [1] invalid 9.0 rejected -> [1] valid 2,25 -> [2] edit split #1 ts=4,0 pause=1,25
        //     -> [2] add split track 2 @ 3.0 pause 1.0 -> [3] update title, clear track, bad/sanitized filename
        //     -> [z] -> [j]
        let script = concat!(
            "p\n",
            "1\n1\n9.0\n\n",
            "1\n1\n2,25\nLängere Pause\n",
            "2\n1\n4,0\n1,25\nManuell\n",
            "2\n+\n2\n3.0\n1.0\nBonus\n",
            "3\nNeuer Titel\n\n\n\n\n-\n../Neu: Kapitel\n",
            "z\n",
            "j\n"
        );
        let mut reader = Cursor::new(script.as_bytes());
        let mut writer = Vec::new();
        let decision = run_review_session(
            ReviewSessionInput {
                initial_state: build_state(sample_plan(), dir.path(), &cfg),
                validation: ValidationContext {
                    default_output_dir: dir.path(),
                    output_override: None,
                    config: &cfg,
                    export_options: &export_opts,
                },
                warnings: &[],
                llm_notes: &[],
                transcript_label: None,
                use_color: false,
            },
            &mut reader,
            &mut writer,
            &mut editor,
        )
        .expect("quick edit session");

        let ReviewDecision::Export(state) = decision else {
            panic!("expected export");
        };
        assert!((state.plan.between_track_pauses[0].duration_sec - 2.25).abs() < 1e-9);
        assert_eq!(state.plan.internal_splits.len(), 2);
        assert!((state.plan.internal_splits[0].snapped_timestamp_sec - 4.0).abs() < 1e-9);
        assert!(state.plan.internal_splits[0].warning.is_none());
        assert_eq!(state.plan.internal_splits[1].track_index, 2);
        assert_eq!(state.plan.metadata.title, "Neuer Titel");
        assert_eq!(state.plan.metadata.track_number, None);
        assert_eq!(state.plan.metadata.output_filename, "Neu - Kapitel.mp3");
        let log = String::from_utf8(writer).expect("utf-8");
        assert!(log.contains("Änderung nicht übernommen"));
        assert!(log.contains("Dateiname wurde bereinigt"));
    }

    #[test]
    fn quick_edit_can_remove_between_pause_and_internal_split() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = test_config();
        let export_opts = ExportOptions::default();
        let mut editor = ScriptedEditor::new(Vec::new());

        let script = "p\n1\n1\n0\n2\n1\nl\nz\nj\n";
        let mut reader = Cursor::new(script.as_bytes());
        let mut writer = Vec::new();
        let ReviewDecision::Export(state) = run_review_session(
            ReviewSessionInput {
                initial_state: build_state(sample_plan(), dir.path(), &cfg),
                validation: ValidationContext {
                    default_output_dir: dir.path(),
                    output_override: None,
                    config: &cfg,
                    export_options: &export_opts,
                },
                warnings: &[],
                llm_notes: &[],
                transcript_label: None,
                use_color: false,
            },
            &mut reader,
            &mut writer,
            &mut editor,
        )
        .expect("remove session") else {
            panic!("expected export");
        };
        assert!(state.plan.between_track_pauses.is_empty());
        assert!(state.plan.internal_splits.is_empty());
    }

    #[test]
    fn editor_workflow_retries_after_syntax_error_and_keeps_same_tempfile() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = test_config();
        let export_opts = ExportOptions::default();

        let mut editor = ScriptedEditor::new(vec![
            Box::new(|path| {
                fs::write(path, "invalid = [toml")?;
                Ok(())
            }),
            Box::new(|path| {
                let mut plan = sample_plan();
                plan.metadata.title = "Aus TOML Editor".to_owned();
                plan.internal_splits[0].pause_duration_sec = 1.75;
                fs::write(path, plan.to_toml_pretty()?)?;
                Ok(())
            }),
        ]);

        // [e] -> Enter (default TOML) -> syntax error -> [w] retry -> valid -> [j] export
        let mut reader = Cursor::new(b"e\n\nw\nj\n");
        let mut writer = Vec::new();
        let ReviewDecision::Export(state) = run_review_session(
            ReviewSessionInput {
                initial_state: build_state(sample_plan(), dir.path(), &cfg),
                validation: ValidationContext {
                    default_output_dir: dir.path(),
                    output_override: None,
                    config: &cfg,
                    export_options: &export_opts,
                },
                warnings: &[],
                llm_notes: &[],
                transcript_label: None,
                use_color: false,
            },
            &mut reader,
            &mut writer,
            &mut editor,
        )
        .expect("editor retry ok") else {
            panic!("expected export");
        };
        assert_eq!(editor.call_count, 2);
        assert_eq!(editor.paths[0], editor.paths[1]);
        assert_eq!(state.plan.metadata.title, "Aus TOML Editor");
        assert!((state.plan.internal_splits[0].pause_duration_sec - 1.75).abs() < 1e-9);
        let log = String::from_utf8(writer).expect("utf-8");
        assert!(log.contains("Ungültiges TOML"));
    }

    fn run_scripted_session(
        input_bytes: &[u8],
        editor: &mut ScriptedEditor,
    ) -> (ReviewDecision, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = test_config();
        let export_opts = ExportOptions::default();
        let mut reader = Cursor::new(input_bytes);
        let mut writer = Vec::new();
        let decision = run_review_session(
            ReviewSessionInput {
                initial_state: build_state(sample_plan(), dir.path(), &cfg),
                validation: ValidationContext {
                    default_output_dir: dir.path(),
                    output_override: None,
                    config: &cfg,
                    export_options: &export_opts,
                },
                warnings: &[],
                llm_notes: &[],
                transcript_label: None,
                use_color: false,
            },
            &mut reader,
            &mut writer,
            editor,
        )
        .expect("scripted session ok");
        (decision, String::from_utf8(writer).expect("utf-8"))
    }

    #[test]
    fn editor_workflow_supports_json_edit() {
        let mut ok_editor = ScriptedEditor::new(vec![Box::new(|path| {
            let mut plan = sample_plan();
            plan.metadata.title = "Aus JSON Editor".to_owned();
            fs::write(path, plan.to_json_pretty()?)?;
            Ok(())
        })]);
        let (decision, _) = run_scripted_session(b"e\nj\nj\n", &mut ok_editor);
        let ReviewDecision::Export(state) = decision else {
            panic!("expected export");
        };
        assert_eq!(state.plan.metadata.title, "Aus JSON Editor");
        assert_eq!(
            ok_editor.paths[0].extension().and_then(|e| e.to_str()),
            Some("json")
        );
    }

    #[test]
    fn editor_workflow_discards_changes_on_validation_or_editor_error() {
        let mut bad_editor = ScriptedEditor::new(vec![Box::new(|path| {
            let mut plan = sample_plan();
            plan.internal_splits[0].snapped_timestamp_sec = 999.0;
            fs::write(path, plan.to_toml_pretty()?)?;
            Ok(())
        })]);
        let (decision, log) = run_scripted_session(b"e\nt\nv\nj\n", &mut bad_editor);
        let ReviewDecision::Export(kept) = decision else {
            panic!("expected export");
        };
        assert!((kept.plan.internal_splits[0].snapped_timestamp_sec - 3.5).abs() < 1e-9);
        assert!(log.contains("Änderungen verworfen"));

        let mut fail_editor = ScriptedEditor::new(vec![Box::new(|_| bail!("Editor abgestürzt"))]);
        let (after_decision, _) = run_scripted_session(b"e\n\nv\nj\n", &mut fail_editor);
        let ReviewDecision::Export(after_fail) = after_decision else {
            panic!("expected export");
        };
        assert_eq!(after_fail.plan.metadata.title, "Kapitel 58");
    }
}

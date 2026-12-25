//! Kommandozeilen-Einstiegspunkt für `merge-tracks`.

use clap::Parser;

/// Befehlszeilenargumente für `merge-tracks`.
#[derive(Debug, Parser)]
#[command(
    name = merge_tracks_core::APP_NAME,
    version = merge_tracks_core::VERSION,
    about = "Führt Hörbuch-MP3-Tracks mit kontextsensiblen Pausen und Metadaten zusammen"
)]
struct Cli {}

fn run(_cli: &Cli) -> anyhow::Result<String> {
    Ok(format!(
        "{} – Workspace eingerichtet; Pipeline folgt ab Milestone M1–M4.",
        merge_tracks_core::app_banner()
    ))
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    println!("{}", run(&cli)?);
    Ok(())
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
    fn run_reports_app_banner() {
        let cli = Cli::parse_from(["merge-tracks"]);
        let output = run(&cli).expect("run should succeed");
        assert!(output.contains(&merge_tracks_core::app_banner()));
    }
}

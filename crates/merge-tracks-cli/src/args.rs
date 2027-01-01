//! Befehlszeilenargumente für `merge-tracks` via `clap`.

use std::path::PathBuf;

use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use merge_tracks_core::{APP_NAME, DEFAULT_OAUTH_CALLBACK_TIMEOUT_SECS, GoogleOAuthScope, VERSION};

/// Befehlszeilenargumente für `merge-tracks`.
#[derive(Debug, Parser)]
#[command(
    name = APP_NAME,
    version = VERSION,
    about = "Führt Hörbuch-MP3-Tracks mit kontextsensiblen Pausen und Metadaten zusammen",
    subcommand_negates_reqs = true,
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// Optionale Unterbefehle (z. B. `api-key` zur Verwaltung im System-Keyring).
    #[command(subcommand)]
    pub command: Option<CliCommand>,

    /// Verzeichnis mit den durchnummerierten `track{i}.mp3`-Dateien.
    #[arg(long, value_name = "DIR", required_unless_present = "from_plan")]
    pub dir: Option<PathBuf>,

    /// Google-Doc-URL (öffentlich geteilt oder privat via `google-auth login`) oder Pfad zu einem Transcript.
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
    #[arg(long, conflicts_with_all = ["dry_run", "review"])]
    pub auto: bool,

    /// Nur Plan und reproduzierbaren `ffmpeg`-Befehl ausgeben (ohne Audio-Export).
    #[arg(long, conflicts_with_all = ["auto", "review"])]
    pub dry_run: bool,

    /// Plan vor dem Export im interaktiven Review prüfen und bearbeiten (Standard bei `--dir`, optional bei `--from-plan`).
    #[arg(long, conflicts_with_all = ["auto", "dry_run"])]
    pub review: bool,

    /// Erzeugten (oder geladenen) `MergePlan` als JSON/TOML speichern.
    #[arg(long, value_name = "FILE")]
    pub export_plan: Option<PathBuf>,

    /// Gespeicherten `MergePlan` deterministisch ohne LLM-Aufruf exportieren (optional mit `--review`).
    #[arg(long, value_name = "FILE")]
    pub from_plan: Option<PathBuf>,

    /// LLM-Modellbezeichner überschreiben (z. B. `gemini-3.8-flash`).
    #[arg(long, value_name = "MODEL", conflicts_with = "from_plan")]
    pub model: Option<String>,

    /// Ausführlichere Log-Ausgaben auf `stderr` (`-v` Debug, `-vv` Trace).
    #[arg(short, long, action = ArgAction::Count, global = true)]
    pub verbose: u8,
}

/// Top-Level-Unterbefehle der CLI.
#[derive(Debug, Subcommand)]
pub enum CliCommand {
    /// Verwaltet den Gemini-API-Key im System-Keyring.
    ApiKey {
        /// Auszuführende Keyring-Aktion.
        #[command(subcommand)]
        action: ApiKeyCommand,
    },
    /// Verwaltet die Google-Docs-OAuth2-Anmeldung im System-Keyring (für private Google Docs).
    GoogleAuth {
        /// Auszuführende Google-OAuth2-Aktion.
        #[command(subcommand)]
        action: GoogleAuthCommand,
    },
}

/// Auswählbarer OAuth2-Scope für `merge-tracks google-auth login --scope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum GoogleAuthScopeArg {
    /// Standard: Google Drive Export-API (exakter Klartext-Export bis 10 MB).
    #[value(name = "drive.readonly", alias = "drive")]
    DriveReadonly,
    /// Datensparsam: Google Docs API v1 (Multi-Tab & Dokumente > 10 MB).
    #[value(name = "documents.readonly", alias = "documents")]
    DocumentsReadonly,
}

impl From<GoogleAuthScopeArg> for GoogleOAuthScope {
    fn from(value: GoogleAuthScopeArg) -> Self {
        match value {
            GoogleAuthScopeArg::DriveReadonly => Self::DriveReadonly,
            GoogleAuthScopeArg::DocumentsReadonly => Self::DocumentsReadonly,
        }
    }
}

/// Aktionen für `merge-tracks google-auth`.
#[derive(Debug, Subcommand)]
pub enum GoogleAuthCommand {
    /// Startet den OAuth2-Loopback-Login (PKCE S256) und speichert Tokens im System-Keyring.
    Login {
        /// Pfad zur `client_secret_*.json` (Typ „Desktop-App“) aus der Google Cloud Console.
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with_all = ["client_id", "client_secret_stdin"]
        )]
        credentials: Option<PathBuf>,
        /// Google-OAuth2-Client-ID (Alternative zu `--credentials`).
        #[arg(long, value_name = "ID", conflicts_with = "credentials")]
        client_id: Option<String>,
        /// Liest das optionale OAuth2-Client-Secret als eine Zeile von `stdin`.
        #[arg(long, conflicts_with = "credentials")]
        client_secret_stdin: bool,
        /// Zu verwendender OAuth2-Scope (`drive.readonly` [Standard] oder `documents.readonly` für Docs API & Docs > 10 MB).
        #[arg(long, value_enum, value_name = "SCOPE")]
        scope: Option<GoogleAuthScopeArg>,
        /// Öffnet den Browser nicht automatisch, sondern gibt die Login-URL nur aus.
        #[arg(long)]
        no_browser: bool,
        /// Wartezeit auf die Browser-Rückmeldung in Sekunden.
        #[arg(long, value_name = "SECS", default_value_t = DEFAULT_OAUTH_CALLBACK_TIMEOUT_SECS)]
        timeout: u64,
    },
    /// Zeigt den Status der gespeicherten Google-Docs-OAuth2-Anmeldung (ohne Geheimnisse).
    Status,
    /// Widerruft das gespeicherte Token bei Google und löscht es aus dem System-Keyring.
    Logout {
        /// Überspringt den Remote-Widerruf bei Google und löscht nur den Keyring-Eintrag.
        #[arg(long)]
        local_only: bool,
    },
}

/// Aktionen für `merge-tracks api-key`.
#[derive(Debug, Subcommand)]
pub enum ApiKeyCommand {
    /// Speichert den Gemini-API-Key sicher im System-Keyring.
    Set {
        /// Liest den API-Key als eine Zeile von `stdin` (z. B. für Skripte oder Pipes).
        #[arg(long)]
        stdin: bool,
    },
    /// Zeigt den Status von `GEMINI_API_KEY` und System-Keyring (ohne Klartext).
    Status,
    /// Löscht den gespeicherten Gemini-API-Key aus dem System-Keyring.
    Delete,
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
    fn parses_review_flag_for_dir_and_from_plan() {
        let dir_cli = Cli::try_parse_from(["merge-tracks", "--dir", "audio", "--review"])
            .expect("valid dir review args");
        assert!(dir_cli.review);
        assert!(!dir_cli.auto);
        assert!(!dir_cli.dry_run);

        let plan_cli =
            Cli::try_parse_from(["merge-tracks", "--from-plan", "plan.json", "--review"])
                .expect("valid from-plan review args");
        assert_eq!(plan_cli.from_plan, Some(PathBuf::from("plan.json")));
        assert!(plan_cli.review);
    }

    #[test]
    fn rejects_conflicting_and_incomplete_flags() {
        let cases: &[&[&str]] = &[
            &["merge-tracks"],
            &["merge-tracks", "--dir", "audio", "--auto", "--dry-run"],
            &["merge-tracks", "--dir", "audio", "--review", "--auto"],
            &["merge-tracks", "--dir", "audio", "--review", "--dry-run"],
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
            &["merge-tracks", "--dir", "audio", "api-key", "status"],
        ];
        for args in cases {
            assert!(
                Cli::try_parse_from(*args).is_err(),
                "expected clap rejection for {args:?}"
            );
        }
    }

    #[test]
    fn parses_api_key_subcommands() {
        let set_tty = Cli::try_parse_from(["merge-tracks", "api-key", "set"]).expect("set");
        assert!(matches!(
            set_tty.command,
            Some(CliCommand::ApiKey {
                action: ApiKeyCommand::Set { stdin: false }
            })
        ));

        let set_stdin =
            Cli::try_parse_from(["merge-tracks", "api-key", "set", "--stdin"]).expect("set stdin");
        assert!(matches!(
            set_stdin.command,
            Some(CliCommand::ApiKey {
                action: ApiKeyCommand::Set { stdin: true }
            })
        ));

        let status = Cli::try_parse_from(["merge-tracks", "api-key", "status", "-v"])
            .expect("status with global verbose");
        assert_eq!(status.verbose, 1);
        assert!(matches!(
            status.command,
            Some(CliCommand::ApiKey {
                action: ApiKeyCommand::Status
            })
        ));

        let delete = Cli::try_parse_from(["merge-tracks", "api-key", "delete"]).expect("delete");
        assert!(matches!(
            delete.command,
            Some(CliCommand::ApiKey {
                action: ApiKeyCommand::Delete
            })
        ));
    }

    #[test]
    fn parses_google_auth_login_variants_and_rejects_conflicts() {
        let login_file = Cli::try_parse_from([
            "merge-tracks",
            "google-auth",
            "login",
            "--credentials",
            "client_secret.json",
            "--no-browser",
            "--timeout",
            "60",
        ])
        .expect("login with credentials");
        assert!(matches!(
            login_file.command,
            Some(CliCommand::GoogleAuth {
                action: GoogleAuthCommand::Login {
                    credentials: Some(_),
                    client_id: None,
                    client_secret_stdin: false,
                    scope: None,
                    no_browser: true,
                    timeout: 60,
                }
            })
        ));

        let login_id = Cli::try_parse_from([
            "merge-tracks",
            "google-auth",
            "login",
            "--client-id",
            "my-client-id",
            "--client-secret-stdin",
        ])
        .expect("login with client id");
        assert!(matches!(
            login_id.command,
            Some(CliCommand::GoogleAuth {
                action: GoogleAuthCommand::Login {
                    client_id: Some(_),
                    client_secret_stdin: true,
                    ..
                }
            })
        ));

        assert!(
            Cli::try_parse_from([
                "merge-tracks",
                "google-auth",
                "login",
                "--credentials",
                "a.json",
                "--client-id",
                "id",
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_google_auth_status_and_logout() {
        let status = Cli::try_parse_from(["merge-tracks", "google-auth", "status"])
            .expect("google-auth status");
        assert!(matches!(
            status.command,
            Some(CliCommand::GoogleAuth {
                action: GoogleAuthCommand::Status
            })
        ));

        let logout = Cli::try_parse_from(["merge-tracks", "google-auth", "logout", "--local-only"])
            .expect("google-auth logout");
        assert!(matches!(
            logout.command,
            Some(CliCommand::GoogleAuth {
                action: GoogleAuthCommand::Logout { local_only: true }
            })
        ));
    }

    #[test]
    fn parses_google_auth_login_scope_and_rejects_invalid() {
        let login_docs_scope = Cli::try_parse_from([
            "merge-tracks",
            "google-auth",
            "login",
            "--scope",
            "documents.readonly",
        ])
        .expect("login with documents.readonly scope");
        assert!(matches!(
            login_docs_scope.command,
            Some(CliCommand::GoogleAuth {
                action: GoogleAuthCommand::Login {
                    scope: Some(GoogleAuthScopeArg::DocumentsReadonly),
                    ..
                }
            })
        ));

        let login_drive_alias =
            Cli::try_parse_from(["merge-tracks", "google-auth", "login", "--scope", "drive"])
                .expect("login with drive alias");
        assert!(matches!(
            login_drive_alias.command,
            Some(CliCommand::GoogleAuth {
                action: GoogleAuthCommand::Login {
                    scope: Some(GoogleAuthScopeArg::DriveReadonly),
                    ..
                }
            })
        ));

        assert!(
            Cli::try_parse_from([
                "merge-tracks",
                "google-auth",
                "login",
                "--scope",
                "invalid-scope",
            ])
            .is_err()
        );
    }
}

//! Persistentes, rotierendes Logfile mit Redigierung von Geheimnissen (Issue #70).
//!
//! CLI und GUI schreiben zusätzlich zu `stderr` (unter GNOME: `systemd-journald`)
//! nach `$XDG_STATE_HOME/merge-tracks/logs/merge-tracks.log` bzw.
//! `~/.local/state/…`. Die Datei erhält unabhängig von `RUST_LOG` und `-v`
//! `INFO`/`WARN`/`ERROR` von merge-tracks sowie `WARN`/`ERROR` der
//! Abhängigkeiten. Deren Debug-Ausgaben (die HTTP-Header oder D-Bus-Nachrichten
//! enthalten können) landen nie in der Datei. Jeder Datensatz wird vor dem
//! Schreiben redigiert.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use tracing::{Subscriber, error, info};
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::layer::Layer;
use tracing_subscriber::registry::LookupSpan;

use crate::config::app_state_dir_with;
use crate::google_oauth::GOOGLE_OAUTH_CLIENT_SECRET_ENV;
use crate::llm::{GEMINI_API_KEY_ENV, REDACTED_MARKER, redact_secret};
use crate::user_config::create_private_dirs;

/// Ziel für Einträge, die nur ins Logfile gehören (auf `stderr` wären sie doppelt).
pub const LOG_FILE_ONLY_TARGET: &str = "merge_tracks::logfile";

const LOG_DIR_NAME: &str = "logs";
const LOG_FILENAME: &str = "merge-tracks.log";
/// Ab dieser Größe wird rotiert (1 MiB).
const LOG_MAX_BYTES: u64 = 1024 * 1024;
/// Aufbewahrte ältere Dateien (`.1` … `.4`); insgesamt also höchstens ca. 5 MiB.
const LOG_MAX_BACKUPS: u32 = 4;
/// Filter der Logdatei; bewusst unabhängig von `RUST_LOG`.
const LOG_FILE_FILTER: &str = "merge_tracks=info,merge_tracks_core=info,merge_tracks_gui=info,warn";
/// Kürzere Umgebungswerte werden nicht ersetzt (sonst träfe `KEY=x` jedes „x“).
const MIN_KNOWN_SECRET_LEN: usize = 8;

/// Auf `marker` folgt ein Geheimnis.
struct RedactionRule {
    marker: &'static str,
    /// Der Marker ist selbst Teil des Geheimnisses und zählt nur am Wortanfang.
    token_prefix: bool,
    /// So viele Zeichen müssen folgen, damit die Regel greift (vermeidet Fehltreffer).
    min_len: usize,
    /// Zeichen, die noch zum Geheimnis gehören.
    is_secret: fn(char) -> bool,
}

impl RedactionRule {
    fn starts_after(&self, before: &str) -> bool {
        !self.token_prefix || !before.ends_with(|c: char| c.is_ascii_alphanumeric())
    }
}

const fn token(marker: &'static str, min_len: usize) -> RedactionRule {
    RedactionRule {
        marker,
        token_prefix: true,
        min_len,
        is_secret: is_token_char,
    }
}

const fn value(marker: &'static str, min_len: usize) -> RedactionRule {
    RedactionRule {
        marker,
        token_prefix: false,
        min_len,
        is_secret: is_token_char,
    }
}

const REDACTION_RULES: &[RedactionRule] = &[
    // Gemini-API-Keys (klassisch und „Auth Keys“ seit 2026).
    token("AIza", 20),
    token("AQ.", 20),
    // OAuth2: Access-Token, Refresh-Token, Client-Secret, Autorisierungscode.
    token("ya29.", 10),
    token("1//", 20),
    token("GOCSPX-", 10),
    token("4/0", 20),
    value("access_token=", 1),
    value("refresh_token=", 1),
    value("client_secret=", 1),
    value("code_verifier=", 1),
    value("id_token=", 1),
    value("?code=", 1),
    value("&code=", 1),
    value("?state=", 1),
    value("&state=", 1),
    value("?key=", 1),
    value("&key=", 1),
    value("Bearer ", 10),
    value("bearer ", 10),
    value("x-goog-api-key: ", 10),
    // Login-URL samt `client_id`, `state` und `code_challenge`.
    RedactionRule {
        marker: "https://accounts.google.com/",
        token_prefix: false,
        min_len: 1,
        is_secret: is_url_char,
    },
];

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "._~+/=%-".contains(c)
}

fn is_url_char(c: char) -> bool {
    !c.is_whitespace() && !"\"'<>".contains(c)
}

fn apply_rule(text: &str, rule: &RedactionRule) -> String {
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (start, _) in text.match_indices(rule.marker) {
        let value_start = start + rule.marker.len();
        let tail = &text[value_start..];
        let len = tail.find(|c| !(rule.is_secret)(c)).unwrap_or(tail.len());
        if start < done || len < rule.min_len || !rule.starts_after(&text[..start]) {
            continue;
        }
        let keep_until = if rule.token_prefix {
            start
        } else {
            value_start
        };
        out.push_str(&text[done..keep_until]);
        out.push_str(REDACTED_MARKER);
        done = value_start + len;
    }
    out.push_str(&text[done..]);
    out
}

fn redact(text: &str, known_secrets: &[String]) -> String {
    let start = known_secrets
        .iter()
        .fold(text.to_owned(), |out, secret| redact_secret(&out, secret));
    REDACTION_RULES
        .iter()
        .fold(start, |out, rule| apply_rule(&out, rule))
}

/// Werte geheimer Umgebungsvariablen; so greift die Redigierung unabhängig vom Format.
fn env_secrets() -> Vec<String> {
    [GEMINI_API_KEY_ENV, GOOGLE_OAUTH_CLIENT_SECRET_ENV]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| value.len() >= MIN_KNOWN_SECRET_LEN)
        .collect()
}

/// Entfernt API-Keys, OAuth2-Geheimnisse und Login-URLs aus Diagnosetexten.
#[must_use]
pub fn redact_log_text(text: &str) -> String {
    redact(text, &env_secrets())
}

/// Größenbasiert rotierende, nur für den Nutzer lesbare Logdatei.
struct RotatingLog {
    path: PathBuf,
    max_bytes: u64,
    max_backups: u32,
    known_secrets: Vec<String>,
    lock: Mutex<()>,
}

impl RotatingLog {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            max_bytes: LOG_MAX_BYTES,
            max_backups: LOG_MAX_BACKUPS,
            known_secrets: env_secrets(),
            lock: Mutex::new(()),
        }
    }

    /// Öffnet die Datei je Datensatz neu, damit parallel laufende Prozesse
    /// (CLI und GUI) auch nach einer Rotation in die aktuelle Datei schreiben.
    fn append(&self, record: &str) -> io::Result<()> {
        let line = redact(record, &self.known_secrets);
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(dir) = self.path.parent() {
            create_private_dirs(dir)?;
        }
        self.rotate_if_full(line.len() as u64)?;
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&self.path)?.write_all(line.as_bytes())
    }

    /// Verschiebt `log` → `log.1` → … → `log.N`, wenn `incoming` Bytes nicht mehr passen.
    fn rotate_if_full(&self, incoming: u64) -> io::Result<()> {
        let size = fs::metadata(&self.path).map_or(0, |meta| meta.len());
        if size == 0 || size + incoming <= self.max_bytes {
            return Ok(());
        }
        for index in (1..self.max_backups).rev() {
            rename_if_exists(&self.backup(index), &self.backup(index + 1))?;
        }
        rename_if_exists(&self.path, &self.backup(1))
    }

    fn backup(&self, index: u32) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }
}

fn rename_if_exists(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Sammelt einen formatierten `tracing`-Datensatz und schreibt ihn beim Freigeben.
struct LogRecord {
    log: Arc<RotatingLog>,
    buffer: Vec<u8>,
}

impl Write for LogRecord {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LogRecord {
    fn drop(&mut self) {
        if !self.buffer.is_empty() {
            // Ein fehlschlagendes Logfile darf die Anwendung nie beeinträchtigen.
            let _ = self.log.append(&String::from_utf8_lossy(&self.buffer));
        }
    }
}

/// `$XDG_STATE_HOME/merge-tracks/logs/merge-tracks.log` bzw. unter `~/.local/state`.
#[must_use]
pub fn default_log_path() -> Option<PathBuf> {
    log_path_with(|key| std::env::var_os(key).map(PathBuf::from))
}

fn log_path_with(get_env: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    let state_dir = app_state_dir_with(get_env)?;
    Some(state_dir.join(LOG_DIR_NAME).join(LOG_FILENAME))
}

/// Layer für das Logfile; `None`, wenn weder `XDG_STATE_HOME` noch `HOME` nutzbar sind.
#[must_use]
pub fn log_file_layer<S>() -> Option<impl Layer<S>>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    default_log_path()
        .map(|path| layer_with(RotatingLog::new(path), EnvFilter::new(LOG_FILE_FILTER)))
}

fn layer_with<S>(log: RotatingLog, filter: EnvFilter) -> impl Layer<S>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    let log = Arc::new(log);
    tracing_subscriber::fmt::layer()
        .with_writer(move || LogRecord {
            log: Arc::clone(&log),
            buffer: Vec::new(),
        })
        .with_ansi(false)
        .with_filter(filter)
}

/// Blendet reine Logfile-Einträge ([`LOG_FILE_ONLY_TARGET`]) auf der Konsole aus.
#[must_use]
pub fn console_log_filter(filter: EnvFilter) -> EnvFilter {
    match format!("{LOG_FILE_ONLY_TARGET}=off").parse() {
        Ok(directive) => filter.add_directive(directive),
        Err(_) => filter,
    }
}

/// Nach der Logging-Initialisierung aufrufen: vermerkt den Programmstart und
/// schreibt spätere Panics zusätzlich zur Standardausgabe ins Logfile.
pub fn start_log_session(program: &str) {
    info!(
        target: LOG_FILE_ONLY_TARGET,
        program,
        version = crate::VERSION,
        pid = std::process::id(),
        "Programmstart"
    );
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        error!(target: LOG_FILE_ONLY_TARGET, "Panic: {panic}");
        default_hook(panic);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use tracing::{debug, warn};
    use tracing_subscriber::layer::SubscriberExt as _;

    /// Führt `emit` mit einem nur für diesen Thread gültigen Logfile-Layer aus.
    fn capture(filter: EnvFilter, emit: impl FnOnce()) -> String {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join(LOG_FILENAME);
        let layer = layer_with(RotatingLog::new(path.clone()), filter);
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), emit);
        fs::read_to_string(&path).unwrap_or_default()
    }

    #[test]
    fn log_path_lives_below_the_xdg_state_dir() {
        let resolve = |xdg: &'static str, home: &'static str| {
            log_path_with(move |key| match key {
                "XDG_STATE_HOME" => Some(PathBuf::from(xdg)),
                "HOME" => Some(PathBuf::from(home)),
                _ => None,
            })
        };
        let fallback = PathBuf::from("/home/u/.local/state/merge-tracks/logs/merge-tracks.log");

        assert_eq!(
            resolve("/state", "/home/u"),
            Some(PathBuf::from("/state/merge-tracks/logs/merge-tracks.log"))
        );
        assert_eq!(resolve("", "/home/u"), Some(fallback.clone()));
        assert_eq!(resolve("relativ", "/home/u"), Some(fallback));
        assert_eq!(resolve("", ""), None);
    }

    #[test]
    fn rotation_limits_file_size_and_count() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs").join(LOG_FILENAME);
        let log = RotatingLog {
            max_bytes: 30,
            max_backups: 2,
            ..RotatingLog::new(path.clone())
        };
        let read = |file: &Path| fs::read_to_string(file).expect("read");

        log.append("eins 1234567\n").expect("append");
        log.append("zwei 1234567\n").expect("append");
        assert_eq!(read(&path), "eins 1234567\nzwei 1234567\n");

        for line in ["drei", "vier", "fünf", "sechs", "sieben"] {
            log.append(&format!("{line} 1234567\n")).expect("append");
        }
        assert_eq!(read(&path), "sieben 1234567\n");
        assert_eq!(read(&log.backup(1)), "fünf 1234567\nsechs 1234567\n");
        assert_eq!(read(&log.backup(2)), "drei 1234567\nvier 1234567\n");
        assert!(!log.backup(3).exists(), "älteste Datei wird verworfen");
    }

    #[cfg(unix)]
    #[test]
    fn log_file_and_directory_are_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs").join(LOG_FILENAME);
        RotatingLog::new(path.clone())
            .append("x\n")
            .expect("append");

        let mode = |p: &Path| fs::metadata(p).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().expect("parent")), 0o700);
    }

    #[test]
    fn redacts_api_keys_oauth_secrets_and_login_urls() {
        // Zur Laufzeit zusammengesetzt, damit Secret-Scanner nicht anschlagen.
        let body = "x".repeat(30);
        for secret in [
            format!("AIza{body}"),
            format!("AQ.Ab{body}"),
            format!("ya29.a0{body}"),
            format!("1//0g{body}"),
            format!("GOCSPX-{body}"),
            format!("4/0A{body}"),
        ] {
            assert_eq!(
                redact(&format!("Fehler mit '{secret}' beim Aufruf"), &[]),
                "Fehler mit '[REDACTED]' beim Aufruf",
                "{secret}"
            );
        }
        assert_eq!(
            redact("/cb?code=abc&state=xyz HTTP/1.1; client_secret=s3cr3t", &[]),
            "/cb?code=[REDACTED]&state=[REDACTED] HTTP/1.1; client_secret=[REDACTED]"
        );
        assert_eq!(
            redact(
                "Öffne 'https://accounts.google.com/o/oauth2/v2/auth?client_id=1&state=s' jetzt",
                &[]
            ),
            "Öffne 'https://accounts.google.com/[REDACTED]' jetzt"
        );
        assert_eq!(
            redact(&format!("authorization: Bearer {body}"), &[]),
            "authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact(
                "Schlüssel geheim-123456 abgelehnt",
                &["geheim-123456".into()]
            ),
            "Schlüssel [REDACTED] abgelehnt"
        );
    }

    #[test]
    fn keeps_harmless_diagnostics_readable() {
        let text = "Kapitel 4/0, FAQ.Antworten_zu_sehr_vielen_Fragen, track1//x, \
                    ?page=2, Bearer abc, /home/u/Hörbuch";
        assert_eq!(redact(text, &[]), text);
    }

    #[test]
    fn file_gets_own_info_but_only_foreign_warnings() {
        let key = format!("AIza{}", "k".repeat(35));
        let text = capture(EnvFilter::new(LOG_FILE_FILTER), || {
            info!(target: "merge_tracks_gui::worker", "eigene Info");
            debug!(target: "merge_tracks_core::pipeline", "eigenes Debug");
            info!(target: "reqwest::connect", "fremde Info");
            warn!(target: "reqwest::connect", url = %format!("/v1?key={key}"), "fremde Warnung");
        });

        assert!(
            text.contains("INFO merge_tracks_gui::worker: eigene Info"),
            "{text}"
        );
        assert!(
            text.contains("fremde Warnung url=/v1?key=[REDACTED]"),
            "{text}"
        );
        assert!(!text.contains("eigenes Debug"), "{text}");
        assert!(!text.contains("fremde Info"), "{text}");
        assert!(!text.contains(&key) && !text.contains('\u{1b}'), "{text}");
    }

    #[test]
    fn console_filter_hides_file_only_entries() {
        let text = capture(console_log_filter(EnvFilter::new("trace")), || {
            info!(target: LOG_FILE_ONLY_TARGET, "nur Logfile");
            info!(target: "merge_tracks::main", "auch Konsole");
        });

        assert!(text.contains("auch Konsole"), "{text}");
        assert!(!text.contains("nur Logfile"), "{text}");
    }

    #[test]
    fn session_start_and_panics_reach_the_log() {
        let text = capture(EnvFilter::new(LOG_FILE_FILTER), || {
            start_log_session("merge-tracks-test");
            let _ = std::panic::catch_unwind(|| panic!("Testabsturz"));
        });

        assert!(
            text.contains("Programmstart program=\"merge-tracks-test\""),
            "{text}"
        );
        assert!(
            text.contains("Panic:") && text.contains("Testabsturz"),
            "{text}"
        );
    }
}

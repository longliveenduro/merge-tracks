//! CLI-Unterbefehl `merge-tracks api-key` zum Verwalten des Gemini-API-Keys im System-Keyring.

use std::fmt;
use std::io::{BufRead, Write};

use anyhow::{Context, Result, bail};
use merge_tracks_core::{
    ApiKey, ApiKeySource, ApiKeyStore, GEMINI_API_KEY_ENV, KeyringAvailability,
    probe_keyring_availability,
};

use crate::args::ApiKeyCommand;

/// Austauschbare Schnittstelle für verdeckte Passworteingaben auf dem Terminal.
pub trait SecretPrompt: fmt::Debug {
    /// Liest ein Geheimnis ohne Echo auf dem Terminal ein.
    fn prompt_secret(&mut self, prompt: &str) -> Result<String>;
}

/// Produktive Implementierung über `rpassword::prompt_password`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TerminalSecretPrompt;

impl SecretPrompt for TerminalSecretPrompt {
    fn prompt_secret(&mut self, prompt: &str) -> Result<String> {
        rpassword::prompt_password(prompt).context("Verdeckte API-Key-Eingabe fehlgeschlagen")
    }
}

/// Gebündelte Ein-/Ausgabekanäle für `merge-tracks api-key`.
pub struct ApiKeyCommandIo<'a, R, W> {
    /// Eingabestream (für `--stdin`).
    pub reader: &'a mut R,
    /// Standardausgabe für Status- und Erfolgsmeldungen (niemals Klartext-Secrets).
    pub stdout: &'a mut W,
    /// Gibt an, ob `stdin` mit einem interaktiven Terminal verbunden ist.
    pub stdin_is_tty: bool,
    /// Austauschbare Passwortabfrage für interaktive Terminals.
    pub secret_prompt: &'a mut dyn SecretPrompt,
}

impl<R, W> fmt::Debug for ApiKeyCommandIo<'_, R, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiKeyCommandIo")
            .field("stdin_is_tty", &self.stdin_is_tty)
            .field("secret_prompt", &self.secret_prompt)
            .finish_non_exhaustive()
    }
}

/// Führt eine Aktion von `merge-tracks api-key` aus (`set`, `status`, `delete`).
pub async fn run_api_key_command<R, W>(
    action: &ApiKeyCommand,
    store: &dyn ApiKeyStore,
    env_key: Option<&str>,
    io: &mut ApiKeyCommandIo<'_, R, W>,
) -> Result<()>
where
    R: BufRead,
    W: Write,
{
    match action {
        ApiKeyCommand::Set { stdin } => handle_set(*stdin, store, env_key, io).await,
        ApiKeyCommand::Status => handle_status(store, env_key, io.stdout).await,
        ApiKeyCommand::Delete => handle_delete(store, io.stdout).await,
    }
}

async fn handle_set<R, W>(
    read_from_stdin: bool,
    store: &dyn ApiKeyStore,
    env_key: Option<&str>,
    io: &mut ApiKeyCommandIo<'_, R, W>,
) -> Result<()>
where
    R: BufRead,
    W: Write,
{
    let raw = read_secret_input(read_from_stdin, io)?;
    let api_key = ApiKey::new(raw).context("Ungültiger Gemini-API-Key")?;
    store.save_gemini_api_key(&api_key).await?;
    write_set_confirmation(env_key, io.stdout)
}

fn write_set_confirmation<W: Write>(env_key: Option<&str>, stdout: &mut W) -> Result<()> {
    writeln!(
        stdout,
        "Gemini-API-Key wurde sicher im System-Keyring gespeichert."
    )?;
    if has_non_empty(env_key) {
        writeln!(
            stdout,
            "Hinweis: Die Umgebungsvariable {GEMINI_API_KEY_ENV} ist gesetzt und hat aktuell Vorrang vor dem Keyring."
        )?;
    }
    Ok(())
}

fn read_secret_input<R, W>(
    read_from_stdin: bool,
    io: &mut ApiKeyCommandIo<'_, R, W>,
) -> Result<String>
where
    R: BufRead,
    W: Write,
{
    if read_from_stdin {
        let mut line = String::new();
        io.reader
            .read_line(&mut line)
            .context("API-Key konnte nicht von stdin gelesen werden")?;
        return Ok(line);
    }
    if io.stdin_is_tty {
        return io
            .secret_prompt
            .prompt_secret("Gemini-API-Key eingeben (verdeckt): ");
    }
    bail!(
        "Keine interaktive Eingabe möglich (stdin ist kein TTY). \
         Nutze `merge-tracks api-key set --stdin` oder starte den Befehl in einem Terminal."
    );
}

async fn handle_status<W: Write>(
    store: &dyn ApiKeyStore,
    env_key: Option<&str>,
    stdout: &mut W,
) -> Result<()> {
    let env_set = has_non_empty(env_key);
    let availability = probe_keyring_availability(store).await;
    let env_label = if env_set { "gesetzt" } else { "nicht gesetzt" };
    writeln!(stdout, "{GEMINI_API_KEY_ENV}: {env_label}")?;
    writeln!(
        stdout,
        "System-Keyring: {}",
        format_keyring_availability(&availability)
    )?;
    writeln!(
        stdout,
        "Effektive Quelle: {}",
        format_effective_source(env_set, &availability)
    )?;
    Ok(())
}

async fn handle_delete<W: Write>(store: &dyn ApiKeyStore, stdout: &mut W) -> Result<()> {
    let removed = store.delete_gemini_api_key().await?;
    if removed {
        writeln!(
            stdout,
            "Gemini-API-Key wurde aus dem System-Keyring entfernt."
        )?;
    } else {
        writeln!(
            stdout,
            "Im System-Keyring war kein Gemini-API-Key gespeichert."
        )?;
    }
    Ok(())
}

fn format_keyring_availability(availability: &KeyringAvailability) -> String {
    match availability {
        KeyringAvailability::Stored => "gespeichert".to_owned(),
        KeyringAvailability::Empty => "kein Eintrag".to_owned(),
        KeyringAvailability::Locked => "gesperrt".to_owned(),
        KeyringAvailability::Unavailable(reason) => format!("nicht verfügbar ({reason})"),
    }
}

fn format_effective_source(env_set: bool, availability: &KeyringAvailability) -> String {
    if env_set {
        return ApiKeySource::Environment.label().to_owned();
    }
    match availability {
        KeyringAvailability::Stored => ApiKeySource::Keyring.label().to_owned(),
        KeyringAvailability::Locked => {
            "System-Keyring (gesperrt – wird bei Bedarf entsperrt)".to_owned()
        }
        KeyringAvailability::Empty | KeyringAvailability::Unavailable(_) => {
            format!("keine ({GEMINI_API_KEY_ENV} setzen oder `merge-tracks api-key set` ausführen)")
        }
    }
}

fn has_non_empty(value: Option<&str>) -> bool {
    value.is_some_and(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use merge_tracks_core::{InMemoryApiKeyStore, SimulatedKeyringFailure};

    use super::*;

    #[derive(Debug)]
    struct MockSecretPrompt {
        response: String,
    }

    impl SecretPrompt for MockSecretPrompt {
        fn prompt_secret(&mut self, _prompt: &str) -> Result<String> {
            Ok(self.response.clone())
        }
    }

    #[tokio::test]
    async fn set_via_tty_prompt_and_stdin_store_key_without_leaking_secret() {
        let store = InMemoryApiKeyStore::empty();
        let secret = "gm-cli-secret-do-not-print";
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut prompt = MockSecretPrompt {
            response: format!("  {secret}\n"),
        };
        let mut io = ApiKeyCommandIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stdin_is_tty: true,
            secret_prompt: &mut prompt,
        };
        run_api_key_command(&ApiKeyCommand::Set { stdin: false }, &store, None, &mut io)
            .await
            .expect("tty set succeeds");
        let out_text = String::from_utf8(stdout).expect("utf-8");
        assert!(out_text.contains("gespeichert"));
        assert!(!out_text.contains(secret));
        assert!(store.has_key_cached());

        let store2 = InMemoryApiKeyStore::empty();
        let secret2 = "gm-stdin-secret-999";
        let mut reader2 = Cursor::new(format!("{secret2}\n"));
        let mut stdout2 = Vec::new();
        let mut prompt2 = MockSecretPrompt {
            response: String::new(),
        };
        let mut io2 = ApiKeyCommandIo {
            reader: &mut reader2,
            stdout: &mut stdout2,
            stdin_is_tty: false,
            secret_prompt: &mut prompt2,
        };
        run_api_key_command(
            &ApiKeyCommand::Set { stdin: true },
            &store2,
            Some("env-override"),
            &mut io2,
        )
        .await
        .expect("stdin set succeeds");
        let out2 = String::from_utf8(stdout2).expect("utf-8");
        assert!(out2.contains(GEMINI_API_KEY_ENV));
        assert!(!out2.contains(secret2));
        assert!(!out2.contains("env-override"));
        assert!(store2.has_key_cached());
    }

    #[tokio::test]
    async fn set_without_tty_and_without_stdin_flag_fails_with_clear_hint() {
        let store = InMemoryApiKeyStore::empty();
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut prompt = MockSecretPrompt {
            response: "unused".to_owned(),
        };
        let mut io = ApiKeyCommandIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stdin_is_tty: false,
            secret_prompt: &mut prompt,
        };
        let err = run_api_key_command(&ApiKeyCommand::Set { stdin: false }, &store, None, &mut io)
            .await
            .expect_err("non-tty without --stdin must fail");
        assert!(err.to_string().contains("--stdin"));
        assert!(!store.has_key_cached());
    }

    async fn run_cmd_capture(
        action: &ApiKeyCommand,
        store: &dyn ApiKeyStore,
        env_key: Option<&str>,
    ) -> String {
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut prompt = MockSecretPrompt {
            response: String::new(),
        };
        let mut io = ApiKeyCommandIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stdin_is_tty: false,
            secret_prompt: &mut prompt,
        };
        run_api_key_command(action, store, env_key, &mut io)
            .await
            .expect("api-key command succeeds");
        String::from_utf8(stdout).expect("utf-8")
    }

    #[tokio::test]
    async fn status_and_delete_report_accurate_states_without_secrets() {
        let secret = "gm-status-secret";
        let store = InMemoryApiKeyStore::with_key(ApiKey::new(secret).expect("key"));

        let out = run_cmd_capture(&ApiKeyCommand::Status, &store, None).await;
        assert!(out.contains("nicht gesetzt"));
        assert!(out.contains("gespeichert"));
        assert!(out.contains("System-Keyring"));
        assert!(!out.contains(secret));

        let out_env = run_cmd_capture(&ApiKeyCommand::Status, &store, Some("env-secret")).await;
        assert!(out_env.contains(GEMINI_API_KEY_ENV));
        assert!(out_env.contains("gesetzt"));
        assert!(!out_env.contains("env-secret"));

        let out_del = run_cmd_capture(&ApiKeyCommand::Delete, &store, None).await;
        assert!(out_del.contains("entfernt"));

        let out_del2 = run_cmd_capture(&ApiKeyCommand::Delete, &store, None).await;
        assert!(out_del2.contains("kein Gemini-API-Key"));

        let locked_store =
            InMemoryApiKeyStore::failing(SimulatedKeyringFailure::Locked("gesperrt".to_owned()));
        let out_locked = run_cmd_capture(&ApiKeyCommand::Status, &locked_store, None).await;
        assert!(out_locked.contains("gesperrt"));
    }
}

//! CLI-Unterbefehl `merge-tracks google-auth` zur OAuth2-Verwaltung für private Google Docs.

use std::fmt;
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use merge_tracks_core::{
    DEFAULT_OAUTH_HTTP_TIMEOUT_SECS, GOOGLE_OAUTH_CLIENT_ID_ENV, GOOGLE_OAUTH_CLIENT_SECRET_ENV,
    GoogleOAuthClientCredentials, GoogleOAuthEndpoints, GoogleOAuthLoginOptions, GoogleOAuthScope,
    GoogleOAuthStore, GoogleOAuthTokenSummary, KeyringAvailability,
    complete_loopback_login_with_options, current_unix_secs, probe_google_oauth_availability,
    revoke_google_oauth_token,
};

use crate::args::GoogleAuthCommand;
use crate::keyring_cmd::SecretPrompt;

/// Austauschbare Schnittstelle zum Öffnen der Google-Autorisierungs-URL im Browser.
pub trait BrowserOpener: fmt::Debug {
    /// Öffnet `url` im Standardbrowser des Benutzers.
    fn open_url(&mut self, url: &str) -> Result<()>;
}

/// Produktive Implementierung über `xdg-open` (ohne Shell-Interpolation).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemBrowserOpener;

impl BrowserOpener for SystemBrowserOpener {
    fn open_url(&mut self, url: &str) -> Result<()> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            bail!("Refusing to open non-HTTP(S) URL");
        }
        Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Standardbrowser konnte nicht über `xdg-open` gestartet werden")?;
        Ok(())
    }
}

/// Gebündelte Ein-/Ausgabekanäle für `merge-tracks google-auth`.
pub struct GoogleAuthCommandIo<'a, R, W> {
    /// Eingabestream (für `--client-secret-stdin`).
    pub reader: &'a mut R,
    /// Standardausgabe für Status-, Login-URL- und Erfolgsmeldungen (niemals Klartext-Secrets).
    pub stdout: &'a mut W,
    /// Gibt an, ob `stdin` mit einem interaktiven Terminal verbunden ist.
    pub stdin_is_tty: bool,
    /// Austauschbare verdeckte Passworteingabe für optionales Client-Secret.
    pub secret_prompt: &'a mut dyn SecretPrompt,
    /// Austauschbarer Browser-Starter.
    pub browser_opener: &'a mut dyn BrowserOpener,
    /// Google-OAuth2-Endpunkte (produktiv: Google-Standardendpunkte).
    pub endpoints: GoogleOAuthEndpoints,
}

impl<R, W> fmt::Debug for GoogleAuthCommandIo<'_, R, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleAuthCommandIo")
            .field("stdin_is_tty", &self.stdin_is_tty)
            .field("secret_prompt", &self.secret_prompt)
            .field("browser_opener", &self.browser_opener)
            .field("endpoints", &self.endpoints)
            .finish_non_exhaustive()
    }
}

/// Parameter aus den Flags von `merge-tracks google-auth login`.
struct LoginArgs<'a> {
    credentials: Option<&'a Path>,
    client_id: Option<&'a str>,
    client_secret_stdin: bool,
    scope: Option<GoogleOAuthScope>,
    no_browser: bool,
    timeout_secs: u64,
}

/// Führt eine Aktion von `merge-tracks google-auth` aus (`login`, `status`, `logout`).
pub async fn run_google_auth_command<R, W>(
    action: &GoogleAuthCommand,
    store: &dyn GoogleOAuthStore,
    env_creds: Option<&GoogleOAuthClientCredentials>,
    io: &mut GoogleAuthCommandIo<'_, R, W>,
) -> Result<()>
where
    R: BufRead,
    W: Write,
{
    match action {
        GoogleAuthCommand::Login {
            credentials,
            client_id,
            client_secret_stdin,
            scope,
            no_browser,
            timeout,
        } => {
            let args = LoginArgs {
                credentials: credentials.as_deref(),
                client_id: client_id.as_deref(),
                client_secret_stdin: *client_secret_stdin,
                scope: scope.map(Into::into),
                no_browser: *no_browser,
                timeout_secs: *timeout,
            };
            handle_login(&args, store, env_creds, io).await
        }
        GoogleAuthCommand::Status => handle_status(store, env_creds, io.stdout).await,
        GoogleAuthCommand::Logout { local_only } => {
            handle_logout(*local_only, store, &io.endpoints, io.stdout).await
        }
    }
}

async fn handle_login<R, W>(
    args: &LoginArgs<'_>,
    store: &dyn GoogleOAuthStore,
    env_creds: Option<&GoogleOAuthClientCredentials>,
    io: &mut GoogleAuthCommandIo<'_, R, W>,
) -> Result<()>
where
    R: BufRead,
    W: Write,
{
    let availability = ensure_keyring_available_for_login(store).await?;
    let (creds, scope) = resolve_login_target(args, availability, store, env_creds, io).await?;
    let options = GoogleOAuthLoginOptions {
        scope,
        endpoints: io.endpoints.clone(),
        callback_timeout: Duration::from_secs(args.timeout_secs.max(1)),
        http_timeout: Duration::from_secs(DEFAULT_OAUTH_HTTP_TIMEOUT_SECS),
    };
    let mut url_notice: Option<String> = None;

    let summary = complete_loopback_login_with_options(&creds, store, &options, |auth_url| {
        present_auth_url(
            auth_url,
            args.no_browser,
            io.browser_opener,
            io.stdout,
            &mut url_notice,
        );
    })
    .await?;

    if let Some(note) = url_notice {
        writeln!(io.stdout, "{note}")?;
    }
    write_login_success(&summary, io.stdout)
}

async fn ensure_keyring_available_for_login(
    store: &dyn GoogleOAuthStore,
) -> Result<KeyringAvailability> {
    let availability = probe_google_oauth_availability(store).await;
    if let KeyringAvailability::Unavailable(reason) = &availability {
        bail!(
            "System-Keyring ist nicht verfügbar ({reason}). \
             OAuth2-Tokens werden ausschließlich im System-Keyring gespeichert. \
             Bitte das Google Doc per Link freigeben oder eine lokale .txt-/.md-Datei verwenden."
        );
    }
    Ok(availability)
}

async fn resolve_login_target<R, W>(
    args: &LoginArgs<'_>,
    availability: KeyringAvailability,
    store: &dyn GoogleOAuthStore,
    env_creds: Option<&GoogleOAuthClientCredentials>,
    io: &mut GoogleAuthCommandIo<'_, R, W>,
) -> Result<(GoogleOAuthClientCredentials, GoogleOAuthScope)>
where
    R: BufRead,
    W: Write,
{
    if let Some(explicit) = resolve_explicit_credentials(args, env_creds, io)? {
        let scope = resolve_scope_preserving_stored(args.scope, &availability, store).await;
        return Ok((explicit, scope));
    }
    if let Some(from_env) = env_creds {
        let scope = resolve_scope_preserving_stored(args.scope, &availability, store).await;
        return Ok((from_env.clone(), scope));
    }
    resolve_stored_credentials_and_scope(args.scope, store).await
}

async fn resolve_scope_preserving_stored(
    explicit_scope: Option<GoogleOAuthScope>,
    availability: &KeyringAvailability,
    store: &dyn GoogleOAuthStore,
) -> GoogleOAuthScope {
    if let Some(scope) = explicit_scope {
        return scope;
    }
    if matches!(availability, KeyringAvailability::Stored)
        && let Ok(Some(existing)) = store.load_google_oauth().await
        && let Some(scope) = existing.resolved_scope()
    {
        return scope;
    }
    GoogleOAuthScope::DriveReadonly
}

async fn resolve_stored_credentials_and_scope(
    explicit_scope: Option<GoogleOAuthScope>,
    store: &dyn GoogleOAuthStore,
) -> Result<(GoogleOAuthClientCredentials, GoogleOAuthScope)> {
    let Some(existing) = store.load_google_oauth().await? else {
        bail!(
            "Keine Google-OAuth2-Client-Credentials gefunden. \
             Bitte `--credentials <client_secret_*.json>`, `--client-id <ID>` oder {GOOGLE_OAUTH_CLIENT_ID_ENV} angeben (siehe docs/GOOGLE_OAUTH2.md)."
        );
    };
    let scope = explicit_scope
        .or_else(|| existing.resolved_scope())
        .unwrap_or_default();
    Ok((existing.client_credentials()?, scope))
}

fn resolve_explicit_credentials<R, W>(
    args: &LoginArgs<'_>,
    env_creds: Option<&GoogleOAuthClientCredentials>,
    io: &mut GoogleAuthCommandIo<'_, R, W>,
) -> Result<Option<GoogleOAuthClientCredentials>>
where
    R: BufRead,
    W: Write,
{
    if let Some(path) = args.credentials {
        return Ok(Some(GoogleOAuthClientCredentials::from_credentials_file(
            path,
        )?));
    }
    let Some(client_id) = args.client_id else {
        return Ok(None);
    };
    let secret = read_optional_client_secret(args.client_secret_stdin, env_creds, io)?;
    Ok(Some(GoogleOAuthClientCredentials::new(client_id, secret)?))
}

fn read_optional_client_secret<R, W>(
    from_stdin: bool,
    env_creds: Option<&GoogleOAuthClientCredentials>,
    io: &mut GoogleAuthCommandIo<'_, R, W>,
) -> Result<Option<String>>
where
    R: BufRead,
    W: Write,
{
    if from_stdin {
        return read_stdin_secret_line(io.reader);
    }
    if let Some(env_secret) = read_env_client_secret() {
        return Ok(Some(env_secret));
    }
    if env_creds.is_some_and(GoogleOAuthClientCredentials::has_client_secret) || !io.stdin_is_tty {
        return Ok(None);
    }
    let entered = io
        .secret_prompt
        .prompt_secret("Google Client-Secret (Enter für PKCE ohne Secret): ")?;
    Ok(Some(entered))
}

fn read_stdin_secret_line<R: BufRead>(reader: &mut R) -> Result<Option<String>> {
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .context("Client-Secret konnte nicht von stdin gelesen werden")?;
    Ok(Some(line))
}

fn read_env_client_secret() -> Option<String> {
    std::env::var(GOOGLE_OAUTH_CLIENT_SECRET_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn present_auth_url<W: Write>(
    auth_url: &str,
    no_browser: bool,
    browser_opener: &mut dyn BrowserOpener,
    stdout: &mut W,
    notice: &mut Option<String>,
) {
    let _ = writeln!(stdout, "Bitte die Google-Anmeldung im Browser abschließen:");
    let _ = writeln!(stdout, "  {auth_url}");
    let _ = stdout.flush();
    if no_browser {
        return;
    }
    if let Err(err) = browser_opener.open_url(auth_url) {
        *notice = Some(format!(
            "Hinweis: Browser konnte nicht automatisch geöffnet werden ({err}). URL oben manuell öffnen."
        ));
    }
}

fn write_login_success<W: Write>(summary: &GoogleOAuthTokenSummary, stdout: &mut W) -> Result<()> {
    let refresh_label = if summary.has_refresh_token {
        "vorhanden"
    } else {
        "nicht erhalten"
    };
    writeln!(
        stdout,
        "Google-OAuth2-Anmeldung wurde sicher im System-Keyring gespeichert."
    )?;
    writeln!(stdout, "Client-ID: {}", summary.masked_client_id)?;
    writeln!(stdout, "Scope: {}", summary.scope)?;
    writeln!(stdout, "Refresh-Token: {refresh_label}")?;
    Ok(())
}

async fn handle_status<W: Write>(
    store: &dyn GoogleOAuthStore,
    env_creds: Option<&GoogleOAuthClientCredentials>,
    stdout: &mut W,
) -> Result<()> {
    let availability = probe_google_oauth_availability(store).await;
    write_status_header(env_creds, &availability, stdout)?;
    write_stored_status_if_available(store, &availability, stdout).await
}

fn write_status_header<W: Write>(
    env_creds: Option<&GoogleOAuthClientCredentials>,
    availability: &KeyringAvailability,
    stdout: &mut W,
) -> Result<()> {
    let env_label = env_creds.map_or_else(
        || "nicht gesetzt".to_owned(),
        |creds| format!("gesetzt ({})", creds.masked_client_id()),
    );
    writeln!(stdout, "{GOOGLE_OAUTH_CLIENT_ID_ENV}: {env_label}")?;
    writeln!(
        stdout,
        "Google-OAuth2 (System-Keyring): {}",
        format_availability(availability)
    )?;
    writeln!(
        stdout,
        "Unterstützte Scopes: drive.readonly (Standard, bis 10 MB), documents.readonly (Docs API, > 10 MB)"
    )?;
    Ok(())
}

async fn write_stored_status_if_available<W: Write>(
    store: &dyn GoogleOAuthStore,
    availability: &KeyringAvailability,
    stdout: &mut W,
) -> Result<()> {
    if !matches!(availability, KeyringAvailability::Stored) {
        return Ok(());
    }
    let Some(stored) = store.load_google_oauth().await? else {
        return Ok(());
    };
    write_token_summary(&stored.status_summary(current_unix_secs()), stdout)
}

fn write_token_summary<W: Write>(summary: &GoogleOAuthTokenSummary, stdout: &mut W) -> Result<()> {
    let access_label = if summary.access_token_valid {
        "gültig"
    } else {
        "abgelaufen (wird automatisch erneuert)"
    };
    let refresh_label = if summary.has_refresh_token {
        "vorhanden"
    } else {
        "fehlt"
    };
    write!(
        stdout,
        "Gespeicherte Client-ID: {}\n\
         Gewährter Scope: {}\n\
         API-Modus: {}\n\
         Access-Token: {access_label}\n\
         Refresh-Token: {refresh_label}\n",
        summary.masked_client_id,
        summary.scope,
        api_mode_label(&summary.scope),
    )?;
    Ok(())
}

fn api_mode_label(scope: &str) -> &'static str {
    match GoogleOAuthScope::detect_from_granted_scopes(scope) {
        Some(GoogleOAuthScope::DocumentsReadonly) => {
            "Google Docs API v1 (documents.readonly, > 10 MB)"
        }
        Some(GoogleOAuthScope::DriveReadonly) => {
            "Google Drive Export-API (drive.readonly, bis 10 MB)"
        }
        None => "unbekannt (bitte erneut anmelden)",
    }
}

async fn handle_logout<W: Write>(
    local_only: bool,
    store: &dyn GoogleOAuthStore,
    endpoints: &GoogleOAuthEndpoints,
    stdout: &mut W,
) -> Result<()> {
    let stored = store.load_google_oauth().await?;
    if !local_only {
        maybe_revoke_remote_token(stored.as_ref(), endpoints, stdout).await?;
    }
    let removed = store.delete_google_oauth().await?;
    let message = if removed {
        "Google-OAuth2-Anmeldung wurde aus dem System-Keyring entfernt."
    } else {
        "Im System-Keyring war keine Google-OAuth2-Anmeldung gespeichert."
    };
    writeln!(stdout, "{message}")?;
    Ok(())
}

async fn maybe_revoke_remote_token<W: Write>(
    stored: Option<&merge_tracks_core::StoredGoogleOAuth>,
    endpoints: &GoogleOAuthEndpoints,
    stdout: &mut W,
) -> Result<()> {
    let Some(entry) = stored else {
        return Ok(());
    };
    let timeout = Duration::from_secs(DEFAULT_OAUTH_HTTP_TIMEOUT_SECS);
    match revoke_google_oauth_token(entry, endpoints, timeout).await {
        Ok(()) => writeln!(stdout, "Google-OAuth2-Token wurde bei Google widerrufen.")?,
        Err(err) => writeln!(
            stdout,
            "Hinweis: Remote-Widerruf bei Google fehlgeschlagen ({err}); lösche lokalen Keyring-Eintrag trotzdem."
        )?,
    }
    Ok(())
}

fn format_availability(availability: &KeyringAvailability) -> String {
    match availability {
        KeyringAvailability::Stored => "angemeldet (gespeichert)".to_owned(),
        KeyringAvailability::Empty => "nicht angemeldet".to_owned(),
        KeyringAvailability::Locked => "gesperrt (wird bei Bedarf entsperrt)".to_owned(),
        KeyringAvailability::Unavailable(reason) => format!("nicht verfügbar ({reason})"),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    use crate::args::GoogleAuthScopeArg;
    use merge_tracks_core::{
        GOOGLE_DOCS_READONLY_SCOPE, GOOGLE_DRIVE_READONLY_SCOPE,
        GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION, InMemoryGoogleOAuthStore, SimulatedKeyringFailure,
        StoredGoogleOAuth,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[derive(Debug)]
    struct MockSecretPrompt {
        value: String,
    }

    impl SecretPrompt for MockSecretPrompt {
        fn prompt_secret(&mut self, _prompt: &str) -> Result<String> {
            Ok(self.value.clone())
        }
    }

    #[derive(Debug, Default)]
    struct CallbackBrowserOpener {
        opened: Arc<Mutex<Vec<String>>>,
        trigger_callback: bool,
    }

    impl BrowserOpener for CallbackBrowserOpener {
        fn open_url(&mut self, url: &str) -> Result<()> {
            self.opened.lock().expect("lock").push(url.to_owned());
            if self.trigger_callback {
                let parsed = reqwest::Url::parse(url).expect("auth url");
                let redirect = find_query(&parsed, "redirect_uri");
                let state = find_query(&parsed, "state");
                let callback_url = format!("{redirect}?code=cli-code-77&state={state}");
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("rt");
                    rt.block_on(async move {
                        let client = reqwest::Client::builder()
                            .no_proxy()
                            .build()
                            .expect("client");
                        let _ = client.get(callback_url).send().await;
                    });
                });
            }
            Ok(())
        }
    }

    fn find_query(url: &reqwest::Url, key: &str) -> String {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
            .expect("query param")
    }

    fn sample_creds() -> GoogleOAuthClientCredentials {
        GoogleOAuthClientCredentials::new(
            "1234567890-abcdef.apps.googleusercontent.com",
            Some("secret-never-print".to_owned()),
        )
        .expect("creds")
    }

    fn mock_endpoints(base: &str) -> GoogleOAuthEndpoints {
        GoogleOAuthEndpoints {
            auth_url: format!("{base}/auth"),
            token_url: format!("{base}/token"),
            revoke_url: format!("{base}/revoke"),
            drive_export_base_url: format!("{base}/drive/v3/files"),
            docs_api_base_url: format!("{base}/docs/v1/documents"),
        }
    }

    fn sample_stored(expires_at_unix: u64) -> StoredGoogleOAuth {
        StoredGoogleOAuth {
            schema_version: GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION,
            client_id: "1234567890-abcdef.apps.googleusercontent.com".to_owned(),
            client_secret: Some("secret-never-print".to_owned()),
            access_token: "ya29.access-never-print".to_owned(),
            refresh_token: Some("1//refresh-never-print".to_owned()),
            expires_at_unix,
            scope: GOOGLE_DRIVE_READONLY_SCOPE.to_owned(),
        }
    }

    #[tokio::test]
    async fn login_completes_loopback_and_hides_all_secrets() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.access-never-print",
                "refresh_token": "1//refresh-never-print",
                "expires_in": 3600,
                "scope": GOOGLE_DRIVE_READONLY_SCOPE
            })))
            .mount(&server)
            .await;

        let store = InMemoryGoogleOAuthStore::empty();
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut prompt = MockSecretPrompt {
            value: String::new(),
        };
        let mut browser = CallbackBrowserOpener {
            trigger_callback: true,
            ..CallbackBrowserOpener::default()
        };
        let mut io = GoogleAuthCommandIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stdin_is_tty: false,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
            endpoints: mock_endpoints(&server.uri()),
        };
        let action = GoogleAuthCommand::Login {
            credentials: None,
            client_id: None,
            client_secret_stdin: false,
            scope: None,
            no_browser: false,
            timeout: 10,
        };
        run_google_auth_command(&action, &store, Some(&sample_creds()), &mut io)
            .await
            .expect("login ok");

        assert!(store.has_stored_cached());
        let text = String::from_utf8(stdout).expect("utf-8");
        assert!(text.contains("gespeichert"));
        for secret in [
            "secret-never-print",
            "ya29.access-never-print",
            "1//refresh-never-print",
        ] {
            assert!(!text.contains(secret), "leaked {secret}");
        }
    }

    #[tokio::test]
    async fn login_fails_without_opening_browser_when_keyring_unavailable() {
        let store = InMemoryGoogleOAuthStore::failing(SimulatedKeyringFailure::Unavailable(
            "kein Secret Service".to_owned(),
        ));
        let opened = Arc::new(Mutex::new(Vec::new()));
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut prompt = MockSecretPrompt {
            value: String::new(),
        };
        let mut browser = CallbackBrowserOpener {
            opened: Arc::clone(&opened),
            trigger_callback: false,
        };
        let mut io = GoogleAuthCommandIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stdin_is_tty: false,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
            endpoints: GoogleOAuthEndpoints::default(),
        };
        let action = GoogleAuthCommand::Login {
            credentials: None,
            client_id: None,
            client_secret_stdin: false,
            scope: None,
            no_browser: false,
            timeout: 5,
        };
        let err = run_google_auth_command(&action, &store, Some(&sample_creds()), &mut io)
            .await
            .expect_err("must fail without keyring");
        assert!(err.to_string().contains("System-Keyring"));
        assert!(err.to_string().contains("lokale .txt-/.md-Datei"));
        assert!(opened.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn relogin_reuses_stored_client_credentials_without_flags() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.new-access",
                "refresh_token": "1//new-refresh",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        let store = InMemoryGoogleOAuthStore::with_stored(sample_stored(1));
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut prompt = MockSecretPrompt {
            value: String::new(),
        };
        let mut browser = CallbackBrowserOpener {
            trigger_callback: true,
            ..CallbackBrowserOpener::default()
        };
        let mut io = GoogleAuthCommandIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stdin_is_tty: false,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
            endpoints: mock_endpoints(&server.uri()),
        };
        let action = GoogleAuthCommand::Login {
            credentials: None,
            client_id: None,
            client_secret_stdin: false,
            scope: None,
            no_browser: false,
            timeout: 10,
        };
        run_google_auth_command(&action, &store, None, &mut io)
            .await
            .expect("relogin ok");
        let loaded = store
            .load_google_oauth()
            .await
            .expect("load")
            .expect("present");
        let serialized = serde_json::to_value(&loaded).expect("json");
        assert_eq!(serialized["access_token"], "ya29.new-access");
    }

    async fn run_capture(
        action: &GoogleAuthCommand,
        store: &dyn GoogleOAuthStore,
        endpoints: GoogleOAuthEndpoints,
    ) -> String {
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut prompt = MockSecretPrompt {
            value: String::new(),
        };
        let mut browser = CallbackBrowserOpener::default();
        let mut io = GoogleAuthCommandIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stdin_is_tty: false,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
            endpoints,
        };
        run_google_auth_command(action, store, None, &mut io)
            .await
            .expect("command ok");
        String::from_utf8(stdout).expect("utf-8")
    }

    #[tokio::test]
    async fn status_reports_all_states_without_leaking_secrets() {
        let out_empty = run_capture(
            &GoogleAuthCommand::Status,
            &InMemoryGoogleOAuthStore::empty(),
            GoogleOAuthEndpoints::default(),
        )
        .await;
        assert!(out_empty.contains("nicht angemeldet"));

        let out_stored = run_capture(
            &GoogleAuthCommand::Status,
            &InMemoryGoogleOAuthStore::with_stored(sample_stored(current_unix_secs() + 600)),
            GoogleOAuthEndpoints::default(),
        )
        .await;
        assert!(out_stored.contains("angemeldet"));
        assert!(out_stored.contains("gültig"));
        assert!(!out_stored.contains("ya29.access-never-print"));
        assert!(!out_stored.contains("1//refresh-never-print"));

        let out_locked = run_capture(
            &GoogleAuthCommand::Status,
            &InMemoryGoogleOAuthStore::failing(SimulatedKeyringFailure::Locked(
                "gesperrt".to_owned(),
            )),
            GoogleOAuthEndpoints::default(),
        )
        .await;
        assert!(out_locked.contains("gesperrt"));

        let out_unavail = run_capture(
            &GoogleAuthCommand::Status,
            &InMemoryGoogleOAuthStore::failing(SimulatedKeyringFailure::Unavailable(
                "offline".to_owned(),
            )),
            GoogleOAuthEndpoints::default(),
        )
        .await;
        assert!(out_unavail.contains("nicht verfügbar"));
    }

    #[tokio::test]
    async fn logout_revokes_remotely_handles_failure_and_supports_local_only() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let store_ok = InMemoryGoogleOAuthStore::with_stored(sample_stored(9999));
        let out_ok = run_capture(
            &GoogleAuthCommand::Logout { local_only: false },
            &store_ok,
            mock_endpoints(&server.uri()),
        )
        .await;
        assert!(out_ok.contains("widerrufen"));
        assert!(!store_ok.has_stored_cached());

        let fail_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&fail_server)
            .await;
        let store_fail = InMemoryGoogleOAuthStore::with_stored(sample_stored(9999));
        let out_fail = run_capture(
            &GoogleAuthCommand::Logout { local_only: false },
            &store_fail,
            mock_endpoints(&fail_server.uri()),
        )
        .await;
        assert!(out_fail.contains("fehlgeschlagen"));
        assert!(!store_fail.has_stored_cached());

        let store_local = InMemoryGoogleOAuthStore::with_stored(sample_stored(9999));
        let out_local = run_capture(
            &GoogleAuthCommand::Logout { local_only: true },
            &store_local,
            mock_endpoints(&fail_server.uri()),
        )
        .await;
        assert!(out_local.contains("entfernt"));
        assert!(!out_local.contains("widerrufen"));
        assert!(!store_local.has_stored_cached());
    }

    async fn run_login_with_scope(
        store: &dyn GoogleOAuthStore,
        env_creds: Option<&GoogleOAuthClientCredentials>,
        scope: Option<GoogleAuthScopeArg>,
        endpoints: GoogleOAuthEndpoints,
    ) -> (String, String) {
        let opened = Arc::new(Mutex::new(Vec::new()));
        let mut reader = Cursor::new(b"");
        let mut stdout = Vec::new();
        let mut prompt = MockSecretPrompt {
            value: String::new(),
        };
        let mut browser = CallbackBrowserOpener {
            opened: Arc::clone(&opened),
            trigger_callback: true,
        };
        let mut io = GoogleAuthCommandIo {
            reader: &mut reader,
            stdout: &mut stdout,
            stdin_is_tty: false,
            secret_prompt: &mut prompt,
            browser_opener: &mut browser,
            endpoints,
        };
        let action = GoogleAuthCommand::Login {
            credentials: None,
            client_id: None,
            client_secret_stdin: false,
            scope,
            no_browser: false,
            timeout: 10,
        };
        run_google_auth_command(&action, store, env_creds, &mut io)
            .await
            .expect("scoped login ok");
        let auth_url = opened.lock().expect("lock")[0].clone();
        (auth_url, String::from_utf8(stdout).expect("utf-8"))
    }

    #[tokio::test]
    async fn login_supports_documents_readonly_preserves_scope_and_reports_api_mode() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.scoped",
                "refresh_token": "1//scoped",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        let store = InMemoryGoogleOAuthStore::empty();
        let env_creds = sample_creds();
        let endpoints = mock_endpoints(&server.uri());

        // 1. Login mit --scope documents.readonly.
        let (url_docs, out_docs) = run_login_with_scope(
            &store,
            Some(&env_creds),
            Some(GoogleAuthScopeArg::DocumentsReadonly),
            endpoints.clone(),
        )
        .await;
        assert_eq!(
            find_query(&reqwest::Url::parse(&url_docs).expect("url"), "scope"),
            GOOGLE_DOCS_READONLY_SCOPE
        );
        assert!(out_docs.contains(GOOGLE_DOCS_READONLY_SCOPE));

        // 2. Status zeigt unterstützte Scopes & Google Docs API v1.
        let status = run_capture(&GoogleAuthCommand::Status, &store, endpoints.clone()).await;
        assert!(status.contains("drive.readonly"));
        assert!(status.contains("documents.readonly"));
        assert!(status.contains("Google Docs API v1"));

        // 3. Re-Login ohne --scope behält documents.readonly bei.
        let (url_relogin, _) = run_login_with_scope(&store, None, None, endpoints.clone()).await;
        assert_eq!(
            find_query(&reqwest::Url::parse(&url_relogin).expect("url"), "scope"),
            GOOGLE_DOCS_READONLY_SCOPE
        );

        // 4. Explizites --scope drive.readonly wechselt zurück.
        let (url_drive, _) = run_login_with_scope(
            &store,
            None,
            Some(GoogleAuthScopeArg::DriveReadonly),
            endpoints,
        )
        .await;
        assert_eq!(
            find_query(&reqwest::Url::parse(&url_drive).expect("url"), "scope"),
            GOOGLE_DRIVE_READONLY_SCOPE
        );
    }
}

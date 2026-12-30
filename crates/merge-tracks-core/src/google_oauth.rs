//! OAuth2-Loopback-Flow (PKCE S256) für den Lesezugriff auf private Google Docs
//! über die Google Drive Export-API (`files.export?mimeType=text/plain`) oder
//! optional datensparsamer über die Google Docs API v1 (`documents.get`).
//!
//! Sämtliche Client-Secrets, Access-Tokens, Refresh-Tokens, PKCE-Verifier und
//! Autorisierungscodes werden niemals in `Debug`-Ausgaben, Logs oder Fehlern
//! im Klartext ausgegeben. Produktive Speicherung erfolgt ausschließlich im
//! System-Keyring (`oo7`, siehe [`crate::keyring`]).

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::CONTENT_TYPE;
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::{Url, form_urlencoded};

use crate::keyring::{
    GOOGLE_OAUTH_LABEL, KeyringAvailability, KeyringError, SimulatedKeyringFailure, SystemKeyring,
    delete_secret_from_oo7, google_oauth_attributes, has_secret_in_oo7, load_secret_text_from_oo7,
    open_system_keyring, save_secret_text_to_oo7,
};
use crate::llm::{REDACTED_MARKER, redact_secret};

/// Autorisierungs-Endpunkt für Google OAuth 2.0.
pub const GOOGLE_OAUTH_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";

/// Token-Endpunkt für Google OAuth 2.0 (Code-Exchange & Refresh).
pub const GOOGLE_OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Widerrufs-Endpunkt für Google OAuth 2.0.
pub const GOOGLE_OAUTH_REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";

/// Basis-URL der Google Drive API v3 für `files.export`.
pub const GOOGLE_DRIVE_EXPORT_BASE_URL: &str = "https://www.googleapis.com/drive/v3/files";

/// Basis-URL der Google Docs API v1 für `documents.get`.
pub const GOOGLE_DOCS_API_BASE_URL: &str = "https://docs.googleapis.com/v1/documents";

/// Nur lesender OAuth2-Scope für den Export privater Google Docs als Klartext (bis 10 MB).
pub const GOOGLE_DRIVE_READONLY_SCOPE: &str = "https://www.googleapis.com/auth/drive.readonly";

/// Datensparsamer, nur lesender OAuth2-Scope für die Google Docs API v1 (auch > 10 MB).
pub const GOOGLE_DOCS_READONLY_SCOPE: &str = "https://www.googleapis.com/auth/documents.readonly";

const GOOGLE_DRIVE_FULL_SCOPE: &str = "https://www.googleapis.com/auth/drive";
const GOOGLE_DOCS_FULL_SCOPE: &str = "https://www.googleapis.com/auth/documents";

/// Auswählbarer OAuth2-Lesezugriffs-Scope für private Google Docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GoogleOAuthScope {
    /// Standard: Google Drive Export-API (`drive.readonly`, exakter Klartext-Export bis 10 MB).
    #[default]
    DriveReadonly,
    /// Datensparsam: Google Docs API v1 (`documents.readonly`, Multi-Tab & Dokumente > 10 MB).
    DocumentsReadonly,
}

impl GoogleOAuthScope {
    /// Liefert die vollständige Google-OAuth2-Scope-URL.
    #[must_use]
    pub const fn as_scope_url(self) -> &'static str {
        match self {
            Self::DriveReadonly => GOOGLE_DRIVE_READONLY_SCOPE,
            Self::DocumentsReadonly => GOOGLE_DOCS_READONLY_SCOPE,
        }
    }

    /// Liefert den kurzen, nutzerfreundlichen Scope-Namen.
    #[must_use]
    pub const fn short_name(self) -> &'static str {
        match self {
            Self::DriveReadonly => "drive.readonly",
            Self::DocumentsReadonly => "documents.readonly",
        }
    }

    /// Parst einen CLI-/Konfigurationswert (`drive.readonly`, `drive`, `documents.readonly`, `documents` oder volle URL).
    pub fn parse_cli_value(raw: &str) -> Result<Self, GoogleOAuthError> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "drive.readonly" | "drive" | GOOGLE_DRIVE_READONLY_SCOPE => Ok(Self::DriveReadonly),
            "documents.readonly" | "documents" | GOOGLE_DOCS_READONLY_SCOPE => {
                Ok(Self::DocumentsReadonly)
            }
            _ => Err(GoogleOAuthError::InvalidCredentials {
                reason: format!(
                    "Unbekannter Google-OAuth2-Scope '{raw}' (erlaubt: drive.readonly, documents.readonly)"
                ),
            }),
        }
    }

    /// Erkennt den bevorzugten API-Scope aus einer ggf. leerzeichengetrennten Google-Scope-Liste.
    ///
    /// Enthält ein Token sowohl einen Docs- als auch einen Drive-Scope, wird
    /// [`Self::DocumentsReadonly`] bevorzugt, damit auch Dokumente > 10 MB über die Docs API laufen.
    #[must_use]
    pub fn detect_from_granted_scopes(granted: &str) -> Option<Self> {
        let mut tokens = granted.split_ascii_whitespace();
        if tokens
            .clone()
            .any(|t| matches!(t, GOOGLE_DOCS_READONLY_SCOPE | GOOGLE_DOCS_FULL_SCOPE))
        {
            return Some(Self::DocumentsReadonly);
        }
        tokens
            .any(|t| matches!(t, GOOGLE_DRIVE_READONLY_SCOPE | GOOGLE_DRIVE_FULL_SCOPE))
            .then_some(Self::DriveReadonly)
    }
}

impl fmt::Display for GoogleOAuthScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.short_name())
    }
}

impl FromStr for GoogleOAuthScope {
    type Err = GoogleOAuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_cli_value(s)
    }
}

/// Konfigurierte Optionen für einen interaktiven OAuth2-Loopback-Login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleOAuthLoginOptions {
    /// Anzufordernder Google-OAuth2-Scope.
    pub scope: GoogleOAuthScope,
    /// Konfigurierbare Endpunkt-URLs.
    pub endpoints: GoogleOAuthEndpoints,
    /// Maximale Wartezeit auf die Browser-Rückmeldung.
    pub callback_timeout: Duration,
    /// HTTP-Timeout für Token-Exchange-Aufrufe.
    pub http_timeout: Duration,
}

impl Default for GoogleOAuthLoginOptions {
    fn default() -> Self {
        Self {
            scope: GoogleOAuthScope::default(),
            endpoints: GoogleOAuthEndpoints::default(),
            callback_timeout: Duration::from_secs(DEFAULT_OAUTH_CALLBACK_TIMEOUT_SECS),
            http_timeout: Duration::from_secs(DEFAULT_OAUTH_HTTP_TIMEOUT_SECS),
        }
    }
}

/// Umgebungsvariable für die Google-OAuth2-Client-ID.
pub const GOOGLE_OAUTH_CLIENT_ID_ENV: &str = "MERGE_TRACKS_GOOGLE_CLIENT_ID";

/// Optionale Umgebungsvariable für das Google-OAuth2-Client-Secret (Desktop-App).
pub const GOOGLE_OAUTH_CLIENT_SECRET_ENV: &str = "MERGE_TRACKS_GOOGLE_CLIENT_SECRET";

/// Schemaversion für den im System-Keyring gespeicherten OAuth2-Eintrag.
pub const GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION: u32 = 1;

/// Standard-Wartezeit für den Loopback-Callback im Browser (in Sekunden).
pub const DEFAULT_OAUTH_CALLBACK_TIMEOUT_SECS: u64 = 180;

/// Standard-Timeout für HTTP-Aufrufe gegen Token-/Revoke-Endpunkte (in Sekunden).
pub const DEFAULT_OAUTH_HTTP_TIMEOUT_SECS: u64 = 30;

/// Sicherheitsabstand vor Ablauf eines Access-Tokens für proaktiven Refresh (in Sekunden).
pub const DEFAULT_TOKEN_EXPIRY_LEEWAY_SECS: u64 = 60;

const CALLBACK_PATH: &str = "/callback";
const MAX_CALLBACK_REQUEST_BYTES: usize = 8 * 1024;
const CALLBACK_READ_TIMEOUT_SECS: u64 = 5;
const MAX_ERROR_BODY_CHARS: usize = 500;
const DEFAULT_TOKEN_EXPIRES_IN_SECS: u64 = 3_600;
const DEFAULT_OAUTH_USER_AGENT: &str = concat!("merge-tracks/", env!("CARGO_PKG_VERSION"));

/// Konfigurierbare Endpunkt-URLs für Google OAuth2, Drive Export-API und Docs API v1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleOAuthEndpoints {
    /// Autorisierungs-URL (Browser-Login).
    pub auth_url: String,
    /// Token-URL (`authorization_code` und `refresh_token`).
    pub token_url: String,
    /// Widerrufs-URL für Access-/Refresh-Tokens.
    pub revoke_url: String,
    /// Basis-URL für `GET {base}/{doc_id}/export?mimeType=text/plain`.
    pub drive_export_base_url: String,
    /// Basis-URL für `GET {base}/{doc_id}?includeTabsContent=true&...`.
    pub docs_api_base_url: String,
}

impl Default for GoogleOAuthEndpoints {
    fn default() -> Self {
        Self {
            auth_url: GOOGLE_OAUTH_AUTH_URL.to_owned(),
            token_url: GOOGLE_OAUTH_TOKEN_URL.to_owned(),
            revoke_url: GOOGLE_OAUTH_REVOKE_URL.to_owned(),
            drive_export_base_url: GOOGLE_DRIVE_EXPORT_BASE_URL.to_owned(),
            docs_api_base_url: GOOGLE_DOCS_API_BASE_URL.to_owned(),
        }
    }
}

/// Domänenfehler für OAuth2-Anmeldung, Token-Refresh, Widerruf und Keyring-Speicherung.
#[derive(Debug, thiserror::Error)]
pub enum GoogleOAuthError {
    /// OAuth2-Client-Credentials oder URL-Konfiguration sind ungültig.
    #[error("Ungültige Google-OAuth2-Konfiguration: {reason}")]
    InvalidCredentials {
        /// Verständliche Begründung (ohne Klartext-Geheimnisse).
        reason: String,
    },

    /// Eine `client_secret_*.json`-Datei konnte nicht gelesen werden.
    #[error("Google-OAuth2-Credentials-Datei '{}' konnte nicht gelesen werden: {source}", path.display())]
    CredentialsFileRead {
        /// Betroffener Dateipfad.
        path: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Der lokale Loopback-HTTP-Server konnte nicht gebunden werden.
    #[error("Lokaler OAuth2-Callback-Server konnte auf 127.0.0.1 nicht gestartet werden: {source}")]
    LoopbackBind {
        /// Ursprünglicher Socket-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Der Benutzer hat die Anmeldung im Browser nicht rechtzeitig abgeschlossen.
    #[error(
        "Zeitüberschreitung beim Warten auf die Google-OAuth2-Rückmeldung nach {timeout_secs} s. Bitte `merge-tracks google-auth login` erneut starten."
    )]
    CallbackTimeout {
        /// Abgelaufenes Timeout in Sekunden.
        timeout_secs: u64,
    },

    /// Bei der Kommunikation mit dem lokalen Callback-Server trat ein Fehler auf.
    #[error("Fehler beim Empfang des OAuth2-Callbacks: {reason}")]
    CallbackIo {
        /// Verständliche Fehlerbeschreibung.
        reason: String,
    },

    /// Google oder der Benutzer hat die Autorisierung abgelehnt.
    #[error("{}", format_auth_denied(error, description.as_deref()))]
    AuthorizationDenied {
        /// OAuth2-Fehlercode (z. B. `access_denied`).
        error: String,
        /// Optionale Fehlerbeschreibung.
        description: Option<String>,
    },

    /// Der zurückgegebene `state`-Parameter stimmt nicht überein (CSRF-Schutz).
    #[error("OAuth2-Sicherheitsprüfung fehlgeschlagen (ungültiger oder fehlender state-Parameter)")]
    StateMismatch,

    /// Im Callback fehlte der erwartete Autorisierungscode.
    #[error("Im Google-OAuth2-Callback fehlte der Autorisierungscode (`code`)")]
    MissingAuthorizationCode,

    /// HTTP-Transportfehler gegenüber Token- oder Revoke-Endpunkt.
    #[error("HTTP-Fehler bei Google-OAuth2-Operation '{operation}': {reason}")]
    TokenEndpointHttp {
        /// Name der fehlgeschlagenen Operation.
        operation: &'static str,
        /// Redigierte Fehlerbeschreibung.
        reason: String,
    },

    /// Der Token- oder Revoke-Endpunkt antwortete mit einem Fehlerstatus.
    #[error("{}", format_token_endpoint_error(operation, *status, error_code.as_deref(), description))]
    TokenEndpointError {
        /// Name der fehlgeschlagenen Operation.
        operation: &'static str,
        /// HTTP-Statuscode.
        status: u16,
        /// Optionaler OAuth2-Fehlercode.
        error_code: Option<String>,
        /// Redigierte Fehlerbeschreibung.
        description: String,
    },

    /// Das Refresh-Token wurde widerrufen oder ist abgelaufen (`invalid_grant`).
    #[error(
        "Google-OAuth2-Anmeldung ist abgelaufen oder wurde widerrufen (invalid_grant). \
         Bitte erneut mit `merge-tracks google-auth login` anmelden. \
         Hinweis: Im Google-Cloud-Testing-Modus laufen Refresh-Tokens nach 7 Tagen ab."
    )]
    RefreshTokenRevoked,

    /// Das Access-Token ist abgelaufen und es liegt kein Refresh-Token vor.
    #[error(
        "Gespeichertes Google-OAuth2-Access-Token ist abgelaufen und es ist kein Refresh-Token vorhanden. \
         Bitte erneut mit `merge-tracks google-auth login` anmelden."
    )]
    TokenExpiredNoRefresh,

    /// Fehler beim Zugriff auf den System-Keyring.
    #[error(transparent)]
    Keyring(#[from] KeyringError),
}

fn format_auth_denied(error: &str, description: Option<&str>) -> String {
    match description.filter(|text| !text.trim().is_empty()) {
        Some(desc) => format!("Google-OAuth2-Anmeldung abgelehnt ({error}): {desc}"),
        None => format!("Google-OAuth2-Anmeldung abgelehnt ({error})"),
    }
}

fn format_token_endpoint_error(
    operation: &'static str,
    status: u16,
    error_code: Option<&str>,
    description: &str,
) -> String {
    match error_code {
        Some(code) if !description.trim().is_empty() => {
            format!("Google-OAuth2-Fehler bei '{operation}' (HTTP {status}, {code}): {description}")
        }
        Some(code) => {
            format!("Google-OAuth2-Fehler bei '{operation}' (HTTP {status}, {code})")
        }
        None => format!("Google-OAuth2-Fehler bei '{operation}' (HTTP {status}): {description}"),
    }
}

/// Client-ID und optionales Client-Secret für einen Google-Desktop-App-Client.
#[derive(Clone, PartialEq, Eq)]
pub struct GoogleOAuthClientCredentials {
    client_id: String,
    client_secret: Option<String>,
}

impl fmt::Debug for GoogleOAuthClientCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secret_repr = if self.client_secret.is_some() {
            REDACTED_MARKER
        } else {
            "<none>"
        };
        f.debug_struct("GoogleOAuthClientCredentials")
            .field("client_id", &self.masked_client_id())
            .field("client_secret", &secret_repr)
            .finish()
    }
}

#[derive(Deserialize)]
struct GoogleCredentialsFile {
    installed: Option<RawGoogleClientBlock>,
    web: Option<serde_json::Value>,
    client_id: Option<String>,
    client_secret: Option<String>,
}

#[derive(Deserialize)]
struct RawGoogleClientBlock {
    client_id: String,
    client_secret: Option<String>,
}

impl GoogleOAuthClientCredentials {
    /// Validiert und kapselt Client-ID und optionales Client-Secret.
    ///
    /// Ein leeres oder nur aus Whitespace bestehendes `client_secret` wird zu `None`
    /// normalisiert (secretless PKCE).
    pub fn new(
        client_id: impl Into<String>,
        client_secret: Option<String>,
    ) -> Result<Self, GoogleOAuthError> {
        let id = validate_non_empty_field("client_id", &client_id.into())?;
        let secret = normalize_optional_secret("client_secret", client_secret)?;
        Ok(Self {
            client_id: id,
            client_secret: secret,
        })
    }

    /// Parst eine von Google Cloud heruntergeladene `client_secret_*.json` (Desktop-App)
    /// oder ein flaches JSON-Objekt mit `client_id` und optionalem `client_secret`.
    pub fn from_google_credentials_json(json: &str) -> Result<Self, GoogleOAuthError> {
        let parsed: GoogleCredentialsFile =
            serde_json::from_str(json).map_err(|err| GoogleOAuthError::InvalidCredentials {
                reason: format!("JSON konnte nicht geparst werden: {err}"),
            })?;
        if let Some(installed) = parsed.installed {
            return Self::new(installed.client_id, installed.client_secret);
        }
        if let Some(client_id) = parsed.client_id {
            return Self::new(client_id, parsed.client_secret);
        }
        if parsed.web.is_some() {
            return Err(GoogleOAuthError::InvalidCredentials {
                reason: "Die Datei enthält einen OAuth-Client vom Typ 'web'. \
                         Bitte in der Google Cloud Console einen Client vom Typ 'Desktop-App' ('installed') erstellen."
                    .to_owned(),
            });
        }
        Err(GoogleOAuthError::InvalidCredentials {
            reason: "Weder 'installed.client_id' noch 'client_id' gefunden".to_owned(),
        })
    }

    /// Lädt und parst eine `client_secret_*.json`-Datei vom Dateisystem.
    pub fn from_credentials_file(path: &Path) -> Result<Self, GoogleOAuthError> {
        let content =
            fs::read_to_string(path).map_err(|source| GoogleOAuthError::CredentialsFileRead {
                path: path.to_path_buf(),
                source,
            })?;
        Self::from_google_credentials_json(&content)
    }

    /// Liefert die Client-ID.
    #[must_use]
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Gibt das optionale Client-Secret nur crate-intern frei.
    #[must_use]
    pub(crate) fn client_secret(&self) -> Option<&str> {
        self.client_secret.as_deref()
    }

    /// Gibt an, ob ein Client-Secret hinterlegt ist.
    #[must_use]
    pub fn has_client_secret(&self) -> bool {
        self.client_secret.is_some()
    }

    /// Liefert eine gekürzte, protokollierbare Darstellung der Client-ID.
    #[must_use]
    pub fn masked_client_id(&self) -> String {
        mask_identifier(&self.client_id)
    }
}

/// Liest optionale Google-OAuth2-Client-Credentials aus den Umgebungsvariablen.
pub fn read_env_google_oauth_client_credentials()
-> Result<Option<GoogleOAuthClientCredentials>, GoogleOAuthError> {
    let raw_id = std::env::var(GOOGLE_OAUTH_CLIENT_ID_ENV).ok();
    let Some(id) = raw_id.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let secret = std::env::var(GOOGLE_OAUTH_CLIENT_SECRET_ENV).ok();
    GoogleOAuthClientCredentials::new(id, secret).map(Some)
}

/// Im System-Keyring gespeicherter Google-OAuth2-Zustand (redigierte `Debug`-Ausgabe).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredGoogleOAuth {
    /// Schemaversion (`GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION`).
    pub schema_version: u32,
    /// Verwendete Google-OAuth2-Client-ID.
    pub client_id: String,
    /// Optionales Client-Secret (für Desktop-Clients ohne secretless PKCE).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// Kurzlebiges Bearer-Access-Token.
    pub access_token: String,
    /// Optionales Refresh-Token für automatische Token-Erneuerung.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Ablaufzeitpunkt des Access-Tokens als Unix-Timestamp in Sekunden.
    pub expires_at_unix: u64,
    /// Gewährter OAuth2-Scope.
    pub scope: String,
}

impl fmt::Debug for StoredGoogleOAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredGoogleOAuth")
            .field("schema_version", &self.schema_version)
            .field("client_id", &mask_identifier(&self.client_id))
            .field("client_secret", &opt_redacted(self.client_secret.is_some()))
            .field("access_token", &REDACTED_MARKER)
            .field("refresh_token", &opt_redacted(self.refresh_token.is_some()))
            .field("expires_at_unix", &self.expires_at_unix)
            .field("scope", &self.scope)
            .finish()
    }
}

impl StoredGoogleOAuth {
    /// Prüft, ob Schemaversion, Pflichtfelder und optionale Geheimnisse gültig sind.
    pub fn validate(&self) -> Result<(), GoogleOAuthError> {
        if self.schema_version != GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION {
            return Err(GoogleOAuthError::InvalidCredentials {
                reason: format!(
                    "Nicht unterstützte OAuth2-Schemaversion {} (erwartet: {GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION})",
                    self.schema_version
                ),
            });
        }
        validate_non_empty_field("client_id", &self.client_id)?;
        validate_non_empty_field("access_token", &self.access_token)?;
        validate_non_empty_field("scope", &self.scope)?;
        normalize_optional_secret("client_secret", self.client_secret.clone())?;
        normalize_optional_secret("refresh_token", self.refresh_token.clone())?;
        Ok(())
    }

    /// Prüft, ob das Access-Token unter Berücksichtigung eines Sicherheitsabstands noch gültig ist.
    #[must_use]
    pub fn is_access_token_usable(&self, now_unix: u64, leeway_secs: u64) -> bool {
        self.expires_at_unix > now_unix.saturating_add(leeway_secs)
    }

    /// Gibt an, ob ein Refresh-Token gespeichert ist.
    #[must_use]
    pub fn has_refresh_token(&self) -> bool {
        self.refresh_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
    }

    /// Rekonstruiert die gespeicherten Client-Credentials (z. B. für erneutes Login).
    pub fn client_credentials(&self) -> Result<GoogleOAuthClientCredentials, GoogleOAuthError> {
        GoogleOAuthClientCredentials::new(&self.client_id, self.client_secret.clone())
    }

    /// Gibt das Access-Token nur crate-intern frei.
    #[must_use]
    pub(crate) fn access_token(&self) -> &str {
        &self.access_token
    }

    /// Gibt das optionale Refresh-Token nur crate-intern frei.
    #[must_use]
    pub(crate) fn refresh_token(&self) -> Option<&str> {
        self.refresh_token.as_deref()
    }

    /// Leitet den erkannten API-Scope aus den gespeicherten Scope-Werten ab.
    #[must_use]
    pub fn resolved_scope(&self) -> Option<GoogleOAuthScope> {
        GoogleOAuthScope::detect_from_granted_scopes(&self.scope)
    }

    /// Erzeugt eine geheimnisfreie Statuszusammenfassung für CLI/GUI-Ausgaben.
    #[must_use]
    pub fn status_summary(&self, now_unix: u64) -> GoogleOAuthTokenSummary {
        GoogleOAuthTokenSummary {
            masked_client_id: mask_identifier(&self.client_id),
            scope: self.scope.clone(),
            has_refresh_token: self.has_refresh_token(),
            access_token_valid: self
                .is_access_token_usable(now_unix, DEFAULT_TOKEN_EXPIRY_LEEWAY_SECS),
            expires_at_unix: self.expires_at_unix,
        }
    }
}

/// Geheimnisfreie Zusammenfassung eines gespeicherten Google-OAuth2-Tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleOAuthTokenSummary {
    /// Maskierte Client-ID.
    pub masked_client_id: String,
    /// Gewährter Scope.
    pub scope: String,
    /// Ob ein Refresh-Token vorhanden ist.
    pub has_refresh_token: bool,
    /// Ob das Access-Token aktuell (inkl. Sicherheitsabstand) nutzbar ist.
    pub access_token_valid: bool,
    /// Ablaufzeitpunkt des Access-Tokens als Unix-Timestamp in Sekunden.
    pub expires_at_unix: u64,
}

/// Austauschbare Schnittstelle für die Speicherung von Google-OAuth2-Tokens im Keyring.
#[async_trait::async_trait]
pub trait GoogleOAuthStore: Send + Sync + fmt::Debug {
    /// Lädt gespeicherte Google-OAuth2-Tokens (entsperrt bei Bedarf den Keyring).
    async fn load_google_oauth(&self) -> Result<Option<StoredGoogleOAuth>, KeyringError>;

    /// Prüft passiv, ob ein Eintrag vorhanden ist (ohne Entsperr-Dialog).
    async fn has_google_oauth(&self) -> Result<bool, KeyringError>;

    /// Speichert bzw. überschreibt den Google-OAuth2-Eintrag im Keyring.
    async fn save_google_oauth(&self, data: &StoredGoogleOAuth) -> Result<(), KeyringError>;

    /// Löscht den Eintrag und meldet, ob etwas entfernt wurde.
    async fn delete_google_oauth(&self) -> Result<bool, KeyringError>;
}

#[async_trait::async_trait]
impl GoogleOAuthStore for SystemKeyring {
    async fn load_google_oauth(&self) -> Result<Option<StoredGoogleOAuth>, KeyringError> {
        let keyring = open_system_keyring().await?;
        load_oauth_from_oo7(&keyring).await
    }

    async fn has_google_oauth(&self) -> Result<bool, KeyringError> {
        let keyring = open_system_keyring().await?;
        let attrs = google_oauth_attributes();
        has_secret_in_oo7(&keyring, &attrs).await
    }

    async fn save_google_oauth(&self, data: &StoredGoogleOAuth) -> Result<(), KeyringError> {
        let keyring = open_system_keyring().await?;
        save_oauth_to_oo7(&keyring, data).await
    }

    async fn delete_google_oauth(&self) -> Result<bool, KeyringError> {
        let keyring = open_system_keyring().await?;
        let attrs = google_oauth_attributes();
        delete_secret_from_oo7(&keyring, &attrs).await
    }
}

async fn load_oauth_from_oo7(
    keyring: &oo7::Keyring,
) -> Result<Option<StoredGoogleOAuth>, KeyringError> {
    let attrs = google_oauth_attributes();
    let Some(text) = load_secret_text_from_oo7(keyring, &attrs).await? else {
        return Ok(None);
    };
    decode_stored_oauth_json(&text)
}

async fn save_oauth_to_oo7(
    keyring: &oo7::Keyring,
    data: &StoredGoogleOAuth,
) -> Result<(), KeyringError> {
    data.validate().map_err(|err| KeyringError::InvalidSecret {
        reason: err.to_string(),
    })?;
    let json = serde_json::to_string(data).map_err(|err| KeyringError::InvalidSecret {
        reason: format!("OAuth2-Daten konnten nicht serialisiert werden: {err}"),
    })?;
    let attrs = google_oauth_attributes();
    save_secret_text_to_oo7(keyring, GOOGLE_OAUTH_LABEL, &attrs, &json).await
}

fn decode_stored_oauth_json(raw: &str) -> Result<Option<StoredGoogleOAuth>, KeyringError> {
    let stored: StoredGoogleOAuth =
        serde_json::from_str(raw).map_err(|_| KeyringError::InvalidSecret {
            reason: "Gespeicherter Google-OAuth2-Eintrag ist kein gültiges JSON".to_owned(),
        })?;
    stored
        .validate()
        .map_err(|err| KeyringError::InvalidSecret {
            reason: err.to_string(),
        })?;
    Ok(Some(stored))
}

/// Fragt passiv ab, ob Google-OAuth2-Tokens im Keyring vorliegen (kein Entsperr-Dialog).
pub async fn probe_google_oauth_availability(store: &dyn GoogleOAuthStore) -> KeyringAvailability {
    match store.has_google_oauth().await {
        Ok(true) => KeyringAvailability::Stored,
        Ok(false) => KeyringAvailability::Empty,
        Err(KeyringError::Locked { .. }) => KeyringAvailability::Locked,
        Err(KeyringError::Unavailable { reason }) => KeyringAvailability::Unavailable(reason),
        Err(err) => KeyringAvailability::Unavailable(err.to_string()),
    }
}

#[derive(Default)]
struct InMemoryOAuthState {
    stored: Option<StoredGoogleOAuth>,
    failure: Option<SimulatedKeyringFailure>,
}

/// Thread-sicherer In-Memory-Store für Google-OAuth2-Tests ohne D-Bus/Keyring.
pub struct InMemoryGoogleOAuthStore {
    state: Mutex<InMemoryOAuthState>,
    access_count: AtomicUsize,
}

impl fmt::Debug for InMemoryGoogleOAuthStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let stored_repr = if guard.stored.is_some() {
            REDACTED_MARKER
        } else {
            "<empty>"
        };
        f.debug_struct("InMemoryGoogleOAuthStore")
            .field("stored", &stored_repr)
            .field("failure", &guard.failure)
            .field("access_count", &self.access_count.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for InMemoryGoogleOAuthStore {
    fn default() -> Self {
        Self::empty()
    }
}

impl InMemoryGoogleOAuthStore {
    /// Erzeugt einen leeren In-Memory-Store.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            state: Mutex::new(InMemoryOAuthState::default()),
            access_count: AtomicUsize::new(0),
        }
    }

    /// Erzeugt einen Store mit vorbelegtem OAuth2-Eintrag.
    #[must_use]
    pub fn with_stored(stored: StoredGoogleOAuth) -> Self {
        Self {
            state: Mutex::new(InMemoryOAuthState {
                stored: Some(stored),
                failure: None,
            }),
            access_count: AtomicUsize::new(0),
        }
    }

    /// Erzeugt einen Store, der bei jedem Zugriff einen Keyring-Fehler simuliert.
    #[must_use]
    pub fn failing(failure: SimulatedKeyringFailure) -> Self {
        Self {
            state: Mutex::new(InMemoryOAuthState {
                stored: None,
                failure: Some(failure),
            }),
            access_count: AtomicUsize::new(0),
        }
    }

    /// Setzt oder löscht einen simulierten Fehlerzustand.
    pub fn set_failure(&self, failure: Option<SimulatedKeyringFailure>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.failure = failure;
    }

    /// Liefert die Anzahl der bisher ausgeführten Store-Zugriffe.
    #[must_use]
    pub fn access_count(&self) -> usize {
        self.access_count.load(Ordering::Relaxed)
    }

    /// Prüft ohne Zähler-Erhöhung, ob ein Eintrag im Speicher liegt.
    #[must_use]
    pub fn has_stored_cached(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.stored.is_some()
    }

    /// Liefert eine geheimnisfreie Zusammenfassung des aktuellen Eintrags.
    #[must_use]
    pub fn snapshot_summary(&self, now_unix: u64) -> Option<GoogleOAuthTokenSummary> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .stored
            .as_ref()
            .map(|item| item.status_summary(now_unix))
    }
}

#[async_trait::async_trait]
impl GoogleOAuthStore for InMemoryGoogleOAuthStore {
    async fn load_google_oauth(&self) -> Result<Option<StoredGoogleOAuth>, KeyringError> {
        self.access_count.fetch_add(1, Ordering::Relaxed);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &guard.failure {
            return Err(simulated_failure_to_error(failure));
        }
        Ok(guard.stored.clone())
    }

    async fn has_google_oauth(&self) -> Result<bool, KeyringError> {
        self.access_count.fetch_add(1, Ordering::Relaxed);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &guard.failure {
            return Err(simulated_failure_to_error(failure));
        }
        Ok(guard.stored.is_some())
    }

    async fn save_google_oauth(&self, data: &StoredGoogleOAuth) -> Result<(), KeyringError> {
        self.access_count.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &guard.failure {
            return Err(simulated_failure_to_error(failure));
        }
        guard.stored = Some(data.clone());
        Ok(())
    }

    async fn delete_google_oauth(&self) -> Result<bool, KeyringError> {
        self.access_count.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &guard.failure {
            return Err(simulated_failure_to_error(failure));
        }
        Ok(guard.stored.take().is_some())
    }
}

fn simulated_failure_to_error(failure: &SimulatedKeyringFailure) -> KeyringError {
    match failure {
        SimulatedKeyringFailure::Unavailable(reason) => KeyringError::Unavailable {
            reason: reason.clone(),
        },
        SimulatedKeyringFailure::Locked(reason) => KeyringError::Locked {
            reason: reason.clone(),
        },
        SimulatedKeyringFailure::Dismissed => KeyringError::Dismissed,
        SimulatedKeyringFailure::InvalidSecret(reason) => KeyringError::InvalidSecret {
            reason: reason.clone(),
        },
    }
}

/// PKCE-Schlüsselpaar (`code_verifier` und `S256`-`code_challenge`, redigierte `Debug`-Ausgabe).
#[derive(Clone, PartialEq, Eq)]
pub struct PkcePair {
    code_verifier: String,
    code_challenge: String,
}

impl fmt::Debug for PkcePair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PkcePair")
            .field("code_verifier", &REDACTED_MARKER)
            .field("code_challenge", &self.code_challenge)
            .finish()
    }
}

impl PkcePair {
    /// Erzeugt ein neues kryptografisch zufälliges PKCE-Paar (RFC 7636, S256).
    pub fn generate() -> Result<Self, GoogleOAuthError> {
        let mut entropy = [0u8; 32];
        fill_random_bytes(&mut entropy)?;
        let verifier = URL_SAFE_NO_PAD.encode(entropy);
        Ok(Self::from_verifier(verifier))
    }

    /// Berechnet die `S256`-Challenge aus einem gegebenen Verifier.
    #[must_use]
    pub fn from_verifier(verifier: String) -> Self {
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(digest);
        Self {
            code_verifier: verifier,
            code_challenge: challenge,
        }
    }

    /// Liefert den `code_verifier` nur crate-intern.
    #[must_use]
    pub(crate) fn code_verifier(&self) -> &str {
        &self.code_verifier
    }

    /// Liefert die Base64URL-kodierte `S256`-Challenge.
    #[must_use]
    pub fn code_challenge(&self) -> &str {
        &self.code_challenge
    }
}

/// Erzeugt einen zufälligen `state`-Wert (CSRF-Schutz) für OAuth2-Anfragen.
pub fn generate_oauth_state() -> Result<String, GoogleOAuthError> {
    let mut entropy = [0u8; 24];
    fill_random_bytes(&mut entropy)?;
    Ok(URL_SAFE_NO_PAD.encode(entropy))
}

fn fill_random_bytes(buffer: &mut [u8]) -> Result<(), GoogleOAuthError> {
    getrandom::fill(buffer).map_err(|err| GoogleOAuthError::CallbackIo {
        reason: format!("Zufallszahlen für PKCE/state konnten nicht erzeugt werden: {err}"),
    })
}

/// Ergebnis eines erfolgreich validierten Loopback-Callbacks (redigierte `Debug`-Ausgabe).
#[derive(Clone, PartialEq, Eq)]
pub struct AuthorizationCallback {
    code: String,
    redirect_uri: String,
    code_verifier: String,
}

impl fmt::Debug for AuthorizationCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorizationCallback")
            .field("code", &REDACTED_MARKER)
            .field("redirect_uri", &self.redirect_uri)
            .field("code_verifier", &REDACTED_MARKER)
            .finish()
    }
}

impl AuthorizationCallback {
    /// Erstellt einen Callback-Datensatz (z. B. für Integrationstests).
    #[must_use]
    pub fn new(
        code: impl Into<String>,
        redirect_uri: impl Into<String>,
        code_verifier: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            redirect_uri: redirect_uri.into(),
            code_verifier: code_verifier.into(),
        }
    }
}

/// Gebundene Loopback-Sitzung (`127.0.0.1:<port>/callback`) für den Browser-OAuth2-Flow.
pub struct LoopbackAuthorizationSession {
    listener: TcpListener,
    redirect_uri: String,
    authorization_url: String,
    state: String,
    pkce: PkcePair,
}

impl fmt::Debug for LoopbackAuthorizationSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoopbackAuthorizationSession")
            .field("redirect_uri", &self.redirect_uri)
            .field("state", &REDACTED_MARKER)
            .field("pkce", &self.pkce)
            .finish()
    }
}

impl LoopbackAuthorizationSession {
    /// Bindet einen freien Loopback-Port auf `127.0.0.1` mit Standard-Scope (`drive.readonly`).
    pub async fn bind(
        credentials: &GoogleOAuthClientCredentials,
        endpoints: &GoogleOAuthEndpoints,
    ) -> Result<Self, GoogleOAuthError> {
        Self::bind_with_scope(credentials, endpoints, GoogleOAuthScope::default()).await
    }

    /// Bindet einen freien Loopback-Port auf `127.0.0.1` und erzeugt die Login-URL für `scope`.
    pub async fn bind_with_scope(
        credentials: &GoogleOAuthClientCredentials,
        endpoints: &GoogleOAuthEndpoints,
        scope: GoogleOAuthScope,
    ) -> Result<Self, GoogleOAuthError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|source| GoogleOAuthError::LoopbackBind { source })?;
        let port = listener
            .local_addr()
            .map_err(|source| GoogleOAuthError::LoopbackBind { source })?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
        let pkce = PkcePair::generate()?;
        let state = generate_oauth_state()?;
        let params = AuthUrlParams {
            auth_base_url: &endpoints.auth_url,
            credentials,
            redirect_uri: &redirect_uri,
            pkce: &pkce,
            state: &state,
            scope,
        };
        let authorization_url = build_authorization_url(&params)?;
        Ok(Self {
            listener,
            redirect_uri,
            authorization_url,
            state,
            pkce,
        })
    }

    /// Liefert die im Browser zu öffnende Google-Autorisierungs-URL.
    #[must_use]
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    /// Liefert die lokal gebundene Redirect-URI (`http://127.0.0.1:<port>/callback`).
    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Wartet bis zum Timeout auf den validierten `/callback`-Request des Browsers.
    pub async fn wait_for_callback(
        self,
        timeout: Duration,
    ) -> Result<AuthorizationCallback, GoogleOAuthError> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(GoogleOAuthError::CallbackTimeout {
                    timeout_secs: timeout.as_secs(),
                });
            }
            let accepted = tokio::time::timeout(remaining, self.listener.accept())
                .await
                .map_err(|_| GoogleOAuthError::CallbackTimeout {
                    timeout_secs: timeout.as_secs(),
                })?
                .map_err(|err| GoogleOAuthError::CallbackIo {
                    reason: err.to_string(),
                })?;
            let (stream, _) = accepted;
            if let Some(code) = handle_callback_connection(stream, &self.state).await? {
                return Ok(AuthorizationCallback {
                    code,
                    redirect_uri: self.redirect_uri,
                    code_verifier: self.pkce.code_verifier().to_owned(),
                });
            }
        }
    }
}

struct AuthUrlParams<'a> {
    auth_base_url: &'a str,
    credentials: &'a GoogleOAuthClientCredentials,
    redirect_uri: &'a str,
    pkce: &'a PkcePair,
    state: &'a str,
    scope: GoogleOAuthScope,
}

fn build_authorization_url(params: &AuthUrlParams<'_>) -> Result<String, GoogleOAuthError> {
    let mut url =
        Url::parse(params.auth_base_url).map_err(|err| GoogleOAuthError::InvalidCredentials {
            reason: format!("Ungültige auth_url '{}': {err}", params.auth_base_url),
        })?;
    url.query_pairs_mut()
        .append_pair("client_id", params.credentials.client_id())
        .append_pair("redirect_uri", params.redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", params.scope.as_scope_url())
        .append_pair("code_challenge", params.pkce.code_challenge())
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", params.state)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    Ok(url.into())
}

async fn handle_callback_connection(
    mut stream: TcpStream,
    expected_state: &str,
) -> Result<Option<String>, GoogleOAuthError> {
    let Some(target) = read_callback_target(&mut stream).await else {
        write_http_html(
            &mut stream,
            "400 Bad Request",
            "Ungültige Anfrage",
            "Die Rückmeldung des Browsers konnte nicht gelesen werden.",
        )
        .await;
        return Ok(None);
    };
    let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
        write_http_html(
            &mut stream,
            "400 Bad Request",
            "Ungültige Anfrage",
            "Die Callback-URL war ungültig.",
        )
        .await;
        return Ok(None);
    };
    if parsed.path() != CALLBACK_PATH {
        write_http_html(
            &mut stream,
            "404 Not Found",
            "Nicht gefunden",
            "Dieser Pfad wird nicht für die OAuth2-Anmeldung verwendet.",
        )
        .await;
        return Ok(None);
    }
    let code = evaluate_callback_query(&parsed, expected_state);
    send_callback_outcome_html(&mut stream, &code).await;
    code.map(Some)
}

async fn read_callback_target(stream: &mut TcpStream) -> Option<String> {
    let mut buf = vec![0u8; MAX_CALLBACK_REQUEST_BYTES];
    let n = tokio::time::timeout(
        Duration::from_secs(CALLBACK_READ_TIMEOUT_SECS),
        stream.read(&mut buf),
    )
    .await
    .ok()?
    .ok()?;
    parse_get_request_target(std::str::from_utf8(&buf[..n]).ok()?)
}

fn parse_get_request_target(raw: &str) -> Option<String> {
    let request_line = raw.lines().next()?;
    let mut parts = request_line.split_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let target = parts.next()?;
    target.starts_with('/').then(|| target.to_owned())
}

fn evaluate_callback_query(url: &Url, expected_state: &str) -> Result<String, GoogleOAuthError> {
    if let Some(error) = query_param(url, "error") {
        let description = query_param(url, "error_description");
        return Err(GoogleOAuthError::AuthorizationDenied { error, description });
    }
    let Some(state) = query_param(url, "state") else {
        return Err(GoogleOAuthError::StateMismatch);
    };
    if !constant_time_eq(state.as_bytes(), expected_state.as_bytes()) {
        return Err(GoogleOAuthError::StateMismatch);
    }
    match query_param(url, "code") {
        Some(code) if !code.trim().is_empty() => Ok(code),
        _ => Err(GoogleOAuthError::MissingAuthorizationCode),
    }
}

fn query_param(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b.iter()) {
        diff |= left ^ right;
    }
    diff == 0
}

async fn send_callback_outcome_html(
    stream: &mut TcpStream,
    result: &Result<String, GoogleOAuthError>,
) {
    match result {
        Ok(_) => {
            write_http_html(
                stream,
                "200 OK",
                "Anmeldung erfolgreich",
                "Google-OAuth2-Anmeldung abgeschlossen. Dieses Browser-Tab kann geschlossen werden.",
            )
            .await;
        }
        Err(_) => {
            write_http_html(
                stream,
                "400 Bad Request",
                "Anmeldung nicht abgeschlossen",
                "Die Google-OAuth2-Anmeldung konnte nicht bestätigt werden. Bitte die Fehlermeldung in merge-tracks prüfen.",
            )
            .await;
        }
    }
}

async fn write_http_html(stream: &mut TcpStream, status: &str, heading: &str, message: &str) {
    let body = format!(
        "<!DOCTYPE html><html lang=\"de\"><head><meta charset=\"utf-8\"><title>{heading}</title></head>\
         <body><h1>{heading}</h1><p>{message}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

#[derive(Deserialize)]
struct TokenEndpointSuccess {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
}

#[derive(Deserialize)]
struct TokenEndpointFailure {
    error: Option<String>,
    error_description: Option<String>,
}

fn encode_exchange_form(
    credentials: &GoogleOAuthClientCredentials,
    callback: &AuthorizationCallback,
) -> String {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("grant_type", "authorization_code")
        .append_pair("code", &callback.code)
        .append_pair("client_id", credentials.client_id())
        .append_pair("redirect_uri", &callback.redirect_uri)
        .append_pair("code_verifier", &callback.code_verifier);
    if let Some(secret) = credentials.client_secret() {
        form.append_pair("client_secret", secret);
    }
    form.finish()
}

fn encode_refresh_form(credentials: &GoogleOAuthClientCredentials, refresh_token: &str) -> String {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("grant_type", "refresh_token")
        .append_pair("client_id", credentials.client_id())
        .append_pair("refresh_token", refresh_token);
    if let Some(secret) = credentials.client_secret() {
        form.append_pair("client_secret", secret);
    }
    form.finish()
}

fn encode_revoke_form(token: &str) -> String {
    form_urlencoded::Serializer::new(String::new())
        .append_pair("token", token)
        .finish()
}

/// Tauscht einen Autorisierungscode (inkl. PKCE-Verifier) mit Standard-Fallback-Scope (`drive.readonly`).
pub async fn exchange_authorization_code(
    credentials: &GoogleOAuthClientCredentials,
    callback: &AuthorizationCallback,
    endpoints: &GoogleOAuthEndpoints,
    timeout: Duration,
) -> Result<StoredGoogleOAuth, GoogleOAuthError> {
    exchange_authorization_code_with_scope(
        credentials,
        callback,
        endpoints,
        GoogleOAuthScope::default(),
        timeout,
    )
    .await
}

/// Tauscht einen Autorisierungscode (inkl. PKCE-Verifier) und nutzt `scope` als Fallback-Scope.
pub async fn exchange_authorization_code_with_scope(
    credentials: &GoogleOAuthClientCredentials,
    callback: &AuthorizationCallback,
    endpoints: &GoogleOAuthEndpoints,
    scope: GoogleOAuthScope,
    timeout: Duration,
) -> Result<StoredGoogleOAuth, GoogleOAuthError> {
    let body = encode_exchange_form(credentials, callback);
    let secrets = collect_secrets(&[
        Some(callback.code.as_str()),
        Some(callback.code_verifier.as_str()),
        credentials.client_secret(),
    ]);
    let parsed = post_token_form(
        &endpoints.token_url,
        "token_exchange",
        body,
        timeout,
        &secrets,
    )
    .await?;
    build_stored_oauth(credentials, parsed, None, scope.as_scope_url())
}

/// Erneuert das Access-Token mithilfe des gespeicherten Refresh-Tokens.
pub async fn refresh_access_token(
    stored: &StoredGoogleOAuth,
    endpoints: &GoogleOAuthEndpoints,
    timeout: Duration,
) -> Result<StoredGoogleOAuth, GoogleOAuthError> {
    let Some(refresh_token) = stored.refresh_token().filter(|t| !t.trim().is_empty()) else {
        return Err(GoogleOAuthError::TokenExpiredNoRefresh);
    };
    let credentials = stored.client_credentials()?;
    let body = encode_refresh_form(&credentials, refresh_token);
    let secrets = collect_secrets(&[Some(refresh_token), credentials.client_secret()]);
    let parsed = post_token_form(
        &endpoints.token_url,
        "token_refresh",
        body,
        timeout,
        &secrets,
    )
    .await?;
    build_stored_oauth(&credentials, parsed, Some(refresh_token), &stored.scope)
}

/// Lädt gespeicherte Tokens und führt bei Bedarf automatisch einen Refresh samt Persistenz aus.
pub async fn resolve_valid_access_token(
    store: &dyn GoogleOAuthStore,
    endpoints: &GoogleOAuthEndpoints,
    timeout: Duration,
) -> Result<Option<StoredGoogleOAuth>, GoogleOAuthError> {
    let Some(stored) = store.load_google_oauth().await? else {
        return Ok(None);
    };
    if stored.is_access_token_usable(current_unix_secs(), DEFAULT_TOKEN_EXPIRY_LEEWAY_SECS) {
        return Ok(Some(stored));
    }
    let refreshed = refresh_access_token(&stored, endpoints, timeout).await?;
    store.save_google_oauth(&refreshed).await?;
    Ok(Some(refreshed))
}

/// Widerruft das gespeicherte Refresh-Token (oder fallbackweise das Access-Token) bei Google.
pub async fn revoke_google_oauth_token(
    stored: &StoredGoogleOAuth,
    endpoints: &GoogleOAuthEndpoints,
    timeout: Duration,
) -> Result<(), GoogleOAuthError> {
    let token = stored.refresh_token().unwrap_or(stored.access_token());
    let body = encode_revoke_form(token);
    let client = build_oauth_http_client(&endpoints.revoke_url, timeout, "token_revoke")?;
    let response = client
        .post(&endpoints.revoke_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|err| GoogleOAuthError::TokenEndpointHttp {
            operation: "token_revoke",
            reason: redact_secret(&err.to_string(), token),
        })?;
    if response.status().is_success() {
        return Ok(());
    }
    let status = response.status();
    let raw = response.text().await.unwrap_or_default();
    Err(map_token_endpoint_failure(
        "token_revoke",
        status,
        &raw,
        &[token],
    ))
}

/// Führt den vollständigen Loopback-Login mit Standard-Scope (`drive.readonly`) aus.
pub async fn complete_loopback_login<F>(
    credentials: &GoogleOAuthClientCredentials,
    endpoints: &GoogleOAuthEndpoints,
    store: &dyn GoogleOAuthStore,
    callback_timeout: Duration,
    http_timeout: Duration,
    on_auth_url: F,
) -> Result<GoogleOAuthTokenSummary, GoogleOAuthError>
where
    F: FnOnce(&str),
{
    let options = GoogleOAuthLoginOptions {
        scope: GoogleOAuthScope::DriveReadonly,
        endpoints: endpoints.clone(),
        callback_timeout,
        http_timeout,
    };
    complete_loopback_login_with_options(credentials, store, &options, on_auth_url).await
}

/// Führt den vollständigen Loopback-Login mit konfigurierbarem Scope und Timeouts aus.
pub async fn complete_loopback_login_with_options<F>(
    credentials: &GoogleOAuthClientCredentials,
    store: &dyn GoogleOAuthStore,
    options: &GoogleOAuthLoginOptions,
    on_auth_url: F,
) -> Result<GoogleOAuthTokenSummary, GoogleOAuthError>
where
    F: FnOnce(&str),
{
    let session = LoopbackAuthorizationSession::bind_with_scope(
        credentials,
        &options.endpoints,
        options.scope,
    )
    .await?;
    on_auth_url(session.authorization_url());
    let callback = session.wait_for_callback(options.callback_timeout).await?;
    let stored = exchange_authorization_code_with_scope(
        credentials,
        &callback,
        &options.endpoints,
        options.scope,
        options.http_timeout,
    )
    .await?;
    stored.validate()?;
    store.save_google_oauth(&stored).await?;
    Ok(stored.status_summary(current_unix_secs()))
}

fn validate_doc_id_for_api(doc_id: &str, api_label: &str) -> Result<(), GoogleOAuthError> {
    let valid_id = !doc_id.is_empty()
        && doc_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid_id {
        return Err(GoogleOAuthError::InvalidCredentials {
            reason: format!("Ungültige Dokument-ID für {api_label}"),
        });
    }
    Ok(())
}

/// Erzeugt die Google-Drive-Export-URL (`.../files/{doc_id}/export?mimeType=text%2Fplain`).
pub fn build_drive_export_url(base_url: &str, doc_id: &str) -> Result<Url, GoogleOAuthError> {
    validate_doc_id_for_api(doc_id, "den Google-Drive-Export")?;
    let mut url = Url::parse(base_url.trim_end_matches('/')).map_err(|err| {
        GoogleOAuthError::InvalidCredentials {
            reason: format!("Ungültige drive_export_base_url '{base_url}': {err}"),
        }
    })?;
    url.path_segments_mut()
        .map_err(|()| GoogleOAuthError::InvalidCredentials {
            reason: format!("drive_export_base_url unterstützt keine Pfadsegmente: '{base_url}'"),
        })?
        .pop_if_empty()
        .push(doc_id)
        .push("export");
    url.query_pairs_mut().append_pair("mimeType", "text/plain");
    Ok(url)
}

/// Erzeugt die Google-Docs-API-v1-URL (`.../documents/{doc_id}?includeTabsContent=true&suggestionsViewMode=PREVIEW_WITHOUT_SUGGESTIONS`).
pub fn build_docs_api_url(base_url: &str, doc_id: &str) -> Result<Url, GoogleOAuthError> {
    validate_doc_id_for_api(doc_id, "die Google Docs API")?;
    let mut url = Url::parse(base_url.trim_end_matches('/')).map_err(|err| {
        GoogleOAuthError::InvalidCredentials {
            reason: format!("Ungültige docs_api_base_url '{base_url}': {err}"),
        }
    })?;
    url.path_segments_mut()
        .map_err(|()| GoogleOAuthError::InvalidCredentials {
            reason: format!("docs_api_base_url unterstützt keine Pfadsegmente: '{base_url}'"),
        })?
        .pop_if_empty()
        .push(doc_id);
    url.query_pairs_mut()
        .append_pair("includeTabsContent", "true")
        .append_pair("suggestionsViewMode", "PREVIEW_WITHOUT_SUGGESTIONS");
    Ok(url)
}

/// Liefert die aktuelle Unix-Zeit in Sekunden.
#[must_use]
pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

async fn post_token_form(
    url: &str,
    operation: &'static str,
    body: String,
    timeout: Duration,
    secrets: &[&str],
) -> Result<TokenEndpointSuccess, GoogleOAuthError> {
    let client = build_oauth_http_client(url, timeout, operation)?;
    let response = client
        .post(url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|err| GoogleOAuthError::TokenEndpointHttp {
            operation,
            reason: redact_secrets(&err.to_string(), secrets),
        })?;
    let status = response.status();
    let raw = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(map_token_endpoint_failure(operation, status, &raw, secrets));
    }
    serde_json::from_str(&raw).map_err(|err| GoogleOAuthError::TokenEndpointError {
        operation,
        status: status.as_u16(),
        error_code: None,
        description: redact_secrets(&format!("Ungültiges JSON in Token-Antwort: {err}"), secrets),
    })
}

fn build_oauth_http_client(
    url_str: &str,
    timeout: Duration,
    operation: &'static str,
) -> Result<Client, GoogleOAuthError> {
    let parsed = Url::parse(url_str).map_err(|err| GoogleOAuthError::InvalidCredentials {
        reason: format!("Ungültige Endpunkt-URL '{url_str}': {err}"),
    })?;
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .timeout(timeout)
        .user_agent(DEFAULT_OAUTH_USER_AGENT);
    if is_loopback_host(parsed.host_str()) {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|err| GoogleOAuthError::TokenEndpointHttp {
            operation,
            reason: err.to_string(),
        })
}

pub(crate) fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("127.0.0.1" | "localhost" | "::1" | "[::1]"))
}

fn build_stored_oauth(
    credentials: &GoogleOAuthClientCredentials,
    response: TokenEndpointSuccess,
    existing_refresh: Option<&str>,
    fallback_scope: &str,
) -> Result<StoredGoogleOAuth, GoogleOAuthError> {
    let access_token = validate_non_empty_field("access_token", &response.access_token)?;
    let refresh_token = response
        .refresh_token
        .and_then(|token| {
            let trimmed = token.trim().to_owned();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .or_else(|| existing_refresh.map(str::to_owned));
    let expires_in = response.expires_in.unwrap_or(DEFAULT_TOKEN_EXPIRES_IN_SECS);
    let expires_at_unix = current_unix_secs().saturating_add(expires_in);
    let scope = response
        .scope
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_scope.to_owned());
    let stored = StoredGoogleOAuth {
        schema_version: GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION,
        client_id: credentials.client_id().to_owned(),
        client_secret: credentials.client_secret().map(str::to_owned),
        access_token,
        refresh_token,
        expires_at_unix,
        scope,
    };
    stored.validate()?;
    Ok(stored)
}

fn map_token_endpoint_failure(
    operation: &'static str,
    status: StatusCode,
    raw_body: &str,
    secrets: &[&str],
) -> GoogleOAuthError {
    if let Ok(parsed) = serde_json::from_str::<TokenEndpointFailure>(raw_body) {
        if operation == "token_refresh" && parsed.error.as_deref() == Some("invalid_grant") {
            return GoogleOAuthError::RefreshTokenRevoked;
        }
        let desc = parsed.error_description.unwrap_or_default();
        return GoogleOAuthError::TokenEndpointError {
            operation,
            status: status.as_u16(),
            error_code: parsed.error,
            description: truncate_chars(&redact_secrets(&desc, secrets), MAX_ERROR_BODY_CHARS),
        };
    }
    GoogleOAuthError::TokenEndpointError {
        operation,
        status: status.as_u16(),
        error_code: None,
        description: truncate_chars(
            &redact_secrets(raw_body.trim(), secrets),
            MAX_ERROR_BODY_CHARS,
        ),
    }
}

fn validate_non_empty_field(field: &str, raw: &str) -> Result<String, GoogleOAuthError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(GoogleOAuthError::InvalidCredentials {
            reason: format!("Feld '{field}' darf nicht leer sein"),
        });
    }
    if has_disallowed_control_char(trimmed) {
        return Err(GoogleOAuthError::InvalidCredentials {
            reason: format!("Feld '{field}' darf keine Steuerzeichen (CR, LF, NUL) enthalten"),
        });
    }
    Ok(trimmed.to_owned())
}

fn normalize_optional_secret(
    field: &str,
    raw: Option<String>,
) -> Result<Option<String>, GoogleOAuthError> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if has_disallowed_control_char(trimmed) {
        return Err(GoogleOAuthError::InvalidCredentials {
            reason: format!("Feld '{field}' darf keine Steuerzeichen (CR, LF, NUL) enthalten"),
        });
    }
    Ok(Some(trimmed.to_owned()))
}

fn has_disallowed_control_char(text: &str) -> bool {
    text.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0'))
}

fn collect_secrets<'a>(values: &[Option<&'a str>]) -> Vec<&'a str> {
    values.iter().flatten().copied().collect()
}

fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        out = redact_secret(&out, secret);
    }
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars).collect();
    format!("{prefix}…")
}

fn mask_identifier(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() <= 12 {
        return REDACTED_MARKER.to_owned();
    }
    let prefix: String = chars[..6].iter().collect();
    let suffix_start = chars.len().saturating_sub(26).max(6);
    let suffix: String = chars[suffix_start..].iter().collect();
    format!("{prefix}…{suffix}")
}

const fn opt_redacted(present: bool) -> &'static str {
    if present { REDACTED_MARKER } else { "<none>" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sample_credentials() -> GoogleOAuthClientCredentials {
        GoogleOAuthClientCredentials::new(
            "1234567890-abcdef.apps.googleusercontent.com",
            Some("super-client-secret-xyz".to_owned()),
        )
        .expect("valid credentials")
    }

    fn sample_stored(expires_at_unix: u64, refresh_token: Option<&str>) -> StoredGoogleOAuth {
        StoredGoogleOAuth {
            schema_version: GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION,
            client_id: "1234567890-abcdef.apps.googleusercontent.com".to_owned(),
            client_secret: Some("super-client-secret-xyz".to_owned()),
            access_token: "ya29.super-access-token".to_owned(),
            refresh_token: refresh_token.map(str::to_owned),
            expires_at_unix,
            scope: GOOGLE_DRIVE_READONLY_SCOPE.to_owned(),
        }
    }

    fn mock_endpoints(base_url: &str) -> GoogleOAuthEndpoints {
        GoogleOAuthEndpoints {
            auth_url: format!("{base_url}/auth"),
            token_url: format!("{base_url}/token"),
            revoke_url: format!("{base_url}/revoke"),
            drive_export_base_url: format!("{base_url}/drive/v3/files"),
            docs_api_base_url: format!("{base_url}/docs/v1/documents"),
        }
    }

    #[test]
    fn parses_google_credentials_json_variants_and_rejects_web() {
        let installed = r#"{"installed":{"client_id":"cid-1","client_secret":"csec-1"}}"#;
        let creds = GoogleOAuthClientCredentials::from_google_credentials_json(installed)
            .expect("installed json");
        assert_eq!(creds.client_id(), "cid-1");
        assert_eq!(creds.client_secret(), Some("csec-1"));

        let secretless = r#"{"installed":{"client_id":"cid-2","client_secret":"  "}}"#;
        let creds2 = GoogleOAuthClientCredentials::from_google_credentials_json(secretless)
            .expect("secretless json");
        assert!(!creds2.has_client_secret());

        let flat = r#"{"client_id":"cid-3"}"#;
        assert_eq!(
            GoogleOAuthClientCredentials::from_google_credentials_json(flat)
                .expect("flat")
                .client_id(),
            "cid-3"
        );

        let web_err = GoogleOAuthClientCredentials::from_google_credentials_json(
            r#"{"web":{"client_id":"web-id"}}"#,
        )
        .expect_err("web must fail");
        assert!(web_err.to_string().contains("Desktop-App"));

        assert!(
            GoogleOAuthClientCredentials::new("bad\nid", None).is_err(),
            "control chars must be rejected"
        );
    }

    #[test]
    fn debug_output_redacts_all_oauth_secrets() {
        let creds = sample_credentials();
        let creds_dbg = format!("{creds:?}");
        assert!(!creds_dbg.contains("super-client-secret-xyz"));
        assert!(creds_dbg.contains(REDACTED_MARKER));

        let stored = sample_stored(current_unix_secs() + 3600, Some("1//super-refresh-token"));
        let stored_dbg = format!("{stored:?}");
        for secret in [
            "super-client-secret-xyz",
            "ya29.super-access-token",
            "1//super-refresh-token",
        ] {
            assert!(!stored_dbg.contains(secret), "leaked {secret}");
        }

        let pkce = PkcePair::from_verifier("my-secret-verifier-value".to_owned());
        assert!(!format!("{pkce:?}").contains("my-secret-verifier-value"));

        let store = InMemoryGoogleOAuthStore::with_stored(stored);
        assert!(!format!("{store:?}").contains("ya29.super-access-token"));
    }

    #[test]
    fn pkce_s256_matches_rfc7636_test_vector_and_drive_url_encodes_mime_type() {
        // Offizieller RFC-7636-Anhang-B-Testvektor.
        let pkce =
            PkcePair::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".to_owned());
        assert_eq!(
            pkce.code_challenge(),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );

        let export =
            build_drive_export_url(GOOGLE_DRIVE_EXPORT_BASE_URL, "doc_ID-123").expect("export url");
        assert_eq!(
            export.as_str(),
            "https://www.googleapis.com/drive/v3/files/doc_ID-123/export?mimeType=text%2Fplain"
        );
        assert!(build_drive_export_url(GOOGLE_DRIVE_EXPORT_BASE_URL, "../evil").is_err());
    }

    async fn send_raw_get(url: &Url) -> String {
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .build()
            .expect("client");
        client
            .get(url.clone())
            .send()
            .await
            .expect("callback get")
            .text()
            .await
            .expect("callback text")
    }

    #[tokio::test]
    async fn loopback_session_ignores_favicon_and_validates_code_state_and_errors() {
        let creds = sample_credentials();
        let endpoints = GoogleOAuthEndpoints::default();
        let session = LoopbackAuthorizationSession::bind(&creds, &endpoints)
            .await
            .expect("bind");
        let auth_url = Url::parse(session.authorization_url()).expect("auth url");
        assert_eq!(
            query_param(&auth_url, "scope").as_deref(),
            Some(GOOGLE_DRIVE_READONLY_SCOPE)
        );
        assert_eq!(
            query_param(&auth_url, "code_challenge_method").as_deref(),
            Some("S256")
        );
        assert_eq!(
            query_param(&auth_url, "access_type").as_deref(),
            Some("offline")
        );
        assert_eq!(query_param(&auth_url, "prompt").as_deref(), Some("consent"));
        let state = query_param(&auth_url, "state").expect("state");
        let redirect = Url::parse(session.redirect_uri()).expect("redirect");
        let base = format!("http://127.0.0.1:{}", redirect.port().expect("port"));

        let handle =
            tokio::spawn(async move { session.wait_for_callback(Duration::from_secs(5)).await });
        let _ = send_raw_get(&Url::parse(&format!("{base}/favicon.ico")).expect("fav")).await;
        let ok_html = send_raw_get(
            &Url::parse(&format!("{base}/callback?code=auth-code-42&state={state}")).expect("cb"),
        )
        .await;
        assert!(ok_html.contains("erfolgreich"));
        let cb = handle.await.expect("join").expect("callback ok");
        assert_eq!(cb.code, "auth-code-42");

        // Falsches state wird abgewiesen.
        let session_bad = LoopbackAuthorizationSession::bind(&creds, &endpoints)
            .await
            .expect("bind bad");
        let bad_redir = Url::parse(session_bad.redirect_uri()).expect("redirect");
        let bad_base = format!("http://127.0.0.1:{}", bad_redir.port().expect("port"));
        let h_bad =
            tokio::spawn(
                async move { session_bad.wait_for_callback(Duration::from_secs(5)).await },
            );
        let _ = send_raw_get(
            &Url::parse(&format!("{bad_base}/callback?code=x&state=wrong")).expect("bad cb"),
        )
        .await;
        assert!(matches!(
            h_bad.await.expect("join"),
            Err(GoogleOAuthError::StateMismatch)
        ));

        // error=access_denied
        let session_denied = LoopbackAuthorizationSession::bind(&creds, &endpoints)
            .await
            .expect("bind denied");
        let den_redir = Url::parse(session_denied.redirect_uri()).expect("redirect");
        let den_base = format!("http://127.0.0.1:{}", den_redir.port().expect("port"));
        let h_den = tokio::spawn(async move {
            session_denied
                .wait_for_callback(Duration::from_secs(5))
                .await
        });
        let _ = send_raw_get(
            &Url::parse(&format!(
                "{den_base}/callback?error=access_denied&error_description=Abbruch"
            ))
            .expect("den cb"),
        )
        .await;
        assert!(matches!(
            h_den.await.expect("join"),
            Err(GoogleOAuthError::AuthorizationDenied { .. })
        ));

        // Timeout
        let session_to = LoopbackAuthorizationSession::bind(&creds, &endpoints)
            .await
            .expect("bind timeout");
        assert!(matches!(
            session_to
                .wait_for_callback(Duration::from_millis(60))
                .await,
            Err(GoogleOAuthError::CallbackTimeout { .. })
        ));
    }

    #[tokio::test]
    async fn token_exchange_and_cache_hit_work_against_mock_server() {
        let server = MockServer::start().await;
        let endpoints = mock_endpoints(&server.uri());
        let creds = sample_credentials();

        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains(
                "client_secret=super-client-secret-xyz",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.fresh",
                "refresh_token": "1//refresh-1",
                "expires_in": 3600,
                "scope": GOOGLE_DRIVE_READONLY_SCOPE
            })))
            .mount(&server)
            .await;

        let cb = AuthorizationCallback::new("code-1", "http://127.0.0.1:9999/callback", "ver-1");
        let exchanged =
            exchange_authorization_code(&creds, &cb, &endpoints, Duration::from_secs(5))
                .await
                .expect("exchange");
        assert_eq!(exchanged.access_token(), "ya29.fresh");
        assert_eq!(exchanged.refresh_token(), Some("1//refresh-1"));

        let store = InMemoryGoogleOAuthStore::with_stored(exchanged);
        let cached = resolve_valid_access_token(&store, &endpoints, Duration::from_secs(5))
            .await
            .expect("cached")
            .expect("present");
        assert_eq!(cached.access_token(), "ya29.fresh");
    }

    #[tokio::test]
    async fn token_refresh_revoked_and_revoke_work_against_mock_server() {
        let server_refresh = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.renewed",
                "expires_in": 3600
            })))
            .mount(&server_refresh)
            .await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .and(body_string_contains("token=1%2F%2Fkeep"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server_refresh)
            .await;

        let refresh_endpoints = mock_endpoints(&server_refresh.uri());
        let expired_store =
            InMemoryGoogleOAuthStore::with_stored(sample_stored(1, Some("1//keep")));
        let renewed =
            resolve_valid_access_token(&expired_store, &refresh_endpoints, Duration::from_secs(5))
                .await
                .expect("refresh ok")
                .expect("present");
        assert_eq!(renewed.access_token(), "ya29.renewed");
        assert_eq!(renewed.refresh_token(), Some("1//keep"));
        assert_eq!(
            expired_store
                .load_google_oauth()
                .await
                .expect("reload")
                .expect("present")
                .access_token(),
            "ya29.renewed"
        );
        revoke_google_oauth_token(&renewed, &refresh_endpoints, Duration::from_secs(5))
            .await
            .expect("revoke ok");

        let server_revoked = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "Token has been expired or revoked."
            })))
            .mount(&server_revoked)
            .await;
        assert!(matches!(
            refresh_access_token(
                &sample_stored(1, Some("1//dead")),
                &mock_endpoints(&server_revoked.uri()),
                Duration::from_secs(5),
            )
            .await,
            Err(GoogleOAuthError::RefreshTokenRevoked)
        ));

        let no_refresh_store = InMemoryGoogleOAuthStore::with_stored(sample_stored(1, None));
        assert!(matches!(
            resolve_valid_access_token(
                &no_refresh_store,
                &refresh_endpoints,
                Duration::from_secs(5)
            )
            .await,
            Err(GoogleOAuthError::TokenExpiredNoRefresh)
        ));
    }

    #[tokio::test]
    async fn oo7_file_keyring_roundtrip_stores_and_validates_google_oauth() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_kr = oo7::file::Keyring::load(
            &dir.path().join("oauth.keyring"),
            oo7::Secret::text("master-secret"),
        )
        .await
        .expect("load file keyring");
        let keyring = oo7::Keyring::File(Arc::new(file_kr));

        let stored = sample_stored(current_unix_secs() + 1800, Some("1//rt"));
        save_oauth_to_oo7(&keyring, &stored).await.expect("save");
        let loaded = load_oauth_from_oo7(&keyring)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(loaded, stored);

        let attrs = google_oauth_attributes();
        save_secret_text_to_oo7(&keyring, GOOGLE_OAUTH_LABEL, &attrs, "{broken")
            .await
            .expect("corrupt entry");
        assert!(matches!(
            load_oauth_from_oo7(&keyring).await,
            Err(KeyringError::InvalidSecret { .. })
        ));
    }

    #[test]
    fn oauth_scope_parsing_detection_and_docs_api_url_work() {
        assert_eq!(
            GoogleOAuthScope::parse_cli_value("drive.readonly").expect("drive"),
            GoogleOAuthScope::DriveReadonly
        );
        assert_eq!(
            GoogleOAuthScope::parse_cli_value("DRIVE").expect("DRIVE"),
            GoogleOAuthScope::DriveReadonly
        );
        assert_eq!(
            GoogleOAuthScope::parse_cli_value(GOOGLE_DRIVE_READONLY_SCOPE).expect("drive url"),
            GoogleOAuthScope::DriveReadonly
        );
        assert_eq!(
            GoogleOAuthScope::parse_cli_value("documents.readonly").expect("docs"),
            GoogleOAuthScope::DocumentsReadonly
        );
        assert_eq!(
            GoogleOAuthScope::parse_cli_value("Documents").expect("Docs"),
            GoogleOAuthScope::DocumentsReadonly
        );
        assert_eq!(
            GoogleOAuthScope::from_str(GOOGLE_DOCS_READONLY_SCOPE).expect("docs url"),
            GoogleOAuthScope::DocumentsReadonly
        );
        assert!(GoogleOAuthScope::parse_cli_value("unknown").is_err());

        assert_eq!(
            GoogleOAuthScope::detect_from_granted_scopes(GOOGLE_DRIVE_READONLY_SCOPE),
            Some(GoogleOAuthScope::DriveReadonly)
        );
        assert_eq!(
            GoogleOAuthScope::detect_from_granted_scopes(GOOGLE_DOCS_READONLY_SCOPE),
            Some(GoogleOAuthScope::DocumentsReadonly)
        );
        assert_eq!(
            GoogleOAuthScope::detect_from_granted_scopes(&format!(
                "{GOOGLE_DRIVE_READONLY_SCOPE} {GOOGLE_DOCS_READONLY_SCOPE}"
            )),
            Some(GoogleOAuthScope::DocumentsReadonly)
        );
        assert_eq!(
            GoogleOAuthScope::detect_from_granted_scopes("openid email"),
            None
        );

        let docs_url =
            build_docs_api_url(GOOGLE_DOCS_API_BASE_URL, "doc_ID-123").expect("docs api url");
        assert_eq!(
            docs_url.as_str(),
            "https://docs.googleapis.com/v1/documents/doc_ID-123?includeTabsContent=true&suggestionsViewMode=PREVIEW_WITHOUT_SUGGESTIONS"
        );
        assert!(build_docs_api_url(GOOGLE_DOCS_API_BASE_URL, "../evil").is_err());
    }

    #[tokio::test]
    async fn bind_with_scope_and_complete_login_store_documents_readonly() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.docs-only",
                "refresh_token": "1//docs-refresh",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        let creds = sample_credentials();
        let options = GoogleOAuthLoginOptions {
            scope: GoogleOAuthScope::DocumentsReadonly,
            endpoints: mock_endpoints(&server.uri()),
            callback_timeout: Duration::from_secs(5),
            http_timeout: Duration::from_secs(5),
        };
        let store = InMemoryGoogleOAuthStore::empty();
        let summary = complete_loopback_login_with_options(&creds, &store, &options, |auth_url| {
            let parsed = Url::parse(auth_url).expect("auth url");
            assert_eq!(
                query_param(&parsed, "scope").as_deref(),
                Some(GOOGLE_DOCS_READONLY_SCOPE)
            );
            let redirect = query_param(&parsed, "redirect_uri").expect("redirect_uri");
            let state = query_param(&parsed, "state").expect("state");
            let cb_url = format!("{redirect}?code=docs-code&state={state}");
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("rt");
                rt.block_on(async move {
                    let client = Client::builder().no_proxy().build().expect("client");
                    let _ = client.get(cb_url).send().await;
                });
            });
        })
        .await
        .expect("docs login ok");

        assert_eq!(summary.scope, GOOGLE_DOCS_READONLY_SCOPE);
        let stored = store
            .load_google_oauth()
            .await
            .expect("load")
            .expect("present");
        assert_eq!(
            stored.resolved_scope(),
            Some(GoogleOAuthScope::DocumentsReadonly)
        );
    }
}

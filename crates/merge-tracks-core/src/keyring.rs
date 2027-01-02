//! System-Keyring-Speicherung und zentrale Auflösung des Gemini-API-Schlüssels.
//!
//! Nutzt `oo7` (reines Rust) für den Freedesktop Secret Service
//! (`org.freedesktop.secrets`, z. B. GNOME Keyring auf Ubuntu 26.04) sowie das
//! XDG Secret Portal – ohne C-Bindung an `libsecret-1`.
//!
//! Prioritätsreihenfolge bei [`resolve_gemini_api_key`]:
//! 1. Umgebungsvariable `GEMINI_API_KEY`
//! 2. Temporärer Sitzungs-Key (GUI, nur im RAM)
//! 3. System-Keyring
//!
//! API-Schlüssel erscheinen niemals in `Debug`-Ausgaben, Logs oder Fehlermeldungen.

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use tracing::debug;

use crate::llm::{ApiKey, GEMINI_API_KEY_ENV, LlmError, REDACTED_MARKER};

/// XDG-Schema-Attribut für den gespeicherten Keyring-Eintrag.
pub const KEYRING_SCHEMA: &str = "io.github.longliveenduro.merge-tracks";

/// Anwendungs-Attribut im System-Keyring.
pub const KEYRING_APPLICATION: &str = "merge-tracks";

/// Account-Attribut für den Gemini-API-Schlüssel.
pub const GEMINI_API_KEY_ACCOUNT: &str = "gemini-api-key";

/// Nutzerfreundliches Label für den Eintrag in Keyring-Verwaltungen (z. B. Seahorse).
pub const GEMINI_API_KEY_LABEL: &str = "merge-tracks: Gemini API Key";

/// Account-Attribut für Google-Docs-OAuth2-Anmeldedaten.
pub const GOOGLE_OAUTH_ACCOUNT: &str = "google-oauth2";

/// Nutzerfreundliches Label für den Google-Docs-OAuth2-Eintrag in Keyring-Verwaltungen.
pub const GOOGLE_OAUTH_LABEL: &str = "merge-tracks: Google Docs OAuth2";

/// Erzeugt die eindeutigen Such- und Speicherattribute für den Gemini-API-Schlüssel.
#[must_use]
pub const fn gemini_attributes() -> [(&'static str, &'static str); 3] {
    [
        (oo7::XDG_SCHEMA_ATTRIBUTE, KEYRING_SCHEMA),
        ("application", KEYRING_APPLICATION),
        ("account", GEMINI_API_KEY_ACCOUNT),
    ]
}

/// Erzeugt die eindeutigen Such- und Speicherattribute für Google-Docs-OAuth2-Daten.
#[must_use]
pub const fn google_oauth_attributes() -> [(&'static str, &'static str); 3] {
    [
        (oo7::XDG_SCHEMA_ATTRIBUTE, KEYRING_SCHEMA),
        ("application", KEYRING_APPLICATION),
        ("account", GOOGLE_OAUTH_ACCOUNT),
    ]
}

/// Fehler beim Zugriff auf den System-Keyring.
#[derive(Debug, thiserror::Error)]
pub enum KeyringError {
    /// Kein Secret-Service-/Portal-Daemon erreichbar (z. B. Headless/SSH/CI).
    #[error("System-Keyring nicht verfügbar: {reason}")]
    Unavailable {
        /// Verständliche Ursache.
        reason: String,
    },

    /// Entsperr- oder Zugriffsabfrage wurde vom Benutzer abgebrochen.
    #[error("Keyring-Abfrage wurde abgebrochen")]
    Dismissed,

    /// Sammlung oder Eintrag im Keyring ist gesperrt.
    #[error("System-Keyring ist gesperrt: {reason}")]
    Locked {
        /// Verständliche Ursache.
        reason: String,
    },

    /// Der gespeicherte Eintrag enthält kein gültiges UTF-8 oder keinen gültigen API-Key.
    #[error("Ungültiger API-Key im System-Keyring: {reason}")]
    InvalidSecret {
        /// Verständliche Ursache (ohne Klartext).
        reason: String,
    },

    /// Sonstiger Fehler im Keyring-Backend.
    #[error("Keyring-Fehler bei '{operation}': {reason}")]
    Backend {
        /// Betroffene Operation.
        operation: &'static str,
        /// Fehlerbeschreibung (ohne Klartext).
        reason: String,
    },
}

/// Quelle eines erfolgreich aufgelösten API-Schlüssels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKeySource {
    /// Umgebungsvariable `GEMINI_API_KEY`.
    Environment,
    /// Temporäre Sitzungseingabe (nur im RAM, z. B. GUI-Passwortfeld).
    Session,
    /// System-Keyring (Freedesktop Secret Service / XDG Secret Portal).
    Keyring,
}

impl ApiKeySource {
    /// Liefert eine kurze, nutzerfreundliche Bezeichnung der Quelle.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Environment => "GEMINI_API_KEY (Umgebungsvariable)",
            Self::Session => "Sitzungsfeld (nur RAM)",
            Self::Keyring => "System-Keyring",
        }
    }
}

/// Erfolgreich aufgelöster API-Schlüssel samt Herkunft (redigierte `Debug`-Ausgabe).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedApiKey {
    /// Validierter, gekapselter Schlüssel.
    pub api_key: ApiKey,
    /// Quelle, aus der der Schlüssel geladen wurde.
    pub source: ApiKeySource,
}

/// Passiver Status des System-Keyrings (ohne Entsperr-Dialog auszulösen).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyringAvailability {
    /// Ein Eintrag für den Gemini-API-Key ist vorhanden.
    Stored,
    /// Keyring ist erreichbar, enthält aber keinen Eintrag.
    Empty,
    /// Keyring ist derzeit gesperrt.
    Locked,
    /// Keyring ist nicht erreichbar oder fehlerhaft.
    Unavailable(String),
}

/// Fehler bei der mehrstufigen API-Key-Auflösung.
#[derive(Debug, thiserror::Error)]
pub enum ApiKeyResolutionError {
    /// Weder Umgebungsvariable noch Sitzungsfeld noch Keyring liefern einen Schlüssel.
    #[error("{}", format_missing_api_key_message(keyring_note.as_deref()))]
    Missing {
        /// Optionale Zusatzinformation, falls der Keyring nicht erreichbar war.
        keyring_note: Option<String>,
    },

    /// Ein gesetzter Schlüssel aus Umgebungsvariable oder Sitzungsfeld ist ungültig.
    #[error("Ungültiger Gemini-API-Key: {source}")]
    Invalid {
        /// Ursprünglicher Validierungsfehler (ohne Klartext).
        #[source]
        source: LlmError,
    },

    /// Beim Lesen aus dem System-Keyring trat ein relevanter Fehler auf.
    #[error(transparent)]
    Keyring(#[from] KeyringError),
}

fn format_missing_api_key_message(keyring_note: Option<&str>) -> String {
    let base = format!(
        "Kein Gemini-API-Key gefunden. Bitte Umgebungsvariable '{GEMINI_API_KEY_ENV}' setzen \
         oder den Schlüssel im System-Keyring speichern (`merge-tracks api-key set` bzw. in der GUI)."
    );
    match keyring_note {
        Some(note) if !note.trim().is_empty() => format!("{base} (Keyring-Hinweis: {note})"),
        _ => base,
    }
}

/// Austauschbare Schnittstelle für Speichern, Prüfen, Laden und Löschen des API-Keys.
#[async_trait::async_trait]
pub trait ApiKeyStore: Send + Sync + fmt::Debug {
    /// Lädt den gespeicherten Gemini-API-Key (entsperrt bei Bedarf den Keyring).
    async fn load_gemini_api_key(&self) -> Result<Option<ApiKey>, KeyringError>;

    /// Prüft passiv, ob ein Eintrag vorhanden ist, ohne einen Entsperr-Dialog auszulösen.
    async fn has_gemini_api_key(&self) -> Result<bool, KeyringError>;

    /// Speichert bzw. überschreibt den Gemini-API-Key im Keyring.
    async fn save_gemini_api_key(&self, api_key: &ApiKey) -> Result<(), KeyringError>;

    /// Löscht den gespeicherten Eintrag und meldet, ob mindestens ein Eintrag entfernt wurde.
    async fn delete_gemini_api_key(&self) -> Result<bool, KeyringError>;
}

/// Produktive Implementierung auf Basis von `oo7` (Secret Service & Secret Portal).
///
/// Öffnet pro Operation frisch `oo7::Keyring::new().await`, damit eine lang laufende
/// GUI keine veralteten D-Bus-Session-Handles behält.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemKeyring;

impl SystemKeyring {
    /// Erzeugt ein neues Handle für den System-Keyring.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl ApiKeyStore for SystemKeyring {
    async fn load_gemini_api_key(&self) -> Result<Option<ApiKey>, KeyringError> {
        let keyring = open_system_keyring().await?;
        load_from_oo7(&keyring).await
    }

    async fn has_gemini_api_key(&self) -> Result<bool, KeyringError> {
        let keyring = open_system_keyring().await?;
        has_in_oo7(&keyring).await
    }

    async fn save_gemini_api_key(&self, api_key: &ApiKey) -> Result<(), KeyringError> {
        let keyring = open_system_keyring().await?;
        save_to_oo7(&keyring, api_key).await
    }

    async fn delete_gemini_api_key(&self) -> Result<bool, KeyringError> {
        let keyring = open_system_keyring().await?;
        delete_from_oo7(&keyring).await
    }
}

pub(crate) async fn open_system_keyring() -> Result<oo7::Keyring, KeyringError> {
    match open_dbus_keyring().await {
        Ok(keyring) => Ok(keyring),
        Err(dbus_err) if is_dbus_unavailable(&dbus_err) && oo7::ashpd::is_sandboxed() => {
            debug!(%dbus_err, "Secret Service nicht erreichbar in Sandbox; versuche Portal-/Datei-Keyring");
            fallback_sandbox_keyring().await
        }
        Err(dbus_err) => Err(classify_dbus_error("Öffnen", &dbus_err)),
    }
}

async fn open_dbus_keyring() -> Result<oo7::Keyring, oo7::dbus::Error> {
    let service = oo7::dbus::Service::new().await?;
    let collection = service.default_collection().await?;
    Ok(oo7::Keyring::DBus(collection))
}

async fn fallback_sandbox_keyring() -> Result<oo7::Keyring, KeyringError> {
    oo7::Keyring::new()
        .await
        .map_err(|err| classify_oo7_error("Öffnen", &err))
}

const fn is_dbus_unavailable(err: &oo7::dbus::Error) -> bool {
    matches!(
        err,
        oo7::dbus::Error::ZBus(_) | oo7::dbus::Error::IO(_) | oo7::dbus::Error::NotFound(_)
    )
}

pub(crate) async fn has_secret_in_oo7(
    keyring: &oo7::Keyring,
    attrs: &[(&str, &str)],
) -> Result<bool, KeyringError> {
    if let oo7::Keyring::DBus(collection) = keyring {
        let locked = collection
            .is_locked()
            .await
            .map_err(|err| classify_dbus_error("Statusprüfung", &err))?;
        if locked {
            return Err(KeyringError::Locked {
                reason: "Standard-Sammlung ist gesperrt".to_owned(),
            });
        }
    }
    let items = keyring
        .search_items(&attrs)
        .await
        .map_err(|err| classify_oo7_error("Suchen", &err))?;
    Ok(!items.is_empty())
}

pub(crate) async fn load_secret_text_from_oo7(
    keyring: &oo7::Keyring,
    attrs: &[(&str, &str)],
) -> Result<Option<String>, KeyringError> {
    keyring
        .unlock()
        .await
        .map_err(|err| classify_oo7_error("Entsperren", &err))?;
    let items = keyring
        .search_items(&attrs)
        .await
        .map_err(|err| classify_oo7_error("Suchen", &err))?;
    let Some(item) = items.into_iter().next() else {
        return Ok(None);
    };
    unlock_item_if_needed(&item).await?;
    let secret = item
        .secret()
        .await
        .map_err(|err| classify_oo7_error("Lesen", &err))?;
    decode_secret_utf8(&secret).map(Some)
}

pub(crate) async fn save_secret_text_to_oo7(
    keyring: &oo7::Keyring,
    label: &str,
    attrs: &[(&str, &str)],
    value: &str,
) -> Result<(), KeyringError> {
    keyring
        .unlock()
        .await
        .map_err(|err| classify_oo7_error("Entsperren", &err))?;
    keyring
        .create_item(label, &attrs, oo7::Secret::text(value), true)
        .await
        .map_err(|err| classify_oo7_error("Speichern", &err))?;
    Ok(())
}

pub(crate) async fn delete_secret_from_oo7(
    keyring: &oo7::Keyring,
    attrs: &[(&str, &str)],
) -> Result<bool, KeyringError> {
    keyring
        .unlock()
        .await
        .map_err(|err| classify_oo7_error("Entsperren", &err))?;
    let items = keyring
        .search_items(&attrs)
        .await
        .map_err(|err| classify_oo7_error("Suchen", &err))?;
    if items.is_empty() {
        return Ok(false);
    }
    for item in items {
        item.delete()
            .await
            .map_err(|err| classify_oo7_error("Löschen", &err))?;
    }
    Ok(true)
}

async fn has_in_oo7(keyring: &oo7::Keyring) -> Result<bool, KeyringError> {
    let attrs = gemini_attributes();
    has_secret_in_oo7(keyring, &attrs).await
}

async fn load_from_oo7(keyring: &oo7::Keyring) -> Result<Option<ApiKey>, KeyringError> {
    let attrs = gemini_attributes();
    let Some(text) = load_secret_text_from_oo7(keyring, &attrs).await? else {
        return Ok(None);
    };
    ApiKey::new(text)
        .map(Some)
        .map_err(|err| KeyringError::InvalidSecret {
            reason: err.to_string(),
        })
}

async fn unlock_item_if_needed(item: &oo7::Item) -> Result<(), KeyringError> {
    let locked = item
        .is_locked()
        .await
        .map_err(|err| classify_oo7_error("Statusprüfung", &err))?;
    if locked {
        item.unlock()
            .await
            .map_err(|err| classify_oo7_error("Entsperren", &err))?;
    }
    Ok(())
}

fn decode_secret_utf8(secret: &oo7::Secret) -> Result<String, KeyringError> {
    let text = std::str::from_utf8(secret.as_bytes()).map_err(|_| KeyringError::InvalidSecret {
        reason: "Gespeicherter Eintrag ist kein gültiges UTF-8".to_owned(),
    })?;
    Ok(text.to_owned())
}

async fn save_to_oo7(keyring: &oo7::Keyring, api_key: &ApiKey) -> Result<(), KeyringError> {
    let attrs = gemini_attributes();
    save_secret_text_to_oo7(keyring, GEMINI_API_KEY_LABEL, &attrs, api_key.expose()).await
}

async fn delete_from_oo7(keyring: &oo7::Keyring) -> Result<bool, KeyringError> {
    let attrs = gemini_attributes();
    delete_secret_from_oo7(keyring, &attrs).await
}

fn classify_oo7_error(operation: &'static str, err: &oo7::Error) -> KeyringError {
    match err {
        oo7::Error::DBus(dbus_err) => classify_dbus_error(operation, dbus_err),
        oo7::Error::File(file_err) => classify_file_error(operation, file_err),
    }
}

fn classify_dbus_error(operation: &'static str, err: &oo7::dbus::Error) -> KeyringError {
    match err {
        oo7::dbus::Error::Dismissed => KeyringError::Dismissed,
        oo7::dbus::Error::Service(oo7::dbus::ServiceError::IsLocked(reason)) => {
            KeyringError::Locked {
                reason: reason.clone(),
            }
        }
        oo7::dbus::Error::ZBus(_) | oo7::dbus::Error::IO(_) | oo7::dbus::Error::NotFound(_) => {
            KeyringError::Unavailable {
                reason: err.to_string(),
            }
        }
        _ => KeyringError::Backend {
            operation,
            reason: err.to_string(),
        },
    }
}

fn classify_file_error(operation: &'static str, err: &oo7::file::Error) -> KeyringError {
    match err {
        oo7::file::Error::Locked => KeyringError::Locked {
            reason: err.to_string(),
        },
        oo7::file::Error::Portal(_) | oo7::file::Error::Io(_) => KeyringError::Unavailable {
            reason: err.to_string(),
        },
        _ => KeyringError::Backend {
            operation,
            reason: err.to_string(),
        },
    }
}

/// Liest den aktuellen `GEMINI_API_KEY`-Wert aus der Prozessumgebung.
#[must_use]
pub fn read_env_api_key() -> Option<String> {
    std::env::var(GEMINI_API_KEY_ENV).ok()
}

/// Fragt die passive Verfügbarkeit des Keyrings ab, ohne einen Entsperr-Dialog auszulösen.
pub async fn probe_keyring_availability(store: &dyn ApiKeyStore) -> KeyringAvailability {
    match store.has_gemini_api_key().await {
        Ok(true) => KeyringAvailability::Stored,
        Ok(false) => KeyringAvailability::Empty,
        Err(KeyringError::Locked { .. }) => KeyringAvailability::Locked,
        Err(KeyringError::Unavailable { reason }) => KeyringAvailability::Unavailable(reason),
        Err(err) => KeyringAvailability::Unavailable(err.to_string()),
    }
}

/// Löst den effektiven Gemini-API-Key mit Priorität `GEMINI_API_KEY` > Sitzungsfeld > Keyring auf.
///
/// Ist `env_key` oder `session_key` nicht leer, wird `store` überhaupt nicht kontaktiert.
pub async fn resolve_gemini_api_key(
    env_key: Option<&str>,
    session_key: Option<&str>,
    store: &dyn ApiKeyStore,
) -> Result<ResolvedApiKey, ApiKeyResolutionError> {
    if let Some(raw) = non_empty_trimmed(env_key) {
        let api_key =
            ApiKey::new(raw).map_err(|source| ApiKeyResolutionError::Invalid { source })?;
        return Ok(ResolvedApiKey {
            api_key,
            source: ApiKeySource::Environment,
        });
    }
    if let Some(raw) = non_empty_trimmed(session_key) {
        let api_key =
            ApiKey::new(raw).map_err(|source| ApiKeyResolutionError::Invalid { source })?;
        return Ok(ResolvedApiKey {
            api_key,
            source: ApiKeySource::Session,
        });
    }
    resolve_from_store(store).await
}

async fn resolve_from_store(
    store: &dyn ApiKeyStore,
) -> Result<ResolvedApiKey, ApiKeyResolutionError> {
    match store.load_gemini_api_key().await {
        Ok(Some(api_key)) => Ok(ResolvedApiKey {
            api_key,
            source: ApiKeySource::Keyring,
        }),
        Ok(None) => Err(ApiKeyResolutionError::Missing { keyring_note: None }),
        Err(KeyringError::Unavailable { reason }) => {
            debug!(%reason, "System-Keyring nicht verfügbar; Fallback-Fehlermeldung erzeugt");
            Err(ApiKeyResolutionError::Missing {
                keyring_note: Some(reason),
            })
        }
        Err(err) => Err(ApiKeyResolutionError::Keyring(err)),
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.trim().is_empty())
}

/// Simulierter Fehlerzustand für [`InMemoryApiKeyStore`] in Tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimulatedKeyringFailure {
    /// Simuliert [`KeyringError::Unavailable`].
    Unavailable(String),
    /// Simuliert [`KeyringError::Locked`].
    Locked(String),
    /// Simuliert [`KeyringError::Dismissed`].
    Dismissed,
    /// Simuliert [`KeyringError::InvalidSecret`].
    InvalidSecret(String),
}

impl SimulatedKeyringFailure {
    fn to_error(&self) -> KeyringError {
        match self {
            Self::Unavailable(reason) => KeyringError::Unavailable {
                reason: reason.clone(),
            },
            Self::Locked(reason) => KeyringError::Locked {
                reason: reason.clone(),
            },
            Self::Dismissed => KeyringError::Dismissed,
            Self::InvalidSecret(reason) => KeyringError::InvalidSecret {
                reason: reason.clone(),
            },
        }
    }
}

#[derive(Default)]
struct InMemoryState {
    key: Option<ApiKey>,
    failure: Option<SimulatedKeyringFailure>,
}

/// Thread-sicherer In-Memory-Store für deterministische Unit- und Integrationstests.
pub struct InMemoryApiKeyStore {
    state: Mutex<InMemoryState>,
    access_count: AtomicUsize,
}

impl fmt::Debug for InMemoryApiKeyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key_repr = if guard.key.is_some() {
            REDACTED_MARKER
        } else {
            "<empty>"
        };
        f.debug_struct("InMemoryApiKeyStore")
            .field("key", &key_repr)
            .field("failure", &guard.failure)
            .field("access_count", &self.access_count.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for InMemoryApiKeyStore {
    fn default() -> Self {
        Self::empty()
    }
}

impl InMemoryApiKeyStore {
    /// Erzeugt einen leeren In-Memory-Store.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            state: Mutex::new(InMemoryState::default()),
            access_count: AtomicUsize::new(0),
        }
    }

    /// Erzeugt einen Store mit vorbelegtem API-Schlüssel.
    #[must_use]
    pub fn with_key(api_key: ApiKey) -> Self {
        Self {
            state: Mutex::new(InMemoryState {
                key: Some(api_key),
                failure: None,
            }),
            access_count: AtomicUsize::new(0),
        }
    }

    /// Erzeugt einen Store, der bei jedem Zugriff den angegebenen Fehler liefert.
    #[must_use]
    pub fn failing(failure: SimulatedKeyringFailure) -> Self {
        Self {
            state: Mutex::new(InMemoryState {
                key: None,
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

    /// Prüft, ob aktuell ein Schlüssel im Speicher liegt.
    #[must_use]
    pub fn has_key_cached(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.key.is_some()
    }
}

#[async_trait::async_trait]
impl ApiKeyStore for InMemoryApiKeyStore {
    async fn load_gemini_api_key(&self) -> Result<Option<ApiKey>, KeyringError> {
        self.access_count.fetch_add(1, Ordering::Relaxed);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &guard.failure {
            return Err(failure.to_error());
        }
        Ok(guard.key.clone())
    }

    async fn has_gemini_api_key(&self) -> Result<bool, KeyringError> {
        self.access_count.fetch_add(1, Ordering::Relaxed);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &guard.failure {
            return Err(failure.to_error());
        }
        Ok(guard.key.is_some())
    }

    async fn save_gemini_api_key(&self, api_key: &ApiKey) -> Result<(), KeyringError> {
        self.access_count.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &guard.failure {
            return Err(failure.to_error());
        }
        guard.key = Some(api_key.clone());
        Ok(())
    }

    async fn delete_gemini_api_key(&self) -> Result<bool, KeyringError> {
        self.access_count.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &guard.failure {
            return Err(failure.to_error());
        }
        Ok(guard.key.take().is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn open_temp_file_keyring(dir: &std::path::Path) -> oo7::Keyring {
        let path = dir.join("default.keyring");
        let secret = oo7::Secret::text("test-keyring-master-secret");
        oo7::Keyring::sandboxed_with_path(&path, secret)
            .await
            .expect("load temp file keyring")
    }

    #[tokio::test]
    async fn resolve_respects_priority_and_skips_store_when_overridden() {
        let failing_store =
            InMemoryApiKeyStore::failing(SimulatedKeyringFailure::Locked("gesperrt".to_owned()));

        let from_env = resolve_gemini_api_key(Some("env-key"), Some("session-key"), &failing_store)
            .await
            .expect("env wins");
        assert_eq!(from_env.source, ApiKeySource::Environment);
        assert_eq!(from_env.api_key.expose(), "env-key");
        assert_eq!(failing_store.access_count(), 0);

        let from_session = resolve_gemini_api_key(Some("  "), Some("session-key"), &failing_store)
            .await
            .expect("session wins over keyring");
        assert_eq!(from_session.source, ApiKeySource::Session);
        assert_eq!(from_session.api_key.expose(), "session-key");
        assert_eq!(failing_store.access_count(), 0);

        let keyring_store =
            InMemoryApiKeyStore::with_key(ApiKey::new("keyring-key").expect("valid key"));
        let from_keyring = resolve_gemini_api_key(None, Some(""), &keyring_store)
            .await
            .expect("keyring fallback");
        assert_eq!(from_keyring.source, ApiKeySource::Keyring);
        assert_eq!(from_keyring.api_key.expose(), "keyring-key");
        assert_eq!(keyring_store.access_count(), 1);
    }

    #[tokio::test]
    async fn resolve_reports_clear_errors_for_missing_unavailable_locked_dismissed_and_invalid() {
        let empty = InMemoryApiKeyStore::empty();
        let err = resolve_gemini_api_key(None, None, &empty)
            .await
            .expect_err("missing key");
        assert!(matches!(
            err,
            ApiKeyResolutionError::Missing { keyring_note: None }
        ));
        assert!(err.to_string().contains(GEMINI_API_KEY_ENV));

        let unavailable = InMemoryApiKeyStore::failing(SimulatedKeyringFailure::Unavailable(
            "kein D-Bus".to_owned(),
        ));
        let err = resolve_gemini_api_key(None, None, &unavailable)
            .await
            .expect_err("unavailable falls back to Missing");
        assert!(matches!(
            err,
            ApiKeyResolutionError::Missing {
                keyring_note: Some(_)
            }
        ));
        assert!(err.to_string().contains("kein D-Bus"));

        let locked =
            InMemoryApiKeyStore::failing(SimulatedKeyringFailure::Locked("gesperrt".to_owned()));
        assert!(matches!(
            resolve_gemini_api_key(None, None, &locked).await,
            Err(ApiKeyResolutionError::Keyring(KeyringError::Locked { .. }))
        ));

        let dismissed = InMemoryApiKeyStore::failing(SimulatedKeyringFailure::Dismissed);
        assert!(matches!(
            resolve_gemini_api_key(None, None, &dismissed).await,
            Err(ApiKeyResolutionError::Keyring(KeyringError::Dismissed))
        ));

        let invalid = resolve_gemini_api_key(Some("bad\nkey"), None, &empty)
            .await
            .expect_err("control char rejected");
        assert!(matches!(invalid, ApiKeyResolutionError::Invalid { .. }));
        assert!(!invalid.to_string().contains("bad\nkey"));
    }

    #[test]
    fn debug_output_redacts_secrets_for_resolved_key_and_in_memory_store() {
        let secret_text = "gm-super-secret-value-42";
        let key = ApiKey::new(secret_text).expect("valid key");
        let resolved = ResolvedApiKey {
            api_key: key.clone(),
            source: ApiKeySource::Keyring,
        };
        let resolved_dbg = format!("{resolved:?}");
        assert!(!resolved_dbg.contains(secret_text));
        assert!(resolved_dbg.contains(REDACTED_MARKER));

        let store = InMemoryApiKeyStore::with_key(key);
        let store_dbg = format!("{store:?}");
        assert!(!store_dbg.contains(secret_text));
        assert!(store_dbg.contains(REDACTED_MARKER));
    }

    #[tokio::test]
    async fn probe_keyring_availability_maps_all_states() {
        assert_eq!(
            probe_keyring_availability(&InMemoryApiKeyStore::empty()).await,
            KeyringAvailability::Empty
        );
        assert_eq!(
            probe_keyring_availability(&InMemoryApiKeyStore::with_key(
                ApiKey::new("k").expect("key")
            ))
            .await,
            KeyringAvailability::Stored
        );
        assert_eq!(
            probe_keyring_availability(&InMemoryApiKeyStore::failing(
                SimulatedKeyringFailure::Locked("locked".to_owned())
            ))
            .await,
            KeyringAvailability::Locked
        );
        assert!(matches!(
            probe_keyring_availability(&InMemoryApiKeyStore::failing(
                SimulatedKeyringFailure::Unavailable("offline".to_owned())
            ))
            .await,
            KeyringAvailability::Unavailable(msg) if msg.contains("offline")
        ));
    }

    #[tokio::test]
    async fn oo7_file_keyring_roundtrip_replace_delete_and_invalid_secret() {
        let dir = tempfile::tempdir().expect("tempdir");
        let keyring = open_temp_file_keyring(dir.path()).await;

        assert!(!has_in_oo7(&keyring).await.expect("initial has"));
        assert!(
            load_from_oo7(&keyring)
                .await
                .expect("initial load")
                .is_none()
        );
        assert!(!delete_from_oo7(&keyring).await.expect("initial delete"));

        let key1 = ApiKey::new("gm-first-key").expect("key1");
        save_to_oo7(&keyring, &key1).await.expect("save key1");
        assert!(has_in_oo7(&keyring).await.expect("has after save"));
        assert_eq!(
            load_from_oo7(&keyring)
                .await
                .expect("load key1")
                .expect("present")
                .expose(),
            "gm-first-key"
        );

        let key2 = ApiKey::new("gm-second-key").expect("key2");
        save_to_oo7(&keyring, &key2).await.expect("replace key2");
        assert_eq!(
            load_from_oo7(&keyring)
                .await
                .expect("load key2")
                .expect("present")
                .expose(),
            "gm-second-key"
        );

        assert!(delete_from_oo7(&keyring).await.expect("delete key2"));
        assert!(!has_in_oo7(&keyring).await.expect("has after delete"));
        assert!(
            load_from_oo7(&keyring)
                .await
                .expect("load after delete")
                .is_none()
        );

        // Ungültiges non-UTF-8-Blob direkt über oo7 einfügen.
        let attrs = gemini_attributes();
        keyring
            .create_item(
                GEMINI_API_KEY_LABEL,
                &attrs.as_slice(),
                oo7::Secret::blob([0xff_u8, 0xfe_u8]),
                true,
            )
            .await
            .expect("insert invalid blob");
        assert!(matches!(
            load_from_oo7(&keyring).await,
            Err(KeyringError::InvalidSecret { .. })
        ));

        // Leerer Text wird ebenfalls als InvalidSecret abgewiesen.
        keyring
            .create_item(
                GEMINI_API_KEY_LABEL,
                &attrs.as_slice(),
                oo7::Secret::text("   "),
                true,
            )
            .await
            .expect("insert blank text");
        assert!(matches!(
            load_from_oo7(&keyring).await,
            Err(KeyringError::InvalidSecret { .. })
        ));
    }

    #[tokio::test]
    async fn gemini_and_google_oauth_entries_coexist_independently_in_oo7() {
        let dir = tempfile::tempdir().expect("tempdir");
        let keyring = open_temp_file_keyring(dir.path()).await;
        let oauth_attrs = google_oauth_attributes();

        let key = ApiKey::new("gm-coexist-key").expect("key");
        save_to_oo7(&keyring, &key).await.expect("save gemini");
        save_secret_text_to_oo7(&keyring, GOOGLE_OAUTH_LABEL, &oauth_attrs, "{\"ok\":true}")
            .await
            .expect("save oauth");

        assert!(has_in_oo7(&keyring).await.expect("has gemini"));
        assert!(
            has_secret_in_oo7(&keyring, &oauth_attrs)
                .await
                .expect("has oauth")
        );

        assert!(
            delete_secret_from_oo7(&keyring, &oauth_attrs)
                .await
                .expect("delete oauth")
        );
        assert!(has_in_oo7(&keyring).await.expect("gemini intact"));
        assert!(
            !has_secret_in_oo7(&keyring, &oauth_attrs)
                .await
                .expect("oauth removed")
        );
        assert_eq!(
            load_from_oo7(&keyring)
                .await
                .expect("load gemini")
                .expect("present")
                .expose(),
            "gm-coexist-key"
        );
    }

    #[test]
    fn api_key_source_labels_and_error_classification_are_clear() {
        assert_eq!(ApiKeySource::Keyring.label(), "System-Keyring");
        assert_eq!(
            ApiKeySource::Environment.label(),
            "GEMINI_API_KEY (Umgebungsvariable)"
        );
        assert!(matches!(
            classify_dbus_error("Lesen", &oo7::dbus::Error::Dismissed),
            KeyringError::Dismissed
        ));
        assert!(matches!(
            classify_dbus_error(
                "Lesen",
                &oo7::dbus::Error::Service(oo7::dbus::ServiceError::IsLocked("locked".to_owned()))
            ),
            KeyringError::Locked { .. }
        ));
        assert!(matches!(
            classify_dbus_error("Öffnen", &oo7::dbus::Error::NotFound("default".to_owned())),
            KeyringError::Unavailable { .. }
        ));
        assert!(matches!(
            classify_file_error(
                "Öffnen",
                &oo7::file::Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
            ),
            KeyringError::Unavailable { .. }
        ));
        assert!(matches!(
            classify_file_error("Lesen", &oo7::file::Error::Locked),
            KeyringError::Locked { .. }
        ));
        assert!(matches!(
            classify_file_error("Lesen", &oo7::file::Error::IncorrectSecret),
            KeyringError::Backend { .. }
        ));
    }
}

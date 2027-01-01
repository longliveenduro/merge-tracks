//! Headless-testbarer Zustand und Formatierungshelfer für Google-Docs-OAuth2 in der GUI.
//!
//! Sämtliche Typen in diesem Modul enthalten **keine** Klartext-Secrets:
//! Client-Secrets, Access-Tokens, Refresh-Tokens und Autorisierungscodes verbleiben
//! ausschließlich im System-Keyring bzw. kurzzeitig im Worker. Die temporäre
//! Login-URL (mit CSRF-`state`) wird in `Debug`-Ausgaben redigiert.

use std::fmt;
use std::path::PathBuf;

use merge_tracks_core::{
    GoogleOAuthError, GoogleOAuthScope, GoogleOAuthTokenSummary, KeyringAvailability, KeyringError,
    read_env_google_oauth_client_credentials,
};

const REDACTED_MARKER: &str = "[REDACTED]";

/// Temporäre Google-Autorisierungs-URL (redigierte `Debug`-Ausgabe wegen `state`-Parameter).
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthLoginUrl(String);

impl OAuthLoginUrl {
    /// Kapselt eine vom lokalen Loopback-Flow erzeugte Login-URL.
    #[must_use]
    pub fn new(url: String) -> Self {
        Self(url)
    }

    /// Liefert die URL zum Öffnen im Browser oder Kopieren durch den Benutzer.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for OAuthLoginUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OAuthLoginUrl")
            .field(&REDACTED_MARKER)
            .finish()
    }
}

/// Quelle der Google-OAuth2-Client-Credentials für eine Anmeldung aus der GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoogleOAuthLoginSource {
    /// Vom Benutzer gewählte Desktop-App-JSON (`client_secret_*.json`).
    CredentialsFile(PathBuf),
    /// Re-Login ohne Dateiauswahl über gespeicherte Keyring-Credentials oder Umgebungsvariablen.
    StoredOrEnv,
}

/// Abgeleiteter Anzeigestatus für die Google-Docs-OAuth2-Sektion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleOAuthViewStatus {
    /// Passiver Keyring-Status wird beim Start noch geprüft.
    Checking,
    /// Kein OAuth2-Eintrag im System-Keyring gespeichert.
    LoggedOut,
    /// Gültige oder automatisch erneuerbare Anmeldung im Keyring vorhanden.
    LoggedIn,
    /// Eintrag vorhanden, aber beschädigt oder abgelaufen ohne Refresh-Token.
    LoggedInNeedsRelogin,
    /// System-Keyring ist gesperrt (passiv erkannt, kein automatischer Entsperr-Dialog).
    KeyringLocked,
    /// System-Keyring ist in dieser Umgebung nicht verfügbar.
    KeyringUnavailable,
    /// Ein interaktiver Loopback-Login läuft gerade.
    LoggingIn,
    /// Ein Widerruf bzw. das Entfernen aus dem Keyring läuft gerade.
    LoggingOut,
}

/// Zustand eines laufenden Loopback-Anmeldevorgangs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveOAuthLogin {
    /// Eindeutige Anfrage-ID zum Verwerfen verspäteter Worker-Antworten.
    pub request_id: u64,
    /// Erzeugte Autorisierungs-URL (sobald der Loopback-Port gebunden ist).
    pub auth_url: Option<OAuthLoginUrl>,
    /// Optionale Fehlermeldung, falls der Browser nicht automatisch geöffnet werden konnte.
    pub browser_launch_error: Option<String>,
}

/// Geheimnisfreies GUI-Zustandsmodell für die Google-Docs-OAuth2-Verwaltung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleOAuthState {
    /// Passiver Keyring-Status (`None` während der initialen Prüfung).
    pub availability: Option<KeyringAvailability>,
    /// Maskierte Token-Zusammenfassung (nur wenn Keyring entsperrt und lesbar ist).
    pub summary: Option<GoogleOAuthTokenSummary>,
    /// Fehlerhinweis, falls der gespeicherte Keyring-Eintrag beschädigt ist.
    pub corrupt_note: Option<String>,
    /// Maskierte Client-ID aus `MERGE_TRACKS_GOOGLE_CLIENT_ID` (niemals Secret).
    pub env_masked_client_id: Option<String>,
    /// Aktiver Loopback-Login-Vorgang.
    pub active_login: Option<ActiveOAuthLogin>,
    /// `true`, während Abmeldung/Widerruf im Worker läuft.
    pub logout_in_progress: bool,
    /// Für den nächsten Login bzw. Re-Login ausgewählter OAuth2-Scope.
    pub selected_scope: GoogleOAuthScope,
    scope_user_modified: bool,
    next_request_id: u64,
}

impl GoogleOAuthState {
    /// Erzeugt den Anfangszustand mit optional erkannter maskierter Env-Client-ID.
    #[must_use]
    pub fn new(env_masked_client_id: Option<String>) -> Self {
        Self {
            availability: None,
            summary: None,
            corrupt_note: None,
            env_masked_client_id,
            active_login: None,
            logout_in_progress: false,
            selected_scope: GoogleOAuthScope::DriveReadonly,
            scope_user_modified: false,
            next_request_id: 1,
        }
    }

    /// Aktualisiert den vom Benutzer ausgewählten OAuth2-Scope für den nächsten Login.
    pub fn select_scope(&mut self, scope: GoogleOAuthScope) {
        if self.selected_scope != scope {
            self.selected_scope = scope;
            self.scope_user_modified = true;
        }
    }

    /// Liefert den aktuell im Keyring gespeicherten API-Scope (sofern bekannt).
    #[must_use]
    pub fn active_token_scope(&self) -> Option<GoogleOAuthScope> {
        self.summary
            .as_ref()
            .and_then(|s| GoogleOAuthScope::detect_from_granted_scopes(&s.scope))
    }

    /// Gibt `true` zurück, wenn der ausgewählte Scope vom gespeicherten Token abweicht.
    #[must_use]
    pub fn has_pending_scope_change(&self) -> bool {
        self.active_token_scope()
            .is_some_and(|active| active != self.selected_scope)
    }

    /// Liefert den Dropdown-Index für den ausgewählten Scope.
    #[must_use]
    pub const fn selected_scope_index(&self) -> u32 {
        match self.selected_scope {
            GoogleOAuthScope::DriveReadonly => 0,
            GoogleOAuthScope::DocumentsReadonly => 1,
        }
    }

    /// Wandelt einen Dropdown-Index in den entsprechenden [`GoogleOAuthScope`] um.
    #[must_use]
    pub const fn scope_from_index(idx: u32) -> GoogleOAuthScope {
        match idx {
            1 => GoogleOAuthScope::DocumentsReadonly,
            _ => GoogleOAuthScope::DriveReadonly,
        }
    }

    /// Liefert die erklärende Unterzeile für die Scope-Auswahl.
    #[must_use]
    pub fn scope_subtitle(&self) -> String {
        if self.has_pending_scope_change() {
            return format!(
                "Gewechselt auf {} – bitte „Erneut anmelden“ klicken, um den Scope zu übernehmen",
                self.selected_scope.short_name()
            );
        }
        match self.selected_scope {
            GoogleOAuthScope::DriveReadonly => {
                "Google Drive Export-API (Standard, exakter Klartext-Export bis 10 MB)".to_owned()
            }
            GoogleOAuthScope::DocumentsReadonly => {
                "Google Docs API v1 (datensparsamer, Multi-Tab & Dokumente > 10 MB)".to_owned()
            }
        }
    }

    /// Gibt `true` zurück, während Login oder Logout laufen.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.active_login.is_some() || self.logout_in_progress
    }

    /// Gibt `true` zurück, während auf die Browser-Anmeldung gewartet wird.
    #[must_use]
    pub fn is_logging_in(&self) -> bool {
        self.active_login.is_some()
    }

    /// Liefert die Anfrage-ID eines laufenden Logins.
    #[must_use]
    pub fn active_login_request_id(&self) -> Option<u64> {
        self.active_login.as_ref().map(|login| login.request_id)
    }

    /// Liefert die aktuelle Login-URL, falls der Loopback-Empfänger bereits bereit ist.
    #[must_use]
    pub fn active_auth_url(&self) -> Option<&str> {
        self.active_login
            .as_ref()
            .and_then(|login| login.auth_url.as_ref())
            .map(OAuthLoginUrl::as_str)
    }

    /// Liefert den Fehlertext, falls der Browser-Start über das Portal fehlschlug.
    #[must_use]
    pub fn browser_launch_error(&self) -> Option<&str> {
        self.active_login
            .as_ref()
            .and_then(|login| login.browser_launch_error.as_deref())
    }

    /// Gibt an, ob ein Login gestartet werden darf.
    #[must_use]
    pub fn can_start_login(&self, pipeline_busy: bool) -> bool {
        !pipeline_busy
            && !self.is_busy()
            && !matches!(
                self.availability,
                None | Some(KeyringAvailability::Unavailable(_))
            )
    }

    /// Gibt an, ob ein Re-Login ohne erneute Dateiauswahl möglich ist.
    #[must_use]
    pub fn can_relogin_without_file(&self) -> bool {
        let stored_usable = matches!(self.availability, Some(KeyringAvailability::Stored))
            && self.corrupt_note.is_none();
        stored_usable || self.env_masked_client_id.is_some()
    }

    /// Gibt an, ob der Abmelden-Button aktiv sein darf.
    #[must_use]
    pub fn can_logout(&self, pipeline_busy: bool) -> bool {
        !pipeline_busy
            && !self.is_busy()
            && matches!(self.availability, Some(KeyringAvailability::Stored))
    }

    /// Gibt an, ob der Entsperren-Button bei gesperrtem Keyring sichtbar und aktiv ist.
    #[must_use]
    pub fn can_unlock(&self, pipeline_busy: bool) -> bool {
        !pipeline_busy
            && !self.is_busy()
            && matches!(self.availability, Some(KeyringAvailability::Locked))
    }

    /// Startet einen neuen Login-Versuch und vergibt eine eindeutige Anfrage-ID.
    pub fn begin_login(&mut self) -> u64 {
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.active_login = Some(ActiveOAuthLogin {
            request_id,
            auth_url: None,
            browser_launch_error: None,
        });
        request_id
    }

    /// Speichert die Login-URL zum aktiven Vorgang (ignoriert veraltete IDs).
    pub fn set_auth_url(&mut self, request_id: u64, url: OAuthLoginUrl) -> bool {
        let Some(login) = self.active_login.as_mut() else {
            return false;
        };
        if login.request_id != request_id {
            return false;
        }
        login.auth_url = Some(url);
        true
    }

    /// Speichert einen Browser-Startfehler zum aktiven Vorgang (ignoriert veraltete IDs).
    pub fn set_browser_launch_error(&mut self, request_id: u64, detail: String) -> bool {
        let Some(login) = self.active_login.as_mut() else {
            return false;
        };
        if login.request_id != request_id {
            return false;
        }
        login.browser_launch_error = Some(detail);
        true
    }

    /// Übernimmt einen erfolgreich abgeschlossenen Login (ignoriert veraltete IDs).
    pub fn finish_login_success(
        &mut self,
        request_id: u64,
        summary: GoogleOAuthTokenSummary,
    ) -> bool {
        if self.active_login_request_id() != Some(request_id) {
            return false;
        }
        self.active_login = None;
        self.corrupt_note = None;
        self.availability = Some(KeyringAvailability::Stored);
        if let Some(detected) = GoogleOAuthScope::detect_from_granted_scopes(&summary.scope) {
            self.selected_scope = detected;
        }
        self.scope_user_modified = false;
        self.summary = Some(summary);
        true
    }

    /// Schließt einen abgebrochenen Login ab (ignoriert veraltete IDs).
    pub fn finish_login_cancelled(&mut self, request_id: u64) -> bool {
        if self.active_login_request_id() != Some(request_id) {
            return false;
        }
        self.active_login = None;
        true
    }

    /// Schließt einen fehlgeschlagenen Login ab und aktualisiert ggf. die Keyring-Verfügbarkeit.
    pub fn finish_login_failed(
        &mut self,
        request_id: Option<u64>,
        availability: Option<KeyringAvailability>,
    ) -> bool {
        if let Some(id) = request_id
            && self.active_login_request_id() != Some(id)
        {
            return false;
        }
        self.active_login = None;
        if let Some(updated) = availability {
            self.availability = Some(updated);
        }
        true
    }

    /// Markiert den Start einer laufenden Abmeldung.
    pub fn begin_logout(&mut self) {
        self.logout_in_progress = true;
    }

    /// Schließt eine erfolgreiche Abmeldung ab.
    pub fn finish_logout_success(&mut self) {
        self.logout_in_progress = false;
        self.availability = Some(KeyringAvailability::Empty);
        self.summary = None;
        self.corrupt_note = None;
        self.scope_user_modified = false;
    }

    /// Schließt eine fehlgeschlagene Abmeldung ab und aktualisiert ggf. die Keyring-Verfügbarkeit.
    pub fn finish_logout_failed(&mut self, availability: Option<KeyringAvailability>) {
        self.logout_in_progress = false;
        if let Some(updated) = availability {
            self.availability = Some(updated);
        }
    }

    /// Übernimmt das Ergebnis einer passiven Prüfung oder eines expliziten Entsperrens.
    pub fn apply_checked(
        &mut self,
        availability: KeyringAvailability,
        summary: Option<GoogleOAuthTokenSummary>,
        corrupt_note: Option<String>,
    ) {
        if !self.scope_user_modified
            && let Some(detected) = summary
                .as_ref()
                .and_then(|s| GoogleOAuthScope::detect_from_granted_scopes(&s.scope))
        {
            self.selected_scope = detected;
        }
        self.availability = Some(availability);
        self.summary = summary;
        self.corrupt_note = corrupt_note;
    }

    /// Leitet den aktuellen UI-Zustand ab.
    #[must_use]
    pub fn view_status(&self) -> GoogleOAuthViewStatus {
        if self.active_login.is_some() {
            return GoogleOAuthViewStatus::LoggingIn;
        }
        if self.logout_in_progress {
            return GoogleOAuthViewStatus::LoggingOut;
        }
        self.availability_view_status()
    }

    fn availability_view_status(&self) -> GoogleOAuthViewStatus {
        match self.availability {
            None => GoogleOAuthViewStatus::Checking,
            Some(KeyringAvailability::Empty) => GoogleOAuthViewStatus::LoggedOut,
            Some(KeyringAvailability::Locked) => GoogleOAuthViewStatus::KeyringLocked,
            Some(KeyringAvailability::Unavailable(_)) => GoogleOAuthViewStatus::KeyringUnavailable,
            Some(KeyringAvailability::Stored) => self.stored_view_status(),
        }
    }

    fn stored_view_status(&self) -> GoogleOAuthViewStatus {
        let expired_no_refresh = self
            .summary
            .as_ref()
            .is_some_and(|s| !s.access_token_valid && !s.has_refresh_token);
        if self.corrupt_note.is_some() || expired_no_refresh {
            GoogleOAuthViewStatus::LoggedInNeedsRelogin
        } else {
            GoogleOAuthViewStatus::LoggedIn
        }
    }

    /// Liefert die deutsche Statuszeile für die UI.
    #[must_use]
    pub fn status_subtitle(&self) -> String {
        match self.view_status() {
            GoogleOAuthViewStatus::Checking => "Prüfe System-Keyring (passiv)…".to_owned(),
            GoogleOAuthViewStatus::LoggingIn => {
                "Anmeldung läuft – bitte im Browser bestätigen…".to_owned()
            }
            GoogleOAuthViewStatus::LoggingOut => {
                "Widerrufe Token und entferne Eintrag aus dem Keyring…".to_owned()
            }
            GoogleOAuthViewStatus::LoggedOut => {
                "Nicht angemeldet (öffentliche Google Docs & lokale Dateien weiterhin nutzbar)"
                    .to_owned()
            }
            GoogleOAuthViewStatus::KeyringLocked => {
                "System-Keyring gesperrt (kein automatischer Entsperr-Dialog beim Start)".to_owned()
            }
            GoogleOAuthViewStatus::KeyringUnavailable => self.unavailable_subtitle(),
            GoogleOAuthViewStatus::LoggedIn | GoogleOAuthViewStatus::LoggedInNeedsRelogin => {
                self.stored_subtitle()
            }
        }
    }

    fn unavailable_subtitle(&self) -> String {
        match &self.availability {
            Some(KeyringAvailability::Unavailable(reason)) => {
                format!("System-Keyring nicht verfügbar: {reason}")
            }
            _ => "System-Keyring nicht verfügbar".to_owned(),
        }
    }

    fn stored_subtitle(&self) -> String {
        if let Some(note) = &self.corrupt_note {
            return format!("Gespeicherter Eintrag fehlerhaft ({note}) – bitte neu anmelden");
        }
        match &self.summary {
            Some(summary) => format!("Angemeldet – {}", format_token_status(summary)),
            None => "Im System-Keyring gespeichert".to_owned(),
        }
    }

    /// Liefert die kompakte Detailzeile mit maskierter Client-ID und Scope.
    #[must_use]
    pub fn details_subtitle(&self) -> String {
        if let Some(summary) = &self.summary {
            return format!(
                "Client-ID: {} • Scope: {}",
                summary.masked_client_id,
                format_short_scope(&summary.scope)
            );
        }
        let scope_name = self.selected_scope.short_name();
        if let Some(masked) = &self.env_masked_client_id {
            return format!(
                "Umgebung: {masked} • Scope: {scope_name} • Optional (öffentliche Docs ohne Anmeldung)"
            );
        }
        format!(
            "Scope: {scope_name} • Optional für private Google Docs (Desktop-App client_secret_*.json)"
        )
    }

    /// Liefert das Label des primären Login-Buttons.
    #[must_use]
    pub fn primary_login_label(&self) -> &'static str {
        if matches!(self.availability, Some(KeyringAvailability::Stored))
            && self.corrupt_note.is_none()
        {
            return "Erneut anmelden";
        }
        if self.env_masked_client_id.is_some() {
            "Anmelden"
        } else {
            "Anmelden…"
        }
    }

    /// Liefert den Tooltip des primären Login-Buttons.
    #[must_use]
    pub fn login_tooltip(&self) -> String {
        match &self.availability {
            None => "System-Keyring wird noch geprüft…".to_owned(),
            Some(KeyringAvailability::Unavailable(reason)) => {
                format!("System-Keyring nicht verfügbar: {reason}")
            }
            Some(KeyringAvailability::Stored) if self.corrupt_note.is_none() => {
                "Erneut mit gespeicherter Client-Konfiguration anmelden (ohne Dateiauswahl)"
                    .to_owned()
            }
            _ => "Desktop-App-JSON (client_secret_*.json) wählen und anmelden".to_owned(),
        }
    }
}

/// Kürzt bekannte Google-OAuth2-Scopes für eine kompakte GUI-Darstellung.
#[must_use]
pub fn format_short_scope(scope: &str) -> &str {
    match GoogleOAuthScope::detect_from_granted_scopes(scope) {
        Some(known) => known.short_name(),
        None => scope,
    }
}

/// Beschreibt den aktuellen Zustand von Access- und Refresh-Token auf Deutsch.
#[must_use]
pub fn format_token_status(summary: &GoogleOAuthTokenSummary) -> &'static str {
    match (summary.access_token_valid, summary.has_refresh_token) {
        (true, true) => "Access-Token gültig, Refresh-Token vorhanden",
        (true, false) => "Access-Token gültig, kein Refresh-Token",
        (false, true) => "Access-Token abgelaufen (automatische Erneuerung aktiv)",
        (false, false) => "Access-Token abgelaufen, kein Refresh-Token (Re-Login nötig)",
    }
}

/// Liest ausschließlich die maskierte Client-ID aus der Umgebungsvariable (niemals Secret).
#[must_use]
pub fn read_env_masked_client_id() -> Option<String> {
    read_env_google_oauth_client_credentials()
        .ok()
        .flatten()
        .map(|creds| creds.masked_client_id())
}

/// Konvertiert einen [`GoogleOAuthError`] in Titel, Beschreibung und optionale Keyring-Verfügbarkeit.
#[must_use]
pub fn format_google_oauth_error(
    err: &GoogleOAuthError,
) -> (String, String, Option<KeyringAvailability>) {
    match err {
        GoogleOAuthError::InvalidCredentials { reason } => (
            "Ungültige OAuth2-Konfiguration".to_owned(),
            format!(
                "{reason}\nBitte eine Desktop-App-JSON (`client_secret_*.json`) aus der Google Cloud Console wählen."
            ),
            None,
        ),
        GoogleOAuthError::CredentialsFileRead { .. } => (
            "Credentials-Datei nicht lesbar".to_owned(),
            err.to_string(),
            None,
        ),
        GoogleOAuthError::CallbackTimeout { timeout_secs } => (
            "Google-Anmeldung abgelaufen".to_owned(),
            format!(
                "Nach {timeout_secs} s wurde keine Rückmeldung vom Browser empfangen. \
                 Bitte erneut auf „Anmelden“ klicken und den Vorgang im Browser bestätigen."
            ),
            None,
        ),
        GoogleOAuthError::AuthorizationDenied { .. } => (
            "Google-Anmeldung abgelehnt".to_owned(),
            err.to_string(),
            None,
        ),
        GoogleOAuthError::Keyring(kr_err) => format_keyring_error(kr_err),
        other => format_other_oauth_error(other),
    }
}

fn format_keyring_error(err: &KeyringError) -> (String, String, Option<KeyringAvailability>) {
    let availability = match err {
        KeyringError::Locked { .. } => Some(KeyringAvailability::Locked),
        KeyringError::Unavailable { reason } => {
            Some(KeyringAvailability::Unavailable(reason.clone()))
        }
        KeyringError::Dismissed
        | KeyringError::InvalidSecret { .. }
        | KeyringError::Backend { .. } => None,
    };
    (
        "Keyring-Zugriff fehlgeschlagen".to_owned(),
        err.to_string(),
        availability,
    )
}

fn format_other_oauth_error(
    err: &GoogleOAuthError,
) -> (String, String, Option<KeyringAvailability>) {
    let title = match err {
        GoogleOAuthError::StateMismatch | GoogleOAuthError::MissingAuthorizationCode => {
            "Sicherheitsprüfung fehlgeschlagen"
        }
        GoogleOAuthError::RefreshTokenRevoked | GoogleOAuthError::TokenExpiredNoRefresh => {
            "Erneute Anmeldung erforderlich"
        }
        GoogleOAuthError::LoopbackBind { .. } | GoogleOAuthError::CallbackIo { .. } => {
            "Lokaler Callback-Fehler"
        }
        _ => "Google-OAuth2-Anmeldung fehlgeschlagen",
    };
    (title.to_owned(), err.to_string(), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_tracks_core::{GOOGLE_DOCS_READONLY_SCOPE, GOOGLE_DRIVE_READONLY_SCOPE};

    fn sample_summary(valid: bool, has_refresh: bool) -> GoogleOAuthTokenSummary {
        GoogleOAuthTokenSummary {
            masked_client_id: "1234…apps.googleusercontent.com".to_owned(),
            scope: GOOGLE_DRIVE_READONLY_SCOPE.to_owned(),
            has_refresh_token: has_refresh,
            access_token_valid: valid,
            expires_at_unix: 2_000_000_000,
        }
    }

    #[test]
    fn status_transitions_cover_checking_and_empty() {
        let mut state = GoogleOAuthState::new(None);
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::Checking);
        assert!(!state.can_start_login(false));
        assert!(!state.can_logout(false));
        assert!(!state.can_unlock(false));

        state.apply_checked(KeyringAvailability::Empty, None, None);
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::LoggedOut);
        assert!(state.can_start_login(false));
        assert!(!state.can_start_login(true));
        assert!(!state.can_relogin_without_file());
        assert_eq!(state.primary_login_label(), "Anmelden…");
    }

    #[test]
    fn status_transitions_cover_locked() {
        let mut state = GoogleOAuthState::new(None);
        state.apply_checked(KeyringAvailability::Locked, None, None);
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::KeyringLocked);
        assert!(state.can_unlock(false));
        assert!(!state.can_unlock(true));
        assert!(state.can_start_login(false));
        assert!(state.status_subtitle().contains("kein automatischer"));
    }

    #[test]
    fn status_transitions_cover_unavailable_and_stored() {
        let mut state = GoogleOAuthState::new(None);
        state.apply_checked(
            KeyringAvailability::Unavailable("kein Daemon".to_owned()),
            None,
            None,
        );
        assert_eq!(
            state.view_status(),
            GoogleOAuthViewStatus::KeyringUnavailable
        );
        assert!(!state.can_start_login(false));
        assert!(state.status_subtitle().contains("kein Daemon"));

        state.apply_checked(
            KeyringAvailability::Stored,
            Some(sample_summary(true, true)),
            None,
        );
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::LoggedIn);
        assert!(state.can_start_login(false));
        assert!(state.can_relogin_without_file());
        assert!(state.can_logout(false));
        assert_eq!(state.primary_login_label(), "Erneut anmelden");
        assert!(state.details_subtitle().contains("drive.readonly"));
        assert!(state.status_subtitle().contains("Access-Token gültig"));
    }

    #[test]
    fn stored_needs_relogin_for_corrupt_entry_or_expired_without_refresh() {
        let mut state = GoogleOAuthState::new(Some("env-…apps".to_owned()));
        assert!(state.can_relogin_without_file());
        assert_eq!(state.primary_login_label(), "Anmelden");
        assert!(state.details_subtitle().contains("env-…apps"));

        state.apply_checked(
            KeyringAvailability::Stored,
            Some(sample_summary(false, true)),
            None,
        );
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::LoggedIn);
        assert!(state.status_subtitle().contains("automatische Erneuerung"));

        state.apply_checked(
            KeyringAvailability::Stored,
            Some(sample_summary(false, false)),
            None,
        );
        assert_eq!(
            state.view_status(),
            GoogleOAuthViewStatus::LoggedInNeedsRelogin
        );
        assert!(state.status_subtitle().contains("Re-Login nötig"));

        state.apply_checked(
            KeyringAvailability::Stored,
            None,
            Some("kaputtes JSON".to_owned()),
        );
        assert_eq!(
            state.view_status(),
            GoogleOAuthViewStatus::LoggedInNeedsRelogin
        );
        assert!(state.status_subtitle().contains("kaputtes JSON"));
        assert_eq!(state.primary_login_label(), "Anmelden");
    }

    #[test]
    fn login_lifecycle_ignores_stale_request_ids() {
        let mut state = GoogleOAuthState::new(None);
        state.apply_checked(KeyringAvailability::Empty, None, None);

        let id1 = state.begin_login();
        assert!(state.is_logging_in() && state.is_busy());
        assert!(!state.can_start_login(false));
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::LoggingIn);

        let valid_url = OAuthLoginUrl::new(
            "https://accounts.google.com/o/oauth2/v2/auth?state=topsecret".to_owned(),
        );
        assert!(!state.set_auth_url(999, OAuthLoginUrl::new("https://stale".to_owned())));
        assert!(state.set_auth_url(id1, valid_url));
        assert_eq!(
            state.active_auth_url(),
            Some("https://accounts.google.com/o/oauth2/v2/auth?state=topsecret")
        );

        assert!(!state.set_browser_launch_error(999, "falsch".to_owned()));
        assert!(state.set_browser_launch_error(id1, "xdg-open fehlt".to_owned()));
        assert_eq!(state.browser_launch_error(), Some("xdg-open fehlt"));
        assert!(!state.finish_login_cancelled(999));
        assert!(state.finish_login_cancelled(id1));
        assert!(!state.is_logging_in());
    }

    #[test]
    fn login_completion_failure_and_logout_transitions() {
        let mut state = GoogleOAuthState::new(None);
        state.apply_checked(KeyringAvailability::Empty, None, None);

        let id1 = state.begin_login();
        assert!(!state.finish_login_success(999, sample_summary(true, true)));
        assert!(state.finish_login_success(id1, sample_summary(true, true)));
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::LoggedIn);

        let id2 = state.begin_login();
        assert!(!state.finish_login_failed(Some(id1), Some(KeyringAvailability::Locked)));
        assert!(state.finish_login_failed(
            Some(id2),
            Some(KeyringAvailability::Unavailable("offline".to_owned()))
        ));
        assert_eq!(
            state.view_status(),
            GoogleOAuthViewStatus::KeyringUnavailable
        );

        state.apply_checked(
            KeyringAvailability::Stored,
            Some(sample_summary(true, true)),
            None,
        );
        state.begin_logout();
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::LoggingOut);
        assert!(!state.can_logout(false));
        state.finish_logout_failed(Some(KeyringAvailability::Locked));
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::KeyringLocked);

        state.begin_logout();
        state.finish_logout_success();
        assert_eq!(state.view_status(), GoogleOAuthViewStatus::LoggedOut);
        assert!(state.summary.is_none() && state.corrupt_note.is_none());
    }

    #[test]
    fn debug_output_redacts_oauth_login_url() {
        let secret_url =
            "https://accounts.google.com/o/oauth2/v2/auth?client_id=abc&state=super-secret-csrf";
        let wrapped = OAuthLoginUrl::new(secret_url.to_owned());
        let url_dbg = format!("{wrapped:?}");
        assert!(!url_dbg.contains("super-secret-csrf"));
        assert!(!url_dbg.contains("accounts.google.com"));
        assert!(url_dbg.contains(REDACTED_MARKER));

        let mut state = GoogleOAuthState::new(None);
        let id = state.begin_login();
        assert!(state.set_auth_url(id, wrapped));
        let state_dbg = format!("{state:?}");
        assert!(!state_dbg.contains("super-secret-csrf"));
        assert!(!state_dbg.contains("accounts.google.com"));
        assert!(state_dbg.contains(REDACTED_MARKER));
    }

    #[test]
    fn format_helpers_and_error_mapping_are_clear() {
        assert_eq!(
            format_short_scope(GOOGLE_DRIVE_READONLY_SCOPE),
            "drive.readonly"
        );
        assert_eq!(
            format_short_scope(GOOGLE_DOCS_READONLY_SCOPE),
            "documents.readonly"
        );
        assert_eq!(format_short_scope("custom.scope"), "custom.scope");
        assert!(format_token_status(&sample_summary(true, false)).contains("kein Refresh-Token"));

        let (title, detail, avail) =
            format_google_oauth_error(&GoogleOAuthError::CallbackTimeout { timeout_secs: 60 });
        assert!(title.contains("abgelaufen"));
        assert!(detail.contains("60 s"));
        assert!(avail.is_none());

        let (kr_title, _, kr_avail) =
            format_google_oauth_error(&GoogleOAuthError::Keyring(KeyringError::Unavailable {
                reason: "kein dbus".to_owned(),
            }));
        assert!(kr_title.contains("Keyring"));
        assert_eq!(
            kr_avail,
            Some(KeyringAvailability::Unavailable("kein dbus".to_owned()))
        );

        let (state_title, _, _) = format_google_oauth_error(&GoogleOAuthError::StateMismatch);
        assert!(state_title.contains("Sicherheitsprüfung"));
        let (cred_title, _, _) = format_google_oauth_error(&GoogleOAuthError::InvalidCredentials {
            reason: "typ web".to_owned(),
        });
        assert!(cred_title.contains("Konfiguration"));
    }

    #[test]
    fn scope_selection_syncs_from_stored_token_and_preserves_manual_choice() {
        let mut state = GoogleOAuthState::new(None);
        assert_eq!(state.selected_scope, GoogleOAuthScope::DriveReadonly);
        assert_eq!(state.selected_scope_index(), 0);
        assert!(!state.has_pending_scope_change());

        let docs_summary = GoogleOAuthTokenSummary {
            scope: GOOGLE_DOCS_READONLY_SCOPE.to_owned(),
            ..sample_summary(true, true)
        };
        state.apply_checked(KeyringAvailability::Stored, Some(docs_summary), None);
        assert_eq!(state.selected_scope, GoogleOAuthScope::DocumentsReadonly);
        assert_eq!(state.selected_scope_index(), 1);
        assert!(state.scope_subtitle().contains("Google Docs API v1"));

        state.select_scope(GoogleOAuthScope::DriveReadonly);
        assert!(state.has_pending_scope_change());
        assert!(state.scope_subtitle().contains("Erneut anmelden"));

        // Hintergrund-Check darf manuelle Scope-Auswahl nicht überschreiben.
        let docs_summary_again = GoogleOAuthTokenSummary {
            scope: GOOGLE_DOCS_READONLY_SCOPE.to_owned(),
            ..sample_summary(true, true)
        };
        state.apply_checked(KeyringAvailability::Stored, Some(docs_summary_again), None);
        assert_eq!(state.selected_scope, GoogleOAuthScope::DriveReadonly);
    }

    #[test]
    fn scope_selection_resets_pending_flag_on_login_and_maps_indices() {
        let mut state = GoogleOAuthState::new(None);
        let docs_summary = GoogleOAuthTokenSummary {
            scope: GOOGLE_DOCS_READONLY_SCOPE.to_owned(),
            ..sample_summary(true, true)
        };
        state.apply_checked(KeyringAvailability::Stored, Some(docs_summary), None);
        state.select_scope(GoogleOAuthScope::DriveReadonly);
        assert!(state.has_pending_scope_change());

        let id = state.begin_login();
        assert!(state.finish_login_success(id, sample_summary(true, true)));
        assert!(!state.has_pending_scope_change());
        assert_eq!(state.selected_scope, GoogleOAuthScope::DriveReadonly);
        assert_eq!(
            GoogleOAuthState::scope_from_index(1),
            GoogleOAuthScope::DocumentsReadonly
        );
        assert_eq!(
            GoogleOAuthState::scope_from_index(0),
            GoogleOAuthScope::DriveReadonly
        );
    }
}

//! Transcript-Fetcher (öffentliche Google Docs & lokale Dateien),
//! Prompt-Block-Filter und fehlertoleranter Kapitel-/Offset-Parser.
//!
//! Wandelt Google-Doc-Links in Export-URLs (`.../export?format=txt`) um,
//! lädt lokale `.txt`- und `.md`-Dateien (inkl. BOM-Entfernung und
//! Zeilenenden-Normalisierung), entfernt abgelegte Prompt-Arbeitsblöcke,
//! baut ein kompaktes Inhaltsverzeichnis (`Vorwort`, `Kapitel <N>`,
//! Vor-/Nachspänne sowie Bonus-Abschnitte wie `Freie Gedanken der
//! künstlichen Intelligenz`), berechnet den Track-Offset (`n + offset`)
//! und extrahiert gezielt nur das benötigte Kapitel.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt::{self, Write as _};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, LOCATION};
use reqwest::redirect::Policy;
use reqwest::{Client, Response, StatusCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::{Config, MetadataDefaults};
use crate::google_docs_api::{
    GOOGLE_DOCS_API_JSON_SIZE_FACTOR, extract_text_from_google_docs_json,
};
use crate::google_oauth::{
    GoogleOAuthEndpoints, GoogleOAuthError, GoogleOAuthScope, GoogleOAuthStore, StoredGoogleOAuth,
    build_docs_api_url, build_drive_export_url, is_loopback_host, refresh_access_token,
    resolve_valid_access_token,
};
use crate::keyring::KeyringError;

/// Hostname für Google-Docs-URLs.
pub const GOOGLE_DOCS_HOST: &str = "docs.google.com";

/// Standard-Timeout für HTTP-Abrufe von Google Docs (in Sekunden).
pub const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 30;

/// Standard-Größenlimit für abgerufene oder lokale Transcripts (32 MiB).
pub const DEFAULT_MAX_TRANSCRIPT_BYTES: usize = 32 * 1024 * 1024;

/// Maximale Anzahl erlaubter HTTP-Weiterleitungen beim Google-Doc-Abruf.
pub const DEFAULT_MAX_REDIRECTS: usize = 5;

/// Unterstützte Dateiendungen für lokale Transcript-Dateien (kleingeschrieben).
pub const SUPPORTED_LOCAL_EXTENSIONS: &[&str] = &["txt", "md", "markdown"];

/// Standard-Überschriftenpräfixe für angehängte Bonus-Abschnitte.
pub const DEFAULT_BONUS_HEADINGS: &[&str] = &[
    "Freie Gedanken der künstlichen Intelligenz",
    "Freie Gedanken",
    "Bonusrunde",
    "Bonus",
];

const DEFAULT_USER_AGENT: &str = concat!("merge-tracks/", env!("CARGO_PKG_VERSION"));
const MAX_HEADING_CHARS: usize = 160;
const MAX_SUBTITLE_CHARS: usize = 100;
const MAX_VARIANT_LABEL_CHARS: usize = 80;
const MAX_BONUS_EXTENDED_CHARS: usize = 60;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_API_ERROR_REASON_CHARS: usize = 300;

const FRONT_MATTER_KEYWORDS: &[&str] = &[
    "vorwort",
    "vorrede",
    "einleitung",
    "prolog",
    "vorbemerkung",
    "geleitwort",
    "preface",
    "foreword",
    "introduction",
    "prologue",
];

const DIVISION_KEYWORDS: &[&str] = &[
    "buch",
    "teil",
    "band",
    "abteilung",
    "abtheilung",
    "abschnitt",
    "hauptstück",
    "book",
    "part",
    "volume",
    "section",
];

const ORDINAL_WORDS: &[&str] = &[
    "erstes",
    "erster",
    "erste",
    "zweites",
    "zweiter",
    "zweite",
    "drittes",
    "dritter",
    "dritte",
    "viertes",
    "vierter",
    "vierte",
    "fünftes",
    "fünfter",
    "fünfte",
    "sechstes",
    "sechster",
    "sechste",
    "siebtes",
    "siebter",
    "siebte",
    "siebentes",
    "siebenter",
    "siebente",
    "achtes",
    "achter",
    "achte",
    "neuntes",
    "neunter",
    "neunte",
    "zehntes",
    "zehnter",
    "zehnte",
    "first",
    "second",
    "third",
    "fourth",
    "fifth",
    "sixth",
    "seventh",
    "eighth",
    "ninth",
    "tenth",
];

const NON_TITLE_PREFIXES: &[&str] = &["*", "- ", "•", "<", "Ich:", "Du:", "—", "---"];

const METADATA_INTRO_PREFIXES: &[&str] = &[
    "vereinfachte zusammenfassung",
    "zusammenfassung und freie gedanken",
    "erstellt mit",
    "generiert von",
    "zusammengefasst von",
];

const PART_CHAPTER_SEPARATORS: &[&str] = &[" - ", " – ", " — ", " | ", ": "];

const BACK_MATTER_KEYWORDS: &[&str] = &[
    "nachwort",
    "epilog",
    "schlusswort",
    "anhang",
    "afterword",
    "epilogue",
    "appendix",
];

const CHAPTER_KEYWORDS: &[&str] = &["kapitel", "chapter"];

const COMBINED_HEADING_SEPARATORS: &[&str] = &[" - ", " – ", " — ", " | "];

const LOGIN_REDIRECT_PATH_MARKERS: &[&str] = &["/servicelogin", "/signin", "/accountchooser"];

const LOGIN_HTML_MARKERS: &[&str] = &[
    "accounts.google.com",
    "servicelogin",
    "type=\"password\"",
    "sign in",
    "anmelden",
    "google-konto",
];

/// Fehler beim Laden, Bereinigen oder Parsen eines Transcripts.
#[derive(Debug, thiserror::Error)]
pub enum TranscriptError {
    /// Die angegebene Google-Doc-URL ist ungültig oder verweist nicht auf ein Dokument.
    #[error("Ungültige Google-Doc-URL '{url}': {reason}")]
    InvalidGoogleDocUrl {
        /// Ursprüngliche URL.
        url: String,
        /// Verständliche Begründung.
        reason: String,
    },

    /// Eine HTTP(S)-URL stammt nicht von `docs.google.com`.
    #[error(
        "Nicht unterstützte Transcript-URL '{url}'. Unterstützt werden Google-Docs-Links (`https://docs.google.com/document/d/<DOC_ID>/...`) und lokale .txt-/.md-Dateien."
    )]
    UnsupportedUrl {
        /// Nicht unterstützte URL.
        url: String,
    },

    /// Das Google Doc erfordert eine Anmeldung bzw. ist nicht öffentlich geteilt.
    #[error(
        "Google Doc '{url}' ist nicht öffentlich zugänglich ({reason}). Bitte das Dokument per Link freigeben, für private Google Docs einmalig `merge-tracks google-auth login` ausführen (siehe docs/GOOGLE_OAUTH2.md) oder eine lokale .txt-/.md-Datei verwenden."
    )]
    AuthenticationRequired {
        /// Betroffene URL.
        url: String,
        /// Erkannte Ursache (z. B. HTTP 403 oder Login-Redirect).
        reason: String,
    },

    /// Für den Zugriff auf ein privates Google Doc ist kein System-Keyring verfügbar.
    #[error(
        "Google Doc '{url}' ist privat, aber der System-Keyring für gespeicherte OAuth2-Tokens ist nicht verfügbar ({reason}). Bitte das Dokument per Link freigeben oder eine lokale .txt-/.md-Datei verwenden."
    )]
    OAuthKeyringUnavailable {
        /// Betroffene URL.
        url: String,
        /// Ursache aus dem Keyring-Backend.
        reason: String,
    },

    /// Beim Auflösen oder Erneuern der Google-OAuth2-Anmeldung trat ein Fehler auf.
    #[error("OAuth2-Zugriff für Google Doc '{url}' fehlgeschlagen: {source}")]
    OAuthFailed {
        /// Betroffene URL.
        url: String,
        /// Ursprünglicher OAuth2-/Keyring-Fehler.
        #[source]
        source: GoogleOAuthError,
    },

    /// Das private Google Doc überschreitet das 10-MB-Exportlimit der Drive Export-API.
    #[error(
        "Google Doc '{url}' überschreitet das Exportlimit von 10 MB der Google Drive Export-API (`exportSizeLimitExceeded`). Bitte auf `--scope documents.readonly` wechseln (CLI: `merge-tracks google-auth login --scope documents.readonly` bzw. GUI „Google Docs OAuth2“; siehe docs/GOOGLE_OAUTH2.md) oder das Dokument lokal als .txt herunterladen und per --transcript-file übergeben."
    )]
    DriveExportSizeLimitExceeded {
        /// Betroffene URL.
        url: String,
    },

    /// Die Google Drive Export-API lehnte den Zugriff mit HTTP 403 ab.
    #[error(
        "Google Drive Export-API verweigerte den Zugriff auf '{url}' ({reason}). Bitte prüfen, ob die Google Drive API im Cloud-Projekt aktiviert ist, der Scope `drive.readonly` gewährt wurde und das angemeldete Konto Leserechte besitzt."
    )]
    DriveApiAccessDenied {
        /// Betroffene URL.
        url: String,
        /// Kurze Fehlerbeschreibung (ohne Geheimnisse).
        reason: String,
    },

    /// Die Google Docs API v1 lehnte den Zugriff mit HTTP 403 ab.
    #[error(
        "Google Docs API verweigerte den Zugriff auf '{url}' ({reason}). Bitte prüfen, ob die Google Docs API im Cloud-Projekt aktiviert ist, der Scope `documents.readonly` gewährt wurde und das angemeldete Konto Leserechte besitzt."
    )]
    DocsApiAccessDenied {
        /// Betroffene URL.
        url: String,
        /// Kurze Fehlerbeschreibung (ohne Geheimnisse).
        reason: String,
    },

    /// Die JSON-Antwort der Google Docs API v1 konnte nicht geparst werden.
    #[error("Ungültige JSON-Antwort der Google Docs API für '{url}': {reason}")]
    DocsApiInvalidResponse {
        /// Betroffene URL.
        url: String,
        /// Kurze Fehlerbeschreibung.
        reason: String,
    },

    /// Das Google Doc wurde nicht gefunden (HTTP 404).
    #[error("Google Doc '{url}' wurde nicht gefunden (HTTP 404)")]
    DocumentNotFound {
        /// Abgefragte URL.
        url: String,
    },

    /// Beim HTTP-Request ist ein Netzwerk- oder Transportfehler aufgetreten.
    #[error("HTTP-Fehler beim Abrufen von '{url}': {source}")]
    HttpRequest {
        /// Abgefragte URL.
        url: String,
        /// Ursprünglicher `reqwest`-Fehler.
        #[source]
        source: reqwest::Error,
    },

    /// Der Server antwortete mit einem unerwarteten HTTP-Statuscode.
    #[error("Unerwarteter HTTP-Status {status} beim Abrufen von '{url}'")]
    HttpStatus {
        /// Abgefragte URL.
        url: String,
        /// HTTP-Statuscode.
        status: u16,
    },

    /// Die maximale Anzahl an Weiterleitungen wurde überschritten.
    #[error("Zu viele Weiterleitungen beim Abrufen von '{url}' (Maximum: {max_redirects})")]
    TooManyRedirects {
        /// Ausgangs-URL.
        url: String,
        /// Erlaubte Höchstzahl.
        max_redirects: usize,
    },

    /// Eine Weiterleitung ist unsicher (z. B. HTTPS-Downgrade auf HTTP) oder ungültig.
    #[error("Unsichere oder ungültige Weiterleitung von '{url}' nach '{target}'")]
    UnsafeRedirect {
        /// Ausgangs-URL.
        url: String,
        /// Ziel-URL oder roher `Location`-Wert.
        target: String,
    },

    /// Anstelle eines Klartext-Exports wurde eine HTML-Seite zurückgegeben.
    #[error(
        "Google Doc '{url}' lieferte unerwartetes HTML statt eines Klartext-Exports. Bitte Freigabe prüfen oder das Dokument lokal als .txt/.md speichern."
    )]
    UnexpectedHtmlResponse {
        /// Abgefragte URL.
        url: String,
    },

    /// Das Transcript überschreitet das konfigurierte Größenlimit.
    #[error("Transcript '{source_label}' überschreitet das Größenlimit von {max_bytes} Bytes")]
    TooLarge {
        /// URL oder Dateipfad.
        source_label: String,
        /// Maximale Größe in Bytes.
        max_bytes: usize,
    },

    /// Eine lokale Transcript-Datei existiert nicht.
    #[error("Transcript-Datei '{path}' wurde nicht gefunden")]
    FileNotFound {
        /// Gesuchter Dateipfad.
        path: PathBuf,
    },

    /// Der angegebene lokale Pfad ist keine reguläre Datei.
    #[error("Transcript-Pfad '{path}' ist keine reguläre Datei")]
    NotAFile {
        /// Betroffener Pfad.
        path: PathBuf,
    },

    /// Die Dateiendung der lokalen Transcript-Datei wird nicht unterstützt.
    #[error(
        "Nicht unterstützte Dateiendung '{extension}' für Transcript '{path}' (erlaubt: .txt, .md, .markdown)"
    )]
    UnsupportedFileExtension {
        /// Betroffener Dateipfad.
        path: PathBuf,
        /// Gefundene Dateiendung.
        extension: String,
    },

    /// Eine lokale Transcript-Datei konnte nicht gelesen werden.
    #[error("Transcript-Datei '{path}' konnte nicht gelesen werden: {source}")]
    ReadFile {
        /// Betroffener Dateipfad.
        path: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Der Inhalt des Transcripts ist kein gültiges UTF-8.
    #[error("Transcript '{source_label}' enthält ungültiges UTF-8: {source}")]
    InvalidUtf8 {
        /// URL oder Dateipfad.
        source_label: String,
        /// Ursprünglicher UTF-8-Fehler.
        #[source]
        source: std::str::Utf8Error,
    },

    /// Das Transcript enthält keinen auswertbaren Text.
    #[error("Das Transcript ist leer")]
    EmptyTranscript,

    /// Im Transcript wurde keine Kapitel- oder Abschnittsüberschrift erkannt.
    #[error(
        "Im Transcript wurden keine Kapitel- oder Abschnittsüberschriften (z. B. Vorwort, Kapitel 1) erkannt"
    )]
    NoChaptersFound,
}

/// Warnungen aus dem Transcript-Parsing für den Review-Schritt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum TranscriptWarning {
    /// Ein Kapitel kommt mehrfach mit eigenem Text vor; beide Fassungen bleiben erhalten.
    DuplicateChapter {
        /// Kanonischer Titel des doppelt vorhandenen Abschnitts.
        canonical_title: String,
        /// Optionale Kapitelnummer.
        chapter_number: Option<u32>,
        /// Gesamtanzahl der gefundenen Fassungen.
        occurrences: usize,
    },
    /// Zwei identische Überschriften folgten ohne Inhalt direkt aufeinander und wurden zusammengefasst.
    RepeatedAdjacentHeading {
        /// Betroffene Überschrift.
        heading: String,
    },
    /// In der Nummerierung der Hauptkapitel fehlt mindestens eine Zahl.
    ChapterNumberingGap {
        /// Letztes vorhandenes Kapitel vor der Lücke.
        after_chapter: u32,
        /// Erstes vorhandenes Kapitel nach der Lücke.
        before_chapter: u32,
    },
}

impl fmt::Display for TranscriptWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateChapter {
                canonical_title,
                occurrences,
                ..
            } => write!(
                f,
                "Abschnitt '{canonical_title}' kommt {occurrences}-mal vor; alle Fassungen wurden im Eintrag behalten"
            ),
            Self::RepeatedAdjacentHeading { heading } => {
                write!(
                    f,
                    "Direkt wiederholte Überschrift '{heading}' wurde zusammengefasst"
                )
            }
            Self::ChapterNumberingGap {
                after_chapter,
                before_chapter,
            } => write!(
                f,
                "Lücke in der Kapitel-Nummerierung zwischen Kapitel {after_chapter} und Kapitel {before_chapter}"
            ),
        }
    }
}

/// Optionen für den Abruf entfernter oder lokaler Transcripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOptions {
    /// Timeout für einzelne HTTP-Anfragen.
    pub timeout: Duration,
    /// Maximale erlaubte Größe in Bytes.
    pub max_bytes: usize,
    /// Maximale Anzahl zu verfolgender HTTP-Weiterleitungen.
    pub max_redirects: usize,
    /// `User-Agent`-Header für HTTP-Anfragen.
    pub user_agent: String,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(DEFAULT_HTTP_TIMEOUT_SECS),
            max_bytes: DEFAULT_MAX_TRANSCRIPT_BYTES,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
        }
    }
}

/// Optionen für Prompt-Filterung, Bonus-Abschnitte und Track-Offset-Berechnung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptParseOptions {
    /// Expliziter Track-Offset-Override (`None` = automatisch aus Vorwörtern ableiten).
    pub track_offset_override: Option<u32>,
    /// Überschriftenpräfixe für angehängte Bonus-Abschnitte.
    pub bonus_heading_prefixes: Vec<String>,
    /// Ob abgelegte Prompt-Arbeitsblöcke entfernt werden sollen.
    pub strip_prompt_blocks: bool,
}

impl Default for TranscriptParseOptions {
    fn default() -> Self {
        Self {
            track_offset_override: None,
            bonus_heading_prefixes: DEFAULT_BONUS_HEADINGS
                .iter()
                .map(|heading| (*heading).to_owned())
                .collect(),
            strip_prompt_blocks: true,
        }
    }
}

impl TranscriptParseOptions {
    /// Erzeugt Parser-Optionen aus der Gesamtkonfiguration.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self::from_metadata_defaults(&config.metadata_defaults)
    }

    /// Erzeugt Parser-Optionen aus [`MetadataDefaults`] inkl. optionalem Track-Offset-Override.
    #[must_use]
    pub fn from_metadata_defaults(defaults: &MetadataDefaults) -> Self {
        Self {
            track_offset_override: defaults.resolved_track_offset(),
            ..Self::default()
        }
    }
}

/// Normalisierte Referenz auf ein Google Doc inklusive Klartext-Export-URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GoogleDocRef {
    /// Ursprünglich übergebene Google-Doc-URL.
    pub original_url: String,
    /// Extrahierte Dokument-ID.
    pub doc_id: String,
    /// Abgeleitete Klartext-Export-URL (`.../export?format=txt`).
    pub export_url: String,
}

/// Klassifizierte Eingabequelle vor dem Laden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptSourceSpec {
    /// Öffentlicher Google-Doc-Link.
    GoogleDoc(GoogleDocRef),
    /// Lokaler Dateipfad (`.txt`, `.md`, `.markdown`).
    LocalFile(PathBuf),
}

/// Herkunft eines geladenen oder geparsten Transcripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum TranscriptSource {
    /// Aus einem Google Doc abgerufen.
    GoogleDoc(GoogleDocRef),
    /// Aus einer lokalen Datei geladen.
    LocalFile {
        /// Dateipfad der geladenen Datei.
        path: PathBuf,
    },
    /// Direkt aus dem Speicher übergeben (z. B. in Tests).
    Inline,
}

/// Roh geladenes, aber noch nicht in Kapitel zerlegtes Transcript (BOM-bereinigt, `\n`-Zeilenenden).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTranscript {
    /// Quelle des Transcripts.
    pub source: TranscriptSource,
    /// Normalisierter Volltext.
    pub text: String,
}

/// Art eines erkannten Buchabschnitts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ChapterKind {
    /// Vorspann vor den nummerierten Hauptkapiteln (z. B. `Vorwort`, `Einleitung`, `Preface`).
    FrontMatter,
    /// Nummeriertes Hauptkapitel (z. B. `Kapitel 1`, `Chapter 12`).
    Chapter(u32),
    /// Nachspann nach den Hauptkapiteln (z. B. `Nachwort`, `Epilog`, `Appendix`).
    BackMatter,
}

/// Kompakter Inhaltsverzeichnis-Eintrag für UI, CLI und LLM-Kapitel-Erkennung.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChapterEntry {
    /// Nullbasierter Index im Inhaltsverzeichnis.
    pub toc_index: usize,
    /// Kategorie des Abschnitts.
    pub kind: ChapterKind,
    /// Kapitelnummer bei [`ChapterKind::Chapter`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapter_number: Option<u32>,
    /// Normalisierte Original-Überschrift (z. B. `"Kapitel 15 (Default)"`).
    pub heading: String,
    /// Bereinigter Titel ohne Klammerzusatz (z. B. `"Kapitel 15"` oder `"Kapitel 3: Der Weg"`).
    pub canonical_title: String,
    /// Optionaler Untertitel (z. B. bei `"Kapitel 3: Der Weg"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    /// Optionaler Klammerzusatz aus Überschrift oder Buchtitelzeile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotation: Option<String>,
    /// Optional erkannter Buchtitel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub book_title: Option<String>,
    /// Optionaler Buchteil bzw. übergeordnete Abschnittsgruppe (z. B. `"Vorrede"`, `"Buch 1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_title: Option<String>,
    /// Berechnete ID3-Tracknummer inkl. Track-Offset.
    pub track_number: u32,
    /// Ob ein Bonus-Abschnitt (z. B. „Freie Gedanken“) angehängt ist.
    pub has_bonus_section: bool,
    /// Optionale Überschrift des angehängten Bonus-Abschnitts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonus_heading: Option<String>,
    /// Anzahl zusätzlicher Alternativfassungen desselben Kapitels.
    pub alternative_count: usize,
}

/// Zusätzliche Fassung eines doppelt im Transcript enthaltenen Kapitels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChapterAlternative {
    /// Optionale kurze Herkunfts-/Modellbezeichnung vor der Wiederholung.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Überschrift der Alternativfassung.
    pub heading: String,
    /// Haupttext der Alternativfassung.
    pub body: String,
    /// Optionale Überschrift eines Bonus-Abschnitts in der Alternativfassung.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonus_heading: Option<String>,
    /// Optionaler Text des Bonus-Abschnitts in der Alternativfassung.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonus_text: Option<String>,
}

/// Vollständig extrahierter Abschnitt inklusive optionalem Bonus-Abschnitt und Alternativen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChapterSection {
    /// Zugehöriger Inhaltsverzeichnis-Eintrag.
    pub entry: ChapterEntry,
    /// Haupttext des Abschnitts (ohne Überschrift und ohne Bonus-Abschnitt).
    pub body: String,
    /// Optionale Überschrift des Bonus-Abschnitts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonus_heading: Option<String>,
    /// Optionaler Text des Bonus-Abschnitts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonus_text: Option<String>,
    /// Zusätzliche Fassungen bei doppelt vorhandenen Kapiteln.
    #[serde(default)]
    pub alternatives: Vec<ChapterAlternative>,
}

impl ChapterSection {
    /// Gibt den Primärtext des Abschnitts (Überschrift, Haupttext, optionaler Bonus-Abschnitt) zurück.
    #[must_use]
    pub fn primary_text(&self) -> String {
        format_section_text(
            &self.entry.heading,
            &self.body,
            self.bonus_heading.as_deref(),
            self.bonus_text.as_deref(),
        )
    }

    /// Gibt den vollständigen Kapiteltext inkl. eventuell vorhandener Alternativfassungen zurück.
    #[must_use]
    pub fn full_text(&self) -> String {
        let mut out = self.primary_text();
        for alternative in &self.alternatives {
            let marker = alternative.label.as_deref().unwrap_or(&alternative.heading);
            let _ = write!(out, "\n\n--- Alternative Fassung ({marker}) ---\n\n");
            out.push_str(&format_section_text(
                &alternative.heading,
                &alternative.body,
                alternative.bonus_heading.as_deref(),
                alternative.bonus_text.as_deref(),
            ));
        }
        out
    }
}

/// Geparstes Transcript mit Inhaltsverzeichnis, Offset-Berechnung und Kapitel-Extraktion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TranscriptDocument {
    /// Quelle des geladenen Transcripts.
    pub source: TranscriptSource,
    /// Erster erkannter Buchtitel (falls vorhanden).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub book_title: Option<String>,
    /// Geordnete Liste der extrahierten Abschnitte.
    pub chapters: Vec<ChapterSection>,
    /// Automatisch abgeleiteter Track-Offset (Anzahl der Vorspann-Einträge vor `Kapitel 1`).
    pub derived_track_offset: u32,
    /// Tatsächlich angewandter Track-Offset (inkl. optionalem Override).
    pub effective_track_offset: u32,
    /// Anzahl der entfernten Prompt-Arbeitsblöcke.
    pub removed_prompt_blocks: usize,
    /// Warnungen aus dem Parsing (z. B. doppelte Kapitel oder Lücken).
    #[serde(default)]
    pub warnings: Vec<TranscriptWarning>,
}

impl TranscriptDocument {
    /// Liefert das kompakte Inhaltsverzeichnis ohne Volltexte.
    #[must_use]
    pub fn toc(&self) -> Vec<ChapterEntry> {
        self.chapters
            .iter()
            .map(|section| section.entry.clone())
            .collect()
    }

    /// Formatiert das Inhaltsverzeichnis kompakt für die LLM-Kapitel-Erkennung.
    #[must_use]
    pub fn format_toc_for_prompt(&self) -> String {
        let mut out = String::new();
        for (idx, section) in self.chapters.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            let entry = &section.entry;
            let _ = write!(
                out,
                "[{}] {} (Track {})",
                entry.toc_index, entry.heading, entry.track_number
            );
        }
        out
    }

    /// Sucht einen Abschnitt anhand seines nullbasierten Inhaltsverzeichnis-Index.
    #[must_use]
    pub fn chapter_by_toc_index(&self, toc_index: usize) -> Option<&ChapterSection> {
        self.chapters
            .iter()
            .find(|section| section.entry.toc_index == toc_index)
    }

    /// Sucht ein Hauptkapitel anhand seiner Kapitelnummer.
    #[must_use]
    pub fn chapter_by_number(&self, number: u32) -> Option<&ChapterSection> {
        self.chapters
            .iter()
            .find(|section| section.entry.chapter_number == Some(number))
    }

    /// Liefert den ersten Vorspann-Eintrag (z. B. `Vorwort`), sofern vorhanden.
    #[must_use]
    pub fn preface(&self) -> Option<&ChapterSection> {
        self.chapters
            .iter()
            .find(|section| section.entry.kind == ChapterKind::FrontMatter)
    }

    /// Extrahiert gezielt nur den Text eines Abschnitts nach `toc_index`.
    #[must_use]
    pub fn extract_chapter_text(&self, toc_index: usize) -> Option<String> {
        self.chapter_by_toc_index(toc_index)
            .map(ChapterSection::full_text)
    }

    /// Extrahiert gezielt nur den Text eines Hauptkapitels nach Kapitelnummer.
    #[must_use]
    pub fn extract_chapter_by_number(&self, number: u32) -> Option<String> {
        self.chapter_by_number(number)
            .map(ChapterSection::full_text)
    }

    /// Wendet einen expliziten Track-Offset-Override an (`None` = zurück auf automatisch).
    pub fn apply_track_offset_override(&mut self, override_offset: Option<u32>) {
        recalculate_track_numbers(
            &mut self.chapters,
            override_offset,
            &mut self.derived_track_offset,
            &mut self.effective_track_offset,
        );
    }
}

/// Parst eine Google-Doc-URL und erzeugt die zugehörige Klartext-Export-URL.
///
/// Unterstützt `/document/d/<DOC_ID>[/...]`, `/document/u/<N>/d/<DOC_ID>[/...]`
/// und Google-Workspace-Pfade `/a/<domain>/document/d/<DOC_ID>[/...]`.
pub fn parse_google_doc_url(input: &str) -> Result<GoogleDocRef, TranscriptError> {
    let trimmed = input.trim();
    let parsed = Url::parse(trimmed).map_err(|err| TranscriptError::InvalidGoogleDocUrl {
        url: trimmed.to_owned(),
        reason: err.to_string(),
    })?;
    ensure_google_doc_scheme_and_host(&parsed, trimmed)?;
    let doc_id = extract_google_doc_id(&parsed, trimmed)?;
    Ok(GoogleDocRef {
        original_url: trimmed.to_owned(),
        export_url: format!("https://{GOOGLE_DOCS_HOST}/document/d/{doc_id}/export?format=txt"),
        doc_id,
    })
}

/// Prüft, ob die Eingabe eine gültige Google-Doc-URL ist.
#[must_use]
pub fn is_google_doc_url(input: &str) -> bool {
    parse_google_doc_url(input).is_ok()
}

/// Unterscheidet Google-Doc-URLs von lokalen Dateipfaden.
pub fn classify_transcript_source(input: &str) -> Result<TranscriptSourceSpec, TranscriptError> {
    let trimmed = input.trim();
    if starts_with_http_scheme(trimmed) {
        let parsed = Url::parse(trimmed).map_err(|err| TranscriptError::InvalidGoogleDocUrl {
            url: trimmed.to_owned(),
            reason: err.to_string(),
        })?;
        let is_docs_host = parsed
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(GOOGLE_DOCS_HOST));
        if !is_docs_host {
            return Err(TranscriptError::UnsupportedUrl {
                url: trimmed.to_owned(),
            });
        }
        return parse_google_doc_url(trimmed).map(TranscriptSourceSpec::GoogleDoc);
    }
    Ok(TranscriptSourceSpec::LocalFile(PathBuf::from(trimmed)))
}

/// Entfernt ein führendes UTF-8-BOM und normalisiert `\r\n` sowie `\r` auf `\n`.
#[must_use]
pub fn normalize_transcript_text(raw: &str) -> String {
    let without_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    without_bom.replace("\r\n", "\n").replace('\r', "\n")
}

/// Lädt eine lokale `.txt`- oder `.md`-Transcript-Datei mit Standard-Größenlimit.
pub fn load_local_transcript(path: &Path) -> Result<RawTranscript, TranscriptError> {
    load_local_transcript_with_limit(path, DEFAULT_MAX_TRANSCRIPT_BYTES)
}

/// Lädt eine lokale `.txt`- oder `.md`-Transcript-Datei mit explizitem Größenlimit.
pub fn load_local_transcript_with_limit(
    path: &Path,
    max_bytes: usize,
) -> Result<RawTranscript, TranscriptError> {
    validate_local_file(path, max_bytes)?;
    let bytes = fs::read(path).map_err(|source| TranscriptError::ReadFile {
        path: path.to_path_buf(),
        source,
    })?;
    if bytes.len() > max_bytes {
        return Err(TranscriptError::TooLarge {
            source_label: path.display().to_string(),
            max_bytes,
        });
    }
    let text = std::str::from_utf8(&bytes).map_err(|source| TranscriptError::InvalidUtf8 {
        source_label: path.display().to_string(),
        source,
    })?;
    Ok(RawTranscript {
        source: TranscriptSource::LocalFile {
            path: path.to_path_buf(),
        },
        text: normalize_transcript_text(text),
    })
}

/// OAuth2-Konfiguration für den optionalen Fallback-Abruf privater Google Docs.
#[derive(Debug, Clone)]
pub struct GoogleDocAuth<'a> {
    /// Keyring-Store für gespeicherte Google-OAuth2-Tokens.
    pub store: &'a dyn GoogleOAuthStore,
    /// Konfigurierbare Endpunkt-URLs (Standard: Google-Produktionsendpunkte).
    pub endpoints: GoogleOAuthEndpoints,
}

impl<'a> GoogleDocAuth<'a> {
    /// Erstellt eine Konfiguration mit den offiziellen Google-Endpunkten.
    #[must_use]
    pub fn new(store: &'a dyn GoogleOAuthStore) -> Self {
        Self {
            store,
            endpoints: GoogleOAuthEndpoints::default(),
        }
    }

    /// Erstellt eine Konfiguration mit expliziten Endpunkt-URLs (z. B. für Tests).
    #[must_use]
    pub fn with_endpoints(
        store: &'a dyn GoogleOAuthStore,
        endpoints: GoogleOAuthEndpoints,
    ) -> Self {
        Self { store, endpoints }
    }
}

/// Ruft ein öffentlich zugängliches Google Doc als Klartext-Transcript ab.
pub async fn fetch_google_doc(
    url: &str,
    options: &FetchOptions,
) -> Result<RawTranscript, TranscriptError> {
    fetch_google_doc_with_oauth(url, options, None).await
}

/// Ruft ein Google Doc öffentlich ab und nutzt bei `AuthenticationRequired` optional OAuth2.
pub async fn fetch_google_doc_with_oauth(
    url: &str,
    options: &FetchOptions,
    oauth: Option<&GoogleDocAuth<'_>>,
) -> Result<RawTranscript, TranscriptError> {
    let doc_ref = parse_google_doc_url(url)?;
    fetch_google_doc_ref_with_oauth(doc_ref, options, oauth).await
}

/// Lädt ein Transcript entweder aus einem Google-Doc-Link oder einer lokalen Datei.
pub async fn fetch_transcript(
    source: &str,
    options: &FetchOptions,
) -> Result<RawTranscript, TranscriptError> {
    fetch_transcript_with_oauth(source, options, None).await
}

/// Lädt ein Transcript aus einem Google-Doc-Link (inkl. optionalem OAuth2-Fallback) oder lokal.
pub async fn fetch_transcript_with_oauth(
    source: &str,
    options: &FetchOptions,
    oauth: Option<&GoogleDocAuth<'_>>,
) -> Result<RawTranscript, TranscriptError> {
    match classify_transcript_source(source)? {
        TranscriptSourceSpec::GoogleDoc(doc_ref) => {
            fetch_google_doc_ref_with_oauth(doc_ref, options, oauth).await
        }
        TranscriptSourceSpec::LocalFile(path) => {
            load_local_transcript_with_limit(&path, options.max_bytes)
        }
    }
}

/// Lädt und parst ein Transcript in einem Schritt.
pub async fn fetch_and_parse_transcript(
    source: &str,
    fetch_options: &FetchOptions,
    parse_options: &TranscriptParseOptions,
) -> Result<TranscriptDocument, TranscriptError> {
    fetch_and_parse_transcript_with_oauth(source, fetch_options, parse_options, None).await
}

/// Lädt (mit optionalem OAuth2-Fallback für private Google Docs) und parst ein Transcript.
pub async fn fetch_and_parse_transcript_with_oauth(
    source: &str,
    fetch_options: &FetchOptions,
    parse_options: &TranscriptParseOptions,
    oauth: Option<&GoogleDocAuth<'_>>,
) -> Result<TranscriptDocument, TranscriptError> {
    let raw = fetch_transcript_with_oauth(source, fetch_options, oauth).await?;
    parse_transcript(&raw, parse_options)
}

/// Entfernt abgelegte Prompt-Arbeitsblöcke (`Prompt 1:`, `Prompt 2:`, `Gesprächsverlauf bisher ...`).
///
/// Gibt den bereinigten Text und die Anzahl der entfernten Prompt-Blöcke zurück.
#[must_use]
pub fn strip_prompt_blocks(text: &str) -> (String, usize) {
    let normalized = normalize_transcript_text(text);
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    let mut in_prompt = false;
    let mut removed_blocks = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if in_prompt {
            if is_explicit_prompt_header(trimmed) {
                removed_blocks += 1;
                continue;
            }
            if !should_exit_prompt_block(&lines, idx, trimmed) {
                continue;
            }
            in_prompt = false;
        } else if is_prompt_start_line(trimmed) {
            pop_trailing_roman_marker(&mut kept);
            in_prompt = true;
            removed_blocks += 1;
            continue;
        }
        kept.push(line);
    }

    (kept.join("\n"), removed_blocks)
}

/// Parst ein geladenes [`RawTranscript`] in ein strukturiertes [`TranscriptDocument`].
pub fn parse_transcript(
    raw: &RawTranscript,
    options: &TranscriptParseOptions,
) -> Result<TranscriptDocument, TranscriptError> {
    let normalized = normalize_transcript_text(&raw.text);
    if normalized.trim().is_empty() {
        return Err(TranscriptError::EmptyTranscript);
    }

    let (cleaned, removed_prompt_blocks) = if options.strip_prompt_blocks {
        strip_prompt_blocks(&normalized)
    } else {
        (normalized, 0)
    };
    if cleaned.trim().is_empty() {
        return Err(TranscriptError::EmptyTranscript);
    }

    let (preamble, raw_sections) = collect_raw_sections(&cleaned)?;
    if raw_sections.is_empty() {
        return Err(TranscriptError::NoChaptersFound);
    }

    let (mut chapters, mut warnings) = build_chapters_and_warnings(raw_sections, options);
    let mut derived_track_offset = 0;
    let mut effective_track_offset = 0;
    recalculate_track_numbers(
        &mut chapters,
        options.track_offset_override,
        &mut derived_track_offset,
        &mut effective_track_offset,
    );
    warnings.extend(detect_chapter_gaps(&chapters));
    let book_title = resolve_and_propagate_book_title(&mut chapters, &preamble);

    Ok(TranscriptDocument {
        source: raw.source.clone(),
        book_title,
        chapters,
        derived_track_offset,
        effective_track_offset,
        removed_prompt_blocks,
        warnings,
    })
}

fn resolve_and_propagate_book_title(
    chapters: &mut [ChapterSection],
    preamble: &[String],
) -> Option<String> {
    let book_title = chapters
        .iter()
        .find_map(|section| section.entry.book_title.clone())
        .or_else(|| extract_document_header_book_title(preamble));
    if let Some(ref title) = book_title {
        for section in chapters {
            if section.entry.book_title.is_none() {
                section.entry.book_title = Some(title.clone());
            }
        }
    }
    book_title
}

/// Komfortfunktion zum direkten Parsen eines Transcript-Textes ohne Datei/URL.
pub fn parse_transcript_str(
    text: &str,
    options: &TranscriptParseOptions,
) -> Result<TranscriptDocument, TranscriptError> {
    let raw = RawTranscript {
        source: TranscriptSource::Inline,
        text: text.to_owned(),
    };
    parse_transcript(&raw, options)
}

// ---------------------------------------------------------------------------
// Google-Docs-URL- & Datei-Validierung
// ---------------------------------------------------------------------------

fn starts_with_http_scheme(input: &str) -> bool {
    let prefix_http = input
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"));
    let prefix_https = input
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    prefix_http || prefix_https
}

fn ensure_google_doc_scheme_and_host(url: &Url, original: &str) -> Result<(), TranscriptError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(TranscriptError::InvalidGoogleDocUrl {
            url: original.to_owned(),
            reason: format!("nicht unterstütztes URL-Schema '{}'", url.scheme()),
        });
    }
    let is_docs_host = url
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case(GOOGLE_DOCS_HOST));
    if !is_docs_host {
        return Err(TranscriptError::InvalidGoogleDocUrl {
            url: original.to_owned(),
            reason: format!("Host muss '{GOOGLE_DOCS_HOST}' sein"),
        });
    }
    Ok(())
}

fn extract_google_doc_id(url: &Url, original: &str) -> Result<String, TranscriptError> {
    let segments: Vec<&str> = url
        .path_segments()
        .map(Iterator::collect)
        .unwrap_or_default();
    let doc_id = match_google_doc_id_segment(&segments).ok_or_else(|| {
        TranscriptError::InvalidGoogleDocUrl {
            url: original.to_owned(),
            reason: "erwarteter Pfad '/document/d/<DOC_ID>/...' fehlt".to_owned(),
        }
    })?;
    validate_google_doc_id(doc_id, original)?;
    Ok(doc_id.to_owned())
}

fn match_google_doc_id_segment<'a>(segments: &[&'a str]) -> Option<&'a str> {
    match segments {
        ["document", "d", id, ..] => Some(*id),
        ["document", "u", user_idx, "d", id, ..] if is_ascii_digits_non_empty(user_idx) => {
            Some(*id)
        }
        ["a", domain, "document", "d", id, ..] if !domain.is_empty() => Some(*id),
        _ => None,
    }
}

fn is_ascii_digits_non_empty(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn validate_google_doc_id(doc_id: &str, original: &str) -> Result<(), TranscriptError> {
    if doc_id == "e" {
        return Err(TranscriptError::InvalidGoogleDocUrl {
            url: original.to_owned(),
            reason: "veröffentlichte Web-Ansicht ('/document/d/e/...') hat keinen Klartext-Export; bitte den regulären Link mit '/document/d/<DOC_ID>/' verwenden".to_owned(),
        });
    }
    let valid_chars = !doc_id.is_empty()
        && doc_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid_chars {
        return Err(TranscriptError::InvalidGoogleDocUrl {
            url: original.to_owned(),
            reason: "Dokument-ID ist leer oder enthält unzulässige Zeichen".to_owned(),
        });
    }
    Ok(())
}

fn validate_local_file(path: &Path, max_bytes: usize) -> Result<(), TranscriptError> {
    let metadata = fs::metadata(path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            TranscriptError::FileNotFound {
                path: path.to_path_buf(),
            }
        } else {
            TranscriptError::ReadFile {
                path: path.to_path_buf(),
                source: err,
            }
        }
    })?;
    if !metadata.is_file() {
        return Err(TranscriptError::NotAFile {
            path: path.to_path_buf(),
        });
    }
    let extension = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_owned();
    let is_supported = SUPPORTED_LOCAL_EXTENSIONS
        .iter()
        .any(|allowed| extension.eq_ignore_ascii_case(allowed));
    if !is_supported {
        return Err(TranscriptError::UnsupportedFileExtension {
            path: path.to_path_buf(),
            extension,
        });
    }
    if metadata.len() > max_bytes as u64 {
        return Err(TranscriptError::TooLarge {
            source_label: path.display().to_string(),
            max_bytes,
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// HTTP-Abruf mit expliziter Redirect- und Login-Erkennung
// ---------------------------------------------------------------------------

async fn fetch_google_doc_ref_with_oauth(
    doc_ref: GoogleDocRef,
    options: &FetchOptions,
    oauth: Option<&GoogleDocAuth<'_>>,
) -> Result<RawTranscript, TranscriptError> {
    let export_url = doc_ref.export_url.clone();
    let original_url = doc_ref.original_url.clone();
    let public_result = fetch_export_url(
        &export_url,
        TranscriptSource::GoogleDoc(doc_ref.clone()),
        options,
    )
    .await;
    let Err(TranscriptError::AuthenticationRequired { url, reason }) = public_result else {
        return public_result;
    };
    let Some(auth) = oauth else {
        return Err(TranscriptError::AuthenticationRequired { url, reason });
    };
    let stored = match resolve_stored_token_for_doc(auth, &original_url, options.timeout).await? {
        Some(token) => token,
        None => return Err(TranscriptError::AuthenticationRequired { url, reason }),
    };
    match stored.resolved_scope() {
        Some(GoogleOAuthScope::DocumentsReadonly) => {
            fetch_via_docs_api(doc_ref, &stored, auth, options).await
        }
        Some(GoogleOAuthScope::DriveReadonly) | None => {
            fetch_via_drive_export_api(doc_ref, &stored, auth, options).await
        }
    }
}

async fn resolve_stored_token_for_doc(
    auth: &GoogleDocAuth<'_>,
    doc_url: &str,
    timeout: Duration,
) -> Result<Option<StoredGoogleOAuth>, TranscriptError> {
    match resolve_valid_access_token(auth.store, &auth.endpoints, timeout).await {
        Ok(stored) => Ok(stored),
        Err(GoogleOAuthError::Keyring(KeyringError::Unavailable { reason })) => {
            Err(TranscriptError::OAuthKeyringUnavailable {
                url: doc_url.to_owned(),
                reason,
            })
        }
        Err(source) => Err(TranscriptError::OAuthFailed {
            url: doc_url.to_owned(),
            source,
        }),
    }
}

async fn fetch_via_drive_export_api(
    doc_ref: GoogleDocRef,
    stored: &StoredGoogleOAuth,
    auth: &GoogleDocAuth<'_>,
    options: &FetchOptions,
) -> Result<RawTranscript, TranscriptError> {
    let drive_url = build_drive_export_url(&auth.endpoints.drive_export_base_url, &doc_ref.doc_id)
        .map_err(|source| TranscriptError::OAuthFailed {
            url: doc_ref.original_url.clone(),
            source,
        })?;
    let response =
        send_authenticated_get_with_retry(&drive_url, &doc_ref.original_url, stored, auth, options)
            .await?;
    read_drive_export_response(response, doc_ref, options.max_bytes).await
}

async fn fetch_via_docs_api(
    doc_ref: GoogleDocRef,
    stored: &StoredGoogleOAuth,
    auth: &GoogleDocAuth<'_>,
    options: &FetchOptions,
) -> Result<RawTranscript, TranscriptError> {
    let docs_url = build_docs_api_url(&auth.endpoints.docs_api_base_url, &doc_ref.doc_id).map_err(
        |source| TranscriptError::OAuthFailed {
            url: doc_ref.original_url.clone(),
            source,
        },
    )?;
    let response =
        send_authenticated_get_with_retry(&docs_url, &doc_ref.original_url, stored, auth, options)
            .await?;
    read_docs_api_response(response, doc_ref, options.max_bytes).await
}

async fn send_authenticated_get_with_retry(
    api_url: &Url,
    original_url: &str,
    stored: &StoredGoogleOAuth,
    auth: &GoogleDocAuth<'_>,
    options: &FetchOptions,
) -> Result<Response, TranscriptError> {
    let client = build_http_client(api_url, options)?;
    let response = send_bearer_get(&client, api_url, stored.access_token(), original_url).await?;
    if response.status() == StatusCode::UNAUTHORIZED && stored.has_refresh_token() {
        let refreshed = refresh_and_persist_token(stored, auth, original_url, options).await?;
        return send_bearer_get(&client, api_url, refreshed.access_token(), original_url).await;
    }
    Ok(response)
}

async fn refresh_and_persist_token(
    stored: &StoredGoogleOAuth,
    auth: &GoogleDocAuth<'_>,
    doc_url: &str,
    options: &FetchOptions,
) -> Result<StoredGoogleOAuth, TranscriptError> {
    let refreshed = refresh_access_token(stored, &auth.endpoints, options.timeout)
        .await
        .map_err(|source| TranscriptError::OAuthFailed {
            url: doc_url.to_owned(),
            source,
        })?;
    auth.store
        .save_google_oauth(&refreshed)
        .await
        .map_err(|err| TranscriptError::OAuthFailed {
            url: doc_url.to_owned(),
            source: GoogleOAuthError::Keyring(err),
        })?;
    Ok(refreshed)
}

async fn send_bearer_get(
    client: &Client,
    api_url: &Url,
    access_token: &str,
    original_url: &str,
) -> Result<Response, TranscriptError> {
    client
        .get(api_url.clone())
        .header(AUTHORIZATION, format!("Bearer {access_token}"))
        .send()
        .await
        .map_err(|source| TranscriptError::HttpRequest {
            url: original_url.to_owned(),
            source,
        })
}

async fn read_drive_export_response(
    response: Response,
    doc_ref: GoogleDocRef,
    max_bytes: usize,
) -> Result<RawTranscript, TranscriptError> {
    let status = response.status();
    let url_label = doc_ref.original_url.clone();
    if status == StatusCode::FORBIDDEN {
        let body = read_error_body_lossy(response, &url_label, max_bytes).await;
        return Err(classify_drive_forbidden_error(&url_label, &body));
    }
    if status == StatusCode::NOT_FOUND {
        return Err(TranscriptError::DocumentNotFound { url: url_label });
    }
    let final_url = Url::parse(&url_label).map_err(|err| TranscriptError::InvalidGoogleDocUrl {
        url: url_label.clone(),
        reason: err.to_string(),
    })?;
    let text = read_validated_response_text(response, &final_url, max_bytes).await?;
    Ok(RawTranscript {
        source: TranscriptSource::GoogleDoc(doc_ref),
        text: normalize_transcript_text(&text),
    })
}

async fn read_docs_api_response(
    response: Response,
    doc_ref: GoogleDocRef,
    max_bytes: usize,
) -> Result<RawTranscript, TranscriptError> {
    let status = response.status();
    let url_label = doc_ref.original_url.clone();
    if status == StatusCode::FORBIDDEN {
        let body = read_error_body_lossy(response, &url_label, max_bytes).await;
        return Err(classify_docs_api_forbidden_error(&url_label, &body));
    }
    ensure_success_status(status, &url_label)?;
    let json_limit = max_bytes.saturating_mul(GOOGLE_DOCS_API_JSON_SIZE_FACTOR);
    let bytes = read_response_bytes_limited(response, &url_label, json_limit).await?;
    let json_text = std::str::from_utf8(&bytes).map_err(|source| TranscriptError::InvalidUtf8 {
        source_label: url_label.clone(),
        source,
    })?;
    let text = extract_text_from_google_docs_json(json_text).map_err(|err| {
        TranscriptError::DocsApiInvalidResponse {
            url: url_label.clone(),
            reason: err.to_string(),
        }
    })?;
    if text.len() > max_bytes {
        return Err(TranscriptError::TooLarge {
            source_label: url_label,
            max_bytes,
        });
    }
    Ok(RawTranscript {
        source: TranscriptSource::GoogleDoc(doc_ref),
        text,
    })
}

async fn read_error_body_lossy(response: Response, url_label: &str, max_bytes: usize) -> String {
    let limit = max_bytes.min(MAX_ERROR_BODY_BYTES);
    let bytes = read_response_bytes_limited(response, url_label, limit)
        .await
        .unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[derive(Deserialize)]
struct ApiErrorEnvelope {
    error: Option<ApiErrorBody>,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    message: Option<String>,
    status: Option<String>,
    #[serde(default)]
    errors: Vec<ApiErrorReasonItem>,
    #[serde(default)]
    details: Vec<ApiErrorReasonItem>,
}

#[derive(Deserialize)]
struct ApiErrorReasonItem {
    reason: Option<String>,
}

fn classify_drive_forbidden_error(url: &str, body: &str) -> TranscriptError {
    let Some(err_body) = parse_api_error_body(body) else {
        return TranscriptError::DriveApiAccessDenied {
            url: url.to_owned(),
            reason: "HTTP 403".to_owned(),
        };
    };
    let is_size_limit = err_body
        .errors
        .iter()
        .any(|item| item.reason.as_deref() == Some("exportSizeLimitExceeded"));
    if is_size_limit {
        return TranscriptError::DriveExportSizeLimitExceeded {
            url: url.to_owned(),
        };
    }
    TranscriptError::DriveApiAccessDenied {
        url: url.to_owned(),
        reason: extract_api_error_reason(&err_body),
    }
}

fn classify_docs_api_forbidden_error(url: &str, body: &str) -> TranscriptError {
    let reason = parse_api_error_body(body).map_or_else(
        || "HTTP 403".to_owned(),
        |err| extract_api_error_reason(&err),
    );
    TranscriptError::DocsApiAccessDenied {
        url: url.to_owned(),
        reason,
    }
}

fn parse_api_error_body(body: &str) -> Option<ApiErrorBody> {
    serde_json::from_str::<ApiErrorEnvelope>(body)
        .ok()
        .and_then(|env| env.error)
}

fn extract_api_error_reason(err_body: &ApiErrorBody) -> String {
    let raw = err_body
        .details
        .iter()
        .find_map(|item| item.reason.as_deref())
        .or_else(|| {
            err_body
                .errors
                .iter()
                .find_map(|item| item.reason.as_deref())
        })
        .or(err_body.status.as_deref())
        .or(err_body.message.as_deref())
        .unwrap_or("HTTP 403");
    truncate_reason_chars(raw, MAX_API_ERROR_REASON_CHARS)
}

fn truncate_reason_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars).collect();
    format!("{prefix}…")
}

async fn fetch_export_url(
    export_url: &str,
    source: TranscriptSource,
    options: &FetchOptions,
) -> Result<RawTranscript, TranscriptError> {
    let initial_url =
        Url::parse(export_url).map_err(|err| TranscriptError::InvalidGoogleDocUrl {
            url: export_url.to_owned(),
            reason: err.to_string(),
        })?;
    let allow_loopback_http =
        initial_url.scheme() == "http" && is_loopback_host(initial_url.host_str());
    let client = build_http_client(&initial_url, options)?;
    let (final_url, response) =
        follow_redirects(&client, initial_url, allow_loopback_http, options).await?;
    let text = read_validated_response_text(response, &final_url, options.max_bytes).await?;
    Ok(RawTranscript {
        source,
        text: normalize_transcript_text(&text),
    })
}

fn build_http_client(initial_url: &Url, options: &FetchOptions) -> Result<Client, TranscriptError> {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .timeout(options.timeout)
        .user_agent(&options.user_agent);
    if is_loopback_host(initial_url.host_str()) {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|source| TranscriptError::HttpRequest {
            url: initial_url.to_string(),
            source,
        })
}

async fn follow_redirects(
    client: &Client,
    initial_url: Url,
    allow_loopback_http: bool,
    options: &FetchOptions,
) -> Result<(Url, Response), TranscriptError> {
    let origin_label = initial_url.to_string();
    let mut current_url = initial_url;
    let mut redirects = 0usize;

    loop {
        let response = client
            .get(current_url.clone())
            .send()
            .await
            .map_err(|source| TranscriptError::HttpRequest {
                url: current_url.to_string(),
                source,
            })?;
        if !is_redirect_status(response.status()) {
            return Ok((current_url, response));
        }
        if redirects >= options.max_redirects {
            return Err(TranscriptError::TooManyRedirects {
                url: origin_label,
                max_redirects: options.max_redirects,
            });
        }
        current_url = resolve_redirect_target(&current_url, &response, allow_loopback_http)?;
        redirects += 1;
    }
}

fn resolve_redirect_target(
    current_url: &Url,
    response: &Response,
    allow_loopback_http: bool,
) -> Result<Url, TranscriptError> {
    let location = extract_location_header(current_url, response)?;
    let target = current_url
        .join(location)
        .map_err(|_| TranscriptError::UnsafeRedirect {
            url: current_url.to_string(),
            target: location.to_owned(),
        })?;
    validate_redirect_target(current_url, &target, allow_loopback_http)?;
    Ok(target)
}

fn extract_location_header<'a>(
    current_url: &Url,
    response: &'a Response,
) -> Result<&'a str, TranscriptError> {
    let Some(location_header) = response.headers().get(LOCATION) else {
        return Err(TranscriptError::HttpStatus {
            url: current_url.to_string(),
            status: response.status().as_u16(),
        });
    };
    location_header
        .to_str()
        .map_err(|_| TranscriptError::UnsafeRedirect {
            url: current_url.to_string(),
            target: "<nicht-ASCII Location-Header>".to_owned(),
        })
}

fn validate_redirect_target(
    current_url: &Url,
    target: &Url,
    allow_loopback_http: bool,
) -> Result<(), TranscriptError> {
    if is_login_redirect(target) {
        return Err(TranscriptError::AuthenticationRequired {
            url: current_url.to_string(),
            reason: format!(
                "Weiterleitung zur Anmeldung ({})",
                target.origin().ascii_serialization()
            ),
        });
    }
    let is_safe_scheme = target.scheme() == "https"
        || (allow_loopback_http
            && target.scheme() == "http"
            && is_loopback_host(target.host_str()));
    if !is_safe_scheme {
        return Err(TranscriptError::UnsafeRedirect {
            url: current_url.to_string(),
            target: target.to_string(),
        });
    }
    Ok(())
}

async fn read_validated_response_text(
    response: Response,
    final_url: &Url,
    max_bytes: usize,
) -> Result<String, TranscriptError> {
    let url_label = final_url.to_string();
    ensure_success_status(response.status(), &url_label)?;
    let is_html = is_html_content_type(&response);
    let bytes = read_response_bytes_limited(response, &url_label, max_bytes).await?;
    let text = std::str::from_utf8(&bytes).map_err(|source| TranscriptError::InvalidUtf8 {
        source_label: url_label.clone(),
        source,
    })?;
    if is_html {
        if looks_like_login_html(text) {
            return Err(TranscriptError::AuthenticationRequired {
                url: url_label,
                reason: "Anmeldeseite (HTML) statt Klartext-Export erhalten".to_owned(),
            });
        }
        return Err(TranscriptError::UnexpectedHtmlResponse { url: url_label });
    }
    Ok(text.to_owned())
}

fn ensure_success_status(status: StatusCode, url: &str) -> Result<(), TranscriptError> {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            Err(TranscriptError::AuthenticationRequired {
                url: url.to_owned(),
                reason: format!("HTTP {}", status.as_u16()),
            })
        }
        StatusCode::NOT_FOUND => Err(TranscriptError::DocumentNotFound {
            url: url.to_owned(),
        }),
        code if code.is_success() => Ok(()),
        other => Err(TranscriptError::HttpStatus {
            url: url.to_owned(),
            status: other.as_u16(),
        }),
    }
}

async fn read_response_bytes_limited(
    mut response: Response,
    url_label: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, TranscriptError> {
    if let Some(content_len) = response.content_length()
        && content_len > max_bytes as u64
    {
        return Err(TranscriptError::TooLarge {
            source_label: url_label.to_owned(),
            max_bytes,
        });
    }
    let mut buffer = Vec::new();
    while let Some(chunk) =
        response
            .chunk()
            .await
            .map_err(|source| TranscriptError::HttpRequest {
                url: url_label.to_owned(),
                source,
            })?
    {
        if chunk.len() > max_bytes.saturating_sub(buffer.len()) {
            return Err(TranscriptError::TooLarge {
                source_label: url_label.to_owned(),
                max_bytes,
            });
        }
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer)
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn is_login_redirect(url: &Url) -> bool {
    if url
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("accounts.google.com"))
    {
        return true;
    }
    let path_lower = url.path().to_ascii_lowercase();
    LOGIN_REDIRECT_PATH_MARKERS
        .iter()
        .any(|marker| path_lower.contains(marker))
}

fn is_html_content_type(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase)
        .is_some_and(|ct| ct.contains("text/html") || ct.contains("application/xhtml+xml"))
}

fn looks_like_login_html(body: &str) -> bool {
    let lower = body.to_lowercase();
    LOGIN_HTML_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

// ---------------------------------------------------------------------------
// Prompt-Block-Filter
// ---------------------------------------------------------------------------

fn is_explicit_prompt_header(trimmed: &str) -> bool {
    let cleaned = strip_heading_decorators(trimmed);
    let lower = cleaned.to_lowercase();
    let Some(rest) = lower.strip_prefix("prompt") else {
        return false;
    };
    if let Some(after_colon) = rest.strip_prefix(':') {
        return after_colon.trim().is_empty();
    }
    let Some(after_space) = rest.strip_prefix(char::is_whitespace) else {
        return false;
    };
    let rest_trimmed = after_space.trim_start();
    let digit_len = rest_trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digit_len > 0 && rest_trimmed[digit_len..].trim() == ":"
}

fn is_conversation_history_marker(trimmed: &str) -> bool {
    let cleaned = strip_heading_decorators(trimmed);
    let lower = cleaned.to_lowercase();
    lower.starts_with("gesprächsverlauf bisher")
        || lower.starts_with("bisheriger gesprächsverlauf")
        || lower == "gesprächsverlauf:"
}

fn is_prompt_start_line(trimmed: &str) -> bool {
    is_explicit_prompt_header(trimmed) || is_conversation_history_marker(trimmed)
}

fn is_roman_numeral_marker(trimmed: &str) -> bool {
    let stripped = trimmed.strip_suffix(':').unwrap_or(trimmed).trim();
    !stripped.is_empty()
        && stripped.len() <= 12
        && stripped
            .bytes()
            .all(|byte| matches!(byte, b'I' | b'V' | b'X' | b'L' | b'C' | b'D' | b'M'))
}

fn pop_trailing_roman_marker(kept: &mut Vec<&str>) {
    let saved_len = kept.len();
    while kept.last().is_some_and(|line| line.trim().is_empty()) {
        kept.pop();
    }
    if kept
        .last()
        .is_some_and(|line| is_roman_numeral_marker(line.trim()))
    {
        kept.pop();
    } else {
        kept.truncate(saved_len);
    }
}

fn should_exit_prompt_block(lines: &[&str], idx: usize, trimmed: &str) -> bool {
    if parse_heading_line(trimmed).is_some() || is_part_before_numbered_chapter(lines, idx, trimmed)
    {
        return true;
    }
    if !is_candidate_book_title_line(trimmed) {
        return false;
    }
    next_non_empty_with_index(lines, idx + 1).is_some_and(|(next_idx, next)| {
        parse_heading_line(next).is_some() || is_part_before_numbered_chapter(lines, next_idx, next)
    })
}

fn next_non_empty_with_index<'a>(lines: &'a [&'a str], start: usize) -> Option<(usize, &'a str)> {
    lines[start..]
        .iter()
        .enumerate()
        .map(|(offset, line)| (start + offset, line.trim()))
        .find(|(_, line)| !line.is_empty())
}

fn is_part_before_numbered_chapter(lines: &[&str], idx: usize, trimmed: &str) -> bool {
    is_part_heading_line(trimmed)
        && next_non_empty_with_index(lines, idx + 1).is_some_and(|(_, next)| {
            parse_numbered_chapter_heading(strip_heading_decorators(next)).is_some()
        })
}

// ---------------------------------------------------------------------------
// Überschriften- & Bonus-Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedHeading {
    kind: ChapterKind,
    heading: String,
    canonical_title: String,
    subtitle: Option<String>,
    annotation: Option<String>,
    book_title: Option<String>,
    part_title: Option<String>,
}

impl ParsedHeading {
    fn dedup_key(&self) -> ChapterKey {
        match self.kind {
            ChapterKind::Chapter(number) => ChapterKey::Number {
                part: self.part_title.as_deref().map(str::to_lowercase),
                number,
            },
            ChapterKind::FrontMatter | ChapterKind::BackMatter => {
                ChapterKey::Named(self.canonical_title.to_lowercase())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ChapterKey {
    Number { part: Option<String>, number: u32 },
    Named(String),
}

#[derive(Debug, Clone)]
struct RawSection {
    parsed: ParsedHeading,
    variant_label: Option<String>,
    lines: Vec<String>,
}

fn strip_heading_decorators(input: &str) -> &str {
    let without_hashes = input.trim().trim_start_matches('#').trim_start();
    let without_bold = strip_balanced_wrapper(without_hashes, "**");
    strip_balanced_wrapper(without_bold, "__").trim()
}

fn strip_balanced_wrapper<'a>(input: &'a str, marker: &str) -> &'a str {
    input
        .strip_prefix(marker)
        .and_then(|rest| rest.strip_suffix(marker))
        .map_or(input, str::trim)
}

fn is_quoted_line(trimmed: &str) -> bool {
    matches!(
        trimmed.chars().next(),
        Some('"' | '\'' | '„' | '“' | '»' | '«')
    )
}

fn is_candidate_book_title_line(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.chars().count() > MAX_HEADING_CHARS {
        return false;
    }
    if is_quoted_line(trimmed) || is_prompt_start_line(trimmed) || is_roman_numeral_marker(trimmed)
    {
        return false;
    }
    !has_non_title_prefix(trimmed) && !has_non_title_suffix(trimmed)
}

fn has_non_title_prefix(trimmed: &str) -> bool {
    NON_TITLE_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

fn is_metadata_intro_line(trimmed: &str) -> bool {
    let lower = trimmed.to_lowercase();
    METADATA_INTRO_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

/// Prüft, ob eine Zeile ein Buchteil bzw. eine Abschnittsgruppe ist (z. B. `Vorrede`, `Buch 1`, `Erstes Buch`).
pub(crate) fn is_part_heading_line(raw_line: &str) -> bool {
    let cleaned = strip_heading_decorators(raw_line);
    if cleaned.is_empty() || cleaned.chars().count() > MAX_HEADING_CHARS || is_quoted_line(cleaned)
    {
        return false;
    }
    let (base, _) = split_trailing_parenthetical(cleaned);
    let lower = base.to_lowercase();
    FRONT_MATTER_KEYWORDS.contains(&lower.as_str())
        || BACK_MATTER_KEYWORDS.contains(&lower.as_str())
        || is_division_pair(base)
}

fn is_division_pair(text: &str) -> bool {
    let mut parts = text.split_whitespace();
    let (Some(first), Some(second), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    (is_division_keyword(first) && is_positive_number_or_roman(second))
        || (is_ordinal_token(first) && is_division_keyword(second))
}

fn is_division_keyword(token: &str) -> bool {
    let lower = token.to_lowercase();
    DIVISION_KEYWORDS.contains(&lower.as_str())
}

fn is_positive_number_or_roman(token: &str) -> bool {
    if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
        return token.parse::<u32>().is_ok_and(|n| n > 0);
    }
    is_pure_roman_numeral(token)
}

fn is_pure_roman_numeral(token: &str) -> bool {
    !token.is_empty() && token.len() <= 12 && token.bytes().all(|byte| b"IVXLCDM".contains(&byte))
}

fn is_ordinal_token(token: &str) -> bool {
    let lower = token.to_lowercase();
    ORDINAL_WORDS.contains(&lower.as_str()) || is_numeric_ordinal(&lower)
}

fn is_numeric_ordinal(lower: &str) -> bool {
    let digits = lower
        .strip_suffix('.')
        .or_else(|| lower.strip_suffix("st"))
        .or_else(|| lower.strip_suffix("nd"))
        .or_else(|| lower.strip_suffix("rd"))
        .or_else(|| lower.strip_suffix("th"));
    digits.is_some_and(|d| {
        !d.is_empty()
            && d.bytes().all(|b| b.is_ascii_digit())
            && d.parse::<u32>().is_ok_and(|n| n > 0)
    })
}

fn has_non_title_suffix(trimmed: &str) -> bool {
    trimmed.ends_with(':')
        || trimmed.ends_with('.')
        || trimmed.ends_with('!')
        || trimmed.ends_with('?')
}

fn is_variant_label_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_VARIANT_LABEL_CHARS
        && trimmed.ends_with(':')
        && !is_quoted_line(trimmed)
        && !is_prompt_start_line(trimmed)
        && !has_non_title_prefix(trimmed)
}

fn parse_heading_line(raw_line: &str) -> Option<ParsedHeading> {
    let cleaned = strip_heading_decorators(raw_line);
    if cleaned.is_empty() || cleaned.chars().count() > MAX_HEADING_CHARS || is_quoted_line(cleaned)
    {
        return None;
    }
    parse_standalone_heading(cleaned).or_else(|| parse_combined_heading(cleaned))
}

fn parse_standalone_heading(cleaned: &str) -> Option<ParsedHeading> {
    parse_numbered_chapter_heading(cleaned)
        .or_else(|| parse_part_prefixed_chapter_heading(cleaned))
        .or_else(|| parse_named_section_heading(cleaned))
}

fn parse_part_prefixed_chapter_heading(cleaned: &str) -> Option<ParsedHeading> {
    for sep in PART_CHAPTER_SEPARATORS {
        let mut search_from = 0usize;
        while let Some(rel_idx) = cleaned[search_from..].find(sep) {
            let split_idx = search_from + rel_idx;
            let left = cleaned[..split_idx].trim();
            let right = cleaned[split_idx + sep.len()..].trim();
            if let Some(parsed) = build_part_prefixed_heading(cleaned, left, right) {
                return Some(parsed);
            }
            search_from = split_idx + sep.len();
        }
    }
    None
}

fn build_part_prefixed_heading(cleaned: &str, left: &str, right: &str) -> Option<ParsedHeading> {
    if !is_part_heading_line(left) {
        return None;
    }
    let mut parsed = parse_numbered_chapter_heading(right)?;
    let (base_part, part_annotation) = split_trailing_parenthetical(left);
    parsed.part_title = Some(base_part.to_owned());
    parsed.canonical_title = format!("{base_part} - {}", parsed.canonical_title);
    if parsed.annotation.is_none() {
        parsed.annotation = part_annotation.map(str::to_owned);
    }
    parsed.heading = cleaned.to_owned();
    Some(parsed)
}

fn parse_combined_heading(cleaned: &str) -> Option<ParsedHeading> {
    for sep in COMBINED_HEADING_SEPARATORS {
        let mut search_from = 0usize;
        while let Some(rel_idx) = cleaned[search_from..].find(sep) {
            let split_idx = search_from + rel_idx;
            let left = cleaned[..split_idx].trim();
            let right = cleaned[split_idx + sep.len()..].trim();
            if left.chars().count() >= 3
                && is_candidate_book_title_line(left)
                && let Some(mut parsed) = parse_standalone_heading(right)
            {
                let (book_title, title_annotation) = split_trailing_parenthetical(left);
                parsed.book_title = Some(book_title.to_owned());
                if parsed.annotation.is_none() {
                    parsed.annotation = title_annotation.map(str::to_owned);
                }
                parsed.heading = cleaned.to_owned();
                return Some(parsed);
            }
            search_from = split_idx + sep.len();
        }
    }
    None
}

fn parse_numbered_chapter_heading(cleaned: &str) -> Option<ParsedHeading> {
    let (keyword_display, after_keyword) = match_keyword_prefix(cleaned, CHAPTER_KEYWORDS)?;
    let after_ws = after_keyword
        .strip_prefix(char::is_whitespace)?
        .trim_start();
    let digit_len = after_ws.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 {
        return None;
    }
    let number = after_ws[..digit_len].parse::<u32>().ok()?;
    let (subtitle, annotation) = parse_heading_tail(after_ws[digit_len..].trim())?;
    let base = format!("{keyword_display} {number}");
    let canonical_title = match &subtitle {
        Some(sub) => format!("{base}: {sub}"),
        None => base,
    };
    Some(ParsedHeading {
        kind: ChapterKind::Chapter(number),
        heading: cleaned.to_owned(),
        canonical_title,
        subtitle,
        annotation,
        book_title: None,
        part_title: None,
    })
}

fn parse_named_section_heading(cleaned: &str) -> Option<ParsedHeading> {
    let (kind, keyword_display, tail) = match_named_section_prefix(cleaned)?;
    let (subtitle, annotation) = parse_heading_tail(tail.trim())?;
    let canonical_title = match &subtitle {
        Some(sub) => format!("{keyword_display}: {sub}"),
        None => keyword_display.to_owned(),
    };
    Some(ParsedHeading {
        kind,
        heading: cleaned.to_owned(),
        canonical_title,
        subtitle,
        annotation,
        book_title: None,
        part_title: None,
    })
}

fn match_named_section_prefix(cleaned: &str) -> Option<(ChapterKind, &str, &str)> {
    if let Some((display, tail)) = match_keyword_prefix(cleaned, FRONT_MATTER_KEYWORDS) {
        return Some((ChapterKind::FrontMatter, display, tail));
    }
    let (display, tail) = match_keyword_prefix(cleaned, BACK_MATTER_KEYWORDS)?;
    Some((ChapterKind::BackMatter, display, tail))
}

fn match_keyword_prefix<'a>(input: &'a str, keywords: &[&str]) -> Option<(&'a str, &'a str)> {
    let lower = input.to_lowercase();
    for keyword in keywords {
        if let Some(after) = lower.strip_prefix(keyword)
            && is_keyword_boundary(after)
            && input.is_char_boundary(keyword.len())
        {
            return Some((&input[..keyword.len()], &input[keyword.len()..]));
        }
    }
    None
}

fn is_keyword_boundary(after: &str) -> bool {
    after.is_empty()
        || after.starts_with(char::is_whitespace)
        || after.starts_with(':')
        || after.starts_with('(')
}

fn parse_heading_tail(tail: &str) -> Option<(Option<String>, Option<String>)> {
    if tail.is_empty() {
        return Some((None, None));
    }
    if let Some(annotation) = unwrap_parenthetical(tail) {
        return Some((None, Some(annotation.to_owned())));
    }
    let subtitle_raw = strip_subtitle_separator(tail)?;
    let (subtitle, annotation) = split_trailing_parenthetical(subtitle_raw);
    if subtitle.is_empty() || subtitle.chars().count() > MAX_SUBTITLE_CHARS {
        return None;
    }
    Some((Some(subtitle.to_owned()), annotation.map(str::to_owned)))
}

fn strip_subtitle_separator(tail: &str) -> Option<&str> {
    if let Some(after_colon) = tail.strip_prefix(':') {
        return Some(after_colon.trim());
    }
    for sep in [" - ", " – ", " — ", " | ", "- ", "– ", "— "] {
        if let Some(after) = tail.strip_prefix(sep) {
            return Some(after.trim());
        }
    }
    None
}

fn unwrap_parenthetical(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('(')?.strip_suffix(')')?.trim();
    if inner.is_empty() || inner.contains('(') || inner.contains(')') {
        return None;
    }
    Some(inner)
}

fn split_trailing_parenthetical(text: &str) -> (&str, Option<&str>) {
    let trimmed = text.trim();
    let Some(without_close) = trimmed.strip_suffix(')') else {
        return (trimmed, None);
    };
    let Some(open_idx) = without_close.rfind('(') else {
        return (trimmed, None);
    };
    let base = without_close[..open_idx].trim();
    let annotation = without_close[open_idx + 1..].trim();
    if base.is_empty() || annotation.is_empty() || annotation.contains(')') {
        return (trimmed, None);
    }
    (base, Some(annotation))
}

#[derive(Default)]
struct LeadingHeadingContext {
    book_title: Option<String>,
    part_title: Option<String>,
    annotation: Option<String>,
    variant_label: Option<String>,
}

impl LeadingHeadingContext {
    fn is_empty(&self) -> bool {
        self.part_title.is_none() && self.book_title.is_none() && self.variant_label.is_none()
    }
}

fn collect_raw_sections(cleaned: &str) -> Result<(Vec<String>, Vec<RawSection>), TranscriptError> {
    let lines: Vec<&str> = cleaned.split('\n').collect();
    let mut preamble: Vec<String> = Vec::new();
    let mut sections: Vec<RawSection> = Vec::new();
    let mut buffer: Vec<String> = Vec::new();
    let mut active_part: Option<(String, u32)> = None;

    for (idx, line) in lines.iter().enumerate() {
        let Some(parsed) = parse_section_heading_line(&lines, idx, line) else {
            buffer.push((*line).to_owned());
            continue;
        };
        let section = build_raw_section(parsed, &mut buffer, &mut active_part);
        store_section_buffer(&mut sections, &mut preamble, std::mem::take(&mut buffer));
        sections.push(section);
    }
    if let Some(last) = sections.last_mut() {
        last.lines = buffer;
    }
    Ok((preamble, sections))
}

fn parse_section_heading_line(lines: &[&str], idx: usize, line: &str) -> Option<ParsedHeading> {
    if is_part_before_numbered_chapter(lines, idx, line.trim()) {
        return None;
    }
    parse_heading_line(line)
}

fn build_raw_section(
    mut parsed: ParsedHeading,
    buffer: &mut Vec<String>,
    active_part: &mut Option<(String, u32)>,
) -> RawSection {
    let allow_part = matches!(parsed.kind, ChapterKind::Chapter(_)) && parsed.part_title.is_none();
    let ctx = pop_leading_heading_context(buffer, allow_part);
    let variant_label = ctx.variant_label.clone();
    let explicit_book = parsed.book_title.is_some() || ctx.book_title.is_some();
    apply_heading_context(&mut parsed, ctx);
    apply_implicit_part(&mut parsed, explicit_book, active_part);
    RawSection {
        parsed,
        variant_label,
        lines: Vec::new(),
    }
}

fn store_section_buffer(
    sections: &mut [RawSection],
    preamble: &mut Vec<String>,
    buffer: Vec<String>,
) {
    if let Some(previous) = sections.last_mut() {
        previous.lines = buffer;
    } else {
        *preamble = buffer;
    }
}

fn apply_heading_context(parsed: &mut ParsedHeading, ctx: LeadingHeadingContext) {
    if let Some(part) = ctx.part_title {
        parsed.canonical_title = format!("{part} - {}", parsed.canonical_title);
        parsed.heading = format!("{part} - {}", parsed.heading);
        parsed.part_title = Some(part);
    }
    if parsed.book_title.is_none() {
        parsed.book_title = ctx.book_title;
    }
    if parsed.annotation.is_none() {
        parsed.annotation = ctx.annotation;
    }
}

fn apply_implicit_part(
    parsed: &mut ParsedHeading,
    explicit_book: bool,
    active_part: &mut Option<(String, u32)>,
) {
    let ChapterKind::Chapter(number) = parsed.kind else {
        *active_part = None;
        return;
    };
    if let Some(ref part) = parsed.part_title {
        *active_part = Some((part.clone(), number));
        return;
    }
    if let Some((part, prev)) = active_part.as_mut()
        && !explicit_book
        && number > *prev
    {
        parsed.canonical_title = format!("{part} - {}", parsed.canonical_title);
        parsed.heading = format!("{part} - {}", parsed.heading);
        parsed.part_title = Some(part.clone());
        *prev = number;
        return;
    }
    *active_part = None;
}

fn pop_leading_heading_context(
    buffer: &mut Vec<String>,
    allow_part: bool,
) -> LeadingHeadingContext {
    let saved_len = buffer.len();
    trim_trailing_blank_lines(buffer);
    let mut ctx = LeadingHeadingContext::default();
    if allow_part
        && let Some((part, note)) = pop_matching_context_line(buffer, is_part_heading_line)
    {
        ctx.part_title = Some(part);
        ctx.annotation = note;
    }
    if let Some((book, note)) = pop_matching_context_line(buffer, is_book_title_context_line) {
        ctx.book_title = Some(book);
        if ctx.annotation.is_none() {
            ctx.annotation = note;
        }
    }
    ctx.variant_label = pop_optional_variant_label(buffer);
    if ctx.is_empty() {
        buffer.truncate(saved_len);
    }
    ctx
}

fn is_book_title_context_line(trimmed: &str) -> bool {
    is_candidate_book_title_line(trimmed) && !is_part_heading_line(trimmed)
}

fn pop_matching_context_line(
    buffer: &mut Vec<String>,
    predicate: fn(&str) -> bool,
) -> Option<(String, Option<String>)> {
    let last = buffer.last()?;
    if !predicate(last.trim()) {
        return None;
    }
    let line = buffer.pop().unwrap_or_default();
    let (base, note) = split_trailing_parenthetical(line.trim());
    trim_trailing_blank_lines(buffer);
    Some((base.to_owned(), note.map(str::to_owned)))
}

fn extract_document_header_book_title(preamble: &[String]) -> Option<String> {
    let (idx, first_raw) = preamble
        .iter()
        .enumerate()
        .map(|(i, line)| (i, strip_heading_decorators(line)))
        .find(|(_, line)| !line.is_empty())?;
    let trimmed_dash = trim_trailing_header_dash(first_raw);
    let has_trailing_dash = trimmed_dash.len() < first_raw.len();
    if !is_header_book_title_candidate(trimmed_dash) {
        return None;
    }
    if has_trailing_dash && let Some(next_line) = next_header_continuation(&preamble[idx + 1..]) {
        return Some(format!("{trimmed_dash} - {next_line}"));
    }
    let (base, _) = split_trailing_parenthetical(trimmed_dash);
    Some(base.to_owned())
}

fn trim_trailing_header_dash(text: &str) -> &str {
    text.trim_end_matches(|ch: char| {
        ch.is_whitespace() || ch == '-' || crate::sanitize::is_typographic_dash(ch)
    })
}

fn is_header_book_title_candidate(text: &str) -> bool {
    is_candidate_book_title_line(text)
        && !is_part_heading_line(text)
        && parse_heading_line(text).is_none()
        && !is_metadata_intro_line(text)
}

fn next_header_continuation(rest: &[String]) -> Option<&str> {
    let next = rest
        .iter()
        .map(|line| strip_heading_decorators(line))
        .find(|line| !line.is_empty())?;
    if !is_header_book_title_candidate(next) {
        return None;
    }
    let (base, _) = split_trailing_parenthetical(next);
    Some(base)
}

fn pop_optional_variant_label(buffer: &mut Vec<String>) -> Option<String> {
    let last = buffer.last()?;
    let trimmed = last.trim();
    if !is_variant_label_line(trimmed) {
        return None;
    }
    let label = trimmed
        .strip_suffix(':')
        .unwrap_or(trimmed)
        .trim()
        .to_owned();
    buffer.pop();
    trim_trailing_blank_lines(buffer);
    Some(label)
}

fn trim_trailing_blank_lines(lines: &mut Vec<String>) {
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
}

fn build_chapters_and_warnings(
    raw_sections: Vec<RawSection>,
    options: &TranscriptParseOptions,
) -> (Vec<ChapterSection>, Vec<TranscriptWarning>) {
    let mut chapters: Vec<ChapterSection> = Vec::new();
    let mut index_by_key: HashMap<ChapterKey, usize> = HashMap::new();
    let mut duplicate_counts: HashMap<ChapterKey, usize> = HashMap::new();
    let mut warnings: Vec<TranscriptWarning> = Vec::new();

    for raw in raw_sections {
        let key = raw.parsed.dedup_key();
        let (body, bonus_heading, bonus_text) =
            split_body_and_bonus(&raw.lines, &options.bonus_heading_prefixes);

        if let Some(&existing_idx) = index_by_key.get(&key) {
            let content = SectionContent {
                body,
                bonus_heading,
                bonus_text,
            };
            let dup = DuplicateContext {
                key,
                counts: &mut duplicate_counts,
                warnings: &mut warnings,
            };
            handle_duplicate_section(&mut chapters[existing_idx], raw, content, dup);
            continue;
        }

        let section = new_chapter_section(raw.parsed, body, bonus_heading, bonus_text);
        index_by_key.insert(key, chapters.len());
        chapters.push(section);
    }

    (chapters, warnings)
}

struct SectionContent {
    body: String,
    bonus_heading: Option<String>,
    bonus_text: Option<String>,
}

struct DuplicateContext<'a> {
    key: ChapterKey,
    counts: &'a mut HashMap<ChapterKey, usize>,
    warnings: &'a mut Vec<TranscriptWarning>,
}

fn handle_duplicate_section(
    existing: &mut ChapterSection,
    raw: RawSection,
    content: SectionContent,
    dup: DuplicateContext<'_>,
) {
    let existing_is_empty = existing.body.is_empty() && existing.bonus_text.is_none();
    if existing_is_empty {
        existing.body = content.body;
        existing.bonus_heading = content.bonus_heading;
        existing.bonus_text = content.bonus_text;
        existing.entry.has_bonus_section = existing.bonus_heading.is_some();
        existing
            .entry
            .bonus_heading
            .clone_from(&existing.bonus_heading);
        dup.warnings
            .push(TranscriptWarning::RepeatedAdjacentHeading {
                heading: raw.parsed.heading,
            });
        return;
    }
    let occurrences = dup.counts.entry(dup.key).or_insert(1);
    *occurrences += 1;
    let total_occurrences = *occurrences;
    existing.alternatives.push(ChapterAlternative {
        label: raw.variant_label,
        heading: raw.parsed.heading,
        body: content.body,
        bonus_heading: content.bonus_heading,
        bonus_text: content.bonus_text,
    });
    existing.entry.alternative_count = existing.alternatives.len();
    dup.warnings.push(TranscriptWarning::DuplicateChapter {
        canonical_title: existing.entry.canonical_title.clone(),
        chapter_number: existing.entry.chapter_number,
        occurrences: total_occurrences,
    });
}

fn new_chapter_section(
    parsed: ParsedHeading,
    body: String,
    bonus_heading: Option<String>,
    bonus_text: Option<String>,
) -> ChapterSection {
    let chapter_number = match parsed.kind {
        ChapterKind::Chapter(number) => Some(number),
        ChapterKind::FrontMatter | ChapterKind::BackMatter => None,
    };
    let entry = ChapterEntry {
        toc_index: 0,
        kind: parsed.kind,
        chapter_number,
        heading: parsed.heading,
        canonical_title: parsed.canonical_title,
        subtitle: parsed.subtitle,
        annotation: parsed.annotation,
        book_title: parsed.book_title,
        part_title: parsed.part_title,
        track_number: 0,
        has_bonus_section: bonus_heading.is_some(),
        bonus_heading: bonus_heading.clone(),
        alternative_count: 0,
    };
    ChapterSection {
        entry,
        body,
        bonus_heading,
        bonus_text,
        alternatives: Vec::new(),
    }
}

fn split_body_and_bonus(
    lines: &[String],
    bonus_prefixes: &[String],
) -> (String, Option<String>, Option<String>) {
    let bonus_pos = lines
        .iter()
        .position(|line| is_bonus_heading(line, bonus_prefixes));
    let Some(split_idx) = bonus_pos else {
        return (compact_lines(lines), None, None);
    };
    let body = compact_lines(&lines[..split_idx]);
    let bonus_heading = strip_heading_decorators(&lines[split_idx]).to_owned();
    let bonus_text = compact_lines(&lines[split_idx + 1..]);
    (body, Some(bonus_heading), Some(bonus_text))
}

fn is_bonus_heading(line: &str, bonus_prefixes: &[String]) -> bool {
    let cleaned = strip_heading_decorators(line);
    if cleaned.is_empty() || cleaned.chars().count() > MAX_HEADING_CHARS || is_quoted_line(cleaned)
    {
        return false;
    }
    let lower = cleaned.to_lowercase();
    bonus_prefixes
        .iter()
        .any(|prefix| matches_bonus_prefix(cleaned, &lower, prefix))
}

fn matches_bonus_prefix(cleaned: &str, lower: &str, prefix: &str) -> bool {
    let prefix_lower = prefix.trim().to_lowercase();
    !prefix_lower.is_empty()
        && lower
            .strip_prefix(&prefix_lower)
            .is_some_and(|after| is_bonus_heading_tail(cleaned, after))
}

fn is_bonus_heading_tail(cleaned: &str, after: &str) -> bool {
    let tail = after.trim();
    if tail.is_empty() || starts_with_bonus_separator(tail) {
        return true;
    }
    after.starts_with(char::is_whitespace)
        && cleaned.chars().count() <= MAX_BONUS_EXTENDED_CHARS
        && !has_non_title_suffix(cleaned)
}

fn starts_with_bonus_separator(tail: &str) -> bool {
    matches!(tail.chars().next(), Some(':' | '-' | '–' | '—' | '('))
}

fn compact_lines(lines: &[String]) -> String {
    let mut compacted: Vec<&str> = Vec::new();
    let mut prev_blank = true;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !prev_blank {
                compacted.push("");
                prev_blank = true;
            }
            continue;
        }
        compacted.push(trimmed);
        prev_blank = false;
    }
    while compacted.last().is_some_and(|line| line.is_empty()) {
        compacted.pop();
    }
    compacted.join("\n")
}

fn format_section_text(
    heading: &str,
    body: &str,
    bonus_heading: Option<&str>,
    bonus_text: Option<&str>,
) -> String {
    let mut out = String::from(heading);
    if !body.is_empty() {
        let _ = write!(out, "\n\n{body}");
    }
    if let Some(b_heading) = bonus_heading {
        let _ = write!(out, "\n\n{b_heading}");
        if let Some(b_text) = bonus_text
            && !b_text.is_empty()
        {
            let _ = write!(out, "\n\n{b_text}");
        }
    }
    out
}

fn recalculate_track_numbers(
    chapters: &mut [ChapterSection],
    override_offset: Option<u32>,
    derived_offset_out: &mut u32,
    effective_offset_out: &mut u32,
) {
    let first_chapter_pos = chapters
        .iter()
        .position(|section| matches!(section.entry.kind, ChapterKind::Chapter(_)))
        .unwrap_or(chapters.len());
    let derived = chapters[..first_chapter_pos]
        .iter()
        .filter(|section| section.entry.kind == ChapterKind::FrontMatter)
        .count();
    let derived_u32 = u32::try_from(derived).unwrap_or(u32::MAX);
    let effective = override_offset.unwrap_or(derived_u32);
    *derived_offset_out = derived_u32;
    *effective_offset_out = effective;

    let mut front_counter = 0u32;
    let mut max_track = 0u32;
    let mut part_bases: HashMap<String, u32> = HashMap::new();
    for (idx, section) in chapters.iter_mut().enumerate() {
        section.entry.toc_index = idx;
        let track = assign_chapter_track_number(
            section,
            effective,
            &mut front_counter,
            &mut max_track,
            &mut part_bases,
        );
        section.entry.track_number = track;
        max_track = max_track.max(track);
    }
}

fn assign_chapter_track_number(
    section: &ChapterSection,
    effective: u32,
    front_counter: &mut u32,
    max_track: &mut u32,
    part_bases: &mut HashMap<String, u32>,
) -> u32 {
    match section.entry.kind {
        ChapterKind::FrontMatter => {
            *front_counter = front_counter.saturating_add(1);
            *front_counter
        }
        ChapterKind::Chapter(number) => match section.entry.part_title.as_deref() {
            Some(part) => {
                let base = *part_bases
                    .entry(part.to_lowercase())
                    .or_insert_with(|| (*max_track).max(effective));
                base.saturating_add(number)
            }
            None => number.saturating_add(effective),
        },
        ChapterKind::BackMatter => max_track.saturating_add(1),
    }
}

fn detect_chapter_gaps(chapters: &[ChapterSection]) -> Vec<TranscriptWarning> {
    let mut grouped: Vec<(Option<String>, Vec<u32>)> = Vec::new();
    let mut group_indices: HashMap<Option<String>, usize> = HashMap::new();
    for section in chapters {
        let Some(number) = section.entry.chapter_number else {
            continue;
        };
        let key = section.entry.part_title.as_deref().map(str::to_lowercase);
        let pos = *group_indices.entry(key.clone()).or_insert_with(|| {
            let next = grouped.len();
            grouped.push((key, Vec::new()));
            next
        });
        grouped[pos].1.push(number);
    }
    let mut warnings = Vec::new();
    for (_, mut numbers) in grouped {
        numbers.sort_unstable();
        numbers.dedup();
        warnings.extend(
            numbers
                .windows(2)
                .filter(|pair| pair[1].saturating_sub(pair[0]) > 1)
                .map(|pair| TranscriptWarning::ChapterNumberingGap {
                    after_chapter: pair[0],
                    before_chapter: pair[1],
                }),
        );
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const ANTICHRIST_FIXTURE: &str = "\u{FEFF}Der Antichrist - Fluch auf das Christenthum\r\n\
\r\n\
Vereinfachte Zusammenfassung und freie Gedanken von\r\n\
* Gemini 4 Argon (Denktiefe \"High\")\r\n\
\r\n\
Seit Kapitel 16, 19.11.26:\r\n\
* Gemini 4 Carbon (Denktiefe \"High\")\r\n\
\r\n\
I:\r\n\
Prompt 1:\r\n\
—----------\r\n\
Bitte erzähle nur den Teil (Vorwort) des Buches.\r\n\
Beginne das Vorwort mit:\r\n\
“Der Antichrist - Fluch auf das Christenthum - Vorwort”\r\n\
\r\n\
Prompt 2:\r\n\
—----------\r\n\
Gesprächsverlauf bisher zwischen Dir und mir:\r\n\
Ich: <Prompt 1>\r\n\
Du: <Antwort>\r\n\
Ich: Zum Schluss eine Bonusrunde: Denke frei.\r\n\
Der Antichrist - Fluch auf das Christenthum\r\n\
Vorwort\r\n\
Nietzsche wendet sich an zukünftige Leser.\r\n\
\r\n\
Freie Gedanken der künstlichen Intelligenz\r\n\
Gedanken zum Vorwort.\r\n\
\r\n\
I\r\n\
Prompt 1:\r\n\
—----------\r\n\
Bitte erzähle nur den Teil (Kapitel 1) des Buches.\r\n\
Prompt 2:\r\n\
—----------\r\n\
Bisheriger Gesprächsverlauf für dieses Kapitel bisher zwischen Dir und mir:\r\n\
<Prompt 1>\r\n\
II\r\n\
Prompt 1:\r\n\
—----------\r\n\
Bitte erzähle nur den Teil (Kapitel 2) des Buches.\r\n\
Ich: Zum Schluss, wie immer, eine Bonusrunde.\r\n\
Der Antichrist - Fluch auf das Christenthum\r\n\
Kapitel 1\r\n\
Erstes Kapitel über Hyperboreer.\r\n\
Freie Gedanken der künstlichen Intelligenz\r\n\
Gedanken zu Kapitel 1.\r\n\
\r\n\
Der Antichrist - Fluch auf das Christenthum\r\n\
Kapitel 2\r\n\
Zweites Kapitel über Stärke.\r\n\
Freie Gedanken der künstlichen Intelligenz\r\n\
Gedanken zu Kapitel 2.\r\n\
\r\n\
Der Antichrist - Fluch auf das Christenthum\r\n\
Kapitel 15 (Default)\r\n\
Fünfzehntes Kapitel über Fiktions-Welt.\r\n\
Freie Gedanken der künstlichen Intelligenz\r\n\
Gedanken zu Kapitel 15.\r\n\
\r\n\
Der Antichrist - Fluch auf das Christenthum\r\n\
Kapitel 25\r\n\
Hauptfassung Kapitel 25.\r\n\
Freie Gedanken der künstlichen Intelligenz\r\n\
Gedanken zu Kapitel 25.\r\n\
Claude Fable 5.2, Denktiefe high:\r\n\
Der Antichrist - Fluch auf das Christenthum - Kapitel 25\r\n\
Alternativfassung Kapitel 25.\r\n\
\r\n\
Der Antichrist - Fluch auf das Christenthum\r\n\
Kapitel 26\r\n\
Sechsundzwanzigstes Kapitel.\r\n\
\r\n\
Der Antichrist - Fluch auf das Christenthum (versehentlich mit Gemini Neon)\r\n\
Kapitel 28\r\n\
Achtundzwanzigstes Kapitel.\r\n\
Freie Gedanken der künstlichen Intelligenz\r\n\
Gedanken zu Kapitel 28.\r\n\
\r\n\
Der Antichrist - Fluch auf das Christenthum\r\n\
Kapitel 45\r\n\
Fünfundvierzigstes Kapitel ohne Bonus.\r\n\
\r\n\
Der Antichrist - Fluch auf das Christenthum \r\n\
Kapitel 58\r\n\
\r\n\
\r\n\
Letztes Kapitel über Rom.\r\n\
\r\n\
Freie Gedanken der künstlichen Intelligenz\r\n\
\r\n\
Abschließende Gedanken.\r\n";

    fn sample_antichrist_fixture() -> &'static str {
        ANTICHRIST_FIXTURE
    }

    async fn spawn_mock_server(
        routes: Vec<(String, String)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        let routes = Arc::new(routes);
        let handle = tokio::spawn(async move {
            for _ in 0..routes.len() {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 4096];
                let bytes_read = socket.read(&mut req_buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&req_buf[..bytes_read]);
                let first_line = req_text.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let response = routes
                    .iter()
                    .find(|(route, _)| route == path)
                    .map(|(_, resp)| resp.as_str())
                    .unwrap_or(
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    fn http_response(status: &str, headers: &[(&str, &str)], body: &str) -> String {
        let mut resp = format!("HTTP/1.1 {status}\r\n");
        for (name, value) in headers {
            let _ = write!(resp, "{name}: {value}\r\n");
        }
        let _ = write!(
            resp,
            "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        resp
    }

    #[test]
    fn parse_google_doc_url_accepts_supported_variants() {
        let id = "1xr7KMpGAGlcEtH3wc_zHPWM57IRL-wQ7-IqC54_mR1Y";
        let expected = format!("https://docs.google.com/document/d/{id}/export?format=txt");
        let urls = [
            format!("https://docs.google.com/document/d/{id}/edit?usp=sharing"),
            format!("https://docs.google.com/document/d/{id}"),
            format!("https://docs.google.com/document/u/0/d/{id}/view"),
            format!("https://docs.google.com/a/example.org/document/d/{id}/edit"),
            format!("http://docs.google.com/document/d/{id}/export?format=pdf"),
        ];
        for url in urls {
            let doc_ref = parse_google_doc_url(&url).expect("url should be accepted");
            assert_eq!(doc_ref.doc_id, id);
            assert_eq!(doc_ref.export_url, expected);
            assert!(is_google_doc_url(&url));
        }
    }

    #[test]
    fn parse_google_doc_url_and_classify_reject_invalid_urls() {
        for bad in [
            "https://docs.google.com/spreadsheets/d/abc123/edit",
            "https://docs.google.com/document/d/e/2PACX-abc/pub",
            "https://docs.google.com/document/d/bad!id/edit",
            "https://docs.google.com/document/d//edit",
            "ftp://docs.google.com/document/d/abc123/edit",
        ] {
            assert!(
                parse_google_doc_url(bad).is_err(),
                "expected error for {bad}"
            );
        }
        assert!(matches!(
            classify_transcript_source("https://example.com/book.txt"),
            Err(TranscriptError::UnsupportedUrl { .. })
        ));
        assert!(matches!(
            classify_transcript_source("/tmp/buch.txt"),
            Ok(TranscriptSourceSpec::LocalFile(path)) if path == Path::new("/tmp/buch.txt")
        ));
    }

    #[test]
    fn load_local_transcript_normalizes_bom_and_line_endings() {
        let dir = tempdir().expect("tempdir");
        let txt_path = dir.path().join("buch.TXT");
        fs::write(&txt_path, "\u{FEFF}Vorwort\r\nText 1\rText 2\n").expect("write txt");
        let raw = load_local_transcript(&txt_path).expect("load txt");
        assert_eq!(raw.text, "Vorwort\nText 1\nText 2\n");

        let md_path = dir.path().join("buch.md");
        fs::write(&md_path, "# Vorwort\n\nHallo Welt.\n").expect("write md");
        assert!(load_local_transcript(&md_path).is_ok());
    }

    #[test]
    fn load_local_transcript_reports_validation_errors() {
        let dir = tempdir().expect("tempdir");
        assert!(matches!(
            load_local_transcript(&dir.path().join("fehlt.txt")),
            Err(TranscriptError::FileNotFound { .. })
        ));
        assert!(matches!(
            load_local_transcript(dir.path()),
            Err(TranscriptError::NotAFile { .. })
        ));
        let pdf_path = dir.path().join("buch.pdf");
        fs::write(&pdf_path, b"pdf").expect("write pdf");
        assert!(matches!(
            load_local_transcript(&pdf_path),
            Err(TranscriptError::UnsupportedFileExtension { extension, .. }) if extension == "pdf"
        ));
        let invalid_utf8 = dir.path().join("kaputt.txt");
        fs::write(&invalid_utf8, [0xFF, 0xFE]).expect("write invalid utf8");
        assert!(matches!(
            load_local_transcript(&invalid_utf8),
            Err(TranscriptError::InvalidUtf8 { .. })
        ));
        let big_file = dir.path().join("gross.txt");
        fs::write(&big_file, "1234567890").expect("write big file");
        assert!(matches!(
            load_local_transcript_with_limit(&big_file, 5),
            Err(TranscriptError::TooLarge { max_bytes: 5, .. })
        ));
    }

    #[tokio::test]
    async fn fetch_export_url_follows_redirect_and_normalizes_text() {
        let (base, handle) = spawn_mock_server(vec![
            (
                "/doc".to_owned(),
                http_response("307 Temporary Redirect", &[("Location", "/export")], ""),
            ),
            (
                "/export".to_owned(),
                http_response(
                    "200 OK",
                    &[("Content-Type", "text/plain; charset=utf-8")],
                    "\u{FEFF}Vorwort\r\nHallo.\r\n",
                ),
            ),
        ])
        .await;
        let url = format!("{base}/doc");
        let raw = fetch_export_url(&url, TranscriptSource::Inline, &FetchOptions::default())
            .await
            .expect("fetch should succeed");
        assert_eq!(raw.text, "Vorwort\nHallo.\n");
        let _ = handle.await;
    }

    #[tokio::test]
    async fn fetch_export_url_handles_auth_failures_and_login_redirect() {
        for status in ["401 Unauthorized", "403 Forbidden"] {
            let (base, handle) =
                spawn_mock_server(vec![("/doc".to_owned(), http_response(status, &[], ""))]).await;
            let err = fetch_export_url(
                &format!("{base}/doc"),
                TranscriptSource::Inline,
                &FetchOptions::default(),
            )
            .await
            .expect_err("auth error expected");
            assert!(matches!(
                err,
                TranscriptError::AuthenticationRequired { .. }
            ));
            let msg = err.to_string();
            assert!(msg.contains("lokale .txt-/.md-Datei"));
            assert!(msg.contains("google-auth login"));
            let _ = handle.await;
        }

        let (base, handle) = spawn_mock_server(vec![(
            "/doc".to_owned(),
            http_response(
                "302 Found",
                &[(
                    "Location",
                    "https://accounts.google.com/ServiceLogin?continue=https://docs.google.com",
                )],
                "",
            ),
        )])
        .await;
        let err = fetch_export_url(
            &format!("{base}/doc"),
            TranscriptSource::Inline,
            &FetchOptions::default(),
        )
        .await
        .expect_err("login redirect must fail without following");
        assert!(matches!(
            err,
            TranscriptError::AuthenticationRequired { .. }
        ));
        let _ = handle.await;
    }

    #[tokio::test]
    async fn fetch_export_url_rejects_html_and_404_responses() {
        let (base, handle) = spawn_mock_server(vec![(
            "/login".to_owned(),
            http_response(
                "200 OK",
                &[("Content-Type", "text/html; charset=utf-8")],
                "<html><body>Bitte anmelden</body></html>",
            ),
        )])
        .await;
        assert!(matches!(
            fetch_export_url(
                &format!("{base}/login"),
                TranscriptSource::Inline,
                &FetchOptions::default(),
            )
            .await,
            Err(TranscriptError::AuthenticationRequired { .. })
        ));
        let _ = handle.await;

        let (base, handle) = spawn_mock_server(vec![(
            "/html".to_owned(),
            http_response(
                "200 OK",
                &[("Content-Type", "text/html; charset=utf-8")],
                "<html><body>Wartung</body></html>",
            ),
        )])
        .await;
        assert!(matches!(
            fetch_export_url(
                &format!("{base}/html"),
                TranscriptSource::Inline,
                &FetchOptions::default(),
            )
            .await,
            Err(TranscriptError::UnexpectedHtmlResponse { .. })
        ));
        let _ = handle.await;

        let (base, handle) = spawn_mock_server(vec![(
            "/missing".to_owned(),
            http_response("404 Not Found", &[], ""),
        )])
        .await;
        assert!(matches!(
            fetch_export_url(
                &format!("{base}/missing"),
                TranscriptSource::Inline,
                &FetchOptions::default(),
            )
            .await,
            Err(TranscriptError::DocumentNotFound { .. })
        ));
        let _ = handle.await;
    }

    #[tokio::test]
    async fn fetch_export_url_enforces_redirect_and_size_limits() {
        let (base, handle) = spawn_mock_server(vec![
            (
                "/loop".to_owned(),
                http_response("302 Found", &[("Location", "/loop")], ""),
            ),
            (
                "/loop".to_owned(),
                http_response("302 Found", &[("Location", "/loop")], ""),
            ),
        ])
        .await;
        let opts = FetchOptions {
            max_redirects: 1,
            ..FetchOptions::default()
        };
        assert!(matches!(
            fetch_export_url(&format!("{base}/loop"), TranscriptSource::Inline, &opts).await,
            Err(TranscriptError::TooManyRedirects {
                max_redirects: 1,
                ..
            })
        ));
        let _ = handle.await;

        let (base, handle) = spawn_mock_server(vec![(
            "/big".to_owned(),
            http_response(
                "200 OK",
                &[("Content-Type", "text/plain")],
                "0123456789abcdef",
            ),
        )])
        .await;
        let opts = FetchOptions {
            max_bytes: 8,
            ..FetchOptions::default()
        };
        assert!(matches!(
            fetch_export_url(&format!("{base}/big"), TranscriptSource::Inline, &opts).await,
            Err(TranscriptError::TooLarge { max_bytes: 8, .. })
        ));
        let _ = handle.await;
    }

    fn parse_fixture() -> TranscriptDocument {
        parse_transcript_str(
            sample_antichrist_fixture(),
            &TranscriptParseOptions::default(),
        )
        .expect("fixture should parse")
    }

    #[test]
    fn antichrist_fixture_filters_prompts_and_parses_preface() {
        let doc = parse_fixture();
        assert_eq!(doc.removed_prompt_blocks, 5);
        assert_eq!(doc.derived_track_offset, 1);
        assert_eq!(doc.effective_track_offset, 1);
        assert_eq!(
            doc.book_title.as_deref(),
            Some("Der Antichrist - Fluch auf das Christenthum")
        );

        let preface = doc.preface().expect("preface exists");
        assert_eq!(preface.entry.track_number, 1);
        assert!(preface.entry.has_bonus_section);
        assert!(!preface.full_text().contains("Prompt 1:"));
        assert!(!preface.full_text().contains("Gesprächsverlauf"));
    }

    #[test]
    fn antichrist_fixture_parses_annotations_and_optional_bonus() {
        let doc = parse_fixture();
        let ch15 = doc.chapter_by_number(15).expect("chapter 15");
        assert_eq!(ch15.entry.track_number, 16);
        assert_eq!(ch15.entry.canonical_title, "Kapitel 15");
        assert_eq!(ch15.entry.annotation.as_deref(), Some("Default"));

        let ch28 = doc.chapter_by_number(28).expect("chapter 28");
        assert_eq!(ch28.entry.track_number, 29);
        assert_eq!(
            ch28.entry.book_title.as_deref(),
            Some("Der Antichrist - Fluch auf das Christenthum")
        );
        assert_eq!(
            ch28.entry.annotation.as_deref(),
            Some("versehentlich mit Gemini Neon")
        );

        let ch45 = doc.chapter_by_number(45).expect("chapter 45");
        assert_eq!(ch45.entry.track_number, 46);
        assert!(!ch45.entry.has_bonus_section);
    }

    #[test]
    fn antichrist_fixture_keeps_duplicate_chapter_alternatives() {
        let doc = parse_transcript_str(
            sample_antichrist_fixture(),
            &TranscriptParseOptions::default(),
        )
        .expect("fixture should parse");

        let ch25 = doc.chapter_by_number(25).expect("chapter 25");
        assert_eq!(ch25.entry.track_number, 26);
        assert_eq!(ch25.entry.alternative_count, 1);
        assert_eq!(ch25.alternatives.len(), 1);
        assert_eq!(
            ch25.alternatives[0].label.as_deref(),
            Some("Claude Fable 5.2, Denktiefe high")
        );
        assert!(ch25.primary_text().contains("Hauptfassung Kapitel 25."));
        assert!(
            !ch25
                .primary_text()
                .contains("Alternativfassung Kapitel 25.")
        );
        assert!(ch25.full_text().contains("Alternativfassung Kapitel 25."));
        assert!(doc.warnings.iter().any(|w| matches!(
            w,
            TranscriptWarning::DuplicateChapter {
                chapter_number: Some(25),
                occurrences: 2,
                ..
            }
        )));

        let ch26 = doc.chapter_by_number(26).expect("chapter 26");
        assert_eq!(ch26.entry.track_number, 27);
    }

    #[test]
    fn antichrist_fixture_extracts_single_chapter_58() {
        let doc = parse_transcript_str(
            sample_antichrist_fixture(),
            &TranscriptParseOptions::default(),
        )
        .expect("fixture should parse");
        let ch58 = doc
            .extract_chapter_by_number(58)
            .expect("chapter 58 excerpt");
        assert_eq!(
            doc.chapter_by_number(58).expect("ch58").entry.track_number,
            59
        );
        assert!(ch58.contains("Letztes Kapitel über Rom."));
        assert!(ch58.contains("Abschließende Gedanken."));
        assert!(!ch58.contains("Fünfundvierzigstes Kapitel"));
        assert!(!ch58.contains("Prompt 1:"));
    }

    #[test]
    fn track_offset_handles_no_preface_and_config_override() {
        let no_preface = "Kapitel 1\nEins.\n\nKapitel 2\nZwei.\n\nNachwort\nEnde.\n";
        let mut doc =
            parse_transcript_str(no_preface, &TranscriptParseOptions::default()).expect("parse");
        assert_eq!(doc.derived_track_offset, 0);
        assert_eq!(doc.chapter_by_number(1).expect("ch1").entry.track_number, 1);
        assert_eq!(doc.chapter_by_number(2).expect("ch2").entry.track_number, 2);
        assert_eq!(doc.chapters[2].entry.track_number, 3);

        let defaults = MetadataDefaults {
            track_offset_override: 2,
            ..MetadataDefaults::default()
        };
        let opts = TranscriptParseOptions::from_metadata_defaults(&defaults);
        let overridden = parse_transcript_str(no_preface, &opts).expect("parse with override");
        assert_eq!(overridden.derived_track_offset, 0);
        assert_eq!(overridden.effective_track_offset, 2);
        assert_eq!(
            overridden
                .chapter_by_number(1)
                .expect("ch1")
                .entry
                .track_number,
            3
        );
        assert_eq!(overridden.chapters[2].entry.track_number, 5);

        doc.apply_track_offset_override(Some(1));
        assert_eq!(doc.effective_track_offset, 1);
        assert_eq!(doc.chapter_by_number(2).expect("ch2").entry.track_number, 3);
    }

    #[test]
    fn track_offset_handles_multiple_frontmatter_sections() {
        let multi_front = "Vorwort\nA.\n\nEinleitung\nB.\n\nKapitel 1\nC.\n\nEpilog\nD.\n";
        let multi =
            parse_transcript_str(multi_front, &TranscriptParseOptions::default()).expect("parse");
        assert_eq!(multi.derived_track_offset, 2);
        assert_eq!(multi.chapters[0].entry.track_number, 1);
        assert_eq!(multi.chapters[1].entry.track_number, 2);
        assert_eq!(multi.chapters[2].entry.track_number, 3);
        assert_eq!(multi.chapters[3].entry.track_number, 4);
    }

    #[test]
    fn parser_supports_markdown_subtitles_english_and_avoids_prose_false_positives() {
        let text = "\
# Preface\n\
Opening words.\n\
Vorwort ist in diesem Satz kein Kapitel.\n\
Freie Gedanken sind hier einfach Teil des Textes.\n\
\n\
## Chapter 1: The Beginning\n\
Kapitel 1 zeigt eine normale Textzeile.\n\
\n\
## Kapitel 3 - Der Weg\n\
Kapitel 3 - Der Weg\n\
Text von Kapitel 3.\n\
Bonus:\n\
Bonus-Text.\n\
\n\
### Epilogue\n\
Closing words.\n";

        let doc = parse_transcript_str(text, &TranscriptParseOptions::default()).expect("parse");
        assert_eq!(doc.chapters.len(), 4);
        assert_eq!(doc.derived_track_offset, 1);
        assert_eq!(doc.chapters[0].entry.canonical_title, "Preface");
        assert_eq!(
            doc.chapters[1].entry.canonical_title,
            "Chapter 1: The Beginning"
        );
        assert_eq!(
            doc.chapters[1].entry.subtitle.as_deref(),
            Some("The Beginning")
        );
        assert_eq!(doc.chapters[2].entry.canonical_title, "Kapitel 3: Der Weg");
        assert!(doc.chapters[2].entry.has_bonus_section);
        assert_eq!(doc.chapters[3].entry.kind, ChapterKind::BackMatter);
        assert!(doc.warnings.iter().any(|w| matches!(
            w,
            TranscriptWarning::RepeatedAdjacentHeading { heading } if heading == "Kapitel 3 - Der Weg"
        )));
        assert!(doc.warnings.iter().any(|w| matches!(
            w,
            TranscriptWarning::ChapterNumberingGap {
                after_chapter: 1,
                before_chapter: 3,
            }
        )));
        let toc_prompt = doc.format_toc_for_prompt();
        assert!(toc_prompt.contains("[0] Preface (Track 1)"));
        assert!(toc_prompt.contains("[2] Kapitel 3 - Der Weg (Track 4)"));
    }

    #[test]
    fn parse_transcript_rejects_empty_and_headingless_text() {
        assert!(matches!(
            parse_transcript_str("   \r\n ", &TranscriptParseOptions::default()),
            Err(TranscriptError::EmptyTranscript)
        ));
        assert!(matches!(
            parse_transcript_str(
                "Nur ein Absatz ohne Titel.",
                &TranscriptParseOptions::default()
            ),
            Err(TranscriptError::NoChaptersFound)
        ));
    }

    fn oauth_test_doc_ref(base: &str) -> GoogleDocRef {
        GoogleDocRef {
            original_url: format!("{base}/document/d/doc_123/edit"),
            doc_id: "doc_123".to_owned(),
            export_url: format!("{base}/export"),
        }
    }

    fn oauth_test_stored(expires_at_unix: u64, access: &str) -> StoredGoogleOAuth {
        StoredGoogleOAuth {
            schema_version: crate::google_oauth::GOOGLE_OAUTH_STORAGE_SCHEMA_VERSION,
            client_id: "1234567890-abcdef.apps.googleusercontent.com".to_owned(),
            client_secret: Some("csec".to_owned()),
            access_token: access.to_owned(),
            refresh_token: Some("1//rt-1".to_owned()),
            expires_at_unix,
            scope: crate::google_oauth::GOOGLE_DRIVE_READONLY_SCOPE.to_owned(),
        }
    }

    #[tokio::test]
    async fn public_google_doc_never_touches_oauth_store() {
        use crate::google_oauth::InMemoryGoogleOAuthStore;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/export"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/plain; charset=utf-8")
                    .set_body_string("Vorwort\nÖffentlich.\n"),
            )
            .mount(&server)
            .await;

        let store = InMemoryGoogleOAuthStore::empty();
        let auth = GoogleDocAuth::with_endpoints(
            &store,
            GoogleOAuthEndpoints {
                drive_export_base_url: format!("{}/drive/v3/files", server.uri()),
                ..GoogleOAuthEndpoints::default()
            },
        );
        let raw = fetch_google_doc_ref_with_oauth(
            oauth_test_doc_ref(&server.uri()),
            &FetchOptions::default(),
            Some(&auth),
        )
        .await
        .expect("public doc succeeds");
        assert_eq!(raw.text, "Vorwort\nÖffentlich.\n");
        assert_eq!(store.access_count(), 0);
    }

    #[tokio::test]
    async fn private_google_doc_falls_back_to_drive_export_with_valid_token() {
        use crate::google_oauth::{InMemoryGoogleOAuthStore, current_unix_secs};
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/export"))
            .respond_with(ResponseTemplate::new(302).insert_header(
                "location",
                "https://accounts.google.com/ServiceLogin?continue=x",
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc_123/export"))
            .and(query_param("mimeType", "text/plain"))
            .and(header("authorization", "Bearer ya29.valid"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/plain; charset=utf-8")
                    .set_body_string("\u{FEFF}Vorwort\r\nPrivat.\r\n"),
            )
            .mount(&server)
            .await;

        let store = InMemoryGoogleOAuthStore::with_stored(oauth_test_stored(
            current_unix_secs() + 600,
            "ya29.valid",
        ));
        let auth = GoogleDocAuth::with_endpoints(
            &store,
            GoogleOAuthEndpoints {
                drive_export_base_url: format!("{}/drive/v3/files", server.uri()),
                ..GoogleOAuthEndpoints::default()
            },
        );
        let raw = fetch_google_doc_ref_with_oauth(
            oauth_test_doc_ref(&server.uri()),
            &FetchOptions::default(),
            Some(&auth),
        )
        .await
        .expect("private doc succeeds via oauth");
        assert_eq!(raw.text, "Vorwort\nPrivat.\n");
    }

    #[tokio::test]
    async fn private_google_doc_refreshes_on_expiry_and_retries_once_on_401() {
        use crate::google_oauth::{InMemoryGoogleOAuthStore, current_unix_secs};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/export"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc_123/export"))
            .and(header("authorization", "Bearer ya29.stale"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.refreshed",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/doc_123/export"))
            .and(header("authorization", "Bearer ya29.refreshed"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/plain")
                    .set_body_string("Kapitel 1\nRefreshed.\n"),
            )
            .mount(&server)
            .await;

        let endpoints = GoogleOAuthEndpoints {
            token_url: format!("{}/token", server.uri()),
            drive_export_base_url: format!("{}/drive/v3/files", server.uri()),
            ..GoogleOAuthEndpoints::default()
        };
        let store = InMemoryGoogleOAuthStore::with_stored(oauth_test_stored(
            current_unix_secs() + 600,
            "ya29.stale",
        ));
        let auth = GoogleDocAuth::with_endpoints(&store, endpoints.clone());
        let raw = fetch_google_doc_ref_with_oauth(
            oauth_test_doc_ref(&server.uri()),
            &FetchOptions::default(),
            Some(&auth),
        )
        .await
        .expect("retry after 401 succeeds");
        assert_eq!(raw.text, "Kapitel 1\nRefreshed.\n");

        let expired_store = InMemoryGoogleOAuthStore::with_stored(oauth_test_stored(1, "ya29.old"));
        let auth_exp = GoogleDocAuth::with_endpoints(&expired_store, endpoints);
        let raw_exp = fetch_google_doc_ref_with_oauth(
            oauth_test_doc_ref(&server.uri()),
            &FetchOptions::default(),
            Some(&auth_exp),
        )
        .await
        .expect("refresh on expiry succeeds");
        assert_eq!(raw_exp.text, "Kapitel 1\nRefreshed.\n");
    }

    #[tokio::test]
    async fn private_google_doc_reports_missing_token_keyring_unavailable_and_drive_403() {
        use crate::google_oauth::InMemoryGoogleOAuthStore;
        use crate::keyring::SimulatedKeyringFailure;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/export"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let empty_store = InMemoryGoogleOAuthStore::empty();
        let auth_empty = GoogleDocAuth::new(&empty_store);
        let err_missing = fetch_google_doc_ref_with_oauth(
            oauth_test_doc_ref(&server.uri()),
            &FetchOptions::default(),
            Some(&auth_empty),
        )
        .await
        .expect_err("missing token");
        assert!(matches!(
            err_missing,
            TranscriptError::AuthenticationRequired { .. }
        ));
        assert!(err_missing.to_string().contains("google-auth login"));

        let unavail_store = InMemoryGoogleOAuthStore::failing(
            SimulatedKeyringFailure::Unavailable("kein D-Bus".to_owned()),
        );
        let auth_unavail = GoogleDocAuth::new(&unavail_store);
        let err_unavail = fetch_google_doc_ref_with_oauth(
            oauth_test_doc_ref(&server.uri()),
            &FetchOptions::default(),
            Some(&auth_unavail),
        )
        .await
        .expect_err("unavailable keyring");
        assert!(matches!(
            err_unavail,
            TranscriptError::OAuthKeyringUnavailable { .. }
        ));

        let size_err = classify_drive_forbidden_error(
            "https://docs.google.com/document/d/x",
            r#"{"error":{"errors":[{"reason":"exportSizeLimitExceeded"}]}}"#,
        );
        assert!(matches!(
            size_err,
            TranscriptError::DriveExportSizeLimitExceeded { .. }
        ));
        let api_err = classify_drive_forbidden_error(
            "https://docs.google.com/document/d/x",
            r#"{"error":{"errors":[{"reason":"accessNotConfigured"}]}}"#,
        );
        assert!(matches!(
            api_err,
            TranscriptError::DriveApiAccessDenied { reason, .. } if reason == "accessNotConfigured"
        ));
    }

    fn docs_test_stored(expires_at_unix: u64, access: &str) -> StoredGoogleOAuth {
        StoredGoogleOAuth {
            scope: crate::google_oauth::GOOGLE_DOCS_READONLY_SCOPE.to_owned(),
            ..oauth_test_stored(expires_at_unix, access)
        }
    }

    fn lines_to_docs_paragraphs(lines: &[&str]) -> Vec<serde_json::Value> {
        lines
            .iter()
            .map(|line| {
                serde_json::json!({
                    "paragraph": {
                        "elements": [{ "textRun": { "content": format!("{line}\n") } }]
                    }
                })
            })
            .collect()
    }

    fn build_multitab_antichrist_json() -> serde_json::Value {
        let normalized = normalize_transcript_text(ANTICHRIST_FIXTURE);
        let lines: Vec<&str> = normalized.trim_end_matches('\n').split('\n').collect();
        let split_ch1 = lines
            .iter()
            .position(|line| line.starts_with("I") && !line.contains(':'))
            .expect("split ch1");
        let split_ch25 = lines
            .iter()
            .position(|line| *line == "Kapitel 25")
            .expect("split ch25")
            .saturating_sub(1);
        serde_json::json!({
            "title": "Der Antichrist",
            "tabs": [
                {
                    "tabProperties": { "tabId": "t.0", "title": "Vorwort" },
                    "documentTab": {
                        "body": { "content": lines_to_docs_paragraphs(&lines[..split_ch1]) }
                    },
                    "childTabs": [{
                        "tabProperties": { "tabId": "t.1", "title": "Kapitel 1-15" },
                        "documentTab": {
                            "body": { "content": lines_to_docs_paragraphs(&lines[split_ch1..split_ch25]) }
                        }
                    }]
                },
                {
                    "tabProperties": { "tabId": "t.2", "title": "Kapitel 25-58" },
                    "documentTab": {
                        "body": {
                            "content": lines_to_docs_paragraphs(&lines[split_ch25..])
                        }
                    }
                }
            ]
        })
    }

    fn mock_docs_endpoints(base: &str) -> GoogleOAuthEndpoints {
        GoogleOAuthEndpoints {
            token_url: format!("{base}/token"),
            drive_export_base_url: format!("{base}/drive/v3/files"),
            docs_api_base_url: format!("{base}/docs/v1/documents"),
            ..GoogleOAuthEndpoints::default()
        }
    }

    #[tokio::test]
    async fn docs_api_multitab_matches_plain_text_parser_output() {
        use crate::google_oauth::{InMemoryGoogleOAuthStore, current_unix_secs};
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/export"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc_123"))
            .and(query_param("includeTabsContent", "true"))
            .and(query_param(
                "suggestionsViewMode",
                "PREVIEW_WITHOUT_SUGGESTIONS",
            ))
            .and(header("authorization", "Bearer ya29.docs"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(build_multitab_antichrist_json()),
            )
            .mount(&server)
            .await;

        let store = InMemoryGoogleOAuthStore::with_stored(docs_test_stored(
            current_unix_secs() + 600,
            "ya29.docs",
        ));
        let auth = GoogleDocAuth::with_endpoints(&store, mock_docs_endpoints(&server.uri()));
        let raw = fetch_google_doc_ref_with_oauth(
            oauth_test_doc_ref(&server.uri()),
            &FetchOptions::default(),
            Some(&auth),
        )
        .await
        .expect("docs api fetch succeeds");

        let from_docs = parse_transcript(&raw, &TranscriptParseOptions::default()).expect("parse");
        let from_plain =
            parse_transcript_str(ANTICHRIST_FIXTURE, &TranscriptParseOptions::default())
                .expect("plain parse");
        assert_eq!(from_docs.book_title, from_plain.book_title);
        assert_eq!(
            from_docs.derived_track_offset,
            from_plain.derived_track_offset
        );
        assert_eq!(
            from_docs.effective_track_offset,
            from_plain.effective_track_offset
        );
        assert_eq!(
            from_docs.removed_prompt_blocks,
            from_plain.removed_prompt_blocks
        );
        assert_eq!(from_docs.warnings, from_plain.warnings);
        assert_eq!(from_docs.chapters, from_plain.chapters);
        let requests = server.received_requests().await.expect("requests");
        assert!(
            requests
                .iter()
                .all(|req| !req.url.path().starts_with("/drive/")),
            "Docs API scope darf Drive Export-API nicht aufrufen"
        );
    }

    #[tokio::test]
    async fn docs_api_refreshes_on_expiry_and_retries_once_on_401() {
        use crate::google_oauth::{InMemoryGoogleOAuthStore, current_unix_secs};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/export"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc_123"))
            .and(header("authorization", "Bearer ya29.stale"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.fresh-docs",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc_123"))
            .and(header("authorization", "Bearer ya29.fresh-docs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tabs": [{
                    "documentTab": {
                        "body": { "content": lines_to_docs_paragraphs(&["Kapitel 1", "Docs Refreshed."]) }
                    }
                }]
            })))
            .mount(&server)
            .await;

        let endpoints = mock_docs_endpoints(&server.uri());
        let stale_store = InMemoryGoogleOAuthStore::with_stored(docs_test_stored(
            current_unix_secs() + 600,
            "ya29.stale",
        ));
        let auth_stale = GoogleDocAuth::with_endpoints(&stale_store, endpoints.clone());
        let raw_retry = fetch_google_doc_ref_with_oauth(
            oauth_test_doc_ref(&server.uri()),
            &FetchOptions::default(),
            Some(&auth_stale),
        )
        .await
        .expect("docs api retry succeeds");
        assert_eq!(raw_retry.text, "Kapitel 1\nDocs Refreshed.\n");

        let expired_store = InMemoryGoogleOAuthStore::with_stored(docs_test_stored(1, "ya29.old"));
        let auth_exp = GoogleDocAuth::with_endpoints(&expired_store, endpoints);
        let raw_exp = fetch_google_doc_ref_with_oauth(
            oauth_test_doc_ref(&server.uri()),
            &FetchOptions::default(),
            Some(&auth_exp),
        )
        .await
        .expect("docs api expiry refresh succeeds");
        assert_eq!(raw_exp.text, "Kapitel 1\nDocs Refreshed.\n");
    }

    #[tokio::test]
    async fn docs_api_applies_size_limit_to_extracted_text() {
        use crate::google_oauth::{InMemoryGoogleOAuthStore, current_unix_secs};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/export"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let auth_store = InMemoryGoogleOAuthStore::with_stored(docs_test_stored(
            current_unix_secs() + 600,
            "ya29.docs",
        ));
        let auth = GoogleDocAuth::with_endpoints(&auth_store, mock_docs_endpoints(&server.uri()));

        // JSON größer als max_bytes, extrahierter Text aber <= max_bytes -> OK.
        let small_text_big_json = format!(
            "{{\"tabs\":[{{\"documentTab\":{{\"body\":{{\"content\":[{{\"paragraph\":{{\"elements\":[{{\"textRun\":{{\"content\":\"OK\\n\"}}}}]}}}}]}}}}}}]}}{}",
            " ".repeat(120)
        );
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc_123"))
            .respond_with(ResponseTemplate::new(200).set_body_string(small_text_big_json))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let opts = FetchOptions {
            max_bytes: 50,
            ..FetchOptions::default()
        };
        let raw_ok =
            fetch_google_doc_ref_with_oauth(oauth_test_doc_ref(&server.uri()), &opts, Some(&auth))
                .await
                .expect("json overhead allowed");
        assert_eq!(raw_ok.text, "OK\n");

        // Extrahierter Text > max_bytes -> TooLarge.
        let long_text_json = serde_json::json!({
            "tabs": [{
                "documentTab": {
                    "body": { "content": lines_to_docs_paragraphs(&[&"A".repeat(80)]) }
                }
            }]
        });
        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(long_text_json))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert!(matches!(
            fetch_google_doc_ref_with_oauth(oauth_test_doc_ref(&server.uri()), &opts, Some(&auth))
                .await,
            Err(TranscriptError::TooLarge { max_bytes: 50, .. })
        ));
    }

    #[tokio::test]
    async fn docs_api_handles_invalid_json_404_and_403_classification() {
        use crate::google_oauth::{InMemoryGoogleOAuthStore, current_unix_secs};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/export"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let auth_store = InMemoryGoogleOAuthStore::with_stored(docs_test_stored(
            current_unix_secs() + 600,
            "ya29.docs",
        ));
        let auth = GoogleDocAuth::with_endpoints(&auth_store, mock_docs_endpoints(&server.uri()));

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc_123"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{broken"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert!(matches!(
            fetch_google_doc_ref_with_oauth(
                oauth_test_doc_ref(&server.uri()),
                &FetchOptions::default(),
                Some(&auth)
            )
            .await,
            Err(TranscriptError::DocsApiInvalidResponse { .. })
        ));

        Mock::given(method("GET"))
            .and(path("/docs/v1/documents/doc_123"))
            .respond_with(ResponseTemplate::new(404))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert!(matches!(
            fetch_google_doc_ref_with_oauth(
                oauth_test_doc_ref(&server.uri()),
                &FetchOptions::default(),
                Some(&auth)
            )
            .await,
            Err(TranscriptError::DocumentNotFound { .. })
        ));

        let svc_err = classify_docs_api_forbidden_error(
            "https://docs.google.com/document/d/x",
            r#"{"error":{"status":"PERMISSION_DENIED","details":[{"reason":"SERVICE_DISABLED"}]}}"#,
        );
        assert!(matches!(
            svc_err,
            TranscriptError::DocsApiAccessDenied { reason, .. } if reason == "SERVICE_DISABLED"
        ));
        let perm_err = classify_docs_api_forbidden_error(
            "https://docs.google.com/document/d/x",
            r#"{"error":{"status":"PERMISSION_DENIED","message":"denied"}}"#,
        );
        assert!(matches!(
            perm_err,
            TranscriptError::DocsApiAccessDenied { reason, .. } if reason == "PERMISSION_DENIED"
        ));
    }

    const MORGENROETHE_FIXTURE: &str = "\u{FEFF}Morgenröthe - \r\n\
Gedanken über die moralischen Vorurtheile\r\n\
\r\n\
Vereinfachte Zusammenfassung und freie Gedanken von\r\n\
\r\n\
Gemini 4 Carbon (Denktiefe \"High\")\r\n\
\r\n\
I:\r\n\
Prompt 1:\r\n\
—----------\r\n\
Bitte erzähle nur den Teil (Vorrede, Kapitel 1) des Buches.\r\n\
Beginne jedes Kapitel mit:\r\n\
„Morgenröthe - Gedanken über die moralischen Vorurtheile - Vorrede - Kapitel [Nummer]“\r\n\
\r\n\
Prompt 2:\r\n\
—----------\r\n\
Bisheriger Gesprächsverlauf für dieses Kapitel bisher zwischen Dir und mir:\r\n\
Ich: Zum Schluss, wie immer, eine Bonusrunde.\r\n\
Morgenröthe - Gedanken über die moralischen Vorurtheile \r\n\
Vorrede \r\n\
Kapitel 1\r\n\
\r\n\
Wer dieses Buch aufschlägt, steigt hinab unter die Erde.\r\n\
\r\n\
Freie Gedanken der künstlichen Intelligenz\r\n\
\r\n\
Gedanken zur Vorrede.\r\n\
\r\n\
I\r\n\
Prompt 1:\r\n\
—----------\r\n\
\r\n\
Prompt 2:\r\n\
—----------\r\n";

    fn assert_morgenroethe_first_entry(entry: &ChapterEntry) {
        assert_eq!(entry.kind, ChapterKind::Chapter(1));
        assert_eq!(entry.chapter_number, Some(1));
        assert_eq!(entry.part_title.as_deref(), Some("Vorrede"));
        assert_eq!(entry.canonical_title, "Vorrede - Kapitel 1");
        assert_eq!(
            entry.book_title.as_deref(),
            Some("Morgenröthe - Gedanken über die moralischen Vorurtheile")
        );
        assert_eq!(entry.track_number, 1);
        assert!(entry.has_bonus_section);
    }

    #[test]
    fn morgenroethe_fixture_preserves_book_title_and_part_without_prompt_loss() {
        let doc = parse_transcript_str(MORGENROETHE_FIXTURE, &TranscriptParseOptions::default())
            .expect("morgenroethe should parse");

        assert_eq!(doc.chapters.len(), 1);
        assert_eq!(doc.derived_track_offset, 0);
        assert_eq!(doc.effective_track_offset, 0);
        assert_eq!(
            doc.book_title.as_deref(),
            Some("Morgenröthe - Gedanken über die moralischen Vorurtheile")
        );

        assert_morgenroethe_first_entry(&doc.chapters[0].entry);
        assert!(doc.chapters[0].body.contains("unter die Erde."));
        assert!(!doc.chapters[0].full_text().contains("Prompt 1:"));
    }

    const MULTIPART_BOOK_FIXTURE: &str = "\
Morgenröthe - Gedanken über die moralischen Vorurtheile\n\
Vorrede\n\
Kapitel 1\n\
Vorrede eins.\n\
\n\
Morgenröthe - Gedanken über die moralischen Vorurtheile\n\
Vorrede\n\
Kapitel 2\n\
Vorrede zwei.\n\
\n\
Morgenröthe - Gedanken über die moralischen Vorurtheile\n\
Buch 1\n\
Kapitel 1\n\
Buch eins, Kapitel eins.\n\
\n\
Morgenröthe - Gedanken über die moralischen Vorurtheile - Buch 1 - Kapitel 2\n\
Buch eins, Kapitel zwei.\n\
\n\
Erstes Buch\n\
Kapitel 1\n\
Erstes Buch eins.\n\
\n\
Buch 2\n\
Kapitel 1\n\
Buch zwei eins.\n\
\n\
Kapitel 2\n\
Buch zwei zwei.\n\
\n\
Kapitel 4\n\
Buch zwei vier.\n";

    #[test]
    fn multipart_book_avoids_collisions_tracks_parts_and_groups_gaps() {
        let doc = parse_transcript_str(MULTIPART_BOOK_FIXTURE, &TranscriptParseOptions::default())
            .expect("multipart doc should parse");
        assert_eq!(doc.chapters.len(), 8);
        assert!(
            !doc.warnings
                .iter()
                .any(|w| matches!(w, TranscriptWarning::DuplicateChapter { .. }))
        );

        let titles: Vec<&str> = doc
            .chapters
            .iter()
            .map(|c| c.entry.canonical_title.as_str())
            .collect();
        assert_eq!(
            titles,
            vec![
                "Vorrede - Kapitel 1",
                "Vorrede - Kapitel 2",
                "Buch 1 - Kapitel 1",
                "Buch 1 - Kapitel 2",
                "Erstes Buch - Kapitel 1",
                "Buch 2 - Kapitel 1",
                "Buch 2 - Kapitel 2",
                "Buch 2 - Kapitel 4",
            ]
        );
        let tracks: Vec<u32> = doc.chapters.iter().map(|c| c.entry.track_number).collect();
        assert_eq!(tracks, vec![1, 2, 3, 4, 5, 6, 7, 9]);
        assert!(doc.chapters.iter().all(|c| {
            c.entry.book_title.as_deref()
                == Some("Morgenröthe - Gedanken über die moralischen Vorurtheile")
        }));
        assert_eq!(doc.warnings.len(), 1);
        assert!(matches!(
            doc.warnings[0],
            TranscriptWarning::ChapterNumberingGap {
                after_chapter: 2,
                before_chapter: 4
            }
        ));
    }

    #[test]
    fn standalone_vorrede_stays_front_matter_and_header_fallback_propagates() {
        let standalone = "\
Morgenröthe - Gedanken über die moralischen Vorurtheile\n\
Vorrede\n\
Fließtext der Vorrede.\n\
\n\
Kapitel 1\n\
Erstes Kapitel.\n";
        let doc = parse_transcript_str(standalone, &TranscriptParseOptions::default())
            .expect("standalone vorrede");
        assert_eq!(doc.chapters.len(), 2);
        assert_eq!(doc.chapters[0].entry.kind, ChapterKind::FrontMatter);
        assert_eq!(doc.chapters[0].entry.part_title, None);
        assert_eq!(doc.chapters[0].entry.canonical_title, "Vorrede");
        assert_eq!(doc.derived_track_offset, 1);
        assert_eq!(doc.chapters[1].entry.track_number, 2);

        let header_only = "\
Morgenröthe - \n\
Gedanken über die moralischen Vorurtheile\n\
\n\
Einleitungstext des Herausgebers.\n\
\n\
Kapitel 1\n\
Text eins.\n\
\n\
Kapitel 2\n\
Text zwei.\n";
        let fallback_doc = parse_transcript_str(header_only, &TranscriptParseOptions::default())
            .expect("header fallback");
        let expected = "Morgenröthe - Gedanken über die moralischen Vorurtheile";
        assert_eq!(fallback_doc.book_title.as_deref(), Some(expected));
        assert!(
            fallback_doc
                .chapters
                .iter()
                .all(|c| c.entry.book_title.as_deref() == Some(expected))
        );
    }

    #[test]
    fn part_heading_detection_accepts_divisions_and_rejects_book_titles() {
        for valid in [
            "Vorrede",
            "Vorwort",
            "Nachwort",
            "Buch 1",
            "Buch II",
            "Teil 2",
            "Erstes Buch",
            "1. Buch",
            "2. Teil",
            "Book 1",
            "Part IV",
            "First Book",
            "Vorrede (Ausgabe 1886)",
        ] {
            assert!(
                is_part_heading_line(valid),
                "expected part heading: {valid}"
            );
        }
        for invalid in [
            "Buch der Lieder",
            "Morgenröthe",
            "Der Antichrist - Fluch auf das Christenthum",
            "Kapitel 1",
            "Buch 0",
            "I:",
        ] {
            assert!(
                !is_part_heading_line(invalid),
                "must not match as part heading: {invalid}"
            );
        }
    }

    #[test]
    fn header_fallback_does_not_merge_metadata_intro_line() {
        let text = "\
Morgenröthe -\n\
Vereinfachte Zusammenfassung und freie Gedanken von\n\
\n\
Einleitungstext.\n\
\n\
Kapitel 1\n\
Inhalt.\n";
        let doc = parse_transcript_str(text, &TranscriptParseOptions::default()).expect("parse");
        assert_eq!(doc.book_title.as_deref(), Some("Morgenröthe"));
    }
}

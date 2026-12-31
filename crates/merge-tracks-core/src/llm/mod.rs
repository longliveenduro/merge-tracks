//! Provider-agnostisches [`LlmAnalyzer`]-Trait, gemeinsames Datenmodell,
//! Gemini-REST-Client (Files API + Structured Outputs) und deterministischer Mock.
//!
//! Sämtliche API-Schlüssel werden ausschließlich über [`ApiKey`] gekapselt und
//! erscheinen niemals in `Debug`-Ausgaben, Logs, URLs oder Fehlermeldungen.

pub mod gemini;
pub mod mock;

use std::collections::HashSet;
use std::fmt::{self, Write as _};
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{MetadataDefaults, PausePolicy};
use crate::model::{AudioMetadata, BetweenTrackPause, SilenceInterval, TrackInfo};
use crate::snapper::SplitProposal;
use crate::transcript::ChapterEntry;

pub use gemini::{
    DEFAULT_GEMINI_API_BASE_URL, DEFAULT_GEMINI_MODEL, GEMINI_API_KEY_ENV, GEMINI_API_VERSION,
    GeminiAnalyzer, GeminiConfig, chapter_identification_response_schema,
    merge_suggestion_response_schema,
};
pub use mock::MockLlmAnalyzer;

/// Standard-MIME-Typ für hochgeladene MP3-Audiodateien.
pub const DEFAULT_AUDIO_MIME_TYPE: &str = "audio/mpeg";

/// Platzhalter für redigierte Geheimnisse in Logs, `Debug`-Ausgaben und Fehlern.
pub(crate) const REDACTED_MARKER: &str = "[REDACTED]";

/// Gekapselter API-Schlüssel ohne `Display`-, `Serialize`- oder Klartext-`Debug`-Ausgabe.
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    /// Validiert und kapselt einen API-Schlüssel (trimmt umschließenden Whitespace).
    pub fn new(raw: impl Into<String>) -> Result<Self, LlmError> {
        let trimmed = raw.into().trim().to_owned();
        if trimmed.is_empty() {
            return Err(LlmError::MissingApiKey {
                env_var: GEMINI_API_KEY_ENV,
            });
        }
        if trimmed.chars().any(is_disallowed_secret_char) {
            return Err(LlmError::InvalidConfig {
                field: "api_key",
                reason: "darf keine Steuerzeichen (z. B. CR, LF, NUL) enthalten".to_owned(),
            });
        }
        Ok(Self(trimmed))
    }

    /// Gibt den Schlüssel ausschließlich innerhalb des Crates (z. B. für HTTP-Header) frei.
    #[must_use]
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ApiKey").field(&REDACTED_MARKER).finish()
    }
}

fn is_disallowed_secret_char(ch: char) -> bool {
    ch == '\r' || ch == '\n' || ch == '\0'
}

/// Ersetzt jedes Vorkommen von `secret` im Text durch `"[REDACTED]"`.
#[must_use]
pub(crate) fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_owned();
    }
    text.replace(secret, REDACTED_MARKER)
}

/// Domänenfehler der LLM-Analyse-Schnittstelle und ihrer Provider-Implementierungen.
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    /// Der benötigte API-Schlüssel fehlt oder ist leer.
    #[error("API-Schlüssel fehlt: Umgebungsvariable '{env_var}' ist nicht gesetzt oder leer")]
    MissingApiKey {
        /// Name der erwarteten Umgebungsvariable.
        env_var: &'static str,
    },

    /// Die LLM-Client-Konfiguration enthält ungültige Werte.
    #[error("Ungültige LLM-Konfiguration für '{field}': {reason}")]
    InvalidConfig {
        /// Name des betroffenen Konfigurationsfelds.
        field: &'static str,
        /// Verständliche Begründung.
        reason: String,
    },

    /// Die Eingabedaten für einen Analyse-Aufruf sind unvollständig oder ungültig.
    #[error("Ungültige LLM-Eingabedaten: {reason}")]
    InvalidInput {
        /// Verständliche Begründung.
        reason: String,
    },

    /// Eine Audiodatei konnte vor dem Upload nicht gelesen werden.
    #[error("Audiodatei '{}' konnte nicht gelesen werden: {source}", path.display())]
    AudioRead {
        /// Pfad zur betroffenen Datei.
        path: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Der Upload einer Audiodatei zur Provider-Files-API ist fehlgeschlagen.
    #[error("Upload von '{}' fehlgeschlagen: {reason}", path.display())]
    FileUploadFailed {
        /// Pfad zur betroffenen Audiodatei.
        path: PathBuf,
        /// Redigierte Fehlerbeschreibung.
        reason: String,
    },

    /// Die serverseitige Verarbeitung einer hochgeladenen Datei schlug fehl.
    #[error("Verarbeitung der hochgeladenen Datei '{file_name}' fehlgeschlagen: {reason}")]
    FileProcessingFailed {
        /// Remote-Dateiname (z. B. `files/...`).
        file_name: String,
        /// Redigierte Fehlerbeschreibung.
        reason: String,
    },

    /// Das Warten auf den `ACTIVE`-Status einer Datei lief in einen Timeout.
    #[error(
        "Zeitüberschreitung beim Warten auf ACTIVE-Status von '{file_name}' nach {timeout_secs} s"
    )]
    FileProcessingTimeout {
        /// Remote-Dateiname (z. B. `files/...`).
        file_name: String,
        /// Konfiguriertes Limit in Sekunden.
        timeout_secs: u64,
    },

    /// Beim HTTP-Transport trat ein bereinigter Netzwerkfehler auf.
    #[error("HTTP-Transportfehler bei '{operation}': {reason}")]
    HttpTransport {
        /// Name der fehlgeschlagenen Operation.
        operation: &'static str,
        /// Redigierte Fehlerbeschreibung (ohne rohen `reqwest::Error`).
        reason: String,
    },

    /// Der HTTP-Endpunkt antwortete mit einem Fehlerstatus außerhalb `2xx`.
    #[error("API-Fehler bei '{operation}' (HTTP {status}): {message}")]
    ApiHttpStatus {
        /// Name der fehlgeschlagenen Operation.
        operation: &'static str,
        /// HTTP-Statuscode.
        status: u16,
        /// Redigierte Fehlermeldung.
        message: String,
    },

    /// Alle Wiederholungsversuche nach HTTP `429` wurden ausgeschöpft.
    #[error("API-Rate-Limit bei '{operation}' nach {attempts} Versuch(en): {message}")]
    RateLimited {
        /// Name der fehlgeschlagenen Operation.
        operation: &'static str,
        /// Gesamtzahl ausgeführter Versuche.
        attempts: u32,
        /// Redigierte Fehlermeldung.
        message: String,
    },

    /// Eine Anfrage überschritt das konfigurierte Zeitlimit.
    #[error("Zeitüberschreitung bei '{operation}' nach {timeout_secs} s")]
    Timeout {
        /// Name der fehlgeschlagenen Operation.
        operation: &'static str,
        /// Konfiguriertes Timeout in Sekunden.
        timeout_secs: u64,
    },

    /// Die API lieferte keinen verwertbaren Text-Kandidaten.
    #[error(
        "Leere LLM-Antwort bei '{operation}'{}",
        format_finish_reason(finish_reason.as_deref())
    )]
    EmptyResponse {
        /// Name der betroffenen Operation.
        operation: &'static str,
        /// Optionaler Abbruch- oder Blockierungsgrund.
        finish_reason: Option<String>,
    },

    /// Die strukturierte Antwort konnte nicht geparst oder validiert werden.
    #[error("Ungültige LLM-Antwort bei '{operation}': {reason}")]
    InvalidResponse {
        /// Name der betroffenen Operation.
        operation: &'static str,
        /// Verständliche Fehlerbeschreibung.
        reason: String,
    },

    /// Fehler aus dem [`MockLlmAnalyzer`] (z. B. injizierter Testfehler).
    #[error("Mock-LLM-Fehler: {reason}")]
    MockError {
        /// Fehlerbeschreibung.
        reason: String,
    },
}

fn format_finish_reason(reason: Option<&str>) -> String {
    match reason {
        Some(value) if !value.trim().is_empty() => format!(" (Grund: {value})"),
        _ => String::new(),
    }
}

/// Beschreibung einer Audiodatei als Eingabe für einen [`LlmAnalyzer`].
#[derive(Debug, Clone, PartialEq)]
pub struct AudioInput {
    /// Numerischer Track-Index (z. B. `1` für `track1.mp3`).
    pub track_index: u32,
    /// Lokaler Pfad zur Audiodatei.
    pub path: PathBuf,
    /// MIME-Typ der Audiodatei (Standard: `"audio/mpeg"`).
    pub mime_type: String,
    /// Optionale `ffprobe`-Dauer in Sekunden.
    pub duration_sec: Option<f64>,
    /// Optionale lokale Stille-Kandidaten aus `silencedetect`.
    pub silence_intervals: Vec<SilenceInterval>,
}

impl AudioInput {
    /// Erzeugt eine minimale [`AudioInput`]-Beschreibung für einen lokalen MP3-Pfad.
    #[must_use]
    pub fn from_path(track_index: u32, path: impl Into<PathBuf>) -> Self {
        Self {
            track_index,
            path: path.into(),
            mime_type: DEFAULT_AUDIO_MIME_TYPE.to_owned(),
            duration_sec: None,
            silence_intervals: Vec::new(),
        }
    }

    /// Übernimmt Pfad, Dauer und Stille-Intervalle direkt aus einem [`TrackInfo`].
    #[must_use]
    pub fn from_track_info(track: &TrackInfo) -> Self {
        Self {
            track_index: track.index,
            path: track.path.clone(),
            mime_type: DEFAULT_AUDIO_MIME_TYPE.to_owned(),
            duration_sec: Some(track.duration_sec),
            silence_intervals: track.silence_intervals.clone(),
        }
    }

    /// Prüft MIME-Typ, optionale Dauer und alle Stille-Intervalle auf Gültigkeit.
    pub fn validate(&self) -> Result<(), LlmError> {
        if self.mime_type.trim().is_empty() {
            return Err(LlmError::InvalidInput {
                reason: format!(
                    "MIME-Typ für Track {} darf nicht leer sein",
                    self.track_index
                ),
            });
        }
        if let Some(duration) = self.duration_sec
            && (!duration.is_finite() || duration < 0.0)
        {
            return Err(LlmError::InvalidInput {
                reason: format!(
                    "Dauer für Track {} muss endlich und >= 0 sein (gefunden: {duration})",
                    self.track_index
                ),
            });
        }
        for interval in &self.silence_intervals {
            interval.validate().map_err(|err| LlmError::InvalidInput {
                reason: format!(
                    "Ungültiges Stille-Intervall in Track {}: {err}",
                    self.track_index
                ),
            })?;
        }
        Ok(())
    }
}

/// Ergebnis von Schritt A: Kapitel-Erkennung über den ersten Track und das Inhaltsverzeichnis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChapterIdentification {
    /// Erkannter Buchtitel (z. B. `"Der Antichrist"`).
    pub book_title: String,
    /// Optional erkannte Kapitelnummer (z. B. `Some(58)` bei `Kapitel 58`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapter_number: Option<u32>,
    /// Erkannter Kapiteltitel (z. B. `"Kapitel 58"` oder `"Vorwort"`).
    pub chapter_title: String,
    /// Vorgeschlagener Dateiname ohne Dateiendung.
    pub output_basename: String,
    /// Optionaler nullbasierter Treffer-Index im übergebenen Inhaltsverzeichnis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_toc_index: Option<usize>,
    /// Kurze Begründung der Zuordnung für den Review-Schritt.
    #[serde(default)]
    pub reasoning: String,
}

impl ChapterIdentification {
    /// Validiert Pflichtfelder und den optionalen Inhaltsverzeichnis-Index.
    pub fn validate(&self, toc_len: usize) -> Result<(), LlmError> {
        ensure_non_empty_field("identify_chapter", "book_title", &self.book_title)?;
        ensure_non_empty_field("identify_chapter", "chapter_title", &self.chapter_title)?;
        ensure_non_empty_field("identify_chapter", "output_basename", &self.output_basename)?;
        if let Some(index) = self.matched_toc_index
            && index >= toc_len
        {
            return Err(LlmError::InvalidResponse {
                operation: "identify_chapter",
                reason: format!(
                    "matched_toc_index {index} liegt außerhalb des Inhaltsverzeichnisses (Länge: {toc_len})"
                ),
            });
        }
        Ok(())
    }
}

/// Eingabeanfrage für Schritt B: Vollanalyse aller Tracks inklusive Transcript und Richtlinien.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisRequest {
    /// Alle zu analysierenden Tracks in numerischer Ausgangsreihenfolge.
    pub tracks: Vec<AudioInput>,
    /// Vollständig gerendertes Prompt-Template.
    pub rendered_prompt: String,
    /// Optionales Ergebnis der vorgeschalteten Kapitel-Erkennung.
    pub chapter: Option<ChapterIdentification>,
    /// Optionaler extrahierter Kapiteltext (wird nur ergänzt, falls nicht im Prompt enthalten).
    pub transcript_excerpt: Option<String>,
    /// Aktive Pausen-Richtlinien.
    pub pause_policy: PausePolicy,
}

impl AnalysisRequest {
    /// Prüft Track-Liste, Eindeutigkeit der Indizes, Prompt-Text und Pausen-Richtlinien.
    pub fn validate(&self) -> Result<(), LlmError> {
        if self.tracks.is_empty() {
            return Err(LlmError::InvalidInput {
                reason: "Mindestens ein Audio-Track ist für die Analyse erforderlich".to_owned(),
            });
        }
        if self.rendered_prompt.trim().is_empty() {
            return Err(LlmError::InvalidInput {
                reason: "rendered_prompt darf nicht leer sein".to_owned(),
            });
        }
        self.pause_policy
            .validate()
            .map_err(|err| LlmError::InvalidInput {
                reason: err.to_string(),
            })?;
        validate_unique_audio_inputs(&self.tracks)
    }

    /// Liefert alle enthaltenen Track-Indizes in Anfrage-Reihenfolge.
    #[must_use]
    pub fn track_indices(&self) -> Vec<u32> {
        self.tracks.iter().map(|track| track.track_index).collect()
    }
}

/// Vom LLM vorgeschlagene ID3-Metadaten und Zieldateiname.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SuggestedMetadata {
    /// ID3-Tag `title`.
    pub title: String,
    /// ID3-Tag `album`.
    pub album: String,
    /// ID3-Tag `artist`.
    pub artist: String,
    /// ID3-Tag `album_artist`.
    pub album_artist: String,
    /// ID3-Tag `description`.
    pub description: String,
    /// Optionale 1-basierte ID3-Tracknummer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_number: Option<u32>,
    /// Vorgeschlagener Zieldateiname.
    pub output_filename: String,
}

impl SuggestedMetadata {
    /// Überführt den Metadaten-Vorschlag unter Berücksichtigung von Defaults in [`AudioMetadata`].
    #[must_use]
    pub fn into_audio_metadata(
        self,
        defaults: &MetadataDefaults,
        fallback_track_number: Option<u32>,
    ) -> AudioMetadata {
        AudioMetadata {
            title: self.title,
            album: fallback_if_blank(self.album, &defaults.album),
            artist: fallback_if_blank(self.artist, &defaults.artist),
            album_artist: fallback_if_blank(self.album_artist, &defaults.album_artist),
            description: self.description,
            track_number: self.track_number.or(fallback_track_number),
            output_filename: self.output_filename,
        }
    }
}

fn fallback_if_blank(preferred: String, fallback: &str) -> String {
    if preferred.trim().is_empty() {
        fallback.to_owned()
    } else {
        preferred
    }
}

/// Ungefilterter Merge-Vorschlag aus Schritt B (vor dem lokalen Silence-Snapping).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RawMergeSuggestion {
    /// Empfohlene Reihenfolge der Track-Indizes.
    pub track_order: Vec<u32>,
    /// Pausen zwischen aufeinanderfolgenden Tracks.
    #[serde(default)]
    pub between_track_pauses: Vec<BetweenTrackPause>,
    /// Vorgeschlagene interne Schnitt- und Pausenpunkte.
    #[serde(default)]
    pub internal_splits: Vec<SplitProposal>,
    /// Vorgeschlagene ID3-Metadaten und Zieldateiname.
    #[serde(default)]
    pub metadata: SuggestedMetadata,
    /// Optionale Hinweise der Analyse für den Review-Schritt.
    #[serde(default)]
    pub notes: Vec<String>,
}

impl RawMergeSuggestion {
    /// Prüft Track-Reihenfolge, Referenzen, Zeit-/Pausenwerte und Tracknummer.
    pub fn validate(&self, expected_track_indices: &[u32]) -> Result<(), LlmError> {
        let expected: HashSet<u32> = expected_track_indices.iter().copied().collect();
        if expected.is_empty() {
            return Err(LlmError::InvalidInput {
                reason: "expected_track_indices darf nicht leer sein".to_owned(),
            });
        }
        validate_track_order(&self.track_order, &expected)?;
        validate_suggested_pauses(&self.between_track_pauses, &expected)?;
        validate_suggested_splits(&self.internal_splits, &expected)?;
        if self.metadata.track_number == Some(0) {
            return Err(LlmError::InvalidResponse {
                operation: "analyze_merge_plan",
                reason: "metadata.track_number muss >= 1 sein".to_owned(),
            });
        }
        Ok(())
    }
}

/// Formatiert Inhaltsverzeichnis-Einträge kompakt für den Kapitel-Erkennungs-Prompt.
#[must_use]
pub fn format_toc_entries_for_prompt(toc: &[ChapterEntry]) -> String {
    let mut out = String::new();
    for (idx, entry) in toc.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = write!(
            out,
            "[{}] {} (Track {})",
            entry.toc_index, entry.heading, entry.track_number
        );
    }
    out
}

/// Formatiert die verfügbaren Audio-Tracks inklusive optionaler Dauer für `{{track_list}}`.
#[must_use]
pub fn format_track_list_for_prompt(tracks: &[AudioInput]) -> String {
    let mut out = String::new();
    for (idx, track) in tracks.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let label = track
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("audio.mp3");
        match track.duration_sec {
            Some(duration) => {
                let _ = write!(
                    out,
                    "- Track {}: {} ({duration:.2} s)",
                    track.track_index, label
                );
            }
            None => {
                let _ = write!(out, "- Track {}: {}", track.track_index, label);
            }
        }
    }
    out
}

/// Formatiert die Stille-Intervalle je Track kompakt für `{{silence_candidates}}`.
#[must_use]
pub fn format_silence_candidates_for_prompt(tracks: &[AudioInput]) -> String {
    let mut out = String::new();
    for (idx, track) in tracks.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if track.silence_intervals.is_empty() {
            let _ = write!(out, "- Track {}: (keine Stille erkannt)", track.track_index);
            continue;
        }
        let formatted: Vec<String> = track
            .silence_intervals
            .iter()
            .map(|interval| {
                format!(
                    "{:.2} s ({:.2}–{:.2} s, {:.2} s)",
                    interval.mid_sec, interval.start_sec, interval.end_sec, interval.duration_sec
                )
            })
            .collect();
        let _ = write!(
            out,
            "- Track {}: [{}]",
            track.track_index,
            formatted.join(", ")
        );
    }
    out
}

/// Provider-agnostisches asynchrones Trait für die multimodale Kapitel- und Pausenanalyse.
#[async_trait::async_trait]
pub trait LlmAnalyzer: Send + Sync {
    /// Kurzer Bezeichner des Backends (z. B. `"gemini"` oder `"mock"`).
    fn provider_name(&self) -> &'static str;

    /// Schritt A: Erkennt Buchtitel, Kapitel und TOC-Zuordnung aus dem ersten Track.
    async fn identify_chapter(
        &self,
        first_track: &AudioInput,
        toc: &[ChapterEntry],
    ) -> Result<ChapterIdentification, LlmError>;

    /// Schritt B: Erstellt den ungefilterten Merge- und Pausenvorschlag für alle Tracks.
    async fn analyze_merge_plan(
        &self,
        request: &AnalysisRequest,
    ) -> Result<RawMergeSuggestion, LlmError>;
}

fn ensure_non_empty_field(
    operation: &'static str,
    field: &'static str,
    value: &str,
) -> Result<(), LlmError> {
    if value.trim().is_empty() {
        return Err(LlmError::InvalidResponse {
            operation,
            reason: format!("Pflichtfeld '{field}' darf nicht leer sein"),
        });
    }
    Ok(())
}

fn validate_unique_audio_inputs(tracks: &[AudioInput]) -> Result<(), LlmError> {
    let mut seen = HashSet::with_capacity(tracks.len());
    for track in tracks {
        track.validate()?;
        if !seen.insert(track.track_index) {
            return Err(LlmError::InvalidInput {
                reason: format!(
                    "Doppelter Track-Index {} in AnalysisRequest",
                    track.track_index
                ),
            });
        }
    }
    Ok(())
}

fn validate_track_order(track_order: &[u32], expected: &HashSet<u32>) -> Result<(), LlmError> {
    if track_order.is_empty() {
        return Err(LlmError::InvalidResponse {
            operation: "analyze_merge_plan",
            reason: "track_order darf nicht leer sein".to_owned(),
        });
    }
    let mut seen = HashSet::with_capacity(track_order.len());
    for &track_index in track_order {
        if !expected.contains(&track_index) {
            return Err(LlmError::InvalidResponse {
                operation: "analyze_merge_plan",
                reason: format!("track_order enthält unbekannten Track-Index {track_index}"),
            });
        }
        if !seen.insert(track_index) {
            return Err(LlmError::InvalidResponse {
                operation: "analyze_merge_plan",
                reason: format!("track_order enthält doppelten Track-Index {track_index}"),
            });
        }
    }
    if seen.len() != expected.len() {
        return Err(LlmError::InvalidResponse {
            operation: "analyze_merge_plan",
            reason: format!(
                "track_order ist unvollständig ({} statt {} Tracks)",
                seen.len(),
                expected.len()
            ),
        });
    }
    Ok(())
}

fn validate_suggested_pauses(
    pauses: &[BetweenTrackPause],
    expected: &HashSet<u32>,
) -> Result<(), LlmError> {
    for pause in pauses {
        if !expected.contains(&pause.after_track_index) {
            return Err(LlmError::InvalidResponse {
                operation: "analyze_merge_plan",
                reason: format!(
                    "between_track_pauses verweist auf unbekannten Track-Index {}",
                    pause.after_track_index
                ),
            });
        }
        ensure_non_negative_finite("between_track_pauses.duration_sec", pause.duration_sec)?;
    }
    Ok(())
}

fn validate_suggested_splits(
    splits: &[SplitProposal],
    expected: &HashSet<u32>,
) -> Result<(), LlmError> {
    for split in splits {
        if !expected.contains(&split.track_index) {
            return Err(LlmError::InvalidResponse {
                operation: "analyze_merge_plan",
                reason: format!(
                    "internal_splits verweist auf unbekannten Track-Index {}",
                    split.track_index
                ),
            });
        }
        ensure_non_negative_finite("internal_splits.llm_timestamp_sec", split.llm_timestamp_sec)?;
        ensure_non_negative_finite(
            "internal_splits.pause_duration_sec",
            split.pause_duration_sec,
        )?;
    }
    Ok(())
}

fn ensure_non_negative_finite(field: &'static str, value: f64) -> Result<(), LlmError> {
    if !value.is_finite() || value < 0.0 {
        return Err(LlmError::InvalidResponse {
            operation: "analyze_merge_plan",
            reason: format!("'{field}' muss endlich und >= 0 sein (gefunden: {value})"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::ChapterKind;

    fn sample_toc_entry() -> ChapterEntry {
        ChapterEntry {
            toc_index: 0,
            kind: ChapterKind::FrontMatter,
            chapter_number: None,
            heading: "Vorwort".to_owned(),
            canonical_title: "Vorwort".to_owned(),
            subtitle: None,
            annotation: None,
            book_title: Some("Der Antichrist".to_owned()),
            part_title: None,
            track_number: 1,
            has_bonus_section: false,
            bonus_heading: None,
            alternative_count: 0,
        }
    }

    #[test]
    fn api_key_redacts_debug_and_rejects_empty_or_control_chars() {
        let key = ApiKey::new("  super-secret-token  ").expect("valid key");
        assert_eq!(key.expose(), "super-secret-token");
        let debug_text = format!("{key:?}");
        assert!(!debug_text.contains("super-secret-token"));
        assert!(debug_text.contains(REDACTED_MARKER));

        assert!(matches!(
            ApiKey::new("   "),
            Err(LlmError::MissingApiKey { .. })
        ));
        assert!(matches!(
            ApiKey::new("bad\nkey"),
            Err(LlmError::InvalidConfig { .. })
        ));
        assert_eq!(
            redact_secret("Fehler mit super-secret-token hier", key.expose()),
            "Fehler mit [REDACTED] hier"
        );
    }

    #[test]
    fn audio_input_from_track_info_and_validation() {
        let silence = SilenceInterval::from_bounds(2.0, 3.0).expect("valid silence");
        let info = TrackInfo {
            index: 2,
            path: PathBuf::from("track2.mp3"),
            duration_sec: 12.5,
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            codec: Some("mp3".to_owned()),
            bitrate_bps: Some(320_000),
            silence_intervals: vec![silence],
        };
        let input = AudioInput::from_track_info(&info);
        assert_eq!(input.track_index, 2);
        assert_eq!(input.mime_type, DEFAULT_AUDIO_MIME_TYPE);
        assert_eq!(input.duration_sec, Some(12.5));
        assert!(input.validate().is_ok());

        let mut bad = input.clone();
        bad.duration_sec = Some(-1.0);
        assert!(matches!(bad.validate(), Err(LlmError::InvalidInput { .. })));
    }

    #[test]
    fn chapter_identification_and_suggestion_validate_invariants() {
        let valid_chapter = ChapterIdentification {
            book_title: "Der Antichrist".to_owned(),
            chapter_number: Some(1),
            chapter_title: "Kapitel 1".to_owned(),
            output_basename: "Der Antichrist - Kapitel 1".to_owned(),
            matched_toc_index: Some(0),
            reasoning: "Genannt am Anfang".to_owned(),
        };
        assert!(valid_chapter.validate(1).is_ok());
        assert!(matches!(
            valid_chapter.validate(0),
            Err(LlmError::InvalidResponse { .. })
        ));

        let suggestion = RawMergeSuggestion {
            track_order: vec![1, 2],
            between_track_pauses: vec![BetweenTrackPause {
                after_track_index: 1,
                duration_sec: 1.5,
                reason: "Pause".to_owned(),
            }],
            internal_splits: vec![SplitProposal::new(1, 3.5, 2.0)],
            metadata: SuggestedMetadata {
                title: "Kapitel 1".to_owned(),
                ..SuggestedMetadata::default()
            },
            notes: Vec::new(),
        };
        assert!(suggestion.validate(&[1, 2]).is_ok());
        assert!(matches!(
            suggestion.validate(&[1, 2, 3]),
            Err(LlmError::InvalidResponse { .. })
        ));

        let mut bad_track_no = suggestion;
        bad_track_no.metadata.track_number = Some(0);
        assert!(matches!(
            bad_track_no.validate(&[1, 2]),
            Err(LlmError::InvalidResponse { .. })
        ));
    }

    #[test]
    fn suggested_metadata_applies_defaults_when_fields_are_blank() {
        let defaults = MetadataDefaults {
            album: "Standard-Album".to_owned(),
            artist: "Friedrich Nietzsche".to_owned(),
            album_artist: "Friedrich Nietzsche".to_owned(),
            track_offset_override: -1,
        };
        let suggested = SuggestedMetadata {
            title: "Kapitel 58".to_owned(),
            album: "   ".to_owned(),
            artist: "Eigener Autor".to_owned(),
            description: "Desc".to_owned(),
            output_filename: "kap58.mp3".to_owned(),
            ..SuggestedMetadata::default()
        };
        let resolved = suggested.into_audio_metadata(&defaults, Some(59));
        assert_eq!(resolved.album, "Standard-Album");
        assert_eq!(resolved.artist, "Eigener Autor");
        assert_eq!(resolved.album_artist, "Friedrich Nietzsche");
        assert_eq!(resolved.track_number, Some(59));
    }

    #[test]
    fn prompt_formatters_render_compact_representations() {
        let toc = vec![sample_toc_entry()];
        assert_eq!(format_toc_entries_for_prompt(&toc), "[0] Vorwort (Track 1)");

        let silence = SilenceInterval::from_bounds(4.0, 5.0).expect("silence");
        let tracks = vec![
            AudioInput {
                track_index: 1,
                path: PathBuf::from("/tmp/track1.mp3"),
                mime_type: DEFAULT_AUDIO_MIME_TYPE.to_owned(),
                duration_sec: Some(10.0),
                silence_intervals: vec![silence],
            },
            AudioInput::from_path(2, "/tmp/track2.mp3"),
        ];
        assert_eq!(
            format_track_list_for_prompt(&tracks),
            "- Track 1: track1.mp3 (10.00 s)\n- Track 2: track2.mp3"
        );
        assert_eq!(
            format_silence_candidates_for_prompt(&tracks),
            "- Track 1: [4.50 s (4.00–5.00 s, 1.00 s)]\n- Track 2: (keine Stille erkannt)"
        );
    }
}

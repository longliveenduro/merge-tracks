//! Geschichtetes TOML-Konfigurationssystem und validierender Prompt-Template-Renderer.
//!
//! Prioritätsreihenfolge beim Laden (spätere Schichten überschreiben frühere selektiv):
//! 1. Eingebaute Defaults ([`Config::default`])
//! 2. Benutzerkonfiguration (`~/.config/merge-tracks/config.toml` bzw. `$XDG_CONFIG_HOME/merge-tracks/config.toml`)
//! 3. Ordner-/Projektkonfiguration (`.merge-tracks.toml` im Audio-Ordner)
//! 4. Laufzeit-Overrides ([`ConfigOverrides`], z. B. aus CLI-Flags oder GUI-Einstellungen)

use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Dateiname für die optionale ordnerbezogene Konfigurationsdatei.
pub const PROJECT_CONFIG_FILENAME: &str = ".merge-tracks.toml";

/// Unterverzeichnisname für die Benutzerkonfiguration unter XDG/HOME `.config`.
pub const USER_CONFIG_DIR_NAME: &str = "merge-tracks";

/// Dateiname für die globale Benutzerkonfiguration.
pub const USER_CONFIG_FILENAME: &str = "config.toml";

/// Standard-Modellbezeichner für den multimodalen LLM-Client.
pub const DEFAULT_LLM_MODEL: &str = "gemini-3.8-flash";

/// Standard-Timeout für LLM-Analyseanfragen (in Sekunden).
pub const DEFAULT_LLM_TIMEOUT_SECS: u64 = 120;

/// Standard-Timeout für Audio-Uploads zur LLM-Files-API (in Sekunden).
pub const DEFAULT_LLM_UPLOAD_TIMEOUT_SECS: u64 = 180;

/// Standardanzahl an Wiederholungsversuchen bei transienten API-Fehlern (`429`/`5xx`).
pub const DEFAULT_LLM_MAX_RETRIES: u32 = 3;

/// Initiale Wartezeit für exponentielles Backoff bei Retries (in Millisekunden).
pub const DEFAULT_LLM_INITIAL_BACKOFF_MS: u64 = 500;

/// Maximale Wartezeit zwischen zwei Retry-Versuchen (in Millisekunden).
pub const DEFAULT_LLM_MAX_BACKOFF_MS: u64 = 10_000;

/// Abfrageintervall beim Warten auf den `ACTIVE`-Status hochgeladener Dateien (in Millisekunden).
pub const DEFAULT_LLM_POLL_INTERVAL_MS: u64 = 1_000;

/// Maximale Wartezeit auf die serverseitige Verarbeitung hochgeladener Audiodateien (in Sekunden).
pub const DEFAULT_LLM_FILE_PROCESSING_TIMEOUT_SECS: u64 = 120;

/// Alle unterstützten Platzhalter für Prompt-Templates (ohne umschließende `{{` / `}}`).
pub const ALLOWED_PROMPT_PLACEHOLDERS: &[&str] = &[
    "transcript_url",
    "transcript_excerpt",
    "track_list",
    "silence_candidates",
    "pause_policy",
];

/// Standard-Prompt-Template gemäß Issue #1 und `docs/PLAN.md` Abschnitt 4.1.
pub const DEFAULT_PROMPT_TEMPLATE: &str = "\
Führe diese MP3s in der Nummerierung ihrer Tracks zusammen und füge zwischen jedem Abschnitt (auch innerhalb der MP3s) eine passende Pause ein, um das Erzähltempo nicht zu gezwungen schnell zu machen.

Du findest das Transcript in diesem Doc. Das erste MP3 enthält am Anfang den Namen des Buches und die Kapitelnummer/-name:

{{transcript_url}}

Extrahierter Kapiteltext:
{{transcript_excerpt}}

Verfügbare Tracks (Dauer in Sekunden):
{{track_list}}

Erkannte Stille-Kandidaten (Sekunden):
{{silence_candidates}}

Pausen-Richtlinien:
{{pause_policy}}
";

/// Fehler beim Laden, Zusammenführen, Validieren oder Rendern der Konfiguration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Konfigurationsdatei konnte nicht gelesen werden.
    #[error("Konfigurationsdatei '{path}' konnte nicht gelesen werden: {source}")]
    ReadFile {
        /// Pfad zur betroffenen Datei.
        path: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// TOML in einer Konfigurationsdatei konnte nicht geparst werden.
    #[error("Konfigurationsdatei '{path}' enthält ungültiges TOML: {source}")]
    ParseFile {
        /// Pfad zur betroffenen Datei.
        path: PathBuf,
        /// Ursprünglicher TOML-Fehler.
        #[source]
        source: toml::de::Error,
    },

    /// Vorhandene Konfigurationsdatei ließ sich nicht zum Bearbeiten parsen.
    #[error("Konfigurationsdatei '{path}' enthält ungültiges TOML: {source}")]
    EditFile {
        /// Pfad zur betroffenen Datei.
        path: PathBuf,
        /// Ursprünglicher Fehler des formaterhaltenden TOML-Parsers.
        #[source]
        source: toml_edit::TomlError,
    },

    /// Konfigurationsdatei konnte nicht geschrieben werden.
    #[error("Konfigurationsdatei '{path}' konnte nicht geschrieben werden: {source}")]
    WriteFile {
        /// Pfad zur betroffenen Datei.
        path: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// TOML-Zeichenkette konnte nicht geparst werden.
    #[error("Ungültiges TOML in der Konfiguration: {0}")]
    ParseToml(#[from] toml::de::Error),

    /// Konfiguration konnte nicht als TOML serialisiert werden.
    #[error("Konfiguration konnte nicht als TOML serialisiert werden: {0}")]
    SerializeToml(#[from] toml::ser::Error),

    /// Ein Konfigurationswert verletzt eine Domänenregel.
    #[error("Ungültiger Konfigurationswert für '{field}': {reason}")]
    InvalidValue {
        /// Vollständiger Konfigurationspfad des Felds.
        field: &'static str,
        /// Verständliche Begründung.
        reason: String,
    },

    /// Ein unbekannter Platzhalter wurde im Prompt-Template verwendet.
    #[error(
        "Unbekannter Prompt-Platzhalter `{{{{{placeholder}}}}}` (erlaubt: {})",
        format_allowed_placeholders()
    )]
    UnknownPlaceholder {
        /// Der unbekannte Platzhalter-Name ohne Klammern.
        placeholder: String,
    },

    /// Ein leerer Platzhalter (`{{}}`) wurde im Prompt-Template verwendet.
    #[error(
        "Leerer Prompt-Platzhalter `{{{{}}}}` (erlaubt: {})",
        format_allowed_placeholders()
    )]
    EmptyPlaceholder,

    /// Ein Platzhalter wurde mit `{{` geöffnet, aber nicht mit `}}` geschlossen.
    #[error("Nicht geschlossener Prompt-Platzhalter `{{{{` ohne passendes `}}}}`")]
    UnclosedPlaceholder,
}

/// Vollständige, zusammengeführte Konfiguration für `merge-tracks`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Konfigurierbares Prompt-Template für die LLM-Analyse.
    pub prompt: PromptConfig,
    /// Richtlinien für Pausenlängen zwischen und innerhalb der Tracks.
    pub pause_policy: PausePolicy,
    /// Standardwerte für ID3-Metadaten und optionalen Track-Offset.
    pub metadata_defaults: MetadataDefaults,
    /// Zielparameter für `ffmpeg`-Encoding und ID3-Tagging.
    pub encoding: EncodingConfig,
    /// Schwellenwerte für `silencedetect` und das Einrasten von Schnittpunkten.
    pub silence: SilenceConfig,
    /// Parameter für den multimodalen LLM-Client (API-Key kommt aus `GEMINI_API_KEY` oder dem System-Keyring, nie aus TOML).
    pub llm: LlmConfig,
}

/// Konfiguration für das Prompt-Template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PromptConfig {
    /// Prompt-Template mit optionalen `{{...}}`-Platzhaltern.
    pub template: String,
}

impl Default for PromptConfig {
    fn default() -> Self {
        Self {
            template: DEFAULT_PROMPT_TEMPLATE.to_owned(),
        }
    }
}

/// Richtlinien für Pausenlängen in Sekunden.
///
/// Alle Werte sind Gesamtpausen: Bereits im Original vorhandene Stille zählt mit,
/// eingefügt wird nur der fehlende Rest (siehe [`crate::snapper`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PausePolicy {
    /// Pause nach Buchtitel bzw. Kapitelansage.
    pub after_title_sec: f64,
    /// Pause zwischen inhaltlichen Abschnitten innerhalb eines Tracks.
    pub between_sections_sec: f64,
    /// Standardpause zwischen zwei aufeinanderfolgenden MP3-Dateien.
    pub between_tracks_sec: f64,
    /// Pause vor einem Bonus-Abschnitt (z. B. „Freie Gedanken“).
    pub before_bonus_sec: f64,
    /// Untere Grenze für erzeugte Pausen.
    pub min_pause_sec: f64,
    /// Obere Grenze für erzeugte Pausen.
    pub max_pause_sec: f64,
}

impl Default for PausePolicy {
    fn default() -> Self {
        // Issue #40: Standardwerte laut Vorgabe.
        Self {
            after_title_sec: 1.5,
            // Issue #34: 0,92 s Originalpause am Absatzübergang waren „genau richtig“.
            between_sections_sec: 0.9,
            between_tracks_sec: 1.0,
            before_bonus_sec: 1.5,
            min_pause_sec: 0.3,
            max_pause_sec: 1.5,
        }
    }
}

impl PausePolicy {
    /// Formatiert die Pausen-Richtlinien lesbar für den `{{pause_policy}}`-Platzhalter.
    #[must_use]
    pub fn format_for_prompt(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "- Nach Titel/Kapitelansage: {} s",
            self.after_title_sec
        );
        let _ = writeln!(
            out,
            "- Zwischen Abschnitten: {} s",
            self.between_sections_sec
        );
        let _ = writeln!(out, "- Zwischen Tracks: {} s", self.between_tracks_sec);
        let _ = writeln!(out, "- Vor Bonus-Abschnitt: {} s", self.before_bonus_sec);
        let _ = write!(
            out,
            "- Zulässiger Bereich: {} s bis {} s",
            self.min_pause_sec, self.max_pause_sec
        );
        out
    }

    /// Prüft, ob alle Pausenwerte gültige endliche Zahlen sind und `min <= max` gilt.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let fields = [
            ("pause_policy.after_title_sec", self.after_title_sec),
            (
                "pause_policy.between_sections_sec",
                self.between_sections_sec,
            ),
            ("pause_policy.between_tracks_sec", self.between_tracks_sec),
            ("pause_policy.before_bonus_sec", self.before_bonus_sec),
            ("pause_policy.min_pause_sec", self.min_pause_sec),
            ("pause_policy.max_pause_sec", self.max_pause_sec),
        ];
        for (field, value) in fields {
            ensure_non_negative_finite(field, value)?;
        }
        if self.min_pause_sec > self.max_pause_sec {
            return Err(ConfigError::InvalidValue {
                field: "pause_policy.min_pause_sec",
                reason: format!(
                    "darf nicht größer als pause_policy.max_pause_sec sein ({} > {})",
                    self.min_pause_sec, self.max_pause_sec
                ),
            });
        }
        Ok(())
    }
}

/// Standardwerte für ID3-Metadaten und Track-Offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetadataDefaults {
    /// Standard-Albumname (leer = automatisch aus Analyse/Transcript).
    pub album: String,
    /// Standard-Künstler/Autor.
    pub artist: String,
    /// Standard-Album-Künstler.
    pub album_artist: String,
    /// Expliziter Track-Offset (`-1` = automatisch aus Transcript ableiten).
    pub track_offset_override: i32,
}

impl Default for MetadataDefaults {
    fn default() -> Self {
        Self {
            album: String::new(),
            artist: String::new(),
            album_artist: String::new(),
            track_offset_override: -1,
        }
    }
}

impl MetadataDefaults {
    /// Liefert `Some(offset)` bei explizitem Override (`>= 0`), sonst `None` (`-1` = automatisch).
    #[must_use]
    pub fn resolved_track_offset(&self) -> Option<u32> {
        u32::try_from(self.track_offset_override).ok()
    }

    /// Prüft, ob `track_offset_override` mindestens `-1` ist.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.track_offset_override < -1 {
            return Err(ConfigError::InvalidValue {
                field: "metadata_defaults.track_offset_override",
                reason: format!(
                    "muss >= -1 sein (-1 = automatisch, gefunden: {})",
                    self.track_offset_override
                ),
            });
        }
        Ok(())
    }
}

/// Audio-Encoding- und ID3-Standardparameter für den Export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EncodingConfig {
    /// Ziel-Bitrate für `libmp3lame` (z. B. `"320k"`).
    pub bitrate: String,
    /// Ziel-Abtastrate in Hz.
    pub sample_rate: u32,
    /// Ziel-Kanallayout (z. B. `"stereo"`).
    pub channel_layout: String,
    /// Ob ein Xing-VBR-Header geschrieben werden soll.
    pub write_xing: bool,
    /// ID3v2-Versionsnummer (`3` oder `4`).
    pub id3v2_version: u8,
    /// Kurzer Fade an neuen internen Schnittkanten in Millisekunden.
    pub micro_fade_ms: u32,
}

impl Default for EncodingConfig {
    fn default() -> Self {
        Self {
            bitrate: "320k".to_owned(),
            sample_rate: 44_100,
            channel_layout: "stereo".to_owned(),
            write_xing: false,
            id3v2_version: 3,
            micro_fade_ms: 10,
        }
    }
}

impl EncodingConfig {
    /// Prüft die Encoding-Parameter auf Plausibilität.
    pub fn validate(&self) -> Result<(), ConfigError> {
        ensure_non_empty("encoding.bitrate", &self.bitrate)?;
        if self.sample_rate == 0 {
            return Err(ConfigError::InvalidValue {
                field: "encoding.sample_rate",
                reason: "muss größer als 0 sein".to_owned(),
            });
        }
        ensure_non_empty("encoding.channel_layout", &self.channel_layout)?;
        if self.id3v2_version != 3 && self.id3v2_version != 4 {
            return Err(ConfigError::InvalidValue {
                field: "encoding.id3v2_version",
                reason: format!("muss 3 oder 4 sein (gefunden: {})", self.id3v2_version),
            });
        }
        Ok(())
    }
}

/// Parameter für `ffmpeg silencedetect` und das Einrasten interner Splits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SilenceConfig {
    /// Geräuschschwelle in dB (muss `<= 0.0` sein).
    pub noise_db: f64,
    /// Minimale Dauer eines Stille-Intervalls in Sekunden (`> 0.0`).
    pub min_duration_sec: f64,
    /// Suchfenster `±snap_window_sec` um LLM-Zeitstempel in Sekunden (`>= 0.0`).
    pub snap_window_sec: f64,
    /// Mindestabstand zwischen zwei internen Splits im selben Track in Sekunden (`>= 0.0`).
    pub min_split_distance_sec: f64,
    /// Mindestabstand eines internen Splits zu Track-Anfang und -Ende in Sekunden (`>= 0.0`).
    pub min_edge_distance_sec: f64,
}

impl Default for SilenceConfig {
    fn default() -> Self {
        Self {
            noise_db: -35.0,
            min_duration_sec: 0.25,
            snap_window_sec: 2.0,
            min_split_distance_sec: 1.0,
            min_edge_distance_sec: 0.25,
        }
    }
}

impl SilenceConfig {
    /// Prüft die Stille-Erkennungsparameter auf gültige Zahlenbereiche.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.noise_db.is_finite() || self.noise_db > 0.0 {
            return Err(ConfigError::InvalidValue {
                field: "silence.noise_db",
                reason: format!(
                    "muss eine endliche Zahl <= 0 sein (gefunden: {})",
                    self.noise_db
                ),
            });
        }
        if !self.min_duration_sec.is_finite() || self.min_duration_sec <= 0.0 {
            return Err(ConfigError::InvalidValue {
                field: "silence.min_duration_sec",
                reason: format!(
                    "muss eine endliche Zahl > 0 sein (gefunden: {})",
                    self.min_duration_sec
                ),
            });
        }
        let non_negative_fields = [
            ("silence.snap_window_sec", self.snap_window_sec),
            (
                "silence.min_split_distance_sec",
                self.min_split_distance_sec,
            ),
            ("silence.min_edge_distance_sec", self.min_edge_distance_sec),
        ];
        for (field, value) in non_negative_fields {
            ensure_non_negative_finite(field, value)?;
        }
        Ok(())
    }
}

/// Partielle Konfigurationsschicht für selektives Überschreiben (TOML-Dateien & Laufzeit).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigOverrides {
    /// Optionale Überschreibungen für `[prompt]`.
    pub prompt: PromptOverrides,
    /// Optionale Überschreibungen für `[pause_policy]`.
    pub pause_policy: PausePolicyOverrides,
    /// Optionale Überschreibungen für `[metadata_defaults]`.
    pub metadata_defaults: MetadataDefaultsOverrides,
    /// Optionale Überschreibungen für `[encoding]`.
    pub encoding: EncodingOverrides,
    /// Optionale Überschreibungen für `[silence]`.
    pub silence: SilenceOverrides,
    /// Optionale Überschreibungen für `[llm]`.
    pub llm: LlmOverrides,
}

/// Partielle Überschreibungen für [`PromptConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PromptOverrides {
    /// Überschreibt das Prompt-Template.
    pub template: Option<String>,
}

/// Partielle Überschreibungen für [`PausePolicy`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PausePolicyOverrides {
    /// Überschreibt `after_title_sec`.
    pub after_title_sec: Option<f64>,
    /// Überschreibt `between_sections_sec`.
    pub between_sections_sec: Option<f64>,
    /// Überschreibt `between_tracks_sec`.
    pub between_tracks_sec: Option<f64>,
    /// Überschreibt `before_bonus_sec`.
    pub before_bonus_sec: Option<f64>,
    /// Überschreibt `min_pause_sec`.
    pub min_pause_sec: Option<f64>,
    /// Überschreibt `max_pause_sec`.
    pub max_pause_sec: Option<f64>,
}

/// Partielle Überschreibungen für [`MetadataDefaults`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetadataDefaultsOverrides {
    /// Überschreibt `album`.
    pub album: Option<String>,
    /// Überschreibt `artist`.
    pub artist: Option<String>,
    /// Überschreibt `album_artist`.
    pub album_artist: Option<String>,
    /// Überschreibt `track_offset_override`.
    pub track_offset_override: Option<i32>,
}

/// Partielle Überschreibungen für [`EncodingConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EncodingOverrides {
    /// Überschreibt `bitrate`.
    pub bitrate: Option<String>,
    /// Überschreibt `sample_rate`.
    pub sample_rate: Option<u32>,
    /// Überschreibt `channel_layout`.
    pub channel_layout: Option<String>,
    /// Überschreibt `write_xing`.
    pub write_xing: Option<bool>,
    /// Überschreibt `id3v2_version`.
    pub id3v2_version: Option<u8>,
    /// Überschreibt `micro_fade_ms`.
    pub micro_fade_ms: Option<u32>,
}

/// Partielle Überschreibungen für [`SilenceConfig`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SilenceOverrides {
    /// Überschreibt `noise_db`.
    pub noise_db: Option<f64>,
    /// Überschreibt `min_duration_sec`.
    pub min_duration_sec: Option<f64>,
    /// Überschreibt `snap_window_sec`.
    pub snap_window_sec: Option<f64>,
    /// Überschreibt `min_split_distance_sec`.
    pub min_split_distance_sec: Option<f64>,
    /// Überschreibt `min_edge_distance_sec`.
    pub min_edge_distance_sec: Option<f64>,
}

impl ConfigOverrides {
    /// Parst partielle Konfigurations-Overrides aus einer TOML-Zeichenkette.
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(input)?)
    }

    /// Lädt optionale Overrides aus einer TOML-Datei.
    ///
    /// Gibt `Ok(None)` zurück, falls die Datei nicht existiert (`NotFound`).
    /// Andere Lesefehler sowie ungültiges TOML werden als sprechender Fehler gemeldet.
    pub fn from_file_optional(path: &Path) -> Result<Option<Self>, ConfigError> {
        let content = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(ConfigError::ReadFile {
                    path: path.to_path_buf(),
                    source: err,
                });
            }
        };
        let overrides = toml::from_str(&content).map_err(|source| ConfigError::ParseFile {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Some(overrides))
    }
}

impl Config {
    /// Lädt die Konfiguration mit Standard-Benutzerpfad, optionalem Audio-Ordner und Laufzeit-Overrides.
    pub fn load(
        audio_dir: Option<&Path>,
        runtime_overrides: ConfigOverrides,
    ) -> Result<Self, ConfigError> {
        let user_path = default_user_config_path();
        Self::load_with_paths(user_path.as_deref(), audio_dir, runtime_overrides)
    }

    /// Lädt die Konfiguration mit explizitem Benutzerkonfigurationspfad (u. a. für Tests).
    ///
    /// Reihenfolge: Defaults < `user_config_path` < `<audio_dir>/.merge-tracks.toml` < `runtime_overrides`.
    pub fn load_with_paths(
        user_config_path: Option<&Path>,
        audio_dir: Option<&Path>,
        runtime_overrides: ConfigOverrides,
    ) -> Result<Self, ConfigError> {
        let mut config = Self::default();
        if let Some(path) = user_config_path {
            config.apply_optional_file(path)?;
        }
        if let Some(dir) = audio_dir {
            config.apply_optional_file(&project_config_path(dir))?;
        }
        config.apply_overrides(runtime_overrides);
        config.validate()?;
        Ok(config)
    }

    fn apply_optional_file(&mut self, path: &Path) -> Result<(), ConfigError> {
        if let Some(overrides) = ConfigOverrides::from_file_optional(path)? {
            self.apply_overrides(overrides);
        }
        Ok(())
    }

    /// Parst eine Konfiguration aus TOML, füllt fehlende Felder mit Defaults und validiert sie.
    pub fn from_toml_str(input: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(input)?;
        config.validate()?;
        Ok(config)
    }

    /// Serialisiert die Konfiguration als lesbares TOML.
    pub fn to_toml_pretty(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Wendet eine partielle Override-Schicht selektiv auf diese Konfiguration an.
    pub fn apply_overrides(&mut self, overrides: ConfigOverrides) {
        self.prompt.apply(overrides.prompt);
        self.pause_policy.apply(overrides.pause_policy);
        self.metadata_defaults.apply(overrides.metadata_defaults);
        self.encoding.apply(overrides.encoding);
        self.silence.apply(overrides.silence);
        self.llm.apply(overrides.llm);
    }

    /// Validiert alle Konfigurationssektionen inkl. Prompt-Template-Platzhaltern.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.prompt.validate()?;
        self.pause_policy.validate()?;
        self.metadata_defaults.validate()?;
        self.encoding.validate()?;
        self.silence.validate()?;
        self.llm.validate()?;
        Ok(())
    }

    /// Rendert das konfigurierte Prompt-Template mit dem angegebenen Kontext.
    pub fn render_prompt(&self, context: &PromptContext) -> Result<String, ConfigError> {
        render_prompt_template(&self.prompt.template, context)
    }
}

impl PromptConfig {
    fn apply(&mut self, overrides: PromptOverrides) {
        apply_opt(&mut self.template, overrides.template);
    }

    fn validate(&self) -> Result<(), ConfigError> {
        ensure_non_empty("prompt.template", &self.template)?;
        validate_prompt_template(&self.template)
    }
}

impl PausePolicy {
    fn apply(&mut self, overrides: PausePolicyOverrides) {
        apply_opt(&mut self.after_title_sec, overrides.after_title_sec);
        apply_opt(
            &mut self.between_sections_sec,
            overrides.between_sections_sec,
        );
        apply_opt(&mut self.between_tracks_sec, overrides.between_tracks_sec);
        apply_opt(&mut self.before_bonus_sec, overrides.before_bonus_sec);
        apply_opt(&mut self.min_pause_sec, overrides.min_pause_sec);
        apply_opt(&mut self.max_pause_sec, overrides.max_pause_sec);
    }
}

impl MetadataDefaults {
    fn apply(&mut self, overrides: MetadataDefaultsOverrides) {
        apply_opt(&mut self.album, overrides.album);
        apply_opt(&mut self.artist, overrides.artist);
        apply_opt(&mut self.album_artist, overrides.album_artist);
        apply_opt(
            &mut self.track_offset_override,
            overrides.track_offset_override,
        );
    }
}

impl EncodingConfig {
    fn apply(&mut self, overrides: EncodingOverrides) {
        apply_opt(&mut self.bitrate, overrides.bitrate);
        apply_opt(&mut self.sample_rate, overrides.sample_rate);
        apply_opt(&mut self.channel_layout, overrides.channel_layout);
        apply_opt(&mut self.write_xing, overrides.write_xing);
        apply_opt(&mut self.id3v2_version, overrides.id3v2_version);
        apply_opt(&mut self.micro_fade_ms, overrides.micro_fade_ms);
    }
}

impl SilenceConfig {
    fn apply(&mut self, overrides: SilenceOverrides) {
        apply_opt(&mut self.noise_db, overrides.noise_db);
        apply_opt(&mut self.min_duration_sec, overrides.min_duration_sec);
        apply_opt(&mut self.snap_window_sec, overrides.snap_window_sec);
        apply_opt(
            &mut self.min_split_distance_sec,
            overrides.min_split_distance_sec,
        );
        apply_opt(
            &mut self.min_edge_distance_sec,
            overrides.min_edge_distance_sec,
        );
    }
}

impl LlmConfig {
    fn apply(&mut self, overrides: LlmOverrides) {
        apply_opt(&mut self.model, overrides.model);
        apply_opt(&mut self.timeout_secs, overrides.timeout_secs);
        apply_opt(&mut self.upload_timeout_secs, overrides.upload_timeout_secs);
        apply_opt(&mut self.max_retries, overrides.max_retries);
        apply_opt(&mut self.initial_backoff_ms, overrides.initial_backoff_ms);
        apply_opt(&mut self.max_backoff_ms, overrides.max_backoff_ms);
        apply_opt(&mut self.poll_interval_ms, overrides.poll_interval_ms);
        apply_opt(
            &mut self.file_processing_timeout_secs,
            overrides.file_processing_timeout_secs,
        );
    }
}

/// Parameter für den multimodalen LLM-Client (ohne API-Key; dieser kommt aus `GEMINI_API_KEY` oder dem System-Keyring, nie aus TOML).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    /// Modellbezeichner (z. B. `"gemini-3.8-flash"`).
    pub model: String,
    /// Timeout für `generateContent`-Anfragen in Sekunden (`> 0`).
    pub timeout_secs: u64,
    /// Timeout für Uploads zur Files API in Sekunden (`> 0`).
    pub upload_timeout_secs: u64,
    /// Maximale Wiederholungsversuche bei HTTP `429`/`5xx` (`0` deaktiviert Retries).
    pub max_retries: u32,
    /// Initiale Backoff-Verzögerung in Millisekunden (`> 0`).
    pub initial_backoff_ms: u64,
    /// Maximale Backoff-Verzögerung in Millisekunden (`>= initial_backoff_ms`).
    pub max_backoff_ms: u64,
    /// Polling-Intervall für den Dateistatus in Millisekunden (`> 0`).
    pub poll_interval_ms: u64,
    /// Maximale Wartezeit auf den `ACTIVE`-Status in Sekunden (`> 0`).
    pub file_processing_timeout_secs: u64,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_LLM_MODEL.to_owned(),
            timeout_secs: DEFAULT_LLM_TIMEOUT_SECS,
            upload_timeout_secs: DEFAULT_LLM_UPLOAD_TIMEOUT_SECS,
            max_retries: DEFAULT_LLM_MAX_RETRIES,
            initial_backoff_ms: DEFAULT_LLM_INITIAL_BACKOFF_MS,
            max_backoff_ms: DEFAULT_LLM_MAX_BACKOFF_MS,
            poll_interval_ms: DEFAULT_LLM_POLL_INTERVAL_MS,
            file_processing_timeout_secs: DEFAULT_LLM_FILE_PROCESSING_TIMEOUT_SECS,
        }
    }
}

impl LlmConfig {
    /// Prüft Modellname und alle Zeit-/Retry-Grenzen auf Plausibilität.
    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_llm_model_name("llm.model", &self.model)?;
        let positive_fields = [
            ("llm.timeout_secs", self.timeout_secs),
            ("llm.upload_timeout_secs", self.upload_timeout_secs),
            ("llm.initial_backoff_ms", self.initial_backoff_ms),
            ("llm.poll_interval_ms", self.poll_interval_ms),
            (
                "llm.file_processing_timeout_secs",
                self.file_processing_timeout_secs,
            ),
        ];
        for (field, value) in positive_fields {
            ensure_positive_u64(field, value)?;
        }
        if self.max_backoff_ms < self.initial_backoff_ms {
            return Err(ConfigError::InvalidValue {
                field: "llm.max_backoff_ms",
                reason: format!(
                    "darf nicht kleiner als llm.initial_backoff_ms sein ({} < {})",
                    self.max_backoff_ms, self.initial_backoff_ms
                ),
            });
        }
        Ok(())
    }
}

/// Partielle Überschreibungen für [`LlmConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmOverrides {
    /// Überschreibt `model`.
    pub model: Option<String>,
    /// Überschreibt `timeout_secs`.
    pub timeout_secs: Option<u64>,
    /// Überschreibt `upload_timeout_secs`.
    pub upload_timeout_secs: Option<u64>,
    /// Überschreibt `max_retries`.
    pub max_retries: Option<u32>,
    /// Überschreibt `initial_backoff_ms`.
    pub initial_backoff_ms: Option<u64>,
    /// Überschreibt `max_backoff_ms`.
    pub max_backoff_ms: Option<u64>,
    /// Überschreibt `poll_interval_ms`.
    pub poll_interval_ms: Option<u64>,
    /// Überschreibt `file_processing_timeout_secs`.
    pub file_processing_timeout_secs: Option<u64>,
}

/// Werte zum Befüllen der unterstützten Platzhalter eines Prompt-Templates.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PromptContext {
    /// URL oder Pfad des Transcripts (`{{transcript_url}}`).
    pub transcript_url: String,
    /// Extrahierter Kapiteltext (`{{transcript_excerpt}}`).
    pub transcript_excerpt: String,
    /// Formatierte Liste der Tracks inkl. Dauern (`{{track_list}}`).
    pub track_list: String,
    /// Formatierte Liste der Stille-Kandidaten (`{{silence_candidates}}`).
    pub silence_candidates: String,
    /// Formatierte Pausen-Richtlinien (`{{pause_policy}}`).
    pub pause_policy: String,
}

impl PromptContext {
    /// Befüllt `pause_policy` direkt aus einer [`PausePolicy`].
    #[must_use]
    pub fn with_pause_policy(mut self, policy: &PausePolicy) -> Self {
        self.pause_policy = policy.format_for_prompt();
        self
    }
}

/// Ermittelt den Standardpfad für die Benutzerkonfiguration aus `XDG_CONFIG_HOME` oder `HOME`.
#[must_use]
pub fn default_user_config_path() -> Option<PathBuf> {
    resolve_user_config_path_with(|key| std::env::var(key).ok())
}

/// Ermittelt den Pfad zur Projekt-/Ordnerkonfiguration innerhalb des Audio-Ordners.
#[must_use]
pub fn project_config_path(audio_dir: &Path) -> PathBuf {
    audio_dir.join(PROJECT_CONFIG_FILENAME)
}

/// Validiert alle `{{...}}`-Platzhalter in einem Prompt-Template.
pub fn validate_prompt_template(template: &str) -> Result<(), ConfigError> {
    let mut rest = template;
    while let Some((_prefix, name, tail)) = next_placeholder(rest)? {
        validate_placeholder_name(name)?;
        rest = tail;
    }
    Ok(())
}

/// Rendert ein Prompt-Template in einem einzelnen Durchlauf (Injection-sicher).
///
/// Einmal eingesetzte Werte aus `context` werden nicht erneut nach Platzhaltern gescannt.
/// Einzelne geschweifte Klammern (z. B. JSON-Beispiele) bleiben unverändert erhalten.
pub fn render_prompt_template(
    template: &str,
    context: &PromptContext,
) -> Result<String, ConfigError> {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((prefix, name, tail)) = next_placeholder(rest)? {
        output.push_str(prefix);
        output.push_str(lookup_placeholder(name, context)?);
        rest = tail;
    }
    output.push_str(rest);
    Ok(output)
}

fn resolve_user_config_path_with<F>(get_env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let xdg_dir = get_env("XDG_CONFIG_HOME")
        .filter(|val| !val.is_empty() && Path::new(val).is_absolute())
        .map(PathBuf::from);
    if let Some(dir) = xdg_dir {
        return Some(dir.join(USER_CONFIG_DIR_NAME).join(USER_CONFIG_FILENAME));
    }

    get_env("HOME").filter(|home| !home.is_empty()).map(|home| {
        PathBuf::from(home)
            .join(".config")
            .join(USER_CONFIG_DIR_NAME)
            .join(USER_CONFIG_FILENAME)
    })
}

/// Zustandsverzeichnis `$XDG_STATE_HOME/merge-tracks` bzw. `~/.local/state/merge-tracks`.
pub(crate) fn app_state_dir_with(get_env: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    // Relative XDG-Pfade sind laut Spezifikation ungültig und werden ignoriert.
    let state_home = get_env("XDG_STATE_HOME")
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            get_env("HOME")
                .filter(|home| !home.as_os_str().is_empty())
                .map(|home| home.join(".local/state"))
        })?;
    Some(state_home.join(USER_CONFIG_DIR_NAME))
}

fn apply_opt<T>(target: &mut T, override_val: Option<T>) {
    if let Some(value) = override_val {
        *target = value;
    }
}

fn ensure_non_empty(field: &'static str, value: &str) -> Result<(), ConfigError> {
    if value.trim().is_empty() {
        return Err(ConfigError::InvalidValue {
            field,
            reason: "darf nicht leer sein".to_owned(),
        });
    }
    Ok(())
}

fn ensure_positive_u64(field: &'static str, value: u64) -> Result<(), ConfigError> {
    if value == 0 {
        return Err(ConfigError::InvalidValue {
            field,
            reason: "muss größer als 0 sein".to_owned(),
        });
    }
    Ok(())
}

fn validate_llm_model_name(field: &'static str, model: &str) -> Result<(), ConfigError> {
    ensure_non_empty(field, model)?;
    let has_invalid = model.chars().any(char::is_whitespace)
        || ['/', '?', '#', '&'].iter().any(|ch| model.contains(*ch))
        || model.contains("..");
    if has_invalid {
        return Err(ConfigError::InvalidValue {
            field,
            reason: format!(
                "enthält unzulässige Zeichen (keine Leerzeichen, '/', '?', '#', '&' oder '..'): '{model}'"
            ),
        });
    }
    Ok(())
}

fn ensure_non_negative_finite(field: &'static str, value: f64) -> Result<(), ConfigError> {
    if !value.is_finite() || value < 0.0 {
        return Err(ConfigError::InvalidValue {
            field,
            reason: format!("muss eine endliche Zahl >= 0 sein (gefunden: {value})"),
        });
    }
    Ok(())
}

fn format_allowed_placeholders() -> String {
    ALLOWED_PROMPT_PLACEHOLDERS
        .iter()
        .map(|name| format!("{{{{{name}}}}}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn next_placeholder(rest: &str) -> Result<Option<(&str, &str, &str)>, ConfigError> {
    let Some(open_idx) = rest.find("{{") else {
        return Ok(None);
    };
    let prefix = &rest[..open_idx];
    let after_open = &rest[open_idx + 2..];
    let (name, tail) = parse_placeholder_body(after_open)?;
    Ok(Some((prefix, name, tail)))
}

fn parse_placeholder_body(after_open: &str) -> Result<(&str, &str), ConfigError> {
    let Some(close_idx) = after_open.find("}}") else {
        return Err(ConfigError::UnclosedPlaceholder);
    };
    let raw_name = &after_open[..close_idx];
    if has_unclosed_marker(raw_name) {
        return Err(ConfigError::UnclosedPlaceholder);
    }
    let name = raw_name.trim();
    if name.is_empty() {
        return Err(ConfigError::EmptyPlaceholder);
    }
    Ok((name, &after_open[close_idx + 2..]))
}

fn has_unclosed_marker(raw_name: &str) -> bool {
    raw_name.contains('\n') || raw_name.contains('\r') || raw_name.contains("{{")
}

fn validate_placeholder_name(name: &str) -> Result<(), ConfigError> {
    if ALLOWED_PROMPT_PLACEHOLDERS.contains(&name) {
        return Ok(());
    }
    Err(ConfigError::UnknownPlaceholder {
        placeholder: name.to_owned(),
    })
}

fn lookup_placeholder<'a>(name: &str, context: &'a PromptContext) -> Result<&'a str, ConfigError> {
    match name {
        "transcript_url" => Ok(&context.transcript_url),
        "transcript_excerpt" => Ok(&context.transcript_excerpt),
        "track_list" => Ok(&context.track_list),
        "silence_candidates" => Ok(&context.silence_candidates),
        "pause_policy" => Ok(&context.pause_policy),
        _ => Err(ConfigError::UnknownPlaceholder {
            placeholder: name.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn default_pause_policy_values_match_plan() {
        let cfg = Config::default();
        assert_eq!(cfg.prompt.template, DEFAULT_PROMPT_TEMPLATE);
        assert_eq!(cfg.pause_policy.after_title_sec, 1.5);
        assert_eq!(cfg.pause_policy.between_sections_sec, 0.9);
        assert_eq!(cfg.pause_policy.between_tracks_sec, 1.0);
        assert_eq!(cfg.pause_policy.before_bonus_sec, 1.5);
        assert_eq!(cfg.pause_policy.min_pause_sec, 0.3);
        assert_eq!(cfg.pause_policy.max_pause_sec, 1.5);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn default_silence_values_match_plan() {
        let cfg = Config::default();
        assert_eq!(cfg.silence.noise_db, -35.0);
        assert_eq!(cfg.silence.min_duration_sec, 0.25);
        assert_eq!(cfg.silence.snap_window_sec, 2.0);
        assert_eq!(cfg.silence.min_split_distance_sec, 1.0);
        assert_eq!(cfg.silence.min_edge_distance_sec, 0.25);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn default_metadata_and_encoding_values_match_plan() {
        let cfg = Config::default();
        assert_eq!(cfg.metadata_defaults.album, "");
        assert_eq!(cfg.metadata_defaults.artist, "");
        assert_eq!(cfg.metadata_defaults.album_artist, "");
        assert_eq!(cfg.metadata_defaults.track_offset_override, -1);
        assert_eq!(cfg.encoding.bitrate, "320k");
        assert_eq!(cfg.encoding.sample_rate, 44_100);
        assert_eq!(cfg.encoding.channel_layout, "stereo");
        assert!(!cfg.encoding.write_xing);
        assert_eq!(cfg.encoding.id3v2_version, 3);
        assert_eq!(cfg.encoding.micro_fade_ms, 10);
    }

    #[test]
    fn default_prompt_contains_issue_1_text_and_all_placeholders() {
        assert!(DEFAULT_PROMPT_TEMPLATE.starts_with(
            "Führe diese MP3s in der Nummerierung ihrer Tracks zusammen und füge zwischen jedem Abschnitt (auch innerhalb der MP3s) eine passende Pause ein, um das Erzähltempo nicht zu gezwungen schnell zu machen.\n\nDu findest das Transcript in diesem Doc. Das erste MP3 enthält am Anfang den Namen des Buches und die Kapitelnummer/-name:\n\n{{transcript_url}}"
        ));
        for name in ALLOWED_PROMPT_PLACEHOLDERS {
            let token = format!("{{{{{name}}}}}");
            assert!(
                DEFAULT_PROMPT_TEMPLATE.contains(&token),
                "Platzhalter {token} fehlt im Standard-Template"
            );
        }
        assert!(validate_prompt_template(DEFAULT_PROMPT_TEMPLATE).is_ok());
    }

    #[test]
    fn toml_roundtrip_and_plan_example_parse() {
        let original = Config::default();
        let serialized = original.to_toml_pretty().expect("serialize should succeed");
        let parsed = Config::from_toml_str(&serialized).expect("parse should succeed");
        assert_eq!(parsed, original);

        let plan_example = r#"
[pause_policy]
after_title_sec = 1.5
between_sections_sec = 0.9
between_tracks_sec = 1.0
before_bonus_sec = 1.5
min_pause_sec = 0.3
max_pause_sec = 1.5

[metadata_defaults]
album = "Der Antichrist"
artist = "Friedrich Nietzsche"
album_artist = "Friedrich Nietzsche"
track_offset_override = -1

[encoding]
bitrate = "320k"
sample_rate = 44100
channel_layout = "stereo"
write_xing = false
id3v2_version = 3
micro_fade_ms = 10

[silence]
noise_db = -35.0
min_duration_sec = 0.25
snap_window_sec = 2.0
"#;
        let example_cfg = Config::from_toml_str(plan_example).expect("plan example should parse");
        assert_eq!(example_cfg.metadata_defaults.album, "Der Antichrist");
        assert_eq!(example_cfg.prompt.template, DEFAULT_PROMPT_TEMPLATE);
    }

    #[test]
    fn load_with_missing_files_returns_defaults() {
        let dir = tempdir().expect("tempdir should work");
        let missing_user = dir.path().join("missing-config.toml");
        let missing_audio_dir = dir.path().join("audio");
        let cfg = Config::load_with_paths(
            Some(&missing_user),
            Some(&missing_audio_dir),
            ConfigOverrides::default(),
        )
        .expect("missing files should fall back to defaults");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn load_merges_user_config_selectively_over_defaults() {
        let dir = tempdir().expect("tempdir should work");
        let user_path = dir.path().join("config.toml");
        fs::write(
            &user_path,
            r#"
[metadata_defaults]
artist = "Friedrich Nietzsche"
album = "Der Antichrist"

[pause_policy]
between_tracks_sec = 2.2
"#,
        )
        .expect("write user config");

        let cfg = Config::load_with_paths(Some(&user_path), None, ConfigOverrides::default())
            .expect("load should succeed");
        assert_eq!(cfg.metadata_defaults.artist, "Friedrich Nietzsche");
        assert_eq!(cfg.metadata_defaults.album, "Der Antichrist");
        assert_eq!(cfg.pause_policy.between_tracks_sec, 2.2);
        assert_eq!(cfg.pause_policy.after_title_sec, 1.5);
        assert_eq!(cfg.encoding.bitrate, "320k");
    }

    #[test]
    fn load_applies_all_four_layers_in_deterministic_order() {
        let dir = tempdir().expect("tempdir should work");
        let user_path = dir.path().join("user.toml");
        let audio_dir = dir.path().join("chapter58");
        fs::create_dir(&audio_dir).expect("create audio dir");
        fs::write(
            &user_path,
            r#"
[metadata_defaults]
album = "User-Album"
artist = "User-Artist"

[pause_policy]
after_title_sec = 2.5
between_tracks_sec = 2.0

[silence]
noise_db = -30.0
"#,
        )
        .expect("write user config");
        fs::write(
            project_config_path(&audio_dir),
            r#"
[metadata_defaults]
album = "Project-Album"

[pause_policy]
between_tracks_sec = 3.0
"#,
        )
        .expect("write project config");

        let runtime = ConfigOverrides {
            pause_policy: PausePolicyOverrides {
                between_tracks_sec: Some(4.0),
                ..Default::default()
            },
            encoding: EncodingOverrides {
                id3v2_version: Some(4),
                ..Default::default()
            },
            ..Default::default()
        };

        let cfg = Config::load_with_paths(Some(&user_path), Some(&audio_dir), runtime)
            .expect("layered load should succeed");
        assert_eq!(cfg.metadata_defaults.artist, "User-Artist");
        assert_eq!(cfg.metadata_defaults.album, "Project-Album");
        assert_eq!(cfg.pause_policy.after_title_sec, 2.5);
        assert_eq!(cfg.pause_policy.between_tracks_sec, 4.0);
        assert_eq!(cfg.silence.noise_db, -30.0);
        assert_eq!(cfg.encoding.id3v2_version, 4);
        assert_eq!(cfg.encoding.bitrate, "320k");
    }

    #[test]
    fn resolve_user_config_path_prefers_absolute_xdg_then_home() {
        let with_xdg = resolve_user_config_path_with(|key| match key {
            "XDG_CONFIG_HOME" => Some("/custom/xdg".to_owned()),
            "HOME" => Some("/home/user".to_owned()),
            _ => None,
        });
        assert_eq!(
            with_xdg,
            Some(PathBuf::from("/custom/xdg/merge-tracks/config.toml"))
        );

        let with_relative_xdg = resolve_user_config_path_with(|key| match key {
            "XDG_CONFIG_HOME" => Some("relative/xdg".to_owned()),
            "HOME" => Some("/home/user".to_owned()),
            _ => None,
        });
        assert_eq!(
            with_relative_xdg,
            Some(PathBuf::from("/home/user/.config/merge-tracks/config.toml"))
        );

        let home_only = resolve_user_config_path_with(|key| match key {
            "HOME" => Some("/home/user".to_owned()),
            _ => None,
        });
        assert_eq!(
            home_only,
            Some(PathBuf::from("/home/user/.config/merge-tracks/config.toml"))
        );

        let none_set = resolve_user_config_path_with(|_| None);
        assert_eq!(none_set, None);
    }

    #[test]
    fn invalid_toml_file_and_unknown_field_report_errors() {
        let dir = tempdir().expect("tempdir should work");
        let broken_path = dir.path().join("broken.toml");
        fs::write(&broken_path, "[pause_policy\nfoo = 1").expect("write broken toml");

        let err = Config::load_with_paths(Some(&broken_path), None, ConfigOverrides::default())
            .expect_err("broken toml must fail");
        assert!(matches!(err, ConfigError::ParseFile { .. }));
        assert!(err.to_string().contains("broken.toml"));

        let unknown_key_err = ConfigOverrides::from_toml_str("[unbekannte_sektion]\nfoo = 1")
            .expect_err("unknown field must fail");
        assert!(matches!(unknown_key_err, ConfigError::ParseToml(_)));
    }

    #[test]
    fn reading_directory_as_config_returns_read_file_error() {
        let dir = tempdir().expect("tempdir should work");
        let err = ConfigOverrides::from_file_optional(dir.path())
            .expect_err("reading a directory must fail");
        assert!(matches!(err, ConfigError::ReadFile { .. }));
    }

    #[test]
    fn validation_rejects_invalid_pause_and_silence_values() {
        let mut cfg = Config::default();
        cfg.pause_policy.min_pause_sec = 4.0;
        cfg.pause_policy.max_pause_sec = 2.0;
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidValue { .. })
        ));

        let mut cfg = Config::default();
        cfg.pause_policy.after_title_sec = -1.0;
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidValue { .. })
        ));

        let mut cfg = Config::default();
        cfg.silence.noise_db = 5.0;
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidValue { .. })
        ));

        let mut cfg = Config::default();
        cfg.silence.min_duration_sec = 0.0;
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidValue { .. })
        ));

        for (mut_cfg, field) in [
            (
                {
                    let mut c = Config::default();
                    c.silence.min_split_distance_sec = -0.1;
                    c
                },
                "silence.min_split_distance_sec",
            ),
            (
                {
                    let mut c = Config::default();
                    c.silence.min_split_distance_sec = f64::NAN;
                    c
                },
                "silence.min_split_distance_sec",
            ),
            (
                {
                    let mut c = Config::default();
                    c.silence.min_edge_distance_sec = -0.5;
                    c
                },
                "silence.min_edge_distance_sec",
            ),
            (
                {
                    let mut c = Config::default();
                    c.silence.min_edge_distance_sec = f64::NAN;
                    c
                },
                "silence.min_edge_distance_sec",
            ),
        ] {
            let err = mut_cfg.validate().expect_err("invalid silence distance");
            assert!(matches!(err, ConfigError::InvalidValue { field: f, .. } if f == field));
        }
    }

    #[test]
    fn silence_distance_overrides_apply_from_toml() {
        let overrides = ConfigOverrides::from_toml_str(
            r#"
[silence]
min_split_distance_sec = 1.75
min_edge_distance_sec = 0.5
"#,
        )
        .expect("overrides should parse");
        let mut cfg = Config::default();
        cfg.apply_overrides(overrides);
        cfg.validate().expect("overridden config should be valid");
        assert_eq!(cfg.silence.min_split_distance_sec, 1.75);
        assert_eq!(cfg.silence.min_edge_distance_sec, 0.5);
        assert_eq!(cfg.silence.snap_window_sec, 2.0);
    }

    #[test]
    fn validation_rejects_invalid_metadata_encoding_and_prompt_values() {
        let mut cfg = Config::default();
        cfg.metadata_defaults.track_offset_override = -2;
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidValue { .. })
        ));

        let mut cfg = Config::default();
        cfg.encoding.id3v2_version = 2;
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidValue { .. })
        ));

        let mut cfg = Config::default();
        cfg.encoding.sample_rate = 0;
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidValue { .. })
        ));

        let mut cfg = Config::default();
        cfg.prompt.template = "   ".to_owned();
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::InvalidValue { .. })
        ));

        let mut cfg = Config::default();
        cfg.prompt.template = "Hallo {{unbekannt}}".to_owned();
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::UnknownPlaceholder { .. })
        ));
    }

    #[test]
    fn resolved_track_offset_maps_sentinel_and_non_negative_values() {
        let mut meta = MetadataDefaults::default();
        assert_eq!(meta.resolved_track_offset(), None);
        meta.track_offset_override = 0;
        assert_eq!(meta.resolved_track_offset(), Some(0));
        meta.track_offset_override = 1;
        assert_eq!(meta.resolved_track_offset(), Some(1));
    }

    #[test]
    fn render_default_template_replaces_all_placeholders() {
        let cfg = Config::default();
        let ctx = PromptContext {
            transcript_url: "https://docs.google.com/document/d/demo/edit".to_owned(),
            transcript_excerpt: "Kapitel 58 Text".to_owned(),
            track_list: "track1.mp3 (12.5s)".to_owned(),
            silence_candidates: "track1.mp3: [4.2s]".to_owned(),
            ..Default::default()
        }
        .with_pause_policy(&cfg.pause_policy);

        let rendered = cfg.render_prompt(&ctx).expect("render should succeed");
        assert!(!rendered.contains("{{"));
        assert!(rendered.contains("https://docs.google.com/document/d/demo/edit"));
        assert!(rendered.contains("Kapitel 58 Text"));
        assert!(rendered.contains("track1.mp3 (12.5s)"));
        assert!(rendered.contains("track1.mp3: [4.2s]"));
        assert!(rendered.contains("Nach Titel/Kapitelansage: 1.5 s"));
    }

    #[test]
    fn render_supports_subset_duplicates_whitespace_json_and_no_placeholders() {
        let ctx = PromptContext {
            transcript_url: "doc://local".to_owned(),
            ..Default::default()
        };
        let rendered = render_prompt_template(
            "URL={{ transcript_url }} / {{transcript_url}} / JSON={\"a\":{\"b\":1}}",
            &ctx,
        )
        .expect("render should succeed");
        assert_eq!(
            rendered,
            "URL=doc://local / doc://local / JSON={\"a\":{\"b\":1}}"
        );
        assert_eq!(
            render_prompt_template("Statisches Prompt ohne Platzhalter", &ctx)
                .expect("static template should work"),
            "Statisches Prompt ohne Platzhalter"
        );
    }

    #[test]
    fn render_is_single_pass_and_does_not_expand_context_values() {
        let ctx = PromptContext {
            transcript_excerpt: "Rohinhalt {{unknown}} und {{track_list}}".to_owned(),
            track_list: "track1.mp3".to_owned(),
            ..Default::default()
        };
        let rendered = render_prompt_template("{{transcript_excerpt}}|{{track_list}}", &ctx)
            .expect("context placeholders must stay literal");
        assert_eq!(
            rendered,
            "Rohinhalt {{unknown}} und {{track_list}}|track1.mp3"
        );
    }

    #[test]
    fn template_validation_reports_unknown_empty_and_unclosed_placeholders() {
        let err = validate_prompt_template("Test {{foo}}").expect_err("unknown must fail");
        assert!(matches!(err, ConfigError::UnknownPlaceholder { .. }));
        let msg = err.to_string();
        assert!(msg.contains("{{foo}}"));
        assert!(msg.contains("{{transcript_url}}"));

        for input in ["Test {{}}", "Test {{   }}"] {
            assert!(
                matches!(
                    validate_prompt_template(input),
                    Err(ConfigError::EmptyPlaceholder)
                ),
                "expected EmptyPlaceholder for {input:?}"
            );
        }
        for input in [
            "Test {{transcript_url",
            "Test {{a\nb}}",
            "Test {{a {{track_list}}",
        ] {
            assert!(
                matches!(
                    validate_prompt_template(input),
                    Err(ConfigError::UnclosedPlaceholder)
                ),
                "expected UnclosedPlaceholder for {input:?}"
            );
        }
    }

    #[test]
    fn llm_config_defaults_and_backward_compat_work() {
        let cfg = Config::default();
        assert_eq!(cfg.llm.model, DEFAULT_LLM_MODEL);
        assert_eq!(cfg.llm.model, "gemini-3.8-flash");
        assert_eq!(cfg.llm.timeout_secs, DEFAULT_LLM_TIMEOUT_SECS);
        assert_eq!(cfg.llm.upload_timeout_secs, DEFAULT_LLM_UPLOAD_TIMEOUT_SECS);
        assert_eq!(cfg.llm.max_retries, DEFAULT_LLM_MAX_RETRIES);
        assert_eq!(cfg.llm.initial_backoff_ms, DEFAULT_LLM_INITIAL_BACKOFF_MS);
        assert_eq!(cfg.llm.max_backoff_ms, DEFAULT_LLM_MAX_BACKOFF_MS);
        assert_eq!(cfg.llm.poll_interval_ms, DEFAULT_LLM_POLL_INTERVAL_MS);
        assert_eq!(
            cfg.llm.file_processing_timeout_secs,
            DEFAULT_LLM_FILE_PROCESSING_TIMEOUT_SECS
        );

        let without_llm = Config::from_toml_str("[encoding]\nbitrate = \"256k\"\n")
            .expect("config without [llm] stays compatible");
        assert_eq!(without_llm.llm, LlmConfig::default());
    }

    #[test]
    fn llm_config_overrides_apply_selectively() {
        let overrides = ConfigOverrides::from_toml_str(
            r#"
[llm]
model = "gemini-3.5-flash-lite"
timeout_secs = 90
max_retries = 0
initial_backoff_ms = 250
max_backoff_ms = 2000
"#,
        )
        .expect("llm overrides parse");
        let mut merged = Config::default();
        merged.apply_overrides(overrides);
        merged.validate().expect("merged llm config is valid");
        assert_eq!(merged.llm.model, "gemini-3.5-flash-lite");
        assert_eq!(merged.llm.timeout_secs, 90);
        assert_eq!(merged.llm.max_retries, 0);
        assert_eq!(merged.llm.initial_backoff_ms, 250);
        assert_eq!(merged.llm.max_backoff_ms, 2_000);
        assert_eq!(merged.llm.poll_interval_ms, DEFAULT_LLM_POLL_INTERVAL_MS);
    }

    #[test]
    fn llm_config_rejects_invalid_values_and_api_key_in_toml() {
        let key_in_toml = ConfigOverrides::from_toml_str("[llm]\napi_key = \"secret\"\n")
            .expect_err("api_key must not be accepted in TOML");
        assert!(matches!(key_in_toml, ConfigError::ParseToml(_)));

        let invalid_models = ["", "   ", "gemini/evil", "gemini?key=1", "a..b", "a b"];
        for bad_model in invalid_models {
            let mut cfg = Config::default();
            cfg.llm.model = bad_model.to_owned();
            assert!(
                matches!(
                    cfg.validate(),
                    Err(ConfigError::InvalidValue {
                        field: "llm.model",
                        ..
                    })
                ),
                "expected invalid model error for {bad_model:?}"
            );
        }

        let mut bad_timeout = Config::default();
        bad_timeout.llm.timeout_secs = 0;
        assert!(matches!(
            bad_timeout.validate(),
            Err(ConfigError::InvalidValue {
                field: "llm.timeout_secs",
                ..
            })
        ));

        let mut bad_backoff = Config::default();
        bad_backoff.llm.initial_backoff_ms = 2_000;
        bad_backoff.llm.max_backoff_ms = 1_000;
        assert!(matches!(
            bad_backoff.validate(),
            Err(ConfigError::InvalidValue {
                field: "llm.max_backoff_ms",
                ..
            })
        ));
    }
}

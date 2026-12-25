//! Kernbibliothek für `merge-tracks`.
//!
//! Enthält die gemeinsame Domänen- und Pipeline-Logik für CLI und GUI
//! (Konfiguration, Track-Discovery, Transcript-Parsing, Audio-Analyse,
//! Silence-Snapping, LLM-Integration und `ffmpeg`-Export).

pub mod config;

pub use config::{Config, ConfigError, ConfigOverrides, PromptContext};

/// Anwendungsname für CLI, GUI und Logging.
pub const APP_NAME: &str = "merge-tracks";

/// Aktuelle Crate-Version aus `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Basis-Fehlertyp der Kernbibliothek.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// Fehler beim Laden, Validieren oder Rendern der Konfiguration.
    #[error(transparent)]
    Config(#[from] config::ConfigError),

    /// Platzhalterfehler für noch nicht umgesetzte Module.
    #[error("Funktion noch nicht implementiert: {0}")]
    NotImplemented(&'static str),
}

/// Gibt den formatierten Anwendungsbanner zurück.
#[must_use]
pub fn app_banner() -> String {
    format!("{APP_NAME} v{VERSION}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_are_populated() {
        assert_eq!(APP_NAME, "merge-tracks");
        assert!(!VERSION.is_empty());
    }

    #[test]
    fn app_banner_contains_name_and_version() {
        assert_eq!(app_banner(), format!("merge-tracks v{VERSION}"));
    }

    #[test]
    fn not_implemented_error_formats_message() {
        let err = CoreError::NotImplemented("pipeline");
        assert_eq!(
            err.to_string(),
            "Funktion noch nicht implementiert: pipeline"
        );
    }

    #[test]
    fn config_error_converts_into_core_error() {
        let config_err = ConfigError::EmptyPlaceholder;
        let expected = config_err.to_string();
        let core_err = CoreError::from(config_err);
        assert!(matches!(core_err, CoreError::Config(_)));
        assert_eq!(core_err.to_string(), expected);
    }
}

//! Kernbibliothek für `merge-tracks`.
//!
//! Enthält künftig die gemeinsame Domänen- und Pipeline-Logik für CLI und GUI
//! (Konfiguration, Track-Discovery, Transcript-Parsing, Audio-Analyse,
//! Silence-Snapping, LLM-Integration und `ffmpeg`-Export).

/// Anwendungsname für CLI, GUI und Logging.
pub const APP_NAME: &str = "merge-tracks";

/// Aktuelle Crate-Version aus `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Basis-Fehlertyp der Kernbibliothek.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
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
}

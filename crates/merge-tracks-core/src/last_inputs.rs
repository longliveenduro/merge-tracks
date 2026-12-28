//! Zuletzt verwendete Eingaben der Oberfläche (Issue #41).
//!
//! Anders als `config.toml` ist das reiner Anwendungszustand. Er liegt deshalb
//! gemäß XDG Base Directory Specification unter `$XDG_STATE_HOME` bzw.
//! `~/.local/state/merge-tracks/`. API-Schlüssel gehören nie hinein.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{ConfigError, USER_CONFIG_DIR_NAME};
use crate::user_config::{read_optional, write_atomically};

/// Dateiname für die zuletzt verwendeten Eingaben.
pub const LAST_INPUTS_FILENAME: &str = "last-inputs.toml";

/// Eingaben, die beim nächsten Start wieder vorausgefüllt werden.
///
/// Unbekannte Schlüssel werden beim Lesen ignoriert, fehlende bleiben leer.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LastInputs {
    /// Audio-Ordner mit den `track{i}.mp3`-Dateien.
    pub audio_dir: Option<PathBuf>,
    /// Google-Doc-URL oder Pfad einer lokalen Transcript-Datei.
    pub transcript_source: String,
    /// Explizit gewähltes Cover-Bild.
    pub cover: Option<PathBuf>,
    /// Explizit gewählter Zielordner.
    pub output_dir: Option<PathBuf>,
    /// Ob eine bestehende Zieldatei überschrieben werden darf.
    pub overwrite: bool,
}

/// Standardpfad aus `XDG_STATE_HOME` bzw. `HOME/.local/state`.
#[must_use]
pub fn default_last_inputs_path() -> Option<PathBuf> {
    resolve_path_with(|key| std::env::var_os(key).map(PathBuf::from))
}

/// Liest die gespeicherten Eingaben; ohne Datei sind alle Felder leer.
pub fn load_last_inputs(path: &Path) -> Result<LastInputs, ConfigError> {
    let Some(content) = read_optional(path)? else {
        return Ok(LastInputs::default());
    };
    toml::from_str(&content).map_err(|source| ConfigError::ParseFile {
        path: path.to_path_buf(),
        source,
    })
}

/// Speichert die Eingaben atomar; neue Dateien sind nur für den Nutzer lesbar.
pub fn save_last_inputs(path: &Path, inputs: &LastInputs) -> Result<(), ConfigError> {
    let content = toml::to_string(inputs)?;
    write_atomically(path, &content).map_err(|source| ConfigError::WriteFile {
        path: path.to_path_buf(),
        source,
    })
}

fn resolve_path_with(get_env: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    // Relative XDG-Pfade sind laut Spezifikation ungültig und werden ignoriert.
    let state_home = get_env("XDG_STATE_HOME")
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            get_env("HOME")
                .filter(|home| !home.as_os_str().is_empty())
                .map(|home| home.join(".local/state"))
        })?;
    Some(
        state_home
            .join(USER_CONFIG_DIR_NAME)
            .join(LAST_INPUTS_FILENAME),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn sample() -> LastInputs {
        LastInputs {
            audio_dir: Some(PathBuf::from("/hörbuch/Kapitel 58")),
            transcript_source: "https://docs.google.com/document/d/abc/edit".to_owned(),
            cover: Some(PathBuf::from("/hörbuch/cover.png")),
            output_dir: Some(PathBuf::from("/hörbuch/fertig")),
            overwrite: true,
        }
    }

    /// So schreibt Version 0.1 die Werte. Spätere Versionen müssen das weiterhin
    /// lesen können, sonst gehen Eingaben beim Update verloren.
    const SAVED_BY_0_1: &str = "\
audio_dir = \"/hörbuch/Kapitel 58\"
transcript_source = \"https://docs.google.com/document/d/abc/edit\"
cover = \"/hörbuch/cover.png\"
output_dir = \"/hörbuch/fertig\"
overwrite = true
";

    #[test]
    fn inputs_survive_a_roundtrip_in_the_documented_format() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("neu/merge-tracks/last-inputs.toml");
        save_last_inputs(&path, &sample()).expect("save");
        assert_eq!(fs::read_to_string(&path).expect("read"), SAVED_BY_0_1);
        assert_eq!(load_last_inputs(&path).expect("load"), sample());

        save_last_inputs(&path, &LastInputs::default()).expect("clear");
        assert_eq!(
            load_last_inputs(&path).expect("load"),
            LastInputs::default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn new_state_file_and_directories_are_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("merge-tracks/last-inputs.toml");
        save_last_inputs(&path, &sample()).expect("save");

        let mode = |p: &Path| fs::metadata(p).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().expect("parent")), 0o700);
    }

    #[test]
    fn missing_file_is_empty_and_broken_file_is_reported() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("last-inputs.toml");
        assert_eq!(
            load_last_inputs(&path).expect("missing"),
            LastInputs::default()
        );

        fs::write(&path, "audio_dir = [").expect("write");
        assert!(matches!(
            load_last_inputs(&path),
            Err(ConfigError::ParseFile { .. })
        ));

        fs::write(&path, "overwrite = true\nneu_in_0_2 = 1\n").expect("write");
        assert!(load_last_inputs(&path).expect("newer format").overwrite);
    }

    #[test]
    fn state_path_prefers_absolute_xdg_state_home() {
        let resolve = |xdg: &'static str, home: &'static str| {
            resolve_path_with(move |key| match key {
                "XDG_STATE_HOME" => Some(PathBuf::from(xdg)),
                "HOME" => Some(PathBuf::from(home)),
                _ => None,
            })
        };
        let fallback = PathBuf::from("/home/u/.local/state/merge-tracks/last-inputs.toml");

        assert_eq!(
            resolve("/state", "/home/u"),
            Some(PathBuf::from("/state/merge-tracks/last-inputs.toml"))
        );
        assert_eq!(resolve("", "/home/u"), Some(fallback.clone()));
        assert_eq!(resolve("relativ", "/home/u"), Some(fallback));
        assert_eq!(resolve("", ""), None);
    }
}

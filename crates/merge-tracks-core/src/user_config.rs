//! Dauerhaftes Speichern von Einstellungen in der Benutzerkonfiguration (Issue #40).
//!
//! Geändert wird ausschließlich der Abschnitt `[pause_policy]`; Kommentare,
//! Formatierung und alle übrigen Abschnitte bleiben erhalten. Die Datei liegt
//! unter `$XDG_CONFIG_HOME` bzw. `~/.config`, wird also von Paket-Updates nicht
//! angefasst und gilt nach Neustarts und Versionswechseln weiter.

use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
use std::path::Path;

use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, TableLike, Value};

use crate::config::{Config, ConfigError, ConfigOverrides, PausePolicy};

const PAUSE_SECTION: &str = "pause_policy";

/// Speichert alle sechs Pausenwerte in der Benutzerkonfiguration unter `path`.
///
/// Fehlende Dateien und Verzeichnisse werden angelegt. Ist `policy` ungültig
/// oder wäre die neue Datei nicht ladbar, bleibt die alte Datei unverändert.
pub fn save_user_pause_policy(path: &Path, policy: &PausePolicy) -> Result<(), ConfigError> {
    policy.validate()?;
    let current = read_optional(path)?.unwrap_or_default();
    let mut doc = parse_document(path, &current)?;
    let section = doc.entry(PAUSE_SECTION).or_insert_with(toml_edit::table);
    if let Some(table) = section.as_table_like_mut() {
        for (key, value) in pause_entries(policy) {
            set_float(table, key, value);
        }
    }
    write_if_loadable(path, &current, &doc.to_string())
}

/// Entfernt gespeicherte Pausenwerte, sodass wieder die eingebauten Defaults gelten.
pub fn reset_user_pause_policy(path: &Path) -> Result<(), ConfigError> {
    let Some(current) = read_optional(path)? else {
        return Ok(());
    };
    let mut doc = parse_document(path, &current)?;
    if let Some(table) = doc.get_mut(PAUSE_SECTION).and_then(Item::as_table_like_mut) {
        for (key, _) in pause_entries(&PausePolicy::default()) {
            table.remove(key);
        }
    }
    write_if_loadable(path, &current, &doc.to_string())
}

fn pause_entries(policy: &PausePolicy) -> [(&'static str, f64); 6] {
    [
        ("after_title_sec", policy.after_title_sec),
        ("between_sections_sec", policy.between_sections_sec),
        ("between_tracks_sec", policy.between_tracks_sec),
        ("before_bonus_sec", policy.before_bonus_sec),
        ("min_pause_sec", policy.min_pause_sec),
        ("max_pause_sec", policy.max_pause_sec),
    ]
}

fn read_optional(path: &Path) -> Result<Option<String>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::ReadFile {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn parse_document(path: &Path, content: &str) -> Result<DocumentMut, ConfigError> {
    content.parse().map_err(|source| ConfigError::EditFile {
        path: path.to_path_buf(),
        source,
    })
}

/// Setzt eine Zahl und behält den Kommentar hinter einem vorhandenen Wert bei.
fn set_float(table: &mut dyn TableLike, key: &str, number: f64) {
    if let Some(existing) = table.get_mut(key).and_then(Item::as_value_mut) {
        let decor = existing.decor().clone();
        *existing = Value::from(number);
        *existing.decor_mut() = decor;
    } else {
        table.insert(key, toml_edit::value(number));
    }
}

/// Schreibt `updated` nur, wenn die Konfiguration danach noch geladen werden kann.
fn write_if_loadable(path: &Path, current: &str, updated: &str) -> Result<(), ConfigError> {
    let overrides: ConfigOverrides =
        toml::from_str(updated).map_err(|source| ConfigError::ParseFile {
            path: path.to_path_buf(),
            source,
        })?;
    let mut config = Config::default();
    config.apply_overrides(overrides);
    config.validate()?;
    if updated == current {
        return Ok(());
    }
    write_atomically(path, updated).map_err(|source| ConfigError::WriteFile {
        path: path.to_path_buf(),
        source,
    })
}

/// Ersetzt die Datei in einem Schritt (Temp-Datei + Rename), damit ein Absturz
/// keine halbe Konfiguration hinterlässt. Symlinks und Dateirechte bleiben erhalten.
fn write_atomically(path: &Path, content: &str) -> std::io::Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = parent_dir(&target);
    fs::create_dir_all(dir)?;
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(content.as_bytes())?;
    keep_permissions(&target, temp.as_file())?;
    temp.as_file().sync_all()?;
    temp.persist(&target).map_err(|err| err.error)?;
    Ok(())
}

/// Verzeichnis der Zieldatei; ein bloßer Dateiname liegt in `.`.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Übernimmt die Rechte einer vorhandenen Datei; neue Dateien bleiben privat.
fn keep_permissions(existing: &Path, replacement: &File) -> std::io::Result<()> {
    match fs::metadata(existing) {
        Ok(metadata) => replacement.set_permissions(metadata.permissions()),
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Bewusst ohne `..Default::default()`: Ein neues Feld muss hier und in
    /// `pause_entries` ergänzt werden.
    const CUSTOM: PausePolicy = PausePolicy {
        after_title_sec: 2.1,
        between_sections_sec: 1.2,
        between_tracks_sec: 1.3,
        before_bonus_sec: 2.4,
        min_pause_sec: 0.4,
        max_pause_sec: 4.0,
    };

    /// So schreibt Version 0.1 die Werte. Spätere Versionen müssen das weiterhin
    /// lesen können, sonst gehen Einstellungen beim Update verloren.
    const SAVED_BY_0_1: &str = "\
[pause_policy]
after_title_sec = 2.1
between_sections_sec = 1.2
between_tracks_sec = 1.3
before_bonus_sec = 2.4
min_pause_sec = 0.4
max_pause_sec = 4.0
";

    fn reload(path: &Path) -> Config {
        Config::load_with_paths(Some(path), None, ConfigOverrides::default()).expect("reload")
    }

    #[test]
    fn save_creates_missing_file_and_survives_reload() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("neu/merge-tracks/config.toml");
        save_user_pause_policy(&path, &CUSTOM).expect("save");
        assert_eq!(fs::read_to_string(&path).expect("read"), SAVED_BY_0_1);
        assert_eq!(reload(&path).pause_policy, CUSTOM);
    }

    #[test]
    fn format_written_by_version_0_1_stays_readable() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(&path, SAVED_BY_0_1).expect("write");
        assert_eq!(reload(&path).pause_policy, CUSTOM);
    }

    #[test]
    fn save_keeps_comments_and_foreign_sections() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let original = "# Meine Konfiguration\n[llm]\nmodel = \"gemini-x\"\n\n\
                        [pause_policy]\nafter_title_sec = 2 # handgepflegt\n";
        fs::write(&path, original).expect("write");

        save_user_pause_policy(&path, &CUSTOM).expect("save");

        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("# Meine Konfiguration"));
        assert!(text.contains("after_title_sec = 2.1 # handgepflegt"));
        assert_eq!(reload(&path).llm.model, "gemini-x");
        assert_eq!(reload(&path).pause_policy, CUSTOM);
    }

    #[test]
    fn save_and_reset_handle_inline_tables() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        fs::write(&path, "pause_policy = { after_title_sec = 1.0 }\n").expect("write");

        save_user_pause_policy(&path, &CUSTOM).expect("save");
        assert_eq!(reload(&path).pause_policy, CUSTOM);

        reset_user_pause_policy(&path).expect("reset");
        assert_eq!(reload(&path).pause_policy, PausePolicy::default());
    }

    #[test]
    fn save_leaves_file_untouched_when_result_would_be_invalid() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let swapped = PausePolicy {
            min_pause_sec: 2.0,
            max_pause_sec: 1.0,
            ..CUSTOM
        };
        let err = save_user_pause_policy(&path, &swapped).expect_err("min > max");
        assert!(matches!(err, ConfigError::InvalidValue { .. }));
        assert!(!path.exists());

        for broken in [
            "[pause_policy\n",
            "[unbekannt]\nx = 1\n",
            "pause_policy = 1\n",
        ] {
            fs::write(&path, broken).expect("write");
            assert!(
                save_user_pause_policy(&path, &CUSTOM).is_err(),
                "{broken:?}"
            );
            assert_eq!(fs::read_to_string(&path).expect("read"), broken);
        }
    }

    #[test]
    fn reset_removes_only_pause_values() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        reset_user_pause_policy(&path).expect("missing file is fine");
        assert!(!path.exists());

        fs::write(&path, "[llm]\nmodel = \"gemini-x\"\n").expect("write");
        save_user_pause_policy(&path, &CUSTOM).expect("save");
        reset_user_pause_policy(&path).expect("reset");

        let config = reload(&path);
        assert_eq!(config.pause_policy, PausePolicy::default());
        assert_eq!(config.llm.model, "gemini-x");
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_symlink_and_permissions() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = tempdir().expect("tempdir");
        let real = dir.path().join("dotfiles.toml");
        let link = dir.path().join("config.toml");
        fs::write(&real, "").expect("write");
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).expect("chmod");
        symlink(&real, &link).expect("symlink");

        save_user_pause_policy(&link, &CUSTOM).expect("save");

        let link_type = fs::symlink_metadata(&link).expect("meta").file_type();
        assert!(link_type.is_symlink());
        assert_eq!(reload(&real).pause_policy, CUSTOM);
        let mode = fs::metadata(&real).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }
}

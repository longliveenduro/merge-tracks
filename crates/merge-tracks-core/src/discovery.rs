//! Numerische Erkennung von `track{i}.mp3`-Dateien und optionalen Cover-Bildern.
//!
//! Tracks werden case-insensitiv erkannt (inkl. führender Nullen wie `track01.mp3`)
//! und strikt numerisch sortiert. Lücken in der Nummerierung werden als Warnungen
//! für den Review-Schritt zurückgegeben. Fehlende Cover-Dateien sind kein Fehler.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// Unterstützte Standard-Cover-Dateinamen in absteigender Prioritätsreihenfolge.
pub const COVER_CANDIDATE_FILENAMES: &[&str] = &["cover.png", "cover.jpg", "cover.jpeg"];

const TRACK_PREFIX: &str = "track";
const TRACK_SUFFIX: &str = ".mp3";

/// Fehler bei der Durchsuchung eines Audio-Verzeichnisses.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    /// Das angegebene Verzeichnis existiert nicht.
    #[error("Audio-Verzeichnis '{path}' wurde nicht gefunden")]
    DirectoryNotFound {
        /// Gesuchter Pfad.
        path: PathBuf,
    },

    /// Der angegebene Pfad ist kein Verzeichnis.
    #[error("Pfad '{path}' ist kein Verzeichnis")]
    NotADirectory {
        /// Betroffener Pfad.
        path: PathBuf,
    },

    /// Das Verzeichnis konnte nicht gelesen werden.
    #[error("Verzeichnis '{path}' konnte nicht gelesen werden: {source}")]
    ReadDirectory {
        /// Betroffenes Verzeichnis.
        path: PathBuf,
        /// Ursprünglicher I/O-Fehler.
        #[source]
        source: std::io::Error,
    },

    /// Im Verzeichnis wurden keine passenden `track{i}.mp3`-Dateien gefunden.
    #[error("Keine passenden track{{i}}.mp3-Dateien in '{dir}' gefunden")]
    NoTracksFound {
        /// Durchsuchtes Verzeichnis.
        dir: PathBuf,
    },

    /// Zwei Dateien ergeben denselben numerischen Track-Index (z. B. `track1.mp3` und `track01.mp3`).
    #[error("Doppelter Track-Index {index}: '{first}' und '{second}'")]
    DuplicateTrackIndex {
        /// Kollidierender Index.
        index: u32,
        /// Erste gefundene Datei.
        first: PathBuf,
        /// Zweite gefundene Datei.
        second: PathBuf,
    },

    /// Eine explizit angegebene Cover-Datei existiert nicht oder ist keine reguläre Datei.
    #[error("Explizite Cover-Datei '{path}' wurde nicht gefunden oder ist keine Datei")]
    CoverNotFound {
        /// Angegebener Cover-Pfad.
        path: PathBuf,
    },
}

/// Eine erkannte `track{i}.mp3`-Eingabedatei mit ihrem numerischen Index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredTrack {
    /// Numerischer Track-Index (z. B. `1` für `track01.mp3`).
    pub index: u32,
    /// Pfad zur gefundenen Audiodatei.
    pub path: PathBuf,
}

/// Warnungen aus der Track- und Cover-Erkennung für den Review-Schritt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryWarning {
    /// In der Track-Nummerierung fehlt mindestens eine Nummer.
    NumberingGap {
        /// Letzter vorhandener Track-Index vor der Lücke.
        after_index: u32,
        /// Erster vorhandener Track-Index nach der Lücke.
        before_index: u32,
        /// Erster fehlender Track-Index (inklusiv).
        first_missing: u32,
        /// Letzter fehlender Track-Index (inklusiv).
        last_missing: u32,
    },
    /// Die Track-Nummerierung beginnt nicht bei `1`.
    FirstTrackNotOne {
        /// Kleinster gefundener Track-Index.
        first_index: u32,
    },
    /// Mehrere Cover-Kandidaten gefunden; das höher priorisierte Bild wurde gewählt.
    MultipleCoversFound {
        /// Ausgewählte Cover-Datei.
        selected: PathBuf,
        /// Ignorierte weitere Kandidaten.
        ignored: Vec<PathBuf>,
    },
}

impl DiscoveryWarning {
    /// Gibt die Anzahl fehlender Track-Nummern bei einer [`DiscoveryWarning::NumberingGap`] zurück.
    #[must_use]
    pub fn missing_count(&self) -> Option<u32> {
        match self {
            Self::NumberingGap {
                first_missing,
                last_missing,
                ..
            } => Some(
                last_missing
                    .saturating_sub(*first_missing)
                    .saturating_add(1),
            ),
            _ => None,
        }
    }
}

impl fmt::Display for DiscoveryWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NumberingGap {
                first_missing,
                last_missing,
                ..
            } if first_missing == last_missing => {
                write!(
                    f,
                    "Lücke in der Track-Nummerierung: Track {first_missing} fehlt"
                )
            }
            Self::NumberingGap {
                first_missing,
                last_missing,
                ..
            } => write!(
                f,
                "Lücke in der Track-Nummerierung: Tracks {first_missing}–{last_missing} fehlen"
            ),
            Self::FirstTrackNotOne { first_index } => {
                write!(
                    f,
                    "Track-Nummerierung beginnt bei {first_index} statt bei 1"
                )
            }
            Self::MultipleCoversFound { selected, ignored } => write!(
                f,
                "Mehrere Cover-Dateien gefunden; verwende '{}' ({} weitere ignoriert)",
                selected.display(),
                ignored.len()
            ),
        }
    }
}

/// Ergebnis der Verzeichnis-Erkennung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryResult {
    /// Numerisch sortierte Liste der gefundenen Tracks.
    pub tracks: Vec<DiscoveredTrack>,
    /// Optional gefundenes oder explizit gesetztes Cover-Bild.
    pub cover_path: Option<PathBuf>,
    /// Warnungen (z. B. Nummerierungs-Lücken oder mehrere Cover-Dateien).
    pub warnings: Vec<DiscoveryWarning>,
}

/// Extrahiert den numerischen Track-Index aus einem Dateinamen nach dem Muster `track{i}.mp3`.
///
/// Der Abgleich ist case-insensitiv und akzeptiert führende Nullen (`track01.mp3` -> `Some(1)`).
/// Nicht passende Muster, Unicode-Dateinamen oder `u32`-Überläufe liefern sicher `None`.
#[must_use]
pub fn parse_track_filename(file_name: &str) -> Option<u32> {
    let digits = strip_track_affixes(file_name)?;
    if !is_ascii_digits(digits) {
        return None;
    }
    digits.parse::<u32>().ok()
}

fn strip_track_affixes(file_name: &str) -> Option<&str> {
    let suffix_start = file_name.len().checked_sub(TRACK_SUFFIX.len())?;
    let (stem, suffix) = file_name.split_at_checked(suffix_start)?;
    let (prefix, digits) = stem.split_at_checked(TRACK_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(TRACK_PREFIX) || !suffix.eq_ignore_ascii_case(TRACK_SUFFIX) {
        return None;
    }
    Some(digits)
}

fn is_ascii_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

/// Ermittelt ein optionales Cover-Bild im angegebenen Verzeichnis oder validiert `explicit_cover`.
///
/// Ein fehlendes Standard-Cover ergibt `Ok((None, Vec::new()))` ohne Fehler.
pub fn discover_cover(
    dir: &Path,
    explicit_cover: Option<&Path>,
) -> Result<(Option<PathBuf>, Vec<DiscoveryWarning>), DiscoveryError> {
    if let Some(explicit) = explicit_cover {
        return validate_explicit_cover(explicit).map(|path| (Some(path), Vec::new()));
    }
    let entries = read_dir_files(dir)?;
    Ok(select_cover_from_entries(&entries))
}

/// Durchsucht ein Verzeichnis nach `track{i}.mp3`-Dateien und einem optionalen Cover.
pub fn discover_directory(
    dir: &Path,
    explicit_cover: Option<&Path>,
) -> Result<DiscoveryResult, DiscoveryError> {
    let entries = read_dir_files(dir)?;
    let mut tracks = collect_tracks(&entries);
    tracks.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.path.cmp(&b.path)));

    if tracks.is_empty() {
        return Err(DiscoveryError::NoTracksFound {
            dir: dir.to_path_buf(),
        });
    }
    ensure_unique_track_indices(&tracks)?;

    let mut warnings = detect_numbering_warnings(&tracks);
    let cover_path = match explicit_cover {
        Some(explicit) => Some(validate_explicit_cover(explicit)?),
        None => {
            let (selected, cover_warnings) = select_cover_from_entries(&entries);
            warnings.extend(cover_warnings);
            selected
        }
    };

    Ok(DiscoveryResult {
        tracks,
        cover_path,
        warnings,
    })
}

fn validate_explicit_cover(path: &Path) -> Result<PathBuf, DiscoveryError> {
    if path.is_file() {
        Ok(path.to_path_buf())
    } else {
        Err(DiscoveryError::CoverNotFound {
            path: path.to_path_buf(),
        })
    }
}

fn read_dir_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, DiscoveryError> {
    let read_dir = open_validated_dir(dir)?;

    let mut files = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|source| DiscoveryError::ReadDirectory {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            files.push((name.to_owned(), path));
        }
    }
    Ok(files)
}

fn open_validated_dir(dir: &Path) -> Result<fs::ReadDir, DiscoveryError> {
    if !dir.exists() {
        return Err(DiscoveryError::DirectoryNotFound {
            path: dir.to_path_buf(),
        });
    }
    if !dir.is_dir() {
        return Err(DiscoveryError::NotADirectory {
            path: dir.to_path_buf(),
        });
    }
    fs::read_dir(dir).map_err(|source| DiscoveryError::ReadDirectory {
        path: dir.to_path_buf(),
        source,
    })
}

fn collect_tracks(entries: &[(String, PathBuf)]) -> Vec<DiscoveredTrack> {
    entries
        .iter()
        .filter_map(|(name, path)| {
            parse_track_filename(name).map(|index| DiscoveredTrack {
                index,
                path: path.clone(),
            })
        })
        .collect()
}

fn ensure_unique_track_indices(tracks: &[DiscoveredTrack]) -> Result<(), DiscoveryError> {
    for pair in tracks.windows(2) {
        if pair[0].index == pair[1].index {
            return Err(DiscoveryError::DuplicateTrackIndex {
                index: pair[0].index,
                first: pair[0].path.clone(),
                second: pair[1].path.clone(),
            });
        }
    }
    Ok(())
}

fn detect_numbering_warnings(tracks: &[DiscoveredTrack]) -> Vec<DiscoveryWarning> {
    let mut warnings = Vec::new();
    if let Some(first) = tracks.first()
        && first.index > 1
    {
        warnings.push(DiscoveryWarning::FirstTrackNotOne {
            first_index: first.index,
        });
    }
    for pair in tracks.windows(2) {
        let prev = pair[0].index;
        let next = pair[1].index;
        if next.saturating_sub(prev) > 1 {
            warnings.push(DiscoveryWarning::NumberingGap {
                after_index: prev,
                before_index: next,
                first_missing: prev + 1,
                last_missing: next - 1,
            });
        }
    }
    warnings
}

fn cover_priority(file_name: &str) -> Option<usize> {
    COVER_CANDIDATE_FILENAMES
        .iter()
        .position(|candidate| file_name.eq_ignore_ascii_case(candidate))
}

fn select_cover_from_entries(
    entries: &[(String, PathBuf)],
) -> (Option<PathBuf>, Vec<DiscoveryWarning>) {
    let mut matches: Vec<(usize, &str, PathBuf)> = entries
        .iter()
        .filter_map(|(name, path)| {
            cover_priority(name).map(|prio| (prio, name.as_str(), path.clone()))
        })
        .collect();
    matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

    let mut iter = matches.into_iter().map(|(_, _, path)| path);
    let Some(selected) = iter.next() else {
        return (None, Vec::new());
    };
    let ignored: Vec<PathBuf> = iter.collect();
    let warnings = if ignored.is_empty() {
        Vec::new()
    } else {
        vec![DiscoveryWarning::MultipleCoversFound {
            selected: selected.clone(),
            ignored,
        }]
    };
    (Some(selected), warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn touch(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, b"").expect("create test file");
        path
    }

    #[test]
    fn parse_track_filename_accepts_valid_variants() {
        assert_eq!(parse_track_filename("track1.mp3"), Some(1));
        assert_eq!(parse_track_filename("track01.mp3"), Some(1));
        assert_eq!(parse_track_filename("TRACK10.MP3"), Some(10));
        assert_eq!(parse_track_filename("Track002.Mp3"), Some(2));
        assert_eq!(parse_track_filename("track0.mp3"), Some(0));
    }

    #[test]
    fn parse_track_filename_rejects_invalid_and_unicode_names() {
        for name in [
            "track.mp3",
            "track_1.mp3",
            "track-1.mp3",
            "track1.wav",
            "other.mp3",
            "hörbuch.mp3",
            "trackä.mp3",
            "track999999999999.mp3",
            "track1.mp3.bak",
        ] {
            assert_eq!(parse_track_filename(name), None, "should reject {name}");
        }
    }

    #[test]
    fn discover_directory_sorts_numerically_without_cover() {
        let temp = tempdir().expect("tempdir");
        for name in ["track10.mp3", "track2.mp3", "track1.mp3", "track03.mp3"] {
            touch(temp.path(), name);
        }
        touch(temp.path(), "notes.txt");

        let result = discover_directory(temp.path(), None).expect("discovery should succeed");
        let indices: Vec<u32> = result.tracks.iter().map(|t| t.index).collect();
        assert_eq!(indices, vec![1, 2, 3, 10]);
        assert_eq!(result.cover_path, None);
        assert_eq!(
            result.warnings,
            vec![DiscoveryWarning::NumberingGap {
                after_index: 3,
                before_index: 10,
                first_missing: 4,
                last_missing: 9,
            }]
        );
    }

    #[test]
    fn discover_directory_has_no_warnings_for_contiguous_tracks() {
        let temp = tempdir().expect("tempdir");
        for name in ["track01.mp3", "track2.mp3", "track3.mp3"] {
            touch(temp.path(), name);
        }

        let result = discover_directory(temp.path(), None).expect("discovery should succeed");
        let indices: Vec<u32> = result.tracks.iter().map(|t| t.index).collect();
        assert_eq!(indices, vec![1, 2, 3]);
        assert_eq!(result.cover_path, None);
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn discover_directory_reports_gaps_and_non_one_start() {
        let temp = tempdir().expect("tempdir");
        for name in ["track2.mp3", "track4.mp3", "track7.mp3", "track100000.mp3"] {
            touch(temp.path(), name);
        }

        let result = discover_directory(temp.path(), None).expect("discovery should succeed");
        assert_eq!(result.warnings.len(), 4);
        assert!(matches!(
            result.warnings[0],
            DiscoveryWarning::FirstTrackNotOne { first_index: 2 }
        ));
        assert_eq!(
            result.warnings[1],
            DiscoveryWarning::NumberingGap {
                after_index: 2,
                before_index: 4,
                first_missing: 3,
                last_missing: 3,
            }
        );
        assert_eq!(result.warnings[1].missing_count(), Some(1));
        assert!(result.warnings[1].to_string().contains("Track 3 fehlt"));
        assert_eq!(result.warnings[2].missing_count(), Some(2));
        assert!(result.warnings[2].to_string().contains("Tracks 5–6 fehlen"));
        assert_eq!(result.warnings[3].missing_count(), Some(99_992));
    }

    #[test]
    fn discover_directory_rejects_duplicate_track_indices() {
        let temp = tempdir().expect("tempdir");
        touch(temp.path(), "track1.mp3");
        touch(temp.path(), "track01.mp3");

        let err = discover_directory(temp.path(), None).expect_err("duplicate must fail");
        assert!(matches!(
            err,
            DiscoveryError::DuplicateTrackIndex { index: 1, .. }
        ));
    }

    #[test]
    fn discover_cover_handles_case_insensitivity_and_priority() {
        let temp = tempdir().expect("tempdir");
        touch(temp.path(), "track1.mp3");
        let jpeg = touch(temp.path(), "cover.jpeg");
        let jpg = touch(temp.path(), "Cover.JPG");

        let (selected, warnings) =
            discover_cover(temp.path(), None).expect("cover discovery should succeed");
        assert_eq!(selected, Some(jpg.clone()));
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0],
            DiscoveryWarning::MultipleCoversFound {
                selected: jpg,
                ignored: vec![jpeg],
            }
        );

        let png = touch(temp.path(), "cover.png");
        let result = discover_directory(temp.path(), None).expect("discovery should succeed");
        assert_eq!(result.cover_path, Some(png));
        assert_eq!(result.warnings.len(), 1);
        assert!(
            result.warnings[0]
                .to_string()
                .contains("2 weitere ignoriert")
        );
    }

    #[test]
    fn discover_cover_handles_explicit_cover_and_missing_explicit_cover() {
        let temp = tempdir().expect("tempdir");
        touch(temp.path(), "track1.mp3");
        let custom = touch(temp.path(), "custom-art.png");

        let result =
            discover_directory(temp.path(), Some(&custom)).expect("explicit cover should succeed");
        assert_eq!(result.cover_path, Some(custom));
        assert!(result.warnings.is_empty());

        let missing = temp.path().join("does-not-exist.png");
        assert!(matches!(
            discover_directory(temp.path(), Some(&missing)),
            Err(DiscoveryError::CoverNotFound { .. })
        ));
    }

    #[test]
    fn discover_directory_ignores_subdirectories_and_handles_missing_paths() {
        let temp = tempdir().expect("tempdir");
        fs::create_dir(temp.path().join("track1.mp3")).expect("create track subdir");
        fs::create_dir(temp.path().join("cover.png")).expect("create cover subdir");
        assert!(matches!(
            discover_directory(temp.path(), None),
            Err(DiscoveryError::NoTracksFound { .. })
        ));

        let file_path = touch(temp.path(), "not-a-dir.txt");
        assert!(matches!(
            discover_directory(&file_path, None),
            Err(DiscoveryError::NotADirectory { .. })
        ));
        assert!(matches!(
            discover_directory(&temp.path().join("missing"), None),
            Err(DiscoveryError::DirectoryNotFound { .. })
        ));
    }
}

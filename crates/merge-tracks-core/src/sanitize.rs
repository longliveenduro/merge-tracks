//! Sichere Bereinigung abgeleiteter Zieldateinamen.
//!
//! Schützt gegen Path-Traversal (`/` , `\` , `..`), Steuer- und BiDi-Zeichen
//! (inkl. NUL-Smuggling wie `.\0.`), reservierte Windows-/FAT-Dateinamen sowie
//! überlange UTF-8-Dateinamen.

use std::path::{Component, Path, PathBuf};

/// Maximale Dateinamenlänge in UTF-8-Bytes (Standardlimit auf Linux/ext4).
pub const MAX_FILENAME_BYTES: usize = 255;

/// Kanonische Dateiendung für exportierte Kapitel-Tracks.
pub const MP3_EXTENSION: &str = ".mp3";

const FORBIDDEN_FILENAME_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

const TYPOGRAPHIC_DASHES: &[char] = &['\u{2012}', '\u{2013}', '\u{2014}', '\u{2015}', '\u{2212}'];

pub(crate) fn is_typographic_dash(ch: char) -> bool {
    TYPOGRAPHIC_DASHES.contains(&ch)
}

const RESERVED_WINDOWS_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Fehler bei der Bereinigung eines Zieldateinamens.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SanitizeError {
    /// Nach Entfernen unzulässiger Zeichen bleibt kein gültiger Dateiname übrig.
    #[error("Zieldateiname ist nach der Bereinigung leer")]
    EmptyFilename,
}

/// Bereinigt einen allgemeinen Dateinamen ohne erzwungene `.mp3`-Endung.
pub fn sanitize_filename(raw: &str) -> Result<String, SanitizeError> {
    let cleaned = sanitize_stem(raw, MAX_FILENAME_BYTES)?;
    debug_assert!(is_safe_filename(&cleaned));
    Ok(cleaned)
}

/// Bereinigt einen abgeleiteten MP3-Zieldateinamen und normalisiert die Endung auf `.mp3`.
pub fn sanitize_mp3_filename(raw: &str) -> Result<String, SanitizeError> {
    let normalized = strip_controls_preserve_whitespace(raw);
    let trimmed = normalized.trim();
    let stem_raw = strip_mp3_suffix_case_insensitive(trimmed);
    let budget = MAX_FILENAME_BYTES.saturating_sub(MP3_EXTENSION.len());
    let stem = sanitize_stem(stem_raw, budget)?;
    let result = format!("{stem}{MP3_EXTENSION}");
    debug_assert!(is_safe_filename(&result));
    Ok(result)
}

/// Prüft, ob `name` ein sicherer, einzelner Dateiname ohne Pfad- oder Steuerzeichen ist.
#[must_use]
pub fn is_safe_filename(name: &str) -> bool {
    if !has_valid_filename_surface(name) || name.chars().any(is_disallowed_in_safe_filename) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn has_valid_filename_surface(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FILENAME_BYTES
        && !name.contains("..")
        && !name.starts_with(is_edge_trim_char)
        && !name.ends_with(is_edge_trim_char)
}

/// Verbindet `output_dir` sicher mit einem bereinigten MP3-Dateinamen.
pub fn safe_output_path(output_dir: &Path, raw_filename: &str) -> Result<PathBuf, SanitizeError> {
    Ok(output_dir.join(sanitize_mp3_filename(raw_filename)?))
}

fn sanitize_stem(raw: &str, max_bytes: usize) -> Result<String, SanitizeError> {
    let mapped = map_stem_chars(raw);
    let collapsed = collapse_repeated_separators(&mapped);
    let trimmed = collapsed.trim_matches(is_edge_trim_char);
    if trimmed.is_empty() {
        return Err(SanitizeError::EmptyFilename);
    }

    let mut stem = truncate_utf8_bytes(trimmed, max_bytes)
        .trim_matches(is_edge_trim_char)
        .to_owned();
    if stem.is_empty() {
        return Err(SanitizeError::EmptyFilename);
    }

    if is_reserved_windows_name(&stem) {
        if stem.len() >= max_bytes {
            let shortened = truncate_utf8_bytes(&stem, max_bytes.saturating_sub(1))
                .trim_matches(is_edge_trim_char)
                .to_owned();
            if shortened.is_empty() {
                return Err(SanitizeError::EmptyFilename);
            }
            stem = shortened;
        }
        stem.push('_');
    }
    Ok(stem)
}

fn strip_controls_preserve_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_whitespace() {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn strip_mp3_suffix_case_insensitive(input: &str) -> &str {
    let suffix_len = MP3_EXTENSION.len();
    if input.len() >= suffix_len
        && let Some(suffix) = input.get(input.len() - suffix_len..)
        && suffix.eq_ignore_ascii_case(MP3_EXTENSION)
    {
        return &input[..input.len() - suffix_len];
    }
    input
}

fn map_stem_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_whitespace() {
            out.push(' ');
        } else if ch.is_control() {
            continue;
        } else {
            push_sanitized_char(&mut out, ch);
        }
    }
    out
}

fn push_sanitized_char(out: &mut String, ch: char) {
    if ch == ':' {
        out.push_str(" - ");
    } else if ch == '/' || ch == '\\' || is_typographic_dash(ch) {
        out.push('-');
    } else if FORBIDDEN_FILENAME_CHARS.contains(&ch) {
        out.push(' ');
    } else {
        out.push(ch);
    }
}

fn collapse_repeated_separators(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev: Option<char> = None;
    for ch in input.chars() {
        let is_collapsible = matches!(ch, '.' | ' ' | '-');
        if is_collapsible && prev == Some(ch) {
            continue;
        }
        out.push(ch);
        prev = Some(ch);
    }
    out
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = 0;
    for (idx, ch) in input.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &input[..end]
}

fn is_reserved_windows_name(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem);
    RESERVED_WINDOWS_NAMES
        .iter()
        .any(|reserved| base.eq_ignore_ascii_case(reserved))
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn is_edge_trim_char(ch: char) -> bool {
    matches!(ch, ' ' | '.' | '-')
}

fn is_disallowed_in_safe_filename(ch: char) -> bool {
    is_bidi_control(ch) || ch.is_control() || FORBIDDEN_FILENAME_CHARS.contains(&ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_reference_filename_and_normalizes_mp3_extension() {
        let expected = "Der Antichrist - Fluch auf das Christenthum - Kapitel 58.mp3";
        assert_eq!(
            sanitize_mp3_filename(expected).expect("reference"),
            expected
        );
        assert_eq!(
            sanitize_mp3_filename("Der Antichrist - Fluch auf das Christenthum - Kapitel 58")
                .expect("without ext"),
            expected
        );
        assert_eq!(
            sanitize_mp3_filename("Kapitel 58.MP3\n").expect("uppercase ext"),
            "Kapitel 58.mp3"
        );
    }

    #[test]
    fn blocks_path_traversal_and_dot_segments() {
        assert_eq!(
            sanitize_mp3_filename("../../etc/passwd").expect("passwd"),
            "etc-passwd.mp3"
        );
        assert_eq!(
            sanitize_mp3_filename("../Kapitel 1.mp3").expect("parent"),
            "Kapitel 1.mp3"
        );
        assert_eq!(
            sanitize_mp3_filename("a/b\\c.mp3").expect("slashes"),
            "a-b-c.mp3"
        );
        assert_eq!(
            sanitize_mp3_filename(".hidden.mp3").expect("hidden"),
            "hidden.mp3"
        );
        assert_eq!(
            sanitize_mp3_filename("foo..bar.mp3").expect("double dot"),
            "foo.bar.mp3"
        );
        for empty in ["..", ".", "../../../"] {
            assert_eq!(
                sanitize_mp3_filename(empty),
                Err(SanitizeError::EmptyFilename)
            );
        }
    }

    #[test]
    fn strips_control_chars_ansi_escapes_and_bidi_overrides() {
        assert_eq!(
            sanitize_mp3_filename("\0"),
            Err(SanitizeError::EmptyFilename)
        );
        assert_eq!(
            sanitize_mp3_filename(".\0."),
            Err(SanitizeError::EmptyFilename)
        );
        assert_eq!(
            sanitize_mp3_filename("Kapitel\n58\t\r.mp3").expect("whitespace"),
            "Kapitel 58.mp3"
        );
        let ansi = sanitize_mp3_filename("Kapitel\x1b58.mp3").expect("ansi");
        assert_eq!(ansi, "Kapitel58.mp3");
        let bidi = sanitize_mp3_filename("\u{202E}3pm.exe").expect("bidi");
        assert_eq!(bidi, "3pm.exe.mp3");
        assert!(is_safe_filename(&bidi));
    }

    #[test]
    fn replaces_forbidden_chars_and_collapses_spaces() {
        assert_eq!(
            sanitize_mp3_filename("Der Antichrist: Fluch").expect("colon"),
            "Der Antichrist - Fluch.mp3"
        );
        assert_eq!(
            sanitize_mp3_filename("A <B> \"C\" | D ? * E").expect("forbidden"),
            "A B C D E.mp3"
        );
        assert_eq!(
            sanitize_filename("  Kapitel   58  ").expect("general"),
            "Kapitel 58"
        );
    }

    #[test]
    fn normalizes_typographic_dashes_in_filenames() {
        assert_eq!(
            sanitize_mp3_filename("Der Antichrist – Fluch auf das Christenthum — Kapitel 59.mp3")
                .expect("en and em dash"),
            "Der Antichrist - Fluch auf das Christenthum - Kapitel 59.mp3"
        );
        assert_eq!(
            sanitize_mp3_filename("2020–2025 − Test.mp3").expect("en dash and minus"),
            "2020-2025 - Test.mp3"
        );
        assert_eq!(
            sanitize_mp3_filename("Der Antichrist –– Fluch.mp3").expect("double en dash"),
            "Der Antichrist - Fluch.mp3"
        );
        assert_eq!(
            sanitize_mp3_filename("–Kapitel 1—.mp3").expect("edge dashes"),
            "Kapitel 1.mp3"
        );
        assert_eq!(
            sanitize_mp3_filename("–––"),
            Err(SanitizeError::EmptyFilename)
        );
    }

    #[test]
    fn suffixes_reserved_windows_names() {
        assert_eq!(sanitize_mp3_filename("CON").expect("CON"), "CON_.mp3");
        assert_eq!(sanitize_mp3_filename("nul.mp3").expect("nul"), "nul_.mp3");
        assert_eq!(sanitize_mp3_filename("LPT1").expect("LPT1"), "LPT1_.mp3");
        assert_eq!(sanitize_filename("PRN").expect("PRN"), "PRN_");
    }

    #[test]
    fn truncates_ascii_and_multibyte_utf8_within_byte_limit() {
        let long_ascii = "a".repeat(400);
        let sanitized_ascii = sanitize_mp3_filename(&long_ascii).expect("long ascii");
        assert_eq!(sanitized_ascii.len(), MAX_FILENAME_BYTES);
        assert!(sanitized_ascii.ends_with(".mp3"));
        assert!(is_safe_filename(&sanitized_ascii));

        let long_umlauts = "ä".repeat(200);
        let sanitized_utf8 = sanitize_mp3_filename(&long_umlauts).expect("long utf8");
        assert!(sanitized_utf8.len() <= MAX_FILENAME_BYTES);
        assert!(sanitized_utf8.ends_with(".mp3"));
        assert!(is_safe_filename(&sanitized_utf8));
    }

    #[test]
    fn rejects_empty_or_punctuation_only_inputs() {
        for raw in ["", "   ", "\t\n", "<>:\"|?*", "---", ".mp3"] {
            assert_eq!(
                sanitize_mp3_filename(raw),
                Err(SanitizeError::EmptyFilename),
                "should reject {raw:?}"
            );
        }
    }

    #[test]
    fn safe_output_path_and_is_safe_filename_checks() {
        let path =
            safe_output_path(Path::new("/tmp/out"), "../Kapitel 1.mp3").expect("safe output path");
        assert_eq!(path, PathBuf::from("/tmp/out/Kapitel 1.mp3"));

        assert!(is_safe_filename("Kapitel 58.mp3"));
        assert!(!is_safe_filename(""));
        assert!(!is_safe_filename("a/b.mp3"));
        assert!(!is_safe_filename("foo..bar.mp3"));
        assert!(!is_safe_filename(".hidden.mp3"));
        assert!(!is_safe_filename("bad\0.mp3"));
    }
}

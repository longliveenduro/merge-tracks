//! Merkt sich die Eingaben des Hauptfensters über Neustarts hinweg (Issue #41).
//!
//! Geänderte Felder werden sofort gespeichert. Prompt-Template und Modell liegen
//! wie die Pausen in der Benutzerkonfiguration (siehe [`GuiSettings`]); der
//! API-Schlüssel wird hier nie gelesen oder geschrieben.

use std::path::{Path, PathBuf};

use merge_tracks_core::{LastInputs, UserConfigSource, load_last_inputs, save_last_inputs};

use crate::state::GuiSettings;

/// Ergebnis des Wiederherstellens für die Anzeige im Fenster.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// Titel und Beschreibung für die Fehlerkarte.
    pub problem: Option<(String, String)>,
    /// Gemerkte Pfade, die es nicht mehr gibt.
    pub missing: Vec<&'static str>,
}

impl RestoreReport {
    /// Kurzer Hinweis auf nicht wiederhergestellte Felder.
    #[must_use]
    pub fn notice(&self) -> Option<String> {
        (!self.missing.is_empty()).then(|| {
            format!(
                "Nicht mehr gefunden, daher leer: {}",
                self.missing.join(", ")
            )
        })
    }

    fn keep_existing(
        &mut self,
        label: &'static str,
        path: Option<&Path>,
        exists: fn(&Path) -> bool,
    ) -> Option<PathBuf> {
        let path = path?;
        if exists(path) {
            return Some(path.to_path_buf());
        }
        self.missing.push(label);
        None
    }
}

/// Rohwerte der Formularfelder, an denen Änderungen erkannt werden.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FieldValues {
    audio_dir: Option<PathBuf>,
    transcript_source: String,
    cover: Option<PathBuf>,
    output_override: Option<PathBuf>,
    overwrite: bool,
}

impl FieldValues {
    fn of(settings: &GuiSettings) -> Self {
        Self {
            audio_dir: settings.audio_dir.clone(),
            transcript_source: settings.transcript_source.clone(),
            cover: settings.explicit_cover.clone(),
            output_override: settings.output_override.clone(),
            overwrite: settings.overwrite,
        }
    }

    /// Überträgt nur die seit `before` geänderten Felder nach `stored`.
    fn apply_changes(&self, before: &Self, stored: &mut LastInputs) {
        if self.audio_dir != before.audio_dir {
            stored.audio_dir.clone_from(&self.audio_dir);
        }
        if self.transcript_source != before.transcript_source {
            stored.transcript_source.clone_from(&self.transcript_source);
        }
        if self.cover != before.cover {
            stored.cover.clone_from(&self.cover);
        }
        if self.output_override != before.output_override {
            stored.output_dir = self
                .output_override
                .as_deref()
                .and_then(|target| output_folder(target, self.audio_dir.as_deref()));
        }
        if self.overwrite != before.overwrite {
            stored.overwrite = self.overwrite;
        }
    }
}

/// Gemerkter Stand der Eingaben samt Speicherort.
#[derive(Debug, Default)]
pub struct InputMemory {
    path: Option<PathBuf>,
    stored: LastInputs,
    seen: FieldValues,
}

impl InputMemory {
    /// Lädt die Datei unter `path` und füllt damit die Felder in `settings`.
    ///
    /// Ohne `path` wird weder gelesen noch gespeichert.
    pub fn restore(
        path: Option<PathBuf>,
        settings: &mut GuiSettings,
        user_config: &UserConfigSource,
    ) -> (Self, RestoreReport) {
        let mut report = RestoreReport::default();
        let stored = match path.as_deref().map(load_last_inputs) {
            Some(Ok(stored)) => stored,
            Some(Err(err)) => {
                report.problem = Some((
                    "Zuletzt verwendete Eingaben nicht lesbar".to_owned(),
                    err.to_string(),
                ));
                LastInputs::default()
            }
            None => LastInputs::default(),
        };
        fill_settings(&stored, settings, user_config, &mut report);
        let seen = FieldValues::of(settings);
        (Self { path, stored, seen }, report)
    }

    /// Speichert die Felder, die sich seit dem letzten Aufruf geändert haben.
    ///
    /// Nicht wiederhergestellte Pfade bleiben gespeichert, bis der Nutzer das
    /// jeweilige Feld ändert (z. B. bei einem noch nicht eingehängten Laufwerk).
    pub fn remember(&mut self, settings: &GuiSettings) -> Result<(), String> {
        let now = FieldValues::of(settings);
        if now == self.seen {
            return Ok(());
        }
        let mut next = self.stored.clone();
        now.apply_changes(&self.seen, &mut next);
        self.seen = now;
        if next == self.stored {
            return Ok(());
        }
        self.stored = next;
        match &self.path {
            Some(path) => save_last_inputs(path, &self.stored).map_err(|err| err.to_string()),
            None => Ok(()),
        }
    }
}

fn fill_settings(
    stored: &LastInputs,
    settings: &mut GuiSettings,
    user_config: &UserConfigSource,
    report: &mut RestoreReport,
) {
    let audio_dir = report.keep_existing("Audio-Ordner", stored.audio_dir.as_deref(), Path::is_dir);
    if let Some(dir) = audio_dir
        && let Err(err) = settings.select_audio_dir(dir, user_config)
    {
        report.problem = Some(("Ordner-Konfiguration fehlerhaft".to_owned(), err));
    }
    settings
        .transcript_source
        .clone_from(&stored.transcript_source);
    settings.explicit_cover = report.keep_existing("Cover", stored.cover.as_deref(), Path::is_file);
    settings.output_override =
        report.keep_existing("Zielordner", stored.output_dir.as_deref(), Path::is_dir);
    settings.overwrite = stored.overwrite;
}

/// Nur der Ordner wird gemerkt, denn ein Dateiname gehört zu genau einem Kapitel.
/// Liegt er im Audio-Ordner selbst, bleibt es bei „automatisch“.
pub(crate) fn output_folder(target: &Path, audio_dir: Option<&Path>) -> Option<PathBuf> {
    let folder = if target.is_dir() {
        target
    } else {
        target.parent()?
    };
    let automatic = folder.as_os_str().is_empty() || Some(folder) == audio_dir;
    (!automatic).then(|| folder.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::{TempDir, tempdir};

    struct Fixture {
        root: TempDir,
        chapter: PathBuf,
        cover: PathBuf,
        target: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempdir().expect("tempdir");
            let chapter = root.path().join("Kapitel 1");
            let target = root.path().join("fertig");
            let cover = root.path().join("cover.png");
            fs::create_dir(&chapter).expect("chapter");
            fs::create_dir(&target).expect("target");
            fs::write(chapter.join("track1.mp3"), "a").expect("track");
            fs::write(&cover, "x").expect("cover");
            Self {
                root,
                chapter,
                cover,
                target,
            }
        }

        fn state_file(&self) -> PathBuf {
            self.root.path().join("state/last-inputs.toml")
        }

        /// Entspricht einem Programmstart.
        fn start(&self) -> (InputMemory, GuiSettings, RestoreReport) {
            let (mut settings, _) = GuiSettings::load_initial(&UserConfigSource::Disabled);
            let (memory, report) = InputMemory::restore(
                Some(self.state_file()),
                &mut settings,
                &UserConfigSource::Disabled,
            );
            (memory, settings, report)
        }
    }

    #[test]
    fn inputs_are_restored_after_restart() {
        let fx = Fixture::new();
        let (mut memory, mut settings, report) = fx.start();
        assert_eq!(report, RestoreReport::default());
        assert!(!fx.state_file().exists());

        settings.audio_dir = Some(fx.chapter.clone());
        settings.transcript_source = "https://docs.google.com/document/d/abc".to_owned();
        settings.explicit_cover = Some(fx.cover.clone());
        settings.output_override = Some(fx.target.join("Buch - Kapitel 1.mp3"));
        settings.overwrite = true;
        memory.remember(&settings).expect("save");

        let (_, restored, report) = fx.start();
        assert_eq!(report, RestoreReport::default());
        assert_eq!(restored.audio_dir, settings.audio_dir);
        assert_eq!(restored.transcript_source, settings.transcript_source);
        assert_eq!(restored.explicit_cover, settings.explicit_cover);
        assert_eq!(restored.output_override.as_ref(), Some(&fx.target));
        assert!(restored.overwrite);
    }

    #[test]
    fn missing_paths_are_skipped_but_kept_until_changed() {
        let fx = Fixture::new();
        let gone = fx.root.path().join("weg");
        let stored = LastInputs {
            audio_dir: Some(gone.clone()),
            cover: Some(gone.join("cover.png")),
            output_dir: Some(gone.clone()),
            ..LastInputs::default()
        };
        save_last_inputs(&fx.state_file(), &stored).expect("save");

        let (mut memory, mut settings, report) = fx.start();
        assert_eq!(report.missing, ["Audio-Ordner", "Cover", "Zielordner"]);
        assert!(report.notice().expect("notice").contains("Cover"));
        assert_eq!(settings.audio_dir, None);
        assert_eq!(settings.explicit_cover, None);
        assert_eq!(settings.output_override, None);

        settings.transcript_source = "buch.txt".to_owned();
        memory.remember(&settings).expect("save");
        let kept = load_last_inputs(&fx.state_file()).expect("load");
        assert_eq!(kept.audio_dir, stored.audio_dir);
        assert_eq!(kept.cover, stored.cover);
        assert_eq!(kept.transcript_source, "buch.txt");

        settings.audio_dir = Some(fx.chapter.clone());
        memory.remember(&settings).expect("save");
        let replaced = load_last_inputs(&fx.state_file()).expect("load");
        assert_eq!(replaced.audio_dir.as_ref(), Some(&fx.chapter));
    }

    #[test]
    fn cleared_fields_stay_empty_and_api_key_is_never_written() {
        let fx = Fixture::new();
        let (mut memory, mut settings, _) = fx.start();
        settings.session_api_key = "streng-geheim".to_owned();
        settings.transcript_source = "buch.txt".to_owned();
        settings.explicit_cover = Some(fx.cover.clone());
        memory.remember(&settings).expect("save");
        let text = fs::read_to_string(fx.state_file()).expect("read");
        assert!(!text.contains("streng-geheim"), "{text}");

        settings.transcript_source.clear();
        settings.explicit_cover = None;
        memory.remember(&settings).expect("save");
        let (_, restored, _) = fx.start();
        assert_eq!(restored.transcript_source, "");
        assert_eq!(restored.explicit_cover, None);
    }

    #[test]
    fn only_a_folder_outside_the_audio_dir_is_remembered_as_target() {
        let fx = Fixture::new();
        let chapter = fx.chapter.as_path();
        let file = chapter.join("x.mp3");

        assert_eq!(output_folder(&file, Some(chapter)), None);
        assert_eq!(output_folder(Path::new("x.mp3"), Some(chapter)), None);
        assert_eq!(output_folder(&file, None), Some(fx.chapter.clone()));
        assert_eq!(
            output_folder(&fx.target, Some(chapter)),
            Some(fx.target.clone())
        );
    }

    #[test]
    fn broken_files_are_reported_without_blocking_the_start() {
        let fx = Fixture::new();
        fs::create_dir_all(fx.root.path().join("state")).expect("state dir");
        fs::write(fx.state_file(), "overwrite = [").expect("write");
        let (mut memory, mut settings, report) = fx.start();
        let title = report.problem.expect("problem").0;
        assert!(title.contains("nicht lesbar"), "{title}");

        settings.audio_dir = Some(fx.chapter.clone());
        memory.remember(&settings).expect("replace broken file");

        fs::write(fx.chapter.join(".merge-tracks.toml"), "[pause_policy\n").expect("write");
        let (_, restored, report) = fx.start();
        assert_eq!(restored.audio_dir.as_ref(), Some(&fx.chapter));
        assert!(report.problem.expect("problem").0.contains("Ordner"));
    }

    #[test]
    fn switching_audio_dir_keeps_input_memory_in_sync() {
        let fx = Fixture::new();
        let ch59 = fx.root.path().join("Kapitel 59");
        fs::create_dir(&ch59).expect("ch59");
        let (mut memory, mut settings, _) = fx.start();

        settings
            .select_audio_dir(fx.chapter.clone(), &UserConfigSource::Disabled)
            .expect("select ch58");
        settings.output_override = Some(fx.chapter.join("Kapitel 58.mp3"));
        memory.remember(&settings).expect("remember ch58");

        settings
            .select_audio_dir(ch59, &UserConfigSource::Disabled)
            .expect("select ch59");
        memory.remember(&settings).expect("remember ch59");
        assert_eq!(settings.output_override, None);
        assert_eq!(
            load_last_inputs(&fx.state_file()).expect("load").output_dir,
            None
        );

        settings.output_override = Some(fx.target.join("Kapitel 59.mp3"));
        memory.remember(&settings).expect("remember target file");

        settings
            .select_audio_dir(fx.chapter.clone(), &UserConfigSource::Disabled)
            .expect("back to ch58");
        memory.remember(&settings).expect("remember target folder");
        assert_eq!(settings.output_override.as_ref(), Some(&fx.target));
        assert_eq!(
            load_last_inputs(&fx.state_file()).expect("load").output_dir,
            Some(fx.target.clone())
        );

        settings
            .select_audio_dir(fx.target.clone(), &UserConfigSource::Disabled)
            .expect("select target as audio dir");
        memory.remember(&settings).expect("remember cleared target");
        assert_eq!(settings.output_override, None);
        assert_eq!(
            load_last_inputs(&fx.state_file()).expect("load").output_dir,
            None
        );
    }
}

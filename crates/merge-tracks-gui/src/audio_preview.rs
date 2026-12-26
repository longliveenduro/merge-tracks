//! Lebensdauer-sicherer Wiedergabe-Controller für temporäre Audio-Vorschau-Clips.
//!
//! Hält den [`PreviewClip`] (`NamedTempFile`) genau so lange am Leben, wie
//! `gtk::MediaFile` auf die Datei zugreift. Vor jedem Wechsel oder beim
//! Beenden werden `pause()` und `clear()` ausgeführt, damit GStreamer das
//! Dateihandle freigibt, bevor die temporäre WAV-Datei gelöscht wird.

use std::fmt;

use merge_tracks_core::PreviewClip;
use relm4::ComponentSender;
use relm4::gtk;
use relm4::gtk::prelude::*;

use crate::app::{App, AppMsg, ReviewMsg};

struct ActivePlayback {
    media: gtk::MediaFile,
    _clip: PreviewClip,
}

/// Verwaltet die aktive GTK4-Audio-Vorschau samt temporärer WAV-Datei.
#[derive(Default)]
pub struct AudioPreviewPlayer {
    active: Option<ActivePlayback>,
}

impl fmt::Debug for AudioPreviewPlayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioPreviewPlayer")
            .field("active", &self.active.is_some())
            .finish()
    }
}

impl AudioPreviewPlayer {
    /// Startet die Wiedergabe von `clip` und gibt das gebundene [`gtk::MediaFile`] zurück.
    pub fn play(
        &mut self,
        request_id: u64,
        clip: PreviewClip,
        sender: &ComponentSender<App>,
    ) -> gtk::MediaFile {
        self.stop();
        let media = gtk::MediaFile::for_filename(clip.path());
        let ended_sender = sender.clone();
        media.connect_ended_notify(move |stream| {
            if stream.is_ended() {
                ended_sender.input(AppMsg::Review(ReviewMsg::PreviewEnded(request_id)));
            }
        });
        let error_sender = sender.clone();
        media.connect_error_notify(move |stream| {
            if let Some(err) = stream.error() {
                error_sender.input(AppMsg::Review(ReviewMsg::PreviewPlaybackError {
                    request_id,
                    detail: err.to_string(),
                }));
            }
        });
        media.play();
        let returned = media.clone();
        self.active = Some(ActivePlayback { media, _clip: clip });
        returned
    }

    /// Stoppt die aktuelle Wiedergabe, gibt das Handle frei und entfernt die Temp-Datei.
    pub fn stop(&mut self) {
        if let Some(prev) = self.active.take() {
            prev.media.pause();
            prev.media.clear();
        }
    }
}

impl Drop for AudioPreviewPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

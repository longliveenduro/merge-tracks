//! Interaktiver Review- und Editier-Bildschirm für `merge-tracks` (Issue #14).
//!
//! Ermöglicht das Prüfen, Vorhören (`±3 s`) und Bearbeiten aller Tracks,
//! externer Pausen, interner Schnittpunkte, ID3v2.3-Metadaten, des
//! Zieldateinamens sowie des eingebetteten Covers. Strukturelle Listen und
//! Cover-Vorschau werden nur bei tatsächlicher Änderung neu aufgebaut, damit
//! Eingabefokus und Slider-Bedienung erhalten bleiben.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use merge_tracks_core::{Confidence, TrackInfo};
use relm4::ComponentSender;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;

use crate::app::{ActionMsg, App, AppMsg, DialogMsg, JobAction, ReviewMsg};
use crate::review_state::{
    BetweenPauseRowView, InternalSplitRowView, MetadataField, NewSplitDraft, PreviewKey,
    PreviewUiState, ReviewState,
};
use crate::ui_sections::{escape_markup_text, read_buffer_text, with_sync_guard};

/// Bündelt den aktuellen Anzeigestatus für [`ReviewSectionWidgets::sync`].
#[derive(Debug)]
pub struct ReviewViewContext<'a> {
    /// Aktiver Review-Zustand (`None` zeigt die Leeransicht).
    pub state: Option<&'a ReviewState>,
    /// Status der Audio-Vorschau-Leiste.
    pub preview_ui: &'a PreviewUiState,
    /// Pfad der zuletzt exportierten Ausgabedatei.
    pub last_exported_path: Option<&'a Path>,
    /// `true`, während Analyse oder Export laufen.
    pub busy: bool,
}

/// Alle Widget-Handles des Review-Editor-Tabs.
#[derive(Debug)]
pub struct ReviewSectionWidgets {
    /// Äußeres Container-Widget für den Tab „Review & Export“.
    pub root: gtk::Box,
    empty_state: adw::StatusPage,
    editor_box: gtk::Box,
    header: HeaderWidgets,
    preview_bar: PreviewBarWidgets,
    tracks: TracksWidgets,
    between: BetweenPausesWidgets,
    splits: SplitsWidgets,
    metadata: MetadataWidgets,
    ffmpeg_buffer: gtk::TextBuffer,
    warnings_label: gtk::Label,
}

#[derive(Debug)]
struct HeaderWidgets {
    source_label: gtk::Label,
    headline_label: gtk::Label,
    stats_label: gtk::Label,
    low_conf_label: gtk::Label,
    validation_box: gtk::Box,
    validation_label: gtk::Label,
    overwrite_switch: gtk::Switch,
    export_btn: gtk::Button,
    open_folder_btn: gtk::Button,
}

#[derive(Debug)]
struct PreviewBarWidgets {
    container: gtk::Box,
    label: gtk::Label,
    spinner: gtk::Spinner,
    controls: gtk::MediaControls,
}

#[derive(Debug)]
struct TracksWidgets {
    expander: adw::ExpanderRow,
    rendered_keys: RefCell<Vec<(u32, PathBuf, u64)>>,
    rows: RefCell<Vec<adw::ActionRow>>,
}

#[derive(Debug)]
struct BetweenRowWidgets {
    row: gtk::ListBoxRow,
    switch: gtk::Switch,
    preview_btn: gtk::Button,
    adjustment: gtk::Adjustment,
    pause_label: gtk::Label,
    reason_entry: gtk::Entry,
}

#[derive(Debug)]
struct BetweenPausesWidgets {
    list: gtk::ListBox,
    empty_hint: gtk::Label,
    rendered_ids: RefCell<Vec<u32>>,
    rows: RefCell<HashMap<u32, BetweenRowWidgets>>,
}

#[derive(Debug)]
struct SplitRowWidgets {
    row: gtk::ListBoxRow,
    title_label: gtk::Label,
    badge_label: gtk::Label,
    switch: gtk::Switch,
    preview_btn: gtk::Button,
    ts_spin: gtk::SpinButton,
    ts_adj: gtk::Adjustment,
    pause_adj: gtk::Adjustment,
    pause_label: gtk::Label,
    anchor_label: gtk::Label,
    reason_entry: gtk::Entry,
    warning_label: gtk::Label,
}

#[derive(Debug)]
struct SplitsWidgets {
    list: gtk::ListBox,
    empty_hint: gtk::Label,
    rendered_ids: RefCell<Vec<u64>>,
    rows: RefCell<HashMap<u64, SplitRowWidgets>>,
    add_track_dropdown: gtk::DropDown,
    add_track_indices: Rc<RefCell<Vec<u32>>>,
}

struct AddSplitForm {
    expander: adw::ExpanderRow,
    dropdown: gtk::DropDown,
    track_indices: Rc<RefCell<Vec<u32>>>,
}

#[derive(Debug)]
struct MetadataWidgets {
    cover_picture: gtk::Picture,
    cover_fallback: gtk::Image,
    cover_label: gtk::Label,
    cover_clear_btn: gtk::Button,
    rendered_cover: RefCell<Option<PathBuf>>,
    filename_entry: adw::EntryRow,
    output_path_label: gtk::Label,
    sanitize_label: gtk::Label,
    id3_entries: [adw::EntryRow; 6],
}

impl ReviewSectionWidgets {
    /// Baut die komplette Review-Editor-Oberfläche und verbindet alle Signale mit `sender`.
    pub fn build(sender: &ComponentSender<App>, syncing: &Rc<Cell<bool>>) -> Self {
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(16)
            .build();
        let empty_state = build_empty_state(sender);
        let editor_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .visible(false)
            .build();

        let header = build_header_card(sender, syncing, &editor_box);
        let preview_bar = build_preview_bar(sender, &editor_box);
        let tracks = build_tracks_group(&editor_box);
        let between = build_between_pauses_group(&editor_box);
        let splits = build_splits_group(sender, &editor_box);
        let metadata = build_metadata_group(sender, syncing, &editor_box);
        let (ffmpeg_buffer, warnings_label) = build_ffmpeg_group(&editor_box);

        root.append(&empty_state);
        root.append(&editor_box);

        Self {
            root,
            empty_state,
            editor_box,
            header,
            preview_bar,
            tracks,
            between,
            splits,
            metadata,
            ffmpeg_buffer,
            warnings_label,
        }
    }

    /// Bindet oder löst das aktive [`gtk::MediaFile`] an den `gtk::MediaControls`.
    pub fn attach_media_stream(&self, stream: Option<&gtk::MediaFile>) {
        self.preview_bar.controls.set_media_stream(stream);
    }

    /// Synchronisiert sämtliche Review-Widgets mit dem aktuellen Zustand.
    pub fn sync(
        &self,
        view: &ReviewViewContext<'_>,
        syncing: &Rc<Cell<bool>>,
        sender: &ComponentSender<App>,
    ) {
        let Some(review) = view.state else {
            self.empty_state.set_visible(true);
            self.editor_box.set_visible(false);
            return;
        };
        self.empty_state.set_visible(false);
        self.editor_box.set_visible(true);
        self.editor_box.set_sensitive(!view.busy);

        self.sync_header(review, view.last_exported_path, view.busy, syncing);
        self.sync_preview_bar(view.preview_ui);
        self.sync_tracks(review);
        self.sync_between_pauses(review, view.preview_ui, syncing, sender);
        self.sync_splits(review, view.preview_ui, syncing, sender);
        self.sync_metadata(review, syncing);
        self.sync_ffmpeg(review);
    }

    fn sync_header(
        &self,
        review: &ReviewState,
        last_exported_path: Option<&Path>,
        busy: bool,
        syncing: &Rc<Cell<bool>>,
    ) {
        self.header.source_label.set_label(&review.source_label);
        self.header.headline_label.set_label(&review.headline());
        self.header.stats_label.set_label(&review.stats_line());

        let low_count = review.low_confidence_details.len();
        self.header.low_conf_label.set_visible(low_count > 0);
        if low_count > 0 {
            self.header.low_conf_label.set_label(&format!(
                "Achtung: {low_count} unsichere(r) Schnittpunkt(e) (Confidence::Low) – bitte vor dem Export prüfen oder vorhören."
            ));
        }

        let has_errors = !review.validation_errors.is_empty();
        self.header.validation_box.set_visible(has_errors);
        if has_errors {
            let joined = review
                .validation_errors
                .iter()
                .map(|line| format!("• {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            self.header.validation_label.set_label(&joined);
        }

        with_sync_guard(syncing, || {
            if self.header.overwrite_switch.is_active() != review.overwrite {
                self.header.overwrite_switch.set_active(review.overwrite);
            }
        });
        self.header
            .export_btn
            .set_sensitive(!busy && review.can_export());
        self.header
            .open_folder_btn
            .set_visible(last_exported_path.is_some());
    }

    fn sync_preview_bar(&self, preview_ui: &PreviewUiState) {
        match preview_ui {
            PreviewUiState::Idle => {
                self.preview_bar.container.set_visible(false);
                self.preview_bar.spinner.stop();
                self.preview_bar.spinner.set_visible(false);
                self.preview_bar.controls.set_visible(false);
            }
            PreviewUiState::Rendering { label, .. } => {
                self.preview_bar.container.set_visible(true);
                self.preview_bar
                    .label
                    .set_label(&format!("Rendere Vorschau (±3 s): {label}"));
                self.preview_bar.spinner.set_visible(true);
                self.preview_bar.spinner.start();
                self.preview_bar.controls.set_visible(false);
            }
            PreviewUiState::Playing {
                label,
                duration_sec,
                ..
            } => {
                self.preview_bar.container.set_visible(true);
                self.preview_bar
                    .label
                    .set_label(&format!("Wiedergabe ({duration_sec:.1} s): {label}"));
                self.preview_bar.spinner.stop();
                self.preview_bar.spinner.set_visible(false);
                self.preview_bar.controls.set_visible(true);
            }
            PreviewUiState::Ready {
                label,
                duration_sec,
                ..
            } => {
                self.preview_bar.container.set_visible(true);
                self.preview_bar
                    .label
                    .set_label(&format!("Bereit ({duration_sec:.1} s): {label}"));
                self.preview_bar.spinner.stop();
                self.preview_bar.spinner.set_visible(false);
                self.preview_bar.controls.set_visible(true);
            }
        }
    }

    fn sync_tracks(&self, review: &ReviewState) {
        let next_keys: Vec<(u32, PathBuf, u64)> = review
            .plan
            .tracks
            .iter()
            .map(|t| (t.index, t.path.clone(), (t.duration_sec * 100.0) as u64))
            .collect();
        if *self.tracks.rendered_keys.borrow() == next_keys {
            return;
        }
        for old_row in self.tracks.rows.borrow_mut().drain(..) {
            self.tracks.expander.remove(&old_row);
        }
        let mut new_rows = Vec::with_capacity(review.plan.tracks.len());
        for track in &review.plan.tracks {
            let row = build_track_row(track);
            self.tracks.expander.add_row(&row);
            new_rows.push(row);
        }
        self.tracks
            .expander
            .set_subtitle(&format!("{} Track(s) geladen", review.plan.tracks.len()));
        *self.tracks.rows.borrow_mut() = new_rows;
        *self.tracks.rendered_keys.borrow_mut() = next_keys;
    }

    fn sync_between_pauses(
        &self,
        review: &ReviewState,
        preview_ui: &PreviewUiState,
        syncing: &Rc<Cell<bool>>,
        sender: &ComponentSender<App>,
    ) {
        let items = review.between_pause_rows();
        self.between.empty_hint.set_visible(items.is_empty());
        self.between.list.set_visible(!items.is_empty());

        let next_ids: Vec<u32> = items.iter().map(|item| item.after_track_index).collect();
        if *self.between.rendered_ids.borrow() != next_ids {
            rebuild_between_rows(
                &self.between,
                &items,
                review.max_pause_sec(),
                syncing,
                sender,
            );
            *self.between.rendered_ids.borrow_mut() = next_ids;
        }

        let max_pause = review.max_pause_sec();
        let rows = self.between.rows.borrow();
        for item in &items {
            if let Some(widgets) = rows.get(&item.after_track_index) {
                sync_single_between_row(widgets, item, max_pause, preview_ui, syncing);
            }
        }
    }

    fn sync_splits(
        &self,
        review: &ReviewState,
        preview_ui: &PreviewUiState,
        syncing: &Rc<Cell<bool>>,
        sender: &ComponentSender<App>,
    ) {
        let items = review.internal_split_rows();
        self.splits.empty_hint.set_visible(items.is_empty());
        self.splits.list.set_visible(!items.is_empty());

        let next_ids: Vec<u64> = items.iter().map(|item| item.id).collect();
        if *self.splits.rendered_ids.borrow() != next_ids {
            rebuild_split_rows(
                &self.splits,
                &items,
                review.max_pause_sec(),
                syncing,
                sender,
            );
            *self.splits.rendered_ids.borrow_mut() = next_ids;
        }

        let max_pause = review.max_pause_sec();
        let rows = self.splits.rows.borrow();
        for item in &items {
            if let Some(widgets) = rows.get(&item.id) {
                sync_single_split_row(widgets, item, max_pause, preview_ui, syncing);
            }
        }
        sync_add_split_tracks(&self.splits, &review.track_indices());
    }

    fn sync_metadata(&self, review: &ReviewState, syncing: &Rc<Cell<bool>>) {
        self.sync_cover(review.plan.encoding.cover_path.as_deref());
        with_sync_guard(syncing, || {
            set_entry_text_if_changed(&self.metadata.filename_entry, &review.output_filename_input);
            let values = [
                review.plan.metadata.title.as_str(),
                review.plan.metadata.album.as_str(),
                review.plan.metadata.artist.as_str(),
                review.plan.metadata.album_artist.as_str(),
                review.plan.metadata.description.as_str(),
                review.track_number_input.as_str(),
            ];
            for (entry, val) in self.metadata.id3_entries.iter().zip(values) {
                set_entry_text_if_changed(entry, val);
            }
        });
        let path_text = review.resolved_output_path.as_deref().map_or_else(
            || "Zielpfad: ungültig".to_owned(),
            |p| format!("Zielpfad: {}", p.display()),
        );
        self.metadata.output_path_label.set_label(&path_text);
        match &review.sanitized_filename_notice {
            Some(notice) => {
                self.metadata.sanitize_label.set_visible(true);
                self.metadata.sanitize_label.set_label(notice);
            }
            None => self.metadata.sanitize_label.set_visible(false),
        }
    }

    fn sync_cover(&self, cover_path: Option<&Path>) {
        let next = cover_path.map(Path::to_path_buf);
        if *self.metadata.rendered_cover.borrow() == next {
            return;
        }
        match cover_path.filter(|path| path.is_file()) {
            Some(path) => {
                self.metadata.cover_picture.set_filename(Some(path));
                self.metadata.cover_picture.set_visible(true);
                self.metadata.cover_fallback.set_visible(false);
                self.metadata
                    .cover_label
                    .set_label(&path.display().to_string());
                self.metadata.cover_clear_btn.set_visible(true);
            }
            None => {
                self.metadata.cover_picture.set_filename(None::<&Path>);
                self.metadata.cover_picture.set_visible(false);
                self.metadata.cover_fallback.set_visible(true);
                let label = cover_path.map_or_else(
                    || "Kein Cover eingebettet".to_owned(),
                    |p| format!("Cover nicht gefunden: {}", p.display()),
                );
                self.metadata.cover_label.set_label(&label);
                self.metadata
                    .cover_clear_btn
                    .set_visible(cover_path.is_some());
            }
        }
        *self.metadata.rendered_cover.borrow_mut() = next;
    }

    fn sync_ffmpeg(&self, review: &ReviewState) {
        let text = review.format_ffmpeg_preview();
        if read_buffer_text(&self.ffmpeg_buffer) != text {
            self.ffmpeg_buffer.set_text(&text);
        }
        if review.analysis_warnings.is_empty() && review.llm_notes.is_empty() {
            self.warnings_label.set_visible(false);
            return;
        }
        let mut lines = Vec::new();
        for note in &review.llm_notes {
            lines.push(format!("Hinweis: {note}"));
        }
        for warn in &review.analysis_warnings {
            lines.push(format!("Warnung: {warn}"));
        }
        self.warnings_label.set_visible(true);
        self.warnings_label.set_label(&lines.join("\n"));
    }
}

fn build_empty_state(sender: &ComponentSender<App>) -> adw::StatusPage {
    let page = adw::StatusPage::builder()
        .icon_name("audio-x-generic-symbolic")
        .title("Noch kein MergePlan geladen")
        .description("Starte eine Analyse im Tab „Vorbereitung“ oder lade eine gespeicherte MergePlan-Datei (JSON/TOML).")
        .build();
    let actions = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .halign(gtk::Align::Center)
        .spacing(12)
        .build();
    let to_setup = action_button("Zur Vorbereitung", sender.clone(), || {
        AppMsg::Action(ActionMsg::Job(JobAction::OpenSetupTab))
    });
    let load_btn = action_button("Plan laden…", sender.clone(), || {
        AppMsg::Dialog(DialogMsg::LoadPlan)
    });
    load_btn.add_css_class("suggested-action");
    actions.append(&to_setup);
    actions.append(&load_btn);
    page.set_child(Some(&actions));
    page
}

fn build_header_card(
    sender: &ComponentSender<App>,
    syncing: &Rc<Cell<bool>>,
    parent: &gtk::Box,
) -> HeaderWidgets {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .css_classes(["result-card"])
        .build();
    let source_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .css_classes(["dim-label", "caption"])
        .build();
    let headline_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .css_classes(["title-3"])
        .build();
    let stats_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .css_classes(["dim-label"])
        .build();
    let low_conf_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .visible(false)
        .css_classes(["warning-badge"])
        .build();
    let (validation_box, validation_label) = build_validation_box();
    let (btn_row, overwrite_switch, export_btn, open_folder_btn) =
        build_header_buttons(sender, syncing);

    card.append(&source_label);
    card.append(&headline_label);
    card.append(&stats_label);
    card.append(&low_conf_label);
    card.append(&validation_box);
    card.append(&btn_row);
    parent.append(&card);

    HeaderWidgets {
        source_label,
        headline_label,
        stats_label,
        low_conf_label,
        validation_box,
        validation_label,
        overwrite_switch,
        export_btn,
        open_folder_btn,
    }
}

fn build_validation_box() -> (gtk::Box, gtk::Label) {
    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .visible(false)
        .css_classes(["validation-card"])
        .build();
    let title = gtk::Label::builder()
        .label("Validierungsfehler – Export derzeit blockiert:")
        .halign(gtk::Align::Start)
        .css_classes(["heading", "error"])
        .build();
    let label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .selectable(true)
        .build();
    container.append(&title);
    container.append(&label);
    (container, label)
}

fn build_header_buttons(
    sender: &ComponentSender<App>,
    syncing: &Rc<Cell<bool>>,
) -> (gtk::Box, gtk::Switch, gtk::Button, gtk::Button) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_top(4)
        .build();
    let load_btn = action_button("Plan laden…", sender.clone(), || {
        AppMsg::Dialog(DialogMsg::LoadPlan)
    });
    let save_btn = action_button("Plan speichern…", sender.clone(), || {
        AppMsg::Dialog(DialogMsg::SavePlan)
    });
    let target_btn = action_button("Ziel ändern…", sender.clone(), || {
        AppMsg::Dialog(DialogMsg::Output)
    });
    let open_folder_btn = action_button("Zielordner öffnen", sender.clone(), || {
        AppMsg::Action(ActionMsg::Job(JobAction::OpenLastOutputFolder))
    });
    open_folder_btn.set_visible(false);

    let overwrite_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .halign(gtk::Align::End)
        .build();
    let overwrite_lbl = gtk::Label::builder().label("Überschreiben").build();
    let overwrite_switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
    let sw_tx = sender.clone();
    let sw_guard = Rc::clone(syncing);
    overwrite_switch.connect_state_set(move |_, active| {
        if !sw_guard.get() {
            sw_tx.input(AppMsg::Review(ReviewMsg::SetOverwrite(active)));
        }
        gtk::glib::Propagation::Proceed
    });
    overwrite_box.append(&overwrite_lbl);
    overwrite_box.append(&overwrite_switch);

    let export_btn = action_button("Exportieren", sender.clone(), || {
        AppMsg::Action(ActionMsg::Job(JobAction::RequestExport))
    });
    export_btn.add_css_class("suggested-action");

    row.append(&load_btn);
    row.append(&save_btn);
    row.append(&target_btn);
    row.append(&open_folder_btn);
    row.append(&overwrite_box);
    row.append(&export_btn);
    (row, overwrite_switch, export_btn, open_folder_btn)
}

fn build_preview_bar(sender: &ComponentSender<App>, parent: &gtk::Box) -> PreviewBarWidgets {
    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .visible(false)
        .css_classes(["preview-bar"])
        .build();
    let top = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let spinner = gtk::Spinner::builder().visible(false).build();
    let label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .hexpand(true)
        .wrap(true)
        .css_classes(["heading"])
        .build();
    let stop_btn = action_button("Stopp / Schließen", sender.clone(), || {
        AppMsg::Review(ReviewMsg::StopPreview)
    });
    top.append(&spinner);
    top.append(&label);
    top.append(&stop_btn);
    let controls = gtk::MediaControls::new(None::<&gtk::MediaFile>);
    controls.set_visible(false);
    container.append(&top);
    container.append(&controls);
    parent.append(&container);
    PreviewBarWidgets {
        container,
        label,
        spinner,
        controls,
    }
}

fn build_tracks_group(parent: &gtk::Box) -> TracksWidgets {
    let group = build_group("Tracks");
    let expander = adw::ExpanderRow::builder()
        .title("Eingabe-Tracks")
        .use_markup(false)
        .build();
    group.add(&expander);
    parent.append(&group);
    TracksWidgets {
        expander,
        rendered_keys: RefCell::new(Vec::new()),
        rows: RefCell::new(Vec::new()),
    }
}

fn build_track_row(track: &TrackInfo) -> adw::ActionRow {
    let name = track
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("?");
    let title = format!("Track {}: {name}", track.index);
    let subtitle = format!(
        "{:.2} s • {} Hz • {} • {} Stille-Kandidat(en)",
        track.duration_sec,
        track.sample_rate,
        track.channel_layout,
        track.silence_intervals.len()
    );
    adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .use_markup(false)
        .build()
}

fn build_between_pauses_group(parent: &gtk::Box) -> BetweenPausesWidgets {
    let group = build_group("Externe Pausen zwischen Tracks");
    let empty_hint = gtk::Label::builder()
        .label("Nur ein Track vorhanden – keine externen Pausen.")
        .halign(gtk::Align::Start)
        .css_classes(["dim-label"])
        .build();
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .visible(false)
        .build();
    group.add(&empty_hint);
    group.add(&list);
    parent.append(&group);
    BetweenPausesWidgets {
        list,
        empty_hint,
        rendered_ids: RefCell::new(Vec::new()),
        rows: RefCell::new(HashMap::new()),
    }
}

fn rebuild_between_rows(
    container: &BetweenPausesWidgets,
    items: &[BetweenPauseRowView],
    max_pause_sec: f64,
    syncing: &Rc<Cell<bool>>,
    sender: &ComponentSender<App>,
) {
    for old in container.rows.borrow_mut().drain() {
        container.list.remove(&old.1.row);
    }
    for item in items {
        let widgets = build_between_row(item, max_pause_sec, syncing, sender);
        container.list.append(&widgets.row);
        container
            .rows
            .borrow_mut()
            .insert(item.after_track_index, widgets);
    }
}

fn build_between_row(
    item: &BetweenPauseRowView,
    max_pause_sec: f64,
    syncing: &Rc<Cell<bool>>,
    sender: &ComponentSender<App>,
) -> BetweenRowWidgets {
    let after_idx = item.after_track_index;
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(10)
        .margin_bottom(10)
        .margin_start(12)
        .margin_end(12)
        .build();
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let title = gtk::Label::builder()
        .label(format!(
            "Nach Track {after_idx} → Track {}",
            item.next_track_index
        ))
        .halign(gtk::Align::Start)
        .hexpand(true)
        .css_classes(["heading"])
        .build();
    let switch = gtk::Switch::builder()
        .valign(gtk::Align::Center)
        .tooltip_text("Zusätzliche Pause ein-/ausschalten")
        .build();
    let sw_tx = sender.clone();
    let sw_guard = Rc::clone(syncing);
    switch.connect_state_set(move |_, active| {
        if !sw_guard.get() {
            sw_tx.input(AppMsg::Review(ReviewMsg::ToggleBetweenPause(
                after_idx, active,
            )));
        }
        gtk::glib::Propagation::Proceed
    });
    let preview_btn = action_button("▶ Vorschau (±3 s)", sender.clone(), move || {
        AppMsg::Review(ReviewMsg::TogglePreview(PreviewKey::BetweenTrack(
            after_idx,
        )))
    });
    header.append(&title);
    header.append(&switch);
    header.append(&preview_btn);

    let (pause_row, adjustment, pause_label) = build_pause_slider_row(max_pause_sec, syncing, {
        let tx = sender.clone();
        move |val| {
            tx.input(AppMsg::Review(ReviewMsg::SetBetweenPauseDuration(
                after_idx, val,
            )))
        }
    });
    let reason_entry = build_reason_entry("Begründung (optional)", syncing, {
        let tx = sender.clone();
        move |text| {
            tx.input(AppMsg::Review(ReviewMsg::SetBetweenPauseReason(
                after_idx, text,
            )))
        }
    });

    content.append(&header);
    content.append(&pause_row);
    content.append(&reason_entry);
    let row = gtk::ListBoxRow::builder()
        .activatable(false)
        .child(&content)
        .build();
    BetweenRowWidgets {
        row,
        switch,
        preview_btn,
        adjustment,
        pause_label,
        reason_entry,
    }
}

fn sync_single_between_row(
    widgets: &BetweenRowWidgets,
    item: &BetweenPauseRowView,
    max_pause_sec: f64,
    preview_ui: &PreviewUiState,
    syncing: &Rc<Cell<bool>>,
) {
    with_sync_guard(syncing, || {
        if widgets.switch.is_active() != item.enabled {
            widgets.switch.set_active(item.enabled);
        }
        widgets
            .adjustment
            .set_upper(max_pause_sec.max(item.added_sec));
        if (widgets.adjustment.value() - item.added_sec).abs() > 1e-4 {
            widgets.adjustment.set_value(item.added_sec);
        }
        if widgets.reason_entry.text().as_str() != item.reason {
            widgets.reason_entry.set_text(&item.reason);
        }
    });
    widgets.pause_label.set_label(&format_pause_summary(
        item.added_sec,
        item.original_silence_sec,
        item.total_pause_sec,
    ));
    let active = preview_ui.is_active_for(PreviewKey::BetweenTrack(item.after_track_index));
    widgets.preview_btn.set_label(if active {
        "■ Stopp"
    } else {
        "▶ Vorschau (±3 s)"
    });
}

fn build_splits_group(sender: &ComponentSender<App>, parent: &gtk::Box) -> SplitsWidgets {
    let group = build_group("Interne Schnitt- & Pausenpunkte");
    let empty_hint = gtk::Label::builder()
        .label("Keine internen Schnittpunkte vorhanden.")
        .halign(gtk::Align::Start)
        .css_classes(["dim-label"])
        .build();
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .visible(false)
        .build();
    let add_form = build_add_split_expander(sender);

    group.add(&empty_hint);
    group.add(&list);
    group.add(&add_form.expander);
    parent.append(&group);
    SplitsWidgets {
        list,
        empty_hint,
        rendered_ids: RefCell::new(Vec::new()),
        rows: RefCell::new(HashMap::new()),
        add_track_dropdown: add_form.dropdown,
        add_track_indices: add_form.track_indices,
    }
}

fn build_add_split_expander(sender: &ComponentSender<App>) -> AddSplitForm {
    let expander = adw::ExpanderRow::builder()
        .title("Neuen internen Schnittpunkt hinzufügen")
        .subtitle("Beliebigen Zeitpunkt ergänzen und optional auf ein Stille-Tal einrasten")
        .use_markup(false)
        .build();
    let track_indices = Rc::new(RefCell::new(Vec::new()));
    let dropdown = gtk::DropDown::from_strings(&[]);
    let ts_spin = gtk::SpinButton::with_range(0.05, 36000.0, 0.1);
    ts_spin.set_digits(2);
    ts_spin.set_value(1.0);
    let pause_spin = gtk::SpinButton::with_range(0.0, 30.0, 0.1);
    pause_spin.set_digits(2);
    pause_spin.set_value(1.0);
    let reason_entry = gtk::Entry::builder()
        .placeholder_text("Begründung (z. B. Absatzwechsel)")
        .hexpand(true)
        .build();
    let snap_switch = gtk::Switch::builder()
        .active(true)
        .valign(gtk::Align::Center)
        .build();

    let add_btn = gtk::Button::builder()
        .label("Hinzufügen")
        .css_classes(["suggested-action"])
        .halign(gtk::Align::End)
        .build();
    connect_add_split_button(
        &add_btn,
        sender,
        AddSplitInputs {
            dropdown: &dropdown,
            track_indices: &track_indices,
            ts_spin: &ts_spin,
            pause_spin: &pause_spin,
            reason_entry: &reason_entry,
            snap_switch: &snap_switch,
        },
    );

    let box_row = build_add_split_layout(
        &dropdown,
        &ts_spin,
        &pause_spin,
        &reason_entry,
        &snap_switch,
        &add_btn,
    );
    expander.add_row(&box_row);
    AddSplitForm {
        expander,
        dropdown,
        track_indices,
    }
}

struct AddSplitInputs<'a> {
    dropdown: &'a gtk::DropDown,
    track_indices: &'a Rc<RefCell<Vec<u32>>>,
    ts_spin: &'a gtk::SpinButton,
    pause_spin: &'a gtk::SpinButton,
    reason_entry: &'a gtk::Entry,
    snap_switch: &'a gtk::Switch,
}

fn connect_add_split_button(
    btn: &gtk::Button,
    sender: &ComponentSender<App>,
    inputs: AddSplitInputs<'_>,
) {
    let tx = sender.clone();
    let dd = inputs.dropdown.clone();
    let ids = Rc::clone(inputs.track_indices);
    let ts = inputs.ts_spin.clone();
    let pause = inputs.pause_spin.clone();
    let reason = inputs.reason_entry.clone();
    let snap = inputs.snap_switch.clone();
    btn.connect_clicked(move |_| {
        let selected = dd.selected() as usize;
        let Some(&track_index) = ids.borrow().get(selected) else {
            return;
        };
        let draft = NewSplitDraft {
            track_index,
            timestamp_sec: ts.value(),
            pause_duration_sec: pause.value(),
            reason: reason.text().to_string(),
            snap_to_silence: snap.is_active(),
        };
        tx.input(AppMsg::Review(ReviewMsg::AddSplit(draft)));
        reason.set_text("");
    });
}

fn build_add_split_layout(
    dropdown: &gtk::DropDown,
    ts_spin: &gtk::SpinButton,
    pause_spin: &gtk::SpinButton,
    reason_entry: &gtk::Entry,
    snap_switch: &gtk::Switch,
    add_btn: &gtk::Button,
) -> gtk::Box {
    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(10)
        .margin_bottom(10)
        .margin_start(12)
        .margin_end(12)
        .build();
    let top = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .build();
    top.append(&labeled_inline("Track:", dropdown));
    top.append(&labeled_inline("Zeit (s):", ts_spin));
    top.append(&labeled_inline("Zusätzl. Pause (s):", pause_spin));

    let bottom = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .build();
    bottom.append(reason_entry);
    bottom.append(&labeled_inline("Einrasten:", snap_switch));
    bottom.append(add_btn);

    container.append(&top);
    container.append(&bottom);
    container
}

fn sync_add_split_tracks(widgets: &SplitsWidgets, track_indices: &[u32]) {
    if *widgets.add_track_indices.borrow() == track_indices {
        return;
    }
    let labels: Vec<String> = track_indices
        .iter()
        .map(|idx| format!("Track {idx}"))
        .collect();
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let model = gtk::StringList::new(&refs);
    widgets.add_track_dropdown.set_model(Some(&model));
    if !track_indices.is_empty() {
        widgets.add_track_dropdown.set_selected(0);
    }
    *widgets.add_track_indices.borrow_mut() = track_indices.to_vec();
}

fn rebuild_split_rows(
    container: &SplitsWidgets,
    items: &[InternalSplitRowView],
    max_pause_sec: f64,
    syncing: &Rc<Cell<bool>>,
    sender: &ComponentSender<App>,
) {
    for old in container.rows.borrow_mut().drain() {
        container.list.remove(&old.1.row);
    }
    for item in items {
        let widgets = build_split_row(item, max_pause_sec, syncing, sender);
        container.list.append(&widgets.row);
        container.rows.borrow_mut().insert(item.id, widgets);
    }
}

fn build_split_row(
    item: &InternalSplitRowView,
    max_pause_sec: f64,
    syncing: &Rc<Cell<bool>>,
    sender: &ComponentSender<App>,
) -> SplitRowWidgets {
    let split_id = item.id;
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(10)
        .margin_bottom(10)
        .margin_start(12)
        .margin_end(12)
        .build();
    let (header, title_label, badge_label, switch, preview_btn) =
        build_split_header(split_id, syncing, sender);
    let (ts_row, ts_spin, ts_adj) =
        build_split_timestamp_row(split_id, item.track_duration_sec, syncing, sender);
    let (pause_row, pause_adj, pause_label) = build_pause_slider_row(max_pause_sec, syncing, {
        let tx = sender.clone();
        move |val| {
            tx.input(AppMsg::Review(ReviewMsg::SetSplitPauseDuration(
                split_id, val,
            )))
        }
    });
    let anchor_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .css_classes(["dim-label", "caption"])
        .build();
    let reason_entry = build_reason_entry("Begründung (optional)", syncing, {
        let tx = sender.clone();
        move |text| tx.input(AppMsg::Review(ReviewMsg::SetSplitReason(split_id, text)))
    });
    let warning_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .visible(false)
        .css_classes(["error", "caption"])
        .build();

    content.append(&header);
    content.append(&ts_row);
    content.append(&pause_row);
    content.append(&anchor_label);
    content.append(&reason_entry);
    content.append(&warning_label);

    let row = gtk::ListBoxRow::builder()
        .activatable(false)
        .child(&content)
        .build();
    SplitRowWidgets {
        row,
        title_label,
        badge_label,
        switch,
        preview_btn,
        ts_spin,
        ts_adj,
        pause_adj,
        pause_label,
        anchor_label,
        reason_entry,
        warning_label,
    }
}

fn build_split_header(
    split_id: u64,
    syncing: &Rc<Cell<bool>>,
    sender: &ComponentSender<App>,
) -> (gtk::Box, gtk::Label, gtk::Label, gtk::Switch, gtk::Button) {
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let title_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .hexpand(true)
        .css_classes(["heading"])
        .build();
    let badge_label = gtk::Label::builder()
        .valign(gtk::Align::Center)
        .css_classes(["confidence-badge"])
        .build();
    let switch = gtk::Switch::builder()
        .valign(gtk::Align::Center)
        .tooltip_text("Split-Pause ein-/ausschalten")
        .build();
    let sw_tx = sender.clone();
    let sw_guard = Rc::clone(syncing);
    switch.connect_state_set(move |_, active| {
        if !sw_guard.get() {
            sw_tx.input(AppMsg::Review(ReviewMsg::ToggleSplit(split_id, active)));
        }
        gtk::glib::Propagation::Proceed
    });
    let preview_btn = action_button("▶ Vorschau (±3 s)", sender.clone(), move || {
        AppMsg::Review(ReviewMsg::TogglePreview(PreviewKey::InternalSplit(
            split_id,
        )))
    });
    let delete_btn = gtk::Button::builder()
        .icon_name("user-trash-symbolic")
        .tooltip_text("Schnittpunkt löschen")
        .css_classes(["flat"])
        .valign(gtk::Align::Center)
        .build();
    let del_tx = sender.clone();
    delete_btn.connect_clicked(move |_| {
        del_tx.input(AppMsg::Review(ReviewMsg::DeleteSplit(split_id)));
    });
    header.append(&title_label);
    header.append(&badge_label);
    header.append(&switch);
    header.append(&preview_btn);
    header.append(&delete_btn);
    (header, title_label, badge_label, switch, preview_btn)
}

fn build_split_timestamp_row(
    split_id: u64,
    track_duration_sec: f64,
    syncing: &Rc<Cell<bool>>,
    sender: &ComponentSender<App>,
) -> (gtk::Box, gtk::SpinButton, gtk::Adjustment) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();
    let adj = gtk::Adjustment::new(0.5, 0.01, track_duration_sec.max(1.0), 0.1, 0.5, 0.0);
    let spin = gtk::SpinButton::builder()
        .adjustment(&adj)
        .digits(2)
        .width_chars(7)
        .build();
    let tx = sender.clone();
    let guard = Rc::clone(syncing);
    adj.connect_value_changed(move |a| {
        if !guard.get() {
            tx.input(AppMsg::Review(ReviewMsg::SetSplitTimestamp(
                split_id,
                a.value(),
            )));
        }
    });
    row.append(&labeled_inline("Zeitpunkt (s):", &spin));
    for (label, delta) in [("−0,5", -0.5), ("−0,1", -0.1), ("+0,1", 0.1), ("+0,5", 0.5)] {
        let btn = action_button(label, sender.clone(), move || {
            AppMsg::Review(ReviewMsg::NudgeSplitTimestamp(split_id, delta))
        });
        row.append(&btn);
    }
    let snap_btn = action_button("Einrasten", sender.clone(), move || {
        AppMsg::Review(ReviewMsg::SnapSplitToSilence(split_id))
    });
    snap_btn.set_tooltip_text(Some("Auf das nächste Stille-Tal im Snap-Fenster einrasten"));
    row.append(&snap_btn);
    (row, spin, adj)
}

fn sync_single_split_row(
    widgets: &SplitRowWidgets,
    item: &InternalSplitRowView,
    max_pause_sec: f64,
    preview_ui: &PreviewUiState,
    syncing: &Rc<Cell<bool>>,
) {
    let title = format!(
        "Track {} @ {:.2} s (LLM {:.2} s)",
        item.track_index, item.snapped_timestamp_sec, item.llm_timestamp_sec
    );
    widgets.title_label.set_label(&title);
    apply_confidence_badge(&widgets.badge_label, &widgets.row, item.confidence);

    with_sync_guard(syncing, || {
        if widgets.switch.is_active() != item.enabled {
            widgets.switch.set_active(item.enabled);
        }
        let max_ts = (item.track_duration_sec - 0.01).max(0.1);
        widgets.ts_adj.set_upper(max_ts);
        if (widgets.ts_adj.value() - item.snapped_timestamp_sec).abs() > 1e-4 {
            widgets.ts_adj.set_value(item.snapped_timestamp_sec);
        }
        widgets
            .pause_adj
            .set_upper(max_pause_sec.max(item.added_sec));
        if (widgets.pause_adj.value() - item.added_sec).abs() > 1e-4 {
            widgets.pause_adj.set_value(item.added_sec);
        }
        if widgets.reason_entry.text().as_str() != item.reason {
            widgets.reason_entry.set_text(&item.reason);
        }
    });
    widgets.ts_spin.set_sensitive(true);
    widgets.pause_label.set_label(&format_pause_summary(
        item.added_sec,
        item.original_silence_sec,
        item.total_pause_sec,
    ));
    sync_anchor_and_warning(widgets, item);

    let active = preview_ui.is_active_for(PreviewKey::InternalSplit(item.id));
    widgets.preview_btn.set_label(if active {
        "■ Stopp"
    } else {
        "▶ Vorschau (±3 s)"
    });
}

fn sync_anchor_and_warning(widgets: &SplitRowWidgets, item: &InternalSplitRowView) {
    let has_anchor = !item.anchor_before.is_empty() || !item.anchor_after.is_empty();
    widgets.anchor_label.set_visible(has_anchor);
    if has_anchor {
        widgets.anchor_label.set_label(&format!(
            "Anker: „{}“ | „{}“",
            item.anchor_before, item.anchor_after
        ));
    }
    match &item.warning {
        Some(warn) => {
            widgets.warning_label.set_visible(true);
            widgets.warning_label.set_label(&format!("Warnung: {warn}"));
        }
        None => widgets.warning_label.set_visible(false),
    }
}

fn apply_confidence_badge(badge: &gtk::Label, row: &gtk::ListBoxRow, confidence: Confidence) {
    for cls in ["confidence-high", "confidence-medium", "confidence-low"] {
        badge.remove_css_class(cls);
    }
    row.remove_css_class("split-row-low");
    let (label, css_class) = match confidence {
        Confidence::High => ("Hoch", "confidence-high"),
        Confidence::Medium => ("Mittel", "confidence-medium"),
        Confidence::Low => {
            row.add_css_class("split-row-low");
            ("Niedrig", "confidence-low")
        }
    };
    badge.set_label(label);
    badge.add_css_class(css_class);
}

fn build_metadata_group(
    sender: &ComponentSender<App>,
    syncing: &Rc<Cell<bool>>,
    parent: &gtk::Box,
) -> MetadataWidgets {
    let group = build_group("ID3v2.3-Metadaten, Zieldateiname & Cover");
    let (cover_row, cover_picture, cover_fallback, cover_label, cover_clear_btn) =
        build_cover_row(sender);
    let filename_entry = build_entry_row("Zieldateiname (.mp3)", syncing, {
        let tx = sender.clone();
        move |text| tx.input(AppMsg::Review(ReviewMsg::SetOutputFilename(text)))
    });
    let output_path_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .selectable(true)
        .css_classes(["dim-label", "caption"])
        .build();
    let sanitize_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .visible(false)
        .css_classes(["warning-badge", "caption"])
        .build();

    let id3_entries = [
        build_metadata_entry("Titel (title)", MetadataField::Title, sender, syncing),
        build_metadata_entry("Album (album)", MetadataField::Album, sender, syncing),
        build_metadata_entry(
            "Künstler / Autor (artist)",
            MetadataField::Artist,
            sender,
            syncing,
        ),
        build_metadata_entry(
            "Album-Künstler (album_artist)",
            MetadataField::AlbumArtist,
            sender,
            syncing,
        ),
        build_metadata_entry(
            "Beschreibung (description)",
            MetadataField::Description,
            sender,
            syncing,
        ),
        build_metadata_entry(
            "Tracknummer (track, >= 1)",
            MetadataField::TrackNumber,
            sender,
            syncing,
        ),
    ];

    group.add(&cover_row);
    group.add(&filename_entry);
    group.add(&output_path_label);
    group.add(&sanitize_label);
    for entry in &id3_entries {
        group.add(entry);
    }
    parent.append(&group);
    MetadataWidgets {
        cover_picture,
        cover_fallback,
        cover_label,
        cover_clear_btn,
        rendered_cover: RefCell::new(None),
        filename_entry,
        output_path_label,
        sanitize_label,
        id3_entries,
    }
}

fn build_cover_row(
    sender: &ComponentSender<App>,
) -> (gtk::Box, gtk::Picture, gtk::Image, gtk::Label, gtk::Button) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .margin_bottom(6)
        .build();
    let picture = gtk::Picture::builder()
        .width_request(96)
        .height_request(96)
        .content_fit(gtk::ContentFit::Contain)
        .can_shrink(true)
        .visible(false)
        .css_classes(["cover-frame"])
        .build();
    let fallback = gtk::Image::builder()
        .icon_name("image-x-generic-symbolic")
        .pixel_size(48)
        .width_request(96)
        .height_request(96)
        .css_classes(["cover-frame", "dim-label"])
        .build();

    let meta_col = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();
    let title = gtk::Label::builder()
        .label("Cover-Bild (attached_pic)")
        .halign(gtk::Align::Start)
        .css_classes(["heading"])
        .build();
    let cover_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .css_classes(["dim-label", "caption"])
        .build();
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let change_btn = action_button("Cover ändern…", sender.clone(), || {
        AppMsg::Dialog(DialogMsg::ReviewCover)
    });
    let clear_btn = action_button("Entfernen", sender.clone(), || {
        AppMsg::Review(ReviewMsg::ClearCover)
    });
    clear_btn.set_visible(false);
    buttons.append(&change_btn);
    buttons.append(&clear_btn);
    meta_col.append(&title);
    meta_col.append(&cover_label);
    meta_col.append(&buttons);

    row.append(&picture);
    row.append(&fallback);
    row.append(&meta_col);
    (row, picture, fallback, cover_label, clear_btn)
}

fn build_metadata_entry(
    title: &str,
    field: MetadataField,
    sender: &ComponentSender<App>,
    syncing: &Rc<Cell<bool>>,
) -> adw::EntryRow {
    let tx = sender.clone();
    build_entry_row(title, syncing, move |text| {
        tx.input(AppMsg::Review(ReviewMsg::SetMetadata(field, text)));
    })
}

fn build_entry_row(
    title: &str,
    syncing: &Rc<Cell<bool>>,
    on_change: impl Fn(String) + 'static,
) -> adw::EntryRow {
    let entry = adw::EntryRow::builder()
        .title(title)
        .use_markup(false)
        .build();
    let guard = Rc::clone(syncing);
    entry.connect_changed(move |row| {
        if !guard.get() {
            on_change(row.text().to_string());
        }
    });
    entry
}

fn build_ffmpeg_group(parent: &gtk::Box) -> (gtk::TextBuffer, gtk::Label) {
    let group = build_group("FFmpeg-Befehl & Hinweise");
    let warnings_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .selectable(true)
        .visible(false)
        .css_classes(["warning-badge", "caption"])
        .build();
    let buffer = gtk::TextBuffer::new(None);
    let view = gtk::TextView::builder()
        .buffer(&buffer)
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .min_content_height(180)
        .child(&view)
        .build();
    let expander = adw::ExpanderRow::builder()
        .title("Generierter FFmpeg-Befehl (live)")
        .subtitle("Aktualisiert sich bei jeder Änderung automatisch")
        .use_markup(false)
        .build();
    expander.add_row(&scroller);
    group.add(&warnings_label);
    group.add(&expander);
    parent.append(&group);
    (buffer, warnings_label)
}

fn build_pause_slider_row(
    max_pause_sec: f64,
    syncing: &Rc<Cell<bool>>,
    on_change: impl Fn(f64) + 'static,
) -> (gtk::Box, gtk::Adjustment, gtk::Label) {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let adjustment = gtk::Adjustment::new(0.0, 0.0, max_pause_sec.max(0.5), 0.1, 0.5, 0.0);
    let scale = gtk::Scale::builder()
        .orientation(gtk::Orientation::Horizontal)
        .adjustment(&adjustment)
        .hexpand(true)
        .draw_value(false)
        .build();
    let spin = gtk::SpinButton::builder()
        .adjustment(&adjustment)
        .digits(2)
        .width_chars(6)
        .build();
    let label = gtk::Label::builder()
        .halign(gtk::Align::End)
        .css_classes(["dim-label", "caption"])
        .build();
    let guard = Rc::clone(syncing);
    adjustment.connect_value_changed(move |adj| {
        if !guard.get() {
            on_change(adj.value());
        }
    });
    row.append(&gtk::Label::new(Some("Zusätzl. Pause:")));
    row.append(&scale);
    row.append(&spin);
    row.append(&label);
    (row, adjustment, label)
}

fn build_reason_entry(
    placeholder: &str,
    syncing: &Rc<Cell<bool>>,
    on_change: impl Fn(String) + 'static,
) -> gtk::Entry {
    let entry = gtk::Entry::builder()
        .placeholder_text(placeholder)
        .hexpand(true)
        .build();
    let guard = Rc::clone(syncing);
    entry.connect_changed(move |row| {
        if !guard.get() {
            on_change(row.text().to_string());
        }
    });
    entry
}

fn format_pause_summary(added_sec: f64, original_sec: f64, total_sec: f64) -> String {
    format!("+{added_sec:.2} s (Original {original_sec:.2} s → Gesamt {total_sec:.2} s)")
}

fn set_entry_text_if_changed(entry: &adw::EntryRow, value: &str) {
    if entry.text().as_str() != value {
        entry.set_text(value);
    }
}

fn labeled_inline(label: &str, widget: &impl IsA<gtk::Widget>) -> gtk::Box {
    let box_widget = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();
    box_widget.append(&gtk::Label::new(Some(label)));
    box_widget.append(widget);
    box_widget
}

fn action_button(
    label: &str,
    sender: ComponentSender<App>,
    make_msg: impl Fn() -> AppMsg + 'static,
) -> gtk::Button {
    let button = gtk::Button::builder()
        .label(label)
        .valign(gtk::Align::Center)
        .build();
    button.connect_clicked(move |_| {
        sender.input(make_msg());
    });
    button
}

fn build_group(title: &str) -> adw::PreferencesGroup {
    adw::PreferencesGroup::builder()
        .title(escape_markup_text(title))
        .build()
}

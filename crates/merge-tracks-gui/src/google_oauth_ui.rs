//! Modulare Libadwaita-UI-Sektion für die Google-Docs-OAuth2-Verwaltung.
//!
//! Sämtliche Libadwaita-Rows werden über
//! [`crate::ui_sections::build_plain_action_row`] bzw.
//! [`crate::ui_sections::build_plain_combo_row`] mit deaktiviertem
//! Pango-Markup erzeugt, damit Sonderzeichen keine `Gtk-WARNING` auslösen.

use std::cell::Cell;
use std::rc::Rc;

use merge_tracks_core::KeyringAvailability;
use relm4::ComponentSender;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;

use crate::app::{App, AppMsg, DialogMsg, GoogleOAuthMsg};
use crate::google_oauth_state::{GoogleOAuthState, GoogleOAuthViewStatus};
use crate::ui_sections::{
    build_plain_action_row, build_plain_combo_row, build_preferences_group, suffix_button,
};

/// Widget-Handles der Sektion „Google Docs OAuth2“ im Tab „Vorbereitung“.
#[derive(Debug)]
pub struct GoogleOAuthSectionWidgets {
    /// Übergeordnete `PreferencesGroup`.
    pub group: adw::PreferencesGroup,
    status_row: adw::ActionRow,
    status_icon: gtk::Image,
    refresh_btn: gtk::Button,
    unlock_btn: gtk::Button,
    logout_btn: gtk::Button,
    scope_row: adw::ComboRow,
    details_row: adw::ActionRow,
    primary_login_btn: gtk::Button,
    choose_json_btn: gtk::Button,
    login_box: gtk::Box,
    browser_error_label: gtk::Label,
    auth_url_entry: gtk::Entry,
    open_browser_btn: gtk::Button,
    copy_url_btn: gtk::Button,
    cancel_login_btn: gtk::Button,
}

impl GoogleOAuthSectionWidgets {
    /// Erzeugt die komplette Google-Docs-OAuth2-Sektion und verbindet alle Signale.
    pub fn build(sender: &ComponentSender<App>, syncing: &Rc<Cell<bool>>) -> Self {
        let group = build_preferences_group("Google Docs OAuth2");
        group.set_description(Some(
            "Optional für private Google Docs – öffentliche Links und lokale Dateien funktionieren ohne Anmeldung.",
        ));

        let (status_row, status_icon, refresh_btn, unlock_btn, logout_btn) =
            build_status_row(sender);
        let scope_row = build_scope_row(sender, syncing);
        let (details_row, primary_login_btn, choose_json_btn) = build_account_row(sender);
        let login_widgets = build_active_login_box(sender);

        group.add(&status_row);
        group.add(&scope_row);
        group.add(&details_row);
        group.add(&login_widgets.box_widget);

        Self {
            group,
            status_row,
            status_icon,
            refresh_btn,
            unlock_btn,
            logout_btn,
            scope_row,
            details_row,
            primary_login_btn,
            choose_json_btn,
            login_box: login_widgets.box_widget,
            browser_error_label: login_widgets.browser_error_label,
            auth_url_entry: login_widgets.auth_url_entry,
            open_browser_btn: login_widgets.open_browser_btn,
            copy_url_btn: login_widgets.copy_url_btn,
            cancel_login_btn: login_widgets.cancel_login_btn,
        }
    }

    /// Synchronisiert alle Anzeigen und Buttons mit dem aktuellen [`GoogleOAuthState`].
    pub fn sync(&self, state: &GoogleOAuthState, pipeline_busy: bool, syncing: &Rc<Cell<bool>>) {
        self.sync_status_row(state, pipeline_busy);
        self.sync_scope_row(state, pipeline_busy, syncing);
        self.sync_account_row(state, pipeline_busy);
        self.sync_active_login_box(state);
    }

    fn sync_scope_row(
        &self,
        state: &GoogleOAuthState,
        pipeline_busy: bool,
        syncing: &Rc<Cell<bool>>,
    ) {
        self.scope_row.set_subtitle(&state.scope_subtitle());
        self.scope_row
            .set_sensitive(!pipeline_busy && !state.is_busy());
        let target_idx = state.selected_scope_index();
        if self.scope_row.selected() != target_idx {
            let prev = syncing.replace(true);
            self.scope_row.set_selected(target_idx);
            syncing.set(prev);
        }
    }

    fn sync_status_row(&self, state: &GoogleOAuthState, pipeline_busy: bool) {
        let status = state.view_status();
        self.status_row.set_subtitle(&state.status_subtitle());
        self.status_icon
            .set_icon_name(Some(oauth_status_icon(status)));
        self.refresh_btn
            .set_sensitive(!pipeline_busy && !state.is_busy());
        self.unlock_btn.set_visible(state.can_unlock(pipeline_busy));
        self.unlock_btn
            .set_sensitive(state.can_unlock(pipeline_busy));
        let stored = matches!(state.availability, Some(KeyringAvailability::Stored));
        self.logout_btn.set_visible(stored);
        self.logout_btn
            .set_sensitive(state.can_logout(pipeline_busy));
    }

    fn sync_account_row(&self, state: &GoogleOAuthState, pipeline_busy: bool) {
        self.details_row.set_subtitle(&state.details_subtitle());
        let can_login = state.can_start_login(pipeline_busy);
        self.primary_login_btn
            .set_label(state.primary_login_label());
        self.primary_login_btn.set_sensitive(can_login);
        self.primary_login_btn
            .set_tooltip_text(Some(&state.login_tooltip()));
        self.choose_json_btn
            .set_visible(state.can_relogin_without_file());
        self.choose_json_btn.set_sensitive(can_login);
    }

    fn sync_active_login_box(&self, state: &GoogleOAuthState) {
        let logging_in = state.is_logging_in();
        self.login_box.set_visible(logging_in);
        if !logging_in {
            return;
        }
        self.cancel_login_btn.set_sensitive(true);
        self.sync_browser_error(state.browser_launch_error());
        self.sync_auth_url(state.active_auth_url());
    }

    fn sync_browser_error(&self, error: Option<&str>) {
        match error {
            Some(detail) => {
                self.browser_error_label.set_visible(true);
                self.browser_error_label.set_label(&format!(
                    "Browser konnte nicht automatisch geöffnet werden ({detail}). Bitte die URL unten öffnen oder kopieren."
                ));
            }
            None => self.browser_error_label.set_visible(false),
        }
    }

    fn sync_auth_url(&self, auth_url: Option<&str>) {
        let text = auth_url.unwrap_or("");
        if self.auth_url_entry.text().as_str() != text {
            self.auth_url_entry.set_text(text);
        }
        let ready = auth_url.is_some();
        self.open_browser_btn.set_sensitive(ready);
        self.copy_url_btn.set_sensitive(ready);
    }
}

struct ActiveLoginWidgets {
    box_widget: gtk::Box,
    browser_error_label: gtk::Label,
    auth_url_entry: gtk::Entry,
    open_browser_btn: gtk::Button,
    copy_url_btn: gtk::Button,
    cancel_login_btn: gtk::Button,
}

fn build_status_row(
    sender: &ComponentSender<App>,
) -> (
    adw::ActionRow,
    gtk::Image,
    gtk::Button,
    gtk::Button,
    gtk::Button,
) {
    let status_icon = gtk::Image::from_icon_name("dialog-information-symbolic");
    let status_row =
        build_plain_action_row("Anmeldestatus", Some("Prüfe System-Keyring (passiv)…"));
    status_row.add_prefix(&status_icon);

    let refresh_btn = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Status passiv aktualisieren")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let tx = sender.clone();
    refresh_btn.connect_clicked(move |_| {
        tx.input(AppMsg::GoogleOAuth(GoogleOAuthMsg::RefreshStatus));
    });

    let unlock_btn = suffix_button("Entsperren", sender.clone(), || {
        AppMsg::GoogleOAuth(GoogleOAuthMsg::UnlockAndLoadStatus)
    });
    unlock_btn.set_tooltip_text(Some("System-Keyring entsperren und Anmeldestatus prüfen"));
    unlock_btn.set_visible(false);

    let logout_btn = suffix_button("Abmelden", sender.clone(), || {
        AppMsg::GoogleOAuth(GoogleOAuthMsg::RequestLogout)
    });
    logout_btn.add_css_class("destructive-action");
    logout_btn.set_tooltip_text(Some(
        "Token bei Google widerrufen und aus dem System-Keyring entfernen",
    ));
    logout_btn.set_visible(false);

    status_row.add_suffix(&refresh_btn);
    status_row.add_suffix(&unlock_btn);
    status_row.add_suffix(&logout_btn);
    (status_row, status_icon, refresh_btn, unlock_btn, logout_btn)
}

fn build_scope_row(sender: &ComponentSender<App>, syncing: &Rc<Cell<bool>>) -> adw::ComboRow {
    let row = build_plain_combo_row(
        "Zugriffs-Scope",
        Some("Google Drive Export-API (Standard, exakter Klartext-Export bis 10 MB)"),
    );
    let model = gtk::StringList::new(&[
        "drive.readonly (Standard, ≤ 10 MB)",
        "documents.readonly (Docs API, > 10 MB)",
    ]);
    row.set_model(Some(&model));
    let tx = sender.clone();
    let syncing_flag = Rc::clone(syncing);
    row.connect_selected_notify(move |combo| {
        if syncing_flag.get() {
            return;
        }
        let scope = GoogleOAuthState::scope_from_index(combo.selected());
        tx.input(AppMsg::GoogleOAuth(GoogleOAuthMsg::SelectScope(scope)));
    });
    row
}

fn build_account_row(sender: &ComponentSender<App>) -> (adw::ActionRow, gtk::Button, gtk::Button) {
    let details_row = build_plain_action_row(
        "Google-Konto & Scope",
        Some("Optional für private Google Docs"),
    );
    let choose_json_btn = suffix_button("JSON wählen…", sender.clone(), || {
        AppMsg::Dialog(DialogMsg::GoogleOAuthCredentials)
    });
    choose_json_btn.set_tooltip_text(Some("Andere Desktop-App client_secret_*.json auswählen"));
    choose_json_btn.set_visible(false);

    let primary_login_btn = suffix_button("Anmelden…", sender.clone(), || {
        AppMsg::GoogleOAuth(GoogleOAuthMsg::StartPrimaryLogin)
    });
    primary_login_btn.set_sensitive(false);

    details_row.add_suffix(&choose_json_btn);
    details_row.add_suffix(&primary_login_btn);
    (details_row, primary_login_btn, choose_json_btn)
}

fn build_active_login_box(sender: &ComponentSender<App>) -> ActiveLoginWidgets {
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    let heading = gtk::Label::builder()
        .label("Warte auf Google-Anmeldung im Browser…")
        .halign(gtk::Align::Start)
        .hexpand(true)
        .css_classes(["heading"])
        .build();
    let cancel_login_btn = suffix_button("Abbrechen", sender.clone(), || {
        AppMsg::GoogleOAuth(GoogleOAuthMsg::CancelLogin)
    });
    cancel_login_btn.add_css_class("destructive-action");
    header.append(&heading);
    header.append(&cancel_login_btn);

    let browser_error_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .wrap(true)
        .visible(false)
        .css_classes(["warning-badge"])
        .build();
    let hint_label = gtk::Label::builder()
        .label("Falls sich der Browser nicht automatisch öffnet, Login-URL öffnen oder kopieren:")
        .halign(gtk::Align::Start)
        .wrap(true)
        .css_classes(["dim-label", "caption"])
        .build();
    let (url_row, auth_url_entry, open_browser_btn, copy_url_btn) = build_url_row(sender);

    let box_widget = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(10)
        .visible(false)
        .css_classes(["oauth-login-box"])
        .build();
    box_widget.append(&header);
    box_widget.append(&browser_error_label);
    box_widget.append(&hint_label);
    box_widget.append(&url_row);

    ActiveLoginWidgets {
        box_widget,
        browser_error_label,
        auth_url_entry,
        open_browser_btn,
        copy_url_btn,
        cancel_login_btn,
    }
}

fn build_url_row(
    sender: &ComponentSender<App>,
) -> (gtk::Box, gtk::Entry, gtk::Button, gtk::Button) {
    let auth_url_entry = gtk::Entry::builder()
        .editable(false)
        .hexpand(true)
        .placeholder_text("Starte lokalen Loopback-Empfänger…")
        .css_classes(["monospace"])
        .build();
    let open_browser_btn = suffix_button("Im Browser öffnen", sender.clone(), || {
        AppMsg::GoogleOAuth(GoogleOAuthMsg::OpenPendingUrlInBrowser)
    });
    open_browser_btn.set_sensitive(false);
    let copy_url_btn = suffix_button("URL kopieren", sender.clone(), || {
        AppMsg::GoogleOAuth(GoogleOAuthMsg::CopyPendingUrl)
    });
    copy_url_btn.set_sensitive(false);

    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    row.append(&auth_url_entry);
    row.append(&open_browser_btn);
    row.append(&copy_url_btn);
    (row, auth_url_entry, open_browser_btn, copy_url_btn)
}

const fn oauth_status_icon(status: GoogleOAuthViewStatus) -> &'static str {
    match status {
        GoogleOAuthViewStatus::LoggedIn => "emblem-ok-symbolic",
        GoogleOAuthViewStatus::LoggedInNeedsRelogin => "dialog-warning-symbolic",
        GoogleOAuthViewStatus::KeyringLocked => "changes-prevent-symbolic",
        GoogleOAuthViewStatus::KeyringUnavailable => "dialog-error-symbolic",
        GoogleOAuthViewStatus::Checking
        | GoogleOAuthViewStatus::LoggedOut
        | GoogleOAuthViewStatus::LoggingIn
        | GoogleOAuthViewStatus::LoggingOut => "dialog-information-symbolic",
    }
}

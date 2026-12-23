//! Manage preferences, accounts, authentication, identities, folder roles, and sync
//! settings. Validate edits before writing config.toml and preserve existing comments.

mod archive;
mod setup;
pub(super) use setup::install_welcome;
mod google;
pub(crate) mod leave;
mod maildir;
mod registration;
mod rules;
mod sync;
mod storage;

use google::GoogleForm;
use registration::OAuthRegistration;
use crate::{Gui, PRIVACY_URL};
use gtk::prelude::*;
use gtk::{gio, glib};
use thurn_core::accounts::{self, Value};
use thurn_core::config::{Account, Config, Provider};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

const SECRET_HINT: &str = "Save securely on this device";

/// DAV credentials can use a separate keyring entry from the mail account.
fn secret_kind(path: &[&str]) -> &'static str {
    match path.first() { Some(&"dav") => "dav", Some(&"cal") => "cal", _ => "password" }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum AcctType {
    Imap,
    Gmail,
    ICloud,
    Microsoft,
    Jmap,
}

impl AcctType {
    fn of(a: &thurn_core::config::Account) -> Self {
        use thurn_core::config::{Auth, Provider};
        match &a.auth {
            _ if a.jmap.is_some() => AcctType::Jmap,
            Auth::Oauth2 { provider: Provider::Google, .. } => AcctType::Gmail,
            Auth::Password { .. } if a.icloud_server() => AcctType::ICloud,
            Auth::Password { .. } if a.google_server()
                && [&a.cal, &a.dav].iter().all(|d| d.as_ref().is_none_or(|d| d.enabled == Some(false))) => AcctType::Gmail,
            Auth::Oauth2 { provider: Provider::Microsoft, .. } => AcctType::Microsoft,
            _ => AcctType::Imap,
        }
    }

    fn label(self) -> &'static str {
        match self {
            AcctType::Imap => "IMAP",
            AcctType::Gmail => "Google",
            AcctType::ICloud => "iCloud",
            AcctType::Microsoft => "Microsoft 365",
            AcctType::Jmap => "JMAP",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum SetupType {
    Choose,
    Storage,
    Local,
    Imap,
    Jmap,
    Dav(thurn_net::dav::Kind),
    MailPreset(accounts::Preset),
}

const ACCOUNT_TYPES: [(&str, SetupType); 11] = [
    ("Choose an account", SetupType::Choose),
    ("Google", SetupType::MailPreset(accounts::Preset::Google)),
    ("Microsoft 365", SetupType::MailPreset(accounts::Preset::Microsoft)),
    ("Fastmail", SetupType::MailPreset(accounts::Preset::Fastmail)),
    ("iCloud", SetupType::MailPreset(accounts::Preset::ICloud)),
    ("File Storage", SetupType::Storage),
    ("Local Maildir", SetupType::Local),
    ("IMAP", SetupType::Imap),
    ("JMAP", SetupType::Jmap),
    ("CalDAV", SetupType::Dav(thurn_net::dav::Kind::Calendars)),
    ("CardDAV", SetupType::Dav(thurn_net::dav::Kind::Contacts)),
];

const MICROSOFT_SEND_ROUTES: [&str; 2] = ["Graph", "SMTP"];

fn google_privacy_notice() -> gtk::Label {
    let notice = gtk::Label::builder().xalign(0.0).wrap(true).max_width_chars(60).build();
    notice.set_markup(&format!(
        "Thurn syncs directly with Google. It saves a copy of the mail, calendars, tasks and contacts you choose to sync on this device.\n\
         Thurn follows Google’s <a href=\"https://developers.google.com/terms/api-services-user-data-policy#limited-use\">Limited Use requirements</a>. \
         <a href=\"{PRIVACY_URL}\">Privacy Statement</a>"
    ));
    notice
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Port,
    Secret,
    Check,
    /// An absent setting defaults to checked.
    CheckOn,
    FilterToggle,
    GraphSend(bool),
    Number,
    Int,
    Seconds(u16),
    UndoDelay(u64),
    Notifications(u32),
    List,
    MailAccounts,
    OAuthAccount,
    /// “Detected” delegates folder selection to role discovery.
    Folder,
    /// In automatic mode the preview shows the effective color.
    Color,
    Signature,
    /// An empty path selects the default directory.
    Dir,
    /// Store event calendar selections as account/name.
    Calendar,
    Destination(thurn_core::calendar::CollectionKind),
    Choice(&'static [&'static str]),
    LabeledChoice(&'static [&'static str], &'static [&'static str]),
}

const UNDO_SECONDS: &[u64] = &[0, 5, 10, 20, 30, 60];

const MAIL_SECURITY: Kind = Kind::LabeledChoice(
    &["tls", "starttls", "plain"],
    &["TLS", "STARTTLS", "Unencrypted (loopback only)"],
);

struct Field {
    path: Vec<String>,
    kind: Kind,
    widget: gtk::Widget,
    original: Option<String>,
    /// Discovered folder names follow the automatic choice.
    options: Vec<String>,
    sources: Vec<gtk::CheckButton>,
    /// Display label used in validation messages.
    label: String,
}

fn choice_index(options: &[&str], stored: Option<&str>) -> usize {
    options.iter().position(|value| Some(*value) == stored).unwrap_or(0)
}

/// Keep the loaded signature as a baseline for detecting edits.
struct SigEdit {
    name0: String,
    text0: String,
    html0: Option<String>,
    /// Compare against editor-generated HTML to detect formatting-only edits.
    html_loaded: String,
    name: gtk::Entry,
    rich: gtk::CheckButton,
    ed: Rc<crate::richtext::RichEditor>,
}

#[derive(Default)]
struct FormData {
    storage: Option<crate::sharing::Form>,
    sharing: Option<crate::sharing::RuleForm>,
    values: accounts::AccountSettings,
    appearance: Option<AppearanceForm>,
    registration: Option<OAuthRegistration>,
    google: Option<GoogleForm>,
    folders: Vec<String>,
    signatures: Vec<String>,
    calendars: Vec<thurn_core::calendar::Calendar>,
}

struct AppearanceForm {
    points: gtk::SpinButton,
    #[cfg(target_os = "macos")]
    hide_menu_bar: gtk::CheckButton,
}

impl SigEdit {
    fn changed(&self) -> bool {
        self.name.text().trim() != self.name0 || self.ed.to_plain().trim_end() != self.text0.trim_end()
            || self.rich.is_active() != self.html0.is_some()
            || (self.rich.is_active() && self.ed.to_html() != self.html_loaded)
    }
}

pub struct Settings {
    guard: leave::Guard,
    window: gtk::Window,
    gui: Weak<Gui>,
    list: gtk::ListBox,
    page: gtk::Notebook,
    /// Restore the active tab after saving or switching accounts.
    tab: RefCell<Option<glib::GString>>,
    heading: gtk::Label,
    remove: gtk::Button,
    status: gtk::Label,
    retry: gtk::Button,
    editors: [gtk::Widget; 3],
    test: gtk::Button,
    fields: RefCell<Vec<Field>>,
    data: RefCell<FormData>,
    sync_form: RefCell<Option<sync::SyncForm>>,
    sig_edit: RefCell<Option<SigEdit>>,
    /// Restore the selected signature after rebuilding the tab.
    sig_select: RefCell<Option<String>>,
    /// Restore the selected rule after rebuilding the tab.
    rule_select: std::cell::Cell<usize>,
    reveal_identity: std::cell::Cell<Option<usize>>,
    rule_draft: RefCell<Option<thurn_core::config::Rule>>,
    account: RefCell<Option<String>>,
    after_sign_out: RefCell<Option<Account>>,
    archives: archive::Verifications,
}

impl Settings {
    /// Open the rule editor. A supplied rule starts disabled pending review.
    pub fn open_rules(gui: &Rc<Gui>, new: Option<thurn_core::config::Rule>) {
        if gui.windows.settings.borrow().is_none() {
            Settings::open(gui);
        }
        let Some(s) = gui.windows.settings.borrow().clone() else { return };
        s.window.present();
        s.leave(move |s| s.show_rules(new));
    }

    fn show_rules(self: &Rc<Self>, new: Option<thurn_core::config::Rule>) {
        let s = self;
        s.rule_draft.replace(new);
        s.fill_list(Some(""));
        for i in 0..s.page.n_pages() {
            if s.page.nth_page(Some(i)).and_then(|p| s.page.tab_label_text(&p)).is_some_and(|t| t == "Rules") {
                s.page.set_current_page(Some(i));
            }
        }
    }

    /// Stage a fingerprint through the usual editor. Only Save writes to disk.
    pub(crate) fn review_key(gui: &Rc<Gui>, key: String, index: usize, address: String, info: thurn_core::crypto::KeyInfo) {
        Self::open(gui);
        let Some(s) = gui.windows.settings.borrow().clone() else { return };
        s.leave(move |s| {
            let Some(cfg) = s.on_disk_config() else { return s.say("Reload settings and try again.", true) };
            let identity = cfg.account(&key).ok().and_then(|a| a.identities.get(index));
            if identity.is_none_or(|id| id.address != address) {
                return s.say("The identity has changed. Select it again in Keys.", true);
            }
            s.reveal_identity.set(Some(index));
            s.fill_list(Some(&key));
            s.reveal_identity.take();
            if s.account.borrow().as_deref() != Some(&key) { return; }
            s.tab.replace(Some("Identities".into()));
            s.restore_tab();
            let field = if info.protocol == thurn_core::crypto::Protocol::Pgp { "pgp_key" } else { "smime_key" };
            let index = index.to_string();
            let fields = s.fields.borrow();
            let entry = |k: &str| fields.iter().find(|f| f.path == ["identity", &index, k])
                .and_then(|f| f.widget.downcast_ref::<gtk::Entry>());
            if let Some(e) = entry(field) && entry("address").is_some_and(|a| a.text() == address) {
                e.set_text(&info.fingerprint);
                e.grab_focus();
                s.say("Review the fingerprint and choose Save to assign it. Signing preferences are unchanged.", false);
            } else { s.say("Could not find that identity. Check the account settings.", true); }
        });
    }

    pub(crate) fn repair_connection(gui: &Rc<Gui>, key: String, sign_in: bool) {
        Self::open(gui);
        let Some(s) = gui.windows.settings.borrow().clone() else { return };
        s.leave(move |s| {
            let Some(cfg) = s.on_disk_config() else { return s.say("Reload the account settings and try again.", true) };
            let Ok(acct) = cfg.account(&key) else {
                return s.say("The account has changed. Reload settings and try again.", true);
            };
            s.fill_list(Some(&key));
            s.tab.replace(Some("Servers".into()));
            s.restore_tab();
            if sign_in && acct.oauth_provider().is_some() { s.sign_in(acct); }
        });
    }

    pub(crate) fn edit_connection(gui: &Rc<Gui>, key: String, storage: bool) {
        Self::open(gui);
        let Some(s) = gui.windows.settings.borrow().clone() else { return };
        let key = if storage { format!("{}{key}", storage::PREFIX) } else { key };
        if s.account.borrow().as_deref() != Some(&key) {
            s.leave(move |s| s.fill_list(Some(&key)));
        }
    }

    pub fn open(gui: &Rc<Gui>) {
        if let Some(existing) = gui.windows.settings.borrow().as_ref() {
            existing.window.present();
            return;
        }
        Self::create(gui).window.present();
    }

    fn create(gui: &Rc<Gui>) -> Rc<Self> {
        let window = gtk::Window::builder()
            .title("Settings — thurn")
            .default_width(900)
            .default_height(720)
            .build();
        window.set_application(gui.window.application().as_ref());
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.set_header_func(|row, previous| {
            for (class, title) in [
                ("mail-group", "Mail Accounts"),
                ("pim-group", "Calendars & Contacts"),
                ("storage-group", "File Storage"),
                ("archive-group", "Local Archives"),
            ] {
                if row.has_css_class(class) && !previous.is_some_and(|r| r.has_css_class(class)) {
                    let label = gtk::Label::builder().label(title).margin_top(12).margin_bottom(4)
                        .xalign(0.).css_classes(["section-title"]).build();
                    row.set_header(Some(&label));
                    return;
                }
            }
            row.set_header(gtk::Widget::NONE);
        });
        let add = gtk::Button::with_label("Add Account…");
        let remove = gtk::Button::with_label("Remove…");
        let left = gtk::Box::new(gtk::Orientation::Vertical, 6);
        left.set_margin_start(8);
        left.set_margin_top(8);
        left.set_margin_bottom(8);
        left.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).min_content_width(200).build());
        let buttons = gtk::Box::new(gtk::Orientation::Vertical, 4);
        buttons.append(&add);
        buttons.append(&remove);
        left.append(&buttons);

        let page = gtk::Notebook::new();
        page.set_scrollable(true);
        page.set_margin_start(8);
        page.set_margin_end(8);
        page.set_margin_top(8);
        page.set_vexpand(true);
        page.set_hexpand(true);
        let save = gtk::Button::with_label("Save");
        save.add_css_class("suggested-action");
        // The Rules tab has its own Save Rule button and validation.
        let general_save = save.clone();
        page.connect_switch_page(move |page, child, _| {
            general_save.set_visible(page.tab_label_text(child).as_deref() != Some("Rules"));
        });
        let revert = gtk::Button::with_label("Revert");
        let test = gtk::Button::with_label("Test Connection");
        let retry = gtk::Button::with_label("Retry Sync");
        retry.set_visible(false);
        retry.set_tooltip_text(Some("Try starting mail sync with the saved settings again"));
        let status = gtk::Label::builder().xalign(0.0).hexpand(true).wrap(true).css_classes(["statusbar"]).build();
        let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bottom.set_margin_start(8);
        bottom.set_margin_end(8);
        bottom.set_margin_bottom(8);
        bottom.append(&status);
        bottom.append(&retry);
        bottom.append(&test);
        bottom.append(&revert);
        bottom.append(&save);
        let heading = gtk::Label::builder().xalign(0.0).margin_start(12).margin_end(12).margin_top(8)
            .ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["heading"]).build();
        let pane = gtk::Box::new(gtk::Orientation::Vertical, 0);
        pane.append(&heading);
        pane.append(&page);
        let paned = gtk::Paned::builder().start_child(&left).end_child(&pane).position(235).resize_start_child(false).shrink_start_child(false).shrink_end_child(false).vexpand(true).build();
        let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
        layout.append(&paned);
        layout.append(&bottom);
        window.set_child(Some(&layout));

        let s = Rc::new(Settings {
            guard: Default::default(),
            window: window.clone(),
            gui: Rc::downgrade(gui),
            list,
            page,
            tab: RefCell::default(),
            heading,
            remove: remove.clone(),
            status,
            retry,
            editors: [paned.upcast(), save.clone().upcast(), revert.clone().upcast()],
            test: test.clone(),
            fields: RefCell::new(vec![]),
            data: RefCell::default(),
            sync_form: RefCell::new(None),
            sig_edit: RefCell::new(None),
            sig_select: RefCell::new(None),
            rule_select: std::cell::Cell::new(0),
            reveal_identity: Default::default(),
            rule_draft: RefCell::default(),
            account: RefCell::new(None),
            after_sign_out: RefCell::new(None),
            archives: Default::default(),
        });
        let weak = Rc::downgrade(&s);
        s.page.connect_switch_page(move |_, _, _| {
            if let Some(s) = weak.upgrade() { s.mark_changes(); }
        });
        // Migrate legacy identity signatures to the shared signature list.
        if !gui.store.removal_pending().unwrap_or(true) {
            match accounts::migrate_signatures(&s.config_file()) {
                Ok(true) => s.say("Signatures are now in General → Signatures; each identity picks one.", false),
                Ok(false) => {}
                Err(e) => s.say(&format!("{e:#}"), true),
            }
        }
        let w = Rc::downgrade(&s);
        s.list.connect_row_selected(move |_, row| {
            let (Some(s), Some(row)) = (w.upgrade(), row) else { return };
            let name = row.widget_name().to_string();
            s.switch_account(name);
        });
        s.fill_list(None);
        let w = Rc::downgrade(&s);
        save.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.save();
            }
        });
        let w = Rc::downgrade(&s);
        revert.connect_clicked(move |_| {
            if let Some(s) = w.upgrade()
                && let Some(a) = { let account = s.account.borrow(); account.clone() }
            {
                s.show_account(&a);
                s.say("reverted", false);
            }
        });
        let w = Rc::downgrade(&s);
        test.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.test();
            }
        });
        let w = Rc::downgrade(&s);
        s.retry.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() { s.reconnect(); }
        });
        let w = Rc::downgrade(&s);
        add.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.leave(|s| s.add_dialog());
            }
        });
        let w = Rc::downgrade(&s);
        remove.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.leave(|s| s.remove_dialog());
            }
        });
        // Hold the dialog state until the window closes.
        gui.windows.settings.replace(Some(s.clone()));
        if gui.engine.applying.get() { s.applying(); } else { s.retry_state(!gui.engine.available()); }
        let g = Rc::downgrade(gui);
        window.connect_close_request(move |_| {
            if let Some(g) = g.upgrade() {
                let current = g.windows.settings.borrow().clone();
                if let Some(s) = current {
                    if !s.window.get_sensitive() { return glib::Propagation::Stop; }
                    if s.dirty() {
                        s.leave(|s| s.close());
                        return glib::Propagation::Stop;
                    }
                }
                g.windows.settings.replace(None);
            }
            glib::Propagation::Proceed
        });
        s
    }

    pub fn close(&self) {
        self.window.close();
    }

    fn config_file(&self) -> std::path::PathBuf {
        self.gui.upgrade().map(|g| g.paths.config_file.clone()).unwrap_or_default()
    }

    fn on_disk_config(&self) -> Option<Config> {
        Config::load_for_setup(&self.config_file()).ok()
    }

    fn say(&self, text: &str, error: bool) { crate::dialogs::show_status(&self.status, text, error); }

    fn account_row(key: &str, title: &str, detail: &str, icon: Option<gtk::Widget>) -> gtk::ListBoxRow {
        let row = gtk::ListBoxRow::builder().margin_top(3).margin_bottom(3).build();
        row.set_widget_name(key);
        let description = format!("{title} — {detail}");
        row.set_tooltip_text(Some(&description));
        row.update_property(&[gtk::accessible::Property::Label(&description)]);
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        if let Some(icon) = icon { line.append(&icon); }
        let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for (label, class) in [(title, "account"), (detail, "dim")] {
            text.append(&gtk::Label::builder().label(label).xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End).css_classes([class]).build());
        }
        line.append(&text);
        row.set_child(Some(&line));
        row
    }

    fn fill_list(&self, select: Option<&str>) {
        self.account.take();
        self.list.remove_all();
        let Some(cfg) = self.on_disk_config() else { return };
        let general = Self::account_row("", "General", "All accounts", None);
        general.set_margin_bottom(6);
        self.list.append(&general);
        for a in cfg.accounts.iter().filter(|a| a.mail_enabled)
            .chain(cfg.accounts.iter().filter(|a| !a.mail_enabled)) {
            let dot = gtk::Label::new(None);
            dot.set_markup(&format!("<span foreground=\"{}\">●</span>", cfg.account_color(&a.name)));
            let services = if a.mail_enabled { a.server() } else {
                let mut services=Vec::new();
                if a.dav.as_ref().is_some_and(|d| d.enabled != Some(false)){services.push("Contacts");}
                if a.calendars_enabled(){services.push("Calendars");}
                if a.tasks_enabled(){services.push("Tasks");}
                if services.is_empty(){"Mail disabled".into()}else{services.join(" · ")}
            };
            let row = Self::account_row(&a.name, cfg.account_label(&a.name), &services, Some(dot.upcast()));
            row.add_css_class(if a.mail_enabled { "mail-group" } else { "pim-group" });
            self.list.append(&row);
        }
        for d in &cfg.dav {
            let icon = gtk::Image::from_icon_name(if d.kind == thurn_core::config::DavKind::Carddav {
                "x-office-address-book-symbolic"
            } else { "x-office-calendar-symbolic" });
            let row = Self::account_row(&d.name, cfg.account_label(&d.name), d.kind.label(), Some(icon.upcast()));
            row.add_css_class("pim-group");
            self.list.append(&row);
        }
        self.storage_rows();
        for mailbox in &cfg.local {
            let row = Self::account_row(&mailbox.name, cfg.account_label(&mailbox.name), "Local Maildir", None);
            row.add_css_class("archive-group");
            self.list.append(&row);
        }
        let selected = match select {
            Some(key) => (0..).map_while(|i| self.list.row_at_index(i)).find(|r| r.widget_name() == key),
            None => self.list.row_at_index(1),
        };
        self.list.select_row(selected.or_else(|| self.list.row_at_index(0)).as_ref());
    }

    fn tab(&self, title: &str) -> gtk::Box {
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        b.set_margin_start(12);
        b.set_margin_end(12);
        b.set_margin_top(10);
        b.set_margin_bottom(10);
        let scroll = gtk::ScrolledWindow::builder().child(&b).vexpand(true).overlay_scrolling(false).build();
        self.page.append_page(&scroll, Some(&gtk::Label::new(Some(title))));
        b
    }

    fn section(&self, tab: &gtk::Box, title: &str) -> gtk::Grid {
        if !title.is_empty() {
            tab.append(&gtk::Label::builder().label(title).xalign(0.0).css_classes(["section-title"]).build());
        }
        let grid = gtk::Grid::builder().row_spacing(8).column_spacing(12).margin_start(8).build();
        tab.append(&grid);
        grid
    }

    fn field_label(text: &str) -> gtk::Label {
        gtk::Label::builder().label(text).xalign(1.0).justify(gtk::Justification::Right)
            .wrap(true).width_chars(10).max_width_chars(18).css_classes(["dim"]).build()
    }

    fn account_detail(grid: &gtk::Grid, row: i32, label: &str, text: &str) -> gtk::Label {
        grid.attach(&Self::field_label(label), 0, row, 1, 1);
        let value = gtk::Label::builder().label(text).xalign(0.0).selectable(true)
            .wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(48).hexpand(true).build();
        grid.attach(&value, 1, row, 1, 1);
        value
    }

    fn account_id_row(grid: &gtk::Grid, row: i32, key: &str) {
        let id = gtk::Label::builder().label(thurn_core::config::account_id(key).to_string())
            .selectable(true).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).max_width_chars(28).build();
        grid.attach(&gtk::Expander::builder().label("Account ID").child(&id).build(), 1, row, 1, 1);
    }

    fn maildir_path(grid: &gtk::Grid, row: i32, path: &std::path::Path) -> gtk::Label {
        let label = Self::account_detail(grid, row, "Active path", &path.to_string_lossy());
        let copy = gtk::Button::builder().label("Copy Path").halign(gtk::Align::Start).build();
        let text = label.clone();
        copy.connect_clicked(move |b| b.clipboard().set_text(&text.text()));
        grid.attach(&copy, 1, row + 1, 1, 1);
        label
    }

    /// Bind the row to its config path. An empty account selects global settings.
    #[allow(clippy::too_many_arguments)]
    fn field(&self, grid: &gtk::Grid, row: i32, account: &str, label: &str, p: &[&str], kind: Kind, hint: &str) {
        let data = self.data.borrow();
        let original = data.values.get(p)
            .or_else(|| (p == ["display_name"]).then(|| account.to_owned()))
            .or_else(|| (p == ["filters", "virus"]).then(|| "off".to_owned()))
            .or_else(|| (p == ["filters", "batch_messages"] && data.values.get(&["filters", "batch_mib"]).as_deref() == Some("0")).then(|| "1".to_owned()));
        let mut options = vec![];
        let mut sources = vec![];
        let widget: gtk::Widget = match kind {
            Kind::UndoDelay(seconds) => {
                let d = gtk::DropDown::from_strings(&["Off", "5 seconds", "10 seconds", "20 seconds", "30 seconds", "60 seconds"]);
                d.set_selected(UNDO_SECONDS.iter().position(|n| *n == seconds).unwrap_or(2) as u32);
                d.upcast()
            }
            Kind::Notifications(mode) => {
                let d = gtk::DropDown::from_strings(&["All messages", "VIP only", "Off"]);
                d.set_selected(mode);
                d.upcast()
            }
            Kind::Seconds(seconds) => {
                let spin = gtk::SpinButton::with_range(0.0, f64::from(u16::MAX), 1.0);
                spin.set_numeric(true);
                spin.set_value(seconds.into());
                spin.set_halign(gtk::Align::Start);
                spin.set_tooltip_text(Some(hint));
                spin.upcast()
            }
            Kind::Color => {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                let pick = gtk::ColorDialogButton::new(Some(gtk::ColorDialog::builder().title("Account Color").with_alpha(false).build()));
                let shown = original.as_deref().unwrap_or(hint);
                pick.set_rgba(&gtk::gdk::RGBA::parse(shown).unwrap_or(gtk::gdk::RGBA::new(0.3, 0.5, 0.9, 1.0)));
                let auto = gtk::CheckButton::with_label("Automatic");
                auto.set_active(original.is_none());
                auto.set_tooltip_text(Some("Assign an account color automatically"));
                let a2 = auto.clone();
                pick.connect_rgba_notify(move |_| a2.set_active(false));
                row.append(&pick);
                row.append(&auto);
                row.upcast()
            }
            Kind::Folder => {
                options = data.folders.clone();
                if let Some(o) = &original
                    && !options.contains(o)
                {
                    options.push(o.clone());
                }
                let mut shown = vec![format!("detected ({hint})")];
                shown.extend(options.iter().cloned());
                let refs: Vec<&str> = shown.iter().map(String::as_str).collect();
                let d = gtk::DropDown::from_strings(&refs);
                d.set_selected(original.as_ref().and_then(|o| options.iter().position(|x| x == o)).map_or(0, |i| i as u32 + 1));
                d.upcast()
            }
            Kind::Signature => {
                options = data.signatures.clone();
                let mut shown = vec!["None".to_string()];
                shown.extend(options.iter().cloned());
                let refs: Vec<&str> = shown.iter().map(String::as_str).collect();
                let d = gtk::DropDown::from_strings(&refs);
                d.set_selected(original.as_ref().and_then(|o| options.iter().position(|x| x == o)).map_or(0, |i| i as u32 + 1));
                d.set_tooltip_text(Some(hint));
                d.upcast()
            }
            Kind::MailAccounts => {
                let (button, checks) = self.invitation_sources();
                for c in &checks {
                    let key = c.widget_name();
                    let selected = original.as_deref().unwrap_or_default().split(", ").any(|n| n == key);
                    c.set_active(selected);
                    c.set_visible(selected || key != account);
                }
                sources = checks;
                button.set_sensitive(sources.iter().any(|c| c.get_visible()));
                button.upcast()
            }
            Kind::OAuthAccount => {
                let mut labels = vec!["None".to_string()];
                if let Some(cfg) = self.on_disk_config() {
                    for a in &cfg.accounts {
                        labels.push(a.label().to_owned());
                        options.push(a.name.clone());
                    }
                }
                let which = gtk::DropDown::from_strings(&labels.iter().map(String::as_str).collect::<Vec<_>>());
                let at = options.iter().position(|k| Some(k) == original.as_ref());
                which.set_selected(at.map_or(0, |i| i as u32 + 1));
                which.upcast()
            }
            Kind::Destination(dest) => {
                let cals = &data.calendars;
                let gui = self.gui.upgrade();
                let mut names = vec!["Automatic".to_string()];
                for c in cals.iter().filter(|c| dest.writable(c)) {
                    options.push(c.preference_key());
                    names.push(format!("{} ({})", c.display_label(), gui.as_ref().map_or_else(|| c.account.clone(), |g| g.account_label(&c.account))));
                }
                if let Some(o) = &original && !options.contains(o) {
                    options.push(o.clone());
                    names.push(if o.starts_with("id:") { "Unavailable — choose another".into() } else { format!("{o} (by name)") });
                }
                let d = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
                d.set_selected(options.iter().position(|key| Some(key) == original.as_ref()).map_or(0, |i| i as u32 + 1));
                d.set_tooltip_text(Some(hint));
                d.upcast()
            }
            Kind::Calendar => {
                let cals: Vec<_> = data.calendars.iter().filter(|c| c.has_events()).collect();
                options = cals.iter().map(|c| format!("{}/{}", c.account, c.name)).collect();
                let mut shown = vec!["Ask (the last one used)".to_string()];
                let gui = self.gui.upgrade();
                shown.extend(cals.iter().map(|c| format!("{} ({})", c.name, gui.as_ref().map_or_else(|| c.account.clone(), |g| g.account_label(&c.account)))));
                if let Some(o) = &original
                    && !options.contains(o)
                    && !cals.iter().any(|c| &c.name == o)
                {
                    options.push(o.clone());
                    shown.push(format!("{o} (not found)"));
                }
                let refs: Vec<&str> = shown.iter().map(String::as_str).collect();
                let d = gtk::DropDown::from_strings(&refs);
                let at = original.as_ref().and_then(|o| options.iter().position(|x| x == o).or_else(|| cals.iter().position(|c| &c.name == o)));
                d.set_selected(at.map_or(0, |i| i as u32 + 1));
                d.set_tooltip_text(Some(hint));
                d.upcast()
            }
            Kind::Dir => {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                let e = gtk::Entry::builder().text(original.clone().unwrap_or_default()).placeholder_text(hint).hexpand(true).build();
                let pick = gtk::Button::with_label("Choose…");
                let (e2, win) = (e.clone(), self.window.clone());
                pick.connect_clicked(move |_| {
                    let e3 = e2.clone();
                    gtk::FileDialog::builder().title("Choose a mail folder").modal(true).build().select_folder(Some(&win), gio::Cancellable::NONE, move |r| {
                        if let Ok(f) = r
                            && let Some(p) = f.path()
                        {
                            e3.set_text(&p.to_string_lossy());
                        }
                    });
                });
                row.append(&e);
                row.append(&pick);
                row.upcast()
            }
            Kind::Text | Kind::Port | Kind::List | Kind::Number | Kind::Int => {
                gtk::Entry::builder().text(original.clone().unwrap_or_default()).placeholder_text(hint).hexpand(true).build().upcast()
            }
            Kind::Secret => {
                let entry = gtk::PasswordEntry::builder().placeholder_text(if original.is_some() { "(unchanged)" } else { hint })
                    .show_peek_icon(true).hexpand(true).build();
                if original.is_none() && thurn_core::secrets::enabled() {
                    let (weak, name, kind) = (entry.downgrade(), account.to_owned(), secret_kind(p));
                    glib::spawn_future_local(async move {
                        if let Ok(true) = gio::spawn_blocking(move || thurn_core::secrets::contains(kind, &name)).await
                            && let Some(entry) = weak.upgrade() {
                            entry.set_placeholder_text(Some("(unchanged)"));
                        }
                    });
                }
                entry.upcast()
            }
            Kind::Check => gtk::CheckButton::builder().active(original.as_deref() == Some("true")).label(hint).build().upcast(),
            Kind::FilterToggle => gtk::CheckButton::builder().active(original.as_deref() != Some("off")).label(hint).build().upcast(),
            Kind::CheckOn => gtk::CheckButton::builder().active(original.as_deref() != Some("false")).label(hint).build().upcast(),
            Kind::GraphSend(enabled) => {
                let d = gtk::DropDown::from_strings(&MICROSOFT_SEND_ROUTES);
                d.set_selected(if enabled { 0 } else { 1 });
                d.upcast()
            }
            Kind::Choice(opts) | Kind::LabeledChoice(opts, _) => {
                let labels = match kind { Kind::LabeledChoice(_, labels) => labels, _ => opts };
                let d = gtk::DropDown::from_strings(labels);
                d.set_selected(choice_index(opts, original.as_deref()) as u32);
                d.set_tooltip_text(Some(hint));
                d.upcast()
            }
        };
        let l = crate::adaptive::caption(label, &widget);
        l.set_width_chars(10);
        if let Some(check) = widget.downcast_ref::<gtk::CheckButton>()
            && let Some(text) = check.last_child().and_downcast::<gtk::Label>()
        {
            text.set_wrap(true);
            text.set_xalign(0.);
        }
        grid.attach(&l, 0, row, 1, 1);
        grid.attach(&widget, 1, row, 1, 1);
        self.fields.borrow_mut().push(Field { path: p.iter().map(|s| s.to_string()).collect(), kind, widget, original, options, sources, label: label.to_string() });
    }

    /// Show the fixed Graph endpoint as read-only.
    fn graph_server(&self, grid: &gtk::Grid, row: i32) {
        let l = Self::field_label("Server");
        grid.attach(&l, 0, row, 1, 1);
        let e = gtk::Entry::builder().text("https://graph.microsoft.com").editable(false).hexpand(true).build();
        e.set_tooltip_text(Some("Microsoft Graph: Microsoft 365's web service (no IMAP or SMTP server is needed for this)"));
        grid.attach(&e, 1, row, 1, 1);
    }

    fn appearance_section(&self, tab: &gtk::Box) {
        use crate::theme;
        let Some(gui) = self.gui.upgrade() else { return };
        let grid = self.section(tab, "Appearance");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let points = gtk::SpinButton::with_range(theme::MIN_PT.into(), theme::MAX_PT.into(), 1.0);
        points.set_numeric(true);
        points.set_value(gui.interface_points.get().unwrap_or_else(theme::font_points).into());
        let label = Self::field_label("Interface text size");
        label.set_mnemonic_widget(Some(&points));
        grid.attach(&label, 0, 0, 1, 1);
        row.append(&points);
        row.append(&gtk::Label::new(Some("pt")));
        let reset = gtk::Button::with_label("Default");
        let size = points.clone();
        reset.connect_clicked(move |_| size.set_value(theme::font_points().into()));
        row.append(&reset);
        grid.attach(&row, 1, 0, 1, 1);
        let sample = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build();
        let preview = sample.clone();
        let update = move |p: &gtk::SpinButton| preview.set_markup(&format!(
            "<span size=\"{}\">Inbox · Tomorrow at 9 am</span>", p.value_as_int() * gtk::pango::SCALE));
        update(&points);
        points.connect_value_changed(update);
        grid.attach(&sample, 1, 3, 1, 1);

        #[cfg(target_os = "macos")]
        let hide_menu_bar = {
            let hide = gtk::CheckButton::with_label("Hide the menu bar inside the window");
            hide.set_active(!gui.menubar.get_visible());
            hide.set_tooltip_text(Some("The macOS menu bar stays available at the top of the screen."));
            grid.attach(&hide, 1, 1, 1, 1);
            self.field(&grid, 2, "", "", &["view", "unread_badge"], Kind::CheckOn, "Show unread count on the Dock icon and in the menu bar");
            hide
        };
        self.data.borrow_mut().appearance = Some(AppearanceForm {
            points,
            #[cfg(target_os = "macos")]
            hide_menu_bar,
        });
    }

    // These window preferences live in gui-state. Apply them only after the
    // other settings have validated, so Save and Revert work together.
    fn save_appearance(&self) -> bool {
        let Some(gui) = self.gui.upgrade() else { return false };
        let data = self.data.borrow();
        let Some(form) = &data.appearance else { return false };
        form.points.update();
        let points = form.points.value_as_int();
        let size = (points != crate::theme::font_points()).then_some(points);
        let changed = gui.interface_points.replace(size) != size;
        if changed {
            gui.apply_text_sizes();
        }
        #[cfg(target_os = "macos")]
        let changed = {
            let visible = !form.hide_menu_bar.is_active();
            let menu_changed = visible != gui.menubar.get_visible();
            gui.menubar.set_visible(visible);
            changed || menu_changed
        };
        if changed { gui.save_state(); }
        changed
    }

    fn restore_tab(&self) {
        let tab = self.tab.borrow();
        let page = (0..self.page.n_pages()).find(|&i|
            self.page.nth_page(Some(i)).and_then(|p| self.page.tab_label_text(&p)) == *tab);
        self.page.set_current_page(Some(page.unwrap_or(0)));
    }

    fn build_account(self: &Rc<Self>, name: &str) {
        if self.page.n_pages() > 0 {
            self.tab.replace(self.page.nth_page(self.page.current_page()).and_then(|p| self.page.tab_label_text(&p)));
        }
        while self.page.n_pages() > 0 {
            self.page.remove_page(None);
        }
        self.fields.borrow_mut().clear();
        self.sync_form.borrow_mut().take();
        *self.sig_edit.borrow_mut() = None;
        *self.account.borrow_mut() = Some(name.to_string());
        self.remove.set_visible(!name.is_empty());
        self.test.set_visible(false);
        if let Some(id) = name.strip_prefix(storage::PREFIX) {
            self.data.replace(FormData::default());
            self.storage_tab(id);
            return;
        }
        let Some(cfg) = self.on_disk_config() else { return };
        let values = match accounts::AccountSettings::read(&self.config_file(), name) {
            Ok(values) => values,
            Err(e) => return self.say(&format!("Could not read settings: {e:#}"), true),
        };
        let mut data = FormData { values, ..Default::default() };
        if let Some(gui) = self.gui.upgrade() {
            if cfg.accounts.iter().any(|a| a.name == name) {
                data.folders = gui.store.selectable_folder_names(name).unwrap_or_default();
                data.signatures = accounts::signature_names(&cfg);
            }
            data.calendars = thurn_core::calendar::visible_calendars(&gui.store, &cfg).unwrap_or_default();
            data.calendars.retain(|c| c.can_add());
        }
        self.data.replace(data);
        let local = cfg.local.iter().find(|l| l.name == name);
        self.test.set_visible(!name.is_empty() && local.is_none());
        if let Some(local) = local {
            let tab = self.tab("Account");
            let grid = self.section(&tab, "Local Maildir");
            self.field(&grid, 0, name, "Display name", &["display_name"], Kind::Text, "");
            Self::maildir_path(&grid, 1, &local.path);
            Self::account_id_row(&grid, 3, name);
            Self::account_detail(&grid, 4, "", "This archive uses the files in this folder. Changes to messages affect those files.");
            self.page.set_current_page(Some(0));
            self.say("", false);
            return;
        }
        if name.is_empty() {
            let t = self.tab("Appearance & Reading");
            self.appearance_section(&t);
            let g = self.section(&t, "Reading");
            #[cfg(not(feature = "blitz"))]
            self.field(&g, 0, "", "Message format", &["view", "default"], Kind::Choice(&["clean", "text"]), "Clean shows HTML as text. Text uses the plain text part when available.");
            #[cfg(feature = "blitz")]
            self.field(&g, 0, "", "HTML mail opens as", &["view", "default"], Kind::Choice(&["clean", "original", "text"]), "Clean uses your desktop theme. Original uses the sender’s layout. Text uses the plain text part when available.");
            self.field(&g, 1, "", "Reading width", &["view", "reading_width"],
                Kind::LabeledChoice(&["standard", "narrow", "wide", "full"], &["Standard", "Narrow", "Wide", "Full width"]),
                "Limit line length in Text and Clean. Original keeps the sender’s layout.");
            self.field(&g, 2, "", "Mark as read after (seconds)", &["view", "mark_read_seconds"],
                Kind::Seconds(cfg.view.mark_read_seconds), "The timer starts when the message appears. Use 0 for immediate marking.");
            self.field(&g, 3, "", "Scrolling", &["view", "smooth_scrolling"], Kind::CheckOn, "smooth");
            self.field(&g, 4, "", "List lines per wheel step", &["view", "list_scroll_lines"], Kind::Number, "Example: 3. Leave blank for the GTK default.");
            self.field(&g, 5, "", "Message lines per wheel step", &["view", "message_scroll_lines"], Kind::Number, "Examples: 3 or 0.5 lines. Leave blank for the default.");
            Self::account_detail(&g, 6, "", "The read timer starts when the message appears. Set it to 0 to mark it read immediately.");
            let t = self.tab("Writing");
            let g = self.section(&t, "Writing");
            self.field(&g, 0, "", "New messages in", &["compose", "format"], Kind::Choice(&["plain", "rich"]), "Default format for new messages");
            self.field(&g, 1, "", "Replies and forwards in", &["compose", "reply_format"], Kind::LabeledChoice(&["original", "plain", "rich"], &["same as original", "plain", "rich"]), "You can change the format while composing.");
            self.field(&g, 2, "", "Reply position", &["compose", "reply_below_selection"], Kind::Check, "Reply below selected text");
            self.field(&g, 3, "", "Spelling", &["compose", "spell"], Kind::Text, "Use a language code such as en_US, or off to disable. Defaults to your language.");
            self.field(&g, 4, "", "Privacy", &["compose", "user_agent"], Kind::CheckOn, "Identify Thurn in the User-Agent header of outgoing mail");
            self.field(&g, 6, "", "Undo Send delay", &["compose", "undo_send_seconds"], Kind::UndoDelay(cfg.compose.undo_delay().as_secs()), "");
            let formats = g.child_at(1, 0).and_downcast::<gtk::DropDown>().unwrap();
            let example = Self::account_detail(&g, 5, "Example", "");
            let update = move |mode: &gtk::DropDown| {
                if mode.selected() == 1 { example.set_markup("Meet at <b>10 am</b> in <i>Room 2</i>."); }
                else { example.set_text("Meet at 10 am in Room 2."); }
            };
            update(&formats);
            formats.connect_selected_notify(update);
            let t = self.tab(if cfg!(any(target_os = "linux", target_os = "macos")) { "Notifications & Background" } else { "Notifications" });
            let g = self.section(&t, "Notifications");
            let mode = if !cfg.view.notify { 2 } else { u32::from(cfg.view.vip_only) };
            self.field(&g, 3, "", "New mail", &["view", "notify"], Kind::Notifications(mode), "");
            self.field(&g, 4, "", "VIP alerts", &["view", "vip_verified"], Kind::Check, "Require a verified sender domain");
            let manage = gtk::Button::with_label("Manage VIP Senders…");
            manage.set_halign(gtk::Align::Start);
            let weak = Rc::downgrade(self);
            manage.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() && let Some(g) = s.gui.upgrade() {
                    g.manage_vips(&s.window);
                }
            });
            g.attach(&manage, 1, 5, 1, 1);
            self.field(&g, 6, "", "Privacy", &["view", "private_notifications"], Kind::Check, "Hide sender names and subjects in mail notifications");
            let mode = g.child_at(1, 3).and_downcast::<gtk::DropDown>().unwrap();
            let (verified, privacy) = (g.child_at(1, 4).unwrap(), g.child_at(1, 6).unwrap());
            let update = move |d: &gtk::DropDown| {
                verified.set_sensitive(d.selected() == 1);
                privacy.set_sensitive(d.selected() != 2);
            };
            update(&mode);
            mode.connect_selected_notify(update);
            #[cfg(all(unix, not(target_os = "macos")))]
            self.field(&g, 7, "", "App icon", &["view", "unread_badge"], Kind::CheckOn, "Show the unread count from All Inboxes");
            #[cfg(target_os = "macos")]
            {
                let g = self.section(&t, "Background");
                self.field(&g, 0, "", "", &["view", "background"], Kind::CheckOn, "Keep Thurn running when all windows are closed");
                self.field(&g, 1, "", "", &["view", "macos_menu_bar"], Kind::Check, "Show Thurn in the menu bar");
                self.field(&g, 2, "", "", &["view", "tray_events"], Kind::Check, "Show upcoming events in the Dock and menu bar menus");
                Self::account_detail(&g, 3, "", "Click the Dock icon to reopen Mail. Choose Quit to stop background sync.");
            }
            #[cfg(target_os = "linux")]
            {
                let g = self.section(&t, "Background");
                self.field(&g, 0, "", "", &["view", "background"], Kind::Check, "Keep Thurn running when all windows are closed");
                self.field(&g, 1, "", "", &["view", "start_at_login"], Kind::Check, "Start Thurn at login");
                self.field(&g, 2, "", "", &["view", "start_hidden"], Kind::Check, "Start with windows hidden at login");
                self.field(&g, 3, "", "", &["view", "tray_events"], Kind::Check, "Show upcoming events in the tray menu");
                Self::account_detail(&g, 4, "", "Reopen Mail from the tray or launch Thurn again. Choose Quit to stop background sync.");
                let check = |row| g.child_at(1, row).unwrap().downcast::<gtk::CheckButton>().unwrap();
                let (background, login, hidden, events) = (check(0), check(1), check(2), check(3));
                let update = move |on: bool, login: &gtk::CheckButton| {
                    login.set_sensitive(on);
                    hidden.set_sensitive(on && login.is_active());
                    events.set_sensitive(on);
                };
                update(background.is_active(), &login);
                let l = login.clone();
                let toggle = update.clone();
                background.connect_toggled(move |b| toggle(b.is_active(), &l));
                let b = background.downgrade();
                login.connect_toggled(move |l| update(b.upgrade().is_some_and(|b| b.is_active()), l));
            }
            let t = self.tab("Calendar");
            let g = self.section(&t, "Calendar");
            self.field(&g, 0, "", "Time zones", &["calendar", "timezone_support"], Kind::Check, "Show the time zone selector");
            self.field(&g, 1, "", "Week starts", &["calendar", "week_start"], Kind::Choice(&["monday", "sunday"]), "");
            self.field(&g, 13, "", "Times", &["calendar", "time_format"], Kind::Choice(&["24h", "12h"]), "24h: 14:30 · 12h: 2:30 PM");
            self.field(&g, 2, "", "Working day from", &["calendar", "day_start"], Kind::Port, "hour, e.g. 8");
            self.field(&g, 3, "", "Working day until", &["calendar", "day_end"], Kind::Port, "hour, e.g. 18");
            self.field(&g, 4, "", "New events in", &["calendar", "default_calendar"], Kind::Destination(thurn_core::calendar::CollectionKind::Events), "Default calendar for new events in Thurn");
            self.field(&g, 5, "", "New tasks in", &["calendar", "default_task_list"], Kind::Destination(thurn_core::calendar::CollectionKind::Tasks), "Default list for All Tasks");
            self.field(&g, 6, "", "New events last", &["calendar", "default_minutes"], Kind::Port, "minutes (default 60)");
            self.field(&g, 7, "", "New event reminder", &["calendar", "default_alert"], Kind::Port, "minutes before (empty: no alert)");
            self.field(&g, 8, "", "Alerts", &["calendar", "reminders"], Kind::CheckOn, "as desktop notifications");
            self.field(&g, 12, "", "Privacy", &["calendar", "private_reminders"], Kind::Check, "Hide event titles and locations in notifications and the tray");
            self.field(&g, 11, "", "Default alert", &["calendar", "notify_minutes"], Kind::Port, "Minutes before event (blank to disable)");
            self.field(&g, 9, "", "Sync every", &["calendar", "sync_minutes"], Kind::Port, "minutes (default 15)");
            self.field(&g, 10, "", "Invitation mail", &["calendar", "auto_apply"], Kind::Check, "apply changes from confirmed senders automatically");
            let t = self.tab("Privacy & Security");
            let g = self.section(&t, "Mail filters");
            self.field(&g, 0, "", "ClamAV mode", &["filters", "virus"],
                Kind::LabeledChoice(&["auto", "daemon", "console", "off"], &["Automatic", "Daemon", "Console", "Disabled"]),
                "Automatic prefers the daemon and uses clamscan for manual scans if the daemon is unavailable.");
            self.field(&g, 1, "", "Incoming mail", &["filters", "autoscan"], Kind::Check, "Scan attachments when the ClamAV daemon is running");
            self.field(&g, 2, "", "Messages per scan", &["filters", "batch_messages"], Kind::Int, "200 by default. Use 1 for the selected message only.");
            let mode = g.child_at(1, 0).unwrap().downcast::<gtk::DropDown>().unwrap();
            let incoming = g.child_at(1, 1).unwrap().downcast::<gtk::CheckButton>().unwrap();
            let batch = g.child_at(1, 2).unwrap();
            let update = move |mode: &gtk::DropDown| {
                let can_auto = mode.selected() < 2;
                if !can_auto { incoming.set_active(false); }
                incoming.set_sensitive(can_auto);
                batch.set_sensitive(mode.selected() != 3);
            };
            update(&mode);
            mode.connect_selected_notify(update);
            self.field(&g, 3, "", "Bogofilter spam filtering", &["filters", "spam"], Kind::FilterToggle, "Check messages for spam");
            let g = self.section(&t, "Log file");
            self.field(&g, 0, "", "Detail", &["logging", "level"], Kind::Choice(&["info", "debug", "trace", "warn", "error"]), "Log level for thurn.log. Use debug or trace for troubleshooting.");
            self.field(&g, 1, "", "Personal details", &["logging", "redact"], Kind::CheckOn, "Hide account names, addresses, subjects, folders and file paths in logs.");
            // Offer migration for credentials still stored in config.toml.
            let plain = cfg.plain_passwords();
            let g = self.section(&t, "Passwords");
            self.field(&g, 0, "", "At start", &["security", "warn_plain_passwords"], Kind::CheckOn, "Warn about unencrypted credentials in config.toml");
            if !plain.is_empty() {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                let n = plain.len();
                let l = gtk::Label::builder().label(format!("{n} credential{} written in config.toml", if n == 1 { " is" } else { "s are" })).xalign(0.0).build();
                l.set_tooltip_text(Some(&plain.join("\n")));
                row.append(&l);
                let mv = gtk::Button::with_label(if thurn_core::secrets::using_vault() { "Move to Vault" } else { "Move to the Keyring" });
                mv.set_tooltip_text(Some("Verify each saved credential before removing it from config.toml"));
                row.append(&mv);
                g.attach(&row, 1, 1, 1, 1);
                let w = Rc::downgrade(self);
                mv.connect_clicked(move |b| {
                    let Some(s) = w.upgrade() else { return };
                    if !thurn_core::secrets::available() {
                        let message = if thurn_core::secrets::using_vault() {
                            "Cannot read the credential vault."
                        } else if cfg!(target_os = "macos") {
                            "The login Keychain is unavailable."
                        } else if cfg!(windows) {
                            "Windows Credential Manager is unavailable."
                        } else {
                            "No keyring is running (GNOME Keyring, KeePassXC or KWallet with Secret Service)."
                        };
                        return s.say(message, true);
                    }
                    match accounts::move_passwords_to_keyring(&s.config_file()) {
                        Ok(moved) => {
                            s.reload_config();
                            b.set_sensitive(false);
                            s.say(&format!("Stored securely: {}", moved.join(", ")), false);
                        }
                        Err(e) => s.say(&format!("{e:#}"), true),
                    }
                });
            }
            self.signatures_tab(&cfg);
            self.rules_tab(&cfg);
            self.restore_tab();
            self.say("", false);
            return;
        }
        if let Some(d) = cfg.dav.iter().find(|d| d.name == name).cloned() {
            return self.show_dav(&d);
        }
        let Some(acct) = cfg.accounts.iter().find(|a| a.name == name).cloned() else { return };

        let t = self.tab("Account");
        let g = self.section(&t, "");
        self.field(&g, 0, name, "Display name", &["display_name"], Kind::Text, "");
        let kind = AcctType::of(&acct);
        let google_password = kind == AcctType::Gmail && matches!(acct.auth, thurn_core::config::Auth::Password { .. });
        Self::account_detail(&g, 1, "Type", kind.label());
        self.field(&g, 2, name, "Color", &["color"], Kind::Color, &cfg.account_color(name));
        if acct.mail_archived {
            Self::account_detail(&g, 4, "Mail", "Archived locally. Add a new account to sync mail again.");
        } else {
            self.field(&g, 4, name, "Mail", &["mail_enabled"], Kind::CheckOn, "Send and receive mail");
        }
        if kind == AcctType::Gmail {
            g.attach(&gtk::Label::builder().label("Choose how mail, calendars, contacts and tasks sign in on the Servers tab.").wrap(true).max_width_chars(55).xalign(0.0).css_classes(["dim"]).build(), 1, 5, 1, 1);
        }

        let signed_in = acct.oauth_provider().is_some() && self.gui.upgrade()
            .is_some_and(|gui| thurn_core::oauth::signed_in(&acct, &gui.paths));
        if acct.oauth_provider().is_some() && (signed_in || kind != AcctType::Gmail || google::oauth_in_use(&cfg, &acct)) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&gtk::Label::new(Some(if signed_in { "Signed in" } else { "Signed out" })));
            let button = gtk::Button::with_label(if signed_in { "Sign Out…" } else { "Sign In…" });
            let (weak, account) = (Rc::downgrade(self), acct.clone());
            button.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() {
                    if signed_in { s.sign_out(&account, false); } else { s.sign_in(&account); }
                }
            });
            row.append(&button);
            g.attach(&row, 1, 6, 1, 1);
        }

        if !acct.mail_archived && let Some(gui) = self.gui.upgrade() {
            let grid = self.section(&t, "File Sharing");
            match thurn_core::sharing::Accounts::load(&gui.paths) {
                Ok(a) => self.sharing_controls(&a, name, &grid),
                Err(e) => grid.attach(&gtk::Label::new(Some(&format!("{e:#}"))),0,0,1,1),
            }
        }
        let t = self.tab("Servers");
        if kind == AcctType::Microsoft {
            let g = self.section(&t, "Mail protocols");
            let label = Self::field_label("Receive via");
            g.attach(&label, 0, 0, 1, 1);
            g.attach(&gtk::Label::builder().label(if acct.receives_graph() { "Graph" } else { "IMAP" }).xalign(0.0).build(), 1, 0, 1, 1);
            self.field(&g, 1, name, "Send via", &["graph", "send"], Kind::GraphSend(acct.sends_through_graph()), "");
        }
        if acct.jmap.is_some() {
            let g = self.section(&t, "Server (JMAP)");
            self.field(&g, 0, name, "URL", &["jmap", "url"], Kind::Text, "https://api.fastmail.com");
            self.field(&g, 1, name, "User", &["jmap", "user"], Kind::Text, "");
        } else if acct.imap.is_some() {
            let g = self.section(&t, "Incoming mail (IMAP)");
            self.field(&g, 0, name, "Server", &["imap", "host"], Kind::Text, "imap.example.com");
            self.field(&g, 1, name, "Port", &["imap", "port"], Kind::Port, "993 (TLS) or 143");
            self.field(&g, 2, name, "Security", &["imap", "security"], MAIL_SECURITY, "Remote servers require TLS or STARTTLS.");
            self.field(&g, 3, name, "User", &["imap", "user"], Kind::Text, "");
        }
        let g = self.section(&t, if acct.is_jmap() { "Outgoing mail (JMAP submission or SMTP)" } else if kind == AcctType::Microsoft { "SMTP server" } else { "Outgoing mail (SMTP)" });
        self.field(&g, 0, name, "Server", &["smtp", "host"], Kind::Text, if acct.is_jmap() { "empty: JMAP submission" } else if kind == AcctType::Microsoft { "smtp.office365.com" } else { "smtp.example.com (empty: receive only)" });
        self.field(&g, 1, name, "Port", &["smtp", "port"], Kind::Port, "465 (TLS) or 587 (STARTTLS)");
        self.field(&g, 2, name, "Security", &["smtp", "security"], MAIL_SECURITY, "Remote servers require TLS or STARTTLS.");
        self.field(&g, 3, name, "User", &["smtp", "user"], Kind::Text, "the incoming mail user");
        self.field(&g, 4, name, "Sent copy", &["smtp", "save_sent"], Kind::Choice(&["auto", "client", "server"]), "Choose where sent messages are filed");
        if kind == AcctType::Microsoft {
            let g = self.section(&t, "Microsoft Graph");
            self.graph_server(&g, 0);
            let note = "After switching to Graph, sign in again to grant permission to send mail. A configured SMTP server can send messages that exceed the Graph size limit.";
            g.attach(&gtk::Label::builder().label(note).xalign(0.0).wrap(true).max_width_chars(60).css_classes(["dim"]).build(), 1, 1, 1, 1);
        }

        let g = self.section(&t, "Sign-in");
        match &acct.auth {
            _ if kind == AcctType::Gmail => {
                let form = GoogleForm::attach(self, &g, &cfg, &acct, signed_in);
                self.data.borrow_mut().google = Some(form);
            }
            thurn_core::config::Auth::Oauth2 { provider, .. } => {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                row.append(&gtk::Label::builder().label("Signs in with the provider's page (OAuth).").wrap(true).xalign(0.0).build());
                let b = gtk::Button::with_label(if signed_in { "Sign In Again…" } else { "Sign In…" });
                let w = Rc::downgrade(self);
                let a2 = acct.clone();
                b.connect_clicked(move |_| {
                    if let Some(s) = w.upgrade() {
                        if s.data.borrow().registration.as_ref().is_some_and(OAuthRegistration::changed) {
                            return s.say("Save the OAuth registration changes before signing in again.", true);
                        }
                        // Include the route selected on this page when requesting consent.
                        let mut a = s.on_disk_config().and_then(|c| c.accounts.into_iter().find(|x| x.name == a2.name)).unwrap_or_else(|| a2.clone());
                        if let Some(d) = s.fields.borrow().iter().find(|f| matches!(f.kind, Kind::GraphSend(_)))
                            .and_then(|f| f.widget.downcast_ref::<gtk::DropDown>())
                        {
                            a.graph = Some(thurn_core::config::GraphMail { send: d.selected() == 0, receive: a.receives_graph() });
                        }
                        s.sign_in(&a);
                    }
                });
                row.append(&b);
                g.attach(&row, 1, 0, 1, 1);
                let mut data = self.data.borrow_mut();
                data.registration = Some(OAuthRegistration::attach(&g, 1, *provider, Some(&data.values)));
            }
            thurn_core::config::Auth::Token { .. } => {
                self.field(&g, 0, name, "Token", &["auth", "token"], Kind::Secret, SECRET_HINT);
                self.field(&g, 1, name, "Or a command", &["auth", "token_cmd"], Kind::Text, "e.g. pass show mail/fastmail-token  (preferred)");
            }
            thurn_core::config::Auth::Password { .. } => {
                let label = if kind == AcctType::ICloud { "App-specific password" } else { "Password" };
                if kind == AcctType::ICloud {
                    let link = gtk::LinkButton::with_label(accounts::APPLE_ACCOUNT, "Manage app-specific passwords");
                    link.set_halign(gtk::Align::Start);
                    g.attach(&link, 1, 2, 1, 1);
                }
                self.field(&g, 0, name, label, &["auth", "password"], Kind::Secret, SECRET_HINT);
                self.field(&g, 1, name, "Or a command", &["auth", "password_cmd"], Kind::Text, "e.g. pass show mail/work  (preferred)");
            }
        }

        if acct.is_jmap() || acct.fastmail_server() {
            let button = gtk::Button::with_label("Change authentication…");
            let (weak, account) = (Rc::downgrade(self), acct.clone());
            button.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() { s.change_mail_auth(&account); }
            });
            g.attach(&button, 1, 4, 1, 1);
        }

        let t = self.tab("Identities");
        let g = self.section(&t, "Addresses you send from");
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.add_css_class("frame");
        let mut reveals = vec![];
        let mut arrows = vec![];
        let mut heads: Vec<gtk::Box> = vec![];
        // Edit and Remove act on the expanded identity.
        let initial = self.reveal_identity.take().or_else(|| (acct.identities.len() == 1).then_some(0));
        let open = Rc::new(std::cell::Cell::new(initial));
        let sigs = accounts::signature_names(&cfg);
        for (i, id) in acct.identities.iter().enumerate() {
            let i_s = i.to_string();
            let p = |k: &'static str| ["identity", i_s.as_str(), k];
            let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
            row.set_margin_top(6);
            row.set_margin_bottom(6);
            row.set_margin_start(8);
            row.set_margin_end(8);
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            let arrow = gtk::Label::new(Some(if initial == Some(i) { "▾" } else { "▸" }));
            head.append(&arrow);
            arrows.push(arrow);
            head.append(&gtk::Label::builder().label(&id.address).ellipsize(gtk::pango::EllipsizeMode::Middle).xalign(0.0).css_classes(["account"]).build());
            head.append(&gtk::Label::builder().label(id.name.as_deref().unwrap_or("")).ellipsize(gtk::pango::EllipsizeMode::End).xalign(0.0).hexpand(true).build());
            let sig = id.use_signature.as_deref().filter(|n| sigs.iter().any(|x| x == n)).unwrap_or("no signature");
            head.append(&gtk::Label::builder().label(sig).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["dim"]).build());
            row.append(&head);
            heads.push(head.clone());
            let grid = gtk::Grid::builder().row_spacing(6).column_spacing(10).margin_top(6).build();
            self.field(&grid, 0, name, "Address", &p("address"), Kind::Text, "me@example.com or *@alias.example");
            self.field(&grid, 1, name, "Name", &p("name"), Kind::Text, "shown as the sender");
            self.field(&grid, 2, name, "Signature", &p("use_signature"), Kind::Signature, "General → Signatures");
            self.field(&grid, 8, name, "Calendar", &p("calendar"), Kind::Calendar, "Default calendar for invitations sent to this address");
            self.field(&grid, 3, name, "Sign", &p("sign"), Kind::Check, "sign new messages");
            self.field(&grid, 4, name, "Encrypt", &p("encrypt"), Kind::Choice(&["never", "always", "when-possible"]), "new messages");
            self.field(&grid, 5, name, "Using", &p("crypto"), Kind::Choice(&["pgp", "smime"]), "OpenPGP or S/MIME");
            self.field(&grid, 6, name, "OpenPGP key", &p("pgp_key"), Kind::Text, "Fingerprint (defaults to the key for this address)");
            self.field(&grid, 7, name, "S/MIME cert", &p("smime_key"), Kind::Text, "Fingerprint (defaults to lookup by address)");
            let rev = gtk::Revealer::builder().child(&grid).reveal_child(initial == Some(i)).build();
            row.append(&rev);
            reveals.push(rev);
            list.append(&row);
            if let Some(r) = list.last_child().and_downcast::<gtk::ListBoxRow>() {
                r.set_activatable(false);
            }
        }
        let show: Rc<dyn Fn(Option<usize>)> = {
            let (r2, a2, o2) = (reveals.clone(), arrows.clone(), open.clone());
            Rc::new(move |at: Option<usize>| {
                o2.set(at);
                for (i, (r, a)) in r2.iter().zip(&a2).enumerate() {
                    r.set_reveal_child(at == Some(i));
                    a.set_text(if at == Some(i) { "▾" } else { "▸" });
                }
            })
        };
        for (i, h) in heads.iter().enumerate() {
            let click = gtk::GestureClick::new();
            let (sh, o2) = (show.clone(), open.clone());
            click.connect_released(move |_, _, _, _| sh(if o2.get() == Some(i) { None } else { Some(i) }));
            h.add_controller(click);
            h.set_cursor_from_name(Some("pointer"));
        }
        g.attach(&list, 0, 0, 2, 1);
        list.set_hexpand(true);
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let plus = gtk::Button::from_icon_name("list-add-symbolic");
        plus.set_tooltip_text(Some("Add an identity"));
        let minus = gtk::Button::from_icon_name("list-remove-symbolic");
        minus.set_tooltip_text(Some("Remove the selected identity"));
        let edit = gtk::Button::with_label("Edit");
        edit.set_tooltip_text(Some("Show or hide the selected identity's settings"));
        bar.append(&plus);
        bar.append(&minus);
        bar.append(&edit);
        g.attach(&bar, 0, 1, 2, 1);
        let (w, n2) = (Rc::downgrade(self), name.to_string());
        plus.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                if s.dirty() { return s.say("Save or revert your changes before adding an identity.", true); }
                s.add_identity_dialog(&n2);
            }
        });
        let (w, n2, o2, count) = (Rc::downgrade(self), name.to_string(), open.clone(), acct.identities.len());
        minus.connect_clicked(move |_| {
            let Some(s) = w.upgrade() else { return };
            let Some(i) = o2.get() else {
                return s.say("open the identity to remove (click it)", false);
            };
            if count < 2 {
                return s.say("an account needs at least one identity", true);
            }
            if s.dirty() { return s.say("Save or revert your changes before removing an identity.", true); }
            match accounts::remove_identity(&s.config_file(), &n2, i) {
                Ok(_) => {
                    s.show_account(&n2);
                    s.saved();
                }
                Err(e) => s.say(&format!("{e:#}"), true),
            }
        });
        let (o2, sh, n) = (open.clone(), show.clone(), acct.identities.len());
        edit.set_tooltip_text(Some("Open or close the identity's settings"));
        edit.connect_clicked(move |_| {
            sh(match o2.get() {
                Some(_) => None,
                None => (n > 0).then_some(0),
            })
        });

        let t = self.tab("Folders");
        t.append(
            &gtk::Label::builder()
                .label("Remote Folders")
                .xalign(0.0)
                .wrap(true)
                .css_classes(["dim"])
                .build(),
        );
        let g = self.section(&t, "");
        let now = |role: &str| {
            self.gui
                .upgrade()
                .and_then(|gui| gui.store.special_folder(name, role).ok().flatten())
                .map(|(_, n)| format!("now {n}"))
                .unwrap_or_else(|| "none found".into())
        };
        for (i, (label, role)) in
            [("Inbox", "inbox"), ("Drafts", "drafts"), ("Sent", "sent"), ("Spam", "junk"), ("Trash", "trash"), ("Archive", "archive")].into_iter().enumerate()
        {
            self.field(&g, i as i32, name, label, &["folders", role], Kind::Folder, &now(role));
        }

        let t = self.tab("Services");
        let microsoft = kind == AcctType::Microsoft;
        // The Servers tab holds the switches for Google services. They share its sign-in.
        let google_service = |g: &gtk::Grid, on: bool| {
            let text = if on { "On. Uses OAuth. Change this under Sign-in on the Servers tab." }
                else { "Off. To turn this on, tick it under Use OAuth for on the Servers tab." };
            Self::account_detail(g, 0, "Use", text);
        };
        let access = accounts::GoogleAccess::of(&acct);
        if google_password {
            google_service(&self.section(&t, "Google contacts"), false);
        } else if acct.jmap_contacts() {
            let g = self.section(&t, "JMAP contacts");
            self.field(&g, 0, name, "Use", &["dav", "enabled"], Kind::CheckOn, "address books");
        } else if microsoft {
            let g = self.section(&t, "Microsoft 365 contacts");
            self.field(&g, 0, name, "Use", &["dav", "enabled"], if acct.dav.is_some() { Kind::CheckOn } else { Kind::Check }, "contacts");
            self.graph_server(&g, 1);
            g.attach(&gtk::Label::builder().label("Then sign in again (Servers tab).").xalign(0.0).css_classes(["dim"]).build(), 1, 2, 1, 1);
        } else {
            let g = self.section(&t, "Contacts on the server (CardDAV)");
            if kind == AcctType::Gmail {
                google_service(&g, access.contacts);
                // Reuse the mail account credentials for Google DAV.
                self.field(&g, 1, name, "Server", &["dav", "url"], Kind::Text, "automatic (Google)");
            } else {
                self.field(&g, 0, name, "Use", &["dav", "enabled"], if acct.dav.is_some() { Kind::CheckOn } else { Kind::Check }, "address books");
                self.field(&g, 1, name, "Server", &["dav", "url"], Kind::Text, "base URL, e.g. https://cloud.example.org/ (off when empty)");
                self.field(&g, 2, name, "User", &["dav", "user"], Kind::Text, "mail user");
                self.field(&g, 3, name, "App password", &["dav", "password"], Kind::Secret, "mail password");
                self.field(&g, 4, name, "Or a command", &["dav", "password_cmd"], Kind::Text, "pass show dav");
            }
            self.field(&g, 5, name, "Allowed origins", &["dav", "allowed_origins"], Kind::List, "Additional trusted origins, comma separated");
        }

        let g = self.section(&t, if acct.jmap_calendars() { "JMAP calendars (experimental)" } else if microsoft { "Microsoft 365 calendars" } else { "Calendars on the server (CalDAV)" });
        if google_password {
            google_service(&g, false);
        } else if acct.jmap_calendars() {
            self.field(&g, 0, name, "Use", &["cal", "enabled"], Kind::CheckOn, "calendars");
        } else if microsoft {
            self.field(&g, 0, name, "Use", &["cal", "enabled"], if acct.cal.is_some() { Kind::CheckOn } else { Kind::Check }, "calendars");
            self.graph_server(&g, 1);
            g.attach(&gtk::Label::builder().label("Then sign in again (Servers tab).").xalign(0.0).css_classes(["dim"]).build(), 1, 2, 1, 1);
        } else {
            if kind == AcctType::Gmail {
                google_service(&g, access.calendar);
                // Reuse the mail account credentials for Google DAV.
                self.field(&g, 1, name, "Server", &["cal", "url"], Kind::Text, "automatic (Google)");
            } else {
                self.field(&g, 0, name, "Use", &["cal", "enabled"], if acct.cal.is_some() { Kind::CheckOn } else { Kind::Check }, "calendars");
                self.field(&g, 1, name, "Server", &["cal", "url"], Kind::Text, "base URL, e.g. https://cloud.example.org/ (off when empty)");
                self.field(&g, 2, name, "User", &["cal", "user"], Kind::Text, "mail user");
                self.field(&g, 3, name, "App password", &["cal", "password"], Kind::Secret, "mail password");
                self.field(&g, 4, name, "Or a command", &["cal", "password_cmd"], Kind::Text, "pass show dav");
            }
            self.field(&g, 5, name, "Allowed origins", &["cal", "allowed_origins"], Kind::List, "Additional trusted origins, comma separated");
        }

        if kind == AcctType::Gmail {
            google_service(&self.section(&t, "Google Tasks"), access.tasks);
        } else {
            let tasks = self.section(&t, "Tasks");
            self.field(&tasks, 0, name, "Use", &["tasks_enabled"], if acct.tasks_enabled() { Kind::CheckOn } else { Kind::Check }, "tasks");
            let note = if microsoft { "Microsoft To Do · Save and sign in again to grant Tasks access." }
                else if acct.fastmail_server() { "CalDAV tasks · Save and sign in again or enter a separate app password." }
                else if acct.is_jmap() && (acct.jmap_calendars() || acct.cal.is_none()) { "Requires JMAP Tasks support on the server." }
                else { "Uses the CalDAV connection above. Upgraded Apple Reminders are separate." };
            Self::account_detail(&tasks, 1, "Service", note);
            if acct.fastmail_server() && acct.jmap_calendars() {
                self.field(&tasks, 2, name, "App password", &["cal", "password"], Kind::Secret, "Optional CalDAV password");
            }
        }
        if !google_password && !acct.jmap_calendars() {
            self.field(&g, 6, name, "Invitations from", &["cal", "mail_accounts"], Kind::MailAccounts, "");
        }

        if !acct.mail_archived {
            self.sync_form.replace(Some(sync::SyncForm::new(self, &acct)));
        }

        let t = self.tab("Advanced");
        let trust = self.section(&t, "Sender authentication");
        self.field(&trust, 0, name, "Trusted server", &["trusted_auth"], Kind::Text, "Automatic for Fastmail, Microsoft 365 and Gmail");
        Self::account_detail(&trust, 1, "", "Only trust a server that removes incoming authentication results for its own name.");
        let storage = self.section(&t, "Local storage");
        Self::account_id_row(&storage, 8, name);
        if !acct.mail_archived && let Some(gui) = self.gui.upgrade() {
            // Display the active path until the move has completed.
            let default = gui.paths.mail();
            let configured = acct.mail_dir.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .map(thurn_core::expand_home).unwrap_or_else(|| default.clone());
            let own = acct.maildir_leaf();
            let active = gui.cfg().accounts.iter().any(|a| a.name == name);
            let current = if active { gui.store.root(name) } else { configured.clone() };
            let path = self.maildir_name_row(&storage, name, current.join(&own), active && current == configured);
            if current != configured {
                Self::account_detail(&storage, 3, "Pending location", &configured.join(&own).to_string_lossy());
            }
            self.field(&storage, 4, name, "Parent folder", &["mail_dir"], Kind::Dir, &format!("Default: {}", default.display()));
            let parent = storage.child_at(1, 4).unwrap().first_child().and_downcast::<gtk::Entry>().unwrap();
            let hint = Self::account_detail(&storage, 5, "", "");
            let update = move |entry: &gtk::Entry, path: &gtk::Label| {
                let text = entry.text();
                let parent = if text.trim().is_empty() { default.clone() } else { thurn_core::expand_home(text.trim()) };
                let current = std::path::PathBuf::from(path.text().as_str());
                let target = parent.join(current.file_name().unwrap_or_default());
                if target == current {
                    hint.set_text("Changing the parent folder moves this account’s mail when you save.");
                } else {
                    hint.set_text(&format!("Save moves this account’s mail to {}. Large moves can take a while.", target.display()));
                }
            };
            update(&parent, &path);
            let (weak, change) = (path.downgrade(), update.clone());
            parent.connect_changed(move |e| { if let Some(p) = weak.upgrade() { change(e, &p); } });
            let weak = parent.downgrade();
            path.connect_label_notify(move |p| { if let Some(e) = weak.upgrade() { update(&e, p); } });
            if acct.mail_enabled {
                self.archive_row(&storage, name, active && current == configured);
            }
        }

        // Expose unrepresented config keys in the advanced settings.
        let shown: Vec<Vec<String>> = self.fields.borrow().iter().map(|f| f.path.clone()).collect();
        let rest: Vec<(Vec<String>, Kind)> = self.data.borrow().values.leaves()
            .into_iter()
            .filter(|(p, _)| !google_password || !matches!(p[0].as_str(), "cal" | "dav"))
            .filter(|(p, _)| kind != AcctType::Gmail || !GoogleForm::manages(p))
            .filter(|(p, _)| !matches!(acct.auth, thurn_core::config::Auth::Oauth2 { .. }) || !OAuthRegistration::manages(p))
            // Skip fields already managed by the identity editor or account type selector.
            .filter(|(p, _)| !matches!(p[0].as_str(), "mail_archived" | "maildir_name") && !(acct.mail_archived && matches!(p[0].as_str(), "mail_enabled" | "mail_dir")))
            .filter(|(p, _)| p[0] != "id" && p[0] != "name" && p[0] != "identity" && p[0] != "sync" && p.as_slice() != ["dav", "jmap"] && p.as_slice() != ["cal", "jmap"] && !shown.contains(p) && !(p[0] == "auth" && matches!(p.get(1).map(String::as_str), Some("method" | "provider"))))
            .map(|(p, k)| {
                let kind = match k {
                    accounts::Leaf::Bool => Kind::Check,
                    accounts::Leaf::Int => Kind::Int,
                    accounts::Leaf::Float => Kind::Number,
                    accounts::Leaf::List => Kind::List,
                    accounts::Leaf::Str => Kind::Text,
                };
                (p, kind)
            })
            .collect();
        if !rest.is_empty() {
            let g = self.section(&t, "Other settings in config.toml");
            for (i, (p, kind)) in rest.iter().enumerate() {
                let refs: Vec<&str> = p.iter().map(String::as_str).collect();
                let label = p.join(".");
                self.field(&g, i as i32, name, &label, &refs, *kind, "");
            }
        }
        self.restore_tab();
        self.say("", false);
    }

    fn save(self: &Rc<Self>) {
        if self.data.borrow().storage.is_some() { return self.storage_action(false); }
        if self.rule_dirty() {
            let button = self.guard.rule_save.borrow().clone();
            if let Some(button) = button { button.emit_clicked(); }
            if self.rule_dirty() { return; }
        }
        let Some(name) = self.account.borrow().clone() else { return };
        let mut edits = match self.sync_form.borrow().as_ref().map(sync::SyncForm::edits).transpose() {
            Ok(edits) => edits.unwrap_or_default(),
            Err(e) => return self.say(&e.to_string(), true),
        };
        if let Some(registration) = &self.data.borrow().registration
            && let Err(e) = registration.append_edits(&mut edits)
        {
            return self.say(&e.to_string(), true);
        }
        if let Some(google) = &self.data.borrow().google
            && let Err(e) = google.append_edits(&mut edits)
        {
            return self.say(&e.to_string(), true);
        }
        let mut credential_changed = self.data.borrow().registration.as_ref().is_some_and(OAuthRegistration::changed)
            || self.data.borrow().google.as_ref().is_some_and(GoogleForm::registration_changed);
        let mut passwords = Vec::new();
        // Save an explicit calendar password before replacing a legacy shared DAV entry.
        self.fields.borrow_mut().sort_by_key(|f| f.path != ["cal", "password"]);
        for f in self.fields.borrow().iter() {
            let now: Option<Value> = match f.kind {
                Kind::UndoDelay(initial) => {
                    let i = f.widget.downcast_ref::<gtk::DropDown>().unwrap().selected() as usize;
                    UNDO_SECONDS.get(i).filter(|&&n| n != initial).map(|&n| Value::Int(n as i64))
                }
                Kind::Notifications(initial) => {
                    let mode = f.widget.downcast_ref::<gtk::DropDown>().unwrap().selected();
                    if mode == initial { continue; }
                    edits.push((vec!["view".into(), "vip_only".into()], Value::Bool(mode == 1)));
                    Some(Value::Bool(mode != 2))
                }
                Kind::Seconds(original) => {
                    let spin = f.widget.downcast_ref::<gtk::SpinButton>().unwrap();
                    spin.update();
                    let seconds = spin.value_as_int();
                    (seconds != i32::from(original)).then_some(Value::Int(seconds.into()))
                }
                Kind::Dir => {
                    let t = f.widget.first_child().and_downcast::<gtk::Entry>().map(|e| e.text().trim().to_string()).unwrap_or_default();
                    if Some(&t) == f.original.as_ref() || (t.is_empty() && f.original.is_none()) {
                        None
                    } else if t.is_empty() {
                        Some(Value::Remove)
                    } else {
                        let p = thurn_core::expand_home(&t);
                        if !p.is_absolute() {
                            self.say(&format!("{}: give the whole path (like /mnt/data/mail or ~/mail)", f.path.join(".")), true);
                            return;
                        }
                        if let Err(e) = std::fs::create_dir_all(&p) {
                            self.say(&format!("{}: {e}", p.display()), true);
                            return;
                        }
                        Some(Value::Str(t))
                    }
                }
                Kind::Text | Kind::Port | Kind::List | Kind::Number | Kind::Int => {
                    let t = f.widget.downcast_ref::<gtk::Entry>().map(|e| e.text().trim().to_string()).unwrap_or_default();
                    if Some(&t) == f.original.as_ref() || (t.is_empty() && f.original.is_none()) {
                        None
                    } else if t.is_empty() {
                        Some(Value::Remove)
                    } else {
                        match f.kind {
                            Kind::Port => match t.parse::<i64>() {
                                Ok(n @ 1..=65535) => Some(Value::Int(n)),
                                _ => {
                                    self.say(&format!("{} · Enter a port between 1 and 65535.", f.label), true);
                                    return;
                                }
                            },
                            Kind::Number => match t.replace(',', ".").parse::<f64>() {
                                Ok(n) if n >= 0.0 => Some(Value::Float(n)),
                                _ => {
                                    self.say(&format!("{}: not a number", f.path.join(".")), true);
                                    return;
                                }
                            },
                            Kind::Int if f.path == ["filters", "batch_messages"] && t.parse::<std::num::NonZeroU32>().is_err() => {
                                return self.say("Enter at least 1 message per scan.", true);
                            }
                            Kind::Int => match t.parse::<i64>() {
                                Ok(n) => Some(Value::Int(n)),
                                Err(_) => {
                                    self.say(&format!("{}: not a whole number", f.path.join(".")), true);
                                    return;
                                }
                            },
                            Kind::List => Some(Value::List(t.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())),
                            _ => Some(Value::Str(t)),
                        }
                    }
                }
                Kind::Color => {
                    let pick = f.widget.first_child().and_downcast::<gtk::ColorDialogButton>();
                    let auto = f.widget.last_child().and_downcast::<gtk::CheckButton>().is_some_and(|c| c.is_active());
                    let hex = pick.map(|p| {
                        let c = p.rgba();
                        format!("#{:02x}{:02x}{:02x}", (c.red() * 255.0).round() as u8, (c.green() * 255.0).round() as u8, (c.blue() * 255.0).round() as u8)
                    });
                    match (auto, &f.original) {
                        (true, Some(_)) => Some(Value::Remove),
                        (true, None) => None,
                        (false, o) if o.as_deref().map(str::to_ascii_lowercase) == hex => None,
                        (false, _) => hex.map(Value::Str),
                    }
                }
                Kind::MailAccounts => {
                    let mut selected: Vec<_> = f.sources.iter().filter(|c| c.is_active()).map(|c| c.widget_name().to_string()).collect();
                    let mut prior: Vec<_> = f.original.iter().flat_map(|s| s.split(", ")).filter(|s| !s.is_empty()).map(str::to_owned).collect();
                    prior.sort();
                    selected.sort();
                    (prior != selected).then_some(Value::List(selected))
                }
                Kind::Folder | Kind::Signature | Kind::Calendar | Kind::Destination(_) | Kind::OAuthAccount => {
                    let i = f.widget.downcast_ref::<gtk::DropDown>().map(|d| d.selected() as usize).unwrap_or(0);
                    let v = i.checked_sub(1).and_then(|i| f.options.get(i)).cloned();
                    match (&v, &f.original) {
                        (a, b) if a == b => None,
                        (None, Some(_)) => Some(Value::Remove),
                        (Some(n), _) => Some(Value::Str(n.clone())),
                        _ => None,
                    }
                }
                Kind::Secret => {
                    let t = f.widget.downcast_ref::<gtk::PasswordEntry>().map(|e| e.text().to_string()).unwrap_or_default();
                    if t.is_empty() || !f.widget.get_sensitive() {
                        None
                    } else {
                        // Verify the keyring copy by reading it back before removing the config value.
                        let kind = secret_kind(&f.path.iter().map(String::as_str).collect::<Vec<_>>());
                        passwords.push((kind, t));
                        credential_changed = true;
                        f.original.is_some().then_some(Value::Remove)
                    }
                }
                Kind::Check => {
                    let on = f.widget.downcast_ref::<gtk::CheckButton>().is_some_and(|c| c.is_active());
                    (on != (f.original.as_deref() == Some("true"))).then_some(Value::Bool(on))
                }
                Kind::GraphSend(initial) => {
                    let graph = f.widget.downcast_ref::<gtk::DropDown>().unwrap().selected() == 0;
                    let has_smtp = self.fields.borrow().iter().find(|f| f.path == ["smtp", "host"])
                        .and_then(|f| f.widget.downcast_ref::<gtk::Entry>()).is_some_and(|e| !e.text().trim().is_empty());
                    if !graph && !has_smtp {
                        return self.say("Enter an SMTP server to send via SMTP.", true);
                    }
                    let implicit_graph = initial && f.original.as_deref() != Some("true");
                    (graph != initial || (implicit_graph && has_smtp)).then_some(Value::Bool(graph))
                }
                Kind::FilterToggle => {
                    let on = f.widget.downcast_ref::<gtk::CheckButton>().is_some_and(|c| c.is_active());
                    (on != (f.original.as_deref() != Some("off"))).then(|| Value::Str(if on { "auto" } else { "off" }.into()))
                }
                Kind::CheckOn => {
                    let on = f.widget.downcast_ref::<gtk::CheckButton>().is_some_and(|c| c.is_active());
                    (on != (f.original.as_deref() != Some("false"))).then_some(Value::Bool(on))
                }
                Kind::Choice(opts) | Kind::LabeledChoice(opts, _) => {
                    let i = f.widget.downcast_ref::<gtk::DropDown>().map(|d| d.selected() as usize).unwrap_or(0);
                    let initial = choice_index(opts, f.original.as_deref());
                    opts.get(i).filter(|_| i != initial).map(|v| Value::Str((*v).to_string()))
                }
            };
            if let Some(v) = now {
                edits.push((f.path.clone(), v));
            }
        }
        let sharing = self.data.borrow().sharing.as_ref().and_then(|form| form.change());
        let Some(gui) = self.gui.upgrade() else { return };
        let other_saved = if name.is_empty() {
            match self.save_signature() {
                Ok(saved) => saved,
                Err(e) => return self.say(&format!("Not saved: {e:#}"), true),
            }
        } else {
            false
        };
        if edits.is_empty() {
            if (sharing.is_some() || !passwords.is_empty())
                && let Err(e) = accounts::update_settings(&gui.paths, &name, &[], sharing.as_ref(), &passwords) {
                return self.say(&format!("Not saved: {e:#}"), true);
            }
            let other_saved = self.save_appearance() || other_saved || sharing.is_some();
            if credential_changed {
                self.fill_list(Some(&name));
                self.reconnect();
            } else if other_saved {
                self.saved();
            } else {
                self.say("nothing changed", false);
            }
            if !credential_changed { self.show_account(&name); }
            self.finish_save();
            return;
        }
        if let Some((_, value)) = edits.iter().find(|(path, _)| path == &["mail_dir"]) {
            if let Some(g) = self.gui.upgrade() {
                self.archives.clear();
                let parent = match value {
                    Value::Str(path) => thurn_core::expand_home(path),
                    _ => g.paths.mail(),
                };
                self.guard.saving_location.set(true);
                g.change_storage(move |paths| {
                    thurn_core::store::Store::check_maildir_parent(paths, &name, &parent)?;
                    let refs: Vec<(Vec<&str>, Value)> = edits.iter().map(|(p, v)| (p.iter().map(String::as_str).collect(), v.clone())).collect();
                    accounts::update_settings(paths, &name, &refs, sharing.as_ref(), &passwords).map(|_| None)
                });
            }
            return;
        }
        let refs: Vec<(Vec<&str>, Value)> = edits.iter().map(|(p, v)| (p.iter().map(String::as_str).collect(), v.clone())).collect();
        match accounts::update_settings(&gui.paths, &name, &refs, sharing.as_ref(), &passwords) {
            Ok(cfg) => {
                self.save_appearance();
                self.fill_list(Some(&name));
                self.archives.clear();
                self.say_applied();
                if let Some(g) = self.gui.upgrade() { g.apply_settings(cfg, credential_changed); }
                self.finish_save();
            }
            Err(e) => self.say(&format!("Not saved: {e:#}"), true),
        }
    }

    fn rules_tab(self: &Rc<Self>, cfg: &Config) {
        use thurn_core::config::Rule;
        let t = self.tab("Rules");
        let rules = Rc::new(cfg.rules.clone());
        let pane = gtk::Box::new(gtk::Orientation::Vertical, 10);
        let list = gtk::ListBox::new();
        list.add_css_class("frame");
        list.set_selection_mode(gtk::SelectionMode::Single);
        for r in &cfg.rules {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_start(8);
            row.set_margin_end(8);
            row.set_margin_top(4);
            row.set_margin_bottom(4);
            let name = gtk::Label::builder().label(&r.name).xalign(0.0).max_width_chars(20)
                .ellipsize(gtk::pango::EllipsizeMode::End).build();
            row.append(&gtk::Label::builder().label(if r.enabled() { "On" } else { "Off" }).width_chars(3).build());
            let summary = rules::describe(cfg, r);
            row.set_tooltip_text(Some(&format!("{} · {summary}", r.name)));
            if let Some(key) = &r.tag && let Some(tag) = cfg.tags.iter()
                .find(|t| t.name.eq_ignore_ascii_case(key) || t.keyword() == *key)
                && let Ok(color) = gtk::gdk::RGBA::parse(&tag.color) {
                let swatch = gtk::DrawingArea::builder().content_width(12).content_height(12).valign(gtk::Align::Center).build();
                swatch.set_draw_func(move |_, cr, w, h| {
                    cr.set_source_rgba(color.red().into(), color.green().into(), color.blue().into(), 1.0);
                    cr.arc(w as f64 / 2., h as f64 / 2., 5., 0., std::f64::consts::TAU);
                    let _ = cr.fill();
                });
                row.append(&swatch);
            }
            if !r.enabled() {
                name.add_css_class("dim");
            }
            row.append(&name);
            row.append(&gtk::Label::builder().label(&summary).xalign(0.0).hexpand(true).width_chars(10).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["dim"]).build());
            list.append(&row);
        }
        pane.append(&gtk::ScrolledWindow::builder().child(&list).min_content_height(110).max_content_height(180).propagate_natural_height(true).build());
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let button = |icon: &str, tip: &str| {
            let b = gtk::Button::from_icon_name(icon);
            b.set_tooltip_text(Some(tip));
            bar.append(&b);
            b
        };
        let plus = gtk::Button::with_label("New Rule");
        bar.append(&plus);
        let minus = button("list-remove-symbolic", "Delete the selected rule");
        let up = button("go-up-symbolic", "Earlier (rules run in order)");
        let down = button("go-down-symbolic", "Later");
        let examples = gtk::Button::with_label("Add Examples");
        examples.set_tooltip_text(Some("Add missing example rules, all turned off. Existing rules stay unchanged."));
        let weak = Rc::downgrade(self);
        examples.connect_clicked(move |_| {
            let Some(s) = weak.upgrade() else { return };
            if s.dirty() { return s.say("Save or revert your changes before adding examples.", true); }
            match accounts::add_rule_examples(&s.config_file()) {
                Ok(Some(first)) => {
                    s.reload_config();
                    s.rule_select.set(first);
                    s.show_account("");
                    s.say("Examples added. Review a rule, turn it on and save it to apply it to new mail.", false);
                }
                Ok(None) => s.say("All examples are already in the list.", false),
                Err(e) => s.say(&format!("Could not add examples: {e:#}"), true),
            }
        });
        bar.append(&examples);
        let duplicate = gtk::Button::with_label("Duplicate");
        bar.append(&duplicate);
        let run = gtk::Button::with_label("Run on Existing Mail…");
        run.set_tooltip_text(Some("Review matching inbox messages before applying this rule"));
        run.set_margin_start(12);
        bar.append(&run);
        pane.append(&crate::adaptive::toolbar(&bar, &[(&examples, ""), (&duplicate, ""), (&run, "")]));
        pane.append(&gtk::Label::builder().label("Rules run from top to bottom. Moving a message or stopping processing skips later rules. Examples start turned off.")
            .xalign(0.0).wrap(true).max_width_chars(60).css_classes(["dim"]).build());
        let g = gtk::Grid::builder().row_spacing(6).column_spacing(10).build();
        let name = gtk::Entry::builder().placeholder_text("Name").hexpand(true).build();
        let enabled = gtk::CheckButton::with_label("On");
        let accts: Vec<String> = std::iter::once("every account".to_string()).chain(cfg.accounts.iter().map(|a| a.name.clone())).collect();
        let refs: Vec<&str> = std::iter::once("every account").chain(cfg.accounts.iter().map(|a| a.label())).collect();
        let account = gtk::DropDown::from_strings(&refs);
        let when = gtk::Entry::builder().placeholder_text("from:github.com subject:\"[thurn]\"   (the search language)").hexpand(true).build();
        let try_btn = gtk::Button::with_label("Test");
        try_btn.set_tooltip_text(Some("Count matching inbox messages"));
        let tried = rules::Check::default();
        tried.note.set_xalign(0.);
        tried.note.set_wrap(true);
        tried.note.set_max_width_chars(46);
        tried.note.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        let check = tried.clone();
        when.connect_changed(move |_| check.clear());
        let check = tried.clone();
        account.connect_selected_notify(move |_| check.clear());
        let mark_read = gtk::CheckButton::with_label("Mark read");
        let flag = gtk::CheckButton::with_label("Flag");
        let tags: Vec<String> = cfg.tags.iter().map(|t| t.name.clone()).collect();
        let tag = gtk::Entry::builder().placeholder_text(if tags.is_empty() { "a tag".to_string() } else { tags.join(", ") }).build();
        let move_to = gtk::Entry::builder().placeholder_text("folder (its name, or last part)").hexpand(true).build();
        let trash = gtk::CheckButton::with_label("Move to Trash");
        let stop = gtk::CheckButton::with_label("Stop processing further rules for this message");
        let save = gtk::Button::with_label("Save Rule");
        save.add_css_class("suggested-action");
        let row = |g: &gtk::Grid, i: i32, label: &str, w: &gtk::Widget| {
            g.attach(&gtk::Label::builder().label(label).xalign(1.0).css_classes(["dim"]).build(), 0, i, 1, 1);
            g.attach(w, 1, i, 1, 1);
        };
        let hb = |ws: &[&gtk::Widget]| {
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            for w in ws {
                b.append(*w);
            }
            b.upcast::<gtk::Widget>()
        };
        row(&g, 0, "Name", &hb(&[name.upcast_ref(), enabled.upcast_ref()]));
        row(&g, 1, "New mail in", &account.clone().upcast());
        row(&g, 2, "Matching", &hb(&[when.upcast_ref(), try_btn.upcast_ref()]));
        row(&g, 3, "", tried.note.upcast_ref());
        row(&g, 4, "Then", &hb(&[mark_read.upcast_ref(), flag.upcast_ref()]));
        row(&g, 5, "Tag", &tag.clone().upcast());
        row(&g, 6, "Move to", &hb(&[move_to.upcast_ref(), trash.upcast_ref()]));
        row(&g, 7, "", &stop.clone().upcast());
        let foot = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        foot.set_halign(gtk::Align::End);
        foot.append(&save);
        g.attach(&foot, 0, 8, 2, 1);
        g.set_sensitive(false);
        pane.append(&g);
        t.append(&pane);
        let m2 = move_to.clone();
        trash.connect_toggled(move |c| m2.set_sensitive(!c.is_active()));

        let read = {
            let (name, enabled, account, when, mark_read, flag, tag, move_to, trash, stop, accts) =
                (name.clone(), enabled.clone(), account.clone(), when.clone(), mark_read.clone(), flag.clone(), tag.clone(), move_to.clone(), trash.clone(), stop.clone(), accts.clone());
            move || Rule {
                name: name.text().trim().to_string(),
                when: when.text().trim().to_string(),
                account: (account.selected() > 0).then(|| accts[account.selected() as usize].clone()),
                enabled: (!enabled.is_active()).then_some(false),
                move_to: Some(move_to.text().trim().to_string()).filter(|m| !m.is_empty() && !trash.is_active()),
                mark_read: mark_read.is_active(),
                flag: flag.is_active(),
                tag: Some(tag.text().trim().to_string()).filter(|t| !t.is_empty()),
                trash: trash.is_active(),
                stop: stop.is_active(),
            }
        };
        let (g2, tried2, focus) = (g.clone(), tried.clone(), name.clone());
        let fill = move |r: &Rule| {
            g2.set_sensitive(true);
            name.set_text(&r.name);
            enabled.set_active(r.enabled());
            account.set_selected(r.account.as_ref().and_then(|a| accts.iter().position(|x| x == a)).unwrap_or(0) as u32);
            when.set_text(&r.when);
            mark_read.set_active(r.mark_read);
            flag.set_active(r.flag);
            tag.set_text(r.tag.as_deref().unwrap_or(""));
            move_to.set_text(r.move_to.as_deref().unwrap_or(""));
            trash.set_active(r.trash);
            stop.set_active(r.stop);
            tried2.clear();
        };
        let baseline = Rc::new(RefCell::new(read()));
        let (saved, current) = (baseline.clone(), read.clone());
        self.guard.rule.replace(Some(Box::new(move || *saved.borrow() != current())));
        self.guard.rule_save.replace(Some(save.clone()));
        let (rs, show) = (rules.clone(), fill.clone());
        let (weak, current) = (Rc::downgrade(self), read.clone());
        let prev = std::cell::Cell::new(None);
        let restoring = std::cell::Cell::new(false);
        let controls = [minus.clone(), up.clone(), down.clone(), run.clone(), duplicate.clone()];
        for b in &controls { b.set_sensitive(false); }
        list.connect_row_selected(move |list, row| {
            if restoring.get() { return; }
            if let Some(s) = weak.upgrade() && s.rule_dirty() {
                restoring.set(true);
                list.select_row(prev.get().and_then(|i| list.row_at_index(i)).as_ref());
                restoring.set(false);
                return s.say("Save Rule or Revert before selecting another rule.", true);
            }
            prev.set(row.map(|r| r.index()));
            for b in &controls { b.set_sensitive(row.is_some()); }
            if let Some(row) = row {
                show(&rs[row.index() as usize]);
                baseline.replace(current());
            } else {
                g.set_sensitive(false);
            }
        });

        // Drafts have no list row until saved. Never put a placeholder search
        // into the config or let a failed edit leak into a later reorder.
        let (rs, l2) = (rules.clone(), list.clone());
        let weak = Rc::downgrade(self);
        let start = move |mut r: Rule| {
            if let Some(s) = weak.upgrade() && s.rule_dirty() { return s.say("Save Rule or Revert before creating a rule.", true); }
            l2.unselect_all();
            let base = r.name.clone();
            let mut n = 1;
            while rs.iter().any(|x| x.name == r.name) {
                n += 1;
                r.name = format!("{base} {n}");
            }
            r.enabled = Some(false);
            fill(&r);
            focus.grab_focus();
            focus.select_region(0, -1);
        };
        if let Some(draft) = self.rule_draft.take() {
            start(draft);
        } else if let Some(r) = list.row_at_index(self.rule_select.get() as i32) {
            list.select_row(Some(&r));
        }
        let (copy, selected, saved) = (start.clone(), list.downgrade(), rules.clone());
        duplicate.connect_clicked(move |_| {
            if let Some(row) = selected.upgrade().and_then(|l| l.selected_row()) {
                copy(saved[row.index() as usize].clone());
            }
        });
        plus.connect_clicked(move |_| start(Rule { name: "New rule".into(), ..Default::default() }));

        let w = Rc::downgrade(self);
        let write = move |updated: &[Rule], select: usize| {
            let Some(s) = w.upgrade() else { return };
            match accounts::set_rules(&s.config_file(), updated) {
                Ok(_) => {
                    s.reload_config();
                    s.rule_select.set(select);
                    // Rules save independently. Keep other General tabs and their edits.
                    if let Some(cfg) = s.on_disk_config() {
                        let active = s.page.current_page();
                        s.page.remove_page(Some(s.page.n_pages()-1));
                        s.rules_tab(&cfg);
                        if let Some(tab) = s.page.nth_page(None) { s.watch_inputs(&tab); }
                        s.page.set_current_page(active);
                        s.mark_changes();
                    }
                    s.say("Saved. Rules apply to new mail from the next sync.", false);
                }
                Err(e) => s.say(&format!("Not saved: {e:#}"), true),
            }
        };
        let (rs, l2, wr, rd, weak) = (rules.clone(), list.downgrade(), write.clone(), read.clone(), Rc::downgrade(self));
        save.connect_clicked(move |_| {
            let (Some(s), Some(list)) = (weak.upgrade(), l2.upgrade()) else { return };
            let r = rd();
            if r.name.is_empty() { return s.say("Enter a rule name.", true); }
            if r.when.is_empty() { return s.say("Enter a search in Matching.", true); }
            let mut updated = rs.as_ref().clone();
            let i = list.selected_row().map_or(updated.len(), |row| row.index() as usize);
            if i == updated.len() { updated.push(r); } else { updated[i] = r; }
            wr(&updated, i);
        });
        let (rs, l2, wr) = (rules.clone(), list.downgrade(), write.clone());
        let weak = Rc::downgrade(self);
        minus.connect_clicked(move |_| {
            let Some(row) = l2.upgrade().and_then(|l| l.selected_row()) else { return };
            let i = row.index() as usize;
            if let Some(s) = weak.upgrade() && s.rule_dirty() { return s.say("Save Rule or Revert before deleting a rule.", true); }
            let mut updated = rs.as_ref().clone();
            updated.remove(i);
            wr(&updated, i.saturating_sub(1));
        });
        for (b, delta) in [(up, -1i32), (down, 1)] {
            let (rs, l2, wr) = (rules.clone(), list.downgrade(), write.clone());
            let weak = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() && s.rule_dirty() { return s.say("Save Rule or Revert before reordering.", true); }
                let Some(row) = l2.upgrade().and_then(|l| l.selected_row()) else { return };
                let i = row.index();
                let j = i + delta;
                if j < 0 || j as usize >= rs.len() { return; }
                let mut updated = rs.as_ref().clone();
                updated.swap(i as usize, j as usize);
                wr(&updated, j as usize);
            });
        }
        let (weak, test) = (Rc::downgrade(self), tried.clone());
        try_btn.connect_clicked(move |_| {
            if let Some(s) = weak.upgrade() { test.start(&s, read(), false); }
        });
        let (weak, selected) = (Rc::downgrade(self), list.downgrade());
        run.connect_clicked(move |_| {
            let Some(s) = weak.upgrade() else { return };
            if let Some(row) = selected.upgrade().and_then(|l| l.selected_row()) {
                tried.start(&s, rules[row.index() as usize].clone(), true);
            }
        });
    }

    fn signatures_tab(self: &Rc<Self>, cfg: &Config) {
        let t = self.tab("Signatures");
        let pane = gtk::Box::new(gtk::Orientation::Vertical, 10);
        let left = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let list = gtk::ListBox::new();
        list.add_css_class("frame");
        list.set_selection_mode(gtk::SelectionMode::Single);
        for sig in &cfg.signatures {
            let l = gtk::Label::builder().label(&sig.name).xalign(0.0).margin_start(8).margin_end(8).margin_top(4).margin_bottom(4).build();
            list.append(&l);
        }
        left.append(&gtk::ScrolledWindow::builder().child(&list).min_content_height(110).max_content_height(160).propagate_natural_height(true).build());
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let plus = gtk::Button::with_label("Create Signature");
        if cfg.signatures.is_empty() {
            list.set_placeholder(Some(&gtk::Label::new(Some("No signatures yet"))));
        }
        let minus = gtk::Button::from_icon_name("list-remove-symbolic");
        minus.set_tooltip_text(Some("Delete the selected signature"));
        bar.append(&plus);
        bar.append(&minus);
        left.append(&bar);
        pane.append(&left);
        let right = gtk::Box::new(gtk::Orientation::Vertical, 6);
        right.set_hexpand(true);
        let name = gtk::Entry::builder().placeholder_text("Name").build();
        let rich = gtk::CheckButton::with_label("Rich text (formatting)");
        let ed = crate::richtext::RichEditor::new();
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        name.set_hexpand(true);
        top.append(&name);
        top.append(&rich);
        right.append(&top);
        let usage = gtk::Label::builder().xalign(0.0).wrap(true).max_width_chars(48).css_classes(["dim"]).build();
        right.append(&usage);
        right.append(&ed.bar);
        let frame = gtk::Frame::new(None);
        frame.set_child(Some(&gtk::ScrolledWindow::builder().child(&ed.view).min_content_height(180).vexpand(true).hexpand(true).build()));
        right.append(&frame);
        right.append(&gtk::Label::builder().label("Added below new text after a \"-- \" line. Each identity picks one (Identities tab).").xalign(0.0).wrap(true).css_classes(["dim"]).build());
        right.set_sensitive(false);
        pane.append(&right);
        t.append(&pane);
        let e2 = ed.clone();
        rich.connect_toggled(move |c| e2.set_rich(c.is_active()));
        // Save the current signature before switching the editor to another one.
        let names: Vec<String> = cfg.signatures.iter().map(|x| x.name.clone()).collect();
        let sigs = cfg.signatures.clone();
        let (w, r2) = (Rc::downgrade(self), right.clone());
        let previous = std::cell::Cell::new(None);
        list.connect_row_selected(move |list, row| {
            let Some(s) = w.upgrade() else { return };
            let index = row.map(|r| r.index());
            if index == previous.get() { return; }
            match s.save_signature() {
                Ok(true) => s.reload_config(),
                Ok(false) => {}
                Err(e) => {
                    if let Some(i) = previous.get() { list.select_row(list.row_at_index(i).as_ref()); }
                    return s.say(&format!("Not saved: {e:#}"), true);
                }
            }
            previous.set(index);
            // An earlier switch may have saved edits to this signature.
            let cfg = s.on_disk_config();
            let sigs = cfg.as_ref().map_or(&sigs, |c| &c.signatures);
            let Some(sig) = row.and_then(|r| sigs.get(r.index() as usize)) else {
                r2.set_sensitive(false);
                *s.sig_edit.borrow_mut() = None;
                return;
            };
            r2.set_sensitive(true);
            let assigned: Vec<_> = cfg.iter().flat_map(|c| &c.accounts).flat_map(|a| &a.identities)
                .filter(|i| i.use_signature.as_ref() == Some(&sig.name)).map(|i| i.address.as_str()).collect();
            if assigned.is_empty() { usage.set_text("Choose this signature on an account’s Identities tab."); }
            else { usage.set_text(&format!("Used by {}", assigned.join(", "))); }
            name.set_text(&sig.name);
            let buf = ed.view.buffer();
            buf.set_text("");
            match &sig.html {
                Some(h) => {
                    ed.set_rich(true);
                    let mut at = buf.start_iter();
                    ed.insert_html(&mut at, h);
                }
                None => {
                    ed.set_rich(false);
                    ed.load_plain(&sig.text);
                }
            }
            rich.set_active(sig.html.is_some());
            *s.sig_edit.borrow_mut() = Some(SigEdit {
                name0: sig.name.clone(),
                text0: sig.text.clone(),
                html0: sig.html.clone(),
                html_loaded: ed.to_html(),
                name: name.clone(),
                rich: rich.clone(),
                ed: ed.clone(),
            });
        });
        let want = self.sig_select.borrow_mut().take();
        let at = want.and_then(|w| names.iter().position(|n| *n == w)).unwrap_or(0);
        if let Some(r) = list.row_at_index(at as i32) {
            list.select_row(Some(&r));
        }
        let w = Rc::downgrade(self);
        plus.connect_clicked(move |_| {
            let Some(s) = w.upgrade() else { return };
            if s.dirty() { return s.say("Save or revert your changes before adding a signature.", true); }
            if let Err(e) = s.save_signature() {
                return s.say(&format!("Not saved: {e:#}"), true);
            }
            match accounts::add_signature(&s.config_file()) {
                Ok((_, n)) => {
                    *s.sig_edit.borrow_mut() = None;
                    *s.sig_select.borrow_mut() = Some(n);
                    s.show_account("");
                    s.saved();
                }
                Err(e) => s.say(&format!("{e:#}"), true),
            }
        });
        let (w, l2, names2) = (Rc::downgrade(self), list.clone(), names);
        minus.connect_clicked(move |_| {
            let Some(s) = w.upgrade() else { return };
            if s.dirty() { return s.say("Save or revert your changes before deleting a signature.", true); }
            let Some(n) = l2.selected_row().and_then(|r| names2.get(r.index() as usize).cloned()) else {
                return s.say("select the signature to delete", false);
            };
            let ask = gtk::AlertDialog::builder()
                .message(format!("Delete the signature {n:?}?"))
                .detail("Identities using it will have no signature.")
                .buttons(["Cancel", "Delete"])
                .cancel_button(0)
                .default_button(0)
                .build();
            let w = Rc::downgrade(&s);
            ask.choose(Some(&s.window), gio::Cancellable::NONE, move |r| {
                let (Some(s), Ok(1)) = (w.upgrade(), r) else { return };
                *s.sig_edit.borrow_mut() = None;  // Skip saving the item being deleted.
                match accounts::remove_signature(&s.config_file(), &n) {
                    Ok(_) => {
                        s.show_account("");
                        s.saved();
                    }
                    Err(e) => s.say(&format!("{e:#}"), true),
                }
            });
        });
    }

    /// Return whether the editor changed the saved signature.
    fn save_signature(&self) -> anyhow::Result<bool> {
        let edit = self.sig_edit.borrow();
        let Some(e) = edit.as_ref() else { return Ok(false) };
        if !e.changed() { return Ok(false); }
        let name = e.name.text().trim().to_string();
        let text = e.ed.to_plain().trim_end().to_string();
        let html = e.rich.is_active().then(|| e.ed.to_html());
        let (old, file) = (e.name0.clone(), self.config_file());
        drop(edit);
        accounts::set_signature(&file, &old, &name, &text, html.as_deref())?;
        if let Some(e) = self.sig_edit.borrow_mut().as_mut() {
            e.name0 = name.clone();
            e.text0 = text;
            e.html_loaded = html.clone().unwrap_or_default();
            e.html0 = html;
        }
        *self.sig_select.borrow_mut() = Some(name);
        Ok(true)
    }

    fn saved(&self) {
        self.archives.clear();
        self.say("Settings applied.", false);
        self.reload_config();
    }

    fn reload_config(&self) {
        if let Some(g) = self.gui.upgrade() {
            glib::spawn_future_local(async move { g.reload_config().await });
        }
    }

    fn say_applied(&self) {
        let sign_in = self.data.borrow().google.as_ref().is_some_and(|g| g.needs_sign_in);
        self.say(if sign_in { "Settings applied. Sign in on the Servers tab to finish." } else { "Settings applied." }, false);
    }

    fn account_saved(&self, cfg: Config) {
        self.archives.clear();
        self.say("Settings applied.", false);
        if let Some(g) = self.gui.upgrade() { g.apply_settings(cfg, false); }
    }

    fn reconnect(&self) {
        let Some(g) = self.gui.upgrade() else { return };
        if g.store.removal_pending().unwrap_or(true) {
            g.change_storage(|paths| {
                thurn_core::store::verify::recover(paths)?;
                Ok(None)
            });
        } else if let Some(cfg) = self.on_disk_config() {
            g.apply_settings(cfg, true);
        }
    }

    fn retry_state(&self, stopped: bool) -> bool {
        let pending = stopped && self.gui.upgrade().is_some_and(|g| g.store.removal_pending().unwrap_or(true));
        for editor in &self.editors { editor.set_sensitive(!pending); }
        self.test.set_sensitive(!pending);
        self.retry.set_visible(stopped);
        self.retry.set_label(if pending { "Finish Removal" } else { "Retry Sync" });
        self.retry.set_tooltip_text(Some(if pending { "Finish removing the account before resuming sync" }
            else { "Try starting mail sync with the saved settings again" }));
        if pending { self.say("Account removal is unfinished. Sync is paused.", true); }
        pending
    }

    pub(super) fn applying(&self) {
        self.window.set_sensitive(false);
        self.retry.set_visible(false);
        self.say(if self.guard.saving_location.get() { "Moving local mail… Keep Thurn open until the move finishes." }
            else { "Applying mail settings…" }, false);
    }

    pub(super) fn applied(self: &Rc<Self>, result: anyhow::Result<()>, edit: anyhow::Result<Option<&'static str>>) {
        self.window.set_sensitive(true);
        let next = self.after_sign_out.take();
        let saved = edit.is_ok() && result.is_ok();
        if !saved { self.guard.after.take(); }
        // A sync restart may have been initiated elsewhere while editing.
        let location = self.guard.saving_location.replace(false);
        if edit.is_ok() && (location || !self.dirty()) {
            let key = self.account.borrow().clone();
            self.fill_list(key.as_deref());
        }
        if self.retry_state(result.is_err()) {
            if let Err(e) = result { self.say(&format!("Sync paused. {e:#}"), true); }
            return;
        }
        match result {
            Ok(()) => {
                match edit {
                    Ok(None) => match next {
                        Some(acct) => self.sign_in(&acct),
                        None => self.say_applied(),
                    },
                    Ok(Some(warning)) => self.say(warning, true),
                    Err(e) => self.say(&format!("Could not change storage: {e:#}"), true),
                }
            }
            Err(e) => self.say(&format!("Mail sync stopped. Check the settings and retry. {e:#}"), true),
        }
        if saved { self.finish_save(); }
    }

    fn show_dav(self: &Rc<Self>, d: &thurn_core::config::DavAccount) {
        let name = d.name.as_str();
        let t = self.tab("Account");
        let g = self.section(&t, d.kind.label());
        self.field(&g, -2, name, "Display name", &["display_name"], Kind::Text, "");
        Self::account_id_row(&g, -1, name);
        self.field(&g, 0, name, "Use", &["enabled"], Kind::CheckOn, if d.kind == thurn_core::config::DavKind::Carddav { "its address books" } else { "its calendars" });
        self.field(&g, 1, name, "Server", &["url"], Kind::Text, "https://dav.example.org/");
        self.field(&g, 2, name, "User", &["user"], Kind::Text, "");
        self.field(&g, 3, name, "App password", &["password"], Kind::Secret, SECRET_HINT);
        self.field(&g, 4, name, "Or a command", &["password_cmd"], Kind::Text, "e.g. pass show dav/home");
        if d.oauth_account.is_some() {
            self.field(&g, 5, name, "Google sign-in account", &["oauth_account"], Kind::OAuthAccount, "Account providing Google OAuth");
        }
        self.field(&g, 6, name, "Allowed origins", &["allowed_origins"], Kind::List, "Additional trusted origins, comma separated");
        if d.kind == thurn_core::config::DavKind::Caldav {
            // Restrict invitation filing to the selected mail accounts.
            self.field(&g, 7, name, "Invitations from", &["mail_accounts"], Kind::MailAccounts, "");
        }
        self.page.set_current_page(Some(0));
        self.say("", false);
    }

    fn test(self: &Rc<Self>) {
        if self.dirty() { return self.leave(|s| s.test()); }
        if self.data.borrow().storage.is_some() { return self.storage_action(true); }
        let (Some(name), Some(cfg), Some(g)) = (self.account.borrow().clone(), self.on_disk_config(), self.gui.upgrade()) else { return };
        if cfg.dav.iter().any(|d| d.name == name) {
            let Ok(acct) = cfg.pim_account(&name) else { return };
            self.say("testing… (saved settings)", false);
            let paths = g.paths.clone();
            let w = Rc::downgrade(self);
            crate::jobs::run("test-dav", move || {
                let r = thurn_core::send::block_on(async {
                    let (dav, kind) = match (&acct.dav, &acct.cal) {
                        (Some(d), _) => (d.clone(), thurn_net::dav::Kind::Contacts),
                        (_, Some(d)) => (d.clone(), thurn_net::dav::Kind::Calendars),
                        _ => anyhow::bail!("nothing to test"),
                    };
                    let c = thurn_core::addressbook::client_for(&acct, &paths, &dav, kind).await?;
                    let cols = c.collections(kind).await?;
                    Ok(format!("OK: {}", cols.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ")))
                });
                r.map_err(|e| format!("{e:#}"))
            }, move |result| {
                if let Some(s) = w.upgrade() {
                    match result { Ok(m) => s.say(&m, false), Err(e) => s.say(&e, true) }
                }
            });
            return;
        }
        let Some(acct) = cfg.accounts.iter().find(|a| a.name == name).cloned() else {
            return self.say("choose an account to test", false);
        };
        self.say("testing… (saved settings)", false);
        let paths = g.paths.clone();
        let w = Rc::downgrade(self);
        crate::jobs::run("test-mail", move || {
            let r = thurn_core::send::block_on(accounts::test(&acct, &paths));
            Ok(r.into_iter().map(|(what, r)| (what, r.map_err(|e| format!("{e:#}")))).collect::<Vec<_>>())
        }, move |result| {
            let Some(s) = w.upgrade() else { return };
            let results = match result { Ok(list) => list, Err(e) => return s.say(&e, true) };
            let ok = results.iter().all(|(_, r)| r.is_ok());
            let text: Vec<String> =
                results.iter().map(|(what, r)| format!("{what}: {}", r.as_ref().map(|_| "OK".to_string()).unwrap_or_else(|e| e.clone()))).collect();
            s.say(&text.join("   ·   "), !ok);
        });
    }

    fn sign_out(self: &Rc<Self>, acct: &Account, again: bool) {
        if self.dirty() { return self.say("Save or revert your changes before signing out.", true); }
        let Some(provider) = acct.oauth_provider() else { return };
        let extra = if again { " If you cancel the new sign-in, you’ll stay signed out." } else { "" };
        let ask = gtk::AlertDialog::builder()
            .message(format!("Sign out of {}?", acct.label()))
            .detail(format!("Your settings and local mail will stay on this device. Linked services will also sign out. {}{extra}",
                thurn_core::oauth::sign_out_notice(provider)))
            .buttons(["Cancel", if again { "Sign Out and Sign In Again" } else { "Sign Out" }])
            .cancel_button(0).default_button(0).build();
        let (weak, acct) = (Rc::downgrade(self), acct.clone());
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |answer| {
            if let Ok(1) = answer && let Some(s) = weak.upgrade() && let Some(g) = s.gui.upgrade()
                && !g.engine.applying.get() {
                let name = acct.name.clone();
                s.after_sign_out.replace(again.then_some(acct));
                g.change_storage(move |paths| accounts::credentials::sign_out(paths, &name));
            }
        });
    }

    fn permission_warning(&self, warning: &str) {
        gtk::AlertDialog::builder().message(warning).build().show(Some(&self.window));
    }

    fn sign_in(self: &Rc<Self>, acct: &Account) {
        let Some(g) = self.gui.upgrade() else { return };
        if self.dirty() { return self.say("Save or revert your changes before signing in.", true); }
        if thurn_core::oauth::requires_sign_out(acct, &g.paths) { return self.sign_out(acct, true); }
        let s = match thurn_core::oauth::begin(acct, false, self.on_disk_config().as_ref().unwrap_or(&g.cfg())) {
            Ok(s) => s,
            Err(e) => return self.say(&format!("{e:#}"), true),
        };
        thurn_core::oauth::open_browser(&s.url);
        let dlg = gtk::Window::builder().title("Sign In — thurn").transient_for(&self.window).modal(true).default_width(640).build();
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        b.set_margin_start(12);
        b.set_margin_end(12);
        b.set_margin_top(12);
        b.set_margin_bottom(12);
        let waiting = gtk::Label::builder().label(format!("Waiting for browser sign-in as {}…", acct.user()))
            .wrap(true).xalign(0.).css_classes(["heading"]).build();
        b.append(&waiting);
        b.append(&gtk::Label::builder().label("If the browser shows a different account, choose another account before approving access.")
            .xalign(0.).wrap(true).build());
        let url = gtk::Label::builder().label(&s.url).selectable(true).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).xalign(0.0).css_classes(["dim"]).build();
        b.append(&gtk::Expander::builder().label("Sign-in URL").child(&url).build());
        let msg = gtk::Label::builder().xalign(0.0).wrap(true).selectable(true).build();
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let cancel = gtk::Button::with_label("Cancel");
        let window = dlg.downgrade();
        cancel.connect_clicked(move |_| if let Some(d) = window.upgrade() { d.close(); });
        buttons.append(&cancel);
        let reopen = gtk::Button::with_label("Reopen Browser");
        let u = s.url.clone();
        reopen.connect_clicked(move |_| thurn_core::oauth::open_browser(&u));
        buttons.append(&reopen);
        let retry = gtk::Button::builder().label("Retry Sign-In").visible(false).build();
        let (weak, window, account) = (Rc::downgrade(self), dlg.downgrade(), acct.name.clone());
        retry.connect_clicked(move |_| {
            let Some(s) = weak.upgrade() else { return };
            if let Some(d) = window.upgrade() { d.close(); }
            if let Some(cfg) = s.on_disk_config() && let Ok(acct) = cfg.account(&account) { s.sign_in(acct); }
        });
        buttons.append(&retry);
        msg.connect_label_notify(move |label| {
            if !label.text().is_empty() { waiting.set_text("Sign-in failed"); }
            reopen.set_visible(label.text().is_empty());
            retry.set_visible(!label.text().is_empty());
        });
        let acct2 = acct.clone();
        let paths = g.paths.clone();
        let (w, acct_name) = (Rc::downgrade(self), acct.name.clone());
        wait_for_sign_in(&dlg, &msg, s.cancellation(), move ||
            thurn_core::oauth::finish(&acct2, &paths, s, None).map_err(|e| format!("{e:#}")),
            move |warning| if let Some(s) = w.upgrade() {
                s.fill_list(Some(&acct_name));
                s.reconnect();
                if let Some(warning) = warning { s.permission_warning(warning); }
                else { s.say("Signed in.", false); }
            });
        b.append(&msg);
        b.append(&buttons);
        dlg.set_child(Some(&b));
        dlg.present();
    }

    fn add_identity_dialog(self: &Rc<Self>, account: &str) {
        let dlg = gtk::Window::builder().title("Add Identity — thurn").transient_for(&self.window).modal(true).default_width(420).build();
        let grid = gtk::Grid::builder().row_spacing(6).column_spacing(10).margin_start(12).margin_end(12).margin_top(12).margin_bottom(12).build();
        let addr = gtk::Entry::builder().placeholder_text("me@example.com or *@alias.example").hexpand(true).build();
        let nm = gtk::Entry::builder().placeholder_text("Your Name").build();
        grid.attach(&gtk::Label::new(Some("Address")), 0, 0, 1, 1);
        grid.attach(&addr, 1, 0, 1, 1);
        grid.attach(&gtk::Label::new(Some("Name")), 0, 1, 1, 1);
        grid.attach(&nm, 1, 1, 1, 1);
        let ok = gtk::Button::with_label("Add");
        ok.add_css_class("suggested-action");
        grid.attach(&ok, 1, 2, 1, 1);
        dlg.set_child(Some(&grid));
        let (w, d2, account) = (Rc::downgrade(self), dlg.clone(), account.to_string());
        ok.connect_clicked(move |_| {
            let Some(s) = w.upgrade() else { return };
            match accounts::add_identity(&s.config_file(), &account, addr.text().trim(), Some(nm.text().trim())) {
                Ok(_) => {
                    d2.close();
                    s.show_account(&account);
                    s.saved();
                }
                Err(e) => s.say(&format!("{e:#}"), true),
            }
        });
        dlg.present();
    }

    fn change_mail_auth(self: &Rc<Self>, acct: &Account) {
        let mut choices = Vec::new();
        if acct.fastmail_server() { choices.push(("Sign in with Fastmail", "oauth2")); }
        if !acct.fastmail_server() || (!acct.is_jmap() && !acct.jmap_contacts() && !acct.jmap_calendars()) { choices.push(("Password or app password", "password")); }
        if acct.is_jmap() && acct.smtp.is_none() { choices.push(("API token", "token")); }
        let dialog = gtk::Window::builder().title("Change authentication").modal(true).transient_for(&self.window).default_width(460).build();
        let body = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8)
            .margin_top(12).margin_bottom(12).margin_start(12).margin_end(12).build();
        let labels: Vec<_> = choices.iter().map(|c| c.0).collect();
        let method = gtk::DropDown::from_strings(&labels);
        let credential = gtk::PasswordEntry::builder().show_peek_icon(true).build();
        let label = gtk::Label::builder().xalign(0.0).wrap(true).build();
        let message = gtk::Label::builder().xalign(0.0).wrap(true).build();
        let save = gtk::Button::with_label("Save");
        let grid = gtk::Grid::builder().column_spacing(8).row_spacing(6).build();
        let registration = acct.fastmail_server()
            .then(|| OAuthRegistration::attach(&grid, 0, Provider::Fastmail, Some(&self.data.borrow().values)));
        let grid_for_method = grid.clone();
        let update = {
            let (choices, label, credential) = (choices.clone(), label.clone(), credential.clone());
            move |method: &gtk::DropDown| {
                let auth = choices[method.selected() as usize].1;
                let oauth = auth == "oauth2";
                grid_for_method.set_visible(oauth);
                credential.set_visible(!oauth);
                label.set_text(match auth {
                    "oauth2" => "Sign in with Fastmail in your browser.",
                    "token" => "API token",
                    _ => "Password or app password",
                });
            }
        };
        update(&method);
        method.connect_selected_notify(update);
        body.append(&method);
        body.append(&label);
        body.append(&credential);
        body.append(&grid);
        body.append(&message);
        body.append(&save);
        dialog.set_child(Some(&body));
        let (w, name, d) = (Rc::downgrade(self), acct.name.clone(), dialog.clone());
        save.connect_clicked(move |_| {
            let Some(s) = w.upgrade() else { return };
            let auth = choices[method.selected() as usize].1;
            let value = if let Some(registration) = &registration && auth == "oauth2" {
                match registration.values() {
                    Ok([id, _]) => id.unwrap_or_default(),
                    Err(e) => return message.set_text(&e.to_string()),
                }
            } else {
                credential.text().to_string()
            };
            match accounts::change_mail_auth(&s.config_file(), &name, auth, &value) {
                Ok(cfg) => {
                    d.close();
                    s.show_account(&name);
                    s.account_saved(cfg.clone());
                    if auth == "oauth2" && let Ok(account) = cfg.account(&name) { s.sign_in(account); }
                }
                Err(e) => message.set_text(&format!("{e:#}")),
            }
        });
        dialog.present();
    }

    pub(super) fn add_dialog(self: &Rc<Self>) {
        self.setup(&self.window, SetupType::Choose);
    }

    fn setup(self: &Rc<Self>, parent: &impl IsA<gtk::Window>, initial: SetupType) {
        self.setup_for(parent, initial, None);
    }

    fn setup_for(self: &Rc<Self>, parent: &impl IsA<gtk::Window>, initial: SetupType, mail: Option<String>) {
        let dlg = gtk::Window::builder().title("Add Account — thurn").transient_for(parent).modal(true)
            .destroy_with_parent(true).default_width(610).default_height(600).build();
        crate::dialogs::dismiss_on_escape(&dlg);
        if !self.window.is_visible() {
            // A welcome action borrows the same editor without opening Settings underneath it.
            let weak = Rc::downgrade(self);
            dlg.connect_unmap(move |_| {
                if let Some(s) = weak.upgrade() && !s.window.is_visible() {
                    if let Some(g) = s.gui.upgrade() { g.windows.settings.take(); }
                    glib::idle_add_local_once(move || s.window.destroy());
                }
            });
        }
        let grid = gtk::Grid::builder().row_spacing(6).column_spacing(10).margin_start(12).margin_end(12).margin_top(12).margin_bottom(12).build();
        let email = gtk::Entry::builder().placeholder_text("me@example.com").hexpand(true).build();
        let name = gtk::Entry::builder().placeholder_text("Your Name").build();
        let display = gtk::Entry::builder().placeholder_text("Defaults to your email address").build();
        display.set_tooltip_text(Some("Shown in Thurn. Recipients see Your name instead."));
        let kind = gtk::SingleSelection::new(Some(gtk::StringList::new(&ACCOUNT_TYPES.map(|(label, _)| label))));
        let selected = {
            let kind = kind.downgrade();
            move || kind.upgrade().map_or(SetupType::Choose, |k| ACCOUNT_TYPES[k.selected() as usize].1)
        };
        let password = gtk::PasswordEntry::builder().show_peek_icon(true).placeholder_text("password or app password").build();
        let imap = gtk::Entry::builder().placeholder_text("imap.example.com").build();
        let smtp = gtk::Entry::builder().placeholder_text("smtp.example.com").build();
        let google_mode = gtk::DropDown::from_strings(&["Google sign-in", "App password (mail only)"]);
        let transport = gtk::DropDown::from_strings(&["JMAP", "IMAP"]);
        let fast_auth = gtk::DropDown::from_strings(&["Sign in with Fastmail", "API token"]);
        let generic_auth = gtk::DropDown::from_strings(&["Password", "API token"]);
        let jmap_url = gtk::Entry::builder().placeholder_text("https://mail.example.com").build();
        let carddav = gtk::Entry::builder().placeholder_text("Optional CardDAV base URL").build();
        let caldav = gtk::Entry::builder().placeholder_text("Optional CalDAV base URL").build();
        let outgoing = gtk::DropDown::from_strings(&["JMAP submission", "SMTP"]);
        let ms_receive = gtk::DropDown::from_strings(&["Graph", "IMAP"]);
        let ms_send = gtk::DropDown::from_strings(&MICROSOFT_SEND_ROUTES);
        let services = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let use_mail = gtk::CheckButton::with_label("Mail");
        let use_contacts = gtk::CheckButton::with_label("Contacts");
        let use_calendars = gtk::CheckButton::with_label("Calendars");
        let use_tasks = gtk::CheckButton::with_label("Tasks");
        let apple_contacts = gtk::CheckButton::with_label("Contacts");
        let apple_calendars = gtk::CheckButton::with_label("Calendars");
        let ms_contacts = gtk::CheckButton::with_label("Contacts");
        let ms_calendars = gtk::CheckButton::with_label("Calendars");
        ms_contacts.set_active(true);
        ms_calendars.set_active(true);
        use_mail.set_active(true);
        for check in [&use_mail, &use_contacts, &use_calendars, &ms_contacts, &ms_calendars, &apple_contacts, &apple_calendars, &use_tasks] { services.append(check); }
        let (sources, source_checks) = self.invitation_sources();
        let contacts_protocols = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let native_contacts = gtk::CheckButton::with_label("JMAP");
        let dav_contacts = gtk::CheckButton::with_label("CardDAV");
        dav_contacts.set_group(Some(&native_contacts));
        native_contacts.set_active(true);
        let enable_contacts = gtk::CheckButton::with_label("Enable contacts");
        for button in [&native_contacts, &dav_contacts, &enable_contacts] { contacts_protocols.append(button); }
        enable_contacts.set_active(true);
        let calendar_protocols = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let dav_cal = gtk::CheckButton::with_label("CalDAV");
        let native_cal = gtk::CheckButton::with_label("JMAP (experimental)");
        native_cal.set_group(Some(&dav_cal));
        native_cal.set_tooltip_text(Some("Sync and edit events on servers that support JMAP Calendars."));
        dav_cal.set_active(true);
        let enable_calendars = gtk::CheckButton::with_label("Enable calendars");
        for button in [&dav_cal, &native_cal, &enable_calendars] { calendar_protocols.append(button); }
        enable_calendars.set_active(true);
        let contacts_row = gtk::Box::new(gtk::Orientation::Vertical, 0);
        contacts_row.append(&contacts_protocols);
        contacts_row.append(&carddav);
        let calendars_row = gtk::Box::new(gtk::Orientation::Vertical, 0);
        calendars_row.append(&calendar_protocols);
        calendars_row.append(&caldav);
        let rows: [(&str, gtk::Widget); 18] = [
            ("Email", email.clone().upcast()),
            ("Display name", display.clone().upcast()),
            ("Your name", name.clone().upcast()),
            ("Sign in with", google_mode.clone().upcast()),
            ("Password", password.clone().upcast()),
            ("IMAP server", imap.clone().upcast()),
            ("Send using", outgoing.clone().upcast()),
            ("SMTP server", smtp.clone().upcast()),
            ("Incoming mail", transport.clone().upcast()),
            ("Authentication", fast_auth.clone().upcast()),
            ("Authentication", generic_auth.clone().upcast()),
            ("JMAP base URL", jmap_url.clone().upcast()),
            ("Contacts", contacts_row.clone().upcast()),
            ("Calendars", calendars_row.clone().upcast()),
            ("Receive via", ms_receive.clone().upcast()),
            ("Send via", ms_send.clone().upcast()),
            ("Use for", services.clone().upcast()),
            ("Invitations from", sources.clone().upcast()),
        ];
        let mut labels = vec![];
        for (i, (l, w)) in rows.iter().enumerate() {
            let label = crate::adaptive::caption(l, w);
            grid.attach(&label, 0, i as i32, 1, 1);
            grid.attach(w, 1, i as i32, 1, 1);
            labels.push(label);
        }
        // Put each override next to the corresponding sign-in choices.
        for _ in 0..6 { grid.insert_row(16); }
        let registration = OAuthRegistration::attach(&grid, 16, Provider::Microsoft, None);
        let google_registration = OAuthRegistration::attach(&grid, 19, Provider::Google, None);
        for _ in 0..2 { grid.insert_row(10); }
        let fast_registration = OAuthRegistration::attach(&grid, 10, Provider::Fastmail, None);
        // Show manual server fields only when the provider has no preset.
        let hint = gtk::Label::builder().xalign(0.0).wrap(true).use_markup(true).css_classes(["dim"]).build();
        grid.attach(&hint, 1, 26, 1, 1);
        let privacy = google_privacy_notice();
        grid.attach(&privacy, 0, 27, 2, 1);
        let msg = gtk::Label::builder().xalign(0.0).wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(64)
            .accessible_role(gtk::AccessibleRole::Status).build();
        let clam = gtk::CheckButton::with_label("Scan incoming attachments with the ClamAV daemon");
        clam.set_sensitive(false);
        if self.on_disk_config().is_some_and(|c| c.accounts.is_empty() && c.dav.is_empty() && c.local.is_empty()) {
            let notice = gtk::Label::builder().label("Checking for the ClamAV daemon…").xalign(0.0).css_classes(["dim"]).build();
            let group = gtk::Box::new(gtk::Orientation::Vertical, 2);
            group.append(&clam);
            group.append(&notice);
            grid.attach(&group, 1, 28, 1, 1);
            use_mail.connect_toggled(move |mail| group.set_visible(mail.is_active()));
            let check = clam.clone();
            glib::spawn_future_local(async move {
                let running = gio::spawn_blocking(thurn_core::filters::Filters::daemon_available).await.unwrap_or(false);
                check.set_sensitive(running);
                notice.set_text("ClamAV daemon not detected.");
                notice.set_visible(!running);
            });
        }
        grid.attach(&msg, 0, 29, 2, 1);
        let apple_user = gtk::Entry::builder().placeholder_text("Defaults to your iCloud Mail address").build();
        let apple_label = crate::adaptive::caption("Apple Account", &apple_user);
        grid.insert_row(1);
        grid.attach(&apple_label, 0, 1, 1, 1);
        grid.attach(&apple_user, 1, 1, 1, 1);
        let ok = gtk::Button::with_label("Add Account");
        let chosen = {
            let selected = selected.clone();
            move || match selected() {
                SetupType::MailPreset(preset) => Some(preset),
                _ => None,
            }
        };
        let update = {
            let action = ok.clone();
            let (chosen, password, imap, smtp, hint, google_mode) = (chosen.clone(), password.clone(), imap.clone(), smtp.clone(), hint.clone(), google_mode.clone());
            let (enable_contacts, enable_calendars) = (enable_contacts.clone(), enable_calendars.clone());
            let (native_cal, dav_cal) = (native_cal.clone(), dav_cal.clone());
            let (native_contacts, dav_contacts) = (native_contacts.clone(), dav_contacts.clone());
            let (selected, transport, fast_auth, generic_auth, jmap_url) = (selected.clone(), transport.clone(), fast_auth.clone(), generic_auth.clone(), jmap_url.clone());
            let extra = labels[8..14].to_vec();
            let (email_label, sender_label) = (labels[0].clone(), labels[2].clone());
            let (email, name) = (email.clone(), name.clone());
            let (apple_user, apple_contacts, apple_calendars) = (apple_user.clone(), apple_contacts.clone(), apple_calendars.clone());
            let (google_contacts, google_calendars) = (use_contacts.clone(), use_calendars.clone());
            let (source_label, sources) = (labels[17].clone(), sources.clone());
            let (mail, ms_contacts, ms_calendars) = (use_mail.clone(), ms_contacts.clone(), ms_calendars.clone());
            let tasks = use_tasks.clone();
            let ms_routes = [labels[14].clone().upcast::<gtk::Widget>(), ms_receive.clone().upcast(), labels[15].clone().upcast(), ms_send.clone().upcast()];
            let ms_override = registration.toggle.clone();
            let google_override = google_registration.toggle.clone();
            let fast_override = fast_registration.toggle.clone();
            let (outgoing, outgoing_label) = (outgoing.clone(), labels[6].clone());
            let (carddav, caldav) = (carddav.clone(), caldav.clone());
            let (mode_label, pw_label, imap_label, smtp_label) =
                (labels[3].clone(), labels[4].clone(), labels[5].clone(), labels[7].clone());
            move || {
                let preset = chosen();
                let microsoft = preset == Some(accounts::Preset::Microsoft);
                let icloud = preset == Some(accounts::Preset::ICloud);
                apple_contacts.set_visible(icloud);
                apple_calendars.set_visible(icloud);
                let apple_only = icloud && !mail.is_active();
                email_label.set_visible(!apple_only);
                email.set_visible(!apple_only);
                sender_label.set_visible(!apple_only);
                name.set_visible(!apple_only);
                let show_apple = apple_only || icloud && (apple_contacts.is_active() || apple_calendars.is_active() || tasks.is_active());
                let fallback = email.text();
                apple_user.set_placeholder_text(Some(if !apple_only { "Defaults to your iCloud Mail address" }
                    else if fallback.trim().is_empty() { "Apple Account email address" } else { fallback.trim() }));
                apple_user.set_visible(show_apple);
                apple_label.set_visible(show_apple);
                ms_override.set_visible(microsoft);
                for widget in &ms_routes { widget.set_visible(microsoft && mail.is_active()); }
                ms_contacts.set_visible(microsoft);
                ms_calendars.set_visible(microsoft);
                let fast = preset == Some(accounts::Preset::Fastmail);
                let generic_jmap = selected() == SetupType::Jmap;
                let jmap = generic_jmap || fast && transport.selected() == 0;
                let token = jmap && (if fast { fast_auth.selected() == 1 } else { generic_auth.selected() == 1 });
                let app_password = fast && !jmap && fast_auth.selected() == 1;
                native_contacts.set_sensitive(!app_password);
                native_contacts.set_tooltip_text(app_password.then_some("JMAP contacts require Fastmail sign-in or a JMAP API token."));
                native_cal.set_sensitive(!app_password);
                if app_password { dav_contacts.set_active(true); dav_cal.set_active(true); }
                contacts_protocols.set_visible(fast || generic_jmap);
                calendar_protocols.set_visible(fast || generic_jmap);
                enable_contacts.set_visible(!fast || !token || native_contacts.is_active());
                enable_calendars.set_visible(!fast || !token || native_cal.is_active());
                contacts_row.set_visible(preset.is_none() || fast);
                calendars_row.set_visible(preset.is_none() || fast);
                for (n, widget, show) in [(0, transport.upcast_ref::<gtk::Widget>(), fast), (1, fast_auth.upcast_ref(), fast),
                    (2, generic_auth.upcast_ref(), generic_jmap), (3, jmap_url.upcast_ref(), generic_jmap)] {
                    extra[n].set_visible(show);
                    widget.set_visible(show);
                }
                for label in &extra[4..6] { label.set_visible(preset.is_none() || fast); }
                let generic_imap = selected() == SetupType::Imap;
                carddav.set_visible(generic_imap || generic_jmap && !native_contacts.is_active() && enable_contacts.is_active());
                caldav.set_visible(generic_imap || generic_jmap && !native_cal.is_active() && enable_calendars.is_active());
                carddav.set_placeholder_text(Some(if generic_jmap { "CardDAV base URL" } else { "Optional CardDAV base URL" }));
                caldav.set_placeholder_text(Some(if generic_jmap { "CalDAV base URL" } else { "Optional CalDAV base URL" }));
                outgoing_label.set_visible(jmap);
                outgoing.set_visible(jmap);
                outgoing.set_sensitive(!token);
                if token && outgoing.selected() != 0 { outgoing.set_selected(0); }
                pw_label.set_text(if token { "API token" } else { "Password" });
                password.set_placeholder_text(Some(if token { "API token" } else { "password or app password" }));
                let servers = preset.is_none();
                imap.set_visible(servers && !jmap);
                imap_label.set_visible(servers && !jmap);
                let show_smtp = servers && (!jmap || outgoing.selected() == 1);
                smtp.set_visible(show_smtp);
                smtp_label.set_visible(show_smtp);
                let google = preset == Some(accounts::Preset::Google);
                google_mode.set_visible(google);
                mode_label.set_visible(google);
                let google_sign_in = google && google_mode.selected() == 0;
                privacy.set_visible(google_sign_in);
                tasks.set_visible(!google || google_sign_in);
                tasks.set_tooltip_text(Some(if icloud { "CalDAV tasks only. Upgraded Apple Reminders use another service." }
                    else if fast { "Uses CalDAV. A JMAP token requires a separate app password." }
                    else { "Sync task lists for this account" }));
                let show_sources = sources.is_sensitive() && match preset {
                    Some(accounts::Preset::ICloud) => apple_calendars.is_active(),
                    Some(accounts::Preset::Microsoft) => ms_calendars.is_active(),
                    Some(accounts::Preset::Google) => google_sign_in && google_calendars.is_active(),
                    _ if fast || generic_jmap => !(fast && token) && enable_calendars.is_active() && !native_cal.is_active(),
                    _ => true,
                };
                source_label.set_visible(show_sources);
                sources.set_visible(show_sources);
                google_contacts.set_visible(google_sign_in);
                google_calendars.set_visible(google_sign_in);
                let no_password = preset == Some(accounts::Preset::Microsoft) || google_sign_in || fast && fast_auth.selected() == 0;
                password.set_visible(!no_password);
                pw_label.set_visible(!no_password);
                let fast_oauth = fast && fast_auth.selected() == 0;
                action.set_label(if google_sign_in { "Continue with Google" } else if microsoft { "Continue with Microsoft" }
                    else if fast_oauth { "Continue with Fastmail" } else { "Add Account" });
                google_override.set_visible(google_sign_in);
                fast_override.set_visible(fast_oauth);
                mail.set_sensitive(!google || google_sign_in);
                if icloud {
                    pw_label.set_text("App-specific password");
                    password.set_placeholder_text(Some("Apple app-specific password"));
                } else if google && !google_sign_in {
                    mail.set_active(true);
                    pw_label.set_text("App password");
                    password.set_placeholder_text(Some("Google app password"));
                }

                hint.set_markup(&match preset {
                    Some(accounts::Preset::ICloud) => format!(
                        r#"Create an app-specific password under Sign-In and Security in your <a href="{}">Apple Account</a>. Two-factor authentication is required. Keep your regular Apple password private."#,
                        accounts::APPLE_ACCOUNT
                    ),
                    Some(accounts::Preset::Microsoft) if thurn_core::oauth::default_client_id(Provider::Microsoft).is_none() =>
                        "This build has no Microsoft registration. Use your own OAuth registration to sign in.".into(),
                    Some(accounts::Preset::Google) if google_sign_in && thurn_core::oauth::default_client_id(Provider::Google).is_none() =>
                        "This build has no Google registration. Use your own OAuth registration or an app password for mail.".into(),
                    Some(accounts::Preset::Google) if google_sign_in => String::new(),
                    Some(accounts::Preset::Google) => format!(
                        "Create an <b>app password</b> at <a href=\"{0}\">{0}</a> (2-Step Verification must be on). Calendars, contacts and tasks need Google sign-in. You can add it later in Account Settings.",
                        accounts::GOOGLE_APP_PASSWORDS
                    ),
                    Some(accounts::Preset::Fastmail) if no_password => "Sign in to Fastmail in your browser as Thurn.".into(),
                    Some(accounts::Preset::Fastmail) if jmap && native_cal.is_active() && enable_calendars.is_active() => "Use a token with calendar access. Thurn will check whether your account supports JMAP calendars.".into(),
                    Some(accounts::Preset::Fastmail) if jmap && native_contacts.is_active() && enable_contacts.is_active() => "Use a token with mail, submission, and contacts access. To enable DAV sync, add an app password in Account Settings.".into(),
                    Some(accounts::Preset::Fastmail) if jmap => "Use a token with mail and submission access. To enable DAV sync, add an app password in Account Settings.".into(),
                    Some(accounts::Preset::Fastmail) => "Use a Fastmail app password.".into(),
                    Some(accounts::Preset::Microsoft) | None => String::new(),
                });
                hint.set_visible(!hint.text().is_empty());
            }
        };
        let fa = fast_auth.clone();
        transport.connect_selected_notify(move |t| {
            let selected = fa.selected();
            let label = if t.selected() == 0 { "API token" } else { "App password" };
            fa.set_model(Some(&gtk::StringList::new(&["Sign in with Fastmail", label])));
            fa.set_selected(selected);
        });
        for check in [&use_mail, &ms_calendars, &use_calendars, &apple_contacts, &apple_calendars, &use_tasks] {
            let update = update.clone();
            check.connect_toggled(move |_| update());
        }
        let protocol_changed = update.clone();
        native_contacts.connect_toggled(move |_| protocol_changed());
        let contacts_changed = update.clone();
        enable_contacts.connect_toggled(move |_| contacts_changed());
        let calendar_protocol_changed = update.clone();
        native_cal.connect_toggled(move |_| calendar_protocol_changed());
        let calendar_changed = update.clone();
        enable_calendars.connect_toggled(move |_| calendar_changed());
        for dropdown in [&transport, &fast_auth, &generic_auth, &outgoing] {
            let u = update.clone();
            dropdown.connect_selected_notify(move |_| u());
        }
        update();
        let u = update.clone();
        kind.connect_selected_notify(move |_| u());
        let u = update.clone();
        google_mode.connect_selected_notify(move |_| u());
        ok.add_css_class("suggested-action");
        grid.attach(&ok, 1, 31, 1, 1);
        let top = gtk::Grid::builder().row_spacing(6).column_spacing(10).margin_start(12).margin_end(12).margin_top(12).build();
        let back = gtk::Button::with_label("Back");
        let heading = gtk::Label::builder().label(ACCOUNT_TYPES[0].0).xalign(0.).hexpand(true).css_classes(["title-3"]).build();
        back.set_visible(false);
        top.attach(&back, 0, 0, 1, 1);
        top.attach(&heading, 1, 0, 1, 1);
        let selection = kind.clone();
        back.connect_clicked(move |_| selection.set_selected(0));
        let stack = gtk::Stack::new();
        stack.add_named(&setup::chooser(&kind), Some("chooser"));
        let fixed = mail.is_some();
        stack.add_named(&grid, Some("mail"));
        stack.add_named(&self.new_storage(&dlg, mail),Some("storage"));
        stack.add_named(&self.local_form(&dlg), Some("local"));
        stack.add_named(&self.dav_form(&dlg, thurn_net::dav::Kind::Contacts), Some("contacts"));
        stack.add_named(&self.dav_form(&dlg, thurn_net::dav::Kind::Calendars), Some("calendars"));
        stack.set_vhomogeneous(false);
        stack.set_hhomogeneous(false);
        let feedback = setup::Feedback::default();
        for choice in [&google_mode, &transport, &fast_auth, &generic_auth] {
            let (feedback, msg) = (feedback.clone(), msg.clone());
            let pw = password.clone();
            choice.connect_selected_notify(move |_| {
                pw.set_text("");
                feedback.clear();
                msg.set_text("");
            });
        }
        for registration in [&registration, &google_registration, &fast_registration] {
            let feedback = feedback.clone();
            registration.toggle.connect_toggled(move |_| feedback.clear());
        }
        let pages = stack.downgrade();
        let (errors, note) = (feedback.clone(), msg.clone());
        let stop = gtk::Button::builder().label("Cancel Sign-In").visible(false).build();
        top.attach(&stop, 2, 0, 1, 1);

        let pw = password.clone();
        let pending = Rc::new(RefCell::new(None::<thurn_core::oauth::Cancellation>));
        let current = pending.clone();
        let (active, status, form) = (pending.clone(), msg.clone(), stack.downgrade());
        let retry = ok.downgrade();
        stop.connect_clicked(move |b| {
            if let Some(check) = active.take() { check.cancel(); }
            if let Some(form) = form.upgrade() { form.set_sensitive(true); }
            let sign_in = b.label().as_deref() == Some("Cancel Sign-In");
            status.set_text(if sign_in { "Sign-in cancelled. Try again to choose an account." } else { "Calendar check cancelled." });
            b.set_visible(false);
            if let Some(button) = retry.upgrade() {
                if sign_in { button.set_label("Retry Sign-In"); }
                button.grab_focus();
            }
        });
        let stop_check = stop.clone();
        let previous = std::cell::Cell::new(0);
        kind.connect_selected_notify(move |k| {
            if let Some(check) = current.take() { check.cancel(); }
            let Some(pages) = pages.upgrade() else {return};
            pages.set_sensitive(true);
            pw.set_text("");
            errors.clear();
            note.set_text("");
            stop_check.set_visible(false);
            let last = previous.replace(k.selected() as usize);
            let (title, ty) = ACCOUNT_TYPES[k.selected() as usize];
            heading.set_text(title);
            back.set_visible(!fixed && ty != SetupType::Choose);
            let page = match ty {
                SetupType::Choose => "chooser",
                SetupType::Storage => "storage",
                SetupType::Local => "local",
                SetupType::Dav(thurn_net::dav::Kind::Contacts) => "contacts",
                SetupType::Dav(thurn_net::dav::Kind::Calendars) => "calendars",
                _ => "mail",
            };
            pages.set_visible_child_name(page);
            if let Some(child) = pages.visible_child() {
                if ty == SetupType::Choose && last != 0
                    && let Some(button) = child.observe_children().iter::<glib::Object>().flatten()
                        .filter_map(|w| w.downcast::<gtk::Button>().ok())
                        .find(|b| b.label().as_deref() == Some(ACCOUNT_TYPES[last].0))
                {
                    button.grab_focus();
                } else if let Some(first) = child.downcast_ref::<gtk::Grid>().and_then(|grid| grid.child_at(1, 0)) {
                    first.grab_focus();
                } else {
                    child.child_focus(gtk::DirectionType::TabForward);
                }
            }
        });
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.append(&top);
        let scroll = gtk::ScrolledWindow::builder()
            .overlay_scrolling(false)
            .propagate_natural_width(true)
            .max_content_width(900)
            .min_content_height(200)
            .vexpand(true)
            .child(&stack)
            .build();
        outer.append(&scroll);
        dlg.set_child(Some(&outer));
        let scroll_top = scroll.vadjustment();
        kind.connect_selected_notify(move |_| scroll_top.set_value(0.));
        kind.set_selected(ACCOUNT_TYPES.iter().position(|(_, p)| *p == initial).unwrap() as u32);
        let cancel = gtk::Button::with_label("Cancel");
        top.attach(&cancel, 3, 0, 1, 1);
        let window = dlg.downgrade();
        cancel.connect_clicked(move |_| { if let Some(d) = window.upgrade() { d.close(); } });
        let current = pending.clone();
        dlg.connect_unmap(move |_| { if let Some(check) = current.take() { check.cancel(); } });
        let form = stack.downgrade();
        let (w, d2) = (Rc::downgrade(self), dlg.clone());
        ok.connect_clicked(move |button| {
            let Some(s) = w.upgrade() else { return };
            feedback.clear();
            crate::dialogs::show_status(&msg, "", false);
            let apple_only = chosen() == Some(accounts::Preset::ICloud) && !use_mail.is_active();
            let login = apple_user.text();
            let addr = if apple_only && !login.trim().is_empty() { login.trim().to_owned() } else { email.text().trim().to_owned() };
            if selected() == SetupType::Imap && imap.text().trim().is_empty() {
                return feedback.show(&imap, "Enter the IMAP server.");
            }
            if !accounts::valid_mailbox(&addr) {
                if apple_only { return feedback.show(&apple_user, "Enter your Apple Account email address."); }
                return feedback.show(&email, "Enter one email address, such as me@example.com.");
            }
            if selected() == SetupType::Jmap && jmap_url.text().trim().is_empty() {
                return feedback.show(&jmap_url, "Enter the JMAP base URL.");
            }
            if selected() == SetupType::Jmap && outgoing.selected() != 0 && smtp.text().trim().is_empty() {
                return feedback.show(&smtp, "Enter the SMTP server or choose JMAP submission.");
            }
            if password.text().is_empty() && password.get_visible() && chosen().is_none() {
                return feedback.show(&password, if selected() == SetupType::Jmap && generic_auth.selected() == 1 {
                    "Enter your API token."
                } else { "Enter your password." });
            }
            if password.text().is_empty() && password.get_visible() && chosen().is_some() {
                return feedback.show(&password, match chosen() {
                    Some(accounts::Preset::Google) => "Enter your Google app password.",
                    Some(accounts::Preset::ICloud) => "Enter your Apple app-specific password.",
                    _ => "Enter your Fastmail credential.",
                });
            }
            let mut spec = accounts::Spec {
                name: if display.text().trim().is_empty() { addr.clone() } else { display.text().trim().to_owned() },
                email: addr.clone(),
                enable_clamd: clam.is_active() && use_mail.is_active(),
                mail_disabled: !use_mail.is_active(),
                tasks_enabled: Some(use_tasks.get_visible() && use_tasks.is_active()),
                display_name: Some(name.text().trim().to_string()).filter(|n| !apple_only && !n.is_empty()),
                imap_host: imap.text().trim().to_string(),
                smtp_host: smtp.text().trim().to_string(),
                password: Some(password.text().to_string()).filter(|p| !p.is_empty()),
                ..Default::default()
            };
            let preset = chosen();
            let result = (|| -> anyhow::Result<()> {
                let fast = preset == Some(accounts::Preset::Fastmail);
                let generic_jmap = selected() == SetupType::Jmap;
                spec.jmap_calendars = (fast || generic_jmap) && native_cal.is_active();
                if preset.is_none() {
                    spec.carddav_url = Some(carddav.text().trim().to_owned()).filter(|s| !s.is_empty());
                    spec.caldav_url = Some(caldav.text().trim().to_owned()).filter(|s| !s.is_empty());
                }
                if preset.is_some() {
                    spec.imap_host.clear();
                    spec.smtp_host.clear();
                }
                if generic_jmap || fast && transport.selected() == 0 {
                    spec.jmap_url = Some(if fast { "https://api.fastmail.com".into() } else { jmap_url.text().trim().to_string() });
                    spec.imap_host.clear();
                    spec.api_token = if fast { fast_auth.selected() == 1 } else { generic_auth.selected() == 1 };
                    if outgoing.selected() == 0 {
                        spec.smtp_host.clear();
                    } else if fast {
                        spec.smtp_host = "smtp.fastmail.com".into();
                    }
                }
                if fast && fast_auth.selected() == 0 { spec.password = None; }
                if preset == Some(accounts::Preset::Microsoft) {
                    spec.preset_services = Some(accounts::PresetServices { contacts: ms_contacts.is_active(), calendars: ms_calendars.is_active() });
                    spec.graph_send = ms_send.selected() == 0;
                    spec.graph_receive = ms_receive.selected() == 0;
                    spec.password = None;
                }
                if preset == Some(accounts::Preset::Google) && google_mode.selected() == 0 {
                    spec.preset_services = Some(accounts::PresetServices { contacts: use_contacts.is_active(), calendars: use_calendars.is_active() });
                    spec.password = None;
                }
                if preset == Some(accounts::Preset::ICloud) {
                    spec.preset_services = Some(accounts::PresetServices { contacts: apple_contacts.is_active(), calendars: apple_calendars.is_active() });
                    if !apple_only && (apple_contacts.is_active() || apple_calendars.is_active() || use_tasks.is_active()) && !login.trim().is_empty() {
                        spec.dav_user = Some(login.trim().to_owned());
                    }
                }
                if gtk::prelude::WidgetExt::is_visible(&sources) && spec.preset_services.is_none_or(|s| s.calendars) {
                    spec.calendar_mail_accounts = source_checks.iter().filter(|c| c.is_active()).map(|c| c.widget_name().to_string()).collect();
                }
                let own_id = match preset {
                    Some(accounts::Preset::Microsoft) => {
                        let [id, tenant] = registration.setup_values(&feedback)?;
                        spec.microsoft_tenant = tenant;
                        id
                    }
                    Some(accounts::Preset::Google) if google_mode.selected() == 0 => {
                        let [id, secret] = google_registration.setup_values(&feedback)?;
                        spec.client_secret = secret;
                        id
                    }
                    Some(accounts::Preset::Fastmail) if fast_auth.selected() == 0 => {
                        let [id, _] = fast_registration.setup_values(&feedback)?;
                        id
                    }
                    _ => None,
                };
                if let Some(p) = preset {
                    spec.apply_preset(p, own_id)?;
                    if fast {
                        spec.set_fastmail_services(native_contacts.is_active(), enable_contacts.is_active(), enable_calendars.is_active())?;
                    }
                } else if generic_jmap {
                    if !enable_contacts.is_active() { spec.carddav_url = None; }
                    if !enable_calendars.is_active() { spec.caldav_url = None; }
                    spec.set_jmap_services(native_contacts.is_active(), enable_contacts.is_active(), enable_calendars.is_active())?;

                }
                Ok(())
            })();
            if let Err(e) = result {
                if !feedback.visible() { crate::dialogs::show_status(&msg, &format!("{e:#}"), true); }
                return;
            }
            let Some(gui) = s.gui.upgrade() else { return };
            let (paths, dialog, msg, button) = (gui.paths.clone(), d2.clone(), msg.clone(), button.clone());
            let oauth = spec.oauth.is_some();
            let check_calendar = spec.jmap_calendars && !spec.calendars_disabled;
            let stop = stop.clone();
            // Keep the setup choices intact if the server lacks calendar support.
            let Some(form) = form.upgrade() else { return };
            form.set_sensitive(false);
            let cancellation = thurn_core::oauth::Cancellation::default();
            pending.replace(Some(cancellation.clone()));
            let current = pending.clone();
            if oauth || check_calendar {
                stop.set_label(if oauth { "Cancel Sign-In" } else { "Stop Check" });
                stop.set_visible(true);
                stop.grab_focus();
                if oauth {
                    msg.set_text(&format!("Waiting for your browser. Choose {addr} to continue. Wrong account? Cancel sign-in and try again."));
                } else { msg.set_text("Checking JMAP calendar access…"); }
            }
            glib::spawn_future_local(async move {
                let result = async {
                    if !dialog.is_visible() || cancellation.is_cancelled() { return Ok(()); }
                    let token = if oauth || check_calendar {
                        let (paths, spec) = (paths.clone(), spec.clone());
                        let cancel = cancellation.clone();
                        let result = gio::spawn_blocking(move || accounts::check_new_account(&paths, &spec, cancel)).await;
                        if cancellation.is_cancelled() { return Ok(()); }
                        result.map_err(|_| anyhow::anyhow!("Account setup interrupted"))??
                    } else { None };
                    if !dialog.is_visible() { return Ok(()); }
                    let cfg = accounts::add(&paths.config_file, &spec)?;
                    let a = cfg.accounts.last().expect("new mail account");
                    if matches!(a.auth, thurn_core::config::Auth::Oauth2 { .. }) { s.window.present(); }
                    dialog.close();
                    s.fill_list(Some(&a.name));
                    if let Some(token) = token {
                        let stored = token.store(a, &paths);
                        s.account_saved(s.on_disk_config().unwrap_or_else(|| cfg.clone()));
                        match stored {
                            Ok(Some(warning)) => { s.fill_list(Some(&a.name)); s.permission_warning(warning); }
                            Err(e) => s.say(&format!("Account added. Sign in again to save credentials: {e:#}"), true),
                            _ => {}
                        }
                    } else {
                        s.account_saved(cfg);
                    }
                    Ok::<_, anyhow::Error>(())
                }.await;
                if cancellation.is_cancelled() { return; }
                current.take();
                if let Err(e) = result {
                    stop.set_visible(false);
                    form.set_sensitive(true);
                    if oauth { button.set_label("Retry Sign-In"); }
                    let detail = format!("{e:#}");
                    let reason = if oauth && detail.contains("access_denied") && !detail.contains("AADSTS") {
                        "Access was declined. Retry sign-in to grant access or choose a different account."
                    } else { &detail };
                    crate::dialogs::show_status(&msg, reason, true);
                    button.grab_focus();
                }
            });
        });
        dlg.present();
    }

    fn local_form(self: &Rc<Self>, dialog: &gtk::Window) -> gtk::Grid {
        let grid = gtk::Grid::builder().row_spacing(6).column_spacing(10).margin_start(12).margin_end(12).margin_top(6).margin_bottom(12).build();
        let name = gtk::Entry::builder().placeholder_text("Local mail").hexpand(true).build();
        let directory = gtk::Entry::builder().placeholder_text("Maildir folder").hexpand(true).build();
        let browse = gtk::Button::with_label("Browse…");
        grid.attach(&crate::adaptive::caption("Display name", &name), 0, 0, 1, 1);
        grid.attach(&name, 1, 0, 2, 1);
        grid.attach(&crate::adaptive::caption("Maildir", &directory), 0, 1, 1, 1);
        grid.attach(&directory, 1, 1, 1, 1);
        grid.attach(&browse, 2, 1, 1, 1);
        let create = gtk::CheckButton::with_label("Create a new Maildir");
        grid.attach(&create, 1, 2, 2, 1);
        let hint = gtk::Label::builder().label("Choose an empty folder or enter the path for a new folder.")
            .xalign(0.0).wrap(true).visible(false).css_classes(["dim"]).build();
        grid.attach(&hint, 1, 3, 2, 1);
        let add = gtk::Button::with_label("Add Maildir");
        let action = add.clone();
        create.connect_toggled(move |check| {
            hint.set_visible(check.is_active());
            action.set_label(if check.is_active() { "Create Archive" } else { "Add Maildir" });
        });
        let (entry, parent, mode) = (directory.clone(), dialog.clone(), create.clone());
        browse.connect_clicked(move |_| {
            let entry = entry.clone();
            gtk::FileDialog::builder().title(if mode.is_active() { "Choose an empty archive folder" } else { "Choose an existing Maildir" }).build().select_folder(Some(&parent), gio::Cancellable::NONE, move |result| {
                if let Ok(file) = result && let Some(path) = file.path() { entry.set_text(&path.to_string_lossy()); }
            });
        });
        let error = gtk::Label::builder().wrap(true).xalign(0.0).css_classes(["error"]).build();
        grid.attach(&error, 1, 4, 2, 1);
        let clear = error.clone();
        grid.connect_unmap(move |_| clear.set_text(""));
        add.add_css_class("suggested-action");
        grid.attach(&add, 1, 5, 2, 1);
        let (weak, dialog) = (Rc::downgrade(self), dialog.clone());
        add.connect_clicked(move |_| {
            let Some(s) = weak.upgrade() else { return };
            let Some(g) = s.gui.upgrade() else { return };
            let name = if name.text().trim().is_empty() { "Local mail".to_string() } else { name.text().trim().to_owned() };
            if directory.text().trim().is_empty() {
                directory.grab_focus();
                return error.set_text("Choose a Maildir folder.");
            }
            let path = thurn_core::expand_home(directory.text().trim());
            let result = if create.is_active() {
                accounts::create_local(&g.paths, &name, &path)
            } else {
                accounts::add_local(&g.paths, &name, &path)
            };
            match result {
                Ok(cfg) => {
                    dialog.close();
                    s.fill_list(cfg.local.last().map(|l| l.name.as_str()));
                    s.account_saved(cfg);
                }
                Err(e) => error.set_text(&format!("{e:#}")),
            }
        });
        grid
    }

    fn invitation_sources(&self) -> (gtk::MenuButton, Vec<gtk::CheckButton>) {
        let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let checks: Vec<_> = self.on_disk_config().into_iter().flat_map(|cfg| cfg.accounts).map(|account| {
            let check = gtk::CheckButton::with_label(account.label());
            check.set_widget_name(&account.name);
            list.append(&check);
            check
        }).collect();
        let popover = gtk::Popover::new();
        popover.set_child(Some(&list));
        let button = gtk::MenuButton::builder().label("Choose mail accounts…").popover(&popover).sensitive(!checks.is_empty()).build();
        (button, checks)
    }

    fn dav_form(self: &Rc<Self>, dlg: &gtk::Window, kind: thurn_net::dav::Kind) -> gtk::Grid {
        let grid = gtk::Grid::builder().row_spacing(6).column_spacing(10).margin_start(12).margin_end(12).margin_top(6).margin_bottom(12).build();
        let caldav = kind == thurn_net::dav::Kind::Calendars;
        let name = gtk::Entry::builder().placeholder_text(if caldav { "e.g. Home calendars" } else { "e.g. Home contacts" }).hexpand(true).build();
        let provider = gtk::DropDown::from_strings(&["Other (enter the server)", "Fastmail", "iCloud"]);
        let url = gtk::Entry::builder().placeholder_text("base URL, e.g. https://cloud.example.org/").build();
        let user = gtk::Entry::builder().placeholder_text("you@example.org").build();
        let password = gtk::PasswordEntry::builder().show_peek_icon(true).placeholder_text("app password").build();
        let rows: [(&str, gtk::Widget); 5] = [
            ("Display name", name.clone().upcast()),
            ("Server preset", provider.clone().upcast()),
            ("Server", url.clone().upcast()),
            ("User", user.clone().upcast()),
            ("Password", password.clone().upcast()),
        ];
        for (i, (l, w)) in rows.iter().enumerate() {
            grid.attach(&crate::adaptive::caption(l, w), 0, i as i32, 1, 1);
            grid.attach(w, 1, i as i32, 1, 1);
        }
        let (sources, checks) = self.invitation_sources();
        if caldav && !checks.is_empty() {
            grid.attach(&gtk::Label::builder().label("Invitations from").xalign(1.0).css_classes(["dim"]).build(), 0, 5, 1, 1);
            grid.attach(&sources, 1, 5, 1, 1);
        }
        let help = "For Fastmail, use an app password with CalDAV or CardDAV access. For Google, go back and choose Google.";
        let note = gtk::Label::builder()
            .label(help)
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim"])
            .build();
        grid.attach(&note, 0, 6, 2, 1);
        let msg = gtk::Label::builder().xalign(0.0).wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(64)
            .accessible_role(gtk::AccessibleRole::Status).build();
        grid.attach(&msg, 0, 7, 2, 1);
        let ok = gtk::Button::with_label(if caldav { "Add Calendar Account" } else { "Add Contacts Account" });
        ok.add_css_class("suggested-action");
        grid.attach(&ok, 1, 8, 1, 1);
        let feedback = setup::Feedback::default();
        let reset = {
            let (feedback, msg) = (feedback.clone(), msg.clone());
            move || { feedback.clear(); msg.set_text(""); }
        };
        let clear = reset.clone();
        grid.connect_unmap(move |_| clear());
        let u2 = url.clone();
        let pw = password.clone();
        provider.connect_selected_notify(move |p| {
            reset();
            pw.set_text("");
            let host = match p.selected() { 1 => "fastmail.com", 2 => "icloud.com", _ => "" };
            u2.set_text(&thurn_net::dav::preset(host, kind).unwrap_or_default());
            if p.selected() == 2 {
                note.set_markup(&format!(r#"Use your Apple Account email and an <a href="{}">app-specific password</a>."#, accounts::APPLE_ACCOUNT));
            } else {
                note.set_text(help);
            }
        });
        let (w, d2) = (Rc::downgrade(self), dlg.clone());
        ok.connect_clicked(move |_| {
            let Some(s) = w.upgrade() else { return };
            let n = name.text().trim().to_string();
            feedback.clear();
            msg.set_text("");
            for (entry, detail) in [(&name, "Enter a display name."), (&url, "Enter the server URL."), (&user, "Enter the user name.")] {
                if entry.text().trim().is_empty() { return feedback.show(entry, detail); }
            }
            if provider.selected() == 2 && password.text().trim().is_empty() {
                return feedback.show(&password, "Enter your Apple app-specific password.");
            }
            let selected: Vec<_> = checks.iter().filter(|c| c.is_active()).map(|c| c.widget_name().to_string()).collect();
            let spec = accounts::DavSpec {
                mail_accounts: (caldav && !selected.is_empty()).then_some(selected),
                name: n.clone(),
                kind: if caldav { "caldav".into() } else { "carddav".into() },
                url: url.text().trim().to_string(),
                user: user.text().trim().to_string(),
                password: Some(password.text().to_string()).filter(|p| !p.is_empty()),
                password_cmd: None,
                oauth_account: None,
            };
            match accounts::add_dav(&s.config_file(), &spec) {
                Ok(cfg) => {
                    d2.close();
                    s.fill_list(cfg.dav.last().map(|d| d.name.as_str()));
                    s.saved();
                }
                Err(e) => msg.set_text(&format!("{e:#}")),
            }
        });
        grid
    }

    fn remove_dialog(self: &Rc<Self>) {
        let Some(name) = self.account.borrow().clone().filter(|n| !n.is_empty()) else {
            return self.say("choose an account to remove", false);
        };
        if let Some(id)=name.strip_prefix(storage::PREFIX) {return self.remove_storage(id.to_owned());}
        let Some(g) = self.gui.upgrade() else { return };
        let (cfg, removal) = match accounts::Removal::review(&g.paths, &g.store, &name) {
            Ok(value) => value,
            Err(e) => return self.say(&format!("Cannot review removal: {e:#}"), true),
        };
        let mail = cfg.account(&name).ok().filter(|a| !a.mail_archived);
        let mut detail = if let Some(local) = cfg.local.iter().find(|l| l.name == name) {
            format!("Thurn clears the archive index. All Maildir files stay at {}.", local.path.display())
        } else {
            let mut text = "Removes saved sign-ins, the local index, cached contacts and calendars, and pending changes. Server data, shared files and local archives stay in place.".to_owned();
            if let Some(acct) = mail {
                let Some(path) = &removal.path else { return self.say("Unable to verify the Maildir location.", true) };
                text.push_str(&format!("\n\nScheduled sends to cancel: {}. Other outbox records to clear: {}.\n\nMaildir: {}\nRemove keeps this folder. Remove and Delete Maildir permanently deletes it and local outbox recovery copies.",
                    removal.scheduled, removal.recovery, path.display()));
                if acct.mail_enabled {
                    text.push_str("\n\nThis cache may be incomplete. To keep a full archive, cancel and choose Advanced → Verify Mail for Archiving.");
                }
            }
            text
        };
        if let Some(provider) = cfg.account(&name).ok().and_then(Account::oauth_provider) {
            detail.push_str("\n\n");
            detail.push_str(thurn_core::oauth::sign_out_notice(provider));
        }
        let buttons = ["Cancel", "Remove", "Remove and Delete Maildir"];
        let ask = gtk::AlertDialog::builder()
            .message(format!("Remove {} from Thurn?", cfg.account_label(&name)))
            .detail(detail)
            .buttons(if mail.is_some() { &buttons[..] } else { &buttons[..2] })
            .cancel_button(0)
            .default_button(0)
            .build();
        let w = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let Some(s) = w.upgrade() else { return };
            let purge = match res {
                Ok(1) => false,
                Ok(2) => true,
                _ => return,
            };
            let Some(g) = s.gui.upgrade() else { return };
            s.archives.clear();
            g.change_storage(move |paths| removal.apply(paths, purge));
        });
    }
}

#[cfg(feature = "dev-shots")]
mod demo;
#[cfg(feature = "dev-shots")]
pub use demo::{demo};

#[test]
#[ignore = "requires GTK and an empty temporary THURN_HOME"]
fn first_account_clamav_probe() -> anyhow::Result<()> {
    fn find(widget: &gtk::Widget) -> Option<gtk::CheckButton> {
        if let Some(check) = widget.downcast_ref::<gtk::CheckButton>()
            && check.label().is_some_and(|text| text.contains("ClamAV")) {
            return Some(check.clone());
        }
        let mut child = widget.first_child();
        while let Some(w) = child {
            if let Some(check) = find(&w) { return Some(check); }
            child = w.next_sibling();
        }
        None
    }
    let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && home.read_dir()?.next().is_none());
    assert_eq!(thurn_core::Paths::discover()?.config_file, home.join("config.toml"));
    let available = thurn_core::filters::Filters::daemon_available();
    gtk::init()?;
    let app = gtk::Application::builder().flags(gio::ApplicationFlags::NON_UNIQUE).build();
    app.register(gio::Cancellable::NONE)?;
    crate::build(&app, None, None, None, None)?;
    let g = crate::GUI.with(|g| g.borrow().clone().unwrap());
    crate::live::tests::wait(|| g.workspace.is_mapped());
    crate::compose::find_button(g.workspace.upcast_ref(), "Connect an account").unwrap().emit_clicked();
    let start = std::time::Instant::now();
    loop {
        assert!(start.elapsed().as_secs() < 10, "first account probe timed out");
        glib::MainContext::default().iteration(false);
        if let Some(check) = gtk::Window::list_toplevels().iter().find_map(find)
            && let Some(label) = check.next_sibling().and_downcast::<gtk::Label>()
            && label.text().contains("not detected") {
            assert!(!check.is_active());
            assert_eq!(check.is_sensitive(), available);
            assert_eq!(label.get_visible(), !available);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    for window in gtk::Window::list_toplevels().into_iter().filter_map(|w| w.downcast::<gtk::Window>().ok()) {
        window.close();
    }
    Ok(())
}

#[cfg(unix)]
#[test]
#[ignore = "requires GTK and an empty temporary THURN_HOME, run in isolation"]
fn account_sign_out() -> anyhow::Result<()> {
    use thurn_core::{Paths, config::account_id, secrets};
    let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && home.read_dir()?.next().is_none());
    let paths = Paths::discover()?;
    assert_eq!(paths.config_file, home.join("config.toml"));
    assert!(paths.data_dir.starts_with(&home));
    let text = r#"[[account]]
name="offline"
mail_enabled=false
imap={host="outlook.office365.com",user="me"}
identity=[{address="test@example.org"}]
auth={method="oauth2",provider="microsoft",client_id="desktop"}
"#;
    std::fs::write(&paths.config_file, text)?;
    secrets::open_vault(&paths, secrets::MasterPassword::new("test vault only".into()), true)?;
    let id = account_id("offline");
    let key = format!("{id}-primary");
    secrets::set("oauth-v2", &key, &format!(r#"{{"v":2,"account":"{id}","purpose":"primary","token":{{"access_token":"fixture","refresh_token":"fixture","expires_at":0}}}}"#))?;
    gtk::init()?;
    let app = gtk::Application::builder().flags(gio::ApplicationFlags::NON_UNIQUE).build();
    app.register(gio::Cancellable::NONE)?;
    crate::build(&app, None, None, None, None)?;
    let main = app.windows().into_iter().find_map(|w| w.downcast::<gtk::ApplicationWindow>().ok()).unwrap();
    main.lookup_action("settings").unwrap().activate(None);
    fn find(widget: &gtk::Widget, name: &str) -> Option<gtk::Button> {
        if let Some(b) = widget.downcast_ref::<gtk::Button>() && b.label().as_deref() == Some(name) {
            return Some(b.clone());
        }
        let mut child = widget.first_child();
        while let Some(w) = child {
            if let Some(b) = find(&w, name) { return Some(b); }
            child = w.next_sibling();
        }
        None
    }
    for name in ["Sign Out…", "Sign Out", "Sign In…"] {
        let start = std::time::Instant::now();
        loop {
            assert!(start.elapsed().as_secs() < 10, "timed out waiting for {name}");
            glib::MainContext::default().iteration(false);
            if let Some(b) = gtk::Window::list_toplevels().iter().find_map(|w| find(w, name)) {
                if name != "Sign In…" { b.emit_clicked(); }
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    assert!(!secrets::contains("oauth-v2", &key));
    assert_eq!(std::fs::read_to_string(paths.config_file)?, text);
    for w in app.windows() { w.close(); }
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn rules_with_and_without_message_selection() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    use crate::local_pim_test::find;
    use thurn_core::store;

    let (_app, gui, db, first_folder, second) = test_mailboxes()?;
    wait(|| gui.rows.load.borrow().is_none() && gui.list.total() == 400);
    gui.list.selection.unselect_all();
    Settings::open_rules(&gui, None);
    let s = gui.windows.settings.borrow().clone().unwrap();
    let button = |label| crate::compose::find_button(s.window.upcast_ref(), label).unwrap();
    let matching = || find(s.window.upcast_ref(), &|e: &gtk::Entry| {
        e.placeholder_text().is_some_and(|p| p.contains("subject:"))
    }).unwrap();
    wait(|| button("New Rule").is_mapped());
    assert!(!button("Save").is_visible());
    button("New Rule").emit_clicked();
    assert!(matching().is_sensitive() && matching().text().is_empty());
    button("Save Rule").emit_clicked();
    assert!(s.on_disk_config().unwrap().rules.is_empty());
    matching().set_text("subject:report");
    button("Save Rule").emit_clicked();
    let first = s.on_disk_config().unwrap().rules;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].when, "subject:report");
    assert!(!first[0].enabled());
    button("New Rule").emit_clicked();
    assert!(matching().text().is_empty());
    matching().set_text("is:invalid");
    button("Save Rule").emit_clicked();
    assert_eq!(s.on_disk_config().unwrap().rules, first);
    s.window.close();
    crate::live::tests::click_dialog("Keep Editing");
    wait(|| !s.guard.asking.get());
    assert_eq!(matching().text(), "is:invalid");
    s.window.close();
    crate::live::tests::click_dialog("Discard Changes");
    wait(|| gui.windows.settings.borrow().is_none());

    let other = b"From: Other <other@example.org>\r\nSubject: Another message\r\n\r\n";
    db.insert_headers(first_folder, &[store::parse_header(201, other, Some(301), 50, store::SEEN)])?;
    let raw = b"From: Sender <sender@example.org>\r\nSubject: Just headers\r\n\r\n";
    db.insert_headers(second, &[store::parse_header(201, raw, Some(300), 50, store::SEEN)])?;
    gui.reload_rows();
    wait(|| gui.list.total() == 402 && gui.list.row_at(1).is_some_and(|r| r.subject == "Just headers"));
    assert!(!gui.list.row_at(1).unwrap().has_body);
    gui.list.selection.select_range(0, 2, true);
    let context = gui.list.context.borrow().clone().unwrap();
    context(1, gui.list.view.upcast_ref(), 20., 20.);
    assert_eq!(gui.list.selection.selection().size(), 2);
    let pop = crate::local_pim_test::wait_for_popup(gui.list.view.upcast_ref());
    pop.activate_action("clicked.rule-from-message", None)?;
    pop.popdown();
    let s = gui.windows.settings.borrow().clone().unwrap();
    assert_eq!(s.on_disk_config().unwrap().rules, first);
    let save = crate::compose::find_button(s.window.upcast_ref(), "Save Rule").unwrap();
    wait(|| save.is_mapped());
    save.emit_clicked();
    let saved = s.on_disk_config().unwrap().rules;
    assert_eq!(saved.len(), 2);
    wait(|| gui.cfg().rules == saved);
    assert_eq!(saved[0], first[0]);
    assert_eq!(saved[1].account.as_deref(), Some("second"));
    assert_eq!(saved[1].when, r#"from-address:"sender@example.org""#);
    assert!(!saved[1].enabled());
    let button = |label| crate::compose::find_button(s.window.upcast_ref(), label).unwrap();
    button("Test").emit_clicked();
    wait(|| find(s.page.upcast_ref(), &|l: &gtk::Label| l.text().contains("1 match") && l.text().contains("Just headers")).is_some());
    assert!(find(s.page.upcast_ref(), &|l: &gtk::Label| l.text().contains("Sender address is “sender@example.org”")).is_some());
    assert_eq!(s.on_disk_config().unwrap().rules, saved);
    let examples = || crate::compose::find_button(s.window.upcast_ref(), "Add Examples").unwrap().emit_clicked();
    examples();
    let all = s.on_disk_config().unwrap().rules;
    assert!(all.starts_with(&saved) && all.len() > saved.len());
    wait(|| gui.cfg().rules == all);
    examples();
    assert_eq!(s.on_disk_config().unwrap().rules, all);
    s.window.close();
    gui.window.close();
    Ok(())
}

fn wait_for_sign_in<T: Send + 'static>(
    dlg: &gtk::Window, msg: &gtk::Label, cancel: thurn_core::oauth::Cancellation,
    finish: impl FnOnce() -> Result<T, String> + Send + 'static, signed_in: impl FnOnce(T) + 'static,
) {
    let (window, label) = (dlg.downgrade(), msg.downgrade());
    let job = crate::jobs::run("sign-in", finish, move |result| {
        let Some(dlg) = window.upgrade().filter(|d| d.is_mapped()) else { return };
        match result {
            Ok(value) => { dlg.close(); signed_in(value); }
            Err(e) => if let Some(msg) = label.upgrade() { msg.set_text(&e); },
        }
    });
    dlg.connect_unmap(move |_| { cancel.cancel(); job.abort(); });
}

#[test]
#[ignore = "requires isolated GTK"]
fn sign_in_cancel_discards_result() {
    use crate::live::tests::wait;
    gtk::init().unwrap();
    let calls = Rc::new(std::cell::Cell::new(0));
    let open = || {
        let dlg = gtk::Window::new();
        let label = gtk::Label::new(None);
        dlg.set_child(Some(&label));
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let calls = calls.clone();
        let cancel = thurn_core::oauth::Cancellation::default();
        wait_for_sign_in(&dlg, &label, cancel.clone(), move || rx.recv().unwrap(), move |_| calls.set(calls.get()+1));
        dlg.present();
        wait(|| dlg.is_mapped());
        (dlg, label, tx, cancel)
    };
    let (first, _, old, cancel) = open();
    first.close();
    assert!(cancel.is_cancelled());
    let (second, label, next, _) = open();
    let _ = old.send(Ok(()));
    next.send(Err("HTTP 500".into())).unwrap();
    wait(|| label.text() == "HTTP 500");
    glib::MainContext::default().block_on(glib::timeout_future(std::time::Duration::from_millis(200)));
    assert_eq!(calls.get(), 0);
    assert!(second.is_mapped());
    second.close();
    let (third, _, retry, _) = open();
    retry.send(Ok(())).unwrap();
    wait(|| calls.get() == 1);
    assert!(!third.is_mapped());
}

#[test]
#[ignore = "requires isolated GTK and an empty temporary THURN_HOME"]
fn loopback_sign_in_error_and_no_answer() -> anyhow::Result<()> {
    use crate::live::tests::wait;
    use std::io::Write;
    use thurn_core::{oauth, secrets, Paths, config::Config};
    let paths = Paths::discover()?;
    let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && home.read_dir()?.next().is_none() && paths.data_dir.starts_with(&home));
    // GTK can create its XDG cache inside the isolated profile.
    gtk::init()?;
    secrets::open_vault(&paths, secrets::MasterPassword::new("temporary vault".into()), true)?;
    std::fs::write(&paths.config_file, r#"[[account]]
name="test"
imap={host="outlook.office365.com",user="user@example.org"}
identity=[{address="user@example.org"}]
auth={method="oauth2",provider="microsoft",client_id="fixture"}
"#)?;
    let cfg = Config::existing(&paths.config_file)?;
    for respond in [true, false] {
        let account = cfg.accounts[0].clone();
        let sign = oauth::begin(&account, false, &cfg)?;
        let state = sign.url.split("state=").nth(1).unwrap().split('&').next().unwrap().to_owned();
        let host = sign.redirect().trim_start_matches("http://").trim_end_matches('/').to_owned();
        let cancel = sign.cancellation();
        let dlg = gtk::Window::new();
        let label = gtk::Label::new(None);
        dlg.set_child(Some(&label));
        let paths = paths.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready = started.clone();
        wait_for_sign_in(&dlg, &label, cancel.clone(), move || {
            ready.store(true, std::sync::atomic::Ordering::Release);
            let result = oauth::finish(&account, &paths, sign, None).map_err(|e| format!("{e:#}"));
            tx.send(result.clone()).unwrap();
            result
        }, |_| panic!("unexpected sign-in"));
        dlg.present();
        wait(|| dlg.is_mapped() && started.load(std::sync::atomic::Ordering::Acquire));
        if respond {
            let mut peer = std::net::TcpStream::connect(&host)?;
            write!(peer, "GET /?error=access_denied&state={state} HTTP/1.1\r\nHost: {host}\r\n\r\n")?;
            wait(|| label.text().contains("access_denied"));
        }
        dlg.close();
        wait(|| cancel.is_cancelled());
        let err = rx.recv_timeout(std::time::Duration::from_secs(3))?.unwrap_err();
        assert!(err.contains(if respond { "access_denied" } else { "cancelled" }), "{err}");
    }
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires GTK and a temporary THURN_HOME"]
fn reply_format_settings() -> anyhow::Result<()> {
    use thurn_core::config::{Format, ReplyFormat};
    let (_app, gui, _db, _, _) = crate::live::tests::test_mailboxes()?;
    Settings::open(&gui);
    let s = gui.windows.settings.borrow().clone().unwrap();
    s.list.select_row(s.list.row_at_index(0).as_ref());
    let width = || s.fields.borrow().iter().find(|f| f.path == ["view", "reading_width"]).unwrap()
        .widget.clone().downcast::<gtk::DropDown>().unwrap();
    assert_eq!(width().selected(), 0);
    width().set_selected(2);
    let field = |name: &str| {
        s.fields.borrow().iter().find(|f| f.path == ["compose", name]).unwrap()
            .widget.clone().downcast::<gtk::DropDown>().unwrap()
    };
    assert_eq!(field("reply_format").selected(), 0);
    let below = || s.fields.borrow().iter().find(|f| f.path == ["compose", "reply_below_selection"]).unwrap()
        .widget.clone().downcast::<gtk::CheckButton>().unwrap();
    assert!(!below().is_active());
    field("format").set_selected(1);
    for (index, value) in [(1, ReplyFormat::Plain), (2, ReplyFormat::Rich), (0, ReplyFormat::Original)] {
        below().set_active(index != 0);
        field("reply_format").set_selected(index);
        s.save();
        let cfg = s.on_disk_config().unwrap();
        assert_eq!(cfg.compose.format, Format::Rich);
        assert_eq!(cfg.view.reading_width, thurn_core::config::ReadingWidth::Wide);
        assert_eq!(gui.cfg().view.reading_width, cfg.view.reading_width);
        assert_eq!(width().selected(), 2);
        assert_eq!(cfg.compose.reply_format, value);
        assert_eq!(cfg.compose.reply_below_selection, index != 0);
        assert_eq!(below().is_active(), index != 0);
        assert_eq!(gui.cfg().compose.reply_format, value);
        assert_eq!(field("reply_format").selected(), index);
    }
    Ok(())
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn notification_privacy_settings() -> anyhow::Result<()> {
    let (_app, gui, ..) = crate::live::tests::test_mailboxes()?;
    Settings::open(&gui);
    let s = gui.windows.settings.borrow().clone().unwrap();
    s.list.select_row(s.list.row_at_index(0).as_ref());
    let check = |name: &str| s.fields.borrow().iter().find(|f| f.path == ["view", name]).unwrap()
        .widget.clone().downcast::<gtk::CheckButton>().unwrap();
    assert!(!check("private_notifications").is_active());
    assert!(!check("private_notifications").is_sensitive());
    let mode = || s.fields.borrow().iter().find(|f| f.path == ["view", "notify"]).unwrap()
        .widget.clone().downcast::<gtk::DropDown>().unwrap();
    let delay = || s.fields.borrow().iter().find(|f| f.path == ["compose", "undo_send_seconds"]).unwrap()
        .widget.clone().downcast::<gtk::DropDown>().unwrap();
    assert_eq!(delay().selected(), 2);
    delay().set_selected(5);
    assert_eq!(mode().selected(), 2);
    mode().set_selected(1);
    assert!(check("vip_verified").is_sensitive());
    check("vip_verified").set_active(true);
    assert!(check("private_notifications").is_sensitive());
    check("private_notifications").set_active(true);
    s.save();
    assert!(s.on_disk_config().unwrap().view.private_notifications);
    assert!(gui.cfg().view.private_notifications);
    assert!(gui.cfg().view.vip_only && gui.cfg().view.vip_verified && gui.cfg().view.notify);
    assert_eq!(gui.cfg().compose.undo_delay().as_secs(), 60);
    delay().set_selected(0);
    mode().set_selected(2);
    s.save();
    assert!(check("private_notifications").is_active() && !check("private_notifications").is_sensitive());
    assert!(!gui.cfg().view.notify && gui.cfg().compose.undo_delay().is_zero());
    s.window.close();
    gui.window.close();
    Ok(())
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn calendar_destinations() -> anyhow::Result<()> {
    use thurn_core::calendar::{create_collection, CollectionKind::{Events, Tasks}};
    let (_app, gui, _db, ..) = crate::live::tests::test_mailboxes()?;
    let acct = gui.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
    let create = |kind, name| thurn_core::send::block_on(create_collection(&acct, &gui.paths, kind, None, name, ""));
    let calendar = create(Events, "Appointments")?;
    let list = create(Tasks, "Errands")?;
    Settings::open(&gui);
    let s = gui.windows.settings.borrow().clone().unwrap();
    s.list.select_row(s.list.row_at_index(0).as_ref());
    let field = |name: &str| s.fields.borrow().iter().find(|f| f.path == ["calendar", name]).unwrap()
        .widget.clone().downcast::<gtk::DropDown>().unwrap();
    for name in ["default_calendar", "default_task_list"] {
        let d = field(name);
        assert_eq!(d.model().unwrap().n_items(), 2);
        d.set_selected(1);
    }
    s.save();
    let cfg = s.on_disk_config().unwrap();
    assert_eq!(cfg.calendar.default_calendar, Some(calendar.preference_key()));
    assert_eq!(cfg.calendar.default_task_list, Some(list.preference_key()));
    assert_eq!(field("default_task_list").selected(), 1);
    field("default_task_list").set_selected(0);
    s.save();
    assert!(gui.cfg().calendar.default_task_list.is_none());
    assert_eq!(gui.cfg().calendar.default_calendar, cfg.calendar.default_calendar);
    Ok(())
}

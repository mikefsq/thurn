//! GTK4 desktop mail window with folder navigation, search, message list, and preview.
//! Uses thurn-core for mail operations and thurn-render for message display.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod addressbook;
mod background;
#[cfg(target_os = "linux")]
mod tray;
#[cfg(all(unix, not(target_os = "macos")))]
mod badge;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as badge;
mod bulk;
mod calact;
mod jobs;
mod calendar;
mod vcalendar;
mod vault;
mod complete;
mod connectivity;
mod dispatch;
mod contactform;
mod compose;
mod invitebar;
#[cfg(has_webkit)]
mod compare;
mod extra;
mod folders;
mod folder_cache;
use folder_cache::{Key as FolderKey, Stamp};
use theme::application_style;
#[cfg(has_html_view)]
#[cfg_attr(target_os = "macos", path = "macos_html.rs")]
#[cfg_attr(windows, path = "windows_html.rs")]
mod htmlview;
#[cfg(has_html_view)]
mod html_api;
#[cfg(all(has_html_view, any(test, windows, target_os = "macos")))]
#[cfg_attr(test, allow(dead_code))]
mod overlay;
mod list;
mod lazy_drag;
mod live;
mod menus;
mod marks;
mod msgwin;
mod preview;
mod profile;
mod reader;
mod richtext;
mod settings;
mod scans;
mod spell;
mod theme;
mod tools;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use thurn_core::compose::OriginalMessage;
use thurn_core::Paths;
use thurn_core::config::{Config, DefaultView};
use thurn_core::store::{self, Folder, Row, Store};
use thurn_core::sync::{Cmd, Engine, Event};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PRIVACY_URL: &str = "https://www.6l6.us/thurn/privacy/";

// Accept Control as well as Command on macOS.
#[cfg(target_os = "macos")]
const SHORTCUT: gdk::ModifierType = gdk::ModifierType::CONTROL_MASK.union(gdk::ModifierType::META_MASK);
#[cfg(not(target_os = "macos"))]
const SHORTCUT: gdk::ModifierType = gdk::ModifierType::CONTROL_MASK;

/// Sending waits this long, with Undo in the status bar.
const UNDO_SEND: Duration = Duration::from_secs(10);


struct Pending {
    due: Instant,
    draft: thurn_core::compose::Draft,
    window: Rc<compose::Compose>,
}

const CSS: &str = r#"
/* Breeze uses padding to offset negative margins on the title-bar buttons. */
:not(windowcontrols) > button, entry, togglebutton { border-radius: 2px; min-height: 24px; padding: 1px 8px; }
text > placeholder { font-style: italic; opacity: 0.65; }
.toolbar { padding: 3px 6px; border-bottom: 1px solid alpha(currentColor, 0.15); }
.toolbar button { padding: 1px 6px; }
.searchbar { padding: 4px 6px; border-bottom: 1px solid alpha(currentColor, 0.12); }
.folders row { min-height: 0; padding: 4px 6px; }
.folders row:first-child { margin-bottom: 8px; }
.folders row.insert-before { box-shadow: inset 0 2px #0a84ff; }
.folders row.insert-after { box-shadow: inset 0 -2px #0a84ff; }
.folders .count { font-size: smaller; opacity: 0.85; }
.folders .account { font-weight: bold; }
columnview.messages, columnview.messages > listview { background-color: transparent; }
columnview.messages row { min-height: 0; }
.folders row:hover:not(:selected), columnview.messages row:hover:not(:selected) { background-color: alpha(#808080, 0.18); }
columnview.messages row cell { padding: 2px 6px; }
columnview.messages button.message-flag {
    min-height: 0; min-width: 0; padding: 0; margin: 0; border: none; box-shadow: none;
    background: transparent;
}
columnview.messages button.message-flag > label { font-size: 17px; }
columnview.messages row:selected button.message-flag.marked > label { text-shadow: 0 0 2px white; }
columnview.messages .flag-title > box > label { font-size: 19px; font-weight: normal; }
columnview.messages button.message-flag:not(.marked) { opacity: 0; }
columnview.messages button.message-flag:not(.marked):hover,
columnview.messages button.message-flag:not(.marked):focus-visible { opacity: 0.65; }
columnview.messages .priority-high { color: #ef5350; font-weight: bold; }
columnview.messages row:selected .priority-high { color: inherit; }
.unread { font-weight: bold; }
.dim { opacity: 0.6; }
.thread-arrow { -gtk-icon-size: 1.15em; min-width: 1.4em; }
.monospace { font-family: monospace; }
.warn { color: @warning_color; }
.bad, columnview.flags-hidden .flagged { color: @error_color; }
.newsender { color: @theme_selected_bg_color; }
row:selected .newsender, row:selected .warn, row:selected .bad, columnview.flags-hidden row:selected .flagged { color: inherit; }
.msg-header { padding: 8px 12px 6px 12px; }
.msg-header .sender { font-weight: bold; }
.msg-header .subject { font-size: 1.3em; font-weight: bold; margin-top: 4px; }
.verified { color: @success_color; }
.banner { padding: 3px 12px; }
.banner.good { background: alpha(@success_color, 0.18); }
.banner.warn { background: alpha(@warning_color, 0.25); color: inherit; }
.banner.bad { background: alpha(@error_color, 0.30); color: inherit; }
.invite-bar { padding: 6px 12px; background: alpha(#3b82f6, 0.14); border-top: 1px solid alpha(#3b82f6, 0.35); }
.msg-tools { padding: 3px 12px; border-top: 1px solid alpha(currentColor, 0.12); border-bottom: 1px solid alpha(currentColor, 0.12); }
menubutton.warn > button { color: @warning_color; }
.attach-bar { padding: 3px 12px; border-bottom: 1px solid alpha(currentColor, 0.12); }
.attachments { padding: 4px 0; }
.attachment { padding: 3px 8px; border: 1px solid alpha(currentColor, 0.2); }
textview.body, textview.body text { font-family: monospace; }
.statusbar { padding: 2px 8px; border-top: 1px solid alpha(currentColor, 0.15); font-size: smaller; }
columnview.messages > header, .message-header-gutter {
    background: alpha(currentColor, 0.07);
    border-bottom: 1px solid alpha(currentColor, 0.3);
}
columnview.messages > header > button:not(:hover):not(:active) {
    background-color: transparent;
    border-color: transparent;
}
columnview.messages > header > button {
    padding: 3px 6px;
    border-radius: 0;
    border-left-color: transparent;
    border-right-color: transparent;
    box-shadow: none;
}
columnview.messages .icon-column sort-indicator.unsorted {
    -gtk-icon-size: 0;
    min-width: 0;
    margin: 0;
}
columnview.messages > header > button:not(:first-child), .column-grip {
    background-image: linear-gradient(alpha(currentColor, 0.28), alpha(currentColor, 0.28));
    background-repeat: no-repeat;
    background-size: 1px 55%;
    background-origin: border-box;
    background-position: left center;
}
.column-grip { background-position: right center; }
.column-grip:hover, .column-grip.dragging {
    background-image: linear-gradient(#0a84ff, #0a84ff);
    background-size: 3px 55%;
}
.statusbar.error { color: @error_color; }
.links { padding: 8px; }
.conversation { padding: 6px 12px 12px 12px; border-top: 1px solid alpha(currentColor, 0.15); }
.conv-title { font-weight: bold; opacity: 0.8; margin: 4px 0; }
.conv-item { padding: 1px 0; }
.section-title { font-weight: bold; margin-top: 10px; border-bottom: 1px solid alpha(currentColor, 0.15); padding-bottom: 2px; }
"#;

#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    AllInboxes,
    Folder(i64),
}

fn add_action(map: &impl IsA<gio::ActionMap>, gui: &Rc<Gui>, name: &str, f: impl Fn(&Rc<Gui>) + 'static) {
    let action = gio::SimpleAction::new(name, None);
    let weak = Rc::downgrade(gui);
    action.connect_activate(move |_, _| if let Some(g) = weak.upgrade() { f(&g) });
    map.add_action(&action);
}

fn context_popover(menu: &gio::Menu, parent: &impl IsA<gtk::Widget>) -> gtk::PopoverMenu {
    let pop = gtk::PopoverMenu::from_model_full(menu, gtk::PopoverMenuFlags::NESTED);
    pop.set_parent(parent);
    pop.set_has_arrow(false);
    let p = pop.clone();
    parent.connect_destroy(move |_| p.unparent());
    pop
}

fn popup_at(pop: &gtk::PopoverMenu, from: &gtk::Widget, to: &impl IsA<gtk::Widget>, x: f64, y: f64) {
    let at = from.compute_point(to, &gtk::graphene::Point::new(x as f32, y as f32)).unwrap_or(gtk::graphene::Point::new(0.0, 0.0));
    pop.set_pointing_to(Some(&gdk::Rectangle::new(at.x() as i32, at.y() as i32, 1, 1)));
    pop.popup();
}

pub(crate) type GuiAction = Box<dyn Fn(&Rc<Gui>)>;
/// A step of a scripted demo: when (ms), and what (with the screenshot folder).
pub(crate) type DemoStep = (u64, Box<dyn Fn(&Rc<Gui>, &std::path::Path)>);

/// Window layout and view settings, remembered in gui-state.
#[derive(Default)]
struct UiState {
    compose_headers: Vec<String>,
    widths: Vec<(String, i32)>,
    sort: Option<(String, bool)>,
    folders_pane: Option<i32>,
    preview_pane: Option<i32>,
    size: Option<(i32, i32)>,
    collapsed: HashSet<Vec<String>>,
    view: Option<(String, String)>,
    threads: bool,
    hidden: Vec<String>,
    /// Message text size (1.0 = as the theme has it).
    zoom: f64,
    interface_points: Option<i32>,
    #[cfg(target_os = "macos")]
    hide_menu_bar: bool,
    account_order: Vec<String>,
    /// Optional columns switched on (Recipients, Size, Tags, Account).
    extra: Vec<String>,
    order: Vec<String>,
}

const OPTIONAL_COLUMNS: [&str; 4] = ["to", "size", "tags", "account"];

impl UiState {
    fn load(path: &std::path::Path) -> Self {
        let mut s = UiState { threads: true, zoom: 1.0, ..Default::default() };
        let Ok(text) = std::fs::read_to_string(path) else { return s };
        let mut layout_version = 1;
        for line in text.lines() {
            let Some((k, v)) = line.split_once(" = ") else { continue };
            match k {
                k if k.starts_with("width.") => {
                    if let Ok(w) = v.parse() {
                        s.widths.push((k[6..].to_string(), w));
                    }
                }
                "sort" => s.sort = v.split_once(' ').map(|(c, d)| (c.to_string(), d == "asc")),
                "pane.folders" => s.folders_pane = v.parse().ok(),
                "pane.preview" => s.preview_pane = v.parse().ok(),
                "size" => s.size = v.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))),
                "collapsed" => {
                    s.collapsed.insert(v.split('\u{1f}').map(str::to_string).collect());
                }
                "view" => s.view = v.split_once('\u{1f}').map(|(a, n)| (a.to_string(), n.to_string())),
                "threads" => s.threads = v == "on",
                "hidden" => s.hidden = v.split(',').filter(|c| !c.is_empty()).map(str::to_string).collect(),
                "zoom" => s.zoom = v.parse::<f64>().ok().filter(|z| (0.5..=3.0).contains(z)).unwrap_or(1.0),
                #[cfg(target_os = "macos")]
                "interface_text_size" | "list_text_size" => s.interface_points = macos::legacy_points(v),
                "interface_points" => s.interface_points = v.parse().ok().filter(|n| (theme::MIN_PT..=theme::MAX_PT).contains(n)),
                #[cfg(target_os = "macos")]
                "hide_menu_bar" => s.hide_menu_bar = v == "true",
                "sidebar_account" => s.account_order.push(v.to_owned()),
                "compose.headers" => s.compose_headers = v.split(',').filter(|c| !c.is_empty()).map(str::to_owned).collect(),
                "columns" => s.extra = v.split(',').filter(|c| !c.is_empty()).map(str::to_string).collect(),
                "column_layout" => layout_version = v.parse::<u32>().unwrap_or(1),
                "order" => s.order = v.split(',').filter(|c| !c.is_empty()).map(str::to_string).collect(),
                _ => {}
            }
        }
        // Migrate the old three-slot column once. Keep later manual rearrangements.
        if layout_version < 2 {
            s.widths.retain(|(key, _)| key != "status");
            if !s.order.is_empty() {
                s.order.retain(|key| key != "status" && key != "attach");
                s.order.insert(0, "status".into());
                s.order.push("attach".into());
            }
        }
        // Bookend the saved layout without moving any user-arranged columns.
        if layout_version < 3 && !s.order.is_empty() {
            s.order.retain(|key| key != "flag" && key != "priority");
            s.order.insert(0, "flag".into());
            s.order.push("priority".into());
        }
        s
    }

    fn save(&self, path: &std::path::Path) {
        let mut t = String::from("column_layout = 3\n");
        for (k, w) in &self.widths {
            t.push_str(&format!("width.{k} = {w}\n"));
        }
        if let Some((c, asc)) = &self.sort {
            t.push_str(&format!("sort = {c} {}\n", if *asc { "asc" } else { "desc" }));
        }
        if let Some(p) = self.folders_pane {
            t.push_str(&format!("pane.folders = {p}\n"));
        }
        if let Some(p) = self.preview_pane {
            t.push_str(&format!("pane.preview = {p}\n"));
        }
        if let Some((w, h)) = self.size {
            t.push_str(&format!("size = {w}x{h}\n"));
        }
        let mut c: Vec<String> = self.collapsed.iter().map(|k| k.join("\u{1f}")).collect();
        c.sort();
        for k in c {
            t.push_str(&format!("collapsed = {k}\n"));
        }
        if let Some((a, n)) = &self.view {
            t.push_str(&format!("view = {a}\u{1f}{n}\n"));
        }
        t.push_str(&format!("threads = {}\n", if self.threads { "on" } else { "off" }));
        t.push_str(&format!("hidden = {}\n", self.hidden.join(",")));
        t.push_str(&format!("zoom = {:.2}\n", self.zoom));
        if let Some(points) = self.interface_points {
            t.push_str(&format!("interface_points = {points}\n"));
        }
        #[cfg(target_os = "macos")]
        t.push_str(&format!("hide_menu_bar = {}\n", self.hide_menu_bar));
        for name in &self.account_order {
            t.push_str(&format!("sidebar_account = {name}\n"));
        }
        t.push_str(&format!("compose.headers = {}\n", self.compose_headers.join(",")));
        t.push_str(&format!("columns = {}\n", self.extra.join(",")));
        if !self.order.is_empty() {
            t.push_str(&format!("order = {}\n", self.order.join(",")));
        }
        if thurn_core::save_ui_state(path, &t).is_err() {
            log::warn!("cannot save {}", path.display());
        }
    }
}

#[test]
fn migrate_message_columns_once() -> std::io::Result<()> {
    let path = std::env::temp_dir().join(format!("thurn-columns-{}", glib::uuid_string_random()));
    std::fs::write(&path, "order = attach,from,status,subject,date\nwidth.status = 76\nwidth.from = 170\nhidden = attach\n")?;
    let mut state = UiState::load(&path);
    assert_eq!(state.order, ["flag", "status", "from", "subject", "date", "attach", "priority"]);
    assert_eq!(state.widths, [("from".into(), 170)]);
    assert_eq!(state.hidden, ["attach"]);
    state.order.swap(0, 6);
    state.widths.push(("status".into(), 42));
    state.save(&path);
    let saved = UiState::load(&path);
    std::fs::remove_file(path)?;
    assert_eq!(saved.order, state.order);
    assert_eq!(saved.widths, state.widths);
    Ok(())
}

#[test]
fn desktop_layout_round_trips_independently_of_reader_zoom() -> std::io::Result<()> {
    let path = std::env::temp_dir().join(format!("thurn-layout-{}", glib::uuid_string_random()));
    let mut state = UiState::load(&path);
    assert_eq!(state.interface_points, None);
    state.account_order = vec!["Personal".into(), "Work, Studio".into()];
    state.interface_points = Some(14);
    state.zoom = 1.25;
    state.save(&path);
    let saved = UiState::load(&path);
    std::fs::remove_file(path)?;
    assert_eq!(saved.account_order, state.account_order);
    assert_eq!(saved.interface_points, Some(14));
    assert_eq!(saved.zoom, 1.25);
    Ok(())
}

struct RowLoad {
    cancelled: Arc<AtomicBool>,
}

impl Drop for RowLoad {
    fn drop(&mut self) { self.cancelled.store(true, Ordering::Relaxed); }
}

struct Gui {
    reminders: calendar::reminders::Reminders,
    timer: RefCell<Option<(Instant, glib::SourceId)>>,
    cfg: RefCell<Arc<Config>>,
    account_style: gtk::CssProvider,
    calendar_timer: RefCell<Option<glib::SourceId>>,
    paths: Paths,
    store: Store,
    engine: live::LiveSync,
    connectivity: connectivity::Connectivity,
    contact_sync: connectivity::Refresh,
    invite_check_due: Cell<bool>,
    calendar_sync: connectivity::Refresh,
    rx: mpsc::Receiver<Event>,
    window: gtk::ApplicationWindow,
    #[cfg(target_os = "macos")]
    menubar: gtk::PopoverMenuBar,
    interface_points: Cell<Option<i32>>,
    mailbox_override: Cell<Option<bool>>,
    folders: folders::FolderPane,
    list: list::MessageList,
    preview: preview::Preview,
    search: gtk::SearchEntry,
    toggles: Vec<(gtk::ToggleButton, &'static str)>,
    status: gtk::Label,
    count: gtk::Label,
    list_spinner: gtk::Spinner,
    folders_paned: gtk::Paned,
    preview_paned: gtk::Paned,
    view: Cell<View>,
    threaded: Cell<bool>,
    compose_headers: RefCell<Vec<String>>,
    folder_list: RefCell<Vec<Folder>>,
    /// The message shown, its Text/HTML choice, and when it was shown.
    shown: Cell<Option<(i64, thurn_render::Choice)>>,
    shown_at: Cell<Option<Instant>>,
    /// Per-message preference for the sender's Original layout.
    original: Cell<bool>,
    /// Retain the original folder for each moved message until the undo action expires.
    last_act: RefCell<Option<(Vec<UndoMove>, Instant)>>,
    undo_act: gtk::Button,
    saved_btn: gtk::MenuButton,
    searches: RefCell<Vec<thurn_core::config::SavedSearch>>,
    /// Notify only for messages above this inbox ID watermark.
    notified_upto: Cell<i64>,
    notification_pending: Cell<bool>,
    #[cfg(unix)]
    badge: Rc<badge::Badge>,
    #[cfg(target_os = "linux")]
    tray: tray::Tray,
    quitting: Cell<bool>,
    launched: i64,
    synced_inboxes: Vec<i64>,
    /// Negative IDs identify .eml files opened outside the store.
    next_file_id: Cell<i64>,
    pub(crate) files: RefCell<std::collections::HashMap<i64, Arc<Vec<u8>>>>,
    /// what thurn has done, for Tools → Activity (and the window while open)
    manual_scan: RefCell<Option<Arc<AtomicBool>>>,
    pub(crate) activity: RefCell<std::collections::VecDeque<tools::Entry>>,
    pub(crate) activity_win: RefCell<Option<tools::ActivityWindow>>,
    pub(crate) calact_win: RefCell<Option<Rc<calact::CalActivity>>>,
    pub(crate) menu_state: menus::State,
    pub(crate) abook: RefCell<Option<Rc<addressbook::AddressBook>>>,
    pub(crate) calwin: RefCell<Option<Rc<calendar::CalendarWin>>>,
    /// Time the status display independently of the activity history.
    status_at: Cell<Instant>,
    /// the message pane's measured background color (Clean is drawn on it)
    #[cfg(has_html_view)]
    pane_bg: Cell<Option<gdk::RGBA>>,
    #[cfg(has_html_view)]
    theme_timer: Cell<Option<glib::SourceId>>,
    /// Zero delegates message-list wheel scrolling to GTK.
    pub(crate) scroll_lines: Cell<f64>,
    /// Zero uses the default scrolling step.
    pub(crate) message_lines: Cell<f64>,
    /// How HTML mail opens (Settings → General; [view] default)
    default_view_action: gio::SimpleAction,
    /// Ignore programmatic selection changes while refilling the list.
    refilling: Cell<bool>,
    /// Last store change applied to the displayed list.
    seq: Cell<i64>,
    /// message text size (View → Zoom), and the style that applies it
    zoom: Cell<f64>,
    zoom_css: gtk::CssProvider,
    contacts: thurn_core::contacts::Book,
    contacts_generation: Cell<u64>,
    checks: thurn_core::checks::Background,
    checks_dirty: std::sync::Arc<std::sync::atomic::AtomicBool>,
    dirty_rows: Cell<bool>,
    // Number of scheduled thread-cache retries and the next GTK deadline.
    row_retry: Cell<Option<(usize, Instant)>>,
    dirty_folders: Cell<bool>,
    folder_load: Cell<bool>,
    last_folder_load: Cell<Instant>,
    restoring_folder: Cell<bool>,
    row_load: RefCell<Option<RowLoad>>,
    weak: std::rc::Weak<Gui>,
    folder_cache: RefCell<folder_cache::Cache>,
    active_folder: RefCell<Option<(FolderKey, Stamp)>>,
    // Rows hidden before the server or Maildir confirms a move.
    pending_removals: RefCell<Vec<i64>>,
    spam_pending: RefCell<HashSet<i64>>,
    opening_cache: Arc<store::browse::OpeningCache>,
    opening_visible: Cell<bool>,
    warm_queue: RefCell<folder_cache::Warmup>,
    warm_load: Cell<bool>,
    row_context: RefCell<Option<(View, String)>>,
    select_after_load: Cell<Option<i64>>,
    last_reload: Cell<Instant>,
    state_path: std::path::PathBuf,
    collapsed: RefCell<HashSet<Vec<String>>>,
    composers: RefCell<Vec<Rc<compose::Compose>>>,
    /// Messages waiting to be sent, and the status bar's Undo button.
    pending: RefCell<Vec<Pending>>,
    undo: gtk::Button,
    settings: RefCell<Option<Rc<settings::Settings>>>,
    restart_requested: Cell<bool>,
    archive_request: RefCell<Option<thurn_core::store::verify::Request>>,
    quit_after_compose: Cell<bool>,
    message_windows: RefCell<Vec<std::rc::Weak<msgwin::MessageWindow>>>,
    /// The message's own HTML, rendered (cleaned, nothing can load).
    #[cfg(has_html_view)]
    html: htmlview::HtmlView,
}

impl Gui {
    fn cfg(&self) -> Arc<Config> { self.cfg.borrow().clone() }

    fn pim_config(&self) -> Config {
        Config::load(&self.paths.config_file).unwrap_or_else(|_| self.cfg().as_ref().clone())
    }

    fn account_of(&self, fid: i64) -> Option<String> {
        self.folder_list.borrow().iter().find(|f| f.id == fid).map(|f| f.account.clone())
    }

    fn view_folders(&self) -> Vec<i64> {
        match self.view.get() {
            View::AllInboxes => self.folder_list.borrow().iter().filter(|f| f.special.as_deref() == Some("inbox") && self.cfg().mailbox_names().any(|a| a == f.account)).map(|f| f.id).collect(),
            View::Folder(id) => vec![id],
        }
    }

    fn set_status(&self, text: &str, error: bool) {
        extra::show_status(&self.status, text, error);
        self.status_at.set(Instant::now());
        self.wake_at(self.status_at.get() + Duration::from_secs(if error { 15 } else { 5 }));
    }

    fn reload_folders(&self) {
        if self.folder_load.replace(true) {
            self.dirty_folders.set(true);
            return;
        }
        let paths = self.paths.clone();
        let weak = self.weak.clone();
        self.last_folder_load.set(Instant::now());
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || Store::open_reader(&paths).and_then(|store| store.folders())).await;
            let Some(gui) = weak.upgrade() else { return };
            gui.folder_load.set(false);
            if gui.dirty_folders.get() { dispatch::wake(); }
            match result {
                Ok(Ok(folders)) => {
                    gui.apply_folders(folders);
                    gui.notify_new_mail();
                }
                Ok(Err(e)) => gui.set_status(&format!("Folders: {e:#}"), true),
                Err(_) => gui.set_status("Folder loader stopped", true),
            }
        });
    }

    fn apply_folders(&self, mut folders: Vec<Folder>) {
        let cfg = self.cfg();
        let enabled: std::collections::HashSet<_> = cfg.mailbox_names().collect();
        folders.retain(|f| enabled.contains(f.account.as_str()));
        let previous = self.view_folders();
        *self.list.mailboxes.borrow_mut() =
            folders.iter().map(|f| (f.id, (self.short_mailbox(f), self.cfg().account_color(&f.account)))).collect();
        *self.list.sent_folders.borrow_mut() =
            folders.iter().filter(|f| matches!(f.special.as_deref(), Some("sent" | "drafts"))).map(|f| f.id).collect();
        *self.folder_list.borrow_mut() = folders;
        let nodes = thurn_core::folder_tree::build(&self.cfg(), &self.folder_list.borrow());
        // Restore expansion from the currently displayed tree.
        let now_collapsed = self.folders.collapsed();
        if !now_collapsed.is_empty() || self.folders.selected().is_some() {
            *self.collapsed.borrow_mut() = now_collapsed;
        }
        let select = self.folders.selected().map(|n| n.key).filter(|key| nodes.iter().any(|n| n.key == *key)).or_else(|| {
            match self.view.get() {
                View::AllInboxes => Some(vec![]),
                View::Folder(id) => nodes.iter().find(|n| n.folder == Some(id)).map(|n| n.key.clone()),
            }
        });
        let select = select.unwrap_or_else(|| { self.view.set(View::AllInboxes); vec![] });
        self.restoring_folder.set(true);
        self.folders.set(nodes, &self.collapsed.borrow(), Some(&select));
        self.restoring_folder.set(false);
        if self.row_context.borrow().is_none() || previous != self.view_folders() {
            self.reload_rows();
        }
        self.plan_folder_warmup();
        let unread = self.folders.inbox_unread();
        #[cfg(unix)]
        self.badge.update(cfg.view.unread_badge, unread);
        self.window.set_title(Some(&if unread > 0 { format!("thurn — {unread} unread") } else { "thurn".to_string() }));
    }

    fn notify_new_mail(&self) {
        if !self.cfg().view.notify || self.notification_pending.replace(true) { return; }
        let weak = self.weak.clone();
        glib::timeout_add_local_once(std::time::Duration::from_secs(3), move || {
            if let Some(gui) = weak.upgrade() {
                gui.notification_pending.set(false);
                gui.send_mail_notification();
            }
        });
    }

    fn send_mail_notification(&self) {
        let upto = self.notified_upto.get();
        let Ok(max) = self.store.max_message_id() else { return };
        if max <= upto { return; }
        let since = jiff::Timestamp::now().as_second() - 86_400;
        let Ok(new) = self.store.new_inbox_mail(upto, max, since, self.launched, &self.synced_inboxes) else { return };
        self.notified_upto.set(max);
        let Some((id, sender, subject)) = new.first() else { return };
        let Some(app) = self.window.application() else { return };
        let (title, body) = if new.len() == 1 {
            (format!("New mail from {sender}"), subject.to_string())
        } else {
            let count = if new.len() == 51 { "More than 50".into() } else { new.len().to_string() };
            let names: Vec<&str> = new.iter().take(4).map(|(_, s, _)| s.as_str()).collect();
            (format!("{count} new messages"), format!("From {}{}", names.join(", "), if new.len() > 4 { ", …" } else { "" }))
        };
        notify(&app, &format!("mail-{id}"), &title, &body, Some(*id));
    }

    /// Only activating a notification navigates. Use the message's current
    /// folder in case a rule moved it after the notification was sent.
    pub(crate) fn show_message(&self, id: i64) {
        self.window.present();
        let Ok(Some(fid)) = self.store.folder_of(id) else {
            return self.set_status("This message is no longer available.", false);
        };
        // Apply the sidebar selection and clear any filters as one navigation.
        self.restoring_folder.set(true);
        if !self.folders.select_folder(fid) {
            self.restoring_folder.set(false);
            return self.set_status("This mailbox is no longer available.", false);
        }
        self.search.set_text("");
        for (toggle, _) in &self.toggles {
            toggle.set_active(false);
        }
        self.restoring_folder.set(false);
        self.view.set(View::Folder(fid));
        if self.row_load.borrow().is_none()
            && self.row_context.borrow().as_ref().is_some_and(|(view, q)| *view == self.view.get() && q.is_empty())
            && self.list.contains_id(id)
        {
            self.list.go_to(id);
            return;
        }
        self.load_rows(&[], Some(id));
    }

    pub(crate) fn open_mailto(self: &Rc<Self>, uri: &str) {
        let Some((to, subject, body)) = thurn_core::compose::parse_mailto(uri) else { return };
        let Some(account) = self.mail_account_for(self.list.selected().map(|r| r.folder_id)) else { return };
        let Ok(mut d) = thurn_core::compose::Draft::new(&self.cfg(), &account) else { return };
        let query = uri.split_once('?').map(|(_, q)| q).unwrap_or("");
        for kv in query.split('&') {
            if let Some((k, v)) = kv.split_once('=')
                && k.eq_ignore_ascii_case("cc")
            {
                d.cc = thurn_core::compose::parse_addrs(&v.replace("%40", "@").replace("%20", " "));
            }
        }
        d.to = thurn_core::compose::parse_addrs(&to);
        d.subject = subject;
        if !body.is_empty() {
            d.body = format!("{body}{}", d.body);
        }
        self.window.present();
        compose::Compose::open(self, d, None, None);
    }

    fn show_sent_copies(self: &Rc<Self>, id: i64, anchor: &gtk::Widget) {
        use thurn_core::compose::SentAction;
        let copies = match self.store.sent_history(id) {
            Ok(rows) => rows.into_iter().filter(|(_, r)| self.account_of(r.folder_id)
                .is_some_and(|account| self.is_mail_account(&account))).collect::<Vec<_>>(),
            Err(e) => return self.set_status(&format!("Could not look up sent messages: {e}"), true),
        };
        let popover = gtk::Popover::new();
        // Return focus to this row when the picker closes so GTK keeps its scroll position.
        crate::extra::attach_popover(&popover, anchor, None);
        let choices = gtk::Box::new(gtk::Orientation::Vertical, 2);
        if copies.is_empty() {
            choices.append(&gtk::Label::new(Some("No matching sent copy is available.")));
        }
        for (action, row) in copies {
            let kind = match action { SentAction::Reply => "Reply", SentAction::Forward => "Forward" };
            let label = gtk::Label::builder().label(format!("{kind}  ·  {}  ·  {}", full_date(row.date), row.recipients))
                .xalign(0.0).max_width_chars(64).ellipsize(gtk::pango::EllipsizeMode::End).build();
            let choice = gtk::Button::builder().child(&label).tooltip_text(&row.subject).build();
            let (gui, pop) = (self.weak.clone(), popover.downgrade());
            choice.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() { pop.popdown(); }
                if let Some(gui) = gui.upgrade() { msgwin::MessageWindow::open_related(&gui, row.clone()); }
            });
            choices.append(&choice);
        }
        popover.set_child(Some(&gtk::ScrolledWindow::builder().child(&choices).max_content_height(360)
            .propagate_natural_height(true).propagate_natural_width(true).build()));
        popover.popup();
    }

    /// Display external .eml files without importing them.
    pub(crate) fn open_eml(self: &Rc<Self>, path: &std::path::Path) {
        let path = path.to_owned();
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let file = path.clone();
            let result = gio::spawn_blocking(move || std::fs::read(file)).await;
            let Some(g) = weak.upgrade() else {return};
            match result {
                Ok(Ok(raw)) => g.show_eml(raw),
                _ => g.set_status(&format!("can't read {}", path.display()), true),
            }
        });
    }

    fn show_eml(self: &Rc<Self>, raw: Vec<u8>) {
        let id = self.next_file_id.get();
        self.next_file_id.set(id - 1);
        let msg = mail_parser::MessageParser::default().parse_headers(&raw);
        let row = Row {
            id,
            folder_id: 0,
            date: msg.as_ref().and_then(|m| m.date()).map(|d| d.to_timestamp()).unwrap_or(0),
            sender: msg.as_ref().and_then(|m| m.from()).and_then(|a| a.first()).and_then(|a| a.name().or(a.address())).unwrap_or("").to_string(),
            subject: msg.as_ref().and_then(|m| m.subject()).unwrap_or("").to_string(),
            flags: store::SEEN,
            draft_schedule: None,
            sent_actions: 0,
            latest_sent_action: None,
            has_body: true,
            message_id: msg.as_ref().and_then(|m| m.message_id()).map(str::to_string),
            refs: String::new(),
            check: 0,
            new_sender: false,
            attachment: false,
            flag_color: Default::default(),
            priority: Default::default(),
            keywords: String::new(),
            recipients: msg.as_ref().and_then(|m| m.to()).and_then(|a| a.first()).and_then(|a| a.address()).unwrap_or("").to_string(),
            size: 0,
        };
        self.files.borrow_mut().insert(id, Arc::new(raw));
        msgwin::MessageWindow::open(self, row);
    }

    fn account_label(&self, key: &str) -> String {
        self.cfg().account_label(key).to_owned()
    }

    fn short_mailbox(&self, f: &Folder) -> String {
        let label = self.account_label(&f.account);
        if f.special.as_deref() == Some("inbox") { label } else { format!("{label}/{}", f.name) }
    }

    /// The query from the search box and the toggles.
    fn query(&self) -> String {
        let mut q = self.cfg().resolve_search(self.search.text().trim());
        for (t, term) in &self.toggles {
            if t.is_active() {
                q.push(' ');
                q.push_str(term);
            }
        }
        q.trim().to_string()
    }

    fn reload_rows(&self) {
        self.load_rows(&[], None);
    }

    /// Omit pending moves and resolve explicit navigation on either load path.
    fn load_rows(&self, hide: &[i64], target: Option<i64>) {
        self.row_retry.set(None);
        self.row_load.borrow_mut().take();
        if !self.pending_removals.take().is_empty() {
            // Never cache a speculative view after leaving the folder.
            self.active_folder.take();
        }
        self.pending_removals.borrow_mut().extend_from_slice(hide);
        let q = self.query();
        let context = (self.view.get(), q.clone());
        let switched = self.row_context.borrow().as_ref() != Some(&context);
        if switched {
            self.opening_visible.set(false);
            *self.row_context.borrow_mut() = Some(context);
        }
        if switched || target.is_some() {
            self.select_after_load.set(target);
        }
        let everywhere = q.split_whitespace().any(|w| w.starts_with("in:") || w.starts_with("account:"));
        if let Some(c) = self.list.column("mailbox") {
            c.set_visible(self.mailbox_override.get().unwrap_or(everywhere || self.view.get() == View::AllInboxes));
        }
        let spec = self.folder_key(self.view_folders());
        let key = (q.is_empty() && hide.is_empty()).then(|| spec.clone());
        self.dirty_rows.set(false);
        if switched {
            let cached = key.as_ref().and_then(|k| self.folder_cache.borrow_mut().take(k));
            if let Some((previous, mut stamp)) = self.active_folder.take() {
                stamp.seq = self.seq.get();
                self.folder_cache.borrow_mut().put(previous, self.list.save_view(), stamp);
            }
            self.refilling.set(true);
            if let Some((view, mut stamp)) = cached {
                self.list.switch_view(Some(view), target.is_none());
                self.seq.set(stamp.seq);
                let latest = self.store.change_seq().ok();
                let revision = self.store.folder_revision(&spec.folders).ok();
                let unchanged = revision == Some(stamp.revision);
                if unchanged && let Some(seq) = latest {
                    self.seq.set(seq);
                }
                // Folder labels can change without a message log entry.
                let date_order = matches!(spec.sort, None | Some((thurn_core::store::browse::SortKey::Date, _)));
                if unchanged || (date_order && self.try_refresh_rows()) {
                    stamp.seq = self.seq.get();
                    stamp.count = self.list.total();
                    if self.row_retry.get().is_none() {
                        stamp.revision = revision.unwrap_or(stamp.revision);
                    }
                    self.count.set_text(&format!("{} messages", stamp.count));
                    self.list_spinner.stop();
                    self.last_reload.set(Instant::now());
                    *self.active_folder.borrow_mut() = Some((spec, stamp));
                    if let Some(id) = self.select_after_load.take() {
                        self.list.go_to(id);
                    }
                    self.refilling.set(false);
                    self.show_selected(false);
                    self.warm_next();
                    return;
                }
            }
            self.list.switch_view(None, false);
            self.refilling.set(false);
            self.show_selected(false);
        }
        self.count.set_text("Loading messages…");
        self.list_spinner.start();
        *self.row_load.borrow_mut() = Some(self.start_load(spec, key, q, everywhere, hide.to_vec(), switched));
    }

    fn whole_list_ready(&self) -> bool {
        if self.opening_visible.get() {
            self.set_status("This command needs the full message list.", false);
            return false;
        }
        true
    }

    fn row_refresh_due(&self) -> Instant {
        self.row_retry.get().map_or_else(|| self.last_reload.get() + Duration::from_millis(700), |(_, due)| due)
    }

    /// Apply changes since the last list refresh. Rebuild when the current view cannot incorporate
    /// them in place.
    pub(crate) fn refresh_rows(&self) {
        if self.row_load.borrow().is_some() { self.dirty_rows.set(true); return; }
        if self.row_retry.get().is_some_and(|(_, due)| Instant::now() < due) { return; }
        self.refilling.set(true);
        let ok = self.query().is_empty() && self.try_refresh_rows();
        self.refilling.set(false);
        if !ok {
            self.reload_rows();
        } else if self.row_retry.get().is_none() {
            self.show_selected(false);
        }
    }

    /// Replay changes on both active and recently parked models. The caller
    /// suppresses selection callbacks until all positions are consistent.
    fn try_refresh_rows(&self) -> bool {
        let retries = self.row_retry.take().map_or(0, |(n, _)| n);
        let pending = self.pending_removals.take();
        if !pending.is_empty() {
            // An offline or rejected move need not write a change-log entry.
            let folders = self.view_folders();
            if pending.iter().any(|id| match self.store.folder_of(*id) {
                Ok(Some(folder)) => folders.contains(&folder),
                Ok(None) => false,
                Err(_) => true,
            }) && !self.list.unhide(&pending) {
                return false;
            }
        }
        if self.list.is_paged() {
            match self.list.refresh_paged(self.seq.get()) {
                Ok(Some(seq)) => {
                    self.count.set_text(&format!("{} messages", self.list.total()));
                    self.seq.set(seq);
                    self.dirty_rows.set(false);
                    self.last_reload.set(Instant::now());
                    return true;
                }
                Ok(None) => {}
                Err(error) => {
                    if self.list.uses_shared_order()
                        && let Some(delay) = store::browse::thread_patch_retry(&error, retries)
                    {
                        // The failed transaction has rolled back. Keep the old
                        // model and sequence until the next successful refresh.
                        let due = Instant::now() + delay;
                        self.row_retry.set(Some((retries + 1, due)));
                        self.dirty_rows.set(true);
                        self.wake_at(due);
                        return true;
                    }
                    log::warn!("Refreshing message pages: {error:#}");
                }
            }
            return false;
        }
        let t0 = Instant::now();
        let Ok(Some((seq, ids))) = self.store.changes_since(self.seq.get(), 500) else { return false };
        self.dirty_rows.set(false);
        self.last_reload.set(Instant::now());
        if ids.is_empty() {
            self.seq.set(seq);
            return true;
        }
        // In-place updates locate each changed id in the displayed model. A
        // large burst is cheaper to rebuild off-thread than to scan it per id.
        if ids.len().saturating_mul(self.list.len() as usize) > 2_000_000 {
            return false;
        }
        let folders: HashSet<i64> = self.view_folders().into_iter().collect();
        let (mut rows, mut gone) = (vec![], vec![]);
        for id in ids {
            match self.store.row(id) {
                Ok(Some(r)) if folders.contains(&r.folder_id) => rows.push(r),
                Ok(_) => gone.push(id),
                Err(_) => return false,
            }
        }
        let n = (rows.len(), gone.len());
        let keep = self.list.selection_ids(false).unwrap_or_default();
        let ok = self.list.apply(rows, &gone, self.threaded.get());
        if ok {
            let now = self.list.selection_ids(false).unwrap_or_default();
            if now != keep {
                let still: Vec<i64> = keep.iter().copied().filter(|id| !gone.contains(id)).collect();
                self.list.select_ids(&still);
            }
        }
        if !ok {
            return false;
        }
        self.seq.set(seq);
        self.count.set_text(&format!("{} messages", self.list.total()));
        log::debug!("refresh: {} changed, {} gone, in {:?}", n.0, n.1, t0.elapsed());
        true
    }

    /// Multiply the current zoom by the requested factor. Zero restores the theme size.
    pub(crate) fn zoom_by(&self, by: f64) {
        let z = if by == 0.0 { 1.0 } else { (self.zoom.get() * by).clamp(0.5, 3.0) };
        self.zoom.set(z);
        self.apply_zoom();
        self.set_status(&format!("text size {:.0}%", z * 100.0), false);
        self.save_state();
    }

    fn apply_zoom(&self) {
        self.apply_text_sizes();
        #[cfg(has_html_view)]
        self.html.set_zoom(self.zoom.get());
    }

    fn apply_text_sizes(&self) {
        let zoom = (self.zoom.get() * 100.0).round_ties_even();
        // Leave the desktop font untouched until the user chooses a size.
        // Reader zoom always follows the theme font, independent of that choice.
        let (interface, reader) = if let Some(points) = self.interface_points.get() {
            let body = f64::from(theme::font_points()) * zoom / 100.0;
            (format!("window {{ font-size: {points}pt; }}"), format!("{body}pt"))
        } else {
            (String::new(), format!("{zoom}%"))
        };
        self.zoom_css.load_from_string(&format!(
            "{interface}\ntextview.body, .conversation textview {{ font-size: {reader}; }}"
        ));
    }

    /// Toggle the selected tag as a group. Clear it only when all selected messages already carry
    /// it.
    pub(crate) fn toggle_tag(&self, n: Option<usize>) {
        if self.large_selection() {
            self.bulk_selected(bulk::Change::Tag(n), false);
            return;
        }
        let rows = self.list.selected_all();
        if rows.is_empty() {
            return;
        }
        let tags = self.cfg().tags();
        let has = |r: &Row, k: &str| r.keywords.split_whitespace().any(|x| x == k);
        let changes: Vec<(String, bool)> = match n {
            Some(i) => {
                let Some(t) = tags.get(i) else { return };
                let k = t.keyword();
                let on = !rows.iter().all(|r| has(r, &k));
                vec![(k, on)]
            }
            None => tags.iter().map(|t| (t.keyword(), false)).collect(),
        };
        self.apply_tags(rows, &changes);
    }

    fn apply_tags(&self, rows: Vec<Row>, changes: &[(String, bool)]) {
        let tags = self.cfg().tags();
        let has = |r: &Row, k: &str| r.keywords.split_whitespace().any(|x| x == k);
        for r in &rows {
            let Some(acct) = self.account_of(r.folder_id) else { continue };
            if let Ok(account) = self.cfg().account(&acct)
                && let Some(e) = changes.iter().filter(|(k, on)| *on && !has(r, k)).find_map(|(k, _)| account.validate_keyword(k).err()) {
                self.set_status(&e.to_string(), true);
                continue;
            }
            for (k, on) in changes {
                if has(r, k) != *on {
                    self.engine.send(&acct, Cmd::SetKeyword { id: r.id, keyword: k.clone(), on: *on });
                }
            }
            // Show flag edits immediately while the engine persists them.
            self.update_row(r.clone(), move |row| {
                let mut set: Vec<String> = row.keywords.split_whitespace().map(str::to_string).collect();
                for (k, on) in changes {
                    set.retain(|x| x != k);
                    if *on {
                        set.push(k.clone());
                    }
                }
                set.sort();
                row.keywords = set.join(" ");
            });
        }
        if let Some(r) = self.list.selected() {
            let mine: Vec<String> = r.keywords.split_whitespace().map(str::to_string).collect();
            self.preview.set_tags(&tags.into_iter().filter(|t| mine.contains(&t.keyword())).map(|t| (t.name, t.color)).collect::<Vec<_>>());
        }
    }

    /// The ★ menu: each saved search (click: search it; ✕: forget it), and
    /// Save This Search….
    pub(crate) fn fill_saved_searches(self: &Rc<Self>) {
        let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
        b.set_margin_start(4);
        b.set_margin_end(4);
        b.set_margin_top(4);
        b.set_margin_bottom(4);
        let searches = self.searches.borrow().clone();
        if searches.is_empty() {
            b.append(&gtk::Label::builder().label("No saved searches yet.").xalign(0.0).css_classes(["dim"]).build());
        }
        for s in searches {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            let go = gtk::Button::builder().label(&s.name).tooltip_text(&s.query).hexpand(true).css_classes(["flat"]).build();
            if let Some(l) = go.child().and_downcast::<gtk::Label>() {
                l.set_xalign(0.0);
            }
            let (g, q) = (Rc::downgrade(self), s.query.clone());
            go.connect_clicked(move |_| {
                if let Some(g) = g.upgrade() {
                    g.saved_btn.popdown();
                    g.search.set_text(&q);
                }
            });
            let rm = gtk::Button::builder().label("✕").tooltip_text("Forget this search").css_classes(["flat"]).build();
            let (g, name) = (Rc::downgrade(self), s.name.clone());
            rm.connect_clicked(move |_| {
                let Some(g) = g.upgrade() else { return };
                match thurn_core::accounts::remove_search(&g.paths.config_file, &name) {
                    Ok(c) => {
                        *g.searches.borrow_mut() = c.searches;
                        g.fill_saved_searches();
                    }
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                }
            });
            row.append(&go);
            row.append(&rm);
            b.append(&row);
        }
        b.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let save = gtk::Button::builder().label("Save This Search…").css_classes(["flat"]).build();
        let g = Rc::downgrade(self);
        save.connect_clicked(move |_| {
            let Some(g) = g.upgrade() else { return };
            g.saved_btn.popdown();
            let q = g.search.text().trim().to_string();
            if q.is_empty() {
                return g.set_status("type a search first, then save it", false);
            }
            let g2 = Rc::downgrade(&g);
            crate::extra::ask_text(g.window.upcast_ref(), "Save Search", &format!("A name for “{q}”:"), "", "Save", move |name| {
                let Some(g) = g2.upgrade() else { return };
                match thurn_core::accounts::add_search(&g.paths.config_file, &name, &q) {
                    Ok(c) => {
                        *g.searches.borrow_mut() = c.searches;
                        g.fill_saved_searches();
                        g.set_status(&format!("saved the search “{name}”"), false);
                    }
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                }
            });
        });
        b.append(&save);
        self.saved_btn.set_popover(Some(&gtk::Popover::builder().child(&b).build()));
    }

    /// The focused widget in the window in front (a message window's commands
    /// come here too).
    fn focus_widget(&self) -> Option<gtk::Widget> {
        let win = self.window.application().and_then(|a| a.active_window()).unwrap_or_else(|| self.window.clone().upcast());
        gtk::prelude::GtkWindowExt::focus(&win)
    }

    /// Run a text command on the focused text (`action`, e.g. "clipboard.copy"),
    /// or a WebKit editing command on a focused message page. False if
    /// nothing focused can do it.
    pub(crate) fn edit_focused(&self, action: &str, web: Option<&str>) -> bool {
        #[cfg(all(target_os = "macos", has_html_view))]
        if self.html.edit(action) || self.message_windows.borrow().iter()
            .filter_map(std::rc::Weak::upgrade).any(|window| window.pane().html.edit(action))
        {
            return true;
        }
        let Some(w) = self.focus_widget() else { return false };
        #[cfg(has_webkit)]
        if let Some(cmd) = web {
            let mut x = Some(w.clone());
            while let Some(c) = x {
                if let Some(v) = c.downcast_ref::<webkit6::WebView>() {
                    webkit6::prelude::WebViewExt::execute_editing_command(v, cmd);
                    return true;
                }
                x = c.parent();
            }
        }
        #[cfg(not(has_webkit))]
        let _ = web;
        let text = w.is::<gtk::Text>() || w.is::<gtk::TextView>();
        text && w.activate_action(action, None).is_ok()
    }

    fn focus_in_list(&self) -> bool {
        self.focus_widget().is_some_and(|w| w.is_ancestor(&self.list.view) || w == *self.list.view.upcast_ref::<gtk::Widget>())
    }

    /// Edit → Undo (Ctrl+Z): the last delete / archive / move, put back.
    /// A moved message is known again once its new folder has synced: ask
    /// for that, and move each back as soon as it's there.
    pub(crate) fn undo_last(self: &Rc<Self>) {
        let Some((moves, _)) = self.last_act.borrow_mut().take() else {
            return self.set_status("nothing to undo", false);
        };
        self.undo_act.set_visible(false);
        let n = moves.len();
        self.set_status(&format!("putting {n} message{} back…", if n == 1 { "" } else { "s" }), false);
        self.engine.sync_now();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let mut waiting = moves;
            for attempt in 1..=60 {
                glib::timeout_future(Duration::from_millis(500)).await;
                let Some(g) = weak.upgrade() else { return };
                let mut retry = Vec::new();
                let mut pending = std::collections::VecDeque::from(waiting);
                while !pending.is_empty() {
                    let mut accounts = HashSet::new();
                    for m in pending.drain(..pending.len().min(bulk::BATCH)) {
                        let Ok(Some(fid)) = g.store.folder_named(&m.account, &m.to) else { continue };
                        let found = match &m.key {
                            UndoKey::Local(id) => g.store.folder_of(*id).map(|f| (f == Some(fid)).then_some(*id)),
                            UndoKey::Remote(mid) => g.store.find_in_folder(fid, mid),
                        };
                        match found {
                            Ok(Some(id)) => {
                                g.engine.send(&m.account, Cmd::Act { id, source: fid, target: thurn_core::actions::Target::Folder(m.from) });
                                accounts.insert(m.account);
                            }
                            _ => retry.push(m),
                        }
                    }
                    if let Err(e) = g.wait_for_batch(accounts).await { return g.set_status(&e.to_string(), true); }
                    if !pending.is_empty() { glib::timeout_future(Duration::from_millis(1)).await; }
                }
                if retry.is_empty() { return; }
                waiting = retry;
                if attempt % 6 == 0 { g.engine.sync_now(); }
            }
            if let Some(g) = weak.upgrade() {
                g.set_status(&format!("{} message(s) couldn't be found to put back", waiting.len()), true);
            }
        });
    }

    fn update_row(&self, mut row: Row, f: impl FnOnce(&mut Row)) {
        f(&mut row);
        self.list.update(row);
    }

    fn default_view(&self) -> DefaultView {
        let state = self.default_view_action.state().expect("default view action has a state");
        DefaultView::parse(state.str().expect("default view state is a string"))
    }

    fn apply_default_view(&self, view: DefaultView) {
        self.default_view_action.set_state(&view.as_str().to_variant());
        if let Some((id, _)) = self.shown.get() {
            let (choice, original) = view.choice();
            self.original.set(original);
            self.shown.set(Some((id, choice)));
        }
    }

    pub(crate) fn show_selected_again(&self) {
        self.show_selected(true);
    }

    fn show_selected(&self, refresh: bool) {
        if !self.window.is_visible() { return; }
        let Some(row) = self.list.preview_selection() else {
            if std::env::var_os("THURN_TRACE_SELECTION").is_some() {
                eprintln!("show_selected: nothing ({} selected)\n{}", self.list.selection.selection().size(), std::backtrace::Backtrace::force_capture());
            }
            log::debug!("show_selected: nothing selected");
            self.shown.set(None);
            self.shown_at.set(None);
            let n = self.list.selection.selection().size();
            if n <= 1 {
                // select_ids clears the selection before setting it. A new
                // row may also need to page in its headers asynchronously.
                self.preview.job.cancel();
                self.preview.hold_content();
                if n == 1 {
                    return;
                }
                let weak = self.weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(g) = weak.upgrade() && g.list.selection.selection().is_empty() {
                        g.preview.show_status("No message selected");
                    }
                });
                return;
            }
            self.preview.show_status(&format!("{n} messages selected"));
            return;
        };
        let (choice, delay) = match self.shown.get() {
            Some((id, c)) if id == row.id => {
                if !refresh {
                    return;
                }
                (c, Duration::ZERO)
            }
            _ => {
                self.preview.hold_content();
                self.preview.arm_read.set(true);
                self.shown_at.set(None);
                let (choice, original) = self.default_view().choice();
                self.original.set(original);
                (choice, self.preview.job.selection_delay(Instant::now()))
            }
        };
        self.shown.set(Some((row.id, choice)));
        self.render_in(&self.main_pane(), &row, choice, None, delay);
    }

    fn main_pane(&self) -> Pane<'_> {
        Pane {
            p: &self.preview,
            #[cfg(has_html_view)]
            html: &self.html,
            original: self.original.get(),
            conversation: true,
        }
    }

    fn display_ready(self: &Rc<Self>, pane: &Pane, row: &Row, ready: reader::Ready) {
        self.engine.browsed();
        let p = pane.p;
        let report = ready.report;
        if report.partial && self.connectivity.network.online()
            && let Some(acct) = self.account_of(row.folder_id)
        {
            self.engine.send(&acct, Cmd::Complete(row.id));  // Verify signatures against the complete message bytes.
        }
        let mut lines = report.lines();
        let mut spam_warning = None;
        if row.id < 0 {
            lines.push((thurn_core::crypto::Tone::Warn, "Opened from a file: not checked like your mail".into()));
        }
        if row.id >= 0 && !matches!(ready.special.as_deref(), Some("sent" | "drafts" | "outbox"))
            && ready.missing_dmarc
        {
            lines.push((thurn_core::crypto::Tone::Warn, "No trusted DMARC result is available for this message.".into()));
        }
        match ready.checks {
            Ok(c) => {
                for f in c.findings {
                    if f.bogofilter_spam {
                        spam_warning = Some(f.text);
                    } else if f.is_malware() && matches!(&ready.scan, Some(reader::ScanBanner::Blocked(_))) {
                        // The attachment banner already names the detected files.
                        continue;
                    } else if f.level > 0 {
                        lines.push((f.tone, f.text));
                    }
                }
            }
            Err(e) => log::warn!("checks: {e:#}"),
        }
        if ready.special.as_deref() == Some("drafts") {
            use thurn_core::compose::DraftSchedule;
            match ready.schedule {
                Some(DraftSchedule::Scheduled(at)) => {
                    let message = format!("Scheduled for {}. Double-click to change the time or send now.", compose::fmt_when(at));
                    lines.insert(0, (thurn_core::crypto::Tone::Good, message));
                }
                Some(status) => lines.insert(0, (thurn_core::crypto::Tone::Warn, status.notice().unwrap_or_default().into())),
                None => {}
            }
        }
        let junk = ready.special.as_deref() == Some("junk");
        p.set_banners(&lines);
        if junk || spam_warning.is_some() {
            p.spam.show(spam_warning.as_deref().unwrap_or("This message is in Junk."), "Not Spam");
            p.banners.set_visible(true);
            let row = row.clone();
            let weak = p.spam.root.downgrade();
            p.spam.action.bind(move |_| {
                let Some(g) = GUI.with(|g| g.borrow().clone()) else { return };
                let result = (|| -> anyhow::Result<()> {
                    use anyhow::Context;
                    let destination = if junk {
                        let account = g.account_of(row.folder_id).context("unknown mail account")?;
                        let folder = g.store.special_folder(&account, "inbox")?.map(|(_, name)| name)
                            .or_else(|| g.store.folder_named(&account, "INBOX").ok().flatten().map(|_| "INBOX".to_owned()))
                            .context("this account has no Inbox")?;
                        Some(folder)
                    } else { None };
                    // Hide only the banner being clicked. Completion may belong to an old pane.
                    if let Some(bar) = weak.upgrade() { bar.set_visible(false); }
                    g.train_and_move(vec![row.clone()], false, destination.map(thurn_core::actions::Target::Folder));
                    Ok(())
                })();
                if let Err(e) = result { g.set_status(&format!("{e:#}"), true); }
            });
        }
        self.set_invite(p, self.account_of(row.folder_id), ready.invite);
        let s = ready.body;
        let embedded_html = html_enabled() && ready.has_html;
        #[cfg(all(windows, has_html_view))]
        let embedded_html = embedded_html && pane.html.available() && (!s.html || ready.page.is_some());
        p.text_btn.set_visible(s.both);
        p.html_btn.set_visible(s.both || embedded_html);
        p.original_btn.set_visible(embedded_html);
        if s.html && embedded_html && pane.original {
            p.original_btn.set_active(true);
        } else if s.html {
            p.html_btn.set_active(true);
        } else {
            p.text_btn.set_active(true);
        }
        p.browser_btn.set_sensitive(report.encrypted.is_none() && ready.has_html);
        let note = s.auto_reason.map(|r| format!("({r}: showing the HTML version)"));
        #[cfg(all(windows, has_html_view))]
        let note = if s.html && ready.page.is_none() {
            Some("HTML preview unavailable. Showing the message as text.".to_owned())
        } else { note };
        self.set_unsubscribe(p, row.folder_id, ready.list);
        let mine: Vec<&str> = row.keywords.split_whitespace().collect();
        p.set_tags(&self.cfg().tags().into_iter().filter(|t| mine.contains(&t.keyword().as_str())).map(|t| (t.name, t.color)).collect::<Vec<_>>());
        #[cfg(has_html_view)]
        let html_ready = ready.page.is_some();
        #[cfg(not(has_html_view))]
        let html_ready = false;
        if html_ready {
            #[cfg(has_html_view)]
            pane.html.fallback(p, &s.rendered);
            p.stack.set_visible_child_name("html");
        } else {
            p.stack.set_visible_child_name("text");
            p.set_text(&s.rendered, note.as_deref());
        }
        p.set_links(s.rendered.links);
        p.set_images(&ready.images);
        self.set_attachments(p, row.id, ready.items, ready.hash, report.encrypted.is_some(), ready.scan);
        if pane.conversation {
            self.set_conversation(p, row, !std::ptr::eq(p, &self.preview));
        }
        // Publish the header only after the matching body has been installed.
        p.sender.set_text(&ready.name);
        p.sender.set_tooltip_text(Some(&ready.name));
        p.address.set_text(&ready.email);
        p.address.set_tooltip_text(Some(&ready.email));
        p.to.set_text(&ready.to);
        p.date.set_text(&full_date(row.date));
        p.subject.set_text(&ready.subject);
        p.show_content();
        if std::ptr::eq(p, &self.preview) && p.arm_read.replace(false) && row.flags & store::SEEN == 0 {
            let now = Instant::now();
            self.shown_at.set(Some(now));
            self.wake_at(now + self.cfg().view.mark_read_delay());
        }
    }

    /// Lines of the message per wheel step, in the text and HTML views.
    pub(crate) fn set_message_lines(&self, n: f64) {
        self.message_lines.set(n);
        #[cfg(has_html_view)]
        htmlview::set_wheel_lines(n);
    }

    /// Animated scrolling (Settings → General): the message views, and the
    /// list and folder panes (GTK's kinetic scrolling).
    pub(crate) fn set_smooth_scrolling(&self, on: bool) {
        #[cfg(has_webkit)]
        htmlview::set_smooth_scrolling(on);
        for w in [self.list.view.upcast_ref::<gtk::Widget>(), self.folders.view.upcast_ref(), self.preview.text.upcast_ref()] {
            if let Some(sw) = w.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>() {
                sw.set_kinetic_scrolling(on);
            }
        }
    }

    /// Show the unsubscribe methods supplied by the message. Web destinations are available for
    /// copying.
    fn set_unsubscribe(&self, p: &preview::Preview, folder_id: i64, list: Option<thurn_core::compose::ListInfo>) {
        let ways = list.as_ref().map(|l| l.unsubscribe.clone()).unwrap_or_default();
        p.unsub_btn.set_visible(!ways.is_empty());
        if ways.is_empty() {
            return;
        }
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        b.add_css_class("links");
        if let Some(id) = list.as_ref().and_then(|l| l.id.clone()) {
            b.append(&gtk::Label::builder().label(format!("List: {id}")).xalign(0.0).wrap(true).css_classes(["dim"]).build());
        }
        let gui: Rc<Gui> = GUI.with(|g| g.borrow().clone()).expect("gui");
        for u in ways {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            if let Some((addr, subject, body)) = thurn_core::compose::parse_mailto(&u) {
                row.append(&gtk::Label::builder().label(format!("Email {addr}")).xalign(0.0).hexpand(true).wrap(true).build());
                let write = gtk::Button::with_label("Write It…");
                write.set_tooltip_text(Some("Draft an unsubscribe request for review"));
                let (g, mb) = (Rc::downgrade(&gui), p.unsub_btn.clone());
                write.connect_clicked(move |_| {
                    let Some(g) = g.upgrade() else { return };
                    mb.popdown();
                    let Some(account) = g.mail_account_for(Some(folder_id)) else { return };
                    match thurn_core::compose::Draft::new(&g.cfg(), &account) {
                        Ok(mut d) => {
                            d.to = thurn_core::compose::parse_addrs(&addr);
                            d.subject = if subject.is_empty() { "unsubscribe".into() } else { subject.clone() };
                            if !body.is_empty() {
                                d.body = body.clone();
                            }
                            compose::Compose::open(&g, d, None, None);
                        }
                        Err(e) => g.set_status(&format!("{e:#}"), true),
                    }
                });
                row.append(&write);
            } else {
                let l = thurn_render::links::inspect(0, "", &u);
                let text = gtk::Label::builder().xalign(0.0).hexpand(true).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).selectable(true).max_width_chars(60).build();
                let warn = l.warnings.first().map(|w| format!("\n⚠ {w}")).unwrap_or_default();
                text.set_text(&format!("Web page: {}{warn}", l.target));
                row.append(&text);
                let copy = gtk::Button::with_label("Copy Address");
                let (t, mb) = (l.target.clone(), p.unsub_btn.clone());
                copy.connect_clicked(move |b| {
                    b.clipboard().set_text(&t);
                    mb.popdown();
                });
                row.append(&copy);
            }
            b.append(&row);
        }
        b.append(&gtk::Label::builder().label("thurn never opens these; check the address first.").xalign(0.0).css_classes(["dim"]).build());
        p.unsub_btn.set_popover(Some(&gtk::Popover::builder().child(&b).build()));
    }

    #[cfg(has_html_view)]
    fn hover_link(&self, uri: Option<&str>, label: &str) {
        if let Some(uri) = uri {
            let link = thurn_render::links::inspect(0, label, uri);
            let warning = link.warnings.first().map(|w| format!("   ⚠ {w}")).unwrap_or_default();
            self.set_status(&format!("→ {}{warning}", link.target), !warning.is_empty());
        } else {
            self.set_status("", false);
        }
    }

    /// A link clicked in the rendered HTML: its destination, and Copy.
    /// Opening the destination requires an explicit click in the preview.
    pub(crate) fn show_link(&self, parent: &gtk::Widget, uri: &str, label: &str, x: f64, y: f64) {
        let l = thurn_render::links::inspect(0, label, uri);
        let b = gtk::Box::new(gtk::Orientation::Vertical, 4);
        b.add_css_class("links");
        let esc = |s: &str| glib::markup_escape_text(s).to_string();
        if !l.host.is_empty() {
            let server = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).max_width_chars(70).build();
            server.set_markup(&format!("Server  <b>{}</b>", esc(&l.host)));
            b.append(&server);
        }
        let goes = gtk::Label::builder().label(&l.target).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).selectable(true).max_width_chars(70).build();
        b.append(&goes);
        if !l.wrappers.is_empty() {
            b.append(&gtk::Label::builder().label(format!("unwrapped from {}", l.wrappers.join(", "))).xalign(0.0).css_classes(["dim"]).build());
        }
        for w in &l.warnings {
            b.append(&gtk::Label::builder().label(format!("⚠ {w}")).xalign(0.0).wrap(true).css_classes(["warn"]).build());
        }
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let status = gtk::Label::builder().xalign(0.0).hexpand(true).css_classes(["dim"]).build();
        row.append(&status);
        if let Some(open) = preview::open_link_button(&l.target) { row.append(&open); }
        let copy = gtk::Button::with_label("Copy Address");
        let t = l.target.clone();
        row.append(&copy);
        b.append(&row);
        let pop = gtk::Popover::builder().child(&b).build();
        crate::extra::attach_popover(&pop, parent, Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        copy.connect_clicked(move |b| {
            b.clipboard().set_text(&t);
            status.set_text("Address copied");
        });
        pop.popup();
        copy.grab_focus();
        goes.select_region(0, 0);
    }

    /// Selecting a conversation member opens it in the list or in a separate conversation window.
    fn set_conversation(&self, p: &preview::Preview, row: &Row, window: bool) {
        p.clear_conversation();
        if !self.threaded.get() && !window { return; }
        let id = row.id;
        let Some((_, count)) = self.list.thread_summary(id) else { return };
        if count < 2 { return; }
        let n = count - 1;
        let summary = format!("This conversation — {n} other message{}", if n == 1 { "" } else { "s" });
        let weak = self.weak.clone();
        let container = p.conversation.clone();
        p.conversation_bar.prepare(&summary, move || {
            let Some(g) = weak.upgrade() else { return };
            let others = g.list.thread_of(id).into_iter().filter(|r| r.id != id)
                .map(|r| (r.id, format!("{}   ·   {}   ·   {}", r.sender, list::short_date(r.date), r.subject), r.flags & store::SEEN == 0))
                .collect::<Vec<_>>();
            if others.is_empty() {
                container.append(&gtk::Label::new(Some("No other messages in this conversation.")));
                return;
            }
            preview::Preview::populate_conversation(&container, &others, g.paths.clone(), Rc::new(move |id| {
                if let Some(g) = weak.upgrade() {
                    if window {
                        if let Ok(Some(r)) = g.store.row(id) {
                            msgwin::MessageWindow::open_conversation(&g, r);
                        }
                    } else {
                        g.list.select_ids(&[id]);
                    }
                }
            }));
        });
        // Opening a dedicated conversation window is itself an explicit request.
        if window { p.conversation_bar.bar.set_expanded(true); }
    }

    fn set_attachments(&self, p: &preview::Preview, id: i64, items: Vec<thurn_core::attachments::Attachment>,
                       hash: String, decrypted: bool, scan: Option<reader::ScanBanner>) {
        p.clear_attachments();
        p.attachments.set_sensitive(true);
        if items.is_empty() { return; }
        let partial = items.iter().any(|a| a.on_server);
        if !partial && self.cfg().filters.virus != thurn_core::config::ClamMode::Off {
            let has_verdict = matches!(scan, None | Some(reader::ScanBanner::Blocked(_)));
            self.bind_rescan(p, id, has_verdict);
        }
        let items = Rc::new(items);
        if let Some(banner) = scan {
            self.scan_banner(p, id, hash.clone(), banner, partial, items.clone());
        }
        let total: usize = items.iter().map(|a| a.size).sum();
        let mut files: Vec<_> = items.iter().filter(|a| !a.content_type.to_ascii_lowercase().starts_with("image/")).collect();
        files.sort_by_key(|a| std::cmp::Reverse(a.size));
        let names: Vec<&str> = files.iter().take(3).map(|a| a.name.as_str()).collect();
        let count = if items.len() == 1 { "1 attachment".to_string() } else { format!("{} attachments", items.len()) };
        let more = if files.len() > 3 { ", …" } else { "" };
        let named = if names.is_empty() { String::new() } else { format!(": {}{more}", names.join(", ")) };
        let summary = format!("{count} · {}{named}", preview::size_text(total));
        let fb = p.attachments.clone();
        let weak = self.weak.clone();
        p.attach_bar.prepare(&summary, move || {
            let Some(g) = weak.upgrade() else { return };
            g.populate_attachments(&fb, id, &items, (!decrypted).then_some(hash));
        });
    }

    fn populate_attachments(&self, fb: &gtk::FlowBox, id: i64, items: &[thurn_core::attachments::Attachment], drag_hash: Option<String>) {
        let parent = fb.root().and_downcast::<gtk::Window>().unwrap_or_else(|| self.window.clone().upcast());
        for a in items {
            let (g1, g2, g3) = (self.weak.clone(), self.weak.clone(), self.weak.clone());
            let (index, name, on_server) = (a.index, a.name.clone(), a.on_server);
            let open_name = name.clone();
            let parent = parent.downgrade();
            let open_parent = parent.clone();
            let hash = drag_hash.clone();
            let tile = preview::attachment_tile(
                &a.name,
                &a.content_type,
                a.size,
                a.on_server,
                move || {
                    if let (Some(g), Some(parent)) = (g1.upgrade(), open_parent.upgrade()) {
                        g.access_attachment(&parent, id, index, &open_name, on_server, false);
                    }
                },
                move || {
                    if let (Some(g), Some(parent)) = (g2.upgrade(), parent.upgrade()) {
                        g.access_attachment(&parent, id, index, &name, on_server, true);
                    }
                },
                move || {
                    let g = g3.upgrade()?;
                    let Some(hash) = hash.clone() else {
                        g.set_status("decrypted attachments aren't written to disk for dragging; use Save As", true);
                        return None;
                    };
                    g.drag_file(id, index, on_server, hash)
                },
            );
            fb.append(&tile);
        }
    }

    fn bind_rescan(&self, p: &preview::Preview, id: i64, visible: bool) {
        p.rescan.show("Rescan Attachments").set_visible(visible);
        let weak = self.weak.clone();
        let tiles = p.attachments.downgrade();
        p.rescan.bind(move |button| {
            let Some(g) = weak.upgrade() else { return };
            if g.start_scan(scans::Target::Message { id, fetch: false, batch: true }, true) {
                button.set_sensitive(false);
                button.set_label("Rescanning…");
                if let Some(tiles) = tiles.upgrade() { tiles.set_sensitive(false); }
            }
        });
    }

    fn scan_banner(&self, p: &preview::Preview, id: i64, hash: String, banner: reader::ScanBanner, partial: bool,
                   items: Rc<Vec<thurn_core::attachments::Attachment>>) {
        let has_images = items.iter().any(|a| a.content_type.starts_with("image/"));
        p.scan.show("Attachments haven’t been scanned.", if partial { "Fetch and scan" } else { "Scan" });
        let bar = &p.scan.root;
        bar.set_css_classes(&["banner", "warn"]);
        let label = p.scan.label.clone();
        label.set_tooltip_text(None);
        let button = &p.scan.action.button;
        let blocked = move |store: &Store, hash: &str, sig: &str, bar: &gtk::Box, label: &gtk::Label| {
            let warning = thurn_core::filters::malware_warning(store, id, Some(hash), sig, &items);
            bar.set_css_classes(&["banner", "bad"]);
            label.set_text(&format!("✘  {warning}"));
            label.set_tooltip_text(Some(&warning));
        };
        p.banners.set_visible(true);
        let tiles = p.attachments.clone();
        match banner {
            reader::ScanBanner::Pending => tiles.set_sensitive(false),
            reader::ScanBanner::Unavailable => {
                label.set_text("ClamAV is unavailable. Opening or saving an unscanned attachment requires confirmation.");
            }
            reader::ScanBanner::Blocked(signature) => {
                tiles.set_sensitive(false);
                blocked(&self.store, &hash, &signature, bar, &label);
                button.set_visible(false);
            }
        }
        // Subscribe before checking the verdict again. Another window, the CLI
        // or a batch already in progress can finish between loading and display.
        let watch = Rc::new(preview::ScanWatch::default());
        let active = Rc::downgrade(&watch);
        let refresh = {
            let (weak, bar, button) = (self.weak.clone(), bar.downgrade(), button.downgrade());
            let rescan = p.rescan.button.downgrade();
            let label = label.clone();
            Rc::new(move || {
                if active.upgrade().is_none() { return true; }
                let (Some(bar), Some(g), Some(button)) = (bar.upgrade(), weak.upgrade(), button.upgrade()) else { return true };
                if bar.parent().is_none() || !bar.get_visible() { return true; }
                match g.store.malware_scan(&hash) {
                    Ok(Some(None)) => {
                        tiles.set_sensitive(true);
                        bar.set_visible(false);
                        if has_images { g.refresh_scanned_message(id); }
                    }
                    Ok(Some(Some(sig))) => {
                        blocked(&g.store, &hash, &sig, &bar, &label);
                        tiles.set_sensitive(false);
                        button.set_visible(false);
                        if !partial && let Some(b) = rescan.upgrade() { b.set_visible(true); }
                        // A later attachment may also match. Keep listening until
                        // the user leaves this message or a rescan clears it.
                        return false;
                    }
                    _ => return false,
                }
                if !partial && let Some(b) = rescan.upgrade() { b.set_visible(true); }
                true
            })
        };
        watch.listen(self.paths.data_dir.join(Store::SCAN_SIGNAL), refresh.clone());
        if refresh() { return; }
        p.scan_watch.replace(Some(watch));
        let weak = self.weak.clone();
        p.scan.action.bind(move |button| {
            let Some(g) = weak.upgrade() else { return };
            if g.start_scan(scans::Target::Message { id, fetch: partial, batch: true }, false) {
                button.set_sensitive(false);
                label.set_text("Scanning attachments…");
            }
        });
    }

    fn refresh_scanned_message(self: &Rc<Self>, id: i64) {
        if self.shown.get().is_some_and(|(s, _)| s == id) { self.show_selected_again(); }
        for w in self.message_windows.borrow().iter().filter_map(std::rc::Weak::upgrade) { w.body_ready(self, id); }
    }

    // Move the original bytes to the worker and back. Never re-read the
    // message between checking it and exporting an attachment.
    async fn check_attachment_verdict(&self, raw: Vec<u8>) -> anyhow::Result<(Vec<u8>, thurn_core::filters::AttachmentAccess)> {
        let paths = self.paths.clone();
        gio::spawn_blocking(move || {
            let cfg = Config::load(&paths.config_file)?;
            let store = Store::open_reader(&paths)?;
            let access = thurn_core::filters::attachment_access(&cfg, &paths, &store, &raw)?;
            Ok((raw, access))
        }).await.map_err(|_| anyhow::anyhow!("Attachment check interrupted"))?
    }

    fn message_bytes(&self, id: i64, on_server: bool) -> Option<Vec<u8>> {
        if let Some(raw) = self.files.borrow().get(&id) {
            return Some(raw.as_ref().clone());
        }
        if on_server || (self.cfg().filters.virus != thurn_core::config::ClamMode::Off && self.store.is_partial(id).unwrap_or(false)) {
            if let Some(acct) = self.store.account_of(id).ok().flatten() {
                self.engine.send(&acct, Cmd::Complete(id));
            }
            self.set_status("downloading the attachment — try again in a moment", false);
            return None;
        }
        let raw = self.store.load_body(id).ok().flatten()?;
        // Keep decrypted message bytes in memory for display operations.
        let opened = thurn_core::crypto::open_quiet(&raw);
        Some(opened.display.unwrap_or(raw))
    }

    async fn confirm_attachment_access(&self, mut raw: Vec<u8>, parent: &gtk::Window, name: &str, action: &str) -> Option<Vec<u8>> {
        use thurn_core::filters::AttachmentAccess;
        let mut confirmed = false;
        loop {
            match self.check_attachment_verdict(raw).await {
                Ok((bytes, access)) => {
                    if access == AttachmentAccess::Allowed || confirmed { return Some(bytes); }
                    if !extra::confirm_unscanned(parent, name, action).await { return None; }
                    // Check again for a detection or a scanner that came online during the prompt.
                    confirmed = true;
                    raw = bytes;
                }
                Err(e) => {
                    self.set_status(&format!("{e:#}"), true);
                    return None;
                }
            }
        }
    }

    fn access_attachment(self: &Rc<Self>, parent: &gtk::Window, id: i64, index: usize, name: &str, on_server: bool, save: bool) {
        let Some(raw) = self.message_bytes(id, on_server) else { return };
        let (gui, parent, name) = (self.clone(), parent.clone(), name.to_owned());
        glib::spawn_future_local(async move {
            let result: anyhow::Result<()> = async {
                if save {
                    let dialog = gtk::FileDialog::builder().title("Save Attachment").initial_name(&name).modal(true).build();
                    dialog.set_initial_folder(Some(&gio::File::for_path(thurn_core::attachments::download_dir())));
                    let Ok(file) = dialog.save_future(Some(&parent)).await else { return Ok(()) };
                    let path = file.path().ok_or_else(|| anyhow::anyhow!("Choose a local destination for this file."))?;
                    let Some(raw) = gui.confirm_attachment_access(raw, &parent, &name, "Save").await else { return Ok(()) };
                    match thurn_core::attachments::save_as(&raw, index, &path)? {
                        Some(warning) => gui.set_status(warning, true),
                        None => gui.set_status(&format!("saved {}", path.display()), false),
                    }
                } else {
                    let Some(raw) = gui.confirm_attachment_access(raw, &parent, &name, "Open").await else { return Ok(()) };
                    let path = thurn_core::attachments::open(&raw, index, &gui.paths.tmp())?;
                    gui.set_status(&format!("opened {}", path.display()), false);
                }
                Ok(())
            }.await;
            if let Err(e) = result { gui.set_status(&format!("{e:#}"), true); }
        });
    }

    fn drag_file(&self, id: i64, index: usize, on_server: bool, hash: String) -> Option<gdk::ContentProvider> {
        if on_server || (id >= 0 && self.cfg().filters.virus != thurn_core::config::ClamMode::Off &&
            self.store.is_partial(id).unwrap_or(true)) {
            if let Ok(Some(account)) = self.store.account_of(id) { self.engine.send(&account, Cmd::Complete(id)); }
            self.set_status("Downloading the attachment. Try again in a moment.", false);
            return None;
        }
        let file = self.files.borrow().get(&id).cloned();
        let paths = self.paths.clone();
        Some(lazy_drag::provider(self, move || {
            let store = Store::open_reader(&paths)?;
            let raw = match file {
                Some(raw) => raw,
                None => Arc::new(store.load_body(id)?.ok_or_else(|| anyhow::anyhow!("Message unavailable"))?),
            };
            let raw = thurn_core::crypto::for_drag(&raw)?;
            anyhow::ensure!(store::digest(&raw) == hash, "Message changed. Reopen it before dragging.");
            let cfg = Config::load(&paths.config_file)?;
            use thurn_core::filters::{attachment_access_with, AttachmentAccess};
            anyhow::ensure!(attachment_access_with(&cfg, &store, &raw, || false)? == AttachmentAccess::Allowed,
                            "Scan the message before dragging an attachment.");
            // Dragging never decrypts. Save As is the explicit path for decrypted files.
            Ok(vec![thurn_core::attachments::drag(&raw, index, &paths.tmp())?])
        }))
    }

    /// New message, reply or forward of the selected message, in a compose window.
    fn start_compose(self: &Rc<Self>, mode: &str) {
        let pane = Pane {
            p: &self.preview,
            #[cfg(has_html_view)]
            html: &self.html,
            original: self.original.get(),
            conversation: false,
        };
        self.compose_for_row(mode, self.list.selected(), &pane);
    }

    fn is_mail_account(&self, name: &str) -> bool {
        self.cfg().mail_accounts().any(|a| a.name == name)
    }

    fn mail_account_for(&self, folder: Option<i64>) -> Option<String> {
        let account = folder.and_then(|id| self.account_of(id)).filter(|n| self.is_mail_account(n))
            .or_else(|| self.cfg().mail_accounts().next().map(|a| a.name.clone()));
        if account.is_none() { self.set_status("Add a sending account in Account Settings to send mail.", false); }
        account
    }

    fn compose_for_row(self: &Rc<Self>, mode: &str, row: Option<Row>, pane: &Pane) {
        use thurn_core::compose::{Draft, ReplyKind};
        let Some(account) = self.mail_account_for(row.as_ref().map(|r| r.folder_id)) else { return };
        if mode == "compose" {
            match Draft::new(&self.cfg(), &account) {
                Ok(d) => {
                    compose::Compose::open(self, d, None, None);
                }
                Err(e) => self.set_status(&format!("{e:#}"), true),
            }
            return;
        }
        let Some(row) = row else {
            self.set_status("select a message first", false);
            return;
        };
        let Some(raw) = self.store.load_body(row.id).ok().flatten() else {
            self.engine.send(&account, Cmd::FetchBody(row.id));
            self.set_status("the message is still downloading — try again in a moment", false);
            return;
        };
        if mode == "forward" && self.store.is_partial(row.id).unwrap_or(false) {
            self.engine.send(&account, Cmd::Complete(row.id));
            self.set_status("downloading the attachments first — try again in a moment", false);
            return;
        }
        let kind = match mode {
            "reply" => Some(ReplyKind::Sender),
            "reply-all" => Some(ReplyKind::All),
            "reply-list" => Some(ReplyKind::List),
            _ => None,
        };
        let g = Rc::downgrade(self);
        let id = row.id;
        let folder_role = self.store.folder_special(row.folder_id).ok().flatten();
        Self::selected_text(pane, move |selection| {
            let Some(g) = g.upgrade() else { return };
            let draft = match kind {
                Some(k) => Draft::reply_quoting(&g.cfg(), &account, folder_role.as_deref(), &raw, k, selection.as_deref()).map(|mut d| {
                    d.answers = Some(id);
                    d
                }),
                None => Draft::forward(&g.cfg(), &account, &raw),
            };
            match draft {
                Ok(d) => {
                    compose::Compose::open(&g, d, Some(OriginalMessage { account, folder_role, raw }), kind);
                }
                Err(e) => g.set_status(&format!("{e:#}"), true),
            }
        });
    }

    /// Text selected in the message view (text or rendered HTML), if any.
    fn selected_text(pane: &Pane, done: impl FnOnce(Option<String>) + 'static) {
        if pane.p.holding_content() {
            // A reply to the new selection mustn't quote the previous message.
            return done(None);
        }
        #[cfg(has_html_view)]
        if pane.p.stack.visible_child_name().as_deref() == Some("html") {
            return pane.html.selected_text(done);
        }
        let buf = pane.p.text.buffer();
        let sel = buf.selection_bounds().map(|(a, b)| buf.text(&a, &b, false).to_string()).filter(|s| !s.trim().is_empty());
        done(sel);
    }

    /// Send after a few seconds, so it can still be undone.
    fn queue_send(&self, draft: thurn_core::compose::Draft, window: Rc<compose::Compose>) -> bool {
        if self.pending.borrow().iter().any(|p| Rc::ptr_eq(&p.window, &window)) { return false; }
        self.pending.borrow_mut().push(Pending { due: Instant::now() + UNDO_SEND, draft, window });
        self.wake_at(Instant::now() + Duration::from_secs(1));
        self.undo.set_visible(true);
        self.show_pending();
        true
    }

    fn show_pending(&self) {
        let p = self.pending.borrow();
        if let Some(next) = p.iter().map(|x| x.due).min() {
            let secs = next.saturating_duration_since(Instant::now()).as_secs() + 1;
            let n = p.len();
            self.set_status(&format!("Sending {} in {secs} s", if n == 1 { "your message".to_string() } else { format!("{n} messages") }), false);
        }
    }

    /// Undo restores the newest pending message to its composer.
    fn undo_send(self: &Rc<Self>) {
        let Some(p) = self.pending.borrow_mut().pop() else { return };
        self.undo.set_visible(!self.pending.borrow().is_empty());
        self.set_status("not sent — the message is open again", false);
        p.window.reopen();
    }

    /// Hand due messages (or all, when quitting) to the engine.
    fn flush_sends(&self, all: bool) {
        let now = Instant::now();
        let due: Vec<Pending> = {
            let mut p = self.pending.borrow_mut();
            let (go, wait): (Vec<Pending>, Vec<Pending>) = p.drain(..).partition(|x| all || x.due <= now);
            *p = wait;
            go
        };
        for p in due {
            self.set_status(&format!("sending from {}…", p.draft.from.email), false);
            p.window.submit(p.draft, thurn_core::send::ComposeAction::Send);
        }
        if self.pending.borrow().is_empty() {
            self.undo.set_visible(false);
        } else {
            self.show_pending();
        }
    }

    /// Wait for this process to exit before starting the replacement sync engines.
    fn restart(&self) {
        self.restart_requested.set(true);
        self.request_quit();
    }

    fn launch_replacement(&self) -> std::io::Result<()> {
        let exe = std::env::current_exe()?;
        let pid = std::process::id();
        let request = self.archive_request.take();
        let input = match &request {
            Some(request) => std::process::Stdio::from(request.pipe()?),
            None => std::process::Stdio::null(),
        };
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new(exe);
            command.arg(format!("--wait-for-exit={pid}"));
            command
        };
        #[cfg(unix)]
        let mut command = std::process::Command::new("sh");
        #[cfg(unix)]
        command
            .arg("-c")
            .arg("while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; shift; exec \"$0\" \"$@\"")
            .arg(&exe)
            .arg(pid.to_string());
        command.args(request.map(|_| "--finish-archive"))
            .stdin(input)
            .spawn()?;
        Ok(())
    }

    fn act(&self, target: thurn_core::actions::Target) {
        if self.large_selection() {
            self.bulk_selected(bulk::Change::Move(target), false);
        } else {
            self.act_rows(self.list.selected_all(), target);
        }
    }

    fn act_rows(&self, rows: Vec<Row>, target: thurn_core::actions::Target) {
        // Confirm permanent deletion in Trash.
        let in_trash = |r: &Row| self.store.folder_special(r.folder_id).ok().flatten().as_deref() == Some("trash");
        let forever = if target == thurn_core::actions::Target::Trash { rows.iter().filter(|r| in_trash(r)).count() } else { 0 };
        if forever > 0 {
            let gui: Rc<Gui> = GUI.with(|g| g.borrow().clone()).expect("gui");
            let what = if forever == 1 { rows.iter().find(|r| in_trash(r)).map(|r| format!("“{}”", r.subject)).unwrap_or_default() } else { format!("{forever} messages") };
            let detail = if forever == 1 && rows.len() == 1 {
                "It's in Trash: it will be permanently deleted.".to_string()
            } else if forever == rows.len() {
                "These messages will be permanently deleted from Trash.".to_string()
            } else {
                format!("{forever} of them are already in Trash and will be permanently deleted. The others will move to Trash.")
            };
            extra::confirm(self.window.upcast_ref(), &format!("Permanently delete {what}?"), &detail, "Delete Permanently", move || {
                gui.act_on(rows, target);
            });
            return;
        }
        self.act_on(rows, target);
    }

    fn drop_on_folder(self: &Rc<Self>, folder: i64, ids: Vec<i64>, moving: bool) {
        let Some(f) = self.folder_list.borrow().iter().find(|f| f.id == folder && f.selectable).cloned() else { return };
        self.transfer_to(ids, f, moving);
    }

    fn act_on(&self, rows: Vec<Row>, target: thurn_core::actions::Target) {
        if rows.is_empty() {
            return;
        }
        if !self.can_move(&rows) { return; }
        if target == thurn_core::actions::Target::Junk {
            return self.train_and_move(rows, true, Some(target));
        }
        self.finish_move(rows, target);
    }

    fn can_move(&self, rows: &[Row]) -> bool {
        if !self.connectivity.network.online() && rows.iter().any(|r|
            self.account_of(r.folder_id).is_some_and(|name| self.is_mail_account(&name)))
        {
            self.set_status("Offline · Moving server mail requires a connection", false);
            return false;
        }
        true
    }

    fn training_failed(&self) {
        let warning = "Spam training failed. Your correction was saved and Thurn will retry.";
        self.record_activity(warning, true);
        self.set_status(warning, true);
    }

    fn train_and_move(&self, mut rows: Vec<Row>, spam: bool, target: Option<thurn_core::actions::Target>) {
        rows.retain(|r| self.spam_pending.borrow_mut().insert(r.id));
        if rows.is_empty() { return; }
        let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
        if target.is_some() { self.hide_moving(&ids); }
        let (weak, cfg, paths) = (self.weak.clone(), self.cfg(), self.paths.clone());
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let postponed = bulk::train_spam(&Store::open(&paths)?, &cfg, &paths, &rows, spam)?;
                anyhow::Ok((rows, postponed))
            }).await.unwrap_or_else(|_| Err(anyhow::anyhow!("Spam worker interrupted")));
            let Some(g) = weak.upgrade() else { return };
            for id in ids { g.spam_pending.borrow_mut().remove(&id); }
            match result {
                Err(e) => { if target.is_some() { g.refresh_rows(); } g.show_selected_again(); g.set_status(&format!("Spam correction failed: {e:#}"), true); }
                Ok((rows, postponed)) => {
                    if let Some(target) = target {
                        if g.can_move(&rows) { g.finish_move(rows, target); }
                        else { g.refresh_rows(); }
                    }
                    if postponed { g.training_failed(); }
                }
            }
        });
    }

    fn finish_move(&self, rows: Vec<Row>, target: thurn_core::actions::Target) {
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        for w in self.message_windows.borrow().iter().filter_map(std::rc::Weak::upgrade) {
            if ids.contains(&w.id()) {
                w.window.close();
            }
        }
        let undo = self.enqueue_moves(&rows, target);
        // Even a failed local action, a no-op or a stopped worker must end the
        // optimistic removal. Those paths need not write to the change log.
        let accounts = rows.iter().filter_map(|r| self.account_of(r.folder_id)).collect();
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let Some(gui) = weak.upgrade() else { return };
            let _ = gui.wait_for_batch(accounts).await;
            if !gui.pending_removals.borrow().is_empty() { gui.refresh_rows(); }
        });
        self.undo_act.set_visible(!undo.is_empty());
        self.wake_at(Instant::now() + Duration::from_secs(20));
        *self.last_act.borrow_mut() = (!undo.is_empty()).then(|| (undo, Instant::now()));
        self.hide_moving(&ids);
    }

    fn hide_moving(&self, ids: &[i64]) {
        // Training can finish after a folder switch or a new selection.
        // The move and Undo belong to the original rows, focus belongs to the user.
        if !ids.iter().any(|&id| self.list.contains_id(id)) { return; }
        let gone: HashSet<_> = ids.iter().copied().collect();
        let moving_selection = self.list.selected().is_some_and(|r| gone.contains(&r.id));
        let next = if moving_selection {
            self.list.neighbor_after_removal(&gone).into_iter().collect()
        } else {
            self.list.selection_ids(false).unwrap_or_default().into_iter().filter(|id| !gone.contains(id)).collect::<Vec<_>>()
        };
        // When the last row goes away, GTK would move focus into the preview while
        // disposing the old row. Give focus to the folder pane while both still exist.
        if next.is_empty() && self.focus_in_list() {
            self.folders.view.grab_focus();
        }
        // Remove rows immediately while the background move proceeds.
        self.refilling.set(true);
        let ok = self.list.apply(vec![], ids, self.threaded.get());
        self.refilling.set(false);
        if ok && self.row_load.borrow().is_none() {
            self.pending_removals.borrow_mut().extend_from_slice(ids);
            self.count.set_text(&format!("{} messages", self.list.total()));
        } else {
            self.load_rows(ids, None);
        }
        if moving_selection || self.list.selection_ids(false).ok().as_ref() != Some(&next) { self.list.select_ids(&next); }
        self.set_status(&format!("working on {} message{}…", ids.len(), if ids.len() == 1 { "" } else { "s" }), false);
    }

    fn enqueue_moves(&self, rows: &[Row], target: thurn_core::actions::Target) -> Vec<UndoMove> {
        use thurn_core::actions::Target;
        let cfg = self.cfg();
        let mut undo = vec![];
        let mut destinations = std::collections::HashMap::new();
        let folders = self.folder_list.borrow();
        for row in rows {
            let Some(f) = folders.iter().find(|f| f.id == row.folder_id) else { continue };
            let acct = &f.account;
            let local = cfg.local.iter().any(|l| &l.name == acct);
            let to = destinations.entry(row.folder_id).or_insert_with(|| {
                // The local worker creates special folders on first use.
                let special = |role, default: &str| self.store.special_folder(acct,role).ok().flatten()
                    .map(|(_,name)|name).or_else(||local.then(||default.to_owned()));
                match &target {
                    Target::Trash if f.special.as_deref() == Some("trash") => None,
                    Target::Trash => special("trash","Trash"),
                    Target::Junk => special("junk","Junk"),
                    Target::Archive => special("archive","Archive"),
                    Target::Folder(n) => Some(n.clone()),
                    Target::Delete => None,
                }
            });
            if let Some(to) = to && to != &f.name {
                let key = if local { Some(UndoKey::Local(row.id)) } else { row.message_id.clone().map(UndoKey::Remote) };
                if let Some(key) = key {
                    undo.push(UndoMove { account: acct.clone(), key, to: to.clone(), from: f.name.clone() });
                }
            }
            self.engine.send(acct, Cmd::Act { id: row.id, source: row.folder_id, target: target.clone() });
        }
        undo
    }

    /// Provide local message IDs for internal drops and .eml files for external drops.
    fn drag_content(&self, pos: u32) -> Option<gdk::ContentProvider> {
        if !self.list.selection.is_selected(pos) { self.list.selection.select_item(pos, true); }
        let selected = self.selected_ids(false);
        if selected.is_empty() { return None; }
        let ids: Vec<String> = selected.iter().map(i64::to_string).collect();
        let text = gdk::ContentProvider::for_value(&format!("{}{}", folders::DRAG_PREFIX, ids.join(",")).to_value());
        let paths = self.paths.clone();
        let files = lazy_drag::provider(self, move || {
            let store = Store::open_reader(&paths)?;
            let dir = paths.tmp().join(format!("drag-{}", thurn_core::compose::random_hex(12)?));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.recursive(true).create(&dir)?;
            let mut suffixes = std::collections::HashMap::new();
            let result = selected.into_iter().map(|id| {
                let unavailable = || anyhow::anyhow!("Download complete messages before exporting them.");
                let row = store.row(id)?.ok_or_else(unavailable)?;
                let raw = store.load_complete_body(id)?.ok_or_else(unavailable)?;
                let name = row.subject.trim();
                let base = thurn_core::attachments::safe_name(if name.is_empty() { "message" } else { name });
                Ok(extra::export_eml(&dir, &base, &raw, &mut suffixes)?)
            }).collect::<anyhow::Result<Vec<_>>>();
            if result.is_err() { let _ = std::fs::remove_dir_all(dir); }
            result
        });
        Some(gdk::ContentProvider::new_union(&[text, files]))
    }

    /// Mute / unmute the selected message's thread (new replies arrive read).
    fn toggle_mute(&self) {
        if self.threaded.get() && !self.whole_list_ready() { return; }
        let Some(row) = self.list.selected() else { return };
        let thread = if self.threaded.get() { self.list.thread_of(row.id) } else { vec![row.clone()] };
        let ids: Vec<String> = thread.iter().filter_map(|r| r.message_id.clone()).collect();
        let Some(mid) = row.message_id.clone() else { return };
        let on = !self.store.is_muted(&mid).unwrap_or(false);
        if let Err(e) = self.store.set_muted(&ids, on) {
            return self.set_status(&format!("{e:#}"), true);
        }
        if on {
            // Muting a thread also marks its current messages read.
            for r in thread.iter().filter(|r| r.flags & store::SEEN == 0) {
                if let Some(acct) = self.account_of(r.folder_id) {
                    self.engine.send(&acct, Cmd::SetFlag { id: r.id, flag: store::SEEN, on: true });
                }
                self.update_row(r.clone(), |x| x.flags |= store::SEEN);
            }
        }
        self.set_status(if on { "thread muted: new replies arrive read" } else { "thread unmuted" }, false);
    }

    /// Block / unblock the selected message's sender (new mail goes to Spam).
    fn toggle_block(self: &Rc<Self>) {
        let Some(row) = self.list.selected() else { return };
        let addr = self.store.sender_addr(row.id).ok().flatten().unwrap_or_default();
        if addr.is_empty() {
            return;
        }
        if self.store.is_blocked(&addr).unwrap_or(false) {
            let _ = self.store.set_blocked(&addr, false);
            return self.set_status(&format!("{addr} is no longer blocked"), false);
        }
        let ask = gtk::AlertDialog::builder()
            .message(format!("Block {addr}?"))
            .detail("New mail from this address goes to the Spam folder, and the spam filter learns from it. Unblock it the same way.")
            .buttons(["Cancel", "Block", "Block and Move This to Spam"])
            .cancel_button(0)
            .default_button(1)
            .build();
        let g = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let Some(g) = g.upgrade() else { return };
            if !matches!(res, Ok(1 | 2)) {
                return;
            }
            if let Err(e) = g.store.set_blocked(&addr, true) {
                return g.set_status(&format!("{e:#}"), true);
            }
            g.set_status(&format!("{addr} blocked: new mail goes to Spam"), false);
            if res == Ok(2)
                && let Some(acct) = g.account_of(row.folder_id)
                && let Ok(Some((_, junk))) = g.store.special_folder(&acct, "junk")
            {
                g.act_on(vec![row.clone()], thurn_core::actions::Target::Folder(junk));
            }
        });
    }

    /// Read / flag on all selected messages: set if any lacks it, else clear.
    fn toggle_flag(&self, flag: u8) {
        if self.large_selection() {
            self.bulk_selected(bulk::Change::Flag(flag, None), false);
            return;
        }
        let rows = self.list.selected_all();
        let on = rows.iter().any(|r| r.flags & flag == 0);
        self.set_flags(rows, flag, on);
    }

    fn set_flags(&self, rows: Vec<Row>, flag: u8, on: bool) {
        let affects_preview = self.shown.get().is_some_and(|(id, _)| rows.iter().any(|r| r.id == id));
        for row in rows {
            if (row.flags & flag != 0) == on {
                continue;
            }
            if let Some(acct) = self.account_of(row.folder_id) {
                self.engine.send(&acct, Cmd::SetFlag { id: row.id, flag, on });
            }
            self.update_row(row, |r| if on { r.flags |= flag } else { r.flags &= !flag });
        }
        if flag == store::SEEN && affects_preview {
            self.preview.arm_read.set(false);
            self.shown_at.set(None);  // Suppress the preview's automatic read after an explicit mark-unread action.
        }
    }

    fn view_in_browser(&self) {
        let Some(row) = self.list.selected() else { return };
        self.view_row_in_browser(&row);
    }

    fn view_row_in_browser(&self, row: &Row) {
        let result = (|| -> anyhow::Result<()> {
            let raw = self.store.load_body(row.id)?.ok_or_else(|| anyhow::anyhow!("message not downloaded yet"))?;
            if thurn_core::crypto::open_quiet(&raw).report.encrypted.is_some() {
                anyhow::bail!("Browser preview is unavailable for encrypted messages.");
            }
            let html = thurn_render::bodies(&raw).html.ok_or_else(|| anyhow::anyhow!("this message has no HTML version"))?;
            let page = thurn_render::browser::sanitize(&html, &row.subject, &thurn_render::inline_parts(&raw));
            let dir = self.paths.tmp();
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(format!("view-{}.html", thurn_core::compose::random_hex(6)?));
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            std::io::Write::write_all(&mut o.open(&path)?, page.as_bytes())?;
            thurn_core::attachments::open_path(&path)?;
            Ok(())
        })();
        match result {
            Ok(()) => self.set_status("Opened a local copy in your browser.", false),
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }

    fn save_state(&self) {
        let mut hidden = Vec::new();
        let mut extra = Vec::new();
        for &(key, _) in menus::COLUMNS {
            let visible = self.list.column(key).is_some_and(|col| col.is_visible());
            if key == "mailbox" {
                match self.mailbox_override.get() {
                    Some(true) => extra.push(key.to_owned()),
                    Some(false) => hidden.push(key.to_owned()),
                    None => {}
                }
            } else if OPTIONAL_COLUMNS.contains(&key) {
                if visible { extra.push(key.to_owned()); }
            } else if !visible {
                hidden.push(key.to_owned());
            }
        }
        let cols = self.list.view.columns();
        let order = (0..cols.n_items())
            .filter_map(|i| cols.item(i).and_downcast::<gtk::ColumnViewColumn>())
            .filter_map(|c| self.list.columns.iter().find(|(_, x)| *x == c).map(|(k, _)| k.to_string()))
            .collect();
        let mut st = UiState {
            collapsed: self.folders.collapsed(),
            threads: self.threaded.get(),
            compose_headers: self.compose_headers.borrow().clone(),
            hidden,
            extra,
            order,
            zoom: self.zoom.get(),
            interface_points: self.interface_points.get(),
            #[cfg(target_os = "macos")]
            hide_menu_bar: !self.menubar.get_visible(),
            account_order: self.folders.account_order.borrow().clone(),
            ..Default::default()
        };
        for (k, c) in &self.list.columns {
            st.widths.push((k.to_string(), self.list.preferred_width(k, c)));
        }
        if let Some(sorter) = self.list.view.sorter().and_downcast::<gtk::ColumnViewSorter>()
            && let Some(col) = sorter.primary_sort_column()
            && let Some((k, _)) = self.list.columns.iter().find(|(_, c)| *c == col)
        {
            st.sort = Some((k.to_string(), sorter.primary_sort_order() == gtk::SortType::Ascending));
        }
        st.folders_pane = Some(self.folders_paned.position());
        st.preview_pane = Some(self.preview_paned.position());
        st.size = Some((self.window.width(), self.window.height()));
        if let View::Folder(id) = self.view.get()
            && let Some(f) = self.folder_list.borrow().iter().find(|f| f.id == id)
        {
            st.view = Some((f.account.clone(), f.name.clone()));
        }
        st.save(&self.state_path);
    }

    /// Engine events and timers (called every 100 ms).
    fn tick(self: &Rc<Self>) {
        if self.engine.available() && !self.engine.applying.get() && self.connectivity.network.online() {
            self.refresh_contacts_if_due();
            self.refresh_calendar_if_due();
        }
        if !self.pending.borrow().is_empty() {
            self.flush_sends(false);
        }
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(6) && let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Status(s) => {
                    self.record_activity(&s, false);
                    self.set_status(&s, false)
                }
                Event::Error(e) => {
                    self.record_activity(&e, true);
                    self.set_status(&e, true)
                }
                Event::Folders => {
                    self.dirty_folders.set(true);
                    if self.store.change_seq().is_ok_and(|seq| seq != self.seq.get()) { self.dirty_rows.set(true); self.checks.notify(); }
                }
                Event::Changed(fid) => {
                    self.checks.notify();
                    self.dirty_folders.set(true);
                    if self.view_folders().contains(&fid) || self.list.sent_folders.borrow().contains(&fid) || !self.query().is_empty() {
                        self.dirty_rows.set(true);
                    }
                }
                Event::Body(id) => {
                    self.checks.notify();
                    if self.shown.get().is_some_and(|(s, _)| s == id) {
                        self.show_selected(true);
                    }
                    for w in self.message_windows.borrow().iter().filter_map(std::rc::Weak::upgrade) {
                        w.body_ready(self, id);
                    }
                }
                Event::Done(_) | Event::Found(_) => {}
            }
        }
        if started.elapsed() >= Duration::from_millis(6) { dispatch::wake(); }
        if self.last_reload.get().elapsed() >= Duration::from_secs(5)
            && self.checks_dirty.swap(false, std::sync::atomic::Ordering::AcqRel) {
            self.dirty_rows.set(true);
        }
        if self.last_folder_load.get().elapsed() > Duration::from_millis(700)
            && !self.folder_load.get() && self.dirty_folders.replace(false) {
            self.reload_folders();
        }
        if self.dirty_rows.get() && Instant::now() >= self.row_refresh_due() {
            self.refresh_rows();
        }
        // Give errors a longer display time than routine status messages.
        let keep = if self.status.has_css_class("error") { Duration::from_secs(15) } else { Duration::from_secs(5) };
        if !self.status.text().is_empty() && self.status_at.get().elapsed() > keep {
            extra::show_status(&self.status, "", false);
        }
        if self.last_act.borrow().as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(20)) {
            self.last_act.borrow_mut().take();
            self.undo_act.set_visible(false);
        }
        // Delay marking a message read until it has been displayed briefly.
        if self.shown_at.get().is_some_and(|at| at.elapsed() >= self.cfg().view.mark_read_delay()) {
            self.shown_at.set(None);
            if let Some(row) = self.list.preview_selection()
                && self.shown.get().is_some_and(|(id, _)| id == row.id)
                && row.flags & store::SEEN == 0 {
                self.set_flags(vec![row], store::SEEN, true);
            }
        }
        self.schedule_deadlines(keep);
    }
}

thread_local! {
    static GUI: RefCell<Option<Rc<Gui>>> = const { RefCell::new(None) };
}

/// Apply configured line steps to discrete wheel events and preserve touchpad scrolling.
pub(crate) fn text_wheel(gui: &Rc<Gui>, text: &gtk::TextView) {
    let Some(sw) = text.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>() else { return };
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (g, adj, t) = (Rc::downgrade(gui), sw.vadjustment(), text.clone());
    wheel.connect_scroll(move |c, _, dy| {
        let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
        let lines = g.message_lines.get();
        if lines <= 0.0 || c.unit() != gdk::ScrollUnit::Wheel {
            return glib::Propagation::Proceed;
        }
        // Derive scroll steps from actual row height.
        let (_, h) = t.line_yrange(&t.buffer().start_iter());
        let line = if h > 4 { f64::from(h) } else { 18.0 };
        let to = adj.value() + dy * lines * line;
        adj.set_value(to.clamp(adj.lower(), (adj.upper() - adj.page_size()).max(adj.lower())));
        glib::Propagation::Stop
    });
    sw.add_controller(wheel);
}

/// Maildir moves preserve the row ID. Server moves can assign a new one.
#[derive(Clone)]
enum UndoKey { Local(i64), Remote(String) }

#[derive(Clone)]
pub(crate) struct UndoMove {
    account: String,
    key: UndoKey,
    to: String,
    from: String,
}

/// Where a message is shown: the main window's message pane, or a message window.
pub(crate) struct Pane<'a> {
    pub p: &'a preview::Preview,
    #[cfg(has_html_view)]
    pub html: &'a htmlview::HtmlView,
    pub original: bool,
    pub conversation: bool,
}

impl Pane<'_> {
    fn show_loading(&self) {
        #[cfg(all(target_os = "macos", has_html_view))]
        if self.html.begin_loading() {
            self.p.show_html_loading();
            return;
        }
        self.p.show_status("Loading message…");
    }
}

fn full_date(ts: i64) -> String {
    thurn_core::format_local(ts, "%a %Y-%m-%d %H:%M")
}

fn tool_button(icon: &str, label: &str, action: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::new();
    let c = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    c.append(&gtk::Image::from_icon_name(icon));
    c.append(&gtk::Label::new(Some(label)));
    b.set_child(Some(&c));
    b.set_action_name(Some(action));
    b.set_tooltip_text(Some(tip));
    b.add_css_class("flat");
    b
}

fn folder_menu(scans: &gio::Menu) -> gio::Menu {
    let m = gio::Menu::new();
    let s1 = gio::Menu::new();
    for (l, a) in [("New Folder…", "win.folder-new"), ("Rename Folder…", "win.folder-rename"), ("Delete Folder…", "win.folder-delete")] {
        s1.append(Some(l), Some(a));
    }
    let s2 = gio::Menu::new();
    for (l, a) in [("Mark Folder Read", "win.folder-read"), ("Empty Trash…", "win.empty-trash"), ("Empty Spam…", "win.empty-junk")] {
        s2.append(Some(l), Some(a));
    }
    let s3 = gio::Menu::new();
    s3.append(Some("Subscriptions…"), Some("win.subscriptions"));
    m.append_section(None, &s1);
    m.append_section(None, &s2);
    m.append_section(None, scans);
    m.append_section(None, &s3);
    m
}

/// Closes every open popover inside `w` (the menu bar's menus).
fn close_popovers(w: &gtk::Widget) {
    let mut c = w.first_child();
    while let Some(child) = c {
        if let Some(p) = child.downcast_ref::<gtk::Popover>()
            && p.is_visible()
        {
            p.popdown();
        }
        close_popovers(&child);
        c = child.next_sibling();
    }
}

#[cfg(not(target_os = "macos"))]
fn notify(app: &gtk::Application, key: &str, title: &str, body: &str, message: Option<i64>) {
    let n = gio::Notification::new(title);
    n.set_body(Some(body));
    if let Some(id) = message {
        n.set_default_action_and_target_value("app.show-message", Some(&id.to_variant()));
    } else {
        n.set_priority(gio::NotificationPriority::High);
    }
    app.send_notification(Some(key), &n);
}

#[cfg(target_os = "macos")]
use macos::notify;

fn menus(app: &gtk::Application) {
    #[cfg(target_os = "macos")]
    macos::follow_appearance();
    gtk::Window::set_default_icon_name("dev.thurn.Mail");
    menus::build(app);
}

#[cfg(test)]
fn build(app: &gtk::Application, screenshot: Option<std::path::PathBuf>, demo: Option<std::path::PathBuf>,
         demo_settings: Option<std::path::PathBuf>, archive: Option<anyhow::Result<String>>) -> anyhow::Result<()> {
    build_ui(app, screenshot, demo, demo_settings, archive, true)
}

fn build_ui(
    app: &gtk::Application,
    screenshot: Option<std::path::PathBuf>,
    demo: Option<std::path::PathBuf>,
    demo_settings: Option<std::path::PathBuf>,
    archive: Option<anyhow::Result<String>>,
    show_mail: bool,
) -> anyhow::Result<()> {
    let paths = Paths::discover()?;
    let cfg = Config::load_for_setup(&paths.config_file)?;
    let sign_in_notices = thurn_core::oauth::migrate(&paths)
        .unwrap_or_else(|e| vec![format!("Could not check saved sign-ins ({e})")]);
    let provider = application_style();
    let account_style = gtk::CssProvider::new();
    account_style.load_from_string(&folders::account_css(&cfg));
    gtk::style_context_add_provider_for_display(&gdk::Display::default().expect("display"), &account_style, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    gtk::style_context_add_provider_for_display(&gdk::Display::default().expect("display"), &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);

    let (tx, rx) = mpsc::channel();
    let tx = thurn_core::sync::EventSender::notifying(tx, dispatch::wake);
    let store = Store::open(&paths)?;
    #[cfg(unix)]
    thurn_core::store::privacy::upgrade_in_background(&paths);
    let launched = jiff::Timestamp::now().as_second();
    let notified_upto = store.max_message_id()?;
    let synced_inboxes = store.synced_inbox_ids()?;
    let connectivity = connectivity::Connectivity::new();
    let engine = Engine::start_with_network(&cfg, &paths, tx.clone(), false, &store, connectivity.network.clone())?;
    let state_path = paths.data_dir.join("gui-state");
    let st = UiState::load(&state_path);

    let window = gtk::ApplicationWindow::builder().application(app).title("thurn").default_width(1280).default_height(860).build();
    if let Some((w, h)) = st.size {
        window.set_default_size(w, h);
    }
    // Use a window-owned menu bar so outside clicks can dismiss its menus.
    window.set_show_menubar(false);

    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    toolbar.add_css_class("toolbar");
    for (icon, label, action, tip) in [
        ("mail-send-receive-symbolic", "Get Messages", "win.sync", "Check all accounts now (F5)"),
        ("mail-message-new-symbolic", "Write", "win.compose", "New message (Ctrl+N)"),
    ] {
        toolbar.append(&tool_button(icon, label, action, tip));
    }
    toolbar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    for (icon, label, action, tip) in [
        ("mail-reply-sender-symbolic", "Reply", "win.reply", "Ctrl+R"),
        ("mail-reply-all-symbolic", "Reply All", "win.reply-all", "Ctrl+Shift+R"),
        ("mail-forward-symbolic", "Forward", "win.forward", "Ctrl+L"),
    ] {
        toolbar.append(&tool_button(icon, label, action, tip));
    }
    toolbar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    for (icon, label, action, tip) in [
        ("folder-documents-symbolic", "Archive", "win.archive", "Ctrl+E"),
        ("mail-mark-junk-symbolic", "Spam", "win.junk", "Move to the Spam folder"),
        ("user-trash-symbolic", "Delete", "win.delete", "Delete"),
    ] {
        toolbar.append(&tool_button(icon, label, action, tip));
    }

    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search messages")
        .tooltip_text("Example: from:alex has:attachment. To search other folders, use in:Archive or account:work.")
        .hexpand(true)
        .build();
    let searchbar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    searchbar.add_css_class("searchbar");
    let saved_btn = gtk::MenuButton::builder().label("★").tooltip_text("Saved searches").build();
    searchbar.append(&saved_btn);
    searchbar.append(&search);
    let mut toggles = vec![];
    for (label, term, tip) in [
        ("Unread", "is:unread", "Only unread messages"),
        ("Flagged", "is:flagged", "Only flagged messages"),
        ("📎", "has:attachment", "Only messages with attachments"),
        ("⚠", "is:suspicious", "Only messages the checks found suspicious"),
    ] {
        let t = gtk::ToggleButton::with_label(label);
        t.set_tooltip_text(Some(tip));
        searchbar.append(&t);
        toggles.push((t, term));
    }

    let folders = folders::FolderPane::new();
    folders.account_order.replace(st.account_order);
    let list = list::MessageList::new();
    for (k, w) in &st.widths {
        if *w < 0 {
            continue;  // Replace the legacy stretch width with the default column width.
        }
        if let Some(c) = list.column(k) {
            c.set_fixed_width(*w);
        }
    }
    for (i, k) in st.order.iter().enumerate() {
        if let Some(c) = list.column(k) {
            list.view.insert_column(i as u32, c);
        }
    }
    let sort_col = st.sort.as_ref().and_then(|(k, _)| list.column(k)).cloned().or_else(|| list.column("date").cloned());
    let asc = st.sort.as_ref().is_some_and(|(_, a)| *a);
    list.view.sort_by_column(sort_col.as_ref(), if asc { gtk::SortType::Ascending } else { gtk::SortType::Descending });
    list.sort_changed();
    let preview = preview::Preview::new();

    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    list_box.append(&searchbar);
    list_box.append(&list.scroller());
    let folder_scroll = gtk::ScrolledWindow::builder()
        .child(&folders.view)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let preview_paned = gtk::Paned::builder().orientation(gtk::Orientation::Vertical).start_child(&list_box).end_child(&preview.root).build();
    preview_paned.set_position(st.preview_pane.unwrap_or(330));
    preview_paned.set_wide_handle(true);
    let folders_paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&folder_scroll)
        .end_child(&preview_paned)
        .resize_start_child(false)
        .build();
    folders_paned.set_position(st.folders_pane.unwrap_or(250));
    folders_paned.set_wide_handle(true);
    let status = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
    let statusbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    statusbar.add_css_class("statusbar");
    statusbar.append(&status);
    let undo = gtk::Button::with_label("Undo Send");
    undo.set_visible(false);
    statusbar.append(&undo);
    let undo_act = gtk::Button::with_label("Undo");
    undo_act.set_visible(false);
    undo_act.set_tooltip_text(Some("Restore messages to their original folders (Ctrl+Z)"));
    statusbar.append(&undo_act);

    // Reserve the loading label's space even when only the total is shown.
    let count = gtk::Label::builder()
        .xalign(1.0)
        .width_chars(42)
        .max_width_chars(42)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["dim"])
        .build();
    statusbar.append(&connectivity.indicator);
    statusbar.append(&count);
    let list_spinner = gtk::Spinner::builder().width_request(16).height_request(16).valign(gtk::Align::Center).build();
    statusbar.append(&list_spinner);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let menubar = gtk::PopoverMenuBar::from_model(app.menubar().as_ref());
    marks::color_flags(menubar.upcast_ref());
    #[cfg(target_os = "macos")]
    menubar.set_visible(!st.hide_menu_bar);
    root.append(&menubar);
    {
        let close = gtk::GestureClick::new();
        close.set_button(0);
        close.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (mb, w) = (menubar.downgrade(), window.downgrade());
        close.connect_pressed(move |_, _, x, y| {
            let (Some(mb), Some(w)) = (mb.upgrade(), w.upgrade()) else { return };
            if w.pick(x, y, gtk::PickFlags::DEFAULT).is_some_and(|p| p == mb || p.is_ancestor(&mb)) {
                return;
            }
            close_popovers(mb.upcast_ref());
        });
        window.add_controller(close);
    }
    root.append(&toolbar);
    folders_paned.set_vexpand(true);
    root.append(&folders_paned);
    root.append(&statusbar);
    window.set_child(Some(&root));

    let checks_dirty: std::sync::Arc<std::sync::atomic::AtomicBool> = Default::default();
    let mark_dirty = {
        let dirty = checks_dirty.clone();
        move || {
            if !dirty.swap(true, std::sync::atomic::Ordering::AcqRel) {
                dispatch::wake();
            }
        }
    };
    Store::start_header_backfill(cfg.mail_accounts().map(|a| a.name.clone()).collect(), paths.clone(), mark_dirty.clone());
    let contacts = thurn_core::contacts::Book::default();
    let checks = thurn_core::checks::start_background(contacts.clone(), &paths, mark_dirty);

    let default_view_action = gio::SimpleAction::new_stateful(
        "default-body-view", Some(glib::VariantTy::STRING), &cfg.view.default.as_str().to_variant(),
    );
    let gui = Rc::new_cyclic(|weak| Gui {
        account_style,
        calendar_timer: Default::default(),
        reminders: Default::default(),
        timer: Default::default(),
        weak: weak.clone(),
        folder_cache: Default::default(),
        active_folder: Default::default(),
        pending_removals: Default::default(),
        spam_pending: Default::default(),
        opening_cache: Default::default(),
        opening_visible: Cell::new(false),
        warm_queue: Default::default(),
        warm_load: Default::default(),
        cfg: RefCell::new(Arc::new(cfg)),
        paths,
        store,
        engine: live::LiveSync::new(engine, tx),
        connectivity,
        contact_sync: Default::default(),
        invite_check_due: Cell::new(false),
        calendar_sync: Default::default(),
        rx,
        window: window.clone(),
        #[cfg(target_os = "macos")]
        menubar,
        interface_points: Cell::new(st.interface_points),
        mailbox_override: Cell::new(if st.hidden.iter().any(|k| k == "mailbox") { Some(false) }
            else if st.extra.iter().any(|k| k == "mailbox") { Some(true) } else { None }),
        folders,
        list,
        preview,
        search,
        toggles,
        status,
        count,
        list_spinner,
        folders_paned,
        preview_paned,
        view: Cell::new(View::AllInboxes),
        threaded: Cell::new(st.threads),
        compose_headers: RefCell::new(st.compose_headers.clone()),
        folder_list: RefCell::new(vec![]),
        shown: Cell::new(None),
        shown_at: Cell::new(None),
        original: Cell::new(false),
        refilling: Cell::new(false),
        default_view_action,
        scroll_lines: Cell::new(0.0),
        message_lines: Cell::new(0.0),
        #[cfg(has_html_view)]
        pane_bg: Cell::new(None),
        #[cfg(has_html_view)]
        theme_timer: Cell::new(None),
        status_at: Cell::new(Instant::now()),
        manual_scan: RefCell::default(),
        activity: RefCell::new(Default::default()),
        activity_win: RefCell::new(None),
        calact_win: RefCell::new(None),
        menu_state: Default::default(),
        abook: RefCell::new(None),
        calwin: RefCell::new(None),
        notified_upto: Cell::new(notified_upto),
        launched, synced_inboxes, notification_pending: Cell::new(false),
        #[cfg(unix)]
        badge: badge::Badge::new(app),
        #[cfg(target_os = "linux")]
        tray: Default::default(),
        quitting: Cell::new(false),
        next_file_id: Cell::new(-1),
        files: RefCell::new(Default::default()),
        seq: Cell::new(0),
        zoom: Cell::new(st.zoom),
        zoom_css: gtk::CssProvider::new(),
        contacts,
        contacts_generation: Cell::new(0),
        checks, checks_dirty,
        dirty_rows: Cell::new(false),
        row_retry: Cell::new(None),
        dirty_folders: Cell::new(false),
        folder_load: Cell::new(false),
        last_folder_load: Cell::new(Instant::now()),
        restoring_folder: Cell::new(false),
        row_load: RefCell::default(),
        row_context: RefCell::default(),
        select_after_load: Cell::new(None),
        last_reload: Cell::new(Instant::now()),
        state_path,
        collapsed: RefCell::new(st.collapsed.clone()),
        composers: RefCell::new(vec![]),
        pending: RefCell::new(vec![]),
        undo,
        undo_act,
        last_act: RefCell::new(None),
        saved_btn,
        searches: RefCell::new(vec![]),
        settings: RefCell::new(None),
        restart_requested: Cell::new(false),
        archive_request: RefCell::new(None),
        quit_after_compose: Cell::new(false),
        message_windows: RefCell::default(),
        #[cfg(has_html_view)]
        html: {
            let on_link: htmlview::OnLink = Rc::new(|uri, label, x, y| {
                if let Some(g) = GUI.with(|g| g.borrow().clone()) {
                    g.show_link(g.html.widget.upcast_ref(), uri, label, x, y);
                }
            });
            let on_hover: htmlview::OnHover = Rc::new(|uri, label| {
                if let Some(g) = GUI.with(|g| g.borrow().clone()) {
                    g.hover_link(uri, label);
                }
            });
            htmlview::HtmlView::new(on_link, on_hover)
        },
    });
    #[cfg(has_html_view)]
    gui.preview.stack.add_named(&gui.html.widget, Some("html"));
    gui.preview.stack.connect_visible_child_name_notify(|s| log::debug!("message pane shows {:?}", s.visible_child_name()));
    let g = Rc::downgrade(&gui);
    gui.undo_act.connect_clicked(move |_| {
        if let Some(g) = g.upgrade() {
            g.undo_last();
        }
    });
    let g = Rc::downgrade(&gui);
    gui.undo.connect_clicked(move |_| {
        if let Some(g) = g.upgrade() {
            g.undo_send();
        }
    });
    GUI.with(|g| *g.borrow_mut() = Some(gui.clone()));
    gui.watch_theme(provider);
    gui.watch_network();
    gui.start_contacts_sync();
    gui.start_calendar_sync();
    gui.start_reminders();
    let dev_run = screenshot.is_some() || demo.is_some() || demo_settings.is_some() || std::env::args().any(|a| a.starts_with("--demo"));
    if !dev_run || std::env::var_os("THURN_SHOT_PLAIN").is_some() {
        let g = Rc::downgrade(&gui);
        glib::timeout_add_local_once(Duration::from_millis(800), move || {
            if let Some(g) = g.upgrade() {
                g.warn_plain_passwords();
            }
        });
    }
    *gui.list.tags.borrow_mut() = gui.cfg().tags().iter().map(|t| (t.keyword(), t.color.clone(), t.name.clone())).collect();
    let show = gio::SimpleAction::new("show-message", Some(glib::VariantTy::INT64));
    let g = Rc::downgrade(&gui);
    show.connect_activate(move |_, v| {
        if let (Some(g), Some(id)) = (g.upgrade(), v.and_then(|v| v.get::<i64>())) {
            g.show_message(id);
        }
    });
    app.add_action(&show);
    gui.set_smooth_scrolling(gui.cfg().view.smooth_scrolling);
    gui.scroll_lines.set(gui.cfg().view.list_scroll_lines.unwrap_or(0.0));
    gui.set_message_lines(gui.cfg().view.message_scroll_lines.unwrap_or(0.0));
    text_wheel(&gui, &gui.preview.text);
    if let Some(sw) = gui.list.view.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>() {
        // Include keyboard, scrollbar and touchpad navigation.
        let weak = Rc::downgrade(&gui);
        sw.vadjustment().connect_value_changed(move |_| {
            if let Some(g) = weak.upgrade() { g.engine.browsed(); }
        });
        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (g, adj) = (Rc::downgrade(&gui), sw.vadjustment());
        wheel.connect_scroll(move |c, _, dy| {
            let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
            let lines = g.scroll_lines.get();
            // Apply wheel overrides only to discrete steps so touchpads retain continuous
            // scrolling.
            if lines <= 0.0 || c.unit() != gdk::ScrollUnit::Wheel || g.list.len() == 0 {
                return glib::Propagation::Proceed;
            }
            let row = adj.upper() / f64::from(g.list.len());  // Rows have a uniform height, so their average gives the wheel step.
            let to = adj.value() + dy * lines * row;
            adj.set_value(to.clamp(adj.lower(), (adj.upper() - adj.page_size()).max(adj.lower())));
            glib::Propagation::Stop
        });
        sw.add_controller(wheel);
    }
    *gui.searches.borrow_mut() = gui.cfg().searches.clone();
    gui.fill_saved_searches();
    gtk::style_context_add_provider_for_display(
        &gdk::Display::default().expect("display"),
        &gui.zoom_css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
    );
    gui.apply_zoom();
    gui.reload_contacts();

    if let Some((account, name)) = &st.view
        && let Ok(Some(fid)) = gui.store.folder_named(account, name)
    {
        gui.view.set(View::Folder(fid));
    }
    gui.reload_folders();

    // Preserve the open message when a header click reorders the list.
    if let Some(sorter) = gui.list.view.sorter() {
        let g = Rc::downgrade(&gui);
        sorter.connect_changed(move |_, _| {
            if let Some(g) = g.upgrade() {
                g.refilling.set(true);
                let previous = g.list.sort_order();
                g.list.sort_changed();
                if previous != g.list.sort_order() {
                    g.active_folder.take();
                    g.plan_folder_warmup();
                }
                if g.row_load.borrow().is_some() || g.list.is_paged() {
                    g.reload_rows();
                }
                g.refilling.set(false);
                g.show_selected(false);
                g.save_state();
            }
        });
    }

    let g = Rc::downgrade(&gui);
    gui.folders.enable_account_drag(move |source, target, after| {
        let Some(g) = g.upgrade() else { return };
        g.restoring_folder.set(true);
        let changed = g.folders.move_account(source, target, after);
        g.restoring_folder.set(false);
        if changed { g.save_state(); }
    });
    let g = Rc::downgrade(&gui);
    gui.folders.selection.connect_selected_notify(move |_| {
        let Some(g) = g.upgrade() else { return };
        if g.restoring_folder.get() { return; }
        let Some(node) = g.folders.selected() else { return };
        let view = match node.folder {
            Some(id) => View::Folder(id),
            None if node.key.is_empty() => View::AllInboxes,
            None => return,
        };
        if g.view.get() != view {
            g.view.set(view);
            g.reload_rows();
        }
    });
    let g = Rc::downgrade(&gui);
    gui.list.selection.connect_selection_changed(move |_, _, _| {
        if let Some(g) = g.upgrade()
            && !g.refilling.get()
        {
            g.show_selected(false);
        }
    });
    let g = Rc::downgrade(&gui);
    gui.search.connect_search_changed(move |_| {
        if let Some(g) = g.upgrade() && !g.restoring_folder.get()
            && g.row_context.borrow().as_ref().is_none_or(|(_, q)| *q != g.query())
        {
            g.reload_rows();
        }
    });
    for (t, _) in &gui.toggles {
        let g = Rc::downgrade(&gui);
        t.connect_toggled(move |_| {
            if let Some(g) = g.upgrade() && !g.restoring_folder.get() {
                g.reload_rows();
            }
        });
    }
    for (btn, html, original) in [(&gui.preview.text_btn, false, false), (&gui.preview.html_btn, true, false), (&gui.preview.original_btn, true, true)] {
        let g = Rc::downgrade(&gui);
        btn.connect_clicked(move |_| {
            let Some(g) = g.upgrade() else { return };
            if let Some((id, _)) = g.shown.get() {
                g.original.set(original);
                g.shown.set(Some((id, if html { thurn_render::Choice::Html } else { thurn_render::Choice::Text })));
                g.show_selected(true);
            }
        });
    }
    let keys = gtk::EventControllerKey::new();
    let g = Rc::downgrade(&gui);
    keys.connect_key_pressed(move |_, key, _, _| {
        let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
        if key == gdk::Key::Delete {
            g.act(thurn_core::actions::Target::Trash);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    gui.list.view.add_controller(keys);

    let add = |name: &str, f: GuiAction| add_action(&window, &gui, name, f);
    add("sync", Box::new(|g| {
        g.engine.check_now(None, None);
        g.set_status(if g.connectivity.network.online() { "Checking for new mail…" } else { "Offline · Mail will sync on reconnect" }, false);
    }));
    add("find", Box::new(|g| {
        g.search.grab_focus();
    }));
    add("find-message", Box::new(|g| g.find_open()));
    add("undo", Box::new(|g| g.undo_last()));
    // Give focused text widgets their own editing commands before dispatching list actions.
    add("edit-undo", Box::new(|g| {
        if !g.edit_focused("text.undo", None) {
            g.undo_last();
        }
    }));
    add("edit-redo", Box::new(|g| {
        g.edit_focused("text.redo", None);
    }));
    add("edit-cut", Box::new(|g| {
        g.edit_focused("clipboard.cut", None);
    }));
    add("edit-copy", Box::new(|g| {
        #[cfg(has_webkit)]
        let web = Some(webkit6::EDITING_COMMAND_COPY.as_str());
        #[cfg(not(has_webkit))]
        let web = None;
        g.edit_focused("clipboard.copy", web);
    }));
    add("edit-paste", Box::new(|g| {
        g.edit_focused("clipboard.paste", None);
    }));
    add("edit-select-all", Box::new(|g| {
        #[cfg(has_webkit)]
        let web = Some(webkit6::EDITING_COMMAND_SELECT_ALL.as_str());
        #[cfg(not(has_webkit))]
        let web = None;
        if g.focus_in_list() && !g.whole_list_ready() { return; }
        if !g.edit_focused("selection.select-all", web) && g.focus_in_list() {
            g.list.selection.select_all();
        }
    }));
    add("find-next", Box::new(|g| g.find_run(true, true)));
    add("find-prev", Box::new(|g| g.find_run(true, false)));
    add("zoom-in", Box::new(|g| g.zoom_by(1.1)));
    add("zoom-out", Box::new(|g| g.zoom_by(1.0 / 1.1)));
    add("zoom-reset", Box::new(|g| g.zoom_by(0.0)));
    add("source", Box::new(|g| g.show_source(false)));
    add("headers", Box::new(|g| g.show_source(true)));
    add("print", Box::new(|g| g.print(None)));
    add("save-messages", Box::new(|g| g.save_messages()));
    add("go-next", Box::new(|g| g.go(true, false)));
    add("go-prev", Box::new(|g| g.go(false, false)));
    add("go-next-unread", Box::new(|g| g.go(true, true)));
    add("go-prev-unread", Box::new(|g| g.go(false, true)));
    for kind in ["message", "folder", "account"] {
        add(&format!("scan-{kind}"), Box::new(move |g| g.scan_selection(kind, false)));
        add(&format!("rescan-{kind}"), Box::new(move |g| g.scan_selection(kind, true)));
    }
    add("scan-cancel", Box::new(|g| g.cancel_scan()));
    add("folder-new", Box::new(|g| g.folder_new()));
    add("folder-rename", Box::new(|g| g.folder_rename()));
    add("folder-delete", Box::new(|g| g.folder_delete()));
    add("folder-read", Box::new(|g| g.folder_mark_read()));
    add("empty-trash", Box::new(|g| g.folder_empty(Some("trash"))));
    add("empty-junk", Box::new(|g| g.folder_empty(Some("junk"))));
    add("forward-attached", Box::new(|g| g.compose_from_message("forward-attached")));
    add("edit-new", Box::new(|g| g.compose_from_message("edit")));
    add("redirect", Box::new(|g| g.redirect_dialog()));
    add("from-template", Box::new(|g| g.template_dialog()));
    add("activity", Box::new(|g| g.activity_window()));
    add("calendar-activity", Box::new(|g| g.calendar_activity()));
    add("address-book", Box::new(|g| {
        g.address_book();
    }));
    add("add-sender", Box::new(|g| g.add_sender()));
    add("calendar", Box::new(|g| {
        g.calendar_window();
    }));
    add("keys", Box::new(|g| g.keys_window()));
    add("subscriptions", Box::new(|g| g.subscriptions_dialog()));
    add("delete", Box::new(|g| g.act(thurn_core::actions::Target::Trash)));
    add("archive", Box::new(|g| g.act(thurn_core::actions::Target::Archive)));
    add("junk", Box::new(|g| g.act(thurn_core::actions::Target::Junk)));
    add("toggle-read", Box::new(|g| g.toggle_flag(store::SEEN)));
    add("toggle-flag", Box::new(|g| g.toggle_flag(store::FLAGGED)));
    marks::install(&gui);
    for (name, read) in [("mark-selection-read", true), ("mark-selection-unread", false)] {
        add(name, Box::new(move |g| {
            if g.large_selection() || g.list.large_thread_selected() {
                g.bulk_selected(bulk::Change::Flag(store::SEEN, Some(read)), true);
            } else {
                let rows = g.list.selected_read_targets();
                g.set_flags(rows, store::SEEN, read);
            }
        }));
    }
    add("browser", Box::new(|g| g.view_in_browser()));
    add("links", Box::new(|g| g.preview.links_btn.popup()));
    let g = Rc::downgrade(&gui);
    gui.default_view_action.connect_change_state(move |_, value| {
        let Some(g) = g.upgrade() else { return };
        let Some(key @ ("clean" | "original" | "text")) = value.and_then(|v| v.str()) else { return };
        let view = DefaultView::parse(key);
        if view != g.default_view() {
            let edit = (vec!["view", "default"], thurn_core::accounts::Value::Str(key.into()));
            if let Err(e) = thurn_core::accounts::update(&g.paths.config_file, "", &[edit]) {
                g.set_status(&format!("Could not save the default message format: {e:#}"), true);
                return;
            }
        }
        g.apply_default_view(view);
        g.show_selected_again();
    });
    window.add_action(&gui.default_view_action);
    let threads = gio::SimpleAction::new_stateful("threads", None, &gui.threaded.get().to_variant());
    let g = Rc::downgrade(&gui);
    threads.connect_activate(move |a, _| {
        let Some(g) = g.upgrade() else { return };
        let on = !g.threaded.get();
        g.threaded.set(on);
        g.plan_folder_warmup();
        a.set_state(&on.to_variant());
        g.reload_rows();
        g.save_state();
    });
    window.add_action(&threads);

    // Persist column order after GTK reorders the header widgets.
    let g = Rc::downgrade(&gui);
    gui.list.view.columns().connect_items_changed(move |_, _, _, _| {
        if let Some(g) = g.upgrade() {
            g.save_state();
        }
    });
    // Keep the subject (including thread controls) visible. Mailbox follows the
    // view until the user explicitly chooses its visibility in either menu.
    for &(key, _) in menus::COLUMNS {
        let Some(column) = gui.list.column(key) else { continue };
        let visible = if key == "mailbox" {
            gui.mailbox_override.get().unwrap_or(gui.view.get() == View::AllInboxes)
        } else if OPTIONAL_COLUMNS.contains(&key) {
            st.extra.iter().any(|h| h == key)
        } else {
            !st.hidden.iter().any(|h| h == key)
        };
        column.set_visible(visible);
        let action = gio::SimpleAction::new_stateful(&format!("col-{key}"), None, &visible.to_variant());
        let g = Rc::downgrade(&gui);
        action.connect_activate(move |_, _| {
            let Some(g) = g.upgrade() else { return };
            let Some(c) = g.list.column(key) else { return };
            let visible = !c.is_visible();
            if key == "mailbox" { g.mailbox_override.set(Some(visible)); }
            c.set_visible(visible);
            g.save_state();
        });
        window.add_action(&action);
        column.connect_visible_notify(move |c| action.set_state(&c.is_visible().to_variant()));
    }

    let tag_menu = gio::Menu::new();
    {
        let items = gio::Menu::new();
        for (i, t) in gui.cfg().tags().iter().enumerate() {
            let label = if i < 9 { format!("{}   ({})", t.name, i + 1) } else { t.name.clone() };
            items.append(Some(&label), Some(&format!("win.tag-{}", i + 1)));
            let a = gio::SimpleAction::new(&format!("tag-{}", i + 1), None);
            let g = Rc::downgrade(&gui);
            a.connect_activate(move |_, _| {
                if let Some(g) = g.upgrade() {
                    g.toggle_tag(Some(i));
                }
            });
            window.add_action(&a);
        }
        tag_menu.append_section(None, &items);
        let none = gio::Menu::new();
        none.append(Some("Remove All Tags   (0)"), Some("win.tag-0"));
        tag_menu.append_section(None, &none);
        let a = gio::SimpleAction::new("tag-0", None);
        let g = Rc::downgrade(&gui);
        a.connect_activate(move |_, _| {
            if let Some(g) = g.upgrade() {
                g.toggle_tag(None);
            }
        });
        window.add_action(&a);
        if let Some(bar) = app.menubar()
            && let Some(message) = (0..bar.n_items()).find_map(|i| {
                let label = bar.item_attribute_value(i, "label", None)?.get::<String>()?;
                (label == "_Message").then(|| bar.item_link(i, "submenu"))?
            })
            && let Ok(message) = message.downcast::<gio::Menu>()
        {
            message.insert_submenu(3, Some("Tag"), &tag_menu);
        }
    }

    // Select the clicked message before dispatching its context-menu action.
    let menu = gio::Menu::new();
    let section = |items: &[(&str, &str)]| {
        let m = gio::Menu::new();
        for (label, action) in items {
            m.append(Some(label), Some(action));
        }
        m
    };
    menu.append_section(None, &section(&[("Reply", "win.reply"), ("Reply All", "win.reply-all"), ("Reply to List", "win.reply-list"), ("Forward", "win.forward")]));
    menu.append_section(None, &section(&[("Forward as Attachment", "win.forward-attached"), ("Redirect…", "win.redirect"), ("Edit as New / Edit Draft", "win.edit-new")]));
    menu.append_submenu(Some("Tag"), &tag_menu);
    let flags = gio::Menu::new();
    menu.append_section(None, &flags);
    let message_scans = gio::Menu::new();
    menu.append_section(None, &message_scans);
    menu.append_section(None, &marks::menu());
    menu.append_section(None, &section(&[("Archive", "win.archive"), ("Move To…", "win.move"), ("Copy To…", "win.copy"), ("Move to Spam", "win.junk"), ("Delete", "win.delete")]));
    menu.append_section(None, &section(&[("Create Rule from Message…", "clicked.rule-from-message"), ("Mute Thread", "win.mute"), ("Block Sender…", "win.block")]));
    menu.append_section(None, &section(&[("Open in Browser", "win.browser"), ("Message Source", "win.source")]));
    menu.append_section(None, &section(&[("Save As…", "win.save-messages"), ("Print…", "win.print")]));
    let popover = context_popover(&menu, &gui.list.view);
    marks::color_flags(popover.upcast_ref());
    // Right-clicking one of several selected messages preserves the selection.
    // Only the clicked row supplies the sender and account for a new rule.
    let clicked = gio::SimpleActionGroup::new();
    let rule = gio::SimpleAction::new("rule-from-message", None);
    let target = Rc::new(RefCell::new(None));
    let (row, weak) = (target.clone(), Rc::downgrade(&gui));
    rule.connect_activate(move |_, _| {
        if let (Some(g), Some(row)) = (weak.upgrade(), row.borrow().as_ref()) {
            g.rule_from_message(row);
        }
    });
    clicked.add_action(&rule);
    popover.insert_action_group("clicked", Some(&clicked));
    let g = Rc::downgrade(&gui);
    *gui.list.context.borrow_mut() = Some(Rc::new(move |pos, w, x, y| {
        let Some(g) = g.upgrade() else { return };
        if !g.list.selection.is_selected(pos) {
            g.list.selection.select_item(pos, true);
        }
        let row = g.list.row_at(pos);
        rule.set_enabled(row.is_some());
        target.replace(row);
        g.scan_menu(&message_scans, true);
        flags.remove_all();
        if g.large_selection() {
            flags.prepend(Some("Mark Selection Unread"), Some("win.mark-selection-unread"));
            flags.prepend(Some("Mark Selection Read"), Some("win.mark-selection-read"));
        } else {
            let (label, read) = g.list.read_menu_action();
            flags.prepend(Some(label), Some(if read { "win.mark-selection-read" } else { "win.mark-selection-unread" }));
        }
        popup_at(&popover, w, &g.list.view, x, y);
    }));
    let folder_scans = gio::Menu::new();
    let fpop = context_popover(&folder_menu(&folder_scans), &gui.folders.view);
    let g = Rc::downgrade(&gui);
    *gui.folders.context.borrow_mut() = Some(Rc::new(move |pos, w, x, y| {
        let Some(g) = g.upgrade() else { return };
        g.folders.selection.set_selected(pos);
        g.scan_menu(&folder_scans, false);
        popup_at(&fpop, w, &g.folders.view, x, y);
    }));

    let f = &gui.preview.find_entry;
    let g = Rc::downgrade(&gui);
    f.connect_search_changed(move |_| {
        if let Some(g) = g.upgrade() {
            g.find_run(false, true);
        }
    });
    for (sig_next, forward) in [(true, true), (false, false)] {
        let g = Rc::downgrade(&gui);
        let run = move || {
            if let Some(g) = g.upgrade() {
                g.find_run(true, forward);
            }
        };
        let r = run.clone();
        if sig_next {
            f.connect_activate(move |_| r());
            f.connect_next_match(move |_| run());
            let g = Rc::downgrade(&gui);
            gui.preview.find_next.connect_clicked(move |_| {
                if let Some(g) = g.upgrade() {
                    g.find_run(true, true);
                }
            });
        } else {
            f.connect_previous_match(move |_| r());
            let g = Rc::downgrade(&gui);
            gui.preview.find_prev.connect_clicked(move |_| {
                if let Some(g) = g.upgrade() {
                    g.find_run(true, false);
                }
            });
        }
    }
    let keys = gtk::EventControllerKey::new();
    let g = Rc::downgrade(&gui);
    keys.connect_key_pressed(move |_, k, _, m| {
        let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
        if (k == gdk::Key::Return || k == gdk::Key::KP_Enter) && m.contains(gdk::ModifierType::SHIFT_MASK) {
            g.find_run(true, false);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    f.add_controller(keys);
    let g = Rc::downgrade(&gui);
    f.connect_stop_search(move |_| {
        if let Some(g) = g.upgrade() {
            g.preview.find_bar.set_visible(false);
            #[cfg(has_html_view)]
            g.html.find("", |_| {});
        }
    });

    // Skip message navigation shortcuts while a text field has focus.
    let keys = gtk::EventControllerKey::new();
    let g = Rc::downgrade(&gui);
    keys.connect_key_pressed(move |_, k, _, m| {
        let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
        if let Some(w) = gtk::prelude::GtkWindowExt::focus(&g.window)
            && (w.is::<gtk::Text>() || w.is::<gtk::TextView>() && w.downcast_ref::<gtk::TextView>().is_some_and(|t| t.is_editable()))
        {
            return glib::Propagation::Proceed;
        }
        if m.intersects(SHORTCUT | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK) {
            return glib::Propagation::Proceed;
        }
        if let Some(d) = k.to_unicode().and_then(|c| c.to_digit(10)) {
            g.toggle_tag(if d == 0 { None } else { Some(d as usize - 1) });
            return glib::Propagation::Stop;
        }
        match k {
            gdk::Key::n => g.go(true, true),
            gdk::Key::p => g.go(false, true),
            gdk::Key::f | gdk::Key::bracketright => g.go(true, false),
            gdk::Key::b | gdk::Key::bracketleft => g.go(false, false),
            k if g.focus_in_list() && menus::letter(&g, k) => {}
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    gui.window.add_controller(keys);

    // Open drafts in the editor and other messages in a reader window.
    let g = Rc::downgrade(&gui);
    gui.list.view.connect_activate(move |_, position| {
        let Some(g) = g.upgrade() else { return };
        g.list.selection.select_item(position, true);
        let Some(r) = g.list.selected() else { return };
        let role = g.store.folder_special(r.folder_id).ok().flatten();
        if role.as_deref() == Some("drafts") {
            g.compose_from_message("edit");
        } else if role.as_deref() == Some("templates") {
            g.new_from_template(r.id);  // Templates start a fresh composition on every use.
        } else {
            msgwin::MessageWindow::open(&g, r);
        }
    });

    for name in ["compose", "reply", "reply-all", "reply-list", "forward"] {
        add(name, Box::new(move |g| g.start_compose(name)));
    }
    add("mute", Box::new(|g| g.toggle_mute()));
    add("block", Box::new(|g| g.toggle_block()));
    // Internal drops file messages. External drops export .eml files.
    let g = Rc::downgrade(&gui);
    *gui.list.drag.borrow_mut() = Some(Rc::new(move |pos| g.upgrade()?.drag_content(pos)));
    let g = Rc::downgrade(&gui);
    *gui.folders.on_hover.borrow_mut() = Some(Rc::new(move |folder| {
        if let Some(g) = g.upgrade() { g.prefetch_folder(folder); }
    }));
    let g = Rc::downgrade(&gui);
    *gui.folders.on_drop.borrow_mut() = Some(Rc::new(move |folder, ids, moving| {
        if let Some(g) = g.upgrade() {
            g.drop_on_folder(folder, ids, moving);
        }
    }));
    add("move", Box::new(|g| g.move_dialog()));
    add("settings", Box::new(|g| settings::Settings::open(g)));
    menus::install(&gui, app);
    gui.install_lifetime(app);

    gui.wake_at(Instant::now() + Duration::from_millis(100));
    let first_run = gui.cfg().accounts.is_empty() && gui.cfg().dav.is_empty()
        && gui.cfg().local.is_empty() && !thurn_core::store::local_pim::has_collections(&gui.store)?;
    if show_mail || archive.is_some() || first_run {
        window.present();
    }
    #[cfg(target_os = "macos")]
    if let Some(renderer) = window.renderer() {
        log::info!("GTK renderer: {}", renderer.type_().name());
    }
    profile::startup(&window);
    if let Some(result) = archive {
        let (title, detail) = match result {
            Ok(detail) => ("Account update", format!("{detail} Server data was left in place.")),
            Err(e) => ("Could not convert mail to a local archive", format!("{e:#}")),
        };
        gtk::AlertDialog::builder().message(title).detail(detail).build().show(Some(&window));
    }
    if first_run {
        let g = gui.clone();
        glib::idle_add_local_once(move || {
            settings::Settings::open(&g);
            if let Some(settings) = g.settings.borrow().as_ref() { settings.add_dialog(); }
        });
    }
    for notice in sign_in_notices {
        gui.set_status(&notice, true);
        gui.record_activity(&notice, true);
    }
    let (weak, paths, cfg) = (gui.weak.clone(), gui.paths.clone(), gui.cfg());
    glib::spawn_future_local(async move {
        let snapshot = cfg.clone();
        let Ok(Some(notice)) = gio::spawn_blocking(move ||
            profile::timed("gtk_scanner_probe", || thurn_core::filters::Filters::detect(&snapshot, &paths).startup_notice(&snapshot))).await else { return };
        let Some(gui) = weak.upgrade().filter(|g| Arc::ptr_eq(&g.cfg(), &cfg)) else { return };
        gui.set_status(&notice, true);
        gui.record_activity(&notice, true);
        // Only send startup filter notifications to the Unix desktop.
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(app) = gui.window.application() {
            let n = gio::Notification::new("Mail filters");
            n.set_body(Some(&notice));
            app.send_notification(Some("filter-availability"), &n);
        }
    });
    if let Some(dir) = demo {
        compose::demo(&gui, dir);
    }
    if let Some(dir) = demo_settings {
        settings::demo(&gui, dir);
    }
    if std::env::args().any(|a| a == "--demo-quote") {
        compose::demo_quote(&gui);
    }
    if let Some(dir) = std::env::args().skip_while(|a| a != "--demo-rich").nth(1) {
        compose::demo_rich(&gui, dir.into());
    }
    if std::env::args().any(|a| a == "--demo-rules") {
        let g = Rc::downgrade(&gui);
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            let Some(g) = g.upgrade() else { return };
            g.list.selection.select_item(0, true);
            let first = g.list.selected().unwrap();
            g.toggle_mute();
            eprintln!("demo: muted {:?}: {:?} ({})", first.subject, first.message_id.as_ref().map(|m| g.store.is_muted(m).unwrap()), g.status.text());
            g.list.selection.select_item(1, true);
            let second = g.list.selected().unwrap();
            let studio = g.folder_list.borrow().iter().find(|f| f.name == "Studio").map(|f| f.id).unwrap();
            g.drop_on_folder(studio, vec![second.id], true);
            eprintln!("demo: dropped {:?} on Studio ({})", second.subject, g.status.text());
        });
        let w = window.clone();
        glib::timeout_add_local_once(Duration::from_millis(7000), move || w.close());
    }
    if let Some(folder) = std::env::args().skip_while(|a| a != "--demo-move").nth(1) {
        let g = Rc::downgrade(&gui);
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            let Some(g) = g.upgrade() else { return };
            g.list.selection.select_item(0, true);
            eprintln!("demo: moving {:?}", g.list.selected().map(|r| r.subject));
            g.move_dialog();
            for w in gtk::Window::list_toplevels() {
                let Ok(win) = w.downcast::<gtk::Window>() else { continue };
                if !win.title().is_some_and(|t| t.starts_with("Move ")) {
                    continue;
                }
                let mut stack = vec![win.upcast::<gtk::Widget>()];
                while let Some(x) = stack.pop() {
                    if let Some(e) = x.downcast_ref::<gtk::SearchEntry>() {
                        e.set_text(&folder);
                        let e2 = e.clone();
                        glib::timeout_add_local_once(Duration::from_millis(600), move || e2.emit_activate());
                    }
                    let mut c = x.first_child();
                    while let Some(ch) = c {
                        c = ch.next_sibling();
                        stack.push(ch);
                    }
                }
            }
        });
        let w = window.clone();
        glib::timeout_add_local_once(Duration::from_millis(8000), move || w.close());
    }

    // The screenshot action test runs destructive commands. Use a disposable profile.
    if screenshot.is_some() && std::env::var_os("THURN_SHOT_ACTIONS").is_some() {
        fn walk(m: &gio::MenuModel, out: &mut Vec<(String, Option<glib::Variant>, String)>) {
            for i in 0..m.n_items() {
                let label = m.item_attribute_value(i, "label", None).and_then(|v| v.get::<String>()).unwrap_or_default();
                if let Some(a) = m.item_attribute_value(i, "action", None).and_then(|v| v.get::<String>()) {
                    out.push((a, m.item_attribute_value(i, "target", None), label.clone()));
                }
                for link in ["section", "submenu"] {
                    if let Some(sub) = m.item_link(i, link) {
                        walk(&sub, out);
                    }
                }
            }
        }
        let mut items = vec![];
        if let Some(bar) = app.menubar() {
            walk(&bar, &mut items);
        }
        // Run irreversible actions and exit commands last, if enabled.
        let skip = ["app.quit", "app.close-window", "win.print", "win.accounts-import"];
        let late = ["win.delete", "win.junk", "win.archive", "win.empty-trash", "win.empty-junk", "win.folder-delete", "win.block", "win.move-again", "win.folder-rename"];
        items.retain(|(a, _, _)| !skip.contains(&a.as_str()));
        items.sort_by_key(|(a, _, _)| late.contains(&a.as_str()));
        let mut seen = std::collections::HashSet::new();
        items.retain(|(a, t, _)| seen.insert(format!("{a}{t:?}")));
        eprintln!("ACTIONS: {} to try", items.len());
        let g = Rc::downgrade(&gui);
        let app2 = app.clone();
        let queue = Rc::new(RefCell::new(items.into_iter()));
        glib::timeout_add_local(Duration::from_millis(1300), move || {
            let Some(g) = g.upgrade() else { return glib::ControlFlow::Break };
            // Message actions require an active selection throughout the test.
            if g.list.selected().is_none() && g.list.len() > 0 {
                g.list.selection.select_item(0, true);
            }
            let Some((action, target, label)) = queue.borrow_mut().next() else {
                eprintln!("ACTIONS: done");
                return glib::ControlFlow::Break;
            };
            let (group, name) = action.split_once('.').unwrap_or(("win", &action));
            let found: Option<gio::Action> = if group == "app" { app2.lookup_action(name) } else { g.window.lookup_action(name) };
            let state = match &found {
                None => "MISSING",
                Some(a) if !a.is_enabled() => "DISABLED",
                Some(_) => "ok",
            };
            g.set_status("", false);
            if found.as_ref().is_some_and(|a| a.is_enabled()) {
                if group == "app" {
                    gio::prelude::ActionGroupExt::activate_action(&app2, name, target.as_ref());
                } else {
                    gio::prelude::ActionGroupExt::activate_action(&g.window, name, target.as_ref());
                }
            }
            let g2 = Rc::downgrade(&g);
            let (action, label) = (action.clone(), label.clone());
            glib::timeout_add_local_once(Duration::from_millis(900), move || {
                let Some(g) = g2.upgrade() else { return };
                let wins: Vec<String> = gtk::Window::list_toplevels().into_iter().filter_map(|w| w.downcast::<gtk::Window>().ok()).filter(|w| w.is_visible()).filter_map(|w| w.title().map(|t| t.to_string())).filter(|t| t != "thurn").collect();
                eprintln!("ACTION {action:<28} [{state}] {label:<32} status: {:?}  windows: {wins:?}", g.status.text());
                // Close each action's dialogs before testing the next command.
                for w in gtk::Window::list_toplevels() {
                    if let Ok(w) = w.downcast::<gtk::Window>()
                        && w.is_visible()
                        && !w.is::<gtk::ApplicationWindow>()
                    {
                        w.close();
                    }
                }
            });
            glib::ControlFlow::Continue
        });
    }

    if let Some(path) = screenshot {
        if let Ok(q) = std::env::var("THURN_SHOT_SEARCH") {
            gui.search.set_text(&q);
        }
        if let Ok(p) = std::env::var("THURN_SHOT_LATER_DIALOG") {
            let g = Rc::downgrade(&gui);
            glib::timeout_add_local_once(Duration::from_millis(1000), move || {
                let Some(g) = g.upgrade() else { return };
                g.start_compose("compose");
                glib::timeout_add_local_once(Duration::from_millis(500), move || {
                    for w in gtk::Window::list_toplevels() {
                        if let Ok(w) = w.downcast::<gtk::Window>()
                            && w.title().is_some_and(|t| t.contains("New Message"))
                        {
                            let later = compose::find_button(w.upcast_ref(), "Send Later…");
                            if let Some(b) = later {
                                b.emit_clicked();
                            }
                        }
                    }
                    glib::timeout_add_local_once(Duration::from_millis(600), move || {
                        for w in gtk::Window::list_toplevels() {
                            if let Ok(w) = w.downcast::<gtk::Window>()
                                && w.title().as_deref() == Some("Send Later")
                            {
                                compose::snapshot(&w, std::path::Path::new(&p));
                            }
                        }
                    });
                });
            });
        }
        let g = Rc::downgrade(&gui);
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            if let Some(g) = g.upgrade() {
                if g.list.selected().is_none() && g.list.len() > 0 {
                    g.list.selection.select_item(0, true);
                }
                if let Some(r) = g.list.selected() {
                    let thread = g.list.thread_of(r.id);
                    if thread.len() > 1 {
                        g.list.select_ids(&[thread.last().unwrap().id]);
                    }
                }
                g.show_selected(true);
                match std::env::var("THURN_SHOT_VIEW").as_deref() {
                    Ok("original") => g.preview.original_btn.emit_clicked(),
                    Ok("text") => g.preview.text_btn.emit_clicked(),
                    _ => {}
                }
                for k in std::env::var("THURN_SHOT_GO").unwrap_or_default().chars() {
                    match k {
                        'n' => g.go(true, true),
                        'p' => g.go(false, true),
                        'f' => g.go(true, false),
                        'b' => g.go(false, false),
                        _ => {}
                    }
                    eprintln!("go {k}: {}", g.list.selected().map(|r| r.subject).unwrap_or_default());
                }
                // Exercise a sync-style refresh while a message stays open.
                if std::env::var_os("THURN_SHOT_RELOAD").is_some() {
                    let before = (g.shown.get().map(|(id, _)| id), g.original.get());
                    g.reload_rows();
                    eprintln!("reload: before {before:?}, after {:?}", (g.shown.get().map(|(id, _)| id), g.original.get()));
                }
                for at in std::env::var("THURN_SHOT_SYNC").unwrap_or_default().split(',').filter_map(|t| t.parse::<u64>().ok()) {
                    let g2 = Rc::downgrade(&g);
                    glib::timeout_add_local_once(Duration::from_millis(at), move || {
                        if let Some(g) = g2.upgrade() {
                            g.engine.sync_now();
                        }
                    });
                }
                if let Ok(keys) = std::env::var("THURN_SHOT_LATER") {
                    let g2 = Rc::downgrade(&g);
                    glib::timeout_add_local_once(Duration::from_millis(1500), move || {
                        if let Some(g) = g2.upgrade() {
                            for k in keys.chars() {
                                match k {
                                    'c' => g.preview.html_btn.emit_clicked(),
                                    'o' => g.preview.original_btn.emit_clicked(),
                                    's' => g.list.view.sort_by_column(g.list.column("subject"), gtk::SortType::Ascending),
                                    d @ '0'..='9' => {
                                        let n = d.to_digit(10).unwrap_or(0) as usize;
                                        g.toggle_tag(if n == 0 { None } else { Some(n - 1) });
                                    }
                                    'z' => g.zoom_by(1.5),
                                    'C' => {
                                        let w = g.calendar_window();
                                        let view = std::env::var("THURN_SHOT_CAL").unwrap_or_default();
                                        let date = std::env::var("THURN_SHOT_DATE").ok().and_then(|d| jiff::civil::Date::strptime("%Y-%m-%d", &d).ok());
                                        w.shot_setup(&view, date);
                                        glib::timeout_add_local_once(Duration::from_millis(3500), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.clone().downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| t.starts_with("Calendar"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/tool.png"));
                                                }
                                                if let Ok(w) = w.clone().downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| t.starts_with("Event") || t.starts_with("New Event"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/tool2.png"));
                                                }
                                            }
                                        });
                                    }
                                    k @ ('B' | 'R') => {
                                        if k == 'R' { g.add_sender() } else { g.address_book().select_first_later() }
                                        glib::timeout_add_local_once(Duration::from_millis(3500), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| t.starts_with("Address Book"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/tool.png"));
                                                }
                                            }
                                        });
                                    }
                                    'G' => gio::prelude::ActionGroupExt::activate_action(&g.window, "threads-expand", None),
                                    k @ ('X' | 'H') => {
                                        gio::prelude::ActionGroupExt::activate_action(&g.window, if k == 'X' { "doctor" } else { "shortcuts" }, None);
                                        if k == 'X' && std::env::var_os("THURN_SHOT_DOCTOR_START").is_some() {
                                            glib::timeout_add_local_once(Duration::from_millis(500), || {
                                                for w in gtk::Window::list_toplevels() {
                                                    if let Some(b) = compose::find_button(&w, "Start") {
                                                        b.emit_clicked();
                                                    }
                                                }
                                            });
                                        }
                                        glib::timeout_add_local_once(Duration::from_millis(4000), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| t.starts_with("Connection Doctor") || t.starts_with("Keyboard"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/tool.png"));
                                                }
                                            }
                                        });
                                    }
                                    'V' => {
                                        g.calendar_activity();
                                        glib::timeout_add_local_once(Duration::from_millis(2500), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| t.starts_with("Calendar Activity"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/tool.png"));
                                                }
                                            }
                                        });
                                    }
                                    k @ ('K' | 'Y') => {
                                        if k == 'K' { g.keys_window() } else { g.activity_window() }
                                        glib::timeout_add_local_once(Duration::from_millis(1200), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| t.starts_with("Keys") || t.starts_with("Activity"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/tool.png"));
                                                }
                                            }
                                        });
                                    }
                                    'E' => {
                                        let raw = std::fs::read(std::env::var("THURN_SHOT_URI").unwrap_or_default()).unwrap_or_default();
                                        if let Some(a) = g.cfg().mail_accounts().next() && let Ok(d) = thurn_core::compose::Draft::edit_as_new(&g.cfg(), &a.name, &raw, true) {
                                            compose::Compose::open(&g, d, None, None);
                                        }
                                        glib::timeout_add_local_once(Duration::from_millis(1200), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| !t.starts_with("thurn"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/opened.png"));
                                                }
                                            }
                                        });
                                    }
                                    'O' => {
                                        let uri = std::env::var("THURN_SHOT_URI").unwrap_or_default();
                                        if uri.starts_with("mailto:") {
                                            g.open_mailto(&uri);
                                        } else {
                                            g.open_eml(std::path::Path::new(&uri));
                                        }
                                        glib::timeout_add_local_once(Duration::from_millis(1200), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| !t.starts_with("thurn"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/opened.png"));
                                                }
                                            }
                                        });
                                    }
                                    'S' => {
                                        g.folders.selection.set_selected(1);
                                        g.subscriptions_dialog();
                                        glib::timeout_add_local_once(Duration::from_millis(2500), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| t.starts_with("Subscriptions"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/subs.png"));
                                                }
                                            }
                                        });
                                    }
                                    'I' => {
                                        if let Some(a) = g.cfg().mail_accounts().next() && let Ok(d) = thurn_core::compose::Draft::new(&g.cfg(), &a.name) {
                                            let c = compose::Compose::open(&g, d, None, None);
                                            if let Some(raw) = c.demo_inline(std::path::Path::new("/tmp/pixel.png")) {
                                                let _ = std::fs::write("/tmp/inline.eml", raw);
                                            }
                                        }
                                    }
                                    'N' => {
                                        g.start_compose("compose");
                                        glib::timeout_add_local_once(Duration::from_millis(800), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && w.title().is_some_and(|t| t.contains("New Message"))
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/newmsg.png"));
                                                }
                                            }
                                        });
                                    }
                                    'T' => {
                                        g.template_dialog();
                                        glib::timeout_add_local_once(Duration::from_millis(800), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && w.title().as_deref() == Some("New Message from Template")
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/templates.png"));
                                                }
                                            }
                                        });
                                    }
                                    #[cfg(has_html_view)]
                                    'J' => {
                                        let g3 = Rc::downgrade(&g);
                                        glib::timeout_add_local_once(Duration::from_millis(1000), move || {
                                            if let Some(g) = g3.upgrade() {
                                                g.html.scroll_lines(6.0);
                                            }
                                        });
                                    }
                                    'Z' => g.zoom_by(0.0),
                                    'd' => {
                                        g.act(thurn_core::actions::Target::Trash);
                                        glib::timeout_add_local_once(Duration::from_millis(800), || {
                                            for w in gtk::Window::list_toplevels() {
                                                if let Ok(w) = w.downcast::<gtk::Window>()
                                                    && !w.is::<gtk::ApplicationWindow>()
                                                    && w.is_visible()
                                                {
                                                    compose::snapshot(&w, std::path::Path::new("/tmp/dialog.png"));
                                                }
                                            }
                                        });
                                    }
                                    'u' => g.undo_last(),
                                    'A' => {
                                        g.list.selection.select_all();
                                    }
                                    'P' => g.print(std::env::var("THURN_SHOT_PDF2").ok().map(Into::into)),
                                    'w' => {
                                        if let Some(r) = g.list.selected() {
                                            msgwin::MessageWindow::open(&g, r);
                                            glib::timeout_add_local_once(Duration::from_millis(1500), || {
                                                for w in gtk::Window::list_toplevels() {
                                                    if let Ok(w) = w.downcast::<gtk::Window>()
                                                        && w.child().is_some_and(|c| c.is::<gtk::Box>())
                                                        && w.default_width() == 900
                                                        && w.default_height() == 800
                                                    {
                                                        compose::snapshot(&w, std::path::Path::new("/tmp/msgwin.png"));
                                                    }
                                                }
                                            });
                                        }
                                    }
                                    _ => g.go(k == 'f', false),
                                }
                            }
                        }
                    });
                }
                if let Ok(t) = std::env::var("THURN_SHOT_FIND") {
                    g.find_open();
                    g.preview.find_entry.set_text(&t);
                }
                if let Ok(p) = std::env::var("THURN_SHOT_SOURCE") {
                    g.show_source(false);
                    glib::timeout_add_local_once(Duration::from_millis(800), move || {
                        for w in gtk::Window::list_toplevels() {
                            if let Ok(w) = w.downcast::<gtk::Window>()
                                && w.title().is_some_and(|t| t.starts_with("Source"))
                            {
                                compose::snapshot(&w, std::path::Path::new(&p));
                                w.close();
                            }
                        }
                    });
                }
                if let Ok(p) = std::env::var("THURN_SHOT_PDF") {
                    g.print(Some(p.into()));
                }
            }
        });
        let w = window.clone();
        let wait = std::env::var("THURN_SHOT_WAIT").ok().and_then(|v| v.parse().ok()).unwrap_or(3500);
        let gd = Rc::downgrade(&gui);
        glib::timeout_add_local_once(Duration::from_millis(wait), move || {
            if std::env::var_os("THURN_SHOT_DUMP").is_some()
                && let Some(g) = gd.upgrade()
            {
                fn dump(w: &gtk::Widget, depth: usize) {
                    if depth > 6 {
                        return;
                    }
                    eprintln!("{}{} {}x{} visible={}", "  ".repeat(depth), w.type_().name(), w.width(), w.height(), w.is_visible());
                    let mut c = w.first_child();
                    while let Some(x) = c {
                        dump(&x, depth + 1);
                        c = x.next_sibling();
                    }
                }
                dump(g.preview.root.upcast_ref(), 0);
            }
            let paintable = gtk::WidgetPaintable::new(Some(&w));
            let snap = gtk::Snapshot::new();
            paintable.snapshot(&snap, w.width() as f64, w.height() as f64);
            let finish = move |snap: gtk::Snapshot| {
                let saved = snap
                    .to_node()
                    .and_then(|node| w.native().and_then(|n| n.renderer()).map(|r| r.render_texture(&node, None)))
                    .map(|tex| tex.save_to_png(&path));
                match saved {
                    Some(Ok(())) => eprintln!("screenshot: {}", path.display()),
                    _ => eprintln!("screenshot failed"),
                }
                // The first-run setup dialog may still hold the screenshot
                // application open after the main window closes.
                let app = w.application();
                w.close();
                if let Some(app) = app {
                    app.quit();
                }
            };
            #[cfg(all(target_os = "macos", has_html_view))]
            if let Some(g) = gd.upgrade() && g.html.widget.is_mapped() {
                return g.html.snapshot(&g.window, snap, finish);
            }
            finish(snap);
        });
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn register() -> std::io::Result<()> {
    println!("Run scripts/install-local.py and open Thurn.app to register file types and mailto links with macOS.");
    Ok(())
}

#[cfg(windows)]
fn register() -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported,
        "Windows file association registration is unavailable in this build."))
}

#[cfg(all(unix, not(target_os = "macos")))]
/// `thurn --register`: a desktop entry in ~/.local/share/applications,
/// so the desktop offers thurn for mail links, messages, calendars, and contacts (choose it in
/// Settings → Default Applications, or `xdg-mime default dev.thurn.Mail.desktop x-scheme-handler/mailto`).
fn register() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let data = glib::user_data_dir();
    let theme = data.join("icons/hicolor");
    let icons = theme.join("scalable/apps");
    std::fs::create_dir_all(&icons)?;
    let icon = icons.join("dev.thurn.Mail.svg");
    std::fs::write(&icon, include_bytes!("../../../packaging/dev.thurn.Mail.svg"))?;
    if theme.join("icon-theme.cache").is_file() {
        let _ = std::process::Command::new("gtk-update-icon-cache").args(["-f", "-t"]).arg(&theme).status();
    }

    let dir = data.join("applications");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("dev.thurn.Mail.desktop");
    let desktop = include_str!("../../../packaging/dev.thurn.Mail.desktop")
        .replace("Exec=thurn ", &format!("Exec={} ", background::desktop_exec(&exe)?));
    std::fs::write(&file, desktop)?;
    println!("Installed {}", icon.display());
    let _ = std::process::Command::new("update-desktop-database").arg(&dir).status();
    println!("Installed {}", file.display());
    println!("To use Thurn for mail links, choose it as your default email application.");
    println!("For contact files: xdg-mime default dev.thurn.Mail.desktop text/vcard");
    println!("For calendar files: xdg-mime default dev.thurn.Mail.desktop text/calendar");
    println!("For mail: xdg-mime default dev.thurn.Mail.desktop x-scheme-handler/mailto message/rfc822");
    Ok(())
}

// A failed pre-commit conversion can be reported in the normal window.
// A committed conversion must be recovered before the engine can start.
fn finish_archive(requested: bool) -> anyhow::Result<Option<anyhow::Result<String>>> {
    use thurn_core::store::verify;
    let paths = Paths::discover()?;
    if requested {
        let result = verify::Request::read(std::io::stdin().lock())
            .and_then(|request| verify::convert(&paths, &request));
        if result.is_ok() {
            return Ok(Some(result));
        }
        return Ok(verify::recover(&paths)?.map(Ok).or(Some(result)));
    }
    Ok(verify::recover(&paths)?.map(Ok))
}

// The old instance owns the profile until shutdown. Wait before opening
// any Thurn files, keeping stdin available for an archive conversion request.
#[cfg(windows)]
fn wait_for_exit(pid: u32) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    // SAFETY: OpenProcess returns an owned handle or null if the process
    // is already gone or inaccessible. Request only the right to wait.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(());
        }
        return Err(error);
    }
    // SAFETY: this is the sole owner and the handle stays open for the wait.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn html_enabled() -> bool {
    #[cfg(has_webkit)]
    if std::env::var_os("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS").is_some() { return false; }
    cfg!(has_html_view)
}

fn main() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{}", thurn_core::build::version("thurn"));
        return glib::ExitCode::SUCCESS;
    }
    #[cfg(has_webkit)]
    if std::env::var_os("GST_REGISTRY").is_none() {
        // WebKit's bindGStreamerData mounts the registry's parent writable.
        // Its implicit path would expose the entire cache to the page process.
        // https://github.com/WebKit/WebKit/blob/main/Source/WebKit/UIProcess/Launcher/glib/BubblewrapLauncher.cpp
        let file = glib::user_cache_dir().join("gstreamer-1.0").join(format!("registry.{}.bin", std::env::consts::ARCH));
        // SAFETY: Before GTK, WebKit or worker threads start.
        unsafe { std::env::set_var("GST_REGISTRY", file) };
    }
    #[cfg(all(windows, has_html_view))]
    let _apartment = htmlview::init();
    #[cfg(windows)]
    if let Some(pid) = std::env::args().nth(1)
        .and_then(|arg| arg.strip_prefix("--wait-for-exit=")?.parse().ok())
        && let Err(error) = wait_for_exit(pid)
    {
        eprintln!("Could not wait for Thurn to exit: {error}");
        return glib::ExitCode::FAILURE;
    }
    // Reduce GTK's graphics allocations on macOS. Native WKWebView handles
    // HTML independently. Keep explicit renderer overrides for profiling.
    #[cfg(target_os = "macos")]
    if std::env::var_os("GSK_RENDERER").is_none() {
        // SAFETY: Set the process default before GTK or worker threads start.
        unsafe { std::env::set_var("GSK_RENDERER", "cairo") };
    }
    #[cfg(target_os = "macos")]
    if let Err(error) = macos::bundle_resources() {
        eprintln!("Cannot load Thurn.app resources: {error:#}");
        return glib::ExitCode::FAILURE;
    }
    profile::enable();
    thurn_core::configure_allocator();
    // Prefer shared memory because DMA-BUF can leave WebKit pages blank on NVIDIA X11 and remote
    // desktops. Set WEBKIT_DISABLE_DMABUF_RENDERER=0 to test GPU rendering.
    #[cfg(has_webkit)]
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        // SAFETY: This runs before any threads start.
        unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
    }
    if args.iter().any(|a| a == "--register") {
        return match register() {
            Ok(()) => glib::ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("thurn: {e}");
                glib::ExitCode::FAILURE
            }
        };
    }
    let screenshot = args.iter().position(|a| a == "--screenshot").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let demo = args.iter().position(|a| a == "--demo-compose").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let demo_settings = args.iter().position(|a| a == "--demo-settings").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    if let Ok(paths) = Paths::discover() {
        let _ = thurn_core::logging::init(&paths);
    }
    log::info!("thurn {} started", thurn_core::build::describe());
    #[cfg(has_webkit)]
    if !html_enabled() {
        log::warn!("WebKit sandbox disabled. Showing HTML mail as text.");
        if args.iter().any(|a| a == "--compare-clean") { return glib::ExitCode::FAILURE; }
    }
    #[cfg(has_webkit)]
    if let Some(i) = args.iter().position(|a| a == "--compare-clean") {
        let (list, out) = (args.get(i + 1).cloned().unwrap_or_default(), args.get(i + 2).cloned().unwrap_or_else(|| "clean-report.txt".into()));
        let app = gtk::Application::builder().application_id("dev.thurn.Compare").flags(gio::ApplicationFlags::NON_UNIQUE).build();
        app.connect_activate(move |app| compare::run(app, list.clone().into(), out.clone().into()));
        return app.run_with_args(&args[..1]);
    }
    // Route external mail links and files to the running instance. Development profiles run
    // separately.
    let dev = screenshot.is_some() || demo.is_some() || demo_settings.is_some() || args.iter().any(|a| a.starts_with("--demo"));
    let flags = if dev { gio::ApplicationFlags::NON_UNIQUE } else { gio::ApplicationFlags::HANDLES_OPEN };
    #[cfg(target_os = "linux")]
    let flags = if dev { flags } else { flags | gio::ApplicationFlags::HANDLES_COMMAND_LINE };
    let app = gtk::Application::builder().application_id("dev.thurn.Mail").flags(flags).build();
    let launches = background::launches(&app);
    #[cfg(target_os = "macos")]
    if !dev {
        macos::init_notifications();
    }
    app.connect_startup(menus);
    let start = {
        let (screenshot, demo, demo_settings) = (screenshot.clone(), demo.clone(), demo_settings.clone());
        move |app: &gtk::Application, archive: Option<anyhow::Result<String>>| -> bool {
            if GUI.with(|g| g.borrow().is_some()) {
                return true;
            }
            let queued = launches.take();
            let show = queued.is_empty();
            match build_ui(app, screenshot.clone(), demo.clone(), demo_settings.clone(), archive, show) {
                Ok(()) => {
                    if let Some(gui) = GUI.with(|g| g.borrow().clone()) {
                        for action in queued { gui.launch(action); }
                    }
                    true
                }
                Err(e) => {
                    eprintln!("thurn: {e:#}");
                    log::error!("{e:#}");
                    app.quit();
                    false
                }
            }
        }
    };
    // Run the final refresh in the replacement process before starting any
    // sync workers. Keep the progress window responsive and queue file opens.
    let pending = Rc::new(RefCell::new(None::<Vec<gio::File>>));
    {
        let requested = args.iter().any(|a| a == "--finish-archive");
        let pending = pending.clone();
        let start = start.clone();
        app.connect_startup(move |app| {
            pending.replace(Some(Vec::new()));
            let (app, pending, start) = (app.clone(), pending.clone(), start.clone());
            let hold = app.hold();
            glib::spawn_future_local(async move {
                let _hold = hold;
                #[cfg(unix)]
                if let Err(error) = Paths::discover().and_then(|paths| thurn_core::store::privacy::prepare(&paths)) {
                    let dialog = gtk::AlertDialog::builder().message("Cannot protect Thurn’s private storage")
                        .detail(format!("{error:#}")).buttons(["Quit"]).build();
                    let _ = dialog.choose_future(gtk::Window::NONE).await;
                    return app.quit();
                }
                match vault::prepare(&app).await {
                    Ok(true) => {}
                    Ok(false) => return app.quit(),
                    Err(error) => {
                        let dialog = gtk::AlertDialog::builder().message("Cannot open the credential vault")
                            .detail(format!("{error:#}")).buttons(["Quit"]).build();
                        let _ = dialog.choose_future(gtk::Window::NONE).await;
                        return app.quit();
                    }
                }
                if !requested && matches!(Paths::discover().and_then(|paths|
                    thurn_core::store::verify::recovery_needed(&paths)), Ok(false)) {
                    let files = pending.take().unwrap_or_default();
                    if start(&app, None) && !files.is_empty() {
                        app.open(&files, "");
                    }
                    return;
                }
                let title = if requested { "Convert to Local Archive" } else { "Account recovery" };
                let window = gtk::Window::builder().application(&app).title(title)
                    .deletable(false).resizable(false).build();
                let panel = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                panel.set_margin_top(20);
                panel.set_margin_bottom(20);
                panel.set_margin_start(20);
                panel.set_margin_end(20);
                panel.append(&gtk::Spinner::builder().spinning(true).build());
                let status = if requested { "Finishing sync and preparing your local archive…" }
                    else { "Finishing pending account changes…" };
                panel.append(&gtk::Label::new(Some(status)));
                window.set_child(Some(&panel));
                window.present();
                let result = gio::spawn_blocking(move || finish_archive(requested))
                    .await.unwrap_or_else(|_| Err(anyhow::anyhow!("Account update was interrupted.")));
                let result = match result {
                    Ok(result) => result,
                    Err(error) => {
                        log::error!("{error:#}");
                        gtk::AlertDialog::builder().message("Could not open Thurn")
                            .detail(format!("{error:#}")).buttons(["Close"]).build()
                            .choose(Some(&window), gio::Cancellable::NONE, move |_| app.quit());
                        return;
                    }
                };
                let files = pending.take().unwrap_or_default();
                if start(&app, result) && !files.is_empty() {
                    app.open(&files, "");
                }
                window.destroy();
            });
        });
    }
    let s2 = start.clone();
    let waiting = pending.clone();
    app.connect_activate(move |app| {
        if waiting.borrow().is_none() && s2(app, None)
            && let Some(g) = GUI.with(|g| g.borrow().clone())
        {
            g.window.present();
        }
    });
    app.connect_open(move |app, files, _| {
        if let Some(queue) = pending.borrow_mut().as_mut() {
            queue.extend_from_slice(files);
            return;
        }
        if !start(app, None) {
            return;
        }
        let Some(g) = GUI.with(|g| g.borrow().clone()) else { return };
        for f in files {
            let uri = f.uri().to_string();
            if uri.to_ascii_lowercase().starts_with("mailto:") {
                g.open_mailto(&uri);
            } else if let Some(p) = f.path() {
                let ext = p.extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase();
                match ext.as_str() {
                    "ics" | "vcs" | "ical" | "icalendar" => g.calendar_window().open_calendar_file(f),
                    "vcf" | "vcard" | "icard" => g.address_book().open_contact_file(f),
                    "eml" => g.open_eml(&p),
                    _ => {
                        let mime = f.query_info("standard::content-type", gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE)
                            .ok().and_then(|info| info.content_type()).unwrap_or_default();
                        if gio::content_type_is_a(&mime, "text/calendar") {
                            g.calendar_window().open_calendar_file(f);
                        } else if gio::content_type_is_a(&mime, "text/vcard") {
                            g.address_book().open_contact_file(f);
                        } else {
                            g.open_eml(&p);
                        }
                    }
                }
            }
        }
    });
    // Forward file arguments and known desktop actions to the primary instance.
    let mut pass = vec![args[0].clone()];
    if !dev {
        pass.extend(args[1..].iter().filter(|a| !a.starts_with("--")
            || background::Action::parse(a).is_some()).cloned());
    }
    #[cfg(has_webkit)]
    let _shutdown = htmlview::Shutdown;
    app.run_with_args(&pass)
}

#[cfg(test)]
mod local_pim_test;

#[test]
#[ignore = "requires isolated GTK"]
fn registered_actions_match_the_menu_contract() -> anyhow::Result<()> {
    let (app, g, ..) = live::tests::test_mailboxes()?;
    let names = |actions: Vec<glib::GString>| {
        let mut list: Vec<_> = actions.iter().map(|name| name.as_str()).collect();
        list.sort_unstable();
        list.join(" ")
    };
    assert_eq!(names(app.list_actions()), "close-window front main-window paste-quote quit show-message window");
    assert_eq!(names(g.window.list_actions()), [
        "about accounts-export accounts-import activity add-sender address-book apply-rules archive",
        "block browser cal-export cal-import calendar calendar-activity col-account col-attach",
        "col-date col-flag col-from col-mailbox col-priority col-size col-status col-tags col-to",
        "compose copy default-body-view delete doctor edit-copy edit-cut edit-new edit-paste",
        "edit-redo edit-select-all edit-undo empty-junk empty-trash export-pdf find find-message",
        "find-next find-prev flag-color folder-delete folder-new folder-next folder-pane folder-prev",
        "folder-read folder-rename forward forward-attached from-template go-back go-folder",
        "go-forward go-next go-next-thread go-next-unread go-prev go-prev-thread go-prev-unread",
        "headers junk keys links mark-selection-read mark-selection-unread move move-again mute",
        "new-event new-task open-conversation open-data open-file open-log open-window print redirect",
        "reindex-folder reply reply-all reply-list rescan-account rescan-folder rescan-message",
        "rule-from-message rules run-rules-folder save-attachments save-messages saved-search-new",
        "scan-account scan-cancel scan-folder scan-message select-thread send-again set-priority",
        "settings shortcuts sort source subscriptions sync sync-account sync-folder tag-0 tag-1 tag-2",
        "tag-3 tag-4 tag-5 tasks threads threads-collapse threads-expand today toggle-flag",
        "toggle-read undo zoom-in zoom-out zoom-reset",
    ].join(" "));
    app.activate_action("main-window", None);
    live::tests::wait(|| g.window.is_visible());
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn context_menus_enable_expected_actions() -> anyhow::Result<()> {
    use live::tests::wait;
    let (_app, g, ..) = live::tests::test_mailboxes()?;
    g.window.present();
    wait(|| g.row_load.borrow().is_none() && g.list.total() > 0);
    for (view, commands) in [
        (g.list.view.upcast_ref::<gtk::Widget>(), &["reply", "forward", "archive", "move", "copy", "delete"][..]),
        (g.folders.view.upcast_ref::<gtk::Widget>(), &["folder-new", "folder-rename", "folder-delete", "folder-read", "subscriptions"][..]),
    ] {
        let gesture = |w: &gtk::Widget| {
            w.observe_controllers().iter::<glib::Object>().flatten()
                .filter_map(|c| c.downcast::<gtk::GestureClick>().ok()).find(|g| g.button() == 3)
        };
        let find = || local_pim_test::find(view, &|w: &gtk::Widget| w.is_mapped() && gesture(w).is_some())
            .and_then(|w| gesture(&w));
        wait(|| find().is_some());
        find().unwrap().emit_by_name::<()>("pressed", &[&1i32, &2f64, &2f64]);
        let popup = || local_pim_test::find(view, &|p: &gtk::PopoverMenu| p.is_mapped());
        wait(|| popup().is_some());
        for name in commands {
            assert!(g.window.is_action_enabled(name), "disabled {name}");
        }
        popup().unwrap().popdown();
        wait(|| popup().is_none());
    }
    Ok(())
}

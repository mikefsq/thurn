//! GTK4 desktop mail window with folder navigation, search, message list, and preview.
//! Uses thurn-core for mail operations and thurn-render for message display.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod state;
use state::*;
mod rows;
use rows::*;
mod folders_view;
mod unified;
mod vip;
mod flagged;
mod brand;
use unified::{Unified, INBOX};
mod display;
pub(crate) use display::*;
mod attachments;
mod sharing;
mod sending;
mod actions;
pub(crate) use actions::*;
mod searches;
mod edit;
use edit::*;

mod startup;
mod ui;
mod adaptive;
use ui::*;
#[cfg(feature = "dev-shots")]
mod devshots;
#[cfg(feature = "dev-shots")]
use devshots::DemoStep;

mod addressbook;
mod background;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tray;
#[cfg(target_os = "linux")]
mod calendar_bus;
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
mod tasks;
mod vcalendar;
mod vault;
mod complete;
mod connectivity;
mod dispatch;
mod contactform;
mod compose;
mod invitebar;
mod dialogs;
mod folder_ops;
mod message_ops;
mod templates;
mod subscriptions;
mod folders;
mod folder_cache;
use folder_cache::{Key as FolderKey, Stamp};
use theme::application_style;
#[cfg(feature = "blitz")]
mod blitz;
#[cfg(feature = "blitz")]
mod html_api;
mod layout;
mod sidebar;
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

const CSS: &str = r#"
/* Breeze uses padding to offset negative margins on the title-bar buttons. */
:not(windowcontrols) > button, entry, togglebutton { border-radius: 2px; min-height: 24px; padding: 1px 8px; }
text > placeholder { font-style: italic; opacity: 0.8; }
.toolbar { padding: 3px 6px; border-bottom: 1px solid alpha(currentColor, 0.15); }
.toolbar button { padding: 2px 6px; }
.toolbar button.suggested-action { font-weight: bold; padding: 2px 10px; }
button:focus-visible, checkbutton:focus-visible { outline: 2px solid currentColor; outline-offset: -3px; }
button:disabled, checkbutton:disabled { color: mix(@theme_bg_color, @theme_fg_color, 0.55); }
.searchbar { padding: 4px 6px; border-bottom: 1px solid alpha(currentColor, 0.12); }
.folders { padding-top: 5px; }
.folders row { min-height: 0; padding: 4px 6px; }
.folders row.insert-before { box-shadow: inset 0 2px #0a84ff; }
.folders row.insert-after { box-shadow: inset 0 -2px #0a84ff; }
.folders row.search-target { box-shadow: inset 0 0 0 2px #0a84ff; }
.folders .count { font-size: smaller; opacity: 0.85; }
.folders .account { font-weight: bold; }
columnview.messages, columnview.messages > listview { background-color: transparent; }
columnview.messages row { min-height: 0; }
.folders row:hover:not(:selected), columnview.messages row:hover:not(:selected) { background-color: alpha(#808080, 0.18); }
columnview.messages row cell { padding: 2px 6px; }
columnview.messages.multiline row { border-bottom: 1px solid alpha(currentColor, 0.12); }
columnview.messages.multiline row cell { padding: 5px 4px; }
/* Extend only the account stripe through the cell padding to the row separator. */
columnview.messages .account-stripe { margin: -2px 0; min-height: 4px; }
columnview.messages.multiline .account-stripe { margin: -5px 0; min-height: 10px; }
columnview.messages button.message-glyph {
    min-height: 0; min-width: 0; padding: 0; margin: 0; border: none; box-shadow: none;
    background: transparent;
}
columnview.messages .flag-title > box > label { font-size: 19px; font-weight: normal; }
columnview.messages button.message-flag:not(.marked) { opacity: 0; }
columnview.messages button.message-flag:not(.marked):hover,
columnview.messages button.message-flag:not(.marked):focus-visible { opacity: 0.65; }
columnview.messages .priority-high { color: #ef5350; font-weight: bold; }
columnview.messages row:selected .priority-high { color: inherit; }
.unread { font-weight: bold; }
.dim, .dim-label { opacity: 0.8; }
row:selected .dim, row:selected .dim-label, .folders row:selected .count { opacity: 1; color: inherit; }
.thread-arrow { -gtk-icon-size: 1.15em; min-width: 1.4em; }
.monospace { font-family: monospace; }
.warn { color: mix(@warning_color, @theme_fg_color, 0.55); }
.bad, columnview.flags-hidden .flagged { color: mix(@error_color, @theme_fg_color, 0.4); }
.newsender { color: mix(@theme_selected_bg_color, @theme_fg_color, 0.4); }
row:selected .newsender, row:selected .warn, row:selected .bad, columnview.flags-hidden row:selected .flagged { color: inherit; }
.msg-header { padding: 8px 12px 6px 12px; }
.msg-header .sender, .links .link-host { font-weight: bold; }
.msg-header .brand-logo { border-radius: 50%; }
.msg-header .subject { font-size: 1.3em; font-weight: bold; margin-top: 4px; }
.verified { color: mix(@success_color, @theme_fg_color, 0.4); }
.banner { padding: 3px 12px; }
.banner.notice { background: alpha(currentColor, 0.06); }
.banner.good { background: alpha(@success_color, 0.18); }
.banner.warn { background: alpha(@warning_color, 0.25); color: inherit; }
.banner.bad { background: alpha(@error_color, 0.30); color: inherit; }
.invite-bar { padding: 6px 12px; background: alpha(#3b82f6, 0.14); border-top: 1px solid alpha(#3b82f6, 0.35); }
.msg-tools { padding: 3px 12px; border-top: 1px solid alpha(currentColor, 0.12); border-bottom: 1px solid alpha(currentColor, 0.12); }
menubutton.warn > button { color: mix(@warning_color, @theme_fg_color, 0.55); }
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
.statusbar.error { color: mix(@error_color, @theme_fg_color, 0.4); }
.links { padding: 8px; }
.conversation { padding: 6px 12px 12px 12px; border-top: 1px solid alpha(currentColor, 0.15); }
.conv-title { font-weight: bold; opacity: 0.8; margin: 4px 0; }
.conv-item { padding: 1px 0; }
.section-title { font-weight: bold; margin-top: 10px; border-bottom: 1px solid alpha(currentColor, 0.15); padding-bottom: 2px; }
"#;

#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    Unified(Unified),
    Vip(i64),
    Flagged(Option<store::FlagColor>),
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

// GTK wraps each menu (including submenus) in an automatic scroller. Ask
// for the whole menu after rebuilding its model, before GTK places it.
fn size_context_menu(widget: &gtk::Widget) {
    if let Some(menu) = widget.downcast_ref::<gtk::PopoverMenu>()
        && let Some(scroll) = menu.child().and_downcast::<gtk::ScrolledWindow>()
    {
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::External);
        scroll.set_propagate_natural_height(true);
    }
    let mut child = widget.first_child();
    while let Some(w) = child {
        size_context_menu(&w);
        child = w.next_sibling();
    }
}

fn popup_at(pop: &impl IsA<gtk::Popover>, from: &gtk::Widget, to: &impl IsA<gtk::Widget>, x: f64, y: f64) {
    let pop = pop.as_ref();
    let at = from.compute_point(to, &gtk::graphene::Point::new(x as f32, y as f32)).unwrap_or(gtk::graphene::Point::new(0.0, 0.0));
    // Side placement lets the compositor slide the menu vertically at either edge.
    pop.set_position(gtk::PositionType::Right);
    pop.set_valign(gtk::Align::Start);
    pop.set_pointing_to(Some(&gdk::Rectangle::new(at.x() as i32, at.y() as i32, 1, 1)));
    if pop.is::<gtk::PopoverMenu>() {
        size_context_menu(pop.upcast_ref());
        // GTK inserts section separators at idle. Opening sooner can leave the
        // Wayland surface smaller than the menu and GTK dismisses it on layout.
        let pop = pop.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(pop) = pop.upgrade() && pop.parent().is_some_and(|p| p.is_mapped()) {
                pop.popup();
            }
        });
    } else {
        pop.popup();
    }
}

pub(crate) type GuiAction = Box<dyn Fn(&Rc<Gui>)>;
#[derive(Default)]
struct Windows {
    tasks: RefCell<Option<Rc<tasks::TaskWindow>>>,
    settings: RefCell<Option<Rc<settings::Settings>>>,
    calendar: RefCell<Option<Rc<calendar::CalendarWin>>>,
    address_book: RefCell<Option<Rc<addressbook::AddressBook>>>,
    cal_activity: RefCell<Option<Rc<calact::CalActivity>>>,
    activity: RefCell<Option<tools::ActivityWindow>>,
    messages: RefCell<Vec<std::rc::Weak<msgwin::MessageWindow>>>,
}

struct Gui {
    application: glib::WeakRef<gtk::Application>,
    windows: Windows,
    send_queue: sending::SendQueue,
    folder_state: folders_view::FolderState,
    rows: rows::RowState,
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
    scope: gtk::Button,
    count: gtk::Label,
    list_spinner: gtk::Spinner,
    feedback: ListFeedback,
    workspace: gtk::Stack,
    folders_paned: gtk::Paned,
    preview_paned: gtk::Paned,
    layout: Cell<layout::Layout>,
    sidebar: sidebar::Sidebar,
    view: Cell<View>,
    threaded: Cell<bool>,
    compose_headers: RefCell<Vec<String>>,
    /// The message shown, its Text/HTML choice, and when it was shown.
    shown: Cell<Option<(i64, thurn_render::Choice)>>,
    shown_at: Cell<Option<Instant>>,
    render_check: Cell<startup::RenderCheck>,
    /// Per-message preference for the sender's Original layout.
    original: Cell<bool>,
    /// Retain the original folder for each moved message until the undo action expires.
    last_act: RefCell<Option<(Vec<UndoMove>, Instant)>>,
    undo_act: gtk::Button,
    saved_btn: gtk::MenuButton,
    /// Notify only for messages above this inbox ID watermark.
    notified_upto: Cell<i64>,
    notification_pending: Cell<bool>,
    #[cfg(unix)]
    badge: Rc<badge::Badge>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
    pub(crate) menu_state: menus::State,
    /// Time the status display independently of the activity history.
    status_at: Cell<Instant>,
    foreground_status: Cell<bool>,
    /// the message pane's measured background color (Clean is drawn on it)
    #[cfg(feature = "blitz")]
    pane_bg: Cell<Option<gdk::RGBA>>,
    #[cfg(feature = "blitz")]
    theme_timer: Cell<Option<glib::SourceId>>,
    /// Zero delegates message-list wheel scrolling to GTK.
    pub(crate) scroll_lines: Cell<f64>,
    /// Zero uses the default scrolling step.
    pub(crate) message_lines: Cell<f64>,
    /// How HTML mail opens (Settings → General; [view] default)
    default_view_action: gio::SimpleAction,
    /// message text size (View → Zoom), and the style that applies it
    zoom: Cell<f64>,
    zoom_css: gtk::CssProvider,
    contacts: thurn_core::contacts::Book,
    contacts_generation: Cell<u64>,
    checks: thurn_core::checks::Background,
    checks_dirty: std::sync::Arc<std::sync::atomic::AtomicBool>,
    weak: std::rc::Weak<Gui>,
    spam_pending: RefCell<HashSet<i64>>,
    state_path: std::path::PathBuf,
    undo: gtk::Box,
    restart_requested: Cell<bool>,
    archive_request: RefCell<Option<thurn_core::store::verify::Request>>,
    /// The message's own HTML, rendered (cleaned, nothing can load).
    #[cfg(feature = "blitz")]
    html: html_api::Reader,
}

impl Gui {
    fn cfg(&self) -> Arc<Config> { self.cfg.borrow().clone() }

    fn rc(&self) -> Rc<Self> {
        self.weak.upgrade().expect("live GUI")
    }

    fn set_status(&self, text: &str, error: bool) {
        self.foreground_status.set(true);
        self.display_status(text, error);
    }

    fn background_status(&self, text: &str, error: bool) {
        if !self.status.text().is_empty() && (self.foreground_status.get() || self.status.has_css_class("error")) { return; }
        self.foreground_status.set(false);
        self.display_status(text, error);
    }

    fn display_status(&self, text: &str, error: bool) {
        dialogs::show_status(&self.status, text, error);
        self.status_at.set(Instant::now());
        self.wake_at(self.status_at.get() + Duration::from_secs(if error { 15 } else { 5 }));
    }

}

thread_local! {
    static GUI: RefCell<Option<Rc<Gui>>> = const { RefCell::new(None) };
}

/// Freedesktop notification servers (KDE, XFCE, dunst, mako) read the body as markup, so a
/// subject such as `<a href=…>` would become a clickable link. Other backends show plain text,
/// where escaping would show `&lt;`. Replace the markup characters with look-alikes everywhere,
/// and drop control, bidi and zero-width characters that reorder or hide text.
fn notification_text(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '<' => Some('\u{2039}'),
            '>' => Some('\u{203a}'),
            '&' => Some('\u{ff06}'),
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' => None,
            c if c.is_control() => Some(' '),
            c => Some(c),
        })
        .collect()
}

fn notify(app: &gtk::Application, key: &str, title: &str, body: &str, message: Option<i64>) {
    let (title, body) = (notification_text(title), notification_text(body));
    #[cfg(target_os = "macos")]
    macos::notify(app, key, &title, &body, message);
    #[cfg(not(target_os = "macos"))]
    send_notification(app, key, &title, &body, message);
}

#[cfg(not(target_os = "macos"))]
fn send_notification(app: &gtk::Application, key: &str, title: &str, body: &str, message: Option<i64>) {
    let n = gio::Notification::new(title);
    n.set_body(Some(body));
    if let Some(id) = message {
        if id < 0 { n.set_priority(gio::NotificationPriority::High); }
        n.set_default_action_and_target_value("app.show-message", Some(&id.to_variant()));
    } else {
        n.set_priority(gio::NotificationPriority::High);
    }
    app.send_notification(Some(key), &n);
}

#[cfg(test)]
mod notification_tests {
    #[test]
    fn notification_text_cannot_form_markup() {
        let s = super::notification_text("<a href=\"https://x\">Q&A</a>\u{202e}fdp.exe\r\nnext\u{200b}");
        assert_eq!(s, "\u{2039}a href=\"https://x\"\u{203a}Q\u{ff06}A\u{2039}/a\u{203a}fdp.exe  next");
        assert!(!s.contains(['<', '>', '&', '\u{202e}', '\r', '\n', '\u{200b}']));
    }
}

fn menus(app: &gtk::Application) {
    #[cfg(target_os = "macos")]
    {
        macos::install_frame_workarounds();
        macos::follow_appearance();
    }
    gtk::Window::set_default_icon_name("dev.thurn.Mail");
    menus::build(app);
}

#[cfg(test)]
fn build(app: &gtk::Application, screenshot: Option<std::path::PathBuf>, demo: Option<std::path::PathBuf>,
         demo_settings: Option<std::path::PathBuf>, archive: Option<anyhow::Result<String>>) -> anyhow::Result<()> {
    build_ui(app, screenshot, demo, demo_settings, archive, true)
}

fn main() -> glib::ExitCode {
    #[cfg(feature = "blitz")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--blitz-worker")) {
        return blitz::worker();
    }
    startup::run()
}

fn demo_plain() -> bool {
    #[cfg(feature = "dev-shots")]
    { std::env::var_os("THURN_SHOT_PLAIN").is_some() }
    #[cfg(not(feature = "dev-shots"))]
    { false }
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
        "block browser cal-export cal-import calendar calendar-activity col-account col-account-color col-attach",
        "col-date col-flag col-from col-mailbox col-priority col-size col-status col-tags col-to",
        "compose copy copy-diagnostics default-body-view delete doctor edit-copy edit-cut edit-new edit-paste",
        "edit-redo edit-select-all edit-undo empty-junk empty-trash export-pdf find find-message",
        "find-next find-prev flag-color folder-delete folder-new folder-next folder-pane folder-prev",
        "folder-read folder-rename folders-collapse folders-expand forward forward-attached from-template go-back go-folder",
        "go-forward go-next go-next-thread go-next-unread go-prev go-prev-thread go-prev-unread",
        "headers junk keys links mark-selection-read mark-selection-unread message-list move move-again mute",
        "new-event new-task open-conversation open-data open-file open-log open-window preview-lines print reading-pane redirect",
        "reindex-folder reply reply-all reply-list rescan-account rescan-folder rescan-message reset-columns",
        "rule-from-message rules run-rules-folder save-attachments save-messages saved-search-new",
        "scan-account scan-cancel scan-folder scan-message scheduled select-thread send-again set-priority",
        "settings shortcuts sort source stored-files subscriptions sync sync-account sync-folder tag-0 tag-1 tag-2",
        "tag-3 tag-4 tag-5 task-from-message tasks threads threads-collapse threads-expand today toggle-flag",
        "toggle-read undo zoom-in zoom-out zoom-reset",
    ].join(" "));
    app.activate_action("main-window", None);
    live::tests::wait(|| g.window.is_visible());
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn context_menus_enable_expected_actions() -> anyhow::Result<()> {
    fn menu_items(menu: &gio::MenuModel, indent: &str, items: &mut Vec<String>) {
        for i in 0..menu.n_items() {
            let attr = |key| menu.item_attribute_value(i, key, None);
            let label = attr("label").map(|s| s.str().unwrap().to_owned()).unwrap_or_default();
            let link = |key| menu.item_link(i, key);
            if let Some(child) = link("section") {
                items.push(format!("{indent}[{label}]"));
                menu_items(&child, &format!("{indent}  "), items);
            } else if let Some(child) = link("submenu") {
                items.push(format!("{indent}{label} >"));
                menu_items(&child, &format!("{indent}  "), items);
            } else {
                let action = attr("action").unwrap();
                let name = gio::Action::print_detailed_name(action.str().unwrap(), attr("target").as_ref());
                items.push(format!("{indent}{label} | {name}"));
            }
        }
    }
    const MESSAGE_MENU: &str = r#"[]
  Reply | win.reply
  Reply All | win.reply-all
  Forward | win.forward
[]
  Move To… | win.move
  Copy To… | win.copy
  Archive | win.archive
  Move to Spam | win.junk
  Delete | win.delete
[]
  Mark Unread | win.mark-selection-unread
Organize >
  Tag >
    []
      Important   (1) | win.tag-1
      Work   (2) | win.tag-2
      Personal   (3) | win.tag-3
      To Do   (4) | win.tag-4
      Later   (5) | win.tag-5
    []
      Remove All Tags   (0) | win.tag-0
  []
    Flag >
      ⚑   Orange | win.flag-color::Orange
      ⚑   Red | win.flag-color::Red
      ⚑   Purple | win.flag-color::Purple
      ⚑   Blue | win.flag-color::Blue
      ⚑   Yellow | win.flag-color::Yellow
      ⚑   Green | win.flag-color::Green
      ⚑   Gray | win.flag-color::Gray
      []
        Clear Flag | win.flag-color::clear
        Toggle Flag | win.toggle-flag
    Set Priority >
      ↓   Low | win.set-priority::low
      !    Normal | win.set-priority::normal
      !!   High | win.set-priority::high
      []
        Use Original Priority | win.set-priority::original
  []
    Create Task from Message… | clicked.task-from-message
    Create Rule from Message… | clicked.rule-from-message
    Mute Thread | win.mute
    Block Sender… | win.block
[]
More >
  []
    Reply to List | win.reply-list
    Forward as Attachment | win.forward-attached
    Redirect… | win.redirect
    Edit as New / Edit Draft | win.edit-new
  []
    Open in Browser | win.browser
    Message Source | win.source
  []
    Save As… | win.save-messages
    Print… | win.print"#;
    const FOLDER_MENU: &str = r#"[]
  New Folder… | folder.new
[]
  Mark Folder Read | folder.read
  Subscriptions… | folder.subscriptions
  Account Settings… | folder.settings
[]
[]
  Expand All Folders | win.folders-expand
  Collapse All Folders | win.folders-collapse"#;
    use live::tests::wait;
    let (_app, g, ..) = live::tests::test_mailboxes()?;
    g.window.present();
    wait(|| g.rows.load.borrow().is_none() && g.list.total() > 0);
    for (view, commands) in [
        (g.list.view.upcast_ref::<gtk::Widget>(), &["reply", "forward", "archive", "move", "copy", "delete"][..]),
        (g.folders.view.upcast_ref::<gtk::Widget>(), &["folders-expand", "folders-collapse"][..]),
    ] {
        let gesture = |w: &gtk::Widget| {
            w.observe_controllers().iter::<glib::Object>().flatten()
                .filter_map(|c| c.downcast::<gtk::GestureClick>().ok()).find(|g| g.button() == 3)
        };
        // Only real mailbox rows have the folder commands. Both pinned
        // groups have their own popovers and no folder ID.
        let find = || local_pim_test::find(view, &|w: &gtk::Widget| {
            w.is_mapped() && (!commands.contains(&"folders-expand") || w.widget_name().parse::<i64>().is_ok())
                && gesture(w).is_some()
        }).and_then(|w| gesture(&w));
        wait(|| find().is_some());
        let click = find().unwrap();
        // The message list shares one gesture. Point it at a row, below the column headers.
        let (x, y) = if commands.contains(&"reply") {
            let cell = || local_pim_test::find(view, &|w: &gtk::Inscription| {
                w.is_mapped() && w.width() > 0 && w.text().is_some_and(|t| t == "Test")
            });
            wait(|| cell().is_some());
            let at = cell().unwrap().compute_point(&click.widget().unwrap(), &gtk::graphene::Point::new(2., 2.)).unwrap();
            (f64::from(at.x()), f64::from(at.y()))
        } else {
            (2., 2.)
        };
        click.emit_by_name::<()>("pressed", &[&1i32, &x, &y]);
        let popup = || local_pim_test::find(view, &|p: &gtk::PopoverMenu| p.is_mapped());
        wait(|| popup().is_some());
        let menu = popup().unwrap();
        let height = || menu.measure(gtk::Orientation::Vertical, -1).1;
        let opening = height();
        let settled = Rc::new(std::cell::Cell::new(false));
        let ready = settled.clone();
        glib::idle_add_local_once(move || ready.set(true));
        wait(|| settled.get());
        assert!(menu.is_mapped() && opening > 0 && height() == opening, "menu changed size or closed after opening");
        assert!(local_pim_test::find(menu.upcast_ref(), &|s: &gtk::ScrolledWindow| {
            s.policy() != (gtk::PolicyType::Never, gtk::PolicyType::External) || !s.propagates_natural_height()
        }).is_none(), "context menu can display scrollbars or clip items");
        let expected = if commands.contains(&"reply") {
            MESSAGE_MENU
        } else {
            FOLDER_MENU
        };
        let mut items = Vec::new();
        menu_items(&menu.menu_model().unwrap(), "", &mut items);
        assert_eq!(items.join("\n"), expected.trim_end());
        for name in commands {
            assert!(g.window.is_action_enabled(name), "disabled {name}");
        }
        menu.popdown();
        wait(|| popup().is_none());
    }
    // The menu's account can differ from the current mailbox.
    let selected = g.folders.selected();
    let pos = (0..g.folders.selection.n_items()).find(|&pos|
        g.folders.node_at(pos).is_some_and(|n| n.key == ["second"])).unwrap();
    let view = g.folders.view.upcast_ref::<gtk::Widget>();
    g.folders.context.borrow().as_ref().unwrap()(pos, view, 5., f64::from(view.height() - 1));
    let menu = local_pim_test::wait_for_popup(view);
    gtk::prelude::WidgetExt::activate_action(&menu, "folder.settings", None)?;
    menu.popdown();
    wait(|| gtk::Window::list_toplevels().iter().any(|window|
        local_pim_test::find(window, &|r: &gtk::ListBoxRow| r.is_mapped() && r.has_css_class("mail-group")
            && r.is_selected() && r.widget_name() == "second").is_some()));
    assert_eq!(g.folders.selected(), selected);
    Ok(())
}

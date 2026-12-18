//! GTK4 desktop mail window with folder navigation, search, message list, and preview.
//! Uses thurn-core for mail operations and thurn-render for message display.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod state;
use state::*;
mod rows;
use rows::*;
mod folders_view;
mod display;
pub(crate) use display::*;
mod attachments;
mod sending;
mod actions;
pub(crate) use actions::*;
mod searches;
mod edit;
use edit::*;

mod startup;
mod ui;
use ui::*;
#[cfg(feature = "dev-shots")]
mod devshots;
#[cfg(feature = "dev-shots")]
use devshots::DemoStep;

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
mod dialogs;
mod folder_ops;
mod message_ops;
mod templates;
mod subscriptions;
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
#[derive(Default)]
struct Windows {
    settings: RefCell<Option<Rc<settings::Settings>>>,
    calendar: RefCell<Option<Rc<calendar::CalendarWin>>>,
    address_book: RefCell<Option<Rc<addressbook::AddressBook>>>,
    cal_activity: RefCell<Option<Rc<calact::CalActivity>>>,
    activity: RefCell<Option<tools::ActivityWindow>>,
    messages: RefCell<Vec<std::rc::Weak<msgwin::MessageWindow>>>,
}

struct Gui {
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
    count: gtk::Label,
    list_spinner: gtk::Spinner,
    folders_paned: gtk::Paned,
    preview_paned: gtk::Paned,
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
    pub(crate) menu_state: menus::State,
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
    undo: gtk::Button,
    restart_requested: Cell<bool>,
    archive_request: RefCell<Option<thurn_core::store::verify::Request>>,
    /// The message's own HTML, rendered (cleaned, nothing can load).
    #[cfg(has_html_view)]
    html: htmlview::HtmlView,
}

impl Gui {
    fn cfg(&self) -> Arc<Config> { self.cfg.borrow().clone() }

    fn rc(&self) -> Rc<Self> {
        self.weak.upgrade().expect("live GUI")
    }

    fn set_status(&self, text: &str, error: bool) {
        dialogs::show_status(&self.status, text, error);
        self.status_at.set(Instant::now());
        self.wake_at(self.status_at.get() + Duration::from_secs(if error { 15 } else { 5 }));
    }

}

thread_local! {
    static GUI: RefCell<Option<Rc<Gui>>> = const { RefCell::new(None) };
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

fn main() -> glib::ExitCode { startup::run() }

fn demo_plain() -> bool {
    cfg!(feature = "dev-shots") && std::env::var_os("THURN_SHOT_PLAIN").is_some()
}

fn html_enabled() -> bool {
    #[cfg(has_webkit)]
    if std::env::var_os("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS").is_some() { return false; }
    cfg!(has_html_view)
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
    wait(|| g.rows.load.borrow().is_none() && g.list.total() > 0);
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
        let mut actions = menus::menu_actions(&popup().unwrap().menu_model().unwrap());
        let expected = if commands.contains(&"reply") {
            "reply reply-all reply-list forward forward-attached redirect edit-new tag-1 tag-2 tag-3 tag-4 tag-5 tag-0 mark-selection-unread flag-color toggle-flag set-priority archive move copy junk delete clicked.rule-from-message mute block browser source save-messages print"
        } else {
            "folder-new folder-rename folder-delete folder-read empty-trash empty-junk subscriptions"
        };
        actions.dedup();
        let names: Vec<_> = actions.iter().map(|a| a.strip_prefix("win.").unwrap_or(a)).collect();
        assert_eq!(names.join(" "), expected);
        for name in commands {
            assert!(g.window.is_action_enabled(name), "disabled {name}");
        }
        popup().unwrap().popdown();
        wait(|| popup().is_none());
    }
    Ok(())
}

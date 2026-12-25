//! Desktop services: one running copy, launches, alerts, dock and tray, network, settings, opening links and files.
use crate::Gui;
use slint::winit_030::WinitWindowAccessor;
use std::{cell::{Cell, RefCell}, io::Read, path::{Path, PathBuf}, rc::Rc, sync::{Arc, LazyLock}, time::{Duration, Instant}};
use thurn_app::{config::Config, engine::mailbox_styles, mailbox::folders::notification_text, runtime::{self, Timer}};
use thurn_base::platform::launch;

mod exit;
#[cfg(all(unix, not(target_os = "macos")))]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
mod tray;
#[cfg(windows)]
pub mod windows;
#[cfg(test)]
mod tests;

pub use exit::{Exit, begin_exit, cancel_exit, flags_saved, request_quit, resume_exit};

/// Must match name of packaged desktop file.
pub const APP_ID: &str = "dev.thurn.Mail";

// Keep desktop integration IDs stable while routing each standalone build
// to a process that actually contains the requested windows.
#[cfg(any(target_os = "linux", windows))]
fn instance_name() -> &'static str {
    if cfg!(feature = "mail") { APP_ID }
    else if cfg!(all(feature = "calendar", feature = "tasks")) { "dev.thurn.Planner" }
    else if cfg!(feature = "tasks") { "dev.thurn.Tasks" }
    else if cfg!(feature = "calendar") { "dev.thurn.Calendar" }
    else if cfg!(feature = "contacts") { "dev.thurn.Contacts" }
    else { APP_ID }
}

/// What the desktop reports. Any thread may `post` one, also before the first window.
pub enum Event {
    /// Arguments of another start, or files and links to open.
    Launch(Vec<String>),
    /// Clicked alert. See `Gui::show_notification`.
    Open(i64),
    Online(bool),
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Sleeping(bool),
    /// Interface text size in logical pixels.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    TextSize(f32),
    /// Permission to take the focus, for the next window.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Token(String),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Quit,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Menu(i32),
    /// Title of the menu strip under the pointer.
    #[cfg(target_os = "macos")]
    Title(i32),
}

static EVENTS: LazyLock<(async_channel::Sender<Event>, async_channel::Receiver<Event>)> = LazyLock::new(async_channel::unbounded);

pub fn post(event: Event) { let _ = EVENTS.0.try_send(event); }

/// Everything posted so far.
pub fn posted() -> Vec<Event> { std::iter::from_fn(|| EVENTS.1.try_recv().ok()).collect() }

/// Handle events until the program ends.
pub fn listen(gui: &Rc<Gui>) {
    let gui = gui.weak();
    runtime::spawn(async move {
        while let Ok(event) = EVENTS.1.recv().await {
            let Some(g) = gui.upgrade() else { return };
            handle(&g, event);
        }
    });
}

pub fn handle(gui: &Rc<Gui>, event: Event) {
    let s = &gui.system;
    match event {
        _ if gui.quitting.get() => {}
        Event::Launch(args) => launch(gui, &args, false),
        Event::Open(id) => gui.show_notification(id),
        Event::Online(on) => { s.unlinked.set(!on); network_changed(gui); }
        Event::Sleeping(on) => {
            s.sleeping.set(on);
            if !on { gui.refresh_reminders(); agenda_changed(gui); }
            network_changed(gui);
        }
        Event::TextSize(size) => if s.text_size.replace(size) != size { gui.frames.restyle(gui); },
        Event::Token(_token) => {
            #[cfg(all(unix, not(target_os = "macos")))]
            s.activation_token.replace(Some(_token.clone()));
            #[cfg(all(unix, not(target_os = "macos")))]
            slint::winit_030::winit::platform::startup_notify::set_activation_token_env(
                slint::winit_030::winit::window::ActivationToken::from_raw(_token));
        }
        Event::Quit => request_quit(gui),
        Event::Menu(id) => tray::select(gui, id),
        #[cfg(target_os = "macos")]
        Event::Title(_title) => {
            #[cfg(feature = "mail")]
            crate::mail::shell::open_title(gui, _title as usize);
        }
    }
}

#[derive(Default)]
pub struct State {
    /// This process owns the profile's desktop presence: dock, tray, alerts, startup at login.
    /// False for tests, screenshots and the render check.
    pub primary: Cell<bool>,
    #[cfg(all(unix, not(target_os = "macos")))]
    pub activation_token: RefCell<Option<String>>,
    #[cfg(all(unix, not(target_os = "macos")))]
    activation: RefCell<Option<linux::Activation>>,
    exit: exit::State,
    tray: tray::State,
    unlinked: Cell<bool>,
    sleeping: Cell<bool>,
    restoring: RefCell<Option<Timer>>,
    unread: Cell<i64>,
    badge: Cell<i64>,
    /// From the desktop. 0 means it did not say.
    pub text_size: Cell<f32>,
}

/// Runs after every area is installed.
pub fn install(gui: &Rc<Gui>) {
    let c = &gui.commands;
    c.add("quit", |g, _| request_quit(g));
    c.add("main-window", |g, _| g.show_main());
    c.add("front", |g, _| for frame in g.frames.visible() { frame.present(); });
    c.add("window", |g, index| {
        if let Some(frame) = index.parse::<usize>().ok().and_then(|i| g.frames.visible().into_iter().nth(i)) { frame.present(); }
    });
    c.add("close-window", |g, _| if let Some(frame) = g.frames.front() { frame.ask_close(); });
    c.add("minimize", |g, _| if let Some(frame) = g.frames.front() { frame.minimize(); });
    let Some(frame) = gui.main_frame() else { return };
    let g = gui.weak();
    frame.may_close.replace(Some(Rc::new(move || {
        if let Some(g) = g.upgrade() { close_main(&g); }
        false
    })));
}

fn close_main(gui: &Rc<Gui>) {
    let Some(frame) = gui.main_frame() else { return };
    let background = background_enabled(gui);
    if !gui.outbox.pending.borrow().is_empty() {
        if background { gui.status("Wait for pending sends or undo them before hiding Mail.", false); } else { request_quit(gui); }
    } else if background || gui.frames.visible().iter().any(|f| !Rc::ptr_eq(f, &frame)) {
        gui.save_state();
        frame.hide();
        #[cfg(feature = "mail")]
        crate::mail::reader::hidden(gui);
    } else {
        request_quit(gui);
    }
}

/// Mail keeps running without a window.
pub fn background_enabled(gui: &Gui) -> bool {
    cfg!(any(target_os = "linux", target_os = "macos")) && gui.cfg().view.background && gui.system.primary.get()
}

/// Services of the one running copy.
pub fn start_primary(gui: &Rc<Gui>) {
    gui.system.primary.set(true);
    #[cfg(all(unix, not(target_os = "macos")))]
    if gui.services.mail || gui.services.calendar { linux::serve_calendar(&gui.paths); }
    show_badge(gui);
    tray::configure(gui);
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action { Mail, Calendar, Tasks, NewTask, Contacts, Compose, Event, Contact, Settings, Sync, Quit, Login }

impl Action {
    pub fn parse(arg: &str) -> Option<Self> {
        Some(match arg {
            "--mail" => Self::Mail,
            "--new-task" => Self::NewTask,
            "--tasks" => Self::Tasks,
            "--calendar" => Self::Calendar,
            "--contacts" => Self::Contacts,
            "--compose" => Self::Compose,
            "--new-event" => Self::Event,
            "--new-contact" => Self::Contact,
            "--settings" => Self::Settings,
            "--autostart" => Self::Login,
            _ => return None,
        })
    }
}

/// `first` for the arguments of this process, not of a later start.
pub fn launch(gui: &Rc<Gui>, args: &[String], first: bool) {
    let actions: Vec<_> = args.iter().filter_map(|a| Action::parse(a)).collect();
    let items: Vec<_> = args.iter().filter(|a| !a.starts_with("--")).collect();
    if actions.is_empty() && (first || items.is_empty()) { gui.show_main(); }
    for action in actions {
        // A login start is no request for a window of the running copy.
        if first || action != Action::Login { act(gui, action); }
    }
    for item in items { open_item(gui, item); }
}

fn act(gui: &Rc<Gui>, action: Action) {
    match action {
        Action::Mail => gui.show_main(),
        Action::Calendar => gui.calendar_window(),
        Action::Tasks => gui.tasks_window(),
        Action::NewTask => gui.run("new-task", ""),
        Action::Contacts => gui.address_book(),
        Action::Compose => {
            let before = gui.frames.all().len();
            gui.run("compose", "");
            // Show the status message when no account can send.
            if gui.frames.all().len() == before { gui.show_main(); }
        }
        Action::Event => gui.run("new-event", ""),
        Action::Contact => gui.add_contact("", ""),
        Action::Settings => gui.open_settings(""),
        Action::Sync => {
            Gui::SERVICES.sync_now(gui);
            gui.tick();
        }
        Action::Quit => request_quit(gui),
        Action::Login => {
            let cfg = gui.cfg();
            if !background_enabled(gui) || !cfg.view.start_at_login || !cfg.view.start_hidden { gui.show_main(); }
        }
    }
}

#[derive(PartialEq, Debug)]
enum Kind { Calendar, Contacts, Message }

/// By name, else by the first bytes.
fn kind(path: &Path) -> Kind {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "ics" | "vcs" | "ical" | "icalendar" => Kind::Calendar,
        "vcf" | "vcard" | "icard" => Kind::Contacts,
        "eml" => Kind::Message,
        _ => {
            let mut start = Vec::new();
            let _ = std::fs::File::open(path).and_then(|f| f.take(64).read_to_end(&mut start));
            let start = String::from_utf8_lossy(&start).trim_start_matches('\u{feff}').trim_start().to_ascii_uppercase();
            if start.starts_with("BEGIN:VCALENDAR") { Kind::Calendar }
            else if start.starts_with("BEGIN:VCARD") { Kind::Contacts }
            else { Kind::Message }
        }
    }
}

/// Path of a `file:` address or a plain path.
fn local_path(item: &str) -> PathBuf {
    let Some(rest) = item.get(..5).filter(|s| s.eq_ignore_ascii_case("file:")).map(|_| &item[5..]) else { return item.into() };
    let rest = rest.strip_prefix("//").map_or(rest, |r| r.strip_prefix("localhost").unwrap_or(r));
    let bytes = thurn_render::links::percent_decode(rest);
    #[cfg(unix)]
    return <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(bytes).into();
    #[cfg(not(unix))]
    return String::from_utf8_lossy(&bytes).trim_start_matches('/').into();
}

/// Mail link, calendar file, contact file or message file.
fn open_item(gui: &Gui, item: &str) {
    if item.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("mailto:")) { return gui.open_mailto(item); }
    let path = local_path(item);
    match kind(&path) {
        Kind::Calendar => gui.open_calendar_file(&path),
        Kind::Contacts => gui.open_contact_file(&path),
        Kind::Message => gui.open_eml(&path),
    }
}

/// Offline counts at once. Online counts after 2 s, since the link can come up before it works.
fn network_changed(gui: &Rc<Gui>) {
    let s = &gui.system;
    if s.sleeping.get() || s.unlinked.get() {
        s.restoring.take();
        apply_network(gui, false);
    } else if !gui.network.online() && s.restoring.borrow().is_none() {
        let g = gui.weak();
        s.restoring.replace(Some(runtime::after(Duration::from_secs(2), move || if let Some(g) = g.upgrade() {
            g.system.restoring.take();
            apply_network(&g, true);
        })));
    }
}

fn apply_network(gui: &Rc<Gui>, online: bool) {
    if !gui.set_online(online) { return; }
    gui.network_changed();
    gui.wake_at(Instant::now());
}

/// Unread messages in all inboxes, for the dock or launcher.
pub fn set_unread(gui: &Gui, unread: i64) {
    if gui.system.unread.replace(unread.max(0)) != unread.max(0) { show_badge(gui); }
}

fn badge(gui: &Gui) -> i64 { if gui.cfg().view.unread_badge { gui.system.unread.get() } else { 0 } }

fn show_badge(gui: &Gui) {
    if !gui.system.primary.get() { return; }
    let count = badge(gui);
    if gui.system.badge.replace(count) != count {
        #[cfg(all(unix, not(target_os = "macos")))]
        linux::badge(count);
        #[cfg(target_os = "macos")]
        macos::badge(count);
    }
    tray::update(gui);
}

/// Events or reminders changed: refresh the tray, and tell desktop calendars.
pub fn agenda_changed(gui: &Gui) {
    tray::refresh_events(gui);
    #[cfg(all(unix, not(target_os = "macos")))]
    if gui.system.primary.get() { linux::calendar_changed(); }
}

pub fn windows_changed(gui: &Gui) { tray::update(gui); }

/// `key` replaces an older alert with the same key. A click opens `target`, see `Gui::show_notification`.
pub fn notify(gui: &Gui, key: &str, title: &str, body: &str, target: Option<i64>) {
    if !gui.system.primary.get() { return; }
    let (title, body) = (notification_text(title), notification_text(body));
    #[cfg(all(unix, not(target_os = "macos")))]
    linux::notify(key.into(), title, body, target);
    #[cfg(target_os = "macos")]
    macos::notify(key, &title, &body, target);
    #[cfg(windows)]
    { let _ = key; windows::notify(&title, &body, target); }
}

/// Logical width of the main screen.
pub fn screen_width() -> i32 {
    #[cfg(target_os = "macos")]
    return macos::screen_width();
    #[cfg(windows)]
    return windows::screen_width();
    // shortcut: Linux counts as wide, ask winit when small screens need the other first layout.
    #[cfg(all(unix, not(target_os = "macos")))]
    return 1280;
}

/// A redraw requested while a modal covers its parent can remain pending in
/// Slint on macOS. Also enqueue a native frame so later updates are presented
/// even when Slint coalesces them with that earlier request.
pub fn repaint(window: &slint::Window) {
    window.request_redraw();
    #[cfg(target_os = "macos")]
    window.with_winit_window(|native| native.request_redraw());
}

pub fn focus_window(window: &slint::Window) {
    window.set_minimized(false);
    window.with_winit_window(|w| {
        w.focus_window();
        // Wayland gives no focus to an open window. Ask for attention instead.
        #[cfg(all(unix, not(target_os = "macos")))]
        if !w.has_focus() { w.request_user_attention(Some(slint::winit_030::winit::window::UserAttentionType::Informational)); }
    });
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn activate_window(gui: &Gui, window: &slint::Window, token: String) {
    window.with_winit_window(|w| {
        if let Err(e) = linux::activate(&mut gui.system.activation.borrow_mut(), w, token) {
            log::warn!("Could not activate selected window: {e:#}");
        }
    });
}

/// A window of this app came to the front. Slint has set its menu bar by now.
pub fn window_focused(_main: bool) {
    #[cfg(target_os = "macos")]
    macos::keep_menu(_main);
}

/// Give a modal dialog native ownership so it stays above its parent. None ends that.
pub fn set_parent(window: &slint::Window, parent: Option<&slint::Window>) { set_owner(window, parent, true); }

pub fn set_owner(window: &slint::Window, parent: Option<&slint::Window>, _modal: bool) {
    #[cfg(any(windows, target_os = "macos"))]
    {
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let raw = |w: &slint::Window| w.with_winit_window(|w| w.window_handle().ok().map(|h| h.as_raw())).flatten();
        match (raw(window), parent.and_then(raw)) {
            #[cfg(target_os = "macos")]
            (Some(RawWindowHandle::AppKit(w)), p) =>
                macos::set_parent(w.ns_view, match p { Some(RawWindowHandle::AppKit(p)) => Some(p.ns_view), _ => None }),
            #[cfg(windows)]
            (Some(RawWindowHandle::Win32(w)), p) =>
                windows::set_parent(w.hwnd.get(), match p { Some(RawWindowHandle::Win32(p)) => p.hwnd.get(), _ => 0 }),
            _ => {}
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    window.with_winit_window(|w| {
        if let Some(parent) = parent { parent.with_winit_window(|p| linux::set_parent(w, Some(p), _modal)); }
        else { linux::set_parent(w, None, _modal); }
    });
}

/// Use new settings in every window. The caller restarts the mail worker.
pub fn refresh_settings(gui: &Gui, cfg: Config, reconnect: bool) {
    let cfg = Arc::new(cfg);
    let (old, changed) = gui.replace_settings(cfg.clone(), reconnect);
    let (was, now) = (&old.view, &cfg.view);
    show_badge(gui);
    if was.background != now.background {
        tray::configure(gui);
        if !now.background && gui.main_frame().is_some_and(|f| !f.visible()) { gui.show_main(); }
    }
    tray::update(gui);
    #[cfg(all(unix, not(target_os = "macos")))]
    if gui.system.primary.get() && (was.background, was.start_at_login) != (now.background, now.start_at_login)
        && let Err(e) = linux::autostart(background_enabled(gui) && now.start_at_login)
    {
        gui.status(&format!("Could not change startup at login: {e}"), true);
    }
    gui.apply_view();
    if old.searches != cfg.searches || old.search_folders != cfg.search_folders
        || changed.accounts && mailbox_styles(&old).ne(mailbox_styles(&cfg))
    {
        if gui.services.mail { gui.reload_folders(); }
        gui.refresh_compose_titles();
    }
    let collections = changed.calendars || old.subscriptions != cfg.subscriptions;
    if collections || old.calendar != cfg.calendar {
        gui.calendar_settings(&old.calendar, collections);
    }
    if collections || old.calendar != cfg.calendar || reconnect { gui.refresh_tasks(); }
    if changed.reminders { gui.refresh_reminders(); }
    if changed.reminders || was.tray_events != now.tray_events || old.calendar.private_reminders != cfg.calendar.private_reminders {
        agenda_changed(gui);
    }
    gui.settings_replaced(changed.verdicts, old.tags != cfg.tags, changed.calendars || changed.identities);
    gui.wake_at(Instant::now());
}

/// Web address with a lowercase scheme. None for a `file:` address or a plain path.
fn web_address(uri: &str) -> Option<String> {
    let (scheme, rest) = uri.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    matches!(scheme.as_str(), "http" | "https").then(|| format!("{scheme}://{rest}"))
}

/// Open a web address, a `file:` address, or the plain path of a file or folder in the default program.
pub fn open_uri(uri: &str) {
    let opened = match web_address(uri) {
        Some(url) => launch::open_browser(&url),
        None => launch::open_path(&local_path(uri)),
    };
    if let Err(e) = opened {
        log::warn!("cannot open in the default program: {e:#}");
        if let Some(g) = Gui::current() { g.status(&format!("{e:#}"), true); }
    }
}

/// Tests must not open a browser.
#[cfg(test)]
fn browse(_: &str) -> anyhow::Result<()> { anyhow::bail!("No program could open this address.") }
#[cfg(not(test))]
use launch::browse;

impl Gui {
    /// Open a web link. A failure shows on the window of the click.
    pub fn open_link_in(&self, parent: Option<&Rc<crate::windows::Frame>>, uri: &str) {
        let Some(url) = web_address(uri) else { return };
        let (g, parent) = (self.weak(), parent.map(Rc::downgrade));
        let (tx, rx) = async_channel::bounded(1);
        // Own thread: the opener can stay as long as the browser runs.
        std::thread::spawn(move || { let _ = tx.send_blocking(browse(&url)); });
        thurn_app::runtime::spawn(async move {
            let (Ok(Err(e)), Some(g)) = (rx.recv().await, g.upgrade()) else { return };
            log::warn!("cannot open link: {e:#}");
            g.alert_in(parent.and_then(|p| p.upgrade()).as_ref(), "Could not open link", &format!("{e:#}"));
        });
    }

    /// Runs after any window closed. The last one of a foreground session quits.
    pub fn window_closed(&self) {
        let g = self.weak();
        runtime::spawn(async move {
            if let Some(g) = g.upgrade() && !g.quitting.get() && !background_enabled(&g) && g.frames.visible().is_empty() { request_quit(&g); }
        });
    }
}

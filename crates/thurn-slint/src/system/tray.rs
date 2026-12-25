//! One list of entries for the Linux tray, the macOS Dock menu and the macOS menu bar.
use super::{Action, act, badge};
use crate::{Gui, windows::Frame};
use std::{cell::{Cell, RefCell}, mem::discriminant, rc::Weak, time::Duration};
use thurn_app::{events::upcoming::{EventLink, upcoming}, jobs, runtime::{self, Timer}};

#[derive(Clone)]
pub enum Target { Action(Action), Window(Weak<Frame>), Event(EventLink), Submenu, Separator, Empty }

impl PartialEq for Target {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Action(a), Self::Action(b)) => a == b,
            (Self::Window(a), Self::Window(b)) => a.ptr_eq(b),
            (Self::Event(a), Self::Event(b)) => a == b,
            (a, b) => discriminant(a) == discriminant(b),
        }
    }
}

#[derive(PartialEq)]
pub struct Entry {
    pub id: i32,
    /// 0 is the menu itself. A parent comes before its children.
    pub parent: i32,
    pub label: String,
    pub target: Target,
}

#[derive(Default)]
pub struct State {
    pub entries: RefCell<Vec<Entry>>,
    next_id: Cell<i32>,
    events: RefCell<Vec<EventLink>>,
    timer: RefCell<Option<Timer>>,
    /// Drops the answer of an older lookup.
    version: Cell<u64>,
    #[cfg(target_os = "macos")]
    menu_bar: Cell<bool>,
    #[cfg(all(unix, not(target_os = "macos")))]
    icon: RefCell<Option<crate::ui::dialogs::Tray>>,
}

/// The macOS Dock menu is always there. The Linux tray belongs to background mode.
fn enabled(gui: &Gui) -> bool {
    !gui.quitting.get() && if cfg!(target_os = "macos") { gui.system.primary.get() } else { super::background_enabled(gui) }
}

pub fn configure(gui: &Gui) {
    if enabled(gui) { refresh_events(gui); } else { remove(gui); }
}

pub fn remove(gui: &Gui) {
    let s = &gui.system.tray;
    stop(s);
    s.events.take();
    s.entries.take();
    #[cfg(target_os = "macos")]
    super::macos::remove_menus();
    #[cfg(all(unix, not(target_os = "macos")))]
    s.icon.take();
}

fn stop(s: &State) {
    s.version.set(s.version.get() + 1);
    s.timer.take();
}

pub fn select(gui: &std::rc::Rc<Gui>, id: i32) {
    let target = gui.system.tray.entries.borrow().iter().find(|e| e.id == id).map(|e| e.target.clone());
    match target {
        Some(Target::Action(action)) => act(gui, action),
        Some(Target::Window(frame)) => if let Some(frame) = frame.upgrade() { frame.present(); },
        Some(Target::Event(e)) => gui.calendar_occurrence(e.calendar, &e.uid, e.start),
        _ => {}
    }
}

pub fn update(gui: &Gui) {
    if !enabled(gui) { return; }
    let s = &gui.system.tray;
    let entries = entries(gui);
    #[cfg(target_os = "macos")]
    let same = s.menu_bar.replace(gui.cfg().view.macos_menu_bar) == gui.cfg().view.macos_menu_bar;
    #[cfg(not(target_os = "macos"))]
    let same = true;
    if same && *s.entries.borrow() == entries { return; }
    #[cfg(target_os = "macos")]
    super::macos::publish(&entries, s.menu_bar.get(), badge(gui));
    #[cfg(all(unix, not(target_os = "macos")))]
    publish(gui, &entries);
    s.entries.replace(entries);
}

fn entries(gui: &Gui) -> Vec<Entry> {
    let s = &gui.system.tray;
    let old = s.entries.borrow();
    let mut menu = Vec::new();
    // A menu can stay open while windows and events change, so never give an ID to a second target.
    let mut add = |id, parent, label: &str, target| {
        let id = if id != 0 { id } else {
            old.iter().find(|e| e.parent == parent && e.target == target).map(|e| e.id).unwrap_or_else(|| {
                s.next_id.set(s.next_id.get().max(100) + 1);
                s.next_id.get()
            })
        };
        menu.push(Entry { id, parent, label: label.chars().filter(|c| !c.is_control()).take(90).collect(), target });
    };
    #[cfg(feature = "mail")]
    let count = badge(gui);
    #[cfg(feature = "mail")]
    add(1, 0, &if count > 0 { format!("Mail ({count})") } else { "Mail".into() }, Target::Action(Action::Mail));
    #[cfg(feature = "calendar")]
    add(2, 0, "Calendar", Target::Action(Action::Calendar));
    #[cfg(feature = "tasks")]
    add(30, 0, "Tasks", Target::Action(Action::Tasks));
    #[cfg(feature = "contacts")]
    add(3, 0, "Contacts", Target::Action(Action::Contacts));
    add(4, 0, "", Target::Separator);
    #[cfg(feature = "compose")]
    add(5, 0, "New Message…", Target::Action(Action::Compose));
    #[cfg(feature = "calendar")]
    add(6, 0, "New Event…", Target::Action(Action::Event));
    #[cfg(feature = "tasks")]
    add(31, 0, "New Task…", Target::Action(Action::NewTask));
    #[cfg(feature = "contacts")]
    add(7, 0, "New Contact…", Target::Action(Action::Contact));
    let (windows, events) = (gui.frames.visible(), cfg!(feature = "calendar") && gui.cfg().view.tray_events);
    if !windows.is_empty() || events { add(8, 0, "", Target::Separator); }
    if !windows.is_empty() {
        add(9, 0, "Open Windows", Target::Submenu);
        for w in windows { add(0, 9, &w.title(), Target::Window(std::rc::Rc::downgrade(&w))); }
    }
    if events {
        add(10, 0, "Upcoming Events", Target::Submenu);
        if s.events.borrow().is_empty() { add(11, 10, "No events in the next 24 hours", Target::Empty); }
        for e in s.events.borrow().iter() { add(0, 10, &e.label, Target::Event(e.clone())); }
    }
    add(12, 0, "", Target::Separator);
    add(13, 0, "Sync Now", Target::Action(Action::Sync));
    #[cfg(feature = "settings")]
    add(14, 0, "Settings…", Target::Action(Action::Settings));
    // The Dock and the menu bar item bring their own Quit.
    if cfg!(not(target_os = "macos")) { add(15, 0, "Quit", Target::Action(Action::Quit)); }
    menu
}

#[cfg(all(unix, not(target_os = "macos")))]
fn publish(gui: &Gui, entries: &[Entry]) {
    use crate::ui::dialogs::{Tray, TrayEntry};
    use slint::{ModelRc, VecModel};
    let mut icon = gui.system.tray.icon.borrow_mut();
    if icon.is_none() {
        let new = match Tray::new() {
            Ok(new) => new,
            Err(e) => return log::warn!("Tray unavailable: {e}"),
        };
        new.on_picked(|id| super::post(super::Event::Menu(id)));
        if let Err(e) = new.show() { return log::warn!("Tray unavailable: {e}"); }
        icon.replace(new);
    }
    let Some(icon) = &*icon else { return };
    // Menu labels mark an access key with "_".
    let item = |e: &Entry| TrayEntry { id: e.id, label: e.label.replace('_', "__").into(), active: e.target != Target::Empty };
    let model = |list: Vec<TrayEntry>| ModelRc::new(VecModel::from(list));
    let children = |parent| model(entries.iter().filter(|e| e.parent == parent).map(item).collect());
    let top: Vec<_> = entries.iter().filter(|e| e.parent == 0).collect();
    let groups: Vec<_> = top.split(|e| e.target == Target::Separator).collect();
    let group = |g: Option<&&[&Entry]>| model(g.into_iter().flat_map(|g| g.iter()).map(|e| item(e)).collect());
    icon.set_apps(group(groups.first()));
    icon.set_create(group(groups.get(1)));
    icon.set_windows(children(9));
    icon.set_events(children(10));
    icon.set_program(group(groups.last()));
}

/// The list ages, so it is read again when the next event starts or comes into view.
pub fn refresh_events(gui: &Gui) {
    let s = &gui.system.tray;
    stop(s);
    if !enabled(gui) { return; }
    // Private titles go away before the new list is read.
    if !gui.cfg().view.tray_events || gui.cfg().calendar.private_reminders { s.events.take(); }
    update(gui);
    if cfg!(feature = "calendar") && gui.cfg().view.tray_events { schedule(gui, Duration::from_millis(300)); }
}

fn schedule(gui: &Gui, delay: Duration) {
    let (weak, version) = (gui.weak(), gui.system.tray.version.get());
    gui.system.tray.timer.replace(Some(runtime::after(delay, move || {
        let Some(g) = weak.upgrade() else { return };
        let (paths, cfg) = (g.paths.clone(), g.cfg());
        runtime::spawn(async move {
            let found = jobs::work("tray-events", move || upcoming(&paths, &cfg)).await;
            let Some(g) = weak.upgrade().filter(|g| g.system.tray.version.get() == version) else { return };
            let (events, delay) = match found {
                Ok(Ok(found)) => found,
                _ => (Vec::new(), Duration::from_secs(300)),
            };
            g.system.tray.events.replace(events);
            update(&g);
            schedule(&g, delay);
        });
    })));
}

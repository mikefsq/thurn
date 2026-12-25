//! Calendar window, event editor, sharing and reminders.
use crate::{Gui, ui::calendar as ui, windows::Frame};
use jiff::civil::Date;
use std::{cell::{Cell, RefCell}, collections::HashSet, path::Path, rc::Rc};
use thurn_app::{config::CalendarPrefs, events::layout::{Drag, Ghost}};
use thurn_pim::{calendar::{self as cal, Calendar, CalendarTime, Object, Occurrence, TaskListId, Tz}, invite::Elsewhere};

mod activity;
mod dialogs;
mod editor;
mod exchange;
mod feed;
mod files;
mod jobs;
mod management;
mod month;
mod popover;
mod reminders;
mod sharing;
mod sidebar;
mod tasks;
mod timeline;
mod views;
mod window;
mod work;
mod year;
#[cfg(test)]
mod events_tests;
#[cfg(test)]
mod window_tests;

pub use dialogs::new_collection;
pub use management::manage;
pub use window::{reload, show_invitation, show_occurrence, show_saved_event, status};

crate::screen!(crate::ui::calendar => CalendarWindow);

pub struct State {
    /// The calendar window while it is open.
    pub frame: RefCell<Option<Rc<Frame>>>,
    window: RefCell<Option<ui::CalendarWindow>>,
    pub view: Cell<ui::View>,
    pub anchor: Cell<Date>,
    pub tz: Cell<Tz>,
    pub cals: RefCell<Vec<Calendar>>,
    pub hidden: RefCell<HashSet<i64>>,
    /// Only what the shown range needs.
    pub objects: RefCell<Vec<Object>>,
    pub object_range: Cell<Option<(CalendarTime, CalendarTime)>>,
    pub events: editor::State,
    task_objects: RefCell<Vec<Object>>,
    work: work::State,
    /// Drawn events. Their place is the `id` in the screen.
    shown: RefCell<Vec<Occurrence>>,
    found: RefCell<Vec<Occurrence>>,
    days: RefCell<Vec<Date>>,
    /// First hour in the grid. None is just before working hours.
    scroll_to: Cell<Option<f32>>,
    mini: Cell<Date>,
    drag: RefCell<Option<Drag>>,
    ghost: Cell<Option<Ghost>>,
    copied: RefCell<Option<Occurrence>>,
    /// None is All Tasks. A missing list must never redirect a new task.
    task_scope: Cell<Option<TaskListId>>,
    task_lists: RefCell<Vec<TaskListId>>,
    /// Listed tasks, and whether each has subtasks.
    tasks: RefCell<Vec<(cal::Task, bool)>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            frame: Default::default(), window: Default::default(), view: Cell::new(ui::View::Week),
            anchor: Default::default(), tz: Cell::new(Tz::LOCAL), cals: Default::default(), hidden: Default::default(),
            objects: Default::default(), object_range: Default::default(), events: Default::default(),
            work: Default::default(), task_objects: Default::default(), shown: Default::default(), found: Default::default(), days: Default::default(),
            scroll_to: Default::default(), mini: Default::default(), drag: Default::default(), ghost: Default::default(),
            copied: Default::default(), task_scope: Default::default(), task_lists: Default::default(), tasks: Default::default(),
        }
    }
}

pub fn install(gui: &Rc<Gui>) {
    let c = &gui.commands;
    c.add("calendar", |g, _| show(g));
    c.add("today", |g, _| { show(g); window::go_today(g); });
    c.add("new-event", |g, _| { show(g); window::new_event_now(g); });
    c.add("cal-print", |g, _| { show(g); files::print(g); });
    editor::install(gui);
    reminders::start(gui);
}

pub fn show(gui: &Gui) { window::show(gui); }

pub fn open_file(gui: &Gui, path: &Path) {
    show(gui);
    files::open(gui, path);
}

pub use reminders::{expired_alert, open_event_alert};
#[cfg(test)]
fn open_notification(gui: &Gui, id: i64) { gui.show_notification(id); }

/// True while an edit is being saved. Sync waits.
pub fn busy(gui: &Gui) -> bool { jobs::busy(gui) }

/// `elsewhere` holds answers to invitations given on another device.
pub fn synced(gui: &Gui, text: &str, elsewhere: Vec<Elsewhere>) {
    reload(gui);
    status(gui, text);
    jobs::ask_elsewhere(gui, elsewhere);
}

/// Mail window side bar: go to `date`, with a new event form when `create`.
pub fn show_date(gui: &Gui, date: Date, create: bool) {
    show(gui);
    window::show_date(gui, date, create);
}

/// Show the day of this event and open the event.
pub fn show_event(gui: &Gui, event: &Occurrence) { show_saved_event(gui, event); }

/// Settings changed. `collections` is set when accounts or subscriptions differ.
pub fn settings_changed(gui: &Gui, old: &CalendarPrefs, collections: bool) { window::settings_changed(gui, old, collections); }

/// True when the user must first answer about an unsaved event. Quit asks this.
pub fn prevents_quit(gui: &Gui, again: impl FnOnce(&Rc<Gui>) + 'static) -> bool {
    let edits = editor::has_edits(gui);
    if edits { editor::leave(gui, again); }
    edits
}

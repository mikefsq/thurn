//! Tasks window. One per application, it also hosts task capture from mail.
use crate::{Gui, ui::tasks::*, windows::Frame};
use anyhow::{Context, Result, ensure};
use jiff::{Timestamp, ToSpan, civil::Date};
use slint::{ComponentHandle, LogicalPosition as Point, LogicalSize, ModelRc, SharedString, VecModel};
use std::{cell::{Cell, RefCell}, collections::HashSet, rc::{Rc, Weak}, time::Duration};
use thurn_app::tasks::{Model, PREFS, Prefs, VIEWS, dates};
use thurn_pim::calendar::{self as cal, Calendar, TaskAction, TaskChange, TaskDate, TaskEdit, TaskItem};
use thurn_store::store::Row;

mod capture;
mod changes;
mod controls;
mod deadline;
mod meetings;
mod dragging;
mod editor;
#[cfg(test)]
mod editor_tests;
mod entry;
mod navigation;
mod organize;
mod outline;
mod picker;
mod planner;
mod position;
mod review;
mod rows;
mod search;
#[cfg(test)]
mod tests;
mod views;
mod window;

crate::screen!(crate::ui::tasks => TasksWindow);

#[derive(Default)]
pub struct State {
    window: RefCell<Option<Rc<TaskWindow>>>,
    checking: Cell<bool>,
    check_again: Cell<bool>,
}

pub struct TaskWindow {
    gui: Weak<Gui>,
    window: TasksWindow,
    frame: RefCell<Option<Rc<Frame>>>,
    prefs: RefCell<Prefs>,
    model: RefCell<Rc<Model>>,
    busy: Cell<bool>,
    dirty: Cell<bool>,
    narrow: Cell<bool>,
    detail_page: Cell<bool>,
    inline_edit: Cell<bool>,
    picking: Cell<bool>,
    refresh_deferred: Cell<bool>,
    refresh_generation: Cell<u64>,
    saved_view: Cell<Option<usize>>,
    reviewing: RefCell<Option<String>>,
    review_order: RefCell<Vec<String>>,
    /// Closed sections, as "view:group".
    folded: RefCell<HashSet<String>>,
    month: Cell<Date>,
    deadline_drop: Cell<bool>,
    /// Tasks done in Today stay until cleanup.
    acknowledged: RefCell<HashSet<String>>,
    positions: position::Positions,
    /// Task of each outline row.
    visible: RefCell<Vec<Option<usize>>>,
    shown: RefCell<Vec<Option<planner::Row>>>,
    rows: Rc<VecModel<TaskRow>>,
    drag: dragging::State,
    nav: navigation::State,
    menu: RefCell<Vec<outline::Command>>,
    pick: RefCell<Option<controls::Pick>>,
    entry: RefCell<Option<entry::Draft>>,
    editing: RefCell<Option<editor::Form>>,
    quick: RefCell<Option<capture::Quick>>,
    mail_origin: RefCell<Option<Weak<Frame>>>,
    agenda: RefCell<planner::Agenda>,
    undo: RefCell<Vec<changes::Undo>>,
    picks: RefCell<Option<picker::Picks>>,
}

pub fn install(gui: &Rc<Gui>) {
    gui.commands.add("tasks", |g, _| show(g));
    gui.commands.add("new-task", |g, _| capture_inbox(g, None));
}

pub fn capture_inbox(gui: &Gui, list: Option<cal::TaskListId>) {
    if let Some(w) = host(gui, true) { w.capture(false, None, Some(capture::Origin::Inbox(list))); }
}

fn open_window(gui: &Gui) -> Option<Rc<TaskWindow>> { gui.tasks.window.borrow().clone() }

pub fn show(gui: &Gui) { host(gui, true); }

/// Window for tasks, open or behind. Mail capture needs only its form.
fn host(gui: &Gui, present: bool) -> Option<Rc<TaskWindow>> {
    let w = match open_window(gui) {
        Some(w) => w,
        None => TaskWindow::open(gui).inspect_err(|e| gui.status(&format!("Could not open Tasks · {e:#}"), true)).ok()?,
    };
    if present { w.present(); }
    Some(w)
}

pub use capture::from_message;

pub fn synced(gui: &Gui, status: &str) {
    #[cfg(not(feature = "calendar"))]
    meetings::check(gui);
    if let Some(w) = open_window(gui) {
        w.window.global::<TaskShell>().set_sync(status.into());
        // calendar_synced calls calendar::reload first, which refreshes tasks
        // even when the calendar window is closed.
        #[cfg(not(feature = "calendar"))]
        w.refresh();
    }
}

/// Rebind navigation images after the application icon set changes.
pub fn icons_changed(gui: &Gui) {
    if let Some(w) = open_window(gui) { w.navigation(); }
}

/// Lists, accounts or tasks changed outside this window.
pub fn refresh(gui: &Gui) {
    meetings::check(gui);
    #[cfg(feature = "mail")]
    crate::mail::reader::tasks_changed(gui);
    if let Some(w) = open_window(gui) { w.refresh(); }
}

pub fn reveal(gui: &Gui, id: &str) {
    if let Some(w) = host(gui, true) { w.reveal(id); }
}

/// Open tasks that match, from the side bar search.
pub fn search(gui: &Gui, query: &str) {
    let Some(w) = host(gui, true) else { return };
    let query = query.trim();
    if !query.is_empty() && w.ready() {
        w.jump("All Tasks".into(), "");
        w.set_search(&format!("is:open {query}"));
    }
}

/// True keeps the application running: an edit is unsaved.
pub fn prevents_quit(gui: &Gui) -> bool { open_window(gui).is_some_and(|w| w.prevent_quit()) }

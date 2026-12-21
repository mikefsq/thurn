//! One task window per application. Calendar owns the shared sync timer.
use crate::{Gui, dialogs};
use anyhow::{Context, Result, ensure};
use gtk::{gdk, glib, prelude::*};
use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::{Rc, Weak},
};
use thurn_core::{
    calendar::{self as cal, Calendar, MailSource, TaskAction, TaskChange, TaskContext, TaskDate, TaskEdit, TaskItem},
    store::Row,
};

mod capture;
mod changes;
mod controls;
mod dragging;
mod editor;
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
mod widgets;

const PREFS: &str = "tasks.window.v1";
const VIEWS: [&str; 12] = [
    "Inbox",
    "Today",
    "Upcoming",
    "Available",
    "All Tasks",
    "Projects",
    "Review",
    "Completed",
    "Changed",
    "Flagged",
    "Tags",
    "Untagged",
];
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Prefs {
    width: i32,
    height: i32,
    left: i32,
    right: i32,
    hide_nav: bool,
    hide_inspector: bool,
    view: String,
    collapsed: HashSet<String>,
    nav_closed: HashSet<String>,
    nav_open: HashSet<String>,
    exclude_all: HashSet<String>,
    exclude_today: HashSet<String>,
    mini_calendar: bool,
    compact: bool,
    hide_events: bool,
    organize: organize::Catalogue,
    saved: Vec<views::Saved>,
}
impl Prefs {
    fn includes(&self, view: &str, item: &TaskItem) -> bool {
        let hidden = match view {
            "All Tasks" => &self.exclude_all,
            "Today" => &self.exclude_today,
            _ => return true,
        };
        hidden.is_empty() || !hidden.contains(&item.task.binding.list.id.to_string())
    }
}
#[derive(Default)]
struct Model {
    lists: Vec<Calendar>,
    labels: Vec<String>,
    items: Vec<TaskItem>,
    context: Vec<TaskContext>,
}
impl Model {
    fn index(&self, id: i64) -> usize {
        self.lists
            .iter()
            .position(|c| c.id == id)
            .expect("task belongs to loaded list")
    }
    fn load(store: &thurn_core::store::Store, cfg: &thurn_core::config::Config) -> Result<Self> {
        let mut lists = Vec::new();
        let mut labels = Vec::new();
        for c in cal::visible_calendars(store, cfg)? {
            if !c.has_tasks() || !c.tasks_visible(store)? {
                continue;
            }
            labels.push(format!(
                "{} · {}",
                c.display_label(),
                if c.is_local() {
                    "On this computer".into()
                } else {
                    cfg.account_label(&c.account).to_owned()
                }
            ));
            lists.push(c);
        }
        let items = cal::task_items(store, &lists)?;
        let context = cal::task_context(&items, Timestamp::now());
        Ok(Self {
            items,
            lists,
            labels,
            context,
        })
    }
}

pub(super) struct SidebarTask {
    pub id: String,
    pub title: String,
    pub detail: String,
}

// Run on the sidebar's reader thread. Reuse the outline's list visibility,
// effective dates and search terms without creating a Tasks window.
pub(super) fn sidebar_tasks(
    db: &thurn_core::store::Store,
    cfg: &thurn_core::config::Config,
    query: &str,
) -> Result<Vec<SidebarTask>> {
    let m = Model::load(db, cfg)?;
    let today = jiff::Zoned::now().date();
    let words = search::terms(query);
    let mut open: Vec<_> = m
        .items
        .iter()
        .enumerate()
        .filter(|(i, r)| !r.finished() && search::matches(&m, *i, &words, today))
        .collect();
    open.sort_by_key(|(i, _)| m.context[*i].dates.due().map_or(i64::MAX, |d| d.instant.as_second()));
    Ok(open
        .into_iter()
        .map(|(i, r)| {
            let dates = m.context[i].dates;
            let mut detail = m.lists[m.index(r.task.calendar)].display_label();
            if let Some(d) = dates.due() {
                detail = format!("Due {} · {detail}", widgets::relative(d.date(), today));
            } else if let Some(d) = dates.planned() {
                detail = format!("Planned {} · {detail}", widgets::relative(d, today));
            }
            SidebarTask {
                id: r.id(),
                title: r.task.summary.clone(),
                detail,
            }
        })
        .collect())
}

pub(crate) struct TaskWindow {
    gui: Weak<Gui>,
    window: gtk::Window,
    nav: gtk::ListBox,
    list: gtk::ListBox,
    header: gtk::Label,
    mini: gtk::Box,
    month: Cell<Date>,
    deadline_drop: Cell<bool>,
    planner: gtk::Box,
    agenda: RefCell<planner::Agenda>,
    folded: RefCell<HashSet<String>>,
    reviewing: RefCell<Option<String>>,
    saved_view: Cell<Option<usize>>,
    outer: gtk::Paned,
    inner: gtk::Paned,
    side: gtk::Box,
    center: gtk::Box,
    inspector: gtk::Box,
    status: gtk::Label,
    sync: gtk::Label,
    search: gtk::SearchEntry,
    sort: gtk::DropDown,
    back: gtk::Button,
    nav_button: gtk::ToggleButton,
    details: gtk::ToggleButton,
    scroll: gtk::ScrolledWindow,
    targets: RefCell<std::collections::HashMap<i32, (String, Option<usize>)>>,
    prefs: RefCell<Prefs>,
    model: RefCell<Rc<Model>>,
    positions: position::Positions,
    drag_state: dragging::State,
    visible: RefCell<Vec<Option<usize>>>,
    refresh_generation: Cell<u64>,
    refresh_deferred: Cell<bool>,
    rebuilding: Cell<bool>,
    inline_edit: Cell<bool>,
    busy: Cell<bool>,
    dirty: Cell<bool>,
    narrow: Cell<bool>,
    detail_page: Cell<bool>,
    undo: RefCell<Vec<changes::Undo>>,
    clear_done: gtk::Button,
    save: gtk::Button,
    form: gtk::Box,
    quick: RefCell<Option<gtk::Window>>,
    mail_origin: RefCell<Option<glib::WeakRef<gtk::Window>>>,
    entry: RefCell<Option<entry::Draft>>,
    editing: RefCell<Option<editor::Form>>,
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build()
}
fn column() -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, 6)
}
fn line() -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, 6)
}
fn pad(w: &impl IsA<gtk::Widget>, n: i32) {
    w.set_margin_start(n);
    w.set_margin_end(n);
    w.set_margin_top(n);
    w.set_margin_bottom(n);
}
fn scrolled(w: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .child(w)
        .vexpand(true)
        .hexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build()
}
fn choices(names: &[String]) -> gtk::DropDown {
    let dd = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
    dd.set_hexpand(true);
    dd
}
fn button(text: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::with_label(text);
    b.set_tooltip_text(Some(tip));
    b
}
impl Gui {
    pub(crate) fn refresh_tasks(&self) {
        self.refresh_sidebar(crate::sidebar::Tab::Tasks);
        if let Some(w) = self.windows.tasks.borrow().clone() {
            w.refresh();
        }
    }
    pub(crate) fn tasks_window(self: &Rc<Self>) -> Rc<TaskWindow> {
        self.task_host(true)
    }
    fn task_host(self: &Rc<Self>, present: bool) -> Rc<TaskWindow> {
        if let Some(w) = self.windows.tasks.borrow().clone() {
            if present {
                let active = w.quick.borrow().clone();
                active.as_ref().unwrap_or(&w.window).present();
            }
            return w;
        }
        let mut p: Prefs = self
            .store
            .state("", PREFS)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if p.view.is_empty() {
            p.view = "All Tasks".into();
        }
        let window = gtk::Window::builder()
            .title("Tasks — Thurn")
            .default_width(if p.width > 0 { p.width } else { 1130 })
            .default_height(if p.height > 0 { p.height } else { 730 })
            .build();
        window.set_application(self.window.application().as_ref());
        let root = column();
        window.set_child(Some(&root));
        let bar = line();
        pad(&bar, 6);
        bar.add_css_class("toolbar");
        let nav_button = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .active(!p.hide_nav)
            .tooltip_text("Show task lists and views")
            .build();
        let new = button("New Task", "Create a task (Ctrl+N)");
        new.add_css_class("suggested-action");
        let project = button("New Project", "Create a project");
        let back = button("Back", "Return to the outline");
        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search tasks")
            .hexpand(true)
            .build();
        let save_view = gtk::Button::builder()
            .icon_name("starred-symbolic")
            .tooltip_text("Save this search and view on this device")
            .build();
        let sort = gtk::DropDown::from_strings(&["Manual order", "Deadline", "Priority"]);
        sort.set_tooltip_text(Some("Sort without changing manual order"));
        let details = gtk::ToggleButton::builder()
            .icon_name("document-properties-symbolic")
            .active(!p.hide_inspector)
            .tooltip_text("Show task details")
            .build();
        bar.append(&nav_button);
        bar.append(&back);
        bar.append(&new);
        bar.append(&project);
        bar.append(&search);
        let filters = gtk::MenuButton::builder()
            .label("Filters")
            .tooltip_text("Filter tasks by status, tags, projects, dates and more")
            .build();
        search
            .bind_property("sensitive", &filters, "sensitive")
            .sync_create()
            .build();
        search
            .bind_property("sensitive", &save_view, "sensitive")
            .sync_create()
            .build();
        bar.append(&filters);
        bar.append(&save_view);
        bar.append(&sort);
        bar.append(&details);
        root.append(&bar);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let outer = gtk::Paned::new(gtk::Orientation::Horizontal);
        let inner = gtk::Paned::new(gtk::Orientation::Horizontal);
        root.append(&outer);
        let side = column();
        let center = column();
        let inspector = column();
        outer.set_start_child(Some(&side));
        outer.set_end_child(Some(&inner));
        outer.set_resize_start_child(false);
        inner.set_start_child(Some(&center));
        inner.set_end_child(Some(&inspector));
        inner.set_resize_end_child(false);
        outer.set_position(if p.left > 0 { p.left } else { 214 });
        inner.set_position(if p.right > 0 { p.right } else { 555 });
        let nav = gtk::ListBox::new();
        nav.add_css_class("navigation-sidebar");
        nav.set_selection_mode(gtk::SelectionMode::Single);
        side.append(&scrolled(&nav));
        let manage = button("Manage Lists…", "Manage Calendars and Lists");
        let tools = line();
        let add_list = gtk::Button::from_icon_name("list-add-symbolic");
        add_list.set_tooltip_text(Some("New Task List"));
        let mini_button = gtk::ToggleButton::builder()
            .icon_name("x-office-calendar-symbolic")
            .active(p.mini_calendar)
            .tooltip_text("Show or hide date filter")
            .build();
        let mini = column();
        mini.set_visible(p.mini_calendar);
        mini.set_tooltip_text(Some("Show tasks due or planned on a day"));
        side.append(&mini);
        manage.set_hexpand(true);
        tools.append(&add_list);
        tools.append(&manage);
        tools.append(&mini_button);
        side.append(&tools);
        let header = label("");
        header.add_css_class("heading");
        pad(&header, 7);
        let heading = line();
        header.set_hexpand(true);
        heading.append(&header);
        let density = gtk::ToggleButton::builder()
            .icon_name("view-list-symbolic")
            .tooltip_text("Compact rows")
            .active(p.compact)
            .css_classes(["flat"])
            .build();
        heading.append(&density);
        center.append(&heading);
        let planner = column();
        center.append(&planner);
        let list = gtk::ListBox::new();
        list.add_css_class("task-outline");
        list.set_selection_mode(gtk::SelectionMode::Multiple);
        list.update_property(&[gtk::accessible::Property::Label("Task outline")]);
        nav.update_property(&[gtk::accessible::Property::Label("Task views and lists")]);
        list.set_activate_on_single_click(false);
        let scroll = scrolled(&list);
        center.append(&scroll);
        let controls = line();
        pad(&controls, 4);
        let sub = button("+ Subtask", "Add a child to the selection (Shift+Enter)");
        let undo = button("Undo", "Undo the last task change");
        let menu = gtk::MenuButton::builder().label("Actions").build();
        let popup = gtk::Popover::new();
        let actions = line();
        popup.set_child(Some(&actions));
        menu.set_popover(Some(&popup));
        let below = button("Add Below", "Add a sibling after this branch (Enter)");
        controls.append(&below);
        controls.append(&sub);
        controls.append(&undo);
        controls.append(&menu);
        let clear_done = button(
            "Hide completed",
            "Hide recently completed tasks now or when leaving Today",
        );
        clear_done.add_css_class("flat");
        controls.append(&clear_done);
        center.append(&controls);
        let form = column();
        pad(&form, 12);
        inspector.append(&scrolled(&form));
        let save = button("Save", "Save changes (Ctrl+S)");
        save.add_css_class("suggested-action");
        let cancel = button("Cancel", "Discard changes");
        let buttons = line();
        buttons.set_halign(gtk::Align::End);
        pad(&buttons, 6);
        buttons.append(&cancel);
        buttons.append(&save);
        inspector.append(&buttons);
        let bottom = line();
        pad(&bottom, 5);
        let status = label("Loading tasks…");
        status.set_hexpand(true);
        let sync = label("");
        sync.add_css_class("dim-label");
        bottom.append(&status);
        bottom.append(&sync);
        root.append(&bottom);
        let me = Rc::new(TaskWindow {
            clear_done,
            gui: self.weak.clone(),
            window,
            side,
            center,
            inspector,
            outer,
            inner,
            nav,
            header,
            mini,
            planner,
            month: Cell::new(
                planner::range(&p.view)
                    .map_or_else(|| jiff::Zoned::now().date(), |v| v.0)
                    .first_of_month(),
            ),
            deadline_drop: Cell::new(false),
            folded: Default::default(),
            agenda: Default::default(),
            reviewing: Default::default(),
            drag_state: Default::default(),
            saved_view: Cell::new(None),
            list,
            search,
            scroll,
            sort,
            status,
            sync,
            details,
            nav_button,
            back,
            targets: Default::default(),
            prefs: RefCell::new(p),
            model: Default::default(),
            positions: Default::default(),
            visible: Default::default(),
            undo: Default::default(),
            refresh_generation: Cell::new(0),
            refresh_deferred: Cell::new(false),
            rebuilding: Cell::new(false),
            inline_edit: Cell::new(false),
            busy: Cell::new(false),
            dirty: Cell::new(false),
            narrow: Cell::new(false),
            detail_page: Cell::new(false),
            save,
            form,
            quick: Default::default(),
            mail_origin: Default::default(),
            entry: Default::default(),
            editing: Default::default(),
        });
        *self.windows.tasks.borrow_mut() = Some(me.clone());
        let weak = Rc::downgrade(&me);
        density.connect_toggled(move |b| {
            if let Some(w) = weak.upgrade() {
                w.prefs.borrow_mut().compact = b.is_active();
                w.draw();
            }
        });
        me.filters(&filters);
        me.connect_mini(&mini_button);
        me.click(&add_list, |w| w.new_list());
        me.click(&manage, |w| {
            if let Some(g) = w.gui.upgrade() {
                g.calendar_window().manage_collections()
            }
        });
        me.click(&new, |w| w.capture(false, None, None));
        me.click(&project, |w| w.capture(true, None, None));
        me.click(&below, |w| w.add_row(false, None));
        me.click(&sub, |w| w.add_row(true, None));
        me.click(&undo, |w| w.undo());
        me.click(&me.clear_done, |w| {
            if w.ready() {
                w.positions.acknowledged.borrow_mut().clear();
                w.draw();
                w.focus_selection();
            }
        });
        me.click(&cancel, |w| w.cancel());
        me.click(&me.save, |w| w.save_form(false));
        me.click(&me.back, |w| w.go_back());
        me.click(&save_view, |w| w.save_view());
        me.install_actions(&actions, &popup);
        me.connect();
        me.reload();
        me.layout();
        if present {
            me.window.present();
        }
        self.calendar_sync.request();
        me
    }
}

impl TaskWindow {
    fn click(self: &Rc<Self>, b: &gtk::Button, f: impl Fn(&Rc<Self>) + 'static) {
        let weak = Rc::downgrade(self);
        b.connect_clicked(move |_| {
            if let Some(w) = weak.upgrade() {
                f(&w)
            }
        });
    }
    fn model(&self) -> Rc<Model> {
        self.model.borrow().clone()
    }
    fn say(&self, msg: &str) {
        self.status.set_text(msg);
        self.status.set_tooltip_text(Some(msg));
    }
    pub(super) fn open_sidebar_search(self: &Rc<Self>, query: &str) {
        if !query.trim().is_empty() && self.ready() {
            self.jump("All Tasks".into(), "");
            self.search.set_text(&format!("is:open {}", query.trim()));
        }
    }
    pub(crate) fn sync_status(&self, msg: &str) {
        self.sync.set_text(msg);
        self.sync.set_tooltip_text(Some(msg));
    }
    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            if let Some(w) = weak.upgrade() {
                if w.prevent_quit() {
                    return glib::Propagation::Stop;
                }
                if let Some(g) = w.gui.upgrade() {
                    g.windows.tasks.borrow_mut().take();
                }
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(self);
        let mut minute = Timestamp::now().as_second() / 60;
        glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
            let Some(w) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let now = Timestamp::now().as_second() / 60;
            if minute != now || (w.refresh_deferred.get() && !w.editing_now()) {
                minute = now;
                w.refresh();
            }
            let narrow = w.window.width() > 0 && w.window.width() < 870;
            if w.narrow.replace(narrow) != narrow {
                if narrow {
                    w.prefs.borrow_mut().hide_inspector = !w.details.is_active();
                }
                let show = w.dirty.get() || !narrow && !w.prefs.borrow().hide_inspector;
                w.detail_page.set(show);
                w.details.set_active(show);
                w.layout();
            }
            glib::ControlFlow::Continue
        });
        let weak = Rc::downgrade(self);
        self.details.connect_toggled(move |b| {
            if let Some(w) = weak.upgrade() {
                w.detail_page.set(b.is_active());
                w.layout();
            }
        });
        let weak = Rc::downgrade(self);
        self.nav.connect_row_activated(move |_, row| {
            if let Some(w) = weak.upgrade() {
                let target = w.targets.borrow().get(&row.index()).cloned();
                if let Some((view, saved)) = target {
                    if !w.ready() {
                        w.navigation();
                        return;
                    }
                    w.nav.select_row(Some(row));
                    w.remember_workspace();
                    let previous = w.saved_view.replace(saved);
                    if previous.is_some() && saved.is_none() {
                        w.search.set_text("");
                        w.sort.set_selected(0);
                    }
                    let saved = saved.and_then(|n| w.prefs.borrow().saved.get(n).cloned());
                    let leaving_review = w.prefs.borrow().view == "Review";
                    let view = if let Some(id) = view.strip_prefix("review:") {
                        w.reviewing.replace(Some(id.to_owned()));
                        "Review".to_string()
                    } else {
                        view
                    };
                    let review = view == "Review";
                    if review && !leaving_review {
                        w.search.set_text("");
                    }
                    if let Some((day, _)) = planner::range(&view) {
                        w.month.set(day.first_of_month());
                    }
                    w.prefs.borrow_mut().view = view;
                    if let Some(s) = saved {
                        w.search.set_text(&s.query);
                        w.sort.set_selected(s.sort);
                    }
                    if review
                        || leaving_review
                        || w.prefs.borrow().view == "Projects"
                        || w.prefs.borrow().view == "Tags"
                        || w.positions.workspace.get()
                    {
                        w.navigation();
                    }
                    w.redraw(&[]);
                    w.restore_workspace();
                    if w.narrow.get() {
                        w.nav_button.set_active(false);
                        w.back();
                    }
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.nav_button.connect_toggled(move |_| {
            if let Some(w) = weak.upgrade() {
                w.layout()
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_search_changed(move |search| {
            if let Some(w) = weak.upgrade()
                && *w.positions.query.borrow() != search.text()
            {
                w.draw()
            }
        });
        let weak = Rc::downgrade(self);
        self.sort.connect_selected_notify(move |_| {
            if let Some(w) = weak.upgrade() {
                w.draw()
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_selected_rows_changed(move |_| {
            if let Some(w) = weak.upgrade()
                && !w.rebuilding.get()
            {
                w.selection_changed()
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_activated(move |_, r| {
            if let Some(w) = weak.upgrade()
                && w.ready()
            {
                w.list.unselect_all();
                w.list.select_row(Some(r));
                w.inline();
            }
        });
        self.keys();
    }
    fn show_details(&self) {
        self.detail_page.set(true);
        self.details.set_active(true);
        self.layout();
    }
    fn back(&self) {
        self.detail_page.set(false);
        if self.narrow.get() {
            self.details.set_active(false);
        }
        self.layout();
        if let Some(row) = self.list.selected_rows().first() {
            row.grab_focus();
        }
    }
    fn layout(&self) {
        let compact = self.narrow.get();
        let detail = if compact {
            self.detail_page.get()
        } else {
            self.details.is_active()
        };
        self.side
            .set_visible(self.nav_button.is_active() && !(compact && detail));
        self.center.set_visible(!compact || !detail);
        self.inspector.set_visible(detail || self.quick.borrow().is_some());
        self.back
            .set_visible(compact && detail || !self.positions.history.borrow().is_empty());
    }
    fn persist(&self) {
        let Some(g) = self.gui.upgrade() else { return };
        let mut p = self.prefs.borrow_mut();
        if self.window.width() > 0 && !self.window.is_maximized() {
            p.width = self.window.width();
            p.height = self.window.height();
        }
        if !self.narrow.get() {
            if self.side.is_visible() {
                p.left = self.outer.position();
            }
            if self.inspector.is_visible() {
                p.right = self.inner.position();
            }
            p.hide_inspector = !self.details.is_active();
        }
        p.hide_nav = !self.nav_button.is_active();
        if let Ok(json) = serde_json::to_string(&*p) {
            let _ = g.store.set_state("", PREFS, Some(&json));
        }
    }
    pub(crate) fn prevent_quit(&self) -> bool {
        self.persist();
        if self.busy.get() || self.dirty.get() {
            if let Some(d) = self.quick.borrow().as_ref() {
                d.present();
                return true;
            }
            self.window.present();
            if self.entry.borrow().is_none() {
                self.show_details();
            }
            self.say("Finish saving or cancel the current edit before closing.");
            true
        } else {
            false
        }
    }
    fn editing_now(&self) -> bool {
        self.drag_state.active()
            || self.positions.picking.get()
            || self.inline_edit.get()
            || self.busy.get()
            || self.dirty.get()
            || gtk::prelude::GtkWindowExt::focus(&self.window).is_some_and(|f| f.is_ancestor(&self.form))
    }

    // Passive refreshes never replace a focused editor, even before the first
    // keystroke. Recheck focus when the worker finishes, and discard old reads.
    fn refresh(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        self.refresh_deferred.set(self.editing_now());
        if self.refresh_deferred.get() {
            return;
        }
        let generation = self.refresh_generation.get().wrapping_add(1);
        self.refresh_generation.set(generation);
        let paths = g.paths.clone();
        let cfg = g.cfg();
        let weak = Rc::downgrade(self);
        crate::jobs::run(
            "task-refresh",
            move || {
                thurn_core::store::Store::open_reader(&paths)
                    .and_then(|s| Model::load(&s, &cfg))
                    .map_err(|e| format!("{e:#}"))
            },
            move |result| {
                let Some(w) = weak.upgrade() else { return };
                if generation != w.refresh_generation.get() {
                    return;
                }
                if w.editing_now() {
                    w.refresh_deferred.set(true);
                    return;
                }
                match result {
                    Ok(model) => w.render(&w.selected_ids(), Some(model)),
                    Err(e) => w.say(&format!("Could not load tasks · {e}")),
                }
            },
        );
    }

    pub(crate) fn reload(self: &Rc<Self>) {
        self.refresh_generation
            .set(self.refresh_generation.get().wrapping_add(1));
        self.refresh_deferred.set(false);
        let Some(g) = self.gui.upgrade() else { return };
        // F2 embeds an entry in the row. Keep it until Save or Cancel.
        if self.drag_state.active() || self.inline_edit.get() || self.dirty.get() || self.busy.get() {
            self.refresh_deferred.set(true);
            return;
        }
        match Model::load(&g.store, &g.cfg()) {
            Ok(model) => {
                let ids = self.selected_ids();
                self.render(&ids, Some(model));
            }
            Err(e) => self.say(&format!("Could not load tasks · {e:#}")),
        }
    }
}

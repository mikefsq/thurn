//! Read calendar views from the local cache while background workers synchronize and save edits.

pub(super) mod reminders;
mod sharing;
use crate::Gui;
use jiff::{SignedDuration, Timestamp, ToSpan, civil::{Date, DateTime, Time}};
use gtk::prelude::*;
use gtk::{gio, glib};
use thurn_core::calendar::{self as cal, Alert, Calendar, CalendarTime, Edit, Object, Occurrence, Repeat, Tz};
use thurn_core::compose::Addr;
use thurn_core::config::Config;
use thurn_core::invite;
use thurn_core::graph_calendar::{self, EventAttachment};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::{Rc, Weak};

#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    Day,
    Week,
    Month,
    Year,
}

/// Height of an hour in the day and week views.
const HOUR: f64 = 48.0;
/// Width of the hours column.
const GUTTER: f64 = 56.0;
/// Times snap to quarter hours when dragging.
const SNAP: i64 = 15;
/// Minimum clickable height for short or zero-duration events, measured in minutes.
const MIN_EVENT_MINUTES: i64 = 20;

#[derive(Clone)]
enum Drag {
    /// Offset from event start to the pointer in minutes, preserving the grab position during a
    /// drag.
    Move { occ: Occurrence, grab: i64 },
    Resize { occ: Occurrence },
    Create { day: usize, at: i64 },
}

/// Where a drag would put things: (day column, start and end minutes).
#[derive(Clone, Copy)]
struct Ghost {
    day: usize,
    start: i64,
    end: i64,
}

type MenuAction = Box<dyn Fn(&Rc<CalendarWin>)>;
type WinFn = fn(&Rc<CalendarWin>);
/// A file to attach to an event: name, type, contents.
type NewFile = (String, String, Vec<u8>);

#[cfg(test)]
thread_local! {
    // Observe the real pending vector without keeping it or its buffers alive.
    static LIVE_PENDING: RefCell<std::rc::Weak<RefCell<Vec<NewFile>>>> = const { RefCell::new(std::rc::Weak::new()) };
}
/// Where an event is drawn (x, y, width, height), for clicks.
type Hit = ((f64, f64, f64, f64), Occurrence);

struct EditorCalendars {
    which: gtk::DropDown,
    original: Option<i64>,
    ids: RefCell<Vec<i64>>,
}

impl EditorCalendars {
    fn selected(&self) -> Option<i64> {
        self.ids.borrow().get(self.which.selected() as usize).copied()
    }

    fn update(&self, g: &Gui, calendars: &[Calendar], preferred: Option<i64>) {
        let choices: Vec<_> = calendars.iter().filter(|c| Some(c.id) == self.original || (!c.readonly && c.has_events())).collect();
        let ids: Vec<_> = choices.iter().map(|c| c.id).collect();
        if ids == *self.ids.borrow() { return; }
        let selected = preferred.and_then(|id| ids.iter().position(|i| *i == id)).unwrap_or(0);
        let names: Vec<_> = choices.iter().map(|c| if c.is_subscription() { c.name.clone() } else { format!("{} ({})", c.name, g.account_label(&c.account)) }).collect();
        self.which.set_model(Some(&gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>())));
        self.which.set_selected(selected as u32);
        *self.ids.borrow_mut() = ids;
    }
}

pub struct CalendarWin {
    pub window: gtk::Window,
    gui: Weak<Gui>,
    view: Cell<View>,
    anchor: Cell<Date>,
    tz: Cell<Tz>,
    /// [calendar] settings (week start, working hours, defaults).
    prefs: RefCell<thurn_core::config::CalendarPrefs>,
    zone_selector: gtk::DropDown,
    cals: RefCell<Vec<Calendar>>,
    hidden: RefCell<HashSet<i64>>,
    // Keep only the resources behind the displayed range and the task list.
    objects: RefCell<Vec<Object>>,
    object_range: Cell<Option<(CalendarTime, CalendarTime)>>,
    task_objects: RefCell<Vec<Object>>,
    title: gtk::Label,
    side_cals: gtk::Box,
    mini: gtk::Calendar,
    /// Suppress user-navigation callbacks while updating the mini calendar programmatically.
    mini_quiet: Cell<bool>,
    body: gtk::Box,
    search: gtk::SearchEntry,
    status: gtk::Label,
    busy: Cell<bool>,
    jobs: crate::QueuedJobs<Self>,
    toggles: RefCell<Vec<(View, gtk::ToggleButton)>>,
    area: RefCell<Option<gtk::DrawingArea>>,
    hits: RefCell<Vec<Hit>>,
    days: RefCell<Vec<Date>>,
    drag: RefCell<Option<Drag>>,
    ghost: Cell<Option<Ghost>>,
    /// The event popover (or calendar menu) open now: a click anywhere else closes it.
    open_pop: RefCell<Option<gtk::Popover>>,
    editor: gtk::ScrolledWindow,
    editor_calendars: RefCell<Option<Rc<EditorCalendars>>>,
    /// Events shown as chips (month view, all-day rows), for dragging.
    chips: RefCell<std::collections::HashMap<String, Occurrence>>,
    copied: RefCell<Option<Occurrence>>,
    tasks_list: gtk::ListBox,
    tasks_done: gtk::CheckButton,
    /// Select the destination collection when multiple writable task lists exist.
    task_lists: gtk::DropDown,
    task_list_ids: RefCell<Vec<i64>>,
    /// The Tasks button and the new-task entry (for the menus).
    tasks_btn: gtk::ToggleButton,
    new_task: gtk::Entry,
}

/// The alert choices: (label, minutes before the start).
const ALERTS: [(&str, Option<i64>); 10] = [
    ("None", None),
    ("At time of event", Some(0)),
    ("5 minutes before", Some(5)),
    ("10 minutes before", Some(10)),
    ("15 minutes before", Some(15)),
    ("30 minutes before", Some(30)),
    ("1 hour before", Some(60)),
    ("2 hours before", Some(120)),
    ("1 day before", Some(1440)),
    ("2 days before", Some(2880)),
];

use cal::{DAY_CODES, NTH, describe_rule};

fn palette(i: usize) -> &'static str {
    const P: [&str; 8] = ["#3b82f6", "#16a34a", "#d97706", "#db2777", "#7c3aed", "#0891b2", "#dc2626", "#65a30d"];
    P[i % P.len()]
}

/// A calendar's color: its own, else one from the palette that stays the same.
fn rgba_of(c: &Calendar, _i: usize) -> gtk::gdk::RGBA {
    gtk::gdk::RGBA::parse(if c.color.len() == 7 { c.color.as_str() } else { palette(c.id as usize) }).unwrap_or(gtk::gdk::RGBA::BLUE)
}

fn hex(c: &gtk::gdk::RGBA) -> String {
    format!("#{:02x}{:02x}{:02x}", (c.red() * 255.0).round() as u8, (c.green() * 255.0).round() as u8, (c.blue() * 255.0).round() as u8)
}

thread_local! {
    /// `[calendar] time_format = "12h"`: times as 2:30 PM.
    static TWELVE: Cell<bool> = const { Cell::new(false) };
}

/// The format for a time of day (14:30, or 2:30 PM).
fn hm() -> &'static str {
    if TWELVE.with(Cell::get) { "%-I:%M %p" } else { "%H:%M" }
}

/// A time as typed: 14:30, 1430, 2:30 pm, 2:30PM, 2pm, 14.
fn parse_time(text: &str) -> Option<Time> {
    let t = text.trim().to_ascii_uppercase().replace('.', ":");
    let t = t.replace("A.M", "AM").replace("P.M", "PM");
    // Accept an hour without minutes as a whole-hour time.
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    let t = if !digits.is_empty() && digits.len() <= 2 && !t[digits.len()..].contains(':') { format!("{digits}:00{}", &t[digits.len()..]) } else { t };
    for f in ["%H:%M", "%I:%M %p", "%I:%M%p", "%H%M"] {
        if let Ok(v) = Time::strptime(f, &t) {
            return Some(v);
        }
    }
    None
}

/// A time field: type a time, or pick one (every 15 minutes) from its menu.
fn time_field(t: Time) -> gtk::Entry {
    let e = gtk::Entry::builder().text(t.strftime(hm()).to_string()).width_chars(8).max_width_chars(8).build();
    e.set_icon_from_icon_name(gtk::EntryIconPosition::Secondary, Some("pan-down-symbolic"));
    e.set_icon_tooltip_text(gtk::EntryIconPosition::Secondary, Some("Select a time"));
    // Normalize typed times when focus leaves the field.
    let focus = gtk::EventControllerFocus::new();
    focus.connect_leave(|c| {
        if let Some(e2) = c.widget().and_downcast::<gtk::Entry>() && let Some(v) = parse_time(&e2.text()) {
            e2.set_text(&v.strftime(hm()).to_string());
        }
    });
    e.add_controller(focus);
    e.connect_icon_press(|e, _| {
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        let now = parse_time(&e.text());
        let mut current = None;
        for q in 0..96 {
            let v = Time::new(q / 4, (q % 4) * 15, 0, 0).unwrap();
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&gtk::Label::builder().label(v.strftime(hm()).to_string()).xalign(0.0).margin_start(8).margin_end(8).build()));
            row.set_widget_name(&v.strftime(hm()).to_string());
            list.append(&row);
            if now.is_some_and(|n| n >= v) {
                current = Some(row);
            }
        }
        let scroll = gtk::ScrolledWindow::builder().child(&list).min_content_height(240).hscrollbar_policy(gtk::PolicyType::Never).build();
        let pop = gtk::Popover::builder().child(&scroll).build();
        let (at, rect) = anchor(e.upcast_ref(), gtk::gdk::Rectangle::new(0, 0, e.width(), e.height()));
        pop.set_parent(&at);
        pop.set_pointing_to(Some(&rect));
        let (e2, p2) = (e.downgrade(), pop.downgrade());
        list.connect_row_activated(move |_, row| {
            // Use the same clock format as the visible row.
            if let (Some(e2), Some(v)) = (e2.upgrade(), parse_time(&row.widget_name())) {
                e2.set_text(&v.strftime(hm()).to_string());
            }
            if let Some(p) = p2.upgrade() { p.popdown(); }
        });
        pop.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        pop.popup();
        if let Some(r) = current {
            list.select_row(Some(&r));
            let r2 = r.clone();
            glib::idle_add_local_once(move || {
                r2.grab_focus();
            });
        }
    });
    e
}

/// Anchor the popover to a plain container so clicks inside it cannot reactivate a button or
/// focus a field.
fn anchor(at: &gtk::Widget, rect: gtk::gdk::Rectangle) -> (gtk::Widget, gtk::gdk::Rectangle) {
    let (mut at, mut rect) = (at.clone(), rect);
    while (at.is::<gtk::Button>() || at.is::<gtk::Entry>() || at.is::<gtk::Text>() || at.is::<gtk::MenuButton>())
        && let Some(p) = at.parent()
    {
        if let Some(pt) = at.compute_point(&p, &gtk::graphene::Point::new(rect.x() as f32, rect.y() as f32)) {
            rect = gtk::gdk::Rectangle::new(pt.x() as i32, pt.y() as i32, rect.width(), rect.height());
        }
        at = p;
    }
    (at, rect)
}

/// Disable focus scrolling so opening a popover preserves the day view's position.
fn no_scroll_to_focus(scroll: &gtk::ScrolledWindow) {
    if let Some(v) = scroll.child().and_downcast::<gtk::Viewport>() {
        v.set_scroll_to_focus(false);
    }
}

/// A drop-down of every time zone, searchable by typing.
fn zone_menu(first: Option<&str>) -> (gtk::DropDown, Vec<String>) {
    let mut names: Vec<String> = vec![];
    if let Some(f) = first {
        names.push(f.to_string());
    }
    names.extend(cal::zone_names().into_iter().map(str::to_string));
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let model = gtk::StringList::new(&refs);
    let expr = gtk::PropertyExpression::new(gtk::StringObject::static_type(), None::<gtk::Expression>, "string");
    let d = gtk::DropDown::new(Some(model), Some(expr));
    d.set_enable_search(true);
    d.set_search_match_mode(gtk::StringFilterMatchMode::Substring);
    (d, names)
}

impl CalendarWin {
    fn account_label(&self, key: &str) -> String {
        self.gui().map_or_else(|| key.to_owned(), |g| g.account_label(key))
    }

    fn gui(&self) -> Option<Rc<Gui>> {
        self.gui.upgrade()
    }

    fn colour_of(&self, id: i64) -> gtk::gdk::RGBA {
        let cals = self.cals.borrow();
        cals.iter().position(|c| c.id == id).map(|i| rgba_of(&cals[i], i)).unwrap_or(gtk::gdk::RGBA::BLUE)
    }

    fn calendar(&self, id: i64) -> Option<Calendar> {
        self.cals.borrow().iter().find(|c| c.id == id).cloned()
    }

    /// The first day of the week holding `d` (Monday, or Sunday by setting).
    fn week_start(&self, d: Date) -> Date {
        if self.prefs.borrow().sunday_first() {
            d - i64::from(d.weekday().to_sunday_zero_offset()).days()
        } else {
            cal::week_start(d)
        }
    }

    fn weekday_names(&self, short: bool) -> Vec<&'static str> {
        let mut v = if short { vec!["M", "T", "W", "T", "F", "S", "S"] } else { vec!["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] };
        if self.prefs.borrow().sunday_first() {
            v.rotate_right(1);
        }
        v
    }

    fn default_len(&self) -> SignedDuration {
        SignedDuration::from_mins(self.prefs.borrow().default_minutes.unwrap_or(60).max(5))
    }

    fn today(&self) -> Date {
        self.tz.get().now().date()
    }

    fn midnight(&self, d: Date) -> CalendarTime {
        cal::midnight(self.tz.get(), d)
    }

    /// Read current subscriptions because Settings can change while the calendar is open.
    fn config(&self) -> Option<Config> {
        self.gui().and_then(|g| Config::load_for_setup(&g.paths.config_file).ok())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn show_tray_event(self: &Rc<Self>, link: &crate::tray::EventLink) {
        let Some(g) = self.gui() else { return };
        // Resolve the current occurrence again in case it changed while the menu was open.
        let start = self.tz.get().display(link.start);
        let end = self.tz.get().display(link.start + SignedDuration::from_secs(1));
        let event = self.calendar(link.calendar).and_then(|calendar| {
            let objects = cal::lookup(&g.store, &[calendar], cal::Lookup::Uid(&link.uid)).ok()?;
            cal::occurrences(&objects, start, end).into_iter()
                .find(|o| o.uid == link.uid && o.start.instant == link.start)
        });
        if let Some(event) = event {
            self.show_saved_event(&event);
        } else {
            self.status.set_text("This event has moved or is no longer available.");
            g.tray.refresh_events(&g);
        }
    }

    fn show_saved_event(self: &Rc<Self>, event: &Occurrence) {
        if self.hidden.borrow_mut().remove(&event.calendar) { self.fill_side(); }
        self.search.set_text("");
        self.anchor.set(event.start.date());
        if self.view.get() == View::Year { self.view.set(View::Day); }
        self.redraw();
        let rect = gtk::gdk::Rectangle::new(self.body.width() / 2, 40, 1, 1);
        self.open(event, self.body.upcast_ref(), rect);
    }

    /// Start a new event at the next whole hour today.
    pub(crate) fn new_event_now(self: &Rc<Self>) {
        let now = self.tz.get().now().datetime();
        let start = now.date().at((now.hour() + 1).min(23), 0, 0, 0);
        self.anchor.set(start.date());
        self.redraw();
        let rect = gtk::gdk::Rectangle::new(self.body.width() / 2, 40, 1, 1);
        let body = self.body.clone().upcast::<gtk::Widget>();
        self.new_event(start, start + self.default_len(), false, &body, rect);
    }

    /// Show the Tasks panel (`new`: ready to type one).
    pub(crate) fn show_tasks(&self, new: bool) {
        self.tasks_btn.set_active(true);
        if new {
            self.new_task.grab_focus();
        }
    }

    pub(crate) fn go_today(self: &Rc<Self>) {
        self.anchor.set(self.today());
        self.redraw();
    }

    pub(crate) fn import_ics(self: &Rc<Self>) {
        self.import();
    }

    pub(crate) fn export_ics(self: &Rc<Self>) {
        self.export();
    }

    pub fn refresh(self: &Rc<Self>) {
        self.reload();
    }

    fn reload(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        let cfg = g.pim_config();
        if *self.prefs.borrow() != cfg.calendar {
            self.prefs.replace(cfg.calendar.clone());
            TWELVE.with(|t| t.set(cfg.calendar.twelve_hour()));
            self.zone_selector.set_visible(cfg.calendar.timezone_support);
            if !cfg.calendar.timezone_support {
                self.zone_selector.set_selected(0);
            }
        }
        let cals = cal::visible_calendars(&g.store, &cfg).unwrap_or_default();
        if self.editor.is_visible() && let Some(picker) = self.editor_calendars.borrow().as_ref() {
            if picker.original.is_some_and(|id| !cals.iter().any(|c| c.id == id)) {
                dismiss_editor(&self.editor);
            } else {
                picker.update(&g, &cals, picker.selected());
                if picker.ids.borrow().is_empty() { dismiss_editor(&self.editor); }
            }
        }
        self.object_range.set(None);
        *self.task_objects.borrow_mut() = cal::lookup(&g.store, &cals, cal::Lookup::Tasks).unwrap_or_else(|e| {
            log::warn!("Loading tasks: {e:#}");
            Vec::new()
        });
        *self.cals.borrow_mut() = cals;
        self.fill_side();
        self.redraw();
        self.fill_tasks();
        if self.cals.borrow().is_empty() && !self.busy.get() {
            self.status.set_text(if cal::accounts(&cfg).is_empty() {
                "Choose + Calendar and select On this computer, or add a calendar account."
            } else {
                "No calendars yet — Sync to fetch them."
            });
        }
    }

    fn fill_side(self: &Rc<Self>) {
        let b = &self.side_cals;
        while let Some(c) = b.first_child() {
            b.remove(&c);
        }
        let cals = self.cals.borrow().clone();
        let Some(g) = self.gui() else { return };
        let cfg = g.pim_config();
        let mut groups: Vec<String> = cal::accounts(&cfg).into_iter().map(|a| a.name).collect();
        for c in &cals {
            if !c.is_subscription() && !groups.contains(&c.account) {
                groups.push(c.account.clone());
            }
        }
        if cals.iter().any(Calendar::is_subscription) {
            groups.push(cal::SUBSCRIPTIONS.into());
        }
        for group in groups {
            let title = if group == cal::SUBSCRIPTIONS { "Subscriptions".to_string() } else { self.account_label(&group) };
            let account = cfg.pim_account(&group).ok().filter(|_| group != thurn_core::config::LOCAL_PIM);
            let rows = self.account_section(b, &group, &title, account.as_ref());
            let sharing = account.as_ref().is_some_and(|a| a.jmap_calendars());
            // Task-only collections appear in the separate Tasks panel.
            for (i, c) in cals.iter().enumerate().filter(|(_, c)| c.account == group && c.has_events()) {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                let check = gtk::CheckButton::new();
                check.set_active(!self.hidden.borrow().contains(&c.id));
                let rgba = rgba_of(c, i);
                let dot = gtk::Label::new(None);
                dot.set_markup(&format!("<span foreground=\"{}\" size=\"large\">●</span>", hex(&rgba)));
                row.append(&check);
                row.append(&dot);
                let name = gtk::Label::builder().label(&c.name).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
                row.append(&name);
                if c.readonly && !c.is_subscription() {
                    row.append(&gtk::Label::builder().label("read only").css_classes(["dim", "caption"]).build());
                }
                name.set_tooltip_text(Some(&c.name));
                if sharing {
                    let button = gtk::Button::builder().child(&sharing::person_icon())
                        .tooltip_text("Calendar sharing and access").css_classes(["flat", "cal-action"]).build();
                    let (weak, calendar) = (Rc::downgrade(self), c.clone());
                    button.connect_clicked(move |_| {
                        if let Some(me) = weak.upgrade() { me.sharing(&calendar); }
                    });
                    row.append(&button);
                }
                let (w, id) = (Rc::downgrade(self), c.id);
                check.connect_toggled(move |b| {
                    if let Some(me) = w.upgrade() {
                        if b.is_active() {
                            me.hidden.borrow_mut().remove(&id);
                        } else {
                            me.hidden.borrow_mut().insert(id);
                        }
                        me.redraw();
                    }
                });
                let menu = gtk::GestureClick::new();
                menu.set_button(3);
                let (w, c2, r2) = (Rc::downgrade(self), c.clone(), row.downgrade());
                menu.connect_pressed(move |_, _, x, y| {
                    if let (Some(me), Some(r2)) = (w.upgrade(), r2.upgrade()) {
                        me.calendar_menu(&c2, &r2, x, y);
                    }
                });
                row.add_controller(menu);
                rows.append(&row);
            }
        }
    }

    fn calendar_menu(self: &Rc<Self>, c: &Calendar, at: &gtk::Box, x: f64, y: f64) {
        let pop = gtk::Popover::new();
        pop.set_has_arrow(false);
        let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let item = |label: &str| {
            let x = gtk::Button::with_label(label);
            x.add_css_class("flat");
            if let Some(l) = x.child().and_downcast::<gtk::Label>() {
                l.set_xalign(0.0);
            }
            x
        };
        let info = item("Get Info…");
        let del = item(if c.is_subscription() { "Unsubscribe…" } else { "Delete Calendar…" });
        let new = item("New Calendar…");
        let sub = item("New Subscription…");
        b.append(&info);
        if self.gui().is_some_and(|g| g.pim_config().pim_account(&c.account).is_ok_and(|a| a.jmap_calendars())) {
            let share = item("Sharing…");
            let (weak, calendar, pop) = (Rc::downgrade(self), c.clone(), pop.clone());
            share.connect_clicked(move |_| {
                pop.popdown();
                if let Some(me) = weak.upgrade() { me.sharing(&calendar); }
            });
            b.append(&share);
        }
        b.append(&del);
        b.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        b.append(&new);
        b.append(&sub);
        if (c.readonly || c.delegated) && !c.is_subscription() {
            del.set_sensitive(false);
        }
        pop.set_child(Some(&b));
        let (at, rect) = anchor(at.upcast_ref(), gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
        pop.set_parent(&at);
        pop.set_pointing_to(Some(&rect));
        self.track(&pop);
        pop.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        let (w, c2, p2) = (Rc::downgrade(self), c.clone(), pop.clone());
        info.connect_clicked(move |_| {
            p2.popdown();
            if let Some(me) = w.upgrade() {
                me.calendar_info(&c2);
            }
        });
        let (w, c2, p2) = (Rc::downgrade(self), c.clone(), pop.clone());
        del.connect_clicked(move |_| {
            p2.popdown();
            if let Some(me) = w.upgrade() {
                me.calendar_delete(&c2);
            }
        });
        let (w, p2) = (Rc::downgrade(self), pop.clone());
        new.connect_clicked(move |_| {
            p2.popdown();
            if let Some(me) = w.upgrade() {
                me.new_calendar();
            }
        });
        let (w, p2) = (Rc::downgrade(self), pop.clone());
        sub.connect_clicked(move |_| {
            p2.popdown();
            if let Some(me) = w.upgrade() {
                me.new_subscription();
            }
        });
        pop.popup();
    }

    /// Return None to the callback if the recurrence dialog is cancelled.
    fn repeat_dialog(&self, start: Date, current: Option<&str>, done: impl Fn(Option<String>) + 'static) {
        let done = Rc::new(done);
        let dlg = gtk::Window::builder().title("Custom Repeat").transient_for(&self.window).modal(true).default_width(380).build();
        let grid = gtk::Grid::builder().row_spacing(8).column_spacing(10).margin_start(14).margin_end(14).margin_top(14).margin_bottom(14).build();
        let label = |t: &str| gtk::Label::builder().label(t).xalign(1.0).css_classes(["dim"]).build();
        let mut freq = "WEEKLY".to_string();
        let (mut interval, mut count, mut until, mut byday, mut bymonthday) = (1.0, None, None, vec![], None);
        for kv in current.unwrap_or("").split(';') {
            let Some((k, v)) = kv.split_once('=') else { continue };
            match k.to_ascii_uppercase().as_str() {
                "FREQ" => freq = v.to_ascii_uppercase(),
                "INTERVAL" => interval = v.parse().unwrap_or(1.0),
                "COUNT" => count = v.parse::<f64>().ok(),
                "UNTIL" => until = v.get(..8).and_then(|s| Date::strptime("%Y%m%d", s).ok()),
                "BYDAY" => byday = v.split(',').map(str::to_string).collect(),
                "BYMONTHDAY" => bymonthday = v.parse::<i64>().ok(),
                _ => {}
            }
        }
        let freq_dd = gtk::DropDown::from_strings(&["Daily", "Weekly", "Monthly", "Yearly"]);
        freq_dd.set_selected(["DAILY", "WEEKLY", "MONTHLY", "YEARLY"].iter().position(|f| *f == freq).unwrap_or(1) as u32);
        let every = gtk::SpinButton::with_range(1.0, 99.0, 1.0);
        every.set_value(interval);
        let unit = gtk::Label::new(None);
        let every_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        every_row.append(&every);
        every_row.append(&unit);
        let start_code = DAY_CODES[start.weekday().to_monday_zero_offset() as usize].0;
        let days_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        days_row.add_css_class("linked");
        let mut day_btns = vec![];
        for (code, name) in DAY_CODES {
            let b = gtk::ToggleButton::with_label(&name[..2]);
            b.set_active(if byday.is_empty() { code == start_code } else { byday.iter().any(|d| d.ends_with(code) && d.len() == 2) });
            days_row.append(&b);
            day_btns.push((code, b));
        }
        let nth = ((start.day() - 1) / 7 + 1) as i32;
        let last_week = start.day() + 7 > start.days_in_month();
        let by_nth_text = format!("on the {} {}", NTH.iter().find(|(n, _)| *n == if last_week && nth >= 4 { -1 } else { nth }).map(|(_, t)| *t).unwrap_or("first"), DAY_CODES[start.weekday().to_monday_zero_offset() as usize].1);
        let on_day = gtk::CheckButton::with_label(&format!("on day {}", bymonthday.unwrap_or(start.day() as i64)));
        let on_nth = gtk::CheckButton::with_label(&by_nth_text);
        on_nth.set_group(Some(&on_day));
        if byday.iter().any(|d| d.len() > 2) {
            on_nth.set_active(true);
        } else {
            on_day.set_active(true);
        }
        let month_row = gtk::Box::new(gtk::Orientation::Vertical, 2);
        month_row.append(&on_day);
        month_row.append(&on_nth);
        let end_dd = gtk::DropDown::from_strings(&["Never", "After", "On date"]);
        let times = gtk::SpinButton::with_range(1.0, 999.0, 1.0);
        times.set_value(count.unwrap_or(10.0));
        let (until_btn, until_cal) = date_time(until.unwrap_or(start + 90.days()).to_datetime(Time::MIN)).0;
        end_dd.set_selected(if count.is_some() { 1 } else if until.is_some() { 2 } else { 0 });
        let end_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        end_row.append(&end_dd);
        end_row.append(&times);
        end_row.append(&gtk::Label::builder().label("times").css_classes(["dim"]).build());
        end_row.append(&until_btn);
        let show = {
            let (f, u, d, m, e, t, ub) = (freq_dd.clone(), unit.clone(), days_row.clone(), month_row.clone(), end_dd.clone(), times.clone(), until_btn.clone());
            move || {
                let i = f.selected();
                u.set_text(["day(s)", "week(s)", "month(s)", "year(s)"][i as usize]);
                d.set_sensitive(i == 1);
                m.set_sensitive(i >= 2);
                t.set_sensitive(e.selected() == 1);
                ub.set_sensitive(e.selected() == 2);
            }
        };
        show();
        let s1 = show.clone();
        freq_dd.connect_selected_notify(move |_| s1());
        let s2 = show.clone();
        end_dd.connect_selected_notify(move |_| s2());
        let rows: [(&str, gtk::Widget); 6] = [
            ("Repeat", freq_dd.clone().upcast()),
            ("Every", every_row.upcast()),
            ("On", days_row.upcast()),
            ("", month_row.upcast()),
            ("Ends", end_row.upcast()),
            ("", gtk::Label::new(None).upcast()),
        ];
        for (i, (l, w)) in rows.iter().enumerate() {
            grid.attach(&label(l), 0, i as i32, 1, 1);
            grid.attach(w, 1, i as i32, 1, 1);
        }
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let ok = gtk::Button::with_label("OK");
        ok.add_css_class("suggested-action");
        bar.append(&cancel);
        bar.append(&ok);
        grid.attach(&bar, 0, rows.len() as i32, 2, 1);
        dlg.set_child(Some(&grid));
        let (d2, dn) = (dlg.clone(), done.clone());
        cancel.connect_clicked(move |_| {
            dn(None);
            d2.close();
        });
        let (d2, dn) = (dlg.clone(), done.clone());
        ok.connect_clicked(move |_| {
            let f = freq_dd.selected();
            let mut parts = vec![format!("FREQ={}", ["DAILY", "WEEKLY", "MONTHLY", "YEARLY"][f as usize])];
            let n = every.value() as i64;
            if n > 1 {
                parts.push(format!("INTERVAL={n}"));
            }
            match f {
                1 => {
                    let picked: Vec<&str> = day_btns.iter().filter(|(_, b)| b.is_active()).map(|(c, _)| *c).collect();
                    if !picked.is_empty() {
                        parts.push(format!("BYDAY={}", picked.join(",")));
                    }
                }
                2 | 3 => {
                    if f == 3 {
                        parts.push(format!("BYMONTH={}", start.month()));
                    }
                    if on_nth.is_active() {
                        let n = if last_week && nth >= 4 { -1 } else { nth };
                        parts.push(format!("BYDAY={n}{}", DAY_CODES[start.weekday().to_monday_zero_offset() as usize].0));
                    } else {
                        parts.push(format!("BYMONTHDAY={}", bymonthday.unwrap_or(start.day() as i64)));
                    }
                }
                _ => {}
            }
            match end_dd.selected() {
                1 => parts.push(format!("COUNT={}", times.value() as i64)),
                2 => {
                    let d = until_cal.date();
                    if let Some(u) = selected_date(&d) {
                        parts.push(format!("UNTIL={}T235959Z", u.strftime("%Y%m%d")));
                    }
                }
                _ => {}
            }
            dn(Some(parts.join(";")));
            d2.close();
        });
        let dn = done.clone();
        dlg.connect_close_request(move |_| {
            let _ = &dn;
            glib::Propagation::Proceed
        });
        dlg.present();
    }

    /// Track the active popover so an outside click can dismiss it.
    fn track(&self, pop: &gtk::Popover) {
        if let Some(old) = self.open_pop.replace(Some(pop.clone()))
            && old != *pop
        {
            old.popdown();
        }
    }

    /// The Tasks panel's list: not done (by due date), then done if shown.
    fn fill_tasks(self: &Rc<Self>) {
        let l = &self.tasks_list;
        while let Some(c) = l.first_child() {
            l.remove(&c);
        }
        let hidden = self.hidden.borrow().clone();
        let today = self.today();
        let show_done = self.tasks_done.is_active();
        // Preserve the writable task list selected for new tasks.
        let lists: Vec<Calendar> = self.cals.borrow().iter().filter(|c| c.has_tasks() && !c.readonly).cloned().collect();
        let ids: Vec<i64> = lists.iter().map(|c| c.id).collect();
        if *self.task_list_ids.borrow() != ids {
            let was = self.task_list_ids.borrow().get(self.task_lists.selected() as usize).copied();
            let several_accounts = lists.iter().any(|c| c.account != lists[0].account);
            let names: Vec<String> = lists.iter().map(|c| if several_accounts { format!("{} ({})", c.name, self.account_label(&c.account)) } else { c.name.clone() }).collect();
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            self.task_lists.set_model(Some(&gtk::StringList::new(&refs)));
            self.task_lists.set_selected(was.and_then(|w| ids.iter().position(|i| *i == w)).unwrap_or(0) as u32);
            self.task_lists.set_visible(lists.len() > 1);
            *self.task_list_ids.borrow_mut() = ids;
        }
        let in_sidebar = |id: i64| self.cals.borrow().iter().any(|c| c.id == id && c.has_events());
        for t in cal::tasks(&self.task_objects.borrow()).into_iter().filter(|t| !(hidden.contains(&t.calendar) && in_sidebar(t.calendar)) && (show_done || !t.done)) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row.set_margin_top(2);
            row.set_margin_bottom(2);
            let check = gtk::CheckButton::new();
            check.set_active(t.done);
            check.set_sensitive(!self.readonly(t.calendar));
            row.append(&check);
            let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let title = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).build();
            title.set_markup(&format!(
                "<span foreground=\"{}\">●</span> {}",
                hex(&self.colour_of(t.calendar)),
                if t.done { format!("<s>{}</s>", glib::markup_escape_text(&t.summary)) } else { glib::markup_escape_text(&t.summary).to_string() }
            ));
            text.append(&title);
            if let Some(d) = t.due {
                let late = !t.done && d.date() < today;
                let when = if t.due_has_time { d.strftime(&format!("%a %-d %b {}", hm())).to_string() } else { d.strftime("%a %-d %b").to_string() };
                let l2 = gtk::Label::builder().xalign(0.0).css_classes(["caption"]).build();
                l2.set_markup(&if late { format!("<span foreground=\"#e5484d\">due {when}</span>") } else { format!("<span alpha=\"60%\">due {when}</span>") });
                text.append(&l2);
            }
            row.append(&text);
            let (w, t2) = (Rc::downgrade(self), t.clone());
            check.connect_toggled(move |c| {
                let Some(me) = w.upgrade() else { return };
                let done = c.is_active();
                let Some(o) = me.task_objects.borrow().iter().find(|o| o.calendar == t2.calendar && o.url == t2.url).cloned() else { return };
                let (Some(g), Some(calendar)) = (me.gui(), me.calendar(t2.calendar)) else { return };
                let Ok(acct) = g.cfg().pim_account(&calendar.account) else { return };
                let (paths, uid, name) = (g.paths.clone(), t2.uid.clone(), t2.summary.clone());
                me.run("Saving", move || {
                    thurn_core::send::block_on(cal::set_task_done(&acct, &paths, &calendar, &o, &uid, done)).map(|_| format!("{} {name}", if done { "Done:" } else { "Reopened" })).map_err(|e| format!("{e:#}"))
                });
            });
            let menu = gtk::GestureClick::new();
            menu.set_button(3);
            let (w, t2, r2) = (Rc::downgrade(self), t.clone(), row.clone());
            menu.connect_pressed(move |_, _, x, y| {
                let Some(me) = w.upgrade() else { return };
                if me.readonly(t2.calendar) {
                    return;
                }
                let t3 = t2.clone();
                me.menu(r2.upcast_ref(), x, y, vec![("Delete Task", Box::new(move |me: &Rc<CalendarWin>| {
                    let Some(o) = me.task_objects.borrow().iter().find(|o| o.calendar == t3.calendar && o.url == t3.url).cloned() else { return };
                    let (Some(g), Some(calendar)) = (me.gui(), me.calendar(t3.calendar)) else { return };
                    let Ok(acct) = g.cfg().pim_account(&calendar.account) else { return };
                    let (paths, name) = (g.paths.clone(), t3.summary.clone());
                    me.run("Deleting", move || thurn_core::send::block_on(cal::delete(&acct, &paths, &calendar, &o)).map(|_| format!("Deleted {name}")).map_err(|e| format!("{e:#}")));
                }) as Box<dyn Fn(&Rc<CalendarWin>)>)]);
            });
            row.add_controller(menu);
            l.append(&row);
        }
        if l.first_child().is_none() {
            let any = self.cals.borrow().iter().any(|c| c.has_tasks());
            l.append(&gtk::Label::builder().label(if any { "No tasks." } else { "None of your calendars takes tasks." }).css_classes(["dim"]).margin_top(10).build());
        }
    }

    /// A new task, from the Tasks panel's entry (into the list picked under it).
    fn add_task(self: &Rc<Self>, title: &str) {
        let title = title.trim().to_string();
        if title.is_empty() {
            return;
        }
        let Some(g) = self.gui() else { return };
        let picked = self.task_list_ids.borrow().get(self.task_lists.selected() as usize).copied();
        let cals = self.cals.borrow().clone();
        let Some(calendar) = cals.iter().find(|c| Some(c.id) == picked).or_else(|| cals.iter().find(|c| c.has_tasks() && !c.readonly)).cloned() else {
            self.status.set_text("None of your calendars takes tasks.");
            return;
        };
        let Ok(acct) = g.cfg().pim_account(&calendar.account) else { return };
        let paths = g.paths.clone();
        self.run("Adding the task", move || {
            thurn_core::send::block_on(cal::create_task(&acct, &paths, &calendar, &title, None)).map(|_| format!("Added {title}")).map_err(|e| format!("{e:#}"))
        });
    }

    /// Import…: an .ics file into a calendar you pick.
    fn import(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        let filter = gtk::FileFilter::new();
        filter.add_mime_type("text/calendar");
        for suffix in ["ics", "vcs", "ical", "icalendar"] { filter.add_suffix(suffix); }
        filter.set_name(Some("Calendar files"));
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        gtk::FileDialog::builder().title("Import Events").filters(&filters).modal(true).build().open(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(me), Ok(file)) = (w.upgrade(), r) else { return };
            me.open_calendar_file(&file);
        });
    }

    /// Preview a calendar file before the user chooses whether and where to import it.
    pub(crate) fn open_calendar_file(self: &Rc<Self>, file: &gio::File) {
        let name = file.basename().unwrap_or_default().to_string_lossy().into_owned();
        let weak = Rc::downgrade(self);
        file.load_contents_async(gio::Cancellable::NONE, move |result| {
            let Some(me) = weak.upgrade() else { return };
            let error = |reason: &str| {
                gtk::AlertDialog::builder().message(format!("Cannot open {name}")).detail(reason)
                    .build().show(Some(&me.window));
            };
            let bytes = match result {
                Ok((bytes, _)) => bytes,
                Err(e) => return error(e.message()),
            };
            let Ok(text) = std::str::from_utf8(&bytes) else { return error("The file is not valid UTF-8.") };
            let text = text.trim_start_matches('\u{feff}');
            let Some(mut root) = cal::parse_ical(text).filter(|root| root.name == "VCALENDAR") else {
                return error("The file does not contain an iCalendar calendar.");
            };
            let converted;
            let text = if root.text("VERSION").trim() == "1.0" {
                converted = match crate::vcalendar::convert(text) {
                    Ok(text) => text,
                    Err(e) => return error(&e.to_string()),
                };
                let Some(calendar) = cal::parse_ical(&converted) else { return error("Cannot read the converted events.") };
                root = calendar;
                converted.as_str()
            } else { text };
            let mut events = Vec::new();
            for event in root.children_named("VEVENT") {
                let summary = event.text("SUMMARY");
                let title = if summary.is_empty() { "Untitled event" } else { &summary };
                let start = event.get("DTSTART").and_then(|p| {
                    if let Ok(date) = Date::strptime("%Y%m%d", &p.value) {
                        return Some(date.strftime("%a %-d %b %Y").to_string());
                    }
                    let at = Timestamp::from_second(cal::when_of(p)?).ok()?;
                    Some(me.tz.get().display(at).strftime(&format!("%a %-d %b %Y {} %Z", hm())).to_string())
                });
                events.push(match start { Some(start) => format!("{title} — {start}"), None => title.to_owned() });
            }
            let events_only = events.len();
            let tasks = root.children_named("VTODO").count();
            events.extend(root.children_named("VTODO").map(|t| format!("Task — {}", t.text("SUMMARY"))));
            if events.is_empty() { return error("The calendar file contains no events or tasks to import.") }
            let preview = gtk::Label::builder().label(events.join("\n")).selectable(true).xalign(0.0).wrap(true).max_width_chars(60).build();
            let scroll = gtk::ScrolledWindow::builder().child(&preview).max_content_height(240).propagate_natural_height(true).build();
            let cals: Vec<Calendar> = me.cals.borrow().iter().filter(|c| !c.readonly && c.has_events() && (events_only > 0 || c.is_local())).cloned().collect();
            let names: Vec<String> = cals.iter().map(|c| format!("{} ({})", c.name, me.account_label(&c.account))).collect();
            let which = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
            let target: gtk::Widget = if cals.is_empty() {
                gtk::Label::builder().label(if tasks > 0 { "Create a local calendar to import tasks." } else { "Create a calendar first." }).xalign(0.0).build().upcast()
            } else { which.clone().upcast() };
            let (dlg, ok) = me.dialog("Import Calendar", &[
                ("File", gtk::Label::builder().label(&name).xalign(0.0).wrap(true).build().upcast()),
                (if tasks > 0 { "Items (tasks import locally only)" } else { "Events" }, scroll.upcast()), ("Into", target),
            ], "Import");
            ok.set_sensitive(!cals.is_empty());
            let text = text.to_owned();
            let (w2, d2) = (Rc::downgrade(&me), dlg.clone());
            ok.connect_clicked(move |_| {
                let Some(me) = w2.upgrade() else { return };
                let Some(cal) = cals.get(which.selected() as usize).cloned() else { return };
                let Some(g) = me.gui() else { return };
                let cfg = g.cfg().as_ref().clone();
                let (paths, text) = (g.paths.clone(), text.clone());
                d2.close();
                me.run("Importing", move || {
                    thurn_core::send::block_on(cal::import_ics(&cfg, &paths, &cal, &text)).map(|n| format!("Imported {n} items into {}", cal.name)).map_err(|e| format!("{e:#}"))
                });
            });
            dlg.present();
        });
    }

    fn export(self: &Rc<Self>) {
        let cals = self.cals.borrow().clone();
        if cals.is_empty() {
            return;
        }
        let names: Vec<String> = cals.iter().map(|c| if c.is_subscription() { c.name.clone() } else { format!("{} ({})", c.name, self.account_label(&c.account)) }).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let which = gtk::DropDown::from_strings(&refs);
        let (dlg, ok) = self.dialog("Export a Calendar", &[("Calendar", which.clone().upcast())], "Export…");
        let (w, d2) = (Rc::downgrade(self), dlg.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            let Some(cal) = cals.get(which.selected() as usize).cloned() else { return };
            d2.close();
            let w2 = Rc::downgrade(&me);
            gtk::FileDialog::builder().title("Export Calendar").initial_name(format!("{}.ics", cal.name)).modal(true).build().save(Some(&me.window), gio::Cancellable::NONE, move |r| {
                let (Some(me), Ok(file)) = (w2.upgrade(), r) else { return };
                let (Some(path), Some(g)) = (file.path(), me.gui()) else { return };
                match cal::export_ics(&g.store, &cal).and_then(|t| Ok(std::fs::write(&path, t)?)) {
                    Ok(()) => me.status.set_text(&format!("Exported {} to {}", cal.name, path.display())),
                    Err(e) => me.status.set_text(&format!("Not exported: {e:#}")),
                }
            });
        });
        dlg.present();
    }

    /// Print…: the period shown, as an agenda.
    fn print(self: &Rc<Self>) {
        let a = self.anchor.get();
        let (first, last, title) = match self.view.get() {
            View::Day => (a, a, a.strftime("%A %-d %B %Y").to_string()),
            View::Week => {
                let s = self.week_start(a);
                (s, s + 6.days(), format!("{} – {}", s.strftime("%-d %b"), (s + 6.days()).strftime("%-d %b %Y")))
            }
            View::Month | View::Year => {
                let s = a.first_of_month();
                let e = s.last_of_month();
                (s, e, a.strftime("%B %Y").to_string())
            }
        };
        let occ = self.between(first, last + 1.day());
        let esc = |t: &str| glib::markup_escape_text(t).to_string();
        let mut html = format!(
            "<html><head><meta charset=utf-8><style>body{{font-family:sans-serif;font-size:11pt}} h1{{font-size:16pt}} h2{{font-size:12pt;margin:14px 0 4px;border-bottom:1px solid #999}} td{{padding:2px 10px 2px 0;vertical-align:top}} .t{{color:#555;white-space:nowrap}} .c{{color:#777}}</style></head><body><h1>{}</h1>",
            esc(&title)
        );
        let mut d = first;
        while d <= last {
            let day: Vec<&Occurrence> = occ.iter().filter(|o| o.start.date() <= d && (o.end > self.midnight(d) || o.start.date() == d)).collect();
            if !day.is_empty() {
                html += &format!("<h2>{}</h2><table>", d.strftime("%A %-d %B"));
                for o in day {
                    let when = if o.all_day { "all day".to_string() } else { format!("{}–{}", o.start.strftime(hm()), o.end.strftime(hm())) };
                    let cal = self.calendar(o.calendar).map(|c| c.name).unwrap_or_default();
                    let place = if o.location.is_empty() { String::new() } else { format!("<br><span class=c>{}</span>", esc(&o.location)) };
                    html += &format!("<tr><td class=t>{when}</td><td><b>{}</b>{place}</td><td class=c>{}</td></tr>", esc(&o.summary), esc(&cal));
                }
                html += "</table>";
            }
            d += 1.day();
        }
        html += "</body></html>";
        #[cfg(has_webkit)]
        if crate::html_enabled() {
            return crate::htmlview::HtmlView::print(&html, &self.window, std::env::var("THURN_SHOT_PRINT").ok().map(std::path::PathBuf::from));
        }
        self.status.set_text("Calendar printing requires sandboxed WebKit");
    }

    fn dialog(&self, title: &str, rows: &[(&str, gtk::Widget)], ok: &str) -> (gtk::Window, gtk::Button) {
        let dlg = gtk::Window::builder().title(title).transient_for(&self.window).modal(true).default_width(440).build();
        let grid = gtk::Grid::builder().row_spacing(8).column_spacing(10).margin_start(14).margin_end(14).margin_top(14).margin_bottom(14).build();
        for (i, (l, w)) in rows.iter().enumerate() {
            grid.attach(&gtk::Label::builder().label(*l).xalign(1.0).css_classes(["dim"]).build(), 0, i as i32, 1, 1);
            w.set_hexpand(true);
            grid.attach(w, 1, i as i32, 1, 1);
        }
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let okb = gtk::Button::with_label(ok);
        okb.add_css_class("suggested-action");
        bar.append(&cancel);
        bar.append(&okb);
        grid.attach(&bar, 0, rows.len() as i32, 2, 1);
        dlg.set_child(Some(&grid));
        let d2 = dlg.clone();
        cancel.connect_clicked(move |_| d2.close());
        (dlg, okb)
    }

    /// Ask the organizer for another time (this time of a repeating one).
    fn propose_dialog(self: &Rc<Self>, obj: cal::Object, occ: cal::Occurrence) {
        let fmt = |t: CalendarTime| t.strftime("%Y-%m-%d %H:%M").to_string();
        let start = gtk::Entry::builder().text(fmt(occ.start.in_zone(Tz::LOCAL))).build();
        let end = gtk::Entry::builder().text(fmt(occ.end.in_zone(Tz::LOCAL))).build();
        let say = gtk::Entry::builder().placeholder_text("optional").build();
        let mut rows: Vec<(&str, gtk::Widget)> = vec![("Starts", start.clone().upcast()), ("Ends", end.clone().upcast()), ("Comment", say.clone().upcast())];
        let note = if occ.recurring { "For this time only. Your local time." } else { "Your local time." };
        rows.push(("", gtk::Label::builder().label(note).xalign(0.0).css_classes(["dim", "caption"]).build().upcast()));
        let (dlg, ok) = self.dialog(&format!("{} — Propose New Time", occ.summary), &rows, "Send");
        let (w, d2) = (Rc::downgrade(self), dlg.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            let parse = |e: &gtk::Entry| {
                DateTime::strptime("%Y-%m-%d %H:%M", e.text().trim()).ok().and_then(|n| Tz::LOCAL.strict(n))
            };
            let (Some(a), Some(b)) = (parse(&start), parse(&end)) else {
                gtk::AlertDialog::builder().message("Use times like 2026-12-10 15:00").build().show(Some(&d2));
                return;
            };
            let (Some(g), Some(c)) = (me.gui(), me.calendar(obj.calendar)) else { return };
            let (cfg, paths, obj, occ, text) = (g.cfg().as_ref().clone(), g.paths.clone(), obj.clone(), occ.clone(), say.text().to_string());
            d2.close();
            let instance = if occ.recurring { occ.instance } else { None };
            me.run("Proposing", move || {
                thurn_core::send::block_on(invite::propose(&cfg, &paths, &obj, &c, &occ.uid, instance, occ.end - occ.start, a, b, &text)).map_err(|e| format!("{e:#}"))
            });
        });
        dlg.present();
    }

    fn delegate_dialog(self: &Rc<Self>, obj: cal::Object) {
        let Some(g) = self.gui() else { return };
        let to = gtk::Entry::builder().placeholder_text("address").build();
        let completion = crate::complete::AddressCompletion::new(&g);
        completion.attach(&to);
        let say = gtk::Entry::builder().placeholder_text("optional").build();
        let rows: Vec<(&str, gtk::Widget)> = vec![
            ("To", to.clone().upcast()),
            ("Comment", say.clone().upcast()),
            ("", gtk::Label::builder().label("The delegate receives the invitation. The organizer receives a delegation notice.").xalign(0.0).wrap(true).css_classes(["dim", "caption"]).build().upcast()),
        ];
        let (dlg, ok) = self.dialog("Delegate", &rows, "Send");
        let (w, d2) = (Rc::downgrade(self), dlg.clone());
        ok.connect_clicked(move |_| {
            let _keep = &completion;
            let Some(me) = w.upgrade() else { return };
            let Some(addr) = thurn_core::compose::parse_addrs(&to.text()).into_iter().next() else {
                gtk::AlertDialog::builder().message("Who to pass it on to?").build().show(Some(&d2));
                return;
            };
            let (Some(g), Some(c)) = (me.gui(), me.calendar(obj.calendar)) else { return };
            let (cfg, paths, obj, text) = (g.cfg().as_ref().clone(), g.paths.clone(), obj.clone(), say.text().to_string());
            d2.close();
            me.run("Delegating", move || thurn_core::send::block_on(invite::delegate(&cfg, &paths, &obj, &c, &addr, &text)).map_err(|e| format!("{e:#}")));
        });
        dlg.present();
    }

    fn color_button(initial: &str) -> gtk::ColorDialogButton {
        let b = gtk::ColorDialogButton::new(Some(gtk::ColorDialog::builder().with_alpha(false).build()));
        b.set_rgba(&gtk::gdk::RGBA::parse(initial).unwrap_or(gtk::gdk::RGBA::BLUE));
        b.set_halign(gtk::Align::Start);
        b
    }

    fn calendar_info(self: &Rc<Self>, c: &Calendar) {
        let i = self.cals.borrow().iter().position(|x| x.id == c.id).unwrap_or(0);
        let name = gtk::Entry::builder().text(&c.name).build();
        let color = Self::color_button(&hex(&rgba_of(c, i)));
        let mut rows: Vec<(&str, gtk::Widget)> = vec![("Name", name.clone().upcast()), ("Color", color.clone().upcast())];
        let where_ = gtk::Label::builder().label(if c.is_local() { "On this computer" } else { &c.url }).xalign(0.0).selectable(true).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).css_classes(["dim"]).build();
        rows.push((if c.is_subscription() { "Subscribed to" } else { "Location" }, where_.upcast()));
        if c.readonly && !c.is_subscription() {
            rows.push(("", gtk::Label::builder().label("Read-only calendar.").xalign(0.0).css_classes(["dim"]).build().upcast()));
        }
        let (dlg, ok) = self.dialog(&format!("{} — Info", c.name), &rows, "Save");
        let (w, c2, d2) = (Rc::downgrade(self), c.clone(), dlg.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            d2.close();
            let new_name = name.text().trim().to_string();
            let new_color = hex(&color.rgba());
            let name_change = if new_name != c2.name { new_name.clone() } else { String::new() };
            let color_change = if !c2.color.eq_ignore_ascii_case(&new_color) { new_color } else { String::new() };
            if name_change.is_empty() && color_change.is_empty() {
                return;
            }
            let Some(g) = me.gui() else { return };
            let (paths, c3) = (g.paths.clone(), c2.clone());
            if c3.is_subscription() {
                let Some(cfg) = me.config() else { return };
                let Some(s) = cal::subscription(&cfg, &c3).cloned() else { return };
                me.run("Saving", move || {
                    let cfg = thurn_core::accounts::set_subscription(&paths.config_file, &s.name, &name_change, &color_change).map_err(|e| format!("{e:#}"))?;
                    // Update the cache immediately after a successful rename or color change.
                    let store = thurn_core::store::Store::open(&paths).map_err(|e| format!("{e:#}"))?;
                    if let Some(s) = cfg.subscriptions.iter().find(|x| x.url == s.url) {
                        store.upsert_calendar(cal::SUBSCRIPTIONS, &c3.url, &s.name, s.color.as_deref().unwrap_or(""), true, false).map_err(|e| format!("{e:#}"))?;
                    }
                    Ok("Saved".into())
                });
            } else {
                let Ok(acct) = g.cfg().pim_account(&c3.account) else { return };
                me.run("Saving", move || {
                    thurn_core::send::block_on(cal::set_calendar(&acct, &paths, &c3, &name_change, &color_change)).map(|_| "Saved".into()).map_err(|e| format!("{e:#}"))
                });
            }
        });
        dlg.present();
    }

    fn calendar_delete(self: &Rc<Self>, c: &Calendar) {
        let (msg, detail, button) = if c.is_subscription() {
            (format!("Unsubscribe from {}?", c.name), "Remove this feed's events from thurn.".to_string(), "Unsubscribe")
        } else if c.is_local() {
            (format!("Delete the local calendar {}?", c.name), "This permanently deletes its events and tasks from this computer. Export the calendar first to keep a copy.".to_owned(), "Delete")
        } else {
            (format!("Delete the calendar {}?", c.name), format!("It and all its events are deleted from the server ({}), for every device using it.", self.account_label(&c.account)), "Delete")
        };
        let ask = gtk::AlertDialog::builder().message(msg).detail(detail).buttons(["Cancel", button]).cancel_button(0).default_button(0).build();
        let (w, c2) = (Rc::downgrade(self), c.clone());
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(me), Ok(1)) = (w.upgrade(), r) else { return };
            let Some(g) = me.gui() else { return };
            let paths = g.paths.clone();
            if c2.is_subscription() {
                let Some(cfg) = me.config() else { return };
                let Some(s) = cal::subscription(&cfg, &c2).cloned() else { return };
                me.run("Unsubscribing", move || {
                    let cfg = thurn_core::accounts::remove_subscription(&paths.config_file, &s.name).map_err(|e| format!("{e:#}"))?;
                    let _ = thurn_core::send::block_on(cal::sync_subscriptions(&cfg, &paths, false));
                    Ok(format!("Unsubscribed from {}", s.name))
                });
            } else {
                let Ok(acct) = g.cfg().pim_account(&c2.account) else { return };
                me.run("Deleting", move || {
                    thurn_core::send::block_on(cal::delete_calendar(&acct, &paths, &c2)).map(|_| format!("Deleted {}", c2.name)).map_err(|e| format!("{e:#}"))
                });
            }
        });
    }

    fn new_calendar(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        let cfg = g.pim_config();
        let mut accts: Vec<String> = cal::accounts(&cfg).into_iter().map(|a| a.name).collect();
        accts.push(thurn_core::config::LOCAL_PIM.to_owned());
        let labels: Vec<_> = accts.iter().map(|key| g.account_label(key)).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let which = gtk::DropDown::from_strings(&refs);
        let name = gtk::Entry::builder().placeholder_text("Name").build();
        let color = Self::color_button(palette(self.cals.borrow().len()));
        let (dlg, ok) = self.dialog("New Calendar", &[("Location", which.clone().upcast()), ("Name", name.clone().upcast()), ("Color", color.clone().upcast())], "Create Calendar");
        let (w, d2, paths) = (Rc::downgrade(self), dlg.clone(), g.paths.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            let n = name.text().trim().to_string();
            if n.is_empty() {
                return;
            }
            let Ok(acct) = cfg.pim_account(&accts[which.selected() as usize]) else { return };
            let (paths, c) = (paths.clone(), hex(&color.rgba()));
            d2.close();
            me.run("Making the calendar", move || {
                thurn_core::send::block_on(cal::create_calendar(&acct, &paths, &n, &c)).map(|_| format!("Made {n}")).map_err(|e| format!("{e:#}"))
            });
        });
        dlg.present();
    }

    fn new_subscription(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        let url = gtk::Entry::builder().placeholder_text("webcal://… or https://….ics").build();
        let name = gtk::Entry::builder().placeholder_text("Name").build();
        let color = Self::color_button(palette(self.cals.borrow().len()));
        let refresh = gtk::DropDown::from_strings(&["Every hour", "Every day", "Every week"]);
        let rows = [
            ("Calendar URL", url.clone().upcast()),
            ("Name", name.clone().upcast()),
            ("Color", color.clone().upcast()),
            ("Refresh", refresh.clone().upcast()),
            ("", gtk::Label::builder().label("Read only. thurn fetches it from that address on the schedule above.").xalign(0.0).wrap(true).css_classes(["dim"]).build().upcast()),
        ];
        let (dlg, ok) = self.dialog("New Calendar Subscription", &rows, "Subscribe");
        let (w, d2, paths) = (Rc::downgrade(self), dlg.clone(), g.paths.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            let u = url.text().trim().to_string();
            if u.is_empty() {
                return;
            }
            let n = Some(name.text().trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| u.rsplit('/').next().unwrap_or("Subscription").trim_end_matches(".ics").to_string());
            let r = ["1h", "1d", "7d"][refresh.selected() as usize].to_string();
            let (paths, c) = (paths.clone(), hex(&color.rgba()));
            d2.close();
            me.run("Subscribing", move || {
                let cfg = thurn_core::accounts::add_subscription(&paths.config_file, &n, &u, Some(&c), Some(&r)).map_err(|e| format!("{e:#}"))?;
                thurn_core::send::block_on(cal::sync_subscriptions(&cfg, &paths, true)).map(|_| format!("Subscribed to {n}")).map_err(|e| format!("{e:#}"))
            });
        });
        dlg.present();
    }

    fn load_range(&self, from: CalendarTime, to: CalendarTime) {
        if self.object_range.get() == Some((from, to)) { return; }
        let Some(g) = self.gui() else { return };
        match cal::lookup(&g.store, &self.cals.borrow(), cal::Lookup::Range(from, to)) {
            Ok(objects) => {
                self.objects.replace(objects);
                self.object_range.set(Some((from, to)));
            }
            Err(e) => {
                self.objects.borrow_mut().clear();
                self.object_range.set(None);
                self.status.set_text("Could not load calendar events.");
                log::warn!("Loading calendar events: {e:#}");
            }
        }
    }

    /// The occurrences in [from, to) of the calendars shown, in the view's zone.
    fn between(&self, from: Date, to: Date) -> Vec<Occurrence> {
        let (from, to) = (self.midnight(from), self.midnight(to));
        self.load_range(from, to);
        let hidden = self.hidden.borrow();
        cal::occurrences(&self.objects.borrow(), from, to).into_iter().filter(|o| !hidden.contains(&o.calendar)).collect()
    }

    fn redraw(self: &Rc<Self>) {
        // Keyboard navigation must update the view buttons too.
        let want = self.toggles.borrow().iter().find(|(v, b)| *v == self.view.get() && !b.is_active()).map(|(_, b)| b.clone());
        if let Some(b) = want {
            b.set_active(true);
            return;
        }
        while let Some(c) = self.body.first_child() {
            self.body.remove(&c);
        }
        *self.area.borrow_mut() = None;
        self.hits.borrow_mut().clear();
        self.chips.borrow_mut().clear();
        let a = self.anchor.get();
        self.mini_quiet.set(true);
        if let Ok(dt) = glib::DateTime::from_local(a.year().into(), a.month() as i32, a.day() as i32, 0, 0, 0.0) {
            self.mini.select_day(&dt);
        }
        self.mini_quiet.set(false);
        let q = self.search.text().trim().to_lowercase();
        if !q.is_empty() {
            self.title.set_markup("<big><b>Search</b></big>");
            return self.results(&q);
        }
        match self.view.get() {
            View::Year => {
                self.title.set_markup(&format!("<big><b>{}</b></big>", a.year()));
                self.year();
            }
            View::Month => {
                self.title.set_markup(&format!("<big><b>{}</b> {}</big>", a.strftime("%B"), a.year()));
                self.month();
            }
            View::Week => {
                let s = self.week_start(a);
                self.title.set_markup(&format!("<big><b>{}</b> {}</big>", s.strftime("%B"), s.year()));
                self.timeline((0..7).map(|i| s + i.days()).collect());
            }
            View::Day => {
                self.title.set_markup(&format!("<big><b>{}</b> {}</big>", a.strftime("%-d %B"), a.strftime("%Y   %A")));
                self.timeline(vec![a]);
            }
        }
    }


    fn year(self: &Rc<Self>) {
        let y = self.anchor.get().year();
        let first = Date::new(y, 1, 1).unwrap();
        let occ = self.between(first, Date::new(y + 1, 1, 1).unwrap());
        let mut busy: HashSet<Date> = HashSet::new();
        for o in &occ {
            let mut d = o.start.date();
            let last = if o.all_day { last_day(o.end) } else { o.end.date() };
            while d <= last && d.year() <= y {
                busy.insert(d);
                d += 1.day();
            }
        }
        let today = self.today();
        let grid = gtk::Grid::builder().row_spacing(18).column_spacing(24).column_homogeneous(true).margin_top(8).margin_start(8).margin_end(8).build();
        for m in 0..12i8 {
            let mf = Date::new(y, m + 1, 1).unwrap();
            let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
            let head = gtk::Button::builder().label(mf.strftime("%B").to_string()).css_classes(["flat", "yearmonth"]).halign(gtk::Align::Start).build();
            let (w, d) = (Rc::downgrade(self), mf);
            head.connect_clicked(move |_| {
                if let Some(me) = w.upgrade() {
                    me.anchor.set(d);
                    me.view.set(View::Month);
                    me.redraw();
                }
            });
            b.append(&head);
            let g = gtk::Grid::builder().column_homogeneous(true).build();
            for (i, d) in self.weekday_names(true).iter().enumerate() {
                g.attach(&gtk::Label::builder().label(*d).css_classes(["dim", "caption"]).build(), i as i32, 0, 1, 1);
            }
            let start = self.week_start(mf);
            for n in 0..42 {
                let d = start + n.days();
                if d.month() != m + 1 {
                    continue;
                }
                let l = gtk::Button::builder().label(d.day().to_string()).css_classes(["flat", "yearday"]).build();
                if busy.contains(&d) {
                    l.add_css_class("busy");
                }
                if d == today {
                    l.add_css_class("today");
                }
                let (w, d2) = (Rc::downgrade(self), d);
                l.connect_clicked(move |_| {
                    if let Some(me) = w.upgrade() {
                        me.anchor.set(d2);
                        me.view.set(View::Day);
                        me.redraw();
                    }
                });
                g.attach(&l, (n % 7) as i32, (n / 7) as i32 + 1, 1, 1);
            }
            b.append(&g);
            grid.attach(&b, (m % 4) as i32, (m / 4) as i32, 1, 1);
        }
        let scroll = gtk::ScrolledWindow::builder().child(&grid).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
        no_scroll_to_focus(&scroll);
        self.body.append(&scroll);
    }


    fn month(self: &Rc<Self>) {
        let a = self.anchor.get();
        let first = a.first_of_month();
        let start = self.week_start(first);
        let occ = self.between(start, start + 42.days());
        let today = self.today();
        let heads = gtk::Box::builder().homogeneous(true).build();
        for d in self.weekday_names(false) {
            heads.append(&gtk::Label::builder().label(d).xalign(1.0).margin_end(8).css_classes(["dim"]).build());
        }
        self.body.append(&heads);
        let grid = gtk::Grid::builder().row_homogeneous(true).column_homogeneous(true).hexpand(true).vexpand(true).build();
        grid.add_css_class("calendar-month");
        for n in 0..42 {
            let day = start + n.days();
            let cell = gtk::Box::new(gtk::Orientation::Vertical, 1);
            cell.add_css_class("day");
            if day.month() != a.month() {
                cell.add_css_class("other");
            }
            if day.weekday().to_monday_one_offset() >= 6 {
                cell.add_css_class("weekend");
            }
            let num = gtk::Label::builder()
                .label(if day.day() == 1 { day.strftime("%-d %b").to_string() } else { day.day().to_string() })
                .halign(gtk::Align::End)
                .css_classes(["daynum"])
                .build();
            if day == today {
                num.add_css_class("today");
            }
            cell.append(&num);
            let mine: Vec<&Occurrence> = occ.iter().filter(|o| o.start.date() <= day && (o.end > self.midnight(day) || o.start.date() == day)).collect();
            const SHOWN: usize = 4;
            for o in mine.iter().take(if mine.len() > SHOWN { SHOWN - 1 } else { SHOWN }) {
                cell.append(&self.chip(o));
            }
            if mine.len() > SHOWN {
                let more = gtk::Button::builder().label(format!("{} more…", mine.len() - (SHOWN - 1))).css_classes(["flat", "more"]).halign(gtk::Align::Start).build();
                let (w, d) = (Rc::downgrade(self), day);
                more.connect_clicked(move |_| {
                    if let Some(me) = w.upgrade() {
                        me.anchor.set(d);
                        me.view.set(View::Day);
                        me.redraw();
                    }
                });
                cell.append(&more);
            }
            let click = gtk::GestureClick::new();
            let (w, d, c2) = (Rc::downgrade(self), day, cell.clone());
            click.connect_pressed(move |_, n, x, y| {
                if n == 2
                    && let Some(me) = w.upgrade()
                {
                    let at = d.at(9, 0, 0, 0);
                    me.new_event(at, at + me.default_len(), false, c2.upcast_ref(), gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
                }
            });
            cell.add_controller(click);
            self.drop_day(&cell, day);
            let menu = gtk::GestureClick::new();
            menu.set_button(3);
            let (w, d, c2) = (Rc::downgrade(self), day, cell.clone());
            menu.connect_pressed(move |_, _, x, y| {
                if let Some(me) = w.upgrade() {
                    me.slot_menu(c2.upcast_ref(), x, y, d.at(9, 0, 0, 0));
                }
            });
            cell.add_controller(menu);
            let (w, d) = (Rc::downgrade(self), day);
            let nclick = gtk::GestureClick::new();
            nclick.connect_released(move |_, _, _, _| {
                if let Some(me) = w.upgrade() {
                    me.anchor.set(d);
                    me.view.set(View::Day);
                    me.redraw();
                }
            });
            num.add_controller(nclick);
            grid.attach(&cell, (n % 7) as i32, (n / 7) as i32, 1, 1);
        }
        self.body.append(&grid);
    }

    /// An event as a small button (month view and the all-day row).
    fn chip(self: &Rc<Self>, o: &Occurrence) -> gtk::Button {
        let rgba = self.colour_of(o.calendar);
        let text = if o.all_day {
            format!("<span foreground=\"{}\">▌</span>{}", hex(&rgba), glib::markup_escape_text(&o.summary))
        } else {
            format!("<span foreground=\"{}\">●</span> {} <span alpha=\"60%\">{}</span>", hex(&rgba), glib::markup_escape_text(&o.summary), o.start.strftime(hm()))
        };
        let l = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build();
        l.set_markup(&text);
        let b = gtk::Button::builder().child(&l).css_classes(["flat", "chip"]).build();
        if o.all_day {
            b.add_css_class("allday-chip");
        }
        b.set_tooltip_text(Some(&describe(o)));
        let (w, o2) = (Rc::downgrade(self), o.clone());
        b.connect_clicked(move |b| {
            if let Some(me) = w.upgrade() {
                me.open(&o2, b.upcast_ref(), gtk::gdk::Rectangle::new(0, 0, b.width(), b.height()));
            }
        });
        if !self.readonly(o.calendar) {
            let key = format!("{}#{}", o.url, o.start.instant.as_second());
            self.chips.borrow_mut().insert(key.clone(), o.clone());
            let src = gtk::DragSource::new();
            src.set_actions(gtk::gdk::DragAction::MOVE);
            src.connect_prepare(move |_, _, _| Some(gtk::gdk::ContentProvider::for_value(&format!("thurn-event:{key}").to_value())));
            b.add_controller(src);
        }
        let menu = gtk::GestureClick::new();
        menu.set_button(3);
        let (w, o2, b2) = (Rc::downgrade(self), o.clone(), b.clone());
        menu.connect_pressed(move |_, _, x, y| {
            if let Some(me) = w.upgrade() {
                me.event_menu(&o2, b2.upcast_ref(), x, y);
            }
        });
        b.add_controller(menu);
        b
    }

    /// A day (month cell, all-day column) takes dropped events: moved there.
    fn drop_day(self: &Rc<Self>, w: &impl IsA<gtk::Widget>, day: Date) {
        let t = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
        let me = Rc::downgrade(self);
        t.connect_drop(move |_, v, _, _| {
            let (Some(me), Ok(text)) = (me.upgrade(), v.get::<String>()) else { return false };
            let Some(key) = text.strip_prefix("thurn-event:") else { return false };
            let Some(o) = me.chips.borrow().get(key).cloned() else { return false };
            let delta = day - o.start.date();
            if delta.is_zero() {
                return false;
            }
            let zone = o.tzid.as_deref().map(cal::zone).unwrap_or(o.start.zone);
            let shifted = |t: CalendarTime| cal::at_local(zone, t.in_zone(zone).datetime() + delta);
            let (Some(s), Some(e)) = (shifted(o.start), shifted(o.end)) else {
                return false;
            };
            glib::idle_add_local_once(move || me.reschedule(&o, s, e));
            true
        });
        w.add_controller(t);
    }

    fn event_menu(self: &Rc<Self>, o: &Occurrence, at: &gtk::Widget, x: f64, y: f64) {
        let ro = self.readonly(o.calendar);
        let mut items: Vec<(&str, MenuAction)> = vec![];
        let o1 = o.clone();
        items.push(("Copy", Box::new(move |me| *me.copied.borrow_mut() = Some(o1.clone()))));
        if !ro {
            let o2 = o.clone();
            items.push(("Duplicate", Box::new(move |me| me.paste_at(&o2, o2.start))));
            let (o3, at2) = (o.clone(), at.clone());
            items.push(("Open…", Box::new(move |me| me.open(&o3, &at2, gtk::gdk::Rectangle::new(0, 0, 1, 1)))));
        }
        self.menu(at, x, y, items);
    }

    fn slot_menu(self: &Rc<Self>, at: &gtk::Widget, x: f64, y: f64, when: DateTime) {
        let mut items: Vec<(&str, MenuAction)> = vec![];
        let (at2, rect) = (at.clone(), gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
        items.push(("New Event", Box::new(move |me| me.new_event(when, when + me.default_len(), false, &at2, rect))));
        if let Some(c) = self.copied.borrow().clone() {
            items.push(("Paste", Box::new(move |me| {
                if let Some(at) = cal::at_local(me.tz.get(), when) { me.paste_at(&c, at); }
            })));
        }
        self.menu(at, x, y, items);
    }

    fn menu(self: &Rc<Self>, at: &gtk::Widget, x: f64, y: f64, items: Vec<(&str, MenuAction)>) {
        let pop = gtk::Popover::new();
        pop.set_has_arrow(false);
        let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for (label, f) in items {
            let x = gtk::Button::with_label(label);
            x.add_css_class("flat");
            if let Some(l) = x.child().and_downcast::<gtk::Label>() {
                l.set_xalign(0.0);
            }
            let (w, p2) = (Rc::downgrade(self), pop.clone());
            x.connect_clicked(move |_| {
                p2.popdown();
                if let Some(me) = w.upgrade() {
                    f(&me);
                }
            });
            b.append(&x);
        }
        pop.set_child(Some(&b));
        let (at, rect) = anchor(at, gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
        pop.set_parent(&at);
        pop.set_pointing_to(Some(&rect));
        self.track(&pop);
        pop.connect_closed(|p| {
            let p = p.clone();
            glib::idle_add_local_once(move || p.unparent());
        });
        pop.popup();
    }

    /// A copy of an event at another time (timed: that time; all-day: that day).
    fn paste_at(self: &Rc<Self>, o: &Occurrence, at: CalendarTime) {
        let Some(g) = self.gui() else { return };
        let calendar = match self.calendar(o.calendar).filter(|c| !c.readonly) {
            Some(c) => c,
            None => match self.cals.borrow().iter().find(|c| !c.readonly).cloned() {
                Some(c) => c,
                None => return,
            },
        };
        let Ok(acct) = g.cfg().pim_account(&calendar.account) else { return };
        let tzv = o.tzid.as_deref().map(cal::zone).unwrap_or(self.tz.get());
        let len = o.end - o.start;
        let (start, end) = if o.all_day {
            let d = at.date();
            let days = last_day(o.end) - o.start.date();
            (d.to_datetime(Time::MIN), (d + days).to_datetime(Time::MIN))
        } else {
            (at.in_zone(tzv).datetime(), (at + len).in_zone(tzv).datetime())
        };
        let edit = Edit {
            summary: o.summary.clone(),
            location: o.location.clone(),
            description: o.description.clone(),
            all_day: o.all_day,
            start,
            end,
            repeat: Repeat::Never,
            tz: o.tzid.clone().or_else(|| self.tz_name()),
            alert: o.alert.map(Alert::Before).unwrap_or(Alert::None),
            url: Some(o.link.clone()),
            busy: Some(o.busy),
            private: Some(o.private),
            ..Default::default()
        };
        let (paths, name) = (g.paths.clone(), o.summary.clone());
        self.run("Copying", move || {
            thurn_core::send::block_on(cal::create(&acct, &paths, &calendar, &edit)).map(|_| format!("Added a copy of {name}")).map_err(|e| format!("{e:#}"))
        });
    }


    fn results(self: &Rc<Self>, q: &str) {
        // Expand matching events into occurrences within ten years of today in either direction.
        let t = self.today();
        let (from, to) = (self.midnight(t - 3653.days()), self.midnight(t + 3653.days()));
        self.load_range(from, to);
        let hidden = self.hidden.borrow().clone();
        let matching: Vec<Object> = self
            .objects
            .borrow()
            .iter()
            .filter(|o| !hidden.contains(&o.calendar))
            .filter(|o| o.ical.children_named("VEVENT").any(|e| ["SUMMARY", "LOCATION", "DESCRIPTION"].iter().any(|k| e.text(k).to_lowercase().contains(q))))
            .cloned()
            .collect();
        let mut occ = cal::occurrences(&matching, from, to);
        // List upcoming matches first, followed by past matches in reverse date order.
        let now = self.midnight(t);
        occ.sort_by_key(|o| if o.end >= now { (0, o.start.instant.as_second()) } else { (1, -o.start.instant.as_second()) });
        occ.truncate(400);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        let mut seen = HashSet::new();
        let mut n = 0;
        for o in occ.iter().filter(|o| [&o.summary, &o.location, &o.description].iter().any(|s| s.to_lowercase().contains(q))) {
            if !seen.insert((o.uid.clone(), o.start.date())) {
                continue;
            }
            n += 1;
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_top(4);
            row.set_margin_bottom(4);
            row.set_margin_start(8);
            let when = gtk::Label::builder().label(o.start.strftime("%a %-d %b %Y").to_string()).width_chars(16).xalign(0.0).css_classes(["dim"]).build();
            let time = gtk::Label::builder().label(if o.all_day { "all-day".into() } else { o.start.strftime(hm()).to_string() }).width_chars(7).xalign(0.0).css_classes(["dim"]).build();
            let title = gtk::Label::builder().xalign(0.0).hexpand(true).build();
            title.set_markup(&format!(
                "<span foreground=\"{}\">●</span> {}{}",
                hex(&self.colour_of(o.calendar)),
                glib::markup_escape_text(&o.summary),
                if o.location.is_empty() { String::new() } else { format!("  <span alpha=\"60%\">{}</span>", glib::markup_escape_text(&o.location)) }
            ));
            row.append(&when);
            row.append(&time);
            row.append(&title);
            let r = gtk::ListBoxRow::new();
            r.set_child(Some(&row));
            let (w, d) = (Rc::downgrade(self), o.start.date());
            let click = gtk::GestureClick::new();
            click.connect_released(move |_, _, _, _| {
                if let Some(me) = w.upgrade() {
                    me.search.set_text("");
                    me.anchor.set(d);
                    me.view.set(View::Day);
                    me.redraw();
                }
            });
            r.add_controller(click);
            list.append(&r);
        }
        if n == 0 {
            self.body.append(&gtk::Label::builder().label("Nothing found.").css_classes(["dim"]).margin_top(20).build());
        } else {
            self.body.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        }
    }


    fn timeline(self: &Rc<Self>, days: Vec<Date>) {
        let first = days[0];
        let after = *days.last().unwrap() + 1.day();
        let occ = self.between(first, after);
        let today = self.today();
        // Match the header gutter and column widths to the time grid.
        let heads = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        heads.append(&gtk::Label::builder().width_request(GUTTER as i32).build());
        let head_days = gtk::Box::builder().homogeneous(true).hexpand(true).build();
        heads.append(&head_days);
        let allday = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        allday.add_css_class("allday");
        allday.append(&gtk::Label::builder().label("all-day").width_request(GUTTER as i32).xalign(1.0).margin_end(6).css_classes(["dim", "caption"]).build());
        let allday_days = gtk::Box::builder().homogeneous(true).hexpand(true).build();
        allday.append(&allday_days);
        for d in &days {
            let l = gtk::Label::builder().hexpand(true).build();
            let wd = d.strftime("%a").to_string();
            l.set_markup(&if *d == today {
                format!("{wd} <span background=\"#e5484d\" foreground=\"white\"><b> {} </b></span>", d.day())
            } else {
                format!("{wd} <b>{}</b>", d.day())
            });
            head_days.append(&l);
            let col = gtk::Box::new(gtk::Orientation::Vertical, 1);
            col.set_hexpand(true);
            col.set_size_request(-1, 20);
            for o in occ.iter().filter(|o| o.all_day && o.start.date() <= *d && o.end > self.midnight(*d)) {
                col.append(&self.chip(o));
            }
            self.drop_day(&col, *d);
            allday_days.append(&col);
        }
        self.body.append(&heads);
        self.body.append(&allday);
        self.body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        *self.days.borrow_mut() = days.clone();
        let area = gtk::DrawingArea::builder().content_height((24.0 * HOUR) as i32).hexpand(true).build();
        let timed: Vec<Occurrence> = occ.into_iter().filter(|o| !o.all_day).collect();
        let me = Rc::downgrade(self);
        area.set_draw_func(move |area, cr, w, _h| {
            let Some(me) = me.upgrade() else { return };
            me.draw_timeline(area, cr, w as f64, &timed);
        });
        let drag = gtk::GestureDrag::new();
        let me = Rc::downgrade(self);
        drag.connect_drag_begin(move |_, x, y| {
            if let Some(me) = me.upgrade() {
                me.drag_begin(x, y);
            }
        });
        let me = Rc::downgrade(self);
        drag.connect_drag_update(move |g, dx, dy| {
            if let (Some(me), Some((x, y))) = (me.upgrade(), g.start_point()) {
                me.drag_update(x, y, dx, dy);
            }
        });
        let me = Rc::downgrade(self);
        drag.connect_drag_end(move |g, dx, dy| {
            if let (Some(me), Some((x, y))) = (me.upgrade(), g.start_point()) {
                me.drag_end(x, y, dx, dy);
            }
        });
        area.add_controller(drag);
        let dbl = gtk::GestureClick::new();
        let me = Rc::downgrade(self);
        dbl.connect_pressed(move |_, n, x, y| {
            let Some(me) = me.upgrade() else { return };
            if n == 2 && me.hit(x, y).is_none() && x > GUTTER {
                let (day, mins) = me.slot(x, y);
                let d = me.days.borrow()[day];
                let at = d.to_datetime(Time::MIN) + SignedDuration::from_mins(mins / 30 * 30);
                let Some(a) = me.area.borrow().clone() else { return };
                me.new_event(at, at + me.default_len(), false, a.upcast_ref(), gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
            }
        });
        area.add_controller(dbl);
        let menu = gtk::GestureClick::new();
        menu.set_button(3);
        let me = Rc::downgrade(self);
        menu.connect_pressed(move |_, _, x, y| {
            let Some(me) = me.upgrade() else { return };
            let Some(a) = me.area.borrow().clone() else { return };
            match me.hit(x, y) {
                Some((_, o)) => me.event_menu(&o, a.upcast_ref(), x, y),
                None if x > GUTTER => {
                    let (day, mins) = me.slot(x, y);
                    let d = me.days.borrow()[day];
                    me.slot_menu(a.upcast_ref(), x, y, d.to_datetime(Time::MIN) + SignedDuration::from_mins(mins / 30 * 30));
                }
                None => {}
            }
        });
        area.add_controller(menu);
        let motion = gtk::EventControllerMotion::new();
        let me = Rc::downgrade(self);
        motion.connect_motion(move |m, x, y| {
            let Some(me) = me.upgrade() else { return };
            let cursor = match me.hit(x, y) {
                Some((r, o)) if !me.readonly(o.calendar) && y > r.1 + r.3 - 6.0 => "ns-resize",
                Some(_) => "default",
                None => "crosshair",
            };
            if let Some(w) = m.widget() {
                w.set_cursor_from_name(Some(cursor));
            }
        });
        area.add_controller(motion);
        *self.area.borrow_mut() = Some(area.clone());
        let scroll = gtk::ScrolledWindow::builder().child(&area).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
        no_scroll_to_focus(&scroll);
        self.body.append(&scroll);
        // Wait for layout before scrolling to working hours so the range is known.
        let adj = scroll.vadjustment();
        let start_hour = self.prefs.borrow().day_start.unwrap_or(8) as f64;
        area.add_tick_callback(move |_, _| {
            if adj.upper() > adj.page_size() && adj.page_size() > 0.0 {
                adj.set_value((start_hour - 0.5).max(0.0) * HOUR);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    fn readonly(&self, calendar: i64) -> bool {
        self.calendar(calendar).is_none_or(|c| c.readonly)
    }

    fn hit(&self, x: f64, y: f64) -> Option<((f64, f64, f64, f64), Occurrence)> {
        self.hits.borrow().iter().rev().find(|((rx, ry, rw, rh), _)| x >= *rx && x < rx + rw && y >= *ry && y < ry + rh).cloned()
    }

    /// Which day column and minute of the day (snapped) a point is.
    fn slot(&self, x: f64, y: f64) -> (usize, i64) {
        let n = self.days.borrow().len().max(1);
        let w = self.area.borrow().as_ref().map(|a| a.width() as f64).unwrap_or(800.0);
        let colw = (w - GUTTER) / n as f64;
        let day = (((x - GUTTER) / colw).floor().max(0.0) as usize).min(n - 1);
        let mins = ((y / HOUR * 60.0) as i64).clamp(0, 24 * 60 - SNAP);
        (day, mins / SNAP * SNAP)
    }

    fn drag_begin(&self, x: f64, y: f64) {
        self.ghost.set(None);
        *self.drag.borrow_mut() = match self.hit(x, y) {
            Some((_, o)) if self.readonly(o.calendar) => None,
            Some((r, o)) if y > r.1 + r.3 - 6.0 => Some(Drag::Resize { occ: o }),
            Some((_, o)) => {
                let (_, at) = self.slot(x, y);
                let start = wall_minutes(o.start, o.start.date());
                Some(Drag::Move { occ: o, grab: at - start })
            }
            None if x > GUTTER => {
                let (day, at) = self.slot(x, y);
                Some(Drag::Create { day, at })
            }
            None => None,
        };
    }

    fn drag_update(&self, x: f64, y: f64, dx: f64, dy: f64) {
        if dx.abs() < 4.0 && dy.abs() < 4.0 {
            return;
        }
        let Some(d) = self.drag.borrow().clone() else { return };
        let (day, at) = self.slot(x + dx, y + dy);
        let days = self.days.borrow().clone();
        let g = match d {
            Drag::Move { occ, grab } => {
                let len = occ.end.datetime().duration_since(occ.start.datetime()).as_mins().max(SNAP);
                let start = ((at - grab).clamp(0, 24 * 60 - SNAP)) / SNAP * SNAP;
                Ghost { day, start, end: start + len }
            }
            Drag::Resize { occ } => {
                let d0 = occ.start.date();
                let col = days.iter().position(|x| *x == d0).unwrap_or(0);
                let start = wall_minutes(occ.start, d0);
                Ghost { day: col, start, end: (at + SNAP).max(start + SNAP) }
            }
            Drag::Create { day: d0, at: a0 } => {
                let (s, e) = if at >= a0 { (a0, at + SNAP) } else { (at, a0 + SNAP) };
                Ghost { day: d0, start: s, end: e }
            }
        };
        self.ghost.set(Some(g));
        if let Some(a) = self.area.borrow().as_ref() {
            a.queue_draw();
        }
    }

    fn drag_end(self: &Rc<Self>, x: f64, y: f64, dx: f64, dy: f64) {
        let drag = self.drag.borrow_mut().take();
        let ghost = self.ghost.take();
        let Some(area) = self.area.borrow().clone() else { return };
        area.queue_draw();
        if dx.abs() < 4.0 && dy.abs() < 4.0 {
            if let Some(((rx, ry, rw, rh), o)) = self.hit(x, y) {
                self.open(&o, area.upcast_ref(), gtk::gdk::Rectangle::new(rx as i32, ry as i32, rw as i32, rh as i32));
            }
            return;
        }
        let (Some(drag), Some(g)) = (drag, ghost) else { return };
        let day = self.days.borrow()[g.day];
        let tz = self.tz.get();
        let at = |m: i64| cal::at_local(tz, day.to_datetime(Time::MIN) + SignedDuration::from_mins(m));
        let rect = {
            let colw = (area.width() as f64 - GUTTER) / self.days.borrow().len() as f64;
            gtk::gdk::Rectangle::new((GUTTER + g.day as f64 * colw) as i32, (g.start as f64 / 60.0 * HOUR) as i32, colw as i32, ((g.end - g.start) as f64 / 60.0 * HOUR) as i32)
        };
        match drag {
            Drag::Create { .. } => {
                let s = day.to_datetime(Time::MIN) + SignedDuration::from_mins(g.start);
                let e = day.to_datetime(Time::MIN) + SignedDuration::from_mins(g.end.max(g.start + 30));
                self.new_event(s, e, false, area.upcast_ref(), rect);
            }
            Drag::Move { occ, .. } => {
                if let (Some(start), Some(end)) = (at(g.start), at(g.end)) {
                    self.reschedule(&occ, start, end);
                }
            }
            Drag::Resize { occ } => {
                if let Some(end) = at(g.end) {
                    self.reschedule(&occ, occ.start, end);
                }
            }
        }
    }

    /// Ask which recurrence slots to update before committing a drag.
    fn reschedule(self: &Rc<Self>, occ: &Occurrence, start: CalendarTime, end: CalendarTime) {
        if start == occ.start && end == occ.end {
            return;
        }
        let Some((obj, calendar, acct)) = self.target(occ) else { return };
        let Some(g) = self.gui() else { return };
        let paths = g.paths.clone();
        // Preserve the event's zone when translating the drop position into a time.
        let ez = occ.tzid.clone();
        let tzv = ez.as_deref().map(cal::zone).unwrap_or(self.tz.get());
        let (s_n, e_n) = if occ.all_day {
            (start.date().to_datetime(Time::MIN), last_day(end).max(start.date()).to_datetime(Time::MIN))
        } else {
            (start.in_zone(tzv).datetime(), end.in_zone(tzv).datetime())
        };
        let edit = Edit {
            summary: occ.summary.clone(),
            location: occ.location.clone(),
            description: occ.description.clone(),
            all_day: occ.all_day,
            start: s_n,
            end: e_n,
            repeat: Repeat::Keep,
            tz: ez.or_else(|| self.tz_name()),
            ..Default::default()
        };
        let name = occ.summary.clone();
        if !occ.recurring {
            let uid = occ.uid.clone();
            self.run("Saving", move || {
                thurn_core::send::block_on(cal::update(&acct, &paths, &calendar, &obj, &uid, &edit)).map(|_| format!("Moved {name}")).map_err(|e| format!("{e:#}"))
            });
            return;
        }
        let ask = gtk::AlertDialog::builder()
            .message(format!("{name} repeats."))
            .detail("Change only this time, this and the following times, or every time?")
            .buttons(["Cancel", "Only This Event", "This and Following", "All Events"])
            .cancel_button(0)
            .default_button(1)
            .build();
        let (w, occ2) = (Rc::downgrade(self), occ.clone());
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let Some(me) = w.upgrade() else { return };
            match r {
                Ok(1) => me.run("Saving", move || {
                    thurn_core::send::block_on(cal::update_one(&acct, &paths, &calendar, &obj, &occ2, &edit)).map(|_| format!("Moved {name} (this time)")).map_err(|e| format!("{e:#}"))
                }),
                Ok(2) => me.run("Saving", move || {
                    thurn_core::send::block_on(cal::update_following(&acct, &paths, &calendar, &obj, &occ2, &edit)).map(|_| format!("Moved {name} (from this time on)")).map_err(|e| format!("{e:#}"))
                }),
                Ok(3) => {
                    let wall = |t: CalendarTime| t.in_zone(tzv).datetime();
                    let delta = wall(start).duration_since(wall(occ2.start));
                    let duration = wall(end).duration_since(wall(start));
                    let len = (duration != wall(occ2.end).duration_since(wall(occ2.start))).then_some(duration);
                    let uid = occ2.uid.clone();
                    me.run("Saving", move || {
                        thurn_core::send::block_on(cal::shift_series(&acct, &paths, &calendar, &obj, &uid, delta, len)).map(|_| format!("Moved {name} (every time)")).map_err(|e| format!("{e:#}"))
                    })
                }
                _ => me.redraw(),
            }
        });
    }

    /// The zone name of the view (for new events), if a named one.
    fn tz_name(&self) -> Option<String> {
        let z = self.tz.get();
        if z.is_local() { cal::local_zone().map(|z| z.name().to_string()) } else { Some(z.name().to_string()) }
    }

    /// Only return writable events that still exist in the cache.
    fn target(&self, occ: &Occurrence) -> Option<(Object, Calendar, thurn_core::config::Account)> {
        let g = self.gui()?;
        let obj = self.objects.borrow().iter().find(|x| x.calendar == occ.calendar && x.url == occ.url).cloned()?;
        let c = self.calendar(occ.calendar)?;
        if c.readonly {
            return None;
        }
        let acct = g.cfg().pim_account(&c.account).ok()?;
        Some((obj, c, acct))
    }

    fn draw_timeline(&self, area: &gtk::DrawingArea, cr: &gtk::cairo::Context, width: f64, timed: &[Occurrence]) {
        let days = self.days.borrow().clone();
        let fg = area.color();
        let (r, g, b) = (fg.red() as f64, fg.green() as f64, fg.blue() as f64);
        let colw = (width - GUTTER) / days.len() as f64;
        for (i, d) in days.iter().enumerate() {
            if days.len() > 1 && d.weekday().to_monday_one_offset() >= 6 {
                cr.set_source_rgba(r, g, b, 0.035);
                cr.rectangle(GUTTER + i as f64 * colw, 0.0, colw, 24.0 * HOUR);
                let _ = cr.fill();
            }
        }
        let (ws, we) = (self.prefs.borrow().day_start.unwrap_or(8).min(23) as f64, self.prefs.borrow().day_end.unwrap_or(18).min(24) as f64);
        cr.set_source_rgba(r, g, b, 0.05);
        cr.rectangle(GUTTER, 0.0, width - GUTTER, ws * HOUR);
        cr.rectangle(GUTTER, we * HOUR, width - GUTTER, (24.0 - we) * HOUR);
        let _ = cr.fill();
        cr.set_line_width(1.0);
        for h in 0..24 {
            let y = h as f64 * HOUR + 0.5;
            cr.set_source_rgba(r, g, b, 0.13);
            cr.move_to(GUTTER, y);
            cr.line_to(width, y);
            let _ = cr.stroke();
            cr.set_source_rgba(r, g, b, 0.05);
            cr.move_to(GUTTER, y + HOUR / 2.0);
            cr.line_to(width, y + HOUR / 2.0);
            let _ = cr.stroke();
            if h > 0 {
                cr.set_source_rgba(r, g, b, 0.55);
                let layout = area.create_pango_layout(None);
                let label = if TWELVE.with(Cell::get) {
                    Time::new(h as i8, 0, 0, 0).ok().map(|t| t.strftime("%-I %p").to_string()).unwrap_or_default()
                } else {
                    format!("{h:02}:00")
                };
                layout.set_markup(&format!("<small>{label}</small>"));
                let (_, lh) = layout.pixel_size();
                cr.move_to(6.0, y - lh as f64 / 2.0);
                pangocairo::functions::show_layout(cr, &layout);
            }
        }
        for i in 0..=days.len() {
            let x = GUTTER + i as f64 * colw + 0.5;
            cr.set_source_rgba(r, g, b, 0.13);
            cr.move_to(x, 0.0);
            cr.line_to(x, 24.0 * HOUR);
            let _ = cr.stroke();
        }
        let mut hits = vec![];
        for (i, d) in days.iter().enumerate() {
            let day0 = self.midnight(*d);
            let day1 = self.midnight(*d + 1.day());
            // Use separate lanes for overlapping events on the same day.
            let parts: Vec<&Occurrence> = timed.iter().filter(|o| o.start < day1 && (o.end > day0 || o.start >= day0)).collect();
            let spans: Vec<(i64, i64)> = parts.iter().map(|o| (wall_minutes(o.start.max(day0), *d), wall_minutes(o.end.min(day1), *d))).collect();
            for (k, start, end, lane, lanes) in day_layout(&spans) {
                let o = parts[k];
                let (y0, y1) = (start as f64 / 60.0 * HOUR, end as f64 / 60.0 * HOUR);
                let lw = colw / lanes as f64;
                let x = GUTTER + i as f64 * colw + lane as f64 * lw + 1.5;
                let (y, w, h) = (y0 + 1.0, lw - 3.0, y1 - y0 - 2.0);
                let c = self.colour_of(o.calendar);
                let dim = if self.drag_is(o) { 0.35 } else { 1.0 };
                rounded(cr, x, y, w, h, 4.0);
                cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 0.25 * dim);
                let _ = cr.fill();
                cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 0.95 * dim);
                cr.rectangle(x, y, 3.0, h);
                let _ = cr.fill();
                let _ = cr.save();
                cr.rectangle(x + 5.0, y, w - 7.0, h);
                cr.clip();
                cr.set_source_rgba(r, g, b, 0.95 * dim);
                let layout = area.create_pango_layout(None);
                let title = glib::markup_escape_text(&o.summary);
                if h < 30.0 {
                    layout.set_markup(&format!("<small><b>{title}</b> {}</small>", o.start.strftime(hm())));
                } else {
                    let line3 = if o.location.is_empty() { String::new() } else { format!("\n<small>{}</small>", glib::markup_escape_text(&o.location)) };
                    layout.set_markup(&format!("<small><b>{title}</b></small>\n<small>{}</small>{line3}", o.start.strftime(hm())));
                }
                layout.set_width(((w - 9.0) * gtk::pango::SCALE as f64) as i32);
                layout.set_wrap(gtk::pango::WrapMode::WordChar);
                cr.move_to(x + 7.0, y + 2.0);
                pangocairo::functions::show_layout(cr, &layout);
                let _ = cr.restore();
                hits.push(((x, y, w, h), o.clone()));
            }
        }
        *self.hits.borrow_mut() = hits;
        if let Some(gh) = self.ghost.get() {
            let x = GUTTER + gh.day as f64 * colw + 1.5;
            let y = gh.start as f64 / 60.0 * HOUR + 1.0;
            let h = ((gh.end - gh.start) as f64 / 60.0 * HOUR - 2.0).max(10.0);
            let c = match self.drag.borrow().as_ref() {
                Some(Drag::Move { occ, .. }) | Some(Drag::Resize { occ }) => self.colour_of(occ.calendar),
                _ => self.cals.borrow().iter().enumerate().find(|(_, c)| !c.readonly).map(|(i, c)| rgba_of(c, i)).unwrap_or(gtk::gdk::RGBA::BLUE),
            };
            rounded(cr, x, y, colw - 3.0, h, 4.0);
            cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 0.45);
            let _ = cr.fill_preserve();
            cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 1.0);
            cr.set_line_width(1.5);
            let _ = cr.stroke();
            cr.set_source_rgba(r, g, b, 1.0);
            let layout = area.create_pango_layout(None);
            let hm = |m: i64| format!("{:02}:{:02}", m / 60, m % 60);
            layout.set_markup(&format!("<small><b>{} – {}</b></small>", hm(gh.start), hm(gh.end.min(24 * 60))));
            cr.move_to(x + 7.0, y + 2.0);
            pangocairo::functions::show_layout(cr, &layout);
        }
        let now = self.tz.get().now();
        if let Some(i) = days.iter().position(|d| *d == now.date()) {
            let time = now.datetime();
            let y = (time.hour() as f64 + time.minute() as f64 / 60.0) * HOUR;
            cr.set_source_rgba(0.9, 0.28, 0.3, 1.0);
            cr.set_line_width(1.5);
            cr.move_to(GUTTER, y);
            cr.line_to(width, y);
            let _ = cr.stroke();
            cr.arc(GUTTER + i as f64 * colw, y, 4.0, 0.0, 2.0 * std::f64::consts::PI);
            let _ = cr.fill();
            let layout = area.create_pango_layout(None);
            layout.set_markup(&format!("<small><b>{}</b></small>", now.strftime(hm())));
            let (_, lh) = layout.pixel_size();
            cr.move_to(6.0, y - lh as f64 / 2.0);
            pangocairo::functions::show_layout(cr, &layout);
        }
    }

    fn drag_is(&self, o: &Occurrence) -> bool {
        self.ghost.get().is_some()
            && matches!(self.drag.borrow().as_ref(), Some(Drag::Move { occ, .. }) | Some(Drag::Resize { occ }) if occ.url == o.url && occ.start == o.start)
    }

    fn step(self: &Rc<Self>, dir: i64) {
        let a = self.anchor.get();
        self.anchor.set(match self.view.get() {
            View::Day => a + dir.days(),
            View::Week => a + dir.weeks(),
            View::Month => a.first_of_month() + dir.months(),
            View::Year => a.first_of_year() + dir.years(),
        });
        self.redraw();
    }

    /// (Screenshots) a view, a day, a zone, a search, an open event.
    pub fn shot_setup(self: &Rc<Self>, view: &str, date: Option<Date>) {
        if let Some(d) = date {
            self.anchor.set(d);
        }
        self.view.set(match view {
            "day" => View::Day,
            "month" => View::Month,
            "year" => View::Year,
            _ => View::Week,
        });
        if let Ok(q) = std::env::var("THURN_SHOT_SEARCH") {
            self.search.set_text(&q);
        }
        if let Ok(z) = std::env::var("THURN_SHOT_TZ") {
            self.tz.set(cal::zone(&z));
        }
        self.redraw();
        if let Ok(v) = std::env::var("THURN_SHOT_NEWEVENT") {
            self.new_event_now();
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
                let Some(me) = w.upgrade() else { return };
                let p = &me.editor;
                eprintln!("event editor open: {}", p.is_visible());
                if v == "cancel"
                    && let Some(c) = p.child().and_then(|c| crate::compose::find_button(&c, "Cancel"))
                {
                    c.emit_clicked();
                    let p2 = p.clone();
                    glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || eprintln!("after Cancel, open: {}", p2.is_visible()));
                }
            });
        }
        if std::env::var("THURN_SHOT_PRINT").is_ok() {
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
                if let Some(me) = w.upgrade() {
                    me.print();
                }
            });
        }
        if let Ok(r) = std::env::var("THURN_SHOT_REPEAT") {
            self.repeat_dialog(self.anchor.get(), Some(&r), |_| {});
            glib::timeout_add_local_once(std::time::Duration::from_millis(1500), || {
                for w in gtk::Window::list_toplevels() {
                    if let Ok(w) = w.downcast::<gtk::Window>()
                        && w.title().is_some_and(|t| t == "Custom Repeat")
                    {
                        crate::compose::snapshot(&w, std::path::Path::new("/tmp/tool3.png"));
                    }
                }
            });
        }
        if let Ok(t) = std::env::var("THURN_SHOT_EDIT") {
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(std::time::Duration::from_millis(2000), move || {
                let Some(me) = w.upgrade() else { return };
                let hit = me.hits.borrow().iter().find(|(_, o)| o.summary == t).cloned();
                if let (Some(((x, y, w2, h), o)), Some(a)) = (hit, me.area.borrow().clone()) {
                    me.open(&o, a.upcast_ref(), gtk::gdk::Rectangle::new(x as i32, y as i32, w2 as i32, h as i32));
                }
            });
        }
    }

    /// Runs a server call on a thread, then reloads from the cache.
    fn run(self: &Rc<Self>, what: &str, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
        self.run_job(what, None, job);
    }

    // Only dismiss the editor which submitted this operation, and only on success.
    fn run_edit(self: &Rc<Self>, what: &str, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
        let Some(form) = self.editor.child().filter(|w| w.is_sensitive()) else { return };
        form.set_sensitive(false);
        self.run_job(what, Some(form), job);
    }

    fn current(&self) -> bool {
        self.gui().is_some_and(|g| g.calwin.borrow().as_deref().is_some_and(|w| std::ptr::eq(w,self)))
    }

    fn run_job(self: &Rc<Self>, what: &str, form: Option<gtk::Widget>, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
        if self.busy.replace(true) {
            let what = what.to_owned();
            self.jobs.borrow_mut().push_back(Box::new(move |me| me.run_job(&what, form, job)));
            return;
        }
        if self.current() { self.status.set_text(&format!("{what}…")); }
        let me = Rc::clone(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(job).await.unwrap_or_else(|_| Err("Calendar operation interrupted".into()));
            if let Some(g) = me.gui() {
                g.refresh_invitations();
                match &result {
                    Err(e) => { g.record_activity(e, true); g.set_status(e, true); }
                    Ok(text) if !me.current() => g.set_status(text, false),
                    _ => {}
                }
                if !me.current() && let Some(win) = g.calwin.borrow().clone() { win.reload(); }
            }
            if me.current() {
                if let Some(form) = form {
                    form.set_sensitive(true);
                    if result.is_ok() && me.editor.child().as_ref() == Some(&form) { dismiss_editor(&me.editor); }
                }
                me.reload();
                me.status.set_text(result.as_deref().unwrap_or_default());
                if let Err(e) = result {
                    gtk::AlertDialog::builder().message("The calendar was not changed").detail(&e).build().show(Some(&me.window));
                }
            }
            me.busy.set(false);
            crate::dispatch::wake();
            let next = me.jobs.borrow_mut().pop_front();
            if let Some(next) = next { next(&me); }
        });
    }

    pub fn sync(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        let cfg = g.pim_config();
        if cal::accounts(&cfg).is_empty() && cfg.subscriptions.is_empty() {
            self.reload();
            self.status.set_text("Local calendars are saved on this computer.");
            return;
        }
        g.calendar_sync.request();
        self.status.set_text(if g.connectivity.network.online() { "Syncing…" } else { "Offline · Sync will resume on reconnect" });
    }


    fn new_event(self: &Rc<Self>, start: DateTime, end: DateTime, all_day: bool, at: &gtk::Widget, rect: gtk::gdk::Rectangle) {
        if !self.cals.borrow().iter().any(|c| !c.readonly && c.has_events()) {
            gtk::AlertDialog::builder().message("No calendar to add to").detail("Choose + Calendar and select On this computer, or enable a calendar account.").build().show(Some(&self.window));
            return;
        }
        let alert = self.prefs.borrow().default_alert.map(Alert::Before).unwrap_or(Alert::None);
        let e = Edit { summary: String::new(), location: String::new(), description: String::new(), all_day, start, end, repeat: Repeat::Never, tz: self.tz_name(), alert, busy: Some(true), private: Some(false), url: Some(String::new()), ..Default::default() };
        self.inspector(None, e, at, rect);
    }

    fn open(self: &Rc<Self>, o: &Occurrence, at: &gtk::Widget, rect: gtk::gdk::Rectangle) {
        let Some(obj) = self.objects.borrow().iter().find(|x| x.calendar == o.calendar && x.url == o.url).cloned() else { return };
        // Show the event's own local time alongside the editor's zone selector.
        let tzv = o.tzid.as_deref().map(cal::zone).unwrap_or(self.tz.get());
        let (s, e) = (o.start.in_zone(tzv), o.end.in_zone(tzv));
        let end = if o.all_day { last_day(e).to_datetime(Time::MIN) } else { e.datetime() };
        let edit = Edit {
            summary: o.summary.clone(),
            location: o.location.clone(),
            description: o.description.clone(),
            all_day: o.all_day,
            start: s.datetime(),
            end,
            repeat: if o.recurring && o.rrule.is_none() { Repeat::Keep } else { Repeat::of(o.rrule.as_deref()) },
            tz: o.tzid.clone().or_else(|| self.tz_name()),
            alert: o.alert.map(Alert::Before).unwrap_or(Alert::None),
            url: Some(o.link.clone()),
            busy: Some(o.busy),
            private: Some(o.private),
            ..Default::default()
        };
        self.inspector(Some((obj, o.clone())), edit, at, rect);
    }

    fn exchange_file_rows(self: &Rc<Self>, list: &gtk::Box, account: &str, event: &str, files: &[EventAttachment]) {
        while let Some(child) = list.first_child() { list.remove(&child); }
        if files.is_empty() { list.append(&gtk::Label::new(Some("No attachments"))); }
        for file in files {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let name = file.filename();
            let label = gtk::Label::builder().label(&name).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).xalign(0.0).hexpand(true).build();
            if let Some(size) = file.size { label.set_tooltip_text(Some(&format!("{size} bytes"))); }
            row.append(&label);
            list.append(&row);
            if !file.is_file() { continue; }
            for (caption, save) in [("Open", false), ("Save As…", true)] {
                if !save && thurn_core::attachments::save_only(&name, file.content_type.as_deref().unwrap_or("")) {
                    row.append(&gtk::Label::new(Some("Save only")));
                    continue;
                }
                let button = gtk::Button::with_label(caption);
                let (win, weak_row) = (Rc::downgrade(self), row.downgrade());
                let (account, event, file) = (account.to_owned(), event.to_owned(), file.clone());
                button.connect_clicked(move |_| {
                    let (Some(win), Some(row)) = (win.upgrade(), weak_row.upgrade()) else { return };
                    let (account, event, file) = (account.clone(), event.clone(), file.clone());
                    row.set_sensitive(false);
                    glib::spawn_future_local(async move {
                        win.access_exchange_file(&account, event, file, save).await;
                        row.set_sensitive(true);
                    });
                });
                row.append(&button);
            }
        }
    }

    async fn access_exchange_file(&self, account: &str, event: String, file: EventAttachment, save: bool) {
        let Some(g) = self.gui() else { return };
        let name = file.filename();
        let destination = if save {
            let dialog = gtk::FileDialog::builder().title("Save Attachment").initial_name(&name).modal(true).build();
            dialog.set_initial_folder(Some(&gio::File::for_path(thurn_core::attachments::download_dir())));
            let Ok(dest) = dialog.save_future(Some(&self.window)).await else { return };
            let Some(path) = dest.path() else {
                self.status.set_text("Choose a local destination for this file.");
                return;
            };
            Some(path)
        } else { None };
        let (cfg, paths) = (g.pim_config(), g.paths.clone());
        let (probe, home) = (cfg.clone(), paths.clone());
        let check = gio::spawn_blocking(move ||
            probe.filters.virus != thurn_core::config::ClamMode::Off &&
            !thurn_core::filters::Filters::detect(&probe, &home).has_scanner()).await;
        if !self.current() {
            return match check {
                Ok(true) => g.set_status("Attachment cancelled. ClamAV is unavailable.", true),
                Ok(false) => g.set_status("Attachment cancelled. Calendar closed.", false),
                Err(_) => g.set_status("Scanner check interrupted", true),
            };
        }
        let Ok(confirmed_unscanned) = check else { return self.status.set_text("Scanner check interrupted") };
        if g.cfg().filters.virus != cfg.filters.virus { return; }
        if confirmed_unscanned && !crate::extra::confirm_unscanned(self.window.upcast_ref(), &name, if save { "Save" } else { "Open" }).await {
            return;
        }
        if !self.current() || g.cfg().filters.virus != cfg.filters.virus { return; }
        let account = account.to_owned();
        self.status.set_text(&format!("Downloading {name}…"));
        let result = gio::spawn_blocking(move || {
            let acct = cfg.pim_account(&account)?;
            thurn_core::send::block_on(graph_calendar::fetch_file(&acct, &cfg, &paths, &event, &file, destination.as_deref(), confirmed_unscanned))
        }).await;
        let (text, error) = match result {
            Ok(Ok(Some(warning))) => (warning.to_string(), true),
            Ok(Ok(None)) => (format!("{} {name}", if save { "Saved" } else { "Opened" }), false),
            Ok(Err(e)) => {
                if self.current() {
                    gtk::AlertDialog::builder().message("Could not access the attachment").detail(format!("{e:#}")).build().show(Some(&self.window));
                }
                (format!("{name}: {e:#}"), true)
            }
            Err(_) => ("Attachment download interrupted".to_owned(), true),
        };
        if self.current() { self.status.set_text(&text); }
        else { g.set_status(&text, error); }
    }

    fn exchange_attachment_list(self: &Rc<Self>, list: &gtk::Box, account: String, occ: &Occurrence) {
        let event = occ.exchange_event_id.clone();
        if let Some(files) = &occ.exchange_attachments {
            self.exchange_file_rows(list, &account, &event, files);
            return;
        }
        // Older caches contain names only. Resolve their IDs on demand without a calendar resync.
        list.append(&gtk::Label::builder().label(&occ.exchange_files).wrap(true).xalign(0.0).build());
        let load = gtk::Button::with_label("Load attachments");
        let (win, weak_list) = (Rc::downgrade(self), list.downgrade());
        load.connect_clicked(move |button| {
            let (Some(win), Some(list)) = (win.upgrade(), weak_list.upgrade()) else { return };
            let Some(g) = win.gui() else { return };
            let (cfg, paths) = (g.pim_config(), g.paths.clone());
            let (account, event, button) = (account.clone(), event.clone(), button.clone());
            button.set_sensitive(false);
            glib::spawn_future_local(async move {
                let (owner, id) = (account.clone(), event.clone());
                let result = gio::spawn_blocking(move || {
                    let acct = cfg.pim_account(&owner)?;
                    thurn_core::send::block_on(graph_calendar::event_attachments(&acct, &paths, &id))
                }).await;
                match result {
                    Ok(Ok(files)) => win.exchange_file_rows(&list, &account, &event, &files),
                    Ok(Err(e)) => win.status.set_text(&format!("Loading attachments: {e:#}")),
                    Err(_) => win.status.set_text("Attachment listing interrupted"),
                }
                button.set_sensitive(true);
            });
        });
        list.append(&load);
    }

    fn duplicate_notice(self: &Rc<Self>, g: &Gui, panel: &gtk::Box, native: &Object) {
        let Some(cal) = self.calendar(native.calendar).filter(graph_calendar::is_graph) else { return };
        let copies = match graph_calendar::imported_copies(&g.store, native) {
            Ok(copies) => copies,
            Err(e) => {
                self.status.set_text(&format!("Could not check for duplicate invitations: {e}"));
                return;
            }
        };
        for copy in copies {
            let Some(master) = copy.ical.children_named("VEVENT").find(|v| v.get("RECURRENCE-ID").is_none()) else { continue };
            let title = master.text("SUMMARY");
            let series = master.get("RRULE").is_some();
            let note = gtk::Label::builder()
                .label(format!("Showing the Microsoft 365 meeting. Hidden imported copy: {title}"))
                .wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(55).xalign(0.0).build();
            panel.append(&note);
            if cal.readonly || cal.delegated { continue; }
            let remove = gtk::Button::with_label("Remove Imported Copy…");
            remove.set_halign(gtk::Align::Start);
            let (weak, native, cal) = (Rc::downgrade(self), native.clone(), cal.clone());
            remove.connect_clicked(move |_| {
                let Some(me) = weak.upgrade() else { return };
                let Some(g) = me.gui() else { return };
                let Ok(acct) = g.pim_config().pim_account(&cal.account) else { return };
                let detail = if series {
                    "This deletes the entire imported series from Microsoft 365 on all devices. The original meeting and your response stay unchanged."
                } else {
                    "This deletes the imported appointment from Microsoft 365 on all devices. The original meeting and your response stay unchanged."
                };
                let detail = format!("{detail} Exchange may delete newer changes to the copy.");
                let ask = gtk::AlertDialog::builder().message(format!("Remove the imported copy of “{title}”?"))
                    .detail(detail).buttons(["Cancel", "Remove Imported Copy"]).cancel_button(0).default_button(0).build();
                let (weak, paths, cal, native, copy) = (weak.clone(), g.paths.clone(), cal.clone(), native.clone(), copy.clone());
                ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| {
                    let (Ok(1), Some(me)) = (r, weak.upgrade()) else { return };
                    me.run_edit("Removing imported copy", move || {
                        thurn_core::send::block_on(graph_calendar::remove_imported_copy(&acct, &paths, &cal, &native, &copy))
                            .map(|_| "Removed imported copy".to_owned()).map_err(|e| format!("{e:#}"))
                    });
                });
            });
            panel.append(&remove);
        }
    }

    /// An absent event opens the editor in creation mode.
    fn inspector(self: &Rc<Self>, existing: Option<(Object, Occurrence)>, e: Edit, at: &gtk::Widget, rect: gtk::gdk::Rectangle) {
        let Some(g) = self.gui() else { return };
        let readonly = existing.as_ref().is_some_and(|(_, o)| self.readonly(o.calendar));
        let is_new = existing.is_none();
        let panel = &self.editor;
        dismiss_editor(panel);
        let x = at.compute_point(&self.window, &gtk::graphene::Point::new(rect.x() as f32, rect.y() as f32))
            .map(|point| point.x()).unwrap_or_default();
        panel.set_halign(if x < self.window.width() as f32 / 2.0 { gtk::Align::End } else { gtk::Align::Start });
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        b.set_margin_start(10);
        b.set_margin_end(10);
        b.set_margin_top(8);
        b.set_margin_bottom(8);
        b.set_width_request(360);
        let title = gtk::Entry::builder().text(&e.summary).placeholder_text("New Event").css_classes(["title"]).build();
        let location = gtk::Entry::builder().text(&e.location).placeholder_text("Add Location").build();
        b.append(&title);
        b.append(&location);
        b.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        if let Some((obj, _)) = &existing {
            self.duplicate_notice(&g, &b, obj);
        }
        let link_button = |label: &str, uri: &str| {
            let button = gtk::Button::with_label(label);
            button.add_css_class("flat");
            button.add_css_class("link");
            button.set_halign(gtk::Align::Start);
            let (gui, url, caption) = (Rc::downgrade(&g), uri.to_owned(), label.to_owned());
            button.connect_clicked(move |b| {
                if let Some(g) = gui.upgrade() {
                    g.show_link(b.upcast_ref(), &url, &caption, 0.0, f64::from(b.height()));
                }
            });
            button
        };
        if let Some((_, occurrence)) = &existing {
            let extra = gtk::Box::new(gtk::Orientation::Vertical, 3);
            if !occurrence.call_details.is_empty() {
                extra.append(&gtk::Label::builder().label(&occurrence.call_details).selectable(true).wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(55).xalign(0.0).build());
            }
            let mut seen = std::collections::HashSet::new();
            for uri in &occurrence.conference_links {
                let link = thurn_render::links::inspect(0, "", uri);
                if seen.insert(link.target) {
                    if seen.len() == 1 { b.append(&link_button("Join meeting", uri)); }
                    else { extra.append(&link_button("Alternate meeting link", uri)); }
                }
            }
            for l in &occurrence.body_links {
                if !seen.insert(l.target.clone()) { continue; }
                let text = l.text.trim();
                let label = if text.is_empty() || text.contains("://") { l.host.as_str() } else { text };
                extra.append(&link_button(if label.is_empty() { "Link" } else { label }, &l.url));
            }
            if extra.first_child().is_some() {
                b.append(&gtk::Expander::builder().label("Call details and links").child(&extra).build());
            }
        }
        let grid = gtk::Grid::builder().row_spacing(6).column_spacing(8).build();
        let all_day = gtk::CheckButton::new();
        all_day.set_active(e.all_day);
        let (sd, st) = date_time(e.start);
        let (ed, et) = date_time(e.end);
        let start_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        start_row.append(&sd.0);
        start_row.append(&st);
        let end_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        end_row.append(&ed.0);
        end_row.append(&et);
        let (zone_dd, zone_names) = zone_menu(None);
        if let Some(z) = &e.tz
            && let Some(i) = zone_names.iter().position(|n| n == z)
        {
            zone_dd.set_selected(i as u32);
        }
        let repeat = gtk::DropDown::from_strings(&["None", "Every Day", "Every Week", "Every Month", "Every Year", "Custom…"]);
        let rule: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(match &e.repeat {
            Repeat::Custom(r) => Some(r.clone()),
            _ => None,
        }));
        repeat.set_selected(match &e.repeat {
            Repeat::Never => 0,
            Repeat::Daily => 1,
            Repeat::Weekly => 2,
            Repeat::Monthly => 3,
            Repeat::Yearly => 4,
            Repeat::Keep | Repeat::Custom(_) => 5,
        });
        // Use a fixed-height summary so a custom rule cannot resize the popover.
        let rule_l = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(36).css_classes(["dim", "caption"]).build();
        rule_l.set_text(&rule.borrow().as_deref().map(describe_rule).unwrap_or_default());
        {
            let (w, r2, l2, prev, sdc) = (Rc::downgrade(self), rule.clone(), rule_l.clone(), Rc::new(Cell::new(repeat.selected())), sd.1.clone());
            repeat.connect_selected_notify(move |dd| {
                let Some(me) = w.upgrade() else { return };
                if dd.selected() != 5 {
                    prev.set(dd.selected());
                    l2.set_text("");
                    return;
                }
                let d = sdc.date();
                let start = selected_date(&d).unwrap_or_else(|| me.today());
                let (r3, l3, dd2, prev2) = (r2.clone(), l2.clone(), dd.clone(), prev.clone());
                let current = r2.borrow().clone();
                me.repeat_dialog(start, current.as_deref(), move |chosen| match chosen {
                    Some(r) => {
                        l3.set_text(&describe_rule(&r));
                        *r3.borrow_mut() = Some(r);
                        prev2.set(5);
                    }
                    None => {
                        if r3.borrow().is_none() {
                            dd2.set_selected(prev2.get());
                        }
                    }
                });
            });
        }
        let mut alert_opts: Vec<(String, Option<i64>)> = ALERTS.iter().map(|(l, m)| (l.to_string(), *m)).collect();
        if let Alert::Before(m) = e.alert
            && !alert_opts.iter().any(|(_, x)| *x == Some(m))
        {
            alert_opts.push((format!("{m} minutes before"), Some(m)));
        }
        let alert_refs: Vec<&str> = alert_opts.iter().map(|(l, _)| l.as_str()).collect();
        let alert_dd = gtk::DropDown::from_strings(&alert_refs);
        let want = match e.alert {
            Alert::Before(m) => Some(m),
            _ => None,
        };
        alert_dd.set_selected(alert_opts.iter().position(|(_, m)| *m == want).unwrap_or(0) as u32);
        let initial_alert = existing.as_ref().map(|_| alert_dd.selected());
        let show_as = gtk::DropDown::from_strings(&["Busy", "Free"]);
        show_as.set_selected(if e.busy == Some(false) { 1 } else { 0 });
        let private = gtk::CheckButton::with_label("Private");
        private.set_active(e.private == Some(true));
        let flags = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        flags.append(&show_as);
        flags.append(&private);
        let url = gtk::Entry::builder().text(e.url.as_deref().unwrap_or("")).placeholder_text("Add URL").build();
        url.set_tooltip_text(Some("Copy the event URL"));
        let existing_files: Vec<(String, String)> = existing.as_ref().map(|(_, o)| o.attachments.clone()).unwrap_or_default();
        let pending: Rc<RefCell<Vec<NewFile>>> = Rc::default();
        #[cfg(test)]
        LIVE_PENDING.replace(Rc::downgrade(&pending));
        let dropped: Rc<RefCell<Vec<String>>> = Rc::default();
        let files_l = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(24).css_classes(["dim"]).build();
        let show_files = {
            let (l, ex, pe, dr) = (files_l.clone(), existing_files.clone(), pending.clone(), dropped.clone());
            move || {
                let names: Vec<String> = ex.iter().map(|(n, _)| n.clone()).filter(|n| !dr.borrow().contains(n)).chain(pe.borrow().iter().map(|(n, _, _)| n.clone())).collect();
                l.set_text(&if names.is_empty() { "None".to_string() } else { names.join(", ") });
                let links: Vec<String> = ex.iter().filter(|(_, u)| u != "inline").map(|(n, u)| format!("{n}: {u}")).collect();
                l.set_tooltip_text(Some(&if links.is_empty() { names.join("\n") } else { links.join("\n") }));
            }
        };
        show_files();
        let attach_b = gtk::Button::with_label("Attach…");
        let clear_b = gtk::Button::from_icon_name("edit-clear-symbolic");
        clear_b.set_tooltip_text(Some("Remove all attachments"));
        let files_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        files_row.append(&files_l);
        files_row.append(&attach_b);
        files_row.append(&clear_b);
        {
            let (w, pe, sf) = (Rc::downgrade(self), pending.clone(), Rc::new(show_files.clone()));
            attach_b.connect_clicked(move |_| {
                let Some(me) = w.upgrade() else { return };
                let (pe2, sf2) = (pe.clone(), sf.clone());
                gtk::FileDialog::builder().title("Attach to the Event").modal(true).build().open_multiple(Some(&me.window), gio::Cancellable::NONE, move |r| {
                    let Ok(files) = r else { return };
                    for i in 0..files.n_items() {
                        let Some(f) = files.item(i).and_downcast::<gio::File>() else { continue };
                        let Some(path) = f.path() else { continue };
                        let Ok(data) = std::fs::read(&path) else { continue };
                        if data.len() > 5 << 20 {
                            continue;  // Limit attachment size before submitting to calendar servers.
                        }
                        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
                        let (ctype, _) = gio::content_type_guess(Some(&path), Some(&data[..]));
                        let ctype = gio::content_type_get_mime_type(&ctype).map(|m| m.to_string()).unwrap_or_else(|| "application/octet-stream".into());
                        pe2.borrow_mut().push((name, ctype, data));
                    }
                    sf2();
                });
            });
            let (pe, dr, ex, sf) = (pending.clone(), dropped.clone(), existing_files.clone(), Rc::new(show_files));
            clear_b.connect_clicked(move |_| {
                pe.borrow_mut().clear();
                *dr.borrow_mut() = ex.iter().map(|(n, _)| n.clone()).collect();
                sf();
            });
        }
        let which = gtk::DropDown::from_strings(&[]);
        let original = existing.as_ref().map(|(_, o)| o.calendar);
        let picker = Rc::new(EditorCalendars { which: which.clone(), original, ids: RefCell::default() });
        let cals = self.cals.borrow();
        let preferred = original.or_else(|| self.prefs.borrow().default_calendar.as_ref().and_then(|d| cals.iter().find(|c| c.name.eq_ignore_ascii_case(d)).map(|c| c.id)));
        picker.update(&g, &cals, preferred);
        drop(cals);
        *self.editor_calendars.borrow_mut() = Some(picker.clone());
        which.set_tooltip_text(Some("Move the event to another calendar, including all occurrences"));
        let mut rows: Vec<(&str, gtk::Widget)> = vec![("all-day", all_day.clone().upcast()), ("starts", start_row.upcast()), ("ends", end_row.upcast())];
        zone_dd.set_tooltip_text(Some("Time zone for this event"));
        rows.push(("time zone", zone_dd.clone().upcast()));
        rows.push(("repeat", repeat.clone().upcast()));
        rows.push(("", rule_l.clone().upcast()));
        rows.push(("alert", alert_dd.clone().upcast()));
        rows.push(("show as", flags.upcast()));
        rows.push(("calendar", which.clone().upcast()));
        rows.push(("url", url.clone().upcast()));
        if let Some((_, o)) = &existing && !o.exchange_files.is_empty() {
            let files = gtk::Box::new(gtk::Orientation::Vertical, 3);
            let list = gtk::Box::new(gtk::Orientation::Vertical, 3);
            files.append(&list);
            if let Some(cal) = self.calendar(o.calendar).filter(graph_calendar::is_graph)
                && !o.exchange_event_id.is_empty() {
                self.exchange_attachment_list(&list, cal.account, o);
            } else {
                list.append(&gtk::Label::builder().label(&o.exchange_files).wrap(true).selectable(true).xalign(0.0).build());
            }
            if o.outlook_url.starts_with("https://") {
                files.append(&link_button("View attachments in Outlook", &o.outlook_url));
            }
            b.append(&gtk::Label::builder().label("Event attachments").xalign(0.0).build());
            b.append(&files);
        } else {
            rows.push(("files", files_row.upcast()));
        }
        for (i, (l, w)) in rows.iter().enumerate() {
            grid.attach(&gtk::Label::builder().label(*l).xalign(1.0).css_classes(["dim"]).build(), 0, i as i32, 1, 1);
            grid.attach(w, 1, i as i32, 1, 1);
        }
        b.append(&grid);
        let master = existing.as_ref().and_then(|(o, occ)| o.ical.children_named("VEVENT").find(|v| v.text("UID") == occ.uid && v.get("RECURRENCE-ID").is_none()).cloned());
        // A modified occurrence can have responses independent of its series.
        let this_time = existing.as_ref().and_then(|(o, occ)| {
            let k = occ.instance?;
            o.ical.children_named("VEVENT").find(|v| v.text("UID") == occ.uid && v.get("RECURRENCE-ID").and_then(cal::when_of).is_some_and(|w| w == k)).cloned()
        });
        let (organizer, attendees) = this_time.as_ref().or(master.as_ref()).map(invite::people).unwrap_or((None, vec![]));
        let organizer = organizer.or_else(|| master.as_ref().and_then(|m| invite::people(m).0));
        let invited_me = organizer.as_ref().is_some_and(|o| !g.cfg().accounts.iter().any(|a| a.is_me(&o.email)));
        let ids = identities(&g.cfg());
        let people_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let invitees = gtk::Entry::builder().placeholder_text("Add Invitees (addresses, comma separated)").build();
        // Show suggestions in a separate popup to keep the editor's dimensions stable.
        let completion = crate::complete::AddressCompletion::new(&g);
        completion.attach(&invitees);
        let id_labels: Vec<String> = ids.iter().map(|(a, x)| format!("{x} ({})", g.account_label(a))).collect();
        let id_refs: Vec<&str> = id_labels.iter().map(String::as_str).collect();
        let from_dd = gtk::DropDown::from_strings(&id_refs);
        if invited_me && !is_new {
            let o = organizer.clone().unwrap();
            let mine = master.as_ref().and_then(|v| invite::attendee_identity(&g.cfg(), v, &self.calendar(existing.as_ref()?.0.calendar)?.account));
            let my_status = mine.as_ref().and_then(|(_, m)| attendees.iter().find(|p| p.email.eq_ignore_ascii_case(&m.email))).map(|p| p.status()).unwrap_or("no answer yet");
            people_box.append(&gtk::Label::builder().label(format!("Invitation from {}. Your answer: {my_status}.", o.addr())).xalign(0.0).wrap(true).build());
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let say = gtk::Entry::builder().placeholder_text("Comment to the organizer (optional)").build();
            let notify = gtk::CheckButton::with_label("Send a response email to the organizer");
            notify.set_active(true);
            notify.bind_property("active", &say, "sensitive").sync_create().build();
            for (label, ps) in [("Accept", "ACCEPTED"), ("Maybe", "TENTATIVE"), ("Decline", "DECLINED")] {
                let btn = gtk::Button::with_label(label);
                let (w, ex, p3, say2, notify) = (Rc::downgrade(self), existing.clone(), panel.clone(), say.clone(), notify.clone());
                btn.connect_clicked(move |_| {
                    let (Some(me), Some((obj, occ))) = (w.upgrade(), ex.clone()) else { return };
                    let (Some(g), Some(c)) = (me.gui(), me.calendar(obj.calendar)) else { return };
                    let (cfg, paths) = (g.pim_config(), g.paths.clone());
                    let text = notify.is_active().then(|| say2.text().to_string());
                    dismiss_editor(&p3);
                    let (Some(k), true) = (occ.instance, occ.recurring) else {
                        me.run("Answering", move || thurn_core::send::block_on(invite::respond(&cfg, &paths, &obj, &c, ps, text.as_deref())).map_err(|e| format!("{e:#}")));
                        return;
                    };
                    let ask = gtk::AlertDialog::builder()
                        .message(format!("{} repeats.", occ.summary))
                        .detail("Answer for this time only, or for every time?")
                        .buttons(["Cancel", "Only This Event", "All Events"])
                        .cancel_button(0)
                        .default_button(2)
                        .build();
                    let w = Rc::downgrade(&me);
                    ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| {
                        let Some(me) = w.upgrade() else { return };
                        match r {
                            Ok(1) => {
                                let len = occ.end - occ.start;
                                me.run("Answering", move || {
                                    thurn_core::send::block_on(invite::respond_one(&cfg, &paths, &obj, &c, &occ.uid, k, len, ps, text.as_deref())).map_err(|e| format!("{e:#}"))
                                })
                            }
                            Ok(2) => me.run("Answering", move || thurn_core::send::block_on(invite::respond(&cfg, &paths, &obj, &c, ps, text.as_deref())).map_err(|e| format!("{e:#}"))),
                            _ => {}
                        }
                    });
                });
                row.append(&btn);
            }
            let graph_reply = existing.as_ref().is_some_and(|(obj, _)| self.calendar(obj.calendar).is_some_and(|c|
                thurn_core::graph_calendar::is_graph(&c) && thurn_core::graph_calendar::exchange_meeting(obj)));
            row.set_sensitive(mine.is_some() || graph_reply);
            notify.set_sensitive(row.is_sensitive());
            people_box.append(&row);
            people_box.append(&notify);
            people_box.append(&say);
            let more = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let new_time = gtk::Button::with_label("Propose New Time…");
            let pass_on = gtk::Button::with_label("Delegate…");
            pass_on.set_tooltip_text(Some("Delegate the invitation and notify the organizer"));
            more.set_sensitive(mine.is_some() || graph_reply);
            more.append(&new_time);
            more.append(&pass_on);
            people_box.append(&more);
            let (w, ex, p3) = (Rc::downgrade(self), existing.clone(), panel.clone());
            new_time.connect_clicked(move |_| {
                let (Some(me), Some((obj, occ))) = (w.upgrade(), ex.clone()) else { return };
                dismiss_editor(&p3);
                me.propose_dialog(obj, occ);
            });
            let (w, ex, p3) = (Rc::downgrade(self), existing.clone(), panel.clone());
            pass_on.connect_clicked(move |_| {
                let (Some(me), Some((obj, _))) = (w.upgrade(), ex.clone()) else { return };
                dismiss_editor(&p3);
                me.delegate_dialog(obj);
            });
            let from = if graph_reply { "Replies are sent through Microsoft 365.".into() } else { mine.map(|(a, m)| format!("Replies use the invitation address {} ({}).", m.email, g.account_label(&a))).unwrap_or_else(|| "Configure a matching mail identity to reply to this invitation.".into()) };
            people_box.append(&gtk::Label::builder().label(from).xalign(0.0).wrap(true).css_classes(["dim", "caption"]).build());
        } else {
            let org_email = organizer.as_ref().map(|o| o.email.clone()).unwrap_or_default();
            let others: Vec<&invite::Person> = attendees.iter().filter(|p| !p.email.eq_ignore_ascii_case(&org_email)).collect();
            invitees.set_text(&others.iter().map(|p| p.addr().to_string()).collect::<Vec<_>>().join(", "));
            invitees.set_sensitive(!ids.is_empty());
            people_box.append(&invitees);
            if !others.is_empty() {
                let st = others.iter().map(|p| format!("{}: {}", p.name.clone().unwrap_or(p.email.clone()), p.status())).collect::<Vec<_>>().join(" · ");
                people_box.append(&gtk::Label::builder().label(st).xalign(0.0).wrap(true).css_classes(["dim", "caption"]).build());
            }
            // Prefer the organizer identity for outgoing invitations, then the calendar account.
            let cal_account = existing.as_ref().and_then(|(o, _)| self.calendar(o.calendar)).map(|c| c.account).or_else(|| self.cals.borrow().iter().find(|c| !c.readonly).map(|c| c.account.clone()));
            let pick = ids
                .iter()
                .position(|(_, x)| x.email.eq_ignore_ascii_case(&org_email))
                .or_else(|| ids.iter().position(|(a, _)| Some(a) == cal_account.as_ref()))
                .unwrap_or(0);
            from_dd.set_selected(pick as u32);
            from_dd.set_tooltip_text(Some("Invitations and updates are sent from this address"));
            let fr = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            fr.append(&gtk::Label::builder().label("from").css_classes(["dim"]).build());
            from_dd.set_hexpand(true);
            fr.append(&from_dd);
            fr.set_sensitive(!ids.is_empty());
            people_box.append(&fr);
            // Keep the control visible because resizing can dismiss a GTK popover.
        }
        b.append(&people_box);
        let had_people = !attendees.is_empty();
        let notes = gtk::TextView::builder().wrap_mode(gtk::WrapMode::WordChar).top_margin(4).left_margin(6).right_margin(6).build();
        notes.buffer().set_text(&e.description);
        b.append(&gtk::ScrolledWindow::builder().child(&notes).min_content_height(70).has_frame(true).build());
        if let Some((_, o)) = &existing {
            let mut lines = vec![];
            if readonly {
                lines.push("This calendar is read-only.".to_string());
            }
            if o.meeting && !invited_me {
                lines.push("Saving asks before sending anything to the invitees.".to_string());
            }
            if !lines.is_empty() {
                b.append(&gtk::Label::builder().label(lines.join("\n")).xalign(0.0).wrap(true).max_width_chars(44).css_classes(["dim", "caption"]).build());
            }
        }
        let times = {
            let (a, z, zd) = (st.clone(), et.clone(), zone_dd.clone());
            // Disable the control in place to avoid dismissing the popover during layout.
            move |on: bool| {
                a.set_sensitive(!on);
                z.set_sensitive(!on);
                zd.set_sensitive(!on);
            }
        };
        times(e.all_day);
        all_day.connect_toggled(move |c| times(c.is_active()));
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let delete = gtk::Button::with_label("Delete");
        delete.add_css_class("destructive-action");
        delete.set_visible(!is_new && !readonly);
        let spacer = gtk::Label::builder().hexpand(true).build();
        let save = gtk::Button::with_label(if is_new { "Add" } else { "Save" });
        save.add_css_class("suggested-action");
        save.set_visible(!readonly);
        let cancel = gtk::Button::with_label(if readonly { "Close" } else { "Cancel" });
        cancel.set_tooltip_text(Some("Close without saving (Escape)"));
        let p3 = panel.clone();
        cancel.connect_clicked(move |_| dismiss_editor(&p3));
        buttons.append(&delete);
        buttons.append(&cancel);
        buttons.append(&spacer);
        buttons.append(&save);
        let keys = gtk::EventControllerKey::new();
        let p3 = panel.clone();
        keys.connect_key_pressed(move |_, k, _, _| {
            if k == gtk::gdk::Key::Escape {
                dismiss_editor(&p3);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        b.add_controller(keys);
        let overwrite = gtk::CheckButton::with_label("Overwrite the server version even if it has changed");
        overwrite.set_visible(!readonly && existing.as_ref().is_some_and(|(o, _)|
            self.calendar(o.calendar).as_ref().is_some_and(graph_calendar::is_graph)));
        b.append(&overwrite);
        b.append(&buttons);
        if readonly {
            for w in [title.upcast_ref::<gtk::Widget>(), location.upcast_ref(), grid.upcast_ref(), notes.upcast_ref(), people_box.upcast_ref()] {
                w.set_sensitive(false);
            }
        }
        panel.set_child(Some(&b));

        let read = {
            let (title, all_day, sdc, st, edc, et, repeat, location, notes, zone_dd, tz0) =
                (title.clone(), all_day.clone(), sd.1.clone(), st.clone(), ed.1.clone(), et.clone(), repeat.clone(), location.clone(), notes.clone(), zone_dd.clone(), e.tz.clone());
            let (rule, alert_dd, alert_opts, show_as, private, url, pending, dropped) =
                (rule.clone(), alert_dd.clone(), alert_opts.clone(), show_as.clone(), private.clone(), url.clone(), pending.clone(), dropped.clone());
            move || -> Result<Edit, String> {
                let day = |c: &gtk::Calendar| {
                    let d = c.date();
                    selected_date(&d).ok_or("bad date".to_string())
                };
                let time = |t: &gtk::Entry| parse_time(&t.text()).ok_or_else(|| format!("{}: give a time like {}", t.text(), Time::new(14, 30, 0, 0).unwrap().strftime(hm())));
                let ad = all_day.is_active();
                let s = day(&sdc)?.to_datetime(if ad { Time::MIN } else { time(&st)? });
                let en = day(&edc)?.to_datetime(if ad { Time::MIN } else { time(&et)? });
                if en < s {
                    return Err("it ends before it starts".into());
                }
                let b = notes.buffer();
                let tz = zone_dd.selected_item().and_downcast::<gtk::StringObject>().map(|o| o.string().to_string()).or_else(|| tz0.clone());
                Ok(Edit {
                    summary: Some(title.text().trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "New Event".into()),
                    location: location.text().trim().to_string(),
                    description: b.text(&b.start_iter(), &b.end_iter(), false).to_string(),
                    all_day: ad,
                    start: s,
                    end: en,
                    repeat: match repeat.selected() {
                        1 => Repeat::Daily,
                        2 => Repeat::Weekly,
                        3 => Repeat::Monthly,
                        4 => Repeat::Yearly,
                        5 => rule.borrow().clone().map(Repeat::Custom).unwrap_or(Repeat::Keep),
                        _ => Repeat::Never,
                    },
                    tz,
                    alert: if initial_alert == Some(alert_dd.selected()) {
                        Alert::Keep
                    } else {
                        alert_opts.get(alert_dd.selected() as usize).and_then(|(_, m)| *m).map(Alert::Before).unwrap_or(Alert::None)
                    },
                    url: Some(url.text().trim().to_string()),
                    busy: Some(show_as.selected() == 0),
                    private: Some(private.is_active()),
                    attach: pending.borrow().clone(),
                    detach: dropped.borrow().clone(),
                })
            }
        };
        let (w, ex, paths) = (Rc::downgrade(self), existing.clone(), g.paths.clone());
        let cfg = g.cfg().as_ref().clone();
        let (inv_e, from_e, ids2) = (invitees.clone(), from_dd.clone(), ids.clone());
        let save_it = Rc::new(move || {
            let Some(me) = w.upgrade() else { return };
            let edit = match read() {
                Ok(e) => e,
                Err(e) => return gtk::AlertDialog::builder().message("Not saved").detail(&e).build().show(Some(&me.window)),
            };
            let people: Option<(String, Addr, Vec<Addr>)> = if invited_me {
                None
            } else {
                let list = thurn_core::compose::parse_addrs(inv_e.text().trim());
                match ids2.get(from_e.selected() as usize) {
                    Some((a, f)) if !list.is_empty() || had_people => Some((a.clone(), f.clone(), list)),
                    _ => None,
                }
            };
            let asks = people.as_ref().is_some_and(|(_, _, l)| !l.is_empty());
            let go = {
                let (me, edit, people, picker, ex, cfg, paths) = (me.clone(), edit.clone(), people.clone(), picker.clone(), ex.clone(), cfg.clone(), paths.clone());
                let mut ex = ex;
                if let Some((obj, _)) = &mut ex { obj.graph.overwrite = overwrite.is_active(); }
                move |send: bool| save_event(&me, edit, people, send, &picker, ex, &cfg, &paths)
            };
            if !asks {
                return go(false);
            }
            let (_, from, list) = people.clone().unwrap();
            let ask = gtk::AlertDialog::builder()
                .message("Send invitations?")
                .detail(format!("To {} from {}. Without sending, only your calendar changes.", list.iter().map(|a| a.email.as_str()).collect::<Vec<_>>().join(", "), from.email))
                .buttons(["Cancel", "Save Only", "Save and Send"])
                .cancel_button(0)
                .default_button(2)
                .build();
            ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| match r {
                Ok(1) => go(false),
                Ok(2) => go(true),
                _ => {}
            });
        });
        let s2 = save_it.clone();
        save.connect_clicked(move |_| s2());
        let s2 = Rc::downgrade(&save_it);
        title.connect_activate(move |_| if let Some(save) = s2.upgrade() { save() });
        let (w, ex) = (Rc::downgrade(self), existing);
        let (cfg, paths) = (g.pim_config(), g.paths.clone());
        delete.connect_clicked(move |_| {
            let (Some(me), Some((mut obj, occ))) = (w.upgrade(), ex.clone()) else { return };
            let Some(calendar) = me.calendar(obj.calendar) else { return };
            let Ok(acct) = cfg.pim_account(&calendar.account) else { return };
            let exchange = graph_calendar::is_graph(&calendar);
            let notify = !invited_me && had_people && !occ.recurring;
            let buttons: Vec<&str> = if occ.recurring {
                vec!["Cancel", "Only This Event", "This and Following", "All Events"]
            } else if notify {
                vec!["Cancel", "Delete Only", "Delete and Notify"]
            } else {
                vec!["Cancel", "Delete"]
            };
            let ask = gtk::AlertDialog::builder()
                .message(format!("Delete {}?", occ.summary))
                .detail(if exchange {
                    "Exchange may delete a newer version, including any changes made since you opened this event."
                } else if occ.recurring {
                    "It repeats: delete only this time, this and the following times, or every time?"
                } else if notify {
                    "It is deleted from the calendar. Notify sends the invitees a cancellation."
                } else if calendar.is_local() {
                    "This deletes the event from this computer."
                } else {
                    "It is deleted from the calendar on the server."
                })
                .buttons(buttons)
                .cancel_button(0)
                .default_button(0)
                .build();
            let (w, paths, cfg) = (Rc::downgrade(&me), paths.clone(), cfg.clone());
            ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| {
                let Some(me) = w.upgrade() else { return };
                let (one, tell) = match (r, occ.recurring) {
                    (Ok(1), true) => (true, false),
                    (Ok(2), true) => {
                        obj.graph.overwrite = exchange;
                        let name = occ.summary.clone();
                        me.run_edit("Deleting", move || {
                            thurn_core::send::block_on(cal::end_series(&acct, &paths, &calendar, &obj, &occ)).map(|_| format!("Deleted {name} from this time on")).map_err(|e| format!("{e:#}"))
                        });
                        return;
                    }
                    (Ok(3), true) | (Ok(1), false) => (false, false),
                    (Ok(2), false) if notify => (false, true),
                    _ => return,
                };
                obj.graph.overwrite = exchange;
                let name = occ.summary.clone();
                let cfg2 = cfg.clone();
                me.run_edit("Deleting", move || {
                    if tell {
                        thurn_core::send::block_on(invite::send_invitations(&cfg2, &paths, &calendar, &obj, &obj.ical, &occ.uid, "CANCEL", &[])).map_err(|e| format!("Not deleted: {e:#}"))?;
                        if exchange { return Ok(format!("Canceled {name}")); }
                    }
                    let r = if one {
                        thurn_core::send::block_on(cal::delete_one(&acct, &paths, &calendar, &obj, &occ))
                    } else {
                        thurn_core::send::block_on(cal::delete(&acct, &paths, &calendar, &obj))
                    };
                    r.map(|_| format!("Deleted {name}")).map_err(|e| format!("{e:#}"))
                });
            });
        });
        panel.set_visible(true);
        if is_new {
            title.grab_focus();
        }
        if let Ok(t) = std::env::var("THURN_SHOT_INVITEE") {
            let (inv, comp) = (invitees.clone(), completion.clone());
            glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || {
                if std::env::var("THURN_SHOT_FOCUS").is_ok() {
                    inv.grab_focus();
                }
                inv.set_text(&t);
                let c2 = comp.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || crate::compose::snapshot(&c2.suggest, std::path::Path::new("/tmp/tool3.png")));
            });
        }
        if std::env::var("THURN_SHOT_EDIT").is_ok() {
            let p2 = panel.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(800), move || crate::compose::snapshot(&p2, std::path::Path::new("/tmp/tool2.png")));
        }
    }
}

fn dismiss_editor(panel: &gtk::ScrolledWindow) {
    panel.set_visible(false);
    panel.set_child(gtk::Widget::NONE);
}

/// Save the event edit before updating invitees or sending invitations.
#[allow(clippy::too_many_arguments)]
fn save_event(
    me: &Rc<CalendarWin>,
    edit: Edit,
    people: Option<(String, Addr, Vec<Addr>)>,
    send: bool,
    picker: &EditorCalendars,
    ex: Option<(Object, Occurrence)>,
    cfg: &Config,
    paths: &thurn_core::Paths,
) {
    let chosen = picker.selected().and_then(|id| me.calendar(id));
    let calendar = match &ex {
        Some((o, _)) => me.calendar(o.calendar),
        None => chosen.clone(),
    };
    let Some(calendar) = calendar else { return };
    let Ok(acct) = cfg.pim_account(&calendar.account) else { return };
    let (paths, name) = (paths.clone(), edit.summary.clone());
    let cfg2 = cfg.clone();
    // Moving a recurring event transfers the entire series.
    if let (Some((mut obj, occ)), Some(to)) = (ex.clone(), chosen)
        && to.id != obj.calendar
    {
        let Ok(to_acct) = cfg.pim_account(&to.account) else { return };
        let mut series = edit.clone();
        if occ.recurring {
            cal::anchor_series_edit(&obj, &occ, &mut series);
        }
        let to_name = to.name.clone();
        let exchange = graph_calendar::is_graph(&calendar);
        let warn = exchange || occ.meeting && graph_calendar::is_graph(&to);
        obj.graph.overwrite = exchange;
        let go = {
            let me = me.clone();
            move || me.run_edit("Moving", move || {
                let url = thurn_core::send::block_on(cal::move_to(&acct, &to_acct, &paths, &calendar, &to, &obj, &occ.uid, Some(&series))).map_err(|e| format!("{e:#}"))?;
                then_people(&cfg2, &paths, &to, &url, &people, send, format!("Moved {name} to {to_name}"))
            })
        };
        if warn {
            // Recreate the event in the target calendar because Graph cannot move it directly.
            let ask = gtk::AlertDialog::builder()
                .message("Move this event?")
                .detail(if exchange {
                    "Exchange may delete newer changes to the original. The copy will no longer receive updates from the organizer."
                } else {
                    "The meeting will be copied and the original deleted. The copy will no longer receive updates from the organizer."
                })
                .buttons(["Cancel", "Move Anyway"])
                .cancel_button(0)
                .default_button(0)
                .build();
            ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| {
                if r == Ok(1) {
                    go();
                }
            });
            return;
        }
        go();
        return;
    }
    match ex.clone() {
        None => {
            dismiss_editor(&me.editor);
            me.run("Saving", move || {
                let url = thurn_core::send::block_on(cal::create(&acct, &paths, &calendar, &edit)).map_err(|e| format!("{e:#}"))?;
                then_people(&cfg2, &paths, &calendar, &url, &people, send, format!("Added {name}"))
            })
        }
        Some((obj, occ)) if !occ.recurring => me.run_edit("Saving", move || {
            thurn_core::send::block_on(cal::update(&acct, &paths, &calendar, &obj, &occ.uid, &edit)).map_err(|e| format!("{e:#}"))?;
            then_people(&cfg2, &paths, &calendar, &obj.url, &people, send, format!("Saved {name}"))
        }),
        Some((obj, occ)) => {
            let ask = gtk::AlertDialog::builder()
                .message(format!("{} repeats.", occ.summary))
                .detail("Change only this time, this and the following times, or every time?")
                .buttons(["Cancel", "Only This Event", "This and Following", "All Events"])
                .cancel_button(0)
                .default_button(1)
                .build();
            let w = Rc::downgrade(me);
            ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| {
                let Some(me) = w.upgrade() else { return };
                match r {
                    Ok(1) => me.run_edit("Saving", move || {
                        thurn_core::send::block_on(cal::update_one(&acct, &paths, &calendar, &obj, &occ, &edit)).map_err(|e| format!("{e:#}"))?;
                        then_people(&cfg2, &paths, &calendar, &obj.url, &people, send, format!("Saved {name} (this time)"))
                    }),
                    Ok(2) => me.run_edit("Saving", move || {
                        thurn_core::send::block_on(cal::update_following(&acct, &paths, &calendar, &obj, &occ, &edit)).map_err(|e| format!("{e:#}"))?;
                        Ok(format!("Saved {name} (from this time on)"))
                    }),
                    Ok(3) => {
                        // Preserve the series start date when editing from a later occurrence.
                        let mut series = edit.clone();
                        cal::anchor_series_edit(&obj, &occ, &mut series);
                        let uid = occ.uid.clone();
                        me.run_edit("Saving", move || {
                            thurn_core::send::block_on(cal::update(&acct, &paths, &calendar, &obj, &uid, &series)).map_err(|e| format!("{e:#}"))?;
                            then_people(&cfg2, &paths, &calendar, &obj.url, &people, send, format!("Saved {name} (every time)"))
                        })
                    }
                    _ => {}
                }
            });
        }
    }
}

/// After saving: the invitees set (from your chosen address), and the
/// invitations sent if asked. `done`: what the save said.
fn then_people(cfg: &Config, paths: &thurn_core::Paths, c: &Calendar, url: &str, people: &Option<(String, Addr, Vec<Addr>)>, send: bool, done: String) -> Result<String, String> {
    let Some((acct, from, list)) = people else { return Ok(done) };
    let r = (|| -> anyhow::Result<String> {
        use anyhow::Context;
        let store = thurn_core::store::Store::open(paths)?;
        let o = cal::lookup(&store, std::slice::from_ref(c), cal::Lookup::Url(url))?.into_iter().next().context("Saved event not found")?;
        let uid = o.ical.children_named("VEVENT").next().map(|e| e.text("UID")).unwrap_or_default();
        if let Some(sent) = thurn_core::send::block_on(invite::organize(cfg, paths, c, &o, &uid, acct, from, list, send && !list.is_empty()))? {
            return Ok(format!("{done}; {sent}"));
        }
        Ok(done)
    })();
    r.map_err(|e| format!("Saved, but: {e:#}"))
}

/// Your identities to send from: (account, address); patterns left out.
fn identities(cfg: &Config) -> Vec<(String, Addr)> {
    cfg.mail_accounts()
        .flat_map(|a| a.identities.iter().filter(|i| !i.address.contains('*')).map(move |i| (a.name.clone(), Addr { name: i.name.clone(), email: i.address.clone() })))
        .collect()
}

pub(crate) fn selected_date(d: &glib::DateTime) -> Option<Date> {
    Date::new(d.year().try_into().ok()?, d.month().try_into().ok()?, d.day_of_month().try_into().ok()?).ok()
}

/// A date button (with a calendar to pick from) and a time entry.
fn date_time(t: DateTime) -> ((gtk::MenuButton, gtk::Calendar), gtk::Entry) {
    let c = gtk::Calendar::new();
    if let Ok(dt) = glib::DateTime::from_local(t.year().into(), t.month() as i32, t.day() as i32, 0, 0, 0.0) {
        c.select_day(&dt);
    }
    let pop = gtk::Popover::new();
    pop.set_child(Some(&c));
    let b = gtk::MenuButton::builder().label(t.strftime("%a %-d %b %Y").to_string()).popover(&pop).build();
    let (b2, p2) = (b.clone(), pop.clone());
    c.connect_day_selected(move |c| {
        let d = c.date();
        if let Some(n) = selected_date(&d) {
            b2.set_label(&n.strftime("%a %-d %b %Y").to_string());
        }
        p2.popdown();
    });
    ((b, c), time_field(t.time()))
}

fn rounded(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    use std::f64::consts::PI;
    let r = r.min(h / 2.0).min(w / 2.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * PI / 2.0);
    cr.close_path();
}

fn last_day(exclusive_end: CalendarTime) -> Date {
    let end = exclusive_end.date();
    end.yesterday().unwrap_or(end)
}

fn wall_minutes(at: CalendarTime, day: Date) -> i64 {
    at.datetime().duration_since(day.to_datetime(Time::MIN)).as_mins()
}

/// Assign overlapping timed events to lanes using minutes since midnight.
fn day_layout(spans: &[(i64, i64)]) -> Vec<(usize, i64, i64, usize, usize)> {
    let mut out: Vec<(usize, i64, i64, usize, usize)> = spans
        .iter()
        .enumerate()
        .map(|(k, &(s, e))| {
            let s = s.clamp(0, 24 * 60 - MIN_EVENT_MINUTES);
            (k, s, e.max(s + MIN_EVENT_MINUTES), 0, 1)
        })
        .collect();
    out.sort_by_key(|p| (p.1, std::cmp::Reverse(p.2)));
    // Use the same column width for all events in a group of overlapping times.
    let mut lanes: Vec<i64> = vec![];
    let (mut group_start, mut group_end) = (0, i64::MIN);
    for k in 0..out.len() {
        let (s, e) = (out[k].1, out[k].2);
        if s >= group_end {
            let n = lanes.len();
            out[group_start..k].iter_mut().for_each(|p| p.4 = n);
            lanes.clear();
            group_start = k;
        }
        let lane = lanes.iter().position(|free| *free <= s).unwrap_or_else(|| {
            lanes.push(0);
            lanes.len() - 1
        });
        lanes[lane] = e;
        out[k].3 = lane;
        group_end = group_end.max(e);
    }
    let n = lanes.len().max(1);
    out[group_start..].iter_mut().for_each(|p| p.4 = n);
    out
}

/// A tooltip: when, where, what.
fn describe(o: &Occurrence) -> String {
    let when = if o.all_day {
        let last = last_day(o.end);
        if last > o.start.date() { format!("{} – {}", o.start.strftime("%a %-d %b"), last.strftime("%a %-d %b")) } else { format!("{} (all day)", o.start.strftime("%a %-d %b")) }
    } else {
        format!("{} {}–{}", o.start.strftime("%a %-d %b"), o.start.strftime(hm()), o.end.strftime(hm()))
    };
    let mut s = format!("{}\n{when}", o.summary);
    if !o.location.is_empty() {
        s += &format!("\n{}", o.location);
    }
    if let Some(z) = &o.tzid {
        s += &format!("\n({z})");
    }
    if o.recurring {
        s += "\n(repeats)";
    }
    s
}

impl Gui {
    pub(crate) fn show_calendar_invitation(self: &Rc<Self>, calendar: i64, id: i64, inv: &invite::Invite) {
        let already_open = self.calwin.borrow().is_some();
        let win = self.calendar_window();
        if already_open { win.reload(); }
        let event = win.calendar(calendar).and_then(|c| {
            let objects = cal::lookup(&self.store, std::slice::from_ref(&c), cal::Lookup::Uid(&inv.uid)).ok()?;
            // Exchange may have supplied the original since the mail banner was drawn.
            let obj = objects.iter().find(|o| o.id == id).or_else(|| {
                objects.iter().find(|o| graph_calendar::is_graph(&c) && graph_calendar::imported_copies(&self.store, o)
                    .is_ok_and(|copies| copies.iter().any(|copy| copy.id == id)))
            })?;
            invite::saved_occurrence(inv, obj, win.tz.get())
        });
        let Some(event) = event else {
            win.status.set_text("This event is no longer available in the selected calendar.");
            self.refresh_invitations();
            return;
        };
        win.show_saved_event(&event);
    }

    pub(crate) fn calendar_window(self: &Rc<Self>) -> Rc<CalendarWin> {
        if let Some(w) = self.calwin.borrow().as_ref() {
            w.window.present();
            return w.clone();
        }
        thread_local!(static STYLED: Cell<bool> = const { Cell::new(false) });
        if !STYLED.with(|s| s.replace(true))
            && let Some(d) = gtk::gdk::Display::default()
        {
            let css = gtk::CssProvider::new();
            css.load_from_string(CSS);
            gtk::style_context_add_provider_for_display(&d, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
        let prefs = Config::load_for_setup(&self.paths.config_file).map(|c| c.calendar).unwrap_or_default();
        let tz_support = prefs.timezone_support;
        TWELVE.with(|t| t.set(prefs.twelve_hour()));
        let window = gtk::Window::builder().title("Calendar — thurn").default_width(1180).default_height(800).build();
        window.set_application(self.window.application().as_ref());
        let bar = gtk::CenterBox::new();
        let left = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let side_btn = gtk::ToggleButton::builder().label("Calendars").active(true).tooltip_text("Show or hide the calendar list").build();
        let add = gtk::Button::from_icon_name("list-add-symbolic");
        add.set_tooltip_text(Some("New event (n)"));
        left.append(&side_btn);
        left.append(&add);
        let more = gtk::MenuButton::builder().icon_name("view-more-symbolic").tooltip_text("Import, export, print").build();
        left.append(&more);
        bar.set_start_widget(Some(&left));
        let views = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        views.add_css_class("linked");
        let day = gtk::ToggleButton::with_label("Day");
        let week = gtk::ToggleButton::with_label("Week");
        let month = gtk::ToggleButton::with_label("Month");
        let year = gtk::ToggleButton::with_label("Year");
        for b in [&week, &month, &year] {
            b.set_group(Some(&day));
        }
        for b in [&day, &week, &month, &year] {
            views.append(b);
        }
        bar.set_center_widget(Some(&views));
        let right = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let local_name = format!("Local ({})", cal::local_zone().map(|z| z.name().to_string()).unwrap_or_else(|| "this computer".into()));
        let (zone_dd, zone_names) = zone_menu(Some(&local_name));
        zone_dd.set_tooltip_text(Some("Show the calendar in this time zone"));
        zone_dd.set_visible(tz_support);
        let search = gtk::SearchEntry::builder().placeholder_text("Search").width_chars(18).build();
        let activity_btn = gtk::Button::with_label("Activity");
        activity_btn.set_margin_start(12);
        activity_btn.set_tooltip_text(Some("Review pending invitations, responses, and calendar activity"));
        right.append(&activity_btn);
        let tasks_btn = gtk::ToggleButton::with_label("Tasks");
        tasks_btn.set_margin_start(12);
        tasks_btn.set_tooltip_text(Some("Show or hide your tasks"));
        right.append(&tasks_btn);
        right.append(&zone_dd);
        right.append(&search);
        bar.set_end_widget(Some(&right));
        let nav = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let title = gtk::Label::builder().xalign(0.0).hexpand(true).margin_start(4).build();
        let prev = gtk::Button::from_icon_name("go-previous-symbolic");
        let today = gtk::Button::with_label("Today");
        let next = gtk::Button::from_icon_name("go-next-symbolic");
        let navb = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        navb.add_css_class("linked");
        navb.append(&prev);
        navb.append(&today);
        navb.append(&next);
        nav.append(&title);
        nav.append(&navb);
        let side = gtk::Box::new(gtk::Orientation::Vertical, 4);
        side.set_margin_end(6);
        side.set_width_request(210);
        let side_cals = gtk::Box::new(gtk::Orientation::Vertical, 2);
        side.append(&gtk::ScrolledWindow::builder().child(&side_cals).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build());
        let side_btns = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let new_cal = gtk::Button::with_label("+ Calendar");
        new_cal.add_css_class("flat");
        let new_sub = gtk::Button::with_label("+ Subscription");
        new_sub.add_css_class("flat");
        side_btns.append(&new_cal);
        side_btns.append(&new_sub);
        side.append(&side_btns);
        let mini = gtk::Calendar::new();
        mini.add_css_class("mini");
        side.append(&mini);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.set_hexpand(true);
        body.set_vexpand(true);
        let tasks = gtk::Box::new(gtk::Orientation::Vertical, 6);
        tasks.set_width_request(250);
        tasks.set_margin_start(8);
        tasks.append(&gtk::Label::builder().label("<b>Tasks</b>").use_markup(true).xalign(0.0).build());
        let new_task = gtk::Entry::builder().placeholder_text("New task (Enter)").build();
        tasks.append(&new_task);
        let task_lists = gtk::DropDown::from_strings(&[]);
        task_lists.set_tooltip_text(Some("Default list for new tasks"));
        task_lists.set_visible(false);
        tasks.append(&task_lists);
        let tasks_list = gtk::ListBox::new();
        tasks_list.set_selection_mode(gtk::SelectionMode::None);
        tasks.append(&gtk::ScrolledWindow::builder().child(&tasks_list).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build());
        let tasks_done = gtk::CheckButton::with_label("Show done");
        tasks.append(&tasks_done);
        tasks.set_visible(false);
        let middle = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        middle.append(&body);
        middle.append(&tasks);
        let main = gtk::Box::new(gtk::Orientation::Vertical, 6);
        main.append(&nav);
        main.append(&middle);
        let paned = gtk::Paned::builder().start_child(&side).end_child(&main).position(220).resize_start_child(false).shrink_start_child(false).vexpand(true).build();
        let status = gtk::Label::builder().xalign(0.0).css_classes(["dim", "caption"]).ellipsize(gtk::pango::EllipsizeMode::End).build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.set_margin_start(8);
        root.set_margin_end(8);
        root.set_margin_top(6);
        root.set_margin_bottom(4);
        root.append(&bar);
        root.append(&paned);
        root.append(&status);
        // Keep event details on the calendar's surface so the window manager
        // stacks the editor and calendar together when switching applications.
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&root));
        let editor = gtk::ScrolledWindow::builder().visible(false).valign(gtk::Align::Center)
            .propagate_natural_height(true).propagate_natural_width(true)
            .css_classes(["background", "frame", "inspector"]).build();
        overlay.add_overlay(&editor);
        window.set_child(Some(&overlay));
        let me = Rc::new(CalendarWin {
            window: window.clone(),
            gui: Rc::downgrade(self),
            view: Cell::new(View::Week),
            anchor: Cell::new(Tz::LOCAL.now().date()),
            tz: Cell::new(Tz::LOCAL),
            prefs: RefCell::new(prefs),
            zone_selector: zone_dd.clone(),
            cals: Default::default(),
            hidden: Default::default(),
            objects: Default::default(),
            object_range: Cell::new(None),
            task_objects: Default::default(),
            title,
            side_cals,
            mini: mini.clone(),
            mini_quiet: Cell::new(false),
            body,
            search: search.clone(),
            status,
            busy: Cell::new(false),
            jobs: RefCell::default(),
            toggles: RefCell::new(vec![(View::Day, day.clone()), (View::Week, week.clone()), (View::Month, month.clone()), (View::Year, year.clone())]),
            area: Default::default(),
            hits: Default::default(),
            days: Default::default(),
            drag: Default::default(),
            ghost: Cell::new(None),
            open_pop: Default::default(),
            editor,
            editor_calendars: RefCell::default(),
            chips: Default::default(),
            copied: Default::default(),
            tasks_list: tasks_list.clone(),
            tasks_done: tasks_done.clone(),
            task_lists: task_lists.clone(),
            task_list_ids: Default::default(),
            tasks_btn: tasks_btn.clone(),
            new_task: new_task.clone(),
        });
        week.set_active(true);
        {
            let pop = gtk::Popover::new();
            let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let items: [(&str, WinFn); 3] = [("Import…", CalendarWin::import), ("Export…", CalendarWin::export), ("Print…", CalendarWin::print)];
            for (label, f) in items {
                let x = gtk::Button::with_label(label);
                x.add_css_class("flat");
                if let Some(l) = x.child().and_downcast::<gtk::Label>() {
                    l.set_xalign(0.0);
                }
                let (w, p2) = (Rc::downgrade(&me), pop.clone());
                x.connect_clicked(move |_| {
                    p2.popdown();
                    if let Some(me) = w.upgrade() {
                        f(&me);
                    }
                });
                b.append(&x);
            }
            pop.set_child(Some(&b));
            more.set_popover(Some(&pop));
        }
        for (b, v) in [(&day, View::Day), (&week, View::Week), (&month, View::Month), (&year, View::Year)] {
            let w = Rc::downgrade(&me);
            b.connect_toggled(move |b| {
                if b.is_active()
                    && let Some(me) = w.upgrade()
                {
                    me.view.set(v);
                    me.redraw();
                }
            });
        }
        let s2 = side.clone();
        side_btn.connect_toggled(move |b| s2.set_visible(b.is_active()));
        let t2 = tasks.clone();
        tasks_btn.connect_toggled(move |b| t2.set_visible(b.is_active()));
        let w = Rc::downgrade(&me);
        activity_btn.connect_clicked(move |_| {
            if let Some(g) = w.upgrade().and_then(|me| me.gui()) {
                g.calendar_activity();
            }
        });
        let w = Rc::downgrade(&me);
        new_task.connect_activate(move |e| {
            if let Some(me) = w.upgrade() {
                me.add_task(&e.text());
                e.set_text("");
            }
        });
        let w = Rc::downgrade(&me);
        tasks_done.connect_toggled(move |_| {
            if let Some(me) = w.upgrade() {
                me.fill_tasks();
            }
        });
        if std::env::var("THURN_SHOT_TASKS").is_ok() {
            tasks_btn.set_active(true);
        }
        let w = Rc::downgrade(&me);
        today.connect_clicked(move |_| {
            if let Some(me) = w.upgrade() {
                me.anchor.set(me.today());
                me.redraw();
            }
        });
        for (b, dir) in [(&prev, -1), (&next, 1)] {
            let w = Rc::downgrade(&me);
            b.connect_clicked(move |_| {
                if let Some(me) = w.upgrade() {
                    me.step(dir);
                }
            });
        }
        let w = Rc::downgrade(&me);
        add.connect_clicked(move |b| {
            if let Some(me) = w.upgrade() {
                let d = me.anchor.get();
                let now = me.tz.get().now();
                let hour = if d == now.date() { (now.datetime().hour() + 1).min(23) } else { 9 };
                let at = d.at(hour, 0, 0, 0);
                me.new_event(at, at + me.default_len(), false, b.upcast_ref(), gtk::gdk::Rectangle::new(0, 0, b.width(), b.height()));
            }
        });
        let w = Rc::downgrade(&me);
        new_cal.connect_clicked(move |_| {
            if let Some(me) = w.upgrade() {
                me.new_calendar();
            }
        });
        let w = Rc::downgrade(&me);
        new_sub.connect_clicked(move |_| {
            if let Some(me) = w.upgrade() {
                me.new_subscription();
            }
        });
        let w = Rc::downgrade(&me);
        mini.connect_day_selected(move |c| {
            let Some(me) = w.upgrade() else { return };
            if me.mini_quiet.get() {
                return;
            }
            let d = c.date();
            if let Some(n) = selected_date(&d) {
                me.anchor.set(n);
                me.redraw();
            }
        });
        let w = Rc::downgrade(&me);
        search.connect_search_changed(move |_| {
            if let Some(me) = w.upgrade() {
                me.redraw();
            }
        });
        let w = Rc::downgrade(&me);
        zone_dd.connect_selected_notify(move |d| {
            let Some(me) = w.upgrade() else { return };
            let i = d.selected() as usize;
            me.tz.set(if i == 0 { Tz::LOCAL } else { zone_names.get(i).map(|n| cal::zone(n)).unwrap_or(Tz::LOCAL) });
            me.redraw();
        });
        let keys = gtk::EventControllerKey::new();
        let (w, bd, bw, bm, by) = (Rc::downgrade(&me), day.clone(), week.clone(), month.clone(), year.clone());
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(me) = w.upgrade() else { return glib::Propagation::Proceed };
            use gtk::gdk::Key;
            if me.editor.is_visible() {
                if key == Key::Escape {
                    dismiss_editor(&me.editor);
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            // Let the search entry consume typing before interpreting calendar shortcuts.
            let typing = GtkWindowExt::focus(&me.window).is_some_and(|f| f.is::<gtk::Text>() || f.is::<gtk::TextView>() || f.is_ancestor(&me.search));
            if typing {
                if key == Key::Escape && me.search.is_ancestor(&me.window) && !me.search.text().is_empty() {
                    me.search.set_text("");
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            if state.intersects(crate::SHORTCUT) {
                if key == Key::f {
                    me.search.grab_focus();
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            match key {
                Key::t => {
                    me.anchor.set(me.today());
                    me.redraw();
                }
                Key::Left | Key::Page_Up => me.step(-1),
                Key::Right | Key::Page_Down => me.step(1),
                Key::d => bd.set_active(true),
                Key::w => bw.set_active(true),
                Key::m => bm.set_active(true),
                Key::y => by.set_active(true),
                Key::n => {
                    let at = me.anchor.get().at(9, 0, 0, 0);
                    let a: gtk::Widget = me.area.borrow().clone().map(|a| a.upcast()).unwrap_or_else(|| me.body.clone().upcast());
                    me.new_event(at, at + me.default_len(), false, &a, gtk::gdk::Rectangle::new(60, (9.0 * HOUR) as i32, 100, HOUR as i32));
                }
                Key::Escape => me.window.close(),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        window.add_controller(keys);
        // Clicks on the popover use a separate surface. A window click discards the open editor.
        let outside = gtk::GestureClick::new();
        outside.set_button(0);
        outside.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(&me);
        outside.connect_pressed(move |_, _, x, y| {
            if let Some(me) = w.upgrade()
                && me.editor.is_visible()
                && me.window.pick(x, y, gtk::PickFlags::DEFAULT).is_some_and(|hit| hit != me.editor && !hit.is_ancestor(&me.editor))
            {
                dismiss_editor(&me.editor);
            }
            if let Some(me) = w.upgrade()
                && let Some(p) = me.open_pop.borrow_mut().take()
                && p.is_visible()
            {
                p.popdown();
            }
        });
        window.add_controller(outside);
        let g = Rc::downgrade(self);
        let editor = me.editor.clone();
        window.connect_close_request(move |_| {
            dismiss_editor(&editor);
            if let Some(g) = g.upgrade() {
                *g.calwin.borrow_mut() = None;
            }
            glib::Propagation::Proceed
        });
        *self.calwin.borrow_mut() = Some(me.clone());
        me.reload();
        window.present();
        let cfg = self.pim_config();
        if !cal::accounts(&cfg).is_empty() || !cfg.subscriptions.is_empty() {
            me.sync();
        }
        me
    }

    /// Sync calendar data and subscribed feeds in the background. Report failures in Activity.
    pub(crate) fn start_calendar_sync(self: &Rc<Self>) {
        let g = Rc::downgrade(self);
        if let Some(timer) = self.calendar_timer.take() { timer.remove(); }
        let minutes = self.cfg().calendar.sync_minutes.unwrap_or(15).max(1);
        let timer = glib::timeout_add_local(std::time::Duration::from_secs(minutes * 60), move || {
            let Some(g) = g.upgrade() else { return glib::ControlFlow::Break };
            g.invite_check_due.set(true);
            g.calendar_sync.request();
            glib::ControlFlow::Continue
        });
        self.calendar_timer.replace(Some(timer));
    }

    /// One calendar sync (and, after it, invitations applied if that's
    /// on, and answers given on another device found).
    pub(crate) fn refresh_calendar_if_due(self: &Rc<Self>) {
        if self.calwin.borrow().as_ref().is_some_and(|w| w.busy.get()) || !self.calendar_sync.start() { return; }
        {
            let g = self.clone();
            let (cfg, paths) = (g.pim_config(), g.paths.clone());
            if cal::accounts(&cfg).is_empty() && cfg.subscriptions.is_empty() {
                g.calendar_sync.finish(false);
                return;
            }
            let network = g.connectivity.network.clone();
            let check_invites = g.invite_check_due.replace(false);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut out = vec![];
                let mut retry = false;
                for a in cal::accounts(&cfg) {
                    if !network.online() { retry = true; break; }
                    match thurn_core::send::block_on(network.read(cal::sync(&a, &paths))) {
                        Ok(sync) if sync.pending_pages > 0 || sync.changes > 0 => {
                            retry |= sync.pending_pages > 0;
                            out.push((format!("{}: calendar: {sync}", a.label()), false));
                        }
                        Ok(_) => {}
                        Err(e) if thurn_core::sync::network::interrupted(&e) => retry = true,
                        Err(e) => out.push((format!("{}: calendar: {e:#}", a.label()), true)),
                    }
                }
                if network.online() && let Ok(now) = Config::load(&paths.config_file)
                    && !now.subscriptions.is_empty()
                {
                    match thurn_core::send::block_on(network.read(cal::sync_subscriptions(&now, &paths, false))) {
                        Ok(n) if n > 0 => out.push((format!("calendar subscriptions: {n} changed"), false)),
                        Ok(_) => {}
                        Err(e) if thurn_core::sync::network::interrupted(&e) => retry = true,
                        Err(e) => out.push((format!("calendar subscriptions: {e:#}"), true)),
                    }
                }
                // Settings may have changed since the window opened.
                let now = Config::load(&paths.config_file).unwrap_or(cfg);
                let mut elsewhere = vec![];
                if check_invites && network.online() {
                    match thurn_core::send::block_on(invite::auto_apply(&now, &paths)) {
                        Ok(done) => out.extend(done.into_iter().map(|m| (format!("calendar: applied: {m}"), false))),
                        Err(e) if thurn_core::sync::network::interrupted(&e) => retry = true,
                        Err(e) => out.push((format!("calendar: applying invitations: {e:#}"), true)),
                    }
                    elsewhere = invite::answered_elsewhere(&now, &paths).unwrap_or_default();
                }
                let _ = tx.send((out, elsewhere, retry));
            });
            let w = Rc::downgrade(&g);
            glib::timeout_add_local(std::time::Duration::from_millis(500), move || match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Ok((lines, elsewhere, retry)) => {
                    if let Some(g) = w.upgrade() {
                        g.calendar_sync.finish(retry);
                        if retry && check_invites { g.invite_check_due.set(true); }
                        for (l, err) in &lines {
                            g.record_activity(l, *err);
                        }
                        let win = g.calwin.borrow().clone();
                        if let Some(win) = win {
                            win.reload();
                            win.status.set_text(crate::connectivity::refresh_status(&lines, retry, g.connectivity.network.online()));
                        }
                        g.refresh_invitations();
                        g.ask_elsewhere(elsewhere);
                    }
                    glib::ControlFlow::Break
                }
                Err(_) => {
                    if let Some(g) = w.upgrade() { g.calendar_sync.finish(false); }
                    glib::ControlFlow::Break
                }
            });
        }
    }

    /// Answers you gave on another device: send them from the address the
    /// invitation came to? (Asked once per run each; "Later" asks again
    /// next time thurn starts.)
    fn ask_elsewhere(self: &Rc<Self>, mut list: Vec<invite::Elsewhere>) {
        thread_local! {
            static ASKED: RefCell<std::collections::HashSet<(String, i64, String)>> = RefCell::new(Default::default());
        }
        list.retain(|e| ASKED.with(|a| a.borrow_mut().insert((e.uid.clone(), e.instance, e.partstat.clone()))));
        let Some(e) = list.first().cloned() else { return };
        let rest = list[1..].to_vec();
        let ask = gtk::AlertDialog::builder()
            .message(e.describe())
            .detail(format!(
                "Your response changed from {} to {} on another device. If the organizer still needs a reply from {}, send it now or choose Later to review it in Calendar Activity.",
                invite::Person { email: String::new(), name: None, partstat: e.was.clone() }.status(),
                invite::Person { email: String::new(), name: None, partstat: e.partstat.clone() }.status(),
                e.email
            ))
            .buttons(["Later", "Don't Send", "Send"])
            .cancel_button(0)
            .default_button(2)
            .build();
        let parent = self.calwin.borrow().as_ref().map(|w| w.window.clone().upcast::<gtk::Window>()).unwrap_or_else(|| self.window.clone().upcast());
        let w = Rc::downgrade(self);
        ask.choose(Some(&parent), gio::Cancellable::NONE, move |r| {
            let Some(g) = w.upgrade() else { return };
            match r {
                Ok(1) => {
                    if let Err(err) = invite::keep_elsewhere(&g.paths, &e) {
                        g.record_activity(&format!("calendar: {err:#}"), true);
                    }
                }
                Ok(2) => {
                    let e2 = e.clone();
                    g.invite_job("Sending your answer", move |cfg, paths| thurn_core::send::block_on(invite::send_elsewhere(&cfg, &paths, &e2)));
                }
                _ => {}
            }
            g.ask_elsewhere(rest);
        });
    }
}

pub const CSS: &str = "
.calendar-month .day { border-right: 1px solid alpha(currentColor, 0.10); border-bottom: 1px solid alpha(currentColor, 0.10); padding: 2px; }
.calendar-month .day.weekend { background-color: alpha(currentColor, 0.03); }
.calendar-month .day.other .daynum { opacity: 0.4; }
.calendar-month .daynum { padding: 1px 6px; }
.calendar-month .daynum.today { background-color: #e5484d; color: white; border-radius: 10px; font-weight: bold; }
.chip, .more { padding: 0 4px; min-height: 0; font-size: smaller; }
.chip.allday-chip { background-color: alpha(currentColor, 0.08); }
.allday { min-height: 22px; }
button.cal-action { padding: 2px 4px; min-height: 18px; min-width: 18px; }
.group { font-weight: bold; font-size: smaller; opacity: 0.7; }
.yearmonth { font-weight: bold; color: #e5484d; padding: 0 4px; min-height: 0; }
.yearday { padding: 0; min-height: 0; min-width: 0; font-size: smaller; }
.yearday.busy { font-weight: bold; text-decoration: underline; }
.yearday.today { background-color: #e5484d; color: white; border-radius: 9px; }
.inspector button.link label { color: #3584e4; text-decoration-line: underline; }
.inspector entry.title { font-size: larger; font-weight: bold; }
calendar.mini { font-size: smaller; }
";

#[cfg(test)]
mod time_tests {
    use super::*;

    #[test]
    fn displayed_calendar_days_across_dst() {
        let tz = cal::zone("America/Los_Angeles");
        for day in [(2026, 3, 8), (2026, 11, 1)] {
            let date = Date::new(day.0, day.1, day.2).unwrap();
            let end = cal::midnight(tz, date.tomorrow().unwrap());
            assert_eq!(last_day(end), date);
            assert_eq!(wall_minutes(end, date), 1440);
            let noon = cal::at_local(tz, date.at(12, 0, 0, 0)).unwrap();
            assert_eq!(wall_minutes(noon, date), 720);
        }
    }

    #[test]
    fn short_events_get_room() {
        // Cover events shorter than the minimum visible height.
        let l = day_layout(&[(540, 540), (550, 555), (560, 600)]);
        assert_eq!(l[0], (0, 540, 560, 0, 2));
        assert_eq!(l[1], (1, 550, 570, 1, 2));
        assert_eq!(l[2], (2, 560, 600, 0, 2));
        // Adjacent display boxes can use the full column width.
        let l = day_layout(&[(600, 600), (620, 620)]);
        assert_eq!(l, vec![(0, 600, 620, 0, 1), (1, 620, 640, 0, 1)]);
        // Keep the minimum display height within the day boundary.
        assert_eq!(day_layout(&[(1440, 1440)]), vec![(0, 1420, 1440, 0, 1)]);
    }

    #[test]
    fn typed_times() {
        let t = |h, m| Time::new(h, m, 0, 0).ok();
        for (s, want) in [("14:30", t(14, 30)), ("1430", t(14, 30)), ("2:30 pm", t(14, 30)), ("2:30PM", t(14, 30)), ("2pm", t(14, 0)), ("12 am", t(0, 0)), ("9", t(9, 0)), ("9.15", t(9, 15)), ("nope", None)] {
            assert_eq!(parse_time(s), want, "{s}");
        }
    }
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn stale_edit_stays_open_until_saved() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    let (_app, g, _db, _, _) = test_mailboxes()?;
    let calendar = g.calendar_window();
    wait(|| !calendar.busy.get());
    let edit = gtk::Entry::builder().text("Unsaved edit").build();
    calendar.editor.set_child(Some(&edit));
    calendar.editor.set_visible(true);
    calendar.run_edit("Saving", || Err(graph_calendar::Conflict::Changed.to_string()));
    wait(|| !calendar.busy.get());
    click_dialog("Close");
    assert!(calendar.editor.is_visible() && edit.is_sensitive());
    assert_eq!(edit.text(), "Unsaved edit");
    calendar.run_edit("Saving", || Ok("Saved".into()));
    wait(|| !calendar.busy.get());
    assert!(!calendar.editor.is_visible());
    Ok(())
}

#[test]
#[ignore = "requires the isolated GTK harness with a silent clamd endpoint"]
fn editor_and_closed_jobs_release_widgets() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    use crate::local_pim_test::find;
    let (_app, g, _, _, _) = test_mailboxes()?;
    let acct = g.pim_config().pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_calendar(&acct, &g.paths, "Personal", ""))?;
    let w = g.calendar_window();
    wait(|| w.body.is_mapped() && w.body.width() > 0);
    for _ in 0..20 {
        w.new_event_now();
        LIVE_PENDING.with_borrow(|files| files.upgrade().unwrap().borrow_mut().push(
            ("example".into(), "application/octet-stream".into(), vec![0; 1_000_000])));
        let entry = |name| find(w.editor.upcast_ref(), &|e: &gtk::Entry| e.placeholder_text().as_deref() == Some(name));
        let title = entry("New Event").unwrap().downgrade();
        let time = find(w.editor.upcast_ref(), &|e: &gtk::Entry| e.icon_name(gtk::EntryIconPosition::Secondary).is_some()).unwrap();
        wait(|| time.is_mapped() && time.width() > 0);
        time.emit_by_name::<()>("icon-press", &[&gtk::EntryIconPosition::Secondary]);
        let pop = find(w.editor.upcast_ref(), &|p: &gtk::Popover| p.is_visible()).unwrap();
        pop.popdown();
        let weak = pop.downgrade();
        drop(pop);
        wait(|| weak.upgrade().is_none());
        let field = time.downgrade();
        drop(time);
        let keys = w.editor.child().unwrap().first_child().unwrap().observe_controllers().iter::<glib::Object>()
            .flatten().find_map(|c| c.downcast::<gtk::EventControllerKey>().ok()).unwrap();
        assert!(keys.emit_by_name::<bool>("key-pressed", &[&gtk::gdk::Key::Escape, &0u32, &gtk::gdk::ModifierType::empty()]));
        drop(keys);
        wait(|| title.upgrade().is_none() && field.upgrade().is_none());
        assert_eq!(LIVE_PENDING.with_borrow(|files| files.strong_count()), 0);
    }
    let windows = || gtk::Window::list_toplevels().iter().filter(|w| w.is_visible()).count();
    let count = windows();
    let (tx,rx) = std::sync::mpsc::channel();
    w.run("Saving", || Err("closed calendar error".into()));
    w.run("Next", move || { tx.send(()).unwrap(); Ok("done".into()) });
    w.window.close();
    let other = g.calendar_window();
    wait(|| !w.busy.get());
    rx.try_recv()?;
    assert!(!w.current() && other.current());
    assert_eq!(g.status.text(), "done");
    assert!(g.activity.borrow().iter().any(|e| e.error && e.text == "closed calendar error"));
    assert_eq!(windows(), count);
    assert_ne!(other.status.text(), "done");
    assert_ne!(w.status.text(), "done");

    // Let the isolated harness direct the availability check to a silent daemon.
    let config = g.paths.data_dir.join("silent-clamd.conf");
    assert_eq!(thurn_core::env("CLAMD_CONFIG").as_deref(), Some(config.as_os_str()));
    let daemon = std::net::TcpListener::bind("127.0.0.1:0")?;
    daemon.set_nonblocking(true)?;
    std::fs::write(config, format!("TCPAddr 127.0.0.1\nTCPSocket {}\n", daemon.local_addr()?.port()))?;
    let path = &g.paths.config_file;
    std::fs::write(path, std::fs::read_to_string(path)?.replace("spam='off'", "spam='off'\nvirus='daemon'"))?;
    let check = other.clone();
    let task = glib::spawn_future_local(async move {
        let file = EventAttachment { id: "test".into(), name: "test.pdf".into(),
            kind: "#microsoft.graph.fileAttachment".into(), content_type: None, size: None };
        check.access_exchange_file("test", "event".into(), file, false).await;
    });
    let client = RefCell::new(None);
    wait(|| { *client.borrow_mut() = daemon.accept().ok(); client.borrow().is_some() });
    other.window.close();
    drop(client);
    glib::MainContext::default().block_on(task).unwrap();
    assert!(g.status.text().contains("ClamAV is unavailable"));
    assert!(windows() < count);
    Ok(())
}

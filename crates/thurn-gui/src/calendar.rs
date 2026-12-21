//! Read calendar views from the local cache while background workers synchronize and save edits.

pub(super) mod reminders;
mod editor;
pub(crate) use editor::*;
mod exchange;
mod dialogs;
mod files;
mod sidebar;
mod views;
mod timeline;
use timeline::*;
mod jobs;
mod window;
#[cfg(feature = "dev-shots")]
mod shots;

mod sharing;
mod management;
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

pub struct CalendarWin {
    pub window: gtk::Window,
    gui: Weak<Gui>,
    view: Cell<View>,
    anchor: Cell<Date>,
    timeline_offset: Cell<Option<f64>>,
    back: gtk::Button,
    nav: gtk::Box,
    views: gtk::Box,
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
    jobs: crate::jobs::Serial<Self>,
    toggles: RefCell<Vec<(View, gtk::ToggleButton)>>,
    area: RefCell<Option<gtk::DrawingArea>>,
    hits: RefCell<Vec<Hit>>,
    days: RefCell<Vec<Date>>,
    drag: RefCell<Option<Drag>>,
    ghost: Cell<Option<Ghost>>,
    /// The event popover (or calendar menu) open now: a click anywhere else closes it.
    open_pop: RefCell<Option<gtk::Popover>>,
    editor: gtk::ScrolledWindow,
    guard: RefCell<Option<EventGuard>>,
    editor_calendars: RefCell<Option<Rc<EditorCalendars>>>,
    /// Events shown as chips (month view, all-day rows), for dragging.
    chips: RefCell<std::collections::HashMap<String, Occurrence>>,
    copied: RefCell<Option<Occurrence>>,
    tasks_list: gtk::ListBox,
    tasks_done: gtk::CheckButton,
    /// None is All Tasks. A missing scoped list must never redirect a write.
    task_lists: gtk::DropDown,
    task_scope: Cell<Option<cal::TaskListId>>,
    task_list_ids: RefCell<Vec<cal::TaskListId>>,
    task_destination: gtk::Label,
    updating_lists: Cell<bool>,
    /// The Tasks button and the new-task entry (for the menus).
    tasks_btn: gtk::ToggleButton,
    new_task: gtk::Entry,
}

pub(crate) fn palette(i: usize) -> &'static str {
    const P: [&str; 8] = ["#3b82f6", "#16a34a", "#d97706", "#db2777", "#7c3aed", "#0891b2", "#dc2626", "#65a30d"];
    P[i % P.len()]
}

/// A calendar's color: its own, else one from the palette that stays the same.
fn rgba_of(c: &Calendar) -> gtk::gdk::RGBA {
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

use thurn_core::calendar::input::typed_time as parse_time;

impl CalendarWin {
    fn account_label(&self, key: &str) -> String {
        self.gui().map_or_else(|| key.to_owned(), |g| g.account_label(key))
    }

    fn gui(&self) -> Option<Rc<Gui>> {
        self.gui.upgrade()
    }

    fn colour_of(&self, id: i64) -> gtk::gdk::RGBA {
        let cals = self.cals.borrow();
        cals.iter().find(|c| c.id == id).map(rgba_of).unwrap_or(gtk::gdk::RGBA::BLUE)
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

    pub(crate) fn show_saved_event(self: &Rc<Self>, event: &Occurrence) {
        if self.hidden.borrow().contains(&event.calendar) {
            self.show_calendar(event.calendar, true);
            self.fill_side();
        }
        self.search.set_text("");
        self.anchor.set(event.start.date());
        if !event.all_day {
            self.timeline_offset.set(Some((wall_minutes(event.start, event.start.date()) as f64 / 60. - 1.).max(0.) * HOUR));
        }
        if self.view.get() == View::Year { self.view.set(View::Day); }
        self.redraw();
        let rect = gtk::gdk::Rectangle::new(self.body.width() / 2, 40, 1, 1);
        self.open(event, self.body.upcast_ref(), rect);
    }

    /// Start a new event at the next whole hour today.
    pub(crate) fn new_event_now(self: &Rc<Self>) {
        let now = self.tz.get().now().datetime();
        self.sidebar_date(now.date(), true);
    }

    pub(crate) fn sidebar_date(self: &Rc<Self>, date: Date, create: bool) {
        self.search.set_text("");
        let now = self.tz.get().now().datetime();
        let start = date.at((now.hour() + 1).min(23), 0, 0, 0);
        self.anchor.set(start.date());
        self.redraw();
        if !create { return; }
        let rect = gtk::gdk::Rectangle::new(self.body.width() / 2, 40, 1, 1);
        let body = self.body.clone().upcast::<gtk::Widget>();
        self.new_event(start, start + self.default_len(), false, &body, rect);
    }

    /// Show the Tasks panel (`new`: ready to type one).
    pub(crate) fn show_tasks(&self, new: bool) {
        self.tasks_btn.set_active(true);
        if new && self.new_task.get_visible() {
            self.new_task.grab_focus();
        }
    }

    pub(crate) fn go_today(self: &Rc<Self>) {
        self.search.set_text("");
        self.anchor.set(self.today());
        self.redraw();
    }

    pub(super) fn apply_preferences(self: &Rc<Self>, prefs: &thurn_core::config::CalendarPrefs, collections: bool) {
        let old = self.prefs.replace(prefs.clone());
        if old.day_start != prefs.day_start { self.timeline_offset.set(None); }
        if old.time_format != prefs.time_format { TWELVE.with(|t| t.set(prefs.twelve_hour())); }
        if old.timezone_support != prefs.timezone_support {
            self.zone_selector.set_visible(prefs.timezone_support);
            if !prefs.timezone_support { self.zone_selector.set_selected(0); }
        }
        if old.default_task_list != prefs.default_task_list && !collections { self.fill_tasks(); }
        if collections {
            self.reload();
        } else if old.week_start != prefs.week_start || old.time_format != prefs.time_format
            || old.timezone_support != prefs.timezone_support || old.day_start != prefs.day_start
            || old.day_end != prefs.day_end
        {
            self.redraw();
        }
    }

    pub(crate) fn reload(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        let cfg = g.cfg();
        g.refresh_tasks();
        let cals = cal::visible_calendars(&g.store, &cfg).unwrap_or_default();
        if self.editor.is_visible() && !self.has_event_edits() && let Some(picker) = { let p = self.editor_calendars.borrow(); p.clone() } {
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
        *self.hidden.borrow_mut() = cals.iter().filter(|c| !c.visible).map(|c| c.id).collect();
        *self.cals.borrow_mut() = cals;
        self.fill_side();
        self.redraw();
        self.fill_tasks();
        if self.cals.borrow().is_empty() && !self.jobs.busy() {
            self.status.set_text(if cal::accounts(&cfg).is_empty() {
                "Choose + Calendar and select On this computer, or add a calendar account."
            } else {
                "No calendars yet — Sync to fetch them."
            });
        }
    }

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
        let already_open = self.windows.calendar.borrow().is_some();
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

}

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
    wait(|| !calendar.jobs.busy());
    let edit = gtk::Entry::builder().text("Unsaved edit").build();
    calendar.editor.set_child(Some(&edit));
    calendar.editor.set_visible(true);
    calendar.run_edit("Saving", || Err(graph_calendar::Conflict::Changed.to_string()));
    wait(|| !calendar.jobs.busy());
    click_dialog("Close");
    assert!(calendar.editor.is_visible() && edit.is_sensitive());
    assert_eq!(edit.text(), "Unsaved edit");
    calendar.run_edit("Saving", || Ok("Saved".into()));
    wait(|| !calendar.jobs.busy());
    assert!(!calendar.editor.is_visible());
    Ok(())
}

#[test]
#[ignore = "requires the isolated GTK harness with a silent clamd endpoint"]
fn editor_and_closed_jobs_release_widgets() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    use crate::local_pim_test::find;
    let (_app, g, _, _, _) = test_mailboxes()?;
    let acct = g.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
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
        crate::live::tests::click_dialog("Discard Changes");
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
    wait(|| !w.jobs.busy());
    rx.try_recv()?; // test-only receiver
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
    glib::MainContext::default().block_on(g.reload_config());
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

#[test]
#[ignore = "requires isolated GTK"]
fn new_subscription_updates_cfg() -> anyhow::Result<()> {
    use crate::{live::tests::{test_mailboxes, wait}, local_pim_test::find};
    use std::io::{Read, Write};

    let (_app, g, ..) = test_mailboxes()?;
    let w = g.calendar_window();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let url = format!("http://{}/events.ics", listener.local_addr()?);
    let feed = std::thread::spawn(move || -> std::io::Result<()> {
        let (mut socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        let mut request = [0; 4096];
        let n = socket.read(&mut request)?;
        assert!(request[..n].starts_with(b"GET /events.ics "));
        let body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:test\r\nDTSTART:20270101T120000Z\r\nSUMMARY:Test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    });
    w.new_subscription();
    let dlg = gtk::Window::list_toplevels().into_iter().find(|x|
        x.downcast_ref::<gtk::Window>().is_some_and(|w| w.title().as_deref() == Some("New Calendar Subscription"))).unwrap();
    // Wait for the first allocation and move focus out of the entry before
    // closing, as a real pointer click does. Otherwise the Wayland text input
    // callback may arrive after the entry has been destroyed.
    let subscribe = find(&dlg, &|b: &gtk::Button| b.label().as_deref() == Some("Subscribe")).unwrap();
    wait(|| subscribe.is_mapped() && subscribe.width() > 0);
    find(&dlg, &|e: &gtk::Entry| e.placeholder_text().is_some_and(|s| s.starts_with("webcal"))).unwrap().set_text(&url);
    find(&dlg, &|e: &gtk::Entry| e.placeholder_text().as_deref() == Some("Name")).unwrap().set_text("Test feed");
    subscribe.grab_focus();
    subscribe.emit_clicked();
    wait(|| g.cfg().subscriptions.len() == 1 &&
        find(w.side_cals.upcast_ref(), &|l: &gtk::Label| l.text() == "Test feed").is_some());
    feed.join().unwrap()?;
    assert_eq!(g.cfg().subscriptions[0].url, url);
    let check = find(w.side_cals.upcast_ref(), &|_: &gtk::CheckButton| true).unwrap();
    check.set_active(false);
    let id = w.cals.borrow().iter().find(|c| c.is_subscription()).unwrap().id;
    assert!(w.hidden.borrow().contains(&id));
    w.reload();
    assert!(w.hidden.borrow().contains(&id));
    assert!(w.calendar(id).unwrap().sync_enabled);
    thurn_core::accounts::add_search(&g.paths.config_file, "Saved", "is:read")?;
    glib::MainContext::default().block_on(g.reload_config());
    let disk = thurn_core::config::Config::existing(&g.paths.config_file)?;
    assert_eq!(g.cfg().subscriptions, disk.subscriptions);
    assert_eq!(g.cfg().searches, disk.searches);
    assert!(g.cfg().searches.iter().any(|s| s.name == "Saved"));
    assert_eq!(g.cfg().subscriptions.len(), 1);
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn subscription_edit_keeps_preview() -> anyhow::Result<()> {
    use crate::{live::tests::{test_mailboxes, wait}, local_pim_test::find};
    let (_app, g, db, first, _) = test_mailboxes()?;
    db.store_body(first, 200, b"Subject: Test\r\n\r\nHello")?;
    let id = db.list(&[first])?[0].id;
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
    g.list.go_to(id);
    let buf = g.preview.text.buffer();
    wait(|| buf.text(&buf.start_iter(), &buf.end_iter(), false).contains("Hello"));

    let w = g.calendar_window();
    let url = "https://example.org/feed.ics";
    let file = &g.paths.config_file;
    thurn_core::accounts::add_subscription(file, "Feed", url, Some("#336699"), None)?;
    db.upsert_calendar(cal::SUBSCRIPTIONS, url, "Feed", "#336699", true, false)?;
    glib::MainContext::default().block_on(g.reload_config());
    let feed = w.cals.borrow().iter().find(|c| c.is_subscription()).unwrap().clone();
    // Every sidebar rebuild replaces its first child. Observe actual GTK
    // mutations rather than adding instrumentation to the calendar.
    let children = w.side_cals.observe_children();
    let rebuilds = Rc::new(Cell::new(0));
    let count = rebuilds.clone();
    children.connect_items_changed(move |_, at, _, added| {
        if at == 0 && added > 0 { count.set(count.get() + 1); }
    });
    let preview = g.preview.job.current();
    let generation = g.contacts_generation.get();
    // Simulate the file left by a keyring move without touching the system keyring.
    thurn_core::accounts::add_signature(file)?;
    let remove = [(vec!["auth", "password"], thurn_core::accounts::Value::Remove)];
    thurn_core::accounts::update(file, "first", &remove)?;
    thurn_core::accounts::update(file, "", &[(vec!["calendar", "default_minutes"], thurn_core::accounts::Value::Int(45))])?;
    glib::MainContext::default().block_on(g.reload_config());
    assert_eq!(g.cfg().plain_passwords().len(), 1);
    assert_eq!(g.cfg().signatures.len(), 1);
    assert_eq!(w.prefs.borrow().default_minutes, Some(45));
    assert_eq!(rebuilds.get(), 0);

    w.calendar_info(&feed);
    let dlg = gtk::Window::list_toplevels().into_iter().find(|x|
        x.downcast_ref::<gtk::Window>().is_some_and(|w| w.title().as_deref() == Some("Feed — Info"))).unwrap();
    wait(|| dlg.width() > 1);
    find(&dlg, &|e: &gtk::Entry| e.text() == "Feed").unwrap().set_text("Renamed");
    find(&dlg, &|b: &gtk::Button| b.label().as_deref() == Some("Save")).unwrap().emit_clicked();
    wait(|| !w.jobs.busy());
    assert_eq!(g.cfg().subscriptions[0].name, "Renamed");
    assert!(find(w.side_cals.upcast_ref(), &|l: &gtk::Label| l.text() == "Renamed").is_some());
    assert_eq!(rebuilds.get(), 1);
    assert_eq!(g.contacts_generation.get(), generation);
    assert!(!preview.load(std::sync::atomic::Ordering::Acquire));
    w.window.close();
    g.window.close();
    Ok(())
}

#[test]
#[ignore = "requires GTK and a temporary THURN_HOME"]
fn unsaved_event() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    let (_app, g, _, _, _) = test_mailboxes()?;
    let acct = g.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_calendar(&acct, &g.paths, "Personal", ""))?;
    let w = g.calendar_window();
    wait(|| w.body.is_mapped() && w.body.width() > 0);
    w.new_event_now();
    assert!(!w.has_event_edits());
    let title = crate::local_pim_test::find(w.editor.upcast_ref(), &|e: &gtk::Entry| e.placeholder_text().as_deref() == Some("New Event")).unwrap();
    title.set_text("Unsaved");
    assert!(w.has_event_edits());
    w.new_event_now();
    click_dialog("Keep Editing");
    assert_eq!(title.text(), "Unsaved");
    w.window.close();
    click_dialog("Save");
    wait(|| !w.window.is_visible());
    assert!(!w.editor.get_visible());
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn calendar_workflow() -> anyhow::Result<()> {
    use crate::{live::tests::{click_dialog, test_mailboxes, wait}, local_pim_test::find};
    let (_app, g, db, ..) = test_mailboxes()?;
    let w = g.calendar_window();
    w.show_tasks(true);
    wait(|| w.body.is_mapped());
    assert!(!w.new_task.get_visible());
    let add = find(w.tasks_list.upcast_ref(), &|b: &gtk::Button| b.label().as_deref() == Some("Create Local Task List…")).unwrap();
    add.emit_clicked();
    click_dialog("Cancel");
    let acct = g.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
    for name in ["Team", "Other"] {
        thurn_core::send::block_on(cal::create_collection(&acct, &g.paths, cal::CollectionKind::Mixed, None, name, ""))?;
    }
    let day = w.today();
    let stamp = day.strftime("%Y%m%d");
    let data = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:shared\nSUMMARY:Budget\nDTSTART:{stamp}T100000\nDURATION:PT1H\nRRULE:FREQ=DAILY;COUNT=2\nEND:VEVENT\nEND:VCALENDAR");
    for c in cal::calendars(&db)? {
        thurn_core::send::block_on(cal::import_ics(&g.cfg(), &g.paths, &c, &data))?;
    }
    w.reload();
    assert!(w.new_task.get_visible() && w.task_lists.get_visible());
    let list = &cal::calendars(&db)?[0];
    db.put_event(list.id, "local:task-test", "one",
        "BEGIN:VCALENDAR\nBEGIN:VTODO\nUID:repeat\nSUMMARY:Repeating\nRRULE:FREQ=DAILY\nEND:VTODO\nBEGIN:VTODO\nUID:once\nSUMMARY:Once\nEND:VTODO\nEND:VCALENDAR")?;
    w.reload();
    let check = |enabled: bool| find(w.tasks_list.upcast_ref(), &|b: &gtk::CheckButton| b.is_sensitive() == enabled);
    assert!(check(false).is_some());
    check(true).unwrap().set_active(true);
    wait(|| !w.jobs.busy());
    assert!(check(false).is_some() && check(true).is_none());
    w.tasks_done.set_active(true);
    assert!(check(true).unwrap().is_active());
    w.tasks_done.set_active(false);
    w.show_tasks(false);
    w.tasks_btn.set_active(false);
    w.new_event_now();
    let panel = w.editor.upcast_ref();
    let exp = find(panel, &|e: &gtk::Expander| e.label().as_deref() == Some("More Options")).unwrap();
    assert!(!exp.is_expanded());
    let guest = find(panel, &|e: &gtk::Entry| e.placeholder_text().is_some_and(|s| s.starts_with("Add Invitees"))).unwrap();
    let click = |label: &str| find(panel, &|b: &gtk::Button| b.label().as_deref() == Some(label)).unwrap().emit_clicked();
    assert!(!WidgetExt::is_visible(&guest));
    click("Add Guests");
    assert!(WidgetExt::is_visible(&guest));
    exp.set_expanded(true);
    assert!(!w.has_event_edits());
    click("Cancel");
    w.view.set(View::Month);
    w.redraw();
    w.search.set_text("Budget");
    wait(|| w.back.get_visible());
    assert_eq!(w.back.label().as_deref(), Some("Back to Month"));
    let list = find(w.body.upcast_ref(), &|_: &gtk::ListBox| true).unwrap();
    assert!(list.row_at_index(3).is_some(), "two dates in both calendars");
    w.back.emit_clicked();
    wait(|| !w.back.get_visible());
    assert_eq!((w.view.get(), w.anchor.get()), (View::Month, day));
    w.search.set_text("Budget");
    wait(|| w.back.get_visible());
    let list = find(w.body.upcast_ref(), &|_: &gtk::ListBox| true).unwrap();
    list.emit_by_name::<()>("row-activated", &[&list.row_at_index(0).unwrap()]);
    wait(|| w.editor.is_visible());
    assert!(find(panel, &|l: &gtk::Label| l.text().contains("Pattern from this date")).is_some());
    let title = find(panel, &|e: &gtk::Entry| e.text() == "Budget").unwrap();
    title.set_text("Just once");
    click("Save");
    click_dialog("This Occurrence");
    wait(|| !w.editor.is_visible() && !w.jobs.busy());
    let occ = w.between(day, day + 2.days());
    assert_eq!(occ.iter().filter(|o| o.summary == "Just once").count(), 1);
    assert_eq!(occ.iter().filter(|o| o.summary == "Budget").count(), 3);

    let meeting = data.replace("UID:shared", "UID:guest\nORGANIZER:mailto:organizer@example.org\nATTENDEE;PARTSTAT=ACCEPTED:mailto:first@example.org");
    let c = cal::calendars(&db)?.remove(0);
    thurn_core::send::block_on(cal::import_ics(&g.cfg(), &g.paths, &c, &meeting))?;
    w.reload();
    let event = w.between(day, day + 2.days()).into_iter().find(|o| o.uid == "guest").unwrap();
    w.show_saved_event(&event);
    wait(|| w.editor.is_visible());
    let label = find(panel, &|l: &gtk::Label| l.text().contains("Organizer ·")).unwrap().text();
    assert!(label.contains("organizer@example.org") && label.contains("Reply as · first@example.org") && label.contains("Your answer · accepted"));
    let notify = find(panel, &|b: &gtk::CheckButton| b.label().as_deref() == Some("Send a response email to the organizer")).unwrap();
    notify.set_active(false);
    assert!(find(panel, &|l: &gtk::Label| l.text().contains("without emailing")).is_some());
    click("Decline");
    click_dialog("Cancel");
    assert!(w.editor.is_visible() && !w.jobs.busy());
    click("Cancel");
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn calendar_import_review() -> anyhow::Result<()> {
    use crate::{live::tests::{test_mailboxes, wait}, local_pim_test::find};
    let (_app, g, db, ..) = test_mailboxes()?;
    let acct = g.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
    for name in ["A", "B"] {
        thurn_core::send::block_on(cal::create_calendar(&acct, &g.paths, name, ""))?;
    }
    let cals = cal::calendars(&db)?;
    let contents = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:same\nSUMMARY:Existing\nDTSTART:20270210T120000Z\nEND:VEVENT\nEND:VCALENDAR";
    thurn_core::send::block_on(cal::import_ics(&g.cfg(), &g.paths, &cals[0], contents))?;
    let path = g.paths.data_dir.join("review.ics");
    std::fs::write(&path, contents)?;
    let w = g.calendar_window();
    w.open_calendar_file(&gio::File::for_path(&path));
    let dialog = || gtk::Window::list_toplevels().into_iter().find(|win|
        win.downcast_ref::<gtk::Window>().is_some_and(|win| win.title().as_deref() == Some("Import Calendar")));
    wait(|| dialog().is_some());
    let dlg = dialog().unwrap();
    let button = |label: &str| find(&dlg, &|b: &gtk::Button| b.is_sensitive() && b.label().as_deref() == Some(label));
    wait(|| button("Import and Replace").is_some());
    find(&dlg, &|_: &gtk::DropDown| true).unwrap().set_selected(1);
    wait(|| button("Import").is_some());
    button("Import").unwrap().emit_clicked();
    wait(|| !w.jobs.busy());
    assert!(cal::export_ics(&db, &cals[1])?.contains("Existing"));
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn calendar_management() -> anyhow::Result<()> {
    use crate::{live::tests::{test_mailboxes, wait}, local_pim_test::find};
    let (_app, g, db, ..) = test_mailboxes()?;
    let acct = g.cfg().pim_account(thurn_core::config::LOCAL_PIM)?;
    let both = thurn_core::send::block_on(cal::create_collection(&acct, &g.paths, cal::CollectionKind::Mixed, None, "Both", ""))?;
    let w = g.calendar_window();
    w.show_tasks(true);
    wait(|| w.body.is_mapped());
    let dialog = |title: &str| gtk::Window::list_toplevels().into_iter().find(|win|
        win.downcast_ref::<gtk::Window>().is_some_and(|win| win.title().as_deref() == Some(title) && win.is_visible())).unwrap();
    w.manage_collections();
    let dlg = dialog("Manage Calendars and Lists");
    let check = |title: &str| find(&dlg, &|b: &gtk::CheckButton| b.label().as_deref() == Some(title)).unwrap();
    check("Show events").set_active(false);
    assert!(!cal::calendars(&db)?[0].visible && both.tasks_visible(&db)?);
    check("Show tasks").set_active(false);
    check("Show events").set_active(true);
    assert!(cal::calendars(&db)?[0].visible && !both.tasks_visible(&db)?);
    check("Show tasks").set_active(true);
    find(&dlg, &|b: &gtk::Button| b.label().as_deref() == Some("New Task List…")).unwrap().emit_clicked();
    let dlg = dialog("New Task List");
    find(&dlg, &|_: &gtk::Entry| true).unwrap().set_text("Errands");
    let create = find(&dlg, &|b: &gtk::Button| b.label().as_deref() == Some("Create List")).unwrap();
    assert!(create.is_sensitive());
    create.emit_clicked();
    wait(|| !w.jobs.busy());
    let list = cal::calendars(&db)?.into_iter().find(|c| c.name == "Errands").unwrap();
    assert!(list.has_tasks() && !list.has_events());
    assert_eq!(w.task_scope.get(), Some(list.task_list_id()));
    assert!(w.task_destination.text().contains("Errands"));
    w.add_task("Pick up groceries");
    wait(|| !w.jobs.busy());
    assert!(cal::export_ics(&db, &list)?.contains("Pick up groceries"));
    w.task_lists.set_selected(0);
    assert!(w.task_scope.get().is_none());
    w.task_lists.set_selected(1);
    assert_eq!(w.task_scope.get(), Some(w.task_list_ids.borrow()[0]));
    w.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn calendar_sync_controls() -> anyhow::Result<()> {
    use crate::{live::tests::{test_mailboxes, wait}, local_pim_test::find};
    let (_app, g, db, ..) = test_mailboxes()?;
    let id = db.upsert_calendar("first", "https://example.org/home/list/", "Project", "", false, false)?;
    let mut cfg = (*g.cfg()).clone();
    cfg.accounts[0].cal = Some(Default::default());
    cfg.calendar.default_calendar = Some(cal::calendars(&db)?[0].preference_key());
    *g.cfg.borrow_mut() = std::sync::Arc::new(cfg);
    let w = g.calendar_window();
    wait(|| w.body.is_mapped());
    let manage = || {
        w.manage_collections();
        gtk::Window::list_toplevels().into_iter().find(|win| win.downcast_ref::<gtk::Window>()
            .is_some_and(|win| win.title().as_deref() == Some("Manage Calendars and Lists") && win.is_visible())).unwrap()
    };
    let dlg = manage();
    assert!(find(&dlg, &|b: &gtk::Button| b.label().as_deref() == Some("Pause Sync…")).is_some());
    assert!(find(&dlg, &|b: &gtk::Button| b.label().as_deref() == Some("Unsubscribe…")).is_none());
    let check = find(&dlg, &|b: &gtk::CheckButton| b.label().as_deref() == Some("Show events")).unwrap();
    check.set_active(false);
    assert!(w.hidden.borrow().contains(&id) && w.cals.borrow().len() == 1);
    dlg.downcast::<gtk::Window>().unwrap().close();
    db.set_calendar_sync(&cal::calendars(&db)?[0], false)?;
    w.reload();
    assert!(w.cals.borrow().is_empty());
    let dlg = manage();
    assert!(find(&dlg, &|b: &gtk::Button| b.label().as_deref() == Some("Resume Sync")).is_some());
    assert!(find(&dlg, &|b: &gtk::Label| b.text().contains("Default event calendar unavailable")).is_some());
    w.window.close();
    Ok(())
}

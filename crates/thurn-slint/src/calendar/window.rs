//! Calendar window: toolbar, navigation and reload.
use super::{editor, feed, jobs, sidebar, tasks, timeline, ui, views};
use crate::Gui;
use jiff::{SignedDuration, Timestamp, ToSpan, civil::Date};
use slint::{ComponentHandle, Model};
use std::time::Duration;
use thurn_app::{config::CalendarPrefs, events::layout::wall_minutes, runtime};
use thurn_pim::{calendar::{self as cal, Occurrence, Tz}, graph_calendar, invite};

pub fn screen(g: &Gui) -> Option<ui::CalendarWindow> { g.calendar.window.borrow().as_ref().map(ComponentHandle::clone_strong) }

pub fn status(g: &Gui, text: &str) { if let Some(w) = screen(g) { w.set_status(text.into()); } }

fn local_zone() -> String {
    format!("Local ({})", cal::local_zone().map_or("this computer", |z| z.name()))
}

pub fn show(g: &Gui) {
    let open = g.calendar.frame.borrow().clone();
    if let Some(frame) = open {
        // Another client may have added a calendar since this window was shown.
        if !jobs::busy(g) && !editor::has_edits(g) { load_window(g); }
        return frame.present();
    }
    let window = match ui::CalendarWindow::new() {
        Ok(window) => window,
        Err(e) => return log::error!("cannot open the calendar: {e}"),
    };
    let state = &g.calendar;
    state.view.set(ui::View::Week);
    state.tz.set(Tz::LOCAL);
    state.anchor.set(feed::today(g));
    state.task_scope.set(None);
    state.scroll_to.set(Some(timeline::work_start(g)));
    window.set_zone(local_zone().into());
    window.set_zones_visible(feed::prefs(g).timezone_support);
    bind(g, &window);
    views::bind(g, &window);
    timeline::bind(g, &window);
    sidebar::bind(g, &window);
    tasks::bind(g, &window);
    state.window.replace(Some(window.clone_strong()));
    // Fill first, so the first picture is complete.
    let frame = g.adopt(&window, None, false);
    frame.workspace();
    state.frame.replace(Some(frame.clone()));
    let weak = g.weak();
    *frame.may_close.borrow_mut() = Some(std::rc::Rc::new(move || {
        let Some(g) = weak.upgrade() else { return true };
        if !editor::has_edits(&g) { return true; }
        editor::leave(&g, |g| { let frame = g.calendar.frame.borrow().clone(); if let Some(f) = frame { f.close(); } });
        false
    }));
    let weak = g.weak();
    frame.on_closed(move || if let Some(g) = weak.upgrade() {
        editor::calendar_closed(&g);
        g.calendar.frame.take();
        g.calendar.window.take();
    });
    load_window(g);
    frame.present();
    let cfg = g.cfg();
    if (!cal::accounts(&cfg).is_empty() || !cfg.subscriptions.is_empty()) && g.calendar_sync.request_view() {
        status(g, if g.network.online() { "Syncing…" } else { "Offline · Sync will resume on reconnect" });
    }
}

/// Calendar data changed. Refresh both views, even if Calendar is closed.
pub fn reload(g: &Gui) {
    g.refresh_tasks();
    load_window(g);
}

// Merely opening Calendar must not rebuild the Tasks agenda that launched it.
fn load_window(g: &Gui) {
    let state = &g.calendar;
    if state.window.borrow().is_none() { return; }
    let cfg = g.cfg();
    let cals = cal::visible_calendars(&g.store, &cfg).unwrap_or_default();
    state.object_range.set(None);
    state.task_objects.replace(cal::lookup(&g.store, &cals, cal::Lookup::Tasks).unwrap_or_else(|e| {
        log::warn!("Loading tasks: {e:#}");
        Vec::new()
    }));
    state.hidden.replace(cals.iter().filter(|c| !c.visible).map(|c| c.id).collect());
    let empty = cals.is_empty();
    state.cals.replace(cals);
    super::work::load(g);
    editor::calendars_changed(g);
    sidebar::fill(g);
    views::redraw(g);
    tasks::fill(g);
    if empty && !jobs::busy(g) {
        status(g, if cal::accounts(&cfg).is_empty() {
            "Choose + Calendar and select On this computer, or add a calendar account."
        } else {
            "No calendars yet — Sync to fetch them."
        });
    }
}

/// Save whether the calendar's events are shown. The caller redraws.
pub fn show_calendar(g: &Gui, id: i64, on: bool) {
    if let Err(e) = g.store.set_calendar_visible(id, on) {
        g.set_status(&format!("Could not save calendar visibility: {e}"), true);
    }
    g.refresh_tasks();
    let mut hidden = g.calendar.hidden.borrow_mut();
    if on { hidden.remove(&id); } else { hidden.insert(id); }
}

fn clear_search(g: &Gui) { if let Some(w) = screen(g) { w.set_search("".into()); } }

/// Go to an event and open it.
pub fn show_saved_event(g: &Gui, event: &Occurrence) {
    show(g);
    open_event(g, event);
}

// The caller has already loaded and raised Calendar for the lookup.
fn open_event(g: &Gui, event: &Occurrence) {
    let state = &g.calendar;
    let hidden = state.hidden.borrow().contains(&event.calendar);
    if hidden {
        show_calendar(g, event.calendar, true);
        sidebar::fill(g);
    }
    clear_search(g);
    state.anchor.set(event.start.date());
    if !event.all_day {
        state.scroll_to.set(Some((wall_minutes(event.start, event.start.date()) as f32 / 60. - 1.).max(0.)));
    }
    if state.view.get() == ui::View::Year { state.view.set(ui::View::Day); }
    views::redraw(g);
    editor::open(g, event, -1);
}

/// Look the event up again, since it may have changed after it was listed.
pub fn show_occurrence(g: &Gui, id: i64, uid: &str, instant: Timestamp) {
    show(g);
    let zone = g.calendar.tz.get();
    let (start, end) = (zone.display(instant), zone.display(instant + SignedDuration::from_secs(1)));
    let event = feed::calendar(g, id).and_then(|c| {
        let objects = cal::lookup(&g.store, &[c], cal::Lookup::Uid(uid)).ok()?;
        cal::occurrences(&objects, start, end).into_iter().find(|o| o.uid == uid && o.start.instant == instant)
    });
    match event {
        Some(event) => open_event(g, &event),
        None => status(g, "This event has moved or is no longer available."),
    }
}

/// Open the stored event of an invitation. False when it is gone.
pub fn show_invitation(g: &Gui, calendar: i64, id: i64, invitation: &invite::Invite) -> bool {
    show(g);
    let event = feed::calendar(g, calendar).and_then(|c| {
        let objects = cal::lookup(&g.store, std::slice::from_ref(&c), cal::Lookup::Uid(&invitation.uid)).ok()?;
        // Exchange may have supplied the original since the mail banner was drawn.
        let object = objects.iter().find(|o| o.id == id).or_else(|| {
            objects.iter().find(|o| graph_calendar::is_graph(&c) && graph_calendar::imported_copies(&g.store, o)
                .is_ok_and(|copies| copies.iter().any(|copy| copy.id == id)))
        })?;
        invite::saved_occurrence(invitation, object, g.calendar.tz.get())
    });
    match event {
        Some(event) => { open_event(g, &event); true }
        None => { status(g, "This event is no longer available in the selected calendar."); false }
    }
}

pub fn go_today(g: &Gui) {
    clear_search(g);
    today(g);
}

fn today(g: &Gui) {
    g.calendar.anchor.set(feed::today(g));
    views::redraw(g);
}

pub fn new_event_now(g: &Gui) { show_date(g, feed::today(g), true); }

pub fn show_date(g: &Gui, date: Date, create: bool) {
    clear_search(g);
    g.calendar.anchor.set(date);
    views::redraw(g);
    if !create { return; }
    let start = date.at((g.calendar.tz.get().now().datetime().hour() + 1).min(23), 0, 0, 0);
    editor::new_event(g, start, start + feed::default_len(g), false);
}

fn step(g: &Gui, by: i32) {
    let day = g.calendar.anchor.get();
    g.calendar.anchor.set(match g.calendar.view.get() {
        ui::View::Day => day + by.days(),
        ui::View::Week => day + by.weeks(),
        ui::View::Month => day + by.months(),
        ui::View::Year => day + by.years(),
    });
    views::redraw(g);
}

pub fn settings_changed(g: &Gui, old: &CalendarPrefs, collections: bool) {
    let Some(w) = screen(g) else { return };
    let new = feed::prefs(g);
    if old.day_start != new.day_start { g.calendar.scroll_to.set(Some(timeline::work_start(g))); }
    if old.timezone_support != new.timezone_support {
        w.set_zones_visible(new.timezone_support);
        if !new.timezone_support {
            w.set_zone(local_zone().into());
            g.calendar.tz.set(Tz::LOCAL);
        }
    }
    if collections { return reload(g); }
    if old.default_task_list != new.default_task_list { tasks::fill(g); }
    if (&old.week_start, &old.time_format, old.timezone_support, old.day_start, old.day_end)
        != (&new.week_start, &new.time_format, new.timezone_support, new.day_start, new.day_end) { views::redraw(g); }
}

fn bind(g: &Gui, window: &ui::CalendarWindow) {
    let weak = g.weak();
    window.on_pick_view(move |view| if let Some(g) = weak.upgrade() {
        g.calendar.view.set(view);
        views::redraw(&g);
    });
    let weak = g.weak();
    window.on_step(move |by| if let Some(g) = weak.upgrade() { step(&g, by); });
    let weak = g.weak();
    window.on_today(move || if let Some(g) = weak.upgrade() { today(&g); });
    let weak = g.weak();
    window.on_add(move |key| if let Some(g) = weak.upgrade() {
        let day = g.calendar.anchor.get();
        let hour = if !key && day == feed::today(&g) { (g.calendar.tz.get().now().datetime().hour() + 1).min(23) } else { 9 };
        let at = day.at(hour, 0, 0, 0);
        editor::new_event(&g, at, at + feed::default_len(&g), false);
    });
    let weak = g.weak();
    window.on_searched(move || {
        let weak = weak.clone();
        let Some(text) = weak.upgrade().and_then(|g| screen(&g)).map(|w| w.get_search()) else { return };
        runtime::spawn(async move {
            // Ten years are read per search, so wait for a pause in typing.
            if !text.is_empty() { runtime::sleep(Duration::from_millis(150)).await; }
            if let Some(g) = weak.upgrade() && screen(&g).is_some_and(|w| w.get_search() == text) { views::redraw(&g); }
        });
    });
    let weak = g.weak();
    window.on_activity(move || if let Some(g) = weak.upgrade() { super::activity::show(&g); });
    let weak = g.weak();
    window.on_pick_zone(move |name| if let Some(g) = weak.upgrade() {
        g.calendar.tz.set(if name == local_zone() { Tz::LOCAL } else { cal::zone(&name) });
        views::redraw(&g);
    });
    editor::fields(window);
    crate::addresses!(crate::ui::calendar, g, window);
    calendar_zones(window);
}

pub(super) fn calendar_zones(window: &ui::CalendarWindow) {
    let fields = window.global::<ui::Fields>();
    fields.set_zones(zones(""));
    let w = window.as_weak();
    fields.on_find_zones(move |text| if let Some(w) = w.upgrade() { w.global::<ui::Fields>().set_zones(zones(&text)); });
    let w = window.as_weak();
    fields.on_zone_row(move |zone| w.upgrade().and_then(|w| w.global::<ui::Fields>().get_zones().iter().position(|z| z == zone)).unwrap_or(0) as i32);
}

fn zones(text: &str) -> slint::ModelRc<slint::SharedString> {
    let text = text.to_lowercase();
    views::strings(std::iter::once(local_zone()).chain(cal::zone_names().into_iter().map(str::to_owned)).filter(|z| z.to_lowercase().contains(&text)))
}

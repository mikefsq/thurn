//! Calendars and events behind the views.
use super::ui;
use crate::Gui;
use jiff::{SignedDuration, civil::{Date, Time}};
use slint::{Color, SharedString};
use thurn_app::{config::{CalendarPrefs, LOCAL_PIM}, events::{feed, layout::last_day, text::{describe, hm}}};
use thurn_pim::calendar::{self as cal, Calendar, CalendarTime, Object, Occurrence};

pub fn prefs(g: &Gui) -> CalendarPrefs { g.cfg().calendar.clone() }

pub fn today(g: &Gui) -> Date { g.calendar.tz.get().now().date() }

pub fn midnight(g: &Gui, day: Date) -> CalendarTime { cal::midnight(g.calendar.tz.get(), day) }

/// Name of the shown zone for new events. None when the system zone has no name.
pub fn tz_name(g: &Gui) -> Option<String> {
    let zone = g.calendar.tz.get();
    if zone.is_local() { cal::local_zone().map(|z| z.name().to_owned()) } else { Some(zone.name().to_owned()) }
}

pub fn default_len(g: &Gui) -> SignedDuration { SignedDuration::from_mins(prefs(g).default_minutes.unwrap_or(60).max(5)) }

pub fn calendar(g: &Gui, id: i64) -> Option<Calendar> { g.calendar.cals.borrow().iter().find(|c| c.id == id).cloned() }

/// Name with its account.
pub fn calendar_label(g: &Gui, c: &Calendar) -> String {
    let account = if c.is_subscription() { "Subscription".into() } else { g.account_label(&c.account) };
    format!("{} ({account})", c.display_label())
}

pub fn parse_colour(hex: &str) -> Color {
    let part = |i| hex.get(i..i + 2).and_then(|s| u8::from_str_radix(s, 16).ok());
    match (part(1), part(3), part(5)) {
        (Some(r), Some(g), Some(b)) => Color::from_rgb_u8(r, g, b),
        _ => Color::from_rgb_u8(0, 0, 255),
    }
}

pub fn colour(g: &Gui, id: i64) -> Color {
    g.calendar.cals.borrow().iter().find(|c| c.id == id).map_or(Color::from_rgb_u8(0, 0, 255), |c| parse_colour(&feed::colour_of(c)))
}

/// Objects behind [from, to), read once per range.
pub fn load_range(g: &Gui, from: CalendarTime, to: CalendarTime) {
    let state = &g.calendar;
    if state.object_range.get() == Some((from, to)) { return; }
    let found = cal::lookup(&g.store, &state.cals.borrow(), cal::Lookup::Range(from, to));
    match found {
        Ok(objects) => {
            state.objects.replace(objects);
            state.object_range.set(Some((from, to)));
        }
        Err(e) => {
            state.objects.borrow_mut().clear();
            state.object_range.set(None);
            super::status(g, "Could not load calendar events.");
            log::warn!("Loading calendar events: {e:#}");
        }
    }
}

/// Events of the shown calendars on the days [from, to), in the shown zone.
pub fn between(g: &Gui, from: Date, to: Date) -> Vec<Occurrence> {
    let (from, to) = (midnight(g, from), midnight(g, to));
    load_range(g, from, to);
    let hidden = g.calendar.hidden.borrow();
    cal::occurrences(&g.calendar.objects.borrow(), from, to).into_iter().filter(|o| !hidden.contains(&o.calendar)).collect()
}

pub fn read_only(g: &Gui, id: i64) -> bool { calendar(g, id).is_none_or(|c| !c.can_edit()) }

/// The stored event, if it can still be changed.
pub fn editable(g: &Gui, o: &Occurrence) -> Option<(Object, Calendar)> {
    let object = g.calendar.objects.borrow().iter().find(|x| x.calendar == o.calendar && x.url == o.url).cloned()?;
    Some((object, calendar(g, o.calendar).filter(Calendar::can_edit)?))
}

/// Remember a drawn event. Its `id` lasts until the next redraw.
pub fn remember(g: &Gui, o: &Occurrence) -> i32 {
    let mut shown = g.calendar.shown.borrow_mut();
    shown.push(o.clone());
    shown.len() as i32 - 1
}

pub fn shown(g: &Gui, id: i32) -> Option<Occurrence> { g.calendar.shown.borrow().get(usize::try_from(id).ok()?).cloned() }

/// Title on one line.
pub fn line(text: &str) -> SharedString { text.replace(['\n', '\r'], " ").into() }

pub fn chip(g: &Gui, o: &Occurrence) -> ui::Chip {
    ui::Chip {
        id: remember(g, o),
        title: line(&o.summary),
        time: if o.all_day { "".into() } else { o.start.strftime(hm()).to_string().into() },
        tip: describe(o).into(),
        colour: colour(g, o.calendar),
        all_day: o.all_day,
        can_move: !read_only(g, o.calendar),
        can_add: calendar(g, o.calendar).is_some_and(|c| c.can_add()),
    }
}

/// Every day the event touches.
pub fn last_shown(o: &Occurrence) -> Date { if o.all_day { last_day(o.end) } else { o.end.date() } }

pub fn is_local(account: &str) -> bool { account == LOCAL_PIM }

pub fn at(g: &Gui, day: Date, minutes: i64) -> Option<CalendarTime> {
    cal::at_local(g.calendar.tz.get(), day.to_datetime(Time::MIN) + SignedDuration::from_mins(minutes))
}

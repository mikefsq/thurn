//! Calendars, events and tasks as plain rows, for a desktop calendar.
use crate::{Paths, calendar::{self as cal, Calendar, Tz}, config::Config, store::Store};
use jiff::civil::Date;
use std::collections::HashSet;

/// Plasma asks for about six weeks. Refuse requests that would scan years.
pub(crate) const MAX_DAYS: i32 = 400;

/// Day, ID, title, start, end (Unix seconds), all day, location, colour, kind.
pub type Row = (String, String, String, i64, i64, bool, String, String, u32);

pub(crate) const EVENT: u32 = 0;

pub(crate) const TASK: u32 = 1;

/// ID, name, account, colour, whether it holds tasks, whether Thurn shows it.
/// A collection with both events and tasks has one entry for each.
pub type Entry = (String, String, String, String, bool, bool);

/// The calendars ticked in Thurn, or a client's own selection of entry IDs.
pub enum Choice {
    Thurn,
    Only(HashSet<String>),
}

/// Stable across restarts and database rebuilds, so clients can save it.
pub(crate) fn entry_id(c: &Calendar, tasks: bool) -> String {
    format!("{}/{}", if tasks { "tasks" } else { "events" }, c.task_list_id().id)
}

pub fn shown(db: &Store, c: &Calendar, tasks: bool) -> anyhow::Result<bool> {
    if tasks { c.tasks_visible(db) } else { Ok(c.visible) }
}

pub fn colour_of(c: &Calendar) -> String {
    if c.color.len() == 7 { c.color.clone() } else { super::text::palette(c.id as usize).to_owned() }
}

pub fn entries(paths: &Paths, cfg: &Config) -> anyhow::Result<Vec<Entry>> {
    let db = Store::open_reader(paths)?;
    let calendars = cal::visible_calendars(&db, cfg)?;
    let mut accounts: Vec<&str> = Vec::new();
    for c in &calendars {
        if !accounts.contains(&c.account.as_str()) {
            accounts.push(&c.account);
        }
    }
    let mut out = Vec::new();
    for account in accounts {
        let label = if account == cal::SUBSCRIPTIONS { "Subscriptions" } else { cfg.account_label(account) };
        for tasks in [false, true] {
            for c in calendars.iter().filter(|c| c.account == account && if tasks { c.has_tasks() } else { c.has_events() }) {
                out.push((entry_id(c, tasks), c.display_label(), label.to_owned(), colour_of(c), tasks, shown(&db, c, tasks)?));
            }
        }
    }
    Ok(out)
}

pub fn rows(paths: &Paths, cfg: &Config, first: Date, last: Date, choice: &Choice) -> anyhow::Result<Vec<Row>> {
    anyhow::ensure!(first <= last && (last - first).get_days() < MAX_DAYS, "Request at most {MAX_DAYS} days");
    let db = Store::open_reader(paths)?;
    let calendars = cal::visible_calendars(&db, cfg)?;
    let from = cal::midnight(Tz::LOCAL, first);
    let until = cal::midnight(Tz::LOCAL, last.tomorrow()?);
    let chosen = |tasks: bool| -> anyhow::Result<Vec<Calendar>> {
        let mut out = Vec::new();
        for c in calendars.iter().filter(|c| if tasks { c.has_tasks() } else { c.has_events() }) {
            if match choice { Choice::Thurn => shown(&db, c, tasks)?, Choice::Only(ids) => ids.contains(&entry_id(c, tasks)) } {
                out.push(c.clone());
            }
        }
        Ok(out)
    };
    let colour = |id: i64| calendars.iter().find(|c| c.id == id).map_or_else(String::new, colour_of);
    let mut out = Vec::new();
    let events = chosen(false)?;
    let objects = cal::lookup(&db, &events, cal::Lookup::Range(from, until))?;
    for o in cal::agenda(&objects, &events, cfg, from, until) {
        let hidden = o.private || cfg.calendar.private_reminders;
        let id = format!("{}/{}/{}", o.calendar, o.uid, o.instance.unwrap_or(o.start.instant.as_second()));
        let title = if hidden { "Private event".to_owned() } else { o.summary.clone() };
        let location = if hidden { String::new() } else { o.location.clone() };
        for day in days(o.start, o.end, first, last) {
            out.push((day.to_string(), id.clone(), title.clone(), o.start.instant.as_second(),
                      o.end.instant.as_second(), o.all_day, location.clone(), colour(o.calendar), EVENT));
        }
    }
    let lists = chosen(true)?;
    let objects = cal::lookup(&db, &lists, cal::Lookup::Tasks)?;
    for t in cal::tasks(&lists, &objects) {
        if t.done || t.cancelled {
            continue;
        }
        let Some(due) = t.due() else { continue };
        let day = due.date();
        if day < first || day > last {
            continue;
        }
        let at = due.instant.as_second();
        out.push((day.to_string(), format!("task/{}", t.binding.id), t.summary.clone(), at, at,
                  !t.due_has_time(), String::new(), colour(t.calendar), TASK));
    }
    Ok(out)
}

/// Local days covered by [start, end), clipped to the request. An event that
/// ends at midnight does not cover the next day.
pub fn days(start: cal::CalendarTime, end: cal::CalendarTime, first: Date, last: Date) -> Vec<Date> {
    let begin = start.in_zone(Tz::LOCAL).date();
    let finish = if end > start { (end - jiff::SignedDuration::from_secs(1)).in_zone(Tz::LOCAL).date() } else { begin };
    let mut day = begin.max(first);
    let mut out = Vec::new();
    while day <= finish.min(last) {
        out.push(day);
        let Ok(next) = day.tomorrow() else { break };
        day = next;
    }
    out
}

#[cfg(test)]
fn at(d: Date, h: i8) -> cal::CalendarTime {
    Tz::LOCAL.display(cal::midnight(Tz::LOCAL, d).instant + jiff::SignedDuration::from_hours(h.into()))
}

#[test]
fn rows_cover_each_local_day_within_the_request() {
    use jiff::civil::date;
    let (a, b) = (date(2027, 3, 1), date(2027, 3, 31));
    // A timed event, an all-day event that ends at the next midnight, a
    // three-day event and one ending at midnight.
    assert_eq!(days(at(date(2027, 3, 5), 9), at(date(2027, 3, 5), 10), a, b), [date(2027, 3, 5)]);
    assert_eq!(days(at(date(2027, 3, 5), 0), at(date(2027, 3, 6), 0), a, b), [date(2027, 3, 5)]);
    assert_eq!(days(at(date(2027, 3, 5), 0), at(date(2027, 3, 8), 0), a, b),
               [date(2027, 3, 5), date(2027, 3, 6), date(2027, 3, 7)]);
    assert_eq!(days(at(date(2027, 3, 5), 22), at(date(2027, 3, 6), 0), a, b), [date(2027, 3, 5)]);
    assert_eq!(days(at(date(2027, 3, 5), 22), at(date(2027, 3, 6), 1), a, b), [date(2027, 3, 5), date(2027, 3, 6)]);
    // Zero length, and clipping at both ends of the request.
    assert_eq!(days(at(date(2027, 3, 5), 9), at(date(2027, 3, 5), 9), a, b), [date(2027, 3, 5)]);
    assert_eq!(days(at(date(2027, 2, 27), 0), at(date(2027, 3, 3), 0), a, b), [date(2027, 3, 1), date(2027, 3, 2)]);
    assert_eq!(days(at(date(2027, 3, 30), 0), at(date(2027, 4, 9), 0), a, b), [date(2027, 3, 30), date(2027, 3, 31)]);
    assert!(days(at(date(2027, 4, 2), 0), at(date(2027, 4, 3), 0), a, b).is_empty());
}

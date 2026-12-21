//! Read-only calendar service for desktop shells, such as Plasma's clock.
//!
//! `GetEvents` returns one row for each local day an event or task deadline
//! falls on, so a client can show the rows without interpreting iCalendar.
//! `ListCalendars` names the calendars and task lists a client can offer.
//! `Changed` is emitted when the calendar cache or the ticked calendars may have changed.
use super::*;
use jiff::civil::Date;
use std::collections::HashSet;
use thurn_core::calendar::{self as cal, Calendar, Tz};
use thurn_core::{Paths, config::Config, store::Store};

pub(crate) const PATH: &str = "/dev/thurn/Mail/Calendar";
const INTERFACE: &str = "dev.thurn.Calendar1";
const XML: &str = r#"<node>
  <interface name="dev.thurn.Calendar1">
    <method name="ListCalendars">
      <arg name="calendars" type="a(ssssbb)" direction="out"/>
    </method>
    <method name="GetEvents">
      <arg name="first_day" type="s" direction="in"/>
      <arg name="last_day" type="s" direction="in"/>
      <arg name="follow_thurn" type="b" direction="in"/>
      <arg name="calendars" type="as" direction="in"/>
      <arg name="rows" type="a(sssxxbssu)" direction="out"/>
    </method>
    <signal name="Changed"/>
  </interface>
</node>"#;
/// Plasma asks for about six weeks. Refuse requests that would scan years.
const MAX_DAYS: i32 = 400;

/// Day, ID, title, start, end (Unix seconds), all day, location, colour, kind.
type Row = (String, String, String, i64, i64, bool, String, String, u32);
const EVENT: u32 = 0;
const TASK: u32 = 1;

/// ID, name, account, colour, whether it holds tasks, whether Thurn shows it.
/// A collection with both events and tasks has one entry for each.
type Entry = (String, String, String, String, bool, bool);

enum Request {
    List,
    Events { first: Date, last: Date, choice: Choice },
}

/// The calendars ticked in Thurn, or a client's own selection of entry IDs.
enum Choice {
    Thurn,
    Only(HashSet<String>),
}

fn request(method: &str, params: &glib::Variant) -> Option<Request> {
    if method == "ListCalendars" {
        return Some(Request::List);
    }
    let (first, last, follow, ids) = params.get::<(String, String, bool, Vec<String>)>()?;
    let choice = if follow { Choice::Thurn } else { Choice::Only(ids.into_iter().collect()) };
    Some(Request::Events { first: first.parse().ok()?, last: last.parse().ok()?, choice })
}

/// Export the service on the application's own bus name.
pub(crate) fn register(gui: &Rc<Gui>) {
    let Some(app) = gui.window.application() else { return };
    // Demo windows and independent test profiles must not answer for the user's calendar.
    if app.flags().contains(gio::ApplicationFlags::NON_UNIQUE) {
        return;
    }
    let Some(bus) = app.dbus_connection() else { return };
    let interface = gio::DBusNodeInfo::for_xml(XML)
        .ok()
        .and_then(|node| node.lookup_interface(INTERFACE));
    let Some(interface) = interface else { return };
    let weak = gui.weak.clone();
    let result = bus
        .register_object(PATH, &interface)
        .method_call(move |_, _, _, _, method, params, reply| {
            let Some(g) = weak.upgrade() else {
                return reply.return_dbus_error("org.freedesktop.DBus.Error.Failed", "Thurn is closing");
            };
            let Some(request) = request(method, &params) else {
                return reply.return_dbus_error("org.freedesktop.DBus.Error.InvalidArgs", "Expected two dates (YYYY-MM-DD)");
            };
            let (paths, cfg) = (g.paths.clone(), g.cfg());
            glib::spawn_future_local(async move {
                let answer = gio::spawn_blocking(move || match request {
                    Request::List => entries(&paths, &cfg).map(|list| (list,).to_variant()),
                    Request::Events { first, last, choice } => rows(&paths, &cfg, first, last, &choice).map(|rows| (rows,).to_variant()),
                });
                match answer.await {
                    Ok(Ok(value)) => reply.return_value(Some(&value)),
                    Ok(Err(e)) => reply.return_dbus_error("org.freedesktop.DBus.Error.Failed", &e.to_string()),
                    Err(_) => reply.return_dbus_error("org.freedesktop.DBus.Error.Failed", "Calendar lookup failed"),
                }
            });
        })
        .build();
    if let Err(e) = result {
        log::warn!("Calendar service unavailable: {e}");
    }
}

/// Tell listeners to ask again. Emitting with no listeners costs one message.
pub(crate) fn changed(gui: &Gui) {
    let bus = gui.window.application().filter(|app| !app.flags().contains(gio::ApplicationFlags::NON_UNIQUE))
        .and_then(|app| app.dbus_connection());
    if let Some(bus) = bus
        && let Err(e) = bus.emit_signal(None::<&str>, PATH, INTERFACE, "Changed", None)
    {
        log::debug!("Calendar change signal not sent: {e}");
    }
}

/// Stable across restarts and database rebuilds, so clients can save it.
fn entry_id(c: &Calendar, tasks: bool) -> String {
    format!("{}/{}", if tasks { "tasks" } else { "events" }, c.task_list_id().id)
}

fn shown(db: &Store, c: &Calendar, tasks: bool) -> anyhow::Result<bool> {
    if tasks { c.tasks_visible(db) } else { Ok(c.visible) }
}

fn colour_of(c: &Calendar) -> String {
    if c.color.len() == 7 { c.color.clone() } else { crate::calendar::palette(c.id as usize).to_owned() }
}

fn entries(paths: &Paths, cfg: &Config) -> anyhow::Result<Vec<Entry>> {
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

fn rows(paths: &Paths, cfg: &Config, first: Date, last: Date, choice: &Choice) -> anyhow::Result<Vec<Row>> {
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
fn days(start: cal::CalendarTime, end: cal::CalendarTime, first: Date, last: Date) -> Vec<Date> {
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
mod tests {
    use super::*;
    use jiff::civil::date;

    fn at(d: Date, h: i8) -> cal::CalendarTime {
        Tz::LOCAL.display(cal::midnight(Tz::LOCAL, d).instant + jiff::SignedDuration::from_hours(h.into()))
    }

    #[test]
    fn rows_cover_each_local_day_within_the_request() {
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

    #[test]
    fn the_interface_parses() {
        let node = gio::DBusNodeInfo::for_xml(XML).unwrap();
        let interface = node.lookup_interface(INTERFACE).unwrap();
        assert!(interface.lookup_method("GetEvents").is_some());
        assert!(interface.lookup_method("ListCalendars").is_some());
        assert!(interface.lookup_signal("Changed").is_some());
        let row: Row = Default::default();
        assert_eq!(vec![row].to_variant().type_().as_str(), "a(sssxxbssu)");
        let entry: Entry = Default::default();
        assert_eq!(vec![entry].to_variant().type_().as_str(), "a(ssssbb)");
        assert!(matches!(request("ListCalendars", &().to_variant()), Some(Request::List)));
        let ask = |first: &str, follow: bool| request("GetEvents", &(first, "2027-03-31", follow, vec!["events/x"]).to_variant());
        assert!(matches!(ask("2027-03-01", true), Some(Request::Events { choice: Choice::Thurn, .. })));
        assert!(matches!(ask("2027-03-01", false), Some(Request::Events { choice: Choice::Only(ids), .. }) if ids.contains("events/x")));
        assert!(ask("soon", true).is_none());
    }
}

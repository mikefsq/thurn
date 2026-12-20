//! Cache CalDAV events and read-only subscribed feeds as iCalendar objects. Expand recurrences in
//! the display zone. Local edits suppress server scheduling mail.

use crate::config::{Account, Config, Subscription};
use crate::store::{Store, local_pim};
use crate::config::LOCAL_PIM;
use crate::Paths;
use anyhow::{Context, Result, bail};
use jiff::civil::{Date, DateTime, Time};
use thurn_dav::ical::{self, Component};
use thurn_dav::vcard::Prop;
use thurn_dav::{Client, Kind};
use jiff::{SignedDuration, Timestamp, ToSpan, civil};
mod access;
pub use access::*;
mod discovery;
pub use discovery::*;
mod subscriptions;
pub use subscriptions::*;
mod windows_zones;
mod time;
pub use time::*;
mod expand;
pub use expand::*;
mod edit;
pub use edit::*;
mod series;
pub use series::*;
mod tasks;
pub use tasks::*;
mod ics;
pub use ics::*;

mod zone;
pub use crate::jmap_calendar::{Access, Share, Sharing, sharing, change_share, subscribe};
pub mod collections;
pub mod input;
mod backend;
pub use backend::*;
mod recurrence;
pub use zone::*;

/// Reserved account name for feed subscriptions in the index.
pub const SUBSCRIPTIONS: &str = "#subscriptions";

#[derive(Clone, Debug)]
pub struct Calendar {
    pub id: i64,
    pub account: String,
    pub url: String,
    pub name: String,
    /// Server color as #rrggbb, or empty if unspecified.
    pub color: String,
    /// Read-only collections include subscriptions and shared calendars without write access.
    pub readonly: bool,
    pub delegated: bool,
    /// Supported iCalendar components. An empty list means the server declared no restriction.
    pub components: Vec<String>,
    pub details: Details,
    pub visible: bool,
    pub sync_enabled: bool,
}

impl Calendar {
    pub fn is_local(&self) -> bool { self.account == LOCAL_PIM }
    pub fn is_subscription(&self) -> bool {
        self.account == SUBSCRIPTIONS
    }
    pub fn has_events(&self) -> bool {
        (self.components.is_empty() && !self.details.component_status.is_some_and(|s| s != 404)) || self.components.iter().any(|c| c.eq_ignore_ascii_case("VEVENT"))
    }
}

/// One stored calendar object (an event series with its exceptions).
#[derive(Clone, Debug, PartialEq)]
pub struct Object {
    pub graph: crate::graph_calendar::Versions,
    pub id: i64,
    pub calendar: i64,
    pub url: String,
    pub etag: String,
    pub ical: Component,
}

/// A single occurrence in the requested display zone.
#[derive(Clone, Debug)]
pub struct Occurrence {
    pub calendar: i64,
    pub url: String,
    pub uid: String,
    pub summary: String,
    pub location: String,
    pub description: String,
    pub start: CalendarTime,
    pub end: CalendarTime,
    pub all_day: bool,
    pub recurring: bool,
    /// Original start as a Unix timestamp. It identifies the occurrence even after a move.
    pub instance: Option<i64>,
    /// The series' raw RRULE (for the editor), if any.
    pub rrule: Option<String>,
    pub meeting: bool,
    /// The event's own time zone ("America/New_York", "UTC"); None:
    /// floating or all day.
    pub tzid: Option<String>,
    pub alerts: Vec<CalendarTime>,
    /// Its first alert as minutes before the start (for the editor).
    pub alert: Option<i64>,
    /// The event's web link (URL property).
    pub link: String,
    /// Shown as busy (false: free / transparent).
    pub busy: bool,
    pub private: bool,
    /// Each attachment pairs a display name with its URL or the inline marker.
    pub attachments: Vec<(String, String)>,
    pub conference_links: Vec<String>,
    pub call_details: String,
    pub body_links: Vec<thurn_render::Link>,
    pub exchange_files: String,
    pub exchange_event_id: String,
    pub exchange_attachments: Option<Vec<crate::graph_calendar::EventAttachment>>,
    pub outlook_url: String,
}

pub fn calendars(store: &Store) -> Result<Vec<Calendar>> {
    Ok(store
        .calendars()?
        .into_iter()
        .map(|mut r| {
            match r.account.as_str() {
                LOCAL_PIM => r.details.service = Service::Local,
                SUBSCRIPTIONS => r.details.service = Service::Feed,
                _ => {}
            }
            Calendar { id: r.id, name: if r.account == LOCAL_PIM { r.name } else { display_name(&r.name) }, account: r.account, url: r.url, color: r.color, readonly: r.readonly, delegated: r.delegated,
            details: r.details, visible: r.visible, sync_enabled: r.sync_enabled,
            components: r.components.split(',').filter(|x| !x.is_empty()).map(str::to_owned).collect() }
        })
        .collect())
}

pub fn visible_calendars(store: &Store, cfg: &Config) -> Result<Vec<Calendar>> {
    let enabled = accounts(cfg);
    let mut visible: Vec<_> = calendars(store)?.into_iter().filter(|c| {
        if !c.active() { return false; }
        c.is_local() || if c.is_subscription() { subscription(cfg, c).is_some() } else { enabled.iter().any(|a| a.name == c.account) }
    }).collect();
    // Adding local storage must not change the default destination.
    visible.sort_by_key(|c| (c.is_local(), c.details.primary == Some(false), c.details.default_calendar != Some(true)));
    Ok(visible)
}

/// Narrow the resources to parse before expanding events or opening an editor.
pub enum Lookup<'a> {
    Uid(&'a str),
    Url(&'a str),
    Title(&'a str),
    /// An event or task identified by UID, title or resource URL.
    Key(&'a str),
    Tasks,
    /// Candidates only. Pass these to occurrences() for exact timezone and recurrence handling.
    Range(CalendarTime, CalendarTime),
}

pub fn lookup(store: &Store, calendars: &[Calendar], query: Lookup<'_>) -> Result<Vec<Object>> {
    let mut objects = Vec::new();
    for cal in calendars {
        let graph = crate::graph_calendar::is_graph(cal);
        for o in store.calendar_matches(cal.id, &query)? {
            // Explicit resource URLs still address the exact stored object.
            if graph && !matches!(query, Lookup::Url(_)) && !matches!(query, Lookup::Key(k) if k == o.url)
                && crate::graph_calendar::hidden_import(store, &o)? { continue; }
            objects.push(o);
        }
    }
    Ok(objects)
}

pub fn calendar_objects(store: &Store, calendars: &[Calendar]) -> Result<Vec<Object>> {
    let mut objects = Vec::new();
    for calendar in calendars {
        visit_calendar_objects(store, calendar, |o| objects.push(o))?;
    }
    Ok(objects)
}

/// Translate placeholder collection names returned by Cyrus on Fastmail.
fn display_name(name: &str) -> String {
    match name.strip_prefix("DEFAULT_").and_then(|n| n.strip_suffix("_NAME")) {
        Some("TASK_CALENDAR") | Some("TASKS") => "Tasks".into(),
        Some("CALENDAR") => "Calendar".into(),
        Some(other) if other.chars().all(|c| c.is_ascii_uppercase() || c == '_') => {
            let words = other.to_lowercase().replace('_', " ");
            let mut c = words.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
        _ => name.to_string(),
    }
}

pub fn objects(store: &Store) -> Result<Vec<Object>> {
    objects_in(store, None)
}

pub(crate) fn objects_in(store: &Store, calendar: Option<i64>) -> Result<Vec<Object>> {
    let mut objects = Vec::new();
    visit_objects(store, calendar, |object| { objects.push(object); Ok(()) })?;
    Ok(objects)
}

/// Use the same display choice for reminders and full-calendar views. Exports
/// and archive conversion still read all original resources via objects_in.
pub fn visit_calendar_objects(store: &Store, cal: &Calendar, mut visit: impl FnMut(Object)) -> Result<()> {
    let graph = crate::graph_calendar::is_graph(cal);
    visit_objects(store, Some(cal.id), |o| {
        if !graph || !crate::graph_calendar::hidden_import(store, &o)? {
            visit(o);
        }
        Ok(())
    })
}

/// Parse one item at a time so reminder scheduling need not retain a calendar.
fn visit_objects(store: &Store, calendar: Option<i64>, mut visit: impl FnMut(Object) -> Result<()>) -> Result<()> {
    store.visit_events(calendar, |r| {
        if let Some(ical) = parse_ical(&r.data) {
            visit(Object { graph: r.versions(), id: r.id, calendar: r.collection, url: r.url, etag: r.etag, ical })?;
        } else {
            log::warn!("calendar: skipping unreadable event {}", crate::logging::request_ref(&r.url));
        }
        Ok(())
    })
}

/// Accounts with calendars: mail accounts with theirs turned on, and
/// calendars (CalDAV) accounts of their own.
pub fn accounts(cfg: &Config) -> Vec<Account> {
    let mut v: Vec<Account> = cfg.accounts.iter().filter(|a| a.cal.as_ref().is_some_and(|d| d.enabled != Some(false))).cloned().collect();
    for d in cfg.dav.iter().filter(|d| d.kind == crate::config::DavKind::Caldav && d.enabled != Some(false)) {
        if let Ok(a) = cfg.pim_account(&d.name) {
            v.push(a);
        }
    }
    v
}

pub use recurrence::{describe_rule, preview_rule, DAY_CODES, NTH};

#[cfg(test)]
mod tests {
    #[test]
    fn placeholder_names() {
        assert_eq!(super::display_name("DEFAULT_TASK_CALENDAR_NAME"), "Tasks");
        assert_eq!(super::display_name("DEFAULT_CALENDAR_NAME"), "Calendar");
        assert_eq!(super::display_name("DEFAULT_NOTES_NAME"), "Notes");
        assert_eq!(super::display_name("Work"), "Work");
    }

    use super::*;

    pub(super) fn obj(ics: &str) -> Object {
        Object { graph: Default::default(), id: 1, calendar: 1, url: "u".into(), etag: "e".into(), ical: ical::parse(ics).unwrap() }
    }

    pub(super) fn day(y: i16, m: i8, d: i8) -> CalendarTime {
        midnight(Tz::UTC, Date::new(y, m, d).unwrap())
    }

    pub(super) const SERIES: &str = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:s1\r\nSUMMARY:Stand-up\r\nDTSTART:20261201T150000Z\r\nDTEND:20261201T151500Z\r\nRRULE:FREQ=DAILY;COUNT=10\r\nEXDATE:20261203T150000Z\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:s1\r\nRECURRENCE-ID:20261205T150000Z\r\nSUMMARY:Stand-up (moved)\r\nDTSTART:20261205T170000Z\r\nDTEND:20261205T171500Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn unreadable_event_is_logged_not_fatal() -> Result<()> {
        let (_dir, _, store, ..) = crate::sync::maildir_tests::fixture();
        let cal = store.upsert_calendar("a", "cal", "Work", "", false, false)?;
        store.put_event(cal, "bad", "1", "invalid")?;
        store.put_event(cal, "good", "2", SERIES)?;
        let objects = objects_in(&store, Some(cal))?;
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].url, "good");
        Ok(())
    }

    #[test]
    fn durations_and_zones() {
        assert_eq!(parse_duration("PT1H30M"), Some(SignedDuration::from_mins(90)));
        assert_eq!(parse_duration("P1W"), Some(SignedDuration::from_hours(168)));
        assert_eq!(parse_duration("-PT15M"), Some(-SignedDuration::from_mins(15)));
        assert_eq!(zone("/mozilla.org/20050126_1/Europe/Berlin").name(), "Europe/Berlin");
        assert_eq!(zone("Pacific Standard Time").name(), "America/Los_Angeles");
        assert_eq!(feed_url("webcal://example.org/h.ics"), "https://example.org/h.ics");
    }
}

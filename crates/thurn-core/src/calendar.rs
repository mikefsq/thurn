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
}

impl Calendar {
    pub fn is_local(&self) -> bool { self.account == LOCAL_PIM }
    pub fn is_subscription(&self) -> bool {
        self.account == SUBSCRIPTIONS
    }
    pub fn has_events(&self) -> bool {
        self.components.is_empty() || self.components.iter().any(|c| c.eq_ignore_ascii_case("VEVENT"))
    }
    pub fn has_tasks(&self) -> bool {
        self.components.iter().any(|c| c.eq_ignore_ascii_case("VTODO"))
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
        .map(|r| Calendar { id: r.id, name: if r.account == LOCAL_PIM { r.name } else { display_name(&r.name) }, account: r.account, url: r.url, color: r.color, readonly: r.readonly, delegated: r.delegated,
            components: r.components.split(',').filter(|x| !x.is_empty()).map(str::to_owned).collect() })
        .collect())
}

pub fn visible_calendars(store: &Store, cfg: &Config) -> Result<Vec<Calendar>> {
    let enabled = accounts(cfg);
    let mut visible: Vec<_> = calendars(store)?.into_iter().filter(|c| {
        c.is_local() || if c.is_subscription() { subscription(cfg, c).is_some() } else { enabled.iter().any(|a| a.name == c.account) }
    }).collect();
    // Adding local storage must not change the default destination.
    visible.sort_by_key(Calendar::is_local);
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

pub use recurrence::{describe_rule, DAY_CODES, NTH};

#[cfg(test)]
mod tests {
    #[test]
    fn placeholder_names() {
        assert_eq!(super::display_name("DEFAULT_TASK_CALENDAR_NAME"), "Tasks");
        assert_eq!(super::display_name("DEFAULT_CALENDAR_NAME"), "Calendar");
        assert_eq!(super::display_name("DEFAULT_NOTES_NAME"), "Notes");
        assert_eq!(super::display_name("Work"), "Work");
    }

    #[test]
    fn failed_delegate_discovery_keeps_cached_delegated_calendars() {
        let row = |id, account: &str, url: &str, delegated| crate::store::CalendarRow {
            id, account: account.into(), url: url.into(), name: String::new(), color: String::new(), ctag: String::new(),
            token: String::new(), readonly: false, delegated, components: String::new() };
        let cached = [row(1, "a", "/mine/", false), row(2, "a", "/alice/", true), row(3, "a", "/shared/", true),
                      row(4, "b", "/bob/", true), row(5, "a", "/gone/", false)];
        let mut found = vec![
            thurn_dav::Collection { url: "/mine/".into(), ..Default::default() },
            thurn_dav::Collection { url: "/shared/".into(), ..Default::default() },
        ];
        assert_eq!(super::keep_delegated(&cached, "a", &mut found), [2]);
        assert!(!found[0].delegated && found[1].delegated);
    }

    use super::*;

    fn obj(ics: &str) -> Object {
        Object { graph: Default::default(), id: 1, calendar: 1, url: "u".into(), etag: "e".into(), ical: ical::parse(ics).unwrap() }
    }

    fn day(y: i16, m: i8, d: i8) -> CalendarTime {
        midnight(Tz::UTC, Date::new(y, m, d).unwrap())
    }

    #[test]
    fn imported_events_without_uids_stay_separate() {
        let mut root = obj(SERIES).ical;
        root.children.push(Component::new("VEVENT"));
        root.children.push(Component::new("VEVENT"));
        let uids = import_uids(&mut root);
        assert_eq!(uids.len(), 3);
        assert_eq!(uids[0], "s1");
        assert!(!uids[1].is_empty() && uids[1] != uids[2]);
        assert_eq!(import_uids(&mut root), uids);
    }

    #[test]
    fn vancouver_winter_follows_zoneinfo_across_the_2026_change() {
        let meeting = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:bc\nDTSTART;TZID=America/Vancouver:20260115T100000\nRRULE:FREQ=YEARLY;COUNT=2\nEND:VEVENT\nEND:VCALENDAR");
        let events = occurrences(&[meeting], day(2026, 1, 1), day(2027, 2, 1));
        let utc: Vec<_> = events.iter().map(|e| e.start.strftime("%Y-%m-%d %H:%M").to_string()).collect();
        assert_eq!(utc, ["2026-01-15 18:00", "2027-01-15 17:00"]);
    }

    #[test]
    fn entered_times_reject_dst_gaps_and_use_the_first_fold() {
        let ny = zone("America/New_York");
        assert_eq!(ny.strict(jiff::civil::date(2026, 3, 8).at(2, 30, 0, 0)), None);
        let first = ny.strict(jiff::civil::date(2026, 11, 1).at(1, 30, 0, 0)).unwrap();
        assert_eq!(first, "2026-11-01T05:30:00Z".parse::<Timestamp>().unwrap());
        let local = ny.display(first);
        assert_eq!(local, Tz::UTC.display(first));
        let second = local + SignedDuration::from_hours(1);
        assert_eq!(local.datetime(), second.datetime());
        assert!(local < second);
    }

    #[test]
    fn local_times_use_the_actual_gap_and_first_fold_instant() {
        let lord_howe = zone("Australia/Lord_Howe");
        let gap = parse_stamp("20261004T021500", lord_howe).unwrap();
        assert_eq!(in_tz(gap, lord_howe).strftime("%H:%M").to_string(), "02:45");
        let ny = zone("America/New_York");
        let fold = parse_stamp("20261101T013000", ny).unwrap();
        assert_eq!(fold.instant(), "2026-11-01T05:30:00Z".parse::<Timestamp>().unwrap());
        for (m, d, hours) in [(3, 8, 23), (11, 1, 25)] {
            let (from, to) = day_bounds(ny, Date::new(2026, m, d).unwrap()).unwrap();
            assert_eq!((to - from).as_hours(), hours);
        }
    }

    #[test]
    fn overseas_meeting_and_alarm_follow_the_organizers_clock() {
        let meeting = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:eu\nDTSTART;TZID=Eastern Standard Time:20260302T100000\nRRULE:FREQ=WEEKLY;COUNT=5\nBEGIN:VALARM\nTRIGGER:-PT15M\nEND:VALARM\nEND:VEVENT\nEND:VCALENDAR");
        let paris = zone("Europe/Paris");
        let start = day(2026, 3, 1).in_zone(paris);
        let events = occurrences(&[meeting], start, day(2026, 4, 1));
        let local: Vec<_> = events.iter().map(|e| e.start.strftime("%m-%d %H:%M").to_string()).collect();
        assert_eq!(local, ["03-02 16:00", "03-09 15:00", "03-16 15:00", "03-23 15:00", "03-30 16:00"]);
        assert!(events.iter().all(|e| e.alerts == [e.start - SignedDuration::from_mins(15)]));
    }

    #[test]
    fn cancelled_override_suppresses_the_original_and_the_replacement() {
        let meeting = obj(&SERIES.replace("SUMMARY:Stand-up (moved)", "STATUS:CANCELLED"));
        let events = occurrences(&[meeting], day(2026, 12, 1), day(2026, 12, 12));
        assert_eq!(events.len(), 8);
        assert!(events.iter().all(|e| !matches!(e.start.date().day(), 3 | 5)));
    }

    #[test]
    fn distant_minutely_rule_keeps_phase_and_inclusive_end() {
        let meeting = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:pulse\nDTSTART:20000101T000300Z\nRRULE:FREQ=MINUTELY;INTERVAL=10;UNTIL=20260401T002300Z\nEND:VEVENT\nEND:VCALENDAR");
        let events = occurrences(&[meeting], day(2026, 4, 1), day(2026, 4, 2));
        let times: Vec<_> = events.iter().map(|e| e.start.strftime("%H:%M").to_string()).collect();
        assert_eq!(times, ["00:03", "00:13", "00:23"]);
    }

    #[test]
    fn recurrence_until_includes_the_last_local_date() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:days\r\nDTSTART;VALUE=DATE:20261201\r\nRRULE:FREQ=DAILY;UNTIL=20261203\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let objects = [obj(ics)];
        let days = occurrences(&objects, day(2026, 12, 1), day(2026, 12, 6));
        assert_eq!(days.len(), 3);
        assert_eq!(days[2].start.date(), day(2026, 12, 3).date());
        assert!(objects[0].ical.to_string().contains("UNTIL=20261203\r\n"));
        let tz = zone("America/New_York");
        let start = parse_stamp("20261201T000000", tz).unwrap();
        let until = |value: &str| recurrence::Rule::new(&format!("FREQ=DAILY;UNTIL={value}"), start).unwrap().until.unwrap();
        assert_eq!(until("20261203"), "2026-12-04T04:59:59Z".parse::<Timestamp>().unwrap());
        assert_eq!(until("20261203T180000"), "2026-12-03T23:00:00Z".parse::<Timestamp>().unwrap());
    }

    #[test]
    fn invalid_recurrence_keeps_the_master_date() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:one\r\nDTSTART:20261201T150000Z\r\nRRULE:FREQ=UNKNOWN\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let items = occurrences(&[obj(ics)], day(2026, 12, 1), day(2026, 12, 6));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].start, day(2026, 12, 1) + SignedDuration::from_hours(15));
    }

    #[test]
    fn malformed_limits_do_not_create_unbounded_series() {
        for limit in ["COUNT=0", "COUNT=-2", "COUNT=4294967296", "COUNT=1;COUNT=3", "INTERVAL=65537"] {
            let event = obj(&format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:bad\nDTSTART:20261201T150000Z\nRRULE:FREQ=DAILY;{limit}\nEND:VEVENT\nEND:VCALENDAR"));
            let items = occurrences(&[event], day(2026, 12, 1), day(2026, 12, 6));
            assert_eq!(items.len(), 1, "{limit}");
        }
    }

    #[test]
    fn short_minutely_series_preserves_its_duration_and_count() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:minute\r\nDTSTART:20261201T150000Z\r\nDURATION:PT10S\r\nRRULE:FREQ=MINUTELY;COUNT=3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let items = occurrences(&[obj(ics)], day(2026, 12, 1), day(2026, 12, 2));
        assert_eq!(items.len(), 3);
        assert_eq!(items[2].start - items[0].start, SignedDuration::from_mins(2));
        assert!(items.iter().all(|o| o.end - o.start == SignedDuration::from_secs(10)));
    }

    const SERIES: &str = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:s1\r\nSUMMARY:Stand-up\r\nDTSTART:20261201T150000Z\r\nDTEND:20261201T151500Z\r\nRRULE:FREQ=DAILY;COUNT=10\r\nEXDATE:20261203T150000Z\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:s1\r\nRECURRENCE-ID:20261205T150000Z\r\nSUMMARY:Stand-up (moved)\r\nDTSTART:20261205T170000Z\r\nDTEND:20261205T171500Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn a_series_repeating_many_times_a_day_for_years_still_shows() {
        let series = |start: &str| {
            obj(&format!(
                "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:h\r\nSUMMARY:Check\r\nDTSTART;TZID=Europe/Berlin:{start}\r\nDURATION:PT5M\r\nRRULE:FREQ=HOURLY;INTERVAL=2\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            ))
        };
        let starts = |o: Object| -> Vec<Timestamp> {
            occurrences(&[o], day(2026, 7, 10), day(2026, 7, 11)).iter().map(|x| x.start.instant).collect()
        };
        // A decades-old two-hour recurrence would exhaust the expansion budget from DTSTART.
        let old = starts(series("20000103T100000"));
        assert_eq!(old.len(), 12, "{old:?}");
        assert_eq!(old, starts(series("20260601T100000")));
    }

    #[test]
    fn repeats_exceptions_and_moves() {
        let o = vec![obj(SERIES)];
        let occ = occurrences(&o, day(2026, 11, 30), day(2026, 12, 20));
        assert_eq!(occ.len(), 9, "10 days, one removed: {occ:#?}");
        assert!(occ.iter().all(|x| x.end - x.start == SignedDuration::from_mins(15)));
        let moved = occ.iter().find(|x| x.summary.contains("moved")).unwrap();
        assert_eq!(moved.start.strftime("%d %H:%M").to_string(), "05 17:00");
        assert_eq!(moved.instance, Some(day(2026, 12, 5).instant.as_second() + 15 * 3600), "knows which time it replaces");
        assert!(!occ.iter().any(|x| x.start.strftime("%d %H").to_string() == "05 15"), "the moved one isn't there twice");
        assert!(!occ.iter().any(|x| x.start.strftime("%d").to_string() == "03"), "EXDATE");
        assert_eq!(occurrences(&o, day(2026, 12, 7), day(2026, 12, 8)).len(), 1);
    }

    #[test]
    fn shown_in_any_zone() {
        let o = vec![obj(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:e\r\nSUMMARY:Call\r\nDTSTART;TZID=America/New_York:20261210T120000\r\nDTEND;TZID=America/New_York:20261210T130000\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:h\r\nSUMMARY:Holiday\r\nDTSTART;VALUE=DATE:20261224\r\nDTEND;VALUE=DATE:20261227\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )];
        let pac = zone("America/Los_Angeles");
        let from = midnight(pac, Date::new(2026, 12, 1).unwrap());
        let occ = occurrences(&o, from, from + SignedDuration::from_hours(24 * 31));
        let c = occ.iter().find(|x| x.summary == "Call").unwrap();
        assert_eq!(c.start.strftime("%H:%M").to_string(), "09:00", "noon Eastern is 9:00 Pacific");
        assert_eq!(c.tzid.as_deref(), Some("America/New_York"));
        let h = occ.iter().find(|x| x.summary == "Holiday").unwrap();
        assert!(h.all_day);
        assert_eq!(h.start.date(), Date::new(2026, 12, 24).unwrap(), "all-day dates don't move with the zone");
        assert_eq!((h.end - h.start).as_hours(), 72);
        let tokyo = zone("Asia/Tokyo");
        let occ = occurrences(&o, midnight(tokyo, Date::new(2026, 12, 11).unwrap()), midnight(tokyo, Date::new(2026, 12, 12).unwrap()));
        assert_eq!(occ[0].start.strftime("%d %H:%M").to_string(), "11 02:00", "next day in Tokyo");
    }

    #[test]
    fn reminders_use_trigger_times_and_occurrence_status() {
        let cfg: Config = toml::from_str(r#"[[account]]
name = "work"
[[account.identity]]
address = "me@example.org"
[account.imap]
host = "localhost"
user = "me"
[account.auth]
method = "password"
"#).unwrap();
        let data = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:series\nDTSTART:20261201T120000Z\nDTEND:20261201T130000Z\nRRULE:FREQ=DAILY;COUNT=4\nATTENDEE;PARTSTAT=ACCEPTED:mailto:me@example.org\nBEGIN:VALARM\nTRIGGER:-P31D\nEND:VALARM\nBEGIN:VALARM\nTRIGGER;RELATED=END:-PT30S\nEND:VALARM\nEND:VEVENT\nBEGIN:VEVENT\nUID:series\nRECURRENCE-ID:20261202T120000Z\nDTSTART:20261202T120000Z\nSTATUS:CANCELLED\nEND:VEVENT\nBEGIN:VEVENT\nUID:series\nRECURRENCE-ID:20261203T120000Z\nDTSTART:20261203T120000Z\nATTENDEE;PARTSTAT=DECLINED:mailto:me@example.org\nEND:VEVENT\nBEGIN:VEVENT\nUID:series\nRECURRENCE-ID:20261204T120000Z\nDTSTART:20261204T130000Z\nEND:VEVENT\nEND:VCALENDAR";
        let o = obj(data);
        let due = |at| due_reminders(&o, "work", &cfg, Some(10), at - SignedDuration::from_secs(30), at);
        let start = day(2026, 12, 1) + SignedDuration::from_hours(12);
        let early = due(start - SignedDuration::from_hours(24 * 31));
        let late = due(start + SignedDuration::from_mins(59) + SignedDuration::from_secs(30));
        assert_eq!(early.len(), 1);
        assert_eq!(late.len(), 1);
        assert_eq!(early[0].0.instance, late[0].0.instance);
        assert_ne!(early[0].1, late[0].1);
        assert!(due(start - SignedDuration::from_hours(24 * 31) + SignedDuration::from_secs(30)).is_empty());
        for days in [1, 2] {
            assert!(due(start + SignedDuration::from_hours(24 * (days - 31))).is_empty());
            assert!(due(start + SignedDuration::from_hours(24 * days) - SignedDuration::from_mins(10)).is_empty());
        }
        assert_eq!(due(start + SignedDuration::from_hours(24 * 3) + SignedDuration::from_mins(50)).len(), 1);
    }

    #[test]
    fn whole_series_edit_translates_wall_time_across_dst() {
        let mut root = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:s\nDTSTART;TZID=America/New_York:20260301T090000\nRRULE:FREQ=WEEKLY;COUNT=5\nEXDATE:20260308T130000Z,20260315T130000Z\nRDATE:20260312T130000Z\nEND:VEVENT\nBEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20260322T130000Z\nDTSTART:20260322T180000Z\nEND:VEVENT\nEND:VCALENDAR").ical;
        let start = day(2026, 3, 1).datetime() + SignedDuration::from_hours(10);
        let e = Edit { start, end: start + SignedDuration::from_hours(1), tz: Some("Europe/Berlin".into()), ..Default::default() };
        apply_series(&mut root, "s", &e, None).unwrap();
        let m = &root.children[0];
        assert_eq!(m.text("EXDATE"), "20260308T100000,20260315T100000");
        assert_eq!(Component::param(m.get("EXDATE").unwrap(), "TZID"), Some("Europe/Berlin"));
        assert_eq!(m.text("RDATE"), "20260312T100000");
        assert_eq!(root.children[1].text("RECURRENCE-ID"), "20260322T100000");
        assert_eq!(root.children[1].text("DTSTART"), "20260322T180000Z");
    }

    #[test]
    fn split_preserves_unknown_rule_parts() {
        let o = obj(&SERIES.replace("COUNT=10", "COUNT=10;X-CUSTOM=mIx"));
        let instance = (day(2026, 12, 4) + SignedDuration::from_hours(15)).instant.as_second();
        let rules = split_rules(o.ical.master(None).unwrap(), instance, &Repeat::Keep, false).unwrap();
        assert!(rules.prefix.contains("X-CUSTOM=mIx"));
        assert!(rules.successor.rule().unwrap().contains("X-CUSTOM=mIx"));
    }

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
    fn split_preserves_rule_counts_and_partitions_original_slots() {
        let data = SERIES.replace("EXDATE:20261203T150000Z", "EXDATE:20261203T150000Z,20261207T150000Z\r\nRDATE:20261202T120000Z,20261209T120000Z");
        let o = obj(&data);
        let m = &o.ical.children[0];
        let start = day(2026, 12, 4) + SignedDuration::from_hours(15);
        let instance = start.instant.as_second();
        let raw = m.text("RRULE");
        for r in [Repeat::Keep, Repeat::Custom(raw)] {
            let rules = split_rules(m, instance, &r, false).unwrap();
            assert_eq!(rules.prefix, "FREQ=DAILY;COUNT=3");
            assert_eq!(rules.successor.rule().unwrap(), "FREQ=DAILY;COUNT=7");
            let time = start.datetime() + SignedDuration::from_hours(1);
            let edit = Edit { start: time, end: time + SignedDuration::from_mins(15), repeat: rules.successor, tz: Some("UTC".into()), ..Default::default() };
            let root = successor_root(&o, "s1", instance, "copy", &edit, false, rules.next_slot).unwrap();
            assert!(root.children_named("VEVENT").all(|c| c.text("UID") == "copy"));
            let master = &root.children[0];
            assert_eq!(master.text("EXDATE"), "20261207T160000");
            assert_eq!(master.text("RDATE"), "20261209T130000");
            assert_eq!(root.children[1].text("RECURRENCE-ID"), "20261205T160000");
            assert_eq!(root.children[1].text("DTSTART"), "20261205T170000Z");
        }
        let r = Repeat::Custom("FREQ=WEEKLY;COUNT=6".into());
        assert_eq!(split_rules(m, instance, &r, false).unwrap().successor, r);
        let mut prefix = o.ical;
        split_exceptions(&mut prefix, "s1", instance, false).unwrap();
        assert_eq!(prefix.children.len(), 1);
        assert_eq!(prefix.children[0].text("EXDATE"), "20261203T150000Z");
        assert_eq!(prefix.children[0].text("RDATE"), "20261202T120000Z");
    }

    #[test]
    fn split_with_unknown_tzid_uses_utc_until() {
        for (tzid, suffix, utc) in [(";TZID=Vendor/Unknown", "", true), ("", "", false), ("", "Z", true)] {
            let o = obj(&format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:s\nDTSTART{tzid}:20260105T090000{suffix}\nRRULE:FREQ=DAILY\nEND:VEVENT\nEND:VCALENDAR"));
            let m = &o.ical.children[0];
            let instance = key(when(m.get("DTSTART").unwrap()).unwrap()) + 2 * 86400;
            let rules = split_rules(m, instance, &Repeat::Keep, false).unwrap();
            assert_eq!(rules.prefix.ends_with('Z'), utc, "{}", rules.prefix);
        }
    }

    #[test]
    fn split_on_an_additional_date_keeps_the_regular_weekday() {
        let o = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:s\nDTSTART:20261207T110000Z\nRRULE:FREQ=WEEKLY;COUNT=3\nRDATE:20261209T110000Z\nEND:VEVENT\nEND:VCALENDAR");
        let start = day(2026, 12, 9) + SignedDuration::from_hours(11);
        let rules = split_rules(&o.ical.children[0], start.instant.as_second(), &Repeat::Keep, false).unwrap();
        let e = Edit { start: start.datetime(), end: start.datetime(), tz: Some("UTC".into()), repeat: rules.successor, ..Default::default() };
        let ical = successor_root(&o, "s", start.instant.as_second(), "new", &e, false, rules.next_slot).unwrap();
        let occ = occurrences(&[Object { ical, ..o }], day(2026, 12, 8), day(2026, 12, 31));
        assert_eq!(occ.iter().map(|o| o.start.date().day()).collect::<Vec<_>>(), [9, 14, 21]);
    }

    #[test]
    fn edit_writes_back() {
        let mut root = ical::parse(SERIES).unwrap();
        let ev = &mut root.children[0];
        let e = Edit {
            summary: "Daily sync".into(),
            location: "Room 1".into(),
            description: String::new(),
            all_day: false,
            start: Date::new(2026, 12, 2).unwrap().at(12, 0, 0, 0),
            end: Date::new(2026, 12, 2).unwrap().at(13, 0, 0, 0),
            repeat: Repeat::Weekly,
            tz: Some("America/New_York".into()),
            alert: Alert::Before(10),
            busy: Some(false),
            private: Some(true),
            url: Some("https://example.org/m".into()),
            ..Default::default()
        };
        apply(ev, &e, true, None).unwrap();
        assert!(ev.children.iter().any(|a| a.name == "VALARM" && a.text("TRIGGER") == "-PT10M"));
        assert_eq!((ev.text("TRANSP").as_str(), ev.text("CLASS").as_str(), ev.text("URL").as_str()), ("TRANSPARENT", "PRIVATE", "https://example.org/m"));
        let o = Object { graph: Default::default(), id: 1, calendar: 1, url: "u".into(), etag: "e".into(), ical: { let mut r = Component::new("VCALENDAR"); r.children.push(ev.clone()); r } };
        let occ = occurrences(std::slice::from_ref(&o), day(2026, 12, 2), day(2026, 12, 3));
        assert_eq!(occ[0].alert, Some(10));
        assert_eq!(occ[0].start - occ[0].alerts[0], SignedDuration::from_mins(10));
        assert!(!occ[0].busy && occ[0].private);
        assert_eq!(ev.text("SUMMARY"), "Daily sync");
        assert_eq!(ev.get("DTSTART").unwrap().value, "20261202T120000");
        assert_eq!(Component::param(ev.get("DTSTART").unwrap(), "TZID"), Some("America/New_York"));
        assert_eq!(ev.get("RRULE").unwrap().value, "FREQ=WEEKLY");
        assert_eq!(ev.text("SEQUENCE"), "0");
        assert_eq!(Repeat::of(Some("FREQ=WEEKLY;BYDAY=MO,WE")), Repeat::Custom("FREQ=WEEKLY;BYDAY=MO,WE".into()));
        let mut c = ical::parse("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nORGANIZER:mailto:a@x\r\nATTENDEE;RSVP=TRUE:mailto:b@x\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").unwrap();
        no_scheduling(&mut c);
        assert!(c.to_string().contains("ATTENDEE;RSVP=TRUE;SCHEDULE-AGENT=CLIENT:mailto:b@x"));
    }

    #[test]
    fn instance_ids_and_shifts() {
        let m = ical::parse("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\nDTSTART;TZID=Europe/Berlin:20261201T090000\r\nEXDATE;TZID=Europe/Berlin:20261203T090000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").unwrap();
        let ev = &m.children[0];
        let k = key(when(ev.get("DTSTART").unwrap()).unwrap()) + 86_400;
        let p = instance_prop("RECURRENCE-ID", ev, k).unwrap();
        assert_eq!((p.value.as_str(), Component::param(&p, "TZID")), ("20261202T090000", Some("Europe/Berlin")));
        assert_eq!(shift_values(ev.get("EXDATE").unwrap(), SignedDuration::from_hours(2)), "20261203T110000");
        let z = Prop::new("DTSTART", "20261201T090000Z");
        assert_eq!(shift_values(&z, SignedDuration::from_mins(30)), "20261201T093000Z");
    }

    #[test]
    fn outlook_zones() {
        // Outlook can define a custom zone entirely within the calendar file.
        assert_eq!(zone("Pacific Standard Time").name(), "America/Los_Angeles");
        assert_eq!(zone("Tokyo Standard Time").name(), "Asia/Tokyo");
        assert_eq!(zone("FLE Standard Time").name(), "Europe/Kiev");
        let ics = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VTIMEZONE\r\nTZID:Customized Time Zone\r\nBEGIN:STANDARD\r\nDTSTART:16010101T020000\r\nTZOFFSETFROM:-0400\r\nTZOFFSETTO:-0500\r\nRRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=1SU;BYMONTH=11\r\nEND:STANDARD\r\nBEGIN:DAYLIGHT\r\nDTSTART:16010101T020000\r\nTZOFFSETFROM:-0500\r\nTZOFFSETTO:-0400\r\nRRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=2SU;BYMONTH=3\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:o1\r\nSUMMARY:Teams call\r\nDTSTART;TZID=\"Customized Time Zone\":20261210T140000\r\nDTEND;TZID=\"Customized Time Zone\":20261210T150000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let root = parse_ical(ics).unwrap();
        let ev = root.children_named("VEVENT").next().unwrap();
        let z = Component::param(ev.get("DTSTART").unwrap(), "TZID").unwrap().to_string();
        assert!(z.starts_with("America/"), "an Eastern-rules zone: {z}");
        let o = vec![Object { graph: Default::default(), id: 1, calendar: 1, url: "u".into(), etag: "e".into(), ical: root }];
        let occ = occurrences(&o, day(2026, 12, 10), day(2026, 12, 11));
        assert_eq!(occ[0].start.strftime("%H:%M").to_string(), "19:00", "14:00 Eastern is 19:00 UTC");
        let ist = "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:My Zone\r\nBEGIN:STANDARD\r\nDTSTART:16010101T000000\r\nTZOFFSETFROM:+0530\r\nTZOFFSETTO:+0530\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nEND:VCALENDAR\r\n";
        let r = parse_ical(ist).unwrap();
        let z = r.children_named("VTIMEZONE").next().unwrap().text("TZID");
        assert!(!zone(&z).is_local(), "a real zone: {z}");
        assert_eq!(cal_offset(&z), 19800);
    }

    fn cal_offset(name: &str) -> i32 {
        zone(name).rules().to_offset(Timestamp::now()).seconds()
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

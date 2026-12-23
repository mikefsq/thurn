//! Calendars, stored objects and the time rules that read them.
use crate::config::LOCAL_PIM;
use anyhow::Result;
use jiff::SignedDuration;
use thurn_ical::ical::{self, Component};
use thurn_ical::vcard::Prop;
mod access;
pub use access::*;
mod tasks;
pub use tasks::*;
pub use thurn_ical::calendar::{
    CalendarTime, DAY_CODES, NTH, Tz, at_local, day_bounds, describe_rule, local_zone, midnight, parse_ical, preview_rule, week_start,
    when_of, zone, zone_names,
};
pub(crate) use thurn_ical::calendar::{When, key, parse_duration, when};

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

    pub fn preference_key(&self) -> String {
        format!("id:{}", self.task_list_id().id)
    }

    pub fn contents(&self) -> &'static str {
        match (self.has_events(), self.has_tasks()) {
            (true, true) => "Events and tasks", (true, false) => "Events",
            (false, true) => "Tasks", _ => "Unknown contents",
        }
    }
}

/// One stored calendar object (an event series with its exceptions).
#[derive(Clone, Debug, PartialEq)]
pub struct Object {
    /// Local binding for a confirmed task create or move. Never serialized into ICS.
    pub task_key: Option<(String, uuid::Uuid)>,
    pub graph: Versions,
    pub id: i64,
    pub calendar: i64,
    pub url: String,
    pub etag: String,
    pub ical: Component,
}

/// Narrow the resources to parse before expanding events or opening an editor.
pub enum Lookup<'a> {
    TaskUid(&'a str),
    Uid(&'a str),
    Url(&'a str),
    Title(&'a str),
    /// An event or task identified by UID, title or resource URL.
    Key(&'a str),
    Tasks,
    /// Candidates only. Pass these to occurrences() for exact timezone and recurrence handling.
    Range(CalendarTime, CalendarTime),
}

/// The Graph id of the event an object came from.
pub const X_GRAPH_ID: &str = "X-THURN-GRAPH-ID";

pub const ATTACHMENT_DATA: &str = "X-THURN-EXCHANGE-ATTACHMENTS";

/// Kept beside the projection in SQLite, never exported in calendar files.
/// Only the editor or CLI may grant permission to overwrite.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Versions {
    pub change_key: String,
    pub instances: std::collections::BTreeMap<i64, (String, String)>,
    #[serde(skip)]
    pub overwrite: bool,
}

/// A server calendar, including calendars not yet added to this device.
#[derive(Clone, Debug)]
pub struct AvailableCalendar {
    pub name: String,
    pub url: String,
    pub owner: String,
    pub readonly: bool,
    pub subscribed: bool,
    pub may_share: bool,
    pub details: Details,
    pub components: Vec<String>,
    pub delegated: bool,
}

impl AvailableCalendar {
    pub fn contents(&self) -> &'static str {
        let unrestricted = self.details.service == Service::CalDav && self.components.is_empty()
            && self.details.component_status == Some(404);
        let has = |kind: &str| unrestricted || self.components.iter().any(|c| c.eq_ignore_ascii_case(kind));
        match (has("VEVENT"), has("VTODO")) {
            (true, true) => "Events and tasks", (true, false) => "Events",
            (false, true) => "Tasks", _ => "Unknown contents",
        }
    }
}

pub type ImportVersions = std::collections::HashMap<String, Option<(String, String)>>;

pub fn check_import(expected: Option<&ImportVersions>, uid: &str, old: Option<&Object>) -> Result<()> {
    if let Some(expected) = expected {
        let version = old.map(|o| (o.url.clone(), o.etag.clone()));
        anyhow::ensure!(expected.get(uid) == Some(&version), "Calendar item changed. Review the import again.");
    }
    Ok(())
}

pub fn span(e: &Component) -> Option<(When, SignedDuration)> {
    let start = when(e.get("DTSTART")?)?;
    let len = match (e.get("DTEND").and_then(when), e.get("DURATION").and_then(|d| parse_duration(&d.value))) {
        (Some(end), _) => SignedDuration::from_secs(key(end) - key(start)),
        (None, Some(d)) => d,
        (None, None) => match start {
            When::Date(_) => SignedDuration::from_hours(24),
            When::At(..) => SignedDuration::ZERO,
        },
    };
    Some((start, len.max(SignedDuration::ZERO)))
}

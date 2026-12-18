//! Cache CalDAV events and read-only subscribed feeds as iCalendar objects. Expand recurrences in
//! the display zone. Local edits suppress server scheduling mail.

use crate::config::{Account, Config, Dav, Subscription};
use crate::store::{Store, local_pim};
use crate::config::LOCAL_PIM;
use crate::Paths;
use anyhow::{Context, Result, bail};
use jiff::civil::{Date, DateTime, Time};
use thurn_dav::ical::{self, Component};
use thurn_dav::vcard::Prop;
use thurn_dav::{Client, Kind};
use jiff::{SignedDuration, Timestamp, ToSpan, civil};
mod zone;
pub use crate::jmap_calendar::{Access, Share, Sharing, sharing, change_share, subscribe};
mod recurrence;
pub use zone::{CalendarTime, Tz, at_local, local_zone, zone_names};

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
    visit_objects(store, calendar, |object| objects.push(object))?;
    Ok(objects)
}

/// Use the same display choice for reminders and full-calendar views. Exports
/// and archive conversion still read all original resources via objects_in.
pub fn visit_calendar_objects(store: &Store, cal: &Calendar, mut visit: impl FnMut(Object)) -> Result<()> {
    let graph = crate::graph_calendar::is_graph(cal);
    visit_objects(store, Some(cal.id), |o| {
        if !graph || !crate::graph_calendar::hidden_import(store, &o).unwrap_or(false) {
            visit(o);
        }
    })
}

/// Parse one item at a time so reminder scheduling need not retain a calendar.
pub fn visit_objects(store: &Store, calendar: Option<i64>, mut visit: impl FnMut(Object)) -> Result<()> {
    store.visit_events(calendar, |r| {
        if let Some(ical) = parse_ical(&r.data) {
            visit(Object { graph: r.versions(), id: r.id, calendar: r.collection, url: r.url, etag: r.etag, ical });
        }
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

pub(crate) async fn client(acct: &Account, paths: &Paths) -> Result<Client> {
    anyhow::ensure!(!acct.jmap_calendars(), "This operation requires CalDAV");
    let Some(dav) = &acct.cal else { bail!("account {} has no calendars turned on", acct.name) };
    crate::addressbook::client_for(acct, paths, dav, Kind::Calendars).await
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
}

pub async fn browse(acct: &Account, paths: &Paths) -> Result<Vec<AvailableCalendar>> {
    if acct.jmap_calendars() {
        return crate::jmap_calendar::browse(acct, paths).await;
    }
    if crate::graph_calendar::uses_graph(acct) {
        return crate::graph_calendar::browse(acct, paths).await;
    }
    let c = client(acct, paths).await?;
    let (found, _) = discover(&c, acct).await?;
    Ok(found.into_iter().filter(|col| col.components.is_empty() ||
        col.components.iter().any(|x| x.eq_ignore_ascii_case("VEVENT")))
        .map(|col| AvailableCalendar {
            name: col.name, url: col.url, owner: if col.delegated { "Shared".into() } else { acct.label().into() },
            readonly: !col.writable, subscribed: true, may_share: false,
        }).collect())
}

/// Synchronize one account. Large collections can continue on a later pass.
pub async fn sync(acct: &Account, paths: &Paths) -> Result<crate::SyncOutcome> {
    sync_collections(acct, paths, false).await
}

pub(crate) async fn sync_for_archive(acct: &Account, paths: &Paths) -> Result<usize> {
    sync_collections(acct, paths, true).await?.complete()
}

async fn discover(c: &Client, acct: &Account) -> Result<(Vec<thurn_dav::Collection>, Result<()>)> {
    let mut found = c.collections(Kind::Calendars).await?;
    // Delegated calendars use the owner's name and the permissions they granted.
    let delegated = c.delegated().await;
    match &delegated {
        Ok(owners) => {
            for (owner, cols) in owners {
                for col in cols {
                    if let Some(listed) = found.iter_mut().find(|f| f.url == col.url) {
                        listed.delegated = true;
                    } else {
                        found.push(thurn_dav::Collection { name: format!("{owner}: {}", col.name), ..col.clone() });
                    }
                }
            }
        }
        // A delegation lookup failure must preserve the existing delegated calendars.
        Err(e) => log::warn!(account = acct.name.as_str(); "delegated calendars could not be listed, keeping them as they were: {e:#}"),
    }
    Ok((found, delegated.map(|_| ())))
}

async fn sync_collections(acct: &Account, paths: &Paths, archiving: bool) -> Result<crate::SyncOutcome> {
    if acct.jmap_calendars() { return crate::jmap_calendar::sync(acct, paths).await.map(Into::into); }
    if crate::graph_calendar::uses_graph(acct) {
        return crate::graph_calendar::sync(acct, paths).await.map(Into::into);
    }
    let c = client(acct, paths).await?;
    let (mut found, delegated) = discover(&c, acct).await?;
    let store = Store::open(paths)?;
    let mut keep = if delegated.is_err() { keep_delegated(&store.calendars()?, &acct.name, &mut found) } else { vec![] };
    if archiving && !keep.is_empty() {
        anyhow::bail!("Could not refresh shared calendars. Try again when they are available.");
    }
    let mut outcome = crate::SyncOutcome::default();
    for col in found {
        if !col.components.is_empty() && !col.components.iter().any(|x| x.eq_ignore_ascii_case("VEVENT") || x.eq_ignore_ascii_case("VTODO")) {
            continue;
        }
        let color = col.color.chars().take(7).collect::<String>();
        let id = store.upsert_calendar(&acct.name, &col.url, &col.name, &color, !col.writable, col.delegated)?;
        store.set_calendar_components(id, &col.components.join(","))?;
        keep.push(id);
        crate::dav_sync::collection(&c, &store, Kind::Calendars, id, &col, &mut outcome).await?;
    }
    store.drop_calendars(&acct.name, &keep)?;
    Ok(outcome)
}

/// Keep cached delegation information if discovery fails so a partial listing cannot remove shared
/// calendars.
fn keep_delegated(cached: &[crate::store::CalendarRow], account: &str, found: &mut [thurn_dav::Collection]) -> Vec<i64> {
    let mut keep = vec![];
    for r in cached.iter().filter(|r| r.account == account && r.delegated) {
        match found.iter_mut().find(|f| f.url == r.url) {
            Some(f) => f.delegated = true,
            None => keep.push(r.id),
        }
    }
    keep
}


pub async fn create_calendar(acct: &Account, paths: &Paths, name: &str, color: &str) -> Result<()> {
    if acct.name == LOCAL_PIM { return local_pim::create_calendar(paths, name, color); }
    if acct.jmap_calendars() { return crate::jmap_calendar::change_calendar(acct, paths, None, name, color, false).await; }
    if crate::graph_calendar::uses_graph(acct) {
        return crate::graph_calendar::create_calendar(acct, paths, name).await;
    }
    let c = client(acct, paths).await?;
    c.make_calendar(name, color).await?;
    sync(acct, paths).await.map(|_| ())
}

/// Empty fields leave the existing name or color unchanged.
pub async fn set_calendar(acct: &Account, paths: &Paths, cal: &Calendar, name: &str, color: &str) -> Result<()> {
    if cal.is_local() { return local_pim::set_calendar(paths, cal, name, color); }
    if acct.jmap_calendars() { return crate::jmap_calendar::change_calendar(acct, paths, Some(cal), name, color, false).await; }
    if crate::graph_calendar::is_graph(cal) {
        return crate::graph_calendar::rename_calendar(acct, paths, cal, name, color).await;
    }
    let c = client(acct, paths).await?;
    c.set_props(&cal.url, name, color).await?;
    let store = Store::open(paths)?;
    store.upsert_calendar(&cal.account, &cal.url, if name.is_empty() { &cal.name } else { name }, if color.is_empty() { &cal.color } else { color }, cal.readonly, cal.delegated)?;
    Ok(())
}

/// Deletion removes the collection and its contents on the server.
pub async fn delete_calendar(acct: &Account, paths: &Paths, cal: &Calendar) -> Result<()> {
    if cal.is_local() { return local_pim::delete_calendar(paths, cal); }
    if acct.jmap_calendars() { return crate::jmap_calendar::change_calendar(acct, paths, Some(cal), "", "", true).await; }
    if crate::graph_calendar::is_graph(cal) {
        return crate::graph_calendar::delete_calendar(acct, paths, cal).await;
    }
    let c = client(acct, paths).await?;
    c.delete_collection(&cal.url).await?;
    let store = Store::open(paths)?;
    let keep: Vec<i64> = store.calendars()?.into_iter().filter(|k| k.account == cal.account && k.id != cal.id).map(|k| k.id).collect();
    store.drop_calendars(&cal.account, &keep)
}


fn feed_url(url: &str) -> String {
    let u = url.trim();
    match u.split_once("://") {
        Some((s, rest)) if s.eq_ignore_ascii_case("webcal") || s.eq_ignore_ascii_case("webcals") => format!("https://{rest}"),
        Some(_) => u.to_string(),
        None => format!("https://{u}"),
    }
}

pub(crate) fn checked_feed_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(&feed_url(raw))?;
    thurn_dav::require_https(&url)?;
    Ok(url)
}

/// Refresh due feeds, or all feeds when forced. Remove unsubscribed feeds and return the changed
/// count.
pub async fn sync_subscriptions(cfg: &Config, paths: &Paths, force: bool) -> Result<usize> {
    let store = Store::open(paths)?;
    let known = store.calendars()?;
    let mut keep = vec![];
    let mut changed = 0;
    let mut errors = vec![];
    let now = Timestamp::now().as_second();
    for s in &cfg.subscriptions {
        let url = feed_url(&s.url);
        let id = store.upsert_calendar(SUBSCRIPTIONS, &url, &s.name, s.color.as_deref().unwrap_or(""), true, false)?;
        keep.push(id);
        // Subscription rows reuse ctag for the feed ETag and token for the last fetch time.
        let (etag, last) = known.iter().find(|k| k.id == id).map(|k| (k.ctag.clone(), k.token.parse::<i64>().unwrap_or(0))).unwrap_or_default();
        let every = s.refresh.as_deref().and_then(|r| crate::config::parse_duration(r).ok()).unwrap_or(std::time::Duration::from_secs(3600));
        if !force && now - last < every.as_secs() as i64 {
            continue;
        }
        let endpoint = match checked_feed_url(&s.url) {
            Ok(u) => u,
            Err(e) => {
                errors.push(format!("{}: {e}", s.name));
                continue;
            }
        };
        let http = thurn_dav::service_http(&endpoint)?
            .redirect(crate::secure_redirects())
            .timeout(std::time::Duration::from_secs(60))
            .user_agent(concat!("thurn/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let mut req = http.get(endpoint);
        if !etag.is_empty() && !force {
            req = req.header("If-None-Match", &etag);
        }
        match req.send().await {
            Ok(r) if r.status() == reqwest::StatusCode::NOT_MODIFIED => store.set_calendar_state(id, &etag, &now.to_string())?,
            Ok(r) if r.status().is_success() => {
                let tag = r.headers().get("etag").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                let body = r.text().await.unwrap_or_default();
                if ical::parse(&body).is_none() {
                    errors.push(format!("{}: not a calendar", s.name));
                    continue;
                }
                store.put_event(id, &url, &tag, &body)?;
                store.set_calendar_state(id, &tag, &now.to_string())?;
                changed += 1;
            }
            Ok(r) => errors.push(format!("{}: {}", s.name, r.status())),
            Err(e) => errors.push(format!("{}: {e}", s.name)),
        }
    }
    store.drop_calendars(SUBSCRIPTIONS, &keep)?;
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }
    Ok(changed)
}

/// The subscription a calendar comes from.
pub fn subscription<'a>(cfg: &'a Config, cal: &Calendar) -> Option<&'a Subscription> {
    cfg.subscriptions.iter().find(|s| feed_url(&s.url) == cal.url)
}


#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum When {
    Date(civil::Date),
    At(Timestamp, Tz),
}

/// Map Exchange time zone names using CLDR windowsZones.
fn windows_zone(name: &str) -> Option<&'static str> {
    const T: &[(&str, &str)] = &[
        ("Dateline Standard Time", "Etc/GMT+12"),
        ("UTC-11", "Etc/GMT+11"),
        ("Aleutian Standard Time", "America/Adak"),
        ("Hawaiian Standard Time", "Pacific/Honolulu"),
        ("Marquesas Standard Time", "Pacific/Marquesas"),
        ("Alaskan Standard Time", "America/Anchorage"),
        ("UTC-09", "Etc/GMT+9"),
        ("Pacific Standard Time (Mexico)", "America/Tijuana"),
        ("UTC-08", "Etc/GMT+8"),
        ("Pacific Standard Time", "America/Los_Angeles"),
        ("US Mountain Standard Time", "America/Phoenix"),
        ("Mountain Standard Time (Mexico)", "America/Mazatlan"),
        ("Mountain Standard Time", "America/Denver"),
        ("Yukon Standard Time", "America/Whitehorse"),
        ("Central America Standard Time", "America/Guatemala"),
        ("Central Standard Time", "America/Chicago"),
        ("Easter Island Standard Time", "Pacific/Easter"),
        ("Central Standard Time (Mexico)", "America/Mexico_City"),
        ("Canada Central Standard Time", "America/Regina"),
        ("SA Pacific Standard Time", "America/Bogota"),
        ("Eastern Standard Time (Mexico)", "America/Cancun"),
        ("Eastern Standard Time", "America/New_York"),
        ("Haiti Standard Time", "America/Port-au-Prince"),
        ("Cuba Standard Time", "America/Havana"),
        ("US Eastern Standard Time", "America/Indiana/Indianapolis"),
        ("Turks And Caicos Standard Time", "America/Grand_Turk"),
        ("Paraguay Standard Time", "America/Asuncion"),
        ("Atlantic Standard Time", "America/Halifax"),
        ("Venezuela Standard Time", "America/Caracas"),
        ("Central Brazilian Standard Time", "America/Cuiaba"),
        ("SA Western Standard Time", "America/La_Paz"),
        ("Pacific SA Standard Time", "America/Santiago"),
        ("Newfoundland Standard Time", "America/St_Johns"),
        ("Tocantins Standard Time", "America/Araguaina"),
        ("E. South America Standard Time", "America/Sao_Paulo"),
        ("SA Eastern Standard Time", "America/Cayenne"),
        ("Argentina Standard Time", "America/Argentina/Buenos_Aires"),
        ("Greenland Standard Time", "America/Godthab"),
        ("Montevideo Standard Time", "America/Montevideo"),
        ("Magallanes Standard Time", "America/Punta_Arenas"),
        ("Saint Pierre Standard Time", "America/Miquelon"),
        ("Bahia Standard Time", "America/Bahia"),
        ("UTC-02", "Etc/GMT+2"),
        ("Azores Standard Time", "Atlantic/Azores"),
        ("Cape Verde Standard Time", "Atlantic/Cape_Verde"),
        ("UTC", "Etc/UTC"),
        ("Coordinated Universal Time", "Etc/UTC"),
        ("GMT Standard Time", "Europe/London"),
        ("Greenwich Standard Time", "Atlantic/Reykjavik"),
        ("Sao Tome Standard Time", "Africa/Sao_Tome"),
        ("Morocco Standard Time", "Africa/Casablanca"),
        ("W. Europe Standard Time", "Europe/Berlin"),
        ("Central Europe Standard Time", "Europe/Budapest"),
        ("Romance Standard Time", "Europe/Paris"),
        ("Central European Standard Time", "Europe/Warsaw"),
        ("W. Central Africa Standard Time", "Africa/Lagos"),
        ("Jordan Standard Time", "Asia/Amman"),
        ("GTB Standard Time", "Europe/Bucharest"),
        ("Middle East Standard Time", "Asia/Beirut"),
        ("Egypt Standard Time", "Africa/Cairo"),
        ("E. Europe Standard Time", "Europe/Chisinau"),
        ("Syria Standard Time", "Asia/Damascus"),
        ("West Bank Standard Time", "Asia/Hebron"),
        ("South Africa Standard Time", "Africa/Johannesburg"),
        ("FLE Standard Time", "Europe/Kiev"),
        ("Israel Standard Time", "Asia/Jerusalem"),
        ("South Sudan Standard Time", "Africa/Juba"),
        ("Kaliningrad Standard Time", "Europe/Kaliningrad"),
        ("Sudan Standard Time", "Africa/Khartoum"),
        ("Libya Standard Time", "Africa/Tripoli"),
        ("Namibia Standard Time", "Africa/Windhoek"),
        ("Arabic Standard Time", "Asia/Baghdad"),
        ("Turkey Standard Time", "Europe/Istanbul"),
        ("Arab Standard Time", "Asia/Riyadh"),
        ("Belarus Standard Time", "Europe/Minsk"),
        ("Russian Standard Time", "Europe/Moscow"),
        ("E. Africa Standard Time", "Africa/Nairobi"),
        ("Volgograd Standard Time", "Europe/Volgograd"),
        ("Iran Standard Time", "Asia/Tehran"),
        ("Arabian Standard Time", "Asia/Dubai"),
        ("Astrakhan Standard Time", "Europe/Astrakhan"),
        ("Azerbaijan Standard Time", "Asia/Baku"),
        ("Russia Time Zone 3", "Europe/Samara"),
        ("Mauritius Standard Time", "Indian/Mauritius"),
        ("Saratov Standard Time", "Europe/Saratov"),
        ("Georgian Standard Time", "Asia/Tbilisi"),
        ("Caucasus Standard Time", "Asia/Yerevan"),
        ("Afghanistan Standard Time", "Asia/Kabul"),
        ("West Asia Standard Time", "Asia/Tashkent"),
        ("Ekaterinburg Standard Time", "Asia/Yekaterinburg"),
        ("Pakistan Standard Time", "Asia/Karachi"),
        ("Qyzylorda Standard Time", "Asia/Qyzylorda"),
        ("India Standard Time", "Asia/Kolkata"),
        ("Sri Lanka Standard Time", "Asia/Colombo"),
        ("Nepal Standard Time", "Asia/Kathmandu"),
        ("Central Asia Standard Time", "Asia/Almaty"),
        ("Bangladesh Standard Time", "Asia/Dhaka"),
        ("Omsk Standard Time", "Asia/Omsk"),
        ("Myanmar Standard Time", "Asia/Yangon"),
        ("SE Asia Standard Time", "Asia/Bangkok"),
        ("Altai Standard Time", "Asia/Barnaul"),
        ("W. Mongolia Standard Time", "Asia/Hovd"),
        ("North Asia Standard Time", "Asia/Krasnoyarsk"),
        ("N. Central Asia Standard Time", "Asia/Novosibirsk"),
        ("Tomsk Standard Time", "Asia/Tomsk"),
        ("China Standard Time", "Asia/Shanghai"),
        ("North Asia East Standard Time", "Asia/Irkutsk"),
        ("Singapore Standard Time", "Asia/Singapore"),
        ("W. Australia Standard Time", "Australia/Perth"),
        ("Taipei Standard Time", "Asia/Taipei"),
        ("Ulaanbaatar Standard Time", "Asia/Ulaanbaatar"),
        ("Aus Central W. Standard Time", "Australia/Eucla"),
        ("Transbaikal Standard Time", "Asia/Chita"),
        ("Tokyo Standard Time", "Asia/Tokyo"),
        ("North Korea Standard Time", "Asia/Pyongyang"),
        ("Korea Standard Time", "Asia/Seoul"),
        ("Yakutsk Standard Time", "Asia/Yakutsk"),
        ("Cen. Australia Standard Time", "Australia/Adelaide"),
        ("AUS Central Standard Time", "Australia/Darwin"),
        ("E. Australia Standard Time", "Australia/Brisbane"),
        ("AUS Eastern Standard Time", "Australia/Sydney"),
        ("West Pacific Standard Time", "Pacific/Port_Moresby"),
        ("Tasmania Standard Time", "Australia/Hobart"),
        ("Vladivostok Standard Time", "Asia/Vladivostok"),
        ("Lord Howe Standard Time", "Australia/Lord_Howe"),
        ("Bougainville Standard Time", "Pacific/Bougainville"),
        ("Russia Time Zone 10", "Asia/Srednekolymsk"),
        ("Magadan Standard Time", "Asia/Magadan"),
        ("Norfolk Standard Time", "Pacific/Norfolk"),
        ("Sakhalin Standard Time", "Asia/Sakhalin"),
        ("Central Pacific Standard Time", "Pacific/Guadalcanal"),
        ("Russia Time Zone 11", "Asia/Kamchatka"),
        ("New Zealand Standard Time", "Pacific/Auckland"),
        ("UTC+12", "Etc/GMT-12"),
        ("Fiji Standard Time", "Pacific/Fiji"),
        ("Chatham Islands Standard Time", "Pacific/Chatham"),
        ("UTC+13", "Etc/GMT-13"),
        ("Tonga Standard Time", "Pacific/Tongatapu"),
        ("Samoa Standard Time", "Pacific/Apia"),
        ("Line Islands Standard Time", "Pacific/Kiritimati"),
    ];
    T.iter().find(|(w, _)| w.eq_ignore_ascii_case(name.trim())).map(|(_, z)| *z)
}

/// A zone by name (IANA, Windows, or a vendor path ending in one); the
/// computer's own zone if unknown.
pub fn zone(tzid: &str) -> Tz {
    let id = tzid.trim_start_matches('/');
    if let Some(z) = Tz::named(id).or_else(|| windows_zone(id).and_then(Tz::named)) {
        return z;
    }
    // Mozilla-prefixed zone IDs retain the IANA name as a suffix.
    let parts: Vec<&str> = id.split('/').collect();
    for n in [2usize, 3] {
        if parts.len() >= n
            && let Some(z) = Tz::named(&parts[parts.len() - n..].join("/"))
        {
            return z;
        }
    }
    Tz::LOCAL
}

fn parse_offset(s: &str) -> Option<i32> {
    let s = s.trim();
    let (sign, rest) = match s.as_bytes().first()? {
        b'-' => (-1, &s[1..]),
        b'+' => (1, &s[1..]),
        _ => (1, s),
    };
    if rest.len() < 4 {
        return None;
    }
    let h: i32 = rest.get(0..2)?.parse().ok()?;
    let m: i32 = rest.get(2..4)?.parse().ok()?;
    let sec: i32 = rest.get(4..6).and_then(|x| x.parse().ok()).unwrap_or(0);
    Some(sign * (h * 3600 + m * 60 + sec))
}

/// Return the UTC transition instant and the offset that takes effect in the specified year.
fn onset(part: &Component, year: i16) -> Option<(Timestamp, i32)> {
    let to = parse_offset(&part.text("TZOFFSETTO"))?;
    let from = parse_offset(&part.text("TZOFFSETFROM")).unwrap_or(to);
    let start = civil::DateTime::strptime("%Y%m%dT%H%M%S", part.get("DTSTART")?.value.trim()).ok()?;
    // Expand the wall time as UTC to avoid applying the DST offset twice.
    let mut local = Tz::UTC.resolve(start)?;
    if let Some(r) = part.get("RRULE") {
        let lo = Tz::UTC.resolve(civil::date(year, 1, 1).at(0, 0, 0, 0))?;
        let hi = Tz::UTC.resolve(civil::date(year + 1, 1, 1).at(0, 0, 0, 0))?;
        let rule = recurrence::Rule::new(&r.value, When::At(local, Tz::UTC))?;
        if !rule.yearly() { return None; }
        local = *rule.between(lo, hi, 1).ok()?.first()?;
    }
    Some((local.checked_sub(SignedDuration::from_secs(from.into())).ok()?, to))
}

/// Match custom VTIMEZONE definitions by their offsets and transition dates for the year.
fn match_vtimezone(vtz: &Component) -> Option<&'static str> {
    let year = Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC).year();
    let std = vtz.children_named("STANDARD").find_map(|p| onset(p, year));
    let dst = vtz.children_named("DAYLIGHT").find_map(|p| onset(p, year));
    let std_off = std.map(|x| x.1).or_else(|| vtz.children_named("STANDARD").next().and_then(|p| parse_offset(&p.text("TZOFFSETTO"))))?;
    let canonical = |n: &str| ["America/", "Europe/", "Asia/", "Africa/", "Australia/", "Pacific/", "Atlantic/", "Indian/"].iter().any(|p| n.starts_with(p));
    let mid = |m| Tz::UTC.resolve(civil::date(year, m, 15).at(0, 0, 0, 0)).unwrap();
    calcard_next::common::timezone::IanaTz::all().filter(|z| canonical(z.name())).find(|z| {
        let zone = z.time_zone();
        let offset = |t| zone.to_offset(t).seconds();
        let Some((d_at, d_off)) = dst else { return offset(mid(1)) == std_off && offset(mid(7)) == std_off };
        let Some((s_at, _)) = std else { return false };
        let h = SignedDuration::from_hours(2);
        let transition = |at: Timestamp, before, after| {
            at.checked_sub(h).is_ok_and(|t| offset(t) == before) && at.checked_add(h).is_ok_and(|t| offset(t) == after)
        };
        transition(d_at, std_off, d_off) && transition(s_at, d_off, std_off)
    }).map(|z| z.name())
}

/// Replace vendor-defined zone references with IANA names that follow the same rules.
pub fn normalize_zones(root: &mut Component) {
    let mut renames: Vec<(String, &'static str)> = vec![];
    for vtz in root.children_named("VTIMEZONE") {
        let id = vtz.text("TZID");
        if id.is_empty() || !zone(&id).is_local() {
            continue;
        }
        if let Some(name) = match_vtimezone(vtz) {
            renames.push((id, name));
        }
    }
    if renames.is_empty() {
        return;
    }
    fn walk(c: &mut Component, renames: &[(String, &'static str)]) {
        for p in c.props.iter_mut() {
            for (k, v) in p.params.iter_mut() {
                if k.eq_ignore_ascii_case("TZID")
                    && let Some((_, n)) = renames.iter().find(|(id, _)| id == v.trim_matches('"'))
                {
                    *v = n.to_string();
                }
            }
        }
        if c.name == "VTIMEZONE"
            && let Some((_, n)) = renames.iter().find(|(id, _)| *id == c.text("TZID"))
        {
            c.set_raw("TZID", &[], n);
        }
        for ch in &mut c.children {
            walk(ch, renames);
        }
    }
    walk(root, &renames);
}

/// Resolve embedded timezone definitions when reading iCalendar text.
pub fn parse_ical(text: &str) -> Option<Component> {
    let mut c = ical::parse(text)?;
    normalize_zones(&mut c);
    Some(c)
}

fn parse_date(value: &str) -> Option<When> {
    let d = civil::Date::strptime("%Y%m%d", value.trim()).ok()?;
    When::date(d)
}

fn parse_stamp(value: &str, tz: Tz) -> Option<When> {
    let v = value.trim();
    if v.len() == 8 {
        return parse_date(v);
    }
    let (v, tz) = v.strip_suffix('Z').map_or((v, tz), |s| (s, Tz::UTC));
    let local = civil::DateTime::strptime("%Y%m%dT%H%M%S", v).ok()?;
    Some(When::At(tz.resolve(local)?, tz))
}

/// Convert a recurrence property to the instant used as an occurrence key.
pub fn when_of(p: &Prop) -> Option<i64> {
    when(p).map(key)
}

pub(crate) fn when(p: &Prop) -> Option<When> {
    let tz = Component::param(p, "TZID").map(zone).unwrap_or(Tz::LOCAL);
    if Component::param(p, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE")) {
        return parse_date(p.value.trim());
    }
    parse_stamp(&p.value, tz)
}

fn tzid_of(p: &Prop) -> Option<String> {
    if Component::param(p, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE")) || p.value.trim().len() == 8 {
        return None;
    }
    if p.value.trim().ends_with('Z') {
        return Some("UTC".into());
    }
    Component::param(p, "TZID").map(|t| {
        let z = zone(t);
        if z.is_local() { t.to_string() } else { z.name().to_string() }
    })
}

/// "PT1H30M", "P1D", "-PT15M" → duration.
pub(crate) fn parse_duration(s: &str) -> Option<SignedDuration> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let s = s.strip_prefix('P')?;
    let mut total = SignedDuration::ZERO;
    let mut num = String::new();
    let mut in_time = false;
    for c in s.chars() {
        match c {
            'T' => in_time = true,
            '0'..='9' => num.push(c),
            u => {
                let n: i64 = num.parse().ok()?;
                num.clear();
                let unit = match (u, in_time) {
                    ('W', _) => 604_800,
                    ('D', _) => 86_400,
                    ('H', true) => 3600,
                    ('M', true) => 60,
                    ('S', true) => 1,
                    _ => return None,
                };
                total = total.checked_add(SignedDuration::from_secs(n.checked_mul(unit)?))?;
            }
        }
    }
    Some(if neg { -total } else { total })
}

pub fn midnight(tz: Tz, d: Date) -> CalendarTime {
    at_local(tz, d.to_datetime(Time::MIN)).unwrap_or_else(|| tz.display(if d.year() < 0 { Timestamp::MIN } else { Timestamp::MAX }))
}

/// Midnight to midnight in the selected zone, including 23- and 25-hour days.
pub fn day_bounds(tz: Tz, date: Date) -> Result<(CalendarTime, CalendarTime)> {
    let local = date.to_datetime(Time::MIN);
    let next = local.date().tomorrow()?.at(0, 0, 0, 0);
    Ok((tz.display(tz.resolve(local).context("invalid day start")?), tz.display(tz.resolve(next).context("invalid day end")?)))
}

impl When {
    // Civil dates extend a little beyond Jiff's representable UTC range.
    // All-day recurrence keys must have a representable midnight.
    fn date(d: civil::Date) -> Option<Self> {
        Tz::UTC.resolve(d.at(0, 0, 0, 0))?;
        Some(Self::Date(d))
    }

    fn zone(self) -> Tz {
        match self { Self::Date(_) => Tz::UTC, Self::At(_, z) => z }
    }

    fn instant(self) -> Timestamp {
        match self {
            Self::At(t, _) => t,
            Self::Date(d) => Tz::UTC.resolve(d.at(0, 0, 0, 0)).expect("valid calendar date"),
        }
    }

    fn local(self, tz: Tz) -> civil::DateTime {
        match self {
            Self::At(t, _) => tz.rules().to_datetime(t),
            Self::Date(d) => d.at(0, 0, 0, 0),
        }
    }
}

pub(crate) fn in_tz(w: When, tz: Tz) -> CalendarTime {
    match w {
        When::At(t, _) => tz.display(t),
        // All-day events retain their calendar date in every display zone.
        When::Date(d) => tz.display(tz.resolve(d.at(0, 0, 0, 0)).unwrap_or_else(|| w.instant())),
    }
}

/// The instant used to match RECURRENCE-ID / EXDATE against occurrences.
pub(crate) fn key(w: When) -> i64 {
    w.instant().as_second()
}


/// Every occurrence of `objects` overlapping [from, to), in `from`'s time
/// zone, sorted by start.
pub fn occurrences(objects: &[Object], from: CalendarTime, to: CalendarTime) -> Vec<Occurrence> {
    filtered_occurrences(objects, from, to, |_, _, _| true)
}

/// An agenda excludes cancelled meetings and invitations the user declined.
/// Keep excluded exceptions in the expansion so the old slot stays suppressed.
pub fn agenda(objects: &[Object], calendars: &[Calendar], cfg: &Config, from: CalendarTime, to: CalendarTime) -> Vec<Occurrence> {
    filtered_occurrences(objects, from, to, |id, event, master| {
        calendars.iter().find(|c| c.id == id).is_some_and(|c| attending(cfg, &c.account, event, master))
    })
}

fn attending(cfg: &Config, account: &str, event: &Component, master: Option<&Component>) -> bool {
    let status = event.get("STATUS").or_else(|| master?.get("STATUS"));
    if status.is_some_and(|p| p.value.eq_ignore_ascii_case("CANCELLED")) { return false; }
    if let Some((_, me)) = crate::invite::identity_in(cfg, event, account)
        .or_else(|| crate::invite::identity_in(cfg, master?, account))
        && crate::invite::my_partstat(event, &me.email).or_else(|| crate::invite::my_partstat(master?, &me.email))
            .is_some_and(|s| s.eq_ignore_ascii_case("DECLINED")) { return false; }
    true
}

fn filtered_occurrences(objects: &[Object], from: CalendarTime, to: CalendarTime,
                        include: impl Fn(i64, &Component, Option<&Component>) -> bool) -> Vec<Occurrence> {
    let tz = from.zone;
    let mut out = vec![];
    for o in objects {
        let events: Vec<&Component> = o.ical.children_named("VEVENT").collect();
        // A subscription feed may contain multiple unrelated series in one object.
        let mut uids: Vec<String> = vec![];
        for e in &events {
            let u = e.text("UID");
            if !uids.contains(&u) {
                uids.push(u);
            }
        }
        for uid in uids {
            let mine: Vec<&Component> = events.iter().filter(|e| e.text("UID") == uid).copied().collect();
            let master = mine.iter().find(|e| e.get("RECURRENCE-ID").is_none()).copied();
            let overrides: Vec<(i64, &Component)> =
                mine.iter().filter_map(|e| Some((key(when(e.get("RECURRENCE-ID")?)?), *e))).collect();
            if let Some(m) = master && include(o.calendar, m, None) {
                expand(o, m, &overrides, from, to, tz, &mut out);
            }
            for (k, e) in &overrides {
                if !include(o.calendar, e, master) { continue; }
                // Keep the key in overrides to suppress the original time slot.
                if master.is_some() && e.get("STATUS").is_some_and(|p| p.value.eq_ignore_ascii_case("CANCELLED")) { continue; }
                if let Some((start, len)) = span(e) {
                    let Some(mut occ) = occurrence(o, e, start, len, tz, true) else { continue };
                    occ.instance = Some(*k);
                    if let Some(m) = master {
                        occ.rrule = m.get("RRULE").map(|p| p.value.clone());
                        if e.get("CLASS").is_none() {
                            occ.private = private_event(m);
                        }
                    }
                    if occ.start < to && (occ.end > from || occ.start >= from) {
                        out.push(occ);
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| (a.start, !a.all_day, &a.summary).cmp(&(b.start, !b.all_day, &b.summary)));
    out
}

pub(crate) fn span(e: &Component) -> Option<(When, SignedDuration)> {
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

#[derive(Clone, Copy)]
enum Trigger {
    Relative { offset: SignedDuration, from_end: bool },
    Absolute(When),
}

impl Trigger {
    fn time(self, start: CalendarTime, end: CalendarTime) -> Option<CalendarTime> {
        match self {
            Self::Relative { offset, from_end } => {
                let base = if from_end { end } else { start };
                base.checked_add(offset)
            }
            Self::Absolute(w) => Some(in_tz(w, start.zone)),
        }
    }
}

fn alarms(e: &Component) -> Vec<Trigger> {
    e.children_named("VALARM").filter_map(|a| {
        let t = a.get("TRIGGER")?;
        if Component::param(t, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE-TIME")) {
            return when(t).map(Trigger::Absolute);
        }
        Some(Trigger::Relative {
            offset: parse_duration(&t.value)?,
            from_end: Component::param(t, "RELATED").is_some_and(|v| v.eq_ignore_ascii_case("END")),
        })
    }).collect()
}

fn is_meeting_link(raw: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(raw) else { return false };
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() { return false; }
    let host = u.host_str().unwrap_or("");
    match host {
        "meet.google.com" => u.path().len() > 1,
        "teams.microsoft.com" | "teams.live.com" => u.path().starts_with("/l/meetup-join/") || u.path().starts_with("/meet/"),
        _ if host == "zoom.us" || host.ends_with(".zoom.us") || host == "zoomgov.com" || host.ends_with(".zoomgov.com") =>
            ["/j/", "/my/", "/wc/"].iter().any(|prefix| u.path().starts_with(prefix)),
        _ => false,
    }
}

fn private_event(e: &Component) -> bool {
    matches!(e.text("CLASS").to_ascii_uppercase().as_str(), "PRIVATE" | "CONFIDENTIAL")
}

fn occurrence(o: &Object, e: &Component, start: When, len: SignedDuration, tz: Tz, recurring: bool) -> Option<Occurrence> {
    let s = in_tz(start, tz);
    let end = match start {
        When::Date(d) => {
            let after = d.checked_add(SignedDuration::from_hours((len.as_hours() / 24).max(1) * 24)).ok()?;
            in_tz(When::date(after)?, tz)
        }
        When::At(t, _) => tz.display(t.checked_add(len).ok()?),
    };
    let al = alarms(e);
    let alerts = al.iter().filter_map(|a| a.time(s, end)).collect();
    let alert = al.iter().find_map(|a| match a {
        Trigger::Relative { .. } => Some((s - a.time(s, end)?).as_mins()),
        Trigger::Absolute(_) => None,
    });
    let mut description = e.text("DESCRIPTION");
    let mut body_links = e.text("X-THURN-BODY-LINKS");
    let mut labels: Vec<String> = serde_json::from_str(&e.text("X-THURN-LINK-LABELS")).unwrap_or_default();
    if let Some(alt) = e.all("X-ALT-DESC").find(|p| Component::param(p, "FMTTYPE").is_some_and(|v| v.eq_ignore_ascii_case("text/html"))) {
        let rich = thurn_render::html_to_text(&thurn_dav::vcard::unescape(&alt.value), 100);
        if description.is_empty() { description = rich.plain_text(); }
        if body_links.is_empty() {
            labels = rich.links.iter().map(|l| l.text.clone()).collect();
            body_links = rich.links.iter().map(|l| format!("[{}] {}", l.n, l.url)).collect::<Vec<_>>().join("\n");
        }
    }
    let mut conference_links: Vec<String> = e.all("CONFERENCE").chain(e.all("X-GOOGLE-CONFERENCE"))
        .map(|p| thurn_dav::vcard::unescape(&p.value)).collect();
    // Many invitations have only an HTML anchor or a written-out join URL.
    for text in [&body_links, &description, &e.text("LOCATION"), &e.text("URL")] {
        for (start, end) in thurn_render::links::find_in_text(text) {
            let raw = &text[start..end];
            if is_meeting_link(&thurn_render::links::inspect(0, "", raw).target) && !conference_links.iter().any(|u| u == raw) {
                conference_links.push(raw.to_owned());
            }
        }
    }
    let mut details = Vec::new();
    let dial = e.text("X-THURN-DIAL-IN");
    if !dial.is_empty() { details.push(dial); }
    let mut lines = description.lines().map(str::trim).filter(|s| !s.is_empty()).peekable();
    while let Some(line) = lines.next() {
        if let Some((label, value)) = line.split_once(':')
            && matches!(label.trim().to_ascii_lowercase().as_str(), "meeting id" | "conference id" | "phone conference id" | "passcode" | "meeting passcode" | "meeting password" | "dial-in") {
            let value = if value.trim().is_empty() { lines.peek().copied().unwrap_or("") } else { value.trim() };
            if !value.is_empty() { details.push(format!("{}: {value}", label.trim())); }
        }
    }
    let body_links = body_links.lines().enumerate().filter_map(|(i, line)| {
        let (_, uri) = line.split_once(' ')?;
        Some(thurn_render::links::inspect(i + 1, labels.get(i).map(String::as_str).unwrap_or(""), uri))
    }).collect();
    Some(Occurrence {
        calendar: o.calendar,
        url: o.url.clone(),
        uid: e.text("UID"),
        summary: Some(e.text("SUMMARY")).filter(|x| !x.trim().is_empty()).unwrap_or_else(|| "(no title)".into()),
        location: e.text("LOCATION"),
        description,
        start: s,
        end,
        all_day: matches!(start, When::Date(_)),
        recurring,
        instance: None,
        rrule: e.get("RRULE").map(|p| p.value.clone()),
        meeting: e.get("ATTENDEE").is_some(),
        tzid: e.get("DTSTART").and_then(tzid_of),
        alerts,
        alert,
        link: e.text("URL"),
        busy: !e.text("TRANSP").eq_ignore_ascii_case("TRANSPARENT"),
        private: private_event(e),
        conference_links,
        body_links,
        call_details: details.join("\n"),
        exchange_files: e.text("X-THURN-EXCHANGE-FILES"),
        exchange_event_id: e.text(crate::graph_calendar::X_GRAPH_ID),
        exchange_attachments: serde_json::from_str(&e.text(crate::graph_calendar::ATTACHMENT_DATA)).ok(),
        outlook_url: e.text("X-THURN-OUTLOOK-URL"),
        attachments: e
            .all("ATTACH")
            .map(|p| {
                let name = Component::param(p, "FILENAME").or(Component::param(p, "X-FILENAME")).map(str::to_string);
                if Component::param(p, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("BINARY")) {
                    (name.unwrap_or_else(|| "attachment".into()), "inline".into())
                } else {
                    (name.unwrap_or_else(|| p.value.rsplit('/').next().unwrap_or("link").to_string()), p.value.clone())
                }
            })
            .collect(),
    })
}

/// Return each alarm whose trigger falls in (since, now], in the display time zone.
pub fn due_reminders(o: &Object, account: &str, cfg: &Config, fallback: Option<i64>, since: CalendarTime, now: CalendarTime) -> Vec<(Occurrence, CalendarTime)> {
    let events: Vec<_> = o.ical.children_named("VEVENT").collect();
    let mut due = Vec::new();
    for &event in &events {
        let uid = event.text("UID");
        let instance = event.get("RECURRENCE-ID").and_then(when_of);
        let master = if instance.is_some() {
            events.iter().copied().find(|e| e.get("RECURRENCE-ID").is_none() && e.text("UID") == uid)
        } else { Some(event) };
        if !attending(cfg, account, event, master) { continue; }
        let Some((start, len)) = span(event) else { continue };
        let mut triggers = alarms(event);
        if triggers.is_empty() && matches!(start, When::At(..))
            && let Some(offset) = fallback.filter(|m| *m >= 0).and_then(SignedDuration::try_from_mins) {
            triggers.push(Trigger::Relative { offset: -offset, from_end: false });
        }
        if triggers.is_empty() { continue }
        let overrides: Vec<_> = events.iter().copied().filter(|e| e.text("UID") == uid)
            .filter_map(|e| Some((when_of(e.get("RECURRENCE-ID")?)?, e))).collect();
        for trigger in triggers {
            let mut candidates = Vec::new();
            let recurring = event.get("RRULE").is_some() || event.get("RDATE").is_some();
            if instance.is_some() || !recurring || matches!(trigger, Trigger::Absolute(_)) {
                // An absolute master alarm belongs to the first slot and fires only once.
                if recurring && instance.is_none() && (overrides.iter().any(|(k, _)| *k == key(start))
                    || event.all("EXDATE").flat_map(stamps).any(|w| key(w) == key(start))) { continue }
                if let Some(mut occ) = occurrence(o, event, start, len, now.zone, recurring || instance.is_some()) {
                    occ.instance = instance.or_else(|| recurring.then(|| key(start)));
                    candidates.push(occ);
                }
            } else if let Trigger::Relative { offset, from_end } = trigger {
                // Search for starts that produce this trigger, however far away the event is.
                let Some(lead) = offset.checked_add(if from_end { len } else { SignedDuration::ZERO }) else { continue };
                let pad = if from_end && matches!(start, When::Date(_)) { SignedDuration::from_hours(48) } else { SignedDuration::ZERO };
                let Some(lo) = since.checked_sub(lead).and_then(|t| t.checked_sub(pad)) else { continue };
                let Some(hi) = now.checked_sub(lead).and_then(|t| t.checked_add(pad + SignedDuration::from_secs(1))) else { continue };
                expand(o, event, &overrides, lo, hi, now.zone, &mut candidates);
            }
            for occ in candidates {
                if let Some(at) = trigger.time(occ.start, occ.end) && since < at && at <= now {
                    due.push((occ, at));
                }
            }
        }
    }
    due
}

fn expand(o: &Object, m: &Component, overrides: &[(i64, &Component)], from: CalendarTime, to: CalendarTime, tz: Tz, out: &mut Vec<Occurrence>) {
    let Some((start, len)) = span(m) else { return };
    let rules: Vec<&Prop> = m.all("RRULE").collect();
    let rdates: Vec<When> = m.all("RDATE").flat_map(stamps).collect();
    if rules.is_empty() && rdates.is_empty() {
        let Some(occ) = occurrence(o, m, start, len, tz, false) else { return };
        if occ.start < to && (occ.end > from || occ.start >= from) {
            out.push(occ);
        }
        return;
    }
    // All-day keys are UTC midnight, independently of the display zone.
    let all_day = matches!(start, When::Date(_));
    let lo = Timestamp::from_second(from.instant.as_second().saturating_sub(len.as_secs()).saturating_sub(if all_day { 172800 } else { 0 }))
        .unwrap_or(Timestamp::MIN);
    let hi = Timestamp::from_second(to.instant.as_second() + if all_day { 86400 } else { 0 }).unwrap_or(Timestamp::MAX);
    let excluded: std::collections::HashSet<_> = m.all("EXDATE").flat_map(stamps).map(key)
        .chain(overrides.iter().map(|(id, _)| *id)).collect();
    let mut slots: std::collections::BTreeSet<_> = rdates.into_iter().map(When::instant).collect();
    if rules.is_empty() { slots.insert(start.instant()); }
    for r in rules {
        match recurrence::Rule::new(&r.value, start).context("invalid RRULE")
            .and_then(|rule| rule.between(lo, hi, 5001 + excluded.len())) {
            Ok(times) => slots.extend(times),
            Err(err) => {
                log::warn!("calendar: cannot expand recurrence: {err}");
                slots.insert(start.instant());
            }
        }
    }
    let mut in_window = 0;
    for at in slots {
        let k = at.as_second();
        if at < lo || at >= hi || excluded.contains(&k) { continue; }
        let w = if all_day {
            When::Date(jiff::tz::TimeZone::UTC.to_datetime(at).date())
        } else {
            When::At(at, start.zone())
        };
        let Some(mut occ) = occurrence(o, m, w, len, tz, true) else { continue };
        occ.instance = Some(k);
        if occ.start < to && (occ.end > from || occ.start >= from) {
            out.push(occ);
            in_window += 1;
            if in_window == 5000 {
                break;
            }
        }
    }
}

/// The values of an EXDATE/RDATE line (may hold several, comma separated).
fn stamps(p: &Prop) -> Vec<When> {
    let tz = Component::param(p, "TZID").map(zone).unwrap_or(Tz::LOCAL);
    let date = Component::param(p, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
    p.value
        .split(',')
        .filter_map(|v| if date { parse_date(v.trim()) } else { parse_stamp(v, tz) })
        .collect()
}


#[derive(Clone, Debug, PartialEq, Default)]
pub enum Repeat {
    Never,
    Daily,
    Weekly,
    Monthly,
    Yearly,
    /// Custom recurrence rule in iCalendar RRULE syntax.
    Custom(String),
    /// Preserve the original RRULE during unrelated edits.
    #[default]
    Keep,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Alert {
    /// Preserve existing reminders during unrelated edits.
    #[default]
    Keep,
    None,
    /// Zero fires at the event start.
    Before(i64),
}

impl Repeat {
    pub fn of(rrule: Option<&str>) -> Repeat {
        let Some(r) = rrule else { return Repeat::Never };
        let parts: Vec<&str> = r.split(';').collect();
        if parts.len() != 1 {
            return Repeat::Custom(r.to_string());
        }
        match parts[0].to_ascii_uppercase().as_str() {
            "FREQ=DAILY" => Repeat::Daily,
            "FREQ=WEEKLY" => Repeat::Weekly,
            "FREQ=MONTHLY" => Repeat::Monthly,
            "FREQ=YEARLY" => Repeat::Yearly,
            _ => Repeat::Custom(r.to_string()),
        }
    }
    /// The RRULE value it stands for (None: no repeats, or keep).
    pub fn rule(&self) -> Option<String> {
        match self {
            Repeat::Daily => Some("FREQ=DAILY".into()),
            Repeat::Weekly => Some("FREQ=WEEKLY".into()),
            Repeat::Monthly => Some("FREQ=MONTHLY".into()),
            Repeat::Yearly => Some("FREQ=YEARLY".into()),
            Repeat::Custom(r) => Some(r.clone()),
            _ => None,
        }
    }
}

/// Edit times are local to `tz`, defaulting to the system zone. All-day end dates are inclusive.
#[derive(Clone, Debug, Default)]
pub struct Edit {
    pub summary: String,
    pub location: String,
    pub description: String,
    pub all_day: bool,
    pub start: DateTime,
    pub end: DateTime,
    pub repeat: Repeat,
    pub tz: Option<String>,
    pub alert: Alert,
    /// An absent value preserves the stored field.
    pub url: Option<String>,
    pub busy: Option<bool>,
    pub private: Option<bool>,
    /// Files to attach (name, content type, bytes), inline in the event.
    pub attach: Vec<(String, String, Vec<u8>)>,
    /// Remove attachments by their displayed names.
    pub detach: Vec<String>,
}

fn stamp_now() -> String {
    Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// Apply the recurrence rule only when editing the series.
fn apply(ev: &mut Component, e: &Edit, series: bool, editor: Option<(&Account, &Paths)>) -> Result<()> {
    let start = e.start;
    let end = e.end;
    if end < start {
        bail!("the event ends before it starts");
    }
    ev.set_text("SUMMARY", e.summary.trim());
    ev.set_text("LOCATION", e.location.trim());
    ev.set_text("DESCRIPTION", e.description.trim_end());
    ev.remove("DURATION");
    if e.all_day {
        let first = start.date();
        let after = end.date().tomorrow().context("bad end date")?;
        ev.set_raw("DTSTART", &[("VALUE", "DATE")], &first.strftime("%Y%m%d").to_string());
        ev.set_raw("DTEND", &[("VALUE", "DATE")], &after.strftime("%Y%m%d").to_string());
    } else {
        let name = e.tz.clone().or_else(|| local_zone().map(|z| z.name().to_string()));
        match name.filter(|n| !zone(n).is_local()) {
            Some(n) => {
                ev.set_raw("DTSTART", &[("TZID", &n)], &start.strftime("%Y%m%dT%H%M%S").to_string());
                ev.set_raw("DTEND", &[("TZID", &n)], &end.strftime("%Y%m%dT%H%M%S").to_string());
            }
            None => {
                let utc = |t| Tz::LOCAL.resolve(t).map(|l| l.strftime("%Y%m%dT%H%M%SZ").to_string());
                ev.set_raw("DTSTART", &[], &utc(start).context("bad start time")?);
                ev.set_raw("DTEND", &[], &utc(end).context("bad end time")?);
            }
        }
    }
    if series {
        match &e.repeat {
            Repeat::Keep => {}
            r => {
                ev.remove("RRULE");
                if let Some(rule) = r.rule() {
                    ev.set_raw("RRULE", &[], &rule);
                } else {
                    ev.remove("EXDATE");
                    ev.remove("RDATE");
                }
            }
        }
    }
    match e.alert {
        Alert::Keep => {}
        Alert::None => ev.children.retain(|c| c.name != "VALARM"),
        Alert::Before(m) => {
            ev.children.retain(|c| c.name != "VALARM");
            let mut a = Component::new("VALARM");
            a.set_raw("ACTION", &[], "DISPLAY");
            a.set_text("DESCRIPTION", e.summary.trim());
            a.set_raw("TRIGGER", &[], &if m == 0 { "PT0S".to_string() } else { format!("-PT{m}M") });
            ev.children.push(a);
        }
    }
    if let Some(u) = &e.url {
        ev.set_raw("URL", &[], u.trim());
    }
    if let Some(b) = e.busy {
        ev.set_raw("TRANSP", &[], if b { "OPAQUE" } else { "TRANSPARENT" });
    }
    if let Some(p) = e.private {
        ev.set_raw("CLASS", &[], if p { "PRIVATE" } else { "PUBLIC" });
    }
    if !e.detach.is_empty() {
        ev.props.retain(|p| {
            p.name != "ATTACH" || {
                let n = Component::param(p, "FILENAME").or(Component::param(p, "X-FILENAME")).unwrap_or("");
                !e.detach.iter().any(|d| d == n || p.value.ends_with(d.as_str()))
            }
        });
    }
    for (name, ctype, data) in &e.attach {
        use base64::Engine;
        let mut p = Prop::new("ATTACH", &base64::engine::general_purpose::STANDARD.encode(data));
        p.params = vec![
            ("ENCODING".into(), "BASE64".into()),
            ("VALUE".into(), "BINARY".into()),
            ("FMTTYPE".into(), ctype.clone()),
            ("FILENAME".into(), format!("\"{}\"", name.replace('"', ""))),
        ];
        ev.props.push(p);
    }
    if let Some((account, paths)) = editor {
        advance_if_organizer(ev, account, paths)?;
    } else {
        ev.set_raw("SEQUENCE", &[], "0");
    }
    ev.set_raw("DTSTAMP", &[], &stamp_now());
    ev.set_raw("LAST-MODIFIED", &[], &stamp_now());
    Ok(())
}

pub(crate) fn advance_if_organizer(event: &mut Component, account: &Account, paths: &Paths) -> Result<()> {
    let Some(organizer) = event.get("ORGANIZER").map(crate::invite::Person::of) else { return Ok(()) };
    if event.get(crate::invite::X_FROM).is_some_and(|p| !crate::invite::Person::of(p).email.eq_ignore_ascii_case(&organizer.email)) {
        return Ok(());
    }
    let owns = account.is_me(&organizer.email) || (paths.config_file.is_file() &&
        Config::load_for_setup(&paths.config_file)?.accounts.iter().any(|a| a.is_me(&organizer.email)));
    if owns {
        crate::invite::advance_sequence(event)?;
    }
    Ok(())
}

/// Assign scheduling to the client so calendar writes cannot trigger server-generated invitations.
pub(crate) fn no_scheduling(c: &mut Component) {
    for p in c.props.iter_mut().filter(|p| p.name == "ATTENDEE" || p.name == "ORGANIZER") {
        p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("SCHEDULE-AGENT") && !k.eq_ignore_ascii_case("SCHEDULE-FORCE-SEND"));
        p.params.push(("SCHEDULE-AGENT".into(), "CLIENT".into()));
    }
    for ch in &mut c.children {
        no_scheduling(ch);
    }
}

/// Return the URL assigned to the created event.
pub async fn create(acct: &Account, paths: &Paths, cal: &Calendar, e: &Edit) -> Result<String> {
    if cal.readonly {
        bail!("{} is read only", cal.name);
    }
    if crate::graph_calendar::is_graph(cal) {
        return crate::graph_calendar::create(acct, paths, cal, e).await;
    }
    let uid = crate::addressbook::new_uid();
    let mut ev = Component::new("VEVENT");
    ev.set_text("UID", &uid);
    ev.set_raw("CREATED", &[], &stamp_now());
    apply(&mut ev, e, true, None)?;
    let mut root = Component::new("VCALENDAR");
    root.set_raw("VERSION", &[], "2.0");
    root.set_raw("PRODID", &[], "-//thurn//calendar//EN");
    root.children.push(ev);
    if cal.is_local() { return local_pim::save_event(paths, cal, None, &root); }
    if acct.jmap_calendars() { return crate::jmap_calendar::put(acct, paths, cal, &root, None, None).await; }
    let c = client(acct, paths).await?;
    let url = c.new_url(Kind::Calendars, &cal.url, &uid)?;
    let data = root.to_string();
    let etag = c.put(Kind::Calendars, &url, &data, None).await?;
    store_after_put(&c, paths, cal, &url, etag, &data).await?;
    Ok(url)
}

pub(crate) fn master_mut<'a>(root: &'a mut Component, uid: &str) -> Option<&'a mut Component> {
    root.children.iter_mut().find(|c| c.name == "VEVENT" && c.get("RECURRENCE-ID").is_none() && c.text("UID") == uid)
}

/// Require the cached server version before replacing the event.
pub(crate) async fn put_back(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, mut root: Component) -> Result<()> {
    if cal.readonly {
        bail!("{} is read only", cal.name);
    }
    if cal.is_local() { return local_pim::save_event(paths, cal, Some(o), &root).map(drop); }
    if crate::graph_calendar::is_graph(cal) {
        return crate::graph_calendar::put_ical(acct, paths, cal, &root, Some(o)).await.map(|_| ());
    }
    no_scheduling(&mut root);
    if acct.jmap_calendars() { return crate::jmap_calendar::put(acct, paths, cal, &root, Some(o), None).await.map(|_| ()); }
    let c = client(acct, paths).await?;
    let data = root.to_string();
    let etag = c.put(Kind::Calendars, &o.url, &data, Some(&o.etag)).await?;
    store_after_put(&c, paths, cal, &o.url, etag, &data).await
}

/// The actual master, even when its first occurrence was moved or excluded.
pub fn series_master(o: &Object, uid: &str, tz: Tz) -> Option<Occurrence> {
    let master = o.ical.children_named("VEVENT").find(|c| c.get("RECURRENCE-ID").is_none() && c.text("UID") == uid)?;
    let (start, len) = span(master)?;
    occurrence(o, master, start, len, tz, master.get("RRULE").is_some() || master.get("RDATE").is_some())
}

/// Anchor a whole-series edit made from a later occurrence to the master's date.
pub fn anchor_series_edit(o: &Object, occ: &Occurrence, e: &mut Edit) {
    let tz = e.tz.as_deref().map(zone).unwrap_or(Tz::LOCAL);
    if let Some(master) = series_master(o, &occ.uid, tz) {
        let date = if occ.all_day { occ.start.date() } else { occ.start.in_zone(tz).date() };
        let shift = master.start.date() - date;
        e.start += shift;
        e.end += shift;
    }
}

fn apply_series(root: &mut Component, uid: &str, e: &Edit, editor: Option<(&Account, &Paths)>) -> Result<()> {
    let ev = master_mut(root, uid).context("no event in this object")?;
    let previous = ev.get("DTSTART").cloned().context("no start")?;
    apply(ev, e, true, editor)?;
    let start = ev.get("DTSTART").cloned().context("no start")?;
    if e.repeat == Repeat::Never {
        root.children.retain(|c| c.name != "VEVENT" || c.text("UID") != uid || c.get("RECURRENCE-ID").is_none());
        return Ok(());
    }
    rekey_exceptions(root, uid, &previous, &start)
}

/// Translate recurrence keys in the old master's wall time, then write them in the new zone.
fn rekey_exceptions(root: &mut Component, uid: &str, old: &Prop, new: &Prop) -> Result<()> {
    let before = when(old).context("invalid original series start")?;
    let after = when(new).context("invalid new series start")?;
    let old_zone = before.zone();
    let new_zone = after.zone();
    if before == after && old_zone == new_zone { return Ok(()) }
    let delta = before.local(old_zone).duration_until(after.local(new_zone));
    for ev in root.children.iter_mut().filter(|c| c.name == "VEVENT" && c.text("UID") == uid) {
        for p in ev.props.iter_mut().filter(|p| matches!(p.name.as_str(), "EXDATE" | "RDATE" | "RECURRENCE-ID")) {
            let mut values = Vec::new();
            for w in date_values(p)? {
                let local = w.local(old_zone).checked_add(delta).context("exception date out of range")?;
                let stamp = match after {
                    When::Date(_) => When::date(local.date()).context("exception date out of range")?,
                    When::At(..) => When::At(new_zone.resolve(local).context("invalid exception time in the new zone")?, new_zone),
                };
                values.push(stamp_like(&p.name, new, key(stamp))?.value);
            }
            p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("TZID") && !k.eq_ignore_ascii_case("VALUE"));
            p.params.extend(new.params.iter().filter(|(k, _)| k.eq_ignore_ascii_case("TZID") || k.eq_ignore_ascii_case("VALUE")).cloned());
            p.value = values.join(",");
        }
    }
    Ok(())
}

fn date_values(p: &Prop) -> Result<Vec<When>> {
    let values = stamps(p);
    anyhow::ensure!(values.len() == p.value.split(',').count(), "cannot edit unsupported {} value", p.name);
    Ok(values)
}

/// Editing the master affects the whole series.
pub async fn update(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, uid: &str, e: &Edit) -> Result<()> {
    if crate::graph_calendar::is_graph(cal) {
        if cal.readonly {
            bail!("{} is read only", cal.name);
        }
        return crate::graph_calendar::update(acct, paths, o, e).await;
    }
    let mut root = o.ical.clone();
    apply_series(&mut root, uid, e, Some((acct, paths)))?;
    put_back(acct, paths, cal, o, root).await
}

/// Apply pending edits and store the whole series at the destination before deleting the source.
#[allow(clippy::too_many_arguments)]
pub async fn move_to(from_acct: &Account, to_acct: &Account, paths: &Paths, from: &Calendar, to: &Calendar, o: &Object, uid: &str, edit: Option<&Edit>) -> Result<String> {
    if from.readonly {
        bail!("{} is read only", from.name);
    }
    if to.readonly {
        bail!("{} is read only", to.name);
    }
    if crate::graph_calendar::is_graph(to) && o.ical.children_named("VEVENT").any(|ev| {
        ev.get("RECURRENCE-ID").is_some() || ev.get("EXDATE").is_some() || ev.get("RDATE").is_some()
    }) {
        bail!("Microsoft 365 cannot preserve this series’ exceptions during a move");
    }
    if crate::graph_calendar::is_graph(from) { crate::graph_calendar::allow_delete(o)?; }
    let mut root = o.ical.clone();
    if let Some(e) = edit {
        apply_series(&mut root, uid, e, Some((from_acct, paths)))?;
    }
    no_scheduling(&mut root);
    let data = root.to_string();
    // Write the destination before removing the source so a failed move preserves the event.
    if from_acct.jmap_calendars() && to_acct.jmap_calendars() && from.account == to.account && crate::jmap_calendar::same_source(from, to)? {
        return crate::jmap_calendar::put(to_acct, paths, to, &root, Some(o), Some(from)).await;
    }
    let url = if to.is_local() {
        if from.is_local() { return local_pim::move_event(paths, from, to, o, &root); }
        local_pim::save_event(paths, to, None, &root)?
    } else if to_acct.jmap_calendars() {
        crate::jmap_calendar::put(to_acct, paths, to, &root, None, None).await?
    } else if crate::graph_calendar::is_graph(to) {
        crate::graph_calendar::put_ical(to_acct, paths, to, &root, None).await.with_context(|| format!("adding it to {}", to.name))?
    } else {
        let tc = client(to_acct, paths).await?;
        let url = tc.new_url(Kind::Calendars, &to.url, uid)?;
        let etag = tc.put(Kind::Calendars, &url, &data, None).await.with_context(|| format!("adding it to {}", to.name))?;
        store_after_put(&tc, paths, to, &url, etag, &data).await?;
        url
    };
    delete(from_acct, paths, from, o).await.with_context(|| format!("it is now in {} too, but removing it from {} failed", to.name, from.name))?;
    Ok(url)
}

/// RECURRENCE-ID / EXDATE for an instance, written like the series' DTSTART.
pub(crate) fn instance_prop(name: &str, master: &Component, instance: i64) -> Result<Prop> {
    stamp_like(name, master.get("DTSTART").context("no start")?, instance)
}

fn stamp_like(name: &str, start: &Prop, instance: i64) -> Result<Prop> {
    let date = Component::param(start, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE")) || start.value.trim().len() == 8;
    let t = Timestamp::from_second(instance).context("bad time")?;
    let (params, value): (Vec<(String, String)>, String) = if date {
        (vec![("VALUE".into(), "DATE".into())], t.strftime("%Y%m%d").to_string())
    } else if start.value.trim().ends_with('Z') {
        (vec![], t.strftime("%Y%m%dT%H%M%SZ").to_string())
    } else if let Some(tzid) = Component::param(start, "TZID") {
        (vec![("TZID".into(), tzid.to_string())], zone(tzid).rules().to_datetime(t).strftime("%Y%m%dT%H%M%S").to_string())
    } else {
        (vec![], Tz::LOCAL.rules().to_datetime(t).strftime("%Y%m%dT%H%M%S").to_string())
    };
    let mut p = Prop::new(name, &value);
    p.params = params;
    Ok(p)
}

/// Store an exception for the selected occurrence.
pub async fn update_one(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence, e: &Edit) -> Result<()> {
    if crate::graph_calendar::is_graph(cal) {
        if cal.readonly {
            bail!("{} is read only", cal.name);
        }
        return crate::graph_calendar::update_one(acct, paths, o, occ, e).await;
    }
    let instance = occ.instance.context("not part of a series")?;
    let mut root = o.ical.clone();
    let existing = root.children.iter().position(|c| {
        c.name == "VEVENT" && c.text("UID") == occ.uid && c.get("RECURRENCE-ID").and_then(when).is_some_and(|w| key(w) == instance)
    });
    match existing {
        Some(i) => apply(&mut root.children[i], e, false, Some((acct, paths)))?,
        None => {
            let master = master_mut(&mut root, &occ.uid).context("no event in this object")?.clone();
            let mut ex = master.clone();
            for p in ["RRULE", "RDATE", "EXDATE", "RECURRENCE-ID"] {
                ex.remove(p);
            }
            ex.props.push(instance_prop("RECURRENCE-ID", &master, instance)?);
            apply(&mut ex, e, false, Some((acct, paths)))?;
            root.children.push(ex);
        }
    }
    put_back(acct, paths, cal, o, root).await
}

pub(crate) fn rule_count(rule: &str) -> Option<u32> {
    rule.split(';').filter_map(|s| s.split_once('=')).find(|(k, _)| k.eq_ignore_ascii_case("COUNT"))?.1.parse().ok()
}

struct SplitRules {
    prefix: String,
    successor: Repeat,
    /// Distance from an additional RDATE to the next regular slot in series wall time.
    next_slot: SignedDuration,
}

/// Count RRULE slots before exclusions and detached edits. Additional RDATEs leave COUNT unchanged.
fn split_rules(master: &Component, instance: i64, edit: &Repeat, graph: bool) -> Result<SplitRules> {
    let Some(rule) = master.get("RRULE") else {
        anyhow::ensure!(!graph && master.get("RDATE").is_some(), "this series has no repeat dates");
        return Ok(SplitRules { prefix: String::new(), successor: edit.clone(), next_slot: SignedDuration::ZERO });
    };
    let rule = &rule.value;
    anyhow::ensure!(master.all("RRULE").count() == 1, "cannot split a series with multiple repeat rules");
    let prop = master.get("DTSTART").context("missing series start")?;
    let start = when(prop).context("invalid series start")?;
    let zone = start.zone();
    let boundary = Timestamp::from_second(instance).context("invalid split time")?;
    let local = zone.rules().to_datetime(boundary);
    let until = if matches!(start, When::Date(_)) || graph {
        local.date().yesterday().context("invalid split date")?.strftime("%Y%m%d").to_string()
    } else {
        let prev = boundary.checked_sub(SignedDuration::from_secs(1)).context("invalid split time")?;
        if Component::param(prop, "TZID").is_none() && !prop.value.trim().ends_with('Z') { zone.rules().to_datetime(prev).strftime("%Y%m%dT%H%M%S").to_string() }
        else { prev.strftime("%Y%m%dT%H%M%SZ").to_string() }
    };
    let mut successor = if *edit == Repeat::Keep { Repeat::of(Some(rule)) } else { edit.clone() };
    let mut old = format!("{};UNTIL={until}", rule.split(';').filter(|s| !s.to_ascii_uppercase().starts_with("UNTIL=")
        && !s.to_ascii_uppercase().starts_with("COUNT=")).collect::<Vec<_>>().join(";"));
    let parsed = recurrence::Rule::new(rule, start).context("invalid recurrence rule")?;
    let ended = parsed.until.is_some_and(|until| until < boundary);
    if ended { old = rule.clone(); }
    let mut next_slot = SignedDuration::ZERO;
    let total = rule_count(rule);
    let additional = master.all("RDATE").flat_map(stamps).any(|w| key(w) == instance);
    if total.is_some() || additional {
        let before = if total.is_some() {
            let count = parsed.between(start.instant(), boundary, 1_000_001)?.len();
            anyhow::ensure!(count <= 1_000_000, "this series exceeds the split calculation limit");
            count as u32
        } else { 0 };
        let next = parsed.between(boundary, Timestamp::MAX, 1)?.into_iter().next();
        anyhow::ensure!(next.is_some() || total == Some(before) || ended, "could not establish the next regular occurrence");
        if let Some(total) = total {
            let replace_count = |r: &str, n| r.split(';').map(|s| if s.to_ascii_uppercase().starts_with("COUNT=") {
                format!("COUNT={n}")
            } else { s.to_owned() }).collect::<Vec<_>>().join(";");
            if before > 0 { old = replace_count(rule, before); }
            if let Some(r) = successor.rule() && rule_count(&r) == Some(total) {
                successor = if before == total { Repeat::Never } else { Repeat::Custom(replace_count(&r, total - before)) };
            }
        }
        // An extra Tuesday in a Monday series must not turn every future Monday into Tuesday.
        if additional && (*edit == Repeat::Keep || edit.rule().as_deref() == Some(rule)) {
            match next {
                Some(d) => next_slot = local.duration_until(zone.rules().to_datetime(d)),
                None => successor = Repeat::Never,
            }
        }
    }
    Ok(SplitRules { prefix: old, successor, next_slot })
}

/// Keep recurrence dates and detached instances on their side of the original split slot.
fn split_exceptions(root: &mut Component, uid: &str, instance: i64, following: bool) -> Result<()> {
    let keep = |k| (k >= instance) == following;
    let master = master_mut(root, uid).context("no series master")?;
    for p in master.props.iter_mut().filter(|p| matches!(p.name.as_str(), "EXDATE" | "RDATE")) {
        let dates = date_values(p)?;
        p.value = p.value.split(',').zip(dates).filter(|(_, w)| keep(key(*w))).map(|(s, _)| s).collect::<Vec<_>>().join(",");
    }
    master.props.retain(|p| !matches!(p.name.as_str(), "EXDATE" | "RDATE") || !p.value.is_empty());
    for ev in root.children_named("VEVENT").filter(|c| c.text("UID") == uid) {
        if let Some(p) = ev.get("RECURRENCE-ID") { when_of(p).context("invalid occurrence identifier")?; }
    }
    root.children.retain(|c| {
        if c.name != "VEVENT" { return !following || c.name == "VTIMEZONE" }
        if c.text("UID") != uid { return !following }
        c.get("RECURRENCE-ID").and_then(when_of).is_none_or(keep)
    });
    Ok(())
}

fn successor_root(o: &Object, uid: &str, instance: i64, new_uid: &str, e: &Edit, single: bool, next_slot: SignedDuration) -> Result<Component> {
    let mut root = o.ical.clone();
    split_exceptions(&mut root, uid, instance, true)?;
    let master = master_mut(&mut root, uid).context("no event")?;
    let boundary = instance_prop("DTSTART", master, instance)?;
    // A split beyond the last counted slot may still have explicit recurrence dates.
    if !single && e.repeat == Repeat::Never {
        apply(master, e, false, None)?;
        master.remove("RRULE");
    } else {
        apply(master, e, true, None)?;
    }
    let start = master.get("DTSTART").cloned().context("no new start")?;
    if single {
        master.remove("EXDATE");
        master.remove("RDATE");
        root.children.retain(|c| c.name != "VEVENT" || c.get("RECURRENCE-ID").is_none());
    } else {
        for ev in root.children.iter_mut().filter(|c| c.get("RECURRENCE-ID").and_then(when_of) == Some(instance)) {
            apply(ev, e, false, None)?;
        }
        rekey_exceptions(&mut root, uid, &boundary, &start)?;
        if !next_slot.is_zero() {
            let master = master_mut(&mut root, uid).context("no series master")?;
            for p in master.props.iter_mut().filter(|p| matches!(p.name.as_str(), "DTSTART" | "DTEND")) {
                p.value = shift_values(p, next_slot);
            }
        }
    }
    root.remove("METHOD");
    for ev in root.children.iter_mut().filter(|c| c.name == "VEVENT") {
        ev.set_text("UID", new_uid);
        ev.set_raw("SEQUENCE", &[], "0");
    }
    no_scheduling(&mut root);
    Ok(root)
}

fn shortened(acct: &Account, paths: &Paths, o: &Object, uid: &str, instance: i64, rule: &str) -> Result<Component> {
    let mut root = o.ical.clone();
    split_exceptions(&mut root, uid, instance, false)?;
    let m = master_mut(&mut root, uid).context("no event")?;
    m.set_raw("RRULE", &[], rule);
    advance_if_organizer(m, acct, paths)?;
    Ok(root)
}

async fn shorten_series(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, uid: &str, instance: i64, rule: &str) -> Result<()> {
    let root = shortened(acct, paths, o, uid, instance, rule)?;
    if crate::graph_calendar::is_graph(cal) {
        return crate::graph_calendar::set_rule(acct, paths, o, rule, &root, instance).await;
    }
    put_back(acct, paths, cal, o, root).await
}

/// End a series immediately before the selected occurrence.
pub async fn end_series(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence) -> Result<()> {
    anyhow::ensure!(!cal.readonly, "{} is read only", cal.name);
    let instance = occ.instance.context("not part of a series")?;
    let master = o.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none() && e.text("UID") == occ.uid).context("no event")?;
    if master.get("DTSTART").and_then(when_of) == Some(instance) {
        return delete(acct, paths, cal, o).await;
    }
    let rules = split_rules(master, instance, &Repeat::Keep, crate::graph_calendar::is_graph(cal))?;
    shorten_series(acct, paths, cal, o, &occ.uid, instance, &rules.prefix).await
}

/// Compare retry payloads without the timestamps generated by the editor.
fn split_content(mut root: Component) -> String {
    for c in root.children.iter_mut().filter(|c| c.name == "VEVENT") {
        c.remove("DTSTAMP");
        c.remove("LAST-MODIFIED");
    }
    root.to_string()
}

/// Create the successor before truncating the original series.
pub async fn update_following(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence, e: &Edit) -> Result<()> {
    anyhow::ensure!(!cal.readonly, "{} is read only", cal.name);
    let instance = occ.instance.context("not part of a series")?;
    let master = o.ical.children_named("VEVENT").find(|c| c.get("RECURRENCE-ID").is_none() && c.text("UID") == occ.uid).context("no event")?;
    if master.get("DTSTART").and_then(when_of) == Some(instance) {
        return update(acct, paths, cal, o, &occ.uid, e).await;
    }
    let graph = crate::graph_calendar::is_graph(cal);
    let rules = split_rules(master, instance, &e.repeat, graph)?;
    let edit = Edit { repeat: rules.successor, ..e.clone() };
    let uid = crate::store::digest(format!("{}\0{}\0{instance}", o.url, occ.uid).as_bytes());
    let root = successor_root(o, &occ.uid, instance, &uid, &edit, e.repeat == Repeat::Never, rules.next_slot)?;
    if cal.is_local() {
        let prefix = shortened(acct, paths, o, &occ.uid, instance, &rules.prefix)?;
        return local_pim::split_series(paths, cal, o, &prefix, &root);
    }
    if acct.jmap_calendars() {
        crate::jmap_calendar::create_successor(acct, paths, cal, o, &root).await?;
    } else if graph {
        crate::graph_calendar::create_successor(acct, paths, cal, o, &edit, &root, instance).await?;
    } else {
        let c = client(acct, paths).await?;
        let url = c.new_url(Kind::Calendars, &cal.url, &uid)?;
        let data = root.to_string();
        match c.put(Kind::Calendars, &url, &data, None).await {
            Ok(etag) => store_after_put(&c, paths, cal, &url, etag, &data).await?,
            Err(error) => {
                // The server may already have accepted a previous attempt.
                let saved = c.fetch(Kind::Calendars, &cal.url, std::slice::from_ref(&url)).await.unwrap_or_default();
                let Some(item) = saved.iter().find(|item| item.url == url && parse_ical(&item.data).is_some_and(|r| split_content(r) == split_content(root.clone()))) else {
                    return Err(error.context("could not confirm creation of the successor series"));
                };
                Store::open(paths)?.put_event(cal.id, &url, &item.etag, &item.data)?;
            }
        }
    }
    shorten_series(acct, paths, cal, o, &occ.uid, instance, &rules.prefix).await
        .context("the successor was saved, but shortening the original series did not finish")
}

/// Shift the master, detached occurrences and excluded dates together.
pub async fn shift_series(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, uid: &str, delta: SignedDuration, new_len: Option<SignedDuration>) -> Result<()> {
    if crate::graph_calendar::is_graph(cal) {
        let first = series_master(o, uid, Tz::UTC).context("no event")?;
        let tz = first.tzid.clone().unwrap_or_else(|| "UTC".into());
        let tzv = zone(&tz);
        let old_start = first.start.in_zone(tzv).datetime();
        let old_end = first.end.in_zone(tzv).datetime();
        let start = old_start + delta;
        let end = start + new_len.unwrap_or(old_end.duration_since(old_start));
        let end = if first.all_day { end - SignedDuration::from_hours(24) } else { end };
        let e = Edit { summary: first.summary, location: first.location, description: first.description, all_day: first.all_day, start, end, repeat: Repeat::Keep, tz: Some(tz), ..Default::default() };
        return crate::graph_calendar::update(acct, paths, o, &e).await;
    }
    let mut root = o.ical.clone();
    let m = master_mut(&mut root, uid).context("no event")?;
    let previous = m.get("DTSTART").cloned().context("no start")?;
    for p in m.props.iter_mut().filter(|p| matches!(p.name.as_str(), "DTSTART" | "DTEND")) {
        p.value = shift_values(p, delta);
    }
    let start = m.get("DTSTART").cloned().context("no start")?;
    if let Some(len) = new_len {
        let mut end = start.clone();
        end.name = "DTEND".into();
        end.value = shift_values(&start, len);
        m.remove("DURATION");
        m.remove("DTEND");
        m.props.push(end);
    }
    rekey_exceptions(&mut root, uid, &previous, &start)?;
    for c in root.children.iter_mut().filter(|c| c.name == "VEVENT" && c.text("UID") == uid) {
        advance_if_organizer(c, acct, paths)?;
        c.set_raw("DTSTAMP", &[], &stamp_now());
    }
    put_back(acct, paths, cal, o, root).await
}

/// Apply the offset in each property's original time zone.
fn shift_values(p: &Prop, delta: SignedDuration) -> String {
    let tz = Component::param(p, "TZID").map(zone).unwrap_or(Tz::LOCAL);
    p.value
        .split(',')
        .map(|v| {
            let v = v.trim();
            let shifted = parse_stamp(v, tz).and_then(|w| match w {
                When::Date(d) => Some(d.checked_add(SignedDuration::from_hours(delta.as_hours() / 24 * 24)).ok()?.strftime("%Y%m%d").to_string()),
                When::At(_, z) => {
                    // Shift wall time so the new local hour survives DST changes.
                    let local = w.local(z).checked_add(delta).ok()?;
                    Some(local.strftime(if v.ends_with('Z') { "%Y%m%dT%H%M%SZ" } else { "%Y%m%dT%H%M%S" }).to_string())
                }
            });
            shifted.unwrap_or_else(|| v.to_owned())
        })
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) async fn store_after_put(c: &Client, paths: &Paths, cal: &Calendar, url: &str, etag: Option<String>, data: &str) -> Result<()> {
    let store = Store::open(paths)?;
    match etag {
        Some(t) => store.put_event(cal.id, url, &t, data),
        None => {
            for item in c.fetch(Kind::Calendars, &cal.url, &[url.to_string()]).await? {
                store.put_event(cal.id, &item.url, &item.etag, &item.data)?;
            }
            Ok(())
        }
    }
}

/// Delete the entire series, including exceptions.
pub async fn delete(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
    if cal.readonly {
        bail!("{} is read only", cal.name);
    }
    if cal.is_local() { return local_pim::delete_event(paths, cal, o); }
    if crate::graph_calendar::is_graph(cal) {
        return crate::graph_calendar::delete(acct, paths, o).await;
    }
    if acct.jmap_calendars() {
        return crate::jmap_calendar::delete(acct, paths, cal, o).await;
    }
    let c = client(acct, paths).await?;
    c.delete(&o.url, Some(&o.etag)).await?;
    Store::open(paths)?.delete_event(o.calendar, &o.url)?;
    Ok(())
}

/// Add an EXDATE for the selected slot.
pub async fn delete_one(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence) -> Result<()> {
    if crate::graph_calendar::is_graph(cal) {
        if cal.readonly {
            bail!("{} is read only", cal.name);
        }
        return crate::graph_calendar::delete_one(acct, paths, o, occ).await;
    }
    let instance = occ.instance.context("not part of a series")?;
    let mut root = o.ical.clone();
    let m = master_mut(&mut root, &occ.uid).context("no event in this object")?;
    let ex = instance_prop("EXDATE", m, instance)?;
    m.props.push(ex);
    advance_if_organizer(m, acct, paths)?;
    // Carry the edited occurrence into the destination series.
    root.children.retain(|c| !(c.name == "VEVENT" && c.text("UID") == occ.uid && c.get("RECURRENCE-ID").and_then(when).is_some_and(|w| key(w) == instance)));
    put_back(acct, paths, cal, o, root).await
}


#[derive(Clone, Debug)]
pub struct Task {
    pub calendar: i64,
    pub url: String,
    pub uid: String,
    pub summary: String,
    pub description: String,
    /// The due date (and time, if it has one), in local time.
    pub due: Option<CalendarTime>,
    pub due_has_time: bool,
    pub done: bool,
    /// 1 (high) … 9 (low); 0 none.
    pub priority: u8,
}

/// List incomplete tasks by due date before completed tasks.
pub fn tasks(objects: &[Object]) -> Vec<Task> {
    let mut out: Vec<Task> = vec![];
    for o in objects {
        for t in o.ical.children_named("VTODO") {
            let due = t.get("DUE").and_then(when);
            out.push(Task {
                calendar: o.calendar,
                url: o.url.clone(),
                uid: t.text("UID"),
                summary: Some(t.text("SUMMARY")).filter(|x| !x.trim().is_empty()).unwrap_or_else(|| "(no title)".into()),
                description: t.text("DESCRIPTION"),
                due: due.map(|w| in_tz(w, Tz::LOCAL)),
                due_has_time: matches!(due, Some(When::At(..))),
                done: t.text("STATUS").eq_ignore_ascii_case("COMPLETED") || t.get("COMPLETED").is_some(),
                priority: t.text("PRIORITY").parse().unwrap_or(0),
            });
        }
    }
    out.sort_by_key(|t| (t.done, t.due.map(|d| d.instant.as_second()).unwrap_or(i64::MAX), t.summary.to_lowercase()));
    out
}

pub async fn create_task(acct: &Account, paths: &Paths, cal: &Calendar, summary: &str, due: Option<Date>) -> Result<String> {
    if cal.readonly {
        bail!("{} is read only", cal.name);
    }
    if crate::graph_calendar::is_graph(cal) {
        bail!("Microsoft 365 keeps tasks in Microsoft To Do, which thurn doesn't reach yet");
    }
    let uid = crate::addressbook::new_uid();
    let mut t = Component::new("VTODO");
    t.set_text("UID", &uid);
    t.set_text("SUMMARY", summary.trim());
    t.set_raw("DTSTAMP", &[], &stamp_now());
    t.set_raw("CREATED", &[], &stamp_now());
    t.set_raw("STATUS", &[], "NEEDS-ACTION");
    if let Some(d) = due {
        t.set_raw("DUE", &[("VALUE", "DATE")], &d.strftime("%Y%m%d").to_string());
    }
    let mut root = Component::new("VCALENDAR");
    root.set_raw("VERSION", &[], "2.0");
    root.set_raw("PRODID", &[], "-//thurn//calendar//EN");
    root.children.push(t);
    if cal.is_local() { return local_pim::save_event(paths, cal, None, &root); }
    let c = client(acct, paths).await?;
    let url = c.new_url(Kind::Calendars, &cal.url, &uid)?;
    let data = root.to_string();
    let etag = c.put(Kind::Calendars, &url, &data, None).await?;
    store_after_put(&c, paths, cal, &url, etag, &data).await?;
    Ok(url)
}

pub async fn set_task_done(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, uid: &str, done: bool) -> Result<()> {
    let mut root = o.ical.clone();
    let t = root.children.iter_mut().find(|c| c.name == "VTODO" && c.text("UID") == uid).context("no such task")?;
    if done {
        t.set_raw("STATUS", &[], "COMPLETED");
        t.set_raw("COMPLETED", &[], &stamp_now());
        t.set_raw("PERCENT-COMPLETE", &[], "100");
    } else {
        t.set_raw("STATUS", &[], "NEEDS-ACTION");
        t.remove("COMPLETED");
        t.remove("PERCENT-COMPLETE");
    }
    t.set_raw("DTSTAMP", &[], &stamp_now());
    t.set_raw("LAST-MODIFIED", &[], &stamp_now());
    put_back(acct, paths, cal, o, root).await
}

/// Import events from an .ics file, updating existing copies. Return the number imported.
pub async fn import_ics(cfg: &Config, paths: &Paths, cal: &Calendar, text: &str) -> Result<usize> {
    if cal.readonly {
        bail!("{} is read only", cal.name);
    }
    let acct = cfg.pim_account(&cal.account)?;
    let mut root = parse_ical(text).context("that isn't an iCalendar file")?;
    if cal.is_local() { return local_pim::import_calendar(paths, cal, root); }
    let mut n = 0;
    for uid in import_uids(&mut root) {
        let mut one = Component::new("VCALENDAR");
        one.set_raw("VERSION", &[], "2.0");
        one.set_raw("PRODID", &[], "-//thurn//calendar//EN");
        one.children.extend(root.children_named("VTIMEZONE").cloned());
        one.children.extend(root.children_named("VEVENT").filter(|e| e.text("UID") == uid).cloned());
        no_scheduling(&mut one);
        let store = Store::open(paths)?;
        let matches = store.calendar_matches(cal.id, &Lookup::Uid(&uid))?;
        let mut existing = matches.iter();
        if let Some(o) = existing.next() {
            anyhow::ensure!(existing.next().is_none(), "Multiple events share this UID in the selected calendar");
            anyhow::ensure!(!(crate::graph_calendar::is_graph(cal) && crate::graph_calendar::exchange_meeting(o)),
                "This meeting is already managed by Microsoft 365");
            put_back(&acct, paths, cal, o, one).await?;
        } else if acct.jmap_calendars() {
            crate::jmap_calendar::put(&acct, paths, cal, &one, None, None).await?;
        } else if crate::graph_calendar::is_graph(cal) {
            crate::graph_calendar::put_ical(&acct, paths, cal, &one, None).await?;
        } else {
            let c = client(&acct, paths).await?;
            let url = c.new_url(Kind::Calendars, &cal.url, &uid)?;
            let data = one.to_string();
            let etag = c.put(Kind::Calendars, &url, &data, None).await?;
            store_after_put(&c, paths, cal, &url, etag, &data).await?;
        }
        n += 1;
    }
    Ok(n)
}

fn import_uids(root: &mut Component) -> Vec<String> {
    let mut uids = Vec::new();
    for event in root.children.iter_mut().filter(|c| c.name == "VEVENT") {
        let mut uid = event.text("UID");
        if uid.is_empty() {
            uid = crate::addressbook::new_uid();
            event.set_text("UID", &uid);
        }
        if !uids.contains(&uid) {
            uids.push(uid);
        }
    }
    uids
}

/// A calendar as one .ics text (its events and the time zones they use).
pub fn export_ics(store: &Store, cal: &Calendar) -> Result<String> {
    let mut out = Component::new("VCALENDAR");
    out.set_raw("VERSION", &[], "2.0");
    out.set_raw("PRODID", &[], "-//thurn//calendar//EN");
    out.set_text("X-WR-CALNAME", &cal.name);
    let mut zones: Vec<String> = vec![];
    for o in objects_in(store, Some(cal.id))? {
        for z in o.ical.children_named("VTIMEZONE") {
            let id = z.text("TZID");
            if !zones.contains(&id) {
                zones.push(id);
                out.children.push(z.clone());
            }
        }
        for e in o.ical.children.iter().filter(|c| matches!(c.name.as_str(), "VEVENT" | "VTODO")) {
            let mut e = e.clone();
            e.props.retain(|p| !p.name.starts_with("X-THURN-"));
            out.children.push(e);
        }
    }
    Ok(out.to_string())
}

/// The first day of the week holding `d` (Monday).
pub fn week_start(d: Date) -> Date {
    d - d.weekday().to_monday_zero_offset().days()
}

/// The settings to use for an account's calendars.
pub fn settings(acct: &Account) -> Option<&Dav> {
    acct.cal.as_ref()
}

pub const DAY_CODES: [(&str, &str); 7] = [("MO", "Mon"), ("TU", "Tue"), ("WE", "Wed"), ("TH", "Thu"), ("FR", "Fri"), ("SA", "Sat"), ("SU", "Sun")];
pub const NTH: [(i32, &str); 5] = [(1, "first"), (2, "second"), (3, "third"), (4, "fourth"), (-1, "last")];

/// A repeat rule in words: "Every 2 weeks on Mon, Wed, 10 times".
pub fn describe_rule(rule: &str) -> String {
    let mut freq = "";
    let (mut interval, mut count, mut until, mut byday, mut bymonthday) = (1, None, None, String::new(), None);
    for kv in rule.split(';') {
        let Some((k, v)) = kv.split_once('=') else { continue };
        match k.to_ascii_uppercase().as_str() {
            "FREQ" => freq = match v.to_ascii_uppercase().as_str() {
                "DAILY" => "day",
                "WEEKLY" => "week",
                "MONTHLY" => "month",
                "YEARLY" => "year",
                _ => "time",
            },
            "INTERVAL" => interval = v.parse().unwrap_or(1),
            "COUNT" => count = v.parse::<i64>().ok(),
            "UNTIL" => until = v.get(..8).and_then(|s| Date::strptime("%Y%m%d", s).ok()),
            "BYDAY" => byday = v.to_string(),
            "BYMONTHDAY" => bymonthday = v.parse::<i64>().ok(),
            _ => {}
        }
    }
    let mut out = if interval == 1 { format!("Every {freq}") } else { format!("Every {interval} {freq}s") };
    if !byday.is_empty() {
        let days: Vec<String> = byday
            .split(',')
            .map(|d| {
                let Some((ordinal, code)) = d.split_at_checked(d.len().saturating_sub(2)) else { return d.to_string() };
                let name = DAY_CODES.iter().find(|(c, _)| *c == code).map(|(_, n)| *n).unwrap_or(code);
                match ordinal.parse::<i32>().ok().and_then(|n| NTH.iter().find(|(x, _)| *x == n)) {
                    Some((_, nth)) => format!("the {nth} {name}"),
                    None => name.to_string(),
                }
            })
            .collect();
        out += &format!(" on {}", days.join(", "));
    }
    if let Some(d) = bymonthday {
        out += &format!(" on day {d}");
    }
    if let Some(n) = count {
        out += &format!(", {n} times");
    }
    if let Some(u) = until {
        out += &format!(", until {}", u.strftime("%-d %b %Y"));
    }
    out
}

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

//! Cache Microsoft Graph events as iCalendar objects, including modified and deleted
//! occurrences. Send edits through Graph. Exchange handles meeting responses for the
//! Microsoft 365 address. Store invitations to other identities as appointments without
//! server attendees, retaining invitation data in a private property so thurn can reply
//! from the correct address.

use crate::Paths;
use crate::calendar::{self, Calendar, Edit, Object, Occurrence, Repeat, Tz};
use crate::config::{Account, Auth, Config, Provider};
use crate::graph::client::{Graph, base};
use crate::store::Store;
use anyhow::{Context, Result, bail};
use jiff::{SignedDuration, Timestamp, civil::{Date, DateTime, Time}};
use thurn_dav::ical::Component;
use thurn_dav::vcard::{Prop, escape};
use crate::graph::client::Operation;
use serde_json::{Value, json};

/// Exchange extended property holding the original imported invitation.
const EXT: &str = "String {00020329-0000-0000-C000-000000000046} Name thurn-ical";
/// The Graph id of the event an object came from.
pub const X_GRAPH_ID: &str = "X-THURN-GRAPH-ID";

pub(crate) const ATTACHMENT_DATA: &str = "X-THURN-EXCHANGE-ATTACHMENTS";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct EventAttachment {
    pub id: String,
    pub name: String,
    #[serde(rename = "@odata.type", default)]
    pub kind: String,
    #[serde(rename = "contentType")]
    pub content_type: Option<String>,
    pub size: Option<u64>,
}

impl EventAttachment {
    pub fn is_file(&self) -> bool { self.kind == "#microsoft.graph.fileAttachment" }

    pub fn filename(&self) -> String {
        crate::attachments::display_name(&self.name, self.content_type.as_deref().unwrap_or(""))
    }
}

fn attachment_url(event: &str, file: Option<&str>) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(&base())?;
    let valid = |id: &str| !matches!(id, "" | "." | "..");
    anyhow::ensure!(valid(event) && file.is_none_or(valid), "Invalid Exchange attachment identifier");
    {
        let mut parts = url.path_segments_mut().map_err(|_| anyhow::anyhow!("Invalid Graph base URL"))?;
        parts.pop_if_empty().extend(["me", "events", event, "attachments"]);
        if let Some(file) = file { parts.extend([file, "$value"]); }
    }
    if file.is_none() {
        url.query_pairs_mut().append_pair("$select", "id,name,contentType,size");
    }
    Ok(url)
}

async fn list_attachments(g: &Graph, event: &str) -> Result<Vec<EventAttachment>> {
    all(g, attachment_url(event, None)?.into()).await?.into_iter()
        .map(|v| serde_json::from_value(v).context("Invalid Exchange attachment metadata")).collect()
}

pub async fn event_attachments(acct: &Account, paths: &Paths, event: &str) -> Result<Vec<EventAttachment>> {
    anyhow::ensure!(uses_graph(acct), "Microsoft 365 calendar access is disabled");
    list_attachments(&graph(acct, paths).await?, event).await
}

/// Stage the download privately. Only expose the finished file after the configured scan.
pub async fn fetch_file(acct: &Account, cfg: &Config, paths: &Paths, event: &str, attachment: &EventAttachment, destination: Option<&std::path::Path>, confirmed_unscanned: bool) -> Result<Option<&'static str>> {
    anyhow::ensure!(uses_graph(acct) && attachment.is_file(), "This is not a downloadable Exchange file");
    let tmp = paths.tmp();
    std::fs::create_dir_all(&tmp)?;
    let dir = crate::platform::permissions::temp_dir(&tmp, "exchange-")?;
    let name = attachment.filename();
    let path = dir.path().join(&name);
    let mut file = tokio::fs::File::create_new(&path).await?;
    graph(acct, paths).await?.download(attachment_url(event, Some(&attachment.id))?.as_str(), &mut file).await?;
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    drop(file);
    let (cfg, paths, attachment, destination) = (cfg.clone(), paths.clone(), attachment.clone(), destination.map(|d| d.to_owned()));
    tokio::task::spawn_blocking(move || {
        crate::filters::Filters::check_download(&cfg, &paths, &path, confirmed_unscanned)?;
        let _ = crate::platform::quarantine::mark_from_mail(&path);
        if let Some(dest) = destination.as_deref() {
            let mut output = tempfile::NamedTempFile::new_in(dest.parent().context("No destination directory")?)?;
            std::io::copy(&mut std::fs::File::open(&path)?, &mut output)?;
            output.persist(dest)?;
            Ok(crate::platform::quarantine::mark_from_mail(dest))
        } else {
            open_downloaded(&attachment, &path, crate::attachments::open_path)?;
            let _ = dir.keep(); // The desktop application may open the file after we return.
            Ok(None)
        }
    }).await?
}

fn open_downloaded(file: &EventAttachment, path: &std::path::Path, launch: impl FnOnce(&std::path::Path) -> Result<()>) -> Result<()> {
    crate::attachments::executable::check(&file.name, &file.filename(), file.content_type.as_deref().unwrap_or(""),
        crate::platform::permissions::open_regular(path)?)?;
    launch(path)
}

#[test]
fn exchange_attachment_handoff() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut calls = 0;
    for (name, data, allowed) in [("a.command","x",false),("x.pdf","MZ",false),("p.png","image",true),("y.pdf","%PDF",true)] {
        let file = EventAttachment { name: name.into(), id: "test".into(), kind: String::new(), content_type: None, size: None };
        let path = dir.path().join(name);
        std::fs::write(&path, data)?;
        assert_eq!(open_downloaded(&file, &path, |_| { calls += 1; Ok(()) }).is_ok(), allowed);
    }
    assert_eq!(calls,2);
    Ok(())
}

/// Microsoft 365 calendars come from Graph (unless a CalDAV server is set).
pub fn uses_graph(acct: &Account) -> bool {
    matches!(acct.auth, Auth::Oauth2 { provider: Provider::Microsoft, .. }) && acct.cal.as_ref().is_some_and(|d| d.url.is_none() && d.enabled != Some(false))
}

pub fn is_graph(cal: &Calendar) -> bool {
    cal.url.starts_with(&base())
}

pub(crate) async fn graph(acct: &Account, paths: &Paths) -> Result<Graph> {
    Graph::new(crate::oauth::graph_token(acct, paths).await?)
}

/// Reject partial listings so sync never reconciles against missing pages.
async fn all(g: &Graph, first: String) -> Result<Vec<Value>> {
    g.pages(first).await
}

/// Match the Graph owner against the login or an exact identity address. Wildcards cannot
/// establish ownership.
fn owns(user: &str, identities: &[&str], owner: &str) -> bool {
    user.eq_ignore_ascii_case(owner) || identities.iter().any(|a| !a.contains('*') && a.trim().eq_ignore_ascii_case(owner.trim()))
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}


/// "2026-12-10T22:00:00.0000000" → naive.
fn naive(dt: &str) -> Option<DateTime> {
    let d = dt.split('.').next()?.trim_end_matches('Z');
    DateTime::strptime("%Y-%m-%dT%H:%M:%S", d).ok()
}

/// Restore the organizer's original zone when converting Graph timestamps so recurrences retain
/// their local time across DST.
fn time_prop(name: &str, t: &Value, all_day: bool, original: &str) -> Option<Prop> {
    let n = naive(s(t, "dateTime"))?;
    if all_day {
        let mut p = Prop::new(name, &n.date().strftime("%Y%m%d").to_string());
        p.params.push(("VALUE".into(), "DATE".into()));
        return Some(p);
    }
    let zone = s(t, "timeZone");
    let z = calendar::zone(zone);
    if zone.eq_ignore_ascii_case("UTC") || z.is_local() {
        let o = calendar::zone(original);
        if zone.eq_ignore_ascii_case("UTC") && !original.is_empty() && !original.eq_ignore_ascii_case("UTC") && !o.is_local() {
            let local = o.rules().to_datetime(Tz::UTC.resolve(n)?);
            let mut p = Prop::new(name, &local.strftime("%Y%m%dT%H%M%S").to_string());
            p.params.push(("TZID".into(), o.name().to_string()));
            return Some(p);
        }
        return Some(Prop::new(name, &format!("{}Z", n.strftime("%Y%m%dT%H%M%S"))));
    }
    let mut p = Prop::new(name, &n.strftime("%Y%m%dT%H%M%S").to_string());
    p.params.push(("TZID".into(), z.name().to_string()));
    Some(p)
}

const DAYS: [(&str, &str); 7] = [("monday", "MO"), ("tuesday", "TU"), ("wednesday", "WE"), ("thursday", "TH"), ("friday", "FR"), ("saturday", "SA"), ("sunday", "SU")];
const INDEX: [(&str, i32); 5] = [("first", 1), ("second", 2), ("third", 3), ("fourth", 4), ("last", -1)];

/// A Graph recurrence as an RRULE value.
pub(crate) fn rrule_of(r: &Value) -> Option<String> {
    rrule_in(r, Some(Tz::UTC))
}

fn rrule_in(r: &Value, zone: Option<Tz>) -> Option<String> {
    let p = &r["pattern"];
    let range = &r["range"];
    let interval = p["interval"].as_i64().unwrap_or(1).max(1);
    let days: Vec<&str> = p["daysOfWeek"].as_array().into_iter().flatten().filter_map(|d| d.as_str()).filter_map(|d| DAYS.iter().find(|(n, _)| n.eq_ignore_ascii_case(d)).map(|(_, c)| *c)).collect();
    let index = INDEX.iter().find(|(n, _)| n.eq_ignore_ascii_case(s(p, "index"))).map(|(_, i)| *i).unwrap_or(1);
    let mut parts = match s(p, "type") {
        "daily" => vec!["FREQ=DAILY".to_string()],
        "weekly" => {
            let mut v = vec!["FREQ=WEEKLY".to_string()];
            if !days.is_empty() {
                v.push(format!("BYDAY={}", days.join(",")));
            }
            // Graph defaults to Sunday, whereas an omitted iCalendar WKST means Monday.
            let first = p["firstDayOfWeek"].as_str().unwrap_or("sunday");
            let (_, code) = DAYS.iter().find(|(name, _)| name.eq_ignore_ascii_case(first))?;
            if *code != "MO" {
                v.push(format!("WKST={code}"));
            }
            v
        }
        "absoluteMonthly" => vec!["FREQ=MONTHLY".into(), format!("BYMONTHDAY={}", p["dayOfMonth"].as_i64().unwrap_or(1))],
        "relativeMonthly" => vec!["FREQ=MONTHLY".into(), format!("BYDAY={}", days.iter().map(|d| format!("{index}{d}")).collect::<Vec<_>>().join(","))],
        "absoluteYearly" => vec!["FREQ=YEARLY".into(), format!("BYMONTH={}", p["month"].as_i64().unwrap_or(1)), format!("BYMONTHDAY={}", p["dayOfMonth"].as_i64().unwrap_or(1))],
        "relativeYearly" => vec!["FREQ=YEARLY".into(), format!("BYMONTH={}", p["month"].as_i64().unwrap_or(1)), format!("BYDAY={}", days.iter().map(|d| format!("{index}{d}")).collect::<Vec<_>>().join(","))],
        _ => return None,
    };
    if interval > 1 {
        parts.push(format!("INTERVAL={interval}"));
    }
    match s(range, "type") {
        "numbered" => parts.push(format!("COUNT={}", range["numberOfOccurrences"].as_i64().unwrap_or(1))),
        "endDate" => {
            let d = Date::strptime("%Y-%m-%d", s(range, "endDate")).ok()?;
            // Graph's last date is inclusive in the series zone.
            let until = match zone {
                Some(z) => z.resolve(d.at(23, 59, 59, 0))?.strftime("%Y%m%dT%H%M%SZ").to_string(),
                None => d.strftime("%Y%m%d").to_string(),
            };
            parts.push(format!("UNTIL={until}"));
        }
        _ => {}
    }
    Some(parts.join(";"))
}

/// An RRULE (the simple kinds) as a Graph recurrence, starting on `start`.
pub(crate) fn recurrence_of(rrule: &str, start: Date) -> Option<Value> {
    recurrence_in(rrule, start.to_datetime(Time::MIN), Tz::UTC)
}

fn recurrence_in(rrule: &str, local_start: DateTime, zone: Tz) -> Option<Value> {
    let start = local_start.date();
    let rule = thurn_dav::ical::RRule::parse(rrule)?;
    let freq = rule.get("FREQ")?.to_ascii_uppercase();
    let interval = rule.interval().unwrap_or(1);
    let count = rule.count();
    let mut until = None;
    let mut month = None;
    let mut day = None;
    let mut byday = None;
    let mut first = "monday";
    let day_name = |c: &str| DAYS.iter().find(|(_, code)| code.eq_ignore_ascii_case(c)).map(|(n, _)| *n);
    for (k, v) in rule.fields() {
        match k.to_ascii_uppercase().as_str() {
            "FREQ" | "INTERVAL" | "COUNT" => {}
            "UNTIL" if count.is_none() => {
                let end = match v.len() {
                    8 => Date::strptime("%Y%m%d", v).ok()?.at(23, 59, 59, 0),
                    15 => DateTime::strptime("%Y%m%dT%H%M%S", v).ok()?,
                    16 => {
                        let utc = DateTime::strptime("%Y%m%dT%H%M%SZ", v).ok()?;
                        zone.display(Tz::UTC.resolve(utc)?).datetime()
                    }
                    _ => return None,
                };
                // A cutoff before the meeting time excludes that day's slot.
                let last = if end.time() < local_start.time() { end.date().yesterday().ok()? } else { end.date() };
                if last < start { return None; }
                until = Some(last);
            }
            "WKST" => first = day_name(v)?,
            "BYDAY" if freq != "DAILY" => byday = Some(v),
            "BYMONTHDAY" if freq == "MONTHLY" || freq == "YEARLY" => {
                day = Some(v.parse::<i8>().ok().filter(|n| (1..=31).contains(n))?);
            }
            "BYMONTH" if freq == "YEARLY" => {
                month = Some(v.parse::<i8>().ok().filter(|n| (1..=12).contains(n))?);
            }
            _ => return None,
        }
    }
    let pattern = match freq.as_str() {
        "DAILY" => json!({"type": "daily", "interval": interval}),
        "WEEKLY" => {
            let days = match byday {
                Some(list) => list.split(',').map(day_name).collect::<Option<Vec<_>>>()?,
                None => vec![DAYS[start.weekday().to_monday_zero_offset() as usize].0],
            };
            json!({"type": "weekly", "interval": interval, "daysOfWeek": days, "firstDayOfWeek": first})
        }
        "MONTHLY" | "YEARLY" => {
            let yearly = freq == "YEARLY";
            // Without BYMONTH, yearly day selectors apply across the whole year.
            if yearly && month.is_none() && (byday.is_some() || day.is_some()) {
                return None;
            }
            let mut p = json!({"interval": interval});
            if yearly { p["month"] = json!(month.unwrap_or(start.month())); }
            if let Some(value) = byday {
                // Graph can express a single ordinal, not every Monday or a
                // union of independently numbered weekdays.
                if day.is_some() { return None; }
                let (ordinal, code) = value.split_at_checked(value.len().checked_sub(2)?)?;
                let ordinal = ordinal.parse::<i32>().ok()?;
                let (index, _) = INDEX.iter().find(|(_, n)| *n == ordinal)?;
                p["type"] = json!(if yearly { "relativeYearly" } else { "relativeMonthly" });
                p["daysOfWeek"] = json!([day_name(code)?]);
                p["index"] = json!(index);
            } else {
                p["type"] = json!(if yearly { "absoluteYearly" } else { "absoluteMonthly" });
                p["dayOfMonth"] = json!(day.unwrap_or(start.day()));
            }
            p
        }
        _ => return None,
    };
    let range = match (count, until) {
        (Some(n), _) => json!({"type": "numbered", "startDate": start.to_string(), "numberOfOccurrences": n}),
        (_, Some(u)) => json!({"type": "endDate", "startDate": start.to_string(), "endDate": u.to_string()}),
        _ => json!({"type": "noEnd", "startDate": start.to_string()}),
    };
    Some(json!({"pattern": pattern, "range": range}))
}

fn partstat(response: &str) -> &'static str {
    match response {
        "accepted" | "organizer" => "ACCEPTED",
        "tentativelyAccepted" => "TENTATIVE",
        "declined" => "DECLINED",
        _ => "NEEDS-ACTION",
    }
}

fn person(name: &str, who: &Value) -> Prop {
    let mut p = Prop::new(name, &format!("mailto:{}", s(&who["emailAddress"], "address")));
    let cn = s(&who["emailAddress"], "name");
    if !cn.is_empty() && !cn.contains('@') {
        p.set_display_name(cn);
    }
    p
}

/// A Graph event as a VEVENT.
pub fn to_vevent(e: &Value) -> Component {
    let mut v = Component::new("VEVENT");
    let uid = Some(s(e, "iCalUId")).filter(|u| !u.is_empty()).unwrap_or(s(e, "id"));
    v.set_text("UID", uid);
    v.set_raw(X_GRAPH_ID, &[], &escape(s(e, "id")));
    let all_day = e["isAllDay"].as_bool().unwrap_or(false);
    if let Some(p) = time_prop("DTSTART", &e["start"], all_day, s(e, "originalStartTimeZone")) {
        v.props.push(p);
    }
    if let Some(p) = time_prop("DTEND", &e["end"], all_day, s(e, "originalEndTimeZone")) {
        v.props.push(p);
    }
    v.set_text("SUMMARY", s(e, "subject"));
    v.set_text("LOCATION", s(&e["location"], "displayName"));
    let body = &e["body"];
    let text = if s(body, "contentType").eq_ignore_ascii_case("html") {
        let rendered = thurn_render::html_to_text(s(body, "content"), 100);
        let labels: Vec<_> = rendered.links.iter().map(|l| &l.text).collect();
        if !labels.is_empty() {
            v.set_text("X-THURN-LINK-LABELS", &json!(labels).to_string());
        }
        let links = rendered.links.iter().map(|l| format!("[{}] {}", l.n, l.url)).collect::<Vec<_>>();
        v.set_text("X-THURN-BODY-LINKS", &links.join("\n"));
        rendered.plain_text()
    } else {
        s(body, "content").to_string()
    };
    let text = if text.trim().is_empty() { s(e, "bodyPreview").to_string() } else { text };
    v.set_text("DESCRIPTION", text.trim());
    let meeting = &e["onlineMeeting"];
    let join = meeting["joinUrl"].as_str().filter(|u| !u.is_empty()).unwrap_or(s(e, "onlineMeetingUrl"));
    v.set_text("CONFERENCE", join);
    let mut dial = Vec::new();
    for (key, label) in [("conferenceId", "Conference ID"), ("quickDial", "Quick dial"), ("tollNumber", "Dial-in")] {
        if let Some(value) = meeting[key].as_str().filter(|v| !v.is_empty()) {
            dial.push(format!("{label}: {value}"));
        }
    }
    for phone in meeting["phones"].as_array().into_iter().flatten().filter_map(|p| p["number"].as_str())
        .chain(meeting["tollFreeNumbers"].as_array().into_iter().flatten().filter_map(Value::as_str)) {
        let line = format!("Dial-in: {phone}");
        if !dial.contains(&line) { dial.push(line); }
    }
    v.set_text("X-THURN-DIAL-IN", &dial.join("\n"));
    if e["hasAttachments"] == true {
        if let Ok(files) = serde_json::from_value::<Vec<EventAttachment>>(e["attachments"].clone()) {
            v.set_text(ATTACHMENT_DATA, &json!(files).to_string());
        }
        let names = e["attachments"].as_array().into_iter().flatten().filter_map(|a| a["name"].as_str()).filter(|name| !name.trim().is_empty()).collect::<Vec<_>>();
        v.set_text("X-THURN-EXCHANGE-FILES", &if names.is_empty() { "Attachments on Exchange".into() } else { names.join("\n") });
        v.set_text("X-THURN-OUTLOOK-URL", s(e,"webLink"));
    }
    let zone = (!all_day).then(|| v.get("DTSTART").and_then(|p| p.param("TZID")).map(calendar::zone).unwrap_or(Tz::UTC));
    if let Some(r) = e.get("recurrence").filter(|r| !r.is_null()).and_then(|r| rrule_in(r, zone)) {
        v.set_raw("RRULE", &[], &r);
    }
    if e["isCancelled"].as_bool() == Some(true) {
        v.set_raw("STATUS", &[], "CANCELLED");
    }
    if s(e, "showAs") == "free" {
        v.set_raw("TRANSP", &[], "TRANSPARENT");
    }
    if matches!(s(e, "sensitivity"), "private" | "confidential") {
        v.set_raw("CLASS", &[], "PRIVATE");
    }
    if e["isReminderOn"].as_bool() == Some(true) {
        let m = e["reminderMinutesBeforeStart"].as_i64().unwrap_or(15);
        let mut a = Component::new("VALARM");
        a.set_raw("ACTION", &[], "DISPLAY");
        a.set_raw("TRIGGER", &[], &if m == 0 { "PT0S".to_string() } else { format!("-PT{m}M") });
        v.children.push(a);
    }
    let attendees = e["attendees"].as_array().cloned().unwrap_or_default();
    if !attendees.is_empty() || e["isOrganizer"].as_bool() == Some(false) {
        v.props.push(person("ORGANIZER", &e["organizer"]));
        for a in &attendees {
            let mut p = person("ATTENDEE", a);
            p.params.push(("PARTSTAT".into(), partstat(s(&a["status"], "response")).into()));
            v.props.push(p);
        }
    }
    if let Some(stored) = invitation_data(e)
        && let Some(master) = stored.master(None) {
        copy_invitation_fields(&mut v, master);
    }
    v
}

fn invitation_data(event: &Value) -> Option<Component> {
    let prop = event["singleValueExtendedProperties"].as_array()?.iter().find(|p| s(p, "id").eq_ignore_ascii_case(EXT))?;
    calendar::parse_ical(s(prop, "value"))
}

fn copy_invitation_fields(target: &mut Component, source: &Component) {
    let managed = |p: &Prop| matches!(p.name.as_str(), "UID" | "SEQUENCE" | "ORGANIZER" | "ATTENDEE")
        || p.name.starts_with("X-THURN-") && !matches!(p.name.as_str(), X_GRAPH_ID | ATTACHMENT_DATA | "X-THURN-EXCHANGE-FILES" | "X-THURN-OUTLOOK-URL");
    target.props.retain(|p| !managed(p));
    target.props.extend(source.props.iter().filter(|p| managed(p)).cloned());
}

/// Restore per-occurrence invitation data on the next Graph sync.
fn restore_reply_exceptions(root: &mut Component, stored: &Component) {
    for ex in stored.children_named("VEVENT") {
        let Some(k) = ex.get("RECURRENCE-ID").and_then(calendar::when).map(calendar::key) else { continue };
        if let Some(event) = root.children.iter_mut().find(|e| e.name == "VEVENT" && e.text("UID") == ex.text("UID") &&
            e.get("RECURRENCE-ID").and_then(calendar::when).map(calendar::key) == Some(k)) {
            copy_invitation_fields(event, ex);
        } else {
            let mut local = ex.clone();
            for prop in [X_GRAPH_ID, ATTACHMENT_DATA, "X-THURN-EXCHANGE-FILES", "X-THURN-OUTLOOK-URL"] { local.remove(prop); }
            root.children.push(local);
        }
    }
}

pub(crate) async fn store_reply(acct: &Account, paths: &Paths, o: &Object, root: &Component) -> Result<()> {
    anyhow::ensure!(!exchange_meeting(o), "Exchange manages replies to this meeting");
    let g = graph(acct, paths).await?;
    let properties = json!({"singleValueExtendedProperties": [{"id": EXT, "value": root.to_string()}]});
    g.call(Operation::Patch, &format!("{}/me/events/{}", base(), graph_id(o)?), Some(&properties), condition(o)?).await?;
    sync(acct, paths).await?;
    Ok(())
}

/// Request originalStart explicitly in the calendar view so moved occurrences keep their original
/// slot.
pub const VIEW_SELECT: &str = "id,changeKey,iCalUId,type,seriesMasterId,originalStart,start,end,originalStartTimeZone,originalEndTimeZone,isAllDay,subject,location,body,bodyPreview,isCancelled,showAs,sensitivity,isReminderOn,reminderMinutesBeforeStart,attendees,isOrganizer,organizer,onlineMeeting,onlineMeetingUrl,hasAttachments,webLink";

pub(crate) async fn browse(acct: &Account, paths: &Paths) -> Result<Vec<calendar::AvailableCalendar>> {
    let g = graph(acct, paths).await?;
    let b = base();
    let calendars = all(&g, format!("{b}/me/calendars?$top=100")).await?;
    calendars.iter().map(|c| graph_calendar(acct, c)).collect()
}

fn graph_calendar(acct: &Account, c: &Value) -> Result<calendar::AvailableCalendar> {
    let key = s(c, "id");
    anyhow::ensure!(!matches!(key, "" | "." | "..") && !key.contains(['/', '?', '#', '%', '\\']), "Invalid calendar ID");
    let owner = s(&c["owner"], "address");
    let default_calendar = c["isDefaultCalendar"].as_bool();
    let owned = if owner.is_empty() { default_calendar.filter(|v| *v) } else {
        let ids: Vec<_> = acct.identities.iter().map(|i| i.address.as_str()).collect();
        Some(owns(acct.user(), &ids, owner))
    };
    let edit = c["canEdit"].as_bool();
    let share = c["canShare"].as_bool();
    let rights = calendar::Rights {
        read: Some(true), add: edit, edit, remove: edit, properties: edit, share,
        delete: Some(owned == Some(true) && edit == Some(true) && default_calendar == Some(false)),
        ..Default::default()
    };
    Ok(calendar::AvailableCalendar {
        url: format!("{}/me/calendars/{key}", base()), name: s(c, "name").into(), owner: owner.into(),
        readonly: edit != Some(true), subscribed: true, may_share: share == Some(true),
        components: vec!["VEVENT".into()], delegated: owned != Some(true),
        details: calendar::Details { service: calendar::Service::Graph, rights, owned, default_calendar,
            owner: (!owner.is_empty()).then(|| owner.into()), ..Default::default() },
    })
}

pub(crate) async fn current_calendar(g: &Graph, acct: &Account, cal: &Calendar) -> Result<calendar::Details> {
    anyhow::ensure!(acct.name == cal.account, "Calendar account changed");
    let rows = all(g, format!("{}/me/calendars?$top=100", base())).await?;
    for row in rows {
        let current = graph_calendar(acct, &row)?;
        if current.url == cal.url { return Ok(current.details); }
    }
    bail!("Calendar no longer available")
}

pub async fn sync(acct: &Account, paths: &Paths) -> Result<usize> {
    let g = graph(acct, paths).await?;
    let b = base();
    let store = Store::open(paths)?;
    let cals = all(&g, format!("{b}/me/calendars?$top=100")).await?;
    let mut keep = vec![];
    let mut changed = 0;
    let now = Timestamp::now();
    let (lo, hi) = (now - SignedDuration::from_hours(24 * 366), now + SignedDuration::from_hours(24 * 3 * 366));
    for c in cals {
        let cal = graph_calendar(acct, &c)?;
        let url = &cal.url;
        let color = Some(s(&c, "hexColor")).filter(|h| h.len() == 7).unwrap_or("");
        let (id, enabled) = store.discover_calendar(&acct.name, &cal, color)?;
        keep.push(id);
        if !enabled { continue; }
        let expand = format!("$expand=singleValueExtendedProperties($filter=id eq '{EXT}')");
        let mut events = all(&g, format!("{url}/events?$top=100&{expand}")).await?;
        // The calendar view supplies both modified and missing recurrence slots.
        let mut view = all(
            &g,
            format!("{url}/calendarView?startDateTime={}&endDateTime={}&$top=500&$select={VIEW_SELECT}", lo.strftime("%Y-%m-%dT%H:%M:%SZ"), hi.strftime("%Y-%m-%dT%H:%M:%SZ")),
        )
        .await?;
        // Cache attachment metadata for the inspector. Fetch the file itself only on request.
        for event in events.iter_mut().chain(view.iter_mut().filter(|e| s(e, "type") == "exception")) {
            if event["hasAttachments"] == true
                && let Ok(files) = list_attachments(&g, s(event, "id")).await
            {
                event["attachments"] = serde_json::to_value(files)?;
            }
        }
        let mut remaining: std::collections::HashMap<_, _> = store.events(Some(id))?
            .into_iter().map(|h| (h.url, (h.etag, h.data, h.graph_versions))).collect();
        let mut updates = Vec::new();
        // Consume each response after projection instead of retaining its JSON
        // through the database commit alongside the converted event.
        for e in events.into_iter().filter(|e| s(e, "type") != "occurrence" && s(e, "type") != "exception") {
            let series_id = s(&e, "id");
            let (root, versions) = project(&e, &view, lo, hi);
            let versions = serde_json::to_string(&versions)?;
            let obj_url = format!("{b}/me/events/{series_id}");
            let data = root.to_string();
            let etag = s(&e, "@odata.etag");
            if !remaining.remove(&obj_url).is_some_and(|(tag, old, v)| tag == etag && old == data && v.as_ref() == Some(&versions)) {
                updates.push((obj_url, etag.to_owned(), data, versions));
            }
        }
        drop(view);
        // Publish both sides of an invitation match and their UID index together.
        store.transaction(|store| {
            for (url, etag, data, versions) in updates {
                store.put_versioned_event(id, &url, &etag, &data, Some(&versions))?;
                changed += 1;
            }
            for url in remaining.keys() {
                changed += store.delete_event(id, url)? as usize;
            }
            store.set_calendar_state(id, "", "")
        })?;
    }
    store.prune_service(&acct.name, crate::calendar::Service::Graph, keep)?;
    Ok(changed)
}

/// Infer the offset from a regular all-day occurrence. At UTC+13, originalStart is 13 hours before
/// midnight UTC on its local date.
fn all_day_offset(mine: &[&Value]) -> Option<i64> {
    mine.iter().filter(|x| s(x, "type") == "occurrence").find_map(|x| {
        let start = naive(s(&x["start"], "dateTime"))?;
        let off = naive(s(x, "originalStart"))?.duration_since(start).as_secs();
        (start.time() == Time::MIN && off.abs() <= 14 * 3600).then_some(off)
    })
}

/// Identify an exception by its original slot. All-day keys use midnight UTC on the mailbox date.
/// Recover that date using the observed offset, then the series zone, then the nearest UTC
/// midnight.
fn slot(master: &Value, x: &Value, offset: Option<i64>) -> Option<i64> {
    let original = naive(s(x, "originalStart"));
    let n = original.or_else(|| naive(s(&x["start"], "dateTime")))?;
    if master["isAllDay"].as_bool() == Some(true) {
        let local = match (original, offset) {
            (None, _) => n,
            (Some(_), Some(off)) => n - SignedDuration::from_secs(off),
            (Some(_), None) => {
                let z = calendar::zone(s(master, "originalStartTimeZone"));
                if z.is_local() { n } else { z.rules().to_datetime(Tz::UTC.resolve(n)?) }
            }
        };
        // Nearest midnight tolerates the offset change at a DST boundary.
        return Some(Tz::UTC.resolve((local + SignedDuration::from_hours(12)).date().at(0, 0, 0, 0))?.as_second());
    }
    Some(jiff::tz::TimeZone::UTC.to_timestamp(n).ok()?.as_second())
}

/// Reconstruct the master, modified instances and exclusions for missing slots within the query
/// window.
pub fn series_root(e: &Value, view: &[Value], lo: Timestamp, hi: Timestamp) -> Component {
    project(e, view, lo, hi).0
}

/// Kept beside the projection in SQLite, never exported in calendar files.
/// Only the editor or CLI may grant permission to overwrite.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Versions {
    change_key: String,
    instances: std::collections::BTreeMap<i64, (String, String)>,
    #[serde(skip)]
    pub overwrite: bool,
}

fn project(e: &Value, view: &[Value], lo: Timestamp, hi: Timestamp) -> (Component, Versions) {
    let mut versions = Versions { change_key: s(e, "changeKey").into(), ..Default::default() };
    let mut root = Component::calendar_with_product("-//thurn//Microsoft 365//EN");
    let master = to_vevent(e);
    let series_id = s(e, "id");
    if s(e, "type") == "seriesMaster" {
        let mut m = master.clone();
        let mine: Vec<&Value> = view.iter().filter(|x| s(x, "seriesMasterId") == series_id).collect();
        // Missing expected slots represent cancelled occurrences.
        let obj = Object { task_key: None, graph: Default::default(), id: 0, calendar: 0, url: String::new(), etag: String::new(), ical: { let mut r = root.clone(); r.children.push(master.clone()); r } };
        let offset = all_day_offset(&mine);
        for x in &mine {
            if let Some(key) = slot(e, x, offset) {
                versions.instances.insert(key, (s(x, "id").into(), s(x, "@odata.etag").into()));
            }
        }
        let tz_lo = Tz::UTC.display(lo);
        let expected = calendar::occurrences(std::slice::from_ref(&obj), tz_lo, Tz::UTC.display(hi));
        for o in expected {
            if let Some(k) = o.instance
                && o.start > tz_lo
                && !versions.instances.contains_key(&k)
                && let Ok(p) = calendar::instance_prop("EXDATE", &master, k)
            {
                m.props.push(p);
            }
        }
        root.children.push(m);
        for x in mine.iter().filter(|x| s(x, "type") == "exception") {
            let mut ex = to_vevent(x);
            ex.remove("RRULE");
            ex.set_text("UID", master.text("UID").as_str());
            if let Some(p) = slot(e, x, offset).and_then(|k| calendar::instance_prop("RECURRENCE-ID", &master, k).ok()) {
                ex.props.push(p);
                root.children.push(ex);
            }
        }
    } else {
        root.children.push(master);
    }
    if let Some(stored) = invitation_data(e) { restore_reply_exceptions(&mut root, &stored); }
    (root, versions)
}

#[derive(Debug, PartialEq)]
pub enum Conflict { Changed, Unverifiable }

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Changed => "The item changed on the server. Sync and try again.",
            Self::Unverifiable => "Cannot verify the Exchange version. Sync again or explicitly overwrite the server version (--overwrite).",
        })
    }
}
impl std::error::Error for Conflict {}

fn valid_tag(tag: &str) -> Option<&str> {
    let opaque = tag.strip_prefix("W/").unwrap_or(tag).strip_prefix('"')?.strip_suffix('"')?;
    (!opaque.is_empty() && opaque.bytes().all(|b| (33..127).contains(&b) && b != b'"')).then_some(tag)
}

fn condition(o: &Object) -> Result<Option<&str>> {
    if o.graph.overwrite { return Ok(None) }
    Ok(Some(valid_tag(&o.etag).ok_or(Conflict::Unverifiable)?))
}

// Exchange Online accepted stale DELETEs even with If-Match. Never silently
// delete a potentially newer item, including the source of a calendar move.
pub(crate) fn allow_delete(o: &Object) -> Result<()> {
    anyhow::ensure!(o.graph.overwrite, "Exchange may delete newer changes. Confirm the deletion with --overwrite.");
    Ok(())
}

fn graph_id(o: &Object) -> Result<String> {
    o.ical
        .master(None)
        .map(|e| e.text(X_GRAPH_ID))
        .filter(|i| !i.is_empty())
        .or_else(|| o.url.rsplit('/').next().map(str::to_string))
        .context("which Microsoft 365 event this is isn't known")
}

/// An edit as Graph fields (times in the edit's zone).
fn fields(e: &Edit, series: bool) -> Result<Value> {
    let zone = e.tz.clone().or_else(|| calendar::local_zone().map(|z| z.name().to_string())).unwrap_or_else(|| "UTC".into());
    let (start, end, zone) = if e.all_day {
        (e.start.date().at(0, 0, 0, 0), (e.end.date() + SignedDuration::from_hours(24)).at(0, 0, 0, 0), zone)
    } else {
        (e.start, e.end, zone)
    };
    let mut v = json!({
        "subject": e.summary,
        "body": {"contentType": "text", "content": e.description},
        "start": {"dateTime": start.strftime("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": zone},
        "end": {"dateTime": end.strftime("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": zone},
        "isAllDay": e.all_day,
        "location": {"displayName": e.location},
    });
    if series {
        match &e.repeat {
            Repeat::Keep => {}
            Repeat::Never => v["recurrence"] = Value::Null,
            r => v["recurrence"] = r.rule().and_then(|rule| recurrence_in(&rule, start, calendar::zone(&zone)))
                .context("Exchange does not support this repeat rule")?,
        }
    }
    match e.alert {
        calendar::Alert::Keep => {}
        calendar::Alert::None => v["isReminderOn"] = json!(false),
        calendar::Alert::Before(m) => {
            v["isReminderOn"] = json!(true);
            v["reminderMinutesBeforeStart"] = json!(m);
        }
    }
    if let Some(b) = e.busy {
        v["showAs"] = json!(if b { "busy" } else { "free" });
    }
    if let Some(p) = e.private {
        v["sensitivity"] = json!(if p { "private" } else { "normal" });
    }
    Ok(v)
}

pub async fn create(acct: &Account, paths: &Paths, cal: &Calendar, e: &Edit) -> Result<String> {
    let g = graph(acct, paths).await?;
    let (_, v) = g.call(Operation::Post, &format!("{}/events", cal.url), Some(&fields(e, true)?), None).await?;
    sync(acct, paths).await?;
    Ok(format!("{}/me/events/{}", base(), s(&v, "id")))
}

/// Exchange identifies a recurrence slot by its original date in the series zone.
fn slot_date(id: &Value) -> Result<Date> {
    let date = id.as_str().and_then(|s| s.rsplit('.').next()).context("missing Exchange occurrence ID")?;
    Ok(Date::strptime("%Y-%m-%d", date)?)
}

async fn split_master(g: &Graph, id: &str) -> Result<Value> {
    let select = "id,changeKey,subject,body,start,end,occurrenceId,isAllDay,recurrence,originalStartTimeZone,isOrganizer,attendees,location,isReminderOn,reminderMinutesBeforeStart,showAs,sensitivity,categories,hasAttachments,isOnlineMeeting,cancelledOccurrences,exceptionOccurrences";
    let (_, master) = g.call(Operation::Get, &format!("{}/me/events/{id}?$select={select}&$expand=exceptionOccurrences", base()), None, None).await?;
    anyhow::ensure!(master["exceptionOccurrences"].is_array() && master["cancelledOccurrences"].is_array(), "Exchange did not confirm the series exceptions");
    anyhow::ensure!(master.get("exceptionOccurrences@odata.nextLink").is_none(), "Exchange returned an incomplete list of exceptions");
    Ok(master)
}

fn exception_patch(source: &Value, exception: &Value, boundary: bool) -> Result<Value> {
    anyhow::ensure!(exception["hasAttachments"] != true && exception["isOnlineMeeting"] != true,
        "this Exchange exception contains attachments or an online meeting that cannot be copied");
    let mut patch = json!({});
    // The editor supplies the selected occurrence's fields on the successor master.
    for field in ["subject", "body", "location", "attendees", "showAs", "sensitivity", "categories", "isReminderOn", "reminderMinutesBeforeStart"] {
        let in_editor = matches!(field, "subject" | "body" | "location" | "showAs" | "sensitivity" | "isReminderOn" | "reminderMinutesBeforeStart");
        if !(boundary && in_editor) && let Some(v) = exception.get(field) && source.get(field) != Some(v) {
            patch[field] = v.clone();
        }
    }
    if !boundary {
        for field in ["start", "end", "isAllDay"] {
            patch[field] = exception.get(field).context("incomplete Exchange exception")?.clone();
        }
    }
    Ok(patch)
}

fn split_date(source: &Value, instance: i64) -> Result<Date> {
    let original_zone = source["recurrence"]["range"]["recurrenceTimeZone"].as_str().filter(|z| !z.is_empty())
        .or_else(|| source["originalStartTimeZone"].as_str()).unwrap_or(s(&source["start"], "timeZone"));
    let boundary = Timestamp::from_second(instance).context("invalid split time")?;
    let boundary = if source["isAllDay"] == true { jiff::tz::TimeZone::UTC.to_datetime(boundary).date() } else { calendar::zone(original_zone).display(boundary).date() };
    Ok(boundary)
}

fn split_changes(source: &Value, e: &Edit, instance: i64) -> Result<Vec<(Date, Option<Value>)>> {
    let boundary = split_date(source, instance)?;
    let shift = e.start.date() - boundary;
    let mut changes = Vec::new();
    if e.repeat != Repeat::Never {
        for id in source["cancelledOccurrences"].as_array().into_iter().flatten() {
            let date = slot_date(id)?;
            if date >= boundary { changes.push((date + shift, None)); }
        }
        for ex in source["exceptionOccurrences"].as_array().into_iter().flatten() {
            let date = slot_date(&ex["occurrenceId"])?;
            if date >= boundary {
                let patch = exception_patch(source, ex, date == boundary)?;
                if patch.as_object().is_some_and(|p| !p.is_empty()) { changes.push((date + shift, Some(patch))); }
            }
        }
    }
    Ok(changes)
}

/// Copy native exceptions from the full series, including dates outside the sync window.
pub(crate) async fn create_successor(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, e: &Edit, root: &Component, instance: i64) -> Result<()> {
    let g = graph(acct, paths).await?;
    let source = split_master(&g, &graph_id(o)?).await?;
    if let Some(tag) = condition(o)? { anyhow::ensure!(s(&source, "@odata.etag") == tag, Conflict::Changed); }
    anyhow::ensure!(source["isOrganizer"] != false, "only the meeting organizer can split this Exchange series");
    anyhow::ensure!(source["hasAttachments"] != true && source["isOnlineMeeting"] != true,
        "this Exchange series contains attachments or an online meeting that cannot be copied");
    let changes = split_changes(&source, e, instance)?;
    let mut payload = fields(e, true)?;
    anyhow::ensure!(e.repeat == Repeat::Never || !payload["recurrence"].is_null(), "Exchange does not support this repeat rule");
    for field in ["attendees", "categories", "showAs", "sensitivity", "isReminderOn", "reminderMinutesBeforeStart"] {
        if payload.get(field).is_none() && let Some(v) = source.get(field) { payload[field] = v.clone(); }
    }
    if changed_fields(o, e, true)?.get("body").is_none() && let Some(body) = source.get("body") { payload["body"] = body.clone(); }
    if o.ical.children_named("VEVENT").any(|c| c.get(crate::invite::X_ACCOUNT).is_some()) {
        payload["singleValueExtendedProperties"] = json!([{"id": EXT, "value": root.to_string()}]);
    }
    payload["transactionId"] = json!(root.children_named("VEVENT").next().context("missing successor event")?.text("UID"));
    let (_, made) = g.call(Operation::Post, &format!("{}/events", cal.url), Some(&payload), None).await?;
    let id = made["id"].as_str().context("Exchange did not confirm creation of the new series")?;
    copy_split_exceptions(&g, id, changes, o.graph.overwrite).await
}

async fn copy_split_exceptions(g: &Graph, id: &str, changes: Vec<(Date, Option<Value>)>, overwrite: bool) -> Result<()> {
    if changes.is_empty() { return Ok(()) }
    let copy = split_master(g, id).await?;
    let mut existing = std::collections::HashMap::new();
    for ex in copy["exceptionOccurrences"].as_array().into_iter().flatten() {
        existing.insert(slot_date(&ex["occurrenceId"])?, ex);
    }
    let removed = copy["cancelledOccurrences"].as_array().into_iter().flatten().map(slot_date).collect::<Result<Vec<_>>>()?;
    for (date, patch) in changes {
        if patch.is_none() && removed.contains(&date) { continue }
        let instances;
        let instance = if let Some(&ex) = existing.get(&date) { ex } else {
            let lo = date.yesterday().context("invalid exception date")?;
            let hi = date.checked_add(SignedDuration::from_hours(48)).context("invalid exception date")?;
            instances = all(g, format!("{}/me/events/{id}/instances?startDateTime={lo}T00:00:00Z&endDateTime={hi}T00:00:00Z&$select=id,changeKey,occurrenceId", base())).await?;
            let Some(instance) = instances.iter().find(|v| slot_date(&v["occurrenceId"]).ok() == Some(date)) else {
                bail!("the successor has no matching Exchange instance on {date}; the original series is intact");
            };
            instance
        };
        let target = instance["id"].as_str().context("missing successor instance ID")?;
        let tag = valid_tag(s(instance, "@odata.etag"));
        anyhow::ensure!(tag.is_some() || overwrite, Conflict::Unverifiable);
        let url = format!("{}/me/events/{target}", base());
        g.call(if patch.is_some() { Operation::Patch } else { Operation::Delete }, &url, patch.as_ref(), tag).await
            .context("could not copy an Exchange exception; the original series is intact")?;
    }
    Ok(())
}

/// Preserve Exchange's HTML body and Teams links when the description is unchanged.
fn changed_fields(o: &Object, e: &Edit, series: bool) -> Result<Value> {
    let mut v = fields(e, series)?;
    let before = o.ical.master(None).map(|x| x.text("DESCRIPTION")).unwrap_or_default();
    if before.trim() == e.description.trim()
        && let Some(m) = v.as_object_mut() {
            m.remove("body");
        }
    Ok(v)
}

pub async fn update(acct: &Account, paths: &Paths, o: &Object, e: &Edit) -> Result<()> {
    let g = graph(acct, paths).await?;
    g.call(Operation::Patch, &format!("{}/me/events/{}", base(), graph_id(o)?), Some(&changed_fields(o, e, true)?), condition(o)?).await?;
    sync(acct, paths).await.map(|_| ())
}

/// The Graph id of one time of a series (by its original start).
async fn instance_id(g: &Graph, master: &str, instance: i64) -> Result<String> {
    let t = Timestamp::from_second(instance).context("bad time")?;
    let (lo, hi) = (t - SignedDuration::from_hours(24), t + SignedDuration::from_hours(24));
    // Use sync's slot calculation so all-day occurrences have the same key.
    let (_, series) = g.call(Operation::Get, &format!("{}/me/events/{master}?$select=isAllDay,originalStartTimeZone", base()), None, None).await?;
    let list = all(g, format!("{}/me/events/{master}/instances?startDateTime={}&endDateTime={}&$select=id,type,originalStart,start", base(), lo.strftime("%Y-%m-%dT%H:%M:%SZ"), hi.strftime("%Y-%m-%dT%H:%M:%SZ"))).await?;
    let refs: Vec<&Value> = list.iter().collect();
    let offset = all_day_offset(&refs);
    list.iter()
        .find(|x| slot(&series, x, offset) == Some(instance))
        .map(|x| s(x, "id").to_string())
        .context("that time of the series isn't on the server")
}

async fn instance_target<'a>(g: &Graph, o: &'a Object, occ: &Occurrence) -> Result<(String, Option<&'a str>)> {
    let key = occ.instance.context("not part of a series")?;
    if let Some((id, tag)) = o.graph.instances.get(&key)
        && !id.is_empty() && !id.contains(['/', '?', '#']) && id != "." && id != ".."
    {
        let tag = valid_tag(tag);
        anyhow::ensure!(tag.is_some() || o.graph.overwrite, Conflict::Unverifiable);
        return Ok((id.clone(), tag.filter(|_| !o.graph.overwrite)));
    }
    anyhow::ensure!(o.graph.overwrite, Conflict::Unverifiable);
    Ok((instance_id(g, &graph_id(o)?, key).await?, None))
}

pub async fn update_one(acct: &Account, paths: &Paths, o: &Object, occ: &Occurrence, e: &Edit) -> Result<()> {
    let g = graph(acct, paths).await?;
    let (id, tag) = instance_target(&g, o, occ).await?;
    g.call(Operation::Patch, &format!("{}/me/events/{id}", base()), Some(&changed_fields(o, e, false)?), tag).await?;
    sync(acct, paths).await.map(|_| ())
}

async fn remove(g: &Graph, id: &str, tag: Option<&str>) -> Result<()> {
    match g.call(Operation::Delete, &format!("{}/me/events/{id}", base()), None, tag).await {
        Err(e) if crate::graph::client::is_not_found(&e) => Ok(()),
        r => r.map(|_| ()),
    }
}

pub(crate) async fn delete(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
    allow_delete(o)?;
    let g = graph(acct, paths).await?;
    anyhow::ensure!(cal.id == o.calendar && current_calendar(&g, acct, cal).await?.rights.remove == Some(true), "Calendar is read only");
    remove(&g, &graph_id(o)?, valid_tag(&o.etag)).await?;
    Store::open(paths)?.delete_event(o.calendar, &o.url)?;
    Ok(())
}

pub(crate) async fn delete_one(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence) -> Result<()> {
    allow_delete(o)?;
    let g = graph(acct, paths).await?;
    anyhow::ensure!(cal.id == o.calendar && current_calendar(&g, acct, cal).await?.rights.remove == Some(true), "Calendar is read only");
    let (id, _) = instance_target(&g, o, occ).await?;
    let tag = occ.instance.and_then(|k| o.graph.instances.get(&k)).and_then(|(_, t)| valid_tag(t));
    remove(&g, &id, tag).await?;
    sync(acct, paths).await.map(|_| ())
}

/// Sets a series' repeat rule (e.g. to end it earlier).
pub(crate) async fn set_rule(acct: &Account, paths: &Paths, o: &Object, rule: &str, root: &Component, instance: i64) -> Result<()> {
    let g = graph(acct, paths).await?;
    let url = format!("{}/me/events/{}", base(), graph_id(o)?);
    let (_, source) = g.call(Operation::Get, &format!("{url}?$select=recurrence,start,isAllDay,originalStartTimeZone"), None, None).await?;
    let mut rec = source["recurrence"].clone();
    anyhow::ensure!(rec["range"].is_object() && rec["pattern"].is_object(), "Exchange did not return the series rule");
    // Preserve Exchange's recurrence zone, pattern and first weekday when shortening the range.
    let range = rec["range"].as_object_mut().context("missing recurrence range")?;
    if let Some(n) = calendar::rule_count(rule) {
        range.insert("type".into(), json!("numbered"));
        range.insert("numberOfOccurrences".into(), json!(n));
        range.remove("endDate");
    } else {
        let date = split_date(&source, instance)?.yesterday().context("invalid split date")?;
        let end = range.get("endDate").and_then(Value::as_str).and_then(|s| s.parse::<Date>().ok())
            .filter(|_| range.get("type").and_then(Value::as_str) == Some("endDate")).map_or(date, |d| d.min(date));
        range.insert("type".into(), json!("endDate"));
        range.insert("endDate".into(), json!(end.to_string()));
        range.remove("numberOfOccurrences");
    }
    let mut patch = json!({"recurrence": rec});
    if root.children_named("VEVENT").any(|c| c.get(crate::invite::X_ACCOUNT).is_some()) {
        patch["singleValueExtendedProperties"] = json!([{"id": EXT, "value": root.to_string()}]);
    }
    g.call(Operation::Patch, &url, Some(&patch), condition(o)?).await?;
    sync(acct, paths).await.map(|_| ())
}

/// Your answer to a meeting Exchange manages (sent to your Microsoft 365
/// address): Exchange tells the organizer, from that address.
pub async fn respond(acct: &Account, paths: &Paths, o: &Object, instance: Option<i64>, partstat: &str, response: Option<&str>, propose: Option<(Timestamp, Timestamp)>) -> Result<()> {
    let g = graph(acct, paths).await?;
    let id = event_id(&g, o, instance).await?;
    let verb = match partstat {
        "ACCEPTED" => "accept",
        "TENTATIVE" => "tentativelyAccept",
        _ => "decline",
    };
    let mut body = json!({"sendResponse": response.is_some()});
    if let Some(comment) = response { body["comment"] = json!(comment); }
    if let Some((s, e)) = propose {
        body["proposedNewTime"] = json!({"start": {"dateTime": s.strftime("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC"}, "end": {"dateTime": e.strftime("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC"}});
    }
    g.call(Operation::Post, &format!("{}/me/events/{id}/{verb}", base()), Some(&body), None).await?;
    sync(acct, paths).await.map(|_| ())
}

async fn event_id(g: &Graph, o: &Object, instance: Option<i64>) -> Result<String> {
    let master = graph_id(o)?;
    match instance {
        Some(k) => instance_id(g, &master, k).await,
        None => Ok(master),
    }
}

/// Passes a meeting on to someone else (Exchange forwards it, and tells
/// the organizer).
pub async fn forward(acct: &Account, paths: &Paths, o: &Object, instance: Option<i64>, to: &crate::compose::Addr, comment: &str) -> Result<()> {
    let g = graph(acct, paths).await?;
    let id = event_id(&g, o, instance).await?;
    let body = json!({"toRecipients": [{"emailAddress": {"address": to.email, "name": to.name.clone().unwrap_or_default()}}], "comment": comment});
    g.call(Operation::Post, &format!("{}/me/events/{id}/forward", base()), Some(&body), None).await?;
    Ok(())
}

/// When these people are busy between `from` and `to` (Exchange's
/// availability): per address, (start, end, status) in UTC.
pub async fn schedule(acct: &Account, paths: &Paths, who: &[String], from: Timestamp, to: Timestamp) -> Result<Vec<(String, Vec<crate::invite::Busy>)>> {
    let g = graph(acct, paths).await?;
    let f = |t: Timestamp| json!({"dateTime": t.strftime("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC"});
    let body = json!({"schedules": who, "startTime": f(from), "endTime": f(to), "availabilityViewInterval": 30});
    let (_, v) = g.call(Operation::ReadPost, &format!("{}/me/calendar/getSchedule", base()), Some(&body), None).await?;
    let mut out = vec![];
    for s in v["value"].as_array().into_iter().flatten() {
        let mut busy = vec![];
        for i in s["scheduleItems"].as_array().into_iter().flatten() {
            let t = |x: &Value| DateTime::strptime("%Y-%m-%dT%H:%M:%S", x["dateTime"].as_str().unwrap_or("").split('.').next().unwrap_or("")).ok().and_then(|n| Tz::UTC.resolve(n));
            if let (Some(a), Some(b)) = (t(&i["start"]), t(&i["end"])) {
                let kind = match i["status"].as_str().unwrap_or("busy") {
                    "free" => continue,
                    "tentative" => "BUSY-TENTATIVE",
                    "oof" => "BUSY-UNAVAILABLE",
                    "workingElsewhere" => continue,
                    _ => "BUSY",
                };
                busy.push(crate::invite::Busy { start: a, end: b, kind: kind.into() });
            }
        }
        out.push((s["scheduleId"].as_str().unwrap_or("").to_string(), busy));
    }
    Ok(out)
}

mod duplicates;
pub use duplicates::{imported_copies, remove_imported_copy};
pub(crate) use duplicates::hidden_import;

/// Imported invitations for other identities retain client-managed scheduling.
pub fn exchange_meeting(o: &Object) -> bool {
    o.ical.children_named("VEVENT").any(|e| e.get("ORGANIZER").is_some() && e.get(crate::invite::X_ACCOUNT).is_none())
}

/// Store imported iCalendar as a plain Exchange appointment. Preserve its invitation data
/// privately and omit server attendees to prevent scheduling mail.
pub async fn put_ical(acct: &Account, paths: &Paths, cal: &Calendar, root: &Component, existing: Option<&Object>) -> Result<String> {
    // A move must never remove its source if the destination already existed.
    write_ical(acct, paths, cal, root, existing).await?
        .context("This event already exists in Microsoft 365. The calendar has been refreshed.")
}

/// None means the server already had the UID and no appointment was created.
pub(crate) async fn write_ical(acct: &Account, paths: &Paths, cal: &Calendar, root: &Component, existing: Option<&Object>) -> Result<Option<String>> {
    write_event(acct, paths, cal, root, existing, None).await
}

// Exchange sends invitations as part of the same conditional update as the
// event. A second PATCH would either conflict with our own edit or race it.
pub(crate) async fn write_event(acct: &Account, paths: &Paths, cal: &Calendar, root: &Component, existing: Option<&Object>, invite: Option<&[crate::compose::Addr]>) -> Result<Option<String>> {
    let g = graph(acct, paths).await?;
    let ev = root.master(None).context("no event")?;
    let occ = calendar::occurrences(
        &[Object { task_key: None, graph: Default::default(), id: 0, calendar: 0, url: String::new(), etag: String::new(), ical: root.clone() }],
        Tz::UTC.now() - SignedDuration::from_hours(24 * 366 * 30),
        Tz::UTC.now() + SignedDuration::from_hours(24 * 366 * 30),
    )
    .into_iter()
    .find(|o| o.uid == ev.text("UID"))
    .context("the event has no time")?;
    let tz = occ.tzid.clone().unwrap_or_else(|| "UTC".into());
    let tzv = calendar::zone(&tz);
    let edit = Edit {
        alert: occ.alert.map(calendar::Alert::Before).unwrap_or(calendar::Alert::Keep),
        summary: occ.summary.clone(),
        location: occ.location.clone(),
        description: occ.description.clone(),
        all_day: occ.all_day,
        start: if occ.all_day { occ.start.datetime() } else { occ.start.in_zone(tzv).datetime() },
        end: if occ.all_day {
            occ.end.date().yesterday().unwrap_or(occ.start.date()).to_datetime(Time::MIN)
        } else { occ.end.in_zone(tzv).datetime() },
        repeat: Repeat::Never,
        tz: Some(tz),
        ..Default::default()
    };
    let mut v = fields(&edit, false)?;
    if let Some(r) = ev.get("RRULE") {
        v["recurrence"] = recurrence_in(&r.value, edit.start, tzv)
            .context("Exchange does not support this repeat rule")?;
    }
    if let Some(people) = invite {
        v["attendees"] = Value::Array(people.iter().map(|a| json!({"emailAddress": {"address": a.email, "name": a.name.clone().unwrap_or_default()}, "type": "required"})).collect());
    }
    let mut keep = root.clone();
    keep.remove("METHOD");
    v["singleValueExtendedProperties"] = json!([{"id": EXT, "value": keep.to_string()}]);
    let url = match existing {
        Some(o) => {
            g.call(Operation::Patch, &format!("{}/me/events/{}", base(), graph_id(o)?), Some(&v), condition(o)?).await?;
            o.url.clone()
        }
        None => {
            let uid = ev.text("UID");
            anyhow::ensure!(!uid.trim().is_empty(), "Missing event UID");
            if duplicates::on_server(&g, cal, &uid).await? {
                sync(acct, paths).await?;
                let store = Store::open_reader(paths)?;
                anyhow::ensure!(!store.calendar_matches(cal.id, &calendar::Lookup::Uid(&uid))?.is_empty(),
                    "The event changed during sync. Check the calendar again before importing.");
                return Ok(None);
            }
            let (_, made) = g.call(Operation::Post, &format!("{}/events", cal.url), Some(&v), None).await?;
            format!("{}/me/events/{}", base(), s(&made, "id"))
        }
    };
    sync(acct, paths).await?;
    Ok(Some(url))
}

/// Cancels one of your Exchange meetings: Exchange tells the attendees.
pub(crate) async fn cancel(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
    let g = graph(acct, paths).await?;
    anyhow::ensure!(cal.id == o.calendar && current_calendar(&g, acct, cal).await?.rights.remove == Some(true), "Calendar is read only");
    g.call(Operation::Post, &format!("{}/me/events/{}/cancel", base(), graph_id(o)?), Some(&json!({"comment": ""})), None).await?;
    Store::open(paths)?.delete_event(o.calendar, &o.url)?;
    Ok(())
}

pub(crate) async fn create_calendar(acct: &Account, paths: &Paths, name: &str) -> Result<String> {
    let g = graph(acct, paths).await?;
    let result = g.call(Operation::Post, &format!("{}/me/calendars", base()), Some(&json!({"name": name})), None).await?;
    Ok(graph_calendar(acct, &result.1)?.url)
}

/// Choose the closest Graph palette color for the supplied RGB value.
fn color_name(hex: &str) -> Option<&'static str> {
    const C: [(&str, (i32, i32, i32)); 10] = [
        ("lightBlue", (0x4f, 0x8f, 0xdc)),
        ("lightGreen", (0x5f, 0xb9, 0x5f)),
        ("lightOrange", (0xf2, 0x9e, 0x4c)),
        ("lightGray", (0xa0, 0xa0, 0xa0)),
        ("lightYellow", (0xe8, 0xc5, 0x3a)),
        ("lightTeal", (0x3a, 0xb5, 0xb0)),
        ("lightPink", (0xe0, 0x6c, 0x9f)),
        ("lightBrown", (0xa6, 0x7c, 0x52)),
        ("lightRed", (0xe0, 0x4f, 0x4f)),
        ("maxColor", (0x8e, 0x6c, 0xd4)),
    ];
    let h = hex.trim_start_matches('#');
    let p = |i: usize| i32::from_str_radix(h.get(i..i + 2)?, 16).ok();
    let (r, g, b) = (p(0)?, p(2)?, p(4)?);
    C.iter().filter(|(n, _)| *n != "maxColor").min_by_key(|(_, (cr, cg, cb))| (r - cr).pow(2) + (g - cg).pow(2) + (b - cb).pow(2)).map(|(n, _)| *n)
}

pub async fn rename_calendar(acct: &Account, paths: &Paths, cal: &Calendar, name: &str, color: &str) -> Result<()> {
    let mut v = json!({});
    if !name.is_empty() {
        v["name"] = json!(name);
    }
    if let Some(c) = color_name(color) {
        v["color"] = json!(c);
    }
    if v.as_object().is_some_and(|m| m.is_empty()) {
        return Ok(());
    }
    let g = graph(acct, paths).await?;
    anyhow::ensure!(current_calendar(&g, acct, cal).await?.rights.properties == Some(true), "Calendar properties are read only");
    g.call(Operation::Patch, &cal.url, Some(&v), None).await?;
    sync(acct, paths).await.map(|_| ())
}

pub async fn delete_calendar(acct: &Account, paths: &Paths, cal: &Calendar) -> Result<()> {
    let g = graph(acct, paths).await?;
    let current = current_calendar(&g, acct, cal).await?;
    anyhow::ensure!(current.rights.delete == Some(true) && current.owner == cal.details.owner, "Cannot delete a shared, protected or default calendar");
    g.call(Operation::Delete, &cal.url, None, None).await?;
    sync(acct, paths).await.map(|_| ())
}

pub fn unsupported(what: &str) -> Result<()> {
    bail!("{what} isn't possible in a Microsoft 365 calendar")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_conditions_require_one_real_tag_and_explicit_overwrite() {
        let mut o = Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: "u".into(), etag: String::new(), ical: Component::new("VCALENDAR") };
        o.graph.change_key = "not-an-etag".into();
        for tag in ["", "changeKey", "*", "\"one\", \"two\"", "\"broken\n\""] {
            o.etag = tag.into();
            assert_eq!(condition(&o).unwrap_err().downcast_ref::<Conflict>(), Some(&Conflict::Unverifiable));
        }
        o.etag = "W/\"abc\"".into();
        assert_eq!(condition(&o).unwrap(), Some(o.etag.as_str()));
        assert!(allow_delete(&o).is_err());
        o.graph.overwrite = true;
        assert_eq!(condition(&o).unwrap(), None);
        assert!(allow_delete(&o).is_ok());
        let cached: Versions = serde_json::from_str(&serde_json::to_string(&o.graph).unwrap()).unwrap();
        assert!(!cached.overwrite);
    }

    #[test]
    fn private_invitation_keeps_its_uid_sequence_and_occurrence_reply() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:mail-uid\r\nSEQUENCE:3\r\nDTSTART:20261210T100000Z\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:mail-uid\r\nSEQUENCE:4\r\nRECURRENCE-ID:20261217T100000Z\r\nATTENDEE;PARTSTAT=DECLINED:mailto:guest@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR";
        let event = json!({"id":"server-id","iCalUId":"server-uid","singleValueExtendedProperties":[{"id":EXT,"value":ics}]});
        let mut root = Component::new("VCALENDAR");
        root.children.push(to_vevent(&event));
        let stored = invitation_data(&event).unwrap();
        restore_reply_exceptions(&mut root, &stored);
        restore_reply_exceptions(&mut root, &stored);
        let events: Vec<_> = root.children_named("VEVENT").collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].text("UID"), "mail-uid");
        assert_eq!(events[0].text("SEQUENCE"), "3");
        assert!(events[0].get("ATTENDEE").is_none());
        assert_eq!(events[1].text("SEQUENCE"), "4");
        assert_eq!(Component::param(events[1].get("ATTENDEE").unwrap(), "PARTSTAT"), Some("DECLINED"));
    }

    #[test]
    fn deleting_a_calendar_requires_an_owned_non_default_with_edit_access() {
        let (_dir, ctx, ..) = crate::sync::maildir_tests::fixture();
        let acct = &ctx.acct;
        let mut c = json!({"id":"cal","owner":{"address":acct.user()},"canEdit":true,"canShare":false});
        let check = |c: &Value| graph_calendar(acct, c).unwrap().details.rights;
        assert_eq!(check(&c).delete, Some(false));
        c["isDefaultCalendar"] = json!(true);
        assert_eq!(check(&c).delete, Some(false));
        c["isDefaultCalendar"] = json!(false);
        assert_eq!(check(&c).delete, Some(true));
        assert_eq!(check(&c).share, Some(false));
        c["owner"]["address"] = json!("elsewhere@example.test");
        assert_eq!(check(&c).delete, Some(false));
        assert_eq!(check(&c).edit, Some(true));
    }

    #[test]
    fn calendar_owner_is_the_login_or_any_exact_identity() {
        let ids = ["me@corp.example", "alias@corp.example", "*@corp.example"];
        let ids = &ids;
        assert!(owns("login@corp.example", ids, "LOGIN@corp.example"));
        assert!(owns("login@corp.example", ids, "me@corp.example"));
        assert!(owns("login@corp.example", ids, "Alias@Corp.example"), "not only the first identity");
        assert!(!owns("login@corp.example", ids, "boss@corp.example"), "a wildcard identity doesn't own a shared calendar");
        assert!(!owns("login@corp.example", &["*"], "anyone@else.example"));
    }

    #[test]
    fn recurrence_both_ways() {
        let r = json!({"pattern": {"type": "weekly", "interval": 2, "daysOfWeek": ["monday", "thursday"]}, "range": {"type": "numbered", "startDate": "2026-12-07", "numberOfOccurrences": 6}});
        assert_eq!(rrule_of(&r).unwrap(), "FREQ=WEEKLY;BYDAY=MO,TH;WKST=SU;INTERVAL=2;COUNT=6");
        let m = json!({"pattern": {"type": "relativeMonthly", "interval": 1, "daysOfWeek": ["tuesday"], "index": "last"}, "range": {"type": "endDate", "startDate": "2026-12-01", "endDate": "2027-06-30"}});
        assert_eq!(rrule_of(&m).unwrap(), "FREQ=MONTHLY;BYDAY=-1TU;UNTIL=20270630T235959Z");
        let back = recurrence_of("FREQ=MONTHLY;BYDAY=-1TU;UNTIL=20270630T235959Z", Date::new(2026, 12, 29).unwrap()).unwrap();
        assert_eq!(back["pattern"]["type"], "relativeMonthly");
        assert_eq!(back["pattern"]["index"], "last");
        assert_eq!(back["range"]["endDate"], "2027-06-30");
        let w = recurrence_of("FREQ=WEEKLY", Date::new(2026, 12, 10).unwrap()).unwrap();
        assert_eq!(w["pattern"]["daysOfWeek"][0], "thursday");
        assert_eq!(w["pattern"]["firstDayOfWeek"], "monday");
    }

    #[test]
    fn biweekly_series_keeps_sunday_boundary() {
        let start = jiff::civil::date(2026, 12, 8).at(9, 0, 0, 0);
        let r = json!({"pattern": {"type":"weekly", "interval":2, "daysOfWeek":["tuesday","sunday"],
            "firstDayOfWeek":"sunday"}, "range":{"type":"noEnd", "startDate":"2026-12-08"}});
        let rule = rrule_of(&r).unwrap();
        assert_eq!(recurrence_of(&rule, start.date()).unwrap(), r);
        let at = |d| jiff::civil::date(2026, 12, d).at(9, 0, 0, 0);
        assert_eq!(calendar::preview_rule(&rule, start, start, Tz::UTC).unwrap(), [start, at(20), at(22)]);
    }

    #[test]
    fn exchange_end_date_includes_the_last_local_evening() {
        let event = json!({
            "start":{"dateTime":"2026-03-07T22:00:00","timeZone":"America/Los_Angeles"},
            "recurrence":{"pattern":{"type":"daily","interval":1},
                "range":{"type":"endDate","startDate":"2026-03-07","endDate":"2026-03-08"}}
        });
        let master = to_vevent(&event);
        let rule = &master.get("RRULE").unwrap().value;
        assert_eq!(rule, "FREQ=DAILY;UNTIL=20260309T065959Z");
        let at = |d| jiff::civil::date(2026, 3, d).at(22, 0, 0, 0);
        let zone = calendar::zone("America/Los_Angeles");
        assert_eq!(calendar::preview_rule(rule, at(7), at(7), zone).unwrap(), [at(7), at(8)]);
        let edit = Edit {
            start: at(7), end: at(7) + SignedDuration::from_hours(1),
            tz: Some(zone.name().into()), repeat: Repeat::Custom(rule.clone()), ..Default::default()
        };
        assert_eq!(fields(&edit, true).unwrap()["recurrence"], event["recurrence"]);
    }

    #[test]
    fn unsupported_recurrence_cannot_clear_or_replace_a_series() {
        let mut edit = Edit::default();
        assert!(fields(&edit, true).unwrap().get("recurrence").is_none());
        edit.repeat = Repeat::Never;
        assert_eq!(fields(&edit, true).unwrap().get("recurrence"), Some(&Value::Null));
        for rule in [
            "FREQ=MONTHLY;BYMONTHDAY=1,15", "FREQ=MONTHLY;BYDAY=MO",
            "FREQ=MONTHLY;BYDAY=1MO,-1FR", "FREQ=MONTHLY;BYMONTHDAY=5;BYDAY=1MO",
            "FREQ=DAILY;BYDAY=TU", "FREQ=WEEKLY;BYDAY=MO,XX", "FREQ=WEEKLY;WKST=XX",
            "FREQ=YEARLY;BYMONTH=1,2", "FREQ=YEARLY;BYMONTHDAY=15",
            "FREQ=DAILY;UNTIL=bad", "FREQ=DAILY;UNTIL=20270909;COUNT=2",
        ] {
            edit.repeat = Repeat::Custom(rule.to_string());
            assert!(fields(&edit, true).is_err(), "{rule}");
        }
    }

    #[test]
    fn preserves_meeting_information_through_the_calendar_cache() {
        let mut e = json!({
            "id":"meeting","start":{"dateTime":"2026-12-10T10:00:00","timeZone":"UTC"},
            "end":{"dateTime":"2026-12-10T11:00:00","timeZone":"UTC"},
            "body":{"contentType":"html","content":"<a href='https://meet.google.com/abc-defg-hij'>Join</a><p>Passcode: 2468</p>"},
            "onlineMeeting":{"joinUrl":"https://teams.microsoft.com/meet/123","conferenceId":"12345","phones":[{"number":"+1 555 0100"}]},
            "hasAttachments":true,"attachments":[{"name":"agenda.pdf"}],"webLink":"https://outlook.office.com/calendar/item"
        });
        for has_structured in [true,false] {
            if !has_structured { e["onlineMeeting"] = Value::Null; }
            let now = Timestamp::now();
            let root = series_root(&e, &[], now, now);
            let o = Object { task_key: None, graph: Default::default(), id:1, calendar:1, url:String::new(), etag:String::new(), ical:thurn_dav::ical::parse(&root.to_string()).unwrap() };
            let lo = Tz::UTC.display("2026-12-10T00:00:00Z".parse().unwrap());
            let occ = calendar::occurrences(&[o],lo,lo+SignedDuration::from_hours(24)).pop().unwrap();
            assert!(occ.description.contains("2468"));
            assert!(occ.call_details.contains("Passcode: 2468"));
            assert!(!occ.call_details.contains("https://"));
            assert!(occ.body_links.iter().any(|l| l.text == "Join" && l.target == "https://meet.google.com/abc-defg-hij"));
            assert!(occ.conference_links.contains(&"https://meet.google.com/abc-defg-hij".to_string()));
            if has_structured {
                assert!(occ.conference_links.contains(&"https://teams.microsoft.com/meet/123".to_string()));
                assert!(occ.call_details.contains("+1 555 0100") && occ.call_details.contains("12345"));
            }
            assert_eq!(occ.exchange_files,"agenda.pdf");
            assert!(occ.exchange_attachments.is_none(), "older cache has names only");
            assert!(occ.outlook_url.contains("outlook.office.com"));
        }
    }

    #[test]
    fn cached_attachments_keep_the_graph_ids_and_exclude_file_contents() {
        let e = json!({
            "id":"event/123", "hasAttachments":true,
            "start":{"dateTime":"2026-12-10T10:00:00","timeZone":"UTC"},
            "end":{"dateTime":"2026-12-10T11:00:00","timeZone":"UTC"},
            "attachments":[
                {"id":"file/?","@odata.type":"#microsoft.graph.fileAttachment","name":"../agenda.pdf","size":123,"contentType":"application/pdf","contentBytes":"NEVER_CACHE_THIS"},
                {"id":"item","@odata.type":"#microsoft.graph.itemAttachment","name":"Forwarded email"},
                {"id":"ref","@odata.type":"#microsoft.graph.referenceAttachment","name":"Online document"}
            ]
        });
        let lo = "2026-12-10T00:00:00Z".parse::<Timestamp>().unwrap();
        let root = series_root(&e, &[], lo, lo + SignedDuration::from_hours(24)).to_string();
        assert!(!root.contains("NEVER_CACHE_THIS"));
        let obj = Object { task_key: None, graph: Default::default(), id:1, calendar:1, url:String::new(), etag:String::new(), ical:thurn_dav::ical::parse(&root).unwrap() };
        let start = Tz::UTC.display(lo);
        let occ = calendar::occurrences(&[obj], start, start + SignedDuration::from_hours(24)).pop().unwrap();
        assert_eq!(occ.exchange_event_id, "event/123");
        let files = occ.exchange_attachments.unwrap();
        assert_eq!(files.len(), 3);
        assert!(files[0].is_file());
        assert_eq!(files[0].filename(), "agenda.pdf");
        assert_eq!(files[0].size, Some(123));
        assert!(!files[1].is_file() && !files[2].is_file());
        let url = attachment_url(&occ.exchange_event_id, Some(&files[0].id)).unwrap();
        assert!(url.path().ends_with("/events/event%2F123/attachments/file%2F%3F/$value"));
        assert!(attachment_url("..", Some("file")).is_err());
    }

    #[test]
    fn event_to_vevent() {
        let e = json!({
            "id": "AAMk-1", "iCalUId": "040000008200E00074C5", "subject": "Budget review",
            "start": {"dateTime": "2026-12-16T09:30:00.0000000", "timeZone": "Pacific Standard Time"},
            "end": {"dateTime": "2026-12-16T10:30:00.0000000", "timeZone": "Pacific Standard Time"},
            "isAllDay": false, "location": {"displayName": "Teams"}, "body": {"contentType": "html", "content": "<p>Agenda <b>here</b></p>"},
            "isOrganizer": false, "organizer": {"emailAddress": {"name": "Dana Lee", "address": "dana@corp.example"}},
            "attendees": [{"emailAddress": {"address": "me@corp.example", "name": "Me"}, "status": {"response": "tentativelyAccepted"}}]
        });
        let v = to_vevent(&e);
        assert_eq!(v.text("UID"), "040000008200E00074C5");
        assert_eq!(v.text(X_GRAPH_ID), "AAMk-1");
        let st = v.get("DTSTART").unwrap();
        assert_eq!((st.value.as_str(), Component::param(st, "TZID")), ("20261216T093000", Some("America/Los_Angeles")));
        assert!(v.text("DESCRIPTION").contains("Agenda here"));
        assert!(v.to_string().contains("PARTSTAT=TENTATIVE:mailto:me@corp.example"));
        assert!(v.to_string().contains("ORGANIZER;CN=\"Dana Lee\":mailto:dana@corp.example"));
        let ad = to_vevent(&json!({"id": "x", "isAllDay": true, "start": {"dateTime": "2026-12-24T00:00:00.0000000", "timeZone": "UTC"}, "end": {"dateTime": "2026-12-26T00:00:00.0000000", "timeZone": "UTC"}}));
        assert_eq!(ad.get("DTSTART").unwrap().value, "20261224");
        assert_eq!(ad.get("DTEND").unwrap().value, "20261226");
    }

    /// Graph returns UTC times. A 1 pm New York series must shift from 18:00Z to 17:00Z after DST
    /// begins.
    #[test]
    fn utc_series_keeps_its_local_time_across_dst() {
        let master = json!({
            "id": "M", "type": "seriesMaster", "subject": "Weekly", "isAllDay": false,
            "start": {"dateTime": "2026-02-03T18:00:00.0000000", "timeZone": "UTC"},
            "end": {"dateTime": "2026-02-03T18:30:00.0000000", "timeZone": "UTC"},
            "originalStartTimeZone": "Eastern Standard Time", "originalEndTimeZone": "Eastern Standard Time",
            "recurrence": {"pattern": {"type": "weekly", "interval": 1, "daysOfWeek": ["tuesday"], "firstDayOfWeek": "sunday"},
                           "range": {"type": "endDate", "startDate": "2026-02-03", "endDate": "2026-04-28"}}
        });
        let at = |d: &str, h: u32| format!("{d}T{h:02}:00:00.0000000");
        // Tuesdays; DST starts 2026-03-08. 03-17 is moved to Wednesday 03-18 at 15:00 local.
        let mut view = vec![];
        for (d, h) in [("2026-02-03", 18), ("2026-02-10", 18), ("2026-02-17", 18), ("2026-02-24", 18), ("2026-03-03", 18), ("2026-03-10", 17), ("2026-03-24", 17), ("2026-03-31", 17), ("2026-04-07", 17), ("2026-04-14", 17), ("2026-04-21", 17), ("2026-04-28", 17)] {
            view.push(json!({"id": d, "type": "occurrence", "seriesMasterId": "M", "originalStart": format!("{d}T{h}:00:00Z"),
                             "start": {"dateTime": at(d, h), "timeZone": "UTC"}, "end": {"dateTime": at(d, h), "timeZone": "UTC"}}));
        }
        view.push(json!({"id": "X", "type": "exception", "seriesMasterId": "M", "originalStart": "2026-03-17T17:00:00Z", "subject": "Weekly (moved)",
                         "originalStartTimeZone": "Eastern Standard Time", "originalEndTimeZone": "Eastern Standard Time",
                         "start": {"dateTime": at("2026-03-18", 19), "timeZone": "UTC"}, "end": {"dateTime": at("2026-03-18", 20), "timeZone": "UTC"}}));
        let (lo, hi) = ("2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap(), "2026-06-01T00:00:00Z".parse::<Timestamp>().unwrap());
        let root = series_root(&master, &view, lo, hi);
        let m = root.master(None).unwrap();
        let st = m.get("DTSTART").unwrap();
        assert_eq!((st.value.as_str(), Component::param(st, "TZID")), ("20260203T130000", Some("America/New_York")));
        assert!(m.get("EXDATE").is_none(), "no occurrence is missing: {root}");
        let obj = Object { task_key: None, graph: Default::default(), id: 0, calendar: 0, url: String::new(), etag: String::new(), ical: root };
        let got: Vec<String> = calendar::occurrences(std::slice::from_ref(&obj), Tz::UTC.display(lo), Tz::UTC.display(hi))
            .iter()
            .map(|o| o.start.instant.strftime("%m-%d %H").to_string())
            .collect();
        assert_eq!(got.len(), 13, "{got:?}");
        assert!(got.contains(&"03-03 18".to_string()) && got.contains(&"03-10 17".to_string()), "local time kept across DST: {got:?}");
        assert!(got.contains(&"03-18 19".to_string()) && !got.contains(&"03-17 17".to_string()), "moved occurrence shown at its new time: {got:?}");
    }

    /// An all-day series: `originalStart` is midnight in the mailbox's zone
    /// (08:00Z for Pacific, 23:00Z the day before for Berlin).
    #[test]
    fn all_day_slots_are_dates() {
        let master = json!({"isAllDay": true});
        let at = |t: &str| slot(&master, &json!({"originalStart": t}), None).map(|k| Timestamp::from_second(k).unwrap().strftime("%Y-%m-%d %H:%M").to_string());
        assert_eq!(at("2026-11-23T08:00:00Z").as_deref(), Some("2026-11-23 00:00"));
        assert_eq!(at("2026-11-22T23:00:00Z").as_deref(), Some("2026-11-23 00:00"));
        assert_eq!(at("2026-11-23T00:00:00Z").as_deref(), Some("2026-11-23 00:00"));
    }

    /// A moved all-day occurrence must retain its original mailbox date even when local midnight
    /// falls on the previous UTC day.
    #[test]
    fn all_day_series_keep_their_dates_in_every_zone() {
        let tuesdays: Vec<Date> = (0..9).map(|w| Date::new(2026, 3, 3).unwrap() + SignedDuration::from_hours(168 * w)).collect();
        let moved = Date::new(2026, 3, 17).unwrap();
        let day = |d: Date| format!("{}T00:00:00.0000000", d.strftime("%Y-%m-%d"));
        for (windows, iana) in [
            ("UTC", "UTC"),
            ("W. Europe Standard Time", "Europe/Berlin"),
            ("Pacific Standard Time", "America/Los_Angeles"),
            ("New Zealand Standard Time", "Pacific/Auckland"),
            ("Tonga Standard Time", "Pacific/Tongatapu"),
            ("Line Islands Standard Time", "Pacific/Kiritimati"),
        ] {
            let z = calendar::zone(iana);
            let original = |d: Date| z.strict(d.at(0, 0, 0, 0)).unwrap().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
            let master = json!({
                "id": "M", "type": "seriesMaster", "subject": "Away", "isAllDay": true,
                "start": {"dateTime": day(tuesdays[0]), "timeZone": "UTC"}, "end": {"dateTime": day(tuesdays[0] + SignedDuration::from_hours(24)), "timeZone": "UTC"},
                "originalStartTimeZone": windows, "originalEndTimeZone": windows,
                "recurrence": {"pattern": {"type": "weekly", "interval": 1, "daysOfWeek": ["tuesday"], "firstDayOfWeek": "sunday"},
                               "range": {"type": "endDate", "startDate": "2026-03-03", "endDate": "2026-04-28"}}
            });
            let exception = json!({"id": "X", "type": "exception", "seriesMasterId": "M", "originalStart": original(moved), "isAllDay": true,
                                   "start": {"dateTime": day(moved + SignedDuration::from_hours(24)), "timeZone": "UTC"}, "end": {"dateTime": day(moved + SignedDuration::from_hours(48)), "timeZone": "UTC"}});
            let mut view: Vec<Value> = tuesdays.iter().filter(|d| **d != moved).map(|d| json!({"id": d.to_string(), "type": "occurrence", "seriesMasterId": "M", "originalStart": original(*d), "isAllDay": true,
                "start": {"dateTime": day(*d), "timeZone": "UTC"}, "end": {"dateTime": day(*d + SignedDuration::from_hours(24)), "timeZone": "UTC"}})).collect();
            view.push(exception.clone());
            let (lo, hi) = ("2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap(), "2026-06-01T00:00:00Z".parse::<Timestamp>().unwrap());
            // Verify both observed offsets and the series zone as independent date sources.
            for view in [view, vec![exception]] {
                let root = series_root(&master, &view, lo, hi);
                let m = root.master(None).unwrap();
                let ex = root.children_named("VEVENT").find(|v| v.get("RECURRENCE-ID").is_some()).expect(iana);
                assert_eq!(ex.get("RECURRENCE-ID").unwrap().value, "20260317", "{iana}: {root}");
                if view.len() > 1 {
                    assert!(m.get("EXDATE").is_none(), "{iana}: no Tuesday is missing: {root}");
                    let obj = Object { task_key: None, graph: Default::default(), id: 0, calendar: 0, url: String::new(), etag: String::new(), ical: root.clone() };
                    let got: Vec<String> = calendar::occurrences(std::slice::from_ref(&obj), Tz::UTC.display(lo), Tz::UTC.display(hi))
                        .iter()
                        .map(|o| o.start.date().to_string())
                        .collect();
                    assert_eq!(got.len(), 9, "{iana}: {got:?}");
                    assert!(got.contains(&"2026-03-18".to_string()) && !got.contains(&"2026-03-17".to_string()), "{iana}: {got:?}");
                }
            }
        }
    }

    #[test]
    fn calendar_view_asks_for_the_original_slot() {
        assert!(VIEW_SELECT.split(',').any(|f| f == "originalStart"));
        assert!(VIEW_SELECT.split(',').any(|f| f == "originalStartTimeZone"));
    }
}

//! Wording of events, repeats and choices.
use super::layout::last_day;
use crate::{calendar::{self as cal, Calendar, Object, Occurrence, Repeat, Tz}, compose::Addr, config::Config};
use jiff::civil::{Date, DateTime};
use std::cell::Cell;
use thurn_pim::{graph_calendar, invite::Invite};

thread_local! {
    static TWELVE: Cell<bool> = const { Cell::new(false) };
}

/// App calls this on its thread at start and after each settings change.
pub(crate) fn set_twelve_hour(on: bool) { TWELVE.set(on); }

pub fn twelve_hour() -> bool { TWELVE.get() }

/// The time format picked in Settings.
pub fn hm() -> &'static str {
    if twelve_hour() { "%-I:%M %p" } else { "%H:%M" }
}

pub fn palette(i: usize) -> &'static str {
    const P: [&str; 8] = ["#3b82f6", "#16a34a", "#d97706", "#db2777", "#7c3aed", "#0891b2", "#dc2626", "#65a30d"];
    P[i % P.len()]
}

/// A tooltip: when, where, what.
pub fn describe(o: &Occurrence) -> String {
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

// The picker shows an inclusive calendar day. Timed events with a TZID
// store the corresponding end of day in UTC, which may be a different date.
pub fn repeat_until(date: Date, zone: Option<Tz>) -> String {
    zone.and_then(|tz| cal::at_local(tz, date.at(23, 59, 59, 0)))
        .map(|end| end.instant.strftime("%Y%m%dT%H%M%SZ").to_string())
        .unwrap_or_else(|| date.strftime("%Y%m%d").to_string())
}

pub fn repeat_day(value: &str, zone: Tz) -> Option<Date> {
    if value.ends_with('Z') {
        let utc = DateTime::strptime("%Y%m%dT%H%M%SZ", value).ok()?;
        return Some(zone.display(Tz::UTC.strict(utc)?).date());
    }
    Date::strptime("%Y%m%d", value.get(..8)?).ok()
}

pub fn pattern_description(rule: &str, zone: Tz) -> String {
    let Some(mut fields) = thurn_ical::ical::RRule::parse(rule) else { return rule.to_string() };
    if let Some(end) = fields.get("UNTIL").and_then(|v| repeat_day(v, zone)) {
        fields.set("UNTIL", end.strftime("%Y%m%d"));
    } else if fields.count().is_none() {
        return format!("{} · No end date", cal::describe_rule(rule));
    }
    cal::describe_rule(&fields.to_string())
}

#[test]
fn repeat_includes_last_evening_in_event_zone() {
    let date = jiff::civil::date(2026, 3, 8);
    let zone = cal::zone("America/Los_Angeles");
    assert_eq!(repeat_until(date, None), "20260308");
    let until = repeat_until(date, Some(zone));
    assert_eq!(until, "20260309T065959Z");
    let rule = format!("FREQ=DAILY;UNTIL={until}");
    assert!(pattern_description(&rule, zone).ends_with("until 8 Mar 2026"));
    let late = date.at(22, 0, 0, 0);
    assert_eq!(cal::preview_rule(&rule, late, late, zone).unwrap(), [late]);
}

pub fn selected_repeat(index: u32, custom: &Option<String>) -> Repeat {
    match index {
        1 => Repeat::Daily,
        2 => Repeat::Weekly,
        3 => Repeat::Monthly,
        4 => Repeat::Yearly,
        5 => custom.clone().map(Repeat::Custom).unwrap_or(Repeat::Keep),
        _ => Repeat::Never,
    }
}

pub fn response_address(cfg: &Config, calendar: &Calendar, graph: bool, mine: Option<&(String, Addr)>) -> String {
    if graph && let Ok(acct) = cfg.pim_account(&calendar.account) {
        return format!("{} (Microsoft 365)", if acct.user().is_empty() { acct.label() } else { acct.user() });
    }
    mine.map_or_else(|| "No matching identity".into(), |(_, m)| m.email.clone())
}

pub fn meeting_notice(obj: &Object, occ: &Occurrence, calendar: &Calendar) -> String {
    let mut note = format!("{} · {}", calendar.name, occ.start.strftime(&format!("%a %-d %b %Y {}", hm())));
    if occ.meeting {
        note.push_str(if graph_calendar::is_graph(calendar) && graph_calendar::exchange_meeting(obj) {
            "\nMicrosoft 365 may notify meeting participants automatically."
        } else {
            "\nThurn sends no meeting email unless you explicitly choose to send."
        });
    }
    note
}

/// Your identities to send from: (account, address); patterns left out.
pub fn identities(cfg: &Config) -> Vec<(String, Addr)> {
    cfg.mail_accounts()
        .flat_map(|a| a.identities.iter().filter(|i| !i.address.contains('*')).map(move |i| (a.name.clone(), Addr { name: i.name.clone(), email: i.address.clone() })))
        .collect()
}

/// The alert choices: (label, minutes before the start).
pub const ALERTS: [(&str, Option<i64>); 10] = [
    ("None", None),
    ("At time of event", Some(0)),
    ("5 minutes before", Some(5)),
    ("10 minutes before", Some(10)),
    ("15 minutes before", Some(15)),
    ("30 minutes before", Some(30)),
    ("1 hour before", Some(60)),
    ("2 hours before", Some(120)),
    ("1 day before", Some(1440)),
    ("2 days before", Some(2880)),
];

/// When an invitation takes place, in local time.
pub fn invitation_time(inv: &Invite) -> String {
    match (inv.start, inv.end) {
        (Some(s), Some(e)) if inv.all_day => {
            let last = e.date().yesterday().unwrap_or(s.date());
            if last > s.date() { format!("{} – {}", s.strftime("%a %-d %b"), last.strftime("%a %-d %b %Y")) } else { s.strftime("%a %-d %b %Y, all day").to_string() }
        }
        (Some(s), _) if inv.all_day => s.strftime("%a %-d %b %Y, all day").to_string(),
        (Some(s), end) => {
            let start = s.in_zone(cal::Tz::LOCAL);
            let mut text = start.strftime("%a %-d %b %Y %H:%M").to_string();
            if let Some(end) = end {
                let end = end.in_zone(cal::Tz::LOCAL);
                let format = if end.date() == start.date() { "–%H:%M" } else { " – %a %-d %b %Y %H:%M" };
                if start.strftime("%Z").to_string() != end.strftime("%Z").to_string() {
                    text.push_str(&start.strftime(" %Z").to_string());
                }
                text.push_str(&end.strftime(format).to_string());
                text.push_str(&end.strftime(" %Z").to_string());
            } else {
                text.push_str(&start.strftime(" %Z").to_string());
            }
            text
        }
        _ => String::new(),
    }
}

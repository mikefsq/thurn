//! Expand just the regular slots. Thurn retains the original components for
//! lossless edits and applies RDATE, exclusions and detached VEVENTs by instant.
use super::{Tz, When};
use anyhow::{Result, ensure};
use calcard_next::{
    common::PartialDateTime,
    icalendar::{
        ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarFrequency as Frequency, ICalendarProperty,
        ICalendarRecurrenceRule, ICalendarValue,
    },
};
use jiff::{SignedDuration, Timestamp, civil};

pub(crate) struct Rule {
    start: When,
    rule: ICalendarRecurrenceRule,
    pub until: Option<Timestamp>,
}

impl Rule {
    pub fn new(value: &str, start: When) -> Option<Self> {
        // calcard exposes its RRULE parser through the iCalendar parser.
        let fields = thurn_dav::ical::RRule::parse(value)?;
        let (count, interval) = (fields.count(), fields.interval());
        let calendar = ICalendar::parse(format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nRRULE:{value}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        ))
        .ok()?;
        let mut rule = calendar
            .components
            .into_iter()
            .flat_map(|c| c.entries)
            .flat_map(|p| p.values)
            .find_map(|v| match v {
                ICalendarValue::RecurrenceRule(rule) => Some(*rule),
                _ => None,
            })?;
        if rule.interval != interval || rule.count != count || (count.is_some() && rule.until.is_some()) {
            return None;
        }
        // Convert the inclusive bound once, before moving the iteration origin.
        // Graph commonly supplies just a date even for a timed meeting.
        let until = match rule.until.take() {
            None => None,
            Some(end) => {
                let dt = end.to_date_time()?;
                let local = if end.hour.is_none() {
                    dt.date_time.date().at(23, 59, 59, 0)
                } else {
                    dt.date_time
                };
                Some(match dt.offset {
                    Some(offset) => offset.to_timestamp(local).ok()?,
                    None => start.zone().resolve(local)?,
                })
            }
        };
        Some(Self { start, rule, until })
    }

    pub fn yearly(&self) -> bool {
        self.rule.freq == Frequency::Yearly
    }

    // Jump by whole wall-clock intervals. Leave a day for timezone transitions
    // and never move the origin of rules that depend on their sequence number.
    fn origin(&self, lo: Timestamp) -> civil::DateTime {
        let zone = self.start.zone();
        let first = self.start.local(zone);
        if self.rule.count.is_some() || !self.rule.bysetpos.is_empty() {
            return first;
        }
        let unit = match self.rule.freq {
            Frequency::Secondly => 1,
            Frequency::Minutely => 60,
            Frequency::Hourly => 3600,
            _ => return first,
        };
        let step = unit * i64::from(self.rule.interval.unwrap_or(1));
        let distance = first.duration_until(zone.rules().to_datetime(lo)).as_secs();
        let steps = (distance - 86_400) / step;
        if steps < 1000 {
            return first;
        }
        first
            .checked_add(SignedDuration::from_secs(steps * step))
            .unwrap_or(first)
    }

    pub fn between(&self, lo: Timestamp, hi: Timestamp, limit: usize) -> Result<Vec<Timestamp>> {
        let hi = self
            .until
            .and_then(|u| u.checked_add(SignedDuration::from_secs(1)).ok())
            .map_or(hi, |end| end.min(hi));
        if hi <= lo || hi <= self.start.instant() {
            return Ok(Vec::new());
        }
        let origin = Tz::UTC
            .resolve(self.origin(lo))
            .ok_or_else(|| anyhow::anyhow!("invalid recurrence origin"))?;
        let mut event = ICalendarComponent::new(ICalendarComponentType::VEvent);
        event.add_property(
            ICalendarProperty::Dtstart,
            PartialDateTime::from_naive_timestamp(origin.as_second()),
        );
        let mut rule = self.rule.clone();
        // The window limit counts only returned dates. Also bound work before
        // the window for input from untrusted invites and subscribed feeds.
        let budget = 100_000.max(limit.min(1_000_001) as u32);
        rule.count = Some(rule.count.unwrap_or(budget).min(budget));
        event.add_property(ICalendarProperty::Rrule, rule);
        let calendar = ICalendar {
            components: vec![event],
        };
        let expanded = calendar.expand_dates_between(self.start.zone().rules(), lo, hi, limit);
        ensure!(expanded.errors.is_empty(), "invalid recurrence: {:?}", expanded.errors);
        Ok(expanded.events.into_iter().map(|e| e.start.timestamp()).collect())
    }
}

use super::Date;

/// Preview regular slots, retaining the original start for counted series.
/// Exclusions and moved occurrences are shown separately in the calendar.
pub fn preview_rule(rule: &str, start: civil::DateTime, from: civil::DateTime, zone: Tz) -> Option<Vec<civil::DateTime>> {
    let first = When::At(zone.strict(start)?, zone);
    let r = Rule::new(rule, first)?;
    let lo = zone.strict(from)?;
    let hi = lo.checked_add(SignedDuration::from_hours(24 * 366 * 20)).unwrap_or(Timestamp::MAX);
    Some(r.between(lo, hi, 3).ok()?.into_iter().take(3).map(|t| zone.display(t).datetime()).collect())
}

#[test]
fn preview_counts_from_master_and_keeps_wall_time() {
    let start = civil::date(2026, 3, 1).at(9, 0, 0, 0);
    let next = civil::date(2026, 3, 8).at(9, 0, 0, 0);
    let tz = super::zone("America/New_York");
    assert_eq!(preview_rule("FREQ=WEEKLY;COUNT=2", start, next, tz).unwrap(), [next]);
    assert_eq!(preview_rule("FREQ=WEEKLY", start, start, tz).unwrap().len(), 3);
    assert_eq!(preview_rule("FREQ=WEEKLY;UNTIL=20260305", start, start, tz).unwrap(), [start]);
}

/// A repeat rule in words: "Every 2 weeks on Mon, Wed, 10 times".
pub fn describe_rule(rule: &str) -> String {
    let mut freq = "";
    let (mut interval, mut count, mut until, mut byday, mut bymonthday) = (1, None, None, String::new(), None);
    let Some(fields) = thurn_dav::ical::RRule::parse(rule) else { return rule.into() };
    for (k, v) in fields.fields() {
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

#[test]
fn conversion_stays_at_parser_boundaries() {
    fn check(dir: &std::path::Path) {
        for file in std::fs::read_dir(dir).unwrap() {
            let p = file.unwrap().path();
            if p.is_dir() { check(&p); }
            else if p.extension().is_some_and(|e| e == "rs") &&
                !["model/calendar/recurrence.rs", "model/calendar/zone.rs", "jmap_calendar.rs", "jmap_contacts.rs"].iter().any(|s| p.ends_with(s)) {
                assert!(!std::fs::read_to_string(&p).unwrap().contains("calcard_next::"), "{}", p.display());
            }
        }
    }
    check(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
}

pub const DAY_CODES: [(&str, &str); 7] = [("MO", "Mon"), ("TU", "Tue"), ("WE", "Wed"), ("TH", "Thu"), ("FR", "Fri"), ("SA", "Sat"), ("SU", "Sun")];
pub const NTH: [(i32, &str); 5] = [(1, "first"), (2, "second"), (3, "third"), (4, "fourth"), (-1, "last")];

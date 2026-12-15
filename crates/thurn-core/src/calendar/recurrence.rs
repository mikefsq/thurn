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

pub(super) struct Rule {
    start: When,
    rule: ICalendarRecurrenceRule,
    pub until: Option<Timestamp>,
}

impl Rule {
    pub fn new(value: &str, start: When) -> Option<Self> {
        // calcard exposes its RRULE parser through the iCalendar parser.
        if value.contains(['\r', '\n']) {
            return None;
        }
        // The lenient parser takes absolute values, narrows integers and
        // discards zero. A malformed COUNT must never become unlimited.
        let mut count = None;
        let mut interval = None;
        for field in value.split(';') {
            let (name, raw) = field.split_once('=')?;
            if name.eq_ignore_ascii_case("COUNT") {
                let n = raw.parse::<u32>().ok()?;
                if n == 0 || count.replace(n).is_some() {
                    return None;
                }
            } else if name.eq_ignore_ascii_case("INTERVAL") {
                let n = raw.parse::<u16>().ok()?;
                if n == 0 || interval.replace(n).is_some() {
                    return None;
                }
            }
        }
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

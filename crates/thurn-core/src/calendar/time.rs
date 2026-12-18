use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum When {
    Date(civil::Date),
    At(Timestamp, Tz),
}

fn parse_date(value: &str) -> Option<When> {
    let d = civil::Date::strptime("%Y%m%d", value.trim()).ok()?;
    When::date(d)
}

pub(super) fn parse_stamp(value: &str, tz: Tz) -> Option<When> {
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

pub(super) fn tzid_of(p: &Prop) -> Option<String> {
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
    pub(super) fn date(d: civil::Date) -> Option<Self> {
        Tz::UTC.resolve(d.at(0, 0, 0, 0))?;
        Some(Self::Date(d))
    }

    pub(super) fn zone(self) -> Tz {
        match self { Self::Date(_) => Tz::UTC, Self::At(_, z) => z }
    }

    pub(super) fn instant(self) -> Timestamp {
        match self {
            Self::At(t, _) => t,
            Self::Date(d) => Tz::UTC.resolve(d.at(0, 0, 0, 0)).expect("valid calendar date"),
        }
    }

    pub(super) fn local(self, tz: Tz) -> civil::DateTime {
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

/// The values of an EXDATE/RDATE line (may hold several, comma separated).
pub(super) fn stamps(p: &Prop) -> Vec<When> {
    let tz = Component::param(p, "TZID").map(zone).unwrap_or(Tz::LOCAL);
    let date = Component::param(p, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE"));
    p.value
        .split(',')
        .filter_map(|v| if date { parse_date(v.trim()) } else { parse_stamp(v, tz) })
        .collect()
}

pub(super) fn date_values(p: &Prop) -> Result<Vec<When>> {
    let values = stamps(p);
    anyhow::ensure!(values.len() == p.value.split(',').count(), "cannot edit unsupported {} value", p.name);
    Ok(values)
}

/// The first day of the week holding `d` (Monday).
pub fn week_start(d: Date) -> Date {
    d - d.weekday().to_monday_zero_offset().days()
}

#[cfg(test)]
mod tests;

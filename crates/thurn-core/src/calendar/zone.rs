//! One source of timezone rules for calendar data, editors and display.
//! Jiff checks system zoneinfo first, with calcard's bundled tzdb as fallback.
use super::*;
pub(super) use calcard_next::common::timezone::IanaTz;
use jiff::{SignedDuration, Timestamp, civil, tz};
use std::{
    cmp::Ordering,
    ops::{Add, Sub},
};

/// A copyable zone for the UI. Floating calendar times follow the computer's zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tz(Option<IanaTz>);

impl Tz {
    pub const LOCAL: Self = Self(None);
    pub const UTC: Self = Self(Some(IanaTz::UTC));

    pub(super) fn named(id: &str) -> Option<Self> {
        IanaTz::from_name(id).map(|z| Self(Some(z)))
    }

    pub fn name(self) -> &'static str {
        self.0.map_or("Local", |z| z.name())
    }

    pub fn is_local(self) -> bool {
        self.0.is_none()
    }

    pub fn rules(self) -> tz::TimeZone {
        self.0.map_or_else(tz::TimeZone::system, |z| z.time_zone())
    }

    pub(crate) fn resolve(self, local: civil::DateTime) -> Option<Timestamp> {
        // RFC 5545 uses the earlier offset in a fold and the pre-transition
        // offset in a gap, including changes smaller or larger than an hour.
        self.rules().to_ambiguous_timestamp(local).compatible().ok()
    }

    /// For user-entered times, reject gaps and choose the first instant in a fold.
    pub fn strict(self, local: civil::DateTime) -> Option<Timestamp> {
        let value = self.rules().to_ambiguous_timestamp(local);
        if matches!(value.offset(), tz::AmbiguousOffset::Gap { .. }) {
            return None;
        }
        value.earlier().ok()
    }

    pub fn now(self) -> CalendarTime {
        self.display(Timestamp::now())
    }

    pub fn display(self, instant: Timestamp) -> CalendarTime {
        CalendarTime {
            instant,
            zone: self,
        }
    }
}

pub fn local_zone() -> Option<Tz> {
    Tz::named(tz::TimeZone::system().iana_name()?)
}

pub fn zone_names() -> Vec<&'static str> {
    IanaTz::all().map(|z| z.name()).collect()
}

pub fn at_local(zone: Tz, local: civil::DateTime) -> Option<CalendarTime> {
    zone.resolve(local).map(|t| zone.display(t))
}

/// A copyable calendar instant that remembers whether the view follows the
/// system zone. Equality, ordering and elapsed time depend only on the instant.
#[derive(Clone, Copy, Debug)]
pub struct CalendarTime {
    pub instant: Timestamp,
    pub zone: Tz,
}

impl CalendarTime {
    pub fn in_zone(self, zone: Tz) -> Self {
        zone.display(self.instant)
    }

    pub fn datetime(self) -> civil::DateTime {
        self.zone.rules().to_datetime(self.instant)
    }

    pub fn date(self) -> civil::Date {
        self.datetime().date()
    }

    pub fn strftime(self, format: &str) -> jiff::fmt::strtime::Display<'_> {
        self.instant.to_zoned(self.zone.rules()).strftime(format)
    }

    pub fn checked_add(self, delta: SignedDuration) -> Option<Self> {
        Some(self.zone.display(self.instant.checked_add(delta).ok()?))
    }

    pub fn checked_sub(self, delta: SignedDuration) -> Option<Self> {
        Some(self.zone.display(self.instant.checked_sub(delta).ok()?))
    }
}

impl PartialEq for CalendarTime {
    fn eq(&self, other: &Self) -> bool {
        self.instant == other.instant
    }
}
impl Eq for CalendarTime {}
impl PartialOrd for CalendarTime {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for CalendarTime {
    fn cmp(&self, other: &Self) -> Ordering {
        self.instant.cmp(&other.instant)
    }
}
impl Add<SignedDuration> for CalendarTime {
    type Output = Self;
    fn add(self, rhs: SignedDuration) -> Self {
        self.zone.display(self.instant + rhs)
    }
}
impl Sub<SignedDuration> for CalendarTime {
    type Output = Self;
    fn sub(self, rhs: SignedDuration) -> Self {
        self.zone.display(self.instant - rhs)
    }
}
impl Sub for CalendarTime {
    type Output = SignedDuration;
    fn sub(self, rhs: Self) -> SignedDuration {
        self.instant.duration_since(rhs.instant)
    }
}

/// Map Exchange time zone names using CLDR windowsZones.
pub(super) fn windows_zone(name: &str) -> Option<&'static str> {

    super::windows_zones::WINDOWS_ZONES.iter().find(|(w, _)| w.eq_ignore_ascii_case(name.trim())).map(|(_, z)| *z)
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

pub(super) fn parse_offset(s: &str) -> Option<i32> {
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
pub(super) fn onset(part: &Component, year: i16) -> Option<(Timestamp, i32)> {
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
pub(super) fn match_vtimezone(vtz: &Component) -> Option<&'static str> {
    let year = Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC).year();
    let std = vtz.children_named("STANDARD").find_map(|p| onset(p, year));
    let dst = vtz.children_named("DAYLIGHT").find_map(|p| onset(p, year));
    let std_off = std.map(|x| x.1).or_else(|| vtz.children_named("STANDARD").next().and_then(|p| parse_offset(&p.text("TZOFFSETTO"))))?;
    let canonical = |n: &str| ["America/", "Europe/", "Asia/", "Africa/", "Australia/", "Pacific/", "Atlantic/", "Indian/"].iter().any(|p| n.starts_with(p));
    let mid = |m| Tz::UTC.resolve(civil::date(year, m, 15).at(0, 0, 0, 0)).unwrap();
    zone::IanaTz::all().filter(|z| canonical(z.name())).find(|z| {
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
pub(super) fn normalize_zones(root: &mut Component) {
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

#[cfg(test)]
mod tests;

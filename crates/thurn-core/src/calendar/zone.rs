//! One source of timezone rules for calendar data, editors and display.
//! Jiff checks system zoneinfo first, with calcard's bundled tzdb as fallback.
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

//! Time rules for calendar data.
use crate::ical::{self, Component};
use crate::vcard::Prop;
use anyhow::{Context, Result};
use jiff::civil::{Date, Time};
use jiff::{SignedDuration, Timestamp, ToSpan, civil};
pub mod recurrence;
pub use recurrence::{DAY_CODES, NTH, describe_rule, preview_rule};
mod time;
pub use time::*;
mod windows_zones;
mod zone;
pub use zone::*;

/// Resolve embedded timezone definitions when reading iCalendar text.
pub fn parse_ical(text: &str) -> Option<Component> {
    let mut c = ical::parse(text)?;
    normalize_zones(&mut c);
    Some(c)
}

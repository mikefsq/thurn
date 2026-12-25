//! Write event edits. Every call blocks. Run it on a worker.
use crate::{Paths, calendar::{self as cal, Calendar, CalendarTime, Edit, Object, Occurrence}, compose::Addr, config::{Account, Config}, send::block_on};
use thurn_pim::invite;

/// The mail account and address that invite, and the guests.
pub type Guests = (String, Addr, Vec<Addr>);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Scope { One, Following, Series }

/// After saving: the invitees set (from your chosen address), and the
/// invitations sent if asked. `done`: what the save said.
pub(crate) fn then_people(cfg: &Config, paths: &crate::Paths, c: &Calendar, url: &str, people: &Option<Guests>, send: bool, done: String) -> Result<String, String> {
    let Some((acct, from, list)) = people else { return Ok(done) };
    let r = (|| -> anyhow::Result<String> {
        use anyhow::Context;
        let store = crate::store::Store::open(paths)?;
        let o = cal::lookup(&store, std::slice::from_ref(c), cal::Lookup::Url(url))?.into_iter().next().context("Saved event not found")?;
        let uid = o.ical.children_named("VEVENT").next().map(|e| e.text("UID")).unwrap_or_default();
        if let Some(sent) = crate::send::block_on(invite::organize(cfg, paths, c, &o, &uid, acct, from, list, send && !list.is_empty()))? {
            return Ok(format!("{done}; {sent}"));
        }
        Ok(done)
    })();
    r.map_err(|e| format!("Saved, but: {e:#}"))
}

/// One calendar an edit goes to.
#[derive(Clone)]
pub struct Target {
    pub cfg: Config,
    pub paths: Paths,
    pub account: Account,
    pub calendar: Calendar,
}

fn text(e: anyhow::Error) -> String { format!("{e:#}") }

impl Target {
    pub fn create(&self, edit: &Edit, people: &Option<Guests>, send: bool) -> Result<String, String> {
        let url = block_on(cal::create(&self.account, &self.paths, &self.calendar, edit)).map_err(text)?;
        then_people(&self.cfg, &self.paths, &self.calendar, &url, people, send, format!("Added {}", edit.summary))
    }

    pub fn update(&self, obj: &Object, occ: &Occurrence, mut edit: Edit, scope: Scope, people: &Option<Guests>, send: bool) -> Result<String, String> {
        let (acct, paths, calendar) = (&self.account, &self.paths, &self.calendar);
        let name = edit.summary.clone();
        match scope {
            Scope::One => {
                block_on(cal::update_one(acct, paths, calendar, obj, occ, &edit)).map_err(text)?;
                Ok(format!("Saved {name} (this occurrence)"))
            }
            Scope::Following => {
                block_on(cal::update_following(acct, paths, calendar, obj, occ, &edit)).map_err(text)?;
                Ok(format!("Saved {name} (this and following)"))
            }
            Scope::Series => {
                if occ.recurring { cal::anchor_series_edit(obj, occ, &mut edit); }
                block_on(cal::update(acct, paths, calendar, obj, &occ.uid, &edit)).map_err(text)?;
                then_people(&self.cfg, paths, calendar, &obj.url, people, send, format!("Saved {name}"))
            }
        }
    }

    /// Move the entire series to another calendar.
    pub fn move_to(&self, to: &Self, obj: &Object, uid: &str, series: &Edit, people: &Option<Guests>, send: bool) -> Result<String, String> {
        let url = block_on(cal::move_to(&self.account, &to.account, &self.paths, &self.calendar, &to.calendar, obj, uid, Some(series))).map_err(text)?;
        then_people(&self.cfg, &self.paths, &to.calendar, &url, people, send, format!("Moved {} to {}", series.summary, to.calendar.name))
    }

    /// Change only the time, after a drag. None means an event without repeats.
    pub fn reschedule(&self, obj: &Object, occ: &Occurrence, edit: &Edit, scope: Option<Scope>, (start, end): (CalendarTime, CalendarTime), zone: cal::Tz) -> Result<String, String> {
        let (acct, paths, calendar) = (&self.account, &self.paths, &self.calendar);
        let name = &occ.summary;
        match scope {
            None => block_on(cal::update(acct, paths, calendar, obj, &occ.uid, edit)).map(|_| format!("Moved {name}")),
            Some(Scope::One) => block_on(cal::update_one(acct, paths, calendar, obj, occ, edit)).map(|_| format!("Moved {name} (this time)")),
            Some(Scope::Following) => block_on(cal::update_following(acct, paths, calendar, obj, occ, edit)).map(|_| format!("Moved {name} (from this time on)")),
            Some(Scope::Series) => {
                let wall = |t: CalendarTime| t.in_zone(zone).datetime();
                let delta = wall(start).duration_since(wall(occ.start));
                let duration = wall(end).duration_since(wall(start));
                let len = (duration != wall(occ.end).duration_since(wall(occ.start))).then_some(duration);
                block_on(cal::shift_series(acct, paths, calendar, obj, &occ.uid, delta, len)).map(|_| format!("Moved {name} (every time)"))
            }
        }.map_err(text)
    }
}

/// Which parts of a repeating event this edit can change, and why not all.
pub fn scopes(series_only: bool, repeat_changed: bool, has_guests: bool) -> (&'static [Scope], Option<&'static str>) {
    if series_only {
        (&[Scope::Series], Some("Moving calendars or changing guests affects the entire series."))
    } else if repeat_changed {
        (&[Scope::Following, Scope::Series], Some("A repeat pattern applies to multiple dates."))
    } else {
        (&[Scope::One, Scope::Following, Scope::Series],
            has_guests.then_some("Only Entire Series offers to send invitations. Other choices keep the guest list unchanged."))
    }
}

/// Preserve the event's wall clock and zone when dragging across days.
pub fn shifted(occ: &Occurrence, day: jiff::civil::Date) -> Option<(CalendarTime, CalendarTime)> {
    let by = day - occ.start.date();
    if by.is_zero() {
        return None;
    }
    let zone = occ.tzid.as_deref().map_or(occ.start.zone, cal::zone);
    let moved = |t: CalendarTime| cal::at_local(zone, t.in_zone(zone).datetime() + by);
    Some((moved(occ.start)?, moved(occ.end)?))
}

/// All-day end dates in the editor are inclusive. Calendar times use exclusive ends.
pub fn reschedule_edit(
    occ: &Occurrence,
    start: CalendarTime,
    end: CalendarTime,
    display: cal::Tz,
    default_zone: Option<String>,
) -> (Edit, cal::Tz) {
    use jiff::civil::Time;
    let zone = occ.tzid.as_deref().map_or(display, cal::zone);
    let (from, to) = if occ.all_day {
        (
            start.date().to_datetime(Time::MIN),
            super::layout::last_day(end)
                .max(start.date())
                .to_datetime(Time::MIN),
        )
    } else {
        (start.in_zone(zone).datetime(), end.in_zone(zone).datetime())
    };
    let edit = Edit {
        summary: occ.summary.clone(),
        location: occ.location.clone(),
        description: occ.description.clone(),
        all_day: occ.all_day,
        start: from,
        end: to,
        repeat: cal::Repeat::Keep,
        tz: occ.tzid.clone().or(default_zone),
        ..Default::default()
    };
    (edit, zone)
}

//! Positions of events in the day, week and month views.
use crate::{calendar::{self as cal, CalendarTime, Occurrence}, config::CalendarPrefs};
use jiff::{ToSpan, civil::{Date, Time}};

/// Times snap to quarter hours when dragging.
pub const SNAP: i64 = 15;

/// Minimum clickable height for short or zero-duration events, measured in minutes.
pub(crate) const MIN_EVENT_MINUTES: i64 = 20;

#[derive(Clone)]
pub enum Drag {
    /// Offset from event start to the pointer in minutes, preserving the grab position during a
    /// drag.
    Move { occ: Occurrence, grab: i64 },
    Resize { occ: Occurrence },
    Create { day: usize, at: i64 },
}

/// Where a drag would put things: (day column, start and end minutes).
#[derive(Clone, Copy)]
pub struct Ghost {
    pub day: usize,
    pub start: i64,
    pub end: i64,
}

impl Drag {
    /// Where the drag puts the event, with the pointer at this day column and minute.
    pub fn ghost(self, day: usize, at: i64, days: &[Date]) -> Ghost {
        match self {
            Drag::Move { occ, grab } => {
                let len = occ.end.datetime().duration_since(occ.start.datetime()).as_mins().max(SNAP);
                let start = ((at - grab).clamp(0, 24 * 60 - SNAP)) / SNAP * SNAP;
                Ghost { day, start, end: start + len }
            }
            Drag::Resize { occ } => {
                let d0 = occ.start.date();
                let col = days.iter().position(|x| *x == d0).unwrap_or(0);
                let start = wall_minutes(occ.start, d0);
                Ghost { day: col, start, end: (at + SNAP).max(start + SNAP) }
            }
            Drag::Create { day: d0, at: a0 } => {
                let (s, e) = if at >= a0 { (a0, at + SNAP) } else { (at, a0 + SNAP) };
                Ghost { day: d0, start: s, end: e }
            }
        }
    }
}

pub fn last_day(exclusive_end: CalendarTime) -> Date {
    let end = exclusive_end.date();
    end.yesterday().unwrap_or(end)
}

pub fn wall_minutes(at: CalendarTime, day: Date) -> i64 {
    at.datetime().duration_since(day.to_datetime(Time::MIN)).as_mins()
}

/// Assign overlapping timed events to lanes using minutes since midnight.
pub fn day_layout(spans: &[(i64, i64)]) -> Vec<(usize, i64, i64, usize, usize)> {
    let mut out: Vec<(usize, i64, i64, usize, usize)> = spans
        .iter()
        .enumerate()
        .map(|(k, &(s, e))| {
            let s = s.clamp(0, 24 * 60 - MIN_EVENT_MINUTES);
            (k, s, e.max(s + MIN_EVENT_MINUTES), 0, 1)
        })
        .collect();
    out.sort_by_key(|p| (p.1, std::cmp::Reverse(p.2)));
    // Use the same column width for all events in a group of overlapping times.
    let mut lanes: Vec<i64> = vec![];
    let (mut group_start, mut group_end) = (0, i64::MIN);
    for k in 0..out.len() {
        let (s, e) = (out[k].1, out[k].2);
        if s >= group_end {
            let n = lanes.len();
            out[group_start..k].iter_mut().for_each(|p| p.4 = n);
            lanes.clear();
            group_start = k;
        }
        let lane = lanes.iter().position(|free| *free <= s).unwrap_or_else(|| {
            lanes.push(0);
            lanes.len() - 1
        });
        lanes[lane] = e;
        out[k].3 = lane;
        group_end = group_end.max(e);
    }
    let n = lanes.len().max(1);
    out[group_start..].iter_mut().for_each(|p| p.4 = n);
    out
}

/// The first day of the week holding `d` (Monday, or Sunday by setting).
pub fn week_start(prefs: &CalendarPrefs, d: Date) -> Date {
    if prefs.sunday_first() {
        d - i64::from(d.weekday().to_sunday_zero_offset()).days()
    } else {
        cal::week_start(d)
    }
}

pub fn weekday_names(prefs: &CalendarPrefs, short: bool) -> Vec<&'static str> {
    let mut v = if short { vec!["M", "T", "W", "T", "F", "S", "S"] } else { vec!["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] };
    if prefs.sunday_first() {
        v.rotate_right(1);
    }
    v
}

#[test]
fn displayed_calendar_days_across_dst() {
    let tz = cal::zone("America/Los_Angeles");
    for day in [(2026, 3, 8), (2026, 11, 1)] {
        let date = Date::new(day.0, day.1, day.2).unwrap();
        let end = cal::midnight(tz, date.tomorrow().unwrap());
        assert_eq!(last_day(end), date);
        assert_eq!(wall_minutes(end, date), 1440);
        let noon = cal::at_local(tz, date.at(12, 0, 0, 0)).unwrap();
        assert_eq!(wall_minutes(noon, date), 720);
    }
}

#[test]
fn short_events_get_room() {
    // Cover events shorter than the minimum visible height.
    let l = day_layout(&[(540, 540), (550, 555), (560, 600)]);
    assert_eq!(l[0], (0, 540, 560, 0, 2));
    assert_eq!(l[1], (1, 550, 570, 1, 2));
    assert_eq!(l[2], (2, 560, 600, 0, 2));
    // Adjacent display boxes can use the full column width.
    let l = day_layout(&[(600, 600), (620, 620)]);
    assert_eq!(l, vec![(0, 600, 620, 0, 1), (1, 620, 640, 0, 1)]);
    // Keep the minimum display height within the day boundary.
    assert_eq!(day_layout(&[(1440, 1440)]), vec![(0, 1420, 1440, 0, 1)]);
}

#[test]
fn drags_snap_and_keep_a_positive_length() {
    let day = Date::constant(2026, 6, 1);
    let ical = thurn_ical::ical::parse("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:one\r\nDTSTART:20260601T100000\r\nDTEND:20260601T110000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").unwrap();
    let object = cal::Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: String::new(), etag: String::new(), ical };
    let occ = cal::occurrences(&[object], cal::midnight(cal::Tz::LOCAL, day), cal::midnight(cal::Tz::LOCAL, day.tomorrow().unwrap())).remove(0);
    let span = |g: Ghost| (g.day, g.start, g.end);
    let days = [day.yesterday().unwrap(), day];
    // Grabbed 20 minutes into the event.
    assert_eq!(span(Drag::Move { occ: occ.clone(), grab: 20 }.ghost(0, 720, &days)), (0, 690, 750));
    assert_eq!(span(Drag::Move { occ: occ.clone(), grab: 20 }.ghost(0, 0, &days)).1, 0);
    assert_eq!(span(Drag::Resize { occ }.ghost(0, 60, &days)), (1, 600, 615));
    // Drawing upwards starts at the pointer.
    assert_eq!(span(Drag::Create { day: 1, at: 600 }.ghost(0, 540, &days)), (1, 540, 615));
}

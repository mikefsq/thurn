//! Shared work reservations and meeting deadlines. Times use the local calendar zone.
use super::*;
use availability::{Period, boundary, by_event, gaps, slots};
use cal::{Occurrence, TaskBinding, WorkBlock};

pub fn upcoming(mut events: Vec<Occurrence>, first: Date, now: Timestamp) -> Vec<Occurrence> {
    events.retain(|e| {
        if e.all_day {
            e.start.date() >= first
        } else {
            e.start.instant > now
        }
    });
    events.sort_by_key(|e| e.start.instant);
    events
}

pub fn busy(events: &[Occurrence], items: &[TaskItem], current: &TaskBinding) -> Vec<Period> {
    let mut periods: Vec<_> = events
        .iter()
        .filter(|e| e.busy)
        .map(|e| (e.start.instant, e.end.instant))
        .chain(
            items
                .iter()
                .filter(|r| !r.finished() && r.task.binding.id != current.id)
                .filter_map(|r| r.work_block()?.bounds()),
        )
        .collect();
    periods.sort_unstable();
    periods
}

pub fn work_bounds(
    model: &Model,
    parent: Option<&TaskBinding>,
    start: Option<&TaskDate>,
    deadline: Option<&TaskDate>,
    now: Timestamp,
) -> Period {
    let earliest = start
        .and_then(|d| boundary(d, false))
        .unwrap_or(now)
        .max(now);
    let mut limit = deadline
        .and_then(|d| boundary(d, true))
        .unwrap_or(Timestamp::MAX);
    if let Some(parent) = parent
        && let Some(i) = model
            .items
            .iter()
            .position(|r| r.task.binding.id == parent.id)
        && let Some((_, j)) = model.context[i].dates.deadline
        && let Some(at) = model.items[j]
            .task
            .deadline
            .as_ref()
            .and_then(|d| boundary(d, true))
    {
        limit = limit.min(at);
    }
    (earliest, limit)
}

pub struct Day {
    pub date: Date,
    pub free: Vec<Period>,
    pub starts: Vec<WorkBlock>,
}

pub(super) fn working_day(date: Date, hours: (u32, u32), bounds: Period) -> Result<Period> {
    let (from, to) = hours;
    ensure!(
        from < to && to <= 24,
        "Check your working hours in Calendar settings."
    );
    let hour = |h: u32| {
        cal::Tz::LOCAL.resolve(date.at(0, 0, 0, 0).checked_add(i64::from(h).hours()).ok()?)
    };
    // A missing clock hour must not suppress the rest of the week's slots.
    Ok(match (hour(from), hour(to)) {
        (Some(a), Some(b)) => (a.max(bounds.0), b.min(bounds.1)),
        _ => (bounds.0, bounds.0),
    })
}

/// Busy periods must already be sorted, as returned by [busy].
pub fn week(
    first: Date,
    hours: (u32, u32),
    bounds: Period,
    busy: &[Period],
    length: u16,
) -> Result<Vec<Day>> {
    ensure!(
        (1..=1440).contains(&length),
        "Choose a duration between 1 and 1440 minutes."
    );
    (0..7)
        .map(|i| {
            let date = first.checked_add(i.days())?;
            let mut free = gaps(working_day(date, hours, bounds)?, busy);
            free.retain(|(a, b)| {
                a.checked_add(i64::from(length).minutes())
                    .is_ok_and(|end| *b >= end)
            });
            let starts = slots(&free, length);
            Ok(Day { date, free, starts })
        })
        .collect()
}

pub fn timed_deadline(event: &Occurrence, start: Option<&TaskDate>, timed: bool) -> bool {
    timed && !event.all_day && !matches!(start, Some(TaskDate::Day(_)))
}

pub fn meeting_deadline(
    event: &Occurrence,
    start: Option<&TaskDate>,
    timed: bool,
    before: i64,
    now: Timestamp,
) -> Result<TaskDate> {
    let precise = timed_deadline(event, start, timed);
    ensure!(
        precise || !matches!(start, Some(TaskDate::Time { .. })),
        "Choose a timed event to match the task’s start time."
    );
    let due = by_event(event.start.instant, precise, before)
        .context("Meeting deadline is out of range.")?;
    let end = boundary(&due, true).context("Meeting deadline is out of range.")?;
    ensure!(
        end > now
            && start
                .and_then(|d| boundary(d, false))
                .is_none_or(|a| a < end),
        "Choose a deadline in the future and after the task starts."
    );
    Ok(due)
}

pub fn link(event: &Occurrence, due: &TaskDate, before: i64) -> cal::MeetingDeadline {
    cal::MeetingDeadline {
        calendar: event.calendar,
        uid: event.uid.clone(),
        instance: event.instance,
        start: event.start.instant.as_second(),
        timed: matches!(due, TaskDate::Time { .. }),
        before,
        expected: dates::date_text(&Some(due.clone())),
    }
}

/// Pick a week and duration without suggesting work in the past.
pub struct Window {
    pub first: Date,
    pub last: Date,
    pub minutes: u16,
}

impl Window {
    pub fn plan(
        today: Date,
        planned: Option<Date>,
        estimate: Option<u16>,
        block: Option<WorkBlock>,
        previous: Option<(Date, i32, u16)>,
    ) -> Option<Self> {
        let (first, minutes) = if let Some((first, direction, minutes)) = previous {
            (first.checked_add(direction.signum().weeks()).ok()?, minutes)
        } else {
            (
                planned.unwrap_or(today),
                estimate.or_else(|| block.map(|b| b.minutes)).unwrap_or(30),
            )
        };
        let first = first.max(today);
        Some(Self {
            first,
            last: first.checked_add(6.days()).ok()?,
            minutes: minutes.clamp(1, 1440),
        })
    }
}

pub fn ends_late(block: Option<WorkBlock>, due: Option<&TaskDate>) -> bool {
    block
        .and_then(WorkBlock::bounds)
        .zip(due.and_then(|d| boundary(d, true)))
        .is_some_and(|((_, end), limit)| end > limit)
}

#[test]
fn suggestions_respect_today_and_keep_the_selected_duration() -> Result<()> {
    let today: Date = "2026-12-25".parse()?;
    let w = Window::plan(today, Some(today - 1.day()), None, None, None).unwrap();
    assert_eq!((w.first, w.last, w.minutes), (today, today + 6.days(), 30));
    let w = Window::plan(today, None, Some(45), None, Some((today, 1, 90))).unwrap();
    assert_eq!((w.first, w.minutes), (today + 7.days(), 90));
    Ok(())
}

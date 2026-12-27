//! Daily planning uses the same visible events, task availability, working
//! hours and quarter-hour slots as Find Time. It never edits a reservation.
use super::*;
use crate::events::tasks::overlaps;
use availability::{Period, gaps, slots};

#[derive(Default, Debug)]
pub struct Workload {
    pub free_minutes: u64,
    pub unscheduled_minutes: u64,
    pub unestimated: usize,
    pub reserved: usize,
    pub gap: Option<Period>,
    pub next_event: Option<usize>,
    pub fits: Vec<usize>,
    pub conflicts: Vec<usize>,
    pub reschedule: Vec<usize>,
}

fn seconds(spans: &[Period]) -> u64 {
    spans
        .iter()
        .map(|(a, b)| (b.as_second() - a.as_second()) as u64)
        .sum()
}

pub fn today(
    m: &Model,
    prefs: &Prefs,
    now: Timestamp,
    hours: (u32, u32),
    events: &[cal::Occurrence],
) -> Result<Workload> {
    let day = cal::Tz::LOCAL.display(now).date();
    let bounds = scheduling::working_day(day, hours, (now, Timestamp::MAX))?;
    let mut busy: Vec<_> = events
        .iter()
        .filter(|e| e.busy)
        .map(|e| (e.start.instant, e.end.instant))
        .collect();
    let tomorrow = cal::midnight(cal::Tz::LOCAL, day.saturating_add(1.day())).instant;
    let mut blocks = vec![];
    for (i, row) in m.items.iter().enumerate() {
        if !row.finished()
            && let Some(span) = row.work_block().and_then(cal::WorkBlock::bounds)
            && span.1 > now
            && span.0 < tomorrow
        {
            blocks.push((i, span));
        }
    }
    // Count each minute of reserved time at most once. A meeting that takes
    // part of a block puts only the lost minutes back into unscheduled demand.
    busy.sort_unstable();
    blocks.sort_unstable_by_key(|&(_, span)| span);
    let mut previous: Option<(usize, Timestamp)> = None;
    let mut conflicts = HashSet::new();
    let mut reserved = std::collections::HashMap::new();
    for &(i, (start, end)) in &blocks {
        let mut from = start.max(now);
        if let Some((j, until)) = previous
            && from < until
        {
            conflicts.extend([i, j]);
            from = until;
        }
        if previous.is_none_or(|(_, until)| until < end) {
            previous = Some((i, end));
        }
        let deadline = m.context[i]
            .dates
            .deadline
            .and_then(|(_, owner)| {
                availability::boundary(m.items[owner].task.deadline.as_ref()?, true)
            })
            .unwrap_or(Timestamp::MAX);
        if end > deadline
            || busy
                .iter()
                .any(|&other| overlaps((start.max(now), end), other))
        {
            conflicts.insert(i);
        }
        let usable = gaps((from, end.min(deadline)), &busy);
        let elapsed = now.as_second().saturating_sub(start.as_second()).max(0);
        reserved.insert(i, (elapsed as u64 + seconds(&usable)) / 60);
    }
    busy.extend(blocks.iter().map(|&(_, span)| span));
    busy.sort_unstable();
    let free = gaps(bounds, &busy);
    let mut report = Workload {
        free_minutes: seconds(&free) / 60,
        gap: free.first().copied(),
        next_event: events
            .iter()
            .enumerate()
            .filter(|(_, e)| e.busy && !e.all_day && e.start.instant > now && e.start.date() == day)
            .min_by_key(|(_, e)| e.start.instant)
            .map(|(i, _)| i),
        ..Default::default()
    };

    // One lookup per distinct estimate, independent of the size of the backlog.
    let mut finishes = std::collections::HashMap::new();
    for (i, row) in m.items.iter().enumerate() {
        if row.finished() || !prefs.includes("Today", row) {
            continue;
        }
        let ctx = &m.context[i];
        let today = outline::matches_view("Today", row, ctx, day);
        let writable = row
            .task
            .check_edit(&m.lists[m.index(row.task.calendar)])
            .is_ok();
        if today && writable && !row.workflow.project && row.workflow.assignment.is_mine() {
            report.reschedule.push(i);
        }
        if conflicts.contains(&i) {
            report.conflicts.push(i);
        }
        if !ctx.available || ctx.unresolved || ctx.dates.planned().is_some_and(|d| d > day) {
            continue;
        }
        if let Some(&covered) = reserved.get(&i) {
            let estimate = row
                .workflow
                .estimate_minutes
                .or_else(|| row.work_block().map(|b| b.minutes));
            report.reserved += usize::from(covered > 0);
            if today {
                report.unscheduled_minutes +=
                    u64::from(estimate.unwrap_or(0)).saturating_sub(covered);
            }
            continue;
        }
        let Some(minutes) = row
            .workflow
            .estimate_minutes
            .filter(|&n| n > 0)
            .or_else(|| row.work_block().map(|b| b.minutes))
        else {
            report.unestimated += usize::from(today);
            continue;
        };
        if today {
            report.unscheduled_minutes += u64::from(minutes);
        }
        if !writable || ctx.overdue {
            continue;
        }
        let finish = finishes.entry(minutes).or_insert_with(|| {
            let gap = report.gap?;
            slots(&[gap], minutes).first()?.bounds().map(|(_, end)| end)
        });
        if let Some(end) = finish
            && ctx.dates.deadline.is_none_or(|(due, owner)| {
                !m.items[owner].task.due_has_time() || *end <= due.instant
            })
        {
            report.fits.push(i);
        }
    }
    // Prefer today's commitments over unscheduled backlog work.
    report.fits.sort_by_key(|&i| {
        let ctx = &m.context[i];
        (
            !outline::matches_view("Today", &m.items[i], ctx, day),
            ctx.dates.due().map_or(Timestamp::MAX, |d| d.instant),
        )
    });
    Ok(report)
}

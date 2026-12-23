use super::*;

pub fn range(view: &str) -> Option<(Date, Date)> {
    let text = view.strip_prefix("day:")?;
    let (lo, hi) = text.split_once("..").unwrap_or((text, text));
    let a: Date = lo.parse().ok()?;
    let b: Date = hi.parse().ok()?;
    (a <= b && b <= a.saturating_add(41.days())).then_some((a, b))
}

pub fn dates(r: cal::TaskDates) -> impl Iterator<Item = Date> {
    [r.planned(), r.due().map(|v| v.date())].into_iter().flatten()
}

pub fn milestones(
    plan: Option<Date>,
    due: Option<Date>,
    first: Date,
    last: Date,
    upcoming: bool,
) -> impl Iterator<Item = Date> {
    plan.filter(|d| Some(*d) != due && (!upcoming || *d > first))
        .into_iter()
        .chain(due)
        .filter(move |d| *d >= first && (upcoming || *d <= last))
}

pub fn deadline_on(old: &Option<TaskDate>, day: Date) -> TaskDate {
    match old {
        Some(TaskDate::Time { local, zone }) => TaskDate::Time {
            local: day.to_datetime(local.time()),
            zone: zone.clone(),
        },
        _ => TaskDate::Day(day),
    }
}

#[test]
fn moving_a_deadline_preserves_the_local_clock_and_zone() {
    let day = jiff::civil::date(2027, 3, 15);
    let zone = Some("America/New_York".to_string());
    let old = TaskDate::Time {
        local: jiff::civil::date(2027, 3, 11).at(14, 30, 0, 0),
        zone: zone.clone(),
    };
    assert_eq!(
        deadline_on(&Some(old), day),
        TaskDate::Time {
            local: day.at(14, 30, 0, 0),
            zone
        }
    );
    assert_eq!(deadline_on(&None, day), TaskDate::Day(day));
    assert_eq!(range("day:2027-03-15..2027-03-16"), Some((day, day + 1.day())));
    assert!(range("day:2027-03-15..2099-03-16").is_none());
    assert!(range("day:2027-03-15..2027-03-10").is_none());
}

#[test]
fn date_groups_count_a_task_once_per_day() {
    let first = jiff::civil::date(2027, 3, 12);
    let second = first + 3.days();
    let groups = |a, b| milestones(a, b, first, second, false).collect::<Vec<_>>();
    assert_eq!(groups(Some(first), Some(second)), [first, second]);
    assert_eq!(groups(Some(first), Some(first)), [first]);
    assert_eq!(groups(Some(first - 1.day()), Some(second)), [second]);
    assert_eq!(groups(None, Some(second + 1.day())), []);
}

/// Events of the visible calendars on these days.
pub fn read_events(
    paths: &crate::Paths,
    cfg: &crate::config::Config,
    first: Date,
    last: Date,
) -> Result<Vec<cal::Occurrence>> {
    let s = crate::store::Store::open_reader(paths)?;
    let mut lists = cal::visible_calendars(&s, cfg)?;
    lists.retain(|c| c.visible && c.has_events());
    if lists.is_empty() {
        return Ok(vec![]);
    }
    let from = cal::midnight(cal::Tz::LOCAL, first);
    let to = cal::midnight(cal::Tz::LOCAL, last.checked_add(1.day())?);
    let objects = cal::lookup(&s, &lists, cal::Lookup::Range(from, to))?;
    Ok(cal::occurrences(&objects, from, to))
}

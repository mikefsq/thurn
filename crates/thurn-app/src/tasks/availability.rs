//! Planning uses the calendar's local display zone and half-open intervals.
use super::*;
use jiff::tz::TimeZone;

pub type Period = (Timestamp, Timestamp);

/// A date-only deadline includes the whole of that day.
pub fn boundary(value: &TaskDate, end: bool) -> Option<Timestamp> {
    match value {
        TaskDate::Day(day) => {
            let day = if end { day.checked_add(1.day()).ok()? } else { *day };
            Some(cal::midnight(cal::Tz::LOCAL, day).instant)
        }
        TaskDate::Time { local, zone } => {
            let tz = zone.as_deref().map(TimeZone::get).transpose().ok()?.unwrap_or_else(TimeZone::system);
            local.to_zoned_datetime(tz).ok().map(|v| v.timestamp())
        }
    }
}

/// The caller supplies busy periods sorted by start, including other task reservations.
pub fn gaps((mut start, end): Period, busy: &[Period]) -> Vec<Period> {
    let mut free = Vec::new();
    for &(a, b) in busy {
        if a >= end || start >= end {
            break;
        }
        if b <= start || a >= b {
            continue;
        }
        if a > start {
            free.push((start, a));
        }
        start = start.max(b);
    }
    if start < end {
        free.push((start, end));
    }
    free
}

/// Offer quarter-hour starts, measuring durations in elapsed minutes. Avoid
/// ambiguous wall times and intervals that straddle a clock change.
pub fn slots(free: &[Period], minutes: u16) -> Vec<cal::WorkBlock> {
    let tz = TimeZone::system();
    let mut result = Vec::new();
    for &(a, b) in free {
        let at = a.to_zoned_datetime(tz.clone()).datetime();
        let mut cursor = at.date().at(at.hour(), at.minute() / 15 * 15, 0, 0);
        while cursor < b.to_zoned_datetime(tz.clone()).datetime() {
            if let Ok(start) = tz.to_ambiguous_timestamp(cursor).unambiguous()
                && start >= a
                && let Ok(end) = start.checked_add(i64::from(minutes).minutes())
                && end <= b
                && end.to_zoned_datetime(tz.clone()).datetime() == cursor + i64::from(minutes).minutes()
            {
                result.push(cal::WorkBlock { start: start.as_second(), minutes });
            }
            cursor += 15.minutes();
        }
    }
    result
}

/// Copy a meeting's start into the task. Date-only providers use civil days.
pub fn by_event(at: Timestamp, timed: bool, before: i64) -> Option<TaskDate> {
    let tz = TimeZone::system();
    let event = at.to_zoned_datetime(tz.clone());
    if !timed {
        return Some(TaskDate::Day(event.date().checked_sub(before.days()).ok()?));
    }
    let due = event.checked_sub(before.minutes()).ok()?;
    let local = due.datetime();
    let zone = tz.iana_name().map(str::to_owned);
    let value = TaskDate::Time { local, zone };
    // A repeated local hour without an offset cannot describe the second occurrence.
    if boundary(&value, false) == Some(due.timestamp()) {
        Some(value)
    } else {
        Some(TaskDate::Time { local: due.timestamp().to_zoned_datetime(TimeZone::UTC).datetime(), zone: Some("UTC".into()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_and_outside_events_leave_only_full_slots() {
        let day = jiff::civil::date(2027, 2, 10);
        let t = |h, m| cal::Tz::LOCAL.resolve(day.at(h, m, 0, 0)).unwrap();
        let range = (t(8, 0), t(16, 0));
        let busy = [
            (t(7, 0), t(8, 1)),
            (t(9, 0), t(11, 0)),
            (t(9, 30), t(10, 0)),
            (t(10, 0), t(12, 0)),
            (t(12, 0), t(13, 0)),
            (t(13, 30), t(17, 0)),
        ];
        let free = gaps(range, &busy);
        assert_eq!(free, [(t(8, 1), t(9, 0)), (t(13, 0), t(13, 30))]);
        let options = slots(&free, 30);
        assert_eq!(options.len(), 3);
        assert_eq!(options[0].bounds(), Some((t(8, 15), t(8, 45))));
        assert_eq!(options[2].bounds(), Some((t(13, 0), t(13, 30))));
        assert!(slots(&free, 60).is_empty());
        assert!(gaps(range, &[range]).is_empty());
        assert!(gaps((range.1, range.0), &[]).is_empty());
    }

    #[test]
    fn meeting_offset_can_cross_midnight() {
        let day = jiff::civil::date(2027, 2, 10);
        let at = cal::Tz::LOCAL.resolve(day.at(0, 15, 0, 0)).unwrap();
        assert_eq!(by_event(at, false, 1), Some(TaskDate::Day(day - 1.day())));
        assert_eq!(boundary(&by_event(at, true, 30).unwrap(), true), Some(at - 30.minutes()));
        assert_eq!(boundary(&TaskDate::Day(day), true), boundary(&TaskDate::Day(day + 1.day()), false));
    }
}

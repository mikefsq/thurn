use crate::calendar::*;
use jiff::{SignedDuration, Timestamp, civil::Date};

#[test]
fn entered_times_reject_dst_gaps_and_use_the_first_fold() {
    let ny = zone("America/New_York");
    assert_eq!(ny.strict(jiff::civil::date(2026, 3, 8).at(2, 30, 0, 0)), None);
    let first = ny.strict(jiff::civil::date(2026, 11, 1).at(1, 30, 0, 0)).unwrap();
    assert_eq!(first, "2026-11-01T05:30:00Z".parse::<Timestamp>().unwrap());
    let local = ny.display(first);
    assert_eq!(local, Tz::UTC.display(first));
    let second = local + SignedDuration::from_hours(1);
    assert_eq!(local.datetime(), second.datetime());
    assert!(local < second);
}

#[test]
fn local_times_use_the_actual_gap_and_first_fold_instant() {
    let lord_howe = zone("Australia/Lord_Howe");
    let gap = parse_stamp("20261004T021500", lord_howe).unwrap();
    assert_eq!(in_tz(gap, lord_howe).strftime("%H:%M").to_string(), "02:45");
    let ny = zone("America/New_York");
    let fold = parse_stamp("20261101T013000", ny).unwrap();
    assert_eq!(fold.instant(), "2026-11-01T05:30:00Z".parse::<Timestamp>().unwrap());
    for (m, d, hours) in [(3, 8, 23), (11, 1, 25)] {
        let (from, to) = day_bounds(ny, Date::new(2026, m, d).unwrap()).unwrap();
        assert_eq!((to - from).as_hours(), hours);
    }
}

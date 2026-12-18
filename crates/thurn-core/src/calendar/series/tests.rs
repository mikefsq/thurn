use crate::calendar::{*, tests::*};

#[test]
fn split_preserves_unknown_rule_parts() {
    let o = obj(&SERIES.replace("COUNT=10", "COUNT=10;X-CUSTOM=mIx"));
    let instance = (day(2026, 12, 4) + SignedDuration::from_hours(15)).instant.as_second();
    let rules = split_rules(o.ical.master(None).unwrap(), instance, &Repeat::Keep, false).unwrap();
    assert!(rules.prefix.contains("X-CUSTOM=mIx"));
    assert!(rules.successor.rule().unwrap().contains("X-CUSTOM=mIx"));
}

#[test]
fn split_preserves_rule_counts_and_partitions_original_slots() {
    let data = SERIES.replace("EXDATE:20261203T150000Z", "EXDATE:20261203T150000Z,20261207T150000Z\r\nRDATE:20261202T120000Z,20261209T120000Z");
    let o = obj(&data);
    let m = &o.ical.children[0];
    let start = day(2026, 12, 4) + SignedDuration::from_hours(15);
    let instance = start.instant.as_second();
    let raw = m.text("RRULE");
    for r in [Repeat::Keep, Repeat::Custom(raw)] {
        let rules = split_rules(m, instance, &r, false).unwrap();
        assert_eq!(rules.prefix, "FREQ=DAILY;COUNT=3");
        assert_eq!(rules.successor.rule().unwrap(), "FREQ=DAILY;COUNT=7");
        let time = start.datetime() + SignedDuration::from_hours(1);
        let edit = Edit { start: time, end: time + SignedDuration::from_mins(15), repeat: rules.successor, tz: Some("UTC".into()), ..Default::default() };
        let root = successor_root(&o, "s1", instance, "copy", &edit, false, rules.next_slot).unwrap();
        assert!(root.children_named("VEVENT").all(|c| c.text("UID") == "copy"));
        let master = &root.children[0];
        assert_eq!(master.text("EXDATE"), "20261207T160000");
        assert_eq!(master.text("RDATE"), "20261209T130000");
        assert_eq!(root.children[1].text("RECURRENCE-ID"), "20261205T160000");
        assert_eq!(root.children[1].text("DTSTART"), "20261205T170000Z");
    }
    let r = Repeat::Custom("FREQ=WEEKLY;COUNT=6".into());
    assert_eq!(split_rules(m, instance, &r, false).unwrap().successor, r);
    let mut prefix = o.ical;
    split_exceptions(&mut prefix, "s1", instance, false).unwrap();
    assert_eq!(prefix.children.len(), 1);
    assert_eq!(prefix.children[0].text("EXDATE"), "20261203T150000Z");
    assert_eq!(prefix.children[0].text("RDATE"), "20261202T120000Z");
}

#[test]
fn split_with_unknown_tzid_uses_utc_until() {
    for (tzid, suffix, utc) in [(";TZID=Vendor/Unknown", "", true), ("", "", false), ("", "Z", true)] {
        let o = obj(&format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:s\nDTSTART{tzid}:20260105T090000{suffix}\nRRULE:FREQ=DAILY\nEND:VEVENT\nEND:VCALENDAR"));
        let m = &o.ical.children[0];
        let instance = key(when(m.get("DTSTART").unwrap()).unwrap()) + 2 * 86400;
        let rules = split_rules(m, instance, &Repeat::Keep, false).unwrap();
        assert_eq!(rules.prefix.ends_with('Z'), utc, "{}", rules.prefix);
    }
}

#[test]
fn split_on_an_additional_date_keeps_the_regular_weekday() {
    let o = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:s\nDTSTART:20261207T110000Z\nRRULE:FREQ=WEEKLY;COUNT=3\nRDATE:20261209T110000Z\nEND:VEVENT\nEND:VCALENDAR");
    let start = day(2026, 12, 9) + SignedDuration::from_hours(11);
    let rules = split_rules(&o.ical.children[0], start.instant.as_second(), &Repeat::Keep, false).unwrap();
    let e = Edit { start: start.datetime(), end: start.datetime(), tz: Some("UTC".into()), repeat: rules.successor, ..Default::default() };
    let ical = successor_root(&o, "s", start.instant.as_second(), "new", &e, false, rules.next_slot).unwrap();
    let occ = occurrences(&[Object { ical, ..o }], day(2026, 12, 8), day(2026, 12, 31));
    assert_eq!(occ.iter().map(|o| o.start.date().day()).collect::<Vec<_>>(), [9, 14, 21]);
}

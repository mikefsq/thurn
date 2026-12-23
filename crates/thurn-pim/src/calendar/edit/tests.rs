use crate::calendar::{*, tests::*};

#[test]
fn whole_series_edit_translates_wall_time_across_dst() {
    let mut root = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:s\nDTSTART;TZID=America/New_York:20260301T090000\nRRULE:FREQ=WEEKLY;COUNT=5\nEXDATE:20260308T130000Z,20260315T130000Z\nRDATE:20260312T130000Z\nEND:VEVENT\nBEGIN:VEVENT\nUID:s\nRECURRENCE-ID:20260322T130000Z\nDTSTART:20260322T180000Z\nEND:VEVENT\nEND:VCALENDAR").ical;
    let start = day(2026, 3, 1).datetime() + SignedDuration::from_hours(10);
    let e = Edit { start, end: start + SignedDuration::from_hours(1), tz: Some("Europe/Berlin".into()), ..Default::default() };
    apply_series(&mut root, "s", &e, None).unwrap();
    let m = &root.children[0];
    assert_eq!(m.text("EXDATE"), "20260308T100000,20260315T100000");
    assert_eq!(Component::param(m.get("EXDATE").unwrap(), "TZID"), Some("Europe/Berlin"));
    assert_eq!(m.text("RDATE"), "20260312T100000");
    assert_eq!(root.children[1].text("RECURRENCE-ID"), "20260322T100000");
    assert_eq!(root.children[1].text("DTSTART"), "20260322T180000Z");
}

#[test]
fn edit_writes_back() {
    let mut root = ical::parse(SERIES).unwrap();
    let ev = &mut root.children[0];
    let e = Edit {
        summary: "Daily sync".into(),
        location: "Room 1".into(),
        description: String::new(),
        all_day: false,
        start: Date::new(2026, 12, 2).unwrap().at(12, 0, 0, 0),
        end: Date::new(2026, 12, 2).unwrap().at(13, 0, 0, 0),
        repeat: Repeat::Weekly,
        tz: Some("America/New_York".into()),
        alert: Alert::Before(10),
        busy: Some(false),
        private: Some(true),
        url: Some("https://example.org/m".into()),
        ..Default::default()
    };
    apply(ev, &e, true, None).unwrap();
    assert!(ev.children.iter().any(|a| a.name == "VALARM" && a.text("TRIGGER") == "-PT10M"));
    assert_eq!((ev.text("TRANSP").as_str(), ev.text("CLASS").as_str(), ev.text("URL").as_str()), ("TRANSPARENT", "PRIVATE", "https://example.org/m"));
    let o = Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: "u".into(), etag: "e".into(), ical: { let mut r = Component::new("VCALENDAR"); r.children.push(ev.clone()); r } };
    let occ = occurrences(std::slice::from_ref(&o), day(2026, 12, 2), day(2026, 12, 3));
    assert_eq!(occ[0].alert, Some(10));
    assert_eq!(occ[0].start - occ[0].alerts[0], SignedDuration::from_mins(10));
    assert!(!occ[0].busy && occ[0].private);
    assert_eq!(ev.text("SUMMARY"), "Daily sync");
    assert_eq!(ev.get("DTSTART").unwrap().value, "20261202T120000");
    assert_eq!(Component::param(ev.get("DTSTART").unwrap(), "TZID"), Some("America/New_York"));
    assert_eq!(ev.get("RRULE").unwrap().value, "FREQ=WEEKLY");
    assert_eq!(ev.text("SEQUENCE"), "0");
    assert_eq!(Repeat::of(Some("FREQ=WEEKLY;BYDAY=MO,WE")), Repeat::Custom("FREQ=WEEKLY;BYDAY=MO,WE".into()));
    let mut c = ical::parse("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nORGANIZER:mailto:a@x\r\nATTENDEE;RSVP=TRUE:mailto:b@x\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").unwrap();
    no_scheduling(&mut c);
    assert!(c.to_string().contains("ATTENDEE;RSVP=TRUE;SCHEDULE-AGENT=CLIENT:mailto:b@x"));
}

#[test]
fn instance_ids_and_shifts() {
    let m = ical::parse("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\nDTSTART;TZID=Europe/Berlin:20261201T090000\r\nEXDATE;TZID=Europe/Berlin:20261203T090000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").unwrap();
    let ev = &m.children[0];
    let k = key(when(ev.get("DTSTART").unwrap()).unwrap()) + 86_400;
    let p = instance_prop("RECURRENCE-ID", ev, k).unwrap();
    assert_eq!((p.value.as_str(), Component::param(&p, "TZID")), ("20261202T090000", Some("Europe/Berlin")));
    assert_eq!(shift_values(ev.get("EXDATE").unwrap(), SignedDuration::from_hours(2)), "20261203T110000");
    let z = Prop::new("DTSTART", "20261201T090000Z");
    assert_eq!(shift_values(&z, SignedDuration::from_mins(30)), "20261201T093000Z");
}

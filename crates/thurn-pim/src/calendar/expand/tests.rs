use crate::calendar::{*, tests::*};

#[test]
fn imported_events_without_uids_stay_separate() {
    let mut root = obj(SERIES).ical;
    root.children.push(Component::new("VEVENT"));
    root.children.push(Component::new("VEVENT"));
    let uids = import_uids(&mut root);
    assert_eq!(uids.len(), 3);
    assert_eq!(uids[0], "s1");
    assert!(!uids[1].is_empty() && uids[1] != uids[2]);
    assert_eq!(import_uids(&mut root), uids);
}

#[test]
fn vancouver_winter_follows_zoneinfo_across_the_2026_change() {
    let meeting = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:bc\nDTSTART;TZID=America/Vancouver:20260115T100000\nRRULE:FREQ=YEARLY;COUNT=2\nEND:VEVENT\nEND:VCALENDAR");
    let events = occurrences(&[meeting], day(2026, 1, 1), day(2027, 2, 1));
    let utc: Vec<_> = events.iter().map(|e| e.start.strftime("%Y-%m-%d %H:%M").to_string()).collect();
    assert_eq!(utc, ["2026-01-15 18:00", "2027-01-15 17:00"]);
}

#[test]
fn overseas_meeting_and_alarm_follow_the_organizers_clock() {
    let meeting = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:eu\nDTSTART;TZID=Eastern Standard Time:20260302T100000\nRRULE:FREQ=WEEKLY;COUNT=5\nBEGIN:VALARM\nTRIGGER:-PT15M\nEND:VALARM\nEND:VEVENT\nEND:VCALENDAR");
    let paris = zone("Europe/Paris");
    let start = day(2026, 3, 1).in_zone(paris);
    let events = occurrences(&[meeting], start, day(2026, 4, 1));
    let local: Vec<_> = events.iter().map(|e| e.start.strftime("%m-%d %H:%M").to_string()).collect();
    assert_eq!(local, ["03-02 16:00", "03-09 15:00", "03-16 15:00", "03-23 15:00", "03-30 16:00"]);
    assert!(events.iter().all(|e| e.alerts == [e.start - SignedDuration::from_mins(15)]));
}

#[test]
fn cancelled_override_suppresses_the_original_and_the_replacement() {
    let meeting = obj(&SERIES.replace("SUMMARY:Stand-up (moved)", "STATUS:CANCELLED"));
    let events = occurrences(&[meeting], day(2026, 12, 1), day(2026, 12, 12));
    assert_eq!(events.len(), 8);
    assert!(events.iter().all(|e| !matches!(e.start.date().day(), 3 | 5)));
}

#[test]
fn distant_minutely_rule_keeps_phase_and_inclusive_end() {
    let meeting = obj("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:pulse\nDTSTART:20000101T000300Z\nRRULE:FREQ=MINUTELY;INTERVAL=10;UNTIL=20260401T002300Z\nEND:VEVENT\nEND:VCALENDAR");
    let events = occurrences(&[meeting], day(2026, 4, 1), day(2026, 4, 2));
    let times: Vec<_> = events.iter().map(|e| e.start.strftime("%H:%M").to_string()).collect();
    assert_eq!(times, ["00:03", "00:13", "00:23"]);
}

#[test]
fn recurrence_until_includes_the_last_local_date() {
    let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:days\r\nDTSTART;VALUE=DATE:20261201\r\nRRULE:FREQ=DAILY;UNTIL=20261203\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let objects = [obj(ics)];
    let days = occurrences(&objects, day(2026, 12, 1), day(2026, 12, 6));
    assert_eq!(days.len(), 3);
    assert_eq!(days[2].start.date(), day(2026, 12, 3).date());
    assert!(objects[0].ical.to_string().contains("UNTIL=20261203\r\n"));
    let tz = zone("America/New_York");
    let start = parse_stamp("20261201T000000", tz).unwrap();
    let until = |value: &str| recurrence::Rule::new(&format!("FREQ=DAILY;UNTIL={value}"), start).unwrap().until.unwrap();
    assert_eq!(until("20261203"), "2026-12-04T04:59:59Z".parse::<Timestamp>().unwrap());
    assert_eq!(until("20261203T180000"), "2026-12-03T23:00:00Z".parse::<Timestamp>().unwrap());
}

#[test]
fn invalid_recurrence_keeps_the_master_date() {
    let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:one\r\nDTSTART:20261201T150000Z\r\nRRULE:FREQ=UNKNOWN\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let items = occurrences(&[obj(ics)], day(2026, 12, 1), day(2026, 12, 6));
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].start, day(2026, 12, 1) + SignedDuration::from_hours(15));
}

#[test]
fn malformed_limits_do_not_create_unbounded_series() {
    for limit in ["COUNT=0", "COUNT=-2", "COUNT=4294967296", "COUNT=1;COUNT=3", "INTERVAL=65537"] {
        let event = obj(&format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:bad\nDTSTART:20261201T150000Z\nRRULE:FREQ=DAILY;{limit}\nEND:VEVENT\nEND:VCALENDAR"));
        let items = occurrences(&[event], day(2026, 12, 1), day(2026, 12, 6));
        assert_eq!(items.len(), 1, "{limit}");
    }
}

#[test]
fn short_minutely_series_preserves_its_duration_and_count() {
    let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:minute\r\nDTSTART:20261201T150000Z\r\nDURATION:PT10S\r\nRRULE:FREQ=MINUTELY;COUNT=3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let items = occurrences(&[obj(ics)], day(2026, 12, 1), day(2026, 12, 2));
    assert_eq!(items.len(), 3);
    assert_eq!(items[2].start - items[0].start, SignedDuration::from_mins(2));
    assert!(items.iter().all(|o| o.end - o.start == SignedDuration::from_secs(10)));
}

#[test]
fn a_series_repeating_many_times_a_day_for_years_still_shows() {
    let series = |start: &str| {
        obj(&format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:h\r\nSUMMARY:Check\r\nDTSTART;TZID=Europe/Berlin:{start}\r\nDURATION:PT5M\r\nRRULE:FREQ=HOURLY;INTERVAL=2\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        ))
    };
    let starts = |o: Object| -> Vec<Timestamp> {
        occurrences(&[o], day(2026, 7, 10), day(2026, 7, 11)).iter().map(|x| x.start.instant).collect()
    };
    // A decades-old two-hour recurrence would exhaust the expansion budget from DTSTART.
    let old = starts(series("20000103T100000"));
    assert_eq!(old.len(), 12, "{old:?}");
    assert_eq!(old, starts(series("20260601T100000")));
}

#[test]
fn repeats_exceptions_and_moves() {
    let o = vec![obj(SERIES)];
    let occ = occurrences(&o, day(2026, 11, 30), day(2026, 12, 20));
    assert_eq!(occ.len(), 9, "10 days, one removed: {occ:#?}");
    assert!(occ.iter().all(|x| x.end - x.start == SignedDuration::from_mins(15)));
    let moved = occ.iter().find(|x| x.summary.contains("moved")).unwrap();
    assert_eq!(moved.start.strftime("%d %H:%M").to_string(), "05 17:00");
    assert_eq!(moved.instance, Some(day(2026, 12, 5).instant.as_second() + 15 * 3600), "knows which time it replaces");
    assert!(!occ.iter().any(|x| x.start.strftime("%d %H").to_string() == "05 15"), "the moved one isn't there twice");
    assert!(!occ.iter().any(|x| x.start.strftime("%d").to_string() == "03"), "EXDATE");
    assert_eq!(occurrences(&o, day(2026, 12, 7), day(2026, 12, 8)).len(), 1);
}

#[test]
fn shown_in_any_zone() {
    let o = vec![obj(
        "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:e\r\nSUMMARY:Call\r\nDTSTART;TZID=America/New_York:20261210T120000\r\nDTEND;TZID=America/New_York:20261210T130000\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:h\r\nSUMMARY:Holiday\r\nDTSTART;VALUE=DATE:20261224\r\nDTEND;VALUE=DATE:20261227\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
    )];
    let pac = zone("America/Los_Angeles");
    let from = midnight(pac, Date::new(2026, 12, 1).unwrap());
    let occ = occurrences(&o, from, from + SignedDuration::from_hours(24 * 31));
    let c = occ.iter().find(|x| x.summary == "Call").unwrap();
    assert_eq!(c.start.strftime("%H:%M").to_string(), "09:00", "noon Eastern is 9:00 Pacific");
    assert_eq!(c.tzid.as_deref(), Some("America/New_York"));
    let h = occ.iter().find(|x| x.summary == "Holiday").unwrap();
    assert!(h.all_day);
    assert_eq!(h.start.date(), Date::new(2026, 12, 24).unwrap(), "all-day dates don't move with the zone");
    assert_eq!((h.end - h.start).as_hours(), 72);
    let tokyo = zone("Asia/Tokyo");
    let occ = occurrences(&o, midnight(tokyo, Date::new(2026, 12, 11).unwrap()), midnight(tokyo, Date::new(2026, 12, 12).unwrap()));
    assert_eq!(occ[0].start.strftime("%d %H:%M").to_string(), "11 02:00", "next day in Tokyo");
}

    #[test]
    fn reminders_use_trigger_times_and_occurrence_status() {
        let cfg: Config = toml::from_str(r#"[[account]]
name = "work"
[[account.identity]]
address = "me@example.org"
[account.imap]
host = "localhost"
user = "me"
[account.auth]
method = "password"
"#).unwrap();
        let data = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:series\nDTSTART:20261201T120000Z\nDTEND:20261201T130000Z\nRRULE:FREQ=DAILY;COUNT=4\nATTENDEE;PARTSTAT=ACCEPTED:mailto:me@example.org\nBEGIN:VALARM\nTRIGGER:-P31D\nEND:VALARM\nBEGIN:VALARM\nTRIGGER;RELATED=END:-PT30S\nEND:VALARM\nEND:VEVENT\nBEGIN:VEVENT\nUID:series\nRECURRENCE-ID:20261202T120000Z\nDTSTART:20261202T120000Z\nSTATUS:CANCELLED\nEND:VEVENT\nBEGIN:VEVENT\nUID:series\nRECURRENCE-ID:20261203T120000Z\nDTSTART:20261203T120000Z\nATTENDEE;PARTSTAT=DECLINED:mailto:me@example.org\nEND:VEVENT\nBEGIN:VEVENT\nUID:series\nRECURRENCE-ID:20261204T120000Z\nDTSTART:20261204T130000Z\nEND:VEVENT\nEND:VCALENDAR";
        let o = obj(data);
        let due = |at| due_reminders(&o, "work", &cfg, Some(10), at - SignedDuration::from_secs(30), at);
        let start = day(2026, 12, 1) + SignedDuration::from_hours(12);
        let early = due(start - SignedDuration::from_hours(24 * 31));
        let late = due(start + SignedDuration::from_mins(59) + SignedDuration::from_secs(30));
        assert_eq!(early.len(), 1);
        assert_eq!(late.len(), 1);
        assert_eq!(early[0].0.instance, late[0].0.instance);
        assert_ne!(early[0].1, late[0].1);
        assert!(due(start - SignedDuration::from_hours(24 * 31) + SignedDuration::from_secs(30)).is_empty());
        for days in [1, 2] {
            assert!(due(start + SignedDuration::from_hours(24 * (days - 31))).is_empty());
            assert!(due(start + SignedDuration::from_hours(24 * days) - SignedDuration::from_mins(10)).is_empty());
        }
        assert_eq!(due(start + SignedDuration::from_hours(24 * 3) + SignedDuration::from_mins(50)).len(), 1);
    }

/// A hostile invitation or feed cannot stall the calendar.
#[test]
fn hostile_objects_expand_in_bounded_time() {
    let event = |uid: &str, extra: &str| format!("BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTART:00010101T090000Z\r\nDTEND:00010101T100000Z\r\n{extra}END:VEVENT\r\n");
    let wrap = |events: String| obj(&format!("BEGIN:VCALENDAR\r\n{events}END:VCALENDAR\r\n"));
    // Thousands of RRULEs on one event count as its first.
    let many_rules = wrap(event("r", &"RRULE:FREQ=DAILY\r\n".repeat(2000)));
    let one_rule = wrap(event("r", "RRULE:FREQ=DAILY\r\n"));
    let started = std::time::Instant::now();
    let found = occurrences(&[many_rules], day(2026, 12, 1), day(2026, 12, 8));
    assert_eq!(found.len(), occurrences(&[one_rule], day(2026, 12, 1), day(2026, 12, 8)).len());
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
    // Grouping 50,000 events by UID is linear.
    let started = std::time::Instant::now();
    let flat = wrap((0..50_000).map(|i| format!("BEGIN:VEVENT\r\nUID:e{i}\r\nDTSTART:20261202T090000Z\r\nEND:VEVENT\r\n")).collect());
    assert_eq!(occurrences(&[flat], day(2026, 12, 1), day(2026, 12, 8)).len(), 50_000);
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
    // Many series that start centuries ago stop expanding once the object's time is spent,
    // and still show their first time.
    let started = std::time::Instant::now();
    let series = wrap((0..400).map(|i| event(&format!("s{i}"), "RRULE:FREQ=DAILY;BYHOUR=1,2,3,4,5,6,7,8,9,10,11,12\r\n")).collect());
    let found = occurrences(&[series], day(1, 1, 1), day(2026, 12, 8));
    assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
    assert!((0..400).all(|i| found.iter().any(|o| o.uid == format!("s{i}"))));
    // Alarms beyond the limit are ignored, so reminders cannot multiply the work.
    let alarms = "BEGIN:VALARM\r\nTRIGGER:-PT15M\r\nACTION:DISPLAY\r\nEND:VALARM\r\n".repeat(5000);
    assert_eq!(super::alarms(&wrap(event("a", &alarms)).ical.children[0]).len(), super::MAX_ALARMS);
}

#[test]
fn outlook_zones() {
    // Outlook can define a custom zone entirely within the calendar file.
    assert_eq!(zone("Pacific Standard Time").name(), "America/Los_Angeles");
    assert_eq!(zone("Tokyo Standard Time").name(), "Asia/Tokyo");
    assert_eq!(zone("FLE Standard Time").name(), "Europe/Kiev");
    let ics = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VTIMEZONE\r\nTZID:Customized Time Zone\r\nBEGIN:STANDARD\r\nDTSTART:16010101T020000\r\nTZOFFSETFROM:-0400\r\nTZOFFSETTO:-0500\r\nRRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=1SU;BYMONTH=11\r\nEND:STANDARD\r\nBEGIN:DAYLIGHT\r\nDTSTART:16010101T020000\r\nTZOFFSETFROM:-0500\r\nTZOFFSETTO:-0400\r\nRRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=2SU;BYMONTH=3\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:o1\r\nSUMMARY:Teams call\r\nDTSTART;TZID=\"Customized Time Zone\":20261210T140000\r\nDTEND;TZID=\"Customized Time Zone\":20261210T150000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let root = parse_ical(ics).unwrap();
    let ev = root.children_named("VEVENT").next().unwrap();
    let z = Component::param(ev.get("DTSTART").unwrap(), "TZID").unwrap().to_string();
    assert!(z.starts_with("America/"), "an Eastern-rules zone: {z}");
    let o = vec![Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: "u".into(), etag: "e".into(), ical: root }];
    let occ = occurrences(&o, midnight(Tz::UTC, jiff::civil::date(2026, 12, 10)), midnight(Tz::UTC, jiff::civil::date(2026, 12, 11)));
    assert_eq!(occ[0].start.strftime("%H:%M").to_string(), "19:00", "14:00 Eastern is 19:00 UTC");
    let ist = "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:My Zone\r\nBEGIN:STANDARD\r\nDTSTART:16010101T000000\r\nTZOFFSETFROM:+0530\r\nTZOFFSETTO:+0530\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nEND:VCALENDAR\r\n";
    let r = parse_ical(ist).unwrap();
    let z = r.children_named("VTIMEZONE").next().unwrap().text("TZID");
    assert!(!zone(&z).is_local(), "a real zone: {z}");
    assert_eq!(cal_offset(&z), 19800);
}

fn cal_offset(name: &str) -> i32 {
    zone(name).rules().to_offset(Timestamp::now()).seconds()
}

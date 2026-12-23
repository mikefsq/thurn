use crate::calendar::*;
use jiff::{Timestamp, civil::date};
use thurn_dav::ical::Component;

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
    let occ = occurrences(&o, midnight(Tz::UTC, date(2026, 12, 10)), midnight(Tz::UTC, date(2026, 12, 11)));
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

//! Local calendar input. The caller supplies today in the display zone.
use jiff::civil::{Date, DateTime, Time};

pub fn typed_time(text: &str) -> Option<Time> {
    let t = text.trim().to_ascii_uppercase().replace("A.M", "AM").replace("P.M", "PM")
        .replace("AM.", "AM").replace("PM.", "PM").replace('.', ":");
    let n = t.bytes().take_while(u8::is_ascii_digit).count();
    let t = if (1..=2).contains(&n) && !t.contains(':') { format!("{}:00{}", &t[..n], &t[n..]) } else { t };
    ["%H:%M", "%H:%M:%S", "%I:%M %p", "%I:%M%p", "%H%M"].iter().find_map(|f| Time::strptime(f, &t).ok())
}

pub fn typed_date(text: &str, today: Date) -> Option<Date> {
    match text.trim().to_ascii_lowercase().as_str() {
        "" | "today" => Some(today),
        "tomorrow" => today.tomorrow().ok(),
        date => Date::strptime("%Y-%m-%d", date).ok(),
    }
}

pub fn typed_datetime(text: &str, today: Date) -> Option<DateTime> {
    let s = text.trim();
    if s.is_empty() { return None; }
    if let Some(d) = typed_date(s, today) { return Some(d.to_datetime(Time::MIN)); }
    let (date, time) = s.split_once(' ').or_else(|| s.split_once('T'))?;
    if date.is_empty() { return None; }
    Some(typed_date(date, today)?.to_datetime(typed_time(time)?))
}

#[test]
fn calendar_inputs() {
    let day = Date::new(2026, 3, 1).unwrap();
    for bad in ["2026-13-01", "2026-02-30", "", "2026-03-01T", "today nonsense"] {
        assert_eq!(typed_datetime(bad, day), None);
    }
    assert_eq!(typed_date("", day), Some(day));
    assert_eq!(typed_datetime("tomorrow 2.15 P.M.", day), typed_datetime("2026-03-02T14:15:00", day));
    assert_eq!(typed_datetime("today 9 A.M", day).unwrap().hour(), 9);
    assert_eq!(typed_datetime("tomorrow", day).unwrap().day(), 2);
}

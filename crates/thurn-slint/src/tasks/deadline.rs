//! Conservative, local date suggestions. Relative dates use the message's day.
use jiff::{ToSpan, civil::Date};

fn parse(words: &[&str], received: Date) -> Option<Date> {
    let words = match words {
        ["on" | "is" | "of", rest @ ..] => rest,
        _ => words,
    };
    let first = *words.first()?;
    match first {
        "today" => return Some(received),
        "tomorrow" => return received.checked_add(1.day()).ok(),
        _ => {}
    }
    if let Ok(day) = first.parse::<Date>() {
        return Some(day);
    }
    const WEEK: [&str; 7] = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    if let Some(i) = WEEK.iter().position(|&s| s == first || &s[..3] == first) {
        let days =
            (i as i64 + 1 - i64::from(received.weekday().to_monday_one_offset())).rem_euclid(7);
        return received.checked_add(days.days()).ok();
    }
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let month = MONTHS
        .iter()
        .position(|&s| s == first || &s[..3] == first)? as i8
        + 1;
    let day = words
        .get(1)?
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .parse()
        .ok()?;
    let year = if let Some(y) = words
        .get(2)
        .filter(|w| w.len() == 4 && w.bytes().all(|b| b.is_ascii_digit()))
    {
        y.parse().ok()?
    } else {
        received.year() + i16::from((month, day) < (received.month(), received.day()))
    };
    Date::new(year, month, day).ok()
}

pub(super) fn suggest(subject: &str, body: &str, received: Date, today: Date) -> Option<Date> {
    let mut found = None;
    for text in [subject, body] {
        let text = text
            .chars()
            .take(8192)
            .collect::<String>()
            .to_ascii_lowercase();
        for line in text.lines().map(str::trim) {
            if line.starts_with("-----original message") || line.ends_with("wrote:") || line == "--"
            {
                break;
            }
            if line.starts_with('>') {
                continue;
            }
            let words: Vec<_> = line
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .filter(|s| !s.is_empty())
                .collect();
            for (i, word) in words.iter().enumerate() {
                if matches!(*word, "by" | "due" | "deadline")
                    && let Some(date) = parse(&words[i + 1..], received)
                    && date >= today
                {
                    if found.is_some_and(|d| d != date) {
                        return None;
                    }
                    found = Some(date);
                }
            }
        }
    }
    found
}

#[test]
fn dates_are_explicit_unambiguous_and_current() {
    let day = jiff::civil::date(2026, 12, 31);
    let next = day + 1.day();
    for line in [
        "Due: 2027-01-01",
        "Please reply by Friday.",
        "Deadline is Jan 1st, 2027",
        "due tomorrow",
    ] {
        assert_eq!(suggest("", line, day, day), Some(next));
    }
    assert_eq!(suggest("due tomorrow", "by Jan 3", day, day), None);
    assert_eq!(suggest("", "Hello\n> due tomorrow", day, day), None);
    assert_eq!(suggest("", "Due tomorrow", day, next + 1.day()), None);
}

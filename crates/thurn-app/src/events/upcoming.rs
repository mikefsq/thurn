//! The next few events, for a tray menu.
use crate::{Paths, calendar::{self as cal, Tz}, config::Config, store::Store};
use std::time::Duration;

#[derive(Clone, PartialEq)]
pub struct EventLink {
    pub calendar: i64,
    pub uid: String,
    pub start: jiff::Timestamp,
    pub label: String,
}

/// At most five events of the next day, and when the list next changes.
pub fn upcoming(paths: &Paths, cfg: &Config) -> anyhow::Result<(Vec<EventLink>, Duration)> {
    let db = Store::open_reader(paths)?;
    let calendars = cal::visible_calendars(&db, cfg)?;
    let now = jiff::Timestamp::now();
    let from = Tz::LOCAL.display(now);
    // Look ahead another day to wake only when the menu needs to change.
    let until = Tz::LOCAL.display(now + jiff::SignedDuration::from_hours(48));
    let objects = cal::lookup(&db, &calendars, cal::Lookup::Range(from, until))?;
    let mut next = 86400;
    let mut links = Vec::new();
    for o in cal::agenda(&objects, &calendars, cfg, from, until) {
        let seconds = o.start.instant.as_second() - now.as_second();
        if seconds <= 0 {
            continue;
        }
        if seconds > 86400 {
            next = next.min(seconds - 86400);
            break;
        }
        next = next.min(seconds);
        let pattern = if o.all_day {
            "%a · All day"
        } else if cfg.calendar.twelve_hour() {
            "%a %-I:%M %p"
        } else {
            "%a %H:%M"
        };
        let title = if o.private || cfg.calendar.private_reminders {
            "Private event"
        } else {
            &o.summary
        };
        links.push(EventLink {
            calendar: o.calendar,
            uid: o.uid,
            start: o.start.instant,
            label: format!("{} · {title}", o.start.strftime(pattern)),
        });
        if links.len() == 5 {
            break;
        }
    }
    Ok((links, Duration::from_secs(next as u64)))
}

#[test]
fn upcoming_events_filter_and_limit() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("thurn-agenda-test-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let paths = Paths {
        config_file: dir.join("config.toml"),
        data_dir: dir.clone(),
    };
    let cfg = Config::load_for_setup(&paths.config_file)?;
    let store = Store::open(&paths)?;
    let id = store.upsert_calendar(
        crate::config::LOCAL_PIM,
        "local:1",
        "Local",
        "",
        false,
        false,
    )?;
    let now = jiff::Timestamp::now();
    for n in [26, 1, 2, 8, 7, 6, 5, 4, 3] {
        let time = now + jiff::SignedDuration::from_hours(n);
        // A rescheduled occurrence can omit the series' privacy setting.
        let moved = format!(
            "CLASS:CONFIDENTIAL\r\nRRULE:FREQ=DAILY;COUNT=2\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:event3\r\nSUMMARY:Rescheduled\r\nRECURRENCE-ID:{}\r\nDTSTART:{}\r\nDURATION:PT1H\r\n",
            time.strftime("%Y%m%dT%H%M%SZ"),
            (time + jiff::SignedDuration::from_mins(15)).strftime("%Y%m%dT%H%M%SZ")
        );
        let extra = match n {
            1 => "STATUS:CANCELLED\r\n",
            2 => "CLASS:PRIVATE\r\n",
            3 => &moved,
            _ => "",
        };
        let raw = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:event{n}\r\nSUMMARY:Meeting {n}\r\nDTSTART:{}\r\nDURATION:PT1H\r\n{extra}END:VEVENT\r\nEND:VCALENDAR\r\n",
            time.strftime("%Y%m%dT%H%M%SZ")
        );
        store.transaction(|s| s.put_event(id, &format!("e{n}"), "v1", &raw))?;
        if n == 2 {
            let (events, _) = upcoming(&paths, &cfg)?;
            assert_eq!(events.len(), 1);
            assert!(events[0].label.ends_with("Private event"));
        }
    }
    let (events, _) = upcoming(&paths, &cfg)?;
    assert!(events[1].label.ends_with("Private event"));
    assert_eq!(
        events.iter().map(|e| e.uid.as_str()).collect::<Vec<_>>(),
        ["event2", "event3", "event4", "event5", "event6"]
    );
    assert!(events[2].label.ends_with("Meeting 4"));
    let mut cfg = cfg;
    cfg.calendar.private_reminders = true;
    let (redacted, _) = upcoming(&paths, &cfg)?;
    assert_eq!(events.len(), redacted.len());
    assert!(redacted.iter().all(|e| e.label.ends_with("Private event")));
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

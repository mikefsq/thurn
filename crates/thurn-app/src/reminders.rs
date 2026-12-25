//! Keep only upcoming desktop alerts. Calendar parsing and recurrence expansion
//! run off the main thread, even with no calendar on screen.
use crate::{App, Paths, calendar::{self as cal, CalendarTime, Tz}, config::Config, events::text::hm, jobs, runtime, store::Store};
use jiff::{SignedDuration, Timestamp};
use std::{cell::{Cell, RefCell}, collections::{HashSet, VecDeque}};

type Key = (i64, String, String, i64, i64, Option<String>);

pub struct AlertItem {
    pub key: Key,
    pub trigger: Timestamp,
    pub start: CalendarTime,
    pub end: CalendarTime,
    pub all_day: bool,
    pub private: bool,
    pub summary: String,
    pub location: String,
}

#[derive(Default)]
pub struct Reminders {
    /// A watcher reports changes, so the queue can look further ahead.
    pub watched: Cell<bool>,
    owner: RefCell<Option<crate::store::AccountLock>>,
    timer: RefCell<Option<runtime::Timer>>,
    pub running: Cell<bool>,
    pub(crate) invalidated: Cell<bool>,
    pub checked: Cell<Option<Timestamp>>,
    pub until: Cell<Option<Timestamp>>,
    pub queue: RefCell<VecDeque<AlertItem>>,
    pub(crate) fired: RefCell<HashSet<Key>>,
    pub targets: RefCell<VecDeque<(i64, Key, Timestamp)>>,
}

pub fn upcoming(
    paths: Paths,
    cfg: &Config,
    since: Timestamp,
    end: Timestamp,
) -> anyhow::Result<VecDeque<AlertItem>> {
    let store = Store::open_reader(&paths)?;
    let mut queue = Vec::new();
    let fallback = cfg.calendar.notify_minutes.filter(|m| *m >= 0);
    let (lo, hi) = (
        Tz::LOCAL.display(since),
        Tz::LOCAL.display(end),
    );
    for calendar in cal::visible_calendars(&store, cfg)?
        .into_iter()
        .filter(|c| !c.is_subscription())
    {
        let cutoff = store.calendar_reminders_since(&calendar)?;
        for task in cal::task_alerts(&store, &calendar, since, end)? {
            if task.at.as_second() <= cutoff { continue; }
            let start = Tz::LOCAL.display(task.at);
            queue.push(AlertItem {
                key: (calendar.id, String::new(), String::new(), 0, task.at.as_second(), Some(task.id)),
                trigger: task.at, start, end: start, all_day: false, private: task.private,
                summary: task.summary, location: String::new(),
            });
        }
        if !calendar.has_events() { continue; }
        cal::visit_calendar_objects(&store, &calendar, |object| {
            for (o, trigger) in
                cal::due_reminders(&object, &calendar.account, cfg, fallback, lo, hi)
            {
                if trigger.instant.as_second() <= cutoff { continue; }
                let instance = o.instance.unwrap_or(o.start.instant.as_second());
                queue.push(AlertItem {
                    key: (o.calendar, o.url, o.uid, instance, trigger.instant.as_second(), None),
                    trigger: trigger.instant,
                    start: o.start,
                    end: o.end,
                    all_day: o.all_day,
                    private: o.private,
                    summary: o.summary,
                    location: o.location,
                });
            }
        })?;
    }
    queue.sort_unstable_by_key(|item| item.trigger);
    Ok(queue.into())
}

impl App {
    pub fn refresh_reminders(&self) {
        let r = &self.reminders;
        r.timer.take();
        r.invalidated.set(true);
        if self.cfg().calendar.reminders == Some(false) {
            r.checked.set(None);
            r.until.set(None);
            r.queue.borrow_mut().clear();
            return;
        }
        // Do not announce past events imported since the last build. Keep
        // any deadline that elapsed while suspended or during a rebuild.
        let now = Timestamp::now();
        if !r.running.get() && r.next().is_none_or(|at| at > now) {
            r.checked.set(Some(now));
        }
        if !r.running.get() {
            self.arm_reminders(std::time::Duration::from_millis(250));
        }
    }

    pub(crate) fn arm_reminders(&self, delay: std::time::Duration) {
        let weak = self.weak.clone();
        self.reminders.timer.replace(Some(runtime::after(delay, move || if let Some(g) = weak.upgrade() { g.run_reminders(); })));
    }

    pub(crate) fn run_reminders(&self) {
        let r = &self.reminders;
        let now = Timestamp::now();
        if r.invalidated.replace(false) || r.until.get().is_none_or(|t| t <= now) {
            let since = r.checked.get().unwrap_or(now).min(now);
            let end = now
                + if r.watched.get() {
                    SignedDuration::from_hours(6)
                } else {
                    SignedDuration::from_mins(5)
                };
            let (weak, paths, cfg) = (self.weak.clone(), self.paths.clone(), self.cfg());
            r.running.set(true);
            runtime::spawn(async move {
                let result = jobs::work("calendar-alerts", move || upcoming(paths, &cfg, since, end)).await;
                let Some(g) = weak.upgrade() else { return };
                let r = &g.reminders;
                r.running.set(false);
                if r.invalidated.get() {
                    g.refresh_reminders();
                    return;
                }
                match result {
                    Ok(Ok(queue)) => {
                        r.queue.replace(queue);
                        r.until.set(Some(end));
                        g.run_reminders();
                    }
                    err => {
                        if let Ok(Err(e)) = err {
                            log::warn!("Calendar alerts: {e:#}");
                        }
                        r.invalidated.set(true);
                        g.arm_reminders(std::time::Duration::from_secs(30));
                    }
                }
            });
            return;
        }
        r.fired
            .borrow_mut()
            .retain(|k| k.4 >= now.as_second() - 86400);
        while let Some(o) = r.pop_due(now) {
            let key = &o.key;
            if !r.fired.borrow_mut().insert(key.clone()) {
                continue;
            }
            // A Tasks-only sync owner may have no calendar alert surface. Elect
            // the notification owner separately, and take over after it exits.
            if r.owner.borrow().is_none() {
                match crate::coordination::claim(&self.paths, "reminders") {
                    Ok(Some(lock)) => { r.owner.replace(Some(lock)); }
                    Ok(None) => continue,
                    Err(e) => log::warn!("Calendar notification ownership unavailable: {e}"),
                }
            }
            let (title, body) = o.message(now, self.cfg().calendar.private_reminders);
            let id = r.register(&o);
            self.ui(|ui| ui.event_alert(id, &title, &body));
            self.record_activity(&format!("Calendar reminder at {}", o.start.strftime(hm())), false);
        }
        r.checked.set(Some(now));
        if let Some(at) = r.next() {
            self.arm_reminders(
                std::time::Duration::try_from(at.duration_since(Timestamp::now())).unwrap_or_default()
                    + std::time::Duration::from_millis(1),
            );
        }
    }
}

impl AlertItem {
    /// Title and body. A private event shows neither its title nor its place.
    fn message(&self, now: Timestamp, private: bool) -> (String, String) {
        let mins = self.start.instant.duration_since(now).as_mins();
        let (day, start, end) = (self.start.strftime("%a %-d %b"), self.start.strftime(hm()), self.end.strftime(hm()));
        let when = if self.key.5.is_some() {
            format!("Task reminder · {start}")
        } else if self.all_day {
            format!("{day} (all day)")
        } else if mins <= 0 {
            format!("now · {start}–{end}")
        } else if mins < 60 {
            format!("in {mins} minutes · {start}–{end}")
        } else {
            format!("{day} {start}–{end}")
        };
        if self.private || private { return ("Calendar reminder".into(), when); }
        let body = if self.location.is_empty() { when } else { format!("{when} · {}", self.location) };
        (self.summary.clone(), body)
    }
}

impl Reminders {
    /// Resolve the exact occurrence again. A moved or deleted event must
    /// never open a different occurrence of the same recurring series.
    pub fn event(
        &self,
        store: &Store,
        id: i64,
        zone: Tz,
        lookup: impl FnOnce(i64) -> Option<cal::Calendar>,
    ) -> Option<cal::Occurrence> {
        let ((calendar, url, uid, instance, _, _), start) = self.target(id)?;
        let objects = cal::lookup(store, &[lookup(calendar)?], cal::Lookup::Url(&url)).ok()?;
        let from = zone.display(start);
        let to = from.checked_add(SignedDuration::from_secs(1))?;
        cal::occurrences(&objects, from, to).into_iter().find(|o| {
            o.uid == uid
                && o.start.instant == start
                && o.instance.unwrap_or(start.as_second()) == instance
        })
    }

    /// What a notification with this ID was about.
    pub fn target(&self, id: i64) -> Option<(Key, Timestamp)> {
        self.targets.borrow().iter().find(|t| t.0 == id).map(|(_, key, start)| (key.clone(), *start))
    }

    pub fn register(&self, alert: &AlertItem) -> i64 {
        use std::hash::BuildHasher;
        let id = std::collections::hash_map::RandomState::new().hash_one(&alert.key) as i64 | i64::MIN;
        let mut recent = self.targets.borrow_mut();
        if recent.len() >= 256 { recent.pop_front(); }
        recent.push_back((id, alert.key.clone(), alert.start.instant));
        id
    }

    pub(crate) fn pop_due(&self, now: Timestamp) -> Option<AlertItem> {
        let mut queue = self.queue.borrow_mut();
        if queue.front()?.trigger > now { return None; }
        queue.pop_front()
    }

    pub fn next(&self) -> Option<Timestamp> {
        self.queue
            .borrow()
            .front()
            .map(|o| o.trigger)
            .or(self.until.get())
    }
}

#[test]
fn only_due_alerts_leave_the_queue_in_order() {
    let reminders = Reminders::default();
    let alert = |second| {
        let trigger = Timestamp::from_second(second).unwrap();
        let start = Tz::LOCAL.display(trigger);
        AlertItem {
            key: (1, String::new(), String::new(), second, second, None),
            trigger, start, end: start, all_day: false, private: false,
            summary: String::new(), location: String::new(),
        }
    };
    reminders.queue.borrow_mut().extend([alert(1), alert(2), alert(3)]);
    let now = Timestamp::from_second(2).unwrap();
    assert_eq!(reminders.pop_due(now).unwrap().trigger.as_second(), 1);
    assert_eq!(reminders.pop_due(now).unwrap().trigger, now);
    assert!(reminders.pop_due(now).is_none());
    let later = reminders.next().unwrap();
    assert_eq!(later.as_second(), 3);
    assert_eq!(reminders.pop_due(later).unwrap().trigger, later);
    assert!(reminders.pop_due(later).is_none());
}

#[test]
fn alerts_follow_edits_and_hide_private_events() -> anyhow::Result<()> {
    let s = crate::headless::Session::new(0)?;
    let app = &s.app;
    let id = s.db.upsert_calendar(crate::config::LOCAL_PIM, "local:1", "Local", "", false, false)?;
    let put = |title: &str, start: Timestamp, class: &str| {
        let raw = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\nSUMMARY:{title}\r\nCLASS:{class}\r\nDTSTART:{}\r\nDURATION:PT1H\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            start.strftime("%Y%m%dT%H%M%SZ")
        );
        s.db.transaction(|db| db.put_event(id, "one", title, &raw))
    };
    let queued = |title: &str| app.reminders.queue.borrow().front().is_some_and(|o| o.summary == title);
    let start = Timestamp::now() + SignedDuration::from_hours(1);
    app.reminders.watched.set(true);
    put("First", start, "PUBLIC")?;
    app.refresh_reminders();
    s.wait(|| queued("First"));
    // Due one second from now.
    let start = Timestamp::now() + SignedDuration::from_secs(301);
    put("Second", start, "PRIVATE")?;
    app.refresh_reminders();
    s.wait(|| !s.ui.alerts.borrow().is_empty());
    let (alert, title, body) = s.ui.alerts.borrow()[0].clone();
    assert!(alert < 0);
    assert_eq!(title, "Calendar reminder");
    assert!(!body.contains("Second"));
    assert_eq!(app.reminders.target(alert).unwrap().1.as_second(), start.as_second());
    assert!(app.reminders.queue.borrow().is_empty());

    put("Third", Timestamp::now() + SignedDuration::from_hours(1), "PUBLIC")?;
    app.refresh_reminders();
    s.wait(|| queued("Third"));
    s.db.delete_event(id, "one")?;
    app.refresh_reminders();
    s.wait(|| app.reminders.queue.borrow().is_empty());
    assert_eq!(s.ui.alerts.borrow().len(), 1);
    Ok(())
}

#[test]
fn alert_times_follow_the_time_format_setting() -> anyhow::Result<()> {
    let s = crate::headless::Session::new(0)?;
    let start = Tz::LOCAL.display(Timestamp::now() + SignedDuration::from_hours(2));
    let alert = AlertItem {
        key: (1, String::new(), String::new(), 0, 0, None), trigger: start.instant, start, end: start,
        all_day: false, private: false, summary: "Lunch".into(), location: String::new(),
    };
    let body = || alert.message(Timestamp::now(), false).1;
    assert!(body().ends_with(&start.strftime("%H:%M").to_string()));
    let mut cfg = (*s.app.cfg()).clone();
    cfg.calendar.time_format = Some("12h".into());
    s.app.replace_settings(cfg.into(), false);
    assert!(body().ends_with(&start.strftime("%-I:%M %p").to_string()));
    Ok(())
}

/// Native alert identifiers carry no account or calendar information.
pub enum Notification {
    Message(i64),
    Task(String),
    Event(i64),
    Expired,
}

impl App {
    pub fn notification(&self, id: i64) -> Notification {
        if id >= 0 { return Notification::Message(id); }
        match self.reminders.target(id) {
            Some(((.., Some(task)), _)) => Notification::Task(task),
            Some(_) => Notification::Event(id),
            None => Notification::Expired,
        }
    }

    /// Resolve at activation time because a rule may have moved the message.
    pub fn message_folder(&self, id: i64) -> Result<i64, &'static str> {
        self.store.folder_of(id).ok().flatten().ok_or("This message is no longer available.")
    }
}

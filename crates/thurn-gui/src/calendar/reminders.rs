//! Keep only upcoming desktop alerts. Calendar parsing and recurrence expansion
//! run off the GTK thread, even with the calendar window closed.
use super::*;
use std::collections::VecDeque;
use thurn_core::{Paths, store::Store};

#[cfg(windows)]
use thurn_core::sync::CalendarWatch;
#[cfg(not(windows))]
type CalendarWatch = gio::FileMonitor;

type Key = (i64, String, String, i64, i64, Option<String>);

struct AlertItem {
    key: Key,
    trigger: Timestamp,
    start: CalendarTime,
    end: CalendarTime,
    all_day: bool,
    private: bool,
    summary: String,
    location: String,
}

#[derive(Default)]
pub(crate) struct Reminders {
    monitor: RefCell<Option<CalendarWatch>>,
    timer: RefCell<Option<glib::SourceId>>,
    running: Cell<bool>,
    invalidated: Cell<bool>,
    checked: Cell<Option<Timestamp>>,
    until: Cell<Option<Timestamp>>,
    queue: RefCell<VecDeque<AlertItem>>,
    fired: RefCell<HashSet<Key>>,
    targets: RefCell<VecDeque<(i64, Key, Timestamp)>>,
}

fn upcoming(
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

impl Gui {
    // The native notification bridge takes an i64. Mail row IDs are positive.
    // Keep calendar details in memory only, never in the system notification ID.
    pub(crate) fn open_notification(self: &Rc<Self>, id: i64) {
        if id >= 0 { return self.show_message(id); }
        let targets = self.reminders.targets.borrow();
        let Some((_, (calendar, url, uid, instance, _, task), start)) = targets.iter().find(|t| t.0 == id) else {
            return self.calendar_window().status.set_text("This reminder has expired.");
        };
        if let Some(task) = task { return self.tasks_window().reveal(task); }
        let w = self.calendar_window();
        let event = (|| {
            let c = w.calendar(*calendar)?;
            let objects = cal::lookup(&self.store, &[c], cal::Lookup::Url(url)).ok()?;
            let from = w.tz.get().display(*start);
            let to = from.checked_add(SignedDuration::from_secs(1))?;
            cal::occurrences(&objects, from, to).into_iter().find(|o|
                o.uid == *uid && o.start.instant == *start && o.instance.unwrap_or(start.as_second()) == *instance)
        })();
        if let Some(event) = event {
            w.object_range.set(None);
            w.show_saved_event(&event);
        } else {
            w.status.set_text("This event has moved or is no longer available.");
        }
    }

    pub(crate) fn start_reminders(self: &Rc<Self>) {
        match self.watch_calendar() {
            Ok(monitor) => {
                self.reminders.monitor.replace(Some(monitor));
            }
            Err(e) => log::warn!("Calendar notifications unavailable: {e}"),
        }
        self.refresh_reminders();
    }

    #[cfg(not(windows))]
    fn watch_calendar(&self) -> anyhow::Result<CalendarWatch> {
        let file = gio::File::for_path(self.paths.data_dir.join(Store::CALENDAR_SIGNAL));
        let monitor = file.monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)?;
        let weak = self.weak.clone();
        monitor.connect_changed(move |_, _, _, _| {
            if let Some(g) = weak.upgrade() {
                g.refresh_reminders();
            }
        });
        Ok(monitor)
    }

    #[cfg(windows)]
    fn watch_calendar(&self) -> anyhow::Result<CalendarWatch> {
        let (monitor, mut changes) = thurn_core::sync::watch_calendar(&self.paths)?;
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            while changes.changed().await.is_ok() {
                let Some(g) = weak.upgrade() else { return };
                g.refresh_reminders();
            }
            // A removed signal file or watcher error switches to the shorter
            // reminder horizon so the queue still refreshes without notifications.
            if let Some(g) = weak.upgrade() {
                g.reminders.monitor.take();
                g.refresh_reminders();
            }
        });
        Ok(monitor)
    }

    pub(crate) fn refresh_reminders(self: &Rc<Self>) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.tray.refresh_events(self);
        #[cfg(target_os = "linux")]
        crate::calendar_bus::changed(self);
        let r = &self.reminders;
        if let Some(timer) = r.timer.take() {
            timer.remove();
        }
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

    fn arm_reminders(self: &Rc<Self>, delay: std::time::Duration) {
        let weak = self.weak.clone();
        let timer = glib::timeout_add_local_once(delay, move || {
            let Some(g) = weak.upgrade() else { return };
            g.reminders.timer.take();
            g.run_reminders();
        });
        self.reminders.timer.replace(Some(timer));
    }

    fn run_reminders(self: &Rc<Self>) {
        let r = &self.reminders;
        let now = Timestamp::now();
        if r.invalidated.replace(false) || r.until.get().is_none_or(|t| t <= now) {
            let since = r.checked.get().unwrap_or(now).min(now);
            let end = now
                + if r.monitor.borrow().is_some() {
                    SignedDuration::from_hours(6)
                } else {
                    SignedDuration::from_mins(5)
                };
            let (weak, paths, cfg) = (self.weak.clone(), self.paths.clone(), self.cfg());
            r.running.set(true);
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || upcoming(paths, &cfg, since, end)).await;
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
            if let Some(app) = self.window.application() {
                let mins = o.start.instant.duration_since(now).as_mins();
                let when = if o.key.5.is_some() {
                    format!("Task reminder · {}", o.start.strftime(hm()))
                } else if o.all_day {
                    format!("{} (all day)", o.start.strftime("%a %-d %b"))
                } else if mins <= 0 {
                    format!("now · {}–{}", o.start.strftime(hm()), o.end.strftime(hm()))
                } else if mins < 60 {
                    format!(
                        "in {mins} minutes · {}–{}",
                        o.start.strftime(hm()),
                        o.end.strftime(hm())
                    )
                } else {
                    format!(
                        "{} {}–{}",
                        o.start.strftime("%a %-d %b"),
                        o.start.strftime(hm()),
                        o.end.strftime(hm())
                    )
                };
                let private = o.private || self.cfg().calendar.private_reminders;
                let title = if private { "Calendar reminder" } else { &o.summary };
                let body = if private || o.location.is_empty() {
                    when
                } else {
                    format!("{when} · {}", o.location)
                };
                let id = r.register(&o);
                crate::notify(&app, &format!("event-{id}"), title, &body, Some(id));
                self.record_activity(
                    &format!("Calendar reminder at {}", o.start.strftime(hm())),
                    false,
                );
            }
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

impl Reminders {
    fn register(&self, alert: &AlertItem) -> i64 {
        use std::hash::BuildHasher;
        let id = std::collections::hash_map::RandomState::new().hash_one(&alert.key) as i64 | i64::MIN;
        let mut recent = self.targets.borrow_mut();
        if recent.len() >= 256 { recent.pop_front(); }
        recent.push_back((id, alert.key.clone(), alert.start.instant));
        id
    }

    fn pop_due(&self, now: Timestamp) -> Option<AlertItem> {
        let mut queue = self.queue.borrow_mut();
        if queue.front()?.trigger > now { return None; }
        queue.pop_front()
    }

    fn next(&self) -> Option<Timestamp> {
        self.queue
            .borrow()
            .front()
            .map(|o| o.trigger)
            .or(self.until.get())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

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
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn local_calendar_replaces_and_cancels_queued_alerts() -> anyhow::Result<()> {
        run_local_calendar_replaces_and_cancels_queued_alerts()
    }

    pub(crate) fn run_local_calendar_replaces_and_cancels_queued_alerts() -> anyhow::Result<()> {
        fn wait(stage: &str, condition: impl Fn() -> bool) {
            let start = std::time::Instant::now();
            while !condition() {
                assert!(
                    start.elapsed().as_secs() < 6,
                    "reminder queue did not update for {stage}"
                );
                glib::MainContext::default().iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
        assert!(home.is_absolute() && (!home.try_exists()? || home.read_dir()?.next().is_none()));
        let paths = Paths::discover()?;
        assert_eq!(paths.config_file, home.join("config.toml"));
        Config::load_for_setup(&paths.config_file)?;
        let store = Store::open(&paths)?;
        let id = store.upsert_calendar(
            thurn_core::config::LOCAL_PIM,
            "local:1",
            "Local",
            "",
            false,
            false,
        )?;
        gtk::init()?;
        let app = gtk::Application::builder()
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE)?;
        crate::build(&app, None, None, None, None)?;
        let g = crate::GUI.with(|g| g.borrow().clone()).unwrap();
        let r = &g.reminders;
        wait("initial load", || r.until.get().is_some());
        let start = Timestamp::now() + SignedDuration::from_hours(1);
        let later = start + SignedDuration::from_mins(30);
        for (title, time) in [("First", start), ("Rescheduled", later)] {
            let raw = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\nSUMMARY:{title}\r\nDTSTART:{}\r\nDURATION:PT1H\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
                time.strftime("%Y%m%dT%H%M%SZ")
            );
            store.transaction(|s| s.put_event(id, "one", title, &raw))?;
            wait(title, || r.queue.borrow().front().is_some_and(|o| o.summary == title));
            assert_eq!(r.queue.borrow().len(), 1);
            assert_eq!(r.next().unwrap().as_second(), time.as_second() - 300);
        }
        let target = r.register(r.queue.borrow().front().unwrap());
        assert!(target < 0);
        gio::prelude::ActionGroupExt::activate_action(&app, "show-message", Some(&target.to_variant()));
        let win = g.calendar_window();
        wait("open reminder", || win.editor.is_visible());
        assert!(crate::local_pim_test::find(win.editor.upcast_ref(), &|e: &gtk::Entry| e.text() == "Rescheduled").is_some());
        win.window.close();
        // A wake after the alert should include it just once in the catch-up window.
        let at = r.next().unwrap();
        assert_eq!(
            upcoming(paths.clone(), &g.cfg(), at - SignedDuration::from_secs(1), at)?.len(),
            1
        );
        assert!(upcoming(paths, &g.cfg(), at, later)?.is_empty());
        store.delete_event(id, "one")?;
        wait("deletion", || r.queue.borrow().is_empty());
        #[cfg(windows)]
        {
            std::fs::remove_file(g.paths.data_dir.join(Store::CALENDAR_SIGNAL))?;
            wait("watcher fallback", || r.monitor.borrow().is_none());
        }
        g.window.close();
        Ok(())
    }
}

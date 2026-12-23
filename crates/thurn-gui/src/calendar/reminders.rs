//! Watch for calendar changes, and open the event or task of an alert.
use super::*;
use thurn_core::store::Store;

#[cfg(windows)]
pub(crate) use thurn_core::sync::CalendarWatch;
#[cfg(not(windows))]
pub(crate) type CalendarWatch = gio::FileMonitor;

impl Gui {
    // The native notification bridge takes an i64. Mail row IDs are positive.
    // Keep calendar details in memory only, never in the system notification ID.
    pub(crate) fn open_notification(self: &Rc<Self>, id: i64) {
        if id >= 0 { return self.show_message(id); }
        let Some(((calendar, url, uid, instance, _, task), start)) = self.reminders.target(id) else {
            return self.calendar_window().status.set_text("This reminder has expired.");
        };
        if let Some(task) = task { return self.tasks_window().reveal(&task); }
        let w = self.calendar_window();
        let event = (|| {
            let c = w.calendar(calendar)?;
            let objects = cal::lookup(&self.store, &[c], cal::Lookup::Url(&url)).ok()?;
            let from = w.tz.get().display(start);
            let to = from.checked_add(SignedDuration::from_secs(1))?;
            cal::occurrences(&objects, from, to).into_iter().find(|o|
                o.uid == uid && o.start.instant == start && o.instance.unwrap_or(start.as_second()) == instance)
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
                self.reminders.watched.set(true);
                self.calendar_watch.replace(Some(monitor));
            }
            Err(e) => log::warn!("Calendar notifications unavailable: {e}"),
        }
        self.refresh_reminders();
    }

    /// The tray and the desktop's calendar show the same events.
    pub(crate) fn refresh_reminders(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.tray.refresh_events(&self.rc());
        #[cfg(target_os = "linux")]
        crate::calendar_bus::changed(&self.rc());
        self.app.refresh_reminders();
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
                g.reminders.watched.set(false);
                g.calendar_watch.take();
                g.refresh_reminders();
            }
        });
        Ok(monitor)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use thurn_app::reminders::upcoming;
    use thurn_core::Paths;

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
            wait("watcher fallback", || g.calendar_watch.borrow().is_none());
        }
        g.window.close();
        Ok(())
    }
}

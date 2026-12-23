//! Reminder alerts: watch for calendar changes, open the event of an alert.
use super::{feed, window};
use crate::Gui;
use jiff::SignedDuration;
use std::rc::Rc;
use thurn_app::runtime;
use thurn_pim::calendar as cal;

pub fn start(g: &Rc<Gui>) {
    match thurn_mail::sync::watch_calendar(&g.paths) {
        Ok((watch, mut changes)) => {
            g.reminders.watched.set(true);
            g.calendar.events.watch.replace(Some(watch));
            let weak = g.weak();
            runtime::spawn(async move {
                while changes.changed().await.is_ok() {
                    let Some(g) = weak.upgrade() else { return };
                    refresh(&g);
                }
                // A lost signal file means shorter look-ahead, so the queue still refreshes.
                if let Some(g) = weak.upgrade() {
                    g.reminders.watched.set(false);
                    g.calendar.events.watch.take();
                    refresh(&g);
                }
            });
        }
        Err(e) => log::warn!("Calendar notifications unavailable: {e}"),
    }
    refresh(g);
}

/// The tray and the desktop's calendar show the same events.
fn refresh(g: &Gui) {
    crate::system::agenda_changed(g);
    g.refresh_reminders();
}

pub fn open_notification(g: &Gui, id: i64) {
    let Some(((calendar, url, uid, instance, _, task), start)) = g.reminders.target(id) else {
        window::show(g);
        return window::status(g, "This reminder has expired.");
    };
    if let Some(task) = task { return g.reveal_task(&task); }
    window::show(g);
    let event = feed::calendar(g, calendar).and_then(|c| {
        let objects = cal::lookup(&g.store, &[c], cal::Lookup::Url(&url)).ok()?;
        let from = g.calendar.tz.get().display(start);
        let to = from.checked_add(SignedDuration::from_secs(1))?;
        cal::occurrences(&objects, from, to).into_iter()
            .find(|o| o.uid == uid && o.start.instant == start && o.instance.unwrap_or(start.as_second()) == instance)
    });
    match event {
        Some(event) => {
            g.calendar.object_range.set(None);
            window::show_saved_event(g, &event);
        }
        None => window::status(g, "This event has moved or is no longer available."),
    }
}

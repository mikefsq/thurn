//! Reminder alerts: watch for calendar changes, open the event of an alert.
use super::{feed, window};
use crate::Gui;
use std::rc::Rc;
use thurn_app::runtime;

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

pub fn expired_alert(g: &Gui) {
    window::show(g);
    window::status(g, "This reminder has expired.");
}

pub fn open_event_alert(g: &Gui, id: i64) {
    window::show(g);
    let event = g.reminders.event(&g.store, id, g.calendar.tz.get(), |key| feed::calendar(g, key));
    match event {
        Some(event) => {
            g.calendar.object_range.set(None);
            window::show_saved_event(g, &event);
        }
        None => window::status(g, "This event has moved or is no longer available."),
    }
}

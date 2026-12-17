//! Coalesce worker notifications on the GTK context. Deadlines use one reschedulable timer.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) fn wake() {
    static QUEUED: AtomicBool = AtomicBool::new(false);
    if !QUEUED.swap(true, Ordering::AcqRel) {
        glib::idle_add_once(|| {
            // A sender racing the drain must be able to queue another turn.
            QUEUED.store(false, Ordering::Release);
            if let Some(g) = GUI.with(|g| g.borrow().clone()) {
                g.tick();
            }
        });
    }
}

impl Gui {
    pub(super) fn wake_at(&self, at: Instant) {
        if self
            .timer
            .borrow()
            .as_ref()
            .is_some_and(|(due, _)| *due <= at)
        {
            return;
        }
        if let Some((_, timer)) = self.timer.take() {
            timer.remove();
        }
        let weak = self.weak.clone();
        let delay = at.saturating_duration_since(Instant::now()) + Duration::from_millis(1);
        let timer = glib::timeout_add_local_once(delay, move || {
            if let Some(g) = weak.upgrade() {
                g.timer.take();
                g.tick();
            }
        });
        self.timer.replace(Some((at, timer)));
    }

    pub(super) fn schedule_deadlines(&self, status_lifetime: Duration) {
        let mut next = None;
        let mut include = |t: Instant| next = Some(next.map_or(t, |old: Instant| old.min(t)));
        let debounce = Duration::from_millis(700);
        if self.dirty_folders.get() && !self.folder_load.get() {
            include(self.last_folder_load.get() + debounce);
        }
        if self.dirty_rows.get() && self.row_load.borrow().is_none() {
            include(self.row_refresh_due());
        }
        if self.checks_dirty.load(Ordering::Acquire) {
            include(self.last_reload.get() + Duration::from_secs(5));
        }
        if let Some(at) = self.shown_at.get() {
            include(at + self.cfg().view.mark_read_delay());
        }
        if !self.status.text().is_empty() {
            include(self.status_at.get() + status_lifetime);
        }
        if let Some((_, at)) = self.last_act.borrow().as_ref() {
            include(*at + Duration::from_secs(20));
        }
        if let Some(due) = self.pending.borrow().iter().map(|p| p.due).min() {
            include(due.min(Instant::now() + Duration::from_secs(1)));
        }
        if let Some(at) = next {
            self.wake_at(at);
        }
    }
}

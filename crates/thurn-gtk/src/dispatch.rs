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
        if let Some(at) = self.next_deadline() { include(at); }
        if let Some(at) = self.rows.timing.deadline(self.rows.dirty.get(), self.rows.load.borrow().is_some(), &self.checks_dirty) {
            include(at);
        }
        if let Some(at) = self.shown_at.get() {
            include(at + self.cfg().view.mark_read_delay());
        }
        if !self.status.text().is_empty() {
            include(self.status_at.get() + status_lifetime);
        }
        if let Some(at) = next {
            self.wake_at(at);
        }
    }
}

impl Gui {
    /// Not while an open window saves edits.
    fn ready_services(&self) -> (bool, bool) {
        let contacts = !self.windows.address_book.borrow().as_ref().is_some_and(|w| w.jobs.busy());
        let calendar = !self.windows.calendar.borrow().as_ref().is_some_and(|w| w.jobs.busy());
        (contacts, calendar)
    }

    pub(super) fn sync_pim_if_due(&self) {
        let (contacts, calendar) = self.ready_services();
        self.poll_pim(contacts, calendar);
    }

    pub(super) fn tick(self: &Rc<Self>) {
        let (contacts, calendar) = self.ready_services();
        self.process_pending(contacts, calendar);
        if self.rows.timing.ready(&self.rows.dirty, self.rows.load.borrow().is_some(), &self.checks_dirty) {
            self.refresh_rows();
        }
        // Give errors a longer display time than routine status messages.
        let keep = if self.status.has_css_class("error") { Duration::from_secs(15) } else { Duration::from_secs(5) };
        if !self.status.text().is_empty() && self.status_at.get().elapsed() > keep {
            dialogs::show_status(&self.status, "", false);
        }
        // Delay marking a message read until it has been displayed briefly.
        if self.shown_at.get().is_some_and(|at| at.elapsed() >= self.cfg().view.mark_read_delay()) {
            self.shown_at.set(None);
            if let Some(row) = self.list.preview_selection()
                && self.shown.get().is_some_and(|(id, _)| id == row.id)
                && row.flags & store::SEEN == 0 {
                self.set_flags(vec![row], store::SEEN, true);
            }
        }
        self.schedule_deadlines(keep);
    }
}

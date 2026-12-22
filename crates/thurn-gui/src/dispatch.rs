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
        if self.folder_state.dirty.get() && !self.folder_state.loading.get() {
            include(self.folder_state.last_load.get() + debounce);
        }
        if self.rows.dirty.get() && self.rows.load.borrow().is_none() {
            include(self.row_refresh_due());
        }
        if self.checks_dirty.load(Ordering::Acquire) {
            include(self.rows.last_reload.get() + Duration::from_secs(5));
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
        if let Some(due) = self.send_queue.pending.borrow().iter().map(|p| p.due).min() {
            include(due.min(Instant::now() + Duration::from_secs(1)));
        }
        if let Some(at) = next {
            self.wake_at(at);
        }
    }
}

impl Gui {
    /// Engine events and timers (called every 100 ms).
    pub(super) fn tick(self: &Rc<Self>) {
        if self.engine.available() && !self.engine.applying.get() && self.connectivity.network.online() {
            self.refresh_contacts_if_due();
            self.refresh_calendar_if_due();
        }
        if !self.send_queue.pending.borrow().is_empty() {
            self.flush_sends(std::time::Instant::now());
        }
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(6) && let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Mail(key, update) => self.mail_activity(key, update),
                Event::Status(s) => {
                    self.record_activity(&s, false);
                    self.background_status(&s, false)
                }
                Event::Error(e) => {
                    self.record_activity(&e, true);
                    self.background_status(&e, true)
                }
                Event::Calendar(account) => self.calendar_sync.request_for(account),
                Event::Folders => {
                    self.folder_state.dirty.set(true);
                    if self.store.change_seq().is_ok_and(|seq| seq != self.rows.seq.get()) { self.rows.dirty.set(true); self.checks.notify(); }
                }
                Event::Changed(fid) => {
                    self.checks.notify();
                    self.folder_state.dirty.set(true);
                    if self.view_folders().contains(&fid) || self.list.sent_folders.borrow().contains(&fid) || !self.query().is_empty() {
                        self.rows.dirty.set(true);
                    }
                }
                Event::Body(id) => {
                    if self.folder_state.vip_pending.borrow().contains(&id) { self.notify_new_mail(); }
                    self.checks.notify();
                    if self.shown.get().is_some_and(|(s, _)| s == id) {
                        self.show_selected(true);
                    }
                    for w in self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) {
                        w.body_ready(self, id);
                    }
                }
                Event::Done(_) | Event::Found { .. } => {}
            }
        }
        if started.elapsed() >= Duration::from_millis(6) { dispatch::wake(); }
        if self.rows.last_reload.get().elapsed() >= Duration::from_secs(5)
            && self.checks_dirty.swap(false, std::sync::atomic::Ordering::AcqRel) {
            self.rows.dirty.set(true);
        }
        if self.folder_state.last_load.get().elapsed() > Duration::from_millis(700)
            && !self.folder_state.loading.get() && self.folder_state.dirty.replace(false) {
            self.reload_folders();
        }
        if self.rows.dirty.get() && Instant::now() >= self.row_refresh_due() {
            self.refresh_rows();
        }
        // Give errors a longer display time than routine status messages.
        let keep = if self.status.has_css_class("error") { Duration::from_secs(15) } else { Duration::from_secs(5) };
        if !self.status.text().is_empty() && self.status_at.get().elapsed() > keep {
            dialogs::show_status(&self.status, "", false);
        }
        if self.last_act.borrow().as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(20)) {
            self.last_act.borrow_mut().take();
            self.undo_act.set_visible(false);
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

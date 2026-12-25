//! Show what thurn-app reports.
use crate::Gui;
use std::{cell::Cell, collections::HashSet, rc::Rc, sync::atomic::{AtomicBool, Ordering}, task::{Poll, Waker}, time::{Duration, Instant}};
use thurn_app::{Ui, activity::Entry, config::Config, runtime::{self, Runtime}};
use thurn_pim::invite::Elsewhere;
use thurn_store::store::{Folder, Row};

pub fn install_runtime() {
    runtime::install(Runtime {
        spawn: |task| { slint::spawn_local(task).expect("event loop"); },
        sleep,
        wake,
    });
}

/// Shared with headless UI tests: one cancellable event-loop timer, never a sleeping thread.
pub(crate) fn sleep(delay: Duration) -> runtime::Task {
    // Slint drops waiting timers at exit. A channel would wake there and lock up on Linux.
    let state = Rc::new((Cell::new(false), Cell::new(None::<Waker>)));
    let (timer, fired) = (slint::Timer::default(), state.clone());
    timer.start(slint::TimerMode::SingleShot, delay, move || {
        fired.0.set(true);
        if let Some(waker) = fired.1.take() { waker.wake(); }
    });
    Box::pin(std::future::poll_fn(move |cx| {
        // Timer stops when dropped, so future keeps it.
        let _ = &timer;
        if state.0.get() { return Poll::Ready(()); }
        state.1.set(Some(cx.waker().clone()));
        Poll::Pending
    }))
}

/// Many senders cost one tick.
fn wake() {
    static QUEUED: AtomicBool = AtomicBool::new(false);
    if QUEUED.swap(true, Ordering::AcqRel) { return; }
    let queued = slint::invoke_from_event_loop(|| {
        QUEUED.store(false, Ordering::Release);
        if let Some(g) = Gui::current() { g.tick(); }
    });
    if queued.is_err() { QUEUED.store(false, Ordering::Release); }
}

impl Gui {
    pub fn tick(&self) {
        #[cfg(feature = "contacts")]
        let contacts = !crate::contacts::busy(self);
        #[cfg(not(feature = "contacts"))]
        let contacts = false;
        #[cfg(feature = "calendar")]
        let calendar = !crate::calendar::busy(self);
        #[cfg(not(feature = "calendar"))]
        let calendar = cfg!(feature = "tasks");
        self.process_pending(contacts, calendar);
        #[cfg(feature = "mail")]
        crate::mail::tick(self);
        if let Some(at) = self.next_deadline() { self.wake_at(at); }
    }

    pub fn status(&self, text: &str, error: bool) { Ui::status(self, text, error); }
}

impl Ui for Gui {
    fn status(&self, text: &str, error: bool) {
        #[cfg(feature = "mail")]
        crate::mail::status(self, text, error, true);
        #[cfg(not(feature = "mail"))]
        log::info!("{text}");
    }
    fn background_status(&self, text: &str, error: bool) {
        #[cfg(feature = "mail")]
        crate::mail::status(self, text, error, false);
    }
    fn alert(&self, title: &str, detail: &str) { self.alert_in(self.main_frame().as_ref(), title, detail); }
    fn confirm(&self, title: &str, detail: &str, action: &str, then: Box<dyn FnOnce()>) {
        self.confirm_in(self.main_frame().as_ref(), title, detail, action, then);
    }
    fn wake_at(&self, at: Instant) { Gui::wake_at(self, at); }
    fn mail_alert(&self, id: i64, title: &str, body: &str) { crate::system::notify(self, &format!("mail-{id}"), title, body, Some(id)); }
    fn event_alert(&self, id: i64, title: &str, body: &str) { crate::system::notify(self, &format!("event-{id}"), title, body, Some(id)); }
    fn sign_in_needed(&self, account: &str, needed: bool) {
        #[cfg(feature = "mail")]
        crate::mail::sign_in_needed(self, account, needed);
    }
    fn activity(&self, entry: &Entry, replaced: Option<usize>) {
        #[cfg(feature = "tools")]
        crate::tools::activity_changed(self, entry, replaced);
    }
    fn undo_changed(&self, messages: usize) {
        #[cfg(feature = "mail")]
        crate::mail::undo_changed(self, messages);
    }
    fn sends_changed(&self) {
        #[cfg(feature = "mail")]
        crate::mail::sends_changed(self);
    }
    fn folders_loaded(&self, folders: Vec<Folder>) {
        #[cfg(feature = "mail")]
        crate::mail::folders_loaded(self, folders);
        #[cfg(not(feature = "mail"))]
        self.set_folders(folders);
    }
    fn row_changed(&self, row: Row) {
        #[cfg(feature = "mail")]
        crate::mail::row_changed(self, row);
    }
    fn tags_changed(&self) {
        #[cfg(feature = "mail")]
        crate::mail::tags_changed(self);
    }
    fn priorities_changed(&self) {
        #[cfg(feature = "mail")]
        crate::mail::priorities_changed(self);
    }
    fn hide_rows(&self, ids: &[i64]) {
        #[cfg(feature = "mail")]
        crate::mail::hide_rows(self, ids);
    }
    fn moves_finished(&self) {
        #[cfg(feature = "mail")]
        crate::mail::moves_finished(self);
    }
    fn rows_stale(&self, folder: Option<i64>) {
        #[cfg(feature = "mail")]
        crate::mail::rows_stale(self, folder);
    }
    fn refresh_rows(&self) {
        #[cfg(feature = "mail")]
        crate::mail::refresh_rows(self);
    }
    fn reload_rows(&self) {
        #[cfg(feature = "mail")]
        crate::mail::reload_rows(self);
    }
    fn close_messages(&self, ids: &[i64]) {
        #[cfg(feature = "mail")]
        crate::mail::close_messages(self, ids);
    }
    fn read_state_set(&self, ids: &[i64], changed: bool) {
        #[cfg(feature = "mail")]
        crate::mail::read_state_set(self, ids, changed);
    }
    fn flags_saved(&self, failed_folders: &HashSet<i64>) {
        #[cfg(feature = "mail")]
        crate::mail::flags_saved(self, failed_folders);
        crate::system::flags_saved(self, failed_folders.is_empty());
    }
    fn body_ready(&self, id: i64) {
        #[cfg(feature = "mail")]
        crate::mail::body_ready(self, id);
    }
    fn refresh_message(&self) {
        #[cfg(feature = "mail")]
        crate::mail::refresh_message(self);
    }
    fn message_scanned(&self, id: Option<i64>) {
        #[cfg(feature = "mail")]
        crate::mail::message_scanned(self, id);
    }
    fn calendar_synced(&self, status: &str, elsewhere: Vec<Elsewhere>) {
        #[cfg(feature = "calendar")]
        crate::calendar::synced(self, status, elsewhere);
        #[cfg(feature = "tasks")]
        crate::tasks::synced(self, status);
        #[cfg(feature = "mail")]
        crate::mail::calendar_synced(self);
    }
    fn linked_deadlines_changed(&self) {
        self.tasks_changed();
        #[cfg(all(feature = "tasks", not(feature = "calendar")))]
        self.refresh_tasks();
    }
    fn contacts_synced(&self, status: &str) {
        #[cfg(feature = "contacts")]
        crate::contacts::synced(self, status);
    }
    fn contacts_loaded(&self, address_books: bool) {
        #[cfg(feature = "contacts")]
        crate::contacts::loaded(self, address_books);
        #[cfg(feature = "mail")]
        crate::mail::contacts_loaded(self);
    }
    #[cfg(feature = "mail")]
    fn mail_preferences_changed(&self, prefs: thurn_app::ui_state::MailPreferences) {
        let changed = self.threaded.replace(prefs.threads) != prefs.threads;
        self.state.borrow_mut().apply_mail_preferences(prefs);
        if changed {
            crate::mail::list::threading_changed(self);
            self.commands_changed();
        }
    }
    #[cfg(feature = "settings")]
    fn private_sync_finished(&self, failed: bool) {
        crate::settings::accounts::private_sync::background_finished(self, failed);
    }
    fn settings_applying(&self) {
        #[cfg(feature = "settings")]
        crate::settings::applying(self);
    }
    fn settings_applied(&self, result: anyhow::Result<()>, edit: anyhow::Result<Option<&'static str>>) {
        #[cfg(feature = "settings")]
        crate::settings::applied(self, result, edit);
    }
    fn refresh_settings(&self, cfg: Config, reconnect: bool) { crate::system::refresh_settings(self, cfg, reconnect); }
    fn import_complete(&self, notes: Vec<String>) {
        #[cfg(feature = "settings")]
        crate::settings::import_complete(self, notes);
    }
}

#[cfg(all(test, feature = "tasks"))]
#[test]
fn task_refresh_runs_after_reconnect_without_a_calendar_window() -> anyhow::Result<()> {
    let s = crate::testing::Session::new(0)?;
    let g = &s.gui;
    g.calendar_sync.request_for("first".into());
    g.tick();
    assert!(g.calendar_sync.pending(), "offline work must remain queued");
    g.set_online(true);
    g.tick();
    assert!(!g.calendar_sync.pending(), "task refresh was left pending");
    g.set_online(false);
    Ok(())
}

#[cfg(all(test, not(feature = "mail"), any(feature = "calendar", feature = "contacts", feature = "tasks")))]
#[test]
fn standalone_starts_without_mail_and_reconnects_only_enabled_services() -> anyhow::Result<()> {
    let s = crate::testing::Session::new(0)?;
    let g = &s.gui;
    assert!(g.engine.current.borrow().is_none());
    g.show_main();
    assert!(!g.frames.all().is_empty());
    g.set_online(true);
    assert_eq!(g.calendar_sync.pending(), g.services.calendar);
    assert_eq!(g.contact_sync.pending(), g.services.contacts);
    g.set_online(false);
    g.reload_sync(None);
    assert!(!g.engine.applying.get());
    assert!(g.engine.current.borrow().is_none());
    Ok(())
}

use crate::runtime;
use std::{cell::Cell, time::Duration};

/// Coalesce periodic, manual, and reconnect refreshes, including a reconnect during a sync.
#[derive(Default)]
pub struct Refresh {
    running: Cell<bool>,
    manual: Cell<bool>,
    running_all: Cell<bool>,
    last_success: Cell<Option<std::time::Instant>>,
    due: Cell<Option<std::time::Instant>>,
    accounts: std::cell::RefCell<std::collections::HashSet<String>>,
}

impl Refresh {
    #[cfg(any(test, feature = "test-support"))]
    pub fn pending(&self) -> bool { self.due.get().is_some() }
    pub fn running(&self) -> bool { self.running.get() }
    // Empty means a full refresh. Push must never narrow a pending manual
    // refresh or periodic reconciliation.
    pub fn request_for(&self, account: String) {
        if self.due.get().is_none() || !self.accounts.borrow().is_empty() {
            self.accounts.borrow_mut().insert(account);
            self.wake();
        }
    }
    pub(crate) fn take_accounts(&self) -> std::collections::HashSet<String> { self.accounts.take() }
    /// A simultaneous timer or push must not downgrade a manual refresh.
    pub fn request_manual(&self) {
        self.manual.set(true);
        self.request();
    }
    pub(crate) fn restore_manual(&self) { self.manual.set(true); }
    pub(crate) fn take_manual(&self) -> bool { self.manual.take() }
    // Opening another view doesn't imply a change on the server. Keep explicit
    // refreshes, reconnects, timers, edits and push notifications independent.
    pub fn request_view(&self) -> bool {
        if self.running_all.get() || self.last_success.get().is_some_and(|at| at.elapsed() < Duration::from_secs(15)) {
            log::debug!("Calendar view refresh skipped: reason=full refresh in progress or recently completed");
            return false;
        }
        self.request();
        true
    }
    pub(crate) fn succeeded(&self) {
        if self.running_all.get() { self.last_success.set(Some(std::time::Instant::now())); }
    }
    pub fn request(&self) {
        self.accounts.borrow_mut().clear();
        self.wake();
    }
    pub fn wake(&self) {
        self.due.set(Some(std::time::Instant::now()));
        runtime::wake();
    }
    pub fn start(&self) -> bool {
        if self.running.get()
            || !self
                .due
                .get()
                .is_some_and(|t| t <= std::time::Instant::now())
        {
            return false;
        }
        self.due.set(None);
        self.running.set(true);
        self.running_all.set(self.accounts.borrow().is_empty());
        self.last_success.set(None);
        true
    }
    pub(crate) fn retry_in(&self) -> Option<Duration> {
        self.due.get().map(|due| due.saturating_duration_since(std::time::Instant::now()))
    }
    pub fn finish(&self, retry: bool) {
        self.running.set(false);
        self.running_all.set(false);
        if retry { self.accounts.borrow_mut().clear(); }
        if self.due.get().is_some() {
            runtime::wake();
        } else if retry {
            self.due
                .set(Some(std::time::Instant::now() + Duration::from_secs(30)));
            runtime::spawn(async {
                runtime::sleep(Duration::from_secs(30)).await;
                runtime::wake();
            });
        }
    }
}

pub(crate) fn refresh_status(lines: &[(String, bool)], retry: bool, online: bool) -> &str {
    if let Some((error, _)) = lines.iter().find(|(_, error)| *error) {
        return error;
    }
    if !online {
        return "Offline · Sync will resume on reconnect";
    }
    if retry {
        return "Sync will resume shortly";
    }
    "Up to date"
}

#[test]
fn calendar_push_never_narrows_a_full_refresh() {
    let refresh = Refresh::default();
    refresh.request_for("one".into());
    refresh.request_for("two".into());
    refresh.request_for("one".into());
    assert!(refresh.start());
    assert_eq!(refresh.take_accounts().len(), 2);
    refresh.request_for("two".into());
    refresh.request_manual();
    refresh.request();
    refresh.request_for("one".into());
    assert!(!refresh.start());
    refresh.finish(false);
    assert!(refresh.start());
    assert!(refresh.take_accounts().is_empty());
    assert!(refresh.take_manual());
    assert!(!refresh.take_manual());
}

#[test]
fn opening_views_coalesces_only_successful_full_checks() {
    let r = Refresh::default();
    assert!(r.request_view() && r.start());
    assert!(!r.request_view());
    r.succeeded();
    r.finish(false);
    assert!(!r.request_view());
    r.request_manual();
    assert!(r.start() && r.take_manual());
    r.finish(false);
    assert!(r.request_view() && r.start());
    r.request_for("changed".into());
    r.finish(false);
    assert!(r.start());
    assert!(r.request_view());
}

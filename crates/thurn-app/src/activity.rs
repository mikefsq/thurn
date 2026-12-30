//! History of syncs, scans and errors.
use crate::{App, sync::MailUpdate};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service { Mail, Calendar, Tasks, Contacts, Downloads, ClamAV }

#[derive(Clone)]
pub struct Entry {
    pub at: jiff::ZonedDateTime,
    pub text: String,
    pub error: bool,
    pub scope: Option<(String, Service)>,
    pub count: usize,
    pub last_ok: Option<i64>,
    pub retry: Option<i64>,
    pub progress: Option<(usize, usize)>,
}

impl Entry {
    fn new(text: String, error: bool) -> Self {
        Self { at: jiff::ZonedDateTime::now(), text, error, scope: None, count: 1, last_ok: None, retry: None, progress: None }
    }

    pub fn scoped(mut self, key: String, service: Service) -> Self {
        self.scope = Some((key, service));
        self
    }

    pub fn is_scan(&self) -> bool {
        matches!(self.scope, Some((_, Service::ClamAV)))
    }

    pub(crate) fn merge(&mut self, old: &Self) {
        if self.error && old.error && !self.is_scan() { self.count += old.count; }
        if self.last_ok.is_none() { self.last_ok = old.last_ok; }
    }
}

/// Keep even a zero-change check for the last-success time without triggering a contacts reload.
#[derive(Default)]
pub struct PimBatch(Vec<PimResult>);

pub struct PimResult {
    key: String,
    result: Result<crate::SyncOutcome, String>,
    pending: bool,
    /// Tasks failed after this account's calendars had finished.
    tasks: bool,
}

impl PimBatch {
    pub(crate) fn successful(&self) -> bool { self.0.iter().all(|r| !r.pending && r.result.is_ok()) }

    pub fn add(&mut self, key: String, result: anyhow::Result<crate::SyncOutcome>) -> bool {
        let pending = match &result {
            Err(e) => crate::sync::network::interrupted(e),
            Ok(sync) => sync.pending_pages > 0,
        };
        let failed = result.as_ref().err().and_then(|e| e.downcast_ref::<crate::calendar::TaskSyncFailed>());
        let tasks = failed.is_some();
        if let Some(calendars) = failed.and_then(|f| f.calendars) {
            self.0.push(PimResult { key: key.clone(), result: Ok(calendars), pending: calendars.pending_pages > 0, tasks: false });
        }
        self.0.push(PimResult { key, result: result.map_err(|e| format!("{e:#}")), pending, tasks });
        pending
    }

    pub fn finish(self, app: &App, service: Service, lines: &mut Vec<(String, bool)>) {
        let online = app.network.online();
        let next = match service {
            Service::Calendar | Service::Tasks => app.calendar_sync.retry_in(),
            Service::Contacts => app.contact_sync.retry_in(),
            _ => None,
        };
        let failed: std::collections::HashSet<_> = self.0.iter().filter(|r| r.tasks).map(|r| r.key.clone()).collect();
        for PimResult { key, result, pending, tasks } in self.0 {
            let service = if tasks { Service::Tasks } else { service };
            if pending && result.is_err() && !online { continue; }
            let error = result.is_err();
            let changed = result.as_ref().is_ok_and(|r| r.changes > 0 || r.pending_pages > 0);
            let detail = result.map(|s| s.to_string()).unwrap_or_else(|e| e);
            if error {
                log::warn!(account = key.as_str(); "PIM sync: service={service:?} result={} retry_pending={pending}", failure(&detail));
            }
            if error || changed { lines.push((format!("{}: {service:?}: {detail}", app.account_label(&key)), error)); }
            // A full success also clears an earlier task failure.
            if service == Service::Calendar && !error && !failed.contains(&key)
                && app.activity.borrow().iter().any(|e| e.error && matches!(&e.scope, Some((k, Service::Tasks)) if *k == key))
            {
                app.push_activity(Entry::new("Tasks are syncing again".into(), false).scoped(key.clone(), Service::Tasks));
            }
            let mut entry = Entry::new(detail, error).scoped(key, service);
            if pending && online {
                entry.retry = next.map(|delay| entry.at.timestamp().as_second() + delay.as_secs() as i64);
            }
            app.push_activity(entry);
        }
    }
}

impl App {
    pub fn check_tooltip(&self) -> String {
        let history = self.activity.borrow();
        let mut text = String::from("Check all accounts now (F5)");
        for (i, a) in self.cfg().mail_accounts().enumerate() {
            let time = history.iter().rev().find(|e| {
                matches!(&e.scope, Some((key, Service::Mail)) if key == &a.name)
            }).and_then(|e| e.last_ok);
            let label = time.map(|t| crate::format_local(t, "%b %d %H:%M:%S"))
                .unwrap_or_else(|| "No success recorded".into());
            if i == 0 { text.push_str("\n\nLast successful mail checks"); }
            text.push_str(&format!("\n{} — {label}", a.label()));
        }
        text
    }

    pub fn record_activity(&self, text: &str, error: bool) {
        self.push_activity(Entry::new(text.into(), error));
    }

    pub fn mail_activity(&self, key: String, update: MailUpdate) {
        let e = match update {
            MailUpdate::Checked(text) => {
                self.ui(|ui| ui.sign_in_needed(&key, false));
                self.background_status(&format!("{}: {text}", self.account_label(&key)), false);
                Entry::new(text, false).scoped(key, Service::Mail)
            }
            MailUpdate::Failed { detail, retry, needs_sign_in } => {
                if needs_sign_in { self.ui(|ui| ui.sign_in_needed(&key, true)); }
                let mut e = Entry::new(detail, true).scoped(key.clone(), Service::Mail);
                e.retry = Some(e.at.timestamp().as_second() + retry.as_secs() as i64);
                e
            }
            MailUpdate::Download { folder, processed, total } => {
                let mut e = Entry::new(format!("{folder} · {processed} of {total} processed"), false).scoped(key, Service::Downloads);
                e.progress = Some((processed, total));
                e
            }
        };
        self.push_activity(e);
    }

    pub(crate) fn scan_activity(&self, text: String, error: bool, progress: Option<(usize, usize)>) {
        let mut e = Entry::new(text, error).scoped(String::new(), Service::ClamAV);
        e.progress = progress;
        self.push_activity(e);
    }

    pub(crate) fn push_activity(&self, mut e: Entry) {
        let mut history = self.activity.borrow_mut();
        let previous = history.iter().rposition(|old| match &e.scope {
            Some(_) => old.scope == e.scope,
            None => old.scope.is_none() && old.error == e.error && old.text == e.text,
        });
        if e.scope.is_some() && !e.is_scan() && !e.error && e.retry.is_none() && e.progress.is_none_or(|(done, total)| done >= total) {
            e.last_ok = Some(e.at.timestamp().as_second());
        }
        let replaced = previous.map(|i| history.len() - 1 - i);
        if let Some(i) = previous { e.merge(&history.remove(i).unwrap()); }
        history.push_back(e.clone());
        if history.len() > 1000 { history.pop_front(); }
        // A front end may read the history from these calls.
        drop(history);
        if e.error && let Some((key, service)) = &e.scope && !key.is_empty() && e.count == 1 {
            self.background_status(&format!("{} · {service:?} · {}. See Activity.", self.account_label(key), failure(&e.text)), true);
        }
        self.ui(|ui| ui.activity(&e, replaced));
    }
}

pub fn diagnostics_auth_error(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    ["sign in", "sign-in", "invalid_grant", "invalid_token", "unauthorized", "authentication failed",
     "authenticationfailed", "authentication failure", "login failed", "access token", "refresh token",
     "token expired", "401 ", "http 401", "535 "].iter().any(|s| t.contains(s))
}

pub fn failure(text: &str) -> &'static str {
    let t = text.to_ascii_lowercase();
    if t.contains("api is turned off") { "API turned off" }
    else if diagnostics_auth_error(&t) { "Check sign-in" }
    else if t.contains("certificate") || t.contains("tls") { "Secure connection failed" }
    else if t.contains("dns") || t.contains("name resolution") { "DNS lookup failed" }
    else if t.contains("timed out") || t.contains("timeout") { "Timed out" }
    else if t.contains("429") || t.contains("rate limit") { "Rate limited" }
    else if t.contains("403") || t.contains("permission denied") { "Access denied" }
    else if t.contains("connect") || t.contains("network") { "Connection failed" }
    else { "Failed" }
}

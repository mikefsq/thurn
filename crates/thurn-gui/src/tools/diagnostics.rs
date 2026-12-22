//! Build clipboard reports from fixed categories. Never copy a log line, account label,
//! endpoint, check label, folder name or service response into a support report.
use super::*;
use std::fmt::Write;
use thurn_core::accounts::{Check, Step};

pub(crate) fn diagnostics_auth_error(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    ["sign in", "sign-in", "invalid_grant", "invalid_token", "unauthorized", "authentication failed",
     "authenticationfailed", "authentication failure", "login failed", "access token", "refresh token",
     "token expired", "401 ", "http 401", "535 "].iter().any(|s| t.contains(s))
}

pub(crate) fn failure(text: &str) -> &'static str {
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

#[derive(Default)]
pub(crate) struct DoctorReport(Vec<(&'static str, &'static str, Option<u128>)>);

impl DoctorReport {
    pub fn reset(&mut self, steps: &[Step]) {
        self.0 = steps.iter().map(|s| (s.service(), "Pending", None)).collect();
    }
    pub fn finish(&mut self, i: usize, check: &Check, skipped: bool) {
        let (_, outcome, ms) = &mut self.0[i];
        *outcome = if skipped { "Skipped" } else { check.result.as_ref().map_or_else(|e| failure(e), |_| "Passed") };
        *ms = (!skipped).then_some(check.millis);
    }
}

impl Gui {
    fn diagnostics(&self, report: Option<&DoctorReport>) -> String {
        use thurn_core::build::{HASH, VERSION};
        let network = if self.connectivity.network.online() { "online" } else { "offline" };
        let mut out = format!("Thurn {VERSION} ({HASH}) · {} {} · GTK {}.{}.{} · {network}\n",
            std::env::consts::OS, std::env::consts::ARCH, gtk::major_version(), gtk::minor_version(), gtk::micro_version());
        if let Some(report) = report {
            out.push_str("Connection Doctor\n");
            for (i, (service, result, ms)) in report.0.iter().enumerate() {
                let duration = ms.map(|n| format!(" · {n} ms")).unwrap_or_default();
                let _ = writeln!(out, "{}. {service} · {result}{duration}", i + 1);
            }
        }
        let mut accounts = std::collections::HashMap::new();
        let activity = self.activity.borrow();
        let mut other = 0;
        for e in activity.iter().rev() {
            let Some((key, service)) = &e.scope else { other += usize::from(e.error); continue };
            if !key.is_empty() {
                let next = accounts.len() + 1;
                let id = accounts.entry(key).or_insert(next);
                let _ = write!(out, "Account {id} · ");
            }
            let state = if e.error && e.is_scan() { "Needs attention" } else if e.error { failure(&e.text) } else if e.retry.is_some() || e.progress.is_some_and(|(done, total)| done < total) { "In progress" } else { "OK" };
            let _ = write!(out, "{service:?} · {state}");
            if let Some((done, total)) = e.progress { let _ = write!(out, " · {done}/{total}"); }
            if e.count > 1 { let _ = write!(out, " · {} attempts", e.count); }
            if let Some(t) = e.last_ok { let _ = write!(out, " · last success {}", thurn_core::format_local(t, "%F %T")); }
            if let Some(t) = e.retry { let _ = write!(out, " · retry {}", thurn_core::format_local(t, "%F %T")); }
            out.push('\n');
        }
        let _ = writeln!(out, "Other errors: {other}");
        out
    }

    pub(crate) fn copy_diagnostics(&self, report: Option<&DoctorReport>) {
        self.window.clipboard().set_text(&self.diagnostics(report));
        self.set_status("Redacted diagnostics copied.", false);
    }
}

pub(crate) fn copy_button(gui: &Rc<Gui>, report: Option<Rc<RefCell<DoctorReport>>>) -> gtk::Button {
    let button = gtk::Button::with_label("Copy Redacted Diagnostics");
    button.set_tooltip_text(Some("Copy build, platform and check results without addresses, message content or server replies"));
    let weak = Rc::downgrade(gui);
    button.connect_clicked(move |b| {
        let Some(g) = weak.upgrade() else { return };
        g.copy_diagnostics(report.as_ref().map(|r| r.borrow()).as_deref());
        b.set_label("Copied");
        let weak = b.downgrade();
        glib::timeout_add_local_once(std::time::Duration::from_secs(2), move || {
            if let Some(b) = weak.upgrade() { b.set_label("Copy Redacted Diagnostics"); }
        });
    });
    button
}

#[test]
fn actionable_auth_errors_are_distinct_from_network_failures() {
    for error in ["HTTP 401 Unauthorized", "invalid_grant", "Sign in again", "535 Authentication failed"] {
        assert!(diagnostics_auth_error(error));
        assert_eq!(failure(error), "Check sign-in");
    }
    assert!(!diagnostics_auth_error("DNS lookup failed"));
    assert_eq!(failure("HTTP 403"), "Access denied");
    assert_eq!(failure("The Google Tasks API is turned off for the project behind this sign-in: 403 Forbidden"), "API turned off");
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn activity_and_diagnostics() -> anyhow::Result<()> {
    use crate::{live::tests::test_mailboxes, local_pim_test::find};
    use thurn_core::sync::MailUpdate;
    let (_app, gui, ..) = test_mailboxes()?;
    // This test drives the connection state and supplies its own mail events.
    crate::live::tests::stop_workers(&gui);
    gui.activity_window();
    let window = gui.windows.activity.borrow().as_ref().unwrap().window.clone();
    let has = |s: &str| find(window.upcast_ref(), &|l: &gtk::Label| l.text().contains(s)).is_some();
    gui.set_status("Saved", false);
    gui.mail_activity("first".into(), MailUpdate::Checked("Current".into()));
    let private = "HTTP 401 private.example secret@email.invalid token=do-not-copy";
    let banner = &gui.connectivity.sign_in;
    let transient = |key: &str| gui.mail_activity(key.into(), MailUpdate::Failed {
        detail: "Token renewal timed out".into(), retry: std::time::Duration::from_secs(60), needs_sign_in: false,
    });
    transient("second");
    assert!(!banner.get_visible());
    gui.mail_activity("second".into(), MailUpdate::Checked("Recovered".into()));
    let checked = gui.check_tooltip();
    assert!(checked.contains(&thurn_core::format_local(gui.activity.borrow().back().unwrap().last_ok.unwrap(), "%b %d %H:%M:%S")));
    let fail = |key: &str| gui.mail_activity(key.into(), MailUpdate::Failed {
        detail: private.into(), retry: std::time::Duration::from_secs(60), needs_sign_in: true,
    });
    fail("first");
    assert_eq!(gui.check_tooltip(), checked);
    assert!(banner.get_visible());
    let message = find(banner.upcast_ref(), &|_: &gtk::Label| true).unwrap().text();
    assert!(message.contains("first") && !message.contains("private.example"));
    assert!(find(banner.upcast_ref(), &|b: &gtk::Button| b.label().as_deref() == Some("Account Settings…")).is_some());
    let expander = || find(window.upcast_ref(), &|_: &gtk::Expander| true).unwrap();
    expander().set_expanded(true);
    fail("first");
    assert!(banner.row_at_index(1).is_none());
    assert!(expander().is_expanded());
    assert!(has("2 attempts") && has("Last success") && has("Retry scheduled"));
    fail("second");
    assert!(banner.row_at_index(1).is_some());
    assert_eq!(gui.status.text(), "Saved");
    gui.set_status("User error", true);
    gui.background_status("Update", false);
    assert_eq!(gui.status.text(), "User error");
    gui.mail_activity("first".into(), MailUpdate::Download { folder: "Sensitive".into(), processed: 3, total: 5 });
    assert!(find(window.upcast_ref(), &|p: &gtk::ProgressBar| p.fraction() == 0.6).is_some());
    let mut batch = super::PimBatch::default();
    let mut lines = vec![];
    assert!(!batch.add("first".into(), Ok(0.into())));
    batch.finish(&gui, super::Service::Calendar, &mut lines);
    assert!(lines.is_empty());
    let mut batch = super::PimBatch::default();
    let offline = std::io::Error::from(std::io::ErrorKind::TimedOut);
    assert!(batch.add("first".into(), Err(offline.into())));
    gui.connectivity.network.set_online(true);
    gui.calendar_sync.finish(true);
    batch.finish(&gui, super::Service::Calendar, &mut lines);
    assert!(lines[0].1);
    let data = gui.diagnostics(None);
    let calendar = data.lines().find(|l| l.contains("Calendar")).unwrap();
    assert!(calendar.contains("last success") && calendar.contains("retry"));
    // A task failure is reported as such and leaves the calendars healthy.
    use thurn_core::calendar::TaskSyncFailed;
    let state = |service: &str| {
        let data = gui.diagnostics(None);
        data.lines().find(|l| l.contains(&format!("· {service} ·"))).unwrap_or_default().to_owned()
    };
    let mut batch = super::PimBatch::default();
    let mut lines = vec![];
    let failed = TaskSyncFailed { calendars: Some(0.into()) };
    assert!(!batch.add("first".into(), Err(anyhow::anyhow!("403 Forbidden").context(failed))));
    batch.finish(&gui, super::Service::Calendar, &mut lines);
    assert!(lines.len() == 1 && lines[0].1 && lines[0].0.contains("Tasks: Task sync failed: 403"), "{lines:?}");
    assert!(state("Calendar").contains("OK"));
    assert!(state("Tasks").contains("Access denied"));
    let mut batch = super::PimBatch::default();
    batch.add("first".into(), Ok(0.into()));
    batch.finish(&gui, super::Service::Calendar, &mut vec![]);
    assert!(state("Tasks").contains("OK"));
    let mut report = DoctorReport::default();
    let steps = thurn_core::accounts::doctor_plan(&gui.cfg());
    assert!(steps.iter().all(|step| step.sign_in_account().is_none()));
    report.reset(&steps);
    report.finish(0, &Check { account: "personal".into(), what: "host.invalid".into(), millis: 27, result: Err(private.into()) }, false);
    let data = gui.diagnostics(Some(&report));
    for field in ["first", "second", "private.example", "token", "do-not-copy", "Sensitive", "personal", "host.invalid", "@"] {
        assert!(!data.contains(field), "{field}");
    }
    assert!(data.contains("IMAP · Check sign-in · 27 ms"));
    assert!(data.contains("3/5") && data.contains("2 attempts"));
    assert_eq!(data.matches("Mail · Check sign-in").count(), 2);
    gui.mail_activity("first".into(), MailUpdate::Checked("Recovered".into()));
    assert!(has("Recovered") && !has("2 attempts"));
    assert!(banner.get_visible() && banner.row_at_index(1).is_none());
    assert!(find(banner.upcast_ref(), &|l: &gtk::Label| l.text().contains("second")).is_some());
    transient("second");
    find(window.upcast_ref(), &|b: &gtk::Button| b.label().as_deref() == Some("Clear")).unwrap().emit_clicked();
    assert!(gui.activity.borrow().is_empty());
    assert!(banner.get_visible());
    gui.mail_activity("second".into(), MailUpdate::Checked("Current".into()));
    assert!(!banner.get_visible());
    let mut cfg = (*gui.cfg()).clone();
    // Exercise the registered-account action even on builds without publisher credentials.
    cfg.accounts[0].auth = serde_json::from_str(r#"{"method":"oauth2","provider":"microsoft","client_id":"fixture"}"#)?;
    gui.cfg.replace(std::sync::Arc::new(cfg.clone()));
    fail("first");
    assert!(find(banner.upcast_ref(), &|b: &gtk::Button| b.label().as_deref() == Some("Sign In Again…")).is_some());
    cfg.accounts[0].mail_enabled = false;
    gui.cfg.replace(std::sync::Arc::new(cfg));
    gui.refresh_sign_in_banner();
    assert!(!banner.get_visible());
    window.close();
    gui.window.close();
    Ok(())
}

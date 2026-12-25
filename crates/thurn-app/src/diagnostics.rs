//! Build clipboard reports from fixed categories. Never copy a log line, account label,
//! endpoint, check label, folder name or service response into a support report.
use crate::{App, accounts::{Check, Step}, activity::failure};
use std::fmt::Write;

pub enum Event {
    Start(usize),
    Done(usize, Check, bool),
}

/// Stop scheduling checks as soon as the requesting window has gone away.
pub fn run(
    paths: &crate::Paths,
    plan: &[Step],
    mut emit: impl FnMut(Event) -> bool,
) -> (usize, usize, usize) {
    let (mut done, mut bad, mut skipped) = (0, 0, 0);
    for (i, step) in plan.iter().enumerate() {
        let skip = step.skipped();
        if !skip && !emit(Event::Start(i)) {
            break;
        }
        let check = crate::send::block_on(step.run(paths));
        if skip {
            skipped += 1;
        } else {
            done += 1;
        }
        if check.result.is_err() {
            bad += 1;
        }
        if !emit(Event::Done(i, check, skip)) {
            break;
        }
    }
    (done, bad, skipped)
}

#[derive(Default)]
pub struct DoctorReport(Vec<(&'static str, &'static str, Option<u128>)>);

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

impl App {
    pub fn diagnostics(&self, version: &str, toolkit: &str, report: Option<&DoctorReport>) -> String {
        let network = if self.network.online() { "online" } else { "offline" };
        let mut out = format!("Thurn {version} · {} {} · {toolkit} · {network}\n", std::env::consts::OS, std::env::consts::ARCH);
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
            if let Some(t) = e.last_ok { let _ = write!(out, " · last success {}", crate::format_local(t, "%F %T")); }
            if let Some(t) = e.retry { let _ = write!(out, " · retry {}", crate::format_local(t, "%F %T")); }
            out.push('\n');
        }
        let _ = writeln!(out, "Other errors: {other}");
        out
    }
}

#[test]
fn actionable_auth_errors_are_distinct_from_network_failures() {
    use crate::activity::diagnostics_auth_error;
    for error in ["HTTP 401 Unauthorized", "invalid_grant", "Sign in again", "535 Authentication failed"] {
        assert!(diagnostics_auth_error(error));
        assert_eq!(failure(error), "Check sign-in");
    }
    assert!(!diagnostics_auth_error("DNS lookup failed"));
    assert_eq!(failure("HTTP 403"), "Access denied");
    assert_eq!(failure("The Google Tasks API is turned off for the project behind this sign-in: 403 Forbidden"), "API turned off");
}

//! Settings rules shared by every front end.
use crate::{
    App, accounts::GoogleAccess, checks, config::{Account, Auth, Config, DavKind, Provider, Window},
    engine::{addresses, mail_changed, sources},
};
use std::sync::Arc;

pub mod rules;

/// What a settings change touched.
pub struct Changed {
    pub accounts: bool,
    /// The mail worker must restart.
    pub workers: bool,
    pub mailboxes: bool,
    pub identities: bool,
    pub calendars: bool,
    pub reminders: bool,
    /// Sender checks or virus scans can now differ for the same message.
    pub verdicts: bool,
}

impl App {
    /// Use new settings, and refresh what depends on them outside the front end.
    /// Returns the old settings. The caller restarts the mail worker.
    pub fn replace_settings(&self, cfg: Arc<Config>, reconnect: bool) -> (Arc<Config>, Changed) {
        let old = self.cfg.replace(cfg.clone());
        if (old.view.notify, old.view.vip_only, old.view.vip_verified)
            != (cfg.view.notify, cfg.view.vip_only, cfg.view.vip_verified) {
            self.folder_state.vip_pending.borrow_mut().clear();
            // Enabling alerts should not replay mail received while they were off.
            if !old.view.notify && let Ok(id) = self.store.max_message_id() { self.notified_upto.set(id); }
        }
        if let Some(engine) = self.engine.current.borrow().as_ref() {
            engine.update_outgoing(cfg.clone());
        }
        crate::events::text::set_twelve_hour(cfg.calendar.twelve_hour());
        if old.logging != cfg.logging { crate::logging::configure(&cfg.logging); }

        let accounts = old.accounts != cfg.accounts || old.local != cfg.local;
        let mailboxes = accounts && old.mailbox_names().ne(cfg.mailbox_names());
        let identities = accounts && addresses(&old).ne(addresses(&cfg));
        let services = accounts || old.dav != cfg.dav;
        let service_changed = |kind| services && sources(&old, kind).ne(sources(&cfg, kind));
        let books = service_changed(DavKind::Carddav);
        let calendars = service_changed(DavKind::Caldav)
            || old.accounts.iter().filter(|a| a.enabled && a.tasks_enabled()).map(|a| &a.name)
                .ne(cfg.accounts.iter().filter(|a| a.enabled && a.tasks_enabled()).map(|a| &a.name));
        if self.services.contacts && (books || reconnect) { self.contact_sync.request(); }
        if (self.services.mail || self.services.contacts) && (books || identities) { self.reload_contacts(); }
        let apply_invitations = !old.calendar.auto_apply && cfg.calendar.auto_apply;
        if self.services.calendar {
            if apply_invitations { self.invite_check_due.set(true); }
            if calendars { self.calendar_sync.request_manual(); }
            else if apply_invitations || reconnect { self.calendar_sync.request(); }
            if old.calendar.sync_minutes != cfg.calendar.sync_minutes { self.start_calendar_sync(); }
        }

        let virus = old.filters.virus != cfg.filters.virus;
        let authentication = accounts && old.accounts.iter().any(|a| {
            cfg.account(&a.name).is_ok_and(|b| a.user() != b.user() || checks::trust_for(a) != checks::trust_for(b))
        });
        if mailboxes || virus { self.cancel_scan(); }
        if virus || authentication || mailboxes || identities || books || old.filters.spam != cfg.filters.spam {
            self.checks.reload();
        }
        let changed = Changed {
            accounts, mailboxes, identities, calendars,
            workers: self.services.mail && ((accounts && mail_changed(&old, &cfg)) || old.filters.scan_incoming() != cfg.filters.scan_incoming()),
            reminders: calendars || identities || old.calendar.reminders != cfg.calendar.reminders
                || old.calendar.notify_minutes != cfg.calendar.notify_minutes,
            verdicts: virus || authentication,
        };
        (old, changed)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum AcctType {
    Imap,
    Gmail,
    ICloud,
    Microsoft,
    Jmap,
}

impl AcctType {
    pub fn of(a: &Account) -> Self {
        match &a.auth {
            _ if a.jmap.is_some() => AcctType::Jmap,
            Auth::Oauth2 { provider: Provider::Google, .. } => AcctType::Gmail,
            Auth::Password { .. } if a.icloud_server() => AcctType::ICloud,
            Auth::Password { .. } if a.google_server()
                && [&a.cal, &a.dav].iter().all(|d| d.as_ref().is_none_or(|d| d.enabled == Some(false))) => AcctType::Gmail,
            Auth::Oauth2 { provider: Provider::Microsoft, .. } => AcctType::Microsoft,
            _ => AcctType::Imap,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AcctType::Imap => "IMAP",
            AcctType::Gmail => "Google",
            AcctType::ICloud => "iCloud",
            AcctType::Microsoft => "Microsoft 365",
            AcctType::Jmap => "JMAP",
        }
    }
}

/// Whether anything signs in through this account's Google OAuth grant.
pub fn oauth_in_use(cfg: &Config, acct: &Account) -> bool {
    let name = Some(acct.name.as_str());
    GoogleAccess::of(acct).oauth()
        || cfg.dav.iter().any(|d| d.enabled != Some(false) && d.oauth_account.as_deref() == name)
        || cfg.accounts.iter().flat_map(|a| [&a.dav, &a.cal]).flatten()
            .any(|d| d.enabled != Some(false) && d.oauth_account.as_deref() == name)
}

/// OAuth settings that can replace the built-in registration.
pub fn registration_keys(provider: Provider) -> &'static [&'static str] {
    match provider {
        Provider::Microsoft => &["client_id", "tenant"],
        Provider::Google => &["client_id", "client_secret"],
        Provider::Fastmail => &["client_id"],
    }
}

#[test]
fn disabling_an_account_excludes_all_services_without_erasing_preferences() -> anyhow::Result<()> {
    let s = crate::headless::Session::new(2)?;
    let mut cfg = (*s.app.cfg()).clone();
    let account = &mut cfg.accounts[0];
    assert!(account.enabled, "older configurations default to enabled");
    account.cal = Some(Default::default());
    account.dav = Some(Default::default());
    account.tasks_enabled = Some(true);
    let name = account.name.clone();
    s.app.replace_settings(cfg.clone().into(), false);
    cfg.accounts[0].enabled = false;
    let (_, changed) = s.app.replace_settings(cfg.clone().into(), false);
    assert!(changed.workers && changed.mailboxes && changed.calendars && changed.reminders);
    assert!(!cfg.mail_accounts().any(|a| a.name == name));
    assert!(!crate::addressbook::accounts(&cfg).iter().any(|a| a.name == name));
    assert!(!crate::calendar::accounts(&cfg).iter().any(|a| a.name == name));
    assert!(!crate::accounts::doctor_plan(&cfg).iter().any(|step| step.account == name));
    assert!(cfg.accounts[0].require_mail().is_err());
    assert!(cfg.accounts[0].mail_enabled && cfg.accounts[0].calendars_enabled() && cfg.accounts[0].tasks_enabled());
    s.app.set_folders(s.app.store.folders()?);
    assert!(!s.app.sidebar().iter().any(|n| n.key.first() == Some(&name)));
    cfg.accounts[0].enabled = true;
    let (_, changed) = s.app.replace_settings(cfg.clone().into(), false);
    assert!(changed.workers && changed.mailboxes && changed.calendars);
    assert!(cfg.mail_accounts().any(|a| a.name == name));
    assert!(crate::addressbook::accounts(&cfg).iter().any(|a| a.name == name));
    assert!(crate::calendar::accounts(&cfg).iter().any(|a| a.name == name));
    s.app.set_folders(s.app.store.folders()?);
    assert!(s.app.sidebar().iter().any(|n| n.key.first() == Some(&name)));
    Ok(())
}

/// How much to sync, or how often.
#[derive(Clone, Copy, PartialEq)]
pub enum Amount {
    All,
    None,
    Limit(u64),
}

impl From<Window> for Amount {
    fn from(window: Window) -> Self {
        match window {
            Window::All => Self::All,
            Window::None => Self::None,
            Window::Days(days) => Self::Limit(days.into()),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Units { Age, Size, Interval }

impl Units {
    pub fn choices(self) -> &'static [(&'static str, u64)] {
        match self {
            Self::Age => &[("days", 1), ("weeks", 7), ("months", 30), ("years", 365)],
            Self::Size => &[("bytes", 1), ("KiB", 1024), ("MiB", 1 << 20), ("GiB", 1 << 30)],
            Self::Interval => &[("seconds", 1), ("minutes", 60), ("hours", 3600)],
        }
    }

    pub fn encode(self, value: Amount) -> String {
        match value {
            Amount::All => "all".into(),
            Amount::None => "none".into(),
            Amount::Limit(n) => match self {
                Self::Age => format!("{n}d"),
                Self::Size => n.to_string(),
                Self::Interval => format!("{n}s"),
            },
        }
    }
}

#[test]
fn a_change_restarts_and_refreshes_only_what_uses_it() -> anyhow::Result<()> {
    let s = crate::headless::Session::new(3)?;
    let app = &s.app;
    let change = |edit: &dyn Fn(&mut Config)| {
        let mut cfg = (*app.cfg()).clone();
        edit(&mut cfg);
        app.replace_settings(cfg.into(), false).1
    };
    let c = change(&|cfg| cfg.view.smooth_scrolling = !cfg.view.smooth_scrolling);
    assert!(!(c.accounts || c.workers || c.mailboxes || c.identities || c.calendars || c.reminders || c.verdicts));
    assert!(!app.calendar_sync.start());

    let c = change(&|cfg| cfg.accounts[0].identities[0].address = "new@example.org".into());
    assert!(c.accounts && c.identities && c.reminders && !c.calendars && !c.mailboxes);

    app.notified_upto.set(0);
    change(&|cfg| cfg.view.notify = true);
    assert_eq!(app.notified_upto.get(), 3, "no alerts for mail received while they were off");

    let c = change(&|cfg| cfg.calendar.auto_apply = true);
    assert!(!c.workers && app.invite_check_due.get() && app.calendar_sync.start());
    Ok(())
}

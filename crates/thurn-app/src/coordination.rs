//! Per-profile desktop ownership. The OS releases each lock on exit. A second
//! calendar or address-book window can request work without running another timer.
use crate::{
    App, Paths,
    platform::permissions,
    refresh::Refresh,
    runtime,
    store::{self, AccountLock, Store},
};
use anyhow::Result;
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    time::Duration,
};

pub(crate) fn claim(paths: &Paths, service: &str) -> Result<Option<AccountLock>> {
    let dir = paths.data_dir.join("services");
    permissions::private_dir().recursive(true).create(&dir)?;
    store::lock_account(&dir, service)
}

#[derive(Default)]
pub(crate) struct Channel {
    owner: RefCell<Option<AccountLock>>,
    seen: RefCell<Option<String>>,
    requested: RefCell<Option<String>>,
}

#[derive(Default)]
pub(crate) struct Coordination {
    pub calendar: Channel,
    pub contacts: Channel,
    started: Cell<bool>,
    tasks_version: RefCell<Option<String>>,
    contacts_version: RefCell<Option<String>>,
    mail_version: RefCell<Option<String>>,
    annotations_version: RefCell<Option<String>>,
    config_version: RefCell<Option<String>>,
    visibility_version: RefCell<Option<String>>,
}

const CALENDAR: &str = "desktop.calendar";
const CONTACTS: &str = "desktop.contacts";

#[derive(serde::Serialize, serde::Deserialize)]
struct Request {
    id: String,
    manual: bool,
    // An empty set denotes a full pass. Several targeted changes can share one pass.
    accounts: HashSet<String>,
}

impl Channel {
    pub fn primary(&self) -> bool {
        self.owner.borrow().is_some()
    }

    // A request remains durable until completion. A request arriving mid-sync
    // has a new token and cannot be acknowledged by that earlier pass.
    fn poll(&self, app: &App, name: &str, refresh: &Refresh) -> Result<()> {
        let db = &app.store;
        if !self.primary() {
            self.owner.replace(claim(&app.paths, name)?);
        }
        if self.primary() {
            let pending = db.state("", name)?;
            if let Some(text) = pending.as_deref()
                && !refresh.running()
                && *self.requested.borrow() != pending
            {
                let request: Request = serde_json::from_str(text)?;
                self.requested.replace(pending);
                if name == CALENDAR && request.accounts.is_empty() {
                    app.invite_check_due.set(true);
                }
                if request.manual {
                    refresh.request_manual();
                } else if request.accounts.is_empty() {
                    refresh.request();
                } else {
                    for key in request.accounts {
                        refresh.request_for(key);
                    }
                }
            }
        } else {
            let stamp = db.state("", &format!("{name}.done"))?;
            if stamp.is_some() && self.seen.replace(stamp.clone()) != stamp {
                let status = if stamp.as_ref().is_some_and(|v| v.starts_with('!')) {
                    "Another Thurn window reported a sync problem"
                } else {
                    "Updated in another Thurn window"
                };
                if name == CALENDAR {
                    app.ui(|ui| ui.calendar_synced(status, vec![]));
                } else {
                    app.reload_contacts();
                    app.ui(|ui| ui.contacts_synced(status));
                }
            }
        }
        Ok(())
    }

    fn forward(
        &self,
        db: &Store,
        name: &str,
        manual: bool,
        accounts: HashSet<String>,
    ) -> Result<()> {
        db.transaction(|s| {
            let mut request = Request {
                id: token(false),
                manual,
                accounts,
            };
            if let Some(previous) = s.state("", name)? {
                let previous: Request = serde_json::from_str(&previous)?;
                request.manual |= previous.manual;
                if previous.accounts.is_empty() {
                    request.accounts.clear();
                } else if !request.accounts.is_empty() {
                    request.accounts.extend(previous.accounts);
                }
            }
            s.set_state("", name, Some(&serde_json::to_string(&request)?))
        })
    }

    fn complete(&self, db: &Store, name: &str, error: bool) -> Result<()> {
        db.transaction(|s| {
            if let Some(id) = self.requested.borrow().as_ref()
                && s.state("", name)?.as_ref() == Some(id)
            {
                s.set_state("", name, None)?;
            }
            s.set_state("", &format!("{name}.done"), Some(&token(error)))
        })?;
        self.requested.take();
        Ok(())
    }
}

fn token(flag: bool) -> String {
    format!("{}{}", if flag { "!" } else { "" }, uuid::Uuid::new_v4())
}

impl Coordination {
    fn publish(&self, db: &Store, key: &str, seen: &RefCell<Option<String>>) {
        if !self.started.get() {
            return;
        }
        let id = token(false);
        if db.set_state("", key, Some(&id)).is_ok() {
            seen.replace(Some(id));
        }
    }
}

impl App {
    pub fn contacts_updated(&self) {
        self.coordination.publish(
            &self.store,
            "private.changed.contacts",
            &self.coordination.contacts_version,
        );
    }

    pub(crate) fn tasks_updated(&self) {
        self.coordination.publish(
            &self.store,
            "private.changed.tasks",
            &self.coordination.tasks_version,
        );
    }

    fn poll_peers(&self) -> Result<()> {
        let c = &self.coordination;
        let config = self.store.state("", "private.changed.config")?;
        if config.is_some() && config != *c.config_version.borrow() && !self.engine.applying.get() {
            let cfg = crate::config::Config::existing(&self.paths.config_file)?;
            // A synced account can be removed or change connection details
            // while the incoming mail worker still holds the old configuration.
            let restart = self.services.mail && crate::engine::mail_changed(&self.cfg(), &cfg);
            self.ui(|ui| ui.refresh_settings(cfg, false));
            if restart {
                self.reload_sync(None);
            }
            c.config_version.replace(config);
        }
        if self.services.mail {
            let stamp = self.store.state("", "private.changed.annotations")?;
            if stamp.is_some() && stamp != *c.annotations_version.borrow() {
                c.annotations_version.replace(stamp);
                self.reload_folders();
                self.ui(|ui| {
                    ui.priorities_changed();
                    ui.reload_rows();
                });
            }
            let version = self.store.state("", "private.changed.mail")?;
            if version.is_some()
                && version != *c.mail_version.borrow()
                && let Some(text) = self.store.state("", crate::ui_state::MAIL)?
            {
                let prefs: crate::ui_state::MailPreferences = serde_json::from_str(&text)?;
                if self.mail_snapshot.borrow().as_ref() != Some(&prefs) {
                    self.mail_snapshot.replace(Some(prefs.clone()));
                    self.ui(|ui| ui.mail_preferences_changed(prefs));
                }
                c.mail_version.replace(version);
            }
        }
        if self.services.calendar {
            let stamp = self.store.state("", "private.changed.visibility")?;
            if stamp.is_some() && stamp != *c.visibility_version.borrow() {
                c.visibility_version.replace(stamp);
                self.ui(|ui| ui.calendar_synced("Calendar visibility updated", vec![]));
            }
            let version = self.store.state("", "private.changed.tasks")?;
            if version.is_some() && version != *c.tasks_version.borrow() {
                c.tasks_version.replace(version);
                self.ui(|ui| ui.linked_deadlines_changed());
            }
        }
        if self.services.calendar {
            c.calendar.poll(self, CALENDAR, &self.calendar_sync)?;
        }
        if self.services.contacts {
            c.contacts.poll(self, CONTACTS, &self.contact_sync)?;
        }
        if self.services.contacts || self.services.mail {
            let version = self.store.state("", "private.changed.contacts")?;
            if version.is_some() && version != *c.contacts_version.borrow() {
                c.contacts_version.replace(version);
                self.reload_contacts();
            }
        }
        Ok(())
    }

    pub(crate) fn coordinate(&self) -> bool {
        if self.coordination.started.replace(true) {
            return false;
        }
        for (area, version) in [
            ("config", &self.coordination.config_version),
            ("annotations", &self.coordination.annotations_version),
            ("visibility", &self.coordination.visibility_version),
        ] {
            if let Ok(stamp) = self.store.state("", &format!("private.changed.{area}")) {
                version.replace(stamp);
            }
        }
        if let Ok(stamp) = self.store.state("", "private.changed.contacts") {
            self.coordination.contacts_version.replace(stamp);
        }
        if let Ok(stamp) = self.store.state("", "private.changed.tasks") {
            self.coordination.tasks_version.replace(stamp);
        }
        if let Err(e) = self.poll_peers() {
            log::warn!("Cannot check desktop service ownership: {e}");
        }
        let weak = self.weak.clone();
        runtime::spawn(async move {
            loop {
                runtime::sleep(Duration::from_secs(3)).await;
                let Some(app) = weak.upgrade() else { break };
                if let Err(e) = app.poll_peers() {
                    log::warn!("Cannot check desktop requests: {e}");
                }
            }
        });
        true
    }

    fn channel(&self, calendar: bool) -> (&Channel, &'static str, &Refresh) {
        if calendar {
            (&self.coordination.calendar, CALENDAR, &self.calendar_sync)
        } else {
            (&self.coordination.contacts, CONTACTS, &self.contact_sync)
        }
    }

    pub(crate) fn begin_refresh(&self, calendar: bool) -> bool {
        let (c, name, refresh) = self.channel(calendar);
        if !refresh.start() {
            return false;
        }
        if !self.coordination.started.get() || c.primary() {
            return true;
        }
        let manual = refresh.take_manual();
        let result = c.forward(&self.store, name, manual, refresh.take_accounts());
        refresh.finish(result.is_err());
        if let Err(e) = result {
            if manual {
                refresh.restore_manual();
            }
            log::warn!("Cannot request desktop refresh: {e}");
        }
        false
    }

    pub(crate) fn end_refresh(&self, calendar: bool, retry: bool, error: bool) {
        let (c, name, refresh) = self.channel(calendar);
        refresh.finish(retry);
        if c.primary()
            && !retry
            && let Err(e) = c.complete(&self.store, name, error)
        {
            c.requested.take();
            log::warn!("Cannot report desktop refresh: {e}");
        }
    }
}

#[test]
fn requests_survive_owner_exit_and_mid_sync_changes() -> Result<()> {
    let s = crate::headless::Session::new(0)?;
    let a = &s.app;
    let first = Channel::default();
    let next = Channel::default();
    let refresh = Refresh::default();
    first.poll(a, CALENDAR, &refresh)?;
    next.poll(a, CALENDAR, &refresh)?;
    assert!(first.primary() && !next.primary());
    next.forward(&s.db, CALENDAR, true, HashSet::new())?;
    first.poll(a, CALENDAR, &refresh)?;
    assert!(refresh.start() && refresh.take_manual());
    next.forward(&s.db, CALENDAR, false, HashSet::new())?;
    first.complete(&a.store, CALENDAR, false)?;
    refresh.finish(false);
    drop(first);
    next.poll(a, CALENDAR, &refresh)?;
    assert!(next.primary() && refresh.start());
    next.complete(&a.store, CALENDAR, false)?;
    assert!(s.db.state("", CALENDAR)?.is_none());
    refresh.finish(false);
    let sender = Channel::default();
    for account in ["first", "second"] {
        sender.forward(&s.db, CALENDAR, false, HashSet::from([account.into()]))?;
    }
    next.poll(a, CALENDAR, &refresh)?;
    assert!(refresh.start());
    assert_eq!(
        refresh.take_accounts(),
        HashSet::from(["first".into(), "second".into()])
    );
    assert!(claim(&a.paths, "mail")?.is_none());
    Ok(())
}

#[test]
fn independent_desktop_process_forwards_to_profile_owner() -> Result<()> {
    use crate::{config::Config, pim::Services, sync::network::Network};
    const CHILD: &str = "THURN_TEST_PEER_PROFILE";
    let s = crate::headless::Session::new(0)?;
    if let Some(dir) = std::env::var_os(CHILD) {
        let data_dir = std::path::PathBuf::from(dir);
        let paths = Paths {
            config_file: data_dir.join("config.toml"),
            data_dir,
        };
        let cfg = Config::existing(&paths.config_file)?;
        assert!(claim(&paths, "mail")?.is_none());
        let services = Services {
            mail: false,
            calendar: true,
            contacts: false,
        };
        let peer = App::start_with_services(paths, cfg, Network::new(false), services)?;
        services.start(&peer);
        assert!(peer.engine.current.borrow().is_none());
        assert!(!peer.coordination.calendar.primary());
        peer.calendar_sync.request_manual();
        peer.set_online(true);
        peer.process_pending(false, true);
        assert!(!peer.calendar_sync.pending());
        assert!(!peer.calendar_sync.running());
        assert!(claim(&peer.paths, "private-sync")?.is_none());
        peer.tasks_updated();
        return Ok(());
    }
    let a = &s.app;
    a.services.start(a);
    assert!(a.coordination.calendar.primary());
    let _sync = claim(&a.paths, "private-sync")?.unwrap();
    let child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "coordination::independent_desktop_process_forwards_to_profile_owner",
        ])
        .env(CHILD, &a.paths.data_dir)
        .output()?;
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
    assert!(s.db.state("", "private.changed.tasks")?.is_some());
    a.poll_peers()?;
    assert!(a.begin_refresh(true));
    assert!(a.calendar_sync.take_manual());
    a.end_refresh(true, false, false);
    assert!(s.db.state("", CALENDAR)?.is_none());
    Ok(())
}

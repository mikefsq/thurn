//! The running mail worker and its replacement after a settings change.
use crate::{App, Paths, compose::Draft, config::{Config, DavKind}, jobs, runtime, send::ComposeAction, store::Store, sync::{Cmd, Engine, Event}};
use std::{cell::{Cell, RefCell}, sync::mpsc};

type EditStorage = Box<dyn FnOnce(&Paths) -> anyhow::Result<Option<&'static str>> + Send>;

pub enum StorageChange {
    Edit(EditStorage),
    Import(Box<crate::accounts::PreparedImport>),
}

pub struct LiveSync {
    pub current: RefCell<Option<Engine>>,
    mail_enabled: bool,
    pub tx: crate::sync::EventSender,
    pub applying: Cell<bool>,
    again: Cell<bool>,
    #[cfg(any(test, feature = "test-support"))]
    pub starts: Cell<usize>,
    #[cfg(any(test, feature = "test-support"))]
    pub closed_composers: Cell<usize>,
    pub pending: RefCell<Vec<(String, Cmd)>>,
}

impl LiveSync {
    pub fn new(engine: Option<Engine>, tx: crate::sync::EventSender) -> Self {
        Self {
            mail_enabled: engine.is_some(),
            current: RefCell::new(engine),
            tx,
            applying: Cell::new(false),
            again: Cell::new(false),
            #[cfg(any(test, feature = "test-support"))]
            starts: Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            closed_composers: Cell::new(0),
            pending: Default::default(),
        }
    }

    pub fn send(&self, key: &str, cmd: Cmd) {
        if let Some(engine) = self.current.borrow().as_ref() {
            engine.send(key, cmd);
        } else if self.applying.get() {
            self.pending.borrow_mut().push((key.to_owned(), cmd));
        } else if let Cmd::Compose { reply, .. } = cmd {
            let _ = reply.send(Err(
                "Mail sync is unavailable. Retry in Account Settings.".into()
            ));
        } else {
            let _ = self.tx.send(Event::Error(
                "Mail sync is unavailable. Retry in Account Settings.".into(),
            ));
        }
    }

    pub fn compose(
        &self,
        draft: Draft,
        action: ComposeAction,
    ) -> mpsc::Receiver<Result<String, String>> {
        let (reply, rx) = mpsc::channel();
        let account = draft.account.clone();
        self.send(
            &account,
            Cmd::Compose {
                draft: Box::new(draft),
                action,
                reply,
            },
        );
        rx
    }

    pub fn available(&self) -> bool {
        !self.mail_enabled || self.current.borrow().is_some()
    }
    pub fn composer_closed(&self) {
        #[cfg(any(test, feature = "test-support"))]
        self.closed_composers.set(self.closed_composers.get() + 1);
        if let Some(engine) = self.current.borrow().as_ref() {
            engine.composer_closed();
        }
    }

    pub fn browsed(&self) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.browsed();
        }
    }
    pub fn pim_sync_finished(&self) {
        if let Some(engine) = self.current.borrow().as_ref() {
            engine.pim_sync_finished();
        }
    }
    pub fn check_now(&self, account: Option<&str>, folder: Option<&str>) {
        if let Some(e) = self.current.borrow().as_ref() { e.check_now(account, folder); }
    }
    pub fn sync_now(&self) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.sync_now();
        }
    }
    pub(crate) fn sync_account(&self, key: &str) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.sync_account(key);
        }
    }

    pub fn refresh_maildir_watches(&self) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.refresh_maildir_watches();
        }
    }
}

// Presentation changes do not invalidate connections or interrupt downloads.
pub fn mail_changed(old: &Config, new: &Config) -> bool {
    if old
        .local
        .iter()
        .map(|l| (&l.name, &l.path))
        .ne(new.local.iter().map(|l| (&l.name, &l.path)))
    {
        return true;
    }
    old.mail_accounts().count() != new.mail_accounts().count()
        || old.mail_accounts().zip(new.mail_accounts()).any(|(a, b)| {
            if a == b {
                return false;
            }
            let mut normalized = a.clone();
            normalized.display_name.clone_from(&b.display_name);
            normalized.color.clone_from(&b.color);
            normalized.maildir_name.clone_from(&b.maildir_name);
            &normalized != b
        })
}

// Compare the enabled sources for each service separately. Moving a password
// into secure storage changes neither the source nor its visible collections.
pub fn sources(cfg: &Config, kind: DavKind) -> impl Iterator<Item = impl PartialEq> {
    let linked = cfg.accounts.iter().filter(|a| a.enabled).filter_map(move |a| {
        let d = match kind { DavKind::Carddav => &a.dav, DavKind::Caldav => &a.cal }.as_ref()?;
        let url = if d.jmap { a.jmap.as_ref().map(|j| j.url.as_str()) } else { d.url.as_deref() };
        (d.enabled != Some(false)).then(|| (
            &a.name, &a.display_name, d.user.as_deref().unwrap_or_else(|| a.user()), url,
            &d.oauth_account, &d.password_cmd, &d.allowed_origins, Some(&d.mail_accounts), d.jmap,
        ))
    });
    linked.chain(cfg.dav.iter().filter(move |d| d.kind == kind && d.enabled != Some(false))
        .map(|d| (&d.name, &d.display_name, d.user.as_str(), Some(d.url.as_str()),
            &d.oauth_account, &d.password_cmd, &d.allowed_origins, d.mail_accounts.as_ref(), false)))
}

pub fn addresses(cfg: &Config) -> impl Iterator<Item = (&str, bool, &str)> {
    cfg.accounts.iter().flat_map(|a| a.identities.iter()
        .map(|i| (a.name.as_str(), a.enabled && a.mail_enabled, i.address.as_str())))
}

pub fn mailbox_styles(cfg: &Config) -> impl Iterator<Item = (&str, &str, String)> {
    cfg.mailbox_names().map(|key| (key, cfg.account_label(key), cfg.account_color(key)))
}

impl App {
    /// Keep the old location valid until its last outstanding command finishes.
    pub fn change_storage(
        &self,
        change: impl FnOnce(&Paths) -> anyhow::Result<Option<&'static str>> + Send + 'static,
    ) {
        if self.engine.applying.get() {
            self.set_status("Wait for the current settings change to finish.", true);
            return;
        }
        self.reload_sync(Some(StorageChange::Edit(Box::new(change))));
    }

    pub fn restore_accounts(&self, snapshot: crate::accounts::PreparedImport) {
        if self.engine.applying.get() {
            return self.set_status("Wait for the current settings change before importing.", true);
        }
        self.set_status("Restoring accounts…", false);
        self.reload_sync(Some(StorageChange::Import(Box::new(snapshot))));
    }

    pub fn reload_sync(&self, change: Option<StorageChange>) {
        if self.engine.applying.replace(true) {
            self.engine.again.set(true);
            return;
        }
        if !self.services.mail && change.is_none() {
            self.engine.applying.set(false);
            return;
        }
        self.ui(|ui| ui.settings_applying());
        let g = self.rc();
        let mut previous = g.engine.current.take();
        runtime::spawn(async move {
            let importing = matches!(change, Some(StorageChange::Import(_)));
            let mut restored = None;
            let storage = change.is_some();
            let mut change = change;
            let mut edit = Ok(None);
            let result = loop {
                let (paths, tx, network) = (
                    g.paths.clone(),
                    g.engine.tx.clone(),
                    g.network.clone(),
                );
                let mail = g.services.mail;
                let job = change.take();
                // A purge must not race a calendar or address book refresh that
                // could repopulate the deleted cache. The GTK loop stays active.
                while storage && (g.contact_sync.running() || g.calendar_sync.running()) {
                    runtime::sleep(std::time::Duration::from_millis(100)).await;
                }
                let result = jobs::work("mail", move || {
                    if let Some(mut previous) = previous {
                        previous.stop();
                    }
                    // Even a rejected edit needs the old configuration running again.
                    let edit = job.map(|change| match change {
                        StorageChange::Edit(edit) => edit(&paths).map(|warning| (warning, None)),
                        StorageChange::Import(snapshot) => snapshot.install(&paths, true).map(|(_, notes)| (None, Some(notes))),
                    });
                    let start = (|| {
                        let store = Store::open(&paths)?;
                        let cfg = Config::existing(&paths.config_file)?;
                        let engine = mail.then(|| Engine::start_with_network(&cfg, &paths, tx, false, &store, network)).transpose()?;
                        anyhow::Ok((cfg, engine))
                    })();
                    (edit, start)
                })
                .await;
                let result = match result {
                    Ok((outcome, start)) => {
                        if let Some(outcome) = outcome {
                            edit = outcome.map(|(warning, notes)| {
                                restored = notes;
                                warning
                            });
                        }
                        start.and_then(|(cfg, engine)| {
                            g.store.refresh_roots(&g.paths)?;
                            #[cfg(any(test, feature = "test-support"))]
                            if mail { g.engine.starts.set(g.engine.starts.get() + 1); }
                            g.engine.current.replace(engine);
                            if storage && !g.engine.again.get() {
                                g.ui(|ui| ui.refresh_settings(cfg, true));
                            }
                            Ok(())
                        })
                    }
                    Err(_) => Err(anyhow::anyhow!(
                        "Mail worker stopped while applying settings."
                    )),
                };
                if !g.engine.again.replace(false) {
                    break result;
                }
                previous = g.engine.current.take();
            };
            g.engine.applying.set(false);
            runtime::wake();
            for (key, cmd) in g.engine.pending.take() {
                g.engine.send(&key, cmd);
            }
            if let Err(e) = &result {
                g.set_status(&format!("Could not start mail sync: {e:#}"), true);
            } else if let Err(e) = &edit {
                g.set_status(&format!("Could not change storage: {e:#}"), true);
            }
            if importing && let Err(e) = &edit {
                g.ui(|ui| ui.alert("Could not import accounts", &format!("{e:#}")));
            }
            g.ui(|ui| ui.settings_applied(result, edit));
            if g.services.mail { g.reload_folders(); }
            if let Some(notes) = restored { g.ui(|ui| ui.import_complete(notes)); }
        });
    }
}

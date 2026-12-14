//! Apply account settings without replacing the GTK application or its windows.
use super::*;
use thurn_core::{compose::Draft, send::ComposeAction};

type StorageChange = Box<dyn FnOnce(&Paths) -> anyhow::Result<Option<&'static str>> + Send>;

pub(super) struct LiveSync {
    current: RefCell<Option<Engine>>,
    tx: mpsc::Sender<Event>,
    pub(super) applying: Cell<bool>,
    again: Cell<bool>,
    pending: RefCell<Vec<(String, Cmd)>>,
}

impl LiveSync {
    pub(super) fn new(engine: Engine, tx: mpsc::Sender<Event>) -> Self {
        Self {
            current: RefCell::new(Some(engine)),
            tx,
            applying: Cell::new(false),
            again: Cell::new(false),
            pending: Default::default(),
        }
    }

    pub(super) fn send(&self, key: &str, cmd: Cmd) {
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

    pub(super) fn compose(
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

    pub(super) fn available(&self) -> bool {
        self.current.borrow().is_some()
    }
    pub(super) fn sync_now(&self) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.sync_now();
        }
    }
    pub(super) fn sync_account(&self, key: &str) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.sync_account(key);
        }
    }
    pub(super) fn sync_folder(&self, key: &str, folder: &str) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.sync_folder(key, folder);
        }
    }
    pub(super) fn refresh_maildir_watches(&self) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.refresh_maildir_watches();
        }
    }
}

// Presentation changes do not invalidate connections or interrupt downloads.
fn mail_changed(old: &Config, new: &Config) -> bool {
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

impl Gui {
    pub(super) fn apply_settings(self: &Rc<Self>, cfg: Config, reconnect: bool) {
        let changed = self.refresh_settings(cfg, reconnect);
        if reconnect || changed || self.engine.current.borrow().is_none() {
            self.reload_sync(None);
        }
    }

    fn refresh_settings(self: &Rc<Self>, cfg: Config, reconnect: bool) -> bool {
        let cfg = Arc::new(cfg);
        let old = self.cfg.replace(cfg.clone());
        let accounts_changed = old.accounts != cfg.accounts || old.local != cfg.local;
        let workers_changed = accounts_changed && mail_changed(&old, &cfg);
        if self.default_view() != cfg.view.default {
            self.apply_default_view(cfg.view.default);
        }
        self.set_smooth_scrolling(cfg.view.smooth_scrolling);
        self.scroll_lines
            .set(cfg.view.list_scroll_lines.unwrap_or(0.0));
        self.set_message_lines(cfg.view.message_scroll_lines.unwrap_or(0.0));
        thurn_core::logging::configure(&cfg.logging);
        *self.list.tags.borrow_mut() = cfg
            .tags()
            .iter()
            .map(|t| (t.keyword(), t.color.clone(), t.name.clone()))
            .collect();
        *self.searches.borrow_mut() = cfg.searches.clone();
        self.fill_saved_searches();
        if accounts_changed {
            self.account_style
                .load_from_string(&folders::account_css(&cfg));
            menus::refresh_accounts(self);
            if old.mailbox_names().ne(cfg.mailbox_names()) {
                self.folder_cache.replace(Default::default());
                self.active_folder.take();
                self.row_context.take();
            }
            self.reload_folders();
        }
        if accounts_changed || old.dav != cfg.dav || reconnect {
            self.contact_sync.request();
            self.calendar_sync.request();
            self.reload_contacts();
            if let Some(w) = self.abook.borrow().as_ref() {
                w.reload();
            }
            if let Some(w) = self.calact_win.borrow().as_ref() {
                w.refresh();
            }
        }
        if old.calendar != cfg.calendar || old.subscriptions != cfg.subscriptions {
            self.calendar_sync.request();
            self.start_calendar_sync();
        }
        if let Some(w) = self.calwin.borrow().as_ref() {
            w.refresh();
        }
        self.show_selected_again();
        self.checks.reload();
        workers_changed
    }

    /// Keep the old location valid until its last outstanding command finishes.
    pub(super) fn change_storage(
        self: &Rc<Self>,
        change: impl FnOnce(&Paths) -> anyhow::Result<Option<&'static str>> + Send + 'static,
    ) {
        if self.engine.applying.get() {
            self.set_status("Wait for the current settings change to finish.", true);
            return;
        }
        self.reload_sync(Some(Box::new(change)));
    }

    fn reload_sync(self: &Rc<Self>, change: Option<StorageChange>) {
        if self.engine.applying.replace(true) {
            self.engine.again.set(true);
            return;
        }
        if let Some(s) = self.settings.borrow().as_ref() {
            s.applying();
        }
        let g = self.clone();
        let previous = self.engine.current.take();
        let (paths, tx, network) = (
            self.paths.clone(),
            self.engine.tx.clone(),
            self.connectivity.network.clone(),
        );
        glib::spawn_future_local(async move {
            let storage = change.is_some();
            // A purge must not race a calendar or address book refresh that
            // could repopulate the deleted cache. The GTK loop stays active.
            while storage && (g.contact_sync.running() || g.calendar_sync.running()) {
                glib::timeout_future(std::time::Duration::from_millis(100)).await;
            }
            let result = gio::spawn_blocking(move || {
                if let Some(mut previous) = previous {
                    previous.stop();
                }
                // Even a rejected edit needs the old configuration running again.
                let edit = change.map_or(Ok(None), |change| change(&paths));
                let store = match Store::open(&paths) {
                    Ok(store) => store,
                    Err(error) => return Err(edit.err().unwrap_or(error)),
                };
                let cfg = Config::load_for_setup(&paths.config_file)?;
                let engine = Engine::start_with_network(&cfg, &paths, tx, false, &store, network)?;
                anyhow::Ok((cfg, engine, edit))
            })
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "Mail worker stopped while applying settings."
                ))
            });
            let mut edit = Ok(None);
            let result = result.and_then(|(cfg, engine, change)| {
                edit = change;
                g.store.refresh_roots(&g.paths)?;
                g.engine.current.replace(Some(engine));
                if storage && !g.engine.again.get() {
                    g.refresh_settings(cfg, true);
                }
                Ok(())
            });
            g.engine.applying.set(false);
            if g.engine.again.replace(false) {
                g.reload_sync(None);
                return;
            }
            for (key, cmd) in g.engine.pending.take() {
                g.engine.send(&key, cmd);
            }
            if let Err(e) = &result {
                g.set_status(&format!("Could not start mail sync: {e:#}"), true);
            } else if let Err(e) = &edit {
                g.set_status(&format!("Could not change storage: {e:#}"), true);
            }
            let settings = g.settings.borrow().clone();
            if let Some(s) = settings {
                s.applied(result, edit);
            }
            g.reload_folders();
        });
    }
}

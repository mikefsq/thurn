//! Apply account settings without replacing the GTK application or its windows.
use super::*;
use thurn_core::{checks, compose::Draft, config::DavKind, send::ComposeAction};

type EditStorage = Box<dyn FnOnce(&Paths) -> anyhow::Result<Option<&'static str>> + Send>;
enum StorageChange {
    Edit(EditStorage),
    Import(Box<thurn_core::accounts::PreparedImport>),
}

pub(super) struct LiveSync {
    current: RefCell<Option<Engine>>,
    tx: thurn_core::sync::EventSender,
    pub(super) applying: Cell<bool>,
    again: Cell<bool>,
    #[cfg(test)]
    starts: Cell<usize>,
    #[cfg(test)]
    pub(crate) closed_composers: Cell<usize>,
    pending: RefCell<Vec<(String, Cmd)>>,
}

impl LiveSync {
    pub(super) fn new(engine: Engine, tx: thurn_core::sync::EventSender) -> Self {
        Self {
            current: RefCell::new(Some(engine)),
            tx,
            applying: Cell::new(false),
            again: Cell::new(false),
            #[cfg(test)]
            starts: Cell::new(0),
            #[cfg(test)]
            closed_composers: Cell::new(0),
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
    pub(super) fn composer_closed(&self) {
        #[cfg(test)]
        self.closed_composers.set(self.closed_composers.get() + 1);
        if let Some(engine) = self.current.borrow().as_ref() {
            engine.composer_closed();
        }
    }

    pub(super) fn browsed(&self) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.browsed();
        }
    }
    pub(super) fn pim_sync_finished(&self) {
        if let Some(engine) = self.current.borrow().as_ref() {
            engine.pim_sync_finished();
        }
    }
    pub(super) fn check_now(&self, account: Option<&str>, folder: Option<&str>) {
        if let Some(e) = self.current.borrow().as_ref() { e.check_now(account, folder); }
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

// Compare the enabled sources for each service separately. Moving a password
// into secure storage changes neither the source nor its visible collections.
fn sources(cfg: &Config, kind: DavKind) -> impl Iterator<Item = impl PartialEq> {
    let linked = cfg.accounts.iter().filter_map(move |a| {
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

fn addresses(cfg: &Config) -> impl Iterator<Item = (&str, bool, &str)> {
    cfg.accounts.iter().flat_map(|a| a.identities.iter()
        .map(|i| (a.name.as_str(), a.mail_enabled, i.address.as_str())))
}

fn mailbox_styles(cfg: &Config) -> impl Iterator<Item = (&str, &str, String)> {
    cfg.mailbox_names().map(|key| (key, cfg.account_label(key), cfg.account_color(key)))
}

impl Gui {
    pub(super) async fn reload_config(self: &Rc<Self>) {
        self.reload_with(async || {
            let file = self.paths.config_file.clone();
            gio::spawn_blocking(move || Config::load_for_setup(&file)).await
                .map_err(|_| anyhow::anyhow!("Settings loader stopped."))?
        }).await;
    }

    async fn reload_with(self: &Rc<Self>, mut load: impl AsyncFnMut() -> anyhow::Result<Config>) {
        loop {
            let before = self.cfg();
            let result = load().await;
            if !Arc::ptr_eq(&before, &self.cfg()) { continue; }
            match result {
                Ok(cfg) => { self.refresh_settings(cfg, false); }
                Err(e) => self.set_status(&format!("Cannot reload settings: {e:#}"), true),
            }
            break;
        }
    }

    pub(super) fn apply_settings(self: &Rc<Self>, cfg: Config, reconnect: bool) {
        let changed = self.refresh_settings(cfg, reconnect);
        if reconnect || changed || self.engine.current.borrow().is_none() {
            self.reload_sync(None);
        }
    }

    fn refresh_settings(self: &Rc<Self>, cfg: Config, reconnect: bool) -> bool {
        let cfg = Arc::new(cfg);
        let old = self.cfg.replace(cfg.clone());
        if (old.view.notify, old.view.vip_only, old.view.vip_verified)
            != (cfg.view.notify, cfg.view.vip_only, cfg.view.vip_verified) {
            self.folder_state.vip_pending.borrow_mut().clear();
            // Enabling alerts should not replay mail received while they were off.
            if !old.view.notify && let Ok(id) = self.store.max_message_id() { self.notified_upto.set(id); }
        }
        let accounts_changed = old.accounts != cfg.accounts || old.local != cfg.local;
        if accounts_changed {
            self.update_workspace();
            self.refresh_sign_in_banner();
        }
        let workers_changed = (accounts_changed && mail_changed(&old, &cfg))
            || old.filters.scan_incoming() != cfg.filters.scan_incoming();
        if let Some(engine) = self.engine.current.borrow().as_ref() {
            engine.update_outgoing(cfg.clone());
        }
        #[cfg(unix)]
        if old.view.unread_badge != cfg.view.unread_badge {
            self.badge.update(cfg.view.unread_badge, self.folders.inbox_unread());
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if old.view.background != cfg.view.background {
            #[cfg(target_os = "linux")]
            self.tray.configure(self);
            if !cfg.view.background && !self.window.is_visible() {
                self.window.present();
            }
        }
        #[cfg(target_os = "macos")]
        if old.view.macos_menu_bar != cfg.view.macos_menu_bar || old.view.unread_badge != cfg.view.unread_badge {
            self.tray.update(self);
        }
        #[cfg(target_os = "linux")]
        {
            if old.view.background != cfg.view.background || old.view.start_at_login != cfg.view.start_at_login {
                let enabled = self.background_enabled() && cfg.view.start_at_login;
                if self.window.application().is_some_and(|a| !a.flags().contains(gio::ApplicationFlags::NON_UNIQUE))
                    && let Err(e) = background::autostart(enabled) {
                    self.set_status(&format!("Could not change startup at login: {e}"), true);
                }
            }
        }
        if old.view.mark_read_seconds != cfg.view.mark_read_seconds
            && let Some(at) = self.shown_at.get()
        {
            self.wake_at(at + cfg.view.mark_read_delay());
        }
        if self.default_view() != cfg.view.default {
            self.default_view_action.set_state(&cfg.view.default.as_str().to_variant());
        }
        #[cfg(feature = "blitz")]
        {
            self.html.configure(&cfg.view);
            let windows: Vec<_> = self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade).collect();
            for w in windows {
                w.pane().html.configure(&cfg.view);
            }
        }
        if old.view.reading_width != cfg.view.reading_width {
            self.fit_text_readers();
        }
        if old.view.smooth_scrolling != cfg.view.smooth_scrolling {
            self.set_smooth_scrolling(cfg.view.smooth_scrolling);
        }
        if old.view.list_scroll_lines != cfg.view.list_scroll_lines {
            self.scroll_lines.set(cfg.view.list_scroll_lines.unwrap_or(0.0));
        }
        if old.view.message_scroll_lines != cfg.view.message_scroll_lines {
            self.set_message_lines(cfg.view.message_scroll_lines.unwrap_or(0.0));
        }
        if old.logging != cfg.logging { thurn_core::logging::configure(&cfg.logging); }
        if old.tags != cfg.tags {
            *self.list.tags.borrow_mut() = cfg.tags().iter()
                .map(|t| (t.keyword(), t.color.clone(), t.name.clone())).collect();
        }
        if old.searches != cfg.searches || old.search_folders != cfg.search_folders {
            self.fill_saved_searches();
            self.rebuild_sidebar();
        }

        let mailbox_set = accounts_changed && old.mailbox_names().ne(cfg.mailbox_names());
        if accounts_changed && mailbox_styles(&old).ne(mailbox_styles(&cfg)) {
            self.account_style.load_from_string(&folders::account_css(&cfg));
            self.preview.refresh_account(&cfg);
            for w in self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) {
                w.pane().p.refresh_account(&cfg);
                w.update_window_title(self);
            }
            for composer in self.send_queue.composers.borrow().iter() {
                composer.update_window_title();
            }
            menus::refresh_accounts(self);
            if mailbox_set {
                self.rows.cache.replace(Default::default());
                self.rows.active.take();
                self.rows.context.take();
            }
            self.reload_folders();
        }

        let identities = accounts_changed && addresses(&old).ne(addresses(&cfg));
        let services = accounts_changed || old.dav != cfg.dav;
        let service_changed = |kind| services && sources(&old, kind).ne(sources(&cfg, kind));
        let books = service_changed(DavKind::Carddav);
        let calendars = service_changed(DavKind::Caldav);
        if books || reconnect { self.contact_sync.request(); }
        if books || identities { self.reload_contacts(); }
        if !old.calendar.auto_apply && cfg.calendar.auto_apply {
            self.invite_check_due.set(true);
            self.calendar_sync.request();
        }
        if calendars || reconnect {
            self.calendar_sync.request();
            if let Some(w) = self.windows.cal_activity.borrow().as_ref() { w.refresh(); }
        }
        if old.calendar.sync_minutes != cfg.calendar.sync_minutes { self.start_calendar_sync(); }
        // Subscription jobs already update the cache. A rename needs one
        // sidebar refresh, without another trip to the server.
        let collections = calendars || old.subscriptions != cfg.subscriptions;
        if collections || old.calendar != cfg.calendar || reconnect { self.refresh_tasks(); }
        if (collections || old.calendar != cfg.calendar)
            && let Some(w) = self.windows.calendar.borrow().as_ref()
        {
            w.apply_preferences(&cfg.calendar, collections);
        }
        let reminders = calendars || identities || old.calendar.reminders != cfg.calendar.reminders
            || old.calendar.notify_minutes != cfg.calendar.notify_minutes;
        if reminders { self.refresh_reminders(); }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if !reminders && (old.view.tray_events != cfg.view.tray_events || old.calendar.private_reminders != cfg.calendar.private_reminders) {
            self.tray.refresh_events(self);
        }

        let virus = old.filters.virus != cfg.filters.virus;
        let authentication = accounts_changed && old.accounts.iter().any(|a| {
            cfg.account(&a.name).is_ok_and(|b| a.user() != b.user() || checks::trust_for(a) != checks::trust_for(b))
        });
        if mailbox_set || virus { self.cancel_scan(); }
        if virus || authentication || old.tags != cfg.tags {
            self.refresh_scan_views();
        } else if calendars || identities {
            self.refresh_invitations();
        }
        if virus || authentication || mailbox_set || identities || books || old.filters.spam != cfg.filters.spam {
            self.checks.reload();
        }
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
        self.reload_sync(Some(StorageChange::Edit(Box::new(change))));
    }

    pub(super) fn restore_accounts(self: &Rc<Self>, snapshot: thurn_core::accounts::PreparedImport) {
        if self.engine.applying.get() {
            return self.set_status("Wait for the current settings change before importing.", true);
        }
        self.set_status("Restoring accounts…", false);
        self.reload_sync(Some(StorageChange::Import(Box::new(snapshot))));
    }

    fn reload_sync(self: &Rc<Self>, change: Option<StorageChange>) {
        if self.engine.applying.replace(true) {
            self.engine.again.set(true);
            return;
        }
        if let Some(s) = self.windows.settings.borrow().as_ref() {
            s.applying();
        }
        let g = self.clone();
        let mut previous = g.engine.current.take();
        glib::spawn_future_local(async move {
            let importing = matches!(change, Some(StorageChange::Import(_)));
            let mut restored = None;
            let storage = change.is_some();
            let mut change = change;
            let mut edit = Ok(None);
            let result = loop {
                let (paths, tx, network) = (
                    g.paths.clone(),
                    g.engine.tx.clone(),
                    g.connectivity.network.clone(),
                );
                let job = change.take();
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
                    let edit = job.map(|change| match change {
                        StorageChange::Edit(edit) => edit(&paths).map(|warning| (warning, None)),
                        StorageChange::Import(snapshot) => snapshot.install(&paths, true).map(|(_, notes)| (None, Some(notes))),
                    });
                    let start = (|| {
                        let store = Store::open(&paths)?;
                        let cfg = Config::existing(&paths.config_file)?;
                        let engine =
                            Engine::start_with_network(&cfg, &paths, tx, false, &store, network)?;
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
                            #[cfg(test)]
                            g.engine.starts.set(g.engine.starts.get() + 1);
                            g.engine.current.replace(Some(engine));
                            if storage && !g.engine.again.get() {
                                g.refresh_settings(cfg, true);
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
            dispatch::wake();
            for (key, cmd) in g.engine.pending.take() {
                g.engine.send(&key, cmd);
            }
            if let Err(e) = &result {
                g.set_status(&format!("Could not start mail sync: {e:#}"), true);
            } else if let Err(e) = &edit {
                g.set_status(&format!("Could not change storage: {e:#}"), true);
            }
            if importing && let Err(e) = &edit {
                gtk::AlertDialog::builder().message("Could not import accounts").detail(format!("{e:#}")).build().show(Some(&g.window));
            }
            let settings = g.windows.settings.borrow().clone();
            if let Some(s) = settings {
                s.applied(result, edit);
            }
            g.reload_folders();
            if let Some(notes) = restored { g.import_complete(notes); }
        });
    }
}

#[cfg(all(test, target_os = "linux", feature = "blitz"))]
mod performance;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[track_caller]
    pub(crate) fn wait(ready: impl Fn() -> bool) {
        let start = Instant::now();
        while !ready() {
            // Generous: only a hung update waits this long, slow runners need
            // well over 10s for large list loads.
            assert!(start.elapsed() < Duration::from_secs(60), "GTK update timed out");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub(crate) fn test_mailboxes() -> anyhow::Result<(gtk::Application, Rc<Gui>, Store, i64, i64)> {
        mailboxes(200)
    }

    pub(crate) fn stop_workers(gui: &Gui) {
        if let Some(mut engine) = gui.engine.current.take() { engine.stop(); }
    }

    fn mailboxes(count: u32) -> anyhow::Result<(gtk::Application, Rc<Gui>, Store, i64, i64)> {
        seeded_mailboxes(|db, folder| {
            let raw = b"Subject: Test\r\n\r\nHello";
            let headers = (1..=count)
                .map(|uid| store::parse_header(uid, raw, Some(uid as i64), 50, store::SEEN))
                .collect::<Vec<_>>();
            db.insert_headers(folder, &headers)?;
            Ok(())
        })
    }

    pub(crate) fn seeded_mailboxes(
        seed: impl Fn(&Store, i64) -> anyhow::Result<()>,
    ) -> anyhow::Result<(gtk::Application, Rc<Gui>, Store, i64, i64)> {
        let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
        // Windows creates a missing profile with its private ACL during discovery.
        assert!(home.is_absolute() && ((cfg!(windows) && !home.try_exists()?) || home.read_dir()?.next().is_none()));
        let paths = Paths::discover()?;
        assert_eq!(paths.config_file, home.join("config.toml"));
        let mut config = String::from("[view]\nnotify=false\n[filters]\nspam='off'\n");
        for name in ["first", "second"] {
            config.push_str(&format!(
                r#"
[[account]]
name="{name}"
[[account.identity]]
address="{name}@example.org"
[account.imap]
host="127.0.0.1"
port=1
user="{name}"
[account.auth]
method="password"
password="unused"
"#
            ));
        }
        std::fs::write(&paths.config_file, config)?;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        #[cfg(unix)]
        std::fs::set_permissions(&paths.config_file, std::fs::Permissions::from_mode(0o600))?;
        let db = Store::open(&paths)?;
        let first = db.upsert_folder("first", "INBOX", None, Some("inbox"), true)?;
        let second = db.upsert_folder("second", "INBOX", None, Some("inbox"), true)?;
        for folder in [first, second] {
            seed(&db, folder)?;
        }
        // Start with an existing thread order, as on a normal relaunch.
        drop(store::browse::Browse::new(Store::open_browser(&paths)?, &[first], true, None, &[])?);
        gtk::init()?;
        #[cfg(not(target_os = "macos"))]
        let app = gtk::Application::builder()
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        // Exercise the test process's own Dock tile without registering
        // Thurn's notification delegate or requesting macOS permissions.
        #[cfg(target_os = "macos")]
        let app = gtk::Application::builder()
            .application_id("dev.thurn.Mail.Test")
            .flags(gio::ApplicationFlags::HANDLES_OPEN)
            .build();
        app.register(gio::Cancellable::NONE)?;
        crate::build(&app, None, None, None, None)?;
        let g = GUI.with(|g| g.borrow().clone()).unwrap();
        g.connectivity.network.set_online(false);
        g.window.set_focusable(false);
        g.window.set_opacity(0.0);
        Ok((app, g, db, first, second))
    }

    #[test]
    #[ignore = "requires isolated GTK"]
    fn saving_search_during_apply_starts_engine_once() -> anyhow::Result<()> {
        let (_app, g, ..) = test_mailboxes()?;
        let archive = g.paths.config_file.parent().unwrap().join("new-account");
        let cfg = thurn_core::accounts::create_local(&g.paths, "Local", &archive)?;
        g.apply_settings(cfg, false);
        assert!(g.engine.applying.get());
        g.update_searches(thurn_core::accounts::add_search(&g.paths.config_file, "Active", "is:unread")?);
        g.default_view_action.change_state(&"text".to_variant());
        glib::MainContext::default().block_on(g.reload_config());
        wait(|| !g.engine.applying.get());
        assert_eq!(g.engine.starts.get(), 1);
        assert_eq!(g.cfg().searches[0].name, "Active");
        assert_eq!(g.default_view().as_str(), "text");
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated GTK"]
    fn saved_search_round_trip() -> anyhow::Result<()> {
        let (_app, g, ..) = test_mailboxes()?;
        let file = &g.paths.config_file;
        g.update_searches(thurn_core::accounts::add_search(file, "Pending", "is:unread")?);
        let popover = g.saved_btn.popover().unwrap();
        let button = |name: &str| crate::local_pim_test::find(popover.upcast_ref(),
            &|b: &gtk::Button| b.label().as_deref() == Some(name)).unwrap();
        button("Pending").emit_clicked();
        assert_eq!(g.search.text(), "is:unread");
        assert_eq!(Config::existing(file)?.searches, g.cfg().searches);
        button("✕").emit_clicked();
        assert!(g.cfg().searches.is_empty() && Config::existing(file)?.searches.is_empty());
        assert_eq!(g.engine.starts.get(), 0);
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated GTK"]
    fn reload_config_retries_after_replacement() -> anyhow::Result<()> {
        let (_app, g, ..) = test_mailboxes()?;
        let file = &g.paths.config_file;
        let (release, held) = async_channel::bounded(1);
        let reads = Cell::new(0);
        let mut loading = std::pin::pin!(g.reload_with(async || {
            let snapshot = Config::existing(file)?;
            reads.set(reads.get() + 1);
            if reads.get() == 1 { held.recv().await?; }
            Ok(snapshot)
        }));
        // Hold an already-read stale result until both the GUI and disk change.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(loading.as_mut().poll(&mut cx).is_pending());
        assert_eq!(reads.get(), 1);
        g.update_searches(thurn_core::accounts::add_search(file, "New", "is:read")?);
        let latest = thurn_core::accounts::add_search(file, "Later", "is:unread")?;
        release.try_send(())?;
        glib::MainContext::default().block_on(loading);
        assert_eq!(reads.get(), 2);
        assert_eq!(g.cfg().searches, latest.searches);
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated GTK"]
    fn undo_restores_moved_rows() -> anyhow::Result<()> {
        let (_app, g, db, ..) = test_mailboxes()?;
        let archive = g.paths.config_file.parent().unwrap().join("undo-mail");
        let cfg = thurn_core::accounts::create_local(&g.paths, "Undo", &archive)?;
        let account = cfg.local[0].name.clone();
        for i in [1, 2] {
            std::fs::write(archive.join(format!("new/msg{i}")),
                format!("Message-ID: <undo{i}@example.org>\r\nSubject: Undo {i}\r\n\r\nTest"))?;
        }
        g.apply_settings(cfg, false);
        wait(|| !g.engine.applying.get() && db.folder_named(&account, "INBOX").unwrap().is_some());
        let inbox = db.folder_named(&account, "INBOX")?.unwrap();
        g.reload_folders();
        wait(|| g.folders.select_folder(inbox));
        wait(|| g.list.total() == 2 && g.rows.load.borrow().is_none());
        let rows = db.list(&[inbox])?;
        let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
        g.finish_move(rows, thurn_core::actions::Target::Trash);
        assert!(g.undo_act.is_visible());
        wait(|| db.list(&[inbox]).unwrap().is_empty());
        g.undo_last();
        wait(|| ids.iter().all(|&id| g.list.contains_id(id)) && db.list(&[inbox]).unwrap().len() == 2);
        assert!(!g.undo_act.is_visible());
        Ok(())
    }

    #[track_caller]
    pub(crate) fn click_dialog(label: &str) {
        let button = || gtk::Window::list_toplevels().iter().find_map(|w| {
            let win = w.downcast_ref::<gtk::Window>()?;
            if !win.is_visible() || win.transient_for().is_none() || !win.is_modal() { return None; }
            crate::local_pim_test::find(w, &|b: &gtk::Button| b.label().is_some_and(|l| l.trim_start_matches('_') == label))
        });
        wait(|| button().is_some());
        button().unwrap().emit_clicked();
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn large_drag_does_not_export_until_requested() -> anyhow::Result<()> {
        let (_app, g, db, first, second) = mailboxes(250)?;
        for folder in [first, second] {
            for uid in 1..=250 {
                db.store_body(folder, uid, b"Subject: Test\r\n\r\nHello")?;
            }
        }
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == 500);
        g.list.selection.select_all();
        let start = Instant::now();
        let provider = g.drag_content(0).unwrap();
        eprintln!("Preparing 500 messages took {:?}", start.elapsed());
        let exports = || std::fs::read_dir(g.paths.tmp()).into_iter().flatten().flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("drag-")).collect::<Vec<_>>();
        assert!(exports().is_empty());
        let export = || -> anyhow::Result<_> {
            let stream = gio::MemoryOutputStream::new_resizable();
            glib::MainContext::default().block_on(provider.write_mime_type_future(
                "text/uri-list", &stream, glib::Priority::DEFAULT))?;
            stream.close(gio::Cancellable::NONE)?;
            Ok(stream.steal_as_bytes())
        };
        let list = export()?;
        assert_eq!(std::str::from_utf8(&list)?.lines().count(), 500);
        assert_eq!(export()?, list);
        assert_eq!(exports().len(), 1);
        let dir = exports()[0].path();
        assert_eq!(std::fs::read_dir(&dir)?.count(), 500);
        assert!(dir.join("Test.eml").exists() && dir.join("Test (2).eml").exists());
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&dir.metadata()?.permissions()) & 0o777, 0o700);
        g.window.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn reader_shows_the_stored_account() -> anyhow::Result<()> {
        let (_app, g, db, first, second) = test_mailboxes()?;
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
        let raw = b"From: Someone <sender@example.org>\r\nTo: alias@example.org\r\nSubject: Forwarded\r\n\r\nHello";
        for folder in [first, second] {
            db.store_body(folder, 200, raw)?;
        }
        let one = db.ids_for_uids(first, &[200])?[0];
        let two = db.ids_for_uids(second, &[200])?[0];
        g.list.go_to(one);
        wait(|| g.preview.account.is_mapped() && g.preview.account.text() == "first");
        crate::msgwin::MessageWindow::open(&g, db.row(one)?.unwrap());
        let w = g.windows.messages.borrow().last().unwrap().upgrade().unwrap();
        let separate = &w.pane().p.account;
        wait(|| separate.is_mapped() && separate.text() == "first");
        // Activating the message window selects its message in the list.
        // Wait for that first, or it can undo the selection below.
        wait(|| w.window.is_active());
        g.list.go_to(two);
        wait(|| g.preview.account.text() == "second");
        assert!(g.preview.account.has_css_class(&crate::folders::acct_class("second")));
        assert!(separate.has_css_class(&crate::folders::acct_class("first")));
        let mut cfg = (*g.cfg()).clone();
        cfg.accounts[0].display_name = Some("Work & Travel".into());
        g.refresh_settings(cfg, false);
        assert_eq!(separate.text(), "Work & Travel");
        assert!(w.window.title().unwrap().ends_with(" — Work & Travel"));
        assert_eq!(g.preview.account.text(), "second");
        w.window.close();
        wait(|| g.rows.load.borrow().is_none());
        g.list.go_to(two);
        wait(|| g.list.selected().is_some_and(|row| row.id == two));
        g.show_eml(raw.to_vec());
        let file = g.windows.messages.borrow().last().unwrap().upgrade().unwrap();
        wait(|| file.pane().p.subject.text() == "Forwarded");
        assert!(!file.pane().p.account.get_visible());
        let menu = &file.pane().p.more;
        menu.popup();
        let popup = menu.popover().unwrap();
        let source = crate::local_pim_test::find(popup.upcast_ref(), &|b: &gtk::Button| b.action_name().as_deref() == Some("win.source")).unwrap();
        assert!(source.is_sensitive());
        source.emit_clicked();
        let source = gtk::Window::list_toplevels().into_iter().filter_map(|w| w.downcast::<gtk::Window>().ok())
            .find(|w| w.title().is_some_and(|t| t.starts_with("Source"))).unwrap();
        assert_eq!(source.transient_for().as_ref(), Some(&file.window));
        let view = crate::local_pim_test::find(source.upcast_ref(), &|_: &gtk::TextView| true).unwrap();
        let buf = view.buffer();
        assert!(buf.text(&buf.start_iter(), &buf.end_iter(), false).contains("Subject: Forwarded"));
        assert_eq!(g.list.selected().unwrap().id, two);
        source.close();
        file.window.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn closing_eml_windows_releases_buffers() -> anyhow::Result<()> {
        let (_app, g, _db, _, _) = test_mailboxes()?;
        for n in 1..=10 {
            let mut raw = b"Subject: test\r\n\r\n".to_vec();
            raw.resize(1024 * 1024, b'x');
            g.show_eml(raw);
            let buf = Arc::downgrade(&g.files.borrow()[&-n]);
            let w = g.windows.messages.borrow().last().unwrap().clone();
            w.upgrade().unwrap().window.close();
            wait(|| {
                g.files.borrow().is_empty() && buf.upgrade().is_none() && w.upgrade().is_none()
            });
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn flags_before_quit() -> anyhow::Result<()> {
        run_flags_before_quit()
    }

    pub(crate) fn run_flags_before_quit() -> anyhow::Result<()> {
        let (_app, g, db, _, _) = test_mailboxes()?;
        wait(|| g.list.row_at(0).is_some());
        let row = g.list.row_at(0).unwrap();
        let engine = g.engine.current.take();
        g.set_flags(vec![row.clone()], store::FLAGGED, true);
        g.request_quit();
        assert!(!g.quitting.get());
        wait(|| g.pending_flags.get() == 0 && g.pending_exit.borrow().is_none());
        assert!(!g.quitting.get());
        wait(|| g.list.row_at(0).is_some_and(|r| r.id == row.id && r.flags & store::FLAGGED == 0));
        g.engine.current.replace(engine);
        g.set_flags(vec![row.clone()], store::FLAGGED, true);
        g.request_quit();
        assert!(!g.quitting.get());
        wait(|| g.quitting.get());
        assert_ne!(db.row(row.id)?.unwrap().flags & store::FLAGGED, 0);
        Ok(())
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn quit_confirms_each_unsaved_draft() -> anyhow::Result<()> {
        run_quit_confirms_each_unsaved_draft()
    }

    pub(crate) fn run_quit_confirms_each_unsaved_draft() -> anyhow::Result<()> {
        use crate::local_pim_test::find;
        let (_app, g, _db, _, _) = test_mailboxes()?;
        for _ in 0..2 {
            g.open_mailto("mailto:test@example.org?subject=Original");
            let win = g.send_queue.composers.borrow().last().unwrap().window().clone();
            find(&win.upcast(), &|e: &gtk::Entry| e.text() == "Original").unwrap().set_text("Changed");
        }
        let click = |label: &str| {
            let button = || gtk::Window::list_toplevels().iter().find_map(|w| {
                find(w, &|b: &gtk::Button| b.label().as_deref() == Some(label))
            });
            wait(|| button().is_some());
            button().unwrap().emit_clicked();
        };
        let request = thurn_core::store::verify::Request::read(
            br#"{"proof":"test","folder":"test","calendars":null,"books":null}"#.as_slice()
        )?;
        g.begin_exit(background::Exit::Archive(request));
        assert!(!g.quitting.get());
        assert!(matches!(*g.pending_exit.borrow(), Some(background::Exit::Archive(_))));
        click("Keep Writing");
        wait(|| g.pending_exit.borrow().is_none());
        assert_eq!(g.send_queue.composers.borrow().len(), 2);
        g.request_quit();
        assert!(matches!(*g.pending_exit.borrow(), Some(background::Exit::Quit)));
        click("Discard");
        wait(|| g.send_queue.composers.borrow().len() == 1);
        assert!(!g.quitting.get());
        click("Discard");
        wait(|| g.quitting.get());
        Ok(())
    }

    // The isolated GTK harness prepends this empty test profile to PATH.
    #[cfg(unix)]
    fn trainer(g: &Gui, fail: bool) -> anyhow::Result<std::path::PathBuf> {
        use std::io::Write;
        let dir = g.paths.config_file.parent().unwrap();
        assert_eq!(std::env::split_paths(&std::env::var_os("PATH").unwrap()).next().as_deref(), Some(dir));
        let exe = dir.join("bogofilter");
        // Child writes script: fork in other thread cannot hold write fd, so
        // exec never gets ETXTBSY.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
            .arg(&exe)
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        write!(child.stdin.take().unwrap(), "#!/bin/sh\nprintf '%s\\n' \"$3\" >> \"$0.calls\"\nsleep 0.3\nexit {}\n", u8::from(fail))?;
        anyhow::ensure!(child.wait()?.success(), "write {}", exe.display());
        Arc::make_mut(&mut g.cfg.borrow_mut()).filters.spam = thurn_core::config::FilterMode::Auto;
        // Capture the commands where the live-settings queue would hold them.
        g.engine.current.take();
        g.engine.applying.set(true);
        g.connectivity.network.set_online(true);
        Ok(dir.join("bogofilter.calls"))
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires the isolated GTK harness"]
    fn junk_after_selection_change_keeps_undo() -> anyhow::Result<()> {
        let (_app, g, db, folder, _) = test_mailboxes()?;
        let junk = db.upsert_folder("first", "Junk", None, Some("junk"), true)?;
        db.store_body(folder, 100, b"Subject: Junk\r\n\r\nspam")?;
        g.reload_folders();
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400 && g.folder_state.list.borrow().iter().any(|f| f.id == junk));
        let calls = trainer(&g, false)?;
        g.list.go_to(100);
        let mut row = db.row(100)?.unwrap();
        row.message_id = Some("junk@example.org".into());
        msgwin::MessageWindow::open_related(&g, row.clone());
        let window = g.windows.messages.borrow().last().unwrap().clone();
        let start = Instant::now();
        g.act_on(vec![row.clone()], thurn_core::actions::Target::Junk);
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(g.list.total(), 399);
        g.list.go_to(101);
        g.act_on(vec![row], thurn_core::actions::Target::Junk);
        wait(|| g.spam_pending.borrow().is_empty());
        assert_eq!(std::fs::read_to_string(calls)?, "-s\n");
        assert_eq!(g.last_act.borrow().as_ref().unwrap().0.len(), 1);
        assert_eq!(g.list.selected().unwrap().id, 101);
        assert!(!g.list.contains_id(100));
        wait(|| window.upgrade().is_none());
        assert_eq!(g.engine.pending.borrow().iter().filter(|(_, cmd)| matches!(cmd, Cmd::Act { id: 100, .. })).count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires the isolated GTK harness"]
    fn training_failure_is_reported() -> anyhow::Result<()> {
        let (_app, g, db, folder, _) = test_mailboxes()?;
        for id in 100..103 {
            db.store_body(folder, id, format!("Subject: Test {id}\r\n\r\nspam").as_bytes())?;
        }
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
        trainer(&g, true)?;
        g.list.select_ids(&[100, 101, 102]);
        g.act(thurn_core::actions::Target::Junk);
        assert_eq!(g.list.total(), 397);
        wait(|| g.spam_pending.borrow().is_empty());
        assert!(g.activity.borrow().iter().any(|e| e.error && e.text.contains("Spam training failed")));
        assert_eq!(g.engine.pending.borrow().iter().filter(|(_, cmd)| matches!(cmd, Cmd::Act { .. })).count(), 3);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires the isolated GTK harness"]
    fn not_spam_result_ignores_next_message() -> anyhow::Result<()> {
        let (_app, g, db, _, _) = test_mailboxes()?;
        let junk = db.upsert_folder("first", "Junk", None, Some("junk"), true)?;
        for uid in 1..=2 {
            let raw = format!("Subject: Junk {uid}\r\nMessage-ID: <{uid}@test>\r\n\r\nHello");
            db.insert_headers(junk, &[store::parse_header(uid, raw.as_bytes(), Some(uid as i64), 50, store::SEEN)])?;
            db.store_body(junk, uid, raw.as_bytes())?;
        }
        g.reload_folders();
        wait(|| g.folder_state.list.borrow().iter().any(|f| f.id == junk));
        assert!(g.folders.select_folder(junk));
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == 2);
        let calls = trainer(&g, false)?;
        g.list.go_to(401);
        wait(|| g.preview.spam.root.get_visible() && g.preview.subject.text() == "Junk 1");
        for _ in 0..2 { g.preview.spam.action.button.emit_clicked(); }
        g.list.go_to(402);
        wait(|| g.spam_pending.borrow().is_empty() && g.preview.subject.text() == "Junk 2");
        assert_eq!(std::fs::read_to_string(calls)?, "-n\n");
        assert!(g.preview.spam.root.get_visible() && g.last_act.borrow().is_some());
        Ok(())
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn source_is_bounded_and_follows_selection() -> anyhow::Result<()> {
        crate::profile::enable();
        let (_app, g, db, folder, _) = test_mailboxes()?;
        let mut raw = b"Subject: Large\r\nContent-Type: application/octet-stream\r\n\r\n".to_vec();
        raw.extend(("A".repeat(78) + "\r\n").repeat(524288).bytes());
        db.store_body(folder, 100, &raw)?;
        drop(raw);
        db.store_body(folder, 101, b"Subject: Small\r\n\r\nHi")?;
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
        let source = || gtk::Window::list_toplevels().into_iter().find_map(|w| {
            let win = w.downcast::<gtk::Window>().ok()?;
            win.title()?.starts_with("Source").then_some(win)
        });
        g.list.go_to(101);
        g.show_source(false);
        g.list.go_to(100);
        g.show_source(false);
        wait(|| source().is_some());
        let win = source().unwrap();
        let text = crate::local_pim_test::find(win.upcast_ref(), &|_: &gtk::TextView| true).unwrap();
        assert!((2_000_000..=2_097_152).contains(&text.buffer().char_count()));
        win.close();
        assert!(source().is_none());
        g.window.close();
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn unread_badge_tracks_inboxes_and_live_settings() -> anyhow::Result<()> {
        let (_app, g, db, first, second) = test_mailboxes()?;
        let junk = db.upsert_folder("first", "Spam", None, Some("junk"), true)?;
        let removed = db.upsert_folder("removed", "INBOX", None, Some("inbox"), true)?;
        for folder in [first, second, junk, removed] {
            db.insert_headers(folder, &[store::parse_header(201, b"Subject: New\r\n\r\n", Some(201), 20, 0)])?;
        }
        g.reload_folders();
        wait(|| g.badge.count() == 2);
        let mut cfg = (*g.cfg()).clone();
        assert!(!cfg.view.notify);
        cfg.view.unread_badge = false;
        g.refresh_settings(cfg.clone(), false);
        assert_eq!(g.badge.count(), 0);
        assert_eq!(g.folders.inbox_unread(), 2);
        cfg.view.unread_badge = true;
        g.refresh_settings(cfg, false);
        assert_eq!(g.badge.count(), 2);
        for (folder, remaining) in [(second, 1), (first, 0)] {
            db.merge_flags(folder, &[(201, store::SEEN)], store::IdentityKind::Imap)?;
            g.engine.tx.send(Event::Changed(folder))?;
            wait(|| g.badge.count() == remaining);
        }
        g.window.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated GTK"]
    fn flagged_mailbox_tracks_sync_and_local_color_changes() -> anyhow::Result<()> {
        use store::{FlagColor::*, Mark};
        let (_app, g, db, first, _) = seeded_mailboxes(|db, folder| {
            let msg = |uid, flags| store::parse_header(uid, b"Subject: Report\r\n\r\n", Some(uid as i64), 20, flags);
            db.insert_headers(folder, &[msg(1, store::SEEN | store::FLAGGED), msg(2, 0)])?;
            Ok(())
        })?;
        let loaded = |n| g.rows.load.borrow().is_none() && g.list.total() == n;
        let count = |color: store::FlagColor| g.folder_state.flag_counts.get()[color as usize];
        wait(|| loaded(4) && count(Orange) == 2);
        let sent = db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
        let trash = db.upsert_folder("first", "Trash", None, Some("trash"), true)?;
        for folder in [sent, trash] {
            db.insert_headers(folder, &[store::parse_header(1, b"Subject: Travel\r\n\r\n", Some(3), 20, store::FLAGGED)])?;
        }
        g.reload_folders();
        wait(|| count(Orange) == 3);
        assert!(g.folders.collapsed().contains(&flagged::key(None)));
        g.folders.select_key(&flagged::key(None));
        assert_eq!(g.view.get(), View::Flagged(None));
        assert!(g.command_folder().is_none());
        wait(|| loaded(3));
        g.search.set_text("subject:report");
        wait(|| loaded(2));
        g.search.set_text("");
        wait(|| loaded(3));
        let row = (0..3).filter_map(|i| g.list.row_at(i)).find(|r| r.folder_id == first).unwrap();
        g.apply_mark(vec![row.clone()], Mark::Flag(Some(Blue)))?;
        wait(|| count(Blue) == 1 && count(Orange) == 2);
        g.folders.select_key(&flagged::key(Some(Blue)));
        wait(|| loaded(1));
        assert_eq!(g.list.row_at(0).unwrap().id, row.id);
        g.save_state();
        assert_eq!(UiState::load(&g.state_path).flagged, Some(Some(Blue)));
        g.apply_mark(vec![row.clone()], Mark::Flag(Some(Red)))?;
        wait(|| loaded(0) && count(Blue) == 0 && count(Red) == 1);
        assert_eq!(g.view.get(), View::Flagged(Some(Blue)));
        g.folders.select_key(&flagged::key(None));
        wait(|| loaded(3));
        for (on, n) in [(false, 2), (true, 3)] {
            db.set_flag(row.id, store::FLAGGED, on)?;
            g.engine.tx.send(Event::Changed(first))?;
            wait(|| loaded(n) && count(Red) == i64::from(on));
        }
        g.window.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn preview_read_delay_tracks_selection_and_live_changes() -> anyhow::Result<()> {
        let (_app, g, db, first, _) = test_mailboxes()?;
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
        for uid in [201, 202] {
            let raw = format!("Subject: Unread {uid}\r\n\r\nBody");
            db.insert_headers(first, &[store::parse_header(uid, raw.as_bytes(), Some(uid as i64), 50, 0)])?;
            db.store_body(first, uid, raw.as_bytes())?;
        }
        let last = db.max_message_id()?;
        g.engine.tx.send(Event::Changed(first))?;
        g.engine.tx.send(Event::Folders)?;
        wait(|| g.list.total() == 402);
        let mut cfg = (*g.cfg()).clone();
        cfg.view.mark_read_seconds = 30;
        g.refresh_settings(cfg.clone(), false);
        g.list.go_to(last - 1);
        wait(|| g.preview.subject.text() == "Unread 201" && g.shown_at.get().is_some());
        g.list.go_to(last);
        wait(|| g.preview.subject.text() == "Unread 202" && g.shown_at.get().is_some());
        let start = g.shown_at.get().unwrap();
        cfg.view.mark_read_seconds = 1;
        g.refresh_settings(cfg, false);
        wait(|| g.list.selected().is_some_and(|r| r.id == last && r.flags & store::SEEN != 0));
        assert!(start.elapsed() >= Duration::from_secs(1));
        assert_eq!(db.row(last - 1)?.unwrap().flags & store::SEEN, 0);
        g.window.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn new_mail_scrolls_into_view_only_near_the_top() -> anyhow::Result<()> {
        let (_app, g, db, first, _) = test_mailboxes()?;
        let loaded = |n| g.rows.load.borrow().is_none() && !g.rows.dirty.get() && g.list.total() == n;
        let settle = || {
            let start = Instant::now();
            wait(|| start.elapsed() > Duration::from_millis(200));
        };
        wait(|| loaded(400));
        assert!(g.folders.select_folder(first));
        wait(|| loaded(200));
        settle();
        let adj = g.list.view.vadjustment().unwrap();
        let row = || adj.upper() / f64::from(g.list.len());
        let scroll = |rows: f64| {
            adj.set_value((rows * row()).round());
            settle();
        };
        // The first fully visible line, and how far the list is scrolled.
        let top = || (g.list.row_at((adj.value() / row()).round() as u32).unwrap().id, (adj.value() / row()).round());
        let mut uid = 200;
        let mut deliver = |n: u32, refs: &str| -> anyhow::Result<i64> {
            for _ in 0..n {
                uid += 1;
                let raw = format!("Subject: New {uid}\r\nMessage-ID: <m{uid}@x>\r\n{refs}\r\nHello");
                db.insert_headers(first, &[store::parse_header(uid, raw.as_bytes(), Some(uid as i64), 50, 0)])?;
            }
            g.engine.tx.send(Event::Changed(first))?;
            wait(|| loaded(uid as usize));
            settle();
            db.max_message_id()
        };

        assert_eq!(adj.value(), 0.0);
        let selected = g.list.row_at(1).unwrap().id;
        g.list.go_to(selected);
        for n in [1, 3] {
            let newest = deliver(n, "")?;
            assert_eq!(top(), (newest, 0.0), "at the top");
        }
        assert_eq!(g.list.selected().unwrap().id, selected);
        for rows in [1.0, 2.0, 3.0] {
            scroll(rows);
            assert_eq!(top().1, rows);
            let newest = deliver(2, "")?;
            assert_eq!(top(), (newest, 0.0), "{rows} rows from the top");
        }
        for rows in [4.0, 20.0] {
            scroll(rows);
            let reading = top().0;
            deliver(2, "")?;
            assert_eq!(top(), (reading, rows + 2.0), "{rows} rows from the top");
        }

        // Nothing arrived, so nothing moves.
        scroll(2.0);
        let (reading, _) = top();
        db.set_flag(reading, store::SEEN, true)?;
        g.engine.tx.send(Event::Changed(first))?;
        wait(|| g.list.row_at(2).is_some_and(|r| r.flags & store::SEEN != 0));
        settle();
        assert_eq!(top(), (reading, 2.0));

        // A reply replaces the first conversation's line without moving it.
        let reply = deliver(1, "In-Reply-To: <m214@x>\r\nReferences: <m214@x>\r\n")?;
        assert!(g.threaded.get());
        assert_eq!(top(), (reply, 0.0));

        // A full reload follows the same rule.
        for (rows, follows) in [(0.0, true), (2.0, true), (20.0, false)] {
            scroll(rows);
            let reading = top().0;
            uid_reload(&g, &db, first)?;
            settle();
            let newest = db.max_message_id()?;
            assert_eq!(top(), if follows { (newest, 0.0) } else { (reading, rows + 1.0) }, "reload {rows} rows from the top");
        }

        g.window.close();
        Ok(())
    }

    fn uid_reload(g: &Gui, db: &Store, folder: i64) -> anyhow::Result<()> {
        let id = db.max_message_id()? as u32 + 1000;
        let raw = format!("Subject: Reload {id}\r\nMessage-ID: <r{id}@x>\r\n\r\nHello");
        db.insert_headers(folder, &[store::parse_header(id, raw.as_bytes(), Some(id as i64), 50, 0)])?;
        let total = g.list.total();
        g.reload_rows();
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == total + 1);
        Ok(())
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn delivery_preserves_mailbox_and_notification_opens_destination() -> anyhow::Result<()> {
        let (app, g, mut db, first, second) = test_mailboxes()?;
        let raw = b"Subject: Test\r\n\r\nHello";
        let settle = || {
            let start = Instant::now();
            wait(|| start.elapsed() > Duration::from_millis(200));
        };
        let loaded = |n| g.rows.load.borrow().is_none() && g.list.total() == n;
        wait(|| loaded(400));
        let scroll = g.list.view.vadjustment().unwrap();
        let visit = |folder, message| {
            assert!(g.folders.select_folder(folder));
            wait(|| loaded(200));
            settle();
            g.list.go_to(message);
            settle();
            assert!(scroll.value() > 0.0);
        };
        // Park both All Inboxes and the receiving account.
        visit(second, 210);
        visit(first, 100);
        let offset = scroll.value();
        let model = g.list.selection.model().unwrap();
        let deliver = |db: &mut Store, folder, uid| -> anyhow::Result<i64> {
            db.insert_headers(folder, &[store::parse_header(uid, raw, Some(uid as i64), 50, 0)])?;
            db.store_body(folder, uid, raw)?;
            g.engine.tx.send(Event::Changed(folder))?;
            g.engine.tx.send(Event::Folders)?;
            db.max_message_id()
        };
        let arrival = deliver(&mut db, second, 201)?;
        wait(|| g.folder_state.list.borrow().iter().any(|f| f.id == second && f.unread == 1) && !g.rows.dirty.get());
        assert_eq!(g.folders.selected().unwrap().folder, Some(first));
        assert_eq!(g.view.get(), View::Folder(first));
        assert_eq!(g.list.selection.model().unwrap(), model);
        assert_eq!(scroll.value(), offset);
        assert_eq!(g.list.selected().unwrap().id, 100);
        assert!(!g.list.contains_id(arrival));
        assert!(loaded(200));

        // Updating a shared order must not invalidate the old selection
        // before GTK has captured the IDs to carry over.
        let local = deliver(&mut db, first, 201)?;
        wait(|| loaded(201));
        assert!(g.list.contains_id(local));
        assert_eq!(g.list.selected().map(|r| r.id), Some(100));

        g.folders.select_key(&[]);
        wait(|| loaded(402));
        assert!(g.list.contains_id(arrival));
        let next = deliver(&mut db, second, 202)?;
        wait(|| loaded(403));
        assert!(g.list.contains_id(next));
        assert_eq!(g.view.get(), View::Unified(INBOX));

        gio::prelude::ActionGroupExt::activate_action(&app, "show-message", Some(&next.to_variant()));
        wait(|| g.list.selected().is_some_and(|r| r.id == next));
        assert_eq!(g.view.get(), View::Folder(second));
        assert_eq!(g.folders.selected().unwrap().folder, Some(second));
        assert!(loaded(202));
        settle();
        assert_eq!(scroll.value(), 0.0);

        // A notification can also arrive with a filter active and no parked model.
        g.search.set_text("no-match");
        g.toggles[0].0.set_active(true);
        wait(|| loaded(0));
        g.rows.cache.take();
        let other = deliver(&mut db, first, 202)?;
        gio::prelude::ActionGroupExt::activate_action(&app, "show-message", Some(&other.to_variant()));
        wait(|| loaded(202) && g.list.selected().is_some_and(|r| r.id == other));
        assert!(g.query().is_empty());
        assert_eq!(g.view.get(), View::Folder(first));
        assert_eq!(g.folders.selected().unwrap().folder, Some(first));
        g.window.close();
        Ok(())
    }
}

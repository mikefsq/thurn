//! Apply account settings without replacing the GTK application or its windows.
#[cfg(all(test, has_webkit))]
use crate::html_api::HtmlApi as _;
use super::*;
use thurn_core::{checks, compose::Draft, config::DavKind, send::ComposeAction};

type StorageChange = Box<dyn FnOnce(&Paths) -> anyhow::Result<Option<&'static str>> + Send>;

pub(super) struct LiveSync {
    current: RefCell<Option<Engine>>,
    tx: thurn_core::sync::EventSender,
    pub(super) applying: Cell<bool>,
    again: Cell<bool>,
    #[cfg(test)]
    starts: Cell<usize>,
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
    pub(super) fn browsed(&self) {
        if let Some(e) = self.current.borrow().as_ref() {
            e.browsed();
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
        let accounts_changed = old.accounts != cfg.accounts || old.local != cfg.local;
        let workers_changed = (accounts_changed && mail_changed(&old, &cfg))
            || old.filters.scan_incoming() != cfg.filters.scan_incoming();
        if let Some(engine) = self.engine.current.borrow().as_ref() {
            engine.update_outgoing(cfg.clone());
        }
        #[cfg(unix)]
        if old.view.unread_badge != cfg.view.unread_badge {
            self.badge.update(cfg.view.unread_badge, self.folders.inbox_unread());
        }
        #[cfg(target_os = "linux")]
        {
            if old.view.background != cfg.view.background {
                self.tray.configure(self);
                if !cfg.view.background && !self.window.is_visible() {
                    self.window.present();
                }
            }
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
        #[cfg(has_blitz)]
        {
            let changed = self.html.configure(&cfg.view);
            let windows: Vec<_> = self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade).collect();
            for w in windows {
                if w.pane().html.configure(&cfg.view) {
                    w.render(self);
                }
            }
            if changed { self.show_selected_again(); }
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
        if old.searches != cfg.searches { self.fill_saved_searches(); }

        let mailbox_set = accounts_changed && old.mailbox_names().ne(cfg.mailbox_names());
        if accounts_changed && mailbox_styles(&old).ne(mailbox_styles(&cfg)) {
            self.account_style.load_from_string(&folders::account_css(&cfg));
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
        if (collections || old.calendar != cfg.calendar)
            && let Some(w) = self.windows.calendar.borrow().as_ref()
        {
            w.apply_preferences(&cfg.calendar, collections);
        }
        let reminders = calendars || identities || old.calendar.reminders != cfg.calendar.reminders
            || old.calendar.notify_minutes != cfg.calendar.notify_minutes;
        if reminders { self.refresh_reminders(); }
        #[cfg(target_os = "linux")]
        if !reminders && old.view.tray_events != cfg.view.tray_events { self.tray.refresh_events(self); }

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
        self.reload_sync(Some(Box::new(change)));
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
                    let edit = job.map(|change| change(&paths));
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
                            edit = outcome;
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
            let settings = g.windows.settings.borrow().clone();
            if let Some(s) = settings {
                s.applied(result, edit);
            }
            g.reload_folders();
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[track_caller]
    pub(crate) fn wait(ready: impl Fn() -> bool) {
        let start = Instant::now();
        while !ready() {
            assert!(start.elapsed() < Duration::from_secs(10), "GTK update timed out");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub(crate) fn test_mailboxes() -> anyhow::Result<(gtk::Application, Rc<Gui>, Store, i64, i64)> {
        mailboxes(200)
    }

    fn mailboxes(count: u32) -> anyhow::Result<(gtk::Application, Rc<Gui>, Store, i64, i64)> {
        let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
        assert!(home.is_absolute() && home.read_dir()?.next().is_none());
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
        let raw = b"Subject: Test\r\n\r\nHello";
        for folder in [first, second] {
            let headers = (1..=count)
                .map(|uid| store::parse_header(uid, raw, Some(uid as i64), 50, store::SEEN))
                .collect::<Vec<_>>();
            db.insert_headers(folder, &headers)?;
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

    #[cfg(has_webkit)]
    #[test]
    #[ignore = "requires isolated WebKitGTK"]
    fn prepare_failure_falls_back_to_text() -> anyhow::Result<()> {
        let _shutdown = crate::htmlview::Shutdown;
        let (_app, g, db, folder, _) = test_mailboxes()?;
        db.store_body(folder, 100, b"Subject: Failure\r\nContent-Type: text/html\r\n\r\n<p>Fallback body</p>")?;
        wait(|| g.list.total() == 400 && g.rows.load.borrow().is_none());
        g.window.set_opacity(1.0);
        g.html.fail_test_load();
        g.render_check.set(crate::startup::RenderCheck::Waiting);
        g.list.go_to(100);
        wait(|| g.preview.subject.text() == "Failure");
        assert!(matches!(g.render_check.get(), crate::startup::RenderCheck::Failed));
        assert!(!g.preview.original_btn.is_visible());
        assert_eq!(g.preview.stack.visible_child_name().as_deref(), Some("text"));
        let buf = g.preview.text.buffer();
        let body = buf.text(&buf.start_iter(), &buf.end_iter(), false);
        assert!(body.contains("Fallback body") && body.contains("HTML preview unavailable"), "{body}");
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
    fn quit_confirms_each_unsaved_draft() -> anyhow::Result<()> {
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
        g.request_quit();
        assert!(!g.quitting.get());
        click("Keep Writing");
        wait(|| !g.send_queue.quit_after_compose.get());
        assert_eq!(g.send_queue.composers.borrow().len(), 2);
        g.request_quit();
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
        use std::os::unix::fs::PermissionsExt;
        let dir = g.paths.config_file.parent().unwrap();
        assert_eq!(std::env::split_paths(&std::env::var_os("PATH").unwrap()).next().as_deref(), Some(dir));
        let exe = dir.join("bogofilter");
        std::fs::write(&exe, format!("#!/bin/sh\nprintf '%s\\n' \"$3\" >> \"$0.calls\"\nsleep 0.3\nexit {}\n", u8::from(fail)))?;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))?;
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

    #[cfg(has_webkit)]
    #[test]
    #[ignore = "scripts/test-webkit.sh supplies an isolated desktop and HTML message"]
    fn sandbox_message() -> anyhow::Result<()> {
        use webkit6::prelude::*;
        let (_app, g, ..) = test_mailboxes()?;
        g.open_eml(std::path::Path::new(&std::env::var("THURN_TEST_MESSAGE")?));
        wait(|| !g.windows.messages.borrow().is_empty());
        let w = g.windows.messages.borrow().last().unwrap().upgrade().unwrap();
        let pane = w.pane();
        if std::env::var_os("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS").is_some() {
            wait(|| {
                let buffer = pane.p.text.buffer();
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), false).contains("SandboxMarker")
            });
            assert_eq!(pane.p.stack.visible_child_name().as_deref(), Some("text"));
            assert!(pane.html.widget.first_child().is_none());
        } else {
            wait(|| pane.p.stack.visible_child_name().as_deref() == Some("html") && !pane.p.holding_content());
            let view = pane.html.view();
            let js = "document.body.innerText.includes('SandboxMarker') && document.title !== 'BAD' && !performance.getEntriesByType('resource').some(r => r.name.startsWith('http'))";
            assert!(glib::MainContext::default().block_on(view.evaluate_javascript_future(js, None, None))?.to_boolean());
        }
        Ok(())
    }

    #[cfg(has_webkit)]
    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn live_theme_preserves_open_message() -> anyhow::Result<()> {
        use webkit6::prelude::*;
        let _shutdown = crate::htmlview::Shutdown;
        let (_app, g, db, folder, _) = test_mailboxes()?;
        g.window.set_opacity(1.0);
        // Wait for an actual frame before triggering the theme measurement.
        // The first map can precede the window's initial allocation.
        let painted = Rc::new(Cell::new(false));
        let ready = painted.clone();
        g.window.add_tick_callback(move |_, _| {
            ready.set(true);
            glib::ControlFlow::Break
        });
        wait(|| painted.get() && g.preview.root.width() > 8);
        let settings = g.window.settings();
        settings.set_gtk_enable_animations(false);
        settings.set_gtk_theme_name(Some("Adwaita"));
        settings.set_gtk_application_prefer_dark_theme(false);
        let raw = format!("Subject: Test\r\nContent-Type: text/html\r\n\r\n{}", "<p>Message</p>".repeat(250));
        db.store_body(folder, 100, raw.as_bytes())?;
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
        wait(|| g.pane_bg.get().is_some());
        g.list.go_to(100);
        // Wayland may stop sending frame callbacks to an obscured surface.
        // Let Mail finish its first paint before presenting the second window.
        let ready = |p: &preview::Preview| !p.holding_content() && p.stack.visible_child_name().as_deref() == Some("html");
        wait(|| ready(&g.preview) && !g.html.view().is_loading());
        msgwin::MessageWindow::open_related(&g, db.row(100)?.unwrap());
        let w = g.windows.messages.borrow().last().unwrap().upgrade().unwrap();
        let views = [g.html.view(), w.pane().html.view()];
        let js = |view: &webkit6::WebView, script: &str| {
            glib::MainContext::default().block_on(view.evaluate_javascript_future(script, None, None)).unwrap().to_str().to_string()
        };
        wait(|| ready(w.pane().p) && !views[1].is_loading());
        // Fractional display scaling can round the requested scroll offset.
        // Compare with the actual position and verify the original document survives.
        for view in &views {
            js(view, "window.scrollTo(0, 120); window.testPage = window.scrollY");
        }
        let check_scroll = |view: &webkit6::WebView| {
            assert_eq!(js(view, "window.testPage > 100 && Math.abs(window.scrollY - window.testPage) <= 1"), "true");
        };
        for dark in [false, true, false] {
            settings.set_gtk_application_prefer_dark_theme(dark);
            wait(|| g.pane_bg.get().is_some_and(|c| (c.red() < 0.5) == dark));
            for view in &views {
                assert_eq!(view.background_color(), g.pane_bg.get().unwrap());
                assert_eq!(js(view, "getComputedStyle(document.body).backgroundColor").replace(' ', ""), view.background_color().to_string());
                assert_eq!(js(view, "parseInt(getComputedStyle(document.body).color.slice(4)) > 127"), dark.to_string());
                check_scroll(view);
            }
            assert_eq!(g.list.selected().unwrap().id, 100);
        }
        // Plasma replaces colors.css even when the GTK theme name stays the same.
        // Use a private import and a fixed sender layout in the detached window.
        let dir = g.paths.data_dir.join("test-palette");
        std::fs::create_dir_all(&dir)?;
        if std::path::Path::new("/usr/share/themes/Breeze/gtk-4.0/gtk.css").exists() {
            settings.set_gtk_theme_name(Some("Breeze"));
        }
        // Declare the palette consumers in our fixture too. Some GTK themes
        // resolve their own named colors before the user stylesheet loads.
        let css = "@import 'colors.css'; window { background-color: @theme_bg_color_breeze; color: @theme_fg_color_breeze; }";
        std::fs::write(dir.join("gtk.css"), css)?;
        let palette = dir.join("colors.css");
        std::fs::write(&palette, "@define-color theme_bg_color_breeze #ffffff;")?;
        g.watch_palette(&dir);
        w.pane().html.prepare("<body style='background:#abcdef'>Original</body>", None, |_| true);
        wait(|| !views[1].is_loading() && g.pane_bg.get().is_some());
        for (color, text) in [("#232629", "#eff0f1"), ("#eff0f1", "#232629")] {
            let tmp = dir.join("new.css");
            std::fs::write(&tmp, format!("@define-color theme_bg_color_breeze {color}; @define-color theme_fg_color_breeze {text};"))?;
            std::fs::rename(tmp, &palette)?;
            let expected = gdk::RGBA::parse(color)?;
            wait(|| views[0].background_color() == expected);
            assert_eq!(g.preview.root.color(), gdk::RGBA::parse(text)?);
            assert_eq!(js(&views[0], "getComputedStyle(document.body).color").replace(' ', ""), gdk::RGBA::parse(text)?.to_string());
            check_scroll(&views[0]);
            assert_eq!(js(&views[1], "getComputedStyle(document.body).backgroundColor"), "rgb(171, 205, 239)");
            assert_eq!(views[1].background_color(), gdk::RGBA::WHITE);
        }
        w.window.close();
        g.window.close();
        Ok(())
    }

    #[cfg(has_webkit)]
    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn cached_html_keeps_previous_frame_and_header_until_ready() -> anyhow::Result<()> {
        use webkit6::prelude::*;
        let _shutdown = crate::htmlview::Shutdown;
        let (_app, g, db, folder, _) = test_mailboxes()?;
        g.window.set_opacity(1.0);
        for (uid, name) in [(100, "First"), (101, "Second")] {
            let raw = format!("Subject: {name}\r\nContent-Type: text/html\r\n\r\n<style>body{{background:#ff00ff}}</style><p>{name} body</p>");
            db.store_body(folder, uid, raw.as_bytes())?;
        }
        wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
        g.list.go_to(100);
        let view = g.html.view();
        let p = &g.preview;
        let painted = gtk::WidgetPaintable::new(Some(&view));
        wait(|| p.subject.text() == "First" && view.is_mapped() && view.width() > 0);
        // Even at load completion the header must still describe the covered page.
        let held = Rc::new(Cell::new(false));
        let (observed, weak) = (held.clone(), Rc::downgrade(&g));
        let handler = view.connect_load_changed(move |_, event| {
            if event == webkit6::LoadEvent::Finished && let Some(g) = weak.upgrade() {
                let p = &g.preview;
                observed.set(p.holding_content() && !p.empty.is_visible() && p.subject.text() == "First");
            }
        });
        let current = g.shown.get();
        g.default_view_action.change_state(&"original".to_variant());
        assert_eq!(g.shown.get(), current);
        assert!(!g.original.get());
        g.list.go_to(101);
        wait(|| g.original.get());
        wait(|| p.subject.text() == "Second");
        view.disconnect(handler);
        assert!(held.get());
        assert!(!p.empty.is_visible() && !p.holding_content());
        // Inspect the frame already painted when the subject changed, without
        // waiting for another event loop iteration or asking the DOM to render.
        let snap = gtk::Snapshot::new();
        painted.current_image().snapshot(&snap, view.width() as f64, view.height() as f64);
        let node = snap.to_node().expect("HTML frame");
        let renderer = g.window.native().unwrap().renderer().unwrap();
        let tex = renderer.render_texture(&node, Some(&gtk::graphene::Rect::new(2., 2., 1., 1.)));
        let mut pixel = [0u8; 4];
        tex.download(&mut pixel, 4);
        assert_eq!(pixel, [255, 0, 255, 255], "second body should already be painted");
        let body = glib::MainContext::default().block_on(view.evaluate_javascript_future("document.body.innerText", None, None))?;
        assert_eq!(body.to_str().trim(), "Second body");
        g.window.close();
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

    #[cfg(has_webkit)]
    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn closing_message_window_releases_webview() -> anyhow::Result<()> {
        use webkit6::prelude::*;
        let _shutdown = crate::htmlview::Shutdown;
        let (_app, g, db, folder, _) = test_mailboxes()?;
        let raw = b"Subject: Test\r\nContent-Type: text/html\r\n\r\n<p>Test message</p>";
        db.store_body(folder, 1, raw)?;
        let row = db.row(1)?.unwrap();
        for _ in 0..3 {
            msgwin::MessageWindow::open_related(&g, row.clone());
            let w = g.windows.messages.borrow().last().unwrap().upgrade().unwrap();
            w.window.set_opacity(0.0);
            let window = w.window.downgrade();
            let view = w.pane().html.view().downgrade();
            // A filter may still be compiling before WebKit reports is_loading.
            wait(|| w.pane().html.view().uri().is_some() && !w.pane().html.view().is_loading());
            w.window.close();
            drop(w);
            wait(|| window.upgrade().is_none());
            wait(|| view.upgrade().is_none());
        }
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
        assert_eq!(g.view.get(), View::AllInboxes);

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

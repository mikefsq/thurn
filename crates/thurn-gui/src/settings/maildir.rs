use super::Settings;
use gtk::{gio, glib, prelude::*};
use std::{cell::RefCell, path::PathBuf, rc::Rc};

impl Settings {
    pub(super) fn maildir_name_row(
        self: &Rc<Self>,
        grid: &gtk::Grid,
        key: &str,
        path: PathBuf,
        ready: bool,
    ) {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let name = gtk::Entry::builder()
            .hexpand(true)
            .text(
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default(),
            )
            .build();
        let update = gtk::Button::with_label("Update");
        update.set_sensitive(false);
        row.append(&name);
        row.append(&update);
        grid.attach(&Self::field_label("Maildir name"), 0, 1, 1, 1);
        grid.attach(&row, 1, 1, 1, 1);
        let detail = Self::account_detail(grid, 2, "Maildir", &path.to_string_lossy());
        if !ready {
            row.set_sensitive(false);
            row.set_tooltip_text(Some(
                "Wait for the storage change to finish before renaming.",
            ));
            return;
        }

        let current = Rc::new(RefCell::new(path));
        let original = current.clone();
        let button = update.downgrade();
        name.connect_changed(move |entry| {
            if let Some(button) = button.upgrade() {
                let next = entry.text();
                button.set_sensitive(
                    !next.trim().is_empty()
                        && original.borrow().file_name().and_then(|f| f.to_str())
                            != Some(next.as_str()),
                );
            }
        });
        let button = update.downgrade();
        name.connect_activate(move |_| {
            if let Some(b) = button.upgrade().filter(|b| b.is_sensitive()) {
                b.emit_clicked();
            }
        });
        let weak = Rc::downgrade(self);
        let key = key.to_owned();
        update.connect_clicked(move |button| {
            let Some(s) = weak.upgrade() else { return };
            let Some(g) = s.gui.upgrade() else { return };
            let (key, paths, old, next) = (
                key.clone(),
                g.paths.clone(),
                current.borrow().clone(),
                name.text().to_string(),
            );
            let (weak, gui, current, name, button, detail) = (
                weak.clone(),
                s.gui.clone(),
                current.clone(),
                name.clone(),
                button.clone(),
                detail.clone(),
            );
            let account = key.clone();
            name.set_sensitive(false);
            button.set_sensitive(false);
            s.say("Renaming Maildir…", false);
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    thurn_core::store::Store::rename_maildir(&paths, &key, &old, &next)
                })
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Maildir rename was interrupted.")));
                name.set_sensitive(true);
                match result {
                    Ok(path) => {
                        if let Some(g) = gui.upgrade() {
                            if let Ok(cfg) =
                                thurn_core::config::Config::load_for_setup(&g.paths.config_file)
                                && let Ok(acct) = cfg.account(&account)
                                && let Some(current) =
                                    std::sync::Arc::make_mut(&mut g.cfg.borrow_mut())
                                        .accounts
                                        .iter_mut()
                                        .find(|a| a.name == account)
                            {
                                current.maildir_name.clone_from(&acct.maildir_name);
                            }
                            g.engine.refresh_maildir_watches();
                        }
                        detail.set_text(&path.to_string_lossy());
                        current.replace(path);
                        if let Some(s) = weak.upgrade() {
                            s.archives.clear();
                            s.say("Maildir renamed.", false);
                        }
                    }
                    Err(e) => {
                        button.set_sensitive(true);
                        if let Some(s) = weak.upgrade() {
                            s.say(&format!("{e:#}"), true);
                        }
                    }
                }
            });
        });
    }
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn live_account_settings() -> anyhow::Result<()> {
    use thurn_core::{Paths, store::Store};
    fn wait(ready: impl Fn() -> bool) {
        let start = std::time::Instant::now();
        while !ready() {
            assert!(
                start.elapsed().as_secs() < 12,
                "settings operation timed out"
            );
            glib::MainContext::default().iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
    }
    let home = PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && home.read_dir()?.next().is_none());
    let paths = Paths::discover()?;
    assert_eq!(paths.config_file, home.join("config.toml"));
    std::fs::write(
        &paths.config_file,
        r#"
[[account]]
name="test"
[[account.identity]]
address="test@example.org"
[account.imap]
host="127.0.0.1"
port=1
user="test"
[account.auth]
method="password"
password="unused"
"#,
    )?;
    let original = std::fs::read_to_string(&paths.config_file)?;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    std::fs::set_permissions(&paths.config_file, std::fs::Permissions::from_mode(0o600))?;
    let folder = Store::open(&paths)?.upsert_folder("test", "INBOX", None, Some("inbox"), true)?;
    gtk::init()?;
    let app = gtk::Application::builder()
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE)?;
    crate::build(&app, None, None, None, None)?;
    let g = crate::GUI.with(|g| g.borrow().clone()).unwrap();
    g.connectivity.network.set_online(false);
    Settings::open(&g);
    let s = g.windows.settings.borrow().clone().unwrap();
    let grid = gtk::Grid::new();
    s.maildir_name_row(&grid, "test", paths.mail().join("test"), true);
    let row = grid.child_at(1, 1).unwrap();
    let name = row.first_child().and_downcast::<gtk::Entry>().unwrap();
    let btn = row.last_child().and_downcast::<gtk::Button>().unwrap();
    name.set_text("Saved");
    btn.emit_clicked();
    wait(|| name.is_sensitive());
    assert_eq!(s.status.text(), "Maildir renamed.");
    assert!(g.store.dir(folder)?.starts_with(paths.mail().join("Saved")));
    let field = |key: &str| {
        s.fields
            .borrow()
            .iter()
            .find(|f| f.path == [key])
            .unwrap()
            .widget
            .clone()
    };
    let applied = || {
        wait(|| !g.engine.applying.get());
        assert!(g.engine.available());
        assert_eq!(s.status.text(), "Settings applied.");
        assert!(!g.restart_requested.get());
    };
    let account_grid = field("display_name")
        .parent()
        .and_downcast::<gtk::Grid>()
        .unwrap();
    let account_type = account_grid
        .child_at(1, 1)
        .and_downcast::<gtk::Label>()
        .unwrap();
    assert_eq!(account_type.text(), "IMAP");
    field("display_name")
        .downcast::<gtk::Entry>()
        .unwrap()
        .set_text("Personal");
    s.save();
    assert!(!g.engine.applying.get());
    applied();
    assert_eq!(g.cfg().account_label("test"), "Personal");
    let collision = home.join("collision");
    std::fs::create_dir_all(collision.join("Saved/cur"))?;
    field("mail_dir")
        .first_child()
        .and_downcast::<gtk::Entry>()
        .unwrap()
        .set_text(collision.to_str().unwrap());
    s.save();
    wait(|| !g.engine.applying.get());
    assert!(s.status.text().contains("already in use"));
    assert!(g.engine.available());
    assert!(g.cfg().account("test")?.mail_dir.is_none());
    assert!(g.store.dir(folder)?.is_dir());
    let parent = home.join("moved");
    field("mail_dir")
        .first_child()
        .and_downcast::<gtk::Entry>()
        .unwrap()
        .set_text(parent.to_str().unwrap());
    s.save();
    applied();
    assert!(g.store.dir(folder)?.starts_with(parent.join("Saved")));
    assert!(g.store.dir(folder)?.is_dir());
    for enabled in [false, true] {
        field("mail_enabled")
            .downcast::<gtk::CheckButton>()
            .unwrap()
            .set_active(enabled);
        s.save();
        applied();
        assert_eq!(g.cfg().mail_accounts().count(), usize::from(enabled));
    }
    g.change_storage(|paths| {
        thurn_core::accounts::remove_account(paths, "test", false).map(|(_, _, warning)| warning)
    });
    g.apply_settings((*g.cfg()).clone(), true);
    applied();
    assert!(g.cfg().accounts.is_empty());
    assert!(parent.join("Saved").is_dir());

    let archive = home.join("local");
    let cfg = thurn_core::accounts::create_local(&paths, "Local", &archive)?;
    let key = cfg.local[0].name.clone();
    s.account_saved(cfg);
    assert!(g.engine.applying.get());
    let create = |name: &str| {
        crate::Cmd::Folder(thurn_core::actions::FolderOp::Create {
            parent: None,
            name: name.to_string(),
        })
    };
    g.engine.send(&key, create("During"));
    applied();
    wait(|| archive.join(".During/cur").is_dir());
    g.engine.send(&key, create("Before"));
    s.reconnect();
    applied();
    assert!(archive.join(".Before/cur").is_dir());
    g.change_storage(|_| anyhow::bail!("rejected edit"));
    g.apply_settings((*g.cfg()).clone(), true);
    wait(|| !g.engine.applying.get());
    assert!(s.status.text().contains("rejected edit"));
    g.engine.send(&key, create("After"));
    wait(|| archive.join(".After/cur").is_dir());

    fn zone_selector(w: &gtk::Widget) -> Option<gtk::Widget> {
        if w.tooltip_text().as_deref() == Some("Show the calendar in this time zone") {
            return Some(w.clone());
        }
        let mut child = w.first_child();
        while let Some(c) = child {
            if let Some(zone) = zone_selector(&c) {
                return Some(zone);
            }
            child = c.next_sibling();
        }
        None
    }
    let calendar = g.calendar_window();
    let zone = zone_selector(calendar.window.upcast_ref()).unwrap();
    s.fill_list(Some(""));
    for enabled in [true, false] {
        let toggle = s
            .fields
            .borrow()
            .iter()
            .find(|f| f.path == ["calendar", "timezone_support"])
            .unwrap()
            .widget
            .clone();
        toggle
            .downcast::<gtk::CheckButton>()
            .unwrap()
            .set_active(enabled);
        s.save();
        assert!(!g.engine.applying.get());
        assert_eq!(zone.is_visible(), enabled);
        assert_eq!(g.cfg().calendar.timezone_support, enabled);
    }

    let delay = || {
        s.fields.borrow().iter().find(|f| f.path == ["view", "mark_read_seconds"])
            .unwrap().widget.clone().downcast::<gtk::SpinButton>().unwrap()
    };
    assert_eq!(delay().value_as_int(), 1);
    delay().set_value(3.0);
    s.save();
    assert!(!g.engine.applying.get());
    assert_eq!(g.cfg().view.mark_read_seconds, 3);
    assert_eq!(delay().value_as_int(), 3);

    let filter = |key: &str| {
        s.fields.borrow().iter().find(|f| f.path == ["filters", key]).unwrap().widget.clone()
    };
    let mode = filter("virus").downcast::<gtk::DropDown>().unwrap();
    let incoming = filter("autoscan").downcast::<gtk::CheckButton>().unwrap();
    let count = filter("batch_messages").downcast::<gtk::Entry>().unwrap();
    assert_eq!(mode.selected(), 3);
    assert!(!incoming.is_sensitive() && !count.is_sensitive());
    mode.set_selected(0);
    assert!(incoming.is_sensitive() && count.is_sensitive());
    incoming.set_active(true);
    count.set_text("17");
    s.save();
    wait(|| !g.engine.applying.get());
    assert!(g.cfg().filters.scan_incoming());
    assert_eq!(g.cfg().filters.batch_size(), 17);
    let mode = filter("virus").downcast::<gtk::DropDown>().unwrap();
    let incoming = filter("autoscan").downcast::<gtk::CheckButton>().unwrap();
    mode.set_selected(2);
    assert!(!incoming.is_sensitive() && !incoming.is_active());
    mode.set_selected(3);
    s.save();
    wait(|| !g.engine.applying.get());
    assert!(!g.cfg().filters.scan_incoming());
    assert_eq!(g.cfg().filters.virus, thurn_core::config::ClamMode::Off);

    // Force a recoverable removal error after the durable mark and directory
    // rename. The retry button must finish deletion before starting workers.
    let blocked = paths.mail().join("test/blocked");
    std::fs::create_dir_all(&blocked)?;
    std::fs::write(blocked.join("message"), b"fixture")?;
    #[cfg(unix)]
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500))?;
    #[cfg(unix)]
    let protected = std::fs::File::create(blocked.join("probe")).is_err();
    #[cfg(windows)]
    let conflict = {
        use std::os::windows::fs::OpenOptionsExt;
        // Keep the file readable but deny deletion until the retry.
        std::fs::OpenOptions::new().read(true).share_mode(1).open(blocked.join("message"))?
    };
    #[cfg(windows)]
    let protected = true;
    if protected {
        let config = std::fs::read_to_string(&paths.config_file)?;
        std::fs::write(&paths.config_file, format!("{config}\n{original}"))?;
        s.account_saved(thurn_core::config::Config::existing(&paths.config_file)?);
        applied();
        g.change_storage(|paths| {
            thurn_core::accounts::remove_account(paths, "test", true).map(|(_, _, warning)| warning)
        });
        wait(|| !g.engine.applying.get());
        assert!(!g.engine.available() && g.store.removal_pending()?);
        assert_eq!(s.retry.label().as_deref(), Some("Finish Removal"));
        assert!(!s.page.is_sensitive());
        let detached = std::fs::read_dir(paths.mail())?
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".thurn-purge-")
            })
            .map(|entry| entry.path());
        #[cfg(windows)]
        let detached = {
            drop(conflict);
            // A sharing conflict may also prevent the initial directory rename.
            detached.unwrap_or_else(|| paths.mail().join("test"))
        };
        #[cfg(unix)]
        let detached = detached.unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(
            detached.join("blocked"),
            std::fs::Permissions::from_mode(0o700),
        )?;
        s.retry.emit_clicked();
        applied();
        assert!(!g.store.removal_pending()? && !detached.exists());
        assert!(s.page.is_sensitive() && g.cfg().accounts.is_empty());
        assert!(g.cfg().local.iter().any(|a| a.name == key));
    } else {
        // A privileged test user can override the write protection.
        #[cfg(unix)]
        std::fs::set_permissions(blocked, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

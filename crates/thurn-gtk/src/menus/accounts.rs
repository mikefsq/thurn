use super::*;

impl Gui {
    /// Encrypt account settings without transferring sign-ins.
    pub(super) fn export_accounts(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Export Accounts").initial_name("thurn-accounts.age").modal(true).build().save(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(g), Ok(f)) = (w.upgrade(), r) else { return };
            let Some(path) = f.path() else { return };
            let w2 = Rc::downgrade(&g);
            passphrase(g.window.upcast_ref(), "Export Accounts", "Choose a passphrase to protect your settings. Account passwords and OAuth sign-ins stay on this device.", true, move |pass, keys, _| {
                let Some(g) = w2.upgrade() else { return };
                let (paths, path, weak) = (g.paths.clone(), path.clone(), Rc::downgrade(&g));
                g.set_status("Encrypting account backup…", false);
                crate::jobs::run("account-export", move || {
                    thurn_app::accounts::export_with_storage(&paths, &path, &pass, keys)
                        .map(|_| path).map_err(|e| format!("{e:#}"))
                }, move |result| {
                    let Some(g) = weak.upgrade() else { return };
                    match result {
                        Ok(path) => g.set_status(&format!("Encrypted account backup saved to {}", path.display()), false),
                        Err(e) => g.set_status(&e, true),
                    }
                });
            });
        });
    }

    pub(super) fn import_accounts(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Import Accounts").modal(true).build().open(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(g), Ok(f)) = (weak.upgrade(), r) else { return };
            let Some(path) = f.path() else { return };
            let weak = Rc::downgrade(&g);
            passphrase(g.window.upcast_ref(), "Import Accounts", "Enter the backup passphrase to review this file before importing.", false, move |pass, _, mode| {
                let Some(g) = weak.upgrade() else { return };
                let (path, weak) = (path.clone(), Rc::downgrade(&g));
                let paths = g.paths.clone();
                g.set_status("Checking account backup…", false);
                crate::jobs::run("account-import", move || {
                    thurn_app::accounts::review_backup(&paths, &path, &pass, mode, false)
                        .map(|snapshot| (snapshot.summary(), snapshot)).map_err(|e| format!("{e:#}"))
                }, move |result| {
                    let Some(g) = weak.upgrade() else { return };
                    g.set_status("", false);
                    let (summary, snapshot) = match result {
                        Ok(snapshot) => snapshot,
                        Err(e) => return gtk::AlertDialog::builder().message("Could not open backup").detail(e).build().show(Some(&g.window)),
                    };
                    let detail = format!("{summary}\n\nThis replaces the account list, shared preferences, signatures and rules. Thurn keeps .bak copies of existing settings files and restarts. Mail and stored files are not included.");
                    let weak = Rc::downgrade(&g);
                    crate::dialogs::confirm(g.window.upcast_ref(), "Replace settings with this backup?", &detail, "Import and Restart", move || {
                        let Some(g) = weak.upgrade() else { return };
                        let settings = g.windows.settings.borrow().clone();
                        if let Some(s) = settings {
                            s.leave(move |_| g.restore_accounts(snapshot));
                        } else {
                            g.restore_accounts(snapshot);
                        }
                    });
                });
            });
        });
    }

    pub(crate) fn import_complete(self: &Rc<Self>, notes: Vec<String>) {
        if notes.is_empty() { return self.restart(); }
        let weak = Rc::downgrade(self);
        gtk::AlertDialog::builder().message("Accounts imported. Some credentials need attention.")
            .detail(notes.join("\n")).buttons(["Restart"]).build()
            .choose(Some(&self.window), gio::Cancellable::NONE, move |_| {
                if let Some(g) = weak.upgrade() { g.restart(); }
            });
    }

    /// Warn at startup about credentials stored unencrypted unless the warning is disabled.
    pub(crate) fn warn_plain_passwords(self: &Rc<Self>) {
        let Some(plain) = self.plaintext_warning(crate::demo_plain()) else { return };
        let keyring = thurn_auth::secrets::available();
        let n = plain.len();
        let ask = gtk::AlertDialog::builder()
            .message(if n == 1 { "Unencrypted credential in config.toml" } else { "Unencrypted credentials in config.toml" })
            .detail(format!(
                "{}\n\nAnyone with a copy of config.toml can read these credentials.{}",
                plain.join("\n"),
                if keyring { "" } else { " No keyring is available." }
            ))
            .buttons(if keyring { vec!["Don't Warn Again", "Later", if thurn_auth::secrets::using_vault() { "Move to Vault" } else { "Move to the Keyring" }] } else { vec!["Don't Warn Again", "Later"] })
            .cancel_button(1)
            .default_button(if keyring { 2 } else { 1 })
            .build();
        let w = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let Some(g) = w.upgrade() else { return };
            match r {
                Ok(0) => match g.dismiss_plaintext_warning() {
                    Ok(()) => {
                        g.set_status("no more warnings about credentials in config.toml (Settings → General → Passwords turns them back on)", false);
                    }
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                },
                Ok(2) => match thurn_app::accounts::move_passwords_to_keyring(&g.paths.config_file) {
                    Ok(moved) => {
                        g.set_status(&format!("Stored securely: {}", moved.join(", ")), false);
                        glib::spawn_future_local(async move { g.reload_config().await });
                    },
                    Err(e) => g.set_status(&format!("not moved: {e:#}"), true),
                },
                _ => {}
            }
        });
    }
}

/// A passphrase (twice when making one).
fn passphrase(parent: &gtk::Window, title: &str, label: &str, twice: bool, done: impl Fn(String, bool, thurn_app::accounts::RestoreMode) + 'static) {
    let dlg = gtk::Window::builder().title(title).transient_for(parent).modal(true).default_width(420).resizable(false).build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
    margins(&b, 12);
    b.append(&gtk::Label::builder().label(label).xalign(0.0).wrap(true).build());
    let one = gtk::PasswordEntry::builder().show_peek_icon(true).build();
    let two = gtk::PasswordEntry::builder().show_peek_icon(true).placeholder_text("again").visible(twice).build();
    let note = gtk::Label::builder().xalign(0.0).css_classes(["error"]).build();
    b.append(&one);
    b.append(&two);
    let setup = gtk::CheckButton::with_label("Set up another device");
    let recover = gtk::CheckButton::with_label("Recover this device");
    if !twice {
        recover.set_group(Some(&setup));
        setup.set_active(true);
        b.append(&setup);
        b.append(&gtk::Label::builder().label("Keep local download limits, services, notifications and mail paths.").wrap(true).xalign(0.).build());
        b.append(&recover);
        b.append(&gtk::Label::builder().label("Use the backup’s device settings and mail paths.").wrap(true).xalign(0.).build());
    }
    let keys = gtk::CheckButton::builder().label("Include file storage secret keys").visible(twice).build();
    b.append(&keys);
    b.append(&gtk::Label::builder().visible(twice).xalign(0.).wrap(true).css_classes(["dim"])
        .label("To restore storage accounts, sharing rules and any included keys, choose Recover this device in Import Accounts.").build());
    b.append(&note);
    let ok = gtk::Button::with_label(if twice { "Export" } else { "Review Backup" });
    ok.add_css_class("suggested-action");
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let window = dlg.downgrade();
    cancel.connect_clicked(move |_| if let Some(d) = window.upgrade() { d.close(); });
    buttons.append(&cancel);
    buttons.append(&ok);
    b.append(&buttons);
    dlg.set_child(Some(&b));
    for field in [&one, &two] {
        let action = ok.downgrade();
        field.connect_activate(move |_| if let Some(button) = action.upgrade() { button.emit_clicked(); });
    }
    let window = dlg.downgrade();
    ok.connect_clicked(move |_| {
        let Some(d) = window.upgrade() else { return };
        let p = one.text().to_string();
        if twice && let Err(message) = thurn_app::accounts::check_passphrase(&p, &two.text()) {
            return note.set_text(message);
        }
        one.set_text("");
        two.set_text("");
        d.close();
        done(p, keys.is_active(), thurn_app::accounts::RestoreMode::from_recovery(recover.is_active()));
    });
    dlg.present();
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn restore_with_running_sync() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    use thurn_app::accounts;
    use thurn_auth::secrets;
    use thurn_mail::sharing::Accounts;
    let (_app, g, _db, _, _) = test_mailboxes()?;
    secrets::open_vault(&g.paths, secrets::MasterPassword::new("temporary vault".into()), true)?;
    let file = g.paths.data_dir.join("file-sharing.json");
    std::fs::write(&file, r#"{"storage":[{"name":"Saved files","enabled":true,"id":"d65c3a95-d61f-40b3-ab78-2a9c035fd849","bucket":"offline","access_key":"example","endpoint":"https://unused.invalid"}],"rules":{}}"#)?;
    let backup = g.paths.data_dir.join("export.age");
    accounts::export(&g.paths, &backup, "temporary password")?;
    let snapshot = accounts::prepare_import(&backup, "temporary password")?;
    std::fs::remove_file(&file)?;
    g.restore_accounts(snapshot);
    assert!(g.engine.applying.get());
    wait(|| !g.engine.applying.get());
    assert_eq!(Accounts::load(&g.paths)?.storage[0].name, "Saved files");
    assert!(g.paths.config_file.with_extension("toml.bak").is_file());
    // No key was included, so the GUI must prompt before restarting.
    assert!(g.pending_exit.borrow().is_none());
    Ok(())
}

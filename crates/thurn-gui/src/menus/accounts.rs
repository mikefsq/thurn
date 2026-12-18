use super::*;

impl Gui {
    /// Encrypt settings and credentials together with the export passphrase.
    pub(super) fn export_accounts(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Export Accounts").initial_name("thurn-accounts.age").modal(true).build().save(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(g), Ok(f)) = (w.upgrade(), r) else { return };
            let Some(path) = f.path() else { return };
            let w2 = Rc::downgrade(&g);
            passphrase(g.window.upcast_ref(), "Export Accounts", "A passphrase for the file (you need it to import it):", true, move |pass| {
                let Some(g) = w2.upgrade() else { return };
                match thurn_core::accounts::export(&g.paths, &path, &pass) {
                    Ok(n) => g.set_status(&format!("exported {n} account{} to {}", if n == 1 { "" } else { "s" }, path.display()), false),
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                }
            });
        });
    }

    /// Tools → Import Accounts…: replaces the settings (a .bak copy is kept).
    pub(super) fn import_accounts(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Import Accounts").modal(true).build().open(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(g), Ok(f)) = (w.upgrade(), r) else { return };
            let Some(path) = f.path() else { return };
            let w2 = Rc::downgrade(&g);
            passphrase(g.window.upcast_ref(), "Import Accounts", "The file's passphrase:", false, move |pass| {
                let Some(g) = w2.upgrade() else { return };
                let (w3, path2) = (Rc::downgrade(&g), path.clone());
                crate::dialogs::confirm(
                    g.window.upcast_ref(),
                    "Replace your settings with the imported ones?",
                    "Your accounts, signatures and rules are replaced by the file's (config.toml is kept as config.toml.bak). thurn restarts.",
                    "Import",
                    move || {
                        let Some(g) = w3.upgrade() else { return };
                        match thurn_core::accounts::import(&g.paths, &path2, &pass, true) {
                            Ok((_, warnings)) if warnings.is_empty() => g.restart(),
                            Ok((_, warnings)) => {
                                let w2 = Rc::downgrade(&g);
                                gtk::AlertDialog::builder()
                                    .message("Some sign-ins were skipped")
                                    .detail(warnings.join("\n"))
                                    .buttons(["Restart"])
                                    .build()
                                    .choose(Some(&g.window), gio::Cancellable::NONE, move |_| {
                                        if let Some(g) = w2.upgrade() {
                                            g.restart();
                                        }
                                    });
                            }
                            Err(e) => g.set_status(&format!("{e:#}"), true),
                        }
                    },
                );
            });
        });
    }

    /// Warn at startup about credentials stored unencrypted unless the warning is disabled.
    pub(crate) fn warn_plain_passwords(self: &Rc<Self>) {
        let cfg = thurn_core::config::Config::load(&self.paths.config_file).unwrap_or_else(|_| self.cfg().as_ref().clone());
        let plain = cfg.plain_passwords();
        if plain.is_empty() || !cfg.security.warn_plain_passwords() || (!thurn_core::secrets::enabled() && !crate::demo_plain()) {
            return;
        }
        let keyring = thurn_core::secrets::available();
        let n = plain.len();
        let ask = gtk::AlertDialog::builder()
            .message(if n == 1 { "Unencrypted credential in config.toml" } else { "Unencrypted credentials in config.toml" })
            .detail(format!(
                "{}\n\nAnyone with a copy of config.toml can read these credentials.{}",
                plain.join("\n"),
                if keyring { "" } else { " No keyring is available." }
            ))
            .buttons(if keyring { vec!["Don't Warn Again", "Later", if thurn_core::secrets::using_vault() { "Move to Vault" } else { "Move to the Keyring" }] } else { vec!["Don't Warn Again", "Later"] })
            .cancel_button(1)
            .default_button(if keyring { 2 } else { 1 })
            .build();
        let w = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let Some(g) = w.upgrade() else { return };
            match r {
                Ok(0) => match thurn_core::accounts::update(&g.paths.config_file, "", &[(vec!["security", "warn_plain_passwords"], thurn_core::accounts::Value::Bool(false))]) {
                    Ok(cfg) => {
                        std::sync::Arc::make_mut(&mut g.cfg.borrow_mut()).security.warn_plain_passwords = cfg.security.warn_plain_passwords;
                        g.set_status("no more warnings about credentials in config.toml (Settings → General → Passwords turns them back on)", false);
                    }
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                },
                Ok(2) => match thurn_core::accounts::move_passwords_to_keyring(&g.paths.config_file) {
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
fn passphrase(parent: &gtk::Window, title: &str, label: &str, twice: bool, done: impl Fn(String) + 'static) {
    let dlg = gtk::Window::builder().title(title).transient_for(parent).modal(true).default_width(420).resizable(false).build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
    margins(&b, 12);
    b.append(&gtk::Label::builder().label(label).xalign(0.0).wrap(true).build());
    let one = gtk::PasswordEntry::builder().show_peek_icon(true).build();
    let two = gtk::PasswordEntry::builder().show_peek_icon(true).placeholder_text("again").visible(twice).build();
    let note = gtk::Label::builder().xalign(0.0).css_classes(["error"]).build();
    b.append(&one);
    b.append(&two);
    b.append(&note);
    let ok = gtk::Button::with_label("OK");
    ok.add_css_class("suggested-action");
    ok.set_halign(gtk::Align::End);
    b.append(&ok);
    dlg.set_child(Some(&b));
    let go = {
        let (d, one, two, note) = (dlg.clone(), one.clone(), two.clone(), note.clone());
        Rc::new(move || {
            let p = one.text().to_string();
            if p.len() < 8 {
                return note.set_text("Enter at least 8 characters");
            }
            if twice && two.text() != p {
                return note.set_text("The passphrases do not match");
            }
            d.close();
            done(p);
        })
    };
    let g = go.clone();
    ok.connect_clicked(move |_| g());
    let g = go.clone();
    one.connect_activate(move |_| g());
    two.connect_activate(move |_| go());
    dlg.present();
}

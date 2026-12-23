use super::*;
use crate::sharing::Form;
use thurn_mail::sharing::{Accounts, Settings as Bucket};
pub(super) const PREFIX: &str = "#file-storage:";

impl Settings {
    pub(crate) fn add_storage(gui: &Rc<Gui>) {
        Self::open(gui);
        let current = gui.windows.settings.borrow().clone();
        if let Some(s) = current {
            s.leave(|s| s.setup(&s.window, SetupType::Storage));
        }
    }

    pub(crate) fn open_file_sharing(gui: &Rc<Gui>, mail: &str) {
        Self::open(gui);
        let Some(settings) = gui.windows.settings.borrow().clone() else {
            return;
        };
        if settings.account.borrow().as_deref() != Some(mail) {
            let mail = mail.to_owned();
            return settings.leave(move |s| {
                s.fill_list(Some(&mail));
                s.focus_sharing();
            });
        }
        settings.focus_sharing();
    }

    fn focus_sharing(&self) {
        let settings = self;
        settings.page.set_current_page(Some(0));
        if let Some(form) = &settings.data.borrow().sharing {
            form.focus_storage();
        }
    }

    pub(super) fn sharing_controls(
        self: &Rc<Self>,
        accounts: &Accounts,
        mail: &str,
        grid: &gtk::Grid,
    ) {
        let add = gtk::Button::with_label("Add Storage Account…");
        let weak = Rc::downgrade(self);
        add.connect_clicked(move |_| {
            if let Some(s) = weak.upgrade() {
                s.leave(|s| s.setup_for(&s.window, SetupType::Storage, s.account.borrow().clone()));
            }
        });
        if accounts.storage.iter().all(|s| s.read_only) {
            add.set_halign(gtk::Align::Start);
            grid.attach(&add, 0, 0, 2, 1);
            let hint = gtk::Label::builder()
                .label("Add writable storage to send large attachments as links.")
                .xalign(0.)
                .wrap(true)
                .css_classes(["dim"])
                .build();
            grid.attach(&hint, 0, 1, 2, 1);
            return;
        }
        let edit = gtk::Button::with_label("Edit…");
        let weak = Rc::downgrade(self);
        edit.connect_clicked(move |_| {
            let Some(s) = weak.upgrade() else { return };
            let Some(key) = s
                .data
                .borrow()
                .sharing
                .as_ref()
                .map(|f| format!("{PREFIX}{}", f.selected()))
            else {
                return;
            };
            s.leave(move |s| s.fill_list(Some(&key)));
        });
        let form = crate::sharing::RuleForm::new(accounts, mail, grid, &edit, &add);
        self.data.borrow_mut().sharing = Some(form);
    }

    pub(super) fn storage_rows(&self) {
        let Some(gui) = self.gui.upgrade() else {
            return;
        };
        let accounts = match Accounts::load(&gui.paths) {
            Ok(a) => a,
            Err(e) => {
                self.say(&format!("Cannot read storage accounts: {e:#}"), true);
                return;
            }
        };
        for s in &accounts.storage {
            let key = format!("{PREFIX}{}", s.id);
            let label = if s.read_only {
                format!("{} · read only", s.bucket)
            } else {
                s.bucket.clone()
            };
            let row = Self::account_row(&key, &s.name, &label, None);
            row.add_css_class("storage-group");
            self.list.append(&row);
        }
    }
    pub(super) fn storage_tab(self: &Rc<Self>, id: &str) {
        let Some(g) = self.gui.upgrade() else { return };
        self.retry.set_visible(false);
        self.test.set_visible(true);
        let accounts = match Accounts::load(&g.paths) {
            Ok(a) => a,
            Err(e) => return self.say(&format!("{e:#}"), true),
        };
        let Ok(account) = accounts.find(id) else {
            return self.say("Storage account unavailable.", true);
        };
        let tab = self.tab("File Storage");
        let form = Form::new(account);
        let manage = gtk::Button::builder()
            .label("Stored Files…")
            .halign(gtk::Align::Start)
            .build();
        let (weak, key) = (Rc::downgrade(self), id.to_owned());
        manage.connect_clicked(move |_| {
            let Some(s) = weak.upgrade() else { return };
            let key = key.clone();
            s.leave(move |s| {
                if let Some(gui) = s.gui.upgrade() {
                    crate::sharing::manage(&gui, &s.window, &key);
                }
            });
        });
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        bar.append(&manage);
        let access = if account.read_only {
            "Read only"
        } else {
            "Read and write configured"
        };
        bar.append(&gtk::Label::new(Some(access)));
        tab.append(&bar);
        let used = self.section(&tab, "Used by");
        let mut row = 0;
        let cfg = g.cfg();
        for mail in &cfg.accounts {
            let rule = accounts.rule(&mail.name);
            if rule.storage != id {
                continue;
            }
            let label = cfg.account_label(&mail.name);
            let button = gtk::Button::with_label(label);
            button.set_halign(gtk::Align::Start);
            let (weak, name) = (Rc::downgrade(self), mail.name.clone());
            button.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() {
                    let name = name.clone();
                    s.leave(move |s| {
                        s.fill_list(Some(&name));
                        s.focus_sharing();
                    });
                }
            });
            use thurn_mail::sharing::Mode;
            let policy = match rule.mode {
                Mode::Disabled => "Disabled".into(),
                Mode::Automatic => format!("Automatic · {} MB", rule.threshold_mb),
                Mode::Ask => format!("Ask · {} MB", rule.threshold_mb),
                Mode::Manual => "Manual only".into(),
            };
            let detail = if rule.enabled() {
                format!(
                    "{policy} · {} {}",
                    rule.days,
                    if rule.days == 1 { "day" } else { "days" }
                )
            } else {
                policy
            };
            used.attach(&button, 0, row, 1, 1);
            used.attach(
                &gtk::Label::builder().label(detail).xalign(0.).build(),
                1,
                row,
                1,
                1,
            );
            row += 1;
        }
        if row == 0 {
            let text = if account.read_only {
                "Available for retrieving previously shared files."
            } else {
                "No mail account uses this storage by default."
            };
            used.attach(
                &gtk::Label::builder()
                    .label(text)
                    .xalign(0.)
                    .wrap(true)
                    .build(),
                0,
                0,
                2,
                1,
            );
        }
        let heading = gtk::Label::builder()
            .label("Connection settings")
            .xalign(0.)
            .css_classes(["section-title"])
            .build();
        tab.append(&heading);
        tab.append(&form.grid);
        self.data.borrow_mut().storage = Some(form);
        self.say("", false);
    }
    fn affected(&self, accounts: &Accounts, id: &str) -> String {
        let Some(cfg) = self.on_disk_config() else {
            return "Mail accounts using this storage".into();
        };
        cfg.accounts
            .iter()
            .filter(|a| accounts.rule(&a.name).storage == id)
            .map(|a| cfg.account_label(&a.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(super) fn storage_action(self: &Rc<Self>, test: bool) {
        let Some(g) = self.gui.upgrade() else { return };
        let Some(form) = self.data.borrow().storage.clone() else {
            return;
        };
        if !test {
            let new = form.values();
            let accounts = match Accounts::load(&g.paths) {
                Ok(a) => a,
                Err(e) => return self.say(&format!("{e:#}"), true),
            };
            let Ok(old) = accounts.find(&new.id) else {
                return self.say("Reload the storage account.", true);
            };
            let moved = old.target() != new.target();
            let affected = self.affected(&accounts, &new.id);
            if moved || (new.read_only && !old.read_only && !affected.is_empty()) {
                let mut detail = if moved {
                    format!(
                        "Files and links stay at {}. Keep the old location as a separate read-only account to retrieve its files.",
                        old.target()
                    )
                } else {
                    "Existing links stay active until they expire.".to_owned()
                };
                if !affected.is_empty() {
                    detail.push_str(&format!("\n\nThis clears the sharing settings for {affected}. Select storage again for each account to resume sharing."));
                }
                let next = self.guard.after.take();
                let weak = Rc::downgrade(self);
                crate::dialogs::confirm(
                    &self.window,
                    if moved {
                        "Change storage location?"
                    } else {
                        "Make storage read only?"
                    },
                    &detail,
                    "Save",
                    move || {
                        if let Some(s) = weak.upgrade() {
                            s.guard.after.replace(next);
                            s.run_storage(form, false);
                        }
                    },
                );
                return;
            }
        }
        self.run_storage(form, test);
    }

    fn run_storage(self: &Rc<Self>, form: Form, test: bool) {
        let Some(g) = self.gui.upgrade() else { return };
        let w = Rc::downgrade(self);
        form.run(g.paths.clone(), test, &self.window, move |result| {
            let Some(s) = w.upgrade() else { return };
            match result {
                Ok(_) if test => s.say(
                    "Bucket listing succeeded. Upload and delete permissions were not tested.",
                    false,
                ),
                Ok(id) => {
                    s.fill_list(Some(&format!("{PREFIX}{id}")));
                    s.say("Storage settings saved.", false);
                    s.finish_save();
                }
                Err(e) => {
                    s.guard.after.take();
                    s.say(&format!("{e:#}"), true);
                }
            }
        });
    }
    pub(super) fn new_storage(
        self: &Rc<Self>,
        dlg: &gtk::Window,
        mail: Option<String>,
    ) -> gtk::Grid {
        let form = Form::new(&Bucket::default());
        let status = gtk::Label::builder()
            .wrap(true)
            .max_width_chars(45)
            .xalign(0.)
            .build();
        form.grid.attach(&status, 0, 10, 2, 1);
        let clear = status.clone();
        form.grid.connect_unmap(move |_| clear.set_text(""));
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let outer = gtk::Grid::new();
        outer.attach(&form.grid, 0, 0, 1, 1);
        outer.attach(&bar, 0, 1, 1, 1);
        for (label, test) in [("Test Connection", true), ("Add Storage Account", false)] {
            let button = gtk::Button::with_label(label);
            if !test {
                button.add_css_class("suggested-action");
            }
            bar.append(&button);
            let (w, d, status, f) = (
                Rc::downgrade(self),
                dlg.downgrade(),
                status.clone(),
                form.clone(),
            );
            let mail = mail.clone();
            button.connect_clicked(move |_| {
                let (Some(s), Some(d)) = (w.upgrade(), d.upgrade()) else {
                    return;
                };
                let Some(gui) = s.gui.upgrade() else { return };
                let (status, dialog) = (status.clone(), d.clone());
                let gui_paths = gui.paths.clone();
                let origin = mail.clone();
                f.run(gui.paths.clone(), test, &d, move |result| match result {
                    Ok(_) if test => crate::dialogs::show_status(
                        &status,
                        "Bucket listing succeeded. Upload and delete permissions were not tested.",
                        false,
                    ),
                    Ok(id) => {
                        s.window.present();
                        dialog.close();
                        if let Some(mail) = origin
                            && Accounts::load(&gui_paths)
                                .is_ok_and(|a| a.find(&id).is_ok_and(|b| !b.read_only))
                        {
                            s.fill_list(Some(&mail));
                            s.focus_sharing();
                            if let Some(form) = &s.data.borrow().sharing {
                                form.select(&id);
                            }
                            return s.say(
                                "Storage added. Save to use it for this mail account.",
                                false,
                            );
                        }
                        s.fill_list(Some(&format!("{PREFIX}{id}")));
                        s.say(
                            "Select this storage account under File Sharing for each mail account.",
                            false,
                        );
                    }
                    Err(e) => crate::dialogs::show_status(&status, &format!("{e:#}"), true),
                });
            });
        }
        outer
    }
    pub(super) fn remove_storage(self: &Rc<Self>, id: String) {
        let Some(g) = self.gui.upgrade() else { return };
        let Ok(accounts) = Accounts::load(&g.paths) else {
            return;
        };
        let Ok(account) = accounts.find(&id) else {
            return;
        };
        let affected = self.affected(&accounts, &id);
        let mut detail =
            "This removes the saved credential. Remote files and existing links stay in place."
                .to_string();
        if !affected.is_empty() {
            detail.push_str(&format!("\n\nSharing will be disabled for {affected}."));
        }
        let ask = gtk::AlertDialog::builder()
            .message(format!("Remove {}?", account.name))
            .detail(detail)
            .buttons(["Cancel", "Remove"])
            .cancel_button(0)
            .default_button(0)
            .build();
        let s = self.clone();
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |v| {
            if !matches!(v, Ok(1)) {
                return;
            }
            let paths = g.paths.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || Accounts::remove(&paths, &id)).await;
                s.fill_list(Some(""));
                match result {
                    Ok(Ok(())) => s.say("Storage account removed.", false),
                    Ok(Err(e)) => s.say(&format!("{e:#}"), true),
                    _ => s.say("Could not remove account", true),
                }
            });
        });
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn storage_sidebar_and_sending_rule() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    use crate::local_pim_test::find;
    let (_app, gui, _db, _, _) = test_mailboxes()?;
    let file = gui.paths.data_dir.join("file-sharing.json");
    std::fs::write(
        &file,
        r#"{"enabled":true,"endpoint":"https://storage.googleapis.com","bucket":"bucket","access_key":"offline","region":"auto","threshold_mb":1,"days":2}"#,
    )?;
    Accounts::migrate(&gui.paths)?;
    let accounts = Accounts::load(&gui.paths)?;
    assert!(accounts.rule("first").enabled());
    assert!(!accounts.rule("future").enabled());
    Settings::open(&gui);
    let settings = gui.windows.settings.borrow().clone().unwrap();
    let row = settings.list.row_at_index(3).unwrap();
    assert!(row.widget_name().starts_with(PREFIX));
    assert_eq!(
        row.header().and_downcast::<gtk::Label>().unwrap().text(),
        "File Storage"
    );
    settings.list.select_row(Some(&row));
    assert!(settings.data.borrow().storage.is_some());
    let bucket_label = |label: &gtk::Label| label.text() == "Bucket name";
    assert!(find(settings.window.upcast_ref(), &bucket_label).is_some());
    use crate::compose::find_button;
    find_button(settings.window.upcast_ref(), "Stored Files…")
        .unwrap()
        .emit_clicked();
    let manager = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.title().as_deref() == Some("Stored Files — bucket"))
        .unwrap();
    assert!(find_button(manager.upcast_ref(), "Upload Files…").is_some());
    assert!(find_button(manager.upcast_ref(), "Share in New Message…").is_some());
    manager.close();
    let input = find(settings.window.upcast_ref(), &|e: &gtk::Entry| {
        e.text() == "bucket" && e.placeholder_text().is_some()
    })
    .unwrap();
    input.set_text("other-bucket");
    find_button(settings.window.upcast_ref(), "Stored Files…")
        .unwrap()
        .emit_clicked();
    crate::live::tests::click_dialog("Keep Editing");
    wait(|| !settings.guard.asking.get());
    assert!(settings.dirty());
    settings.save();
    crate::live::tests::click_dialog("Cancel");
    assert_eq!(Accounts::load(&gui.paths)?.storage[0].bucket, "bucket");
    input.set_text("bucket");
    settings
        .list
        .select_row(settings.list.row_at_index(1).as_ref());
    assert!(settings.data.borrow().sharing.is_some());
    let mode = find(settings.window.upcast_ref(), &|e: &gtk::DropDown| {
        e.model()
            .and_downcast::<gtk::StringList>()
            .and_then(|l| l.string(3))
            .as_deref()
            == Some("Manual only")
    })
    .unwrap();
    assert_eq!(mode.selected(), 2);
    let destination = find(settings.window.upcast_ref(), &|e: &gtk::DropDown| {
        e.model()
            .and_downcast::<gtk::StringList>()
            .and_then(|l| l.string(1))
            .as_deref()
            == Some("bucket")
    })
    .unwrap();
    destination.set_selected(0);
    assert_eq!(mode.selected(), 0);
    destination.set_selected(1);
    assert_eq!(mode.selected(), 1);
    mode.set_selected(3);
    let port = settings
        .fields
        .borrow()
        .iter()
        .find(|f| f.path == ["imap", "port"])
        .unwrap()
        .widget
        .clone()
        .downcast::<gtk::Entry>()
        .unwrap();
    let initial = port.text();
    port.set_text("100000");
    settings.save();
    assert!(settings.status.text().contains("65535"));
    assert_eq!(
        Accounts::load(&gui.paths)?.rule("first").mode,
        thurn_mail::sharing::Mode::Automatic
    );
    port.set_text(&initial);
    settings.save();
    assert_eq!(
        Accounts::load(&gui.paths)?.rule("first").mode,
        thurn_mail::sharing::Mode::Manual
    );
    assert_eq!(
        Accounts::load(&gui.paths)?.rule("second").mode,
        thurn_mail::sharing::Mode::Automatic
    );
    wait(|| settings.test.is_sensitive());
    settings.add_dialog();
    let dlg = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.title().as_deref() == Some("Add Account — thurn"))
        .unwrap();
    crate::compose::find_button(dlg.upcast_ref(), "File Storage").unwrap().emit_clicked();
    let add = crate::compose::find_button(dlg.upcast_ref(), "Add Storage Account").unwrap();
    wait(|| add.is_mapped());
    assert!(find(dlg.upcast_ref(), &bucket_label).unwrap().is_mapped());
    dlg.close();
    settings.window.close();
    Settings::open_file_sharing(&gui, "second");
    let reopened = gui.windows.settings.borrow().clone().unwrap();
    assert_eq!(reopened.account.borrow().as_deref(), Some("second"));
    assert!(reopened.data.borrow().sharing.is_some());
    reopened.window.close();
    gui.window.close();
    Ok(())
}

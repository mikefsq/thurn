use super::*;
use thurn_core::sharing::{Accounts, Mode, Pending, Settings};

impl Compose {
    pub(crate) fn sharing_sender(&self) -> String {
        self.draft.borrow().account.clone()
    }

    pub(crate) fn include_stored(
        self: &Rc<Self>,
        mail: &str,
        files: Vec<Pending>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.state.get() == SendState::Editing && self.sharing_sender() == mail,
            "Sender changed. Select the files again."
        );
        let mut d = self.draft.borrow_mut();
        let n = d.shared.len();
        for p in files {
            if !d.shared.iter().any(|old| old.same_file(&p)) {
                d.shared.push(p);
            }
        }
        let added = d.shared.len() - n;
        drop(d);
        if added > 0 {
            self.place_shares();
            self.editor.view.grab_focus();
            self.editor
                .view
                .scroll_mark_onscreen(&self.editor.view.buffer().get_insert());
        }
        self.show_attachments();
        self.say(
            if added == 0 {
                "Already included."
            } else {
                "Active links keep their expiration. New links are created when sent."
            },
            false,
        );
        Ok(())
    }

    fn storage(&self, a: &Accounts) -> anyhow::Result<Option<Settings>> {
        let d = self.draft.borrow();
        let override_id = self.storage_override.borrow();
        let selected = override_id.as_deref().or_else(|| {
            d.shared
                .first()
                .map(|p| p.storage())
                .filter(|s| !s.is_empty())
        });
        a.sending(&d.account, selected)
    }

    pub(super) fn storage_menu(self: &Rc<Self>) -> Option<Settings> {
        let g = self.gui.upgrade()?;
        let pop = gtk::Popover::new();
        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        pop.set_child(Some(&list));
        self.storage_btn.set_popover(Some(&pop));
        let item = |label: &str, action: fn(&Rc<Self>, &Rc<Gui>)| {
            let button = gtk::Button::with_label(label);
            button.add_css_class("flat");
            let (w, p) = (self.weak(), pop.downgrade());
            button.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    p.popdown()
                }
                if let Some(c) = w.upgrade()
                    && let Some(g) = c.gui.upgrade()
                    && c.state.get() == SendState::Editing
                {
                    action(&c, &g);
                }
            });
            list.append(&button);
        };
        let a = Accounts::load(&g.paths);
        let settings = a.as_ref().ok().and_then(|a| self.storage(a).ok().flatten());
        if settings.is_some() {
            item("Choose Local Files…", |c, _| c.pick_files(true));
            item("Share Stored File…", |c, g| {
                if let Ok(Some(s)) = Accounts::load(&g.paths).and_then(|a| c.storage(&a)) {
                    crate::sharing::pick(g, c, &s.id);
                } else {
                    c.say("Check File Sharing settings for this sender.", true);
                }
            });
        } else {
            self.storage_btn
                .set_tooltip_text(Some("Set up file sharing for this sender"));
            item("Set Up File Sharing…", |c, g| {
                crate::settings::Settings::open_file_sharing(g, &c.sharing_sender())
            });
            return None;
        }
        let settings = settings?;
        let a = a.ok()?;
        let d = self.draft.borrow();
        if a.rule(&d.account).allow_switch {
            list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            for s in a.storage.iter().filter(|s| !s.read_only) {
                let b = gtk::Button::with_label(&s.name);
                b.set_sensitive(s.id != settings.id);
                b.add_css_class("flat");
                let (w, id, p) = (self.weak(), s.id.clone(), pop.downgrade());
                b.connect_clicked(move |_| {
                    if let Some(pop) = p.upgrade() {
                        pop.popdown()
                    }
                    if let Some(c) = w.upgrade() {
                        let account = c.draft.borrow().account.clone();
                        c.change_storage(&account, Some(&id), None);
                    }
                });
                list.append(&b);
            }
        }
        self.storage_btn
            .set_tooltip_text(Some(&format!("Share files using {}", settings.name)));
        Some(settings)
    }

    pub(super) fn change_storage(
        self: &Rc<Self>,
        account: &str,
        id: Option<&str>,
        sender: Option<u32>,
    ) {
        let Some(g) = self.gui.upgrade() else { return };
        let mut shares = self.draft.borrow().shared.clone();
        let mut validate = || -> anyhow::Result<Settings> {
            let a = Accounts::load(&g.paths)?;
            let s=a.sending(account,id)?.ok_or_else(||anyhow::anyhow!("File sharing is disabled for this sender. Remove shared files before switching."))?;
            for file in &mut shares {
                file.change_storage(&g.paths, &s)?
            }
            Ok(s)
        };
        let s = match validate() {
            Ok(s) => s,
            Err(e) => return self.say(&e.to_string(), true),
        };
        let selected = id.map(str::to_owned);
        if shares.is_empty() {
            self.storage_override.replace(selected);
            self.show_attachments();
            return;
        }
        self.state.set(SendState::Confirming);
        let c = self.clone();
        glib::spawn_future_local(async move {
            let ask = gtk::AlertDialog::builder()
                .message(format!("Share {} file(s) using {}?", shares.len(), s.name))
                .detail(format!(
                    "{}\nExisting links keep their expiration. New links last {} day(s).",
                    s.target(),
                    s.days
                ))
                .buttons(["Cancel", "Change"])
                .cancel_button(0)
                .default_button(0)
                .build();
            let yes = matches!(ask.choose_future(Some(&c.window)).await, Ok(1));
            c.edit_again();
            if yes {
                c.storage_override.replace(selected);
                c.draft.borrow_mut().shared = shares;
                if let Some(index) = sender {
                    c.changing_sender.set(true);
                    c.from.set_selected(index);
                    c.changing_sender.set(false);
                    c.apply_from();
                }
                c.show_attachments();
            }
        });
    }

    pub(super) fn add_files(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if self.state.get() != SendState::Editing {
            return;
        }
        let Some(g) = self.gui.upgrade() else { return };
        let (mode, settings) = match Accounts::load(&g.paths)
            .and_then(|a| Ok((a.rule(&self.draft.borrow().account).mode, self.storage(&a)?)))
        {
            Ok(v) => v,
            Err(e) => {
                let dialog = gtk::AlertDialog::builder()
                    .message("File sharing settings are unavailable")
                    .detail(format!(
                        "{e}\n\nAttach these files directly without uploading or creating links?"
                    ))
                    .buttons(["Cancel", "Attach Normally"])
                    .default_button(0)
                    .cancel_button(0)
                    .build();
                let c = self.clone();
                self.state.set(SendState::Confirming);
                glib::spawn_future_local(async move {
                    let choice = dialog.choose_future(Some(&c.window)).await;
                    c.edit_again();
                    if matches!(choice, Ok(1)) {
                        if paths.iter().all(|p| p.is_file()) {
                            c.finish_files(paths, vec![], None);
                        } else {
                            c.say("Select existing files to attach.", true);
                        }
                    }
                });
                return;
            }
        };
        let mut shared = vec![];
        let mut normal = vec![];
        for path in paths {
            if !path.is_file() {
                self.say(&format!("Not a file: {}", path.display()), true);
            } else if matches!(mode, Mode::Ask | Mode::Automatic)
                && settings.as_ref().is_some_and(|s| {
                    path.metadata()
                        .is_ok_and(|m| m.len() >= u64::from(s.threshold_mb) * 1_000_000)
                })
            {
                shared.push(path);
            } else {
                normal.push(path)
            }
        }
        if mode == Mode::Ask
            && !shared.is_empty()
            && let Some(s) = settings.as_ref()
        {
            let dialog = gtk::AlertDialog::builder()
                .message("Share large attachments as links?")
                .detail(format!("{} file(s) meet the {} MB threshold and may exceed mail delivery limits. Share via {} instead? Anyone with the link can download until it expires. Active links keep their expiration. New links last {} day(s).", shared.len(), s.threshold_mb, s.name, s.days))
                .buttons(["Cancel", "Attach Normally", "Share as Link"])
                .cancel_button(0).default_button(0).build();
            let c = self.clone();
            self.state.set(SendState::Confirming);
            glib::spawn_future_local(async move {
                let result = dialog.choose_future(Some(&c.window)).await;
                c.edit_again();
                match result {
                    Ok(1) => normal.append(&mut shared),
                    Ok(2) => {}
                    _ => return,
                }
                c.finish_files(normal, shared, settings);
            });
        } else {
            self.finish_files(normal, shared, settings)
        }
    }
    fn finish_files(
        self: &Rc<Self>,
        normal: Vec<PathBuf>,
        shared: Vec<PathBuf>,
        settings: Option<Settings>,
    ) {
        let mut d = self.draft.borrow_mut();
        d.unresolved.retain(|p| !normal.contains(p));
        d.attachments.extend(normal);
        drop(d);
        self.show_attachments();
        if !shared.is_empty()
            && let Some(s) = settings
        {
            self.prepare_links(shared, s, None)
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn switching_senders_does_not_redirect_shared_files() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    let (_app, g, _db, _, _) = test_mailboxes()?;
    let path = g.paths.data_dir.join("file-sharing.json");
    std::fs::write(
        path,
        r#"{"enabled":true,"endpoint":"https://storage.googleapis.com","bucket":"bucket","access_key":"offline","region":"auto","threshold_mb":1,"days":2}"#,
    )?;
    Accounts::migrate(&g.paths)?;
    let a = Accounts::load(&g.paths)?;
    let mut rule = a.rule("first");
    rule.mode = Mode::Manual;
    rule.allow_switch = true;
    Accounts::set_rule(&g.paths, "first", rule)?;
    Accounts::set_rule(&g.paths, "second", thurn_core::sharing::Rule::off())?;
    let draft = Draft::new(&g.cfg(), "first")?;
    let c = Compose::open(&g, draft, None, None);
    assert!(c.storage_btn.is_visible());
    let path = g.paths.data_dir.join("big.pdf");
    std::fs::File::create(&path)?.set_len(1_100_000)?;
    c.add_files(vec![path]);
    assert!(!c.busy() && c.collect().shared.is_empty());
    find_button(c.attach_box.upcast_ref(), "Share as Link")
        .unwrap()
        .emit_clicked();
    wait(|| !c.busy());
    assert_eq!(c.collect().shared.len(), 1);
    let other = c
        .identities
        .iter()
        .position(|(name, _)| name == "second")
        .unwrap() as u32;
    c.from.set_selected(other);
    assert_eq!(c.collect().account, "first");
    assert_ne!(c.from.selected(), other);
    c.draft.borrow_mut().shared.clear();
    c.from.set_selected(other);
    assert_eq!(c.collect().account, "second");
    assert!(c.storage_btn.is_visible());
    let pop = c.storage_btn.popover().unwrap();
    assert!(find_button(pop.upcast_ref(), "Set Up File Sharing…").is_some());
    assert!(find_button(pop.upcast_ref(), "Choose Local Files…").is_none());
    let container = &g.preview.shared;
    let body = format!(
        "Shared file: sample (1 bytes)\nDownload until tomorrow\nhttps://storage.googleapis.com/bucket/thurn/files/{}/{}?X-Amz-Signature={}\nSHA-256: {}",
        "a".repeat(32),
        "b".repeat(32),
        "d".repeat(64),
        "c".repeat(64)
    );
    let links = |sent| thurn_core::sharing::links(&body, &g.paths, sent);
    crate::sharing::show_links(&g, container, links(false));
    let menu = || crate::local_pim_test::find(container.upcast_ref(), &|_: &gtk::MenuButton| true);
    assert!(menu().is_none());
    crate::dialogs::clear_box(container);
    crate::sharing::show_links(&g, container, links(true));
    let pop = menu().unwrap().popover().unwrap();
    for label in [
        "Revoke Access…",
        "Delete Stored File…",
        "Copy Current Link",
        "Create New Link…",
        "Check Availability",
        "Copy SHA-256",
    ] {
        assert!(find_button(pop.upcast_ref(), label).unwrap().is_sensitive());
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK and an empty temporary THURN_HOME"]
fn damaged_storage_settings_allow_explicit_normal_attachment() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    let (_app, g, _db, _, _) = test_mailboxes()?;
    std::fs::write(g.paths.data_dir.join("file-sharing.json"), b"{")?;
    let path = g.paths.data_dir.join("small.txt");
    std::fs::write(&path, "fixture")?;
    let c = Compose::open(&g, Draft::new(&g.cfg(), "first")?, None, None);
    c.add_files(vec![path.clone()]);
    click_dialog("Cancel");
    wait(|| c.state.get() == SendState::Editing);
    assert!(c.collect().attachments.is_empty());
    c.add_files(vec![path.clone()]);
    click_dialog("Attach Normally");
    wait(|| c.state.get() == SendState::Editing);
    assert_eq!(c.collect().attachments, vec![path]);
    assert!(c.collect().shared.is_empty());
    Ok(())
}

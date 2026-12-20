use super::*;

fn messages(n: usize) -> String {
    format!("{n} message{}", if n == 1 { "" } else { "s" })
}

impl Gui {
    /// A folder picker (type to filter): every account's folders.
    pub(super) fn pick_folder(self: &Rc<Self>, title: &str, ok: &str, include: impl Fn(&store::Folder) -> bool, already: &std::collections::HashMap<i64, usize>, done: impl Fn(&Rc<Gui>, store::Folder) + 'static) {
        let mut folders: Vec<store::Folder> = self.folder_state.list.borrow().iter().filter(|f| f.selectable && include(f)).cloned().collect();
        folders.sort_by_key(|f| (f.account.to_lowercase(), f.name.to_lowercase()));
        let dlg = gtk::Window::builder().title(title).transient_for(&self.window).modal(true).default_width(420).default_height(480).build();
        let filter = gtk::SearchEntry::builder().placeholder_text("Type to filter folders").build();
        filter.update_property(&[gtk::accessible::Property::Label("Filter folders")]);
        let list = gtk::ListBox::new();
        list.update_property(&[gtk::accessible::Property::Label("Destination folders")]);
        for (i, f) in folders.iter().enumerate() {
            let mut text = format!("{} — {}", f.name, self.account_label(&f.account));
            if let Some(n) = already.get(&f.id) { text.push_str(&format!(" · {n} already here")); }
            let l = gtk::Label::builder().label(&text).xalign(0.0).margin_start(6).margin_top(2).margin_bottom(2).build();
            let r = gtk::ListBoxRow::new();
            r.set_child(Some(&l));
            r.set_widget_name(&i.to_string());
            r.set_tooltip_text(Some(&text));
            list.append(&r);
        }
        let f2 = filter.downgrade();
        list.set_filter_func(move |row| {
            let Some(filter) = f2.upgrade() else { return false };
            let q = filter.text().to_lowercase();
            q.is_empty() || row.tooltip_text().is_some_and(|t| t.to_lowercase().contains(&q))
        });
        let empty = gtk::Label::builder().wrap(true).visible(folders.is_empty())
            .label("No available destination. Create a folder in the source account or add a local archive.").build();
        filter.set_visible(!folders.is_empty());
        let l2 = list.clone();
        let hint = empty.clone();
        filter.connect_changed(move |entry| {
            l2.unselect_all();
            l2.invalidate_filter();
            let first = (0..).map_while(|i| l2.row_at_index(i)).find(|row| row.is_child_visible());
            hint.set_visible(first.is_none());
            if first.is_none() { hint.set_text(&format!("No folders match “{}”", entry.text())); }
            l2.select_row(first.as_ref());
        });
        let b = crate::dialogs::dialog_panel();
        b.append(&filter);
        b.append(&empty);
        b.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        let go = gtk::Button::with_label(ok);
        go.add_css_class("suggested-action");
        go.set_sensitive(false);
        let action = go.clone();
        list.connect_row_selected(move |_, row| action.set_sensitive(row.is_some_and(|r| r.is_child_visible())));
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        buttons.append(&gtk::Button::builder().label("Cancel").action_name("window.close").build());
        buttons.append(&go);
        b.append(&buttons);
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (d, search) = (dlg.downgrade(), filter.clone());
        keys.connect_key_pressed(move |_, key, _, _| {
            if key != gtk::gdk::Key::Escape { return glib::Propagation::Proceed; }
            if !search.text().is_empty() { search.set_text(""); }
            else if let Some(d) = d.upgrade() { d.close(); }
            glib::Propagation::Stop
        });
        dlg.add_controller(keys);
        dlg.set_child(Some(&b));
        let done = Rc::new(done);
        let choose = {
            let (g, d, l) = (Rc::downgrade(self), dlg.downgrade(), list.downgrade());
            Rc::new(move || {
                let (Some(g), Some(d), Some(r)) = (g.upgrade(), d.upgrade(), l.upgrade().and_then(|l| l.selected_row()).filter(|r| r.is_child_visible())) else { return };
                let Some(f) = r.widget_name().parse::<usize>().ok().and_then(|i| folders.get(i)).cloned() else { return };
                d.close();
                done(&g, f);
            })
        };
        let c = choose.clone();
        list.connect_row_activated(move |_, _| c());
        go.connect_clicked(move |_| choose());
        filter.connect_activate({
            let l = list.clone();
            move |_| {
                if let Some(r) = l.selected_row() {
                    r.activate();
                }
            }
        });
        list.select_row(list.row_at_index(0).as_ref());
        dlg.present();
        if filter.get_visible() { filter.grab_focus(); }
    }

    pub(super) fn go_folder_dialog(self: &Rc<Self>) {
        self.pick_folder("Go to Folder", "Go", |_| true, &Default::default(), |g, f| {
            g.folders.select_folder(f.id);
        });
    }

    pub(crate) fn move_dialog(self: &Rc<Self>) { self.transfer_dialog(true); }

    pub(super) fn copy_dialog(self: &Rc<Self>) { self.transfer_dialog(false); }

    pub(super) fn transfer_dialog(self: &Rc<Self>, moving: bool) {
        self.with_selection(self.selected_ids(false), None, move |g, selection| {
            let verb = if moving { "Move" } else { "Copy" };
            let mut sources = std::collections::BTreeMap::new();
            let mut accounts = std::collections::HashMap::new();
            for &(_, id) in &selection.messages {
                let Some(account) = accounts.entry(id).or_insert_with(|| g.account_of(id)) else {
                    return g.set_status("A source folder is unavailable. Check the selection and try again.", true);
                };
                *sources.entry(account.clone()).or_insert(0usize) += 1;
            }
            if sources.len() == 1 {
                return g.choose_destination(selection, moving, sources.into_keys().next());
            }
            let dlg = gtk::Window::builder().title(format!("{verb} {} messages", selection.messages.len()))
                .transient_for(&g.window).modal(true).default_width(440).build();
            let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
            margins(&body, 12);
            let local = g.cfg().local.iter().any(|a| g.folder_state.list.borrow().iter().any(|f|
                f.account == a.name && f.selectable));
            let explanation = if local {
                "Choose one account to use its folders, or use a local archive for all selected messages."
            } else {
                "Messages from different accounts can’t go to the same server folder. Choose one account to continue."
            };
            body.append(&gtk::Label::builder().label(explanation).wrap(true).xalign(0.).build());
            let choices = gtk::Box::new(gtk::Orientation::Vertical, 6);
            let selection = Rc::new(RefCell::new(Some(selection)));
            let accounts = Rc::new(accounts);
            let add = |label: String, account: Option<String>| {
                let button = gtk::Button::with_label(&label);
                let (weak, win, snapshot) = (Rc::downgrade(g), dlg.downgrade(), selection.clone());
                let accounts = accounts.clone();
                button.connect_clicked(move |_| {
                    let (Some(g), Some(d), Some(mut selected)) = (weak.upgrade(), win.upgrade(), snapshot.take()) else { return };
                    if let Some(source) = &account {
                        selected.messages.retain(|m| accounts.get(&m.1).and_then(Option::as_ref) == Some(source));
                    }
                    d.close();
                    g.choose_destination(selected, moving, account.clone());
                });
                choices.append(&button);
            };
            for (source, count) in sources {
                add(format!("{} · {}", g.account_label(&source), messages(count)), Some(source));
            }
            if local { add("All messages → Local archive…".into(), None); }
            body.append(&gtk::ScrolledWindow::builder().child(&choices).propagate_natural_height(true)
                .max_content_height(360).hscrollbar_policy(gtk::PolicyType::Never).build());
            body.append(&gtk::Button::builder().label("Cancel").action_name("window.close").halign(gtk::Align::End).build());
            dlg.set_child(Some(&body));
            dlg.present();
        });
    }

    fn choose_destination(self: &Rc<Self>, selection: crate::bulk::Selection, moving: bool, account: Option<String>) {
        let verb = if moving { "Move" } else { "Copy" };
        let source = account.as_deref().map(|a| self.account_label(a)).unwrap_or_else(|| "Local archive".into());
        let title = format!("{verb} {} — {source}", messages(selection.messages.len()));
        let mut folders = std::collections::HashMap::new();
        for &(_, id) in &selection.messages { *folders.entry(id).or_insert(0usize) += 1; }
        let cfg = self.cfg();
        let include = |f: &store::Folder| {
            (cfg.local.iter().any(|l| l.name == f.account) || account.as_ref() == Some(&f.account))
                && !(folders.len() == 1 && folders.contains_key(&f.id))
        };
        let selection = RefCell::new(Some(selection));
        self.pick_folder(&title, verb, include, &folders, move |g, f| {
            if let Some(selection) = selection.take() { g.transfer_selection(selection, f, moving); }
        });
    }

    pub(crate) fn transfer_to(self: &Rc<Self>, ids: Vec<i64>, f: store::Folder, moving: bool) {
        self.with_selection(ids, None, move |g, selection| g.transfer_selection(selection, f, moving));
    }

    pub(super) fn transfer_selection(self: &Rc<Self>, mut selection: crate::bulk::Selection, f: store::Folder, moving: bool) {
        let archive = self.cfg().local.iter().find(|l| l.name == f.account).cloned();
        selection.messages.retain(|m| m.1 != f.id);
        let rows = &selection.messages;
        if rows.is_empty() { return self.set_status("The selected messages are already in that folder.", false); }
        let within_account = rows.iter().all(|m| self.account_of(m.1).as_deref() == Some(&f.account));
        if !within_account && archive.is_none() {
            return self.set_status("Choose a folder in the source account or a local Maildir", true);
        }
        if moving && within_account {
            moved(self, &f.account, &f.name);
            let target = thurn_core::actions::Target::Folder(f.name);
            if rows.len() > crate::bulk::BATCH {
                return self.start_batches(selection, crate::bulk::Change::Move(target));
            }
            return match crate::bulk::checked_rows(&self.store, rows) {
                Ok(rows) => self.act_on(rows, target),
                Err(e) => self.set_status(&format!("{e:#}"), true),
            };
        }

        let (verb, past) = if moving { ("Moving", "Moved") } else { ("Copying", "Copied") };
        self.set_status(&format!("{verb} {} to {} — {}…", rows.len(), f.name, self.account_label(&f.account)), false);
        let (paths, dest) = (self.paths.clone(), f.clone());
        let source = self.cfg().account(&f.account).ok().cloned();
        let total = rows.len();
        let weak = Rc::downgrade(self);
        crate::jobs::run("transfer", move || {
            let mut count = 0;
            let mut downloading = false;
            let result = thurn_core::send::block_on(async {
                let store = store::Store::open(&paths)?;
                for batch in selection.messages.chunks(crate::bulk::BATCH) {
                    for row in crate::bulk::checked_rows(&store, batch)? {
                        downloading = !row.has_body || store.is_partial(row.id)?;
                        if let Some(archive) = &archive {
                            thurn_core::actions::archive::ArchiveTransfer {
                                paths: &paths, store: &store, destination: &dest, archive, moving,
                            }.transfer(&row).await?;
                        } else {
                            let account = source.as_ref().ok_or_else(|| anyhow::anyhow!("Source account unavailable"))?;
                            thurn_core::actions::complete(account, &paths, row.id).await?;
                            let raw = store.load_body(row.id)?.ok_or_else(|| anyhow::anyhow!("Message content is unavailable"))?;
                            store.copy_local(&dest.account, &dest.name, &raw, row.flags)?;
                        }
                        count += 1;
                        downloading = false;
                    }
                }
                Ok::<(), anyhow::Error>(())
            });
            Ok((count, result.map_err(|e| {
                if downloading {
                    format!("Message {} of {total} needed a full download. {e:#}", count + 1)
                } else { format!("{e:#}") }
            })))
        }, move |result| {
            let Some(g) = weak.upgrade() else { return };
            match result {
                Err(_) => g.set_status("The transfer was interrupted", true),
                Ok((count, result)) => {
                    g.engine.sync_account(&f.account);
                    g.refresh_rows();
                    let status = format!("{past} {count} of {total} to {} — {}", f.name, g.account_label(&f.account));
                    match result {
                        Ok(()) => {
                            if moving { moved(&g, &f.account, &f.name); }
                            g.set_status(&status, false);
                        }
                        Err(e) => g.set_status(&format!("{status}. {e}"), true),
                    }
                }
            }
        });
    }
}

#[test]
#[ignore = "requires isolated GTK"]
fn folder_and_transfer_scope() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    use crate::local_pim_test::find;
    let (_app, g, db, first, second) = test_mailboxes()?;
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400 && g.folders.view.is_mapped());
    let dialog = |title: &str| {
        let current = || gtk::Window::list_toplevels().into_iter().find_map(|w| {
            w.downcast::<gtk::Window>().ok().filter(|w| w.is_visible() && w.is_modal()
                && w.title().is_some_and(|t| t.starts_with(title)))
        });
        wait(|| current().is_some());
        current().unwrap()
    };
    let first_id = db.list(&[first])?[0].id;
    let second_id = db.list(&[second])?[0].id;
    g.list.select_ids(&[first_id]);
    let folder = g.folders.selected();
    let pos = (0..g.folders.selection.n_items()).find(|&pos|
        g.folders.node_at(pos).is_some_and(|n| n.folder == Some(second))).unwrap();
    let popup = || {
        g.folders.context.borrow().as_ref().unwrap()(pos, g.folders.view.upcast_ref(), 0., 0.);
        find(g.folders.view.upcast_ref(), &|p: &gtk::PopoverMenu| p.is_visible()).unwrap()
    };
    popup().popdown();
    let pop = popup();
    assert!(gtk::prelude::WidgetExt::activate_action(&pop, "folder.delete", None).is_err());
    gtk::prelude::WidgetExt::activate_action(&pop, "folder.new", None)?;
    pop.popdown();
    let new = dialog("New Folder");
    assert!(find(new.upcast_ref(), &|l: &gtk::Label| l.text().contains(&g.account_label("second"))).is_some());
    click_dialog("Cancel");
    assert_eq!(folder, g.folders.selected());
    assert_eq!(g.selected_ids(false), [first_id]);

    let action = |d: &gtk::Window, label: &str|
        find(d.upcast_ref(), &|b: &gtk::Button| b.label().as_deref() == Some(label)).unwrap();
    g.move_dialog();
    let empty = dialog("Move 1 message");
    assert!(!action(&empty, "Move").is_sensitive());
    assert!(find(empty.upcast_ref(), &|l: &gtk::Label| l.text().starts_with("No available")).is_some());
    action(&empty, "Cancel").emit_clicked();
    assert!(!empty.is_visible());

    db.upsert_folder("first", "Archive", None, Some("archive"), true)?;
    db.upsert_folder("second", "Archive", None, Some("archive"), true)?;
    g.reload_folders();
    g.list.select_ids(&[first_id, second_id]);
    g.move_dialog();
    g.list.select_ids(&[second_id]);
    let choice = dialog("Move 2 messages");
    action(&choice, &format!("{} · 1 message", g.account_label("first"))).emit_clicked();
    let pick = dialog("Move 1 message");
    let list = find(pick.upcast_ref(), &|_: &gtk::ListBox| true).unwrap();
    assert!(list.row_at_index(1).is_none());
    let selected = || list.selected_row().unwrap().tooltip_text().unwrap();
    assert_eq!(selected(), format!("Archive — {}", g.account_label("first")));
    let filter = find(pick.upcast_ref(), &|_: &gtk::SearchEntry| true).unwrap();
    filter.set_text("missing");
    assert!(!action(&pick, "Move").is_sensitive());
    assert!(list.selected_row().is_none());
    filter.set_text("archive");
    assert!(action(&pick, "Move").is_sensitive());
    let keys = pick.observe_controllers().iter::<glib::Object>().flatten()
        .filter_map(|obj| obj.downcast::<gtk::EventControllerKey>().ok())
        .find(|k| k.propagation_phase() == gtk::PropagationPhase::Capture).unwrap();
    let esc = || keys.emit_by_name::<bool>("key-pressed", &[&gtk::gdk::Key::Escape, &0u32, &gtk::gdk::ModifierType::empty()]);
    assert!(esc() && filter.text().is_empty() && pick.is_visible());
    assert!(esc() && !pick.is_visible());

    let path = g.paths.config_file.parent().unwrap().join("local-mail");
    let cfg = thurn_core::accounts::create_local(&g.paths, "Local", &path)?;
    let account = cfg.local[0].name.clone();
    g.apply_settings(cfg, false);
    wait(|| !g.engine.applying.get() && db.folder_named(&account, "INBOX").unwrap().is_some());
    g.reload_folders();
    wait(|| g.rows.load.borrow().is_none() && g.list.contains_id(first_id) && g.list.contains_id(second_id));
    g.list.select_ids(&[first_id, second_id]);
    g.copy_dialog();
    click_dialog("All messages → Local archive…");
    let pick = dialog("Copy 2 messages — Local archive");
    assert!(action(&pick, "Copy").is_sensitive());
    let folders = find(pick.upcast_ref(), &|_: &gtk::ListBox| true).unwrap();
    assert!((0..).map_while(|i| folders.row_at_index(i)).all(|r| r.tooltip_text().unwrap().ends_with(&g.account_label(&account))));
    pick.close();
    Ok(())
}

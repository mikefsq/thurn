use super::*;

impl Gui {
    /// A folder picker (type to filter): every account's folders.
    pub(super) fn pick_folder(self: &Rc<Self>, title: &str, ok: &str, include: impl Fn(&store::Folder) -> bool, done: impl Fn(&Rc<Gui>, store::Folder) + 'static) {
        let mut folders: Vec<store::Folder> = self.folder_state.list.borrow().iter().filter(|f| f.selectable && include(f)).cloned().collect();
        folders.sort_by_key(|f| (f.account.to_lowercase(), f.name.to_lowercase()));
        let dlg = gtk::Window::builder().title(title).transient_for(&self.window).modal(true).default_width(420).default_height(480).build();
        let filter = gtk::SearchEntry::builder().placeholder_text("Type to filter folders").build();
        let list = gtk::ListBox::new();
        for (i, f) in folders.iter().enumerate() {
            let text = format!("{} — {}", f.name, self.account_label(&f.account));
            let l = gtk::Label::builder().label(&text).xalign(0.0).margin_start(6).margin_top(2).margin_bottom(2).build();
            let r = gtk::ListBoxRow::new();
            r.set_child(Some(&l));
            r.set_widget_name(&i.to_string());
            r.set_tooltip_text(Some(&text));
            list.append(&r);
        }
        let f2 = filter.clone();
        list.set_filter_func(move |row| {
            let q = f2.text().to_lowercase();
            q.is_empty() || row.tooltip_text().is_some_and(|t| t.to_lowercase().contains(&q))
        });
        let l2 = list.clone();
        filter.connect_search_changed(move |_| {
            l2.invalidate_filter();
            l2.unselect_all();
            let mut i = 0;
            while let Some(r) = l2.row_at_index(i) {
                if r.is_child_visible() {
                    l2.select_row(Some(&r));
                    break;
                }
                i += 1;
            }
        });
        let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
        margins(&b, 8);
        b.append(&filter);
        b.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        let go = gtk::Button::with_label(ok);
        go.add_css_class("suggested-action");
        b.append(&go);
        dlg.set_child(Some(&b));
        let done = Rc::new(done);
        let choose = {
            let (g, d, l) = (Rc::downgrade(self), dlg.clone(), list.clone());
            Rc::new(move || {
                let (Some(g), Some(r)) = (g.upgrade(), l.selected_row()) else { return };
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
        filter.grab_focus();
    }

    pub(super) fn go_folder_dialog(self: &Rc<Self>) {
        self.pick_folder("Go to Folder", "Go", |_| true, |g, f| {
            g.folders.select_folder(f.id);
        });
    }

    pub(crate) fn move_dialog(self: &Rc<Self>) { self.transfer_dialog(true); }

    pub(super) fn copy_dialog(self: &Rc<Self>) { self.transfer_dialog(false); }

    pub(super) fn transfer_dialog(self: &Rc<Self>, moving: bool) {
        self.with_selection(self.selected_ids(false), None, move |g, selection| {
            let verb = if moving { "Move" } else { "Copy" };
            let n = selection.messages.len();
            let title = format!("{verb} {n} message{}", if n == 1 { "" } else { "s" });
            let folders: std::collections::HashSet<_> = selection.messages.iter().map(|m| m.1).collect();
            let sources: std::collections::HashSet<_> = folders.iter().map(|id| g.account_of(*id)).collect();
            let include = |f: &store::Folder| {
                (g.cfg().local.iter().any(|l| l.name == f.account) || (sources.len() == 1 && sources.contains(&Some(f.account.clone()))))
                    && !(moving && folders.len() == 1 && folders.contains(&f.id))
            };
            let selection = RefCell::new(Some(selection));
            g.pick_folder(&title, verb, include, move |g, f| {
                if let Some(selection) = selection.take() { g.transfer_selection(selection, f, moving); }
            });
        });
    }

    pub(crate) fn transfer_to(self: &Rc<Self>, ids: Vec<i64>, f: store::Folder, moving: bool) {
        self.with_selection(ids, None, move |g, selection| g.transfer_selection(selection, f, moving));
    }

    pub(super) fn transfer_selection(self: &Rc<Self>, mut selection: crate::bulk::Selection, f: store::Folder, moving: bool) {
        let archive = self.cfg().local.iter().find(|l| l.name == f.account).cloned();
        if moving { selection.messages.retain(|m| m.1 != f.id); }
        let rows = &selection.messages;
        if rows.is_empty() { return; }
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
            let result = thurn_core::send::block_on(async {
                let store = store::Store::open(&paths)?;
                for batch in selection.messages.chunks(crate::bulk::BATCH) {
                    for row in crate::bulk::checked_rows(&store, batch)? {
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
                    }
                }
                Ok::<(), anyhow::Error>(())
            });
            Ok((count, result.map_err(|e| format!("{e:#}"))))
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

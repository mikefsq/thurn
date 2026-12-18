use super::*;

impl Gui {
    /// Open an external .eml without importing it.
    pub(super) fn open_file_dialog(self: &Rc<Self>) {
        let filter = gtk::FileFilter::new();
        filter.add_pattern("*.eml");
        filter.add_mime_type("message/rfc822");
        filter.set_name(Some("Messages (.eml)"));
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let w = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Open Message File").filters(&filters).modal(true).build().open(Some(&self.window), gio::Cancellable::NONE, move |r| {
            if let (Some(g), Ok(f)) = (w.upgrade(), r)
                && let Some(p) = f.path()
            {
                g.open_eml(&p);
            }
        });
    }

    /// File → Save Attachments…: every attachment of the message, into a folder.
    pub(super) fn save_all_attachments(self: &Rc<Self>) {
        let Some(row) = self.list.selected() else { return };
        let Some(raw) = self.message_bytes(row.id, false) else { return };
        let items = thurn_core::attachments::list(&raw);
        if items.is_empty() {
            return self.set_status("this message has no attachments", false);
        }
        if items.iter().any(|a| a.on_server) {
            self.message_bytes(row.id, true);
            return;
        }
        let g = self.clone();
        glib::spawn_future_local(async move {
            let dialog = gtk::FileDialog::builder().title("Save Attachments Into").modal(true).build();
            let Ok(dir) = dialog.select_folder_future(Some(&g.window)).await else { return };
            let Some(dir) = dir.path() else { return };
            let selection = format!("all {} attachments from this message", items.len());
            let Some(raw) = g.confirm_attachment_access(raw, g.window.upcast_ref(), &selection, "Save").await else { return };
            let mut saved = 0;
            for a in &items {
                match thurn_core::attachments::save(&raw, a.index, &dir) {
                    Ok(_) => saved += 1,
                    Err(e) => return g.set_status(&format!("{}: {e}", a.name), true),
                }
            }
            g.set_status(&format!("saved {saved} attachment{} in {}", if saved == 1 { "" } else { "s" }, dir.display()), false);
        });
    }

    pub(super) fn export_pdf(self: &Rc<Self>) {
        let Some(row) = self.list.selected() else { return };
        let name = format!("{}.pdf", row.subject.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).collect::<String>().trim());
        let w = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Export as PDF").initial_name(&name).modal(true).build().save(Some(&self.window), gio::Cancellable::NONE, move |r| {
            if let (Some(g), Ok(f)) = (w.upgrade(), r)
                && let Some(p) = f.path()
            {
                g.print(Some(p));
            }
        });
    }

    /// Folder → New Saved Search…: a search (the one typed, to start) and a name.
    pub(super) fn new_saved_search(self: &Rc<Self>) {
        let typed = self.search.text().trim().to_string();
        let w = Rc::downgrade(self);
        crate::dialogs::ask_text(self.window.upcast_ref(), "New Saved Search", "Search (from: subject: is:unread …):", &typed, "Next", move |q| {
            let Some(g) = w.upgrade() else { return };
            if q.trim().is_empty() {
                return;
            }
            let w2 = Rc::downgrade(&g);
            crate::dialogs::ask_text(g.window.upcast_ref(), "New Saved Search", &format!("A name for “{q}”:"), "", "Save", move |name| {
                let Some(g) = w2.upgrade() else { return };
                match thurn_core::accounts::add_search(&g.paths.config_file, &name, &q) {
                    Ok(c) => {
                        g.apply_settings(c, false);
                        g.set_status(&format!("saved the search “{name}”"), false);
                    }
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                }
            });
        });
    }

    /// Folder → Rebuild Search Index: the folder's messages read again.
    pub(super) fn reindex_folder(self: &Rc<Self>) {
        let Some(f) = self.command_folder() else { return self.set_status("choose a folder first", false) };
        self.set_status(&format!("rebuilding the search index of {}…", f.name), false);
        let (paths, fid, name) = (self.paths.clone(), f.id, f.name.clone());
        let w = Rc::downgrade(self);
        crate::jobs::run("reindex", move ||
            store::Store::open(&paths).and_then(|s| s.reindex_folder(fid)).map_err(|e| format!("{e:#}")),
            move |r| if let Some(g) = w.upgrade() {
                match r {
                    Ok(n) => g.set_status(&format!("{name}: {n} messages indexed again"), false),
                    Err(e) => g.set_status(&e, true),
                }
            });
    }

    /// Open a disabled sender rule in Settings for review.
    pub(crate) fn rule_from_message(self: &Rc<Self>, row: &store::Row) {
        // The indexed address is available before the message body is downloaded.
        let from = if row.id < 0 {
            self.files.borrow().get(&row.id)
                .and_then(|raw| mail_parser::MessageParser::default().parse_headers(raw.as_slice()))
                .and_then(|m| m.from()?.first()?.address().map(str::to_owned))
        } else {
            self.store.sender_addr(row.id).ok().flatten()
        };
        let mut rule = thurn_core::config::Rule {
            account: self.account_of(row.folder_id).filter(|a| self.cfg().accounts.iter().any(|x| x.name == *a)),
            ..Default::default()
        };
        if let Some(addr) = from.filter(|a| !a.is_empty() && !a.contains('"')) {
            rule.name = format!("From {addr}");
            rule.when = format!(r#"from-address:"{addr}""#);
        } else {
            rule.name = "New rule".into();
            let subject = row.subject.replace('"', "");
            if !subject.is_empty() { rule.when = format!(r#"subject:"{subject}""#); }
        }
        settings::Settings::open_rules(self, Some(rule));
    }

    pub(super) fn apply_rules(self: &Rc<Self>, ids: Vec<i64>, what: &str) {
        if ids.is_empty() {
            return;
        }
        self.set_status(&format!("Running rules on {what}…"), false);
        let paths = self.paths.clone();
        // Limit the result queue as well as the inputs, even if every rule matches.
        let w = Rc::downgrade(self);
        let finished = w.clone();
        let count = Rc::new(std::cell::Cell::new(0usize));
        let n = count.clone();
        crate::jobs::run_streaming("rules", 2, move |tx| {
            let result = (|| -> anyhow::Result<()> {
                let cfg = thurn_core::config::Config::load(&paths.config_file)?;
                let store = store::Store::open_reader(&paths)?;
                let folders: std::collections::HashMap<_, _> = store.folders()?.into_iter().map(|f| (f.id, f.account)).collect();
                let mut by = std::collections::BTreeMap::new();
                for batch in ids.chunks(crate::bulk::BATCH) {
                    for (&id, meta) in batch.iter().zip(store.selection_meta(batch, None)?) {
                        if let Some(name) = folders.get(&meta.folder) {
                            by.entry(name).or_insert_with(Vec::new).push(id);
                        }
                    }
                }
                drop(ids);
                for (name, ids) in by {
                    let Some(acct) = cfg.accounts.iter().find(|a| a.name == *name) else { continue };
                    thurn_core::send::block_on(thurn_core::rules::run_batches(&cfg, acct, &paths, ids, |lines| {
                        let mut lines = lines.into_iter().map(|line| format!("{}: {line}", acct.label()));
                        while lines.len() > 0 {
                            let batch = lines.by_ref().take(crate::bulk::BATCH).collect();
                            anyhow::ensure!(tx.send_blocking(batch).is_ok(), "Activity window closed");
                        }
                        Ok(())
                    }))?;
                }
                Ok(())
            })();
            result.map_err(|e| format!("{e:#}"))
        }, move |lines: Vec<String>| {
            let Some(g) = w.upgrade() else { return false };
            count.set(count.get() + lines.len());
            for line in lines { g.record_activity(&format!("rule {line}"), false); }
            true
        }, move |result| {
            let Some(g) = finished.upgrade() else { return };
            let n = n.get();
            match result {
                Ok(()) if n == 0 => g.set_status("No rule matched", false),
                Ok(()) => g.set_status(&format!("Rules ran {n} actions. See Activity for details."), false),
                Err(e) => g.set_status(&e, true),
            }
            g.reload_rows();
        });
    }
}

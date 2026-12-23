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
        self.save_attachments_for(self.window.upcast_ref(), row.id);
    }

    pub(crate) fn save_attachments_for(self: &Rc<Self>, parent: &gtk::Window, id: i64) {
        let parent = parent.clone();
        let Some(raw) = self.message_bytes(id, false) else { return };
        let items = thurn_store::attachments::list(&raw);
        if items.is_empty() {
            return self.set_status("this message has no attachments", false);
        }
        if items.iter().any(|a| a.on_server) {
            self.message_bytes(id, true);
            return;
        }
        let g = self.clone();
        glib::spawn_future_local(async move {
            let dialog = gtk::FileDialog::builder().title("Save Attachments Into").modal(true).build();
            let Ok(dir) = dialog.select_folder_future(Some(&parent)).await else { return };
            let Some(dir) = dir.path() else { return };
            let selection = format!("all {} attachments from this message", items.len());
            let Some(raw) = g.confirm_attachment_access(raw, &parent, &selection, "Save").await else { return };
            let mut saved = 0;
            for a in &items {
                match thurn_store::attachments::save(&raw, a.index, &dir) {
                    Ok(_) => saved += 1,
                    Err(e) => return g.set_status(&format!("{}: {e}", a.name), true),
                }
            }
            g.set_status(&format!("saved {saved} attachment{} in {}", if saved == 1 { "" } else { "s" }, dir.display()), false);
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
        let mut rule = thurn_app::config::Rule {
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
}

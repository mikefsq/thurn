use super::*;

impl Gui {
    pub(super) fn apply_folders(&self, folders: Vec<Folder>) {
        let cfg = self.cfg();
        let previous = self.set_folders(folders);
        let folders = self.folder_state.list.borrow().clone();
        self.list.set_mailboxes(folders.iter().map(|f| (f.id, list::Mailbox {
            name: self.short_mailbox(f),
            account: cfg.account_label(&f.account).to_owned(),
            color: cfg.account_color(&f.account),
        })).collect());
        *self.list.sent_folders.borrow_mut() =
            folders.iter().filter(|f| matches!(f.special.as_deref(), Some("sent" | "drafts"))).map(|f| f.id).collect();
        self.rebuild_sidebar();
        if self.rows.context.borrow().is_none() || previous != self.view_folders() {
            self.reload_rows();
        }
        self.plan_folder_warmup();
    }

    pub(super) fn collapsed_folders(&self) -> HashSet<Vec<String>> {
        let mut collapsed = self.folders.collapsed();
        // The first sync can deliver the inbox before any other roles exist.
        if !self.folders.has_children(&INBOX.key()) && self.folder_state.collapsed.borrow().contains(&INBOX.key()) {
            collapsed.insert(INBOX.key());
        }
        let key = flagged::key(None);
        if !self.folders.has_children(&key) && self.folder_state.collapsed.borrow().contains(&key) {
            collapsed.insert(key);
        }
        collapsed
    }

    pub(super) fn rebuild_sidebar(&self) {
        let cfg = self.cfg();
        let nodes = self.sidebar();
        // Restore expansion from the currently displayed tree.
        let now_collapsed = self.collapsed_folders();
        if !now_collapsed.is_empty() || self.folders.selected().is_some() {
            *self.folder_state.collapsed.borrow_mut() = now_collapsed;
        }
        let select = match self.view_node(&nodes) {
            Some(scope) => self.folders.selected().map(|n| n.key).filter(|key| nodes.iter().any(|n| n.key == *key))
                .unwrap_or(scope),
            None => INBOX.key(),
        };
        self.folder_state.restoring.set(true);
        self.folders.set(nodes, &self.folder_state.collapsed.borrow(), Some(&select));
        self.folder_state.restoring.set(false);
        let unread = self.folders.inbox_unread();
        #[cfg(unix)]
        self.badge.update(cfg.view.unread_badge, unread);
        self.window.set_title(Some(&if unread > 0 { format!("thurn — {unread} unread") } else { "thurn".to_string() }));
    }

    /// Only activating a notification navigates. Use the message's current
    /// folder in case a rule moved it after the notification was sent.
    pub(crate) fn show_message(&self, id: i64) {
        self.window.present();
        let fid = match self.message_folder(id) {
            Ok(folder) => folder,
            Err(msg) => return self.set_status(msg, false),
        };
        // Apply the sidebar selection and clear any filters as one navigation.
        self.folder_state.restoring.set(true);
        if !self.folders.select_folder(fid) {
            self.folder_state.restoring.set(false);
            return self.set_status("This mailbox is no longer available.", false);
        }
        self.search.set_text("");
        for (toggle, _) in &self.toggles {
            toggle.set_active(false);
        }
        self.folder_state.restoring.set(false);
        self.view.set(View::Folder(fid));
        if self.rows.load.borrow().is_none()
            && self.rows.context.borrow().as_ref().is_some_and(|(view, q)| *view == self.view.get() && q.is_empty())
            && self.list.contains_id(id)
        {
            self.list.go_to(id);
            return;
        }
        self.load_rows(&[], Some(id));
    }
}

impl Gui {
    pub(super) fn short_mailbox(&self, f: &Folder) -> String {
        let label = self.account_label(&f.account);
        if f.special.as_deref() == Some("inbox") { label } else { format!("{label}/{}", f.name) }
    }
}

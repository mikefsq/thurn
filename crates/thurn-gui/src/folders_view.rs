use super::*;

pub(super) struct FolderState {
    pub(super) list: RefCell<Vec<Folder>>,
    pub(super) dirty: Cell<bool>,
    pub(super) loading: Cell<bool>,
    pub(super) last_load: Cell<Instant>,
    pub(super) restoring: Cell<bool>,
    pub(super) collapsed: RefCell<HashSet<Vec<String>>>,
}

impl Default for FolderState {
    fn default() -> Self {
        Self {
            list: Default::default(), dirty: Default::default(),
            loading: Default::default(), last_load: Cell::new(Instant::now()),
            restoring: Default::default(), collapsed: Default::default(),
        }
    }
}

impl Gui {
    pub(super) fn account_of(&self, fid: i64) -> Option<String> {
        self.folder_state.list.borrow().iter().find(|f| f.id == fid).map(|f| f.account.clone())
    }

    pub(super) fn view_folders(&self) -> Vec<i64> {
        match self.view.get() {
            View::AllInboxes => self.folder_state.list.borrow().iter().filter(|f| f.special.as_deref() == Some("inbox") && self.cfg().mailbox_names().any(|a| a == f.account)).map(|f| f.id).collect(),
            View::Folder(id) => vec![id],
        }
    }
}

impl Gui {
    pub(super) fn reload_folders(&self) {
        if self.folder_state.loading.replace(true) {
            self.folder_state.dirty.set(true);
            return;
        }
        let paths = self.paths.clone();
        let weak = self.weak.clone();
        self.folder_state.last_load.set(Instant::now());
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || Store::open_reader(&paths).and_then(|store| store.folders())).await;
            let Some(gui) = weak.upgrade() else { return };
            gui.folder_state.loading.set(false);
            if gui.folder_state.dirty.get() { dispatch::wake(); }
            match result {
                Ok(Ok(folders)) => {
                    gui.apply_folders(folders);
                    gui.notify_new_mail();
                }
                Ok(Err(e)) => gui.set_status(&format!("Folders: {e:#}"), true),
                Err(_) => gui.set_status("Folder loader stopped", true),
            }
        });
    }

    pub(super) fn apply_folders(&self, mut folders: Vec<Folder>) {
        let cfg = self.cfg();
        let enabled: std::collections::HashSet<_> = cfg.mailbox_names().collect();
        folders.retain(|f| enabled.contains(f.account.as_str()));
        let previous = self.view_folders();
        *self.list.mailboxes.borrow_mut() =
            folders.iter().map(|f| (f.id, (self.short_mailbox(f), self.cfg().account_color(&f.account)))).collect();
        *self.list.sent_folders.borrow_mut() =
            folders.iter().filter(|f| matches!(f.special.as_deref(), Some("sent" | "drafts"))).map(|f| f.id).collect();
        *self.folder_state.list.borrow_mut() = folders;
        let nodes = thurn_core::folder_tree::build(&self.cfg(), &self.folder_state.list.borrow());
        // Restore expansion from the currently displayed tree.
        let now_collapsed = self.folders.collapsed();
        if !now_collapsed.is_empty() || self.folders.selected().is_some() {
            *self.folder_state.collapsed.borrow_mut() = now_collapsed;
        }
        let select = self.folders.selected().map(|n| n.key).filter(|key| nodes.iter().any(|n| n.key == *key)).or_else(|| {
            match self.view.get() {
                View::AllInboxes => Some(vec![]),
                View::Folder(id) => nodes.iter().find(|n| n.folder == Some(id)).map(|n| n.key.clone()),
            }
        });
        let select = select.unwrap_or_else(|| { self.view.set(View::AllInboxes); vec![] });
        self.folder_state.restoring.set(true);
        self.folders.set(nodes, &self.folder_state.collapsed.borrow(), Some(&select));
        self.folder_state.restoring.set(false);
        if self.rows.context.borrow().is_none() || previous != self.view_folders() {
            self.reload_rows();
        }
        self.plan_folder_warmup();
        let unread = self.folders.inbox_unread();
        #[cfg(unix)]
        self.badge.update(cfg.view.unread_badge, unread);
        self.window.set_title(Some(&if unread > 0 { format!("thurn — {unread} unread") } else { "thurn".to_string() }));
    }

    pub(super) fn notify_new_mail(&self) {
        if !self.cfg().view.notify || self.notification_pending.replace(true) { return; }
        let weak = self.weak.clone();
        glib::timeout_add_local_once(std::time::Duration::from_secs(3), move || {
            if let Some(gui) = weak.upgrade() {
                gui.notification_pending.set(false);
                gui.send_mail_notification();
            }
        });
    }

    pub(super) fn send_mail_notification(&self) {
        let upto = self.notified_upto.get();
        let Ok(max) = self.store.max_message_id() else { return };
        if max <= upto { return; }
        let since = jiff::Timestamp::now().as_second() - 86_400;
        let Ok(new) = self.store.new_inbox_mail(upto, max, since, self.launched, &self.synced_inboxes) else { return };
        self.notified_upto.set(max);
        let Some((id, sender, subject)) = new.first() else { return };
        let Some(app) = self.window.application() else { return };
        let (title, body) = if new.len() == 1 {
            (format!("New mail from {sender}"), subject.to_string())
        } else {
            let count = if new.len() == 51 { "More than 50".into() } else { new.len().to_string() };
            let names: Vec<&str> = new.iter().take(4).map(|(_, s, _)| s.as_str()).collect();
            (format!("{count} new messages"), format!("From {}{}", names.join(", "), if new.len() > 4 { ", …" } else { "" }))
        };
        notify(&app, &format!("mail-{id}"), &title, &body, Some(*id));
    }

    /// Only activating a notification navigates. Use the message's current
    /// folder in case a rule moved it after the notification was sent.
    pub(crate) fn show_message(&self, id: i64) {
        self.window.present();
        let Ok(Some(fid)) = self.store.folder_of(id) else {
            return self.set_status("This message is no longer available.", false);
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
    pub(super) fn account_label(&self, key: &str) -> String {
        self.cfg().account_label(key).to_owned()
    }

    pub(super) fn short_mailbox(&self, f: &Folder) -> String {
        let label = self.account_label(&f.account);
        if f.special.as_deref() == Some("inbox") { label } else { format!("{label}/{}", f.name) }
    }
}

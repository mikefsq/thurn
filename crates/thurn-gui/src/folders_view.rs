use super::*;

pub(super) struct FolderState {
    pub(super) flag_counts: Cell<[i64; store::FlagColor::ALL.len()]>,
    pub(super) vips: RefCell<Vec<store::Vip>>,
    pub(super) vip_generation: Cell<u64>,
    pub(super) vip_pending: RefCell<Vec<i64>>,
    pub(super) list: RefCell<Vec<Folder>>,
    pub(super) dirty: Cell<bool>,
    pub(super) loading: Cell<bool>,
    pub(super) last_load: Cell<Instant>,
    pub(super) restoring: Cell<bool>,
    pub(super) excluded: RefCell<HashSet<String>>,
    pub(super) collapsed: RefCell<HashSet<Vec<String>>>,
}

impl Default for FolderState {
    fn default() -> Self {
        Self {
            flag_counts: Default::default(),
            vips: Default::default(), vip_generation: Default::default(), vip_pending: Default::default(),
            list: Default::default(), dirty: Default::default(),
            loading: Default::default(), last_load: Cell::new(Instant::now()),
            restoring: Default::default(), collapsed: Default::default(),
            excluded: Default::default(),
        }
    }
}

impl Gui {
    pub(super) fn account_of(&self, fid: i64) -> Option<String> {
        self.folder_state.list.borrow().iter().find(|f| f.id == fid).map(|f| f.account.clone())
    }

    pub(super) fn view_folders(&self) -> Vec<i64> {
        match self.view.get() {
            View::Unified(u) => {
                let excluded = self.folder_state.excluded.borrow();
                let cfg = self.cfg();
                self.folder_state.list.borrow().iter().filter(|f| u.includes(f, &excluded)
                    && cfg.mailbox_names().any(|a| a == f.account)).map(|f| f.id).collect()
            }
            View::Folder(id) => vec![id],
            View::Flagged(_) => flagged::folders(&self.folder_state.list.borrow(), &self.cfg()),
            View::Vip(_) => vip::folders(&self.folder_state.list.borrow(), &self.cfg()),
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
        let cfg = self.cfg();
        self.folder_state.last_load.set(Instant::now());
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || Store::open_reader(&paths).and_then(|store| {
                let folders = store.folders()?;
                let vips = store.vips(&vip::folders(&folders, &cfg))?;
                let counts = store.flag_counts(&flagged::folders(&folders, &cfg))?;
                Ok((folders, vips, counts))
            })).await;
            let Some(gui) = weak.upgrade() else { return };
            gui.folder_state.loading.set(false);
            if gui.folder_state.dirty.get() { dispatch::wake(); }
            match result {
                Ok(Ok((folders, vips, counts))) => {
                    gui.folder_state.flag_counts.set(counts);
                    gui.folder_state.vips.replace(vips);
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
        self.list.set_mailboxes(folders.iter().map(|f| (f.id, list::Mailbox {
            name: self.short_mailbox(f),
            account: cfg.account_label(&f.account).to_owned(),
            color: gdk::RGBA::parse(cfg.account_color(&f.account)).ok(),
        })).collect());
        *self.list.sent_folders.borrow_mut() =
            folders.iter().filter(|f| matches!(f.special.as_deref(), Some("sent" | "drafts"))).map(|f| f.id).collect();
        *self.folder_state.list.borrow_mut() = folders;
        {
            let mut excluded = self.folder_state.excluded.borrow_mut();
            excluded.retain(|key| enabled.contains(key.as_str()));
            if excluded.len() == enabled.len() { excluded.clear(); }
        }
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
        let mut nodes = unified::build(&cfg, &self.folder_state.list.borrow(), &self.folder_state.excluded.borrow());
        searches::tree::append(&mut nodes, &cfg);
        vip::append(&mut nodes, &self.folder_state.vips.borrow());
        flagged::append(&mut nodes, self.folder_state.flag_counts.get(), self.view.get());
        // Restore expansion from the currently displayed tree.
        let now_collapsed = self.collapsed_folders();
        if !now_collapsed.is_empty() || self.folders.selected().is_some() {
            *self.folder_state.collapsed.borrow_mut() = now_collapsed;
        }
        // A selected search can outlive the mailbox it was filtering.
        let scope = match self.view.get() {
            View::Unified(u) => nodes.iter().find(|n| Unified::from_node(n) == Some(u)),
            view @ View::Flagged(_) => nodes.iter().find(|n| flagged::node(&n.key) == Some(view)),
            View::Vip(id) => nodes.iter().find(|n| vip::node(&n.key) == Some(id)),
            View::Folder(id) => nodes.iter().find(|n| n.folder == Some(id)),
        };
        let select = if let Some(scope) = scope {
            self.folders.selected().map(|n| n.key).filter(|key| nodes.iter().any(|n| n.key == *key))
                .unwrap_or_else(|| scope.key.clone())
        } else {
            self.view.set(View::Unified(INBOX));
            INBOX.key()
        };
        self.folder_state.restoring.set(true);
        self.folders.set(nodes, &self.folder_state.collapsed.borrow(), Some(&select));
        self.folder_state.restoring.set(false);
        let unread = self.folders.inbox_unread();
        #[cfg(unix)]
        self.badge.update(cfg.view.unread_badge, unread);
        self.window.set_title(Some(&if unread > 0 { format!("thurn — {unread} unread") } else { "thurn".to_string() }));
    }

    pub(super) fn notify_new_mail(&self) {
        if !self.cfg().view.notify { return; }
        if self.notification_pending.replace(true) { return; }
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
        let cfg = self.cfg();
        if !cfg.view.notify || !cfg.view.vip_only {
            self.folder_state.vip_pending.borrow_mut().clear();
        }
        if !cfg.view.notify { self.notified_upto.set(max); return; }
        if cfg.view.vip_only {
            let pending = self.folder_state.vip_pending.borrow().clone();
            if max <= upto && pending.is_empty() { return; }
            self.notification_pending.set(true);
            let (weak, paths) = (self.weak.clone(), self.paths.clone());
            let (launched, synced) = (self.launched, self.synced_inboxes.clone());
            let generation = self.folder_state.vip_generation.get();
            let strict = cfg.view.vip_verified;
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    thurn_core::checks::vip_alerts(&Store::open_reader(&paths)?, &cfg, upto.saturating_add(1)..=max, launched, &synced, &pending)
                }).await;
                let Some(g) = weak.upgrade() else { return };
                g.notification_pending.set(false);
                let Ok(Ok(alerts)) = result else { return };
                if generation != g.folder_state.vip_generation.get() {
                    g.notify_new_mail();
                    return;
                }
                g.notified_upto.set(max.max(g.notified_upto.get()));
                let current = g.cfg();
                if !current.view.notify || !current.view.vip_only || current.view.vip_verified != strict { return; }
                g.folder_state.vip_pending.replace(alerts.pending);
                g.show_mail_alert(&alerts.messages);
                if g.store.max_message_id().is_ok_and(|now| now > max) { g.notify_new_mail(); }
            });
            return;
        }
        if max <= upto { return; }
        let since = jiff::Timestamp::now().as_second() - 86_400;
        let Ok(new) = self.store.new_inbox_mail(upto, max, since, self.launched, &self.synced_inboxes) else { return };
        self.notified_upto.set(max);
        self.show_mail_alert(&new);
    }

    fn show_mail_alert(&self, new: &[(i64, String, String)]) {
        let cfg = self.cfg();
        let Some((id, _, _)) = new.first() else { return };
        let Some(app) = self.window.application() else { return };
        let (title, body) = mail_alert(new, cfg.view.private_notifications);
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

fn mail_alert(new: &[(i64, String, String)], private: bool) -> (String, String) {
    if let [(_, sender, subject)] = new {
        return if private { ("New mail".into(), String::new()) }
            else { (format!("New mail from {sender}"), subject.clone()) };
    }
    let count = if new.len() == 51 { "More than 50".into() } else { new.len().to_string() };
    let body = if private { String::new() } else {
        let names: Vec<_> = new.iter().take(4).map(|(_, s, _)| s.as_str()).collect();
        format!("From {}{}", names.join(", "), if new.len() > 4 { ", …" } else { "" })
    };
    (format!("{count} new messages"), body)
}

#[test]
fn private_mail_notifications_hide_details_including_digests() {
    let batch = vec![(1, "Sender".to_owned(), "Subject".to_owned()); 51];
    assert_eq!(mail_alert(&batch[..1], false), ("New mail from Sender".into(), "Subject".into()));
    assert_eq!(mail_alert(&batch[..1], true), ("New mail".into(), String::new()));
    assert_eq!(mail_alert(&batch[..2], true), ("2 new messages".into(), String::new()));
    assert_eq!(mail_alert(&batch, true), ("More than 50 new messages".into(), String::new()));
}

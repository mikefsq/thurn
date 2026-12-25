//! Folder list, unread counts and new-mail alerts.
use super::{INBOX, Unified, View, flagged, searches, unified, vip};
use crate::{App, folder_tree::Node, jobs, runtime, store::{self, Folder, Store}};
use std::{cell::{Cell, RefCell}, collections::HashSet, time::{Duration, Instant}};

pub struct FolderState {
    pub flag_counts: Cell<[i64; store::FlagColor::ALL.len()]>,
    pub vips: RefCell<Vec<store::Vip>>,
    pub vip_generation: Cell<u64>,
    pub(crate) vip_pending: RefCell<Vec<i64>>,
    pub list: RefCell<Vec<Folder>>,
    pub dirty: Cell<bool>,
    pub loading: Cell<bool>,
    pub(crate) last_load: Cell<Instant>,
    pub restoring: Cell<bool>,
    pub excluded: RefCell<HashSet<String>>,
    pub collapsed: RefCell<HashSet<Vec<String>>>,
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

impl App {
    pub fn account_of(&self, fid: i64) -> Option<String> {
        self.folder_state.list.borrow().iter().find(|f| f.id == fid).map(|f| f.account.clone())
    }

    pub fn view_folders(&self) -> Vec<i64> {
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

    pub fn reload_folders(&self) {
        if self.folder_state.loading.replace(true) {
            self.folder_state.dirty.set(true);
            return;
        }
        let paths = self.paths.clone();
        let weak = self.weak.clone();
        let cfg = self.cfg();
        self.folder_state.last_load.set(Instant::now());
        runtime::spawn(async move {
            let result = jobs::work("mail", move || Store::open_reader(&paths).and_then(|store| {
                let folders = store.folders()?;
                let vips = store.vips(&vip::folders(&folders, &cfg))?;
                let counts = store.flag_counts(&flagged::folders(&folders, &cfg))?;
                Ok((folders, vips, counts))
            })).await;
            let Some(app) = weak.upgrade() else { return };
            app.folder_state.loading.set(false);
            if app.folder_state.dirty.get() { runtime::wake(); }
            match result {
                Ok(Ok((folders, vips, counts))) => {
                    app.folder_state.flag_counts.set(counts);
                    app.folder_state.vips.replace(vips);
                    app.ui(|ui| ui.folders_loaded(folders));
                    app.notify_new_mail();
                }
                Ok(Err(e)) => app.set_status(&format!("Folders: {e:#}"), true),
                Err(_) => app.set_status("Folder loader stopped", true),
            }
        });
    }

    pub(crate) fn notify_new_mail(&self) {
        if !self.cfg().view.notify { return; }
        if self.notification_pending.replace(true) { return; }
        let weak = self.weak.clone();
        runtime::spawn(async move {
            runtime::sleep(Duration::from_secs(3)).await;
            if let Some(app) = weak.upgrade() {
                app.notification_pending.set(false);
                app.send_mail_notification();
            }
        });
    }

    pub(crate) fn send_mail_notification(&self) {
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
            runtime::spawn(async move {
                let result = jobs::work("mail", move || {
                    crate::checks::vip_alerts(&Store::open_reader(&paths)?, &cfg, upto.saturating_add(1)..=max, launched, &synced, &pending)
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

    pub(crate) fn show_mail_alert(&self, new: &[(i64, String, String)]) {
        let cfg = self.cfg();
        let Some((id, _, _)) = new.first() else { return };
        let (title, body) = mail_alert(new, cfg.view.private_notifications);
        self.ui(|ui| ui.mail_alert(*id, &title, &body));
    }

    pub fn account_label(&self, key: &str) -> String {
        self.cfg().account_label(key).to_owned()
    }

    /// Keep folders of enabled accounts. Return folders shown before.
    pub fn set_folders(&self, mut folders: Vec<Folder>) -> Vec<i64> {
        let cfg = self.cfg();
        let enabled: HashSet<_> = cfg.mailbox_names().collect();
        folders.retain(|f| enabled.contains(f.account.as_str()));
        let previous = self.view_folders();
        *self.folder_state.list.borrow_mut() = folders;
        let mut excluded = self.folder_state.excluded.borrow_mut();
        excluded.retain(|key| enabled.contains(key.as_str()));
        if excluded.len() == enabled.len() { excluded.clear(); }
        previous
    }

    pub fn sidebar(&self) -> Vec<Node> {
        let cfg = self.cfg();
        let mut nodes = unified::build(&cfg, &self.folder_state.list.borrow(), &self.folder_state.excluded.borrow());
        searches::append(&mut nodes, &cfg);
        vip::append(&mut nodes, &self.folder_state.vips.borrow());
        flagged::append(&mut nodes, self.folder_state.flag_counts.get(), self.view.get());
        nodes
    }

    /// Sidebar node behind the current view. Missing node fall back to All Inboxes.
    /// A selected search can outlive the mailbox it was filtering.
    pub fn view_node(&self, nodes: &[Node]) -> Option<Vec<String>> {
        let scope = match self.view.get() {
            View::Unified(u) => nodes.iter().find(|n| Unified::from_node(n) == Some(u)),
            view @ View::Flagged(_) => nodes.iter().find(|n| flagged::node(&n.key) == Some(view)),
            View::Vip(id) => nodes.iter().find(|n| vip::node(&n.key) == Some(id)),
            View::Folder(id) => nodes.iter().find(|n| n.folder == Some(id)),
        };
        if scope.is_none() { self.view.set(View::Unified(INBOX)); }
        scope.map(|n| n.key.clone())
    }
}

pub fn mail_alert(new: &[(i64, String, String)], private: bool) -> (String, String) {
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

/// Freedesktop notification servers (KDE, XFCE, dunst, mako) read the body as markup, so a
/// subject such as `<a href=…>` would become a clickable link. Other backends show plain text,
/// where escaping would show `&lt;`. Replace the markup characters with look-alikes everywhere,
/// and drop control, bidi and zero-width characters that reorder or hide text.
pub fn notification_text(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '<' => Some('\u{2039}'),
            '>' => Some('\u{203a}'),
            '&' => Some('\u{ff06}'),
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' => None,
            c if c.is_control() => Some(' '),
            c => Some(c),
        })
        .collect()
}

#[test]
fn notification_text_cannot_form_markup() {
    let s = notification_text("<a href=\"https://x\">Q&A</a>\u{202e}fdp.exe\r\nnext\u{200b}");
    assert_eq!(s, "\u{2039}a href=\"https://x\"\u{203a}Q\u{ff06}A\u{2039}/a\u{203a}fdp.exe  next");
    assert!(!s.contains(['<', '>', '&', '\u{202e}', '\r', '\n', '\u{200b}']));
}

impl App {
    pub fn mark_folder_read(&self, folder: Folder, refresh: impl FnOnce() + 'static) {
        let (weak, paths, cfg) = (self.weak.clone(), self.paths.clone(), self.cfg());
        self.set_status("Marking folder read…", false);
        runtime::spawn(async move {
            let name = folder.name.clone();
            let result = jobs::work("mail", move || {
                crate::actions::mark_folder_read(&Store::open(&paths)?, &paths, &cfg, &folder.account, &folder.name)
            }).await;
            let Some(app) = weak.upgrade() else { return };
            match result {
                Ok(Ok(n)) => {
                    app.set_status(&format!("{name}: {n} marked read"), false);
                    app.engine.sync_now();
                }
                Ok(Err(e)) => app.set_status(&format!("{e:#}"), true),
                Err(_) => app.set_status("Could not mark the folder read", true),
            }
            app.reload_folders();
            refresh();
        });
    }
}

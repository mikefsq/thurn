//! Flags, tags, moves and Undo. The list shows edits at once while the sync worker saves them.
use super::bulk;
use crate::{App, actions::Target, jobs, runtime, store::{self, Row, Store}, sync::Cmd};
use std::{collections::HashSet, time::{Duration, Instant}};

pub(crate) const UNDO_TIME: Duration = Duration::from_secs(20);

impl App {
    /// Toggle tag `n` on all rows as one group, so a mixed group gets it everywhere. None removes every tag.
    pub fn toggle_tag(&self, rows: Vec<Row>, n: Option<usize>) {
        if rows.is_empty() { return; }
        let tags = self.cfg().tags();
        let changes: Vec<(String, bool)> = match n {
            Some(i) => {
                let Some(t) = tags.get(i) else { return };
                let k = t.keyword();
                let on = !rows.iter().all(|r| r.keywords.split_whitespace().any(|x| x == k));
                vec![(k, on)]
            }
            None => tags.iter().map(|t| (t.keyword(), false)).collect(),
        };
        self.apply_tags(rows, &changes);
    }

    pub fn apply_tags(&self, rows: Vec<Row>, changes: &[(String, bool)]) {
        let has = |r: &Row, k: &str| r.keywords.split_whitespace().any(|x| x == k);
        for r in &rows {
            let Some(acct) = self.account_of(r.folder_id) else { continue };
            if let Ok(account) = self.cfg().account(&acct)
                && let Some(e) = changes.iter().filter(|(k, on)| *on && !has(r, k)).find_map(|(k, _)| account.validate_keyword(k).err()) {
                self.set_status(&e.to_string(), true);
                continue;
            }
            for (k, on) in changes {
                if has(r, k) != *on {
                    self.engine.send(&acct, Cmd::SetKeyword { id: r.id, keyword: k.clone(), on: *on });
                }
            }
            // Show flag edits immediately while the engine persists them.
            self.update_row(r.clone(), move |row| {
                let mut set: Vec<String> = row.keywords.split_whitespace().map(str::to_string).collect();
                for (k, on) in changes {
                    set.retain(|x| x != k);
                    if *on {
                        set.push(k.clone());
                    }
                }
                set.sort();
                row.keywords = set.join(" ");
            });
        }
        self.ui(|ui| ui.tags_changed());
    }

    /// Edit → Undo (Ctrl+Z): the last delete / archive / move, put back.
    /// A moved message is known again once its new folder has synced: ask
    /// for that, and move each back as soon as it's there.
    pub fn undo_last(&self) {
        let Some((moves, _)) = self.last_act.borrow_mut().take() else {
            return self.set_status("nothing to undo", false);
        };
        self.ui(|ui| ui.undo_changed(0));
        let n = moves.len();
        self.set_status(&format!("putting {n} message{} back…", if n == 1 { "" } else { "s" }), false);
        self.engine.sync_now();
        let weak = self.weak.clone();
        runtime::spawn(async move {
            let mut waiting = moves;
            for attempt in 1..=60 {
                runtime::sleep(Duration::from_millis(500)).await;
                let Some(g) = weak.upgrade() else { return };
                let mut retry = Vec::new();
                let mut pending = std::collections::VecDeque::from(waiting);
                while !pending.is_empty() {
                    let mut accounts = HashSet::new();
                    for m in pending.drain(..pending.len().min(bulk::BATCH)) {
                        let Ok(Some(fid)) = g.store.folder_named(&m.account, &m.to) else { continue };
                        let found = match &m.key {
                            UndoKey::Local(id) => g.store.folder_of(*id).map(|f| (f == Some(fid)).then_some(*id)),
                            UndoKey::Remote(mid) => g.store.find_in_folder(fid, mid),
                        };
                        match found {
                            Ok(Some(id)) => {
                                g.engine.send(&m.account, Cmd::Act { id, source: fid, target: Target::Folder(m.from) });
                                accounts.insert(m.account);
                            }
                            _ => retry.push(m),
                        }
                    }
                    if let Err(e) = g.wait_for_batch(accounts).await { return g.set_status(&e.to_string(), true); }
                    if !pending.is_empty() { runtime::sleep(Duration::from_millis(1)).await; }
                }
                if retry.is_empty() { return; }
                waiting = retry;
                if attempt % 6 == 0 { g.engine.sync_now(); }
            }
            if let Some(g) = weak.upgrade() {
                g.set_status(&format!("{} message(s) couldn't be found to put back", waiting.len()), true);
            }
        });
    }

    pub(crate) fn update_row(&self, mut row: Row, f: impl FnOnce(&mut Row)) {
        f(&mut row);
        self.ui(|ui| ui.row_changed(row));
    }

    pub fn act_rows(&self, rows: Vec<Row>, target: Target) {
        // Confirm permanent deletion in Trash.
        let in_trash = |r: &Row| self.store.folder_special(r.folder_id).ok().flatten().as_deref() == Some("trash");
        let forever = if target == Target::Trash { rows.iter().filter(|r| in_trash(r)).count() } else { 0 };
        if forever > 0 {
            let app = self.rc();
            let what = if forever == 1 { rows.iter().find(|r| in_trash(r)).map(|r| format!("“{}”", r.subject)).unwrap_or_default() } else { format!("{forever} messages") };
            let detail = if forever == 1 && rows.len() == 1 {
                "It's in Trash: it will be permanently deleted.".to_string()
            } else if forever == rows.len() {
                "These messages will be permanently deleted from Trash.".to_string()
            } else {
                format!("{forever} of them are already in Trash and will be permanently deleted. The others will move to Trash.")
            };
            self.ui(|ui| ui.confirm(&format!("Permanently delete {what}?"), &detail, "Delete Permanently", Box::new(move || app.act_on(rows, target))));
            return;
        }
        self.act_on(rows, target);
    }

    pub fn act_on(&self, rows: Vec<Row>, target: Target) {
        if rows.is_empty() {
            return;
        }
        if !self.can_move(&rows) { return; }
        if target == Target::Junk {
            return self.train_and_move(rows, true, Some(target));
        }
        self.finish_move(rows, target);
    }

    pub(crate) fn can_move(&self, rows: &[Row]) -> bool {
        if !self.network.online() && rows.iter().any(|r|
            self.account_of(r.folder_id).is_some_and(|name| self.is_mail_account(&name)))
        {
            self.set_status("Offline · Moving server mail requires a connection", false);
            return false;
        }
        true
    }

    pub(crate) fn training_failed(&self) {
        let warning = "Spam training failed. Your correction was saved and Thurn will retry.";
        self.record_activity(warning, true);
        self.set_status(warning, true);
    }

    pub fn train_and_move(&self, mut rows: Vec<Row>, spam: bool, target: Option<Target>) {
        rows.retain(|r| self.spam_pending.borrow_mut().insert(r.id));
        if rows.is_empty() { return; }
        let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
        if target.is_some() { self.ui(|ui| ui.hide_rows(&ids)); }
        let (weak, cfg, paths) = (self.weak.clone(), self.cfg(), self.paths.clone());
        runtime::spawn(async move {
            let result = jobs::work("mail", move || {
                let postponed = bulk::train_spam(&Store::open(&paths)?, &cfg, &paths, &rows, spam)?;
                anyhow::Ok((rows, postponed))
            }).await.unwrap_or_else(|_| Err(anyhow::anyhow!("Spam worker interrupted")));
            let Some(g) = weak.upgrade() else { return };
            for id in ids { g.spam_pending.borrow_mut().remove(&id); }
            match result {
                Err(e) => { if target.is_some() { g.ui(|ui| ui.refresh_rows()); } g.ui(|ui| ui.refresh_message()); g.set_status(&format!("Spam correction failed: {e:#}"), true); }
                Ok((rows, postponed)) => {
                    if let Some(target) = target {
                        if g.can_move(&rows) { g.finish_move(rows, target); }
                        else { g.ui(|ui| ui.refresh_rows()); }
                    }
                    if postponed { g.training_failed(); }
                }
            }
        });
    }

    pub(crate) fn finish_move(&self, rows: Vec<Row>, target: Target) {
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        self.ui(|ui| ui.close_messages(&ids));
        let undo = self.enqueue_moves(&rows, target);
        // Even a failed local action, a no-op or a stopped worker must end the
        // optimistic removal. Those paths need not write to the change log.
        let accounts = rows.iter().filter_map(|r| self.account_of(r.folder_id)).collect();
        let weak = self.weak.clone();
        runtime::spawn(async move {
            let Some(app) = weak.upgrade() else { return };
            let _ = app.wait_for_batch(accounts).await;
            app.ui(|ui| ui.moves_finished());
        });
        self.record_move_undo(undo);
        self.ui(|ui| ui.hide_rows(&ids));
    }

    pub(crate) fn record_move_undo(&self, undo: Vec<UndoMove>) {
        self.ui(|ui| {
            ui.undo_changed(undo.len());
            ui.wake_at(Instant::now() + UNDO_TIME);
        });
        *self.last_act.borrow_mut() = (!undo.is_empty()).then(|| (undo, Instant::now()));
    }

    pub(crate) fn enqueue_moves(&self, rows: &[Row], target: Target) -> Vec<UndoMove> {
        let cfg = self.cfg();
        let mut undo = vec![];
        let mut destinations = std::collections::HashMap::new();
        let folders = self.folder_state.list.borrow();
        for row in rows {
            let Some(f) = folders.iter().find(|f| f.id == row.folder_id) else { continue };
            let acct = &f.account;
            let local = cfg.local.iter().any(|l| &l.name == acct);
            let to = destinations.entry(row.folder_id).or_insert_with(|| {
                // The local worker creates special folders on first use.
                let special = |role, default: &str| self.store.special_folder(acct,role).ok().flatten()
                    .map(|(_,name)|name).or_else(||local.then(||default.to_owned()));
                match &target {
                    Target::Trash if f.special.as_deref() == Some("trash") => None,
                    Target::Trash => special("trash","Trash"),
                    Target::Junk => special("junk","Junk"),
                    Target::Archive => special("archive","Archive"),
                    Target::Folder(n) => Some(n.clone()),
                    Target::Delete => None,
                }
            });
            if let Some(to) = to && to != &f.name {
                let key = if local { Some(UndoKey::Local(row.id)) } else { row.message_id.clone().map(UndoKey::Remote) };
                if let Some(key) = key {
                    undo.push(UndoMove { account: acct.clone(), key, to: to.clone(), from: f.name.clone() });
                }
            }
            self.engine.send(acct, Cmd::Act { id: row.id, source: row.folder_id, target: target.clone() });
        }
        undo
    }

    pub fn set_flags(&self, rows: Vec<Row>, flag: u8, on: bool) {
        let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
        let mut receipts = Vec::new();
        for row in rows {
            if (row.flags & flag != 0) == on {
                continue;
            }
            let Some(acct) = self.account_of(row.folder_id) else {
                self.set_status("Could not change flags because the account is unavailable.", true);
                continue;
            };
            let (cmd, saved) = Cmd::save_flag(row.id, flag, on);
            self.engine.send(&acct, cmd);
            receipts.push((row.folder_id, saved));
            self.update_row(row, |r| if on { r.flags |= flag } else { r.flags &= !flag });
        }
        if flag == store::SEEN { self.ui(|ui| ui.read_state_set(&ids, !receipts.is_empty())); }
        if receipts.is_empty() { return; }
        self.pending_flags.set(self.pending_flags.get() + 1);
        let weak = self.weak.clone();
        runtime::spawn(async move {
            let mut failed = HashSet::new();
            for (folder, saved) in receipts {
                if !saved.await { failed.insert(folder); }
            }
            let Some(g) = weak.upgrade() else { return };
            g.pending_flags.set(g.pending_flags.get() - 1);
            g.ui(|ui| ui.flags_saved(&failed));
            if !failed.is_empty() {
                g.set_status("Some message flags could not be saved. The list has been refreshed.", true);
            }
        });
    }

    pub fn view_row_in_browser(&self, row: &Row) {
        let result = (|| -> anyhow::Result<()> {
            let raw = self.store.load_body(row.id)?.ok_or_else(|| anyhow::anyhow!("message not downloaded yet"))?;
            if crate::crypto::open_quiet(&raw).report.encrypted.is_some() {
                anyhow::bail!("Browser preview is unavailable for encrypted messages.");
            }
            let html = thurn_render::bodies(&raw).html.ok_or_else(|| anyhow::anyhow!("this message has no HTML version"))?;
            let page = thurn_render::browser::sanitize(&html, &row.subject, &thurn_render::inline_parts(&raw));
            let dir = self.paths.tmp();
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(format!("view-{}.html", crate::compose::random_hex(6)?));
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            std::io::Write::write_all(&mut o.open(&path)?, page.as_bytes())?;
            crate::attachments::open_path(&path)?;
            Ok(())
        })();
        match result {
            Ok(()) => self.set_status("Opened a local copy in your browser.", false),
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }

    /// Block or unblock. Some(address) means confirmation needed first.
    pub fn unblock_sender(&self, id: i64) -> Option<String> {
        match unblock_if_blocked(&self.store, id) {
            Ok(BlockAction::Confirm(addr)) => return Some(addr),
            Ok(BlockAction::Unblocked(addr)) => self.set_status(&format!("{addr} is no longer blocked"), false),
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
        None
    }

    pub fn block_sender(&self, row: Row, addr: &str, move_to_spam: bool) {
        match block_sender(&self.store, addr, row.id, move_to_spam) {
            Ok(Some((acct, junk))) => {
                if !self.network.online() && self.is_mail_account(&acct) {
                    return self.set_status(&format!("{addr} blocked. The message stayed in place because Thurn is offline."), true);
                }
                self.act_on(vec![row], Target::Folder(junk));
            }
            Ok(None) => self.set_status(&format!("{addr} blocked"), false),
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }

    /// New replies to a muted thread arrive read.
    pub fn toggle_mute(&self, row: &Row, thread: Vec<Row>) {
        let ids: Vec<String> = thread.iter().filter_map(|r| r.message_id.clone()).collect();
        let Some(mid) = row.message_id.clone() else { return };
        let on = match self.store.is_muted(&mid) {
            Ok(muted) => !muted,
            Err(e) => return self.set_status(&format!("Could not check thread: {e:#}"), true),
        };
        if let Err(e) = self.store.set_muted(&ids, on) {
            return self.set_status(&format!("{e:#}"), true);
        }
        self.set_status(if on { "thread muted: new replies arrive read" } else { "thread unmuted" }, false);
        if on { self.set_flags(thread, store::SEEN, true); }
    }

    pub fn is_mail_account(&self, name: &str) -> bool {
        self.cfg().mail_accounts().any(|a| a.name == name)
    }
}

/// Maildir moves preserve the row ID. Server moves can assign a new one.
#[derive(Clone)]
pub enum UndoKey { Local(i64), Remote(String) }

#[derive(Clone)]
pub struct UndoMove {
    account: String,
    key: UndoKey,
    to: String,
    from: String,
}

enum BlockAction {
    Confirm(String),
    Unblocked(String),
}

fn unblock_if_blocked(store: &Store, id: i64) -> anyhow::Result<BlockAction> {
    use anyhow::Context;
    let addr = store.sender_addr(id).context("Could not read the sender")?
        .filter(|a| !a.is_empty()).context("This message has no sender address.")?;
    if !store.is_blocked(&addr).context("Could not check the block list")? {
        return Ok(BlockAction::Confirm(addr));
    }
    store.set_blocked(&addr, false).with_context(|| format!("Could not unblock {addr}"))?;
    Ok(BlockAction::Unblocked(addr))
}

fn block_sender(store: &Store, addr: &str, id: i64, move_to_spam: bool) -> anyhow::Result<Option<(String, String)>> {
    use anyhow::Context;
    store.set_blocked(addr, true).with_context(|| format!("Could not block {addr}"))?;
    if !move_to_spam { return Ok(None); }
    let account = store.account_of(id)
        .with_context(|| format!("{addr} blocked. Could not find the account"))?
        .with_context(|| format!("{addr} blocked. The message is no longer available."))?;
    let (_, junk) = store.special_folder(&account, "junk")
        .with_context(|| format!("{addr} blocked. Could not find the Spam folder"))?
        .with_context(|| format!("{addr} blocked. The message stayed in place because there is no Spam folder."))?;
    Ok(Some((account, junk)))
}

#[test]
fn sender_action_reports_partial_and_failed_changes() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("thurn-block-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir)?;
    let paths = crate::Paths { data_dir: dir.clone(), config_file: dir.join("config.toml") };
    let store = Store::open(&paths)?;
    let folder = store.upsert_folder("test", "INBOX", None, Some("inbox"), true)?;
    let raw = b"From: sender@example.org\r\nSubject: Test\r\n\r\n";
    store.insert_headers(folder, &[store::parse_header(1, raw, None, raw.len() as u32, 0)])?;
    let id = store.max_message_id()?;
    let BlockAction::Confirm(addr) = unblock_if_blocked(&store, id)? else { panic!() };
    assert!(block_sender(&store, &addr, id, true).unwrap_err().to_string().contains("no Spam folder"));
    let reader = Store::open_reader(&paths)?;
    assert!(unblock_if_blocked(&reader, id).is_err());
    assert!(store.is_blocked(&addr)?);
    assert!(matches!(unblock_if_blocked(&store, id)?, BlockAction::Unblocked(_)));
    assert!(!store.is_blocked(&addr)?);
    drop((reader, store));
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

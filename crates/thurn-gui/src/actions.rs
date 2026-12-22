use super::*;

impl Gui {
    /// Toggle the selected tag as a group. Clear it only when all selected messages already carry
    /// it.
    pub(crate) fn toggle_tag(&self, n: Option<usize>) {
        if self.large_selection() {
            self.bulk_selected(bulk::Change::Tag(n), false);
            return;
        }
        let rows = self.list.selected_all();
        if rows.is_empty() {
            return;
        }
        let tags = self.cfg().tags();
        let has = |r: &Row, k: &str| r.keywords.split_whitespace().any(|x| x == k);
        let changes: Vec<(String, bool)> = match n {
            Some(i) => {
                let Some(t) = tags.get(i) else { return };
                let k = t.keyword();
                let on = !rows.iter().all(|r| has(r, &k));
                vec![(k, on)]
            }
            None => tags.iter().map(|t| (t.keyword(), false)).collect(),
        };
        self.apply_tags(rows, &changes);
    }

    pub(super) fn apply_tags(&self, rows: Vec<Row>, changes: &[(String, bool)]) {
        let tags = self.cfg().tags();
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
        if let Some(r) = self.list.selected() {
            let mine: Vec<String> = r.keywords.split_whitespace().map(str::to_string).collect();
            self.preview.set_tags(&tags.into_iter().filter(|t| mine.contains(&t.keyword())).map(|t| (t.name, t.color)).collect::<Vec<_>>());
        }
    }
}

impl Gui {
    /// Edit → Undo (Ctrl+Z): the last delete / archive / move, put back.
    /// A moved message is known again once its new folder has synced: ask
    /// for that, and move each back as soon as it's there.
    pub(crate) fn undo_last(self: &Rc<Self>) {
        let Some((moves, _)) = self.last_act.borrow_mut().take() else {
            return self.set_status("nothing to undo", false);
        };
        self.undo_act.set_visible(false);
        let n = moves.len();
        self.set_status(&format!("putting {n} message{} back…", if n == 1 { "" } else { "s" }), false);
        self.engine.sync_now();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let mut waiting = moves;
            for attempt in 1..=60 {
                glib::timeout_future(Duration::from_millis(500)).await;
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
                                g.engine.send(&m.account, Cmd::Act { id, source: fid, target: thurn_core::actions::Target::Folder(m.from) });
                                accounts.insert(m.account);
                            }
                            _ => retry.push(m),
                        }
                    }
                    if let Err(e) = g.wait_for_batch(accounts).await { return g.set_status(&e.to_string(), true); }
                    if !pending.is_empty() { glib::timeout_future(Duration::from_millis(1)).await; }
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

    pub(super) fn update_row(&self, mut row: Row, f: impl FnOnce(&mut Row)) {
        f(&mut row);
        self.list.update(row);
    }
}

impl Gui {
    pub(super) fn act(&self, target: thurn_core::actions::Target) {
        if self.large_selection() {
            self.bulk_selected(bulk::Change::Move(target), false);
        } else {
            self.act_rows(self.list.selected_all(), target);
        }
    }

    pub(super) fn act_rows(&self, rows: Vec<Row>, target: thurn_core::actions::Target) {
        // Confirm permanent deletion in Trash.
        let in_trash = |r: &Row| self.store.folder_special(r.folder_id).ok().flatten().as_deref() == Some("trash");
        let forever = if target == thurn_core::actions::Target::Trash { rows.iter().filter(|r| in_trash(r)).count() } else { 0 };
        if forever > 0 {
            let gui: Rc<Gui> = self.rc();
            let what = if forever == 1 { rows.iter().find(|r| in_trash(r)).map(|r| format!("“{}”", r.subject)).unwrap_or_default() } else { format!("{forever} messages") };
            let detail = if forever == 1 && rows.len() == 1 {
                "It's in Trash: it will be permanently deleted.".to_string()
            } else if forever == rows.len() {
                "These messages will be permanently deleted from Trash.".to_string()
            } else {
                format!("{forever} of them are already in Trash and will be permanently deleted. The others will move to Trash.")
            };
            dialogs::confirm(self.window.upcast_ref(), &format!("Permanently delete {what}?"), &detail, "Delete Permanently", move || {
                gui.act_on(rows, target);
            });
            return;
        }
        self.act_on(rows, target);
    }

    pub(super) fn drop_on_folder(self: &Rc<Self>, folder: i64, ids: Vec<i64>, moving: bool) {
        let Some(f) = self.folder_state.list.borrow().iter().find(|f| f.id == folder && f.selectable).cloned() else { return };
        self.transfer_to(ids, f, moving);
    }

    pub(super) fn act_on(&self, rows: Vec<Row>, target: thurn_core::actions::Target) {
        if rows.is_empty() {
            return;
        }
        if !self.can_move(&rows) { return; }
        if target == thurn_core::actions::Target::Junk {
            return self.train_and_move(rows, true, Some(target));
        }
        self.finish_move(rows, target);
    }

    pub(super) fn can_move(&self, rows: &[Row]) -> bool {
        if !self.connectivity.network.online() && rows.iter().any(|r|
            self.account_of(r.folder_id).is_some_and(|name| self.is_mail_account(&name)))
        {
            self.set_status("Offline · Moving server mail requires a connection", false);
            return false;
        }
        true
    }

    pub(super) fn training_failed(&self) {
        let warning = "Spam training failed. Your correction was saved and Thurn will retry.";
        self.record_activity(warning, true);
        self.set_status(warning, true);
    }

    pub(super) fn train_and_move(&self, mut rows: Vec<Row>, spam: bool, target: Option<thurn_core::actions::Target>) {
        rows.retain(|r| self.spam_pending.borrow_mut().insert(r.id));
        if rows.is_empty() { return; }
        let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
        if target.is_some() { self.hide_moving(&ids); }
        let (weak, cfg, paths) = (self.weak.clone(), self.cfg(), self.paths.clone());
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let postponed = bulk::train_spam(&Store::open(&paths)?, &cfg, &paths, &rows, spam)?;
                anyhow::Ok((rows, postponed))
            }).await.unwrap_or_else(|_| Err(anyhow::anyhow!("Spam worker interrupted")));
            let Some(g) = weak.upgrade() else { return };
            for id in ids { g.spam_pending.borrow_mut().remove(&id); }
            match result {
                Err(e) => { if target.is_some() { g.refresh_rows(); } g.show_selected_again(); g.set_status(&format!("Spam correction failed: {e:#}"), true); }
                Ok((rows, postponed)) => {
                    if let Some(target) = target {
                        if g.can_move(&rows) { g.finish_move(rows, target); }
                        else { g.refresh_rows(); }
                    }
                    if postponed { g.training_failed(); }
                }
            }
        });
    }

    pub(super) fn finish_move(&self, rows: Vec<Row>, target: thurn_core::actions::Target) {
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        for w in self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) {
            if ids.contains(&w.id()) {
                w.window.close();
            }
        }
        let undo = self.enqueue_moves(&rows, target);
        // Even a failed local action, a no-op or a stopped worker must end the
        // optimistic removal. Those paths need not write to the change log.
        let accounts = rows.iter().filter_map(|r| self.account_of(r.folder_id)).collect();
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let Some(gui) = weak.upgrade() else { return };
            let _ = gui.wait_for_batch(accounts).await;
            if !gui.rows.pending_removals.borrow().is_empty() { gui.refresh_rows(); }
        });
        self.record_move_undo(undo);
        self.hide_moving(&ids);
    }

    pub(super) fn record_move_undo(&self, undo: Vec<UndoMove>) {
        if !undo.is_empty() {
            self.undo_act.set_label(&format!("Undo move ({})", undo.len()));
        }
        self.undo_act.set_visible(!undo.is_empty());
        self.wake_at(Instant::now() + Duration::from_secs(20));
        *self.last_act.borrow_mut() = (!undo.is_empty()).then(|| (undo, Instant::now()));
    }

    pub(super) fn hide_moving(&self, ids: &[i64]) {
        // Training can finish after a folder switch or a new selection.
        // The move and Undo belong to the original rows, focus belongs to the user.
        if !ids.iter().any(|&id| self.list.contains_id(id)) { return; }
        let gone: HashSet<_> = ids.iter().copied().collect();
        let moving_selection = self.list.selected().is_some_and(|r| gone.contains(&r.id));
        let next = if moving_selection {
            self.list.neighbor_after_removal(&gone).into_iter().collect()
        } else {
            self.list.selection_ids(false).unwrap_or_default().into_iter().filter(|id| !gone.contains(id)).collect::<Vec<_>>()
        };
        // When the last row goes away, GTK would move focus into the preview while
        // disposing the old row. Give focus to the folder pane while both still exist.
        if next.is_empty() && self.focus_in_list() {
            self.folders.view.grab_focus();
        }
        // Remove rows immediately while the background move proceeds.
        self.rows.refilling.set(true);
        let ok = self.list.apply(vec![], ids, self.threaded.get());
        self.rows.refilling.set(false);
        if ok && self.rows.load.borrow().is_none() {
            self.rows.pending_removals.borrow_mut().extend_from_slice(ids);
            self.show_count(self.list.total());
        } else {
            self.load_rows(ids, None);
        }
        if moving_selection || self.list.selection_ids(false).ok().as_ref() != Some(&next) { self.list.select_ids(&next); }
        self.set_status(&format!("working on {} message{}…", ids.len(), if ids.len() == 1 { "" } else { "s" }), false);
    }

    pub(super) fn enqueue_moves(&self, rows: &[Row], target: thurn_core::actions::Target) -> Vec<UndoMove> {
        use thurn_core::actions::Target;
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

    /// Provide local message IDs for internal drops and .eml files for external drops.
    pub(super) fn drag_content(&self, pos: u32) -> Option<gdk::ContentProvider> {
        if !self.list.selection.is_selected(pos) { self.list.selection.select_item(pos, true); }
        let selected = self.selected_ids(false);
        if selected.is_empty() { return None; }
        let ids: Vec<String> = selected.iter().map(i64::to_string).collect();
        let text = gdk::ContentProvider::for_value(&format!("{}{}", folders::DRAG_PREFIX, ids.join(",")).to_value());
        let paths = self.paths.clone();
        let files = lazy_drag::provider(self, move || {
            let store = Store::open_reader(&paths)?;
            let dir = paths.tmp().join(format!("drag-{}", thurn_core::compose::random_hex(12)?));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.recursive(true).create(&dir)?;
            let mut suffixes = std::collections::HashMap::new();
            let result = selected.into_iter().map(|id| {
                let unavailable = || anyhow::anyhow!("Download complete messages before exporting them.");
                let row = store.row(id)?.ok_or_else(unavailable)?;
                let raw = store.load_complete_body(id)?.ok_or_else(unavailable)?;
                let name = row.subject.trim();
                let base = thurn_core::attachments::safe_name(if name.is_empty() { "message" } else { name });
                Ok(message_ops::export_eml(&dir, &base, &raw, &mut suffixes)?)
            }).collect::<anyhow::Result<Vec<_>>>();
            if result.is_err() { let _ = std::fs::remove_dir_all(dir); }
            result
        });
        Some(gdk::ContentProvider::new_union(&[text, files]))
    }

    /// Mute / unmute the selected message's thread (new replies arrive read).
    pub(super) fn toggle_mute(&self) {
        if self.threaded.get() && !self.whole_list_ready() { return; }
        let Some(row) = self.list.selected() else { return };
        let thread = if self.threaded.get() { self.list.thread_of(row.id) } else { vec![row.clone()] };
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

    /// Block / unblock the selected message's sender (new mail goes to Spam).
    pub(super) fn toggle_block(self: &Rc<Self>) {
        let Some(row) = self.list.selected() else { return };
        let addr = match unblock_if_blocked(&self.store, row.id) {
            Ok(BlockAction::Confirm(addr)) => addr,
            Ok(BlockAction::Unblocked(addr)) => return self.set_status(&format!("{addr} is no longer blocked"), false),
            Err(e) => return self.set_status(&format!("{e:#}"), true),
        };
        let ask = gtk::AlertDialog::builder()
            .message(format!("Block {addr}?"))
            .detail("New mail from this address goes to the Spam folder, and the spam filter learns from it. Unblock it the same way.")
            .buttons(["Cancel", "Block", "Block and Move This to Spam"])
            .cancel_button(0)
            .default_button(1)
            .build();
        let g = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let Some(g) = g.upgrade() else { return };
            if !matches!(res, Ok(1 | 2)) {
                return;
            }
            match block_sender(&g.store, &addr, row.id, res == Ok(2)) {
                Ok(Some((acct, junk))) => {
                    if !g.connectivity.network.online() && g.is_mail_account(&acct) {
                        return g.set_status(&format!("{addr} blocked. The message stayed in place because Thurn is offline."), true);
                    }
                    g.act_on(vec![row], thurn_core::actions::Target::Folder(junk));
                }
                Ok(None) => g.set_status(&format!("{addr} blocked"), false),
                Err(e) => g.set_status(&format!("{e:#}"), true),
            }
        });
    }

    /// Read / flag on all selected messages: set if any lacks it, else clear.
    pub(super) fn toggle_flag(&self, flag: u8) {
        if self.large_selection() {
            self.bulk_selected(bulk::Change::Flag(flag, None), false);
            return;
        }
        let rows = self.list.selected_all();
        let on = rows.iter().any(|r| r.flags & flag == 0);
        self.set_flags(rows, flag, on);
    }

    pub(super) fn set_flags(&self, rows: Vec<Row>, flag: u8, on: bool) {
        if flag == store::SEEN {
            for w in self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) {
                if rows.iter().any(|r| r.id == w.id()) { w.pane().p.arm_read.set(false); }
            }
        }
        let affects_preview = self.shown.get().is_some_and(|(id, _)| rows.iter().any(|r| r.id == id));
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
        if receipts.is_empty() { return; }
        self.pending_flags.set(self.pending_flags.get() + 1);
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let mut failed = HashSet::new();
            for (folder, saved) in receipts {
                if !saved.await { failed.insert(folder); }
            }
            let Some(g) = weak.upgrade() else { return };
            g.pending_flags.set(g.pending_flags.get() - 1);
            if !failed.is_empty() {
                // Cancel only exit that wait on flags. Exit parked for send or composer stay.
                if g.flags_exit.take() { g.pending_exit.take(); }
                // A failed write has no change-log entry to invalidate a
                // speculative row if the user switched folders meanwhile.
                g.rows.cache.borrow_mut().remove_if(|k| k.folders.iter().any(|f| failed.contains(f)));
                g.rows.active.take();
                g.reload_rows();
                g.set_status("Some message flags could not be saved. The list has been refreshed.", true);
            } else if g.pending_flags.get() == 0 && g.flags_exit.take() {
                g.resume_exit();
            }
        });
        if flag == store::SEEN && affects_preview {
            self.preview.arm_read.set(false);
            self.shown_at.set(None);  // Suppress the preview's automatic read after an explicit mark-unread action.
        }
    }

    pub(super) fn view_in_browser(&self) {
        let Some(row) = self.list.selected() else { return };
        self.view_row_in_browser(&row);
    }

    pub(super) fn view_row_in_browser(&self, row: &Row) {
        let result = (|| -> anyhow::Result<()> {
            let raw = self.store.load_body(row.id)?.ok_or_else(|| anyhow::anyhow!("message not downloaded yet"))?;
            if thurn_core::crypto::open_quiet(&raw).report.encrypted.is_some() {
                anyhow::bail!("Browser preview is unavailable for encrypted messages.");
            }
            let html = thurn_render::bodies(&raw).html.ok_or_else(|| anyhow::anyhow!("this message has no HTML version"))?;
            let page = thurn_render::browser::sanitize(&html, &row.subject, &thurn_render::inline_parts(&raw));
            let dir = self.paths.tmp();
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(format!("view-{}.html", thurn_core::compose::random_hex(6)?));
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            std::io::Write::write_all(&mut o.open(&path)?, page.as_bytes())?;
            thurn_core::attachments::open_path(&path)?;
            Ok(())
        })();
        match result {
            Ok(()) => self.set_status("Opened a local copy in your browser.", false),
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }
}

/// Maildir moves preserve the row ID. Server moves can assign a new one.
#[derive(Clone)]
pub(super) enum UndoKey { Local(i64), Remote(String) }

#[derive(Clone)]
pub(crate) struct UndoMove {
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
    let dir = std::env::temp_dir().join(format!("thurn-block-test-{}", glib::uuid_string_random()));
    std::fs::create_dir(&dir)?;
    let paths = Paths { data_dir: dir.clone(), config_file: dir.join("config.toml") };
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

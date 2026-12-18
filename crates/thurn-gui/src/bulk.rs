//! Snapshot IDs before mutations reorder the list. Keep at most one batch
//! of headers and queued commands in flight for each bulk operation.
use super::*;
use thurn_core::actions::Target;

pub(super) fn train_spam(store: &Store, cfg: &Config, paths: &Paths, rows: &[Row], spam: bool) -> anyhow::Result<bool> {
    let filters = thurn_core::filters::Filters::spam_only(cfg, paths);
    let timer = crate::profile::Timer::start();
    let mut postponed = false;
    for row in rows { postponed |= store.mark_spam_verdict(row.id, spam, &filters)?; }
    timer.record("gtk_spam_training", rows.len());
    Ok(postponed)
}

pub(super) const BATCH: usize = 128;
pub(super) enum Change {
    Tag(Option<usize>),
    Flag(u8, Option<bool>),
    Mark(store::Mark),
    Move(Target),
}

pub(super) struct Selection {
    pub messages: Vec<(i64, i64)>, // message and original folder
    common_flags: u8,
    all_tagged: bool,
}

pub(super) fn checked_rows(store: &Store, batch: &[(i64, i64)]) -> anyhow::Result<Vec<Row>> {
    let ids = batch.iter().map(|m| m.0).collect::<Vec<_>>();
    let rows = store.selected_rows(&ids)?;
    anyhow::ensure!(
        rows.iter().zip(batch).all(|(r, m)| r.folder_id == m.1),
        "A selected message changed folders. Check the selection and try again."
    );
    Ok(rows)
}

impl Gui {
    pub(super) async fn wait_for_batch(&self, accounts: HashSet<String>) -> anyhow::Result<()> {
        let mut pending = vec![];
        for account in accounts {
            let (tx, rx) = mpsc::channel();
            self.engine.send(&account, Cmd::BatchEnd(tx));
            pending.push(rx);
        }
        for rx in pending {
            loop {
                match rx.try_recv() {
                    Ok(()) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        anyhow::bail!("Mail worker stopped during the operation")
                    }
                    Err(_) => glib::timeout_future(Duration::from_millis(20)).await,
                }
            }
        }
        Ok(())
    }

    pub(super) fn large_selection(&self) -> bool {
        self.list.selection.selection().size() > BATCH as u64
    }

    pub(super) fn selected_ids(&self, threads: bool) -> Vec<i64> {
        self.list.selection_ids(threads).unwrap_or_else(|e| {
            self.set_status(&format!("{e:#}"), true);
            vec![]
        })
    }

    pub(super) fn with_selection(
        &self,
        ids: Vec<i64>,
        tag: Option<String>,
        done: impl FnOnce(&Rc<Self>, Selection) + 'static,
    ) {
        if ids.is_empty() {
            return;
        }
        let weak = self.weak.clone();
        let paths = self.paths.clone();
        if ids.len() > BATCH {
            self.set_status(&format!("Preparing {} messages…", ids.len()), false);
        }
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || -> anyhow::Result<Selection> {
                let store = Store::open_reader(&paths)?;
                let mut selection = Selection {
                    messages: Vec::with_capacity(ids.len()),
                    common_flags: u8::MAX,
                    all_tagged: true,
                };
                for batch in ids.chunks(BATCH) {
                    for (&id, meta) in batch
                        .iter()
                        .zip(store.selection_meta(batch, tag.as_deref())?)
                    {
                        selection.messages.push((id, meta.folder));
                        selection.common_flags &= meta.flags;
                        selection.all_tagged &= meta.tagged;
                    }
                }
                Ok(selection)
            })
            .await;
            let Some(g) = weak.upgrade() else { return };
            match result {
                Ok(Ok(selection)) => done(&g, selection),
                Ok(Err(e)) => g.set_status(&format!("{e:#}"), true),
                Err(_) => g.set_status("Could not prepare the selection", true),
            }
        });
    }

    pub(super) fn bulk_selected(&self, change: Change, threads: bool) {
        let ids = self.selected_ids(threads);
        let tag = match &change {
            Change::Tag(Some(n)) => self.cfg().tags().get(*n).map(|t| t.keyword()),
            _ => None,
        };
        self.with_selection(ids, tag, move |g, selection| {
            g.start_batches(selection, change)
        });
    }

    pub(super) fn start_batches(self: &Rc<Self>, selection: Selection, change: Change) {
        let mut messages = selection.messages;
        if messages.is_empty() {
            return;
        }
        let mut trash = HashSet::new();
        if matches!(change, Change::Move(_)) {
            let folders: HashSet<_> = messages.iter().map(|m| m.1).collect();
            for id in folders {
                let Some(account) = self.account_of(id) else {
                    return self.set_status("Folder unavailable", true);
                };
                if !self.connectivity.network.online()
                    && self.cfg().mail_accounts().any(|a| a.name == account)
                {
                    return self
                        .set_status("Offline · Moving server mail requires a connection", false);
                }
                if matches!(change, Change::Move(Target::Trash)) {
                    match self.store.folder_special(id) {
                        Ok(Some(role)) if role == "trash" => {
                            trash.insert(id);
                        }
                        Err(e) => return self.set_status(&format!("{e:#}"), true),
                        _ => {}
                    }
                }
            }
        }
        let tags: Vec<_> = match change {
            Change::Tag(Some(n)) => {
                let Some(t) = self.cfg().tags().get(n).cloned() else {
                    return;
                };
                vec![(t.keyword(), !selection.all_tagged)]
            }
            Change::Tag(None) => self
                .cfg()
                .tags()
                .iter()
                .map(|t| (t.keyword(), false))
                .collect(),
            _ => vec![],
        };
        let weak = Rc::downgrade(self);
        let junk = matches!(change, Change::Move(Target::Junk));
        if junk {
            let mut pending = self.spam_pending.borrow_mut();
            messages.retain(|m| pending.insert(m.0));
            if messages.is_empty() { return; }
        }
        let forever = messages.iter().filter(|m| trash.contains(&m.1)).count();
        let run = move || {
            glib::spawn_future_local(async move {
                let mut undo = vec![];
                let mut postponed = false;
                let result = async {
                    let mut reader = None;
                    for (i, batch) in messages.chunks(BATCH).enumerate() {
                        let Some(g) = weak.upgrade() else {
                            return Ok::<_, anyhow::Error>(());
                        };
                        let (paths, cfg) = (g.paths.clone(), g.cfg());
                        let part = batch.to_vec();
                        let (store, rows, failed) = gio::spawn_blocking(move || -> anyhow::Result<_> {
                            let store = match reader {
                                Some(s) => s,
                                None if junk => Store::open(&paths)?,
                                None => Store::open_reader(&paths)?,
                            };
                            let rows = checked_rows(&store, &part)?;
                            let failed = junk && train_spam(&store, &cfg, &paths, &rows, true)?;
                            Ok((store, rows, failed))
                        })
                        .await
                        .map_err(|_| anyhow::anyhow!("Selection worker stopped"))??;
                        postponed |= failed;
                        reader = Some(store);
                        let mut accounts = HashSet::new();
                        for id in batch.iter().map(|m| m.1).collect::<HashSet<_>>() {
                            accounts.insert(
                                g.account_of(id)
                                    .ok_or_else(|| anyhow::anyhow!("Account unavailable"))?,
                            );
                            if matches!(change, Change::Move(Target::Trash)) {
                                anyhow::ensure!(
                                    trash.contains(&id)
                                        == (g.store.folder_special(id)?.as_deref()
                                            == Some("trash")),
                                    "Trash folder changed"
                                );
                            }
                        }
                        match &change {
                            Change::Flag(flag, on) => g.set_flags(
                                rows,
                                *flag,
                                on.unwrap_or(selection.common_flags & flag == 0),
                            ),
                            // Refresh once after all local priority changes, especially when sorted by priority.
                            Change::Mark(mark @ store::Mark::Priority(_)) => g.store.set_mark(&rows, *mark)?,
                            Change::Mark(mark) => g.apply_mark(rows, *mark)?,
                            Change::Tag(_) => g.apply_tags(rows, &tags),
                            Change::Move(target) => {
                                for w in g
                                    .message_windows
                                    .borrow()
                                    .iter()
                                    .filter_map(std::rc::Weak::upgrade)
                                {
                                    if batch.iter().any(|m| m.0 == w.id()) {
                                        w.window.close();
                                    }
                                }
                                undo.extend(g.enqueue_moves(&rows, target.clone()));
                            }
                        }
                        g.set_status(
                            &format!(
                                "Processing messages {}–{} of {}…",
                                i * BATCH + 1,
                                i * BATCH + batch.len(),
                                messages.len()
                            ),
                            false,
                        );
                        if !matches!(change, Change::Mark(store::Mark::Priority(_))) {
                            g.wait_for_batch(accounts).await?;
                        }
                    }
                    Ok(())
                }
                .await;
                if let Some(g) = weak.upgrade() {
                    if junk {
                        let mut pending = g.spam_pending.borrow_mut();
                        for m in &messages { pending.remove(&m.0); }
                    }
                    if matches!(change, Change::Move(_)) {
                        g.undo_act.set_visible(!undo.is_empty());
                        crate::dispatch::wake();
                        *g.last_act.borrow_mut() =
                            (!undo.is_empty()).then(|| (undo, Instant::now()));
                    }
                    if matches!(change, Change::Mark(store::Mark::Priority(_))) {
                        g.reload_rows();
                    } else {
                        g.reload_folders();
                        g.refresh_rows();
                    }
                    match result {
                        Ok(()) if postponed => g.training_failed(),
                        Ok(()) => {
                            g.set_status(&format!("Processed {} messages", messages.len()), false)
                        }
                        Err(e) => g.set_status(&format!("{e:#}"), true),
                    }
                }
            });
        };
        if forever > 0 {
            extra::confirm(
                self.window.upcast_ref(),
                &format!("Permanently delete {forever} messages?"),
                "Messages already in Trash will be permanently deleted. Other selected messages will move to Trash.",
                "Delete Permanently",
                run,
            );
        } else {
            run();
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires a display and a new or empty THURN_HOME"]
fn bulk_local_maildir() -> anyhow::Result<()> {
    let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && (!home.try_exists()? || home.read_dir()?.next().is_none()));
    let paths = Paths::discover()?;
    assert_eq!(paths.config_file, home.join("config.toml"));
    let dir = home.join("Maildir");
    thurn_core::maildir::create(&dir)?;
    let n = BATCH * 2 + 1;
    for i in 0..n {
        let flags = if i < BATCH { store::FLAGGED } else { 0 };
        let entry = thurn_core::maildir::Entry::parse("cur", &i.to_string()).with_flags(flags);
        std::fs::write(
            dir.join(entry.rel()),
            format!(
                "From: Fixture <test@example.org>\r\nMessage-ID: <{i}@example.org>\r\nSubject: Test {i}\r\n\r\nBody {i}"
            ),
        )?;
    }
    thurn_core::accounts::add_local(&paths, "Local", &dir)?;
    gtk::init()?;
    let app = gtk::Application::builder()
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE)?;
    crate::build(&app, None, None, None, None)?;
    let g = GUI.with(|gui| gui.borrow().clone()).unwrap();
    // This test application has no notification ID. Keep fixture mail off the desktop.
    Arc::make_mut(&mut *g.cfg.borrow_mut()).view.notify = false;
    let wait = |stage: &str, ready: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !ready() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{stage}: {}",
                g.status.text()
            );
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    wait("opening", &|| {
        g.list.total() == n && g.row_load.borrow().is_none()
    });
    g.list.selection.select_all();
    let ids = g.list.selection_ids(false)?;
    assert_eq!(ids.len(), n);
    g.toggle_flag(store::FLAGGED);
    wait("flagging", &|| {
        g.status.text() == format!("Processed {n} messages")
    });
    for batch in ids.chunks(BATCH) {
        assert!(
            g.store
                .selection_meta(batch, None)?
                .iter()
                .all(|m| m.flags & store::FLAGGED != 0)
        );
    }
    wait("refresh", &|| g.row_load.borrow().is_none());
    for (action, value) in [("flag-color", "Purple"), ("set-priority", "high")] {
        g.list.selection.select_all();
        g.set_status("Testing selection", false);
        g.window.lookup_action(action).unwrap().activate(Some(&value.to_variant()));
        wait(action, &|| g.status.text() == format!("Processed {n} messages") && g.row_load.borrow().is_none());
    }
    for batch in ids.chunks(BATCH) {
        assert!(g.store.selected_rows(batch)?.iter().all(|row|
            row.flag_color == store::FlagColor::Purple && row.priority == thurn_core::compose::Priority::High
                && row.flags & store::FLAGGED != 0));
    }
    g.list.selection.select_all();
    g.act(Target::Archive);
    wait("moving", &|| {
        g.last_act
            .borrow()
            .as_ref()
            .is_some_and(|(undo, _)| undo.len() == n)
    });
    assert_eq!(dir.join(".Archive/cur").read_dir()?.count(), n);
    assert_eq!(dir.join("cur").read_dir()?.count(), 0);
    g.undo_last();
    wait("undo", &|| dir.join("cur").read_dir().unwrap().count() == n);
    assert_eq!(dir.join(".Archive/cur").read_dir()?.count(), 0);
    Ok(())
}

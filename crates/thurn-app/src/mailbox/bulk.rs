//! Snapshot IDs before mutations reorder the list. Keep at most one batch
//! of headers and queued commands in flight for each bulk operation.
use crate::{App, Paths, actions::Target, config::Config, jobs, runtime, store::{self, Row, Store}, sync::Cmd};
use std::{collections::HashSet, rc::Rc, sync::mpsc};

pub(crate) fn train_spam(store: &Store, cfg: &Config, paths: &Paths, rows: &[Row], spam: bool) -> anyhow::Result<bool> {
    let filters = crate::filters::Filters::spam_only(cfg, paths);
    let timer = crate::profile::Timer::start();
    let mut postponed = false;
    for row in rows { postponed |= filters.mark_spam_verdict(store, row.id, spam)?; }
    timer.record("gtk_spam_training", rows.len());
    Ok(postponed)
}

pub const BATCH: usize = 128;

pub enum Change {
    Tag(Option<usize>),
    Flag(u8, Option<bool>),
    Mark(store::Mark),
    Move(Target),
}

pub struct Selection {
    pub messages: Vec<(i64, i64)>, // message and original folder
    pub(crate) common_flags: u8,
    pub(crate) all_tagged: bool,
}

pub(crate) fn checked_rows(store: &Store, batch: &[(i64, i64)]) -> anyhow::Result<Vec<Row>> {
    let ids = batch.iter().map(|m| m.0).collect::<Vec<_>>();
    let rows = store.selected_rows(&ids)?;
    anyhow::ensure!(
        rows.iter().zip(batch).all(|(r, m)| r.folder_id == m.1),
        "A selected message changed folders. Check the selection and try again."
    );
    Ok(rows)
}

impl App {
    pub(crate) async fn wait_for_batch(&self, accounts: HashSet<String>) -> anyhow::Result<()> {
        let mut pending = vec![];
        for account in accounts {
            let (tx, rx) = mpsc::channel();
            self.engine.send(&account, Cmd::BatchEnd(tx));
            pending.push(rx);
        }
        for rx in pending {
            crate::jobs::reply(rx).await.map_err(|_| anyhow::anyhow!("Mail worker stopped during the operation"))?;
        }
        Ok(())
    }

    pub fn with_selection(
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
        runtime::spawn(async move {
            let result = jobs::work("mail", move || -> anyhow::Result<Selection> {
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

    pub fn start_batches(&self, selection: Selection, change: Change) {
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
                if !self.network.online()
                    && self.is_mail_account(&account)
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
        let weak = self.weak.clone();
        let junk = matches!(change, Change::Move(Target::Junk));
        if junk {
            let mut pending = self.spam_pending.borrow_mut();
            messages.retain(|m| pending.insert(m.0));
            if messages.is_empty() { return; }
        }
        let forever = messages.iter().filter(|m| trash.contains(&m.1)).count();
        let run = move || {
            runtime::spawn(async move {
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
                        let (store, rows, failed) = jobs::work("mail", move || -> anyhow::Result<_> {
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
                                g.ui(|ui| ui.close_messages(&batch.iter().map(|m| m.0).collect::<Vec<_>>()));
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
                        g.record_move_undo(undo);
                    }
                    if matches!(change, Change::Mark(store::Mark::Priority(_))) {
                        g.ui(|ui| ui.reload_rows());
                    } else {
                        g.reload_folders();
                        g.ui(|ui| ui.refresh_rows());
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
            self.ui(|ui| ui.confirm(
                &format!("Permanently delete {forever} messages?"),
                "Messages already in Trash will be permanently deleted. Other selected messages will move to Trash.",
                "Delete Permanently",
                Box::new(run),
            ));
        } else {
            run();
        }
    }
}

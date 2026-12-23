//! Move or copy messages to a folder or a local Maildir.
use super::bulk;
use crate::{App, jobs, runtime, store::{Folder, Store}};

impl App {
    /// Within an account, moves go through the mail worker and can be undone.
    pub fn transfer_selection(&self, mut selection: bulk::Selection, f: Folder, moving: bool) {
        let archive = self.cfg().local.iter().find(|l| l.name == f.account).cloned();
        selection.messages.retain(|m| m.1 != f.id);
        let rows = &selection.messages;
        if rows.is_empty() { return self.set_status("The selected messages are already in that folder.", false); }
        let within_account = rows.iter().all(|m| self.account_of(m.1).as_deref() == Some(&f.account));
        if !within_account && archive.is_none() {
            return self.set_status("Choose a folder in the source account or a local Maildir", true);
        }
        if moving && within_account {
            self.last_move.replace(Some((f.account.clone(), f.name.clone())));
            let target = crate::actions::Target::Folder(f.name);
            if rows.len() > bulk::BATCH {
                return self.start_batches(selection, bulk::Change::Move(target));
            }
            return match bulk::checked_rows(&self.store, rows) {
                Ok(rows) => self.act_on(rows, target),
                Err(e) => self.set_status(&format!("{e:#}"), true),
            };
        }

        let (verb, past) = if moving { ("Moving", "Moved") } else { ("Copying", "Copied") };
        self.set_status(&format!("{verb} {} to {} — {}…", rows.len(), f.name, self.account_label(&f.account)), false);
        let (paths, dest) = (self.paths.clone(), f.clone());
        let source = self.cfg().account(&f.account).ok().cloned();
        let total = rows.len();
        let weak = self.weak.clone();
        runtime::spawn(async move {
            let result = jobs::work("transfer", move || {
                let mut count = 0;
                let mut downloading = false;
                let result = crate::send::block_on(async {
                    let store = Store::open(&paths)?;
                    for batch in selection.messages.chunks(bulk::BATCH) {
                        for row in bulk::checked_rows(&store, batch)? {
                            downloading = !row.has_body || store.is_partial(row.id)?;
                            if let Some(archive) = &archive {
                                crate::actions::archive::ArchiveTransfer {
                                    paths: &paths, store: &store, destination: &dest, archive, moving,
                                }.transfer(&row).await?;
                            } else {
                                let account = source.as_ref().ok_or_else(|| anyhow::anyhow!("Source account unavailable"))?;
                                crate::actions::complete(account, &paths, row.id).await?;
                                let raw = store.load_body(row.id)?.ok_or_else(|| anyhow::anyhow!("Message content is unavailable"))?;
                                store.copy_local(&dest.account, &dest.name, &raw, row.flags)?;
                            }
                            count += 1;
                            downloading = false;
                        }
                    }
                    Ok::<(), anyhow::Error>(())
                });
                (count, result.map_err(|e| {
                    if downloading {
                        format!("Message {} of {total} needed a full download. {e:#}", count + 1)
                    } else { format!("{e:#}") }
                }))
            }).await;
            let Some(g) = weak.upgrade() else { return };
            match result {
                Err(_) => g.set_status("The transfer was interrupted", true),
                Ok((count, result)) => {
                    g.engine.sync_account(&f.account);
                    g.ui(|ui| ui.refresh_rows());
                    let status = format!("{past} {count} of {total} to {} — {}", f.name, g.account_label(&f.account));
                    match result {
                        Ok(()) => {
                            if moving { g.last_move.replace(Some((f.account.clone(), f.name.clone()))); }
                            g.set_status(&status, false);
                        }
                        Err(e) => g.set_status(&format!("{status}. {e}"), true),
                    }
                }
            }
        });
    }
}

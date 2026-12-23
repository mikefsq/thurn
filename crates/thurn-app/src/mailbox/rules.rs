//! Run the filter rules on chosen messages.
use super::bulk::BATCH;
use crate::{App, config::Config, jobs, runtime, store::Store};
use std::collections::{BTreeMap, HashMap};

impl App {
    /// `what` names the messages in the status.
    pub fn apply_rules(&self, ids: Vec<i64>, what: &str) {
        if ids.is_empty() { return; }
        self.set_status(&format!("Running rules on {what}…"), false);
        let (paths, weak) = (self.paths.clone(), self.weak.clone());
        // Limit the result queue as well as the inputs, even if every rule matches.
        let (tx, rx) = async_channel::bounded::<Vec<String>>(2);
        runtime::spawn(async move {
            let job = jobs::start("rules", move || -> anyhow::Result<()> {
                let cfg = Config::load(&paths.config_file)?;
                let store = Store::open_reader(&paths)?;
                let folders: HashMap<_, _> = store.folders()?.into_iter().map(|f| (f.id, f.account)).collect();
                let mut by = BTreeMap::new();
                for batch in ids.chunks(BATCH) {
                    for (&id, meta) in batch.iter().zip(store.selection_meta(batch, None)?) {
                        if let Some(name) = folders.get(&meta.folder) { by.entry(name).or_insert_with(Vec::new).push(id); }
                    }
                }
                drop(ids);
                for (name, ids) in by {
                    let Some(acct) = cfg.accounts.iter().find(|a| a.name == *name) else { continue };
                    crate::send::block_on(thurn_mail::rules::run_batches(&cfg, acct, &paths, ids, |lines| {
                        let mut lines = lines.into_iter().map(|line| format!("{}: {line}", acct.label()));
                        while lines.len() > 0 {
                            anyhow::ensure!(tx.send_blocking(lines.by_ref().take(BATCH).collect()).is_ok(), "Activity window closed");
                        }
                        Ok(())
                    }))?;
                }
                Ok(())
            });
            let mut n = 0;
            let result = match job {
                Ok(job) => {
                    while let Ok(lines) = rx.recv().await {
                        let Some(app) = weak.upgrade() else { return };
                        n += lines.len();
                        for line in lines { app.record_activity(&format!("rule {line}"), false); }
                    }
                    jobs::result(job).await.and_then(|r| r.map_err(|e| format!("{e:#}")))
                }
                Err(e) => Err(e),
            };
            let Some(app) = weak.upgrade() else { return };
            match result {
                Ok(()) if n == 0 => app.set_status("No rule matched", false),
                Ok(()) => app.set_status(&format!("Rules ran {n} actions. See Activity for details."), false),
                Err(e) => app.set_status(&e, true),
            }
            app.ui(|ui| ui.reload_rows());
        });
    }
}

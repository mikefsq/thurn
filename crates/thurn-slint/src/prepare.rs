//! Stored message bytes, with a progress window while attachments download.
use crate::{Gui, ui::dialogs::PreparingWindow, windows::Frame};
use std::rc::Rc;
use thurn_app::{jobs, runtime};
use thurn_mail::sync::Cmd;
use thurn_store::store::{Row, Store};

struct Progress(Rc<Frame>);

impl Drop for Progress {
    fn drop(&mut self) { self.0.close(); }
}

impl Gui {
    /// `done` gets the current row, its account and the complete bytes.
    /// Closing the progress window drops `done`, the download goes on.
    pub fn prepare_message(&self, row: Row, parent: Option<&Rc<Frame>>, done: impl FnOnce(&Rc<Gui>, Row, String, Vec<u8>) + 'static) {
        let progress = if !row.has_body || self.store.is_partial(row.id).unwrap_or(false) {
            PreparingWindow::new().ok().map(|w| {
                w.set_subject(row.subject.as_str().into());
                Progress(self.open(&w, parent))
            })
        } else { None };
        let weak = self.weak();
        self.app.with_complete_messages(vec![row.id], move |_, _| {
            let Some(g) = weak.upgrade() else { return };
            if progress.as_ref().is_some_and(|p| !p.0.is_open()) { return; }
            let now = match g.store.row(row.id) {
                Ok(Some(now)) if now.folder_id == row.folder_id && now.message_id == row.message_id => now,
                _ => return g.status("The original message is no longer available.", true),
            };
            let Some(account) = g.account_of(now.folder_id) else { return };
            runtime::spawn(async move {
                let raw = g.load_raw(&now, true).await;
                if progress.is_some_and(|p| !p.0.is_open()) { return; }
                if let Some(raw) = raw { done(&g, now, account, raw); }
            });
        });
    }

    /// None after the status bar told why.
    pub async fn load_raw(&self, row: &Row, complete: bool) -> Option<Vec<u8>> {
        let (paths, id) = (self.paths.clone(), row.id);
        let result = jobs::work("load-message", move || {
            let store = Store::open_reader(&paths)?;
            if !complete { return store.load_body(id); }
            store.load_complete_body(id)?.map(Some).ok_or_else(|| anyhow::anyhow!("The message or its attachments could not be downloaded."))
        }).await;
        match result {
            Ok(Ok(Some(raw))) => return Some(raw),
            Ok(Ok(None)) => {
                if let Some(account) = self.account_of(row.folder_id) { self.engine.send(&account, Cmd::FetchBody(id)); }
                self.status("the message is still downloading — try again in a moment", false);
            }
            Ok(Err(e)) => self.status(&format!("{e:#}"), true),
            Err(_) => self.status("Message loading interrupted", true),
        }
        None
    }
}

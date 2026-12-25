//! Keep the checked bytes through confirmation and export. Drag never decrypts.
use crate::{
    App, Paths,
    config::{ClamMode, Config},
    filters::{AttachmentAccess, attachment_access},
    jobs,
    store::Store,
    sync::Cmd,
};
use thurn_store::attachments;

impl App {
    pub fn attachment_pending(&self, id: i64, on_server: bool) -> bool {
        if on_server
            || id >= 0
                && self.cfg().filters.virus != ClamMode::Off
                && self.store.is_partial(id).unwrap_or(true)
        {
            if let Ok(Some(account)) = self.store.account_of(id) {
                self.engine.send(&account, Cmd::Complete(id));
            }
            self.ui(|ui| ui.status("Downloading the attachment. Try again in a moment.", false));
            return true;
        }
        false
    }

    pub fn attachment_bytes(&self, id: i64, on_server: bool) -> Option<Vec<u8>> {
        if let Some(raw) = self.files.borrow().get(&id) {
            return Some(raw.as_ref().clone());
        }
        if self.attachment_pending(id, on_server) {
            return None;
        }
        let raw = self.store.load_body(id).ok().flatten()?;
        Some(crate::crypto::open_quiet(&raw).display.unwrap_or(raw))
    }

    pub async fn confirm_attachment(
        &self,
        mut raw: Vec<u8>,
        ask: impl AsyncFnOnce() -> bool,
    ) -> Option<Vec<u8>> {
        let mut ask = Some(ask);
        loop {
            let paths = self.paths.clone();
            let checked = jobs::work("attachment", move || {
                let cfg = Config::load(&paths.config_file)?;
                let access = attachment_access(&cfg, &paths, &Store::open_reader(&paths)?, &raw)?;
                anyhow::Ok((raw, access))
            })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Attachment check interrupted")));
            let (bytes, access) = match checked {
                Ok(result) => result,
                Err(e) => {
                    self.ui(|ui| ui.status(&format!("{e:#}"), true));
                    return None;
                }
            };
            if access == AttachmentAccess::Allowed {
                return Some(bytes);
            }
            let Some(prompt) = ask.take() else {
                return Some(bytes);
            };
            if !prompt().await {
                return None;
            }
            // A detection while the prompt is open must still prevent access.
            raw = bytes;
        }
    }
}

pub fn drag_copy(
    paths: &Paths,
    id: i64,
    index: usize,
    file: Option<std::sync::Arc<Vec<u8>>>,
    hash: &str,
) -> anyhow::Result<std::path::PathBuf> {
    use {std::sync::Arc, thurn_mail::filters::attachment_access_with, thurn_store::store::digest};
    let store = Store::open_reader(paths)?;
    let raw = match file {
        Some(raw) => raw,
        None => Arc::new(
            store
                .load_body(id)?
                .ok_or_else(|| anyhow::anyhow!("Message unavailable"))?,
        ),
    };
    let raw = thurn_mail::crypto::for_drag(&raw)?;
    anyhow::ensure!(
        digest(&raw) == hash,
        "Message changed. Reopen it before dragging."
    );
    let cfg = Config::load(&paths.config_file)?;
    anyhow::ensure!(
        attachment_access_with(&cfg, &store, &raw, || false)? == AttachmentAccess::Allowed,
        "Scan the message before dragging an attachment."
    );
    attachments::drag(&raw, index, &paths.tmp())
}

use std::path::PathBuf;

pub struct Batch {
    raw: Vec<u8>,
    items: Vec<attachments::Attachment>,
}

impl Batch {
    pub fn description(&self) -> String {
        format!("all {} attachments from this message", self.items.len())
    }
}

impl App {
    pub fn attachment_batch(&self, id: i64) -> Option<Batch> {
        let raw = self.attachment_bytes(id, false)?;
        let items = attachments::list(&raw);
        if items.is_empty() {
            self.ui(|ui| ui.status("this message has no attachments", false));
            return None;
        }
        if items.iter().any(|a| a.on_server) {
            self.attachment_pending(id, true);
            return None;
        }
        Some(Batch { raw, items })
    }

    pub async fn export_attachments(
        &self,
        batch: Batch,
        dir: PathBuf,
        ask: impl AsyncFnOnce() -> bool,
    ) {
        let Some(raw) = self.confirm_attachment(batch.raw, ask).await else {
            return;
        };
        let result = jobs::work("save-attachments", move || {
            let n = batch.items.len();
            for a in batch.items {
                attachments::save(&raw, a.index, &dir).map_err(|e| format!("{}: {e}", a.name))?;
            }
            Ok::<_, String>(format!(
                "saved {n} attachment{} in {}",
                if n == 1 { "" } else { "s" },
                dir.display()
            ))
        })
        .await
        .and_then(|r| r);
        self.ui(|ui| match result {
            Ok(msg) => ui.status(&msg, false),
            Err(msg) => ui.status(&msg, true),
        });
    }

    /// The destination is selected before checking the final verdict.
    pub async fn access_file(
        &self,
        raw: Vec<u8>,
        index: usize,
        destination: Option<PathBuf>,
        ask: impl AsyncFnOnce() -> bool,
    ) -> anyhow::Result<()> {
        let Some(raw) = self.confirm_attachment(raw, ask).await else {
            return Ok(());
        };
        let tmp = self.paths.tmp();
        let (status, warning) = jobs::work("attachment", move || -> anyhow::Result<_> {
            if let Some(path) = destination {
                return Ok(match attachments::save_as(&raw, index, &path)? {
                    Some(warning) => (warning.to_owned(), true),
                    None => (format!("saved {}", path.display()), false),
                });
            }
            let path = attachments::open(&raw, index, &tmp)?;
            Ok((format!("opened {}", path.display()), false))
        })
        .await
        .map_err(anyhow::Error::msg)??;
        self.ui(|ui| ui.status(&status, warning));
        Ok(())
    }
}

//! Decide how to attach a batch before the UI offers to share it.
use super::{Added, sort_files};
use crate::{
    Paths,
    compose::Draft,
    jobs,
    send::block_on,
    sharing::{Accounts, Link, Mode, Object, Pending, Settings, State, Storage, Upload},
};
use anyhow::{Context, Result, ensure};
use std::path::PathBuf;

pub fn storage(
    accounts: &Accounts,
    draft: &Draft,
    selected: Option<&str>,
) -> Result<Option<Settings>> {
    let used = || {
        draft
            .shared
            .first()
            .map(|p| p.storage())
            .filter(|s| !s.is_empty())
    };
    accounts.sending(&draft.account, selected.or_else(used))
}

pub struct Plan {
    pub files: Added,
    pub settings: Option<Settings>,
    pub ask: bool,
}

pub fn plan(
    paths: &Paths,
    draft: &Draft,
    selected: Option<&str>,
    files: &[PathBuf],
) -> Result<Plan> {
    let accounts = Accounts::load(paths)?;
    let settings = storage(&accounts, draft, selected)?;
    let mode = settings
        .as_ref()
        .and_then(|s| s.sharing.as_ref())
        .map_or_else(|| accounts.rule(&draft.account).mode, |policy| policy.mode);
    let files = sort_files(files.to_vec(), mode, settings.as_ref());
    let ask = mode == Mode::Ask && !files.share.is_empty();
    Ok(Plan {
        files,
        settings,
        ask,
    })
}

pub fn attach(draft: &mut Draft, normal: Vec<PathBuf>) {
    draft.unresolved.retain(|p| !normal.contains(p));
    draft.attachments.extend(normal);
}

/// A picker session binds uploads and link creation to the reviewed storage location.
pub struct Session {
    paths: Paths,
    storage: Storage,
}

impl Session {
    pub fn open(paths: Paths, account: &str, id: &str, target: &str) -> Result<Self> {
        let settings = Accounts::load(&paths)?
            .sending(account, Some(id))?
            .context("Sharing disabled for this sender")?;
        ensure!(
            settings.target() == target,
            "Storage location changed. Reopen Share File."
        );
        let storage = settings.open(&paths)?;
        Ok(Self { paths, storage })
    }

    pub async fn upload(
        mut self,
        file: PathBuf,
        progress: Upload,
    ) -> Result<(Self, Result<Object>)> {
        jobs::work("share-upload", move || {
            let result = block_on(self.storage.upload_private_with_progress(
                &self.paths,
                &file,
                &progress,
            ))
            .map(|(obj, _)| obj);
            (self, result)
        })
        .await
        .map_err(anyhow::Error::msg)
    }

    pub fn inventory(self) -> Result<Vec<Object>> {
        block_on(self.storage.inventory())
    }

    pub fn include(&self, obj: &Object, original: Option<PathBuf>) -> Result<(Object, Pending)> {
        block_on(self.storage.include(&self.paths, obj, original))
    }
}

pub fn senders(cfg: &crate::config::Config, accounts: &Accounts, id: &str) -> Vec<String> {
    cfg.mail_accounts()
        .filter(|a| {
            !a.mail_archived
                && accounts
                    .sending(&a.name, Some(id))
                    .is_ok_and(|s| s.is_some())
        })
        .map(|a| a.name.clone())
        .collect()
}

/// Returns true when the user must authorize reissuing revoked links.
pub fn confirm_reissue<'a>(selected: impl ExactSizeIterator<Item = &'a Object>) -> Result<bool> {
    ensure!(selected.len() != 0, "Select a file first.");
    ensure!(selected.len() <= 32, "Choose up to 32 files.");
    Ok(selected.into_iter().any(|o| o.state() == State::Revoked))
}

/// Share an inventory selection in a new or existing message.
pub async fn include_selection(
    app: &crate::App,
    mail: &str,
    id: &str,
    target: &str,
    selected: Vec<Object>,
) -> Result<Vec<Pending>> {
    let (paths, mail, id, target) = (
        app.paths.clone(),
        mail.to_owned(),
        id.to_owned(),
        target.to_owned(),
    );
    crate::stored_files::work(move || {
        let session = Session::open(paths, &mail, &id, &target)?;
        selected
            .iter()
            .map(|obj| session.include(obj, None).map(|(_, pending)| pending))
            .collect()
    })
    .await
}

pub fn include(draft: &mut Draft, file: Pending, replace: Option<usize>) -> Option<Pending> {
    let old = draft
        .shared
        .iter()
        .position(|p| p.same_file(&file))
        .map(|i| draft.shared.remove(i));
    if let Some(path) = file.original() {
        if let Some(i) = replace
            && draft.attachments.get(i).is_some_and(|p| p == path)
        {
            draft.attachments.remove(i);
        }
        draft.unresolved.retain(|p| p != path);
    }
    draft.shared.push(file);
    old
}

/// Prepare the private files for a composer that defers upload until send.
pub fn prepare_deferred(
    paths: &Paths,
    settings: &Settings,
    files: &[PathBuf],
) -> Result<(Vec<Pending>, Vec<String>)> {
    block_on(Pending::prepare(paths, settings, files))
}

pub fn forward(paths: &Paths, mail: &str, links: Vec<Link>) -> Result<(Vec<Pending>, String)> {
    block_on(crate::sharing::prepare_forward(paths, mail, links))
}

/// Resolve links only after the sender has opted to include the files.
pub fn include_forward(paths: &Paths, mail: &str, files: Vec<Pending>) -> Result<Vec<Pending>> {
    block_on(async {
        let mut attached = Vec::with_capacity(files.len());
        for file in files {
            attached.push(file.include_forward(paths, mail).await?);
        }
        Ok(attached)
    })
}

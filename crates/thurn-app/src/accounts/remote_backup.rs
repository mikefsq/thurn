//! Transfer encrypted settings backups through the configured file storage.
use super::*;
use crate::{send::block_on, sharing::Settings};

use crate::jobs;
use std::path::PathBuf;

pub fn suggested_name(host: &str) -> String {
    let clean: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = clean.trim_start_matches(['-', '_', '.']);
    if name.is_empty() {
        "thurn".into()
    } else {
        name.chars().take(100).collect()
    }
}

pub fn writable(storage: &Settings) -> Result<()> {
    anyhow::ensure!(!storage.read_only, "This storage account is read only.");
    Ok(())
}

#[derive(Clone)]
pub struct Destination {
    pub account: Settings,
    pub profile: String,
}

impl Destination {
    fn open(&self, paths: &Paths) -> Result<crate::sharing::Storage> {
        self.account.open(paths)?.with_profile(&self.profile)
    }
}

pub async fn list_backups(paths: Paths, account: Destination) -> Result<Vec<String>> {
    jobs::work("list-backups", move || {
        block_on(async { account.open(&paths)?.list_settings_backups().await })
    })
    .await
    .map_err(anyhow::Error::msg)?
}

pub async fn review_stored(
    paths: Paths,
    account: Destination,
    filename: String,
    passphrase: String,
    mode: RestoreMode,
) -> Result<PreparedImport> {
    jobs::work("review-backup", move || {
        let data = block_on(async { account.open(&paths)?.settings_backup(&filename).await })?;
        backup::review_bytes(&paths, &data, &passphrase, mode, true)
    })
    .await
    .map_err(anyhow::Error::msg)?
}

pub async fn delete_backup(paths: Paths, account: Destination, filename: String) -> Result<()> {
    writable(&account.account)?;
    jobs::work("delete-backup", move || {
        block_on(async {
            account
                .open(&paths)?
                .delete_settings_backup(&filename)
                .await
        })?;
        crate::private_sync::forget_backup(&paths, &account.account, &account.profile, &filename)
            .context("Backup deleted. Could not update the local backup status")
    })
    .await
    .map_err(anyhow::Error::msg)?
}

pub async fn transfer_backup(
    paths: Paths,
    storage: Destination,
    file: PathBuf,
    filename: String,
    export: Option<String>,
) -> Result<()> {
    if export.is_some() {
        writable(&storage.account)?;
    }
    jobs::work("storage-backup", move || {
        transfer(&paths, storage, &file, &filename, export)
    })
    .await
    .map_err(anyhow::Error::msg)?
}

fn transfer(
    paths: &Paths,
    storage: Destination,
    file: &Path,
    filename: &str,
    export: Option<String>,
) -> Result<()> {
    if let Some(pass) = export {
        super::export_snapshot(paths, file, &pass)?;
        block_on(async {
            storage
                .open(paths)?
                .send_settings_backup(file, filename)
                .await
        })
        .map_err(|e| {
            anyhow::anyhow!(
                "Local backup saved to {}. Upload failed: {e:#}",
                file.display()
            )
        })
    } else {
        block_on(async {
            storage
                .open(paths)?
                .fetch_settings_backup(file, filename)
                .await
        })
    }
}

#[test]
fn suggested_names_are_valid_backup_names() {
    for host in ["---", ". test Mac", "東京", &"a".repeat(120)] {
        assert!(
            crate::sharing::settings_backup_filename(&suggested_name(host), jiff::Timestamp::now())
                .is_ok()
        );
    }
}

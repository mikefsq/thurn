//! Acquire profile (shared for sync), location, account, then Maildir locks in that order.
use super::{Paths, sha_hex};
use crate::{config::Config, platform::{filesystem, permissions}};
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path, sync::{Mutex, MutexGuard}};

/// A failed worker must not prevent later access to process-local queues and caches.
pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| {
        log::warn!("Recovered a poisoned store mutex");
        m.clear_poison();
        e.into_inner()
    })
}

/// Serialize Maildir moves with external scans so an incomplete move cannot appear as a deletion
/// and a new delivery.
static MAILDIR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) fn maildir_lock() -> std::sync::MutexGuard<'static, ()> {
    lock(&MAILDIR_LOCK)
}

pub(crate) struct AccountLock(fs::File);

impl Drop for AccountLock {
    fn drop(&mut self) {
        // A concurrent fork can retain the open file description until exec,
        // even with close-on-exec set. Release the lock before closing our copy.
        if let Err(e) = self.0.unlock() {
            log::warn!("Could not release account lock: {e}");
        }
    }
}

pub(crate) fn lock_account(dir: &Path, account: &str) -> Result<Option<AccountLock>> {
    let lock = permissions::private_file().read(true).create(true).truncate(false)
        .open(dir.join(format!("{}.lock", sha_hex(account.as_bytes()))))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(AccountLock(lock))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

#[cfg(all(test, unix))]
#[test]
fn inherited_descriptor_does_not_extend_account_lock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let lock = lock_account(dir.path(), "a")?.unwrap();
    // dup shares the same open file description as a child would after fork.
    let _inherited = lock.0.try_clone()?;
    assert!(lock_account(dir.path(), "a")?.is_none());
    drop(lock);
    assert!(lock_account(dir.path(), "a")?.is_some());
    Ok(())
}

pub(crate) fn profile_lock(paths: &Paths) -> Result<fs::File> {
    permissions::private_dir().recursive(true).create(&paths.data_dir)?;
    Ok(permissions::private_file()
        .create(true)
        .truncate(false)
        .read(true)
        .open(paths.data_dir.join("mail-sync.lock"))?)
}

pub(crate) fn sync_guard(paths: &Paths, cfg: &Config) -> Result<fs::File> {
    let file = profile_lock(paths)?;
    file.try_lock_shared()
        .context("Mail archive conversion or account removal is in progress")?;
    super::verify::check_profile(paths)?;
    // A second process may have read its configuration before the handoff.
    if paths.config_file.exists() {
        let roots = paths.read_mail_roots()?;
        for a in cfg.mail_accounts() {
            ensure!(
                roots.contains_key(&a.name),
                "Account changed. Reopen Thurn before syncing."
            );
        }
    }
    Ok(file)
}

// Watch registration and parent relocation must never create the old name
// between the filesystem rename and publication of the new paths.
pub(crate) fn location_lock(paths: &Paths, exclusive: bool) -> Result<fs::File> {
    let lock = filesystem::directory_lock(&paths.data_dir, "mail-location.lock")?;
    if exclusive {
        lock.lock()?;
    } else {
        lock.lock_shared()?;
    }
    Ok(lock)
}

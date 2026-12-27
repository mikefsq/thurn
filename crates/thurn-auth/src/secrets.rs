//! Desktop credentials. Isolated profiles never access the system keyring
//! unless explicitly enabled with THURN_KEYRING=1.
use anyhow::{Context, Result, ensure};
use std::sync::{OnceLock, atomic::{AtomicBool, Ordering}};

#[cfg_attr(target_os = "macos", path = "secrets/keychain.rs")]
#[cfg_attr(all(unix, not(target_os = "macos")), path = "secrets/service.rs")]
#[cfg_attr(windows, path = "secrets/windows.rs")]
mod backend;

#[cfg(any(test, feature = "test-support"))]
mod mock;

mod vault;
pub use vault::{open_backup, seal_backup};

#[cfg(any(test, feature = "test-support"))]
pub fn test_vault(paths: &crate::Paths, create: bool) -> Result<Option<String>> {
    let records = vault::Vault::open(vault_path(paths), "fixture password", create)?.records()?;
    assert_eq!(records.len(), usize::from(!create));
    Ok(records.first().map(|r| r.value.clone()))
}

/// Set by main() of a program, never by a test harness.
static DESKTOP: AtomicBool = AtomicBool::new(false);

/// Call once at executable startup. Builds with test-support keep credentials in
/// memory until then, so no unit test can reach the desktop store.
pub fn use_desktop_store() {
    DESKTOP.store(true, Ordering::Relaxed);
}

/// Whether credentials stay in memory, as in every test.
pub fn isolated() -> bool {
    cfg!(any(test, feature = "test-support")) && !DESKTOP.load(Ordering::Relaxed)
}

/// Stable credential kind shared by every desktop backend.
pub const SYNC_PASSWORD: &str = "private-sync-v1";

pub type MasterPassword = zeroize::Zeroizing<String>;
static VAULT: OnceLock<vault::Vault> = OnceLock::new();

fn vault_path(paths: &crate::Paths) -> std::path::PathBuf {
    paths.data_dir.join("credentials").join("vault")
}

pub fn has_vault(paths: &crate::Paths) -> Result<bool> {
    match std::fs::symlink_metadata(vault_path(paths)) {
        Ok(meta) => {
            ensure!(meta.is_file(), "Invalid credential vault path");
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Select the store once, before recovery, workers, or account changes.
pub fn open_vault(paths: &crate::Paths, password: MasterPassword, create: bool) -> Result<()> {
    ensure!(!using_vault(), "Credential vault is already unlocked");
    let vault = vault::Vault::open(vault_path(paths), &password, create)?;
    VAULT
        .set(vault)
        .map_err(|_| anyhow::anyhow!("Credential vault is already unlocked"))
}

pub fn using_vault() -> bool {
    VAULT.get().is_some()
}

pub fn available() -> bool {
    if let Some(v) = VAULT.get() {
        return v.records().is_ok();
    }
    #[cfg(any(test, feature = "test-support"))]
    if isolated() {
        return true;
    }
    backend::available()
}

pub fn contains(kind: &str, name: &str) -> bool {
    if using_vault() {
        return lookup_entry(kind, name).is_ok_and(|v| v.is_some());
    }
    #[cfg(any(test, feature = "test-support"))]
    if isolated() {
        return mock::contains(kind, name);
    }
    backend::contains(kind, name)
}

pub fn lookup_entry(kind: &str, name: &str) -> Result<Option<(String, bool)>> {
    let Some(v) = VAULT.get() else {
        #[cfg(any(test, feature = "test-support"))]
        if isolated() {
            return mock::lookup_entry(kind, name);
        }
        return backend::lookup_entry(kind, name);
    };
    Ok(v.records()?
        .iter()
        .find(|r| r.kind == kind && r.name == name)
        .map(|r| (r.value.clone(), r.legacy)))
}

pub fn set_entry(kind: &str, name: &str, secret: &str, legacy: bool) -> Result<()> {
    if let Some(v) = VAULT.get() {
        return v.set(kind, name, secret, legacy);
    }
    #[cfg(any(test, feature = "test-support"))]
    if isolated() {
        return mock::set_entry(kind, name, secret, legacy);
    }
    backend::set_entry(kind, name, secret, legacy)
        .context("Cannot save credentials. Unlock the system keyring or run thurn-cli account vault to create an encrypted store")
}

pub fn delete(kind: &str, name: &str) -> Result<()> {
    let Some(v) = VAULT.get() else {
        #[cfg(any(test, feature = "test-support"))]
        if isolated() {
            return mock::delete(kind, name);
        }
        return backend::delete(kind, name);
    };
    v.update(|records| {
        records.retain(|r| r.kind != kind || r.name != name);
        Ok(())
    })
}

#[derive(PartialEq, Eq)]
pub(crate) enum Entry {
    Desktop(backend::Entry),
    #[cfg(any(test, feature = "test-support"))]
    Memory(mock::Entry),
    Vault {
        kind: String,
        name: String,
        revision: String,
    },
}

impl Entry {
    pub fn key(&self) -> (&str, &str) {
        match self {
            Self::Desktop(e) => (&e.kind, &e.name),
            #[cfg(any(test, feature = "test-support"))]
            Self::Memory(e) => (&e.kind, &e.name),
            Self::Vault { kind, name, .. } => (kind, name),
        }
    }
}

pub(crate) fn entries() -> Result<Vec<Entry>> {
    let Some(v) = VAULT.get() else {
        #[cfg(any(test, feature = "test-support"))]
        if isolated() {
            return Ok(mock::entries()?.into_iter().map(Entry::Memory).collect());
        }
        return Ok(backend::entries()?
            .into_iter()
            .map(Entry::Desktop)
            .collect());
    };
    Ok(v.records()?
        .iter()
        .map(|r| Entry::Vault {
            kind: r.kind.clone(),
            name: r.name.clone(),
            revision: r.revision.clone(),
        })
        .collect())
}

pub(crate) fn delete_entries(items: &[Entry]) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    if let Some(v) = VAULT.get() {
        return v.update(|records| {
            for item in items {
                let Entry::Vault {
                    kind,
                    name,
                    revision,
                } = item
                else {
                    anyhow::bail!("Credential store changed")
                };
                if let Some(index) = records
                    .iter()
                    .position(|r| &r.kind == kind && &r.name == name)
                {
                    ensure!(
                        &records[index].revision == revision,
                        "Credential changed during cleanup"
                    );
                    records.swap_remove(index);
                }
            }
            Ok(())
        });
    }
    #[cfg(any(test, feature = "test-support"))]
    if isolated() {
        return items.iter().try_for_each(|item| mock::delete(item.key().0, item.key().1));
    }
    let native = items
        .iter()
        .map(|item| match item {
            Entry::Desktop(e) => Ok(e.clone()),
            _ => anyhow::bail!("Credential store changed"),
        })
        .collect::<Result<Vec<_>>>()?;
    backend::delete_entries(&native)
}

/// Isolated THURN_HOME profiles require an explicit keyring opt-in.
pub fn enabled() -> bool {
    if using_vault() {
        return true;
    }
    // Keep tests isolated from desktop credentials.
    if isolated() {
        return false;
    }
    crate::env("HOME").is_none() || crate::env("KEYRING").is_some_and(|v| v == "1")
}

/// Missing credentials and keyring failures both yield None.
pub fn get(kind: &str, name: &str) -> Option<String> {
    lookup(kind, name)
        .map_err(|e| log::warn!("keyring: {e:#}"))
        .ok()
        .flatten()
}

/// Distinguish a missing entry from a keyring error before replacing a credential.
pub fn lookup(kind: &str, name: &str) -> Result<Option<String>> {
    Ok(lookup_entry(kind, name)?.map(|(value, _)| value))
}

pub fn set(kind: &str, name: &str, secret: &str) -> Result<()> {
    set_entry(kind, name, secret, false)
}

#[cfg(any(test, feature = "test-support"))]
pub use mock::{credentials_read, fail_next_write};

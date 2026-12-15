//! Desktop credentials. Isolated profiles never access the system keyring
//! unless explicitly enabled with THURN_KEYRING=1.
use anyhow::Result;

#[cfg_attr(target_os = "macos", path = "secrets/keychain.rs")]
#[cfg_attr(all(unix, not(target_os = "macos")), path = "secrets/service.rs")]
#[cfg_attr(windows, path = "secrets/windows.rs")]
#[cfg(not(all(windows, test)))]
mod backend;

#[cfg(all(windows, test))]
#[path = "secrets/mock.rs"]
mod backend;

pub use backend::{available, contains, delete};
pub(crate) use backend::{Entry, delete_entries, entries, lookup_entry, set_entry};

/// Isolated THURN_HOME profiles require an explicit keyring opt-in.
pub fn enabled() -> bool {
    // Keep tests isolated from desktop credentials.
    if cfg!(test) {
        return false;
    }
    crate::env("HOME").is_none() || crate::env("KEYRING").is_some_and(|v| v == "1")
}

/// Missing credentials and keyring failures both yield None.
pub fn get(kind: &str, name: &str) -> Option<String> {
    lookup(kind, name).map_err(|e| log::warn!("keyring: {e:#}")).ok().flatten()
}

/// Distinguish a missing entry from a keyring error before replacing a credential.
pub(crate) fn lookup(kind: &str, name: &str) -> Result<Option<String>> {
    Ok(lookup_entry(kind, name)?.map(|(value, _)| value))
}

pub fn set(kind: &str, name: &str, secret: &str) -> Result<()> {
    set_entry(kind, name, secret, false)
}

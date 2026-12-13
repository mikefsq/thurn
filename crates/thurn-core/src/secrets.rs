//! Store passwords and OAuth tokens using the desktop Secret Service. Items use the
//! label prefix "thurn: " and the attributes application, kind, and name. Password and
//! DAV items use the account name. OAuth items use the token filename. If the keyring is
//! unavailable, callers use config.toml or private files. Setting THURN_HOME disables
//! keyring access unless THURN_KEYRING=1.

use anyhow::{Context, Result};
use secret_service::EncryptionType;
use secret_service::blocking::SecretService;
use std::collections::HashMap;

const APP: &str = "thurn";

/// Isolated THURN_HOME profiles require an explicit keyring opt-in.
pub fn enabled() -> bool {
    // Keep tests isolated from desktop credentials.
    if cfg!(test) {
        return false;
    }
    crate::env("HOME").is_none() || crate::env("KEYRING").is_some()
}

/// Run each blocking Secret Service call on a dedicated thread outside the async runtime.
fn apart<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    std::thread::spawn(f).join().map_err(|_| anyhow::anyhow!("keyring: the call failed"))?
}

/// Check that Secret Service responds before offering keyring storage.
pub fn available() -> bool {
    enabled() && apart(|| Ok(SecretService::connect(EncryptionType::Dh)?.get_default_collection().is_ok())).unwrap_or(false)
}

/// Check item metadata without unlocking the collection or reading the password.
pub fn contains(kind: &str, name: &str) -> bool {
    if !enabled() { return false; }
    let present = || -> Result<bool> {
        let ss = SecretService::connect(EncryptionType::Plain)?;
        let items = ss.search_items(HashMap::from([("application", APP), ("kind", kind), ("name", name)]))?;
        Ok(!items.unlocked.is_empty() || !items.locked.is_empty())
    };
    present().unwrap_or(false)
}

/// Missing credentials and keyring failures both yield None.
pub fn get(kind: &str, name: &str) -> Option<String> {
    lookup(kind, name).map_err(|e| log::warn!("keyring: {e:#}")).ok().flatten()
}

/// Distinguish a missing entry from a keyring error before replacing a credential.
pub(crate) fn lookup(kind: &str, name: &str) -> Result<Option<String>> {
    Ok(lookup_entry(kind, name)?.map(|(value, _)| value))
}

/// The old shared DAV label predates service-specific passwords.
pub(crate) fn lookup_entry(kind: &str, name: &str) -> Result<Option<(String, bool)>> {
    if !enabled() {
        return Ok(None);
    }
    let (kind, name) = (kind.to_string(), name.to_string());
    apart(move || {
        let ss = SecretService::connect(EncryptionType::Dh)?;
        let found = ss.search_items(HashMap::from([("application", APP), ("kind", kind.as_str()), ("name", name.as_str())]))?;
        let Some(item) = found.unlocked.into_iter().next().or_else(|| found.locked.into_iter().next()) else {
            return Ok(None);
        };
        item.ensure_unlocked()?;  // Secret Service may prompt to unlock the keyring.
        let legacy = kind == "dav" && item.get_label()? != format!("thurn: contacts password for {name}");
        Ok(Some((String::from_utf8(item.get_secret()?)?, legacy)))
    })
}

pub fn set(kind: &str, name: &str, secret: &str) -> Result<()> {
    set_entry(kind, name, secret, false)
}

pub(crate) fn set_entry(kind: &str, name: &str, secret: &str, legacy: bool) -> Result<()> {
    anyhow::ensure!(enabled(), "the keyring isn't used for this setup (THURN_HOME)");
    let (kind, name, secret) = (kind.to_string(), name.to_string(), secret.to_string());
    apart(move || {
        let ss = SecretService::connect(EncryptionType::Dh).context("no keyring (Secret Service) running")?;
        let coll = ss.get_default_collection().context("the keyring has no default collection")?;
        coll.ensure_unlocked()?;
        let label = match kind.as_str() {
            "password" => format!("thurn: password for {name}"),
            "dav" if legacy => format!("thurn: contacts and calendars password for {name}"),
            "dav" => format!("thurn: contacts password for {name}"),
            "cal" => format!("thurn: calendars password for {name}"),
            _ => format!("thurn: sign-in for {}", name.trim_end_matches(".json")),
        };
        coll.create_item(&label, HashMap::from([("application", APP), ("kind", kind.as_str()), ("name", name.as_str())]), secret.as_bytes(), true, "text/plain")?;
        Ok(())
    })
}

/// Deleting an absent entry succeeds.
pub fn delete(kind: &str, name: &str) -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let (kind, name) = (kind.to_string(), name.to_string());
    apart(move || {
        let ss = SecretService::connect(EncryptionType::Dh)?;
        let found = ss.search_items(HashMap::from([("application", APP), ("kind", kind.as_str()), ("name", name.as_str())]))?;
        for item in found.unlocked.iter().chain(found.locked.iter()) {
            item.delete()?;
        }
        Ok(())
    })
}

/// Remove mail and DAV credentials along with the account’s OAuth tokens.
pub fn delete_account(account: &str, token_names: &[String]) -> Result<()> {
    for kind in ["password", "dav", "cal"] {
        delete(kind, account)?;
    }
    for name in token_names {
        delete("oauth", name)?;
    }
    Ok(())
}

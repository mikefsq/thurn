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
    crate::env("HOME").is_none() || crate::env("KEYRING").is_some_and(|v| v == "1")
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

/// Identity and modification time let a confirmed cleanup skip replaced items.
/// Inspect attributes only, without unlocking the keyring or fetching secrets.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Entry {
    pub kind: String,
    pub name: String,
    path: String,
    modified: u64,
}

fn metadata(item: &secret_service::blocking::Item<'_>) -> Result<Option<Entry>> {
    let mut attrs = item.get_attributes()?;
    let (Some(kind), Some(name)) = (attrs.remove("kind"), attrs.remove("name")) else {
        return Ok(None);
    };
    if attrs.get("application").map(String::as_str) != Some(APP)
        || !matches!(kind.as_str(), "password" | "dav" | "cal" | "oauth")
        || name.is_empty()
    {
        return Ok(None);
    }
    Ok(Some(Entry {
        kind,
        name,
        path: item.item_path.to_string(),
        modified: item.get_modified()?,
    }))
}

pub(crate) fn entries() -> Result<Vec<Entry>> {
    if !enabled() { return Ok(Vec::new()); }
    apart(|| {
        let ss = SecretService::connect(EncryptionType::Plain)?;
        let found = ss.search_items(HashMap::from([("application", APP)]))?;
        let mut entries = Vec::new();
        for item in found.unlocked.iter().chain(&found.locked) {
            if let Some(entry) = metadata(item)? {
                entries.push(entry);
            }
        }
        entries.sort();
        Ok(entries)
    })
}

pub(crate) fn delete_entries(entries: &[Entry]) -> Result<()> {
    if entries.is_empty() { return Ok(()); }
    anyhow::ensure!(enabled(), "Keyring access disabled");
    let entries = entries.to_vec();
    apart(move || {
        let ss = SecretService::connect(EncryptionType::Plain)?;
        let found = ss.search_items(HashMap::from([("application", APP)]))?;
        let mut failures = 0;
        for item in found.unlocked.iter().chain(&found.locked) {
            let Some(entry) = entries.iter().find(|e| e.path == item.item_path.as_str()) else { continue };
            if metadata(item)?.as_ref() != Some(entry) || item.delete().is_err() {
                failures += 1;
            }
        }
        anyhow::ensure!(failures == 0, "Some keyring items changed or could not be removed");
        Ok(())
    })
}

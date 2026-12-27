use super::enabled;
use anyhow::{Context, Result};
use secret_service::EncryptionType;
use secret_service::blocking::SecretService;
use std::collections::HashMap;

const APP: &str = "thurn";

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

/// The old shared DAV label predates service-specific passwords.
pub(crate) fn lookup_entry(kind: &str, name: &str) -> Result<Option<(String, bool)>> {
    if !enabled() {
        return Ok(None);
    }
    let (kind, name) = (kind.to_string(), name.to_string());
    apart(move || {
        let ss = SecretService::connect(EncryptionType::Dh)?;
        let found = ss.search_items(HashMap::from([("application", APP), ("kind", kind.as_str()), ("name", name.as_str())]))?;
        if matches!(kind.as_str(), "oauth" | "oauth-v2") {
            anyhow::ensure!(found.unlocked.len() + found.locked.len() <= 1, "Multiple keyring entries match this sign-in");
        }
        let Some(item) = found.unlocked.into_iter().next().or_else(|| found.locked.into_iter().next()) else {
            return Ok(None);
        };
        item.ensure_unlocked()?;  // Secret Service may prompt to unlock the keyring.
        let legacy = kind == "dav" && item.get_label()? != format!("thurn: contacts password for {name}");
        Ok(Some((String::from_utf8(item.get_secret()?)?, legacy)))
    })
}

pub(crate) fn set_entry(kind: &str, name: &str, secret: &str, legacy: bool) -> Result<()> {
    anyhow::ensure!(enabled(), "the keyring isn't used for this setup (THURN_HOME)");
    let (kind, name, secret) = (kind.to_string(), name.to_string(), secret.to_string());
    apart(move || {
        let ss = SecretService::connect(EncryptionType::Dh).context("no keyring (Secret Service) running")?;
        let coll = ss.get_default_collection().context("the keyring has no default collection")?;
        coll.ensure_unlocked()?;
        let label = match kind.as_str() {
            super::SYNC_PASSWORD => format!("thurn: sync password for {name}"),
            "sharing" => format!("thurn: file sharing for {name}"),
            "client_secret" => format!("thurn: OAuth client secret for {name}"),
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
        || !matches!(kind.as_str(), "password" | "dav" | "cal" | "oauth" | "oauth-v2" | "client_secret" | "sharing" | super::SYNC_PASSWORD)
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

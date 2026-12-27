//! Generic passwords in the user's login Keychain. Use a distinct service for
//! each credential type so the same account can have separate DAV passwords.
use super::enabled;
use anyhow::{Context, Result, ensure};
use core_foundation::data::CFData;
use security_framework::{
    item::{
        ItemAddOptions, ItemAddValue, ItemClass, ItemSearchOptions, ItemUpdateOptions,
        ItemUpdateValue, Limit, update_item,
    },
    os::macos::keychain::SecKeychain,
    passwords::{self, PasswordOptions},
};
use security_framework_sys::base::errSecItemNotFound;

fn service(kind: &str) -> String {
    format!("dev.thurn.Mail.{kind}")
}

fn optional<T>(result: security_framework::base::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.code() == errSecItemNotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn available() -> bool {
    enabled() && SecKeychain::default().is_ok()
}

fn query(kind: &str) -> ItemSearchOptions {
    let mut query = ItemSearchOptions::new();
    query
        .class(ItemClass::generic_password())
        .service(&service(kind));
    query
}

pub fn contains(kind: &str, name: &str) -> bool {
    enabled()
        && query(kind)
            .account(name)
            .load_attributes(true)
            .search()
            .is_ok_and(|v| !v.is_empty())
}

pub(crate) fn lookup_entry(kind: &str, name: &str) -> Result<Option<(String, bool)>> {
    if !enabled() {
        return Ok(None);
    }
    let Some(bytes) = optional(passwords::get_generic_password(&service(kind), name))? else {
        return Ok(None);
    };
    // Preserve the shared-password marker when restoring a legacy DAV backup.
    if kind == "dav" {
        Ok(Some(serde_json::from_slice(&bytes)?))
    } else {
        Ok(Some((String::from_utf8(bytes)?, false)))
    }
}

pub(crate) fn set_entry(kind: &str, name: &str, secret: &str, legacy: bool) -> Result<()> {
    ensure!(enabled(), "Keyring access disabled");
    let encoded;
    let bytes = if kind == "dav" {
        encoded = serde_json::to_vec(&(secret, legacy))?;
        encoded.as_slice()
    } else {
        secret.as_bytes()
    };
    // Change the version atomically with the secret. Cleanup can match the
    // reviewed version even when two updates occur in the same second.
    let version = uuid::Uuid::new_v4().to_string();
    // macOS grants access per item. Distinguish accounts and Graph scopes
    // in the prompt while retaining the original service and account keys.
    let label = format!("Thurn {kind} ({name})");
    let data = CFData::from_buffer(bytes);
    let mut update = ItemUpdateOptions::new();
    update
        .set_value(ItemUpdateValue::Data(data.clone()))
        .set_label(&label)
        .set_comment(&version);
    if optional(update_item(query(kind).account(name), &update))?.is_none() {
        ItemAddOptions::new(ItemAddValue::Data {
            class: ItemClass::generic_password(),
            data,
        })
        .set_service(service(kind))
        .set_account_name(name)
        .set_label(&label)
        .set_comment(version)
        .add()?;
    }
    Ok(())
}

pub fn delete(kind: &str, name: &str) -> Result<()> {
    if enabled() {
        optional(passwords::delete_generic_password(&service(kind), name))?;
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Entry {
    pub kind: String,
    pub name: String,
    version: String,
}

pub(crate) fn entries() -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    if !enabled() {
        return Ok(entries);
    }
    for kind in ["password", "dav", "cal", "oauth", "oauth-v2", "client_secret", "sharing", super::SYNC_PASSWORD] {
        let matches = optional(query(kind).load_attributes(true).limit(Limit::All).search())?;
        for item in matches.unwrap_or_default() {
            let attrs = item
                .simplify_dict()
                .context("Missing Keychain attributes")?;
            // kSecAttrAccount and kSecAttrComment, as returned by simplify_dict.
            let name = attrs.get("acct").context("Missing Keychain account")?;
            let version = attrs.get("icmt").context("Missing Keychain version")?;
            entries.push(Entry {
                kind: kind.into(),
                name: name.clone(),
                version: version.clone(),
            });
        }
    }
    entries.sort();
    Ok(entries)
}

pub(crate) fn delete_entries(entries: &[Entry]) -> Result<()> {
    ensure!(entries.is_empty() || enabled(), "Keyring access disabled");
    for entry in entries {
        let mut options = PasswordOptions::new_generic_password(&service(&entry.kind), &entry.name);
        options.set_comment(&entry.version);
        passwords::delete_generic_password_options(options)
            .context("Keychain item changed or could not be removed")?;
    }
    Ok(())
}

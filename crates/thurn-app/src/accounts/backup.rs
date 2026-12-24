use super::*;
use crate::sharing::{Accounts, Settings as Storage};

#[derive(Serialize, Deserialize)]
pub(super) struct Bundle {
    pub(super) version: u32,
    pub(super) config: String,
    pub(super) tokens: BTreeMap<String, String>,
    /// Secure credentials keyed by kind and account name.
    #[serde(default)]
    pub(super) secrets: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) scoped_contacts: Vec<String>,
    #[serde(default)]
    pub(super) sharing: Option<Accounts>,
    // Portable storage IDs, never profile-specific keyring names.
    #[serde(default)]
    pub(super) storage_keys: BTreeMap<String, String>,
}

/// Bundle the config and OAuth tokens in one passphrase-encrypted file.
pub fn export(paths: &Paths, file: &Path, passphrase: &str) -> Result<usize> {
    export_with_storage(paths, file, passphrase, false)
}

pub fn export_with_storage(paths: &Paths, file: &Path, passphrase: &str, include_keys: bool) -> Result<usize> {
    let held = store_key::lock(paths)?;
    let sharing_lock = Accounts::lock(paths)?;
    let config = std::fs::read_to_string(&paths.config_file).context("no config to export")?;
    let cfg = validate_text(&config)?;
    let tokens = held.backup(&cfg)?;
    // Include credentials stored outside the config file.
    let mut secrets = BTreeMap::new();
    let mut scoped_contacts = Vec::new();
    for name in cfg.accounts.iter().map(|a| &a.name).chain(cfg.dav.iter().map(|d| &d.name)) {
        for kind in ["password", "dav", "cal"] {
            if let Some((p, legacy)) = crate::secrets::lookup_entry(kind, name)? {
                if kind == "dav" && !legacy { scoped_contacts.push(name.clone()); }
                secrets.insert(format!("{kind}:{name}"), p);
            }
        }
    }
    for acct in cfg.accounts.iter().filter(|a| a.has_stored_client_secret()) {
        let secret = crate::oauth::stored_client_secret(acct)?;
        secrets.insert(format!("client_secret:{}", acct.name), crate::oauth::encode_client_secret(acct, &secret)?);
    }
    let mut sharing = Accounts::load(paths)?;
    sharing.prepare_backup(&cfg)?;
    let mut storage_keys = BTreeMap::new();
    if include_keys {
        for storage in &sharing.storage {
            let key = storage.secret(paths).with_context(|| format!("Cannot export the storage key for {}", storage.name))?;
            storage_keys.insert(storage.id.clone(), key.to_string());
        }
    }
    let n = tokens.len() + secrets.len() + storage_keys.len();
    drop(sharing_lock);
    drop(held);
    let plain = crate::secrets::MasterPassword::new(serde_json::to_string(&Bundle { version: 3, config, tokens, secrets, scoped_contacts, sharing: Some(sharing), storage_keys })?);
    write_private(file, &crate::secrets::seal_backup(passphrase, plain.as_bytes())?)?;
    Ok(n)
}

/// Restore credentials and settings from an export. Forced replacement backs up config.toml.
/// Warnings identify stale sign-ins excluded from the restore.
pub fn import(paths: &Paths, file: &Path, passphrase: &str, force: bool) -> Result<(Config, Vec<String>)> {
    prepare_import(file, passphrase)?.install(paths, force)
}

/// Review and install the same validated snapshot, even if the source file changes.
pub struct PreparedImport {
    bundle: Bundle,
    cfg: Config,
    grants: Vec<(Key, String)>,
    skipped: Vec<String>,
}

pub fn prepare_import(file: &Path, passphrase: &str) -> Result<PreparedImport> {
    let enc = std::fs::read(file)?;
    let plain = crate::secrets::open_backup(passphrase, &enc).with_context(|| format!("cannot decrypt {}", file.display()))?;
    let b: Bundle = serde_json::from_slice(&plain).context("not a thurn-cli export")?;
    prepare(b)
}

#[cfg(test)]
pub(super) fn restore_bundle(paths: &Paths, b: Bundle, force: bool) -> Result<(Config, Vec<String>)> {
    prepare(b)?.install(paths, force)
}

fn prepare(mut b: Bundle) -> Result<PreparedImport> {
    anyhow::ensure!(matches!(b.version, 1..=3), "Unsupported backup version {}", b.version);
    anyhow::ensure!((b.version == 3) == b.sharing.is_some(), "Invalid backup storage section");
    let cfg: Config = toml::from_str(&b.config).context("Invalid backup configuration")?;
    if let Some(owner) = store_key::owners(&cfg).find(|name| !store_key::safe(name)) {
        bail!("Cannot restore an unsafe account key ({owner:?}). Add the account again in Settings.");
    }
    Config::validate_structure(&cfg).context("Invalid backup configuration")?;
    cfg.validate_transports(None).context("Insecure backup configuration")?;
    // Older backups may contain inline credentials. Extract them before
    // writing even the staged configuration.
    let cfg = {
        let mut doc = b.config.parse::<toml_edit::DocumentMut>()?;
        visit_passwords(&cfg, |name, kind, value, path, _| {
            let mut table: &mut dyn toml_edit::TableLike = find_account(&mut doc, name)?;
            let (field, parents) = path.split_last().context("Missing credential field")?;
            for parent in parents {
                table = table.get_mut(parent).and_then(|v| v.as_table_like_mut()).context("Missing credential section")?;
            }
            anyhow::ensure!(table.remove(field).is_some(), "Missing credential field");
            let value = if kind == "client_secret" {
                table.insert("client_secret_stored", toml_edit::value(true));
                crate::oauth::encode_client_secret(cfg.account(name)?, value)?
            } else {
                value.to_owned()
            };
            b.secrets.insert(format!("{kind}:{name}"), value);
            if kind == "dav" { b.scoped_contacts.push(name.to_owned()); }
            Ok(())
        })?;
        b.config = doc.to_string();
        validate_text(&b.config)?
    };
    let legacy = Inventory::new(store_key::owners(&cfg));
    let mut skipped = Vec::new();
    let mut grants = Vec::new();
    for (name, value) in std::mem::take(&mut b.tokens) {
        let key = if b.version == 1 {
            match legacy.ring.get(&name) {
                Some(None) => bail!("Ambiguous token name {name:?}"),
                Some(key) => key.clone(),
                None => None,
            }
        } else {
            Key::parse(&name).filter(|k| store_key::owners(&cfg).any(|a| crate::config::account_id(a).to_string() == k.account))
        };
        let Some(key) = key else {
            skipped.push(format!("Skipped the sign-in token {name:?}: the backup has no account for it."));
            continue;
        };
        let token = if b.version == 1 { serde_json::from_str(&value)? }
            else { Entry::decode(&key, value.as_bytes())?.token };
        grants.push((key.clone(), serde_json::to_string(&Entry::fresh(&key,token))?));
    }
    for acct in cfg.accounts.iter().filter(|a| a.has_stored_client_secret()) {
        let secret = b.secrets.get(&format!("client_secret:{}", acct.name)).context("Missing OAuth client secret in backup")?;
        crate::oauth::decode_client_secret(acct, secret)?;
    }
    for key in b.secrets.keys() {
        let (kind, name) = key.split_once(':').context("Invalid credential name in backup")?;
        anyhow::ensure!(
            (matches!(kind, "password" | "dav" | "cal") && (cfg.accounts.iter().any(|a| a.name == name) || cfg.dav.iter().any(|d| d.name == name)))
                || (kind == "client_secret" && cfg.accounts.iter().any(|a| a.name == name && a.has_stored_client_secret())),
            "Unrecognized backup credential {key:?}"
        );
    }
    if let Some(sharing) = &mut b.sharing {
        sharing.prepare_backup(&cfg)?;
    }
    for (id, key) in &b.storage_keys {
        anyhow::ensure!(!key.is_empty() && b.sharing.as_ref().is_some_and(|a| a.find(id).is_ok()), "Invalid file storage credential in backup");
    }
    Ok(PreparedImport { bundle: b, cfg, grants, skipped })
}

impl PreparedImport {
    /// Keep this device’s storage connections, policies and credentials untouched.
    pub fn preserving_file_storage(mut self) -> Self {
        self.bundle.sharing = None;
        self.bundle.storage_keys.clear();
        self
    }

    /// Only count entries in this snapshot, excluding storage retained from a legacy restore.
    pub fn account_count(&self) -> usize {
        self.cfg.accounts.len() + self.cfg.dav.len() + self.cfg.local.len()
            + self.bundle.sharing.as_ref().map_or(0, |a| a.storage.len())
    }

    pub fn summary(&self) -> String {
        let b = &self.bundle;
        let cfg = &self.cfg;
        let mut lines = vec![format!(
            "{} accounts, {} standalone calendar or contact accounts, {} local archives.\n{} sign-in tokens and {} saved credentials.",
            cfg.accounts.len(), cfg.dav.len(), cfg.local.len(), self.grants.len(), b.secrets.len())];
        if let Some(sharing) = &b.sharing {
            lines.push(format!("Replace file storage and sharing rules with {} storage accounts and {} secret keys.", sharing.storage.len(), b.storage_keys.len()));
            if sharing.storage.len() > b.storage_keys.len() {
                lines.push("Enter missing keys in File Storage unless already saved on this device.".into());
            }
        } else {
            lines.push("File storage connections, credentials and sharing rules remain unchanged.".into());
        }
        for local in &cfg.local {
            if !local.path.is_dir() { lines.push(format!("Missing local archive: {}", local.path.display())); }
        }
        for acct in cfg.accounts.iter().filter(|a| !a.mail_archived) {
            if let Some(root) = acct.mail_dir.as_deref().map(str::trim).filter(|d| !d.is_empty()).map(crate::expand_home)
                && !root.is_dir() {
                lines.push(format!("Missing mail folder: {}", root.display()));
            }
        }
        lines.extend(self.skipped.iter().cloned());
        lines.join("\n")
    }

    pub fn install(self, paths: &Paths, force: bool) -> Result<(Config, Vec<String>)> {
        install_snapshot(self, paths, force)
    }
}

fn install_snapshot(snapshot: PreparedImport, paths: &Paths, force: bool) -> Result<(Config, Vec<String>)> {
    let PreparedImport { bundle: b, cfg, grants, mut skipped } = snapshot;
    let dir = paths.config_file.parent().context("Missing configuration directory")?;
    crate::platform::permissions::private_dir().recursive(true).create(dir)?;
    let profile = crate::store::verify::profile_lock(paths)?;
    profile.try_lock().context("Stop syncing before restoring accounts")?;
    // Serialize restores that share this configuration and token store.
    let _lock = {
        let dir = crate::platform::filesystem::directory_lock(dir, "restore.lock")?;
        dir.lock()?;
        dir
    };
    let _location = crate::store::rename::restore_location_lock(paths, &cfg)?;
    let file = ConfigEdit::lock(&paths.config_file)?;
    let config = stage(&file.path, b.config.as_bytes())?.into_temp_path();
    let old = match std::fs::read(&file.path) {
        Ok(_) if !force => bail!("{} exists; use --force to replace it (a .bak copy is kept)", paths.config_file.display()),
        Ok(data) => Some(data),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let held = store_key::lock(paths)?;
    if let Some(previous) = old.as_deref().and_then(|data| std::str::from_utf8(data).ok()).and_then(|s| validate_text(s).ok()) {
        let owners = store_key::owners(&previous).chain(store_key::owners(&cfg)).collect::<std::collections::BTreeSet<_>>();
        Inventory::profile(paths, owners)?.preserve(&held)?;
    }
    let mut tokens = crate::oauth::secret_file::Tokens::default();
    for (key, value) in grants {
        tokens.stage(paths, key, value)?;
    }
    crate::store::rename::restore_maildirs(paths, &cfg)?;
    let sharing_file = Storage::file(paths);
    let _sharing_lock = b.sharing.as_ref().map(|_| Accounts::lock(paths)).transpose()?;
    let old_sharing = if b.sharing.is_some() && sharing_file.try_exists()? {
        anyhow::ensure!(force, "File storage settings exist. Use --force to replace them.");
        Some(std::fs::read(&sharing_file)?)
    } else { None };
    let mut keyring = Vec::new();
    let install = || -> Result<(Config, Vec<String>)> {
        for (key, secret) in &b.secrets {
            let (kind, name) = key.split_once(':').context("Invalid credential name in backup")?;
            let legacy = kind == "dav" && !b.scoped_contacts.iter().any(|n| n == name);
            restore_secret(kind, name, secret, legacy, &mut keyring)?;
        }
        tokens.install(|name, token| restore_secret(store_key::KIND, name, token, false, &mut keyring))?;
        if let Some(old) = old {
            let backup = paths.config_file.with_extension("toml.bak");
            stage(&backup, &old)?.persist(&backup)?;
        }
        if let Some(sharing) = &b.sharing {
            for storage in &sharing.storage {
                let name = storage.key(paths);
                if let Some(value) = b.storage_keys.get(&storage.id) {
                    restore_secret("sharing", &name, value, false, &mut keyring)?;
                } else if storage.secret(paths).is_err() {
                    skipped.push(format!("{}: enter the secret key in File Storage.", storage.name));
                }
            }
            if let Some(old) = &old_sharing {
                write_private(&sharing_file.with_extension("json.bak"), old)?;
            }
            write_private(&sharing_file, &serde_json::to_vec(sharing)?)?;
        }
        let publish = if force { config.persist(&file.path) } else { config.persist_noclobber(&file.path) };
        if let Err(error) = publish {
            if b.sharing.is_some() {
                match old_sharing {
                    Some(old) => write_private(&sharing_file, &old)?,
                    None => std::fs::remove_file(&sharing_file)?,
                }
            }
            return Err(error.into());
        }
        Ok((cfg, skipped))
    };
    match install() {
        Ok(result) => Ok(result),
        Err(error) => {
            let mut recovery = Vec::new();
            for (kind, name, previous) in keyring.into_iter().rev() {
                let result = match previous {
                    Some((secret, legacy)) => crate::secrets::set_entry(&kind, &name, &secret, legacy),
                    None => crate::secrets::delete(&kind, &name),
                };
                if let Err(e) = result {
                    recovery.push(format!("keyring entry {kind}:{name}: {e:#}"));
                }
            }
            tokens.rollback(&mut recovery);
            if !recovery.is_empty() {
                return Err(error.context(format!("Credential recovery requires attention: {}", recovery.join(", "))));
            }
            Err(error)
        }
    }
}

type KeyringChange = (String, String, Option<(String, bool)>);

pub(super) fn restore_secret(
    kind: &str, name: &str, secret: &str, legacy: bool,
    changed: &mut Vec<KeyringChange>,
) -> Result<()> {
    let previous = crate::secrets::lookup_entry(kind, name)?;
    crate::secrets::set_entry(kind, name, secret, legacy)?;
    changed.push((kind.into(), name.into(), previous));
    anyhow::ensure!(
        crate::secrets::lookup_entry(kind, name)?.is_some_and(|(v, flag)| v == secret && flag == legacy),
        "Could not verify the restored credential"
    );
    Ok(())
}

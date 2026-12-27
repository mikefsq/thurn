use super::*;
use crate::{private_sync::BackupData, store::Store};
mod setup;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum RestoreMode {
    #[default]
    Setup,
    Recovery,
}

impl RestoreMode {
    pub fn from_recovery(recover: bool) -> Self {
        if recover { Self::Recovery } else { Self::Setup }
    }
}

use crate::sharing::{Accounts, Settings as Storage};

#[derive(Serialize, Deserialize)]
pub(super) struct Bundle {
    pub(super) version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sync: Option<BackupData>,
    pub(super) config: String,
    // This label lives only inside the encrypted payload.
    #[serde(default)]
    pub(super) device: Option<String>,
    // The old tokens, secrets and scoped_contacts fields are intentionally
    // unknown to Serde. Even a legacy restore cannot install a stale grant.
    #[serde(default)]
    pub(super) sharing: Option<Accounts>,
    // Portable storage IDs, never profile-specific keyring names.
    #[serde(default)]
    pub(super) storage_keys: BTreeMap<String, String>,
}

/// Rebuild TOML without device-local credential sources. This also removes
/// comments (which can contain old credentials) and handles inline tables.
fn portable_config(text: &str) -> Result<(String, Config)> {
    validate_text(text)?;
    fn scrub(value: &mut toml::Value) {
        match value {
            toml::Value::Array(items) => items.iter_mut().for_each(scrub),
            toml::Value::Table(table) => {
                for key in ["password", "password_cmd", "token", "token_cmd", "client_secret"] {
                    table.remove(key);
                }
                for (_, child) in table.iter_mut() { scrub(child); }
            }
            _ => {}
        }
    }
    let mut doc: toml::Value = toml::from_str(text)?;
    scrub(&mut doc);
    let config = toml::to_string(&doc)?;
    let cfg = validate_text(&config)?;
    anyhow::ensure!(cfg.plain_passwords().is_empty(), "Account settings still contain credentials");
    Ok((config, cfg))
}

pub fn export(paths: &Paths, file: &Path, passphrase: &str) -> Result<usize> {
    export_with_storage(paths, file, passphrase, false)
}

pub fn export_with_storage(paths: &Paths, file: &Path, passphrase: &str, include_keys: bool) -> Result<usize> {
    let (n, encrypted) = encrypted_backup(paths, passphrase, include_keys)?;
    write_private(file, &encrypted)?;
    Ok(n)
}

pub fn review_setup(paths: &Paths, bytes: &[u8], passphrase: &str) -> Result<PreparedImport> {
    review_bytes(paths, bytes, passphrase, RestoreMode::Setup, true)
}

pub(crate) fn encrypted_backup(paths: &Paths, passphrase: &str, include_keys: bool) -> Result<(usize, Vec<u8>)> {
    encrypt(paths, passphrase, include_keys, None)
}

/// One authenticated file. The account document supplies the profile data,
/// subscriptions and shared configuration. SQLite contributes portable records.
pub(crate) fn encrypted_snapshot(paths: &Paths, db: &Store, passphrase: &str) -> Result<Vec<u8>> {
    let (_, data) = encrypt(paths, passphrase, false, Some(db))?;
    anyhow::ensure!(data.len() <= 16 * 1024 * 1024, "The encrypted backup exceeds 16 MiB");
    Ok(data)
}

pub fn export_snapshot(paths: &Paths, file: &Path, passphrase: &str) -> Result<()> {
    let db = Store::open_index(paths, false)?;
    write_private(file, &encrypted_snapshot(paths, &db, passphrase)?)?;
    Ok(())
}

fn encrypt(paths: &Paths, passphrase: &str, include_keys: bool, db: Option<&Store>) -> Result<(usize, Vec<u8>)> {
    crate::platform::permissions::private_dir().recursive(true).create(&paths.data_dir)?;
    let config_lock = db.map(|_| ConfigEdit::lock(&paths.config_file)).transpose()?;
    let sharing_lock = Accounts::lock(paths)?;
    let text = std::fs::read_to_string(&paths.config_file).context("no config to export")?;
    let (config, cfg) = portable_config(&text)?;
    let mut sharing = Accounts::load(paths)?;
    sharing.prepare_backup(&cfg)?;
    let mut storage_keys = BTreeMap::new();
    if include_keys {
        for storage in &sharing.storage {
            let key = storage.secret(paths).with_context(|| format!("Cannot export the storage key for {}", storage.name))?;
            storage_keys.insert(storage.id.clone(), key.to_string());
        }
    }
    let n = storage_keys.len();
    drop(sharing_lock);
    let sync = db.map(|db| BackupData::capture(db, &cfg)).transpose()?;
    drop(config_lock);
    let version = if sync.is_some() { 5 } else { 4 };
    let device = Some(format!("{} ({})", gethostname::gethostname().to_string_lossy(), std::env::consts::OS));
    let plain = crate::secrets::MasterPassword::new(serde_json::to_string(&Bundle { version, sync, config, device, sharing: Some(sharing), storage_keys })?);
    Ok((n, crate::secrets::seal_backup(passphrase, plain.as_bytes())?))
}

/// Full device recovery for callers explicitly restoring local archive paths.
pub fn import(paths: &Paths, file: &Path, passphrase: &str, force: bool) -> Result<(Config, Vec<String>)> {
    prepare_import(file, passphrase)?.install(paths, force)
}

/// Review and install the same validated snapshot, even if the source file changes.
pub struct PreparedImport {
    bundle: Bundle,
    cfg: Config,
    // Setup uses the receiving device's settings as reviewed. Recovery is independent.
    reviewed_local: Option<setup::Reviewed>,
    reviewed_sync: Option<ReviewedSync>,
}

struct ReviewedSync {
    config: Option<String>,
    records: String,
}

/// Full recovery, including local directories. Interactive imports use review_backup.
pub fn prepare_import(file: &Path, passphrase: &str) -> Result<PreparedImport> {
    prepare(decode(&std::fs::read(file)?, passphrase)?, None, false)
}

fn decode(enc: &[u8], passphrase: &str) -> Result<Bundle> {
    let plain = crate::secrets::open_backup(passphrase, enc).context("Cannot decrypt the account backup")?;
    serde_json::from_slice(&plain).context("Not a Thurn account backup")
}

pub fn review_backup(paths: &Paths, path: &Path, pass: &str, mode: RestoreMode, preserve_storage: bool) -> Result<PreparedImport> {
    review_bytes(paths, &std::fs::read(path)?, pass, mode, preserve_storage)
}

pub(super) fn review_bytes(paths: &Paths, enc: &[u8], pass: &str, mode: RestoreMode, preserve_storage: bool) -> Result<PreparedImport> {
    let setup = (mode == RestoreMode::Setup).then_some(paths);
    let mut review = prepare(decode(enc, pass)?, setup, preserve_storage)?;
    if review.bundle.sync.is_some() {
        let db = Store::open_index(paths, false)?;
        let config = match std::fs::read(&paths.config_file) {
            Ok(bytes) => Some(crate::store::sha_hex(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        review.reviewed_sync = Some(ReviewedSync {
            config,
            records: BackupData::fingerprint(&db, &review.cfg)?,
        });
    }
    Ok(review)
}

#[cfg(test)]
pub(super) fn restore_bundle(paths: &Paths, b: Bundle, force: bool) -> Result<(Config, Vec<String>)> {
    prepare(b, None, false)?.install(paths, force)
}

fn prepare(mut b: Bundle, setup: Option<&Paths>, preserve_storage: bool) -> Result<PreparedImport> {
    anyhow::ensure!(matches!(b.version, 1..=5), "Unsupported backup version {}", b.version);
    anyhow::ensure!((b.version >= 3) == b.sharing.is_some(), "Invalid backup storage section");
    anyhow::ensure!((b.version == 5) == b.sync.is_some(), "Invalid sync backup");
    if let Some(sync) = &b.sync {
        sync.validate()?;
        anyhow::ensure!(b.storage_keys.is_empty(), "Unexpected storage credentials in sync backup");
    }
    let reviewed_local = if let Some(paths) = setup {
        let (config, reviewed) = setup::combine(paths, &b.config)?;
        b.config = config;
        Some(reviewed)
    } else { None };
    // Storage policies and credentials are bound to the source profile's IDs.
    if preserve_storage || setup.is_some() || b.sync.is_some() {
        b.sharing = None;
        b.storage_keys.clear();
    }
    let (config, cfg) = portable_config(&b.config).context("Invalid backup configuration")?;
    b.config = config;
    if let Some(owner) = store_key::owners(&cfg).find(|name| !store_key::safe(name)) {
        bail!("Cannot restore an unsafe account key ({owner:?}). Add the account again in Settings.");
    }
    cfg.validate_transports(None).context("Insecure backup configuration")?;
    if let Some(sharing) = &mut b.sharing {
        sharing.prepare_backup(&cfg)?;
    }
    for (id, key) in &b.storage_keys {
        anyhow::ensure!(!key.is_empty() && b.sharing.as_ref().is_some_and(|a| a.find(id).is_ok()), "Invalid file storage credential in backup");
    }
    Ok(PreparedImport { bundle: b, cfg, reviewed_local, reviewed_sync: None })
}

impl PreparedImport {
    /// Only count imported entries, excluding archives and storage retained locally.
    pub fn account_count(&self) -> usize {
        self.cfg.accounts.len() + self.cfg.dav.len()
            + if self.reviewed_local.is_none() { self.cfg.local.len() } else { 0 }
            + self.bundle.sharing.as_ref().map_or(0, |a| a.storage.len())
    }

    pub fn source_device(&self) -> String {
        self.bundle.device.as_deref().map(|name| name.chars().filter(|c| !c.is_control()).take(128).collect::<String>())
            .filter(|name| !name.trim().is_empty()).unwrap_or_else(|| "Unknown device".into())
    }

    pub fn includes_sync(&self) -> bool { self.bundle.sync.is_some() }

    pub fn summary(&self) -> String {
        let b = &self.bundle;
        let cfg = &self.cfg;
        let mut lines = vec![format!(
            "{} accounts, {} standalone calendar or contact accounts, {} local archives.\nSign-ins stay on this device. Sign in again for new accounts.",
            cfg.accounts.len(), cfg.dav.len(), cfg.local.len())];
        if let Some(sync) = &b.sync {
            lines.push(format!("Includes {} sync records. Matching records will be updated. Other local records stay on this device.", sync.count()));
        } else {
            lines.push("Account settings only. This file contains no sync records.".into());
        }
        let scope = if self.reviewed_local.is_some() {
            "Set up another device. Keep this device’s download limits, polling intervals, service choices, notifications, local archives and mail paths. New accounts use local defaults for downloads."
        } else {
            "Recover this device. Use the backup’s download limits, polling intervals, service choices, notifications, local archives and mail paths."
        };
        lines.insert(0, format!("Backup from {}\n{scope}", self.source_device()));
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
        lines.join("\n")
    }

    pub fn install(self, paths: &Paths, force: bool) -> Result<(Config, Vec<String>)> {
        install_snapshot(self, paths, force)
    }
}

fn install_snapshot(snapshot: PreparedImport, paths: &Paths, force: bool) -> Result<(Config, Vec<String>)> {
    let PreparedImport { bundle: mut b, cfg, reviewed_local, reviewed_sync } = snapshot;
    let mut skipped = Vec::new();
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
    let old = match std::fs::read(&file.path) {
        Ok(_) if !force => bail!("{} exists; use --force to replace it (a .bak copy is kept)", paths.config_file.display()),
        Ok(data) => Some(data),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if let Some(reviewed) = reviewed_local {
        reviewed.verify(paths, old.as_deref())?;
    }
    if let Some(before) = &reviewed_sync {
        anyhow::ensure!(old.as_deref().map(crate::store::sha_hex) == before.config,
            "Local settings changed after preview. Review the backup again.");
    }
    let held = store_key::lock(paths)?;
    if let Some(previous) = old.as_deref().and_then(|data| std::str::from_utf8(data).ok()).and_then(|s| validate_text(s).ok()) {
        let owners = store_key::owners(&previous).chain(store_key::owners(&cfg)).collect::<std::collections::BTreeSet<_>>();
        Inventory::profile(paths, owners)?.preserve(&held)?;
    }
    crate::store::rename::restore_maildirs(paths, &cfg)?;
    let sharing_file = Storage::file(paths);
    let _sharing_lock = b.sharing.as_ref().map(|_| Accounts::lock(paths)).transpose()?;
    let old_sharing = if b.sharing.is_some() && sharing_file.try_exists()? {
        anyhow::ensure!(force, "File storage settings exist. Use --force to replace them.");
        Some(std::fs::read(&sharing_file)?)
    } else { None };
    // Full backups always preserve the receiving device's storage and credentials.
    // Apply records and publish the staged account file together. If SQLite
    // cannot commit after publication, put the previous account file back.
    if let Some(data) = b.sync.take() {
        let db = Store::open_index(paths, false)?;
        let mut published = false;
        let result = db.transaction(|db| {
            if let Some(before) = reviewed_sync {
                anyhow::ensure!(BackupData::fingerprint(db, &cfg)? == before.records,
                    "Local sync data changed after preview. Review the backup again.");
            }
            let unavailable = data.apply(db, &cfg, &mut b.config)?;
            let installed = validate_text(&b.config)?;
            if unavailable > 0 {
                skipped.push(format!("{unavailable} sync records need accounts or collections that are unavailable on this device."));
            }
            if let Some(previous) = &old {
                write_private(&paths.config_file.with_extension("toml.bak"), previous)?;
            }
            let staged = stage(&file.path, b.config.as_bytes())?.into_temp_path();
            if force { staged.persist(&file.path)?; } else { staged.persist_noclobber(&file.path)?; }
            published = true;
            Ok((installed, skipped))
        });
        if published && result.is_err() {
            match old {
                Some(bytes) => write_private(&file.path, &bytes)?,
                None => std::fs::remove_file(&file.path)?,
            }
        }
        return result;
    }
    let config = stage(&file.path, b.config.as_bytes())?.into_temp_path();
    let mut keyring = Vec::new();
    let install = || -> Result<(Config, Vec<String>)> {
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

pub fn check_passphrase(first:&str, again:&str)->Result<(), &'static str>{
    if first.chars().count()<8 {return Err("Enter at least 8 characters");}
    if first!=again {return Err("The passphrases do not match");}
    Ok(())
}

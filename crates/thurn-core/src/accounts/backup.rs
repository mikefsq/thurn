use super::*;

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
}

/// Bundle the config and OAuth tokens in one passphrase-encrypted age file.
pub fn export(paths: &Paths, file: &Path, passphrase: &str) -> Result<usize> {
    let held = store_key::lock(paths)?;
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
    let n = tokens.len() + secrets.len();
    drop(held);
    let plain = serde_json::to_vec(&Bundle { version: 2, config, tokens, secrets, scoped_contacts })?;
    let mut recipient = age::scrypt::Recipient::new(passphrase.to_owned().into());
    if cfg!(test) {
        recipient.set_work_factor(10);
    }
    let enc = age::encrypt(&recipient, &plain)?;
    write_private(file, &enc)?;
    Ok(n)
}

/// Restore credentials and settings from an export. Forced replacement backs up config.toml.
/// Warnings identify stale sign-ins excluded from the restore.
pub fn import(paths: &Paths, file: &Path, passphrase: &str, force: bool) -> Result<(Config, Vec<String>)> {
    let enc = std::fs::read(file)?;
    let plain = age::decrypt(&age::scrypt::Identity::new(passphrase.to_owned().into()), &enc)
        .map_err(|e| anyhow::anyhow!("cannot decrypt {} (wrong passphrase?): {e}", file.display()))?;
    let b: Bundle = serde_json::from_slice(&plain).context("not a thurn-cli export")?;
    restore_bundle(paths, b, force)
}

pub(super) fn restore_bundle(paths: &Paths, mut b: Bundle, force: bool) -> Result<(Config, Vec<String>)> {
    anyhow::ensure!(matches!(b.version, 1 | 2), "Unsupported backup version {}", b.version);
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
    for (name, value) in b.tokens {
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
    let mut tokens = crate::platform::secret_file::Tokens::default();
    for (key, value) in grants {
        tokens.stage(paths, key, value)?;
    }
    crate::store::rename::restore_maildirs(paths, &cfg)?;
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
        if force {
            config.persist(&file.path)?;
        } else {
            config.persist_noclobber(&file.path)?;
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

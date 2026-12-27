//! Clean up sign-ins owned by Thurn. A single filename can be both a Graph
//! token for one legacy key and the primary token for another account.
use crate::oauth::store_key::{self, Key, Inventory};
use crate::{Paths, config::{Config, edit::{ConfigEdit, validate_text}}, secrets};
use anyhow::{Context, Result, ensure};
use std::{collections::HashSet, fs, io::ErrorKind, path::Path};

pub const RETRY: &str =
    "Some saved sign-ins could not be checked or removed. Run thurn-cli db clean to retry.";

type FileId = (crate::platform::filesystem::FileId, (i64, i64));

use crate::platform::filesystem::inspect as identity;

#[derive(Default, PartialEq, Eq)]
pub struct Cleanup {
    files: Vec<(String, FileId)>,
    items: Vec<secrets::Entry>,
    pub shared: Vec<String>,
    pub keyring_unavailable: bool,
    pub files_unavailable: bool,
}

impl Cleanup {
    pub fn len(&self) -> usize {
        self.files.len() + self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|(file, _)| file.as_str())
    }
    pub fn items(&self) -> impl Iterator<Item = (&str, &str)> {
        self.items
            .iter()
            .map(secrets::Entry::key)
    }

    // Use only filenames returned by read_dir. Never build a path from an
    // account key or a keyring attribute. Ignore links and unrelated files.
    fn scan_files(
        &mut self,
        paths: &Paths,
        inv: &Inventory,
        removed: &HashSet<String>,
        sweep: bool,
    ) -> Result<()> {
        #[cfg(windows)]
        if paths.credentials().try_exists()? {
            ensure!(fs::symlink_metadata(paths.credentials())?.is_dir(), "Invalid credential directory");
            for file in fs::read_dir(paths.credentials())? {
                let file = file?;
                let Some(name) = file.file_name().to_str().map(str::to_owned) else { continue };
                if let Some(key) = name.strip_suffix(".json").and_then(Key::parse)
                    && removed.contains(&key.account) && store_key::read(paths, &key)?.is_some() {
                    self.files.push((format!("credentials-v2/{name}"), identity(&file.path(), &file.metadata()?)?));
                }
            }
        }
        let dir = paths.tokens();
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            m => ensure!(m?.is_dir(), "Invalid token directory"),
        }
        for item in fs::read_dir(dir)? {
            let item = item?;
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            let Some(stem) = name
                .strip_suffix(".json")
                .or_else(|| name.strip_suffix(".tmp"))
            else {
                continue;
            };
            let known = match inv.files.get(&Inventory::fold(stem)) {
                Some(None) => { self.shared.push(name); continue; }
                Some(Some(key)) if removed.contains(&key.account) => true,
                None if sweep && store_key::safe(stem) => false,
                _ => continue,
            };
            let meta = item.metadata()?;
            if !meta.is_file() {
                continue;
            }
            // For sign-ins whose index has already been removed, verify the
            // token format instead of treating arbitrary JSON as disposable.
            if !known && !is_token(&item.path(), &meta)? {
                continue;
            }
            self.files.push((name, identity(&item.path(), &meta)?));
        }
        self.files.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(())
    }

    pub fn remove(&self, paths: &Paths, expected_config: &str) -> Result<()> {
        self.remove_locked(paths, expected_config, &store_key::lock(paths)?)
    }

    fn remove_locked(&self, paths: &Paths, expected_config: &str, _held: &store_key::Locked<'_>) -> Result<()> {
        ensure!(
            fs::read_to_string(&paths.config_file)? == expected_config,
            "Settings changed before credential cleanup"
        );
        let mut failed = self.keyring_unavailable || self.files_unavailable;
        for (name, expected) in &self.files {
            let path = if let Some(file) = name.strip_prefix("credentials-v2/") {
                let Some(key) = file.strip_suffix(".json").and_then(Key::parse) else { failed=true; continue };
                ensure!(store_key::read(paths,&key)?.is_some(), "Saved sign-in changed");
                paths.credentials().join(file)
            } else { paths.tokens().join(name) };
            ensure!(fs::symlink_metadata(path.parent().unwrap())?.is_dir(), "Invalid token directory");
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Ok(meta) if meta.is_file() && identity(&path, &meta)? == *expected => {
                    failed |= fs::remove_file(path).is_err();
                }
                _ => failed = true,
            }
        }
        for item in &self.items {
            let (kind,name) = item.key();
            if kind == store_key::KIND {
                ensure!(Key::parse(name).is_some_and(|k| store_key::read(paths,&k).is_ok_and(|e| e.is_some())), "Saved sign-in changed");
            }
        }
        failed |= secrets::delete_entries(&self.items).is_err();
        ensure!(!failed, "{RETRY}");
        Ok(())
    }
}

fn is_token(path: &Path, meta: &fs::Metadata) -> Result<bool> {
    if meta.len() > 1024 * 1024 {
        return Ok(false);
    }
    let file = crate::platform::permissions::open_regular(path)?;
    ensure!(
        crate::platform::filesystem::handle_id(&file)? == identity(path, meta)?.0,
        "Token file changed"
    );
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    Ok(crate::oauth::decode_token(&bytes).is_ok_and(|raw| serde_json::from_slice::<crate::oauth::Token>(raw.as_ref()).is_ok()))
}

/// For direct removal, limit cleanup to one exact key. For maintenance,
/// include valid token files and Thurn keyring items with no remaining rows.
pub fn plan<'a>(
    paths: &Paths,
    cfg: &Config,
    removed: impl IntoIterator<Item = &'a str>,
    sweep: bool,
) -> Cleanup {
    plan_for(paths, cfg, removed, sweep, None)
}

fn plan_for<'a>(paths: &Paths, cfg: &Config, removed: impl IntoIterator<Item = &'a str>,
    sweep: bool, logout: Option<&str>) -> Cleanup {
    let active: HashSet<&str> = store_key::owners(cfg)
        .filter(|key| Some(*key) != logout)
        .chain(cfg.local.iter().map(|a| a.name.as_str()))
        .collect();
    let removed: HashSet<_> = removed.into_iter().filter(|key| !active.contains(key)).collect();
    let mut ids: HashSet<_> = removed.iter().map(|name| crate::config::account_id(name).to_string()).collect();
    for owner in &active { ids.remove(&crate::config::account_id(owner).to_string()); }
    let mut cleanup = Cleanup::default();
    let Ok(inv) = Inventory::profile(paths, active.iter().chain(&removed).copied()) else {
        return Cleanup { files_unavailable: true, ..cleanup };
    };
    cleanup.files_unavailable = cleanup.scan_files(paths, &inv, &ids, sweep).is_err();

    // An isolated profile can opt in to a shared desktop keyring. Its config
    // cannot establish which unrelated desktop items have been orphaned.
    let sweep_keyring = sweep && (paths.standard() || secrets::using_vault());
    match secrets::entries() {
        Ok(entries) => {
            cleanup.items = entries
                .into_iter()
                .filter(|item| {
                    let (kind, name) = item.key();
                    if kind == store_key::KIND {
                        Key::parse(name).is_some_and(|k| ids.contains(&k.account)
                            && store_key::read(paths,&k).is_ok_and(|e| e.is_some()))
                    } else if kind == "oauth" {
                        name.strip_suffix(".json").is_some_and(|stem| match inv.ring.get(stem) {
                            Some(None) => { cleanup.shared.push(name.into()); false }
                            Some(Some(key)) => ids.contains(&key.account),
                            None => sweep_keyring && store_key::safe(stem),
                        })
                    } else if logout.is_some() || matches!(kind, "sharing" | secrets::SYNC_PASSWORD) {
                        false
                    } else if kind == "client_secret" {
                        (sweep_keyring || removed.contains(name))
                            && !cfg.accounts.iter().any(|a| a.name == name && a.has_stored_client_secret())
                    } else {
                        !active.contains(name)
                            && (sweep_keyring || removed.contains(name))
                    }
                })
                .collect();
        }
        Err(_) => cleanup.keyring_unavailable = true,
    }
    cleanup.shared.sort();
    cleanup.shared.dedup();
    cleanup
}

/// Explicit sign-out keeps the account, its local data and its OAuth registration.
pub fn sign_out(paths: &Paths, account: &str) -> Result<Option<&'static str>> {
    let _edit = ConfigEdit::lock(&paths.config_file)?;
    let text = fs::read_to_string(&paths.config_file)?;
    let cfg = validate_text(&text)?;
    let provider = cfg.account(account)?.oauth_provider();
    ensure!(provider.is_some(), "This account does not use OAuth.");
    clear(paths, account, &text, &cfg, provider, true)
}

fn clear(paths: &Paths, account: &str, text: &str, cfg: &Config,
    provider: Option<crate::config::Provider>, logout: bool) -> Result<Option<&'static str>> {
    let held = store_key::lock(paths)?;
    ensure!(fs::read_to_string(&paths.config_file)? == text, "Settings changed before sign-out");
    let cleanup = plan_for(paths, cfg, [account], false, logout.then_some(account));
    let key = Key::primary(account);
    let name = key.name();
    // Consult only entries selected by the ownership check. Graph access
    // caches are local only. Legacy file and keyring copies may coexist.
    let current = cleanup.items().any(|i| i == (store_key::KIND, name.as_str()))
        || cleanup.files().any(|f| f == format!("credentials-v2/{name}.json"));
    let mut tokens = Vec::new();
    if current && let Some(entry) = store_key::read(paths, &key)? {
        tokens.push(entry.token);
    }
    let legacy = format!("{account}.json");
    for file in [true, false] {
        let planned = if file { cleanup.files().any(|f| f == legacy) }
            else { cleanup.items().any(|i| i == ("oauth", legacy.as_str())) };
        if planned && let Ok(Some(token)) = held.legacy_token(&legacy, file) {
            tokens.push(token);
        }
    }
    let warning = crate::oauth::revoke::all(&tokens, provider);
    cleanup.remove_locked(paths, text, &held)?;
    if logout {
        ensure!(store_key::read(paths, &key)?.is_none(), "Could not remove the saved sign-in.");
    }
    Ok(warning)
}

/// A remote failure is advisory. Only unfinished local cleanup needs a retry.
pub fn after_removal(paths: &Paths, account: &str, updated: &str,
    provider: Option<crate::config::Provider>) -> Option<&'static str> {
    let result = validate_text(updated)
        .and_then(|cfg| clear(paths, account, updated, &cfg, provider, false));
    result.unwrap_or_else(|_| {
        log::warn!("{RETRY}");
        Some(RETRY)
    })
}

/// Clear account sign-ins and local passwords while retaining OAuth registration.
pub fn after_local_data_clear(paths: &Paths, account: &str, text: &str,
    provider: Option<crate::config::Provider>) -> Option<&'static str> {
    let result = (|| -> Result<Option<&'static str>> {
        let cfg = validate_text(text)?;
        ensure!(!cfg.account(account)?.enabled, "Disable the account before clearing its credentials.");
        let warning = clear(paths, account, text, &cfg, provider, true)?;
        for kind in ["password", "dav", "cal"] { secrets::delete(kind, account)?; }
        Ok(warning)
    })();
    result.unwrap_or_else(|_| { log::warn!("{RETRY}"); Some(RETRY) })
}

// Both recovery journals require a durable config before advancing, even
// if a previous attempt already replaced the file before a crash.
pub fn publish_removal(file: &ConfigEdit, paths: &Paths, original: &str, updated: &str) -> Result<()> {
    let held = if original != updated { Some(store_key::lock(paths)?) } else { None };
    ensure!(fs::read_to_string(&file.path)? == original, "Settings changed during account removal");
    if let Some(held) = held {
        Inventory::profile(paths, store_key::owners(&validate_text(original)?))?.preserve(&held)?;
        file.write(updated)?;
    }
    crate::platform::filesystem::sync_dir(file.path.parent().context("Missing configuration directory")?)?;
    Ok(())
}

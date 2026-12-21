//! OAuth storage. Lock order: profile/config (when needed), refresh, credentials,
//! vault. Check ownership before reading legacy entries for migration, backup or revocation.
use super::{REFRESH, Token, decode_token};
use crate::{
    Paths,
    config::{Config, account_id},
    platform::{filesystem, permissions},
    secrets,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{ErrorKind, Read},
    path::Path,
};

pub(crate) const KIND: &str = "oauth-v2";
const PURPOSES: [&str; 9] = ["primary", "graph-d", "graph-", "graph-c", "graph-k", "graph-kc", "graph-s", "graph-m", "graph-t"];

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Key {
    pub account: String,
    purpose: String,
}

impl Key {
    pub fn primary(owner: &str) -> Self {
        Self { account: account_id(owner).to_string(), purpose: "primary".into() }
    }

    pub fn graph(&self, tag: &str) -> Result<Self> {
        let purpose = format!("graph-{tag}");
        ensure!(PURPOSES.contains(&purpose.as_str()), "Unknown Graph token scope");
        Ok(Self { account: self.account.clone(), purpose })
    }

    pub fn name(&self) -> String {
        format!("{}-{}", self.account, self.purpose)
    }

    pub fn parse(name: &str) -> Option<Self> {
        let (id, suffix) = name.split_at_checked(36)?;
        let key = Self::primary(id);
        let key = if suffix == "-primary" { key } else { key.graph(suffix.strip_prefix("-graph-")?).ok()? };
        (key.name() == name).then_some(key)
    }

    fn all(owner: &str) -> impl Iterator<Item = Self> {
        let account = account_id(owner).to_string();
        PURPOSES.map(|purpose| Self { account: account.clone(), purpose: purpose.into() }).into_iter()
    }

    fn legacy(&self, owner: &str) -> String {
        if self.purpose == "primary" { owner.to_owned() } else { format!("{owner}.{}", self.purpose) }
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Origin {
    name: String,
    file: bool,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Entry {
    v: u8,
    #[serde(flatten)]
    key: Key,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    pub token: Token,
}

impl Entry {
    pub fn fresh(key: &Key, token: Token) -> Self {
        Self { v: 2, key: key.clone(), origin: None, token }
    }

    pub fn decode(key: &Key, bytes: &[u8]) -> Result<Self> {
        let entry: Self = serde_json::from_slice(bytes).context("Invalid OAuth credentials")?;
        ensure!(entry.v == 2 && &entry.key == key, "Saved sign-in belongs to another account or purpose");
        Ok(entry)
    }
}

pub(crate) fn safe(owner: &str) -> bool {
    !matches!(owner, "" | "." | "..")
        && !owner.contains(['/', '\\', ':'])
        && !owner.chars().any(char::is_control)
        && !crate::maildir::windows_reserved(owner)
}

pub(crate) fn owners(cfg: &Config) -> impl Iterator<Item = &str> {
    cfg.accounts.iter().map(|a| a.name.as_str()).chain(cfg.dav.iter().map(|d| d.name.as_str()))
}

// File ownership and keyring ownership can differ: older/account and account
// both used account.json in the keyring. Be conservative on folded filesystems.
#[derive(Default)]
pub(crate) struct Inventory {
    pub files: BTreeMap<String, Option<Key>>,
    pub ring: BTreeMap<String, Option<Key>>,
}

impl Inventory {
    pub fn new<'a>(owners: impl IntoIterator<Item = &'a str>) -> Self {
        let mut inv = Self::default();
        for owner in owners {
            for key in Key::all(owner) {
                let stem = key.legacy(owner);
                let base = stem.rsplit(['/', '\\']).next().unwrap();
                let unique = safe(owner).then_some(key);
                inv.ring.entry(base.into()).and_modify(|v| *v = None).or_insert(unique.clone());
                if unique.is_some() || owner.contains("..") || owner.starts_with(['/', '\\']) {
                    inv.files.entry(Self::fold(base)).and_modify(|v| *v = None).or_insert(unique);
                }
            }
        }
        inv
    }

    // Once an account is removed an ambiguous legacy name can look unique.
    // Remember those conflicts before publishing a configuration without it.
    pub fn profile<'a>(paths: &Paths, keys: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let mut inv = Self::new(keys);
        if let Some((data, _)) = read_file(&paths.data_dir.join("shared-sign-ins.json"))? {
            let [files, ring]: [Vec<String>; 2] = serde_json::from_slice(&data)?;
            inv.files.extend(files.into_iter().map(|name| (name, None)));
            inv.ring.extend(ring.into_iter().map(|name| (name, None)));
        }
        Ok(inv)
    }

    pub fn preserve(&self, held: &Locked<'_>) -> Result<()> {
        let shared = [&self.files, &self.ring]
            .map(|map| map.iter().filter_map(|(name, key)| key.is_none().then_some(name)).collect::<Vec<_>>());
        if shared.iter().any(|s| !s.is_empty()) {
            let path = held.paths.data_dir.join("shared-sign-ins.json");
            let data = serde_json::to_vec(&shared)?;
            if !read_file(&path)?.is_some_and(|(old, _)| old == data) {
                filesystem::replace_private(&path, &data)?;
                filesystem::sync_dir(&held.paths.data_dir)?;
            }
        }
        Ok(())
    }

    pub fn fold(s: &str) -> String {
        if cfg!(any(windows, target_os = "macos")) { s.to_lowercase() } else { s.into() }
    }
}

fn check_dir(dir: &Path) -> Result<bool> {
    #[cfg(windows)]
    permissions::check_path(dir)?;
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        m => {
            ensure!(m?.is_dir(), "Invalid credential directory");
            Ok(true)
        }
    }
}

fn read_file(path: &Path) -> Result<Option<(Vec<u8>, filesystem::FileId)>> {
    if !check_dir(path.parent().context("Missing credential directory")?)? {
        return Ok(None);
    }
    let file = match permissions::open_regular(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        f => f?,
    };
    let id = filesystem::handle_id(&file)?;
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1024 * 1024, "Oversized OAuth credential");
    Ok(Some((bytes, id)))
}

pub(crate) fn read(paths: &Paths, key: &Key) -> Result<Option<Entry>> {
    #[cfg(unix)]
    {
        let _ = paths;
        secrets::lookup(KIND, &key.name())?.map(|s| Entry::decode(key, s.as_bytes())).transpose()
    }
    #[cfg(windows)]
    {
        read_file(&paths.credentials().join(format!("{}.json", key.name())))?
            .map(|(b, _)| Entry::decode(key, &decode_token(&b)?))
            .transpose()
    }
}

pub(crate) struct Locked<'a> {
    paths: &'a Paths,
    _file: fs::File,
    _refresh: std::sync::MutexGuard<'static, ()>,
}

pub(crate) fn lock(paths: &Paths) -> Result<Locked<'_>> {
    let guard = REFRESH.lock().unwrap_or_else(|e| e.into_inner());
    permissions::private_dir().recursive(true).create(&paths.data_dir)?;
    let file = permissions::signal_file(&paths.data_dir.join("credentials.lock"))?;
    file.lock()?;
    Ok(Locked { paths, _file: file, _refresh: guard })
}

struct Snapshot {
    origin: Origin,
    id: Option<filesystem::FileId>,
    token: Token,
}

impl Locked<'_> {
    fn publish(&self, entry: Entry) -> Result<()> {
        let data = serde_json::to_string(&entry)?;
        #[cfg(unix)]
        secrets::set(KIND, &entry.key.name(), &data)?;
        #[cfg(windows)]
        {
            let dir = self.paths.credentials();
            check_dir(&dir)?;
            filesystem::replace_private(
                &dir.join(format!("{}.json", entry.key.name())),
                &super::encode_token(data.as_bytes())?,
            )?;
            filesystem::sync_dir(&dir)?;
        }
        let check = read(self.paths, &entry.key)?.context("Missing saved OAuth credential")?;
        ensure!(serde_json::to_string(&check)? == data, "Could not verify the saved sign-in");
        Ok(())
    }

    pub fn sign_in(&self, acct: &crate::config::Account, token: Token) -> Result<()> {
        let cfg = crate::accounts::validate_text(&fs::read_to_string(&self.paths.config_file)?)?;
        ensure!(cfg.account(&acct.name)?.auth == acct.auth, "Account settings changed during sign-in");
        // The selected Microsoft user may have changed. No access token
        // minted for the old sign-in may outlive this replacement.
        if acct.is_microsoft() {
            for key in Key::all(&acct.name).skip(1) {
                if read(self.paths, &key)?.is_some() {
                    #[cfg(unix)]
                    secrets::delete(KIND, &key.name())?;
                    #[cfg(windows)]
                    fs::remove_file(self.paths.credentials().join(format!("{}.json", key.name())))?;
                }
            }
        }
        let key = Key::primary(&acct.name);
        let old = read(self.paths, &key)?.map(|e| e.token)
            .filter(|t| t.refresh_token != token.refresh_token);
        // Google revokes the entire project grant, including a fresh token.
        // A concurrent sign-in must not overwrite another browser's result.
        ensure!(old.is_none() || acct.oauth_provider() != Some(crate::config::Provider::Google),
            "Google sign-in changed. Sign out before signing in again.");
        self.publish(Entry::fresh(&key, token))?;
        if let Some(old) = old.filter(|t| t.client_id.is_some()) { super::revoke::grant(&old, None); }
        Ok(())
    }

    pub fn save(&self, key: &Key, token: Token) -> Result<()> {
        // Refuse to overwrite a foreign or damaged entry.
        read(self.paths, key)?;
        self.publish(Entry::fresh(key, token))
    }

    pub(crate) fn legacy_token(&self, name: &str, file: bool) -> Result<Option<Token>> {
        Ok(self.source(name, file)?.map(|s| s.token))
    }

    fn source(&self, name: &str, file: bool) -> Result<Option<Snapshot>> {
        ensure!(name.strip_suffix(".json").is_some_and(safe), "Unsafe legacy token name");
        let (bytes, id) = if file {
            let Some((bytes, id)) = read_file(&self.paths.tokens().join(name))? else { return Ok(None) };
            (bytes, Some(id))
        } else {
            let Some(s) = secrets::lookup("oauth", name)? else { return Ok(None) };
            (s.into_bytes(), None)
        };
        let origin = Origin { name: name.into(), file, sha256: crate::store::sha_hex(&bytes) };
        let token = serde_json::from_slice(decode_token(&bytes)?.as_ref()).context("Invalid legacy sign-in")?;
        Ok(Some(Snapshot { origin, id, token }))
    }

    // Return a fingerprint of the retained source on conflict. Only a migration from this
    // exact location may resume writing the destination.
    fn migrate_one(&self, key: &Key, name: &str, file: bool) -> Result<Option<String>> {
        let Some(src) = self.source(name, file)? else { return Ok(None) };
        let current = read(self.paths, key)?;
        if let Some(ref entry) = current
            && !entry.origin.as_ref().is_some_and(|o| o.name == name && o.file == file)
        {
            return Ok(Some(crate::store::sha_hex(&serde_json::to_vec(&(key, src.origin))?)));
        }
        if current.as_ref().and_then(|e| e.origin.as_ref()) != Some(&src.origin) {
            self.publish(Entry { v: 2, key: key.clone(), origin: Some(src.origin), token: src.token })?;
        }
        let saved = read(self.paths, key)?.context("Missing migrated sign-in")?;
        let Some(latest) = self.source(name, file)? else { return Ok(None) };
        ensure!(
            latest.id == src.id
                && saved.origin == Some(latest.origin)
                && serde_json::to_vec(&saved.token)? == serde_json::to_vec(&latest.token)?,
            "Sign-in changed during migration. Kept the previous copy"
        );
        if file {
            fs::remove_file(self.paths.tokens().join(name))?;
        } else {
            secrets::delete("oauth", name)?;
        }
        Ok(None)
    }

    pub fn backup(&self, cfg: &Config) -> Result<BTreeMap<String, String>> {
        let inv = Inventory::profile(self.paths, owners(cfg))?;
        let mut out = BTreeMap::new();
        for owner in owners(cfg) {
            for key in Key::all(owner) {
                let token = if let Some(current) = read(self.paths, &key)? {
                    current.token
                } else {
                    let stem = key.legacy(owner);
                    let name = format!("{stem}.json");
                    let mut src = None;
                    if inv.files.get(&Inventory::fold(&stem)).and_then(Option::as_ref) == Some(&key) {
                        src = self.source(&name, true)?;
                    }
                    #[cfg(unix)]
                    if src.is_none() && inv.ring.get(&stem).and_then(Option::as_ref) == Some(&key) {
                        src = self.source(&name, false)?;
                    }
                    let Some(src) = src else { continue };
                    src.token
                };
                out.insert(key.name(), serde_json::to_string(&Entry::fresh(&key, token))?);
            }
        }
        Ok(out)
    }

    pub fn load(&self, owner: &str, key: &Key) -> Result<Token> {
        if let Some(entry) = read(self.paths, key)? {
            return Ok(entry.token);
        }
        let cfg = crate::accounts::validate_text(&fs::read_to_string(&self.paths.config_file)?)?;
        let inv = Inventory::profile(self.paths, owners(&cfg))?;
        let stem = key.legacy(owner);
        let name = format!("{stem}.json");
        if inv.files.get(&Inventory::fold(&stem)).and_then(Option::as_ref) == Some(key) {
            self.migrate_one(key, &name, true)?;
        }
        #[cfg(unix)]
        if read(self.paths, key)?.is_none() && inv.ring.get(&stem).and_then(Option::as_ref) == Some(key) {
            self.migrate_one(key, &name, false)?;
        }
        Ok(read(self.paths, key)?.with_context(|| crate::sync::retry::SignInRequired(
            "Sign in again to store this account’s sign-in separately".into()))?.token)
    }
}

/// Called after vault unlock and profile recovery, before starting sync. A
/// failed migration must leave offline mail and other accounts available.
pub fn migrate(paths: &Paths) -> Result<Vec<String>> {
    // A Graph test uses its supplied token. Reject malformed overrides before
    // inventorying the profile, even if sync hasn't made its first request.
    if crate::graph::client::fixture_token()?.is_some() {
        return Ok(Vec::new());
    }
    let held = lock(paths)?;
    let cfg = crate::accounts::validate_text(&fs::read_to_string(&paths.config_file)?)?;
    let inv = Inventory::profile(paths, owners(&cfg))?;
    inv.preserve(&held)?;
    let mut problems = BTreeSet::new();
    // Remember only hashes of retained sources. Refreshing the active token
    // must not repeat the warning. These hashes never authorize a deletion.
    let notices = paths.data_dir.join("sign-in-notices.json");
    let previous: BTreeSet<String> = read_file(&notices).ok().flatten()
        .and_then(|(bytes, _)| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    let mut retained = BTreeSet::new();
    let mut migrate = |name: &str, file: bool| {
        let Some(stem) = name.strip_suffix(".json") else { return };
        let key = if file { inv.files.get(&Inventory::fold(stem)) } else { inv.ring.get(stem) };
        let Some(Some(key)) = key else { return };
        let label = || cfg.account_label(cfg.account_key(&key.account).unwrap_or(&key.account));
        match held.migrate_one(key, name, file) {
            Ok(None) => (),
            Ok(Some(id)) => {
                if !previous.contains(&id) {
                    problems.insert(format!("{}: Using the current sign-in. Kept an older copy for recovery.", label()));
                }
                retained.insert(id);
            }
            Err(e) => { problems.insert(format!("Could not migrate sign-in for {}. {e}", label())); }
        }
    };
    if check_dir(&paths.tokens())? {
        for item in fs::read_dir(paths.tokens())? {
            if let Some(name) = item?.file_name().to_str() {
                migrate(name, true);
            }
        }
    }
    #[cfg(unix)]
    if cfg.accounts.iter().any(|a| matches!(a.auth, crate::config::Auth::Oauth2 { .. })) || !cfg.dav.is_empty() {
        for item in secrets::entries()? {
            let (kind, name) = item.key();
            if kind == "oauth" {
                migrate(name, false);
            }
        }
    }
    for acct in &cfg.accounts {
        let owner = acct.name.as_str();
        if (!safe(owner) || inv.ring.get(owner) == Some(&None) || inv.files.get(&Inventory::fold(owner)) == Some(&None))
            && matches!(acct.auth, crate::config::Auth::Oauth2 { .. })
            && read(paths, &Key::primary(owner))?.is_none()
        {
            problems.insert(format!("{}: Sign in again to store this account’s sign-in separately", acct.label()));
        }
    }
    if previous != retained && filesystem::replace_private(&notices, &serde_json::to_vec(&retained)?).is_err() {
        log::warn!("Could not save sign-in notification history");
    }
    Ok(problems.into_iter().collect())
}

#[cfg(test)]
mod tests;

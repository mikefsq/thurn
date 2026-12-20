use super::*;

pub(super) fn read_config_text(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(initial_config()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn validate_text(text: &str) -> Result<Config> {
    let cfg: Config = toml::from_str(text).context("the resulting config would be invalid")?;
    // Recovery, removal and offline maintenance must work on older profiles.
    Config::validate_structure(&cfg)?;
    Ok(cfg)
}

pub(super) fn validate_edit(path: &Path, text: &str) -> Result<Config> {
    let cfg = validate_text(text)?;
    if cfg.validate_transports(None).is_err() {
        let previous = validate_text(&read_config_text(path)?)?;
        cfg.validate_transports(Some(&previous))?;
    }
    Ok(cfg)
}

/// Only config edits follow leaf symlinks. Never follow links for private stores.
pub(crate) fn config_target(path: &Path) -> Result<std::path::PathBuf> {
    match path.symlink_metadata() {
        Ok(m) if m.is_symlink() => path.canonicalize().context("Cannot resolve configuration link"),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(path.to_owned()),
    }
}

/// Lock a stable sidecar, since each save replaces the configuration inode.
pub(crate) struct ConfigEdit {
    pub(crate) path: std::path::PathBuf,
    _lock: std::fs::File,
}

impl ConfigEdit {
    pub(crate) fn lock(path: &Path) -> Result<Self> {
        use crate::platform::permissions;
        let target = config_target(path)?;
        if target != path {
            let meta = permissions::open_regular(&target)?.metadata()?;
            anyhow::ensure!(!meta.permissions().readonly(), "Linked configuration is read-only");
        }
        permissions::private_dir().recursive(true).create(target.parent().context("Missing configuration directory")?)?;
        let mut sidecar = target.as_os_str().to_owned();
        sidecar.push(".lock");
        let lock = permissions::signal_file(Path::new(&sidecar))?;
        lock.lock()?;
        Ok(Self { path: target, _lock: lock })
    }

    // Include services borrowing this sign-in, but never change another
    // provider's settings or a service using its own explicit password.
    pub(crate) fn disable_denied(&self, owner: &str, contacts: bool, calendar: bool, tasks: bool) -> Result<()> {
        let mut doc = self.document()?;
        for section in ["account", "dav"] {
            let Some(entries) = doc.get_mut(section).and_then(|a| a.as_array_of_tables_mut()) else { continue };
            for entry in entries.iter_mut() {
                let linked = |d: &dyn toml_edit::TableLike| d.get("oauth_account").and_then(|v| v.as_str()) == Some(owner);
                if section == "dav" {
                    if linked(entry) && (if entry["kind"].as_str() == Some("carddav") { contacts } else { calendar }) {
                        entry["enabled"] = toml_edit::value(false);
                    }
                    continue;
                }
                let own = account_key(entry) == Some(owner);
                if own && tasks { entry["tasks_enabled"] = toml_edit::value(false); }
                for (name, denied) in [("dav", contacts), ("cal", calendar)] {
                    if denied && let Some(d) = entry.get_mut(name).and_then(|v| v.as_table_like_mut())
                        && (linked(d) || own && !["oauth_account", "password", "password_cmd"].iter().any(|k| d.contains_key(k))) {
                        d.insert("enabled", toml_edit::value(false));
                    }
                }
            }
        }
        self.save(&doc.to_string())?;
        Ok(())
    }

    fn document(&self) -> Result<toml_edit::DocumentMut> {
        read_config_text(&self.path)?.parse().context("the current config doesn't parse; fix it first")
    }

    fn open(path: &Path) -> Result<(Self, toml_edit::DocumentMut)> {
        let file = Self::lock(path)?;
        let doc = file.document()?;
        Ok((file, doc))
    }

    fn save(&self, text: &str) -> Result<Config> {
        let cfg = validate_edit(&self.path, text)?;
        self.write(text)?;
        Ok(cfg)
    }

    pub(crate) fn write(&self, text: &str) -> Result<()> {
        write_private(&self.path, text.as_bytes())?;
        Ok(())
    }

    // Both recovery journals require a durable config before advancing, even
    // if a previous attempt already replaced the file before a crash.
    pub(crate) fn publish_removal(&self, paths: &Paths, original: &str, updated: &str) -> Result<()> {
        let held = if original != updated { Some(store_key::lock(paths)?) } else { None };
        anyhow::ensure!(std::fs::read_to_string(&self.path)? == original, "Settings changed during account removal");
        if let Some(held) = held {
            Inventory::profile(paths, store_key::owners(&validate_text(original)?))?.preserve(&held)?;
            self.write(updated)?;
        }
        crate::platform::filesystem::sync_dir(self.path.parent().context("Missing configuration directory")?)?;
        Ok(())
    }
}

/// Edit a private working copy and validate it before replacing the active file.
pub fn edit_config(path: &Path, edit: impl FnOnce(&Path) -> Result<()>) -> Result<bool> {
    let original = read_config_text(path)?;
    let draft = stage(path, original.as_bytes())?;
    edit(draft.path())?;
    let edited = std::fs::read_to_string(draft.path())?;
    if edited == original {
        return Ok(false);
    }
    let file = ConfigEdit::lock(path)?;
    anyhow::ensure!(read_config_text(&file.path)? == original, "configuration changed while editing; reopen the editor");
    file.save(&edited)?;
    Ok(true)
}

#[cfg(test)]
pub(super) fn check_and_write(path: &Path, text: &str) -> Result<Config> {
    ConfigEdit::lock(path)?.save(text)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    List(Vec<String>),
    Remove,
}

pub(crate) fn account_key(table: &toml_edit::Table) -> Option<&str> {
    table.get("id").or_else(|| table.get("name"))?.as_str()
}

/// An empty account name selects top-level preferences.
pub(crate) fn find_account<'a>(doc: &'a mut toml_edit::DocumentMut, name: &str) -> Result<&'a mut toml_edit::Table> {
    if name.is_empty() {
        return Ok(doc.as_table_mut());
    }
    let list = ["account", "dav", "local"]
        .into_iter()
        .find(|k| doc.get(k).and_then(|a| a.as_array_of_tables()).is_some_and(|a| a.iter().any(|t| account_key(t) == Some(name))))
        .with_context(|| format!("no account named {name:?}"))?;
    doc.get_mut(list)
        .and_then(|a| a.as_array_of_tables_mut())
        .and_then(|a| a.iter_mut().find(|t| account_key(t) == Some(name)))
        .with_context(|| format!("no account named {name:?}"))
}

/// Standalone DAV services use a separate `[[dav]]` entry.
#[derive(Default, Clone, Debug)]
pub struct DavSpec {
    pub mail_accounts: Option<Vec<String>>,
    pub name: String,
    /// "carddav" or "caldav"
    pub kind: String,
    pub url: String,
    pub user: String,
    pub password: Option<String>,
    pub password_cmd: Option<String>,
    /// Use this (Google) mail account's sign-in.
    pub oauth_account: Option<String>,
}

pub fn add_local(paths: &Paths, name: &str, directory: &Path) -> Result<Config> {
    let path = directory.canonicalize().context("Open the Maildir folder")?;
    crate::store::local::validate_root(paths, &path)?;
    register_local(paths, name, &path, false)
}

/// Initialize a new or empty directory as a private Maildir and attach it.
pub fn create_local(paths: &Paths, name: &str, directory: &Path) -> Result<Config> {
    anyhow::ensure!(directory.is_absolute(), "Choose a folder or enter its full path");
    let path = if directory.try_exists()? {
        directory.canonicalize()?
    } else {
        let parent = directory.parent().context("Choose a folder for the archive")?;
        parent.canonicalize().context("Choose an existing parent folder")?
            .join(directory.file_name().context("Enter a name for the archive folder")?)
    };
    crate::store::local::validate_location(paths, &path)?;
    register_local(paths, name, &path, true)
}

fn register_local(paths: &Paths, name: &str, path: &Path, create: bool) -> Result<Config> {
    let store = crate::store::Store::open(paths)?;
    let (file, mut doc) = ConfigEdit::open(&paths.config_file)?;
    let mut table = toml_edit::Table::new();
    table["id"] = toml_edit::value(uuid::Uuid::new_v4().to_string());
    table["display_name"] = toml_edit::value(name.trim());
    table["path"] = toml_edit::value(path.to_str().context("Maildir path must be UTF-8")?);
    doc.entry("local").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()))
        .as_array_of_tables_mut().context("expected [[local]]")?.push(table);
    let cfg = validate_text(&doc.to_string())?;
    store.check_local_source(cfg.local.last().unwrap())?;
    let mut created = Vec::new();
    let result = (|| -> Result<()> {
        if create {
            let dir = crate::platform::permissions::private_dir();
            if path.try_exists()? {
                anyhow::ensure!(path.is_dir() && path.read_dir()?.next().is_none(), "Choose an empty folder or enter a new folder path");
            } else {
                dir.create(path).context("Create the archive folder")?;
                created.push(path.to_owned());
            }
            for sub in ["cur", "new", "tmp"] {
                let child = path.join(sub);
                dir.create(&child).with_context(|| format!("Create Maildir directory {sub}"))?;
                created.push(child);
            }
        }
        file.write(&doc.to_string())
    })();
    if let Err(error) = result {
        for dir in created.iter().rev() {
            // A delivery made during setup belongs to the user.
            let _ = std::fs::remove_dir(dir);
        }
        return Err(error);
    }
    Ok(cfg)
}

pub fn add_dav(config_file: &Path, spec: &DavSpec) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let mut t = toml_edit::Table::new();
    t["id"] = toml_edit::value(uuid::Uuid::new_v4().to_string());
    t["display_name"] = toml_edit::value(spec.name.trim());
    t["kind"] = toml_edit::value(spec.kind.as_str());
    t["url"] = toml_edit::value(spec.url.trim());
    t["user"] = toml_edit::value(spec.user.trim());
    if let Some(c) = spec.password_cmd.as_deref().filter(|p| !p.is_empty()) {
        t["password_cmd"] = toml_edit::value(c);
    }
    if let Some(o) = spec.oauth_account.as_deref().filter(|p| !p.is_empty()) {
        t["oauth_account"] = toml_edit::value(o);
    }
    if let Some(names) = &spec.mail_accounts {
        let accounts: toml_edit::Array = names.iter().map(String::as_str).collect();
        t["mail_accounts"] = toml_edit::value(accounts);
    }
    match doc.entry("dav").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default())) {
        toml_edit::Item::ArrayOfTables(a) => a.push(t),
        _ => bail!("dav is not a list of [[dav]] sections"),
    }
    if let Some(pw) = spec.password.as_deref().filter(|p| !p.is_empty() && spec.password_cmd.as_deref().is_none_or(str::is_empty)) {
        let key = validate_edit(&file.path, &doc.to_string())?.dav.last().unwrap().name.clone();
        return publish_credential("password", &key, pw, || file.save(&doc.to_string()));
    }
    file.save(&doc.to_string())
}

/// Apply path-based edits and validate the resulting configuration before writing. Numeric
/// segments select entries such as identities.
pub fn update(config_file: &Path, account: &str, edits: &[(Vec<&str>, Value)]) -> Result<Config> {
    update_locked(&ConfigEdit::lock(config_file)?, account, edits)
}

pub(super) fn update_locked(file: &ConfigEdit, account: &str, edits: &[(Vec<&str>, Value)]) -> Result<Config> {
    apply_edits(file, account, edits, None, &[])
}

/// Save the account pane, including its credentials and optional sharing rule.
pub fn update_settings(paths: &Paths, account: &str, edits: &[(Vec<&str>, Value)],
    rule: Option<&crate::sharing::RuleChange>, passwords: &[(&str, String)]) -> Result<Config> {
    let file = ConfigEdit::lock(&paths.config_file)?;
    apply_edits(&file, account, edits, rule.map(|r| (paths,r)), passwords)
}

fn apply_edits(file: &ConfigEdit, account: &str, edits: &[(Vec<&str>, Value)],
    rule: Option<(&Paths, &crate::sharing::RuleChange)>, passwords: &[(&str, String)]) -> Result<Config> {
    let mut doc = file.document()?;
    let acct = find_account(&mut doc, account)?;
    let had_secret = acct.get("auth").and_then(|auth| auth.get("client_secret_stored"))
        .and_then(|v| v.as_bool()) == Some(true);
    let mut secret = None;
    let mut reset_secret = false;
    for (path, value) in edits {
        if !account.is_empty() {
            anyhow::ensure!(!matches!(path.as_slice(), ["name"] | ["id"] | ["maildir_name"]), "Use the Maildir rename action to change storage");
            if path.as_slice() == ["display_name"] {
                anyhow::ensure!(matches!(value, Value::Str(v) if !v.trim().is_empty()), "Enter an account display name");
            }
        }
        let (last, parents) = path.split_last().context("empty setting path")?;
        // A numeric path segment selects an entry in a TOML array of tables.
        let mut table: &mut dyn toml_edit::TableLike = acct;
        let mut k = 0;
        while k < parents.len() {
            let seg = parents[k];
            let item = table.entry(seg).or_insert_with(|| {
                let mut t = toml_edit::Table::new();
                t.set_implicit(false);
                toml_edit::Item::Table(t)
            });
            table = match item {
                toml_edit::Item::Table(t) => {
                    k += 1;
                    t
                }
                toml_edit::Item::Value(toml_edit::Value::InlineTable(t)) => {
                    k += 1;
                    t
                }
                toml_edit::Item::ArrayOfTables(a) => {
                    let idx: usize = parents.get(k + 1).and_then(|n| n.parse().ok()).with_context(|| format!("{seg}: which one?"))?;
                    k += 2;
                    a.get_mut(idx).with_context(|| format!("no {seg} number {idx}"))?
                }
                _ => bail!("{seg} is not a section"),
            };
        }
        match path.as_slice() {
            ["auth", "client_secret_stored"] => bail!("The credential store manages this field."),
            ["auth", "client_secret"] => {
                secret = match value {
                    Value::Str(s) => Some(s.as_str()),
                    Value::Remove => None,
                    _ => bail!("Invalid OAuth client secret."),
                };
                reset_secret = true;
                continue;
            }
            ["auth"] if matches!(value, Value::Remove) => {
                secret = None;
                reset_secret = true;
            }
            ["auth", "client_id" | "provider"] => {
                let old = table.get(last).and_then(|v| v.as_str());
                reset_secret |= !matches!(value, Value::Str(v) if old == Some(v.as_str()));
            }
            _ => {}
        }
        let item = match value {
            Value::Remove => {
                table.remove(last);
                continue;
            }
            Value::Str(v) => toml_edit::value(v.as_str()),
            Value::Int(v) => toml_edit::value(*v),
            Value::Float(v) => toml_edit::value(*v),
            Value::Bool(v) => toml_edit::value(*v),
            Value::List(v) => {
                let mut arr = toml_edit::Array::new();
                for x in v {
                    arr.push(x.as_str());
                }
                toml_edit::value(arr)
            }
        };
        table.insert(last, item);
    }
    if reset_secret && let Some(auth) = acct.get_mut("auth").and_then(|a| a.as_table_like_mut()) {
        auth.remove("client_secret");
        auth.remove("client_secret_stored");
        if secret.is_some() {
            auth.insert("client_secret_stored", toml_edit::value(true));
        }
    }
    let text = doc.to_string();
    let checked = validate_edit(&file.path, &text)?;
    let publish = || keyring::publish_passwords(&file.path, account, passwords, || {
        let owner = secret.map(|_| checked.account(account).cloned()).transpose()?;
        let write = || {
            if !edits.is_empty() { file.write(&text)?; }
            Ok(checked)
        };
        match (owner, secret) {
            (Some(owner), Some(secret)) => publish_client_secret(&owner, secret, write),
            _ => write(),
        }
    });
    let cfg = match rule {
        Some((paths, change)) => crate::sharing::Accounts::with_rule(paths, account, change, publish)?,
        None => publish()?,
    };
    if reset_secret && secret.is_none() && had_secret && crate::secrets::delete("client_secret", account).is_err() {
        log::warn!("Could not remove the previous OAuth client secret. Unlock secure storage and run thurn-cli db clean.");
    }
    Ok(cfg)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Leaf {
    Str,
    Int,
    Float,
    Bool,
    List,
}

/// Read the editable values for a settings form once, including fields with implicit defaults.
#[derive(Default)]
pub struct AccountSettings(toml_edit::Table);

impl AccountSettings {
    pub fn read(config_file: &Path, account: &str) -> Result<Self> {
        let mut doc: toml_edit::DocumentMut = read_config_text(config_file)?.parse()?;
        Ok(Self(std::mem::take(find_account(&mut doc, account)?)))
    }

    /// Settings should never need to load a saved client secret into a widget.
    pub fn has_client_secret(&self) -> bool {
        self.0.get("auth").is_some_and(|auth| {
            auth.get("client_secret").and_then(|s| s.as_str()).is_some_and(|s| !s.is_empty())
                || auth.get("client_secret_stored").and_then(|v| v.as_bool()) == Some(true)
        })
    }

    /// Nested settings, excluding arrays of tables such as identities.
    pub fn leaves(&self) -> Vec<(Vec<String>, Leaf)> {
        fn walk(t: &dyn toml_edit::TableLike, at: &mut Vec<String>, out: &mut Vec<(Vec<String>, Leaf)>) {
            for (k, item) in t.iter() {
                at.push(k.to_string());
                match item {
                    toml_edit::Item::Table(t) => walk(t, at, out),
                    toml_edit::Item::Value(toml_edit::Value::InlineTable(t)) => walk(t, at, out),
                    toml_edit::Item::Value(v) => {
                        let leaf = match v {
                            toml_edit::Value::Integer(_) => Leaf::Int,
                            toml_edit::Value::Float(_) => Leaf::Float,
                            toml_edit::Value::Boolean(_) => Leaf::Bool,
                            toml_edit::Value::Array(_) => Leaf::List,
                            _ => Leaf::Str,
                        };
                        out.push((at.clone(), leaf));
                    }
                    _ => {}
                }
                at.pop();
            }
        }
        let mut out = vec![];
        walk(&self.0, &mut vec![], &mut out);
        out
    }

    /// Display a scalar without quotes and join list entries with commas.
    pub fn get(&self, path: &[&str]) -> Option<String> {
        let mut item: &toml_edit::Item = self.0.get(path.first()?)?;
        let mut k = 1;
        while k < path.len() {
            item = match item {
                toml_edit::Item::ArrayOfTables(a) => {
                    let t = a.get(path[k].parse().ok()?)?;
                    k += 1;
                    t.get(path.get(k)?)?
                }
                other => other.get(path[k])?,
            };
            k += 1;
        }
        Some(match item.as_value()? {
            toml_edit::Value::String(s) => s.value().clone(),
            toml_edit::Value::Array(a) => a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "),
            v => v.to_string().trim().to_string(),
        })
    }
}

pub fn leaves(config_file: &Path, account: &str) -> Vec<(Vec<String>, Leaf)> {
    AccountSettings::read(config_file, account).map(|s| s.leaves()).unwrap_or_default()
}

pub fn get(config_file: &Path, account: &str, path: &[&str]) -> Option<String> {
    AccountSettings::read(config_file, account).ok()?.get(path)
}

pub fn add_identity(config_file: &Path, account: &str, address: &str, name: Option<&str>) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let acct = find_account(&mut doc, account)?;
    let mut t = toml_edit::Table::new();
    t["address"] = toml_edit::value(address);
    if let Some(n) = name.filter(|n| !n.is_empty()) {
        t["name"] = toml_edit::value(n);
    }
    match acct.entry("identity").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default())) {
        toml_edit::Item::ArrayOfTables(a) => a.push(t),
        _ => bail!("identity is not a list"),
    }
    file.save(&doc.to_string())
}

fn signatures_mut(doc: &mut toml_edit::DocumentMut) -> Result<&mut toml_edit::ArrayOfTables> {
    match doc.entry("signature").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default())) {
        toml_edit::Item::ArrayOfTables(a) => Ok(a),
        _ => bail!("signature is not a list of [[signature]] sections"),
    }
}

/// Update signature references on all identities. Removing a signature clears those references.
fn rename_signature_refs(doc: &mut toml_edit::DocumentMut, from: &str, to: Option<&str>) {
    let Some(accts) = doc.get_mut("account").and_then(|a| a.as_array_of_tables_mut()) else { return };
    for a in accts.iter_mut() {
        let Some(ids) = a.get_mut("identity").and_then(|i| i.as_array_of_tables_mut()) else { continue };
        for id in ids.iter_mut() {
            if id.get("use_signature").and_then(|v| v.as_str()) == Some(from) {
                match to {
                    Some(n) => id["use_signature"] = toml_edit::value(n),
                    None => {
                        id.remove("use_signature");
                    }
                }
            }
        }
    }
}

/// Preserve configured signature order.
pub fn signature_names(cfg: &Config) -> Vec<String> {
    cfg.signatures.iter().map(|s| s.name.clone()).collect()
}

/// Choose an unused name for the new signature.
pub fn add_signature(config_file: &Path) -> Result<(Config, String)> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let sigs = signatures_mut(&mut doc)?;
    let name = (1..).map(|n| if n == 1 { "Signature".to_string() } else { format!("Signature {n}") }).find(|n| !sigs.iter().any(|t| t.get("name").and_then(|v| v.as_str()) == Some(n.as_str()))).unwrap();
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(name.as_str());
    t["text"] = toml_edit::value("");
    sigs.push(t);
    Ok((file.save(&doc.to_string())?, name))
}

/// Renaming a signature updates every identity that uses it. Absent HTML selects plain text.
pub fn set_signature(config_file: &Path, old_name: &str, name: &str, text: &str, html: Option<&str>) -> Result<Config> {
    let name = name.trim();
    if name.is_empty() {
        bail!("give the signature a name");
    }
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let sigs = signatures_mut(&mut doc)?;
    if name != old_name && sigs.iter().any(|t| t.get("name").and_then(|v| v.as_str()) == Some(name)) {
        bail!("there is already a signature named {name:?}");
    }
    let t = sigs.iter_mut().find(|t| t.get("name").and_then(|v| v.as_str()) == Some(old_name)).with_context(|| format!("no signature named {old_name:?}"))?;
    t["name"] = toml_edit::value(name);
    t["text"] = toml_edit::value(text);
    match html {
        Some(h) => t["html"] = toml_edit::value(h),
        None => {
            t.remove("html");
        }
    }
    if name != old_name {
        rename_signature_refs(&mut doc, old_name, Some(name));
    }
    file.save(&doc.to_string())
}

/// Clear references from identities when deleting their signature.
pub fn remove_signature(config_file: &Path, name: &str) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    signatures_mut(&mut doc)?.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
    if doc.get("signature").and_then(|a| a.as_array_of_tables()).is_some_and(|a| a.is_empty()) {
        doc.remove("signature");
    }
    rename_signature_refs(&mut doc, name, None);
    file.save(&doc.to_string())
}

/// Migrate inline identity signatures to named entries. Return whether the config changed.
pub fn migrate_signatures(config_file: &Path) -> Result<bool> {
    if !config_file.try_exists()? { return Ok(false) }
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let mut taken: Vec<String> = doc
        .get("signature")
        .and_then(|a| a.as_array_of_tables())
        .map(|a| a.iter().filter_map(|t| t.get("name").and_then(|v| v.as_str()).map(str::to_string)).collect())
        .unwrap_or_default();
    let mut moved = vec![];
    let mut changed = false;
    if let Some(accts) = doc.get_mut("account").and_then(|a| a.as_array_of_tables_mut()) {
        for a in accts.iter_mut() {
            let Some(ids) = a.get_mut("identity").and_then(|i| i.as_array_of_tables_mut()) else { continue };
            for id in ids.iter_mut() {
                let text = id.get("signature").and_then(|v| v.as_str()).map(str::to_string);
                let html = id.get("signature_html").and_then(|v| v.as_str()).map(str::to_string);
                changed |= id.remove("signature").is_some();
                changed |= id.remove("signature_html").is_some();
                let Some(text) = text.filter(|t| !t.trim().is_empty()) else { continue };
                // Share one signature entry across identities with identical signatures.
                if let Some((n, _, _)) = moved.iter().find(|(_, t, h): &&(String, String, Option<String>)| *t == text && *h == html) {
                    id["use_signature"] = toml_edit::value(n.as_str());
                    continue;
                }
                let base = id.get("name").and_then(|v| v.as_str()).filter(|n| !n.is_empty()).or(id.get("address").and_then(|v| v.as_str())).unwrap_or("Signature").to_string();
                let name = (1..).map(|n| if n == 1 { base.clone() } else { format!("{base} {n}") }).find(|n| !taken.contains(n)).unwrap();
                taken.push(name.clone());
                id["use_signature"] = toml_edit::value(name.as_str());
                moved.push((name, text, html));
            }
        }
    }
    if moved.is_empty() {
        if changed {
            file.save(&doc.to_string())?;
        }
        return Ok(false);
    }
    let sigs = signatures_mut(&mut doc)?;
    for (name, text, html) in moved {
        let mut t = toml_edit::Table::new();
        t["name"] = toml_edit::value(name.as_str());
        t["text"] = toml_edit::value(text.as_str());
        if let Some(h) = html {
            t["html"] = toml_edit::value(h.as_str());
        }
        sigs.push(t);
    }
    file.save(&doc.to_string())?;
    Ok(true)
}

/// Replace a saved search with the same name, or append a new one.
pub fn add_search(config_file: &Path, name: &str, query: &str) -> Result<Config> {
    write_search(config_file, Some(name), name, query, None, true)
}

/// Create or edit a named search without overwriting a different search.
pub fn save_search(path: &Path, previous: Option<&str>, name: &str, query: &str, folder: Option<&str>) -> Result<Config> {
    write_search(path, previous, name, query, folder, false)
}

fn write_search(path: &Path, previous: Option<&str>, name: &str, query: &str, folder: Option<&str>, upsert: bool) -> Result<Config> {
    anyhow::ensure!(!name.trim().is_empty() && !query.trim().is_empty(), "Enter a name and search terms.");
    let (file, mut doc) = ConfigEdit::open(path)?;
    let a = search_entries(&mut doc, folder)?;
    let index = |key: &str| a.iter().position(|t| t.get("name").and_then(|v| v.as_str()) == Some(key));
    let old = previous.and_then(index);
    anyhow::ensure!(upsert || previous.is_none() || old.is_some(), "That search no longer exists.");
    anyhow::ensure!(index(name).is_none() || previous == Some(name), "A search with that name already exists.");
    let i = old.unwrap_or_else(|| { a.push(toml_edit::Table::new()); a.len() - 1 });
    let t = a.get_mut(i).unwrap();
    t["name"] = toml_edit::value(name);
    t["query"] = toml_edit::value(query);
    if !upsert { set_search_folder(t, folder); }
    file.save(&doc.to_string())
}

/// Move just the reference, preserving query edits made since the drag began.
pub fn move_search(path: &Path, name: &str, folder: Option<&str>) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(path)?;
    let t = search_entries(&mut doc, folder)?.iter_mut()
        .find(|t| t.get("name").and_then(|v| v.as_str()) == Some(name))
        .context("That search no longer exists.")?;
    set_search_folder(t, folder);
    file.save(&doc.to_string())
}

fn search_entries<'a>(doc: &'a mut toml_edit::DocumentMut, folder: Option<&str>) -> Result<&'a mut toml_edit::ArrayOfTables> {
    if let Some(folder) = folder {
        anyhow::ensure!(doc.get("search_folders").and_then(|a| a.as_array())
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(folder))), "That search folder no longer exists.");
    }
    let arr = doc.entry("search").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()));
    let toml_edit::Item::ArrayOfTables(a) = arr else { bail!("search is not a list of [[search]] sections") };
    Ok(a)
}

fn set_search_folder(t: &mut toml_edit::Table, folder: Option<&str>) {
    if let Some(folder) = folder { t["folder"] = toml_edit::value(folder); }
    else { t.remove("folder"); }
}

/// Rename the folder and its references together. Removing a folder returns
/// its searches to the root. These folders have no corresponding Maildir.
pub fn edit_search_folder(path: &Path, previous: Option<&str>, name: Option<&str>) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(path)?;
    let item = doc.entry("search_folders").or_insert_with(|| toml_edit::value(toml_edit::Array::new()));
    let folders = item.as_array_mut().context("Invalid search folders")?;
    if let Some(name) = name {
        anyhow::ensure!(!name.trim().is_empty(), "Enter a folder name.");
        anyhow::ensure!(previous == Some(name) || !folders.iter().any(|f| f.as_str() == Some(name)), "That folder already exists.");
    }
    if let Some(old) = previous {
        let i = folders.iter().position(|f| f.as_str() == Some(old)).context("That folder no longer exists.")?;
        match name {
            Some(new) => { folders.replace(i, new); }
            None => { folders.remove(i); }
        }
        if let Some(a) = doc.get_mut("search").and_then(|v| v.as_array_of_tables_mut()) {
            for t in a.iter_mut().filter(|t| t.get("folder").and_then(|v| v.as_str()) == Some(old)) {
                set_search_folder(t, name);
            }
        }
    } else {
        folders.push(name.context("Enter a folder name.")?);
    }
    file.save(&doc.to_string())
}

/// Only take disabled rules from the package, never general settings or accounts.
fn example_rules() -> Result<Vec<crate::config::Rule>> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Examples { rule: Vec<crate::config::Rule> }

    let exe = std::env::current_exe()?;
    let prefix = exe.parent().and_then(Path::parent).context("Missing installation directory")?;
    let path = ["Resources/share/thurn/rules.toml", "share/thurn/rules.toml", "share/thurn-cli/rules.toml"]
        .iter().map(|p| prefix.join(p)).find(|p| p.is_file())
        .or_else(|| {
            // Cargo places development and test binaries under target/.
            let root = prefix.ancestors().find(|p| p.ends_with("target")).and_then(Path::parent)?;
            Some(root.join("packaging/rules.toml")).filter(|p| p.is_file())
        });
    // CI can run the test suite with a target directory outside the checkout.
    #[cfg(test)]
    let path = path.or_else(|| Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/rules.toml")));
    let path = path.context("Example rules are not installed")?;
    let examples: Examples = toml::from_str(&std::fs::read_to_string(path)?)?;
    for r in &examples.rule {
        anyhow::ensure!(!r.enabled() && r.account.is_none() && !(r.trash && r.move_to.is_some())
            && !crate::search::parse(&r.when)?.is_empty(), "Invalid example rule");
    }
    Ok(examples.rule)
}

pub(crate) fn initial_config() -> String {
    let mut text = crate::config::EXAMPLE.to_string();
    if let Ok(rules) = example_rules() {
        let mut doc = toml_edit::DocumentMut::new();
        doc.insert("rule", toml_edit::Item::ArrayOfTables(rules.iter().map(rule_table).collect()));
        text.push('\n');
        text.push_str(&doc.to_string());
    }
    text
}

/// Append only missing examples on request. Preserve existing edits and rule order.
pub fn add_rule_examples(config_file: &Path) -> Result<Option<usize>> {
    let examples = example_rules()?;
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let rules = doc.entry("rule").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()))
        .as_array_of_tables_mut().context("Expected [[rule]] sections")?;
    let first = rules.len();
    for rule in examples {
        if !rules.iter().any(|t| t.get("name").and_then(|n| n.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(&rule.name))) {
            rules.push(rule_table(&rule));
        }
    }
    if first == rules.len() { return Ok(None); }
    file.save(&doc.to_string())?;
    Ok(Some(first))
}

fn rule_table(r: &crate::config::Rule) -> toml_edit::Table {
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(r.name.trim());
    t["when"] = toml_edit::value(r.when.trim());
    if let Some(x) = r.account.as_ref().filter(|x| !x.is_empty()) {
        t["account"] = toml_edit::value(x.as_str());
    }
    if !r.enabled() {
        t["enabled"] = toml_edit::value(false);
    }
    if let Some(x) = r.move_to.as_ref().filter(|x| !x.trim().is_empty()) {
        t["move"] = toml_edit::value(x.trim());
    }
    if let Some(x) = r.tag.as_ref().filter(|x| !x.trim().is_empty()) {
        t["tag"] = toml_edit::value(x.trim());
    }
    for (k, on) in [("mark_read", r.mark_read), ("flag", r.flag), ("trash", r.trash), ("stop", r.stop)] {
        if on {
            t[k] = toml_edit::value(true);
        }
    }
    t
}

/// Preserve rule order because it controls evaluation.
pub fn set_rules(config_file: &Path, rules: &[crate::config::Rule]) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    if rules.is_empty() {
        doc.remove("rule");
    } else {
        doc.insert("rule", toml_edit::Item::ArrayOfTables(rules.iter().map(rule_table).collect()));
    }
    file.save(&doc.to_string())
}

/// Replace an existing feed with the same subscription name.
pub fn add_subscription(config_file: &Path, name: &str, url: &str, color: Option<&str>, refresh: Option<&str>) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let arr = doc.entry("subscription").or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()));
    let toml_edit::Item::ArrayOfTables(a) = arr else { bail!("subscription is not a list of [[subscription]] sections") };
    a.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(name);
    t["url"] = toml_edit::value(url);
    if let Some(c) = color.filter(|c| !c.is_empty()) {
        t["color"] = toml_edit::value(c);
    }
    if let Some(r) = refresh.filter(|r| !r.is_empty()) {
        t["refresh"] = toml_edit::value(r);
    }
    a.push(t);
    file.save(&doc.to_string())
}

/// Empty fields preserve the current name or color.
pub fn set_subscription(config_file: &Path, name: &str, new_name: &str, color: &str) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let t = doc
        .get_mut("subscription")
        .and_then(|a| a.as_array_of_tables_mut())
        .and_then(|a| a.iter_mut().find(|t| t.get("name").and_then(|v| v.as_str()) == Some(name)))
        .with_context(|| format!("no subscription named {name:?}"))?;
    if !new_name.is_empty() {
        t["name"] = toml_edit::value(new_name);
    }
    if !color.is_empty() {
        t["color"] = toml_edit::value(color);
    }
    file.save(&doc.to_string())
}

pub fn remove_subscription(config_file: &Path, name: &str) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    if let Some(toml_edit::Item::ArrayOfTables(a)) = doc.get_mut("subscription") {
        a.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
        if a.is_empty() {
            doc.remove("subscription");
        }
    }
    file.save(&doc.to_string())
}

pub fn remove_search(config_file: &Path, name: &str) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    if let Some(toml_edit::Item::ArrayOfTables(a)) = doc.get_mut("search") {
        a.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
        if a.is_empty() {
            doc.remove("search");
        }
    }
    file.save(&doc.to_string())
}

pub fn remove_identity(config_file: &Path, account: &str, index: usize) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    let acct = find_account(&mut doc, account)?;
    match acct.get_mut("identity") {
        Some(toml_edit::Item::ArrayOfTables(a)) if a.len() > 1 && index < a.len() => {
            a.remove(index);
        }
        Some(toml_edit::Item::ArrayOfTables(_)) => bail!("an account needs at least one identity"),
        _ => bail!("no identities"),
    }
    file.save(&doc.to_string())
}

pub(super) fn with_new_account(config_file: &Path, spec: &Spec) -> Result<String> {
    let text = read_config_text(config_file)?;
    let existing: Config = toml::from_str(&text).context("the current config doesn't parse; fix it first")?;
    if existing.account_key(spec.name.trim()).is_ok() {
        bail!("an account named {:?} already exists", spec.name);
    }
    let mut text = if spec.enable_clamd && existing.accounts.is_empty() && existing.dav.is_empty() && existing.local.is_empty() {
        let mut doc: toml_edit::DocumentMut = text.parse()?;
        let filters = doc.entry("filters").or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_like_mut().context("Invalid filters settings")?;
        filters.insert("virus", toml_edit::value("daemon"));
        filters.insert("autoscan", toml_edit::value(true));
        doc.to_string()
    } else { text };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&spec.to_toml()?);
    Ok(text)
}

/// Preserve formatting outside the new account block.
pub fn add(config_file: &Path, spec: &Spec) -> Result<Config> {
    let file = ConfigEdit::lock(config_file)?;
    let text = with_new_account(&file.path, spec)?;
    if let Some(secret) = spec.client_secret.as_deref() {
        let cfg = validate_edit(&file.path, &text)?;
        return publish_client_secret(cfg.accounts.last().unwrap(), secret, || file.save(&text));
    }
    if let Some(pw) = spec.password.as_deref().filter(|_| spec.oauth.is_none() && spec.password_cmd.is_none()) {
        let key = validate_edit(&file.path, &text)?.accounts.last().unwrap().name.clone();
        return publish_credential("password", &key, pw, || file.save(&text));
    }
    file.save(&text)
}

/// Replace just the credentials. Keep the incoming server, sync state and Maildir.
pub fn change_mail_auth(path: &Path, name: &str, method: &str, credential: &str, client_secret: Option<&str>) -> Result<Config> {
    let mut edits = vec![(vec!["auth"], Value::Remove), (vec!["auth", "method"], Value::Str(method.into()))];
    let file = ConfigEdit::lock(path)?;
    let config = Config::load(&file.path)?;
    let account = config.account(name)?;
    match method {
        "oauth2" if account.google_server() => {
            edits.push((vec!["auth", "provider"], Value::Str("google".into())));
            if credential.is_empty() {
                crate::oauth::require_registration(crate::config::Provider::Google)?;
            } else {
                let secret = client_secret.filter(|v| !v.trim().is_empty()).context("Enter the Google client secret.")?;
                edits.push((vec!["auth", "client_id"], Value::Str(credential.into())));
                edits.push((vec!["auth", "client_secret"], Value::Str(secret.into())));
            }
            update_locked(&file, name, &edits)
        }
        "oauth2" if account.fastmail_server() => {
            edits.push((vec!["auth", "provider"], Value::Str("fastmail".into())));
            if !credential.is_empty() { edits.push((vec!["auth", "client_id"], Value::Str(credential.into()))); }
            update_locked(&file, name, &edits)
        }
        "token" | "password" => {
            anyhow::ensure!(method != "token" || account.is_jmap() && account.smtp.is_none(), "API tokens require JMAP submission");
            anyhow::ensure!(method != "password" || !account.is_jmap() || !account.fastmail_server(), "Fastmail JMAP requires a token or OAuth");
            anyhow::ensure!(!credential.trim().is_empty(), "enter the new credential");
            if account.google_server() {
                account.require_mail()?;
                let linked = config.dav.iter().any(|d| d.enabled != Some(false) && d.oauth_account.as_deref() == Some(name))
                    || config.accounts.iter().filter(|a| a.name != name).any(|a| {
                        [&a.dav, &a.cal].into_iter().flatten().any(|d| d.enabled != Some(false) && d.oauth_account.as_deref() == Some(name))
                    });
                anyhow::ensure!(!linked, "Another calendar or address book uses this Google sign-in. Change its sign-in first.");
                // Stop DAV workers in the same config update. Keep their settings and cached data.
                if account.dav.is_some() { edits.push((vec!["dav", "enabled"], Value::Bool(false))); }
                if account.cal.is_some() { edits.push((vec!["cal", "enabled"], Value::Bool(false))); }
            }
            publish_credential("password", &account.name, credential, || update_locked(&file, name, &edits))
        }
        _ => bail!("unsupported authentication method for this account"),
    }
}

// Configuration-only helper for TOML editing tests. Actual removal must also
// clear the index and saved sign-ins through remove_account.
#[cfg(test)]
pub(super) fn remove(config_file: &Path, name: &str) -> Result<Config> {
    let file = ConfigEdit::lock(config_file)?;
    let cfg = Config::load_for_setup(&file.path)?;
    file.save(&without_account_text(&read_config_text(&file.path)?, cfg.account_key(name)?)?)
}

pub(crate) fn without_account_text(text: &str, name: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("the current config doesn't parse; fix it first")?;
    let list = ["account", "dav", "local"].into_iter().find(|key| doc.get(key).and_then(|a| a.as_array_of_tables())
        .is_some_and(|a| a.iter().any(|t| account_key(t) == Some(name))))
        .context("account not found")?;
    let accounts = doc.get_mut(list).and_then(|i| i.as_array_of_tables_mut()).context("no accounts in the config")?;
    let idx = accounts
        .iter()
        .position(|t| account_key(t) == Some(name))
        .with_context(|| format!("no account named {name:?}"))?;
    // Comments above a [[account]] header belong to that table in toml_edit;
    // keep them by handing them to the next block (or the end of the file).
    let lead = accounts
        .get(idx)
        .and_then(|t| t.decor().prefix())
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .to_string();
    accounts.remove(idx);
    if let Some(next) = accounts.get_mut(idx) {
        let own = next.decor().prefix().and_then(|p| p.as_str()).unwrap_or("").to_string();
        next.decor_mut().set_prefix(format!("{lead}{own}"));
    } else {
        let trailing = doc.trailing().as_str().unwrap_or("").to_string();
        doc.set_trailing(format!("{lead}{trailing}"));
    }
    // Keep an emptied calendar mapping explicit so address matching cannot re-enable it.
    if list == "account"
        && let Some(dav) = doc.get_mut("dav").and_then(|i| i.as_array_of_tables_mut())
    {
        for t in dav.iter_mut() {
            if let Some(m) = t.get_mut("mail_accounts").and_then(|v| v.as_array_mut()) {
                m.retain(|v| v.as_str() != Some(name));
            }
        }
    }
    if list == "account" && let Some(accounts) = doc.get_mut("account").and_then(|i| i.as_array_of_tables_mut()) {
        for a in accounts.iter_mut() {
            if let Some(names) = a.get_mut("cal").and_then(|c| c.get_mut("mail_accounts")).and_then(|v| v.as_array_mut()) {
                names.retain(|v| v.as_str() != Some(name));
            }
        }
    }
    Ok(doc.to_string())
}

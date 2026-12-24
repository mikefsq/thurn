//! Locked configuration edits that keep comments and symbolic links.
use super::*;
use crate::platform::{filesystem::replace_private, permissions};
use std::path::Path;

pub fn read_config_text(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(initial_config()),
        Err(e) => Err(e.into()),
    }
}

pub fn validate_text(text: &str) -> Result<Config> {
    let cfg: Config = toml::from_str(text).context("the resulting config would be invalid")?;
    // Recovery, removal and offline maintenance must work on older profiles.
    Config::validate_structure(&cfg)?;
    Ok(cfg)
}

pub fn validate_edit(path: &Path, text: &str) -> Result<Config> {
    let cfg = validate_text(text)?;
    if cfg.validate_transports(None).is_err() {
        let previous = validate_text(&read_config_text(path)?)?;
        cfg.validate_transports(Some(&previous))?;
    }
    Ok(cfg)
}

/// Only config edits follow leaf symlinks. Never follow links for private stores.
pub fn config_target(path: &Path) -> Result<std::path::PathBuf> {
    match path.symlink_metadata() {
        Ok(m) if m.is_symlink() => path.canonicalize().context("Cannot resolve configuration link"),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(path.to_owned()),
    }
}

/// Lock a stable sidecar, since each save replaces the configuration inode.
pub struct ConfigEdit {
    pub path: std::path::PathBuf,
    _lock: std::fs::File,
}

impl ConfigEdit {
    pub fn lock(path: &Path) -> Result<Self> {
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
    pub fn disable_denied(&self, owner: &str, contacts: bool, calendar: bool, tasks: bool) -> Result<()> {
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

    pub fn document(&self) -> Result<toml_edit::DocumentMut> {
        read_config_text(&self.path)?.parse().context("the current config doesn't parse; fix it first")
    }

    pub fn open(path: &Path) -> Result<(Self, toml_edit::DocumentMut)> {
        let file = Self::lock(path)?;
        let doc = file.document()?;
        Ok((file, doc))
    }

    pub fn save(&self, text: &str) -> Result<Config> {
        let cfg = validate_edit(&self.path, text)?;
        self.write(text)?;
        Ok(cfg)
    }

    pub fn write(&self, text: &str) -> Result<()> {
        replace_private(&self.path, text.as_bytes())?;
        Ok(())
    }
}

pub(crate) fn account_key(table: &toml_edit::Table) -> Option<&str> {
    table.get("id").or_else(|| table.get("name"))?.as_str()
}

/// An empty account name selects top-level preferences.
pub fn find_account<'a>(doc: &'a mut toml_edit::DocumentMut, name: &str) -> Result<&'a mut toml_edit::Table> {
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

/// Only take disabled rules from the package, never general settings or accounts.
pub fn example_rules() -> Result<Vec<Rule>> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Examples { rule: Vec<Rule> }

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
    #[cfg(any(test, feature = "test-support"))]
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
    let mut text = EXAMPLE.to_string();
    if let Ok(rules) = example_rules() {
        let mut doc = toml_edit::DocumentMut::new();
        doc.insert("rule", toml_edit::Item::ArrayOfTables(rules.iter().map(rule_table).collect()));
        text.push('\n');
        text.push_str(&doc.to_string());
    }
    text
}

pub fn rule_table(r: &Rule) -> toml_edit::Table {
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

/// Retain connection and OAuth registration settings while stopping all sync.
pub fn cleared_account_text(text: &str, name: &str) -> Result<String> {
    let cfg = validate_text(text)?;
    let account = cfg.account(name)?;
    anyhow::ensure!(!account.mail_archived, "Cannot clear an archived account.");
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    let table = find_account(&mut doc, name)?;
    table.insert("enabled", toml_edit::value(false));
    for section in ["auth", "dav", "cal"] {
        if let Some(table) = table.get_mut(section).and_then(|v| v.as_table_like_mut()) {
            table.remove("password");
        }
    }
    let updated = doc.to_string();
    validate_text(&updated)?;
    Ok(updated)
}

pub fn without_account_text(text: &str, name: &str) -> Result<String> {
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

/// Preserve rule order because it controls evaluation.
pub fn set_rules(config_file: &Path, rules: &[Rule]) -> Result<Config> {
    let (file, mut doc) = ConfigEdit::open(config_file)?;
    if rules.is_empty() {
        doc.remove("rule");
    } else {
        doc.insert("rule", toml_edit::Item::ArrayOfTables(rules.iter().map(rule_table).collect()));
    }
    file.save(&doc.to_string())
}

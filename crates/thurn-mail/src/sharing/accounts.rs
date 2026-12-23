//! Storage credentials are bound to a destination. Sending policy belongs to
//! the stable mail account, never to its display name or a From alias.
use super::*;
use crate::config::account_id;
use std::collections::BTreeMap;

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    Disabled,
    Ask,
    Automatic,
    Manual,
}

#[derive(Default, Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    pub storage: String,
    pub mode: Mode,
    pub threshold_mb: u32,
    pub days: u32,
    pub allow_switch: bool,
}
impl Rule {
    pub fn off() -> Self {
        Self {
            threshold_mb: 20,
            days: 7,
            ..Default::default()
        }
    }
    pub fn enabled(&self) -> bool {
        self.mode != Mode::Disabled
    }
    pub fn permits(&self, id: &str) -> bool {
        self.enabled() && (self.storage == id || self.allow_switch)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Accounts {
    pub storage: Vec<Settings>,
    rules: BTreeMap<String, Rule>,
}

pub struct SharingLock(pub(super) fs::File);

impl Drop for SharingLock {
    fn drop(&mut self) {
        // Child process start can copy the open file. Unlock frees all copies, close does not.
        if let Err(e) = self.0.unlock() {
            log::warn!("Could not release sharing lock: {e}");
        }
    }
}

impl Accounts {
    /// Capture the old global policy once, before new senders can be added.
    pub fn migrate(paths: &Paths) -> Result<()> {
        let path = Settings::file(paths);
        if path.try_exists()?
            && serde_json::from_slice::<serde_json::Value>(&fs::read(path)?)?
                .get("enabled")
                .is_some()
        {
            Self::update(paths, |_| Ok(None))?;
        }
        Ok(())
    }

    pub fn load(paths: &Paths) -> Result<Self> {
        let bytes = match fs::read(Settings::file(paths)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            r => r?,
        };
        let json: serde_json::Value = serde_json::from_slice(&bytes)?;
        if json.get("storage").is_some() || json.get("rules").is_some() {
            let accounts: Self = serde_json::from_value(json)?;
            accounts.validate()?;
            return Ok(accounts);
        }
        // Keep the legacy credential name.
        ensure!(
            json.get("enabled").is_some(),
            "Unrecognized storage settings"
        );
        let mut old: Settings = serde_json::from_value(json)?;
        let mut accounts = Self::default();
        if old.enabled {
            old.validate()?;
            old.id = account_id(&format!("storage:{}", old.prefix())).to_string();
            old.name = old.bucket.clone();
            if let Some(cfg) = crate::config::Config::read(&paths.config_file)? {
                for a in cfg.mail_accounts() {
                    accounts.rules.insert(
                        account_id(&a.name).to_string(),
                        Rule {
                            storage: old.id.clone(),
                            mode: Mode::Automatic,
                            threshold_mb: old.threshold_mb,
                            days: old.days,
                            allow_switch: false,
                        },
                    );
                }
            }
            accounts.storage.push(old);
        }
        Ok(accounts)
    }
    fn validate(&self) -> Result<()> {
        let mut ids = std::collections::HashSet::new();
        for s in &self.storage {
            s.validate()?;
            ensure!(
                s.enabled && uuid::Uuid::try_parse(&s.id).is_ok() && ids.insert(&s.id) && !s.name.trim().is_empty(),
                "Invalid storage account"
            );
        }
        Ok(())
    }

    pub fn prepare_backup(&mut self, cfg: &crate::config::Config) -> Result<()> {
        self.validate()?;
        // Removed senders must not transfer their old policies to a new profile.
        let owners = cfg.accounts.iter().map(|a| account_id(&a.name).to_string()).collect::<std::collections::HashSet<_>>();
        self.rules.retain(|id, _| owners.contains(id));
        for a in &cfg.accounts {
            self.sending(&a.name, None)?;
        }
        Ok(())
    }

    pub fn find(&self, id: &str) -> Result<&Settings> {
        self.storage
            .iter()
            .find(|s| s.id == id)
            .context("Storage account unavailable")
    }
    // Only an explicit settings edit may carry a credential to a corrected
    // bucket or prefix. Normal storage access still uses the exact destination.
    pub(super) fn edit_secret(
        &self,
        paths: &Paths,
        edited: &Settings,
        entered: &str,
    ) -> Result<zeroize::Zeroizing<String>> {
        if !entered.is_empty() {
            return Ok(zeroize::Zeroizing::new(entered.to_owned()));
        }
        let saved = self
            .find(&edited.id)
            .ok()
            .context("Enter the storage secret key.")?;
        ensure!(
            saved.can_keep_secret(&edited.endpoint, &edited.region, &edited.access_key),
            "Enter the secret key again after changing the endpoint, region or access key ID."
        );
        saved.secret(paths)
    }
    pub fn rule(&self, mail: &str) -> Rule {
        self.rules
            .get(&account_id(mail).to_string())
            .cloned()
            .unwrap_or_else(Rule::off)
    }
    pub fn sending(&self, mail: &str, override_id: Option<&str>) -> Result<Option<Settings>> {
        let rule = self.rule(mail);
        if !rule.enabled() {
            return Ok(None);
        }
        let id = override_id.unwrap_or(&rule.storage);
        ensure!(
            rule.permits(id),
            "This sender does not allow that storage account"
        );
        let mut s = self.find(id)?.clone();
        ensure!(!s.read_only, "Storage account is read-only");
        s.days = rule.days;
        s.threshold_mb = rule.threshold_mb;
        s.validate()?;
        Ok(Some(s))
    }
    pub fn lock(paths: &Paths) -> Result<SharingLock> {
        let lock = permissions::private_file()
            .create(true)
            .open(paths.data_dir.join("sharing.lock"))?;
        lock.try_lock()
            .context("File sharing settings are being updated. Try again.")?;
        Ok(SharingLock(lock))
    }

    // Serialize the rule and config edits. Roll the rule back under the same
    // lock if publishing the account fails (including a failed keyring write).
    pub fn with_rule<T>(
        paths: &Paths,
        mail: &str,
        change: &RuleChange,
        publish: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let _lock = Self::lock(paths)?;
        let mut accounts = Self::load(paths)?;
        ensure!(
            accounts.rule(mail) == change.previous,
            "Sharing settings changed. Revert and try again."
        );
        let path = Settings::file(paths);
        let before = fs::read(&path)?;
        accounts
            .rules
            .insert(account_id(mail).to_string(), change.rule.clone());
        if let Some(destination) = accounts.sending(mail, None)? {
            ensure!(
                destination.target() == change.target,
                "Storage destination changed. Revert and select it again."
            );
        }
        filesystem::replace_private(&path, &serde_json::to_vec(&accounts)?)?;
        let result = publish();
        if let Err(e) = &result {
            filesystem::replace_private(&path, &before).with_context(|| {
                format!("Could not restore the previous sharing rule after {e}")
            })?;
        }
        result
    }

    fn update(paths: &Paths, edit: impl FnOnce(&mut Self) -> Result<Option<String>>) -> Result<()> {
        let _lock = Self::lock(paths)?;
        let mut accounts = Self::load(paths)?;
        let remove = edit(&mut accounts)?;
        filesystem::replace_private(&Settings::file(paths), &serde_json::to_vec(&accounts)?)?;
        if let Some(key) = remove {
            crate::secrets::delete("sharing", &key)
                .context("Settings saved but the former key could not be removed")?;
        }
        Ok(())
    }
    pub fn set_rule(paths: &Paths, mail: &str, rule: Rule) -> Result<()> {
        Self::update(paths, |a| {
            a.rules.insert(account_id(mail).to_string(), rule);
            a.sending(mail, None)?;
            Ok(None)
        })
    }
    pub fn remove(paths: &Paths, id: &str) -> Result<()> {
        Self::update(paths, |a| {
            let key = a.find(id)?.key(paths);
            a.storage.retain(|s| s.id != id);
            a.rules.retain(|_, r| r.storage != id);
            Ok(Some(key))
        })
    }
    pub fn save(paths: &Paths, s: Settings, secret: &str) -> Result<()> {
        s.validate()?;
        ensure!(
            s.enabled && !s.name.trim().is_empty() && uuid::Uuid::try_parse(&s.id).is_ok(),
            "Enter a storage account name"
        );
        Self::update(paths, |a| {
            ensure!(
                a.storage.iter().all(|other| other.id == s.id
                    || (other.prefix() != s.prefix() && !other.name.eq_ignore_ascii_case(&s.name))),
                "A storage account already uses this name or destination"
            );
            let key = s.key(paths);
            let old = a.find(&s.id).ok().map(|v| v.key(paths));
            let value = a.edit_secret(paths, &s, secret)?;
            if !secret.is_empty() || old.as_ref() != Some(&key) {
                crate::secrets::set("sharing", &key, &value)
                    .context("Could not store the key securely")?;
            }
            // A new destination needs an explicit choice by each sender.
            if s.read_only || a.find(&s.id).is_ok_and(|old| old.target() != s.target()) {
                a.rules.retain(|_, r| r.storage != s.id);
            }
            a.storage.retain(|v| v.id != s.id);
            a.storage.push(s);
            a.storage.sort_by_key(|v| v.name.to_lowercase());
            Ok(old.filter(|k| k != &key))
        })
    }
}

pub struct RuleChange {
    pub previous: Rule,
    pub rule: Rule,
    pub target: String,
}

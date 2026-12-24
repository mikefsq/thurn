//! Storage credentials and sharing policy belong to a storage service.
//! Account selections use stable IDs, never display names or From aliases.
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

/// One storage service's policy. Account identifiers are stable config IDs.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct StoragePolicy {
    pub mode: Mode,
    pub all_accounts: bool,
    pub accounts: Vec<String>,
}
impl Default for StoragePolicy {
    fn default() -> Self { Self { mode: Mode::Disabled, all_accounts: true, accounts: vec![] } }
}
impl StoragePolicy {
    pub fn includes(&self, mail: &str) -> bool {
        self.all_accounts || self.accounts.contains(&account_id(mail).to_string())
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
        for storage in &mut self.storage {
            if let Some(policy) = &mut storage.sharing { policy.accounts.retain(|id| owners.contains(id)); }
        }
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
    /// Effective policy for a particular service, including legacy sender rules.
    fn service_rule(&self, mail: &str, s: &Settings) -> Option<Rule> {
        if !s.enabled || s.read_only { return None; }
        if let Some(policy) = &s.sharing {
            return (policy.includes(mail) && policy.mode != Mode::Disabled).then(|| Rule {
                storage: s.id.clone(), mode: policy.mode, threshold_mb: s.threshold_mb,
                days: s.days, allow_switch: false,
            });
        }
        self.rules.get(&account_id(mail).to_string())
            .filter(|r| r.permits(&s.id)).map(|r| Rule { storage: s.id.clone(), ..r.clone() })
    }

    /// Preserve an existing preferred service; otherwise use the first eligible service.
    pub fn rule(&self, mail: &str) -> Rule {
        let old = self.rules.get(&account_id(mail).to_string());
        if self.storage.iter().all(|s| s.sharing.is_none()) {
            return old.cloned().unwrap_or_else(Rule::off);
        }
        let preferred = old.and_then(|r| self.find(&r.storage).ok()).and_then(|s| self.service_rule(mail, s));
        let mut rule = preferred.or_else(|| self.storage.iter().find_map(|s| self.service_rule(mail, s)))
            .unwrap_or_else(Rule::off);
        rule.allow_switch = self.storage.iter().filter(|s| self.service_rule(mail, s).is_some()).count() > 1;
        rule
    }

    /// Legacy policy to display until this service's controls are explicitly edited.
    pub fn storage_policy(&self, s: &Settings) -> (StoragePolicy, u32, u32) {
        if let Some(p) = &s.sharing { return (p.clone(), s.threshold_mb, s.days); }
        let owners: Vec<_> = self.rules.iter().filter(|(_, r)| r.storage == s.id).collect();
        let Some((_, first)) = owners.first() else { return (StoragePolicy::default(), s.threshold_mb, s.days); };
        (StoragePolicy { mode: first.mode, all_accounts: false,
            accounts: owners.iter().map(|(id, _)| (*id).clone()).collect() }, first.threshold_mb, first.days)
    }

    pub fn sending(&self, mail: &str, override_id: Option<&str>) -> Result<Option<Settings>> {
        let default = self.rule(mail);
        if !default.enabled() { return Ok(None); }
        let id = match override_id {
            Some(id) => id,
            None => &default.storage,
        };
        let mut s = self.find(id)?.clone();
        let rule = self.service_rule(mail, &s).context("This sender does not allow that storage account")?;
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
            // Discard legacy sender rules when the destination changes.
            // Service-wide policies are explicitly saved with the new settings.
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

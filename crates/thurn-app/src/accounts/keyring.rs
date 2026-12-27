use super::*;

pub(super) fn publish_client_secret(acct: &Account, secret: &str, publish: impl FnOnce() -> Result<Config>) -> Result<Config> {
    let encoded = crate::oauth::encode_client_secret(acct, secret)?;
    publish_credential("client_secret", &acct.name, &encoded, publish)
}

pub(crate) fn publish_credential<T>(kind: &str, key: &str, secret: &str, publish: impl FnOnce() -> Result<T>) -> Result<T> {
    use crate::secrets;
    let previous = secrets::lookup(kind, key)?.map(secrets::MasterPassword::new);
    secrets::set(kind, key, secret)?;
    let result = (|| {
        anyhow::ensure!(secrets::lookup(kind, key)?.as_deref() == Some(secret), "Could not verify the saved credential");
        publish()
    })();
    if result.is_err() {
        match previous {
            Some(old) => secrets::set(kind, key, &old)?,
            None => secrets::delete(kind, key)?,
        }
    }
    result
}

/// Preserve a calendar's legacy shared credential before replacing the contacts password.
pub fn store_password(config_file: &Path, name: &str, kind: &str, password: &str) -> Result<()> {
    if kind == "dav" && let Some((old, true)) = crate::secrets::lookup_entry("dav", name)? {
        let cfg = Config::load(config_file)?;
        let a = cfg.account(name)?;
        if a.cal.as_ref().is_some_and(|c| c.password.is_none() && c.password_cmd.is_none() && c.oauth_account.is_none())
            && crate::secrets::lookup("cal", name)?.is_none() {
            anyhow::ensure!(crate::dav_client::identical_dav_scopes(a)?, "Set the calendar password first. The two DAV services allow different origins.");
            crate::secrets::set("cal", name, &old)?;
            anyhow::ensure!(crate::secrets::lookup("cal", name)?.as_deref() == Some(&old), "Calendar password verification failed");
        }
    }
    crate::secrets::set(kind, name, password)
}

/// Move each credential to the keyring only after a successful readback. Return the migrated
/// entries.
pub fn move_passwords_to_keyring(config_file: &Path) -> Result<Vec<String>> {
    let file = ConfigEdit::lock(config_file)?;
    let cfg: Config = toml::from_str(&read_config_text(&file.path)?).context("the current config doesn't parse; fix it first")?;
    let mut moved = vec![];
    visit_passwords(&cfg, |name, kind, secret, path, what| {
        if kind == "client_secret" {
            update_locked(&file, name, &[(path.to_vec(), Value::Str(secret.into()))])?;
        } else {
            store_password(&file.path, name, kind, secret)?;
            anyhow::ensure!(crate::secrets::get(kind, name).as_deref() == Some(secret), "the keyring didn't keep {name}'s {what}");
            update_locked(&file, name, &[(path.to_vec(), Value::Remove)])?;
        }
        moved.push(format!("{name}: {what}"));
        Ok(())
    })?;
    Ok(moved)
}

pub(super) fn visit_passwords(cfg: &Config, mut take: impl FnMut(&str, &str, &str, &[&str], &str) -> Result<()>) -> Result<()> {
    for a in &cfg.accounts {
        match &a.auth {
            crate::config::Auth::Password { password: Some(p), .. } => take(&a.name, "password", p, &["auth", "password"], "password")?,
            crate::config::Auth::Oauth2 { client_secret, password, .. } => {
                if let Some(s) = client_secret { take(&a.name, "client_secret", s, &["auth", "client_secret"], "OAuth client secret")?; }
                if let Some(p) = password { take(&a.name, "password", p, &["auth", "password"], "password")?; }
            }
            crate::config::Auth::Token { token: Some(t), .. } => take(&a.name, "password", t, &["auth", "token"], "API token")?,
            _ => {}
        }
        for (key, d) in [("cal", &a.cal), ("dav", &a.dav)] {
            if let Some(p) = d.as_ref().and_then(|d| d.password.clone()) {
                take(&a.name, key, &p, &[key, "password"], if key == "dav" { "contacts password" } else { "calendars password" })?;
            }
        }
    }
    for d in &cfg.dav {
        if let Some(p) = &d.password {
            take(&d.name, "password", p, &["password"], "password")?;
        }
    }
    Ok(())
}

pub(super) fn publish_passwords(path: &Path, name: &str, passwords: &[(&str, String)],
    publish: impl FnOnce() -> Result<Config>) -> Result<Config> {
    use crate::secrets;
    if passwords.is_empty() { return publish(); }
    let mut previous = BTreeMap::new();
    let result = (|| {
        for (kind, value) in passwords {
            anyhow::ensure!(matches!(*kind, "password" | "dav" | "cal"), "Unknown password type");
            // A legacy DAV update may also create the separate calendar entry.
            for key in std::iter::once(*kind).chain((*kind == "dav").then_some("cal")) {
                if let std::collections::btree_map::Entry::Vacant(entry) = previous.entry(key) {
                    entry.insert(secrets::lookup_entry(key, name)?);
                }
            }
            store_password(path, name, kind, value)?;
            anyhow::ensure!(secrets::lookup(kind, name)?.as_ref() == Some(value), "Password verification failed");
        }
        publish()
    })();
    if result.is_err() {
        let mut failed = false;
        for (key, old) in previous {
            failed |= match old {
                Some((value, legacy)) => secrets::set_entry(key, name, &value, legacy),
                None => secrets::delete(key, name),
            }.is_err();
        }
        if failed { return result.context("Could not restore all previous passwords"); }
    }
    result
}

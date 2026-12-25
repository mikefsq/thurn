//! Account configuration, connection tests, local data removal, and encrypted import and
//! export. Configuration edits preserve comments.

pub use crate::oauth::credentials;

pub mod setup;
mod input;
pub use input::{AccountInput, AccountKind, InputError};
pub mod remote_backup;
mod archive;
pub use archive::*;
mod spec;
pub use spec::*;
mod edit;
pub use edit::*;
pub use crate::config::edit::{add_rule_examples, set_rules};
pub use crate::store::local::{add_local, create_local};
mod registration;
pub use registration::ClientRegistration;
mod google;
pub use google::*;
mod connection;
pub use connection::ConnectionTest;
mod doctor;
pub use doctor::*;
mod keyring;
pub use keyring::*;
mod backup;
pub use backup::*;

use crate::Paths;
use crate::oauth::store_key::{self, Inventory};
use crate::platform::filesystem::{stage, replace_private as write_private};
use crate::config::{Account, Config, Security};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Authorize a new account and optionally verify JMAP calendar support before adding it.
/// Keep any new OAuth grant in memory until the user finishes adding the account.
pub fn check_new_account(paths: &Paths, spec: &Spec, cancellation: crate::oauth::Cancellation) -> Result<Option<crate::oauth::Token>> {
    let mut cfg = validate_edit(&paths.config_file, &with_new_account(&paths.config_file, spec)?)?;
    // The connection test needs the proposed credential only in memory.
    let acct = cfg.accounts.last_mut().context("Missing new account")?;
    match &mut acct.auth {
        crate::config::Auth::Password { password, password_cmd: None } => *password = spec.password.clone(),
        crate::config::Auth::Token { token, token_cmd: None } => *token = spec.password.clone(),
        crate::config::Auth::Oauth2 { client_secret, .. } => *client_secret = spec.client_secret.clone(),
        _ => {}
    }
    let acct = cfg.accounts.last().unwrap();
    if matches!(&acct.auth, crate::config::Auth::Oauth2 { .. }) {
        cancellation.check()?;
        let mut signin = crate::oauth::begin(acct, false, &cfg)?;
        cancellation.check()?;
        signin.cancellation = cancellation.clone();
        anyhow::ensure!(!signin.paste, "Account setup requires a loopback sign-in");
        crate::platform::launch::open_browser(&signin.url)
            .context("Could not open your browser. Check your default browser and try signing in again.")?;
        let token = crate::oauth::exchange(acct, signin, None)?;
        cancellation.check()?;
        if spec.jmap_calendars && !spec.calendars_disabled && token.calendar_granted() { crate::send::block_on(crate::jmap_calendar::test_bearer(acct, token.bearer()))?; }
        Ok(Some(token))
    } else {
        if spec.jmap_calendars && !spec.calendars_disabled {
            crate::send::block_on(crate::jmap_calendar::test(acct, paths))?;
        }
        Ok(None)
    }
}

/// Remove the account, its index and saved credentials. Purge additionally
/// deletes the managed Maildir. Attached archives always stay on disk.
pub fn remove_account(paths: &Paths, name: &str, purge: bool) -> Result<(Config, Option<std::path::PathBuf>, Option<&'static str>)> {
    apply_removal(paths, name, purge, None)
}

/// Bind destructive confirmation to the reviewed settings, folder and outbox.
pub struct Removal {
    name: String,
    config_hash: String,
    pub path: Option<std::path::PathBuf>,
    pub scheduled: i64,
    pub recovery: i64,
}

impl Removal {
    pub fn review(paths: &Paths, store: &crate::store::Store, name: &str) -> Result<(Config, Self)> {
        let text = read_config_text(&paths.config_file)?;
        let cfg = validate_text(&text)?;
        let (scheduled, recovery) = store.outbox_counts(name)?;
        let path = paths.mail_locations()?.0.remove(name);
        Ok((cfg, Self { name: name.into(), config_hash: crate::store::sha_hex(text.as_bytes()), path, scheduled, recovery }))
    }

    /// Clear local data and credentials, preserving the account in a disabled state.
    pub fn clear_local_data(self, paths: &Paths) -> Result<Option<&'static str>> {
        let profile = crate::store::verify::profile_lock(paths)?;
        profile.try_lock().context("Stop syncing before clearing local account data.")?;
        let original = read_config_text(&paths.config_file)?;
        let cfg = validate_text(&original)?;
        anyhow::ensure!(!cfg.dav.iter().any(|d| d.oauth_account.as_deref() == Some(&self.name))
            && !cfg.accounts.iter().filter(|a| a.name != self.name).any(|a| [&a.dav, &a.cal].into_iter().flatten()
                .any(|d| d.oauth_account.as_deref() == Some(&self.name))),
            "Another calendar or address book uses this sign-in. Change its sign-in before clearing this account.");
        anyhow::ensure!(self.config_hash == crate::store::sha_hex(original.as_bytes())
            && self.path == paths.mail_locations()?.0.remove(&self.name), "Settings changed. Review the account again.");
        let updated = crate::config::edit::cleared_account_text(&original, &self.name)?;
        drop(stage(&ConfigEdit::lock(&paths.config_file)?.path, updated.as_bytes())?);
        crate::store::deletion::clear_local_data(paths, &self.name, &original, &updated, (self.scheduled, self.recovery))
    }

    pub fn apply(self, paths: &Paths, purge: bool) -> Result<Option<&'static str>> {
        apply_removal(paths, &self.name, purge, Some(&self)).map(|(_, _, warning)| warning)
    }
}

type Removed = (Config, Option<std::path::PathBuf>, Option<&'static str>);

fn apply_removal(paths: &Paths, name: &str, purge: bool, reviewed: Option<&Removal>) -> Result<Removed> {
    let profile = crate::store::verify::profile_lock(paths)?;
    profile.try_lock().context("Another Thurn process is using this profile. Stop syncing there before removing an account.")?;
    let original = read_config_text(&paths.config_file)?;
    let cfg = validate_text(&original)?;
    anyhow::ensure!(!cfg.dav.iter().any(|d| d.oauth_account.as_deref() == Some(name))
        && !cfg.accounts.iter().filter(|a| a.name != name).any(|a| [&a.dav, &a.cal].into_iter().flatten()
            .any(|d| d.oauth_account.as_deref() == Some(name))),
        "Another calendar or address book uses this sign-in. Change its sign-in before removing this account.");
    let local = cfg.local.iter().any(|l| l.name == name);
    let purge = purge && !local;
    let text = without_account_text(&original, name)?;
    let remaining = validate_text(&text)?;
    // Check configuration writability before committing the removal.
    drop(stage(&ConfigEdit::lock(&paths.config_file)?.path, text.as_bytes())?);
    let dir = paths.mail_locations()?.0.remove(name);
    if let Some(r) = reviewed {
        anyhow::ensure!(r.config_hash == crate::store::sha_hex(original.as_bytes()) && r.path == dir,
            "Settings changed. Review the account before removing it.");
    }
    let warning = crate::store::deletion::remove(paths, name, &original, &text, local, purge,
        reviewed.map(|r| (r.scheduled, r.recovery)))?;
    Ok((remaining, dir, warning))
}

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod archive_tests;
#[cfg(test)]
mod storage_tests;
#[cfg(test)]
mod sharing_tests;
#[cfg(test)]
mod spec_tests;
#[cfg(test)]
mod edit_tests;
#[cfg(test)]
mod keyring_tests;
#[cfg(test)]
mod backup_tests;

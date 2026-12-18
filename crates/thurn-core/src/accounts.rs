//! Account configuration, connection tests, local data removal, and encrypted import and
//! export. Configuration edits preserve comments.

pub mod credentials;

mod spec;
pub use spec::*;
mod edit;
pub use edit::*;
mod doctor;
pub use doctor::*;
mod keyring;
pub use keyring::*;
mod backup;
pub use backup::*;

use crate::Paths;
use crate::oauth::store_key::{self, Key, Entry, Inventory};
use crate::platform::filesystem::{stage, replace_private as write_private};
use crate::config::{Account, Config, Security};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Verify the selected calendar protocol before fixing it in a new account.
/// Keep any new OAuth grant in memory until the user finishes adding the account.
pub fn check_new_jmap_calendar(paths: &Paths, spec: &Spec, cancellation: crate::oauth::Cancellation) -> Result<Option<crate::oauth::Token>> {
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
        anyhow::ensure!(!signin.paste, "Calendar setup requires a loopback sign-in");
        crate::oauth::open_browser(&signin.url);
        let token = crate::oauth::exchange(acct, signin, None)?;
        cancellation.check()?;
        if token.calendar_granted() { crate::send::block_on(crate::jmap_calendar::test_bearer(acct, token.bearer()))?; }
        Ok(Some(token))
    } else {
        crate::send::block_on(crate::jmap_calendar::test(acct, paths))?;
        Ok(None)
    }
}

/// Remove the account, its index and saved credentials. Purge additionally
/// deletes the managed Maildir. Attached archives always stay on disk.
pub fn remove_account(paths: &Paths, name: &str, purge: bool) -> Result<(Config, Option<std::path::PathBuf>, Option<&'static str>)> {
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
    let warning = crate::store::deletion::remove(paths, name, &original, &text, local, purge)?;
    Ok((remaining, dir, warning))
}

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod spec_tests;
#[cfg(test)]
mod edit_tests;
#[cfg(test)]
mod keyring_tests;
#[cfg(test)]
mod backup_tests;

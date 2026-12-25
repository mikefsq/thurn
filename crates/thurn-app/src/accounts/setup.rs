//! Adding an account has a cancellable check and a single commit point.
//! Once the configuration exists, a failed credential save means sign in
//! again, never retry account creation.
use super::*;
use crate::{jobs, oauth::Cancellation};

pub struct Added {
    pub config: Config,
    pub name: String,
    pub oauth: bool,
    pub credentials: Result<Option<&'static str>>,
}

impl Spec {
    pub fn needs_check(&self) -> bool {
        self.oauth.is_some() || self.jmap_calendars && !self.calendars_disabled
    }
}

pub async fn provision(
    paths: &Paths,
    spec: Spec,
    cancel: &Cancellation,
    current: impl FnOnce() -> bool,
) -> Result<Option<Added>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let checked = if spec.needs_check() {
        let (dir, candidate, stop) = (paths.clone(), spec.clone(), cancel.clone());
        jobs::work("setup", move || check_new_account(&dir, &candidate, stop))
            .await
            .map_err(|_| anyhow::anyhow!("Account setup interrupted"))?
    } else {
        Ok(None)
    };
    if cancel.is_cancelled() || !current() {
        return Ok(None);
    }
    let token = checked?;
    let cfg = add(&paths.config_file, &spec)?;
    let acct = cfg.accounts.last().context("Missing new account")?;
    let name = acct.name.clone();
    let oauth = matches!(acct.auth, crate::config::Auth::Oauth2 { .. });
    let (config, credentials) = if let Some(token) = token {
        let result = token.store(acct, paths);
        (
            Config::load_for_setup(&paths.config_file).unwrap_or(cfg),
            result,
        )
    } else {
        (cfg, Ok(None))
    };
    Ok(Some(Added {
        config,
        name,
        oauth,
        credentials,
    }))
}

pub fn failure(oauth: bool, e: &anyhow::Error) -> String {
    let detail = format!("{e:#}");
    if oauth && detail.contains("access_denied") && !detail.contains("AADSTS") {
        "Access was declined. Retry sign-in to grant access or choose a different account.".into()
    } else {
        detail
    }
}

/// Run after vault unlock and before starting any account workers.
pub fn migrate(paths: &Paths) -> Vec<String> {
    let mut notices = crate::oauth::migrate(paths)
        .unwrap_or_else(|e| vec![format!("Could not check saved sign-ins ({e})")]);
    if let Err(e) = crate::sharing::Accounts::migrate(paths) {
        notices.push(format!("Could not migrate file sharing settings ({e})"));
    }
    notices
}

/// Existing vaults must be unlocked. Offer creation only when the desktop
/// credential store was requested but cannot be reached.
pub async fn vault_prompt(paths: &Paths) -> Result<Option<bool>> {
    if crate::secrets::has_vault(paths)? {
        return Ok(Some(false));
    }
    if !crate::secrets::enabled()
        || jobs::work("keyring", crate::secrets::available)
            .await
            .unwrap_or(false)
    {
        return Ok(None);
    }
    Ok(Some(true))
}

impl crate::App {
    pub fn plaintext_warning(&self, demo: bool) -> Option<Vec<String>> {
        let cfg = self.cfg();
        if !cfg.security.warn_plain_passwords() || !demo && !crate::secrets::enabled() {
            return None;
        }
        let plain = cfg.plain_passwords();
        (!plain.is_empty()).then_some(plain)
    }
    pub fn dismiss_plaintext_warning(&self) -> Result<()> {
        let cfg = update(
            &self.paths.config_file,
            "",
            &[(vec!["security", "warn_plain_passwords"], Value::Bool(false))],
        )?;
        std::sync::Arc::make_mut(&mut self.cfg.borrow_mut())
            .security
            .warn_plain_passwords = cfg.security.warn_plain_passwords;
        Ok(())
    }
}

/// Open the settings after archive recovery and vault unlock, before starting workers.
pub fn startup(paths: &Paths) -> Result<(Config, Vec<String>)> {
    let cfg = Config::load_for_setup(&paths.config_file)?;
    Ok((cfg, migrate(paths)))
}

impl crate::App {
    pub fn first_run(&self) -> Result<bool> {
        let cfg = self.cfg();
        Ok(cfg.accounts.is_empty()
            && cfg.dav.is_empty()
            && cfg.local.is_empty()
            && !crate::store::local_pim::has_collections(&self.store)?)
    }
}

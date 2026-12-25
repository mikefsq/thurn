//! Shared DAV credential and origin selection.
use crate::config::endpoints::{check_bearer, dav_base, google_host};
use crate::config::{Account, Auth};
use crate::Paths;
use anyhow::{Context, Result, bail};
use crate::dav::{Client, Kind};

/// A client signed in for this account's DAV server.
pub async fn client(acct: &Account, paths: &Paths, kind: Kind) -> Result<Client> {
    let dav = match kind {
        Kind::Contacts => &acct.dav,
        Kind::Calendars => &acct.cal,
    }.as_ref().context("DAV service is not configured")?;
    client_for(acct, paths, dav, kind).await
}

/// A configured service that is switched on.
fn active(dav: &Option<crate::config::Dav>) -> Option<&crate::config::Dav> {
    dav.as_ref().filter(|d| d.enabled != Some(false))
}

fn service_scope(acct: &Account, dav: &crate::config::Dav, kind: Kind) -> Result<crate::dav::AllowedOrigins> {
    let url = crate::dav::server_url(&dav_base(acct, dav, kind)?)?;
    crate::dav::AllowedOrigins::new(&url, &dav.allowed_origins)
}

fn shared_dav_origin(acct: &Account) -> Result<bool> {
    let (Some(contacts), Some(calendar)) = (active(&acct.dav), active(&acct.cal)) else { return Ok(false) };
    Ok(crate::dav::server_url(&dav_base(acct, contacts, Kind::Contacts)?)?.origin()
        == crate::dav::server_url(&dav_base(acct, calendar, Kind::Calendars)?)?.origin())
}

/// A shared password can become two independent passwords only if neither gains access to another origin.
pub fn identical_dav_scopes(acct: &Account) -> Result<bool> {
    let (Some(contacts), Some(calendar)) = (active(&acct.dav), active(&acct.cal)) else { return Ok(false) };
    Ok(shared_dav_origin(acct)? && service_scope(acct, contacts, Kind::Contacts)? == service_scope(acct, calendar, Kind::Calendars)?)
}

pub fn select_password(acct: &Account, kind: Kind, calendar: Option<String>, contacts: Option<(String, bool)>)
    -> Result<Option<(String, Option<crate::dav::AllowedOrigins>)>> {
    if kind == Kind::Calendars && let Some(password) = calendar {
        return Ok(Some((password, None)));
    }
    let Some((password, legacy)) = contacts else { return Ok(None) };
    if !legacy {
        return Ok((kind == Kind::Contacts).then_some((password, None)));
    }
    if kind == Kind::Contacts && active(&acct.cal).is_none() {
        return Ok(Some((password, None)));
    }
    anyhow::ensure!(shared_dav_origin(acct)?, "{}: set the {} password in Account Settings to replace the shared DAV credential",
                    acct.name, if kind == Kind::Contacts { "contacts" } else { "calendar" });
    let other = match kind {
        Kind::Contacts => service_scope(acct, acct.cal.as_ref().unwrap(), Kind::Calendars)?,
        Kind::Calendars => service_scope(acct, acct.dav.as_ref().unwrap(), Kind::Contacts)?,
    };
    Ok(Some((password, Some(other))))
}

async fn keyring_password(acct: &Account, kind: Kind) -> Result<Option<(String, Option<crate::dav::AllowedOrigins>)>> {
    // Standalone DAV accounts use the account password.
    if acct.imap.is_none() && acct.jmap.is_none() {
        return Ok(None);
    }
    let name = acct.name.clone();
    let lookup = tokio::task::spawn_blocking(move || -> Result<_> {
        if kind == Kind::Calendars && let Some(cal) = crate::secrets::lookup("cal", &name)? {
            return Ok((Some(cal), None));
        }
        Ok((None, crate::secrets::lookup_entry("dav", &name)?))
    }).await?;
    match lookup {
        Ok((calendar, contacts)) => select_password(acct, kind, calendar, contacts),
        Err(e) => {
            log::warn!("keyring: {e:#}");
            Ok(None)
        }
    }
}

/// A client for these DAV settings (`[account.dav]` or `[account.cal]`).
pub async fn client_for(acct: &Account, paths: &Paths, dav: &crate::config::Dav, kind: Kind) -> Result<Client> {
    let user = dav.user.clone().unwrap_or_else(|| acct.user().to_string());
    let base = dav_base(acct, dav, kind)?;
    let server = crate::dav::server_url(&base)?;
    // Fail before even looking for an optional DAV password in secure storage.
    if acct.oauth_provider().is_some() && dav.oauth_account.is_none() && dav.password_cmd.is_none() && dav.password.is_none() {
        check_bearer(acct, &base, dav, kind)?;
    }
    let mut shared_scope = None;
    let mut auth = if let Some(o) = &dav.oauth_account {
        // Reuse the linked mail account's OAuth grant.
        let cfg = crate::config::Config::load(&paths.config_file)?;
        let source = cfg.account(o)?;
        check_bearer(source, &base, dav, kind)?;
        crate::dav::Auth::Bearer(crate::oauth::access_token(source, paths).await?)
    } else if let Some(cmd) = &dav.password_cmd {
        crate::dav::Auth::Basic(user, crate::imap::run_password_cmd(cmd).await?)
    } else if let Some(p) = &dav.password {
        crate::dav::Auth::Basic(user, p.clone())
    } else if let Some((p, scope)) = keyring_password(acct, kind).await? {
        shared_scope = scope;
        crate::dav::Auth::Basic(user, p)
    } else {
        match &acct.auth {
            Auth::Token { .. } if acct.fastmail_server() => bail!("Set a DAV app password in Account Settings; Fastmail API tokens are for JMAP"),
            Auth::Oauth2 { .. } => crate::dav::Auth::Bearer(crate::oauth::access_token(acct, paths).await?),
            Auth::Password { .. } => crate::dav::Auth::Basic(user, crate::imap::password(acct).await?),
            Auth::Token { .. } => crate::dav::Auth::Bearer(crate::imap::password(acct).await?),
        }
    };
    if matches!(server.host_str(), Some("contacts.icloud.com" | "caldav.icloud.com" | "carddav.icloud.com"))
        && let crate::dav::Auth::Basic(_, password) = &mut auth {
        crate::imap::normalize_icloud_password(password)?;
    }
    // Google DAV requires OAuth even when the account has an app password.
    if matches!(auth, crate::dav::Auth::Basic(..)) && google_host(&base) {
        anyhow::bail!(
            "Google {} only work with Google sign-in, not an app password (which is for mail only). \
             Turn them off for this account, subscribe to the calendar's secret address in iCal format \
             (Google Calendar settings → Integrate calendar), or use OAuth for them (Account Settings → Servers → Sign-in)",
            if kind == Kind::Contacts { "contacts" } else { "calendars" }
        );
    }
    let mut client = Client::with_origins(&base, auth, &dav.allowed_origins, shared_scope)?;
    if google_host(&base) {
        client.gate = Some(crate::request_gate::Gate::shared("Google", dav.oauth_account.as_deref().unwrap_or(&acct.name), ""));
    }
    Ok(client)
}


//! Shared DAV credential and origin selection.
use crate::config::{Account, Auth};
use crate::Paths;
use anyhow::{Context, Result, bail};
use thurn_dav::{Client, Kind};

/// A client signed in for this account's DAV server.
pub async fn client(acct: &Account, paths: &Paths, kind: Kind) -> Result<Client> {
    let dav = match kind {
        Kind::Contacts => &acct.dav,
        Kind::Calendars => &acct.cal,
    }.as_ref().context("DAV service is not configured")?;
    client_for(acct, paths, dav, kind).await
}

fn dav_base(acct: &Account, dav: &crate::config::Dav, kind: Kind) -> Result<String> {
    let user = dav.user.clone().unwrap_or_else(|| acct.user().to_string());
    match &dav.url {
        Some(u) => Ok(u.clone()),
        None if matches!(acct.auth, Auth::Oauth2 { provider: crate::config::Provider::Google, .. }) =>
            Ok(thurn_dav::google_url(&user, kind)),
        None if acct.fastmail_server() => thurn_dav::preset("fastmail.com", kind).context("Fastmail DAV preset missing"),
        // Never guess a server from the address: the credential would go to whatever answers there.
        None => bail!("{}: enter the {} server address in Account Settings", acct.name,
            if kind == Kind::Contacts { "CardDAV" } else { "CalDAV" }),
    }
}

/// A configured service that is switched on.
fn active(dav: &Option<crate::config::Dav>) -> Option<&crate::config::Dav> {
    dav.as_ref().filter(|d| d.enabled != Some(false))
}

fn service_scope(acct: &Account, dav: &crate::config::Dav, kind: Kind) -> Result<thurn_dav::AllowedOrigins> {
    let url = thurn_dav::server_url(&dav_base(acct, dav, kind)?)?;
    thurn_dav::AllowedOrigins::new(&url, &dav.allowed_origins)
}

fn shared_dav_origin(acct: &Account) -> Result<bool> {
    let (Some(contacts), Some(calendar)) = (active(&acct.dav), active(&acct.cal)) else { return Ok(false) };
    Ok(thurn_dav::server_url(&dav_base(acct, contacts, Kind::Contacts)?)?.origin()
        == thurn_dav::server_url(&dav_base(acct, calendar, Kind::Calendars)?)?.origin())
}

/// A shared password can become two independent passwords only if neither gains access to another origin.
pub(crate) fn identical_dav_scopes(acct: &Account) -> Result<bool> {
    let (Some(contacts), Some(calendar)) = (active(&acct.dav), active(&acct.cal)) else { return Ok(false) };
    Ok(shared_dav_origin(acct)? && service_scope(acct, contacts, Kind::Contacts)? == service_scope(acct, calendar, Kind::Calendars)?)
}

pub(crate) fn select_password(acct: &Account, kind: Kind, calendar: Option<String>, contacts: Option<(String, bool)>)
    -> Result<Option<(String, Option<thurn_dav::AllowedOrigins>)>> {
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

async fn keyring_password(acct: &Account, kind: Kind) -> Result<Option<(String, Option<thurn_dav::AllowedOrigins>)>> {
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

pub(crate) fn validate_oauth(cfg: &crate::config::Config, acct: &Account) -> Result<()> {
    for (settings, kind) in [(&acct.dav, Kind::Contacts), (&acct.cal, Kind::Calendars)] {
        // A switched-off service without a server address has no destination to check.
        let Some(dav) = settings.as_ref().filter(|d| d.url.is_some() || d.enabled != Some(false)) else { continue };
        let source = match &dav.oauth_account {
            Some(name) => cfg.account(name)?,
            None if acct.oauth_provider().is_none() || dav.password.is_some() || dav.password_cmd.is_some() => continue,
            None if dav.jmap || (acct.is_microsoft() && dav.url.is_none()) => {
                anyhow::ensure!(dav.allowed_origins.is_empty(), "{}: OAuth does not allow extra DAV origins", acct.label());
                continue;
            }
            None => acct,
        };
        check_bearer(source, &dav_base(acct, dav, kind)?, dav, kind)?;
    }
    Ok(())
}

pub(crate) fn check_bearer(acct: &Account, base: &str, dav: &crate::config::Dav, kind: Kind) -> Result<()> {
    use crate::config::Provider;
    let provider = acct.oauth_provider().context("The linked account must use OAuth")?;
    let url = thurn_dav::server_url(base)?;
    let host = url.host_str().unwrap_or_default();
    let allowed = match provider {
        Provider::Google => matches!(host, "apidata.googleusercontent.com" | "www.googleapis.com"),
        Provider::Microsoft => host == "graph.microsoft.com",
        Provider::Fastmail => host == if kind == Kind::Contacts { "carddav.fastmail.com" } else { "caldav.fastmail.com" },
    };
    anyhow::ensure!(allowed && url.scheme() == "https" && url.port().is_none() && dav.allowed_origins.is_empty(),
        "{}: {provider:?} sign-in requires a {provider:?} HTTPS server without extra origins. Check {host} or set a separate DAV credential.", acct.label());
    Ok(())
}

/// A client for these DAV settings (`[account.dav]` or `[account.cal]`).
pub async fn client_for(acct: &Account, paths: &Paths, dav: &crate::config::Dav, kind: Kind) -> Result<Client> {
    let user = dav.user.clone().unwrap_or_else(|| acct.user().to_string());
    let base = dav_base(acct, dav, kind)?;
    let server = thurn_dav::server_url(&base)?;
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
        thurn_dav::Auth::Bearer(crate::oauth::access_token(source, paths).await?)
    } else if let Some(cmd) = &dav.password_cmd {
        thurn_dav::Auth::Basic(user, crate::imap::run_password_cmd(cmd).await?)
    } else if let Some(p) = &dav.password {
        thurn_dav::Auth::Basic(user, p.clone())
    } else if let Some((p, scope)) = keyring_password(acct, kind).await? {
        shared_scope = scope;
        thurn_dav::Auth::Basic(user, p)
    } else {
        match &acct.auth {
            Auth::Token { .. } if acct.fastmail_server() => bail!("Set a DAV app password in Account Settings; Fastmail API tokens are for JMAP"),
            Auth::Oauth2 { .. } => thurn_dav::Auth::Bearer(crate::oauth::access_token(acct, paths).await?),
            Auth::Password { .. } => thurn_dav::Auth::Basic(user, crate::imap::password(acct).await?),
            Auth::Token { .. } => thurn_dav::Auth::Bearer(crate::imap::password(acct).await?),
        }
    };
    if matches!(server.host_str(), Some("contacts.icloud.com" | "caldav.icloud.com" | "carddav.icloud.com"))
        && let thurn_dav::Auth::Basic(_, password) = &mut auth {
        crate::imap::normalize_icloud_password(password)?;
    }
    // Google DAV requires OAuth even when the account has an app password.
    if matches!(auth, thurn_dav::Auth::Basic(..)) && google_dav(&base) {
        anyhow::bail!(
            "Google {} only work with Google sign-in, not an app password (which is for mail only). \
             Turn them off for this account, subscribe to the calendar's secret address in iCal format \
             (Google Calendar settings → Integrate calendar), or switch the account to Google sign-in (Account Settings → account type Gmail)",
            if kind == Kind::Contacts { "contacts" } else { "calendars" }
        );
    }
    Client::with_origins(&base, auth, &dav.allowed_origins, shared_scope)
}

pub(crate) fn google_dav(base: &str) -> bool {
    reqwest::Url::parse(base).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).is_some_and(|h| {
        ["googleapis.com", "googleusercontent.com", "google.com"].iter().any(|d| h == *d || h.ends_with(&format!(".{d}")))
    })
}


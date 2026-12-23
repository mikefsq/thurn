//! Server addresses and which sign-in may be sent to them.
use super::*;
use crate::dav::Kind;

pub fn storage_key(owner: &str) -> bool {
    !matches!(owner, "" | "." | "..")
        && !owner.contains(['/', '\\', ':'])
        && !owner.chars().any(char::is_control)
        && !crate::maildir::windows_reserved(owner)
}

pub fn jmap_url(base: &str) -> Result<url::Url> {
    let url = url::Url::parse(base).context("Invalid JMAP server URL")?;
    crate::origins::require_https(&url)?;
    anyhow::ensure!(url.path().trim_end_matches('/').is_empty() && url.query().is_none() && url.fragment().is_none(),
        "Enter the JMAP server base URL, e.g. https://api.fastmail.com");
    Ok(url)
}

pub fn feed_url(url: &str) -> String {
    let u = url.trim();
    match u.split_once("://") {
        Some((s, rest)) if s.eq_ignore_ascii_case("webcal") || s.eq_ignore_ascii_case("webcals") => format!("https://{rest}"),
        Some(_) => u.to_string(),
        None => format!("https://{u}"),
    }
}

pub fn checked_feed_url(raw: &str) -> Result<url::Url> {
    let url = url::Url::parse(&feed_url(raw))?;
    crate::origins::require_https(&url)?;
    Ok(url)
}

pub fn dav_base(acct: &Account, dav: &Dav, kind: Kind) -> Result<String> {
    let user = dav.user.clone().unwrap_or_else(|| acct.user().to_string());
    match &dav.url {
        Some(u) => Ok(u.clone()),
        None if matches!(acct.auth, Auth::Oauth2 { provider: Provider::Google, .. }) =>
            Ok(crate::dav::google_url(&user, kind)),
        None if acct.fastmail_server() => crate::dav::preset("fastmail.com", kind).context("Fastmail DAV preset missing"),
        // Never guess a server from the address: the credential would go to whatever answers there.
        None => bail!("{}: enter the {} server address in Account Settings", acct.name,
            if kind == Kind::Contacts { "CardDAV" } else { "CalDAV" }),
    }
}

pub(crate) fn validate_oauth(cfg: &Config, acct: &Account) -> Result<()> {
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

pub fn check_bearer(acct: &Account, base: &str, dav: &Dav, kind: Kind) -> Result<()> {
    let provider = acct.oauth_provider().context("The linked account must use OAuth")?;
    let url = crate::dav::server_url(base)?;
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

/// The address belongs to Google.
pub fn google_host(base: &str) -> bool {
    url::Url::parse(base).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).is_some_and(|h| {
        ["googleapis.com", "googleusercontent.com", "google.com"].iter().any(|d| h == *d || h.ends_with(&format!(".{d}")))
    })
}

/// Microsoft 365 calendars come from Graph (unless a CalDAV server is set).
pub fn uses_graph(acct: &Account) -> bool {
    matches!(acct.auth, Auth::Oauth2 { provider: Provider::Microsoft, .. }) && acct.cal.as_ref().is_some_and(|d| d.url.is_none() && d.enabled != Some(false))
}

pub fn google_dav(acct: &Account) -> bool {
    if acct.name == LOCAL_PIM || uses_graph(acct) || acct.jmap_calendars() { return false; }
    acct.cal.as_ref().and_then(|c| c.url.as_deref()).and_then(|s| url::Url::parse(s).ok())
        .and_then(|u| u.host_str().map(str::to_owned))
        .map_or_else(|| acct.google_server() || acct.oauth_provider() == Some(Provider::Google),
            |host| matches!(host.as_str(), "apidata.googleusercontent.com" | "www.google.com" | "calendar.google.com" | "caldav.googleapis.com" | "www.googleapis.com"))
}

/// Include enabled mail-account address books and standalone CardDAV accounts.
pub fn contact_accounts(cfg: &Config) -> Vec<Account> {
    let mut v: Vec<Account> = cfg.accounts.iter().filter(|a| a.enabled && a.dav.as_ref().is_some_and(|d| d.enabled != Some(false))).cloned().collect();
    for d in cfg.dav.iter().filter(|d| d.kind == DavKind::Carddav && d.enabled != Some(false)) {
        if let Ok(a) = cfg.pim_account(&d.name) {
            v.push(a);
        }
    }
    v
}

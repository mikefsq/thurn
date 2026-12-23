use crate::{Paths, addressbook::{accounts, client, hint, uses_graph}, config::Account};
use anyhow::{Result, bail};
use thurn_net::dav::Kind;

/// Include contacts-only accounts because a DAV server can also expose calendar homes.
pub fn calendar_servers(cfg: &crate::config::Config) -> Vec<Account> {
    let mut v = crate::calendar::accounts(cfg);
    for a in accounts(cfg) {
        if a.cal.is_none() && !a.jmap_contacts() && !v.iter().any(|b| b.name == a.name) {
            v.push(a);
        }
    }
    v
}

/// Prefer calendar-specific credentials and fall back to the contacts service for legacy setups.
pub(crate) fn calendar_service(acct: &Account) -> Result<Kind> {
    if acct.cal.is_some() {
        return Ok(Kind::Calendars);
    }
    anyhow::ensure!(acct.dav.is_some() && !acct.jmap_contacts(), "account {} has no CalDAV server", acct.name);
    anyhow::ensure!(!uses_graph(acct), "{}: Microsoft 365 calendars are for the calendar app (Graph), not CalDAV", acct.name);
    Ok(Kind::Contacts)
}

/// Discover calendars for a connection check.
pub async fn calendars(acct: &Account, paths: &Paths) -> Result<Vec<thurn_net::dav::Collection>> {
    if crate::graph_calendar::uses_graph(acct) {
        bail!("{}: Microsoft 365 calendars are for the calendar app (Graph), not CalDAV", acct.name);
    }
    // The contacts credential only goes to the contacts server and its allowed origins.
    match calendar_service(acct)? {
        Kind::Calendars => crate::calendar::client(acct, paths).await?.collections(Kind::Calendars).await,
        Kind::Contacts => client(acct, paths, Kind::Contacts).await?.collections(Kind::Calendars).await.map_err(|e| hint(acct, e)),
    }
}

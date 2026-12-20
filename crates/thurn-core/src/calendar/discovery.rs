use super::*;

/// A server calendar, including calendars not yet added to this device.
#[derive(Clone, Debug)]
pub struct AvailableCalendar {
    pub name: String,
    pub url: String,
    pub owner: String,
    pub readonly: bool,
    pub subscribed: bool,
    pub may_share: bool,
    pub details: Details,
    pub components: Vec<String>,
    pub delegated: bool,
}

pub async fn browse(acct: &Account, paths: &Paths) -> Result<Vec<AvailableCalendar>> {
    if Backend::of(acct, None) == Backend::Jmap {
        return crate::jmap_calendar::browse(acct, paths).await;
    }
    if Backend::of(acct, None) == Backend::Graph {
        return crate::graph_calendar::browse(acct, paths).await;
    }
    let c = client(acct, paths).await?;
    let (found, _) = discover(&c, acct).await?;
    Ok(found.iter().filter(|col| col.components.is_empty() ||
        col.components.iter().any(|x| x.eq_ignore_ascii_case("VEVENT")))
        .map(|col| dav_calendar(acct, col)).collect())
}

fn dav_calendar(acct: &Account, col: &thurn_dav::Collection) -> AvailableCalendar {
    let details = Details::dav(col);
    let owner = if details.owned == Some(true) { acct.label().into() }
        else { details.owner.clone().unwrap_or_default() };
    AvailableCalendar {
        name: col.name.clone(), url: col.url.clone(), owner, readonly: !col.writable,
        subscribed: true, may_share: details.rights.share == Some(true),
        components: col.components.clone(), delegated: col.delegated, details,
    }
}

pub(super) async fn current(c: &Client, acct: &Account, cal: &Calendar) -> Result<Details> {
    anyhow::ensure!(acct.name == cal.account, "Calendar account changed");
    let (found, delegated) = discover(c, acct).await?;
    let mut matches = found.iter().filter(|col| col.url == cal.url);
    let col = matches.next().context("Calendar no longer available")?;
    anyhow::ensure!(matches.next().is_none(), "Ambiguous calendar ownership");
    let mut details = Details::dav(col);
    if delegated.is_err() && cal.delegated { details.owned = Some(false); }
    Ok(details)
}

/// Synchronize one account. Large collections can continue on a later pass.
pub async fn sync(acct: &Account, paths: &Paths) -> Result<crate::SyncOutcome> {
    sync_collections(acct, paths, false).await
}

pub(crate) async fn sync_for_archive(acct: &Account, paths: &Paths) -> Result<usize> {
    sync_collections(acct, paths, true).await?.complete()
}

async fn discover(c: &Client, acct: &Account) -> Result<(Vec<thurn_dav::Collection>, Result<()>)> {
    let mut found = c.collections(Kind::Calendars).await?;
    // Delegated calendars use the owner's name and the permissions they granted.
    let delegated = c.delegated().await;
    match &delegated {
        Ok(owners) => {
            for (owner, cols) in owners {
                for col in cols {
                    if let Some(listed) = found.iter_mut().find(|f| f.url == col.url) {
                        listed.delegated = true;
                        if col.discovery.proxy_readonly {
                            listed.discovery.proxy_readonly = true;
                            listed.writable = false;
                        }
                    } else {
                        found.push(thurn_dav::Collection { name: format!("{owner}: {}", col.name), ..col.clone() });
                    }
                }
            }
        }
        // A delegation lookup failure must preserve the existing delegated calendars.
        Err(e) => log::warn!(account = acct.name.as_str(); "delegated calendars could not be listed, keeping them as they were: {e:#}"),
    }
    Ok((found, delegated.map(|_| ())))
}

async fn sync_collections(acct: &Account, paths: &Paths, archiving: bool) -> Result<crate::SyncOutcome> {
    if Backend::of(acct, None) == Backend::Jmap { return crate::jmap_calendar::sync(acct, paths).await.map(Into::into); }
    if Backend::of(acct, None) == Backend::Graph {
        return crate::graph_calendar::sync(acct, paths).await.map(Into::into);
    }
    let c = client(acct, paths).await?;
    let (mut found, delegated) = discover(&c, acct).await?;
    let store = Store::open(paths)?;
    let mut keep = if delegated.is_err() { keep_delegated(&store.calendars()?, &acct.name, &mut found) } else { vec![] };
    if archiving && !keep.is_empty() {
        anyhow::bail!("Could not refresh shared calendars. Try again when they are available.");
    }
    let mut outcome = crate::SyncOutcome::default();
    for col in found {
        if !col.components.is_empty() && !col.components.iter().any(|x| x.eq_ignore_ascii_case("VEVENT") || x.eq_ignore_ascii_case("VTODO")) {
            continue;
        }
        let color = col.color.chars().take(7).collect::<String>();
        let cal = dav_calendar(acct, &col);
        let (id, enabled) = store.discover_calendar(&acct.name, &cal, &color)?;
        keep.push(id);
        if !enabled || cal.details.rights.read == Some(false) {
            anyhow::ensure!(!archiving, "Cannot archive a paused or inaccessible calendar");
            continue;
        }
        crate::dav_sync::collection(&c, &store, Kind::Calendars, id, &col, &mut outcome).await?;
    }
    store.drop_calendars(&acct.name, &keep)?;
    Ok(outcome)
}

/// Keep cached delegation information if discovery fails so a partial listing cannot remove shared
/// calendars.
pub(super) fn keep_delegated(cached: &[crate::store::CalendarRow], account: &str, found: &mut [thurn_dav::Collection]) -> Vec<i64> {
    let mut keep = vec![];
    for r in cached.iter().filter(|r| r.account == account && r.delegated) {
        match found.iter_mut().find(|f| f.url == r.url) {
            Some(f) => f.delegated = true,
            None => keep.push(r.id),
        }
    }
    keep
}


pub async fn create_calendar(acct: &Account, paths: &Paths, name: &str, color: &str) -> Result<()> {
    Backend::of(acct, None).create_collection(acct, paths, name, color).await
}

/// Empty fields leave the existing name or color unchanged.
pub async fn set_calendar(acct: &Account, paths: &Paths, cal: &Calendar, name: &str, color: &str) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && !cal.is_subscription(), "Calendar account changed");
    Backend::of(acct, Some(cal)).rename_collection(acct, paths, cal, name, color).await
}

/// Deletion removes the collection and its contents on the server.
pub async fn delete_calendar(acct: &Account, paths: &Paths, cal: &Calendar) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && !cal.is_subscription(), "Calendar account changed");
    Backend::of(acct, Some(cal)).delete_collection(acct, paths, cal).await
}

#[cfg(test)]
mod tests;

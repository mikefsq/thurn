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

impl AvailableCalendar {
    pub fn contents(&self) -> &'static str {
        let unrestricted = self.details.service == Service::CalDav && self.components.is_empty()
            && self.details.component_status == Some(404);
        let has = |kind: &str| unrestricted || self.components.iter().any(|c| c.eq_ignore_ascii_case(kind));
        match (has("VEVENT"), has("VTODO")) {
            (true, true) => "Events and tasks", (true, false) => "Events",
            (false, true) => "Tasks", _ => "Unknown contents",
        }
    }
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
    let mut rows = found.iter().filter(|col| col.components.is_empty() ||
        col.components.iter().any(|x| x.eq_ignore_ascii_case("VEVENT") || x.eq_ignore_ascii_case("VTODO")))
        .filter_map(|col| dav_calendar(acct, col)).collect();
    if google_dav(acct) && let Ok(api) = google::Api::new(acct, paths).await {
        // CalendarList is supplemental. CalDAV still works if the REST API is disabled.
        if let Err(e) = api.browse(&mut rows).await { log::warn!("Google CalendarList unavailable: {e}"); }
    }
    Ok(rows)
}

fn dav_calendar(acct: &Account, col: &thurn_dav::Collection) -> Option<AvailableCalendar> {
    let details = Details::dav(col);
    let mut components = col.components.clone();
    if google_dav(acct) {
        if components.is_empty() && matches!(details.component_status, None | Some(404)) {
            components.push("VEVENT".into());
        }
        components.retain(|x| !x.eq_ignore_ascii_case("VTODO"));
        if components.is_empty() { return None; }
    }
    let owner = if details.owned == Some(true) { acct.label().into() }
        else { details.owner.clone().unwrap_or_default() };
    Some(AvailableCalendar {
        name: col.name.clone(), url: col.url.clone(), owner, readonly: !col.writable,
        subscribed: true, may_share: details.rights.share == Some(true),
        components, delegated: col.delegated, details,
    })
}

/// A newly created task list is in the user's DAV home. Discover just that
/// list without refreshing unrelated JMAP events or draining the edit queue.
pub(super) async fn discover_created_list(acct: &Account, paths: &Paths, store: &Store, url: &str) -> Result<()> {
    let client = client(acct, paths).await?;
    let collections = client.collections(Kind::Calendars).await?;
    let mut matches = collections.iter().filter(|c| c.url.trim_end_matches('/') == url.trim_end_matches('/'));
    let col = matches.next().context("Created task list not returned by CalDAV discovery")?;
    anyhow::ensure!(matches.next().is_none(), "Ambiguous CalDAV task list");
    let cal = dav_calendar(acct, col).context("Missing task list details")?;
    store.discover_calendar(&acct.name, &cal, &col.color.chars().take(7).collect::<String>())?;
    Ok(())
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

/// Marks a sync that failed on tasks after the calendars had finished.
#[derive(Debug)]
pub struct TaskSyncFailed {
    /// The calendar result, if this account syncs calendars.
    pub calendars: Option<crate::SyncOutcome>,
}

impl std::fmt::Display for TaskSyncFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Task sync failed") }
}

/// Synchronize one account. Large collections can continue on a later pass.
/// A task failure carries [`TaskSyncFailed`].
pub async fn sync(acct: &Account, paths: &Paths) -> Result<crate::SyncOutcome> {
    sync_services(acct, paths, false).await
}

pub(crate) async fn sync_for_archive(acct: &Account, paths: &Paths) -> Result<usize> {
    sync_services(acct, paths, true).await?.complete()
}

async fn sync_services(acct:&Account,paths:&Paths,archiving:bool)->Result<crate::SyncOutcome> {
    let calendars = if acct.calendars_enabled() {
        Some(sync_collections(acct,paths,archiving,false).await?)
    } else { None };
    sync_tasks(acct, paths, archiving, calendars.unwrap_or_default()).await.context(TaskSyncFailed { calendars })
}

/// Add the account's task results to its calendar results.
async fn sync_tasks(acct:&Account,paths:&Paths,archiving:bool,mut outcome:crate::SyncOutcome)->Result<crate::SyncOutcome> {
    let service = task_service(acct);
    let dav_tasks = service == Some(Service::CalDav);
    if dav_tasks && (!acct.calendars_enabled() || acct.jmap_calendars()) {
        let dav = backend::task_dav(acct)?;
        let more = sync_collections(&dav,paths,archiving,true).await.context("Check task access or the DAV app password")?;
        outcome.changes += more.changes;
        outcome.pending_pages += more.pending_pages;
    } else if let Some(s) = service.filter(|s| s.native_tasks()) {
        let mut refreshed = std::collections::HashSet::new();
        let result = tasks::native::sync(acct,paths,s,&[],&mut refreshed).await;
        if !archiving && outcome.pending_pages == 0 && !refreshed.is_empty() {
            tasks::queue::flush(acct,paths,Some(&refreshed)).await?;
        }
        outcome.changes += result?;
        return Ok(outcome);
    }
    if service.is_some() && !archiving && outcome.pending_pages==0 {tasks::queue::flush(acct,paths,None).await?;}
    Ok(outcome)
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

async fn sync_collections(acct: &Account, paths: &Paths, archiving: bool, only_tasks:bool) -> Result<crate::SyncOutcome> {
    if Backend::of(acct, None) == Backend::Jmap { return crate::jmap_calendar::sync(acct, paths).await.map(Into::into); }
    if Backend::of(acct, None) == Backend::Graph {
        return crate::graph_calendar::sync(acct, paths).await.map(Into::into);
    }
    let c = client(acct, paths).await?;
    let store = Store::open(paths)?;
    let cached = store.calendars()?;
    let (mut found, delegated) = discover(&c, acct).await?;
    let mut keep = if delegated.is_err() { keep_delegated(&cached, &acct.name, &mut found) } else { vec![] };
    if archiving && !keep.is_empty() {
        anyhow::bail!("Could not refresh shared calendars. Try again when they are available.");
    }
    let mut outcome = crate::SyncOutcome::default();
    for col in found {
        if !col.components.is_empty() && !col.components.iter().any(|x| x.eq_ignore_ascii_case("VEVENT") || x.eq_ignore_ascii_case("VTODO")) {
            continue;
        }
        let color = col.color.chars().take(7).collect::<String>();
        let Some(cal) = dav_calendar(acct, &col) else { continue };
        let supports = |name:&str| cal.components.iter().any(|x| x.eq_ignore_ascii_case(name)) ||
            (cal.components.is_empty() && cal.details.component_status == Some(404));
        if only_tasks && !supports("VTODO") || !only_tasks && !acct.tasks_enabled() && !supports("VEVENT") { continue; }
        let (id, enabled) = store.discover_calendar(&acct.name, &cal, &color)?;
        keep.push(id);
        if !enabled || cal.details.rights.read == Some(false) {
            anyhow::ensure!(!archiving, "Cannot archive a paused or inaccessible calendar");
            continue;
        }
        crate::dav_sync::collection(&c, &store, Kind::Calendars, id, &col, &mut outcome).await?;
    }
    prune_dav(&store, &acct.name, cached, keep)?;
    Ok(outcome)
}

// A task list created while discovery was in flight cannot appear in that
// response. Only prune DAV collections that existed before the request.
fn prune_dav(store: &Store, account: &str, cached: Vec<crate::store::CalendarRow>, mut keep: Vec<i64>) -> Result<()> {
    let before: std::collections::HashSet<_> = cached.into_iter()
        .filter(|c| c.account == account && c.details.service == Service::CalDav)
        .map(|c| (c.id, c.url)).collect();
    store.transaction(|s| {
        for c in s.calendars()? {
            if c.account == account && (c.details.service != Service::CalDav || !before.contains(&(c.id, c.url))) {
                keep.push(c.id);
            }
        }
        s.drop_calendars(account, &keep)
    })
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
    create_collection(acct, paths, CollectionKind::Events, None, name, color).await.map(drop)
}

/// Empty fields leave the existing name or color unchanged.
pub async fn set_calendar(acct: &Account, paths: &Paths, cal: &Calendar, name: &str, color: &str) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && !cal.is_subscription(), "Calendar account changed");
    if cal.details.service.native_tasks() { return tasks::native::change_list(acct,paths,cal,Some(name)).await; }
    Backend::of(acct, Some(cal)).rename_collection(acct, paths, cal, name, color).await
}

/// Deletion removes the collection and its contents on the server.
pub async fn delete_calendar(acct: &Account, paths: &Paths, cal: &Calendar, remove_contents: bool) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && !cal.is_subscription(), "Calendar account changed");
    anyhow::ensure!(remove_contents || cal.details.service == Service::Jmap,
        "Confirm deletion of the collection and its contents with --remove-contents");
    if cal.details.service.native_tasks() { return tasks::native::change_list(acct,paths,cal,None).await; }
    Backend::of(acct, Some(cal)).delete_collection(acct, paths, cal, remove_contents).await
}

#[cfg(test)]
mod tests;

//! Calendar management jobs. Run these on a worker after user confirmation.
use crate::{
    Paths, accounts,
    calendar::{self as cal, Access, AvailableCalendar, Calendar, Share, Sharing},
    config::{Account, Config},
    send::block_on,
    store::Store,
};
use anyhow::{Context, Result};

/// Available actions depend on the provider, ownership and type of subscription.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Info,
    Sharing,
    Pause,
    Resume,
    Join,
    Leave,
    LeaveGoogle,
    ProviderDefault,
    RemoveSubscription,
    DeleteList,
    DeleteCalendar,
}

pub fn actions(cfg: &Config, c: &Calendar) -> (Vec<Action>, Vec<Action>) {
    use Action::*;
    let remote = !c.is_local() && !c.is_subscription();
    let mut primary = vec![Info];
    if remote && !c.details.service.native_tasks() {
        primary.push(Sharing);
    }
    if c.is_subscription() {
        primary.push(RemoveSubscription);
    } else if c.can_delete() {
        primary.push(if c.has_tasks() && !c.has_events() {
            DeleteList
        } else {
            DeleteCalendar
        });
    }
    let mut more = vec![];
    if remote {
        more.push(if c.sync_enabled { Pause } else { Resume });
        if c.details.service == cal::Service::Jmap
            && let Some(subscribed) = c.details.subscribed
        {
            more.push(if subscribed { Leave } else { Join });
        } else if (c.delegated || c.details.owned == Some(false))
            && cfg
                .pim_account(&c.account)
                .is_ok_and(|a| cal::google_dav(&a))
        {
            more.push(LeaveGoogle);
        }
    }
    if c.details.service == cal::Service::Jmap
        && c.can_add()
        && c.details.default_calendar != Some(true)
    {
        more.push(ProviderDefault);
    }
    (primary, more)
}

pub fn subscribe(
    paths: &Paths,
    name: &str,
    url: &str,
    colour: &str,
    refresh: &str,
) -> Result<String> {
    let cfg =
        accounts::add_subscription(&paths.config_file, name, url, Some(colour), Some(refresh))?;
    block_on(cal::sync_subscriptions(&cfg, paths, true))?;
    Ok(format!("Subscribed to {name}"))
}

pub fn update(
    cfg: &Config,
    paths: &Paths,
    c: &Calendar,
    name: &str,
    colour: &str,
) -> Result<String> {
    if c.is_subscription() {
        let s = cal::subscription(cfg, c).context("Subscription unavailable")?;
        let next = accounts::set_subscription(&paths.config_file, &s.name, name, colour)?;
        // Reflect a feed rename immediately without downloading the feed again.
        if let Some(s) = next.subscriptions.iter().find(|x| x.url == s.url) {
            Store::open(paths)?.upsert_calendar(
                cal::SUBSCRIPTIONS,
                &c.url,
                &s.name,
                s.color.as_deref().unwrap_or(""),
                true,
                false,
            )?;
        }
    } else {
        block_on(cal::set_calendar(
            &cfg.pim_account(&c.account)?,
            paths,
            c,
            name,
            colour,
        ))?;
    }
    Ok("Saved".into())
}

pub fn remove(cfg: &Config, paths: &Paths, c: &Calendar) -> Result<String> {
    if c.is_subscription() {
        let s = cal::subscription(cfg, c).context("Subscription unavailable")?;
        let next = accounts::remove_subscription(&paths.config_file, &s.name)?;
        let _ = block_on(cal::sync_subscriptions(&next, paths, false));
        return Ok(format!("Unsubscribed from {}", s.name));
    }
    block_on(cal::delete_calendar(
        &cfg.pim_account(&c.account)?,
        paths,
        c,
        true,
    ))?;
    Ok(format!("Deleted {}", c.name))
}

pub fn provider_default(a: &Account, paths: &Paths, c: &Calendar) -> Result<String> {
    block_on(cal::set_provider_default(a, paths, c))?;
    Ok(format!("Provider default · {}", c.name))
}

pub fn set_sync(a: &Account, paths: &Paths, c: &Calendar, enabled: bool) -> Result<String> {
    Store::open(paths)?.set_calendar_sync(c, enabled)?;
    if !enabled {
        return Ok(format!("Sync paused · {}", c.name));
    }
    block_on(cal::sync(a, paths)).context("Sync enabled. Refresh failed.")?;
    Ok(format!("Sync resumed · {}", c.name))
}

pub fn browse(a: &Account, paths: &Paths, email: Option<&str>) -> Result<Vec<AvailableCalendar>> {
    match email {
        Some(email) => block_on(cal::find_shared(a, paths, email)),
        None => block_on(cal::browse(a, paths)),
    }
}

pub fn add(a: &Account, paths: &Paths, c: &AvailableCalendar) -> Result<String> {
    if !c.subscribed {
        block_on(cal::membership(a, paths, c, true))?;
        return Ok(format!("Subscribed to {}", c.name));
    }
    let outcome = block_on(cal::sync(a, paths))?;
    anyhow::ensure!(
        Store::open(paths)?
            .calendars()?
            .iter()
            .any(|r| r.account == a.name && r.url == c.url),
        if cal::google_dav(a) {
            "Enable this calendar in Google’s calendar sync settings, then refresh."
        } else {
            "The server did not return this calendar during sync."
        }
    );
    Ok(format!("Added {} ({outcome})", c.name))
}

pub enum Membership<'a> {
    Google(&'a str),
    Calendar(&'a Calendar),
}
pub fn membership(a: &Account, paths: &Paths, which: Membership<'_>, join: bool) -> Result<()> {
    match which {
        Membership::Google(key) => block_on(cal::google_membership(a, paths, key, join)),
        Membership::Calendar(c) => block_on(cal::change_membership(a, paths, c, join)),
    }
}

pub fn sharing(a: &Account, paths: &Paths, c: &Calendar) -> Result<Sharing> {
    block_on(cal::sharing(a, paths, c))
}

pub fn change_share(
    a: &Account,
    paths: &Paths,
    list: &Sharing,
    person: Option<&Share>,
    email: &str,
    access: Option<Access>,
) -> Result<String> {
    block_on(cal::change_share(a, paths, list, person, email, access))?;
    Ok("Calendar sharing updated".into())
}

pub fn needs_location(account: &Account, kind: cal::CollectionKind) -> bool {
    account.name != crate::config::LOCAL_PIM
        && !thurn_pim::graph_calendar::uses_graph(account)
        && !cal::google_dav(account)
        && !(kind == cal::CollectionKind::Tasks
            && cal::task_service(account).is_some_and(cal::Service::native_tasks))
}

pub fn creation_targets(
    account: &Account,
    paths: &Paths,
    kind: cal::CollectionKind,
) -> Result<Vec<(String, String)>> {
    block_on(cal::creation_targets_for(account, paths, kind))
}

pub fn create(
    account: &Account,
    paths: &Paths,
    kind: cal::CollectionKind,
    home: Option<&str>,
    name: &str,
    colour: &str,
) -> Result<(cal::TaskListId, String)> {
    let c = block_on(cal::create_collection(
        account, paths, kind, home, name, colour,
    ))?;
    Ok((
        c.task_list_id(),
        format!("Created {} · {}", c.name, c.contents()),
    ))
}

pub fn import(
    review: cal::ImportPlan,
    cfg: &Config,
    paths: &Paths,
    name: &str,
) -> Result<String, String> {
    let skipped = review.skipped.len();
    block_on(review.apply(cfg, paths))
        .map(|n| format!("Imported {n} items into {name} · {skipped} skipped"))
        .map_err(|e| format!("{e:#}"))
}

//! JMAP calendars. Keep the server's JSCalendar object alongside the
//! iCalendar projection consumed by the agenda, reminders and calendar window.
use crate::calendar::{Calendar, Object, AvailableCalendar, Details, Rights, Service};
use crate::jmap::collections::{CollectionApi, array, field, revision};
use crate::{Paths, config::Account, store::Store};
use anyhow::{Context, Result, ensure};
use calcard_next::{icalendar::ICalendar, jscalendar::JSCalendar};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use thurn_ical::ical::Component;

pub(crate) use thurn_net::jmap::transport::CALENDARS;
const STATE: &str = "jmap.calendar.snapshot";
// Bump when the same JSCalendar object produces a different local VCALENDAR.
const PROJECTION_VERSION: u32 = 1;

pub async fn test_bearer(acct: &Account, token: &str) -> Result<()> {
    let client = crate::jmap::session_with_credentials(
        acct,
        jmap_client::client::Credentials::bearer(token),
    )
    .await?;
    let api = CollectionApi::from_session(acct, &client, CALENDARS)?;
    api.call("Calendar/get", json!({"ids":[]})).await?;
    Ok(())
}

mod sharing;
pub use sharing::{Access, Share, Sharing, change_share, sharing, find_shared, membership};

pub async fn test(acct: &Account, paths: &Paths) -> Result<usize> {
    Ok(browse(acct, paths).await?.len())
}

mod rights;

const PREFIX: &str = "jmap-account:";

struct Scope {
    api: CollectionApi,
    owner: String,
    shared: bool,
}

impl Scope {
    fn prefix(&self) -> String { format!("{PREFIX}{}:", self.api.account) }
    fn state_key(&self) -> String { format!("{STATE}:{}", self.api.account) }
}

fn scopes(acct: &Account, client: &crate::jmap::Client) -> Result<Vec<Scope>> {
    let session = client.session();
    let api = CollectionApi::from_session(acct, client, CALENDARS)?;
    ensure!(!api.account.is_empty() && !api.account.contains(':'), "Invalid calendar account ID");
    let owner = session
        .account(&api.account)
        .context("Missing calendar account")?
        .name()
        .to_owned();
    let mut all = vec![Scope {
        api,
        owner,
        shared: false,
    }];
    for id in session.accounts() {
        if id == &all[0].api.account {
            continue;
        }
        let Some(owner) = session
            .account(id)
            .filter(|a| a.capability(CALENDARS).is_some())
        else {
            continue;
        };
        ensure!(
            !id.is_empty() && !id.contains(':'),
            "Invalid shared account ID"
        );
        let api = CollectionApi::for_account(acct, client, CALENDARS, id.clone())?;
        all.push(Scope {
            api,
            owner: owner.name().into(),
            shared: true,
        });
    }
    all[1..].sort_by(|a, b| a.owner.cmp(&b.owner));
    Ok(all)
}

fn source(url: &str) -> Result<(&str, &str)> {
    url.strip_prefix(PREFIX).and_then(|s| s.split_once(':'))
        .filter(|(account, id)| !account.is_empty() && !id.is_empty())
        .context("Sync this calendar to confirm its JMAP account before editing")
}

fn for_url(acct: &Account, client: &crate::jmap::Client, url: &str) -> Result<CollectionApi> {
    CollectionApi::for_account(acct, client, CALENDARS, source(url)?.0.to_owned())
}

async fn for_calendar(acct: &Account, paths: &Paths, cal: &Calendar) -> Result<CollectionApi> {
    ensure!(acct.name == cal.account, "Calendar account changed");
    calendar_id(cal)?;
    let client = crate::jmap::session(acct, paths).await?;
    for_url(acct, &client, &cal.url)
}

pub(crate) fn same_source(a: &Calendar, b: &Calendar) -> Result<bool> {
    Ok(source(&a.url)?.0 == source(&b.url)?.0)
}

fn readable(cal: &Value) -> bool {
    cal["myRights"]["mayReadItems"] == true
}

fn details(api: &CollectionApi, cal: &Value) -> Details {
    let account = api.client.calendar_account(&api.account);
    let owned = account.owner.as_ref().zip(account.principal.as_ref()).map(|(o, p)| o == p);
    Details {
        service: Service::Jmap, cal_dav_url:cal["calDavUrl"].as_str().map(str::to_owned), remote_account: Some(api.account.clone()),
        owner: account.owner, principal: account.principal, owned,
        rights: rights::effective(api.read_only(), cal, account.may_create),
        default_calendar: cal["isDefault"].as_bool(), subscribed: cal["isSubscribed"].as_bool(),
        server_visible: cal["isVisible"].as_bool(), ..Default::default()
    }
}

fn available(scope: &Scope, cal: &Value) -> Result<AvailableCalendar> {
    let details = Details {
        account_label: Some(scope.owner.clone()), primary: Some(!scope.shared), ..details(&scope.api, cal)
    };
    let r = &details.rights;
    Ok(AvailableCalendar {
        name: field(cal, "name")?.into(), owner: scope.owner.clone(),
        url: format!("{}{}", scope.prefix(), field(cal, "id")?),
        components: vec!["VEVENT".into()], delegated: !details.owned.unwrap_or(!scope.shared),
        readonly: ![r.add, r.edit, r.private, r.rsvp].contains(&Some(true)),
        subscribed: details.subscribed != Some(false), may_share: r.share == Some(true), details,
    })
}

pub(crate) async fn browse(
    acct: &Account,
    paths: &Paths,
) -> Result<Vec<crate::calendar::AvailableCalendar>> {
    let client = crate::jmap::session(acct, paths).await?;
    let mut calendars = Vec::new();
    for scope in scopes(acct, &client)? {
        let page = scope.api.call("Calendar/get", json!({})).await?;
        for cal in array(&page, "list")? {
            if !readable(cal) {
                continue;
            }
            calendars.push(available(&scope, cal)?);
        }
    }
    Ok(calendars)
}

fn as_ical(event: &Value) -> Result<String> {
    let mut item = event.as_object().context("Invalid CalendarEvent")?.clone();
    field(event, "uid")?;
    field(event, "start")?;
    item.insert("@type".into(), json!("Event"));
    for property in ["id", "calendarIds", "baseEventId", "isOrigin", "isDraft"] {
        item.remove(property);
    }
    // The converter takes a JSCalendar group to construct a VCALENDAR with
    // one VEVENT for the master and additional components for its exceptions.
    let mut entries = Vec::new();
    if let Some(Value::Object(overrides)) = item.remove("recurrenceOverrides") {
        let mut dates = serde_json::Map::new();
        for (date, patch) in overrides {
            let patch = patch.as_object().context("Invalid recurrence override")?;
            if patch.is_empty() || patch.get("excluded") == Some(&Value::Bool(true)) {
                dates.insert(date, Value::Object(patch.clone()));
                continue;
            }
            // Thurn's occurrence renderer expects a complete exception. JSCalendar
            // supplies only the properties that differ from the original instance.
            let mut instance = item.clone();
            // JSCalendar 1.0 uses arrays, 2.0 uses a single rule. Neither
            // belongs on the detached VEVENT for a moved occurrence.
            for key in [
                "recurrenceRule",
                "recurrenceRules",
                "excludedRecurrenceRules",
            ] {
                instance.remove(key);
            }
            let mut instance = Value::Object(instance);
            instance["start"] = json!(date);
            for (path, value) in patch {
                let (parent, leaf) = match path.rsplit_once('/') {
                    Some((path, leaf)) => (
                        instance
                            .pointer_mut(&format!("/{path}"))
                            .context("Invalid override path")?,
                        leaf,
                    ),
                    None => (&mut instance, path.as_str()),
                };
                let parent = parent.as_object_mut().context("Invalid override parent")?;
                let key = crate::jmap::collections::pointer_unescape(leaf);
                if value.is_null() {
                    parent.remove(&key);
                } else {
                    parent.insert(key, value.clone());
                }
            }
            instance["recurrenceId"] = json!(date);
            instance["recurrenceIdTimeZone"] = event["timeZone"].clone();
            entries.push(instance);
        }
        item.insert("recurrenceOverrides".into(), Value::Object(dates));
    }
    entries.insert(0, Value::Object(item));
    let group = json!({"@type":"Group", "entries":entries}).to_string();
    let ical = JSCalendar::<String, String>::parse(&group)
        .map_err(anyhow::Error::msg)?
        .into_icalendar()
        .context("Invalid JSCalendar event")?
        .to_string();
    Ok(ical)
}

#[derive(Default)]
struct Updates {
    events: Vec<Value>,
    removed: HashSet<String>,
    full: bool,
}

/// Change pages read before a full listing is cheaper than continuing.
const MAX_CHANGE_PAGES: usize = 1000;

/// None: too many changes to follow, so list the calendars in full.
async fn delta(api: &CollectionApi, old: &str, current: &str) -> Result<Option<Updates>> {
    let mut updates = Updates::default();
    let mut ids = HashSet::new();
    let mut since = old.to_string();
    let mut pages = HashSet::new();
    loop {
        ensure!(
            pages.insert(since.clone()),
            "CalendarEvent/changes repeated a state"
        );
        if pages.len() > MAX_CHANGE_PAGES {
            log::info!("JMAP calendars: more than {MAX_CHANGE_PAGES} pages of changes, listing in full");
            return Ok(None);
        }
        let page = api
            .call("CalendarEvent/changes", json!({"sinceState":since}))
            .await?;
        ensure!(
            field(&page, "oldState")? == since,
            "Unexpected calendar change state"
        );
        for group in ["created", "updated", "destroyed"] {
            for id in array(&page, group)? {
                let id = id.as_str().context("Invalid changed event ID")?;
                if group == "destroyed" {
                    ids.remove(id);
                    updates.removed.insert(id.to_owned());
                } else {
                    updates.removed.remove(id);
                    ids.insert(id.to_owned());
                }
            }
        }
        since = field(&page, "newState")?.to_string();
        if !page["hasMoreChanges"]
            .as_bool()
            .context("Missing hasMoreChanges")?
        {
            break;
        }
    }
    ensure!(
        since == current,
        "Calendar events changed during sync; retry"
    );
    fetch_events(api, current, ids, &mut updates).await?;
    Ok(Some(updates))
}

async fn fetch_events(
    api: &CollectionApi,
    current: &str,
    ids: HashSet<String>,
    updates: &mut Updates,
) -> Result<()> {
    let ids: Vec<_> = ids.into_iter().collect();
    let mut pending = &ids[..];
    while !pending.is_empty() {
        let chunk = &pending[..pending.len().min(api.page().await?)];
        pending = &pending[chunk.len()..];
        let mut page = api.call("CalendarEvent/get", json!({"ids": chunk})).await?;
        ensure!(
            field(&page, "state")? == current,
            "Calendar events changed during sync; retry"
        );
        let mut expected: HashSet<&str> = chunk.iter().map(String::as_str).collect();
        for event in crate::jmap::collections::take_array(&mut page, "list")? {
            ensure!(
                expected.remove(field(&event, "id")?),
                "Unexpected event in CalendarEvent/get"
            );
            updates.events.push(event);
        }
        ensure!(expected.is_empty(), "Incomplete CalendarEvent/get; retry");
    }
    Ok(())
}

// Convert outside the SQLite write transaction. Changed or removed remote
// events are handled by the delta instead of replaying their old contents.
async fn refresh_projections(
    store: &Store,
    account: &str,
    prefix: &str,
    api: &CollectionApi,
    state: &str,
    updates: &mut Updates,
) -> Result<Vec<(i64, String, String)>> {
    let incoming: HashSet<_> = updates
        .events
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    let mut missing = HashSet::new();
    let mut changed = Vec::new();
    store.visit_jmap_events(account, prefix, |id, key, etag, raw, old| {
        if incoming.contains(key) || updates.removed.contains(key) {
            return;
        }
        let event = raw.and_then(|s| serde_json::from_str::<Value>(s).ok());
        let data = event
            .as_ref()
            .filter(|e| e["id"] == key && revision(e) == etag)
            .and_then(|e| as_ical(e).ok());
        match data {
            Some(data) if data != old => changed.push((id, etag.to_owned(), data)),
            Some(_) => {}
            None => {
                missing.insert(key.to_owned());
            }
        }
    })?;
    // Older or damaged cache entries may have no usable original JSON.
    fetch_events(api, state, missing, updates).await?;
    Ok(changed)
}

pub(crate) async fn sync(acct: &Account, paths: &Paths) -> Result<usize> {
    let client = crate::jmap::session(acct, paths).await?;
    sync_with(acct, paths, &client).await
}

async fn sync_with(acct: &Account, paths: &Paths, client: &crate::jmap::Client) -> Result<usize> {
    let store = Store::open(paths)?;
    let sources = scopes(acct, client)?;
    store.scope_calendar_urls(&acct.name, STATE)?;
    let mut changed = 0;
    for scope in &sources {
        changed += sync_scope(acct, &store, scope)
            .await
            .with_context(|| format!("Syncing calendars for {}", scope.owner))?;
    }
    // Only reconcile removed owners after all advertised accounts succeeded.
    store.transaction(|s| {
        let mut keep = Vec::new();
        for row in s.calendars()?.iter().filter(|c| c.account == acct.name) {
            if let Ok((id, _)) = source(&row.url)
                && !sources.iter().any(|sc| sc.api.account == id)
            {
                s.set_state(&acct.name, &format!("{STATE}:{id}"), None)?;
                continue;
            }
            keep.push(row.id);
        }
        s.drop_calendars(&acct.name, &keep)
    })?;
    Ok(changed)
}

/// Reconciliation of one owner must leave all other owners untouched.
fn retain_calendars(store: &Store, account: &str, scope: &Scope, mut keep: Vec<i64>) -> Result<()> {
    let prefix = scope.prefix();
    for row in store
        .calendars()?
        .into_iter()
        .filter(|r| r.account == account)
    {
        if !row.url.starts_with(&prefix) {
            keep.push(row.id);
        }
    }
    store.drop_calendars(account, &keep)
}

async fn sync_scope(acct: &Account, store: &Store, scope: &Scope) -> Result<usize> {
    // The GUI and CLI can refresh the same owner concurrently. Re-fetch only
    // that owner's reads if another writer committed a different snapshot.
    for _ in 0..3 {
        if let Some(changed) = sync_scope_once(acct, store, scope).await? {
            return Ok(changed);
        }
    }
    anyhow::bail!("Concurrent calendar sync; retry")
}

async fn sync_scope_once(acct: &Account, store: &Store, scope: &Scope) -> Result<Option<usize>> {
    let api = &scope.api;
    let prefix = scope.prefix();
    let state_key = scope.state_key();
    let previous = store.state(&acct.name, &state_key)?;
    let (calendars, head) = if scope.shared {
        (api.call("Calendar/get", json!({})).await?, None)
    } else {
        let (list, state) = api.list_and_state("Calendar/get", "CalendarEvent/get").await?;
        (list, Some(state))
    };
    let cal_state = field(&calendars, "state")?;
    // Keep subscription and access metadata even when no events can be read.
    // Discard stale bodies and the cursor, so resubscribing starts a full sync.
    let list = array(&calendars, "list")?;
    let paused: HashSet<_> = store.calendars()?.into_iter().filter(|c| c.account == acct.name && !c.sync_enabled)
        .map(|c| c.url).collect();
    if !list.iter().any(|c| readable(c) && c["isSubscribed"] != false
        && !paused.contains(&format!("{prefix}{}", c["id"].as_str().unwrap_or_default()))) {
        return store.transaction(|s| {
            if s.state(&acct.name, &state_key)? != previous {
                return Ok(None);
            }
            let mut keep = Vec::new();
            for cal in list {
                let (id, _) = s.discover_calendar(&acct.name, &available(scope, cal)?, cal["color"].as_str().unwrap_or(""))?;
                keep.push(id);
            }
            retain_calendars(s, &acct.name, scope, keep)?;
            s.set_state(&acct.name, &state_key, None)?;
            Ok(Some(0))
        });
    }
    let head = match head {
        Some(head) => head,
        None => api.call("CalendarEvent/get", json!({"ids":[]})).await?,
    };
    let state = field(&head, "state")?;
    // Some servers update membership or privileges without advancing the calendar state.
    let mut sorted: Vec<_> = list.iter().collect();
    sorted.sort_by_key(|c| c["id"].as_str());
    let visibility: Vec<_> = sorted.iter().map(|c| (&c["id"], &c["isSubscribed"], &c["myRights"])).collect();
    let access = crate::store::digest(&serde_json::to_vec(&visibility)?);
    let stamp = json!([
        api.account,
        cal_state,
        state,
        api.read_only(),
        PROJECTION_VERSION,
        scope.owner, scope.shared, api.client.calendar_account(&api.account), access,
        sorted.iter().map(|c| (&c["isVisible"], &c["calDavUrl"])).collect::<Vec<_>>()
    ])
    .to_string();
    let current = store.state(&acct.name, &state_key)?;
    if current.as_ref() == Some(&stamp) {
        log::debug!(account = acct.name.as_str(); "JMAP calendar: skip; reason=calendar, access and event states unchanged");
        return Ok(Some(0));
    }
    if current != previous {
        return Ok(None);
    }

    // Earlier snapshots have just the three state tokens and optionally the read-only flag.
    let checkpoint = previous
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let mut changes = None;
    if let Some(checkpoint) = &checkpoint
        && checkpoint[0] == api.account
        && checkpoint[1] == cal_state
        && (checkpoint[8].is_null() || checkpoint[8] == access)
        && let Some(old) = checkpoint[2].as_str()
    {
        if old == state {
            changes = Some(Updates::default());
        } else {
            match delta(api, old, state).await {
                Ok(d) => changes = d,
                Err(e)
                    if matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Method(m))
                        if *m.error() == jmap_client::core::error::MethodErrorType::CannotCalculateChanges) => {}
                Err(e) => return Err(e),
            }
        }
    }
    let reason = if changes.is_some() { "compatible checkpoint" }
        else if previous.is_none() { "initial discovery" }
        else { "calendar or access changed, or event delta unavailable" };
    log::debug!(account = acct.name.as_str(); "JMAP calendar: full={} reason={reason}", changes.is_none());
    let mut updates = match changes {
        Some(d) => d,
        None => Updates {
            events: api.snapshot("CalendarEvent", state).await?,
            full: true,
            ..Default::default()
        },
    };
    let projections = if !updates.full
        && checkpoint
            .as_ref()
            .is_some_and(|s| s[4] != PROJECTION_VERSION)
    {
        refresh_projections(store, &acct.name, &prefix, api, state, &mut updates).await?
    } else {
        Vec::new()
    };

    store.transaction(|s| {
        let current = s.state(&acct.name, &state_key)?;
        if current != previous {
            return Ok((current.as_ref() == Some(&stamp)).then_some(0));
        }
        let mut locals = HashMap::new();
        let mut paused = Vec::new();
        let mut missing = HashMap::new();
        let mut unsubscribed = HashSet::new();
        let mut changed = s.update_jmap_projections(&projections)?;
        for cal in list {
            let key = field(cal, "id")?;
            let calendar = available(scope, cal)?;
            let (id, enabled) = s.discover_calendar(&acct.name, &calendar, cal["color"].as_str().unwrap_or(""))?;
            let inactive = !calendar.subscribed || !readable(cal);
            if inactive || !enabled {
                paused.push(id);
                unsubscribed.insert(key);
                continue;
            }
            ensure!(locals.insert(key, id).is_none(), "Duplicate calendar ID");
            if updates.full {
                missing.insert(id, s.dav_etags(thurn_net::dav::Kind::Calendars, id)?);
            }
        }
        for event in updates.events.drain(..) {
            let key = field(&event, "id")?;
            let memberships = event["calendarIds"]
                .as_object()
                .context("Missing calendar memberships")?;
            let mut ical = None;
            let raw = event.to_string();
            let etag = revision(&event);
            for (cal, member) in memberships {
                ensure!(member == &Value::Bool(true), "Invalid calendar membership");
                if unsubscribed.contains(cal.as_str()) {
                    continue;
                }
                let id = *locals
                    .get(cal.as_str())
                    .context("Unknown calendar; retry sync")?;
                if let Some(entries) = missing.get_mut(&id) {
                    entries.remove(key);
                }
                if ical.is_none() {
                    ical = Some(
                        as_ical(&event)
                            .with_context(|| format!("Converting calendar event {key}"))?,
                    );
                }
                changed += s.put_jmap_event(id, key, &etag, ical.as_ref().unwrap(), &raw)?;
            }
            if !updates.full {
                for (cal, id) in &locals {
                    if !memberships.contains_key(*cal) {
                        changed += s.delete_event(*id, key)? as usize;
                    }
                }
            }
        }
        for id in locals.values() {
            for key in &updates.removed {
                changed += s.delete_event(*id, key)? as usize;
            }
        }
        for (id, stale) in missing {
            for key in stale.keys() {
                changed += s.delete_event(id, key)? as usize;
            }
        }
        paused.extend(locals.into_values());
        retain_calendars(s, &acct.name, scope, paused)?;
        s.set_state(&acct.name, &state_key, Some(&stamp))?;
        Ok(Some(changed))
    })
}

fn calendar_id(cal: &Calendar) -> Result<&str> {
    Ok(source(&cal.url)?.1)
}

fn event_data(root: &Component) -> Result<Value> {
    let group = ICalendar::parse(root.to_string())
        .map_err(|_| anyhow::anyhow!("Invalid iCalendar event"))?
        .into_jscalendar_with_opt::<String, String>(
            calcard_next::jscalendar::import::ConversionOptions {
                include_ical_components: false,
                return_first: false,
            },
        )?;
    let mut group = serde_json::to_value(group.0)?;
    let entries = group["entries"]
        .as_array_mut()
        .context("Missing calendar events")?;
    ensure!(entries.len() == 1, "Expected a single event or series");
    let mut event = entries.pop().unwrap();
    let props = event.as_object_mut().context("Invalid calendar event")?;
    for key in ["created", "updated", "prodId", "version"] {
        props.remove(key);
    }
    field(&event, "uid")?;
    field(&event, "start")?;
    Ok(event)
}

// Compare both projections of the editor's iCalendar. Only send changed properties,
// leaving server extensions and the rest of a partially represented object intact.
fn event_patch(
    before: &Value,
    after: &Value,
    remote: &Value,
    path: &str,
    patch: &mut serde_json::Map<String, Value>,
) {
    if before == after {
        return;
    }
    if let (Some(old), Some(new), Some(_)) =
        (before.as_object(), after.as_object(), remote.as_object())
    {
        for key in old
            .keys()
            .chain(new.keys().filter(|k| !old.contains_key(*k)))
        {
            // Keep a JSCalendar 1.0 series in its original format on edits.
            // Removing the rule must also clear the server's plural property.
            if path.is_empty()
                && key == "recurrenceRule"
                && remote[key].is_null()
                && remote["recurrenceRules"]
                    .as_array()
                    .is_some_and(|rules| rules.len() == 1)
            {
                if before[key] != after[key] {
                    let rules = if after[key].is_null() {
                        Value::Null
                    } else {
                        json!([after[key]])
                    };
                    patch.insert("recurrenceRules".into(), rules);
                }
                continue;
            }
            let escaped = crate::jmap::collections::pointer_escape(key);
            let child = if path.is_empty() {
                escaped
            } else {
                format!("{path}/{escaped}")
            };
            event_patch(&before[key], &after[key], &remote[key], &child, patch);
        }
    } else if remote != after {
        patch.insert(path.to_owned(), after.clone());
    }
}

async fn set(
    api: &CollectionApi,
    kind: &str,
    op: &str,
    key: &str,
    data: Value,
    state: Option<&str>,
) -> Result<String> {
    ensure!(!api.read_only(), "JMAP account is read only");
    let mut args = if op == "destroy" {
        json!({"destroy":[key]})
    } else {
        json!({(op):{(key):data}})
    };
    if let Some(state) = state {
        args["ifInState"] = json!(state);
    }
    if kind == "CalendarEvent" {
        args["sendSchedulingMessages"] = json!(false);
    }
    let result = api.call(&format!("{kind}/set"), args).await?;
    crate::jmap::collections::set_result(&result, kind, op, key)
}

pub(crate) async fn put(
    acct: &Account,
    paths: &Paths,
    cal: &Calendar,
    root: &Component,
    original: Option<&Object>,
    move_from: Option<&Calendar>,
) -> Result<String> {
    let id = calendar_id(cal)?;
    let api = for_calendar(acct, paths, cal).await?;
    let mut data = event_data(root)?;
    let key = if let Some(o) = original {
        let (remote, state) = api.current("CalendarEvent", &o.url, &o.etag, "Event").await?;
        let mut patch = serde_json::Map::new();
        event_patch(&event_data(&o.ical)?, &data, &remote, "", &mut patch);
        if let Some(source) = move_from {
            let mut ids = remote["calendarIds"]
                .as_object()
                .context("Missing calendar memberships")?
                .clone();
            ids.remove(calendar_id(source)?);
            ids.insert(id.into(), json!(true));
            patch.insert("calendarIds".into(), Value::Object(ids));
        }
        let source_id = calendar_id(move_from.unwrap_or(cal))?;
        rights::authorize(&api, source_id, &remote, Some(&patch)).await?;
        if patch.is_empty() {
            return Ok(o.url.clone());
        }
        set(
            &api,
            "CalendarEvent",
            "update",
            &o.url,
            Value::Object(patch),
            Some(&state),
        )
        .await?
    } else {
        data["version"] = json!("2.0");
        data["calendarIds"] = json!({(id):true});
        rights::authorize(&api, id, &data, None).await?;
        set(&api, "CalendarEvent", "create", "event", data, None).await?
    };
    sync_with(acct, paths, &api.client)
        .await
        .context("Calendar event saved on the server, but refreshing the local copy failed")?;
    Ok(key)
}

/// The split uses a stable successor UID so a retry can finish after a partial save.
pub(crate) async fn create_successor(
    acct: &Account,
    paths: &Paths,
    cal: &Calendar,
    original: &Object,
    root: &Component,
) -> Result<()> {
    let api = for_calendar(acct, paths, cal).await?;
    let (remote, state) = api.current("CalendarEvent", &original.url, &original.etag, "Event").await?;
    ensure!(
        remote["isOrigin"] != false,
        "The organizer controls this series"
    );
    rights::authorize(&api, calendar_id(cal)?, &remote, None).await?;
    let mut data = event_data(root)?;
    let uid = field(&data, "uid")?;
    let result = api
        .call(
            "CalendarEvent/query",
            json!({"filter":{"uid":uid}, "limit":2}),
        )
        .await?;
    let ids = array(&result, "ids")?;
    if ids.is_empty() {
        data["version"] = json!("2.0");
        data["calendarIds"] = json!({(calendar_id(cal)?):true});
        rights::authorize(&api, calendar_id(cal)?, &data, None).await?;
        set(
            &api,
            "CalendarEvent",
            "create",
            "successor",
            data,
            Some(&state),
        )
        .await?;
    } else {
        let page = api.call("CalendarEvent/get", json!({"ids":ids})).await?;
        let saved = array(&page, "list")?;
        ensure!(
            saved.len() == 1
                && saved[0]["uid"] == uid
                && saved[0]["calendarIds"][calendar_id(cal)?] == true,
            "Conflicting successor event"
        );
        let projected =
            crate::calendar::parse_ical(&as_ical(&saved[0])?).context("Invalid successor event")?;
        let saved_data = event_data(&projected)?;
        ensure!(
            data.as_object()
                .unwrap()
                .iter()
                .all(|(key, value)| saved_data.get(key) == Some(value)),
            "The successor series already exists with different details"
        );
    }
    sync_with(acct, paths, &api.client).await?;
    Ok(())
}

pub(crate) async fn check_remove(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object) -> Result<(CollectionApi, Value, String)> {
    let api = for_calendar(acct, paths, cal).await?;
    let (event, state) = api.current("CalendarEvent", &o.url, &o.etag, "Event").await?;
    rights::authorize(&api, calendar_id(cal)?, &event, None).await?;
    Ok((api, event, state))
}

pub(crate) async fn delete(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
    let (api, event, state) = check_remove(acct, paths, cal, o).await?;
    let mut ids = event["calendarIds"]
        .as_object()
        .context("Missing calendar memberships")?
        .clone();
    ensure!(
        ids.remove(calendar_id(cal)?).is_some(),
        "Event moved to another calendar"
    );
    if ids.is_empty() {
        set(
            &api,
            "CalendarEvent",
            "destroy",
            &o.url,
            Value::Null,
            Some(&state),
        )
        .await?;
    } else {
        set(
            &api,
            "CalendarEvent",
            "update",
            &o.url,
            json!({"calendarIds":ids}),
            Some(&state),
        )
        .await?;
    }
    sync_with(acct, paths, &api.client)
        .await
        .context("Event removed on the server, but refreshing the local calendar failed")?;
    Ok(())
}

fn creatable(scope: &Scope) -> bool {
    let api = &scope.api;
    !api.read_only() && api.client.calendar_account(&api.account).may_create.unwrap_or(!scope.shared)
}

pub(crate) async fn creation_targets(acct: &Account, paths: &Paths) -> Result<Vec<(String, String)>> {
    let client = crate::jmap::session(acct, paths).await?;
    Ok(scopes(acct, &client)?.into_iter().filter(creatable).map(|s| (s.api.account, s.owner)).collect())
}

pub(crate) async fn create_calendar(acct: &Account, paths: &Paths, target: Option<&str>, name: &str, color: &str) -> Result<String> {
    let client = crate::jmap::session(acct, paths).await?;
    let scope = scopes(acct, &client)?.into_iter()
        .find(|s| target.map_or(!s.shared, |id| id == s.api.account))
        .context("Calendar account no longer available")?;
    ensure!(!scope.api.read_only(), "JMAP account is read only");
    ensure!(creatable(&scope), "Cannot create calendars in this account");
    let api = &scope.api;
    let page = api.call("Calendar/get", json!({"ids":[]})).await?;
    let mut data = json!({"name":name});
    if !color.is_empty() { data["color"] = json!(color); }
    let id = set(api, "Calendar", "create", "calendar", data, Some(field(&page, "state")?)).await?;
    Ok(format!("{}{id}", scope.prefix()))
}

pub(crate) async fn change_calendar(acct: &Account, paths: &Paths, cal: &Calendar,
    name: &str, color: &str, destroy: Option<bool>) -> Result<()> {
    let api = for_calendar(acct, paths, cal).await?;
    ensure!(!api.read_only(), "JMAP account is read only");
    let (remote, state) = sharing::get_calendar(&api, &cal.url).await?;
    let current = details(&api, &remote);
    let key = calendar_id(cal)?;
    if let Some(remove) = destroy {
        ensure!(!cal.delegated && current.owned == Some(true) && current.owner == cal.details.owner &&
            current.rights.delete == Some(true) && current.default_calendar == Some(false),
            "Cannot delete a shared, protected or default calendar");
        let result = api.call("Calendar/set", json!({"destroy":[key], "ifInState":state,
            "onDestroyRemoveEvents":remove})).await?;
        crate::jmap::collections::set_result(&result, "Calendar", "destroy", key)?;
    } else {
        ensure!(current.rights.properties == Some(true), "Calendar properties are read only");
        let mut data = json!({});
        if !name.is_empty() { data["name"] = json!(name); }
        if !color.is_empty() { data["color"] = json!(color); }
        set(&api, "Calendar", "update", key, data, Some(&state)).await?;
    }
    sync_with(acct, paths, &api.client).await.context("Calendar changed on the server, but refreshing the local copy failed")?;
    Ok(())
}

pub async fn set_provider_default(acct: &Account, paths: &Paths, cal: &Calendar) -> Result<()> {
    let api = for_calendar(acct, paths, cal).await?;
    let (remote, state) = sharing::get_calendar(&api, &cal.url).await?;
    let current = details(&api, &remote);
    ensure!(!api.read_only() && current.subscribed == Some(true) && current.rights.add == Some(true)
        && current.rights.read == Some(true), "Choose a subscribed, writable calendar");
    api.call("Calendar/set", json!({"ifInState":state, "onSuccessSetIsDefault":calendar_id(cal)?})).await?;
    // The server may silently ignore a default change.
    let (updated, _) = sharing::get_calendar(&api, &cal.url).await?;
    ensure!(updated["isDefault"] == true, "The server did not change its default calendar");
    sync_with(acct, paths, &api.client).await.context("Provider default changed. Refresh failed.")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moved_instances_do_not_inherit_series_rules() -> Result<()> {
        for (property, rule) in [
            ("recurrenceRules", json!([{"frequency":"weekly","count":3}])),
            ("recurrenceRule", json!({"frequency":"weekly","count":3})),
        ] {
            let event = json!({
                "uid":"series", "start":"2027-01-15T10:00:00", "timeZone":"Europe/Paris",
                (property):rule,
                "recurrenceOverrides":{"2027-01-22T10:00:00":{"start":"2027-01-22T11:00:00"}}
            });
            let root = crate::calendar::parse_ical(&as_ical(&event)?).unwrap();
            let mut events = root.children_named("VEVENT");
            let master = events.next().unwrap();
            let moved = events.next().unwrap();
            assert!(master.get("RRULE").is_some());
            assert!(moved.get("RRULE").is_none());
            assert_eq!(moved.text("RECURRENCE-ID"), "20270122T100000");
            assert_eq!(moved.text("DTSTART"), "20270122T110000");
        }
        Ok(())
    }

    #[test]
    fn legacy_rule_edits_keep_the_server_property() {
        let remote = json!({"recurrenceRules":[{"frequency":"weekly"}]});
        let before = json!({"recurrenceRule":{"frequency":"weekly"}});
        let mut patch = serde_json::Map::new();
        event_patch(
            &before,
            &json!({"recurrenceRule":{"frequency":"daily"}}),
            &remote,
            "",
            &mut patch,
        );
        assert_eq!(
            Value::Object(patch),
            json!({"recurrenceRules":[{"frequency":"daily"}]})
        );
        let mut patch = serde_json::Map::new();
        event_patch(&before, &json!({}), &remote, "", &mut patch);
        assert_eq!(Value::Object(patch), json!({"recurrenceRules":null}));
    }
}

#[cfg(test)]
mod client_tests;

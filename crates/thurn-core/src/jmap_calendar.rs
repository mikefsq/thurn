//! JMAP calendars. Keep the server's JSCalendar object alongside the
//! iCalendar projection consumed by the agenda, reminders and calendar window.
use crate::calendar::{Calendar, Object};
use crate::jmap::collections::{CollectionApi, array, field, revision};
use crate::{Paths, config::Account, store::Store};
use anyhow::{Context, Result, ensure};
use calcard_next::{icalendar::ICalendar, jscalendar::JSCalendar};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use thurn_dav::ical::Component;

const CALENDARS: &str = "urn:ietf:params:jmap:calendars";
const STATE: &str = "jmap.calendar.snapshot";
// Bump when the same JSCalendar object produces a different local VCALENDAR.
const PROJECTION_VERSION: u32 = 1;

pub(crate) async fn test_bearer(acct: &Account, token: &str) -> Result<()> {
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
pub use sharing::{Access, Share, Sharing, change_share, sharing, subscribe};

pub(crate) async fn test(acct: &Account, paths: &Paths) -> Result<usize> {
    Ok(browse(acct, paths).await?.len())
}

const PRIMARY: &str = "jmap-calendar:";
const SHARED: &str = "jmap-shared:";

// Calendar and event IDs, access rights and state tokens belong to one JMAP
// account. Keep legacy primary URLs intact. JMAP IDs cannot contain ':'.
struct Scope {
    api: CollectionApi,
    owner: String,
    shared: bool,
}

impl Scope {
    fn prefix(&self) -> String {
        if self.shared {
            format!("{SHARED}{}:", self.api.account)
        } else {
            PRIMARY.into()
        }
    }
    fn state_key(&self) -> String {
        if self.shared {
            format!("{STATE}:{}", self.api.account)
        } else {
            STATE.into()
        }
    }
}

fn scopes(acct: &Account, client: &crate::jmap::Client) -> Result<Vec<Scope>> {
    let session = client.session();
    let api = CollectionApi::from_session(acct, client, CALENDARS)?;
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

fn source(url: &str) -> Result<(Option<&str>, &str)> {
    if let Some(id) = url.strip_prefix(PRIMARY) {
        return Ok((None, id));
    }
    let (owner, id) = url
        .strip_prefix(SHARED)
        .and_then(|s| s.split_once(':'))
        .context("Missing JMAP calendar ID")?;
    Ok((Some(owner), id))
}

fn for_url(
    acct: &Account,
    client: &crate::jmap::Client,
    url: &str,
) -> Result<CollectionApi> {
    match source(url)?.0 {
        None => CollectionApi::from_session(acct, client, CALENDARS),
        Some(id) => CollectionApi::for_account(acct, client, CALENDARS, id.to_owned()),
    }
}

async fn for_calendar(acct: &Account, paths: &Paths, cal: &Calendar) -> Result<CollectionApi> {
    ensure!(acct.name == cal.account, "Calendar account changed");
    let client = crate::jmap::session(acct, paths).await?;
    for_url(acct, &client, &cal.url)
}

pub(crate) fn same_source(a: &Calendar, b: &Calendar) -> Result<bool> {
    Ok(source(&a.url)?.0 == source(&b.url)?.0)
}

fn readable(cal: &Value) -> bool {
    cal["myRights"]["mayReadItems"] != false
}

fn readonly(api: &CollectionApi, cal: &Value) -> bool {
    api.read_only()
        || !(cal["myRights"]["mayWriteAll"] == true || cal["myRights"]["mayWriteOwn"] == true)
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
            calendars.push(crate::calendar::AvailableCalendar {
                name: field(cal, "name")?.to_string(),
                owner: scope.owner.clone(),
                url: format!("{}{}", scope.prefix(), field(cal, "id")?),
                readonly: readonly(&scope.api, cal),
                subscribed: cal["isSubscribed"] != false,
                may_share: cal["myRights"]["mayShare"] == true,
            });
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
                let key = leaf.replace("~1", "/").replace("~0", "~");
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

async fn delta(api: &CollectionApi, old: &str, current: &str) -> Result<Updates> {
    let mut updates = Updates::default();
    let mut ids = HashSet::new();
    let mut since = old.to_string();
    let mut pages = HashSet::new();
    loop {
        ensure!(
            pages.insert(since.clone()),
            "CalendarEvent/changes repeated a state"
        );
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
    Ok(updates)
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
        let page = api.call("CalendarEvent/get", json!({"ids": chunk})).await?;
        ensure!(
            field(&page, "state")? == current,
            "Calendar events changed during sync; retry"
        );
        let mut expected: HashSet<&str> = chunk.iter().map(String::as_str).collect();
        for event in array(&page, "list")? {
            ensure!(
                expected.remove(field(event, "id")?),
                "Unexpected event in CalendarEvent/get"
            );
            updates.events.push(event.clone());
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
    let store = Store::open(paths)?;
    let sources = scopes(acct, &client)?;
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
            if let Ok((Some(id), _)) = source(&row.url)
                && !sources.iter().any(|sc| sc.shared && sc.api.account == id)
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
        let other = if scope.shared {
            !row.url.starts_with(&prefix)
        } else {
            row.url.starts_with(SHARED)
        };
        if other {
            keep.push(row.id);
        }
    }
    store.drop_calendars(account, &keep)
}

async fn sync_scope(acct: &Account, store: &Store, scope: &Scope) -> Result<usize> {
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
    // A shared account can expose only unsubscribed calendars. Don't
    // download its events until the user subscribes.
    if scope.shared
        && !array(&calendars, "list")?
            .iter()
            .any(|c| readable(c) && c["isSubscribed"] != false)
    {
        if previous.is_some() {
            store.transaction(|s| {
                ensure!(
                    s.state(&acct.name, &state_key)? == previous,
                    "Concurrent calendar sync; retry"
                );
                retain_calendars(s, &acct.name, scope, vec![])?;
                s.set_state(&acct.name, &state_key, None)
            })?;
        }
        return Ok(0);
    }
    let head = match head {
        Some(head) => head,
        None => api.call("CalendarEvent/get", json!({"ids":[]})).await?,
    };
    let state = field(&head, "state")?;
    let stamp = json!([
        api.account,
        cal_state,
        state,
        api.read_only(),
        PROJECTION_VERSION
    ])
    .to_string();
    if previous.as_ref() == Some(&stamp) {
        return Ok(0);
    }

    // Earlier snapshots have just the three state tokens and optionally the read-only flag.
    let checkpoint = previous
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let mut changes = None;
    if let Some(checkpoint) = &checkpoint
        && checkpoint[0] == api.account
        && checkpoint[1] == cal_state
        && let Some(old) = checkpoint[2].as_str()
    {
        if old == state {
            changes = Some(Updates::default());
        } else {
            match delta(api, old, state).await {
                Ok(d) => changes = Some(d),
                Err(e)
                    if matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Method(m))
                        if *m.error() == jmap_client::core::error::MethodErrorType::CannotCalculateChanges) =>
                {
                    ()
                }
                Err(e) => return Err(e),
            }
        }
    }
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
        ensure!(
            s.state(&acct.name, &state_key)? == previous,
            "Concurrent calendar sync; retry"
        );
        let mut locals = HashMap::new();
        let mut missing = HashMap::new();
        let mut unsubscribed = HashSet::new();
        let mut changed = s.update_jmap_projections(&projections)?;
        for cal in array(&calendars, "list")? {
            let key = field(cal, "id")?;
            if cal["isSubscribed"] == false || !readable(cal) {
                unsubscribed.insert(key);
                continue;
            }
            let name = field(cal, "name")?;
            let id = s.upsert_calendar(
                &acct.name,
                &format!("{prefix}{key}"),
                name,
                cal["color"].as_str().unwrap_or(""),
                readonly(api, cal),
                scope.shared,
            )?;
            s.set_calendar_components(id, "VEVENT")?;
            ensure!(locals.insert(key, id).is_none(), "Duplicate calendar ID");
            if updates.full {
                missing.insert(id, s.dav_etags(thurn_dav::Kind::Calendars, id)?);
            }
        }
        for event in &updates.events {
            let key = field(event, "id")?;
            let memberships = event["calendarIds"]
                .as_object()
                .context("Missing calendar memberships")?;
            let mut ical = None;
            let raw = event.to_string();
            let etag = revision(event);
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
                        as_ical(event)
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
        retain_calendars(s, &acct.name, scope, locals.into_values().collect())?;
        s.set_state(&acct.name, &state_key, Some(&stamp))?;
        Ok(changed)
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
        );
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
            let escaped = key.replace('~', "~0").replace('/', "~1");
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

fn personal_edit(path: &str) -> bool {
    let path = path
        .strip_prefix("recurrenceOverrides/")
        .and_then(|tail| tail.split_once('/').map(|(_, prop)| prop))
        .unwrap_or(path);
    matches!(
        path.split('/').next(),
        Some(
            "keywords" | "color" | "freeBusyStatus" | "useDefaultAlerts" | "alerts" | "calendarIds"
        )
    )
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
    } else if kind == "Calendar" && op == "destroy" {
        args["onDestroyRemoveEvents"] = json!(true);
    }
    let result = api.call(&format!("{kind}/set"), args).await?;
    let (ok, failed) = match op {
        "create" => ("created", "notCreated"),
        "update" => ("updated", "notUpdated"),
        "destroy" => ("destroyed", "notDestroyed"),
        _ => unreachable!(),
    };
    if let Some(error) = result[failed].get(key) {
        anyhow::bail!(
            "{kind} {op} failed: {} {}",
            error["type"].as_str().unwrap_or("unknown"),
            error
                .get("description")
                .or(error.get("properties"))
                .unwrap_or(&Value::Null)
        );
    }
    if op == "create" {
        return Ok(field(&result[ok][key], "id")?.into());
    }
    ensure!(
        if op == "update" {
            result[ok].get(key).is_some()
        } else {
            array(&result, ok)?.iter().any(|v| v == key)
        },
        "Missing {kind} {op} result"
    );
    Ok(key.into())
}

async fn current(api: &CollectionApi, o: &Object) -> Result<(Value, String)> {
    let page = api
        .call("CalendarEvent/get", json!({"ids":[o.url]}))
        .await?;
    let event = array(&page, "list")?
        .first()
        .context("This event no longer exists")?;
    ensure!(
        field(event, "id")? == o.url && revision(event) == o.etag,
        "Event changed on the server. Sync and reopen it before editing."
    );
    Ok((event.clone(), field(&page, "state")?.into()))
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
        let (remote, state) = current(&api, o).await?;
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
        if remote["isOrigin"] == false {
            ensure!(
                patch.keys().all(|p| personal_edit(p)),
                "The organizer controls this meeting. You can change your reminders and availability."
            );
        }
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
        set(&api, "CalendarEvent", "create", "event", data, None).await?
    };
    sync(acct, paths)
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
    let (remote, state) = current(&api, original).await?;
    ensure!(
        remote["isOrigin"] != false,
        "The organizer controls this series"
    );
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
    sync(acct, paths).await?;
    Ok(())
}

pub(crate) async fn delete(
    acct: &Account,
    paths: &Paths,
    cal: &Calendar,
    o: &Object,
) -> Result<()> {
    let api = for_calendar(acct, paths, cal).await?;
    let (event, state) = current(&api, o).await?;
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
    sync(acct, paths)
        .await
        .context("Event removed on the server, but refreshing the local calendar failed")?;
    Ok(())
}

pub(crate) async fn change_calendar(
    acct: &Account,
    paths: &Paths,
    cal: Option<&Calendar>,
    name: &str,
    color: &str,
    destroy: bool,
) -> Result<()> {
    let api = match cal {
        Some(cal) => {
            ensure!(
                !destroy || !cal.delegated,
                "Cannot delete someone else's calendar"
            );
            for_calendar(acct, paths, cal).await?
        }
        None => CollectionApi::connect(acct, paths, CALENDARS).await?,
    };
    let mut data = json!({});
    if !name.is_empty() {
        data["name"] = json!(name);
    }
    if !color.is_empty() {
        data["color"] = json!(color);
    }
    let op = if destroy {
        "destroy"
    } else if cal.is_some() {
        "update"
    } else {
        "create"
    };
    let key = cal.map(calendar_id).transpose()?.unwrap_or("calendar");
    set(&api, "Calendar", op, key, data, None).await?;
    sync(acct, paths)
        .await
        .context("Calendar changed on the server, but refreshing the local copy failed")?;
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

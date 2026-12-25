//! Graph v1.0 tracks a bounded view of the primary calendar. A view is not
//! an inventory: a removal may just mean an event moved outside its range.
use super::*;
use crate::store::{CalendarRow, ObjectRow};
use std::collections::{HashMap, HashSet};
use thurn_net::graph::on_graph;

pub(super) const LISTED: &str = "graph.calendars.listed.v1";
const LIST_TTL: i64 = 20 * 60;
const RECONCILE: i64 = 6 * 3600;
const RENEW: i64 = 7 * 86400;

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct State {
    checked: i64,
    anchor: i64,
    primary: bool,
}

fn recent(now: i64, then: i64, limit: i64) -> bool {
    now.checked_sub(then)
        .is_some_and(|age| (0..limit).contains(&age))
}

fn reuse_list(mode: calendar::SyncMode, count: usize, stamp: Option<i64>, now: i64) -> bool {
    mode == calendar::SyncMode::Background
        && count > 0
        && stamp.is_some_and(|t| recent(now, t, LIST_TTL))
}

#[test]
fn only_background_sync_reuses_a_recent_nonempty_calendar_list() {
    use calendar::SyncMode::*;
    assert!(reuse_list(Background, 1, Some(1), LIST_TTL));
    assert!(!reuse_list(Background, 1, Some(0), LIST_TTL));
    assert!(!reuse_list(Background, 1, Some(11), 10));
    assert!(!reuse_list(Background, 0, Some(1), 10));
    assert!(!reuse_list(Background, 1, None, 10));
    assert!(!reuse_list(Manual, 1, Some(1), 10));
    assert!(!reuse_list(Archive, 1, Some(1), 10));
}

pub(crate) async fn run(acct: &Account, paths: &Paths, mode: calendar::SyncMode) -> Result<usize> {
    let force = mode == calendar::SyncMode::Archive;
    let g = graph(acct, paths).await?;
    let g = if mode == calendar::SyncMode::Manual {
        g
    } else {
        g.background()
    };
    let store = Store::open(paths)?;
    let now = Timestamp::now();
    let account = acct.name.as_str();
    let mut calendars: Vec<_> = store
        .calendars()?
        .into_iter()
        .filter(|c| c.account == account && c.details.service == calendar::Service::Graph)
        .collect();
    let stamp = store.state(account, LISTED)?.and_then(|t| t.parse().ok());
    if reuse_list(mode, calendars.len(), stamp, now.as_second()) {
        log::info!(account; "Graph calendar list: reuse; reason=recent discovery calendars={}", calendars.len());
    } else {
        let why = if force {
            "write or archive"
        } else if mode == calendar::SyncMode::Manual {
            "manual refresh"
        } else if calendars.is_empty() {
            "empty cache"
        } else {
            "discovery expired"
        };
        log::info!(account; "Graph calendar list: refresh; reason={why}");
        let rows = all(&g, format!("{}/me/calendars?$top=100", base())).await?;
        let mut keep = vec![];
        for c in rows {
            let cal = graph_calendar(acct, &c)?;
            let color = Some(s(&c, "hexColor"))
                .filter(|h| h.len() == 7)
                .unwrap_or("");
            keep.push(store.discover_calendar(account, &cal, color)?.0);
        }
        store.prune_service(account, calendar::Service::Graph, keep)?;
        store.set_state(account, LISTED, Some(&now.as_second().to_string()))?;
        calendars = store
            .calendars()?
            .into_iter()
            .filter(|c| c.account == account && c.details.service == calendar::Service::Graph)
            .collect();
    }
    let mut changed = 0;
    for cal in calendars {
        if !cal.sync_enabled {
            log::debug!(account; "Graph calendar {}: skipped; reason=paused", cal.id);
            continue;
        }
        let result = one(&g, &store, &cal, now, force).await;
        if let Err(e) = &result {
            let status = e
                .downcast_ref::<reqwest::StatusCode>()
                .map_or(0, |s| s.as_u16());
            if matches!(status, 403 | 404) {
                store.set_state(account, LISTED, None)?;
            }
            log::warn!(account; "Graph calendar {}: refresh failed; status={status} cursor retained",cal.id);
        }
        changed += result?;
    }
    Ok(changed)
}

/// A successful write can be outside the delta window. Reconcile its calendar
/// immediately without starting an account-wide discovery and refresh.
pub(super) async fn after_write(g: &Graph, acct: &Account, paths: &Paths, id: i64) -> Result<()> {
    let store = Store::open(paths)?;
    let cal = store.calendars()?.into_iter().find(|c| {
        c.id == id && c.account == acct.name && c.details.service == calendar::Service::Graph
    });
    match cal {
        Some(c) if c.sync_enabled => {
            one(g, &store, &c, Timestamp::now(), true).await?;
        }
        Some(_) => {
            log::info!(account = acct.name.as_str(); "Graph calendar {id}: skipped after write; reason=paused")
        }
        None => {
            super::sync(acct, paths).await?;
        }
    }
    Ok(())
}

struct Delta {
    token: String,
    plan: Plan,
}

enum Plan {
    Inventory,
    Full(&'static str),
    Singles(HashSet<String>),
}

const MAX_SINGLES: usize = 8;

fn collect(plan: &mut Plan, row: &Value) -> Result<()> {
    let id = s(row, "id");
    anyhow::ensure!(!id.is_empty(), "Missing Graph calendar change ID");
    if let Plan::Singles(set) = plan {
        if row.get("@removed").is_some() {
            *plan = Plan::Full("event removed from view");
        } else if s(row, "type") != "singleInstance" {
            *plan = Plan::Full("recurring or unclassified event changed");
        } else if set.insert(id.to_owned()) && set.len() > MAX_SINGLES {
            *plan = Plan::Full("too many changes for individual reads");
        }
    }
    Ok(())
}

async fn delta(g: &Graph, mut url: String, mut plan: Plan) -> Result<Delta> {
    let mut visited = HashSet::new();
    loop {
        anyhow::ensure!(
            on_graph(&url, &base()) && visited.insert(url.clone()),
            "Invalid or repeated calendar delta link"
        );
        let (_, page) = g.call(Operation::Get, &url, None, None).await?;
        for row in page["value"]
            .as_array()
            .context("Missing calendar delta entries")?
        {
            collect(&mut plan, row)?;
        }
        match (page.get("@odata.nextLink"), page.get("@odata.deltaLink")) {
            (Some(Value::String(next)), None) => url = next.clone(),
            (None, Some(Value::String(token))) if on_graph(token, &base()) => {
                log::debug!("Graph calendar delta pages={}", visited.len());
                return Ok(Delta {
                    token: token.clone(),
                    plan,
                });
            }
            _ => bail!("Invalid calendar delta continuation"),
        }
    }
}

fn window(now: Timestamp) -> (Timestamp, Timestamp, String) {
    let (lo, hi) = (
        now - SignedDuration::from_hours(24 * 366),
        now + SignedDuration::from_hours(24 * 3 * 366),
    );
    let range = format!(
        "startDateTime={}&endDateTime={}",
        lo.strftime("%Y-%m-%dT%H:%M:%SZ"),
        hi.strftime("%Y-%m-%dT%H:%M:%SZ")
    );
    (lo, hi, range)
}

async fn changes(g: &Graph, c: &CalendarRow, state: &mut State, now: Timestamp) -> Result<Delta> {
    let account = c.account.as_str();
    if state.primary {
        let reason = if !c.token.is_empty()
            && recent(now.as_second(), state.anchor, RENEW)
            && on_graph(&c.token, &base())
        {
            match delta(g, c.token.clone(), Plan::Singles(HashSet::new())).await {
                Ok(page) => return Ok(page),
                Err(e)
                    if matches!(
                        e.downcast_ref::<reqwest::StatusCode>().map(|s| s.as_u16()),
                        Some(410 | 400)
                    ) =>
                {
                    log::warn!(account; "Graph calendar {}: reset; reason=delta cursor rejected",c.id);
                    "delta cursor rejected"
                }
                Err(e) => return Err(e),
            }
        } else if c.token.is_empty() && recent(now.as_second(), state.anchor, RENEW) {
            // Unsupported endpoint. Use the version inventory until the next probe.
            return Ok(Delta {
                token: String::new(),
                plan: Plan::Inventory,
            });
        } else if state.anchor == 0 {
            "no prior delta view"
        } else if !recent(now.as_second(), state.anchor, RENEW) {
            "weekly delta window renewal"
        } else {
            "invalid cursor origin"
        };
        log::info!(account; "Graph calendar {}: starting delta; reason={reason}",c.id);
        state.anchor = now.as_second();
        let url = format!("{}/me/calendarView/delta?{}", base(), window(now).2);
        match delta(g, url, Plan::Full(reason)).await {
            Ok(page) => return Ok(page),
            Err(e)
                if matches!(
                    e.downcast_ref::<reqwest::StatusCode>().map(|s| s.as_u16()),
                    Some(400 | 404 | 405 | 501)
                ) =>
            {
                log::info!(account; "Graph calendar {}: version inventory; reason=delta unsupported",c.id)
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Delta {
        token: String::new(),
        plan: Plan::Inventory,
    })
}

type Cache = HashMap<String, ObjectRow>;

/// Secondary calendars lack a v1.0 delta endpoint. Compare lightweight server
/// versions first. A series may change exceptions without a new master version.
async fn inventory(g: &Graph, url: &str, cache: &Cache, range: &str) -> Result<Plan> {
    let rows = all(
        g,
        format!("{url}/events?$top=500&$select=id,type,changeKey"),
    )
    .await?;
    let mut seen = HashSet::new();
    let mut changed = HashSet::new();
    let mut instances = HashMap::new();
    let mut series = false;
    for row in rows {
        let id = s(&row, "id");
        let Ok(key) = object_url("events", id) else {
            return Ok(Plan::Full("invalid event ID"));
        };
        anyhow::ensure!(seen.insert(key.clone()), "Duplicate Graph event ID");
        let old = cache.get(&key);
        let versions = old.map(ObjectRow::versions);
        let same = !s(&row, "changeKey").is_empty()
            && versions
                .as_ref()
                .is_some_and(|v| v.change_key == s(&row, "changeKey"));
        match s(&row, "type") {
            "seriesMaster" if same => {
                series = true;
                instances.extend(versions.unwrap().instances.into_values());
            }
            "singleInstance" if same => {}
            "singleInstance" if changed.len() < MAX_SINGLES => {
                changed.insert(id.to_owned());
            }
            "singleInstance" => return Ok(Plan::Full("too many changes for individual reads")),
            _ => return Ok(Plan::Full("series version changed or unavailable")),
        }
    }
    if cache.keys().any(|k| !seen.contains(k)) {
        return Ok(Plan::Full("event missing from inventory"));
    }
    if series {
        let view = all(
            g,
            format!("{url}/calendarView?{range}&$top=500&$select=id,type"),
        )
        .await?;
        for item in view {
            if s(&item, "type") == "singleInstance" {
                continue;
            }
            let tag = s(&item, "@odata.etag");
            if tag.is_empty() || instances.remove(s(&item, "id")).as_deref() != Some(tag) {
                return Ok(Plan::Full("recurrence instance changed"));
            }
        }
        if !instances.is_empty() {
            return Ok(Plan::Full("recurrence instance missing"));
        }
    }
    Ok(Plan::Singles(changed))
}

fn cached_files(cache: &Cache, event: &Value) -> Option<Vec<EventAttachment>> {
    let id = s(event, "id");
    let parent = if s(event, "type") == "exception" {
        s(event, "seriesMasterId")
    } else {
        id
    };
    let row = cache.get(&object_url("events", parent).ok()?)?;
    let tag = s(event, "@odata.etag");
    let same = if id == parent {
        if !tag.is_empty() {
            row.etag == tag
        } else {
            !s(event, "changeKey").is_empty() && row.versions().change_key == s(event, "changeKey")
        }
    } else {
        !tag.is_empty()
            && row
                .versions()
                .instances
                .values()
                .any(|(key, t)| key == id && t == tag)
    };
    if !same {
        return None;
    }
    let root = thurn_ical::ical::parse(&row.data)?;
    let component = root
        .children_named("VEVENT")
        .find(|e| e.text(X_GRAPH_ID) == id)?;
    serde_json::from_str(&component.text(ATTACHMENT_DATA)).ok()
}

async fn singles(
    g: &Graph,
    url: &str,
    ids: HashSet<String>,
    expand: &str,
) -> Result<Option<Vec<Value>>> {
    let mut rows = vec![];
    for id in ids {
        let mut endpoint = reqwest::Url::parse(url)?;
        endpoint
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid Graph calendar URL"))?
            .push("events")
            .push(&id);
        endpoint.set_query(Some(expand));
        match g.call(Operation::Get, endpoint.as_str(), None, None).await {
            Ok((_, v)) if s(&v, "id") == id && s(&v, "type") == "singleInstance" => rows.push(v),
            Ok(_) => return Ok(None),
            Err(e) if thurn_net::graph::is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(Some(rows))
}

async fn one(
    g: &Graph,
    store: &Store,
    c: &CalendarRow,
    now: Timestamp,
    force: bool,
) -> Result<usize> {
    let account = c.account.as_str();
    let id = c.id;
    let url = &c.url;
    let primary = c.details.default_calendar == Some(true);
    let mut state = serde_json::from_str::<State>(&c.ctag).unwrap_or_default();
    let switched = state.primary != primary;
    if switched {
        state = State {
            primary,
            ..Default::default()
        };
    }
    let Delta { token, mut plan } = changes(g, c, &mut state, now).await?;
    let (lo, hi, range) = window(now);
    let periodic = !recent(now.as_second(), state.checked, RECONCILE);
    // Idle polls need only the cursor. Avoid loading years of event data.
    let idle =
        !force && !periodic && !switched && matches!(&plan, Plan::Singles(ids) if ids.is_empty());
    let cache: Cache = if idle {
        Vec::new()
    } else {
        store.events(Some(id))?
    }
    .into_iter()
    .map(|r| (r.url.clone(), r))
    .collect();
    if force {
        plan = Plan::Full("explicit write or archive");
    } else if state.checked == 0 {
        plan = Plan::Full("initial inventory");
    } else if periodic {
        plan = Plan::Full("periodic coverage outside delta range");
    } else if matches!(plan, Plan::Inventory) {
        plan = inventory(g, url, &cache, &range).await?;
    }
    let expand = format!("$expand=singleValueExtendedProperties($filter=id eq '{EXT}')");
    let (partial, reason) = match plan {
        Plan::Full(reason) => (None, reason),
        Plan::Inventory => unreachable!("inventory resolved above"),
        Plan::Singles(ids) => {
            let reason = if token.is_empty() {
                "calendar version check"
            } else if ids.is_empty() {
                "delta current"
            } else {
                "delta changes"
            };
            match singles(g, url, ids, &expand).await? {
                Some(items) => (Some(items), reason),
                None => (None, "changed event moved or became recurring"),
            }
        }
    };
    let full = partial.is_none();
    let mut events = match partial {
        Some(rows) => rows,
        None => {
            log::info!(account; "Graph calendar {id}: reconcile; reason={reason}");
            state.checked = now.as_second();
            all(g, format!("{url}/events?$top=100&{expand}")).await?
        }
    };
    let mut view = if events.iter().any(|e| s(e, "type") == "seriesMaster") {
        all(
            g,
            format!("{url}/calendarView?{range}&$top=500&$select={VIEW_SELECT}"),
        )
        .await?
    } else {
        vec![]
    };
    let (mut hits, mut reads) = (0, 0);
    for event in events
        .iter_mut()
        .chain(view.iter_mut().filter(|e| s(e, "type") == "exception"))
    {
        if event["hasAttachments"] != true {
            continue;
        }
        let files = if let Some(files) = cached_files(&cache, event) {
            hits += 1;
            files
        } else {
            reads += 1;
            match list_attachments(g, s(event, "id")).await {
                Ok(files) => files,
                Err(e)
                    if matches!(
                        e.downcast_ref::<reqwest::StatusCode>().map(|s| s.as_u16()),
                        Some(403 | 404)
                    ) =>
                {
                    // A delegated calendar may hide attachments. Keep the event.
                    log::warn!(account; "Graph calendar {id}: skipped attachment metadata; reason=access denied or event moved");
                    continue;
                }
                Err(e) => return Err(e),
            }
        };
        event["attachments"] = serde_json::to_value(files)?;
    }
    let mut remaining = cache;
    let mut updates = Vec::new();
    for e in events
        .into_iter()
        .filter(|e| !matches!(s(e, "type"), "occurrence" | "exception"))
    {
        let Ok(key) = object_url("events", s(&e, "id")) else {
            log::warn!(account; "Graph calendar {id}: skipped event; reason=invalid ID");
            continue;
        };
        let (root, versions) = project(&e, &view, lo, hi);
        let versions = serde_json::to_string(&versions)?;
        let data = root.to_string();
        let tag = s(&e, "@odata.etag");
        if !remaining.remove(&key).is_some_and(|r| {
            r.etag == tag && r.data == data && r.graph_versions.as_ref() == Some(&versions)
        }) {
            updates.push((key, tag.to_owned(), data, versions));
        }
    }
    let marker = serde_json::to_string(&state)?;
    let changed = store.transaction(|s| {
        // Do not advance a cursor over changes from another worker.
        let current = s.dav_state(thurn_base::dav::Kind::Calendars, id)?;
        anyhow::ensure!(
            current.token == c.token && current.ctag == c.ctag,
            "Calendar changed during sync; retry"
        );
        let mut count = updates.len();
        for (key, tag, data, versions) in updates {
            s.put_versioned_event(id, &key, &tag, &data, Some(&versions))?;
        }
        if full {
            for key in remaining.keys() {
                count += s.delete_event(id, key)? as usize;
            }
        }
        if marker != c.ctag || c.token != token {
            s.set_calendar_state(id, &marker, &token)?;
        }
        Ok(count)
    })?;
    log::info!(account; "Graph calendar {id}: full={full} reason={reason} changed={changed} attachment_hits={hits} attachment_reads={reads}");
    Ok(changed)
}

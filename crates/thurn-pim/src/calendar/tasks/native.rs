//! Native lists have independent cursors and opaque IDs. VTODO is a local
//! projection only. Writes patch the fields that changed on the original JSON.
use super::*;
use crate::graph::client::{Graph, Operation, base, endpoint};
use crate::jmap::collections::{CollectionApi, array, field, revision, set_result};
use Service::{GoogleTasks, GraphTasks, JmapTasks};
use permissions::segment;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
mod changes;
mod fields;
pub(super) mod graph_tree;
const TASKS: &str = "urn:ietf:params:jmap:tasks";
const GOOGLE: &str = "https://tasks.googleapis.com/tasks/v1/";
const LISTS: &str = "users/@me/lists";
const TODO: &str = "/me/todo/lists";

enum Api {
    Google(google::Api),
    Graph(Graph),
    Jmap(CollectionApi),
}
impl Api {
    async fn connect(a: &Account, p: &Paths, s: Service) -> Result<Self> {
        ensure!(task_service(a) == Some(s), "Task provider changed");
        Ok(match s {
            GoogleTasks => Self::Google(google::Api::connect(GOOGLE, crate::oauth::access_token(a, p).await?)?.for_account(&a.name)),
            GraphTasks => Self::Graph(Graph::for_account(a, crate::oauth::graph_tasks_token(a, p).await?)?),
            JmapTasks => {
                let j = CollectionApi::connect(a, p, TASKS).await?;
                ensure!(
                    !j.client.calendar_account(&j.account).unsupported_task_version,
                    "Unsupported JMAP Tasks version"
                );
                Self::Jmap(j)
            }
            _ => bail!("No native task connection"),
        })
    }
    fn scope(&self) -> &str {
        match self {
            Self::Jmap(api) => &api.account,
            _ => "",
        }
    }
    fn prefix(&self) -> String {
        let name = match self {
            Self::Google(_) => "google",
            Self::Graph(_) => "graph",
            Self::Jmap(_) => "jmap",
        };
        format!("thurn-tasks:{name}:{}:", crate::store::digest(self.scope().as_bytes()))
    }
    fn list<'a>(&self, c: &'a Calendar) -> Result<&'a str> {
        c.url.strip_prefix(&self.prefix()).context("Changed task account")
    }
    async fn lists(&self) -> Result<Vec<Value>> {
        match self {
            Self::Google(g) => {
                let mut rows = changes::google(g, LISTS, None).await?;
                let primary = g.request("GET", &format!("{LISTS}/@default"), None, None).await?;
                let id = field(&primary, "id")?;
                for row in &mut rows {
                    row["isDefault"] = json!(row["id"] == id);
                }
                Ok(rows)
            }
            Self::Graph(g) => g.pages(format!("{}{TODO}", base())).await,
            Self::Jmap(j) => Ok(array(&j.call("TaskList/get", json!({})).await?, "list")?.clone()),
        }
    }
    fn describe(&self, s: Service, v: &Value) -> Result<AvailableCalendar> {
        let id = field(v, "id")?;
        segment(id)?;
        let (name, read, edit, props, owned, default, delete) = match self {
            Self::Google(_) => (
                field(v, "title")?,
                true,
                true,
                true,
                true,
                v["isDefault"].as_bool(),
                true,
            ),
            Self::Graph(_) => {
                let owned = v["isOwner"].as_bool() == Some(true);
                let default = v["wellknownListName"].as_str().map(|k| k != "none");
                (field(v, "displayName")?, true, true, owned, owned, default, owned)
            }
            Self::Jmap(j) => {
                let r = &v["myRights"];
                let may = |k: &str| r[k] == true && !j.read_only();
                ensure!(
                    r["mayReadItems"].is_boolean() && r["mayWrite"].is_boolean(),
                    "Unsupported JMAP task list rights"
                );
                (
                    field(v, "name")?,
                    r["mayReadItems"] == true,
                    may("mayWrite"),
                    may("mayUpdatePrivate"),
                    may("mayDelete"),
                    v["isDefault"].as_bool(),
                    may("mayDelete"),
                )
            }
        };
        let subscribed = v["isSubscribed"].as_bool().unwrap_or(true);
        Ok(AvailableCalendar {
            name: name.into(),
            url: format!("{}{id}", self.prefix()),
            owner: String::new(),
            readonly: !edit,
            subscribed,
            may_share: false,
            components: vec!["VTODO".into()],
            delegated: !owned,
            details: Details {
                service: s,
                remote_account: Some(self.scope().into()),
                subscribed: Some(subscribed),
                default_calendar: default,
                owned: Some(owned),
                rights: Rights {
                    read: Some(read),
                    edit: Some(edit),
                    add: Some(edit),
                    remove: Some(edit),
                    properties: Some(props),
                    delete: Some(delete),
                    ..Default::default()
                },
                ..Default::default()
            },
        })
    }
}

/// A partial sync can still deliver changes for fully refreshed lists.
/// Targeted refreshes after a write must not depend on an unrelated list.
async fn refresh(a: &Account, p: &Paths, s: Service, targets: &[&Calendar]) -> Result<()> {
    sync(a, p, s, targets, &mut HashSet::new(), false).await.map(drop)
}

fn recent_check(stamp: Option<&str>, now: i64) -> bool {
    stamp.and_then(|v| v.parse::<i64>().ok())
        .is_some_and(|t| (0..600).contains(&now.saturating_sub(t)))
}

fn quiet_delta(passive: bool, batch: &changes::Batch) -> bool {
    passive && !batch.full && batch.rows.is_empty() && batch.removed.is_empty()
}

pub(in crate::calendar) async fn sync(
    a: &Account,
    p: &Paths,
    s: Service,
    targets: &[&Calendar],
    refreshed: &mut HashSet<i64>,
    background: bool,
) -> Result<usize> {
    let api = match Api::connect(a, p, s).await? {
        Api::Graph(g) if targets.is_empty() => Api::Graph(g.background()),
        api => api,
    };
    let store = Store::open(p)?;
    let mut lists = Vec::new();
    let account = a.name.as_str();
    let now = Timestamp::now().as_second();
    let prefix = api.prefix();
    let stamp = format!("tasks.listed.{prefix}");
    let recent = |key: &str| -> Result<bool> {
        Ok(recent_check(store.state(account, key)?.as_deref(), now))
    };
    // Manual checks, queued writes and post-write refreshes must revalidate permissions.
    let passive = background && targets.is_empty() && !store.has_task_operations(account)?;
    let mut failure = None;
    if passive && recent(&stamp)? {
        for row in store.calendars()? {
            if row.account == account && row.details.service == s && row.sync_enabled
                && row.details.subscribed != Some(false) && row.details.rights.read == Some(true)
                && let Some(id) = row.url.strip_prefix(&prefix).map(str::to_owned)
            {
                segment(&id)?;
                lists.push((row, id));
            }
        }
    }
    if lists.is_empty() {
        let reason = if passive { "empty or expired cache" } else { "explicit refresh or writes" };
        log::info!(account; "Tasks {s:?}: discover lists; reason={reason}");
        let mut keep = vec![];
        let mut seen = HashSet::new();
        let mut complete = true;
        let items = api.lists().await?;
        let duplicates: HashSet<_> = items
            .iter()
            .filter_map(|v| v["id"].as_str())
            .filter(|id| !seen.insert(*id))
            .collect();
        for item in &items {
            let description = if item["id"].as_str().is_some_and(|id| duplicates.contains(id)) {
                Err(anyhow::anyhow!("Repeated task list"))
            } else {
                api.describe(s, item)
            };
            let mut list = match description {
                Ok(l) => l,
                Err(e) => {
                    complete = false;
                    if targets.is_empty() || targets.iter().any(|c| api.list(c).ok() == item["id"].as_str()) {
                        failure.get_or_insert(e);
                    }
                    continue;
                }
            };
            if s == GraphTasks {
                list.details.task_extensions = store.state(&a.name, &graph_tree::setting(&list.url))?.is_some();
            }
            let (id, enabled) = store.discover_calendar(&a.name, &list, "")?;
            keep.push(id);
            if enabled
                && list.subscribed
                && list.details.rights.read == Some(true)
                && (targets.is_empty() || targets.iter().any(|c| c.id == id))
            {
                let row = store
                    .calendars()?
                    .into_iter()
                    .find(|c| c.id == id)
                    .context("Task list disappeared")?;
                lists.push((row, field(item, "id")?.to_owned()));
            }
        }
        // A malformed discovery response is never authority to prune a list.
        if complete {
            store.prune_service(&a.name, s, keep)?;
            store.set_state(account, &stamp, Some(&now.to_string()))?;
        } else {
            store.set_state(account, &stamp, None)?;
        }
    } else {
        log::debug!(account; "Tasks {s:?}: reuse lists; reason=recent discovery lists={}", lists.len());
    }
    let mut n = 0;
    let shared = if let Api::Jmap(j) = &api
        && !lists.is_empty()
    {
        let cursor = &lists[0].0.token;
        let start = if lists.iter().all(|(r, _)| r.token == *cursor) {
            cursor
        } else {
            ""
        };
        Some(changes::jmap(j, start).await?)
    } else {
        None
    };
    for (r, key) in lists {
        let result: Result<usize> = async {
            let fetched;
            let mut checked_tree = None;
            let (batch, next) = if let Some(page) = &shared {
                page
            } else {
                fetched = match &api {
                    Api::Google(g) => changes::google_tasks(g, &key, &r.token).await?,
                    Api::Graph(g) => {
                        let (mut batch, next) = changes::graph(g, &key, &r.token).await?;
                        let reason = if r.token.is_empty() { "no cursor" } else if batch.full {
                            "cursor rejected (HTTP 410)"
                        } else { "saved cursor" };
                        log::info!(account = a.name.as_str(); "Graph tasks list {}: full={} reason={reason} updates={} removals={}",
                            r.id, batch.full, batch.rows.len(), batch.removed.len());
                        if r.details.task_extensions {
                            let tree = format!("tasks.tree.{}", r.id);
                            // Extension-only edits may not be in delta. Bound reuse and
                            // recheck immediately after a change, write or manual sync.
                            if quiet_delta(passive, &batch) && recent(&tree)? {
                                log::debug!(account; "Graph tasks list {}: reuse hierarchy; reason=empty delta and recent extension check", r.id);
                            } else {
                                graph_tree::expand(g, &store, &r, &key, &mut batch).await?;
                                checked_tree = Some(tree);
                            }
                        }
                        (batch, next)
                    }
                    Api::Jmap(_) => unreachable!(),
                };
                &fetched
            };
            // Each list and its cursor commit together. Divergent JMAP cursors
            // force a fresh account snapshot on the next pass.
            let count = changes::apply(&store, &r, &key, batch, next)?;
            if let Some(tree) = checked_tree { store.set_state(account, &tree, Some(&now.to_string()))?; }
            log::debug!(account; "Tasks {s:?} list {}: reason={} updates={} removed={} changed={count}",
                r.id, if batch.full { "initial or expired cursor" } else { "saved cursor" }, batch.rows.len(), batch.removed.len());
            Ok(count)
        }
        .await;
        match result {
            Ok(count) => {
                n += count;
                refreshed.insert(r.id);
            }
            Err(e) => {
                failure.get_or_insert(e.context(format!("Could not sync task list {}", r.name)));
            }
        }
    }
    if let Some(err) = failure {
        store.set_state(account, &stamp, None)?;
        return Err(err);
    }
    ensure!(
        targets.iter().all(|c| refreshed.contains(&c.id)),
        "Task list unavailable after write"
    );
    Ok(n)
}

async fn jmap_set(
    j: &CollectionApi,
    kind: &str,
    id: Option<&str>,
    value: Option<Value>,
    state: &str,
) -> Result<String> {
    ensure!(!j.read_only(), "Task account is read only");
    let (op, key, mut args) = match (id, value) {
        (None, Some(v)) => ("create", "new", json!({"create":{"new":v}})),
        (Some(k), Some(v)) => ("update", k, json!({"update":{(k):v}})),
        (Some(k), None) => ("destroy", k, json!({"destroy":[k]})),
        _ => bail!("Missing task"),
    };
    args["ifInState"] = json!(state);
    set_result(&j.call(&format!("{kind}/set"), args).await?, kind, op, key)
}

pub(in crate::calendar) async fn create_list(a: &Account, p: &Paths, name: &str) -> Result<String> {
    let api = Api::connect(a, p, task_service(a).context("Enable tasks")?).await?;
    let id = match &api {
        Api::Google(g) => field(
            &g.request("POST", LISTS, Some(json!({"title":name})), None).await?,
            "id",
        )?
        .to_owned(),
        Api::Graph(g) => field(
            &g.call(
                Operation::Post,
                &format!("{}{TODO}", base()),
                Some(&json!({"displayName":name})),
                None,
            )
            .await?
            .1,
            "id",
        )?
        .to_owned(),
        Api::Jmap(j) => {
            ensure!(
                j.client.calendar_account(&j.account).may_create_task_list == Some(true),
                "Cannot create JMAP task lists in this account"
            );
            let result = j.call("TaskList/get", json!({"ids":[]})).await?;
            jmap_set(
                j,
                "TaskList",
                None,
                Some(json!({"name":name})),
                field(&result, "state")?,
            )
            .await?
        }
    };
    Ok(format!("{}{id}", api.prefix()))
}

pub(in crate::calendar) async fn change_list(a: &Account, p: &Paths, c: &Calendar, name: Option<&str>) -> Result<()> {
    let api = Api::connect(a, p, c.details.service).await?;
    let key = api.list(c)?;
    let part = segment(key)?;
    let list = api
        .lists()
        .await?
        .into_iter()
        .find(|v| v["id"] == key)
        .context("List removed")?;
    let fresh = api.describe(c.details.service, &list)?;
    ensure!(
        fresh.name == c.name && fresh.details.owned == c.details.owned,
        "Task list changed. Refresh first."
    );
    if let Some(n) = name {
        ensure!(
            c.can_rename() && fresh.details.rights.properties == Some(true) && !n.trim().is_empty(),
            "Cannot rename this task list"
        );
    } else {
        ensure!(
            c.can_delete()
                && fresh.details.default_calendar == Some(false)
                && fresh.details.rights.delete == Some(true),
            "Cannot delete this task list"
        );
    }
    match &api {
        Api::Google(g) => {
            g.request(
                if name.is_some() { "PATCH" } else { "DELETE" },
                &format!("{LISTS}/{part}"),
                name.map(|n| json!({"title":n})),
                Some(field(&list, "etag")?),
            )
            .await?;
        }
        Api::Graph(g) => {
            g.call(
                if name.is_some() {
                    Operation::Patch
                } else {
                    Operation::Delete
                },
                endpoint(&["todo", "lists", key])?.as_str(),
                name.map(|n| json!({"displayName":n})).as_ref(),
                list["@odata.etag"].as_str(),
            )
            .await?;
        }
        Api::Jmap(j) => {
            let (_, state) = j.current("TaskList", key, &revision(&list), "Task list").await?;
            jmap_set(j, "TaskList", Some(key), name.map(|n| json!({"name":n})), &state).await?;
        }
    }
    refresh(a, p, c.details.service, &[])
        .await
        .context("List changed. Sync again to refresh it.")?;
    Ok(())
}

pub(super) async fn write(
    op_id: &str,
    a: &Account,
    p: &Paths,
    c: &Calendar,
    old: Option<&Object>,
    new: Option<&Component>,
) -> Result<String> {
    let api = Api::connect(a, p, c.details.service).await?;
    let list = api.list(c)?;
    let id = old.map(|o| o.url.as_str());
    let part = segment(list)?;
    let suffix = id
        .map(segment)
        .transpose()?
        .map(|s| format!("/{s}"))
        .unwrap_or_default();
    let tag = old.map(|o| o.etag.as_str());
    let patch = new
        .map(|r| fields::patch(c.details.service, old.map(|o| &o.ical), r))
        .transpose()?;
    ensure!(patch.as_ref() != Some(&json!({})), "No task changes");
    let key = match &api {
        Api::Google(g) => {
            let mut path = format!("lists/{part}/tasks{suffix}");
            let mut data = patch;
            if let Some(parent) = data.as_mut().and_then(|d| d.as_object_mut()?.remove("parent")) {
                let previous = data.as_mut().and_then(|d| d.as_object_mut()?.remove("previous"));
                let mut url = reqwest::Url::parse(GOOGLE)?;
                for (k, v) in [
                    ("parent", parent.as_str()),
                    ("previous", previous.as_ref().and_then(Value::as_str)),
                ] {
                    if let Some(value) = v.filter(|v| !v.is_empty()) {
                        url.query_pairs_mut().append_pair(k, value);
                    }
                }
                let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
                if let Some(id) = id {
                    let live = if data.as_ref() == Some(&json!({})) {
                        let live = g.request("GET", &path, None, None).await?;
                        ensure!(
                            live["etag"].as_str() == tag,
                            "Google task changed. Refresh before moving."
                        );
                        live
                    } else {
                        g.request("PATCH", &path, data, tag).await?
                    };
                    ensure!(live["id"] == id, "Google task identity changed");
                    g.request(
                        "POST",
                        &format!("{path}/move{query}"),
                        None,
                        Some(field(&live, "etag")?),
                    )
                    .await?;
                    Store::open(p)?.task_receipt(op_id, id)?;
                    refresh(a, p, c.details.service, &[c])
                        .await
                        .context("Task moved. Refresh the list.")?;
                    return Ok(id.to_owned());
                }
                path.push_str(&query);
            }
            let v = g
                .request(
                    if id.is_none() {
                        "POST"
                    } else if data.is_some() {
                        "PATCH"
                    } else {
                        "DELETE"
                    },
                    &path,
                    data,
                    tag,
                )
                .await?;
            v["id"].as_str().or(id).context("Missing Google task ID")?.to_owned()
        }
        Api::Graph(g) => {
            let op = if id.is_none() {
                Operation::Post
            } else if patch.is_some() {
                Operation::Patch
            } else {
                Operation::Delete
            };
            let mut parts = vec!["todo", "lists", list, "tasks"];
            parts.extend(id);
            graph_tree::write(g, p, c, old, endpoint(&parts)?.as_str(), op, patch).await?
        }
        Api::Jmap(j) => {
            let mut data = patch;
            let state = if let Some(o) = old {
                let (raw, state) = j.current("Task", &o.url, &o.etag, "Task").await?;
                ensure!(raw["taskListIds"][list] == true, "Task moved");
                if let Some(d) = &mut data {
                    fields::relations(d, &raw)?;
                }
                state
            } else {
                if let Some(d) = &mut data {
                    d["taskListIds"] = json!({(list):true});
                    fields::relations(d, &Value::Null)?;
                }
                let v = j.call("Task/get", json!({"ids":[]})).await?;
                field(&v, "state")?.into()
            };
            jmap_set(j, "Task", id, data, &state).await?
        }
    };
    Store::open(p)?.task_receipt(op_id, &key)?;
    refresh(a, p, c.details.service, &[c])
        .await
        .context("Task changed on the server. Sync again to refresh.")?;
    Ok(key)
}

pub(crate) fn same_fields(s: Service, base: &Component, draft: &Component) -> bool {
    fields::patch(s, Some(base), draft).is_ok_and(|v| v == json!({}))
}

/// Compare only the fields in the intended patch. Server-generated times,
/// extension IDs and reminders can differ from our local VTODO projection.
pub(super) fn matches_write(c: &Calendar, op: &TaskOperation, draft: &Component, now: &Component) -> Result<bool> {
    let base = op
        .original
        .as_deref()
        .and_then(ical::parse_for_edit)
        .context("Missing original task")?;
    let s = c.details.service;
    let expected = fields::patch(s, Some(&base), draft)?;
    let Some(t) = now.children_named("VTODO").next() else {
        return Ok(false);
    };
    if t.text("UID") != op.uid || expected.get("previous").is_some() {
        return Ok(false);
    }
    let Ok(mut actual) = fields::patch(s, Some(&base), now) else {
        return Ok(false);
    };
    if let Some(tree) = actual.get_mut("tree") {
        tree["key"] = expected["tree"]["key"].clone();
    }
    Ok(expected == actual)
}

async fn google_move(g: &google::Api, list: &str, dest: &str, id: &str, tag: &str) -> Result<String> {
    let path = format!("lists/{}/tasks/{}", segment(list)?, segment(id)?);
    let live = g.request("GET", &path, None, None).await?;
    ensure!(
        live["id"] == id
            && live["etag"] == tag
            && live["assignmentInfo"].is_null()
            && live["recurrence"].is_null()
            && live["hidden"] != true,
        "Google task changed or cannot be moved"
    );
    let query = reqwest::Url::parse_with_params(GOOGLE, [("destinationTasklist", dest)])?;
    let url = format!("{path}/move?{}", query.query().context("Missing destination")?);
    let reply = g.request("POST", &url, None, Some(tag)).await?;
    Ok(field(&reply, "id")?.into())
}

pub(super) async fn transfer(
    a: &Account,
    p: &Paths,
    from: &Calendar,
    to: &Calendar,
    o: &Object,
    op: &str,
) -> Result<String> {
    let api = Api::connect(a, p, from.details.service).await?;
    let (list, dest) = (api.list(from)?, api.list(to)?);
    let id = match &api {
        Api::Google(g) => google_move(g, list, dest, &o.url, &o.etag).await?,
        Api::Jmap(j) => {
            let (v, state) = j.current("Task", &o.url, &o.etag, "Task").await?;
            ensure!(v["taskListIds"] == json!({(list):true}), "Task membership changed");
            jmap_set(
                j,
                "Task",
                Some(&o.url),
                Some(json!({"taskListIds":{(dest):true}})),
                &state,
            )
            .await?;
            o.url.clone()
        }
        _ => bail!("No safe move operation for this task provider"),
    };
    Store::open(p)?.task_receipt(op, &id)?;
    refresh(a, p, from.details.service, &[from, to])
        .await
        .context("Task moved. Sync again to refresh.")?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_recent_quiet_background_checks_can_skip_tree_discovery() {
        assert!(recent_check(Some("401"), 1000));
        for stamp in [None, Some("invalid"), Some("1001"), Some("400")] {
            assert!(!recent_check(stamp, 1000));
        }
        let mut batch = changes::Batch::default();
        assert!(quiet_delta(true, &batch));
        assert!(!quiet_delta(false, &batch));
        batch.full = true;
        assert!(!quiet_delta(true, &batch));
        batch.full = false;
        batch.rows.insert("a".into(), json!({}));
        assert!(!quiet_delta(true, &batch));
        batch.rows.clear();
        batch.removed.insert("b".into());
        assert!(!quiet_delta(true, &batch));
    }

    #[test]
    fn missing_graph_parent_is_preserved_until_explicit_repair() -> Result<()> {
        let v = json!({"id":"child","title":"Child","@odata.etag":"v1",
            "_thurnTree":{"taskKey":"70bf09b6-79ce-46f7-b627-762476278471",
            "parentKey":"392f8499-fe34-4266-841c-6e37ab2eb9ab","resolved":null,"sortOrder":"12"}});
        let (_, base) = fields::project(GraphTasks, &v)?;
        assert_eq!(outline::invalid_parent(&base.children[0], true), Some("Missing parent"));
        let mut local = base.clone();
        local.children[0].set_text("SUMMARY", "Edited");
        assert_eq!(
            fields::patch(GraphTasks, Some(&base), &local)?,
            json!({"title":"Edited"})
        );
        let mut local = base.clone();
        local.children[0].set_text("X-APPLE-SORT-ORDER", "5");
        assert!(fields::patch(GraphTasks, Some(&base), &local).is_err());
        let mut local = base.clone();
        local.children[0].remove("X-THURN-GRAPH-PARENT");
        let patch = fields::patch(GraphTasks, Some(&base), &local)?;
        assert!(patch["tree"]["parent"].is_null());
        assert_eq!(patch["tree"]["order"], "12");
        Ok(())
    }

    #[test]
    fn windows_zone_names_ignore_case_and_padding() -> Result<()> {
        for (name, zone) in [
            ("Pacific Standard Time", "America/Los_Angeles"),
            (" pacific standard TIME ", "America/Los_Angeles"),
            ("Europe/Paris", "Europe/Paris"),
        ] {
            let v = json!({"id":"1","title":"Hello","startDateTime":{"dateTime":"2027-01-09T12:15:00","timeZone":name}});
            let (_, root) = fields::project(GraphTasks, &v)?;
            let start = root.children[0].get("DTSTART").context("Missing start")?;
            assert_eq!(Component::param(start, "TZID"), Some(zone), "{name:?}");
        }
        Ok(())
    }

    #[test]
    fn patch_leaves_provider_fields_untouched() -> Result<()> {
        let v = json!({"id":"1","title":"Hello","@odata.etag":"v1","categories":["work","blue"],
            "startDateTime":{"dateTime":"2027-01-09T12:15:00.0000000","timeZone":"Pacific Standard Time"},
            "isReminderOn":true,"reminderDateTime":{"dateTime":"2027-01-09T12:00:00","timeZone":"UTC"},
            "checklistItems":[{"displayName":"First"}]});
        let (_, base) = fields::project(GraphTasks, &v)?;
        assert_eq!(base.children[0].all("CATEGORIES").count(), 2);
        assert_eq!(base.children[0].children[0].text("TRIGGER"), "20270109T120000Z");
        let mut local = base.clone();
        set_completion(&mut local.children[0], true)?;
        assert_eq!(
            fields::patch(GraphTasks, Some(&base), &local)?,
            json!({"status":"completed"})
        );
        let mut series = v.clone();
        series["recurrence"] = json!({"pattern":{}});
        assert!(
            fields::project(GraphTasks, &series)?.1.children[0]
                .get("X-THURN-READONLY")
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn planned_is_not_deadline_and_assignment_is_protected() -> Result<()> {
        let v = json!({"id":"t","title":"Prepare","parent":"project","due":"2027-01-08T00:00:00Z",
            "deadline":{"date":{"year":2027,"month":1,"day":10}},"etag":"e1","assignmentInfo":{}});
        let (_, root) = fields::project(GoogleTasks, &v)?;
        let t = &root.children[0];
        assert_eq!(t.text("DUE"), "20270110");
        assert_eq!(t.text("X-THURN-PLANNED-V1"), "20270108");
        assert!(t.get("X-THURN-READONLY").is_some());
        let mut edit = root.clone();
        edit.children[0].remove("DUE");
        assert_eq!(fields::patch(GoogleTasks, Some(&root), &edit)?, json!({"deadline":{}}));
        let mut edit = root.clone();
        edit.children[0].set_raw("DUE", &[], "20270110T091000");
        assert!(fields::patch(GoogleTasks, Some(&root), &edit).is_err());
        Ok(())
    }

    #[test]
    fn graph_midnight_deadline_is_a_calendar_day_but_reminders_and_timed_deadlines_are_instants() -> Result<()> {
        let mut item = json!({"id":"one","title":"Trip","isReminderOn":true,
            "dueDateTime":{"dateTime":"2027-03-09T00:00:00.0000000","timeZone":"Pacific Standard Time"},
            "reminderDateTime":{"dateTime":"2027-03-09T00:00:00","timeZone":"UTC"}});
        let (_, r) = fields::project(GraphTasks, &item)?;
        let t = &r.children[0];
        assert_eq!(
            TaskDate::read(t.get("DUE").unwrap()),
            Some(TaskDate::Day("2027-03-09".parse()?))
        );
        assert_eq!(t.children[0].text("TRIGGER"), "20270309T000000Z");
        let patch = fields::patch(GraphTasks, None, &r)?;
        assert_eq!(
            patch["dueDateTime"],
            json!({"dateTime":"2027-03-09T00:00:00","timeZone":"UTC"})
        );
        item["dueDateTime"]["dateTime"] = json!("2027-03-09T13:30:00");
        let (_, r) = fields::project(GraphTasks, &item)?;
        assert!(matches!(
            TaskDate::read(r.children[0].get("DUE").unwrap()),
            Some(TaskDate::Time { .. })
        ));
        Ok(())
    }

    #[test]
    fn completed_before_first_sync_and_reverted_before_sync() -> Result<()> {
        let mut root = Component::calendar();
        let mut t = Component::new("VTODO");
        t.set_text("UID", "offline");
        t.set_text("SUMMARY", "New");
        t.set_text("STATUS", "NEEDS-ACTION");
        root.children.push(t);
        let mut draft = root.clone();
        set_completion(&mut draft.children[0], true)?;
        for service in [GraphTasks, GoogleTasks, JmapTasks] {
            let data = fields::patch(service, None, &draft)?;
            assert_eq!(data[if service == JmapTasks { "progress" } else { "status" }], "completed");
            assert!(!same_fields(service, &root, &draft));
        }
        set_completion(&mut draft.children[0], false)?;
        for service in [GraphTasks, GoogleTasks, JmapTasks] {
            assert!(same_fields(service, &root, &draft));
        }
        Ok(())
    }

    #[test]
    fn native_dates_and_order_remain_distinct() -> Result<()> {
        let (_, google) = fields::project(
            GoogleTasks,
            &json!({"id":"one","title":"First","parent":"parent","position":"0123","etag":"tag"}),
        )?;
        let mut edit = google.clone();
        edit.children[0].set_text("X-THURN-PREVIOUS-V1", "id:sibling");
        assert_eq!(
            fields::patch(GoogleTasks, Some(&google), &edit)?,
            json!({"parent":"parent","previous":"sibling"})
        );
        let (_, graph) = fields::project(
            GraphTasks,
            &json!({"id":"x","title":"Appointment","categories":["green"]}),
        )?;
        let mut edit = graph.clone();
        edit.children[0].set_text("CATEGORIES", "important");
        let mut alarm = Component::new("VALARM");
        alarm.set_raw("TRIGGER", &[("VALUE", "DATE-TIME")], "20270101T120000Z");
        edit.children[0].children.push(alarm);
        assert_eq!(
            fields::patch(GraphTasks, Some(&graph), &edit)?,
            json!({"categories":["important"],"isReminderOn":true,
            "reminderDateTime":{"dateTime":"2027-01-01T12:00:00","timeZone":"UTC"}})
        );
        Ok(())
    }

    #[test]
    fn jmap_preserves_other_relations() -> Result<()> {
        let mut patch = json!({"parent":"new"});
        fields::relations(
            &mut patch,
            &json!({"relatedTo":{"old":{"relation":{"parent":true,"sibling":true}}}}),
        )?;
        assert_eq!(patch["relatedTo"]["old"]["relation"], json!({"sibling":true}));
        assert_eq!(patch["relatedTo"]["new"]["relation"]["parent"], true);
        Ok(())
    }

    #[tokio::test]
    async fn google_move_checks_revision_and_uses_returned_identity() -> Result<()> {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let api = google::Api::connect(format!("http://{}/", listener.local_addr()?).leak(), "fixture".into())?;
        let server = std::thread::spawn(move || {
            for (path, body) in [
                ("GET /lists/work/tasks/old ", json!({"id":"old","etag":"a"})),
                ("GET /lists/work/tasks/old ", json!({"id":"old","etag":"b"})),
                (
                    "POST /lists/work/tasks/old/move?destinationTasklist=in%2Bbox ",
                    json!({"id":"new","etag":"c"}),
                ),
            ] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0; 4096];
                let n = conn.read(&mut buf).unwrap();
                let request = String::from_utf8_lossy(&buf[..n]);
                assert!(request.starts_with(path), "{request}");
                if path.starts_with("POST") {
                    assert!(request.to_lowercase().contains("if-match: b"))
                }
                write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.to_string().len()
                )
                .unwrap();
            }
        });
        assert!(google_move(&api, "work", "in+box", "old", "stale").await.is_err());
        assert_eq!(google_move(&api, "work", "in+box", "old", "b").await?, "new");
        server.join().unwrap();
        Ok(())
    }

    #[test]
    fn opaque_provider_fields_and_hidden_completions_are_protected() -> Result<()> {
        for k in ["assignmentInfo", "recurrence", "hidden"] {
            let mut v = json!({"id":"t","title":"Test","status":"completed","etag":"a"});
            v[k] = if k == "hidden" { json!(true) } else { json!({}) };
            let (_, r) = fields::project(GoogleTasks, &v)?;
            assert!(state(&r.children[0]).0);
            assert!(r.children[0].get("X-THURN-READONLY").is_some());
        }
        for (service, v) in [
            (
                JmapTasks,
                json!({"id":"t","uid":"u","taskListIds":{"one":true},"title":"Test","relatedTo":{"a":{"relation":{"parent":true}}},"alerts":{"b":{}},"custom":true}),
            ),
            (
                GraphTasks,
                json!({"id":"t","title":"Test","linkedResources":[{"id":"r"}],"checklistItems":[{"id":"s"}],"importance":"high","@odata.etag":"v"}),
            ),
            (
                GoogleTasks,
                json!({"id":"t","title":"Test","links":[{"id":"a"}],"due":"2027-01-02T00:00:00Z","etag":"v"}),
            ),
        ] {
            let (_, r) = fields::project(service, &v)?;
            let mut next = r.clone();
            next.children[0].set_text("SUMMARY", "Only title");
            assert_eq!(fields::patch(service, Some(&r), &next)?, json!({"title":"Only title"}));
        }
        Ok(())
    }

    #[test]
    fn google_fresh_and_incremental_profiles_agree_on_hierarchy() -> Result<()> {
        let api = Api::Google(google::Api::connect("http://127.0.0.1:1/", "fixture".into())?);
        let list = api.describe(GoogleTasks, &json!({"id":"list","title":"Tasks"}))?;
        let child = json!({"id":"child","title":"Child","parent":"root","position":"0002","etag":"v1"});
        let first = json!({"id":"other","title":"Other","parent":"root","position":"0001","etag":"v1"});
        let root = json!({"id":"root","title":"Project","etag":"v1"});
        for incremental in [true, false] {
            let dir = tempfile::tempdir()?;
            let paths = Paths {
                data_dir: dir.path().into(),
                config_file: dir.path().join("config.toml"),
            };
            let s = Store::open(&paths)?;
            s.discover_calendar("test", &list, "")?;
            let lists = calendars(&s)?;
            let apply = |items: &[&Value], full, cursor| -> Result<()> {
                let batch = changes::Batch {
                    full,
                    rows: items
                        .iter()
                        .map(|v| (v["id"].as_str().unwrap().into(), (*v).clone()))
                        .collect(),
                    ..Default::default()
                };
                changes::apply(&s, &s.calendars()?.remove(0), "list", &batch, cursor)?;
                Ok(())
            };
            if incremental {
                apply(&[&child], true, "first")?;
                assert_eq!(task_items(&s, &lists)?[0].task.hierarchy_issue, Some("Missing parent"));
                apply(&[&first, &root], false, "second")?;
            } else {
                apply(&[&root, &child, &first], true, "second")?;
            }
            let rows = task_items(&Store::open_reader(&paths)?, &lists)?;
            assert!(
                rows.iter()
                    .all(|r| r.task.hierarchy_issue.is_none() && !r.workflow.project)
            );
            assert_eq!(
                rows.iter()
                    .map(|r| (r.task.summary.as_str(), r.task.depth))
                    .collect::<Vec<_>>(),
                [("Project", 0), ("Other", 1), ("Child", 1)]
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn google_follows_pages_and_keeps_overlap() -> Result<()> {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}/", listener.local_addr()?);
        let api = google::Api::connect(base.leak(), "fixture".into())?;
        let server = std::thread::spawn(move || {
            for page in [
                json!({"items":[{"id":"a","hidden":true}],"nextPageToken":"a+b"}),
                json!({"items":[{"id":"b","deleted":true}]}),
            ] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0; 4096];
                let n = conn.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                for flag in [
                    "showCompleted=true",
                    "showHidden=true",
                    "showAssigned=true",
                    "showDeleted=true",
                    "updatedMin=",
                ] {
                    assert!(req.contains(flag), "{req}");
                }
                if page.get("nextPageToken").is_none() {
                    assert!(req.contains("pageToken=a%2Bb"));
                }
                write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    page.to_string().len(),
                    page
                )
                .unwrap();
            }
        });
        let (batch, next) = changes::google_tasks(&api, "list", "2020-01-01T00:00:00Z").await?;
        server.join().unwrap();
        assert!(batch.rows.contains_key("a") && batch.removed.contains("b") && !batch.full);
        assert!(next.parse::<Timestamp>()? <= Timestamp::now() - SignedDuration::from_secs(120));
        Ok(())
    }
}

//! Optional Microsoft To Do open extensions. An extension-only edit need
//! not advance a task delta link, so read a separate, paginated ID projection.
//! Never treat this secondary listing as authoritative for task deletion.
use super::*;
use uuid::Uuid;

const NAME: &str = "dev.thurn.task.v1";
const ID: &str = "Microsoft.OutlookServices.OpenTypeExtension.dev.thurn.task.v1";
pub(super) fn setting(url: &str) -> String {
    format!("tasks.extensions.{url}")
}

pub async fn set_task_hierarchy(a: &Account, p: &Paths, c: &Calendar, enabled: bool) -> Result<()> {
    ensure!(
        c.account == a.name && c.details.service == GraphTasks && c.active() && task_service(a) == Some(GraphTasks),
        "Select an active Microsoft To Do list"
    );
    let store = Store::open(p)?;
    ensure!(
        store.task_operations(Some(c))?.is_empty(),
        "Resolve pending changes before switching hierarchy"
    );
    let key = setting(&c.url);
    let previous = store.state(&a.name, &key)?;
    store.transaction(|s| {
        s.set_state(&a.name, &key, enabled.then_some("1"))?;
        s.set_calendar_state(c.id, "", "")
    })?;
    if let Err(err) = refresh(a, p, GraphTasks, &[c]).await {
        store.set_state(&a.name, &key, previous.as_deref())?;
        store.set_calendar_state(c.id, "", "")?;
        return Err(err.context("Could not switch Microsoft To Do hierarchy"));
    }
    Ok(())
}

fn fallback(id: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("https://graph.microsoft.com/todo/tasks/{id}").as_bytes(),
    )
}

fn extension(v: &Value) -> Result<Option<&Value>> {
    let list = array(v, "extensions")?;
    let mut matches = list
        .iter()
        .filter(|e| e["extensionName"] == NAME || e["id"] == ID || e["id"] == NAME);
    let one = matches.next();
    ensure!(matches.next().is_none(), "Ambiguous Thurn task extension");
    if let Some(e) = one {
        ensure!(
            e["version"] == 1 && field(e, "taskKey")?.parse::<Uuid>().is_ok(),
            "Unrecognized task extension version or key"
        );
    }
    Ok(one)
}

pub(super) async fn expand(
    g: &Graph,
    store: &Store,
    row: &crate::store::CalendarRow,
    list: &str,
    batch: &mut changes::Batch,
) -> Result<()> {
    let url = format!(
        "{}{TODO}/{}/tasks?$select=id&$expand=extensions($filter=id%20eq%20'{ID}')",
        base(),
        segment(list)?
    );
    let items = g
        .pages(url)
        .await
        .context("Cannot load Microsoft task hierarchy. Disable hierarchy for flat sync.")?;
    let mut keys = HashMap::new();
    let mut meta = HashMap::new();
    for v in &items {
        let id = field(v, "id")?;
        let ext = extension(v)?;
        let key = match ext {
            Some(e) => field(e, "taskKey")?.parse()?,
            None => fallback(id),
        };
        ensure!(
            keys.insert(key, id).is_none() && meta.insert(id, ext).is_none(),
            "Duplicate task identity"
        );
    }
    for (id, raw) in store.graph_task_snapshots(row.id)? {
        if !batch.full
            && !batch.removed.contains(&id)
            && !batch.rows.contains_key(&id)
            && meta.contains_key(id.as_str())
        {
            let saved: Value = serde_json::from_str(&raw)?;
            if saved.get("_thurnTree").is_some() || meta[id.as_str()].is_some() {
                batch.rows.insert(id, saved);
            }
        }
    }
    for (id, item) in &mut batch.rows {
        let ext = meta
            .get(id.as_str())
            .context("Microsoft tasks changed during hierarchy sync")?;
        item.as_object_mut().context("Missing task")?.remove("_thurnTree");
        if let Some(ext) = ext {
            let mut tree = (*ext).clone();
            if let Some(parent) = ext["parentKey"].as_str().filter(|s| !s.is_empty()) {
                tree["resolved"] = json!(keys.get(&parent.parse::<Uuid>()?));
            }
            item["_thurnTree"] = tree;
        }
    }
    Ok(())
}

pub(super) fn project(v: &Value, t: &mut Component) -> Result<()> {
    let Some(tree) = v.get("_thurnTree") else {
        return Ok(());
    };
    t.set_text("X-THURN-GRAPH-KEY", field(tree, "taskKey")?);
    if let Some(id) = tree["resolved"].as_str() {
        t.set_text("RELATED-TO", id);
    }
    if let Some(n) = tree["sortOrder"].as_str().filter(|s| !s.is_empty()) {
        t.set_text("X-APPLE-SORT-ORDER", &n.parse::<i64>()?.to_string());
    }
    t.set_text("X-THURN-GRAPH-PARENT", tree["parentKey"].as_str().unwrap_or_default());
    Ok(())
}

async fn parent_key(g: &Graph, p: &Paths, c: &Calendar, uid: &str) -> Result<String> {
    let store = Store::open_reader(p)?;
    let obj = store
        .calendar_matches(c.id, &Lookup::Url(uid))?
        .pop()
        .context("Parent removed")?;
    let t = obj.ical.children_named("VTODO").next().context("Parent missing")?;
    let saved = t.text("X-THURN-GRAPH-KEY");
    let key = if saved.is_empty() {
        ensure!(t.get("X-THURN-READONLY").is_none(), "Parent cannot be edited");
        // Persist the legacy derived key before publishing any child
        // reference. This also preserves links made by older clients.
        let list = c.url.splitn(4, ':').nth(3).context("Missing task list")?;
        let path = format!("{}{TODO}/{}/tasks/{}", base(), segment(list)?, segment(uid)?);
        let current = g
            .call(
                Operation::Get,
                &format!("{path}?$expand=extensions($filter=id%20eq%20'{ID}')"),
                None,
                None,
            )
            .await?
            .1;
        ensure!(
            current["id"] == uid && current["@odata.etag"] == obj.etag,
            "Parent changed. Sync again."
        );
        if let Some(ext) = extension(&current)? {
            field(ext, "taskKey")?.to_owned()
        } else {
            let key = fallback(uid).to_string();
            let ext = json!({"@odata.type":"microsoft.graph.openTypeExtension","extensionName":NAME,
                        "version":1,"taskKey":key,"parentKey":"","sortOrder":""});
            let saved = g
                .call(
                    Operation::Post,
                    &format!("{path}/extensions"),
                    Some(&ext),
                    Some(&obj.etag),
                )
                .await?
                .1;
            ensure!(
                saved["taskKey"] == key && saved["version"] == 1,
                "Could not confirm parent identity"
            );
            key
        }
    } else {
        saved.parse::<Uuid>()?.to_string()
    };
    Ok(key)
}

pub(super) async fn write(
    g: &Graph,
    p: &Paths,
    c: &Calendar,
    old: Option<&Object>,
    url: &str,
    op: Operation,
    mut data: Option<Value>,
) -> Result<String> {
    let tag = old.map(|o| o.etag.as_str());
    if let Some(tree) = data.as_mut().and_then(|v| v.as_object_mut()?.remove("tree")) {
        ensure!(
            c.details.task_extensions && Store::open_reader(p)?.state(&c.account, &setting(&c.url))?.is_some(),
            "Enable hierarchy for this list first"
        );
        let key = if let Some(o) = old {
            tree["key"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::parse)
                .transpose()?
                .unwrap_or_else(|| fallback(&o.url))
        } else {
            field(&tree, "uid")?.parse()?
        };
        let parent = if let Some(uid) = tree["parent"].as_str() {
            parent_key(g, p, c, uid).await?
        } else {
            String::new()
        };
        let ext = json!({"@odata.type":"microsoft.graph.openTypeExtension","extensionName":NAME,
            "version":1,"taskKey":key.to_string(),"parentKey":parent,"sortOrder":tree["order"].as_str().unwrap_or_default()});
        if let Some(o) = old {
            // An offline rename and a later indent may share one draft.
            // Chain the two conditional writes using the returned revision.
            let updated;
            let revision = if data != Some(json!({})) {
                updated = g.call(Operation::Patch, url, data.as_ref(), tag).await?.1;
                ensure!(updated["id"] == o.url, "Microsoft task changed during update");
                field(&updated, "@odata.etag")?
            } else {
                &o.etag
            };
            let item = g
                .call(
                    Operation::Get,
                    &format!("{url}?$expand=extensions($filter=id%20eq%20'{ID}')"),
                    None,
                    None,
                )
                .await?
                .1;
            ensure!(
                item["id"] == o.url && item["@odata.etag"] == revision,
                "Task changed before hierarchy update"
            );
            let t = o.ical.children_named("VTODO").next().context("Task missing")?;
            let (op, path) = if let Some(e) = extension(&item)? {
                ensure!(
                    e["taskKey"] == t.text("X-THURN-GRAPH-KEY")
                        && e["parentKey"].as_str().unwrap_or_default() == t.text("X-THURN-GRAPH-PARENT")
                        && e["sortOrder"].as_str().unwrap_or_default() == t.text("X-APPLE-SORT-ORDER"),
                    "Task hierarchy changed"
                );
                (Operation::Patch, format!("{url}/extensions/{ID}"))
            } else {
                ensure!(t.get("X-THURN-GRAPH-KEY").is_none(), "Task hierarchy changed");
                (Operation::Post, format!("{url}/extensions"))
            };
            g.call(op, &path, Some(&ext), Some(revision)).await?;
            return Ok(o.url.clone());
        }
        data.as_mut().unwrap()["extensions"] = json!([ext]);
    }
    let reply = g.call(op, url, data.as_ref(), tag).await?.1;
    Ok(reply["id"]
        .as_str()
        .or_else(|| old.map(|o| o.url.as_str()))
        .context("Missing Graph task ID")?
        .into())
}

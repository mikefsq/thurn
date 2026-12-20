use super::*;

/// No automatic replay after sending. A crash between acceptance and the
/// local acknowledgement is indistinguishable from a lost response.
pub struct TaskOperation {
    pub id: String,
    pub account: String,
    pub list: String,
    pub uid: String,
    pub address: String,
    pub revision: String,
    pub original: Option<String>,
    pub draft: Option<String>,
    pub state: String,
}

impl TaskOperation {
    pub fn action(&self) -> &'static str {
        if self.original.is_none() {
            "create"
        } else if self.draft.is_none() {
            "delete"
        } else {
            "edit"
        }
    }
}

pub(in crate::calendar) fn overlay(store: &Store, c: &Calendar, objects: &mut Vec<Object>) -> Result<()> {
    if c.is_local() || !c.has_tasks() {
        return Ok(());
    }
    for op in store.task_operations(Some(c))? {
        let Some(raw) = op.draft.as_ref().or(op.original.as_ref()) else { continue };
        let Some(mut ical) = parse_ical(raw) else { continue };
        ical.children.retain(|t| t.name == "VTODO" && t.text("UID") == op.uid);
        let Some(t) = ical.children.first_mut() else { continue };
        t.set_text("SUMMARY", &format!("[{} {}] {}", op.state, op.action(), t.text("SUMMARY")));
        t.set_text("X-THURN-READONLY", "TRUE");
        if matches!(op.state.as_str(), "pending" | "sending") {
            for o in objects.iter_mut().filter(|o| o.calendar == c.id && o.url == op.address && o.etag == op.revision) {
                o.ical.children.retain(|t| t.name != "VTODO" || t.text("UID") != op.uid);
            }
        } else {
            // Review copies must not turn the fresh provider task into a duplicate.
            t.set_text("UID", &format!("pending-{}", op.id));
        }
        objects.push(Object {
            calendar: c.id,
            url: format!("pending:{}", op.id),
            etag: String::new(),
            ical,
            id: -1,
            graph: Default::default(),
        });
    }
    Ok(())
}

pub(super) async fn submit(
    a: &Account,
    p: &Paths,
    c: &Calendar,
    uid: &str,
    old: Option<&Object>,
    root: Option<&Component>,
    offline: bool,
) -> Result<String> {
    let store = Store::open(p)?;
    let id = store.enqueue_task(c, uid, old, root.map(ToString::to_string).as_deref())?;
    if offline {
        return Ok(id);
    }
    send(a, p, c, &id).await
}

pub(in crate::calendar) async fn flush(a: &Account, p: &Paths) -> Result<()> {
    let store = Store::open(p)?;
    let ops = store.task_operations(None)?;
    if ops.is_empty() {
        return Ok(());
    }
    let lists = calendars(&store)?;
    for op in ops.into_iter().filter(|op| op.account == a.name && op.state == "pending") {
        if let Some(c) = lists.iter().find(|c| {
            c.account == a.name && c.active() && c.task_list_id().id.to_string() == op.list && c.task_writer(a).is_ok()
        }) {
            send(a, p, c, &op.id).await?;
        }
    }
    Ok(())
}

async fn send(a: &Account, p: &Paths, c: &Calendar, id: &str) -> Result<String> {
    let store = Store::open(p)?;
    let op = store
        .task_operations(Some(c))?
        .into_iter()
        .find(|op| op.id == id)
        .context("Task operation no longer pending")?;
    ensure!(op.account == a.name && store.claim_task(id)?, "Task already claimed");
    let result = deliver(a, p, c, &op).await;
    let status = result.as_ref().err().map(|e| {
        let msg = format!("{e:#}");
        if e.downcast_ref::<reqwest::StatusCode>() == Some(&reqwest::StatusCode::PRECONDITION_FAILED)
            || msg.contains("changed")
            || msg.contains("stateMismatch")
        {
            "conflict"
        } else {
            "review"
        }
    });
    store.finish_task(id, status)?;
    result.with_context(|| format!("Task operation {id} saved for review. Run calendar task-queue."))
}

async fn deliver(a: &Account, p: &Paths, c: &Calendar, op: &TaskOperation) -> Result<String> {
    let kind = c.task_writer(a)?;
    let mut root =
        op.draft.as_ref().map(|raw| ical::parse_for_edit(raw).context("Invalid pending task")).transpose()?;
    let old = if let Some(original) = &op.original {
        let store = Store::open_reader(p)?;
        let obj = match store.task_source(c.id, &op.address, &op.revision, &op.uid) {
            Ok(obj) => {
                ensure!(original == &obj.ical.to_string(), "Task changed since edit");
                obj
            }
            Err(e) if kind == TaskProvider::CalDav && root.is_some() => {
                let Some(current) = store.calendar_matches(c.id, &Lookup::Url(&op.address))?.pop() else {
                    return Err(e);
                };
                let current = store.task_source(c.id, &op.address, &current.etag, &op.uid)?;
                let base = ical::parse_for_edit(original).context("Invalid base task")?;
                root = Some(merge(&op.uid, &base, root.as_ref().unwrap(), &current.ical)?);
                current
            }
            Err(e) => return Err(e),
        };
        Some(obj)
    } else {
        c.require_add(true)?;
        None
    };
    let deleting = root.as_ref().is_none_or(|r| !r.children_named("VTODO").any(|t| t.text("UID") == op.uid));
    if deleting {
        ensure!(c.can_remove(), "Task removal no longer permitted");
    }
    if old.is_some() && root.is_some() {
        ensure!(c.allowed(c.details.rights.edit), "Task editing no longer permitted");
    }
    if let Some(item) = root.as_ref().and_then(|r| r.children_named("VTODO").find(|t| t.text("UID") == op.uid))
        && let Some(uid) = outline::parent(item)
        && old
            .as_ref()
            .and_then(|o| o.ical.children_named("VTODO").find(|t| t.text("UID") == op.uid))
            .and_then(outline::parent)
            .as_ref()
            != Some(&uid)
    {
        let store = Store::open_reader(p)?;
        let lists = std::slice::from_ref(c);
        let all = tasks(lists, &lookup(&store, lists, Lookup::Tasks)?);
        let parent = all.iter().find(|t| t.binding.uid == uid).context("Parent no longer exists")?;
        TaskEdit { parent: Some(Some(parent.binding.clone())), ..Default::default() }.apply(
            &store,
            c,
            &mut item.clone(),
        )?;
    }
    match kind {
        TaskProvider::Native(_) => native::write(a, p, c, old.as_ref(), root.as_ref()).await,
        TaskProvider::Local => bail!("Local tasks do not require sync"),
        TaskProvider::CalDav => match (old, root.as_mut()) {
            (None, Some(r)) => backend::insert_dav(a, p, c, r, &op.uid, false).await,
            (Some(o), None) => {
                Backend::CalDav.remove(a, p, c, &o).await?;
                Ok(o.url)
            }
            (Some(o), Some(r)) => {
                let dav = client(a, p).await?;
                if deleting {
                    backend::check_remove(&dav, a, c).await?;
                }
                let data = r.to_string();
                let etag = dav.put(Kind::Calendars, &o.url, &data, Some(&o.etag)).await?;
                store_after_put(&dav, p, c, &o.url, etag, &data).await?;
                Ok(o.url)
            }
            _ => bail!("Empty task operation"),
        },
    }
}

// Only rebase an unsent edit on a freshly synced DAV resource. Reject any
// conflict in a group of interdependent properties, then use the new ETag.
fn merge(uid: &str, base: &Component, draft: &Component, remote: &Component) -> Result<Component> {
    fn item<'a>(root: &'a Component, uid: &str) -> Result<&'a Component> {
        let mut found = root.children_named("VTODO").filter(|t| t.text("UID") == uid);
        let t = found.next().context("Task changed or removed")?;
        ensure!(
            found.next().is_none() && !recurring(t) && t.all("UID").count() == 1,
            "Task changed into a series or is ambiguous"
        );
        Ok(t)
    }
    let (a, b, c) = (item(base, uid)?, item(draft, uid)?, item(remote, uid)?);
    ensure!(
        !remote.children.iter().any(|t| t.get("ORGANIZER").is_some() || t.get("ATTENDEE").is_some())
            && !state(c).1
            && a.children == b.children,
        "Task changed. Review before retrying."
    );
    let mut result = remote.clone();
    let t = result.children.iter_mut().find(|t| t.name == "VTODO" && t.text("UID") == uid).unwrap();
    for keys in [
        &["SUMMARY"][..],
        &["DESCRIPTION"],
        &["CATEGORIES"],
        &["PRIORITY"],
        &["DTSTART", "DUE", "DURATION"],
        &["RELATED-TO", "X-APPLE-SORT-ORDER"],
        &["STATUS", "COMPLETED", "PERCENT-COMPLETE"],
        &["DTSTAMP", "LAST-MODIFIED"],
    ] {
        let props =
            |t: &Component| t.props.iter().filter(|p| keys.contains(&p.name.as_str())).cloned().collect::<Vec<_>>();
        let before = props(a);
        let after = props(b);
        if before == after {
            continue;
        }
        ensure!(keys[0] == "DTSTAMP" || props(c) == before, "Task changed in both clients. Review before retrying.");
        t.props.retain(|p| !keys.contains(&p.name.as_str()));
        t.props.extend(after);
    }
    Ok(result)
}

#[test]
fn stale_dav_edits_keep_remote_fields_and_refuse_overlaps() -> Result<()> {
    let mut base = Component::calendar();
    let mut t = Component::new("VTODO");
    t.set_text("UID", "x");
    t.set_text("SUMMARY", "old");
    base.children.push(t);
    let mut draft = base.clone();
    draft.children[0].set_text("SUMMARY", "new");
    let mut remote = base.clone();
    remote.children[0].set_text("X-CLIENT", "other");
    let result = merge("x", &base, &draft, &remote)?;
    assert_eq!(result.children[0].text("SUMMARY"), "new");
    assert_eq!(result.children[0].text("X-CLIENT"), "other");
    remote.children[0].set_text("SUMMARY", "overlap");
    assert!(merge("x", &base, &draft, &remote).is_err());
    Ok(())
}

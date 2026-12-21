use super::*;

/// The local snapshot and the server-confirmed revision for a compensating edit.
pub struct TaskHistory {
    pub id: String,
    pub account: String,
    pub list: String,
    pub uid: String,
    pub address: String,
    pub revision: String,
    pub original: Option<String>,
    pub confirmed: Option<String>,
    pub source: Option<String>,
}

impl TaskHistory {
    pub fn action(&self) -> &'static str {
        if self.source.is_some() {
            "move"
        } else if self.original.is_none() {
            "create"
        } else if self.confirmed.is_none() {
            "delete"
        } else {
            "edit"
        }
    }
    pub fn summary(&self) -> String {
        self.confirmed
            .as_ref()
            .or(self.original.as_ref())
            .and_then(|raw| parse_ical(raw))
            .and_then(|r| {
                r.children_named("VTODO")
                    .find(|t| t.text("UID") == self.uid)
                    .map(|t| t.text("SUMMARY"))
            })
            .unwrap_or_else(|| self.uid.clone())
    }
}

/// On lease expiry, compare the refreshed provider snapshot to the base
/// and draft before considering another conditional request.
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
    pub destination: Option<String>,
    pub prerequisite: Option<String>,
    pub retry_at: i64,
    pub receipt: Option<String>,
}

impl TaskOperation {
    pub(crate) fn cancels(&self, c: &Calendar, draft: Option<&str>) -> bool {
        if draft.is_none() {
            return self.original.is_none();
        }
        // Toggling completion twice leaves local timestamps but no native
        // patch. Cancel that draft instead of queuing an empty PATCH.
        c.details.service.native_tasks()
            && self.original.as_deref().and_then(ical::parse_for_edit)
                .zip(draft.and_then(ical::parse_for_edit))
                .is_some_and(|(base, next)| native::same_fields(c.details.service, &base, &next))
    }

    // Use a different revision for every draft. Never pass this synthetic
    // revision to a provider or replace the base used for a three-way merge.
    pub(crate) fn draft_revision(&self) -> Option<String> {
        let raw = self.draft.as_ref()?;
        (self.state == "pending" && self.destination.is_none() && self.receipt.is_none())
            .then(|| format!("pending:{}:{}", self.action(), crate::store::digest(raw.as_bytes())))
    }

    pub fn action(&self) -> &'static str {
        if self.destination.is_some() {
            "move"
        } else if self.original.is_none() {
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
    store.bind_tasks(c, objects)?;
    for op in store.task_operations(Some(c))? {
        let Some(raw) = op.draft.as_ref().or(op.original.as_ref()) else {
            continue;
        };
        let Some(mut ical) = parse_ical(raw) else {
            continue;
        };
        ical.children.retain(|t| t.name == "VTODO" && t.text("UID") == op.uid);
        let removed = ical.children.is_empty() || op.action() == "delete";
        if ical.children.is_empty()
            && let Some(mut base) = op.original.as_ref().and_then(|raw| parse_ical(raw))
        {
            base.children.retain(|t| t.name == "VTODO" && t.text("UID") == op.uid);
            ical = base;
        }
        let Some(t) = ical.children.first_mut() else { continue };
        let revision = op.draft_revision().filter(|_| !removed);
        if revision.is_none() {
            t.set_text(
                "SUMMARY",
                &format!("[{} {}] {}", op.state, op.action(), t.text("SUMMARY")),
            );
            t.set_text("X-THURN-READONLY", "TRUE");
        }
        let mut task_key = None;
        if removed || !matches!(op.state.as_str(), "pending" | "sending") {
            t.children.retain(|c| c.name != "VALARM");
        }
        if matches!(op.state.as_str(), "pending" | "sending") {
            for o in objects
                .iter_mut()
                .filter(|o| o.calendar == c.id && o.url == op.address && o.etag == op.revision)
            {
                task_key = o.task_key.clone();
                o.ical.children.retain(|t| t.name != "VTODO" || t.text("UID") != op.uid);
            }
        } else {
            // Review copies must not turn the fresh provider task into a duplicate.
            t.set_text("UID", &format!("pending-{}", op.id));
        }
        objects.push(Object {
            task_key,
            calendar: c.id,
            url: format!("pending:{}", op.id),
            etag: revision.unwrap_or_default(),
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
    if offline || !store.task_ready(&id)? {
        return Ok(id);
    }
    send(a, p, c, &id).await
}

pub(in crate::calendar) async fn flush(
    a: &Account,
    p: &Paths,
    refreshed: Option<&std::collections::HashSet<i64>>,
) -> Result<()> {
    let store = Store::open(p)?;
    let mut ops = store.task_operations(None)?;
    ops.retain(|op| op.account == a.name);
    if ops.is_empty() {
        return Ok(());
    }
    let lists = calendars(&store)?;
    let mut first = None;
    // A later offline edit can make an older draft depend on a newly
    // created parent. Deliver it after its prerequisite in the same pass.
    let mut waiting = std::collections::HashMap::<String, Vec<TaskOperation>>::new();
    let mut ready = std::collections::VecDeque::new();
    for op in ops {
        if let Some(parent) = op.prerequisite.clone() {
            waiting.entry(parent).or_default().push(op);
        } else {
            ready.push_back(op);
        }
    }
    while let Some(op) = ready.pop_front() {
        if let Some(children) = waiting.remove(&op.id) {
            ready.extend(children);
        }
        let Some(c) = lists.iter().find(|c| {
            c.account == a.name && c.active() && c.task_list_id().id.to_string() == op.list && c.task_writer(a).is_ok()
        }) else {
            continue;
        };
        if let Some(ok) = refreshed
            && (!ok.contains(&c.id)
                || op.destination.as_ref().is_some_and(|dest| {
                    !lists
                        .iter()
                        .any(|d| d.task_list_id().id.to_string() == *dest && ok.contains(&d.id))
                }))
        {
            continue;
        }
        if op.state == "uncertain" && op.destination.is_none() && op.original.is_some() && op.receipt.is_none() {
            match recover_write(&store, c, &op) {
                Ok(true) => {
                    if let Err(e) = send(a, p, c, &op.id).await {
                        first.get_or_insert(e);
                    }
                }
                Ok(false) => {}
                Err(e) => {
                    first.get_or_insert(e);
                }
            }
        } else if matches!(op.state.as_str(), "uncertain" | "review") {
            // Reconcile only a saved receipt or a server-visible, client-assigned UID.
            // A matching title or similar content is never sufficient.
            let Some(dest) = destination(&store, a, &op).ok() else {
                continue;
            };
            let key = if let Some(key) = op.receipt.as_ref() {
                key.clone()
            } else if (op.original.is_none() || op.destination.is_some())
                && matches!(dest.details.service, Service::CalDav | Service::JmapTasks)
            {
                let found = store.calendar_matches(dest.id, &Lookup::TaskUid(&op.uid))?;
                let [o] = found.as_slice() else { continue };
                let Some(draft) = op
                    .draft
                    .as_ref()
                    .or(op.original.as_ref())
                    .and_then(|s| ical::parse_for_edit(s))
                else {
                    continue;
                };
                if !same_create(&draft, &o.ical, &op.uid) {
                    continue;
                }
                o.url.clone()
            } else {
                continue;
            };
            if op.destination.is_some() && !store.calendar_matches(c.id, &Lookup::Url(&op.address))?.is_empty() {
                continue;
            }
            // Another client may already have reconciled it.
            if let Err(e) = confirm(&store, &dest, &op, &key) {
                first.get_or_insert(e);
            }
        } else if op.state == "pending" && op.retry_at <= Timestamp::now().as_second() {
            if op.prerequisite.is_some() && !store.task_ready(&op.id)? {
                continue;
            }
            if let Err(e) = send(a, p, c, &op.id).await {
                first.get_or_insert(e);
            }
        }
    }
    first.map_or(Ok(()), Err)
}

// Called only after a complete pull. A changed revision must never be
// rebased and resent here: it may be the result of our own interrupted PUT.
fn recover_write(store: &Store, c: &Calendar, op: &TaskOperation) -> Result<bool> {
    let mut conflict = false;
    let retry = store.transaction(|s| {
        let current = s.calendar_matches(c.id, &Lookup::Url(&op.address))?.pop();
        let unchanged = current
            .as_ref()
            .is_some_and(|o| o.etag == op.revision && op.original.as_ref() == Some(&o.ical.to_string()));
        if unchanged {
            return s.recover_claim(&op.id, "pending");
        }
        let accepted = match (&current, op.draft.as_deref()) {
            (None, None) => s.calendar_matches(c.id, &Lookup::TaskUid(&op.uid))?.is_empty(),
            (Some(o), Some(raw)) => {
                let draft = ical::parse_for_edit(raw).context("Invalid interrupted task edit")?;
                if c.details.service.native_tasks() {
                    native::matches_write(c, op, &draft, &o.ical)?
                } else if draft.children_named("VTODO").any(|t| t.text("UID") == op.uid) {
                    same_create(&draft, &o.ical, &op.uid)
                } else {
                    !o.ical.children_named("VTODO").any(|t| t.text("UID") == op.uid)
                }
            }
            _ => false,
        };
        if accepted {
            if s.recover_claim(&op.id, "review")? {
                confirm(s, c, op, &op.address)?;
            }
        } else {
            conflict = s.recover_claim(&op.id, "conflict")?;
        }
        Ok(false)
    })?;
    ensure!(
        !conflict,
        "Task changed during an interrupted write. Review the saved change."
    );
    Ok(retry)
}

fn same_create(a: &Component, b: &Component, uid: &str) -> bool {
    let normalized = |r: &Component| {
        let mut iter = r.children_named("VTODO").filter(|v| v.text("UID") == uid);
        let mut t = iter.next()?.clone();
        if iter.next().is_some() {
            return None;
        }
        for k in ["DTSTAMP", "LAST-MODIFIED", "CREATED"] {
            t.remove(k)
        }
        t.props.sort_by(|x, y| x.name.cmp(&y.name));
        Some(t)
    };
    normalized(a).is_some_and(|t| Some(t) == normalized(b))
}

fn destination(store: &Store, a: &Account, op: &TaskOperation) -> Result<Calendar> {
    let list = op.destination.as_ref().unwrap_or(&op.list);
    calendars(store)?
        .into_iter()
        .find(|c| {
            c.account == a.name && c.active() && c.task_list_id().id.to_string() == *list && c.task_writer(a).is_ok()
        })
        .context("Task destination is unavailable")
}

fn confirm(store: &Store, dest: &Calendar, op: &TaskOperation, key: &str) -> Result<()> {
    let obj = store.calendar_matches(dest.id, &Lookup::Url(key))?.pop();
    if op.draft.is_none() && op.destination.is_none() {
        ensure!(obj.is_none(), "Removal not yet confirmed. Sync again.");
        return store.accept_task(op, dest, key, None, &op.uid);
    }
    let o = obj.context("Waiting for the server to confirm the task. Sync again.")?;
    let uid = if matches!(dest.details.service, Service::GoogleTasks | Service::GraphTasks) {
        key
    } else {
        &op.uid
    };
    let removing = op
        .draft
        .as_ref()
        .and_then(|s| ical::parse_for_edit(s))
        .is_some_and(|r| !r.children_named("VTODO").any(|t| t.text("UID") == op.uid));
    ensure!(
        o.ical.children_named("VTODO").filter(|t| t.text("UID") == uid).count() == usize::from(!removing),
        "Unconfirmed task identity"
    );
    if op.original.is_some() && op.destination.is_none() {
        ensure!(
            o.etag != op.revision
                || (dest.details.task_extensions && op.original.as_deref() != Some(&o.ical.to_string())),
            "Task revision has not advanced. Sync again."
        )
    }
    if dest.details.service.native_tasks()
        && let Some(requested) = op.draft.as_ref().and_then(|s| ical::parse_for_edit(s))
    {
        let desired = requested.children_named("VTODO").next().context("Missing saved task")?;
        let actual = o.ical.children_named("VTODO").next().context("Missing synced task")?;
        ensure!(
            desired.text("SUMMARY") == actual.text("SUMMARY") && state(desired) == state(actual),
            "The provider returned a different task. Review the saved change."
        );
        ensure!(
            dest.details.service == Service::GoogleTasks || desired.text("DESCRIPTION") == actual.text("DESCRIPTION"),
            "The provider returned different notes. Review the saved change."
        );
        ensure!(
            outline::parent(desired) == outline::parent(actual)
                && desired.text("X-APPLE-SORT-ORDER") == actual.text("X-APPLE-SORT-ORDER"),
            "Task hierarchy was not confirmed. Review the saved change."
        );
    }
    let raw = store.task_source(dest.id, key, &o.etag, uid)?;
    store.accept_task(op, dest, key, Some(&raw), uid)
}

pub(super) async fn send(a: &Account, p: &Paths, c: &Calendar, id: &str) -> Result<String> {
    let store = Store::open(p)?;
    let op = store.transaction(|s| {
        let op = s
            .task_operation(Some(c), id)?
            .context("Task operation no longer pending")?;
        ensure!(
            op.account == a.name && s.claim_task(id)?,
            "Task unavailable or waiting for an earlier change"
        );
        Ok(op)
    })?;
    let result = deliver(a, p, c, &op).await;
    if let Ok(key) = result {
        let fresh = store
            .task_operation(Some(c), &op.id)?
            .context("Task operation changed")?;
        let accepted = destination(&store, a, &fresh).and_then(|dest| confirm(&store, &dest, &fresh, &key));
        if accepted.is_err() {
            store.finish_task(id, Some("review"))?;
        }
        return accepted.map(|_| key);
    }
    let e = result.unwrap_err();
    let msg = format!("{e:#}");
    let status = e
        .downcast_ref::<reqwest::StatusCode>()
        .map(|s| u32::from(s.as_u16()))
        .or_else(|| crate::sync::retry::http_status(&e));
    let receipt = store.task_operation(Some(c), id)?.is_some_and(|v| v.receipt.is_some());
    if !receipt && (status == Some(429) || e.downcast_ref::<reqwest::Error>().is_some_and(|e| e.is_connect())) {
        store.postpone_task(id, e.downcast_ref::<RetryTask>().map_or(0, |r| r.0))?;
        return Err(e.context("Task queued for retry"));
    }
    // Google's own wording says nothing about a conflict.
    let ours = e.downcast_ref::<google::Refusal>().is_none();
    let state = if !receipt && (status == Some(412) || ours && (msg.contains("changed") || msg.contains("stateMismatch"))) {
        "conflict"
    } else {
        "review"
    };
    store.finish_task(id, Some(state))?;
    Err(e.context(format!(
        "Task operation {id} saved for review. Run calendar task-queue."
    )))
}

#[derive(Debug)]
pub(crate) struct RetryTask(pub i64);
impl std::fmt::Display for RetryTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Retry in {} seconds", self.0)
    }
}

async fn deliver(a: &Account, p: &Paths, c: &Calendar, op: &TaskOperation) -> Result<String> {
    let kind = c.task_writer(a)?;
    let mut root = op
        .draft
        .as_ref()
        .map(|raw| ical::parse_for_edit(raw).context("Invalid pending task"))
        .transpose()?;
    let old = if let Some(original) = &op.original {
        let store = Store::open_reader(p)?;
        let obj = match store.task_source(c.id, &op.address, &op.revision, &op.uid) {
            Ok(obj) => {
                ensure!(original == &obj.ical.to_string(), "Task changed since edit");
                obj
            }
            Err(e) if op.destination.is_none() && root.is_some() && !store.is_task_undo(&op.id)? => {
                let Some(current) = store.calendar_matches(c.id, &Lookup::Url(&op.address))?.pop() else {
                    return Err(e);
                };
                let current = store.task_source(c.id, &op.address, &current.etag, &op.uid)?;
                let base = ical::parse_for_edit(original).context("Invalid base task")?;
                root = Some(merge(&op.uid, &base, root.as_ref().unwrap(), &current.ical)?);
                Store::open(p)?.rebase_task(&op.id, &current, &root.as_ref().unwrap().to_string())?;
                current
            }
            Err(e) => return Err(e),
        };
        Some(obj)
    } else {
        c.require_add(true)?;
        None
    };
    if op.destination.is_some() {
        let target = destination(&Store::open_reader(p)?, a, op)?;
        let original = old.as_ref().context("Missing move source")?;
        ensure!(
            c.can_remove() && target.can_create_task() && c.id != target.id && target.task_writer(a)? == kind,
            "Task move permissions changed"
        );
        return transfer::deliver_move(a, p, c, &target, original, op).await;
    }
    let deleting = root
        .as_ref()
        .is_none_or(|r| !r.children_named("VTODO").any(|t| t.text("UID") == op.uid));
    if deleting {
        ensure!(c.can_remove(), "Task removal no longer permitted");
        // Inspect the confirmed graph, not the optimistic queue overlay. A
        // failed child promotion or a late remote child must stop this delete.
        ensure!(
            !Store::open_reader(p)?.has_task_children(c.id, &op.uid)?,
            "Task children changed or are still syncing. Resolve them before deleting the parent."
        );
    }
    if old.is_some() && root.is_some() {
        ensure!(c.allowed(c.details.rights.edit), "Task editing no longer permitted");
    }
    if let Some(item) = root
        .as_ref()
        .and_then(|r| r.children_named("VTODO").find(|t| t.text("UID") == op.uid))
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
        let parent = all
            .iter()
            .find(|t| t.binding.uid == uid)
            .context("Parent no longer exists")?;
        TaskEdit {
            parent: Some(Some(parent.binding.clone())),
            ..Default::default()
        }
        .apply(&store, c, &mut item.clone())?;
    }
    match kind {
        TaskProvider::Native(_) => native::write(&op.id, a, p, c, old.as_ref(), root.as_ref()).await,
        TaskProvider::Local => bail!("Local tasks do not require sync"),
        TaskProvider::CalDav => match (old, root.as_mut()) {
            (None, Some(r)) => {
                no_scheduling(r);
                let dav = client(a, p).await?;
                let key = dav.new_url(Kind::Calendars, &c.url, &op.uid)?;
                let data = r.to_string();
                let tag = dav.put(Kind::Calendars, &key, &data, None).await?;
                Store::open(p)?.task_receipt(&op.id, &key)?;
                store_after_put(&dav, p, c, &key, tag, &data).await?;
                Ok(key)
            }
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
                Store::open(p)?.task_receipt(&op.id, &o.url)?;
                store_after_put(&dav, p, c, &o.url, etag, &data).await?;
                Ok(o.url)
            }
            _ => bail!("Empty task operation"),
        },
    }
}

/// Undo is a new conditional operation. No part of an unverified or stale
/// provider snapshot may be written back to make history look consistent.
pub async fn undo_task_change(a: &Account, p: &Paths, id: &str) -> Result<()> {
    let store = Store::open(p)?;
    let (c, op) = queue_undo(&store, a, id)?;
    send(a, p, &c, &op).await.map(drop)
}

pub(super) fn queue_undo(store: &Store, a: &Account, id: &str) -> Result<(Calendar, String)> {
    let entry = store
        .task_history()?
        .into_iter()
        .find(|h| h.id == id && h.account == a.name)
        .context("No such task change")?;
    let lists = calendars(store)?;
    let list = |key: &str| {
        lists
            .iter()
            .find(|c| {
                c.account == a.name && c.active() && c.task_list_id().id.to_string() == key && c.task_writer(a).is_ok()
            })
            .context("Task list no longer available")
    };
    let c = list(&entry.list)?;
    let op = store.transaction(|s| {
        let current = if let Some(raw) = entry.confirmed.as_ref() {
            let o = s.task_source(c.id, &entry.address, &entry.revision, &entry.uid)?;
            ensure!(o.ical.to_string() == *raw, "Task changed since this operation");
            ensure!(
                !o.ical
                    .children_named("VTODO")
                    .any(|t| t.get("X-THURN-READONLY").is_some() || recurring(t)),
                "Cannot undo a protected task"
            );
            Some(o)
        } else {
            c.require_add(true)?;
            ensure!(
                s.calendar_matches(c.id, &Lookup::TaskUid(&entry.uid))?.is_empty(),
                "A task with this UID already exists"
            );
            ensure!(
                matches!(c.details.service, Service::CalDav | Service::JmapTasks),
                "Restoring this deleted task requires a new provider ID. Recreate it from its history."
            );
            None
        };
        let target = entry.source.as_deref().map(list).transpose()?;
        if entry.original.is_none() || target.is_some() {
            ensure!(c.can_remove(), "No permission to remove this task");
            let rows = s.calendar_matches(c.id, &Lookup::Tasks)?;
            ensure!(
                !rows.iter().any(|o| o
                    .ical
                    .children_named("VTODO")
                    .any(|t| outline::parent(t).as_ref() == Some(&entry.uid))),
                "Undo child tasks first"
            );
        } else if current.is_some() {
            ensure!(c.allowed(c.details.rights.edit), "No permission to edit this task");
        }
        let draft = if target.is_none() {
            entry.original.as_deref()
        } else {
            None
        };
        let op = s.enqueue_task(c, &entry.uid, current.as_ref(), draft)?;
        if let Some(to) = target {
            to.require_add(true)?;
            s.plan_task_move(&op, to, None)?;
        }
        s.link_task_undo(&op, id)?;
        Ok(op)
    })?;
    Ok((c.clone(), op))
}

// Only rebase an unsent edit on a freshly synced resource. Reject any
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
        !remote
            .children
            .iter()
            .any(|t| t.get("ORGANIZER").is_some() || t.get("ATTENDEE").is_some())
            && (!state(c).1 || state(a).1)
            && c.get("X-THURN-READONLY").is_none(),
        "Task changed. Review before retrying."
    );
    ensure!(
        a.text("X-THURN-GRAPH-KEY") == c.text("X-THURN-GRAPH-KEY"),
        "Task identity changed"
    );
    let mut result = remote.clone();
    let t = result
        .children
        .iter_mut()
        .find(|t| t.name == "VTODO" && t.text("UID") == uid)
        .unwrap();
    if a.children != b.children {
        ensure!(a.children == c.children, "Reminder changed in both clients");
        t.children = b.children.clone();
    }
    for keys in [
        &["SUMMARY"][..],
        &["DESCRIPTION"],
        &["CATEGORIES"],
        &["PRIORITY"],
        &["DTSTART", "DUE", "DURATION"],
        &[
            "RELATED-TO",
            "X-APPLE-SORT-ORDER",
            "X-THURN-POSITION",
            "X-THURN-GRAPH-PARENT",
            "X-THURN-PREVIOUS-V1",
        ],
        &["X-THURN-PLANNED-V1"],
        &["X-THURN-GRAPH-REPEAT"],
        &["STATUS", "COMPLETED", "PERCENT-COMPLETE"],
        &["DTSTAMP", "LAST-MODIFIED"],
    ] {
        let props = |t: &Component| {
            t.props
                .iter()
                .filter(|p| keys.contains(&p.name.as_str()))
                .cloned()
                .collect::<Vec<_>>()
        };
        let before = props(a);
        let after = props(b);
        if before == after {
            continue;
        }
        ensure!(
            keys[0] == "DTSTAMP" || props(c) == before,
            "Task changed in both clients. Review before retrying."
        );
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

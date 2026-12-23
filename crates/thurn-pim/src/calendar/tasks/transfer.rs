//! Move complete resources only, in one account and one service. Every
//! server operation has its own durable claim. Never copy and then delete.
use super::*;

pub async fn move_tasks(
    a: &Account,
    p: &Paths,
    from: &Calendar,
    to: &Calendar,
    root: &Task,
    offline: bool,
) -> Result<()> {
    if from.is_local() {
        return move_local_tasks(p, from, to, root);
    }
    let ops = queue_move(&Store::open(p)?, a, from, to, root)?;
    if !offline {
        for id in ops {
            queue::send(a, p, from, &id).await?;
        }
    }
    Ok(())
}

pub(super) async fn deliver_move(
    a: &Account,
    p: &Paths,
    from: &Calendar,
    to: &Calendar,
    o: &Object,
    op: &TaskOperation,
) -> Result<String> {
    let store = Store::open(p)?;
    ensure!(
        store.calendar_matches(to.id, &Lookup::TaskUid(&op.uid))?.is_empty(),
        "Task already exists at destination"
    );
    if from.details.service.native_tasks() {
        return native::transfer(a, p, from, to, o, &op.id).await;
    }
    let dav = client(a, p).await?;
    backend::check_remove(&dav, a, from).await?;
    let target = dav.new_url(Kind::Calendars, &to.url, &op.uid)?;
    dav.move_resource(&o.url, &target, &o.etag).await?;
    store.task_receipt(&op.id, &target)?;
    let items = dav
        .fetch(Kind::Calendars, &to.url, std::slice::from_ref(&target))
        .await?;
    let moved = items
        .iter()
        .find(|r| r.url == target)
        .context("Sync to confirm task move")?;
    ensure!(
        ical::parse_for_edit(&moved.data).is_some_and(|r| r.children_named("VTODO").any(|t| t.text("UID") == op.uid)),
        "Moved task changed"
    );
    store.transaction(|s| {
        s.task_source(from.id, &o.url, &o.etag, &op.uid)?;
        s.put_event(to.id, &target, &moved.etag, &moved.data)?;
        s.delete_event(from.id, &o.url)?;
        Ok(())
    })?;
    Ok(target)
}

pub(super) fn queue_move(store:&Store, a:&Account,from:&Calendar,to:&Calendar,root:&Task)->Result<Vec<String>>{
    let provider = task_writer(from, a)?;
    ensure!(
        from.id != to.id && task_writer(to, a)? == provider && to.can_create_task(),
        "Choose a different writable list on this account"
    );
    ensure!(
        from.details.service != Service::GraphTasks,
        "Microsoft To Do cannot safely move this resource. Move it in To Do."
    );
    ensure!(
        root.parent.is_none(),
        "Detach the subtask before moving it to a different list"
    );
    root.binding.moved(to.task_list_id(), String::new())?;
    store.transaction(|s| {
        let lists = std::slice::from_ref(from);
        let rows = tasks(lists, &lookup(s, lists, Lookup::Tasks)?);
        let i = rows
            .iter()
            .position(|t| t.binding == root.binding && t.revision == root.revision)
            .context("Task changed")?;
        let mut ids = Vec::<String>::new();
        for t in &rows[i..] {
            if !ids.is_empty() && t.depth <= root.depth {
                break;
            }
            ensure!(
                ids.is_empty() || from.details.service != Service::GoogleTasks,
                "Move Google subtasks separately before moving their parent"
            );
            let mut o = s.task_source(from.id, &t.binding.provider_id, &t.revision, &t.binding.uid)?;
            s.bind_tasks(from, std::slice::from_mut(&mut o))?;
            checked_root(from, &o, t, TaskChange::Delete)?;
            ensure!(
                !t.shared_resource && s.calendar_matches(to.id, &Lookup::TaskUid(&t.binding.uid))?.is_empty(),
                "Shared resource or duplicate task in destination"
            );
            let id = s.enqueue_task(from, &t.binding.uid, Some(&o), None, same_fields)?;
            s.plan_task_move(&id, to, ids.last().map(String::as_str))?;
            ids.push(id);
        }
        Ok(ids)
    })
}

//! Opt-in deadline tracking. Keep event identity private and change only the
//! deadline the user originally linked. A concurrent task edit wins.
use super::*;
use thurn_app::{
    config::Config,
    tasks::availability::{boundary, by_event},
};
use thurn_store::store::Store;

pub(super) fn check(g: &Gui) {
    if g.tasks.checking.replace(true) {
        g.tasks.check_again.set(true);
        return;
    }
    let (paths, cfg, weak) = (g.paths.clone(), g.cfg(), g.weak());
    thurn_app::runtime::spawn(async move {
        let result = thurn_app::jobs::work("task-meetings", move || update(&paths, &cfg)).await;
        let Some(g) = weak.upgrade() else { return };
        g.tasks.checking.set(false);
        let again = g.tasks.check_again.take();
        match result {
            Ok(Ok(Some(receipt))) => {
                for (account, _) in receipt.operations {
                    g.calendar_sync.request_for(account);
                }
                g.tasks_changed();
                g.refresh_reminders();
                #[cfg(not(feature = "calendar"))]
                refresh(&g);
                return;
            }
            Ok(Ok(None)) => {}
            _ => g.status(
                "Could not update linked deadlines. Refresh Tasks to retry.",
                true,
            ),
        }
        if again {
            check(&g);
        }
    });
}

fn update(paths: &thurn_base::Paths, cfg: &Config) -> Result<Option<cal::TaskReceipt>> {
    let store = Store::open_reader(paths)?;
    if !store.has_linked_deadlines()? {
        return Ok(None);
    }
    let calendars = cal::visible_calendars(&store, cfg)?;
    let m = Model::load(&store, cfg)?;
    let mut actions = Vec::new();
    for row in &m.items {
        let Some(link) = &row.workflow.meeting else {
            continue;
        };
        if row.finished()
            || row
                .task
                .check_edit(&m.lists[m.index(row.task.calendar)])
                .is_err()
            || dates::date_text(&row.task.deadline) != link.expected
        {
            continue;
        }
        let Some(c) = calendars
            .iter()
            .find(|c| c.id == link.calendar && c.visible && c.has_events())
        else {
            continue;
        };
        let objects = cal::lookup(&store, std::slice::from_ref(c), cal::Lookup::Uid(&link.uid))?;
        let Some(start) = cal::linked_start(&objects, link, cfg, c) else {
            continue;
        };
        if start.as_second() == link.start {
            continue;
        }
        let Some(deadline) = by_event(start, link.timed, link.before) else {
            continue;
        };
        if let Some(begin) = row.task.start.as_ref().and_then(|d| boundary(d, false))
            && boundary(&deadline, true).is_none_or(|end| end <= begin)
        {
            continue;
        }
        let mut flow = row.workflow.clone();
        let due = Some(deadline);
        flow.meeting = Some(cal::MeetingDeadline {
            expected: dates::date_text(&due),
            start: start.as_second(),
            ..link.clone()
        });
        let mut edit = TaskEdit::default();
        if due != row.task.deadline {
            edit.deadline = Some(due);
        }
        actions.push(TaskAction::Edit(Box::new(row.clone()), edit, flow));
    }
    if actions.is_empty() {
        return Ok(None);
    }
    Ok(Some(cal::save_tasks(paths, cfg, &actions)?))
}

//! Calendar task sidebar and personal work reservations.
use crate::{
    App, Paths,
    calendar::{self as cal, Calendar, TaskChange, TaskEdit, TaskItem, WorkBlock},
    config::Config,
    send::block_on,
    store::Store,
    tasks::availability::{Period, boundary},
};
use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, Time},
};

pub fn undo(account: &crate::config::Account, paths: &Paths, id: &str) -> Result<String, String> {
    block_on(cal::undo_task_change(account, paths, id))
        .map(|_| "Task change undone".to_owned())
        .map_err(|e| format!("{e:#}"))
}

pub fn target<'a>(
    cfg: &Config,
    store: &Store,
    cals: &'a [Calendar],
    scope: Option<cal::TaskListId>,
) -> anyhow::Result<&'a Calendar> {
    let c = if let Some(id) = scope {
        let c = cals
            .iter()
            .find(|c| c.task_list_id() == id)
            .ok_or_else(|| anyhow::anyhow!("List unavailable. Choose another list."))?;
        anyhow::ensure!(
            c.can_create_task(),
            "Read only. Choose a writable list to add tasks."
        );
        c
    } else {
        cal::CollectionKind::Tasks.destination(cfg, cals)?
    };
    anyhow::ensure!(
        c.tasks_visible(store)?,
        "List hidden. Show it or choose another list."
    );
    Ok(c)
}

pub fn change(
    paths: &Paths,
    cfg: &Config,
    calendar: &Calendar,
    task: cal::Task,
    change: TaskChange,
) -> Result<String, String> {
    let result = match change {
        TaskChange::SetDone(true) => "Done:",
        TaskChange::SetDone(false) => "Reopened",
        TaskChange::Delete => "Deleted",
    };
    let title = task.summary.clone();
    if calendar.is_local() {
        let store = Store::open_reader(paths).map_err(|e| e.to_string())?;
        let workflow = cal::Workflow::read(&store, calendar, &task).map_err(|e| e.to_string())?;
        let item = TaskItem { task, workflow };
        cal::save_tasks(
            paths,
            cfg,
            &[cal::TaskAction::Change(Box::new(item), change)],
        )
        .map(drop)
    } else {
        let account = cfg
            .pim_account(&calendar.account)
            .map_err(|e| e.to_string())?;
        block_on(cal::change_task(&account, paths, calendar, &task, change))
    }
    .map(|_| format!("{result} {title}"))
    .map_err(|e| format!("{e:#}"))
}

pub fn work_items(store: &Store, cals: &[Calendar], objects: &[cal::Object]) -> Vec<TaskItem> {
    let lists: Vec<_> = cals
        .iter()
        .filter(|c| c.has_tasks() && c.tasks_visible(store).unwrap_or(false))
        .cloned()
        .collect();
    let items: Vec<_> = cal::tasks(&lists, objects)
        .into_iter()
        .filter(|t| !t.done && !t.cancelled)
        .filter_map(|task| {
            let c = lists.iter().find(|c| c.id == task.calendar)?;
            let workflow = cal::Workflow::read(store, c, &task).ok()?;
            Some(TaskItem { task, workflow })
        })
        .collect();
    items
}

pub(crate) fn overlaps((a, b): Period, (c, d): Period) -> bool {
    a < b && a < d && c < b && c < d
}

pub fn conflict(items: &[TaskItem], busy: &[Period], i: usize, span: Period) -> bool {
    busy.iter().any(|&other| overlaps(span, other))
        || items.iter().enumerate().any(|(j, r)| {
            i != j
                && r.work_block()
                    .and_then(WorkBlock::bounds)
                    .is_some_and(|p| overlaps(span, p))
        })
}

/// Reject a non-existent local time, a span crossing a clock change or a task boundary.
pub fn placement(
    row: &TaskItem,
    zone: cal::Tz,
    date: Date,
    minute: i64,
    now: Timestamp,
) -> Option<WorkBlock> {
    let at = |minutes| {
        cal::at_local(
            zone,
            date.to_datetime(Time::MIN) + SignedDuration::from_mins(minutes),
        )
    };
    let minutes = row
        .work_block()
        .map(|b| b.minutes)
        .or(row.workflow.estimate_minutes)
        .unwrap_or(30);
    if !(0..=1440 - i64::from(minutes)).contains(&minute) {
        return None;
    }
    let start = at(minute)?;
    let block = WorkBlock {
        start: start.instant.as_second(),
        minutes,
    };
    let span = block.bounds()?;
    if span.0 < now
        || at(minute + i64::from(minutes))?.instant != span.1
        || row
            .task
            .start
            .as_ref()
            .and_then(|d| boundary(d, false))
            .is_some_and(|at| span.0 < at)
        || row
            .task
            .deadline
            .as_ref()
            .and_then(|d| boundary(d, true))
            .is_some_and(|at| span.1 > at)
    {
        return None;
    }
    Some(block)
}

/// Run the write on a worker. Only request a provider sync after success.
pub struct Write {
    action: cal::TaskAction,
    message: &'static str,
}
impl Write {
    pub fn inbox(c: &Calendar, title: String) -> Self {
        let edit = TaskEdit {
            title: Some(title),
            ..Default::default()
        };
        let flow = cal::Workflow {
            inbox: true,
            ..Default::default()
        };
        Self {
            action: cal::TaskAction::Create(c.task_list_id(), edit, flow),
            message: "Added to task Inbox",
        }
    }
    pub fn reserve(c: &Calendar, row: TaskItem, block: WorkBlock, conflict: bool) -> Self {
        let mut flow = row.workflow.clone();
        let mut edit = TaskEdit::default();
        flow.work_block = Some(block);
        crate::tasks::inline::set_plan(c.task_capabilities().is_some_and(|caps| caps.planned), &mut edit, &mut flow, block.day());
        if row.planned() == block.day() {
            edit.planned = None;
        }
        Self {
            action: cal::TaskAction::Edit(Box::new(row), edit, flow),
            message: if conflict {
                "Work time overlaps another commitment."
            } else {
                "Work time reserved in Thurn."
            },
        }
    }
    /// Use the committed provider operations, even if the calendar closed during the write.
    pub fn prepare(self, app: &App) -> impl FnOnce() -> Result<String, String> + Send + 'static {
        let (paths, cfg, weak) = (app.paths.clone(), app.cfg(), app.weak.clone());
        let (tx, rx) = async_channel::bounded::<Vec<(String, String)>>(1);
        crate::runtime::spawn(async move {
            if let Ok(operations) = rx.recv().await
                && let Some(app) = weak.upgrade()
            {
                for (account, _) in operations {
                    app.calendar_sync.request_for(account);
                }
            }
        });
        move || {
            let receipt =
                cal::save_tasks(&paths, &cfg, &[self.action]).map_err(|e| format!("{e:#}"))?;
            if !receipt.operations.is_empty() {
                let _ = tx.try_send(receipt.operations);
            }
            Ok(self.message.to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conflicts_require_a_nonempty_intersection() {
        let at = |n| Timestamp::from_second(n).unwrap();
        let span = (at(10), at(20));
        assert!(!conflict(
            &[],
            &[(at(0), at(10)), (at(20), at(25)), (at(12), at(12))],
            0,
            span
        ));
        assert!(conflict(&[], &[(at(19), at(21))], 0, span));
    }

    #[test]
    fn calendar_capture_and_completion_share_the_task_inbox() -> anyhow::Result<()> {
        let s = crate::headless::Session::new(0)?;
        crate::store::local_pim::create_calendar(&s.app.paths, "Work", "")?;
        let cfg = s.app.cfg();
        let lists = cal::calendars(&s.db)?;
        let c = target(&cfg, &s.db, &lists, Some(lists[0].task_list_id()))?;
        let save = Write::inbox(c, "Report".into()).prepare(&s.app);
        save().map_err(anyhow::Error::msg)?;
        let model = crate::tasks::Model::load(&s.db, &cfg)?;
        let row = &model.items[0];
        assert!(row.workflow.inbox);
        let day = jiff::civil::Date::constant(2030, 1, 10);
        let now = "2030-01-01T00:00:00Z".parse()?;
        assert!(placement(row, cal::Tz::LOCAL, day, 1439, now).is_none());
        let block = placement(row, cal::Tz::LOCAL, day, 600, now).unwrap();
        let save = Write::reserve(c, row.clone(), block, false).prepare(&s.app);
        save().map_err(anyhow::Error::msg)?;
        let model = crate::tasks::Model::load(&s.db, &cfg)?;
        assert_eq!(model.items[0].work_block(), Some(block));
        change(
            &s.app.paths,
            &cfg,
            c,
            model.items[0].task.clone(),
            TaskChange::SetDone(true),
        )
        .map_err(anyhow::Error::msg)?;
        assert!(crate::tasks::Model::load(&s.db, &cfg)?.items[0].finished());
        Ok(())
    }
}

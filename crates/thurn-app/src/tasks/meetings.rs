//! Opt-in deadline tracking. Keep event identity private and change only the
//! deadline the user originally linked. A concurrent task edit wins.
use super::{
    Model, TaskAction, TaskEdit,
    availability::{boundary, by_event},
    cal, dates,
};
use crate::{App, config::Config, jobs, runtime, store::Store};
use anyhow::Result;

impl App {
    pub fn checking_linked_deadlines(&self) -> bool {
        self.checking_deadlines.get()
    }

    /// Coalesce overlapping notifications without losing an edit during a check.
    pub fn check_linked_deadlines(&self) {
        if self.checking_deadlines.replace(true) {
            self.deadlines_again.set(true);
            return;
        }
        let (paths, cfg, weak) = (self.paths.clone(), self.cfg(), self.weak.clone());
        runtime::spawn(async move {
            let result = jobs::work("task-meetings", move || update(&paths, &cfg)).await;
            let Some(app) = weak.upgrade() else { return };
            app.checking_deadlines.set(false);
            let again = app.deadlines_again.take();
            match result {
                Ok(Ok(Some(receipt))) => {
                    for (account, _) in receipt.operations {
                        app.calendar_sync.request_for(account);
                    }
                    app.refresh_reminders();
                    app.ui(|ui| ui.linked_deadlines_changed());
                }
                Ok(Ok(None)) => {}
                _ => app.set_status(
                    "Could not update linked deadlines. Refresh Tasks to retry.",
                    true,
                ),
            }
            if again && !app.checking_linked_deadlines() {
                app.check_linked_deadlines();
            }
        });
    }
}

/// Apply local calendar changes, even in a client without a Tasks window.
pub fn update(paths: &thurn_base::Paths, cfg: &Config) -> Result<Option<cal::TaskReceipt>> {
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

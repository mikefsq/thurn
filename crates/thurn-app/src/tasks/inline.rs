//! Edits from the outline and recurrence controls in either desktop client.
use super::*;
use std::rc::Rc;

/// Retain the same task revisions even if sync refreshes the view during a pick.
pub struct DatePicker {
    pub title: String,
    pub initial: Option<TaskDate>,
    pub timed: bool,
    planned: bool,
    ids: Vec<usize>,
    model: Rc<Model>,
}
impl Model {
    pub fn date_picker(self: &Rc<Self>, ids: Vec<usize>, planned: bool) -> Result<DatePicker> {
        let m = self;
        let name = if planned { "Planned" } else { "Deadline" };
        self.check_field(&ids, name)?;
        let caps = |m: &Model, i: usize| {
            m.lists[m.index(m.items[i].task.calendar)]
                .task_capabilities()
                .unwrap()
        };
        let value = |i: usize| {
            if planned {
                m.items[i].planned().map(TaskDate::Day)
            } else {
                m.items[i].task.deadline.clone()
            }
        };
        let mut initial = value(ids[0]);
        let mut title = name.to_owned();
        if ids.len() > 1 {
            title += &format!(" · {} tasks", ids.len());
            if ids.iter().any(|&i| value(i) != initial) {
                title += " · mixed";
                initial = None;
            }
        }
        let timed = !planned && ids.iter().all(|&i| caps(m, i).timed);
        if planned && ids.iter().any(|&i| !caps(m, i).planned) {
            title += if ids.iter().all(|&i| !caps(m, i).planned) {
                " · saved in Thurn"
            } else {
                " · some plans saved in Thurn"
            };
        }
        if !planned && !timed {
            title += " · dates only";
        }

        Ok(DatePicker {
            title,
            initial,
            timed,
            planned,
            ids,
            model: self.clone(),
        })
    }
}
impl DatePicker {
    pub fn actions(&self, date: Option<TaskDate>) -> Vec<TaskAction> {
        let (m, ids, planned, timed) = (&self.model, &self.ids, self.planned, self.timed);
        let mut actions = vec![];
        for &i in ids {
            let row = &m.items[i];
            let mut flow = row.workflow.clone();
            let mut edit = TaskEdit::default();
            if planned {
                let day = match date {
                    Some(TaskDate::Day(d)) => Some(d),
                    _ => None,
                };
                if row.planned() == day {
                    continue;
                }
                set_plan(
                    m.lists[m.index(row.task.calendar)]
                        .task_capabilities()
                        .unwrap()
                        .planned,
                    &mut edit,
                    &mut flow,
                    day,
                );
            } else {
                let new = match &date {
                    Some(TaskDate::Day(day)) if ids.len() > 1 && !timed => {
                        Some(planner::deadline_on(&row.task.deadline, *day))
                    }
                    _ => date.clone(),
                };
                if new == row.task.deadline {
                    continue;
                }
                edit.deadline = Some(new);
            }
            actions.push(TaskAction::Edit(Box::new(row.clone()), edit, flow));
        }

        actions
    }
}

pub(crate) fn set_plan(
    provider: bool,
    edit: &mut TaskEdit,
    flow: &mut cal::Workflow,
    day: Option<Date>,
) {
    if provider {
        edit.planned = Some(day);
        flow.planned = None;
    } else {
        flow.planned = day.map(|v| v.to_string());
    }
}

pub fn toggle_flag(row: &TaskItem) -> TaskAction {
    let mut flow = row.workflow.clone();
    flow.flagged = !flow.flagged;
    TaskAction::Edit(Box::new(row.clone()), TaskEdit::default(), flow)
}
pub fn toggle_pause(row: &TaskItem) -> TaskAction {
    let mut flow = row.workflow.clone();
    flow.paused = !flow.paused;
    TaskAction::Edit(Box::new(row.clone()), TaskEdit::default(), flow)
}

pub fn series(row: &TaskItem, rule: &str) -> TaskAction {
    let edit = TaskEdit {
        repeat: Some(rule.to_ascii_lowercase()),
        ..Default::default()
    };
    TaskAction::Edit(Box::new(row.clone()), edit, row.workflow.clone())
}

pub fn repeat(row: TaskItem, skip: bool) -> TaskAction {
    if skip {
        return TaskAction::Skip(Box::new(row));
    }
    let flow = cal::Workflow {
        repeat_days: 0,
        from_completion: false,
        skip_missed: false,
        ..row.workflow.clone()
    };
    TaskAction::Edit(Box::new(row), TaskEdit::default(), flow)
}

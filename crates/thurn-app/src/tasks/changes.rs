//! Task actions common to the outline, inspector and planner.
use super::*;

impl Model {
    /// Deleting a parent alone promotes its surviving children before the delete.
    pub fn delete_actions(&self, ids: Vec<usize>, tree: bool) -> (usize, Vec<TaskAction>) {
        let remove = if tree { self.branch(&ids) } else { ids };
        let set: HashSet<_> = remove.iter().copied().collect();
        let mut actions = Vec::new();
        if !tree {
            for (i, ctx) in self.context.iter().enumerate() {
                if set.contains(&i) || !ctx.parent.is_some_and(|p| set.contains(&p)) {
                    continue;
                }
                let mut parent = ctx.parent;
                while let Some(p) = parent.filter(|p| set.contains(p)) {
                    parent = self.context[p].parent;
                }
                let row = &self.items[i];
                let edit = TaskEdit {
                    parent: Some(parent.map(|p| self.items[p].task.binding.clone())),
                    ..Default::default()
                };
                actions.push(TaskAction::Edit(
                    Box::new(row.clone()),
                    edit,
                    row.workflow.clone(),
                ));
            }
        }
        actions.extend(
            remove
                .iter()
                .rev()
                .map(|&i| TaskAction::Change(Box::new(self.items[i].clone()), TaskChange::Delete)),
        );
        (remove.len(), actions)
    }

    pub fn move_list_actions(&self, ids: &[usize], list: cal::TaskListId) -> Vec<TaskAction> {
        self.roots(ids)
            .into_iter()
            .map(|i| TaskAction::Move(Box::new(self.items[i].clone()), list))
            .collect()
    }

    pub fn schedule_actions(
        &self,
        ids: &[usize],
        day: Date,
        deadline: bool,
    ) -> Result<Vec<TaskAction>> {
        let mut actions = Vec::new();
        for &i in ids {
            let r = &self.items[i];
            let list = &self.lists[self.index(r.task.calendar)];
            r.task.check_edit(list)?;
            let mut flow = r.workflow.clone();
            let mut edit = TaskEdit::default();
            if deadline {
                edit.deadline = Some(Some(planner::deadline_on(&r.task.deadline, day)));
            } else {
                inline::set_plan(
                    list.task_capabilities().is_some_and(|c| c.planned),
                    &mut edit,
                    &mut flow,
                    Some(day),
                );
            }
            actions.push(TaskAction::Edit(Box::new(r.clone()), edit, flow));
        }
        Ok(actions)
    }

    pub fn check_field(&self, ids: &[usize], field: &str) -> Result<()> {
        ensure!(!ids.is_empty(), "Select at least one task.");
        for &i in ids {
            let t = &self.items[i].task;
            let index = self.index(t.calendar);
            let list = &self.lists[index];
            t.check_edit(list)
                .map_err(|err| anyhow::anyhow!("{field} · {} · {err}", self.labels[index]))?;
            ensure!(
                list.task_capabilities().is_some_and(|cap| match field {
                    "Tags" => cap.categories,
                    "Project" => cap.hierarchy,
                    _ => true,
                }),
                "{field} unavailable in {}. Select tasks from supported lists.",
                self.labels[index]
            );
        }
        Ok(())
    }

    pub fn adjust_actions(&self, ids: &[usize], kind: &str) -> Vec<TaskAction> {
        ids.iter()
            .filter_map(|&i| {
                let row = &self.items[i];
                let mut w = row.workflow.clone();
                match kind {
                    "inbox" => w.inbox = true,
                    "flag" => w.flagged = true,
                    "unflag" => w.flagged = false,
                    "organize" => w.inbox = false,
                    _ => return None,
                }
                (w != row.workflow)
                    .then(|| TaskAction::Edit(Box::new(row.clone()), TaskEdit::default(), w))
            })
            .collect()
    }
}

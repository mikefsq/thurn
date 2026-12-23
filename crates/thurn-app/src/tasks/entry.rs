use super::*;

impl Model {
    pub fn insert_actions(&self, anchor: usize, child: bool, input: &str) -> Result<Vec<TaskAction>> {
        let titles: Vec<_> = input.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
        ensure!(!titles.is_empty(), "Enter a task title.");
        let r = &self.items[anchor];
        let list = &self.lists[self.index(r.task.calendar)];
        let caps = list.task_capabilities().context("Task list unavailable")?;
        ensure!(list.can_create_task(), "This list is read only.");
        let parent = if child {
            Some(anchor)
        } else {
            self.context[anchor].parent
        };
        ensure!(parent.is_none() || caps.hierarchy, "This list cannot accept subtasks.");
        let siblings = self.siblings(anchor, parent);
        let pos = if child {
            siblings.len()
        } else {
            siblings.iter().position(|&i| i == anchor).context("Task moved")? + 1
        };
        let google = list.details.service == cal::Service::GoogleTasks;
        let mut actions = vec![];
        let count = titles.len() as i64;
        let mut first = None;
        if caps.order && !google {
            // Use the gap when possible. Only assign positions to unordered
            // siblings up to the insertion, leaving the rest untouched.
            let order = |i: usize| self.items[i].task.order;
            let before = pos.checked_sub(1).map_or(Some(0), |n| order(siblings[n]));
            let after = siblings.get(pos).and_then(|&i| order(i)).unwrap_or(i64::MAX);
            if let Some(n) = before.filter(|n| n.checked_add(count).is_some_and(|last| last < after)) {
                first = Some(n + 1);
            } else {
                first = Some((pos as i64 + 1) * 1024);
                for (n, &i) in siblings.iter().enumerate() {
                    let row = &self.items[i];
                    if n >= pos && row.task.order.is_none() {
                        break;
                    }
                    let value = (n as i64 + 1 + if n >= pos { count } else { 0 }) * 1024;
                    if row.task.order != Some(value) {
                        row.task.check_edit(list)?;
                        actions.push(TaskAction::Edit(
                            Box::new(row.clone()),
                            TaskEdit {
                                order: Some(value),
                                ..Default::default()
                            },
                            row.workflow.clone(),
                        ));
                    }
                }
            }
        }
        for (n, title) in titles.into_iter().enumerate() {
            let edit = TaskEdit {
                title: Some(title.into()),
                parent: parent.map(|j| Some(self.items[j].task.binding.clone())),
                order: if google {
                    Some(pos as i64)
                } else {
                    first.map(|f| f + n as i64)
                },
                ..Default::default()
            };
            actions.push(TaskAction::Create(list.task_list_id(), edit, cal::Workflow::default()));
        }
        // The Google API inserts immediately after a given predecessor.
        if google {
            actions.reverse();
        }
        Ok(actions)
    }
}

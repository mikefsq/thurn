use super::*;

pub fn move_target(from: &Calendar, to: &Calendar) -> bool {
    to.account == from.account && to.can_create_task() && to.details.service == from.details.service && to.id != from.id
}

#[derive(Clone, Copy, PartialEq)]
pub enum Zone {
    Before,
    Inside,
    After,
}

impl Model {
    pub fn roots(&self, ids: &[usize]) -> Vec<usize> {
        let mut end = 0;
        ids.iter()
            .copied()
            .filter(|&i| {
                if i < end {
                    return false;
                }
                end = self.context[i].end;
                true
            })
            .collect()
    }
    pub fn siblings(&self, i: usize, parent: Option<usize>) -> Vec<usize> {
        (0..self.items.len())
            .filter(|&j| self.context[j].parent == parent && self.items[j].task.calendar == self.items[i].task.calendar)
            .collect()
    }
    pub fn check_branches(&self, roots: &[usize], j: usize, zone: Zone) -> Result<()> {
        let dest = &self.items[j].task;
        let list = &self.lists[self.index(dest.calendar)];
        dest.check_edit(list)?;
        let caps = list.task_capabilities().context("Task list unavailable")?;
        ensure!(
            !self.context[j].unresolved,
            "Resolve this parent before moving tasks here."
        );
        ensure!(
            zone == Zone::Inside || caps.order,
            "This list does not support sibling order."
        );
        let parent = if zone == Zone::Inside {
            Some(j)
        } else {
            self.context[j].parent
        };
        for &i in roots {
            let task = &self.items[i].task;
            ensure!(
                task.calendar == dest.calendar,
                "Choose a branch in the same list or move to a list first."
            );
            task.check_edit(list)?;
            ensure!(
                !self.context[i].unresolved,
                "Resolve the missing parent in Details first."
            );
            ensure!(
                !(i..self.context[i].end).contains(&j),
                "Cannot move a branch onto itself or its descendants."
            );
            ensure!(
                caps.hierarchy || self.context[i].parent == parent,
                "This list does not support subtasks."
            );
        }
        Ok(())
    }

    pub fn move_actions(&self, roots: &[usize], j: usize, zone: Zone) -> Result<Vec<TaskAction>> {
        self.check_branches(roots, j, zone)?;
        let parent = if zone == Zone::Inside {
            Some(j)
        } else {
            self.context[j].parent
        };
        let list = &self.lists[self.index(self.items[j].task.calendar)];
        let change = |i: usize, order: Option<i64>| {
            let r = &self.items[i];
            let new_parent =
                (self.context[i].parent != parent).then(|| parent.map(|p| self.items[p].task.binding.clone()));
            let mut flow = r.workflow.clone();
            if parent.is_some() && new_parent.is_some() {
                flow.inbox = false;
            }
            TaskAction::Edit(
                Box::new(r.clone()),
                TaskEdit {
                    parent: new_parent,
                    order,
                    ..Default::default()
                },
                flow,
            )
        };
        if zone == Zone::Inside && !list.task_capabilities().is_some_and(|cap| cap.order) {
            return Ok(roots
                .iter()
                .filter(|&&i| self.context[i].parent != parent)
                .map(|&i| change(i, None))
                .collect());
        }
        let mut siblings = self.siblings(j, parent);
        let old = siblings.clone();
        siblings.retain(|i| roots.binary_search(i).is_err());
        let at = if zone == Zone::Inside {
            siblings.len()
        } else {
            siblings.iter().position(|&k| k == j).context("Destination changed")? + usize::from(zone == Zone::After)
        };
        siblings.splice(at..at, roots.iter().copied());
        if siblings == old {
            return Ok(vec![]);
        }
        if list.details.service == cal::Service::GoogleTasks {
            // Google specifies a preceding sibling, resolved from the current
            // list at each write. Insert in reverse after the same anchor.
            let original = old;
            return Ok(roots
                .iter()
                .rev()
                .map(|&i| {
                    let position = if at == 0 {
                        0
                    } else {
                        original
                            .iter()
                            .filter(|&&k| k != i)
                            .position(|&k| k == siblings[at - 1])
                            .unwrap()
                            + 1
                    };
                    change(i, Some(position as i64))
                })
                .collect());
        }
        let mut actions = vec![];
        for (n, i) in siblings.into_iter().enumerate() {
            let order = Some((n as i64 + 1) * 1024);
            if self.items[i].task.order != order || self.context[i].parent != parent {
                self.items[i].task.check_edit(list)?;
                actions.push(change(i, order));
            }
        }
        Ok(actions)
    }
}

impl Model {
    /// These tasks and everything under them, each once.
    pub fn branch(&self, ids: &[usize]) -> Vec<usize> {
        let mut out = Vec::new();
        for &i in ids {
            if out.last().is_none_or(|n| *n < i) {
                out.extend(i..self.context[i].end);
            }
        }
        out
    }
    pub fn completion_actions(&self, indices: &[usize], done: bool) -> Vec<TaskAction> {
        indices
            .iter()
            .rev()
            .filter(|&&i| self.items[i].task.done != done && !self.items[i].task.cancelled)
            .map(|&i| TaskAction::Change(Box::new(self.items[i].clone()), TaskChange::SetDone(done)))
            .collect()
    }
}

//! Shared destination checks and operations for drag, keyboard and menu moves.
//! Clients translate pointer coordinates and visible rows to zones and task indices.
use super::*;
use moving::Zone;

pub enum Action {
    Branches(usize, Vec<usize>),
    List(usize, Vec<usize>),
    OrderTag(usize),
    Tag(String),
    Adjust(&'static str),
    Complete,
    Date(Date, bool),
    Review,
}

pub fn day(count: usize, date: Date, deadline: bool) -> (String, Action) {
    let verb = if deadline { "Set deadline" } else { "Plan" };
    (
        format!("{verb} {} · {count}", date.strftime("%a %b %-d")),
        Action::Date(date, deadline),
    )
}
impl Model {
    pub fn arrange(
        &self,
        ids: &[usize],
        direction: &str,
    ) -> Result<(Vec<TaskAction>, usize, Zone)> {
        let m = self;
        let roots = m.roots(ids);
        let Some(&i) = roots.first() else {
            anyhow::bail!("Select a task.")
        };
        let parent = m.context[i].parent;
        let siblings = m.siblings(i, parent);
        let pos = siblings.iter().position(|&j| i == j).unwrap();
        if !siblings[pos..].starts_with(&roots) {
            anyhow::bail!("Select adjacent siblings to move together.");
        }
        let (j, zone) = match direction {
            "in" if pos > 0 => (siblings[pos - 1], Zone::Inside),
            "out" if let Some(p) = parent => (p, Zone::After),
            "up" if pos > 0 => (siblings[pos - 1], Zone::Before),
            "down" if pos + roots.len() < siblings.len() => {
                (siblings[pos + roots.len()], Zone::After)
            }
            _ => anyhow::bail!("Cannot move farther in this direction."),
        };
        // Some lists nest but know no sibling order.
        let nests_only = m.lists[m.index(m.items[i].task.calendar)]
            .task_capabilities()
            .is_some_and(|c| c.hierarchy && !c.order);
        if direction == "out" && nests_only {
            m.check_branches(&roots, j, Zone::Inside)?;
            let new_parent = m.context[j].parent.map(|p| m.items[p].task.binding.clone());
            let actions = roots
                .iter()
                .map(|&k| {
                    let item = &m.items[k];
                    let edit = TaskEdit {
                        parent: Some(new_parent.clone()),
                        ..Default::default()
                    };
                    TaskAction::Edit(Box::new(item.clone()), edit, item.workflow.clone())
                })
                .collect();
            return Ok((actions, j, zone));
        }

        Ok((m.move_actions(&roots, j, zone)?, j, zone))
    }
    pub fn check_drag(&self, ids: &[usize]) -> Result<()> {
        ensure!(!ids.is_empty(), "Select tasks to move.");
        for &i in ids {
            let t = &self.items[i].task;
            t.check_edit(&self.lists[self.index(t.calendar)])?;
        }
        Ok(())
    }
    pub fn row_drop(
        &self,
        ids: &[usize],
        j: usize,
        zone: Zone,
        view: &str,
    ) -> Result<(String, Action, usize)> {
        let m = self;
        let roots = m.roots(ids);
        let n = roots.len();
        m.check_branches(&roots, j, zone)?;
        let row = &m.items[j];
        let base = m.project(view).map_or(0, |p| m.items[p].task.depth);
        let depth = row.task.depth.saturating_sub(base);
        let verb = match zone {
            Zone::Before => "Before",
            Zone::After => "After",
            Zone::Inside => "Inside",
        };
        let parent = if zone == Zone::Inside {
            Some(j)
        } else {
            m.context[j].parent
        };
        let inherited = parent.map(|p| m.context[p].dates).unwrap_or_default();
        let mut message = format!(
            "{verb} {} · level {} · {n} selected",
            row.task.summary,
            depth + 1 + usize::from(zone == Zone::Inside)
        );
        for &i in roots.iter().filter(|&&i| m.context[i].parent != parent) {
            let old = m.context[i].dates;
            let new = inherited.for_child(&m.items, i);
            if new == old {
                continue;
            }
            if n > 1 {
                message += " · inherited dates change";
                break;
            }
            let day = |d: Option<Date>| d.map_or("none".into(), |d| d.to_string());
            if old.plan != new.plan {
                message += &format!(" · plan {}", day(new.planned()));
            }
            if old.deadline != new.deadline {
                message += &format!(" · due {}", day(new.due().map(|d| d.date())));
            }
        }

        Ok((message, Action::Branches(j, roots), depth))
    }

    pub fn scope_drop(&self, ids: &[usize], view: &str, today: Date) -> Result<(String, Action)> {
        let m = self;
        let roots = m.roots(ids);
        let n = roots.len();
        Ok(match view {
            "Today" => day(ids.len(), today, false),
            "Flagged" => ("Flag selected tasks".into(), Action::Adjust("flag")),
            "Inbox" => ("Return to Inbox".into(), Action::Adjust("inbox")),
            "Completed" => {
                ensure!(
                    ids.iter().all(|&i| !m.items[i].finished()),
                    "Choose open tasks to complete."
                );
                ("Complete selected tasks".into(), Action::Complete)
            }
            "Review" => {
                ensure!(
                    ids.iter()
                        .all(|&i| m.items[i].workflow.project && !m.items[i].finished()),
                    "Choose open projects to review."
                );
                ("Review today".into(), Action::Review)
            }
            _ if let Some(tag) = view.strip_prefix("tag:") => {
                m.check_field(ids, "Tags")?;
                (format!("Add tag · {tag}"), Action::Tag(tag.into()))
            }
            _ if let Some(j) = m.project(view) => {
                m.check_branches(&roots, j, Zone::Inside)?;
                let mut path: Vec<_> = std::iter::successors(Some(j), |&i| m.context[i].parent)
                    .map(|i| m.items[i].task.summary.as_str())
                    .collect();
                path.reverse();
                let list = &m.labels[m.index(m.items[j].task.calendar)];
                (
                    format!("Inside {} · {list} · {n} selected", path.join(" / ")),
                    Action::Branches(j, roots),
                )
            }
            _ => {
                let j = m
                    .lists
                    .iter()
                    .position(|c| c.task_list_id().id.to_string() == view)
                    .context("Choose a task list or project.")?;
                m.check_list_move(&roots, j)?;
                (
                    format!("Move to {} · {n} selected", m.labels[j]),
                    Action::List(j, roots),
                )
            }
        })
    }
    fn check_list_move(&self, roots: &[usize], j: usize) -> Result<()> {
        let m = self;
        let dest = &m.lists[j];
        ensure!(dest.can_create_task(), "Destination list is read only.");
        for &i in roots {
            let r = &m.items[i].task;
            let c = &m.lists[m.index(r.calendar)];
            ensure!(
                moving::move_target(c, dest),
                "Choose another list on the same account."
            );
            ensure!(
                c.details.service != cal::Service::GraphTasks,
                "Move this task in Microsoft To Do."
            );
            ensure!(
                c.is_local() || r.parent.is_none(),
                "Detach the subtask before moving it to another list."
            );
            ensure!(
                c.details.service != cal::Service::GoogleTasks || m.context[i].end == i + 1,
                "Move Google subtasks separately first."
            );
            for child in &m.items[i..m.context[i].end] {
                child.task.check_change(c, TaskChange::Delete)?;
            }
        }

        Ok(())
    }
    pub fn move_targets(&self, ids: &[usize]) -> Vec<(String, cal::TaskListId)> {
        let roots = self.roots(ids);
        if roots.is_empty() {
            return vec![];
        }
        self.lists
            .iter()
            .enumerate()
            .filter(|(j, _)| self.check_list_move(&roots, *j).is_ok())
            .map(|(j, c)| (self.labels[j].clone(), c.task_list_id()))
            .collect()
    }
    pub fn review_today_actions(&self, ids: &[usize], today: Date) -> Vec<TaskAction> {
        ids.iter()
            .map(|&i| review::reschedule(&self.items[i], Some(TaskDate::Day(today))))
            .collect()
    }
    pub fn add_tag_actions(&self, ids: &[usize], tag: &str) -> Result<Vec<TaskAction>> {
        self.check_field(ids, "Tags")?;
        let m = self;
        let mut actions = Vec::new();
        for &i in ids {
            let r = &m.items[i];
            if organize::has(r, tag) {
                continue;
            }
            let mut tags = r.task.categories.clone();
            tags.push(tag.into());
            actions.push(TaskAction::Edit(
                Box::new(r.clone()),
                TaskEdit {
                    categories: Some(tags),
                    ..Default::default()
                },
                r.workflow.clone(),
            ));
        }

        Ok(actions)
    }
}

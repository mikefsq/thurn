//! The wire relationship uses a UID within one collection. A malformed
//! tree remains readable, but no write may introduce a cycle or guess a parent.
use super::*;
use std::collections::{HashMap, HashSet};

#[derive(Default, Clone, Debug, PartialEq)]
pub struct TaskEdit {
    pub title: Option<String>,
    pub repeat: Option<String>,
    pub notes: Option<String>,
    pub categories: Option<Vec<String>>,
    pub reminder: Option<Option<Timestamp>>,
    pub priority: Option<u8>,
    pub start: Option<Option<TaskDate>>,
    pub deadline: Option<Option<TaskDate>>,
    pub planned: Option<Option<Date>>,
    /// None leaves the relationship alone, Some(None) makes this a root.
    pub parent: Option<Option<TaskBinding>>,
    pub order: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
pub struct TaskCapabilities {
    pub hierarchy: bool,
    pub order: bool,
    pub priority: bool,
    pub start: bool,
    pub timed: bool,
    pub planned: bool,
    pub categories: bool,
    pub reminder: bool,
}

impl Calendar {
    pub fn task_capabilities(&self) -> Option<TaskCapabilities> {
        let provider = self.task_provider()?;
        let local = provider == TaskProvider::Local;
        let portable = matches!(provider, TaskProvider::Local | TaskProvider::CalDav);
        let google = self.details.service == Service::GoogleTasks;
        let graph = self.details.service == Service::GraphTasks;
        let jmap = self.details.service == Service::JmapTasks;
        Some(TaskCapabilities {
            categories: portable || graph,
            reminder: portable || graph,
            hierarchy: portable || google || jmap || (graph && self.details.task_extensions),
            order: portable || google || (graph && self.details.task_extensions),
            priority: portable || jmap,
            start: portable || graph || jmap,
            timed: portable || graph || jmap,
            planned: local || google,
        })
    }
}

fn is_parent(p: &Prop) -> bool {
    p.name.eq_ignore_ascii_case("RELATED-TO") && p.param("RELTYPE").is_none_or(|v| v.eq_ignore_ascii_case("PARENT"))
}

pub(super) fn parent(t: &Component) -> Option<String> {
    let mut parents = t.props.iter().filter(|p| is_parent(p));
    let key = parents.next()?.text();
    (!key.trim().is_empty() && parents.next().is_none()).then_some(key)
}

pub(super) fn invalid_parent(t: &Component, graph: bool) -> Option<&'static str> {
    let mut parents = t.props.iter().filter(|p| is_parent(p));
    let Some(first) = parents.next() else {
        // Graph keeps the stable key even when the parent is not in this snapshot.
        return (graph && !t.text("X-THURN-GRAPH-PARENT").is_empty()).then_some("Missing parent");
    };
    if parents.next().is_some() {
        Some("Multiple parents")
    } else {
        first.text().trim().is_empty().then_some("Empty parent ID")
    }
}

pub(super) fn outline(rows: &mut Vec<Task>) {
    let mut ids = HashMap::new();
    let mut stable = HashSet::new();
    let mut duplicates = HashSet::new();
    for (i, t) in rows.iter().enumerate() {
        let key = (t.binding.list, t.binding.uid.clone());
        let index = (t.blocked != Some(AMBIGUOUS)).then_some(i);
        ids.entry(key).and_modify(|v| *v = None).or_insert(index);
        if !stable.insert(t.binding.id) {
            duplicates.insert(t.binding.id);
        }
    }
    for t in rows.iter().filter(|t| duplicates.contains(&t.binding.id)) {
        ids.insert((t.binding.list, t.binding.uid.clone()), None);
    }
    // Break only the display edges. Never rewrite a resource on receipt:
    // the missing parent may be on the next page of a sync.
    let mut links = vec![None; rows.len()];
    for (i, t) in rows.iter_mut().enumerate() {
        if duplicates.contains(&t.binding.id) || t.blocked == Some(AMBIGUOUS) {
            t.blocked = Some(AMBIGUOUS);
            t.hierarchy_issue = Some("Missing or duplicate task ID");
        } else if let Some(uid) = &t.parent {
            match ids.get(&(t.binding.list, uid.clone())) {
                None => t.hierarchy_issue = Some("Missing parent"),
                Some(None) => t.hierarchy_issue = Some("Ambiguous parent ID"),
                Some(Some(p)) if *p == i => t.hierarchy_issue = Some("Task is its own parent"),
                Some(Some(p)) => links[i] = Some(*p),
            }
        }
    }
    // Each node has at most one outgoing edge. Find every member of each
    // cycle in linear time, without detaching ordinary children of the cycle.
    let mut visited = vec![None; rows.len()];
    for start in 0..rows.len() {
        let mut next = Some(start);
        while let Some(i) = next {
            if let Some(origin) = visited[i] {
                if origin == start {
                    let mut cursor = i;
                    while let Some(k) = links[cursor].take() {
                        rows[cursor].hierarchy_issue = Some("Parent cycle");
                        cursor = k;
                    }
                }
                break;
            }
            visited[i] = Some(start);
            next = links[i];
        }
    }
    let mut children = vec![Vec::new(); rows.len()];
    let mut roots = Vec::new();
    for (i, link) in links.into_iter().enumerate() {
        if let Some(p) = link {
            children[p].push(i);
        } else {
            roots.push(i);
        }
    }
    for group in children.iter_mut().chain(std::iter::once(&mut roots)) {
        // Keep unrelated lists in the existing deadline order. Within each
        // list, use the complete provider position, including leading zeros.
        // Equal positions must sort alike even when local account IDs differ.
        let mut ordered: HashMap<_, Vec<usize>> = HashMap::new();
        for &i in group.iter() {
            ordered.entry(rows[i].binding.list).or_default().push(i);
        }
        for indices in ordered.values_mut() {
            if indices
                .iter()
                .any(|&i| rows[i].order.is_some() || !rows[i].position.is_empty())
            {
                indices.sort_by_key(|&i| {
                    (
                        rows[i].order.unwrap_or(i64::MAX),
                        &rows[i].position,
                        &rows[i].binding.uid,
                    )
                });
            }
            indices.reverse();
        }
        for i in group {
            *i = ordered.get_mut(&rows[*i].binding.list).unwrap().pop().unwrap();
        }
    }
    // Iterative so deeply nested lists cannot overflow the stack.
    let mut taken: Vec<_> = rows.drain(..).map(Some).collect();
    for root in roots {
        let mut stack = vec![(root, 0)];
        while let Some((i, depth)) = stack.pop() {
            if let Some(mut row) = taken[i].take() {
                row.depth = depth;
                rows.push(row);
                stack.extend(children[i].iter().rev().map(|&child| (child, depth + 1)));
            }
        }
    }
}

pub(super) fn date(t: &mut Component, name: &str, value: &Option<TaskDate>) -> Result<()> {
    match value {
        None => t.remove(name),
        Some(TaskDate::Day(d)) => t.set_raw(name, &[("VALUE", "DATE")], &d.strftime("%Y%m%d").to_string()),
        Some(TaskDate::Time { local, zone }) => {
            let mut value = local.strftime("%Y%m%dT%H%M%S").to_string();
            let params = match zone.as_deref() {
                Some("UTC") => {
                    value.push('Z');
                    vec![]
                }
                Some(name) => {
                    jiff::tz::TimeZone::get(name)?;
                    vec![("TZID", name)]
                }
                None => vec![],
            };
            t.set_raw(name, &params, &value);
        }
    }
    Ok(())
}

fn text(t: &mut Component, key: &str, value: &str) -> Result<()> {
    ensure!(t.all(key).count() <= 1, "Cannot replace multiple {key} fields");
    if !value.is_empty()
        && let Some(p) = t.props.iter_mut().find(|p| p.name == key)
    {
        p.value = thurn_dav::vcard::escape(value);
    } else {
        t.set_text(key, value);
    }
    Ok(())
}

impl TaskEdit {
    pub(super) fn apply(&self, store: &Store, c: &Calendar, t: &mut Component) -> Result<()> {
        let cap = c.task_capabilities().context("Not a task list")?;
        if let Some(title) = &self.title {
            ensure!(!title.trim().is_empty(), "Enter a task title");
            text(t, "SUMMARY", title.trim())?;
        }
        if let Some(notes) = &self.notes {
            text(t, "DESCRIPTION", notes)?;
        }
        if let Some(items) = &self.categories {
            ensure!(cap.categories, "Categories are not supported by this list");
            t.remove("CATEGORIES");
            for item in items {
                ensure!(!item.trim().is_empty(), "Enter a category");
                t.props
                    .push(Prop::new("CATEGORIES", &thurn_dav::vcard::escape(item.trim())));
            }
        }
        if let Some(when) = self.reminder {
            ensure!(cap.reminder, "Reminders are not supported by this list");
            let mut alarms = t.children_named("VALARM");
            if let Some(alarm) = alarms.next() {
                ensure!(
                    alarms.next().is_none() && alarm.text("ACTION") == "DISPLAY" && alarm.get("REPEAT").is_none(),
                    "Edit multiple or repeating reminders in the provider"
                );
            }
            drop(alarms);
            if let Some(when) = when {
                if !t.children.iter().any(|c| c.name == "VALARM") {
                    let mut a = Component::new("VALARM");
                    a.set_text("ACTION", "DISPLAY");
                    a.set_text("DESCRIPTION", &t.text("SUMMARY"));
                    t.children.push(a);
                }
                let alarm = t.children.iter_mut().find(|c| c.name == "VALARM").unwrap();
                alarm.set_raw(
                    "TRIGGER",
                    &[("VALUE", "DATE-TIME")],
                    &when.strftime("%Y%m%dT%H%M%SZ").to_string(),
                );
            } else {
                t.children.retain(|c| c.name != "VALARM");
            }
        }
        if let Some(priority) = self.priority {
            ensure!(cap.priority && priority <= 9, "Unsupported task priority");
            t.set_text("PRIORITY", &priority.to_string());
        }
        if let Some(day) = self.planned {
            ensure!(cap.planned, "Planned dates are not supported by this list");
            date(t, "X-THURN-PLANNED-V1", &day.map(TaskDate::Day))?;
        }
        if let Some(start) = &self.start {
            ensure!(cap.start, "Start dates are not supported by this list");
            date(t, "DTSTART", start)?;
        }
        if let Some(due) = &self.deadline {
            ensure!(
                cap.timed || !matches!(due, Some(TaskDate::Time { .. })),
                "This provider accepts dates only"
            );
            ensure!(
                due.is_none() || t.get("DURATION").is_none(),
                "Remove the duration before setting a deadline"
            );
            date(t, "DUE", due)?;
        }
        if (self.start.is_some() || self.deadline.is_some())
            && let (Some(start), Some(end)) = (
                t.get("DTSTART").and_then(TaskDate::read),
                t.get("DUE").and_then(TaskDate::read),
            )
        {
            ensure!(
                match (start, end) {
                    (TaskDate::Day(a), TaskDate::Day(b)) => a <= b,
                    (TaskDate::Time { local: a, zone: x }, TaskDate::Time { local: b, zone: y }) => x != y || a <= b,
                    _ => false,
                },
                "Start and deadline must use the same date type and the deadline cannot precede the start"
            );
        }
        if let Some(repeat) = self.repeat.as_deref() {
            ensure!(
                c.details.service == Service::GraphTasks,
                "Use the provider’s editor for this recurrence"
            );
            if repeat == "none" {
                ensure!(t.get("X-THURN-GRAPH-REPEAT").is_some(), "Task does not repeat");
                t.remove("X-THURN-GRAPH-REPEAT");
                t.remove("X-THURN-READONLY");
            } else {
                ensure!(
                    matches!(repeat, "daily" | "weekly" | "monthly" | "yearly"),
                    "Choose daily, weekly, monthly, yearly or none"
                );
                let date = t
                    .get("DUE")
                    .or_else(|| t.get("DTSTART"))
                    .and_then(TaskDate::read)
                    .context("Set a due or start date for a repeating task")?;
                let day = match date {
                    TaskDate::Day(d) => d,
                    TaskDate::Time { local, .. } => local.date(),
                };
                let rule = crate::graph_calendar::recurrence_of(&format!("FREQ={}", repeat.to_ascii_uppercase()), day)
                    .context("Invalid repeat interval")?;
                t.set_text("X-THURN-GRAPH-REPEAT", &rule.to_string());
            }
        }
        if let Some(parent) = &self.parent {
            ensure!(cap.hierarchy, "This list does not support subtasks");
            // Only an explicit parent edit replaces invalid parent fields.
            // Preserve CHILD, SIBLING and vendor relationships.
            t.props.retain(|p| !is_parent(p));
            if c.details.service == Service::GraphTasks {
                t.remove("X-THURN-GRAPH-PARENT");
            }
            if let Some(binding) = parent {
                ensure!(binding.list == c.task_list_id(), "Parent must be in the same task list");
                let lists = std::slice::from_ref(c);
                let all = tasks(lists, &lookup(store, lists, Lookup::Tasks)?);
                if c.details.service == Service::GoogleTasks {
                    ensure!(
                        all.iter()
                            .filter(|r| r.parent.as_ref() == Some(&binding.uid) && r.binding.uid != t.text("UID"))
                            .count()
                            < 2000,
                        "Google task already has 2,000 subtasks"
                    );
                }
                let mut by_uid = HashMap::new();
                for row in &all {
                    by_uid.insert(row.binding.uid.as_str(), row);
                }
                let mut next = Some(binding.uid.as_str());
                let mut seen = HashSet::new();
                let uid = t.text("UID");
                while let Some(key) = next {
                    ensure!(key != uid && seen.insert(key), "Task hierarchy would contain a cycle");
                    let target = by_uid.get(key).context("Parent was removed")?;
                    ensure!(target.hierarchy_issue.is_none(), "Repair the parent hierarchy first");
                    ensure!(
                        target.blocked.is_none()
                            && (key != binding.uid || target.binding.id == binding.id),
                        "Parent changed or is ambiguous"
                    );
                    next = target.parent.as_deref();
                }
                let mut prop = Prop::new("RELATED-TO", &thurn_dav::vcard::escape(&binding.uid));
                prop.params.push(("RELTYPE".into(), "PARENT".into()));
                t.props.push(prop);
            }
        }
        if let Some(n) = self.order {
            ensure!(cap.order, "This list does not support sibling order");
            if c.details.service == Service::GoogleTasks {
                ensure!(n >= 0, "Choose a zero-based Google sibling position");
                let uid = t.text("UID");
                let parent = parent(t);
                let lists = std::slice::from_ref(c);
                let siblings = tasks(lists, &lookup(store, lists, Lookup::Tasks)?);
                let previous = if n == 0 {
                    String::new()
                } else {
                    let index = usize::try_from(n - 1)?;
                    let s = siblings
                        .iter()
                        .filter(|s| s.binding.uid != uid && s.parent == parent)
                        .nth(index)
                        .context("Position exceeds the number of siblings")?;
                    ensure!(s.blocked.is_none(), "Cannot place a task after an unavailable sibling");
                    s.binding.uid.clone()
                };
                // Only the queued operation carries this placement. The
                // provider returns a sortable, opaque position after writing.
                t.set_text("X-THURN-PREVIOUS-V1", &format!("id:{previous}"));
            } else {
                t.set_text("X-APPLE-SORT-ORDER", &n.to_string());
            }
        }
        t.set_text("DTSTAMP", &stamp_now());
        t.set_text("LAST-MODIFIED", &stamp_now());
        Ok(())
    }
}

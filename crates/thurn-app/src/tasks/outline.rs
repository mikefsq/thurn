use super::*;
use std::collections::HashMap;

pub fn matches_view(view: &str, r: &TaskItem, context: &TaskContext, day: Date) -> bool {
    let due = context.dates.due().map(|d| d.date());
    match view {
        "Completed" => r.task.done,
        "Changed" => r.task.changed().is_some() || r.task.pending_action().is_some(),
        "All Tasks" => true,
        "Projects" => r.workflow.project && !r.finished(),
        "Tags" => !r.finished() && !r.task.categories.is_empty(),
        "Untagged" => !r.finished() && r.task.categories.is_empty(),
        "Waiting For" => !r.finished() && !r.workflow.assignment.is_mine(),
        "Flagged" => !r.finished() && context.flag_from.is_some(),
        "Inbox" => !r.finished() && r.workflow.inbox,
        "Today" => {
            !r.finished() && (context.dates.planned().is_some_and(|d| d <= day) || due.is_some_and(|d| d <= day))
        }
        "Upcoming" => {
            !r.finished() && (context.dates.planned().is_some_and(|d| d > day) || due.is_some_and(|d| d >= day))
        }
        "Review" => {
            r.workflow.project
                && !r.finished()
                && r.workflow
                    .review
                    .as_ref()
                    .and_then(|s| s.parse::<Date>().ok())
                    .is_some_and(|d| d <= day)
        }
        "Available" => context.available,
        _ if view.starts_with("tag:") => {
            !r.finished()
                && r.task
                    .categories
                    .iter()
                    .any(|c| c.to_lowercase() == view[4..].to_lowercase())
        }
        other => r.task.binding.list.id.to_string() == other,
    }
}

pub fn scope<'a>(
    m: &'a Model,
    view: &'a str,
    prefs: &'a Prefs,
    today: Date,
    query: &str,
) -> impl Fn(usize) -> bool + 'a {
    let project = m.project(view);
    let selected_date = planner::range(view);
    let words = search::terms(query);
    move |i| {
        let r = &m.items[i];
        let in_scope = if view == "Projects" || view.starts_with("folder:") {
            m.project_of(i)
                .is_some_and(|p| prefs.organize.includes_project(&m.items[p].id(), view))
        } else if view == "Tags" {
            !r.finished() && prefs.organize.includes_task(r)
        } else if let Some(root) = project {
            (root..m.context[root].end).contains(&i)
        } else if let Some((lo, hi)) = selected_date {
            !r.finished()
                && [m.context[i].dates.planned(), m.context[i].dates.due().map(|d| d.date())]
                    .into_iter()
                    .flatten()
                    .any(|d| lo <= d && d <= hi)
        } else {
            matches_view(view, r, &m.context[i], today)
        };
        in_scope && prefs.includes(view, r) && search::matches(m, i, &words, today)
    }
}

pub fn outline(m: &Model, view: &str, query: &str, sort: u32, prefs: &Prefs, today: Date) -> Vec<(usize, bool)> {
    let matches = scope(m, view, prefs, today, query);
    hierarchy(
        m,
        view,
        !query.is_empty(),
        sort,
        prefs,
        (0..m.items.len()).map(matches).collect(),
    )
}

pub fn hierarchy(
    m: &Model,
    view: &str,
    filtering: bool,
    sort: u32,
    prefs: &Prefs,
    hit: Vec<bool>,
) -> Vec<(usize, bool)> {
    let mut children: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
    let project = m.project(view);
    let selected_date = planner::range(view);
    for (i, context) in m.context.iter().enumerate() {
        children
            .entry(if project == Some(i) { None } else { context.parent })
            .or_default()
            .push(i);
    }
    let mut show = hit.clone();
    for i in (0..m.items.len()).rev() {
        if show[i]
            && project != Some(i)
            && let Some(p) = m.context[i].parent
        {
            show[p] = true;
        }
    }
    let filtered = filtering
        || view.starts_with("tag:")
        || selected_date.is_some()
        || VIEWS.contains(&view) && !matches!(view, "All Tasks" | "Projects");
    let mut stack = vec![None::<usize>];
    let mut rows = vec![];
    while let Some(parent) = stack.pop() {
        if let Some(i) = parent {
            if !show[i] {
                continue;
            }
            rows.push((i, hit[i]));
            if !filtered && prefs.collapsed.contains(&m.items[i].id()) {
                continue;
            }
        }
        if let Some(mut group) = children.remove(&parent) {
            match sort {
                1 => group.sort_by_key(|&i| {
                    m.context[i]
                        .dates
                        .due()
                        .map(|d| d.instant.as_second())
                        .unwrap_or(i64::MAX)
                }),
                2 => group.sort_by_key(|&i| match m.items[i].task.priority {
                    0 => 10,
                    p => p,
                }),
                _ if view == "Today" => {
                    group.sort_by_key(|&i| !m.context[i].overdue)
                }
                _ => {}
            }
            stack.extend(group.into_iter().rev().map(Some));
        }
    }
    rows
}

#[cfg(test)]
#[test]
fn filters_keep_context_and_separate_deadlines_from_planned_work() -> Result<()> {
    use crate::{Paths, config::Config, store::Store};
    let dir = std::env::temp_dir().join(format!("thurn-view-{}", thurn_base::ids::new_uid()));
    let p = Paths {
        data_dir: dir.clone(),
        config_file: dir.join("config.toml"),
    };
    let cfg: Config = Config::load_for_setup(&p.config_file)?;
    let db = Store::open(&p)?;
    let acct = cfg.pim_account(crate::config::LOCAL_PIM)?;
    crate::send::block_on(cal::create_collection(
        &acct,
        &p,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let lists = cal::calendars(&db)?;
    let id = lists[0].task_list_id();
    let today = jiff::ZonedDateTime::now().date();
    let tomorrow = today.checked_add(1.day())?;
    let parent = cal::Workflow {
        project: true,
        review: Some(today.to_string()),
        ..Default::default()
    };
    cal::save_tasks(
        &p,
        &cfg,
        &[TaskAction::Create(
            id,
            TaskEdit {
                title: Some("Project".into()),
                ..Default::default()
            },
            parent,
        )],
    )?;
    let parent = cal::task_items(&db, &lists)?.remove(0);
    let mut actions = vec![];
    for (index, (title, planned, due)) in [
        ("Planned", Some(today), None),
        ("Future", Some(tomorrow), None),
        ("Due", None, Some(today)),
        ("Late", None, Some(today.checked_sub(1.day())?)),
        ("Missed plan", Some(today.checked_sub(1.day())?), None),
    ]
    .into_iter()
    .enumerate()
    {
        let edit = TaskEdit {
            title: Some(title.into()),
            order: Some(index as i64),
            planned: Some(planned),
            deadline: Some(due.map(TaskDate::Day)),
            parent: Some(Some(parent.task.binding.clone())),
            ..Default::default()
        };
        actions.push(TaskAction::Create(
            id,
            edit,
            cal::Workflow {
                inbox: index == 2,
                ..Default::default()
            },
        ));
    }
    cal::save_tasks(&p, &cfg, &actions)?;
    let items = cal::task_items(&db, &lists)?;
    let context = cal::task_context(&items, Timestamp::now());
    let m = Model {
        items,
        context,
        lists,
        labels: vec!["Work".into()],
    };
    let closed = Prefs {
        collapsed: HashSet::from([parent.id()]),
        ..Default::default()
    };
    let view = |v| outline(&m, v, "", 0, &closed, today);
    assert_eq!(view("Review"), [(0, true)]);
    assert_eq!(view("Inbox"), [(0, false), (3, true)]);
    assert_eq!(view("Today"), [(0, false), (4, true), (1, true), (3, true), (5, true)]);
    assert_eq!(view("Upcoming"), [(0, false), (2, true), (3, true)]);
    assert_eq!(view("All Tasks"), [(0, true)]);
    assert_eq!(view("Available").len(), 6);
    assert!(view("Completed").is_empty());
    let prefs = Prefs {
        exclude_today: HashSet::from([id.id.to_string()]),
        ..Default::default()
    };
    assert!(outline(&m, "Today", "", 0, &prefs, today).is_empty());
    assert_eq!(outline(&m, "All Tasks", "", 0, &prefs, today).len(), 6);
    // A meeting deadline can expire before the day ends. Every surface
    // must classify it and its children at the same instant.
    let mut m = m;
    let at = today.at(9, 45, 0, 0);
    let now = cal::Tz::LOCAL.resolve(at).unwrap();
    m.items[0].task.deadline = Some(TaskDate::Time { local: at, zone: None });
    m.items[1].task.deadline = None;
    m.items[2].task.done = true;
    assert!(!cal::task_context(&m.items, now - 1.minute())[1].overdue);
    m.context = cal::task_context(&m.items, now + 1.minute());
    assert!(m.context[1].overdue && !m.context[2].overdue);
    assert!(search::matches(&m, 1, &search::terms("is:overdue due:overdue"), today));
    let counts = m.counts(&Prefs::default(), today);
    assert_eq!(counts.views[VIEWS.iter().position(|v| *v == "Today").unwrap()].late, 5);
    m.items[0].task.deadline = Some(TaskDate::Day(today));
    assert!(!cal::task_context(&m.items, now + 1.minute())[1].overdue);
    drop(db);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[derive(Default, Clone, Copy)]
pub struct Count {
    pub total: usize,
    pub late: usize,
}
impl Count {
    pub fn add(&mut self, overdue: bool) {
        self.total += 1;
        self.late += usize::from(overdue);
    }
}

/// Task counts for the navigation pane.
#[derive(Default)]
pub struct Counts {
    /// In the order of `VIEWS`.
    pub views: [Count; VIEWS.len()],
    pub lists: HashMap<i64, Count>,
    /// Projects by list.
    pub projects: HashMap<i64, Vec<usize>>,
}

impl Model {
    pub fn counts(&self, prefs: &Prefs, today: Date) -> Counts {
        let mut n = Counts::default();
        for (i, r) in self.items.iter().enumerate() {
            let late = self.context[i].overdue;
            for (count, view) in n.views.iter_mut().zip(VIEWS) {
                if (matches!(view, "Completed" | "Changed") || !r.finished())
                    && prefs.includes(view, r)
                    && matches_view(view, r, &self.context[i], today)
                {
                    count.add(late);
                }
            }
            if !r.finished() {
                n.lists.entry(r.task.calendar).or_default().add(late);
            }
            if r.workflow.project && (!r.finished() || prefs.view == "Projects") {
                n.projects.entry(r.task.calendar).or_default().push(i);
            }
        }
        n
    }
}

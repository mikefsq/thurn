//! Task lists, views and edits. The provider owns the tasks; views, tags and
//! personal order stay local.
use anyhow::{Context, Result, ensure};
use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use crate::calendar::{self as cal, Calendar, TaskAction, TaskChange, TaskContext, TaskDate, TaskEdit, TaskItem};

pub mod availability;
pub mod capture;
mod changes;
pub mod dates;
pub mod deadline;
pub mod drag;
pub mod editor;
pub mod entry;
pub mod inline;
pub mod meetings;
pub mod moving;
pub mod organize;
pub mod outline;
pub mod persistence;
pub mod planner;
pub mod preferences;
pub mod review;
pub mod scheduling;
pub mod search;
pub mod views;
#[cfg(test)]
mod tests;

pub const PREFS: &str = "tasks.window.v1";

pub const VIEWS: [&str; 13] = [
    "Inbox",
    "Today",
    "Upcoming",
    "Available",
    "Flagged",
    "Waiting For",
    "All Tasks",
    "Projects",
    "Tags",
    "Untagged",
    "Review",
    "Completed",
    "Changed",
];

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    #[serde(skip)]
    definitions_at_load: std::cell::RefCell<Option<String>>,
    #[serde(skip)]
    order_at_load: std::cell::RefCell<Option<String>>,
    pub width: i32,
    pub height: i32,
    pub left: i32,
    pub right: i32,
    pub hide_nav: bool,
    pub hide_inspector: bool,
    pub view: String,
    pub collapsed: HashSet<String>,
    pub nav_closed: HashSet<String>,
    pub nav_open: HashSet<String>,
    pub exclude_all: HashSet<String>,
    pub exclude_today: HashSet<String>,
    pub mini_calendar: bool,
    pub compact: bool,
    pub hide_events: bool,
    pub organize: organize::Catalogue,
    pub saved: Vec<views::Saved>,
}

impl Prefs {
    pub fn includes(&self, view: &str, item: &TaskItem) -> bool {
        let hidden = match view {
            "All Tasks" => &self.exclude_all,
            "Today" => &self.exclude_today,
            _ => return true,
        };
        hidden.is_empty() || !hidden.contains(&item.task.binding.list.id.to_string())
    }
}

#[derive(Default)]
pub struct Model {
    pub lists: Vec<Calendar>,
    pub labels: Vec<String>,
    pub items: Vec<TaskItem>,
    pub context: Vec<TaskContext>,
}

impl Model {
    pub fn index(&self, id: i64) -> usize {
        self.lists
            .iter()
            .position(|c| c.id == id)
            .expect("task belongs to loaded list")
    }
    pub fn load(store: &crate::store::Store, cfg: &crate::config::Config) -> Result<Self> {
        let mut lists = Vec::new();
        let mut labels = Vec::new();
        for c in cal::visible_calendars(store, cfg)? {
            if !c.has_tasks() || !c.tasks_visible(store)? {
                continue;
            }
            labels.push(format!(
                "{} · {}",
                c.display_label(),
                if c.is_local() {
                    "On this computer".into()
                } else {
                    cfg.account_label(&c.account).to_owned()
                }
            ));
            lists.push(c);
        }
        let items = cal::task_items(store, &lists)?;
        let context = cal::task_context(&items, Timestamp::now());
        Ok(Self {
            items,
            lists,
            labels,
            context,
        })
    }
}

pub struct SidebarTask {
    pub id: String,
    pub title: String,
    pub detail: String,
}

// Run on the sidebar's reader thread. Reuse the outline's list visibility,
// effective dates and search terms without creating a Tasks window.
pub fn sidebar_tasks(
    db: &crate::store::Store,
    cfg: &crate::config::Config,
    query: &str,
) -> Result<Vec<SidebarTask>> {
    let m = Model::load(db, cfg)?;
    let today = jiff::Zoned::now().date();
    let words = search::terms(query);
    let mut open: Vec<_> = m
        .items
        .iter()
        .enumerate()
        .filter(|(i, r)| !r.finished() && search::matches(&m, *i, &words, today))
        .collect();
    open.sort_by_key(|(i, _)| m.context[*i].dates.due().map_or(i64::MAX, |d| d.instant.as_second()));
    Ok(open
        .into_iter()
        .map(|(i, r)| {
            let dates = m.context[i].dates;
            let mut detail = m.lists[m.index(r.task.calendar)].display_label();
            if let Some(d) = dates.due() {
                detail = format!("Due {} · {detail}", dates::relative(d.date(), today));
            } else if let Some(d) = dates.planned() {
                detail = format!("Planned {} · {detail}", dates::relative(d, today));
            }
            SidebarTask {
                id: r.id(),
                title: r.task.summary.clone(),
                detail,
            }
        })
        .collect())
}

impl Model {
    pub fn block_reason(&self, i: usize) -> Option<(String, usize)> {
        use cal::TaskBlock::*;
        if self.items[i].finished() {
            return None;
        }
        let title = |j: usize| &self.items[j].task.summary;
        let deferred = |j: usize| match &self.items[j].task.start {
            Some(TaskDate::Day(d)) => format!("Deferred until {d}"),
            Some(TaskDate::Time { local, zone }) => format!(
                "Deferred until {} {}",
                local.strftime("%F %H:%M"),
                zone.as_deref().unwrap_or("local")
            ),
            None => "Deferred".into(),
        };
        Some(match self.context[i].blocker? {
            Paused(j) if j == i => ("Paused".into(), j),
            Paused(j) => (format!("Paused by {}", title(j)), j),
            Deferred(j) if j == i => (deferred(j), j),
            Deferred(j) => (format!("{} · from {}", deferred(j), title(j)), j),
            Predecessor(j) => {
                let why = match self.context[j].blocker {
                    Some(Deferred(k)) => format!(" · {}", deferred(k)),
                    Some(Paused(_)) => " · paused".into(),
                    _ if self.items[j].finished() => " · unfinished subtasks".into(),
                    _ => String::new(),
                };
                (format!("Waiting for {}{why}", title(j)), j)
            }
        })
    }
}

impl Model {
    pub fn project(&self, scope: &str) -> Option<usize> {
        let id = scope.strip_prefix("project:")?;
        self.items.iter().position(|r| r.workflow.project && r.id() == id)
    }
}

//! Convert changed fields into provider edits and private workflow changes.
//! An absent value leaves a field unchanged. An empty value explicitly clears it.
use super::*;
use cal::{MailSource, TaskBinding};
use dates::date;

pub const REPEAT: &str = "Repeat every (days)";
pub const REVIEW: &str = "Review every (days)";
pub const MISSING_PERSON: &str = "Enter a name or email, or choose Me.";

#[derive(Clone)]
pub enum Destination {
    Existing(Option<TaskBinding>),
    Create(String),
}

pub fn assignment(owner: i32, person: &str) -> Result<cal::Assignment> {
    let person = person.trim();
    ensure!(owner == 0 || !person.is_empty(), MISSING_PERSON);
    Ok(match owner {
        1 => cal::Assignment::Delegated(person.into()),
        2 => cal::Assignment::Waiting(person.into()),
        _ => cal::Assignment::Mine,
    })
}

/// A bulk edit may use only features supported by every affected list.
pub struct Capabilities {
    pub local: bool,
    pub graph: bool,
    pub hierarchy: bool,
    pub tags: bool,
    pub timed: bool,
    providers: Vec<cal::TaskCapabilities>,
}

impl Capabilities {
    pub fn for_lists(lists: &[&Calendar], chosen: Option<&Calendar>) -> Self {
        let providers: Vec<_> = lists.iter().filter_map(|c| c.task_capabilities()).collect();
        let supported = !lists.is_empty() && providers.len() == lists.len();
        Self {
            local: supported && lists.iter().all(|c| c.is_local()),
            graph: chosen.is_some_and(|c| c.details.service == cal::Service::GraphTasks),
            hierarchy: supported && providers.iter().all(|a| a.hierarchy),
            tags: supported && providers.iter().all(|a| a.categories),
            timed: providers.iter().all(|a| a.timed),
            providers,
        }
    }

    pub fn supports(&self, name: &str) -> bool {
        match name {
            "Priority" => self.providers.iter().all(|a| a.priority),
            "Tags" => self.tags,
            "Reminder" => self.providers.iter().all(|a| a.reminder),
            "Start" => self.providers.iter().all(|a| a.start),
            REPEAT => self.local,
            "Repeat series" => self.graph,
            _ => true,
        }
    }

    pub fn limits(&self, disabled: &[&str]) -> String {
        let mut info = String::new();
        if self.providers.iter().any(|c| !c.planned) {
            info.push_str("Thurn stores planned dates separately from this list. ");
        }
        if !self.timed {
            info.push_str("Dates only. ");
        }
        if !disabled.is_empty() {
            info += &format!("Unavailable here · {}", disabled.join(", "));
        }
        info
    }
}

pub fn can_assign(list: &Calendar, lists: &[Calendar], rows: &[TaskItem], project: bool) -> bool {
    let supports = |c: &Calendar| {
        c.task_capabilities()
            .is_some_and(|a| if project { a.hierarchy } else { a.categories })
    };
    supports(list)
        && rows.iter().all(|r| {
            lists
                .iter()
                .find(|c| c.id == r.task.calendar)
                .is_some_and(|c| {
                    supports(c) && r.task.check_edit(c).is_ok() && (!project || list.id == c.id)
                })
        })
}

pub fn changed(
    key: &str,
    new: bool,
    text: &str,
    initial: &str,
    mixed: bool,
    touched: bool,
) -> Option<String> {
    (mixed && touched || key == "Title" && new || text != initial).then(|| text.trim().to_owned())
}

pub fn contains_branch(m: &Model, rows: &[TaskItem], i: usize) -> bool {
    std::iter::successors(Some(i), |&n| m.context[n].parent).any(|n| {
        rows.iter()
            .any(|r| r.task.binding.id == m.items[n].task.binding.id)
    })
}

pub fn split_tags(text: &str) -> impl Iterator<Item = String> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn assigned_tags(
    row: Option<&TaskItem>,
    value: Option<&str>,
    mixed: bool,
    edits: &organize::Edits,
) -> Vec<String> {
    let mut tags = row.map(|r| r.task.categories.clone()).unwrap_or_default();
    if let Some(s) = value {
        if !mixed {
            tags.clear();
        }
        for name in split_tags(s) {
            if !tags.iter().any(|t| t.to_lowercase() == name.to_lowercase()) {
                tags.push(name);
            }
        }
    }
    organize::apply(&mut tags, edits);
    tags
}

/// Omit this group on clients without planning controls to retain saved values.
pub struct Planning {
    pub assignment: cal::Assignment,
    pub block: Option<cal::WorkBlock>,
    pub estimate: Option<u16>,
    pub meeting: Option<cal::MeetingDeadline>,
}

pub struct Draft<'a> {
    pub lists: &'a [Calendar],
    pub list: Option<&'a Calendar>,
    pub rows: &'a [TaskItem],
    pub notes: &'a str,
    pub initial_notes: &'a str,
    pub quote: Option<&'a str>,
    pub parents: &'a [TaskBinding],
    pub parent: usize,
    pub original_parent: usize,
    pub destination: Option<&'a Destination>,
    pub mixed_tags: bool,
    pub tag_edits: &'a organize::Edits,
    pub flag_new: bool,
    pub project: bool,
    pub sequential: bool,
    pub paused: bool,
    pub inbox: bool,
    pub source: Option<MailSource>,
    pub from_completion: bool,
    pub skip_missed: bool,
    pub planning: Option<Planning>,
    pub organize: bool,
}

impl Draft<'_> {
    pub fn actions(
        &self,
        value: impl Fn(&str) -> Option<String>,
        today: Date,
    ) -> Result<Vec<TaskAction>> {
        let mut edit = TaskEdit {
            title: value("Title"),
            ..Default::default()
        };
        let new = self.rows.is_empty();
        if new || edit.title.is_some() {
            ensure!(
                edit.title.as_ref().is_some_and(|s| !s.trim().is_empty()),
                "Enter a title"
            );
        }
        if let Some(selection) = self.quote {
            edit.notes = Some(if self.notes.is_empty() {
                selection.to_owned()
            } else {
                format!("{}\n\n{selection}", self.notes)
            });
        } else if self.notes != self.initial_notes {
            edit.notes = Some(self.notes.to_owned());
        }
        if let Some(s) = value("Priority") {
            edit.priority = Some(if s.is_empty() {
                0
            } else {
                s.parse()
                    .ok()
                    .filter(|p| *p <= 9)
                    .context("Priority must be 0–9")?
            });
        }
        if let Some(s) = value("Start") {
            edit.start = Some(date(&s)?);
        }
        if let Some(s) = value("Deadline") {
            edit.deadline = Some(date(&s)?);
        }
        if let Some(s) = value("Reminder") {
            edit.reminder = Some(if s.is_empty() {
                None
            } else {
                Some(
                    s.parse()
                        .context("Use a timestamp with an offset, e.g. 2027-01-01T09:00-08:00")?,
                )
            });
        }
        if let Some(s) = value("Repeat series") {
            edit.repeat = Some(if s.is_empty() {
                "none".into()
            } else {
                s.to_lowercase()
            });
        }
        if self.destination.is_none()
            && (self.parent != self.original_parent || new && self.parent > 0)
        {
            edit.parent = Some(
                self.parent
                    .checked_sub(1)
                    .map(|i| self.parents.get(i).cloned().context("Choose a parent"))
                    .transpose()?,
            );
        }
        let tags = value("Tags");
        let planned = value("Planned")
            .map(|s| {
                if s.is_empty() {
                    Ok(None)
                } else {
                    s.parse::<Date>().map(Some)
                }
            })
            .transpose()?;
        let make = |c: &Calendar, r: Option<&TaskItem>| -> Result<TaskAction> {
            let mut e = edit.clone();
            if tags.is_some() || !self.tag_edits.is_empty() {
                e.categories = Some(assigned_tags(
                    r,
                    tags.as_deref(),
                    self.mixed_tags,
                    self.tag_edits,
                ));
            }
            if let Some(Destination::Existing(parent)) = self.destination {
                e.parent = Some(parent.clone());
            }
            let mut w = r.map(|v| v.workflow.clone()).unwrap_or_default();
            if let Some(day) = planned {
                inline::set_plan(c.task_capabilities().context("Missing list")?.planned, &mut e, &mut w, day);
            }
            if self.rows.len() <= 1 {
                if new {
                    w.flagged = self.flag_new;
                }
                if let Some(extra) = &self.planning {
                    w.assignment = extra.assignment.clone();
                    w.work_block = extra.block;
                    w.estimate_minutes = extra.estimate;
                    w.meeting = extra.meeting.clone();
                }
                w.project = self.project;
                w.sequential = self.sequential;
                w.inbox = self.inbox;
                w.paused = self.paused;
                w.source = self.source.clone();
                w.from_completion = self.from_completion;
                w.skip_missed = self.skip_missed;
                if let Some(s) = value(REPEAT) {
                    w.repeat_days = if s.is_empty() {
                        0
                    } else {
                        s.parse().context("Enter days between repeats")?
                    };
                }
                ensure!(
                    w.repeat_days == 0 || c.is_local(),
                    "Repeat templates require a local list"
                );
                if let Some(s) = value(REVIEW) {
                    w.review_days = if s.is_empty() {
                        0
                    } else {
                        s.parse().context("Enter a review interval in days")?
                    };
                }
                if let Some(s) = value("Next review") {
                    w.review = if s.is_empty() {
                        None
                    } else {
                        Some(s.parse::<Date>()?.to_string())
                    };
                }
                if !w.project {
                    w.review = None;
                    w.last_review = None;
                    w.review_days = 0;
                }
                if w.review_days > 0 && w.review.is_none() {
                    w.review = Some(today.to_string());
                }
            }
            if self.destination.is_some() {
                w.inbox = self.inbox;
            }
            if self.organize {
                w.inbox = false;
            }
            Ok(match r {
                Some(r) => TaskAction::Edit(Box::new(r.clone()), e, w),
                None => TaskAction::Create(c.task_list_id(), e, w),
            })
        };
        if new {
            return Ok(vec![make(
                self.list.context("Choose a writable destination list")?,
                None,
            )?]);
        }
        self.rows
            .iter()
            .map(|r| {
                make(
                    self.lists
                        .iter()
                        .find(|c| c.id == r.task.calendar)
                        .context("Missing list")?,
                    Some(r),
                )
            })
            .collect()
    }
}

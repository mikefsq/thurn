//! Device preferences and transactional changes shared by the two task surfaces.
//! Never put a message identifier or a local workflow preference into provider notes.
use crate::store::calendar_rows::{record_task_activity, task_activity};
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workflow {
    pub inbox: bool,
    pub flagged: bool,
    pub project: bool,
    pub sequential: bool,
    pub paused: bool,
    pub review_days: u16,
    pub review: Option<String>,
    pub last_review: Option<String>,
    pub planned: Option<String>,
    /// A personal time reservation, separate from the provider's start and due dates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_block: Option<WorkBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_minutes: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meeting: Option<MeetingDeadline>,
    /// Private follow-up tracking. Never added to the provider's attendees or notes.
    #[serde(skip_serializing_if = "Assignment::is_mine")]
    pub assignment: Assignment,
    pub source: Option<MailSource>,
    /// A local template advances only when explicitly completed in Thurn.
    pub repeat_days: u16,
    pub from_completion: bool,
    pub skip_missed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Assignment {
    #[default]
    Mine,
    Delegated(String),
    Waiting(String),
}

impl Assignment {
    pub fn is_mine(&self) -> bool {
        matches!(self, Self::Mine)
    }

    pub fn person(&self) -> Option<&str> {
        match self {
            Self::Mine => None,
            Self::Delegated(person) | Self::Waiting(person) => Some(person),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkBlock {
    /// Unix seconds. Only used while the block belongs to the planned day.
    pub start: i64,
    pub minutes: u16,
}

/// The provider only sees the deadline. Sync can separately match the meeting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingDeadline {
    pub calendar: i64,
    pub uid: String,
    pub instance: Option<i64>,
    pub start: i64,
    pub timed: bool,
    pub before: i64,
    /// Don't overwrite a deadline that another client changed.
    pub expected: String,
}

impl WorkBlock {
    pub fn bounds(self) -> Option<(Timestamp, Timestamp)> {
        let start = Timestamp::from_second(self.start).ok()?;
        let end = start.checked_add(i64::from(self.minutes).minutes()).ok()?;
        (start < end).then_some((start, end))
    }

    pub fn day(self) -> Option<Date> {
        Some(Tz::LOCAL.display(self.bounds()?.0).date())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailSource {
    account: String,
    message: String,
    row: i64,
    date: i64,
    no_id: Option<(String, String)>,
    // Only used for private filing suggestions within this mail account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sender: Option<String>,
}

impl MailSource {
    pub fn capture(store: &Store, row: &crate::store::Row) -> Result<Self> {
        let current = store.row(row.id)?.context("Message no longer available")?;
        ensure!(
            current.folder_id == row.folder_id && current.date == row.date && current.message_id == row.message_id,
            "Message changed. Reopen it and try again."
        );
        let account = store.account_of(row.id)?.context("Message no longer available")?;
        Ok(Self {
            account,
            message: row.message_id.clone().unwrap_or_default(),
            row: row.id,
            date: row.date,
            sender: store.sender_addr(row.id).ok().flatten().filter(|s| s.contains('@')),
            no_id: row
                .message_id
                .as_deref()
                .unwrap_or_default()
                .is_empty()
                .then(|| (row.sender.clone(), row.subject.clone())),
        })
    }

    /// A row number, sender and fallback subject are meaningful only on this device.
    pub fn portable(&self) -> Option<(&str, &str, i64)> {
        (!self.message.is_empty()).then_some((&self.account, &self.message, self.date))
    }

    pub fn from_reference(account: String, message: String, date: i64) -> Self {
        Self { account, message, date, row: 0, no_id: None, sender: None }
    }

    /// A local link is meaningful only within its original account.
    pub fn same_message(&self, other: &Self) -> bool {
        self.account == other.account && self.message == other.message && self.date == other.date
            && (!self.message.is_empty() || (self.row == other.row && self.no_id == other.no_id))
    }

    pub fn same_sender(&self, other: &Self) -> bool {
        self.account == other.account && self.sender.as_ref().zip(other.sender.as_ref())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
    }

    pub fn referenced_by(&self, other: &Self, references: &str) -> bool {
        self.account == other.account && !self.message.is_empty()
            && references.split_whitespace().any(|id| id == self.message)
    }

    pub fn resolve(&self, store: &Store) -> Result<crate::store::Row> {
        let mut candidates = vec![self.row];
        if !self.message.is_empty() {
            candidates.extend(
                store
                    .messages_with_id(&self.account, &self.message)?
                    .into_iter()
                    .map(|v| v.0),
            );
        }
        for id in candidates {
            if let Some(r) = store.row(id)?
                && r.date == self.date
                && r.message_id.as_deref().unwrap_or_default() == self.message
                && self
                    .no_id
                    .as_ref()
                    .is_none_or(|(s, t)| r.sender == *s && r.subject == *t)
                && store.account_of(id)?.as_ref() == Some(&self.account)
            {
                return Ok(r);
            }
        }
        bail!("The original message is unavailable in this account.")
    }
}

fn key(id: &str) -> String {
    format!("task.workflow.v1.{id}")
}
impl Workflow {
    pub fn read(s: &Store, c: &Calendar, t: &Task) -> Result<Self> {
        Ok(s.state(&c.account, &key(&t.binding.id.to_string()))?
            .map(|v| serde_json::from_str(&v))
            .transpose()?
            .unwrap_or_default())
    }
}

#[derive(Clone, Debug)]
pub struct TaskItem {
    pub task: Task,
    pub workflow: Workflow,
}
impl TaskItem {
    pub fn id(&self) -> String {
        self.task.binding.id.to_string()
    }
    pub fn planned(&self) -> Option<Date> {
        self.task
            .planned
            .or_else(|| self.workflow.planned.as_ref()?.parse().ok())
    }
    pub fn work_block(&self) -> Option<WorkBlock> {
        let day = self.planned()?;
        self.workflow.work_block.filter(|b| b.day() == Some(day))
    }
    fn anchor(&self, today: Date) -> Date {
        // Shift the date written in the original zone, just as the editor previews it.
        self.planned()
            .or_else(|| {
                self.task
                    .deadline
                    .as_ref()
                    .or(self.task.start.as_ref())
                    .map(|d| match d {
                        TaskDate::Day(day) => *day,
                        TaskDate::Time { local, .. } => local.date(),
                    })
            })
            .unwrap_or(today)
    }
    pub fn finished(&self) -> bool {
        self.task.done || self.task.cancelled
    }
}

impl Workflow {
    // A skipped occurrence is never a completion and advances exactly once.
    pub fn next_date(&self, anchor: Date, today: Date, skip: bool) -> Result<Date> {
        let interval = i64::from(self.repeat_days);
        ensure!(interval > 0, "This task does not repeat");
        if !skip && self.from_completion {
            return Ok(today.checked_add(interval.days())?);
        }
        let missed = if !skip && self.skip_missed && anchor < today {
            i64::from(anchor.until(today)?.get_days()) / interval
        } else {
            0
        };
        Ok(anchor.checked_add(((missed + 1) * interval).days())?)
    }
}

pub fn task_items(s: &Store, lists: &[Calendar]) -> Result<Vec<TaskItem>> {
    let objects = lookup(s, lists, Lookup::Tasks)?;
    let by_id: HashMap<_, _> = lists.iter().map(|c| (c.id, c)).collect();
    let mut activity = HashMap::new();
    for account in lists.iter().map(|c| &c.account).collect::<HashSet<_>>() {
        for (id, ms, verb) in task_activity(s, account)?.into_iter().rev() {
            if let Ok(at) = Timestamp::from_millisecond(ms) {
                activity.entry((account, id)).or_insert_with(Vec::new).push((at, verb));
            }
        }
    }
    tasks(lists, &objects)
        .into_iter()
        .map(|mut task| {
            if let Some(log) = activity.get(&(&by_id[&task.calendar].account, task.binding.id.to_string())) {
                task.activity = log.clone();
            }
            let workflow = Workflow::read(s, by_id[&task.calendar], &task)?;
            Ok(TaskItem { task, workflow })
        })
        .collect()
}

/// Indices refer to the same outline snapshot as TaskContext::parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskBlock {
    Paused(usize),
    Deferred(usize),
    Predecessor(usize),
}

/// Display values and their sources. Never copy them into a TaskEdit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TaskDates {
    pub plan: Option<(Date, usize)>,
    pub deadline: Option<(CalendarTime, usize)>,
}

impl TaskDates {
    pub fn planned(self) -> Option<Date> {
        self.plan.map(|(d, _)| d)
    }
    pub fn due(self) -> Option<CalendarTime> {
        self.deadline.map(|(d, _)| d)
    }
    // Date-only deadlines allow the entire day, after timed deadlines.
    fn deadline_key(rows: &[TaskItem], (d, j): (CalendarTime, usize)) -> (Date, bool, Timestamp) {
        (d.date(), !rows[j].task.due_has_time(), d.instant)
    }

    pub fn for_child(self, rows: &[TaskItem], i: usize) -> Self {
        let r = &rows[i];
        let key = |entry| Self::deadline_key(rows, entry);
        let own = r.task.due().map(|d| (d, i));
        let deadline = match (own, self.deadline) {
            (Some(a), Some(b)) if key(a) <= key(b) => own,
            _ => self.deadline.or(own),
        };
        Self {
            plan: r.planned().map(|d| (d, i)).or(self.plan),
            deadline,
        }
    }
}

#[derive(Default, Clone, Debug)]
pub struct TaskContext {
    pub dates: TaskDates,
    pub flag_from: Option<usize>,
    pub blocker: Option<TaskBlock>,
    pub overdue: bool,
    pub first_available: bool,
    pub parent: Option<usize>,
    pub end: usize,
    pub available: bool,
    pub unresolved: bool,
    pub completed: usize,
    /// First available descendant in outline order, even when collapsed.
    pub next_action: Option<usize>,
    /// Open descendant with a deadline earlier than this row's effective deadline.
    pub next_due: Option<usize>,
}

/// Parent-before-child traversal. A finished parent never hides unfinished work.
/// A deferred first branch still blocks later siblings in a sequential project.
pub fn task_context(rows: &[TaskItem], now: Timestamp) -> Vec<TaskContext> {
    let today = now.to_zoned_datetime(jiff::tz::TimeZone::system()).date();
    let mut context = vec![TaskContext::default(); rows.len()];
    let mut stack = Vec::<usize>::new();
    for (i, row) in rows.iter().enumerate() {
        while stack.len() > row.task.depth {
            context[stack.pop().unwrap()].end = i;
        }
        let parent = stack.last().copied();
        context[i].parent = parent;
        context[i].end = rows.len();
        context[i].unresolved = row.task.hierarchy_issue.is_some();
        stack.push(i);
    }
    for i in (0..rows.len()).rev() {
        if let Some(p) = context[i].parent {
            context[p].completed += context[i].completed + usize::from(rows[i].finished());
        }
    }
    let mut predecessor = vec![None; rows.len()];
    let mut project = vec![None; rows.len()];
    let mut started_projects = HashSet::new();
    for (i, row) in rows.iter().enumerate() {
        let parent = context[i].parent;
        context[i].dates = parent.map(|p| context[p].dates).unwrap_or_default().for_child(rows, i);
        context[i].flag_from = row
            .workflow
            .flagged
            .then_some(i)
            .or_else(|| parent.and_then(|p| context[p].flag_from));
        project[i] = if row.workflow.project {
            Some(i)
        } else {
            parent.and_then(|p| project[p])
        };
        if let Some(p) = parent {
            context[i].blocker = context[p]
                .blocker
                .or_else(|| predecessor[p].map(TaskBlock::Predecessor));
            if rows[p].workflow.sequential && (!row.finished() || context[i].completed < context[i].end - i - 1) {
                predecessor[p].get_or_insert(i);
            }
        }
        let started = match &row.task.start {
            None => true,
            Some(TaskDate::Day(d)) => *d <= today,
            Some(TaskDate::Time { local, zone }) => {
                let tz = zone.as_deref().map(jiff::tz::TimeZone::get).transpose();
                tz.ok()
                    .and_then(|z| local.to_zoned_datetime(z.unwrap_or_else(jiff::tz::TimeZone::system)).ok())
                    .is_some_and(|z| z.timestamp() <= now)
            }
        };
        let ctx = &mut context[i];
        // Compare the inherited deadline using its owner's precision. A date
        // without a time includes the entire local day.
        ctx.overdue = !row.finished() && ctx.dates.deadline.is_some_and(|(due, owner)| {
            if rows[owner].task.due_has_time() { due.instant <= now } else { due.date() < today }
        });
        ctx.blocker = ctx.blocker.or(if row.workflow.paused {
            Some(TaskBlock::Paused(i))
        } else if !started {
            Some(TaskBlock::Deferred(i))
        } else {
            None
        });
        ctx.available = ctx.blocker.is_none() && !row.finished() && !row.workflow.project
            && row.workflow.assignment.is_mine();
        ctx.first_available = ctx.available && project[i].is_none_or(|p| started_projects.insert(p));
    }
    // Fold children into their parents once, independently of view filters and sorting.
    // Reverse order lets the first available branch win. A deadline may belong
    // to a different branch, including work that is blocked or delegated.
    for i in (0..rows.len()).rev() {
        let Some(p) = context[i].parent else { continue };
        if let Some(next) = context[i].available.then_some(i).or(context[i].next_action) {
            context[p].next_action = Some(next);
        }
        let own = context[i].dates.deadline.is_some_and(|(_, source)| source == i) && !rows[i].finished();
        let key = |j: usize| context[j].dates.deadline.map(|d| (TaskDates::deadline_key(rows, d), j));
        if let Some(due) = context[i].next_due.or(own.then_some(i))
            && let Some(candidate) = key(due)
            && key(context[p].next_due.unwrap_or(p)).is_none_or(|best| candidate < best)
        {
            context[p].next_due = Some(due);
        }
    }
    context
}

#[derive(Clone)]
pub enum TaskAction {
    Skip(Box<TaskItem>),
    Move(Box<TaskItem>, TaskListId),
    Create(TaskListId, TaskEdit, Workflow),
    Edit(Box<TaskItem>, TaskEdit, Workflow),
    Change(Box<TaskItem>, TaskChange),
}

#[derive(Default)]
pub struct TaskReceipt {
    pub selected: Option<String>,
    pub operations: Vec<(String, String)>,
    pub(super) local: Vec<(Calendar, String, Option<Object>, Option<String>)>,
    // An unsent task has a single wire operation, but each UI edit is undoable.
    activity: HashMap<String, HashMap<String, &'static str>>,
    previous: HashMap<String, TaskOperation>,
    cancelled: HashSet<String>,
    expected: HashMap<String, Option<String>>,
    preferences: Vec<(String, String, Option<String>, Option<String>)>,
}

impl TaskReceipt {
    pub fn is_empty(&self) -> bool {
        self.operations.is_empty() && self.local.is_empty() && self.preferences.is_empty()
    }

    fn record(&self, s: &Store, undo: bool) -> Result<()> {
        for (account, changes) in &self.activity {
            record_task_activity(
                s,
                account,
                changes
                    .iter()
                    .map(|(id, verb)| (id.clone(), if undo { "Undo" } else { *verb })),
            )?;
        }
        Ok(())
    }
    fn workflow(&mut self, s: &Store, c: &Calendar, id: &str, w: &Workflow) -> Result<()> {
        let k = key(id);
        let old = s.state(&c.account, &k)?;
        let new = if *w == Workflow::default() {
            None
        } else {
            Some(serde_json::to_string(w)?)
        };
        if new != old {
            s.set_state(&c.account, &k, new.as_deref())?;
            self.activity
                .entry(c.account.clone())
                .or_default()
                .insert(id.to_string(), "Local settings");
            self.preferences.push((c.account.clone(), k, old, new));
        }
        Ok(())
    }

    fn write(
        &mut self,
        s: &Store,
        c: &Calendar,
        uid: &str,
        old: Option<Object>,
        root: Option<&Component>,
    ) -> Result<()> {
        if let Some(item) = root.and_then(|root| root.children_named("VTODO").find(|t| t.text("UID") == uid)) {
            let id = old
                .as_ref()
                .map(|o| TaskBinding::in_object(c.task_list_id(), o, item).id)
                .unwrap_or_else(|| uuid::Uuid::new_v5(&c.task_list_id().id, uid.as_bytes()));
            let verb = if !c.is_local() {
                "Queued edit"
            } else if old.is_none() {
                "Created locally"
            } else if old
                .as_ref()
                .and_then(|o| o.ical.children_named("VTODO").find(|t| t.text("UID") == uid))
                .is_some_and(|before| state(before).0 != state(item).0)
            {
                if state(item).0 {
                    "Completed locally"
                } else {
                    "Reopened locally"
                }
            } else {
                "Edited locally"
            };
            self.activity
                .entry(c.account.clone())
                .or_default()
                .insert(id.to_string(), verb);
        }
        if c.is_local() {
            let url = if let Some(root) = root {
                local_pim::put(s, c, old.as_ref(), root)?
            } else {
                let o = old.as_ref().context("Missing original")?;
                local_pim::remove(s, c, o)?;
                o.url.clone()
            };
            let after = local_pim::revision(s, c, &url)?;
            self.local.push((c.clone(), url, old, after));
        } else {
            if let Some(id) = old.as_ref().and_then(|o| o.url.strip_prefix("pending:")) {
                let before = s.task_operation(Some(c), id)?.context("Task is no longer pending")?;
                self.previous.insert(id.to_owned(), before);
            }
            let draft = root.map(ToString::to_string);
            let op = s.enqueue_task(c, uid, old.as_ref(), draft.as_deref(), same_fields)?;
            if self.previous.contains_key(&op) && s.task_operation(Some(c), &op)?.is_none() {
                self.cancelled.insert(op.clone());
            }
            self.expected.insert(op.clone(), draft);
            self.operations.push((c.account.clone(), op));
        }
        Ok(())
    }

    pub fn undo_local(&self, paths: &Paths) -> Result<()> {
        local_pim::write(paths, |s| self.restore_local(s))
    }

    fn restore_local(&self, s: &Store) -> Result<()> {
        let lists = calendars(s)?;
        for (c, url, before, expected) in self.local.iter().rev() {
            ensure!(
                lists
                    .iter()
                    .any(|l| l.id == c.id && l.task_list_id() == c.task_list_id() && l.is_local()),
                "Original list unavailable"
            );
            ensure!(
                &local_pim::revision(s, c, url)? == expected,
                "Task changed since this operation"
            );
            if let Some(o) = before {
                s.put_event(c.id, url, &o.etag, &o.ical.to_string())?;
            } else {
                s.delete_event(c.id, url)?;
            }
        }
        for (a, k, old, new) in self.preferences.iter().rev() {
            ensure!(s.state(a, k)? == *new, "Task settings changed");
            s.set_state(a, k, old.as_deref())?;
        }
        self.record(s, true)
    }
}

/// Re-read rights and revisions under one writer lock. Remote writes go through
/// the existing queue and are delivered by normal calendar synchronization.
pub fn save_tasks(paths: &Paths, cfg: &Config, actions: &[TaskAction]) -> Result<TaskReceipt> {
    save_tasks_in_project(paths, cfg, actions, None)
}

/// Create the destination and file the selection under one writer lock. A
/// rejected edit must not leave an empty project or an extra undo entry.
pub fn save_tasks_in_project(
    paths: &Paths,
    cfg: &Config,
    actions: &[TaskAction],
    project: Option<&str>,
) -> Result<TaskReceipt> {
    save_task_batch(paths, cfg, actions, project, None)
}

/// A drop can depend on a destination that isn't itself being edited.
/// Check that snapshot under the same writer lock as the branch changes.
pub fn save_task_batch(
    paths: &Paths,
    cfg: &Config,
    actions: &[TaskAction],
    project: Option<&str>,
    destination: Option<&TaskItem>,
) -> Result<TaskReceipt> {
    local_pim::write(paths, |s| {
        let lists = visible_calendars(s, cfg)?;
        if let Some(target) = destination {
            let t = &target.task;
            let c = lists
                .iter()
                .find(|c| c.task_list_id() == t.binding.list)
                .context("Drop destination unavailable")?;
            ensure!(
                c.tasks_visible(s)? && Workflow::read(s, c, t)? == target.workflow,
                "Destination changed. Refresh and try again."
            );
            checked_root(c, &s.editable_task(c, &t.binding, &t.revision)?, t, TaskChange::SetDone(t.done))?;
        }
        let mut receipt = TaskReceipt::default();
        let mut filed;
        let actions = if let Some(name) = project {
            let list = match actions.first() {
                Some(TaskAction::Create(list, ..)) => *list,
                Some(TaskAction::Edit(r, ..)) => r.task.binding.list,
                _ => anyhow::bail!("Select tasks to file"),
            };
            let c = lists
                .iter()
                .find(|c| c.task_list_id() == list && c.has_tasks())
                .context("List unavailable")?;
            ensure!(
                c.tasks_visible(s)? && c.can_create_task(),
                "Choose a writable task list"
            );
            task_writer(c, &cfg.pim_account(&c.account)?)?;
            ensure!(!name.trim().is_empty(), "Enter a project name");
            let (uid, root) = new_task_resource(
                s,
                c,
                &TaskEdit {
                    title: Some(name.trim().into()),
                    ..Default::default()
                },
            )?;
            let parent = TaskBinding::from_component(list, "", &root.children[0]);
            receipt.workflow(
                s,
                c,
                &parent.id.to_string(),
                &Workflow {
                    project: true,
                    ..Default::default()
                },
            )?;
            receipt.write(s, c, &uid, None, Some(&root))?;
            filed = actions.to_vec();
            for action in &mut filed {
                let (edit, flow) = match action {
                    TaskAction::Create(id, edit, flow) if *id == list => (edit, flow),
                    TaskAction::Edit(r, edit, flow) if r.task.binding.list == list => (edit, flow),
                    _ => anyhow::bail!("Choose tasks from one list"),
                };
                edit.parent = Some(Some(parent.clone()));
                flow.inbox = false;
            }
            filed.as_slice()
        } else {
            actions
        };
        let mut touched = HashSet::new();
        // A new child may have arrived since the deletion dialog opened.
        // Never orphan it or silently widen the scope of a confirmed delete.
        let deleting: HashSet<_> = actions
            .iter()
            .filter_map(|a| match a {
                TaskAction::Change(row, TaskChange::Delete) => {
                    Some((row.task.binding.list, row.task.binding.uid.as_str()))
                }
                _ => None,
            })
            .collect();
        if !deleting.is_empty() {
            let changed: HashSet<_> = actions
                .iter()
                .filter_map(|a| match a {
                    TaskAction::Edit(r, fields, _) if fields.parent.is_some() => Some(&r.task.binding.id),
                    TaskAction::Change(r, TaskChange::Delete) => Some(&r.task.binding.id),
                    _ => None,
                })
                .collect();
            for c in &lists {
                let list = c.task_list_id();
                if !deleting.iter().any(|(id, _)| id == &list) {
                    continue;
                }
                let scope = std::slice::from_ref(c);
                for t in tasks(scope, &lookup(s, scope, Lookup::Tasks)?) {
                    if t.parent
                        .as_ref()
                        .is_some_and(|p| deleting.contains(&(list, p.as_str())))
                    {
                        ensure!(
                            changed.contains(&t.binding.id),
                            "This task has children. Refresh and choose how to handle them in Tasks."
                        );
                    }
                }
            }
        }
        for action in actions {
            if let TaskAction::Change(row, TaskChange::SetDone(true)) = action
                && !row.finished()
                && row.workflow.repeat_days > 0
            {
                next_instance(s, &lists, row, actions, &mut receipt)?;
            }
        }
        for action in actions {
            let list = match action {
                TaskAction::Create(id, ..) => *id,
                TaskAction::Skip(row)
                | TaskAction::Move(row, _)
                | TaskAction::Edit(row, ..)
                | TaskAction::Change(row, _) => row.task.binding.list,
            };
            let c = lists
                .iter()
                .find(|c| c.task_list_id() == list && c.has_tasks())
                .context("Task list is unavailable")?;
            ensure!(c.tasks_visible(s)?, "Show the task list before editing");
            task_writer(c, &cfg.pim_account(&c.account)?)?;
            if let TaskAction::Skip(row) = action {
                ensure!(actions.len() == 1 && !row.finished(), "Choose one open repeating task");
                next_instance(s, &lists, row, actions, &mut receipt)?;
                receipt.selected = Some(row.id());
                continue;
            }
            if let TaskAction::Move(row, target) = action {
                let to = lists
                    .iter()
                    .find(|v| v.task_list_id() == *target && v.can_create_task())
                    .context("Destination unavailable")?;
                ensure!(
                    c.account == to.account && to.tasks_visible(s)?,
                    "Choose a visible destination in the same account"
                );
                if c.is_local() {
                    move_local_tree(s, c, to, &row.task, &mut receipt)?;
                } else {
                    let ops = transfer::queue_move(s, &cfg.pim_account(&c.account)?, c, to, &row.task)?;
                    receipt
                        .operations
                        .extend(ops.into_iter().map(|id| (c.account.clone(), id)));
                }
                continue;
            }
            if let TaskAction::Create(_, fields, w) = action {
                c.require_add(true)?;
                ensure!(
                    w.repeat_days == 0 || c.is_local(),
                    "Repeating templates require a local list"
                );
                let (uid, root) = new_task_resource(s, c, fields)?;
                let id = uuid::Uuid::new_v5(&list.id, uid.as_bytes()).to_string();
                receipt.workflow(s, c, &id, w)?;
                receipt.write(s, c, &uid, None, Some(&root))?;
                receipt.selected = Some(id);
                continue;
            }
            let (row, change) = match action {
                TaskAction::Edit(row, ..) => (row, TaskChange::SetDone(row.task.done)),
                TaskAction::Change(row, change) => (row, *change),
                _ => unreachable!(),
            };
            let t = &row.task;
            ensure!(touched.insert(t.binding.id), "A task was selected twice");
            ensure!(
                Workflow::read(s, c, t)? == row.workflow,
                "Task preferences changed. Refresh and try again."
            );
            let o = s.editable_task(c, &t.binding, &t.revision)?;
            let root = if let TaskAction::Edit(_, edit, w) = action {
                ensure!(
                    w.repeat_days == 0 || c.is_local(),
                    "Repeating templates require a local list"
                );
                let checked = t.for_edit(c, Some(edit))?;
                let mut root = checked_root(c, &o, &checked, change)?;
                let mut flow = w.clone();
                if edit.deadline.is_some() && flow.meeting == row.workflow.meeting {
                    flow.meeting = None;
                }
                let plan = edit.planned.unwrap_or_else(|| t.planned.or_else(|| flow.planned.as_ref()?.parse().ok()));
                if flow.work_block.is_some_and(|b| b.day() != plan) {
                    flow.work_block = None;
                }
                receipt.workflow(s, c, &row.id(), &flow)?;
                let item = root
                    .children
                    .iter_mut()
                    .find(|v| v.name == "VTODO" && v.text("UID") == t.binding.uid)
                    .context("Task unavailable")?;
                if *edit == TaskEdit::default() {
                    continue;
                }
                edit.apply(s, c, item)?;
                Some(root)
            } else {
                if change == TaskChange::Delete && c.is_local() {
                    receipt.workflow(s, c, &row.id(), &Workflow::default())?;
                }
                if row.workflow.repeat_days > 0 && change == TaskChange::SetDone(true) {
                    receipt.workflow(
                        s,
                        c,
                        &row.id(),
                        &Workflow {
                            repeat_days: 0,
                            ..row.workflow.clone()
                        },
                    )?;
                }
                replacement(c, &o, t, change)?
            };
            receipt.write(s, c, &t.binding.uid, Some(o), root.as_ref())?;
        }
        receipt.record(s, false)?;
        Ok(receipt)
    })
}

// Snapshot a local repeat as a new independent tree. No server series is
// modified. Finish the whole branch explicitly before regenerating children.
fn next_instance(
    s: &Store,
    lists: &[Calendar],
    root: &TaskItem,
    actions: &[TaskAction],
    receipt: &mut TaskReceipt,
) -> Result<()> {
    let c = lists
        .iter()
        .find(|c| c.is_local() && c.task_list_id() == root.task.binding.list)
        .context("Only local templates can repeat")?;
    let rows = task_items(s, std::slice::from_ref(c))?;
    let context = task_context(&rows, Timestamp::now());
    let i = rows
        .iter()
        .position(|r| r.task.binding == root.task.binding)
        .context("Task disappeared")?;
    let branch = &rows[i..context[i].end];
    let today = jiff::ZonedDateTime::now().date();
    ensure!(
        branch[0].task.revision == root.task.revision && branch[0].workflow == root.workflow,
        "Task changed. Refresh the list."
    );
    let skip = matches!(actions, [TaskAction::Skip(_)]);
    let anchor = root.anchor(today);
    let days = i64::from(anchor.until(root.workflow.next_date(anchor, today, skip)?)?.get_days());
    let shift = |day: Date| day.checked_add(days.days());
    let ids: HashMap<_, _> = branch
        .iter()
        .map(|r| {
            (
                &r.task.binding.uid,
                if skip {
                    r.task.binding.uid.clone()
                } else {
                    crate::ids::new_uid()
                },
            )
        })
        .collect();
    for (offset, row) in branch.iter().enumerate() {
        let t = &row.task;
        ensure!(
            !context[i + offset].unresolved
                && !t.shared_resource
                && !t.cancelled
                && (offset == 0 || row.workflow.repeat_days == 0),
            "Resolve cycles, shared resources, cancelled or repeating children before repeating a project"
        );
        ensure!(
            skip || t.done
                || actions.iter().any(
                    |act| matches!(act,TaskAction::Change(r,TaskChange::SetDone(true)) if r.task.binding==t.binding)
                ),
            "Use Complete Subtree to finish this repeating project"
        );
        let old = s.task_source(c.id, &t.binding.provider_id, &t.revision, &t.binding.uid)?;
        let mut copy = checked_root(c, &old, t, TaskChange::SetDone(false))?;
        let item = copy
            .children
            .iter_mut()
            .find(|v| v.name == "VTODO")
            .context("Missing task")?;
        let uid = &ids[&t.binding.uid];
        if !skip {
            item.set_text("UID", uid);
            item.set_text("CREATED", &stamp_now());
        }
        set_completion(item, false)?;
        if !skip && let Some(p) = t.parent.as_ref().and_then(|p| ids.get(p)) {
            let prop = item
                .props
                .iter_mut()
                .find(|p| p.name == "RELATED-TO" && p.param("RELTYPE").is_none_or(|r| r.eq_ignore_ascii_case("PARENT")))
                .context("Parent missing")?;
            prop.value = p.clone();
        }
        for prop in item
            .props
            .iter_mut()
            .chain(item.children.iter_mut().filter(|a| a.name == "VALARM").flat_map(|a| {
                a.props
                    .iter_mut()
                    .filter(|p| p.name == "TRIGGER" && p.param("VALUE") == Some("DATE-TIME"))
            }))
        {
            if matches!(prop.name.as_str(), "DTSTART" | "DUE" | "X-THURN-PLANNED-V1" | "TRIGGER") {
                let day = Date::strptime("%Y%m%d", prop.value.get(..8).context("Invalid template date")?)?;
                prop.value
                    .replace_range(..8, &shift(day)?.strftime("%Y%m%d").to_string());
            }
        }
        let mut w = row.workflow.clone();
        w.work_block = None;
        w.meeting = None;
        if let Some(date) = &w.planned {
            w.planned = Some(shift(date.parse()?)?.to_string());
        }
        if offset == 0 && row.planned().is_none() && t.deadline.is_none() && t.start.is_none() {
            outline::date(item, "X-THURN-PLANNED-V1", &Some(TaskDate::Day(shift(today)?)))?;
        }
        if let Some(date) = w.review {
            w.review = Some(shift(date.parse()?)?.to_string());
        }
        let id = if skip {
            row.id()
        } else {
            uuid::Uuid::new_v5(&t.binding.list.id, uid.as_bytes()).to_string()
        };
        receipt.workflow(s, c, &id, &w)?;
        receipt.write(s, c, uid, skip.then_some(old), Some(&copy))?;
        if skip {
            receipt
                .activity
                .entry(c.account.clone())
                .or_default()
                .insert(id, "Skipped occurrence");
        }
    }
    Ok(())
}

impl TaskReceipt {
    /// Undo and the compensating queue entries commit together. Network
    /// availability must never decide whether to pop a GUI undo receipt.
    pub fn undo(&self, paths: &Paths, cfg: &Config) -> Result<Vec<String>> {
        local_pim::write(paths, |s| {
            let mut reversed = Vec::new();
            for (account, id) in self.operations.iter().rev() {
                if let Some(op) = s.task_operation(None, id)? {
                    ensure!(op.state == "pending", "Task change is syncing or needs review.");
                    ensure!(
                        self.expected.get(id).is_none_or(|d| *d == op.draft),
                        "Task draft changed since this edit."
                    );
                    if let Some(before) = self.previous.get(id) {
                        s.restore_pending(before, false)?;
                    } else {
                        s.discard_task_operation(id)?;
                    }
                } else if let Some(before) = self.previous.get(id)
                    && self.cancelled.contains(id)
                {
                    // Undo an edit that cancelled the last pending change.
                    s.restore_pending(before, true)?;
                } else {
                    queue::queue_undo(s, &cfg.pim_account(account)?, id)?;
                    reversed.push(id.clone());
                }
            }
            self.restore_local(s)?;
            Ok(reversed)
        })
    }
}

pub struct TaskAlert {
    pub id: String,
    pub summary: String,
    pub private: bool,
    pub at: Timestamp,
}

/// Use the queue overlay too, so an offline completion suppresses its alarm.
/// Review copies and pending deletions must not produce a second notification.
pub fn task_alerts(store: &Store, c: &Calendar, since: Timestamp, end: Timestamp) -> Result<Vec<TaskAlert>> {
    let mut alerts = Vec::new();
    if !c.has_tasks() {
        return Ok(alerts);
    }
    for object in lookup(store, std::slice::from_ref(c), Lookup::Tasks)? {
        for t in object.ical.children_named("VTODO") {
            if state(t) != (false, false) || recurring(t) || t.get("UID").is_none() {
                continue;
            }
            let binding = TaskBinding::in_object(c.task_list_id(), &object, t);
            for at in super::super::expand::task_triggers(t) {
                if at > since && at <= end {
                    alerts.push(TaskAlert {
                        id: binding.id.to_string(),
                        summary: t.text("SUMMARY"),
                        private: matches!(t.text("CLASS").as_str(), "CONFIDENTIAL" | "PRIVATE"),
                        at,
                    });
                }
            }
        }
    }
    Ok(alerts)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> Result<(tempfile::TempDir, Paths, Config, Store, Vec<Calendar>)> {
        let dir = tempfile::tempdir()?;
        let p = Paths {
            data_dir: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let s = Store::open(&p)?;
        for title in ["One", "Two"] {
            local_pim::create_calendar(&p, title, "")?;
        }
        let lists = calendars(&s)?;
        Ok((dir, p, toml::from_str("")?, s, lists))
    }
    #[test]
    fn late_repeats_skip_reopen_and_undo() -> Result<()> {
        let (_dir, p, cfg, s, lists) = setup()?;
        let list = lists[0].task_list_id();
        let today = jiff::ZonedDateTime::now().date();
        let late = today.checked_sub(17.days())?;
        let read = || task_items(&s, &lists);
        for (from_completion, skip_missed, delta) in [(false, false, -10), (true, false, 7), (false, true, 4)] {
            let flow = Workflow {
                repeat_days: 7,
                from_completion,
                skip_missed,
                ..Default::default()
            };
            let expected = today.checked_add(delta.days())?;
            assert_eq!(flow.next_date(late, today, false)?, expected);
            assert_eq!(flow.next_date(late, today, true)?, late.checked_add(7.days())?);
            let create = save_tasks(
                &p,
                &cfg,
                &[TaskAction::Create(
                    list,
                    TaskEdit {
                        title: Some("Collect".into()),
                        planned: Some(Some(late)),
                        ..Default::default()
                    },
                    flow,
                )],
            )?;
            let original = read()?.remove(0);
            let skip = TaskAction::Skip(Box::new(original.clone()));
            let skipped = save_tasks(&p, &cfg, std::slice::from_ref(&skip))?;
            assert!(save_tasks(&p, &cfg, &[skip]).is_err());
            let after = read()?;
            assert_eq!(after.len(), 1);
            assert_eq!(after[0].id(), original.id());
            assert_eq!(after[0].planned(), Some(late.checked_add(7.days())?));
            assert!(!after[0].finished());
            assert_eq!(after[0].task.activity[0].1, "Skipped occurrence");
            skipped.undo_local(&p)?;
            let finish =
                |r: TaskItem, done| save_tasks(&p, &cfg, &[TaskAction::Change(Box::new(r), TaskChange::SetDone(done))]);
            let completed = finish(read()?.remove(0), true)?;
            let rows = task_items(&Store::open(&p)?, &lists)?;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].planned(), Some(expected));
            assert_eq!(rows[1].workflow.repeat_days, 0);
            let reopen = finish(rows[1].clone(), false)?;
            let again = finish(read()?.into_iter().find(|r| r.id() == original.id()).unwrap(), true)?;
            assert_eq!(read()?.len(), 2);
            again.undo_local(&p)?;
            reopen.undo_local(&p)?;
            completed.undo_local(&p)?;
            assert_eq!(read()?[0].planned(), Some(late));
            create.undo_local(&p)?;
        }
        Ok(())
    }

    #[test]
    fn local_templates_and_atomic_subtree_undo() -> Result<()> {
        let (_dir, p, cfg, s, lists) = setup()?;
        let list = lists[0].task_list_id();
        let read = || task_items(&s, &lists);
        let project = Workflow {
            project: true,
            sequential: true,
            repeat_days: 7,
            ..Default::default()
        };
        let day: Date = "2027-01-01".parse()?;
        save_tasks(
            &p,
            &cfg,
            &[TaskAction::Create(
                list,
                TaskEdit {
                    title: Some("Prepare".into()),
                    planned: Some(Some(day)),
                    ..Default::default()
                },
                project,
            )],
        )?;
        let parent = read()?.remove(0);
        for (n, name) in ["Buy", "Cook"].iter().enumerate() {
            let fields = TaskEdit {
                title: Some(name.to_string()),
                order: Some(n as i64),
                parent: Some(Some(parent.task.binding.clone())),
                ..Default::default()
            };
            save_tasks(&p, &cfg, &[TaskAction::Create(list, fields, Workflow::default())])?;
        }
        let initial = read()?;
        let context = task_context(&initial, Timestamp::now());
        assert_eq!(context[0].next_action, Some(1));
        let mut deferred = initial.clone();
        deferred[1].task.start = Some(TaskDate::Day(jiff::ZonedDateTime::now().date().checked_add(1.day())?));
        let blocked = task_context(&deferred, Timestamp::now());
        assert!(blocked.iter().all(|c| !c.available));
        assert_eq!(blocked[0].next_action, None);
        assert_eq!(blocked[1].blocker, Some(TaskBlock::Deferred(1)));
        assert_eq!(blocked[2].blocker, Some(TaskBlock::Predecessor(1)));
        deferred.swap(1, 2);
        let reordered = task_context(&deferred, Timestamp::now());
        assert!(reordered[1].first_available && reordered[1].blocker.is_none());
        assert_eq!(reordered[2].blocker, Some(TaskBlock::Predecessor(1)));
        assert!(context[1].available && !context[2].available);
        let mut paused = initial.clone();
        paused[0].workflow.paused = true;
        paused[0].workflow.flagged = true;
        paused[0].task.deadline = Some(TaskDate::Day(day));
        paused[1].workflow.planned = Some(day.checked_add(1.day())?.to_string());
        paused[1].task.deadline = Some(TaskDate::Day(day.checked_add(1.day())?));
        let contexts = task_context(&paused, Timestamp::now());
        assert!(
            contexts
                .iter()
                .all(|c| !c.available && c.blocker == Some(TaskBlock::Paused(0)))
        );
        assert_eq!(contexts[1].flag_from, Some(0));
        assert_eq!(contexts[1].dates.plan, Some((day.checked_add(1.day())?, 1)));
        assert_eq!(contexts[2].dates.plan, Some((day, 0)));
        assert_eq!(contexts[1].dates.deadline.unwrap().1, 0);
        assert_eq!(contexts[0].next_due, None, "inherited deadline is already on the project");
        let mut nested = paused.clone();
        nested[1].task.deadline = Some(TaskDate::Day(day));
        nested[2].task.depth = 2;
        nested[2].task.deadline = Some(TaskDate::Time { local: day.at(10, 0, 0, 0), zone: None });
        let timed = task_context(&nested, Timestamp::now());
        assert_eq!(timed[0].next_due, Some(2), "timed deadline precedes end of day");
        assert_eq!(timed[1].next_due, Some(2));
        nested[2].task.done = true;
        assert_eq!(task_context(&nested, Timestamp::now())[0].next_due, None);
        assert!(paused[2].task.deadline.is_none() && !paused[2].workflow.flagged);
        paused[0].workflow.paused = false;
        paused[0].workflow.sequential = false;
        let parallel = task_context(&paused, Timestamp::now());
        assert!(parallel[1].first_available && parallel[2].available && !parallel[2].first_available);
        assert!(
            save_tasks(
                &p,
                &cfg,
                &[TaskAction::Change(Box::new(parent.clone()), TaskChange::Delete)]
            )
            .is_err()
        );
        let finish: Vec<_> = initial
            .iter()
            .map(|t| TaskAction::Change(Box::new(t.clone()), TaskChange::SetDone(true)))
            .collect();
        assert!(save_tasks(&p, &cfg, &finish[..1]).is_err());
        assert_eq!(read()?.len(), 3);
        let receipt = save_tasks(&p, &cfg, &finish)?;
        let next = read()?;
        assert_eq!(next.len(), 6);
        let new = next.iter().find(|r| r.workflow.repeat_days > 0).unwrap();
        assert_eq!(new.planned(), Some(day.checked_add(7.days())?));
        assert_eq!(
            next.iter()
                .filter(|r| r.task.parent.as_ref() == Some(&new.task.binding.uid) && !r.finished())
                .count(),
            2
        );
        receipt.undo_local(&p)?;
        assert_eq!(read()?.len(), 3);
        let mv = save_tasks(
            &p,
            &cfg,
            &[TaskAction::Move(Box::new(parent.clone()), lists[1].task_list_id())],
        )?;
        assert!(read()?.iter().all(|r| r.task.calendar == lists[1].id));
        mv.undo_local(&p)?;
        assert_eq!(read()?[0].id(), parent.id());
        let delete = TaskAction::Change(Box::new(initial[2].clone()), TaskChange::Delete);
        let deleted = save_tasks(&p, &cfg, std::slice::from_ref(&delete))?;
        assert_eq!(read()?.len(), 2);
        assert!(save_tasks(&p, &cfg, &[finish[1].clone(), delete]).is_err());
        assert!(!read()?[1].finished());
        deleted.undo_local(&p)?;
        assert_eq!(read()?.len(), 3);
        Ok(())
    }
    fn dav_config() -> Result<Config> {
        Ok(toml::from_str(
            r#"[[account]]
name = "work"
mail_enabled = false
tasks_enabled = true
[[account.identity]]
address = "test@example.org"
[account.imap]
host = "127.0.0.1"
user = "test"
[account.auth]
method = "password"
[account.cal]
url = "https://dav.example/"
"#,
        )?)
    }

    #[test]
    fn permission_loss_rolls_back_a_mixed_bulk_edit() -> Result<()> {
        let (_dir, p, _, s, local) = setup()?;
        let cfg = dav_config()?;
        let remote = "https://dav.example/shared/";
        let id = s.upsert_calendar("work", remote, "Work", "", false, false)?;
        s.set_calendar_components(id, "VTODO")?;
        for cal in [local[0].id, id] {
            let raw = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:t\nSUMMARY:Flat\nEND:VTODO\nEND:VCALENDAR";
            s.put_event(cal, "task", "v1", raw)?;
        }
        let lists = visible_calendars(&s, &cfg)?;
        let mut rows = task_items(&s, &lists)?;
        rows.sort_by_key(|r| r.task.calendar == id);
        assert_eq!(rows.len(), 2);
        let edits = rows
            .into_iter()
            .map(|r| TaskAction::Change(Box::new(r), TaskChange::SetDone(true)))
            .collect::<Vec<_>>();
        s.upsert_calendar("work", remote, "Work", "", true, false)?;
        let err = save_tasks(&p, &cfg, &edits).err().unwrap().to_string();
        assert!(err.contains("cannot edit"), "{err}");
        assert!(s.task_operations(None)?.is_empty());
        assert!(task_items(&s, &lists)?.iter().all(|r| !r.task.done));
        Ok(())
    }

    #[test]
    fn file_in_new_project_is_atomic_and_undoable_offline() -> Result<()> {
        let (_dir, p, _, s, local) = setup()?;
        let cfg = dav_config()?;
        let id = s.upsert_calendar("work", "https://dav.example/tasks/", "Work", "", false, false)?;
        s.set_calendar_components(id, "VTODO")?;
        for c in visible_calendars(&s, &cfg)?
            .into_iter()
            .filter(|c| c.id == local[0].id || c.id == id)
        {
            let create = TaskAction::Create(
                c.task_list_id(),
                TaskEdit {
                    title: Some("Call Alex".into()),
                    ..Default::default()
                },
                Workflow {
                    inbox: true,
                    ..Default::default()
                },
            );
            let rows = || task_items(&s, std::slice::from_ref(&c));
            let capture = save_tasks(&p, &cfg, &[create])?;
            let row = rows()?.pop().unwrap();
            let action = TaskAction::Edit(Box::new(row.clone()), TaskEdit::default(), row.workflow.clone());
            let receipt = save_tasks_in_project(&p, &cfg, std::slice::from_ref(&action), Some("Renewal"))?;
            let filed = rows()?;
            assert_eq!(filed.len(), 2);
            assert!(filed[0].workflow.project);
            assert_eq!(filed[1].task.parent.as_ref(), Some(&filed[0].task.binding.uid));
            assert!(!filed[1].workflow.inbox);
            assert!(save_tasks_in_project(&p, &cfg, &[action], Some("Stale")).is_err());
            assert_eq!(rows()?.len(), 2);
            receipt.undo(&p, &cfg)?;
            assert_eq!(rows()?.len(), 1);
            assert!(rows()?[0].workflow.inbox);
            capture.undo(&p, &cfg)?;
            assert!(rows()?.is_empty());
            assert!(s.task_operations(None)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn pending_dav_capture_survives_restart_and_undo() -> Result<()> {
        let (_dir, p, _, s, _) = setup()?;
        let cfg = dav_config()?;
        let id = s.upsert_calendar("work", "https://dav.example/tasks/", "Work", "", false, false)?;
        s.set_calendar_components(id, "VTODO")?;
        let lists: Vec<_> = visible_calendars(&s, &cfg)?
            .into_iter()
            .filter(|c| c.id == id)
            .collect();
        let list = lists[0].task_list_id();
        let when = Timestamp::now().checked_add(1.hour())?;
        let receipt = save_tasks(
            &p,
            &cfg,
            &[TaskAction::Create(
                list,
                TaskEdit {
                    title: Some("Draft".into()),
                    reminder: Some(Some(when)),
                    ..Default::default()
                },
                Workflow {
                    project: true,
                    assignment: Assignment::Delegated("Alex <alex@example.org>".into()),
                    ..Default::default()
                },
            )],
        )?;
        let reopened = Store::open_reader(&p)?;
        let rows = task_items(&reopened, &lists)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(Some(rows[0].id()), receipt.selected);
        assert!(rows[0].workflow.project);
        assert_eq!(rows[0].workflow.assignment.person(), Some("Alex <alex@example.org>"));
        let operations = s.task_operations(None)?;
        let draft = operations[0].draft.as_ref().unwrap();
        assert!(!draft.contains("project") && !draft.contains("Alex") && !draft.contains("alex@example.org"));
        let mut workflow = rows[0].workflow.clone();
        workflow.assignment = Assignment::Waiting("Sam".into());
        let change = save_tasks(&p, &cfg, &[TaskAction::Edit(Box::new(rows[0].clone()), TaskEdit::default(), workflow)])?;
        let after = s.task_operations(None)?;
        assert_eq!(after.len(), operations.len());
        assert_eq!(after[0].draft, operations[0].draft);
        assert_eq!(task_items(&s, &lists)?[0].workflow.assignment.person(), Some("Sam"));
        change.undo(&p, &cfg)?;
        assert_eq!(task_items(&s, &lists)?[0].workflow, rows[0].workflow);
        assert_eq!(task_alerts(&reopened, &lists[0], Timestamp::now(), when)?.len(), 1);
        receipt.undo(&p, &cfg)?;
        assert!(task_items(&s, &lists)?.is_empty());
        assert!(s.task_operations(None)?.is_empty());
        assert_eq!(Workflow::read(&s, &lists[0], &rows[0].task)?, Workflow::default());
        Ok(())
    }
    #[test]
    fn offline_drafts_use_the_latest_snapshot_and_undo_one_step_at_a_time() -> Result<()> {
        let (_dir, p, _, s, _) = setup()?;
        let cfg = dav_config()?;
        let id = s.upsert_calendar("work", "https://dav.example/tasks/", "Work", "", false, false)?;
        s.set_calendar_components(id, "VTODO")?;
        let lists = visible_calendars(&s, &cfg)?;
        let list = lists.iter().find(|c| c.id == id).unwrap().task_list_id();
        let create = save_tasks(
            &p,
            &cfg,
            &[TaskAction::Create(
                list,
                TaskEdit {
                    title: Some("Offline".into()),
                    ..Default::default()
                },
                Workflow::default(),
            )],
        )?;
        let row = || -> Result<_> { Ok(Box::new(task_items(&s, &lists)?.remove(0))) };
        let first = row()?;
        let done = save_tasks(
            &p,
            &cfg,
            &[TaskAction::Change(first.clone(), TaskChange::SetDone(true))],
        )?;
        assert!(row()?.task.done);
        assert!(save_tasks(&p, &cfg, &[TaskAction::Change(first, TaskChange::Delete)]).is_err());
        let delete = save_tasks(&p, &cfg, &[TaskAction::Change(row()?, TaskChange::Delete)])?;
        assert!(s.task_operations(None)?.is_empty());
        delete.undo(&p, &cfg)?;
        assert!(row()?.task.done);
        done.undo(&p, &cfg)?;
        assert!(!row()?.task.done);
        create.undo(&p, &cfg)?;
        assert!(s.task_operations(None)?.is_empty());
        Ok(())
    }

    #[test]
    fn offline_undo_of_a_synced_edit_queues_once_and_allows_older_undo() -> Result<()> {
        let (_dir, p, _, s, _) = setup()?;
        let cfg = dav_config()?;
        let id = s.upsert_calendar("work", "https://dav.example/tasks/", "Work", "", false, false)?;
        s.set_calendar_components(id, "VTODO")?;
        let lists = visible_calendars(&s, &cfg)?;
        let c = lists.iter().find(|c| c.id == id).unwrap();
        let older = save_tasks(
            &p,
            &cfg,
            &[TaskAction::Create(
                c.task_list_id(),
                TaskEdit {
                    title: Some("Earlier".into()),
                    ..Default::default()
                },
                Workflow::default(),
            )],
        )?;
        let raw = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:t\nSUMMARY:Remote\nEND:VTODO\nEND:VCALENDAR";
        s.put_event(id, "task", "rev1", raw)?;
        let row = task_items(&s, &lists)?
            .into_iter()
            .find(|r| r.task.summary == "Remote")
            .unwrap();
        let edit = save_tasks(
            &p,
            &cfg,
            &[TaskAction::Change(Box::new(row), TaskChange::SetDone(true))],
        )?;
        let op = s.task_operations(Some(c))?.pop().unwrap();
        assert!(s.claim_task(&op.id)?);
        s.put_event(id, "task", "rev2", op.draft.as_deref().unwrap())?;
        let obj = s.task_source(id, "task", "rev2", "t")?;
        s.accept_task(&op, c, "task", Some(&obj), "t")?;
        assert_eq!(edit.undo(&p, &cfg)?, [op.id]);
        older.undo(&p, &cfg)?;
        let remaining = s.task_operations(None)?;
        assert_eq!(remaining.len(), 1);
        assert!(s.is_task_undo(&remaining[0].id)?);
        assert_eq!(remaining[0].revision, "rev2");
        assert!(!task_items(&s, &lists)?[0].task.done);
        Ok(())
    }

    #[test]
    fn source_link_follows_a_move_only_in_its_own_account() -> Result<()> {
        let (_dir, _p, _cfg, s, _lists) = setup()?;
        let header = crate::store::parse_header(
            1,
            b"Subject: Demo\r\nMessage-ID: <same@example.org>\r\n\r\n",
            Some(4),
            80,
            0,
        );
        let mut rows = Vec::new();
        for (account, folder) in [("a", "Inbox"), ("b", "Inbox"), ("a", "Archive")] {
            let f = s.upsert_folder(account, folder, None, None, true)?;
            s.insert_headers(f, std::slice::from_ref(&header))?;
            rows.push(s.list(&[f])?.remove(0));
        }
        let source = MailSource::capture(&s, &rows[0])?;
        assert_eq!(source.resolve(&s)?.id, rows[0].id);
        s.retain_folders("a", &[rows[2].folder_id], &HashSet::new())?;
        assert_eq!(source.resolve(&s)?.id, rows[2].id);
        s.retain_folders("a", &[], &HashSet::new())?;
        assert!(source.resolve(&s).is_err());
        Ok(())
    }
}

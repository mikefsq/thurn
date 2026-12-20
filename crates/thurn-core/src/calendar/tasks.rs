//! One task service for the calendar sidebar, terminal UI and CLI.
use super::*;
use anyhow::ensure;
mod identity;
pub use identity::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskProvider { Local, CalDav }

impl Calendar {
    fn task_provider(&self) -> Option<TaskProvider> {
        let explicit = self.components.iter().any(|c| c.eq_ignore_ascii_case("VTODO"));
        if self.is_local() {
            return explicit.then_some(TaskProvider::Local);
        }
        if self.is_subscription() || self.details.component_status.is_some_and(|s| s != 404) {
            return None;
        }
        match self.details.service {
            Service::CalDav if explicit || (self.components.is_empty() && self.details.component_status == Some(404)) => Some(TaskProvider::CalDav),
            // Older cached collections have no discovery details.
            Service::Unknown if explicit && (self.url.starts_with("https://") || self.url.starts_with("http://")) => Some(TaskProvider::CalDav),
            _ => None,
        }
    }

    pub fn has_tasks(&self) -> bool { self.task_provider().is_some() }
    pub fn can_create_task(&self) -> bool { self.has_tasks() && self.can_add() }

    fn task_writer(&self, acct: &Account) -> Result<TaskProvider> {
        ensure!(acct.name == self.account, "Task account changed");
        if !self.is_local() {
            let connection = acct.cal.as_ref().filter(|c| c.enabled != Some(false))
                .context("The task connection is disabled.")?;
            ensure!(!connection.jmap, "Tasks are not supported on JMAP calendars without a separate task connection");
        }
        self.task_provider().context("This list does not support task edits")
    }
}

/// Preserve a day, a floating wall time or a named zone independently of
/// the machine displaying the task. UTC is represented by the zone "UTC".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskDate {
    Day(Date),
    Time { local: DateTime, zone: Option<String> },
}

impl TaskDate {
    fn read(p: &Prop) -> Option<Self> {
        let value = p.value.trim();
        if value.len() == 8 || p.param("VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE")) {
            return Date::strptime("%Y%m%d", value).ok().map(Self::Day);
        }
        let (value, zone) = match value.strip_suffix('Z') {
            Some(v) => (v, Some("UTC".into())),
            None => (value, p.param("TZID").map(str::to_owned)),
        };
        Some(Self::Time { local: DateTime::strptime("%Y%m%dT%H%M%S", value).ok()?, zone })
    }
}

#[derive(Clone, Debug)]
pub struct Task {
    pub calendar: i64,
    pub binding: TaskBinding,
    pub revision: String,
    pub summary: String,
    pub description: String,
    pub start: Option<TaskDate>,
    pub planned: Option<Date>,
    pub deadline: Option<TaskDate>,
    pub done: bool,
    pub cancelled: bool,
    pub priority: u8,
    blocked: Option<&'static str>,
    shared_resource: bool,
}

const RECURRING: &str = "Cannot change a single occurrence of a recurring task yet. Use the provider’s task editor.";
const AMBIGUOUS: &str = "Missing or ambiguous task ID. Cannot safely change this task.";
const CANCELLED: &str = "Cancelled tasks cannot be completed or reopened.";

fn recurring(t: &Component) -> bool {
    ["RRULE", "RDATE", "EXRULE", "EXDATE", "RECURRENCE-ID"].iter().any(|p| t.get(p).is_some())
}

fn state(t: &Component) -> (bool, bool) {
    let status = |value: &str| t.all("STATUS").any(|p| p.value.trim().eq_ignore_ascii_case(value));
    let cancelled = status("CANCELLED");
    let complete = status("COMPLETED") || t.all("COMPLETED").any(|p| !p.value.trim().is_empty())
        || t.all("PERCENT-COMPLETE").any(|p| p.value.trim().parse::<u8>() == Ok(100));
    (complete && !cancelled, cancelled)
}

impl Task {
    /// Project the deadline for display without changing the stored date.
    pub fn due(&self) -> Option<CalendarTime> {
        let when = match self.deadline.as_ref()? {
            TaskDate::Day(day) => When::date(*day)?,
            TaskDate::Time { local, zone: name } => {
                let tz = name.as_deref().map(zone).unwrap_or(Tz::LOCAL);
                When::At(tz.resolve(*local)?, tz)
            }
        };
        Some(in_tz(when, Tz::LOCAL))
    }

    pub fn due_has_time(&self) -> bool { matches!(self.deadline, Some(TaskDate::Time { .. })) }

    pub fn check_change(&self, cal: &Calendar, change: TaskChange) -> Result<()> {
        ensure!(cal.id == self.calendar && cal.task_list_id() == self.binding.list, "Task list changed");
        ensure!(cal.has_tasks(), "This list does not support task edits");
        if let Some(reason) = self.blocked { bail!(reason); }
        ensure!(!self.revision.trim().is_empty() && self.revision.trim() != "*", "Missing task revision. Sync the list before editing.");
        match change {
            TaskChange::SetDone(_) => {
                ensure!(!self.cancelled, CANCELLED);
                ensure!(cal.allowed(cal.details.rights.edit), "You cannot edit tasks in this list.");
            }
            TaskChange::Delete => {
                ensure!(cal.allowed(cal.details.rights.remove), "You cannot remove tasks from this list.");
                ensure!(!self.shared_resource || cal.allowed(cal.details.rights.edit), "Removing one task from this resource also requires edit access.");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskChange { SetDone(bool), Delete }

/// List incomplete tasks by deadline before completed tasks. Detect siblings
/// across the whole list, including detached exceptions in separate resources.
pub fn tasks(calendars: &[Calendar], objects: &[Object]) -> Vec<Task> {
    use std::collections::HashMap;
    let lists: HashMap<_, _> = calendars.iter().map(|c| (c.id, c.task_list_id())).collect();
    let mut out = Vec::new();
    let mut seen = HashMap::new();
    for o in objects {
        let Some(&list) = lists.get(&o.calendar) else { continue };
        let shared_resource = o.ical.children.iter().filter(|c| c.name != "VTIMEZONE").count() > 1;
        for t in o.ical.children_named("VTODO") {
            let binding = TaskBinding::from_component(list, &o.url, t);
            let entry = seen.entry((list, binding.uid.clone())).or_insert((0, false));
            entry.0 += 1;
            entry.1 |= recurring(t);
            let (done, cancelled) = state(t);
            out.push(Task {
                calendar: o.calendar, binding, revision: o.etag.clone(),
                summary: Some(t.text("SUMMARY")).filter(|x| !x.trim().is_empty()).unwrap_or_else(|| "(no title)".into()),
                description: t.text("DESCRIPTION"),
                start: t.get("DTSTART").and_then(TaskDate::read),
                planned: None,
                deadline: t.get("DUE").and_then(TaskDate::read),
                done, cancelled, shared_resource,
                blocked: (t.all("UID").count() != 1).then_some(AMBIGUOUS),
                priority: t.text("PRIORITY").parse().unwrap_or(0),
            });
        }
    }
    for t in &mut out {
        let (count, series) = seen[&(t.binding.list, t.binding.uid.clone())];
        if series { t.blocked = Some(RECURRING); }
        else if count != 1 || t.binding.uid.trim().is_empty() { t.blocked = Some(AMBIGUOUS); }
    }
    out.sort_by_cached_key(|t| (t.done || t.cancelled, t.due().map(|d| d.instant.as_second()).unwrap_or(i64::MAX), t.summary.to_lowercase()));
    out
}

pub async fn create_task(acct: &Account, paths: &Paths, cal: &Calendar, summary: &str, due: Option<Date>) -> Result<String> {
    let provider = cal.task_writer(acct)?;
    cal.require_add(true)?;
    let current = calendars(&Store::open_reader(paths)?)?.into_iter()
        .find(|c| c.id == cal.id && c.task_list_id() == cal.task_list_id()).context("Task list changed")?;
    current.require_add(true)?;
    let cal = &current;
    let uid = crate::ids::new_uid();
    let mut t = Component::new("VTODO");
    t.set_text("UID", &uid);
    t.set_text("SUMMARY", summary.trim());
    t.set_raw("DTSTAMP", &[], &stamp_now());
    t.set_raw("CREATED", &[], &stamp_now());
    t.set_raw("STATUS", &[], "NEEDS-ACTION");
    if let Some(d) = due {
        t.set_raw("DUE", &[("VALUE", "DATE")], &d.strftime("%Y%m%d").to_string());
    }
    let mut root = Component::calendar();
    root.children.push(t);
    match provider {
        TaskProvider::Local => local_pim::save_event(paths, cal, None, &root),
        TaskProvider::CalDav => backend::insert_dav(acct, paths, cal, &mut root, &uid, false).await,
    }
}

fn set_completion(t: &mut Component, done: bool) -> Result<()> {
    ensure!(!state(t).1, CANCELLED);
    let now = stamp_now();
    for (key, value) in [
        ("STATUS", if done { "COMPLETED" } else { "NEEDS-ACTION" }),
        ("PERCENT-COMPLETE", if done { "100" } else { "0" }),
        ("COMPLETED", if done { &now } else { "" }),
        ("DTSTAMP", &now),
        ("LAST-MODIFIED", &now),
    ] {
        ensure!(t.all(key).count() <= 1, "Cannot safely edit a task with duplicate {key} fields.");
        if value.is_empty() {
            t.remove(key);
        } else if let Some(p) = t.props.iter_mut().find(|p| p.name == key) {
            p.value = value.into();
            if matches!(key, "COMPLETED" | "DTSTAMP" | "LAST-MODIFIED") {
                // A UTC timestamp cannot also carry a local zone or DATE type.
                p.params.retain(|(k, v)| k != "TZID" && (k != "VALUE" || v.eq_ignore_ascii_case("DATE-TIME")));
            }
        } else {
            t.set_raw(key, &[], value);
        }
    }
    Ok(())
}

/// A missing replacement means the selected task was the last item.
fn replacement(cal: &Calendar, o: &Object, task: &Task, change: TaskChange) -> Result<Option<Component>> {
    task.check_change(cal, change)?;
    let mut root = o.ical.clone();
    let mut matches = root.children.iter().enumerate()
        .filter(|(_, c)| c.name == "VTODO" && c.all("UID").any(|u| u.text() == task.binding.uid));
    let (i, t) = matches.next().context("Task no longer exists")?;
    ensure!(matches.next().is_none() && t.all("UID").count() == 1, AMBIGUOUS);
    ensure!(!recurring(t), RECURRING);
    ensure!(TaskBinding::from_component(cal.task_list_id(), &o.url, t) == task.binding
        && o.calendar == cal.id && o.etag == task.revision, "Task changed. Refresh the list.");
    if !cal.is_local() {
        // Do not rewrite scheduling parameters or accidentally send invitations
        // when changing a task inside a scheduling resource.
        ensure!(!root.children.iter().any(|c| c.get("ORGANIZER").is_some() || c.get("ATTENDEE").is_some()),
            "Edit scheduled tasks in the provider’s calendar to avoid sending unintended updates.");
    }
    match change {
        TaskChange::SetDone(done) => set_completion(&mut root.children[i], done)?,
        TaskChange::Delete => {
            root.children.remove(i);
            if root.children.iter().all(|c| c.name == "VTIMEZONE") { return Ok(None); }
            ensure!(cal.allowed(cal.details.rights.edit), "Removing one task from this resource also requires edit access.");
        }
    }
    Ok(Some(root))
}

pub async fn change_task(acct: &Account, paths: &Paths, cal: &Calendar, task: &Task, change: TaskChange) -> Result<()> {
    task.check_change(cal, change)?;
    let provider = cal.task_writer(acct)?;
    let (current, o) = {
        let store = Store::open_reader(paths)?;
        let current = calendars(&store)?.into_iter().find(|c| c.id == cal.id).context("Task list was removed")?;
        ensure!(current.task_writer(acct)? == provider, "Task service changed");
        let o = store.task_source(current.id, &task.binding.provider_id, &task.revision, &task.binding.uid)?;
        (current, o)
    };
    let root = replacement(&current, &o, task, change)?;
    match (provider, root) {
        (TaskProvider::Local, Some(root)) => local_pim::save_event(paths, &current, Some(&o), &root).map(drop),
        (TaskProvider::Local, None) => local_pim::delete_event(paths, &current, &o),
        (TaskProvider::CalDav, None) => Backend::CalDav.remove(acct, paths, &current, &o).await,
        (TaskProvider::CalDav, Some(root)) => {
            let c = client(acct, paths).await?;
            if change == TaskChange::Delete { backend::check_remove(&c, acct, &current).await?; }
            let data = root.to_string();
            let etag = c.put(Kind::Calendars, &o.url, &data, Some(&o.etag)).await?;
            store_after_put(&c, paths, &current, &o.url, etag, &data).await
        }
    }
}

#[cfg(test)]
mod tests;

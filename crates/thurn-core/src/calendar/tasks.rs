//! One task service for the calendar sidebar, terminal UI and CLI.
use super::*;
use anyhow::ensure;
pub(super) mod native;
pub(super) mod queue;
mod transfer;
pub use transfer::move_tasks;
pub use native::graph_tree::set_task_hierarchy;
pub use queue::*;
mod outline;
pub use outline::*;
mod identity;
mod workspace;
mod schedule;
pub use workspace::*;
pub use identity::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskProvider { Local, CalDav, Native(Service) }

pub fn task_service(a:&Account) -> Option<Service> {
    use crate::config::Provider;
    if a.name == LOCAL_PIM {return Some(Service::Local)}
    if !a.tasks_enabled() {return None}
    Some(match a.oauth_provider() {
        Some(Provider::Google) if google_dav(a) => Service::GoogleTasks,
        Some(Provider::Microsoft) if a.cal.as_ref().is_none_or(|c| c.url.is_none()) => Service::GraphTasks,
        _ if a.fastmail_server() => Service::CalDav,
        _ if a.jmap_calendars() || (a.jmap.is_some() && a.cal.as_ref().is_none_or(|c| c.url.is_none())) => Service::JmapTasks,
        _ => Service::CalDav,
    })
}

impl Service {
    pub fn native_tasks(self)->bool { matches!(self,Service::GraphTasks|Service::GoogleTasks|Service::JmapTasks) }
}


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
            s if s.native_tasks() && explicit => Some(TaskProvider::Native(s)),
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
            ensure!(!acct.jmap_calendars() || acct.tasks_enabled(),"Tasks are not supported on JMAP calendars without a separate task connection");
            let service = task_service(acct).context("The task connection is disabled.")?;
            ensure!(self.details.service == service || (self.details.service == Service::Unknown && service == Service::CalDav),"Task service changed");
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
    pub depth: usize,
    pub parent: Option<String>,
    pub hierarchy_issue: Option<&'static str>,
    pub order: Option<i64>,
    position:String,
    pub categories: Vec<String>,
    pub alarms: Vec<Component>,
    pub repeat_rule:Option<String>,
    pub exceptions:Vec<String>,
    schedule:Option<Box<schedule::Schedule>>,
    pub modified:Option<Timestamp>,
    pub activity:Vec<(Timestamp,String)>,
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

pub(crate) fn task_parent(t:&Component) -> Option<String> { outline::parent(t) }
pub(crate) fn task_status(t:&Component) -> &'static str {
    match state(t) { (true,_)=>"completed", (_,true)=>"cancelled", _=>"open" }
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

    pub fn changed(&self) -> Option<Timestamp> {
        self.modified.max(self.activity.first().map(|(at,_)|*at))
    }

    pub fn can_edit_series(&self, cal:&Calendar) -> bool {
        cal.details.service == Service::GraphTasks && self.repeat_rule.is_some() && self.exceptions.is_empty()
            && self.blocked == Some("Edit this task in its native app.")
            && self.for_edit(cal, Some(&TaskEdit { repeat: Some("none".into()), ..Default::default() }))
                .is_ok_and(|task| task.check_change(cal, TaskChange::SetDone(self.done)).is_ok())
    }

    // Only an explicit whole-series rule change may lift the Graph guard.
    // Completion, deletion and ordinary edits remain protected.
    fn for_edit(&self, cal:&Calendar, edit:Option<&TaskEdit>) -> Result<std::borrow::Cow<'_, Self>> {
        if cal.details.service==Service::GraphTasks && self.repeat_rule.is_some() && self.exceptions.is_empty()
            && let Some(fields)=edit && fields.repeat.is_some() {
            ensure!(*fields==TaskEdit { repeat: fields.repeat.clone(), ..Default::default() }
                && self.blocked==Some("Edit this task in its native app."), "Change the series rule separately");
            let mut series=self.clone();
            series.blocked=None;
            Ok(std::borrow::Cow::Owned(series))
        } else { Ok(std::borrow::Cow::Borrowed(self)) }
    }

    pub fn pending_action(&self) -> Option<&str> {
        self.binding.provider_id.strip_prefix("pending:")?;
        self.revision.strip_prefix("pending:")?.split_once(':').map(|p|p.0)
    }

    pub fn check_edit(&self, cal: &Calendar) -> Result<()> {
        self.check_access(cal, false)
    }

    pub fn check_change(&self, cal: &Calendar, change: TaskChange) -> Result<()> {
        self.check_access(cal, change == TaskChange::Delete)?;
        ensure!(change == TaskChange::Delete || !self.cancelled, CANCELLED);
        Ok(())
    }

    fn check_access(&self, cal: &Calendar, deleting: bool) -> Result<()> {
        ensure!(cal.id == self.calendar && cal.task_list_id() == self.binding.list, "Task list changed");
        ensure!(cal.has_tasks(), "This list does not support task edits");
        if let Some(reason) = self.blocked { bail!(reason); }
        ensure!(!self.revision.trim().is_empty() && self.revision.trim() != "*", "Missing task revision. Sync the list before editing.");
        if deleting {
            ensure!(cal.allowed(cal.details.rights.remove), "You cannot remove tasks from this list.");
            ensure!(!self.shared_resource || cal.allowed(cal.details.rights.edit), "Removing one task from this resource also requires edit access.");
        } else {
            ensure!(cal.allowed(cal.details.rights.edit), "You cannot edit tasks in this list.");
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
    let lists: HashMap<_, _> = calendars.iter().filter(|c|c.has_tasks()).map(|c| (c.id, (c.task_list_id(), c.details.service == Service::GraphTasks))).collect();
    let mut out = Vec::new();
    let mut seen = HashMap::new();
    let mut overrides=HashMap::new();
    for o in objects {
        let Some(&(list, graph)) = lists.get(&o.calendar) else { continue };
        let shared_resource = o.ical.children.iter().filter(|c| c.name != "VTIMEZONE").count() > 1;
        for t in o.ical.children_named("VTODO") {
            let binding = TaskBinding::in_object(list, o, t);
            let entry = seen.entry((list, binding.uid.clone())).or_insert((0, false));
            entry.0 += 1;
            entry.1 |= recurring(t);
            if let Some(r)=t.get("RECURRENCE-ID") {
                overrides.entry((list,binding.uid.clone())).or_insert_with(Vec::new).push((t,r));
            }
            let (done, cancelled) = state(t);
            out.push(Task {
                calendar: o.calendar, binding, revision: o.etag.clone(),
                summary: Some(t.text("SUMMARY")).filter(|x| !x.trim().is_empty()).unwrap_or_else(|| "(no title)".into()),
                description: t.text("DESCRIPTION"),
                start: t.get("DTSTART").and_then(TaskDate::read),
                planned: t.get("X-THURN-PLANNED-V1").and_then(TaskDate::read).and_then(|d| if let TaskDate::Day(day) = d { Some(day) } else { None }),
                depth: 0, parent: outline::parent(t), hierarchy_issue: outline::invalid_parent(t, graph),
                position:t.text("X-THURN-POSITION"),
                order: t.text("X-APPLE-SORT-ORDER").parse().ok(),
                categories: t.all("CATEGORIES").map(Prop::text).collect(),
                alarms: t.children_named("VALARM").cloned().collect(),
                modified:["LAST-MODIFIED","COMPLETED","DTSTAMP","CREATED"].into_iter()
                    .find_map(|k|t.get(k).and_then(when_of).and_then(|at|Timestamp::from_second(at).ok())),
                activity:Vec::new(),
                schedule:if recurring(t) || t.get("X-THURN-GRAPH-REPEAT").is_some(){schedule::Schedule::read(t)}else{None},
                exceptions:t.props.iter().filter_map(|p|{
                    if p.name=="X-THURN-REPEAT-INFO"{return Some(p.text());}
                    let kind=match p.name.as_str(){
                        "EXDATE"=>"Excluded", "EXRULE"=>"Exclusion rule", "RDATE"=>"Added",
                        "RECURRENCE-ID"=>"Changed occurrence", _=>return None,
                    };
                    Some(format!("{kind} · {}",p.value))
                }).collect(),
                repeat_rule:t.get("RRULE").map(|p|p.value.clone()).or_else(||{
                    if graph {
                        t.get("X-THURN-GRAPH-REPEAT").and_then(|p|serde_json::from_str(&p.text()).ok()).as_ref().and_then(crate::graph_calendar::rrule_of)
                    }else{None}
                }),
                deadline: t.get("DUE").and_then(TaskDate::read),
                done, cancelled, shared_resource,
                blocked: (o.url.starts_with("pending:") && o.etag.is_empty()).then_some("Pending change. Review it with calendar task-queue.").or_else(|| (t.all("UID").count() != 1).then_some(AMBIGUOUS))
                    .or_else(|| t.get("X-THURN-READONLY").map(|_| "Edit this task in its native app.")),
                priority: t.text("PRIORITY").parse().unwrap_or(0),
            });
        }
    }
    for t in &mut out {
        let (count, series) = seen[&(t.binding.list, t.binding.uid.clone())];
        if series {
            t.blocked = Some(RECURRING);
            if t.binding.recurrence_id.is_none() && count>1
                && let Some(extra)=overrides.get(&(t.binding.list,t.binding.uid.clone())){
                if extra.len()>100 {t.schedule=None;}
                for (item,r) in extra.iter().take(100){
                    t.exceptions.push(format!("Changed occurrence · {}",r.value));
                    if t.schedule.as_mut().and_then(|s|s.exception(item)).is_none(){t.schedule=None;}
                }
            }
        }
        else if count != 1 || t.binding.uid.trim().is_empty() { t.blocked = Some(AMBIGUOUS); }
    }
    out.sort_by_cached_key(|t| (t.done || t.cancelled, t.due().map(|d| d.instant.as_second()).unwrap_or(i64::MAX), t.summary.to_lowercase()));
    outline::outline(&mut out);
    out
}

pub async fn create_task(acct: &Account, paths: &Paths, cal: &Calendar, summary: &str, due: Option<Date>) -> Result<String> {
    add_task(acct,paths,cal,&TaskEdit {title:Some(summary.into()), deadline:due.map(|d| Some(TaskDate::Day(d))),..Default::default()}).await
}

pub async fn add_task(acct:&Account, paths:&Paths, cal:&Calendar, edit:&TaskEdit) -> Result<String> {
    create_or_queue(acct,paths,cal,edit,false).await
}

pub async fn create_or_queue(acct:&Account,paths:&Paths,cal:&Calendar,edit:&TaskEdit,offline:bool)->Result<String>{
    let provider = cal.task_writer(acct)?;
    cal.require_add(true)?;
    let current = calendars(&Store::open_reader(paths)?)?.into_iter()
        .find(|c| c.id == cal.id && c.task_list_id() == cal.task_list_id()).context("Task list changed")?;
    current.require_add(true)?;
    let cal = &current;
    let (uid,root) = new_task_resource(&Store::open_reader(paths)?,cal,edit)?;
    match provider {
        TaskProvider::Local => local_pim::save_event(paths, cal, None, &root),
        _ => queue::submit(acct,paths,cal,&uid,None,Some(&root),offline).await,
    }
}

fn new_task_resource(store:&Store, cal:&Calendar,edit:&TaskEdit)->Result<(String,Component)>{
    ensure!(edit.title.is_some(),"Enter a task title");
    let uid = crate::ids::new_uid();
    let mut t = Component::new("VTODO");
    t.set_text("UID", &uid);
    edit.apply(store,cal,&mut t)?;
    t.set_raw("DTSTAMP", &[], &stamp_now());
    t.set_raw("CREATED", &[], &stamp_now());
    t.set_raw("STATUS", &[], "NEEDS-ACTION");
    let mut root = Component::calendar();
    root.children.push(t);
    Ok((uid,root))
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
fn checked_root(cal: &Calendar, o: &Object, task: &Task, change: TaskChange) -> Result<Component> {
    task.check_access(cal, change == TaskChange::Delete)?;
    let root = o.ical.clone();
    let mut matches = root.children.iter().enumerate()
        .filter(|(_, c)| c.name == "VTODO" && c.all("UID").any(|u| u.text() == task.binding.uid));
    let (_, t) = matches.next().context("Task no longer exists")?;
    ensure!(matches.next().is_none() && t.all("UID").count() == 1, AMBIGUOUS);
    ensure!(!recurring(t), RECURRING);
    ensure!(TaskBinding::in_object(cal.task_list_id(), o, t) == task.binding
        && o.calendar == cal.id && o.etag == task.revision, "Task changed. Refresh the list.");
    if !cal.is_local() {
        // Do not rewrite scheduling parameters or accidentally send invitations
        // when changing a task inside a scheduling resource.
        ensure!(!root.children.iter().any(|c| c.get("ORGANIZER").is_some() || c.get("ATTENDEE").is_some()),
            "Edit scheduled tasks in the provider’s calendar to avoid sending unintended updates.");
    }
    Ok(root)
}

fn replacement(cal: &Calendar, o: &Object, task: &Task, change: TaskChange) -> Result<Option<Component>> {
    let mut root = checked_root(cal,o,task,change)?;
    let i = root.children.iter().position(|t| t.name == "VTODO" && t.text("UID") == task.binding.uid).unwrap();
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
    update_task(acct,paths,cal,task,change,None,false).await
}

pub async fn edit_task(acct:&Account,paths:&Paths,cal:&Calendar,task:&Task,edit:&TaskEdit) -> Result<()> {
    update_task(acct,paths,cal,task,TaskChange::SetDone(task.done),Some(edit),false).await
}

pub async fn update_task(acct:&Account, paths:&Paths, cal:&Calendar, task:&Task, change:TaskChange, edit:Option<&TaskEdit>,offline:bool) -> Result<()> {
    let checked = task.for_edit(cal, edit)?;
    let task = checked.as_ref();
    if edit.is_some() { task.check_edit(cal)?; } else { task.check_change(cal, change)?; }
    let provider = cal.task_writer(acct)?;
    let (current, o) = {
        let store = Store::open_reader(paths)?;
        let current = calendars(&store)?.into_iter().find(|c| c.id == cal.id).context("Task list was removed")?;
        ensure!(current.task_writer(acct)? == provider, "Task service changed");
        let o = store.editable_task(&current, task)?;
        (current, o)
    };
    let root = if let Some(edit) = edit {
        let mut root = checked_root(&current,&o,task,change)?;
        let item = root.children.iter_mut().find(|t| t.name == "VTODO" && t.text("UID") == task.binding.uid).unwrap();
        edit.apply(&Store::open_reader(paths)?,&current,item)?;
        Some(root)
    } else { replacement(&current, &o, task, change)? };
    match (provider, root) {
        (TaskProvider::Local, root) => local_pim::write(paths, |s| {
            if edit.is_none() && change == TaskChange::Delete {
                ensure!(!s.has_task_children(current.id, &task.binding.uid)?,
                    "This task has children. Move or delete them first.");
            }
            match root {
                Some(r) => local_pim::put(s, &current, Some(&o), &r).map(drop),
                None => local_pim::remove(s, &current, &o),
            }
        }),
        (_,root) => queue::submit(acct,paths,&current,&task.binding.uid,Some(&o),root.as_ref(),offline).await.map(drop),
    }
}



/// The source subtree and destination are checked in the same transaction.
/// Never split a resource containing other objects just to perform a move.
pub fn move_local_tasks(paths:&Paths,from:&Calendar,to:&Calendar,root:&Task)->Result<()>{
    local_pim::write(paths,|s|move_local_tree(s,from,to,root,&mut TaskReceipt::default()))
}

fn move_local_tree(store:&Store,from:&Calendar,to:&Calendar,root:&Task,receipt:&mut TaskReceipt)->Result<()>{
    ensure!(from.is_local() && to.is_local() && from.id!=to.id,"Choose two distinct local lists");
    to.require_add(true)?;
    store.transaction(|s|{
        let current=calendars(s)?;
        for c in [from,to] {
            ensure!(current.iter().any(|k|k.id==c.id && k.task_list_id()==c.task_list_id() && k.has_tasks()),"List changed");
        }
        let lists=std::slice::from_ref(from);
        let rows=tasks(lists,&lookup(s,lists,Lookup::Tasks)?);
        let index=rows.iter().position(|t|t.binding==root.binding && t.revision==root.revision).context("Task changed")?;
        let branch=&rows[index..];
        let mut moved=std::collections::HashSet::new();
        for (i,t) in branch.iter().enumerate(){
            if i>0 && t.depth<=branch[0].depth{break}
            t.check_change(from,TaskChange::Delete)?;
            ensure!(!t.shared_resource,"Cannot move a task sharing a resource");
            let mut o=s.task_source(from.id,&t.binding.provider_id,&t.revision,&t.binding.uid)?;
            let before=o.clone();
            if i==0 && t.parent.is_some(){
                let item=o.ical.children.iter_mut().find(|c|c.name=="VTODO").context("Missing task")?;
                TaskEdit{parent:Some(None),..Default::default()}.apply(s,from,item)?;
            }
            ensure!(moved.insert(&t.binding.uid),"Repeated task in tree");
            s.move_task_row(to.id,&o,&t.binding)?;
            let url=format!("local-task:{}",t.binding.id);
            let after=local_pim::revision(s,to,&url)?.context("Missing moved task")?;
            receipt.local.push((from.clone(),before.url.clone(),Some(before),None));
            receipt.local.push((to.clone(),url,None,Some(after)));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests;

//! Task form. The fields live here, the window only shows them.
use super::*;
mod availability;
use slint::LogicalPosition as Point;
use crate::ui::tasks::{TaskDateField, TaskEditor, TaskForm, TaskLine, TaskPicker};
use dates::{date, date_text, reminder, repeat_preview, shown_date};
use jiff::tz::TimeZone;
use slint::{ComponentHandle, SharedString};
use std::collections::BTreeMap;
use thurn_pim::calendar::MailSource;

const PRIORITIES: [&str; 10] = ["None", "1 · Highest", "2 · High", "3 · High", "4 · High", "5 · Normal", "6 · Low", "7 · Low", "8 · Low", "9 · Lowest"];
const SERIES: [&str; 5] = ["None", "Daily", "Weekly", "Monthly", "Yearly"];
const REPEAT: &str = "Repeat every (days)";
const REVIEW: &str = "Review every (days)";
const MISSING_PERSON: &str = "Enter a name or email, or choose Me.";
const NO_PROJECT: &str = "Choose Project…";

#[derive(Default)]
struct Field { text: String, initial: String, mixed: bool, touched: bool, enabled: bool }

#[derive(Clone)]
struct Jump { list: String, id: String }

pub struct Form {
    model: Rc<Model>,
    rows: Vec<TaskItem>,
    fields: BTreeMap<&'static str, Field>,
    notes: String,
    initial_notes: String,
    person: SharedString,
    person_request: Option<Rc<()>>,
    lists: Vec<Calendar>,
    list: Option<usize>,
    parents: Vec<cal::TaskBinding>,
    parent: usize,
    original_parent: usize,
    parent_uid: Option<String>,
    repair: Option<&'static str>,
    destination: Option<picker::Destination>,
    tag_edits: organize::Edits,
    /// Tags shown as chips, and text still in the entry.
    committed: Vec<String>,
    typed: String,
    known: std::collections::BTreeSet<String>,
    suggestions: Vec<String>,
    mode: usize,
    paused: bool,
    inbox: bool,
    from_done: usize,
    source: Option<MailSource>,
    hints: capture::Hints,
    flag_new: bool,
    quote: Option<(bool, String)>,
    series_rule: Option<usize>,
    custom: HashSet<&'static str>,
    timed: bool,
    schedule: Option<availability::Schedule>,
    block: Option<cal::WorkBlock>,
    estimate: Option<u16>,
    meeting: Option<cal::MeetingDeadline>,
    twelve_hour: bool,
    writable: bool,
    lines: Vec<Option<Jump>>,
    /// Parts that change only with the list or never.
    view: TaskForm,
}

fn split_tags(text: &str) -> impl Iterator<Item = String> { text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned) }

fn date_label(f: &Field, reminder: bool, twelve: bool) -> SharedString {
    if f.mixed && !f.touched { return "Mixed · unchanged".into(); }
    let today = jiff::Zoned::now().date();
    match shown_date(&f.text, reminder) {
        None => "Choose date…".into(),
        Some(TaskDate::Day(day)) => dates::relative(day, today).into(),
        Some(TaskDate::Time { local, zone }) => {
            let mut label = format!("{}  {}", dates::relative(local.date(), today), local.strftime(if twelve { "%-I:%M %p" } else { "%H:%M" }));
            if let Some(name) = zone && TimeZone::system().iana_name() != Some(name.as_str()) {
                label.push(' ');
                label.push_str(&name);
            }
            label.into()
        }
    }
}

impl Form {
    fn is_new(&self) -> bool { self.rows.is_empty() }

    fn destination_fixed(&self) -> bool {
        self.parent > 0 || matches!(self.destination, Some(picker::Destination::Existing(Some(_)) | picker::Destination::Create(_)))
    }
    /// True if the text changed.
    fn set(&mut self, name: &str, text: &str) -> bool {
        let Some(f) = self.fields.get_mut(name) else { return false };
        let clear = f.mixed && !f.touched && text.is_empty();
        if f.text == text && !clear { return false; }
        if matches!(name, "Planned" | "Deadline" | "Start") {
            self.schedule = None;
            self.view.availability = Default::default();
            if name == "Planned" { self.block = None; }
            if name == "Deadline" { self.meeting = None; }
        }
        f.text = text.into();
        f.touched = true;
        true
    }

    fn value(&self, k: &str) -> Option<String> {
        let f = self.fields.get(k)?;
        let explicit = f.mixed && f.touched || k == "Title" && self.is_new();
        (explicit || f.text != f.initial).then(|| f.text.trim().to_owned())
    }

    fn days(&self, name: &str) -> u16 { self.fields.get(name).and_then(|f| f.text.parse().ok()).unwrap_or(0) }

    fn interval(&self, name: &str) -> i32 {
        if self.custom.contains(name) { return 4; }
        [0, 1, 7, 14].iter().position(|v| *v == self.days(name)).unwrap_or(4) as i32
    }

    /// A new task can follow a project to any writable list. Existing tasks
    /// require an explicit move before a parent in another list can be used.
    pub(super) fn accepts_project(&self, list: &Calendar) -> bool {
        list.task_capabilities().is_some_and(|c| c.hierarchy) && if self.is_new() {
            list.can_create_task()
        } else {
            self.list.and_then(|i| self.lists.get(i)).is_some_and(|l| l.id == list.id)
        }
    }

    pub(super) fn assignment_data(&self, project: bool) -> Option<(Option<&Calendar>, Vec<Vec<String>>)> {
        let chosen = self.list.and_then(|i| self.lists.get(i));
        if project && self.is_new() {
            return self.view.project_enabled.then(|| (chosen.filter(|c| self.accepts_project(c)), vec![]));
        }
        let list = chosen?;
        let supports = |c: &Calendar| c.task_capabilities().is_some_and(|a| if project { a.hierarchy } else { a.categories });
        if !supports(list) || self.rows.iter().any(|r| {
            self.lists.iter().find(|c| c.id == r.task.calendar)
                .is_none_or(|c| !supports(c) || r.task.check_edit(c).is_err() || project && list.id != c.id)
        }) { return None; }
        let values = if self.is_new() { vec![self.assigned_tags(None)] } else { self.rows.iter().map(|r| self.assigned_tags(Some(r))).collect() };
        Some((Some(list), values))
    }

    pub(super) fn contains_branch(&self, m: &Model, i: usize) -> bool {
        std::iter::successors(Some(i), |&n| m.context[n].parent)
            .any(|n| self.rows.iter().any(|r| r.task.binding.id == m.items[n].task.binding.id))
    }

    fn assigned_tags(&self, row: Option<&TaskItem>) -> Vec<String> {
        let mut tags = row.map(|r| r.task.categories.clone()).unwrap_or_default();
        if let Some(s) = self.value("Tags") {
            if !self.fields["Tags"].mixed { tags.clear(); }
            for name in split_tags(&s) {
                if !tags.iter().any(|t| t.to_lowercase() == name.to_lowercase()) { tags.push(name); }
            }
        }
        organize::apply(&mut tags, &self.tag_edits);
        tags
    }

    fn type_tags(&mut self, text: &str) {
        self.typed = text.into();
        let mut tokens = self.committed.clone();
        for tag in split_tags(text) {
            if !tokens.iter().any(|t| t.eq_ignore_ascii_case(&tag)) { tokens.push(tag); }
        }
        // Empty stays unchanged for mixed tags.
        if tokens.join(", ") != self.fields["Tags"].text { self.set("Tags", &tokens.join(", ")); }
        let prefix = text.rsplit(',').next().unwrap_or_default().trim().to_lowercase();
        self.suggestions = if prefix.is_empty() { vec![] } else {
            self.known.iter().filter(|s| s.to_lowercase().starts_with(&prefix) && !tokens.contains(s)).take(4).cloned().collect()
        };
    }

    fn commit_tags(&mut self) {
        self.committed = split_tags(&self.fields["Tags"].text).collect();
        self.type_tags("");
    }

    fn set_tags(&mut self, text: &str) {
        self.set("Tags", text);
        self.commit_tags();
    }

    pub(super) fn apply_tags(&mut self, edits: &organize::Edits) {
        if self.fields["Tags"].mixed {
            self.tag_edits.extend(edits.clone());
            self.view.tag_button = format!("{} tag changes…", self.tag_edits.len()).into();
        } else {
            let mut tags = self.assigned_tags(self.rows.first());
            organize::apply(&mut tags, edits);
            self.set_tags(&tags.join(", "));
        }
    }

    pub(super) fn assign(&mut self, destination: picker::Destination, title: &str) {
        if self.is_new() {
            self.parent_uid = None;
            self.view.context = SharedString::new();
            if let picker::Destination::Existing(Some(parent)) = &destination {
                self.list = self.lists.iter().position(|c| c.task_list_id() == parent.list && self.accepts_project(c));
            }
            self.capabilities();
        }
        self.view.project = if matches!(destination, picker::Destination::Existing(None)) { NO_PROJECT } else { title }.into();
        self.view.project_tip = title.into();
        self.view.parent_enabled = false;
        self.inbox = self.mode == 0 && matches!(destination, picker::Destination::Existing(None));
        self.destination = Some(destination);
    }

    fn build(&self, organize: bool) -> Result<Vec<TaskAction>> {
        if let Some((name, _)) = self.fields.iter().find(|(_, f)| f.touched && !f.enabled && !f.text.is_empty()) {
            anyhow::bail!("The selected list does not support {name}. Clear it or choose a different list.");
        }
        let mut edit = TaskEdit { title: self.value("Title"), ..Default::default() };
        let new = self.is_new();
        if let Some(t) = &edit.title { ensure!(!t.is_empty(), "Enter a title"); }
        if let Some((_, selection)) = self.quote.as_ref().filter(|(on, _)| *on) {
            edit.notes = Some(if self.notes.is_empty() { selection.clone() } else { format!("{}\n\n{selection}", self.notes) });
        } else if self.notes != self.initial_notes {
            edit.notes = Some(self.notes.clone());
        }
        if let Some(s) = self.value("Priority") {
            edit.priority = Some(if s.is_empty() { 0 } else { s.parse().context("Priority must be 0–9")? });
        }
        if let Some(s) = self.value("Start") { edit.start = Some(date(&s)?); }
        if let Some(s) = self.value("Deadline") { edit.deadline = Some(date(&s)?); }
        if let Some(s) = self.value("Reminder") {
            edit.reminder = Some(if s.is_empty() { None } else {
                Some(s.parse().context("Use a timestamp with an offset, e.g. 2027-01-01T09:00-08:00")?)
            });
        }
        if let Some(s) = self.value("Repeat series") {
            edit.repeat = Some(if s.is_empty() { "none".into() } else { s.to_lowercase() });
        }
        if self.destination.is_none() && self.parent != self.original_parent {
            edit.parent = Some(match self.parent {
                0 => None,
                n => Some(self.parents.get(n - 1).context("Choose a parent")?.clone()),
            });
        } else if self.destination.is_none() && new && self.parent > 0 {
            edit.parent = Some(Some(self.parents.get(self.parent - 1).context("Choose a parent")?.clone()));
        }
        let make = |c: &Calendar, r: Option<&TaskItem>| -> Result<TaskAction> {
            let mut e = edit.clone();
            if self.value("Tags").is_some() || !self.tag_edits.is_empty() { e.categories = Some(self.assigned_tags(r)); }
            if let Some(picker::Destination::Existing(parent)) = &self.destination { e.parent = Some(parent.clone()); }
            let mut w = r.map(|v| v.workflow.clone()).unwrap_or_default();
            if let Some(s) = self.value("Planned") {
                let day = if s.is_empty() { None } else { Some(s.parse::<Date>()?) };
                if c.task_capabilities().context("Missing list")?.planned {
                    w.planned = None;
                    e.planned = Some(day);
                } else {
                    w.planned = day.map(|d| d.to_string());
                }
            }
            if self.rows.len() <= 1 {
                if new { w.flagged = self.flag_new; }
                let person = self.person.trim();
                ensure!(self.view.owner == 0 || !person.is_empty(), MISSING_PERSON);
                w.assignment = match self.view.owner {
                    1 => cal::Assignment::Delegated(person.into()),
                    2 => cal::Assignment::Waiting(person.into()),
                    _ => cal::Assignment::Mine,
                };
                w.work_block = self.block;
                w.estimate_minutes = self.estimate;
                w.meeting = self.meeting.clone();
                w.project = self.mode != 0;
                w.sequential = self.mode == 2;
                w.inbox = self.inbox;
                w.paused = self.paused;
                w.source = self.source.clone();
                w.from_completion = self.from_done == 1;
                w.skip_missed = self.from_done == 2;
                if let Some(s) = self.value(REPEAT) {
                    w.repeat_days = if s.is_empty() { 0 } else { s.parse().context("Enter days between repeats")? };
                }
                ensure!(w.repeat_days == 0 || c.is_local(), "Repeat templates require a local list");
                if let Some(s) = self.value(REVIEW) {
                    w.review_days = if s.is_empty() { 0 } else { s.parse().context("Enter a review interval in days")? };
                }
                if let Some(s) = self.value("Next review") {
                    w.review = if s.is_empty() { None } else { Some(s.parse::<Date>()?.to_string()) };
                }
                if !w.project {
                    w.review = None;
                    w.last_review = None;
                    w.review_days = 0;
                }
                if w.review_days > 0 && w.review.is_none() { w.review = Some(jiff::Zoned::now().date().to_string()); }
            }
            if self.destination.is_some() { w.inbox = self.inbox; }
            if organize { w.inbox = false; }
            Ok(match r {
                Some(r) => TaskAction::Edit(Box::new(r.clone()), e, w),
                None => TaskAction::Create(c.task_list_id(), e, w),
            })
        };
        if new {
            return Ok(vec![make(self.list.and_then(|i| self.lists.get(i)).context("Choose a writable destination list")?, None)?]);
        }
        self.rows.iter()
            .map(|r| make(self.lists.iter().find(|c| c.id == r.task.calendar).context("Missing list")?, Some(r)))
            .collect()
    }

    /// What the chosen list supports. Fills the parents too.
    fn capabilities(&mut self) {
        let new = self.is_new();
        let writable = self.writable;
        let chosen = self.list.and_then(|i| self.lists.get(i));
        let target: Vec<_> = self.lists.iter().filter(|c| if new {
            chosen.is_some_and(|x| x.id == c.id)
        } else {
            self.rows.iter().any(|r| r.task.calendar == c.id)
        }).collect();
        let caps: Vec<_> = target.iter().filter_map(|c| c.task_capabilities()).collect();
        let local = !target.is_empty() && target.iter().all(|c| c.is_local());
        let graph = chosen.is_some_and(|c| c.details.service == cal::Service::GraphTasks);
        let project_enabled = if new {
            chosen.is_some_and(|c| self.accepts_project(c)) || self.model.items.iter().enumerate().any(|(i, r)| {
                r.workflow.project && !r.finished() && !self.model.context[i].unresolved
                    && self.accepts_project(&self.model.lists[self.model.index(r.task.calendar)])
            })
        } else {
            target.len() == 1 && caps.iter().all(|a| a.hierarchy)
        };
        let v = &mut self.view;
        v.local = local;
        v.graph = graph;
        v.project_enabled = writable && project_enabled;
        v.tags_enabled = writable && !target.is_empty() && caps.iter().all(|a| a.categories);
        v.parent_enabled = writable && !target.is_empty() && caps.iter().all(|a| a.hierarchy);
        self.timed = caps.iter().all(|a| a.timed);
        let mut disabled = vec![];
        for (name, f) in &mut self.fields {
            let enabled = caps.iter().all(|a| match *name {
                "Priority" => a.priority,
                "Tags" => a.categories,
                "Reminder" => a.reminder,
                "Start" => a.start,
                REPEAT => local,
                "Repeat series" => graph,
                _ => true,
            });
            if !enabled && !name.starts_with("Repeat") { disabled.push(*name); }
            f.enabled = *name == "Title" || writable && enabled;
        }
        let mut info = String::new();
        if caps.iter().any(|c| !c.planned) { info.push_str("Planned dates stay on this device. "); }
        if caps.iter().any(|c| !c.timed) { info.push_str("Dates only. "); }
        if !disabled.is_empty() { info += &format!("Unavailable here · {}", disabled.join(", ")); }
        v.limits = info.into();

        let m = &self.model;
        let branch = self.rows.first()
            .and_then(|r| m.items.iter().position(|t| t.task.binding.id == r.task.binding.id))
            .map(|i| i..m.context[i].end);
        let mut names: Vec<SharedString> = vec!["No parent".into()];
        self.parents.clear();
        let mut pos = (new || self.parent_uid.is_none() && self.repair.is_none()).then_some(0);
        if let Some(c) = chosen && c.task_capabilities().is_some_and(|a| a.hierarchy) {
            for (i, r) in m.items.iter().enumerate() {
                if r.task.calendar != c.id || r.task.hierarchy_issue.is_some() || branch.as_ref().is_some_and(|b| b.contains(&i)) { continue; }
                names.push(format!("{}{}", "  ".repeat(r.task.depth.min(10)), r.task.summary).into());
                self.parents.push(r.task.binding.clone());
                if self.parent_uid.as_ref() == Some(&r.task.binding.uid) { pos = Some(self.parents.len()); }
            }
        }
        // An explicit unchanged choice makes "No parent" a real edit.
        self.parent = pos.unwrap_or_else(|| { names.push("Keep unresolved parent".into()); names.len() - 1 });
        self.view.parents = model(names);
    }

    fn suggested_project(&self) -> Option<usize> {
        if !self.view.project_enabled || self.destination.is_some() || self.parent != 0 { return None; }
        let list = self.lists.get(self.list?)?;
        let mut matches = self.hints.projects.iter().copied().filter(|&i| {
            self.model.items[i].task.calendar == list.id && !self.contains_branch(&self.model, i)
        });
        let project = matches.next()?;
        matches.next().is_none().then_some(project)
    }

    fn suggested_tags(&self) -> Vec<String> {
        if !self.view.tags_enabled { return vec![]; }
        let Some(list) = self.list.and_then(|i| self.lists.get(i)) else { return vec![] };
        let current = self.assigned_tags(self.rows.first());
        let mut tags: Vec<String> = Vec::new();
        for (calendar, tag) in &self.hints.tags {
            if *calendar == list.id && !current.iter().any(|name| name.eq_ignore_ascii_case(tag)) {
                tags.push(tag.clone());
                if tags.len() == 3 { break; }
            }
        }
        tags
    }

    fn shown(&self) -> TaskForm {
        let field = |name: &str| self.fields.get(name).map_or_else(TaskDateField::default, |f| TaskDateField {
            text: date_label(f, name == "Reminder", self.twelve_hour), enabled: f.enabled, unset: f.text.is_empty() && (!f.mixed || f.touched),
        });
        let strings = |list: &[String]| model(list.iter().map(SharedString::from).collect());
        let mut v = self.view.clone();
        v.list = self.list.map_or(-1, |i| i as i32);
        if v.new {
            v.destination_fixed = self.destination_fixed();
            v.can_save = v.writable && self.list.is_some() && !self.fields["Title"].text.trim().is_empty();
        }
        v.can_save &= v.owner == 0 || !self.person.trim().is_empty();
        if let Some(i) = self.suggested_project() {
            v.suggested_project = self.model.items[i].task.summary.as_str().into();
        }
        if !self.hints.tags.is_empty() { v.suggested_tags = strings(&self.suggested_tags()); }
        v.parent = self.parent as i32;
        v.start = field("Start");
        v.planned = field("Planned");
        if let Some((start, end)) = self.block.and_then(cal::WorkBlock::bounds) {
            v.work = availability::time_range(start, end, self.twelve_hour).into();
        }
        v.estimate = i32::from(self.estimate.unwrap_or_default());
        v.follows = self.meeting.is_some();
        v.deadline = field("Deadline");
        if v.deadline.enabled && v.deadline.unset && !self.fields["Deadline"].touched && let Some(day) = self.hints.deadline {
            v.suggested_deadline = dates::relative(day, cal::Tz::LOCAL.now().date()).into();
        }
        v.reminder = field("Reminder");
        v.next_review = field("Next review");
        let tags = &self.fields["Tags"];
        v.tags_field = tags.enabled;
        v.chips = strings(&self.committed);
        v.suggestions = strings(&self.suggestions);
        let priority = &self.fields["Priority"];
        v.priority_enabled = priority.enabled;
        v.priority = if priority.mixed && !priority.touched { PRIORITIES.len() as i32 } else { priority.text.parse().unwrap_or(0) };
        v.repeat_series = self.fields.get("Repeat series")
            .and_then(|f| SERIES.iter().position(|s| s.eq_ignore_ascii_case(&f.text))).unwrap_or(0) as i32;
        v.series_rule = self.series_rule.map_or(-1, |i| i as i32);
        v.quote_on = self.quote.as_ref().is_some_and(|q| q.0);
        v.mode = self.mode as i32;
        v.paused = self.paused;
        v.inbox = self.inbox;
        v.from_done = self.from_done as i32;
        v.review_days = self.days(REVIEW).into();
        v.review_position = self.interval(REVIEW);
        let days = self.days(REPEAT);
        v.repeat_days = days.into();
        v.repeat_position = self.interval(REPEAT);
        if days > 0 {
            let flow = cal::Workflow { repeat_days: days, from_completion: self.from_done == 1, skip_missed: self.from_done == 2, ..Default::default() };
            let dates = ["Planned", "Deadline", "Start"].map(|k| self.fields[k].text.as_str());
            v.preview = repeat_preview(&flow, dates, jiff::Zoned::now().date()).unwrap_or_else(|_| "Check repeat dates.".into()).into();
        }
        v
    }
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> slint::ModelRc<T> { slint::ModelRc::new(slint::VecModel::from(rows)) }

/// Call once after the window exists.
pub fn connect(w: &Rc<TaskWindow>) {
    wire(w, w.window.global::<TaskEditor>());
    picker::wire(w, w.window.global::<TaskPicker>());
    planner::connect(w);
}

pub(super) fn wire(w: &Rc<TaskWindow>, e: TaskEditor<'_>) {
    macro_rules! on {
        ($name:ident, |$w:ident $(, $arg:ident)*| $body:expr) => {{
            let weak = Rc::downgrade(w);
            e.$name(move |$($arg),*| if let Some($w) = weak.upgrade() { $body; });
        }};
    }
    on!(on_person_edited, |w, value, suggest| w.edit_person(value, suggest));
    on!(on_typed, |w, field, text| w.type_field(&field, &text));
    on!(on_title_accepted, |w| {
        let new = w.editing.borrow().as_ref().is_some_and(Form::is_new);
        w.save_form(new && w.mail_origin.borrow().is_none())
    });
    on!(on_schedule, |w, action, index| w.schedule_action(&action, index));
    on!(on_quick_date, |w, field, days| {
        if let Ok(day) = jiff::Zoned::now().date().checked_add(days.days()) {
            w.change(|f| { f.set(&field, &day.to_string()); });
        }
    });
    on!(on_pick_date, |w, field, x, y| w.pick_field(&field, Point::new(x, y)));
    on!(on_pick_tags, |w, x, y| w.picker(Point::new(x, y), false, false));
    on!(on_pick_project, |w, x, y| w.picker(Point::new(x, y), true, false));
    on!(on_choose, |w, field, n| w.choose(&field, n.max(0) as usize));
    on!(on_check, |w, field, on| w.change(|f| match field.as_str() {
        "Paused" => f.paused = on,
        "Inbox" => f.inbox = on,
        _ => if let Some(q) = &mut f.quote { q.0 = on },
    }));
    on!(on_days, |w, field, position, days| w.change(|f| {
        let Some((&name, _)) = f.fields.get_key_value(field.as_str()) else { return };
        if position == 4 { f.custom.insert(name); } else { f.custom.remove(name); }
        let text = match position { 0 => String::new(), 1 => "1".into(), 2 => "7".into(), 3 => "14".into(), _ => days.to_string() };
        f.set(name, &text);
    }));
    on!(on_tags_typed, |w, text| w.change(|f| f.type_tags(&text)));
    on!(on_tags_accepted, |w| w.change_tags(Form::commit_tags));
    on!(on_tag_removed, |w, i| w.change(|f| {
        if (i as usize) < f.committed.len() { f.committed.remove(i as usize); }
        let typed = f.typed.clone();
        f.type_tags(&typed);
    }));
    on!(on_tag_added, |w, i| w.change_tags(|f| {
        let Some(tag) = f.suggestions.get(i as usize).cloned() else { return };
        let text = f.typed.rsplit_once(',').map_or_else(|| tag.clone(), |(prior, _)| format!("{prior}, {tag}"));
        f.type_tags(&text);
        f.commit_tags();
    }));
    on!(on_line, |w, i| {
        let target = w.editing.borrow().as_ref().and_then(|f| f.lines.get(i as usize)?.clone());
        if let Some(j) = target { w.jump(j.list, &j.id); }
    });
    on!(on_open_mail, |w| {
        let source = w.editing.borrow().as_ref().and_then(|f| f.source.clone());
        if let Some(link) = source { w.open_source(&link); }
    });
    on!(on_change_series, |w| w.change_series());
    on!(on_skip, |w| w.repeat_action(true));
    on!(on_stop, |w| w.repeat_action(false));
    on!(on_browse_inbox, |w, step| w.browse_inbox(step));
    on!(on_move_list, |w| w.move_list());
    on!(on_organize, |w| w.save_organized());
    on!(on_use_selection, |w| {
        let title = w.editing.borrow().as_ref().map(|f| f.view.selection_title.clone()).unwrap_or_default();
        if !title.is_empty() { w.set_form_title(&title); }
    });
    on!(on_related, |w| w.open_related());
    on!(on_suggest_deadline, |w| w.change(|f| {
        if let Some(day) = f.hints.deadline && f.fields["Deadline"].enabled && f.fields["Deadline"].text.is_empty() {
            f.set("Deadline", &day.to_string());
        }
    }));
    on!(on_suggest_project, |w| w.change(|f| if let Some(i) = f.suggested_project() {
        let parent = f.model.items[i].task.binding.clone();
        let title = f.model.items[i].task.summary.clone();
        f.assign(picker::Destination::Existing(Some(parent)), &title);
    }));
    on!(on_suggest_tag, |w, i| w.change_tags(|f| {
        let Some(tag) = f.suggested_tags().into_iter().nth(i as usize) else { return };
        let mut tags = f.assigned_tags(f.rows.first());
        tags.push(tag);
        f.set_tags(&tags.join(", "));
    }));
    on!(on_save, |w| w.save_form(false));
    on!(on_cancel, |w| w.cancel());
}

impl TaskWindow {
    /// Form in use: quick capture if open, else the details pane.
    fn form_ui(&self, f: impl FnOnce(TaskEditor<'_>)) {
        let quick = self.quick.borrow().as_ref().map(|q| q.window.clone_strong());
        match quick {
            Some(q) => f(q.global()),
            None => f(self.window.global()),
        }
    }

    fn show_form(&self) {
        let Some(mut view) = self.editing.borrow().as_ref().map(Form::shown) else { return };
        view.modified = self.dirty.get();
        self.form_ui(|e| e.set_form(view));
    }

    pub(super) fn set_form_busy(&self, busy: bool) { self.form_ui(|e| e.set_busy(busy)); }

    /// Every edit by the user marks the form unsaved.
    pub(super) fn change(&self, f: impl FnOnce(&mut Form)) {
        if let Some(form) = self.editing.borrow_mut().as_mut() { f(form); }
        self.edited();
    }

    fn edited(&self) {
        if self.window.global::<TaskShell>().get_status() == MISSING_PERSON { self.say(""); }
        // Opening a linked task closes capture. Never discard an edited draft.
        if let Some(form) = self.editing.borrow_mut().as_mut() { form.view.related = SharedString::new(); }
        self.dirty.set(true);
        self.show_form();
    }

    pub(super) fn change_tags(&self, f: impl FnOnce(&mut Form)) {
        self.change(f);
        self.form_ui(|e| e.set_tag_text("".into()));
    }

    fn edit_person(self: &Rc<Self>, value: SharedString, suggest: bool) {
        let query = value.trim().to_owned();
        let request = Rc::new(());
        let current = Rc::downgrade(&request);
        self.change(|f| {
            f.person = value;
            f.view.people = Default::default();
            f.person_request = Some(request);
        });
        if !suggest || query.chars().count() < 2 || query.contains('<') { return; }
        let Some(book) = self.gui.upgrade().map(|g| g.contacts.clone()) else { return };
        let weak = Rc::downgrade(self);
        thurn_app::runtime::spawn(async move {
            let Ok(Ok(found)) = thurn_app::jobs::work("task contacts", move || book.query(&query, 8)).await else { return };
            // A new keystroke, selection, or replacement form invalidates this lookup.
            let Some(w) = weak.upgrade().filter(|_| current.upgrade().is_some()) else { return };
            if let Some(f) = w.editing.borrow_mut().as_mut() {
                f.view.people = model(found.into_iter().filter(|c| c.members.is_empty() && !c.email.is_empty())
                    .map(|c| c.label()).filter(|label| label != f.person.as_str()).take(3).map(Into::into).collect());
            }
            w.show_form();
        });
    }

    fn type_field(&self, name: &str, text: &str) {
        self.change(|f| if name == "Notes" { f.notes = text.into() } else { f.set(name, text); });
    }

    /// Title in the form, and if it can change. For the title entry in the outline.
    pub(super) fn form_title(&self) -> Option<(String, bool)> {
        self.editing.borrow().as_ref().and_then(|f| Some((f.fields.get("Title")?.text.clone(), f.writable)))
    }

    pub(super) fn set_form_title(&self, text: &str) {
        self.type_field("Title", text);
        self.form_ui(|e| e.set_title(text.into()));
    }

    fn choose(self: &Rc<Self>, name: &str, n: usize) {
        let mut dirty = true;
        if let Some(f) = self.editing.borrow_mut().as_mut() {
            match name {
                "List" if n < f.lists.len() && f.is_new() && !f.destination_fixed() => {
                    f.list = Some(n);
                    if f.mode == 0 && f.destination.is_some() { f.inbox = true; }
                    f.destination = None;
                    f.view.project = NO_PROJECT.into();
                    f.view.project_tip = "Find or create a project".into();
                    f.capabilities();
                }
                "Owner" if n <= 2 && !f.view.multi && f.writable => {
                    f.view.owner = n as i32;
                    f.person_request = None;
                    f.view.people = Default::default();
                }
                "Parent" => f.parent = n,
                "Type" => f.mode = n,
                "Repeat dates" => f.from_done = n,
                "New series rule" => { f.series_rule = Some(n); dirty = false; }
                "Priority" if n < PRIORITIES.len() => dirty = f.set(name, &if n == 0 { String::new() } else { n.to_string() }),
                "Repeat series" if n < SERIES.len() => dirty = f.set(name, &if n == 0 { String::new() } else { SERIES[n].to_lowercase() }),
                _ => dirty = false,
            }
        }
        if dirty { self.edited(); } else { self.show_form(); }
    }

    pub(super) fn pick_field(self: &Rc<Self>, name: &str, at: Point) {
        let Some((name, initial, timed, mixed)) = self.editing.borrow().as_ref().and_then(|f| {
            let (&name, field) = f.fields.get_key_value(name)?;
            let reminder = name == "Reminder";
            Some((name, shown_date(&field.text, reminder), reminder || f.timed && matches!(name, "Start" | "Deadline"), field.mixed))
        }) else { return };
        let weak = Rc::downgrade(self);
        self.pick(at, name, initial, timed, move |d| {
            let Some(w) = weak.upgrade() else { return };
            let value = if name == "Reminder" && let Some(TaskDate::Time { local, .. }) = d {
                let Ok(z) = local.to_zoned(TimeZone::system()) else { return w.say("Choose a valid local time.") };
                if z.datetime() != local { return w.say("This local time does not exist."); }
                z.timestamp().to_string()
            } else {
                date_text(&d)
            };
            let changed = w.editing.borrow_mut().as_mut().is_some_and(|f| f.set(name, &value));
            if !changed && !mixed { return; }
            w.edited();
        });
    }

    fn open_related(self: &Rc<Self>) {
        if self.busy.get() { return; }
        let Some(id) = self.editing.borrow().as_ref().filter(|f| !f.view.related.is_empty())
            .and_then(|f| Some(f.model.items[f.hints.existing?].id())) else { return };
        self.cancel();
        self.present();
        self.reveal(&id);
    }

    fn change_series(self: &Rc<Self>) {
        let Some((r, rule)) = self.editing.borrow().as_ref()
            .and_then(|f| Some((f.rows.first()?.clone(), *SERIES.get(f.series_rule?)?))) else { return };
        let weak = Rc::downgrade(self);
        self.confirm("Change Entire Series?", &format!("Repeat setting for all occurrences · {rule}"), "Change Series", move || {
            if let Some(w) = weak.upgrade() && w.ready() {
                let e = TaskEdit { repeat: Some(rule.to_ascii_lowercase()), ..Default::default() };
                let flow = r.workflow.clone();
                w.submit(vec![TaskAction::Edit(Box::new(r), e, flow)], false);
            }
        });
    }

    fn repeat_action(self: &Rc<Self>, skip: bool) {
        if !self.ready() { return; }
        let Some(r) = self.editing.borrow().as_ref().and_then(|f| f.rows.first().cloned()) else { return };
        let action = if skip { TaskAction::Skip(Box::new(r)) } else {
            let flow = cal::Workflow { repeat_days: 0, from_completion: false, skip_missed: false, ..r.workflow.clone() };
            TaskAction::Edit(Box::new(r), TaskEdit::default(), flow)
        };
        self.submit(vec![action], false);
    }

    pub(super) fn cancel(self: &Rc<Self>) {
        if self.busy.get() { return; }
        let mail = self.mail_origin.borrow().is_some();
        self.entry.take();
        self.set_form_busy(false);
        self.end_capture();
        self.dirty.set(false);
        self.inline_edit.set(false);
        self.reload();
        if !mail { self.back(); }
    }

    /// Show the selected tasks in the details pane.
    pub(super) fn inspect(self: &Rc<Self>) {
        if self.dirty.get() || self.busy.get() { return; }
        let m = self.model();
        let selected = self.selected();
        // AppKit reserves the shortcut column of submenu titles for its arrow.
        self.window.global::<Outline>().set_completion_key_target(match Self::completion_target(&m, &selected) {
            Some(true) => "Complete Selected",
            Some(false) => "Reopen Selected",
            None => "",
        }.into());
        if selected.is_empty() {
            self.editing.take();
            self.form_ui(|e| e.set_form(TaskForm::default()));
            self.layout();
            let visible = self.visible.borrow();
            let items = visible.iter().flatten().copied().collect::<HashSet<_>>();
            let count = items.len();
            let rows = visible.iter().flatten().count();
            let prefs = self.prefs.borrow();
            if self.saved_view.get().is_none() && (prefs.view == "Projects" || prefs.view.starts_with("folder:")) {
                let projects = items.iter().filter(|&&i| m.items[i].workflow.project).count();
                let tasks = count - projects;
                let mut status = if projects == 1 { "1 project".to_owned() } else { format!("{projects} projects") };
                if tasks == 1 { status += " · 1 task shown"; }
                if tasks > 1 { status += &format!(" · {tasks} tasks shown"); }
                return self.say(&status);
            }
            let mut status = if count == 1 { "1 task".to_owned() } else { format!("{count} tasks") };
            if rows > count && self.prefs.borrow().view == "Upcoming" { status += &format!(" · {rows} entries"); }
            return self.say(&status);
        }
        self.open_form(selected.iter().map(|i| m.items[*i].clone()).collect(), false, None, None);
        self.layout();
    }

    pub(super) fn capture(self: &Rc<Self>, project: bool, parent: Option<cal::TaskBinding>, origin: Option<capture::Origin>) {
        if !self.ready() { return; }
        let m = self.model();
        let parent = parent.or_else(|| {
            if project || origin.is_some() { return None; }
            m.project(&self.prefs.borrow().view).map(|i| m.items[i].task.binding.clone())
        });
        let Some(frame) = self.begin_capture(project) else { return };
        self.open_form(vec![], project, parent, origin);
        frame.present();
    }

    pub(super) fn subtask(self: &Rc<Self>) {
        let Some(i) = self.single() else { return };
        let m = self.model();
        let t = &m.items[i].task;
        let c = &m.lists[m.index(t.calendar)];
        if t.hierarchy_issue.is_some() { return self.say("Repair the hierarchy in Details before adding a subtask."); }
        if !c.can_create_task() || !c.task_capabilities().is_some_and(|a| a.hierarchy) {
            return self.say("This list cannot accept subtasks.");
        }
        self.capture(false, Some(t.binding.clone()), None);
    }

    /// While the Inbox inspector is open, outline shortcuts edit its draft too.
    pub(super) fn organizing(&self) -> bool {
        self.window.global::<TaskShell>().get_show_details() && self.can_organize()
    }

    pub(super) fn can_organize(&self) -> bool {
        !self.busy.get() && !self.picking.get() && !self.inline_edit.get() && self.entry.borrow().is_none()
            && self.quick.borrow().is_none() && self.window.global::<TaskEditor>().get_form().can_organize
    }

    pub(super) fn save_organized(self: &Rc<Self>) {
        if !self.can_organize() { return; }
        if !self.dirty.get() { return self.adjust("organize"); }
        self.save_edits(false, true);
    }

    pub(super) fn save_form(self: &Rc<Self>, another: bool) {
        self.save_edits(another, false);
    }

    fn save_edits(self: &Rc<Self>, another: bool, organize: bool) {
        if self.entry.borrow().is_some() { return self.save_row(another); }
        if self.busy.get() { return; }
        let built = self.editing.borrow().as_ref().filter(|f| f.writable).map(|f| {
            let name = match &f.destination { Some(picker::Destination::Create(s)) => Some(s.clone()), _ => None };
            f.build(organize).map(|actions| (actions, name))
        });
        match built {
            Some(Ok((actions, name))) => self.save_batch(actions, another, name, |_| {}),
            Some(Err(e)) => self.say(&format!("{e:#}")),
            None => {}
        }
    }

    fn open_form(self: &Rc<Self>, rows: Vec<TaskItem>, project: bool, parent: Option<cal::TaskBinding>, origin: Option<capture::Origin>) {
        let Some(g) = self.gui.upgrade() else { return };
        let m = self.model();
        let new = rows.is_empty();
        let multi = rows.len() > 1;
        let first = rows.first();
        let view = if origin.is_some() { "Inbox".to_owned() } else { self.prefs.borrow().view.clone() };
        let mail = matches!(origin, Some(capture::Origin::Mail(_)));
        let default = if let Some(capture::Origin::Inbox(Some(target))) = &origin {
            Some(*target)
        } else if let Some(p) = &parent {
            Some(p.list)
        } else if let Some(t) = first {
            Some(t.task.binding.list)
        } else if !VIEWS.contains(&view.as_str()) && !view.contains(':') {
            m.lists.iter().find(|c| c.task_list_id().id.to_string() == view).map(Calendar::task_list_id)
        } else if g.cfg().calendar.default_task_list.is_none() && m.lists.iter().filter(|c| c.can_create_task()).count() > 1 {
            None
        } else {
            cal::CollectionKind::Tasks.destination(&g.cfg(), &m.lists).ok().map(Calendar::task_list_id)
        };
        let ids: Vec<_> = (0..m.lists.len()).filter(|&i| !new || m.lists[i].can_create_task()).collect();
        let lists: Vec<_> = ids.iter().map(|&i| m.lists[i].clone()).collect();
        let list = lists.iter().position(|c| Some(c.task_list_id()) == default);

        let mut inbox_position = 0;
        let inbox_count = self.window.global::<Outline>().get_inbox_count();
        if !new && !multi && inbox_count > 0 && let Some(row) = self.positions.selected.borrow().first() {
            inbox_position = self.inbox_rows().iter().position(|n| n == row).map_or(0, |n| n as i32 + 1);
        }
        let reason = rows.iter().find_map(|r| r.task.check_edit(&m.lists[m.index(r.task.calendar)]).err());
        let writable = reason.is_none() && !lists.is_empty();
        let can_organize = writable && inbox_position > 0;
        let mut lines: Vec<(String, &str, Option<Jump>)> = vec![];
        let note = |text: &str| (text.to_owned(), "", None);
        let jump = |j: usize| Some(Jump { list: m.items[j].task.binding.list.id.to_string(), id: m.items[j].id() });
        if new {
            if lists.is_empty() {
                lines.push(note("No writable lists. Use Manage Lists to create one."));
            }
        } else {
            if multi { lines.push(note("Only changed fields apply to the selection.")); }
            if !multi && let Some(i) = self.single() {
                let ctx = &m.context[i];
                if let Some((why, j)) = m.block_reason(i) {
                    lines.push(note(&why));
                    if j != i { lines.push(("Show Blocker".into(), "Go to the task blocking this action", jump(j))); }
                } else if ctx.first_available && !can_organize {
                    lines.push(note("First available"));
                }
                for (what, j) in [
                    ctx.dates.plan.map(|(d, j)| (format!("Planned {d}"), j)),
                    ctx.dates.deadline.map(|(d, j)| (format!("Due {}", d.date()), j)),
                    ctx.flag_from.map(|j| ("Flagged".to_owned(), j)),
                ].into_iter().flatten().filter(|(_, j)| *j != i) {
                    lines.push((format!("{what} · from {}", m.items[j].task.summary), "Go to the source task", jump(j)));
                }
            }
        }
        if let Some(e) = reason { lines.push(note(&format!("Read only · {e}"))); }
        let mut activity: Vec<SharedString> = vec![];
        if let Some(r) = first.filter(|_| !multi) {
            if let Some(rule) = &r.task.repeat_rule { lines.push(note(&format!("Series · {}", cal::describe_rule(rule)))); }
            if let Some(dates) = r.task.series_dates(jiff::Zoned::now().date()) {
                if !dates.is_empty() {
                    lines.push(note(&format!("Next dates · {}", dates.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))));
                }
            } else if r.task.repeat_rule.is_some() {
                lines.push(note("Check upcoming dates in the provider’s task editor."));
            }
            lines.extend(r.task.exceptions.iter().take(8).map(|e| note(e)));
            if r.task.exceptions.len() > 8 { lines.push(note("More exceptions in the provider’s task editor.")); }
            let date = |t: Timestamp| t.to_zoned(TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string();
            if let Some(at) = r.task.modified { activity.push(format!("Task timestamp · {}", date(at)).into()); }
            activity.extend(r.task.activity.iter().take(10).map(|(time, action)| format!("{action} · {}", date(*time)).into()));
        }
        let mut title = first.filter(|_| !multi).map(|r| r.task.summary.clone()).unwrap_or_default();
        let mut quote = None;
        let mut link = first.and_then(|r| r.workflow.source.clone());
        let mut hints = capture::Hints::default();
        if let Some(capture::Origin::Mail(mail)) = origin {
            hints = mail.hints;
            title = mail.title;
            quote = mail.selection.filter(|s| !s.trim().is_empty()).map(|s| (false, s));
            link = Some(mail.link);
        } else if !multi && let Some(link) = &link && let Ok(row) = link.resolve(&g.store) {
            hints = capture::Hints::for_message(&g, &m, &row, link, self.selected().first().copied());
        }
        if new && link.is_some() {
            lines.push(note("The list receives the title and notes. The email link stays on this device."));
        }

        let mut fields = BTreeMap::new();
        let mut entry = |name: &'static str, get: &dyn Fn(&TaskItem) -> String| {
            let mut values = rows.iter().map(get);
            let initial = values.next().unwrap_or_default();
            let mixed = values.any(|s| s != initial);
            let initial = if mixed { String::new() } else { initial };
            fields.insert(name, Field { text: initial.clone(), initial, mixed, ..Default::default() });
        };
        let days = |n: u16| if n > 0 { n.to_string() } else { String::new() };
        entry("Start", &|r| date_text(&r.task.start));
        entry("Planned", &|r| r.planned().map(|d| d.to_string()).unwrap_or_default());
        entry("Deadline", &|r| date_text(&r.task.deadline));
        entry("Tags", &|r| r.task.categories.join(", "));
        entry("Priority", &|r| if r.task.priority == 0 { String::new() } else { r.task.priority.to_string() });
        entry("Reminder", &reminder);
        if !multi {
            entry("Title", &|r| r.task.summary.clone());
            entry("Repeat series", &|r| r.task.repeat_rule.clone().unwrap_or_default());
            entry(REVIEW, &|r| days(r.workflow.review_days));
            entry("Next review", &|r| r.workflow.review.clone().unwrap_or_default());
            entry(REPEAT, &|r| days(r.workflow.repeat_days));
            if new && let Some(f) = fields.get_mut("Title") { (f.text, f.initial) = (title.clone(), title.clone()); }
        }

        let place = |b: &cal::TaskBinding| m.items.iter().position(|r| r.task.binding.id == b.id);
        let above = parent.as_ref().and_then(place);
        let current = above.or_else(|| first.and_then(|r| m.context[place(&r.task.binding)?].parent))
            .and_then(|i| m.project_of(i)).filter(|_| !multi);
        let parent_uid = parent.as_ref().map(|b| b.uid.clone()).or_else(|| first.and_then(|r| r.task.parent.clone()));
        let repair = first.and_then(|t| t.task.hierarchy_issue);
        let flow = first.map(|r| r.workflow.clone()).unwrap_or_default();
        let repeating = first.is_some_and(|r| !multi && flow.repeat_days > 0 && !r.finished() && writable);
        let branch = repeating && self.single().is_some_and(|i| m.context[i].end > i + 1);
        let mixed = |name: &str| fields.get(name).is_some_and(|f: &Field| f.mixed);
        let mut priorities: Vec<SharedString> = PRIORITIES.map(Into::into).into();
        if mixed("Priority") { priorities.push("Mixed · unchanged".into()); }
        let shown = TaskForm {
            heading: if new { SharedString::new() } else if multi {
                format!("{} selected", rows.len()).into()
            } else if flow.project { "Project Details".into() } else { "Task Details".into() },
            open: true,
            new,
            multi,
            writable,
            can_save: writable,
            can_plan: writable && !multi && first.is_some_and(|r| !r.finished()),
            can_organize,
            inbox_id: first.filter(|_| inbox_position > 0).map(|r| r.id().into()).unwrap_or_default(),
            can_move: first.filter(|_| writable).is_some_and(|r| {
                let c = &m.lists[m.index(r.task.calendar)];
                m.lists.iter().any(|list| changes::move_target(c, list))
            }),
            inbox_count,
            inbox_position,
            mail: new && mail,
            sender: hints.sender.as_str().into(),
            owner: match flow.assignment {
                cal::Assignment::Mine if new && view == "Waiting For" && !project => 2,
                cal::Assignment::Mine => 0,
                cal::Assignment::Delegated(_) => 1,
                cal::Assignment::Waiting(_) => 2,
            },
            linked: !new && !multi && link.is_some(),
            related: hints.existing.filter(|_| new).map(|i| m.items[i].task.summary.as_str().into()).unwrap_or_default(),
            selection_title: quote.as_ref().and_then(|(_, text)| {
                let line = text.trim().lines().next()?.trim();
                (line.chars().count() <= 160).then(|| line.into())
            }).unwrap_or_default(),
            lines: model(lines.iter().enumerate().map(|(i, (text, tip, action))| TaskLine {
                text: text.into(), tip: (*tip).into(), action: if action.is_some() { i as i32 } else { -1 },
            }).collect()),
            activity: model(activity),
            series: first.is_some_and(|r| !multi && r.task.can_edit_series(&m.lists[m.index(r.task.calendar)])),
            lists: model(ids.iter().map(|&i| m.labels[i].as_str().into()).collect()),
            context: if !multi && let Some(row) = first {
                m.labels[m.index(row.task.calendar)].as_str().into()
            } else {
                above.filter(|_| new).map(|i| format!("Subtask of {}", m.items[i].task.summary).into()).unwrap_or_default()
            },
            quote: new && quote.is_some(),
            quote_tip: quote.as_ref().map(|q: &(bool, String)| q.1.chars().take(400).collect::<String>().into()).unwrap_or_default(),
            project: current.map_or(NO_PROJECT.into(), |i| m.items[i].task.summary.as_str().into()),
            project_tip: current.map_or("Find or create a project".into(), |i| m.path(i).into()),
            repair: repair.filter(|_| !multi).map(|issue| if writable {
                format!("{issue}. Choose a parent or No parent to repair this task.")
            } else {
                format!("{issue}. Resolve the original item in its provider.")
            }.into()).unwrap_or_default(),
            alarm_note: if rows.iter().any(|r| !r.task.alarms.is_empty() && reminder(r).is_empty()) {
                "Existing relative alarm kept unless replaced.".into()
            } else { SharedString::new() },
            tag_hint: if mixed("Tags") { "Mixed · unchanged" } else { "Add a tag…" }.into(),
            tag_button: "Choose Tags…".into(),
            priorities: model(priorities),
            repeats: model(SERIES.map(Into::into).into()),
            repeat_note: if !repeating { "" } else if branch {
                "Completing the subtree creates a new project with open children. Skipping advances this project and resets its children."
            } else {
                "Completing creates the next task. Skipping moves this one forward without completing it."
            }.into(),
            ..Default::default()
        };
        let notes = first.filter(|_| !multi).map(|r| r.task.description.clone()).unwrap_or_default();
        let more = project || !new && !multi && parent_uid.is_some() || repair.is_some();
        let person = SharedString::from(flow.assignment.person().unwrap_or_default());
        let mut form = Form {
            person: person.clone(),
            person_request: None,
            model: m.clone(),
            committed: split_tags(&fields["Tags"].text).collect(),
            fields,
            initial_notes: notes.clone(),
            notes: notes.clone(),
            lists,
            list,
            parents: vec![],
            parent: 0,
            original_parent: 0,
            parent_uid,
            repair,
            destination: None,
            tag_edits: Default::default(),
            typed: String::new(),
            known: self.prefs.borrow().organize.tags.values().filter(|t| !t.dropped).map(|t| t.name.clone()).collect(),
            suggestions: vec![],
            mode: if flow.sequential { 2 } else { usize::from(project || flow.project) },
            paused: flow.paused,
            inbox: if new { !project && parent.is_none() } else { flow.inbox },
            from_done: if flow.from_completion { 1 } else if flow.skip_missed { 2 } else { 0 },
            source: link,
            hints,
            flag_new: new && view == "Flagged",
            quote,
            series_rule: None,
            custom: Default::default(),
            timed: true,
            schedule: None,
            block: first.filter(|_| !multi).and_then(TaskItem::work_block),
            estimate: first.filter(|_| !multi).and_then(|r| r.workflow.estimate_minutes),
            meeting: first.filter(|_| !multi).and_then(|r| r.workflow.meeting.clone())
                .filter(|link| first.is_some_and(|r| dates::date_text(&r.task.deadline) == link.expected)),
            twelve_hour: g.cfg().calendar.twelve_hour(),
            writable,
            lines: lines.into_iter().map(|l| l.2).collect(),
            view: shown,
            rows,
        };
        for name in [REPEAT, REVIEW] {
            if form.interval(name) == 4 { form.custom.insert(name); }
        }
        form.capabilities();
        form.original_parent = form.parent;
        if new {
            if let Some((d, _)) = planner::range(&view) {
                form.set("Planned", &d.to_string());
            } else if let Some(tag) = view.strip_prefix("tag:") && form.fields["Tags"].enabled {
                form.set_tags(tag);
            } else if view == "Today" {
                form.set("Planned", &jiff::Zoned::now().date().to_string());
            }
        }
        let scheduling = multi || ["Start", "Reminder", "Priority"].iter().any(|name| !form.fields[*name].text.is_empty());
        self.editing.replace(Some(form));
        self.form_ui(|e| {
            e.set_title(title.as_str().into());
            e.set_person(person);
            e.set_notes(notes.as_str().into());
            e.set_tag_text("".into());
            e.set_more(more);
            e.set_note_open(!notes.is_empty());
            e.set_scheduling(scheduling);
            e.set_history_open(false);
        });
        self.show_form();
        if new {
            self.dirty.set(true);
            if mail {
                self.say("Enter saves and returns to Mail · Esc cancels");
            } else {
                let save = slint::Keys::from_parts(["Control", "S"]).unwrap();
                self.say(&format!("Enter adds another · {save} saves · Esc cancels"));
            }
        }
    }
}

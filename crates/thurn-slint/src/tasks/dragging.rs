//! Move tasks with the pointer or Alt and arrows. Hover, drop and keys share the same checks.
use super::*;
use thurn_app::tasks::moving::Zone;

pub(super) enum Target { Row(usize), Scope(String), Day(Date) }

struct DropPlan { message: String, zone: Zone, indent: i32, action: Action }

enum Action {
    Branches(usize, Vec<usize>),
    List(usize, Vec<usize>),
    OrderTag(usize),
    Tag(String),
    Adjust(&'static str),
    Complete,
    Date(Date, bool),
    Review,
}

#[derive(Default)]
pub(super) struct State {
    /// Row under the last press. A drag starts there.
    pub pressed: Cell<usize>,
    active: Cell<bool>,
    /// Escape ends a drag before the button goes up.
    stopped: Cell<bool>,
    dropped: Cell<bool>,
    ids: RefCell<Vec<String>>,
    /// Target and text of the last hover.
    hover: RefCell<(String, String)>,
    expand: RefCell<Option<thurn_app::runtime::Timer>>,
    expanded: RefCell<Vec<String>>,
}

impl State {
    pub(super) fn active(&self) -> bool { self.active.get() }
}

impl TaskWindow {
    pub(super) fn connect_drag(self: &Rc<Self>) {
        let ui = self.window.global::<TaskDrag>();
        ui.set_data(SharedString::from("thurn tasks").into());
        let weak = Rc::downgrade(self);
        ui.on_over(move |target, fraction| weak.upgrade().is_some_and(|w| w.start_drag() && w.preview_drop(&target, fraction)));
        let weak = Rc::downgrade(self);
        ui.on_drop(move |target, fraction| weak.upgrade().is_some_and(|w| w.drop_on(&target, fraction)));
        ui.on_leave(self.on(|w| if w.start_drag() {
            w.clear_mark();
            w.drag_text("Move tasks");
            w.say("");
        }));
        ui.on_finished(self.on(|w| {
            if w.drag.active() { w.finish_drag(false); }
            w.drag.stopped.set(false);
            w.drag.dropped.set(false);
        }));
    }

    /// The first move of a drag selects its row. False after Escape or while an edit is open.
    fn start_drag(self: &Rc<Self>) -> bool {
        if self.drag.active() { return true; }
        if self.drag.stopped.get() || self.drag.dropped.get() { return false; }
        let row = self.drag.pressed.get();
        if !self.ready() || self.task_at(row).is_none() || !self.positions.selected.borrow().contains(&row) && !self.select_rows([row]) {
            self.drag.stopped.set(true);
            return false;
        }
        self.drag.ids.replace(self.selected_ids());
        self.drag.active.set(true);
        // Escape must reach this window's keys.
        self.window.invoke_focus_outline();
        let ui = self.window.global::<TaskDrag>();
        ui.set_active(true);
        ui.set_message("Move tasks".into());
        true
    }

    fn drag_text(&self, text: &str) { self.window.global::<TaskDrag>().set_message(text.into()); }

    fn clear_mark(&self) {
        self.window.global::<TaskDrag>().set_mark("".into());
        self.drag.hover.take();
        self.drag.expand.take();
    }

    pub(super) fn cancel_drag(self: &Rc<Self>) -> bool {
        if !self.drag.active() { return false; }
        self.drag.stopped.set(true);
        self.finish_drag(false);
        true
    }

    fn finish_drag(self: &Rc<Self>, accepted: bool) {
        self.clear_mark();
        self.drag.active.set(false);
        self.window.global::<TaskDrag>().set_active(false);
        self.drag.ids.take();
        let opened = self.drag.expanded.take();
        if accepted { return; }
        if !opened.is_empty() {
            self.prefs.borrow_mut().collapsed.extend(opened);
            self.draw();
        }
        self.say("Move cancelled.");
    }

    fn target(&self, name: &str) -> Option<Target> {
        let (kind, value) = name.split_once(':')?;
        match kind {
            "row" => self.task_at(value.parse().ok()?).map(|_| Target::Row(value.parse().unwrap())),
            "scope" => Some(Target::Scope(value.into())),
            _ => value.parse().ok().map(Target::Day),
        }
    }

    fn preview_drop(self: &Rc<Self>, name: &str, fraction: f32) -> bool {
        let Some(target) = self.target(name) else { return false };
        let plan = self.plan_drop(&target, fraction);
        let message = plan.as_ref().map_or_else(|e| e.to_string(), |p| p.message.clone());
        self.drag_text(&message);
        let now = (name.to_owned(), message.clone());
        if *self.drag.hover.borrow() == now { return plan.is_ok(); }
        self.clear_mark();
        self.say(&message);
        self.drag.hover.replace(now);
        let Ok(plan) = plan else { return false };
        let ui = self.window.global::<TaskDrag>();
        let mut mark = name.to_owned();
        if let Target::Row(row) = target && let Some(i) = self.task_at(row) {
            let m = self.model();
            if plan.zone == Zone::After && !self.tag_ordering() {
                // The line goes under the whole branch.
                let end = m.context[i].end;
                let last = self.visible.borrow().iter().enumerate().skip(row + 1)
                    .take_while(|(_, v)| v.is_some_and(|j| j > i && j < end)).last().map_or(row, |(n, _)| n);
                mark = format!("row:{last}");
            }
            if plan.zone == Zone::Inside && self.prefs.borrow().collapsed.contains(&m.items[i].id()) {
                let weak = Rc::downgrade(self);
                self.drag.expand.replace(Some(thurn_app::runtime::after(Duration::from_millis(650), move || {
                    if let Some(w) = weak.upgrade() { w.expand_for_drag(i); }
                })));
            }
        }
        ui.set_side(match plan.zone { Zone::Before => 1, Zone::After => 2, Zone::Inside => 3 });
        ui.set_indent(plan.indent as f32);
        ui.set_mark(mark.into());
        true
    }

    fn expand_for_drag(self: &Rc<Self>, i: usize) {
        self.drag.expand.take();
        if !self.drag.active() { return; }
        let id = self.model().items[i].id();
        if !self.prefs.borrow_mut().collapsed.remove(&id) { return; }
        self.drag.expanded.borrow_mut().push(id);
        self.fill(&self.selected_ids(), None);
    }

    fn drop_on(self: &Rc<Self>, name: &str, fraction: f32) -> bool {
        if !self.drag.active() { return false; }
        let plan = self.target(name).context("Choose a task").and_then(|t| self.plan_drop(&t, fraction));
        self.drag.dropped.set(true);
        self.finish_drag(plan.is_ok());
        match plan {
            Ok(plan) => self.commit_drop(plan),
            Err(e) => self.say(&e.to_string()),
        }
        self.busy.get()
    }

    pub(super) fn arrange(self: &Rc<Self>, direction: &str) {
        if !self.ready() { return; }
        if self.tag_ordering() {
            self.order_tag(direction, None);
            return;
        }
        if !self.manual() { return self.say("Choose manual order outside a filtered outline to reorder tasks."); }
        let m = self.model();
        let roots = m.roots(&self.selected());
        let Some(&i) = roots.first() else { return self.say("Select a task.") };
        let parent = m.context[i].parent;
        let siblings = m.siblings(i, parent);
        let pos = siblings.iter().position(|&j| i == j).unwrap();
        if !siblings[pos..].starts_with(&roots) { return self.say("Select adjacent siblings to move together."); }
        let (j, zone) = match direction {
            "in" if pos > 0 => (siblings[pos - 1], Zone::Inside),
            "out" if let Some(p) = parent => (p, Zone::After),
            "up" if pos > 0 => (siblings[pos - 1], Zone::Before),
            "down" if pos + roots.len() < siblings.len() => (siblings[pos + roots.len()], Zone::After),
            _ => return self.say("Cannot move farther in this direction."),
        };
        // Some lists nest but know no sibling order.
        let nests_only = m.lists[m.index(m.items[i].task.calendar)].task_capabilities().is_some_and(|c| c.hierarchy && !c.order);
        if direction == "out" && nests_only {
            let new_parent = m.context[j].parent.map(|p| m.items[p].task.binding.clone());
            let actions = roots.iter().map(|&k| {
                let item = &m.items[k];
                let edit = TaskEdit { parent: Some(new_parent.clone()), ..Default::default() };
                TaskAction::Edit(Box::new(item.clone()), edit, item.workflow.clone())
            }).collect();
            return self.save_at(actions, false, None, Some(m.items[j].clone()), |_| {});
        }
        self.move_branches(&roots, j, zone);
    }

    fn move_branches(self: &Rc<Self>, roots: &[usize], j: usize, zone: Zone) {
        let m = self.model();
        let actions = match m.move_actions(roots, j, zone) {
            Ok(a) => a,
            Err(e) => return self.say(&e.to_string()),
        };
        let open = (zone == Zone::Inside).then(|| m.items[j].id());
        self.save_at(actions, false, None, Some(m.items[j].clone()), move |w| {
            if let Some(id) = open { w.prefs.borrow_mut().collapsed.remove(&id); }
        });
    }

    fn plan_drop(&self, target: &Target, fraction: f32) -> Result<DropPlan> {
        ensure!(!self.dirty.get() && !self.busy.get(), "Finish editing first.");
        let ids = self.selected();
        ensure!(!ids.is_empty(), "Select tasks to move.");
        ensure!(!self.drag.active() || self.selected_ids() == *self.drag.ids.borrow(), "Selection changed. Drag again.");
        let m = self.model();
        let mut zone = Zone::Inside;
        let mut indent = 4;
        let roots = m.roots(&ids);
        let n = roots.len();
        let day = |date: Date, deadline: bool| {
            let verb = if deadline { "Set deadline" } else { "Plan" };
            (format!("{verb} {} · {}", date.strftime("%a %b %-d"), ids.len()), Action::Date(date, deadline))
        };
        let tag_order = matches!(target, Target::Row(_)) && self.tag_ordering();
        if !tag_order {
            for &i in &ids {
                let t = &m.items[i].task;
                t.check_edit(&m.lists[m.index(t.calendar)])?;
            }
        }
        let (message, action) = match target {
            Target::Day(d) => day(*d, self.deadline_drop.get()),
            Target::Row(row) if tag_order => {
                let from = self.selected_places();
                let to = self.place(*row).context("Choose a task")?;
                ensure!(from.len() == 1 && from[0].group == to.group && from[0] != to, "Choose one other row in the same group.");
                zone = if fraction < 0.5 { Zone::Before } else { Zone::After };
                let side = if zone == Zone::Before { "Before" } else { "After" };
                let title = self.task_at(*row).map(|j| m.items[j].task.summary.as_str()).unwrap_or_default();
                (format!("{side} {title} · this view only"), Action::OrderTag(*row))
            }
            Target::Row(row) => {
                let j = self.task_at(*row).context("Choose a task")?;
                ensure!(self.manual(), "Choose manual order and clear the filter to move branches.");
                zone = if fraction < 0.25 { Zone::Before } else if fraction > 0.75 { Zone::After } else { Zone::Inside };
                m.check_branches(&roots, j, zone)?;
                let row = &m.items[j];
                let base = m.project(&self.prefs.borrow().view).map_or(0, |p| m.items[p].task.depth);
                let depth = row.task.depth.saturating_sub(base);
                indent += depth.min(12) as i32 * 16;
                let verb = match zone { Zone::Before => "Before", Zone::After => "After", Zone::Inside => "Inside" };
                let parent = if zone == Zone::Inside { Some(j) } else { m.context[j].parent };
                let inherited = parent.map(|p| m.context[p].dates).unwrap_or_default();
                let mut message = format!("{verb} {} · level {} · {n} selected", row.task.summary, depth + 1 + usize::from(zone == Zone::Inside));
                for &i in roots.iter().filter(|&&i| m.context[i].parent != parent) {
                    let old = m.context[i].dates;
                    let new = inherited.for_child(&m.items, i);
                    if new == old { continue; }
                    if n > 1 {
                        message += " · inherited dates change";
                        break;
                    }
                    let day = |d: Option<Date>| d.map_or("none".into(), |d| d.to_string());
                    if old.plan != new.plan { message += &format!(" · plan {}", day(new.planned())); }
                    if old.deadline != new.deadline { message += &format!(" · due {}", day(new.due().map(|d| d.date()))); }
                }
                (message, Action::Branches(j, roots))
            }
            Target::Scope(view) => match view.as_str() {
                "Today" => day(jiff::Zoned::now().date(), false),
                "Flagged" => ("Flag selected tasks".into(), Action::Adjust("flag")),
                "Inbox" => ("Return to Inbox".into(), Action::Adjust("inbox")),
                "Completed" => {
                    ensure!(ids.iter().all(|&i| !m.items[i].finished()), "Choose open tasks to complete.");
                    ("Complete selected tasks".into(), Action::Complete)
                }
                "Review" => {
                    ensure!(ids.iter().all(|&i| m.items[i].workflow.project && !m.items[i].finished()), "Choose open projects to review.");
                    ("Review today".into(), Action::Review)
                }
                _ if let Some(tag) = view.strip_prefix("tag:") => {
                    let tags = |i: usize| m.lists[m.index(m.items[i].task.calendar)].task_capabilities().is_some_and(|c| c.categories);
                    ensure!(ids.iter().all(|&i| tags(i)), "This list does not support tags.");
                    (format!("Add tag · {tag}"), Action::Tag(tag.into()))
                }
                _ if let Some(j) = m.project(view) => {
                    m.check_branches(&roots, j, zone)?;
                    let mut path: Vec<_> = std::iter::successors(Some(j), |&i| m.context[i].parent).map(|i| m.items[i].task.summary.as_str()).collect();
                    path.reverse();
                    let list = &m.labels[m.index(m.items[j].task.calendar)];
                    (format!("Inside {} · {list} · {n} selected", path.join(" / ")), Action::Branches(j, roots))
                }
                _ => {
                    let j = m.lists.iter().position(|c| c.task_list_id().id.to_string() == *view).context("Choose a task list or project.")?;
                    let dest = &m.lists[j];
                    ensure!(dest.can_create_task(), "Destination list is read only.");
                    for &i in &roots {
                        let r = &m.items[i].task;
                        let c = &m.lists[m.index(r.calendar)];
                        ensure!(c.id != dest.id && c.account == dest.account && c.details.service == dest.details.service,
                            "Choose another list on the same account.");
                        ensure!(c.details.service != cal::Service::GraphTasks, "Move this task in Microsoft To Do.");
                        ensure!(c.is_local() || r.parent.is_none(), "Detach the subtask before moving it to another list.");
                        ensure!(c.details.service != cal::Service::GoogleTasks || m.context[i].end == i + 1, "Move Google subtasks separately first.");
                        for child in &m.items[i..m.context[i].end] { child.task.check_change(c, TaskChange::Delete)?; }
                    }
                    (format!("Move to {} · {n} selected", m.labels[j]), Action::List(j, roots))
                }
            },
        };
        Ok(DropPlan { message, zone, indent, action })
    }

    fn commit_drop(self: &Rc<Self>, plan: DropPlan) {
        match plan.action {
            Action::Branches(j, roots) => self.move_branches(&roots, j, plan.zone),
            Action::List(j, roots) => {
                let m = self.model();
                let list = m.lists[j].task_list_id();
                self.submit(roots.into_iter().map(|i| TaskAction::Move(Box::new(m.items[i].clone()), list)).collect(), false);
            }
            Action::Tag(tag) => self.add_tag(&tag),
            Action::OrderTag(row) => { self.order_tag("drop", Some((row, plan.zone == Zone::After))); }
            Action::Adjust(kind) => self.adjust(kind),
            Action::Complete => self.complete(&self.selected(), true, false),
            Action::Date(day, deadline) => self.schedule(day, deadline),
            Action::Review => {
                let m = self.model();
                let today = jiff::Zoned::now().date().to_string();
                self.submit(self.selected().into_iter().map(|i| {
                    let row = &m.items[i];
                    let mut flow = row.workflow.clone();
                    flow.review = Some(today.clone());
                    TaskAction::Edit(Box::new(row.clone()), TaskEdit::default(), flow)
                }).collect(), false);
            }
        }
    }

    fn add_tag(self: &Rc<Self>, tag: &str) {
        if !self.ready() { return; }
        let m = self.model();
        let mut actions = Vec::new();
        for i in self.selected() {
            let r = &m.items[i];
            let list = &m.lists[m.index(r.task.calendar)];
            if !list.task_capabilities().is_some_and(|c| c.categories) || r.task.check_edit(list).is_err() {
                return self.say("Select editable tasks from lists that support tags.");
            }
            if thurn_app::tasks::organize::has(r, tag) { continue; }
            let mut tags = r.task.categories.clone();
            tags.push(tag.into());
            actions.push(TaskAction::Edit(Box::new(r.clone()), TaskEdit { categories: Some(tags), ..Default::default() }, r.workflow.clone()));
        }
        self.submit(actions, false);
    }
}

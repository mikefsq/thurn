//! Move tasks with the pointer or Alt and arrows. Hover, drop and keys share the same checks.
use super::*;
use thurn_app::tasks::{drag::{self, Action}, moving::Zone};

pub(super) enum Target { Row(usize), Scope(String), Day(Date) }

struct DropPlan { message: String, zone: Zone, indent: i32, action: Action }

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
        match self.model().arrange(&self.selected(), direction) {
            Ok((actions, j, zone)) => self.save_move(actions, j, zone),
            Err(e) => self.say(&e.to_string()),
        }
    }

    fn save_move(self: &Rc<Self>, actions: Vec<TaskAction>, j: usize, zone: Zone) {
        let m = self.model();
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
        let tag_order = matches!(target, Target::Row(_)) && self.tag_ordering();
        if !tag_order {
            m.check_drag(&ids)?;
        }
        let (message, action) = match target {
            Target::Day(d) => drag::day(ids.len(), *d, self.deadline_drop.get()),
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
                let (message, action, depth) = m.row_drop(&ids, j, zone, &self.prefs.borrow().view)?;
                indent += depth.min(12) as i32 * 16;
                (message, action)
            }
            Target::Scope(view) => m.scope_drop(&ids, view, jiff::ZonedDateTime::now().date())?,
        };
        Ok(DropPlan { message, zone, indent, action })
    }

    fn commit_drop(self: &Rc<Self>, plan: DropPlan) {
        match plan.action {
            Action::Branches(j, roots) => match self.model().move_actions(&roots, j, plan.zone) {
                Ok(actions) => self.save_move(actions, j, plan.zone),
                Err(e) => self.say(&e.to_string()),
            },
            Action::List(j, roots) => {
                let m = self.model();
                self.submit(m.move_list_actions(&roots, m.lists[j].task_list_id()), false);
            }
            Action::Tag(tag) => self.add_tag(&tag),
            Action::OrderTag(row) => { self.order_tag("drop", Some((row, plan.zone == Zone::After))); }
            Action::Adjust(kind) => self.adjust(kind),
            Action::Complete => self.complete(&self.selected(), true, false),
            Action::Date(day, deadline) => self.schedule(day, deadline),
            Action::Review => {
                let actions = self.model().review_today_actions(&self.selected(), jiff::ZonedDateTime::now().date());
                self.submit(actions, false);
            }
        }
    }

    fn add_tag(self: &Rc<Self>, tag: &str) {
        if !self.ready() { return; }
        match self.model().add_tag_actions(&self.selected(), tag) {
            Ok(actions) => self.submit(actions, false),
            Err(e) => self.say(&e.to_string()),
        }
    }
}

//! Project review: queue, panel above the outline and the next date.
use super::*;
use slint::LogicalPosition as Point;
use crate::ui::tasks::{PlanReview, TaskPlanner};
use slint::ComponentHandle;

impl TaskWindow {
    pub(super) fn review_queue(&self, today: Date) -> Vec<usize> {
        let m = self.model();
        let mut queue: Vec<_> = m.items.iter().enumerate()
            .filter(|(i, r)| thurn_app::tasks::outline::matches_view("Review", r, &m.context[*i], today)).map(|(i, _)| i).collect();
        queue.sort_by_key(|&i| &m.items[i].workflow.review);
        let mut current = self.reviewing.borrow_mut();
        // Follow the old queue across a save or sync, even if several projects
        // left it or new projects stand ahead of the cursor.
        let order: Vec<_> = queue.iter().map(|&i| m.items[i].id()).collect();
        let previous = self.review_order.replace(order.clone());
        if current.as_ref().is_none_or(|id| !order.contains(id)) {
            let remaining: HashSet<_> = order.iter().collect();
            *current = previous.iter().position(|id| Some(id) == current.as_ref())
                .and_then(|pos| previous[pos + 1..].iter().chain(&previous[..pos]).find(|id| remaining.contains(id)).cloned())
                .or_else(|| order.first().cloned());
        }
        queue
    }

    /// Project under review and the queue around it.
    fn reviewed(&self, today: Date) -> Option<(Vec<usize>, usize)> {
        let m = self.model();
        let queue = self.review_queue(today);
        let current = self.reviewing.borrow();
        let pos = queue.iter().position(|&i| current.as_deref() == Some(&m.items[i].id()))?;
        Some((queue, pos))
    }

    pub(super) fn review_panel(&self, today: Date) -> Option<usize> {
        let (queue, pos) = self.reviewed(today)?;
        let m = self.model();
        let i = queue[pos];
        let flow = &m.items[i].workflow;
        let ctx = &m.context[i];
        let date = |s: &Option<String>| s.as_ref().and_then(|v| v.parse().ok()).map_or_else(|| "Never".into(), |d| dates::relative(d, today));
        let p = self.window.global::<TaskPlanner>();
        let left = ctx.end - i - 1 - ctx.completed;
        let work = match left {
            0 if ctx.completed > 0 => "All tasks complete".into(),
            0 => "No tasks yet".into(),
            1 => "1 task left".into(),
            _ => format!("{left} tasks left"),
        };
        p.set_review(PlanReview {
            count: format!("Project {} of {}  ·  {work}", pos + 1, queue.len()).into(),
            previous: pos > 0,
            next: pos + 1 < queue.len(),
            last: format!("Last reviewed · {}", date(&flow.last_review)).into(),
            due: format!("Due {}", date(&flow.review)).into(),
            every: match flow.review_days { 1 => "Daily".into(), 0 | 7 => "Weekly".into(), n => format!("Every {n} days").into() },
        });
        p.set_reviewing(true);
        Some(i)
    }

    /// Project shown in the panel.
    fn in_review(&self) -> Option<usize> {
        let m = self.model();
        let id = self.reviewing.borrow().clone()?;
        m.items.iter().position(|r| r.id() == id)
    }

    pub(super) fn step_review(self: &Rc<Self>, by: isize) {
        let Some((queue, pos)) = self.reviewed(jiff::Zoned::now().date()) else { return };
        let Some(&i) = pos.checked_add_signed(by).and_then(|n| queue.get(n)) else { return };
        if !self.ready() { return; }
        self.reviewing.replace(Some(self.model().items[i].id()));
        self.navigation();
        self.redraw(&[]);
    }

    pub(super) fn review_done(self: &Rc<Self>) {
        if let Some(i) = self.in_review() { self.mark_reviewed(&[i]); }
    }

    fn save_review(self: &Rc<Self>, item: &TaskItem, change: impl FnOnce(&mut cal::Workflow)) {
        let mut flow = item.workflow.clone();
        change(&mut flow);
        self.submit(vec![TaskAction::Edit(Box::new(item.clone()), TaskEdit::default(), flow)], false);
    }

    pub(super) fn pick_review(self: &Rc<Self>, at: Point) {
        let Some(item) = self.in_review().map(|i| self.model().items[i].clone()) else { return };
        let initial = item.workflow.review.as_ref().and_then(|v| v.parse().ok()).map(TaskDate::Day);
        let weak = Rc::downgrade(self);
        self.pick(at, "Next review", initial, false, move |value| {
            let Some(w) = weak.upgrade().filter(|w| w.ready()) else { return };
            w.save_review(&item, |flow| flow.review = match value {
                Some(TaskDate::Day(d)) => Some(d.to_string()),
                _ => { flow.review_days = 0; None }
            });
        });
    }

    pub(super) fn review_interval(self: &Rc<Self>) {
        if !self.ready() { return; }
        let Some(item) = self.in_review().map(|i| self.model().items[i].clone()) else { return };
        let days = if item.workflow.review_days == 0 { 7 } else { item.workflow.review_days };
        self.ask("Review Interval", "Days", &days.to_string(), "Save", move |w, text| {
            if !w.ready() { return; }
            match text.parse::<u16>() {
                Ok(days) if days > 0 => w.save_review(&item, |flow| flow.review_days = days),
                _ => w.say("Enter a positive number of days."),
            }
        });
    }

    pub(super) fn mark_reviewed(self: &Rc<Self>, ids: &[usize]) {
        if !self.ready() { return; }
        let today = jiff::Zoned::now().date();
        let m = self.model();
        let mut actions = Vec::new();
        for &i in ids {
            let item = &m.items[i];
            let mut flow = item.workflow.clone();
            if !flow.project { return self.say("Choose projects to review."); }
            if flow.review_days == 0 { flow.review_days = 7; }
            let Ok(next) = today.checked_add(i64::from(flow.review_days).days()) else { return self.say("Review date is out of range.") };
            flow.last_review = Some(today.to_string());
            flow.review = Some(next.to_string());
            actions.push(TaskAction::Edit(Box::new(item.clone()), TaskEdit::default(), flow));
        }
        self.submit(actions, false);
    }
}

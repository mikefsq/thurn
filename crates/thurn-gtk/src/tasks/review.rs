use super::*;
use thurn_app::tasks::review;

impl TaskWindow {
    pub(super) fn review_queue(&self, today: Date) -> Vec<usize> {
        review::queue(&self.model(), today, &mut self.reviewing.borrow_mut(), &mut self.positions.review_order.borrow_mut())
    }

    pub(super) fn review_panel(self: &Rc<Self>, today: Date) -> Option<usize> {
        let m = self.model();
        let queue = self.review_queue(today);
        let pos = queue
            .iter()
            .position(|&i| self.reviewing.borrow().as_deref() == Some(&m.items[i].id()))?;
        let i = queue[pos];
        let project = &m.items[i];
        let flow = &project.workflow;
        let ctx = &m.context[i];
        let total = ctx.end - i - 1;
        let panel = column();
        pad(&panel, 6);
        let bar = line();
        let count = label(&format!(
            "Project {} of {}  ·  {} remaining",
            pos + 1,
            queue.len(),
            total - ctx.completed
        ));
        count.set_hexpand(true);
        bar.append(&count);
        for (icon, tip, idx) in [
            ("go-previous-symbolic", "Previous project", pos.checked_sub(1)),
            ("go-next-symbolic", "Next project", Some(pos + 1)),
        ] {
            let b = widgets::icon(icon, tip);
            if let Some(&j) = idx.and_then(|n| queue.get(n)) {
                let key = m.items[j].id();
                self.click(&b, move |w| {
                    if w.ready() {
                        w.reviewing.replace(Some(key.clone()));
                        w.navigation();
                        w.redraw(&[]);
                    }
                });
            } else {
                b.set_sensitive(false)
            }
            bar.append(&b);
        }
        let mark = button("Mark Reviewed", "Schedule the next review and continue");
        mark.add_css_class("suggested-action");
        self.click(&mark, move |w| w.mark_reviewed(&[i]));
        bar.append(&mark);
        panel.append(&bar);
        let dates = line();
        let fmt = |s: &Option<String>| {
            s.as_ref()
                .and_then(|v| v.parse().ok())
                .map(|d| dates::relative(d, today))
                .unwrap_or_else(|| "Never".into())
        };
        let last = label(&format!("Last reviewed · {}", fmt(&flow.last_review)));
        last.set_hexpand(true);
        last.add_css_class("dim-label");
        dates.append(&last);
        let next = button(&format!("Due {}", fmt(&flow.review)), "Reschedule this review");
        next.add_css_class("flat");
        let weak = Rc::downgrade(self);
        let initial = flow.review.as_ref().and_then(|v| v.parse().ok()).map(TaskDate::Day);
        let item = project.clone();
        next.connect_clicked(move |b| {
            let weak = weak.clone();
            let item = item.clone();
            widgets::pick(b, "Next review", initial.clone(), false, move |value| {
                if let Some(w) = weak.upgrade()
                    && w.ready()
                {
                    w.submit(vec![review::reschedule(&item, value)], false);
                }
            });
        });
        dates.append(&next);
        let interval = button(
            &format!(
                "Every {} days",
                if flow.review_days == 0 { 7 } else { flow.review_days }
            ),
            "Change review interval",
        );
        interval.add_css_class("flat");
        let item = project.clone();
        self.click(&interval, move |w| {
            if !w.ready() {
                return;
            }
            let weak = Rc::downgrade(w);
            let item = item.clone();
            let days = item.workflow.review_days;
            dialogs::ask_text(
                &w.window,
                "Review Interval",
                "Days",
                &if days == 0 { 7 } else { days }.to_string(),
                "Save",
                move |text| {
                    let Some(w) = weak.upgrade() else { return };
                    if !w.ready() {
                        return;
                    }
                    match review::interval(&item, &text) {
                        Ok(action) => w.submit(vec![action], false),
                        Err(e) => w.say(&e.to_string()),
                    }
                },
            );
        });
        dates.append(&interval);
        panel.append(&dates);
        self.planner.append(&panel);
        Some(i)
    }
    pub(super) fn mark_reviewed(self: &Rc<Self>, ids: &[usize]) {
        if !self.ready() {
            return;
        }
        match review::mark_reviewed(&self.model(), ids, jiff::Zoned::now().date()) {
            Ok(actions) => self.submit(actions, false),
            Err(e) => self.say(&e.to_string()),
        }
    }
}

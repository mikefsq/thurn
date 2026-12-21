use super::*;

impl TaskWindow {
    pub(super) fn review_queue(&self, today: Date) -> Vec<usize> {
        let m = self.model();
        let mut queue: Vec<_> = m
            .items
            .iter()
            .enumerate()
            .filter(|(i, r)| outline::matches_view("Review", r, &m.context[*i], today))
            .map(|(i, _)| i)
            .collect();
        queue.sort_by_key(|&i| &m.items[i].workflow.review);
        let mut current = self.reviewing.borrow_mut();
        // Follow the old queue across a save or sync, even if several projects
        // disappeared or new projects were inserted ahead of the cursor.
        let order: Vec<_> = queue.iter().map(|&i| m.items[i].id()).collect();
        let previous = self.positions.review_order.replace(order.clone());
        if current.as_ref().is_none_or(|id| !order.contains(id)) {
            let remaining: HashSet<_> = order.iter().collect();
            *current = previous
                .iter()
                .position(|id| Some(id) == current.as_ref())
                .and_then(|pos| {
                    previous[pos + 1..]
                        .iter()
                        .chain(&previous[..pos])
                        .find(|id| remaining.contains(id))
                        .cloned()
                })
                .or_else(|| order.first().cloned());
        }
        queue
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
                .map(|d| widgets::relative(d, today))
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
                    let mut flow = item.workflow.clone();
                    flow.review = match value {
                        Some(TaskDate::Day(d)) => Some(d.to_string()),
                        _ => {
                            flow.review_days = 0;
                            None
                        }
                    };
                    w.submit(
                        vec![TaskAction::Edit(Box::new(item.clone()), TaskEdit::default(), flow)],
                        false,
                    );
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
                    let Some(days) = text.trim().parse::<u16>().ok().filter(|d| *d > 0) else {
                        return w.say("Enter a positive number of days.");
                    };
                    let mut flow = item.workflow.clone();
                    flow.review_days = days;
                    w.submit(
                        vec![TaskAction::Edit(Box::new(item.clone()), TaskEdit::default(), flow)],
                        false,
                    );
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
        let today = jiff::Zoned::now().date();
        let m = self.model();
        let mut actions = Vec::new();
        for &i in ids {
            let item = &m.items[i];
            let mut flow = item.workflow.clone();
            if !flow.project {
                return self.say("Choose projects to review.");
            }
            if flow.review_days == 0 {
                flow.review_days = 7
            }
            let Ok(next) = today.checked_add(i64::from(flow.review_days).days()) else {
                return self.say("Review date is out of range.");
            };
            flow.last_review = Some(today.to_string());
            flow.review = Some(next.to_string());
            actions.push(TaskAction::Edit(Box::new(item.clone()), TaskEdit::default(), flow));
        }
        self.submit(actions, false);
    }
}

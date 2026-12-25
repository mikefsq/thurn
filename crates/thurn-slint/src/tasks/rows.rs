//! What one task row shows, and its date popups.
use super::*;
use thurn_pim::calendar::MailSource;

impl TaskWindow {
    pub(super) fn task_row(&self, m: &Model, i: usize, hit: bool, group: &str, layout: &outline::Layout<'_>) -> TaskRow {
        let outline::Layout { day, project, aggregate, compact, planning, tagged, view, query, cfg } = *layout;
        let r = &m.items[i];
        let t = &r.task;
        let ctx = &m.context[i];
        let list = &m.lists[m.index(t.calendar)];
        let has_children = !planning && !tagged && ctx.end > i + 1;
        let can_collapse = query.is_empty() && !planning && !view.starts_with("tag:")
            && (!VIEWS.contains(&view) || matches!(view, "All Tasks" | "Projects"));
        let collapsed = can_collapse && self.prefs.borrow().collapsed.contains(&r.id());
        let depth = t.depth.saturating_sub(project.map_or(0, |p| m.items[p].task.depth)).min(12);
        let refused = t.check_change(list, TaskChange::SetDone(!t.done)).err();
        let writable = t.check_edit(list).is_ok();
        let repeats = r.workflow.repeat_days > 0 || t.repeat_rule.is_some();

        let mut parts = Vec::new();
        if view == "Changed" && let Some(at) = t.changed() {
            let action = t.activity.first().filter(|(ts, _)| *ts == at).map_or("Modified", |(_, verb)| verb);
            parts.push(format!("{action} · {}", at.to_zoned(jiff::tz::TimeZone::system()).strftime("%b %-d, %H:%M")));
        }
        let owner = |item: &TaskItem| match &item.workflow.assignment {
            cal::Assignment::Mine => None,
            cal::Assignment::Delegated(person) => Some(format!("Delegated to {person}")),
            cal::Assignment::Waiting(person) => Some(format!("Waiting for {person}")),
        };
        parts.extend(owner(r));
        if repeats { parts.push("Repeats".into()); }
        if let Some(action) = t.pending_action() { parts.push(format!("Pending {action}")); }
        if !hit { parts.push("Parent".into()); }
        if let Some(issue) = t.hierarchy_issue { parts.push(issue.into()); }
        if t.cancelled { parts.push("Cancelled".into()); }
        if let Some((why, _)) = m.block_reason(i) { parts.push(why); }
        if r.workflow.inbox && view != "Inbox" { parts.push("Inbox".into()); }
        if t.priority > 0 { parts.push(format!("P{}", t.priority)); }
        let overview = hit && r.workflow.project && !r.finished() && query.is_empty()
            && (view == "Projects" || view.starts_with("folder:") || view.starts_with("project:"));
        let total = ctx.end - i - 1;
        let remaining = total - ctx.completed;
        let mut next_action = String::new();
        let mut next_tip = String::new();
        if overview {
            if let Some(next) = ctx.next_action {
                let title = &m.items[next].task.summary;
                next_action = format!("Next · {title}");
                next_tip = format!("Open next available task · {title}");
            } else if total == 0 && writable && list.can_create_task() && !ctx.unresolved
                && list.task_capabilities().is_some_and(|caps| caps.hierarchy)
            {
                next_action = "Add first task…".into();
                next_tip = format!("Add a task to {}", t.summary);
            } else if total == 0 {
                parts.push("No tasks".into());
            } else if remaining > 0 && ctx.blocker.is_none() && r.workflow.assignment.is_mine() {
                let reason = (i + 1..ctx.end).find(|&j| !m.items[j].finished())
                    .and_then(|j| owner(&m.items[j]).or_else(|| m.block_reason(j).map(|(why, _)| why)));
                parts.push(reason.unwrap_or_else(|| "No available tasks".into()));
            }
        }
        let status = !parts.is_empty();
        if aggregate {
            if !((view == "Projects" || view.starts_with("folder:")) && !r.workflow.project && ctx.parent.is_some()) {
                parts.push(list.display_label());
            }
            if let Some(p) = ctx.parent && (matches!(view, "Upcoming" | "Today" | "Inbox") || view.starts_with("day:")) {
                parts.push(m.items[p].task.summary.clone());
            }
        }
        let info = if !parts.is_empty() && (!compact || status) { parts.join(" · ") } else { String::new() };
        let beside = compact && view == "Today";
        if !t.categories.is_empty() { parts.push(t.categories.join(", ")); }

        let (mut progress, mut progress_tip, mut ratio) = (String::new(), String::new(), -1.);
        if r.workflow.project && ctx.end > i + 1 {
            progress = format!("{} of {total}", ctx.completed);
            progress_tip = format!("{} · {progress} complete", if r.workflow.sequential { "Sequential" } else { "Parallel" });
            if overview {
                progress = if remaining == 0 { "All done".into() } else { format!("{remaining} left") };
                progress_tip += &format!(" · {remaining} remaining");
            }
            parts.push(progress_tip.clone());
            if !compact { ratio = ctx.completed as f32 / total as f32; }
        }
        let mark = |on: bool, name: &str, parts: &mut Vec<String>| {
            let on = on && !compact;
            if on { parts.push(name.into()); }
            on
        };
        let notes = mark(!t.description.is_empty(), "Notes", &mut parts);
        let alarm = mark(!t.alarms.is_empty(), "Reminder", &mut parts);
        let repeats = mark(repeats, "Repeats", &mut parts);
        if r.workflow.source.is_some() { parts.push("Linked email".into()); }

        let due = ctx.dates.due();
        let when = |date: Date, time: Option<cal::CalendarTime>| {
            let mut label = dates::relative(date, day);
            if let Some(t) = time {
                let twelve = cfg.is_some_and(|cfg| cfg.calendar.twelve_hour());
                label += &t.strftime(if twelve { " %-I:%M %p" } else { " %H:%M" }).to_string();
            }
            label
        };
        let mut task_due = DateMark::default();
        if overview && let Some(j) = ctx.next_due && let Some(deadline) = m.context[j].dates.due() {
            let date = deadline.date();
            let when = when(date, m.items[j].task.due_has_time().then_some(deadline));
            let label = if date < day { "Task overdue" } else { "Task due" };
            let tip = format!("{} · {label} {when}", m.items[j].task.summary);
            parts.push(tip.clone());
            task_due = DateMark {
                text: format!("{label} {when}").into(),
                tip: tip.into(),
                tone: if date < day { MarkTone::Late } else if date == day { MarkTone::Today } else { MarkTone::Plain },
            };
        }
        if !next_action.is_empty() { parts.push(next_action.clone()); }
        let mut date_mark = |planned: bool, date: Option<Date>| {
            let Some(date) = date else { return DateMark::default() };
            let late = !planned && date < day && !r.finished();
            let name = if planned { "Planned" } else if late { "Overdue" } else { "Due" };
            let time = if planned {
                r.work_block().and_then(|b| b.bounds()).map(|(start, _)| cal::Tz::LOCAL.display(start))
            } else {
                ctx.dates.deadline.filter(|&(_, j)| m.items[j].task.due_has_time()).map(|(dt, _)| dt)
            };
            let when = when(date, time);
            let source = if planned { ctx.dates.plan.map(|v| v.1) } else { ctx.dates.deadline.map(|v| v.1) };
            let origin = source.filter(|&j| j != i).map(|j| format!(" · from {}", m.items[j].task.summary)).unwrap_or_default();
            let caption = if view == "Inbox" && late { format!("Overdue · {when}") } else { format!("{name} {when}") };
            parts.push(format!("{caption}{origin}"));
            if compact && planned && due.is_some() { return DateMark::default(); }
            DateMark {
                text: if origin.is_empty() { caption } else { format!("↳ {caption}") }.into(),
                tip: format!("{name} {date}{origin}").into(),
                tone: if late { MarkTone::Late } else if !planned && date == day { MarkTone::Today } else { MarkTone::Plain },
            }
        };
        let due_mark = date_mark(false, due.as_ref().map(|d| d.date()));
        let plan_mark = date_mark(true, ctx.dates.planned());

        let mut flag_tip = if r.workflow.flagged { "Remove flag · this device" } else { "Flag on this device" }.to_owned();
        let flag = if let Some(j) = ctx.flag_from.filter(|&j| j != i) {
            let why = format!("Flagged by {}", m.items[j].task.summary);
            flag_tip = format!("{why} · click to flag directly");
            parts.push(why);
            2
        } else if r.workflow.flagged {
            parts.push("Flagged".into());
            1
        } else {
            0
        };
        if aggregate { parts.push(m.labels[m.index(t.calendar)].clone()); }
        let badge = if planning && let Ok(date) = group.parse::<Date>() {
            match (ctx.dates.planned() == Some(date), due.as_ref().is_some_and(|d| d.date() == date)) {
                (true, true) => "Plan + due",
                (_, true) => "Due",
                _ => "Plan",
            }
        } else {
            ""
        };
        TaskRow {
            kind: RowKind::Task,
            title: t.summary.as_str().into(),
            tip: format!("{}\n{}", t.summary, parts.join(" · ")).into(),
            label: format!("{}, level {}, {}", t.summary, t.depth + 1, parts.join(", ")).into(),
            level: t.depth as i32 + 1,
            info: if beside { "" } else { &info }.into(),
            side_info: if beside { &info } else { "" }.into(),
            tags: if compact { ModelRc::default() } else { outline::strings(t.categories.iter().take(2)) },
            indent: if planning || tagged { 8 } else { 4 + depth as i32 * 16 },
            done: t.done,
            dim: r.finished() || !hit,
            project: r.workflow.project,
            can_check: refused.is_none(),
            check_tip: refused.map_or_else(|| if t.done { "Completed · click to reopen".into() } else { String::new() }, |e| e.to_string()).into(),
            check_label: format!("{} {}", if t.done { "Reopen" } else { "Complete" }, t.summary).into(),
            tree: !planning && !tagged,
            children: has_children,
            can_collapse,
            collapsed,
            badge: badge.into(),
            progress: progress.into(),
            progress_tip: progress_tip.into(),
            next_action: next_action.into(),
            next_tip: next_tip.into(),
            task_due,
            ratio,
            notes,
            alarm,
            repeats,
            mail: r.workflow.source.is_some(),
            due: due_mark,
            planned: plan_mark,
            writable,
            flag,
            flag_tip: flag_tip.into(),
            stripe: cfg.filter(|_| aggregate).map(|c| color(&c.account_color(&list.account))).unwrap_or_default(),
            ..Default::default()
        }
    }

    pub(super) fn open_source(&self, link: &MailSource) {
        let Some(g) = self.gui.upgrade() else { return };
        match link.resolve(&g.store) {
            Ok(r) => g.open_message(r),
            Err(e) => self.say(&e.to_string()),
        }
    }

    pub(super) fn pick_dates(self: &Rc<Self>, planned: bool) {
        self.date_popup(self.selected(), self.row_anchor(), planned);
    }

    /// Lower left of the cursor row, for popups that belong to the selection.
    pub(super) fn row_anchor(&self) -> Point {
        let ui = self.window.global::<Outline>();
        Point::new(ui.get_cursor_x(), ui.get_cursor_y())
    }

    pub(super) fn date_popup(self: &Rc<Self>, ids: Vec<usize>, at: Point, planned: bool) {
        let name = if planned { "Planned" } else { "Deadline" };
        if self.organizing() && ids == self.selected() { return self.pick_field(name, at); }
        if !self.ready() || !self.check_field(&ids, name) { return; }
        let m = self.model();
        let caps = |m: &Model, i: usize| m.lists[m.index(m.items[i].task.calendar)].task_capabilities().unwrap();
        let value = |i: usize| if planned { m.items[i].planned().map(TaskDate::Day) } else { m.items[i].task.deadline.clone() };
        let mut initial = value(ids[0]);
        let mut title = name.to_owned();
        if ids.len() > 1 {
            title += &format!(" · {} tasks", ids.len());
            if ids.iter().any(|&i| value(i) != initial) {
                title += " · mixed";
                initial = None;
            }
        }
        let timed = !planned && ids.iter().all(|&i| caps(&m, i).timed);
        if planned && ids.iter().any(|&i| !caps(&m, i).planned) {
            title += if ids.iter().all(|&i| !caps(&m, i).planned) { " · on this device" } else { " · some plans stay local" };
        }
        if !planned && !timed { title += " · dates only"; }
        let weak = Rc::downgrade(self);
        self.pick(at, &title, initial, timed, move |date| {
            let Some(w) = weak.upgrade() else { return };
            if !w.ready() { return; }
            let mut actions = vec![];
            for &i in &ids {
                let row = &m.items[i];
                let mut flow = row.workflow.clone();
                let mut edit = TaskEdit::default();
                if planned {
                    let day = match date { Some(TaskDate::Day(d)) => Some(d), _ => None };
                    if row.planned() == day { continue; }
                    if caps(&m, i).planned {
                        edit.planned = Some(day);
                        flow.planned = None;
                    } else {
                        flow.planned = day.map(|v| v.to_string());
                    }
                } else {
                    let new = match &date {
                        Some(TaskDate::Day(day)) if ids.len() > 1 && !timed => Some(planner::deadline_on(&row.task.deadline, *day)),
                        _ => date.clone(),
                    };
                    if new == row.task.deadline { continue; }
                    edit.deadline = Some(new);
                }
                actions.push(TaskAction::Edit(Box::new(row.clone()), edit, flow));
            }
            w.submit(actions, false);
        });
    }
}

/// `#rrggbb` as a Slint colour.
pub(super) fn color(hex: &str) -> slint::Color {
    u32::from_str_radix(hex.trim_start_matches('#'), 16).map_or_else(|_| Default::default(), |v| slint::Color::from_argb_encoded(0xff00_0000 | v))
}

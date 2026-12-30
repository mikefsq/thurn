//! Days: month grid, week strip, calendar events and date groups.
use super::*;
use slint::LogicalPosition as Point;
use crate::ui::tasks::{PlanDay, TaskPlanner};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::collections::BTreeMap;
pub use thurn_app::tasks::planner::*;

pub enum Row { Task(usize, bool), Event(Event), Section(Section) }

pub struct Event { pub time: String, pub summary: String, pub id: i64, pub uid: String, pub start: Timestamp }

pub struct Section {
    /// Fold key.
    pub key: String,
    pub group: String,
    pub title: String,
    pub day: Option<Date>,
    pub count: usize,
    pub closed: bool,
    pub error: bool,
}

#[derive(Default)]
pub struct Agenda {
    request: Option<(Date, Date)>,
    serial: u64,
    events: Vec<cal::Occurrence>,
    error: bool,
    loading: bool,
    pub(super) conflicts: HashSet<usize>,
    #[cfg(test)]
    pub(super) clock: Option<Timestamp>,
}

pub(super) fn connect(w: &Rc<TaskWindow>) {
    let p = w.window.global::<TaskPlanner>();
    let weak = Rc::downgrade(w);
    p.on_run(move |action| if let Some(w) = weak.upgrade() { w.run_planner(&action); });
    let weak = Rc::downgrade(w);
    p.on_flip(move |name, on| {
        let Some(w) = weak.upgrade() else { return };
        match name.as_str() {
            "events" => {
                w.prefs.borrow_mut().hide_events = !on;
                w.draw();
            }
            "match-all" => w.reorganize(|c| c.all = on),
            _ => w.reorganize(|c| c.retired = on),
        }
    });
    let weak = Rc::downgrade(w);
    p.on_day(move |day, extend| if let Some(w) = weak.upgrade() && let Ok(day) = day.parse() { w.choose_day(day, extend); });
    let weak = Rc::downgrade(w);
    p.on_shift_month(move |by| {
        if let Some(w) = weak.upgrade() && let Ok(next) = w.month.get().checked_add(by.months()) && (1..=9998).contains(&next.year()) {
            w.month.set(next);
            w.month_grid();
        }
    });
    let weak = Rc::downgrade(w);
    p.on_set_drop_mode(move |mode| if let Some(w) = weak.upgrade() {
        w.deadline_drop.set(mode == 1);
        w.window.global::<TaskPlanner>().set_drop_mode(mode);
    });
    let weak = Rc::downgrade(w);
    p.on_review_date(move |x, y| if let Some(w) = weak.upgrade() { w.pick_review(Point::new(x, y)); });
}

fn rows<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> { ModelRc::new(VecModel::from(rows)) }

impl TaskWindow {
    fn run_planner(self: &Rc<Self>, action: &str) {
        match action {
            "find-work" | "conflicts" | "reschedule" => self.plan_action(action),
            "today" => self.choose_day(jiff::ZonedDateTime::now().date(), false),
            "new-tag" => self.name_tag(None, String::new()),
            "all-tags" => self.reorganize(|c| c.selected.clear()),
            "new-folder" => self.folder(None),
            "collapse-projects" => self.fold_projects(true),
            "expand-projects" => self.fold_projects(false),
            "all-projects" => if self.ready() {
                self.prefs.borrow_mut().view = "Projects".into();
                self.reorganize(|c| c.projects.clear());
            },
            "add-task" => self.capture(false, None, None),
            "previous-review" => self.step_review(-1),
            "next-review" => self.step_review(1),
            "mark-reviewed" => self.review_done(),
            _ => self.review_interval(),
        }
    }

    pub(super) fn schedule(self: &Rc<Self>, day: Date, deadline: bool) {
        if !self.ready() { return; }
        match self.model().schedule_actions(&self.selected(), day, deadline) {
            Ok(actions) => self.submit(actions, false),
            Err(err) => self.say(&err.to_string()),
        }
    }

    pub(super) fn choose_day(self: &Rc<Self>, day: Date, extend: bool) {
        if !self.ready() { return; }
        let anchor = range(&self.prefs.borrow().view).filter(|_| extend).map_or(day, |p| p.0);
        let (first, last) = (anchor.min(day), anchor.max(day));
        if last > first.saturating_add(41.days()) { return self.say("Select up to six weeks."); }
        self.prefs.borrow_mut().view = if first == last { format!("day:{day}") } else { format!("day:{first}..{last}") };
        if self.saved_view.take().is_some() {
            self.set_search("");
            self.set_sort(0);
        }
        self.month.set(day.first_of_month());
        self.navigation();
        self.redraw(&[]);
    }

    fn plan_day(&self, day: Date, text: String, today: Date, marked: bool, other: bool) -> PlanDay {
        PlanDay {
            date: day.to_string().into(),
            number: day.day().to_string().into(),
            text: text.into(),
            tip: format!("{} · Shift-click to extend · Drop tasks to schedule", day.strftime("%A, %B %-d")).into(),
            chosen: range(&self.prefs.borrow().view).is_some_and(|(a, z)| day >= a && day <= z),
            today: day == today,
            marked,
            other,
        }
    }

    /// Empty the bar above the outline before each render.
    pub(super) fn clear_planner(&self) {
        let p = self.window.global::<TaskPlanner>();
        p.set_tools(false);
        p.set_workload("".into());
        self.agenda.borrow_mut().conflicts.clear();
        p.set_reviewing(false);
        p.set_strip(Default::default());
        p.set_organize("".into());
    }

    pub(super) fn month_grid(&self) {
        if !self.prefs.borrow().mini_calendar { return; }
        let today = jiff::ZonedDateTime::now().date();
        let month = self.month.get();
        let sunday = self.gui.upgrade().is_some_and(|g| g.cfg().calendar.sunday_first());
        let start = if sunday { month - i64::from(month.weekday().to_sunday_zero_offset()).days() } else { cal::week_start(month) };
        let m = self.model();
        let marks: HashSet<_> = m.items.iter().enumerate().filter(|(_, r)| !r.finished())
            .flat_map(|(i, _)| thurn_app::tasks::planner::dates(m.context[i].dates)).collect();
        let p = self.window.global::<TaskPlanner>();
        p.set_month(month.strftime("%B %Y").to_string().into());
        p.set_weekdays(rows((0..7).map(|n| (start + n.days()).strftime("%a").to_string()[..1].into()).collect()));
        p.set_days(rows((0..42).map(|n| {
            let day = start + n.days();
            self.plan_day(day, day.day().to_string(), today, marks.contains(&day), day.month() != month.month())
        }).collect()));
        p.set_drop_mode(self.deadline_drop.get().into());
    }

    /// Rejects results of an older model of the same days.
    pub(super) fn invalidate_events(&self) {
        let mut a = self.agenda.borrow_mut();
        a.request = None;
        a.serial = a.serial.wrapping_add(1);
    }

    fn load_events(self: &Rc<Self>, first: Date, last: Date) {
        let Some(g) = self.gui.upgrade() else { return };
        let mut a = self.agenda.borrow_mut();
        if a.request == Some((first, last)) { return; }
        a.request = Some((first, last));
        a.serial = a.serial.wrapping_add(1);
        a.error = false;
        a.loading = true;
        a.events.clear();
        let serial = a.serial;
        drop(a);
        let (paths, cfg, weak) = (g.paths.clone(), g.cfg(), Rc::downgrade(self));
        thurn_app::runtime::spawn(async move {
            let result = thurn_app::jobs::work("task-agenda", move || read_events(&paths, &cfg, first, last)).await;
            let Some(w) = weak.upgrade() else { return };
            let mut a = w.agenda.borrow_mut();
            if a.serial != serial { return; }
            match result {
                Ok(Ok(events)) => a.events = events,
                _ => a.error = true,
            }
            a.loading = false;
            drop(a);
            let view = w.prefs.borrow().view.clone();
            if view == "Today" || !w.prefs.borrow().hide_events && (range(&view).is_some() || view == "Upcoming") {
                if w.editing_now() { w.refresh_deferred.set(true); } else { w.draw(); }
            }
        });
    }

    pub(super) fn group_rows(&self, out: &mut Vec<Row>, title: &str, group: String, day: Option<Date>, content: Vec<Row>) {
        if content.is_empty() { return; }
        let view = self.prefs.borrow().view.clone();
        let key = format!("{view}:{group}");
        let closed = self.folded.borrow().contains(&key);
        let m = self.model();
        let count = content.iter().filter(|r| matches!(r, Row::Task(i, _) if view != "Today" || !m.items[*i].finished())).count();
        out.push(Row::Section(Section { key, group, title: title.into(), day, count, closed, error: title == "Overdue" && view == "Today" }));
        if !closed { out.extend(content); }
    }

    fn section(&self, out: &mut Vec<Row>, title: &str, day: Option<Date>, content: Vec<Row>) {
        self.group_rows(out, title, day.map_or_else(|| title.to_owned(), |d| d.to_string()), day, content);
    }

    pub(super) fn toggle_section(self: &Rc<Self>, key: &str) {
        if !self.ready() { return; }
        let removed = self.folded.borrow_mut().remove(key);
        if !removed { self.folded.borrow_mut().insert(key.to_owned()); }
        self.draw();
    }

    pub(super) fn open_event(&self, e: &Event) {
        if let Some(g) = self.gui.upgrade() { g.show_occurrence(e.id, &e.uid, e.start); }
    }

    fn events(&self, day: Date) -> Vec<Row> {
        if self.prefs.borrow().hide_events || !self.search_text().trim().is_empty() { return vec![]; }
        let midnight = cal::midnight(cal::Tz::LOCAL, day);
        let twelve = self.gui.upgrade().is_some_and(|g| g.cfg().calendar.twelve_hour());
        self.agenda.borrow().events.iter()
            .filter(|o| o.start.date() <= day && (o.end > midnight || o.start.date() == day))
            .map(|o| Row::Event(Event {
                time: if o.all_day { "All day".into() } else if o.start.date() < day { "Ongoing".into() } else {
                    o.start.strftime(if twelve { "%-I:%M %p" } else { "%H:%M" }).to_string()
                },
                summary: o.summary.clone(),
                id: o.calendar,
                uid: o.uid.clone(),
                start: o.start.instant,
            }))
            .collect()
    }

    pub(super) fn plan(self: &Rc<Self>, view: &str, today: Date, shown: Vec<(usize, bool)>) -> Vec<Row> {
        let upcoming = view == "Upcoming";
        let (first, last) = range(view).unwrap_or((today, if upcoming { today + 41.days() } else { today }));
        let show = !self.prefs.borrow().hide_events;
        let searching = !self.search_text().trim().is_empty();
        if (show || view == "Today") && !searching { self.load_events(first, last); }
        let info = if (show || view == "Today") && !searching && self.agenda.borrow().error {
            "Could not load calendar events".to_owned()
        } else if searching {
            "Searching tasks only".into()
        } else if show && upcoming {
            "Events · next six weeks".into()
        } else if upcoming {
            "Drag tasks to a date".into()
        } else if first == last {
            first.strftime("%A, %B %-d").to_string()
        } else {
            "Selected dates".into()
        };
        let m = self.model();
        let p = self.window.global::<TaskPlanner>();
        p.set_info(info.into());
        p.set_today_button(view != "Today");
        p.set_events(show);
        p.set_events_enabled(!searching);
        p.set_tools(true);
        if upcoming || range(view).is_some() {
            let marks: HashSet<_> = shown.iter().filter(|p| p.1).flat_map(|p| thurn_app::tasks::planner::dates(m.context[p.0].dates)).collect();
            p.set_strip(rows((0..7).map_while(|n| first.checked_add(n.days()).ok())
                .map(|day| self.plan_day(day, day.strftime("%a %-d").to_string(), today, marks.contains(&day), false)).collect()));
        }
        let mut out = Vec::new();
        let hits = shown.into_iter().filter_map(|(i, hit)| hit.then_some(i));
        if view == "Today" {
            if !searching { self.daily_plan(); }
            let (mut overdue, mut due, mut planned) = (vec![], vec![], vec![]);
            for i in hits {
                match m.context[i].dates.due().map(|d| d.date()) {
                    Some(_) if m.context[i].overdue => &mut overdue,
                    Some(d) if d == today => &mut due,
                    _ => &mut planned,
                }.push(Row::Task(i, true));
            }
            self.section(&mut out, "Overdue", None, overdue);
            self.section(&mut out, "Calendar", None, self.events(today));
            self.section(&mut out, "Planned", Some(today), planned);
            self.section(&mut out, "Due Today", None, due);
            return out;
        }
        let mut groups = BTreeMap::<Date, Vec<Row>>::new();
        for day in first.series(1.day()).take_while(|d| *d <= last) {
            let events = self.events(day);
            if !events.is_empty() { groups.insert(day, events); }
        }
        for i in hits {
            let r = m.context[i].dates;
            for day in milestones(r.planned(), r.due().map(|d| d.date()), first, last, upcoming) {
                groups.entry(day).or_default().push(Row::Task(i, true));
            }
        }
        for (day, content) in groups {
            let title = format!("{} · {}", day.strftime("%A"), dates::relative(day, today));
            self.section(&mut out, &title, Some(day), content);
        }
        out
    }
}

pub(super) fn duration(minutes: u64) -> String {
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

impl TaskWindow {
    fn workload(&self) -> Option<Result<thurn_app::tasks::workload::Workload>> {
        let g = self.gui.upgrade()?;
        let cfg = g.cfg();
        let hours = (cfg.calendar.day_start.unwrap_or(8), cfg.calendar.day_end.unwrap_or(18));
        let agenda = self.agenda.borrow();
        let now = Timestamp::now();
        #[cfg(test)]
        let now = agenda.clock.unwrap_or(now);
        let day = cal::Tz::LOCAL.display(now).date();
        if agenda.loading || agenda.error || agenda.request != Some((day, day)) { return None; }
        Some(thurn_app::tasks::workload::today(&self.model(), &self.prefs.borrow(), now, hours, &agenda.events))
    }

    fn daily_plan(&self) {
        let p = self.window.global::<TaskPlanner>();
        let Some(result) = self.workload() else { return };
        let report = match result {
            Ok(r) => r,
            Err(e) => { p.set_info(e.to_string().into()); return; }
        };
        let twelve = self.gui.upgrade().is_some_and(|g| g.cfg().calendar.twelve_hour());
        let clock = |ts| cal::Tz::LOCAL.display(ts).strftime(if twelve { "%-I:%M %p" } else { "%H:%M" }).to_string();
        let free = report.free_minutes;
        let demand = report.unscheduled_minutes;
        let mut summary = vec![format!("{} free", duration(free))];
        if demand > 0 { summary.push(format!("{} to schedule", duration(demand))); }
        if report.reserved > 0 { summary.push(format!("{} reserved", report.reserved)); }
        match report.unestimated {
            0 => {}
            1 => summary.push("1 needs an estimate".into()),
            n => summary.push(format!("{n} need estimates")),
        }
        p.set_workload(summary.join("  ·  ").into());
        p.set_shortage(if demand > free { format!("{} over capacity", duration(demand - free)).into() } else { "".into() });
        let next = report.next_event.filter(|_| !self.prefs.borrow().hide_events).map(|i| {
            let a = self.agenda.borrow();
            let e = &a.events[i];
            format!("Next · {}  {}", clock(e.start.instant), e.summary)
        });
        p.set_upcoming(next.unwrap_or_default().into());
        let n = report.fits.len();
        let opening = report.gap.map(|(a,b)| {
            let fit = match n {
                0 if report.unestimated > 0 => "Add estimates in Find Time".to_owned(),
                0 => "No estimated tasks fit".to_owned(),
                1 => "1 task fits".to_owned(),
                _ => format!("{n} tasks fit"),
            };
            format!("Open {} – {}  ·  {fit}", clock(a), clock(b))
        }).unwrap_or_else(|| "No more free time in today’s working hours".into());
        p.set_opening(opening.into());
        p.set_fits(n as i32);
        p.set_conflicts(report.conflicts.len() as i32);
        self.agenda.borrow_mut().conflicts = report.conflicts.into_iter().collect();
        p.set_can_reschedule(!report.reschedule.is_empty());
    }

    fn plan_action(self: &Rc<Self>, action: &str) {
        if !self.ready() { return; }
        let Some(Ok(report)) = self.workload() else { return self.say("Refreshing today’s plan…"); };
        let reschedule = action == "reschedule";
        let (heading, caption, candidates) = match action {
            "find-work" => ("Find Work", "Available tasks that fit the next opening", report.fits),
            "conflicts" => ("Resolve Conflicts", "Choose a reservation to review", report.conflicts),
            _ => ("Reschedule", "Change the planned date and keep the deadline", report.reschedule),
        };
        if candidates.is_empty() { self.draw(); return; }
        let m = self.model();
        let ids: Vec<_> = candidates.iter().map(|&i| m.items[i].id()).collect();
        let open = move |w: &Rc<Self>, n: usize| {
            let Some(id) = ids.get(n) else { return };
            if !w.ready() { return; }
            w.reveal(id);
            if w.selected_ids() != [id.as_str()] { return; }
            if reschedule {
                if w.narrow.get() { w.back(); }
                w.pick_dates(true);
            } else if w.window.global::<TaskEditor>().get_form().can_plan {
                w.schedule_action("time", 0);
            } else {
                w.say("This task cannot be scheduled here. Check the list permissions.");
            }
        };
        if candidates.len() == 1 { return open(self, 0); }
        let names = candidates.iter().map(|&i| {
            let task = &m.items[i];
            let estimate = task.workflow.estimate_minutes.map(|n| format!(" · {}", duration(n.into()))).unwrap_or_default();
            format!("{}{estimate} · {}", task.task.summary, m.lists[m.index(task.task.calendar)].display_label())
        }).collect();
        self.choose_place(heading, caption, names, if reschedule { "Choose Date…" } else { "Find Time" }, caption, open);
    }
}

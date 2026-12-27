//! Calendar suggestions belong to a single inspector draft. A new draft or
//! week drops the request token, so a late calendar read cannot replace it.
use super::*;
use crate::ui::tasks::ScheduleView;
use thurn_app::tasks::{availability::{Period, boundary}, scheduling};

const LENGTHS: [u16; 4] = [15, 30, 60, 90];

pub(super) struct Schedule {
    _token: Rc<()>,
    first: Date,
    event: bool,
    loaded: bool,
    events: Vec<cal::Occurrence>,
    busy: Vec<Period>,
    starts: Vec<cal::WorkBlock>,
    deadline: Option<TaskDate>,
    before: i64,
    hours: (u32, u32),
}

fn clock(t: Timestamp, twelve: bool) -> String {
    cal::Tz::LOCAL.display(t).strftime(if twelve { "%-I:%M %p" } else { "%H:%M" }).to_string()
}

pub(super) fn time_range(a: Timestamp, b: Timestamp, twelve: bool) -> String {
    format!("{} – {}", clock(a, twelve), clock(b, twelve))
}

fn day_label(day: Date) -> String {
    let today = cal::Tz::LOCAL.now().date();
    if day == today {
        "Today".into()
    } else if day == today + 1.day() {
        "Tomorrow".into()
    } else {
        day.strftime("%a, %b %-d").to_string()
    }
}

impl Schedule {
    fn work(&mut self, view: &mut ScheduleView, bounds: Period, twelve: bool) {
        view.options = outline::strings(LENGTHS.map(|n| format!("{n} minutes")).into_iter().chain(["Custom minutes".into()]));
        view.choices = Default::default();
        view.message = "".into();
        view.detail = "".into();
        view.apply = "".into();
        self.starts.clear();
        let mut windows = match scheduling::week(self.first, self.hours, bounds, &self.busy, view.minutes as u16) {
            Ok(days) => days,
            Err(e) => { view.message = e.to_string().into(); return; }
        };
        view.days = outline::strings(windows.iter().map(|day| {
            let label = day_label(day.date);
            if day.starts.is_empty() { format!("{label} · No times") } else { label }
        }));
        if view.day < 0 || view.day as usize >= windows.len() {
            view.day = windows.iter().position(|d| !d.starts.is_empty()).unwrap_or(0) as i32;
        }
        let scheduling::Day { free, starts, .. } = windows.swap_remove(view.day as usize);
        if starts.is_empty() {
            view.message =
                "No time fits this day. Try a shorter duration or another day, or check the task dates.".into();
            return;
        }
        let periods = free.iter().map(|&(a, b)| time_range(a, b, twelve)).collect::<Vec<_>>();
        view.detail = format!("Free · {}", periods.join("  ·  ")).into();
        view.choices =
            outline::strings(starts.iter().filter_map(|s| s.bounds()).map(|(a, b)| time_range(a, b, twelve)));
        self.starts = starts;
        view.choice = 0;
        view.message = "Checks visible calendars and reserved time. Sync can include work blocks.".into();
        view.apply = "Plan This Time".into();
    }

    fn meeting(&mut self, view: &mut ScheduleView, start: Option<TaskDate>, timed: bool, twelve: bool) {
        self.deadline = None;
        view.apply = "".into();
        view.choices = outline::strings(self.events.iter().map(|e| {
            let when = if e.all_day { "All day".to_owned() } else { clock(e.start.instant, twelve) };
            let title = if e.summary.trim().is_empty() { "Untitled event" } else { e.summary.trim() };
            format!("{} · {when} · {title}", day_label(e.start.date()))
        }));
        let Some(event) = self.events.get(view.choice as usize) else {
            view.message = "No upcoming events on visible calendars this week.".into();
            return;
        };
        let precise = scheduling::timed_deadline(event, start.as_ref(), timed);
        view.options = if precise {
            outline::strings(["At event start", "15 minutes before", "30 minutes before", "1 hour before"])
        } else {
            outline::strings(["On the event date", "One day before"])
        };
        let offset = if precise { [0, 15, 30, 60][view.option as usize] } else { i64::from(view.option) };
        self.before = offset;
        let due = match scheduling::meeting_deadline(event, start.as_ref(), timed, offset, Timestamp::now()) {
            Ok(due) => due,
            Err(e) => { view.message = e.to_string().into(); return; }
        };
        let Some(end) = boundary(&due, true) else { return };
        let label = match &due {
            TaskDate::Day(day) => day_label(*day),
            TaskDate::Time { .. } => {
                format!("{} · {}", day_label(cal::Tz::LOCAL.display(end).date()), clock(end, twelve))
            }
        };
        let mode = if view.follow { "Thurn will update this deadline when the event moves." } else { "This deadline stays fixed if the event moves." };
        view.message = format!("Due {label}. {mode}").into();
        self.deadline = Some(due);
        view.apply = "Set Deadline".into();
    }
}

impl Form {
    fn refresh_schedule(&mut self) {
        let Some(s) = self.schedule.as_mut().filter(|s| s.loaded) else { return };
        let start = shown_date(&self.fields["Start"].text, false);
        let view = &mut self.view.availability;
        if s.event {
            s.meeting(view, start, self.timed, self.twelve_hour);
            if scheduling::ends_late(self.block, s.deadline.as_ref()) {
                view.message = format!("{} Your planned work ends after this deadline.", view.message).into();
            }
        } else {
            let deadline = shown_date(&self.fields["Deadline"].text, false);
            let parent = match &self.destination {
                Some(picker::Destination::Existing(binding)) => binding.as_ref(),
                Some(picker::Destination::Create(_)) => None,
                None => self.parent.checked_sub(1).and_then(|i| self.parents.get(i)),
            };
            let bounds = scheduling::work_bounds(&self.model, parent, start.as_ref(), deadline.as_ref(), Timestamp::now());
            s.work(view, bounds, self.twelve_hour);
        }
    }
}

impl TaskWindow {
    fn load_schedule(self: &Rc<Self>, f: &mut Form, g: &Gui, action: &str, index: i32) {
        let view = &mut f.view.availability;
        let today = cal::Tz::LOCAL.now().date();
        let event = if action == "week" { view.event } else { action == "event" };
        let previous = if action == "week" {
            let Some(s) = f.schedule.as_ref() else { return };
            Some((s.first, index, view.minutes as u16))
        } else { None };
        let planned = if event { None } else { f.fields["Planned"].text.parse().ok() };
        let Some(scheduling::Window {first, last, minutes}) =
            scheduling::Window::plan(today, planned, f.estimate, f.block, previous) else { return };
        let option = if event { 0 } else { LENGTHS.iter().position(|n| *n == minutes).unwrap_or(LENGTHS.len()) as i32 };
        *view = ScheduleView {
            open: true,
            event,
            previous: first > today,
            minutes: minutes.into(),
            follow: event && action == "week" && view.follow,
            option,
            day: -1,
            week: format!("{} – {}", first.strftime("%b %-d"), last.strftime("%b %-d")).into(),
            message: "Checking calendars…".into(),
            ..Default::default()
        };
        let cfg = g.cfg();
        let prefs = &cfg.calendar;
        let token = Rc::new(());
        let request = Rc::downgrade(&token);
        f.schedule = Some(Schedule {
            _token: token,
            first,
            event,
            loaded: false,
            events: vec![],
            busy: vec![],
            starts: vec![],
            deadline: None,
            before: 0,
            hours: (prefs.day_start.unwrap_or(8), prefs.day_end.unwrap_or(18)),
        });
        let (paths, weak) = (g.paths.clone(), Rc::downgrade(self));
        thurn_app::runtime::spawn(async move {
            let result =
                thurn_app::jobs::work("task-availability", move || planner::read_events(&paths, &cfg, first, last))
                    .await;
            let Some(w) = weak.upgrade() else { return };
            if request.upgrade().is_none() {
                return;
            }
            let mut edit = w.editing.borrow_mut();
            let Some(f) = edit.as_mut() else { return };
            let Some(s) = f.schedule.as_mut() else { return };
            if let Ok(Ok(events)) = result {
                if event {
                    s.events = scheduling::upcoming(events, first, Timestamp::now());
                } else {
                    s.busy = scheduling::busy(&events, &f.model.items, &f.rows[0].task.binding);
                }
                s.loaded = true;
                f.refresh_schedule();
            } else {
                f.view.availability.message = "Could not read calendars. Close and reopen to try again.".into();
            }
            drop(edit);
            w.show_form();
        });
    }

    pub(in crate::tasks) fn schedule_action(self: &Rc<Self>, action: &str, index: i32) {
        if self.busy.get() || self.picking.get() || self.quick.borrow().is_some() || self.inline_edit.get() {
            return;
        }
        let Some(g) = self.gui.upgrade() else { return };
        let mut edit = self.editing.borrow_mut();
        let Some(f) = edit.as_mut().filter(|f| f.view.can_plan) else { return };
        let view = &mut f.view.availability;
        let mut changed = false;
        match action {
            "unlink" => changed = f.meeting.take().is_some(),
            "estimate" if !view.event && (1..=1440).contains(&view.minutes) => {
                let estimate = Some(view.minutes as u16);
                changed = f.estimate != estimate;
                f.estimate = estimate;
                *view = Default::default();
                f.schedule = None;
            }
            "close" | "clear" => {
                if action == "clear" {
                    changed = f.block.take().is_some();
                }
                *view = Default::default();
                f.schedule = None;
            }
            "time" | "event" | "week" => self.load_schedule(f, &g, action, index),
            "apply" => {
                if view.event {
                    f.refresh_schedule();
                }
                let view = &f.view.availability;
                let Some(s) = f.schedule.as_ref() else { return };
                if s.event {
                    let Some(due) = s.deadline.clone() else { return };
                    let expected = date_text(&Some(due.clone()));
                    let meeting = s.events.get(view.choice as usize).filter(|_| view.follow).map(|event| scheduling::link(event, &due, s.before));
                    changed = f.meeting != meeting;
                    changed |= f.set("Deadline", &expected);
                    f.meeting = meeting;
                } else {
                    let Some(block) = s.starts.get(view.choice as usize).copied() else { return };
                    let Some(day) = block.day() else { return };
                    if block.start < Timestamp::now().as_second() {
                        f.refresh_schedule();
                        drop(edit);
                        self.show_form();
                        return;
                    }
                    changed = f.block != Some(block) || f.estimate != Some(block.minutes);
                    f.estimate = Some(block.minutes);
                    f.set("Planned", &day.to_string());
                    f.block = Some(block);
                }
                f.view.availability = Default::default();
                f.schedule = None;
            }
            _ => {
                use slint::Model as _;
                match action {
                    "day" if (index as usize) < view.days.row_count() => view.day = index,
                    "choice" if (index as usize) < view.choices.row_count() => {
                        view.choice = index;
                        if view.event {
                            view.option = 0;
                        }
                    }
                    "option" if (index as usize) < view.options.row_count() => {
                        view.option = index;
                        if !view.event && let Some(&minutes) = LENGTHS.get(index as usize) { view.minutes = minutes.into(); }
                    }
                    "minutes" if !view.event && (1..=1440).contains(&index) => view.minutes = index,
                    "follow" if view.event => view.follow = index != 0,
                    _ => return,
                }
                if view.event || action != "choice" {
                    f.refresh_schedule();
                }
            }
        }
        drop(edit);
        if changed {
            self.edited();
        } else {
            self.show_form();
        }
    }
}

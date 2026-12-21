use super::*;
use std::collections::BTreeMap;

pub(super) fn range(view: &str) -> Option<(Date, Date)> {
    let text = view.strip_prefix("day:")?;
    let (lo, hi) = text.split_once("..").unwrap_or((text, text));
    let a: Date = lo.parse().ok()?;
    let b: Date = hi.parse().ok()?;
    (a <= b && b <= a.saturating_add(41.days())).then_some((a, b))
}

pub(super) enum Row {
    Task(usize, bool),
    Extra(gtk::Widget),
    Section(gtk::Widget, String),
}

#[derive(Default)]
pub(super) struct Agenda {
    request: Option<(Date, Date)>,
    serial: u64,
    events: Vec<cal::Occurrence>,
    error: bool,
}

fn dates(r: cal::TaskDates) -> impl Iterator<Item = Date> {
    [r.planned(), r.due().map(|v| v.date())].into_iter().flatten()
}

fn milestones(
    plan: Option<Date>,
    due: Option<Date>,
    first: Date,
    last: Date,
    upcoming: bool,
) -> impl Iterator<Item = Date> {
    plan.filter(|d| Some(*d) != due && (!upcoming || *d > first))
        .into_iter()
        .chain(due)
        .filter(move |d| *d >= first && (upcoming || *d <= last))
}

pub(super) fn deadline_on(old: &Option<TaskDate>, day: Date) -> TaskDate {
    match old {
        Some(TaskDate::Time { local, zone }) => TaskDate::Time {
            local: day.to_datetime(local.time()),
            zone: zone.clone(),
        },
        _ => TaskDate::Day(day),
    }
}

impl TaskWindow {
    pub(super) fn schedule(self: &Rc<Self>, day: Date, deadline: bool) {
        if !self.ready() {
            return;
        }
        let m = self.model();
        let mut actions = Vec::new();
        for i in self.selected() {
            let r = &m.items[i];
            let list = &m.lists[m.index(r.task.calendar)];
            if let Err(err) = r.task.check_edit(list) {
                return self.say(&err.to_string());
            }
            let mut flow = r.workflow.clone();
            let mut edit = TaskEdit::default();
            if deadline {
                edit.deadline = Some(Some(deadline_on(&r.task.deadline, day)));
            } else if list.task_capabilities().is_some_and(|c| c.planned) {
                edit.planned = Some(Some(day));
                flow.planned = None;
            } else {
                flow.planned = Some(day.to_string())
            }
            actions.push(TaskAction::Edit(Box::new(r.clone()), edit, flow));
        }
        self.submit(actions, false);
    }

    fn day_target(self: &Rc<Self>, widget: &impl IsA<gtk::Widget>, day: Date) {
        self.drop_target(widget, dragging::Target::Day(day));
    }

    pub(super) fn choose_day(self: &Rc<Self>, day: Date, extend: bool) {
        if !self.ready() {
            return;
        }
        let mut prefs = self.prefs.borrow_mut();
        let anchor = range(&prefs.view).filter(|_| extend).map_or(day, |p| p.0);
        let (first, last) = (anchor.min(day), anchor.max(day));
        if last > first.saturating_add(41.days()) {
            return self.say("Select up to six weeks.");
        }
        prefs.view = if first == last {
            format!("day:{day}")
        } else {
            format!("day:{first}..{last}")
        };
        drop(prefs);
        if self.saved_view.take().is_some() {
            self.search.set_text("");
            self.sort.set_selected(0);
        }
        self.month.set(day.first_of_month());
        self.navigation();
        self.redraw(&[]);
    }

    fn day_button(self: &Rc<Self>, day: Date, caption: &str, today: Date, marked: bool) -> gtk::Button {
        let b = button(
            caption,
            &format!(
                "{} · Shift-click to extend · Drop tasks to schedule",
                day.strftime("%A, %B %-d")
            ),
        );
        b.add_css_class("task-day");
        if range(&self.prefs.borrow().view).is_some_and(|(a, z)| day >= a && day <= z) {
            b.add_css_class("suggested-action")
        } else {
            b.add_css_class("flat")
        }
        if day == today {
            b.add_css_class("task-today")
        }
        if marked {
            b.add_css_class("task-marked")
        }
        let shift = Rc::new(Cell::new(false));
        let gesture = gtk::GestureClick::new();
        gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
        let state = shift.clone();
        gesture.connect_pressed(move |g, _, _, _| {
            state.set(g.current_event_state().contains(gdk::ModifierType::SHIFT_MASK))
        });
        b.add_controller(gesture);
        self.click(&b, move |w| w.choose_day(day, shift.replace(false)));
        self.day_target(&b, day);
        b
    }

    pub(super) fn month_grid(self: &Rc<Self>) {
        if !self.mini.get_visible() {
            return;
        }
        dialogs::clear_box(&self.mini);
        let today = jiff::Zoned::now().date();
        let month = self.month.get();
        let top = line();
        let title = button(&month.strftime("%B %Y").to_string(), "Jump to today");
        title.set_hexpand(true);
        title.add_css_class("flat");
        self.click(&title, move |w| w.choose_day(today, false));
        for (n, icon, tip) in [
            (-1, "go-previous-symbolic", "Previous month"),
            (1, "go-next-symbolic", "Next month"),
        ] {
            let arrow = widgets::icon(icon, tip);
            self.click(&arrow, move |w| {
                if let Ok(next) = month.checked_add(n.months())
                    && (1..=9998).contains(&next.year())
                {
                    w.month.set(next);
                    w.month_grid();
                }
            });
            top.append(&arrow);
            if n < 0 {
                top.append(&title)
            }
        }
        self.mini.append(&top);
        let sunday = self.gui.upgrade().is_some_and(|g| g.cfg().calendar.sunday_first());
        let start = if sunday {
            month - i64::from(month.weekday().to_sunday_zero_offset()).days()
        } else {
            cal::week_start(month)
        };
        let grid = gtk::Grid::builder().column_homogeneous(true).hexpand(true).build();
        let m = self.model();
        let marks: HashSet<_> = m
            .items
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.finished())
            .flat_map(|(i, _)| dates(m.context[i].dates))
            .collect();
        for n in 0..42i32 {
            let day = start + n.days();
            if n < 7 {
                let l = gtk::Label::new(Some(&day.strftime("%a").to_string()[..1]));
                l.add_css_class("caption");
                l.add_css_class("dim-label");
                grid.attach(&l, n, 0, 1, 1);
            }
            let b = self.day_button(day, &day.day().to_string(), today, marks.contains(&day));
            if day.month() != month.month() {
                b.add_css_class("dim-label")
            }
            grid.attach(&b, n % 7, 1 + n / 7, 1, 1);
        }
        self.mini.append(&grid);
        let mode = gtk::DropDown::from_strings(&["Drop to plan", "Drop to set deadline"]);
        mode.set_selected(u32::from(self.deadline_drop.get()));
        let weak = Rc::downgrade(self);
        mode.connect_selected_notify(move |mode| {
            if let Some(w) = weak.upgrade() {
                w.deadline_drop.set(mode.selected() == 1)
            }
        });
        self.mini.append(&mode);
    }

    // Expand only the visible planning horizon, on a separate SQLite reader.
    // The serial also rejects completions from an older model of the same days.
    pub(super) fn invalidate_events(&self) {
        let mut a = self.agenda.borrow_mut();
        a.request = None;
        a.serial = a.serial.wrapping_add(1);
    }

    fn load_events(self: &Rc<Self>, first: Date, last: Date) {
        let Some(g) = self.gui.upgrade() else { return };
        let mut a = self.agenda.borrow_mut();
        if a.request == Some((first, last)) {
            return;
        }
        a.request = Some((first, last));
        a.serial = a.serial.wrapping_add(1);
        let serial = a.serial;
        a.error = false;
        a.events.clear();
        drop(a);
        let paths = g.paths.clone();
        let cfg = g.cfg();
        let weak = Rc::downgrade(self);
        crate::jobs::run(
            "task-agenda",
            move || {
                let read = || -> Result<_> {
                    let s = thurn_core::store::Store::open_reader(&paths)?;
                    let mut lists = cal::visible_calendars(&s, &cfg)?;
                    lists.retain(|c| c.visible && c.has_events());
                    if lists.is_empty() {
                        return Ok(vec![]);
                    }
                    let from = cal::midnight(cal::Tz::LOCAL, first);
                    let to = cal::midnight(cal::Tz::LOCAL, last.checked_add(1.day())?);
                    let objects = cal::lookup(&s, &lists, cal::Lookup::Range(from, to))?;
                    Ok(cal::occurrences(&objects, from, to))
                };
                read().map_err(|e| format!("{e:#}"))
            },
            move |result| {
                let Some(w) = weak.upgrade() else { return };
                let mut a = w.agenda.borrow_mut();
                if a.serial != serial {
                    return;
                }
                match result {
                    Ok(events) => a.events = events,
                    Err(_) => a.error = true,
                }
                if a.events.is_empty() && !a.error {
                    return;
                }
                drop(a);
                let view = w.prefs.borrow().view.clone();
                if !w.prefs.borrow().hide_events
                    && (range(&view).is_some() || matches!(view.as_str(), "Today" | "Upcoming"))
                {
                    if w.editing_now() {
                        w.refresh_deferred.set(true)
                    } else {
                        w.draw()
                    }
                }
            },
        );
    }

    fn section(self: &Rc<Self>, out: &mut Vec<Row>, title: &str, day: Option<Date>, content: Vec<Row>) {
        self.group_rows(
            out,
            title,
            day.map_or_else(|| title.to_owned(), |d| d.to_string()),
            day,
            content,
        );
    }
    pub(super) fn group_rows(
        self: &Rc<Self>,
        out: &mut Vec<Row>,
        title: &str,
        group: String,
        day: Option<Date>,
        content: Vec<Row>,
    ) {
        if content.is_empty() {
            return;
        }
        let key = format!("{}:{group}", self.prefs.borrow().view);
        let closed = self.folded.borrow().contains(&key);
        let bar = line();
        bar.append(&gtk::Image::from_icon_name(if closed {
            "pan-end-symbolic"
        } else {
            "pan-down-symbolic"
        }));
        let name = label(title);
        name.set_hexpand(true);
        name.add_css_class("heading");
        if title == "Overdue" && self.prefs.borrow().view == "Today" {
            name.add_css_class("error")
        }
        bar.append(&name);
        let today = self.prefs.borrow().view == "Today";
        let m = self.model();
        let count = content
            .iter()
            .filter(|r| matches!(r, Row::Task(i,_) if !today || !m.items[*i].finished()))
            .count();
        let n = label(&if count == 0 { String::new() } else { count.to_string() });
        n.add_css_class("dim-label");
        bar.append(&n);
        let button = gtk::Button::builder().child(&bar).css_classes(["flat"]).build();
        if let Some(day) = day {
            self.day_target(&button, day)
        }
        self.click(&button, move |w| {
            if !w.ready() {
                return;
            }
            let mut folded = w.folded.borrow_mut();
            if !folded.remove(&key) {
                folded.insert(key.clone());
            }
            drop(folded);
            w.draw();
        });
        out.push(Row::Section(button.upcast(), group));
        if !closed {
            out.extend(content)
        }
    }

    fn events(self: &Rc<Self>, day: Date) -> Vec<Row> {
        if self.prefs.borrow().hide_events || !self.search.text().trim().is_empty() {
            return vec![];
        }
        let midnight = cal::midnight(cal::Tz::LOCAL, day);
        let twelve = self.gui.upgrade().is_some_and(|g| g.cfg().calendar.twelve_hour());
        self.agenda
            .borrow()
            .events
            .iter()
            .filter(|o| o.start.date() <= day && (o.end > midnight || o.start.date() == day))
            .map(|o| {
                let bar = line();
                bar.append(&gtk::Image::from_icon_name("x-office-calendar-symbolic"));
                let time = if o.all_day {
                    "All day".into()
                } else if o.start.date() < day {
                    "Ongoing".into()
                } else {
                    o.start.strftime(if twelve { "%-I:%M %p" } else { "%H:%M" }).to_string()
                };
                let l = label(&time);
                l.set_width_chars(7);
                bar.append(&l);
                let name = label(&o.summary);
                name.set_hexpand(true);
                bar.append(&name);
                let b = gtk::Button::builder()
                    .child(&bar)
                    .tooltip_text("Open in Calendar")
                    .css_classes(["flat"])
                    .build();
                let (id, uid, start) = (o.calendar, o.uid.clone(), o.start.instant);
                self.click(&b, move |w| {
                    if let Some(g) = w.gui.upgrade() {
                        g.calendar_window().show_occurrence(id, &uid, start)
                    }
                });
                Row::Extra(b.upcast())
            })
            .collect()
    }

    pub(super) fn plan(self: &Rc<Self>, view: &str, today: Date, shown: Vec<(usize, bool)>) -> Vec<Row> {
        let upcoming = view == "Upcoming";
        let (first, last) = range(view).unwrap_or((today, if upcoming { today + 41.days() } else { today }));
        let show = !self.prefs.borrow().hide_events;
        let tools = line();
        let caption = first.strftime("%A, %B %-d").to_string();
        let info = label(if !self.search.text().trim().is_empty() {
            "Searching tasks only"
        } else if show && upcoming {
            "Events · next six weeks"
        } else if upcoming {
            "Drag tasks to a date"
        } else if first == last {
            &caption
        } else {
            "Selected dates"
        });
        info.set_hexpand(true);
        info.set_margin_start(8);
        info.add_css_class("dim-label");
        tools.append(&info);
        if view != "Today" {
            let today_button = button("Today", "Return to today");
            self.click(&today_button, |w| w.choose_day(jiff::Zoned::now().date(), false));
            tools.append(&today_button);
        }
        let toggle = gtk::CheckButton::with_label("Calendar events");
        toggle.set_active(show);
        toggle.set_sensitive(self.search.text().trim().is_empty());
        let weak = Rc::downgrade(self);
        toggle.connect_toggled(move |b| {
            if let Some(w) = weak.upgrade() {
                w.prefs.borrow_mut().hide_events = !b.is_active();
                w.draw()
            }
        });
        tools.append(&toggle);
        tools.set_margin_end(8);
        self.planner.append(&tools);
        if show && self.search.text().trim().is_empty() {
            self.load_events(first, last);
            if self.agenda.borrow().error {
                info.set_text("Could not load calendar events")
            }
        }
        let m = self.model();
        if upcoming || range(view).is_some() {
            let strip = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            strip.set_homogeneous(true);
            let marks: HashSet<_> = shown
                .iter()
                .filter(|p| p.1)
                .flat_map(|p| dates(m.context[p.0].dates))
                .collect();
            for n in 0..7 {
                let Ok(day) = first.checked_add(n.days()) else { break };
                let b = self.day_button(day, &day.strftime("%a %-d").to_string(), today, marks.contains(&day));
                b.add_css_class("caption");
                strip.append(&b);
            }
            self.planner.append(&strip);
        }
        let mut out = Vec::new();
        let hits = shown.into_iter().filter_map(|(i, hit)| hit.then_some(i));
        if view == "Today" {
            let (mut overdue, mut due, mut planned) = (vec![], vec![], vec![]);
            for i in hits {
                let row = Row::Task(i, true);
                match m.context[i].dates.due().map(|d| d.date()) {
                    Some(d) if d < today => overdue.push(row),
                    Some(d) if d == today => due.push(row),
                    _ => planned.push(row),
                }
            }
            self.section(&mut out, "Overdue", None, overdue);
            self.section(&mut out, "Calendar", None, self.events(today));
            self.section(&mut out, "Planned", Some(today), planned);
            self.section(&mut out, "Due Today", None, due);
        } else {
            let mut groups = BTreeMap::<Date, Vec<Row>>::new();
            let mut day = first;
            loop {
                let events = self.events(day);
                if !events.is_empty() {
                    groups.insert(day, events);
                }
                if day == last {
                    break;
                }
                day += 1.day();
            }
            for i in hits {
                let r = m.context[i].dates;
                let due = r.due().map(|d| d.date());
                for day in milestones(r.planned(), due, first, last, upcoming) {
                    groups.entry(day).or_default().push(Row::Task(i, true));
                }
            }
            for (day, content) in groups {
                let title = format!("{} · {}", day.strftime("%A"), widgets::relative(day, today));
                self.section(&mut out, &title, Some(day), content);
            }
        }
        out
    }
}

#[test]
fn moving_a_deadline_preserves_the_local_clock_and_zone() {
    let day = jiff::civil::date(2027, 3, 15);
    let zone = Some("America/New_York".to_string());
    let old = TaskDate::Time {
        local: jiff::civil::date(2027, 3, 11).at(14, 30, 0, 0),
        zone: zone.clone(),
    };
    assert_eq!(
        deadline_on(&Some(old), day),
        TaskDate::Time {
            local: day.at(14, 30, 0, 0),
            zone
        }
    );
    assert_eq!(deadline_on(&None, day), TaskDate::Day(day));
    assert_eq!(range("day:2027-03-15..2027-03-16"), Some((day, day + 1.day())));
    assert!(range("day:2027-03-15..2099-03-16").is_none());
    assert!(range("day:2027-03-15..2027-03-10").is_none());
}

#[test]
fn date_groups_count_a_task_once_per_day() {
    let first = jiff::civil::date(2027, 3, 12);
    let second = first + 3.days();
    let groups = |a, b| milestones(a, b, first, second, false).collect::<Vec<_>>();
    assert_eq!(groups(Some(first), Some(second)), [first, second]);
    assert_eq!(groups(Some(first), Some(first)), [first]);
    assert_eq!(groups(Some(first - 1.day()), Some(second)), [second]);
    assert_eq!(groups(None, Some(second + 1.day())), []);
}

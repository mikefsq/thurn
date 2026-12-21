use super::*;

impl Model {
    pub(super) fn block_reason(&self, i: usize) -> Option<(String, usize)> {
        use cal::TaskBlock::*;
        if self.items[i].finished() {
            return None;
        }
        let title = |j: usize| &self.items[j].task.summary;
        let deferred = |j: usize| match &self.items[j].task.start {
            Some(TaskDate::Day(d)) => format!("Deferred until {d}"),
            Some(TaskDate::Time { local, zone }) => format!(
                "Deferred until {} {}",
                local.strftime("%F %H:%M"),
                zone.as_deref().unwrap_or("local")
            ),
            None => "Deferred".into(),
        };
        Some(match self.context[i].blocker? {
            Paused(j) if j == i => ("Paused".into(), j),
            Paused(j) => (format!("Paused by {}", title(j)), j),
            Deferred(j) if j == i => (deferred(j), j),
            Deferred(j) => (format!("{} · from {}", deferred(j), title(j)), j),
            Predecessor(j) => {
                let why = match self.context[j].blocker {
                    Some(Deferred(k)) => format!(" · {}", deferred(k)),
                    Some(Paused(_)) => " · paused".into(),
                    _ if self.items[j].finished() => " · unfinished subtasks".into(),
                    _ => String::new(),
                };
                (format!("Waiting for {}{why}", title(j)), j)
            }
        })
    }
    pub(super) fn source_jump(&self, source: usize) -> impl Fn(&Rc<TaskWindow>) + use<> {
        let row = &self.items[source];
        let id = row.id();
        let list = row.task.binding.list.id;
        move |w| w.jump(list.to_string(), &id)
    }
}
impl TaskWindow {
    pub(super) fn row_contents(
        self: &Rc<Self>,
        b: &gtk::Box,
        i: usize,
        hit: bool,
        day: Date,
        aggregate: bool,
    ) -> Vec<String> {
        let m = self.model();
        let r = &m.items[i];
        let t = &r.task;
        let ctx = &m.context[i];
        let compact = self.prefs.borrow().compact;
        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let title = label(&t.summary);
        if t.done {
            title.set_markup(&format!("<s>{}</s>", glib::markup_escape_text(&t.summary)));
        }
        if r.workflow.project {
            title.add_css_class("heading");
        }
        text.append(&title);
        b.append(&text);
        let extra = line();
        let mut parts = Vec::new();
        if self.prefs.borrow().view == "Changed"
            && let Some(at) = t.changed()
        {
            let action = t
                .activity
                .first()
                .filter(|(ts, _)| *ts == at)
                .map_or("Modified", |(_, verb)| verb);
            parts.push(format!(
                "{action} · {}",
                at.to_zoned(jiff::tz::TimeZone::system()).strftime("%b %-d, %H:%M")
            ));
        }
        if r.workflow.repeat_days > 0 || t.repeat_rule.is_some() {
            parts.push("Repeats".into());
        }
        if let Some(action) = t.pending_action() {
            parts.push(format!("Pending {action}"));
        }
        if !hit {
            parts.push("Parent".into());
        }
        if let Some(issue) = t.hierarchy_issue {
            parts.push(issue.into());
        }
        if t.cancelled {
            parts.push("Cancelled".into());
        }
        if let Some((why, _)) = m.block_reason(i) {
            parts.push(why);
        }
        if r.workflow.inbox {
            parts.push("Inbox".into());
        }
        if t.priority > 0 {
            parts.push(format!("P{}", t.priority));
        }
        let status = parts.len();
        if aggregate {
            parts.push(m.lists[m.index(t.calendar)].display_label());
            if let Some(p) = ctx.parent
                && (matches!(self.prefs.borrow().view.as_str(), "Upcoming" | "Today")
                    || self.prefs.borrow().view.starts_with("day:"))
            {
                parts.push(m.items[p].task.summary.clone());
            }
        }
        if !parts.is_empty() && (!compact || status > 0) {
            let info = label(&parts.join(" · "));
            info.add_css_class("caption");
            info.add_css_class("dim-label");
            if compact && self.prefs.borrow().view == "Today" {
                info.set_max_width_chars(14);
                b.append(&info);
            } else {
                extra.append(&info);
            }
        }
        if !t.categories.is_empty() {
            parts.push(t.categories.join(", "));
            if !compact {
                for tag in t.categories.iter().take(2) {
                    let l = label(tag);
                    l.set_max_width_chars(12);
                    let chip = gtk::Button::builder()
                        .child(&l)
                        .css_classes(["flat", "caption", "task-tag"])
                        .tooltip_text(format!("Filter by {tag}"))
                        .build();
                    chip.set_sensitive(self.search.is_sensitive());
                    let query = search::term("tag", tag);
                    self.click(&chip, move |w| {
                        if w.ready() && w.search.is_sensitive() {
                            w.search.set_text(&query)
                        }
                    });
                    extra.append(&chip);
                }
            }
        }
        if extra.first_child().is_some() {
            text.append(&extra);
        }
        if r.finished() || !hit {
            text.add_css_class("dim-label");
        }
        if r.workflow.project {
            let total = ctx.end - i - 1;
            let caption = format!("{} of {total}", ctx.completed);
            let detail = format!(
                "{} · {caption} complete",
                if r.workflow.sequential {
                    "Sequential"
                } else {
                    "Parallel"
                }
            );
            parts.push(detail.clone());
            let progress = gtk::Box::new(gtk::Orientation::Vertical, 1);
            progress.add_css_class("project-progress");
            progress.set_valign(gtk::Align::Center);
            progress.set_tooltip_text(Some(&detail));
            let l = label(&caption);
            l.add_css_class("caption");
            progress.append(&l);
            if total > 0 && !compact {
                progress.append(
                    &gtk::ProgressBar::builder()
                        .fraction(ctx.completed as f64 / total as f64)
                        .build(),
                );
            }
            b.append(&progress);
        }
        if !compact {
            for (show, icon, name) in [
                (!t.description.is_empty(), "document-edit-symbolic", "Notes"),
                (!t.alarms.is_empty(), "alarm-symbolic", "Reminder"),
                (
                    r.workflow.repeat_days > 0 || t.repeat_rule.is_some(),
                    "media-playlist-repeat-symbolic",
                    "Repeats",
                ),
            ] {
                if show {
                    let image = gtk::Image::from_icon_name(icon);
                    image.set_tooltip_text(Some(name));
                    image.add_css_class("dim-label");
                    b.append(&image);
                    parts.push(name.into());
                }
            }
        }
        if let Some(link) = r.workflow.source.clone() {
            parts.push("Linked email".into());
            let open = widgets::icon("mail-read-symbolic", "Open original email");
            self.click(&open, move |w| w.open_source(&link));
            b.append(&open);
        }
        let dates = gtk::Box::new(gtk::Orientation::Vertical, 0);
        dates.set_valign(gtk::Align::Center);
        let writable = t.check_edit(&m.lists[m.index(t.calendar)]).is_ok();
        let due = ctx.dates.due();
        for (planned, d) in [(false, due.map(|d| d.date())), (true, ctx.dates.planned())] {
            let Some(date) = d else { continue };
            let late = !planned && date < day && !r.finished();
            let name = if planned {
                "Planned"
            } else if late {
                "Overdue"
            } else {
                "Due"
            };
            let mut when = widgets::relative(date, day);
            if !planned
                && ctx.dates.deadline.is_some_and(|(_, j)| m.items[j].task.due_has_time())
                && let Some(dt) = due
            {
                when += &dt.datetime().strftime(" %H:%M").to_string();
            }
            let source = if planned {
                ctx.dates.plan.map(|v| v.1)
            } else {
                ctx.dates.deadline.map(|v| v.1)
            };
            let origin = source
                .filter(|&j| j != i)
                .map(|j| format!(" · from {}", m.items[j].task.summary))
                .unwrap_or_default();
            let caption = format!("{name} {when}");
            parts.push(format!("{caption}{origin}"));
            if compact && planned && due.is_some() {
                continue;
            }
            let btn = gtk::Button::builder()
                .label(if origin.is_empty() {
                    caption
                } else {
                    format!("↳ {caption}")
                })
                .tooltip_text(format!("{name} {date}{origin}"))
                .halign(gtk::Align::End)
                .css_classes(["flat", "caption", "task-control"])
                .sensitive(writable)
                .build();
            if late {
                btn.add_css_class("error");
            } else if !planned && date == day {
                btn.add_css_class("warning");
            }
            let weak = Rc::downgrade(self);
            btn.connect_clicked(move |b| {
                if let Some(w) = weak.upgrade()
                    && w.ready()
                {
                    w.change_date(i, b, planned);
                }
            });
            dates.append(&btn);
        }
        b.append(&dates);
        let flagged = r.workflow.flagged;
        let star = widgets::icon(
            if flagged {
                "starred-symbolic"
            } else {
                "non-starred-symbolic"
            },
            if flagged {
                "Remove flag · this device"
            } else {
                "Flag on this device"
            },
        );
        if let Some(j) = ctx.flag_from.filter(|&j| j != i) {
            let why = format!("Flagged by {}", m.items[j].task.summary);
            star.set_tooltip_text(Some(&format!("{why} · click to flag directly")));
            parts.push(why);
            star.add_css_class("warning");
        } else if flagged {
            parts.push("Flagged".into());
            star.add_css_class("warning");
        } else {
            star.add_css_class("dim-label");
        }
        star.set_sensitive(writable);
        self.click(&star, move |w| {
            if w.ready() {
                let m = w.model();
                let row = &m.items[i];
                let mut workflow = row.workflow.clone();
                workflow.flagged = !flagged;
                w.submit(
                    vec![TaskAction::Edit(Box::new(row.clone()), TaskEdit::default(), workflow)],
                    false,
                );
            }
        });
        b.append(&star);
        if aggregate {
            parts.push(m.labels[m.index(t.calendar)].clone());
        }
        title.set_tooltip_text(Some(&format!("{}\n{}", t.summary, parts.join(" · "))));
        parts
    }

    pub(super) fn open_source(&self, link: &MailSource) {
        if let Some(g) = self.gui.upgrade() {
            match link.resolve(&g.store) {
                Ok(r) => crate::msgwin::MessageWindow::open(&g, r),
                Err(e) => self.say(&e.to_string()),
            }
        }
    }
    pub(super) fn pick_dates(self: &Rc<Self>, planned: bool) {
        if self.ready()
            && let Some(row) = self.list.selected_rows().first()
        {
            self.date_popup(self.selected(), row, planned);
        }
    }
    pub(super) fn change_date(self: &Rc<Self>, i: usize, button: &impl IsA<gtk::Widget>, planned: bool) {
        self.date_popup(vec![i], button, planned);
    }
    fn date_popup(self: &Rc<Self>, ids: Vec<usize>, anchor: &impl IsA<gtk::Widget>, planned: bool) {
        let name = if planned { "Planned" } else { "Deadline" };
        if !self.check_field(&ids, name) {
            return;
        }
        let m = self.model();
        let model = m.clone();
        let caps = move |i: usize| {
            model.lists[model.index(model.items[i].task.calendar)]
                .task_capabilities()
                .unwrap()
        };
        let value = |i: usize| {
            if planned {
                m.items[i].planned().map(TaskDate::Day)
            } else {
                m.items[i].task.deadline.clone()
            }
        };
        let mut initial = value(ids[0]);
        let mut title = name.to_owned();
        if ids.len() > 1 {
            title += &format!(" · {} tasks", ids.len());
            if ids.iter().any(|&i| value(i) != initial) {
                title += " · mixed";
                initial = None;
            }
        }
        let timed = !planned && ids.iter().all(|&i| caps(i).timed);
        if planned && ids.iter().any(|&i| !caps(i).planned) {
            title += if ids.iter().all(|&i| !caps(i).planned) {
                " · on this device"
            } else {
                " · some plans stay local"
            };
        }
        if !planned && !timed {
            title += " · dates only";
        }
        let weak = Rc::downgrade(self);
        let popup = widgets::pick(anchor, &title, initial, timed, move |date| {
            if let Some(w) = weak.upgrade()
                && w.ready()
            {
                let mut actions = vec![];
                for &i in &ids {
                    let row = &m.items[i];
                    let mut flow = row.workflow.clone();
                    let mut edit = TaskEdit::default();
                    if planned {
                        let day = match date {
                            Some(TaskDate::Day(d)) => Some(d),
                            _ => None,
                        };
                        if row.planned() == day {
                            continue;
                        }
                        if caps(i).planned {
                            edit.planned = Some(day);
                            flow.planned = None;
                        } else {
                            flow.planned = day.map(|v| v.to_string());
                        }
                    } else {
                        let new = match &date {
                            Some(TaskDate::Day(day)) if ids.len() > 1 && !timed => {
                                Some(planner::deadline_on(&row.task.deadline, *day))
                            }
                            _ => date.clone(),
                        };
                        if new == row.task.deadline {
                            continue;
                        }
                        edit.deadline = Some(new);
                    }
                    actions.push(TaskAction::Edit(Box::new(row.clone()), edit, flow));
                }
                w.submit(actions, false);
            }
        });
        self.track_picker(&popup);
    }
}

use super::*;
use std::collections::BTreeMap;

pub(super) fn date_text(value: &Option<TaskDate>) -> String {
    match value {
        Some(TaskDate::Day(d)) => d.to_string(),
        Some(TaskDate::Time { local, zone }) => format!(
            "{}{}",
            local.strftime("%F %T"),
            zone.as_ref().map(|v| format!(" {v}")).unwrap_or_default()
        ),
        None => String::new(),
    }
}
pub(super) fn date(text: &str) -> Result<Option<TaskDate>> {
    if text.is_empty() {
        return Ok(None);
    }
    if let Ok(d) = text.parse::<Date>() {
        return Ok(Some(TaskDate::Day(d)));
    }
    let parts = text.split_whitespace().collect::<Vec<_>>();
    ensure!(
        (2..=3).contains(&parts.len()),
        "Enter YYYY-MM-DD, optionally followed by HH:MM and a time zone"
    );
    let local = parts[0].parse::<Date>()?.to_datetime(parts[1].parse()?);
    let zone = parts.get(2).map(|z| z.to_string());
    if let Some(z) = &zone {
        jiff::tz::TimeZone::get(z)?;
    }
    Ok(Some(TaskDate::Time { local, zone }))
}
fn reminder(r: &TaskItem) -> String {
    r.task
        .alarms
        .first()
        .and_then(|a| a.get("TRIGGER"))
        .and_then(cal::when_of)
        .and_then(|s| Timestamp::from_second(s).ok())
        .map(|t| t.to_string())
        .unwrap_or_default()
}

struct Field {
    display: gtk::Widget,
    mixed: bool,
    touched: Rc<Cell<bool>>,
    entry: gtk::Entry,
    initial: String,
}
pub(super) struct Form {
    rows: Vec<TaskItem>,
    fields: BTreeMap<&'static str, Field>,
    notes: gtk::TextBuffer,
    initial_notes: String,
    list: gtk::DropDown,
    lists: Vec<Calendar>,
    parent: gtk::DropDown,
    parents: Rc<RefCell<Vec<cal::TaskBinding>>>,
    original_parent: u32,
    destination: Option<picker::Destination>,
    project_button: gtk::Button,
    tag_edits: picker::Edits,
    tag_button: gtk::Button,
    mode: gtk::DropDown,
    paused: gtk::CheckButton,
    inbox: gtk::CheckButton,
    from_done: gtk::DropDown,
    source: Option<MailSource>,
    flag_new: bool,
    quote: Option<(gtk::CheckButton, String)>,
}
fn note(box_: &gtk::Box, text: &str) {
    box_.append(
        &gtk::Label::builder()
            .label(text)
            .wrap(true)
            .xalign(0.)
            .css_classes(["dim-label"])
            .build(),
    );
}
fn field(box_: &gtk::Box, name: &str, w: &impl IsA<gtk::Widget>) {
    let l = label(name);
    l.set_mnemonic_widget(Some(w));
    l.add_css_class("caption");
    box_.append(&l);
    box_.append(w);
}
impl Form {
    pub(super) fn title(&self) -> Option<gtk::Entry> {
        self.fields.get("Title").map(|f| f.entry.clone())
    }
    fn value(&self, k: &str) -> Option<String> {
        let f = self.fields.get(k)?;
        let v = f.entry.text();
        let explicit = f.mixed && f.touched.get() || k == "Title" && self.rows.is_empty();
        if !explicit && v.as_str() == f.initial {
            return None;
        }
        Some(v.trim().to_string())
    }
    pub(super) fn assignment_data(&self, project: bool) -> Option<(&Calendar, Vec<Vec<String>>)> {
        let list = self.lists.get(self.list.selected() as usize)?;
        let supports = |c: &Calendar| {
            c.task_capabilities()
                .is_some_and(|a| if project { a.hierarchy } else { a.categories })
        };
        if !supports(list)
            || self.rows.iter().any(|r| {
                self.lists
                    .iter()
                    .find(|c| c.id == r.task.calendar)
                    .is_none_or(|c| !supports(c) || r.task.check_edit(c).is_err() || project && list.id != c.id)
            })
        {
            return None;
        }
        let values = if self.rows.is_empty() {
            vec![self.assigned_tags(None)]
        } else {
            self.rows.iter().map(|r| self.assigned_tags(Some(r))).collect()
        };
        Some((list, values))
    }
    pub(super) fn contains_branch(&self, m: &Model, i: usize) -> bool {
        std::iter::successors(Some(i), |&n| m.context[n].parent).any(|n| {
            self.rows
                .iter()
                .any(|r| r.task.binding.id == m.items[n].task.binding.id)
        })
    }
    fn assigned_tags(&self, row: Option<&TaskItem>) -> Vec<String> {
        let mut tags = row.map(|r| r.task.categories.clone()).unwrap_or_default();
        if let Some(s) = self.value("Tags") {
            if !self.fields["Tags"].mixed {
                tags.clear();
            }
            for name in s.split(',').map(str::trim).filter(|v| !v.is_empty()) {
                if !tags.iter().any(|t| t.to_lowercase() == name.to_lowercase()) {
                    tags.push(name.into());
                }
            }
        }
        picker::apply(&mut tags, &self.tag_edits);
        tags
    }
    pub(super) fn apply_tags(&mut self, edits: &picker::Edits) {
        let field = &self.fields["Tags"];
        if field.mixed {
            self.tag_edits.extend(edits.clone());
            self.tag_button
                .set_label(&format!("{} tag changes…", self.tag_edits.len()));
        } else {
            let mut tags = self.assigned_tags(self.rows.first());
            picker::apply(&mut tags, edits);
            field.entry.set_text(&tags.join(", "));
            field.entry.emit_activate();
        }
    }
    pub(super) fn assign(&mut self, destination: picker::Destination, title: &str) {
        self.project_button.set_label(title);
        self.project_button.set_tooltip_text(Some(title));
        self.parent.set_sensitive(false);
        self.inbox
            .set_active(matches!(destination, picker::Destination::Existing(None)));
        self.destination = Some(destination);
    }
    fn build(&self) -> Result<Vec<TaskAction>> {
        if let Some((name, _)) = self
            .fields
            .iter()
            .find(|(_, f)| f.touched.get() && !f.display.is_sensitive() && !f.entry.text().is_empty())
        {
            anyhow::bail!("The selected list does not support {name}. Clear it or choose a different list.");
        }
        let mut edit = TaskEdit {
            title: self.value("Title"),
            ..Default::default()
        };
        let new = self.rows.is_empty();
        if let Some(t) = &edit.title {
            ensure!(!t.is_empty(), "Enter a title")
        }
        let notes = self.notes.text(&self.notes.start_iter(), &self.notes.end_iter(), false);
        if let Some((_, selection)) = self.quote.as_ref().filter(|(b, _)| b.is_active()) {
            edit.notes = Some(if notes.is_empty() {
                selection.clone()
            } else {
                format!("{notes}\n\n{selection}")
            });
        } else if notes.as_str() != self.initial_notes {
            edit.notes = Some(notes.to_string())
        }
        if let Some(s) = self.value("Priority") {
            edit.priority = Some(if s.is_empty() {
                0
            } else {
                s.parse().context("Priority must be 0–9")?
            });
        }
        if let Some(s) = self.value("Start") {
            edit.start = Some(date(&s)?);
        }
        if let Some(s) = self.value("Deadline") {
            edit.deadline = Some(date(&s)?);
        }
        if let Some(s) = self.value("Reminder") {
            edit.reminder = Some(if s.is_empty() {
                None
            } else {
                Some(
                    s.parse()
                        .context("Use a timestamp with an offset, e.g. 2027-01-01T09:00-08:00")?,
                )
            });
        }
        if let Some(s) = self.value("Repeat series") {
            edit.repeat = Some(if s.is_empty() { "none".into() } else { s.to_lowercase() });
        }
        let parent = self.parent.selected();
        if self.destination.is_none() && (parent != self.original_parent || new && parent > 0) {
            edit.parent = Some(if parent == 0 {
                None
            } else {
                Some(
                    self.parents
                        .borrow()
                        .get((parent - 1) as usize)
                        .context("Choose a parent")?
                        .clone(),
                )
            });
        }
        let make = |c: &Calendar, r: Option<&TaskItem>| -> Result<TaskAction> {
            let mut e = edit.clone();
            if self.value("Tags").is_some() || !self.tag_edits.is_empty() {
                e.categories = Some(self.assigned_tags(r));
            }
            if let Some(picker::Destination::Existing(parent)) = &self.destination {
                e.parent = Some(parent.clone());
            }
            let mut w = r.map(|v| v.workflow.clone()).unwrap_or_default();
            if let Some(s) = self.value("Planned") {
                let day = if s.is_empty() { None } else { Some(s.parse::<Date>()?) };
                if c.task_capabilities().context("Missing list")?.planned {
                    w.planned = None;
                    e.planned = Some(day)
                } else {
                    w.planned = day.map(|d| d.to_string())
                }
            }
            if self.rows.len() <= 1 {
                if new {
                    w.flagged = self.flag_new;
                }
                w.project = self.mode.selected() != 0;
                w.sequential = self.mode.selected() == 2;
                w.inbox = self.inbox.is_active();
                w.paused = self.paused.is_active();
                w.source = self.source.clone();
                w.from_completion = self.from_done.selected() == 1;
                w.skip_missed = self.from_done.selected() == 2;
                if let Some(s) = self.value("Repeat every (days)") {
                    w.repeat_days = if s.is_empty() {
                        0
                    } else {
                        s.parse().context("Enter days between repeats")?
                    };
                }
                ensure!(
                    w.repeat_days == 0 || c.is_local(),
                    "Repeat templates require a local list"
                );
                if let Some(s) = self.value("Review every (days)") {
                    w.review_days = if s.is_empty() {
                        0
                    } else {
                        s.parse().context("Enter a review interval in days")?
                    };
                }
                if let Some(s) = self.value("Next review") {
                    w.review = if s.is_empty() {
                        None
                    } else {
                        Some(s.parse::<Date>()?.to_string())
                    };
                }
                if !w.project {
                    w.review = None;
                    w.last_review = None;
                    w.review_days = 0;
                }
                if w.review_days > 0 && w.review.is_none() {
                    w.review = Some(jiff::Zoned::now().date().to_string());
                }
            }
            if self.destination.is_some() {
                w.inbox = self.inbox.is_active();
            }
            Ok(if let Some(r) = r {
                TaskAction::Edit(Box::new(r.clone()), e, w)
            } else {
                TaskAction::Create(c.task_list_id(), e, w)
            })
        };
        if new {
            return Ok(vec![make(
                self.lists
                    .get(self.list.selected() as usize)
                    .context("Choose a writable destination list")?,
                None,
            )?]);
        }
        self.rows
            .iter()
            .map(|r| {
                make(
                    self.lists
                        .iter()
                        .find(|c| c.id == r.task.calendar)
                        .context("Missing list")?,
                    Some(r),
                )
            })
            .collect()
    }
}

impl TaskWindow {
    pub(super) fn cancel(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        let mail = self.mail_origin.borrow().is_some();
        self.entry.take();
        self.form.set_sensitive(true);
        self.end_capture();
        self.dirty.set(false);
        self.inline_edit.set(false);
        self.reload();
        if !mail {
            self.back();
        }
    }
    pub(super) fn inspect(self: &Rc<Self>) {
        if self.dirty.get() || self.busy.get() {
            return;
        }
        let m = self.model();
        let selected = self.selected();
        if selected.is_empty() {
            self.editing.take();
            dialogs::clear_box(&self.form);
            self.save.set_sensitive(false);
            note(&self.form, "Select a task to inspect it, or choose New Task.");
            self.say(&format!(
                "{} tasks",
                self.visible.borrow().iter().flatten().collect::<HashSet<_>>().len()
            ));
            return;
        }
        self.open_form(
            selected.iter().map(|i| m.items[*i].clone()).collect(),
            false,
            None,
            None,
        );
    }
    pub(crate) fn capture(
        self: &Rc<Self>,
        project: bool,
        parent: Option<cal::TaskBinding>,
        source: Option<capture::FromMail>,
    ) {
        if !self.ready() {
            return;
        }
        let m = self.model();
        let parent = parent.or_else(|| {
            if project || self.mail_origin.borrow().is_some() {
                return None;
            }
            m.project(&self.prefs.borrow().view)
                .map(|i| m.items[i].task.binding.clone())
        });
        self.begin_capture(project);
        self.open_form(vec![], project, parent, source);
        if let Some(d) = self.quick.borrow().as_ref() {
            d.present();
        }
    }
    pub(super) fn subtask(self: &Rc<Self>) {
        if let Some(i) = self.single() {
            let m = self.model();
            let t = &m.items[i].task;
            let c = &m.lists[m.index(t.calendar)];
            if t.hierarchy_issue.is_some() {
                self.say("Repair the hierarchy in Details before adding a subtask.");
                return;
            }
            if !c.can_create_task() || !c.task_capabilities().is_some_and(|a| a.hierarchy) {
                self.say("This list cannot accept subtasks.");
                return;
            }
            self.capture(false, Some(t.binding.clone()), None);
        }
    }
    pub(super) fn save_form(self: &Rc<Self>, another: bool) {
        if self.entry.borrow().is_some() {
            return self.save_row(another);
        }
        if self.busy.get() || !self.save.is_sensitive() {
            return;
        }
        let actions = self.editing.borrow().as_ref().map(Form::build);
        match actions {
            Some(Ok(a)) => {
                let name = self.editing.borrow().as_ref().and_then(|f| match &f.destination {
                    Some(picker::Destination::Create(s)) => Some(s.clone()),
                    _ => None,
                });
                self.save_batch(a, another, name, |_| {});
            }
            Some(Err(e)) => self.say(&format!("{e:#}")),
            _ => {}
        }
    }

    fn open_form(
        self: &Rc<Self>,
        rows: Vec<TaskItem>,
        project: bool,
        parent: Option<cal::TaskBinding>,
        source: Option<capture::FromMail>,
    ) {
        let Some(g) = self.gui.upgrade() else { return };
        let m = self.model();
        let new = rows.is_empty();
        let multi = rows.len() > 1;
        let first = rows.first();
        self.editing.take();
        dialogs::clear_box(&self.form);
        let container = &self.form;
        let heading = label(&if new {
            if project { "New Project" } else { "New Task" }.into()
        } else if multi {
            format!("{} selected", rows.len())
        } else {
            if first.is_some_and(|r| r.workflow.project) {
                "Project Details".into()
            } else {
                "Task Details".into()
            }
        });
        heading.add_css_class("heading");
        if !new {
            container.append(&heading);
        }
        let mail = self.mail_origin.borrow().is_some();
        let view = if mail {
            "Inbox".to_owned()
        } else {
            self.prefs.borrow().view.clone()
        };
        if new
            && let Some(binding) = parent.as_ref()
            && let Some(r) = m.items.iter().find(|r| r.task.binding.id == binding.id)
        {
            let context = label(&format!("Subtask of {}", r.task.summary));
            context.add_css_class("dim-label");
            container.append(&context);
        }
        let default = if let Some(p) = &parent {
            Some(p.list)
        } else if let Some(t) = first {
            Some(t.task.binding.list)
        } else if !VIEWS.contains(&view.as_str()) && !view.contains(':') {
            m.lists
                .iter()
                .find(|c| c.task_list_id().id.to_string() == view)
                .map(Calendar::task_list_id)
        } else if g.cfg().calendar.default_task_list.is_none()
            && m.lists.iter().filter(|c| c.can_create_task()).count() > 1
        {
            None
        } else {
            cal::CollectionKind::Tasks
                .destination(&g.cfg(), &m.lists)
                .ok()
                .map(Calendar::task_list_id)
        };
        let ids: Vec<_> = m
            .lists
            .iter()
            .enumerate()
            .filter(|(_, c)| !new || c.can_create_task())
            .map(|(i, _)| i)
            .collect();
        let lists: Vec<_> = ids.iter().map(|i| m.lists[*i].clone()).collect();
        let list = choices(&ids.iter().map(|i| m.labels[*i].clone()).collect::<Vec<_>>());
        list.set_selected(
            lists
                .iter()
                .position(|c| Some(c.task_list_id()) == default)
                .map_or(gtk::INVALID_LIST_POSITION, |i| i as u32),
        );
        if new {
            field(container, "Save in", &list);
            if lists.is_empty() {
                note(container, "No writable lists. Use Manage Lists to create one.");
            } else if list.selected() == gtk::INVALID_LIST_POSITION {
                note(container, "Choose the destination for this task.");
            }
        } else if let Some(t) = first {
            let l = &m.labels[m.index(t.task.calendar)];
            note(
                container,
                if multi {
                    "Only changed fields apply to the selection."
                } else {
                    l
                },
            );
            if !multi && let Some(i) = self.single() {
                let ctx = &m.context[i];
                if let Some((why, j)) = m.block_reason(i) {
                    note(container, &why);
                    if j != i {
                        let show = button("Show Blocker", "Go to the task blocking this action");
                        self.click(&show, m.source_jump(j));
                        container.append(&show);
                    }
                } else if ctx.first_available {
                    note(container, "First available");
                }
                for (what, j) in [
                    ctx.dates.plan.map(|(d, j)| (format!("Planned {d}"), j)),
                    ctx.dates.deadline.map(|(d, j)| (format!("Due {}", d.date()), j)),
                    ctx.flag_from.map(|j| ("Flagged".to_owned(), j)),
                ]
                .into_iter()
                .flatten()
                .filter(|(_, j)| *j != i)
                {
                    let msg = format!("{what} · from {}", m.items[j].task.summary);
                    let show = button(&msg, "Go to the source task");
                    show.set_child(Some(&label(&msg)));
                    self.click(&show, m.source_jump(j));
                    container.append(&show);
                }
            }
            let move_to = button("Move to List…", "Move selected trees to another list");
            self.click(&move_to, |w| w.move_list());
            container.append(&move_to);
        }
        let reason = rows
            .iter()
            .find_map(|r| r.task.check_edit(&m.lists[m.index(r.task.calendar)]).err());
        let writable = reason.is_none() && !lists.is_empty();
        if let Some(e) = reason {
            note(container, &format!("Read only · {e}"));
        }
        if let Some(r) = first.filter(|_| !multi) {
            if let Some(rule) = &r.task.repeat_rule {
                note(container, &format!("Series · {}", cal::describe_rule(rule)));
            }
            if let Some(dates) = r.task.series_dates(jiff::Zoned::now().date()) {
                if !dates.is_empty() {
                    note(
                        container,
                        &format!(
                            "Next dates · {}",
                            dates.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
                        ),
                    );
                }
            } else if r.task.repeat_rule.is_some() {
                note(container, "Check upcoming dates in the provider’s task editor.");
            }
            for exception in r.task.exceptions.iter().take(8) {
                note(container, exception);
            }
            if r.task.exceptions.len() > 8 {
                note(container, "More exceptions in the provider’s task editor.");
            }
            if !r.task.activity.is_empty() || r.task.modified.is_some() {
                let log = column();
                let date = |t: Timestamp| {
                    t.to_zoned(jiff::tz::TimeZone::system())
                        .strftime("%Y-%m-%d %H:%M")
                        .to_string()
                };
                if let Some(at) = r.task.modified {
                    note(&log, &format!("Task timestamp · {}", date(at)));
                }
                for (time, action) in r.task.activity.iter().take(10) {
                    note(&log, &format!("{action} · {}", date(*time)));
                }
                let history = gtk::Expander::builder().label("Recent activity").child(&log).build();
                container.append(&history);
            }
        }
        if let Some(r) = first.filter(|r| !multi && r.task.can_edit_series(&m.lists[m.index(r.task.calendar)])) {
            note(
                container,
                "Use Microsoft To Do to complete an occurrence. This changes the entire series.",
            );
            let repeat = gtk::DropDown::from_strings(&controls::SERIES);
            repeat.set_selected(gtk::INVALID_LIST_POSITION);
            field(container, "New series rule", &repeat);
            let change = button("Change Entire Series…", "Change or end this recurring series");
            change.set_sensitive(false);
            let apply = change.downgrade();
            repeat.connect_selected_notify(move |_| {
                if let Some(b) = apply.upgrade() {
                    b.set_sensitive(true)
                }
            });
            let r = r.clone();
            self.click(&change, move |w| {
                let weak = Rc::downgrade(w);
                let r = r.clone();
                let Some(rule) = controls::SERIES.get(repeat.selected() as usize) else {
                    return;
                };
                dialogs::confirm(
                    &w.window,
                    "Change Entire Series?",
                    &format!("Repeat setting for all occurrences · {rule}"),
                    "Change Series",
                    move || {
                        if let Some(w) = weak.upgrade()
                            && w.ready()
                        {
                            let e = TaskEdit {
                                repeat: Some(rule.to_ascii_lowercase()),
                                ..Default::default()
                            };
                            w.submit(
                                vec![TaskAction::Edit(Box::new(r.clone()), e, r.workflow.clone())],
                                false,
                            );
                        }
                    },
                );
            });
            container.append(&change);
        }
        let source = source.or_else(|| {
            first.and_then(|r| {
                r.workflow.source.clone().map(|link| capture::FromMail {
                    title: String::new(),
                    link,
                    selection: None,
                })
            })
        });
        let mut quote = None;
        if let Some(mail) = &source {
            let link = &mail.link;
            let open = button("Open Original Email", "This link stays on this device");
            let link = link.clone();
            self.click(&open, move |w| w.open_source(&link));
            if new {
                if let Some(selection) = mail.selection.as_ref().filter(|s| !s.trim().is_empty()) {
                    let check = gtk::CheckButton::with_label("Include selected email text in shared notes");
                    check.set_tooltip_text(Some(&selection.chars().take(400).collect::<String>()));
                    container.append(&check);
                    quote = Some((check, selection.clone()));
                }
                note(
                    container,
                    "The email link stays here. Title and notes go to the selected list.",
                );
            } else {
                container.append(&open);
            }
        }
        let fields = column();
        container.append(&fields);
        let basics = column();
        if new {
            container.prepend(&basics);
        }
        let schedule = line();
        let advanced = column();
        let more = gtk::Expander::builder()
            .label("Organization and repeat")
            .child(&advanced)
            .expanded(project)
            .build();
        let timed = Rc::new(Cell::new(true));
        let mut map = BTreeMap::new();
        let mut entry = |name: &'static str, values: Vec<String>, placeholder: &str| {
            let initial = values.first().cloned().unwrap_or_default();
            let mixed = values.iter().any(|s| s != &initial);
            let initial = if mixed { String::new() } else { initial };
            let widget = gtk::Entry::builder()
                .text(&initial)
                .placeholder_text(if mixed { "Mixed · unchanged" } else { placeholder })
                .hexpand(true)
                .build();
            widget.set_editable(writable);
            let immediate = !new && !multi;
            let display: gtk::Widget = match name {
                "Priority" | "Repeat series" => {
                    controls::choice(self, &widget, name == "Priority", mixed, immediate).upcast()
                }
                "Repeat every (days)" | "Review every (days)" => controls::interval(&widget).upcast(),
                "Tags" => controls::tags(&widget, &self.prefs.borrow().organize).upcast(),
                "Title" => widget.clone().upcast(),
                _ => controls::date_button(self, name, &widget, timed.clone(), mixed, immediate).upcast(),
            };
            let slot = column();
            slot.set_hexpand(true);
            let section = match name {
                "Title" if new => &basics,
                "Planned" | "Deadline" if new => {
                    schedule.append(&slot);
                    &slot
                }
                "Start" | "Priority" | "Reminder" if new => &advanced,
                "Repeat every (days)" | "Review every (days)" | "Next review" | "Repeat series" => &advanced,
                _ => &fields,
            };
            let caption = match name {
                "Repeat every (days)" => "Repeat",
                "Review every (days)" => "Review",
                _ => name,
            };
            if !new
                && matches!(
                    name,
                    "Start" | "Planned" | "Deadline" | "Priority" | "Reminder" | "Next review"
                )
            {
                let row = line();
                let title = label(caption);
                title.set_width_chars(10);
                title.set_mnemonic_widget(Some(&display));
                row.append(&title);
                display.set_hexpand(true);
                row.append(&display);
                section.append(&row);
            } else {
                field(section, caption, &display);
            }
            let touched = Rc::new(Cell::new(false));
            let mark = touched.clone();
            let weak = Rc::downgrade(self);
            widget.connect_changed(move |_| {
                mark.set(true);
                if let Some(w) = weak.upgrade() {
                    w.dirty.set(true)
                }
            });
            map.insert(
                name,
                Field {
                    entry: widget.clone(),
                    display,
                    touched,
                    mixed,
                    initial,
                },
            );
            widget
        };
        let title = if multi {
            None
        } else {
            let title = entry(
                "Title",
                vec![
                    first
                        .map(|r| r.task.summary.clone())
                        .or_else(|| source.as_ref().map(|v| v.title.clone()))
                        .unwrap_or_default(),
                ],
                "What needs doing?",
            );
            let weak = Rc::downgrade(self);
            title.connect_activate(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.save_form(new && !mail)
                }
            });
            Some(title)
        };
        let initial_notes = first
            .filter(|_| !multi)
            .map(|r| r.task.description.clone())
            .unwrap_or_default();
        let notes = gtk::TextBuffer::new(None);
        notes.set_text(&initial_notes);
        if !multi {
            let n = gtk::TextView::builder()
                .buffer(&notes)
                .wrap_mode(gtk::WrapMode::WordChar)
                .editable(writable)
                .height_request(64)
                .build();
            if new {
                fields.append(&schedule);
                let expander = gtk::Expander::builder().label("Add note").child(&n).build();
                fields.append(&expander);
            } else {
                field(&fields, "Notes", &n);
            }
            let weak = Rc::downgrade(self);
            notes.connect_changed(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.dirty.set(true)
                }
            });
        }
        let current = parent
            .as_ref()
            .and_then(|b| m.items.iter().position(|r| r.task.binding.id == b.id))
            .or_else(|| {
                first
                    .and_then(|r| m.items.iter().position(|v| v.task.binding.id == r.task.binding.id))
                    .and_then(|i| m.context[i].parent)
            });
        let current = current.and_then(|i| m.project_of(i)).filter(|_| !multi);
        let project_button = button(
            current.map_or("Choose Project…", |i| m.items[i].task.summary.as_str()),
            "Find or create a project",
        );
        if let Some(i) = current {
            project_button.set_tooltip_text(Some(&m.path(i)));
        }
        if let Some(l) = project_button.child().and_downcast::<gtk::Label>() {
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            l.set_max_width_chars(24);
        }
        let tag_button = button("Choose Tags…", "Browse, create or remove tags");
        for (b, project) in [(&project_button, true), (&tag_button, false)] {
            let weak = Rc::downgrade(self);
            b.set_sensitive(writable);
            b.connect_clicked(move |b| {
                if let Some(w) = weak.upgrade() {
                    w.picker(b.upcast_ref(), project, false)
                }
            });
        }
        field(&fields, "Project", &project_button);
        let parent_dd = gtk::DropDown::from_strings(&["No parent"]);
        let parents = Rc::new(RefCell::new(Vec::new()));
        let parent_uid = parent
            .as_ref()
            .map(|b| b.uid.clone())
            .or_else(|| first.and_then(|r| r.task.parent.clone()));
        let repair = first.and_then(|t| t.task.hierarchy_issue);
        if !multi {
            if let Some(issue) = repair {
                if writable {
                    note(
                        &fields,
                        &format!("{issue}. Choose a parent or No parent to repair this task."),
                    );
                } else {
                    note(&fields, &format!("{issue}. Resolve the original item in its provider."));
                }
            }
            field(&advanced, "Parent", &parent_dd);
            if !new && parent_uid.is_some() || repair.is_some() {
                more.set_expanded(true);
            }
        }
        let dates = |f: fn(&TaskItem) -> String| rows.iter().map(f).collect();
        entry("Start", dates(|r| date_text(&r.task.start)), "YYYY-MM-DD [HH:MM zone]");
        entry(
            "Planned",
            dates(|r| r.planned().map(|d| d.to_string()).unwrap_or_default()),
            "YYYY-MM-DD",
        );
        entry(
            "Deadline",
            dates(|r| date_text(&r.task.deadline)),
            "YYYY-MM-DD [HH:MM zone]",
        );
        entry("Tags", dates(|r| r.task.categories.join(", ")), "Comma separated");
        fields.append(&tag_button);
        entry(
            "Priority",
            dates(|r| {
                if r.task.priority == 0 {
                    String::new()
                } else {
                    r.task.priority.to_string()
                }
            }),
            "1 high · 9 low · 0 none",
        );
        entry("Reminder", dates(reminder), "2027-01-01T09:00-08:00");
        if rows.iter().any(|r| !r.task.alarms.is_empty() && reminder(r).is_empty()) {
            note(&fields, "Existing relative alarm kept unless replaced.");
        }
        if !multi {
            entry(
                "Repeat series",
                dates(|r| r.task.repeat_rule.clone().unwrap_or_default()),
                "daily, weekly, monthly, yearly",
            );
        }
        let workflow = first.map(|r| r.workflow.clone()).unwrap_or_default();
        let mode = gtk::DropDown::from_strings(&["Task", "Parallel project", "Sequential project"]);
        mode.set_selected(if workflow.sequential {
            2
        } else {
            u32::from(project || workflow.project)
        });
        let paused = gtk::CheckButton::with_label("Paused");
        paused.set_active(workflow.paused);
        let inbox = gtk::CheckButton::with_label("In Inbox · awaiting organization");
        inbox.set_active(if new {
            view == "Inbox" && parent.is_none()
        } else {
            workflow.inbox
        });
        let from_done = gtk::DropDown::from_strings(&["Keep scheduled dates", "From completion", "Skip missed dates"]);
        from_done.set_selected(if workflow.from_completion {
            1
        } else if workflow.skip_missed {
            2
        } else {
            0
        });
        let schedule = column();
        if !multi {
            note(&advanced, "Project settings, Inbox and reviews stay on this device.");
            field(&advanced, "Type", &mode);
            advanced.append(&paused);
            advanced.append(&inbox);
            entry(
                "Review every (days)",
                dates(|r| {
                    if r.workflow.review_days > 0 {
                        r.workflow.review_days.to_string()
                    } else {
                        String::new()
                    }
                }),
                "Projects only",
            );
            entry(
                "Next review",
                dates(|r| r.workflow.review.clone().unwrap_or_default()),
                "YYYY-MM-DD",
            );
            entry(
                "Repeat every (days)",
                dates(|r| {
                    if r.workflow.repeat_days > 0 {
                        r.workflow.repeat_days.to_string()
                    } else {
                        String::new()
                    }
                }),
                "Local tasks and projects",
            );
            schedule.append(&from_done);
            let preview = gtk::Label::builder().wrap(true).xalign(0.).build();
            schedule.append(&preview);
            advanced.append(&schedule);
            let inputs = ["Repeat every (days)", "Planned", "Deadline", "Start"].map(|key| map[key].entry.downgrade());
            let update = {
                let preview = preview.downgrade();
                let mode = from_done.downgrade();
                Rc::new(move || {
                    let (Some(preview), Some(mode)) = (preview.upgrade(), mode.upgrade()) else {
                        return;
                    };
                    let [interval, planned, due, start] = inputs
                        .each_ref()
                        .map(|w| w.upgrade().map(|e| e.text()).unwrap_or_default());
                    let days = interval.parse::<u16>().unwrap_or_default();
                    mode.set_visible(days > 0);
                    preview.set_visible(days > 0);
                    if days > 0 {
                        let flow = cal::Workflow {
                            repeat_days: days,
                            from_completion: mode.selected() == 1,
                            skip_missed: mode.selected() == 2,
                            ..Default::default()
                        };
                        let dates = repeat_preview(&flow, [&planned, &due, &start], jiff::Zoned::now().date());
                        preview.set_text(&dates.unwrap_or_else(|_| "Check repeat dates.".to_string()));
                    }
                })
            };
            update();
            for field in ["Repeat every (days)", "Planned", "Deadline", "Start"] {
                let update = update.clone();
                map[field].entry.connect_changed(move |_| update());
            }
            from_done.connect_selected_notify(move |_| update());
            if let Some(r) = first.filter(|r| r.workflow.repeat_days > 0 && !r.finished() && writable) {
                let branch = self.single().is_some_and(|i| m.context[i].end > i + 1);
                note(
                    &fields,
                    if branch {
                        "Completing the subtree creates a new project with open children. Skipping advances this project and resets its children."
                    } else {
                        "Completing creates the next task. Skipping moves this one forward without completing it."
                    },
                );
                for skip in [true, false] {
                    let action = if skip {
                        button("Skip This Occurrence", "Advance once without completing")
                    } else {
                        button("Stop Repeating", "Keep this task and its children")
                    };
                    let r = r.clone();
                    self.click(&action, move |w| {
                        if !w.ready() {
                            return;
                        }
                        let task = Box::new(r.clone());
                        let action = if skip {
                            TaskAction::Skip(task)
                        } else {
                            TaskAction::Edit(
                                task,
                                TaskEdit::default(),
                                cal::Workflow {
                                    repeat_days: 0,
                                    from_completion: false,
                                    skip_missed: false,
                                    ..r.workflow.clone()
                                },
                            )
                        };
                        w.submit(vec![action], false);
                    });
                    fields.append(&action);
                }
            }
        }
        if !multi {
            let review = ["Review every (days)", "Next review"].map(|k| map[k].display.clone());
            let mode_changed = move |mode: &gtk::DropDown| {
                for w in &review {
                    w.set_visible(mode.selected() != 0);
                    if let Some(l) = w.prev_sibling() {
                        l.set_visible(w.get_visible());
                    }
                }
            };
            mode_changed(&mode);
            mode.connect_selected_notify(mode_changed);
            fields.append(&more);
        }
        let reason = label("");
        reason.set_wrap(true);
        reason.set_ellipsize(gtk::pango::EllipsizeMode::None);
        reason.add_css_class("dim-label");
        fields.append(&reason);
        let capabilities = {
            let project_button = project_button.clone();
            let tag_button = tag_button.clone();
            let entries: Vec<_> = map.iter().map(|(k, f)| (*k, f.display.clone())).collect();
            let (dd, parents, from_done, lists, m) = (
                parent_dd.clone(),
                parents.clone(),
                from_done.clone(),
                lists.clone(),
                m.clone(),
            );
            let existing: HashSet<_> = rows.iter().map(|r| r.task.calendar).collect();
            let current = first.map(TaskItem::id);
            let branch = current
                .as_ref()
                .and_then(|id| m.items.iter().position(|t| t.id() == *id))
                .map(|i| i..m.context[i].end);
            move |list: &gtk::DropDown| {
                let chosen = lists.get(list.selected() as usize);
                let target: Vec<_> = lists
                    .iter()
                    .filter(|c| {
                        if new {
                            chosen.is_some_and(|x| x.id == c.id)
                        } else {
                            existing.contains(&c.id)
                        }
                    })
                    .collect();
                let caps: Vec<_> = target.iter().filter_map(|c| c.task_capabilities()).collect();
                let local = !target.is_empty() && target.iter().all(|c| c.is_local());
                project_button.set_sensitive(writable && target.len() == 1 && caps.iter().all(|a| a.hierarchy));
                tag_button.set_sensitive(writable && !target.is_empty() && caps.iter().all(|a| a.categories));
                timed.set(caps.iter().all(|a| a.timed));
                let graph = chosen.is_some_and(|c| c.details.service == cal::Service::GraphTasks);
                let mut disabled = Vec::new();
                for (name, e) in &entries {
                    let enabled = caps.iter().all(|a| match *name {
                        "Priority" => a.priority,
                        "Tags" => a.categories,
                        "Reminder" => a.reminder,
                        "Start" => a.start,
                        "Repeat every (days)" => local,
                        "Repeat series" => graph,
                        _ => true,
                    });
                    if !enabled && !name.starts_with("Repeat") {
                        disabled.push(*name)
                    }
                    if *name != "Title" {
                        e.set_sensitive(writable && enabled);
                    }
                    e.set_tooltip_text((!enabled).then_some("Unavailable for this list"));
                    if *name == "Repeat series" || *name == "Repeat every (days)" {
                        e.set_visible(enabled);
                        if let Some(l) = e.prev_sibling() {
                            l.set_visible(enabled);
                        }
                    }
                }
                schedule.set_visible(local);
                from_done.set_sensitive(local && writable);
                let mut info = String::new();
                if caps.iter().any(|c| !c.planned) {
                    info.push_str("Planned dates stay on this device. ");
                }
                if caps.iter().any(|c| !c.timed) {
                    info.push_str("Dates only. ");
                }
                if !disabled.is_empty() {
                    info += &format!("Unavailable here · {}", disabled.join(", "));
                }
                reason.set_text(&info);
                let mut names = vec!["No parent".to_owned()];
                let mut p = parents.borrow_mut();
                p.clear();
                let mut pos = if !new && (parent_uid.is_some() || repair.is_some()) {
                    gtk::INVALID_LIST_POSITION
                } else {
                    0
                };
                if let Some(c) = chosen
                    && c.task_capabilities().is_some_and(|a| a.hierarchy)
                {
                    for (_, r) in m.items.iter().enumerate().filter(|(i, r)| {
                        r.task.calendar == c.id
                            && r.task.hierarchy_issue.is_none()
                            && !branch.as_ref().is_some_and(|b| b.contains(i))
                    }) {
                        names.push(format!("{}{}", "  ".repeat(r.task.depth.min(10)), r.task.summary));
                        p.push(r.task.binding.clone());
                        if parent_uid.as_ref() == Some(&r.task.binding.uid) {
                            pos = p.len() as u32;
                        }
                    }
                }
                // GtkDropDown autoselects its first entry. Keep an explicit
                // unchanged choice so picking “No parent” is a real edit.
                if pos == gtk::INVALID_LIST_POSITION {
                    pos = names.len() as u32;
                    names.push("Keep unresolved parent".into());
                }
                dd.set_model(Some(&gtk::StringList::new(
                    &names.iter().map(String::as_str).collect::<Vec<_>>(),
                )));
                dd.set_selected(pos);
                dd.set_sensitive(writable && caps.iter().all(|a| a.hierarchy));
            }
        };
        capabilities(&list);
        let original_parent = parent_dd.selected();
        if new {
            list.connect_selected_notify(capabilities);
            let weak = Rc::downgrade(self);
            list.connect_selected_notify(move |_| {
                if let Some(w) = weak.upgrade()
                    && let Some(f) = w.editing.borrow_mut().as_mut()
                {
                    f.destination = None;
                    f.project_button.set_label("Choose Project…");
                }
            });
        }
        for check in [&paused, &inbox] {
            check.set_sensitive(writable);
            let weak = Rc::downgrade(self);
            check.connect_toggled(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.dirty.set(true)
                }
            });
        }
        mode.set_sensitive(writable);
        for dd in [&mode, &parent_dd, &from_done] {
            let weak = Rc::downgrade(self);
            dd.connect_selected_notify(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.dirty.set(true)
                }
            });
        }
        self.save.set_sensitive(writable);
        self.save.set_label(if new { "Create" } else { "Save" });
        if new {
            if let Some((d, _)) = planner::range(&view) {
                map["Planned"].entry.set_text(&d.to_string());
            } else if let Some(tag) = view.strip_prefix("tag:")
                && map["Tags"].entry.is_sensitive()
            {
                map["Tags"].entry.set_text(tag);
                map["Tags"].entry.emit_activate();
            } else if view == "Today" {
                map["Planned"].entry.set_text(&jiff::Zoned::now().date().to_string());
            }
        }
        self.editing.replace(Some(Form {
            rows,
            fields: map,
            notes,
            initial_notes,
            list,
            lists,
            parent: parent_dd,
            parents,
            original_parent,
            destination: None,
            project_button,
            tag_button,
            tag_edits: Default::default(),
            mode,
            paused,
            inbox,
            from_done,
            source: source.map(|p| p.link),
            flag_new: new && view == "Flagged",
            quote,
        }));
        if new {
            self.dirty.set(true);
            self.say(if mail {
                "Enter saves and returns to Mail · Esc cancels"
            } else {
                "Enter adds another · Ctrl+S saves · Esc cancels"
            });
            if let Some(t) = title {
                if let Some(d) = self.quick.borrow().as_ref() {
                    gtk::prelude::GtkWindowExt::set_focus(d, Some(&t));
                }
                t.grab_focus();
                t.select_region(0, -1);
            }
        }
    }
}

fn repeat_preview(flow: &cal::Workflow, dates: [&str; 3], today: Date) -> Result<String> {
    let anchor = dates
        .into_iter()
        .find(|s| !s.trim().is_empty())
        .map(|s| s.split_whitespace().next().unwrap().parse::<Date>())
        .transpose()?
        .unwrap_or(today);
    let next = flow.next_date(anchor, today, false)?;
    let interval = i64::from(flow.repeat_days).days();
    let second = next.checked_add(interval)?;
    let third = second.checked_add(interval)?;
    let when = if anchor < today {
        "If completed today (late)"
    } else if flow.from_completion {
        "If completed today"
    } else {
        "Next dates"
    };
    Ok(format!(
        "{when} · {next}, {second}, {third}\nSkip once · {}",
        flow.next_date(anchor, today, true)?
    ))
}

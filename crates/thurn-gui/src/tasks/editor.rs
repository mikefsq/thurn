use super::*;
use std::collections::BTreeMap;

fn date_text(value: &Option<TaskDate>) -> String {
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
fn date(text: &str) -> Result<Option<TaskDate>> {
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
    mode: gtk::DropDown,
    paused: gtk::CheckButton,
    inbox: gtk::CheckButton,
    from_done: gtk::CheckButton,
    source: Option<MailSource>,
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
        if v.as_str() == f.initial && !(k == "Title" && self.rows.is_empty()) {
            return None;
        }
        Some(v.trim().to_string())
    }
    fn build(&self) -> Result<Vec<TaskAction>> {
        let mut edit = TaskEdit {
            title: self.value("Title"),
            ..Default::default()
        };
        let new = self.rows.is_empty();
        if let Some(t) = &edit.title {
            ensure!(!t.is_empty(), "Enter a title")
        }
        let notes = self.notes.text(&self.notes.start_iter(), &self.notes.end_iter(), false);
        if notes.as_str() != self.initial_notes {
            edit.notes = Some(notes.to_string())
        }
        if let Some(s) = self.value("Tags") {
            edit.categories = Some(
                s.split(',')
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
                    .collect(),
            );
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
        if parent != self.original_parent || new && parent > 0 {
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
            let mut w = r.map(|v| v.workflow.clone()).unwrap_or_default();
            if let Some(s) = self.value("Planned") {
                let day = if s.is_empty() { None } else { Some(s.parse::<Date>()?) };
                if c.task_capabilities().context("Missing list")?.planned {
                    e.planned = Some(day)
                } else {
                    w.planned = day.map(|d| d.to_string())
                }
            }
            if self.rows.len() <= 1 {
                w.project = self.mode.selected() != 0;
                w.sequential = self.mode.selected() == 2;
                w.inbox = self.inbox.is_active();
                w.paused = self.paused.is_active();
                w.source = self.source.clone();
                w.from_completion = self.from_done.is_active();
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
                    w.review_days = 0;
                }
                if w.review_days > 0 && w.review.is_none() {
                    w.review = Some(jiff::Zoned::now().date().to_string());
                }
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
        self.dirty.set(false);
        self.inline_edit.set(false);
        self.reload();
        self.back();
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
            self.say(&format!("{} tasks", self.visible.borrow().len()));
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
        source: Option<(String, MailSource)>,
    ) {
        if !self.ready() {
            return;
        }
        self.show_details();
        self.open_form(vec![], project, parent, source);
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
        if self.busy.get() || !self.save.is_sensitive() {
            return;
        }
        let actions = self.editing.borrow().as_ref().map(Form::build);
        match actions {
            Some(Ok(a)) => self.submit(a, another),
            Some(Err(e)) => self.say(&format!("{e:#}")),
            _ => {}
        }
    }

    fn open_form(
        self: &Rc<Self>,
        rows: Vec<TaskItem>,
        project: bool,
        parent: Option<cal::TaskBinding>,
        source: Option<(String, MailSource)>,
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
            "Task Details".into()
        });
        heading.add_css_class("heading");
        container.append(&heading);
        let view = self.prefs.borrow().view.clone();
        let default = if let Some(p) = &parent {
            Some(p.list)
        } else if let Some(t) = first {
            Some(t.task.binding.list)
        } else if !VIEWS.contains(&view.as_str()) {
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
            let move_to = button("Move to List…", "Move selected trees to another list");
            self.click(&move_to, |w| w.move_list());
            container.append(&move_to);
        }
        let reason = rows.iter().find_map(|r| {
            r.task
                .check_edit(&m.lists[m.index(r.task.calendar)])
                .err()
        });
        let writable = reason.is_none() && !lists.is_empty();
        if let Some(e) = reason {
            note(container, &format!("Read only · {e}"));
        }
        if let Some(r) = first.filter(|r| !multi && r.task.can_edit_series(&m.lists[m.index(r.task.calendar)])) {
            note(
                container,
                "Use Microsoft To Do to complete an occurrence. This changes the entire series.",
            );
            let change = button("Change Series…", "Change or end this recurring series");
            let r = r.clone();
            self.click(&change, move |w| {
                let weak = Rc::downgrade(w);
                let r = r.clone();
                dialogs::ask_text(
                    &w.window,
                    "Change Entire Series",
                    "Daily, weekly, monthly, yearly or none to end",
                    "",
                    "Change Series",
                    move |text| {
                        if let Some(w) = weak.upgrade()
                            && w.ready()
                        {
                            let e = TaskEdit {
                                repeat: Some(text.trim().to_ascii_lowercase()),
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
        let source = source.or_else(|| first.and_then(|r| r.workflow.source.clone().map(|s| (String::new(), s))));
        if let Some((_, link)) = &source {
            let open = button("Open Original Email", "This link stays on this device");
            let link = link.clone();
            self.click(&open, move |w| {
                if let Some(g) = w.gui.upgrade() {
                    match link.resolve(&g.store) {
                        Ok(r) => crate::msgwin::MessageWindow::open(&g, r),
                        Err(e) => w.say(&e.to_string()),
                    }
                }
            });
            container.append(&open);
            note(
                container,
                "The email link stays on this device. The task title is shared with the selected list.",
            );
        }
        let fields = column();
        container.append(&fields);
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
            field(&fields, name, &widget);
            let weak = Rc::downgrade(self);
            widget.connect_changed(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.dirty.set(true)
                }
            });
            map.insert(
                name,
                Field {
                    entry: widget.clone(),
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
                        .or_else(|| source.as_ref().map(|v| v.0.clone()))
                        .unwrap_or_default(),
                ],
                "What needs doing?",
            );
            let weak = Rc::downgrade(self);
            title.connect_activate(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.save_form(new)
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
                .height_request(78)
                .build();
            field(&fields, "Notes", &n);
            let weak = Rc::downgrade(self);
            notes.connect_changed(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.dirty.set(true)
                }
            });
        }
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
            field(&fields, "Parent", &parent_dd);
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
        let from_done = gtk::CheckButton::with_label("Repeat from completion");
        from_done.set_active(workflow.from_completion);
        if !multi {
            note(&fields, "Project settings, Inbox and reviews stay on this device.");
            field(&fields, "Type", &mode);
            fields.append(&paused);
            fields.append(&inbox);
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
            fields.append(&from_done);
            if workflow.repeat_days > 0 {
                note(
                    &fields,
                    "Completing creates a fresh copy. Clear Repeat every (days) to end the series.",
                );
            }
        }
        let reason = label("");
        reason.set_wrap(true);
        reason.set_ellipsize(gtk::pango::EllipsizeMode::None);
        reason.add_css_class("dim-label");
        fields.append(&reason);
        let capabilities = {
            let entries: Vec<_> = map.iter().map(|(k, f)| (*k, f.entry.clone())).collect();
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
                    if !enabled {
                        disabled.push(*name)
                    }
                    e.set_editable(writable && enabled);
                    e.set_tooltip_text((!enabled).then_some("Unavailable for this list"));
                    if *name == "Repeat series" || *name == "Repeat every (days)" {
                        e.set_visible(enabled);
                        if let Some(l) = e.prev_sibling() {
                            l.set_visible(enabled);
                        }
                    }
                }
                from_done.set_visible(local);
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
        }
        for check in [&paused, &inbox, &from_done] {
            check.set_sensitive(writable);
            let weak = Rc::downgrade(self);
            check.connect_toggled(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.dirty.set(true)
                }
            });
        }
        mode.set_sensitive(writable);
        for dd in [&mode, &parent_dd] {
            let weak = Rc::downgrade(self);
            dd.connect_selected_notify(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.dirty.set(true)
                }
            });
        }
        self.save.set_sensitive(writable);
        self.save.set_label(if new { "Create" } else { "Save" });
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
            mode,
            paused,
            inbox,
            from_done,
            source: source.map(|p| p.1),
        }));
        if new {
            self.dirty.set(true);
            self.say("Enter adds a sibling · Ctrl+S saves");
            if let Some(t) = title {
                t.grab_focus();
                t.select_region(0, -1);
            }
        }
    }
}

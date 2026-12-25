use super::*;
use thurn_app::tasks::editor as shared;
use dates::{date_text, reminder, repeat_preview};
use std::collections::BTreeMap;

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
    tag_edits: organize::Edits,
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
        shared::changed(k, self.rows.is_empty(), f.entry.text().as_str(), &f.initial, f.mixed, f.touched.get())
    }

    pub(super) fn assignment_data(&self, project: bool) -> Option<(&Calendar, Vec<Vec<String>>)> {
        let list = self.lists.get(self.list.selected() as usize)?;
        if !shared::can_assign(list, &self.lists, &self.rows, project) { return None; }
        let values = if self.rows.is_empty() {
            vec![self.assigned_tags(None)]
        } else {
            self.rows.iter().map(|r| self.assigned_tags(Some(r))).collect()
        };
        Some((list, values))
    }
    pub(super) fn contains_branch(&self, m: &Model, i: usize) -> bool {
        shared::contains_branch(m, &self.rows, i)
    }

    fn assigned_tags(&self, row: Option<&TaskItem>) -> Vec<String> {
        shared::assigned_tags(row, self.value("Tags").as_deref(), self.fields.get("Tags").is_some_and(|f| f.mixed), &self.tag_edits)
    }

    pub(super) fn apply_tags(&mut self, edits: &organize::Edits) {
        let field = &self.fields["Tags"];
        if field.mixed {
            self.tag_edits.extend(edits.clone());
            self.tag_button
                .set_label(&format!("{} tag changes…", self.tag_edits.len()));
        } else {
            let mut tags = self.assigned_tags(self.rows.first());
            organize::apply(&mut tags, edits);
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
        let notes = self.notes.text(&self.notes.start_iter(), &self.notes.end_iter(), false);
        shared::Draft {
            lists: &self.lists,
            list: self.lists.get(self.list.selected() as usize),
            rows: &self.rows,
            notes: notes.as_str(),
            initial_notes: &self.initial_notes,
            quote: self.quote.as_ref().filter(|(on, _)| on.is_active()).map(|(_, text)| text.as_str()),
            parents: &self.parents.borrow(),
            parent: self.parent.selected() as usize,
            original_parent: self.original_parent as usize,
            destination: self.destination.as_ref(),
            mixed_tags: self.fields.get("Tags").is_some_and(|f| f.mixed),
            tag_edits: &self.tag_edits,
            flag_new: self.flag_new,
            project: self.mode.selected() != 0,
            sequential: self.mode.selected() == 2,
            paused: self.paused.is_active(),
            inbox: self.inbox.is_active(),
            source: self.source.clone(),
            from_completion: self.from_done.selected() == 1,
            skip_missed: self.from_done.selected() == 2,
            planning: None,
            organize: false,
        }.actions(|key| self.value(key), jiff::Zoned::now().date())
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
                        self.click(&show, rows::source_jump(&m, j));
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
                    self.click(&show, rows::source_jump(&m, j));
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
                            w.submit(vec![inline::series(&r, rule)], false);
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
                        w.submit(vec![inline::repeat(r.clone(), skip)], false);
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
                let caps = shared::Capabilities::for_lists(&target, chosen);
                project_button.set_sensitive(writable && target.len() == 1 && caps.hierarchy);
                tag_button.set_sensitive(writable && caps.tags);
                timed.set(caps.timed);
                let mut disabled = Vec::new();
                for (name, e) in &entries {
                    let enabled = caps.supports(name);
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
                schedule.set_visible(caps.local);
                from_done.set_sensitive(caps.local && writable);
                reason.set_text(&caps.limits(&disabled));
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
                dd.set_sensitive(writable && caps.hierarchy);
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

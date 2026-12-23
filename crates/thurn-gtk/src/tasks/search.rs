use super::*;
pub(super) use thurn_app::tasks::search::*;

impl TaskWindow {
    pub(super) fn filters(self: &Rc<Self>, button: &gtk::MenuButton) {
        let popup = gtk::Popover::new();
        let body = column();
        pad(&body, 6);
        popup.set_child(Some(&body));
        button.set_popover(Some(&popup));
        let title = label("Narrow this view");
        title.add_css_class("heading");
        body.append(&title);
        let field = gtk::DropDown::from_strings(&[
            "Status",
            "Has",
            "Tag",
            "List or account",
            "Project",
            "Priority",
            "Deadline",
            "Planned",
        ]);
        let value = gtk::Entry::new();
        let presets = gtk::DropDown::new(None::<gtk::StringList>, None::<gtk::Expression>);
        let exclude = gtk::CheckButton::with_label("Exclude matches");
        let add = gtk::Button::builder()
            .label("Add filter")
            .hexpand(true)
            .css_classes(["suggested-action"])
            .build();
        let options = line();
        options.append(&exclude);
        options.append(&add);
        for widget in [
            field.upcast_ref::<gtk::Widget>(),
            presets.upcast_ref(),
            value.upcast_ref(),
            options.upcast_ref(),
        ] {
            body.append(widget);
        }
        let help = gtk::Label::builder().label("Combine filters with search text.\nDates accept today, tomorrow, week, past,\nfuture, none or a date like <=2027-01-31.").xalign(0.).css_classes(["caption","dim-label"]).build();
        body.append(&help);
        let entry = value.clone();
        let choices = presets.clone();
        let update = move |field: &gtk::DropDown| {
            let (items, hint): (&[&str], _) = match field.selected() {
                0 => (
                    &[
                        "open",
                        "done",
                        "cancelled",
                        "available",
                        "first",
                        "blocked",
                        "overdue",
                        "flagged",
                        "project",
                        "paused",
                    ],
                    "",
                ),
                1 => (&["mail", "notes", "tag"], ""),
                2 => (&[], "Tag name"),
                3 => (&[], "List or account name"),
                4 => (&[], "Project name"),
                5 => (&["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"], ""),
                _ => (&[], "today, week, YYYY-MM-DD…"),
            };
            choices.set_model(Some(&gtk::StringList::new(items)));
            choices.set_visible(!items.is_empty());
            entry.set_visible(items.is_empty());
            entry.set_placeholder_text(Some(hint));
            entry.set_text("");
        };
        update(&field);
        field.connect_selected_notify(update);
        let pop = popup.downgrade();
        self.click(&add, move |w| {
            let key = ["is", "has", "tag", "list", "project", "priority", "due", "planned"][field.selected() as usize];
            let text = if presets.get_visible() {
                presets
                    .selected_item()
                    .and_downcast::<gtk::StringObject>()
                    .map(|s| s.string())
                    .unwrap_or_default()
            } else {
                value.text()
            };
            if text.trim().is_empty() {
                value.grab_focus();
                return;
            }
            let minus = if exclude.is_active() { "-" } else { "" };
            let q = format!("{} {minus}{}", w.search.text().trim(), term(key, text.trim()));
            w.search.set_text(q.trim());
            w.search.set_position(-1);
            if let Some(p) = pop.upgrade() {
                p.popdown();
            }
        });
    }

    pub(super) fn rename_view(self: &Rc<Self>, i: usize) {
        let Some(saved) = self.prefs.borrow().saved.get(i).cloned() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let initial = saved.name.clone();
        dialogs::ask_text(
            &self.window,
            "Rename Saved View",
            "Name",
            &initial,
            "Rename",
            move |name| {
                if let Some(w) = weak.upgrade()
                    && !name.trim().is_empty()
                {
                    let mut p = w.prefs.borrow_mut();
                    if p.saved.get(i) != Some(&saved) {
                        return;
                    }
                    p.saved[i].name = name.trim().into();
                    drop(p);
                    w.navigation();
                    w.persist();
                }
            },
        );
    }
}

impl TaskWindow {
    pub(super) fn add_tag(self: &Rc<Self>, tag: &str) {
        if !self.ready() {
            return;
        }
        let m = self.model();
        let mut actions = Vec::new();
        for i in self.selected() {
            let r = &m.items[i];
            let list = &m.lists[m.index(r.task.calendar)];
            if !list.task_capabilities().is_some_and(|c| c.categories) || r.task.check_edit(list).is_err() {
                return self.say("Select editable tasks from lists that support tags.");
            }
            let mut tags = r.task.categories.clone();
            if tags.iter().any(|t| t.to_lowercase() == tag.to_lowercase()) {
                continue;
            }
            tags.push(tag.into());
            let edit = TaskEdit {
                categories: Some(tags),
                ..Default::default()
            };
            actions.push(TaskAction::Edit(Box::new(r.clone()), edit, r.workflow.clone()));
        }
        self.submit(actions, false)
    }
}

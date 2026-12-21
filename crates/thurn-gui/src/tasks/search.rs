use super::*;

pub(super) fn term(field: &str, value: &str) -> String {
    if value.contains([' ', '"', '\\']) {
        format!("{field}:\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        format!("{field}:{value}")
    }
}

// Quoted values keep spaces. All terms must match, and a leading minus excludes.
pub(super) fn terms(query: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = query.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' if quoted && matches!(chars.peek(), Some('"' | '\\')) => word.push(chars.next().unwrap()),
            c if c.is_whitespace() && !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn date_matches(value: Option<Date>, q: &str, today: Date) -> bool {
    if q == "none" {
        return value.is_none();
    }
    let Some(date) = value else { return false };
    match q {
        "today" => date == today,
        "tomorrow" => Some(date) == today.checked_add(1.day()).ok(),
        "past" | "overdue" => date < today,
        "future" => date > today,
        "week" => date >= today && date < today.saturating_add(7.days()),
        _ => {
            let parsed = q.trim_start_matches(['<', '>', '=']).parse::<Date>();
            let Ok(d) = parsed else { return false };
            match q.split_once(|c: char| c.is_ascii_digit()).map(|(s, _)| s) {
                Some("<") => date < d,
                Some(">") => date > d,
                Some("<=") => date <= d,
                Some(">=") => date >= d,
                _ => date == d,
            }
        }
    }
}

pub(super) fn matches(m: &Model, i: usize, words: &[String], today: Date) -> bool {
    let r = &m.items[i];
    let t = &r.task;
    let list = || m.labels[m.index(t.calendar)].to_lowercase();
    let hay = std::cell::OnceCell::new();
    words.iter().all(|word| {
        let exclude = word.starts_with('-') && word.len() > 1;
        let word = if exclude { &word[1..] } else { word };
        let found = match word.split_once(':') {
            Some(("tag", v)) => t.categories.iter().any(|s| s.to_lowercase() == v),
            Some(("list", v)) => list().contains(v),
            Some(("project", v)) => {
                let mut root = Some(i);
                while let Some(n) = root {
                    if m.items[n].workflow.project && m.items[n].task.summary.to_lowercase().contains(v) {
                        return !exclude;
                    }
                    root = m.context[n].parent;
                }
                false
            }
            Some(("due", v)) => date_matches(m.context[i].dates.due().map(|d| d.date()), v, today),
            Some(("planned", v)) => date_matches(m.context[i].dates.planned(), v, today),
            Some(("priority", v)) => v.parse::<u8>() == Ok(t.priority),
            Some(("has", "mail")) => r.workflow.source.is_some(),
            Some(("has", "notes")) => !t.description.is_empty(),
            Some(("has", "tag")) => !t.categories.is_empty(),
            Some(("is", "overdue")) => !r.finished() && m.context[i].dates.due().is_some_and(|v| v.date() < today),
            Some(("is", "repeating")) => {
                r.workflow.repeat_days > 0 || t.repeat_rule.is_some() || !t.exceptions.is_empty()
            }
            Some(("is", "flagged")) => m.context[i].flag_from.is_some(),
            Some(("is", "available")) => m.context[i].available,
            Some(("is", "first")) => m.context[i].first_available,
            Some(("is", "blocked")) => !r.finished() && m.context[i].blocker.is_some(),
            Some(("is", "project")) => r.workflow.project,
            Some(("is", "paused")) => r.workflow.paused,
            Some(("is", "open")) => !r.finished(),
            Some(("is", "done" | "completed")) => t.done,
            Some(("is", "cancelled")) => t.cancelled,
            _ => hay
                .get_or_init(|| {
                    format!("{} {} {} {}", t.summary, t.description, t.categories.join(" "), list()).to_lowercase()
                })
                .contains(word),
        };
        found != exclude
    })
}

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

#[test]
fn quoted_tags_and_relative_dates() {
    let value = r#"Anne's "phase 1" \ work"#;
    let input = format!("{} -is:done \"annual report\"", term("tag", value));
    assert_eq!(
        terms(&input),
        [format!("tag:{value}"), "-is:done".into(), "annual report".into()]
    );
    let today = jiff::civil::date(2027, 1, 31);
    let later = today + 1.day();
    for q in [
        "tomorrow",
        "future",
        "week",
        ">2027-01-31",
        "<=2027-02-01",
        "2027-02-01",
    ] {
        assert!(date_matches(Some(later), q, today), "{q}");
    }
    for q in ["today", "past", "overdue", "<2027-02-01", ">=2027-02-02", "none"] {
        assert!(!date_matches(Some(later), q, today), "{q}");
    }
    assert!(date_matches(None, "none", today));
}

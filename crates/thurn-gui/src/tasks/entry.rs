// Outline entry is a temporary non-task row. A whole paste, including any
// sibling order changes, is committed under one writer lock with one Undo.
use super::*;

pub(super) struct Draft {
    anchor: usize,
    child: bool,
    text: gtk::TextView,
}
impl Draft {
    pub fn focus(&self) {
        self.text.grab_focus();
    }
}

impl Model {
    fn insert_actions(&self, anchor: usize, child: bool, input: &str) -> Result<Vec<TaskAction>> {
        let titles: Vec<_> = input.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
        ensure!(!titles.is_empty(), "Enter a task title.");
        let r = &self.items[anchor];
        let list = &self.lists[self.index(r.task.calendar)];
        let caps = list.task_capabilities().context("Task list unavailable")?;
        ensure!(list.can_create_task(), "This list is read only.");
        let parent = if child {
            Some(anchor)
        } else {
            self.context[anchor].parent
        };
        ensure!(parent.is_none() || caps.hierarchy, "This list cannot accept subtasks.");
        let siblings = self.siblings(anchor, parent);
        let pos = if child {
            siblings.len()
        } else {
            siblings.iter().position(|&i| i == anchor).context("Task moved")? + 1
        };
        let google = list.details.service == cal::Service::GoogleTasks;
        let mut actions = vec![];
        let count = titles.len() as i64;
        let mut first = None;
        if caps.order && !google {
            // Use the gap when possible. Only assign positions to unordered
            // siblings up to the insertion, leaving the rest untouched.
            let order = |i: usize| self.items[i].task.order;
            let before = pos.checked_sub(1).map_or(Some(0), |n| order(siblings[n]));
            let after = siblings.get(pos).and_then(|&i| order(i)).unwrap_or(i64::MAX);
            if let Some(n) = before.filter(|n| n.checked_add(count).is_some_and(|last| last < after)) {
                first = Some(n + 1);
            } else {
                first = Some((pos as i64 + 1) * 1024);
                for (n, &i) in siblings.iter().enumerate() {
                    let row = &self.items[i];
                    if n >= pos && row.task.order.is_none() {
                        break;
                    }
                    let value = (n as i64 + 1 + if n >= pos { count } else { 0 }) * 1024;
                    if row.task.order != Some(value) {
                        row.task.check_edit(list)?;
                        actions.push(TaskAction::Edit(
                            Box::new(row.clone()),
                            TaskEdit {
                                order: Some(value),
                                ..Default::default()
                            },
                            row.workflow.clone(),
                        ));
                    }
                }
            }
        }
        for (n, title) in titles.into_iter().enumerate() {
            let edit = TaskEdit {
                title: Some(title.into()),
                parent: parent.map(|j| Some(self.items[j].task.binding.clone())),
                order: if google {
                    Some(pos as i64)
                } else {
                    first.map(|f| f + n as i64)
                },
                ..Default::default()
            };
            actions.push(TaskAction::Create(list.task_list_id(), edit, cal::Workflow::default()));
        }
        // The Google API inserts immediately after a given predecessor.
        if google {
            actions.reverse();
        }
        Ok(actions)
    }
}

impl TaskWindow {
    pub(super) fn paste_rows(self: &Rc<Self>) {
        if !self.ready() {
            return;
        }
        let Some(i) = self.single() else { return };
        let model = self.model();
        let weak = Rc::downgrade(self);
        self.list
            .clipboard()
            .read_text_async(gtk::gio::Cancellable::NONE, move |result| {
                let Some(w) = weak.upgrade() else { return };
                if !Rc::ptr_eq(&w.model(), &model) || w.selected() != [i] {
                    return w.say("Selection changed. Paste again.");
                }
                match result {
                    Ok(Some(s)) if !s.trim().is_empty() => w.add_row(false, Some(&s)),
                    _ => w.say("Copy one or more task titles first."),
                }
            });
    }

    pub(super) fn add_row(self: &Rc<Self>, child: bool, paste: Option<&str>) {
        if !self.ready() {
            return;
        }
        let Some(i) = self.single() else { return };
        let m = self.model();
        let r = &m.items[i];
        let list = &m.lists[m.index(r.task.calendar)];
        let Some(caps) = list.task_capabilities() else { return };
        if !list.can_create_task() {
            return self.say("This list is read only.");
        }
        if m.context[i].unresolved {
            return self.say("Resolve the missing parent before adding tasks here.");
        }
        if let Err(e) = r.task.check_edit(list) {
            return self.say(&e.to_string());
        }
        let at_project_root = self.prefs.borrow().view == format!("project:{}", r.id());
        if child && !caps.hierarchy {
            return self.say("This list cannot accept subtasks.");
        }
        if !self.manual()
            || (!child && at_project_root)
            || (!child
                && m.context[i].parent.is_none()
                && matches!(self.prefs.borrow().view.as_str(), "Projects" | "Review"))
            || (!child && self.prefs.borrow().view.starts_with("folder:") && r.workflow.project)
        {
            self.jump(list.task_list_id().id.to_string(), &r.id());
            self.sort.set_selected(0);
        }
        if child && self.prefs.borrow_mut().collapsed.remove(&r.id()) {
            self.draw();
        }
        let visible = self.visible.borrow();
        let Some(start) = visible.iter().position(|v| *v == Some(i)) else {
            return;
        };
        let index = visible
            .iter()
            .enumerate()
            .skip(start + 1)
            .find(|(_, v)| v.is_none_or(|j| j >= m.context[i].end))
            .map_or(visible.len(), |(n, _)| n);
        drop(visible);
        let row = gtk::ListBoxRow::builder()
            .selectable(false)
            .activatable(false)
            .focusable(false)
            .build();
        let body = column();
        pad(&body, 6);
        let base = m
            .project(&self.prefs.borrow().view)
            .map_or(0, |j| m.items[j].task.depth);
        body.set_margin_start(12 + 16 * (r.task.depth.saturating_sub(base) + usize::from(child)).min(12) as i32);
        let prompt = if child { "Subtask of" } else { "Below" };
        let heading = label(&format!("{prompt} {} · {}", r.task.summary, list.display_label()));
        heading.add_css_class("caption");
        body.append(&heading);
        let bar = line();
        let text = gtk::TextView::builder()
            .hexpand(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(5)
            .bottom_margin(5)
            .left_margin(6)
            .right_margin(6)
            .build();
        text.update_property(&[gtk::accessible::Property::Label("New task titles, one per line")]);
        if let Some(s) = paste {
            text.buffer().set_text(s.trim());
        }
        let area = gtk::ScrolledWindow::builder()
            .child(&text)
            .propagate_natural_height(true)
            .min_content_height(32)
            .max_content_height(134)
            .hexpand(true)
            .build();
        bar.append(&area);
        let save = button("Add", "Save and finish (Ctrl+S)");
        save.add_css_class("suggested-action");
        let update = save.downgrade();
        let count = move |b: &gtk::TextBuffer| {
            let n = b
                .text(&b.start_iter(), &b.end_iter(), false)
                .lines()
                .filter(|s| !s.trim().is_empty())
                .count();
            if let Some(save) = update.upgrade() {
                save.set_sensitive(n > 0);
                if n > 1 {
                    save.set_label(&format!("Add {n} tasks"));
                } else {
                    save.set_label("Add");
                }
            }
        };
        count(&text.buffer());
        text.buffer().connect_changed(count);
        self.click(&save, |w| w.save_row(false));
        bar.append(&save);
        let cancel = widgets::icon("window-close-symbolic", "Cancel (Esc)");
        self.click(&cancel, |w| w.cancel());
        bar.append(&cancel);
        body.append(&bar);
        row.set_child(Some(&body));
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(w) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            match key {
                gdk::Key::Escape => w.cancel(),
                gdk::Key::Return | gdk::Key::KP_Enter if !mods.contains(gdk::ModifierType::SHIFT_MASK) => {
                    w.save_row(!mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::META_MASK))
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        text.add_controller(keys);
        self.inline_edit.set(true);
        self.dirty.set(true);
        self.form.set_sensitive(false);
        self.save.set_sensitive(false);
        self.visible.borrow_mut().insert(index, None);
        self.positions.rows.borrow_mut().insert(index, None);
        self.list.insert(&row, index as i32);
        self.entry.replace(Some(Draft {
            anchor: i,
            child,
            text: text.clone(),
        }));
        text.grab_focus();
        self.say(if caps.order {
            "One task per line · Enter adds another · Ctrl+S finishes · Esc cancels"
        } else {
            "This list controls task order · Enter adds another · Ctrl+S finishes"
        });
    }

    pub(super) fn save_row(self: &Rc<Self>, another: bool) {
        if self.busy.get() {
            return;
        }
        let entry = self.entry.borrow();
        let Some(draft) = entry.as_ref() else { return };
        let b = draft.text.buffer();
        let text = b.text(&b.start_iter(), &b.end_iter(), false);
        let m = self.model();
        if text.trim().is_empty() {
            drop(entry);
            return self.cancel();
        }
        match m.insert_actions(draft.anchor, draft.child, &text) {
            Ok(actions) => self.save_at(actions, another, None, Some(m.items[draft.anchor].clone()), |_| {}),
            Err(e) => self.say(&e.to_string()),
        }
    }
    pub(super) fn finish_row(self: &Rc<Self>, id: &str, another: bool) {
        self.redraw(&[id.to_owned()]);
        if !self.selected_ids().iter().any(|key| key == id) {
            let m = self.model();
            if let Some(r) = m.items.iter().find(|r| r.id() == id) {
                self.jump(r.task.binding.list.id.to_string(), id);
            }
        }
        self.focus_selection();
        if another && self.selected_ids().iter().any(|key| key == id) {
            self.add_row(false, None);
        }
    }
}

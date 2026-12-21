// Both the outline shortcuts and the inspector stage changes in the same
// editor. Escape abandons the picker. Apply preserves unrelated assignments.
use super::*;
use std::collections::BTreeMap;

#[derive(Clone)]
pub(super) enum Destination {
    Existing(Option<cal::TaskBinding>),
    Create(String),
}
pub(super) type Edits = BTreeMap<String, bool>;

pub(super) fn apply(tags: &mut Vec<String>, edits: &Edits) {
    for (tag, add) in edits {
        let same = |s: &String| s.to_lowercase() == tag.to_lowercase();
        if *add {
            if !tags.iter().any(same) {
                tags.push(tag.clone())
            }
        } else {
            tags.retain(|s| !same(s));
        }
    }
}

#[derive(Clone)]
enum Choice {
    Project(Destination),
    Tag(String),
}
impl TaskWindow {
    pub(super) fn quick_pick(self: &Rc<Self>, project: bool) {
        if !self.ready() || !self.check_field(&self.selected(), if project { "Project" } else { "Tags" }) {
            return;
        }
        let Some(row) = self.list.selected_rows().first().cloned() else {
            return;
        };
        self.picker(row.upcast_ref(), project, true);
    }
    pub(super) fn picker(self: &Rc<Self>, anchor: &gtk::Widget, project: bool, immediate: bool) {
        let m = self.model();
        if self.positions.picking.get() || self.busy.get() {
            return;
        }
        let form = self.editing.borrow();
        let Some(f) = form.as_ref() else { return };
        let Some((list, values)) = f.assignment_data(project) else {
            return self.say(if project {
                "Choose one writable list that supports subtasks."
            } else {
                "Choose a writable list with tag support."
            });
        };
        let mut options = vec![];
        if project {
            options.push((
                "No project · move to top level".to_string(),
                Choice::Project(Destination::Existing(None)),
            ));
            for (i, r) in m.items.iter().enumerate() {
                if r.task.calendar == list.id
                    && r.workflow.project
                    && !r.finished()
                    && !m.context[i].unresolved
                    && !f.contains_branch(&m, i)
                {
                    options.push((
                        m.path(i),
                        Choice::Project(Destination::Existing(Some(r.task.binding.clone()))),
                    ));
                }
            }
        } else {
            let p = self.prefs.borrow();
            for id in p.organize.ordered() {
                let t = &p.organize.tags[&id];
                if !t.dropped {
                    options.push((p.organize.path(&id), Choice::Tag(t.name.clone())));
                }
            }
            for name in values.iter().flatten() {
                if !options
                    .iter()
                    .any(|(_, o)| matches!(o,Choice::Tag(n) if n.to_lowercase()==name.to_lowercase()))
                {
                    options.push((name.clone(), Choice::Tag(name.clone())));
                }
            }
        }
        let can_create = !project || list.can_create_task();
        let dest = m.labels[m.index(list.id)].clone();
        drop(form);
        let pop = gtk::Popover::new();
        let body = column();
        if values.len() > 1 {
            body.append(&label(&format!("{} tasks selected", values.len())));
        }
        let entry = gtk::Entry::builder()
            .placeholder_text(if project {
                "Find or create a project"
            } else {
                "Find or create a tag"
            })
            .build();
        body.append(&entry);
        let results = gtk::ListBox::new();
        let sc = scrolled(&results);
        sc.set_min_content_width(320);
        sc.set_min_content_height(210);
        body.append(&sc);
        let changes = Rc::new(RefCell::new(Edits::new()));
        let added = Rc::new(RefCell::new(Vec::<String>::new()));
        let choices = Rc::new(RefCell::new(Vec::<(String, Choice, bool, bool)>::new()));
        let refresh = {
            let choices = choices.clone();
            let changes = changes.clone();
            let added = added.clone();
            let results = results.clone();
            move |e: &gtk::Entry| {
                let text = e.text();
                let name = text.trim();
                let q = name.to_lowercase();
                results.remove_all();
                let mut rows = choices.borrow_mut();
                rows.clear();
                let mut exact = false;
                for (title, choice) in options
                    .iter()
                    .cloned()
                    .chain(added.borrow().iter().map(|s| (s.clone(), Choice::Tag(s.clone()))))
                {
                    if !title.to_lowercase().contains(&q) {
                        continue;
                    }
                    let mut prefix = "";
                    if let Choice::Tag(tag) = &choice {
                        exact |= tag.to_lowercase() == q;
                        let n = values
                            .iter()
                            .filter(|v| v.iter().any(|s| s.to_lowercase() == tag.to_lowercase()))
                            .count();
                        prefix = match changes.borrow().get(tag) {
                            Some(true) => "✓  ",
                            Some(false) => "□  ",
                            None if n == values.len() => "✓  ",
                            None if n > 0 => "−  ",
                            None => "□  ",
                        };
                    } else {
                        exact |= title.rsplit(" › ").next().is_some_and(|s| s.to_lowercase() == q);
                    }
                    let l = label(&format!("{prefix}{title}"));
                    pad(&l, 6);
                    l.set_tooltip_text(Some(&title));
                    results.append(&l);
                    rows.push((title, choice, prefix.starts_with('✓'), false));
                }
                if can_create && !q.is_empty() && !exact && (project || !q.contains(',')) {
                    let (title, value) = if project {
                        (
                            format!("Create “{name}” in {dest}"),
                            Choice::Project(Destination::Create(name.into())),
                        )
                    } else {
                        (format!("Create “{name}”"), Choice::Tag(name.into()))
                    };
                    let l = label(&title);
                    l.set_tooltip_text(Some(&title));
                    pad(&l, 6);
                    results.append(&l);
                    rows.push((title, value, false, true));
                }
                results.select_row(results.row_at_index(0).as_ref());
            }
        };
        refresh(&entry);
        entry.connect_changed(refresh);
        let list = results.downgrade();
        entry.connect_activate(move |_| {
            if let Some(l) = list.upgrade()
                && let Some(row) = l.selected_row()
            {
                l.emit_by_name::<()>("row-activated", &[&row]);
            }
        });
        let keys = gtk::EventControllerKey::new();
        let list = results.downgrade();
        keys.connect_key_pressed(move |_, k, _, _| {
            if let Some(l) = list.upgrade()
                && matches!(k, gdk::Key::Down | gdk::Key::Up)
            {
                let n = l.selected_row().map_or(0, |r| r.index());
                if let Some(row) = l.row_at_index(n + if k == gdk::Key::Down { 1 } else { -1 }) {
                    l.select_row(Some(&row));
                    if let Some(a) = l.adjustment()
                        && let Some(r) = row.compute_bounds(&l)
                    {
                        a.clamp_page(r.y() as f64, (r.y() + r.height()) as f64);
                    }
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        entry.add_controller(keys);
        let apply = button("Apply Tags", "Keep other tags unchanged (Ctrl+Return)");
        if !project {
            let popup = pop.downgrade();
            let edits = changes.clone();
            self.click(&apply, move |w| {
                if let Some(p) = popup.upgrade() {
                    p.set_visible(false);
                    if p.parent().is_some() {
                        p.unparent();
                    }
                }
                if edits.borrow().is_empty() {
                    return;
                }
                if let Some(f) = w.editing.borrow_mut().as_mut() {
                    f.apply_tags(&edits.borrow());
                }
                w.dirty.set(true);
                if immediate {
                    w.focus_selection();
                    w.save_form(false)
                }
            });
            body.append(&apply);
        }
        let weak = Rc::downgrade(self);
        let popup = pop.downgrade();
        let input = entry.downgrade();
        results.connect_row_activated(move |_, row| {
            let Some(w) = weak.upgrade() else { return };
            let Some((title, choice, active, created)) = choices.borrow().get(row.index() as usize).cloned() else {
                return;
            };
            match choice {
                Choice::Project(dest) => {
                    if let Some(p) = popup.upgrade() {
                        p.set_visible(false);
                        if p.parent().is_some() {
                            p.unparent();
                        }
                    }
                    if let Some(f) = w.editing.borrow_mut().as_mut() {
                        f.assign(dest, &title);
                    }
                    w.dirty.set(true);
                    if immediate {
                        w.focus_selection();
                        w.save_form(false)
                    }
                }
                Choice::Tag(name) => {
                    if created {
                        added.borrow_mut().push(name.clone());
                    }
                    changes.borrow_mut().insert(name, !active);
                    if let Some(e) = input.upgrade() {
                        e.set_text("");
                        e.emit_by_name::<()>("changed", &[]);
                        e.grab_focus();
                    }
                }
            }
        });
        pop.set_child(Some(&body));
        let (at, rect) = crate::calendar::anchor(anchor, gdk::Rectangle::new(0, 0, anchor.width(), anchor.height()));
        dialogs::attach_popover(&pop, &at, Some(&rect));
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let popup = pop.downgrade();
        keys.connect_key_pressed(move |_, key, _, mods| {
            if !project
                && matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
                && mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::META_MASK)
            {
                apply.emit_clicked();
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Escape {
                if let Some(p) = popup.upgrade() {
                    p.popdown();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        pop.add_controller(keys);
        self.track_picker(&pop);
        pop.popup();
        entry.grab_focus();
    }
    pub(super) fn track_picker(self: &Rc<Self>, pop: &gtk::Popover) {
        self.positions.picking.set(true);
        let weak = Rc::downgrade(self);
        pop.connect_hide(move |_| {
            if let Some(w) = weak.upgrade() {
                w.positions.picking.set(false);
            }
        });
    }
}

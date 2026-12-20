use super::*;

fn edit(r: &TaskItem, e: TaskEdit) -> TaskAction {
    TaskAction::Edit(Box::new(r.clone()), e, r.workflow.clone())
}

impl TaskWindow {
    pub(super) fn ready(&self) -> bool {
        if self.busy.get() {
            self.say("Saving tasks…");
            false
        } else if self.dirty.get() {
            self.say("Save or cancel the current edit first.");
            self.show_details();
            false
        } else {
            true
        }
    }
    pub(super) fn submit(self: &Rc<Self>, actions: Vec<TaskAction>, another: bool) {
        if actions.is_empty() {
            self.say("No changes to save.");
            return;
        }
        let Some(g) = self.gui.upgrade() else { return };
        if self.busy.replace(true) {
            return;
        }
        self.form.set_sensitive(false);
        self.list.set_sensitive(false);
        let paths = g.paths.clone();
        let cfg = g.cfg();
        let weak = Rc::downgrade(self);
        self.say("Saving…");
        crate::jobs::run(
            "task-save",
            move || cal::save_tasks(&paths, &cfg, &actions).map_err(|e| format!("{e:#}")),
            move |result| {
                let Some(w) = weak.upgrade() else { return };
                w.busy.set(false);
                w.form.set_sensitive(true);
                w.list.set_sensitive(true);
                match result {
                    Ok(receipt) => {
                        w.inline_edit.set(false);
                        w.dirty.set(false);
                        if receipt.is_empty() {
                            w.reload();
                            w.say("No changes to save.");
                            return;
                        }
                        let created = receipt.selected.clone();
                        let remote = !receipt.operations.is_empty();
                        for (a, _) in &receipt.operations {
                            g.calendar_sync.request_for(a.clone());
                        }
                        let mut history = w.undo.borrow_mut();
                        history.push(receipt);
                        if history.len() > 50 {
                            history.remove(0);
                        }
                        drop(history);
                        w.updated(&g);
                        if let Some(id) = created {
                            if another {
                                let m = w.model();
                                if let Some(i) = m.items.iter().position(|r| r.id() == id) {
                                    let parent = m.context[i].parent.map(|p| m.items[p].task.binding.clone());
                                    if w.prefs.borrow().view != "Inbox" {
                                        w.prefs.borrow_mut().view = m.items[i].task.binding.list.id.to_string();
                                    }
                                    w.navigation();
                                    w.draw();
                                    w.capture(false, parent, None);
                                    return;
                                }
                            }
                            w.reveal(&id);
                        }
                        if w.narrow.get() {
                            w.back();
                        }
                        w.say(if remote {
                            "Saved on this device · queued for sync"
                        } else {
                            "Saved"
                        });
                    }
                    Err(error) => {
                        if !w.inline_edit.get() {
                            w.draw();
                        }
                        w.say(&error);
                    }
                }
            },
        );
    }
    fn updated(self: &Rc<Self>, g: &Rc<Gui>) {
        if let Some(cal) = g.windows.calendar.borrow().clone() {
            cal.reload()
        }
        self.reload();
        g.refresh_reminders();
        crate::dispatch::wake();
    }
    pub(super) fn undo(self: &Rc<Self>) {
        if !self.ready() {
            return;
        }
        let Some(g) = self.gui.upgrade() else { return };
        let Some(receipt) = self.undo.borrow_mut().pop() else {
            self.say("No more changes here. Manage Lists shows recent synced changes.");
            return;
        };
        self.busy.set(true);
        self.form.set_sensitive(false);
        self.list.set_sensitive(false);
        self.say("Undoing change…");
        let weak = Rc::downgrade(self);
        let paths = g.paths.clone();
        let cfg = g.cfg();
        crate::jobs::run(
            "task-undo",
            move || {
                let result = receipt.undo(&paths, &cfg).map_err(|e| format!("{e:#}"));
                Ok((receipt, result))
            },
            move |r| {
                let Some(w) = weak.upgrade() else { return };
                w.busy.set(false);
                w.form.set_sensitive(true);
                w.list.set_sensitive(true);
                w.updated(&g);
                match r {
                    Ok((receipt, Ok(reversed))) => {
                        for (account, _) in &receipt.operations {
                            g.calendar_sync.request_for(account.clone());
                        }
                        // Coalesced drafts have just one confirmed server edit.
                        // Its reversal also covers earlier receipts for that ID.
                        if !reversed.is_empty() {
                            w.undo.borrow_mut().retain_mut(|older| {
                                older.operations.retain(|(_, id)| !reversed.contains(id));
                                !older.is_empty()
                            });
                            w.say("Change undone on this device · queued for sync");
                        } else {
                            w.say("Change undone");
                        }
                    }
                    Ok((receipt, Err(e))) => {
                        w.undo.borrow_mut().push(receipt);
                        w.say(&e);
                    }
                    Err(e) => w.say(&e),
                }
            },
        );
    }
    fn branch(&self, ids: &[usize]) -> Vec<usize> {
        let m = self.model();
        let mut out = Vec::new();
        for &i in ids {
            if out.last().is_none_or(|n| *n < i) {
                out.extend(i..m.context[i].end);
            }
        }
        out
    }
    pub(super) fn complete(self: &Rc<Self>, ids: &[usize], done: bool, tree: bool) {
        if !self.ready() {
            self.draw();
            return;
        }
        let m = self.model();
        let indices = if tree { self.branch(ids) } else { ids.to_vec() };
        let actions = indices
            .iter()
            .rev()
            .filter(|&&i| m.items[i].task.done != done && !m.items[i].task.cancelled)
            .map(|&i| TaskAction::Change(Box::new(m.items[i].clone()), TaskChange::SetDone(done)))
            .collect();
        self.submit(actions, false);
    }
    fn delete(self: &Rc<Self>, tree: bool) {
        if !self.ready() {
            return;
        }
        let ids = self.selected();
        if ids.is_empty() {
            return self.say("Select a task to delete.");
        }
        let m = self.model();
        let remove = if tree { self.branch(&ids) } else { ids };
        let set: HashSet<_> = remove.iter().copied().collect();
        let mut actions = Vec::new();
        if !tree {
            for (i, ctx) in m.context.iter().enumerate() {
                if !set.contains(&i) && ctx.parent.is_some_and(|p| set.contains(&p)) {
                    let mut parent = ctx.parent;
                    while let Some(p) = parent.filter(|p| set.contains(p)) {
                        parent = m.context[p].parent;
                    }
                    actions.push(edit(
                        &m.items[i],
                        TaskEdit {
                            parent: Some(parent.map(|p| m.items[p].task.binding.clone())),
                            ..Default::default()
                        },
                    ));
                }
            }
        }
        let detail = if tree {
            "All descendants will also be removed."
        } else {
            "Surviving children will move up to the nearest remaining parent."
        };
        actions.extend(
            remove
                .iter()
                .rev()
                .map(|&i| TaskAction::Change(Box::new(m.items[i].clone()), TaskChange::Delete)),
        );
        let weak = Rc::downgrade(self);
        dialogs::confirm(
            &self.window,
            &format!("Delete {} task(s)?", remove.len()),
            &format!("{detail} Some providers cannot undo deletion."),
            "Delete",
            move || {
                if let Some(w) = weak.upgrade()
                    && w.ready()
                {
                    w.submit(actions, false)
                }
            },
        );
    }
    pub(super) fn move_list(self: &Rc<Self>) {
        if !self.ready() {
            return;
        }
        let ids = self.selected();
        let m = self.model();
        let Some(&first) = ids.first() else { return };
        let c = &m.lists[m.index(m.items[first].task.calendar)];
        let targets: Vec<_> = m
            .lists
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                l.account == c.account && l.can_create_task() && l.details.service == c.details.service && l.id != c.id
            })
            .collect();
        if targets.is_empty() {
            return self.say("No other writable list on this account.");
        }
        let d = gtk::Window::builder()
            .title("Move to List")
            .modal(true)
            .transient_for(&self.window)
            .build();
        let body = dialogs::dialog_panel();
        d.set_child(Some(&body));
        dialogs::dismiss_on_escape(&d);
        let ok = button("Move", "Move selected branches");
        let cancel = gtk::Button::with_label("Cancel");
        let dd = choices(&targets.iter().map(|(i, _)| m.labels[*i].clone()).collect::<Vec<_>>());
        let lists: Vec<_> = targets.iter().map(|(_, c)| c.task_list_id()).collect();
        body.append(&label("Move selected tasks and their descendants to"));
        body.append(&dd);
        let buttons = line();
        buttons.set_halign(gtk::Align::End);
        buttons.append(&cancel);
        buttons.append(&ok);
        body.append(&buttons);
        let dlg = d.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(d) = dlg.upgrade() {
                d.close()
            }
        });
        let dlg = d.downgrade();
        let weak = Rc::downgrade(self);
        ok.connect_clicked(move |_| {
            if let Some(w) = weak.upgrade()
                && w.ready()
            {
                let mut end = 0;
                w.submit(
                    ids.iter()
                        .copied()
                        .filter_map(|i| {
                            if i < end {
                                return None;
                            }
                            end = m.context[i].end;
                            Some(TaskAction::Move(
                                Box::new(m.items[i].clone()),
                                lists[dd.selected() as usize],
                            ))
                        })
                        .collect(),
                    false,
                );
            }
            if let Some(d) = dlg.upgrade() {
                d.close();
            }
        });
        d.present();
    }
    fn adjust(self: &Rc<Self>, kind: &str) {
        if !self.ready() {
            return;
        }
        let m = self.model();
        let mut a = Vec::new();
        for i in self.selected() {
            let row = &m.items[i];
            let mut w = row.workflow.clone();
            let mut e = TaskEdit::default();
            let today = jiff::Zoned::now().date();
            match kind {
                "today" => {
                    if m.lists[m.index(row.task.calendar)]
                        .task_capabilities()
                        .is_some_and(|c| c.planned)
                    {
                        e.planned = Some(Some(today))
                    } else {
                        w.planned = Some(today.to_string())
                    }
                }
                "review" if w.project => {
                    if w.review_days == 0 {
                        w.review_days = 7;
                    }
                    let Ok(next) = today.checked_add(i64::from(w.review_days).days()) else {
                        return self.say("Review date is out of range.");
                    };
                    w.review = Some(next.to_string());
                }
                "review" => return self.say("Choose projects to review."),
                _ => w.inbox = false,
            }
            a.push(TaskAction::Edit(Box::new(row.clone()), e, w));
        }
        self.submit(a, false);
    }
    fn inline(self: &Rc<Self>) {
        let Some(i) = self.single() else { return };
        if !self.ready() {
            return;
        }
        let m = self.model();
        let Some(row) = self.list.selected_rows().first().cloned() else {
            return;
        };
        let entry = gtk::Entry::builder()
            .text(&m.items[i].task.summary)
            .hexpand(true)
            .build();
        let Some(title) = self.editing.borrow().as_ref().and_then(editor::Form::title) else {
            return;
        };
        if !title.is_editable() {
            return self.say("This task is read only.");
        }
        entry.bind_property("text", &title, "text").bidirectional().build();
        let weak = Rc::downgrade(self);
        entry.connect_activate(move |_| {
            if let Some(w) = weak.upgrade() {
                w.save_form(false)
            }
        });
        let weak = Rc::downgrade(self);
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(move |_, k, _, _| {
            if k == gdk::Key::Escape {
                if let Some(w) = weak.upgrade() {
                    w.cancel()
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        entry.add_controller(keys);
        self.inline_edit.set(true);
        self.dirty.set(true);
        row.set_child(Some(&entry));
        entry.grab_focus();
        entry.select_region(0, -1);
    }
    fn arrange(self: &Rc<Self>, kind: &str, target: Option<(usize, i32)>) {
        if !self.ready() {
            return;
        }
        if !self.manual() {
            return self.say("Choose a list or All Tasks with manual order and clear the search.");
        }
        let Some(i) = self.single() else { return };
        let m = self.model();
        let r = &m.items[i];
        if m.context[i].unresolved {
            return self.say("Choose a valid parent in Details before moving this task.");
        }
        let parent = m.context[i].parent;
        let mut siblings: Vec<_> = (0..m.items.len())
            .filter(|&k| m.context[k].parent == parent && m.items[k].task.calendar == r.task.calendar)
            .collect();
        let pos = siblings.iter().position(|&j| i == j).unwrap();
        let (destination, place) = match kind {
            "in" if pos > 0 => (Some(siblings[pos - 1]), None),
            "out" if parent.is_some() => (parent.and_then(|p| m.context[p].parent), None),
            "up" if pos > 0 => (parent, Some(pos - 1)),
            "down" if pos + 1 < siblings.len() => (parent, Some(pos + 1)),
            "drop" => {
                let Some((j, zone)) = target else { return };
                if m.context[j].unresolved
                    || m.items[j].task.calendar != r.task.calendar
                    || (i..m.context[i].end).contains(&j)
                {
                    return self.say("Choose a different branch in the same list.");
                }
                if zone == 0 {
                    (Some(j), None)
                } else {
                    let p = m.context[j].parent;
                    siblings = (0..m.items.len())
                        .filter(|&k| k != i && m.context[k].parent == p && m.items[k].task.calendar == r.task.calendar)
                        .collect();
                    (
                        p,
                        Some(siblings.iter().position(|&k| k == j).unwrap() + usize::from(zone > 0)),
                    )
                }
            }
            _ => return self.say("Cannot move farther in this direction."),
        };
        if let Some(p) = destination {
            self.prefs.borrow_mut().collapsed.remove(&m.items[p].id());
        }
        let new_parent = (destination != parent).then(|| destination.map(|p| m.items[p].task.binding.clone()));
        let Some(place) = place else {
            return self.submit(
                vec![edit(
                    r,
                    TaskEdit {
                        parent: new_parent,
                        ..Default::default()
                    },
                )],
                false,
            );
        };
        let c = &m.lists[m.index(r.task.calendar)];
        if c.details.service == cal::Service::GoogleTasks {
            return self.submit(
                vec![edit(
                    r,
                    TaskEdit {
                        parent: new_parent,
                        order: Some(place as i64),
                        ..Default::default()
                    },
                )],
                false,
            );
        }
        siblings.retain(|&k| k != i);
        siblings.insert(place, i);
        let mut changes = Vec::new();
        for (pos, j) in siblings.into_iter().enumerate() {
            let n = (pos as i64 + 1) * 1024;
            if j == i || m.items[j].task.order != Some(n) {
                changes.push(edit(
                    &m.items[j],
                    TaskEdit {
                        parent: if i == j { new_parent.clone() } else { None },
                        order: Some(n),
                        ..Default::default()
                    },
                ));
            }
        }
        self.submit(changes, false);
    }
    pub(super) fn drag(self: &Rc<Self>, row: &gtk::ListBoxRow, i: usize) {
        if !self.manual() {
            return;
        }
        let source = gtk::DragSource::builder().actions(gdk::DragAction::MOVE).build();
        let weak = Rc::downgrade(self);
        let src = row.downgrade();
        source.connect_prepare(move |_, _, _| {
            let w = weak.upgrade()?;
            let row = src.upgrade()?;
            if !w.ready() {
                return None;
            }
            w.list.unselect_all();
            w.list.select_row(Some(&row));
            Some(gdk::ContentProvider::for_value(&row.to_value()))
        });
        row.add_controller(source);
        let target = gtk::DropTarget::new(gtk::ListBoxRow::static_type(), gdk::DragAction::MOVE);
        let weak = Rc::downgrade(self);
        target.connect_drop(move |d, value, _, y| {
            let Some(w) = weak.upgrade() else {
                return false;
            };
            let Ok(src) = value.get::<gtk::ListBoxRow>() else {
                return false;
            };
            // A refresh can retire either end while the drag is in progress.
            if !src.is_selected()
                || src.parent().as_ref() != Some(w.list.upcast_ref())
                || d.widget().and_then(|r| r.parent()).as_ref() != Some(w.list.upcast_ref())
            {
                return false;
            }
            if w.selected().len() != 1 || !w.manual() || w.busy.get() || w.dirty.get() {
                return false;
            }
            let h = d.widget().map_or(0., |r| r.height() as f64);
            w.arrange(
                "drop",
                Some((
                    i,
                    if y < h * 0.25 {
                        -1
                    } else if y > h * 0.75 {
                        1
                    } else {
                        0
                    },
                )),
            );
            w.busy.get()
        });
        row.set_tooltip_text(Some("Drop in the middle to nest, or near an edge to reorder"));
        row.add_controller(target);
    }
    pub(super) fn keys(self: &Rc<Self>) {
        use gdk::Key;
        let controller = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        controller.connect_key_pressed(move |_, k, _, state| {
            let Some(w) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let ctrl = state.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::META_MASK);
            let alt = state.contains(gdk::ModifierType::ALT_MASK);
            let editing = gtk::prelude::GtkWindowExt::focus(&w.window)
                .is_some_and(|x| x.is::<gtk::Text>() || x.is::<gtk::TextView>() || x.is::<gtk::Entry>());
            match k {
                Key::n if ctrl => w.capture(false, None, None),
                Key::s if ctrl => w.save_form(false),
                Key::f if ctrl => {
                    w.search.grab_focus();
                }
                Key::Escape if w.dirty.get() => w.cancel(),
                Key::Escape => w.back(),
                _ if editing => return glib::Propagation::Proceed,
                Key::z if ctrl => w.undo(),
                Key::Return | Key::KP_Enter if ctrl => {
                    let ids = w.selected();
                    if ids.is_empty() {
                        w.say("Select tasks to complete or reopen.");
                    } else {
                        let m = w.model();
                        let done = ids.iter().any(|&i| !m.items[i].finished());
                        w.complete(&ids, done, false);
                    }
                }
                Key::Right if alt => w.arrange("in", None),
                Key::Left if alt => w.arrange("out", None),
                Key::Up if alt => w.arrange("up", None),
                Key::Down if alt => w.arrange("down", None),
                Key::F2 => w.inline(),
                Key::Insert => w.subtask(),
                Key::Delete => w.delete(false),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.window.add_controller(controller);
    }
    pub(super) fn install_actions(self: &Rc<Self>, container: &gtk::Box, pop: &gtk::Popover) {
        for (name, action) in [
            ("Edit Title   F2", "title"),
            ("Indent   Alt+→", "in"),
            ("Outdent   Alt+←", "out"),
            ("Move Up   Alt+↑", "up"),
            ("Move Down   Alt+↓", "down"),
            ("Move to List…", "move"),
            ("Plan for Today", "today"),
            ("Mark Organized", "organize"),
            ("Mark Reviewed", "review"),
            ("Reveal in List", "show"),
            ("Complete Selected", "done"),
            ("Reopen Selected", "reopen"),
            ("Complete Subtree", "complete"),
            ("Delete and Promote Children…", "delete"),
            ("Delete Subtree…", "remove"),
        ] {
            let b = button(name, name);
            b.add_css_class("flat");
            container.append(&b);
            let popup = pop.downgrade();
            self.click(&b, move |w| {
                if let Some(p) = popup.upgrade() {
                    p.popdown();
                }
                match action {
                    "title" => w.inline(),
                    "move" => w.move_list(),
                    "delete" | "remove" => w.delete(action == "remove"),
                    "done" | "reopen" | "complete" => {
                        w.complete(&w.selected(), action != "reopen", action == "complete")
                    }
                    "today" | "review" | "organize" => w.adjust(action),
                    "show" => {
                        if let Some(i) = w.single() {
                            w.reveal(&w.model().items[i].id())
                        }
                    }
                    _ => w.arrange(action, None),
                }
            });
        }
    }
}

use super::*;

pub(super) struct Undo {
    receipt: cal::TaskReceipt,
    pub tag: Option<organize::TagUndo>,
    review: Option<String>,
    today: Vec<(String, bool)>,
}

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
            if let Some(d) = self.quick.borrow().as_ref() {
                d.present();
            } else if self.entry.borrow().is_none() {
                self.show_details();
            }
            false
        } else {
            true
        }
    }
    pub(super) fn submit(self: &Rc<Self>, actions: Vec<TaskAction>, another: bool) {
        self.save_batch(actions, another, None, |_| {});
    }
    pub(super) fn save_batch(
        self: &Rc<Self>,
        actions: Vec<TaskAction>,
        another: bool,
        project: Option<String>,
        after: impl FnOnce(&Rc<Self>) + 'static,
    ) {
        self.save_at(actions, another, project, None, after);
    }
    pub(super) fn save_at(
        self: &Rc<Self>,
        actions: Vec<TaskAction>,
        another: bool,
        project: Option<String>,
        destination: Option<TaskItem>,
        after: impl FnOnce(&Rc<Self>) + 'static,
    ) {
        if actions.is_empty() {
            self.say("No changes to save.");
            return;
        }
        let Some(g) = self.gui.upgrade() else { return };
        if self.busy.replace(true) {
            return;
        }
        let actions_folder = if matches!(actions.first(),Some(TaskAction::Create(_,_,flow)) if flow.project) {
            self.prefs.borrow().view.strip_prefix("folder:").map(str::to_owned)
        } else {
            None
        };
        let from_outline = gtk::prelude::GtkWindowExt::focus(&self.window).is_some_and(|f| f.is_ancestor(&self.list))
            || self.positions.picking.get();
        let review = self.reviewing.borrow().clone().filter(|id| {
            self.prefs.borrow().view == "Review"
                && actions.iter().any(|a| {
                    matches!(a, TaskAction::Edit(r, _, flow)
                if r.id() == *id && r.workflow.review != flow.review)
                })
        });
        let today: Vec<_> = if self.prefs.borrow().view == "Today" {
            actions
                .iter()
                .filter_map(|a| match a {
                    TaskAction::Change(row, TaskChange::SetDone(done)) => Some((row.id(), *done)),
                    _ => None,
                })
                .collect()
        } else {
            vec![]
        };
        // Acknowledge keyboard and bulk completions as soon as the write
        // starts. The busy guard keeps toggled signals from submitting again.
        for (id, done) in &today {
            if let Some(check) = self.positions.today_checks.borrow().get(id).and_then(|w| w.upgrade()) {
                check.set_active(*done);
            }
        }
        self.form.set_sensitive(false);
        self.list.set_sensitive(false);
        let paths = g.paths.clone();
        let cfg = g.cfg();
        let weak = Rc::downgrade(self);
        self.say("Saving…");
        crate::jobs::run(
            "task-save",
            move || {
                cal::save_task_batch(&paths, &cfg, &actions, project.as_deref(), destination.as_ref())
                    .map_err(|e| format!("{e:#}"))
            },
            move |result| {
                let Some(w) = weak.upgrade() else { return };
                w.busy.set(false);
                w.form.set_sensitive(true);
                w.list.set_sensitive(true);
                match result {
                    Ok(receipt) => {
                        let mail = w.mail_origin.borrow().is_some();
                        let add_row = w.entry.take().is_some();
                        w.end_capture();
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
                        let completing = !today.is_empty();
                        w.acknowledge(&today, false);
                        history.push(Undo {
                            receipt,
                            tag: None,
                            review,
                            today,
                        });
                        if history.len() > 50 {
                            history.remove(0);
                        }
                        drop(history);
                        after(&w);
                        if let (Some(id), Some(folder)) = (&created, actions_folder) {
                            w.prefs.borrow_mut().organize.filing.insert(id.clone(), folder);
                            w.persist();
                        }
                        w.updated(&g);
                        if from_outline
                            && created.is_none()
                            && let Some(r) = w.list.selected_rows().first()
                        {
                            r.grab_focus();
                        }
                        if mail {
                            g.set_status(
                                if remote {
                                    "Task saved · queued for sync"
                                } else {
                                    "Task saved"
                                },
                                false,
                            );
                            return;
                        }
                        if let Some(id) = created {
                            if add_row {
                                w.finish_row(&id, another);
                                return;
                            }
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
                        w.say(if completing && remote {
                            "Updated on this device · queued for sync · Undo available"
                        } else if completing {
                            "Updated · Undo available"
                        } else if remote {
                            "Saved on this device · queued for sync"
                        } else {
                            "Saved"
                        });
                    }
                    Err(error) => {
                        if !w.inline_edit.get() {
                            if w.dirty.get() && w.quick.borrow().is_none() {
                                w.show_details();
                            }
                            if !w.dirty.get() {
                                w.reload();
                                if from_outline {
                                    w.focus_selection();
                                }
                            }
                        }
                        w.say(&error);
                        if let Some(draft) = w.entry.borrow().as_ref() {
                            w.form.set_sensitive(false);
                            draft.focus();
                        }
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
        g.refresh_sidebar(crate::sidebar::Tab::Tasks);
        g.refresh_reminders();
        crate::dispatch::wake();
    }
    pub(super) fn undo(self: &Rc<Self>) {
        if !self.ready() {
            return;
        }
        let Some(g) = self.gui.upgrade() else { return };
        let Some(Undo {
            receipt,
            tag,
            review,
            today,
        }) = self.undo.borrow_mut().pop()
        else {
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
                let success = matches!(r, Ok((_, Ok(_))));
                if success {
                    if let Some(delta) = &tag {
                        w.restore_tag(delta);
                    }
                    if review.is_some() && w.prefs.borrow().view == "Review" {
                        w.reviewing.replace(review.clone());
                    }
                    w.acknowledge(&today, true);
                }
                w.updated(&g);
                if success && !today.is_empty() && w.prefs.borrow().view == "Today" {
                    w.redraw(&today.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>());
                    w.focus_selection();
                }
                match r {
                    Ok((receipt, Ok(reversed))) => {
                        for (account, _) in &receipt.operations {
                            g.calendar_sync.request_for(account.clone());
                        }
                        // Coalesced drafts have just one confirmed server edit.
                        // Its reversal also covers earlier receipts for that ID.
                        if !reversed.is_empty() {
                            w.undo.borrow_mut().retain_mut(|entry| {
                                let older = &mut entry.receipt;
                                older.operations.retain(|(_, id)| !reversed.contains(id));
                                !older.is_empty()
                            });
                            w.say("Change undone on this device · queued for sync");
                        } else {
                            w.say("Change undone");
                        }
                    }
                    Ok((receipt, Err(e))) => {
                        w.undo.borrow_mut().push(Undo {
                            receipt,
                            tag,
                            review,
                            today,
                        });
                        w.say(&e);
                    }
                    Err(e) => w.say(&e),
                }
            },
        );
    }
    fn acknowledge(&self, changes: &[(String, bool)], undo: bool) {
        if self.prefs.borrow().view == "Today" {
            let mut held = self.positions.acknowledged.borrow_mut();
            for (id, done) in changes {
                if *done != undo {
                    held.insert(id.clone());
                } else {
                    held.remove(id);
                }
            }
        }
    }

    fn complete_by_key(self: &Rc<Self>, ids: &[usize], done: bool) {
        if !self.ready() {
            return;
        }
        if done && self.prefs.borrow().view == "Today" {
            let m = self.model();
            let visible = self.visible.borrow();
            let next = visible
                .iter()
                .rposition(|v| v.is_some_and(|i| ids.contains(&i)))
                .and_then(|last| {
                    visible[last + 1..].iter().enumerate().find_map(|(n, v)| {
                        let task = &m.items[(*v)?].task;
                        (!task.done
                            && task
                                .check_change(&m.lists[m.index(task.calendar)], TaskChange::SetDone(true))
                                .is_ok())
                        .then_some((last + 1 + n) as i32)
                    })
                });
            drop(visible);
            self.save_batch(self.completion_actions(ids, true), false, None, move |w| {
                if let Some(row) = next.and_then(|n| w.list.row_at_index(n)) {
                    w.list.unselect_all();
                    w.list.select_row(Some(&row));
                }
            });
        } else {
            self.complete(ids, done, false)
        }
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
        let branch;
        let indices = if tree {
            branch = self.branch(ids);
            &branch[..]
        } else {
            ids
        };
        self.submit(self.completion_actions(indices, done), false);
    }
    fn completion_actions(&self, indices: &[usize], done: bool) -> Vec<TaskAction> {
        let m = self.model();
        indices
            .iter()
            .rev()
            .filter(|&&i| m.items[i].task.done != done && !m.items[i].task.cancelled)
            .map(|&i| TaskAction::Change(Box::new(m.items[i].clone()), TaskChange::SetDone(done)))
            .collect()
    }
    pub(super) fn delete(self: &Rc<Self>, tree: bool) {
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
    pub(super) fn toggle_flags(self: &Rc<Self>) {
        let m = self.model();
        let ids = self.selected();
        if self.check_field(&ids, "Flag") {
            self.adjust(if ids.iter().all(|&i| m.items[i].workflow.flagged) {
                "unflag"
            } else {
                "flag"
            });
        }
    }
    pub(super) fn check_field(&self, ids: &[usize], field: &str) -> bool {
        if ids.is_empty() {
            self.say("Select at least one task.");
            return false;
        }
        let m = self.model();
        for &i in ids {
            let t = &m.items[i].task;
            let index = m.index(t.calendar);
            let list = &m.lists[index];
            if let Err(err) = t.check_edit(list) {
                self.say(&format!("{field} · {} · {err}", m.labels[index]));
                return false;
            }
            if !list.task_capabilities().is_some_and(|cap| match field {
                "Tags" => cap.categories,
                "Project" => cap.hierarchy,
                _ => true,
            }) {
                self.say(&format!(
                    "{field} unavailable in {}. Select tasks from supported lists.",
                    m.labels[index]
                ));
                return false;
            }
        }
        true
    }
    pub(super) fn adjust(self: &Rc<Self>, kind: &str) {
        if kind == "today" {
            return self.schedule(jiff::Zoned::now().date(), false);
        }
        if kind == "review" {
            return self.mark_reviewed(&self.selected());
        }
        if !self.ready() {
            return;
        }
        let m = self.model();
        let mut a = Vec::new();
        for i in self.selected() {
            let row = &m.items[i];
            let mut w = row.workflow.clone();
            let e = TaskEdit::default();
            match kind {
                "inbox" => w.inbox = true,
                "flag" => w.flagged = true,
                "unflag" => w.flagged = false,
                _ => w.inbox = false,
            }
            if w != row.workflow {
                a.push(TaskAction::Edit(Box::new(row.clone()), e, w));
            }
        }
        self.submit(a, false);
    }
    pub(super) fn inline(self: &Rc<Self>) {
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
            self.show_details();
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
        let editor = line();
        pad(&editor, 4);
        editor.append(&entry);
        let apply = widgets::icon("object-select-symbolic", "Save title");
        let cancel = widgets::icon("window-close-symbolic", "Cancel");
        self.click(&apply, |w| w.save_form(false));
        self.click(&cancel, |w| w.cancel());
        editor.append(&apply);
        editor.append(&cancel);
        row.set_child(Some(&editor));
        entry.grab_focus();
        entry.select_region(0, -1);
    }
    pub(super) fn drag(self: &Rc<Self>, row: &gtk::ListBoxRow, i: usize) {
        let weak = Rc::downgrade(self);
        widgets::context(row, move |row, menu| {
            let Some(w) = weak.upgrade() else { return };
            if !w.ready() {
                return;
            }
            if !row.is_selected() {
                w.list.unselect_all();
                w.list.select_row(Some(row));
            }
            let ids = w.selected();
            let model = w.model();
            let item = &model.items[i];
            let single = ids.len() == 1;
            w.command(menu, "Show Details", |w| w.show_details());
            if single
                && let Some((_, j)) = model.block_reason(i)
                && j != i
            {
                w.command(menu, "Show Blocker", model.source_jump(j));
            }
            if single && let Some(tree) = item.task.categories.first() {
                let tag = tree.clone();
                let id = item.id();
                w.command(menu, &format!("Show in Tags · {tree}"), move |w| {
                    w.jump(format!("tag:{tag}"), &id)
                });
            }
            if single {
                w.command(menu, "Show in Projects", |w| w.show_project());
            }
            w.command(menu, "Assign Project…", |w| w.quick_pick(true));
            w.command(menu, "Assign Tags…", |w| w.quick_pick(false));
            if single && let Some(source) = item.workflow.source.clone() {
                w.command(menu, "Open Original Email", move |w| w.open_source(&source));
            }
            if single {
                w.command(menu, "Reveal in List", |w| {
                    if let Some(i) = w.single() {
                        w.reveal(&w.model().items[i].id())
                    }
                });
            }
            if ids.iter().any(|&j| {
                let t = &model.items[j].task;
                t.check_edit(&model.lists[model.index(t.calendar)]).is_err()
            }) {
                return;
            }
            if single {
                w.command(menu, "Edit Title", |w| w.inline());
                w.command(menu, "Add Below", |w| w.add_row(false, None));
                w.command(menu, "Paste as Tasks…", |w| w.paste_rows());
                if model.lists[model.index(item.task.calendar)]
                    .task_capabilities()
                    .is_some_and(|c| c.hierarchy)
                {
                    w.command(menu, "Add Subtask", |w| w.add_row(true, None));
                }
            }
            if ids.iter().all(|&j| !model.items[j].task.cancelled) {
                let done = ids.iter().any(|&j| !model.items[j].finished());
                w.command(menu, if done { "Complete" } else { "Reopen" }, move |w| {
                    w.complete(&w.selected(), done, false)
                });
            }
            let flagged = ids.iter().all(|&j| model.items[j].workflow.flagged);
            w.command(menu, if flagged { "Remove Flag" } else { "Flag" }, move |w| {
                w.adjust(if flagged { "unflag" } else { "flag" })
            });
            w.command(menu, "Set Plan…", |w| w.pick_dates(true));
            w.command(menu, "Set Deadline…", |w| w.pick_dates(false));
            w.command(menu, "Plan for Today", |w| w.adjust("today"));
            w.command(menu, "Move to List…", |w| w.move_list());
            if ids.iter().any(|&j| model.context[j].end > j + 1) {
                w.command(menu, "Delete and Promote Children…", |w| w.delete(false));
                w.command(menu, "Delete Subtree…", |w| w.delete(true));
            } else {
                w.command(menu, "Delete…", |w| w.delete(false));
            }
        });
        let source = gtk::DragSource::builder().actions(gdk::DragAction::MOVE).build();
        let weak = Rc::downgrade(self);
        let src = row.downgrade();
        source.connect_prepare(move |_, _, _| {
            let w = weak.upgrade()?;
            let row = src.upgrade()?;
            if !w.ready() {
                return None;
            }
            if !row.is_selected() {
                w.list.unselect_all();
                w.list.select_row(Some(&row));
            }
            Some(gdk::ContentProvider::for_value(&row.to_value()))
        });
        self.drag_feedback(&source);
        row.add_controller(source);
        self.drop_target(row, dragging::Target::Row(i));
    }
    pub(super) fn keys(self: &Rc<Self>) {
        use gdk::Key;
        // Handle row keys before GtkListBox can toggle selection or activate a
        // row. Keep the default key handling of buttons and text fields.
        let rows = gtk::EventControllerKey::new();
        rows.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        rows.connect_key_pressed(move |_, key, _, mods| {
            let Some(w) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let Some(focus) = gtk::prelude::GtkWindowExt::focus(&w.window).and_downcast::<gtk::ListBoxRow>() else {
                return glib::Propagation::Proceed;
            };
            if focus.parent().as_ref() != Some(w.list.upcast_ref()) || !focus.is_selectable() {
                return glib::Propagation::Proceed;
            }
            if key == Key::v && mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::META_MASK) {
                w.paste_rows();
                return glib::Propagation::Stop;
            }
            if matches!(key, Key::p | Key::t | Key::P | Key::d | Key::f)
                && !mods.intersects(
                    gdk::ModifierType::ALT_MASK | gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::META_MASK,
                )
            {
                if !focus.is_selected() {
                    w.list.unselect_all();
                    w.list.select_row(Some(&focus));
                }
                match key {
                    Key::d | Key::P => w.pick_dates(key == Key::P),
                    Key::f => w.toggle_flags(),
                    _ => w.quick_pick(key == Key::p),
                }
                return glib::Propagation::Stop;
            }
            let enter = matches!(key, Key::Return | Key::KP_Enter);
            let ctrl = mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::META_MASK);
            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
            if mods.contains(gdk::ModifierType::ALT_MASK) || !(enter || key == Key::space && !ctrl && !shift) {
                return glib::Propagation::Proceed;
            }

            if !focus.is_selected() {
                w.list.unselect_all();
                w.list.select_row(Some(&focus));
            }
            if enter && !ctrl {
                w.add_row(shift, None);
            } else {
                let ids = w.selected();
                let m = w.model();
                w.complete_by_key(&ids, ids.iter().any(|&j| !m.items[j].finished()));
            }
            glib::Propagation::Stop
        });
        self.list.add_controller(rows);
        let controller = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        controller.connect_key_pressed(move |_, k, _, state| {
            let Some(w) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if w.positions.picking.get() {
                return glib::Propagation::Proceed;
            }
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
                Key::Escape if w.cancel_drag() => (),
                Key::Escape if w.dirty.get() => w.cancel(),
                Key::Escape => w.go_back(),
                Key::Left if alt && !editing => w.arrange("out"),
                _ if editing => return glib::Propagation::Proceed,
                Key::z if ctrl => w.undo(),
                Key::Return | Key::KP_Enter if ctrl => {
                    let ids = w.selected();
                    if ids.is_empty() {
                        w.say("Select tasks to complete or reopen.");
                    } else {
                        let m = w.model();
                        let done = ids.iter().any(|&i| !m.items[i].finished());
                        w.complete_by_key(&ids, done);
                    }
                }
                Key::Right if alt => w.arrange("in"),

                Key::Up if alt => w.arrange("up"),
                Key::Down if alt => w.arrange("down"),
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
        let edit = column();
        let organize = column();
        container.append(&edit);
        container.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        container.append(&organize);
        for (section, name, action) in [
            (&edit, "Add Below   Enter", "below"),
            (&edit, "Add Subtask   Shift+Enter", "child"),
            (&edit, "Paste as Tasks…   Ctrl+V", "paste"),
            (&edit, "Edit Title   F2", "title"),
            (&edit, "Toggle Flag   F", "toggle-flag"),
            (&edit, "Assign Project…   P", "project"),
            (&edit, "Assign Tags…   T", "tags"),
            (&edit, "Plan for Today", "today"),
            (&edit, "Set Plan…   Shift+P", "set-plan"),
            (&edit, "Set Deadline…   D", "set-due"),
            (&edit, "Mark Organized", "organize"),
            (&edit, "Mark Reviewed", "review"),
            (&organize, "Show in Projects", "project-view"),
            (&organize, "Reveal in List", "show"),
            (&organize, "Indent   Alt+→", "in"),
            (&organize, "Outdent   Alt+←", "out"),
            (&organize, "Move Up   Alt+↑", "up"),
            (&organize, "Move Down   Alt+↓", "down"),
            (&organize, "Move to List…", "move"),
            (&organize, "Complete Selected", "done"),
            (&organize, "Reopen Selected", "reopen"),
            (&organize, "Complete Subtree", "complete"),
            (&organize, "Delete and Promote Children…", "delete"),
            (&organize, "Delete Subtree…", "remove"),
        ] {
            let b = button(name, name);
            b.add_css_class("flat");
            section.append(&b);
            let popup = pop.downgrade();
            self.click(&b, move |w| {
                if let Some(p) = popup.upgrade() {
                    p.popdown();
                }
                match action {
                    "title" => w.inline(),
                    "tags" | "project" => w.quick_pick(action == "project"),
                    "project-view" => w.show_project(),
                    "set-plan" | "set-due" => w.pick_dates(action == "set-plan"),
                    "below" | "child" => w.add_row(action == "child", None),
                    "paste" => w.paste_rows(),
                    "toggle-flag" => w.toggle_flags(),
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
                    _ => w.arrange(action),
                }
            });
        }
    }
}

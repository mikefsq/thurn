//! Save, undo, complete, delete and move. One worker at a time.
use super::*;

pub struct Undo {
    receipt: cal::TaskReceipt,
    pub tag: Option<organize::TagUndo>,
    review: Option<String>,
    today: Vec<(String, bool)>,
}

pub(super) fn move_target(from: &Calendar, to: &Calendar) -> bool {
    to.account == from.account && to.can_create_task() && to.details.service == from.details.service && to.id != from.id
}

impl TaskWindow {
    pub(super) fn ready(&self) -> bool {
        if self.busy.get() {
            self.say("Saving tasks…");
            return false;
        }
        if !self.dirty.get() { return true; }
        self.say("Save or cancel the current edit first.");
        let quick = self.quick.borrow().as_ref().map(|q| q.frame.clone());
        if let Some(frame) = quick {
            frame.present();
        } else if self.entry.borrow().is_none() {
            self.show_details();
        }
        false
    }

    /// Question above the window. `done` runs after `yes`.
    pub(super) fn confirm(&self, title: &str, detail: &str, yes: &str, done: impl FnOnce() + 'static) {
        if let Some(g) = self.gui.upgrade() { g.confirm_in(self.frame.borrow().as_ref(), title, detail, yes, done); }
    }

    pub(super) fn ask(self: &Rc<Self>, title: &str, caption: &str, initial: &str, ok: &str, done: impl Fn(&Rc<Self>, &str) + 'static) {
        let Some(g) = self.gui.upgrade() else { return };
        let weak = Rc::downgrade(self);
        g.ask_text(self.frame.borrow().as_ref(), title, caption, initial, ok, move |s| if let Some(w) = weak.upgrade() { done(&w, &s); });
    }

    pub(super) fn submit(self: &Rc<Self>, actions: Vec<TaskAction>, another: bool) { self.save_batch(actions, another, None, |_| {}); }

    pub(super) fn save_batch(self: &Rc<Self>, actions: Vec<TaskAction>, another: bool, project: Option<String>, after: impl FnOnce(&Rc<Self>) + 'static) {
        self.save_at(actions, another, project, None, after);
    }

    fn working(&self, on: bool) {
        self.busy.set(on);
        self.set_form_busy(on);
        self.set_busy(on);
    }

    pub(super) fn save_at(self: &Rc<Self>, actions: Vec<TaskAction>, another: bool, project: Option<String>, destination: Option<TaskItem>,
        after: impl FnOnce(&Rc<Self>) + 'static)
    {
        if actions.is_empty() { return self.say("No changes to save."); }
        let Some(g) = self.gui.upgrade() else { return };
        if self.busy.get() { return; }
        let folder = if matches!(actions.first(), Some(TaskAction::Create(_, _, flow)) if flow.project) {
            self.prefs.borrow().view.strip_prefix("folder:").map(str::to_owned)
        } else { None };
        let from_outline = self.outline_focused();
        // Remember the position among matches, not the absolute row. Filing can
        // also remove a parent that was shown only to give this task context.
        let position = self.window.global::<TaskEditor>().get_form().inbox_position;
        let filing = (position > 0 && matches!(actions.as_slice(), [TaskAction::Edit(row, _, flow)]
            if row.workflow.inbox && !flow.inbox)).then_some(position);
        let review = self.reviewing.borrow().clone().filter(|id| {
            self.prefs.borrow().view == "Review" && actions.iter().any(|a| {
                matches!(a, TaskAction::Edit(r, _, flow) if r.id() == *id && r.workflow.review != flow.review)
            })
        });
        let today: Vec<_> = if self.prefs.borrow().view == "Today" {
            actions.iter().filter_map(|a| match a {
                TaskAction::Change(row, TaskChange::SetDone(done)) => Some((row.id(), *done)),
                _ => None,
            }).collect()
        } else { vec![] };
        self.working(true);
        // Show the check mark as soon as the write starts.
        for (id, done) in &today { self.show_done(id, *done); }
        self.say("Saving…");
        let (paths, cfg, weak) = (g.paths.clone(), g.cfg(), Rc::downgrade(self));
        thurn_app::runtime::spawn(async move {
            let result = thurn_app::jobs::work("task-save", move || {
                cal::save_task_batch(&paths, &cfg, &actions, project.as_deref(), destination.as_ref()).map_err(|e| format!("{e:#}"))
            }).await.and_then(|r| r);
            let Some(w) = weak.upgrade() else { return };
            w.working(false);
            match result {
                Ok(receipt) => w.saved(receipt, another, folder, review, today, from_outline, filing, after),
                Err(error) => w.save_failed(&error, from_outline),
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn saved(self: &Rc<Self>, receipt: cal::TaskReceipt, another: bool, folder: Option<String>, review: Option<String>,
        today: Vec<(String, bool)>, from_outline: bool, filing: Option<i32>, after: impl FnOnce(&Rc<Self>))
    {
        let Some(g) = self.gui.upgrade() else { return };
        let mail = self.mail_origin.borrow().is_some();
        let add_row = self.entry.take().is_some();
        self.end_capture();
        self.inline_edit.set(false);
        self.dirty.set(false);
        if receipt.is_empty() {
            self.reload();
            return self.say("No changes to save.");
        }
        let created = receipt.selected.clone();
        let remote = !receipt.operations.is_empty();
        for (account, _) in &receipt.operations { g.calendar_sync.request_for(account.clone()); }
        let completing = !today.is_empty();
        self.acknowledge(&today, false);
        {
            let mut history = self.undo.borrow_mut();
            history.push(Undo { receipt, tag: None, review, today });
            if history.len() > 50 { history.remove(0); }
        }
        self.window.global::<TaskShell>().set_can_undo(true);
        after(self);
        if let (Some(id), Some(folder)) = (&created, folder) {
            self.prefs.borrow_mut().organize.filing.insert(id.clone(), folder);
            self.persist();
        }
        self.updated(&g);
        if let Some(position) = filing {
            let rows = self.inbox_rows();
            if let Some(row) = rows.get(position as usize - 1).or_else(|| rows.first()) {
                self.select_row(*row);
                if !self.narrow.get() { self.focus_selection(); }
            } else if self.narrow.get() {
                self.back();
            }
            return self.say(if remote { "Organized · queued for sync · Undo available" } else { "Organized · Undo available" });
        }
        if from_outline && created.is_none() { self.focus_selection(); }
        if mail {
            let inbox = created.as_ref().is_some_and(|id| self.model().items.iter().any(|r| r.id() == *id && r.workflow.inbox));
            let message = if inbox { "Added to task Inbox" } else { "Task saved" };
            return g.status(&format!("{message}{}", if remote { " · queued for sync" } else { "" }), false);
        }
        let saved = if remote { "Saved on this device · queued for sync" } else { "Saved" };
        if let Some(id) = created {
            if add_row {
                // The next inline entry may replace this message with its editing hints.
                self.say(saved);
                return self.finish_row(&id, another);
            }
            let m = self.model();
            self.reveal(&id);
            if another && let Some(i) = m.items.iter().position(|r| r.id() == id) {
                let parent = m.context[i].parent.map(|p| m.items[p].task.binding.clone());
                let origin = parent.is_none().then_some(capture::Origin::Inbox(Some(m.items[i].task.binding.list)));
                return self.capture(false, parent, origin);
            }
        }
        if self.narrow.get() { self.back(); }
        self.say(if completing && remote {
            "Updated on this device · queued for sync · Undo available"
        } else if completing {
            "Updated · Undo available"
        } else {
            saved
        });
    }

    fn save_failed(self: &Rc<Self>, error: &str, from_outline: bool) {
        if !self.inline_edit.get() {
            if self.dirty.get() {
                if self.quick.borrow().is_none() && self.entry.borrow().is_none() { self.show_details(); }
            } else {
                self.reload();
                if from_outline { self.focus_selection(); }
            }
        }
        self.say(error);
        if self.entry.borrow().is_some() { self.focus_entry(); }
    }

    fn updated(self: &Rc<Self>, g: &Gui) {
        g.tasks_changed();
        self.reload();
        g.refresh_reminders();
        thurn_app::runtime::wake();
    }

    pub(super) fn undo(self: &Rc<Self>) {
        if !self.ready() { return; }
        let Some(g) = self.gui.upgrade() else { return };
        let Some(Undo { receipt, tag, review, today }) = self.undo.borrow_mut().pop() else {
            return self.say("No more changes here. Manage Lists shows recent synced changes.");
        };
        self.working(true);
        self.say("Undoing change…");
        let (paths, cfg, weak) = (g.paths.clone(), g.cfg(), Rc::downgrade(self));
        thurn_app::runtime::spawn(async move {
            let done = thurn_app::jobs::work("task-undo", move || {
                let result = receipt.undo(&paths, &cfg).map_err(|e| format!("{e:#}"));
                (receipt, result)
            }).await;
            let Some(w) = weak.upgrade() else { return };
            w.working(false);
            let success = matches!(done, Ok((_, Ok(_))));
            if success {
                if let Some(delta) = &tag { w.restore_tag(delta); }
                if review.is_some() && w.prefs.borrow().view == "Review" { w.reviewing.replace(review.clone()); }
                w.acknowledge(&today, true);
            }
            w.updated(&g);
            if success && !today.is_empty() && w.prefs.borrow().view == "Today" {
                w.redraw(&today.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>());
                w.focus_selection();
            }
            match done {
                Ok((receipt, Ok(reversed))) => {
                    for (account, _) in &receipt.operations { g.calendar_sync.request_for(account.clone()); }
                    if reversed.is_empty() {
                        w.say("Change undone");
                    } else {
                        // Coalesced drafts have one confirmed server edit. Its reversal
                        // also covers earlier receipts for that ID.
                        w.undo.borrow_mut().retain_mut(|entry| {
                            entry.receipt.operations.retain(|(_, id)| !reversed.contains(id));
                            !entry.receipt.is_empty()
                        });
                        w.say("Change undone on this device · queued for sync");
                    }
                }
                Ok((receipt, Err(e))) => {
                    w.undo.borrow_mut().push(Undo { receipt, tag, review, today });
                    w.say(&e);
                }
                Err(e) => w.say(&e),
            }
            w.window.global::<TaskShell>().set_can_undo(!w.undo.borrow().is_empty());
        });
    }

    fn acknowledge(&self, changes: &[(String, bool)], undo: bool) {
        if self.prefs.borrow().view != "Today" { return; }
        let mut held = self.acknowledged.borrow_mut();
        for (id, done) in changes {
            if *done != undo { held.insert(id.clone()); } else { held.remove(id); }
        }
    }

    pub(super) fn completion_target(m: &Model, ids: &[usize]) -> Option<bool> {
        (!ids.is_empty()).then(|| ids.iter().any(|&i| !m.items[i].finished()))
    }

    pub(super) fn complete_by_key(self: &Rc<Self>) {
        if !self.ready() { return; }
        let selected = self.selected();
        let ids = selected.as_slice();
        let Some(done) = Self::completion_target(&self.model(), ids) else {
            return self.say("Select tasks to complete or reopen.");
        };
        if !done || self.prefs.borrow().view != "Today" { return self.complete(ids, done, false); }
        let m = self.model();
        let next = {
            let visible = self.visible.borrow();
            visible.iter().rposition(|v| v.is_some_and(|i| ids.contains(&i))).and_then(|last| {
                (last + 1..visible.len()).find(|&n| visible[n].is_some_and(|i| {
                    let task = &m.items[i].task;
                    !task.done && task.check_change(&m.lists[m.index(task.calendar)], TaskChange::SetDone(true)).is_ok()
                }))
            })
        };
        self.save_batch(m.completion_actions(ids, true), false, None, move |w| if let Some(n) = next { w.select_row(n); });
    }

    pub(super) fn complete(self: &Rc<Self>, ids: &[usize], done: bool, tree: bool) {
        if !self.ready() { return self.draw(); }
        let m = self.model();
        let actions = if tree { m.completion_actions(&m.branch(ids), done) } else { m.completion_actions(ids, done) };
        self.submit(actions, false);
    }

    pub(super) fn delete(self: &Rc<Self>, tree: bool) {
        if !self.ready() { return; }
        let ids = self.selected();
        if ids.is_empty() { return self.say("Select a task to delete."); }
        let m = self.model();
        let remove = if tree { m.branch(&ids) } else { ids };
        let set: HashSet<_> = remove.iter().copied().collect();
        let mut actions = Vec::new();
        if !tree {
            for (i, ctx) in m.context.iter().enumerate() {
                if set.contains(&i) || !ctx.parent.is_some_and(|p| set.contains(&p)) { continue; }
                let mut parent = ctx.parent;
                while let Some(p) = parent.filter(|p| set.contains(p)) { parent = m.context[p].parent; }
                let row = &m.items[i];
                let edit = TaskEdit { parent: Some(parent.map(|p| m.items[p].task.binding.clone())), ..Default::default() };
                actions.push(TaskAction::Edit(Box::new(row.clone()), edit, row.workflow.clone()));
            }
        }
        let detail = if tree { "All descendants will also be removed." } else { "Surviving children will move up to the nearest remaining parent." };
        actions.extend(remove.iter().rev().map(|&i| TaskAction::Change(Box::new(m.items[i].clone()), TaskChange::Delete)));
        let weak = Rc::downgrade(self);
        self.confirm(&format!("Delete {} task(s)?", remove.len()), &format!("{detail} Some providers cannot undo deletion."), "Delete",
            move || if let Some(w) = weak.upgrade() && w.ready() { w.submit(actions, false); });
    }

    pub(super) fn move_list(self: &Rc<Self>) {
        if !self.ready() { return; }
        let ids = self.selected();
        let m = self.model();
        let Some(&first) = ids.first() else { return };
        let c = &m.lists[m.index(m.items[first].task.calendar)];
        let (names, lists): (Vec<_>, Vec<_>) = m.lists.iter().enumerate()
            .filter(|(_, l)| move_target(c, l))
            .map(|(i, l)| (m.labels[i].clone(), l.task_list_id())).unzip();
        if names.is_empty() { return self.say("No other writable list on this account."); }
        self.choose_place("Move to List", "Move selected tasks and their descendants to", names, "Move selected branches", move |w, n| {
            if !w.ready() { return; }
            let Some(&list) = lists.get(n) else { return };
            let mut end = 0;
            let actions = ids.iter().filter_map(|&i| {
                if i < end { return None; }
                end = m.context[i].end;
                Some(TaskAction::Move(Box::new(m.items[i].clone()), list))
            }).collect();
            w.submit(actions, false);
        });
    }

    pub(super) fn toggle_flags(self: &Rc<Self>) {
        let m = self.model();
        let ids = self.selected();
        if self.check_field(&ids, "Flag") { self.adjust(if ids.iter().all(|&i| m.items[i].workflow.flagged) { "unflag" } else { "flag" }); }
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
                self.say(&format!("{field} unavailable in {}. Select tasks from supported lists.", m.labels[index]));
                return false;
            }
        }
        true
    }

    /// `kind` is today, review, inbox, organize, flag or unflag.
    pub(super) fn adjust(self: &Rc<Self>, kind: &str) {
        match kind {
            "today" if self.organizing() => return self.window.global::<TaskEditor>().invoke_quick_date("Planned".into(), 0),
            "today" => return self.schedule(jiff::Zoned::now().date(), false),
            "review" => return self.mark_reviewed(&self.selected()),
            _ => {}
        }
        if !self.ready() { return; }
        let m = self.model();
        let actions = self.selected().into_iter().filter_map(|i| {
            let row = &m.items[i];
            let mut w = row.workflow.clone();
            match kind {
                "inbox" => w.inbox = true,
                "flag" => w.flagged = true,
                "unflag" => w.flagged = false,
                _ => w.inbox = false,
            }
            (w != row.workflow).then(|| TaskAction::Edit(Box::new(row.clone()), TaskEdit::default(), w))
        }).collect();
        self.submit(actions, false);
    }
}

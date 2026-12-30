//! Save, undo, complete, delete and move. One worker at a time.
use super::*;

use thurn_app::tasks::persistence::{self, Batch, Saved};

pub(super) use thurn_app::tasks::moving::move_target;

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
        let batch = Batch::new(actions, project, destination, &self.prefs.borrow().view, self.reviewing.borrow().as_deref());
        let from_outline = self.outline_focused();
        // Remember the position among matches, not the absolute row. Filing can
        // also remove a parent that was shown only to give this task context.
        let position = self.window.global::<TaskEditor>().get_form().inbox_position;
        let filing = (position > 0 && batch.filing).then_some(position);
        self.working(true);
        // Show the check mark as soon as the write starts.
        for (id, done) in &batch.today { self.show_done(id, *done); }
        self.say("Saving…");
        let weak = Rc::downgrade(self);
        g.save_task_edit(batch, self.undo.clone(), move |result| {
            let Some(w) = weak.upgrade() else { return };
            w.working(false);
            match result {
                Ok(saved) => w.saved(saved, another, from_outline, filing, after),
                Err(error) => w.save_failed(&error, from_outline),
            }
        });
    }

    fn saved(self: &Rc<Self>, saved: Option<Saved>, another: bool, from_outline: bool, filing: Option<i32>, after: impl FnOnce(&Rc<Self>))
    {
        let Some(g) = self.gui.upgrade() else { return };
        let mail = self.mail_origin.borrow().is_some();
        let add_row = self.entry.take().is_some();
        self.end_capture();
        self.inline_edit.set(false);
        self.dirty.set(false);
        let Some(Saved {created, remote, today, folder}) = saved else {
            self.reload();
            return self.say("No changes to save.");
        };
        let completing = !today.is_empty();
        self.acknowledge(&today, false);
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
    }

    pub(super) fn undo(self: &Rc<Self>) {
        if !self.ready() { return; }
        let Some(g) = self.gui.upgrade() else { return };
        if self.undo.is_empty() {
            return self.say("No more changes here. Manage Lists shows recent synced changes.");
        }
        self.working(true);
        self.say("Undoing change…");
        let weak = Rc::downgrade(self);
        g.clone().undo_task_edit(self.undo.clone(), move |result| {
            let Some(w) = weak.upgrade() else { return };
            w.working(false);
            if let Ok(restored) = &result {
                if let Some(delta) = &restored.tag { w.restore_tag(delta); }
                if restored.review.is_some() && w.prefs.borrow().view == "Review" {
                    w.reviewing.replace(restored.review.clone());
                }
                w.acknowledge(&restored.today, true);
            }
            w.updated(&g);
            match result {
                Ok(restored) => {
                    if !restored.today.is_empty() && w.prefs.borrow().view == "Today" {
                        w.redraw(&restored.today.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>());
                        w.focus_selection();
                    }
                    w.say(if restored.remote { "Change undone on this device · queued for sync" } else { "Change undone" });
                }
                Err(e) => w.say(&e),
            }
            w.window.global::<TaskShell>().set_can_undo(!w.undo.is_empty());
        });
    }

    fn acknowledge(&self, changes: &[(String, bool)], undo: bool) {
        if self.prefs.borrow().view == "Today" {
            persistence::acknowledge(&mut self.acknowledged.borrow_mut(), changes, undo);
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
        let (count, actions) = self.model().delete_actions(ids, tree);
        let detail = if tree { "All descendants will also be removed." } else { "Surviving children will move up to the nearest remaining parent." };
        let weak = Rc::downgrade(self);
        self.confirm(&format!("Delete {} task(s)?", count), &format!("{detail} Some providers cannot undo deletion."), "Delete",
            move || if let Some(w) = weak.upgrade() && w.ready() { w.submit(actions, false); });
    }

    pub(super) fn move_list(self: &Rc<Self>) {
        if !self.ready() { return; }
        let ids = self.selected();
        let m = self.model();
        let (names, lists): (Vec<_>, Vec<_>) = m.move_targets(&ids).into_iter().unzip();
        if names.is_empty() { return self.say("No other writable list on this account."); }
        self.choose_place("Move to List", "Move selected tasks and their descendants to", names, "Move", "Move selected branches", move |w, n| {
            if !w.ready() { return; }
            let Some(&list) = lists.get(n) else { return };
            let actions = m.move_list_actions(&ids, list);
            w.submit(actions, false);
        });
    }

    pub(super) fn toggle_flags(self: &Rc<Self>) {
        let m = self.model();
        let ids = self.selected();
        if self.check_field(&ids, "Flag") { self.adjust(if ids.iter().all(|&i| m.items[i].workflow.flagged) { "unflag" } else { "flag" }); }
    }

    pub(super) fn check_field(&self, ids: &[usize], field: &str) -> bool {
        if let Err(err) = self.model().check_field(ids, field) {
            self.say(&err.to_string());
            return false;
        }
        true
    }

    /// `kind` is today, review, inbox, organize, flag or unflag.
    pub(super) fn adjust(self: &Rc<Self>, kind: &str) {
        match kind {
            "today" if self.organizing() => return self.window.global::<TaskEditor>().invoke_quick_date("Planned".into(), 0),
            "today" => return self.schedule(jiff::ZonedDateTime::now().date(), false),
            "review" => return self.mark_reviewed(&self.selected()),
            _ => {}
        }
        if !self.ready() { return; }
        let actions = self.model().adjust_actions(&self.selected(), kind);
        self.submit(actions, false);
    }
}

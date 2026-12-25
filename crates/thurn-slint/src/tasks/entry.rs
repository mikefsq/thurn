//! Entry row in the outline. A whole paste, with any change of sibling order,
//! is one write and one Undo.
use super::*;

pub(super) struct Draft { anchor: usize, child: bool }

impl TaskWindow {
    pub(super) fn connect_entry(self: &Rc<Self>) {
        let ui = self.window.global::<Outline>();
        let weak = Rc::downgrade(self);
        ui.on_edited(move |text| if let Some(w) = weak.upgrade() { w.set_form_title(&text) });
        ui.on_edit_save(self.on(|w| w.save_form(false)));
        ui.on_cancel(self.on(|w| w.cancel()));
        let weak = Rc::downgrade(self);
        ui.on_entry_edited(move |_| if let Some(w) = weak.upgrade() { w.count_entry() });
        let weak = Rc::downgrade(self);
        ui.on_entry_save(move |another| if let Some(w) = weak.upgrade() { w.save_row(another) });
    }

    fn count_entry(&self) {
        let ui = self.window.global::<Outline>();
        let n = ui.get_entry_text().lines().filter(|s| !s.trim().is_empty()).count();
        ui.set_entry_ok(n > 0);
        ui.set_entry_add(if n > 1 { slint::format!("Add {n} tasks") } else { "Add".into() });
    }

    pub(super) fn focus_entry(&self) {
        let ui = self.window.global::<Outline>();
        ui.set_entry_focus(ui.get_entry_focus() + 1);
    }

    pub(super) fn paste_rows(self: &Rc<Self>) {
        if !self.ready() || self.single().is_none() { return; }
        let text = crate::clipboard::text();
        match text.trim() {
            "" => self.say("Copy one or more task titles first."),
            text => self.add_row(false, Some(text)),
        }
    }

    pub(super) fn add_row(self: &Rc<Self>, child: bool, paste: Option<&str>) {
        if !self.ready() { return; }
        let Some(i) = self.single() else { return };
        let m = self.model();
        let r = &m.items[i];
        let list = &m.lists[m.index(r.task.calendar)];
        let Some(caps) = list.task_capabilities() else { return };
        if !list.can_create_task() { return self.say("This list is read only."); }
        if m.context[i].unresolved { return self.say("Resolve the missing parent before adding tasks here."); }
        if let Err(e) = r.task.check_edit(list) { return self.say(&e.to_string()); }
        if child && !caps.hierarchy { return self.say("This list cannot accept subtasks."); }
        let view = self.prefs.borrow().view.clone();
        // A sibling must be visible after Save.
        let hidden = !child && (view == format!("project:{}", r.id())
            || m.context[i].parent.is_none() && matches!(view.as_str(), "Projects" | "Review")
            || view.starts_with("folder:") && r.workflow.project);
        if !self.manual() || hidden {
            self.jump(list.task_list_id().id.to_string(), &r.id());
            self.set_sort(0);
            self.draw();
        }
        let opened = child && self.prefs.borrow_mut().collapsed.remove(&r.id());
        if opened { self.draw(); }
        let index = {
            let visible = self.visible.borrow();
            let Some(start) = visible.iter().position(|v| *v == Some(i)) else { return };
            visible.iter().enumerate().skip(start + 1).find(|(_, v)| v.is_none_or(|j| j >= m.context[i].end)).map_or(visible.len(), |(n, _)| n)
        };
        let base = m.project(&self.prefs.borrow().view).map_or(0, |j| m.items[j].task.depth);
        let ui = self.window.global::<Outline>();
        ui.set_entry_title(format!("{} {} · {}", if child { "Subtask of" } else { "Below" }, r.task.summary, list.display_label()).into());
        ui.set_entry_indent((r.task.depth.saturating_sub(base) + usize::from(child)).min(12) as i32);
        ui.set_entry_text(paste.map(str::trim).unwrap_or_default().into());
        self.count_entry();
        self.inline_edit.set(true);
        self.dirty.set(true);
        self.visible.borrow_mut().insert(index, None);
        self.shown.borrow_mut().insert(index, None);
        self.positions.rows.borrow_mut().insert(index, None);
        self.entry.replace(Some(Draft { anchor: i, child }));
        self.rows.insert(index, TaskRow { kind: RowKind::Entry, title: "New tasks".into(), ..Default::default() });
        // The selection keeps its tasks: the row goes below all of them.
        self.window.invoke_show_row(index as i32);
        self.focus_entry();
        let save = slint::Keys::from_parts(["Control", "S"]).unwrap();
        let hint = if caps.order {
            format!("One task per line · Enter adds another · {save} finishes · Esc cancels")
        } else {
            format!("This list controls task order · Enter adds another · {save} finishes")
        };
        self.say(&hint);
    }

    pub(super) fn save_row(self: &Rc<Self>, another: bool) {
        if self.busy.get() { return; }
        let Some((anchor, child)) = self.entry.borrow().as_ref().map(|d| (d.anchor, d.child)) else { return };
        let text = self.window.global::<Outline>().get_entry_text();
        if text.trim().is_empty() { return self.cancel(); }
        let m = self.model();
        match m.insert_actions(anchor, child, &text) {
            Ok(actions) => self.save_at(actions, another, None, Some(m.items[anchor].clone()), |_| {}),
            Err(e) => self.say(&e.to_string()),
        }
    }

    pub(super) fn finish_row(self: &Rc<Self>, id: &str, another: bool) {
        self.redraw(&[id.to_owned()]);
        let here = |w: &Self| w.selected_ids().iter().any(|key| key == id);
        if !here(self) {
            let m = self.model();
            if let Some(r) = m.items.iter().find(|r| r.id() == id) { self.jump(r.task.binding.list.id.to_string(), id); }
        }
        self.focus_selection();
        if another && here(self) { self.add_row(false, None); }
    }
}

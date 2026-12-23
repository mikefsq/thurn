//! Folders, tag definitions and personal order stay local. Only an explicit
//! assignment, rename or deletion changes the categories at a provider.
use super::*;
use crate::ui::tasks::{TagChangeWindow, TagList, TaskChoiceWindow, TaskPlanner};
use slint::{ComponentHandle, Model as _, ModelRc, VecModel};
use std::collections::{BTreeMap, HashMap};
pub use thurn_app::tasks::organize::*;

crate::screen!(crate::ui::tasks => TagChangeWindow, TaskChoiceWindow);

pub type Command = (String, Rc<dyn Fn(&Rc<TaskWindow>)>);

fn command(name: impl Into<String>, run: impl Fn(&Rc<TaskWindow>) + 'static) -> Command { (name.into(), Rc::new(run)) }

impl TaskWindow {
    pub(super) fn reorganize(self: &Rc<Self>, f: impl FnOnce(&mut Catalogue)) {
        if !self.ready() { return self.draw(); }
        f(&mut self.prefs.borrow_mut().organize);
        self.navigation();
        self.draw();
        self.persist();
    }

    pub(super) fn tag_rows(&self, shown: Vec<(usize, bool)>) -> Vec<planner::Row> {
        let m = self.model();
        let p = self.prefs.borrow();
        let cat = &p.organize;
        let mut groups = HashMap::<String, Vec<(usize, bool)>>::new();
        for (i, _) in shown.into_iter().filter(|s| s.1) {
            for name in &m.items[i].task.categories {
                let rows = groups.entry(name.to_lowercase()).or_default();
                if rows.last() != Some(&(i, true)) { rows.push((i, true)); }
            }
        }
        let mut rows = vec![];
        for id in cat.ordered() {
            if !cat.selected.is_empty() && !cat.selected.contains(&id) { continue; }
            let Some(mut group) = groups.remove(&cat.tags[&id].name.to_lowercase()) else { continue };
            if self.sort() == 0 { cat.sort(&id, &m, &mut group); }
            self.group_rows(&mut rows, &cat.path(&id), id, None, group.into_iter().map(|(i, h)| planner::Row::Task(i, h)).collect());
        }
        rows
    }

    pub(super) fn organization_bar(&self, view: &str) {
        let kind = if view == "Tags" { "tags" }
            else if view == "Untagged" || view.starts_with("tag:") { "tag" }
            else if view == "Projects" || view.starts_with("folder:") { "projects" }
            else if view.starts_with("project:") { "project" }
            else { return };
        let (all, retired) = { let p = self.prefs.borrow(); (p.organize.all, p.organize.retired) };
        let p = self.window.global::<TaskPlanner>();
        p.set_match_all(all);
        p.set_show_dropped(retired);
        p.set_organize(kind.into());
    }

    pub(super) fn folder(self: &Rc<Self>, id: Option<String>) {
        let initial = id.as_ref().and_then(|k| self.prefs.borrow().organize.folders.get(k).cloned()).unwrap_or_default();
        self.ask("Project Folder", "Name on this device", &initial, "Save", move |w, s| {
            let taken = w.prefs.borrow().organize.folders.iter()
                .any(|(k, v)| Some(k) != id.as_ref() && v.to_lowercase() == s.to_lowercase());
            if taken { return w.say("Choose a unique folder name."); }
            let key = id.clone().unwrap_or_else(thurn_base::ids::new_uid);
            w.reorganize(|c| { c.folders.insert(key, s.into()); });
        });
    }

    pub(super) fn name_tag(self: &Rc<Self>, id: Option<String>, parent: String) {
        let initial = id.as_ref().and_then(|k| self.prefs.borrow().organize.tags.get(k).map(|t| t.name.clone())).unwrap_or_default();
        let title = if id.is_some() { "Rename Tag" } else { "New Tag" };
        self.ask(title, "Tag name", &initial, "Continue", move |w, s| {
            let taken = w.prefs.borrow().organize.find(s).is_some_and(|k| Some(k) != id);
            if s.contains(',') || taken { return w.say("Choose a unique tag name without commas."); }
            match &id {
                Some(id) => w.change_tag(id, Some(s.to_owned())),
                None => w.reorganize(|c| { c.insert(s, &parent); }),
            }
        });
    }

    pub(super) fn change_tag(self: &Rc<Self>, key: &str, new: Option<String>) {
        if !self.ready() { return; }
        let Some(tag) = self.prefs.borrow().organize.tags.get(key).cloned() else { return };
        let m = self.model();
        let mut scopes = BTreeMap::new();
        for r in m.items.iter().filter(|r| has(r, &tag.name)) { *scopes.entry(m.index(r.task.calendar)).or_insert(0usize) += 1; }
        if scopes.is_empty() && new.is_some() {
            self.finish_tag(key, &tag.name, new.as_deref());
            self.navigation();
            return self.draw();
        }
        let Some(g) = self.gui.upgrade() else { return };
        let Ok(d) = TagChangeWindow::new() else { return };
        let mut ids = vec![];
        let lists = Rc::new(VecModel::default());
        for (i, count) in scopes {
            let c = &m.lists[i];
            let writable = c.task_capabilities().is_some_and(|a| a.categories)
                && m.items.iter().filter(|r| r.task.calendar == c.id && has(r, &tag.name)).all(|r| r.task.check_edit(c).is_ok());
            ids.push(c.id);
            lists.push(TagList {
                text: format!("{} · {count} tasks{}", m.labels[i], if writable { "" } else { " · read only" }).into(),
                writable,
                on: writable && !m.items.iter().any(|r| r.task.calendar != c.id && has(r, &tag.name)),
            });
        }
        let children = self.prefs.borrow().organize.tags.values().filter(|t| t.parent == key).count();
        d.set_heading(if new.is_some() { "Rename Tag" } else { "Delete Tag" }.into());
        d.set_question(match &new {
            Some(name) => format!("Rename “{}” to “{name}”?", tag.name),
            None => format!("Remove “{}” from tasks and delete the tag?", tag.name),
        }.into());
        d.set_children_note(format!("{children} child tags · Unchecked lists keep the original tag.").into());
        d.set_apply(if new.is_some() { "Rename" } else { "Delete Tag" }.into());
        d.set_lists(ModelRc::from(lists.clone()));
        let rows = lists.clone();
        d.on_flipped(move |i, on| if let Some(mut row) = rows.row_data(i as usize) {
            row.on = on;
            rows.set_row_data(i as usize, row);
        });
        let frame = Rc::downgrade(&g.open_modal(&d, self.frame.borrow().as_ref()));
        let (weak, dialog, key) = (Rc::downgrade(self), d.as_weak(), key.to_owned());
        d.on_accepted(move || {
            let (Some(w), Some(d)) = (weak.upgrade(), dialog.upgrade()) else { return };
            let chosen: HashSet<_> = ids.iter().zip(lists.iter()).filter(|(_, l)| l.on).map(|(id, _)| *id).collect();
            if !ids.is_empty() && chosen.is_empty() {
                return d.set_error("Select a writable list. Drop the tag to hide it locally.".into());
            }
            if !w.ready() { return; }
            if let Some(f) = frame.upgrade() { f.close(); }
            w.apply_tag(&key, &tag.name, new.clone(), &chosen, &m);
        });
    }

    pub(super) fn apply_tag(self: &Rc<Self>, key: &str, old: &str, new: Option<String>, lists: &HashSet<i64>, m: &Model) {
        let (actions, partial) = m.tag_actions(old, new.as_deref(), lists);
        if actions.is_empty() {
            if !partial {
                self.finish_tag(key, old, new.as_deref());
                self.navigation();
                self.draw();
            }
            return;
        }
        let (key, old) = (key.to_owned(), old.to_owned());
        self.save_batch(actions, false, None, move |w| {
            if partial { return; }
            let undo = w.prefs.borrow().organize.tag_undo(&key, new.clone());
            if let Some(entry) = w.undo.borrow_mut().last_mut() { entry.tag = undo; }
            w.finish_tag(&key, &old, new.as_deref());
        });
    }

    pub(super) fn restore_tag(self: &Rc<Self>, d: &TagUndo) {
        let restored = self.prefs.borrow_mut().organize.restore_tag(d);
        match restored {
            Restored::Renamed(new) => self.finish_tag(&d.key, &new, Some(&d.before.name)),
            Restored::Recreated => self.persist(),
            Restored::Unchanged => {}
        }
    }

    fn finish_tag(self: &Rc<Self>, key: &str, old: &str, new: Option<&str>) {
        self.prefs.borrow_mut().finish_tag(key, old, new);
        if let Some(n) = new {
            let text = self.search_text();
            let query = rename_terms(&text, old, n);
            if query != text { self.set_search(&query); }
        }
        self.persist();
    }

    /// Menu of a tag, folder or project in the navigation. Empty for other rows.
    pub(super) fn organization_menu(self: &Rc<Self>, target: &str) -> Vec<Command> {
        if target == "Tags" { return vec![command("New Tag…", |w| w.name_tag(None, String::new()))]; }
        if target == "Projects" {
            return vec![
                command("New Project…", |w| w.capture(true, None, None)),
                command("New Folder…", |w| w.folder(None)),
            ];
        }
        let new_task = |scope: &str| {
            let scope = scope.to_owned();
            command("New Task…", move |w| if w.ready() {
                w.jump(scope.clone(), "");
                w.capture(false, None, None);
            })
        };
        if let Some(k) = target.strip_prefix("folder:") {
            let (a, b) = (k.to_owned(), k.to_owned());
            return vec![
                command("Rename Folder…", move |w| w.folder(Some(a.clone()))),
                command("Remove Folder · Keep Projects", move |w| {
                    if !w.ready() { return; }
                    w.prefs.borrow_mut().view = "Projects".into();
                    w.reorganize(|c| {
                        c.folders.remove(&b);
                        c.filing.retain(|_, v| *v != b);
                    });
                }),
            ];
        }
        if let Some(name) = target.strip_prefix("tag:") {
            let Some((key, dropped)) = ({
                let p = self.prefs.borrow();
                p.organize.find(name).map(|k| { let dropped = p.organize.tags[&k].dropped; (k, dropped) })
            }) else { return vec![] };
            let id = || key.clone();
            let (inside, rename, drop, shift, delete) = (id(), id(), id(), id(), id());
            return vec![
                new_task(target),
                command("New Tag Inside…", move |w| w.name_tag(None, inside.clone())),
                command("Rename Tag…", move |w| w.name_tag(Some(rename.clone()), String::new())),
                command(if dropped { "Restore Tag" } else { "Drop Tag on This Device" }, move |w| {
                    if !w.ready() { return; }
                    w.prefs.borrow_mut().view = "Tags".into();
                    w.reorganize(|c| {
                        if let Some(t) = c.tags.get_mut(&drop) { t.dropped = !dropped; }
                        c.selected.remove(&drop);
                    });
                }),
                command("Move Tag…", move |w| w.move_definition(&shift, false)),
                command("Delete Tag…", move |w| w.change_tag(&delete, None)),
            ];
        }
        let Some(id) = target.strip_prefix("project:") else { return vec![] };
        let key = id.to_owned();
        let mut menu = vec![command("Move to Folder…", move |w| w.move_definition(&key, true))];
        let m = self.model();
        let Some(i) = m.project(target) else { return menu };
        let item = &m.items[i];
        for action in [
            "Inspect Project",
            "Rename Project",
            if item.workflow.paused { "Resume Project" } else { "Pause Project" },
            if item.finished() { "Reopen Project" } else { "Complete Project" },
            "Delete and Promote Children…",
            "Delete Subtree…",
        ] {
            let key = id.to_owned();
            menu.push(command(action, move |w| w.project_command(&key, action)));
        }
        menu.push(new_task(target));
        menu
    }

    fn project_command(self: &Rc<Self>, key: &str, action: &str) {
        if !self.ready() { return; }
        let m = self.model();
        let Some(i) = m.items.iter().position(|r| r.id() == key) else { return };
        let r = &m.items[i];
        self.jump(format!("project:{key}"), key);
        match action {
            "Inspect Project" => self.show_details(),
            "Rename Project" => self.inline(),
            "Pause Project" | "Resume Project" => {
                let mut flow = r.workflow.clone();
                flow.paused = !flow.paused;
                self.submit(vec![TaskAction::Edit(Box::new(r.clone()), TaskEdit::default(), flow)], false);
            }
            "Complete Project" | "Reopen Project" => self.complete(&[i], !r.finished(), false),
            _ => self.delete(action == "Delete Subtree…"),
        }
    }

    fn move_definition(self: &Rc<Self>, id: &str, project: bool) {
        let cat = self.prefs.borrow().organize.clone();
        let mut entries = vec![(String::new(), "Top level".to_owned())];
        if project {
            entries.extend(cat.folders);
        } else {
            for k in cat.ordered() {
                // A tag cannot move inside itself.
                let inside = std::iter::successors(Some(k.as_str()), |p| cat.tags.get(*p).map(|t| t.parent.as_str()))
                    .take(cat.tags.len() + 1).any(|p| p == id);
                if !inside {
                    let path = cat.path(&k);
                    entries.push((k, path));
                }
            }
        }
        let names = entries.iter().map(|(_, name)| name.clone()).collect();
        let key = id.to_owned();
        self.choose_place("Move on This Device", "", names, "Change local organization", move |w, i| {
            let Some((k, _)) = entries.get(i) else { return };
            w.reorganize(|c| {
                if !project {
                    if let Some(tag) = c.tags.get_mut(&key) { tag.parent = k.clone(); }
                } else if k.is_empty() {
                    c.filing.remove(&key);
                } else {
                    c.filing.insert(key.clone(), k.clone());
                }
            });
        });
    }

    /// Small window with one list of destinations.
    pub(super) fn choose_place(self: &Rc<Self>, title: &str, caption: &str, names: Vec<String>, tip: &str, done: impl Fn(&Rc<Self>, usize) + 'static) {
        let Some(g) = self.gui.upgrade() else { return };
        let Ok(d) = TaskChoiceWindow::new() else { return };
        d.set_heading(title.into());
        d.set_caption(caption.into());
        d.set_tip(tip.into());
        d.set_choices(ModelRc::new(VecModel::from_iter(names.into_iter().map(Into::into))));
        let frame = Rc::downgrade(&g.open_modal(&d, self.frame.borrow().as_ref()));
        let weak = Rc::downgrade(self);
        d.on_accepted(move |i| {
            if let Some(f) = frame.upgrade() { f.close(); }
            if let Some(w) = weak.upgrade() { done(&w, i.max(0) as usize); }
        });
    }

    pub(super) fn tag_ordering(&self) -> bool {
        if let Some(i) = self.saved_view.get() {
            return self.sort() == 0 && self.prefs.borrow().saved.get(i).is_some_and(|v| !v.outline());
        }
        let p = self.prefs.borrow();
        (p.view == "Tags" || p.view.starts_with("tag:")) && self.sort() == 0 && self.search_text().trim().is_empty()
    }

    /// `direction` is up, down or drop. `target` is an outline row, and true to go after it.
    pub(super) fn order_tag(self: &Rc<Self>, direction: &str, target: Option<(usize, bool)>) -> bool {
        if !self.tag_ordering() || !self.ready() { return false; }
        let selected = self.selected_places();
        let [from] = selected.as_slice() else {
            self.say("Choose one row to reorder.");
            return false;
        };
        let m = self.model();
        let personal = self.saved_view.get();
        let (key, mut ids): (String, Vec<String>) = if personal.is_some() {
            let rows = self.positions.rows.borrow();
            (from.group.clone(), rows.iter().flatten().filter(|p| p.group == from.group).map(|p| p.id.clone()).collect())
        } else {
            let p = self.prefs.borrow();
            let cat = &p.organize;
            let Some(key) = p.view.strip_prefix("tag:").and_then(|n| cat.find(n))
                .or_else(|| cat.tags.contains_key(&from.group).then(|| from.group.clone())) else { return false };
            let tag = &cat.tags[&key];
            let mut order: Vec<_> = m.items.iter().enumerate()
                .filter(|(_, r)| !r.finished() && has(r, &tag.name)).map(|(i, _)| (i, true)).collect();
            cat.sort(&key, &m, &mut order);
            (key, order.iter().map(|&(i, _)| m.items[i].id()).collect())
        };
        let Some(n) = ids.iter().position(|id| id == &from.id) else { return false };
        let id = ids.remove(n);
        let dest = match target {
            Some((row, after)) => {
                let Some(to) = self.place(row).filter(|to| to.group == from.group) else { return false };
                let Some(j) = ids.iter().position(|id| *id == to.id) else { return false };
                j + usize::from(after)
            }
            None if direction == "up" && n > 0 => n - 1,
            None if direction == "down" && n < ids.len() => n + 1,
            _ => return false,
        };
        ids.insert(dest, id);
        let Some(index) = personal else {
            self.reorganize(|c| if let Some(t) = c.tags.get_mut(&key) { t.order = ids });
            return true;
        };
        let visible: HashSet<_> = ids.iter().cloned().collect();
        if visible.len() != ids.len() {
            self.say("Resolve duplicate task IDs before ordering this view.");
            return false;
        }
        {
            let mut p = self.prefs.borrow_mut();
            let order = p.saved[index].orders.entry(key).or_default();
            let mut unique = HashSet::new();
            order.retain(|id| unique.insert(id.clone()));
            let mut new = ids.into_iter();
            for old in order.iter_mut().filter(|old| visible.contains(*old)) {
                if let Some(id) = new.next() { *old = id; }
            }
            order.extend(new);
        }
        self.draw();
        self.persist();
        true
    }
}

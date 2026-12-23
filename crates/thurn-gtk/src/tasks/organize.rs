// Folders, tag definitions and personal order are local. Only an explicit
// assignment, rename or deletion changes a provider's task categories.
use super::*;
pub(super) use thurn_app::tasks::organize::*;
use std::collections::{BTreeMap, HashMap};

impl TaskWindow {
    pub(super) fn reorganize(self: &Rc<Self>, f: impl FnOnce(&mut Catalogue)) {
        if !self.ready() {
            return;
        }
        f(&mut self.prefs.borrow_mut().organize);
        self.navigation();
        self.draw();
        self.persist();
    }
    pub(super) fn tag_rows(self: &Rc<Self>, shown: Vec<(usize, bool)>) -> Vec<planner::Row> {
        let m = self.model();
        let p = self.prefs.borrow();
        let cat = &p.organize;
        let mut groups = HashMap::<String, Vec<(usize, bool)>>::new();
        for (i, hit) in shown {
            if !hit {
                continue;
            }
            for name in &m.items[i].task.categories {
                let rows = groups.entry(name.to_lowercase()).or_default();
                if rows.last() != Some(&(i, true)) {
                    rows.push((i, true));
                }
            }
        }
        let mut rows = vec![];
        for id in cat.ordered() {
            if !cat.selected.is_empty() && !cat.selected.contains(&id) {
                continue;
            }
            let tag = &cat.tags[&id];
            let Some(mut group) = groups.remove(&tag.name.to_lowercase()) else {
                continue;
            };
            if self.sort.selected() == 0 {
                cat.sort(&id, &m, &mut group);
            }
            self.group_rows(
                &mut rows,
                &cat.path(&id),
                id,
                None,
                group.into_iter().map(|(i, h)| planner::Row::Task(i, h)).collect(),
            );
        }
        rows
    }
    pub(super) fn organization_bar(self: &Rc<Self>, view: &str) {
        let bar = line();
        if view == "Tags" || view == "Untagged" || view.starts_with("tag:") {
            let add = button("New Tag…", "Create an empty tag");
            self.click(&add, |w| w.name_tag(None, String::new()));
            bar.append(&add);
            if view == "Tags" {
                let clear = button("All Tags", "Clear tag selection");
                self.click(&clear, |w| w.reorganize(|c| c.selected.clear()));
                bar.append(&clear);
                for (name, active, retired) in [
                    ("Match all", self.prefs.borrow().organize.all, false),
                    ("Show dropped", self.prefs.borrow().organize.retired, true),
                ] {
                    let check = gtk::CheckButton::with_label(name);
                    check.set_active(active);
                    let weak = Rc::downgrade(self);
                    check.connect_toggled(move |b| {
                        if let Some(w) = weak.upgrade() {
                            w.reorganize(|c| {
                                if retired {
                                    c.retired = b.is_active()
                                } else {
                                    c.all = b.is_active()
                                }
                            });
                        }
                    });
                    bar.append(&check);
                }
            }
        } else if view == "Projects" || view.starts_with("folder:") {
            let add = button("New Folder…", "Group projects on this device");
            self.click(&add, |w| w.folder(None));
            bar.append(&add);
            let all = button("All Projects", "Clear project selection");
            self.click(&all, |w| {
                if w.ready() {
                    w.prefs.borrow_mut().view = "Projects".into();
                    w.reorganize(|c| c.projects.clear());
                }
            });
            bar.append(&all);
        } else if view.starts_with("project:") {
            let add = button("Add Task", "Add a task inside this project");
            self.click(&add, |w| w.capture(false, None, None));
            bar.append(&add);
        } else {
            return;
        }
        bar.set_margin_start(6);
        self.planner.append(&bar);
    }
    pub(super) fn folder(self: &Rc<Self>, id: Option<String>) {
        let initial = id
            .as_ref()
            .and_then(|k| self.prefs.borrow().organize.folders.get(k).cloned())
            .unwrap_or_default();
        let weak = Rc::downgrade(self);
        dialogs::ask_text(
            &self.window,
            "Project Folder",
            "Name on this device",
            &initial,
            "Save",
            move |s| {
                let Some(w) = weak.upgrade() else { return };
                let s = s.trim();
                if s.is_empty()
                    || w.prefs
                        .borrow()
                        .organize
                        .folders
                        .iter()
                        .any(|(k, v)| Some(k) != id.as_ref() && v.to_lowercase() == s.to_lowercase())
                {
                    return w.say("Choose a unique folder name.");
                }
                let key = id.clone().unwrap_or_else(|| glib::uuid_string_random().into());
                w.reorganize(|c| {
                    c.folders.insert(key, s.into());
                });
            },
        );
    }
    pub(super) fn name_tag(self: &Rc<Self>, id: Option<String>, parent: String) {
        let initial = id
            .as_ref()
            .and_then(|k| self.prefs.borrow().organize.tags.get(k).map(|t| t.name.clone()))
            .unwrap_or_default();
        let weak = Rc::downgrade(self);
        dialogs::ask_text(
            &self.window,
            if id.is_some() { "Rename Tag" } else { "New Tag" },
            "Tag name",
            &initial,
            "Continue",
            move |s| {
                let Some(w) = weak.upgrade() else { return };
                let s = s.trim();
                if s.is_empty() || s.contains(',') || w.prefs.borrow().organize.find(s).is_some_and(|k| Some(k) != id) {
                    return w.say("Choose a unique tag name without commas.");
                }
                if let Some(id) = &id {
                    w.change_tag(id, Some(s.to_string()));
                } else {
                    w.reorganize(|c| {
                        c.insert(s, &parent);
                    });
                }
            },
        );
    }
    pub(super) fn change_tag(self: &Rc<Self>, key: &str, new: Option<String>) {
        if !self.ready() {
            return;
        }
        let Some(tag) = self.prefs.borrow().organize.tags.get(key).cloned() else {
            return;
        };
        let m = self.model();
        let mut scopes = BTreeMap::new();
        for r in &m.items {
            if has(r, &tag.name) {
                *scopes.entry(m.index(r.task.calendar)).or_insert(0usize) += 1;
            }
        }
        let key = key.to_string();
        if scopes.is_empty() && new.is_some() {
            self.finish_tag(&key, &tag.name, new.as_deref());
            self.navigation();
            self.draw();
            return;
        }
        let d = gtk::Window::builder()
            .transient_for(&self.window)
            .modal(true)
            .title(if new.is_some() { "Rename Tag" } else { "Delete Tag" })
            .build();
        dialogs::dismiss_on_escape(&d);
        let panel = dialogs::dialog_panel();
        d.set_child(Some(&panel));
        let message = if let Some(name) = &new {
            format!("Rename “{}” to “{name}”?", tag.name)
        } else {
            format!("Remove “{}” from tasks and delete the tag?", tag.name)
        };
        panel.append(&label(&message));
        panel.append(&label("Includes completed tasks. Tasks and child tags are kept."));
        let mut checks = vec![];
        for (i, count) in scopes {
            let c = &m.lists[i];
            let writable = c.task_capabilities().is_some_and(|a| a.categories)
                && m.items
                    .iter()
                    .filter(|r| r.task.calendar == c.id && has(r, &tag.name))
                    .all(|r| r.task.check_edit(c).is_ok());
            let check = gtk::CheckButton::with_label(&format!(
                "{} · {count} tasks{}",
                m.labels[i],
                if writable { "" } else { " · read only" }
            ));
            check.set_sensitive(writable);
            check.set_active(writable && !m.items.iter().any(|r| r.task.calendar != c.id && has(r, &tag.name)));
            panel.append(&check);
            checks.push((c.id, check));
        }
        let children = self
            .prefs
            .borrow()
            .organize
            .tags
            .values()
            .filter(|t| t.parent == key)
            .count();
        panel.append(&label(&format!(
            "{children} child tags · Unchecked lists keep the original tag."
        )));
        let buttons = line();
        let cancel = gtk::Button::with_label("Cancel");
        let apply = gtk::Button::with_label(if new.is_some() { "Rename" } else { "Delete Tag" });
        buttons.append(&cancel);
        buttons.append(&apply);
        panel.append(&buttons);
        let error = label("");
        error.add_css_class("error");
        panel.append(&error);
        let dialog = d.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(d) = dialog.upgrade() {
                d.close()
            }
        });
        let dialog = d.downgrade();
        self.click(&apply, move |w| {
            let lists: HashSet<_> = checks.iter().filter(|(_, b)| b.is_active()).map(|(i, _)| *i).collect();
            if !checks.is_empty() && lists.is_empty() {
                return error.set_text("Select a writable list. Drop the tag to hide it locally.");
            }
            if !w.ready() {
                return;
            }
            if let Some(d) = dialog.upgrade() {
                d.close()
            }
            w.apply_tag(&key, &tag.name, new.clone(), &lists, &m);
        });
        d.present();
    }
    pub(super) fn apply_tag(
        self: &Rc<Self>,
        key: &str,
        old: &str,
        new: Option<String>,
        lists: &HashSet<i64>,
        m: &Model,
    ) {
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
            if !partial {
                let undo = w.prefs.borrow().organize.tag_undo(&key, new.clone());
                if let Some(undo) = undo
                    && let Some(entry) = w.undo.borrow_mut().last_mut()
                {
                    entry.tag = Some(undo);
                }
                w.finish_tag(&key, &old, new.as_deref());
            }
        });
    }
    pub(super) fn restore_tag(&self, d: &TagUndo) {
        let restored = self.prefs.borrow_mut().organize.restore_tag(d);
        match restored {
            Restored::Renamed(new) => self.finish_tag(&d.key, &new, Some(&d.before.name)),
            Restored::Recreated => self.persist(),
            Restored::Unchanged => {}
        }
    }
    fn finish_tag(&self, key: &str, old: &str, new: Option<&str>) {
        self.prefs.borrow_mut().finish_tag(key, old, new);
        if let Some(n) = new {
            let query = rename_terms(&self.search.text(), old, n);
            if query != self.search.text() {
                self.search.set_text(&query);
            }
        }
        self.persist();
    }
}

impl TaskWindow {
    pub(super) fn organization_menu(self: &Rc<Self>, menu: &gtk::Box, target: &str) -> bool {
        let cat = self.prefs.borrow().organize.clone();
        if target == "Tags" {
            self.command(menu, "New Tag…", |w| w.name_tag(None, String::new()));
            return true;
        }
        if target == "Projects" {
            self.command(menu, "New Project…", |w| w.capture(true, None, None));
            self.command(menu, "New Folder…", |w| w.folder(None));
            return true;
        }
        if let Some(k) = target.strip_prefix("folder:") {
            let key = k.to_owned();
            self.command(menu, "Rename Folder…", move |w| w.folder(Some(key.clone())));
            let key = k.to_owned();
            self.command(menu, "Remove Folder · Keep Projects", move |w| {
                if !w.ready() {
                    return;
                }
                w.prefs.borrow_mut().view = "Projects".into();
                w.reorganize(|c| {
                    c.folders.remove(&key);
                    c.filing.retain(|_, v| *v != key);
                });
            });
            return true;
        }
        if let Some(name) = target.strip_prefix("tag:")
            && let Some(key) = cat.find(name)
        {
            let dest = target.to_owned();
            self.command(menu, "New Task…", move |w| {
                if w.ready() {
                    w.jump(dest.clone(), "");
                    w.capture(false, None, None)
                }
            });
            let id = key.clone();
            self.command(menu, "New Tag Inside…", move |w| w.name_tag(None, id.clone()));
            let id = key.clone();
            self.command(menu, "Rename Tag…", move |w| {
                w.name_tag(Some(id.clone()), String::new())
            });
            let id = key.clone();
            let dropped = cat.tags[&id].dropped;
            self.command(
                menu,
                if dropped {
                    "Restore Tag"
                } else {
                    "Drop Tag on This Device"
                },
                move |w| {
                    if !w.ready() {
                        return;
                    }
                    w.prefs.borrow_mut().view = "Tags".into();
                    w.reorganize(|c| {
                        if let Some(t) = c.tags.get_mut(&id) {
                            t.dropped = !dropped;
                        }
                        c.selected.remove(&id);
                    });
                },
            );
            let id = key.clone();
            self.command(menu, "Move Tag…", move |w| w.move_definition(&id, false));
            self.command(menu, "Delete Tag…", move |w| w.change_tag(&key, None));
            return true;
        }
        if let Some(id) = target.strip_prefix("project:") {
            let key = id.to_owned();
            self.command(menu, "Move to Folder…", move |w| w.move_definition(&key, true));
            let m = self.model();
            let Some(i) = m.project(target) else { return true };
            let item = &m.items[i];
            let pause = if item.workflow.paused {
                "Resume Project"
            } else {
                "Pause Project"
            };
            let finish = if item.finished() {
                "Reopen Project"
            } else {
                "Complete Project"
            };
            for action in [
                "Inspect Project",
                "Rename Project",
                pause,
                finish,
                "Delete and Promote Children…",
                "Delete Subtree…",
            ] {
                let key = id.to_owned();
                self.command(menu, action, move |w| {
                    if !w.ready() {
                        return;
                    }
                    let m = w.model();
                    let Some(i) = m.items.iter().position(|r| r.id() == key) else {
                        return;
                    };
                    let r = &m.items[i];
                    w.jump(format!("project:{key}"), &key);
                    match action {
                        "Inspect Project" => w.show_details(),
                        "Rename Project" => w.inline(),
                        "Pause Project" | "Resume Project" => {
                            let mut flow = r.workflow.clone();
                            flow.paused = !flow.paused;
                            w.submit(
                                vec![TaskAction::Edit(Box::new(r.clone()), TaskEdit::default(), flow)],
                                false,
                            )
                        }
                        "Complete Project" | "Reopen Project" => w.complete(&[i], !r.finished(), false),
                        _ => w.delete(action == "Delete Subtree…"),
                    }
                });
            }
            let scope = target.to_owned();
            self.command(menu, "New Task…", move |w| {
                if w.ready() {
                    w.jump(scope.clone(), "");
                    w.capture(false, None, None)
                }
            });
            return true;
        }
        false
    }
    fn move_definition(self: &Rc<Self>, id: &str, project: bool) {
        let cat = self.prefs.borrow().organize.clone();
        let mut entries = vec![(String::new(), "Top level".to_string())];
        if project {
            entries.extend(cat.folders);
        } else {
            for k in cat.ordered() {
                let mut parent = k.as_str();
                let mut valid = true;
                for _ in 0..=cat.tags.len() {
                    if parent == id {
                        valid = false;
                        break;
                    }
                    let Some(t) = cat.tags.get(parent) else { break };
                    parent = &t.parent;
                }
                if valid {
                    entries.push((k.clone(), cat.path(&k)));
                }
            }
        }
        let d = gtk::Window::builder()
            .transient_for(&self.window)
            .modal(true)
            .title("Move on This Device")
            .build();
        let body = dialogs::dialog_panel();
        let dest = choices(&entries.iter().map(|(_, name)| name.clone()).collect::<Vec<_>>());
        body.append(&dest);
        let apply = button("Move", "Change local organization");
        body.append(&apply);
        let dialog = d.downgrade();
        let key = id.to_owned();
        self.click(&apply, move |w| {
            let Some((k, _)) = entries.get(dest.selected() as usize) else {
                return;
            };
            w.reorganize(|c| {
                if project {
                    if k.is_empty() {
                        c.filing.remove(&key);
                    } else {
                        c.filing.insert(key.clone(), k.clone());
                    }
                } else if let Some(tag) = c.tags.get_mut(&key) {
                    tag.parent = k.clone();
                }
            });
            if let Some(d) = dialog.upgrade() {
                d.close();
            }
        });
        d.set_child(Some(&body));
        dialogs::dismiss_on_escape(&d);
        d.present();
    }
}

impl TaskWindow {
    pub(super) fn tag_ordering(&self) -> bool {
        if let Some(i) = self.saved_view.get() {
            return self.sort.selected() == 0 && self.prefs.borrow().saved.get(i).is_some_and(|v| !v.outline());
        }
        let p = self.prefs.borrow();
        (p.view == "Tags" || p.view.starts_with("tag:"))
            && self.sort.selected() == 0
            && self.search.text().trim().is_empty()
    }
    pub(super) fn order_tag(self: &Rc<Self>, direction: &str, target: Option<(&gtk::ListBoxRow, bool)>) -> bool {
        if !self.tag_ordering() || !self.ready() {
            return false;
        }
        let selected = self.selected_places();
        let [from] = selected.as_slice() else {
            self.say("Choose one row to reorder.");
            return false;
        };
        let m = self.model();
        let p = self.prefs.borrow();
        let personal = self.saved_view.get();
        let (key, mut ids) = if personal.is_some() {
            (
                from.group.clone(),
                self.positions
                    .rows
                    .borrow()
                    .iter()
                    .flatten()
                    .filter(|place| place.group == from.group)
                    .map(|p| p.id.clone())
                    .collect::<Vec<_>>(),
            )
        } else {
            let cat = &p.organize;
            let Some(key) = p
                .view
                .strip_prefix("tag:")
                .and_then(|n| cat.find(n))
                .or_else(|| cat.tags.contains_key(&from.group).then(|| from.group.clone()))
            else {
                return false;
            };
            let tag = &cat.tags[&key];
            let mut order: Vec<_> = m
                .items
                .iter()
                .enumerate()
                .filter(|(_, r)| !r.finished() && has(r, &tag.name))
                .map(|(i, _)| (i, true))
                .collect();
            cat.sort(&key, &m, &mut order);
            (key, order.iter().map(|&(i, _)| m.items[i].id()).collect())
        };
        let Some(n) = ids.iter().position(|id| id == &from.id) else {
            return false;
        };
        let id = ids.remove(n);
        let dest = match target {
            Some((row, after)) => {
                let Some(to) = self.place(row).filter(|to| to.group == from.group) else {
                    return false;
                };
                let Some(j) = ids.iter().position(|id| *id == to.id) else {
                    return false;
                };
                j + usize::from(after)
            }
            None if direction == "up" && n > 0 => n - 1,
            None if direction == "down" && n < ids.len() => n + 1,
            _ => return false,
        };
        ids.insert(dest, id);
        drop(p);
        if let Some(index) = personal {
            let mut p = self.prefs.borrow_mut();
            let order = p.saved[index].orders.entry(key).or_default();
            let visible: HashSet<_> = ids.iter().cloned().collect();
            if visible.len() != ids.len() {
                drop(p);
                self.say("Resolve duplicate task IDs before ordering this view.");
                return false;
            }
            let mut unique = HashSet::new();
            order.retain(|id| unique.insert(id.clone()));
            let mut new = ids.into_iter();
            for old in order.iter_mut() {
                if visible.contains(old) {
                    *old = new.next().unwrap();
                }
            }
            order.extend(new);
            drop(p);
            self.draw();
            self.persist();
        } else {
            self.reorganize(|c| c.tags.get_mut(&key).unwrap().order = ids);
        }
        true
    }
}

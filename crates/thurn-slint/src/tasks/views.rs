//! Task View window. A view is a local projection. Its groups and order never reach a task.
use super::*;
use thurn_app::tasks::{outline::Count, views::*};

crate::screen!(crate::ui::tasks => TaskViewWindow);

impl TaskWindow {
    pub(super) fn view_rows(self: &Rc<Self>, v: &Saved, shown: &[(usize, bool)]) -> Vec<planner::Row> {
        if v.outline() { return shown.iter().map(|&(i, hit)| planner::Row::Task(i, hit)).collect(); }
        let mut out = vec![];
        let groups = v.groups(&self.model(), &self.prefs.borrow(), shown, self.sort() as u32);
        for (key, title, ids) in groups {
            let items: Vec<_> = ids.into_iter().map(|i| planner::Row::Task(i, true)).collect();
            if key.is_empty() { out.extend(items); } else { self.group_rows(&mut out, &title, key, None, items); }
        }
        out
    }

    pub(super) fn save_view(self: &Rc<Self>) { self.edit_view(self.saved_view.get()); }

    pub(super) fn edit_view(self: &Rc<Self>, index: Option<usize>) {
        if !self.ready() { return; }
        let original = index.and_then(|n| self.prefs.borrow().saved.get(n).cloned());
        let mut draft = original.clone().unwrap_or_default();
        if index == self.saved_view.get() {
            draft.scope = self.prefs.borrow().view.clone();
            draft.query = self.search_text();
            draft.sort = self.sort() as u32;
        }
        if let Err(e) = Editor::open(self, draft, index.zip(original)) { self.say(&format!("Could not open Task View · {e}")); }
    }

    pub(super) fn apply_view(self: &Rc<Self>, i: usize) {
        let v = self.prefs.borrow().saved[i].clone();
        self.saved_view.set(Some(i));
        self.prefs.borrow_mut().view = v.scope;
        self.set_search(&v.query);
        self.set_sort(v.sort as usize);
        self.navigation();
        self.redraw(&[]);
        self.persist();
    }

    pub(super) fn remove_view(self: &Rc<Self>, i: usize) {
        if i >= self.prefs.borrow().saved.len() { return; }
        self.prefs.borrow_mut().saved.remove(i);
        self.positions.history.borrow_mut().clear();
        self.saved_view.set(self.saved_view.get().filter(|&n| n != i).map(|n| if n > i { n - 1 } else { n }));
        self.navigation();
        self.draw();
        self.persist();
    }

    /// Saved views as (name, scope, count).
    pub(super) fn view_names(&self) -> Vec<(String, String, Count)> {
        self.prefs.borrow().saved.iter().map(|v| (v.name.clone(), v.scope.clone(), Count::default())).collect()
    }
}

struct Editor {
    owner: Weak<TaskWindow>,
    window: slint::Weak<TaskViewWindow>,
    frame: RefCell<Weak<Frame>>,
    draft: RefCell<Saved>,
    original: Option<(usize, Saved)>,
    scopes: Vec<String>,
    /// Path of each rule row. A term adds its index in the group.
    paths: RefCell<Vec<Vec<usize>>>,
}

/// The rule tree as rows, each group before its children.
fn flatten(group: &Group, path: &[usize], rows: &mut Vec<RuleRow>, paths: &mut Vec<Vec<usize>>) {
    let depth = path.len() as i32;
    rows.push(RuleRow { group: true, depth, mode: group.mode as i32, nested: depth > 0, ..Default::default() });
    paths.push(path.to_vec());
    for (i, rule) in group.children.iter().enumerate() {
        let path = [path, &[i]].concat();
        match rule {
            Rule::Term(text) => {
                rows.push(RuleRow { depth: depth + 1, text: text.as_str().into(), ..Default::default() });
                paths.push(path);
            }
            Rule::Group(g) => flatten(g, &path, rows, paths),
        }
    }
}

impl Editor {
    fn open(w: &Rc<TaskWindow>, v: Saved, original: Option<(usize, Saved)>) -> Result<()> {
        let g = w.gui.upgrade().context("Closed")?;
        let window = TaskViewWindow::new()?;
        let m = w.model();
        let mut scopes: Vec<_> = VIEWS.iter().filter(|&&s| s != "Review").map(|&s| (s.to_string(), s.to_string())).collect();
        scopes.extend(m.lists.iter().zip(&m.labels).map(|(l, label)| (l.task_list_id().id.to_string(), label.clone())));
        let mut projects: Vec<_> = m.items.iter().enumerate().filter(|(_, r)| r.workflow.project)
            .map(|(i, r)| (format!("project:{}", r.id()), m.path(i))).collect();
        projects.sort_by_cached_key(|(_, path)| path.to_lowercase());
        scopes.extend(projects);
        if !scopes.iter().any(|(s, _)| *s == v.scope) {
            let label = m.project(&v.scope).map(|i| m.path(i))
                .or_else(|| w.prefs.borrow().organize.folder_label(&v.scope)).unwrap_or_else(|| v.scope.clone());
            scopes.push((v.scope.clone(), label));
        }
        window.set_name(v.name.as_str().into());
        window.set_query(v.query.as_str().into());
        window.set_scopes(outline::strings(scopes.iter().map(|(_, label)| label)));
        window.set_scope(scopes.iter().position(|(s, _)| *s == v.scope).unwrap() as i32);
        window.set_groups(outline::strings(GROUPS));
        window.set_modes(outline::strings(MODES));
        window.set_group(v.group as i32);
        window.set_sort(v.sort as i32);
        window.set_existing(original.is_some());
        let editor = Rc::new(Self {
            owner: Rc::downgrade(w),
            window: window.as_weak(),
            frame: RefCell::default(),
            draft: RefCell::new(v),
            original,
            scopes: scopes.into_iter().map(|(s, _)| s).collect(),
            paths: RefCell::default(),
        });
        // The window owns its editor.
        let e = editor.clone();
        window.on_changed_any(move || e.read());
        let weak = Rc::downgrade(&editor);
        macro_rules! with {
            ($on:ident, |$e:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = weak.clone();
                window.$on(move |$($arg),*| if let Some($e) = weak.upgrade() { $body });
            }};
        }
        with!(on_mode_set, |e, row, mode| {
            let path = e.path(row);
            e.draft.borrow_mut().rules.at(&path).mode = mode as u32;
            e.preview();
        });
        with!(on_term, |e, row, text| {
            if let Some((i, group)) = e.path(row).split_last() {
                e.draft.borrow_mut().rules.at(group).children[*i] = Rule::Term(text.into());
            }
            e.preview();
        });
        with!(on_add, |e, row, group| {
            let path = e.path(row);
            let term = Rule::Term(String::new());
            e.draft.borrow_mut().rules.at(&path).children.push(if group {
                Rule::Group(Group { mode: 1, children: vec![term] })
            } else {
                term
            });
            e.render();
        });
        with!(on_remove, |e, row| {
            if let Some((i, group)) = e.path(row).split_last() { e.draft.borrow_mut().rules.at(group).children.remove(*i); }
            e.render();
        });
        with!(on_save, |e, copy| e.commit(copy));
        editor.render();
        let frame = g.open_modal(&window, w.frame.borrow().as_ref());
        editor.frame.replace(Rc::downgrade(&frame));
        Ok(())
    }

    fn path(&self, row: i32) -> Vec<usize> { self.paths.borrow().get(row as usize).cloned().unwrap_or_default() }

    /// Take the plain fields from the window.
    fn read(&self) {
        let Some(ui) = self.window.upgrade() else { return };
        {
            let mut v = self.draft.borrow_mut();
            v.name = ui.get_name().into();
            v.query = ui.get_query().into();
            if let Some(scope) = self.scopes.get(ui.get_scope() as usize) { v.scope = scope.clone(); }
            v.group = ui.get_group() as u32;
            v.sort = ui.get_sort() as u32;
        }
        self.preview();
    }

    fn render(&self) {
        let (mut rows, mut paths) = (vec![], vec![]);
        flatten(&self.draft.borrow().rules, &[], &mut rows, &mut paths);
        // An empty condition takes the caret, the last one wins.
        if let Some(row) = rows.iter_mut().rfind(|r| !r.group && r.text.is_empty()) { row.fresh = true; }
        self.paths.replace(paths);
        if let Some(ui) = self.window.upgrade() { ui.set_rules(ModelRc::new(VecModel::from(rows))); }
        self.preview();
    }

    fn preview(&self) {
        let (Some(w), Some(ui)) = (self.owner.upgrade(), self.window.upgrade()) else { return };
        let m = w.model();
        let p = w.prefs.borrow();
        let v = self.draft.borrow();
        let ok = v.rules.valid() && v.available(&m, &p);
        ui.set_can_save(ok && !v.name.trim().is_empty());
        if !ok {
            return ui.set_preview(if v.rules.valid() {
                "Source unavailable. Choose another list."
            } else {
                "Fill or remove empty rules and groups."
            }.into());
        }
        let hits = v.hits(&m, &p, jiff::ZonedDateTime::now().date(), &v.query.to_lowercase());
        let mut lines = vec![format!("{} matching tasks", hits.len())];
        let groups = v.groups(&m, &p, &hits, v.sort);
        lines.extend(groups.iter().flat_map(|(_, title, rows)| rows.iter().map(move |&i| (title, i))).take(3).map(|(title, i)| {
            let name = &m.items[i].task.summary;
            if title.is_empty() { name.clone() } else { format!("{title} · {name}") }
        }));
        ui.set_preview(lines.join("\n").into());
    }

    fn commit(&self, copy: bool) {
        let (Some(w), Some(ui)) = (self.owner.upgrade(), self.window.upgrade()) else { return };
        if !w.ready() { return; }
        let mut v = self.draft.borrow().clone();
        v.name = v.name.trim().to_owned();
        let target = self.original.as_ref().filter(|_| !copy);
        let mut p = w.prefs.borrow_mut();
        if p.saved.iter().enumerate().any(|(i, s)| Some(i) != target.map(|t| t.0) && s.name.eq_ignore_ascii_case(&v.name)) {
            ui.set_preview("Enter a different name to save a copy.".into());
            return ui.invoke_grab_name();
        }
        let i = if let Some((i, old)) = target {
            if p.saved.get(*i) != Some(old) { return ui.set_preview("View changed. Reopen it to edit.".into()); }
            p.saved[*i] = v;
            *i
        } else {
            p.saved.push(v);
            p.saved.len() - 1
        };
        drop(p);
        if let Some(f) = self.frame.borrow().upgrade() { f.close(); }
        w.apply_view(i);
    }
}

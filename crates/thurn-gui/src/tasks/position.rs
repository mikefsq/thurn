use super::*;
use std::collections::HashMap;

// A task can occur under multiple tags and dates. Only mutations use the
// bare task ID. Selection, keyboard focus and scrolling belong to an occurrence.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub(super) struct Place {
    pub id: String,
    pub group: String,
}

#[derive(Default)]
pub(super) struct Positions {
    pub rows: RefCell<Vec<Option<Place>>>,
    pub history: RefCell<Vec<Bookmark>>,
    workspaces: RefCell<HashMap<String, Bookmark>>,
    pub workspace: Cell<bool>,
    pub picking: Cell<bool>,
    locked: RefCell<Vec<i32>>,
    pub query: RefCell<String>,
    pub review_order: RefCell<Vec<String>>,
    pub acknowledged: RefCell<HashSet<String>>,
    pub today_checks: RefCell<HashMap<String, glib::WeakRef<gtk::CheckButton>>>,
}

pub(super) struct Bookmark {
    view: String,
    saved: Option<usize>,
    query: String,
    caret: i32,
    sort: u32,
    selected: Vec<Place>,
    anchor: Option<(Place, f64)>,
    index: i32,
    scroll: f64,
    search_focus: bool,
    folded: HashSet<String>,
    collapsed: HashSet<String>,
    month: Date,
    review: Option<String>,
}

impl TaskWindow {
    pub(super) fn focus_selection(&self) {
        if let Some(row) = self.list.selected_rows().first() {
            row.grab_focus();
        }
    }
    pub(super) fn selection_changed(self: &Rc<Self>) {
        if self.dirty.get() || self.busy.get() {
            self.rebuilding.set(true);
            self.list.unselect_all();
            for &n in self.positions.locked.borrow().iter() {
                if let Some(row) = self.list.row_at_index(n) {
                    self.list.select_row(Some(&row));
                }
            }
            self.rebuilding.set(false);
            self.say("Save or cancel before selecting another task.");
            return;
        }
        self.remember_selection();
        self.inspect();
    }
    pub(super) fn remember_selection(&self) {
        self.positions
            .locked
            .replace(self.list.selected_rows().iter().map(|r| r.index()).collect());
    }
    pub(super) fn place(&self, row: &gtk::ListBoxRow) -> Option<Place> {
        self.positions.rows.borrow().get(row.index() as usize)?.clone()
    }
    pub(super) fn selected_places(&self) -> Vec<Place> {
        self.list.selected_rows().iter().filter_map(|r| self.place(r)).collect()
    }
    fn bookmark(&self) -> Bookmark {
        let scroll = self.scroll.vadjustment().value();
        let anchor = self
            .list
            .row_at_y(scroll as i32)
            .and_then(|r| Some((self.place(&r)?, scroll - f64::from(r.compute_bounds(&self.list)?.y()))));
        Bookmark {
            view: self.prefs.borrow().view.clone(),
            saved: self.saved_view.get(),
            query: self.search.text().into(),
            caret: self.search.position(),
            sort: self.sort.selected(),
            selected: self.selected_places(),
            anchor,
            scroll,
            index: self.list.selected_rows().first().map_or(0, |r| r.index()),
            search_focus: gtk::prelude::GtkWindowExt::focus(&self.window).is_some_and(|f| f.is_ancestor(&self.search)),
            folded: self.folded.borrow().clone(),
            collapsed: self.prefs.borrow().collapsed.clone(),
            month: self.month.get(),
            review: self.reviewing.borrow().clone(),
        }
    }
    pub(super) fn remember_workspace(&self) {
        let b = self.bookmark();
        if b.saved.is_none()
            && !b.selected.is_empty()
            && (matches!(b.view.as_str(), "Tags" | "Projects" | "Today" | "Upcoming")
                || b.view.starts_with("project:")
                || b.view.starts_with("tag:")
                || b.view.starts_with("folder:"))
        {
            self.positions.workspaces.borrow_mut().insert(b.view.clone(), b);
        }
    }
    pub(super) fn restore_workspace(&self) {
        let views = self.positions.workspaces.borrow();
        if self.saved_view.get().is_none()
            && let Some(b) = views.get(&self.prefs.borrow().view)
            && b.query == self.search.text()
        {
            self.restore_position(b, false);
        }
    }
    pub(super) fn jump(self: &Rc<Self>, view: String, id: &str) {
        if !self.ready() {
            return;
        }
        let b = self.bookmark();
        let mut history = self.positions.history.borrow_mut();
        if history.len() >= 32 {
            history.remove(0);
        }
        history.push(b);
        drop(history);
        self.saved_view.set(None);
        let m = self.model();
        let mut prefs = self.prefs.borrow_mut();
        prefs.view = view;
        let mut node = m.items.iter().position(|r| r.id() == id);
        while let Some(i) = node {
            prefs.collapsed.remove(&m.items[i].id());
            node = m.context[i].parent;
        }
        drop(prefs);
        self.search.set_text("");
        self.navigation();
        self.redraw(&[id.into()]);
        if let Some(row) = self.list.selected_rows().first() {
            row.grab_focus();
        }
        self.layout();
    }
    pub(super) fn show_project(self: &Rc<Self>) {
        let Some(i) = self.single() else { return };
        let m = self.model();
        let root = m.project_of(i);
        let view = root
            .map(|j| format!("project:{}", m.items[j].id()))
            .unwrap_or_else(|| m.items[i].task.binding.list.id.to_string());
        self.jump(view, &m.items[i].id());
    }
    pub(super) fn go_back(self: &Rc<Self>) {
        if !self.ready() {
            return;
        }
        if self.narrow.get() && self.detail_page.get() {
            return self.back();
        }
        let Some(b) = self.positions.history.borrow_mut().pop() else {
            return self.back();
        };
        self.saved_view
            .set(b.saved.filter(|&i| i < self.prefs.borrow().saved.len()));
        self.month.set(b.month);
        self.reviewing.replace(b.review.clone());
        self.folded.replace(b.folded.clone());
        self.prefs.borrow_mut().collapsed = b.collapsed.clone();
        self.prefs.borrow_mut().view = b.view.clone();
        self.search.set_text(&b.query);
        self.sort.set_selected(b.sort);
        self.navigation();
        self.redraw(&[]);
        self.restore_position(&b, true);
        self.layout();
    }
    fn restore_position(&self, b: &Bookmark, focus: bool) {
        let mut selected = vec![];
        let mut anchor = None;
        let mut nearest: Option<(bool, i32, i32)> = None;
        for (n, k) in self.positions.rows.borrow().iter().enumerate() {
            let Some(k) = k else { continue };
            let n = n as i32;
            if b.selected.contains(k) {
                selected.push(n)
            }
            if let Some((a, d)) = &b.anchor
                && a == k
            {
                anchor = Some((n, *d));
            }
            let distance = (
                b.selected.first().is_some_and(|s| s.group != k.group),
                (n - b.index).abs(),
                n,
            );
            if nearest.is_none_or(|j| distance < j) {
                nearest = Some(distance)
            }
        }
        let missing = !b.selected.is_empty() && selected.is_empty();
        if missing {
            selected.extend(nearest.map(|v| v.2));
        }
        if focus && b.search_focus {
            self.search.grab_focus();
            self.search.set_position(b.caret);
        } else if focus && let Some(row) = selected.first().and_then(|&n| self.list.row_at_index(n)) {
            row.grab_focus();
        }
        self.list.unselect_all();
        for n in selected {
            self.list.select_row(self.list.row_at_index(n).as_ref());
        }
        if missing {
            self.say(if nearest.is_some() {
                "The original task left this view. Showing the nearest remaining task."
            } else {
                "The original task left this view. No tasks remain."
            });
        }
        let scroll = b.scroll;
        let list = self.list.downgrade();
        let row = anchor.and_then(|(n, d)| self.list.row_at_index(n).map(|r| (r.downgrade(), d)));
        self.scroll.add_tick_callback(move |sc, _| {
            let Some(list) = list.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let y = if let Some((row, d)) = &row {
                let Some(r) = row.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if r.height() == 0 {
                    return glib::ControlFlow::Continue;
                }
                r.compute_bounds(&list).map_or(scroll, |b| f64::from(b.y()) + d)
            } else {
                scroll
            };
            sc.vadjustment().set_value(y);
            glib::ControlFlow::Break
        });
    }
}

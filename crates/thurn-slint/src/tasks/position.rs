//! Selection, workspaces and the way back.
use super::*;
use std::collections::{BTreeSet, HashMap};

// A task can occur under several tags and dates. Only changes use the bare
// task ID. Selection, cursor and scrolling belong to an occurrence.
#[derive(Clone, Default, PartialEq, Eq, Hash, Debug)]
pub(super) struct Place {
    pub id: String,
    pub group: String,
}

#[derive(Default)]
pub(super) struct Positions {
    pub rows: RefCell<Vec<Option<Place>>>,
    pub history: RefCell<Vec<Bookmark>>,
    workspaces: RefCell<HashMap<String, Bookmark>>,
    /// The navigation shows more in views with workspaces.
    pub workspace: Cell<bool>,
    /// Search text and order of the last draw.
    pub drawn: RefCell<(String, usize)>,
    pub drawn_view: RefCell<(String, Option<usize>)>,
    pub selected: RefCell<BTreeSet<usize>>,
    /// Row a Shift range starts from.
    pub anchor: Cell<usize>,
    unpin: RefCell<Option<thurn_app::runtime::Timer>>,
}

pub(super) struct Bookmark {
    view: String,
    saved: Option<usize>,
    query: String,
    sort: usize,
    selected: Vec<Place>,
    top: Option<(Place, f32)>,
    index: usize,
    search_focus: bool,
    folded: HashSet<String>,
    collapsed: HashSet<String>,
    month: Date,
    review: Option<String>,
}

impl TaskWindow {
    pub(super) fn focus_selection(&self) {
        let first = self.positions.selected.borrow().first().copied();
        if let Some(row) = first {
            self.set_cursor(row);
            self.window.invoke_focus_outline();
        }
    }

    pub(super) fn cursor(&self) -> Option<usize> {
        usize::try_from(self.window.global::<Outline>().get_cursor()).ok()
    }

    pub(super) fn set_cursor(&self, row: usize) {
        self.window.global::<Outline>().set_cursor(row as i32);
        self.window.invoke_show_row(row as i32);
    }

    /// The user picked these rows. False while an edit holds the selection.
    pub(super) fn select_rows(self: &Rc<Self>, rows: impl IntoIterator<Item = usize>) -> bool {
        let rows: BTreeSet<usize> = rows.into_iter().collect();
        if *self.positions.selected.borrow() == rows { return true; }
        if self.dirty.get() || self.busy.get() {
            self.say("Save or cancel before selecting another task.");
            return false;
        }
        self.mark_selected(rows);
        self.inspect();
        true
    }

    /// Show this selection. The form does not change.
    pub(super) fn mark_selected(&self, rows: BTreeSet<usize>) {
        use slint::Model as _;
        let old = self.positions.selected.replace(rows.clone());
        for &n in old.symmetric_difference(&rows) {
            if let Some(mut row) = self.rows.row_data(n) {
                row.selected = rows.contains(&n);
                self.rows.set_row_data(n, row);
            }
        }
    }

    pub(super) fn place(&self, row: usize) -> Option<Place> { self.positions.rows.borrow().get(row)?.clone() }

    pub(super) fn selected_places(&self) -> Vec<Place> {
        self.positions.selected.borrow().iter().filter_map(|&n| self.place(n)).collect()
    }

    /// First visible row and the hidden part of it.
    pub(super) fn top(&self) -> Option<(Place, f32)> {
        let outline = self.window.global::<Outline>();
        Some((self.place(usize::try_from(outline.get_top()).ok()?)?, outline.get_top_offset()))
    }

    /// Scroll until `row` is the first visible one again.
    pub(super) fn pin(self: &Rc<Self>, row: usize, offset: f32) {
        let outline = self.window.global::<Outline>();
        outline.set_pin(-1);
        self.window.invoke_show_row(row as i32);
        outline.set_pin_offset(offset);
        outline.set_pin(row as i32);
        // Later scrolling belongs to the user.
        let weak = Rc::downgrade(self);
        self.positions.unpin.replace(Some(thurn_app::runtime::after(Duration::from_millis(100), move || {
            if let Some(w) = weak.upgrade() { w.window.global::<Outline>().set_pin(-1); }
        })));
    }

    fn bookmark(&self) -> Bookmark {
        Bookmark {
            view: self.prefs.borrow().view.clone(),
            saved: self.saved_view.get(),
            query: self.search_text(),
            sort: self.sort(),
            selected: self.selected_places(),
            top: self.top(),
            index: self.positions.selected.borrow().first().copied().unwrap_or(0),
            search_focus: self.window.get_search_focus(),
            folded: self.folded.borrow().clone(),
            collapsed: self.prefs.borrow().collapsed.clone(),
            month: self.month.get(),
            review: self.reviewing.borrow().clone(),
        }
    }

    pub(super) fn remember_workspace(&self) {
        let b = self.bookmark();
        if b.saved.is_none() && !b.selected.is_empty()
            && (matches!(b.view.as_str(), "Tags" | "Projects" | "Today" | "Upcoming")
                || ["project:", "tag:", "folder:"].iter().any(|p| b.view.starts_with(p)))
        {
            self.positions.workspaces.borrow_mut().insert(b.view.clone(), b);
        }
    }

    pub(super) fn restore_workspace(self: &Rc<Self>) {
        if self.saved_view.get().is_some() { return; }
        let view = self.prefs.borrow().view.clone();
        let Some(b) = self.positions.workspaces.borrow_mut().remove(&view) else { return };
        if b.query == self.search_text() { self.restore_position(&b, false); }
        self.positions.workspaces.borrow_mut().insert(view, b);
    }

    pub(super) fn jump(self: &Rc<Self>, view: String, id: &str) {
        if !self.ready() { return; }
        let b = self.bookmark();
        {
            let mut history = self.positions.history.borrow_mut();
            if history.len() >= 32 { history.remove(0); }
            history.push(b);
        }
        self.saved_view.set(None);
        let m = self.model();
        {
            let mut prefs = self.prefs.borrow_mut();
            prefs.view = view;
            let mut node = m.items.iter().position(|r| r.id() == id);
            while let Some(i) = node {
                prefs.collapsed.remove(&m.items[i].id());
                node = m.context[i].parent;
            }
        }
        self.set_search("");
        self.navigation();
        self.redraw(&[id.into()]);
        self.focus_selection();
        self.layout();
    }

    pub(super) fn show_project(self: &Rc<Self>) {
        let Some(i) = self.single() else { return };
        let m = self.model();
        let view = m.project_of(i).map(|j| format!("project:{}", m.items[j].id()))
            .unwrap_or_else(|| m.items[i].task.binding.list.id.to_string());
        self.jump(view, &m.items[i].id());
    }

    pub(super) fn go_back(self: &Rc<Self>) {
        if !self.ready() { return; }
        if self.narrow.get() && self.detail_page.get() { return self.back(); }
        let Some(b) = self.positions.history.borrow_mut().pop() else { return self.back() };
        self.saved_view.set(b.saved.filter(|&i| i < self.prefs.borrow().saved.len()));
        self.month.set(b.month);
        self.reviewing.replace(b.review.clone());
        self.folded.replace(b.folded.clone());
        {
            let mut p = self.prefs.borrow_mut();
            p.collapsed = b.collapsed.clone();
            p.view = b.view.clone();
        }
        self.set_search(&b.query);
        self.set_sort(b.sort);
        self.navigation();
        self.redraw(&[]);
        self.restore_position(&b, true);
        self.layout();
    }

    fn restore_position(self: &Rc<Self>, b: &Bookmark, focus: bool) {
        let mut selected = BTreeSet::new();
        let mut top = None;
        let mut nearest: Option<(bool, usize, usize)> = None;
        for (n, k) in self.positions.rows.borrow().iter().enumerate() {
            let Some(k) = k else { continue };
            if b.selected.contains(k) { selected.insert(n); }
            if let Some((a, offset)) = &b.top && a == k { top = Some((n, *offset)); }
            let distance = (b.selected.first().is_some_and(|s| s.group != k.group), n.abs_diff(b.index), n);
            if nearest.is_none_or(|j| distance < j) { nearest = Some(distance); }
        }
        let missing = !b.selected.is_empty() && selected.is_empty();
        if missing { selected.extend(nearest.map(|v| v.2)); }
        let first = selected.first().copied();
        self.select_rows(selected);
        if let Some(row) = first { self.set_cursor(row); }
        if focus && b.search_focus {
            self.window.invoke_focus_search();
        } else if focus && first.is_some() {
            self.window.invoke_focus_outline();
        }
        if missing {
            self.say(if nearest.is_some() {
                "The original task left this view. Showing the nearest remaining task."
            } else {
                "The original task left this view. No tasks remain."
            });
        }
        if let Some((n, offset)) = top { self.pin(n, offset); }
    }
}

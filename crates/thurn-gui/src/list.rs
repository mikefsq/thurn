//! Message list with sortable columns, saved column widths, threaded and flat views, and
//! multiple selection.

mod item;
pub use item::*;
mod prepared;
pub(crate) use prepared::*;
mod arrivals;
mod build;
mod input;
use input::{CellTargets, register as with_context};
mod flat;
mod selection;
mod snippets;

use gtk::prelude::*;
use gtk::glib;
use thurn_core::store::{self, Row};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

// Resolve account identity once per folder, including account labels containing "/".
#[derive(Clone, PartialEq)]
pub(crate) struct Mailbox {
    pub name: String,
    pub account: String,
    pub color: Option<gtk::gdk::RGBA>,
}
pub(crate) type Mailboxes = HashMap<i64, Mailbox>;

/// Right click on a line: (its position, the widget clicked, x, y).
pub type ContextFn = Rc<RefCell<Option<Rc<dyn Fn(u32, &gtk::Widget, f64, f64)>>>>;

/// Dragging lines: given the dragged line's position, what to drag.
pub type DragFn = Rc<RefCell<Option<Rc<dyn Fn(u32) -> Option<gtk::gdk::ContentProvider>>>>>;

type SentFolders = Rc<RefCell<HashSet<i64>>>;

pub struct MessageList {
    #[cfg(test)]
    cell_targets: CellTargets,
    snippets: Rc<snippets::Snippets>,
    multiline: [gtk::ColumnViewColumn; 3],
    pub view: gtk::ColumnView,
    pub context: ContextFn,
    pub drag: DragFn,
    pub selection: gtk::MultiSelection,
    /// The column sorted by, and ascending.
    sort: Rc<std::cell::Cell<Option<(SortKey, bool)>>>,
    /// (key, column) in display order.
    pub columns: Vec<(&'static str, gtk::ColumnViewColumn)>,
    fit: resize::Fit,
    /// Shared by column and multiline cells, independently of the row cache.
    pub mailboxes: Rc<RefCell<Mailboxes>>,
    /// The tags: (keyword, color, name) in order (set by the window).
    pub tags: Tags,
    /// Folders of mail you sent (Sent, Drafts): Correspondents shows the recipients.
    pub sent_folders: SentFolders,
    /// A saved scroll position (request number, rows) that awaits layout.
    pending_scroll: Rc<std::cell::Cell<Option<(u64, f64)>>>,
    scroll_request: std::cell::Cell<u64>,
}

/// The tags: (keyword, color, name).
pub type Tags = Rc<RefCell<Vec<(String, String, String)>>>;

mod cells;
mod resize;
use cells::{Style, dim, label_column, mailbox_column, status_column, subject_column, unread};
mod row_object;
use row_object::{RowObject, bind_cell};
mod paged;
use paged::Paged;
use thurn_core::store::browse::{Browse, SortKey};

/// Materialize GTK objects on demand for visible rows. Replies occupy positions only while their
/// thread is expanded.
mod model;

/// The GTK selection controller and cell callbacks outlive individual folders.
/// Always resolve their current model, including after a cached folder swap.
fn current_model(selection: &gtk::MultiSelection) -> model::RowModel {
    selection.model().unwrap().downcast().unwrap()
}

pub(super) struct SavedView {
    model: model::RowModel,
    selected: gtk::Bitset,
    scroll_rows: f64,
}

impl SavedView {
    pub(super) fn available(&self) -> bool {
        self.model.paged().as_ref().is_none_or(|page| page.index.order_available())
    }
}

impl MessageList {
    pub(super) fn set_mailboxes(&self, next: Mailboxes) {
        let old = self.mailboxes.replace(next);
        if old != *self.mailboxes.borrow() {
            self.lines().refresh_labels();
        }
    }

    fn lines(&self) -> model::RowModel {
        current_model(&self.selection)
    }

    // Store the top row plus its fractional offset. Row heights change with
    // the layout, even for folders parked in the cache.
    fn scroll_rows(&self) -> f64 {
        self.view.vadjustment().map_or(0.0, |a| a.value() * self.lines().len() as f64 / a.upper().max(1.0))
    }

    pub(super) fn set_multiline(&self, on: bool, visible: impl Fn(&str) -> bool) {
        let offset = self.scroll_rows();
        if on { self.view.add_css_class("multiline"); }
        else { self.view.remove_css_class("multiline"); }
        self.view.set_reorderable(!on);
        self.view.set_show_column_separators(!on);
        if let Some(header) = self.view.first_child() { header.set_visible(!on); }
        for c in &self.multiline { c.set_visible(on); }
        for (key, c) in &self.columns { c.set_visible(!on && visible(key)); }
        if self.view.is_mapped() { self.restore_scroll_rows(&self.lines(), offset); }
    }

    pub(super) fn save_view(&self) -> SavedView {
        let model = self.lines();
        model.park();
        SavedView {
            model,
            selected: self.selection.selection().copy(),
            scroll_rows: self.scroll_rows(),
        }
    }

    pub(super) fn switch_view(&self, saved: Option<SavedView>, restore_position: bool) {
        // Replacing two nonempty models in one signal makes GTK look for
        // relocated objects across the entire new folder. Detaching first
        // keeps materialization limited to the visible rows.
        self.pending_scroll.set(None);
        self.selection.set_model(Some(&model::RowModel::new()));
        let Some(saved) = saved else { return };
        self.selection.set_model(Some(&saved.model));
        if !restore_position { return; }
        self.selection.set_selection(&saved.selected, &saved.selected);
        self.restore_scroll_rows(&saved.model, saved.scroll_rows);
    }

    // Wait for the new adjustment bounds and ignore superseded switches.
    fn restore_scroll_rows(&self, model: &model::RowModel, offset: f64) {
        let view = self.view.downgrade();
        let selection = self.selection.downgrade();
        let model = model.downgrade();
        // Tick callbacks run before layout. Wait for one allocation with
        // this model so the new upper bound doesn't clamp the value to zero.
        let allocated = std::cell::Cell::new(false);
        let pending = self.pending_scroll.clone();
        let request = self.scroll_request.get() + 1;
        self.scroll_request.set(request);
        pending.set(Some((request, offset)));
        self.view.add_tick_callback(move |_, _| {
            if pending.get().is_none_or(|(latest, _)| latest != request) { return glib::ControlFlow::Break; }
            if !allocated.replace(true) { return glib::ControlFlow::Continue; }
            pending.set(None);
            if let (Some(v), Some(sel), Some(m)) = (view.upgrade(), selection.upgrade(), model.upgrade())
                && current_model(&sel) == m
                && let Some(a) = v.vadjustment()
            {
                a.set_value((offset * a.upper() / m.len().max(1) as f64).round());
            }
            glib::ControlFlow::Break
        });
    }

    /// The header was clicked: sort by that column (or back to newest first).
    pub fn sort_changed(&self) {
        let key = self.view.sorter().and_downcast::<gtk::ColumnViewSorter>().and_then(|s| {
            let col = s.primary_sort_column()?;
            let key = self.columns.iter().find(|(_, c)| *c == col).and_then(|(k, _)| sort_key(k))?;
            Some((key, s.primary_sort_order() == gtk::SortType::Ascending))
        });
        if self.sort.get() == key {
            return;
        }
        self.sort.set(key);
        if self.is_paged() {
            return;
        }
        let keep = self.selection_ids(false).unwrap_or_default();
        self.sort_roots();
        self.select_ids(&keep);
    }

    pub fn column(&self, key: &str) -> Option<&gtk::ColumnViewColumn> {
        self.columns.iter().find(|(k, _)| *k == key).map(|(_, c)| c)
    }

    pub(super) fn sort_order(&self) -> Option<(SortKey, bool)> {
        self.sort.get()
    }

    pub(super) fn finish_opening(&self, mut rows: PreparedRows, keep: &[i64]) -> PreparedRows {
        let model = self.lines();
        if !self.is_paged() && model.kids().is_empty()
            && model.len() <= thurn_core::store::browse::OPENING_SIZE
            && let Some(page) = rows.page.take()
        {
            let old = model.promote(page);
            if !self.selected_all().iter().map(|row| row.id).eq(keep.iter().copied()) {
                self.select_ids(keep);
            }
            return old;
        }
        self.install(rows, keep)
    }

    pub(super) fn install(&self, rows: PreparedRows, keep: &[i64]) -> PreparedRows {
        // Searches are re-evaluated against SQLite. A flag change often leaves the
        // exact same result set, so keep the live GTK rows and scroll adjustment.
        if rows.page.is_none() && rows.kids.is_empty() && !self.is_paged() && self.lines().kids().is_empty() {
            let model = self.lines();
            let old = model.lines();
            if old.len() == rows.roots.len() && old.iter().zip(&rows.roots).all(|(a, b)| a.row.id == b.row.id) {
                let changed: Vec<_> = old.iter().zip(rows.roots).enumerate()
                    .filter_map(|(pos, (a, b))| (a != &b).then_some((pos, b))).collect();
                drop(old);
                for (pos, item) in changed { self.lines().replace(pos, item); }
                return PreparedRows::default();
            }
        }
        let mut page = rows.page;
        if let Some(next) = page.as_mut()
            && let Some(previous) = self.lines().paged().as_ref()
        {
            next.restore_open(previous);
        }
        // The opening list can already be scrolled when the full index arrives.
        let anchor = self.view.vadjustment()
            .filter(|a| a.value() > 0.0 && a.upper() > 0.0)
            .and_then(|a| self.lines().line((a.value() / a.upper() * self.len() as f64) as usize))
            .map(|item| item.row.id);
        let old = self.lines().set_all(rows.roots, rows.kids, page);
        self.select_ids(keep);
        if let Some(pos) = anchor.and_then(|id| match self.lines().place(id)? {
            model::Place::Reply(root, _, None) => self.lines().line_of(root).map(|p| p as u32),
            _ => self.line_for(id, false),
        }) {
            self.view.scroll_to(pos, None, gtk::ListScrollFlags::empty(), None);
        }
        old
    }

    pub(super) fn uses_shared_order(&self) -> bool {
        self.lines().paged().as_ref().is_some_and(|p| p.index.uses_shared_order())
    }

    pub(super) fn is_paged(&self) -> bool {
        self.lines().paged().is_some()
    }
    pub(super) fn contains_id(&self, id: i64) -> bool {
        self.lines().place(id).is_some()
    }
    /// Messages in the list, in folded threads too.
    pub fn total(&self) -> usize {
        if let Some(p) = self.lines().paged().as_ref() {
            return p.index.messages;
        }
        let model = self.lines();
        let kids = model.kids();
        let alone = self.lines().lines().iter().filter(|i| i.depth == 0 && !kids.contains_key(&i.row.id)).count();
        alone + kids.values().map(Vec::len).sum::<usize>()
    }

    /// Lines showing (open threads' replies included).
    pub fn len(&self) -> u32 {
        self.lines().len() as u32
    }

}

#[cfg(test)]
pub(crate) mod tests;

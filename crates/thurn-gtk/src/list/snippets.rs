//! Keep excerpts only on recycled list cells. Coalesce binds and scrolling into
//! one SQLite lookup, and defer work on old Maildirs until the viewport rests.
use gtk::{gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::{Rc, Weak},
    time::Duration,
};
use thurn_base::Paths;
use thurn_store::store::Store;

#[derive(Default)]
pub(super) struct Snippets {
    lines: Cell<u32>,
    paths: RefCell<Option<Paths>>,
    cells: RefCell<Vec<Weak<Excerpt>>>,
    scroll: glib::WeakRef<gtk::ScrolledWindow>,
    generation: Cell<u64>,
    queued: Cell<bool>,
    #[cfg(test)]
    reads: Cell<usize>,
}

pub(super) struct Excerpt {
    pub widget: gtk::Inscription,
    id: Cell<Option<i64>>,
    row: glib::WeakRef<gtk::ListItem>,
    owner: Weak<Snippets>,
}

impl Excerpt {
    fn resize(&self, n: u32) {
        self.widget.set_min_lines(n.max(1));
        self.widget.set_nat_lines(n.max(1));
        self.widget.set_visible(n > 0);
        if n == 0 {
            self.widget.set_text(None);
        }
    }

    pub fn bind(&self, id: Option<i64>) {
        if self.id.replace(id) != id {
            self.widget.set_text(None);
            if self.widget.is_mapped()
                && let Some(owner) = self.owner.upgrade()
            {
                owner.schedule();
            }
        }
    }
}

impl Snippets {
    pub fn attach(self: &Rc<Self>, scroll: &gtk::ScrolledWindow) {
        self.scroll.set(Some(scroll));
        let weak = Rc::downgrade(self);
        scroll.vadjustment().connect_value_changed(move |_| {
            if let Some(s) = weak.upgrade() {
                s.schedule();
            }
        });
    }

    pub fn cell(self: &Rc<Self>, row: &gtk::ListItem) -> Rc<Excerpt> {
        let widget = gtk::Inscription::builder()
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .text_overflow(gtk::InscriptionOverflow::EllipsizeEnd)
            .xalign(0.)
            .yalign(0.)
            .hexpand(true)
            .css_classes(["dim"])
            .build();
        let owner = Rc::downgrade(self);
        let weak = owner.clone();
        widget.connect_map(move |_| {
            if let Some(s) = weak.upgrade() {
                s.schedule();
            }
        });
        let cell = Rc::new(Excerpt {
            widget,
            id: Cell::new(None),
            row: row.downgrade(),
            owner,
        });
        cell.resize(self.lines.get());
        let mut cells = self.cells.borrow_mut();
        if cells.len().is_multiple_of(64) {
            cells.retain(|c| c.strong_count() > 0);
        }
        cells.push(Rc::downgrade(&cell));
        cell
    }

    fn cells(&self) -> Vec<Rc<Excerpt>> {
        let mut cells = self.cells.borrow_mut();
        cells.retain(|c| c.strong_count() > 0);
        cells.iter().filter_map(Weak::upgrade).collect()
    }

    pub fn configure(self: &Rc<Self>, paths: &Paths, n: u32) {
        if self.lines.replace(n) == n {
            return;
        }
        self.paths.replace((n > 0).then(|| paths.clone()));
        for c in self.cells() {
            c.resize(n);
        }
        self.schedule();
    }

    fn apply(&self, texts: &HashMap<i64, String>) {
        for c in self.cells() {
            if let Some(text) = c.id.get().and_then(|id| texts.get(&id)) {
                c.widget.set_text(Some(text));
            }
        }
    }

    fn schedule(self: &Rc<Self>) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if self.lines.get() == 0 || self.queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            glib::timeout_future(Duration::from_millis(45)).await;
            if let Some(s) = weak.upgrade() {
                s.queued.set(false);
                s.load_visible().await;
            }
        });
    }

    async fn load_visible(&self) {
        let Some(paths) = self.paths.borrow().clone() else {
            return;
        };
        let (ids, mut missing) = self.pending();
        if ids.is_empty() {
            return;
        }
        #[cfg(test)]
        self.reads.set(self.reads.get() + 1);
        let generation = self.generation.get();
        let Ok(Ok((texts, missing))) = gio::spawn_blocking(move || {
            let texts = Store::open_reader(&paths)?.snippets(&ids)?;
            missing.retain(|id| !texts.contains_key(id));
            anyhow::Ok((texts, missing))
        })
        .await
        else {
            return;
        };
        if self.lines.get() == 0 {
            return;
        }
        self.apply(&texts);
        if missing.is_empty() || generation != self.generation.get() {
            return;
        }
        glib::timeout_future(Duration::from_millis(900)).await;
        for batch in missing.chunks(12) {
            if generation != self.generation.get()
                || !self.scroll.upgrade().is_some_and(|v| v.is_mapped())
            {
                break;
            }
            let Some(paths) = self.paths.borrow().clone() else {
                break;
            };
            let ids = batch.to_vec();
            let Ok(Ok(texts)) =
                gio::spawn_blocking(move || Store::open_browser(&paths)?.backfill_snippets(&ids))
                    .await
            else {
                break;
            };
            if self.lines.get() > 0 {
                self.apply(&texts);
            }
        }
    }

    // Reuse the GTK list's existing buffer of bound rows. When a visible
    // excerpt is missing, read its neighbors in the same SQLite statement.
    // Only the visible subset may ever cause a Maildir read.
    fn pending(&self) -> (Vec<i64>, Vec<i64>) {
        let Some(scroll) = self.scroll.upgrade() else {
            return Default::default();
        };
        let mut visible = Vec::new();
        let mut nearby = Vec::new();
        let mut first = u32::MAX;
        let mut last = 0;
        for c in self.cells() {
            if c.widget.text().is_some() {
                continue;
            }
            let (Some(id), Some(row)) = (c.id.get(), c.row.upgrade()) else {
                continue;
            };
            let pos = row.position();
            if pos == gtk::INVALID_LIST_POSITION {
                continue;
            }
            if c.widget.is_mapped()
                && c.widget
                    .compute_bounds(&scroll)
                    .is_some_and(|b| b.y() < scroll.height() as f32 && b.y() + b.height() > 0.)
            {
                first = first.min(pos);
                last = last.max(pos);
                visible.push(id);
            } else {
                nearby.push((pos, id));
            }
        }
        if visible.is_empty() {
            return Default::default();
        }
        let range = first.saturating_sub(24)..=last.saturating_add(24);
        let mut ids = visible.clone();
        ids.extend(
            nearby
                .into_iter()
                .filter(|(p, _)| range.contains(p))
                .map(|(_, id)| id),
        );
        ids.sort_unstable();
        ids.dedup();
        (ids, visible)
    }
}

impl super::MessageList {
    pub(crate) fn snippets_for_layout(&self, paths: &Paths, n: u32) {
        self.snippets.configure(paths, n);
    }

    pub(crate) fn set_preview_lines(&self, paths: &Paths, n: u32) {
        let offset = self.scroll_rows();
        self.snippets.configure(paths, n);
        if self.view.is_mapped() {
            self.restore_scroll_rows(&self.lines(), offset);
        }
    }

    #[cfg(all(test, target_os = "linux", feature = "blitz"))]
    pub(crate) fn snippet_reads(&self) -> usize {
        self.snippets.reads.get()
    }

    #[cfg(test)]
    pub(crate) fn excerpt(&self, id: i64) -> Option<(u32, String)> {
        self.snippets
            .cells()
            .iter()
            .find(|c| c.id.get() == Some(id) && c.widget.is_mapped())
            .and_then(|c| Some((c.widget.min_lines(), c.widget.text()?.into())))
    }
}

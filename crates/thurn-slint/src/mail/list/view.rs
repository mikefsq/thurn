//! Slint model over the rows of the open mailbox. Only rows on screen are ever built.
use super::{area::MessageRow, bridge, cells::Look, rows::{Changes, Rows}, snippets, state};
use crate::Gui;
use slint::{Model, ModelNotify, ModelRc, ModelTracker, SharedString};
use std::{cell::RefCell, collections::HashMap, ops::Range, rc::{Rc, Weak}, sync::{Arc, atomic::Ordering}};
use thurn_app::{config::Config, jobs, mailbox::list::Load, runtime};

/// Rows scrolled off the top that still count as reading the newest mail.
const NEAR_TOP: f64 = 3.;
/// Rows around the visible ones that keep their row elements.
const MARGIN: usize = 8;

#[derive(Default)]
pub struct State {
    rows: RefCell<Rows>,
    model: RefCell<Rc<ModelNotify>>,
    look: RefCell<Look>,
    /// Configuration behind the tags in `look`.
    cfg: RefCell<Option<Arc<Config>>>,
    pub excerpts: RefCell<HashMap<i64, SharedString>>,
}

/// A new handle makes the list forget its scroll anchor.
struct Handle { gui: Weak<Gui>, notify: Rc<ModelNotify> }

impl Model for Handle {
    type Data = MessageRow;

    fn row_count(&self) -> usize { self.gui.upgrade().map_or(0, |g| rows(&g).borrow().len()) }

    fn row_data(&self, pos: usize) -> Option<MessageRow> {
        let gui = self.gui.upgrade()?;
        let (item, load, selected, current) = {
            let mut rows = rows(&gui).borrow_mut();
            if pos >= rows.len() { return None; }
            let (item, load) = rows.display(pos);
            (item, load, rows.selected.contains(pos), rows.cursor == pos)
        };
        if let Some(load) = load { fetch(&gui, load); }
        let mut row = item.map_or_else(MessageRow::default, |i| {
            refresh_tags(&gui);
            let excerpt = state(&gui).view.excerpts.borrow().get(&i.row.id).cloned();
            if excerpt.is_none() && i.row.has_body { snippets::wanted(&gui); }
            state(&gui).view.look.borrow().cell(&i, excerpt.unwrap_or_default())
        });
        (row.selected, row.current) = (selected, current);
        Some(row)
    }

    fn model_tracker(&self) -> &dyn ModelTracker { &*self.notify }
}

pub fn rows(gui: &Gui) -> &RefCell<Rows> { &state(gui).view.rows }

pub fn look(gui: &Gui) -> &RefCell<Look> { &state(gui).view.look }

fn refresh_tags(gui: &Gui) {
    let (cfg, view) = (gui.cfg(), &state(gui).view);
    if view.cfg.borrow().as_ref().is_some_and(|old| Arc::ptr_eq(old, &cfg)) { return; }
    view.look.borrow_mut().tags = cfg.tags().iter().map(|t| (t.keyword(), super::cells::color(&t.color), t.name.clone())).collect();
    view.cfg.replace(Some(cfg));
}

/// Scroll position and pane height, in rows.
fn place(gui: &Gui) -> (f64, f64) {
    bridge(gui, |m| {
        let row = f64::from(m.get_row_height()).max(1.);
        ((-f64::from(m.get_scroll_y()) / row).max(0.), f64::from(m.get_height()) / row)
    })
}

pub fn top(gui: &Gui) -> f64 { place(gui).0 }

pub fn visible(gui: &Gui) -> Range<usize> {
    let (top, height) = place(gui);
    let len = rows(gui).borrow().len();
    (top as usize).min(len)..((top + height).ceil() as usize).min(len)
}

pub fn scroll_to(gui: &Gui, top: f64) {
    let height = place(gui).1;
    let end = (rows(gui).borrow().len() as f64 - height).max(0.);
    bridge(gui, |m| m.set_scroll_y((-top.clamp(0., end) * f64::from(m.get_row_height())) as f32));
}

/// Scroll as little as possible.
pub fn show_row(gui: &Gui, pos: usize) {
    let (top, height) = place(gui);
    let pos = pos as f64;
    if pos < top { scroll_to(gui, pos); } else if pos + 1. > top + height { scroll_to(gui, pos + 1. - height); }
}

/// Show other rows from `top` on. Returns the old ones, parked.
pub fn swap(gui: &Gui, next: Rows, top: f64) -> Rows {
    let at = self::top(gui);
    let mut old = rows(gui).replace(next);
    rows(gui).borrow_mut().changes = Changes::default();
    old.top = at;
    old.park();
    renew(gui);
    scroll_to(gui, top);
    old
}

pub fn renew(gui: &Gui) {
    let notify = Rc::new(ModelNotify::default());
    state(gui).view.model.replace(notify.clone());
    let model = ModelRc::new(Handle { gui: gui.weak(), notify });
    bridge(gui, |m| m.set_rows(model));
}

/// Change rows or selection. Rows on screen stay in place, except that `arrivals` come into view near the top.
pub fn edit<T>(gui: &Gui, arrivals: bool, call: impl FnOnce(&mut Rows) -> T) -> T {
    let (top, height) = place(gui);
    let first = top as usize;
    let (out, changes, before, len, to) = {
        let mut rows = rows(gui).borrow_mut();
        let before = rows.len();
        let anchor = if top > 0. { rows.peek(first).map(|i| i.row.id) } else { None };
        let roots: Vec<_> = if arrivals && top <= NEAR_TOP {
            (0..=first).filter_map(|p| rows.peek(p).filter(|i| i.depth == 0).map(|i| (i.row.id, p))).collect()
        } else { vec![] };
        let out = call(&mut rows);
        let changes = std::mem::take(&mut rows.changes);
        let mut pos = Some(first);
        for &(start, removed, added) in &changes.splices {
            let (start, removed, added) = (start as usize, removed as usize, added as usize);
            pos = pos.and_then(|p| if p < start { Some(p) } else { (p >= start + removed).then(|| p - removed + added) });
        }
        if changes.all { pos = None; }
        // Newer mail moved a conversation down, or replaced its summary row.
        let arrived = roots.iter().any(|&(id, p)| if rows.folded(id) { p == 0 } else { rows.nearest(id).is_some_and(|now| now > p) });
        let to = if top == 0. || arrived { 0. } else {
            pos.or_else(|| anchor.and_then(|id| rows.nearest(id))).map_or(top, |p| p as f64 + top.fract())
        };
        (out, changes, before, rows.len(), to)
    };
    let seen = first.saturating_sub(MARGIN)..(top + height).ceil() as usize + MARGIN;
    let model = state(gui).view.model.borrow().clone();
    if !changes.all && changes.splices.is_empty() {
        for r in changes.dirty.ranges() {
            for p in r.start.max(seen.start)..r.end.min(seen.end) { model.row_changed(p); }
        }
        return out;
    }
    if len >= before || len >= seen.end {
        // Row elements stay and get new data, so a press on one still ends in a click.
        if len > before { model.row_added(before, len - before); }
        if len < before { model.row_removed(len, before - len); }
        for p in seen.start..seen.end.min(len) { model.row_changed(p); }
    } else {
        renew(gui);
    }
    if to != top || len < before { scroll_to(gui, to); }
    out
}

/// Read a page off the main thread. A page that scrolled away meanwhile is not worth reading.
fn fetch(gui: &Gui, load: Load) {
    let (weak, base, flag) = (gui.weak(), load.base, load.cancel.clone());
    runtime::spawn(async move {
        let Some(g) = weak.upgrade() else { return };
        let seen = visible(&g);
        let near = seen.start.saturating_sub(2 * thurn_app::mailbox::list::PAGE)..seen.end + 2 * thurn_app::mailbox::list::PAGE;
        if base >= near.end || base + thurn_app::mailbox::list::PAGE <= near.start {
            return rows(&g).borrow_mut().abandon(base, &flag);
        }
        drop(g);
        let page = jobs::work("list", move || load.run()).await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
        let Some(g) = weak.upgrade() else { return };
        if let Err(e) = &page && !flag.load(Ordering::Relaxed) { log::warn!("Loading message rows: {e:#}"); }
        let waiting = super::preview_row(&g).is_none();
        edit(&g, false, |r| r.finish(base, &flag, page));
        // A selected row can get its header only now.
        if waiting && super::selected_count(&g) > 0 && super::preview_row(&g).is_some() { super::show(&g, false); }
        // Another change cancelled this read while its rows are on screen.
        if flag.load(Ordering::Relaxed) { repaint(&g); }
    });
}

/// Build the rows on screen again, after names, colours or excerpts changed.
pub fn repaint(gui: &Gui) {
    let seen = visible(gui);
    edit(gui, false, |r| r.repaint(seen));
}

pub fn scrolled(gui: &Gui) {
    gui.engine.browsed();
    snippets::schedule(gui);
}

//! Body previews of rows on screen. Bursts of scrolling cost one read, old Maildirs wait until the list rests.
use super::{state, view};
use crate::Gui;
use std::{cell::Cell, collections::HashMap, time::Duration};
use thurn_app::{jobs, runtime};
use thurn_store::store::Store;

const BURST: Duration = Duration::from_millis(45);
const REST: Duration = Duration::from_millis(900);
/// Rows around the visible ones that share a read.
const NEAR: usize = 24;

#[derive(Default)]
pub struct State {
    generation: Cell<u64>,
    queued: Cell<bool>,
}

fn on(gui: &Gui) -> bool {
    let layout = gui.state.borrow().layout;
    layout.multiline && layout.preview_lines > 0
}

/// A row without its excerpt came on screen.
pub fn wanted(gui: &Gui) { if !state(gui).snippets.queued.get() { schedule(gui); } }

pub fn schedule(gui: &Gui) {
    let s = &state(gui).snippets;
    s.generation.set(s.generation.get().wrapping_add(1));
    if !on(gui) || s.queued.replace(true) { return; }
    let weak = gui.weak();
    runtime::spawn(async move {
        runtime::sleep(BURST).await;
        let Some(g) = weak.upgrade() else { return };
        state(&g).snippets.queued.set(false);
        let (ids, mut missing) = missing(&g);
        if missing.is_empty() { return; }
        let generation = state(&g).snippets.generation.get();
        let paths = g.paths.clone();
        drop(g);
        let found = jobs::work("snippets", {
            let paths = paths.clone();
            move || Store::open_reader(&paths)?.snippets(&ids)
        }).await;
        let (Some(g), Ok(Ok(texts))) = (weak.upgrade(), found) else { return };
        missing.retain(|id| !texts.contains_key(id));
        show(&g, texts);
        drop(g);
        if missing.is_empty() { return; }
        runtime::sleep(REST).await;
        for batch in missing.chunks(12) {
            let current = weak.upgrade().is_some_and(|g| on(&g) && state(&g).snippets.generation.get() == generation
                && g.main_frame().is_some_and(|f| f.visible()));
            if !current { return; }
            let (paths, ids) = (paths.clone(), batch.to_vec());
            let Ok(Ok(texts)) = jobs::work("snippets", move || Store::open_browser(&paths)?.backfill_snippets(&ids)).await else { return };
            if let Some(g) = weak.upgrade() { show(&g, texts); }
        }
    });
}

/// Rows near the screen without an excerpt, and the ones on screen.
fn missing(gui: &Gui) -> (Vec<i64>, Vec<i64>) {
    let seen = view::visible(gui);
    let known = state(gui).view.excerpts.borrow();
    let mut rows = view::rows(gui).borrow_mut();
    let mut need = |range: std::ops::Range<usize>| -> Vec<i64> {
        range.filter_map(|p| rows.peek(p)).map(|i| i.row).filter(|r| r.has_body && !known.contains_key(&r.id)).map(|r| r.id).collect()
    };
    let missing = need(seen.clone());
    (if missing.is_empty() { vec![] } else { need(seen.start.saturating_sub(NEAR)..seen.end + NEAR) }, missing)
}

fn show(gui: &Gui, texts: HashMap<i64, String>) {
    if texts.is_empty() { return; }
    {
        let mut known = state(gui).view.excerpts.borrow_mut();
        // Texts far from the screen are cheap to read again.
        if known.len() > 1000 { known.clear(); }
        known.extend(texts.into_iter().map(|(id, text)| (id, text.into())));
    }
    view::repaint(gui);
}

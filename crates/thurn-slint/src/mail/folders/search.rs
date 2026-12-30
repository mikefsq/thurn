//! Search box, filter toggles and completion of the term at the caret.
use super::{Folders, bridge, next, saved, state};
use crate::{Gui, ui::mail::SearchHint};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::{cell::{Cell, RefCell}, ops::Range, rc::Rc, time::Duration};
use thurn_app::{jobs, mailbox::hints::{self, Hint}, runtime};

/// Search terms of the filter toggles, in screen order.
const TERMS: [&str; 4] = ["is:unread", "is:flagged", "has:attachment", "is:suspicious"];
/// Pause after the last key before the list loads.
const PAUSE: Duration = Duration::from_millis(150);

#[derive(Default)]
pub struct State {
    filters: Cell<[bool; TERMS.len()]>,
    /// Query of the last list load.
    applied: RefCell<Option<String>>,
    pause: RefCell<Option<runtime::Timer>>,
    hints: RefCell<Vec<Hint>>,
    /// Part of the text a hint replaces.
    range: RefCell<Range<usize>>,
    /// A late contact lookup must not replace newer hints.
    asked: Cell<u64>,
}

pub fn install(gui: &Rc<Gui>, f: &Folders<'_>) {
    let g = gui.weak();
    f.on_edited(move || if let Some(g) = g.upgrade() { edited(&g); });
    let g = gui.weak();
    f.on_toggle_filter(move |i| if let Some(g) = g.upgrade() {
        let mut on = state(&g).search.filters.get();
        on[i as usize] ^= true;
        set_filters(&g, on);
        saved::leave(&g);
        reload(&g);
    });
    let g = gui.weak();
    f.on_suggest(move |caret| if let Some(g) = g.upgrade() { suggest(&g, caret as usize); });
    let g = gui.weak();
    f.on_close_hints(move || if let Some(g) = g.upgrade() { close(&g); });
    let g = gui.weak();
    f.on_accept_hint(move |i| {
        let Some(g) = g.upgrade() else { return -2 };
        let Some(term) = state(&g).search.hints.borrow().get(i as usize).map(|h| h.term.clone()) else { return -2 };
        if matches!(term.as_str(), "on:" | "after:" | "before:") {
            ask_date(&g, &term);
            -1
        } else { apply(&g, &term) }
    });
    let g = gui.weak();
    f.on_apply_term(move |term| g.upgrade().map_or(-2, |g| apply(&g, &term)));
    gui.commands.add("find", |g, _| focus_search(g));
}

fn text(gui: &Gui) -> SharedString { gui.main_window().global::<Folders>().get_text() }

fn terms(gui: &Gui) -> impl Iterator<Item = &'static str> {
    TERMS.into_iter().zip(state(gui).search.filters.get()).filter(|(_, on)| *on).map(|(term, _)| term)
}

/// Search box, filter toggles and what the view itself limits to.
pub fn query(gui: &Gui) -> String { gui.search_query(&text(gui), terms(gui)) }

/// Search text and filters as one query to save.
pub fn typed(gui: &Gui) -> String {
    let mut query = text(gui).trim().to_owned();
    for term in terms(gui) {
        if !query.is_empty() { query.push(' '); }
        query.push_str(term);
    }
    query
}

/// Search text or a filter toggle narrows the list.
pub fn filtered(gui: &Gui) -> bool { !text(gui).trim().is_empty() || terms(gui).next().is_some() }

/// Empty search box, toggles off, then reload.
pub fn clear_filters(gui: &Gui) {
    saved::leave(gui);
    reset(gui);
    focus_search(gui);
    reload(gui);
}

pub fn focus_search(gui: &Gui) {
    let count = next(gui);
    bridge(gui, |f| f.set_grab_search(count));
}

/// Clear text and toggles without a reload.
pub fn reset(gui: &Gui) { set(gui, ""); }

/// Replace the whole search without a reload.
pub fn set(gui: &Gui, text: &str) {
    state(gui).search.pause.take();
    set_filters(gui, Default::default());
    bridge(gui, |f| f.set_text(text.into()));
    close(gui);
}

fn set_filters(gui: &Gui, on: [bool; TERMS.len()]) {
    state(gui).search.filters.set(on);
    bridge(gui, |f| {
        f.set_filters(ModelRc::new(VecModel::from(on.to_vec())));
        f.set_filter_count(on.iter().filter(|on| **on).count() as i32);
    });
}

/// Load the list for the current view and query.
pub fn reload(gui: &Gui) {
    state(gui).search.pause.take();
    state(gui).search.applied.replace(Some(query(gui)));
    crate::mail::reload_rows(gui);
}

/// Reload unless the list already shows this query.
pub fn reload_if_changed(gui: &Gui) {
    if state(gui).search.applied.borrow().as_ref() != Some(&query(gui)) { reload(gui); }
}

fn edited(gui: &Gui) {
    saved::leave(gui);
    if text(gui).is_empty() {
        state(gui).search.pause.take();
        return reload_if_changed(gui);
    }
    let g = gui.weak();
    state(gui).search.pause.replace(Some(runtime::after(PAUSE, move || if let Some(g) = g.upgrade() { reload_if_changed(&g); })));
}

fn close(gui: &Gui) {
    let s = &state(gui).search;
    s.asked.set(s.asked.get().wrapping_add(1));
    present(gui, Vec::new());
}

fn present(gui: &Gui, mut hints: Vec<Hint>) {
    hints.truncate(60);
    let rows: Vec<_> = hints.iter().map(|h| SearchHint {
        label: thurn_base::visible_text(&h.label).as_ref().into(), term: thurn_base::visible_text(&h.term).as_ref().into(),
    }).collect();
    let had = state(gui).search.hints.replace(hints).len();
    if had > 0 || !rows.is_empty() { bridge(gui, |f| f.set_hints(ModelRc::new(VecModel::from(rows)))); }
}

/// `caret` is a byte offset.
fn suggest(gui: &Gui, caret: usize) {
    let s = &state(gui).search;
    let q = text(gui);
    let position = q.get(..caret).map_or(0, |before| before.chars().count());
    let range = hints::current(&q, position as i32);
    let asked = s.asked.get().wrapping_add(1);
    s.asked.set(asked);
    s.range.replace(range.clone());
    let token = q[range.clone()].to_owned();
    let person = token.split_once(':').map(|(key, value)| (key.to_ascii_lowercase(), value.trim_matches('"').to_owned()))
        .filter(|(key, _)| matches!(key.as_str(), "from" | "from-address" | "to"));
    let Some((key, value)) = person else { return present(gui, hints::hints(gui, &token)) };
    present(gui, Vec::new());
    let (g, book) = (gui.weak(), gui.contacts.clone());
    runtime::spawn(async move {
        let found = match jobs::work("contacts", move || book.query(&value, 8)).await {
            Ok(Ok(found)) => found,
            Ok(Err(e)) => { log::warn!("search completion: {e:#}"); return }
            Err(_) => return,
        };
        let Some(g) = g.upgrade().filter(|g| state(g).search.asked.get() == asked) else { return };
        present(&g, found.into_iter().filter(|c| !c.email.is_empty() && !c.email.contains('"')).map(|c| Hint {
            term: format!("{key}:{}", hints::literal(&c.email)),
            label: c.name.unwrap_or(c.email),
        }).filter(|h| !h.term.eq_ignore_ascii_case(&token)).collect());
    });
}

/// Put the term into the text. Returns the new caret as a byte offset.
fn apply(gui: &Gui, term: &str) -> i32 {
    let q = text(gui);
    let range = state(gui).search.range.borrow().clone();
    if q.get(range.clone()).is_none() { close(gui); return -2; }
    let (text, caret) = hints::insert(&q, range, term);
    let caret = text.char_indices().nth(caret as usize).map_or(text.len(), |(i, _)| i);
    bridge(gui, |f| f.set_text(text.as_str().into()));
    edited(gui);
    if term.ends_with(':') { suggest(gui, caret); } else { close(gui); }
    caret as i32
}

/// Start the date form with the day already typed, or today.
fn ask_date(gui: &Gui, term: &str) {
    let q = text(gui);
    let typed = q.get(state(gui).search.range.borrow().clone())
        .and_then(|token| token.split_once(':')?.1.trim_matches('"').parse::<jiff::civil::Date>().ok());
    let day = typed.unwrap_or_else(|| jiff::ZonedDateTime::now().date());
    bridge(gui, |f| {
        f.set_date_mode(match term { "after:" => 1, "before:" => 2, _ => 0 });
        f.set_year(day.year().into());
        f.set_month(day.month().into());
        f.set_day(day.day().into());
    });
}

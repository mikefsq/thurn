//! Message list: rows, columns, selection, threads, drags and message commands.
use crate::{Gui, mail::{reader, shell}, screen, ui::mail as area};
use slint::ComponentHandle;
use std::{collections::HashSet, rc::Rc};
use thurn_app::ui_state::UiState;
use thurn_store::store::{Row, browse::SortKey};

mod cells;
mod columns;
pub mod commands;
mod load;
mod rows;
mod snippets;
mod spans;
#[cfg(test)]
mod tests;
#[cfg(all(test, target_os = "linux"))]
pub mod performance;
mod transfer;
mod view;

pub use commands::layout_changed;
#[cfg(test)]
pub use commands::select_all;
pub use load::{threading_changed, folders_changed, moves_finished, prefetch as prefetch_folder, refresh as refresh_rows, reload as reload_rows, stale as rows_stale, tick};

screen!(crate::ui::mail => FolderSourceWindow);

#[derive(Default)]
pub struct State {
    columns: columns::State,
    commands: commands::State,
    load: load::State,
    snippets: snippets::State,
    view: view::State,
}

fn state(gui: &Gui) -> &State { &gui.mail.list }

fn bridge<T>(gui: &Gui, call: impl FnOnce(area::Messages) -> T) -> T { call(gui.main_window().global::<area::Messages>()) }

pub fn install(gui: &Rc<Gui>) {
    gui.threaded.set(gui.state.borrow().threads);
    let weak = gui.weak();
    bridge(gui, |m| m.on_scrolled(move || if let Some(g) = weak.upgrade() { view::scrolled(&g); }));
    columns::install(gui);
    commands::install(gui);
    layout_changed(gui);
    view::renew(gui);
}

pub fn collect_state(gui: &Gui, saved: &mut UiState) {
    columns::collect_state(gui, saved);
    saved.threads = gui.threaded.get();
}

/// Tell the panes around the list what is selected now. `refresh` draws the same message again.
fn show(gui: &Gui, refresh: bool) { show_selection(gui, refresh, false); }

fn show_clicked(gui: &Gui) { show_selection(gui, false, true); }

fn show_selection(gui: &Gui, refresh: bool, clicked: bool) {
    commands::visited(gui);
    let label = match view::rows(gui).borrow_mut().scope() {
        (1, Some(t)) if t > 1 => format!("1 message selected · Select all {t} in conversation"),
        (n, Some(t)) if t > n => format!("{n} selected · Include {} more replies", t - n),
        (n, None) if n > 1 => format!("{n} selected · Select entire conversations"),
        _ => String::new(),
    };
    shell::set_scope(gui, &label);
    shell::selection_changed(gui);
    if clicked { reader::show_clicked(gui); } else { reader::show_selected(gui, refresh); }
}

/// Select one message, in its open thread, and scroll to it.
fn reveal(gui: &Gui, id: i64) {
    view::edit(gui, false, |r| r.select_ids(&[id]));
    let line = view::rows(gui).borrow().selected.first();
    if let Some(p) = line { view::show_row(gui, p); }
}

pub fn go_to(gui: &Gui, id: i64) {
    reveal(gui, id);
    show(gui, false);
}

/// Load the current view and end at this message.
pub fn open_at(gui: &Gui, id: i64) { load::load(gui, &[], Some(id)); }

/// The one selected message.
pub fn selected_row(gui: &Gui) -> Option<Row> { view::rows(gui).borrow_mut().single(true) }

/// Like `selected_row`, but None while its header loads.
pub fn preview_row(gui: &Gui) -> Option<Row> { view::rows(gui).borrow_mut().single(false) }

pub fn selected_count(gui: &Gui) -> usize { view::rows(gui).borrow_mut().scope().0 }

pub fn selected_ids(gui: &Gui) -> Vec<i64> {
    let ids = view::rows(gui).borrow().selection_ids(false);
    ids.unwrap_or_else(|e| { gui.set_status(&format!("{e:#}"), true); vec![] })
}

pub fn contains(gui: &Gui, id: i64) -> bool { view::rows(gui).borrow().contains(id) }

pub fn thread_of(gui: &Gui, id: i64) -> Vec<Row> { view::rows(gui).borrow().thread_of(id) }

/// Root message and size of a conversation.
pub fn thread_summary(gui: &Gui, id: i64) -> Option<(i64, usize)> { view::rows(gui).borrow().thread_summary(id) }

/// The previewed message and the rest of its thread, for the side bar.
pub fn conversation(gui: &Gui) -> Vec<Row> {
    let Some(row) = preview_row(gui) else { return vec![] };
    let mut rows = thread_of(gui, row.id);
    if !rows.iter().any(|r| r.id == row.id) { rows.push(row); }
    rows
}

pub fn row_changed(gui: &Gui, row: Row) { view::edit(gui, false, |r| r.update(&row)); }

pub fn priorities_changed(gui: &Gui) {
    let by_priority = !view::rows(gui).borrow().is_paged() && matches!(columns::sort(gui), Some((SortKey::Priority, _)));
    if by_priority { load::reload(gui); } else { load::refresh(gui); }
}

pub fn hide_rows(gui: &Gui, ids: &[i64]) { load::hide(gui, ids); }

/// Cached lists of these folders are wrong. None means every folder.
pub fn forget_views(gui: &Gui, folders: Option<&HashSet<i64>>) { load::forget(gui, folders); }

/// Tags or their colours changed in Settings.
pub fn tags_changed(gui: &Gui) { view::repaint(gui); }

pub fn focused(gui: &Gui) -> bool { bridge(gui, |m| m.get_focused()) }

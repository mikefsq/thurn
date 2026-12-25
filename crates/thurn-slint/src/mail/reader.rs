//! Message pane: headers, banners, body, attachments, invitation bar, find.
use crate::{Gui, mail::{list, message_window}, ui::mail::{MainWindow, MessageWindow, Reader}, windows::Frame};
use slint::{ComponentHandle, Global};
use std::{cell::OnceCell, rc::Rc, time::{Duration, Instant}};
use thurn_app::{config::view_choice, ui_state};
use thurn_store::store::{Row, SEEN};

mod files;
mod find;
mod invite;
mod links;
mod output;
#[cfg(feature = "blitz")]
mod page;
#[cfg(not(feature = "blitz"))]
#[path = "reader/page_off.rs"]
mod page;
mod pane;
#[cfg(feature = "blitz")]
mod pixels;
mod related;
#[cfg(feature = "tasks")]
mod tasks;
#[cfg(feature = "tasks")]
pub use tasks::{task_text, tasks_changed};
#[cfg(test)]
mod tests;
#[cfg(all(test, target_os = "linux", feature = "blitz", feature = "compose", feature = "calendar", feature = "contacts"))]
mod performance;

pub use files::save_all;
pub use output::{Output, show_source};
pub use pane::Pane;

#[derive(Default)]
pub struct State {
    pane: OnceCell<Rc<Pane>>,
    #[cfg(feature = "tasks")]
    links: tasks::Links,
}

fn main(gui: &Gui) -> Option<Rc<Pane>> { gui.mail.reader.pane.get().cloned() }

/// Main pane first, then every message window.
fn panes(gui: &Gui) -> Vec<Rc<Pane>> { main(gui).into_iter().chain(message_window::panes(gui)).collect() }

pub fn install(gui: &Rc<Gui>) {
    let Some(frame) = gui.main_frame() else { return };
    let ui = Global::<MainWindow>::as_weak(&gui.main_window().global::<Reader>()).upgrade().expect("main window");
    let _ = gui.mail.reader.pane.set(Pane::new(gui, &frame, ui, false, true));
    let c = &gui.commands;
    c.add("find-message", |g, _| if let Some(p) = main(g) { p.open_find(); });
    c.add("find-next", |g, _| if let Some(p) = main(g) { p.find_again(true); });
    c.add("find-prev", |g, _| if let Some(p) = main(g) { p.find_again(false); });
    c.add("links", |g, _| if let Some(p) = main(g).filter(|p| p.ready()) { p.open_links(); });
    c.add("browser", |g, _| if let Some(row) = list::selected_row(g) { g.view_row_in_browser(&row); });
    for (name, headers) in [("source", false), ("headers", true)] {
        c.add(name, move |g, _| {
            let (Some(row), Some(frame)) = (list::selected_row(g), g.main_frame()) else { return g.status("select one message first", false) };
            let id = row.id;
            show_source(g, &frame, row, headers, move |g| list::selected_row(g).is_some_and(|r| r.id == id));
        });
    }
    for (name, output) in [("print", Output::Print), ("export-pdf", Output::Pdf), ("save-messages", Output::Eml)] {
        c.add(name, move |g, _| {
            let subject = list::selected_row(g).map_or_else(|| "Messages".to_owned(), |r| r.subject);
            if let Some(frame) = g.main_frame() { g.output_messages(&frame, list::selected_ids(g), &subject, output); }
        });
    }
    c.add("save-attachments", |g, _| if let (Some(row), Some(frame)) = (list::selected_row(g), g.main_frame()) { save_all(g, &frame, row.id); });
}

fn visible(gui: &Gui) -> bool {
    gui.state.borrow().layout.pane != ui_state::Pane::Hidden && gui.main_frame().is_some_and(|f| f.visible())
}

/// List selection changed. Show that message, or an empty pane.
pub fn show_selected(gui: &Gui, refresh: bool) { show_selection(gui, refresh, false); }

/// A deliberate pointer selection need not wait for keyboard-repeat coalescing.
pub fn show_clicked(gui: &Gui) { show_selection(gui, false, true); }

fn show_selection(gui: &Gui, refresh: bool, clicked: bool) {
    let Some(p) = main(gui) else { return };
    if !visible(gui) { return; }
    let Some(row) = list::preview_row(gui) else {
        p.target.take();
        p.shown_at.set(None);
        let n = list::selected_count(gui);
        if n > 1 { return p.show_status(&format!("{n} messages selected")); }
        // The next selection may follow at once, or its headers still load.
        p.job.cancel();
        p.hold();
        if n == 1 { return; }
        let g = gui.weak();
        return thurn_app::runtime::spawn(async move {
            let Some(g) = g.upgrade() else { return };
            if list::selected_count(&g) == 0 && let Some(p) = main(&g) && visible(&g) { p.show_status("No message selected"); }
        });
    };
    let delay = if p.id() == Some(row.id) {
        if !refresh { return p.conversation_changed(gui); }
        Duration::ZERO
    } else {
        p.hold();
        p.arm_read.set(true);
        p.shown_at.set(None);
        p.choice.set(view_choice(gui.cfg().view.default));
        let delay = p.job.selection_delay(Instant::now());
        if clicked { Duration::ZERO } else { delay }
    };
    p.target.replace(Some(row));
    p.render(delay);
}

/// Text of a message arrived.
pub fn body_ready(gui: &Gui, id: i64) {
    for p in panes(gui) { p.invalidate_related(Some(id)); }
    if main(gui).is_some_and(|p| p.id() == Some(id)) { show_selected(gui, true); }
    message_window::refresh(gui, |row, conversation| row == id || conversation
        && list::thread_summary(gui, row).is_some_and(|(root, _)| list::thread_summary(gui, id).is_some_and(|(other, _)| other == root)));
}

pub fn refresh_message(gui: &Gui) { show_selected(gui, true); }

pub fn message_scanned(gui: &Gui, id: Option<i64>) {
    if let Some(id) = id { return body_ready(gui, id); }
    for p in panes(gui) { p.invalidate_related(None); }
    show_selected(gui, true);
    message_window::refresh(gui, |_, _| true);
}

/// The user marked messages. The delayed mark must not undo that.
pub fn read_state_set(gui: &Gui, ids: &[i64], changed: bool) {
    let main = main(gui).filter(|_| changed);
    for p in main.into_iter().chain(message_window::panes(gui)).filter(|p| p.id().is_some_and(|id| ids.contains(&id))) {
        p.arm_read.set(false);
        p.shown_at.set(None);
    }
}

pub fn tags_changed(gui: &Gui) {
    list::tags_changed(gui);
    if let (Some(p), Some(row)) = (main(gui), list::selected_row(gui)) { p.show_tags(gui, &row); }
}

pub fn calendar_synced(gui: &Gui) { for p in panes(gui) { p.refresh_invite(&gui.rc()); } }

pub fn vip_changed(gui: &Gui) { for p in panes(gui) { p.show_vip(gui); } }

/// View settings or account names changed.
pub fn configure(gui: &Gui) {
    for p in panes(gui) {
        p.configure(gui);
        if let Some(at) = p.shown_at.get() { gui.wake_at(at + gui.cfg().view.mark_read_delay()); }
    }
    message_window::retitle(gui);
}

/// Mark the shown message read after the delay from Settings. Returns the next due time.
pub fn tick(gui: &Gui) -> Option<Instant> {
    let delay = gui.cfg().view.mark_read_delay();
    let mut next = None;
    for p in panes(gui) {
        let Some(at) = p.shown_at.get() else { continue };
        if at + delay > Instant::now() {
            next = Some(next.map_or(at + delay, |n: Instant| n.min(at + delay)));
            continue;
        }
        p.shown_at.set(None);
        if !p.ready() || !p.window && !visible(gui) { continue; }
        let Some(old) = p.row() else { continue };
        if let Ok(Some(row)) = gui.store.row(old.id) && same(&row, &old) && row.flags & SEEN == 0 { gui.set_flags(vec![row], SEEN, true); }
    }
    next
}

/// The stored message is still the one a window shows.
pub fn same(a: &Row, b: &Row) -> bool { a.folder_id == b.folder_id && a.message_id == b.message_id }

/// Text size of message bodies changed.
pub fn set_zoom(gui: &Gui, zoom: f64) { for p in panes(gui) { p.set_zoom(zoom); } }

/// Reading pane shown or hidden, see `state.layout.pane`.
pub fn pane_changed(gui: &Gui) {
    if visible(gui) { return show_selected(gui, false); }
    let Some(p) = main(gui) else { return };
    p.target.take();
    p.shown_at.set(None);
    p.arm_read.set(false);
    p.show_status("No message selected");
}

/// The main window went away and the app runs on. No worker stays without a window.
pub fn hidden(gui: &Gui) {
    let Some(p) = main(gui) else { return };
    if p.shown_at.take().is_some() { p.arm_read.set(true); }
    p.show_status("");
}

/// None while the shown message loads, false when its text cannot be drawn. The package check asks.
pub fn drawn(gui: &Gui) -> Option<bool> {
    let p = main(gui)?;
    let ui = &p.ui;
    if !p.ready() { return ui.get_retry().then_some(false); }
    Some(ui.get_page() || ui.get_view() == "text")
}

/// Selected body text of the main reader, for a quote. None without a selection.
pub fn selected_text(gui: &Gui) -> Option<String> { main(gui)?.selected_text() }

/// Pane for a message window.
pub fn attach(gui: &Rc<Gui>, frame: &Rc<Frame>, window: &MessageWindow, conversation: bool) -> Rc<Pane> {
    let ui = Global::<MessageWindow>::as_weak(&window.global::<Reader>()).upgrade().expect("open window");
    Pane::new(gui, frame, ui, true, conversation)
}

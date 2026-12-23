//! Panes, dividers and window size.
use super::shell;
use crate::{Gui, mail::{list, reader}};
use slint::{ComponentHandle, LogicalSize};
use std::rc::Rc;
use thurn_app::ui_state::{Pane, UiState};

pub fn install(gui: &Rc<Gui>) {
    let (layout, size) = { let state = gui.state.borrow(); (state.layout, state.size) };
    let s = shell(gui);
    s.set_pane(layout.pane.name().into());
    s.set_folders_hidden(layout.folders_hidden);
    s.set_folder_width(layout.folder_width.unwrap_or(250) as f32);
    s.set_list_width(layout.width.unwrap_or(370) as f32);
    s.set_list_height(layout.height.unwrap_or(330) as f32);
    let (width, height) = size.filter(|(w, h)| *w > 0 && *h > 0).unwrap_or((1280, 860));
    gui.main_window().window().set_size(LogicalSize::new(width as f32, height as f32));

    let c = &gui.commands;
    c.add("folder-pane", |g, _| {
        let hidden = !g.state.borrow().layout.folders_hidden;
        g.state.borrow_mut().layout.folders_hidden = hidden;
        shell(g).set_folders_hidden(hidden);
        g.commands_changed();
    });
    c.check("folder-pane", |g, _| !g.state.borrow().layout.folders_hidden);
    c.add("reading-pane", |g, value| {
        let Some(pane) = Pane::parse(value) else { return };
        let old = std::mem::replace(&mut g.state.borrow_mut().layout.pane, pane);
        if old == pane { return; }
        shell(g).set_pane(pane.name().into());
        if (old == Pane::Hidden) != (pane == Pane::Hidden) { reader::pane_changed(g); }
        g.commands_changed();
    });
    c.check("reading-pane", |g, value| g.state.borrow().layout.pane.name() == value);
    c.add("message-list", |g, value| {
        let multiline = match value { "columns" => false, "multiline" => true, _ => return };
        if std::mem::replace(&mut g.state.borrow_mut().layout.multiline, multiline) == multiline { return; }
        g.enable("preview-lines", multiline);
        list::layout_changed(g);
        g.commands_changed();
    });
    c.check("message-list", |g, value| g.state.borrow().layout.multiline == (value == "multiline"));
    c.add("preview-lines", |g, value| {
        let Some(lines) = value.parse().ok().filter(|n| *n <= 5) else { return };
        g.state.borrow_mut().layout.preview_lines = lines;
        list::layout_changed(g);
        g.commands_changed();
    });
    c.check("preview-lines", |g, value| g.state.borrow().layout.preview_lines.to_string() == value);
    gui.enable("preview-lines", layout.multiline);
}

/// Sizes change without a command. Everything else is in `state` already.
pub fn collect(gui: &Gui, state: &mut UiState) {
    let s = shell(gui);
    let layout = &mut state.layout;
    layout.folder_width = Some(s.get_folder_width().round() as i32);
    layout.width = Some(s.get_list_width().round() as i32);
    layout.height = Some(s.get_list_height().round() as i32);
    let window = gui.main_window();
    let size = window.window().size().to_logical(window.window().scale_factor());
    if size.width > 0. && size.height > 0. { state.size = Some((size.width.round() as i32, size.height.round() as i32)); }
}

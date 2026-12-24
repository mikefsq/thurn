//! Main mail window. Each pane keeps its own state and Slint global.
use crate::{Gui, screen, ui::mail as area, windows::Frame};
use std::{cell::RefCell, rc::Rc};

pub mod folders;
pub mod list;
pub mod message_window;
pub mod reader;
pub mod shell;

pub use folders::folders_loaded;
pub use list::{hide_rows, moves_finished, priorities_changed, refresh_rows, reload_rows, row_changed, rows_stale, selected_row};
pub use message_window::{close_messages, open_eml, open_message, open_notification, open_related};
pub use reader::{body_ready, calendar_synced, message_scanned, read_state_set, refresh_message, tags_changed};
pub use shell::{apply_view, contacts_loaded, flags_saved, sends_changed, show, sign_in_needed, status, tick, undo_changed};

screen!(crate::ui::mail => MainWindow, MessageWindow, SourceWindow);

#[derive(Default)]
pub struct State {
    pub frame: RefCell<Option<Rc<Frame>>>,
    window: RefCell<Option<area::MainWindow>>,
    pub shell: shell::State,
    pub folders: folders::State,
    pub list: list::State,
    pub reader: reader::State,
    pub message_windows: message_window::State,
}

/// Build the window hidden, then let each pane connect its global.
pub fn install(gui: &Rc<Gui>) -> anyhow::Result<()> {
    let window = area::MainWindow::new()?;
    let frame = gui.adopt(&window, None, false);
    frame.workspace();
    gui.mail.frame.replace(Some(frame));
    gui.mail.window.replace(Some(window));
    shell::install(gui);
    folders::install(gui);
    list::install(gui);
    reader::install(gui);
    message_window::install(gui);
    Ok(())
}

/// For `--check-render`.
pub fn first_message_drawn(gui: &Gui) -> Option<bool> {
    if selected_row(gui).is_none() {
        if let Ok(id) = gui.store.max_message_id() { list::go_to(gui, id); }
        return None;
    }
    let drawn = reader::drawn(gui)?;
    use slint::ComponentHandle;
    Some(drawn && gui.main_window().window().take_snapshot().is_ok_and(|p| p.as_slice().iter().any(|c| *c != p.as_slice()[0])))
}

/// The shown message can have only its headers.
pub fn network_changed(gui: &Gui) {
    let headers_only = |id| gui.store.file_path(id).ok().flatten().is_none() || gui.store.is_partial(id).unwrap_or(false);
    if selected_row(gui).is_some_and(|r| r.id >= 0 && headers_only(r.id)) { refresh_message(gui); }
    message_window::refresh(gui, |id, _| id >= 0 && headers_only(id));
}

impl Gui {
    /// Main window component. Use `global::<area::Messages>()` and friends on it.
    pub fn main_window(&self) -> area::MainWindow {
        use slint::ComponentHandle;
        self.mail.window.borrow().as_ref().expect("main window").clone_strong()
    }

    /// Copy window size, columns, layout and view into `state` before a save.
    pub fn collect_state(&self) {
        let mut state = self.state.borrow_mut();
        shell::collect_state(self, &mut state);
        folders::collect_state(self, &mut state);
        list::collect_state(self, &mut state);
    }
}

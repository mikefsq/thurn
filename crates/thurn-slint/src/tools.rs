//! Activity, Connection Doctor, keys, stored files, shortcuts and About.
use crate::{Gui, clipboard, screen, system, ui::tools::{AboutWindow, Fact, ShortcutRow, ShortcutsWindow}};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::rc::Rc;
use thurn_app::diagnostics::DoctorReport;
use thurn_version::{BRANCH, DATE, HASH, TAG, VERSION};

mod activity;
mod doctor;
mod keys;
pub mod shortcuts;
mod stored_files;
#[cfg(test)]
mod tests;

pub use activity::changed as activity_changed;
pub use stored_files::manage;

screen!(crate::ui::tools => AboutWindow, ActivityWindow, AssignKeyWindow, DoctorWindow, KeysWindow, ShortcutsWindow, StoredFilesWindow);

pub fn install(gui: &Rc<Gui>) {
    let add = |name: &str, run: fn(&Gui)| gui.commands.add(name, move |g, _| run(g));
    add("activity", activity::open);
    add("doctor", doctor::open);
    add("keys", keys::open);
    add("stored-files", stored_files::open);
    add("shortcuts", shortcuts_window);
    add("about", about);
    add("open-log", |g| system::open_uri(&g.paths.log().to_string_lossy()));
    add("open-data", |g| system::open_uri(&g.paths.data_dir.to_string_lossy()));
    add("copy-diagnostics", |g| copy_diagnostics(g, None));
}

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> { ModelRc::new(VecModel::from_iter(items)) }

fn copy_diagnostics(gui: &Gui, report: Option<&DoctorReport>) {
    clipboard::copy_text(&gui.diagnostics(&format!("{VERSION} ({HASH})"), "Slint", report));
    gui.status("Redacted diagnostics copied.", false);
}

fn shortcuts_window(gui: &Gui) {
    let Ok(w) = ShortcutsWindow::new() else { return };
    let rows = |query: &str| model(shortcuts::matching(query).into_iter().flat_map(|(group, items)| {
        let head = ShortcutRow { group: group.into(), ..Default::default() };
        std::iter::once(head).chain(items.into_iter().map(|(keys, label)| ShortcutRow { keys: keys.into(), label: label.into(), ..Default::default() }))
    }));
    w.set_rows(rows(""));
    let weak = w.as_weak();
    w.on_search(move |query| if let Some(w) = weak.upgrade() { w.set_rows(rows(&query)); });
    gui.open(&w, None);
}

fn about(gui: &Gui) {
    let Ok(w) = AboutWindow::new() else { return };
    w.set_version(VERSION.into());
    w.set_repository(env!("CARGO_PKG_REPOSITORY").into());
    w.set_build(model([("Commit", HASH), ("Tag", TAG), ("Branch", BRANCH), ("Built", DATE)]
        .map(|(name, value)| Fact { name: name.into(), value: value.into() })));
    w.on_open_link(|uri| system::open_uri(&uri));
    gui.open_modal(&w, gui.main_frame().as_ref());
}

//! Saved searches: open, edit, move and delete them and their folders.
use super::{Folders, bridge, is_query, reveal, search, selected, show_view};
use crate::{Gui, ui::mail::{SavedEntry, SearchEditor}};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::{rc::Rc, sync::Arc};
use thurn_app::{accounts, config::{Config, SavedSearch}, mailbox::searches::{is_search, key}};

pub fn install(gui: &Rc<Gui>, f: &Folders<'_>) {
    let g = gui.weak();
    f.on_open_saved(move |i| if let Some(g) = g.upgrade() && let Some(s) = g.cfg().searches.get(i as usize) { open(&g, &s.name); });
    let g = gui.weak();
    f.on_forget_saved(move |i| if let Some(g) = g.upgrade() && let Some(s) = g.cfg().searches.get(i as usize) { forget(&g, &s.name); });
    gui.commands.add("saved-search-new", |g, _| create(g, selected_folder(g)));
}

/// Entries of the star menu.
pub fn fill(gui: &Gui) {
    let cfg = gui.cfg();
    let rows: Vec<_> = cfg.searches.iter().map(|s| SavedEntry {
        label: s.folder.as_ref().map_or_else(|| s.name.clone(), |folder| format!("{folder} › {}", s.name)).into(),
        query: s.query.as_str().into(),
    }).collect();
    bridge(gui, |f| f.set_saved(ModelRc::new(VecModel::from(rows))));
}

/// Take over searches from a changed config.
pub fn update(gui: &Gui, cfg: Config) {
    {
        let mut current = gui.cfg.borrow_mut();
        let current = Arc::make_mut(&mut current);
        current.searches = cfg.searches;
        current.search_folders = cfg.search_folders;
    }
    super::rebuild(gui);
}

/// Run a saved search in the current mailbox.
pub fn open(gui: &Gui, name: &str) {
    let cfg = gui.cfg();
    let Some(s) = cfg.searches.iter().find(|s| s.name == name) else { return };
    let folder = s.folder.as_deref().filter(|f| cfg.search_folders.iter().any(|x| x == f));
    reveal(gui, &key(folder, Some(name)), true);
    search::set(gui, &s.query);
    search::reload_if_changed(gui);
}

/// An edited query is no longer the saved one. Show its mailbox, so one click runs the search again.
pub fn leave(gui: &Gui) {
    if selected(gui).is_some_and(|n| is_query(&n)) { show_view(gui); }
}

fn selected_folder(gui: &Gui) -> Option<String> {
    let node = selected(gui).filter(|n| is_search(&n.key))?;
    node.key.get(2)?.strip_prefix("folder:").map(str::to_owned)
}

/// Editor for a new search from the current text and filters.
pub fn create(gui: &Gui, folder: Option<String>) {
    edit(gui, None, &SavedSearch { name: String::new(), query: search::typed(gui), folder });
}

/// `old` is the name of the search to change.
pub fn edit(gui: &Gui, old: Option<String>, search: &SavedSearch) {
    let Ok(window) = SearchEditor::new() else { return };
    let folders = gui.cfg().search_folders.clone();
    window.set_heading(if old.is_some() { "Edit Saved Search" } else { "New Saved Search" }.into());
    window.set_name(search.name.as_str().into());
    window.set_query(search.query.as_str().into());
    let names: Vec<SharedString> = std::iter::once("Searches").chain(folders.iter().map(String::as_str)).map(Into::into).collect();
    window.set_folders(ModelRc::new(VecModel::from(names)));
    window.set_folder(folders.iter().position(|f| Some(f) == search.folder.as_ref()).map_or(0, |i| i as i32 + 1));
    let frame = gui.open_modal(&window, gui.main_frame().as_ref());
    let (g, w, frame) = (gui.weak(), window.as_weak(), Rc::downgrade(&frame));
    window.on_save(move || {
        let (Some(g), Some(w)) = (g.upgrade(), w.upgrade()) else { return };
        let (name, query) = (w.get_name(), w.get_query());
        let folder = usize::try_from(w.get_folder() - 1).ok().and_then(|i| folders.get(i)).map(String::as_str);
        let result = thurn_app::search::parse(&g.cfg().resolve_search(query.trim()))
            .and_then(|_| accounts::save_search(&g.paths.config_file, old.as_deref(), name.trim(), query.trim(), folder));
        match result {
            Ok(cfg) => {
                if let Some(frame) = frame.upgrade() { frame.close(); }
                update(&g, cfg);
                open(&g, name.trim());
            }
            Err(e) => w.set_error(format!("{e:#}").into()),
        }
    });
}

pub fn forget(gui: &Gui, name: &str) {
    match accounts::remove_search(&gui.paths.config_file, name) {
        Ok(cfg) => update(gui, cfg),
        Err(e) => gui.set_status(&format!("{e:#}"), true),
    }
}

pub fn delete(gui: &Gui, name: &str) {
    let (g, key) = (gui.weak(), name.to_owned());
    gui.confirm_in(gui.main_frame().as_ref(), &format!("Delete “{name}”?"), "Messages will stay in their mailboxes.", "Delete",
        move || if let Some(g) = g.upgrade() { forget(&g, &key); });
}

/// New folder, or a new name for `old`.
pub fn name_folder(gui: &Gui, old: Option<String>) {
    let title = if old.is_some() { "Rename Search Folder" } else { "New Search Folder" };
    let (g, initial) = (gui.weak(), old.clone().unwrap_or_default());
    gui.ask_text(gui.main_frame().as_ref(), title, "Folder name", &initial, "Save",
        move |name| if let Some(g) = g.upgrade() { change_folder(&g, old.as_deref(), Some(&name)); });
}

pub fn delete_folder(gui: &Gui, name: &str) {
    let (g, folder) = (gui.weak(), name.to_owned());
    gui.confirm_in(gui.main_frame().as_ref(), &format!("Delete “{name}”?"), "Saved searches will move to the top level of Searches.", "Delete",
        move || if let Some(g) = g.upgrade() { change_folder(&g, Some(&folder), None); });
}

pub fn change_folder(gui: &Gui, old: Option<&str>, name: Option<&str>) {
    match accounts::edit_search_folder(&gui.paths.config_file, old, name) {
        Ok(cfg) => {
            update(gui, cfg);
            reveal(gui, &key(name, None), true);
        }
        Err(e) => gui.set_status(&format!("{e:#}"), true),
    }
}

//! Folder picker with a filter, for Go to Folder, Move To and Copy To.
use crate::{Gui, ui::mail::PickFolderWindow};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::{cell::RefCell, collections::HashMap, rc::Rc};
use thurn_store::store::Folder;

/// `already` counts messages that are in a folder now. `done` runs after the window closed.
pub fn pick_folder(gui: &Gui, title: &str, ok: &str, include: impl Fn(&Folder) -> bool, already: &HashMap<i64, usize>,
    done: impl FnOnce(&Rc<Gui>, Folder) + 'static) {
    let mut folders: Vec<Folder> = gui.folder_state.list.borrow().iter().filter(|f| f.selectable && include(f)).cloned().collect();
    folders.sort_by_key(|f| (f.account.to_lowercase(), f.name.to_lowercase()));
    let names: Vec<String> = folders.iter().map(|f| {
        let here = already.get(&f.id).map_or(String::new(), |n| format!(" · {n} already here"));
        format!("{} — {}{here}", f.name, gui.account_label(&f.account))
    }).collect();
    let Ok(window) = PickFolderWindow::new() else { return };
    window.set_heading(title.into());
    window.set_ok(ok.into());
    window.set_filterable(!folders.is_empty());
    let shown = Rc::new(RefCell::new(Vec::new()));
    let fill = {
        let (w, shown) = (window.as_weak(), shown.clone());
        move |filter: &str| {
            let Some(w) = w.upgrade() else { return };
            let q = filter.to_lowercase();
            let hits: Vec<usize> = (0..names.len()).filter(|&i| names[i].to_lowercase().contains(&q)).collect();
            w.set_current(if hits.is_empty() { -1 } else { 0 });
            w.set_hint(if names.is_empty() {
                "No available destination. Create a folder in the source account or add a local archive.".into()
            } else if hits.is_empty() { format!("No folders match “{filter}”").into() } else { SharedString::new() });
            w.set_folders(ModelRc::new(VecModel::from_iter(hits.iter().map(|&i| SharedString::from(&names[i])))));
            shown.replace(hits);
        }
    };
    fill("");
    window.on_filter(move |text| fill(&text));
    let frame = gui.open_modal(&window, gui.main_frame().as_ref());
    let (g, done) = (gui.weak(), RefCell::new(Some(done)));
    window.on_choose(move |i| {
        let Some(folder) = usize::try_from(i).ok().and_then(|i| folders.get(*shown.borrow().get(i)?)).cloned() else { return };
        frame.close();
        if let (Some(g), Some(done)) = (g.upgrade(), done.take()) { done(&g, folder); }
    });
}

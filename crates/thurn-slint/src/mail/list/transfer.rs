//! Move and copy to another folder.
use crate::{Gui, mail::folders, ui::mail::FolderSourceWindow};
use slint::{ModelRc, SharedString, VecModel};
use std::{cell::RefCell, collections::{BTreeMap, HashMap}};
use thurn_app::mailbox::bulk::Selection;
use thurn_store::store::Folder;

fn messages(n: usize) -> String { format!("{n} message{}", if n == 1 { "" } else { "s" }) }

fn verb(moving: bool) -> &'static str { if moving { "Move" } else { "Copy" } }

/// Ask where to, after a snapshot of the selection.
pub fn ask(gui: &Gui, moving: bool) {
    let weak = gui.weak();
    gui.with_selection(super::selected_ids(gui), None, move |_, selection| if let Some(g) = weak.upgrade() { ask_source(&g, selection, moving); });
}

pub fn again(gui: &Gui) {
    let Some((account, name)) = gui.last_move.borrow().clone() else { return gui.set_status("nothing moved yet (Move To… first)", false) };
    let folder = gui.folder_state.list.borrow().iter().find(|f| f.selectable && f.account == account && f.name == name).cloned();
    let Some(folder) = folder else { return gui.set_status("The previous destination folder is unavailable", true) };
    gui.with_selection(super::selected_ids(gui), None, move |app, selection| app.transfer_selection(selection, folder, true));
}

fn ask_source(gui: &Gui, selection: Selection, moving: bool) {
    let mut accounts = HashMap::new();
    let mut sources = BTreeMap::new();
    for &(_, folder) in &selection.messages {
        let Some(account) = accounts.entry(folder).or_insert_with(|| gui.account_of(folder)) else {
            return gui.set_status("A source folder is unavailable. Check the selection and try again.", true);
        };
        *sources.entry(account.clone()).or_insert(0_usize) += 1;
    }
    if sources.len() == 1 { return ask_folder(gui, selection, moving, sources.into_keys().next()); }
    let Ok(window) = FolderSourceWindow::new() else { return };
    let local = gui.cfg().local.iter().any(|a| gui.folder_state.list.borrow().iter().any(|f| f.account == a.name && f.selectable));
    window.set_heading(format!("{} {} messages", verb(moving), selection.messages.len()).into());
    window.set_detail(if local { "Choose one account to use its folders, or use a local archive for all selected messages." }
        else { "Messages from different accounts can’t go to the same server folder. Choose one account to continue." }.into());
    let mut choices: Vec<SharedString> = sources.iter().map(|(source, n)| format!("{} · {}", gui.account_label(source), messages(*n)).into()).collect();
    if local { choices.push("All messages → Local archive…".into()); }
    window.set_choices(ModelRc::new(VecModel::from(choices)));
    let sources: Vec<_> = sources.into_keys().collect();
    let frame = gui.open_modal(&window, gui.main_frame().as_ref());
    let (weak, selection) = (gui.weak(), RefCell::new(Some(selection)));
    window.on_chosen(move |i| {
        let (Some(g), Some(mut selection)) = (weak.upgrade(), selection.take()) else { return };
        let account = sources.get(i as usize).cloned();
        if account.is_some() { selection.messages.retain(|m| accounts[&m.1] == account); }
        frame.close();
        ask_folder(&g, selection, moving, account);
    });
}

/// Without an account only local archives fit.
fn ask_folder(gui: &Gui, selection: Selection, moving: bool, account: Option<String>) {
    let source = account.as_deref().map_or_else(|| "Local archive".into(), |a| gui.account_label(a).to_string());
    let title = format!("{} {} — {source}", verb(moving), messages(selection.messages.len()));
    let mut from = HashMap::new();
    for &(_, folder) in &selection.messages { *from.entry(folder).or_insert(0) += 1; }
    let cfg = gui.cfg();
    let include = |f: &Folder| (cfg.local.iter().any(|l| l.name == f.account) || account.as_ref() == Some(&f.account))
        && !(from.len() == 1 && from.contains_key(&f.id));
    folders::pick_folder(gui, &title, verb(moving), include, &from, move |g, folder| g.transfer_selection(selection, folder, moving));
}

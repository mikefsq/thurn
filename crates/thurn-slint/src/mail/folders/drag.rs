//! Drags in the tree: account order, saved searches, and messages to file.
use super::{DRAG_PREFIX, Folders, bridge, is_account, is_query, node_at, rebuild, reveal, saved, selected, state};
use crate::{Gui, ui::mail::DropMark};
use slint::{Model, private_unstable_api::re_exports::DataTransfer};
use std::rc::Rc;
use thurn_app::mailbox::{order::relocate, searches::{is_search, key}};
use thurn_store::folder_tree::Node;

enum Destination {
    Account { source: String, target: String, after: bool },
    Search { name: String, folder: Option<String> },
    Messages { folder: i64, ids: Vec<i64> },
}

pub fn install(gui: &Rc<Gui>, f: &Folders<'_>) {
    let g = gui.weak();
    // User data stays in this process, so no other program gets account names.
    f.on_drag_data(move |i, _| {
        let mut data = DataTransfer::default();
        if let Some(node) = g.upgrade().and_then(|g| node_at(&g, i)) { data.set_user_data(Rc::new(node)); }
        data
    });
    let g = gui.weak();
    f.on_drag_over(move |data, y, line, gap| {
        let Some(g) = g.upgrade() else { return false };
        let target = destination(&g, &data, y, line, gap);
        let (row, mark) = target.as_ref().map_or((-1, DropMark::None), |(row, dest)| (*row as i32, match dest {
            Destination::Account { after: true, .. } => DropMark::After,
            Destination::Account { .. } => DropMark::Before,
            _ => DropMark::Into,
        }));
        bridge(&g, |f| { f.set_drop_row(row); f.set_drop_mark(mark); });
        target.is_some()
    });
    let g = gui.weak();
    f.on_drag_end(move || if let Some(g) = g.upgrade() { bridge(&g, |f| f.set_drop_row(-1)); });
    let g = gui.weak();
    f.on_dropped(move |data, copy, y, line, gap| {
        let Some(g) = g.upgrade() else { return false };
        bridge(&g, |f| f.set_drop_row(-1));
        let Some((_, dest)) = destination(&g, &data, y, line, gap) else { return false };
        match dest {
            Destination::Account { source, target, after } => move_account(&g, &source, &target, after),
            Destination::Search { name, folder } => move_search(&g, &name, folder.as_deref()),
            Destination::Messages { folder, ids } => drop_messages(&g, folder, ids, !copy),
        }
        true
    });
    let g = gui.weak();
    f.on_move_account(move |down| g.upgrade().is_some_and(|g| move_selected(&g, down)));
}

/// Row under the pointer and what a drop there does.
fn destination(gui: &Gui, data: &DataTransfer, y: f32, line: f32, gap: f32) -> Option<(usize, Destination)> {
    let shown = state(gui).shown.borrow();
    let mut top = 0.;
    // Top of the row's highlight, below any gap.
    let tops: Vec<f32> = state(gui).rows.iter().map(|row| {
        if row.gap { top += gap; }
        let at = top;
        top += line;
        at
    }).collect();
    let under = || tops.iter().position(|t| (*t..t + line).contains(&y));
    let Some(source) = data.user_data().and_then(|d| d.downcast::<Node>().ok()) else {
        let text = data.plain_text().ok()?;
        let ids = text.strip_prefix(DRAG_PREFIX)?.split(',').map(str::parse).collect::<Result<_, _>>().ok()?;
        let row = under()?;
        return Some((row, Destination::Messages { folder: shown[row].folder?, ids }));
    };
    if is_query(&source) {
        let row = under()?;
        let target = &shown[row];
        // Only a different parent takes a search.
        if !is_search(&target.key) || source.key[..source.key.len() - 1] == target.key { return None; }
        let folder = match target.special.as_deref() {
            Some("searches") => None,
            Some("search-folder") => Some(target.label.clone()),
            _ => return None,
        };
        return Some((row, Destination::Search { name: source.label.clone(), folder }));
    }
    // Below the middle of an account come its folders, so the line stays between groups.
    let before = (0..shown.len()).find(|&i| is_account(&shown[i]) && y < tops[i] + line / 2.);
    let row = before.or(shown.len().checked_sub(1))?;
    Some((row, Destination::Account {
        source: source.key.first()?.clone(), target: shown[row].key.first()?.clone(), after: before.is_none(),
    }))
}

fn move_account(gui: &Gui, source: &str, target: &str, after: bool) {
    let mut order: Vec<_> = state(gui).nodes.borrow().iter().filter(|n| is_account(n)).map(|n| n.key[0].clone()).collect();
    if !relocate(&mut order, source, target, after) { return; }
    gui.state.borrow_mut().account_order = order;
    rebuild(gui);
    gui.save_state();
}

/// Alt+Up and Alt+Down.
fn move_selected(gui: &Gui, down: bool) -> bool {
    let Some(node) = selected(gui).filter(is_account) else { return false };
    let accounts: Vec<_> = state(gui).nodes.borrow().iter().filter(|n| is_account(n)).map(|n| n.key[0].clone()).collect();
    let at = accounts.iter().position(|a| *a == node.key[0]);
    let Some(target) = at.and_then(|i| if down { i.checked_add(1) } else { i.checked_sub(1) }).and_then(|i| accounts.get(i)) else { return false };
    move_account(gui, &node.key[0], target, down);
    reveal(gui, &node.key, true);
    true
}

fn move_search(gui: &Gui, name: &str, folder: Option<&str>) {
    let active = selected(gui).is_some_and(|n| is_query(&n) && n.label == name);
    match thurn_app::accounts::move_search(&gui.paths.config_file, name, folder) {
        Ok(cfg) => {
            // An inactive search moves without running.
            saved::update(gui, cfg);
            reveal(gui, &key(folder, Some(name)), active);
        }
        Err(e) => gui.set_status(&format!("{e:#}"), true),
    }
}

fn drop_messages(gui: &Gui, folder: i64, ids: Vec<i64>, moving: bool) {
    let Some(f) = gui.folder_state.list.borrow().iter().find(|f| f.id == folder && f.selectable).cloned() else { return };
    gui.with_selection(ids, None, move |app, selection| app.transfer_selection(selection, f, moving));
}

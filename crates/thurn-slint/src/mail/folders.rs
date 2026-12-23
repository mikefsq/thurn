//! Folder tree, saved searches, VIPs and folder commands.
use crate::{Gui, screen, ui::mail as area};
use area::{FolderIcon, FolderRow, Folders};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{cell::{Cell, RefCell}, collections::HashMap, rc::Rc};
use thurn_app::{mailbox::{View, flagged, marks, order, searches::is_search, unified::{INBOX, Unified}, vip}, ui_state::UiState};
use thurn_store::{folder_tree::Node, store::Folder};

mod drag;
mod menu;
mod pick;
pub mod saved;
mod search;
mod subscriptions;
#[cfg(test)]
mod tests;
mod vips;

pub use pick::pick_folder;
pub use search::{clear_filters, filtered, query};
pub use vips::{manage_vips, toggle_vip};

screen!(crate::ui::mail => VipWindow, SearchEditor, SubscriptionsWindow, PickFolderWindow);

/// Payload of a message drag, then ids split by commas.
pub const DRAG_PREFIX: &str = "thurn-messages:";

/// Names and colour of a folder, for list cells.
#[derive(Clone, Debug, PartialEq)]
pub struct Mailbox {
    pub name: String,
    pub account: String,
    /// `#rrggbb`.
    pub color: String,
}

#[derive(Default)]
pub struct State {
    /// Whole tree in display order.
    nodes: RefCell<Vec<Node>>,
    /// Rows not folded away. Same order as `rows`.
    shown: RefCell<Vec<Node>>,
    rows: Rc<VecModel<FolderRow>>,
    selected: RefCell<Option<Vec<String>>>,
    /// Node of the open context menu. The tree can change below it.
    target: RefCell<Option<Node>>,
    counter: Cell<i32>,
    search: search::State,
}

fn bridge(gui: &Gui, call: impl FnOnce(Folders)) { call(gui.main_window().global::<Folders>()) }

fn state(gui: &Gui) -> &State { &gui.mail.folders }

/// A number that differs from the last one, for properties that act on change.
fn next(gui: &Gui) -> i32 {
    let counter = &state(gui).counter;
    counter.set(counter.get().wrapping_add(1));
    counter.get()
}

pub fn install(gui: &Rc<Gui>) {
    {
        let saved = gui.state.borrow();
        gui.folder_state.collapsed.replace(saved.collapsed.clone());
        gui.folder_state.excluded.replace(saved.excluded_accounts.clone());
        if let Some(color) = saved.flagged {
            gui.view.set(View::Flagged(color));
        } else if let Some(id) = saved.vip {
            gui.view.set(View::Vip(id));
        } else if let Some(u) = saved.unified {
            gui.view.set(View::Unified(u));
        } else if let Some((account, name)) = &saved.view && let Ok(Some(id)) = gui.store.folder_named(account, name) {
            gui.view.set(View::Folder(id));
        }
    }
    let window = gui.main_window();
    let f = window.global::<Folders>();
    f.set_rows(ModelRc::from(state(gui).rows.clone()));
    let g = gui.weak();
    f.on_select(move |i| if let Some(g) = g.upgrade() { select_row(&g, i); });
    let g = gui.weak();
    f.on_toggle(move |i| if let Some(g) = g.upgrade() { toggle(&g, i); });
    let g = gui.weak();
    f.on_parent_of(move |i| g.upgrade().map_or(i, |g| parent_of(&g, i)));
    let g = gui.weak();
    f.on_hover(move |i| if let Some(g) = g.upgrade() && let Some(id) = node_at(&g, i).and_then(|n| n.folder) {
        crate::mail::list::prefetch_folder(&g, id);
    });
    let g = gui.weak();
    f.on_smooth_scrolling(move || g.upgrade().is_none_or(|g| g.cfg().view.smooth_scrolling));
    menu::install(gui, &f);
    drag::install(gui, &f);
    search::install(gui, &f);
    saved::install(gui, &f);
    for (name, down) in [("folder-next", true), ("folder-prev", false)] {
        gui.commands.add(name, move |g, _| step(g, down));
    }
    for (name, expand) in [("folders-expand", true), ("folders-collapse", false)] {
        gui.commands.add(name, move |g, _| expand_all(g, expand));
    }
    gui.commands.add("go-folder", |g, _| pick_folder(g, "Go to Folder", "Go", |_| true, &HashMap::new(), |g, f| { select_folder(g, f.id); }));
    gui.reload_folders();
}

pub fn collect_state(gui: &Gui, saved: &mut UiState) {
    let nodes = state(gui).nodes.borrow();
    // Accounts and folders come and go, so forget folds of the ones that left.
    saved.collapsed = gui.folder_state.collapsed.borrow().iter()
        .filter(|key| nodes.is_empty() || **key == INBOX.key() || **key == flagged::key(None) || nodes.iter().any(|n| n.key == **key))
        .cloned().collect();
    saved.excluded_accounts = gui.folder_state.excluded.borrow().clone();
    let view = gui.view.get();
    let folder = match view {
        View::Folder(id) => match gui.folder_state.list.borrow().iter().find(|f| f.id == id) {
            Some(f) => Some((f.account.clone(), f.name.clone())),
            // Folders not loaded yet.
            None => return,
        },
        _ => None,
    };
    saved.view = folder;
    saved.unified = match view { View::Unified(u) if u != INBOX => Some(u), _ => None };
    saved.vip = match view { View::Vip(id) => Some(id), _ => None };
    saved.flagged = match view { View::Flagged(color) => Some(color), _ => None };
}

pub fn folders_loaded(gui: &Gui, folders: Vec<Folder>) {
    let previous = gui.set_folders(folders);
    let first = state(gui).nodes.borrow().is_empty();
    rebuild(gui);
    super::list::folders_changed(gui);
    if first || previous != gui.view_folders() { search::reload(gui); }
}

/// Labels of all folders by id.
pub fn mailboxes(gui: &Gui) -> HashMap<i64, Mailbox> {
    let cfg = gui.cfg();
    gui.folder_state.list.borrow().iter().map(|f| {
        let account = cfg.account_label(&f.account).to_owned();
        let name = if f.special.as_deref() == Some("inbox") { account.clone() } else { format!("{account}/{}", f.name) };
        (f.id, Mailbox { name, account, color: cfg.account_color(&f.account) })
    }).collect()
}

/// Read tree, counts and saved searches again after folders, accounts or searches changed.
pub fn rebuild(gui: &Gui) {
    let mut nodes = gui.sidebar();
    let scope = gui.view_node(&nodes);
    // Move whole accounts, each with its folders.
    let mut groups: Vec<Vec<Node>> = Vec::new();
    for node in nodes.drain(..) {
        if node.depth == 0 { groups.push(vec![node]); }
        else if let Some(group) = groups.last_mut() { group.push(node); }
    }
    let roots = groups.iter().map(|g| g[0].clone()).collect();
    for root in order::sorted_roots(roots, &gui.state.borrow().account_order) {
        let at = groups.iter().position(|g| g[0].key == root.key).expect("same roots");
        nodes.append(&mut groups.swap_remove(at));
    }
    // A selected search can outlive the mailbox it was filtering.
    let select = match scope {
        Some(scope) => selected(gui).map(|n| n.key).filter(|key| nodes.iter().any(|n| n.key == *key)).unwrap_or(scope),
        None => INBOX.key(),
    };
    let unread = nodes.iter().find(|n| n.key.is_empty()).map_or(0, |n| n.unread);
    state(gui).nodes.replace(nodes);
    state(gui).selected.replace(Some(select));
    show(gui);
    bridge(gui, |f| f.set_inbox_unread(unread as i32));
    crate::system::set_unread(gui, unread);
    saved::fill(gui);
}

/// Bring the visible rows up to date with nodes, folds and selection.
fn show(gui: &Gui) {
    let s = state(gui);
    let collapsed = gui.folder_state.collapsed.borrow();
    let mut hidden = None;
    let mut shown = Vec::new();
    for node in s.nodes.borrow().iter() {
        if hidden.is_some_and(|depth| node.depth > depth) { continue; }
        hidden = (node.has_children && collapsed.contains(&node.key)).then_some(node.depth);
        shown.push(node.clone());
    }
    let first_account = shown.iter().position(is_account);
    let cfg = gui.cfg();
    let rows: Vec<_> = shown.iter().enumerate().map(|(i, n)| FolderRow {
        label: n.label.as_str().into(),
        unread: n.unread as i32,
        depth: n.depth as i32,
        icon: icon(n),
        tint: match flagged::node(&n.key) {
            Some(View::Flagged(color)) => hex(marks::color_hex(color.unwrap_or_default())),
            _ if is_account(n) => hex(&cfg.account_color(&n.key[0])),
            _ => Default::default(),
        },
        expandable: n.has_children,
        expanded: n.has_children && !collapsed.contains(&n.key),
        account: is_account(n),
        gap: first_account == Some(i) || n.depth == 0 && is_search(&n.key),
        draggable: is_account(n) || is_query(n),
    }).collect();
    drop(collapsed);
    let selected = s.selected.borrow().as_ref().and_then(|key| shown.iter().position(|n| n.key == *key));
    s.shown.replace(shown);
    update(&s.rows, rows);
    let rev = next(gui);
    bridge(gui, |f| {
        f.set_selected(selected.map_or(-1, |i| i as i32));
        f.set_rev(rev);
    });
}

/// Touch only rows that differ, so hover, clicks and scroll position survive.
fn update(model: &VecModel<FolderRow>, rows: Vec<FolderRow>) {
    use slint::Model;
    let old: Vec<_> = model.iter().collect();
    if old.len() == rows.len() {
        for (i, row) in rows.into_iter().enumerate() {
            if old[i] != row { model.set_row_data(i, row); }
        }
        return;
    }
    let same = old.iter().zip(&rows).take_while(|(a, b)| a == b).count();
    let tail = old[same..].iter().rev().zip(rows[same..].iter().rev()).take_while(|(a, b)| a == b).count();
    for i in (same..old.len() - tail).rev() { model.remove(i); }
    let end = rows.len() - tail;
    for (i, row) in rows.into_iter().enumerate().take(end).skip(same) { model.insert(i, row); }
}

pub fn hex(color: &str) -> slint::Color {
    slint::Color::from_argb_encoded(0xff00_0000 | u32::from_str_radix(color.trim_start_matches('#'), 16).unwrap_or(0x80_8080))
}

fn is_account(node: &Node) -> bool { node.depth == 0 && node.key.first().is_some_and(|k| !k.is_empty()) }

fn is_query(node: &Node) -> bool { is_search(&node.key) && node.special.as_deref() == Some("query") }

fn icon(n: &Node) -> FolderIcon {
    if n.key.is_empty() { return FolderIcon::Inbox; }
    if vip::node(&n.key).is_some() { return FolderIcon::Vip; }
    if flagged::node(&n.key).is_some() { return FolderIcon::Flag; }
    if is_search(&n.key) {
        return match n.special.as_deref() {
            Some("search-folder") => FolderIcon::Folder,
            Some("query") => FolderIcon::Query,
            _ => FolderIcon::Searches,
        };
    }
    if n.depth == 0 { return FolderIcon::Account; }
    match n.special.as_deref() {
        Some("inbox") => FolderIcon::Inbox,
        Some("drafts") => FolderIcon::Drafts,
        Some("templates") => FolderIcon::Templates,
        Some("sent") => FolderIcon::Sent,
        Some("archive") => FolderIcon::Archive,
        Some("junk") => FolderIcon::Junk,
        Some("trash") => FolderIcon::Trash,
        _ => FolderIcon::Folder,
    }
}

/// Selected row. None while it is folded away.
pub fn selected(gui: &Gui) -> Option<Node> {
    let s = state(gui);
    let key = s.selected.borrow();
    s.shown.borrow().iter().find(|n| Some(&n.key) == key.as_ref()).cloned()
}

fn node_at(gui: &Gui, index: i32) -> Option<Node> {
    state(gui).shown.borrow().get(usize::try_from(index).ok()?).cloned()
}

/// The user picked a row: change the view and load its messages.
fn select_row(gui: &Gui, index: i32) {
    let Some(node) = node_at(gui, index) else { return };
    if state(gui).selected.borrow().as_ref() == Some(&node.key) { return; }
    mark(gui, &node.key);
    if is_search(&node.key) {
        if is_query(&node) { saved::open(gui, &node.label); }
        return;
    }
    let view = match node.folder {
        Some(id) => View::Folder(id),
        None if let Some(view) = flagged::node(&node.key) => view,
        None if let Some(id) = vip::node(&node.key) => View::Vip(id),
        None => match Unified::from_node(&node) {
            Some(u) => View::Unified(u),
            None => return,
        },
    };
    if gui.view.get() != view {
        gui.view.set(view);
        search::reload(gui);
    }
}

/// Highlight a row without changing the view.
fn mark(gui: &Gui, key: &[String]) {
    state(gui).selected.replace(Some(key.to_vec()));
    let index = state(gui).shown.borrow().iter().position(|n| n.key == key);
    bridge(gui, |f| f.set_selected(index.map_or(-1, |i| i as i32)));
}

/// Unfold the ancestors of a row and scroll to it.
fn reveal(gui: &Gui, key: &[String], select: bool) {
    let folded = {
        let nodes = state(gui).nodes.borrow();
        let mut collapsed = gui.folder_state.collapsed.borrow_mut();
        let before = collapsed.len();
        for n in nodes.iter().filter(|n| n.key != key) {
            let ancestor = if n.key.is_empty() {
                matches!(key, [a, role] if a.is_empty() && Unified::child(role).is_some())
            } else { key.starts_with(&n.key) };
            if ancestor { collapsed.remove(&n.key); }
        }
        collapsed.len() != before
    };
    if folded { show(gui); }
    if select {
        mark(gui, key);
        let count = next(gui);
        bridge(gui, |f| f.set_reveal(count));
    }
}

/// Select the row of the current view, as after leaving a saved search.
fn show_view(gui: &Gui) {
    let key = gui.view_node(&state(gui).nodes.borrow());
    if let Some(key) = key { reveal(gui, &key, true); }
}

/// Show this folder in tree and list. False when the tree has no row for it.
pub fn select_folder(gui: &Gui, id: i64) -> bool {
    let key = state(gui).nodes.borrow().iter().find(|n| n.folder == Some(id)).map(|n| n.key.clone());
    let Some(key) = key else { return false };
    reveal(gui, &key, true);
    if gui.view.get() != View::Folder(id) {
        gui.view.set(View::Folder(id));
        search::reload(gui);
    }
    true
}

/// Make this folder the view and drop all filters, without loading rows.
/// For opening one known message. False when the tree has no row for the folder.
pub fn enter_folder(gui: &Gui, id: i64) -> bool {
    let key = state(gui).nodes.borrow().iter().find(|n| n.folder == Some(id)).map(|n| n.key.clone());
    let Some(key) = key else { return false };
    reveal(gui, &key, true);
    search::reset(gui);
    gui.view.set(View::Folder(id));
    true
}

/// Keyboard focus to the tree.
pub fn focus(gui: &Gui) {
    let count = next(gui);
    bridge(gui, |f| f.set_grab_tree(count));
}

fn toggle(gui: &Gui, index: i32) {
    let Some(node) = node_at(gui, index).filter(|n| n.has_children) else { return };
    {
        let mut collapsed = gui.folder_state.collapsed.borrow_mut();
        if !collapsed.remove(&node.key) { collapsed.insert(node.key); }
    }
    show(gui);
    gui.save_state();
}

fn parent_of(gui: &Gui, index: i32) -> i32 {
    let shown = state(gui).shown.borrow();
    let at = index as usize;
    let Some(node) = shown.get(at) else { return index };
    shown[..at].iter().rposition(|n| n.depth < node.depth).map_or(index, |i| i as i32)
}

fn step(gui: &Gui, down: bool) {
    let shown = state(gui).shown.borrow().len() as i32;
    let at = gui.main_window().global::<Folders>().get_selected();
    select_row(gui, if at < 0 { 0 } else if down { (at + 1).min(shown - 1) } else { (at - 1).max(0) });
    let count = next(gui);
    bridge(gui, |f| f.set_reveal(count));
}

fn expand_all(gui: &Gui, expand: bool) {
    let keys = state(gui).nodes.borrow().iter().filter(|n| n.has_children).map(|n| n.key.clone()).collect::<Vec<_>>();
    {
        let mut collapsed = gui.folder_state.collapsed.borrow_mut();
        if expand { collapsed.clear(); } else { collapsed.extend(keys); }
    }
    show(gui);
    gui.save_state();
}

/// Real folder behind the selected row, for folder commands.
pub fn command_folder(gui: &Gui) -> Option<Folder> { resolve(gui, selected(gui).as_ref()) }

fn resolve(gui: &Gui, node: Option<&Node>) -> Option<Folder> {
    let n = node?;
    let (id, account) = (n.folder?, n.key.first()?);
    gui.store.folders().ok()?.into_iter().find(|f| f.id == id && f.account == *account)
}

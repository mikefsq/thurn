//! Context menus of the tree and the folder commands behind them.
use super::{Folders, bridge, command_folder, resolve, saved, selected, state, subscriptions, vips};
use crate::{Gui, ui::mail::{FolderMenu, FolderMenuKind, IncludedAccount}};
use slint::{ModelRc, VecModel};
use std::rc::Rc;
use thurn_app::{config::{ClamMode, SavedSearch}, jobs, mailbox::{View, flagged, scans::Target, searches::is_search, unified::Unified, vip}, runtime};
use thurn_mail::{actions::FolderOp, sync::Cmd};
use thurn_store::{folder_tree::Node, store::{Folder, Store}};

pub fn install(gui: &Rc<Gui>, f: &Folders<'_>) {
    let g = gui.weak();
    f.on_open_menu(move |i| {
        let Some((g, node)) = g.upgrade().and_then(|g| { let node = super::node_at(&g, i)?; Some((g, node)) }) else { return FolderMenuKind::None };
        let menu = describe(&g, &node);
        let kind = menu.kind;
        state(&g).target.replace(Some(node));
        if kind == FolderMenuKind::Unified { fill_included(&g); }
        bridge(&g, |f| f.set_menu(menu));
        kind
    });
    let g = gui.weak();
    f.on_act(move |action| if let Some(g) = g.upgrade() { act(&g, &action); });
    let g = gui.weak();
    f.on_include(move |i, on| if let Some(g) = g.upgrade() { include(&g, i as usize, on); });

    type Run = fn(&Gui, Option<&Node>);
    for (name, run) in [
        ("folder-new", new_folder as Run), ("folder-rename", rename), ("folder-delete", delete), ("folder-read", mark_read),
        ("empty-trash", |g, n| empty(g, n, Some("trash"))), ("empty-junk", |g, n| empty(g, n, Some("junk"))),
        ("subscriptions", subscriptions::open),
        ("scan-folder", |g, n| scan(g, n, false, false)), ("rescan-folder", |g, n| scan(g, n, false, true)),
        ("scan-account", |g, n| scan(g, n, true, false)), ("rescan-account", |g, n| scan(g, n, true, true)),
    ] {
        gui.commands.add(name, move |g, _| run(g, selected(g).as_ref()));
    }
    gui.commands.add("scan-cancel", |g, _| g.cancel_scan());
    gui.commands.add("reindex-folder", |g, _| reindex(g));
}

fn describe(gui: &Gui, node: &Node) -> FolderMenu {
    let kind = |kind| FolderMenu { kind, ..Default::default() };
    if is_search(&node.key) {
        return kind(match node.special.as_deref() {
            Some("query") => FolderMenuKind::Query,
            Some("search-folder") => FolderMenuKind::SearchFolder,
            _ => FolderMenuKind::Searches,
        });
    }
    if flagged::node(&node.key).is_some() { return kind(FolderMenuKind::None); }
    if let Some(id) = vip::node(&node.key) {
        return FolderMenu { vip: gui.folder_state.vips.borrow().iter().any(|v| v.id == id), ..kind(FolderMenuKind::Vip) };
    }
    if Unified::from_node(node).is_some() { return kind(FolderMenuKind::Unified); }
    let cfg = gui.cfg();
    let real = node.folder.is_some();
    FolderMenu {
        create: node.depth == 0 || real,
        edit: real && node.depth > 0,
        real,
        empty: match node.special.as_deref() {
            Some("trash") if real => "Empty Trash…",
            Some("junk") if real => "Empty Spam…",
            _ => "",
        }.into(),
        subscriptions: cfg.account(&node.key[0]).is_ok(),
        settings: node.depth == 0,
        scan: cfg.filters.virus != ClamMode::Off,
        scanning: gui.manual_scan.borrow().is_some(),
        ..kind(FolderMenuKind::Folder)
    }
}

/// One entry of the open context menu.
fn act(gui: &Gui, action: &str) {
    // The star menu has no row.
    if action == "search-save" { return gui.run("saved-search-new", ""); }
    let Some(node) = state(gui).target.borrow().clone() else { return };
    let search = || gui.cfg().searches.iter().find(|s| s.name == node.label).cloned();
    let target = Some(&node);
    match action {
        "new" => new_folder(gui, target),
        "rename" => rename(gui, target),
        "delete" => delete(gui, target),
        "read" => mark_read(gui, target),
        "empty" => empty(gui, target, None),
        "subscriptions" => subscriptions::open(gui, target),
        "settings" => gui.open_settings(&node.key[0]),
        "scan-folder" => scan(gui, target, false, false),
        "rescan-folder" => scan(gui, target, false, true),
        "scan-account" => scan(gui, target, true, false),
        "rescan-account" => scan(gui, target, true, true),
        "vip-remove" => {
            let address = vip::node(&node.key)
                .and_then(|id| gui.folder_state.vips.borrow().iter().find(|v| v.id == id).map(|v| v.address.clone()));
            if let Some(address) = address { vips::toggle_vip(gui, &address); }
        }
        "vip-manage" => vips::manage_vips(gui, gui.main_frame().as_ref()),
        "search-new" => saved::create(gui, (node.special.as_deref() == Some("search-folder")).then(|| node.label.clone())),
        "search-edit" => if let Some(s) = search() { saved::edit(gui, Some(s.name.clone()), &s); },
        "search-copy" => if let Some(s) = search() { saved::edit(gui, None, &SavedSearch { name: format!("{} copy", s.name), ..s }); },
        "search-delete" => saved::delete(gui, &node.label),
        _ => log::warn!("unknown folder action {action}"),
    }
}

/// Accounts in sidebar order.
fn accounts(gui: &Gui) -> Vec<String> {
    let cfg = gui.cfg();
    let order = &gui.state.borrow().account_order;
    let mut names: Vec<_> = cfg.mailbox_names().map(str::to_owned).collect();
    names.sort_by_key(|key| order.iter().position(|n| n == key).unwrap_or(usize::MAX));
    names
}

fn fill_included(gui: &Gui) {
    let (cfg, names, excluded) = (gui.cfg(), accounts(gui), gui.folder_state.excluded.borrow());
    // The last included account stays checked.
    let single = names.iter().filter(|n| !excluded.contains(*n)).count() < 2;
    let rows: Vec<_> = names.iter().map(|n| {
        let on = !excluded.contains(n);
        IncludedAccount { name: cfg.account_label(n).into(), on, locked: on && single }
    }).collect();
    bridge(gui, |f| {
        use slint::Model;
        // Same rows keep their check boxes, so focus survives a change.
        let old = f.get_included();
        if old.row_count() == rows.len() { for (i, row) in rows.into_iter().enumerate() { old.set_row_data(i, row); } }
        else { f.set_included(ModelRc::new(VecModel::from(rows))); }
    });
}

fn include(gui: &Gui, index: usize, on: bool) {
    let Some(name) = accounts(gui).into_iter().nth(index) else { return };
    {
        let mut excluded = gui.folder_state.excluded.borrow_mut();
        if on { excluded.remove(&name); } else { excluded.insert(name); }
    }
    fill_included(gui);
    super::rebuild(gui);
    if matches!(gui.view.get(), View::Unified(_)) { super::search::reload(gui); }
    gui.save_state();
}

fn send(gui: &Gui, account: &str, op: FolderOp) {
    gui.engine.send(account, Cmd::Folder(op));
    gui.set_status("working on the folder…", false);
}

fn new_folder(gui: &Gui, node: Option<&Node>) {
    if node.is_some_and(|n| is_search(&n.key)) { return saved::name_folder(gui, None); }
    let parent = resolve(gui, node.filter(|n| n.depth > 0));
    if node.is_some_and(|n| n.depth > 0) && parent.is_none() {
        return gui.set_status("Choose an existing parent folder", false);
    }
    let (account, parent) = match parent {
        Some(f) => (f.account, Some(f.name)),
        None => {
            let account = node.and_then(|n| n.key.first()).filter(|a| !a.is_empty()).cloned().or_else(|| gui.mail_account_for(None));
            let Some(account) = account else { return };
            (account, None)
        }
    };
    let label = gui.account_label(&account);
    let caption = parent.as_deref().map_or_else(|| format!("A new folder in {label}:"), |p| format!("A new folder inside {p} ({label}):"));
    let g = gui.weak();
    gui.ask_text(gui.main_frame().as_ref(), "New Folder", &caption, "", "Create", move |name| if let Some(g) = g.upgrade() {
        send(&g, &account, FolderOp::Create { parent: parent.clone(), name });
    });
}

fn search_folder(node: Option<&Node>) -> Option<&Node> {
    node.filter(|n| is_search(&n.key) && n.special.as_deref() == Some("search-folder"))
}

fn rename(gui: &Gui, node: Option<&Node>) {
    if let Some(n) = search_folder(node) { return saved::name_folder(gui, Some(n.label.clone())); }
    let Some(f) = resolve(gui, node) else { return gui.set_status("choose a folder first", false) };
    let leaf = f.name.rsplit(f.delim.as_deref().unwrap_or("/")).next().unwrap_or(&f.name).to_owned();
    let caption = format!("New name for {} ({}):", f.name, gui.account_label(&f.account));
    let g = gui.weak();
    gui.ask_text(gui.main_frame().as_ref(), "Rename Folder", &caption, &leaf, "Rename", move |name| if let Some(g) = g.upgrade() {
        send(&g, &f.account, FolderOp::Rename { folder: f.name.clone(), name });
    });
}

fn delete(gui: &Gui, node: Option<&Node>) {
    if let Some(n) = search_folder(node) { return saved::delete_folder(gui, &n.label); }
    let Some(f) = resolve(gui, node) else { return gui.set_status("choose a folder first", false) };
    let detail = if gui.cfg().local.iter().any(|l| l.name == f.account) {
        "The local folder must be empty before it can be removed.".to_owned()
    } else { format!("{} and the {} messages in it are deleted on the server. This can't be undone.", f.name, f.total) };
    let title = format!("Delete the folder {} ({})?", f.name, gui.account_label(&f.account));
    let g = gui.weak();
    gui.confirm_in(gui.main_frame().as_ref(), &title, &detail, "Delete Folder", move || if let Some(g) = g.upgrade() {
        send(&g, &f.account, FolderOp::Delete { folder: f.name });
    });
}

/// The folder itself, or with `role` the Trash or Spam of its account.
fn empty(gui: &Gui, node: Option<&Node>, role: Option<&str>) {
    let f = resolve(gui, node).and_then(|f| {
        let Some(role) = role else { return Some(f) };
        let (_, name) = gui.store.special_folder(&f.account, role).ok().flatten()?;
        gui.store.folders().ok()?.into_iter().find(|x| x.account == f.account && x.name == name)
    });
    let Some(f) = f else { return gui.set_status("no such folder in this account", false) };
    if !matches!(f.special.as_deref(), Some("trash" | "junk")) {
        return gui.set_status("only Trash and Spam can be emptied", false);
    }
    let detail = format!("Permanently delete {} messages from {} ({})?", f.total, f.name, gui.account_label(&f.account));
    let g = gui.weak();
    gui.confirm_in(gui.main_frame().as_ref(), &format!("Empty {}?", f.name), &detail, "Empty", move || if let Some(g) = g.upgrade() {
        send(&g, &f.account, FolderOp::Empty { folder: f.name });
    });
}

fn mark_read(gui: &Gui, node: Option<&Node>) {
    let Some(f) = resolve(gui, node) else { return gui.set_status("choose a folder first", false) };
    let (g, paths, cfg) = (gui.weak(), gui.paths.clone(), gui.cfg());
    gui.set_status("Marking folder read…", false);
    runtime::spawn(async move {
        let name = f.name.clone();
        let result = jobs::work("mail", move || {
            thurn_mail::actions::mark_folder_read(&Store::open(&paths)?, &paths, &cfg, &f.account, &f.name)
        }).await;
        let Some(g) = g.upgrade() else { return };
        match result {
            Ok(Ok(n)) => {
                g.set_status(&format!("{name}: {n} marked read"), false);
                g.engine.sync_now();
            }
            Ok(Err(e)) => g.set_status(&format!("{e:#}"), true),
            Err(_) => g.set_status("Could not mark the folder read", true),
        }
        g.reload_folders();
        crate::mail::refresh_rows(&g);
    });
}

fn scan(gui: &Gui, node: Option<&Node>, account: bool, rescan: bool) {
    let target = if account {
        node.and_then(|n| n.key.first()).filter(|key| !key.is_empty()).map(|key| Target::Account(key.clone()))
    } else { resolve(gui, node).map(|f| Target::Folder(f.id)) };
    if let Some(target) = target { gui.start_scan(target, rescan); }
}

/// Read all messages of the folder into the search index again.
fn reindex(gui: &Gui) {
    let Some(Folder { id, name, .. }) = command_folder(gui) else { return gui.set_status("choose a folder first", false) };
    gui.set_status(&format!("rebuilding the search index of {name}…"), false);
    let (g, paths) = (gui.weak(), gui.paths.clone());
    runtime::spawn(async move {
        let result = jobs::work("reindex", move || Store::open(&paths).and_then(|s| s.reindex_folder(id)).map_err(|e| format!("{e:#}"))).await;
        let Some(g) = g.upgrade() else { return };
        match result.and_then(|r| r) {
            Ok(n) => g.set_status(&format!("{name}: {n} messages indexed again"), false),
            Err(e) => g.set_status(&e, true),
        }
    });
}

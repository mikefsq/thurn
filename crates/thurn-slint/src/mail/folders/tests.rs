//! Behaviour of the folder pane and search row.
use super::*;
use crate::{testing::{ElementHandle, ElementQuery, Session}, ui::{dialogs::{MessageDialog, TextDialog}, mail::{PickFolderWindow, SearchEditor, SubscriptionsWindow, VipWindow}}};
use slint::{Model, platform::{Key, PointerEventButton}};
use thurn_app::{accounts, mailbox::{searches::key, unified::CHILDREN}};
use thurn_store::store;

fn folders(s: &Session) -> Folders<'static> {
    // The window outlives every test that asks.
    let window = Box::leak(Box::new(s.gui.main_window()));
    window.global::<Folders>()
}
fn start(count: u32) -> anyhow::Result<Session> {
    let s = Session::new(count)?;
    s.wait(|| labels(&s).len() > 3);
    Ok(s)
}
fn labels(s: &Session) -> Vec<String> { state(&s.gui).shown.borrow().iter().map(|n| n.label.clone()).collect() }
fn index(s: &Session, key: &[String]) -> i32 {
    state(&s.gui).shown.borrow().iter().position(|n| n.key == key).unwrap_or_else(|| panic!("no row {key:?}")) as i32
}
fn folder_index(s: &Session, id: i64) -> i32 {
    state(&s.gui).shown.borrow().iter().position(|n| n.folder == Some(id)).expect("folder row") as i32
}
fn pick(s: &Session, key: &[String]) { reveal(&s.gui, key, false); select_row(&s.gui, index(s, key)); s.settle(); }
/// Tree row on the screen.
fn row(s: &Session, index: i32) -> ElementHandle {
    ElementQuery::from_root(&s.gui.main_window()).match_type_name("TreeRow").find_all().into_iter()
        .find(|e| e.accessible_item_index() == Some(index as usize)).expect("visible row")
}
fn has(s: &Session, label: &str) -> bool { ElementHandle::find_by_accessible_label(&s.gui.main_window(), label).next().is_some() }
fn right_click(s: &Session, index: i32) {
    row(s, index).mock_single_click(PointerEventButton::Right);
    s.settle();
}
/// Drag one tree row to the upper part of another.
fn drag(s: &Session, from: i32, to: i32) {
    let to = row(s, to);
    let (at, size) = (to.absolute_position(), to.size());
    row(s, from).mock_drag(slint::LogicalPosition::new(at.x + size.width / 2., at.y + size.height - 20.), PointerEventButton::Left);
    s.settle();
}
fn escape(s: &Session) { s.key(&s.gui.main_window(), Key::Escape, &[]); }
/// The search box, with all old text gone.
fn type_query(s: &Session, text: &str) {
    search::focus_search(&s.gui);
    s.settle();
    s.key(&s.gui.main_window(), "a", &[Key::Control]);
    s.key(&s.gui.main_window(), Key::Delete, &[]);
    for c in text.chars() { s.key(&s.gui.main_window(), c.to_string(), &[]); }
}
fn hint(s: &Session, term: &str) -> bool { folders(s).get_hints().iter().any(|h| h.term == term || h.label == term) }

#[test]
fn tree_menus_and_account_choices() -> anyhow::Result<()> {
    let s = start(3)?;
    let add = |folder, uid| s.db.insert_headers(folder, &[store::parse_header(uid, b"Subject: Receipt\r\n\r\n", Some(uid.into()), 40, 0)]);
    add(s.first, 9)?;
    add(s.second, 9)?;
    let sent = s.db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    let other = s.db.upsert_folder("second", "Sent Items", None, Some("sent"), true)?;
    s.db.upsert_folder("first", "Projects", Some("/"), None, true)?;
    s.db.upsert_folder("first", "Projects/2026", Some("/"), None, true)?;
    for role in ["drafts", "junk", "trash", "archive"] { s.db.upsert_folder("second", role, None, Some(role), true)?; }
    folders_loaded(&s.gui, s.db.folders()?);
    s.settle();
    let f = folders(&s);
    let w = s.gui.main_window();
    assert_eq!(f.get_inbox_unread(), 2);
    assert_eq!(labels(&s)[1..3], ["Flagged", "Searches"]);
    let gaps: Vec<_> = f.get_rows().iter().map(|r| r.gap).collect();
    assert_eq!(gaps[..4], [false, false, true, true]);
    assert_eq!(gaps.iter().filter(|g| **g).count(), 2);
    s.shot(&w, "tree");
    expand_all(&s.gui, true);
    for u in CHILDREN {
        pick(&s, &u.key());
        assert_eq!(s.gui.view.get(), View::Unified(*u));
        assert!(command_folder(&s.gui).is_none());
    }
    let combined = Unified::child("sent").unwrap();
    pick(&s, &combined.key());
    assert_eq!(s.gui.view_folders(), [sent, other]);
    expand_all(&s.gui, false);
    assert!(selected(&s.gui).is_none());
    expand_all(&s.gui, true);
    assert_eq!(selected(&s.gui).unwrap().key, combined.key());
    s.shot(&w, "tree-open");

    // Account choices stay open for several changes. The last account stays checked.
    right_click(&s, 0);
    assert!(has(&s, "Included accounts"));
    s.shot(&w, "included");
    let name = s.gui.account_label("first");
    let boxes = || ElementQuery::from_root(&w).match_accessible_role(crate::testing::AccessibleRole::Checkbox).find_all().into_iter()
        .find(|e| e.accessible_label().as_deref() == Some(name.as_str())).expect("account box");
    boxes().invoke_accessible_default_action();
    s.settle();
    assert_eq!(s.gui.view_folders(), [other]);
    assert_eq!(f.get_included().iter().map(|a| (a.on, a.locked)).collect::<Vec<_>>(), [(false, false), (true, true)]);
    boxes().invoke_accessible_default_action();
    s.settle();
    assert_eq!(s.gui.view_folders(), [sent, other]);
    escape(&s);
    assert!(!has(&s, "Included accounts"));

    // The menu acts on the clicked row and keeps the selection.
    let before = f.get_selected();
    let account = state(&s.gui).shown.borrow().iter().rposition(is_account).unwrap() as i32;
    right_click(&s, account);
    for title in ["New Folder…", "Mark Folder Read", "Subscriptions…", "Account Settings…", "Expand All Folders", "Collapse All Folders"] {
        assert!(has(&s, title), "{title}");
    }
    assert!(!has(&s, "Rename Folder…") && !has(&s, "Delete Folder…"));
    s.shot(&w, "account-menu");
    s.click(&w, "New Folder…");
    let dialog = s.window::<TextDialog>();
    assert!(dialog.get_caption().contains(&s.gui.account_label("second")));
    s.key(&dialog, Key::Escape, &[]);
    assert_eq!(f.get_selected(), before);

    let trash = state(&s.gui).shown.borrow().iter().position(|n| n.key.first().is_some_and(|k| k == "second") && n.special.as_deref() == Some("trash")).unwrap() as i32;
    let key = node_at(&s.gui, trash).unwrap().key;
    reveal(&s.gui, &key, true);
    s.settle();
    right_click(&s, trash);
    assert!(has(&s, "Rename Folder…") && has(&s, "Empty Trash…") && !has(&s, "Account Settings…"));
    s.click(&w, "Empty Trash…");
    let question = s.window::<MessageDialog>();
    s.key(&question, Key::Escape, &[]);
    Ok(())
}

#[test]
fn keys_move_through_the_tree() -> anyhow::Result<()> {
    let s = start(2)?;
    let w = s.gui.main_window();
    let f = folders(&s);
    let sub = s.db.upsert_folder("first", "Projects", Some("/"), None, true)?;
    folders_loaded(&s.gui, s.db.folders()?);
    assert!(select_folder(&s.gui, s.first));
    focus(&s.gui);
    s.settle();
    s.shot(&w, "tree-focus");
    for (arrow, order) in [(Key::DownArrow, ["second", "first"]), (Key::UpArrow, ["first", "second"])] {
        s.key(&w, arrow, &[Key::Alt]);
        assert_eq!(s.gui.state.borrow().account_order, order);
        assert_eq!(selected(&s.gui).unwrap().folder, Some(s.first));
    }
    s.key(&w, Key::DownArrow, &[]);
    assert_eq!(s.gui.view.get(), View::Folder(sub));
    s.key(&w, Key::LeftArrow, &[]);
    assert_eq!(s.gui.view.get(), View::Folder(s.first));
    s.key(&w, Key::LeftArrow, &[]);
    let at = f.get_selected() as usize;
    assert!(!f.get_rows().row_data(at).unwrap().expanded);
    let mut saved = UiState::default();
    collect_state(&s.gui, &mut saved);
    assert!(saved.collapsed.contains(&vec!["first".to_owned()]));
    s.key(&w, Key::RightArrow, &[]);
    assert!(f.get_rows().row_data(at).unwrap().expanded);
    s.key(&w, Key::F10, &[Key::Shift]);
    assert!(has(&s, "New Folder…"));
    escape(&s);
    s.key(&w, Key::End, &[]);
    assert_eq!(f.get_selected() as usize, f.get_rows().row_count() - 1);
    s.key(&w, Key::Home, &[]);
    assert_eq!(s.gui.view.get(), View::Unified(INBOX));
    // Arrow on the row folds it. The row itself is not selected.
    let account = index(&s, &["first".to_owned()]);
    let count = labels(&s).len();
    f.invoke_toggle(account);
    assert_eq!((labels(&s).len(), f.get_selected()), (count - 1, 0));
    Ok(())
}

#[test]
fn saved_searches_round_trip() -> anyhow::Result<()> {
    let s = start(2)?;
    let g = &s.gui;
    let w = g.main_window();
    let f = folders(&s);
    let file = &g.paths.config_file;
    let root = index(&s, &key(None, None));
    right_click(&s, root);
    assert!(has(&s, "New Search…") && has(&s, "New Folder…"));
    s.click(&w, "New Folder…");
    let dialog = s.window::<TextDialog>();
    dialog.set_text("Work".into());
    s.key(&dialog, Key::Return, &[]);
    assert_eq!(selected(g).unwrap().label, "Work");
    let view = g.view.get();
    s.run("saved-search-new");
    let editor = s.window::<SearchEditor>();
    assert_eq!(editor.get_folder(), 1);
    editor.set_name("Receipts".into());
    editor.set_query("larger:huge".into());
    s.click(&editor, "Save");
    assert!(!editor.get_error().is_empty());
    s.shot(&editor, "search-editor");
    editor.set_query("subject:Receipt".into());
    s.click(&editor, "Save");
    assert_eq!(selected(g).unwrap().label, "Receipts");
    assert_eq!((f.get_text().as_str(), g.view.get()), ("subject:Receipt", view));
    assert!(command_folder(g).is_none());
    // Another query is not the saved one.
    type_query(&s, "x");
    assert!(!is_query(&selected(g).unwrap()));
    saved::update(g, accounts::add_search(file, "Read", "is:read")?);
    assert!(select_folder(g, s.first));
    pick(&s, &key(None, Some("Read")));
    assert_eq!((f.get_text().as_str(), g.view.get()), ("is:read", View::Folder(s.first)));
    assert!(select_folder(g, s.second));
    assert_eq!(query(g), "is:read");
    saved::change_folder(g, Some("Work"), Some("Business"));
    expand_all(g, false);
    s.click(&w, "Saved searches");
    s.click(&w, "Save This Search…");
    let editor = s.window::<SearchEditor>();
    assert_eq!(editor.get_query(), "is:read");
    s.key(&editor, Key::Escape, &[]);
    s.click(&w, "Saved searches");
    s.shot(&w, "star-menu");
    s.click(&w, "Business › Receipts");
    assert_eq!((selected(g).unwrap().label.as_str(), f.get_text().as_str()), ("Receipts", "subject:Receipt"));

    // A search that is not open moves without running.
    let read = index(&s, &key(None, Some("Read")));
    drag(&s, read, index(&s, &key(Some("Business"), None)));
    assert_eq!(g.cfg().searches.iter().find(|x| x.name == "Read").unwrap().folder.as_deref(), Some("Business"));
    assert_eq!(f.get_text(), "subject:Receipt");
    assert_eq!(f.get_drop_row(), -1);
    right_click(&s, index(&s, &key(Some("Business"), Some("Read"))));
    s.click(&w, "Delete Search…");
    let question = s.window::<MessageDialog>();
    s.click(&question, "Delete");
    assert!(!g.cfg().searches.iter().any(|x| x.name == "Read"));
    clear_filters(g);
    assert!(!filtered(g) && query(g).is_empty());
    Ok(())
}

#[test]
fn search_box_completes_terms() -> anyhow::Result<()> {
    let s = start(2)?;
    let g = &s.gui;
    let w = g.main_window();
    let f = folders(&s);
    search::focus_search(g);
    s.settle();
    assert!(hint(&s, "from:"));
    // Native pointer observation must preserve field/suggestion clicks, dismiss
    // even over non-focusable space, and let the next field click reopen it.
    let field = s.labelled(&w, "Search messages").absolute_position();
    w.invoke_dismiss_search_at(field.x + 4., field.y + 4.);
    assert!(hint(&s, "from:"));
    let suggestion = s.labelled(&w, "from:").absolute_position();
    w.invoke_dismiss_search_at(suggestion.x + 4., suggestion.y + 4.);
    assert!(hint(&s, "from:"));
    w.invoke_dismiss_search_at(1., 1.);
    assert_eq!(f.get_hints().row_count(), 0);
    assert_eq!(f.get_text(), "");
    w.invoke_dismiss_search_at(field.x + 4., field.y + 4.);
    s.settle();
    assert!(hint(&s, "from:"));
    s.shot(&w, "hints");
    type_query(&s, "sub");
    assert!(hint(&s, "subject:sub"), "{} {:?}", f.get_text(), f.get_hints().iter().map(|h| h.label).collect::<Vec<_>>());
    s.key(&w, Key::DownArrow, &[]);
    s.key(&w, Key::Tab, &[]);
    assert_eq!(f.get_text(), "subject:");
    type_query(&s, "subject:Test on:2025-04-11");
    s.key(&w, Key::DownArrow, &[]);
    s.key(&w, Key::Return, &[]);
    assert!(has(&s, "Use Date"));
    assert_eq!((f.get_year(), f.get_month(), f.get_day()), (2025, 4, 11));
    s.shot(&w, "dates");
    s.click(&w, "Date 2025-04-11");
    s.shot(&w, "date-picker");
    s.click(&w, "14");
    s.click(&w, "OK");
    s.click(&w, "Use Date");
    assert_eq!(f.get_text(), "subject:Test on:2025-04-14 ");
    type_query(&s, "subject:Test is:un");
    assert!(hint(&s, "is:unread"));
    escape(&s);
    assert_eq!(f.get_text(), "subject:Test is:un");
    escape(&s);
    assert_eq!(f.get_text(), "");
    // The click goes to the hint, not to the list below it.
    type_query(&s, "is:unr");
    s.click(&w, "is:unread");
    assert_eq!(f.get_text(), "is:unread ");
    assert_eq!(query(g), "is:unread");

    type_query(&s, "");
    s.click(&w, "Only flagged messages");
    assert_eq!((query(g).as_str(), f.get_filter_count()), ("is:flagged", 1));
    w.window().set_size(slint::LogicalSize::new(620., 700.));
    s.settle();
    assert!(!has(&s, "Only flagged messages"));
    s.click(&w, "Filters (1)");
    s.shot(&w, "filters");
    s.click(&w, "Has attachments");
    assert_eq!(query(g), "is:flagged has:attachment");
    Ok(())
}

#[test]
fn contacts_complete_senders() -> anyhow::Result<()> {
    let s = start(1)?;
    // Only people who got mail are suggested.
    let sent = s.db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    let raw = b"From: first@example.org\r\nTo: Ann Example <ann@example.org>\r\n\r\nHello";
    s.db.insert_headers(sent, &[store::parse_header(1, raw, Some(1), 50, store::SEEN)])?;
    // Build now rather than when background checks start.
    s.gui.reload_contacts();
    s.wait(|| !s.gui.contacts_reloading());
    type_query(&s, "from:ann");
    s.wait(|| hint(&s, "from:ann@example.org"));
    s.key(&s.gui.main_window(), Key::DownArrow, &[]);
    s.key(&s.gui.main_window(), Key::Return, &[]);
    assert_eq!(folders(&s).get_text(), "from:ann@example.org ");
    Ok(())
}

#[test]
fn vip_senders_and_mailboxes() -> anyhow::Result<()> {
    let s = start(2)?;
    let g = &s.gui;
    let w = g.main_window();
    manage_vips(g, g.main_frame().as_ref());
    let vips = s.window::<VipWindow>();
    s.shot(&vips, "vips-empty");
    vips.set_address("nobody".into());
    s.click(&vips, "Add");
    assert!(!vips.get_error().is_empty());
    vips.set_address("ann@example.org".into());
    s.click(&vips, "Add");
    assert_eq!((vips.get_address().as_str(), vips.get_error().as_str(), vips.get_addresses().row_count()), ("", "", 1));
    assert!(s.db.is_vip("ann@example.org")?);
    s.shot(&vips, "vips");
    s.wait(|| g.folder_state.vips.borrow().len() == 1);
    s.key(&vips, Key::Escape, &[]);
    pick(&s, &vip::key(0));
    assert_eq!(g.view.get(), View::Vip(0));
    let id = g.folder_state.vips.borrow()[0].id;
    pick(&s, &vip::key(id));
    assert_eq!(g.view.get(), View::Vip(id));
    right_click(&s, index(&s, &vip::key(id)));
    assert!(has(&s, "Manage VIP Senders…"));
    s.click(&w, "Remove Sender from VIP");
    s.wait(|| g.folder_state.vips.borrow().is_empty() && g.view.get() == View::Unified(INBOX));
    assert_eq!(selected(g).unwrap().key, INBOX.key());
    Ok(())
}

#[test]
fn drops_file_messages_and_order_accounts() -> anyhow::Result<()> {
    let s = start(2)?;
    let g = &s.gui;
    let f = folders(&s);
    let archive = s.db.upsert_folder("first", "Archive", None, Some("archive"), true)?;
    folders_loaded(g, s.db.folders()?);
    s.settle();
    let accounts = [index(&s, &["first".to_owned()]), index(&s, &["second".to_owned()])];
    drag(&s, accounts[1], accounts[0]);
    assert_eq!(g.state.borrow().account_order, ["second", "first"]);

    let id = s.db.list(&[s.first])?[0].id;
    let mut data = slint::private_unstable_api::re_exports::DataTransfer::default();
    data.set_plain_text(format!("{DRAG_PREFIX}{id}").into());
    let (line, gap) = (25., 8.);
    let at = folder_index(&s, archive);
    let y = at as f32 * line + 2. * gap + line / 2.;
    assert!(f.invoke_drag_over(data.clone(), y, line, gap));
    assert_eq!((f.get_drop_row(), f.get_drop_mark()), (at, area::DropMark::Into));
    s.shot(&g.main_window(), "drop");
    assert!(!f.invoke_drag_over(data.clone(), line / 2., line, gap));
    assert!(f.invoke_dropped(data, false, y, line, gap));
    s.wait(|| g.last_move.borrow().is_some());
    assert_eq!(*g.last_move.borrow(), Some(("first".into(), "Archive".into())));
    assert_eq!(f.get_drop_row(), -1);

    // A real drag from the list.
    g.last_move.take();
    s.wait(|| g.main_window().global::<area::Messages>().get_rows().row_count() > 0);
    let mail = ElementQuery::from_root(&g.main_window()).match_type_name("MessageLine").find_all().into_iter()
        .find(|e| e.accessible_label().is_some_and(|l| l.contains("Ann Example")) && {
            e.mock_single_click(PointerEventButton::Left);
            s.settle();
            crate::mail::selected_row(g).is_some_and(|r| r.folder_id == s.first)
        }).expect("message in first");
    let to = row(&s, at);
    let (pos, size) = (to.absolute_position(), to.size());
    mail.mock_drag(slint::LogicalPosition::new(pos.x + size.width / 2., pos.y + size.height / 2.), PointerEventButton::Left);
    s.wait(|| g.last_move.borrow().is_some());
    Ok(())
}

#[test]
fn picker_filters_and_goes() -> anyhow::Result<()> {
    let s = start(1)?;
    let g = &s.gui;
    s.db.upsert_folder("first", "Archive", None, Some("archive"), true)?;
    let second = s.db.upsert_folder("second", "Archive", None, Some("archive"), true)?;
    folders_loaded(g, s.db.folders()?);
    s.run("go-folder");
    let pick = s.window::<PickFolderWindow>();
    s.shot(&pick, "pick-folder");
    assert_eq!(pick.get_folders().row_count(), 4);
    let clear = |n: usize| for _ in 0..n { s.key(&pick, Key::Backspace, &[]); };
    for c in "missing".chars() { s.key(&pick, c.to_string(), &[]); }
    assert_eq!((pick.get_current(), pick.get_hint().as_str()), (-1, "No folders match “missing”"));
    s.key(&pick, Key::Return, &[]);
    assert!(g.frames.find::<PickFolderWindow>().is_some());
    clear(7);
    for c in "arch".chars() { s.key(&pick, c.to_string(), &[]); }
    assert_eq!(pick.get_folders().row_count(), 2);
    // Escape empties the filter first.
    s.key(&pick, Key::Escape, &[]);
    assert_eq!(pick.get_folders().row_count(), 4);
    for c in "arch".chars() { s.key(&pick, c.to_string(), &[]); }
    s.key(&pick, Key::DownArrow, &[]);
    s.key(&pick, Key::Return, &[]);
    assert_eq!(g.view.get(), View::Folder(second));
    assert!(g.frames.find::<PickFolderWindow>().is_none());

    pick_folder(g, "Move 1 message", "Move", |_| false, &HashMap::new(), |_, _| panic!("no destination"));
    let empty = s.window::<PickFolderWindow>();
    assert!(empty.get_hint().starts_with("No available") && empty.get_current() == -1);
    Ok(())
}

#[test]
fn subscriptions_report_a_dead_server() -> anyhow::Result<()> {
    let s = start(1)?;
    assert!(select_folder(&s.gui, s.first));
    s.run("subscriptions");
    let w = s.window::<SubscriptionsWindow>();
    s.wait(|| w.get_loading().starts_with("No response from the server"));
    s.shot(&w, "subscriptions-error");
    w.set_loading("".into());
    w.set_folders(ModelRc::new(VecModel::from_iter([("INBOX", 0, true), ("Projects", 0, false), ("Projects/2026", 1, false)].map(|(name, depth, locked)| area::ServerFolderRow {
        index: 0, leaf: name.rsplit('/').next().unwrap().into(), name: name.into(), depth, on: true, locked,
    }))));
    s.shot(&w, "subscriptions");
    Ok(())
}

#[test]
fn drag_near_the_edge_scrolls() -> anyhow::Result<()> {
    use slint::{LogicalPosition, platform::WindowEvent};
    let s = start(1)?;
    let w = s.gui.main_window();
    for i in 0..60 { s.db.upsert_folder("first", &format!("Folder {i:02}"), None, None, true)?; }
    folders_loaded(&s.gui, s.db.folders()?);
    s.settle();
    let source = row(&s, index(&s, &["first".to_owned()]));
    let start = source.absolute_position();
    let send = |event| w.window().dispatch_event(event);
    let at = |y| LogicalPosition::new(60., y);
    send(WindowEvent::PointerPressed { position: at(start.y + 20.), button: PointerEventButton::Left });
    for y in [300., 500., 700., 836.] { send(WindowEvent::PointerMoved { position: at(y) }); s.settle(); }
    let top = || ElementQuery::from_root(&w).match_type_name("TreeRow").find_all().iter().filter_map(|e| e.accessible_item_index()).min();
    s.wait(|| top().is_some_and(|i| i > 10));
    send(WindowEvent::PointerReleased { position: at(836.), button: PointerEventButton::Left });
    s.settle();
    assert_eq!(folders(&s).get_drop_row(), -1);
    // Without smooth scrolling the wheel moves the tree at once.
    std::sync::Arc::make_mut(&mut *s.gui.cfg.borrow_mut()).view.smooth_scrolling = false;
    send(WindowEvent::PointerScrolled { position: at(400.), delta_x: 0., delta_y: 9999. });
    assert_eq!(top(), Some(0));
    Ok(())
}

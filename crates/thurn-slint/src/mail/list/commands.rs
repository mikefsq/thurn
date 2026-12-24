//! Commands on the selected messages, and keys, clicks and drags in the list.
use super::{area, bridge, cells, columns, load, state, transfer, view};
use crate::{Gui, mail::{folders, message_window, shell}};
use area::{RowMenu, ScanMenu, SentCopy};
use slint::{ModelRc, SharedString, VecModel, private_unstable_api::re_exports::DataTransfer, language::KeyEvent, platform::Key};
use std::{cell::{Cell, RefCell}, rc::Rc};
use thurn_app::{config::ClamMode, mailbox::{bulk::{BATCH, Change}, marks, scans}};
use thurn_mail::{actions::Target, compose::SentAction};
use thurn_store::store::{self, Row};

#[derive(Default)]
pub struct State {
    current: Cell<Option<i64>>,
    back: RefCell<Vec<i64>>,
    forward: RefCell<Vec<i64>>,
    /// Row and sender under the open context menu.
    clicked: RefCell<Option<(Row, String)>>,
    copies: RefCell<Vec<Row>>,
    /// Messages under a running drag.
    dragged: RefCell<Vec<i64>>,
}

fn own(gui: &Gui) -> &State { &state(gui).commands }

fn large(gui: &Gui) -> bool { view::rows(gui).borrow().selected.len() > BATCH }

fn selected_rows(gui: &Gui) -> Vec<Row> { view::rows(gui).borrow_mut().selected_rows() }

pub fn install(gui: &Rc<Gui>) {
    let c = &gui.commands;
    for (name, target) in [("delete", Target::Trash), ("archive", Target::Archive), ("junk", Target::Junk)] {
        c.add(name, move |g, _| if large(g) { bulk(g, Change::Move(target.clone()), false); } else { g.act_rows(selected_rows(g), target.clone()); });
    }
    for (name, flag) in [("toggle-read", store::SEEN), ("toggle-flag", store::FLAGGED)] {
        c.add(name, move |g, _| {
            if large(g) { return bulk(g, Change::Flag(flag, None), false); }
            let rows = selected_rows(g);
            let on = rows.iter().any(|r| r.flags & flag == 0);
            g.set_flags(rows, flag, on);
        });
    }
    for (name, read) in [("mark-selection-read", true), ("mark-selection-unread", false)] {
        c.add(name, move |g, _| {
            let threads: usize = if large(g) { usize::MAX } else { view::rows(g).borrow_mut().selected_items().iter().map(|i| i.count).sum() };
            if threads > BATCH { return bulk(g, Change::Flag(store::SEEN, Some(read)), true); }
            let rows = view::rows(g).borrow_mut().read_targets();
            g.set_flags(rows, store::SEEN, read);
        });
    }
    // More than any menu shows. A missing tag does nothing.
    for n in 0..=64_usize {
        c.add(format!("tag-{n}"), move |g, _| {
            let tag = n.checked_sub(1);
            if large(g) { bulk(g, Change::Tag(tag), false); } else { g.toggle_tag(selected_rows(g), tag); }
        });
    }
    for name in ["flag-color", "set-priority"] {
        c.add(name, move |g, value| {
            let Some(mark) = marks::parse(name, value) else { return };
            if large(g) { return bulk(g, Change::Mark(mark), false); }
            if let Err(e) = g.apply_mark(selected_rows(g), mark) { g.set_status(&format!("Could not update messages: {e:#}"), true); }
        });
    }
    c.add("mute", |g, _| {
        if g.threaded.get() && !load::whole(g) { return; }
        let Some(row) = super::selected_row(g) else { return };
        let thread = if g.threaded.get() { super::thread_of(g, row.id) } else { vec![row.clone()] };
        g.toggle_mute(&row, thread);
    });
    c.add("block", |g, _| block(g));
    c.add("move", |g, _| transfer::ask(g, true));
    c.add("copy", |g, _| transfer::ask(g, false));
    c.add("move-again", |g, _| transfer::again(g));
    c.add("select-thread", |g, _| {
        if !load::whole(g) { return; }
        if let Err(e) = view::edit(g, false, |r| r.select_conversations()) { g.set_status(&format!("{e:#}"), true); }
        super::show(g, false);
    });
    for (name, open) in [("threads-expand", true), ("threads-collapse", false)] {
        c.add(name, move |g, _| if load::whole(g) {
            view::edit(g, false, |r| r.set_all_open(open));
            super::show(g, false);
        });
    }
    c.add("threads", |g, _| {
        g.threaded.set(!g.threaded.get());
        load::threading_changed(g);
        g.commands_changed();
        g.save_state();
    });
    c.check("threads", |g, _| g.threaded.get());
    for (name, forward, unread) in [("go-next", true, false), ("go-prev", false, false), ("go-next-unread", true, true), ("go-prev-unread", false, true)] {
        c.add(name, move |g, _| go(g, forward, unread));
    }
    for (name, forward) in [("go-next-thread", true), ("go-prev-thread", false)] { c.add(name, move |g, _| go_thread(g, forward)); }
    c.add("go-back", |g, _| step_history(g, true));
    c.add("go-forward", |g, _| step_history(g, false));
    for (name, rescan) in [("scan-message", false), ("rescan-message", true)] {
        c.add(name, move |g, _| {
            let Some(row) = super::selected_row(g) else { return };
            let fetch = !row.has_body || g.store.is_partial(row.id).unwrap_or(false);
            g.start_scan(scans::Target::Message { id: row.id, fetch, batch: false }, rescan);
        });
    }
    c.add("apply-rules", |g, _| g.apply_rules(super::selected_ids(g), "the selected messages"));
    c.add("run-rules-folder", |g, _| if load::whole(g) { g.apply_rules(view::rows(g).borrow().all_ids(), "this folder"); });
    c.add("rule-from-message", |g, _| match super::selected_row(g) {
        Some(row) => g.rule_from_message(&row),
        None => g.set_status("Select one message to create a rule.", false),
    });
    c.add("task-from-message", |g, _| match super::selected_row(g) {
        Some(row) => g.task_from_message(&row),
        None => g.set_status("Select a message first.", false),
    });
    connect(gui);
}

fn connect(gui: &Rc<Gui>) {
    bridge(gui, |m| {
        let g = gui.weak();
        m.on_press(move |row, extend, toggle| if let Some(g) = g.upgrade() {
            crate::latency::input(crate::latency::Kind::Reader, || press(&g, row as usize, extend, toggle));
        });
        let g = gui.weak();
        m.on_release(move |row| if let Some(g) = g.upgrade() && view::rows(&g).borrow().selected.len() > 1 {
            crate::latency::input(crate::latency::Kind::Reader, || pick_clicked(&g, row as usize, Pick::Only));
        });
        let g = gui.weak();
        m.on_activate(move |row| if let Some(g) = g.upgrade() { activate(&g, row as usize); });
        let g = gui.weak();
        m.on_open_menu(move |row| g.upgrade().is_some_and(|g| fill_menu(&g, usize::try_from(row).ok())));
        let g = gui.weak();
        m.on_key(move |event| g.upgrade().is_some_and(|g| key(&g, &event)));
        let g = gui.weak();
        m.on_flag(move |row| if let Some(g) = g.upgrade() && let Some(r) = row_at(&g, row) {
            let on = r.flags & store::FLAGGED == 0;
            g.set_flags(vec![r], store::FLAGGED, on);
        });
        let g = gui.weak();
        m.on_toggle_thread(move |row| if let Some(g) = g.upgrade() {
            view::edit(&g, false, |r| r.toggle(row as usize));
            super::show(&g, false);
        });
        let g = gui.weak();
        m.on_find_copies(move |row| g.upgrade().is_some_and(|g| find_copies(&g, row)));
        let g = gui.weak();
        m.on_open_copy(move |i| if let Some(g) = g.upgrade() {
            let row = own(&g).copies.borrow().get(i as usize).cloned();
            if let Some(row) = row { message_window::open_related(&g, row); }
        });
        let g = gui.weak();
        m.on_drag_data(move |row, held| g.upgrade().map(|g| drag_data(&g, row as usize, held)).unwrap_or_default());
        let g = gui.weak();
        m.on_menu_action(move |name| if let Some(g) = g.upgrade() {
            let Some((row, sender)) = own(&g).clicked.borrow().clone() else { return };
            match name.as_str() {
                "vip" => folders::toggle_vip(&g, &sender),
                "task" => g.task_from_message(&row),
                _ => g.rule_from_message(&row),
            }
        });
        let g = gui.weak();
        m.on_wheel(move |delta| g.upgrade().is_some_and(|g| wheel(&g, delta)));
        let g = gui.weak();
        m.on_clear_filters(move || if let Some(g) = g.upgrade() { folders::clear_filters(&g); });
        let g = gui.weak();
        m.on_retry(move || if let Some(g) = g.upgrade() { load::reload(&g); });
    });
}

fn row_at(gui: &Gui, pos: i32) -> Option<Row> { view::rows(gui).borrow_mut().line(usize::try_from(pos).ok()?).map(|i| i.row) }

fn bulk(gui: &Gui, change: Change, threads: bool) {
    let ids = view::rows(gui).borrow().selection_ids(threads);
    let ids = match ids { Ok(ids) => ids, Err(e) => return gui.set_status(&format!("{e:#}"), true) };
    let tag = match &change { Change::Tag(Some(n)) => gui.cfg().tags().get(*n).map(|t| t.keyword()), _ => None };
    gui.with_selection(ids, tag, move |app, selection| app.start_batches(selection, change));
}

fn block(gui: &Rc<Gui>) {
    let Some(row) = super::selected_row(gui) else { return };
    let Some(addr) = gui.unblock_sender(row.id) else { return };
    let g = gui.clone();
    thurn_app::runtime::spawn(async move {
        let parent = g.main_frame();
        let answer = g.choose(parent.as_ref(), &format!("Block {addr}?"),
            "New mail from this address goes to the Spam folder, and the spam filter learns from it. Unblock it the same way.",
            &["Cancel", "Block", "Block and Move This to Spam"], Some(1)).await;
        if answer > 0 { g.block_sender(row, &addr, answer == 2); }
    });
}

#[derive(Clone, Copy, PartialEq)]
enum Pick { Only, Extend { add: bool }, Toggle, Cursor }

/// Move the keyboard row to `pos` and change the selection with it.
fn pick(gui: &Gui, pos: usize, how: Pick) { pick_selection(gui, pos, how, false); }

fn pick_clicked(gui: &Gui, pos: usize, how: Pick) { pick_selection(gui, pos, how, true); }

fn pick_selection(gui: &Gui, pos: usize, how: Pick, clicked: bool) {
    view::edit(gui, false, |r| {
        if pos >= r.len() { return; }
        r.repaint(r.cursor..r.cursor + 1);
        r.cursor = pos;
        r.repaint(pos..pos + 1);
        match how {
            Pick::Cursor => return,
            Pick::Extend { add } => {
                if !add { r.clear_selection(); }
                return r.select(r.anchor.min(pos)..r.anchor.max(pos) + 1);
            }
            Pick::Toggle if r.selected.contains(pos) => r.deselect(pos..pos + 1),
            Pick::Toggle => r.select(pos..pos + 1),
            Pick::Only => {
                r.clear_selection();
                r.select(pos..pos + 1);
            }
        }
        r.anchor = pos;
    });
    if how != Pick::Cursor {
        if clicked { super::show_clicked(gui); } else { super::show(gui, false); }
    }
}

fn press(gui: &Gui, pos: usize, extend: bool, toggle: bool) {
    let how = match (extend, toggle) {
        (true, add) => Pick::Extend { add },
        (_, true) => Pick::Toggle,
        // One of several selected rows can start a drag of all. Its release picks it alone.
        _ if view::rows(gui).borrow().selected.contains(pos) => Pick::Cursor,
        _ => Pick::Only,
    };
    pick_clicked(gui, pos, how);
}

fn activate(gui: &Gui, pos: usize) {
    pick(gui, pos, Pick::Only);
    let Some(row) = super::selected_row(gui) else { return };
    match gui.store.folder_special(row.folder_id).ok().flatten().as_deref() {
        Some("drafts") => gui.compose_for("edit", row, None),
        Some("templates") => gui.compose_for("template", row, None),
        _ => message_window::open_message(gui, row),
    }
}

pub fn select_all(gui: &Gui) {
    if !load::whole(gui) { return; }
    view::edit(gui, false, |r| r.select(0..usize::MAX));
    super::show(gui, false);
}

fn key(gui: &Rc<Gui>, event: &KeyEvent) -> bool {
    let (text, mods) = (event.text.as_str(), &event.modifiers);
    let is = |key: Key| SharedString::from(key) == text;
    if mods.alt || mods.meta { return false; }
    let (len, cursor, first) = {
        let rows = view::rows(gui).borrow();
        (rows.len(), rows.cursor, rows.selected.first())
    };
    if len == 0 { return false; }
    let page = (bridge(gui, |m| m.get_height() / m.get_row_height()) as usize).max(1);
    let to = if is(Key::UpArrow) { Some(cursor.saturating_sub(1)) }
        else if is(Key::DownArrow) { Some(cursor + 1) }
        else if is(Key::PageUp) { Some(cursor.saturating_sub(page)) }
        else if is(Key::PageDown) { Some(cursor + page) }
        else if is(Key::Home) { Some(0) }
        else if is(Key::End) { Some(len - 1) } else { None };
    if let Some(to) = to {
        // Without a selection the first arrow key takes the row it starts from.
        let to = if first.is_none() && !mods.control && (is(Key::DownArrow) || is(Key::UpArrow)) { cursor } else { to }.min(len - 1);
        pick(gui, to, if mods.shift { Pick::Extend { add: mods.control } } else if mods.control { Pick::Cursor } else { Pick::Only });
        view::show_row(gui, to);
        return true;
    }
    if text == " " {
        pick(gui, cursor, if mods.shift { Pick::Extend { add: true } } else { Pick::Toggle });
        return true;
    }
    if mods.control {
        match text {
            "a" | "/" if !mods.shift => select_all(gui),
            "A" | "a" | "\\" => { view::edit(gui, false, |r| r.clear_selection()); super::show(gui, false); }
            _ => return false,
        }
        return true;
    }
    if is(Key::Return) { activate(gui, cursor); return true; }
    if is(Key::Delete) { gui.run("delete", ""); return true; }
    let open = is(Key::RightArrow) || text == "+";
    if (open || is(Key::LeftArrow) || text == "-") && let Some(p) = first {
        let Some(item) = view::rows(gui).borrow_mut().line(p) else { return false };
        if open {
            if item.depth > 0 || item.count <= 1 { return false; }
        } else if item.depth > 0 {
            let root = view::rows(gui).borrow_mut().thread_line(p);
            if let Some(root) = root { pick(gui, root, Pick::Only); view::show_row(gui, root); }
            return true;
        } else if !item.open { return true; }
        view::edit(gui, false, |r| r.set_open(p, open));
        super::show(gui, false);
        return true;
    }
    !mods.shift && shell::list_letter(gui, text)
}

/// False leaves the step to the animated scrolling of the list.
fn wheel(gui: &Gui, delta: f32) -> bool {
    if delta == 0. { return false; }
    let cfg = gui.cfg();
    // shortcut: a mouse wheel is told from a touchpad by its whole steps of 60 px, replace once Slint reports the device.
    let rows = match cfg.view.list_scroll_lines.filter(|n| *n > 0. && delta % 60. == 0.) {
        Some(lines) => f64::from(delta) / 60. * lines,
        None if cfg.view.smooth_scrolling => return false,
        None => f64::from(delta / bridge(gui, |m| m.get_row_height())),
    };
    view::scroll_to(gui, view::top(gui) - rows);
    true
}

fn fill_menu(gui: &Gui, pos: Option<usize>) -> bool {
    let Some(pos) = pos.or_else(|| view::rows(gui).borrow().selected.first()) else { return false };
    if !view::rows(gui).borrow().selected.contains(pos) { pick(gui, pos, Pick::Only); }
    let row = view::rows(gui).borrow_mut().line(pos).map(|i| i.row);
    let sender = row.as_ref().and_then(|r| gui.store.sender_addr(r.id).ok().flatten()).filter(|a| thurn_app::accounts::valid_mailbox(a));
    let mut menu = RowMenu {
        known: row.is_some(),
        vip: sender.as_ref().map_or("", |a| if gui.store.is_vip(a).unwrap_or(false) { "Remove Sender from VIP" } else { "Add Sender to VIP" }).into(),
        scan: if gui.cfg().filters.virus == ClamMode::Off { ScanMenu::None }
            else if gui.manual_scan.borrow().is_some() { ScanMenu::Cancel }
            else if super::selected_row(gui).is_some() { ScanMenu::Scan } else { ScanMenu::None },
        tags: ModelRc::new(VecModel::from_iter(gui.cfg().tags().iter().enumerate()
            .map(|(i, t)| SharedString::from(if i < 9 { format!("{}   ({})", t.name, i + 1) } else { t.name.clone() })))),
        ..Default::default()
    };
    if large(gui) { (menu.read, menu.unread) = ("Mark Selection Read".into(), "Mark Selection Unread".into()); }
    else {
        let (label, read) = view::rows(gui).borrow_mut().read_action();
        if read { menu.read = label.into(); } else { menu.unread = label.into(); }
    }
    own(gui).clicked.replace(row.map(|r| (r, sender.unwrap_or_default())));
    bridge(gui, |m| m.set_menu(menu));
    true
}

/// Replies and forwards of this message, for the picker. False when there is nothing to show.
fn find_copies(gui: &Gui, pos: i32) -> bool {
    let Some(row) = row_at(gui, pos) else { return false };
    let copies = match gui.store.sent_history(row.id) {
        Ok(rows) => rows.into_iter().filter(|(_, r)| gui.account_of(r.folder_id).is_some_and(|a| gui.is_mail_account(&a))).collect::<Vec<_>>(),
        Err(e) => { gui.set_status(&format!("Could not look up sent messages: {e}"), true); return false; }
    };
    let shown: Vec<_> = copies.iter().map(|(action, r)| {
        let kind = match action { SentAction::Reply => "Reply", SentAction::Forward => "Forward" };
        SentCopy { text: format!("{kind}  ·  {}  ·  {}", cells::full_date(r.date), r.recipients).into(), tip: r.subject.as_str().into() }
    }).collect();
    bridge(gui, |m| {
        m.set_copies_note(if shown.is_empty() { "No matching sent copy is available." } else { "" }.into());
        m.set_copies(ModelRc::new(VecModel::from(shown)));
    });
    own(gui).copies.replace(copies.into_iter().map(|(_, r)| r).collect());
    true
}

/// Pointer outside the window during a drag. Slint drags stay inside, so macOS takes over with .eml files.
#[cfg(target_os = "macos")]
pub fn drag_out(gui: &Rc<Gui>) {
    let ids = own(gui).dragged.take();
    if ids.is_empty() { return; }
    let (g, paths) = (gui.clone(), gui.paths.clone());
    thurn_app::runtime::spawn(async move {
        match thurn_app::jobs::work("drag", move || thurn_app::export::for_drag(&paths, &ids)).await {
            // The button may be up again by now.
            Ok(Ok(files)) => { crate::system::macos::drag_files(&files); }
            Ok(Err(e)) => g.set_status(&format!("{e:#}"), true),
            Err(_) => g.set_status("Export interrupted", true),
        }
    });
}

#[cfg(target_os = "macos")]
pub fn drag_over(gui: &Gui) { own(gui).dragged.take(); }

/// The folder pane takes these ids.
fn drag_data(gui: &Gui, pos: usize, held: bool) -> DataTransfer {
    let mut data = DataTransfer::default();
    let ids = if held {
        let rows = view::rows(gui).borrow();
        if !rows.selected.contains(pos) { return data; }
        rows.selection_ids(false).unwrap_or_default()
    } else { vec![] };
    if held { own(gui).dragged.replace(ids.clone()); }
    let ids: Vec<_> = ids.iter().map(i64::to_string).collect();
    data.set_plain_text(format!("{}{}", folders::DRAG_PREFIX, ids.join(",")).into());
    data
}

fn go(gui: &Gui, forward: bool, unread: bool) {
    let here = super::selected_row(gui).map(|r| r.id);
    let next = view::rows(gui).borrow().neighbor(here, forward, unread, false);
    match next {
        Some(id) => super::go_to(gui, id),
        None if load::opening(gui) => gui.set_status("Loading more messages…", false),
        None => gui.set_status(if unread { "No further unread messages" } else { "no more messages" }, false),
    }
}

fn go_thread(gui: &Gui, forward: bool) {
    if !load::whole(gui) { return; }
    let Some(here) = super::selected_row(gui) else { return go(gui, forward, false) };
    let next = view::rows(gui).borrow().neighbor(Some(here.id), forward, false, true);
    match next {
        Some(id) => super::go_to(gui, id),
        None => gui.set_status("no more threads", false),
    }
}

/// Remember the message that was open, for Back.
pub fn visited(gui: &Gui) {
    let (s, now) = (own(gui), super::selected_row(gui).map(|r| r.id));
    if now.is_none() || now == s.current.get() { return; }
    if let Some(previous) = s.current.replace(now) {
        s.back.borrow_mut().push(previous);
        s.forward.borrow_mut().clear();
    }
}

fn step_history(gui: &Gui, back: bool) {
    if !load::whole(gui) { return; }
    let s = own(gui);
    let (from, to) = if back { (&s.back, &s.forward) } else { (&s.forward, &s.back) };
    let Some(id) = from.borrow_mut().pop() else {
        return gui.set_status(if back { "nothing to go back to" } else { "nothing to go forward to" }, false);
    };
    if let Some(current) = s.current.get() { to.borrow_mut().push(current); }
    if !super::contains(gui, id) { return gui.set_status("Message not found in this list", false); }
    s.current.set(Some(id));
    super::go_to(gui, id);
}

/// Column commands work in the column layout only.
pub fn layout_changed(gui: &Gui) {
    let layout = gui.state.borrow().layout;
    let top = view::top(gui);
    bridge(gui, |m| {
        m.set_multiline(layout.multiline);
        m.set_preview_lines(layout.preview_lines as i32);
    });
    for name in columns::commands() { gui.enable(&name, !layout.multiline); }
    gui.enable("reset-columns", !layout.multiline);
    // Row heights changed, the row at the top did not.
    view::scroll_to(gui, top);
    super::snippets::schedule(gui);
}

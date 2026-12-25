//! Behaviour of the message list.
use super::{area, bridge, load, rows::Rows, state, view};
use crate::{Gui, mail::folders, testing::{Session, ElementHandle}, ui::mail::{FolderSourceWindow, MainWindow, PickFolderWindow}};
use slint::{ComponentHandle, Model, platform::{Key, PointerEventButton}};
use std::{collections::HashMap, time::{Duration, Instant}};
use thurn_app::mailbox::{View, list::PreparedRows};
use thurn_base::Paths;
use thurn_store::store::{self, Row, Store, browse::Browse};

pub fn row(id: i64) -> Row {
    Row {
        id, folder_id: 1, date: id, sender: String::new(), subject: String::new(), flags: 0, draft_schedule: None,
        sent_actions: 0, latest_sent_action: None, has_body: false, message_id: None, refs: String::new(), check: 0,
        vip: false, new_sender: false, attachment: false, flag_color: Default::default(), priority: Default::default(),
        keywords: String::new(), recipients: String::new(), size: 0,
    }
}

fn header(uid: u32, extra: &str, flags: u8) -> store::Header {
    let raw = format!("From: Ann Example <ann@example.org>\r\nTo: Bob <bob@example.org>\r\nSubject: Message {uid}\r\nMessage-ID: <m{uid}@x>\r\n{extra}\r\nHello {uid}");
    store::parse_header(uid, raw.as_bytes(), Some(1_750_000_000 + i64::from(uid) * 3600), 5000, flags)
}

fn total(g: &Gui) -> usize { view::rows(g).borrow().total() }
#[track_caller]
fn loaded(s: &Session, n: usize) { s.wait(|| !state(&s.gui).load.loading() && total(&s.gui) == n); }
fn id_at(g: &Gui, pos: usize) -> i64 { view::rows(g).borrow_mut().line(pos).unwrap().row.id }
fn text(w: &MainWindow) -> String { w.global::<area::Messages>().get_feedback().title.into() }
fn shown(g: &Gui, pos: usize) -> area::MessageRow { bridge(g, |m| m.get_rows()).row_data(pos).unwrap() }

/// Fourteen messages, two of them replies to the first.
fn scopes(mut list: Rows, id: impl Fn(i64) -> i64) -> anyhow::Result<()> {
    list.select_ids(&[id(3)]);
    assert_eq!(list.scope(), (1, Some(3)));
    assert_eq!(list.selection_ids(false)?, [id(3)]);
    list.select_conversations()?;
    assert_eq!(list.selection_ids(false)?.len(), 3);
    assert_eq!(list.scope().0, 3);
    list.set_all_open(false);
    list.clear_selection();
    list.select(0..usize::MAX);
    assert_eq!(list.scope(), (12, Some(14)));
    list.select_conversations()?;
    assert_eq!((list.scope(), list.selection_ids(false)?.len()), ((14, Some(14)), 14));
    list.set_all_open(false);
    list.select_ids(&[id(3), id(5)]);
    list.select_conversations()?;
    assert_eq!((list.scope().0, list.selection_ids(false)?.len()), (4, 4));
    let line = list.selected.first().unwrap();
    list.deselect(line..line + 1);
    assert_eq!(list.scope().0, list.selection_ids(false)?.len());
    Ok(())
}

#[test]
fn selection_scope_counts_conversations_once() -> anyhow::Result<()> {
    let rows = (1..=14).rev().map(|id| {
        let mut r = row(id);
        r.message_id = Some(format!("id{id}"));
        if matches!(id, 2 | 3) { r.refs = "id1".into(); }
        r
    }).collect();
    scopes(Rows::new(PreparedRows::build(rows, true, None, &HashMap::new())), |id| id)?;

    let dir = tempfile::tempdir()?;
    #[cfg(unix)]
    std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
    let db = Store::open(&paths)?;
    let folder = db.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    let headers: Vec<_> = (1..=14).map(|n| header(n, if matches!(n, 2 | 3) { "References: <m1@x>\r\n" } else { "" }, 1)).collect();
    db.insert_headers(folder, &headers)?;
    let ids = db.ids_for_uids(folder, &(1..=14).collect::<Vec<_>>())?;
    let index = Browse::new(Store::open_browser(&paths)?, &[folder], true, None, &[])?;
    scopes(Rows::new(PreparedRows::paged(index, paths, &[])?), |n| ids[n as usize - 1])
}

#[test]
fn new_mail_scrolls_into_view_only_near_the_top() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| { db.insert_headers(f, &(1..=200).map(|n| header(n, "", 1)).collect::<Vec<_>>())?; Ok(()) })?;
    let g = &s.gui;
    loaded(&s, 400);
    assert!(folders::select_folder(g, s.first));
    loaded(&s, 200);
    let top = || (id_at(g, view::top(g).round() as usize), view::top(g).round() as usize);
    let uid = std::cell::Cell::new(200);
    // Refresh now: the list waits between refreshes, and this test needs a dozen.
    let stale = || { super::rows_stale(g, Some(s.first)); super::refresh_rows(g); };
    let deliver = |n: u32, refs: &str| {
        for _ in 0..n {
            uid.set(uid.get() + 1);
            s.db.insert_headers(s.first, &[header(uid.get(), refs, 0)]).unwrap();
        }
        stale();
        loaded(&s, uid.get() as usize);
        s.db.max_message_id().unwrap()
    };
    let selected = id_at(g, 1);
    super::go_to(g, selected);
    for n in [1, 3] { assert_eq!((deliver(n, ""), 0), top(), "at the top"); }
    assert_eq!(super::selected_row(g).unwrap().id, selected);
    for rows in [1, 3] {
        view::scroll_to(g, f64::from(rows));
        assert_eq!((deliver(2, ""), 0), top(), "{rows} rows from the top");
    }
    for rows in [4, 20] {
        view::scroll_to(g, rows as f64);
        let reading = top().0;
        deliver(2, "");
        assert_eq!(top(), (reading, rows + 2), "{rows} rows from the top");
        s.settle();
        assert_eq!(top(), (reading, rows + 2), "after layout");
    }
    // Nothing arrived, so nothing moves.
    view::scroll_to(g, 2.);
    let reading = top().0;
    s.db.set_flag(reading, store::SEEN, true)?;
    stale();
    s.wait(|| !shown(g, 2).unread);
    assert_eq!(top(), (reading, 2));
    // A reply replaces the line of the first conversation without moving it.
    let last = uid.get();
    assert_eq!((deliver(1, &format!("References: <m{last}@x>\r\n")), 0), top());
    for (rows, follows) in [(0, true), (2, true), (20, false)] {
        view::scroll_to(g, rows as f64);
        let reading = top().0;
        uid.set(uid.get() + 1);
        s.db.insert_headers(s.first, &[header(uid.get(), "", 0)])?;
        super::reload_rows(g);
        loaded(&s, uid.get() as usize);
        assert_eq!(top(), if follows { (s.db.max_message_id()?, 0) } else { (reading, rows + 1) }, "reload {rows} rows from the top");
    }
    Ok(())
}

#[test]
fn feedback_names_the_open_mailbox() -> anyhow::Result<()> {
    let s = Session::new(20)?;
    let (g, w) = (&s.gui, s.window::<MainWindow>());
    loaded(&s, 40);
    assert_eq!(text(&w), "");
    w.global::<area::Folders>().set_text("subject:nonexistent".into());
    super::reload_rows(g);
    assert_eq!(text(&w), "Searching…");
    s.wait(|| text(&w) == "No matches in All Inboxes");
    s.shot(&w, "no-matches");
    assert!(folders::select_folder(g, s.first));
    s.wait(|| text(&w) == "No matches in first");
    s.click(&w, "Clear Filters");
    loaded(&s, 20);
    assert!(text(&w).is_empty() && g.view.get() == View::Folder(s.first) && folders::query(g).is_empty());
    w.global::<area::Folders>().set_text("is:invalid".into());
    super::reload_rows(g);
    s.wait(|| text(&w) == "Search failed");
    let f = w.global::<area::Messages>().get_feedback();
    assert!(f.clear && !f.retry && f.detail.contains("invalid"));
    s.click(&w, "Clear Filters");
    loaded(&s, 20);
    let empty = s.db.upsert_folder("first", "Empty", None, None, true)?;
    g.reload_folders();
    s.wait(|| view::look(g).borrow().names.contains_key(&empty));
    assert!(folders::select_folder(g, empty));
    s.wait(|| text(&w) == "first/Empty is empty");
    load::failed(g, &anyhow::anyhow!("read error"));
    assert_eq!(text(&w), "Couldn’t load messages");
    s.click(&w, "Retry");
    s.wait(|| text(&w) == "first/Empty is empty");
    Ok(())
}

/// Row element on screen.
fn line(w: &MainWindow, pos: usize) -> ElementHandle {
    ElementHandle::find_by_element_type_name(w, "MessageLine").find(|e| e.accessible_item_index() == Some(pos)).expect("row on screen")
}

#[test]
fn keys_and_clicks_select() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| {
        db.insert_headers(f, &(1..=40).map(|n| header(n, if matches!(n, 38 | 39) { "References: <m37@x>\r\n" } else { "" }, if n == 30 { 0 } else { 1 })).collect::<Vec<_>>())?;
        Ok(())
    })?;
    let (g, w) = (&s.gui, s.window::<MainWindow>());
    loaded(&s, 80);
    assert!(folders::select_folder(g, s.first));
    loaded(&s, 40);
    let ids = || super::selected_ids(g);
    let press = |text: slint::SharedString, held: &[Key]| s.key(&w, text, held);
    line(&w, 2).mock_single_click(PointerEventButton::Left);
    s.settle();
    assert_eq!(ids(), [id_at(g, 2)]);
    assert!(super::focused(g));
    press(Key::DownArrow.into(), &[]);
    assert_eq!(ids(), [id_at(g, 3)]);
    press(Key::DownArrow.into(), &[Key::Shift]);
    press(Key::DownArrow.into(), &[Key::Shift]);
    assert_eq!(ids().len(), 3);
    assert_eq!(super::selected_count(g), 3);
    s.shot(&w, "selection");
    // One of several stays part of a drag until release.
    line(&w, 4).mock_single_click(PointerEventButton::Left);
    s.settle();
    assert_eq!(ids(), [id_at(g, 4)]);
    press(Key::End.into(), &[]);
    s.settle();
    assert_eq!(ids(), [id_at(g, 37)]);
    assert!(view::visible(g).contains(&37));
    press(Key::Home.into(), &[]);
    press("a".into(), &[Key::Control]);
    s.settle();
    assert_eq!(super::selected_count(g), 38);
    // The conversation of 37 is the second line.
    press(Key::Home.into(), &[]);
    press(Key::DownArrow.into(), &[]);
    assert_eq!(super::thread_summary(g, ids()[0]).unwrap().1, 3);
    press(Key::RightArrow.into(), &[]);
    assert_eq!(view::rows(g).borrow().len(), 41);
    s.shot(&w, "thread-open");
    press(Key::DownArrow.into(), &[]);
    press(Key::DownArrow.into(), &[]);
    press(Key::LeftArrow.into(), &[]);
    assert_eq!(view::rows(g).borrow().selected.first(), Some(1));
    press(Key::LeftArrow.into(), &[]);
    assert_eq!(view::rows(g).borrow().len(), 38);
    s.click(&w, "Expand conversation (3 messages)");
    assert_eq!(view::rows(g).borrow().len(), 41);
    s.click(&w, "Collapse conversation (3 messages)");
    assert_eq!(view::rows(g).borrow().len(), 38);
    s.run("select-thread");
    assert_eq!(super::selected_count(g), 3);
    s.run("threads-collapse");
    // Marks from the glyph and the keyboard.
    super::go_to(g, id_at(g, 0));
    press("s".into(), &[]);
    s.wait(|| shown(g, 0).flagged);
    line(&w, 0).query_descendants().match_accessible_role(crate::testing::AccessibleRole::Button)
        .find_all().into_iter().find(|e| e.accessible_label().is_some_and(|l| l.starts_with("Remove "))).expect("flag").mock_single_click(PointerEventButton::Left);
    s.settle();
    s.wait(|| !shown(g, 0).flagged);
    // Navigation and history.
    let first = ids()[0];
    s.run("go-next-unread");
    let at = view::rows(g).borrow().selected.first().unwrap();
    assert!(shown(g, at).unread);
    s.run("go-back");
    assert_eq!(ids(), [first]);
    s.run("go-forward");
    assert_ne!(ids(), [first]);
    s.run("go-prev-thread");
    // Rows on their way out leave at once, and the next one takes over.
    super::go_to(g, first);
    let next = id_at(g, 1);
    super::hide_rows(g, &[first]);
    assert_eq!((ids(), total(g)), (vec![next], 39));
    // A move that did not happen brings the row back.
    super::moves_finished(g);
    loaded(&s, 40);
    assert_eq!(ids(), [next]);
    // Unthreaded lists every message.
    s.run("threads");
    loaded(&s, 40);
    assert_eq!(view::rows(g).borrow().len(), 40);
    assert!(!g.checked("threads", ""));
    Ok(())
}

#[test]
fn columns_and_layouts_keep_selection_and_search() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| { db.insert_headers(f, &(1..=60).map(|n| header(n, "X-Priority: 1\r\n", (n % 2) as u8)).collect::<Vec<_>>())?; Ok(()) })?;
    let (g, w) = (&s.gui, s.window::<MainWindow>());
    loaded(&s, 120);
    let ids = db_ids(&s);
    for (keyword, id) in [("$label1", ids[0]), ("$label2", ids[0])] { s.db.set_keyword(id, keyword, true)?; }
    super::rows_stale(g, None);
    let keep = ids[30];
    super::go_to(g, keep);
    let columns = || bridge(g, |m| m.get_columns()).iter().map(|c| c.key.to_string()).collect::<Vec<_>>();
    assert!(columns().contains(&"mailbox".into()) && !columns().contains(&"account".into()));
    s.shot(&w, "columns");
    for name in ["col-account", "col-account-color", "col-size", "col-to", "col-tags"] { s.run(name); }
    // The colour stripe takes the place of the automatic mailbox.
    assert!(columns().contains(&"account".into()) && !columns().contains(&"mailbox".into()));
    s.shot(&w, "all-columns");
    s.run("col-from");
    bridge(g, |m| m.invoke_move_column("date".into(), 0.));
    assert_eq!(columns()[0], "date");
    bridge(g, |m| m.invoke_resize_column("size".into(), 111.));
    let width = |key: &str| bridge(g, |m| m.get_columns()).iter().find(|c| c.key == key).unwrap().place.width;
    assert_eq!(width("size"), 111.);
    g.save_state();
    let saved = thurn_app::ui_state::UiState::load(&g.state_path);
    assert_eq!(saved.order[0], "date");
    assert!(saved.hidden.contains(&"from".into()) && saved.extra.contains(&"size".into()));
    // Header click sorts, a second one reverses.
    g.run("sort", "subject");
    s.click(&w, "Subject");
    loaded(&s, 120);
    let sorted = || bridge(g, |m| m.get_columns()).iter().find(|c| c.sorted != 0).map(|c| (c.key.to_string(), c.sorted)).unwrap();
    assert_eq!(sorted(), ("subject".into(), -1));
    assert_eq!(super::selected_ids(g), [keep]);
    s.run("reset-columns");
    assert_eq!(columns()[..2], ["flag", "status"]);
    assert!(columns().contains(&"mailbox".into()) && sorted().0 == "subject");
    g.run("sort", "date");
    loaded(&s, 120);
    super::go_to(g, keep);
    s.settle();
    g.run("message-list", "multiline");
    g.run("preview-lines", "2");
    s.settle();
    assert!(!g.commands.enabled("col-size") && !g.commands.enabled("reset-columns"));
    assert_eq!(super::selected_ids(g), [keep]);
    s.shot(&w, "multiline");
    w.global::<area::Folders>().set_text("subject:message".into());
    super::reload_rows(g);
    loaded(&s, 120);
    assert!(super::selected_ids(g).is_empty(), "a new search starts without a selection");
    super::go_to(g, keep);
    g.run("message-list", "columns");
    s.settle();
    assert!(g.commands.enabled("col-size") && folders::query(g).contains("subject:message"));
    assert_eq!(super::selected_ids(g), [keep]);
    Ok(())
}

fn db_ids(s: &Session) -> Vec<i64> { view::rows(&s.gui).borrow().all_ids() }

#[test]
fn glyphs_show_marks_and_open_sent_copies() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| {
        db.insert_headers(f, &(1..=6).map(|n| header(n, if n == 5 { "X-Priority: 1\r\n" } else { "" }, if n == 6 { store::SEEN | store::ANSWERED } else { store::SEEN })).collect::<Vec<_>>())?;
        Ok(())
    })?;
    let (g, w) = (&s.gui, s.window::<MainWindow>());
    let sent = s.db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    s.db.insert_headers(sent, &[header(90, "In-Reply-To: <m6@x>\r\n", store::SEEN)])?;
    g.reload_folders();
    s.wait(|| view::look(g).borrow().names.contains_key(&sent));
    assert!(folders::select_folder(g, s.first));
    loaded(&s, 6);
    for (pos, color) in [(1, "Purple"), (2, "Green")] {
        super::go_to(g, id_at(g, pos));
        g.run("flag-color", color);
        s.wait(|| shown(g, pos).flagged);
    }
    for tag in ["tag-1", "tag-2"] { s.run(tag); }
    s.wait(|| shown(g, 2).tag_colors.row_count() == 2);
    s.run("tag-2");
    s.wait(|| shown(g, 2).tag_colors.row_count() == 1);
    assert_eq!((shown(g, 1).priority, shown(g, 0).sent), (1, area::SentMark::Reply));
    s.shot(&w, "glyphs");
    line(&w, 0).query_descendants().match_accessible_role(crate::testing::AccessibleRole::Button)
        .find_all().into_iter().find(|e| e.accessible_label().as_deref() == Some("Read")).expect("status").mock_single_click(PointerEventButton::Left);
    s.settle();
    s.shot(&w, "copies");
    let copies = w.global::<area::Messages>().get_copies();
    assert_eq!(copies.row_count(), 1);
    s.click(&w, &copies.row_data(0).unwrap().text);
    s.window::<crate::ui::mail::MessageWindow>();
    Ok(())
}

#[test]
fn wheel_follows_the_settings() -> anyhow::Result<()> {
    let s = Session::new(200)?;
    let g = &s.gui;
    loaded(&s, 400);
    let wheel = |delta: f32| bridge(g, |m| m.invoke_wheel(delta));
    let set = |lines, smooth| {
        let mut cfg = (*g.cfg()).clone();
        (cfg.view.list_scroll_lines, cfg.view.smooth_scrolling) = (lines, smooth);
        g.cfg.replace(cfg.into());
        g.apply_view();
    };
    assert!(!wheel(-60.));
    set(Some(3.), true);
    assert!(wheel(-60.) && !wheel(-13.));
    assert_eq!(view::top(g).round(), 3.);
    set(None, false);
    assert!(wheel(-2. * bridge(g, |m| m.get_row_height())));
    assert_eq!(view::top(g).round(), 5.);
    Ok(())
}

#[test]
fn context_menu_follows_the_row() -> anyhow::Result<()> {
    let s = Session::new(200)?;
    let (g, w) = (&s.gui, s.window::<MainWindow>());
    loaded(&s, 400);
    let menu = || w.global::<area::Messages>().get_menu();
    let open = |row| bridge(g, |m| m.invoke_open_menu(row));
    assert!(!open(-1), "nothing selected");
    line(&w, 3).mock_single_click(PointerEventButton::Right);
    s.settle();
    s.shot(&w, "menu");
    assert_eq!(super::selected_ids(g), [id_at(g, 3)]);
    assert_eq!((menu().read.as_str(), menu().unread.as_str(), menu().vip.as_str()), ("", "Mark Unread", "Add Sender to VIP"));
    assert!(menu().known);
    assert!(menu().scan == area::ScanMenu::None);
    assert_eq!(menu().tags.row_data(0).unwrap().as_str(), g.cfg().tags()[0].name);
    s.key(&w, Key::Escape, &[]);
    super::commands::select_all(g);
    assert!(open(0));
    assert_eq!((menu().read.as_str(), menu().unread.as_str()), ("Mark Selection Read", "Mark Selection Unread"));
    // A drag carries every selected message.
    let data = bridge(g, |m| m.invoke_drag_data(0, true));
    assert_eq!(data.plain_text().unwrap().split(',').count(), 400);
    // Outside the window it needs whole messages, and starts only once.
    #[cfg(target_os = "macos")]
    for (times, error) in [(1, true), (2, false)] {
        g.set_status("", false);
        super::commands::drag_out(g);
        let failed = || w.global::<area::Shell>().get_status().contains("Download complete messages");
        if error { s.wait(failed); } else { s.settle(); }
        assert_eq!(failed(), error, "{times}");
    }
    assert_eq!(w.global::<area::Shell>().get_scope(), "");
    Ok(())
}

#[test]
fn moves_ask_for_account_and_folder() -> anyhow::Result<()> {
    let s = Session::new(2)?;
    let (g, w) = (&s.gui, s.window::<MainWindow>());
    loaded(&s, 4);
    let (a, b) = (s.db.list(&[s.first])?[0].id, s.db.list(&[s.second])?[0].id);
    super::go_to(g, a);
    s.run("move");
    let pick = s.window::<PickFolderWindow>();
    assert_eq!(pick.get_heading(), format!("Move 1 message — {}", g.account_label("first")));
    assert_eq!(pick.get_folders().row_count(), 0);
    g.frames.all().last().unwrap().close();
    s.db.upsert_folder("first", "Archive", None, Some("archive"), true)?;
    s.db.upsert_folder("second", "Archive", None, Some("archive"), true)?;
    g.reload_folders();
    s.wait(|| g.folder_state.list.borrow().len() == 4);
    view::edit(g, false, |r| r.select_ids(&[a, b]));
    s.run("copy");
    let source = s.window::<FolderSourceWindow>();
    s.shot(&source, "accounts");
    assert_eq!(source.get_heading(), "Copy 2 messages");
    s.click(&source, &format!("{} · 1 message", g.account_label("first")));
    let pick = s.window::<PickFolderWindow>();
    assert_eq!(pick.get_folders().iter().map(String::from).collect::<Vec<_>>(), [format!("Archive — {}", g.account_label("first"))]);
    g.frames.all().last().unwrap().close();
    s.run("move-again");
    assert_eq!(w.global::<area::Shell>().get_status(), "nothing moved yet (Move To… first)");
    Ok(())
}

#[test]
fn bulk_changes_reach_a_local_maildir() -> anyhow::Result<()> {
    const N: usize = 257;
    let s = Session::new(0)?;
    let g = &s.gui;
    let dir = s.dir.path().join("Maildir");
    thurn_base::maildir::create(&dir)?;
    for i in 0..N {
        let entry = thurn_base::maildir::Entry::parse("cur", &i.to_string()).with_flags(if i < N / 2 { store::FLAGGED } else { 0 });
        std::fs::write(dir.join(entry.rel()), format!("From: Fixture <test@example.org>\r\nMessage-ID: <{i}@example.org>\r\nSubject: Test {i}\r\n\r\nBody {i}"))?;
    }
    let cfg = thurn_app::accounts::add_local(&g.paths, "Local", &dir)?;
    crate::system::refresh_settings(g, cfg, false);
    g.reload_sync(None);
    loaded(&s, N);
    let rows = || db_ids(&s).chunks(100).flat_map(|ids| s.db.selected_rows(ids).unwrap()).collect::<Vec<_>>();
    let done = format!("Processed {N} messages");
    let status = || s.window::<MainWindow>().global::<area::Shell>().get_status();
    for (name, value) in [("toggle-flag", ""), ("flag-color", "Purple"), ("set-priority", "high")] {
        super::commands::select_all(g);
        g.set_status("", false);
        g.run(name, value);
        s.wait(|| status() == done && !state(g).load.loading());
        assert!(rows().iter().all(|r| r.flags & store::FLAGGED != 0), "{name}");
    }
    assert!(rows().iter().all(|r| r.flag_color == store::FlagColor::Purple && r.priority == thurn_mail::compose::Priority::High));
    let count = |folder: &str| dir.join(folder).read_dir().map_or(0, Iterator::count);
    super::commands::select_all(g);
    s.run("archive");
    s.wait(|| g.last_act.borrow().as_ref().is_some_and(|(undo, _)| undo.len() == N));
    assert_eq!((count("cur"), count(".Archive/cur")), (0, N));
    loaded(&s, 0);
    s.run("undo");
    s.wait(|| count("cur") == N);
    assert_eq!(count(".Archive/cur"), 0);
    loaded(&s, N);
    Ok(())
}

#[test]
fn big_lists_load_by_pages() -> anyhow::Result<()> {
    const N: u32 = 100_000;
    // The rows `header` would give, written in one statement: the list doesn't use the word index.
    let s = Session::seeded("", |db, f| {
        db.test_db().execute(
            "WITH RECURSIVE n(uid) AS (SELECT 1 UNION ALL SELECT uid + 1 FROM n WHERE uid < ?2)
             INSERT INTO messages (folder_id, uid, date, received, sender, sender_addr, recipients, subject, message_id, size, flags, synced_flags)
             SELECT ?1, uid, 1750000000 + uid * 3600, 1750000000 + uid * 3600, 'Ann Example', 'ann@example.org',
                    'Bob <bob@example.org>', 'Message ' || uid, 'm' || uid || '@x', 5000, 1, 1 FROM n",
            [f, i64::from(N)],
        )?;
        Ok(())
    })?;
    let (g, w) = (&s.gui, s.window::<MainWindow>());
    loaded(&s, 2 * N as usize);
    let time = |what: &str, limit: u64, run: &dyn Fn()| {
        let start = Instant::now();
        run();
        println!("{what}: {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_millis(limit), "{what} took {:?}", start.elapsed());
    };
    let ready = |pos: usize| s.wait(|| shown(g, pos).loaded);
    time("jump", 3000, &|| { view::scroll_to(g, 100_000.); s.settle(); ready(100_000); });
    s.shot(&w, "big");
    time("end", 3000, &|| { view::scroll_to(g, 1e9); s.settle(); ready(2 * N as usize - 1); });
    time("flick", 3000, &|| for i in 0..200 { view::scroll_to(g, f64::from(i) * 700.); s.settle(); });
    time("select all", 3000, &|| { super::commands::select_all(g); s.settle(); });
    time("ids", 3000, &|| assert_eq!(super::selected_ids(g).len(), 2 * N as usize));
    time("one row", 2000, &|| super::go_to(g, id_at(g, 150_000)));
    // Another folder and back shows the same place at once.
    let top = view::top(g);
    folders::select_folder(g, s.first);
    loaded(&s, N as usize);
    let selected = view::rows(g).borrow().selected.first();
    assert_eq!(selected, None);
    g.view.set(View::Unified(thurn_app::mailbox::unified::INBOX));
    time("back", 1000, &|| { super::reload_rows(g); assert_eq!(total(g), 2 * N as usize); });
    assert_eq!(view::top(g).round(), top.round());
    Ok(())
}

use super::*;
use crate::{testing::{ElementHandle, Session}, ui::mail::Side};
use slint::{LogicalSize, Model, platform::Key};
use thurn_app::{config::Config, ui_state::Pane};
use thurn_store::store;

fn has(s: &Session, label: &str) -> bool { ElementHandle::find_by_accessible_label(&s.gui.main_window(), label).next().is_some() }

fn size(s: &Session, w: f32, h: f32) {
    s.gui.main_window().window().set_size(LogicalSize::new(w, h));
    s.settle();
}

#[test]
fn every_menu_command_exists() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let menu = include_str!("../../../../thurn-slint-ui/ui/mail/menu.slint");
    let mut missing: Vec<_> = menu.split("Cmd.run(\"").skip(1).map(|t| t.split('"').next().unwrap())
        .filter(|n| !s.gui.commands.names().iter().any(|name| name == n)).collect();
    // Tag menu items add their number.
    missing.retain(|n| *n != "tag-");
    missing.sort();
    missing.dedup();
    println!("missing: {missing:?}");
    #[cfg(all(feature = "mail", feature = "compose", feature = "calendar", feature = "contacts", feature = "tasks", feature = "settings"))]
    assert!(missing.is_empty(), "{missing:?}");
    for name in ["sync", "sync-folder", "sync-account", "undo", "scheduled", "zoom-in", "zoom-out", "zoom-reset", "default-body-view",
        "folder-pane", "reading-pane", "message-list", "preview-lines", "edit-undo", "edit-redo", "edit-cut", "edit-copy", "edit-paste",
        "edit-select-all", "conversation-files"] {
        assert!(!missing.contains(&name) && s.gui.commands.names().iter().any(|n| n == name), "{name}");
    }
    Ok(())
}

/// Slint cannot share menus between a menu bar and menu buttons.
#[test]
fn both_menu_bars_are_equal() {
    let items = |text: &str| -> Vec<String> {
        text.lines().filter(|l| l.contains("title:") && !l.starts_with("            title:") || l.contains("MenuSeparator") || l.trim().starts_with("for ") || l.trim().starts_with("if "))
            .filter(|l| !l.contains("ToolButton")).map(|l| {
                // The in-window menus can display a key but only the menu bar can bind it.
                let mut parts: Vec<_> = l.trim().split("; ").filter(|p| !p.starts_with("role:")).collect();
                if let Some(key) = parts.get(1).and_then(|p| p.strip_prefix("shortcut: ")) {
                    let title = format!(r#"{} + Cmd.menu-key(({key}).to-string())"#, parts[0]);
                    parts.drain(..2);
                    return format!("{title}; {}", parts.join("; "));
                }
                parts.join("; ")
            }).collect()
    };
    let strip = items(include_str!("../../../../thurn-slint-ui/ui/mail/menu-strip.slint"));
    let bar = items(include_str!("../../../../thurn-slint-ui/ui/mail/menu.slint"));
    assert!(bar.len() > 150 && bar.len() == strip.len());
    for (a, b) in bar.iter().zip(&strip) { assert_eq!(a, b); }
}

#[test]
fn layouts_keep_their_own_sizes() -> anyhow::Result<()> {
    let s = Session::new(30)?;
    let (g, w) = (&s.gui, s.gui.main_window());
    let shell = shell(g);
    size(&s, 1280., 860.);
    s.shot(&w, "main-bottom");
    assert_eq!(g.commands.enabled("preview-lines"), g.state.borrow().layout.multiline);
    shell.set_list_height(305.);
    shell.set_folder_width(220.);
    g.run("reading-pane", "right");
    shell.set_list_width(362.);
    g.run("message-list", "multiline");
    assert!(g.commands.enabled("preview-lines"));
    g.run("preview-lines", "2");
    s.shot(&w, "main-right");
    g.run("reading-pane", "hidden");
    s.shot(&w, "main-hidden");
    g.run("folder-pane", "");
    s.settle();
    s.shot(&w, "main-no-folders");
    assert!(!g.checked("folder-pane", "") && g.checked("reading-pane", "hidden") && g.checked("preview-lines", "2"));
    size(&s, 1100., 700.);
    g.save_state();
    let saved = UiState::load(&g.state_path);
    assert_eq!((saved.layout.pane, saved.layout.preview_lines), (Pane::Hidden, 2));
    assert!(saved.layout.multiline && saved.layout.folders_hidden);
    assert_eq!((saved.layout.width, saved.layout.height, saved.layout.folder_width), (Some(362), Some(305), Some(220)));
    assert_eq!(saved.size, Some((1100, 700)));
    g.run("message-list", "columns");
    assert!(!g.commands.enabled("preview-lines"));
    Ok(())
}

#[test]
fn dividers_move_with_the_keyboard() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let w = s.gui.main_window();
    let shell = shell(&s.gui);
    s.gui.run("reading-pane", "right");
    s.settle();
    let (folders, list) = (shell.get_folder_width(), shell.get_list_width());
    s.key(&w, Key::F8, &[]);
    s.key(&w, Key::RightArrow, &[]);
    s.key(&w, Key::F8, &[]);
    s.key(&w, Key::LeftArrow, &[]);
    assert!(shell.get_folder_width() != folders && shell.get_list_width() != list);
    Ok(())
}

#[test]
fn narrow_toolbar_moves_buttons_into_more() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    size(&s, 1440., 900.);
    assert!(has(&s, "Forward") && has(&s, "Create Task") && !has(&s, "More"));
    size(&s, 760., 700.);
    s.shot(&s.gui.main_window(), "main-narrow");
    assert!(has(&s, "More") && !has(&s, "Forward"));
    Ok(())
}

#[cfg(feature = "tasks")]
#[test]
fn toolbar_and_sidebar_capture_the_selected_message() -> anyhow::Result<()> {
    use crate::ui::tasks::{CaptureWindow, TaskEditor};
    let s = Session::new(1)?;
    let w = s.gui.main_window();
    size(&s, 1300., 820.);
    let bar = w.global::<Side>();
    assert!(!bar.get_single_message());
    let row = s.db.list(&[s.first])?.remove(0);
    s.wait(|| crate::mail::list::contains(&s.gui, row.id));
    crate::mail::list::go_to(&s.gui, row.id);
    s.settle();
    assert!(bar.get_single_message());
    for label in ["Create Task", "Create Task from Message…"] {
        if label != "Create Task" {
            side(&s, "tasks");
            s.shot(&w, "selected-mail-tasks");
        }
        s.click(&w, label);
        let q = s.window::<CaptureWindow>();
        let e = q.global::<TaskEditor>();
        assert!(e.get_form().mail && e.get_form().inbox);
        assert_eq!(e.get_title().as_str(), row.subject);
        e.invoke_cancel();
        s.settle();
    }
    Ok(())
}

#[test]
fn status_text_priority_and_undo() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    let text = || shell(g).get_status().to_string();
    set_status(g, "", false);
    status(g, "sync", false, false);
    status(g, "sync two", false, false);
    assert_eq!(text(), "sync two");
    g.status("moved", false);
    status(g, "sync", false, false);
    assert_eq!(text(), "moved");
    g.mail.shell.expires.set(Some(Instant::now()));
    s.settle();
    assert_eq!(text(), "");
    status(g, "failed", true, false);
    status(g, "sync", false, false);
    assert_eq!(text(), "failed");
    undo_changed(g, 2);
    s.settle();
    s.shot(&g.main_window(), "status-undo");
    assert!(has(&s, "Undo move (2)"));
    undo_changed(g, 0);
    s.settle();
    assert!(!has(&s, "Undo move (2)"));
    Ok(())
}

#[test]
fn sign_in_banner_follows_the_account() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    sign_in_needed(g, "first", true);
    sign_in_needed(g, "unknown", true);
    s.settle();
    s.shot(&g.main_window(), "sign-in");
    assert_eq!(shell(g).get_sign_ins().row_count(), 1);
    assert!(shell(g).get_sign_ins().row_data(0).unwrap().text.ends_with("Check your sign-in settings."));
    #[cfg(feature = "settings")]
    {
        s.click(&g.main_window(), "Account Settings…");
        let settings = s.window::<crate::ui::settings::SettingsWindow>();
        s.shot(&settings, "repair");
        settings.window().hide()?;
    }
    assert!(has(&s, "Account Settings…"));
    sign_in_needed(g, "first", false);
    assert_eq!(shell(g).get_sign_ins().row_count(), 0);
    Ok(())
}

#[test]
fn zoom_and_default_view_are_saved() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let (g, w) = (&s.gui, s.gui.main_window());
    s.key(&w, "=", &[Key::Control]);
    assert_eq!(shell(g).get_status(), "text size 110%");
    assert!((UiState::load(&g.state_path).zoom - 1.1).abs() < 1e-9);
    s.key(&w, "0", &[Key::Control]);
    assert_eq!(g.state.borrow().zoom, 1.);
    g.run("default-body-view", "text");
    assert!(g.checked("default-body-view", "text"));
    assert_eq!(Config::load(&g.paths.config_file)?.view.default, DefaultView::parse("text"));
    Ok(())
}

#[test]
fn edit_commands_reach_the_focused_field() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let (g, w) = (&s.gui, s.gui.main_window());
    side(&s, "contacts");
    let query = || w.global::<Side>().get_query().to_string();
    for c in "abc".chars() { s.key(&w, c, &[]); }
    assert_eq!(query(), "abc");
    s.run("edit-select-all");
    s.run("edit-cut");
    assert_eq!(query(), "");
    s.run("edit-paste");
    s.run("edit-paste");
    assert_eq!(query(), "abcabc");
    // The menu shortcut goes the same way.
    s.key(&w, "a", &[Key::Control]);
    s.key(&w, "x", &[Key::Control]);
    assert_eq!(query(), "");
    s.key(&w, "z", &[Key::Control]);
    assert_eq!(query(), "abcabc");
    assert!(!shell(g).get_editing());
    Ok(())
}

fn side(s: &Session, tab: &str) {
    s.gui.main_window().global::<Side>().invoke_open(tab.into());
    s.settle();
}

fn titles(s: &Session) -> Vec<String> { s.gui.main_window().global::<Side>().get_items().iter().map(|i| i.title.to_string()).collect() }

#[test]
fn side_bar_shows_local_data() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let (g, w) = (&s.gui, s.gui.main_window());
    let calendar = s.db.upsert_calendar(thurn_app::config::LOCAL_PIM, "local:1", "Meetings", "", false, false)?;
    s.db.upsert_calendar(thurn_app::config::LOCAL_PIM, "local:2", "Other", "", false, false)?;
    let tomorrow = jiff::ZonedDateTime::now().date().tomorrow()?.strftime("%Y%m%d");
    let event = format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\nSUMMARY:Demo meeting\r\nDTSTART;VALUE=DATE:{tomorrow}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
    s.db.transaction(|db| db.put_event(calendar, "one", "v1", &event))?;
    store::local_pim::create_book(&g.paths, "People")?;
    let book = thurn_pim::addressbook::books(&s.db, &g.cfg())?.remove(0);
    store::local_pim::import_cards(&g.paths, &book, vec![thurn_ical::vcard::Card::new("one", "Georgia")])?;
    let bar = w.global::<Side>();
    side(&s, "calendar");
    s.wait(|| titles(&s) == ["Demo meeting"]);
    s.shot(&w, "side-calendar");
    let other = bar.get_calendars().iter().position(|c| c == "Other").unwrap() as i32;
    bar.set_calendar(other);
    bar.invoke_calendar_picked(other);
    s.wait(|| bar.get_note().starts_with("No matching events"));
    side(&s, "contacts");
    for c in "Georgia".chars() { s.key(&w, c, &[]); }
    s.wait(|| titles(&s) == ["Georgia"]);
    s.shot(&w, "side-contacts");
    let person = bar.get_items().row_data(0).unwrap();
    assert!(!person.enabled && person.lines.iter().any(|l| l == "No email address"));
    side(&s, "tasks");
    assert_eq!(bar.get_query(), "");
    s.wait(|| bar.get_note() == "No open tasks.");
    s.shot(&w, "side-tasks");
    s.key(&w, Key::Escape, &[]);
    assert_eq!(bar.get_tab(), "");
    Ok(())
}

#[test]
fn month_moves_by_day_and_month() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let bar = s.gui.main_window();
    let bar = bar.global::<Side>();
    side(&s, "calendar");
    let chosen = || bar.get_days().iter().find(|d| d.chosen).unwrap().name.to_string();
    let start = chosen();
    bar.invoke_move_day(7);
    assert_ne!(chosen(), start);
    bar.invoke_step_month(1);
    bar.invoke_today();
    assert_eq!(chosen(), start);
    assert_eq!(bar.get_days().iter().filter(|d| d.today).count(), 1);
    Ok(())
}

#[test]
fn scheduled_messages_are_listed() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    s.run("scheduled");
    let w = s.window::<ScheduledWindow>();
    s.shot(&w, "scheduled");
    assert_eq!(w.get_messages().row_count(), 0);
    Ok(())
}

#[test]
fn window_menu_lists_open_windows() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let count = || shell(&s.gui).get_windows().row_count();
    assert_eq!(count(), 1);
    s.run("scheduled");
    assert_eq!(count(), 2);
    assert_eq!(shell(&s.gui).get_windows().row_data(1).unwrap(), "Scheduled Messages");
    s.key(&s.window::<ScheduledWindow>(), Key::Escape, &[]);
    assert_eq!(count(), 1);
    Ok(())
}

#[test]
fn welcome_page_without_accounts() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    let mut cfg = (*g.cfg()).clone();
    cfg.accounts.clear();
    g.cfg.replace(Arc::new(cfg));
    apply_view(g);
    s.settle();
    let w = g.main_window();
    s.shot(&w, "welcome");
    assert!(shell(g).get_welcome());
    let ran = Rc::new(RefCell::new(Vec::new()));
    let buttons = [("Connect an account", "welcome-account"), ("Open or create a local Maildir", "welcome-maildir"),
        ("Add calendars only", "welcome-calendars"), ("Add contacts only", "welcome-contacts"), ("Import accounts", "accounts-import")];
    #[cfg(feature = "settings")]
    {
        s.click(&w, buttons[0].0);
        let setup = g.frames.find::<crate::ui::settings::SetupWindow>().expect("setup window");
        s.key(&setup, Key::Escape, &[]);
        assert!(buttons.iter().all(|(_, name)| g.commands.enabled(name)));
    }
    for (_, name) in buttons {
        let ran = ran.clone();
        g.commands.add(name, move |_, _| ran.borrow_mut().push(name));
    }
    g.commands_changed();
    for (label, _) in buttons { s.click(&w, label); }
    assert_eq!(*ran.borrow(), buttons.map(|(_, name)| name));
    Ok(())
}

/// Every key combination of the GTK shortcut table, and the command it runs.
#[test]
fn shortcuts_run_their_commands() -> anyhow::Result<()> {
    use Key::{Alt, Control, Shift};
    let s = Session::new(1)?;
    let (g, w) = (&s.gui, s.gui.main_window());
    let ran = Rc::new(RefCell::new(Vec::<String>::new()));
    let table: &[(&str, &[Key], &str)] = &[
        ("n", &[Control], "compose"), ("r", &[Control], "reply"), ("R", &[Control, Shift], "reply-all"), ("L", &[Control, Shift], "reply-list"),
        ("l", &[Control], "forward"), ("e", &[Control], "edit-new"), ("j", &[Control], "toggle-flag"), ("M", &[Control, Shift], "move"),
        #[cfg(target_os = "macos")]
        ("U", &[Control, Shift], "toggle-read"),
        #[cfg(not(target_os = "macos"))]
        ("m", &[Control], "toggle-read"),
        ("m", &[Control, Alt], "move-again"), ("u", &[Control], "source"), ("s", &[Control], "save-messages"), ("p", &[Control], "print"),
        ("k", &[Control], "find"), ("F", &[Control, Shift], "find"), ("f", &[Control], "find-message"),
        ("g", &[Control], "find-next"), ("G", &[Control, Shift], "find-prev"), ("[", &[Control], "folder-prev"), ("]", &[Control], "folder-next"),
        ("Z", &[Control, Shift], "edit-redo"), ("y", &[Control], "edit-redo"), ("x", &[Control], "edit-cut"), ("V", &[Control, Shift], "paste-quote"),
        (",", &[Control], "settings"), ("o", &[Control], "open-file"), ("w", &[Control], "close-window"), ("q", &[Control], "quit"),
        ("+", &[Control, Shift], "zoom-in"), ("+", &[Control], "zoom-in"), ("=", &[Control], "zoom-in"), ("-", &[Control], "zoom-out"), ("0", &[Control], "zoom-reset"),
        ("i", &[Control], "new-event"), ("d", &[Control], "new-task"), ("B", &[Control, Shift], "address-book"), ("C", &[Control, Shift], "calendar"),
        ("T", &[Control, Shift], "tasks"), ("?", &[Control, Shift], "shortcuts"), ("?", &[Control], "shortcuts"),
        ("n", &[], "go-next-unread"), ("p", &[], "go-prev-unread"), ("f", &[], "go-next"), ("]", &[], "go-next"), ("b", &[], "go-prev"), ("[", &[], "go-prev"),
        ("1", &[], "tag-1"), ("0", &[], "tag-0"),
    ];
    let special: &[(Key, &[Key], &str)] = &[
        (Key::F5, &[], "sync"), (Key::F3, &[], "find-next"), (Key::F3, &[Shift], "find-prev"), (Key::F1, &[], "shortcuts"),
        (Key::LeftArrow, &[Alt], "go-back"), (Key::RightArrow, &[Alt], "go-forward"),
    ];
    let all: Vec<(SharedString, &[Key], &str)> = table.iter().map(|(t, m, c)| ((*t).into(), *m, *c))
        .chain(special.iter().map(|(k, m, c)| ((*k).into(), *m, *c))).collect();
    for (_, _, name) in &all {
        g.enable(name, true);
        let (ran, name) = (ran.clone(), name.to_string());
        g.commands.add(name.clone(), move |_, _| ran.borrow_mut().push(name.clone()));
    }
    g.commands_changed();
    s.settle();
    let mut wrong = Vec::new();
    for (text, held, name) in &all {
        ran.borrow_mut().clear();
        s.key(&w, text.clone(), held);
        if *ran.borrow() != [*name] { wrong.push((text.clone(), *name, ran.borrow().clone())); }
    }
    // Slint maps Meta to physical Control on macOS and Super on Linux.
    for text in ["n", "m", "r", "s"] {
        ran.borrow_mut().clear();
        s.key(&w, text, &[Key::Meta]);
        assert!(ran.borrow().is_empty(), "unexpected alternate shortcut for {text}");
    }
    assert!(wrong.is_empty(), "{wrong:?}");
    // A text field gets the letters, not the commands.
    side(&s, "contacts");
    ran.borrow_mut().clear();
    for c in "nk1".chars() { s.key(&w, c, &[]); }
    assert!(ran.borrow().is_empty() && w.global::<Side>().get_query() == "nk1");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn menu_bar_in_the_window_can_be_hidden() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let w = s.gui.main_window();
    let shell = shell(&s.gui);
    assert!(shell.get_menu_strip());
    s.shot(&w, "menu-strip");
    let opened = Rc::new(Cell::new((0, -1)));
    let seen = opened.clone();
    // The other menu bar has the same titles.
    let title = ElementHandle::find_by_accessible_label(&w, "Go").find(|e| e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button));
    title.expect("title in the strip").mock_single_click(slint::platform::PointerEventButton::Left);
    s.settle();
    assert_eq!(s.gui.mail.shell.titles.borrow().len(), 9);
    shell.on_track_titles(move |edges, _, _, open| seen.set((edges.row_count(), open)));
    w.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: Key::Escape.into() });
    s.settle();
    open_title(&s.gui, 5);
    assert_eq!(opened.get(), (10, 5));
    s.settle();
    s.shot(&w, "message-menu-shortcuts");
    assert!(has(&s, "Reply\u{2063}    ⌘R") && has(&s, "Reply All\u{2063}    ⇧⌘R"));
    w.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: Key::Escape.into() });
    s.settle();
    s.gui.state.borrow_mut().hide_menu_bar = true;
    s.gui.apply_view();
    s.settle();
    s.shot(&w, "menu-strip-hidden");
    assert!(!shell.get_menu_strip());
    Ok(())
}

#[test]
fn title_shows_unread_messages() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let w = s.gui.main_window();
    let title = || shell(&s.gui).get_windows().row_data(0).unwrap().to_string();
    assert_eq!(title(), "thurn");
    w.global::<area::Folders>().set_inbox_unread(3);
    s.settle();
    assert_eq!((title().as_str(), s.gui.main_frame().unwrap().title().as_str()), ("thurn — 3 unread", "thurn — 3 unread"));
    Ok(())
}

#[test]
fn delayed_sends_can_be_undone() -> anyhow::Result<()> {
    #[derive(Default)]
    struct Editor { sent: Cell<bool>, reopened: Cell<bool> }
    impl thurn_app::outgoing::Composer for Editor {
        fn send(self: Rc<Self>, _: thurn_mail::compose::Draft) { self.sent.set(true); }
        fn reopen(&self) { self.reopened.set(true); }
    }
    let s = Session::new(1)?;
    let (g, w) = (&s.gui, s.gui.main_window());
    let queue = |subject: &str| {
        let editor = Rc::new(Editor::default());
        assert!(g.queue_send(g.mailto_draft(&format!("mailto:test@example.org?subject={subject}"), None).unwrap(), editor.clone()));
        s.settle();
        editor
    };
    let (a, b) = (queue("A"), queue("B"));
    s.shot(&w, "sends");
    assert_eq!(shell(g).get_sends().row_count(), 2);
    s.click(&w, "Undo Send for test@example.org — A");
    assert!(a.reopened.get() && !a.sent.get() && shell(g).get_sends().row_count() == 1);
    s.click(&w, "Send test@example.org — B now");
    assert!(b.sent.get() && shell(g).get_sends().row_count() == 0);
    Ok(())
}

#[test]
fn shortcuts_work_after_a_dialog() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let (g, w) = (&s.gui, s.gui.main_window());
    side(&s, "contacts");
    s.key(&w, "a", &[]);
    for _ in 0..2 {
        g.alert_in(g.main_frame().as_ref(), "Test", "");
        let dialog = s.window::<crate::ui::dialogs::MessageDialog>();
        let zoom = g.state.borrow().zoom;
        s.key(&w, "=", &[Key::Control]);
        s.key(&w, "+", &[Key::Control]);
        s.key(&w, "x", &[]);
        assert_eq!((g.state.borrow().zoom, w.global::<Side>().get_query().as_str()), (zoom, "a"), "a dialog stops the keys");
        s.click(&dialog, "Close");
        s.key(&w, "=", &[Key::Control]);
        assert!(g.state.borrow().zoom > zoom);
    }
    // The text field kept its focus.
    s.key(&w, "b", &[]);
    assert_eq!(w.global::<Side>().get_query(), "ab");
    s.key(&w, Key::Escape, &[]);
    g.run("folder-pane", "");
    g.alert_in(g.main_frame().as_ref(), "Test", "");
    s.click(&s.window::<crate::ui::dialogs::MessageDialog>(), "Close");
    let zoom = g.state.borrow().zoom;
    s.key(&w, "-", &[Key::Control]);
    s.key(&w, "=", &[Key::Control]);
    s.key(&w, "=", &[Key::Control]);
    assert!(g.state.borrow().zoom > zoom);
    Ok(())
}

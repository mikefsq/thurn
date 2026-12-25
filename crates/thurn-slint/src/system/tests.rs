use super::*;
#[cfg(not(windows))]
use super::tray::{Entry, Target};
use crate::testing::Session;

#[cfg(not(windows))]
fn configure(s: &Session, change: impl Fn(&mut Config)) {
    let mut cfg = (*s.gui.cfg()).clone();
    change(&mut cfg);
    refresh_settings(&s.gui, cfg, false);
    s.settle();
}

fn launch_all(s: &Session, args: &[&str], first: bool) {
    launch(&s.gui, &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(), first);
    s.settle();
}

#[test]
#[cfg(all(not(windows), feature = "mail", feature = "tools"))]
fn mail_runs_without_a_window_in_background_mode() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    let main = g.main_frame().unwrap();
    g.system.primary.set(true);
    configure(&s, |c| c.view.background = true);
    main.ask_close();
    s.settle();
    assert!(!main.visible() && main.is_open() && !g.quitting.get());
    // A login start does not show the running copy. Any other start does.
    launch_all(&s, &["--autostart"], false);
    assert!(!main.visible());
    launch_all(&s, &[], false);
    assert!(main.visible());

    s.run("activity");
    let about = g.frames.visible().pop().unwrap();
    main.ask_close();
    assert!(!main.visible() && about.visible());
    s.run("close-window");
    assert!(!about.is_open() && !g.quitting.get());
    // Without background mode nothing may run unseen.
    configure(&s, |c| c.view.background = false);
    assert!(main.visible());

    s.run("activity");
    main.ask_close();
    s.settle();
    assert!(!main.visible() && !g.quitting.get());
    s.run("close-window");
    s.wait(|| g.quitting.get());
    Ok(())
}

#[test]
#[cfg(any(feature = "mail", feature = "tasks"))]
fn login_start_can_stay_hidden() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let main = s.gui.frames.visible().pop().unwrap();
    s.gui.system.primary.set(true);
    let hidden = |on| s.gui.cfg.replace_with(|c| {
        let mut c = (**c).clone();
        (c.view.background, c.view.start_at_login, c.view.start_hidden) = (true, true, on);
        Arc::new(c)
    });
    main.hide();
    hidden(true);
    launch_all(&s, &["--autostart"], true);
    assert_eq!(main.visible(), cfg!(windows));
    hidden(false);
    launch_all(&s, &["--autostart"], true);
    assert!(main.visible());
    Ok(())
}

#[test]
fn quit_waits_for_message_flags() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    g.pending_flags.set(1);
    s.run("quit");
    assert!(!g.quitting.get());
    // A failed save keeps the program open, and the next quit starts over.
    flags_saved(g, false);
    g.pending_flags.set(0);
    flags_saved(g, true);
    assert!(!g.quitting.get());
    g.pending_flags.set(1);
    s.run("quit");
    flags_saved(g, true);
    assert!(!g.quitting.get());
    g.pending_flags.set(0);
    flags_saved(g, true);
    assert!(g.quitting.get() && g.frames.visible().is_empty());
    Ok(())
}

#[test]
fn second_quit_stops_waiting() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    s.gui.pending_flags.set(1);
    s.run("quit");
    begin_exit(&s.gui, Exit::Restart);
    assert!(!s.gui.quitting.get(), "one exit at a time");
    s.run("quit");
    assert!(s.gui.quitting.get());
    Ok(())
}

#[test]
#[cfg(all(not(windows), feature = "mail", feature = "tools", feature = "compose",
    feature = "calendar", feature = "tasks", feature = "contacts", feature = "settings"))]
fn desktop_menu_follows_windows_and_unread_mail() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    let menu = |read: &dyn Fn(&[Entry])| read(&g.system.tray.entries.borrow());
    set_unread(g, 7);
    menu(&|e| assert!(e.is_empty()));
    g.system.primary.set(true);
    configure(&s, |c| { c.view.background = true; c.view.unread_badge = true; });
    s.run("activity");
    set_unread(g, 7);
    menu(&|e| {
        let top: Vec<_> = e.iter().filter(|e| e.parent == 0 && e.target != Target::Separator).map(|e| e.label.as_str()).collect();
        let quit: &[&str] = if cfg!(target_os = "macos") { &[] } else { &["Quit"] };
        assert_eq!(top, [&["Mail (7)", "Calendar", "Tasks", "Contacts", "New Message…", "New Event…", "New Task…", "New Contact…",
            "Open Windows", "Sync Now", "Settings…"], quit].concat());
        assert_eq!(e.iter().filter(|e| e.parent == 9).count(), 2);
    });
    let about = |e: &[Entry]| e.iter().rfind(|e| e.parent == 9).unwrap().id;
    let first = about(&g.system.tray.entries.borrow());
    assert!(first > 100);
    configure(&s, |c| { c.view.unread_badge = false; c.view.tray_events = true; });
    menu(&|e| {
        assert_eq!(e[0].label, "Mail");
        assert_eq!(e.iter().find(|e| e.parent == 10).unwrap().label, "No events in the next 24 hours");
        assert_eq!(about(e), first, "an open menu keeps its targets");
    });
    // The ID of a closed window never opens another one.
    s.run("close-window");
    s.run("activity");
    menu(&|e| assert_ne!(about(e), first));
    g.main_frame().unwrap().hide();
    tray::select(g, 1);
    assert!(g.main_frame().unwrap().visible());
    Ok(())
}

#[test]
fn network_returns_only_after_a_pause() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    handle(g, Event::Online(true));
    s.settle();
    assert!(!g.network.online());
    let start = Instant::now();
    s.wait(|| g.network.online());
    assert!(start.elapsed() > Duration::from_millis(1500));
    handle(g, Event::Sleeping(true));
    assert!(!g.network.online());
    // The link alone is not enough while the computer sleeps.
    handle(g, Event::Online(true));
    assert!(g.system.restoring.borrow().is_none());
    handle(g, Event::Sleeping(false));
    handle(g, Event::Online(false));
    assert!(g.system.restoring.borrow().is_none() && !g.network.online());
    Ok(())
}

#[test]
fn files_open_by_name_or_content() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let file = |name: &str, text: &str| { let p = dir.path().join(name); std::fs::write(&p, text).unwrap(); kind(&p) };
    assert_eq!(file("a.ICS", ""), Kind::Calendar);
    assert_eq!(file("a.vcf", ""), Kind::Contacts);
    assert_eq!(file("a.eml", "BEGIN:VCARD"), Kind::Message);
    assert_eq!(file("event", "\u{feff}begin:vcalendar\r\n"), Kind::Calendar);
    assert_eq!(file("card.txt", "BEGIN:VCARD\r\n"), Kind::Contacts);
    assert_eq!(file("mail", "From: a@example.org\r\n"), Kind::Message);
    #[cfg(unix)]
    for uri in ["file:///a%20b/c.ics", "file://localhost/a%20b/c.ics", "FILE:/a%20b/c.ics", "/a b/c.ics"] {
        assert_eq!(local_path(uri), Path::new("/a b/c.ics"), "{uri}");
    }
    Ok(())
}

#[test]
#[cfg(all(feature = "compose", feature = "mail"))]
fn quit_asks_once_per_unsaved_message() -> anyhow::Result<()> {
    use crate::ui::{compose::ComposeWindow, dialogs::MessageDialog};
    let s = Session::new(1)?;
    let answer = |button: &str| { let q = s.window::<MessageDialog>(); s.click(&q, button); };
    let left = || s.gui.frames.visible().len() - 1;
    for _ in 0..2 {
        launch_all(&s, &["mailto:ann@example.org?subject=Plan"], false);
        s.window::<ComposeWindow>().set_to("bob@example.org".into());
        s.settle();
    }
    s.run("quit");
    answer("Discard");
    s.wait(|| s.gui.frames.find::<MessageDialog>().is_some());
    assert!(!s.gui.quitting.get());
    // Writing on cancels the exit, also for a later close.
    answer("Keep Writing");
    assert!(!s.gui.quitting.get() && left() == 1);
    s.run("close-window");
    answer("Discard");
    s.settle();
    assert!(!s.gui.quitting.get() && left() == 0);

    launch_all(&s, &["mailto:ann@example.org"], false);
    s.window::<ComposeWindow>().set_to("bob@example.org".into());
    s.run("quit");
    answer("Discard");
    s.wait(|| s.gui.quitting.get());
    Ok(())
}

#[test]
fn default_program_gets_paths_and_addresses() {
    assert_eq!(web_address("HTTPS://example.org/a%20b?c=1").as_deref(), Some("https://example.org/a%20b?c=1"));
    // Log and data folder come as plain paths, taken letter by letter.
    for path in ["/home/a b/100%25/thurn.log", "/Users/a/Library/Application Support/thurn", r"C:\Users\A B\thurn\data", r"\\server\share\thurn.log"] {
        assert!(web_address(path).is_none());
        assert_eq!(local_path(path), Path::new(path));
    }
    assert!(web_address("file:///tmp/a").is_none());
    #[cfg(windows)]
    assert_eq!(local_path("file:///C:/a%20b/c.ics"), Path::new("C:/a b/c.ics"));
}

#[test]
#[cfg(all(not(windows), feature = "tasks", not(any(feature = "mail", feature = "calendar",
    feature = "contacts", feature = "settings", feature = "compose"))))]
fn standalone_tasks_launch_and_menu() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    let g = &s.gui;
    let main = g.frames.visible().pop().expect("Tasks opens on launch");
    g.system.primary.set(true);
    configure(&s, |c| {
        c.view.background = true;
        c.view.tray_events = true;
    });
    let actions: Vec<_> = g.system.tray.entries.borrow().iter()
        .filter(|e| matches!(e.target, Target::Action(_)))
        .map(|e| e.label.clone()).collect();
    let mut expected = vec!["Tasks", "New Task…", "Sync Now"];
    if !cfg!(target_os = "macos") { expected.push("Quit"); }
    assert_eq!(actions, expected);
    main.hide();
    launch_all(&s, &[], false);
    assert!(main.visible());
    assert_eq!(g.frames.visible().len(), 1);
    Ok(())
}
